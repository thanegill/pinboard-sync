# Runs each of the module's units with its command swapped for one that reads the secret
# files its config names, as the unit's DynamicUser.
self:
{ pkgs, lib, ... }:
let
  units = [
    "pinboard-sync"
    "pinboard-sync-cleanup"
    "pinboard-sync-backup"
  ];
  secrets = {
    pinboard-token = "u:t";
    second-token = "v:t";
    linkding-token = "l";
    reddit-username = "alice";
    reddit-cookie = "c";
    github-token = "g";
    hn-username = "bob";
    env = "UNIT_VARIABLE=from-env-file";
  };
in
{
  name = "pinboard-sync-module-secrets";

  nodes.machine = {
    imports = [ self.nixosModules.default ];

    services.pinboard-sync = {
      enable = true;
      sync.schedule = "yearly";
      cleanup.enable = true;
      cleanup.schedule = "yearly";
      backup.enable = true;
      backup.schedule = "yearly";
      settings = {
        pinboard = [
          { token_file = "/etc/secret-pinboard-token"; }
          {
            name = "second";
            token_file = "/etc/secret-second-token";
          }
        ];
        linkding = [
          {
            url = "http://127.0.0.1:1";
            token_file = "/etc/secret-linkding-token";
          }
        ];
        reddit = [
          {
            username_file = "/etc/secret-reddit-username";
            cookie_file = "/etc/secret-reddit-cookie";
          }
        ];
        github = [ { token_file = "/etc/secret-github-token"; } ];
        hackernews = [ { username_file = "/etc/secret-hn-username"; } ];
      };
      environmentFile = "/etc/secret-env";
    };

    systemd.services = lib.genAttrs units (_: {
      serviceConfig.ExecStart = lib.mkForce (
        pkgs.writeShellScript "read-secrets" ''
          set -eu
          test "$(id -u)" != 0
          if cat /etc/secret-pinboard-token; then exit 1; fi
          echo "variable: $UNIT_VARIABLE"
          sed -n 's/^\([a-z]*_file\) = "\(.*\)"$/\1 \2/p' "$PINBOARD_SYNC_CONFIG" |
            while read -r key path; do echo "$key: $(cat "$path")"; done
        ''
      );
    });
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    for name, text in ${builtins.toJSON secrets}.items():
        machine.succeed(f"install -m 0400 /dev/null /etc/secret-{name}")
        machine.succeed(f"echo '{text}' > /etc/secret-{name}")
    for unit in ${builtins.toJSON units}:
        with subtest(unit):
            machine.succeed(f"systemctl start {unit}.service")
            journal = machine.succeed(f"journalctl -o cat -u {unit}.service").splitlines()
            for line in [
                "variable: from-env-file",
                "token_file: u:t",
                "token_file: v:t",
                "username_file: alice",
                "cookie_file: c",
                "token_file: g",
                "username_file: bob",
            ]:
                assert line in journal, f"{line!r} not in {journal}"
            reads_linkding = unit != "pinboard-sync-cleanup"
            assert ("token_file: l" in journal) == reads_linkding, f"{journal}"
  '';
}
