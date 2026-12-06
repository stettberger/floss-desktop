# VM test for GATT and LE advertising through the shim: an unmodified bleak
# and bluetoothctl as GATT clients of a Bumble peripheral; bluetoothctl and a
# BlueZ-style GATT application (dbus-fast) advertising and serving a
# Bumble central. Controller and remote devices: bumble-vhci.py ("gatt").
{ pkgs, module }:

let
  python = pkgs.python3.withPackages (p: [ p.bleak p.dbus-fast ]);
in
pkgs.testers.runNixOSTest {
  name = "floss-gatt";

  nodes.machine = { pkgs, ... }: {
    imports = [ module ];
    services.floss.enable = true;
    # As in module.nix: Bumble's link needs the public address.
    services.floss.sysprops."bluetooth.core.gap.le.privacy.enabled" = false;
    boot.kernelModules = [ "hci_vhci" ];
    systemd.services.bumble-vhci = {
      serviceConfig.ExecStart =
        "${pkgs.python3.withPackages (p: [ p.bumble ])}/bin/python3 ${./bumble-vhci.py} gatt";
    };
    environment.systemPackages = [ pkgs.bluez python ];
    # As on a desktop: the GATT application runs as an ordinary user, and
    # the shim (root) calls back into its connection. Classic dbus-daemon
    # (Debian, Ubuntu: try-floss.sh), while the other tests use NixOS'
    # dbus-broker.
    users.users.alice = { isNormalUser = true; uid = 1000; };
    services.dbus.implementation = "dbus";
    systemd.services.floss-desktop-system.environment.RUST_LOG = "debug,zbus=info";
  };

  testScript = ''
    peer = "F0:F0:F0:F0:F0:01"
    rw = "12345678-1234-5678-1234-56789abcdef1"

    def logs():
        print(machine.execute(
            "journalctl -u 'btadapterd@*' -u floss-desktop-system -u bumble-vhci --no-pager | tail -150"
        )[1])

    def ctl(*steps):
        """One bluetoothctl session: (command, seconds to wait after it)."""
        script = "; ".join(f"echo {c!r}; sleep {t}" for c, t in steps)
        out = machine.succeed(f"({script}; echo quit) | timeout 120 bluetoothctl 2>&1")
        print(out)
        return out

    machine.wait_for_unit("multi-user.target")
    machine.systemctl("start bumble-vhci.service")
    machine.wait_until_succeeds("test -e /sys/class/bluetooth/hci0", timeout=30)
    machine.systemctl("start btmanagerd.service")
    try:
        machine.wait_for_unit("floss-desktop-system.service")
        machine.wait_until_succeeds(
            "busctl --system call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects"
            " | grep -q /org/bluez/hci0",
            timeout=60,
        )
        machine.succeed("bluetoothctl power on")
        machine.wait_until_succeeds("bluetoothctl show | grep -q 'Powered: yes'", timeout=120)

        with subtest("adapter offers the GATT and advertising managers"):
            machine.succeed("busctl --system introspect org.bluez /org/bluez/hci0 org.bluez.GattManager1")
            machine.succeed(
                "busctl --system get-property org.bluez /org/bluez/hci0"
                " org.bluez.LEAdvertisingManager1 SupportedInstances | grep -q 'y [1-9]'"
            )

        with subtest("bleak: read, write, notify"):
            out = machine.succeed("timeout 180 python3 ${./gatt-client.py} 2>&1")
            print(out)
            assert "read hello" in out and "read after write floss" in out, out
            assert out.count("notified tick") == 3, out
            assert out.count("acquired notification tick") == 3, out
            assert "acquired write, mtu" in out, out
            written = machine.succeed("cat /run/bumble-gatt-written")
            assert "666c6f7373" in written, written           # floss
            assert "636f6d6d616e64" in written, written       # command
            assert "6163717569726564" in written, written     # acquired
            # bleak disconnected: the link and the GATT objects are gone.
            machine.wait_until_succeeds(
                f"busctl --system get-property org.bluez /org/bluez/hci0/dev_{peer.replace(':', '_')}"
                " org.bluez.Device1 Connected | grep -q false",
                timeout=30,
            )
            machine.fail(
                "busctl --system call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects"
                " | grep -q service00"
            )

        with subtest("bluetoothctl: gatt menu"):
            out = ctl(
                ("scan on", 8),
                (f"connect {peer}", 8),
                ("gatt.list-attributes", 2),
                (f"gatt.select-attribute {rw}", 2),
                ("gatt.read", 3),
                ('gatt.write "0x62 0x74"', 3),
                ("gatt.read", 3),
                (f"disconnect {peer}", 3),
                ("scan off", 1),
            )
            assert "ServicesResolved: yes" in out, out
            assert rw in out, out
            # Value after the bleak script's last write ("acquired", through
            # AcquireWrite), then ours ("bt").
            assert "61 63 71 75 69 72 65 64" in out, out
            assert "62 74" in out, out
            machine.succeed("grep -q '^6274$' /run/bumble-gatt-written")

        with subtest("bluetoothctl: advertise"):
            ctl(("advertise.name shimadv", 1), ("advertise on", 8), ("advertise off", 2))
            machine.succeed("grep -q ' shimadv' /run/bumble-advertisements")
            machine.succeed(
                "busctl --system get-property org.bluez /org/bluez/hci0"
                " org.bluez.LEAdvertisingManager1 ActiveInstances | grep -q 'y 0'"
            )

        with subtest("GATT server: application served to a Bumble central"):
            machine.succeed("install -o alice -m 0644 /dev/null /run/gatt-app.log")
            machine.succeed("systemd-run --unit=gatt-app --uid=alice python3 ${./gatt-app.py}")
            machine.wait_until_succeeds("grep -q 'advertisement registered' /run/gatt-app.log", timeout=30)
            machine.succeed("touch /run/bumble-central-go")
            machine.wait_until_succeeds(
                "grep -q -e done -e failed -e 'no advertisement' -e 'not found' /run/bumble-central.log",
                timeout=90,
            )
            central = machine.succeed("cat /run/bumble-central.log")
            app = machine.succeed("cat /run/gatt-app.log")
            print(central, app)
            assert "read server" in central, central
            assert central.count("notified n") == 2, central
            assert "written bumble (request)" in app, app
            assert "start_notify" in app, app
            # The application leaves: services and advertisement go.
            machine.succeed("systemctl stop gatt-app")
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez /org/bluez/hci0"
                " org.bluez.LEAdvertisingManager1 ActiveInstances | grep -q 'y 0'",
                timeout=30,
            )
    finally:
        logs()
  '';
}
