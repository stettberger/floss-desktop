# Protokoll

Befunde und Entscheidungen in der Reihenfolge, in der sie anfielen, mit
Datum. Einträge werden nicht nachträglich umgeschrieben; was später anders
kam, steht weiter unten. Den aktuellen Stand fasst [STATUS.md](../STATUS.md)
zusammen.

## Befunde aus dem Floss-Quelltext (4.12.2026)

- **Nur ein Adapter gleichzeitig.** Jeder btadapterd will den Busnamen `org.chromium.bluetooth`; ein zweiter Controller startet nie. Für Desktops mit einem Adapter egal, für Rechner mit USB-Dongle plus internem Chip nicht.
- `SetFlossEnabled` startet und stoppt bluetoothd per `initctl` (Upstart). Unter systemd läuft das ins Leere. Das Modul regelt den Wechsel selbst und löst die Migration der Pairings einmalig über `SetFlossEnabled(true)` aus.
- Der Pfad heißt `/var/lib/bluetooth/bluetooth-daemon.current`, nicht `/var/lib/misc/...`. PLAN.md ist korrigiert.
- btmanagerd hängt für Suspend an ChromeOS-powerd. Auf dem Desktop braucht es logind.
- btmanagerd startet btadapterd nicht als `btadapterd@N.service`, sondern als `btadapterd@N_M`; der Shim und der Test hängen deshalb nicht am Unit-Namen.
- Pairing hat in Floss keinen Agenten: Anfragen kommen als Callbacks an alle Clients. Der Shim leitet sie an den BlueZ-Agenten weiter.
- `SetPasskey` braucht genau 4 Bytes, sonst stürzt btadapterd ab. Der Shim sendet immer 4 Bytes.
- **Audio:** Im Standard-Build gibt es für A2DP nur SBC, als Quelle nur 44,1 kHz. AAC braucht `bt_nonstandard_codecs`, den MMC-Daemon und FFmpeg. LDAC und aptX gibt es nicht. Den Takt gibt der Stack vor; PCM läuft roh über `/var/run/bluetooth/audio/.a2dp_data`. HFP-Audio kommt über `.sco_data`, mSBC und LC3 werden im Host codiert.

## Differentieller Test gegen bluetoothd (5.12.2026)

[nix/tests/differential.nix](../nix/tests/differential.nix): dasselbe Szenario auf bluetoothd und auf Floss + Shim, nach jedem Schritt `GetManagedObjects` verglichen, Bericht in `differential-report.txt` (`scripts/vm-test.sh differential`). **Stand: keine Kernunterschiede mehr.** Angeglichen: Pairable (Standard aus, an mit Agent), Alias über Power-Zyklen und sofort nach dem Einschalten, Adresse/Name im ausgeschalteten Zustand, Class/Appearance/Icon/RSSI nur wenn bekannt, ohne Agent wird abgelehnt, Discovery pro Client (läuft weiter, wenn Floss sie selbst beendet; endet mit dem Client). Bekannt und nur im Bericht:
- GATT-Objekte (service/char/desc) fehlen im Shim.
- Just Works: bluetoothd fragt den Agenten (RequestAuthorization), Floss nicht.

## Was der VM-Test gefunden hat (4./5.12.2026, behoben)

- **Ordnungszyklus im Modul:** Der Shim hing an `bluetooth.target`, btmanagerd startet *nach* `bluetooth.target`, der Shim nach btmanagerd. systemd hat den Shim-Job verworfen. Jetzt `multi-user.target`.
- **Geräte fehlten in bluetoothctl:** zbus liefert `GetManagedObjects` als HashMap in beliebiger Reihenfolge, bluetoothctl verwirft ein Device1, dessen Adapter es noch nicht kennt (`client/main.c: device_added`). Der Shim hat jetzt einen eigenen ObjectManager, der Eltern vor Kindern liefert. Das hätte auch auf echter Hardware zufällig Geräte verschluckt.
- **Startreihenfolge in Floss:** Floss meldet einen Adapter manchmal als „enabled“, bevor es ihn als „present“ meldet. Der Shim hat dabei den Zustand verloren; jetzt egal, in welcher Reihenfolge.
- **Sysprops wirkungslos:** Das Modul schrieb die Datei ohne `[Sysprops]`-Abschnitt; Floss liest nur Schlüssel darin. Behoben, der VM-Test setzt jetzt einen Sysprop und prüft dessen Wirkung.
- **RemoveDevice kam zurück:** Floss meldet nach dem Entfernen noch den Bond-Status, der Shim hat das Gerät daraufhin neu angelegt. Jetzt erzeugt nur Discovery, eine Verbindung oder ein Pairing ein Geräteobjekt.
- **Just Works fragte den Agenten:** Bei selbst gestartetem Pairing ruft bluetoothd den Agenten nicht; der Shim tat es (GNOME hätte einen unnötigen Dialog gezeigt). Angeglichen.
- **Stille Fehler:** Scheiterte die Verbindung zu Floss, lief der Shim weiter und zeigte einen eingefrorenen Baum. Jetzt beendet er sich und systemd startet ihn neu.

