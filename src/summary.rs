//! Zusammenfassung als bearbeitbarer Text. Belege und Kontrollkästchen sind Pills, also unteilbare
//! Zeichen mit eigener Kennung: Sie wandern im Editor mit ihrer Zeile und überstehen das Speichern.

use std::ops::Range;

use rune::{Block, Key, KeyEvent, Mark, MarkRange, TextEdit};

use crate::ai;

/// Eine Pill braucht eine Beschriftung; zu sehen ist nur ihr Symbol.
const LABEL: &str = "\u{2060}";
pub const TODO: &str = "todo";
pub const DONE: &str = "done";

/// Beleg einer Zeile, als Kennung `q<Version>:<Prüfsumme>:<seq,seq,…>`.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// Transkriptversion, für die `seqs` gilt.
    pub version: i64,
    /// Prüfsumme des Wortlauts, den die KI geschrieben hat.
    hash: u32,
    pub seqs: Vec<i64>,
}

impl Source {
    pub fn parse(id: &str) -> Option<Self> {
        let mut parts = id.strip_prefix('q')?.split(':');
        let (version, hash) = (parts.next()?.parse().ok()?, u32::from_str_radix(parts.next()?, 16).ok()?);
        let seqs = parts.next()?.split(',').map(|s| s.parse().ok()).collect::<Option<_>>()?;
        Some(Source { version, hash, seqs })
    }

    fn id(&self) -> String {
        let seqs: Vec<_> = self.seqs.iter().map(i64::to_string).collect();
        format!("q{}:{:x}:{}", self.version, self.hash, seqs.join(","))
    }
}

/// FNV-1a; anders als der Hasher der Standardbibliothek über Versionen hinweg gleich.
fn hash(s: &str) -> u32 {
    s.bytes().fold(0x811c_9dc5, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193))
}

/// Baut den Editortext aus den Zeilen der KI. `seqs[i]` ist die Zeilennummer der i-ten übergebenen
/// Transkriptzeile.
pub fn document(lines: &[ai::Line], version: i64, seqs: &[i64]) -> TextEdit {
    let (mut text, mut marks, mut blocks) = (String::new(), Vec::new(), Vec::new());
    let mut people: Vec<&str> = Vec::new();
    let pill = |text: &mut String, marks: &mut Vec<MarkRange>, id: String| {
        let start = text.len();
        text.push_str(LABEL);
        marks.push(MarkRange { start, end: text.len(), mark: Mark::Pill(id) });
    };
    for line in lines.iter().filter(|l| !l.text.trim().is_empty()) {
        let body = line.text.trim_start();
        let level = ((line.text.len() - body.len()) / 2).min(3) as u8;
        let (block, body, todo) = if let Some(b) = body.strip_prefix("- [ ] ") {
            (Block::Paragraph, b, Some(TODO))
        } else if let Some(b) = body.strip_prefix("- [x] ") {
            (Block::Paragraph, b, Some(DONE))
        } else if let Some(b) = body.strip_prefix("- ").or(body.strip_prefix("* ")) {
            (Block::Bullet(level), b, None)
        } else if body.starts_with('#') {
            (Block::Heading(3), body.trim_start_matches('#').trim_start(), None)
        } else {
            (Block::Paragraph, body, None)
        };
        // Die KI hält die Grenze nicht immer ein. Das Wichtigste steht oben, also entfällt der Rest.
        if todo.is_some() {
            let person = body.split_once(':').map_or("", |(who, _)| who.trim());
            if people.len() == 8 || people.iter().filter(|p| **p == person).count() == 3 {
                continue;
            }
            people.push(person);
        }
        if !blocks.is_empty() {
            text.push('\n');
        }
        blocks.push(block);
        if let Some(id) = todo {
            pill(&mut text, &mut marks, id.into());
        }
        let start = text.len();
        for (i, part) in body.split("**").enumerate() {
            let start = text.len();
            text.push_str(part);
            if i % 2 == 1 && !part.is_empty() {
                marks.push(MarkRange { start, end: text.len(), mark: Mark::Bold });
            }
        }
        if !line.sources.is_empty() {
            let seqs = line.sources.iter().map(|i| seqs[*i]).collect();
            let source = Source { version, hash: hash(text[start..].trim()), seqs };
            pill(&mut text, &mut marks, source.id());
        }
    }
    TextEdit::from_parts(text, marks, blocks)
}

pub fn load(html: &str) -> TextEdit {
    let edit = TextEdit::from_html(html);
    if edit.text.is_empty() { TextEdit::new("").rich() } else { edit }
}

/// Reiner Text ohne Symbole, für den Suchindex.
pub fn plain(html: &str) -> String {
    load(html).text.replace(LABEL, "")
}

