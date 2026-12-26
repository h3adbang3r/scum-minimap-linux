# SCUM MiniMap für Linux

Native Minimap für [SCUM](https://store.steampowered.com/app/513710/SCUM/) unter Linux,
geschrieben in Rust. Gedacht für **KDE Plasma unter Wayland** (CachyOS, Arch).
Inspiriert von [Mike-Rafone-SCUM/MiniMap](https://github.com/Mike-Rafone-SCUM/MiniMap)
für Windows; Karte, POIs und Schrift stammen beim Bauen aus diesem Projekt.

## Wie es funktioniert

| Aufgabe | Lösung |
|---|---|
| Overlay über dem Spiel | Layer-Shell-Fenster auf der Ebene *overlay*: liegt auch über Vollbild-Spielen und lässt alle Klicks durch |
| Position | SCUMs **Copy Location** schreibt `{X=… Y=… Z=…\|P=… Y=… R=…}` in die Zwischenablage, die Minimap liest sie direkt aus SCUMs X11-Zwischenablage (XWayland), sonst aus der Wayland-Zwischenablage |
| Copy-Taste drücken | per XTest direkt in XWayland an SCUM, sonst virtuelle Tastatur über `/dev/uinput`; kommt keine Position, wird nach drei Versuchen der andere Weg genommen. Nur solange SCUM aktiv ist |
| Ist SCUM aktiv? | kleines KWin-Skript meldet das aktive Fenster über D-Bus |
| Hotkeys, Chat-Pause | liest die Tastaturen über evdev (Gruppe `input`) |

## Windows

Derselbe Code baut auch für Windows (ohne .NET): GitHub Actions erstellt bei jedem Push ein
Zip mit `scum-minimap.exe` und den Kartendaten. Es liegt unter **Actions → Build → (Lauf) →
Artifacts → scum-minimap-windows-…** und ist nur für Mitglieder dieses privaten Repos sichtbar;
die Kartendaten dürfen nicht öffentlich weitergegeben werden. Einrichtung steht in
[`packaging/windows/LIESMICH.txt`](packaging/windows/LIESMICH.txt), das auch im Zip liegt.

| Aufgabe | Windows |
|---|---|
| Overlay | zwei *layered* Fenster, immer oben; die Minimap lässt alle Klicks durch, die große Karte nimmt die Maus, aber nie den Fokus. SCUM muss im Modus *Randloses Fenster* laufen |
| Position | Copy Location → Win32-Zwischenablage (neue Sequenznummer = SCUM hat geantwortet) |
| Copy-Taste drücken | `SendInput` mit Scancode, nur solange SCUM aktiv ist |
| Ist SCUM aktiv? | Vordergrundfenster gehört zu `SCUM.exe` / `SCUM-Win64-Shipping.exe` |
| Hotkeys, Chat-Pause | Low-Level-Tastatur-Hook (liest nur mit, schluckt keine Taste) |
| Hauptmenü | `%LOCALAPPDATA%\SCUM\Saved\Logs\SCUM.log` |

Gemeinsam für beide Systeme sind `app.rs` (Verhalten), `mapctl.rs` (große Karte), Zeichnen,
Daten, Navigation und Einstellungsfenster; Linux-Teile liegen in `linux.rs` und den
Wayland-/evdev-Modulen, Windows-Teile in `src/win/`.

## Installation (Arch / CachyOS)

```bash
git clone https://github.com/h3adbang3r/scum-minimap-linux.git
cd scum-minimap-linux/packaging/arch
makepkg -sif
sudo usermod -aG input $USER     # für Hotkeys und Chat-Pause, danach neu anmelden
scum-minimap doctor
```

Aktualisieren:

```bash
cd scum-minimap-linux && git pull
cd packaging/arch && makepkg -sif
```

Eine laufende Minimap bemerkt die neue Version nach etwa einer Sekunde und startet sich selbst
neu; SCUM muss nicht neu gestartet werden. Von Hand geht das in den Einstellungen mit
**Minimap neu starten**.

## Einrichtung

1. In SCUM unter *Steuerung* **Copy Location** auf **F11** legen.
2. In Steam: **SCUM → Eigenschaften → Allgemein → Startoptionen**:
   ```
   scum-minimap launch %command%
   ```
   Die Minimap startet mit dem Spiel und beendet sich mit ihm.
   Andere Optionen bleiben möglich, z. B. `gamemoderun scum-minimap launch %command%`.
3. Fertig. Die Minimap erscheint oben rechts, sobald SCUM im Vordergrund ist und ein Spiel läuft (im Hauptmenü bleibt sie aus).

Ohne Steam-Option geht auch `scum-minimap` in einem Terminal (Ausgaben mit `--verbose`).
Das Protokoll der Steam-Variante liegt in `~/.local/state/scum-minimap/scum-minimap.log`.

## Tasten (Standard)

| Taste | Funktion |
|---|---|
| F10 | Minimap ein/aus |
| Num + / Num − | hinein/heraus zoomen |
| M | große Karte auf/zu (zusammen mit SCUMs eigener Karte); beim Tippen in Chat oder Suchfeld ignoriert |
| Esc | große Karte schließen |
| T | Chat geöffnet: Position pausiert bis Enter oder Esc |

## Große Karte

M öffnet über SCUMs Karte eine eigene Vollbild-Karte mit allen POIs und deiner Position.
Mausrad zoomt zur Mausposition, mit gedrückter linker Taste verschiebst du die Karte,
„Zu mir“ unten links springt zurück zu dir. M oder Esc schließen sie wieder; die Minimap ist
so lange ausgeblendet.

Zoomst du unter 1,0× heraus, blendet sich die Karte aus und SCUMs eigene Karte darunter wird
sichtbar, etwa für Serverzonen und Airdrops. Die Maus geht dann an SCUM; unten links bleibt nur
ein kleiner Hinweis: Klick oder Mausrad darauf holt die MiniMap-Karte zurück.

Rechts sitzt eine Seitenleiste wie im Original:

- Position mit Sektor, Ort und Koordinaten
- **Ebenen**: Sektorraster und Ortsnamen ein/aus
- **Markierungen**: jede Gruppe mit Schalter, aufgeklappt jede Kategorie einzeln (mit Anzahl), dazu Alle/Keine
- **Einstellungen …** öffnet das Einstellungsfenster

## Navigation

Rechtsklick auf die große Karte setzt ein Ziel: auf eine Markierung (dann mit ihrem Namen)
oder auf einen beliebigen Punkt. Die Route läuft über das Straßennetz des Originals
(schnellste Strecke, befestigte Straßen bevorzugt) und wird bei jeder neuen Position neu
berechnet. Liegt keine Straße sinnvoll dazwischen, zeigt eine gestrichelte Linie die Luftlinie.

- Große Karte: blaue Route, Zielkarte oben links mit Entfernung und Ankunftszeit, × löscht das Ziel
- Minimap: Route, Ziel, ein Pfeil am Rand zeigt zum Ziel, unten Entfernung und Ankunftszeit
- Rechtsklick auf das Ziel löscht es, am Ziel (unter 25 m) endet die Navigation von selbst

Unten links stehen Zoom-Knöpfe (die Mitte setzt den Zoom zurück) und der Deckkraft-Regler für
die Karte. Alles wird sofort in `config.toml` gespeichert.

## Gruppe

Mitspieler sehen sich gegenseitig auf Minimap und großer Karte: ein farbiger Pfeil mit Namen
in Blickrichtung. Wer außerhalb der Minimap ist, erscheint als Punkt in seiner Farbe am Rand.
Auf der großen Karte steht unten links eine Liste mit Sektor und Entfernung; wer seit 20 s
nichts gesendet hat, wird grau.

**Gemeinsame Marker und Navigation:** Wer ein Ziel setzt (Rechtsklick auf die große Karte),
zeigt es der Gruppe als Ring in seiner Farbe samt gestrichelter Route (abschaltbar unter
**Navigation mit der Gruppe teilen**). Der Knopf **Für Gruppe** auf der Zielkarte macht das Ziel
zum Gruppenmarker: eine Stecknadel mit Namen, die bleibt, auch wenn die Navigation endet
(jeder hat einen, ein neuer ersetzt den alten; nochmal drücken nimmt ihn zurück). Ein
Rechtsklick auf einen fremden Marker oder ein fremdes Ziel übernimmt es als eigenes Ziel.
Marker und Ziele erscheinen auf Minimap, großer Karte und über SCUMs eigener Karte.

Einrichten unter **Einstellungen → Gruppen**: einer drückt **Gruppe hinzufügen** (das erzeugt
einen Code wie `K7QPM-XR4TB`) und schickt den Code an die anderen, alle tragen denselben Code
ein, einen Namen und schalten **Position mit deinen Gruppen teilen** ein. Fertig.

**Mehrere Gruppen gleichzeitig** (bis zu fünf, z. B. Clan und Freunde): jede Gruppe hat ihren
eigenen Code, einen eigenen Namen (nur für dich sichtbar) und einen eigenen Schalter. Jede
Gruppe sieht nur ihre eigenen Mitglieder, deine Position, dein Ziel und dein Marker gehen an
alle eingeschalteten Gruppen. Die Liste auf der großen Karte zeigt jede Gruppe mit ihrem
Status; wer in zwei deiner Gruppen ist, wird auf der Karte nur einmal gezeichnet.

Ohne eigenen Server: Die Mitglieder finden sich über das BitTorrent-DHT (ein signierter
Eintrag unter einem Schlüssel, der aus dem Gruppencode abgeleitet ist) und verbinden sich
dann direkt per QUIC ([iroh](https://iroh.computer), mit Hole Punching). Geht keine direkte
Verbindung, laufen die verschlüsselten Daten über öffentliche iroh-Relays. Jeder kennt
danach jeden, auch wenn das DHT nur einen Teil der Gruppe listet. Nur wer den Code kennt,
wird angenommen; Code geheim halten.

Ein eigener Server ist nur nötig, wenn die öffentlichen Relays nicht erreichbar sind: dort
[`iroh-relay`](https://github.com/n0-computer/iroh/tree/main/iroh-relay) betreiben und die
URL bei allen unter **Erweitert → Eigener Relay-Server** eintragen.

Testen ohne SCUM, z. B. auf einem zweiten Rechner:
`scum-minimap group CODE Name "{X=-150000 Y=50000 Z=0|P=0 Y=90 R=0}"` tritt der Gruppe mit
dieser Position bei und listet die Mitglieder.

## Ingame-Uhr

SCUM verrät einem Programm die Uhrzeit nicht, deshalb läuft die Minimap eine eigene Uhr mit dem Zeitfaktor aus `SCUM.log` (`scum.TimeOfDaySpeed`, Standard 3.84). Gestellt wird sie auf zwei Wegen:

- von Hand: Einstellungen → Minimap → Ingame-Uhr, Zeit eintragen, „Stellen“.
- automatisch: Schaust du im Spiel auf die Uhr, schreibt SCUM eine Zeile ins Log. Die Minimap macht dann ein paar Screenshots und liest die Uhrzeit-Meldung links am Bildschirm. Die Ziffern 2, 3 und 9 kennt sie, die übrigen lernt sie, sobald die Uhr einmal von Hand gestellt ist (gespeichert in `clock-digits.txt` neben der config).

Unter KDE erlaubt KWin Screenshots nur Programmen mit einem Eintrag `X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2` in ihrer Desktop-Datei; das Paket bringt ihn mit. Testen: `scum-minimap watch-test` starten und in SCUM ein paar Mal auf die Uhr schauen. Wetter zeigt SCUM nirgends an, das gibt es daher nicht.

## Einstellungen

Im Startmenü unter **SCUM MiniMap Einstellungen**, mit `scum-minimap settings` oder über
**Einstellungen …** in der Seitenleiste der großen Karte. Das Fenster ist wie im Original
aufgebaut: dunkel, links die Kategorien **Allgemein** (Monitor, Positionsabfrage), **Minimap**
(Ecke, Abstand, Größe, Ausschnitt, Deckkraft, Drehen, Markierungen), **Große Karte** (Ebenen,
Deckkraft, Markierungen), **Tasten** und **Gruppen**. Mit `scum-minimap settings minimap|map|keys|group`
öffnet es direkt auf einer Seite. **Fertig** speichert und schließt.
Eine laufende Minimap übernimmt die Anzeige-Einstellungen sofort; geänderte Tasten
gelten nach dem nächsten Start.

Alles landet in `~/.config/scum-minimap/config.toml` (wird beim ersten Start angelegt):

| Schlüssel | Bedeutung |
|---|---|
| `copy_key` | Taste für Copy Location in SCUM (evdev-Name, z. B. `KEY_F11`) |
| `press_key` | `false`: Copy-Taste nicht automatisch drücken, nur die Zwischenablage lesen |
| `interval_ms` | wie oft die Position abgefragt wird |
| `size`, `corner`, `margin_x`, `margin_y` | Größe und Position (`top-right`, `top-left`, `bottom-right`, `bottom-left`) |
| `output` | fester Monitor, z. B. `DP-1` (`kscreen-doctor -o` zeigt die Namen). Leer: die Minimap folgt automatisch dem Monitor, auf dem SCUM läuft |
| `view_metres` | sichtbarer Kartenausschnitt in Metern |
| `rotate` | `true`: Karte dreht sich mit der Blickrichtung |
| `opacity` | Deckkraft 0 bis 1 |
| `poi_sections` | POI-Gruppen auf der Minimap |
| `map_key` | Taste für die große Karte (SCUMs Kartentaste, Standard `KEY_M`) |
| `map_poi_sections` | POI-Gruppen auf der großen Karte |
| `map_hidden_categories` | einzeln ausgeblendete Kategorien der großen Karte |
| `map_grid`, `map_labels` | Sektorraster und Ortsnamen auf der großen Karte |
| `map_opacity` | Deckkraft der großen Karte (0,2 bis 1) |
| `always_visible` | auch zeigen, wenn SCUM nicht im Vordergrund ist |
| `group_enabled`, `group_name` | Position mit den Gruppen teilen, eigener Name |
| `[[groups]]` mit `code`, `label`, `enabled` | eine Gruppe: Code, eigener Name für sie, an/aus (ein altes `group_code` wird übernommen) |
| `group_color` | eigene Farbe `#rrggbb`, leer: automatisch |
| `group_relay` | eigener iroh-relay statt der öffentlichen (leer lassen, wenn es so geht) |
| `only_in_game` | im Hauptmenü ausblenden, nur im laufenden Spiel zeigen (Standard an; erkannt über `SCUM.log` im Proton-Prefix, ohne Log wird normal gezeigt) |

## Fehlersuche

- `scum-minimap doctor` zeigt fehlende Rechte und Daten.
- `scum-minimap clipboard` zeigt, was gerade in der Zwischenablage steht. Nach F11 im Spiel
  muss dort eine Position stehen.
- Bleibt die Minimap unsichtbar: `scum-minimap --verbose` starten, SCUM anklicken und
  nachsehen, welche `class` als aktives Fenster gemeldet wird. Diese bei Bedarf in
  `game_classes` eintragen.

## Lizenz

Code: MIT. Karte und POIs stammen aus dem Original-Projekt bzw. von scum-map.com und
anderen Quellen (siehe deren `ATTRIBUTION.md`) und werden nicht in diesem Repo
verteilt. SCUM ist eine Marke von Gamepires/Jagex.
