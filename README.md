# Meety

Macht aus den Meeting-Transkripten von Hex eine durchsuchbare Mac-App. Gebaut in Rust mit [Rune](https://github.com/anomalyco/rune). Neue Aufnahmen erscheinen von selbst, sobald Hex sie fertig transkribiert hat. Meety liest den Hex-Ordner nur und schreibt nie hinein.

## Bauen, starten, testen

Nötig ist nur Nix, alles Weitere bringt `flake.nix` mit. Der erste Bau dauert einige Minuten.

```sh
nix develop -c cargo run            # App starten
nix develop -c cargo test           # Tests, ohne Fenster
nix develop -c cargo clippy --all-targets
nix develop -c ./bundle.sh          # target/bundle/Meety.app, lokal signiert
```

`cargo run -- import` führt einen Importdurchlauf ohne Fenster aus und zeigt Probleme an.

`meety kalender` zeigt den Stand des Kalenderzugriffs und, falls erlaubt, die Termine der nächsten Tage. Nur mit `meety kalender fragen` erscheint der Dialog von macOS. Die Erlaubnis gilt der App, von der aus gestartet wird, also über das Bundle prüfen (die Datei enthält echte Termine, danach löschen):

```sh
open -W --stdout /tmp/kalender.txt target/bundle/Meety.app --args kalender fragen
```

| Variable | Bedeutung | Vorgabe |
| --- | --- | --- |
| `MEETY_DATA_DIR` | Ordner von `meety.db` | `~/Library/Application Support/Meety` |
| `MEETY_HEX_DIR` | Meetings von Hex | `~/Library/Application Support/hex/meetings` |
| `MEETY_APPEARANCE` | `hell` oder `dunkel` erzwingen | wie das System |

## Im Hintergrund prüfen

Beim Entwickeln keine Fenster öffnen, sie reißen den Fokus an sich. Debug-Builds zeichnen ohne Fenster in eine Datei und melden dabei die Bildzeiten:

```sh
MEETY_DATA_DIR=/tmp/meety-test target/debug/meety --snap start.png --theme dark
MEETY_DATA_DIR=/tmp/meety-test target/debug/meety --snap suche.png --script eingaben.json --realtime --at 1.8
```

`eingaben.json` ist eine Liste wie `[{"t":0.6,"type":"key","name":"k","cmd":true},{"t":0.8,"type":"type","text":"plan"}]`. `--realtime` ist nötig, sobald Import oder Hintergrundabfragen mitspielen. Für Messungen mit `--release --features rune/tooling` bauen. Natives Glas ist so nicht zu sehen, dort steht eine deckende Ersatzfarbe.

Echte Meeting-Inhalte gehören nicht ins Repo, auch nicht als Bildschirmfoto oder Testdaten.

## Aufbau

- `src/db.rs`: SQLite, Migrationen, Volltextindex
- `src/hex.rs`: Import aus dem Hex-Ordner
- `src/calendar.rs`: Termine aus macOS lesen und Meetings zuordnen
- `src/ui.rs`: Zustand, Ansichten, Tasten
- `DESIGN.md`: Regeln für die Gestaltung
