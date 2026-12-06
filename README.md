# floss

Replace BlueZ on the Linux desktop with **Floss**, the Bluetooth stack of
Android and ChromeOS. Everything is built with Nix. A shim written in Rust
provides the BlueZ D-Bus API (`org.bluez`), so GNOME, KDE, blueman,
`bluetoothctl` and UPower keep working unchanged, and a small PipeWire client
turns headsets into ordinary audio devices.

> **Status: experimental.** This replaces your system's Bluetooth stack.
> It runs daily on one laptop, but expect rough edges, and keep a way back
> to BlueZ (see [Trying it on other distributions](#trying-it-on-other-distributions)).

The detailed state ([STATUS.md](STATUS.md)), the plan ([PLAN.md](PLAN.md))
and the log of all findings ([docs/journal.md](docs/journal.md)) are in
German; the reference notes on Floss in [docs/](docs/) are in English.

## Why Floss?

**For it:**

- **The stack Android uses.** Floss is the Linux build of Android's
  Bluetooth stack and the default on ChromeOS. Few stacks have been tested
  against as many headsets, car radios, keyboards and watches. For devices
  that bend the standard it carries an interoperability database with about
  600 quirks in 74 categories (`system/conf/interop_database.conf`).
- **The whole host stack runs in user space.** Floss opens the controller
  through the HCI user channel; L2CAP, SMP (pairing) and the profiles run in
  the daemon, not in the kernel. A crash takes down `btadapterd`, and systemd
  restarts it. Fixes need no kernel update.
- **Audio is part of the stack.** A2DP, AVRCP and HFP are built in, the voice
  codecs mSBC and LC3 are encoded on the host, LE Audio is compiled in.
  Floss hands out raw PCM over a socket, so the PipeWire side needs neither
  codecs nor profile logic.
- **Rust in the services.** `btmanagerd`, the D-Bus services of `btadapterd`
  and the bridge to the C++ core are Rust, and so is everything in this
  repository.
- **Ready-made features:** headset battery levels, admin policies (allowed
  services, incoming pairing), Bluetooth Quality Reports.

**Against it (for now):**

- **One adapter at a time.** Every `btadapterd` wants the same bus name, a
  problem for machines with an internal chip and a USB dongle.
- **Codecs:** A2DP does SBC and AAC (AAC through Floss' MMC daemon with
  FFmpeg, built by this flake). LDAC and aptX are only stubs in Floss;
  BlueZ with PipeWire does more here.
- **The shim does not cover all of BlueZ' API yet.** Adapters, devices,
  pairing with an agent, discovery and battery levels work. GATT,
  advertising and the profile API are missing, so programs that talk GATT to
  BLE devices themselves do not work yet.
- **Built for ChromeOS.** Upstart, powerd and ChromeOS feature flags have to
  be worked around or replaced on the desktop; [docs/journal.md](docs/journal.md)
  says where.

## What works

| Part | State |
|---|---|
| Floss in Nix (`nix build .#floss`) | builds completely (C++ and Rust), with AAC |
| Shim `org.bluez` (`nix build .#floss-bluez-shim`) | ObjectManager, Adapter1, Device1, AgentManager1/Agent1, Battery1 |
| PipeWire bridge `floss-pipewire` (`nix build .#floss-pipewire`) | one output per headset (AAC, else SBC) with hardware volume (AVRCP absolute volume) and a steady latency reported to PipeWire for lip sync; one input per headset with HFP for its microphone (call over SCO, mSBC or CVSD); file transfer with phones (OBEX Object Push, both ways) as obexd's `org.bluez.obex`, so blueman can send and receive |
| NixOS module `services.floss` | units, D-Bus policy, sysprops, one-time import of BlueZ pairings, shim, codec service, bridge as a user service |
| VM tests on emulated Bluetooth | adapter and LE pairing with `bluetoothctl`; the same scenario against real bluetoothd shows no core differences; a headset with A2DP, AVRCP and HFP: AAC playback, latency control, volume both ways, calls with sound both ways |
| Real hardware | MediaTek controller 0e8d:e616 (calls need kernel ≥ 6.16): BlueZ pairings imported, Keychron K5 Pro typing over Bluetooth, soundcore P40i playing AAC, its microphone with mSBC, Pixel 9a sending and receiving files |

Known problems are listed in [STATUS.md](STATUS.md) (German).

## Layout

- [`nix/`](nix/): packages (Floss and all its dependencies,
  [nix/pkgs/floss.nix](nix/pkgs/floss.nix)), the NixOS module
  ([nix/module.nix](nix/module.nix)), patches to Floss
  ([nix/patches/](nix/patches/)) and VM tests ([nix/tests/](nix/tests/))
- [`shim/`](shim/): `org.bluez` on top of Floss' `org.chromium.bluetooth`
  (Rust, zbus)
- [`audio/`](audio/): `floss-pipewire`, headsets as PipeWire outputs and
  their microphones as inputs, and file transfer (Rust, zbus, pipewire-rs)
- [`scripts/`](scripts/): VM tests, trying Floss on a running system,
  incremental Floss builds
- [`docs/`](docs/): Floss' D-Bus API and audio path, read from its source
- `upstream/`: Floss sources for reading (not checked in, not needed to
  build)

## Usage

### Building

```bash
nix build .#floss
```
```bash
nix build .#floss-bluez-shim .#floss-pipewire
```

The first build takes long: abseil, protobuf and Floss itself together
about an hour and a half. For work on Floss, `scripts/dev-build-floss.sh`
builds incrementally in `./build-floss`.

### NixOS

```nix
{
  inputs.floss.url = "git+https://…/floss";   # this repository

  outputs = { nixpkgs, floss, ... }: {
    nixosConfigurations.laptop = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        floss.nixosModules.default
        {
          hardware.bluetooth.enable = false;   # Floss replaces BlueZ
          services.floss.enable = true;        # shim and audio bridge included
          users.users.alice.extraGroups = [ "bluetooth-audio" ];
        }
      ];
    };
  };
}
```

Users who want Bluetooth audio need to be in the group `bluetooth-audio`.
`floss-pipewire` then runs as a user service next to PipeWire.
`services.floss.audio.enable = false` and `services.floss.bluezShim.enable =
false` turn the bridge and the shim off; `services.floss.sysprops` sets
Floss' system properties.

On first start the module imports the pairings from `/var/lib/bluetooth`
(`services.floss.migrateBluezPairings`). Directories of adapters that are no
longer present move to `/var/lib/bluetooth-other-adapters`, because Floss'
import would otherwise pick one at random.

### Trying it on other distributions

```bash
scripts/gate1.sh up
```
```bash
scripts/gate1.sh down
```
```bash
scripts/gate1.sh update
```

`up` backs up `/var/lib/bluetooth`, masks bluetoothd until the next reboot,
and starts Floss, its codec service and the shim straight from the Nix store
with units under `/run`; then it starts `floss-pipewire` as a transient unit
in your session (`journalctl --user -u floss-pipewire`). `down` restores
everything but leaves bluetoothd stopped (`sudo systemctl start bluetooth`).
`update` brings in new builds without touching the pairings. Run the script
as your user; it calls `sudo` where it needs root. Details are in its
header.
Pairings made while Floss runs are lost by `down`, which restores the BlueZ
backup.

### Tests

```bash
cd shim && cargo test
```
```bash
cd audio && cargo test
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

The VM tests emulate the controller and the remote devices with Bumble on
`/dev/vhci`. `differential` runs the same scenario against real bluetoothd
and against Floss with the shim and compares the D-Bus state after every
step (report in `differential-report.txt`). `audio` pairs an emulated
headset over BR/EDR, plays to its PipeWire output and checks that AAC
arrives, then records from its microphone: that starts a call, the headset
sends a 1 kHz tone, and what plays meanwhile has to reach it over SCO. The
script only builds the test driver and runs the VM as your user through
`/dev/kvm`, so it needs no `nixos-test` in nix.conf's `system-features`.

## License

Apache-2.0, see [LICENSE](LICENSE). The patches in
[nix/patches/](nix/patches/) change Floss (Apache-2.0, The Android Open
Source Project) and are under the same license.
