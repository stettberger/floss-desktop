# VM test for the NixOS module. Uses the kernel's virtual HCI driver
# (hci_vhci) so that /sys/class/bluetooth exists without real hardware.
{ pkgs, module }:

pkgs.testers.runNixOSTest {
  name = "floss-module";

  nodes.machine = { pkgs, ... }: {
    imports = [ module ];
    services.floss.enable = true;
    boot.kernelModules = [ "hci_vhci" ];
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -e /etc/systemd/system/btmanagerd.service || systemctl cat btmanagerd.service")
    machine.succeed("systemctl cat btadapterd@.service")
    machine.succeed("test -e /etc/dbus-1/system.d/org.chromium.bluetooth.conf || ls /run/current-system/sw/share/dbus-1/system.d/ | grep chromium")

    # A virtual controller: opening /dev/vhci creates hci0.
    machine.succeed("${pkgs.bluez}/bin/btvirt -l1 >/dev/null 2>&1 &")
    machine.wait_until_succeeds("test -d /sys/class/bluetooth/hci0")

    machine.systemctl("start btmanagerd.service")
    machine.wait_for_unit("btmanagerd.service")
    machine.wait_until_succeeds(
      "busctl --system introspect org.chromium.bluetooth.Manager /org/chromium/bluetooth/Manager"
    )
    print(machine.succeed("journalctl -u btmanagerd -u 'btadapterd@*' --no-pager | tail -50"))
  '';
}
