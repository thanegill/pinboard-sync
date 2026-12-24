self:
{
  config,
  lib,
  pkgs,
  utils,
  ...
}:
let
  cfg = config.services.pinboard-sync;

  accountLists = [
    "reddit"
    "github"
    "hackernews"
    "pinboard"
    "linkding"
  ];

  # The keys of each table that hold a secret's path.
  secretFiles = {
    pinboard = [ "token_file" ];
    linkding = [ "token_file" ];
    reddit = [
      "username_file"
      "cookie_file"
    ];
    github = [ "token_file" ];
    hackernews = [ "username_file" ];
  };

  escapeSpecifiers = lib.replaceStrings [ "%" ] [ "%%" ];

  # Drop accounts with `enable = false` and strip the key, which the binary rejects.
  pruneAccounts =
    accounts: map (a: removeAttrs a [ "enable" ]) (lib.filter (a: a.enable or true) accounts);

  tomlFormat = pkgs.formats.toml { };
  # Rendered to the world-readable store, so it must never hold a secret.
  configSettings =
    cfg.settings
    // lib.mapAttrs (_: pruneAccounts) (
      lib.filterAttrs (name: value: lib.elem name accountLists && lib.isList value) cfg.settings
    );

  secretFilesOf =
    table: lib.filterAttrs (key: path: lib.elem key secretFiles.${table} && toString path != "");
  credentialName =
    table: index: key:
    "${table}-${toString index}-${key}";

  # The secret files `unit` reads. A missing one fails the unit, so cleanup, which leaves
  # linkding alone, must not load its token.
  secretFilesFor =
    unit:
    if unit == "pinboard-sync-cleanup" then removeAttrs secretFiles [ "linkding" ] else secretFiles;

  # Every secret file `unit` reads, which systemd reads as root for the DynamicUser.
  credentialsFor =
    unit:
    lib.concatMap (
      table:
      lib.concatLists (
        lib.imap0 (
          index: account:
          lib.mapAttrsToList (
            key: path: "${credentialName table index key}:${escapeSpecifiers (toString path)}"
          ) (secretFilesOf table account)
        ) (lib.toList (configSettings.${table} or [ ]))
      )
    ) (lib.attrNames (secretFilesFor unit));

  # The settings with each secret file's path replaced by its credential's in `unit`. The
  # path differs per unit, and a TOML file can't refer to $CREDENTIALS_DIRECTORY.
  settingsFor =
    unit:
    let
      useCredentials =
        table: index: account:
        account
        // lib.mapAttrs (key: _: "/run/credentials/${unit}.service/${credentialName table index key}") (
          secretFilesOf table account
        );
    in
    configSettings
    // lib.mapAttrs (table: lib.imap0 (useCredentials table)) (
      lib.intersectAttrs (secretFilesFor unit) configSettings
    );

  # An assertion refuses either if it is not a list.
  pinboardEntries = lib.toList (configSettings.pinboard or [ ]);
  pinboardTokensConfigured =
    pinboardEntries != [ ]
    && lib.all (
      entry:
      secretFilesOf "pinboard" entry != { }
      || (cfg.environmentFile != null && entry.token_env or "" != "")
    ) pinboardEntries;
  linkdingEntries = lib.toList (configSettings.linkding or [ ]);
  linkdingTokensConfigured = lib.all (
    entry:
    secretFilesOf "linkding" entry != { }
    || (cfg.environmentFile != null && entry.token_env or "" != "")
  ) linkdingEntries;
  # `sync` and `backup` leave Pinboard out when only linkding is configured; `cleanup` can't.
  linkdingAlone = pinboardEntries == [ ] && linkdingEntries != [ ];

  # "table.key" of each secret set more than one way, which the binary refuses.
  secretsSetTwice = lib.unique (
    lib.concatLists (
      lib.mapAttrsToList (
        table: keys:
        lib.concatMap (
          account:
          let
            ways =
              key:
              lib.filter (way: account ? ${way}) [
                key
                "${key}_env"
                "${key}_file"
              ];
          in
          map (key: "${table}.${key}") (
            lib.filter (key: lib.length (ways key) > 1) (map (lib.removeSuffix "_file") keys)
          )
        ) (lib.toList (configSettings.${table} or [ ]))
      ) secretFiles
    )
  );

  # Must match the backup unit's `StateDirectory`, its only persistent writable path.
  stateDir = "/var/lib/pinboard-sync";

  # A hardened oneshot service `name` and its timer, running `pinboard-sync <args>`. The
  # unit environment holds the config path and the hook, never a credential value. systemd
  # also expands specifiers in `EnvironmentFile=` and `LoadCredential=`, so every user value
  # doubles its `%`. `extraServiceConfig` is merged last, over the hardening.
  mkService =
    name:
    {
      description,
      schedule,
      args,
      extraServiceConfig ? { },
    }:
    {
      inherit description;
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      startAt = schedule;
      environment = {
        PINBOARD_SYNC_CONFIG = toString (tomlFormat.generate "${name}.toml" (settingsFor name));
      }
      // lib.optionalAttrs (cfg.onAuthFailure != null) {
        PINBOARD_SYNC_ON_AUTH_FAILURE = escapeSpecifiers cfg.onAuthFailure;
      };
      serviceConfig = {
        Type = "oneshot";
        ExecStart = utils.escapeSystemdExecArgs ([ (lib.getExe cfg.package) ] ++ args);
        DynamicUser = true;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectControlGroups = true;
        RestrictAddressFamilies = [
          "AF_INET"
          "AF_INET6"
        ];
        RestrictNamespaces = true;
        LockPersonality = true;
      }
      // lib.optionalAttrs (cfg.environmentFile != null) {
        EnvironmentFile = escapeSpecifiers (toString cfg.environmentFile);
      }
      // lib.optionalAttrs (credentialsFor name != [ ]) {
        LoadCredential = credentialsFor name;
      }
      // extraServiceConfig;
    };
  removedFileOption =
    option: setting:
    lib.mkRemovedOptionModule [ "services" "pinboard-sync" option ]
      "Set ${setting} in `services.pinboard-sync.settings` to the same path instead: systemd reads it as root.";
