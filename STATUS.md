# Stand und Nachtprotokoll

Branch `wip/nix-build`. Nichts ist gepusht, nichts ist systemweit installiert, BlueZ auf diesem Rechner ist unverändert.

## Was steht

| Baustein | Stand | Geprüft durch |
|---|---|---|
| Quellen | Floss gepinnt auf `android-17.0.0_r2`, Hilfs-Repos auf die Revisionen aus `build.py` und den dpkg-Skripten, Hashes in [nix/sources.nix](nix/sources.nix) | `nix build` |
| pdlc, grpc_rust_plugin, aconfig, sysprop_cpp, modp_b64, libchrome | bauen in Nix | `nix build` |
| **Floss** (btmanagerd, btadapterd, btclient, Units, D-Bus-Policy) | **baut in Nix**: `nix build .#floss` (etwa 20 Minuten, abseil/protobuf eine Stunde beim ersten Mal) | `nix build`, VM-Test |
| NixOS-Modul | `services.floss` mit Units, D-Bus-Policy, Sysprops, einmaliger Pairing-Migration und Shim-Dienst ([nix/module.nix](nix/module.nix)) | VM-Test |
| Shim `org.bluez` | Rust/zbus: ObjectManager, Adapter1, Device1, AgentManager1/Agent1, Battery1 ([shim/](shim/)) | 20 Unit-Tests gegen ein Mock-Backend; **VM-Test gegen echtes Floss** |
| VM-Test | [nix/tests/module.nix](nix/tests/module.nix): emulierter Controller (Bumble an `/dev/vhci`) und ein werbendes Bumble-Gerät als Gegenstelle. Prüft mit unverändertem `bluetoothctl`/`busctl`: Objektbaum, Power on/off, Adresse, Alias, LE-Discovery, **LE-Pairing (Just Works)**, Disconnect, RemoveDevice, Adapter bleibt nach Power off | `scripts/vm-test.sh`, dreimal hintereinander grün |
| A2DP-Probe | [tools/a2dp-probe](tools/a2dp-probe): spielt einen Testton über Floss' PCM-Socket, ohne PipeWire | kompiliert; ungetestet (Bumble kann kein A2DP-Sink spielen, braucht echte Kopfhörer) |
| Doku | [docs/floss-dbus-api.md](docs/floss-dbus-api.md), [docs/floss-audio.md](docs/floss-audio.md) | aus dem Quelltext gelesen, mit Zeilenangaben |

**VM-Test laufen lassen:** `scripts/vm-test.sh` (Log in `vm-test.log`). `nix build .#checks.x86_64-linux.module` geht hier nicht, weil `nixos-test` nicht in den `system-features` deiner nix.conf steht; das Skript baut nur den Testtreiber und startet die VM als dein Benutzer über `/dev/kvm`. Die nix.conf habe ich nicht angefasst.

**Inkrementell an Floss bauen:** `scripts/dev-build-floss.sh` baut in `./build-floss` außerhalb der Sandbox (`STAGE=rust` nur den Cargo-Teil, `reconfigure` von vorn).

## Entscheidungen, die du kennen solltest

