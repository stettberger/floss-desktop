# floss

BlueZ auf dem Linux-Desktop durch **Floss** ersetzen, den Bluetooth-Stack von
Android und ChromeOS. Gebaut wird alles mit Nix. Ein Shim in Rust stellt die
BlueZ-D-Bus-API (`org.bluez`) bereit, sodass GNOME, KDE, blueman,
`bluetoothctl` und UPower unverändert weiterlaufen.

English version: [README.md](README.md).

Den genauen Stand enthält [STATUS.md](STATUS.md), alle Befunde der Reihe
nach [docs/journal.md](docs/journal.md), Plan und Checkliste
[PLAN.md](PLAN.md).

## Warum Floss?

**Was dafür spricht:**

- **Derselbe Stack wie in Android.** Floss ist die Linux-Ausgabe des
  Android-Bluetooth-Stacks und auf ChromeOS der Standard. Gegen Kopfhörer,
  Autoradios, Tastaturen und Uhren ist kaum ein Stack breiter getestet. Für
  Geräte, die sich nicht an den Standard halten, bringt er eine
  Interop-Datenbank mit rund 600 Sonderregeln in 74 Kategorien mit
  (`system/conf/interop_database.conf`).
- **Der ganze Host-Stack läuft im Userspace.** Floss öffnet den Controller
  über den HCI User Channel. L2CAP, SMP (Pairing) und die Profile laufen im
  Daemon, nicht im Kernel. Ein Absturz trifft nur `btadapterd`, und systemd
  startet ihn neu. Fehlerkorrekturen brauchen kein Kernel-Update.
- **Audio gehört zum Stack.** A2DP, AVRCP und HFP sind eingebaut. Die
  Sprachcodecs mSBC und LC3 codiert der Stack im Host, LE Audio ist
  mitkompiliert. Nach außen gibt Floss rohes PCM über einen Socket ab. Ein
  PipeWire-Backend muss deshalb keine Codecs und keine Profil-Logik
  mitbringen.
- **Rust in den Diensten.** `btmanagerd`, die D-Bus-Dienste von `btadapterd`
  und die Brücke zum C++-Kern sind in Rust geschrieben. Unser Shim ist es
  auch.
- **Fertige Bausteine:** Akkustand von Headsets, Admin-Richtlinien (erlaubte
  Dienste, eingehendes Pairing), Bluetooth Quality Reports.

**Was dagegen spricht (Stand jetzt):**

- **Nur ein Adapter gleichzeitig.** Jeder `btadapterd` will denselben
  Busnamen. Für Rechner mit internem Chip und USB-Dongle ist das ein Problem.
- **Codecs:** A2DP kann SBC und AAC (AAC über Floss' MMC-Daemon mit
  FFmpeg, gebaut von diesem Flake). LDAC und aptX sind in Floss nur Stubs.
  BlueZ mit PipeWire kann hier mehr.
- **Der Shim deckt die BlueZ-API noch nicht ganz ab.** Adapter, Geräte,
  Pairing mit Agent, Discovery und Akkustand gehen. GATT, Advertising und die
  Profile-API fehlen; Programme, die selbst über GATT mit BLE-Geräten
  sprechen, laufen deshalb noch nicht.
- **Für ChromeOS gebaut.** Upstart, powerd und Feature-Flags von ChromeOS
  muss man auf dem Desktop umgehen oder ersetzen. Wo, steht in
  [docs/journal.md](docs/journal.md).

## Stand

| Baustein | Stand |
|---|---|
| Floss in Nix (`nix build .#floss`) | baut vollständig (C++ und Rust) |
| Shim `org.bluez` (`nix build .#floss-bluez-shim`) | Adapter1, Device1, AgentManager1/Agent1, Battery1, ObjectManager; 20 Unit-Tests |
| NixOS-Modul `services.floss` | Units, D-Bus-Policy, Sysprops, Übernahme der BlueZ-Pairings |
| VM-Test gegen emuliertes Bluetooth | grün: Power, Discovery, LE-Pairing, Disconnect, Remove |
| Vergleich mit echtem bluetoothd | keine Kernunterschiede (GATT als bekannte Lücke) |
| VM-Test Audio | grün: emulierter Kopfhörer mit A2DP und HFP, `pw-play` → AAC kommt an, Pause, Lautstärke über AVRCP in beide Richtungen, Pegelanzeige startet keinen Call, Aufnahme vom Mikrofon startet einen Call (CVSD), Ton in beide Richtungen, zurück zu A2DP, Trennen |
| Echte Hardware (Gate 1) | MediaTek-Chip: Pairings übernommen, Tastatur gekoppelt und Tippen geht, soundcore P40i spielen Musik über PipeWire, ihr Mikrofon geht mit mSBC |
| PipeWire-Backend `floss-pipewire` (`nix build .#floss-pipewire`) | A2DP-Wiedergabe: ein PipeWire-Ausgang je Kopfhörer, AAC (sonst SBC) über Floss, mit fester, an PipeWire gemeldeter Latenz (für Lippensynchronität); je Kopfhörer mit HFP ein PipeWire-Eingang fürs Mikrofon (Call über SCO, mSBC/CVSD); Lautstärke im Kopfhörer (AVRCP Absolute Volume, HFP) |

