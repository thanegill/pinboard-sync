self:
{
  config,
  lib,
  pkgs,
  utils,
  ...
}:
let
  cfg = config.services.saved-bookmark-sync;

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

  # Every secret file, which systemd reads as root for the DynamicUser.
  credentials = lib.concatMap (
    table:
    lib.concatLists (
      lib.imap0 (
        index: account:
        lib.mapAttrsToList (
          key: path: "${credentialName table index key}:${escapeSpecifiers (toString path)}"
        ) (secretFilesOf table account)
      ) (lib.toList (configSettings.${table} or [ ]))
    )
  ) (lib.attrNames secretFiles);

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
      lib.intersectAttrs secretFiles configSettings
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
  # Every command leaves Pinboard out when only linkding is configured.
  linkdingAlone = pinboardEntries == [ ] && linkdingEntries != [ ];

  sourceLists = [
    "reddit"
    "github"
    "hackernews"
  ];
  hasSource = lib.any (table: lib.toList (configSettings.${table} or [ ]) != [ ]) sourceLists;

  # Each `key` that `keysOf table` lists and an account of `table` sets, as "table.key".
  settingsSet =
    tables: keysOf:
    lib.unique (
      lib.concatMap (
        table:
        lib.concatMap (
          account: map (key: "${table}.${key}") (lib.filter (key: account ? ${key}) (keysOf table))
        ) (lib.toList (configSettings.${table} or [ ]))
      ) tables
    );
  secretKeys = table: map (lib.removeSuffix "_file") secretFiles.${table};
  # Usernames may be public; the store would publish the others.
  inlineSecrets = settingsSet (lib.attrNames secretFiles) (
    table: lib.remove "username" (secretKeys table)
  );
  sourceVariables = settingsSet sourceLists (table: map (key: "${key}_env") (secretKeys table));

  # "table.key" of each secret set more than one way, which the binary refuses.
  secretsSetTwice = lib.unique (
    lib.concatLists (
      map (
        table:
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
          map (key: "${table}.${key}") (lib.filter (key: lib.length (ways key) > 1) (secretKeys table))
        ) (lib.toList (configSettings.${table} or [ ]))
      ) (lib.attrNames secretFiles)
    )
  );

  # Must match the backup unit's `StateDirectory`, its only persistent writable path.
  stateDir = "/var/lib/saved-bookmark-sync";

  # Holds every unit, so that they run one at a time. Its name has no `-` of its own, which
  # would make it several nested slices.
  slice = "system-savedbookmarksync";

  # A hardened oneshot service `name` and its timer, running `saved-bookmark-sync <args>`.
  # The unit environment holds the config path and the hook, never a credential value.
  # systemd also expands specifiers in `EnvironmentFile=` and `LoadCredential=`, so every
  # user value doubles its `%`. `extraServiceConfig` is merged last, over the hardening.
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
      # A rebuild must not stop a run halfway. The next one has the new settings.
      restartIfChanged = false;
      environment = {
        SAVED_BOOKMARK_SYNC_CONFIG = toString (tomlFormat.generate "${name}.toml" (settingsFor name));
      }
      // lib.optionalAttrs (cfg.onAuthFailure != null) {
        SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE = escapeSpecifiers cfg.onAuthFailure;
      };
      serviceConfig = {
        Type = "oneshot";
        Slice = "${slice}.slice";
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
      // lib.optionalAttrs (credentials != [ ]) {
        LoadCredential = credentials;
      }
      // extraServiceConfig;
    };
  apart = "Keep it more than five minutes from the other timers: Pinboard lists all bookmarks only once in five minutes, and a run that starts sooner waits for that.";
  removedFileOption =
    option: setting:
    lib.mkRemovedOptionModule [ "services" "saved-bookmark-sync" option ]
      "Set ${setting} in `services.saved-bookmark-sync.settings` to the same path instead: systemd reads it as root.";
