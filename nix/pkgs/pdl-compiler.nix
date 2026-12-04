# pdlc, version pinned in floss/build/Dockerfile.
{ lib, rustPlatform, fetchCrate }:

rustPlatform.buildRustPackage rec {
  pname = "pdl-compiler";
  version = "0.1.1";
  src = fetchCrate { inherit pname version; hash = "sha256-sNVJwj8nbxQKKn8PHDP06wQSuJrywL1X8Mb1KK97WdM="; };
  cargoHash = "sha256-RNsy8XK8KC7Ioicy2YCIODsQbkxk+ERy+0TnndnMEp4=";
  doCheck = false;
  meta.license = lib.licenses.asl20;
}
