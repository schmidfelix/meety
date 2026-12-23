//! A meeting's page: the summary as an editor, the transcript as a column next to it, references.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use rune::{
    Block, Color, El, Icon, InlineImage, KeyEvent, LineLayout, Mark, Pixels, RichStyle, Span, TextEdit, TextHighlight,
    Tx, col, el, row, text, text_input,
};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, IconButton, IconButtonVariant, Kit, Placement, Popover, Spinner,
    TextInput, glyphs,
};

use crate::ai;
use crate::briefing::Upcoming;
use crate::chat;
use crate::copy;
use crate::db::{self, Meeting, Segment, Transcript};
use crate::filing::{self, Choice};
use crate::jobs::Wanted;
use crate::jobs::{Progress, Run};
use crate::manage::{self, Tick};
use crate::summary::{self, Source, TaskKey};
use crate::ui::{Answer, Axis, BODY, QUICK, State, TIME, TITLE, clock, fold, pressable, rows, scroller};
use crate::unsaved::{self, Place};
use crate::{find, first, from_notes, gate, listen, live, moment, names, passage, prep, record, search, steps, trash};

/// How long a transcript line stays highlighted after jumping to it.
const MARK_SECONDS: f64 = 2.5;
/// Saves this long after the last keystroke.
const SAVE_SECONDS: f64 = 0.6;
pub const DOC: &str = "summary";
/// The first word found in it.
const LIT: &str = "found-here";
const TITLE_FIELD: &str = "title";
const NAME_FIELD: &str = "speaker-name";
const SYMBOL_WIDTH: f32 = 22.0;
const WISH_FIELD: &str = "wish";
const AGAIN: &str = "again";