## Gate 1 auf echter Hardware (5.12.2026)

Mit [scripts/gate1.sh](../scripts/gate1.sh) (`up`/`down`/`status`): Floss und Shim aus dem Nix-Store, Units unter `/run`, `/var/lib/bluetooth` gesichert und bei `down` zurückgespielt, bluetoothd per `mask --runtime` gesperrt. MediaTek-Controller 0e8d:e616 (hci0).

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

`floss-pipewire` ([audio/](../audio/), Rust) läuft als User-Dienst neben PipeWire. Jeder Kopfhörer, den Floss meldet oder der beim Start schon verbunden ist, wird ein PipeWire-Ausgang (`Audio/Sink`, S16LE 44,1 kHz stereo). Spielt etwas darauf, startet es Floss' A2DP-Weg (`SetActiveDevice`, `StartAudioRequest`) und pumpt PCM in `/var/run/bluetooth/audio/.a2dp_data`. Untergelaufene Stellen füllt es mit Stille, weil Floss das nicht tut. Wird der Ausgang still (WirePlumber pausiert ihn nach 5 s), stoppt es den Stream.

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

### Doppelte Tastenanschläge (6.12.2026, ungeklärt)

- **Symptom:** Die Keychron K5 Pro (BR/EDR-HID) wiederholte Zeichen („Hallo Welttttttttt“), auch ohne Audio. Die automatische Tastenwiederholung des Kernels schlug zu, weil das Loslassen 0,5–1,4 s zu spät ankam.
- **Messung ohne root:** Das uhid-Gerät der Tastatur (`/dev/hidrawN`) ist für alle lesbar; ein kleiner Logger mit Zeitstempeln je Report reicht. Ergänzend btmon (sudo).
- **Befund:** Die Reports kamen schon am HCI gebündelt an, bis zu 12 mit 0 ms Abstand, und die Bündel lagen auf einem festen Raster von 1952,0 ms. Das ist kein Vielfaches des Sniff-Intervalls (7,5 ms). Floss schickte in den Pausen keinen Befehl; Controller oder Tastatur hielten die Pakete zurück.
- **Ausgeschlossen:** der Kopfhörer (ohne P40i gleich), USB-Autosuspend (nie aktiv), die Rolle (`bluetooth.core.classic.preferred_role=peripheral` greift, aber die Tastatur verlangt selbst den Rollentausch), Sniff Subrating (mit `HidSSRMaxLatency = 0` schickt Floss keins, Raster blieb), Floss' uhid-Pfad, der AAC-Build. Der Floss-Start von altem und AAC-Build schickt Controller und Tastatur Befehl für Befehl dasselbe.
- **Weg** nach einem vollständigen Neustart des Stacks (`gate1.sh _update`: btmanagerd, Shim, MMC, btadapterd) um 12:12; bleibt seitdem weg, auch mit AAC-Build und MMC an oder aus. Mehrere Neustarts nur von btadapterd vorher halfen nicht. Der Zustand entstand irgendwann nach 10:54 (Update auf den AAC-Build) und vor ~11:40; um 11:16 gab es einen Controller-Reset nach `urb submission failed (90)` beim SCO-Aufbau.
- **Nebenbefund:** Floss liest seine Quirk-Datenbank unter Linux aus `/var/lib/bluetooth/interop_database.conf`; weder das Modul noch gate1 legen sie dorthin, die Quirks aus `system/conf/interop_database.conf` sind also nicht aktiv. Jetzt verlinken Modul (tmpfiles) und gate1 die Datei aus Floss' Quellen dorthin.

### Koppeln über „Verbinden“ (6.12.2026)

- **Pixel 9a ließ sich aus blueman nicht verbinden:** blueman rief `Device1.Connect` auf dem ungekoppelten Telefon; der Shim gab das als `ConnectAllEnabledProfiles` weiter, Floss versuchte ohne Bond die Profile (nur AvrcpController), es passierte nichts, und 30 s später verwarf Floss das Gerät. bluetoothd koppelt dabei, weil die Gegenstelle beim Profilaufbau Authentifizierung verlangt. Der Shim koppelt jetzt bei `Connect`/`ConnectProfile` auf ein ungekoppeltes BR/EDR-Gerät (hat eine Geräteklasse, kein Link) zuerst über den Agenten und verbindet dann.

### Dateiübertragung (OBEX OPP, 6.12.2026)

