//! What one can do with text selected in the transcript: correct the spelling of a name or remove the lines. And what
//! comes after removing: the note in the transcript, and the offer to clean up what was made from it.

use rune::{El, SelectionChange, TextEdit, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, Callout, ControlSize, Kit, Placement, TextInput};

use crate::db::{self, Transcript};
use crate::detail::{self, Open, Overlay};
use crate::manage::{Next, Note, Revert};
use crate::spelling;
use crate::trash::{self, Leftovers};
use crate::ui::{State, clock};

const FIELD: &str = "correct-field";
const BAR: (f32, f32) = (334.0, 38.0);

/// In the transcript, by whole lines.
pub struct Selected {
    pub seqs: Vec<i64>,
    /// Line and bytes, if it is a single one.
    pub part: Option<(i64, std::ops::Range<usize>)>,
    /// The whole words in it, if they are in one line and could be a name.
    word: Option<String>,
}

/// A row of the transcript.
#[derive(Debug, PartialEq)]
pub enum Row {
    /// Index of the line.
    Line(usize),
    /// Removed, from and to.
    Gap(i64, i64),
    /// The user marked this moment, see `moment.rs`.
    Mark(i64),
}

/// The word that is being corrected.
pub struct Correcting {
    /// Its line, unless that is out of view.
    rect: Option<[f32; 4]>,
    /// How often it occurs in the transcript.
    count: usize,
    heard: String,
    field: TextEdit,
    /// Suggested by Meety, see `names.rs`.
    offered: bool,
    /// `None`: not touched; then Hex learns it unless there is a warning.
    teach: Option<bool>,
    warning: Option<String>,
    error: Option<String>,
}

impl Correcting {
    fn teaches(&self) -> bool {
        self.teach.unwrap_or(self.warning.is_none())
    }
}

/// Lines and, between them, the gaps and the `marks`, both by time.
pub fn rows(t: &Transcript, marks: &[i64]) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut removed = t.removed.iter().peekable();
    for i in 0..=t.lines.len() {
        let until = t.lines.get(i).map_or(i64::MAX, |l| l.start_ms);
        while let Some(r) = removed.next_if(|r| r.start_ms < until) {
            match rows.last_mut() {
                Some(Row::Gap(_, end)) => *end = r.end_ms.max(*end),
                _ => rows.push(Row::Gap(r.start_ms, r.end_ms)),
            }
        }
        if i < t.lines.len() {
            rows.push(Row::Line(i));
        }
    }
    for ms in marks {
        let start = |row: &Row| match row {
            Row::Line(i) => t.lines[*i].start_ms,
            Row::Gap(at, _) | Row::Mark(at) => *at,
        };
        // Below what was being said.
        rows.insert(rows.partition_point(|row| start(row) <= *ms), Row::Mark(*ms));
    }
    rows
}

pub fn text_key(seq: i64) -> String {
    format!("said-{seq}")
}

fn lines(n: usize) -> String {
    if n == 1 { "1 line".into() } else { format!("{n} lines") }
}

impl State {
    pub fn selection_changed(&mut self, change: &SelectionChange) {
        let Some(open) = &mut self.open else { return };
        let transcript = open.transcript.as_ref().and_then(|t| t.as_ref().ok()).filter(|t| t.version > 0);
        let selection = change.selection().filter(|_| !change.dragging());
        open.selected = transcript.zip(selection).and_then(|(t, selection)| {
            let line = |key: &str| key.strip_prefix("said-")?.parse::<i64>().ok();
            let parts: Vec<_> = selection
                .texts()
                .iter()
                .filter(|part| part.is_selected())
                .filter_map(|part| Some((line(part.key()?)?, part.range())))
                .collect();
            let word = match &parts[..] {
                [(seq, range)] => {
                    t.lines.iter().find(|l| l.seq == *seq).and_then(|l| spelling::name_at(&l.text, range.clone()))
                }
                _ => None,
            };
            let part = if let [part] = &parts[..] { Some(part.clone()) } else { None };
            let seqs: Vec<i64> = parts.into_iter().map(|(seq, _)| seq).collect();
            // More than Rune hands over at once would leave lines behind that look selected.
            (!seqs.is_empty() && !selection.truncated()).then_some(Selected { seqs, part, word })
        });
    }

    pub fn correct(&mut self, heard: String, rect: Option<[f32; 4]>, tx: &mut Tx) {
        self.correct_to(heard.clone(), heard, rect, tx);
    }