in
{
  imports = [
    (removedFileOption "pinboardTokenFile" "`token_file` of a `pinboard` entry")
    (removedFileOption "redditUsernameFile" "`username_file` of a `reddit` account")
    (removedFileOption "redditCookieFile" "`cookie_file` of a `reddit` account")
    (removedFileOption "githubTokenFile" "`token_file` of a `github` account")
    (removedFileOption "hnUsernameFile" "`username_file` of a `hackernews` account")
  ];

  options.services.saved-bookmark-sync = {
    enable = lib.mkEnableOption "saved-bookmark-sync: sync saved/favorited items to Pinboard and linkding";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalMD "the `saved-bookmark-sync` package from this flake";
      description = "The saved-bookmark-sync package to run.";
    };

    settings = lib.mkOption {
      inherit (tomlFormat) type;
      default = { };
      example = lib.literalExpression ''
        {
          pinboard = [ { token_file = "/run/secrets/pinboard-token"; } ];
          reddit = [
            { name = "main"; username = "you"; cookie_file = "/run/secrets/reddit-cookie"; }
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
      default = settingsFor "saved-bookmark-sync";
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
        default = "Mon *-*-* 00:20:00";
        example = "*-*-* 03:20:00";
        description = "systemd OnCalendar schedule for the cleanup timer (default: Mondays at 00:20). ${apart}";
      };
    };

    backup = {
      enable = lib.mkEnableOption "a timer snapshotting every account to disk";
      schedule = lib.mkOption {
        type = lib.types.str;
        default = "*-*-* 00:10:00";
        example = "*-*-* 04:10:00";
        description = "systemd OnCalendar schedule for the backup timer (default: every day at 00:10). ${apart}";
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
          the 0700 `/var/lib/private`. The service creates the directory itself but not
          its parents, so make those of a deeper path yourself.
        '';
      };
    };

    onAuthFailure = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = lib.literalExpression ''
        "''${lib.getExe pkgs.curl} -fsS -d \"saved-bookmark-sync needs re-authentication: $SAVED_BOOKMARK_SYNC_AUTH_ERROR\" https://ntfy.sh/YOUR-LONG-RANDOM-TOPIC"
      '';
      description = ''
        Shell command run when a source needs re-authentication (e.g. an expired Reddit
        cookie), via `/bin/sh -c` with `SAVED_BOOKMARK_SYNC_AUTH_ERROR` and
        `SAVED_BOOKMARK_SYNC_EVENT` set. Exported as
        `SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE`, which overrides any `on_auth_failure` in
        `settings`. ntfy.sh topics are public: pick a long random one.

        Any hook, here or in `settings`, runs in the unit's sandbox. `PATH` holds only
        the NixOS service defaults (coreutils, findutils, grep, sed, systemd), so call
        other programs by store path. Only IPv4/IPv6 sockets are allowed, so anything
        using a local socket (`systemctl`, `logger`, D-Bus) fails.

        On a host without `/bin/sh` (the bashless profile), the hook runs `sh` from
        `PATH`, which has none by default. Add a package providing `bin/sh` (e.g.
        `pkgs.busybox`; `pkgs.dash` has only `bin/dash`) to the `path` of each enabled
        unit: `systemd.services.saved-bookmark-sync`, `saved-bookmark-sync-cleanup` and
        `saved-bookmark-sync-backup`.
      '';
    };

    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      example = "/run/secrets/rendered/saved-bookmark-sync-env";
      description = ''
        systemd `EnvironmentFile` with the variables that the `*_env` keys in `settings`
        name, such as `PINBOARD_TOKEN` for `token_env = "PINBOARD_TOKEN"`. No
        other variable in it is read as a secret. systemd reads it as root, so a
        root-owned sops-nix template works.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    warnings =
      lib.optional (cfg.environmentFile == null && sourceVariables != [ ])
        "services.saved-bookmark-sync: `settings` names variables in ${lib.concatStringsSep ", " sourceVariables}, and `environmentFile` is not set. Unless you set them on the units another way, those accounts have no such secret.";

    assertions = [
      {
        assertion = lib.isList (cfg.settings.pinboard or [ ]);
        message = "services.saved-bookmark-sync: `settings.pinboard` is now a list, one entry per Pinboard account: write `settings.pinboard = [ { ... } ];`.";
      }
      {
        assertion = lib.isList (cfg.settings.linkding or [ ]);
        message = "services.saved-bookmark-sync: `settings.linkding` is a list, one entry per linkding user: write `settings.linkding = [ { ... } ];`.";
      }
    ]
    ++ map (table: {
      assertion = lib.isList (cfg.settings.${table} or [ ]);
      message = "services.saved-bookmark-sync: `settings.${table}` is a list, one entry per account: write `settings.${table} = [ { ... } ];`.";
    }) sourceLists
    ++ [
      {
        assertion = inlineSecrets == [ ];
        message = "services.saved-bookmark-sync: `settings` is written to the world-readable Nix store, so give a secret by `_file` or `_env` and not inline: ${lib.concatStringsSep ", " inlineSecrets}. One that was in the store already may have been read: replace it.";
      }
      {
        # Every run would fail.
        assertion = hasSource || !(cfg.sync.enable || cfg.cleanup.enable);
        message = "services.saved-bookmark-sync: `sync` and `cleanup` need an enabled account in `settings.reddit`, `settings.github` or `settings.hackernews`: add one, or set `sync.enable` and `cleanup.enable` to false.";
      }
      {
        assertion = !((cfg.settings.backup or { }) ? directory);
        message = "services.saved-bookmark-sync: set `backup.directory` and not `settings.backup.directory`, which the backup unit doesn't use.";
      }
      {
        # Every command covers every entry, so one without a token fails every run.
        assertion = pinboardTokensConfigured || linkdingAlone;
        message = "services.saved-bookmark-sync: a Pinboard token is required, unless only `settings.linkding` has an entry: enable at least one `settings.pinboard` entry, and give each `token_file`, the path of a file holding its token, or `token_env`, its variable in `environmentFile`.";
      }
      {
        # With no timer, nothing runs that would need one.
        assertion =
          linkdingTokensConfigured || !(cfg.sync.enable || cfg.cleanup.enable || cfg.backup.enable);
        message = "services.saved-bookmark-sync: give each `settings.linkding` entry `token_file`, the path of a file holding its token, or `token_env`, its variable in `environmentFile`.";
      }
      {
        assertion = secretsSetTwice == [ ];
        message = "services.saved-bookmark-sync: set each secret in `settings` one way, by `_env` or by `_file` (or a username inline): ${lib.concatStringsSep ", " secretsSetTwice}.";
      }
      {
        assertion =
          !cfg.backup.enable
          || (
            lib.hasPrefix "${stateDir}/" cfg.backup.directory
            && lib.path.subpath.isValid (lib.removePrefix "${stateDir}/" cfg.backup.directory)
          );
        message = "services.saved-bookmark-sync: backup.directory must be under ${stateDir}, the only path the service's DynamicUser can write, with no `..` in it.";
      }
    ];

    systemd = {
      slices.${slice} = {
        description = "saved-bookmark-sync, one unit at a time";
        # systemd before 258 warns of the setting and goes on without it.
        sliceConfig.ConcurrencySoftMax = 1;
      };

      services = {
        # SAVED_BOOKMARK_SYNC_CONFIG supplies `--config`; `--all` covers enabled accounts.
        saved-bookmark-sync = lib.mkIf cfg.sync.enable (
          mkService "saved-bookmark-sync" {
            description = "Sync saved/favorited items to every destination";
            schedule = cfg.sync.schedule;
            args = [
              "sync"
              "--all"
            ];
          }
        );

        saved-bookmark-sync-cleanup = lib.mkIf cfg.cleanup.enable (
          mkService "saved-bookmark-sync-cleanup" {
            description = "Clean up the bookmarks on every destination";
            schedule = cfg.cleanup.schedule;
            args = [
              "cleanup"
              "--all"
            ];
          }
        );

        saved-bookmark-sync-backup = lib.mkIf cfg.backup.enable (
          mkService "saved-bookmark-sync-backup" {
            description = "Back up every account to disk";
            schedule = cfg.backup.schedule;
            # `--out` wins over any `settings.backup.directory`.
            args = [
              "backup"
              "--all"
              "--out"
              cfg.backup.directory
            ];
            extraServiceConfig.StateDirectory = "saved-bookmark-sync";
          }
        );
      };

      # Catch up at boot on a run missed while the host was off.
      timers = {
        saved-bookmark-sync = lib.mkIf cfg.sync.enable {
          timerConfig.Persistent = true;
        };
        saved-bookmark-sync-cleanup = lib.mkIf cfg.cleanup.enable {
          timerConfig.Persistent = true;
        };
        saved-bookmark-sync-backup = lib.mkIf cfg.backup.enable {
          timerConfig.Persistent = true;
        };
      };
    };
  };
}
