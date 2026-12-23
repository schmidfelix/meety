//! A meeting's page: the summary as an editor, the transcript as a column next to it, references.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use rune::{
    Block, Color, Cx, El, Icon, Key, KeyEvent, Mark, MarkRange, TextEdit, TextStyle, Tx, col, el, row, text, text_input,
};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, IconButton, IconButtonVariant, Kit, Placement, Popover, TextInput,
    glyphs, shell::toolbar_height,
};

use crate::ai;
use crate::briefing::Upcoming;
use crate::chat;
use crate::copy;
use crate::db::{self, Meeting, Segment, Transcript};
use crate::filing::{self, Choice};
use crate::jobs::Wanted;
use crate::jobs::{Progress, Run};
use crate::lines::{self, INDENT, Passage};
use crate::manage;
use crate::summary::{self, TaskKey};
use crate::ui::{Answer, Axis, BODY, COLUMN, QUICK, State, TIME, TITLE, TITLE_NARROW, clock, fold, rows, scrolls};
use crate::unsaved::{self, Place};
use crate::{find, first, from_notes, gate, listen, live, moment, names, passage, prep, record, search, steps, trash};

/// How long a transcript line stays highlighted after jumping to it.
const MARK_SECONDS: f64 = 2.5;
/// Saves this long after the last keystroke.
const SAVE_SECONDS: f64 = 0.6;
pub const DOC: &str = "summary";
/// The first word found in it.
pub const LIT: &str = "found-here";
const TITLE_FIELD: &str = "title";
const NAME_FIELD: &str = "speaker-name";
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
    r#"<path d="M2.5 3.5H4.5 M7 3.5H13.5 M2.5 8H4.5 M7 8H13.5 M2.5 12.5H4.5 M7 12.5H11" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/>"#,
);
static WARNING: Icon = line_icon(
    "warning",
    r#"<circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="1.4"/><path d="M8 4.8V8.5 M8 11H8.01" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>"#,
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
    pub lit: Option<(Vec<Range<usize>>, f64)>,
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
    pub ai: HashSet<u32>,
    pub summary: Option<Answer<db::Summary>>,
    title_changed: bool,
    doc_changed: bool,
    /// Marks and kinds of lines of `doc` as loaded or saved, see `State::notice_format`.
    format: Format,
    save_at: Option<f64>,
    /// Counts edits and saves. Anything loaded that was requested before is outdated, also by an earlier visit.
    pub edits: u64,
    /// Position in the text under the pointer.
    pub hover: Option<usize>,
    pub overlay: Option<Overlay>,
    /// References of the lines whose passages are unfolded below them. Only ever drawn, never part of the text.
    pub quoted: HashSet<Passage>,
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

type Format = (Vec<MarkRange>, Vec<Block>);

fn format(doc: &TextEdit) -> Format {
    (doc.marks().to_vec(), doc.blocks().to_vec())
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
            format: format(&summary::load("")),
            save_at: None,
            edits,
            hover: None,
            overlay: None,
            quoted: HashSet::new(),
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

    fn reformatted(&self) -> bool {
        !self.doc_changed && (self.doc.marks(), self.doc.blocks()) != (&*self.format.0, &*self.format.1)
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
        self.quoted.clear();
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
        self.notice_format(tx);
        if let Some(open) = self.open.as_mut().filter(|o| o.id == id && !o.notes) {
            summary::tick(&mut open.doc, key, done);
            // Goes along with the text that is about to be saved.
            if open.doc_changed {
                return self.doc_edited(tx);
            }
            open.format = format(&open.doc);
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

    /// A click on the checkbox of a task.
    pub fn click_task(&mut self, task: summary::Task, tx: &mut Tx) {
        let Some(open) = &self.open else { return };
        let (id, writing) = (open.id.clone(), open.doc.focused);
        self.tick_task(&id, task.key, !task.done, tx);
        // While writing, the text has an undo of its own.
        if !writing {
            self.ticked(manage::Tick { id, task: task.key, done: !task.done, text: task.text }, tx);
        }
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
        self.notice_format(tx);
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
                open.format = format(&open.doc);
                (open.overlay, open.hover, open.lit) = (None, None, None);
                open.quoted.clear();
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
        open.format = format(&open.doc);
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
            open.format = format(&open.doc);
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

    /// Bold, indentation or a tick taken back with ⌘Z change no letter, and Rune only reports changed letters. Without
    /// this they would not be saved, and the next load would undo them. Runs every frame. `true`: there was one.
    pub fn notice_format(&mut self, tx: &mut Tx) -> bool {
        let changed = self.open.as_ref().is_some_and(Open::reformatted);
        if changed {
            self.doc_edited(tx);
        }
        changed
    }

    pub fn doc_edited(&mut self, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        open.doc_changed = true;
        (open.overlay, open.hover, open.lit) = (None, None, None);
        open.quoted.retain(|p| p.still(&open.doc));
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
        open.doc_changed |= open.reformatted();
        let title = std::mem::take(&mut open.title_changed).then(|| open.title.text.clone());
        // Until all is loaded, it would replace what it does not know, see `take_in`.
        let html =
            (open.loaded && std::mem::take(&mut open.doc_changed)).then(|| summary::to_html(&open.doc, &open.ai));
        if title.is_none() && html.is_none() {
            return;
        }
        if html.is_some() {
            open.format = format(&open.doc);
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

    /// Unfolds the passages the line at `byte` rests on, or folds them again.
    pub fn toggle_sources(&mut self, byte: usize, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let Some((_, id)) = summary::sources_at(&open.doc, byte).into_iter().next() else { return };
        tx.instant();
        // The other passages stay open: with one gone from above, the line under the pointer would move up.
        let passage = Passage::of(&open.doc, byte, &id);
        if !open.quoted.remove(&passage) {
            open.quoted.insert(passage);
        }
    }

    pub fn close_sources(&mut self, tx: &mut Tx) {
        tx.instant();
        if let Some(open) = &mut self.open {
            open.quoted.clear();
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

    pub fn toggle_transcript(&mut self, tx: &mut Tx) {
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
        // Of the line the cursor is in, else of the one under the pointer.
        let line = s.open.as_ref().map(|o| if o.doc.focused { Some(o.doc.range().1) } else { o.hover });
        let line = line.flatten().map(|byte| (byte, s.open.as_ref().and_then(|o| moment::at(&o.doc, byte))));
        match line {
            Some((_, Some(at))) => s.go_to_moment(at, tx),
            Some((byte, None)) => s.toggle_sources(byte, tx),
            None => s.close_sources(tx),
        }
    } else if ev.key == Key::Escape
        && !s.floating()
        && s.floating_talk().is_none()
        && s.open.as_ref().is_some_and(|o| !o.quoted.is_empty())
    {
        s.close_sources(tx);
    } else {
        return false;
    }
    true
}

pub fn doc_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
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
/// Width of the transcript next to the text, if both have room.
fn split(s: &State, width: f32) -> Option<f32> {
    (s.shows_transcript() && width >= SPLIT_MIN).then(|| (width * 0.42).clamp(300.0, 440.0))
}

pub fn view(
    s: &State,
    open: &Open,
    k: &Rc<Kit>,
    (width, height): (f32, f32),
    glass: bool,
    layer: &mut Vec<El>,
    cx: &Cx<State>,
) -> El {
    // Missing while it is recorded and for notes whose recording came to nothing.
    let m = s.meetings.iter().find(|m| m.id == open.id);
    if let (Some(overlay), Some(m)) = (&open.overlay, m) {
        overlay_view(s, open, m, overlay, k, glass, layer);
    }
    s.beside.set(width >= SPLIT_MIN);
    let split = split(s, width);
    let page_width = width - split.unwrap_or(0.0);
    let axis = Axis::text(page_width, height);
    let panel = || s.floating_talk().map(|talk| chat::panel(s, talk, height, axis, glass, k));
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
    // So that a chat above the page never hides its end for good.
    let covered = s.floating_talk().map_or(0.0, |_| chat::panel_height(height));
    let below = 64.0 + covered;
    let main = scrolls(page_key(&open.page)).child(summary_page(s, open, m, (axis, page_width), k, cx).pb(below));
    let main = k.scroll_bar(main.scroll_margin(covered + 28.0));
    if !s.shows_transcript() {
        return above(main).key("page");
    }
    let column = |width: Option<f32>| {
        let head = find::head(s, open, k);
        // During the recording it moves along, as long as nobody has scrolled up or jumped to a passage.
        let finding = open.find.as_ref().is_some_and(find::Find::has_hits);
        let follow = s.record.is_open(&open.id) && open.marked.is_none() && !finding;
        let below = if split.is_none() { below } else { 64.0 };
        let list = col().w_full().max_w(COLUMN).px(12.0).pt(2.0).child(transcript(s, open, k)).pb(below);
        // The latest is always at the same place, also before the column is full.
        let list = if follow { list.grow(1.0).justify_end() } else { list };
        let list = scrolls(transcript_key(&open.page)).child(list);
        let list = k.scroll_bar(list.scroll(rune::ScrollSpec { stick_bottom: follow }));
        // The people show the one about a voice themselves.
        let turn = m.is_none_or(|m| s.turn_of(m, open) == Some(manage::Offer::Name));
        let offer = names::offer(open, k).filter(|_| turn && !matches!(open.overlay, Some(Overlay::People)));
        let offer = offer.map(|o| o.key("offer").px(20.0).pb(8.0));
        let column = col()
            .key("transcript")
            .h_full()
            .child(head)
            .children(offer)
            .child(col().key("lines").w_full().grow(1.0).min_h(0.0).child(list));
        match width {
            // It has the full height of the card. The toolbar ends before it.
            Some(w) => row()
                .w(w)
                .mt(-toolbar_height(k))
                .self_stretch()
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
    let beside = split(s, width).unwrap_or(0.0);
    let width = width - beside;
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
    bar.children(transcript).child(manage::page_menu(&open.id, k)).mr(beside)
}

/// The title for the toolbar while the heading is out of view.
pub fn toolbar_title(s: &State) -> Option<String> {
    s.open.as_ref().filter(|o| o.title_hidden).map(|o| o.title.text.clone())
}

fn is_live(s: &State, open: &Open) -> bool {
    s.live.as_ref().is_some_and(|l| l.id == open.id)
}

/// `width`: of the card without the transcript.
fn summary_page(
    s: &State,
    open: &Open,
    m: Option<&Meeting>,
    (axis, width): (Axis, f32),
    k: &Rc<Kit>,
    cx: &Cx<State>,
) -> El {
    let inner = width.min(COLUMN) - axis.at - axis.right;
    let font = if axis.narrow { TITLE_NARROW } else { TITLE };
    let title = text_input(&open.title, font)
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
            .font(font)
            .color(k.c.text_base)
            .wrap_anywhere()
            .max_lines(2)
            .inert()
            .a11y_hidden();
        shown.pin(Some(0.0), Some(0.0), Some(0.0), None)
    });
    let title = if shown.is_some() { title.color(Color::TRANSPARENT) } else { title };
    let title = el().w_full().child(rune::auto_grow(title, 1, 2)).children(shown);
    let meta = match m {
        Some(m) => Some(manage::meta(s, m, open, inner, k)),
        // What it is waiting for says more, right below the title.
        None => prep::meta(s, open, inner, k).or_else(|| (!s.is_next(Some(open))).then(|| record::meta(s, open, k))),
    };
    let gap = if meta.is_some() { 18.0 } else { 8.0 };
    let mut page =
        col().w_full().max_w(COLUMN).pl(axis.at).pr(axis.right).child(title).children(meta).child(el().h(gap));
    if let Some(notice) = unsaved::notice(s, k) {
        page = page.child(notice.mb(16.0));
    }
    page = page.children(prep::offer(s, open, m, k));
    if m.is_none() {
        page = page.children(prep::briefing(s, open, inner, k));
    }
    let live = s.live.as_ref().filter(|l| l.id == open.id);
    if open.notes && !matches!(open.summary, Some(Ok(_))) {
        let status = record::status(s, open, k).filter(|_| m.is_none()).map(|el| el.key("status"));
        let make = from_notes::offer(s, open, k).filter(|_| !prep::asks(s, open, m)).map(|el| el.mt(20.0));
        return page.children(status).child(lines::editor(s, open, (axis, width), k, cx)).children(make);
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
        Some(text) if blank => page.child(lines::draft(text, open, axis, k, cx)).child(el().h(12.0)).children(status),
        _ if blank && !open.notes && (live.is_some() || summary.pending) => page.children(status),
        _ => {
            let steps = if blank || open.notes { None } else { steps::section(s, open, axis, k) };
            let wish = if blank || open.notes { None } else { wish_line(summary, k) };
            page.children(status).child(lines::editor(s, open, (axis, width), k, cx)).children(wish).children(steps)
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

/// A sentence of the page about itself: its sign in the column of signs, words, and what can be done about it.
pub fn notice(sign: El, words: El, button: Option<El>) -> El {
    // The sign belongs to the first line, however many there are. A line is as high as a button.
    let sign = row().w(INDENT).h(32.0).center_y().child(sign.ml(1.0));
    let words = row().grow(1.0).min_w(0.0).flex_wrap().gap(10.0).center_y().child(words.shrink().py(5.0));
    row().w_full().items_start().pb(14.0).child(sign).child(words.children(button))
}

pub fn sentence(words: &str, k: &Kit) -> El {
    text(words.to_owned()).font(BODY).color(k.c.text_base).wrap()
}

/// What is above the summary: progress, an error or an offer.
fn status(open: &Open, summary: &db::Summary, live: bool, blank: bool, k: &Kit) -> Option<El> {
    let sign = |glyph| rune::icon(glyph, 14.0).color(k.c.icon_muted);
    let line = |words: &str, button: Option<El>| Some(notice(sign(&glyphs::SPARKLE), sentence(words, k), button));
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
        let cancel = button("Cancel", "cancel").on_press(|s: &mut State, _: &mut Tx| {
            if let Some(live) = &s.live {
                live.run.cancel.store(true, Ordering::Relaxed);
            }
        });
        return line(label, Some(cancel));
    }
    if let (true, Some(e)) = (summary.pending, &summary.error) {
        let label = if blank { "There is no summary yet." } else { "The new version isn’t there yet." };
        let label = line(&format!("{label} Meety will try again by itself."), Some(start("Try now")))?;
        let why = text(e.clone()).font(k.ty.ui).color(k.c.text_muted).wrap().key("why");
        return Some(col().w_full().pb(14.0).child(label.pb(0.0).key("not-yet")).child(why.pl(INDENT)));
    }
    if summary.pending {
        return line(if blank { "The summary is up next." } else { "A new version is up next." }, None);
    }
    if open.fresh_version && summary.has_previous && summary.error.is_none() {
        let show = button("View", "view").on_press(|s: &mut State, _: &mut Tx| s.swap());
        return line("A new version is ready. Your text is unchanged.", Some(show));
    }
    if let Some(left) = open.leftovers.as_ref().filter(|_| !open.notes && summary.error.is_none()) {
        let (label, button) = passage::offer(left, open.no_ai, k);
        return line(&label, Some(button));
    }
    if open.notes && !blank && summary.error.is_none() {
        // Made without them, for example because they were written after the meeting.
        return match &open.written {
            Some(n) if n.changed && summary.worthwhile => {
                let again = button("Summarize again", "again-with-notes")
                    .on_press(|s: &mut State, tx: &mut Tx| s.regenerate(false, tx));
                line("The summary doesn’t know your latest notes yet.", Some(again))
            }
            _ if open.wrote => {
                let show = button("View", "view").on_press(|s: &mut State, tx: &mut Tx| s.toggle_notes(tx));
                line("The summary is ready.", Some(show))
            }
            _ => None,
        };
    }
    match &summary.error {
        Some(e) if e == ai::CANCELLED && blank => line("Summary canceled.", Some(start("Summarize"))),
        Some(e) if e == ai::CANCELLED => None,
        Some(e) => {
            let red = k.c.danger.fg;
            let title = text("Couldn’t summarize this meeting").font(TextStyle { weight: 600.0, ..BODY }).color(red);
            let words = col().items_start().min_w(0.0).child(title.wrap()).child(sentence(e, k));
            let words = words.child(start("Try again").mt(9.0)).role("alert");
            Some(notice(rune::icon(&WARNING, 14.0).color(red), words, None).mt(-5.0))
        }
        None if blank && !summary.worthwhile => line("Too little was said in this meeting to summarize it.", None),
        None if blank && open.no_ai => {
            let words = sentence("Not sent to Claude, so there is no summary.", k);
            Some(notice(sign(&gate::SIGN), words, Some(start("Summarize anyway…"))))
        }
        None if blank => line("No summary yet.", Some(start("Summarize"))),
        None if summary.is_older() => {
            let show = button("Show current version", "show-current");
            line("This is an earlier version.", Some(show.on_press(|s: &mut State, _: &mut Tx| s.show_current())))
        }
        None => None,
    }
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
            text(label).font(BODY).color(k.c.text_muted).wrap().px(8.0)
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

/// The time in a column of its own at the left, as `width`.
const TIMES: f32 = 40.0;
const SAID: TextStyle = TextStyle::new(13.0, 400.0).lh(20.0);

fn line_row(s: &State, open: &Open, l: &Segment, first: bool, k: &Kit) -> El {
    let live = matches!(&open.transcript, Some(Ok(t)) if t.version == 0);
    let marked = open.marked.is_some_and(|(seq, _)| seq == l.seq);
    let speaker = first.then(|| {
        let anchor = format!("speaker-{}", l.seq);
        let bold = TextStyle { weight: 600.0, ..SAID };
        let name = text(l.speaker.clone()).font(bold).color(speaker_color(&l.key, k)).truncate();
        let name = row().key(anchor.clone()).min_w(0.0).shrink().px(4.0).mx(-4.0).radius(6.0).child(name);
        // Room for the button at the right.
        row().pr(28.0).child(if live { name } else { renamable(name, anchor, &l.key, k) })
    });
    let mut said = text(l.text.clone())
        .key(passage::text_key(l.seq))
        .font(SAID)
        .color(k.c.text_base)
        .wrap_anywhere()
        .selectable(true);
    // As in the fields.
    said = said.selection_color(k.selection());
    if let Some(find) = &open.find {
        said = said.text_highlights(find.highlights(l.seq, k));
    }
    let time = TextStyle { size: 12.5, weight: if marked { 650.0 } else { 400.0 }, ..TIME };
    let time = text(clock(l.start_ms)).font(time).color(if marked { k.c.text_accent } else { k.c.text_muted }).nowrap();
    let words = col().grow(1.0).min_w(0.0).children(speaker).child(said).children(listen::below(s, l.seq, k));
    let line = row().w_full().items_start().gap(12.0).px(8.0).radius(9.0).hover_group();
    let line = line.pt(if first { 6.0 } else { 2.0 }).pb(if marked { 6.0 } else { 2.0 });
    let line = line.child(row().w(TIMES).justify_end().child(time)).child(words);
    let button = if marked { listen::shown(s, l.seq, k) } else { listen::button(s, l.seq, k) };
    let line = line.children(button.map(|b| b.pin(None, Some(4.0), Some(4.0), None)));
    let line = if marked { line.fill(k.c.layer_02) } else { line };
    if live {
        // What is new comes in calmly; scrolling back never shows it again.
        let fade = rune::Curve::tween(0.12, rune::Easing::EASE_OUT);
        return line.transition(rune::Transition::opacity()).transition_motion(fade, rune::Anim::INSTANT);
    }
    line
}

/// "Me" stands out, everybody else has the color of the text.
pub fn speaker_color(key: &str, k: &Kit) -> Color {
    match key {
        db::ME => k.c.text_accent,
        db::OTHERS => k.c.text_muted,
        _ => k.c.text_base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manage::Tick;
    use crate::ui::tests::{opened, wait, write};
    use rune::Mods;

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

    #[test]
    fn a_change_of_no_letter_is_saved_and_survives_a_reload() {
        const LIST: &str = "<ul><li>One</li><li></li></ul><p><span data-pill=\"todo\">\u{2060}</span>Me: write</p>";
        let cmd = |key| KeyEvent { key: Key::Command(key), mods: Mods { cmd: true, ..Default::default() } };
        let plain = |key| KeyEvent { key, mods: Default::default() };
        // The last one takes back a tick.
        let keys = [cmd('b'), cmd('i'), plain(Key::Tab), plain(Key::Backspace), plain(Key::Enter), cmd('z')];
        for (i, key) in keys.into_iter().enumerate() {
            let (mut rt, dir, _say) = opened(&format!("format-{i}"), "Text");
            let conn = db::open(&dir).unwrap();
            conn.execute("UPDATE summaries SET html = ?1 || '<!--ki:-->' WHERE meeting_id = 'm1'", [LIST]).unwrap();
            rt.update(|s, _| s.reload());
            wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("write")));
            rt.update(|_, tx| tx.focus(DOC, false));
            rt.frame(1.0 / 60.0);
            let (ticked, empty) = (key == cmd('z'), matches!(key.key, Key::Backspace | Key::Enter));
            rt.update(move |s, tx| {
                let doc = &mut s.open.as_mut().unwrap().doc;
                doc.set_selection(if empty { 4 } else { 0 }, if empty { 4 } else { 3 });
                if ticked {
                    s.click_task(summary::tasks(&s.open.as_ref().unwrap().doc).remove(0), tx);
                }
            });
            rt.frame(1.0 / 60.0);
            let doc = |s: &State| s.open.as_ref().unwrap().doc.to_html();
            let before = doc(&rt.state);
            assert!(!rt.state.open.as_ref().unwrap().doc_changed, "neither the cursor nor a tick is an edit");
            // Whatever the tick still has on its way arrives after this.
            rt.key(key.clone());
            rt.frame(1.0 / 60.0);
            let after = doc(&rt.state);
            assert_ne!(before, after, "{key:?}");
            rt.update(|s, _| s.reload());
            let saved = || db::summary(&conn, "m1").unwrap().html.unwrap();
            wait(&mut rt, |_| summary::text_of(&saved()) == after);
            rt.state.back.as_ref().unwrap().store.flush();
            rt.frame(1.0 / 60.0);
            assert_eq!(doc(&rt.state), after, "{key:?}");
            assert_eq!(db::summary(&conn, "m1").unwrap().edited, !ticked, "{key:?}");

            // Before the next frame has noticed it, an answer from before does not replace it, and closing saves it.
            rt.update(move |s, tx| {
                let open = s.open.as_mut().unwrap();
                open.doc.set_selection(0, 3);
                open.doc.toggle_mark(Mark::Strike);
                let (now, edits, old) = (open.doc.to_html(), open.edits, open.summary.take());
                s.loaded("m1", edits, old, Ok(None), tx);
                assert_eq!(s.open.as_ref().unwrap().doc.to_html(), now);
                s.save();
                s.open.as_mut().unwrap().doc.toggle_mark(Mark::Strike);
                s.close();
            });
            wait(&mut rt, |_| summary::text_of(&saved()) == after);

            // A new version still arrives.
            rt.update(|s, tx| s.open("m1".into(), None, tx));
            wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("write")));
            conn.execute("UPDATE summaries SET html = '<p>New</p><!--ki:-->' WHERE meeting_id = 'm1'", []).unwrap();
            rt.update(|s, _| s.reload());
            wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text == "New"));
        }
    }
}
