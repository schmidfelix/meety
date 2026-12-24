//! Interface for folders, tags, events and series: sidebar, pickers, menus and notices.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use rune::{El, Icon, Key, KeyEvent, LiveRegion, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::shell::{Sidebar, SidebarHeader, SidebarRow};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Menu, MenuItem, Placement, TextInput,
    glyphs,
};

use crate::calendar::{self, Access};
use crate::chat;
use crate::db::{self, Meeting};
use crate::detail::{self, Open, Overlay, line_icon};
use crate::filing::{self, Folder, Placed, Scope, Undo};
use crate::folder;
use crate::from_notes::FROM_NOTES;
use crate::gate::{self, What};
use crate::questions::Question;
use crate::settings::Area;
use crate::summary::TaskKey;
use crate::ui::{self, Axis, BODY, QUICK, State, duration, fold, pressable, row_kit, row_label};
use crate::{from_notes, live, names, notice, prep, record, search, spelling, steps, suggest, trash, unsaved, voices};

const FOLDER_FIELD: &str = "folder-name";
const PICKER_FIELD: &str = "picker-field";
const PICKER_LIST: &str = "picker-list";
const REVIEW: &str = "review-suggestions";
const ADD_MEETINGS: &str = "add-meetings";
const ADD_CONTEXT: &str = "add-context";
const CALENDAR_ROW: &str = "calendar";
/// How long a notice with "Undo" stays.
const NOTE_SECONDS: f64 = 8.0;
const HINT_SECONDS: f64 = 3.0;
/// Said of whatever needs a finished meeting.
pub const AFTERWARDS: &str = "Available after the recording";