/// Lesbarer Text mit Überschriften, Einzügen und Kästchen, aber ohne Belege.
pub fn markdown(html: &str) -> String {
    let edit = load(html);
    let lines = edit.paragraphs().into_iter().map(|p| {
        let text = edit.text[p.range.clone()].replace(LABEL, "");
        let todo = edit.pills().find(|(r, id)| p.range.contains(&r.start) && [TODO, DONE].contains(id));
        match (todo, p.block) {
            (Some((_, id)), _) => format!("- [{}] {text}", if id == DONE { "x" } else { " " }),
            (_, Block::Heading(_)) => format!("### {text}"),
            (_, Block::Bullet(level)) => format!("{}- {text}", "  ".repeat(level.into())),
            _ => text,
        }
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Weder Text noch Symbole.
pub fn is_blank(edit: &TextEdit) -> bool {
    edit.text.trim().is_empty()
}

fn paragraph(edit: &TextEdit, byte: usize) -> Range<usize> {
    let text = &edit.text;
    let start = text[..byte].rfind('\n').map_or(0, |i| i + 1);
    start..text[byte..].find('\n').map_or(text.len(), |i| byte + i)
}

/// Belege der Zeile, in der `byte` liegt, mit ihrer Stelle im Text.
pub fn sources_at(edit: &TextEdit, byte: usize) -> Vec<(Range<usize>, String)> {
    let line = paragraph(edit, byte.min(edit.text.len()));
    let inside = |r: &Range<usize>| line.start <= r.start && r.end <= line.end;
    edit.pills().filter(|(r, id)| inside(r) && id.starts_with('q')).map(|(r, id)| (r, id.to_owned())).collect()
}

/// Ob der Nutzer den Wortlaut der Zeile seit der KI-Fassung geändert hat.
pub fn is_changed(edit: &TextEdit, pill: &Range<usize>, source: &Source) -> bool {
    hash(edit.text[paragraph(edit, pill.start)].replace(LABEL, "").trim()) != source.hash
}

/// Hakt die Aufgabe mit dem Kästchen an `byte` ab oder wieder an.
pub fn toggle_todo(edit: &mut TextEdit, byte: usize) {
    let line = paragraph(edit, byte.min(edit.text.len()));
    let found = edit.pills().find(|(r, id)| line.contains(&r.start) && [TODO, DONE].contains(id));
    if let Some((range, done)) = found.map(|(r, id)| (r, id == DONE)) {
        let caret = edit.range();
        edit.replace_with_pill(range, if done { TODO } else { DONE }, LABEL);
        edit.set_selection(caret.0, caret.1);
    }
}

/// Läuft vor jeder Taste des Editors und hält Belege am Ende ihrer Zeile. `true`: erledigt.
pub fn before_key(edit: &mut TextEdit, ev: &KeyEvent) -> bool {
    let (a, b) = edit.range();
    if a != b || ev.mods.cmd || ev.mods.ctrl {
        return false;
    }
    let sources = sources_at(edit, a);
    let (Some(first), Some(last)) = (sources.first(), sources.last()) else { return false };
    let (start, end) = (first.0.start, last.0.end);
    // Steht hinter den Belegen schon Text, gibt es nichts zu ordnen.
    if end != paragraph(edit, a).end {
        return false;
    }
    match ev.key {
        // Getippt und gelöscht wird vor dem Symbol, auch wenn der Cursor dahinter steht.
        Key::Text(_) | Key::Backspace if a > start && start > paragraph(edit, a).start => edit.set_caret(start),
        // Am Zeilenende beginnt eine neue, unbelegte Zeile.
        Key::Enter if a >= start => edit.set_caret(end),
        // Mitten in der Zeile behalten beide Hälften den Beleg.
        Key::Enter if !edit.text[paragraph(edit, a).start..a].replace(LABEL, "").trim().is_empty() => {
            edit.undo_group(|e| {
                for (_, id) in &sources {
                    e.insert_pill(id.clone(), LABEL);
                }
                e.key(ev, None);
            });
            return true;
        }
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::Mods;

    const MD: &str =
        "### Beete\n- Möhren säen ⟦1,3⟧\n  - bis März ⟦2⟧\n- **Wichtig**: gießen\n### To-dos\n- [ ] Ich: Saatgut ⟦2-3⟧";

    fn sample() -> TextEdit {
        document(&ai::lines(MD, "", 3, true), 4, &[10, 11, 12])
    }

    fn press(e: &mut TextEdit, key: Key) {
        let ev = KeyEvent { key, mods: Mods::default() };
        e.set_return_inserts_newline(true);
        if !before_key(e, &ev) {
            e.key(&ev, None);
        }
    }

    /// Zeilen als `Text[Belege]`.
    fn shown(e: &TextEdit) -> Vec<String> {
        let line = |p: Range<usize>| {
            let seqs = sources_at(e, p.start).into_iter().map(|(_, id)| Source::parse(&id).unwrap().seqs);
            format!("{}{}", e.text[p].replace(LABEL, ""), seqs.map(|s| format!("{s:?}")).collect::<String>())
        };
        e.paragraphs().into_iter().map(|p| line(p.range)).collect()
    }

    fn caret(e: &mut TextEdit, at: &str) {
        e.set_caret(e.text.find(at).unwrap());
    }

    #[test]
    fn markdown_becomes_an_editable_document() {
        let e = sample();
        let lines =
            ["Beete", "Möhren säen[10, 12]", "bis März[11]", "Wichtig: gießen", "To-dos", "Ich: Saatgut[11, 12]"];
        assert_eq!(shown(&e), lines);
        let (h, b) = (Block::Heading(3), Block::Bullet(0));
        let blocks = [h, b, Block::Bullet(1), b, h, Block::Paragraph];
        assert_eq!(e.paragraphs().iter().map(|p| p.block).collect::<Vec<_>>(), blocks);

        let saved = e.to_html();
        let back = load(&saved);
        assert_eq!(shown(&back), lines);
        assert_eq!(back.to_html(), saved);
        assert_eq!(back.pills().filter(|(_, id)| *id == TODO).count(), 1);
        assert!(plain(&saved).starts_with("Beete\nMöhren säen\n"), "{:?}", plain(&saved));
        let mut done = back;
        let at = done.text.find("Ich").unwrap();
        toggle_todo(&mut done, at);
        assert_eq!(
            markdown(&done.to_html()),
            "### Beete\n- Möhren säen\n  - bis März\n- Wichtig: gießen\n### To-dos\n- [x] Ich: Saatgut"
        );
        for bad in ["", "q", "q1", "q1:zz:1", "q1:ff:", "q1:ff:1,x", "todo"] {
            assert_eq!(Source::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn todo_lists_stay_short() {
        let md: String =
            (0..5).flat_map(|i| ["Ich", "Anna", "Ben"].map(|p| format!("- [ ] {p}: Aufgabe {i}\n"))).collect();
        let e = document(&ai::lines(&md, "", 0, true), 1, &[]);
        assert_eq!(e.pills().count(), 8);
        assert_eq!(e.text.matches("Ich:").count(), 3);
        assert!(e.text.contains("Ich: Aufgabe 0") && !e.text.contains("Aufgabe 3"));
    }

    #[test]
    fn sources_stay_with_their_line() {
        let mut e = sample();
        let before = e.to_html();
        // Hinter dem Symbol getippt, landet der Text trotzdem davor.
        caret(&mut e, "\nbis");
        press(&mut e, Key::Text(" bald".into()));
        assert_eq!(shown(&e)[1], "Möhren säen bald[10, 12]");
        // Löschen trifft den Text, nicht den Beleg.
        caret(&mut e, "\nbis");
        press(&mut e, Key::Backspace);
        assert_eq!(shown(&e)[1], "Möhren säen bal[10, 12]");
        // Eine neue Zeile am Ende hat keinen Beleg.
        press(&mut e, Key::Enter);
        press(&mut e, Key::Text("Neu".into()));
        assert_eq!(shown(&e)[1..4], ["Möhren säen bal[10, 12]", "Neu", "bis März[11]"]);
        // Davor eingefügt.
        caret(&mut e, "Möhren");
        press(&mut e, Key::Enter);
        assert_eq!(shown(&e)[1..3], ["", "Möhren säen bal[10, 12]"]);
        // Geteilt behalten beide Hälften den Beleg.
        caret(&mut e, " säen");
        press(&mut e, Key::Enter);
        assert_eq!(shown(&e)[2..4], ["Möhren[10, 12]", " säen bal[10, 12]"]);
        for _ in 0..30 {
            e.undo();
        }
        assert_eq!(e.to_html(), before);
    }

    #[test]
    fn deleting_and_moving_a_line_takes_its_source_along() {
        let mut e = sample();
        let (start, end) = (e.text.find("Möhren").unwrap(), e.text.find("bis März").unwrap());
        e.set_selection(start, end);
        let copy = e.selected_html();
        press(&mut e, Key::Backspace);
        assert_eq!(shown(&e)[..2], ["Beete", "bis März[11]"]);
        // So fügt der Editor eigene Kopien wieder ein.
        caret(&mut e, "\nTo-dos");
        press(&mut e, Key::Enter);
        e.paste_html_with_pills(&copy, "");
        assert_eq!(shown(&e)[3], "Möhren säen[10, 12]", "{:?}", shown(&e));
        for _ in 0..5 {
            e.undo();
        }
        assert_eq!(e.to_html(), sample().to_html());
    }

    #[test]
    fn a_source_knows_whether_its_line_was_changed() {
        let mut e = sample();
        let changed = |e: &TextEdit| {
            let (range, id) = sources_at(e, e.text.find("Ich").unwrap()).remove(0);
            is_changed(e, &range, &Source::parse(&id).unwrap())
        };
        assert!(!changed(&e) && !changed(&load(&e.to_html())));
        let at = e.text.find("Ich").unwrap();
        toggle_todo(&mut e, at);
        assert_eq!(e.pills().filter(|(_, id)| *id == DONE).count(), 1);
        assert!(!changed(&e), "Abhaken ändert den Wortlaut nicht");
        caret(&mut e, "Ich");
        press(&mut e, Key::Text("Nur ".into()));
        assert!(changed(&e));
    }
}
