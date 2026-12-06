# Internet over a phone (PAN): this machine as PAN user, the phone as
# network access point (NAP). The phone is Bumble with a small BNEP NAP
# (bumble-nap.py) whose network is a TAP interface in the network namespace
# "phone", with 192.168.44.1 and a DHCP server there.
#
# Checks org.bluez.Network1 on the phone's device object: Connect("nap")
# returns Floss' interface (bt-pan), frames flow both ways (ping), and
# NetworkManager connects a "bluetooth panu" profile the way it does under
# bluetoothd and gets its address over DHCP.
#
# The same phone has a serial port (SPP): a program registers a Profile1
# through org.bluez.ProfileManager1 (spp-profile.py); the phone connects to
# it, and Device1.ConnectProfile connects to the phone's.
{ pkgs, module }:

let
  phone = "F0:F0:F0:F0:F0:04";
  dev = "/org/bluez/hci0/dev_F0_F0_F0_F0_F0_04";
  sppPython = pkgs.python3.withPackages (p: [ p.dbus-python p.pygobject3 ]);
in
pkgs.testers.runNixOSTest {
  name = "floss-pan";

  nodes.machine = { pkgs, lib, ... }: {
    imports = [ module ];
    services.floss.enable = true;
    boot.kernelModules = [ "hci_vhci" "tun" ];

    systemd.services.bumble-vhci.serviceConfig.ExecStart =
      "${pkgs.python3.withPackages (p: [ p.bumble ])}/bin/python3 ${./bumble-nap.py} ${./bumble-vhci.py}";
    systemd.services.floss-desktop-system.environment.RUST_LOG = "floss_desktop_system=debug,zbus=info";

    networking.networkmanager.enable = true;
    # The test driver's interfaces stay as they are.
    networking.networkmanager.unmanaged = [ "eth0" "eth1" ];

    environment.systemPackages = [ pkgs.bluez pkgs.dnsmasq pkgs.iproute2 ];
  };

  testScript = ''
    def logs():
        print(machine.execute(
            "journalctl -u 'btadapterd@*' --no-pager | grep -i -e pan -e bnep -e tap -e error | tail -60;"
            " journalctl -u floss-desktop-system --no-pager | tail -40;"
            " journalctl -u bumble-vhci --no-pager | grep -e nap -e Error -e error | tail -40;"
            " journalctl -u NetworkManager --no-pager | grep -i -e blue -e bt-pan -e F0:F0 | tail -40;"
            " journalctl -u bumble-vhci --no-pager | grep -e spp | tail -20; cat /run/spp-profile.log;"
            " journalctl -u spp-profile --no-pager | tail -20;"
            " cat /run/bumble-nap-frames; ip -br addr; ip netns exec phone ip -br addr"
        )[1])

    def network(prop):
        return machine.succeed(
            f"busctl --system get-property org.bluez ${dev} org.bluez.Network1 {prop}"
        ).strip()

    machine.wait_for_unit("multi-user.target")
    machine.systemctl("start bumble-vhci.service")
    machine.wait_until_succeeds("test -e /sys/class/bluetooth/hci0", timeout=30)
    machine.systemctl("start btmanagerd.service")
    machine.wait_for_unit("floss-desktop-system.service")

    try:
        with subtest("adapter on, Floss serves PAN"):
            machine.wait_until_succeeds(
                "busctl --system call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects"
                " | grep -q /org/bluez/hci0",
                timeout=60,
            )
            machine.succeed("bluetoothctl power on")
            machine.wait_until_succeeds("bluetoothctl show | grep -q 'Powered: yes'", timeout=120)
            machine.wait_until_succeeds("test -S /var/run/bluetooth/pan", timeout=30)
            machine.succeed("stat -c %a /var/run/bluetooth/pan | grep -qx 600")
            machine.wait_until_succeeds(
                "journalctl -u floss-desktop-system | grep -q 'PAN: connected to Floss'", timeout=30
            )

        with subtest("the phone's network"):
            machine.wait_until_succeeds("ip link show nap0", timeout=30)
            machine.succeed(
                "ip netns add phone",
                "ip link set nap0 netns phone",
                # Not the phone's Bluetooth address: Floss must forward to
                # the access point whatever MAC its network uses.
                "ip -n phone link set nap0 address 02:00:00:00:44:01",
                "ip -n phone addr add 192.168.44.1/24 dev nap0",
                "ip -n phone link set nap0 up",
                "ip -n phone link set lo up",
                "ip netns exec phone dnsmasq --interface=nap0 --bind-interfaces --except-interface=lo"
                " --dhcp-range=192.168.44.10,192.168.44.50,1h --no-resolv --no-hosts --user=root"
                " --pid-file=/run/dnsmasq-phone.pid --dhcp-leasefile=/run/dnsmasq-phone.leases --log-dhcp",
            )

        with subtest("bond with the phone; it offers Network1"):
            # Bumble has no inquiry: bond by address over BR/EDR.
            machine.succeed(
                "busctl --system call org.chromium.bluetooth /org/chromium/bluetooth/hci0/adapter"
                " org.chromium.bluetooth.Bluetooth CreateBond 'a{sv}u' 2"
                " address s ${phone} name s bumble-phone 1"
            )
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez ${dev} org.bluez.Device1 Paired | grep -q true",
                timeout=60,
            )
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez ${dev} org.bluez.Device1 UUIDs"
                " | grep -qi 00001116-0000-1000-8000-00805f9b34fb",
                timeout=60,
            )
            machine.succeed("busctl --system introspect org.bluez ${dev} org.bluez.Network1")
            assert network("Connected") == "b false"

        with subtest("Network1.Connect(nap) brings up bt-pan, frames flow"):
            out = machine.succeed(
                "busctl --system --timeout=60 call org.bluez ${dev} org.bluez.Network1 Connect s nap"
            )
            assert out.strip() == 's "bt-pan"', out
            assert network("Connected") == "b true"
            assert network("Interface") == 's "bt-pan"'
            machine.succeed("ip link show bt-pan | grep -qi 'link/ether f0:f0:f0:f0:f0:00'")
            machine.succeed("ip addr add 192.168.44.2/24 dev bt-pan")
            machine.succeed("ping -c 3 -W 5 192.168.44.1")
            machine.succeed("ip netns exec phone ping -c 1 -W 5 192.168.44.2")
            print(machine.succeed("cat /run/bumble-nap-frames"))
            # Again: already connected.
            machine.fail("busctl --system call org.bluez ${dev} org.bluez.Network1 Connect s nap")

        with subtest("Network1.Disconnect takes bt-pan down"):
            machine.succeed("busctl --system --timeout=30 call org.bluez ${dev} org.bluez.Network1 Disconnect")
            assert network("Connected") == "b false"
            machine.wait_until_fails("ip link show bt-pan", timeout=10)

        with subtest("NetworkManager: bluetooth panu profile, DHCP"):
            # nmcli -t escapes the colons in the device name (the address).
            machine.wait_until_succeeds("nmcli -t -f TYPE,DEVICE device | grep -qi '^bt:'", timeout=60)
            machine.succeed(
                "nmcli connection add type bluetooth con-name phone ifname '*'"
                " bluetooth.bdaddr ${phone} bluetooth.type panu ipv6.method disabled"
            )
            machine.succeed("nmcli --wait 90 connection up phone")
            machine.wait_until_succeeds("ip -4 addr show bt-pan | grep -q 'inet 192.168.44.'", timeout=60)
            print(machine.succeed("nmcli device; ip -4 addr show bt-pan; ip route"))
            machine.succeed("ping -c 3 -W 5 192.168.44.1")
            assert network("Connected") == "b true"
            machine.succeed("nmcli --wait 30 connection down phone")
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez ${dev} org.bluez.Network1 Connected | grep -q false",
                timeout=30,
            )
            machine.wait_until_fails("ip link show bt-pan", timeout=10)

        with subtest("ProfileManager1: a serial port both ways"):
            machine.succeed("systemd-run --unit spp-profile ${sppPython}/bin/python3 ${./spp-profile.py}")
            machine.wait_until_succeeds("grep -q registered /run/spp-profile.log", timeout=30)
            machine.wait_until_succeeds(
                "journalctl -u floss-desktop-system | grep -q 'listening for Test serial'", timeout=30
            )
            # The phone finds our serial port through SDP and connects.
            machine.succeed("touch /run/bumble-spp-connect")
            machine.wait_until_succeeds("grep -q 'got: pong from phone' /run/spp-profile.log", timeout=60)
            machine.wait_until_succeeds(
                "journalctl -u bumble-vhci | grep -q 'spp: got .*ping from floss.*(outgoing)'", timeout=30
            )
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'spp: closed'", timeout=30)
            # Now the other way: we connect to the phone's serial port.
            machine.succeed(
                "busctl --system --timeout=60 call org.bluez ${dev} org.bluez.Device1 ConnectProfile s"
                " 00001101-0000-1000-8000-00805f9b34fb"
            )
            machine.wait_until_succeeds(
                "test $(grep -c 'got: pong from phone' /run/spp-profile.log) -ge 2", timeout=60
            )
            machine.wait_until_succeeds(
                "journalctl -u bumble-vhci | grep -q 'spp: got .*ping from floss.*(incoming)'", timeout=30
            )
            machine.succeed(
                "busctl --system call org.bluez ${dev} org.bluez.Device1 DisconnectProfile s"
                " 00001101-0000-1000-8000-00805f9b34fb"
            )
            machine.wait_until_succeeds("grep -q '^disconnect ' /run/spp-profile.log", timeout=30)
            # The profile goes away with its program.
            machine.systemctl("stop spp-profile")
            machine.wait_until_succeeds(
                "journalctl -u floss-desktop-system | grep -q 'profile 00001101-0000-1000-8000-00805f9b34fb gone'",
                timeout=30,
            )
    finally:
        logs()
  '';
}