static TAG: Icon = line_icon(
    "tag",
    r#"<path d="M2.75 3.75C2.75 3.2 3.2 2.75 3.75 2.75H7.9C8.2 2.75 8.45 2.85 8.65 3.05L12.95 7.35C13.35 7.75 13.35 8.35 12.95 8.75L8.75 12.95C8.35 13.35 7.75 13.35 7.35 12.95L3.05 8.65C2.85 8.45 2.75 8.2 2.75 7.9V3.75Z M5.75 5.75H5.76" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
/// The column of the folders in the list.
const FOLDER: f32 = 158.0;
/// Wide enough for everything in a menu, so that it stays where it opens.
const MENU: f32 = 224.0;
static MORE: Icon = line_icon(
    "more",
    r#"<path d="M3.5 8H3.51 M8 8H8.01 M12.5 8H12.51" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
);

static DOWN: Icon = line_icon(
    "down",
    r#"<path d="M8 3.25V12.75 M4 8.75L8 12.75L12 8.75" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
pub static PEOPLE: Icon = line_icon(
    "people",
    r#"<path d="M6 7.5A2.25 2.25 0 1 0 6 3A2.25 2.25 0 1 0 6 7.5Z M2 13C2 10.8 3.8 9.5 6 9.5C8.2 9.5 10 10.8 10 13 M10.5 7.4A2.1 2.1 0 0 0 10.5 3.2 M11.5 9.7C13 10.1 14 11.3 14 13" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
/// Keys of the entries in the line below the title that open a popover.
pub const INFO: &str = "meeting-info";
pub const PEOPLE_KEY: &str = "meeting-people";

/// What the home page shows while not searching.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Place {
    #[default]
    All,
    Folder(i64),
}

#[derive(Default)]
pub struct Manage {
    pub folders: Vec<Folder>,
    pub place: Place,
    /// Shows only meetings with this tag.
    pub tag: Option<String>,
    /// Multiple selection on the home page.
    pub marked: HashSet<String>,
    /// Name being edited: `Some(None)` creates a new folder.
    pub renaming: Option<Option<i64>>,
    pub folder_name: TextEdit,
    /// The folder whose look or context is being changed.
    pub folder: Option<folder::Editing>,
    pub picker: Option<Picker>,
    pub menu: Option<(MenuFor, f32, f32)>,
    pub note: Option<Note>,
    /// Deletions whose notice was closed or made way for another one. They keep their time for undo.
    earlier: Vec<Note>,
    /// Folder that dragged meetings are hovering over.
    drop_on: Option<i64>,
    /// `None`: not known yet.
    pub access: Option<Access>,
    /// The explanation next to "Connect calendar" is open.
    pub connecting: bool,
    /// The macOS dialog is waiting for an answer.
    pub asking: bool,
    /// The overview of all suggested folders is open.
    pub reviewing: bool,
    /// The question before Claude gets something again, and where it opens.
    pub allowing: Option<(What, (f32, f32))>,
    /// Meetings deleted since the start. A list that was read right before may still have them.
    pub deleted: HashSet<String>,
}

impl Manage {
    /// `true`: it is another one than before.
    pub fn set_access(&mut self, access: Access) -> bool {
        self.connecting &= access != Access::Granted;
        self.access.replace(access).is_some_and(|before| before != access)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Offer {
    Event,
    Folder,
    /// A misheard name, or who the other voice is.
    Name,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Pick {
    Folder,
    Tags,
    /// All events in the series of the open meeting.
    Series,
    /// Events around the open meeting.
    Event,
    /// Earlier chats about what is open.
    Chats,
    /// Saved questions for the chat.
    Questions,
    /// Meetings for the folder that is shown.
    Meetings,
}

/// A field with a list below, the same for everything one can pick.
pub struct Picker {
    pick: Pick,
    ids: Vec<String>,
    query: TextEdit,
    cursor: usize,
    anchor: Anchor,
}

#[derive(Clone)]
pub enum Anchor {
    Key(String),
    Point(f32, f32),
}

#[derive(Clone)]
pub enum MenuFor {
    /// What the button to record can do.
    Record,
    Meetings(Vec<String>),
    Folder(i64),
}

pub enum Revert {
    Filing(Undo),
    /// Brings a deleted chat back.
    Chat(i64),
    /// Brings declined folder suggestions back.
    Declined(Vec<String>),
    /// Puts a saved question back in its place.
    Question(usize, Question),
    /// Brings deleted meetings and notes back, all under this number.
    Deleted(i64),
    /// Tasks ticked or unticked, one after the other. Taken back one by one.
    Ticks(Vec<Tick>),
    /// The corrections of a meeting before, and what Hex has learned.
    Spelling {
        id: String,
        before: spelling::Corrections,
        forget: Option<(String, String)>,
    },
    /// A suggestion for what to do that was added or, else, dismissed.
    Step {
        id: i64,
        added: bool,
    },
    /// Brings lines back into the transcript.
    Passage {
        batch: i64,
        id: String,
    },
    /// Takes the names from Google Meet off the speakers of a meeting.
    Voices(String),
    /// Turns a meeting back into the notes it was made from.
    Made {
        id: String,
        notes: String,
    },
    /// Takes a meeting from notes out of a recording again.
    Joined(from_notes::Joined),
}

/// `task` of the meeting `id` was ticked, or its tick taken off.
pub struct Tick {
    pub id: String,
    pub task: TaskKey,
    pub done: bool,
    pub text: String,
}

/// What the notice offers for a meeting besides undo.
#[derive(Clone, Copy)]
pub enum Next {
    Again,
    CleanUp,
}

pub struct Note {
    pub text: String,
    pub undo: Option<Revert>,
    /// The same again, but for the whole series or only for these events.
    pub instead: Option<(&'static str, Vec<String>, Option<i64>, Scope)>,
    pub next: Option<(Next, String)>,
    pub until: f64,
}

impl Note {
    /// What goes for good once the time for undo is up.
    fn batch(&self) -> Option<i64> {
        match self.undo {
            Some(Revert::Deleted(batch) | Revert::Passage { batch, .. }) => Some(batch),
            Some(Revert::Joined(ref joined)) => Some(joined.batch),
            _ => None,
        }
    }
}

/// Meetings being dragged.
struct Dragged(Vec<String>);

pub struct Item {
    key: String,
    icon: &'static Icon,
    pub label: String,
    detail: String,
    checked: bool,
    act: Act,
}

#[derive(Clone)]
enum Act {
    Place(Option<i64>),
    Accept(String),
    Create(String),
    Tag(String, bool),
    /// Puts a meeting into the folder that is shown, or takes it out.
    Add(String, bool),
    Open(String),
    Pick(Pick),
    Link(Option<usize>),
    Chat(i64),
    Ask(String),
    EditQuestions,
}

impl State {
    /// Closes whatever floats above the page. It belongs to the page, so it goes when the page does.
    pub fn dismiss(&mut self) {
        let m = &mut self.manage;
        (m.picker, m.menu, m.renaming, m.folder) = (None, None, None, None);
        (m.connecting, m.reviewing, m.allowing) = (false, false, None);
        self.settings.iter_mut().for_each(crate::settings::Settings::close_lists);
        if let Some(open) = &mut self.open {
            open.overlay = None;
        }
    }

    pub fn folder(&self, id: Option<i64>) -> Option<&Folder> {
        self.manage.folders.iter().find(|f| Some(f.id) == id)
    }

    fn meeting(&self, id: &str) -> Option<&Meeting> {
        self.meetings.iter().find(|m| m.id == id)
    }

    /// What commands apply to: the open meeting, otherwise the selection in the list.
    fn targets(&self) -> Vec<String> {
        if self.full_talk().is_some() {
            // Covers the meeting and the list.
            vec![]
        } else if let Some(open) = &self.open {
            // Nothing can be filed before there is a meeting.
            self.meeting(&open.id).map(|m| m.id.clone()).into_iter().collect()
        } else if !self.manage.marked.is_empty() {
            self.listed().filter(|m| self.manage.marked.contains(&m.id)).map(|m| m.id.clone()).collect()
        } else {
            self.chosen().map(|m| m.id.clone()).into_iter().collect()
        }
    }

    /// Click on a row of the list: open, or select with ⌘ or ⇧.
    pub fn row_pressed(&mut self, id: String, tx: &mut Tx) {
        let mods = tx.mods();
        let Some(at) = self.position(&id) else { return };
        if mods.shift {
            let from = self.cursor.unwrap_or(at);
            let range = from.min(at)..=from.max(at);
            let ids: Vec<_> = self.ids().enumerate().filter(|(i, _)| range.contains(i)).map(|(_, id)| id).collect();
            // Notes without a meeting between them stay out, they can’t be filed.
            let ids = ids.into_iter().filter(|id| self.meeting(id).is_some()).map(str::to_owned).collect::<Vec<_>>();
            self.manage.marked.extend(ids);
            self.cursor.get_or_insert(at);
        } else if mods.cmd {
            // A row chosen with the arrow keys belongs to the selection.
            if self.manage.marked.is_empty()
                && let Some(chosen) = self.chosen().map(|m| m.id.clone()).filter(|c| *c != id)
            {
                self.manage.marked.insert(chosen);
            }
            if !self.manage.marked.remove(&id) {
                self.manage.marked.insert(id);
            }
            self.cursor = Some(at);
        } else {
            self.manage.marked.clear();
            self.open_row(id, tx);
            if let Some(open) = &mut self.open {
                open.slides = true;
            }
        }
    }

    /// After moving with ⇧ and an arrow: `from` and the new row are selected; going back deselects.
    pub fn extend_marks(&mut self, from: Option<String>) {
        let Some(to) = self.chosen().map(|m| m.id.clone()) else { return };
        match from.filter(|f| *f != to && self.meeting(f).is_some()) {
            Some(from) if self.manage.marked.contains(&to) => _ = self.manage.marked.remove(&from),
            from => self.manage.marked.extend(from.into_iter().chain([to])),
        }
    }

    pub fn go(&mut self, place: Place, tx: &mut Tx) {
        self.manage.place = place;
        self.manage.tag = None;
        self.go_home(tx);
    }

    /// Runs a change on the writer; `then` runs afterwards on the UI thread.
    pub fn change<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&mut rusqlite::Connection) -> db::Result<T> + Send + 'static,
        then: impl FnOnce(&mut State, T, &mut Tx) + Send + 'static,
    ) {
        let Some(back) = &self.back else { return };
        let app = back.app.clone();
        back.store.run(move |conn| {
            let result = work(conn).map_err(|e| e.to_string());
            app.update(move |s: &mut State, tx: &mut Tx| match result {
                Ok(value) => {
                    then(s, value, tx);
                    s.refresh_today();
                }
                Err(e) => s.failed(e, tx),
            });
        });
        self.reload();
    }

    /// Something the user asked for did not work.
    pub fn failed(&mut self, error: String, tx: &mut Tx) {
        self.note(Note { text: error, undo: None, instead: None, next: None, until: 0.0 }, tx);
    }

    pub fn note(&mut self, mut note: Note, tx: &mut Tx) {
        note.until = note.until.max(tx.clock() + NOTE_SECONDS);
        tx.instant();
        tx.announce(note.text.clone(), LiveRegion::Polite);
        // Something else to say must not make deleting final.
        match self.manage.note.take().filter(|n| n.batch().is_some()) {
            Some(old) if note.undo.is_none() => {
                note.text = format!("{} {}", old.text, note.text);
                (note.undo, note.until) = (old.undo, note.until.max(old.until));
            }
            old => self.manage.earlier.extend(old.filter(|n| n.undo.is_some())),
        }
        tx.wake_at(note.until);
        self.manage.note = Some(note);
    }

    /// Why a key does nothing right now.
    pub fn hint(&mut self, text: &str, tx: &mut Tx) {
        // The way back stays in view while it is offered.
        if self.manage.note.as_ref().is_some_and(|n| n.undo.is_some()) {
            return tx.announce(text.to_owned(), LiveRegion::Polite);
        }
        self.note(Note { text: text.into(), undo: None, instead: None, next: None, until: 0.0 }, tx);
        let until = tx.clock() + HINT_SECONDS;
        self.manage.note.as_mut().unwrap().until = until;
        tx.wake_at(until);
    }

    /// The meetings a key is about, or why there are none.
    fn aimed_at(&mut self, tx: &mut Tx) -> Vec<String> {
        let ids = self.targets();
        if ids.is_empty() && self.full_talk().is_none() {
            let why = if self.open.is_some() { AFTERWARDS } else { "Select a meeting first" };
            self.hint(why, tx);
        }
        ids
    }

    /// The way back for something the page itself says. ⌘Z takes it back like the rest.
    pub fn quiet_note(&mut self, text: String, undo: Revert, tx: &mut Tx) {
        tx.announce(text.clone(), LiveRegion::Polite);
        let until = tx.clock() + NOTE_SECONDS;
        self.manage.earlier.extend(self.manage.note.take_if(|n| n.undo.is_some()));
        self.manage.earlier.push(Note { text, undo: Some(undo), instead: None, next: None, until });
        tx.wake_at(until);
    }

    /// The step was taken back at its place on the page.
    pub fn forget_step(&mut self, step: i64) {
        let about = |n: &Note| matches!(n.undo, Some(Revert::Step { id, .. }) if id == step);
        self.manage.earlier.retain(|n| !about(n));
        self.manage.note.take_if(|n| about(n));
    }

    /// Closing the notice does not shorten the time for undo.
    fn close_note(&mut self, tx: &mut Tx) {
        tx.instant();
        if let Some(mut note) = self.manage.note.take().filter(|n| n.batch().is_some()) {
            note.until = note.until.min(tx.clock() + NOTE_SECONDS);
            tx.wake_at(note.until);
            self.manage.earlier.push(note);
        }
    }

    /// The way back is gone: what this notice was about now goes for good.
    fn expire(&self, note: &Note) {
        if let (Some(batch), Some(back)) = (note.batch(), &self.back) {
            back.store.run(move |conn| {
                if let Err(e) = trash::purge(conn, Some(batch)) {
                    eprintln!("Cannot remove what was deleted: {e}");
                }
            });
            back.store.tidy();
        }
    }

    fn place(&mut self, ids: Vec<String>, folder: Option<i64>, scope: Scope, before: Option<Undo>) {
        if ids.is_empty() {
            return;
        }
        self.manage.marked.clear();
        let targets = ids.clone();
        self.change(
            move |conn| {
                // A folder that was created a moment ago is still needed.
                let mut before = before.unwrap_or_default();
                let created = std::mem::take(&mut before.created);
                filing::undo(conn, &before)?;
                let (mut undo, placed) = filing::place(conn, &targets, folder, scope)?;
                undo.created = created;
                Ok((undo, placed, name_of(conn, folder)?))
            },
            move |s, (undo, placed, name), tx| s.placed(ids, folder, name, undo, placed, tx),
        );
    }

    /// Files meetings where the AI suggests.
    fn accept(&mut self, list: Vec<(String, String)>) {
        self.manage.reviewing = false;
        self.change(
            move |conn| {
                let (undo, placed, folder) = filing::accept(conn, &list)?;
                Ok((list, undo, placed, folder, name_of(conn, Some(folder))?))
            },
            move |s, (list, undo, placed, folder, name), tx| {
                let folders: HashSet<_> = list.iter().map(|(_, name)| name).collect();
                if folders.len() == 1 {
                    return s.placed(
                        list.into_iter().map(|(id, _)| id).collect(),
                        Some(folder),
                        name,
                        undo,
                        placed,
                        tx,
                    );
                }
                let text = format!("Moved {} meetings to {} folders.", list.len(), folders.len());
                s.note(Note { text, undo: Some(Revert::Filing(undo)), instead: None, next: None, until: 0.0 }, tx);
            },
        );
    }

    /// Declines suggestions for good, for a series as a whole, or takes that back.
    fn decline(&mut self, ids: Vec<String>, declined: bool) {
        let all: Vec<&Meeting> = ids.iter().filter_map(|id| self.meeting(id)).collect();
        let whole = self.meetings.iter().filter(|m| all.iter().any(|a| a.series.is_some() && a.series == m.series));
        let ids: Vec<String> = ids.iter().cloned().chain(whole.map(|m| m.id.clone())).collect();
        self.change(
            move |conn| suggest::dismiss(conn, &ids, declined).map(|()| ids),
            move |s, ids, tx| {
                if declined {
                    let undo = Some(Revert::Declined(ids));
                    s.note(
                        Note { text: "Dismissed the suggestion.".into(), undo, instead: None, next: None, until: 0.0 },
                        tx,
                    );
                }
            },
        );
    }

    /// The home page with all meetings is showing.
    pub fn at_all(&self) -> bool {
        self.open.is_none()
            && self.settings.is_none()
            && self.full_talk().is_none()
            && self.manage.place == Place::All
            && !self.searching()
    }

    /// Meetings with a suggested folder, by its name.
    fn suggestions(&self) -> BTreeMap<&str, Vec<&Meeting>> {
        let mut all: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for m in &self.meetings {
            if let Some(name) = &m.suggested {
                all.entry(name.as_str()).or_default().push(m);
            }
        }
        all
    }

    fn placed(
        &mut self,
        ids: Vec<String>,
        folder: Option<i64>,
        name: Option<String>,
        undo: Undo,
        placed: Placed,
        tx: &mut Tx,
    ) {
        let only = if ids.len() == 1 { "Only this event" } else { "Only these events" };
        let what = match (placed, ids.len()) {
            (Placed::Series, _) => "the whole series".into(),
            (Placed::Exception, _) => only.to_lowercase(),
            (Placed::Meetings, 1) => "the meeting".into(),
            (Placed::Meetings, n) => format!("{n} meetings"),
        };
        let future = if placed == Placed::Series { ", including future events" } else { "" };
        let text = match &name {
            Some(name) => format!("Moved {what} to “{name}”{future}."),
            None => format!("Removed {what} from the folder{future}."),
        };
        let instead = match placed {
            Placed::Meetings => None,
            Placed::Series => Some((only, ids, folder, Scope::Single)),
            Placed::Exception => Some(("Whole series", ids, folder, Scope::Series)),
        };
        self.note(Note { text, undo: Some(Revert::Filing(undo)), instead, next: None, until: 0.0 }, tx);
    }

    /// There is something to take back, even if its notice made way for another one.
    fn undoable(&self) -> bool {
        self.manage.note.as_ref().is_some_and(|n| n.undo.is_some()) || !self.manage.earlier.is_empty()
    }

    /// Only what would else go for good says so once more. Any other notice was seen already, or the page says it, and
    /// would look like news. ⌘Z still reaches it.
    fn next_note(&mut self) {
        if self.manage.note.is_none() {
            self.manage.note = self.manage.earlier.pop_if(|n| n.batch().is_some());
        }
    }

    /// Takes back the last change. The one before is next.
    pub fn undo(&mut self, tx: &mut Tx) {
        let note = self.manage.note.take_if(|n| n.undo.is_some()).or_else(|| self.manage.earlier.pop());
        self.next_note();
        match note.and_then(|n| n.undo) {
            Some(Revert::Filing(undo)) => self.change(move |conn| filing::undo(conn, &undo), |_, (), _| {}),
            Some(Revert::Chat(id)) => self.delete_chat(id, false),
            Some(Revert::Declined(ids)) => self.decline(ids, false),
            Some(Revert::Question(i, question)) => self.restore_question(i, question),
            Some(Revert::Deleted(batch)) => self.take_back(
                Revert::Deleted(batch),
                move |conn| Ok((trash::restore(conn, batch)?, chat::list(conn)?)),
                |s, (ids, chats), _| {
                    s.manage.deleted.retain(|id| !ids.contains(id));
                    s.chat.list = chats;
                    s.reload_talks();
                },
            ),
            Some(Revert::Step { id, added }) => self.undo_step(id, added),
            Some(Revert::Voices(id)) => self.take_back(
                Revert::Voices(id.clone()),
                move |conn| voices::give_back(conn, &id),
                |s, (), tx| s.load_transcript(tx),
            ),
            Some(Revert::Made { id, notes }) => self.unmake_meeting(id, notes),
            Some(Revert::Joined(joined)) => self.take_apart(joined, tx),
            Some(Revert::Passage { batch, id }) => self.take_back(
                Revert::Passage { batch, id },
                move |conn| trash::restore_lines(conn, batch),
                |s, _, tx| {
                    s.load_steps();
                    s.load_transcript(tx);
                    s.reload_talks();
                },
            ),
            Some(Revert::Spelling { id, before, forget }) => {
                self.change(
                    move |conn| spelling::set_corrections(conn, &id, &before),
                    |s, (), tx| {
                        s.load_transcript(tx);
                        s.reload_talks();
                    },
                );
                if let (Some((heard, correct)), Some(back)) = (forget, &self.back) {
                    let (hex, app) = (back.hex.clone(), back.app.clone());
                    std::thread::spawn(move || {
                        if let Err(e) = hex.forget(&heard, &correct) {
                            app.update(move |s: &mut State, tx: &mut Tx| {
                                s.failed(format!("Undone here, but Hex still knows “{correct}”: {e}"), tx);
                            });
                        }
                    });
                }
            }
            Some(Revert::Ticks(mut ticks)) => {
                if let Some(last) = ticks.pop() {
                    self.tick_task(&last.id, last.task, !last.done, tx);
                }
                if !ticks.is_empty() {
                    self.ticks_note(ticks, tx);
                }
            }
            None => {}
        }
    }

    /// Like `change`. If it fails, the offer to undo comes back and stays until it is closed.
    pub fn take_back<T: Send + 'static>(
        &mut self,
        undo: Revert,
        work: impl FnOnce(&mut rusqlite::Connection) -> db::Result<T> + Send + 'static,
        then: impl FnOnce(&mut State, T, &mut Tx) + Send + 'static,
    ) {
        self.change(
            move |conn| Ok(work(conn).map_err(|e| e.to_string())),
            move |s, result, tx| match result {
                Ok(value) => then(s, value, tx),
                Err(e) => {
                    let text = format!("Cannot undo: {e}");
                    let note = Note { text, undo: Some(undo), instead: None, next: None, until: f64::INFINITY };
                    s.note(note, tx);
                }
            },
        );
    }

    /// Hides a chat or brings it back; it is only gone for good after the next start.
    pub fn delete_chat(&mut self, id: i64, deleted: bool) {
        self.change(
            move |conn| {
                chat::set_deleted(conn, id, deleted)?;
                chat::list(conn)
            },
            move |s, chats, tx| {
                s.chat.list = chats;
                if deleted {
                    let undo = Some(Revert::Chat(id));
                    s.note(Note { text: "Deleted the chat.".into(), undo, instead: None, next: None, until: 0.0 }, tx);
                }
            },
        );
    }

    pub fn question_deleted(&mut self, i: usize, question: Question, tx: &mut Tx) {
        let text = match question.name.trim() {
            "" => "Deleted the question.".into(),
            name => format!("Deleted “{name}”."),
        };
        self.note(Note { text, undo: Some(Revert::Question(i, question)), instead: None, next: None, until: 0.0 }, tx);
    }

    /// Every tick can be taken back as long as the notice about the last one is there.
    pub fn ticked(&mut self, tick: Tick, tx: &mut Tx) {
        let mut ticks = Vec::new();
        if let Some(Note { undo: Some(Revert::Ticks(before)), .. }) = &mut self.manage.note {
            ticks.append(before);
        }
        ticks.push(tick);
        self.ticks_note(ticks, tx);
    }

    fn ticks_note(&mut self, ticks: Vec<Tick>, tx: &mut Tx) {
        let Some(last) = ticks.last() else { return };
        let short: String = last.text.chars().take(60).collect();
        let more = if short.len() < last.text.len() { "…" } else { "" };
        let text = format!("{} “{short}{more}”", if last.done { "Done:" } else { "Open again:" });
        self.note(Note { text, undo: Some(Revert::Ticks(ticks)), instead: None, next: None, until: 0.0 }, tx);
    }

    /// What ⌘⌫ applies to: like `targets`, and notes without a meeting.
    fn deletable(&self) -> Vec<String> {
        match &self.open {
            Some(open) if self.full_talk().is_none() => vec![open.id.clone()],
            None if self.full_talk().is_none() && self.manage.marked.is_empty() => {
                self.chosen_id().into_iter().filter(|id| id != search::ALL).collect()
            }
            _ => self.targets(),
        }
    }

    /// Deletes meetings, or notes without one, with everything about them. Hex keeps its recording. Until the notice
    /// is gone, undo brings all of it back.
    pub fn delete(&mut self, mut ids: Vec<String>, tx: &mut Tx) {
        // First the recording has to stop.
        ids.retain(|id| !self.record.is_busy(id));
        let Some(back) = &self.back else { return };
        if ids.is_empty() {
            return;
        }
        let batch = live::micros();
        let text = match (self.meeting(&ids[0]), ids.len()) {
            (Some(m), 1) => format!("Deleted “{}”.", brief(&m.title)),
            (None, 1) => "Deleted the notes.".into(),
            (_, n) => format!("Deleted {n} meetings."),
        };
        let text = match ids.iter().filter(|id| back.hex.dir.join(id).is_dir()).count() {
            0 => text,
            1 if ids.len() == 1 => text + " Still in Hex until it expires there.",
            _ => text + " Still in Hex until they expire there.",
        };
        tx.instant();
        self.drop_waiting_for(&ids);
        if self.open.as_ref().is_some_and(|o| ids.contains(&o.id)) {
            self.close();
            self.restore(tx);
        }
        // What could not be written yet has to come back with undo as well.
        let unsaved = self.unsaved.about(&ids);
        self.manage.marked.clear();
        let meetings: Vec<String> = ids.iter().filter(|id| self.meeting(id).is_some()).cloned().collect();
        self.manage.deleted.extend(meetings);
        self.take_off(&ids);
        self.change(
            move |conn| {
                let result = unsaved
                    .iter()
                    .try_for_each(|(place, value)| unsaved::write(conn, place, value.as_deref()))
                    .and_then(|()| trash::delete(conn, &ids, batch))
                    .and_then(|()| chat::list(conn))
                    .map_err(|e| e.to_string());
                Ok((ids, unsaved, result))
            },
            move |s, (ids, unsaved, result), tx| {
                s.chat.list = match result {
                    Ok(chats) => chats,
                    Err(e) => {
                        s.manage.deleted.retain(|id| !ids.contains(id));
                        s.manage.earlier.retain(|n| n.batch() != Some(batch));
                        s.manage.note.take_if(|n| n.batch() == Some(batch));
                        return s.failed(format!("Cannot delete: {e}"), tx);
                    }
                };
                s.unsaved.forget(&unsaved);
                s.cancel_summary(&ids);
                s.cancel_answers(&ids);
                s.reload_talks();
            },
        );
        self.note(Note { text, undo: Some(Revert::Deleted(batch)), instead: None, next: None, until: 0.0 }, tx);
    }

    /// Runs every frame. `true`: the notice has expired.
    pub fn note_faded(&mut self, now: f64) -> bool {
        let old = self.manage.note.take_if(|n| now >= n.until);
        let faded = old.is_some();
        let earlier: Vec<Note> = self.manage.earlier.extract_if(.., |n| now >= n.until).collect();
        old.iter().chain(&earlier).for_each(|n| self.expire(n));
        if faded {
            self.next_note();
        }
        faded
    }

    fn start_rename(&mut self, folder: Option<i64>, tx: &mut Tx) {
        if self.wide.get() {
            self.sidebar.set_open(true);
        } else {
            // Over the page, as there is no room next to it.
            self.sidebar.set_open(false);
            self.sidebar.peek();
        }
        let mut name = TextEdit::new(self.folder(folder).map_or("", |f| &f.name));
        name.set_selection(0, name.text.len());
        name.focused = true;
        self.manage.folder_name = name;
        self.manage.renaming = Some(folder);
        tx.instant();
        tx.focus_when_shown(FOLDER_FIELD, false);
    }

    fn finish_rename(&mut self, tx: &mut Tx) {
        let Some(folder) = self.end_rename(tx) else { return };
        let name = self.manage.folder_name.text.clone();
        if name.trim().is_empty() {
            return;
        }
        match folder {
            Some(id) => self.change(move |conn| filing::rename_folder(conn, id, &name), |_, (), _| {}),
            None => self.change(
                move |conn| filing::create_folder(conn, &name),
                |s, folder, tx| {
                    tx.instant();
                    s.go(Place::Folder(folder), tx);
                },
            ),
        }
    }

    fn end_rename(&mut self, tx: &mut Tx) -> Option<Option<i64>> {
        tx.instant();
        // Hides a sidebar that was only there for the name; it is back once there is room.
        if !self.wide.get() {
            self.sidebar.set_open(true);
        }
        self.manage.renaming.take()
    }

    fn delete_folder(&mut self, id: i64) {
        let Some(name) = self.folder(Some(id)).map(|f| f.name.clone()) else { return };
        self.change(
            move |conn| filing::delete_folder(conn, id),
            move |s, undo, tx| {
                let text = format!("Deleted the folder “{}”. Its meetings are still there.", brief(&name));
                s.note(Note { text, undo: Some(Revert::Filing(undo)), instead: None, next: None, until: 0.0 }, tx);
            },
        );
    }

    /// Opens the picker at its button on the meeting page or at the row in the list.
    pub fn pick(&mut self, pick: Pick, ids: Vec<String>, anchor: Option<Anchor>, tx: &mut Tx) {
        let Some(first) = ids.first() else { return };
        let anchor = anchor.unwrap_or_else(|| {
            let key = match pick {
                Pick::Chats => chat::HISTORY.into(),
                Pick::Questions => chat::FIELD.into(),
                _ if self.open.is_none() && !self.manage.marked.is_empty() => "selection-bar".into(),
                _ if self.open.is_none() => first.clone(),
                Pick::Folder => "pick-folder".into(),
                // Always there, unlike the entries for tags and events.
                Pick::Tags | Pick::Series | Pick::Event => INFO.into(),
                Pick::Meetings => ADD_MEETINGS.into(),
            };
            Anchor::Key(key)
        });
        tx.instant();
        tx.focus_when_shown(PICKER_FIELD, false);
        let mut picker = Picker { pick, ids, query: TextEdit::new(""), cursor: 0, anchor };
        if pick == Pick::Series {
            // Start at the open event.
            picker.cursor = self.items(&picker).iter().position(|i| i.checked).unwrap_or(0);
        }
        self.manage.picker = Some(picker);
        self.manage.menu = None;
    }

    pub fn items(&self, p: &Picker) -> Vec<Item> {
        let query = p.query.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let fits = |s: &str| fold(s).contains(&fold(&query));
        let of = |id: &String| self.meeting(id);
        let mut items = Vec::new();
        match p.pick {
            Pick::Folder => {
                let current: HashSet<_> = p.ids.iter().filter_map(of).map(|m| m.folder).collect();
                let suggested = p.ids.first().and_then(of).and_then(|m| m.suggested.as_ref());
                if let Some(name) = suggested.filter(|name| p.ids.len() == 1 && fits(name)) {
                    items.push(Item {
                        key: "pick-suggested".into(),
                        icon: &glyphs::SPARKLE,
                        label: name.clone(),
                        detail: "Suggested".into(),
                        checked: false,
                        act: Act::Accept(name.clone()),
                    });
                }
                for f in self.manage.folders.iter().filter(|f| fits(&f.name) && Some(&f.name) != suggested) {
                    items.push(Item {
                        key: format!("pick-{}", f.id),
                        icon: &glyphs::FOLDER,
                        label: f.name.clone(),
                        detail: String::new(),
                        checked: current.len() == 1 && current.contains(&Some(f.id)),
                        act: Act::Place(Some(f.id)),
                    });
                }
                if !query.is_empty()
                    && !self.manage.folders.iter().any(|f| f.name.to_lowercase() == query.to_lowercase())
                {
                    items.push(Item {
                        key: "pick-new".into(),
                        icon: &glyphs::PLUS,
                        label: format!("Create “{query}”"),
                        detail: String::new(),
                        checked: false,
                        act: Act::Create(query),
                    });
                } else if query.is_empty() && current.iter().any(Option::is_some) {
                    items.push(Item {
                        key: "pick-none".into(),
                        icon: &glyphs::CLOSE,
                        label: "Remove from folder".into(),
                        detail: String::new(),
                        checked: false,
                        act: Act::Place(None),
                    });
                }
            }
            Pick::Tags => {
                let all = tags(&self.meetings);
                for (tag, _) in all.iter().filter(|(t, _)| fits(t)) {
                    let on = !p.ids.is_empty() && p.ids.iter().filter_map(of).all(|m| m.tags.contains(tag));
                    items.push(Item {
                        key: format!("pick-{tag}"),
                        icon: &TAG,
                        label: tag.clone(),
                        detail: String::new(),
                        checked: on,
                        act: Act::Tag(tag.clone(), !on),
                    });
                }
                if !query.is_empty() && !all.iter().any(|(t, _)| t.to_lowercase() == query.to_lowercase()) {
                    items.push(Item {
                        key: "pick-new".into(),
                        icon: &glyphs::PLUS,
                        label: format!("Create “{query}”"),
                        detail: String::new(),
                        checked: false,
                        act: Act::Tag(query, true),
                    });
                }
            }
            Pick::Series => {
                for m in p.ids.first().and_then(of).map(|m| self.series(m)).into_iter().flatten() {
                    let label = format!("{}, {}", m.day, m.time);
                    if fits(&label) || fits(&m.title) {
                        items.push(Item {
                            key: format!("pick-{}", m.id),
                            icon: &glyphs::FILE_TEXT,
                            label,
                            detail: m.title.clone(),
                            checked: p.ids.contains(&m.id),
                            act: Act::Open(m.id.clone()),
                        });
                    }
                }
                if query.is_empty() {
                    items.push(Item {
                        key: "pick-other".into(),
                        icon: &glyphs::CALENDAR,
                        label: "Choose event…".into(),
                        detail: String::new(),
                        checked: false,
                        act: Act::Pick(Pick::Event),
                    });
                }
            }
            Pick::Event => {
                let current = p.ids.first().and_then(of);
                let choices = self.open.as_ref().map_or(&[][..], |o| &o.choices);
                for (i, c) in choices.iter().enumerate().filter(|(_, c)| fits(&c.event.title)) {
                    items.push(Item {
                        key: format!("pick-{i}"),
                        icon: &glyphs::CALENDAR,
                        label: c.when.clone(),
                        detail: c.event.title.clone(),
                        checked: current.is_some_and(|m| m.event.as_ref() == Some(&c.event.id)),
                        act: Act::Link(Some(i)),
                    });
                }
                if query.is_empty() {
                    items.push(Item {
                        key: "pick-none".into(),
                        icon: &glyphs::CLOSE,
                        label: "No event".into(),
                        detail: String::new(),
                        checked: current.is_some_and(|m| m.event.is_none() && m.event_by_user),
                        act: Act::Link(None),
                    });
                }
            }
            Pick::Meetings => {
                let Place::Folder(here) = self.manage.place else { return items };
                // ponytail: every item is a row of its own; the rest is found by typing.
                for m in self.meetings.iter().filter(|m| fits(&m.title)).take(60) {
                    let on = m.folder == Some(here);
                    let folder = self.folder(m.folder).filter(|_| !on).map(|f| f.name.clone());
                    items.push(Item {
                        key: format!("pick-{}", m.id),
                        icon: &glyphs::FILE_TEXT,
                        label: m.title.clone(),
                        detail: [Some(short_day(&m.day, false)), folder]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" · "),
                        checked: on,
                        act: Act::Add(m.id.clone(), !on),
                    });
                }
            }
            Pick::Chats => {
                // Every item is laid out, so not all of hundreds. Typing finds the others.
                for c in self.chats().filter(|c| fits(&c.question)).take(100) {
                    let folder = match c.scope {
                        chat::Scope::Folder(id) if !matches!(self.manage.place, Place::Folder(_)) => {
                            Some(self.folder(id).map_or("Deleted folder", |f| &f.name))
                        }
                        _ => None,
                    };
                    items.push(Item {
                        key: format!("pick-{}", c.id),
                        icon: &glyphs::CLOCK,
                        label: c.question.split_whitespace().collect::<Vec<_>>().join(" "),
                        detail: folder.into_iter().chain([c.day.as_str()]).collect::<Vec<_>>().join(" · "),
                        checked: false,
                        act: Act::Chat(c.id),
                    });
                }
            }
            Pick::Questions => {
                let scope = self.scope();
                let ready = self.questions.iter().enumerate();
                let ready = ready.filter(|(_, q)| !q.text.trim().is_empty() && q.fits(&scope));
                let mut found: Vec<_> = ready.filter(|(_, q)| fits(&q.name) || fits(&q.text)).collect();
                found.sort_by_key(|(_, q)| !fits(q.label()));
                for (i, q) in found {
                    items.push(Item {
                        key: format!("pick-{i}"),
                        icon: &glyphs::SPARKLE,
                        label: q.label().to_owned(),
                        detail: q.more(),
                        checked: false,
                        act: Act::Ask(q.text.clone()),
                    });
                }
                if query.is_empty() {
                    items.push(Item {
                        key: "pick-edit".into(),
                        icon: &detail::NOTES,
                        label: "Edit questions…".into(),
                        detail: String::new(),
                        checked: false,
                        act: Act::EditQuestions,
                    });
                }
            }
        }
        items
    }

    fn act(&mut self, act: Act, tx: &mut Tx) {
        let Some(picker) = &mut self.manage.picker else { return };
        let ids = picker.ids.clone();
        tx.instant();
        if let Act::Tag(name, on) = act {
            // Stays open: often another tag follows.
            picker.query = TextEdit::new("");
            picker.query.focused = true;
            return self.change(move |conn| filing::tag(conn, &ids, &name, on), |_, (), _| {});
        }
        if let (Act::Add(id, on), Place::Folder(folder)) = (&act, self.manage.place) {
            picker.query.focused = true;
            return self.place(vec![id.clone()], on.then_some(folder), Scope::Auto, None);
        }
        let anchor = picker.anchor.clone();
        self.manage.picker = None;
        match act {
            Act::Place(folder) => self.place(ids, folder, Scope::Auto, None),
            Act::Accept(name) => self.accept(ids.into_iter().map(|id| (id, name.clone())).collect()),
            Act::Create(name) => self.change(
                move |conn| filing::create_folder(conn, &name),
                move |s, folder, _| s.place(ids, Some(folder), Scope::Auto, None),
            ),
            Act::Open(id) => self.open(id, None, tx),
            Act::Pick(pick) => self.pick(pick, ids, Some(anchor), tx),
            Act::Link(choice) => self.link(choice),
            Act::Chat(id) => self.open_chat(id, tx),
            Act::Ask(question) => self.ask_saved(&question, tx),
            Act::EditQuestions => {
                self.open_settings_at(Area::Chat, tx);
            }
            Act::Tag(..) | Act::Add(..) => {}
        }
    }

    fn link(&mut self, choice: Option<usize>) {
        let Some(open) = &self.open else { return };
        let id = open.id.clone();
        let event = choice.and_then(|i| open.choices.get(i)).map(|c| c.event.clone());
        self.change(move |conn| filing::link(conn, &id, event.as_ref(), true), |_, (), _| {});
    }

    /// Queries the events around the open meeting.
    pub fn load_choices(&mut self) {
        let (Some(open), Some(back)) = (&self.open, &self.back) else { return };
        if self.manage.access != Some(Access::Granted) || self.meeting(&open.id).is_none() {
            return;
        }
        let (id, app) = (open.id.clone(), back.app.clone());
        back.store.run(move |conn| {
            let choices = filing::choices(conn, &id).unwrap_or_else(|e| {
                eprintln!("Reading events: {e}");
                Vec::new()
            });
            app.update(move |s: &mut State, _: &mut Tx| {
                if let Some(open) = s.open.as_mut().filter(|o| o.id == id) {
                    open.choices = choices;
                }
            });
        });
    }

    /// The one suggestion a meeting shows; the next one follows when this is answered or dismissed. First where it
    /// belongs, as that helps with the others. The next steps are no part of this. Notes that may belong to it and
    /// the question before the first summaries come before all of these.
    pub fn turn_of(&self, m: &Meeting, open: &Open) -> Option<Offer> {
        if prep::asks(self, open, Some(m)) || detail::asks_first(self, open) {
            return None;
        }
        let unsure = m.event.is_none() && !m.event_by_user && open.choices.iter().any(|c| c.likely);
        if unsure && self.place_in_series(m).is_none() {
            Some(Offer::Event)
        } else if m.suggested.is_some() {
            Some(Offer::Folder)
        } else {
            open.offers.any().then_some(Offer::Name)
        }
    }

    /// All events of the series, newest first. Empty without a series.
    fn series<'a>(&'a self, m: &'a Meeting) -> impl Iterator<Item = &'a Meeting> {
        self.meetings.iter().filter(|o| o.series.is_some() && o.series == m.series)
    }

    /// "3 of 8", counted from the oldest.
    fn place_in_series(&self, m: &Meeting) -> Option<(usize, usize)> {
        let all: Vec<_> = self.series(m).collect();
        Some((all.len() - all.iter().position(|o| o.id == m.id)?, all.len()))
    }

    /// The previous (`-1`) or next (`1`) event of the series.
    fn neighbour(&self, by: isize) -> Option<String> {
        let m = self.meeting(&self.open.as_ref()?.id)?;
        let all: Vec<_> = self.series(m).collect();
        let at = all.iter().position(|o| o.id == m.id)?;
        Some(all.get(at.checked_add_signed(-by)?)?.id.clone())
    }

    fn connect(&mut self) {
        let Some(back) = &self.back else { return };
        let app = back.app.clone();
        self.manage.asking = true;
        // The import notices the permission by itself within seconds and then assigns events.
        calendar::request_access(move |access| {
            app.update(move |s: &mut State, _: &mut Tx| {
                s.manage.asking = false;
                if s.manage.set_access(access) {
                    s.load_places();
                    s.load_steps();
                }
            });
        });
    }
}

/// Keys that work everywhere, also while writing in the text.
pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let step = |s: &mut State, by, tx: &mut Tx| {
        if let Some(id) = s.neighbour(by) {
            tx.instant();
            s.open(id, None, tx);
        }
    };
    if ev.is_command('o') {
        let ids = s.aimed_at(tx);
        s.pick(Pick::Folder, ids, None, tx);
    } else if ev.is_command('t') && ev.mods.shift {
        let ids = s.aimed_at(tx);
        s.pick(Pick::Tags, ids, None, tx);
    } else if ev.is_command('n') && ev.mods.shift {
        s.start_rename(None, tx);
    } else if ev.mods.cmd && ev.mods.alt && ev.key == Key::Left && s.open.is_some() {
        step(s, -1, tx);
    } else if ev.mods.cmd && ev.mods.alt && ev.key == Key::Right && s.open.is_some() {
        step(s, 1, tx);
    } else if let Some(n) = ('1'..='9').position(|c| ev.is_command(c)) {
        let place = if n == 0 { Some(Place::All) } else { s.manage.folders.get(n - 1).map(|f| Place::Folder(f.id)) };
        if let Some(place) = place {
            tx.instant();
            s.go(place, tx);
        }
    } else {
        return false;
    }
    true
}

/// Keys that only work while no text field needs them.
pub fn on_free_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == Key::Escape && s.listening.as_ref().is_some_and(|l| l.playing()) {
        s.stop_listening();
    } else if ev.is_command('z') && s.undoable() {
        tx.instant();
        s.undo(tx);
    } else if ev.key == Key::Escape && s.open.as_ref().is_some_and(|o| o.selected.is_some()) {
        tx.clear_text_selection();
    } else if ev.key == Key::Backspace && ev.mods.cmd && !tx.key_repeat() && !tx.text_focused() && s.passage_selected()
    {
        s.remove_passage(tx);
    } else if ev.key == Key::Backspace && ev.mods.cmd && !tx.key_repeat() && !tx.text_focused() && !s.floating() {
        let ids = s.deletable();
        if ids.is_empty() && s.open.is_none() {
            s.hint("Select a meeting first", tx);
        }
        s.delete(ids, tx);
    } else if ev.is_command('a') && s.open.is_none() {
        s.manage.marked = s.listed().map(|m| m.id.clone()).collect();
    } else if ev.key == Key::Escape && s.open.is_none() && !s.manage.marked.is_empty() {
        s.manage.marked.clear();
    } else {
        return false;
    }
    true
}

