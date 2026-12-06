# Floss with nix/patches/floss-pan.patch (PANU on Linux), for the pan test,
# until the patch is in nix/pkgs/floss.nix' list.
{ lib, floss }:

let patch = ../patches/floss-pan.patch;
in
floss.overrideAttrs (o: lib.optionalAttrs (!lib.elem patch o.patches) {
  patches = o.patches ++ [ patch ];
})
