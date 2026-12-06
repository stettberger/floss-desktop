# Journal

Findings and decisions in the order they came up, with dates. Entries are
not rewritten afterwards; what turned out differently later is further
down. [STATUS.md](../STATUS.md) summarizes the current state.

Names changed on 2026-12-06; older entries use the old ones:
`floss-bluez-shim` (`shim/`) is now `floss-desktop-system` (`system/`),
`floss-pipewire` (`audio/`) is `floss-desktop-user` (`user/`), and
`scripts/gate1.sh` is `scripts/try-floss.sh`.

## Findings from the Floss source (2026-12-04)

- **Only one adapter at a time.** Every btadapterd wants the bus name `org.chromium.bluetooth`; a second controller never starts. Irrelevant for desktops with one adapter, not for machines with a USB dongle plus an internal chip.
- `SetFlossEnabled` starts and stops bluetoothd through `initctl` (Upstart). Under systemd this goes nowhere. The module handles the switch itself and triggers the pairing migration once through `SetFlossEnabled(true)`.
- The path is `/var/lib/bluetooth/bluetooth-daemon.current`, not `/var/lib/misc/...`. PLAN.md is corrected.
- btmanagerd hooks into ChromeOS powerd for suspend. The desktop needs logind.
- btmanagerd does not start btadapterd as `btadapterd@N.service` but as `btadapterd@N_M`; the shim and the test therefore do not depend on the unit name.
- Floss has no agent for pairing: requests arrive as callbacks at all clients. The shim forwards them to the BlueZ agent.
- `SetPasskey` needs exactly 4 bytes, otherwise btadapterd crashes. The shim always sends 4 bytes.
- **Audio:** The default build has only SBC for A2DP, as a source only 44.1 kHz. AAC needs `bt_nonstandard_codecs`, the MMC daemon and FFmpeg. There is no LDAC or aptX. The stack sets the clock; PCM runs raw over `/var/run/bluetooth/audio/.a2dp_data`. HFP audio comes over `.sco_data`, mSBC and LC3 are encoded in the host.

## Differential test against bluetoothd (2026-12-05)

[nix/tests/differential.nix](../nix/tests/differential.nix): the same scenario on bluetoothd and on Floss + shim, `GetManagedObjects` compared after every step, report in `differential-report.txt` (`scripts/vm-test.sh differential`). **Status: no core differences left.** Aligned: Pairable (off by default, on with an agent), alias across power cycles and right after power-on, address/name while powered off, Class/Appearance/Icon/RSSI only when known, rejected without an agent, discovery per client (keeps running when Floss ends it itself; ends with the client). Known and only in the report:
- GATT objects (service/char/desc) are missing in the shim.
- Just Works: bluetoothd asks the agent (RequestAuthorization), Floss does not.

## What the VM test found (2026-12-04/05, fixed)

- **Ordering cycle in the module:** The shim depended on `bluetooth.target`, btmanagerd starts *after* `bluetooth.target`, the shim after btmanagerd. systemd dropped the shim job. Now `multi-user.target`.
- **Devices missing in bluetoothctl:** zbus returns `GetManagedObjects` as a HashMap in arbitrary order, bluetoothctl discards a Device1 whose adapter it does not know yet (`client/main.c: device_added`). The shim now has its own ObjectManager that returns parents before children. On real hardware this would also have swallowed devices at random.
- **Startup order in Floss:** Floss sometimes reports an adapter as "enabled" before it reports it as "present". The shim lost its state in that case; now the order does not matter.
- **Sysprops without effect:** The module wrote the file without a `[Sysprops]` section; Floss reads only keys inside it. Fixed, the VM test now sets a sysprop and checks its effect.
- **RemoveDevice came back:** After removal Floss still reports the bond state, and the shim then created the device again. Now only discovery, a connection or a pairing creates a device object.
- **Just Works asked the agent:** For a pairing started by itself, bluetoothd does not call the agent; the shim did (GNOME would have shown an unnecessary dialog). Aligned.
- **Silent failures:** If the connection to Floss failed, the shim kept running and showed a frozen tree. Now it exits and systemd restarts it.

## Gate 1 on real hardware (2026-12-05)

With [scripts/gate1.sh](../scripts/gate1.sh) (`up`/`down`/`status`): Floss and shim from the Nix store, units under `/run`, `/var/lib/bluetooth` backed up and restored on `down`, bluetoothd blocked with `mask --runtime`. MediaTek controller 0e8d:e616 (hci0).

| What | Result |
|---|---|
| Floss takes over the controller (HCI user channel, firmware) | works |
| Adapter in `bluetoothctl show`, alias = hostname | works |
| Import of the BlueZ pairings | works, since gate1 migrates only the existing adapter (see below) |
| Discovery (Classic + LE) | works |
| **Keychron K5 Pro: pairing, HID connection, typing over Bluetooth** | **works** (uhid keyboard and mouse), only after the keyboard had dropped its old pairing; with BlueZ it had the same flicker |
| Connect soundcore P40i | page timeout, the headphones do not answer (probably connected to another device); unresolved |

