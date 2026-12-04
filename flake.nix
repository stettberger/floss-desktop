{
  description = "Floss (Android/ChromeOS Bluetooth stack) on the Linux desktop";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      flossPkgs = import ./nix/packages.nix { inherit pkgs; };
    in {
      packages.${system} = flossPkgs // { default = flossPkgs.floss; };
    };
}
