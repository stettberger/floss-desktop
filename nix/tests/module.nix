# VM test for the NixOS module. Uses the kernel's virtual HCI driver
# (hci_vhci) so that /sys/class/bluetooth exists without real hardware.
{ pkgs, module }:

pkgs.testers.runNixOSTest {
  name = "floss-module";

  nodes.machine = { pkgs, ... }: {
    imports = [ module ./agent.nix ];
    services.floss.enable = true;
    # Bumble's virtual link loses track of connections from a resolvable
    # private address; connect with the public one. Also covers sysprops.
    services.floss.sysprops."bluetooth.core.gap.le.privacy.enabled" = false;
    boot.kernelModules = [ "hci_vhci" ];

    # Emulated controller for Floss on /dev/vhci (hci0) and an advertising
    # Bumble peer on the same virtual link, plus three BR/EDR devices for the
    # pairing methods; see bumble-vhci.py.
    systemd.services.bumble-vhci = {
      serviceConfig.ExecStart =
        "${pkgs.python3.withPackages (p: [ p.bumble ])}/bin/python3 ${./bumble-vhci.py} pairing";
    };

    # bluetoothctl as an unchanged BlueZ client; bluetoothd stays off.
    environment.systemPackages = [ pkgs.bluez ];
    systemd.services.floss-desktop-system.environment.RUST_LOG = "debug,zbus=info";
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -e /etc/systemd/system/btmanagerd.service || systemctl cat btmanagerd.service")
    machine.succeed("systemctl cat btadapterd@.service")
    machine.succeed("test -e /etc/dbus-1/system.d/org.chromium.bluetooth.conf || ls /run/current-system/sw/share/dbus-1/system.d/ | grep chromium")
    # Floss reads its device quirks only from here.
    machine.succeed("grep -q '^\\[INTEROP_DISABLE_ROLE_SWITCH\\]' /var/lib/bluetooth/interop_database.conf")

    # A virtual controller: opening /dev/vhci creates hci0.
    machine.systemctl("start bumble-vhci.service")
    try:
        machine.wait_until_succeeds("test -e /sys/class/bluetooth/hci0", timeout=30)
    finally:
        print(machine.execute("ls -l /dev/vhci /sys/class/bluetooth; journalctl -u bumble-vhci --no-pager | tail -20")[1])

    machine.systemctl("start btmanagerd.service")
    machine.wait_for_unit("btmanagerd.service")
    try:
        machine.wait_until_succeeds(
          "busctl --system introspect org.chromium.bluetooth.Manager /org/chromium/bluetooth/Manager",
          timeout=60,
        )
    finally:
        print(machine.execute("journalctl -u btmanagerd -u 'btadapterd@*' --no-pager | tail -50")[1])

    def logs():
        print(machine.execute(
            "journalctl -u btmanagerd -u 'btadapterd@*' -u floss-desktop-system --no-pager | tail -80;"
            " systemctl status bumble-vhci --no-pager; ls /sys/class/bluetooth;"
            " echo vhci-fds:; ls -l /proc/$(systemctl show -p MainPID --value bumble-vhci)/fd | grep -c vhci;"
            " journalctl -k --no-pager | grep -i -e bluetooth -e hci -e vhci | tail -20"
        )[1])

    try:
        with subtest("shim owns org.bluez and shows hci0"):
            machine.wait_for_unit("floss-desktop-system.service")
            machine.wait_until_succeeds(
                "busctl --system call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects"
                " | grep -q /org/bluez/hci0",
                timeout=60,
            )

        with subtest("bluetoothctl powers the adapter through the shim"):
            machine.succeed("bluetoothctl power on")
            machine.wait_until_succeeds(
                "busctl --system introspect org.chromium.bluetooth /org/chromium/bluetooth/hci0/adapter",
                timeout=120,
            )
            machine.wait_until_succeeds("bluetoothctl show | grep -q 'Powered: yes'", timeout=120)
            print(machine.succeed("bluetoothctl show"))

        with subtest("address comes from the controller"):
            machine.succeed("bluetoothctl show | grep -q 'Controller F0:F0:F0:F0:F0:00'")

        with subtest("discovery finds the Bumble peer over LE"):
            peer = "/org/bluez/hci0/dev_F0_F0_F0_F0_F0_01"
            # Discovery belongs to the client that started it (as in
            # bluetoothd), so scan from one that stays.
            machine.succeed("systemd-run --unit=scan bluetoothctl --timeout 300 scan on")
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez /org/bluez/hci0 org.bluez.Adapter1 Discovering"
                " | grep -q true",
                timeout=30,
            )
            machine.wait_until_succeeds(
                f"busctl --system get-property org.bluez {peer} org.bluez.Device1 Name"
                " | grep -q bumble-peer",
                timeout=60,
            )
            print(machine.execute("for i in 1 2 3 4 5; do bluetoothctl devices; sleep 0.3; done")[1])
            machine.wait_until_succeeds(
                "bluetoothctl devices | grep -q 'Device F0:F0:F0:F0:F0:01 bumble-peer'", timeout=30
            )
            # Ending the client ends its discovery.
            machine.succeed("systemctl stop scan")
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez /org/bluez/hci0 org.bluez.Adapter1 Discovering"
                " | grep -q false",
                timeout=30,
            )

        with subtest("LE pairing with the Bumble peer (just works)"):
            peer = "/org/bluez/hci0/dev_F0_F0_F0_F0_F0_01"
            dev = "busctl --system {} org.bluez " + peer + " org.bluez.Device1 {}"
            # A registered agent, as on a desktop. Floss does Just Works it
            # started itself without asking, so the agent stays silent here
            # (bluetoothd would call RequestAuthorization).
            machine.succeed("systemctl start test-agent")
            machine.wait_until_succeeds("grep -q registered /run/test-agent.log", timeout=30)
            # Pair() returns when the bond is done.
            machine.succeed(dev.format("--timeout=60 call", "Pair"))
            machine.wait_until_succeeds(dev.format("get-property", "Paired") + " | grep -q true", timeout=30)
            machine.wait_until_succeeds(dev.format("get-property", "Bonded") + " | grep -q true", timeout=30)
            info = machine.succeed("bluetoothctl info F0:F0:F0:F0:F0:01")
            print(info)
            assert "Paired: yes" in info, info
            machine.succeed("bluetoothctl devices Paired | grep -q F0:F0:F0:F0:F0:01")

        with subtest("disconnect and remove the bonded peer"):
            peer = "/org/bluez/hci0/dev_F0_F0_F0_F0_F0_01"
            dev = "busctl --system {} org.bluez " + peer + " org.bluez.Device1 {}"
            machine.wait_until_succeeds(dev.format("get-property", "Connected") + " | grep -q true", timeout=30)
            machine.succeed(dev.format("call", "Disconnect"))
            machine.wait_until_succeeds(dev.format("get-property", "Connected") + " | grep -q false", timeout=30)
            machine.succeed(
                "busctl --system call org.bluez /org/bluez/hci0 org.bluez.Adapter1 RemoveDevice o " + peer
            )
            machine.wait_until_fails("busctl --system introspect org.bluez " + peer, timeout=30)
            machine.fail("bluetoothctl devices Paired | grep -q F0:F0:F0:F0:F0:01")

        def bond(addr):
            # Bumble has no inquiry: bond by address through Floss; the
            # questions still go from Floss through the shim to the agent.
            machine.succeed(
                "busctl --system call org.chromium.bluetooth /org/chromium/bluetooth/hci0/adapter"
                f" org.chromium.bluetooth.Bluetooth CreateBond 'a{{sv}}u' 2 address s {addr} name s x 1"
            )

        def paired(addr):
            path = "/org/bluez/hci0/dev_" + addr.replace(":", "_")
            machine.wait_until_succeeds(
                f"busctl --system get-property org.bluez {path} org.bluez.Device1 Paired | grep -q true",
                timeout=60,
            )

        def agent_value(kind, addr):
            line = machine.wait_until_succeeds(
                f"grep '^{kind} .* /org/bluez/hci0/dev_{addr.replace(':', '_')}$' /run/test-agent-values.log",
                timeout=60,
            )
            return line.split()[1]

        with subtest("BR/EDR pairing: numeric comparison through the agent"):
            bond("F0:F0:F0:F0:F0:05")
            paired("F0:F0:F0:F0:F0:05")
            n = agent_value("RequestConfirmation", "F0:F0:F0:F0:F0:05")
            machine.succeed(f"grep -q 'bumble-confirm compare {n}' /run/bumble-pair.log")

        with subtest("BR/EDR pairing: a keyboard types the passkey the agent shows"):
            bond("F0:F0:F0:F0:F0:06")
            n = agent_value("DisplayPasskey", "F0:F0:F0:F0:F0:06")
            machine.succeed(f"echo {n} > /run/bumble-passkey")
            paired("F0:F0:F0:F0:F0:06")
            machine.succeed(f"grep -q 'bumble-keyboard typed {n}' /run/bumble-pair.log")

        with subtest("BR/EDR pairing started by the device (incoming)"):
            machine.succeed("touch /run/bumble-pair-incoming")
            paired("F0:F0:F0:F0:F0:07")
            n = agent_value("RequestConfirmation", "F0:F0:F0:F0:F0:07")
            machine.succeed(f"grep -q 'bumble-incoming compare {n}' /run/bumble-pair.log")
            machine.succeed("bluetoothctl devices Paired | grep -q F0:F0:F0:F0:F0:07")

        with subtest("alias round trip"):
            machine.succeed("bluetoothctl system-alias floss-test")
            machine.wait_until_succeeds("bluetoothctl show | grep -q 'Alias: floss-test'", timeout=30)

        with subtest("bluetoothctl powers the adapter off"):
            machine.succeed("bluetoothctl power off")
            machine.wait_until_succeeds("bluetoothctl show | grep -q 'Powered: no'", timeout=60)
            # Powered off, the adapter stays (as with bluetoothd).
            machine.sleep(3)
            machine.succeed("bluetoothctl show | grep -q 'Powered: no'")
    finally:
        logs()
        print(machine.execute("cat /run/test-agent.log /run/test-agent-values.log /run/bumble-pair.log")[1])
  '';
}
