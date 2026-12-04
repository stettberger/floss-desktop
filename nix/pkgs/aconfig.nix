# aconfig from AOSP platform/build, rev pinned in floss/build/Dockerfile.
{ lib, rustPlatform, sources, protobuf }:

rustPlatform.buildRustPackage {
  pname = "aconfig";
  version = "0-unstable-8f9ca807";
  src = "${sources.android-build}/tools/aconfig";
  cargoLock.lockFile = ./aconfig-Cargo.lock;
  postPatch = "ln -sf ${./aconfig-Cargo.lock} Cargo.lock";
  cargoBuildFlags = [ "-p" "aconfig" ];
  nativeBuildInputs = [ protobuf ];
  doCheck = false;
  meta.license = lib.licenses.asl20;
}
