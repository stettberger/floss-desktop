# Status

Branch `main` (until 2026-12-06 `wip/nix-build`); nothing is pushed. How it got here, with all
findings: [docs/journal.md](docs/journal.md).

## Components

| Component | Status | Verified by |
|---|---|---|
| Sources | Floss pinned to `android-17.0.0_r2`, helper repos pinned to the revisions from `build.py` and the dpkg scripts ([nix/sources.nix](nix/sources.nix)) | `nix build` |
| **Floss** (btmanagerd, btadapterd, btclient, MMC codec service) | builds in Nix: `nix build .#floss`, with AAC (FFmpeg); about 20 minutes, an hour more the first time for abseil/protobuf | VM tests, hardware |
| NixOS module `services.floss` | Units, D-Bus policy, sysprops, quirk database, one-time import of the BlueZ pairings, shim, MMC, `floss-desktop-user` as a user service ([nix/module.nix](nix/module.nix)) | VM tests |
| Shim `org.bluez` ([system/](system/)) | ObjectManager, Adapter1, Device1, AgentManager1/Agent1, Battery1; GATT client (GattService1/Characteristic1/Descriptor1 of remote devices: read, write, notify), GattManager1 (GATT server for local apps), AcquireWrite/AcquireNotify, LEAdvertisingManager1; ProfileManager1 (RFCOMM profiles); Network1 (internet over a phone, PAN user) with `floss-pan.patch`; Telephony1 and Call1 (calls of a phone over hands-free) on Floss' HF client socket | 48 unit tests, VM tests `module`, `differential`, `gatt`, `pan`, comparison with bluetoothd, hardware (PAN with a Pixel 9a) |
| `floss-desktop-user` ([user/](user/)) | one PipeWire device per headset with profiles (A2DP AAC/SBC, HFP, Off), an output (AAC, else SBC) with fixed, reported latency and hardware volume, and with HFP a microphone input (call over SCO, mSBC/CVSD); file transfer (OBEX OPP, both directions, RFCOMM and L2CAP with SRM), the phone's contacts (PBAP) and messages (MAP, new ones as notifications) as `org.bluez.obex`; from a phone: music as a playback stream, calls (caller to the default output, default microphone to the phone), battery level to Floss' BatteryProviderManager, incoming-call notification with the caller's name, `org.floss_desktop_user.Phone1` (Answer, HangUp, Dial, SendDtmf, SetAudio, Status) on the session bus | 49 unit tests, VM tests `audio`, `phone`, hardware (headsets) |
| try-floss ([scripts/try-floss.sh](scripts/try-floss.sh)) | Floss instead of BlueZ on a normal system, without installation; `up`, `update`, `down`, `status` | MediaTek 0e8d:e616 |

**Tested hardware:** MediaTek controller 0e8d:e616 (kernel ≥ 6.16 for
SCO), Keychron K5 Pro (typing over Bluetooth), soundcore P40i (AAC,
volume, microphone with mSBC), Pixel 9a (pairing, files in both
directions).

## Tests

- **Unit tests:** `cargo test` in `system/` and `user/`.
- **VM tests** (`scripts/vm-test.sh [module|differential|audio|phone|gatt|pan]`, log in
  `vm-test-*.log`): Bumble emulates controller and remote devices on
  `/dev/vhci`.
  - `module`: power, address, alias, LE discovery, LE pairing, disconnect,
    RemoveDevice with an unmodified `bluetoothctl`.
  - `differential`: the same against bluetoothd, `GetManagedObjects`
    compared after every step; no core differences (report in
    `differential-report.txt`).
  - `audio`: headset with A2DP (SBC, AAC), AVRCP and HFP; playback as
    AAC, latency control, pause, volume in both directions,
    level meters do not start a call, call with audio in both directions,
    bridge restart, disconnect.
  - `phone`: emulated phone with A2DP source and HFP audio gateway:
    music reaches the default output (440 Hz measured), the stream goes
    and comes back with pause/play, the MPRIS player shows title, artist
    and play status, MPRIS Pause/Play reach the phone, HFP connects, battery 3/5 appears as
    `Battery1` 60 %, an incoming call with caller ID is answered over
    `Phone1.Answer`, caller (600 Hz) reaches the output, a test microphone
    (1 kHz) reaches the phone, both call streams run through the
    echo-cancel pair, `Phone1.HangUp` ends the call audio.
  - `gatt`: a Bumble LE peripheral is read, written (with and without
    response) and notified through `org.bluez`, with an unmodified bleak and
    with `bluetoothctl`'s `gatt` menu; `bluetoothctl advertise` and a
    BlueZ-style GATT server application (`GattManager1`,
    `LEAdvertisingManager1`) are seen, read, written and subscribed by a
    second Bumble device.
  - `pan`: emulated phone with a BNEP network access point (own NAP in
    [nix/tests/bumble-nap.py](nix/tests/bumble-nap.py), Bumble has no
    BNEP); `Network1.Connect("nap")` returns `bt-pan`, ping both ways,
    Disconnect, then NetworkManager (`bluetooth.type panu`) gets an address
    over DHCP.
