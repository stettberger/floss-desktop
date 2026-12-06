# Stand

Branch `wip/nix-build`; nichts ist gepusht. Wie es dazu kam, mit allen
Befunden: [docs/journal.md](docs/journal.md).

## Bausteine

| Baustein | Stand | Geprüft durch |
|---|---|---|
| Quellen | Floss gepinnt auf `android-17.0.0_r2`, Hilfs-Repos auf die Revisionen aus `build.py` und den dpkg-Skripten ([nix/sources.nix](nix/sources.nix)) | `nix build` |
| **Floss** (btmanagerd, btadapterd, btclient, MMC-Codec-Dienst) | baut in Nix: `nix build .#floss`, mit AAC (FFmpeg); etwa 20 Minuten, beim ersten Mal eine Stunde mehr für abseil/protobuf | VM-Tests, Hardware |
| NixOS-Modul `services.floss` | Units, D-Bus-Policy, Sysprops, Quirk-Datenbank, einmalige Übernahme der BlueZ-Pairings, Shim, MMC, `floss-pipewire` als User-Dienst ([nix/module.nix](nix/module.nix)) | VM-Tests |
| Shim `org.bluez` ([shim/](shim/)) | ObjectManager, Adapter1, Device1, AgentManager1/Agent1, Battery1 | 20 Unit-Tests, VM-Test, Vergleich mit bluetoothd, Hardware |
| `floss-pipewire` ([audio/](audio/)) | je Kopfhörer ein PipeWire-Ausgang (AAC, sonst SBC) mit fester, gemeldeter Latenz und Hardware-Lautstärke; je Headset mit HFP ein Mikrofon-Eingang (Call über SCO, mSBC/CVSD); Dateiübertragung (OBEX OPP, beide Richtungen, RFCOMM und L2CAP mit SRM) als `org.bluez.obex` | 30 Unit-Tests, VM-Test `audio`, Hardware |
| Gate 1 ([scripts/gate1.sh](scripts/gate1.sh)) | Floss statt BlueZ auf einem normalen System, ohne Installation; `up`, `update`, `down`, `status` | MediaTek 0e8d:e616 |

**Getestete Hardware:** MediaTek-Controller 0e8d:e616 (Kernel ≥ 6.16 für
SCO), Keychron K5 Pro (Tippen über Bluetooth), soundcore P40i (AAC,
Lautstärke, Mikrofon mit mSBC), Pixel 9a (Koppeln, Dateien in beide
Richtungen).

## Tests

- **Unit-Tests:** `cargo test` in `shim/` und `audio/`.
- **VM-Tests** (`scripts/vm-test.sh [module|differential|audio]`, Log in
  `vm-test-*.log`): Bumble emuliert Controller und Gegenstellen an
  `/dev/vhci`.
  - `module`: Power, Adresse, Alias, LE-Discovery, LE-Pairing, Disconnect,
    RemoveDevice mit unverändertem `bluetoothctl`.
  - `differential`: dasselbe gegen bluetoothd, `GetManagedObjects` nach jedem
    Schritt verglichen; keine Kernunterschiede (Bericht in
    `differential-report.txt`).
  - `audio`: Kopfhörer mit A2DP (SBC, AAC), AVRCP und HFP; Wiedergabe als
    AAC, Latenzregelung, Pause, Lautstärke in beide Richtungen,
    Pegelmesser starten keinen Call, Call mit Ton in beide Richtungen,
    Neustart der Brücke, Trennen.
- `nix build .#checks…` geht hier nicht (`nixos-test` fehlt in den
  `system-features` der nix.conf); das Skript baut nur den Testtreiber und
  startet die VM über `/dev/kvm`.

## Bekannte Probleme

- **SCO auf dem MediaTek-Chip wacklig** (6.12.): einmal hing der Aufbau,
  einmal lief mSBC 19 s, dann `btusb: urb submission failed (90)` und ein
  Controller-Reset. Am 5.12. lief es stabil. Braucht einen btmon-Mitschnitt.
- **Tastatur wiederholte Zeichen** (6.12.): Der Controller lieferte die
  HID-Reports der Keychron nur alle 1,952 s gebündelt aus. Ursache
  ungeklärt; ein vollständiger Neustart des Stacks (`gate1.sh update`, nicht
  nur btadapterd) hat es behoben. Befunde im Journal.
- **Kopfhörer-Latenz geschätzt:** Der P40i schickt keinen Delay Report; die
  Brücke nimmt 150 ms an. Messen: Klick über Kopfhörer und
  Laptop-Lautsprecher, mit einem Mikrofon aufnehmen.
- **`gate1 down`/`up` verliert Pairings**, die nur unter Floss entstanden
  sind (`down` spielt die BlueZ-Sicherung zurück). Gerät neu koppeln.
- **Nur ein Adapter gleichzeitig:** Jeder btadapterd will
  `org.chromium.bluetooth`.
- **Mikrofon des P40i leise und dumpf** (−32 dBFS, kaum etwas über 5 kHz),
  mit mSBC wie mit CVSD; vermutlich das Headset. Gegenprobe mit BlueZ steht
  aus.