fn name_of(conn: &rusqlite::Connection, folder: Option<i64>) -> db::Result<Option<String>> {
    Ok(filing::folders(conn)?.into_iter().find(|f| Some(f.id) == folder).map(|f| f.name))
}

/// Tags by frequency, ties in alphabetical order.
pub fn tags<'a>(meetings: impl IntoIterator<Item = &'a Meeting>) -> Vec<(String, usize)> {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for tag in meetings.into_iter().flat_map(|m| &m.tags) {
        *count.entry(tag).or_default() += 1;
    }
    let mut tags: Vec<_> = count.into_iter().map(|(t, n)| (t.to_owned(), n)).collect();
    tags.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| fold(&a.0).cmp(&fold(&b.0))));
    tags
}

pub fn small(icon: &'static Icon, label: &str, key: &str, k: &Kit) -> El {
    IconButton::new(icon)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help(label.to_owned())
        .build(k)
        .key(key.to_owned())
}

/// Folders and the calendar offer in the sidebar.
pub fn sidebar(s: &State, mut bar: Sidebar, k: &Rc<Kit>) -> Sidebar {
    let m = &s.manage;
    let rows = &row_kit(k);
    let plus = small(&glyphs::PLUS, "New folder  ⇧⌘N", "new-folder", k)
        .on_press(|s: &mut State, tx: &mut Tx| s.start_rename(None, tx));
    bar = bar.child(SidebarHeader::new("Folders").action(plus).build(k).px(10.0).mt(10.0).key("folders"));
    let shown = match &s.open {
        Some(open) => s.meeting(&open.id).and_then(|m| m.folder),
        None if s.searching() => None,
        None => match m.place {
            Place::Folder(id) => Some(id),
            Place::All => None,
        },
    };
    let editing = |row: SidebarRow| {
        row.renaming(
            &m.folder_name,
            |s: &mut State| &mut s.manage.folder_name,
            |s: &mut State, tx: &mut Tx| s.finish_rename(tx),
            |s: &mut State, tx: &mut Tx| _ = s.end_rename(tx),
        )
    };
    let mut count: HashMap<i64, usize> = HashMap::new();
    for id in s.meetings.iter().filter_map(|m| m.folder) {
        *count.entry(id).or_default() += 1;
    }
    for f in &m.folders {
        let id = f.id;
        let selected = shown == Some(id);
        let color = if selected { k.c.icon_base } else { k.c.icon_muted };
        let mark = folder::mark(f, 16.0, selected, color, k);
        let mut line =
            SidebarRow::new(&f.name).avatar(mark).height(32.0).title_style(row_label(selected)).selected(selected);
        if m.renaming == Some(Some(id)) {
            bar = bar.child(editing(line).build(rows).gap(9.0).px(10.0).key(format!("folder-{id}")));
            continue;
        }
        let count = count.get(&id).map(usize::to_string);
        if f.no_ai {
            // In front of the number, so that the numbers stay below each other.
            let count = count.map(|n| text(n).font(k.ty.small).color(k.c.text_muted));
            line = line.trailing(row().gap(6.0).center_y().child(gate::sign(k)).children(count));
        } else if let Some(n) = count {
            line = line.detail(n);
        }
        let mut line = line
            .on_select(move |s: &mut State, tx: &mut Tx| s.go(Place::Folder(id), tx))
            .on_double_click(move |s: &mut State, tx: &mut Tx| s.start_rename(Some(id), tx))
            .build(rows)
            .gap(9.0)
            .px(10.0)
            .motion(QUICK)
            .key(format!("folder-{id}"))
            .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| {
                tx.instant();
                s.manage.menu = Some((MenuFor::Folder(id), at.x, at.y));
            })
            .on_payload_hover(move |s: &mut State, hover, _: &mut Tx| {
                if !hover.left() {
                    s.manage.drop_on = Some(id);
                } else if s.manage.drop_on == Some(id) {
                    s.manage.drop_on = None;
                }
            })
            .on_payload_drop_as::<State, Dragged>(move |s, dragged, _, _| {
                s.manage.drop_on = None;
                s.place(dragged.0.clone(), Some(id), Scope::Auto, None);
            });
        if m.drop_on == Some(id) {
            line = line.fill(k.c.text_accent.alpha(0.18)).border(1.5, k.c.text_accent);
        }
        bar = bar.child(k.focus_ring(line, 2.0, 0.0));
    }
    if m.renaming == Some(None) {
        bar = bar.child(
            editing(SidebarRow::new("").icon(&glyphs::FOLDER).height(32.0))
                .build(rows)
                .gap(9.0)
                .px(10.0)
                .key("folder-new"),
        );
    } else if m.folders.is_empty() && !s.meetings.is_empty() {
        bar = bar.child(
            text("Keep meetings together with a folder for each client or project.")
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap()
                .px(8.0)
                .py(4.0),
        );
    }
    // The page without meetings offers it with an explanation.
    let offered = s.open.is_none() && s.at_all() && s.meetings.is_empty() && s.record.loose.is_empty();
    if !offered && matches!(m.access, Some(Access::NotAsked | Access::Denied)) {
        bar = bar.footer(
            SidebarRow::new("Connect calendar")
                .icon(&glyphs::CALENDAR)
                .height(32.0)
                .selected(m.connecting)
                .on_select(|s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.manage.connecting = true;
                })
                .build(rows)
                .gap(9.0)
                .px(10.0)
                .key(CALENDAR_ROW),
        );
    }
    bar
}

