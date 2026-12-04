{ lib, rustPlatform }:

rustPlatform.buildRustPackage {
  pname = "floss-a2dp-probe";
  version = "0.1.0";
  src = lib.cleanSource ../../tools/a2dp-probe;
  cargoLock.lockFile = ../../tools/a2dp-probe/Cargo.lock;
  meta = {
    description = "Test tone through Floss' A2DP PCM socket";
    license = lib.licenses.asl20;
    mainProgram = "floss-a2dp-probe";
  };
}
