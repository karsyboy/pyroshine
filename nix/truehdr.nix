{
  lib,
  stdenv,
  runCommand,
  fetchurl,
  python3,
  patchelf,
  addDriverRunpath,
}:

let
  pin = lib.importJSON ../dist/truehdr-wheel.json;
  inputs = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../dist/truehdr-wheel.json
      ../dist/truehdr-libraries.txt
      ../scripts/stage-truehdr.py
    ];
  };
  wheel = fetchurl { inherit (pin) url sha256; };
in
runCommand "pyroshine-nvidia-truehdr" {
  nativeBuildInputs = [ python3 patchelf addDriverRunpath ];
  dontStrip = true;
  meta.license = lib.licenses.unfree;
} ''
  python3 ${inputs}/scripts/stage-truehdr.py runtime --wheel ${wheel}
  # Keep the wheel's $ORIGIN paths and add Nix's C++ and graphics driver paths.
  while IFS= read -r library; do
    patchelf --add-rpath ${lib.makeLibraryPath [ stdenv.cc.cc.lib ]} "runtime/$library"
    addDriverRunpath "runtime/$library"
  done < ${inputs}/dist/truehdr-libraries.txt
  mv runtime "$out"
''
