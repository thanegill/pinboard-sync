{
  description = "Sync saved/favorited items from multiple services to Pinboard and linkding";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    inputs@{
      self,
      nixpkgs,
      flake-parts,
      crane,
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];

      perSystem =
        {
          lib,
          pkgs,
          self',
          ...
        }:
        let
          # Builds in the temporary copy it makes, since a machine-wide `build.build-dir`
          # would otherwise keep a new folder from every run.
          cargo-mutants-wrapped = pkgs.symlinkJoin {
            inherit (pkgs.cargo-mutants) pname version meta;
            paths = [ pkgs.cargo-mutants ];
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postBuild = ''
              wrapProgram "$out/bin/cargo-mutants" --set CARGO_BUILD_BUILD_DIR target
            '';
          };
          craneLib = crane.mkLib pkgs;
          inherit (self'.packages.default) forChecks;
        in
        {
          packages = {
            default = pkgs.callPackage ./nix/package.nix { inherit craneLib; };
            # What a release ships.
            release =
              if pkgs.stdenv.hostPlatform.isDarwin then
                pkgs.callPackage ./nix/release-darwin.nix { package = self'.packages.default; }
              else
                self'.packages.static;
          }
          // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            # Linked against musl, so it needs nothing of the system it runs on, where the
            # default one needs this very glibc from the Nix store.
            static = pkgs.pkgsStatic.callPackage ./nix/package.nix {
              craneLib = crane.mkLib pkgs.pkgsStatic;
            };
          };

          formatter = pkgs.nixfmt-tree;

          devShells.default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              rustc
              rustfmt
              clippy
              cargo-deny
              cargo-llvm-cov
              cargo-machete
              rust-analyzer
              cargo-mutants-wrapped
              typos
              actionlint
              zizmor
            ];
            # native-tls (reqwest) needs OpenSSL on Linux; pkg-config locates it.
            # No-op on darwin, which links the Security framework instead.
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.openssl ];
            env = {
              # cargo-llvm-cov needs the LLVM tools of rustc's own version.
              LLVM_COV = lib.getExe' pkgs.rustc.llvmPackages.llvm "llvm-cov";
              LLVM_PROFDATA = lib.getExe' pkgs.rustc.llvmPackages.llvm "llvm-profdata";
            };
          };

          checks = {
            package = self'.packages.default;

            # On Linux the sandbox has a loopback and ports of its own. A Mac shares its
            # 16,384 with every program, and holds each for 30 seconds after its connection
            # ends, so the tests run there in two halves of about as many connections each,
            # with a pause between them and on few threads.
            network-tests = craneLib.mkCargoDerivation (
              forChecks
              // {
                pnameSuffix = "-network-tests";
                doInstallCargoArtifacts = false;
                __darwinAllowLocalNetworking = true;
                buildPhaseCargoCommand =
                  if pkgs.stdenv.hostPlatform.isDarwin then
                    ''
                      export RUST_TEST_THREADS=4
                      first_half=(
                        github::cleanup::net_tests
                        github::net_tests
                        http::net_tests
                        linkding::cleanup::net_tests
                        linkding::net_tests
                      )
                      cargo test --locked -- "''${first_half[@]}"
                      sleep 30
                      cargo test --locked -- net_tests "''${first_half[@]/#/--skip=}"
                    ''
                  else
                    "cargo test --locked -- net_tests";
              }
            );

            clippy = craneLib.cargoClippy (
              forChecks
              // {
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
                doInstallCargoArtifacts = false;
              }
            );

            docs = craneLib.cargoDoc (
              forChecks
              // {
                cargoDocExtraArgs = "--no-deps --document-private-items";
                env = forChecks.env // {
                  RUSTDOCFLAGS = "--deny warnings";
                };
              }
            );

            # Without the known security holes: their list is on the internet, so CI's `lint`
            # job checks them.
            dependencies = craneLib.cargoDeny (
              forChecks
              // {
                cargoExtraArgs = "--locked";
                nativeBuildInputs = forChecks.nativeBuildInputs ++ [ pkgs.cargo-machete ];
                preBuild = "cargo machete";
              }
            );

            text =
              pkgs.runCommand "saved-bookmark-sync-text"
                {
                  nativeBuildInputs = [
                    pkgs.actionlint
                    pkgs.cargo
                    pkgs.deadnix
                    pkgs.nixfmt
                    pkgs.rustfmt
                    pkgs.statix
                    pkgs.typos
                    pkgs.zizmor
                  ];
                }
                ''
                  cd ${self}
                  cargo fmt --check
                  find . -name '*.nix' -exec nixfmt --check {} +
                  statix check .
                  deadnix --fail .
                  typos
                  actionlint .github/workflows/*.yml
                  zizmor --offline .github
                  touch "$out"
                '';

            nixos-module =
              let
                nixos = nixpkgs.lib.nixosSystem {
                  modules = [
                    self.nixosModules.default
                    {
                      nixpkgs.hostPlatform = "x86_64-linux";
                      boot.isContainer = true;
                      system.stateVersion = nixpkgs.lib.trivial.release;
                      services.saved-bookmark-sync = {
                        enable = true;
                        cleanup.enable = true;
                        backup.enable = true;
                        backup.directory = "/var/lib/saved-bookmark-sync/100%";
                        onAuthFailure = "printf %s-alert";
                        environmentFile = "/run/secrets/pinboard%-env";
                        settings = {
                          pinboard = [
                            {
                              override.github.public = true;
                              token_file = "/run/secrets/pinboard%-token";
                            }
                            {
                              name = "second";
                              token_env = "SECOND_TOKEN";
                            }
                            {
                              enable = false;
                              name = "disabled";
                            }
                          ];
                          reddit = [
                            {
                              enable = false;
                              cookie_file = "/run/secrets/disabled";
                            }
                            {
                              username_env = "REDDIT_USERNAME";
                              cookie_file = "/run/secrets/cookie";
                            }
                          ];
                          hackernews = [
                            {
                              enable = true;
                              username = "example";
                            }
                            {
                              enable = false;
                              username = "disabled";
                            }
                          ];
                        };
                      };
                    }
                  ];
                };
                # The host's `pkgs`, not the system's: the module's own config file is an
                # x86_64-linux derivation, which a darwin check would have to build remotely.
                # Keep the settings above literal for the same reason: a store-path string
                # would carry its x86_64-linux context into this file.
                renderedConfig =
                  (pkgs.formats.toml { }).generate "saved-bookmark-sync.toml"
                    nixos.config.services.saved-bookmark-sync.renderedSettings;
                configWith =
                  options:
                  (nixpkgs.lib.nixosSystem {
                    modules = [
                      self.nixosModules.default
                      {
                        nixpkgs.hostPlatform = "x86_64-linux";
                        services.saved-bookmark-sync = options // {
                          enable = true;
                        };
                      }
                    ];
                  }).config;
                isOurs = lib.hasPrefix "services.saved-bookmark-sync";
                # How many of the module's own assertions refuse these options.
                refusals =
                  options:
                  toString (
                    lib.count ({ assertion, message }: !assertion && isOurs message) (configWith options).assertions
                  );
                warningsFor = options: toString (lib.count isOurs (configWith options).warnings);
                settingsExample = import (
                  builtins.toFile "settings-example.nix" nixos.options.services.saved-bookmark-sync.settings.example.text
                );
                hackernews = [ { username = "example"; } ];
                linkdingWithoutToken = {
                  inherit hackernews;
                  linkding = [ { url = "https://links.example.com"; } ];
                };
                linkdingAlone = {
                  inherit hackernews;
                  linkding = [
                    {
                      url = "https://links.example.com";
                      token_file = "/run/secrets/linkding-token";
                    }
                  ];
                };
                noSource = removeAttrs linkdingAlone [ "hackernews" ];
                # Each is refused, by one assertion.
                refusedOnce = {
                  "an inline token" = {
                    settings = linkdingAlone // {
                      github = [ { token = "made-up"; } ];
                    };
                  };
                  "an inline cookie" = {
                    settings = linkdingAlone // {
                      reddit = [
                        {
                          username = "example";
                          cookie = "made-up";
                        }
                      ];
                    };
                  };
                  "a source that is no list" = {
                    settings = linkdingAlone // {
                      reddit.username = "example";
                    };
                  };
                  "sync with no source" = {
                    settings = noSource;
                  };
                  "cleanup with only a disabled source" = {
                    sync.enable = false;
                    cleanup.enable = true;
                    settings = noSource // {
                      hackernews = [
                        {
                          enable = false;
                          username = "example";
                        }
                      ];
                    };
                  };
                  "a backup directory in settings" = {
                    settings = linkdingAlone // {
                      backup.directory = "/var/lib/saved-bookmark-sync/backup";
                    };
                  };
                  "a backup directory that leaves the state directory" = {
                    backup.enable = true;
                    backup.directory = "/var/lib/saved-bookmark-sync/../elsewhere";
                    settings = linkdingAlone;
                  };
                  "the state directory itself" = {
                    backup.enable = true;
                    backup.directory = "/var/lib/saved-bookmark-sync/";
                    settings = linkdingAlone;
                  };
                };
                variableWithoutFile.settings = linkdingAlone // {
                  github = [ { token_env = "GITHUB_TOKEN"; } ];
                };
                unitFile =
                  name:
                  pkgs.writeText name (builtins.unsafeDiscardStringContext nixos.config.systemd.units.${name}.text);
              in
              # Discarding the context keeps the x86_64-linux system out of this check's
              # inputs, which would otherwise have to be built here.
              pkgs.runCommand "saved-bookmark-sync-nixos-module"
                { nativeBuildInputs = [ self'.packages.default ]; }
                ''
                  summary=$(saved-bookmark-sync config check ${renderedConfig})
                  echo "$summary"
                  [[ $summary == *" 1 hackernews account(s)"* ]]
                  if grep -F on_auth_failure ${renderedConfig}; then
                    echo "onAuthFailure leaked into the rendered config" >&2
                    exit 1
                  fi
                  grep -Fx 'Environment="SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE=printf %%s-alert"' \
                    ${unitFile "saved-bookmark-sync.service"}
                  grep -Fx 'Environment="SAVED_BOOKMARK_SYNC_ON_AUTH_FAILURE=printf %%s-alert"' \
                    ${unitFile "saved-bookmark-sync-cleanup.service"}
                  grep -E '^ExecStart=".*/bin/saved-bookmark-sync" "cleanup" "--all"$' \
                    ${unitFile "saved-bookmark-sync-cleanup.service"}
                  grep -F '"--out" "/var/lib/saved-bookmark-sync/100%%"' \
                    ${unitFile "saved-bookmark-sync-backup.service"}
                  for unit in ${unitFile "saved-bookmark-sync.service"} \
                    ${unitFile "saved-bookmark-sync-cleanup.service"} \
                    ${unitFile "saved-bookmark-sync-backup.service"}; do
                    grep -Fx 'Slice=system-savedbookmarksync.slice' "$unit"
                    grep -Fx 'X-RestartIfChanged=false' "$unit"
                  done
                  grep -Fx 'ConcurrencySoftMax=1' ${unitFile "system-savedbookmarksync.slice"}
                  grep -Fx 'OnCalendar=*:0/30' ${unitFile "saved-bookmark-sync.timer"}
                  grep -Fx 'OnCalendar=*-*-* 00:10:00' ${unitFile "saved-bookmark-sync-backup.timer"}
                  grep -Fx 'OnCalendar=Mon *-*-* 00:20:00' ${unitFile "saved-bookmark-sync-cleanup.timer"}
                  grep -Fx 'StateDirectory=saved-bookmark-sync' ${unitFile "saved-bookmark-sync-backup.service"}
                  grep -Fx 'EnvironmentFile=/run/secrets/pinboard%%-env' ${unitFile "saved-bookmark-sync.service"}
                  grep -Fx 'LoadCredential=pinboard-0-token_file:/run/secrets/pinboard%%-token' \
                    ${unitFile "saved-bookmark-sync.service"}
                  grep -Fx 'LoadCredential=reddit-0-cookie_file:/run/secrets/cookie' \
                    ${unitFile "saved-bookmark-sync-backup.service"}
                  grep -Fx 'token_file = "/run/credentials/saved-bookmark-sync.service/pinboard-0-token_file"' \
                    ${renderedConfig}
                  grep -Fx 'cookie_file = "/run/credentials/saved-bookmark-sync.service/reddit-0-cookie_file"' \
                    ${renderedConfig}
                  [[ ${refusals { settings = settingsExample; }} == 0 ]]
                  [[ ${
                    refusals {
                      cleanup.enable = true;
                      settings = linkdingAlone;
                    }
                  } == 0 ]]
                  [[ ${
                    refusals {
                      sync.enable = false;
                      cleanup.enable = true;
                      settings = linkdingWithoutToken;
                    }
                  } == 1 ]]
                  [[ ${
                    refusals {
                      sync.enable = false;
                      settings = linkdingWithoutToken;
                    }
                  } == 0 ]]
                  [[ ${
                    refusals {
                      sync.enable = false;
                      backup.enable = true;
                      settings = noSource;
                    }
                  } == 0 ]]
                  ${lib.concatStrings (
                    lib.mapAttrsToList (what: options: ''
                      if [[ ${refusals options} != 1 ]]; then
                        echo "${refusals options} assertions refuse ${what}, not 1" >&2
                        exit 1
                      fi
                    '') refusedOnce
                  )}
                  [[ ${refusals variableWithoutFile} == 0 ]]
                  [[ ${warningsFor variableWithoutFile} == 1 ]]
                  [[ ${warningsFor (variableWithoutFile // { environmentFile = "/run/secrets/env"; })} == 0 ]]
                  echo ${builtins.unsafeDiscardStringContext nixos.config.system.build.toplevel.drvPath} > $out
                '';
          }
          // lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
            inherit (self'.packages) release;
          }
          // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            linkding = pkgs.testers.runNixOSTest (import ./nix/tests/linkding.nix self);
            module = pkgs.testers.runNixOSTest (import ./nix/tests/module.nix self);
          };
        };

      flake = {
        nixosModules.saved-bookmark-sync = import ./nix/module.nix self;
        nixosModules.default = self.nixosModules.saved-bookmark-sync;
      };
    };
}