Found:
- **Floss migration with multiple adapter directories is random.** `migrate_bluez_devices` (mgmt/src/migrate.rs) writes `bt_config.conf` once per adapter in HashMap order and discards the devices of the others in the process. This machine has four adapter directories; on the second run only the phone of an old adapter was left. **Fixed** in gate1 and in the module: before the migration, the directories of adapters that are not present are set aside (module: to `/var/lib/bluetooth-other-adapters`).
- **Floss rejects incoming Just Works pairing itself**, without asking the shim (`bluetooth.rs: ssp_request`, admin policy `accept_ssp_request`, off by default). That is why the pairing the P40i started itself failed. **Fixed:** The shim sets the policy equal to BlueZ' Pairable (on as long as an agent is registered or Pairable was set). Not yet rechecked on hardware.
- **Floss sometimes does not report an aborted pairing** (timeout in `WAIT_LOCAL_IOCAPS`). **Fixed:** `Pair()` aborts after 90 s (AuthenticationTimeout) and cancels the bond.
- **Fixed in the shim:** `Connect()` waits for the connection and reports errors like bluetoothd (`br-connection-page-timeout`); RSSI is missing for devices out of range; agents and discovery end with their D-Bus client; Trusted/Blocked are taken over from BlueZ on first start.
- **`gate1 down`/`up` loses pairings that were made only in Floss** (`down` restores the BlueZ backup). The devices keep their key, connect by themselves and are disconnected after ~250 ms, without a pairing attempt. Remedy: put the device in pairing mode and pair again (Keychron paired again this way on Dec 5, typing works).
- Not a bug: The Keychron really is named `"Keychron K5 Pro"` with quotation marks (that is how it appears in Floss' log).
- A call to `bluetoothctl` starts bluetoothd through D-Bus activation when org.bluez is missing (it happened to me before gate1 was running).

## Audio over Floss (2026-12-05)

`floss-pipewire` ([audio/](../audio/), Rust) runs as a user service next to PipeWire. Every headset that Floss reports or that is already connected at startup becomes a PipeWire output (`Audio/Sink`, S16LE 44.1 kHz stereo). When something plays on it, it starts Floss' A2DP path (`SetActiveDevice`, `StartAudioRequest`) and pumps PCM into `/var/run/bluetooth/audio/.a2dp_data`. It fills underrun gaps with silence, because Floss does not. When the output goes silent (WirePlumber pauses it after 5 s), it stops the stream.

- **Real hardware:** soundcore P40i paired again (SSP through the shim), test tone with `pw-play` on the output is audible. 3.6 s of audio, 0.01 s of silence filled in (the start padding). Then real music (punk) through the GNOME output: sounds as it should, without dropouts.
- **VM test `audio`** (green, 8 steps): Bumble emulates a BR/EDR headset with an A2DP sink and SBC. Floss pairs it, `floss-pipewire` creates the output, `pw-play` plays on it, SBC packets arrive at the headset; pause, playing again and disconnect are checked.
- **Found and fixed:**
  - The D-Bus daemon dropped Floss' callbacks (root → the user's session). Module and gate1 now allow `org.chromium.bluetooth.BluetoothMediaCallback` for root.
  - Floss does not create `/run/bluetooth/audio`. The module does (`2770 root:bluetooth-audio`); gate1 creates it with the user's group (setgid, because Floss switches the socket to `bluetooth-audio` only if the group exists).
  - Shim: `Connect()` on a connection left over from pairing returned "already connected" without connecting profiles. bluetoothd then connects the missing profiles; the shim now does too.
- **Bumble can now do Classic** for the test: host features on the name request, BR/EDR encryption, key length. The emulated headset is pure BR/EDR without Secure Connections, otherwise Floss tries CTKD and discards the pairing.
- **Limits now:** Only SBC and only playback. Volume in software. If the PipeWire clock and the headset's clock drift apart, the backend compensates with short silence or dropped samples instead of rate adjustment.

### Microphone over HFP (2026-12-05)

- **Floss gets no SCO audio on mainline kernels.** The link comes up, but nothing flows over USB (0 bytes in 5 s): btusb does not switch the isochronous alt setting by itself in user-channel mode, and Floss asks for that through two MGMT opcodes (`0x0100`/`0x0101`) that exist only in the ChromeOS kernel. Without them Floss does not know mSBC either. **Fixed** with `nix/patches/floss-sco-hci-drv.patch`: HCI-Drv packets (`0xf1`, kernel ≥ 6.16) over the user channel, alt 2 for CVSD, alt 6 for mSBC/LC3 (details in docs/floss-audio.md, 2.2).
- **floss-pipewire:** one source `floss_input.<addr>.hfp-mic` per headset with HFP (16 kHz mono, priority below built-in microphones). When something records from it, the bridge starts the call (`StartScoCall`); what then plays into the headset's sink is downmixed and resampled into the call, because Floss allows no A2DP during that time. Afterwards back to A2DP. Whether someone is recording, the bridge counts from the links of the microphone node in the registry: the stream state is no good, because a node without links keeps running as long as its driver runs (for example when something keeps playing to the headphones). Own small resampler (windowed sinc, tests).
- **Hardware (P40i):** mSBC works, full rate, 0 underruns; after 0.4 s of settling ~0.2 % packet loss. The recording is identical to Floss' raw data except for latency (151 ms). Sound: quiet (−32 dBFS) and "metallic", hardly different with mSBC than with CVSD; almost nothing arrives above 5 kHz. This is very likely the headset (noise suppression in hands-free mode). A control test with BlueZ or a phone is pending.
- **Diagnostics:** `FLOSS_PIPEWIRE_SCO_DUMP=<file>` writes the raw data from the SCO socket to a file, `FLOSS_PIPEWIRE_SCO_DISABLED_CODECS=6` forces CVSD; Floss' debug log: `busctl --system call org.chromium.bluetooth /org/chromium/bluetooth/hci0/logging org.chromium.bluetooth.Logging SetDebugLogging b true` (shows packet loss and PLC statistics).
- **`scripts/gate1.sh update`:** install new builds without touching `/var/lib/bluetooth` (pairings stay).

### Volume (2026-12-05)

