# BlueZ durch Floss ersetzen – Checkliste

Stand: 4. Dez. 2026. Punkte mit *(prüfen)* sind aus dem Quellcode-Stand im Kopf
und noch nicht am aktuellen Release verifiziert.

## Kurzfazit: Reicht ein Shim?

Für die Steuerebene ja, für Audio nein.

- **Steuerebene:** Ein Daemon, der `org.bluez` nachbildet und auf
  `org.chromium.bluetooth` übersetzt, deckt Adapter, Geräte, Pairing, Akkustand
  und GATT ab. GNOME, KDE, blueman und bluetoothctl laufen damit weitgehend
  unverändert.
- **Audio:** BlueZ reicht PipeWire einen Socket für selbst codierte Frames
  (SBC, AAC, LDAC). Floss erwartet PCM und codiert im Stack. Das braucht ein
  eigenes Floss-Backend für PipeWire.
- Google hat in Chromium ebenfalls keinen Shim gebaut, sondern einen zweiten
  Client (`device/bluetooth/floss`).

Plan: **Shim für die Steuerebene + PipeWire-Plugin für Audio + Paketierung.**

**Grundsatz:** Unsere eigenen Bausteine so weit wie möglich in Rust.
- Shim: Rust + zbus.
- Audio: Rust bevorzugt. Ein PipeWire-Client mit `pipewire-rs`, der die
  Nodes selbst anlegt, statt eines SPA-Plugins in C. Zu prüfen ist, ob das
  für Latenz und Profilwechsel reicht oder ob ein dünnes SPA-Plugin in C nötig
  ist.
- Hilfswerkzeuge (Migration der Pairings, Umschalter) ebenfalls in Rust.

## Reihenfolge (Gates)

1. Floss bauen, mit `btclient` Adapter einschalten und Gerät koppeln.
   **Gate:** Pairing und HID-Maus funktionieren.
2. Audio-Prototyp: minimales PipeWire-Plugin, nur A2DP-Source mit SBC.
   **Gate:** Musik auf Kopfhörern ohne Aussetzer.
3. Shim für Adapter1, Device1, Agent1, Battery1.
   **Gate:** Pairing über GNOME oder KDE.
4. HFP mit Mikrofon, dann GATT und Advertising, dann Profile/Sockets für OBEX.
5. Nix-Derivation und NixOS-Modul mit Umschalter zurück auf BlueZ.

## 1. Basis: Stack zum Laufen bringen

### Kernel und Controller
- [x] HCI User Channel: Floss öffnet den Controller exklusiv über
      `HCI_CHANNEL_USER`. `bluetoothd` muss gestoppt sein, der Adapter darf
      nicht vom Kernel hochgefahren sein.
- [ ] Kernel-Mgmt-Tools (`btmgmt`, `hciconfig`) greifen dann nicht mehr;
      `btmon` sollte über den Monitor-Channel weiter mitlesen *(prüfen)*.
- [x] SCO/Wideband Speech über den User Channel testen. ChromeOS hat dafür
      btusb-Anpassungen *(prüfen, ob Mainline)*.
      → Mainline-btusb schaltet die Alt-Einstellung nicht; Patch mit HCI-Drv-Paketen (Kernel ≥ 6.16), mSBC geht.
- [x] Firmware-Laden bleibt im Kernel (btintel, btrtl, btmtk): Controller muss
      vor Floss-Start initialisiert sein.
      → geht mit btmtk.
- [ ] Controller-Quirks: Sysprops-Overrides aus
      `/var/lib/bluetooth/sysprops.conf.d/`; Override-Liste von ChromeOS Flex
      übernehmen.
- [ ] rfkill und Hotplug: btmanagerd bei rfkill-Block, Suspend/Resume,
      USB-Abzug testen.

### Build und Paketierung
- [x] Auf Release-Stand pinnen: Einen Branch `android-latest-release` gibt es
      upstream nicht; gepinnt ist das Tag `android-17.0.0_r2`.
- [x] Fehlende Abhängigkeiten: libchrome, modp_b64, platform2/common-mk,
      proto_logging, vendored Rust-Crates.
      → alle in Nix gebaut, eigenes Cargo.lock.
- [x] Googles `build/dpkg/floss` als Vorlage für Units und Dateilayout.
- [x] Nix: Derivation für GN/Ninja/Cargo-Build plus NixOS-Modul, das
      `hardware.bluetooth` ausschließt.

### Systemintegration
- [x] systemd: `btmanagerd.service` (Type=dbus), `btadapterd@.service` pro HCI;
      `Conflicts=bluetooth.service`.
