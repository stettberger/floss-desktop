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

      nixosModules.default = import ./nix/module.nix self.packages;

      # Evaluates the module and checks that the units and D-Bus policy end
      # up in the system (no Bluetooth hardware needed).
      checks.${system}.module = import ./nix/tests/module.nix {
        inherit pkgs;
        module = self.nixosModules.default;
      };
    };
}