- **Hardware volume:** If the headphones support AVRCP Absolute Volume, the slider of their PipeWire output is their own volume: `SetVolume` 0..127, in a call additionally `SetHfpVolume` 0..15, mapped cubically as in bluez5. PipeWire then leaves the samples alone (`softVolumes` 1, like PipeWire's RAOP output). If the headphones report a volume (buttons, after connecting), the slider follows; a report that only confirms what we sent is ignored, so the slider does not jump back while dragging. Without Absolute Volume PipeWire adjusts as before.
- **The start volume comes from the computer.** Floss deliberately does not pass on the headphones' first volume report (`Device::HandleVolumeChanged`: the interim response only reports support; as under ChromeOS, the computer sets the volume). The bridge therefore sends the slider value when connecting, at most 50 % (cubic), so a new headset does not start at 100 %. Floss reports later changes on the headphones only for the active A2DP device; the bridge therefore makes a new headset active right away if nothing else is playing.
- **P40i:** supports Absolute Volume, steps clearly audible.
- **Remembered per headset:** Whether a headset that is already connected when the bridge starts supports Absolute Volume, Floss does not tell (no getter). The bridge remembers it per address in `$XDG_STATE_HOME/floss-pipewire/absolute-volume` (else `~/.local/state/…`); checked on the P40i after a bridge restart without reconnecting.
- **Level meters no longer start a call.** pavucontrol (and desktop settings) record from every source for the level meter; on the P40i this started a call, and music ran over SCO. Such recordings are passive (`node.passive`, the link gets `link.passive`); the bridge counts only non-passive links. PipeWire's link info carries the props only in the first report.

### AAC (2026-12-05)

- **Floss built with AAC:** `bt_nonstandard_codecs`, FFmpeg (`ffmpeg-headless`) and the MMC daemon (`mmc_service`, system bus `org.chromium.mmc.CodecManager`, sockets in `/run/mmc/sockets`), which runs the AAC encoder in a separate process. The NixOS module starts it as `floss-mmc.service` under its own user `mmc_service`; `gate1.sh` also creates the unit (as root).
- **Build patch `nix/patches/floss-aac-build.patch`:** With the flag, linking lacked the LHDC V5 stubs (file not in GN) and `getTrackBitRate` of the aptX/LDAC/Opus stubs (vtables). aptX, LDAC, Opus, LHDC remain stubs.
- **The client chooses AAC.** Floss announces AAC but negotiates only SBC with the highest priority (`btav_shim.cc`, `A2dpIntf::init`). The bridge therefore calls `SetAudioConfig(address, AAC, 44.1 kHz, 16 bit, stereo)` when connecting; Floss checks it against the headphones' capabilities and rejects it otherwise, then SBC stays. 44.1 kHz fixed, because the output delivers this PCM. `FLOSS_PIPEWIRE_CODEC=sbc` stays with SBC.
- **btadapterd needs the group `mmc_service`:** The codec sockets are `mmc_service:mmc_service 0770`, and the btadapterd unit keeps only `CAP_NET_ADMIN`/`CAP_NET_BIND_SERVICE`; root without `CAP_DAC_OVERRIDE` got "Permission denied", AAC was negotiated and did not play. The module gives btadapterd@ `SupplementaryGroups=mmc_service` (as ChromeOS does). In gate1, MMC runs as root, the socket belongs to root.
- **P40i (Dec 6):** plays AAC 44.1 kHz/16 bit/stereo, sound clear, no encoder errors in the log. In gate1, MMC runs as root, without permission problems.
- **VM test:** The Bumble headset offers SBC and AAC; the test requires the stream to start as AAC.
- **Warning "Invalid user-name bluetooth"** when loading the MMC policy: The policy allows `CodecInit` for a user `bluetooth`, which does not exist here; btadapterd runs as root, and the policy has its own section for root. Harmless.

### Latency for video (2026-12-06)

- **Fixed, reported latency:** Between output and ear there are the ring (PipeWire → pump), Floss' socket, Floss itself and the headphones. The bridge controls the ring with `pw_stream_set_rate` (adaptive resampler, like PipeWire's pulse-tunnel) to 25 ms, the pump keeps the socket at 50 ms, and the sum goes to PipeWire as `ProcessLatency`, which reports it to applications as the output's latency. Before, the ring held anything between 0 and 200 ms depending on clock drift.
- **`SIOCOUTQ` counts kernel memory, not audio:** a 10 ms block (1764 bytes) takes 4352 bytes. The pump measures this at startup on its own socket pair and factors it out.
- **Delay Report:** Floss hands it out through `GetPresentationPosition` (the bridge asks every second); the P40i sends none (0). Without a report the bridge assumes 150 ms for the headphones (`FLOSS_PIPEWIRE_HEADSET_DELAY_MS`). Not measured yet.
- **VM test:** Ring target there is 80 ms (`FLOSS_PIPEWIRE_RING_TARGET_MS`); the test requires ±8 ms for 30 s (with the wrong sign the controller would run away within seconds) and a `ProcessLatency` of 260–330 ms. P40i: ring at 25 ms after ~10 s, socket 47 ms.

### Findings on 2026-12-06 (fixed, as far as in the bridge)

- **pavucontrol started calls:** Its level meters ("Peak detect") are not passive links here, but streams with `stream.monitor = true`. The bridge now also binds recording streams and does not count links to monitor or passive streams.
- **Failed call start blocked Floss:** If SCO did not come up ("hfp audio connecting" without end), the bridge wanted to go back to A2DP; Floss' `SetActiveDevice` waited for the half-finished call and blocked the whole media interface until btadapterd was restarted. The bridge now calls `StopScoCall` when a call does not come up.
- **SCO flaky on the MediaTek chip:** Once the setup hung, once mSBC ran for 19 s, then `btusb: urb submission failed (90)` (EMSGSIZE) and a controller reset. On Dec 5 mSBC ran stably. Open; needs a btmon capture.
- **Start lost during codec switch:** If something is already playing when connecting, `StartAudioRequest` arrived while Floss was rebuilding the stream after `SetAudioConfig`; btif_av drops START in the RECONFIGURING state, Floss never read. The bridge waits 1 s after `SetAudioConfig`; in addition the pump exits when Floss reads nothing for 3 s, and the bridge restarts.

### Duplicate keystrokes (2026-12-06, unresolved)

