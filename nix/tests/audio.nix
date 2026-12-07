# End-to-end audio: PipeWire -> floss-desktop-user -> Floss (AAC, A2DP) -> an
# emulated headset, and calls: the headset's microphone (HFP, SCO) ->
# Floss -> floss-desktop-user -> PipeWire and back. The headset is a Bumble A2DP
# sink (SBC and AAC), HFP hands-free unit and AVRCP target with absolute
# volume on the same virtual link as Floss' controller (bumble-vhci.py
# a2dp hfp aac); it counts the media packets it receives and sends a 1 kHz
# tone as its microphone during calls.
{ pkgs, module }:

let
  headset = "F0:F0:F0:F0:F0:02";
  node = "floss_output.F0_F0_F0_F0_F0_02.a2dp-sink";
  mic = "floss_input.F0_F0_F0_F0_F0_02.hfp-mic";
  cardName = "floss_card.F0_F0_F0_F0_F0_02";
in
pkgs.testers.runNixOSTest {
  name = "floss-audio";

  nodes.machine = { pkgs, ... }: {
    imports = [ module ];
    services.floss.enable = true;
    boot.kernelModules = [ "hci_vhci" ];

    systemd.services.bumble-vhci.serviceConfig.ExecStart =
      "${pkgs.python3.withPackages (p: [ p.bumble ])}/bin/python3 ${./bumble-vhci.py} a2dp hfp aac";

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
    systemd.user.services.floss-desktop-user.environment = {
      RUST_LOG = "floss_desktop_user=debug";
      # Far from where the ring would sit on its own (see the latency subtest).
      FLOSS_DESKTOP_USER_RING_TARGET_MS = "80";
    };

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
            " journalctl -u bumble-vhci --no-pager | grep -e a2dp -e hfp -e headset -e Error -e error | tail -40;"
            " journalctl _UID=1000 --no-pager | grep -e floss -e wireplumber | tail -60;"
            " ls -l /run/bluetooth/audio"
        )[1])

    machine.wait_for_unit("multi-user.target")
    machine.systemctl("start bumble-vhci.service")
    machine.wait_until_succeeds("test -e /sys/class/bluetooth/hci0", timeout=30)
    machine.systemctl("start btmanagerd.service")
    machine.wait_for_unit("floss-desktop-system.service")

    try:
        with subtest("adapter on"):
            machine.wait_until_succeeds(
                "busctl --system call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects"
                " | grep -q /org/bluez/hci0",
                timeout=60,
            )
            machine.succeed("bluetoothctl power on")
            machine.wait_until_succeeds("bluetoothctl show | grep -q 'Powered: yes'", timeout=120)

        with subtest("floss-desktop-user runs in the user session and registers with Floss"):
            machine.succeed("stat -c '%a %G' /run/bluetooth/audio | grep -q '2770 bluetooth-audio'")
            machine.wait_for_unit("user@1000.service")
            user("systemctl --user start wireplumber.service")
            machine.wait_for_unit("floss-desktop-user.service", "alice")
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

        with subtest("playing reaches the headset as AAC"):
            user("sox -n -r 48000 -c 2 /tmp/tone.wav synth 300 sine 440 gain -10")
            user("systemd-run --user --unit=play pw-play --target ${node} /tmp/tone.wav")
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q '${headset}: playing'", timeout=60
            )
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'a2dp: stream started'", timeout=30)
            # Floss prefers AAC when the headset takes it; the encoder runs in
            # mmc_worker (FFmpeg), a child process of btadapterd.
            machine.succeed("grep -qx AAC /run/bumble-a2dp-codec")
            machine.succeed("pgrep -x -P $(pgrep -o -x btadapterd) mmc_worker")
            machine.wait_until_succeeds("test $(cat /run/bumble-a2dp-packets) -ge 300", timeout=60)
            print(machine.succeed("cat /run/bumble-a2dp-packets"))

        with subtest("the sink holds a steady latency and announces it"):
            # The controller keeps the ring at its target by nudging the
            # resampler. Were it the wrong way round, any offset would double
            # every few seconds and the ring run empty or full.
            def ring_reports():
                out = machine.succeed("journalctl _UID=1000 -o cat | grep '${headset}: ring ' || true")
                return [
                    (float(l.split("ring ")[1].split(" ms")[0]), float(l.split("rate ")[1]))
                    for l in out.splitlines()
                ]

            retry(lambda _: len(ring_reports()) >= 8, timeout_seconds=90)
            reports = ring_reports()
            print(reports)
            for ms, rate in reports[2:]:
                assert abs(ms - 80) < 8, f"ring at {ms} ms, not near its 80 ms target: {reports}"
                assert abs(rate - 1) < 0.004, f"rate {rate} near its limit: {reports}"
            # PipeWire knows what lies behind the sink: ring (80 ms), Floss'
            # socket (~40 ms), Floss (20 ms), the headset (150 ms, as it sends
            # no delay report).
            sink_id = user("pw-cli info ${node} | sed -n 's/^[* \t]*id: //p'").strip()
            out = user(f"pw-cli enum-params {sink_id} ProcessLatency")
            print(out)
            print(user(f"pw-cli enum-params {sink_id} Latency || true"))
            ns = int(out.split("Long ")[-1].split()[0])
            print(f"ProcessLatency {ns / 1e6:.1f} ms")
            assert 260e6 <= ns <= 330e6, f"ProcessLatency {ns / 1e6} ms"

        with subtest("a codec that hangs is killed and started again"):
            # A stopped worker answers nothing, as an encoder stuck in a loop:
            # btadapterd kills it after 100 ms, counts it, starts a new one a
            # second later, and the music goes on.
            old = machine.succeed("pgrep -x -P $(pgrep -o -x btadapterd) mmc_worker").strip()
            machine.succeed(f"kill -STOP {old}")
            machine.wait_until_succeeds(
                f"journalctl -b | grep -q 'mmc_worker (pid {old}, AAC encoder) did not answer"
                " within 100 ms; killed it, 1 time(s) this session, 1 since start'",
                timeout=30,
            )
            machine.wait_until_succeeds("journalctl -b | grep -q 'Started the AAC encoder again'", timeout=30)
            new = machine.succeed("pgrep -x -P $(pgrep -o -x btadapterd) mmc_worker").strip()
            assert new != old, (old, new)
            machine.fail(f"kill -0 {old}")
            before = int(machine.succeed("cat /run/bumble-a2dp-packets"))
            machine.wait_until_succeeds(f"test $(cat /run/bumble-a2dp-packets) -ge {before + 200}", timeout=30)

        with subtest("idle sink lets the headset rest"):
            user("systemctl --user stop play.service || true")
            # WirePlumber suspends idle nodes after 5 s.
            machine.wait_until_succeeds("journalctl _UID=1000 | grep -q '${headset}: idle'", timeout=60)
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'a2dp: stream suspended'", timeout=30)
            stopped = machine.succeed("journalctl _UID=1000 | grep 'pump stopped'")
            print(stopped)
            # The jitter buffer held: hardly any silence had to be filled in.
            padded = float(stopped.splitlines()[-1].split("audio, ")[1].split(" s silence")[0])
            assert padded < 0.1, f"{padded} s of silence filled in"

        with subtest("playing again after the pause"):
            before = int(machine.succeed("cat /run/bumble-a2dp-packets"))
            user("systemd-run --user --unit=play2 pw-play --target ${node} /tmp/tone.wav")
            machine.wait_until_succeeds(f"test $(cat /run/bumble-a2dp-packets) -ge {before + 200}", timeout=60)
            user("systemctl --user stop play2.service || true")

        with subtest("the sink's volume is the headset's (AVRCP absolute volume)"):
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'avrcp: connected'", timeout=60)
            # Floss keeps the headset's own volume to itself at connect; the
            # bridge sets one: the sink's 100 %, capped at half (64).
            machine.wait_until_succeeds("grep -qx 64 /run/bumble-avrcp-volume", timeout=60)
            sink_id = user("pw-cli info ${node} | sed -n 's/^[* \\t]*id: //p'").strip()

            def volume():
                return float(user(f"wpctl get-volume {sink_id}").split()[1])

            # wpctl shows the cubic volume, the headset gets 127 times that.
            assert abs(volume() - 64 / 127) < 0.01, f"sink volume {volume()}, not the headset's 64/127"
            user(f"wpctl set-volume {sink_id} 0.25")
            machine.wait_until_succeeds("grep -qx 32 /run/bumble-avrcp-volume", timeout=30)
            # No double attenuation: PipeWire leaves the samples alone.
            machine.succeed(
                f"runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-dump {sink_id}"
                " | tr -d ' \\n' | grep -Eq '\"softVolumes\":\\[1(\\.0+)?,1(\\.0+)?\\]'"
            )
            # The headset's buttons move the slider.
            machine.succeed("echo 100 > /run/bumble-avrcp-press")
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q '${headset}: headset volume 100/127'", timeout=30
            )
            retry(lambda _: abs(volume() - 100 / 127) < 0.01, timeout_seconds=10)

        with subtest("after a restart of the bridge the headset keeps hardware volume"):
            # Floss does not say so for a headset that is already connected;
            # the bridge remembers it.
            machine.succeed("test -s /home/alice/.local/state/floss-desktop-user/absolute-volume")
            user("systemctl --user restart floss-desktop-user.service")
            machine.wait_until_succeeds(
                "test $(journalctl _UID=1000 | grep -c 'sink for ${headset} .*volume in the headset') -ge 1",
                timeout=60,
            )

        with subtest("the headset has a microphone"):
            machine.wait_until_succeeds(
                "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node | grep -q ${mic}",
                timeout=30,
            )

        with subtest("a level meter on the microphone does not start a call"):
            # Desktop settings record passively for their meters; pavucontrol
            # (through pipewire-pulse) as a monitor stream, "Peak detect".
            user("timeout 4 pw-record -P '{ node.passive = true }' --target ${mic} /dev/null || true")
            user("timeout 4 pw-record -P '{ stream.monitor = true }' --target ${mic} /dev/null || true")
            machine.succeed("journalctl _UID=1000 | grep -q 'mic: link .* goes to a level meter'")
            machine.fail("journalctl _UID=1000 | grep -q 'call audio up'")

        with subtest("recording from it starts a call and hears the headset"):
            user("systemd-run --user --unit=rec pw-record --target ${mic} /tmp/mic.wav")
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q '${headset}: call audio up (CVSD)'", timeout=60
            )
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'hfp: SCO up'", timeout=30)

        with subtest("what plays to the sink during a call reaches the headset over SCO"):
            loud = lambda: int(machine.succeed("cut -d' ' -f2 /run/bumble-sco-rx"))
            before = loud()
            user("systemd-run --user --unit=play3 pw-play --target ${node} /tmp/tone.wav")
            # 2 s of tone at 8 kHz, 16 bit.
            machine.wait_until_succeeds(f"test $(cut -d' ' -f2 /run/bumble-sco-rx) -ge {before + 32000}", timeout=60)
            print(machine.succeed("cat /run/bumble-sco-rx"))

        with subtest("the recording has the headset's 1 kHz tone"):
            machine.sleep(2)
            user("systemctl --user stop rec.service || true")
            # One channel: on stereo, stat's rough frequency comes out 1/√2 too low.
            stat = machine.succeed("sox /tmp/mic.wav -n remix 1 stat 2>&1")
            print(stat)
            values = {
                k.strip(): v.strip()
                for k, v in (line.split(":", 1) for line in stat.splitlines() if ":" in line)
            }
            rms = float(values["RMS     amplitude"])
            freq = float(values["Rough   frequency"])
            assert rms > 0.05, f"recording is (nearly) silent: RMS {rms}"
            assert 900 < freq < 1100, f"recording is not the 1 kHz tone: {freq} Hz"

        with subtest("after the call, music goes back to A2DP"):
            machine.wait_until_succeeds("journalctl _UID=1000 | grep -q '${headset}: call ended'", timeout=60)
            before = int(machine.succeed("cat /run/bumble-a2dp-packets"))
            machine.wait_until_succeeds(f"test $(cat /run/bumble-a2dp-packets) -ge {before + 200}", timeout=60)
            user("systemctl --user stop play3.service || true")

        with subtest("the headset is a PipeWire device with profiles"):
            import json
            def card():
                for o in json.loads(user("pw-dump")):
                    props = o.get("info", {}).get("props", {})
                    if o.get("type", "").endswith("Device") and props.get("device.name") == "${cardName}":
                        return o
                return None
            machine.wait_until_succeeds(
                "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-dump | grep -q ${cardName}", timeout=30
            )
            c = card()
            params = c["info"]["params"]
            names = sorted(p["name"] for p in params["EnumProfile"])
            print(names, params["Profile"])
            assert names == ["a2dp-sink-aac", "a2dp-sink-sbc", "headset-head-unit", "off"], names
            assert params["Profile"][0]["name"] == "a2dp-sink-aac", params["Profile"]
            assert c["info"]["props"]["media.class"] == "Audio/Device"
            sink = [o for o in json.loads(user("pw-dump"))
                    if o.get("info", {}).get("props", {}).get("node.name") == "${node}"][0]
            assert sink["info"]["props"].get("device.id") == c["id"], sink["info"]["props"]
            card_id = c["id"]

        def wait_profile(name):
            got = None
            for _ in range(30):
                got = card()["info"]["params"]["Profile"][0]["name"]
                if got == name:
                    return
                machine.sleep(1)
            raise AssertionError(f"profile {got}, not {name}")

        def set_profile(index):
            user(f"pw-cli set-param {card_id} Profile '{{ index: {index}, save: true }}'")

        with subtest("choosing A2DP/SBC on the device switches the codec"):
            set_profile(2)
            machine.wait_until_succeeds("journalctl _UID=1000 | grep -q '${headset}: switching to .*SBC'", timeout=30)
            user("systemd-run --user --unit=play4 pw-play --target ${node} /tmp/tone.wav")
            machine.wait_until_succeeds("grep -qx SBC /run/bumble-a2dp-codec", timeout=60)
            before = int(machine.succeed("cat /run/bumble-a2dp-packets"))
            machine.wait_until_succeeds(f"test $(cat /run/bumble-a2dp-packets) -ge {before + 200}", timeout=60)
            wait_profile("a2dp-sink-sbc")

        with subtest("choosing HFP on the device sends music over SCO"):
            calls = int(machine.succeed("journalctl -u bumble-vhci | grep -c 'hfp: SCO up' || true"))
            set_profile(3)
            machine.wait_until_succeeds(
                f"test $(journalctl -u bumble-vhci | grep -c 'hfp: SCO up') -gt {calls}", timeout=60
            )
            wait_profile("headset-head-unit")

        with subtest("back to A2DP/AAC"):
            set_profile(1)
            machine.wait_until_succeeds("grep -qx AAC /run/bumble-a2dp-codec", timeout=60)
            before = int(machine.succeed("cat /run/bumble-a2dp-packets"))
            machine.wait_until_succeeds(f"test $(cat /run/bumble-a2dp-packets) -ge {before + 200}", timeout=60)
            wait_profile("a2dp-sink-aac")
            user("systemctl --user stop play4.service || true")

        with subtest("disconnecting removes the sink"):
            machine.succeed(
                "busctl --system call org.bluez /org/bluez/hci0/dev_F0_F0_F0_F0_F0_02 org.bluez.Device1 Disconnect"
            )
            machine.wait_until_succeeds(
                "! runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node | grep -q ${node}",
                timeout=60,
            )
            machine.fail("runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node | grep -q ${mic}")
    finally:
        logs()
  '';
}
