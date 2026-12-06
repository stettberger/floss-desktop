# The laptop as the phone's speaker and hands-free set, with an emulated phone
# (bumble-vhci.py phone):
# - music: SBC to Floss' A2DP sink -> socket -> floss-desktop-user -> a
#   PipeWire playback stream named after the phone -> a null sink, whose
#   monitor we record;
# - calls: HFP (Floss' HF client, our patch) -> floss-desktop-user: battery
#   level as org.bluez.Battery1, an incoming call answered over
#   org.floss_desktop_user.Phone1, the caller's voice (SCO) to the null sink,
#   a virtual microphone to the phone, hang up.
{ pkgs, module }:

let
  phone = "F0:F0:F0:F0:F0:03";
  phonePath = "/org/bluez/hci0/dev_F0_F0_F0_F0_F0_03";
  node = "floss_phone.F0_F0_F0_F0_F0_03";
  headset = "F0:F0:F0:F0:F0:02";
  headsetPath = "/org/bluez/hci0/dev_F0_F0_F0_F0_F0_02";
  dbusPython = pkgs.python3.withPackages (p: [ p.dbus-python p.pygobject3 ]);
in
pkgs.testers.runNixOSTest {
  name = "floss-phone";

  nodes.machine = { pkgs, ... }: {
    imports = [ module ];
    services.floss.enable = true;
    boot.kernelModules = [ "hci_vhci" ];

    systemd.services.bumble-vhci.serviceConfig.ExecStart =
      "${pkgs.python3.withPackages (p: [ p.bumble ])}/bin/python3 ${./bumble-vhci.py} phone a2dp";

    services.pipewire = {
      enable = true;
      pulse.enable = false;
      wireplumber.enable = true;
      # No sound card in the VM: a null sink as the default output.
      extraConfig.pipewire."10-null-sink" = {
        "context.objects" = [{
          factory = "adapter";
          args = {
            "factory.name" = "support.null-audio-sink";
            "node.name" = "testsink";
            "node.description" = "Test sink";
            "media.class" = "Audio/Sink";
            "audio.position" = "FL,FR";
            "object.linger" = true;
            "priority.session" = 2000;
          };
        } {
          # What plays here comes out of "testmic" (below).
          factory = "adapter";
          args = {
            "factory.name" = "support.null-audio-sink";
            "node.name" = "micfeed";
            "node.description" = "Test microphone feed";
            "media.class" = "Audio/Sink";
            "audio.position" = "FL,FR";
            "object.linger" = true;
            "priority.session" = 100;
          };
        }];
        # A microphone as the default source: micfeed's monitor, looped back.
        "context.modules" = [{
          name = "libpipewire-module-loopback";
          args = {
            "node.description" = "Test microphone";
            "capture.props" = {
              "node.name" = "testmic.capture";
              "target.object" = "micfeed";
              "stream.capture.sink" = true;
              "node.passive" = true;
            };
            "playback.props" = {
              "node.name" = "testmic";
              "media.class" = "Audio/Source";
              "priority.session" = 2000;
            };
          };
        }];
      };
    };
    users.users.alice = {
      isNormalUser = true;
      uid = 1000;
      linger = true;
      extraGroups = [ "bluetooth-audio" ];
    };
    systemd.user.services.floss-desktop-user.environment.RUST_LOG = "floss_desktop_user=debug";
    # The desktop's notifications, written down (notify-log.py).
    systemd.user.services.notify-log = {
      wantedBy = [ "default.target" ];
      serviceConfig.ExecStart = "${dbusPython}/bin/python3 ${./notify-log.py}";
    };

    environment.systemPackages = [ pkgs.bluez pkgs.sox pkgs.pipewire pkgs.ffmpeg-headless ];
    virtualisation.memorySize = 2048;
  };

  testScript = ''
    def phone_api(method, sig, *args):
        return user(
            "busctl --user call org.floss_desktop_user /org/floss_desktop_user/phone"
            f" org.floss_desktop_user.Phone1 {method} {sig} " + " ".join(args)
        )

    mpris = "org.mpris.MediaPlayer2.floss_F0_F0_F0_F0_F0_03 /org/mpris/MediaPlayer2"

    def mpris_get(prop):
        return (
            "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000"
            " DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus"
            f" busctl --user get-property {mpris} org.mpris.MediaPlayer2.Player {prop}"
        )

    def tone_freq(wav):
        stat = machine.succeed(f"sox {wav} -n remix 1 stat 2>&1")
        print(stat)
        values = {
            k.strip(): v.strip()
            for k, v in (line.split(":", 1) for line in stat.splitlines() if ":" in line)
        }
        return float(values["RMS     amplitude"]), float(values["Rough   frequency"])

    def user(cmd):
        return machine.succeed(
            "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 "
            "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus sh -c " + repr(cmd)
        )

    def logs():
        print(machine.execute(
            "journalctl -u btmanagerd -u 'btadapterd@*' --no-pager | grep -v -i -e 'sysprop'"
            " | grep -i -e a2dp -e sink -e avdt -e bta_av -e btif_av -e error | tail -150;"
            " journalctl -u 'btadapterd@*' --no-pager | grep -e 'HF client' -e hf_client -e sco -e 'AVRCP' | tail -80;"
            " journalctl -u bumble-vhci --no-pager | grep -e phone -e Error -e error -e Traceback -A3 | tail -60;"
            " cat /run/bumble-phone-sco-rx; cat /run/bumble-phone-obex.log; cat /tmp/notifications.log;"
            " runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 wpctl status;"
            " runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-link -l;"
            " journalctl _UID=1000 --no-pager | grep -e floss -e wireplumber | tail -60;"
            " ls -l /run/bluetooth/audio"
        )[1])

    machine.wait_for_unit("multi-user.target")
    machine.systemctl("start bumble-vhci.service")
    machine.wait_until_succeeds("test -e /sys/class/bluetooth/hci0", timeout=30)
    machine.systemctl("start btmanagerd.service")
    machine.wait_for_unit("floss-desktop-system.service")

    try:
        with subtest("adapter on, A2DP sink enabled"):
            machine.wait_until_succeeds(
                "busctl --system call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects"
                " | grep -q /org/bluez/hci0",
                timeout=60,
            )
            machine.succeed("bluetoothctl power on")
            machine.wait_until_succeeds("bluetoothctl show | grep -q 'Powered: yes'", timeout=120)
            machine.wait_until_succeeds(
                "journalctl -u 'btadapterd@*' | grep -q 'A2DP sink enabled beside the source'", timeout=60
            )

        with subtest("floss-desktop-user runs"):
            machine.wait_for_unit("user@1000.service")
            user("systemctl --user start wireplumber.service")
            machine.wait_for_unit("floss-desktop-user.service", "alice")
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'registered with Floss media on hci0'", timeout=60
            )
            machine.wait_until_succeeds(
                "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 wpctl status | grep -q 'Test sink'",
                timeout=30,
            )

        with subtest("bond with the phone"):
            machine.succeed(
                "busctl --system call org.chromium.bluetooth /org/chromium/bluetooth/hci0/adapter"
                " org.chromium.bluetooth.Bluetooth CreateBond 'a{sv}u' 2"
                " address s ${phone} name s bumble-phone 1"
            )
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez ${phonePath} org.bluez.Device1 Paired | grep -q true",
                timeout=60,
            )

        with subtest("the phone plays: a playback stream named after it"):
            machine.succeed(
                "ffmpeg -loglevel error -f lavfi -i sine=frequency=440:duration=12:sample_rate=44100"
                " -ac 2 -c:a sbc -b:a 328k -f sbc /tmp/tone.sbc"
            )
            machine.succeed("echo /tmp/tone.sbc > /run/bumble-phone-play")
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'phone: stream open'", timeout=60)
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'phone audio from ${phone} (bumble-phone): 44100 Hz, 2 channels'",
                timeout=30,
            )
            machine.wait_until_succeeds(
                "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node | grep -q ${node}",
                timeout=30,
            )
            print(user("wpctl status"))

        with subtest("the phone's tone reaches the default output"):
            user("timeout 4 pw-record --target testsink -P '{ stream.capture.sink = true }' /tmp/out.wav || true")
            stat = machine.succeed("sox /tmp/out.wav -n remix 1 stat 2>&1")
            print(stat)
            values = {
                k.strip(): v.strip()
                for k, v in (line.split(":", 1) for line in stat.splitlines() if ":" in line)
            }
            rms = float(values["RMS     amplitude"])
            freq = float(values["Rough   frequency"])
            assert rms > 0.05, f"output is (nearly) silent: RMS {rms}"
            assert 400 < freq < 480, f"output is not the 440 Hz tone: {freq} Hz"

        with subtest("the stream goes away when the phone stops"):
            machine.wait_until_succeeds("journalctl -u bumble-vhci | grep -q 'phone: file done'", timeout=30)
            machine.wait_until_succeeds(
                "! runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node | grep -q ${node}",
                timeout=30,
            )

        with subtest("and comes back when it plays again"):
            machine.succeed("echo /tmp/tone.sbc > /run/bumble-phone-play")
            machine.wait_until_succeeds(
                "test $(journalctl -u bumble-vhci | grep -c 'phone: stream open') -ge 2", timeout=60
            )
            machine.wait_until_succeeds(
                "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node | grep -q ${node}",
                timeout=30,
            )

        with subtest("MPRIS: the phone's player shows what it plays"):
            machine.wait_until_succeeds(
                f"{mpris_get('PlaybackStatus')} | grep -q Playing", timeout=30
            )
            machine.wait_until_succeeds(
                f"{mpris_get('Metadata')} | grep -q 'Test Song'", timeout=30
            )
            meta = machine.succeed(mpris_get("Metadata"))
            print(meta)
            assert "Test Artist" in meta, meta

        with subtest("MPRIS: pause and play from the desktop reach the phone"):
            user(f"busctl --user call {mpris} org.mpris.MediaPlayer2.Player Pause")
            machine.wait_until_succeeds("grep -qx pause /run/bumble-phone-keys", timeout=30)
            machine.wait_until_succeeds(
                f"{mpris_get('PlaybackStatus')} | grep -q Paused", timeout=30
            )
            user(f"busctl --user call {mpris} org.mpris.MediaPlayer2.Player Play")
            machine.wait_until_succeeds("grep -qx play /run/bumble-phone-keys", timeout=30)

        with subtest("hands-free: the phone connects HFP"):
            machine.wait_until_succeeds(
                "journalctl -u 'btadapterd@*' | grep -q 'HF client enabled beside the audio gateway'", timeout=10
            )
            machine.succeed("echo hfp > /run/bumble-phone-cmd")
            machine.wait_until_succeeds("grep -qx slc /run/bumble-phone-hfp", timeout=60)
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'hands-free: ${phone} connected (service level)'", timeout=30
            )

        with subtest("contacts and messages are fetched when the phone connects"):
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q '${phone}: 2 phone numbers from the phonebook'", timeout=60
            )
            machine.wait_until_succeeds("journalctl _UID=1000 | grep -q '${phone}: messages through'", timeout=60)
            machine.wait_until_succeeds("grep -qx 'map notifications 1' /run/bumble-phone-obex.log", timeout=30)

        with subtest("the phone's battery level shows as Battery1"):
            machine.succeed("echo 'battery 3' > /run/bumble-phone-cmd")
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez ${phonePath} org.bluez.Battery1 Percentage | grep -qx 'y 60'",
                timeout=30,
            )

        with subtest("an incoming call, answered from the desktop"):
            machine.succeed("echo 'incoming +4953112345' > /run/bumble-phone-cmd")
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'hands-free: ${phone} call from \"+4953112345\"'", timeout=30
            )
            status = phone_api("Status", "")
            print(status)
            assert '"+4953112345"' in status, status
            # The notification names the caller from the phone's contacts.
            machine.wait_until_succeeds("grep -q 'Jane Doe (+4953112345)' /tmp/notifications.log", timeout=30)
            phone_api("Answer", "s", "${phone}")
            machine.wait_until_succeeds("grep -qx answered /run/bumble-phone-hfp", timeout=30)
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'hands-free: ${phone}: call audio up (CVSD)'", timeout=30
            )
            machine.wait_until_succeeds(
                "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node"
                " | grep -q floss_call.F0_F0_F0_F0_F0_03",
                timeout=30,
            )
            print(user("wpctl status"))

        with subtest("the caller's voice reaches the default output"):
            user("timeout 4 pw-record --target testsink -P '{ stream.capture.sink = true }' /tmp/call.wav || true")
            rms, freq = tone_freq("/tmp/call.wav")
            assert rms > 0.05, f"call output is (nearly) silent: RMS {rms}"
            assert 550 < freq < 650, f"call output is not the caller's 600 Hz: {freq} Hz"

        with subtest("the default microphone reaches the phone"):
            user("sox -n -r 48000 -c 2 /tmp/mic.wav synth 30 sine 1000 gain -6")
            before = int(machine.succeed("cut -d' ' -f2 /run/bumble-phone-sco-rx"))
            user("systemd-run --user --unit=mic pw-play --target micfeed /tmp/mic.wav")
            machine.wait_until_succeeds(
                f"test $(cut -d' ' -f2 /run/bumble-phone-sco-rx) -ge {before + 16000}", timeout=30
            )
            print(machine.succeed("cat /run/bumble-phone-sco-rx"))
            user("systemctl --user stop mic.service || true")

        with subtest("the call goes through echo cancellation"):
            links = user("pw-link -l")
            print(links)
            assert (
                "floss_echo_cancel_sink:playback_FL\n  |<- floss_call.F0_F0_F0_F0_F0_03:output_FL" in links
            ), "call playback not routed through echo cancel"
            assert (
                "floss_echo_cancel_source:capture_FL\n  |-> floss_call_mic.F0_F0_F0_F0_F0_03:input_FL" in links
            ), "call microphone not routed through echo cancel"

        with subtest("hanging up from the desktop ends the call audio"):
            phone_api("HangUp", "s", "${phone}")
            machine.wait_until_succeeds("grep -qx hung_up /run/bumble-phone-hfp", timeout=30)
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'hands-free: ${phone}: call audio ended'", timeout=30
            )
            machine.wait_until_succeeds(
                "! runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000 pw-cli ls Node"
                " | grep -q floss_call.F0_F0_F0_F0_F0_03",
                timeout=30,
            )

        with subtest("a new SMS shows up as a desktop notification"):
            machine.succeed("echo sms > /run/bumble-phone-cmd")
            machine.wait_until_succeeds(
                "grep -qx 'Message from Jane Doe | Hallo vom Telefon' /tmp/notifications.log", timeout=60
            )

        with subtest("obexd's PhonebookAccess1 and MessageAccess1"):
            out = user("${dbusPython}/bin/python3 ${./obex-client.py} ${phone}")
            print(out)
            for want in [
                "size 2",
                "card 0.vcf Doe;Jane",
                "card 1.vcf Muster;Max",
                "pullall complete",
                "vcf 2",
                "pull complete True",
                "folders inbox outbox sent deleted",
                "message Jane Doe Hallo vom Telefon sms-gsm False",
                "get complete True",
                "read set",
            ]:
                assert want in out.splitlines(), f"missing {want!r}"
            machine.succeed("grep -q 'map status 0400000000000001 indicator 0 value 1' /run/bumble-phone-obex.log")

        with subtest("org.bluez.Telephony1: an app answers, dials and hangs up"):
            tel = "${phonePath}/telephony0"
            call1 = f"{tel}/call1"

            def tprop(path, iface, prop):
                return machine.succeed(f"busctl --system get-property org.bluez {path} org.bluez.{iface} {prop}").strip()

            def wait_call(state):
                machine.wait_until_succeeds(
                    f"busctl --system get-property org.bluez {call1} org.bluez.Call1 State | grep -qx 's \"{state}\"'",
                    timeout=30,
                )

            def hfp_count(word):
                return int(machine.succeed(f"grep -cx '{word}' /run/bumble-phone-hfp || true").strip())

            machine.wait_until_succeeds(
                f"busctl --system get-property org.bluez {tel} org.bluez.Telephony1 State | grep -qx 's \"connected\"'",
                timeout=30,
            )
            assert tprop(tel, "Telephony1", "BattChg") == "y 3", tprop(tel, "Telephony1", "BattChg")
            assert tprop(tel, "Telephony1", "UUID") == 's "0000111f-0000-1000-8000-00805f9b34fb"'
            answered, hung_up = hfp_count("answered"), hfp_count("hung_up")

            machine.succeed("echo 'incoming +4953112345' > /run/bumble-phone-cmd")
            wait_call("incoming")
            assert tprop(call1, "Call1", "LineIdentification") == 's "+4953112345"'
            machine.succeed(f"busctl --system call org.bluez {call1} org.bluez.Call1 Answer")
            machine.wait_until_succeeds(f"test $(grep -cx answered /run/bumble-phone-hfp) -gt {answered}", timeout=30)
            wait_call("active")
            machine.succeed(f"busctl --system call org.bluez {call1} org.bluez.Call1 Hangup")
            machine.wait_until_succeeds(f"test $(grep -cx hung_up /run/bumble-phone-hfp) -gt {hung_up}", timeout=30)
            machine.wait_until_fails(f"busctl --system get-property org.bluez {call1} org.bluez.Call1 State", timeout=30)

            out = machine.succeed(
                f"busctl --system --timeout=30 call org.bluez {tel} org.bluez.Telephony1 Dial s 'tel:+49 531 999'"
            ).strip()
            assert out == f'o "{call1}"', out
            machine.wait_until_succeeds("grep -qx 'dialed +49531999' /run/bumble-phone-hfp", timeout=30)
            wait_call("alerting")
            assert tprop(call1, "Call1", "LineIdentification") == 's "+49531999"'
            hung_up = hfp_count("hung_up")
            machine.succeed(f"busctl --system call org.bluez {tel} org.bluez.Telephony1 HangupAll")
            machine.wait_until_succeeds(f"test $(grep -cx hung_up /run/bumble-phone-hfp) -gt {hung_up}", timeout=30)
            machine.wait_until_fails(f"busctl --system get-property org.bluez {call1} org.bluez.Call1 State", timeout=30)

        with subtest("a headset opening AVRCP first while the phone is connected"):
            # The soundcore P40i after a call: it opened AVRCP before A2DP,
            # Floss put it on the sink side (the phone's), and btadapterd
            # crashed on AVRCP_OPEN. Bond it first so its UUIDs are known.
            # It has to become an output while the phone keeps the sink.
            pid = machine.succeed("pgrep -x btadapterd").strip()
            phone_gone = "journalctl -u 'btadapterd@*' | grep -c 'A2DP sink peer .*f0:03: connection state 0' || true"
            phone_drops = machine.succeed(phone_gone).strip()
            machine.succeed(
                "busctl --system call org.chromium.bluetooth /org/chromium/bluetooth/hci0/adapter"
                " org.chromium.bluetooth.Bluetooth CreateBond 'a{sv}u' 2"
                " address s ${headset} name s bumble-headset 1"
            )
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez ${headsetPath} org.bluez.Device1 Paired"
                " | grep -q true",
                timeout=60,
            )
            machine.wait_until_succeeds(
                "busctl --system get-property org.bluez ${headsetPath} org.bluez.Device1 UUIDs"
                " | grep -qi 0000110b",
                timeout=30,
            )
            machine.succeed("touch /run/bumble-headset-avrcp-first")
            machine.wait_until_succeeds(
                "journalctl -u bumble-vhci | grep -q 'avrcp: opened first'", timeout=60
            )
            # Floss opens A2DP to it after its 3 s AVRCP-without-AV timer.
            machine.wait_until_succeeds(
                "journalctl _UID=1000 | grep -q 'headset ready: ${headset}'", timeout=60
            )
            assert machine.succeed("pgrep -x btadapterd").strip() == pid, "btadapterd restarted"
            machine.fail("journalctl | grep -q 'btadapterd.*dumped core'")
            # One A2DP link per side: the phone keeps the sink.
            assert machine.succeed(phone_gone).strip() == phone_drops, "the phone's A2DP link dropped"
    finally:
        logs()
  '';
}
