# Floss on the desktop, user part (../../user): audio, file transfer.
{ lib, rustPlatform, pkg-config, pipewire }:

rustPlatform.buildRustPackage {
  pname = "floss-desktop-user";
  version = "0.1.0";
  src = lib.cleanSourceWith {
    src = lib.cleanSource ../../user;
    filter = path: _: baseNameOf path != "target";
  };
  cargoLock.lockFile = ../../user/Cargo.lock;
  # pipewire-sys generates its bindings with bindgen.
  nativeBuildInputs = [ pkg-config rustPlatform.bindgenHook ];
  buildInputs = [ pipewire ];
  meta = {
    description = "Floss on the desktop, user part: Bluetooth audio in PipeWire, file transfer with phones";
    license = lib.licenses.asl20;
    mainProgram = "floss-desktop-user";
  };
}
