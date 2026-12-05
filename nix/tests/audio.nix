# End-to-end audio: PipeWire -> floss-pipewire -> Floss (SBC, A2DP) -> an
# emulated headset. The headset is a Bumble A2DP sink on the same virtual
# link as Floss' controller (bumble-vhci.py a2dp) and counts the media
# packets it receives.
{ pkgs, module }:

let
  headset = "F0:F0:F0:F0:F0:02";
  node = "floss_output.F0_F0_F0_F0_F0_02.a2dp-sink";
in
pkgs.testers.runNixOSTest {
  name = "floss-audio";

  nodes.machine = { pkgs, ... }: {
    imports = [ module ];
    services.floss.enable = true;
    boot.kernelModules = [ "hci_vhci" ];

    systemd.services.bumble-vhci.serviceConfig.ExecStart =
      "${pkgs.python3.withPackages (p: [ p.bumble ])}/bin/python3 ${./bumble-vhci.py} a2dp";

    # A desktop user with PipeWire, logged in through lingering.
    services.pipewire = {
      enable = true;
      pulse.enable = false;
      wireplumber.enable = true;
    };
    users.users.alice = {
      isNormalUser = true;
      uid = 1000;
      linger = true;
      extraGroups = [ "bluetooth-audio" ];
    };
    systemd.user.services.floss-pipewire.environment.RUST_LOG = "floss_pipewire=debug";

    environment.systemPackages = [ pkgs.bluez pkgs.sox pkgs.pipewire ];
    virtualisation.memorySize = 2048;
  };

  testScript = ''
    def user(cmd):
        return machine.succeed(
            "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 "
            "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus sh -c " + repr(cmd)
        )

    def logs():
        print(machine.execute(
            "journalctl -u btmanagerd -u 'btadapterd@*' --no-pager | grep -v -i -e 'sysprop' | tail -120;"
            " journalctl -u bumble-vhci --no-pager | grep -e a2dp -e headset -e Error -e error | tail -40;"
            " journalctl _UID=1000 --no-pager | grep -e floss -e wireplumber | tail -60;"
            " ls -l /run/bluetooth/audio"
        )[1])

    machine.wait_for_unit("multi-user.target")
    machine.systemctl("start bumble-vhci.service")
    machine.wait_until_succeeds("test -e /sys/class/bluetooth/hci0", timeout=30)
    machine.systemctl("start btmanagerd.service")
    machine.wait_for_unit("floss-bluez-shim.service")

    try:
        with subtest("adapter on"):
            machine.wait_until_succeeds(
                "busctl --system call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects"
                " | grep -q /org/bluez/hci0",
                timeout=60,
            )
            machine.succeed("bluetoothctl power on")
            machine.wait_until_succeeds("bluetoothctl show | grep -q 'Powered: yes'", timeout=120)

        with subtest("floss-pipewire runs in the user session and registers with Floss"):
            machine.succeed("stat -c '%a %G' /run/bluetooth/audio | grep -q '2770 bluetooth-audio'")
            machine.wait_for_unit("user@1000.service")
            user("systemctl --user start wireplumber.service")
            machine.wait_for_unit("floss-pipewire.service", "alice")
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'registered with Floss media on hci0'", timeout=60
            )

        with subtest("bond with the headset over BR/EDR"):
            # Floss has no inquiry result for it (Bumble has no inquiry), so
            # bond by address with transport BR/EDR.
            machine.succeed(
                "busctl --system call org.chromium.bluetooth /org/chromium/bluetooth/hci0/adapter"
                " org.chromium.bluetooth.Bluetooth CreateBond 'a{sv}u' 2"
                " address s ${headset} name s bumble-headset 1"
            )
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez /org/bluez/hci0/dev_F0_F0_F0_F0_F0_02"
                " org.bluez.Device1 Paired | grep -q true",
                timeout=60,
            )
            # As GNOME does after pairing: connect the profiles.
            machine.succeed(
                "busctl --system --timeout=60 call org.bluez /org/bluez/hci0/dev_F0_F0_F0_F0_F0_02"
                " org.bluez.Device1 Connect"
            )

        with subtest("the headset appears as a PipeWire sink"):
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'headset ready: ${headset}'", timeout=90
            )
            machine.wait_until_succeeds(
                "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node | grep -q ${node}",
                timeout=30,
            )
            print(user("wpctl status"))

        with subtest("playing reaches the headset as SBC"):
            user("sox -n -r 48000 -c 2 /tmp/tone.wav synth 300 sine 440 gain -10")
            user("systemd-run --user --unit=play pw-play --target ${node} /tmp/tone.wav")
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q '${headset}: playing'", timeout=60
            )
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'a2dp: stream started'", timeout=30)
            machine.wait_until_succeeds("test $(cat /run/bumble-a2dp-packets) -ge 300", timeout=60)
            print(machine.succeed("cat /run/bumble-a2dp-packets"))

        with subtest("idle sink lets the headset rest"):
            user("systemctl --user stop play.service || true")
            # WirePlumber suspends idle nodes after 5 s.
            machine.wait_until_succeeds("journalctl _UID=1000 | grep -q '${headset}: idle'", timeout=60)
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'a2dp: stream suspended'", timeout=30)
            print(machine.succeed("journalctl _UID=1000 | grep 'pump stopped'"))

        with subtest("playing again after the pause"):
            before = int(machine.succeed("cat /run/bumble-a2dp-packets"))
            user("systemd-run --user --unit=play2 pw-play --target ${node} /tmp/tone.wav")
            machine.wait_until_succeeds(f"test $(cat /run/bumble-a2dp-packets) -ge {before + 200}", timeout=60)
            user("systemctl --user stop play2.service || true")

        with subtest("disconnecting removes the sink"):
            machine.succeed(
                "busctl --system call org.bluez /org/bluez/hci0/dev_F0_F0_F0_F0_F0_02 org.bluez.Device1 Disconnect"
            )
            machine.wait_until_succeeds(
                "! runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node | grep -q ${node}",
                timeout=60,
            )
    finally:
        logs()
  '';
}