- `nix build .#checks…` does not work here (`nixos-test` is missing from
  the `system-features` in nix.conf); the script only builds the test
  driver and starts the VM through `/dev/kvm`.

## Known problems

- **SCO flaky on the MediaTek chip** (Dec 6): once the setup hung,
  once mSBC ran for 19 s, then `btusb: urb submission failed (90)` and a
  controller reset. On Dec 5 it ran stably. Needs a btmon capture.
- **Keyboard repeated characters** (Dec 6): The controller delivered the
  Keychron's HID reports only in batches every 1.952 s. Cause
  unknown; a full restart of the stack (`try-floss.sh update`, not
  just btadapterd) fixed it. Findings in the journal.
- **Headphone latency is estimated:** The P40i sends no Delay Report; the
  bridge assumes 150 ms. To measure: click over headphones and
  laptop speakers, record with a microphone.
- **`try-floss.sh down`/`up` loses pairings** that were made only under Floss
  (`down` restores the BlueZ backup). Pair the device again.
- **Only one adapter at a time:** Every btadapterd wants
  `org.chromium.bluetooth`.
- **P40i microphone quiet and dull** (−32 dBFS, hardly anything above 5
  kHz), with mSBC as with CVSD; probably the headset. A control test with
  BlueZ is pending.
- **`differential` flaky on the adapter alias** (Dec 6): once in two
  runs the snapshot right after power on showed Floss' own name `Floss`
  instead of the stored alias; the shim sets the alias again after Floss
  enables, and the snapshot can come before that.
- Harmless: dbus warns when loading the MMC policy about the user
  `bluetooth`, which does not exist here.

## Open