/// Head of the home page: title and tags to filter by.
pub fn home_head(s: &State, title: El, axis: Axis, k: &Kit) -> El {
    let folder = match s.manage.place {
        Place::Folder(id) if !s.searching() => Some(id),
        _ => None,
    };
    let more = folder.map(|id| {
        // Reachable without a mouse, unlike the context menu.
        small(&MORE, "Edit folder", "folder-more", k)
            .on_press(move |_: &mut State, tx: &mut Tx| open_below("folder-more", MenuFor::Folder(id), tx))
    });
    let about = folder.map(|id| folder::context_button(id, k));
    let sign = s.folder(folder).filter(|f| f.no_ai).map(|_| gate::sign(k));
    let mark = s.folder(folder).and_then(|f| folder::head_mark(f, k));
    // Left of the axis, or the name would begin elsewhere than all others.
    let mark = mark.map(|m| row().absolute(6.0 - axis.gap - 28.0, -2.0).child(m));
    let mut head = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .children(mark)
        .child(title.shrink())
        .children(sign)
        .children(about)
        .children(more);
    let open: usize = s.suggestions().values().map(Vec::len).sum();
    let review = (open > 1 && s.at_all()).then(|| {
        let label = text(format!("{open} folder suggestions")).font(k.ty.ui).color(k.c.text_muted);
        let content = row().child(icon(&glyphs::SPARKLE, 14.0).color(k.c.text_accent)).child(label);
        pressed_chip(content, false, k).key(REVIEW).help("Review the suggested folders").on_press(
            |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.manage.reviewing = true;
            },
        )
    });
    let here = s.meetings.iter().filter(|m| folder.is_none() || m.folder == folder);
    let mut all: Vec<String> = tags(here).into_iter().map(|(t, _)| t).take(10).collect();
    // On one line, or the title would sink with every tag.
    if let Some(tag) = s.manage.tag.as_ref().filter(|t| !all.contains(t)) {
        all.push(tag.clone());
    }
    if !s.searching() && (!all.is_empty() || review.is_some()) {
        let line = row().key("filters").min_w(0.0).shrink().gap(2.0).scroll_x().scroll_edge_fade(20.0);
        // It cuts off what is outside, so the ring of the one with the focus needs room inside.
        let mut line = line.padding(3.0).mx(-3.0).my(-3.0).children(review);
        for tag in all {
            let on = s.manage.tag.as_ref() == Some(&tag);
            let color = if on { k.c.text_accent } else { k.c.text_muted };
            let label = text(format!("#{tag}")).font(k.ty.ui).color(color).truncate();
            let chip = pressed_chip(row().child(label), on, k).checked(on).key(format!("filter-{tag}"));
            line = line.child(chip.on_press(move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.manage.tag = (!on).then(|| tag.clone());
                // The tags stay under the pointer.
                let at = s.list_offset.get();
                s.query_changed(tx);
                tx.scroll_to_y(ui::LIST, at);
            }));
        }
        head = head
            .child(row().grow(1.0).min_w(if axis.narrow { 96.0 } else { 140.0 }).justify_end().mr(-8.0).child(line));
    }
    head
}

