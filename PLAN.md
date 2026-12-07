# Replacing BlueZ with Floss – checklist

Status: 2026-12-04. Items marked *(verify)* come from memory of the source
code and are not yet verified against the current release.

## Summary: Is a shim enough?

For the control plane yes, for audio no.

- **Control plane:** A daemon that imitates `org.bluez` and translates to
  `org.chromium.bluetooth` covers adapter, devices, pairing, battery level
  and GATT. GNOME, KDE, blueman and bluetoothctl then work mostly
  unchanged.
- **Audio:** BlueZ hands PipeWire a socket for frames it has already encoded
  (SBC, AAC, LDAC). Floss expects PCM and encodes inside the stack. This
  needs a dedicated Floss backend for PipeWire.
- Google did not build a shim in Chromium either, but a second client
  (`device/bluetooth/floss`).

Plan: **shim for the control plane + PipeWire plugin for audio + packaging.**

**Principle:** Our own components in Rust as far as possible.
- Shim: Rust + zbus.
- Audio: Rust preferred. A PipeWire client with `pipewire-rs` that creates
  the nodes itself, instead of an SPA plugin in C. To check: whether this
  is enough for latency and profile switching, or whether a thin SPA plugin
  in C is needed.
- Helper tools (pairing migration, switcher) also in Rust.

## Order (gates)

1. Build Floss, power on the adapter with `btclient` and pair a device.
   **Gate:** pairing and HID mouse work.
2. Audio prototype: minimal PipeWire plugin, A2DP source with SBC only.
   **Gate:** music on headphones without dropouts.
3. Shim for Adapter1, Device1, Agent1, Battery1.
   **Gate:** pairing through GNOME or KDE.
4. HFP with microphone, then GATT and advertising, then profiles/sockets
   for OBEX.
5. Nix derivation and NixOS module with a switch back to BlueZ.

## 1. Base: get the stack running

### Kernel and controller
- [x] HCI user channel: Floss opens the controller exclusively through
      `HCI_CHANNEL_USER`. `bluetoothd` must be stopped, the adapter must
      not be brought up by the kernel.
- [ ] Kernel mgmt tools (`btmgmt`, `hciconfig`) then no longer work;
      `btmon` should still be able to read along through the monitor
      channel *(verify)*.
- [x] Test SCO/wideband speech over the user channel. ChromeOS has btusb
      changes for this *(verify whether mainline)*.
      → Mainline btusb does not switch the alt setting; patch with HCI-Drv packets (kernel ≥ 6.16), mSBC works.
- [x] Firmware loading stays in the kernel (btintel, btrtl, btmtk): the
      controller must be initialized before Floss starts.
      → works with btmtk.
- [ ] Controller quirks: sysprops overrides from
      `/var/lib/bluetooth/sysprops.conf.d/`; adopt the override list from
      ChromeOS Flex.
- [ ] rfkill and hotplug: test btmanagerd on rfkill block, suspend/resume,
      USB unplug.

### Build and packaging
- [x] Pin to a release: There is no `android-latest-release` branch
      upstream; the pin is the tag `android-17.0.0_r2`.
- [x] Missing dependencies: libchrome, modp_b64, platform2/common-mk,
      proto_logging, vendored Rust crates.
      → all built in Nix, own Cargo.lock.
- [x] Google's `build/dpkg/floss` as a template for units and file layout.
- [x] Nix: derivation for the GN/Ninja/Cargo build plus a NixOS module that
      excludes `hardware.bluetooth`.

### System integration
- [x] systemd: `btmanagerd.service` (Type=dbus), `btadapterd@.service` per
      HCI; `Conflicts=bluetooth.service`.
- [x] D-Bus policy for `org.chromium.bluetooth.*`: which users/groups may
      control adapter and pairing.
- [x] Switcher: btmanagerd reads `/var/lib/bluetooth/bluetooth-daemon.current`
      → in the module and in try-floss.sh.
      (`floss` or `bluez`, if the file is missing: floss). `SetFlossEnabled`
      starts and stops bluetoothd through `initctl` (Upstart) – ineffective
      under systemd, the switch must go through systemd/NixOS.
- [ ] Suspend: btmanagerd hooks into ChromeOS powerd
      (`powerd_suspend_manager.rs`). The desktop needs logind inhibitor
      locks instead.
- [x] Migrate pairings: BlueZ `/var/lib/bluetooth/<adapter>/<device>/info` ↔
      → BlueZ → Floss through btmanagerd (with a fix for multiple adapter directories); not back.
      Floss `bt_config.conf`. Migration code in btmanagerd *(verify: both
      directions? built on Linux?)*.

