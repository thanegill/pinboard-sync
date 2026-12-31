{
  craneLib,
  lib,
  pkg-config,
  installShellFiles,
  openssl,
  versionCheckHook,
}:
let
  cargoPackage = (lib.importTOML ../Cargo.toml).package;
  common = {
    pname = cargoPackage.name;
    inherit (cargoPackage) version;
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../Cargo.toml
        ../Cargo.lock
        ../clippy.toml
        ../deny.toml
        ../src
        ../tests
      ];
    };
    strictDeps = true;
    # native-tls (see Cargo.toml) is OpenSSL on Linux, found through pkg-config; darwin
    # uses the Security framework from the stdenv.
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [ openssl ];
    # Property tests otherwise draw a random seed each run; a build should test the same
    # cases every time.
    env.PROPTEST_RNG_SEED = 1;
  };
  # Built once for the package and the checks. Only the program itself is a release build:
  # the tests and checks need the `debug_assert!`s that one leaves out.
  cargoArtifacts = craneLib.buildDepsOnly (
    common
    // {
      cargoCheckCommand = "cargo check";
      cargoTestCommand = "cargo test";
    }
  );
in
craneLib.buildPackage (
  common
  // {
    inherit cargoArtifacts;
    nativeBuildInputs = common.nativeBuildInputs ++ [ installShellFiles ];
    # A busy host that builds the package shouldn't fail on the time limits of tests that
    # need a socket. The check `network-tests` in flake.nix runs those.
    cargoTestCommand = "cargo test";
    cargoTestExtraArgs = "-- --skip net_tests";
    postInstall = ''
      installShellCompletion --cmd saved-bookmark-sync \
        --bash <($out/bin/saved-bookmark-sync completions bash) \
        --zsh <($out/bin/saved-bookmark-sync completions zsh) \
        --fish <($out/bin/saved-bookmark-sync completions fish)
      # installManPage reads the section from the file name, so no process substitution.
      $out/bin/saved-bookmark-sync man > saved-bookmark-sync.1
      installManPage saved-bookmark-sync.1
      mkdir -p $out/share/saved-bookmark-sync
      $out/bin/saved-bookmark-sync config example > $out/share/saved-bookmark-sync/config.example.toml
    '';
    nativeInstallCheckInputs = [ versionCheckHook ];
    doInstallCheck = true;
    # What the checks in flake.nix start from.
    passthru.forChecks = common // {
      inherit cargoArtifacts;
      env = common.env // {
        CARGO_PROFILE = "dev";
      };
    };
    meta = {
      inherit (cargoPackage) description;
      homepage = "https://github.com/thanegill/saved-bookmark-sync";
      license = lib.licenses.mit;
      mainProgram = cargoPackage.name;
    };
  }
)