- **Warum nicht obexd:** obexds Client öffnet RFCOMM über Kernel-Sockets, sein Server meldet sich über bluetoothds `ProfileManager1` an; unter Floss geht beides nicht (keine Kernel-Bluetooth-Sockets, der Host-Stack läuft im Userspace).
- **Weg:** `floss-pipewire` (der Sitzungsteil des späteren `floss-desktop`) bietet `org.bluez.obex` mit obexds Objektaufbau an (ObjectManager `/`, Client1, Session1, ObjectPush1, Transfer1, AgentManager1). Die Verbindungen kommen aus Floss' SocketManager: `ListenUsingRfcommWithServiceRecord("OBEX Object Push", 0x1105)` mit einem `Accept` ohne Timeout für eingehende, `CreateRfcommSocketToServiceRecord` für ausgehende (Floss macht die SDP-Suche). OBEX selbst (CONNECT, PUT, DISCONNECT) ist eigener Rust-Code. gate1 maskiert obexds User-Unit bis `down`, weil sonst obexd den Namen hält.
- **Stolperstein:** Im `BluetoothSocket`-Dict ist `fd` ein `Option<File>`, also noch einmal in `{"optional_value": h}` verpackt (wie jedes `Option` in Floss' D-Bus-Projektion).
- **Policy:** btadapterd (root) ruft `SocketManagerCallback` in der Verbindung des Benutzers auf; das braucht wie der Media-Callback eine Freigabe in der System-Bus-Policy.
- **Pixel 9a:** Laptop → Telefon (8 KB) und Telefon → Laptop (Foto, 3,8 MB) gingen; blueman fragte über seinen Agenten, nahm die Datei an und verschob sie in seinen Ordner (`org.blueman.transfer shared-path`). Eingehend nur **66 KB/s** (57 s). Floss' RFCOMM-Sockets haben MTU 1007; Android und obexd nehmen für OPP GOEP 2.0 über L2CAP (große Pakete, SRM), wenn der SDP-Eintrag eine L2CAP-PSM nennt. Floss kann einen solchen OPP-Eintrag anlegen (`CreateSdpRecord` mit `BtSdpOpsRecord`) und L2CAP-Sockets öffnen; das wäre der Weg zu mehr Tempo. Nebenbei lief A2DP zum Kopfhörer.

### File transfer over L2CAP (GOEP 2.0, 6.12.2026)

- **Setup:** floss-pipewire opens an RFCOMM listener without its own SDP record (`ListenUsingRfcomm`, flags encrypt|auth|no-SDP; with no-SDP and without a UUID btif would dereference a null UUID, Floss passes zeros) and an L2CAP listener (`ListenUsingL2capChannel`, dynamic PSM, ERTM). Channel and PSM arrive in `OnIncomingSocketReady` as Floss `Option`s. One OppServer record names both (`Bluetooth.CreateSdpRecord`; Floss adds GoepL2capPsm 0x0200 when `l2cap_psm` is set). The handle comes back through `BluetoothCallback.OnSdpRecordCreated`, which needs another policy line (root may send `org.chromium.bluetooth.BluetoothCallback`). Floss keeps records of clients that went away, so the handle and the btadapterd it belongs to go to `$XDG_RUNTIME_DIR/floss-pipewire-opp-sdp`, and the next start removes a stale record.
- **Sending:** `Bluetooth.SdpSearch(device, OPP)` answers through `OnSdpSearchComplete` with OppServer records; with a PSM, `CreateL2capChannel`, else RFCOMM as before. The Pixel's OPP record has one.
- **SRM** (Single Response Mode, headers 0x97/0x98): both sides ask for it on L2CAP; the Pixel grants it, and it uses it when it pushes to us.
- **Floss' L2CAP sockets are stream sockets on Linux;** Floss cuts what we write into SDUs of at most the peer's MTU (8191 from the Pixel; a 64 KiB OBEX packet becomes 8 SDUs plus 7 bytes). OBEX packet size is therefore not bound to the MTU; we advertise 0xFFFF.
- **Pixel 9a:** phone -> laptop 3.8 MB in 37 s (was 57 s over RFCOMM), laptop -> phone 4 MB in 36-41 s: about 100-110 KB/s. The Pixel refuses unknown file types with 0xCF Unsupported Media Type (a `.bin` test file); that is Android.
- **Where the rest goes (btmon during laptop -> phone):** I-frames of 1010 bytes (ERTM MPS; window 10, Floss' defaults for sockets, the same on Android); the phone acknowledges every 2-4 frames. 296 pauses over 30 ms, about 13 s of 36 s; 254 of them end with Number of Completed Packets, i.e. the host waits for the controller to get packets out, not for the peer or for Floss. Without them it would be about 170 KB/s. Suspects: Wi-Fi coexistence on the MediaTek combo chip and the Keychron's 7.5 ms sniff interval cutting into 5-slot packets. Not tested.
- **gate1:** `update` stopped floss-pipewire before asking for the sudo password; a forgotten password left file transfer down. It now asks first (`sudo -v`).