## 2. Shim: map org.bluez to Floss

The shim takes over the bus name `org.bluez`. Main effort: BlueZ offers an
object tree with properties, Floss offers methods plus registered callback
objects. Floss interface names *(verify)*.

| BlueZ interface | Floss counterpart | Effort | Note |
|---|---|---|---|
| Adapter1 | Manager + Bluetooth | medium | Powered → Manager Start/Stop; name, discoverable, discovery |
| Device1 + ObjectManager | Bluetooth callbacks | medium | The shim maintains the object tree and PropertiesChanged itself |
| AgentManager1 / Agent1 | SSP/PIN callbacks, SetPairingConfirmation, SetPin, SetPasskey | medium | Reverse the direction: Floss calls the shim, the shim calls the agent |
| Battery1 | BatteryManager | low | Read by UPower |
| AdminPolicy1 | BluetoothAdmin | low | Allowed UUIDs |
| GattManager1, GattService1, GattCharacteristic1, GattDescriptor1 | BluetoothGatt (client/server) | high | done (Dec 6): client objects from Floss' handles, server apps, AcquireWrite/AcquireNotify (SOCK_SEQPACKET fds) |
| LEAdvertisingManager1 | Advertising sets in BluetoothGatt | medium | done (Dec 6): one advertising set per advertisement, raw AD built by the shim |
| ProfileManager1 / Profile1 | SocketManager (RFCOMM/L2CAP, returns fd) | medium–high | done (Dec 6) for RFCOMM: listen, connect, NewConnection, RequestDisconnection |
| MediaControl1, MediaPlayer1 | BluetoothMedia | medium | Bridge to MPRIS |
| Input1 | in the stack over uhid | not needed | |
| Network1 | PAN socket from `floss-pan.patch` | done | PANU to a phone's NAP; interface `bt-pan` instead of `bnep0` |
| NetworkServer1 | btif PAN NAP role | open | sharing this machine's network; not needed for tethering |
| Media1, MediaEndpoint1, MediaTransport1 | BluetoothMedia | cannot be shimmed | see audio |

### Cross-cutting
- [x] Rust + zbus; reuse D-Bus proxies from `btclient`.
      → Rust + zbus, proxies written by hand.
- [x] Paths: `/org/bluez/hciN` ↔ Floss HCI index, devices as
      `/org/bluez/hciN/dev_XX_XX_…`.
- [x] Errors: Floss status codes → `org.bluez.Error.*`.
- [x] State machine per device (callbacks can arrive before the method
      reply).
- [ ] Tests against real clients: BlueZ `test/` scripts, bluetoothctl,
      gnome-bluetooth, bluez-qt.

## 3. Audio: PipeWire backend for Floss

Originally planned as an SPA plugin `floss` next to `bluez5`; implemented as
a PipeWire client in Rust ([user/](user/)).

| Task | BlueZ + PipeWire | Floss (ChromeOS/CRAS) |
|---|---|---|
| Find devices/profiles | PipeWire reads org.bluez objects | BluetoothMedia callbacks |
| Codec negotiation | PipeWire registers endpoints | Floss in the stack |
| Encoding | PipeWire | Floss |
| Data path | L2CAP fd with encoded frames | PCM over Unix sockets under `/run/bluetooth/audio/` *(verify)* |
| HFP AT commands | PipeWire native / oFono | Floss (BluetoothTelephony) |
| SCO audio | PipeWire reads/writes SCO socket | PCM socket from Floss *(verify)* |

### A2DP and AVRCP
- [x] SPA plugin: discover devices through BluetoothMedia, one node per
      device, PCM into the Floss socket.
      → as a PipeWire client in Rust (`floss-desktop-user`), no SPA plugin.
- [x] Codec coverage in the Linux build (AAC/LDAC licenses, aptX probably
      not) *(verify)*.
      → SBC and AAC (`mmc_worker` + FFmpeg); aptX, LDAC, Opus only stubs.
- [ ] Codec choice in the UI through the Floss API.
- [x] Test the A2DP sink role (VM test `phone`).
- [x] Absolute volume (AVRCP) ↔ PipeWire volume.
- [x] Latency/delay reporting to PipeWire.
      → ProcessLatency with a controlled buffer; Delay Report if the headphones send one.

### HFP and headset microphone
- [x] Disable PipeWire's native HFP backend.
      → not needed: without BlueZ, bluez5 has nothing to do.
