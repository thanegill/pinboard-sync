{
  lib,
  rustPlatform,
  pkg-config,
  installShellFiles,
  openssl,
  versionCheckHook,
}:
rustPlatform.buildRustPackage (finalAttrs: {
  pname = "saved-bookmark-sync";
  version = (lib.importTOML ../Cargo.toml).package.version;
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  # native-tls (see Cargo.toml) is OpenSSL on Linux, found through pkg-config; darwin
  # uses the Security framework from the stdenv.
  nativeBuildInputs = [
    pkg-config
    installShellFiles
  ];
  buildInputs = [ openssl ];
  # The `net_tests` modules bind a socket, which the build sandbox forbids; they run
  # under `cargo test` in the dev shell and CI.
  checkFlags = [ "--skip=net_tests" ];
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
    description = "Sync saved/favorited items from multiple services to Pinboard and linkding";
    homepage = "https://github.com/thanegill/saved-bookmark-sync";
    license = lib.licenses.mit;
    mainProgram = finalAttrs.pname;
  };
})
