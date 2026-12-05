{ pkgs }:

let
  sources = import ./sources.nix { inherit (pkgs) fetchgit; };
  commonMk = import ./common-mk.nix { inherit (pkgs) lib; };

  # libchrome and Floss compile as C++17 (common-mk hardcodes -std=gnu++17).
  # abseil bakes the C++ standard it was built with into absl/base/options.h
  # (std::*_ordering vs. its own types), so it must be built as C++17, like
  # Debian does. protobuf and re2 are rebuilt against it so that only one
  # abseil is linked.
  cxxDeps = rec {
    abseil-cpp = pkgs.abseil-cpp_202508.override { cxxStandard = "17"; };
    protobuf = pkgs.protobuf_32.override { inherit abseil-cpp; };
    re2 = pkgs.re2.override { inherit abseil-cpp; };
  };

  callPackage = pkgs.lib.callPackageWith
    (pkgs // cxxDeps // self // { inherit sources commonMk; });

  self = {
    modp_b64 = callPackage ./pkgs/modp_b64.nix { };
    libchrome = callPackage ./pkgs/libchrome.nix { };
    sysprop = callPackage ./pkgs/sysprop.nix { };
    aconfig = callPackage ./pkgs/aconfig.nix { };
    pdl-compiler = callPackage ./pkgs/pdl-compiler.nix { };
    grpcio-compiler = callPackage ./pkgs/grpcio-compiler.nix { };
    floss = callPackage ./pkgs/floss.nix { };
    floss-bluez-shim = callPackage ./pkgs/floss-bluez-shim.nix { };
    floss-a2dp-probe = callPackage ./pkgs/floss-a2dp-probe.nix { };
    floss-pipewire = callPackage ./pkgs/floss-pipewire.nix { };
  };
in
self
