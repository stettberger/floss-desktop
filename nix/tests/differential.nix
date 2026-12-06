# Differential test: the same scenario against real bluetoothd and against
# Floss + floss-desktop-system, both on the emulated controller and Bumble peer
# from bumble-vhci.py. After every step it takes a GetManagedObjects snapshot
# on both machines and compares them.
#
# The test fails on differences in the core of the API (object paths,
# interfaces, and the properties clients act on). Everything else is listed in
# the report (differential-report.txt in the output, also printed).
{ pkgs, module }:

let
  common = { pkgs, ... }: {
    imports = [ ./agent.nix ];
    boot.kernelModules = [ "hci_vhci" ];
    systemd.services.bumble-vhci = {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart =
        "${pkgs.python3.withPackages (p: [ p.bumble ])}/bin/python3 ${./bumble-vhci.py}";
    };
    environment.systemPackages = [ pkgs.bluez ];
    # The same host name on both, so names derived from it match.
    networking.hostName = pkgs.lib.mkForce "difftest";
  };
in
pkgs.testers.runNixOSTest {
  name = "floss-differential";

  nodes.bluez = { ... }: {
    imports = [ common ];
    hardware.bluetooth.enable = true;
    hardware.bluetooth.powerOnBoot = false;
  };

  nodes.floss = { ... }: {
    imports = [ common module ];
    services.floss.enable = true;
    # See module.nix: Bumble's link needs public addresses.
    services.floss.sysprops."bluetooth.core.gap.le.privacy.enabled" = false;
    # The alias after power-on sometimes stays Floss' default (a race); the
    # shim's debug log shows which update wins.
    systemd.services.floss-desktop-system.environment.RUST_LOG = "floss_desktop_system=debug,zbus=info";
  };

  testScript = builtins.readFile ./differential.py;
}
