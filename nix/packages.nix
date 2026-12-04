{ pkgs }:

let
  sources = import ./sources.nix { inherit (pkgs) fetchgit; };
  callPackage = pkgs.lib.callPackageWith (pkgs // self // { inherit sources commonMk; });

  commonMk = import ./common-mk.nix { inherit (pkgs) lib; };

  self = {
    modp_b64 = callPackage ./pkgs/modp_b64.nix { };
    libchrome = callPackage ./pkgs/libchrome.nix { };
    sysprop = callPackage ./pkgs/sysprop.nix { };
    aconfig = callPackage ./pkgs/aconfig.nix { };
    pdl-compiler = callPackage ./pkgs/pdl-compiler.nix { };
    grpcio-compiler = callPackage ./pkgs/grpcio-compiler.nix { };
    floss = callPackage ./pkgs/floss.nix { };
  };
in
self
