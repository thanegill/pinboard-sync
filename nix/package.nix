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
        ../src
      ];
    };
    strictDeps = true;
    # native-tls (see Cargo.toml) is OpenSSL on Linux, found through pkg-config; darwin
    # uses the Security framework from the stdenv.
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [ openssl ];
  };
  # Built again only if a dependency changes.
  cargoArtifacts = craneLib.buildDepsOnly common;
in
craneLib.buildPackage (
  common
  // {
    inherit cargoArtifacts;
    nativeBuildInputs = common.nativeBuildInputs ++ [ installShellFiles ];
    # The `net_tests` modules bind a socket, which the build sandbox forbids; they run
    # under `cargo test` in the dev shell and CI.
    cargoTestExtraArgs = "-- --skip=net_tests";
    # Property tests otherwise draw a random seed each run; a build should test the same
    # cases every time.
    preCheck = ''
      export PROPTEST_RNG_SEED=1
    '';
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
    meta = {
      inherit (cargoPackage) description;
      homepage = "https://github.com/thanegill/saved-bookmark-sync";
      license = lib.licenses.mit;
      mainProgram = cargoPackage.name;
    };
  }
)