- Harmlos: dbus warnt beim Laden der MMC-Policy über den Benutzer
  `bluetooth`, den es hier nicht gibt.

## Offen

- **File transfer:** about 100 KB/s with the Pixel 9a in both directions
  (L2CAP with SRM; was 66 KB/s over RFCOMM). The rest is the radio: the
  host waits for the controller to finish packets (likely Wi-Fi
  coexistence on the MediaTek combo chip, the keyboard's 7.5 ms sniff).
  No VM test yet.
- **Shim:** GATT, Advertising, ProfileManager1; Pairing mit
  Passkey/Bestätigung und eingehendes Pairing im Test (LE Just Works geht).
- **Audio:**
  - Mikrofonpegel in Software (Floss bietet kein VGM); LC3-SWB testen.
  - Titel und Wiedergabestatus über AVRCP aus MPRIS.
  - SBC-XQ für Kopfhörer ohne AAC.
  - Kopfhörer als PipeWire-Device mit Profilen (A2DP/AAC, A2DP/SBC, HFP),
    damit pavucontrol sie unter „Konfiguration“ zeigt.
  - LE Audio (LC3) über Floss' `.lea_data`; PC als Lautsprecher (A2DP-Sink,
    im Standard-Build nicht vorhanden).
- **Veröffentlichung:**
  1. Erledigt: LICENSE (Apache-2.0), Home-Pfade und echte Geräteadressen
     aus den Dateien. In der Git-Historie stehen sie noch; deshalb beim
     Veröffentlichen squashen (Punkt 3).
     Ein frischer Klon ergibt dieselben Derivationen (Floss, Shim, Brücke,
     VM-Tests) wie dieser Arbeitsbaum: Alle Quellen kommen über gepinnte
     Hashes, `upstream/` braucht nur, wer im Floss-Quelltext liest.
  2. Erledigt: [README.md](README.md) auf Englisch (eine deutsche Fassung
     gibt es nicht mehr). Offen: die URL des Repos im NixOS-Beispiel
     eintragen.
  3. `wip/nix-build` nach `main` bringen, als ein Commit (s. Punkt 1).
  4. CI: `nix build`, Unit-Tests, VM-Tests mit KVM.

## Entscheidungen

- **Eigenes `Cargo.lock` für Floss** ([nix/pkgs/floss-Cargo.lock](nix/pkgs/floss-Cargo.lock)):
  ChromeOS baut gegen ein eigenes Crate-Repo. `grpcio` (unbenutzt) entfernt,
  `cxx` auf die Version von nixpkgs' `cxxbridge` gepinnt, sonst passen die
  Symbolnamen der C++-Bridges nicht.
- **Anpassungen an Floss:** kleine in
  [nix/pkgs/floss-fixups.sh](nix/pkgs/floss-fixups.sh) (Includes, C++23 für
  mmc, libstdc++, bindgen), echte Patches in [nix/patches/](nix/patches/):
  virtuelle Controller ohne Elterngerät (VM-Tests), SCO über HCI-Drv-Pakete
  auf Mainline-Kerneln, Stubs für den Build mit AAC.
- **abseil als C++17**, deshalb abseil 2025-08, protobuf 32 und re2 aus
  eigenem Build.
- **Shim und Floss laufen nebeneinander:** Der Shim besitzt `org.bluez`.
  Trusted und Blocked speichert er selbst
  (`/var/lib/floss-bluez-shim/devices`), Pairable nur im Speicher; die
  SSP-Policy von Floss folgt Pairable.
- **Audio als PipeWire-Client in Rust** (pipewire-rs) statt SPA-Plugin in C.
  Floss codiert selbst und nimmt PCM; die Brücke wählt AAC per
  `SetAudioConfig`, weil Floss sonst SBC nimmt.
- **Bumble statt btvirt** für die VM-Tests; die Workarounds stehen begründet
  in [nix/tests/bumble-vhci.py](nix/tests/bumble-vhci.py).

## Einstellungen von `floss-pipewire`

| Variable | Wirkung |
|---|---|
| `RUST_LOG=floss_pipewire=debug` | ausführliches Log (Lautstärke, Ringfüllstand, Links) |
| `FLOSS_PIPEWIRE_CODEC=sbc` | bei SBC bleiben statt AAC zu verlangen |
| `FLOSS_PIPEWIRE_HEADSET_DELAY_MS` | Kopfhörer-Latenz ohne Delay Report (Standard 150) |
| `FLOSS_PIPEWIRE_RING_TARGET_MS` | Ziel-Füllstand des Rings (Standard 25), für große Quanten |
| `FLOSS_PIPEWIRE_SCO_DISABLED_CODECS` | Bitmaske abgeschalteter Call-Codecs (2 mSBC, 4 LC3) |
| `FLOSS_PIPEWIRE_SCO_DUMP=<datei>` | Rohdaten vom SCO-Socket mitschreiben |

Floss' eigenes Debug-Log: `busctl --system call org.chromium.bluetooth
/org/chromium/bluetooth/hci0/logging org.chromium.bluetooth.Logging
SetDebugLogging b true`.