- **PAN (tethering):** works with a Pixel 9a. Android drops the connection
  right after setup unless Bluetooth tethering is on in the phone.
  Download: 150–160 KB/s, but only 80–120 KB/s while the Keychron is
  connected. The btmon trace shows EDR packets (3-DH5) and the phone as
  central (an Android NAP insists on that). With two piconets on different
  clocks, the controller loses the phone's slots to the keyboard's 7.5 ms
  interval. That is radio scheduling, not Floss; the same holds for OPP.
  The interface is `bt-pan` (Floss' fixed name), not `bnep0`; one PAN
  connection at a time. DUN and NetworkServer1 (NAP role) are not done.

- **File transfer:** about 100 KB/s with the Pixel 9a in both directions
  (L2CAP with SRM; was 66 KB/s over RFCOMM). The rest is the radio: the
  host waits for the controller to finish packets (likely Wi-Fi
  coexistence on the MediaTek combo chip, the keyboard's 7.5 ms sniff).
  No VM test yet.
- **Shim:** GATT on BR/EDR; ProfileManager1 serves RFCOMM only (L2CAP-only
  profiles are refused, ServiceRecord is ignored: Floss builds the SDP
  record itself).
- **Audio:**
  - Microphone level in software (Floss offers no VGM); test LC3-SWB.
  - Track and playback status over AVRCP from MPRIS (the other way:
    desktop player → headset display).
  - SBC-XQ for headphones without AAC.
  - The headset's device shows profiles, but the microphone stays as a
    node in the A2DP profiles too (without sound there).
  - LE Audio (LC3) over Floss' `.lea_data`.
  - Phone audio with the Pixel 9a: music (44.1 kHz) with track info over
    MPRIS, and a 41 s call in mSBC (16 kHz) with the microphone fully
    delivered. A headset connecting while the phone holds the A2DP sink
    no longer crashes btadapterd, and both stay connected, one A2DP link
    per side (`floss-a2dp-coexist.patch`). Echo
    cancellation (WebRTC) is only checked for routing in the VM, not for
    how well it cancels on real speakers. Only one SCO
    link at a time: a phone call and a headset call (`.sco_data`) at once
    are not handled. MPRIS: no seeking, no cover art, no browsing.
- **Publication:**
  1. Done: LICENSE (Apache-2.0), home paths and real device addresses
     removed from the files. They are still in the Git history; so squash
     when publishing (item 3).
     A fresh clone yields the same derivations (Floss, shim, bridge,
     VM tests) as this working tree: all sources come through pinned
     hashes, `upstream/` is only needed to read the Floss source.
  2. Done: [README.md](README.md) in English (there is no German version
     any more). Open: enter the repo's URL in the NixOS example.
  3. Squash `main`'s history into one commit before publishing (see item 1).
  4. CI: `nix build`, unit tests, VM tests with KVM.

## Decisions

- **Own `Cargo.lock` for Floss** ([nix/pkgs/floss-Cargo.lock](nix/pkgs/floss-Cargo.lock)):
  ChromeOS builds against its own crate repo. `grpcio` (unused) removed,
  `cxx` pinned to the version of nixpkgs' `cxxbridge`, otherwise the
  symbol names of the C++ bridges do not match.
- **Changes to Floss:** small ones in
  [nix/pkgs/floss-fixups.sh](nix/pkgs/floss-fixups.sh) (includes, C++23 for
  mmc, libstdc++, bindgen), real patches in [nix/patches/](nix/patches/):
  virtual controllers without a parent device (VM tests), SCO over HCI-Drv
  packets on mainline kernels, stubs for the build with AAC, A2DP sink and
  HF client (both narrow C++ patches with a Unix socket each; the logic is
  in `floss-desktop-user`, not in Floss' Rust layer).
- **abseil as C++17**, hence abseil 2025-08, protobuf 32 and re2 from
  its own build.
- **Shim and Floss run side by side:** The shim owns `org.bluez`.
  It stores Trusted and Blocked itself
  (`/var/lib/floss-desktop-system/devices`), Pairable only in memory; Floss'
  SSP policy follows Pairable.
- **Audio as a PipeWire client in Rust** (pipewire-rs) instead of an SPA
  plugin in C. Floss encodes itself and takes PCM; the bridge selects AAC
  with `SetAudioConfig`, because Floss would otherwise take SBC.
- **Bumble instead of btvirt** for the VM tests; the workarounds are
  explained in [nix/tests/bumble-vhci.py](nix/tests/bumble-vhci.py).

## `floss-desktop-user` settings

| Variable | Effect |
|---|---|
| `RUST_LOG=floss_desktop_user=debug` | verbose log (volume, ring fill level, links) |
| `FLOSS_DESKTOP_USER_CODEC=sbc` | stay with SBC instead of requesting AAC |
| `FLOSS_DESKTOP_USER_HEADSET_DELAY_MS` | headphone latency without Delay Report (default 150) |
| `FLOSS_DESKTOP_USER_RING_TARGET_MS` | target fill level of the ring (default 25), for large quanta |
| `FLOSS_DESKTOP_USER_SCO_DISABLED_CODECS` | bit mask of disabled call codecs (2 mSBC, 4 LC3) |
| `FLOSS_DESKTOP_USER_SCO_DUMP=<file>` | write raw data from the SCO socket to a file |
| `FLOSS_DESKTOP_USER_PHONE_DATA=off` | do not fetch the phone's contacts and messages on connect |
| `FLOSS_DESKTOP_USER_CALL_NOTIFICATIONS=off` | no notifications for incoming calls (for a phone app of your own on `org.bluez.Telephony1`) |

Floss' own debug log: `busctl --system call org.chromium.bluetooth
/org/chromium/bluetooth/hci0/logging org.chromium.bluetooth.Logging
SetDebugLogging b true`.