## Aufbau

- [`nix/`](nix/): Pakete (Floss und alle Abhängigkeiten,
  [nix/pkgs/floss.nix](nix/pkgs/floss.nix)), NixOS-Modul
  ([nix/module.nix](nix/module.nix)) und VM-Tests ([nix/tests/](nix/tests/))
- [`shim/`](shim/): `org.bluez` auf Floss' `org.chromium.bluetooth`
  (Rust, zbus)
- [`scripts/`](scripts/): Werkzeuge für VM-Tests, Hardwaretest und
  inkrementelles Bauen
- [`audio/`](audio/): `floss-pipewire`, Kopfhörer als PipeWire-Ausgänge
  und ihre Mikrofone als Eingänge (Rust, zbus, pipewire-rs)
- [`docs/`](docs/): Floss' D-Bus-API und Audio-Pfad, aus dem Quelltext
  gelesen; das Protokoll aller Befunde
- `upstream/`: Floss-Quellen zum Nachlesen (nicht eingecheckt)

## Benutzen

### Bauen

```bash
nix build .#floss
```
```bash
nix build .#floss-bluez-shim
```

Der erste Build dauert lange: abseil, protobuf und Floss selbst zusammen
etwa eineinhalb Stunden. Für Änderungen an Floss baut
`scripts/dev-build-floss.sh` inkrementell in `./build-floss`.

### NixOS

```nix
{
  imports = [ floss.nixosModules.default ];
  hardware.bluetooth.enable = false;   # Floss ersetzt BlueZ
  services.floss.enable = true;        # inklusive Shim für org.bluez
}
```

Wer über Bluetooth Audio hören will, muss in der Gruppe `bluetooth-audio`
sein (`users.users.<name>.extraGroups`). `floss-pipewire` läuft als
User-Dienst neben PipeWire und meldet jeden verbundenen Kopfhörer als Ausgang
an. `services.floss.audio.enable = false` schaltet das ab.

Beim ersten Start übernimmt das Modul die Pairings aus `/var/lib/bluetooth`.
Verzeichnisse von Adaptern, die nicht mehr im Rechner stecken, legt es nach
`/var/lib/bluetooth-other-adapters`, weil Floss' Migration sonst zufällig
ausgeht.

### Andere Distributionen: ausprobieren und zurück

```bash
scripts/gate1.sh up
```
```bash
scripts/gate1.sh down
```
```bash
scripts/gate1.sh update
```

`up` sichert `/var/lib/bluetooth` und sperrt bluetoothd bis zum nächsten
Neustart. Dann startet es Floss und den Shim direkt aus dem Nix-Store; die
Units liegen unter `/run`. Zum Schluss startet es `floss-pipewire` als
vorübergehende Unit in deiner Sitzung (`journalctl --user -u floss-pipewire`). `down` stellt alles wieder her, startet bluetoothd aber nicht (`sudo systemctl start bluetooth`). `update` spielt nach einem neuen Build Floss, Shim und `floss-pipewire` neu ein, ohne die Pairings anzufassen. Einzelheiten
stehen im Kopf von [scripts/gate1.sh](scripts/gate1.sh).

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

Die VM-Tests emulieren Controller und Gegenstelle mit Bumble über
`/dev/vhci`. `differential` spielt dasselbe Szenario gegen echtes bluetoothd
und gegen Floss mit Shim und vergleicht nach jedem Schritt den
D-Bus-Zustand; der Bericht landet in `differential-report.txt`. `audio`
koppelt einen emulierten A2DP-Kopfhörer über BR/EDR, spielt mit `pw-play`
auf seinen PipeWire-Ausgang und prüft, dass AAC-Pakete bei ihm
ankommen. Danach nimmt es von seinem Mikrofon auf: Das startet einen Call,
der Kopfhörer sendet einen 1-kHz-Ton, und was gleichzeitig auf den Ausgang
spielt, muss über SCO bei ihm ankommen. Das Skript
startet nur den Testtreiber, deshalb braucht es kein `nixos-test` in den
`system-features` der nix.conf.

## Lizenz

Apache-2.0, siehe [LICENSE](LICENSE). Die Patches unter
[nix/patches/](nix/patches/) ändern Floss (Apache-2.0, The Android Open
Source Project) und stehen unter derselben Lizenz.
