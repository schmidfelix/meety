# Gestaltung

Ruhig, rund, dicht, mit wenig Farbe.

- **Zwei Ebenen.** Das Fenster ist die Glasfläche (`SystemMaterial::Glass` plus Schleier), darauf liegt die Seitenleiste. Der Inhalt liegt auf einer deckenden Karte. Lesetext steht nie auf Glas. Bei „Transparenz reduzieren“ wird die Glasfläche deckend.
- **Farbe.** Neutrales Grau und ein blauer Akzent, nur für Fokus, „Ich“ und Markierungen. Farben kommen immer aus dem `Kit` (`k.c.…`), nie als fester Wert in einer Ansicht. Sprecherfarben liefert `speaker_color`.
- **Schrift.** Systemschrift, Seitentitel in Serif (`TITLE`), Fließtext 14/22 (`BODY`), Zeiten mit Tabellenziffern (`TIME`).
- **Maße.** Lesespalte höchstens 760 breit mit 40 Rand. Radien: Zeilen der Seitenleiste 16 (Kapsel, 32 hoch), Inhaltszeilen 12, Kacheln 10, Markierungen 8. Zeilenflächen ragen seitlich über, der Text fluchtet mit der Spalte (`pressable`).
- **Bedienung.** Alles geht per Tastatur: ⌘K oder ⌘F sucht Titel, Pfeile wählen, Eingabe öffnet, Esc geht zurück an dieselbe Stelle, ⌘⇧B schaltet die Seitenleiste. Klickbares braucht Hover, Druck und Fokusring (`pressable` oder Kit-Bausteine).
- **Bewegung.** Inhalt ist ab dem ersten Bild voll zu sehen, nie blendet er sich erst ein. Ansichten und Popover bewegen sich höchstens 0,12 s über wenige Punkte, ohne Nachschwingen (`OPEN_SECONDS`). Schließen und Zurück sind sofort da, Tastenaktionen auch (`tx.instant()`). Nur die Seitenleiste federt länger (0,2 bis 0,3 s), weil sie einen großen Weg hat. Runes Standard (0,3 s Überblendung) gilt für Neues also ausdrücklich nicht. „Bewegung reduzieren“ gilt immer.
- **Meeting.** Die Zusammenfassung ist die Seite, das Transkript eine Spalte daneben (⌘T); unter 700 Punkten ersetzt es sie. Fortschritt, Fehler und Angebote stehen als eine Zeile im Text, nie als Fenster. Belege sind ein Symbol am Zeilenende, das nur erscheint, solange der Mauszeiger auf der Zeile steht (ganze Kartenbreite) oder das Popover offen ist; seinen Platz behält es immer. ⌘E öffnet sie für die Zeile mit dem Cursor. Was der Nutzer geschrieben hat, wird nie ungefragt ersetzt. Eigene Symbole im Text zeichnet `symbol`.
- **KI oder Mensch.** Zeilen der KI stehen in Grau (`ai_text`, mindestens 5,5:1), eigene und geänderte Zeilen in Textfarbe, Überschriften immer in Textfarbe. Es zählt der Wortlaut: Abhaken, Fettdruck, Teilen und Verschieben ändern nichts, das erste geänderte Zeichen macht die Zeile zur eigenen, Rückgängig wieder zu der der KI (`src/summary.rs`).
- **Titel.** Der eigene schlägt den der KI, dieser den des Termins. Der Titel des Termins steht, wenn er anders lautet, in der Metazeile und bleibt auffindbar.
- **Leisten.** Knöpfe, die auf den Text wirken, nehmen ihm nie den Fokus (`focusable(false)`, `preserve_focus_on_press`).
- **Popover.** Glas über dem Inhalt (`popover` in `src/detail.rs`), Lesetext darin auf mindestens 72 % Deckung. Öffnen und Schließen mit `tx.instant()`.
- **Zustände.** Leer, lädt, Fehler sind eigene Ansichten mit einem Satz, was los ist. Keine Knöpfe ohne Funktion.
- **Tempo.** Datenbank und Dateien laufen über `Latest` oder eigene Threads, lange Listen über `rows` (virtuell).
- **Prüfen.** Nur ohne Fenster, siehe README. Jede Ansicht hell, dunkel und bei 480 × 400 ansehen. Natives Glas nimmt der Nutzer im echten Fenster ab.
