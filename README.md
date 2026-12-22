# Meety

Macht aus den Meeting-Transkripten von Hex eine durchsuchbare Mac-App. Gebaut in Rust mit [Rune](https://github.com/anomalyco/rune). Neue Aufnahmen erscheinen von selbst, sobald Hex sie fertig transkribiert hat. Meety liest den Hex-Ordner nur und schreibt nie hinein.

Jedes neue Meeting fasst Meety über die angemeldete `claude`-CLI zusammen. Dabei geht das Transkript an Anthropic. Zusammenfassung, Titel und Sprechernamen lassen sich in der App ändern; jeder Stichpunkt trägt seine Belege aus dem Transkript.

## Install with Homebrew

For your own Apple silicon Macs with macOS 14 or later. This repository is private and doubles as the tap, so it takes SSH access to GitHub and a logged-in `gh`:

```sh
brew tap schmidfelix/meety git@github.com:schmidfelix/meety.git
brew install --cask schmidfelix/meety/meety
```

Meety is not notarized, so macOS blocks the first start. Allow it once under System Settings > Privacy & Security > Open Anyway. Homebrew carries that approval over to updates as long as the signing certificate stays the same, and so does macOS with the calendar permission.

```sh
brew update && brew upgrade --cask meety              # update
brew uninstall --cask meety                           # remove the app, keep all meetings
brew uninstall --zap --cask meety                     # also move ~/Library/Application Support/Meety to the Trash
```

With nix-darwin and `homebrew.onActivation.cleanup = "zap"`, declare the tap and the cask before the next `darwin-rebuild`. Otherwise it removes Meety with `--zap`, including the meetings.

To let Claude Code read the meetings, register the installed app:

```sh
claude mcp remove --scope user meety                  # only if an older path is registered
claude mcp add --scope user meety -- /Applications/Meety.app/Contents/MacOS/meety mcp
```

### Release a new version

Raise `version` in `Cargo.toml`, run `nix develop -c cargo check` to update `Cargo.lock`, commit on `main`, then:

```sh
./release.sh --dry-run    # test, build and check, publish nothing
./release.sh              # tag, GitHub release, cask update, push; safe to run again after an interruption
```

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
| `MEETY_TEST_KALENDER` | nur Debug: `offen`, `verweigert` oder JSON-Datei mit erfundenen Terminen; der Dialog von macOS bleibt dann aus | echter Kalender |
| `MEETY_TEST_ANTWORT` | nur Debug: Datei statt KI-Antwort; beginnt sie mit `FEHLER`, schlägt der Aufruf fehl | echte KI |

## Meetings in Claude Code (MCP)

`meety mcp` ist ein MCP-Server über stdin und stdout. Er liest nur, öffnet kein Fenster und läuft neben der App. Einmal für alle Projekte eintragen:

```sh
claude mcp add --scope user meety -- /Users/schmid/Developer/private/meety/target/bundle/Meety.app/Contents/MacOS/meety mcp
```

| Werkzeug | Parameter |
| --- | --- |
| `search_meetings` | `queries` (1 bis 30 Alternativen), `sort` (`relevance`, `newest`), `folder`, `from`, `to`, `limit` (10, höchstens 50) |
| `list_meetings` | `folder`, `from`, `to`, `limit` (50, höchstens 100), `offset` |
| `get_transcript` | `id`, `start`, `end`; ab etwa 40.000 Zeichen in Teilen mit `next_start` |
| `get_summary` | `id` |

Was Claude damit liest, geht an Anthropic. Nach einem Update der App, das die Datenbank ändert, braucht eine offene Claude-Sitzung einen Neustart. `live_question` und `tool_times` in `src/mcp.rs` prüfen Antworten der echten KI und Antwortzeiten, beide nur auf Zuruf.

## Im Hintergrund prüfen

Beim Entwickeln keine Fenster öffnen, sie reißen den Fokus an sich. Debug-Builds zeichnen ohne Fenster in eine Datei und melden dabei die Bildzeiten:

```sh
MEETY_DATA_DIR=/tmp/meety-test target/debug/meety --snap start.png --theme dark
MEETY_DATA_DIR=/tmp/meety-test target/debug/meety --snap suche.png --script eingaben.json --realtime --at 1.8
```

`eingaben.json` ist eine Liste wie `[{"t":0.6,"type":"key","name":"k","cmd":true},{"t":0.8,"type":"type","text":"plan"}]`. `--realtime` ist nötig, sobald Import oder Hintergrundabfragen mitspielen. Ohne `MEETY_TEST_ANTWORT` ruft jeder Lauf mit `--realtime` für offene Meetings wirklich die KI auf. Für Messungen mit `--release --features rune/tooling` bauen. Natives Glas ist so nicht zu sehen, dort steht eine deckende Ersatzfarbe.

Echte Meeting-Inhalte gehören nicht ins Repo, auch nicht als Bildschirmfoto oder Testdaten.

## Aufbau

- `src/db.rs`: SQLite, Migrationen, Volltextindex
- `src/hex.rs`: Import aus dem Hex-Ordner
- `src/ai.rs`, `prompts/`: Aufruf der `claude`-CLI und Zerlegen ihrer Antwort
- `src/summary.rs`: Zusammenfassung als Editortext, Belege und Kästchen
- `src/mcp.rs`: MCP-Server `meety mcp`, Suche für die KI
- `src/filing.rs`: Ordner, Tags, Zuordnung zu Terminen und Serien
- `src/jobs.rs`: Schreiber und Zusammenfassen im Hintergrund
- `src/ui.rs`: Zustand, Liste, Suche, Tasten
- `src/detail.rs`: Seite eines Meetings
- `src/calendar.rs`: Termine aus macOS lesen und Meetings zuordnen
- `DESIGN.md`: Regeln für die Gestaltung