- **Kein `Cargo.lock` von upstream.** ChromeOS baut Floss gegen ein eigenes Crate-Repo (`rust_crates`). Ich habe ein Lockfile gegen crates.io erzeugt ([nix/pkgs/floss-Cargo.lock](nix/pkgs/floss-Cargo.lock)), `grpcio` (unbenutzt, würde gRPC mit cmake bauen) entfernt und `cxx` auf die Version von nixpkgs' `cxxbridge` gepinnt, sonst passen die Symbolnamen der C++-Bridges nicht.
- **Kleine Quelltext-Anpassungen an Floss** stehen gesammelt in [nix/pkgs/floss-fixups.sh](nix/pkgs/floss-fixups.sh) (fehlende Includes, C++23 für mmc, libstdc++ statt libc++, bindgen-Features). Ein echter Patch: [nix/patches/floss-virtual-hci-devpath.patch](nix/patches/floss-virtual-hci-devpath.patch) lässt btmanagerd virtuelle Controller ohne Elterngerät benutzen. Ohne ihn ignoriert Floss `hci_vhci` und es gibt keinen VM-Test. Auf echter Hardware ändert er nichts.
- **abseil als C++17.** libchrome und Floss kompilieren mit `-std=gnu++17`, abseil schreibt den Standard in seine Header. Deshalb abseil 2025-08, protobuf 32 und re2 aus eigenem Build.
- **sysprop ohne Patches.** Die Debian-Patches sind im gepinnten Tag schon upstream.
- **Shim und Floss laufen parallel.** Der Shim besitzt `org.bluez`, Floss `org.chromium.bluetooth*`. Trusted, Blocked und Pairable gibt es in Floss nicht; der Shim speichert Trusted und Blocked unter seinem `StateDirectory` (`/var/lib/floss-bluez-shim/devices`), Pairable nur im Speicher.
- **Bumble statt btvirt.** nixpkgs' bluez enthält kein `btvirt`. Bumble emuliert den Controller; die nötigen Workarounds (fehlende HCI-Befehle, Dual-Mode-Features, `/dev/vhci` ohne EOF-Problem) stehen begründet in [nix/tests/bumble-vhci.py](nix/tests/bumble-vhci.py).

## Gate 1 auf echter Hardware (5.12.2026)

Mit [scripts/gate1.sh](scripts/gate1.sh) (`up`/`down`/`status`): Floss und Shim aus dem Nix-Store, Units unter `/run`, `/var/lib/bluetooth` gesichert und bei `down` zurückgespielt, bluetoothd per `mask --runtime` gesperrt. MediaTek-Controller 0e8d:e616 (hci0).

| Was | Ergebnis |
|---|---|
| Floss übernimmt den Controller (HCI User Channel, Firmware) | geht |
| Adapter in `bluetoothctl show`, Alias = Hostname | geht |
| Übernahme der BlueZ-Pairings | geht, seit gate1 nur den vorhandenen Adapter migrieren lässt (s. u.) |
| Discovery (Classic + LE) | geht |
| **Keychron K5 Pro: Pairing, HID-Verbindung, Tippen über Bluetooth** | **geht** (uhid-Tastatur und -Maus), erst nachdem die Tastatur ihre alte Kopplung aufgegeben hatte; mit BlueZ hatte sie dasselbe Flackern |
| soundcore P40i verbinden | Page Timeout, die Kopfhörer antworten nicht (vermutlich mit einem anderen Gerät verbunden); ungeklärt |

