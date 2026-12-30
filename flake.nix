{
  description = "Sync saved/favorited items from multiple services to Pinboard and linkding";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{
      self,
      nixpkgs,
      flake-parts,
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
        in
        {
          packages.default = pkgs.callPackage ./nix/package.nix { };

          formatter = pkgs.nixfmt-tree;

          devShells.default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              rustc
              rustfmt
              clippy
              cargo-deny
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
          };

          checks = {
            package = self'.packages.default;

            nix-lint =
              pkgs.runCommand "saved-bookmark-sync-nix-lint"
                {
                  nativeBuildInputs = [
                    pkgs.nixfmt
                    pkgs.statix
                    pkgs.deadnix
                  ];
                  src = lib.fileset.toSource {
                    root = ./.;
                    fileset = lib.fileset.fileFilter (file: file.hasExt "nix") ./.;
                  };
                }
                ''
                  cd "$src"
                  find . -name '*.nix' -exec nixfmt --check {} +
                  statix check .
                  deadnix --fail .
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
                # How many of the module's own assertions refuse these options.
                refusals =
                  options:
                  let
                    system = nixpkgs.lib.nixosSystem {
                      modules = [
                        self.nixosModules.default
                        {
                          nixpkgs.hostPlatform = "x86_64-linux";
                          services.saved-bookmark-sync = options // {
                            enable = true;
                          };
                        }
                      ];
                    };
                    isOurs = { assertion, message }: !assertion && lib.hasPrefix "services.saved-bookmark-sync" message;
                  in
                  toString (lib.count isOurs system.config.assertions);
                settingsExample = import (
                  builtins.toFile "settings-example.nix" nixos.options.services.saved-bookmark-sync.settings.example.text
                );
                linkdingWithoutToken.linkding = [ { url = "https://links.example.com"; } ];
                linkdingAlone.linkding = [
                  {
                    url = "https://links.example.com";
                    token_file = "/run/secrets/linkding-token";
                  }
                ];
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
                  echo ${builtins.unsafeDiscardStringContext nixos.config.system.build.toplevel.drvPath} > $out
                '';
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