- [x] D-Bus-Policy für `org.chromium.bluetooth.*`: welche Nutzer/Gruppen
      Adapter und Pairing steuern dürfen.
- [x] Umschalter: btmanagerd liest `/var/lib/bluetooth/bluetooth-daemon.current`
      → im Modul und in gate1.sh.
      (`floss` oder `bluez`, fehlt die Datei: floss). `SetFlossEnabled` startet
      und stoppt bluetoothd per `initctl` (Upstart) – unter systemd wirkungslos,
      der Wechsel muss über systemd/NixOS laufen.
- [ ] Suspend: btmanagerd koppelt sich an ChromeOS-powerd
      (`powerd_suspend_manager.rs`). Auf dem Desktop braucht es stattdessen
      logind-Inhibitor-Locks.
- [x] Pairings migrieren: BlueZ `/var/lib/bluetooth/<Adapter>/<Gerät>/info` ↔
      → BlueZ → Floss über btmanagerd (mit Fix für mehrere Adapter-Verzeichnisse); zurück nicht.
      Floss `bt_config.conf`. Migrationscode in btmanagerd *(prüfen: beide
      Richtungen? auf Linux gebaut?)*.

## 2. Shim: org.bluez auf Floss abbilden

Der Shim übernimmt den Busnamen `org.bluez`. Hauptaufwand: BlueZ bietet einen
Objektbaum mit Properties, Floss Methoden plus registrierte Callback-Objekte.
Floss-Interface-Namen *(prüfen)*.

| BlueZ-Interface | Floss-Gegenstück | Aufwand | Anmerkung |
|---|---|---|---|
| Adapter1 | Manager + Bluetooth | mittel | Powered → Manager Start/Stop; Name, Discoverable, Discovery |
| Device1 + ObjectManager | Bluetooth-Callbacks | mittel | Shim pflegt Objektbaum und PropertiesChanged selbst |
| AgentManager1 / Agent1 | SSP-/PIN-Callbacks, SetPairingConfirmation, SetPin, SetPasskey | mittel | Richtung umdrehen: Floss ruft Shim, Shim ruft Agent |
| Battery1 | BatteryManager | gering | Wird von UPower gelesen |
| AdminPolicy1 | BluetoothAdmin | gering | Erlaubte UUIDs |
| GattManager1, GattService1, GattCharacteristic1, GattDescriptor1 | BluetoothGatt (Client/Server) | hoch | Objektbaum aus Handles; AcquireWrite/AcquireNotify brauchen fd-Übergabe |
| LEAdvertisingManager1 | Advertising-Sets in BluetoothGatt | mittel | |
| ProfileManager1 / Profile1 | SocketManager (RFCOMM/L2CAP, liefert fd) | mittel–hoch | obexd, Serial, PipeWire-HFP-Backend |
| MediaControl1, MediaPlayer1 | BluetoothMedia | mittel | Bridge zu MPRIS |
| Input1 | im Stack über uhid | entfällt | |
| Network1, NetworkServer1 | unklar *(prüfen)* | offen | NetworkManager-Tethering |
| Media1, MediaEndpoint1, MediaTransport1 | BluetoothMedia | nicht shimbar | siehe Audio |

### Querschnitt
- [x] Rust + zbus; D-Bus-Proxies aus `btclient` wiederverwenden.
      → Rust + zbus, Proxies selbst geschrieben.
- [x] Pfade: `/org/bluez/hciN` ↔ Floss-HCI-Index, Geräte als
      `/org/bluez/hciN/dev_XX_XX_…`.
- [x] Fehler: Floss-Statuscodes → `org.bluez.Error.*`.
- [x] Zustandsmaschine pro Gerät (Callbacks können vor der Methodenantwort
      kommen).
- [ ] Tests gegen echte Clients: BlueZ `test/`-Skripte, bluetoothctl,
      gnome-bluetooth, bluez-qt.

## 3. Audio: PipeWire-Backend für Floss

Ursprünglich als SPA-Plugin `floss` neben `bluez5` gedacht; umgesetzt als
PipeWire-Client in Rust ([audio/](audio/)).

| Aufgabe | BlueZ + PipeWire | Floss (ChromeOS/CRAS) |
|---|---|---|
| Geräte/Profile finden | PipeWire liest org.bluez-Objekte | BluetoothMedia-Callbacks |
| Codec-Aushandlung | PipeWire registriert Endpoints | Floss im Stack |
| Codieren | PipeWire | Floss |
| Datenpfad | L2CAP-fd mit codierten Frames | PCM über Unix-Sockets unter `/run/bluetooth/audio/` *(prüfen)* |
| HFP-AT-Kommandos | PipeWire native / oFono | Floss (BluetoothTelephony) |
| SCO-Audio | PipeWire liest/schreibt SCO-Socket | PCM-Socket von Floss *(prüfen)* |