- [x] Test the SCO PCM path, mSBC and LC3-SWB.
      → CVSD and mSBC work; LC3-SWB untested (no headset).
- [x] Profile switch A2DP ↔ HFP when the microphone is opened.
- [x] Headsets as PipeWire devices with profiles (A2DP AAC/SBC, HFP, Off)
      for pavucontrol's "Configuration" (Dec 6; VM test `audio`,
      `floss-a2dp-codec-choice.patch`).

### LE Audio
- [ ] Check the state of LC3/Auracast in the Linux build.

## 4. Desktop integration and tools
- [ ] GNOME Settings / gnome-bluetooth: pairing dialog, agent, battery
      level.
- [ ] KDE Plasma / bluez-qt (heavy on ObjectManager).
- [ ] blueman, bluetui, bluetuith, Overskride.
- [ ] UPower (Battery1).
- [x] NetworkManager: PAN (internet over the phone) through Network1 and
      `floss-pan.patch` (Dec 6, VM test `pan`; see journal). DUN (dial-up
      over RFCOMM) not done.
- [x] PAN with a real phone (Pixel 9a): works with tethering on in the phone,
      150–160 KB/s over NetworkManager (Dec 6, see journal).
- [x] OBEX file transfer (OPP) with the phone, in both directions, from
      blueman (Dec 6, in `floss-desktop-user`; see journal).
- [x] Faster OPP: GOEP 2.0 over L2CAP with SRM and our own SDP record
      (Dec 6; 66 -> ~100 KB/s both ways, see journal).
- [ ] OPP throughput test without the keyboard connected / with Wi-Fi off,
      to confirm the radio is the limit.
- [ ] VM test for OPP (emulated phone sends and receives).
- [x] blueman-applet does not re-register its agent after a restart of the
      shim: fixed, the shim calls Agent1.Release on exit (Dec 6).
- [ ] blueman: `org.bluez.Network1` was missing, the device menu threw an
      exception for phones with NAP. Network1 exists now; check blueman again.
- [x] GATT client and server, LE advertising in the shim (Dec 6; VM test `gatt`).
- [x] AcquireWrite/AcquireNotify (fd passing) (Dec 6; VM test `gatt`).
- [x] ProfileManager1 with RFCOMM profiles (Dec 6; VM test `pan`, SPP both ways).
- [x] Pairing with passkey, numeric comparison and incoming pairing in the VM test `module` (Dec 6).
- [ ] fwupd / DFU over GATT.
- [ ] CLI: bluetoothctl over the shim; btclient directly; btmon.
- [ ] Deliberately leave out Mesh (bluetooth-meshd).

## 5. Open questions
- [x] PAN/tethering in Floss on Linux? (Wish: internet over the Pixel,
      `Network1` in the shim, NetworkManager)
      → Floss compiles PAN/BNEP and a TAP data path on Linux but never enables
      them; `floss-pan.patch` does, the shim serves Network1.
- [x] Phone audio on the laptop: A2DP sink and HFP as a hands-free unit,
      with the phone's battery level (patches `floss-a2dp-sink`,
      `floss-hf-client`; VM test `phone`, Dec 6). Open: real phone.
- [x] Echo cancellation for calls: `services.floss.echoCancel` (PipeWire
      echo-cancel, WebRTC), call streams target it (Dec 6).
- [x] AVRCP controller for the sink: the phone's player as MPRIS
      (patch `floss-avrcp-ctrl`, `mpris.rs`; VM test `phone`, Dec 6).
- [ ] Battery level of the Keychron K5 Pro: Its HID descriptor has no
      Battery Strength usage and it offers only the HID service (0x1124), so
      neither kernel `power_supply` nor Floss' BAS. Find out whether BlueZ
      ever showed it (Dec 6).
- [x] Phone book/messages (PBAP/MAP) as obexd's PhonebookAccess1 and
      MessageAccess1; new SMS as notifications, caller names in call
      notifications (Dec 6; VM test `phone`). Open: real phone.
- [x] org.bluez.Telephony1/Call1 in the shim, so phone apps written for
      BlueZ get calls (Dec 6; VM test `phone`). Open: real phone, a phone
      app on top, three-way calls on hardware.
- [x] Which codecs does the Linux build actually provide?
      → SBC, with a flag AAC.
- [x] Does SCO over the user channel need non-mainline kernel patches?
      → No, from kernel 6.16 HCI-Drv packets are enough (Floss patch).
- [ ] How stable is the Floss D-Bus API between releases (internal for
      Chrome)?