    /// The same with a suggestion for the right spelling.
    pub fn correct_to(&mut self, heard: String, correct: String, rect: Option<[f32; 4]>, tx: &mut Tx) {
        let (Some(open), Some(back)) = (&self.open, &self.back) else { return };
        let count = open.lines().iter().map(|l| spelling::count(&l.text, &heard)).sum();
        let (app, about) = (back.app.clone(), heard.clone());
        // ponytail: reads all transcripts. With thousands of meetings, the search index could find the candidates.
        back.store.run(move |conn| {
            let warning = spelling::warning(conn, &about).unwrap_or_else(|e| Some(e.to_string()));
            app.update(move |s: &mut State, _| {
                if let Some(Overlay::Correct(c)) = s.open.as_mut().and_then(|o| o.overlay.as_mut())
                    && c.heard == about
                {
                    c.warning = warning;
                }
            });
        });
        let mut field = TextEdit::new(&correct);
        field.set_selection(0, field.text.len());
        tx.focus_when_shown(FIELD, false);
        self.show(
            Overlay::Correct(Correcting {
                rect,
                count,
                offered: heard != correct,
                heard,
                field,
                teach: None,
                warning: None,
                error: None,
            }),
            tx,
        );
    }

    /// Corrects the meeting first. Whatever Hex says to it, that stays.
    fn corrected(&mut self, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let Some(Overlay::Correct(c)) = &mut open.overlay else { return };
        let (heard, correct) = match spelling::check(&c.heard, &c.field.text) {
            Ok(both) => both,
            Err(e) => {
                tx.instant();
                return c.error = Some(e);
            }
        };
        let chosen = c.teach;
        open.overlay = None;
        tx.clear_text_selection();
        self.focus_find(tx);
        self.replace_name(heard, correct, chosen);
    }

    /// `chosen`: `None` for Hex to learn it unless there is a warning.
    pub fn replace_name(&mut self, heard: String, correct: String, chosen: Option<bool>) {
        let (Some(open), Some(back)) = (&self.open, &self.back) else { return };
        let id = open.id.clone();
        let (hex, app) = (back.hex.clone(), back.app.clone());
        self.change(
            move |conn| {
                let before = spelling::corrections(conn, &id)?;
                // The user may have been faster than the warning. Then Hex learns nothing that needs one.
                let teach = match chosen {
                    Some(teach) => teach,
                    None => spelling::warning(conn, &heard)?.is_none(),
                };
                let count = spelling::correct(conn, &id, &heard, &correct)?;
                Ok((id, heard, correct, before, count, teach))
            },
            move |s, (id, heard, correct, before, count, teach), tx| {
                s.load_transcript(tx);
                s.reload_talks();
                let here = format!("“{correct}” instead of “{heard}” in {} of this meeting.", lines(count));
                let undo = move |forget| Some(Revert::Spelling { id: id.clone(), before: before.clone(), forget });
                if !teach {
                    return s.offer(here, undo(None), Next::Again, tx);
                }
                std::thread::spawn(move || {
                    let taught = hex.teach(&heard, &correct);
                    app.update(move |s: &mut State, tx: &mut Tx| {
                        let (more, forget) = match taught {
                            Ok(true) => ("Hex knows it from now on.".into(), Some((heard, correct))),
                            Ok(false) => ("Hex knows it, too; undo that in Hex under Vocabulary.".into(), None),
                            Err(e) => (format!("Hex didn’t learn it: {e}"), None),
                        };
                        s.offer(format!("{here} {more}"), undo(forget), Next::Again, tx);
                    });
                });
            },
        );
    }

    /// A notice with undo and what to do next, if the meeting is still open and has a summary.
    pub fn offer(&mut self, text: String, undo: Option<Revert>, next: Next, tx: &mut Tx) {
        let id = match &undo {
            Some(Revert::Spelling { id, .. } | Revert::Passage { id, .. } | Revert::Voices(id)) => id.clone(),
            _ => return,
        };
        let open = self.open.as_ref().filter(|o| o.id == id);
        let summary = open.and_then(|o| o.summary.as_ref()?.as_ref().ok());
        let fits = summary.is_some_and(|s| s.html.as_ref().is_some_and(|h| !h.is_empty()) && !s.pending);
        self.note(Note { text, undo, instead: None, next: fits.then_some((next, id)), until: 0.0 }, tx);
    }