pub fn pressed_chip(chip: El, on: bool, k: &Kit) -> El {
    let chip = chip.gap(6.0).px(8.0).py(3.0).radius(8.0).center_y().max_w(320.0).role("button").focusable(true);
    let chip = k.focus_ring(k.interactive(chip), 2.0, 0.0);
    if on { chip.fill(k.c.pressed) } else { chip }
}

/// The one line below the title: date, folder, event and people. It never wraps; if there is little space, parts
/// go or get shorter. Everything else is one click away behind the date and the people.
pub fn meta(s: &State, m: &Meeting, open: &Open, width: f32, k: &Kit) -> El {
    // Below that, the words would leave nothing of the name of the folder.
    let wide = width >= 500.0;
    let chip = |glyph: Option<&'static Icon>, label: String, key: &str| {
        let label = (!label.is_empty()).then(|| text(label).font(k.ty.ui).color(k.c.text_muted).truncate().shrink());
        let glyph = glyph.map(|g| icon(g, 14.0).color(k.c.icon_muted));
        pressed_chip(row().children(glyph).children(label), false, k).key(key.to_owned())
    };
    let pick = |chip: El, key: &'static str, pick: Pick| {
        chip.on_press(move |s: &mut State, tx: &mut Tx| {
            s.pick(pick, s.targets(), Some(Anchor::Key(key.into())), tx);
        })
    };
    let show =
        |chip: El, overlay: fn() -> Overlay| chip.on_press(move |s: &mut State, tx: &mut Tx| s.show(overlay(), tx));
    let date = chip(None, format!("{}, {}", short_day(&m.day, wide), m.time), INFO).help("Details  ⇧⌘I");
    let folder = match s.folder(m.folder) {
        Some(f) => {
            let name = text(f.name.clone()).font(k.ty.ui).color(k.c.text_muted).truncate().shrink();
            let mark = folder::mark(f, 14.0, false, k.c.icon_muted, k);
            pressed_chip(row().child(mark).child(name), false, k).key("pick-folder")
        }
        None => chip(Some(&glyphs::PLUS), "Add folder".into(), "pick-folder"),
    };
    let space = if wide { 230.0 } else { 120.0 };
    let folder = folder.max_w(space).min_w(0.0).shrink().help("Move to folder  ⌘O");
    let offer = s.turn_of(m, open);
    let folder = match &m.suggested {
        Some(name) if offer == Some(Offer::Folder) => suggestion(m, name, "pick-folder", space, k),
        _ => pick(folder, "pick-folder", Pick::Folder),
    };
    let mut line = row().key("meta").gap(if wide { 2.0 } else { 0.0 }).pt(4.0).mx(-8.0).center_y();
    line = line.child(show(date, || Overlay::Info)).child(folder);
    if m.from_notes {
        // Where there is no room for the words, the symbol says it.
        let label = wide.then(|| text(FROM_NOTES).font(k.ty.ui).color(k.c.text_muted).nowrap());
        let mark = icon(&detail::NOTES, 14.0).color(k.c.icon_muted);
        let origin = row().key("from-notes").px(8.0).gap(6.0).center_y().child(mark).children(label);
        line = line.child(origin.label(FROM_NOTES).help("Nobody recorded this meeting"));
    }
    line = line.children(gate::sign_of(s, &m.id, k).map(|sign| row().key("no-ai-at").px(8.0).child(sign)));

    // The first one has nowhere to go; the details name its series.
    if let Some((at, count)) = s.place_in_series(m).filter(|(_, count)| *count > 1) {
        let step = |icon, help: &str, key: &str, by: isize| {
            let id = s.neighbour(by);
            let button = small(icon, help, key, k);
            match id {
                Some(id) => button.on_press(move |s: &mut State, tx: &mut Tx| s.open(id.clone(), None, tx)),
                None => button.opacity(0.35).focusable(false),
            }
        };
        let place = (width >= 380.0).then(|| {
            let chip = chip(None, format!("{at} of {count}"), "pick-event").px(4.0).help("All meetings in this series");
            pick(chip, "pick-event", Pick::Series)
        });
        let steps = row()
            .key("series")
            .center_y()
            .child(step(&glyphs::CHEVRON_LEFT, "Previous event  ⌥⌘←", "series-previous", -1))
            .children(place)
            .child(step(&glyphs::CHEVRON_RIGHT, "Next event  ⌥⌘→", "series-next", 1));
        line = line.child(steps);
    } else if offer == Some(Offer::Event) {
        let label = if wide { "Which event?" } else { "Event?" };
        let ask = chip(Some(&glyphs::CALENDAR), label.into(), "pick-event").fill(k.c.text_accent.alpha(0.1));
        let no = small(&glyphs::CLOSE, "It belongs to no event", "no-event", k)
            .on_press(|s: &mut State, _: &mut Tx| s.link(None));
        let ask = pick(ask.help("Several events fit this recording"), "pick-event", Pick::Event);
        line = line.child(row().key("event-offer").center_y().child(ask).child(no));
    }
    let people = (m.attendees.len() + 1).max(open.people.len());
    if !m.attendees.is_empty() || !open.people.is_empty() {
        let label = match people {
            n if !wide => n.to_string(),
            1 => "1 person".into(),
            n => format!("{n} people"),
        };
        line = line.child(show(chip(Some(&PEOPLE), label, PEOPLE_KEY).help("People  ⇧⌘P"), || Overlay::People));
    }
    if !m.tags.is_empty() && width >= 560.0 {
        let chip = chip(None, hashed(&m.tags), "pick-tags").max_w(130.0).min_w(0.0).shrink().help("Tags  ⇧⌘T");
        line = line.child(pick(chip, "pick-tags", Pick::Tags));
    }
    if s.open_steps() > 0 {
        let full = match s.open_steps() {
            1 => "1 next step".to_owned(),
            n => format!("{n} next steps"),
        };
        // The name of the folder needs the room.
        let label = if wide { full.clone() } else { s.open_steps().to_string() };
        let chip = chip(Some(&DOWN), label, "go-to-steps").label(full).help("Next steps  ⇧⌘A");
        line = line.child(chip.on_press(|s: &mut State, tx: &mut Tx| s.go_to_steps(tx)));
    }
    line
}

/// "Thursday, March 5" as "Thu, Mar 5" ("Tomorrow" stays) or, without the weekday, "Mar 5".
pub fn short_day(day: &str, weekday: bool) -> String {
    let short = |s: &str| s.chars().take(3).collect::<String>();
    let Some((name, date)) = day.split_once(", ") else { return day.into() };
    let date = date.split_once(' ').map_or(date.to_owned(), |(month, rest)| format!("{} {rest}", short(month)));
    let name = if name == "Tomorrow" { name.into() } else { short(name) };
    if weekday { format!("{name}, {date}") } else { date }
}

fn hashed(tags: &[String]) -> String {
    tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join("  ")
}

/// Behind the date: everything about the recording and its event.
pub fn info(s: &State, m: &Meeting, k: &Kit) -> El {
    let facts = [m.duration_ms.map(duration), m.app.clone()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let mut list = col()
        .w_full()
        .child(text(format!("{}, {}", m.day, m.time)).font(k.ty.ui_medium).color(k.c.text_base).px(10.0).pt(4.0))
        .child(text(facts).font(k.ty.ui).color(k.c.text_muted).wrap().px(10.0).pb(6.0));
    let entry = |glyph: &'static Icon, label: String, detail: String, key: &str, pick: Pick| {
        let line = row()
            .key(key.to_owned())
            .w_full()
            .min_h(32.0)
            .px(10.0)
            .py(5.0)
            .gap(8.0)
            .radius(8.0)
            .center_y()
            .role("button")
            .label(label.clone())
            .focusable(true)
            .child(icon(glyph, 14.0).color(k.c.icon_muted))
            .child(text(label).font(k.ty.ui).color(k.c.text_base).wrap().grow(1.0).min_w(0.0))
            .child(text(detail).font(k.ty.ui).color(k.c.text_muted));
        k.focus_ring(k.interactive(line), 2.0, 0.0).on_press(move |s: &mut State, tx: &mut Tx| {
            s.dismiss();
            s.pick(pick, s.targets(), Some(Anchor::Key(INFO.into())), tx);
        })
    };
    if m.event.is_some() || s.manage.access == Some(Access::Granted) {
        let (label, detail) = match &m.event {
            Some(_) => (m.planned.clone().unwrap_or_else(|| "Untitled event".into()), "Change"),
            None => ("Choose event".into(), ""),
        };
        list = list.child(entry(&glyphs::CALENDAR, label, detail.into(), "info-event", Pick::Event));
    }
    if let Some((at, count)) = s.place_in_series(m) {
        let place = format!("{at} of {count}");
        list = list.child(entry(&glyphs::CLOCK, "Meetings in this series".into(), place, "info-series", Pick::Series));
    }
    let tags = if m.tags.is_empty() { "Add tags".into() } else { hashed(&m.tags) };
    list.child(entry(&TAG, tags, String::new(), "info-tags", Pick::Tags))
}

/// The guests who are not already there as a speaker. If several share the name, nobody knows which one it is, and all
/// of them stay.
fn not_speaking<'a>(guests: &'a [String], people: &[(String, String)]) -> Vec<&'a String> {
    let name = |raw: &str| names::person(raw).map(|n| n.to_lowercase());
    let speaks = |n: &str| people.iter().any(|(_, p)| name(p).as_deref() == Some(n));
    let alone = |n: &str| guests.iter().filter(|g| name(g).as_deref() == Some(n)).count() == 1;
    guests.iter().filter(|g| !name(g).is_some_and(|n| speaks(&n) && alone(&n))).collect()
}

/// Behind the people: who spoke, with names to correct, and who was invited.
pub fn people(s: &State, m: &Meeting, open: &Open, k: &Kit) -> El {
    let heading = |s: &str| text(s.to_owned()).font(k.ty.ui).color(k.c.text_muted).px(10.0).pt(6.0).pb(2.0);
    let mut list = col().w_full().max_h(380.0).min_h(0.0).shrink().scroll(Default::default());
    if !open.people.is_empty() {
        list = list.child(heading("Speakers"));
    }
    let offer =
        names::speaker_offer(open, k).filter(|_| s.turn_of(m, open) == Some(Offer::Name) && open.offers.word.is_none());
    list = list.children(offer.map(|o| o.key("offer").pl(10.0).pr(4.0).pb(6.0)));
    for (key, name) in &open.people {
        let line = row()
            .key(format!("person-{key}"))
            .w_full()
            .min_h(30.0)
            .px(10.0)
            .gap(8.0)
            .radius(8.0)
            .center_y()
            .child(text(name.clone()).font(k.ty.ui).color(detail::speaker_color(key, k)).truncate());
        list = list.child(detail::renamable(line, PEOPLE_KEY.into(), key, k));
    }
    let silent = not_speaking(&m.attendees, &open.people);
    if !silent.is_empty() {
        list = list.child(heading("Invited"));
    }
    for raw in silent {
        let (name, domain) = filing::guest(raw);
        let mut line = row()
            .key(format!("invited-{raw}"))
            .w_full()
            .min_h(28.0)
            .px(10.0)
            .gap(8.0)
            .center_y()
            .child(text(name).font(k.ty.ui).color(k.c.text_base).truncate().shrink());
        if let Some(domain) = domain {
            let from = text(domain.to_owned()).font(k.ty.ui).color(k.c.text_muted).truncate().shrink();
            line = line.child(from).help(format!("{raw}\nThe name is guessed from the address."));
        }
        list = list.child(line);
    }
    list
}