in
{
  imports = [
    (removedFileOption "pinboardTokenFile" "`token_file` of a `pinboard` entry")
    (removedFileOption "redditUsernameFile" "`username_file` of a `reddit` account")
    (removedFileOption "redditCookieFile" "`cookie_file` of a `reddit` account")
    (removedFileOption "githubTokenFile" "`token_file` of a `github` account")
    (removedFileOption "hnUsernameFile" "`username_file` of a `hackernews` account")
  ];

  options.services.pinboard-sync = {
    enable = lib.mkEnableOption "pinboard-sync: sync saved/favorited items to Pinboard and linkding";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalMD "the `pinboard-sync` package from this flake";
      description = "The pinboard-sync package to run.";
    };

    settings = lib.mkOption {
      inherit (tomlFormat) type;
      default = { };
      example = lib.literalExpression ''
        {
          pinboard = [ { public = false; } ];
          reddit = [
            { name = "main"; username = "you"; }
            { enable = false; name = "alt"; username = "other"; }  # kept here, not synced
          ];
          hackernews = [ { username = "you"; } ];
        }
      '';
      description = ''
        Config file contents (`[hooks]` and the arrays of source accounts, `[[pinboard]]`
        and `[[linkding]]` entries), rendered to TOML and passed via `--config`. The file
        lands in the world-readable Nix store, so never put a token or cookie here: give
        the path of a file holding it as `token_file`, `cookie_file` or `username_file`,
        or name its variable in `environmentFile` as `token_env`, `cookie_env` or
        `username_env`.

        systemd reads each of those files as root and hands the service a private copy
        with `LoadCredential`, so a root-owned `0400` secret works. One that doesn't exist
        fails the unit before it starts.

        An account with `enable = false` stays here but is left out of every run.
      '';
    };

    renderedSettings = lib.mkOption {
      inherit (tomlFormat) type;
      default = settingsFor "pinboard-sync";
      defaultText = lib.literalMD "`settings` with disabled accounts dropped, `enable` stripped and each secret file's path replaced by its credential's";
      internal = true;
      readOnly = true;
      description = "`settings` as rendered to the sync unit's `--config` file.";
    };

    sync = {
      enable = lib.mkEnableOption "the periodic sync timer" // {
        default = true;
      };
      schedule = lib.mkOption {
        type = lib.types.str;
        default = "*:0/30";
        example = "hourly";
        description = "systemd OnCalendar schedule for the sync timer (default: every 30 minutes).";
      };
    };

    cleanup = {
      enable = lib.mkEnableOption "a second timer running `cleanup` over the configured sources";
      schedule = lib.mkOption {
        type = lib.types.str;
        default = "weekly";
        example = "*-*-* 03:00:00";
        description = "systemd OnCalendar schedule for the cleanup timer.";
      };
    };

    backup = {
      enable = lib.mkEnableOption "a timer snapshotting every account to disk";
      schedule = lib.mkOption {
        type = lib.types.str;
        default = "daily";
        example = "*-*-* 04:00:00";
        description = "systemd OnCalendar schedule for the backup timer.";
      };
      directory = lib.mkOption {
        type = lib.types.str;
        default = "${stateDir}/backup";
        description = ''
          Where the snapshot is written: `raw/` (API responses, every field kept),
          `normalized/` and `manifest.json`. Each run overwrites the last snapshot in
          place and prunes nothing. Back this path up elsewhere to keep history.

          Must be under `${stateDir}`, the only path the service's `DynamicUser` can
          write. Only root can read the snapshot, since the state directory sits under
          the 0700 `/var/lib/private`.
        '';
      };
    };

    onAuthFailure = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = lib.literalExpression ''
        "''${lib.getExe pkgs.curl} -fsS -d \"pinboard-sync needs re-authentication: $PINBOARD_SYNC_AUTH_ERROR\" https://ntfy.sh/YOUR-LONG-RANDOM-TOPIC"
      '';
      description = ''
        Shell command run when a source needs re-authentication (e.g. an expired Reddit
        cookie), via `/bin/sh -c` with `PINBOARD_SYNC_AUTH_ERROR` and
        `PINBOARD_SYNC_EVENT` set. Exported as `PINBOARD_SYNC_ON_AUTH_FAILURE`, which
        overrides any `on_auth_failure` in `settings`. ntfy.sh topics are public: pick a
        long random one.

        Any hook, here or in `settings`, runs in the unit's sandbox. `PATH` holds only
        the NixOS service defaults (coreutils, findutils, grep, sed, systemd), so call
        other programs by store path. Only IPv4/IPv6 sockets are allowed, so anything
        using a local socket (`systemctl`, `logger`, D-Bus) fails.

        On a host without `/bin/sh` (the bashless profile), the hook runs `sh` from
        `PATH`, which has none by default. Add a package providing `bin/sh` (e.g.
        `pkgs.busybox`; `pkgs.dash` has only `bin/dash`) to the `path` of each enabled
        unit: `systemd.services.pinboard-sync`, `pinboard-sync-cleanup` and
        `pinboard-sync-backup`.
      '';
    };

    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/run/secrets/rendered/pinboard-sync-env";
      description = ''
        systemd `EnvironmentFile` with the variables that the `*_env` keys in `settings`
        name, such as `PINBOARD_TOKEN` for `token_env = "PINBOARD_TOKEN"`. No
        other variable in it is read as a secret. systemd reads it as root, so a
        root-owned sops-nix template works.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = lib.isList (cfg.settings.pinboard or [ ]);
        message = "services.pinboard-sync: `settings.pinboard` is now a list, one entry per Pinboard account: write `settings.pinboard = [ { ... } ];`.";
      }
      {
        assertion = lib.isList (cfg.settings.linkding or [ ]);
        message = "services.pinboard-sync: `settings.linkding` is a list, one entry per linkding user: write `settings.linkding = [ { ... } ];`.";
      }
      {
        # Every command covers every entry, so one without a token fails every run.
        assertion = pinboardTokensConfigured || (linkdingAlone && !cfg.cleanup.enable);
        message = "services.pinboard-sync: a Pinboard token is required, unless `settings.linkding` has an entry and `cleanup.enable` is off: enable at least one `settings.pinboard` entry, and give each `token_file`, the path of a file holding its token, or `token_env`, its variable in `environmentFile`.";
      }
      {
        assertion = linkdingTokensConfigured || !(cfg.sync.enable || cfg.backup.enable);
        message = "services.pinboard-sync: give each `settings.linkding` entry `token_file`, the path of a file holding its token, or `token_env`, its variable in `environmentFile`.";
      }
      {
        assertion = secretsSetTwice == [ ];
        message = "services.pinboard-sync: set each secret in `settings` one way, inline, by `_env` or by `_file`: ${lib.concatStringsSep ", " secretsSetTwice}.";
      }
      {
        assertion = !cfg.backup.enable || lib.hasPrefix "${stateDir}/" cfg.backup.directory;
        message = "services.pinboard-sync: backup.directory must be under ${stateDir}, the only path the service's DynamicUser can write.";
      }
    ];

    systemd = {
      services = {
        # PINBOARD_SYNC_CONFIG supplies `--config`; `--all` runs every enabled account.
        pinboard-sync = lib.mkIf cfg.sync.enable (
          mkService "pinboard-sync" {
            description = "Sync saved/favorited items to every destination";
            schedule = cfg.sync.schedule;
            args = [
              "sync"
              "--all"
            ];
          }
        );

        pinboard-sync-cleanup = lib.mkIf cfg.cleanup.enable (
          mkService "pinboard-sync-cleanup" {
            description = "Normalize existing Pinboard bookmarks";
            schedule = cfg.cleanup.schedule;
            args = [
              "cleanup"
              "--all"
            ];
          }
        );

        pinboard-sync-backup = lib.mkIf cfg.backup.enable (
          mkService "pinboard-sync-backup" {
            description = "Back up every account to disk";
            schedule = cfg.backup.schedule;
            # `--out` wins over any `settings.backup.directory`.
            args = [
              "backup"
              "--all"
              "--out"
              cfg.backup.directory
            ];
            extraServiceConfig.StateDirectory = "pinboard-sync";
          }
        );
      };

      # Catch up at boot on a run missed while the host was off.
      timers = {
        pinboard-sync = lib.mkIf cfg.sync.enable {
          timerConfig.Persistent = true;
        };
        pinboard-sync-cleanup = lib.mkIf cfg.cleanup.enable {
          timerConfig.Persistent = true;
        };
        pinboard-sync-backup = lib.mkIf cfg.backup.enable {
          timerConfig.Persistent = true;
        };
      };
    };
  };
}