- **Symptom:** The Keychron K5 Pro (BR/EDR HID) repeated characters ("Hallo Welttttttttt"), also without audio. The kernel's automatic key repeat kicked in, because the key release arrived 0.5–1.4 s too late.
- **Measurement without root:** The keyboard's uhid device (`/dev/hidrawN`) is readable by everyone; a small logger with timestamps per report is enough. Complemented by btmon (sudo).
- **Finding:** The reports already arrived batched at the HCI, up to 12 with 0 ms spacing, and the batches lay on a fixed grid of 1952.0 ms. This is not a multiple of the sniff interval (7.5 ms). Floss sent no command in the pauses; controller or keyboard held the packets back.
- **Ruled out:** the headphones (same without the P40i), USB autosuspend (never active), the role (`bluetooth.core.classic.preferred_role=peripheral` takes effect, but the keyboard itself demands the role switch), sniff subrating (with `HidSSRMaxLatency = 0` Floss sends none, the grid stayed), Floss' uhid path, the AAC build. The Floss start of the old and the AAC build sends controller and keyboard the same commands one by one.
- **Gone** after a full restart of the stack (`gate1.sh _update`: btmanagerd, shim, MMC, btadapterd) at 12:12; has stayed away since, also with the AAC build and MMC on or off. Several restarts of btadapterd alone before that did not help. The state arose some time after 10:54 (update to the AAC build) and before ~11:40; at 11:16 there was a controller reset after `urb submission failed (90)` during SCO setup.
- **Side finding:** On Linux Floss reads its quirk database from `/var/lib/bluetooth/interop_database.conf`; neither the module nor gate1 put it there, so the quirks from `system/conf/interop_database.conf` were not active. Now the module (tmpfiles) and gate1 link the file from Floss' sources to that location.

### Pairing through "Connect" (2026-12-06)

- **Pixel 9a could not be connected from blueman:** blueman called `Device1.Connect` on the unpaired phone; the shim passed it on as `ConnectAllEnabledProfiles`, Floss tried the profiles without a bond (only AvrcpController), nothing happened, and 30 s later Floss discarded the device. bluetoothd pairs in that case, because the remote device demands authentication when the profile is set up. The shim now, on `Connect`/`ConnectProfile` to an unpaired BR/EDR device (has a device class, no link), first pairs through the agent and then connects.

### File transfer (OBEX OPP, 2026-12-06)

