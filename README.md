# floss-desktop

**Android's Bluetooth stack on the Linux desktop.**

This project replaces BlueZ with **Floss**, the Bluetooth stack of Android
and ChromeOS, on an ordinary Linux desktop.
Your desktop does not notice: `floss-desktop-system`, a Rust shim, speaks
BlueZ' D-Bus API; `floss-desktop-user`, a small daemon in your session, turns
headsets into PipeWire devices, makes the laptop your phone's speaker and
hands-free set, and sends files to and from your phone. Nix builds all of
it, Floss included, from source.

```
blueman, bluetoothctl, UPower,
NetworkManager, BLE apps      ──► org.bluez      ──► floss-desktop-system ──┐
PipeWire, MPRIS, notifications ────────────────────► floss-desktop-user ────┼──► Floss ──► your controller
blueman "Send/receive files"  ──► org.bluez.obex ──► floss-desktop-user ────┘   (btmanagerd, btadapterd)
```

> **Status: experimental.** This swaps out your system's Bluetooth stack.
> It runs daily on one laptop and can be tried on any distribution without
> installing anything, and taken away again with one command
> ([Try it](#try-it-on-any-distribution)). Expect rough edges.

## How did it happen?

Every single line of code in this repository was written by Claude
Opus 5.5 (expect this paragraph).

A friend of mine complained to me that the Linux bluetooth stack
(BlueZ) drives him crazy and it would be a worthwhile project to port
Android's bluetooth stack to Linux desktop. As I never have time, I
sat down on the weekend and got excited to see that in 1.5 days I
could make this integration happen. It works, I am currently typing on
my bluetooth keyboard while using my laptop as a bluetooth speaker for
my phone.

We are truly living in the golden days of computer science and open
source. With all the heavy integration work gone, we now can build the
best desktop experience. 2027 will be the year of the Linux desktop.

## What you get

- 🎧 **Headsets as normal PipeWire devices.** One output per headset in AAC
  (else SBC), the headset's own volume (AVRCP absolute volume), and a steady,
  reported latency so video stays in sync. Recording from the headset's
  microphone starts a call (HFP, mSBC or CVSD) by itself. pavucontrol lists
  the profiles (A2DP AAC, A2DP SBC, HFP, Off) under "Configuration"; one
  chosen there holds until the next choice.
- 📱 **The laptop as your phone's speaker and hands-free set.** Music from
  the phone plays as a PipeWire stream named after it. Calls routed to the
  laptop play the caller on your speakers and send your microphone, with
  echo cancellation; an incoming call shows a notification with Answer and Decline. Phone
  apps that speak BlueZ' `org.bluez.Telephony1` and `Call1` dial, answer,
  hold and hang up through it. The phone's
  battery level shows in the panel, and what it plays shows up as an MPRIS
  player (title, artist, play/pause/next from your panel or media keys).
  (Small patches to Floss: its A2DP sink, AVRCP controller and hands-free
  client exist in the C++ core but are off on Linux.)
- ⌨️ **Keyboards, mice, phones:** discovery, pairing with your desktop's
  agent (passkey, confirmation), connecting, trusting, removing.
- 💬 **Your phone's contacts and messages.** When the phone connects, a new
  SMS shows up as a desktop notification with sender and text, and an
  incoming call shows the caller's name from the phone's contacts. Programs
  get both through obexd's `PhonebookAccess1` and `MessageAccess1`. The
  phone asks once whether the computer may read them.
- 📁 **File transfer with phones**, both ways, from blueman: it talks to us as
  if we were obexd. OBEX runs over L2CAP with Single Response Mode, as
  between Android phones (about 100 KB/s with a Pixel 9a), with RFCOMM as
  the fallback.
- 🌐 **Internet over your phone** (Bluetooth tethering): the phone shows up
  in NetworkManager as a Bluetooth network device (`org.bluez.Network1`).
  Turn on Bluetooth tethering on the phone first; Android drops the
  connection right away otherwise.
- 📡 **BLE apps work:** GATT client and server and LE advertising through
  `org.bluez`, for bleak, `bluetoothctl` and other BlueZ GATT programs.
- 🔋 **Battery levels** of headsets and phones in your panel (UPower).
- 🔁 **Your pairings come along.** The first start imports BlueZ' pairings,
  so devices do not need to be paired again.
- ❄️ **Reproducible:** Floss, its C++ and Rust dependencies and both
  floss-desktop parts are pinned and built by one flake. A NixOS module wires up units,
  D-Bus policies and the user service.

Tested with blueman and `bluetoothctl` on a MediaTek controller (0e8d:e616):
Keychron K5 Pro (typing), soundcore P40i (music in AAC, calls with mSBC), and
a Pixel 9a (pairing, files both ways, tethering at about 150 KB/s, music
with track info, a call in mSBC). GATT is so far only tested in the VM
tests. GNOME and KDE use the
same D-Bus API but have not been tried yet.

## Why Floss?

- **Battle-tested.** It is the Linux build of the stack in Android phones and
  the default on ChromeOS. It has met more headsets, car radios, keyboards and
  watches than any other, and carries an interoperability database of about
  600 quirks in 74 categories for devices that bend the standard.
- **All in user space.** Floss opens the controller through the HCI user
  channel; L2CAP, pairing and the profiles run in the daemon, not in the
  kernel. A crash takes down `btadapterd`, systemd restarts it, and fixes
  need no kernel update.
- **Audio is part of the stack.** A2DP, AVRCP and HFP are built in; Floss
  encodes the codecs itself and hands out plain PCM, so the PipeWire side
  needs neither codecs nor profile logic.
- **Rust where it matters.** Floss' daemons and D-Bus services are Rust, and
  so are both floss-desktop parts. Where Floss keeps a role in its C++ core
  and on Linux leaves it switched off (A2DP sink, hands-free, AVRCP
  controller, PAN), a narrow C++ patch serves it on a Unix socket; the logic
  stays in Rust.

**What you give up, for now:**

- One adapter at a time (every `btadapterd` wants the same bus name).
- A2DP codecs are SBC and AAC; LDAC and aptX are only stubs in Floss.
- The shim covers adapters, devices, pairing, discovery, battery levels,
  GATT (client and server, AcquireWrite/AcquireNotify), LE advertising and
  BlueZ' profile API for RFCOMM profiles; L2CAP-only profiles are refused.
- One PAN connection at a time, and Bluetooth's own speed: about 150 KB/s
  to a Pixel 9a, less while a keyboard is connected (see STATUS.md).

Known problems are listed in [STATUS.md](STATUS.md).

## Try it on any distribution

```bash
scripts/try-floss.sh up
```

`up` builds everything, backs up `/var/lib/bluetooth`, stops and masks
bluetoothd until the next reboot, and runs Floss and `floss-desktop-system`
straight from the Nix store with units under `/run`. `floss-desktop-user`
starts as a transient unit in your session
(`journalctl --user -u floss-desktop-user`). Run it as your
user; it calls `sudo` where it needs root.

```bash
scripts/try-floss.sh update
```

brings in new builds and keeps the pairings made under Floss.

```bash
scripts/try-floss.sh down
```

restores BlueZ' state; then `sudo systemctl start bluetooth` brings
bluetoothd back. Pairings made only under Floss are lost by `down`. The
script's header lists everything it touches.

## NixOS

```nix
{
  inputs.floss.url = "git+https://github.com/stettberger/floss-desktop";

  outputs = { nixpkgs, floss, ... }: {
    nixosConfigurations.laptop = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        floss.nixosModules.default
        {
          hardware.bluetooth.enable = false;   # Floss replaces BlueZ
          services.floss.enable = true;        # floss-desktop-system and -user included
          users.users.alice.extraGroups = [ "bluetooth-audio" ];
        }
      ];
    };
  };
}
```

Members of `bluetooth-audio` get `floss-desktop-user` as a user service next to
PipeWire. `services.floss.desktopUser.enable` and `services.floss.desktopSystem.enable`
switch the two parts off. `services.floss.phoneAudio` (on with the user
part) lets phones use the laptop as speaker and hands-free set, and
`services.floss.echoCancel` (on with it, if PipeWire runs) adds echo
cancellation for those calls. `services.floss.sysprops` sets Floss' system
properties, and `services.floss.migrateBluezPairings` controls the one-time
import of BlueZ' pairings (directories of adapters no longer present move to
`/var/lib/bluetooth-other-adapters`, because Floss would pick one at random).

## Building and testing

```bash
nix build .#floss .#floss-desktop-system .#floss-desktop-user
```

The first build takes about an hour and a half (abseil, protobuf, Floss);
later Floss builds about 20 minutes. `scripts/dev-build-floss.sh` builds
Floss incrementally in `./build-floss`.

```bash
cd system && cargo test
```
```bash
cd user && cargo test
```
```bash
scripts/vm-test.sh module
```
```bash
scripts/vm-test.sh differential
```
```bash
scripts/vm-test.sh audio
```
```bash
scripts/vm-test.sh phone
```
```bash
scripts/vm-test.sh gatt
```
```bash
scripts/vm-test.sh pan
```

The VM tests emulate the controller and the remote devices with
[Bumble](https://github.com/google/bumble) on `/dev/vhci`:

- `module`: power, address, alias, LE discovery and pairing, disconnect and
  removal with an unmodified `bluetoothctl`; BR/EDR pairing through an
  agent with numeric comparison, a passkey typed on an emulated keyboard,
  and pairing started by the device.
- `differential`: the same scenario against real bluetoothd and against Floss
  with the shim, comparing the D-Bus state after every step (report in
  `differential-report.txt`).
- `audio`: an emulated headset is paired over BR/EDR. A PipeWire stream has
  to arrive as AAC, volume has to work both ways. Then a recording from its
  microphone starts a call, and sound has to flow both ways over SCO.
  Last, the headset's PipeWire device has to list its profiles, and
  choosing SBC, HFP and AAC on it has to switch the stream.
- `phone`: an emulated phone plays music to us (it has to reach the default
  output as the same tone; its track and play status have to show up over
  MPRIS, and Pause/Play over MPRIS have to reach it), connects HFP,
  reports its battery (it has to appear as `Battery1`), and gets a call that is answered over
  `org.floss_desktop_user.Phone1`; the caller's voice has to reach the
  speakers and a test microphone the phone, then the desktop hangs up.
  The phone's contacts and messages (PBAP, MAP) are fetched when it
  connects: the call notification has to name the caller, a new SMS has to
  become a notification, and `PhonebookAccess1` and `MessageAccess1` have
  to list, pull and mark them. An app's view through `org.bluez.Telephony1`:
  a call is answered and hung up over `Call1`, and `Dial` has to return the
  call the phone starts. Last, a headset is paired while the phone
  is connected and has to become an output next to it.
- `gatt`: an emulated LE peripheral is read, written and notified through
  `org.bluez` with bleak and `bluetoothctl`, also over AcquireNotify and
  AcquireWrite; a GATT server application and
  an advertisement registered over `org.bluez` are found and used by a
  second emulated device.
- `pan`: an emulated phone offers a network access point; `Network1`
  connects to it, ping has to work both ways, and NetworkManager has to get
  an address over DHCP. A serial port profile registered over
  `ProfileManager1` has to carry data both ways, connected by either side.

The script builds only the test driver and runs the VM as your user through
`/dev/kvm`, so `nixos-test` is not needed in nix.conf's `system-features`.

## Where things are

| Path | What |
|---|---|
| [`system/`](system/) | `floss-desktop-system`: `org.bluez` on top of Floss' `org.chromium.bluetooth`, with GATT, advertising and `Network1` (Rust, zbus) |
| [`user/`](user/) | `floss-desktop-user`: headsets as PipeWire devices, phone audio, calls and MPRIS, file transfer, contacts and messages as `org.bluez.obex` (Rust, zbus, pipewire-rs) |
| [`nix/`](nix/) | Floss and its dependencies ([floss.nix](nix/pkgs/floss.nix)), the NixOS module ([module.nix](nix/module.nix)), patches to Floss ([patches/](nix/patches/)), VM tests with Bumble devices ([tests/](nix/tests/)) |
| [`scripts/`](scripts/) | trying Floss on a running system, VM tests, incremental Floss builds |
| [`docs/`](docs/) | Floss' D-Bus API and audio path, read from its source |

`upstream/` holds Floss' sources for reading; it is not checked in and not
needed to build.

[STATUS.md](STATUS.md) has the detailed state, [PLAN.md](PLAN.md) the
roadmap, and [docs/journal.md](docs/journal.md) the log of all findings.

## What's next

- **One program for the desktop:** `floss-desktop-system` and
  `floss-desktop-user` become one `floss-desktop`, with a system role
  (`org.bluez`) and a session role (audio, files).
- A VM test for file transfer, with an emulated phone.
- Try GATT with real BLE devices.

## License

Apache-2.0, see [LICENSE](LICENSE). The patches in
[nix/patches/](nix/patches/) change Floss (Apache-2.0, The Android Open
Source Project) and are under the same license.