    /// ⌘⌫ is about the lines, not the meeting.
    pub fn passage_selected(&self) -> bool {
        self.open.as_ref().is_some_and(|o| o.selected.is_some()) && !self.floating()
    }

    /// Takes the selected lines out of the transcript, whole ones.
    pub fn remove_passage(&mut self, tx: &mut Tx) {
        // So that text not written yet does not come from after the removal.
        self.save();
        let Some(open) = &mut self.open else { return };
        let Some(Ok(transcript)) = &open.transcript else { return };
        let Some(Selected { seqs, .. }) = open.selected.take() else { return };
        let (id, version, batch) = (open.id.clone(), transcript.version, crate::live::micros());
        tx.instant();
        tx.clear_text_selection();
        self.stop_listening();
        // Answers being written have read it.
        self.cancel_answers(std::slice::from_ref(&id));
        self.forget_points(std::slice::from_ref(&id));
        self.change(
            move |conn| {
                let before = db::removed(conn, &id)?;
                trash::remove_lines(conn, &id, version, &seqs, batch)?;
                let mut new = db::removed(conn, &id)?;
                new.retain(|r| !before.contains(r));
                let from = new.iter().map(|r| r.start_ms).min().unwrap_or_default();
                let to = new.iter().map(|r| r.end_ms).max().unwrap_or_default();
                Ok((id, seqs.len(), from, to))
            },
            move |s, (id, count, from, to), tx| {
                // Started since then, when the passage was still there.
                s.stop_listening();
                s.load_transcript(tx);
                s.reload_talks();
                s.load_steps();
                let text = format!(
                    "Removed {}, {}–{}. Hex and backups still have the original.",
                    lines(count),
                    clock(from),
                    clock(to)
                );
                s.offer(text, Some(Revert::Passage { batch, id }), Next::CleanUp, tx);
            },
        );
    }

    /// Makes the summary anew without the passage; what was made with it goes once the new one is there.
    fn clean_up(&mut self, own: bool, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let (id, left) = (open.id.clone(), open.leftovers.take());
        open.overlay = None;
        tx.instant();
        let worthwhile = matches!(&open.summary, Some(Ok(s)) if s.worthwhile);
        if left.is_some_and(|l| l.summary.is_some()) && worthwhile {
            self.cleaning.insert(id, own);
            // Without the wish: it could name what is to go, and the AI did not get to see it otherwise.
            return self.summarize(Some(String::new()), tx);
        }
        self.clean(id, own, true);
    }

    /// `current`: even if the current summary is not new.
    pub fn clean(&mut self, id: String, own: bool, current: bool) {
        self.change(move |conn| trash::clean(conn, &id, own, current), |s, _, _| s.load_steps());
        if let Some(back) = &self.back {
            back.store.tidy();
        }
    }

    fn keep_leftovers(&mut self, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let id = open.id.clone();
        (open.overlay, open.leftovers) = (None, None);
        tx.instant();
        self.change(move |conn| trash::keep_leftovers(conn, &id), |_, (), _| {});
    }
}

// Views

