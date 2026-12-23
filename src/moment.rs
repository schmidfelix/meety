//! Moments the user marks during a recording: a line in the notes with a flag that leads to the place in the
//! transcript. As part of the notes they go wherever those go, and deleting the line deletes the mark.

use std::ops::Range;

use rune::{Block, El, Icon, KeyEvent, TextEdit, TextStyle, Tx, icon, row, text};
use rune_kit::Kit;

use crate::db::Segment;
use crate::detail::line_icon;
use crate::live::{self, Status};
use crate::record::now;
use crate::ui::{State, TIME, clock};
use crate::unsaved::Place;
use crate::{ai, passage, summary};

/// Nobody marks a moment before it is over, so it is about what was said this long before.
const BEFORE: i64 = 60_000;
/// The line to jump to: what was being said when the hand began to move.
const LATE: i64 = 10_000;
/// A second click is no second moment.
const SAME: i64 = 2_000;
const LABEL: &str = "Marked at ";

/// When a recording began, and how long it was, once that is known.
pub type Recorded = (i64, Option<i64>);

pub static FLAG: Icon = line_icon(
    "mark",
    r#"<path d="M4 14V2.75 M4 3.25H12.25L10.25 6.25L12.25 9.25H4" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);

/// The words of a mark, `ms` into the recording.
pub fn label(ms: i64) -> String {
    format!("{LABEL}{}", clock(ms))
}

fn is_label(line: &str) -> bool {
    let line = line.trim().trim_start_matches("- ");
    line.strip_prefix(LABEL).is_some_and(|t| t.chars().all(|c| c.is_ascii_digit() || c == ':'))
}

/// Markdown without the lines that are nothing but a mark. If the user wrote something next to it, it is a note.
pub fn own_words(markdown: &str) -> String {
    markdown.lines().filter(|l| !is_label(l)).collect::<Vec<_>>().join("\n")
}

/// When the mark with this identifier was set. The time of day and not that in the recording: notes can move on to
/// another recording, where the moment is not to be found.
pub fn parse(pill: &str) -> Option<i64> {
    pill.strip_prefix('m')?.parse().ok()
}

fn marks(edit: &TextEdit) -> impl Iterator<Item = (Range<usize>, i64)> {
    edit.pills().filter_map(|(range, id)| Some((range, parse(id)?)))
}

/// Adds a mark at the end. The caret stays where it is, so nobody is interrupted while writing.
fn add(edit: &mut TextEdit, at: i64, ms: i64) {
    if marks(edit).any(|(_, other)| (other - at).abs() < SAME) {
        return;
    }
    let (anchor, focus) = (edit.anchor, edit.focus);
    let last = edit.text.rfind('\n').map_or(0, |i| i + 1);
    let blank = edit.text[last..].trim().is_empty();
    edit.undo_group(|e| {
        e.set_caret(e.text.len());
        let block = e.current_block();
        if !blank {
            e.insert("\n");
        }
        e.set_block(Block::Paragraph);
        e.insert_pill(format!("m{at}"), summary::LABEL);
        e.insert(&label(ms));
        if blank {
            // The empty line the user may be about to write in goes below.
            e.insert("\n");
            e.set_block(block);
        }
        if !blank || focus < last {
            e.set_selection(anchor, focus);
        }
    });
}

/// How far into the recording the marks in the notes are, by time and without those set in another one.
fn times(edit: &TextEdit, (start_ms, length): Recorded) -> Vec<i64> {
    // One set while the recording was stopping is still about it.
    let end = length.filter(|l| *l > 0).map_or(i64::MAX, |l| l + BEFORE);
    let mut times: Vec<_> = marks(edit).map(|(_, at)| at - start_ms).filter(|ms| (0..end).contains(ms)).collect();
    times.sort_unstable();
    times.dedup();
    times
}

/// The transcript lines each mark in the notes is about. `start_ms`: when the recording began.
fn passages(edit: &TextEdit, start_ms: i64, lines: &[Segment]) -> Vec<(i64, Range<usize>)> {
    let passage = |(_, at)| {
        let ms: i64 = at - start_ms;
        let before = |ms: i64| lines.partition_point(|l| l.start_ms <= ms);
        // The line that was already being said counts as well.
        (ms, before(ms - BEFORE).saturating_sub(1)..before(ms))
    };
    marks(edit).map(passage).filter(|(ms, lines)| *ms >= 0 && !lines.is_empty()).collect()
}

/// The marks for the AI, by the numbers of the transcript lines. Empty without any.
pub fn for_ai(notes: &str, start_ms: i64, lines: &[Segment]) -> String {
    let passages = passages(&summary::load(notes), start_ms, lines);
    let line = |(ms, lines): &(i64, Range<usize>)| format!("{}: lines {}-{}", clock(*ms), lines.start + 1, lines.end);
    let text = passages.iter().map(line).collect::<Vec<_>>().join("\n");
    if text.is_empty() { text } else { ai::block("marked", &text) }
}

/// The mark in the line with `byte`.
pub fn at(edit: &TextEdit, byte: usize) -> Option<i64> {
    let line = edit.paragraphs().into_iter().map(|p| p.range).find(|r| r.start <= byte && byte <= r.end)?;
    marks(edit).find(|(range, _)| line.contains(&range.start)).map(|(_, at)| at)
}

impl State {
    /// Marks this moment of the running recording, whatever page is open.
    pub fn mark_moment(&mut self, tx: &mut Tx) {
        let Some(r) = self.record.current.as_ref().filter(|r| r.status == Status::Recording) else { return };
        let (id, at) = (r.id.clone(), now());
        let ms = (at - r.started_at_ms).max(0);
        if let Some(open) = self.open.as_mut().filter(|o| o.id == id && o.notes) {
            add(&mut open.doc, at, ms);
            self.doc_edited(tx);
            self.save();
            return self.record.hud.marked(ms);
        }
        let added = move |html: &str| {
            let mut edit = summary::load(html);
            add(&mut edit, at, ms);
            summary::to_html(&edit, &summary::ai_lines(html))
        };
        let place = Place::Notes(id.clone());
        if let Some(html) = self.unsaved.value(&place).cloned().flatten() {
            self.keep(place, Some(added(&html)));
            self.record.hud.marked(ms);
        } else if let Some(back) = &self.back {
            self.unsaved.outdates(&id);
            let app = back.app.clone();
            back.store.run(move |conn| {
                let old = live::notes(conn, &id).map(|n| n.map(|n| n.html).unwrap_or_default());
                let saved = old.and_then(|old| live::save_notes(conn, &id, &added(&old))).map_err(|e| e.to_string());
                app.update(move |s: &mut State, tx: &mut Tx| {
                    match saved {
                        Ok(()) if s.record.hud.is_off() => s.failed(label(ms), tx),
                        Ok(()) => s.record.hud.marked(ms),
                        Err(e) => {
                            let e = format!("This moment could not be marked: {e}");
                            s.record.hud.failed(&e);
                            s.failed(e, tx);
                        }
                    }
                    s.reload();
                });
            });
        }
    }

    fn recorded_when(&self, id: &str) -> Option<Recorded> {
        let current = self.record.current.as_ref().filter(|r| r.id == id).map(|r| (r.started_at_ms, None));
        current.or_else(|| self.meetings.iter().find(|m| m.id == id).map(|m| (m.started_at_ms, m.duration_ms)))
    }

    /// Puts the marks in the notes of the open page between the lines of its transcript. After every change to one of
    /// the two, so that nothing has to be worked out while drawing.
    pub fn show_moments(&mut self) {
        let recorded = self.open.as_ref().and_then(|o| self.recorded_when(&o.id));
        let Some(open) = &mut self.open else { return };
        // Between the end of a recording and its import, neither list has it.
        open.recorded = recorded.or(open.recorded);
        let Some(Ok(transcript)) = &open.transcript else { return };
        // While the summary is on the page, the notes are as they were saved.
        let saved = (!open.notes).then(|| summary::load(open.written.as_ref().map_or("", |n| &n.html)));
        let times = open.recorded.map(|r| times(saved.as_ref().unwrap_or(&open.doc), r)).unwrap_or_default();
        open.rows = passage::rows(transcript, &times);
    }

    /// Shows in the transcript of the open page what was said when this mark was set.
    pub fn go_to_moment(&mut self, at: i64, tx: &mut Tx) {
        let Some(open) = &self.open else { return };
        let ms = self.recorded_when(&open.id).map(|(start, _)| at - start).filter(|ms| *ms >= 0);
        let line = ms.and_then(|ms| {
            let lines = open.lines();
            lines.get(lines.partition_point(|l| l.start_ms <= ms - LATE).saturating_sub(1))
        });
        match line.map(|l| l.seq) {
            Some(seq) => self.open(open.id.clone(), Some(seq), tx),
            None => self.failed("There is no transcript of this moment.".into(), tx),
        }
    }
}

/// Where a mark was set, between the lines of the transcript.
pub fn mark_row(ms: i64, k: &Kit) -> El {
    row()
        .w_full()
        .gap(12.0)
        .px(8.0)
        .py(5.0)
        .center_y()
        .role("note")
        .label(label(ms))
        // Below the times of the lines.
        .child(row().w(40.0).justify_end().child(icon(&FLAG, 14.0).color(k.c.text_accent)))
        .child(text(clock(ms)).font(TextStyle { size: 12.5, weight: 600.0, ..TIME }).color(k.c.text_base).nowrap())
        .child(rune::el().h(1.0).grow(1.0).fill(k.c.border_muted))
}

pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !ev.is_command('d') || ev.mods.shift {
        return false;
    }
    s.mark_moment(tx);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::live::{Event, Recording};
    use crate::ui::tests::opened;
    use rune::Runtime;

    fn lines(starts: &[i64]) -> Vec<Segment> {
        let line = |(seq, s): (i64, &i64)| {
            let (key, speaker, text) = (db::ME.into(), "Me".into(), "Beet".into());
            Segment { seq, key, speaker, start_ms: s * 1000, text }
        };
        (0..).zip(starts).map(line).collect()
    }

    #[test]
    fn a_mark_is_a_line_that_leaves_the_caret_alone() {
        let mut edit = summary::load("<ul><li>Beet</li></ul>");
        edit.set_caret(2);
        add(&mut edit, 5_000_000, 754_000);
        add(&mut edit, 5_001_000, 755_000);
        assert_eq!(summary::markdown(&edit.to_html()), "- Beet\nMarked at 12:34", "a double click is one moment");
        assert_eq!(edit.range(), (2, 2));
        // It survives being stored, and so does what is written next to it.
        let html = edit.to_html().replace("12:34", "12:34 price");
        let edit = summary::load(&html);
        assert_eq!((at(&edit, edit.text.len()), at(&edit, 1)), (Some(5_000_000), None));
        assert_eq!(own_words(&summary::markdown(&html)), "- Beet\nMarked at 12:34 price");

        let mut empty = summary::load("");
        add(&mut empty, 5_000_000, 754_000);
        assert_eq!(empty.text, format!("{}Marked at 12:34\n", summary::LABEL));
        assert_eq!(empty.range().0, empty.text.len(), "ready to write below");
        add(&mut empty, 5_060_000, 814_000);
        assert_eq!(summary::markdown(&empty.to_html()).trim(), "Marked at 12:34\nMarked at 13:34");
        assert_eq!(own_words(&summary::markdown(&empty.to_html())).trim(), "");
        empty.undo();
        assert_eq!(marks(&empty).count(), 1);
    }

    #[test]
    fn a_mark_is_about_the_minute_before_it() {
        let html = |at: i64| format!("<p><span data-pill=\"m{at}\">\u{2060}</span>Marked at 1:40</p>");
        let lines = lines(&[0, 30, 45, 70, 99, 101, 200]);
        let start = 5_000_000;
        assert_eq!(for_ai(&html(start + 100_000), start, &lines), "<marked>\n1:40: lines 2-5\n</marked>\n");
        assert_eq!(for_ai(&html(start + 10_000), start, &lines), "<marked>\n0:10: lines 1-1\n</marked>\n");
        assert_eq!(for_ai(&html(start - 1), start, &lines), "", "set in an earlier recording");
        assert_eq!(for_ai("<p>Beet</p>", start, &lines), "");
        assert_eq!(for_ai(&html(start + 1), start, &[]), "");
    }

    #[test]
    fn a_mark_of_another_recording_is_not_shown() {
        let mark = |at: i64| format!("<p><span data-pill=\"m{at}\">\u{2060}</span>Marked at 0:01</p>");
        let notes = summary::load(&[700_000, 4_999, 5_000, 130_000, 5_000].map(mark).concat());
        assert_eq!(times(&notes, (5_000, Some(100_000))), [0, 125_000], "the last one while it was stopping");
        assert_eq!(times(&notes, (5_000, None)), [0, 125_000, 695_000]);
    }

    #[test]
    fn marks_without_the_page_and_finds_the_way_back() {
        let (mut rt, dir, _ai) = opened("marke", "Beet");
        let conn = db::open(&dir).unwrap();
        let saved = |rt: &Runtime<State>| {
            rt.state.back.as_ref().unwrap().store.flush();
            live::notes(&conn, "7-1").unwrap().map(|n| n.html).unwrap_or_default()
        };
        rt.update(|s, tx| s.mark_moment(tx));
        assert_eq!(saved(&rt), "", "nothing is recorded");
        let start = now() - 754_000;
        let news = |status, rt: &mut Runtime<State>| {
            let r = Recording { id: "7-1".into(), title: None, started_at_ms: start, status };
            rt.update(|s, tx| s.recorded(Event::Changed(r), tx));
        };
        news(Status::Recording, &mut rt);
        assert_eq!(rt.state.open.as_ref().unwrap().id, "m1", "another page is open");
        rt.update(|s, tx| s.mark_moment(tx));
        let html = saved(&rt);
        assert!(html.contains("Marked at 12:3"), "{html}");

        rt.update(|s, tx| s.open_recording("7-1".into(), tx));
        let at = at(&summary::load(&html), 1).unwrap();
        let transcript = db::Transcript { lines: lines(&[0, 700, 743, 750, 754]), ..Default::default() };
        rt.update(|s, tx| {
            s.transcript_loaded("7-1", Ok(transcript), tx);
            s.go_to_moment(at, tx);
        });
        assert_eq!(rt.state.open.as_ref().unwrap().marked.map(|m| m.0), Some(2), "what was said ten seconds before");
        assert!(rt.state.transcript_open);
        // Into the open page, next to what the user has just typed.
        crate::ui::tests::wait(&mut rt, |s| s.open.as_ref().unwrap().doc.text.contains("Marked at"));
        let row = rt.state.open.as_ref().unwrap().rows.last();
        assert!(matches!(row, Some(passage::Row::Mark(_))), "in the transcript while it grows");
        rt.state.open.as_mut().unwrap().doc = summary::load("<p>Mine</p>");
        rt.update(|s, tx| s.mark_moment(tx));
        let html = saved(&rt);
        assert!(html.contains("Mine") && html.contains("Marked at"), "{html}");
        news(Status::Transcribing, &mut rt);
        rt.update(|s, tx| s.mark_moment(tx));
        assert_eq!(saved(&rt), html, "over");
    }

    #[test]
    fn a_mark_set_elsewhere_survives_typing_while_the_page_loads() {
        let (mut rt, dir, _ai) = opened("mark-loading", "Beet");
        let conn = db::open(&dir).unwrap();
        let r = Recording { id: "7-1".into(), title: None, started_at_ms: now() - 60_000, status: Status::Recording };
        rt.update(|s, tx| s.recorded(Event::Changed(r), tx));
        rt.state.back.as_ref().unwrap().store.flush();
        rt.frame(0.01);
        rt.update(|s, tx| s.mark_moment(tx));
        rt.update(|s, tx| s.open_recording("7-1".into(), tx));
        rt.update(|s, tx| {
            s.open.as_mut().unwrap().doc.insert("Typed");
            s.doc_edited(tx);
        });
        crate::ui::tests::wait(&mut rt, |s| s.open.as_ref().unwrap().doc.text.contains("Marked at"));
        rt.update(|s, _| s.save());
        rt.state.back.as_ref().unwrap().store.flush();
        let html = live::notes(&conn, "7-1").unwrap().unwrap().html;
        assert!(html.contains("Marked at") && html.contains("Typed"), "{html}");
    }
}