/// A folder suggested by the AI, in the place of the folder: one click files the meeting there, another one on the
/// cross declines. ⌘O offers it along with all other folders.
fn suggestion(m: &Meeting, name: &str, key: &str, width: f32, k: &Kit) -> El {
    let (id, list) = (m.id.clone(), vec![(m.id.clone(), name.to_owned())]);
    let label = text(format!("{name}?")).font(k.ty.ui).color(k.c.text_muted).truncate().shrink();
    // The dashes say that it is not settled.
    let accept = pressed_chip(row().child(label), false, k)
        .px(7.0)
        .py(1.0)
        .radius(7.0)
        .border(1.0, k.c.text_muted.alpha(0.7))
        .border_dash(3.0, 2.5)
        .key(key.to_owned())
        .min_w(0.0)
        .shrink()
        .help(format!("Suggested folder. Click to move to “{name}”"))
        .label(format!("Move “{}” to the suggested folder “{name}”", m.title))
        .on_press(move |s: &mut State, _: &mut Tx| s.accept(list.clone()));
    let decline = small(&glyphs::CLOSE, "Dismiss suggestion", &format!("decline-{}", m.id), k)
        .label(format!("Dismiss the folder “{name}” for “{}”", m.title))
        .on_press(move |s: &mut State, _: &mut Tx| s.decline(vec![id.clone()], true));
    row().max_w(width).min_w(0.0).shrink().gap(4.0).center_y().child(accept).child(decline)
}

/// All suggestions at once, before anything is created.
fn review_view(s: &State, k: &Rc<Kit>, glass: bool, layer: &mut Vec<El>) {
    let all = s.suggestions();
    let mut list = col().w_full().max_h(340.0).min_h(0.0).shrink().scroll(Default::default()).scroll_edge_fade(20.0);
    for (name, meetings) in &all {
        let new = !s.manage.folders.iter().any(|f| f.name == **name);
        let ids: Vec<String> = meetings.iter().map(|m| m.id.clone()).collect();
        let titles = meetings.iter().take(3).map(|m| m.title.as_str()).collect::<Vec<_>>().join(", ");
        let more = if meetings.len() > 3 { format!(" and {} more", meetings.len() - 3) } else { String::new() };
        let head = row()
            .gap(8.0)
            .center_y()
            .child(match s.manage.folders.iter().find(|f| f.name == **name) {
                Some(f) => folder::mark(f, 14.0, false, k.c.icon_muted, k),
                None => icon(&glyphs::FOLDER, 14.0).color(k.c.icon_muted),
            })
            .child(text(name.to_string()).font(k.ty.ui_medium).color(k.c.text_base).truncate().shrink())
            .children(new.then(|| text("New folder").font(k.ty.ui).color(k.c.text_accent)));
        let names = col()
            .grow(1.0)
            .min_w(0.0)
            .child(head)
            .child(text(titles + &more).font(k.ty.ui).color(k.c.text_muted).wrap().pl(22.0));
        let decline = small(&glyphs::CLOSE, "Dismiss", &format!("review-decline-{name}"), k)
            .on_press(move |s: &mut State, _: &mut Tx| s.decline(ids.clone(), true));
        let line = row().key(format!("review-{name}")).w_full().px(10.0).py(6.0).gap(8.0);
        list = list.child(line.child(names).child(decline));
    }
    let every: Vec<(String, String)> =
        all.iter().flat_map(|(name, list)| list.iter().map(|m| (m.id.clone(), name.to_string()))).collect();
    let go =
        Button::new(if every.len() == 1 { "Move 1 meeting".into() } else { format!("Move {} meetings", every.len()) })
            .variant(ButtonVariant::Contrast)
            .disabled(every.is_empty())
            .on_press(move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.accept(every.clone());
            })
            .build(k)
            .key("accept-all");
    detail::popover("review", "Suggested folders", k, glass)
        .on_close_tx(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.manage.reviewing = false;
        })
        .anchor_key(REVIEW)
        .focus_return_key(REVIEW)
        .placement(Placement::BottomEnd)
        .width(380.0)
        .child(list)
        .child(row().w_full().justify_end().pt(6.0).child(go))
        .build_overlay(k, layer);
}

/// The folder of a meeting in the list, always at the same place so that one can skim it. Without a folder, an
/// offer that only shows on the row under the pointer or chosen with the keys.
pub fn folder_of(s: &State, m: &Meeting, chosen: bool, axis: Axis, k: &Kit) -> El {
    let (id, key) = (m.id.clone(), format!("folder-of-{}", m.id));
    let place = row().h(22.0).center_y();
    if let Some(name) = &m.suggested {
        let width = if axis.narrow { 118.0 } else { FOLDER };
        return place.w(width).child(suggestion(m, name, &key, width, k));
    }
    let (mark, name) = match s.folder(m.folder) {
        Some(f) => (folder::mark(f, 16.0, false, k.c.icon_muted, k), f.name.clone()),
        None => (icon(&glyphs::PLUS, 16.0).color(k.c.icon_muted), "Add folder".into()),
    };
    let set = m.folder.is_some();
    // Without the room its symbol says it.
    let words = (!axis.narrow).then(|| text(name.clone()).font(k.ty.ui).color(k.c.text_muted).truncate().shrink());
    let chip = pressed_chip(row().child(mark).children(words), false, k).gap(9.0).key(key.clone());
    let chip = chip.max_w(FOLDER + 8.0).help(if axis.narrow { name.clone() } else { "Move to folder  ⌘O".into() });
    let label =
        if set { format!("Folder of “{}”: {name}", m.title) } else { format!("Add “{}” to a folder", m.title) };
    let mut chip = chip.label(label).on_press(move |s: &mut State, tx: &mut Tx| {
        s.pick(Pick::Folder, vec![id.clone()], Some(Anchor::Key(key.clone())), tx)
    });
    if !set && !chosen {
        chip = chip.group_opacity(0.0, 1.0);
    }
    let place = if axis.narrow { place } else { place.w(FOLDER) };
    // Only the symbol: it ends where the buttons above do.
    if axis.narrow { place.child(chip.mr(-8.0)) } else { place.child(chip.ml(-8.0)) }
}

/// Makes a row of the list draggable and gives it the context menu.
pub fn row_actions(line: El, m: &Meeting) -> El {
    let (id, dragged) = (m.id.clone(), m.id.clone());
    let selection = |s: &State, id: &String| {
        if s.manage.marked.contains(id) { s.targets() } else { vec![id.clone()] }
    };
    line.on_drag_payload(move |s: &State| Some(rune::DragPayload::new(Dragged(selection(s, &dragged)))))
        .drag_preview_label(m.title.clone())
        .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| {
            tx.instant();
            let ids = selection(s, &id);
            s.manage.menu = Some((MenuFor::Meetings(ids), at.x, at.y));
        })
}

/// Below the button, also when it was pressed with the keyboard, and with the same right edge.
pub fn open_below(key: &'static str, menu: MenuFor, tx: &mut Tx) {
    tx.read_layout(key, move |s: &mut State, at, tx| {
        let Some([x, y, w, h]) = at else { return };
        tx.instant();
        s.manage.menu = Some((menu, x + w - MENU, y + h + 4.0));
    });
}

/// The menu of the open page.
pub fn page_menu(id: &str, k: &Kit) -> El {
    const KEY: &str = "page-menu";
    let id = id.to_owned();
    let button = IconButton::new(&MORE).variant(IconButtonVariant::GhostMuted).control_size(ControlSize::Large);
    let open = move |_: &mut State, tx: &mut Tx| open_below(KEY, MenuFor::Meetings(vec![id.clone()]), tx);
    button.help("More").build(k).key(KEY).on_press(open)
}

/// Whatever floats above everything. `left`: width of the sidebar, `glass`: transparency is allowed.
pub fn overlays(s: &State, k: &Rc<Kit>, (left, height): (f32, f32), glass: bool, layer: &mut Vec<El>) {
    let m = &s.manage;
    let mut bars = Vec::new();
    // It says the same, and in a small window it would cover the buttons.
    let cleaning = matches!(s.open.as_ref().and_then(|o| o.overlay.as_ref()), Some(Overlay::Leftovers { .. }));
    if let Some(note) = m.note.as_ref().filter(|_| !cleaning) {
        bars.push(note_bar(note, k));
    }
    if !m.marked.is_empty() && s.open.is_none() {
        bars.push(selection_bar(m.marked.len(), k));
    }
    if !bars.is_empty() {
        let bars = bars.into_iter().map(|bar| {
            let bar = bar
                .gap(6.0)
                .pl(16.0)
                .pr(8.0)
                .py(6.0)
                .min_h(44.0)
                .radius(14.0)
                .center_y()
                .border(1.0, k.c.border_base)
                .shadow(8.0, 28.0, rune::Color::BLACK.alpha(if k.dark { 0.45 } else { 0.16 }));
            if glass {
                bar.backdrop_blur(28.0).fill(k.c.layer_01.alpha(if k.dark { 0.72 } else { 0.78 }))
            } else {
                bar.fill(k.c.layer_01)
            }
        });
        // Above the question field and a chat.
        let field = if s.settings.is_some() { 0.0 } else { 56.0 };
        let chat = s.floating_talk().map_or(0.0, |_| chat::panel_height(height));
        let stack = col().key("bars").pin(Some(left), None, Some(0.0), Some(20.0 + field + chat));
        layer.push(stack.px(16.0).gap(8.0).items_center().children(bars));
    }
    if let Some(allowing) = &m.allowing {
        gate::allow_view(s, allowing, k, glass, layer);
    }
    if let Some((target, x, y)) = &m.menu {
        menu(s, target, *x, *y, k, glass, layer);
    }
    if let Some(picker) = &m.picker {
        picker_view(s, picker, k, glass, layer);
    }
    if let Some(editing) = &m.folder {
        folder::view(s, editing, k, (glass, height), layer);
    }
    if m.reviewing && s.at_all() {
        review_view(s, k, glass, layer);
    }
    if m.connecting {
        connect_view(m.access == Some(Access::Denied), m.asking, k, glass, layer);
    }
}

/// A title short enough for a notice of one or two lines.
fn brief(title: &str) -> String {
    match title.char_indices().nth(48) {
        Some((at, _)) => format!("{}…", title[..at].trim_end()),
        None => title.to_owned(),
    }
}

fn note_bar(note: &Note, k: &Kit) -> El {
    let line = text(note.text.clone()).font(k.ty.ui).color(k.c.text_base).wrap().shrink();
    let button = |label: &str, key: &str| {
        Button::new(label).variant(ButtonVariant::Ghost).control_size(ControlSize::Small).build(k).key(key.to_owned())
    };
    let mut bar = row().key("notice").max_w(640.0).child(line);
    if let Some((label, ids, folder, scope)) = &note.instead {
        let (ids, folder, scope) = (ids.clone(), *folder, *scope);
        bar = bar.child(button(label, "instead").on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            let before = s.manage.note.take().and_then(|n| match n.undo? {
                Revert::Filing(undo) => Some(undo),
                Revert::Chat(_)
                | Revert::Declined(_)
                | Revert::Question(..)
                | Revert::Deleted(..)
                | Revert::Ticks(_)
                | Revert::Spelling { .. }
                | Revert::Step { .. }
                | Revert::Voices(_)
                | Revert::Made { .. }
                | Revert::Joined(_)
                | Revert::Passage { .. } => None,
            });
            s.place(ids.clone(), folder, scope, before);
        }));
    }
    if let Some((next, id)) = &note.next {
        let (next, id) = (*next, id.clone());
        let label = if matches!(next, Next::Again) { "Summarize again" } else { "Clean up…" };
        bar = bar.child(button(label, "next").on_press(move |s: &mut State, tx: &mut Tx| {
            // The page may be another one by now.
            let at = tx.press_point().map(|p| [p.window_x, p.window_y - 32.0, 1.0, 1.0]);
            s.open(id.clone(), None, tx);
            match next {
                Next::Again => {
                    s.manage.note = None;
                    s.regenerate(false, tx);
                }
                Next::CleanUp => s.show(Overlay::Leftovers { own: false, at }, tx),
            }
        }));
    }
    if note.undo.is_some() {
        bar = bar.child(button("Undo", "undo").on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.undo(tx);
        }));
    }
    bar.child(small(&glyphs::CLOSE, "Close", "notice-close", k).on_press(|s: &mut State, tx: &mut Tx| s.close_note(tx)))
}