/// Buttons next to the selected text. `rects`: its lines, in the window.
pub fn bar(s: &State, rects: &[[f32; 4]], (width, height): (f32, f32), k: &Kit) -> Option<El> {
    let open = s.open.as_ref().filter(|_| s.shows_transcript() && !s.floating())?;
    let selected = open.selected.as_ref()?;
    // Scrolled out of view, the line is no longer in the column.
    let visible = |r: &&[f32; 4]| r[1] > 72.0 && r[1] + r[3] < height - 16.0;
    let first = rects.iter().find(visible)?;
    let last = rects.iter().rev().find(visible)?;
    let above = first[1] - BAR.1 - 6.0;
    let y = if above > 60.0 { above } else { (last[1] + last[3] + 6.0).min(height - BAR.1 - 8.0) };
    let x = first[0].min(width - BAR.0 - 8.0).max(8.0);
    let button = |label: String, key: &str| {
        Button::new(label).variant(ButtonVariant::Ghost).control_size(ControlSize::Small).build(k).key(key.to_owned())
    };
    let at = [first[0], first[1], first[2], last[1] + last[3] - first[1]];
    let correct = selected.word.clone().map(|word| {
        button("Correct spelling…".into(), "correct")
            .on_press(move |s: &mut State, tx: &mut Tx| s.correct(word.clone(), Some(at), tx))
    });
    let remove = match selected.seqs.len() {
        1 => "Remove line from transcript".into(),
        n => format!("Remove {n} lines from transcript"),
    };
    let remove =
        button(remove, "remove-passage").help("⌘⌫").on_press(|s: &mut State, tx: &mut Tx| s.remove_passage(tx));
    let bar = row().key("passage").role("toolbar").label("Selected text").keeps_text_selection().raise();
    Some(
        bar.absolute(x, y)
            .h(BAR.1)
            .px(5.0)
            .gap(2.0)
            .center_y()
            .radius(12.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .shadow(6.0, 20.0, rune::Color::BLACK.alpha(if k.dark { 0.45 } else { 0.16 }))
            .children(correct)
            .child(remove),
    )
}

/// In the place of removed lines.
pub fn gap(from: i64, to: i64, k: &Kit) -> El {
    let label = text(format!("Removed, {}–{}", clock(from), clock(to))).font(k.ty.small).color(k.c.text_muted);
    let line = || rune::el().h(1.0).grow(1.0).min_w(12.0).fill(k.c.border_muted);
    row().w_full().gap(10.0).center_y().py(12.0).child(line()).child(label).child(line())
}

/// A line of the popover with a checkbox.
pub fn checkbox(label: String, on: bool, key: &'static str, k: &Kit) -> El {
    let mark = icon(if on { &detail::BOX_DONE } else { &detail::BOX }, 16.0);
    let mark = mark.color(if on { k.c.text_accent } else { k.c.icon_muted });
    let line = row().gap(8.0).px(10.0).py(6.0).radius(8.0).items_start().child(mark.mt(1.0));
    let line = line.child(text(label).font(k.ty.ui).color(k.c.text_base).wrap().grow(1.0).min_w(0.0));
    k.focus_ring(k.interactive(line.role("checkbox").focusable(true)), 2.0, 0.0).checked(on).key(key)
}

fn hint(s: impl Into<String>, k: &Kit) -> El {
    text(s.into()).font(k.ty.ui).color(k.c.text_muted).wrap().px(10.0).py(6.0)
}

pub fn correct_view(c: &Correcting, k: &Kit, glass: bool, layer: &mut Vec<El>) {
    let field = TextInput::new(&c.field)
        .label("Correct spelling")
        .placeholder("Correct spelling")
        .width(Some(220.0))
        .on_edit_opt(|s: &mut State| match s.open.as_mut()?.overlay.as_mut()? {
            Overlay::Correct(c) => Some(&mut c.field),
            _ => None,
        })
        .on_submit(|s: &mut State, tx: &mut Tx| s.corrected(tx))
        .build(k)
        .key(FIELD);
    let save = Button::new("Correct")
        .variant(ButtonVariant::Contrast)
        .on_press(|s: &mut State, tx: &mut Tx| s.corrected(tx))
        .build(k)
        .key("correct-save");
    let teach = checkbox("Teach Hex, for future recordings and dictation".into(), c.teaches(), "teach", k).on_press(
        |s: &mut State, _: &mut Tx| {
            if let Some(Overlay::Correct(c)) = s.open.as_mut().and_then(|o| o.overlay.as_mut()) {
                c.teach = Some(!c.teaches());
            }
        },
    );
    let warning = c.warning.as_ref().map(|w| Callout::warning().title(w.clone()).build(k).key("teach-warning"));
    let error = c.error.as_ref().map(|e| hint(e.clone(), k).color(k.c.danger.fg).key("correct-error"));
    let view =
        detail::popover("correct-spelling", "Correct spelling", k, glass).on_close_tx(|s: &mut State, tx: &mut Tx| {
            detail::close_overlay(s, tx);
            s.focus_find(tx);
        });
    let places = if c.count == 1 { "1 place".into() } else { format!("{} places", c.count) };
    match c.rect {
        Some(rect) => view.anchor_rect(rect),
        None => view.anchor_key(if c.offered { "offer-teach" } else { "find-correct" }),
    }
    .placement(Placement::BottomStart)
    .width(340.0)
    .child(hint(format!("“{}” in {places} of this transcript. The summary stays as it is.", c.heard), k))
    .child(row().gap(8.0).px(4.0).pb(4.0).center_y().child(field).child(save))
    .child(col().w_full().children(error))
    .child(teach)
    .child(col().w_full().children(warning))
    .build_overlay(k, layer);
}

/// Above the summary: something still has the removed passage.
pub fn offer(left: &Leftovers, no_ai: bool, k: &Kit) -> (String, El) {
    let label = match left.summary {
        Some(_) if no_ai => "Written before you removed a passage.",
        Some(_) => "Written before you removed a passage, and Claude still gets it.",
        None if left.versions + left.own_versions > 0 => "Earlier versions still have the removed passage.",
        None => "You changed a next step before you removed a passage.",
    };
    let button = Button::new("Clean up…").variant(ButtonVariant::Neutral).control_size(ControlSize::Regular);
    let button = button
        .build(k)
        .key("clean-up")
        .on_press(|s: &mut State, tx: &mut Tx| s.show(Overlay::Leftovers { own: false, at: None }, tx));
    (label.into(), button)
}

pub fn leftovers_view(
    open: &Open,
    left: &Leftovers,
    (own, at): (bool, Option<[f32; 4]>),
    k: &Kit,
    glass: bool,
    layer: &mut Vec<El>,
) {
    let versions = |n: usize| if n == 1 { "1 earlier version".into() } else { format!("{n} earlier versions") };
    let worthwhile = matches!(&open.summary, Some(Ok(s)) if s.worthwhile);
    let again = left.summary.is_some() && worthwhile;
    let mut what = Vec::new();
    match left.summary {
        Some(_) if again => what.push("The summary, its title and its search keywords are written again.".to_owned()),
        Some(false) => {
            what.push("Too little is left to summarize, so the summary goes, with title and keywords.".into())
        }
        _ => {}
    }
    // The current one becomes a version once there is a new one.
    let old = left.versions + usize::from(again && left.summary == Some(false));
    if old > 0 {
        what.push(format!("{} by the AI {} removed.", versions(old), if old == 1 { "is" } else { "are" }));
    }
    let count = |n: usize, what: &str| match n {
        0 => None,
        1 => Some(format!("the {what}")),
        n => Some(format!("{n} {what}s")),
    };
    let mine = [
        count(left.own_versions + usize::from(left.summary == Some(true)), "version"),
        count(left.own_steps, "next step"),
    ];
    let mine: Vec<String> = mine.into_iter().flatten().collect();
    let mine = (!mine.is_empty()).then(|| {
        checkbox(format!("Also remove {} with your own changes", mine.join(" and ")), own, "clean-own", k).on_press(
            |s: &mut State, _: &mut Tx| {
                if let Some(Overlay::Leftovers { own, .. }) = s.open.as_mut().and_then(|o| o.overlay.as_mut()) {
                    *own = !*own;
                }
            },
        )
    });
    let what_goes = !what.is_empty();
    let chats = match left.chats {
        0 => String::new(),
        1 => " and a chat".into(),
        n => format!(" and {n} chats"),
    };
    let notes = if left.notes { ", your notes" } else { "" };
    let rest = format!("A title of your own{notes}{chats} may still mention it and stay as they are.");
    // Without anything to remove it would only be another way to keep all.
    let go = (again || own || what_goes).then(|| {
        Button::new(if again { "Summarize again and clean up" } else { "Clean up" })
            .variant(ButtonVariant::Contrast)
            .on_press(move |s: &mut State, tx: &mut Tx| s.clean_up(own, tx))
            .build(k)
            .key("clean-go")
    });
    let keep = Button::new("Keep all").variant(ButtonVariant::Ghost).on_press(|s: &mut State, tx: &mut Tx| {
        s.keep_leftovers(tx);
    });
    let view =
        detail::popover("leftovers", "Clean up after the removed passage", k, glass).on_close_tx(detail::close_overlay);
    let view = match at {
        Some(rect) => view.anchor_rect(rect).placement(Placement::TopEnd),
        None => view.anchor_key("clean-up").placement(Placement::BottomStart),
    };
    view.focus_return_key("clean-up")
        .width(380.0)
        .child(col().w_full().children(what.into_iter().map(|line| hint(line, k).color(k.c.text_base))))
        .child(col().w_full().children(mine))
        .child(hint(rest, k))
        .child(hint("Hex and backups still have the original recording.", k))
        .child(row().w_full().gap(6.0).justify_end().pt(4.0).child(keep.build(k).key("clean-keep")).children(go))
        .build_overlay(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Removed;
    use crate::ui::tests::{opened, wait};
    use rune::{Key, KeyEvent, Mods, Runtime};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A meeting with four lines and a summary, opened with its transcript.
    fn setup(name: &str) -> (Runtime<State>, std::path::PathBuf, std::sync::mpsc::Sender<&'static str>) {
        let (mut rt, dir, say) = opened(name, "Text");
        let mut conn = db::open(&dir).unwrap();
        let mut m = db::tests::meeting("m1", 1_767_260_000_000);
        let long = "We talk about the garden for a good while. ".repeat(8);
        let texts = ["Hello Quarzig, how are you?", "I see the doctor on Monday.", "And again in May.", &long];
        let line = |(i, text): (usize, &&str)| db::NewSegment {
            source: if i % 2 == 0 { db::ME } else { db::OTHERS },
            speaker: None,
            start_ms: i as i64 * 10_000,
            end_ms: i as i64 * 10_000 + 9_000,
            text: text.to_string(),
        };
        m.segments = texts.iter().enumerate().map(line).collect();
        db::save(&mut conn, &m).unwrap();
        db::begin_summary(&conn, "m1", 2).unwrap();
        db::finish_summary(&mut conn, "m1", "<p>The doctor</p>", None, "", false, None).unwrap();
        rt.update(|s, tx| {
            s.transcript_open = true;
            s.load_transcript(tx);
            s.reload();
        });
        wait(&mut rt, |s| said(s).len() == 4 && s.open.as_ref().unwrap().doc.text.contains("doctor"));
        (rt, dir, say)
    }

    fn transcript(s: &State) -> Option<&Transcript> {
        s.open.as_ref()?.transcript.as_ref()?.as_ref().ok()
    }

    fn said(s: &State) -> Vec<String> {
        transcript(s).map_or(vec![], |t| t.lines.iter().map(|l| l.text.clone()).collect())
    }

    fn note(s: &State) -> &str {
        s.manage.note.as_ref().map_or("", |n| &n.text)
    }

    fn select(rt: &mut Runtime<State>, seq: i64, range: std::ops::Range<usize>) {
        rt.update(move |_, tx| tx.select_text(text_key(seq), range));
        wait(rt, |s| s.open.as_ref().unwrap().selected.is_some());
    }

    fn press(rt: &mut Runtime<State>, key: Key, cmd: bool) {
        rt.key(KeyEvent { key, mods: Mods { cmd, ..Default::default() } });
        rt.frame(1.0 / 60.0);
    }

    /// A stand-in for the `hex` CLI. It answers every call with `reply` and notes what it was asked.
    fn cli(dir: &Path, code: i32, reply: &str) {
        let script = format!("#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/args\"\necho '{reply}'\nexit {code}\n");
        std::fs::write(dir.join("new"), script).unwrap();
        std::fs::set_permissions(dir.join("new"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(dir.join("new"), dir.join("hex-cli")).unwrap();
    }

    #[test]
    fn gaps_stand_where_something_was_removed() {
        let line = |start_ms| db::Segment {
            seq: 0,
            key: String::new(),
            speaker: String::new(),
            start_ms,
            text: String::new(),
        };
        let gone = |start_ms, end_ms| Removed { source: "system".into(), start_ms, end_ms };
        let t = Transcript {
            version: 1,
            lines: vec![line(10), line(50)],
            removed: vec![gone(0, 5), gone(20, 45), gone(30, 40), gone(60, 70)],
            has_sound: false,
        };
        assert_eq!(rows(&t, &[]), [Row::Gap(0, 5), Row::Line(0), Row::Gap(20, 45), Row::Line(1), Row::Gap(60, 70)]);
        // Below the line that was being said, also before the first and after the last one.
        let (gap, line, mark) = (Row::Gap, Row::Line, Row::Mark);
        assert_eq!(
            rows(&t, &[3, 10, 49, 99]),
            [gap(0, 5), mark(3), line(0), mark(10), gap(20, 45), mark(49), line(1), gap(60, 70), mark(99)]
        );
        let t = Transcript { removed: vec![], ..t };
        assert_eq!(rows(&t, &[3, 4]), [mark(3), mark(4), line(0), line(1)]);
    }

    #[test]
    fn marks_from_the_notes_stand_in_the_transcript() {
        let (mut rt, dir, _say) = setup("marks");
        let conn = db::open(&dir).unwrap();
        let start = 1_767_260_000_000;
        let mark = |ms: i64| {
            let label = crate::moment::label(ms);
            format!("<p><span data-pill=\"m{}\">\u{2060}</span>{label}</p>", start + ms)
        };
        // One of them from an earlier recording, as notes can move on to another one.
        let html = mark(-5_000) + &mark(12_000) + &mark(45_000);
        crate::live::save_notes(&conn, "m1", &html).unwrap();
        rt.update(|s, _| s.reload());
        let shown = |s: &State| -> Vec<i64> {
            let rows = s.open.as_ref().unwrap().rows.iter();
            rows.filter_map(|r| if let Row::Mark(ms) = r { Some(*ms) } else { None }).collect()
        };
        wait(&mut rt, |s| shown(s) == [12_000, 45_000]);
        assert!(!rt.state.open.as_ref().unwrap().notes, "also while the summary is on the page");
        assert_eq!(rt.state.open.as_ref().unwrap().rows[2], Row::Mark(12_000));
        assert!(rt.find("mark-12000").is_some());

        // They are only drawn: nothing is copied or stored.
        let board = rune::clipboard::memory();
        rt.use_clipboard(&board);
        select(&mut rt, 1, 0..5);
        press(&mut rt, Key::Text("a".into()), true);
        wait(&mut rt, |s| s.open.as_ref().unwrap().selected.as_ref().is_some_and(|s| s.seqs.len() == 4));
        press(&mut rt, Key::Text("c".into()), true);
        let copied = board.text().unwrap().to_string();
        assert!(copied.contains("doctor") && copied.contains("garden") && !copied.contains("0:"), "{copied}");
        rt.update(|_, tx| tx.clear_text_selection());
        assert_eq!(crate::live::notes(&conn, "m1").unwrap().unwrap().html, html);
        assert_eq!(db::summary(&conn, "m1").unwrap().html.unwrap(), "<p>The doctor</p>");

        // Gone with its line, at once.
        rt.update(|s, tx| s.toggle_notes(tx));
        wait(&mut rt, |s| s.open.as_ref().unwrap().notes);
        rt.update(|s, tx| {
            s.open.as_mut().unwrap().doc = crate::summary::load(&mark(45_000));
            s.doc_edited(tx);
        });
        assert_eq!(shown(&rt.state), [45_000]);
    }

    #[test]
    fn a_name_is_corrected_here_even_if_hex_is_off() {
        let (mut rt, dir, _say) = setup("correct-ui");
        cli(&dir, 0, r#"{"status":"vocabulary","entries":[]}"#);
        // Half of the word is enough.
        select(&mut rt, 0, 8..11);
        rt.click("correct");
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Enter, false);
        let error = |s: &State| match &s.open.as_ref().unwrap().overlay {
            Some(Overlay::Correct(c)) => c.error.is_some(),
            _ => false,
        };
        assert!(error(&rt.state), "nothing changed yet");
        press(&mut rt, Key::Text("Kwarcik".into()), false);
        press(&mut rt, Key::Enter, false);
        wait(&mut rt, |s| note(s).contains("Hex knows it from now on") && said(s)[0].contains("Hello Kwarcik,"));
        assert!(rt.find("next").is_some(), "the summary may have it as well");
        let args = || std::fs::read_to_string(dir.join("args")).unwrap_or_default();
        assert!(args().contains("vocabulary add --json --sounds-like=Quarzig -- Kwarcik"), "{}", args());
        cli(&dir, 0, r#"{"status":"vocabulary","entries":[{"term":"Kwarcik","sounds_like":["Quarzig"]}]}"#);
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| said(s)[0].contains("Hello Quarzig,") && args().contains("vocabulary remove"));

        cli(&dir, 3, "");
        select(&mut rt, 0, 6..13);
        rt.click("correct");
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Text("Kwarcik".into()), false);
        press(&mut rt, Key::Enter, false);
        wait(&mut rt, |s| note(s).contains("not running") && said(s)[0].contains("Kwarcik"));

        // A word like any other: only here, unless one insists.
        std::fs::remove_file(dir.join("args")).unwrap();
        select(&mut rt, 1, 6..9);
        rt.click("correct");
        wait(
            &mut rt,
            |s| matches!(&s.open.as_ref().unwrap().overlay, Some(Overlay::Correct(c)) if c.warning.is_some() && !c.teaches()),
        );
        press(&mut rt, Key::Text("Tee".into()), false);
        press(&mut rt, Key::Enter, false);
        wait(&mut rt, |s| said(s)[1].contains("Tee") && note(s).contains("Tee"));
        assert_eq!(args(), "");
    }

    #[test]
    fn a_passage_goes_and_comes_back_and_what_was_made_of_it_can_go_too() {
        let (mut rt, dir, say) = setup("remove-ui");
        select_all(&mut rt, 4);
        press(&mut rt, Key::Escape, false);
        wait(&mut rt, |s| s.open.as_ref().unwrap().selected.is_none());
        assert!(rt.find("passage").is_none());

        select(&mut rt, 1, 2..5);
        press(&mut rt, Key::Backspace, true);
        wait(&mut rt, |s| said(s).len() == 3 && note(s).contains("Removed 1 line, 0:10–0:19."));
        assert_eq!(rt.state.meetings.len(), 2, "the line, not the meeting");
        wait(&mut rt, |s| s.open.as_ref().unwrap().leftovers.is_some());
        assert!(rt.find("gap-10000").is_some() && rt.find("clean-up").is_some());
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| said(s).len() == 4 && s.open.as_ref().unwrap().leftovers.is_none());

        select(&mut rt, 1, 2..5);
        rt.click("remove-passage");
        wait(&mut rt, |s| said(s).len() == 3 && s.open.as_ref().unwrap().leftovers.is_some());
        rt.frame(1.0 / 60.0);
        rt.click("next");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.floating());
        press(&mut rt, Key::Escape, false);
        assert!(!rt.state.floating() && rt.state.open.is_some());
        rt.click("clean-up");
        rt.frame(1.0 / 60.0);
        rt.click("clean-go");
        say.send("TITLE: Garden\n\n- The garden ⟦1⟧").unwrap();
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("The garden")));
        wait(&mut rt, |s| s.cleaning.is_empty() && s.asked.is_empty());
        let conn = db::open(&dir).unwrap();
        let versions = || conn.query_row("SELECT count(*) FROM versions WHERE meeting_id = 'm1'", [], |r| r.get(0));
        wait(&mut rt, |s| s.open.as_ref().unwrap().leftovers.is_none() && versions() == Ok(0));

        // Everything, and then too little is left for a summary.
        select_all(&mut rt, 3);
        press(&mut rt, Key::Backspace, true);
        wait(&mut rt, |s| transcript(s).is_some_and(|t| t.lines.is_empty() && t.removed.len() == 4));
        wait(&mut rt, |s| s.open.as_ref().unwrap().leftovers.is_some());
        rt.click("clean-up");
        rt.frame(1.0 / 60.0);
        rt.click("clean-go");
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.leftovers.is_none() && o.is_blank()));
    }

    #[test]
    fn a_next_step_of_the_user_only_goes_with_a_passage_if_they_say_so() {
        let (mut rt, dir, say) = setup("remove-own-step");
        let conn = db::open(&dir).unwrap();
        let mail = r#"{"kind":"mail","to":[],"subject":"Offer","body":"Mine"}"#;
        let sql = format!(
            "INSERT INTO actions (meeting_id, state, kind, content, sources, edited)
             SELECT meeting_id, {}, 'mail', ?1, '[[1, 0]]', json_array(NULL, json(?1)) FROM (SELECT 'm1' AS meeting_id)",
            db::TRANSCRIPT_STATE
        );
        conn.execute(&sql, [mail]).unwrap();
        select(&mut rt, 1, 2..5);
        press(&mut rt, Key::Backspace, true);
        wait(&mut rt, |s| s.open.as_ref().unwrap().leftovers.is_some_and(|l| l.own_steps == 1) && s.open_steps() == 1);
        rt.frame(1.0 / 60.0);
        rt.click("clean-up");
        rt.frame(1.0 / 60.0);
        rt.click("clean-own");
        rt.frame(1.0 / 60.0);
        rt.click("clean-go");
        say.send("TITLE: Garden\n\n- The garden ⟦1⟧").unwrap();
        wait(&mut rt, |s| s.cleaning.is_empty() && s.asked.is_empty() && s.open_steps() == 0);
        wait(&mut rt, |s| s.open.as_ref().unwrap().leftovers.is_none());
    }

    fn select_all(rt: &mut Runtime<State>, lines: usize) {
        rt.update(|_, tx| tx.select_all_text("rows"));
        wait(rt, |s| s.open.as_ref().unwrap().selected.as_ref().is_some_and(|x| x.seqs.len() == lines));
    }
}
