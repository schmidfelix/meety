//! Finds words in the transcript of the open meeting, as it is shown: with corrected names, without removed lines.

use std::ops::Range;

use rune::{El, Key, KeyEvent, TextEdit, TextHighlight, Tx, col, row, text};
use rune_kit::{Kit, TextInput, glyphs, shell::toolbar_height};

use crate::db::Segment;
use crate::detail::{self, Open, line_icon, line_key, transcript_key};
use crate::manage::small;
use crate::passage;
use crate::spelling;
use crate::ui::{HEADING, State};

const FIELD: &str = "find-field";
/// Of the highlight that is the current hit.
const HERE: &str = "find-here";

static PENCIL: rune::Icon = line_icon(
    "pencil",
    r#"<path d="M3 13L3.6 10.4L10.9 3.1C11.4 2.6 12.3 2.6 12.8 3.1L12.9 3.2C13.4 3.7 13.4 4.6 12.9 5.1L5.6 12.4L3 13Z M9.8 4.2L11.8 6.2" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);

pub struct Find {
    field: TextEdit,
    /// Line (`Segment::seq`) and bytes, in the order of the lines.
    hits: Vec<(i64, Range<usize>)>,
    /// The current one.
    at: usize,
    /// The cursor was in the page and returns there.
    writing: bool,
}

impl Find {
    /// The current hit stays where it is, or else the next one after it takes its place.
    fn search(&mut self, lines: &[Segment], from: Option<(i64, usize)>) {
        let from = from.or(self.hits.get(self.at).map(|(seq, r)| (*seq, r.start)));
        let query = folded(self.field.text.trim());
        let found = lines.iter().flat_map(|l| hits(&l.text, &query).into_iter().map(|range| (l.seq, range)));
        self.hits = found.collect();
        let next = from.map_or(0, |from| self.hits.partition_point(|(seq, r)| (*seq, r.start) < from));
        self.at = if next < self.hits.len() { next } else { 0 };
    }

    pub fn has_hits(&self) -> bool {
        !self.hits.is_empty()
    }

    pub fn highlights(&self, seq: i64, k: &Kit) -> Vec<TextHighlight> {
        let first = self.hits.partition_point(|(s, _)| *s < seq);
        let here = self.hits[first..].iter().enumerate().take_while(|(_, (s, _))| *s == seq);
        here.map(|(i, (_, range))| {
            if first + i == self.at {
                TextHighlight::new(range.clone(), k.c.text_accent.alpha(0.42)).key(HERE)
            } else {
                TextHighlight::new(range.clone(), k.c.text_accent.alpha(0.15))
            }
        })
        .collect()
    }
}

/// Without case and accents, each character with the bytes it comes from.
pub fn folded(text: &str) -> Vec<(char, Range<usize>)> {
    let mut out = Vec::with_capacity(text.len());
    let mut buffer = [0; 4];
    for (at, c) in text.char_indices() {
        let bytes = at..at + c.len_utf8();
        if c.is_ascii() {
            out.push((if c.is_ascii_whitespace() { ' ' } else { c.to_ascii_lowercase() }, bytes));
            continue;
        }
        let mut whole = true;
        for c in rune_unicode::to_nfd(c.encode_utf8(&mut buffer)).chars() {
            if rune_unicode::canonical_combining_class(c) != 0 {
                continue;
            }
            whole = false;
            match c {
                'ß' | 'ẞ' => out.extend([('s', bytes.clone()), ('s', bytes.clone())]),
                _ if c.is_whitespace() => out.push((' ', bytes.clone())),
                _ => out.extend(c.to_lowercase().map(|c| (c, bytes.clone()))),
            }
        }
        // An accent on its own belongs to the letter before it.
        if whole && let Some((_, before)) = out.last_mut() {
            before.end = bytes.end;
        }
    }
    out
}

/// Where the folded `query` occurs, without overlaps.
pub fn hits(text: &str, query: &[(char, Range<usize>)]) -> Vec<Range<usize>> {
    let text = folded(text);
    let (mut found, mut at) = (Vec::<Range<usize>>::new(), 0);
    while !query.is_empty() && at + query.len() <= text.len() {
        let part = &text[at..at + query.len()];
        // Half of an "ß" is already part of the hit before.
        let taken = found.last().is_some_and(|f| part[0].1.start < f.end);
        if !taken && part.iter().zip(query).all(|(a, b)| a.0 == b.0) {
            found.push(part[0].1.start..part[part.len() - 1].1.end);
            at += query.len();
        } else {
            at += 1;
        }
    }
    found
}

impl State {
    /// Shows the field, with the selected text if there is any.
    fn find(&mut self, tx: &mut Tx) {
        if let Some(why) = self.why_no_transcript() {
            return self.hint(why, tx);
        }
        let Some(open) = &mut self.open else { return };
        tx.instant();
        let line = open.selected.as_ref().and_then(|s| s.part.clone());
        let chosen = line.and_then(|(seq, range)| {
            let line = open.lines().iter().find(|l| l.seq == seq)?;
            Some((line.text.get(range.clone())?.to_owned(), Some((seq, range.start))))
        });
        let (from, to) = open.doc.range();
        let written = || {
            let text = open.doc.text.get(from.min(to)..from.max(to)).filter(|_| open.doc.focused)?;
            Some((text.to_owned(), None))
        };
        let chosen = chosen.or_else(written).filter(|(t, _)| !t.trim().is_empty() && !t.contains('\n'));
        let writing = open.doc.focused;
        let mut find =
            open.find.take().unwrap_or(Find { field: TextEdit::new(""), hits: vec![], at: 0, writing: false });
        find.writing |= writing;
        let mut from = None;
        if let Some((text, at)) = chosen {
            // Whatever was selected with it, the hit starts at the first letter.
            from = at.map(|(seq, start)| (seq, start + text.len() - text.trim_start().len()));
            find.field = TextEdit::new(text.trim());
        }
        find.field.set_selection(0, find.field.text.len());
        find.search(open.lines(), from);
        open.find = Some(find);
        if let Some(talk) = open.talk.as_mut().filter(|t| t.shown && t.full) {
            talk.full = false;
        }
        self.transcript_open = true;
        tx.clear_text_selection();
        tx.focus_when_shown(FIELD, false);
        self.show_hit(tx);
    }

    /// Shows the search for `word`, at its first hit from line `seq` on.
    pub fn find_word(&mut self, word: String, seq: i64, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        tx.instant();
        let mut find = Find { field: TextEdit::new(&word), hits: vec![], at: 0, writing: false };
        find.search(open.lines(), Some((seq, 0)));
        open.find = Some(find);
        self.show_hit(tx);
    }

    /// The transcript is another one now. Nothing moves.
    pub fn find_again(&mut self) {
        if let Some(open) = &mut self.open
            && let Some(mut find) = open.find.take()
        {
            find.search(open.lines(), None);
            open.find = Some(find);
        }
    }

    fn show_hit(&self, tx: &mut Tx) {
        let Some(open) = &self.open else { return };
        let Some((seq, _)) = open.find.as_ref().and_then(|f| f.hits.get(f.at)) else { return };
        let list = transcript_key(&open.page);
        // New lines of a recording do not take the view along.
        tx.release_stick_bottom(list.clone());
        tx.scroll_center_highlight_in_instant(list, line_key(*seq), HERE);
    }

    fn next_hit(&mut self, back: bool, tx: &mut Tx) {
        let Some(find) = self.open.as_mut().and_then(|o| o.find.as_mut()).filter(|f| f.has_hits()) else { return };
        let count = find.hits.len();
        find.at = (find.at + if back { count - 1 } else { 1 }) % count;
        tx.instant();
        self.show_hit(tx);
    }

    pub fn close_find(&mut self, tx: &mut Tx) {
        let Some(find) = self.open.as_mut().and_then(|o| o.find.take()) else { return };
        tx.instant();
        if find.writing {
            tx.focus(detail::DOC, false);
        }
    }

    /// The whole word the current hit is in, if it could be a name.
    fn hit_word(&self) -> Option<(i64, String)> {
        let open = self.open.as_ref()?;
        // Hex is still writing the lines of a recording.
        if !matches!(&open.transcript, Some(Ok(t)) if t.version > 0) {
            return None;
        }
        let find = open.find.as_ref()?;
        let (seq, range) = find.hits.get(find.at)?;
        let line = open.lines().iter().find(|l| l.seq == *seq)?;
        Some((*seq, spelling::name_at(&line.text, range.clone())?))
    }

    /// After a dialog, the keys belong to the search again.
    pub fn focus_find(&self, tx: &mut Tx) {
        if self.open.as_ref().is_some_and(|o| o.find.is_some()) {
            tx.focus(FIELD, false);
        }
    }

    fn correct_hit(&mut self, tx: &mut Tx) {
        let Some((seq, word)) = self.hit_word() else { return };
        // Below what was said, unless that has been scrolled away.
        tx.read_layout(passage::text_key(seq), move |s: &mut State, rect: Option<[f32; 4]>, tx| {
            let rect = rect.filter(|r| r[1] > 72.0 && r[1] + r[3] < s.height.get() - 16.0);
            s.correct(word, rect, tx);
        });
    }
}

/// Keys that work wherever the focus is in a meeting.
pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let open = s.open.as_ref().is_some_and(|o| o.find.is_some()) && s.full_talk().is_none();
    if ev.is_command('f') || ev.is_command('g') && !open {
        s.find(tx);
    } else if ev.is_command('g') {
        s.next_hit(ev.mods.shift, tx);
    } else if ev.key == Key::Escape && open && !s.floating() {
        s.close_find(tx);
    } else {
        return false;
    }
    true
}

