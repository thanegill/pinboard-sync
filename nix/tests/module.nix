# Runs each of the module's units with its command swapped for one that reads the secret
# files its config names, as the unit's DynamicUser. Then runs them all at once, to see that
# each waits for the one before it.
self:
{ pkgs, lib, ... }:
let
  units = [
    "saved-bookmark-sync"
    "saved-bookmark-sync-cleanup"
    "saved-bookmark-sync-backup"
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
  name = "saved-bookmark-sync-module-secrets";

  nodes.machine = {
    imports = [ self.nixosModules.default ];

    services.saved-bookmark-sync = {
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
          sed -n 's/^\([a-z]*_file\) = "\(.*\)"$/\1 \2/p' "$SAVED_BOOKMARK_SYNC_CONFIG" |
            while read -r key path; do echo "$key: $(cat "$path")"; done
          echo begin
          sleep 10
          echo end
        ''
      );
      # Longer than one run and shorter than two, so a unit fails if its wait counts.
      serviceConfig.TimeoutStartSec = 25;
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
            assert "token_file: l" in journal, f"{journal}"

    def runs_since(cursor):
        lines = machine.succeed(
            f"journalctl -o cat --after-cursor='{cursor}' "
            + " ".join(f"-u {unit}.service" for unit in units)
        ).splitlines()
        return [line for line in lines if line in ("begin", "end")]

    def cursor():
        shown = machine.succeed("journalctl -o cat -n 1 --show-cursor")
        return shown.strip().splitlines()[-1].removeprefix("-- cursor: ")

    units = ${builtins.toJSON units}
    with subtest("units started together run one at a time"):
        start = cursor()
        machine.succeed(f"systemctl start --no-block {' '.join(f'{u}.service' for u in units)}")
        machine.wait_until_succeeds(
            f"test $(journalctl -o cat --after-cursor='{start}' | grep -c '^end$') = 3",
            timeout=300,
        )
        assert runs_since(start) == ["begin", "end"] * 3, runs_since(start)
        for unit in units:
            machine.wait_until_succeeds(
                f"test $(systemctl show -P ActiveState {unit}.service) = inactive", timeout=60
            )
            result = machine.succeed(f"systemctl show -P Result {unit}.service").strip()
            assert result == "success", f"{unit}: {result}"

    with subtest("a start by hand waits for the running unit, then for its own run"):
        start = cursor()
        machine.succeed("systemctl start --no-block saved-bookmark-sync-backup.service")
        machine.wait_until_succeeds(
            f"journalctl -o cat --after-cursor='{start}' | grep -x begin", timeout=60
        )
        machine.succeed("systemctl start saved-bookmark-sync-cleanup.service")
        assert runs_since(start) == ["begin", "end"] * 2, runs_since(start)
  '';
}