fn selection_bar(count: usize, k: &Kit) -> El {
    let button = |icon: &'static Icon, label: &str, key: &str, pick: Pick| {
        Button::new(label)
            .icon(icon)
            .variant(ButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut State, tx: &mut Tx| s.pick(pick, s.targets(), None, tx))
            .build(k)
            .key(key.to_owned())
    };
    row()
        .key("selection-bar")
        .child(text(format!("{count} selected")).font(k.ty.ui_medium).color(k.c.text_base).mr(4.0))
        .child(button(&glyphs::FOLDER, "Folder", "selection-folder", Pick::Folder).help("Move to folder  ⌘O"))
        .child(button(&TAG, "Tags", "selection-tags", Pick::Tags).help("Tags  ⇧⌘T"))
        .child(
            Button::new("Delete")
                .icon(&chat::TRASH)
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut State, tx: &mut Tx| s.delete(s.targets(), tx))
                .build(k)
                .key("selection-delete")
                .help("Delete  ⌘⌫"),
        )
        .child(small(&glyphs::CLOSE, "Clear selection  Esc", "selection-clear", k).on_press(
            |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.manage.marked.clear();
            },
        ))
}

fn menu(s: &State, target: &MenuFor, x: f32, y: f32, k: &Kit, glass: bool, layer: &mut Vec<El>) {
    let mut menu =
        Menu::new("context-menu").at(x, y).open(true).min_width(MENU).on_close_tx(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.manage.menu = None;
        });
    if glass {
        menu = menu.backdrop_blur(28.0).surface_fill(k.c.layer_01.alpha(if k.dark { 0.72 } else { 0.78 }));
    }
    match target {
        MenuFor::Record => {
            menu = menu
                .item(
                    MenuItem::new("Record")
                        .icon(&record::RECORD)
                        .shortcut("⌘N")
                        .on_select_tx(|s: &mut State, tx: &mut Tx| s.record(tx)),
                )
                .item(
                    MenuItem::new("Notes only")
                        .icon(&detail::NOTES)
                        .shortcut("⌥⌘N")
                        .on_select_tx(|s: &mut State, tx: &mut Tx| s.take_notes(tx)),
                );
        }
        MenuFor::Folder(id) => {
            let id = *id;
            menu = menu
                .item(
                    MenuItem::new("Rename")
                        .on_select_tx(move |s: &mut State, tx: &mut Tx| s.start_rename(Some(id), tx)),
                )
                .item(MenuItem::new("Icon and color…").on_select_tx(move |s: &mut State, tx: &mut Tx| {
                    s.edit_look(id, Anchor::Point(x, y), tx);
                }))
                .item(MenuItem::new("Context and template…").on_select_tx(move |s: &mut State, tx: &mut Tx| {
                    s.edit_context(id, Anchor::Point(x, y), tx);
                }))
                .item(gate::menu_item(s, What::Folder(id), (x, y)))
                .separator()
                .item(
                    MenuItem::new("Delete folder")
                        .danger(true)
                        .on_select_tx(move |s: &mut State, _: &mut Tx| s.delete_folder(id)),
                );
        }
        MenuFor::Meetings(ids) => {
            // Opened from the page itself.
            let here = s.open.is_some();
            let no_ai = |id: &String| gate::menu_item(s, What::Page(id.clone()), (x + MENU, y));
            if let (Some(open), [id]) = (&s.open, &ids[..]) {
                let notices = notice::offered(s, id);
                for which in notices {
                    let id = id.clone();
                    menu = menu.item(
                        MenuItem::new(which.label())
                            .icon(&glyphs::COPY)
                            .on_select_tx(move |s: &mut State, tx: &mut Tx| s.copy_notice(*which, &id, tx)),
                    );
                }
                if !notices.is_empty() {
                    menu = menu.separator();
                }
                // Nothing else to do while Hex is still at it or as long as there is nothing.
                if s.record.is_busy(id) || open.transcript.is_none() && open.is_blank() {
                    return menu.item(no_ai(id)).build_overlay(k, layer);
                }
            }
            if let ([id], false) = (&ids[..], here) {
                let id = id.clone();
                menu = menu
                    .item(MenuItem::new("Open").icon(&glyphs::FILE_TEXT).on_select_tx(
                        move |s: &mut State, tx: &mut Tx| {
                            s.manage.marked.clear();
                            s.open(id.clone(), None, tx);
                        },
                    ))
                    .separator();
            }
            let pick = |label: &str, shortcut: &str, icon, pick| {
                let ids = ids.clone();
                MenuItem::new(label).icon(icon).shortcut(shortcut).on_select_tx(move |s: &mut State, tx: &mut Tx| {
                    s.pick(pick, ids.clone(), Some(Anchor::Point(x, y)), tx)
                })
            };
            // Notes without a meeting can’t be filed.
            let meetings = ids.iter().any(|id| s.meeting(id).is_some());
            if meetings {
                menu = menu.item(pick("Move to folder…", "⌘O", &glyphs::FOLDER, Pick::Folder)).item(pick(
                    "Tags…",
                    "⇧⌘T",
                    &TAG,
                    Pick::Tags,
                ));
            }
            if ids.iter().filter_map(|id| s.meeting(id)).any(|m| m.folder.is_some()) {
                let ids = ids.clone();
                menu = menu.separator().item(
                    MenuItem::new("Remove from folder")
                        .icon(&glyphs::CLOSE)
                        .on_select_tx(move |s: &mut State, _: &mut Tx| s.place(ids.clone(), None, Scope::Auto, None)),
                );
            }
            if meetings {
                menu = menu.separator();
            }
            let label = match ids.len() {
                _ if !meetings => "Delete notes".into(),
                1 => "Delete meeting".into(),
                n => format!("Delete {n} meetings"),
            };
            if here && s.can_wish() {
                menu = menu.item(
                    MenuItem::new("Summarize again, but…")
                        .icon(&glyphs::SPARKLE)
                        .on_select_tx(|s: &mut State, tx: &mut Tx| s.wish(true, tx)),
                );
            }
            if here && s.can_suggest_steps() {
                menu = menu.item(
                    MenuItem::new("Suggest next steps")
                        .icon(&glyphs::SPARKLE)
                        .on_select_tx(|s: &mut State, tx: &mut Tx| s.suggest_steps(tx)),
                );
            }
            if let ([id], true) = (&ids[..], here) {
                menu = menu.item(no_ai(id)).separator();
            }
            let ids = ids.clone();
            menu = menu.item(
                MenuItem::new(label)
                    .icon(&chat::TRASH)
                    .shortcut("⌘⌫")
                    .danger(true)
                    .on_select_tx(move |s: &mut State, tx: &mut Tx| s.delete(ids.clone(), tx)),
            );
        }
    }
    menu.build_overlay(k, layer);
}

fn picker_view(s: &State, p: &Picker, k: &Rc<Kit>, glass: bool, layer: &mut Vec<El>) {
    let (label, placeholder) = match p.pick {
        Pick::Folder => ("Choose folder", "Find or create folder"),
        Pick::Tags => ("Tags", "Find or create tag"),
        Pick::Series => ("Meetings in this series", "Find meeting"),
        Pick::Event => ("Choose event", "Find event"),
        Pick::Chats => ("Earlier chats", "Find chat"),
        Pick::Questions => ("Saved questions", "Find question"),
        Pick::Meetings => ("Add meetings", "Find meeting"),
    };
    let items = s.items(p);
    let field = TextInput::new(&p.query)
        .label(label)
        .placeholder(placeholder)
        .width(None)
        .on_edit_opt(|s: &mut State| s.manage.picker.as_mut().map(|p| &mut p.query))
        .on_change(|s: &mut State, _: &mut Tx| {
            if let Some(p) = &mut s.manage.picker {
                p.cursor = 0;
            }
        })
        .on_key(|s: &mut State, ev, tx: &mut Tx| {
            let Some(p) = &s.manage.picker else { return false };
            let items = s.items(p);
            let cursor = p.cursor.min(items.len().saturating_sub(1));
            let next = match ev.key {
                Key::Down => (cursor + 1).min(items.len().saturating_sub(1)),
                Key::Up => cursor.saturating_sub(1),
                Key::Enter => {
                    if let Some(item) = items.into_iter().nth(cursor) {
                        s.act(item.act, tx);
                    }
                    return true;
                }
                _ => return false,
            };
            tx.instant();
            if let Some(item) = items.get(next) {
                tx.scroll_into_view_in(PICKER_LIST, item.key.clone());
            }
            if let Some(p) = &mut s.manage.picker {
                p.cursor = next;
            }
            true
        })
        .build(k)
        .key(PICKER_FIELD);
    let cursor = p.cursor.min(items.len().saturating_sub(1));
    let mut list =
        col().key(PICKER_LIST).w_full().max_h(280.0).min_h(0.0).shrink().scroll(Default::default()).role("listbox");
    if items.is_empty() {
        let hint = match p.pick {
            Pick::Folder => "No folders yet. Type a name to create one.",
            Pick::Tags => "No tags yet. Type a name to create one.",
            _ => "Nothing found.",
        };
        list = list.child(text(hint).font(k.ty.ui).color(k.c.text_muted).wrap().px(10.0).py(8.0));
    }
    // A word such as "Suggested" stays whole, only sentences give way.
    let detail = |words: String| {
        let whole = words.chars().count() <= 12;
        let words = text(words).font(k.ty.ui).color(k.c.text_muted).grow(1.0);
        if whole { words.nowrap() } else { words.truncate().min_w(0.0) }
    };
    for (i, item) in items.into_iter().enumerate() {
        let act = item.act;
        let line = row()
            .key(item.key)
            .w_full()
            .min_h(32.0)
            .px(10.0)
            .gap(8.0)
            .radius(8.0)
            .center_y()
            .role("option")
            .checked(item.checked)
            // The field keeps focus so that typing can continue.
            .focusable(false)
            .preserve_focus_on_press(true)
            .child(match &act {
                Act::Place(id @ Some(_)) if let Some(f) = s.folder(*id) => {
                    folder::mark(f, 14.0, false, k.c.icon_muted, k)
                }
                _ => icon(item.icon, 14.0).color(k.c.icon_muted),
            })
            .child(text(item.label).font(k.ty.ui).color(k.c.text_base).truncate().shrink())
            .child(detail(item.detail))
            .children(item.checked.then(|| icon(&glyphs::CHECK, 14.0).color(k.c.text_accent)))
            .on_press(move |s: &mut State, tx: &mut Tx| s.act(act.clone(), tx));
        let line = k.interactive(line);
        list = list.child(if i == cursor { ui::chosen(line, k.c.pressed) } else { line });
    }
    let writing = s.open.as_ref().is_some_and(|o| o.doc.focused);
    let mut popover = detail::popover("picker", label, k, glass)
        .on_close_tx(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.manage.picker = None;
        })
        .placement(Placement::BottomStart)
        .width(match p.pick {
            Pick::Folder | Pick::Tags | Pick::Event => 320.0,
            Pick::Series => 400.0,
            Pick::Chats | Pick::Questions | Pick::Meetings => 460.0,
        })
        .child(field)
        .child(el().h(6.0))
        .child(list);
    popover = match &p.anchor {
        Anchor::Key(key) => popover.anchor_key(key.clone()).focus_return_key(if writing { detail::DOC } else { key }),
        Anchor::Point(x, y) => popover.at(*x, *y),
    };
    popover.build_overlay(k, layer);
}

/// What the calendar is good for, or how to allow it after a refusal.
pub fn connect_text(denied: bool) -> &'static str {
    if denied {
        "Meety isn’t allowed to read your calendar. Turn it on in System Settings under Privacy & Security, Calendars: \
         Full Access."
    } else {
        "With your calendar, meetings get the title, guests and series of their event, and Meety finds free time for \
         your next steps. It never changes your events and only adds a block when you click. Titles and guests are \
         sent to Anthropic along with the transcript."
    }
}

pub fn connect_button(denied: bool, asking: bool, k: &Kit) -> El {
    let label = match (denied, asking) {
        (true, _) => "Open System Settings",
        (_, true) => "Waiting for macOS…",
        _ => "Connect calendar",
    };
    Button::new(label)
        .variant(ButtonVariant::Contrast)
        .disabled(asking)
        .on_press(move |s: &mut State, _: &mut Tx| {
            if !denied {
                return s.connect();
            }
            // Rune's `open_url` only allows web addresses.
            let pane = "x-apple.systempreferences:com.apple.preference.security?Privacy_Calendars";
            if let Err(e) = steps::open_outside(pane) {
                s.problems.push(format!("System Settings can’t be opened: {e}"));
            }
        })
        .build(k)
        .key("connect-calendar")
}

/// For the page without meetings, where there is room to say what it is good for.
pub fn connect_offer(s: &State, k: &Kit) -> Option<El> {
    let m = &s.manage;
    let denied = m.access == Some(Access::Denied);
    (denied || m.access == Some(Access::NotAsked) && !m.connecting).then(|| {
        let what = text(connect_text(denied)).font(k.ty.ui).color(k.c.text_muted);
        let what = what.wrap().max_w(430.0);
        col().gap(12.0).pt(20.0).items_start().child(what).child(connect_button(denied, m.asking, k)).key("connect")
    })
}

