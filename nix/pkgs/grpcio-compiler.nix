# grpc_rust_plugin, version pinned in floss/build/Dockerfile.
{ lib, rustPlatform, fetchCrate }:

rustPlatform.buildRustPackage rec {
  pname = "grpcio-compiler";
  version = "0.13.0";
  src = fetchCrate { inherit pname version; hash = "sha256-nXzXFoa5xtzKizD4jKmZLgg+LAkKb47EeaaxzbCCZPc="; };
  cargoHash = "sha256-q7VUPbD3B5oBvZ7foyAjIbuOz2p+xg9oOZA4vZajpiM=";
  doCheck = false;
  meta.license = lib.licenses.asl20;
}