pub const fn line_icon(name: &'static str, body: &'static str) -> Icon {
    Icon { name, view: 16.0, body }
}
pub static QUOTE: Icon = line_icon(
    "reference",
    r#"<path d="M3 4.5C3 3.67 3.67 3 4.5 3H11.5C12.33 3 13 3.67 13 4.5V9.5C13 10.33 12.33 11 11.5 11H7.5L4.75 13.25V11H4.5C3.67 11 3 10.33 3 9.5V4.5Z M5.75 6H10.25 M5.75 8.25H8.75" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
pub static BOX: Icon =
    line_icon("open", r#"<rect x="2.5" y="2.5" width="11" height="11" rx="3.25" stroke="currentColor"/>"#);
pub static BOX_DONE: Icon = line_icon(
    "done",
    r#"<rect x="2.5" y="2.5" width="11" height="11" rx="3.25" stroke="currentColor"/><path d="M5.25 8.25L7.25 10.25L10.75 6" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
/// Room in the toolbar for the buttons that format, next to all others and the recording.
const FORMAT_MIN: f32 = 600.0;
static HEADING: Icon =
    line_icon("heading", r#"<path d="M4 3V13 M12 3V13 M4 8H12" stroke="currentColor" stroke-linecap="round"/>"#);
static LIST: Icon = line_icon(
    "list",
    r#"<path d="M6.5 4.5H13 M6.5 8H13 M6.5 11.5H13 M3.25 4.5H3.26 M3.25 8H3.26 M3.25 11.5H3.26" stroke="currentColor" stroke-linecap="round"/>"#,
);
static BOLD: Icon = line_icon(
    "bold",
    r#"<path d="M4.75 3H8.5C9.88 3 11 4.01 11 5.4C11 6.79 9.88 7.8 8.5 7.8H4.75V3Z M4.75 7.8H9C10.52 7.8 11.75 8.9 11.75 10.4C11.75 11.9 10.52 13 9 13H4.75V7.8Z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/>"#,
);
static SWAP: Icon = line_icon(
    "other-version",
    r#"<path d="M3 3.25V6H5.75 M3.3 6C4.1 4.2 5.9 3 8 3C10.76 3 13 5.24 13 8C13 10.76 10.76 13 8 13C5.9 13 4.1 11.8 3.3 10 M8 5.5V8L9.75 9.25" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
pub static NOTES: Icon = line_icon(
    "notes",
    r#"<path d="M13.5 8.25V11.5C13.5 12.6 12.6 13.5 11.5 13.5H4.5C3.4 13.5 2.5 12.6 2.5 11.5V4.5C2.5 3.4 3.4 2.5 4.5 2.5H7.75 M6.25 9.75L6.5 7.75L11.9 2.35C12.35 1.9 13.1 1.9 13.55 2.35C14 2.8 14 3.55 13.55 4L8.25 9.5L6.25 9.75Z" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
static TRANSCRIPT: Icon = line_icon(
    "transcript",
    r#"<path d="M2.5 4.5C2.5 3.4 3.4 2.5 4.5 2.5H11.5C12.6 2.5 13.5 3.4 13.5 4.5V11.5C13.5 12.6 12.6 13.5 11.5 13.5H4.5C3.4 13.5 2.5 12.6 2.5 11.5V4.5Z M9 2.75V13.25 M10.9 5.5H11.6 M10.9 8H11.6 M10.9 10.5H11.6" stroke="currentColor" stroke-linecap="round"/>"#,
);

/// The open meeting.
pub struct Open {
    pub id: String,
    /// The id it was opened with. Keys of the page rest on it, as a draft gets its id while the user is writing.
    pub page: String,
    /// Transcript line (`Segment::seq`) still to jump to.
    target: Option<i64>,
    /// Result of the search still to jump to.
    pub seek: Option<search::Seek>,
    /// Words found in the text, and when their highlight fades again.
    lit: Option<(Vec<Range<usize>>, f64)>,
    /// Opened by click, so the page moves into place.
    pub slides: bool,
    /// All of what is known before an event, also in a low window.
    pub briefed: bool,
    /// Highlighted line and when its highlight fades again.
    pub marked: Option<(i64, f64)>,
    /// The heading is scrolled out of view; the title then shows in the toolbar.
    title_hidden: bool,
    pub transcript: Option<Answer<Transcript>>,
    /// Its lines, gaps and marked moments.
    pub rows: Vec<passage::Row>,
    /// When it was recorded, as last known.
    pub recorded: Option<moment::Recorded>,
    /// Selected in the transcript.
    pub selected: Option<passage::Selected>,
    /// What still has a removed passage.
    pub leftovers: Option<trash::Leftovers>,
    /// Without AI, also as long as there is no meeting; see gate.rs.
    pub no_ai: bool,
    /// Suggestions for what to do now.
    pub steps: steps::Steps,
    /// Search in the transcript.
    pub find: Option<find::Find>,
    /// Key and name of the speakers in the order they first speak.
    pub people: Vec<(String, String)>,

    pub title: TextEdit,
    /// The summary or the user's notes, see `notes`.
    pub doc: TextEdit,
    /// `doc` holds the notes.
    pub notes: bool,
    /// Which of them the user asked for; otherwise the notes give way once there is a summary.
    pub wanted: Option<bool>,
    /// Notes were written after the recording had ended, so they stay until the user is done.
    pub wrote: bool,
    /// What there is on disk has arrived. Until then, anything written here comes on top of it.
    pub loaded: bool,
    /// The notes as saved.
    pub written: Option<live::Notes>,
    /// Wording of the lines that come from the AI.
    ai: HashSet<u32>,
    pub summary: Option<Answer<db::Summary>>,
    title_changed: bool,
    doc_changed: bool,
    save_at: Option<f64>,
    /// Counts edits and saves. Anything loaded that was requested before is outdated, also by an earlier visit.
    pub edits: u64,
    /// Position in the text under the pointer.
    hover: Option<usize>,
    pub overlay: Option<Overlay>,
    /// Events that can be assigned.
    pub choices: Vec<Choice>,
    /// A new AI version arrived while the user was writing.
    fresh_version: bool,
    /// The event this page prepares or records, as it was last in the calendar.
    pub event: Option<Box<Upcoming>>,
    /// Chat about this meeting.
    pub talk: Option<chat::Talk>,
    /// Question being written.
    pub draft: TextEdit,
    /// Names the transcript may have got wrong.
    pub offers: names::Offers,
}

#[allow(clippy::large_enum_variant)] // There is only ever one.
pub enum Overlay {
    /// `id` identifies the reference in the text; `writing`: the cursor was in the text and should return there.
    Sources {
        rect: [f32; 4],
        id: String,
        source: Source,
        /// The line no longer has the AI's wording.
        changed: bool,
        writing: bool,
    },
    Rename {
        anchor: String,
        key: String,
        name: TextEdit,
    },
    /// The user's wish for the new version, none if empty.
    Regenerate(TextEdit),
    /// AI is off, but one can still want this summary. With the wish for it, see `State::summarize`.
    Anyway(Option<String>),
    Correct(passage::Correcting),
    /// What still has a removed passage. `own`: versions with text of the user go as well.
    /// `at`: where it was asked for, else at its button.
    Leftovers {
        own: bool,
        at: Option<[f32; 4]>,
    },
    /// One value of a suggestion.
    Step(steps::Editing),
    Mail(steps::Mail),
    /// Details behind the date.
    Info,
    People,
}

/// The summary the AI is writing right now.
pub struct Live {
    pub id: String,
    pub run: Run,
    text: Option<TextEdit>,
}

impl Open {
    pub fn save_soon(&mut self, tx: &mut Tx) {
        self.save_at = Some(tx.clock() + SAVE_SECONDS);
        tx.wake_at(tx.clock() + SAVE_SECONDS);
    }

    pub fn new(id: String, target: Option<i64>, title: &str) -> Self {
        static VISITS: AtomicU64 = AtomicU64::new(0);
        let edits = VISITS.fetch_add(1, Ordering::Relaxed) << 32;
        Open {
            page: id.clone(),
            id,
            notes: false,
            wanted: None,
            wrote: false,
            written: None,
            target,
            seek: None,
            lit: None,
            slides: false,
            briefed: false,
            marked: None,
            title_hidden: false,
            transcript: None,
            rows: Vec::new(),
            recorded: None,
            selected: None,
            leftovers: None,
            no_ai: false,
            steps: steps::Steps::new(edits),
            find: None,
            people: Vec::new(),
            title: TextEdit::new(title),
            doc: summary::load(""),
            ai: HashSet::new(),
            summary: None,
            title_changed: false,
            doc_changed: false,
            save_at: None,
            edits,
            hover: None,
            overlay: None,
            choices: Vec::new(),
            fresh_version: false,
            loaded: false,
            event: None,
            talk: None,
            draft: TextEdit::new(""),
            offers: Default::default(),
        }
    }

    #[cfg(test)]
    pub fn speaker_anchor(&self, person: bool) -> String {
        let line = self.lines().iter().find(|l| l.key != db::ME).unwrap();
        if person { format!("person-{}", line.key) } else { format!("speaker-{}", line.seq) }
    }

    /// Something is highlighted in this line of the text.
    #[cfg(test)]
    pub fn is_lit(&self, line: &str) -> bool {
        let at = summary::line_in(&self.doc, line);
        at.is_some_and(|at| self.lit.as_ref().is_some_and(|(r, _)| at.start <= r[0].start && r[0].end <= at.end))
    }

    pub fn lines(&self) -> &[Segment] {
        self.transcript.as_ref().and_then(|t| t.as_ref().ok()).map_or(&[], |t| &t.lines)
    }

    pub fn title(&self) -> String {
        self.title.text.clone()
    }

    pub fn is_blank(&self) -> bool {
        summary::is_blank(&self.doc)
    }

    /// Shows a line of the text, with `marks` in it.
    pub fn show_line(&mut self, line: &str, marks: impl Fn(&str) -> Vec<Range<usize>>, tx: &mut Tx) {
        // Written anew since then.
        let Some(at) = summary::line_in(&self.doc, line) else { return };
        let moved = |r: Range<usize>| at.start + r.start..at.start + r.end;
        let until = tx.clock() + MARK_SECONDS;
        self.lit = Some((marks(&self.doc.text[at.clone()]).into_iter().map(moved).collect(), until));
        tx.wake_at(until);
        tx.instant();
        tx.scroll_center_highlight_in_instant(page_key(&self.page), DOC, LIT);
    }

    /// There is no summary to read yet.
    pub fn unsummarized(&self) -> bool {
        if self.notes {
            let html = self.summary.as_ref().and_then(|s| s.as_ref().ok()?.html.as_deref());
            summary::plain(html.unwrap_or_default()).trim().is_empty()
        } else {
            self.is_blank()
        }
    }

    /// The notes on disk have arrived. What was written here before goes below them.
    fn take_in(&mut self, html: &str) {
        if std::mem::replace(&mut self.loaded, true) || !self.doc_changed || summary::plain(html).trim().is_empty() {
            return;
        }
        let both = summary::text_of(html).to_owned() + &summary::to_html(&self.doc, &self.ai);
        self.ai.extend(summary::ai_lines(html));
        self.rewrite(&both, true);
    }

    /// The same text with more around it. `above`: what is there now comes last and keeps the cursor.
    fn rewrite(&mut self, html: &str, above: bool) {
        let mut doc = summary::load(html);
        if doc.to_html() == self.doc.to_html() {
            return;
        }
        let old = &self.doc;
        let shift = if above { doc.text.len().saturating_sub(old.text.len()) } else { 0 };
        doc.set_selection(old.anchor + shift, old.focus + shift);
        doc.focused = old.focused;
        self.ai.extend(summary::ai_lines(html));
        (self.doc, self.doc_changed) = (doc, true);
        (self.overlay, self.hover) = (None, None);
    }

    /// The first line of the transcript in this second.
    pub fn line_at(&self, second: i64) -> Option<i64> {
        self.lines().iter().find(|l| l.start_ms.max(0) / 1000 == second).map(|l| l.seq)
    }
}

impl State {
    /// Opens a meeting, with `target` right at a transcript line.
    pub fn open(&mut self, id: String, target: Option<i64>, tx: &mut Tx) {
        tx.instant();
        self.save_template();
        self.settings = None;
        self.transcript_open |= target.is_some();
        if let Some(open) = self.open.as_mut().filter(|o| o.id == id) {
            open.target = target;
            return self.reveal(tx);
        }
        // A chat above the list goes with the list.
        self.chat.talk.take_if(|t| self.open.is_none() && !t.full);
        self.close();
        let mut open = match self.meetings.iter().find(|m| m.id == id) {
            Some(m) => Open::new(id, target, &m.title),
            None => Open { notes: true, title: record::title(self, &id), ..Open::new(id, target, "") },
        };
        open.slides = false;
        open.event = self.event_of(&open.id).cloned().map(Box::new);
        self.open = Some(open);
        self.want_briefing();
        self.load_transcript(tx);
        self.reload();
        self.load_choices();
        self.load_steps();
    }

    /// Leaves the open meeting; unsaved changes are sent off first.
    pub fn close(&mut self) {
        self.stop_listening();
        self.keep_early();
        self.take_title();
        self.save();
        self.dismiss();
        self.open = None;
    }

    /// Jumps to the requested line once the transcript is loaded.
    fn reveal(&mut self, tx: &mut Tx) {
        if let Some(open) = &mut self.open
            && open.transcript.is_some()
            && let Some(seq) = open.target.take()
        {
            let until = tx.clock() + MARK_SECONDS;
            open.marked = Some((seq, until));
            tx.wake_at(until);
            tx.scroll_center_in_instant(transcript_key(&open.page), line_key(seq));
            if open.talk.as_ref().is_some_and(|t| t.shown) {
                // Without a column of its own, the lower half may be below the chat.
                tx.scroll_key_to(line_key(seq), 0.0);
            }
        }
    }

    /// Ticks a task or takes the tick off, whether its meeting is open or not. That is no change to the text, so the
    /// summary does not count as edited.
    pub fn tick_task(&mut self, id: &str, key: TaskKey, done: bool, tx: &mut Tx) {
        if let Some(open) = self.open.as_mut().filter(|o| o.id == id && !o.notes) {
            summary::tick(&mut open.doc, key, done);
            // Goes along with the text that is about to be saved.
            if open.doc_changed {
                return self.doc_edited(tx);
            }
            open.edits += 1;
        }
        let place = Place::Summary(id.to_owned());
        let unsaved = self.unsaved.value(&place).cloned().flatten();
        if let Some(html) = unsaved.and_then(|html| summary::tick_html(&html, key, done)) {
            self.keep(place, Some(html));
            return self.reload();
        }
        let id = id.to_owned();
        self.change(move |conn| db::tick(conn, &id, key, done), |_, (), _| {});
    }

    pub fn transcript_loaded(&mut self, id: &str, transcript: Answer<Transcript>, tx: &mut Tx) {
        let Some(open) = self.open.as_mut().filter(|o| o.id == id) else { return };
        open.people.clear();
        for line in transcript.iter().flat_map(|t| &t.lines) {
            if !open.people.iter().any(|(key, _)| *key == line.key) {
                open.people.push((line.key.clone(), line.speaker.clone()));
            }
        }
        open.transcript = Some(transcript);
        self.show_moments();
        self.load_offers();
        self.find_again();
        self.arrive(false, tx);
        self.reveal(tx);
    }

    /// Reloads the titles and, if one is open, the summary.
    pub fn reload(&self) {
        let Some(back) = &self.back else { return };
        let open = self.open.as_ref().map(|o| (o.id.clone(), o.edits, o.event.as_ref().map(|u| u.event.clone())));
        let app = back.app.clone();
        let changes = self.unsaved.count();
        back.store.run(move |conn| {
            let library = filing::library(conn).ok();
            let loose = live::loose_notes(conn).ok();
            let unasked = first::count(conn).unwrap_or_default();
            let loaded = open.map(|(id, edits, event)| {
                // Without a meeting there is no summary to speak of.
                let summary = match db::title(conn, &id) {
                    Ok(None) => None,
                    _ => Some(db::summary(conn, &id).map_err(|e| e.to_string())),
                };
                let leftovers = trash::leftovers(conn, &id).ok().flatten();
                let off = gate::is_page_off(conn, &id, event.as_ref()).unwrap_or(true);
                (summary, live::notes(conn, &id).map_err(|e| e.to_string()), id, edits, leftovers, off)
            });
            app.update(move |s, tx| {
                s.unasked = unasked;
                if let Some(loose) = loose {
                    s.unsaved.read(changes);
                    s.set_loose(loose, tx);
                }
                if let Some(library) = library {
                    s.set_library(library);
                }
                s.stay_on_top(tx);
                if let Some((summary, notes, id, edits, leftovers, off)) = loaded {
                    if let Some(open) = s.open.as_mut().filter(|o| o.id == id) {
                        (open.leftovers, open.no_ai) = (leftovers, off);
                    }
                    s.loaded(&id, edits, summary, notes, tx);
                }
            });
        });
    }

    fn loaded(
        &mut self,
        id: &str,
        edits: u64,
        mut summary: Option<Answer<db::Summary>>,
        notes: Answer<Option<live::Notes>>,
        tx: &mut Tx,
    ) {
        let title = self.meetings.iter().find(|m| m.id == id).map(|m| m.title.clone());
        // What could not be written yet counts, not what the database has.
        let unsaved = |place| self.unsaved.value(&place).cloned().flatten();
        let title = unsaved(Place::Title(id.to_owned())).filter(|t| !t.trim().is_empty()).or(title);
        if let Some(Ok(summary)) = &mut summary {
            // The request may not have reached the AI yet.
            if self.asked.contains(id) {
                (summary.pending, summary.error) = (true, None);
            }
        }
        if let (Some(Ok(summary)), Some(html)) = (&mut summary, unsaved(Place::Summary(id.to_owned()))) {
            (summary.html, summary.edited) = (Some(html), true);
        }
        let mut notes = match notes {
            Ok(notes) => notes,
            Err(e) => return self.failed(format!("Your notes can’t be loaded: {e}"), tx),
        };
        if let Some(html) = unsaved(Place::Notes(id.to_owned())) {
            let old = notes.take();
            let (original, title, prep) = old.map_or((None, None, None), |n| (n.original, n.title, n.prep));
            notes = Some(live::Notes { html, original, title, prep, changed: true });
        }
        // Until the first pass of the import, a meeting that just ended is not in the list.
        let title = title.or(notes.as_ref().and_then(|n| n.title.clone())).or_else(|| self.record.title(id));
        let Some(open) = self.open.as_mut().filter(|o| o.id == id) else { return };
        if open.edits != edits {
            return self.reload();
        }
        if let Some(title) = title.filter(|t| *t != open.title.text && !open.title_changed) {
            open.title = TextEdit::new(&title);
        }
        open.summary = summary;
        open.written = notes;
        let early = !open.loaded && open.doc_changed;
        open.take_in(&open.written.as_ref().map(|n| n.html.clone()).unwrap_or_default());
        if !open.doc_changed {
            let text = match &open.summary {
                Some(Ok(s)) => s.html.as_deref().unwrap_or_default(),
                _ => "",
            };
            let own = open.written.as_ref().map_or("", |n| &n.html);
            let ready = !summary::plain(text).trim().is_empty();
            let noted = !summary::plain(own).trim().is_empty();
            let show_notes = open.wanted.unwrap_or(open.summary.is_none() || noted && (!ready || open.wrote));
            if show_notes != open.notes {
                open.notes = show_notes;
                // The cursor was in the other text.
                tx.instant();
                if open.doc.focused {
                    tx.blur();
                }
            }
            let html = if show_notes { own } else { text };
            // Leave unchanged text alone: otherwise cursor and undo history would be gone.
            if summary::text_of(html) != open.doc.to_html() {
                (open.doc, open.ai) = (summary::load(html), summary::ai_lines(html));
                (open.overlay, open.hover, open.lit) = (None, None, None);
            }
        }
        if early {
            self.edited(tx);
        }
        self.show_moments();
        self.arrive(true, tx);
    }

    /// The page goes before its notes were loaded: what was written on it is added to them on disk.
    // ponytail: if this one write fails, the user is told but the text is gone. A page is loaded within milliseconds.
    pub fn keep_early(&mut self) {
        let Some(open) = self.open.as_mut().filter(|o| !o.loaded && o.notes && o.doc_changed) else { return };
        let (id, new) = (open.id.clone(), summary::to_html(&open.doc, &open.ai));
        // If the page stays after all, it all comes back from there, and nothing read before that counts.
        (open.doc, open.doc_changed) = (TextEdit::new(""), false);
        open.edits += 1;
        let place = Place::Notes(id.clone());
        let below = move |old: &str| summary::text_of(old).to_owned() + &new;
        if let Some(old) = self.unsaved.value(&place).cloned().flatten() {
            self.keep(place, Some(below(&old)));
        } else if let Some(back) = &self.back {
            self.unsaved.outdates(&id);
            let app = back.app.clone();
            back.store.run(move |conn| {
                let old = live::notes(conn, &id).map(|n| n.map(|n| n.html).unwrap_or_default());
                if let Err(e) = old.and_then(|old| live::save_notes(conn, &id, &below(&old))) {
                    let e = format!("Your notes can’t be saved: {e}");
                    app.update(move |s: &mut State, tx: &mut Tx| s.failed(e, tx));
                }
            });
        }
        self.plan_notes();
        self.reload();
    }

    /// Puts the notes for the event above those of the recording on the open page already, as `live::assign` does
    /// on disk: whatever is written next replaces the text there. Call `save` first. A page that is not loaded, or for
    /// which one of the two is not known for sure, gets all of it from the disk.
    pub fn join_notes(&mut self, notes: &str, recording: &str) {
        let of = |o: &Open| o.notes && (o.id == notes || o.id == recording);
        let text = |id: &str| {
            let open = self.open.as_ref().filter(|o| o.id == id && o.notes && o.loaded);
            if let Some(open) = open.filter(|o| !o.is_blank()) {
                return Some(summary::to_html(&open.doc, &open.ai));
            }
            if let Some(html) = self.unsaved.value(&Place::Notes(id.to_owned())) {
                return Some(html.clone().unwrap_or_default());
            }
            let loose = self.record.loose.iter().find(|l| l.id == id).map(|l| l.html.clone());
            let written = || Some(open?.written.as_ref()?.html.clone());
            // Those of a meeting are not in the list.
            let known = !self.unsaved.is_behind(id) && (open.is_some() || !self.meetings.iter().any(|m| m.id == id));
            known.then(|| loose.or_else(written).unwrap_or_default())
        };
        let both = text(notes).zip(text(recording));
        let Some(open) = self.open.as_mut().filter(|o| of(o)) else { return };
        // What is being loaded is from before.
        open.edits += 1;
        if !open.loaded {
            return;
        }
        let Some((above, below)) = both else {
            let focused = open.doc.focused;
            (open.doc, open.doc_changed, open.loaded) = (TextEdit::new(""), false, false);
            open.doc.focused = focused;
            return;
        };
        let blank = |html: &str| summary::plain(html).trim().is_empty();
        if blank(&above) {
            return;
        }
        let html = if blank(&below) { above.clone() } else { summary::text_of(&above).to_owned() + &below };
        open.ai.extend(summary::ai_lines(&above));
        open.rewrite(&html, open.id == recording);
    }

    pub fn doc_edited(&mut self, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        open.doc_changed = true;
        (open.overlay, open.hover, open.lit) = (None, None, None);
        open.wrote |= open.notes && !self.record.is_open(&open.id);
        if let Some(live) = self.live.as_ref().filter(|l| l.id == open.id && !open.notes) {
            live.run.touched.store(true, Ordering::SeqCst);
        }
        if open.notes {
            self.show_moments();
        }
        self.edited(tx);
    }

    fn edited(&mut self, tx: &mut Tx) {
        if let Some(open) = &mut self.open {
            // Nothing that arrives first is behind, as what was typed until then is added to it.
            open.edits += u64::from(open.loaded);
            open.save_soon(tx);
        }
    }

    /// Sends unsaved changes to the writer.
    pub fn save(&mut self) {
        self.save_steps();
        let Some(open) = &mut self.open else { return };
        open.save_at = None;
        let title = std::mem::take(&mut open.title_changed).then(|| open.title.text.clone());
        // Until all is loaded, it would replace what it does not know, see `take_in`.
        let html =
            (open.loaded && std::mem::take(&mut open.doc_changed)).then(|| summary::to_html(&open.doc, &open.ai));
        if title.is_none() && html.is_none() {
            return;
        }
        // Whatever is still being loaded does not know this change.
        open.edits += 1;
        let id = open.id.clone();
        if html.is_some() && open.notes {
            self.keep(Place::Notes(id.clone()), html);
            self.plan_notes();
            // Whether the summary knows them, and the list of notes without a meeting.
            self.reload();
        } else if html.is_some() {
            if let (Some(Ok(summary)), Some(html)) = (&mut open.summary, &html) {
                summary.edited |= !summary::only_ticks_differ(summary.html.as_deref().unwrap_or_default(), html);
            }
            self.keep(Place::Summary(id.clone()), html);
        }
        if title.is_some() {
            self.keep(Place::Title(id), title);
            self.plan_notes();
            self.reload();
        }
    }

    /// Runs every frame. `true`: something changed.
    pub fn tick(&mut self, now: f64) -> bool {
        let Some(open) = &mut self.open else { return false };
        let faded = open.marked.is_some_and(|(_, until)| now >= until);
        if faded {
            open.marked = None;
        }
        let faded = open.lit.take_if(|(_, until)| now >= *until).is_some() || faded;
        if open.save_at.is_some_and(|at| now >= at) {
            self.save();
        }
        faded
    }

    pub fn progress(&mut self, id: &str, progress: Progress) {
        match progress {
            Progress::Started(run) => self.live = Some(Live { id: id.to_owned(), run, text: None }),
            Progress::Text(text) => {
                if let Some(live) = self.live.as_mut().filter(|l| l.id == id) {
                    live.text = Some(text);
                }
            }
            Progress::Trouble(outage) => self.trouble(id, outage),
            Progress::Done => {
                self.tried();
                self.asked.remove(id);
                let touched = self.live.take().is_some_and(|l| l.run.touched.load(Ordering::SeqCst));
                if let Some(open) = self.open.as_mut().filter(|o| o.id == id) {
                    open.fresh_version = touched;
                }
                if let Some(own) = self.cleaning.remove(id) {
                    return self.clean(id.to_owned(), own, false);
                }
                self.reload();
            }
        }
    }

    /// Stops the AI if it is writing about one of these.
    pub fn cancel_summary(&mut self, ids: &[String]) {
        self.asked.retain(|id| !ids.contains(id));
        if let Some(live) = self.live.as_ref().filter(|l| ids.contains(&l.id)) {
            live.run.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Summarizes again; an edited version only after asking. `confirmed`: another attempt at what was asked for.
    pub fn regenerate(&mut self, confirmed: bool, tx: &mut Tx) {
        if confirmed {
            return self.summarize(None, tx);
        }
        let edited = |o: &Open| matches!(&o.summary, Some(Ok(s)) if s.edited) && !o.unsummarized();
        match self.open.as_ref().is_some_and(edited) {
            true => self.wish(false, tx),
            false => self.summarize(Some(String::new()), tx),
        }
    }

    /// Asks what should be different about the summary. `again`: beginning with the wish of the version on the page.
    pub fn wish(&mut self, again: bool, tx: &mut Tx) {
        if !self.can_wish() {
            return;
        }
        let before = match self.open.as_ref().map(|o| &o.summary) {
            Some(Some(Ok(s))) if again => s.wish.as_deref().unwrap_or_default(),
            _ => "",
        };
        let mut wish = TextEdit::new(before);
        wish.set_selection(0, wish.text.len());
        self.save();
        self.show(Overlay::Regenerate(wish), tx);
        tx.focus_when_shown(WISH_FIELD, false);
    }

    /// There is a summary to make again, and nothing is on its way.
    pub fn can_wish(&self) -> bool {
        self.open.as_ref().is_some_and(|o| {
            matches!(&o.summary, Some(Ok(s)) if s.worthwhile && !s.pending)
                && !is_live(self, o)
                && !o.unsummarized()
                && !self.asked.contains(&o.id)
        })
    }

    fn wished(&mut self, tx: &mut Tx) {
        let Some(Overlay::Regenerate(wish)) = self.open.as_ref().and_then(|o| o.overlay.as_ref()) else { return };
        let wish = wish.text.clone();
        tx.instant();
        self.summarize(Some(wish), tx);
    }

    /// `wish`: what should be different about the new version. Empty: nothing; `None`: the same as the last time.
    pub fn summarize(&mut self, wish: Option<String>, tx: &mut Tx) {
        // One run is enough, however often the key is pressed.
        if self.open.as_ref().is_none_or(|o| is_live(self, o) || self.asked.contains(&o.id)) {
            return;
        }
        self.save();
        let Some(open) = &mut self.open else { return };
        if self.meetings.iter().any(|m| m.id == open.id && m.no_ai) {
            tx.instant();
            open.overlay = Some(Overlay::Anyway(wish));
            return self.reload();
        }
        self.request_summary(false, wish);
    }

    /// `confirmed`: although AI is off for the meeting. Holds for this one summary.
    fn request_summary(&mut self, confirmed: bool, wish: Option<String>) {
        let (Some(open), Some(back)) = (&mut self.open, &self.back) else { return };
        open.overlay = None;
        if let Some(Ok(summary)) = &mut open.summary {
            (summary.pending, summary.error) = (true, None);
        }
        // The new version is what counts now.
        (open.wanted, open.wrote) = (None, false);
        // Not before the user's text is written, or the new version would not know that it replaces it.
        let (id, wanted) = (open.id.clone(), back.wanted.clone());
        self.asked.insert(id.clone());
        self.write_then(Place::Summary(id.clone()), move |conn| {
            if let Some(wish) = wish {
                db::ask(conn, &id, &wish)?;
            }
            Ok(wanted.send(Wanted { id, confirmed })?)
        });
    }

    /// Brings the other version to the front.
    pub fn swap(&mut self) {
        self.save();
        let Some(open) = &mut self.open else { return };
        let id = open.id.clone();
        if open.notes {
            self.write_then(Place::Notes(id.clone()), move |conn| live::swap_notes(conn, &id));
            return self.reload();
        }
        open.fresh_version = false;
        self.write_then(Place::Summary(id.clone()), move |conn| db::swap_summary(conn, &id));
        self.reload();
    }

    fn show_current(&mut self) {
        self.save();
        let Some(id) = self.open.as_ref().map(|o| o.id.clone()) else { return };
        self.write_then(Place::Summary(id.clone()), move |conn| db::show_current(conn, &id));
        self.reload();
    }

    /// Changes between the summary and the user's notes.
    pub fn toggle_notes(&mut self, tx: &mut Tx) {
        self.save();
        let Some(open) = self.open.as_mut().filter(|o| o.summary.is_some()) else { return };
        // The page only changes together with its text, once that is loaded.
        (open.wanted, open.wrote) = (Some(!open.notes), false);
        tx.scroll_to_y(page_key(&open.page), 0.0);
        self.reload();
    }

    /// Shows the references of the line at `byte`.
    fn show_sources(&mut self, byte: usize, rect: [f32; 4], tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let mut found = summary::sources_at(&open.doc, byte);
        // Only a merged line has several symbols; then the nearest one counts.
        found.sort_by_key(|(range, _)| range.start.abs_diff(byte));
        if let Some((id, source)) = found.iter().find_map(|(_, id)| Some((id, Source::parse(id)?))) {
            let changed = !summary::is_ai(&open.doc, byte, &open.ai);
            tx.instant();
            let (id, writing) = (id.clone(), open.doc.focused);
            open.overlay = Some(Overlay::Sources { rect, id, source, changed, writing });
        }
    }

    fn rename(&mut self, anchor: String, key: String, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let Some((_, name)) = open.people.iter().find(|(k, _)| *k == key) else { return };
        let mut name = TextEdit::new(name);
        name.set_selection(0, name.text.len());
        tx.instant();
        tx.focus_when_shown(NAME_FIELD, false);
        open.overlay = Some(Overlay::Rename { anchor, key, name });
    }

    pub fn show(&mut self, overlay: Overlay, tx: &mut Tx) {
        tx.instant();
        self.dismiss();
        if let Some(open) = &mut self.open {
            open.overlay = Some(overlay);
        }
    }

    fn renamed(&mut self, tx: &mut Tx) {
        let (Some(open), Some(back)) = (&mut self.open, &self.back) else { return };
        let Some(Overlay::Rename { key, name, anchor }) = open.overlay.take() else { return };
        // Often another name follows.
        open.overlay = (anchor == manage::PEOPLE_KEY).then_some(Overlay::People);
        tx.instant();
        let (id, name, app) = (open.id.clone(), name.text.clone(), back.app.clone());
        back.store.run(move |conn| {
            let error = db::rename_speaker(conn, &id, &key, &name).err().map(|e| e.to_string());
            app.update(move |s, tx| {
                if let Some(e) = error {
                    s.failed(e, tx);
                }
                s.load_transcript(tx);
            });
        });
    }

    fn toggle_transcript(&mut self, tx: &mut Tx) {
        tx.instant();
        if let Some(why) = self.why_no_transcript() {
            return self.hint(why, tx);
        }
        let Some(open) = &mut self.open else { return };
        // The chat gives its place to the transcript.
        // Next to a large chat there is no transcript, next to a floating one there is.
        let large = open.talk.as_mut().filter(|t| t.shown && t.full);
        self.transcript_open = large.is_some() || !self.transcript_open;
        if let Some(talk) = large {
            talk.full = false;
        }
        if !self.transcript_open {
            self.close_find(tx);
        }
    }
}

pub fn close_overlay(s: &mut State, tx: &mut Tx) {
    tx.instant();
    if let Some(open) = &mut s.open {
        open.overlay = None;
    }
}

/// Keys of the page, also while writing in the text.
pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // Before there is a meeting, there are no details, people or summary.
    // A large chat covers them.
    let meeting = s.open.as_ref().is_some_and(|o| s.meetings.iter().any(|m| m.id == o.id));
    if (!meeting || s.full_talk().is_some()) && ['i', 'p', 'r', 'e'].into_iter().any(|c| ev.is_command(c)) {
        if s.full_talk().is_none() {
            s.hint(manage::AFTERWARDS, tx);
        }
        return true;
    }
    if find::on_key(s, ev, tx) {
    } else if ev.is_command('a') && ev.mods.shift {
        if s.open_steps() == 0 {
            s.hint("There are no next steps here", tx);
        }
        s.go_to_steps(tx);
    } else if ev.is_command('i') && ev.mods.shift {
        s.show(Overlay::Info, tx);
    } else if ev.is_command('p') && ev.mods.shift {
        s.show(Overlay::People, tx);
    } else if ev.is_command('t') {
        s.toggle_transcript(tx);
    } else if ev.is_command('m') && ev.mods.shift {
        s.toggle_notes(tx);
    } else if ev.is_command('r') {
        s.regenerate(false, tx);
    } else if ev.is_command('e') {
        // References of the line the cursor is in.
        let Some((byte, at)) = s.open.as_ref().map(|o| (o.doc.range().1, moment::at(&o.doc, o.doc.range().1))) else {
            return true;
        };
        if let Some(at) = at {
            s.go_to_moment(at, tx);
            return true;
        }
        tx.text_line(DOC, byte, move |s: &mut State, line, tx| {
            if let Some(line) = line {
                s.show_sources(byte, line.rect, tx);
            }
        });
    } else {
        return false;
    }
    true
}

fn doc_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if manage::on_key(s, ev, tx)
        || record::on_key(s, ev, tx)
        || moment::on_key(s, ev, tx)
        || copy::on_key(s, ev, tx)
        || chat::on_key(s, ev, tx)
        || on_key(s, ev, tx)
    {
        return true;
    }
    let Some(open) = &mut s.open else { return false };
    if summary::before_key(&mut open.doc, &mut open.ai, ev) {
        s.doc_edited(tx);
        return true;
    }
    false
}

pub fn page_key(id: &str) -> String {
    format!("meeting-{id}")
}

pub fn transcript_key(id: &str) -> String {
    format!("transcript-{id}")
}

pub fn line_key(seq: i64) -> String {
    format!("line-{seq}")
}

/// Any narrower and the transcript column does not fit next to the summary; it then replaces it.
const SPLIT_MIN: f32 = 700.0;

/// `width` and `height` are those of the content card.
pub fn view(s: &State, open: &Open, k: &Rc<Kit>, (width, height): (f32, f32), glass: bool, layer: &mut Vec<El>) -> El {
    // Missing while it is recorded and for notes whose recording came to nothing.
    let m = s.meetings.iter().find(|m| m.id == open.id);
    if let (Some(overlay), Some(m)) = (&open.overlay, m) {
        overlay_view(s, open, m, overlay, k, glass, layer);
    }
    let panel = || s.floating_talk().map(|talk| chat::panel(s, talk, height, 40.0, glass, k));
    let beside = if s.shows_transcript() && width >= SPLIT_MIN { (width * 0.42).clamp(300.0, 440.0) } else { 0.0 };
    let axis = Axis::text(width - beside, height);
    let ask = || {
        if s.is_silent() {
            return chat::docked(gate::instead_of_chat(s, k), None, axis, k);
        }
        let field = chat::field(s, prep::ask_hint(open), k);
        chat::docked(field, chat::quick(s, k), axis, k)
    };
    // The field for questions has its own space below the text.
    let above = |main: El| {
        let main = col().key("text").w_full().grow(1.0).min_h(0.0).child(main).children(panel());
        col().w_full().h_full().child(main).child(ask())
    };
    s.beside.set(width >= SPLIT_MIN);
    let split = (s.shows_transcript() && width >= SPLIT_MIN).then(|| (width * 0.42).clamp(300.0, 440.0));
    let page_width = width - split.unwrap_or(0.0);
    // So that a chat above the page never hides its end for good.
    let covered = s.floating_talk().map_or(0.0, |_| chat::panel_height(height));
    let below = 64.0 + covered;
    let main = scroller(page_key(&open.page), summary_page(s, open, m, page_width, k).pb(below));
    let main = k.scroll_bar(main.scroll_margin(covered + 28.0));
    if !s.shows_transcript() {
        return above(main).key("page");
    }
    let column = |width: Option<f32>| {
        let head = find::head(s, open, width.is_some(), k);
        // During the recording it moves along, as long as nobody has scrolled up or jumped to a passage.
        let finding = open.find.as_ref().is_some_and(find::Find::has_hits);
        let follow = s.record.is_open(&open.id) && open.marked.is_none() && !finding;
        let list =
            scroller(transcript_key(&open.page), transcript(s, open, k).pb(if split.is_none() { below } else { 64.0 }));
        let list = k.scroll_bar(list.scroll(rune::ScrollSpec { stick_bottom: follow }));
        // The people show the one about a voice themselves.
        let turn = m.is_none_or(|m| s.turn_of(m, open) == Some(manage::Offer::Name));
        let offer = names::offer(open, k).filter(|_| turn && !matches!(open.overlay, Some(Overlay::People)));
        let offer = offer.map(|o| o.key("offer").pl(40.0).pr(34.0).pb(8.0));
        let column = col()
            .key("transcript")
            .h_full()
            .child(head)
            .children(offer)
            .child(col().key("lines").w_full().grow(1.0).min_h(0.0).child(list));
        match width {
            Some(w) => row()
                .w(w)
                .h_full()
                .child(row().w(1.0).h_full().fill(k.c.border_muted))
                .child(column.grow(1.0).min_w(0.0)),
            None => column.w_full(),
        }
    };
    let Some(split) = split else { return above(column(None)).key("page") };
    row()
        .key("page")
        .w_full()
        .h_full()
        .child(col().grow(1.0).min_w(0.0).h_full().child(above(main)))
        .child(column(Some(split)))
}

pub fn toolbar(s: &State, width: f32, k: &Kit) -> El {
    let Some(open) = &s.open else { return row() };
    let button = |icon: &'static Icon, help: &str, key: &str| {
        IconButton::new(icon)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Large)
            .help(help.to_owned())
            .build(k)
            .key(key.to_owned())
    };
    let mut bar = row().gap(2.0).center_y().motion(QUICK).preserve_focus_on_press(true);
    // Without the room they go together, rather than being cut off.
    if open.doc.focused && width >= FORMAT_MIN {
        let block = open.doc.current_block();
        let format = |icon, help, key, on: bool, act: fn(&mut TextEdit)| {
            let color = if on { k.c.text_accent } else { k.c.icon_muted };
            row()
                .key(key)
                .size(28.0, 28.0)
                .radius(8.0)
                .center()
                .role("button")
                .label(help)
                .checked(on)
                .child(rune::icon(icon, 16.0).color(color))
                // If the bar took focus from the text, it would vanish before the button is released.
                .focusable(false)
                .preserve_focus_on_press(true)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    if let Some(open) = &mut s.open {
                        act(&mut open.doc);
                    }
                    s.doc_edited(tx);
                })
        };
        bar = bar
            .child(k.interactive(format(&HEADING, "Heading", "format-h", matches!(block, Block::Heading(_)), |d| {
                d.toggle_block(Block::Heading(3))
            })))
            .child(k.interactive(format(&LIST, "List", "format-list", matches!(block, Block::Bullet(_)), |d| {
                d.toggle_block(Block::Bullet(0))
            })))
            .child(k.interactive(format(&BOLD, "Bold", "format-bold", open.doc.has_mark(&Mark::Bold), |d| {
                d.toggle_mark(Mark::Bold)
            })))
            // On the empty page of an event of another day, nothing follows.
            .children(
                (!open.is_blank() || open.event.as_ref().is_none_or(|u| u.day.is_none()))
                    .then(|| el().size(1.0, 16.0).mx(6.0).fill(k.c.border_base)),
            );
    }
    if !open.is_blank() {
        bar = bar.child(copy::button(s, copy::PAGE, None, k));
    }
    if let Some(Ok(summary)) = &open.summary {
        let notes = open.written.as_ref();
        if open.notes || notes.is_some_and(|n| !summary::plain(&n.html).trim().is_empty()) {
            let label = if open.notes { "Show summary  ⇧⌘M" } else { "Show my notes  ⇧⌘M" };
            bar = bar.child(
                IconButton::new(&NOTES)
                    .variant(IconButtonVariant::GhostMuted)
                    .control_size(ControlSize::Large)
                    .help(label)
                    .pressed(open.notes)
                    .build(k)
                    .key("notes-button")
                    .on_press(|s: &mut State, tx: &mut Tx| s.toggle_notes(tx)),
            );
        }
        let other = notes.and_then(|n| n.original.as_ref().filter(|o| **o != n.html));
        if if open.notes { other.is_some() } else { summary.has_previous } {
            let label = if open.notes { "Show other version" } else { summary.other_label() };
            bar = bar.child(button(&SWAP, label, "other").on_press(|s: &mut State, _: &mut Tx| s.swap()));
        }
        if s.can_wish() {
            bar = bar.child(
                button(&glyphs::SPARKLE, "Summarize again  ⌘R", AGAIN)
                    .on_press(|s: &mut State, tx: &mut Tx| s.regenerate(false, tx)),
            );
        }
    }
    let on = s.transcript_open;
    let label = if on { "Hide transcript  ⌘T" } else { "Show transcript  ⌘T" };
    let transcript = s.why_no_transcript().is_none().then(|| {
        IconButton::new(&TRANSCRIPT)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Large)
            .help(label)
            .pressed(on)
            .build(k)
            .key("transcript-button")
            .on_press(|s: &mut State, tx: &mut Tx| s.toggle_transcript(tx))
    });
    bar.children(transcript).child(manage::page_menu(&open.id, k))
}

/// The title for the toolbar while the heading is out of view.
pub fn toolbar_title(s: &State) -> Option<String> {
    s.open.as_ref().filter(|o| o.title_hidden).map(|o| o.title.text.clone())
}

fn is_live(s: &State, open: &Open) -> bool {
    s.live.as_ref().is_some_and(|l| l.id == open.id)
}

fn summary_page(s: &State, open: &Open, m: Option<&Meeting>, width: f32, k: &Rc<Kit>) -> El {
    let title = text_input(&open.title, TITLE)
        .key(TITLE_FIELD)
        .label("Title")
        .w_full()
        .color(k.c.text_base)
        .caret_color(k.c.text_accent)
        .placeholder(if m.is_some() { "Untitled" } else { "New meeting" }, k.c.text_faint)
        .on_edit_opt(|s: &mut State| s.open.as_mut().map(|o| &mut o.title))
        .on_input_change(|s: &mut State, tx: &mut Tx| {
            if let Some(open) = &mut s.open {
                open.title_changed = true;
                // One line, even if several were pasted.
                if open.title.text.contains('\n') {
                    open.title = TextEdit::new(open.title.text.replace('\n', " "));
                }
            }
            s.edited(tx);
        })
        .on_submit(|_: &mut State, tx: &mut Tx| tx.blur())
        .on_visible(|s: &mut State, visible, _: &mut Tx| {
            if let Some(open) = &mut s.open {
                open.title_hidden = !visible;
            }
        });
    // A field can’t end in "…", so the text to read lies above it until someone writes.
    let shown = (!open.title.focused && !open.title.text.is_empty()).then(|| {
        let shown = text(open.title.text.clone())
            .font(TITLE)
            .color(k.c.text_base)
            .wrap_anywhere()
            .max_lines(2)
            .inert()
            .a11y_hidden();
        shown.pin(Some(0.0), Some(0.0), Some(0.0), None)
    });
    let title = if shown.is_some() { title.color(Color::TRANSPARENT) } else { title };
    let title = el().w_full().child(rune::auto_grow(title, 1, 2)).children(shown);
    let mut page = col()
        .child(title)
        .child(match m {
            Some(m) => manage::meta(s, m, open, (width - 80.0).min(680.0), k),
            None => prep::meta(s, open, width - 80.0, k).unwrap_or_else(|| record::meta(s, open, k)),
        })
        .child(el().h(10.0));
    if let Some(notice) = unsaved::notice(s, k) {
        page = page.child(notice.mb(16.0));
    }
    page = page.children(prep::offer(s, open, m, k));
    if m.is_none() {
        page = page.children(prep::briefing(s, open, width - 80.0, k));
    }
    let live = s.live.as_ref().filter(|l| l.id == open.id);
    if open.notes && !matches!(open.summary, Some(Ok(_))) {
        let status = record::status(s, open, k).filter(|_| m.is_none()).map(|el| el.key("status"));
        let make = from_notes::offer(s, open, k).filter(|_| !prep::asks(s, open, m)).map(|el| el.mt(20.0));
        return page.children(status).child(editor(open, width, k)).children(make);
    }
    let summary = match &open.summary {
        None => return page,
        Some(Err(e)) => {
            let note = Callout::danger().title("The summary can’t be loaded").description(e.clone());
            return page.child(note.build(k));
        }
        Some(Ok(summary)) => summary,
    };
    let blank = open.unsummarized();
    let ask = first::question(s, k).filter(|_| asks_first(s, open) && !prep::asks(s, open, m)).map(|q| q.mb(16.0));
    let status = ask.or_else(|| status(open, summary, live.is_some(), blank, k)).map(|el| el.key("status"));
    match live.and_then(|l| l.text.as_ref()).filter(|_| !open.notes) {
        // As long as the user has written nothing, the AI's writing is visible. Progress is shown below it
        // so that nothing jumps at the end.
        Some(text) if blank => {
            page.child(doc_input(text, open, true, k).key("draft")).child(el().h(12.0)).children(status)
        }
        _ if blank && !open.notes && (live.is_some() || summary.pending) => page.children(status),
        _ => {
            let steps = if blank || open.notes { None } else { steps::section(s, open, k) };
            let wish = if blank || open.notes { None } else { wish_line(summary, k) };
            page.children(status).child(editor(open, width, k)).children(wish).children(steps)
        }
    }
}

/// The question before the first summaries stands on this page: otherwise it would say that there is no summary, as if
/// something were wrong. Not where there would be none anyway.
pub fn asks_first(s: &State, open: &Open) -> bool {
    let fits = match &open.summary {
        // Not read yet. What is below must not come and go.
        None => true,
        Some(Err(_)) => false,
        Some(Ok(summary)) => summary.worthwhile && !summary.pending && summary.error.is_none(),
    };
    let live = s.live.as_ref().is_some_and(|l| l.id == open.id);
    s.unasked > 0 && fits && open.unsummarized() && !open.notes && !live && !open.no_ai
}

/// Below a summary that came of a wish: which one, and what the AI could not do of it. A click changes it.
fn wish_line(summary: &db::Summary, k: &Kit) -> Option<El> {
    let said = format!("Summarized with “{}”.", summary.wish.as_ref()?);
    let line = text(said).font(k.ty.ui).color(k.c.text_muted).wrap();
    let line = k.interactive(line.key("wished").role("button").focusable(true)).help("Summarize again, but…");
    let line = line.on_press(|s: &mut State, tx: &mut Tx| s.wish(true, tx));
    let refused = summary.refused.as_ref().map(|r| text(r.clone()).font(k.ty.ui).color(k.c.text_muted).wrap());
    Some(col().w_full().pt(20.0).items_start().child(line).children(refused))
}

/// What is above the summary: progress, an error or an offer.
fn status(open: &Open, summary: &db::Summary, live: bool, blank: bool, k: &Kit) -> Option<El> {
    let line = |label: &str| {
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .pb(16.0)
            .min_h(28.0)
            .child(text(label.to_owned()).font(BODY).color(k.c.text_muted).wrap().shrink())
    };
    let button = |label: &str, key: &str| {
        Button::new(label)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .build(k)
            .key(key.to_owned())
    };
    let start =
        |label: &str| button(label, "start-summary").on_press(|s: &mut State, tx: &mut Tx| s.regenerate(true, tx));
    if live {
        let label = if blank { "Writing summary…" } else { "Writing new version…" };
        let label = text(label).font(BODY).color(k.c.text_muted);
        let cancel = Button::new("Cancel").variant(ButtonVariant::GhostMuted).build(k).key("cancel").on_press(
            |s: &mut State, _: &mut Tx| {
                if let Some(live) = &s.live {
                    live.run.cancel.store(true, Ordering::Relaxed);
                }
            },
        );
        let spinner = Spinner::new().size(14.0).color(k.c.text_muted).build(k);
        return Some(row().w_full().gap(10.0).center_y().pb(16.0).child(spinner).child(label).child(cancel));
    }
    if let (true, Some(e)) = (summary.pending, &summary.error) {
        let label = if blank { "There is no summary yet." } else { "The new version isn’t there yet." };
        let label =
            line(&format!("{label} Meety will try again by itself.")).pb(0.0).child(start("Try now")).key("not-yet");
        let why = text(e.clone()).font(k.ty.ui).color(k.c.text_muted).wrap().key("why");
        return Some(col().w_full().gap(4.0).pb(16.0).child(label).child(why));
    }
    if summary.pending {
        return Some(line(if blank { "The summary is up next." } else { "A new version is up next." }));
    }
    if open.fresh_version && summary.has_previous && summary.error.is_none() {
        let show = button("View", "view").on_press(|s: &mut State, _: &mut Tx| s.swap());
        return Some(line("A new version is ready. Your text is unchanged.").child(show));
    }
    if let Some(left) = open.leftovers.as_ref().filter(|_| !open.notes && summary.error.is_none()) {
        let (label, button) = passage::offer(left, open.no_ai, k);
        return Some(line(&label).child(button));
    }
    if open.notes && !blank && summary.error.is_none() {
        // Made without them, for example because they were written after the meeting.
        return match &open.written {
            Some(n) if n.changed && summary.worthwhile => {
                let again = button("Summarize again", "again-with-notes")
                    .on_press(|s: &mut State, tx: &mut Tx| s.regenerate(false, tx));
                Some(line("The summary doesn’t know your latest notes yet.").child(again))
            }
            _ if open.wrote => {
                let show = button("View", "view").on_press(|s: &mut State, tx: &mut Tx| s.toggle_notes(tx));
                Some(line("The summary is ready.").child(show))
            }
            _ => None,
        };
    }
    match &summary.error {
        Some(e) if e == ai::CANCELLED && blank => Some(line("Summary canceled.").child(start("Summarize"))),
        Some(e) if e == ai::CANCELLED => None,
        Some(e) => Some(
            col()
                .w_full()
                .gap(10.0)
                .pb(16.0)
                .items_start()
                .child(Callout::danger().title("Couldn’t summarize this meeting").description(e.clone()).build(k))
                .child(start("Try again")),
        ),
        None if blank && !summary.worthwhile => Some(line("Too little was said in this meeting to summarize it.")),
        None if blank && open.no_ai => {
            Some(line("Not sent to Claude, so there is no summary.").child(start("Summarize anyway…")))
        }
        None if blank => Some(line("No summary yet.").child(start("Summarize"))),
        None if summary.is_older() => {
            let show = button("Show current version", "show-current");
            Some(line("This is an earlier version.").child(show.on_press(|s: &mut State, _: &mut Tx| s.show_current())))
        }
        None => None,
    }
}

/// `width`: width of the card the reading column is centered in.
fn editor(open: &Open, width: f32, k: &Kit) -> El {
    let input = doc_input(&open.doc, open, false, k)
        .key(DOC)
        .placeholder(
            match open.notes {
                true if live::is_event(&open.id) => "Notes to prepare…",
                true => "Write notes…",
                false => "Your notes",
            },
            k.c.text_faint,
        )
        .return_inserts_newline(true)
        .line_home_end(true)
        .on_edit_opt(|s: &mut State| s.open.as_mut().map(|o| &mut o.doc))
        .on_input_change(|s: &mut State, tx: &mut Tx| s.doc_edited(tx))
        .on_key_preview(doc_key)
        // Cutting takes the references along, as it usually is for moving a line.
        .on_input_copy(|s: &mut State, cut, _: &mut Tx| {
            let doc = &s.open.as_ref().filter(|o| !cut && !o.doc.has_extra_carets())?.doc;
            let (start, end) = doc.range();
            Some(summary::copied(doc, start..end))
        })
        .on_input_paste(|s: &mut State, content, tx: &mut Tx| {
            let Some(open) = s.open.as_mut().filter(|_| content.has_own_pills()) else { return false };
            open.doc.paste_html_with_pills(&summary::pasted(content.html().unwrap_or_default()), content.text());
            s.doc_edited(tx);
            true
        })
        .on_pill_press(|s: &mut State, id, at, tx| {
            if let Some(at) = moment::parse(id) {
                s.go_to_moment(at, tx);
                return true;
            }
            if s.go_to_step_of(id, tx) {
                return true;
            }
            let is_todo = !id.starts_with('q');
            tx.text_offset_at(DOC, at.x, at.y, move |s: &mut State, byte, tx| {
                let Some(byte) = byte else { return };
                if !is_todo {
                    return s.show_sources(byte, [at.x - 8.0, at.y - 8.0, 16.0, 16.0], tx);
                }
                let Some(open) = &mut s.open else { return };
                if let Some(task) = summary::task_at(&open.doc, byte).filter(|_| !open.notes) {
                    let (id, writing) = (open.id.clone(), open.doc.focused);
                    s.tick_task(&id, task.key, !task.done, tx);
                    // While writing, the text has an undo of its own.
                    if !writing {
                        s.ticked(Tick { id, task: task.key, done: !task.done, text: task.text }, tx);
                    }
                    return;
                }
                summary::toggle_todo(&mut open.doc, byte);
                s.doc_edited(tx);
            });
            true
        });
    // Up to the edges of the card, so that the symbol appears across the full width of the line.
    let margin = 40.0 + ((width - 760.0) / 2.0).max(0.0);
    col()
        .key("text-area")
        .mx(-margin)
        .px(margin)
        .child(input)
        .on_pointer_move_local(|_: &mut State, at, tx: &mut Tx| {
            tx.text_offset_at(DOC, at.window_x, at.window_y, |s: &mut State, byte, _| {
                if let Some(open) = &mut s.open {
                    open.hover = byte;
                }
            });
        })
        .on_hover_change(|s: &mut State, inside, _: &mut Tx| {
            if let Some(open) = s.open.as_mut().filter(|_| !inside) {
                open.hover = None;
            }
        })
}

/// Text by the AI: subdued but easy to read, as it is most of what people read here.
fn ai_text(k: &Kit) -> Color {
    rune::hex(if k.dark { "#a3a3aa" } else { "#66666c" }).expect("valid color")
}

/// A symbol as an image, 22 by 16 points: only images take clicks inside text.
fn symbol(icon: &'static Icon, color: Color) -> Pixels {
    thread_local!(static DRAWN: RefCell<HashMap<(&'static str, [u8; 4]), Pixels>> = RefCell::default());
    let byte = |v: f32| (v * 255.0).round() as u8;
    let srgb = |v: f32| if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
    let [r, g, b] = [color.r, color.g, color.b].map(|v| byte(srgb(v)));
    let color = [r, g, b, byte(color.a)];
    let draw = || {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="22" height="16" viewBox="{} 0 22 16" fill="none">{}</svg>"#,
            // A checkbox is flush left above the text, a reference follows it with a little distance.
            if [BOX.name, BOX_DONE.name, moment::FLAG.name].contains(&icon.name) { 1 } else { -3 },
            icon.body
        );
        let options = rune_svg::SvgOptions { current_color: color, ..Default::default() };
        rune_svg::render_svg_rgba(svg.as_bytes(), 44, &options)
            .map_or_else(|_| Pixels::new(), |(w, h, _, rgba)| Pixels::from_rgba(w, h, rgba))
    };
    DRAWN.with_borrow_mut(|drawn| drawn.entry((icon.name, color)).or_insert_with(draw).clone())
}

/// The laid out text: the AI's lines in gray, the user's own in the text color. The reference symbol only
/// shows on the line under the pointer; it always keeps its space so that nothing jumps.
fn doc_input(doc: &TextEdit, open: &Open, read_only: bool, k: &Kit) -> El {
    let shown = open.overlay.as_ref().and_then(|o| match o {
        Overlay::Sources { id, .. } => Some(id.clone()),
        _ => None,
    });
    let near: Vec<String> = open
        .hover
        .into_iter()
        .filter(|_| !read_only)
        .flat_map(|byte| summary::sources_at(doc, byte))
        .map(|(_, id)| id)
        .chain(shown)
        .collect();
    let linked = if read_only { HashMap::new() } else { open.linked_tasks() };
    let (strong, accent) = (k.c.text_muted, k.c.text_accent);
    let paragraphs = doc.paragraphs();
    let from_ai = |start| read_only || summary::is_ai(doc, start, &open.ai);
    let mut spans = Vec::new();
    for p in paragraphs.iter().filter(|p| !matches!(p.block, Block::Heading(_)) && from_ai(p.range.start)) {
        spans.push(Span::new(p.range.start, p.range.end).color(ai_text(k)));
    }
    // Tasks: wrapped lines align after the checkbox, finished ones recede.
    let mut layouts = vec![LineLayout::default(); paragraphs.len()];
    for (range, id) in doc.pills().filter(|(_, id)| [summary::TODO, summary::DONE].contains(id)) {
        let Some(p) = paragraphs.iter().find(|p| p.range.contains(&range.start)) else { continue };
        layouts[p.index].wrap_x = SYMBOL_WIDTH;
        if id == summary::DONE {
            spans.push(Span::new(p.range.start, p.range.end).color(k.c.text_muted));
        }
    }
    // A reference only wraps together with the word before it: alone it would look like an empty line.
    let with_word = |start: usize| doc.text[..start].rfind(char::is_whitespace).map_or(0, |i| i + 1);
    let glued: Vec<_> =
        doc.pills().filter(|(_, id)| id.starts_with('q')).map(|(r, _)| with_word(r.start)..r.end).collect();
    let lit = open.lit.iter().filter(|_| !read_only).flat_map(|(ranges, _)| ranges);
    let lit = lit.enumerate().map(|(i, r)| {
        let mark = TextHighlight::new(r.clone(), k.c.text_accent.alpha(0.3));
        if i == 0 { mark.key(LIT) } else { mark }
    });
    let mut input = text_input(doc, BODY)
        .no_wrap_ranges(glued)
        .label(if open.notes { "Notes" } else { "Summary" })
        .w_full()
        .read_only(read_only)
        .color(k.c.text_base)
        .caret_color(k.c.text_accent)
        .line_layouts(layouts)
        .rich_style(RichStyle { marker: Some(k.c.text_faint), link: k.c.text_accent, ..RichStyle::default() })
        .spans(spans)
        .text_highlights(lit)
        .pill_inline_image(move |id| {
            if let Some((icon, card)) = linked.get(id) {
                let (color, label, help) = match card {
                    Some(_) => (accent, "Next step for this task", "Show the next step. References with ⌘E"),
                    None => (strong, "Next step added", "Next step added. Show the references  ⌘E"),
                };
                return Some(InlineImage::new(symbol(icon, color), SYMBOL_WIDTH, 13.0, 3.0).label(label).help(help));
            }
            let (icon, color, label) = match id {
                summary::TODO => (&BOX, strong, "To do"),
                summary::DONE => (&BOX_DONE, accent, "Done"),
                _ if moment::parse(id).is_some() => (&moment::FLAG, accent, "Show this moment in the transcript"),
                _ if near.iter().any(|n| n == id) => (&QUOTE, strong, "References"),
                _ => (&QUOTE, Color::TRANSPARENT, "References"),
            };
            let image = InlineImage::new(symbol(icon, color), SYMBOL_WIDTH, 13.0, 3.0).label(label);
            Some(if label == "References" { image.help("References  ⌘E") } else { image })
        })
        .pill_copy_text(|id| {
            Some(match id {
                summary::TODO => "☐ ".into(),
                summary::DONE => "☑ ".into(),
                _ => String::new(),
            })
        });
    // Space above every heading.
    for p in paragraphs.iter().filter(|p| p.index > 0 && matches!(p.block, Block::Heading(_))) {
        input = input.line_widget(p.range.start - 1, 14.0, el());
    }
    input
}

/// Glass above the content. It lies inside the window; native glass only exists behind the window.
pub fn popover(key: &str, label: &str, k: &Kit, glass: bool) -> Popover {
    let p = Popover::new(key).label(label).open(true).padding(8.0);
    if glass { p.backdrop_blur(28.0).surface_fill(k.c.layer_01.alpha(if k.dark { 0.72 } else { 0.78 })) } else { p }
}

fn overlay_view(s: &State, open: &Open, m: &Meeting, overlay: &Overlay, k: &Rc<Kit>, glass: bool, layer: &mut Vec<El>) {
    let popover = |key: &str, label: &str| popover(key, label, k, glass).on_close_tx(close_overlay);
    let note = |s: &str| text(s.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap().px(10.0).py(6.0);
    match overlay {
        Overlay::Sources { rect, source, changed, writing, .. } => {
            let mut body = col().w_full().gap(1.0);
            let current = matches!(&open.transcript, Some(Ok(t)) if t.version == source.version);
            if !current {
                body = body.child(note(
                    "This reference is outdated: the transcript has been recreated since, so the lines can no longer be \
                     matched reliably.",
                ));
            } else if !source.seqs.iter().any(|seq| open.lines().iter().any(|l| l.seq == *seq)) {
                body = body.child(note("You removed the passage this line rests on from the transcript."));
            } else {
                if *changed {
                    body = body.child(note("You changed this line. The references are for the original wording."));
                }
                for l in source.seqs.iter().filter_map(|seq| open.lines().iter().find(|l| l.seq == *seq)) {
                    let quote = quote(open, l, k);
                    body = body.child(match listen::button(s, l.seq, k) {
                        Some(button) => col().w_full().hover_group().child(quote).child(button.absolute(330.0, 6.0)),
                        None => quote,
                    });
                    body = body.children(listen::below(s, l.seq, k).map(|b| b.px(10.0)));
                }
            }
            popover("references", "References")
                .anchor_rect(*rect)
                .placement(Placement::BottomEnd)
                .focus_return_key(if *writing { DOC } else { AGAIN })
                .width(380.0)
                .child(col().w_full().max_h(340.0).scroll(Default::default()).child(body))
                .build_overlay(k, layer);
        }
        Overlay::Rename { anchor, name, .. } => {
            let field = TextInput::new(name)
                .label("Speaker name")
                .placeholder("Name")
                .width(Some(220.0))
                .on_edit_opt(|s: &mut State| match s.open.as_mut()?.overlay.as_mut()? {
                    Overlay::Rename { name, .. } => Some(name),
                    _ => None,
                })
                .on_submit(|s: &mut State, tx: &mut Tx| s.renamed(tx))
                .build(k)
                .key(NAME_FIELD);
            let save = Button::new("Save")
                .variant(ButtonVariant::Contrast)
                .on_press(|s: &mut State, tx: &mut Tx| s.renamed(tx))
                .build(k);
            // Guests who do not belong to a speaker yet; after typing starts, only matching ones.
            let typed = name.text.trim();
            let typed = if open.people.iter().any(|(_, n)| n == typed) { "" } else { typed };
            let free = m.attendees.iter().map(|raw| (filing::guest(raw), raw));
            let free = free.filter(|((a, _), _)| !open.people.iter().any(|(_, n)| n == a));
            let free: Vec<_> =
                free.filter(|((a, _), _)| fold(a).contains(&fold(typed)) && a != typed).take(6).collect();
            let guests = (!free.is_empty()).then(|| {
                free.into_iter().fold(
                    row().key("guests").flex_wrap().gap(4.0).pt(8.0),
                    |line, ((guest, derived), raw)| {
                        let name = guest.clone();
                        let pick = move |s: &mut State, tx: &mut Tx| {
                            if let Some(Overlay::Rename { name: field, .. }) =
                                s.open.as_mut().and_then(|o| o.overlay.as_mut())
                            {
                                *field = TextEdit::new(&name);
                            }
                            s.renamed(tx);
                        };
                        let button = Button::new(guest.clone()).variant(ButtonVariant::Neutral);
                        let button = button.control_size(ControlSize::Small).on_press(pick).build(k);
                        let button = button.key(format!("guest-{raw}"));
                        line.child(if derived.is_some() {
                            button.help(format!("From the address {raw}"))
                        } else {
                            button
                        })
                    },
                )
            });
            popover("rename", "Rename speaker")
                .anchor_key(anchor.clone())
                .placement(Placement::BottomStart)
                .max_width(340.0)
                .child(row().gap(8.0).center_y().child(field).child(save))
                .child(col().children(guests))
                .child(note("Applies to this meeting and its future summaries."))
                .build_overlay(k, layer);
        }
        Overlay::Info => {
            popover("info", "Details")
                .anchor_key(manage::INFO)
                .placement(Placement::BottomStart)
                .focus_return_key(manage::INFO)
                .width(320.0)
                .child(manage::info(s, m, k))
                .build_overlay(k, layer);
        }
        Overlay::People => {
            popover("people", "People")
                .anchor_key(manage::PEOPLE_KEY)
                .placement(Placement::BottomStart)
                .focus_return_key(manage::PEOPLE_KEY)
                .width(320.0)
                .child(manage::people(s, m, open, k))
                .build_overlay(k, layer);
        }
        Overlay::Step(e) => steps::value_view(open, e, k, glass, layer),
        Overlay::Mail(m) => steps::mail_view(s, open, m, k, glass, layer),
        Overlay::Correct(c) => passage::correct_view(c, k, glass, layer),
        Overlay::Leftovers { own, at } => {
            if let Some(left) = &open.leftovers {
                passage::leftovers_view(open, left, (*own, *at), k, glass, layer);
            }
        }
        Overlay::Anyway(wish) => {
            let wish = wish.clone();
            let go = Button::new("Send once and summarize")
                .variant(ButtonVariant::Contrast)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.request_summary(true, wish.clone());
                })
                .build(k)
                .key("confirm");
            let no = Button::new("Cancel").variant(ButtonVariant::Ghost).on_press(close_overlay).build(k);
            let what = "This meeting is not sent to Claude. For this one summary, Claude would get the transcript, your \
                        notes, the title, the people invited and what you wrote about the folder.";
            popover("confirm-anyway", "Send for this summary only")
                .anchor_key(if open.unsummarized() { "start-summary" } else { AGAIN })
                .placement(Placement::BottomEnd)
                .width(320.0)
                .child(note(what))
                .child(row().w_full().gap(6.0).justify_end().pt(4.0).child(no).child(go))
                .build_overlay(k, layer);
        }
        Overlay::Regenerate(wish) => {
            let field = TextInput::new(wish)
                .label("What should be different?")
                .placeholder("Shorter, more on the budget, in German…")
                .width(None)
                .on_edit_opt(|s: &mut State| match s.open.as_mut()?.overlay.as_mut()? {
                    Overlay::Regenerate(wish) => Some(wish),
                    _ => None,
                })
                .on_submit(|s: &mut State, tx: &mut Tx| s.wished(tx))
                .build(k)
                .key(WISH_FIELD);
            let edited = matches!(&open.summary, Some(Ok(s)) if s.edited);
            let kept = edited.then(|| note("You edited this summary. Your version is kept and you can bring it back."));
            let go = Button::new("Summarize again")
                .variant(ButtonVariant::Contrast)
                .on_press(|s: &mut State, tx: &mut Tx| s.wished(tx))
                .build(k)
                .key("confirm");
            let no = Button::new("Cancel").variant(ButtonVariant::Ghost).on_press(close_overlay).build(k);
            popover("confirm-again", "Summarize again")
                .anchor_key(AGAIN)
                .placement(Placement::BottomEnd)
                .width(320.0)
                .child(col().w_full().pt(4.0).child(field))
                .child(col().w_full().children(kept))
                .child(row().w_full().gap(6.0).justify_end().pt(4.0).child(no).child(go))
                .build_overlay(k, layer);
        }
    }
}

/// A quoted statement; a click jumps to the transcript.
fn quote(open: &Open, l: &Segment, k: &Kit) -> El {
    let (id, seq) = (open.id.clone(), l.seq);
    let head = row()
        .gap(8.0)
        .center_y()
        .child(text(l.speaker.clone()).font(k.ty.ui_medium).color(color_of(open, l, k)))
        .child(text(clock(l.start_ms)).font(TIME).color(k.c.text_muted));
    pressable(col(), false, k)
        .mx(0.0)
        .py(7.0)
        .gap(1.0)
        .key(format!("reference-{seq}"))
        .child(head)
        .child(text(l.text.clone()).font(BODY).color(k.c.text_base).wrap())
        .on_press(move |s: &mut State, tx: &mut Tx| {
            close_overlay(s, tx);
            s.open(id.clone(), Some(seq), tx);
        })
}

/// A click opens renaming. "Me" stays "Me": that is how the AI knows who it is writing for.
pub fn renamable(name: El, anchor: String, key: &str, k: &Kit) -> El {
    if key == db::ME {
        return name;
    }
    let key = key.to_owned();
    k.focus_ring(k.interactive(name.role("button").focusable(true)), 2.0, 0.0)
        .help("Rename")
        .on_press(move |s: &mut State, tx: &mut Tx| s.rename(anchor.clone(), key.clone(), tx))
}

fn transcript(s: &State, open: &Open, k: &Rc<Kit>) -> El {
    match &open.transcript {
        None => col(),
        Some(Err(e)) => Callout::danger().title("The transcript can’t be loaded").description(e.clone()).build(k),
        Some(Ok(t)) if t.lines.is_empty() => {
            let label = if !t.removed.is_empty() {
                "You removed the whole transcript."
            } else if s.record.is_open(&open.id) {
                "Listening…"
            } else if t.version == 0 {
                "There is no transcript yet."
            } else {
                "Hex didn’t detect any speech in this meeting."
            };
            text(label).font(BODY).color(k.c.text_muted).wrap()
        }
        Some(Ok(_)) => {
            let kit = k.clone();
            rows(
                open.rows.len(),
                30.0,
                |s, i| {
                    Cow::Owned(match s.open.as_ref().and_then(|o| o.rows.get(i)) {
                        Some(passage::Row::Gap(from, _)) => format!("gap-{from}"),
                        Some(passage::Row::Mark(ms)) => format!("mark-{ms}"),
                        _ => line(s, i).map_or_else(String::new, |(_, l, _)| line_key(l.seq)),
                    })
                },
                move |s, i| match s.open.as_ref().and_then(|o| o.rows.get(i)) {
                    Some(passage::Row::Gap(from, to)) => passage::gap(*from, *to, &kit),
                    Some(passage::Row::Mark(ms)) => moment::mark_row(*ms, &kit),
                    _ => line(s, i).map_or_else(col, |(open, l, first)| line_row(s, open, l, first, &kit)),
                },
            )
            .selection_group(true)
            .on_selection_change(|s: &mut State, change, _| s.selection_changed(change))
        }
    }
}

/// Transcript line `i` and whether a new turn starts with it.
fn line(s: &State, i: usize) -> Option<(&Open, &Segment, bool)> {
    let open = s.open.as_ref()?;
    let at = |row: &passage::Row| match row {
        passage::Row::Line(line) => open.lines().get(*line),
        _ => None,
    };
    let l = at(open.rows.get(i)?)?;
    // A mark does not interrupt who is speaking.
    let before = open.rows[..i].iter().rfind(|row| !matches!(row, passage::Row::Mark(_)));
    Some((open, l, before.and_then(at).is_none_or(|before| before.speaker != l.speaker)))
}

fn line_row(s: &State, open: &Open, l: &Segment, first: bool, k: &Kit) -> El {
    let live = matches!(&open.transcript, Some(Ok(t)) if t.version == 0);
    let speaker = first.then(|| {
        let anchor = format!("speaker-{}", l.seq);
        let name = text(l.speaker.clone()).font(k.ty.ui_medium).color(color_of(open, l, k)).truncate();
        let name = row().key(anchor.clone()).min_w(0.0).shrink().px(6.0).mx(-6.0).py(1.0).radius(7.0).child(name);
        row()
            .gap(8.0)
            .pt(14.0)
            .pb(2.0)
            .center_y()
            .child(if live { name } else { renamable(name, anchor, &l.key, k) })
            .child(text(clock(l.start_ms)).font(TIME).color(k.c.text_muted).nowrap())
    });
    let mut said = text(l.text.clone())
        .key(passage::text_key(l.seq))
        .font(BODY)
        .color(k.c.text_base)
        .py(1.0)
        .wrap_anywhere()
        .selectable(true);
    // As in the fields.
    said = said.selection_color(k.selection());
    if let Some(find) = &open.find {
        said = said.text_highlights(find.highlights(l.seq, k));
    }
    if open.marked.is_some_and(|(seq, _)| seq == l.seq) {
        said = said.radius(8.0).px(8.0).mx(-8.0).fill(k.c.bg_accent.alpha(0.2));
    }
    let said = listen::beside(s, l.seq, said, k);
    let line = col().w_full().children(speaker).child(said).children(listen::below(s, l.seq, k));
    if live {
        // What is new comes in calmly; scrolling back never shows it again.
        let fade = rune::Curve::tween(0.12, rune::Easing::EASE_OUT);
        return line.transition(rune::Transition::opacity()).transition_motion(fade, rune::Anim::INSTANT);
    }
    line
}

fn color_of(open: &Open, l: &Segment, k: &Kit) -> Color {
    speaker_color(open.people.iter().position(|(key, _)| *key == l.key).unwrap_or(0), &l.key, k)
}

pub fn speaker_color(i: usize, key: &str, k: &Kit) -> Color {
    match key {
        db::ME => return k.c.text_accent,
        db::OTHERS => return k.c.text_muted,
        _ => {}
    }
    const HUES: [f32; 5] = [250.0, 40.0, 320.0, 190.0, 85.0];
    let (lightness, chroma) = if k.dark { (0.78, 0.09) } else { (0.5, 0.11) };
    rune::oklch(lightness, chroma, HUES[i % HUES.len()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{opened, wait, write};

    const TWO: &str = "<h3>To-dos</h3>\
        <p><span data-pill=\"todo\">\u{2060}</span>Me: write the offer</p>\
        <p><span data-pill=\"todo\">\u{2060}</span>Anna: pictures</p>";

    #[test]
    fn a_tick_can_be_taken_back_and_is_no_edit() {
        let (mut rt, dir, _say) = opened("ticks", "Text");
        let conn = db::open(&dir).unwrap();
        conn.execute("UPDATE summaries SET html = ?1 || '<!--ki:-->' WHERE meeting_id = 'm1'", [TWO]).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("pictures")));
        let html = || db::summary(&conn, "m1").unwrap().html.unwrap();
        let done = || summary::tasks(&summary::load(&html())).iter().map(|t| t.done).collect::<Vec<_>>();
        let keys: Vec<_> = summary::tasks(&summary::load(TWO)).into_iter().map(|t| (t.key, t.text)).collect();
        for (task, text) in keys.clone() {
            rt.update(move |s, tx| {
                s.tick_task("m1", task, true, tx);
                s.ticked(Tick { id: "m1".into(), task, done: true, text }, tx);
            });
        }
        wait(&mut rt, |_| done() == [true, true]);
        assert!(!db::summary(&conn, "m1").unwrap().edited);
        // One by one, also after leaving the page.
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |_| done() == [true, false]);
        rt.update(|s, tx| {
            s.back(tx);
            s.undo(tx);
        });
        wait(&mut rt, |_| done() == [false, false]);
        assert_eq!(html(), format!("{TWO}<!--ki:-->"), "as before, letter by letter");

        // Along with text that is not saved yet, or can’t be.
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("pictures")));
        conn.execute_batch("CREATE TRIGGER full BEFORE UPDATE ON summaries BEGIN SELECT raise(ABORT, 'full'); END")
            .unwrap();
        rt.update(|s, _| s.open.as_mut().unwrap().doc.set_caret(0));
        write(&mut rt, "New ");
        let key = keys[0].0;
        rt.update(move |s, tx| s.tick_task("m1", key, true, tx));
        rt.update(|s, tx| s.back(tx));
        wait(&mut rt, |s| s.unsaved.value(&Place::Summary("m1".into())).is_some());
        rt.update(move |s, tx| s.tick_task("m1", keys[1].0, true, tx));
        conn.execute_batch("DROP TRIGGER full").unwrap();
        wait(&mut rt, |s| s.unsaved.value(&Place::Summary("m1".into())).is_none());
        assert!(html().contains("New ") && done() == [true, true]);
        assert!(db::summary(&conn, "m1").unwrap().edited);
    }
}
