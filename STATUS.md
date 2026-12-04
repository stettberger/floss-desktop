# Stand und Nachtprotokoll

Branch `wip/nix-build`. Nichts ist gepusht, nichts ist systemweit installiert, BlueZ auf diesem Rechner ist unverändert.

## Was steht

| Baustein | Stand | Geprüft durch |
|---|---|---|
| Quellen | Floss gepinnt auf `android-17.0.0_r2`, Hilfs-Repos auf die Revisionen aus `build.py` und den dpkg-Skripten, Hashes in [nix/sources.nix](nix/sources.nix) | `nix build` |
| pdlc, grpc_rust_plugin, aconfig, sysprop_cpp, modp_b64 | bauen in Nix | `nix build` |
| libchrome | siehe unten | |
| Floss (btmanagerd, btadapterd, btclient) | Derivation geschrieben ([nix/pkgs/floss.nix](nix/pkgs/floss.nix)) | siehe unten |
| NixOS-Modul | `services.floss` mit Units, D-Bus-Policy, Sysprops, einmaliger Pairing-Migration und Shim-Dienst ([nix/module.nix](nix/module.nix)) | lässt sich auswerten; der VM-Test ([nix/tests/module.nix](nix/tests/module.nix)) braucht das Floss-Paket |
| Shim `org.bluez` | Rust/zbus: ObjectManager, Adapter1, Device1, AgentManager1/Agent1, Battery1 ([shim/](shim/)) | 10 Tests gegen ein Mock-Backend auf privatem dbus-daemon, auch im Nix-Build. **Gegen echtes Floss ungetestet.** |
| A2DP-Probe | [tools/a2dp-probe](tools/a2dp-probe): spielt einen Testton über Floss' PCM-Socket, ohne PipeWire | kompiliert; ungetestet |
| Doku | [docs/floss-dbus-api.md](docs/floss-dbus-api.md), [docs/floss-audio.md](docs/floss-audio.md) | aus dem Quelltext gelesen, mit Zeilenangaben |

## Entscheidungen, die du kennen solltest

- **Kein `Cargo.lock` von upstream.** ChromeOS baut Floss gegen ein eigenes Crate-Repo (`rust_crates`). Ich habe stattdessen mit `cargo generate-lockfile` ein Lockfile gegen crates.io erzeugt ([nix/pkgs/floss-Cargo.lock](nix/pkgs/floss-Cargo.lock)). Wenn der Rust-Teil an Crate-Versionen scheitert, ist der Rückweg ein gepinntes `rust_crates`.
- **abseil als C++17.** libchrome und Floss kompilieren mit `-std=gnu++17`. abseil schreibt den Standard, mit dem es gebaut wurde, fest in seine Header. Deshalb kommen abseil 2025-08 (C++17), protobuf 32 und re2 aus eigenem Build. Das kostet beim ersten Bau etwa eine Stunde.
- **sysprop ohne Patches.** Die Debian-Patches aus `floss/build/dpkg/sysprop` sind im gepinnten Tag schon upstream.
- **Shim und Floss laufen parallel.** Der Shim besitzt `org.bluez`, Floss `org.chromium.bluetooth*`. Trusted, Blocked und Pairable gibt es in Floss nicht; der Shim speichert Trusted und Blocked unter seinem `StateDirectory` (`/var/lib/floss-bluez-shim/devices`), Pairable nur im Speicher.

## Befunde aus dem Floss-Quelltext

- `SetFlossEnabled` startet und stoppt bluetoothd per `initctl` (Upstart). Unter systemd läuft das ins Leere. Das Modul regelt den Wechsel deshalb selbst und löst die Migration der Pairings einmalig über `SetFlossEnabled(true)` aus.
- Der Pfad heißt `/var/lib/bluetooth/bluetooth-daemon.current`, nicht `/var/lib/misc/...`. PLAN.md ist korrigiert.
- btmanagerd hängt für Suspend an ChromeOS-powerd. Auf dem Desktop braucht es logind.
- Pairing hat in Floss keinen Agenten: Anfragen kommen als Callbacks an alle Clients. Der Shim leitet sie an den BlueZ-Agenten weiter.
- `SetPasskey` braucht genau 4 Bytes, sonst stürzt btadapterd ab. Der Shim sendet immer 4 Bytes.
- **Audio:** Im Standard-Build gibt es für A2DP nur SBC, als Quelle nur 44,1 kHz. AAC braucht `bt_nonstandard_codecs`, den MMC-Daemon und FFmpeg. LDAC und aptX gibt es nicht. Den Takt gibt der Stack vor; PCM läuft roh über `/var/run/bluetooth/audio/.a2dp_data`. HFP-Audio kommt über `.sco_data`, mSBC und LC3 werden im Host codiert.

## Was du entscheiden oder tun musst

1. **Gate 1 auf echter Hardware.** Dafür muss bluetoothd gestoppt werden, und die Bluetooth-Geräte fallen solange aus. Das habe ich nicht gemacht.
2. **Codecs:** Reicht SBC fürs Erste, oder soll AAC (MMC, FFmpeg) früh mit rein?
3. **Branch:** Alles liegt auf `wip/nix-build`; `master` hat nur den Plan.
