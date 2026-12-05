# PipeWire sinks for headsets connected through Floss (../../audio).
{ lib, rustPlatform, pkg-config, pipewire }:

rustPlatform.buildRustPackage {
  pname = "floss-pipewire";
  version = "0.1.0";
  src = lib.cleanSourceWith {
    src = lib.cleanSource ../../audio;
    filter = path: _: baseNameOf path != "target";
  };
  cargoLock.lockFile = ../../audio/Cargo.lock;
  # pipewire-sys generates its bindings with bindgen.
  nativeBuildInputs = [ pkg-config rustPlatform.bindgenHook ];
  buildInputs = [ pipewire ];
  meta = {
    description = "PipeWire audio sinks for Bluetooth headsets on the Floss stack";
    license = lib.licenses.asl20;
    mainProgram = "floss-pipewire";
  };
}