Gefunden:
- **Floss-Migration mit mehreren Adapter-Verzeichnissen ist zufällig.** `migrate_bluez_devices` (mgmt/src/migrate.rs) schreibt `bt_config.conf` einmal pro Adapter in HashMap-Reihenfolge und wirft dabei die Geräte der anderen weg. Auf diesem Rechner liegen vier Adapter-Verzeichnisse; beim zweiten Lauf blieb nur das Handy eines alten Adapters übrig. **Behoben** in gate1 und im Modul: Vor der Migration werden die Verzeichnisse nicht vorhandener Adapter beiseitegelegt (Modul: nach `/var/lib/bluetooth-other-adapters`).
- **Floss lehnt eingehendes Just-Works-Pairing selbst ab**, ohne den Shim zu fragen (`bluetooth.rs: ssp_request`, Admin-Policy `accept_ssp_request`, Standard aus). So scheiterte das Pairing, das die P40i selbst begonnen haben. **Behoben:** Der Shim setzt die Policy gleich BlueZ' Pairable (an, solange ein Agent registriert ist oder Pairable gesetzt wurde). Auf Hardware noch nicht erneut geprüft.
- **Floss meldet ein abgebrochenes Pairing manchmal nicht** (Timeout in `WAIT_LOCAL_IOCAPS`). **Behoben:** `Pair()` bricht nach 90 s ab (AuthenticationTimeout) und storniert den Bond.
- **Behoben im Shim:** `Connect()` wartet auf die Verbindung und meldet Fehler wie bluetoothd (`br-connection-page-timeout`); RSSI fehlt bei Geräten außer Reichweite; Agenten und Discovery enden mit ihrem D-Bus-Client; Trusted/Blocked werden beim ersten Start aus BlueZ übernommen.
- **`gate1 down`/`up` verliert Pairings, die nur in Floss entstanden sind** (`down` spielt die BlueZ-Sicherung zurück). Die Geräte behalten ihren Schlüssel, verbinden sich selbst und werden nach ~250 ms getrennt, ohne Pairing-Versuch. Abhilfe: Gerät in den Pairing-Modus und neu koppeln (Keychron 5.12. so wieder gekoppelt, Tippen geht).
- Kein Fehler: Die Keychron heißt wirklich `"Keychron K5 Pro"` mit Anführungszeichen (so steht es auch in Floss' Log).
- Ein Aufruf von `bluetoothctl` startet bluetoothd per D-Bus-Aktivierung, wenn org.bluez fehlt (ist mir passiert, bevor gate1 lief).

## Audio über Floss (5.12.2026)

`floss-pipewire` ([audio/](audio/), Rust) läuft als User-Dienst neben PipeWire. Jeder Kopfhörer, den Floss meldet oder der beim Start schon verbunden ist, wird ein PipeWire-Ausgang (`Audio/Sink`, S16LE 44,1 kHz stereo). Spielt etwas darauf, startet es Floss' A2DP-Weg (`SetActiveDevice`, `StartAudioRequest`) und pumpt PCM in `/var/run/bluetooth/audio/.a2dp_data`. Untergelaufene Stellen füllt es mit Stille, weil Floss das nicht tut. Wird der Ausgang still (WirePlumber pausiert ihn nach 5 s), stoppt es den Stream.

- **Echte Hardware:** soundcore P40i neu gekoppelt (SSP über den Shim), Testton mit `pw-play` auf dem Ausgang ist zu hören. 3,6 s Audio, 0,01 s Stille aufgefüllt (das Startpolster). Danach echte Musik (Punk) über den GNOME-Ausgang: klingt, wie sie soll, ohne Aussetzer.
- **VM-Test `audio`** (grün, 8 Schritte): Bumble emuliert einen BR/EDR-Kopfhörer mit A2DP-Sink und SBC. Floss koppelt ihn, `floss-pipewire` legt den Ausgang an, `pw-play` spielt darauf, beim Kopfhörer kommen SBC-Pakete an; Pause, erneutes Abspielen und Trennen werden geprüft.
- **Gefunden und behoben:**
  - Der D-Bus-Daemon verwarf Floss' Callbacks (root → Sitzung des Benutzers). Modul und gate1 erlauben jetzt `org.chromium.bluetooth.BluetoothMediaCallback` für root.
  - Floss legt `/run/bluetooth/audio` nicht an. Das Modul tut es (`2770 root:bluetooth-audio`); gate1 legt es mit der Gruppe des Benutzers an (setgid, weil Floss den Socket nur auf `bluetooth-audio` umstellt, wenn es die Gruppe gibt).
  - Shim: `Connect()` auf eine Verbindung, die vom Pairing übrig ist, gab „already connected“ zurück, ohne Profile zu verbinden. bluetoothd verbindet dann die fehlenden Profile; der Shim jetzt auch.
- **Bumble kann jetzt Classic** für den Test: Host-Features bei der Namensabfrage, BR/EDR-Verschlüsselung, Schlüssellänge. Der emulierte Kopfhörer ist reines BR/EDR ohne Secure Connections, sonst versucht Floss CTKD und verwirft das Pairing.
- **Grenzen jetzt:** Nur SBC und nur Wiedergabe. Lautstärke in Software. Laufen der Takt von PipeWire und der des Kopfhörers auseinander, gleicht das Backend mit kurzer Stille oder verworfenen Samples aus statt mit Ratenanpassung.

### Mikrofon über HFP (5.12.2026)

- **Floss bekommt auf Mainline-Kerneln kein SCO-Audio.** Der Link kommt hoch, über USB fließt aber nichts (0 Byte in 5 s): btusb schaltet die isochrone Alt-Einstellung im User-Channel-Modus nicht selbst um, und Floss fragt dafür zwei MGMT-Opcodes (`0x0100`/`0x0101`), die es nur im ChromeOS-Kernel gibt. Ohne sie kennt Floss auch kein mSBC. **Behoben** mit `nix/patches/floss-sco-hci-drv.patch`: HCI-Drv-Pakete (`0xf1`, Kernel ≥ 6.16) über den User Channel, Alt 2 für CVSD, Alt 6 für mSBC/LC3 (Details in docs/floss-audio.md, 2.2).
- **floss-pipewire:** je Headset mit HFP eine Quelle `floss_input.<addr>.hfp-mic` (16 kHz mono, Priorität unter eingebauten Mikrofonen). Nimmt etwas davon auf, startet die Brücke den Call (`StartScoCall`); was dann in die Senke des Headsets spielt, geht heruntergemischt und umgetastet mit in den Call, weil Floss währenddessen kein A2DP erlaubt. Danach zurück zu A2DP. Ob jemand aufnimmt, zählt die Brücke an den Links des Mikrofon-Knotens in der Registry: Der Stream-Zustand taugt nicht, weil ein Knoten ohne Links weiterläuft, solange sein Treiber läuft (etwa wenn weiter etwas auf den Kopfhörer spielt). Eigener kleiner Resampler (gefensterter Sinc, Tests).
- **Hardware (P40i):** mSBC läuft, volle Rate, 0 Underruns; nach 0,4 s Einschwingen ~0,2 % Paketverlust. Die Aufnahme ist bis auf die Latenz (151 ms) identisch mit Floss' Rohdaten. Klang: leise (−32 dBFS) und „metallisch“, mit mSBC kaum anders als mit CVSD; über 5 kHz kommt fast nichts an. Das liegt sehr wahrscheinlich am Headset (Rauschunterdrückung im Freisprechmodus). Gegenprobe mit BlueZ oder einem Telefon steht aus.
- **Diagnose:** `FLOSS_PIPEWIRE_SCO_DUMP=<datei>` schreibt die Rohdaten vom SCO-Socket mit, `FLOSS_PIPEWIRE_SCO_DISABLED_CODECS=6` erzwingt CVSD; Floss' Debug-Log: `busctl --system call org.chromium.bluetooth /org/chromium/bluetooth/hci0/logging org.chromium.bluetooth.Logging SetDebugLogging b true` (zeigt Paketverlust und PLC-Statistik).
- **`scripts/gate1.sh update`:** neue Builds einspielen, ohne `/var/lib/bluetooth` anzufassen (Pairings bleiben).

### Lautstärke (5.12.2026)

- **Hardware-Lautstärke:** Kann der Kopfhörer AVRCP Absolute Volume, ist der Regler seines PipeWire-Ausgangs seine eigene Lautstärke: `SetVolume` 0..127, im Call zusätzlich `SetHfpVolume` 0..15, kubisch abgebildet wie bei bluez5. PipeWire lässt die Samples dann in Ruhe (`softVolumes` 1, wie PipeWires RAOP-Ausgang). Meldet der Kopfhörer eine Lautstärke (Tasten, nach dem Verbinden), folgt der Regler; eine Meldung, die nur bestätigt, was wir geschickt haben, wird ignoriert, damit der Regler beim Ziehen nicht zurückspringt. Ohne Absolute Volume regelt PipeWire wie bisher.
- **Startlautstärke kommt vom Rechner.** Floss reicht die erste Lautstärkemeldung des Kopfhörers absichtlich nicht weiter (`Device::HandleVolumeChanged`: die Interim-Antwort meldet nur Unterstützung; wie unter ChromeOS setzt der Rechner die Lautstärke). Die Brücke schickt deshalb beim Verbinden den Reglerwert, höchstens 50 % (kubisch), damit ein neuer Kopfhörer nicht mit 100 % startet. Spätere Änderungen am Kopfhörer meldet Floss nur für das aktive A2DP-Gerät; die Brücke macht einen neuen Kopfhörer deshalb gleich aktiv, wenn nichts anderes spielt.
- **P40i:** kann Absolute Volume, Stufen klar hörbar.
- **Gemerkt je Kopfhörer:** Ob ein Kopfhörer, der beim Start der Brücke schon verbunden ist, Absolute Volume kann, verrät Floss nicht (kein Getter). Die Brücke merkt es sich je Adresse in `$XDG_STATE_HOME/floss-pipewire/absolute-volume` (sonst `~/.local/state/…`); auf dem P40i nach Neustart der Brücke ohne neues Verbinden geprüft.
- **Pegelanzeigen starten keinen Call mehr.** pavucontrol (und Desktop-Einstellungen) nehmen zur Pegelanzeige von jeder Quelle auf; das startete beim P40i einen Call, und Musik lief über SCO. Solche Aufnahmen sind passiv (`node.passive`, der Link bekommt `link.passive`); die Brücke zählt nur nicht-passive Links. PipeWires Link-Info trägt die Props nur in der ersten Meldung.

### AAC (5.12.2026)

- **Floss mit AAC gebaut:** `bt_nonstandard_codecs`, FFmpeg (`ffmpeg-headless`) und der MMC-Daemon (`mmc_service`, Systembus `org.chromium.mmc.CodecManager`, Sockets in `/run/mmc/sockets`), der den AAC-Encoder in einem eigenen Prozess fährt. Das NixOS-Modul startet ihn als `floss-mmc.service` unter eigenem Benutzer `mmc_service`; `gate1.sh` legt die Unit ebenfalls an (als root).
- **Build-Patch `nix/patches/floss-aac-build.patch`:** Mit dem Flag fehlten beim Linken die LHDC-V5-Stubs (Datei nicht im GN) und `getTrackBitRate` der aptX/LDAC/Opus-Stubs (vtables). aptX, LDAC, Opus, LHDC bleiben Stubs.
- **AAC wählt der Client.** Floss meldet AAC an, verhandelt aber nur SBC mit höchster Priorität (`btav_shim.cc`, `A2dpIntf::init`). Die Brücke ruft deshalb beim Verbinden `SetAudioConfig(Adresse, AAC, 44,1 kHz, 16 Bit, Stereo)`; Floss prüft das gegen die Fähigkeiten des Kopfhörers und lehnt sonst ab, dann bleibt SBC. 44,1 kHz fest, weil der Ausgang dieses PCM liefert. `FLOSS_PIPEWIRE_CODEC=sbc` bleibt bei SBC.
- **btadapterd braucht die Gruppe `mmc_service`:** Die Codec-Sockets sind `mmc_service:mmc_service 0770`, und die btadapterd-Unit behält nur `CAP_NET_ADMIN`/`CAP_NET_BIND_SERVICE`; root ohne `CAP_DAC_OVERRIDE` bekam „Permission denied“, AAC wurde ausgehandelt und spielte nicht. Das Modul gibt btadapterd@ `SupplementaryGroups=mmc_service` (wie ChromeOS). In gate1 läuft MMC als root, der Socket gehört root.
- **P40i (6.12.2026):** spielt AAC 44,1 kHz/16 Bit/Stereo, Ton klar, keine Encoder-Fehler im Log. In gate1 läuft MMC als root, ohne Berechtigungsprobleme.
- **VM-Test:** Der Bumble-Kopfhörer bietet SBC und AAC; der Test verlangt, dass der Stream als AAC startet.
- **Warnung „Invalid user-name bluetooth“** beim Laden der MMC-Policy: Die Policy erlaubt `CodecInit` einem Benutzer `bluetooth`, den es hier nicht gibt; btadapterd läuft als root, und für root hat die Policy einen eigenen Abschnitt. Harmlos.

### Latenz für Video (6.12.2026)

- **Feste, gemeldete Latenz:** Zwischen Ausgang und Ohr liegen Ring (PipeWire → Pumpe), Floss' Socket, Floss selbst und der Kopfhörer. Die Brücke regelt den Ring per `pw_stream_set_rate` (adaptiver Resampler, wie PipeWires pulse-tunnel) auf 25 ms, die Pumpe hält den Socket bei 50 ms, und die Summe geht als `ProcessLatency` an PipeWire, das sie Anwendungen als Latenz des Ausgangs meldet. Vorher lag im Ring je nach Taktdrift irgendetwas zwischen 0 und 200 ms.
- **`SIOCOUTQ` zählt Kernel-Speicher, nicht Audio:** ein 10-ms-Block (1764 Byte) belegt 4352 Byte. Die Pumpe misst das beim Start auf einem eigenen Socket-Paar und rechnet es heraus.
- **Delay Report:** Floss gibt ihn per `GetPresentationPosition` heraus (die Brücke fragt jede Sekunde); der P40i schickt keinen (0). Ohne Report nimmt die Brücke 150 ms für den Kopfhörer an (`FLOSS_PIPEWIRE_HEADSET_DELAY_MS`). Noch nicht gemessen.
- **VM-Test:** Ring-Ziel dort 80 ms (`FLOSS_PIPEWIRE_RING_TARGET_MS`); der Test verlangt 30 s lang ±8 ms (mit falschem Vorzeichen liefe der Regler binnen Sekunden weg) und eine `ProcessLatency` von 260–330 ms. P40i: Ring bei 25 ms nach ~10 s, Socket 47 ms.

### Befunde am 6.12.2026 (behoben, soweit in der Brücke)

- **pavucontrol startete Calls:** Seine Pegelmesser („Peak detect“) sind hier keine passiven Links, sondern Streams mit `stream.monitor = true`. Die Brücke bindet jetzt auch aufnehmende Streams und zählt Links zu Monitor- oder passiven Streams nicht.
- **Gescheiterter Call-Start blockierte Floss:** Kam SCO nicht hoch („hfp audio connecting“ ohne Ende), wollte die Brücke zurück zu A2DP; Floss' `SetActiveDevice` wartete auf den halben Call und blockierte die ganze Media-Schnittstelle bis zum Neustart von btadapterd. Die Brücke ruft jetzt `StopScoCall`, wenn ein Call nicht hochkommt.
- **SCO auf dem MediaTek-Chip wacklig:** Einmal hing der Aufbau, einmal lief mSBC 19 s, dann `btusb: urb submission failed (90)` (EMSGSIZE) und ein Controller-Reset. Am 5.12. lief mSBC stabil. Offen; braucht einen btmon-Mitschnitt.
- **Start während der Codec-Umschaltung ging verloren:** Spielt beim Verbinden schon etwas, kam `StartAudioRequest` während Floss nach `SetAudioConfig` den Stream umbaute; btif_av verwirft START im Zustand RECONFIGURING, Floss las nie. Die Brücke wartet nach `SetAudioConfig` 1 s; außerdem beendet sich die Pumpe, wenn Floss 3 s nichts liest, und die Brücke startet neu.

### Fahrplan Audio „in alle Richtungen“

1. **Mikrofon (HFP):** erledigt (s. o.). Offen: Mikrofonpegel/Gain, LC3-SWB testen (braucht ein Headset damit).
2. **AVRCP-Lautstärke:** erledigt (s. o.). Offen: Mikrofon-Gain (Floss bietet kein VGM, also in Software).
3. **Taktanpassung:** erledigt (s. Latenz). Offen: Kopfhörer-Latenz messen (Klick über Kopfhörer und Laptop-Lautsprecher, USB-Mikrofon).
4. **AAC:** erledigt (s. o.), auf dem P40i gehört (6.12.2026): klar.
5. **LE Audio (LC3):** Floss' Host-Datenpfad `.lea_data` anbinden.
6. **PC als Lautsprecher (A2DP-Sink):** Im Standard-Build nicht vorhanden, am aufwendigsten.

## Differentieller Test gegen bluetoothd

[nix/tests/differential.nix](nix/tests/differential.nix): dasselbe Szenario auf bluetoothd und auf Floss + Shim, nach jedem Schritt `GetManagedObjects` verglichen, Bericht in `differential-report.txt` (`scripts/vm-test.sh differential`). **Stand: keine Kernunterschiede mehr.** Angeglichen: Pairable (Standard aus, an mit Agent), Alias über Power-Zyklen und sofort nach dem Einschalten, Adresse/Name im ausgeschalteten Zustand, Class/Appearance/Icon/RSSI nur wenn bekannt, ohne Agent wird abgelehnt, Discovery pro Client (läuft weiter, wenn Floss sie selbst beendet; endet mit dem Client). Bekannt und nur im Bericht:
- GATT-Objekte (service/char/desc) fehlen im Shim.
- Just Works: bluetoothd fragt den Agenten (RequestAuthorization), Floss nicht.

## Was der VM-Test gefunden hat (behoben)

- **Ordnungszyklus im Modul:** Der Shim hing an `bluetooth.target`, btmanagerd startet *nach* `bluetooth.target`, der Shim nach btmanagerd. systemd hat den Shim-Job verworfen. Jetzt `multi-user.target`.
- **Geräte fehlten in bluetoothctl:** zbus liefert `GetManagedObjects` als HashMap in beliebiger Reihenfolge, bluetoothctl verwirft ein Device1, dessen Adapter es noch nicht kennt (`client/main.c: device_added`). Der Shim hat jetzt einen eigenen ObjectManager, der Eltern vor Kindern liefert. Das hätte auch auf echter Hardware zufällig Geräte verschluckt.
- **Startreihenfolge in Floss:** Floss meldet einen Adapter manchmal als „enabled“, bevor es ihn als „present“ meldet. Der Shim hat dabei den Zustand verloren; jetzt egal, in welcher Reihenfolge.
- **Sysprops wirkungslos:** Das Modul schrieb die Datei ohne `[Sysprops]`-Abschnitt; Floss liest nur Schlüssel darin. Behoben, der VM-Test setzt jetzt einen Sysprop und prüft dessen Wirkung.
- **RemoveDevice kam zurück:** Floss meldet nach dem Entfernen noch den Bond-Status, der Shim hat das Gerät daraufhin neu angelegt. Jetzt erzeugt nur Discovery, eine Verbindung oder ein Pairing ein Geräteobjekt.
- **Just Works fragte den Agenten:** Bei selbst gestartetem Pairing ruft bluetoothd den Agenten nicht; der Shim tat es (GNOME hätte einen unnötigen Dialog gezeigt). Angeglichen.
- **Stille Fehler:** Scheiterte die Verbindung zu Floss, lief der Shim weiter und zeigte einen eingefrorenen Baum. Jetzt beendet er sich und systemd startet ihn neu.

## Befunde aus dem Floss-Quelltext

- **Nur ein Adapter gleichzeitig.** Jeder btadapterd will den Busnamen `org.chromium.bluetooth`; ein zweiter Controller startet nie. Für Desktops mit einem Adapter egal, für Rechner mit USB-Dongle plus internem Chip nicht.
- `SetFlossEnabled` startet und stoppt bluetoothd per `initctl` (Upstart). Unter systemd läuft das ins Leere. Das Modul regelt den Wechsel selbst und löst die Migration der Pairings einmalig über `SetFlossEnabled(true)` aus.
- Der Pfad heißt `/var/lib/bluetooth/bluetooth-daemon.current`, nicht `/var/lib/misc/...`. PLAN.md ist korrigiert.
- btmanagerd hängt für Suspend an ChromeOS-powerd. Auf dem Desktop braucht es logind.
- btmanagerd startet btadapterd nicht als `btadapterd@N.service`, sondern als `btadapterd@N_M`; der Shim und der Test hängen deshalb nicht am Unit-Namen.
- Pairing hat in Floss keinen Agenten: Anfragen kommen als Callbacks an alle Clients. Der Shim leitet sie an den BlueZ-Agenten weiter.
- `SetPasskey` braucht genau 4 Bytes, sonst stürzt btadapterd ab. Der Shim sendet immer 4 Bytes.
- **Audio:** Im Standard-Build gibt es für A2DP nur SBC, als Quelle nur 44,1 kHz. AAC braucht `bt_nonstandard_codecs`, den MMC-Daemon und FFmpeg. LDAC und aptX gibt es nicht. Den Takt gibt der Stack vor; PCM läuft roh über `/var/run/bluetooth/audio/.a2dp_data`. HFP-Audio kommt über `.sco_data`, mSBC und LC3 werden im Host codiert.

## Noch offen

- **Pairing mit Passkey/Bestätigung** (Agent im Test) und eingehendes Pairing. LE Just Works läuft. Inquiry kann Bumbles Controller nicht emulieren (Classic-Pairing und A2DP gehen inzwischen, siehe Audio), und LE-Privacy ist im Test aus, weil Bumbles virtueller Link mit privaten Adressen nicht klarkommt.
- **Audio, weitere Richtungen** (Fahrplan unten).
- **GATT, Advertising, Profile** im Shim fehlen noch.

## Fahrplan Veröffentlichung auf GitHub

1. **LICENSE:** Apache-2.0-Text ins Repo-Root (die Crates sagen es schon, Floss ist Apache-2.0, die Patches unter `nix/patches/` sind abgeleiteter Floss-Code).
2. **Persönliches raus:** Home-Pfade in `docs/floss-audio.md` und `docs/floss-dbus-api.md` relativ machen (`upstream/bt`, Tag android-17.0.0_r2); die echte P40i-Adresse im Test in `audio/src/volume.rs` durch eine erfundene ersetzen. Die Autoren-Mail in der Historie bleibt sichtbar.
3. **Doku:** `STATUS.md` (internes Protokoll) nach `docs/` oder in Roadmap/Changelog umbauen; englisches README mit Zweck, Status „experimentell“, getesteter Hardware, Schnellstart (`nix build`, NixOS-Modul) und Warnung, dass es BlueZ ersetzt und `gate1.sh` ins System greift.
4. **Nachbaubar aus frischem Klon:** prüfen, ob der Flake Floss selbst holt (fetchgit mit Hash) oder das ignorierte lokale `upstream/` braucht; sonst umstellen. `nix build` und `nix flake check` in einem frischen Klon.
5. **Branch:** `wip/nix-build` nach `main` bringen (mergen oder squashen).
6. **CI:** GitHub Action mit `nix build` und den Unit-Tests; VM-Tests mit KVM auf Linux-Runnern.

Danach: **Kopfhörer als PipeWire-Device** mit Profilen (A2DP/AAC, A2DP/SBC, HFP) und Routen (Lautstärke, Latenz-Korrektur), damit pavucontrol ihn unter „Konfiguration“ zeigt.

## Was du entscheiden oder tun musst

1. **Gate 1 auf echter Hardware:** läuft (siehe oben). Zurück zu BlueZ mit `scripts/gate1.sh down`.
2. **Branch:** Alles liegt auf `wip/nix-build`; `master` hat nur den Plan.
3. **Differentieller Test:** gebaut, siehe oben.
