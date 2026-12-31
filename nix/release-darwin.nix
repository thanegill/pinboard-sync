# The program for Macs without Nix. Only libiconv comes from the Nix store, and macOS has a
# copy of its own.
{
  cctools,
  darwin,
  package,
  runCommand,
}:
runCommand "${package.name}-release"
  {
    nativeBuildInputs = [
      cctools
      darwin.sigtool
    ];
    inherit (package) meta;
  }
  ''
    program=$out/bin/${package.meta.mainProgram}
    install -D -m 0755 ${package}/bin/${package.meta.mainProgram} "$program"
    otool -L "$program" | grep -o '/nix/store/.*/libiconv[^ ]*' | while read -r library; do
      install_name_tool -change "$library" /usr/lib/libiconv.2.dylib "$program"
    done
    codesign --force --sign - "$program"

    libraries=$(otool -L "$program" | tail -n +2)
    if grep /nix/store <<< "$libraries"; then
      echo "The program loads this from the Nix store" >&2
      exit 1
    fi
    "$program" --version
  ''