- **Why not obexd:** obexd's client opens RFCOMM through kernel sockets, its server registers through bluetoothd's `ProfileManager1`; under Floss neither works (no kernel Bluetooth sockets, the host stack runs in userspace).
- **Approach:** `floss-pipewire` (the session part of the later `floss-desktop`) offers `org.bluez.obex` with obexd's object layout (ObjectManager `/`, Client1, Session1, ObjectPush1, Transfer1, AgentManager1). The connections come from Floss' SocketManager: `ListenUsingRfcommWithServiceRecord("OBEX Object Push", 0x1105)` with an `Accept` without timeout for incoming ones, `CreateRfcommSocketToServiceRecord` for outgoing ones (Floss does the SDP search). OBEX itself (CONNECT, PUT, DISCONNECT) is our own Rust code. gate1 masks obexd's user unit until `down`, because otherwise obexd holds the name.
- **Stumbling block:** In the `BluetoothSocket` dict, `fd` is an `Option<File>`, so wrapped once more in `{"optional_value": h}` (like every `Option` in Floss' D-Bus projection).
- **Policy:** btadapterd (root) calls `SocketManagerCallback` in the user's connection; like the media callback, this needs an allowance in the system bus policy.
- **Pixel 9a:** Laptop → phone (8 KB) and phone → laptop (photo, 3.8 MB) worked; blueman asked through its agent, accepted the file and moved it to its folder (`org.blueman.transfer shared-path`). Incoming only **66 KB/s** (57 s). Floss' RFCOMM sockets have MTU 1007; Android and obexd use GOEP 2.0 over L2CAP (large packets, SRM) for OPP when the SDP entry names an L2CAP PSM. Floss can create such an OPP entry (`CreateSdpRecord` with `BtSdpOpsRecord`) and open L2CAP sockets; that would be the way to more speed. Incidentally, A2DP to the headphones was running.

### File transfer over L2CAP (GOEP 2.0, 6.12.2026)

- **Setup:** floss-pipewire opens an RFCOMM listener without its own SDP record (`ListenUsingRfcomm`, flags encrypt|auth|no-SDP; with no-SDP and without a UUID btif would dereference a null UUID, Floss passes zeros) and an L2CAP listener (`ListenUsingL2capChannel`, dynamic PSM, ERTM). Channel and PSM arrive in `OnIncomingSocketReady` as Floss `Option`s. One OppServer record names both (`Bluetooth.CreateSdpRecord`; Floss adds GoepL2capPsm 0x0200 when `l2cap_psm` is set). The handle comes back through `BluetoothCallback.OnSdpRecordCreated`, which needs another policy line (root may send `org.chromium.bluetooth.BluetoothCallback`). Floss keeps records of clients that went away, so the handle and the btadapterd it belongs to go to `$XDG_RUNTIME_DIR/floss-pipewire-opp-sdp`, and the next start removes a stale record.
- **Sending:** `Bluetooth.SdpSearch(device, OPP)` answers through `OnSdpSearchComplete` with OppServer records; with a PSM, `CreateL2capChannel`, else RFCOMM as before. The Pixel's OPP record has one.
- **SRM** (Single Response Mode, headers 0x97/0x98): both sides ask for it on L2CAP; the Pixel grants it, and it uses it when it pushes to us.
- **Floss' L2CAP sockets are stream sockets on Linux;** Floss cuts what we write into SDUs of at most the peer's MTU (8191 from the Pixel; a 64 KiB OBEX packet becomes 8 SDUs plus 7 bytes). OBEX packet size is therefore not bound to the MTU; we advertise 0xFFFF.
- **Pixel 9a:** phone -> laptop 3.8 MB in 37 s (was 57 s over RFCOMM), laptop -> phone 4 MB in 36-41 s: about 100-110 KB/s. The Pixel refuses unknown file types with 0xCF Unsupported Media Type (a `.bin` test file); that is Android.
- **Where the rest goes (btmon during laptop -> phone):** I-frames of 1010 bytes (ERTM MPS; window 10, Floss' defaults for sockets, the same on Android); the phone acknowledges every 2-4 frames. 296 pauses over 30 ms, about 13 s of 36 s; 254 of them end with Number of Completed Packets, i.e. the host waits for the controller to get packets out, not for the peer or for Floss. Without them it would be about 170 KB/s. Suspects: Wi-Fi coexistence on the MediaTek combo chip and the Keychron's 7.5 ms sniff interval cutting into 5-slot packets. Not tested.
- **gate1:** `update` stopped floss-pipewire before asking for the sudo password; a forgotten password left file transfer down. It now asks first (`sudo -v`).


## Renamed (2026-12-06)

The two parts are now named after what they are: floss-bluez-shim became **floss-desktop-system** (`system/`), floss-pipewire, which by now also does file transfer, became **floss-desktop-user** (`user/`). Module options `services.floss.desktopSystem` and `services.floss.desktopUser`; the old `bluezShim` and `audio` options still work as aliases. scripts/gate1.sh became **scripts/try-floss.sh**; it moves `/var/lib/floss-gate1` to `/var/lib/try-floss` and removes the old unit and policy files on the next `up`/`update`/`down`. The remembered volumes move from `~/.local/state/floss-pipewire` on first start. Entries above keep the old names.


## Phone audio: music and calls (2026-12-06)

- **What Floss has:** A2DP sink (`btif_av` sink role, `btif_a2dp_sink`) and the HFP hands-free client (`bta/hf_client`, `btif_hf_client`) are compiled into the Linux build, but nothing in Floss' Rust layer starts or exposes them; the sink's audio output on Linux is an empty stub (`btif_avrcp_audio_track_linux.cc`) and six places in the sink are gated behind `__ANDROID__`.
- **Route:** two narrow C++ patches instead of Rust bindings and D-Bus API in btadapterd, each serving a Unix socket in `/run/bluetooth/audio` (group `bluetooth-audio`); everything above that in `floss-desktop-user` (Rust).
  - `floss-a2dp-sink.patch`: with sysprop `bluetooth.profile.a2dp.sink.enabled`, `BtifAvSource::Init` also starts the sink (Floss' source/sink coexistence mode; the sink sets its first source peer active on its own). The "audio track" writes decoded PCM to `.a2dp_sink_data`: 24-byte header (magic, rate, bits, channels, phone address), then S16LE; a slow reader loses buffers, never stalls the stack.
  - `floss-hf-client.patch`: with sysprop `bluetooth.profile.hfp.hf.enabled`, `HeadsetInterface::Init` (the audio gateway) also starts the HF client (`floss_hf_client.cc`), which turns its callbacks into text lines on `.hf_client` and takes commands (connect, audio, answer, hangup, dial, dtmf, volume, query_calls, chld). **Pitfall:** the HF client hard-codes SCO "offload" (data over the PCM pins) for every codec; on Linux that has to be HCI, as for the gateway, else no call audio. With HCI, call audio uses the same `.sco_data` path as headset calls, so the SCO thread is shared.
- **floss-desktop-user:** `phone.rs` (music: playback stream `floss_phone.<addr>`, role Music, named after the phone's alias from the shim), `hf.rs` (calls: playback `floss_call.<addr>` + capture `floss_call_mic.<addr>`, role Communication; battery via `BatteryProviderManager.SetBatteryInfo` with a `BatteryProviderCallback`, which needs another system-bus policy line; notifications with Answer/Decline; `org.floss_desktop_user.Phone1`). `floss-desktop-system`: `Device1.Connect`/`Disconnect` on a phone (HFP AG UUID) also tells the HF client, since `ConnectAllEnabledProfiles` leaves that role out.
- **VM test `phone`:** Bumble phone with A2DP source (SBC from ffmpeg) and HFP AG. Bumble quirks: `send_cli_notification` sends the number unquoted (`+CLIP: +49…,145,,,,`), which Floss rightly does not parse, so the test sends its own line; closing and reopening the AVDTP stream hung, so the test phone suspends and restarts like a real phone does. A playback stream cannot target a PipeWire source, so the test microphone is a null sink looped back as a source.
- **Open:** a real phone (Pixel 9a); echo cancellation; phone call and headset call at the same time.

## The phone's player as MPRIS (2026-12-06)

- **What Floss has:** the AVRCP controller (`btif_rc` ctrl interface, `btrc_ctrl_callbacks_t`) is compiled in; on Android the Java layer initialises it, on Linux nobody does. `bta_av` already opens AVRCP as controller towards a source peer ("Local a2dp sink connecting as avrcp controller") once the sink is up, so it only needs `init()` and callbacks.
- **Route:** `floss-avrcp-ctrl.patch`, applied after the HF client patch since it shares its `FlossLineServer`: started right after the sink in `btif_av.cc`, serves `.avrcp_ctrl` (connection, status, position, track/attr/track_end lines; commands `key ADDR play|pause|…` as pass-through press+release and `refresh ADDR`). Absolute volume from the phone is accepted, the desktop keeps its own mixer. Floss' Rust AVRCP target for headsets stays as it was (the `audio` and `module` tests pass).
- **floss-desktop-user:** `mpris.rs`: per phone its own session-bus connection with name `org.mpris.MediaPlayer2.floss_<addr>`, `Player` with PlaybackStatus, Metadata (xesam title/artist/album/genre/trackNumber, mpris:length) and Position, and Play/Pause/PlayPause/Stop/Next/Previous.
- **VM test:** the Bumble phone got an AVRCP target. Bumble 0.0.236's target does not answer GetElementAttributes (PDU 0x20); the test subclasses `avrcp.Protocol` for it (the PDU assembler binds `_on_command_pdu` at construction, so patching the instance does not work). Play status follows the A2DP stream, pass-through keys go to `/run/bumble-phone-keys`.
- **Host load:** the `audio` test's latency and silence checks fail at a host load of 15–18 (the VM gets starved) and pass at load 1, with the same code.

## Echo cancellation for calls (2026-12-06)

- `services.floss.echoCancel` (default: with `phoneAudio` and PipeWire) adds `libpipewire-module-echo-cancel` with WebRTC AEC as `floss_echo_cancel_sink`/`floss_echo_cancel_source`. Noise suppression and gain control are off, so steady tones (and the VM test) pass unchanged. Both nodes have priority 1, so neither becomes a default device. The capture side is passive, so the microphone opens only during a call.
- The call streams in `pw.rs` set `target.object` to that pair. Without the pair (try-floss.sh, other distributions), WirePlumber falls back to the default devices. Headset calls are untouched: the headset's own microphone has no echo path through the laptop.
- VM test `phone` checks the links (call → echo-cancel sink, echo-cancel source → call microphone); the 600 Hz and 1 kHz tone checks still pass through it. How well it cancels on real speakers is untested.

## GATT and advertising in the shim (2026-12-06)

- **Client:** Floss' GATT API is client-id based. The shim registers one
  client per adapter and keeps BlueZ' path layout (`serviceXXXX/charYYYY/
  descZZZZ`, characteristic named by its declaration handle = value handle
  − 1); the differential test shows the same paths as bluetoothd.
- **Service handles are 0.** BTA fills `attribute_handle` only for
  characteristics, descriptors and include declarations, and Floss' `from_db`
  passes that on for services. The shim derives the service handle from the
  first declaration inside it (no Floss patch needed).
- **Connect race:** Floss reports the GATT connection before the ACL
  (`DeviceChanged`). bleak checks `Connected` right after `Device1.Connect`
  returns and gave up; Connect now waits up to 5 s for the ACL, as
  bluetoothd only answers once `Connected` is true.
- Floss once closed our client right after opening it while the link stayed
  up (`OnClientConnectionState(false)`, status 0, no stack log). The shim
  attaches again opportunistically if the LE link is still there.
- **bluetoothctl 5.87 crashes** (NULL `strcasecmp` in `find_ctrl`) when
  `LEAdvertisingManager1` comes before `Adapter1` in `GetManagedObjects`.
  The shim now sorts interfaces per object.
- `RegisterForNotification` in Floss only registers locally; the shim writes
  the CCCD itself. bleak 3 uses StartNotify, so AcquireNotify/AcquireWrite
  are left out for now.
- **Server and advertising:** `GattManager1.RegisterApplication` reads the
  app's objects, adds one Floss service per GattService1 (a CCCD is added
  for notify/indicate characteristics) and forwards reads, writes and CCCD
  changes to the app; `Value` changes become notifications.
  `LEAdvertisingManager1` builds the raw AD itself and starts one Floss
  advertising set per advertisement (legacy when it fits 31 bytes).
- VM test `gatt`: bleak and bluetoothctl against a Bumble peripheral; a
  dbus-fast server app with advertisement against a Bumble central.
- The `differential` test sometimes fails on `Adapter1.Alias` right after
  power-on (Floss' "Floss" before the shim's alias); it does so on
  `35557f0` too.

## Internet over a phone (PAN, 2026-12-06)

- **What Floss has:** PAN and BNEP (`system/stack/pan`, `system/stack/bnep`) and btif's PAN layer with a TAP data path (`btif/src/btif_pan.cc`) are compiled into the Linux build; the stack runs `PAN_Init` and `btif_pan_init` when Bluetooth comes up. But `btif_pan_init` only enables PAN once the PAN interface's `init()` was called, which on Android is the Java layer's job; Floss' Rust topshim has no PAN profile, so on Linux PAN never registered (no PANU SDP record, `BTA_PanOpen` refused). The TAP clone device is opened at Android's `/dev/tun`.
- **Route:** as for HF client and A2DP sink: a narrow C++ patch, the rest in our Rust daemons. `nix/patches/floss-pan.patch` (only `btif_pan.cc`): on Linux `btif_pan_init` calls `init()` itself (sysprop `bluetooth.profile.pan.panu.enabled`, default true), falls back to `/dev/net/tun`, and serves PAN on `/var/run/bluetooth/pan` (root, 0600) with lines `connect ADDR` / `disconnect ADDR` and `connection ADDR STATE STATUS LOCAL_ROLE REMOTE_ROLE IFNAME`. A connection that comes up without a TAP interface (no CAP_NET_ADMIN) is reported as failed and closed.
- **Forwarding fix:** btif sends a unicast frame from the TAP only to a connection whose peer address or *first learned source MAC* matches the destination (written for the NAP role with several PAN users). As PAN user, frames to any other MAC of the phone's network were dropped. The patch sends them to the one access point, as bluetoothd's bnep does. The VM test gives the phone's network a MAC other than its Bluetooth address to cover this.
- **Shim:** `system/src/pan.rs` talks to the socket (reconnects when btadapterd restarts, reports connections gone when it leaves). `org.bluez.Network1` on every device whose UUIDs contain NAP (0x1116): `Connect("nap"|UUID)` pairs first if needed, waits for Floss and returns the interface; `Disconnect`; `Connected`, and `Interface`/`UUID` only while connected, as in bluetoothd. GN and PANU as remote role: NotSupported (btif has no GN).
- **Interface name `bt-pan`** (Floss' `TAP_IF_NAME`), not `bnep0`. NetworkManager takes the name from Connect's reply and does not mind; it is a TAP device, so `ip link` shows it as such.
- **No module change needed:** btadapterd runs as root with CAP_NET_ADMIN in its bounding set and without PrivateDevices.
- **VM test `pan`:** Bumble has no BNEP; `nix/tests/bumble-nap.py` is a minimal NAP (setup and filter requests, all four Ethernet packet types, extension headers) bridged to a TAP interface that the test moves into a network namespace with 192.168.44.1 and dnsmasq. Green: Connect returns `bt-pan`, ping in both directions, Disconnect removes the interface, NetworkManager's `bluetooth panu` profile gets 192.168.44.34 over DHCP and pings, `connection down` closes PAN.
- **To try with a phone:** `scripts/try-floss.sh update` (the patch is in `nix/pkgs/floss.nix` since the merge), pair the phone, turn on Bluetooth tethering on the phone, then `nmcli device` shows the phone as `bt`; `nmcli device connect <phone address>` (or GNOME Settings → Network) connects. Check `ip addr show bt-pan` and `journalctl -u 'btadapterd@*' | grep PAN`.

## After the merges (2026-12-06)

- `floss-pan.patch` is now in `nix/pkgs/floss.nix`, after the phone patches; the `pan` test uses the regular build.
- **btadapterd aborted on every power-off** since the HF client patch: the `FlossLineServer`s are static objects, btadapterd exits without calling their cleanup, and destroying a joinable `std::thread` calls `terminate()` (seen as a core dump in the `differential` test). `~FlossLineServer()` now stops the thread.
- All six VM tests pass on main: module, differential, audio, phone, gatt, pan. The `differential` test's occasional `Adapter1.Alias` difference after power-on is not understood yet; the test now runs the shim with debug logging to catch it.

## PAN with the Pixel 9a (2026-12-06)

- **Drops at once:** Floss reports the connection up (`bt-pan`), and the phone sends an L2CAP disconnect within a second. That is Android's PAN service with Bluetooth tethering off. After turning it on in the phone: NetworkManager gets DHCP, and traffic flows.
- **Speed:** downloads of 1–2 MB ran at 81–120 KB/s with the Keychron connected and at 154–159 KB/s without it. btmon (in the user channel's monitor) showed packet type mask 0xcc18 (EDR allowed, 5 slots). RX fragments are 1021 bytes, a 3-DH5 payload, with mostly 8–20 ms between them. The phone is central (role change at setup; an Android NAP requires it). The link is in active mode, not sniff. So the limit is scatternet scheduling on the MediaTek controller, and the keyboard's 7.5 ms interval costs about a third. The ~100 KB/s of OPP has the same cause.
- Without NetworkManager (`Network1.Connect` alone) there is no DHCPv4, only IPv6 from the phone's router advertisement.

## GATT server apps as an ordinary user (2026-12-06)

- The `gatt` test now runs its application as a user under dbus-daemon. Root's callbacks into the app (ReadValue, GetManagedObjects, Release) pass without extra policy lines under both dbus-daemon and dbus-broker. bluetoothd's `bluetooth.conf` allows them explicitly, but here that is not needed.

## Phone audio with the Pixel 9a (2026-12-06)

- Music from the Pixel played as `floss_phone.<addr>`, and MPRIS showed title and artist. A call ran 41 s in mSBC (16 kHz): 40.8 s of voice in, no silence filled in, no microphone data dropped.
- **Crash right after:** the soundcore P40i connected (A2DP service search for it), and btadapterd took SIGSEGV on `bt_main_thread` in `BtifAvStateMachine::StateIdle::ProcessEvent` ← `btif_av_handle_event` (null pointer). The phone's A2DP sink link was up at the time. That points to source/sink coexistence (the headset's events in the sink's peer list, or the reverse), which `floss-a2dp-sink.patch` turns on. Core dump on the laptop: `coredumpctl info 2332361`.

## A2DP crash with phone and headset (2026-12-06)

- **Cause:** in coexist mode (source and sink side by side) a peer whose role AVDTP has not told yet goes to a side guessed from the connection counts in `btif_av_handle_both_peer`. When a headset opens AVRCP first while the phone holds the sink side, the guess puts the headset on the sink side. That side is full ("Cannot connect as sink: too many connections"), and the "too many" branch calls `BTA_AvCloseRc(p_data->rc_open.rc_handle)`. The second event there, `AVRCP_OPEN` from `btif_av_connect_sink_delayed`, carries no data, so btadapterd dereferenced a null pointer.
- **Fix, `nix/patches/floss-a2dp-coexist.patch`:** the "too many" branches close AVRCP only for `RC_OPEN` with data. When the role is still unknown, `btif_av_handle_both_peer` asks the device's stored UUIDs first: only Audio Sink means the source side, only Audio Source means the sink side. The guess from connection counts remains for devices that have both or neither.
- **One link per side:** `AllowedToConnect` of each side counted the other side's peers against one shared limit of 1 (Android's coexist mode allows one A2DP device in total). With the crash gone, the headset was then refused while the phone held the sink. The patch counts only each side's own peers, so a phone can play to the desktop while the desktop plays to a headset.
- **VM test:** the `phone` test pairs an emulated headset while the phone streams, and the headset opens AVRCP before A2DP. Without the patch btadapterd segfaults in `StateIdle::ProcessEvent`, as on the laptop; with it the headset becomes a PipeWire output, and the phone's A2DP link stays up.
- **Bumble:** its controller refuses a BR/EDR Create Connection with CONTROLLER_BUSY while an LE connection is pending. Floss keeps an LE background connection to every bonded phone (its battery GATT client), so `bumble-vhci.py` hides the pending LE connection from the classic page, as real controllers allow.

## blueman's agent after a shim restart (2026-12-06)

- blueman-applet watches the `org.bluez` name. When it vanishes, the applet drops its agent without unregistering its D-Bus object ("At this point bluez already called Release on the agent"); the object goes away only in its `Release` handler. When the name returns, exporting a new agent at the same path fails, so the applet had no agent until it was restarted.
- bluetoothd calls `Agent1.Release` on every agent when it exits. The shim now does the same on SIGTERM and SIGINT (no reply expected). A crash still skips it; then only restarting blueman-applet helps.

## ProfileManager1, AcquireWrite/AcquireNotify, pairing tests (2026-12-06)

- **ProfileManager1** sits on Floss' SocketManager: `ListenUsingRfcomm` publishes the SDP record (Floss writes it from UUID and name, so `ServiceRecord` is ignored), `OnIncomingSocketReady` → `Accept` → `OnHandleIncomingConnection` hands the fd to `Profile1.NewConnection`; `ConnectProfile` with a registered UUID uses `CreateRfcommSocketToServiceRecord`. Floss' `Option<T>` arguments are dicts with `optional_value`. Profiles leave with their client and with the adapter; the shim calls `Release` on exit. L2CAP-only profiles (PSM, no channel) get NotSupported.
- **AcquireWrite/AcquireNotify** return one end of a `SOCK_SEQPACKET` socketpair and the link MTU, as bluetoothd does. Each packet on the write socket becomes a write without response; notifications go to the notify socket as well as to `Value`. Closing the socket ends notifications. bleak uses AcquireNotify when `use_start_notify` is off.
- **Pairing tests:** Bumble plays three BR/EDR devices (DisplayYesNo, KeyboardOnly, and one that pairs on its own). The test agent logs the passkey it shows and the number it confirms; the devices log what they compare or type, and the test checks both match.

## Headsets as PipeWire devices with profiles (2026-12-06)

- `floss-desktop-user` exports one SPA device per headset (`floss_card.<addr>`, `media.class` `Audio/Device`) with `pw_core_export(…, "Spa:Pointer:Interface:Device", …)`; its sink and microphone carry `device.id`, so pavucontrol and wpctl group them under it. The device's params are `EnumProfile` and `Profile`: off, a2dp-sink-aac (only when the headset took AAC), a2dp-sink-sbc, headset-head-unit (only with HFP).
- Floss runs the audio path, so the device only reports: during a call the active profile is HFP with `save` false, otherwise the codec in use.
- A profile set with `save` (pavucontrol) pins the headset: HFP runs SCO whenever something plays or records, A2DP never starts a call, Off keeps it silent. A2DP SBC/AAC switches the codec with `SetAudioConfig` (codec index 0 or 1) after stopping the stream. WirePlumber's own choice on a new device comes without `save`; an A2DP profile then picks only the codec, and switching stays automatic.

## Contacts and messages (PBAP, MAP) (2026-12-06)

- Floss has neither: Android implements PBAP and MAP in its Java Bluetooth app. `floss-desktop-user` does the client side on the OBEX code of file transfer: `PhonebookAccess1` (Select, PullAll, Pull, List, Search, GetSize) and `MessageAccess1` with `Message1` objects (SetFolder, ListFolders, ListMessages, Get, Read/Deleted, PushMessage, UpdateInbox), as obexd names them. The OBEX client gained Target/ConnectionId, GET (with SRM), SETPATH and application parameters.
- New messages: we publish a MAP notification server (MNS, RFCOMM with an SDP record from Floss' `ListenUsingRfcommWithServiceRecord`) and register with SetNotificationRegistration. The phone connects back and PUTs event reports; a NewMessage in the inbox is fetched (bMessage) and shown as a notification, and becomes a `Message1` object.
- Without an app asking: when a phone's hands-free link comes up, the phonebook is pulled once (names and numbers; numbers compared by their last nine digits) for the caller's name in call notifications, and a MAP session with notifications stays open while the phone is connected. FLOSS_DESKTOP_USER_PHONE_DATA=off turns that off.
- **VM test:** the emulated phone in `bumble-vhci.py` serves PBAP and MAP over RFCOMM. Bumble accepts DLCs only on multiplexers it did not open; Floss opens PBAP and MAP on the multiplexer the phone opened for HFP (odd DLCIs), so the test patches `Multiplexer.on_mcc_pn` to accept those.

## Telephony1 and Call1 (2026-12-06)

- bluetoothd 5.81+ offers a phone's calls as `org.bluez.Telephony1` at `<device>/telephony0` (experimental there, `-E`) and one `org.bluez.Call1` per call at `telephony0/call<index>`. Phone apps written for BlueZ need it; without it they show no telephony.
- The shim (`system/src/hf.rs`, `telephony.rs`) reads the same HF client socket as `floss-desktop-user`; the socket serves any number of clients. `floss-desktop-user` keeps call audio, notifications and `Phone1`; `FLOSS_DESKTOP_USER_CALL_NOTIFICATIONS=off` leaves the notifications to an app.
- Calls: with Enhanced Call Status (all current phones) every change of call, callsetup, callheld, CLIP or call waiting asks the phone with AT+CLCC, and that list becomes the Call1 objects. Floss reports no end of the list (the `current_calls_end` the patch documents is never sent), so the reader takes it as complete 300 ms after the last line. When all indicators are 0 the calls are gone without asking. Phones without ECS: calls inferred from the indicators.
- Methods map to the HF client: Dial → ATD (returns the next outgoing call the phone lists; an error result fails it), Answer → ATA (a waiting call: CHLD=2), Hangup → CHUP, CHLD=0 for waiting/held, CHLD=1x with ECC for one of several calls; SwapCalls/HoldAndAnswer CHLD=2, ReleaseAndAnswer/ReleaseAndSwap CHLD=1, HangupHeld CHLD=0, CreateMultiparty CHLD=3, SendTones one AT+VTS per tone. A gone call gets State "disconnected" before it is removed, as in bluetoothd.
- **VM test:** the Bumble phone now lists its call for AT+CLCC and takes ATD (dialing, then alerting). `phone` answers and hangs up an incoming call over `Call1` and dials over `Telephony1.Dial`.