/// What to do in a folder without meetings, or with a tag that none of them has.
pub fn empty_folder(s: &State, k: &Kit) -> El {
    let page = col().w_full().pt(16.0).gap(2.0);
    let hint = |label: &str| text(label.to_owned()).font(BODY).color(k.c.text_muted).wrap();
    let Place::Folder(id) = s.manage.place else { return page.child(hint("Nothing here.")) };
    if s.manage.tag.is_some() {
        return page.child(hint("Nothing in this folder has this tag."));
    }
    let line = |glyph, label: &str, key: &str| {
        let label = text(label.to_owned()).font(BODY).color(k.c.text_base);
        let line = pressable(row(), false, k).w_full().min_h(36.0).gap(10.0).center_y();
        line.child(icon(glyph, 16.0).color(k.c.icon_muted)).child(label).key(key.to_owned())
    };
    // Also once there is some, as the popover hangs on the row.
    let about = line(&detail::NOTES, "Add background for summaries…", ADD_CONTEXT)
        .on_press(move |s: &mut State, tx: &mut Tx| s.edit_context(id, Anchor::Key(ADD_CONTEXT.into()), tx));
    let meetings = (!s.meetings.is_empty()).then(|| {
        line(&glyphs::PLUS, "Add meetings…", ADD_MEETINGS).on_press(move |_: &mut State, tx: &mut Tx| {
            // The row is gone as soon as there is a meeting, so its place counts.
            tx.read_layout(ADD_MEETINGS, move |s: &mut State, at, tx| {
                let Some([x, y, _, h]) = at else { return };
                s.pick(Pick::Meetings, vec![id.to_string()], Some(Anchor::Point(x, y + h)), tx);
            });
        })
    });
    let drag = "You can also drag meetings onto the folder, or select them and press ⌘O.";
    page.children(meetings).child(about).child(hint(drag).pt(10.0))
}

fn connect_view(denied: bool, asking: bool, k: &Rc<Kit>, glass: bool, layer: &mut Vec<El>) {
    detail::popover("calendar-popover", "Connect calendar", k, glass)
        .on_close_tx(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.manage.connecting = false;
        })
        .anchor_key(CALENDAR_ROW)
        .focus_return_key(CALENDAR_ROW)
        .placement(Placement::TopStart)
        .width(320.0)
        .child(text(connect_text(denied)).font(k.ty.ui).color(k.c.text_base).wrap().px(8.0).py(6.0))
        .child(row().w_full().justify_end().pt(6.0).child(connect_button(denied, asking, k)))
        .build_overlay(k, layer);
}

#[test]
fn permission_closes_the_explanation_and_denial_keeps_it() {
    let mut m = Manage { connecting: true, ..Default::default() };
    for (access, open) in [(Access::NotAsked, true), (Access::Denied, true), (Access::Granted, false)] {
        m.set_access(access);
        assert_eq!(m.connecting, open, "{access:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{opened, wait, write};
    use rune::{Mods, Runtime};
    use std::path::Path;

    #[test]
    fn a_meeting_shows_one_suggestion_and_the_next_one_only_after_it() {
        let (mut rt, dir, _say) = opened("one-offer", "Text");
        let conn = db::open(&dir).unwrap();
        conn.execute("INSERT INTO suggestions (meeting_id, name) VALUES ('m1', 'Northwind')", []).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.id == "m1" && m.suggested.is_some()));
        rt.update(|s, _| {
            let open = s.open.as_mut().unwrap();
            let event = crate::calendar::Event {
                id: "e1".into(),
                series: None,
                title: "Weekly".into(),
                start_ms: 0,
                end_ms: 1,
                all_day: false,
                canceled: false,
                attendees: vec![],
                link: None,
                calendar: "Work".into(),
                copies: vec![],
            };
            open.choices = vec![crate::filing::Choice { event, when: "today".into(), likely: true }];
            let (key, now, name) = ("system".into(), "Others".into(), "Mia Berg".into());
            open.offers.speaker = Some(names::Speaker { key, now, name });
        });
        let shown = |rt: &mut Runtime<State>| {
            rt.frame(1.0 / 60.0);
            let open = rt.state.open.as_ref().unwrap();
            let turn = rt.state.turn_of(rt.state.meetings.iter().find(|m| m.id == "m1").unwrap(), open);
            (turn, rt.find("no-event").is_some(), rt.find("decline-m1").is_some())
        };
        rt.update(|s, _| s.meetings.iter_mut().for_each(|m| m.recording = (m.id == "m1").then(|| "r1".into())));
        assert_eq!(shown(&mut rt), (None, false, false), "the notes come first");
        assert!(rt.find("join-notes").is_some());
        rt.update(|s, _| s.meetings.iter_mut().for_each(|m| m.recording = None));
        assert_eq!(shown(&mut rt), (Some(Offer::Event), true, false));
        crate::steps::tests::click(&mut rt, "no-event");
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.id == "m1" && m.event_by_user));
        assert_eq!(shown(&mut rt), (Some(Offer::Folder), false, true));
        crate::steps::tests::click(&mut rt, "decline-m1");
        wait(&mut rt, |s| s.meetings.iter().all(|m| m.suggested.is_none()));
        assert_eq!(shown(&mut rt), (Some(Offer::Name), false, false));
    }

    #[test]
    fn a_guest_with_a_voice_is_not_listed_twice() {
        let guests =
            ["weber@nordwind.example", "Anna Hoffmann", "Mia <mia@a.example>", "ben@a.example", "ben@b.example"]
                .map(str::to_owned);
        let left = |people: &[&str]| {
            let people: Vec<_> = people.iter().map(|p| (String::new(), (*p).to_owned())).collect();
            not_speaking(&guests, &people).into_iter().map(String::as_str).collect::<Vec<_>>()
        };
        assert_eq!(left(&["Me", "Others", "Speaker 2"]), guests);
        assert_eq!(left(&["Me", "Weber", "anna hoffmann", "Mia <mia@a.example>"]), ["ben@a.example", "ben@b.example"]);
        assert_eq!(left(&["Anna", "Ben"]), guests, "it could be somebody else");
    }

    #[test]
    fn keys_without_effect_say_why() {
        let (mut rt, _dir, _say) = opened("hints", "Text");
        let press = |rt: &mut Runtime<State>, c: char, shift: bool| {
            rt.update(|s, _| s.manage.note = None);
            rt.key(KeyEvent { key: Key::Command(c), mods: Mods { cmd: true, shift, ..Default::default() } });
            rt.frame(1.0 / 60.0);
            rt.state.manage.note.as_ref().map(|n| n.text.clone()).unwrap_or_default()
        };
        assert_eq!(press(&mut rt, 'a', true), "There are no next steps here");
        // A question that has to wait stays in the field and says so.
        rt.update(|s, tx| {
            s.ask_for("First".into(), tx);
            s.ask_saved("Second", tx);
        });
        assert!(rt.state.manage.note.as_ref().unwrap().text.starts_with("Wait"));
        rt.update(|s, tx| s.go(Place::All, tx));
        assert_eq!(press(&mut rt, 'o', false), "Select a meeting first");
        assert!(rt.state.manage.picker.is_none());
        rt.update(|s, tx| s.open("draft-1".into(), None, tx));
        for (key, shift) in [('o', false), ('r', false), ('p', true)] {
            assert_eq!(press(&mut rt, key, shift), AFTERWARDS);
        }
    }

    #[test]
    fn deleting_meetings_and_undo() {
        let (mut rt, dir, _say) = opened("loeschen", "Text");
        std::fs::create_dir_all(dir.join("hex/m1")).unwrap();
        let press = |rt: &mut Runtime<State>, key: Key, cmd: bool| {
            rt.key(KeyEvent { key, mods: Mods { cmd, ..Default::default() } });
            rt.frame(1.0 / 60.0);
        };
        let shown = |s: &State| s.meetings.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
        let note = |s: &State| s.manage.note.as_ref().map(|n| n.text.clone()).unwrap_or_default();
        let count = |dir: &Path, table: &str| -> i64 {
            let sql = format!("SELECT count(*) FROM {table}");
            db::open(dir).unwrap().query_row(&sql, [], |r| r.get(0)).unwrap()
        };

        // While writing, the keys belong to the text, even if there is none.
        for field in ["summary", "title", "ask"] {
            rt.update(move |_, tx| tx.focus(field, false));
            rt.frame(1.0 / 60.0);
            press(&mut rt, Key::Backspace, true);
        }
        assert_eq!(shown(&rt.state), ["m1", "m2"]);
        assert!(rt.state.open.is_some());

        // The last edit comes back as well.
        write(&mut rt, "Mine ");
        rt.update(|s, tx| {
            assert!(s.manage.note.is_none());
            s.ask_for("wait".into(), tx);
        });
        rt.update(|_, tx| tx.blur());
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Backspace, true);
        assert!(rt.state.open.is_none(), "back to the list");
        assert_eq!(shown(&rt.state), ["m2"], "right away");
        wait(&mut rt, |_| count(&dir, "meetings") == 1);
        assert!(note(&rt.state).ends_with(" Still in Hex until it expires there."), "{}", note(&rt.state));
        assert_eq!((count(&dir, "meetings"), count(&dir, "turns")), (1, 0));
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| shown(s) == ["m1", "m2"]);
        assert_eq!(count(&dir, "trash"), 0);
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("Mine")));

        // Several from the list; another notice in between does not end undo, its time does.
        rt.update(|s, tx| s.back(tx));
        rt.frame(1.0 / 60.0);
        rt.update(|s, tx| s.delete(vec!["m1".into()], tx));
        rt.update(|s, tx| s.delete(vec!["m2".into()], tx));
        assert!(note(&rt.state).starts_with("Deleted “") && shown(&rt.state).is_empty());
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| shown(s) == ["m2"]);
        assert!(note(&rt.state).ends_with(" Still in Hex until it expires there."), "the first one is next");
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| shown(s) == ["m1", "m2"]);
        assert!(rt.state.manage.note.is_none());
        press(&mut rt, Key::Command('a'), true);
        press(&mut rt, Key::Backspace, true);
        wait(&mut rt, |_| count(&dir, "trash") > 0);
        assert_eq!(note(&rt.state), "Deleted 2 meetings. Still in Hex until they expire there.");
        assert!(shown(&rt.state).is_empty() && rt.state.manage.marked.is_empty());
        rt.update(|s, tx| s.failed("Something else.".into(), tx));
        assert!(note(&rt.state).starts_with("Deleted 2 meetings."));
        assert!(count(&dir, "trash") > 0);
        for _ in 0..(20.0 * 60.0) as usize {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.manage.note.is_none());
        for _ in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            if count(&dir, "trash") == 0 {
                break;
            }
        }
        assert_eq!((count(&dir, "trash"), count(&dir, "deleted"), count(&dir, "search")), (0, 2, 0));
    }

    #[test]
    fn only_time_makes_deleting_final() {
        let (mut rt, dir, _say) = opened("frist", "Text");
        let conn = db::open(&dir).unwrap();
        let batches =
            || -> i64 { conn.query_row("SELECT count(DISTINCT batch) FROM trash", [], |r| r.get(0)).unwrap() };
        let run = |rt: &mut Runtime<State>, seconds: f64| {
            (0..(seconds * 60.0) as usize).for_each(|_| _ = rt.frame(1.0 / 60.0));
            rt.state.back.as_ref().unwrap().store.flush();
        };
        let other = || Note {
            text: "Deleted the chat.".into(),
            undo: Some(Revert::Chat(1)),
            instead: None,
            next: None,
            until: 0.0,
        };
        rt.update(|s, tx| s.delete(vec!["m1".into()], tx));
        run(&mut rt, 3.0);
        rt.update(|s, tx| s.delete(vec!["m2".into()], tx));
        rt.update(|s, tx| s.close_note(tx));
        rt.update(|s, tx| s.note(other(), tx));
        run(&mut rt, 4.0);
        assert_eq!(batches(), 2, "neither closing nor another notice ends it");
        run(&mut rt, 2.0);
        assert_eq!(batches(), 1, "each has its own time");
        rt.update(|s, tx| s.undo(tx));
        assert!(rt.state.manage.note.is_some(), "the other one is next");
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| s.meetings.len() == 1);
        assert_eq!((batches(), &*rt.state.meetings[0].id), (0, "m2"));
        assert!(!rt.state.undoable());

        // Undo that fails can be tried again, however long it takes.
        rt.update(|s, tx| s.delete(vec!["m2".into()], tx));
        rt.state.back.as_ref().unwrap().store.flush();
        conn.execute_batch("CREATE TRIGGER full BEFORE INSERT ON meetings BEGIN SELECT RAISE(ABORT, 'full'); END;")
            .unwrap();
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| s.manage.note.as_ref().is_some_and(|n| n.text.contains("Cannot undo")));
        rt.update(|s, tx| s.note(other(), tx));
        run(&mut rt, 30.0);
        assert!(rt.state.manage.note.as_ref().is_some_and(|n| n.text.contains("Cannot undo")));
        conn.execute_batch("DROP TRIGGER full").unwrap();
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| s.meetings.len() == 1);
        assert_eq!(batches(), 0);
    }
}