/// Head of the transcript: its name, or the search in its place. Always as high.
pub fn head(s: &State, open: &Open, k: &Kit) -> El {
    // Next to the text it stands at the height of the toolbar, and moves the window like that.
    let head = row().w_full().gap(2.0).center_y();
    let head = if s.beside.get() { head.h(toolbar_height(k)).window_drag() } else { head.h(34.0) };
    let Some(find) = &open.find else {
        let name = text("Transcript").font(HEADING).color(k.c.text_base).role("heading");
        let button = small(&glyphs::SEARCH, "Find in transcript  ⌘F", "find", k);
        let button = button.on_press(|s: &mut State, tx: &mut Tx| s.find(tx));
        let close = small(&glyphs::CLOSE, "Hide transcript  ⌘T", "hide-transcript", k);
        let close = close.on_press(|s: &mut State, tx: &mut Tx| s.toggle_transcript(tx));
        return head.pl(20.0).pr(12.0).gap(8.0).child(name.grow(1.0).key("find-name")).child(button).child(close);
    };
    let field = TextInput::new(&find.field)
        .label("Find in transcript")
        .placeholder("Find in transcript")
        .leading_icon(&glyphs::SEARCH)
        .width(None)
        .on_edit_opt(|s: &mut State| Some(&mut s.open.as_mut()?.find.as_mut()?.field))
        .on_change(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.find_again();
            s.show_hit(tx);
        })
        .on_key(|s: &mut State, ev: &KeyEvent, tx: &mut Tx| {
            match ev.key {
                Key::Enter if ev.mods.alt => s.correct_hit(tx),
                Key::Enter => s.next_hit(ev.mods.shift, tx),
                Key::Escape => s.close_find(tx),
                _ => return false,
            }
            true
        })
        .build(k)
        .key(FIELD);
    let count = match find.hits.len() {
        _ if find.field.text.trim().is_empty() => String::new(),
        0 => "None".into(),
        n => format!("{} of {n}", find.at + 1),
    };
    let count = text(count).font(k.ty.small).color(k.c.text_muted).px(4.0).key("find-count").role("status");
    let button = |icon, label, key, act: fn(&mut State, &mut Tx)| {
        small(icon, label, key, k).on_press(move |s: &mut State, tx: &mut Tx| act(s, tx))
    };
    let correct =
        s.hit_word().map(|_| button(&PENCIL, "Correct spelling…  ⌥↩", "find-correct", |s, tx| s.correct_hit(tx)));
    let step = find.hits.len() > 1;
    let steps = step.then(|| {
        let back = button(&glyphs::CHEVRON_UP, "Previous  ⇧⌘G", "find-back", |s, tx| s.next_hit(true, tx));
        let next = button(&glyphs::CHEVRON_DOWN, "Next  ⌘G", "find-next", |s, tx| s.next_hit(false, tx));
        row().key("find-steps").child(back).child(next)
    });
    head.pl(12.0)
        .pr(12.0)
        .child(col().key("find-box").grow(1.0).min_w(0.0).child(field))
        .child(count)
        .children(correct)
        .children(steps)
        .child(button(&glyphs::CLOSE, "Close  Esc", "find-close", |s, tx| s.close_find(tx)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::detail::Overlay;
    use crate::ui::tests::{opened, wait};
    use rune::{Mods, Runtime};
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;

    fn at(text: &str, query: &str) -> Vec<String> {
        hits(text, &folded(query)).into_iter().map(|r| text[r].to_owned()).collect()
    }

    #[test]
    fn case_accents_and_the_length_of_letters_do_not_matter() {
        assert_eq!(at("Frau Müller und mu\u{308}ller, MULLER", "Muller"), ["Müller", "mu\u{308}ller", "MULLER"]);
        assert_eq!(at("Muller", "müller"), ["Muller"]);
        assert_eq!(at("die Straße, STRASSE", "strasse"), ["Straße", "STRASSE"]);
        // "İ" is two letters in lower case, "K" (Kelvin) has more bytes than "k".
        assert_eq!(at("İstanbul \u{212a}iel 🙂 İs", "is"), ["İs", "İs"]);
        assert_eq!(at("\u{212a}iel", "kiel"), ["\u{212a}iel"]);
        assert_eq!(at("Spaß", "s"), ["S", "ß"], "an ß is one hit");
        assert_eq!(at("aaaa", "aa"), ["aa", "aa"]);
        assert_eq!(at("New\u{a0}York", "new york"), ["New\u{a0}York"]);
        assert!(at("Text", "").is_empty() && at("a", "ab").is_empty());
    }

    fn setup(name: &str, texts: &[&str]) -> (Runtime<State>, PathBuf, Sender<&'static str>) {
        let (mut rt, dir, say) = opened(name, "Text");
        store(&dir, texts);
        load(&mut rt, texts.len());
        (rt, dir, say)
    }

    fn store(dir: &std::path::Path, texts: &[&str]) {
        let mut m = db::tests::meeting("m1", 1_767_260_000_000);
        let line = |(i, text): (usize, &&str)| db::NewSegment {
            source: db::ME,
            speaker: None,
            start_ms: i as i64 * 10_000,
            end_ms: i as i64 * 10_000 + 9_000,
            text: text.to_string(),
        };
        m.segments = texts.iter().enumerate().map(line).collect();
        db::save(&mut db::open(dir).unwrap(), &m).unwrap();
    }

    fn load(rt: &mut Runtime<State>, lines: usize) {
        rt.update(|s, tx| s.load_transcript(tx));
        wait(rt, |s| s.open.as_ref().unwrap().lines().len() == lines);
        rt.frame(1.0 / 60.0);
    }

    fn press(rt: &mut Runtime<State>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
    }

    fn command(rt: &mut Runtime<State>, c: char, shift: bool) {
        press(rt, Key::Command(c), Mods { cmd: true, shift, ..Default::default() });
    }

    fn typed(rt: &mut Runtime<State>, text: &str) {
        press(rt, Key::Text(text.into()), Mods::default());
    }

    /// Current hit and how many there are.
    fn hit(rt: &Runtime<State>) -> (String, usize, usize) {
        let open = rt.state.open.as_ref().unwrap();
        let find = open.find.as_ref().unwrap();
        let text = find.hits.get(find.at).map(|(seq, r)| {
            let line = open.lines().iter().find(|l| l.seq == *seq).unwrap();
            format!("{seq}:{}", &line.text[r.clone()])
        });
        (text.unwrap_or_default(), find.at, find.hits.len())
    }

    #[test]
    fn words_are_found_stepped_through_and_corrected() {
        let (mut rt, dir, _say) =
            setup("find", &["Herr Quarzig kommt.", "Der Quarz ist da.", "Quarzig und QUARZIG gehen.", "Ende"]);
        std::fs::write(dir.join("hex-cli"), "").unwrap();
        command(&mut rt, 'f', false);
        assert!(rt.state.transcript_open && rt.find(FIELD).is_some());
        typed(&mut rt, "quarzi");
        assert_eq!(hit(&rt), ("0:Quarzi".into(), 0, 3));
        press(&mut rt, Key::Enter, Mods::default());
        command(&mut rt, 'g', false);
        assert_eq!(hit(&rt), ("2:QUARZI".into(), 2, 3));
        command(&mut rt, 'g', false);
        assert_eq!(hit(&rt).1, 0, "around the end");
        press(&mut rt, Key::Enter, Mods { shift: true, ..Default::default() });
        command(&mut rt, 'g', true);
        assert_eq!(hit(&rt).1, 1);

        // The whole word, although only a part was typed.
        press(&mut rt, Key::Enter, Mods { alt: true, ..Default::default() });
        wait(&mut rt, |s| matches!(&s.open.as_ref().unwrap().overlay, Some(Overlay::Correct(_))));
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        assert!(rt.find("correct-field").is_some());
        // Escape closes one after the other: dialog, search, meeting.
        press(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.open.as_ref().unwrap().overlay.is_none() && hit(&rt).2 == 3);
        press(&mut rt, Key::Enter, Mods { alt: true, ..Default::default() });
        wait(&mut rt, |s| matches!(&s.open.as_ref().unwrap().overlay, Some(Overlay::Correct(_))));
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        typed(&mut rt, "Kwarcik");
        press(&mut rt, Key::Enter, Mods::default());
        wait(&mut rt, |s| s.open.as_ref().unwrap().lines()[0].text == "Herr Kwarcik kommt.");
        assert_eq!(hit(&rt).2, 0, "what is shown is what is searched");

        press(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.open.as_ref().is_some_and(|o| o.find.is_none()));
        press(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.open.is_none());
        // Without a meeting it is the search for titles, as before.
        command(&mut rt, 'f', false);
        typed(&mut rt, "x");
        assert!(rt.state.searching());
    }

    #[test]
    fn the_current_hit_stays_while_lines_come_in_and_selected_text_is_searched() {
        let mut texts = vec!["Der Plan steht.", "Nichts", "Ein Plan mehr."];
        let (mut rt, dir, _say) = setup("find-live", &texts);
        rt.update(|s, tx| {
            s.transcript_open = true;
            tx.select_text(passage::text_key(2), 4..8);
        });
        wait(&mut rt, |s| s.open.as_ref().unwrap().selected.is_some());
        command(&mut rt, 'f', false);
        assert_eq!(hit(&rt), ("2:Plan".into(), 1, 2));
        texts.extend(["Plan drei", "Plan vier"]);
        store(&dir, &texts);
        load(&mut rt, 5);
        assert_eq!(hit(&rt), ("2:Plan".into(), 1, 4));
        // Writing goes on where it was.
        press(&mut rt, Key::Escape, Mods::default());
        rt.update(|_, tx| tx.focus(detail::DOC, false));
        rt.frame(1.0 / 60.0);
        command(&mut rt, 'f', false);
        press(&mut rt, Key::Escape, Mods::default());
        typed(&mut rt, "Neu ");
        assert!(rt.state.open.as_ref().unwrap().doc.text.contains("Neu "));
        command(&mut rt, 'f', false);
        rt.update(|s, tx| s.open("m2".into(), None, tx));
        assert!(rt.state.open.as_ref().unwrap().find.is_none());
    }

    /// `cargo test find_in_two_hours -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn find_in_two_hours() {
        let line = "Wir müssen mit Frau Müller über den Zeitplan und die Straße sprechen, und zwar bald.".to_owned();
        let texts = vec![line.as_str(); 2400];
        let (mut rt, _dir, _say) = setup("find-long", &texts);
        command(&mut rt, 'f', false);
        for text in ["u", "n", "d"] {
            let start = std::time::Instant::now();
            rt.key(KeyEvent { key: Key::Text(text.into()), mods: Mods::default() });
            rt.frame(1.0 / 60.0);
            println!("key to frame {:?}, {:?}", start.elapsed(), hit(&rt));
        }
        for _ in 0..3 {
            let start = std::time::Instant::now();
            rt.key(KeyEvent { key: Key::Enter, mods: Mods { shift: true, ..Default::default() } });
            rt.frame(1.0 / 60.0);
            println!("step {:?}, {:?}", start.elapsed(), hit(&rt));
        }
    }

    #[test]
    fn hits_are_whole_letters() {
        let parts = [
            "ß",
            "ẞ",
            "İ",
            "i",
            "s",
            "S",
            "e\u{301}",
            "\u{301}",
            "👩‍👩‍👧",
            "🙂",
            "\u{fe0f}",
            "한",
            "ﬁ",
            "Σ",
            "ς",
            " ",
            "\u{a0}",
            "\u{200d}",
            "ǅ",
            "ŉ",
            "a",
        ];
        let mut n = 88172645463325252u64;
        let mut below = |m: usize| {
            n ^= n << 13;
            n ^= n >> 7;
            n ^= n << 17;
            (n % m as u64) as usize
        };
        for _ in 0..200_000 {
            let text: String = (0..below(9)).map(|_| parts[below(parts.len())]).collect();
            let query: String = (0..1 + below(3)).map(|_| parts[below(parts.len())]).collect();
            let mut end = 0;
            for r in hits(&text, &folded(query.trim())) {
                assert!(text.get(r.clone()).is_some() && r.start >= end && r.end > r.start, "{text:?} {query:?} {r:?}");
                end = r.end;
            }
        }
    }
}
