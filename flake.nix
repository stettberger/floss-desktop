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

      checks.${system} = {
        # Evaluates the module and drives Floss through the shim with
        # bluetoothctl on an emulated controller.
        module = import ./nix/tests/module.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        # The same scenario against bluetoothd and against Floss + shim,
        # GetManagedObjects compared after every step.
        differential = import ./nix/tests/differential.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        # PipeWire -> floss-desktop-user -> Floss -> emulated A2DP headset.
        audio = import ./nix/tests/audio.nix {
          inherit pkgs;
          module = self.nixosModules.default;
        };
        # Internet over a phone: Network1.Connect("nap") -> Floss PANU ->
        # emulated NAP; NetworkManager gets an address over DHCP.
        pan = import ./nix/tests/pan.nix {
          inherit pkgs;
          module = self.nixosModules.default;
          inherit (self.packages.${system}) floss;
        };
      };
    };
}
