//! The summary as editable text. References and checkboxes are pills, indivisible characters with an
//! identifier of their own: they move with their line in the editor and survive saving.
//!
//! Which lines come from the AI is told by a set of checksums of their wording, stored as a comment
//! after the HTML. Every other line was written or changed by the user. This way the origin survives
//! moving and undo by itself, and ticking off or bold text does not change it.

use std::collections::HashSet;
use std::ops::Range;

use rune::{Block, ClipboardContent, Key, KeyEvent, Mark, MarkRange, TextEdit};

use crate::ai;

/// A pill needs a label; all you see is its symbol.
const LABEL: &str = "\u{2060}";
pub const TODO: &str = "todo";
pub const DONE: &str = "done";

/// Reference of a line, as the identifier `q<version>:<checksum>:<seq,seq,…>`.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// Transcript version `seqs` refers to.
    pub version: i64,
    /// Checksum of the wording the AI wrote.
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

/// FNV-1a; unlike the standard library's hasher it is the same across versions.
fn hash(s: &str) -> u32 {
    s.bytes().fold(0x811c_9dc5, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193))
}

/// Builds editor text and origin from the lines of the AI. `seqs[i]` is the line number of the i-th
/// transcript line passed in.
pub fn document(lines: &[ai::Line], version: i64, seqs: &[i64]) -> (TextEdit, HashSet<u32>) {
    let (mut from_ai, mut own) = (HashSet::new(), HashSet::new());
    let (mut text, mut marks, mut blocks) = (String::new(), Vec::new(), Vec::new());
    let mut people: Vec<String> = Vec::new();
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
        // The AI does not always respect the limit. The most important ones come first, so drop the rest.
        // The user's own notes always stay.
        if todo.is_some() {
            let person = owner(body);
            let full = people.len() >= 8 || people.iter().filter(|p| **p == person).count() >= 3;
            if full && !line.own {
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
        // The user's own words stay as they are, asterisks included.
        let parts = if line.own { vec![body] } else { body.split("**").collect() };
        for (i, part) in parts.into_iter().enumerate() {
            let start = text.len();
            text.push_str(part);
            if i % 2 == 1 && !part.is_empty() {
                marks.push(MarkRange { start, end: text.len(), mark: Mark::Bold });
            }
        }
        let hash = line_hash(&text[start..]);
        if line.own { &mut own } else { &mut from_ai }.insert(hash);
        if !line.sources.is_empty() {
            let seqs = line.sources.iter().map(|i| seqs[*i]).collect();
            let source = Source { version, hash, seqs };
            pill(&mut text, &mut marks, source.id());
        }
    }
    // If the AI repeats a note word for word, it is still the user's.
    from_ai.retain(|h| !own.contains(h));
    (TextEdit::from_parts(text, marks, blocks), from_ai)
}

/// Who a to-do like "Anna: call the bank" belongs to, however the AI spells it; "" if it does not say.
/// Mixed languages must not double the limit for the user.
fn owner(task: &str) -> String {
    let who = task.split_once(':').map_or("", |(who, _)| who).trim_matches(['*', '_', ' ']).to_lowercase();
    match who.as_str() {
        "i" | "ich" => "me".into(),
        _ if who.chars().count() > 40 => String::new(),
        _ => who,
    }
}

/// Checksum of the wording, without symbols and surrounding whitespace.
fn line_hash(line: &str) -> u32 {
    hash(line.replace(LABEL, "").trim())
}

const ORIGIN: &str = "<!--ki:";

/// The stored HTML without the note on origin.
pub fn text_of(html: &str) -> &str {
    html.split_once(ORIGIN).map_or(html, |(text, _)| text)
}

pub fn to_html(edit: &TextEdit, ai: &HashSet<u32>) -> String {
    let mut ai: Vec<_> = ai.iter().map(|h| format!("{h:x}")).collect();
    ai.sort_unstable();
    format!("{}{ORIGIN}{}-->", edit.to_html(), ai.join(","))
}

/// Checksums of the AI's lines. Older versions carry them only in their references; there, a line
/// without a reference counts as written by the AI.
pub fn ai_lines(html: &str) -> HashSet<u32> {
    if let Some((_, list)) = html.split_once(ORIGIN) {
        return list.trim_end_matches("-->").split(',').filter_map(|h| u32::from_str_radix(h, 16).ok()).collect();
    }
    let edit = load(html);
    let of_line = |line: Range<usize>| {
        let sources: Vec<_> =
            sources_at(&edit, line.start).iter().filter_map(|(_, id)| Some(Source::parse(id)?.hash)).collect();
        if sources.is_empty() { vec![line_hash(&edit.text[line])] } else { sources }
    };
    edit.paragraphs().into_iter().flat_map(|p| of_line(p.range)).collect()
}

/// Whether the line at `byte` still has the AI's wording.
pub fn is_ai(edit: &TextEdit, byte: usize, ai: &HashSet<u32>) -> bool {
    ai.contains(&line_hash(&edit.text[paragraph(edit, byte)]))
}

pub fn load(html: &str) -> TextEdit {
    let edit = TextEdit::from_html(text_of(html));
    if edit.text.is_empty() { TextEdit::new("").rich() } else { edit }
}

/// Plain text without symbols, for the search index.
pub fn plain(html: &str) -> String {
    load(html).text.replace(LABEL, "")
}

/// Readable text with headings, indentation and checkboxes, but without references.
pub fn markdown(html: &str) -> String {
    let edit = load(html);
    lines(&edit, 0..edit.text.len())
}

/// The lines in `range`. Of a line that begins before it, only the text.
fn lines(edit: &TextEdit, range: Range<usize>) -> String {
    let inside = |p: &rune::ParagraphInfo| p.range.start <= range.end && p.range.end >= range.start;
    let lines = edit.paragraphs().into_iter().filter(inside).map(|p| {
        let text = edit.text[p.range.start.max(range.start)..p.range.end.min(range.end)].replace(LABEL, "");
        if p.range.start < range.start {
            return text;
        }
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

const SPAN: &str = "<span data-pill=\"";

/// Part of the text for the clipboard, without references: as Markdown, or as plain text if it is within one line,
/// and formatted.
pub fn copied(edit: &TextEdit, range: Range<usize>) -> ClipboardContent {
    let html = edit.selected_html_range(range.clone());
    let mut parts = html.split(SPAN);
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let (id, rest) = part.split_once("\">").unwrap_or_default();
        let after = rest.split_once("</span>").map_or("", |(_, after)| after);
        // A checkbox stays one when it is pasted back, see `pasted`.
        out += &match id {
            TODO | DONE => format!("{SPAN}{id}\">{}</span>{after}", sign(id)),
            _ => after.to_owned(),
        };
    }
    // Otherwise mail programs put an empty line between any two tasks.
    let html = out.replace("<p>", "<p style=\"margin:0\">");
    let part = &edit.text[range.clone()];
    let plain = match edit.pills().find(|(r, _)| r.start == range.start).filter(|_| !part.contains('\n')) {
        _ if part.contains('\n') => lines(edit, range),
        Some((_, id)) if !id.starts_with('q') => sign(id).to_owned() + &part.replace(LABEL, ""),
        _ => part.replace(LABEL, ""),
    };
    ClipboardContent::new(plain).with_html(html)
}

fn sign(id: &str) -> &'static str {
    if id == DONE { "☑ " } else { "☐ " }
}

/// Undoes what `copied` did for other programs.
pub fn pasted(html: &str) -> String {
    [TODO, DONE]
        .iter()
        .fold(html.to_owned(), |html, id| html.replace(&format!(">{}</span>", sign(id)), &format!(">{LABEL}</span>")))
}

/// Neither text nor symbols.
pub fn is_blank(edit: &TextEdit) -> bool {
    edit.text.trim().is_empty()
}

/// The line containing `byte`. Positions from the pointer arrive late, so the text may have changed since.
fn paragraph(edit: &TextEdit, byte: usize) -> Range<usize> {
    let text = &edit.text;
    let byte = text.floor_char_boundary(byte);
    let start = text[..byte].rfind('\n').map_or(0, |i| i + 1);
    start..text[byte..].find('\n').map_or(text.len(), |i| byte + i)
}

/// References of the line containing `byte`, with their position in the text.
pub fn sources_at(edit: &TextEdit, byte: usize) -> Vec<(Range<usize>, String)> {
    let line = paragraph(edit, byte);
    let inside = |r: &Range<usize>| line.start <= r.start && r.end <= line.end;
    edit.pills().filter(|(r, id)| inside(r) && id.starts_with('q')).map(|(r, id)| (r, id.to_owned())).collect()
}

/// Ticks or unticks the task whose checkbox is at `byte`.
pub fn toggle_todo(edit: &mut TextEdit, byte: usize) {
    let line = paragraph(edit, byte);
    let found = edit.pills().find(|(r, id)| line.contains(&r.start) && [TODO, DONE].contains(id));
    if let Some((range, done)) = found.map(|(r, id)| (r, id == DONE)) {
        let caret = edit.range();
        edit.replace_with_pill(range, if done { TODO } else { DONE }, LABEL);
        edit.set_selection(caret.0, caret.1);
    }
}

/// Runs before every key in the editor and keeps references at the end of their line. `true`: handled.
pub fn before_key(edit: &mut TextEdit, ai: &mut HashSet<u32>, ev: &KeyEvent) -> bool {
    let (a, b) = edit.range();
    if a != b || ev.mods.cmd || ev.mods.ctrl {
        return false;
    }
    // Splitting changes no words: both halves of an AI line remain the AI's.
    if ev.key == Key::Enter && is_ai(edit, a, ai) {
        let line = paragraph(edit, a);
        ai.extend([&edit.text[line.start..a], &edit.text[a..line.end]].map(line_hash));
    }
    let sources = sources_at(edit, a);
    let (Some(first), Some(last)) = (sources.first(), sources.last()) else { return false };
    let (start, end) = (first.0.start, last.0.end);
    // If text already follows the references, there is nothing to put in order.
    if end != paragraph(edit, a).end {
        return false;
    }
    match ev.key {
        // Typing and deleting happen before the symbol, even if the cursor is behind it.
        Key::Text(_) | Key::Backspace if a > start && start > paragraph(edit, a).start => edit.set_caret(start),
        // At the end of a line, a new line without references begins.
        Key::Enter if a >= start => edit.set_caret(end),
        // In the middle of a line, both halves keep the reference.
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
        document(&ai::lines(MD, "", 3, true), 4, &[10, 11, 12]).0
    }

    fn press(e: &mut TextEdit, key: Key) {
        let ev = KeyEvent { key, mods: Mods::default() };
        e.set_return_inserts_newline(true);
        if !before_key(e, &mut HashSet::new(), &ev) {
            e.key(&ev, None);
        }
    }

    /// Lines as `text[references]`.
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
        // The pointer can still be at a place of the old text.
        let umlauts = TextEdit::new("üü");
        assert!((0..9).all(|byte| !is_ai(&umlauts, byte, &HashSet::new()) && sources_at(&umlauts, byte).is_empty()));
        for bad in ["", "q", "q1", "q1:zz:1", "q1:ff:", "q1:ff:1,x", "todo"] {
            assert_eq!(Source::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn todo_lists_stay_short() {
        let md: String =
            (0..5).flat_map(|i| ["Me", "Anna", "Ben"].map(|p| format!("- [ ] {p}: Aufgabe {i}\n"))).collect();
        let (e, _) = document(&ai::lines(&md, "", 0, true), 1, &[]);
        assert_eq!(e.pills().count(), 8);
        assert_eq!(e.text.matches("Me:").count(), 3);
        assert!(e.text.contains("Me: Aufgabe 0") && !e.text.contains("Aufgabe 3"));
    }

    #[test]
    fn todos_count_per_person_in_any_spelling() {
        let md = "- [ ] Me: a\n- [ ] Ich: b\n- [ ] **Me:** c\n- [ ] ich: d\n- [ ] no owner\n- [ ] {{N1}}";
        let (e, _) = document(&ai::lines(md, "Me: my own note", 0, true), 1, &[]);
        assert_eq!(e.text.replace(LABEL, ""), "Me: a\nIch: b\nMe: c\nno owner\nMe: my own note");
    }

    #[test]
    fn sources_stay_with_their_line() {
        let mut e = sample();
        let before = e.to_html();
        // Typed behind the symbol, the text still ends up before it.
        caret(&mut e, "\nbis");
        press(&mut e, Key::Text(" bald".into()));
        assert_eq!(shown(&e)[1], "Möhren säen bald[10, 12]");
        // Deleting hits the text, not the reference.
        caret(&mut e, "\nbis");
        press(&mut e, Key::Backspace);
        assert_eq!(shown(&e)[1], "Möhren säen bal[10, 12]");
        // A new line at the end has no reference.
        press(&mut e, Key::Enter);
        press(&mut e, Key::Text("Neu".into()));
        assert_eq!(shown(&e)[1..4], ["Möhren säen bal[10, 12]", "Neu", "bis März[11]"]);
        // Inserted before it.
        caret(&mut e, "Möhren");
        press(&mut e, Key::Enter);
        assert_eq!(shown(&e)[1..3], ["", "Möhren säen bal[10, 12]"]);
        // When split, both halves keep the reference.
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
        // This is how the editor pastes its own copies.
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
    fn copies_have_checkboxes_but_no_references() {
        let mut e = sample();
        let at = e.text.find("Ich").unwrap();
        toggle_todo(&mut e, at);
        let all = copied(&e, 0..e.text.len());
        assert_eq!(all.text(), markdown(&e.to_html()));
        assert_eq!(
            all.html().unwrap(),
            "<h3>Beete</h3><ul><li>Möhren säen</li><ul><li>bis März</li></ul><li><strong>Wichtig</strong>: gießen</li>\
             </ul><h3>To-dos</h3><p style=\"margin:0\"><span data-pill=\"done\">☑ </span>Ich: Saatgut</p>"
        );
        let part = |from: &str, to: &str| copied(&e, e.text.find(from).unwrap()..e.text.find(to).unwrap() + to.len());
        assert_eq!(part("säen", "März").text(), "säen\n  - bis März");
        assert_eq!(part("Möhren", "säen").text(), "Möhren säen");
        // Pasted back, a task is one again.
        let mut other = load("");
        other.paste_html_with_pills(&pasted(all.html().unwrap()), all.text());
        assert_eq!(markdown(&other.to_html()), all.text());
        assert_eq!(other.pills().map(|(r, id)| (&other.text[r], id)).collect::<Vec<_>>(), [(LABEL, DONE)]);
    }

    #[test]
    fn a_line_stays_with_the_ai_until_its_words_change() {
        let (mut e, mut ai) = document(&ai::lines(MD, "", 3, true), 4, &[10, 11, 12]);
        // Lines of the user, also after saving.
        let own = |e: &TextEdit, ai: &HashSet<u32>| {
            let html = to_html(e, ai);
            let (e, ai) = (load(&html), ai_lines(&html));
            let own = e.paragraphs().into_iter().filter(|p| !is_ai(&e, p.range.start, &ai));
            own.map(|p| e.text[p.range].replace(LABEL, "")).collect::<Vec<_>>()
        };
        let mut press = |e: &mut TextEdit, key: Key| {
            let ev = KeyEvent { key, mods: Mods::default() };
            e.set_return_inserts_newline(true);
            if !before_key(e, &mut ai, &ev) {
                e.key(&ev, None);
            }
            own(e, &ai)
        };
        // Ticking off and bold are not edits.
        let at = e.text.find("Ich").unwrap();
        toggle_todo(&mut e, at);
        assert_eq!(e.pills().filter(|(_, id)| *id == DONE).count(), 1);
        e.set_selection(at, at + 3);
        e.toggle_mark(Mark::Bold);
        // Neither is splitting, with or without a reference.
        caret(&mut e, " säen");
        assert!(press(&mut e, Key::Enter).is_empty());
        caret(&mut e, " gießen");
        assert!(press(&mut e, Key::Enter).is_empty());
        // The first character makes the line the user's own, undo makes it the AI's again.
        caret(&mut e, "bis März");
        assert_eq!(press(&mut e, Key::Text("x".into())), ["xbis März"]);
        e.undo();
        assert!(press(&mut e, Key::Left).is_empty());
        caret(&mut e, "\nTo-dos");
        press(&mut e, Key::Enter);
        assert_eq!(press(&mut e, Key::Text("Neu".into())), ["Neu"]);
    }

    #[test]
    fn older_versions_know_their_lines_from_the_sources() {
        let mut e = sample();
        caret(&mut e, "säen");
        press(&mut e, Key::Text("jetzt ".into()));
        let html = e.to_html();
        let ai = ai_lines(&html);
        let own: Vec<_> = e.paragraphs().into_iter().map(|p| !is_ai(&e, p.range.start, &ai)).collect();
        assert_eq!(own, [false, true, false, false, false, false]);
    }
}