### A2DP und AVRCP
- [x] SPA-Plugin: Geräte über BluetoothMedia entdecken, Node pro Gerät, PCM in
      Floss-Socket.
      → als PipeWire-Client in Rust (`floss-pipewire`), kein SPA-Plugin.
- [x] Codec-Umfang im Linux-Build (AAC/LDAC Lizenzen, aptX vermutlich nicht)
      *(prüfen)*.
      → SBC und AAC (MMC + FFmpeg); aptX, LDAC, Opus nur Stubs.
- [ ] Codec-Wahl in der UI über Floss-API.
- [ ] A2DP-Sink-Rolle testen *(prüfen)*.
- [x] Absolute Lautstärke (AVRCP) ↔ PipeWire-Lautstärke.
- [x] Latenz/Delay-Reporting an PipeWire.
      → ProcessLatency mit geregeltem Puffer; Delay Report, wenn der Kopfhörer einen schickt.

### HFP und Headset-Mikrofon
- [x] PipeWires natives HFP-Backend abschalten.
      → entfällt: ohne BlueZ hat bluez5 nichts zu tun.
- [x] SCO-PCM-Pfad, mSBC und LC3-SWB testen.
      → CVSD und mSBC gehen; LC3-SWB ungetestet (kein Headset).
- [x] Profilwechsel A2DP ↔ HFP beim Öffnen des Mikrofons.

### LE Audio
- [ ] Stand LC3/Auracast im Linux-Build prüfen.

## 4. Desktop-Integration und Tools
- [ ] GNOME Settings / gnome-bluetooth: Pairing-Dialog, Agent, Akkustand.
- [ ] KDE Plasma / bluez-qt (ObjectManager-intensiv).
- [ ] blueman, bluetui, bluetuith, Overskride.
- [ ] UPower (Battery1).
- [ ] NetworkManager: PAN/DUN – entfällt, solange Floss das nicht bietet.
- [x] OBEX-Dateitransfer (OPP) mit dem Telefon, in beide Richtungen, aus
      blueman heraus (6.12., in `floss-pipewire`; siehe Journal).
- [x] Faster OPP: GOEP 2.0 over L2CAP with SRM and our own SDP record
      (6.12.; 66 -> ~100 KB/s both ways, see journal).
- [ ] OPP throughput test without the keyboard connected / with Wi-Fi off,
      to confirm the radio is the limit.
- [ ] VM-Test für OPP (emuliertes Telefon schickt und empfängt).
- [ ] blueman-applet meldet seinen Agenten nach einem Neustart des Shims
      nicht wieder an; Kopplungsanfragen landen dann bei einem anderen Agenten
      oder nirgends (6.12.).
- [ ] blueman: `org.bluez.Network1` fehlt, das Gerätemenü wirft für Telefone
      mit NAP eine Exception.
- [ ] fwupd / DFU über GATT.
- [ ] CLI: bluetoothctl über Shim; btclient direkt; btmon.
- [ ] Mesh (bluetooth-meshd) bewusst ausklammern.

## 5. Offene Fragen
- [ ] PAN/Tethering in Floss auf Linux? (Wunsch: Internet übers Pixel,
      `Network1` im Shim, NetworkManager)
- [ ] Telefon-Audio auf dem Laptop: A2DP-Sink und HFP als Freisprecheinrichtung
      (PC als Lautsprecher/Headset fürs Telefon); A2DP-Sink fehlt im
      Standard-Build. HFP-HF brächte auch den Akkustand des Telefons
      (unter BlueZ meldet ihn PipeWire über `BatteryProvider1`).
- [ ] Akkustand der Keychron K5 Pro: Ihr HID-Deskriptor hat keine
      Battery-Strength-Usage und sie bietet nur den HID-Dienst (0x1124), also
      weder Kernel-`power_supply` noch Floss' BAS. Klären, ob BlueZ ihn je
      zeigte (6.12.).
- [ ] Telefonbuch/Nachrichten (PBAP/MAP) – nur bei Bedarf.
- [x] Welche Codecs liefert der Linux-Build tatsächlich?
      → SBC, mit Flag AAC.
- [x] Braucht SCO über den User Channel Nicht-Mainline-Kernel-Patches?
      → Nein, ab Kernel 6.16 reichen HCI-Drv-Pakete (Floss-Patch).
- [ ] Wie stabil ist die Floss-D-Bus-API zwischen Releases (intern für Chrome)?
