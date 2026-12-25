//! Chats with the AI: storage, references, the call and its views.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use rune::{
    Anim, Curve, Easing, El, Icon, Key, KeyEvent, PillStyle, ScrollSpec, TextEdit, TextStyle, Transition, Tx, col, el,
    icon, row, text,
};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, IconButton, IconButtonVariant, Kit, Markdown, MarkdownStyle, Spinner,
    TextArea, glyphs,
};
use rune_markdown::{Event, Options, Parser};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::ai::{self, Prompt};
use crate::briefing::Upcoming;
use crate::db::{self, Result, Segment};
use crate::detail::line_icon;
use crate::gate::{self, About, Checked};
use crate::jobs::{planned, spoken};
use crate::lines::INDENT;
use crate::manage::{Pick, Place};
use crate::ui::{Axis, BODY, COLUMN, State, clock, tones};
use crate::{connectors, copy, filing, folder, live, mcp, prep, questions, summary, trash};

/// Key of the field for questions; every view has one at most.
pub const FIELD: &str = "ask";
/// Key of the button with earlier chats.
pub const HISTORY: &str = "chats";
/// Links to a place in a meeting: `meety:<id>/<seq>`, without a place `meety:<id>/`, and with one that is no longer
/// known `meety:<id>/old-<second>`. While the meeting is recorded, lines still move: `meety:<id>/at-<second>`.
const LINK: &str = "meety:";
const OLD: &str = "old-";
const AT: &str = "at-";
/// In the place of a reference to a meeting that was deleted. Leads nowhere.
pub const DELETED: &str = "*(deleted meeting)*";
/// The AI may have read what was deleted while it was answering.
// ponytail: counts for every running answer, also if it is about other meetings. Which ones the AI has read, only its
// calls to the MCP server would tell.
const GONE: &str = "A meeting or part of a transcript was deleted during this answer, so it was not kept. Ask again.";
/// Offered with one click during a meeting.
const QUICK: [&str; 3] = ["What did I miss?", "What is still open?", "What should I ask next?"];
/// How much of the chat so far goes along with a follow-up question.
const HISTORY_TURNS: i64 = 10;
const HISTORY_CHARS: usize = 20_000;
/// About 130,000 tokens; a meeting of six hours.
const TRANSCRIPT_CHARS: usize = 400_000;

pub static SEND: Icon = line_icon(
    "send",
    r#"<path d="M8 13V3 M4.3 6.7L8 3L11.7 6.7" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
static SAVED: Icon = line_icon(
    "saved-questions",
    r#"<path d="M4.3 2.3H11.7V13.7L8 10.9L4.3 13.7Z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/>"#,
);
static SAY: Icon = line_icon(
    "question",
    r#"<path d="M2 4.7C2 3.5 2.9 2.5 4.2 2.5H11.8C13.1 2.5 14 3.5 14 4.7V9.3C14 10.6 13.1 11.5 11.8 11.5H7.5L4.2 14.2V11.5C2.9 11.5 2 10.6 2 9.3Z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/>"#,
);
static STOP: Icon =
    line_icon("stop", r#"<rect x="4.5" y="4.5" width="7" height="7" rx="1.5" fill="currentColor" stroke="none"/>"#);
static GROW: Icon = line_icon(
    "grow",
    r#"<path d="M9.5 3H13V6.5 M13 3L9 7 M6.5 13H3V9.5 M3 13L7 9" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
static SHRINK: Icon = line_icon(
    "shrink",
    r#"<path d="M12.5 7H9V3.5 M9 7L13 3 M3.5 9H7V12.5 M7 9L3 13" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
pub static TRASH: Icon = line_icon(
    "delete",
    r#"<path d="M3 4.5H13 M6.25 4.25V3.25C6.25 2.85 6.6 2.5 7 2.5H9C9.4 2.5 9.75 2.85 9.75 3.25V4.25 M4.25 4.75L4.75 12.25C4.8 13 5.35 13.5 6 13.5H10C10.65 13.5 11.2 13 11.25 12.25L11.75 4.75" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);

/// What a chat is about.
#[derive(Clone, Debug, PartialEq)]
pub enum Scope {
    All,
    /// `None`: the folder is gone; the chat can only be read.
    Folder(Option<i64>),
    Meeting(String),
}

/// A chat in the list of earlier ones.
#[derive(Clone, Debug)]
pub struct Chat {
    pub id: i64,
    pub scope: Scope,
    /// The first question stands in for a title.
    pub question: String,
    pub day: String,
}

/// An open chat.
pub struct Talk {
    pub id: i64,
    pub scope: Scope,
    turns: Vec<Turn>,
    /// Visible; otherwise ⌘J or the next question brings it back.
    pub shown: bool,
    /// Has the page to itself. Otherwise it floats above the page.
    pub full: bool,
    /// Scroll position and whether it is at the end, for the way back.
    offset: Rc<Cell<(f32, bool)>>,
}

struct Turn {
    id: i64,
    question: String,
    reply: Reply,
    /// How far the recording was when this was asked.
    as_of: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// Still running, or the app quit in the middle of it.
    None,
    /// Markdown whose references are already links.
    Answer(Arc<str>),
    Failed(String),
}

/// A question the AI is working on. It goes on when the chat is closed.
struct Run {
    cancel: Arc<AtomicBool>,
    text: Option<Arc<str>>,
    status: &'static str,
    /// The meeting this is about.
    meeting: Option<String>,
}

#[derive(Default)]
pub struct Chats {
    pub list: Vec<Chat>,
    /// Chat about all meetings or a folder.
    pub talk: Option<Talk>,
    runs: HashMap<i64, Run>,
    /// Question being written, outside of a meeting.
    draft: TextEdit,
    last_id: i64,
}

/// The call to the AI; tests put their own in place.
pub type Ask =
    dyn Fn(&Checked, &AtomicBool, &mut dyn FnMut(ai::Event)) -> std::result::Result<String, String> + Send + Sync;

// Storage

/// All chats, the latest first.
pub fn list(conn: &Connection) -> Result<Vec<Chat>> {
    let mut q = conn.prepare(
        "SELECT c.id, scope, meeting_id, folder_id, max(t.id) AS latest,
             (SELECT question FROM turns WHERE chat_id = c.id ORDER BY id LIMIT 1)
         FROM chats c JOIN turns t ON t.chat_id = c.id WHERE NOT deleted GROUP BY c.id ORDER BY latest DESC",
    )?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, scope(r)?, r.get(4)?, r.get(5)?)))?;
    let rows: Vec<(i64, Scope, i64, String)> = rows.collect::<rusqlite::Result<_>>()?;
    let chat = |(id, scope, latest, question)| Ok(Chat { id, scope, question, day: db::day_of(conn, latest / 1000)? });
    rows.into_iter().map(chat).collect()
}

/// From a row with scope, meeting_id and folder_id in columns 1 to 3.
fn scope(r: &rusqlite::Row) -> rusqlite::Result<Scope> {
    Ok(match (r.get::<_, String>(1)?.as_str(), r.get(2)?) {
        ("all", _) => Scope::All,
        ("meeting", Some(id)) => Scope::Meeting(id),
        _ => Scope::Folder(r.get(3)?),
    })
}

/// The meeting a chat has as a whole in its input. An event has not taken place yet: its chat looks into earlier ones.
fn only_meeting(scope: &Scope) -> Option<&String> {
    if let Scope::Meeting(id) = scope { Some(id).filter(|id| !live::is_event(id)) } else { None }
}

fn load(conn: &Connection, hex_dir: &Path, chat: i64) -> Result<(Scope, Vec<Turn>)> {
    let sql = "SELECT id, scope, meeting_id, folder_id FROM chats WHERE id = ?1";
    let scope = conn.query_row(sql, [chat], scope)?;
    let mut q = conn
        .prepare("SELECT id, question, answer, error, versions, as_of_ms FROM turns WHERE chat_id = ?1 ORDER BY id")?;
    let mut links = Links::new(conn, hex_dir, &scope);
    let mut found = Vec::new();
    let turns = q.query_map([chat], |r| {
        let reply = match (r.get::<_, Option<String>>(2)?, r.get(3)?) {
            (Some(answer), _) => {
                let versions: Option<String> = r.get(4)?;
                links.read = read_versions(versions.clone());
                let before = links.read.clone();
                let text = with_breaks(&links.resolve(&answer, true));
                if links.read != before {
                    found.push((r.get::<_, i64>(0)?, versions, json!(links.read).to_string()));
                }
                Reply::Answer(text.into())
            }
            (None, Some(error)) => Reply::Failed(error),
            (None, None) => Reply::None,
        };
        Ok(Turn { id: r.get(0)?, question: r.get(1)?, reply, as_of: r.get(5)? })
    })?;
    let turns = turns.collect::<rusqlite::Result<_>>()?;
    for (id, before, now) in found {
        // Unless it was asked again meanwhile. The chat can be read without.
        let sql = "UPDATE turns SET versions = ?3 WHERE id = ?1 AND versions = ?2";
        if let Err(e) = conn.execute(sql, params![id, before, now]) {
            eprintln!("References from the recording: {e}");
        }
    }
    Ok((scope, turns))
}

/// Finds what was cited during the recording in the transcript that was just imported, and keeps where it is: Hex
/// may let go of the recording before anybody opens the chat again.
pub fn settle(conn: &Connection, hex_dir: &Path, id: &str) -> Result<()> {
    let chats: Vec<i64> = conn
        .prepare("SELECT id FROM chats WHERE meeting_id = ?1")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    chats.into_iter().try_for_each(|chat| load(conn, hex_dir, chat).map(drop))
}

/// Transcript versions an answer rests on; `None` for answers from before they were recorded. For one from during the
/// recording (version 0) also the lines of version 1 that `found_again` found, each as `ID@SECOND`.
type Versions = Option<HashMap<String, i64>>;

fn read_versions(json: Option<String>) -> Versions {
    // Unreadable counts as recorded without any, so nothing leads to a wrong place.
    json.map(|json| serde_json::from_str(&json).unwrap_or_default())
}

/// Saves a question before it is asked; one that exists already is asked again.
fn save_question(conn: &mut Connection, chat: i64, scope: &Scope, turn: &Turn) -> Result<()> {
    let tx = conn.transaction()?;
    let (kind, meeting, folder) = match scope {
        Scope::All => ("all", None, None),
        Scope::Folder(id) => ("folder", None, *id),
        Scope::Meeting(id) => ("meeting", Some(id), None),
    };
    tx.execute(
        "INSERT OR IGNORE INTO chats (id, scope, meeting_id, folder_id) VALUES (?1, ?2, ?3, ?4)",
        params![chat, kind, meeting, folder],
    )?;
    tx.execute(
        "INSERT INTO turns (id, chat_id, question, as_of_ms) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (id) DO UPDATE SET answer = NULL, error = NULL, versions = NULL, as_of_ms = excluded.as_of_ms",
        params![turn.id, chat, turn.question, turn.as_of],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn set_deleted(conn: &Connection, chat: i64, deleted: bool) -> Result<()> {
    conn.execute("UPDATE chats SET deleted = ?2 WHERE id = ?1", params![chat, deleted])?;
    Ok(())
}

/// Removes for good what was deleted before the last start; until then there is undo.
pub fn purge(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    if tx.execute("DELETE FROM chats WHERE deleted", [])? > 0 {
        trash::untidy(&tx)?;
    }
    Ok(tx.commit()?)
}

// References

/// A meeting and a second in it. `None`: of no meeting in particular, and the meeting as a whole.
type Reference = (Option<String>, Option<i64>);

/// Turns the AI's references into links, but only those that really exist.
struct Links<'a> {
    conn: &'a Connection,
    hex_dir: &'a Path,
    /// In the chat about one meeting, references are times without an ID.
    only: Option<String>,
    known: HashMap<String, Option<Known>>,
    /// Meeting of the last mark in this section; further marks for it only say when.
    last: Option<String>,
    /// What the text rests on.
    read: Versions,
    /// The transcript of `only` as it was during the recording, and the final one.
    recorded: Option<(Vec<Segment>, Vec<Segment>)>,
}

struct Known {
    title: String,
    version: i64,
    /// The first line in each second.
    lines: HashMap<i64, i64>,
}

impl<'a> Links<'a> {
    fn new(conn: &'a Connection, hex_dir: &'a Path, scope: &Scope) -> Self {
        let only = only_meeting(scope).cloned();
        Links { conn, hex_dir, only, known: HashMap::new(), last: None, read: None, recorded: None }
    }

    /// `done: false`: the text is still being written, so a reference at the end may be incomplete.
    fn resolve(&mut self, text: &str, done: bool) -> String {
        // The transcripts are foreign text. Only links made below may be links: others could be smuggled in
        // to carry content out. ponytail: the backslashes would show inside code, which meetings hardly have.
        let text = text.replace("](", "]\\(").replace("]:", "]\\:").replace('<', "\\<");
        let text = in_brackets(&text, done);
        let (mut out, mut rest) = (String::new(), text.as_str());
        self.last = None;
        // Where the last mark ended.
        let mut end_of_mark = 0;
        // Where the text before a row of marks ends.
        let mut end_of_text = 0;
        while let Some(at) = rest.find('[') {
            let (before, body) = (&rest[..at], &rest[at + 1..]);
            let end = body.find(['[', ']', '\n']);
            out += before;
            match end.filter(|e| body[*e..].starts_with(']')) {
                Some(end) => {
                    let inside = &body[..end];
                    rest = &body[end + 1..];
                    let follows = end_of_mark > 0 && out[end_of_mark..].trim().is_empty();
                    self.last = self.last.take().filter(|_| !new_section(&out[end_of_mark..]));
                    let marks = self.marks(inside);
                    // In code, the link would show as it is written.
                    if marks.is_some() && out.ends_with('`') && rest.starts_with('`') {
                        out.pop();
                        rest = &rest[1..];
                    }
                    match marks {
                        // Invented, or says "deleted" once more: gone without a trace, including the space in front.
                        Some(marks)
                            if marks.is_empty()
                                || follows && marks == [DELETED] && out.trim_end().ends_with(DELETED) =>
                        {
                            if out.ends_with('(') && rest.starts_with(')') {
                                out.pop();
                                rest = &rest[1..];
                            }
                            out.truncate(out.trim_end_matches(' ').len())
                        }
                        Some(marks) => {
                            if !follows {
                                end_of_text = out.trim_end_matches(' ').len();
                            }
                            out += &marks.join(" ");
                            // The full stop belongs to the sentence; behind the mark it could end up alone on a line.
                            if let Some(c) = rest.chars().next().filter(|c| ".,;:!?".contains(*c)) {
                                out.insert(end_of_text, c);
                                rest = &rest[1..];
                            }
                            end_of_mark = out.len();
                        }
                        None => out += &format!("[{inside}]"),
                    }
                }
                None if end.is_none() && !done => return out,
                None => {
                    out.push('[');
                    rest = body;
                }
            }
        }
        out + rest
    }

    /// The text as the AI wrote it, without references that no longer lead anywhere: it would repeat them.
    fn without_outdated(&mut self, text: &str) -> String {
        let old = format!("/{OLD}");
        self.without(text, |links, inside| {
            links.marks(inside)?.iter().any(|m| m.contains(&old) || m == DELETED).then(String::new)
        })
    }

    /// Without invented references. They do not show now, and once there is another transcript nobody could tell them
    /// from those that were right.
    fn without_invented(&mut self, text: &str) -> String {
        self.without(text, |links, inside| {
            let (refs, words) = links.references(inside)?;
            let all = refs.len();
            // Always with the meeting: a time alone would belong to the one before it.
            let write = |(id, second): Reference| {
                Some(id? + &second.map(|s| format!("@{}", clock(s * 1000))).unwrap_or_default())
            };
            let mut kept: Vec<String> = refs.into_iter().filter_map(write).collect();
            kept.retain(|r| links.marks(r).is_some_and(|marks| !marks.is_empty()));
            if all > 0 && kept.len() == all {
                return None;
            }
            let words = Some(words).filter(|w| !w.is_empty()).map(|w| format!("({w})"));
            let kept = Some(kept).filter(|k| !k.is_empty()).map(|k| format!("[{}]", k.join(", ")));
            Some(words.into_iter().chain(kept).collect::<Vec<_>>().join(" "))
        })
    }

    /// `change`: what takes the place of a pair of brackets with this inside, `None` to leave it.
    fn without(&mut self, text: &str, change: impl Fn(&mut Self, &str) -> Option<String>) -> String {
        let (mut out, mut rest) = (String::new(), text);
        while let Some((before, body)) = rest.split_once('[') {
            out += before;
            let inside = body.find(['[', ']', '\n']).filter(|e| body[*e..].starts_with(']')).map(|e| &body[..e]);
            rest = match inside.and_then(|inside| Some((inside, change(self, inside)?))) {
                Some((inside, new)) => {
                    if new.is_empty() {
                        out.truncate(out.trim_end_matches(' ').len());
                    }
                    out += &new;
                    &body[inside.len() + 1..]
                }
                None => {
                    out.push('[');
                    body
                }
            };
        }
        out + rest
    }

    /// What the inside of a pair of brackets refers to, each a meeting and a second, and what else it says. The form is
    /// `[ID@12:34]`, but the AI does not always keep to it. `None` if it is ordinary text.
    fn references(&mut self, inside: &str) -> Option<(Vec<Reference>, String)> {
        // Ranges count from their beginning.
        let time = |t: &str| mcp::seconds(t.split(['-', '–']).next().unwrap_or_default()).ok();
        let inside = inside.replace(" @", "@").replace("@ ", "@");
        let parts: Vec<&str> = inside.split([',', ';', ' ', '`']).filter(|p| !p.is_empty()).collect();
        let mut id = self.only.clone();
        let (mut refs, mut words, mut named) = (Vec::new(), Vec::new(), false);
        for (i, part) in parts.iter().enumerate() {
            let (meeting, at) = part.rsplit_once('@').map_or((*part, None), |(m, t)| (m, Some(t)));
            let followed = at.is_none() && parts.len() == 2 && i == 0 && time(parts[1]).is_some();
            if at.is_none() && part.contains(':') && time(part).is_some() {
                // The end of a range.
                if i == 0 || !["-", "–"].contains(&parts[i - 1]) {
                    refs.push((id.clone(), time(part)));
                }
            } else if at.is_some_and(|t| time(t).is_some())
                || looks_like_id(meeting) && at.is_none_or(looks_like_time)
                || self.only.is_none() && at.is_none() && self.place(meeting).is_some()
                || followed && is_short_id(meeting)
            {
                named = true;
                // Otherwise from before the recording, when the chat was about its event.
                if self.only.is_none() || self.place(meeting).is_some() {
                    id = Some(meeting.to_owned());
                }
                match at.map(time) {
                    // The time comes next.
                    None if parts.get(i + 1).is_some_and(|next| time(next).is_some()) => {}
                    None if self.only.is_some() && self.place(meeting).is_none() => {}
                    None => refs.push((id.clone(), None)),
                    Some(Some(second)) => refs.push((id.clone(), Some(second))),
                    Some(None) => {}
                }
            } else {
                words.push(*part);
            }
        }
        if !named && (!words.is_empty() || refs.is_empty()) {
            return None;
        }
        // The mark has the title already.
        let titles: Vec<String> =
            refs.iter().filter_map(|(id, _)| Some(self.place(id.as_deref()?)?.title.clone())).collect();
        words.retain(|w| {
            !["and", "und", "at", "um", "in", "&", "-", "–", "·"].contains(w) && !titles.iter().any(|t| t.contains(*w))
        });
        Some((refs, words.join(" ")))
    }

    /// The links for the inside of a pair of brackets; `None` if it is no reference but ordinary text.
    fn marks(&mut self, inside: &str) -> Option<Vec<String>> {
        let (refs, words) = self.references(inside)?;
        let (mut marks, mut seen) = (Vec::new(), Vec::new());
        if !words.is_empty() {
            marks.push(format!("({words})"));
        }
        for (id, second) in &refs {
            let Some(id) = id.as_deref() else { continue };
            let second = *second;
            let whole = self.only.as_deref() != Some(id);
            let named = self.last.as_deref() == Some(id);
            let read = self.read.as_ref().map(|read| read.get(id).copied());
            let Some(known) = self.place(id) else {
                if trash::is_deleted(self.conn, id).unwrap_or_default() && !marks.iter().any(|m| m == DELETED) {
                    marks.push(DELETED.into());
                }
                continue;
            };
            // Asked during the recording. The final transcript is of the same recording, but Hex has divided it anew.
            let live = read == Some(Some(0)) && known.version == 1;
            let found = second.filter(|_| live).and_then(|s| self.found_again(id, s));
            let second = found.map(|(at, _)| at).or(second);
            let Some(known) = self.place(id) else { continue };
            let current = match read {
                // Unknown: only a transcript that was never replaced is certain to be the one.
                None => known.version == 1,
                Some(_) if live => second.is_none() || found.is_some(),
                Some(read) => read == Some(known.version),
            };
            let (label, seq) = match second {
                None => (short(&known.title), String::new()),
                Some(second) => {
                    let (note, seq) = match found.as_ref().map(|(_, seq)| seq).or(known.lines.get(&second)) {
                        _ if !current => (" · older transcript", format!("{OLD}{second}")),
                        Some(_) if known.version == 0 => ("", format!("{AT}{second}")),
                        Some(seq) => ("", seq.to_string()),
                        None => continue,
                    };
                    let at = clock(second * 1000);
                    let title = if whole && !named { format!("{} · ", short(&known.title)) } else { String::new() };
                    (format!("{title}{at}{note}"), seq)
                }
            };
            let url = format!("{LINK}{id}/{seq}");
            if !seen.contains(&url) {
                marks.push(copy::mark(&label, &url));
                seen.push(url);
            }
            self.last = Some(id.to_owned());
        }
        Some(marks)
    }

    /// Where the final transcript has the line that began at `second` during the recording, by its words: its
    /// second and its number. Hex keeps what it wrote meanwhile only for as long as it keeps the recording, so what
    /// was found is noted in `read`.
    fn found_again(&mut self, id: &str, second: i64) -> Option<(i64, i64)> {
        const NEAR: i64 = 30;
        let (conn, hex_dir) = (self.conn, self.hex_dir);
        let read =
            || (live::transcript(hex_dir, id).lines, db::transcript(conn, id).map(|t| t.lines).unwrap_or_default());
        // Only the meeting this chat is about can have been asked about while it was recorded.
        let (live, last) = self.recorded.get_or_insert_with(read);
        let at = |l: &Segment| l.start_ms.max(0) / 1000;
        let key = format!("{id}@{second}");
        if let Some(seq) = self.read.as_ref().and_then(|read| read.get(&key)) {
            // Gone if the passage was removed.
            return last.iter().find(|l| l.seq == *seq).map(|l| (at(l), l.seq));
        }
        let old = live.iter().find(|l| at(l) == second)?;
        let likeness = |l: &Segment| summary::shared(&l.text, &old.text);
        // It may have been put in one with what followed.
        let whole = |l: &&Segment| words(&old.text).is_subset(&words(&l.text));
        let same = |l: &&Segment| likeness(l) >= summary::SAME_PLACE;
        let fits = |l: &&Segment| (at(l) - second).abs() <= NEAR && (same(l) || whole(l));
        let here = last.iter().filter(|l| at(l) == second).filter(fits);
        // Elsewhere, it must be the only one that can be meant: "Yes, exactly." is said again and again.
        let only = || {
            let mut near = last.iter().filter(fits);
            let found = near.next().filter(same)?;
            (near.next().is_none() && live.iter().filter(fits).count() == 1).then_some(found)
        };
        let found = here.max_by(|a, b| likeness(a).total_cmp(&likeness(b))).or_else(only)?;
        self.read.get_or_insert_default().insert(key, found.seq);
        Some((at(found), found.seq))
    }

    fn place(&mut self, id: &str) -> Option<&Known> {
        let (conn, hex_dir) = (self.conn, self.hex_dir);
        let recorded = self.only.as_deref() == Some(id);
        let look = || {
            // Must fit between the angle brackets of a link.
            if id.contains(['<', '>', '\\', '\n']) {
                return None;
            }
            let (title, transcript) = match db::title(conn, id).ok()? {
                Some(title) => (title, db::transcript(conn, id).ok()?),
                None if recorded => (String::new(), live::transcript(hex_dir, id)),
                None => return None,
            };
            let mut lines = HashMap::new();
            for l in transcript.lines {
                lines.entry(l.start_ms.max(0) / 1000).or_insert(l.seq);
            }
            Some(Known { title, version: transcript.version, lines })
        };
        self.known.entry(id.to_owned()).or_insert_with(look).as_ref()
    }
}

fn words(text: &str) -> HashSet<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

/// Puts brackets around the references that lack them, or one of the two. `done: false`: the last word may go on.
fn in_brackets(text: &str, done: bool) -> String {
    let ends = |c: char| c.is_whitespace() || "[](),;`*|\"".contains(c);
    let (mut out, mut rest, mut open) = (String::new(), text, false);
    while !rest.is_empty() {
        let len = rest.find(ends).unwrap_or(rest.len());
        let (word, after) = rest.split_at(len);
        let bare = word.trim_end_matches(['.', ':', '!', '?']);
        let id = bare.split_once('@').map_or(bare, |(id, _)| id);
        let at = &bare[id.len()..];
        let is_reference = looks_like_id(id) && if at.is_empty() { open } else { looks_like_time(&at[1..]) };
        if !open && !done && after.is_empty() && (is_reference || looks_like_start(id)) {
            return out;
        }
        // Up to the end of the line or the next bracket.
        let closes = |after: &str| after.find([']', '[', '\n']).map(|i| after[i..].starts_with(']'));
        if is_reference && (!open || closes(after).map_or(done, |closes| !closes)) {
            if open && let Some(at) = out.rfind('[') {
                out.remove(at);
            }
            out += &format!("[{bare}]{}", &word[bare.len()..]);
            open = false;
        } else {
            out += word;
        }
        let Some(c) = after.chars().next() else { break };
        open = c == '[' || open && c != ']' && c != '\n';
        out.push(c);
        rest = &after[c.len_utf8()..];
    }
    out
}

/// Perhaps the beginning of an id from Hex. These begin with the time, but not as a date.
fn looks_like_start(s: &str) -> bool {
    s.len() >= 4 && s.chars().all(|c| c.is_ascii_digit() || c == '-') && s.as_bytes().get(4) != Some(&b'-')
}

/// Behind an id, even if it is none. What follows in an email address does not.
fn looks_like_time(s: &str) -> bool {
    s.chars().all(|c| c.is_ascii_digit() || ":-–".contains(c))
}

/// Whether a heading or a new paragraph begins in this text. The items of a list belong to what introduces them.
fn new_section(text: &str) -> bool {
    let mut blank = false;
    text.lines().skip(1).any(|line| {
        let item = line.starts_with([' ', '-', '*', '+', '|', '\t']) && !line.starts_with("**")
            || line.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with(". ");
        let new = line.starts_with('#') || blank && !item && !line.is_empty();
        blank = line.trim().is_empty();
        new
    })
}

/// An invented ID is worth hiding, ordinary words in brackets are not.
fn looks_like_id(s: &str) -> bool {
    s.len() >= 16
        && s.contains(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Not one of Hex, but no word or date either.
fn is_short_id(s: &str) -> bool {
    s.contains(|c: char| c.is_ascii_digit())
        && s.contains(|c: char| c.is_ascii_alphabetic())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// A title for a mark, as literal Markdown text.
fn short(title: &str) -> String {
    const MAX: usize = 28;
    let mut s: String = title.chars().take(MAX).collect();
    if title.chars().count() > MAX {
        s = format!("{}…", s.trim_end());
    }
    s.chars().flat_map(|c| c.is_ascii_punctuation().then_some('\\').into_iter().chain([c])).collect()
}

// The call

/// Answers a saved question and saves the answer. `show` gets the text so far and what is going on.
pub fn answer(
    conn: &Connection,
    (dir, hex_dir): (&Path, &Path),
    (chat, turn): (i64, i64),
    ask: &Ask,
    cancel: &AtomicBool,
    mut show: impl FnMut(Option<Arc<str>>, &'static str),
) -> Result<Reply> {
    let sql = "SELECT id, scope, meeting_id, folder_id FROM chats WHERE id = ?1";
    let scope = conn.query_row(sql, [chat], scope)?;
    let off = gate::marked(conn)?;
    // Before anything is read: if a transcript is replaced from here on, its references count as outdated.
    let mut versions = db::transcript_versions(conn)?;
    let (known, removed) = (versions.clone(), removed(conn)?);
    if let Some(id) = only_meeting(&scope) {
        // Still being recorded.
        versions.entry(id.clone()).or_insert(0);
    }
    let event = match &scope {
        Scope::Meeting(id) if live::is_event(id) => prep::upcoming(conn, id)?,
        _ => None,
    };
    let (prompt, input, read) = input(conn, hex_dir, chat, turn, &scope, event.as_ref(), &off)?;
    let own = db::setting(conn, prompt.key())?;
    let about = ai::about(db::setting(conn, ai::ABOUT)?.as_deref());
    let question: String = conn.query_row("SELECT question FROM turns WHERE id = ?1", [turn], |r| r.get(0))?;
    let folder = match &scope {
        // Never for a chat about everything: it would take what holds for one client for the others.
        Scope::All => None,
        // It is for the user, not for the guests.
        _ if is_mail(conn, &scope, &question)? => None,
        Scope::Folder(id) => *id,
        Scope::Meeting(id) if live::is_event(id) => event.as_ref().and_then(|e| e.folder),
        Scope::Meeting(id) => folder::of_meeting(conn, id)?,
    };
    let (context, _) = folder::for_ai(conn, folder)?;
    // They belong to the Claude account.
    let services = match ai::Choice::of(conn)?.which {
        ai::Which::Claude => connectors::chosen(db::setting(conn, connectors::KEY)?.as_deref()),
        _ => connectors::Chosen::new(),
    };
    // The chat about one meeting has its transcript in the input, so it needs no server for meetings.
    let (config, mut allowed) = match prompt {
        Prompt::AllMeetingsChat => {
            tools(dir, turn, &scope, event.as_ref()).map(|(config, tools)| (Some(config), tools))?
        }
        _ => (None, Vec::new()),
    };
    allowed.extend(connectors::allowed(&services));
    let denied = connectors::denied(&services);
    let only = (!services.is_empty()).then(|| connectors::only(&services, config.as_ref()));
    let config = config.map(|c| c.to_string());
    let allowed: Vec<&str> = allowed.iter().map(String::as_str).collect();
    let denied: Vec<&str> = denied.iter().map(String::as_str).collect();
    let mcp = ai::Mcp { config: config.as_deref(), tools: &allowed, denied: &denied, only: only.as_deref() };
    let request = ai::Request {
        system: &(about + &context + &ai::system(&[(prompt, own.as_deref())]) + &connectors::rules(&services)),
        input: &input,
        model: "sonnet",
        effort: "low",
        mcp: (!allowed.is_empty()).then_some(mcp),
    };
    let mut links = Links::new(conn, hex_dir, &scope);
    links.read = Some(versions.clone());
    let (mut so_far, mut shown, mut asked) = (String::new(), Instant::now(), Vec::new());
    let mut meetings: Vec<String> = if let Scope::Meeting(id) = &scope { vec![id.clone()] } else { Vec::new() };
    // As for a briefing: without one of them, it would look as if there was nothing.
    meetings.extend(event.iter().flat_map(|e| e.meetings.clone()));
    // What the tools read is added by the server, see `mcp`.
    let read = read.map(|mut read| {
        read.extend(meetings.iter().cloned().chain(folder.map(gate::key)));
        json!(read).to_string()
    });
    conn.execute("UPDATE turns SET read = ?2 WHERE id = ?1", params![turn, read])?;
    // Turned off under the id of another copy of the event.
    if let Some(marked) = event.as_ref().map_or(Ok(None), |e| gate::of_event(conn, &e.event))? {
        meetings.insert(0, marked);
    }
    let others = matches!(prompt, Prompt::AllMeetingsChat).then_some(&off);
    let about = About { meetings: &meetings, folder, others, confirmed: false };
    let result = gate::ask(ask, conn, &about, request, cancel, &mut |event| match event {
        ai::Event::Delta(text) => {
            so_far += &text;
            // Smooth enough to read along.
            if shown.elapsed() > Duration::from_millis(50) {
                shown = Instant::now();
                show(Some(with_breaks(&links.resolve(&so_far, false)).into()), "Writing…");
            }
        }
        ai::Event::Tool(name) => {
            so_far.clear();
            asked.extend(connectors::of_tool(&name).map(|s| s.name).filter(|s| !asked.contains(s)));
            show(None, status(&name));
        }
    });
    let text = match result {
        Ok(text) => connectors::with_asked(&text, &asked),
        Err(e) => {
            conn.execute("UPDATE turns SET answer = NULL, error = ?2 WHERE id = ?1", params![turn, e])?;
            return Ok(Reply::Failed(e));
        }
    };
    // Against the transcripts as they are now.
    links.known.clear();
    let live = only_meeting(&scope).is_some_and(|id| versions.get(id) == Some(&0));
    let text = if live { links.without_invented(&text) } else { text };
    let resolved = links.resolve(&text, true);
    let used: HashMap<_, _> = versions.into_iter().filter(|(id, _)| links.known.contains_key(id)).collect();
    // Together with the check, so that nothing can go in between.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let now = db::transcript_versions(&tx)?;
    // The chat about one meeting has only read that one.
    let read = |id: &String| only_meeting(&scope).is_none_or(|only| only == id);
    let gone = known.keys().any(|id| read(id) && !now.contains_key(id))
        || self::removed(&tx)?.iter().any(|r| read(&r.0) && !removed.contains(r));
    let reply = if gone {
        tx.execute("UPDATE turns SET answer = NULL, error = ?2 WHERE id = ?1", params![turn, GONE])?;
        Reply::Failed(GONE.into())
    } else {
        tx.execute(
            "UPDATE turns SET answer = ?2, error = NULL, versions = ?3 WHERE id = ?1",
            params![turn, text, serde_json::to_string(&used)?],
        )?;
        Reply::Answer(with_breaks(&resolved).into())
    };
    tx.commit()?;
    if let (true, Some(id)) = (live, only_meeting(&scope)) {
        // The import may have come in between. The answer is there either way, and opening the chat tries again.
        settle(conn, hex_dir, id).ok();
    }
    Ok(reply)
}

/// Lines stay lines, as in the closing of an email. Markdown would join them.
fn with_breaks(answer: &str) -> String {
    let (mut out, mut at) = (String::new(), 0);
    for (event, range) in Parser::new_ext(answer, Options::ENABLE_TABLES).into_offset_iter() {
        if event == Event::SoftBreak {
            out += &answer[at..range.start];
            out += "  ";
            at = range.start;
        }
    }
    out + &answer[at..]
}

/// Asks in a new chat and returns the answer as the AI wrote it, for `quality`.
#[cfg(test)]
pub fn ask_once(
    conn: &mut Connection,
    dir: &Path,
    scope: Scope,
    question: &str,
    ask: &Ask,
) -> std::result::Result<String, String> {
    let id: i64 = conn.query_row("SELECT coalesce(max(id), 0) + 1 FROM turns", [], |r| r.get(0)).unwrap();
    let turn = Turn { id, question: question.into(), reply: Reply::None, as_of: None };
    save_question(conn, id, &scope, &turn).unwrap();
    match answer(conn, (dir, dir), (id, id), ask, &AtomicBool::new(false), |_, _| {}).unwrap() {
        Reply::Failed(e) => Err(e),
        _ => Ok(conn.query_row("SELECT answer FROM turns WHERE id = ?1", [id], |r| r.get(0)).unwrap()),
    }
}

/// Every passage removed from a transcript: meeting, source, start and end.
fn removed(conn: &Connection) -> Result<HashSet<(String, String, i64, i64)>> {
    let mut q = conn.prepare("SELECT meeting_id, source, start_ms, end_ms FROM removed")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn status(tool: &str) -> &'static str {
    if let Some(service) = connectors::of_tool(tool) {
        return service.status;
    }
    match tool.rsplit("__").next() {
        Some("get_transcript") => "Reading transcripts…",
        Some("get_summary") => "Reading summaries…",
        _ => "Searching meetings…",
    }
}

/// This program as the server for the AI. A folder chat gets a server that knows nothing but the folder, one about an
/// event nothing but its earlier meetings. It notes for the turn which meetings it shows.
fn tools(dir: &Path, turn: i64, scope: &Scope, event: Option<&Upcoming>) -> Result<(serde_json::Value, Vec<String>)> {
    let mut args = vec!["mcp".to_owned()];
    if let Scope::Meeting(_) = scope {
        args.push("--meetings".into());
        // Without any, a word that is no meeting: never all of them.
        let earlier = event.map(|e| e.meetings.clone()).filter(|m| !m.is_empty());
        args.extend(earlier.unwrap_or_else(|| vec!["none".into()]));
    }
    if let Scope::Folder(id) = scope {
        args.extend(["--folder".into(), id.ok_or("The folder of this chat no longer exists.")?.to_string()]);
    }
    // A test is no server.
    let built = cfg!(test).then(|| concat!(env!("CARGO_MANIFEST_DIR"), "/target/debug/meety").into());
    let server = json!({ "command": built.map_or_else(std::env::current_exe, Ok)?, "args": args,
                         "env": { "MEETY_DATA_DIR": std::path::absolute(dir)?, "MEETY_TURN": turn.to_string() } });
    let tools = ["search_meetings", "list_meetings", "get_transcript", "get_summary"];
    Ok((json!({ "mcpServers": { "meety": server } }), tools.map(|t| format!("mcp__meety__{t}")).into()))
}

/// Meetings that something may be from; `None` if that is not known.
type Read = Option<HashSet<String>>;

#[cfg(test)]
thread_local! {
    /// Another time than now, in UTC, for questions about "today".
    pub static NOW: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Whether the answer will be offered as a mail to the guests, see reply_mail.rs.
fn is_mail(conn: &Connection, scope: &Scope, question: &str) -> Result<bool> {
    let saved = questions::saved(db::setting(conn, questions::KEY)?.as_deref());
    let meeting = matches!(scope, Scope::Meeting(id) if !live::is_event(id));
    Ok(meeting && saved.iter().any(|q| q.mail && q.text == question))
}

/// Everything the AI gets to see besides the rules, and what is in the earlier answers among it.
fn input(
    conn: &Connection,
    hex_dir: &Path,
    chat: i64,
    turn: i64,
    scope: &Scope,
    event: Option<&Upcoming>,
    off: &HashSet<String>,
) -> Result<(Prompt, String, Read)> {
    let clean = |s: &str| s.replace(['\n', '\r', '<'], " ");
    let now = "now";
    #[cfg(test)]
    let now = &NOW.with_borrow(|n| n.clone().unwrap_or(now.into()));
    let (today, question, as_of): (String, String, Option<i64>) = conn.query_row(
        "SELECT strftime('%Y-%m-%d %H:%M', ?2, 'localtime'), question, as_of_ms FROM turns WHERE id = ?1",
        params![turn, now],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mail = is_mail(conn, scope, &question)?;
    let weekday = "SELECT CAST(strftime('%w', ?1, 'localtime') AS INTEGER)";
    let weekday = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"]
        [conn.query_row(weekday, [now], |r| r.get::<_, usize>(0))?];
    let mut input = format!("Now: {weekday}, {today}\n");
    let prompt = match scope {
        Scope::Meeting(id) if live::is_event(id) => {
            let notes = live::notes(conn, id)?;
            input += &prep::for_ai(event, notes.as_ref());
            Prompt::AllMeetingsChat
        }
        Scope::Meeting(id) => {
            let meeting = db::meetings(conn)?.into_iter().find(|m| m.id == *id);
            let notes = live::notes(conn, id)?;
            let (transcript, summary) = match &meeting {
                Some(m) => {
                    input += &format!("Meeting: {}, {}, {}\n", clean(&m.title), m.day, m.time);
                    input += &planned(m);
                    (db::transcript(conn, id)?, db::summary(conn, id)?.html.unwrap_or_default())
                }
                None => {
                    if let Some(title) = notes.as_ref().and_then(|n| n.title.as_ref()) {
                        input += &format!("Meeting: {}\n", clean(title));
                    }
                    if let Some(at) = as_of {
                        input += &format!(
                            "The meeting is still going on, {} so far. The transcript is provisional and lags a few \
                             seconds behind; there is no summary yet.\n",
                            clock(at)
                        );
                    }
                    (live::transcript(hex_dir, id), String::new())
                }
            };
            if meeting.as_ref().is_some_and(|m| m.from_notes) {
                input += "Nobody recorded this meeting, so there is no transcript and there are no timestamps. The \
                          summary only puts the user's notes in order. What they do not say is not known; say so.\n";
            } else {
                input += &ai::block("transcript", &shortened(&spoken(&transcript.lines)));
            }
            // What was only for the user must not get into a mail, so it is not even there: the summary mixes it with
            // the rest, and earlier answers may be about it. Without a recording, the notes are all there is.
            let summary = if mail { String::new() } else { summary::markdown(&summary) };
            if !summary.trim().is_empty() {
                input += &ai::block("summary", &summary);
            }
            let (notes, prep) = notes.map(|n| (n.html, n.prep.unwrap_or_default())).unwrap_or_default();
            let (notes, prep) = (summary::markdown(&notes), summary::markdown(&prep));
            // What was deleted since then is not sent anymore.
            let left = ai::note_lines(&notes);
            let prep: Vec<_> = ai::note_lines(&prep).into_iter().filter(|l| left.contains(l)).collect();
            let from_notes = meeting.as_ref().is_some_and(|m| m.from_notes);
            let noted: Vec<_> = left.iter().filter(|l| from_notes && !prep.contains(l)).copied().collect();
            let texts = if mail {
                [("notes", noted.join("\n")), ("prepared", String::new())]
            } else {
                [("notes", notes.clone()), ("prepared", prep.join("\n"))]
            };
            for (tag, text) in &texts {
                if !text.trim().is_empty() {
                    input += &ai::block(tag, text);
                }
            }
            Prompt::MeetingChat
        }
        Scope::Folder(id) => {
            let folder = filing::folders(conn)?.into_iter().find(|f| Some(f.id) == *id);
            let name = folder.ok_or("The folder of this chat no longer exists.")?.name;
            input += &format!("This chat is only about the folder: {}\n", clean(&name));
            Prompt::AllMeetingsChat
        }
        Scope::All => Prompt::AllMeetingsChat,
    };
    // Newest first until the space is used up. Raw text, so the AI finds its own references again.
    let mut q = conn.prepare(
        "SELECT question, answer, versions, read FROM turns WHERE chat_id = ?1 AND id < ?2 AND answer IS NOT NULL
         ORDER BY id DESC LIMIT ?3",
    )?;
    let mut links = Links::new(conn, hex_dir, scope);
    let earlier = q.query_map([chat, turn, if mail { 0 } else { HISTORY_TURNS }], |r| {
        let answer: String = r.get(1)?;
        let read: Read = r.get::<_, Option<String>>(3)?.and_then(|json| serde_json::from_str(&json).ok());
        // From before AI was turned off for a meeting it has something from, or may have.
        if read.as_ref().map_or(!off.is_empty(), |read| !read.is_disjoint(off)) {
            return Ok(None);
        }
        links.read = read_versions(r.get(2)?);
        let answer = links.without_outdated(&connectors::without_asked(&answer));
        Ok(Some((format!("Question: {}\nAnswer: {answer}\n\n", r.get::<_, String>(0)?), read)))
    })?;
    let (mut history, mut size, mut all_read) = (Vec::new(), 0, Some(HashSet::new()));
    for turn in earlier {
        let Some((turn, read)) = turn? else { continue };
        size += turn.chars().count();
        if size > HISTORY_CHARS && !history.is_empty() {
            break;
        }
        history.push(turn.chars().take(HISTORY_CHARS).collect::<String>());
        // The next answer can repeat what is in this one.
        all_read = all_read.zip(read).map(|(all, read)| &all | &read);
    }
    if !history.is_empty() {
        history.reverse();
        input += &ai::block("history", history.concat().trim_end());
    }
    let saved = questions::saved(db::setting(conn, questions::KEY)?.as_deref());
    if mail {
        input += "Email: yes\n";
    }
    if QUICK.contains(&question.as_str()) || saved.iter().any(|q| q.text == question) {
        input += "Saved question: yes\n";
    }
    Ok((prompt, input + &ai::block("question", &question), all_read))
}

/// Leaves out the middle of an extremely long transcript and says so.
// ponytail: nobody meets for six hours; if they do, answer from the parts through the tools instead.
fn shortened(lines: &[String]) -> String {
    let length = |l: &String| l.chars().count() + 1;
    if lines.iter().map(length).sum::<usize>() <= TRANSCRIPT_CHARS {
        return lines.join("\n");
    }
    let fitting = |lines: &mut dyn Iterator<Item = &String>| {
        let mut size = 0;
        lines.take_while(|l| (size += length(l), size <= TRANSCRIPT_CHARS / 2).1).count()
    };
    let (head, tail) = (fitting(&mut lines.iter()), fitting(&mut lines.iter().rev()));
    let gap = "(The middle of this very long transcript is missing here. Say so if the answer could be in it.)";
    [&lines[..head], &[gap.to_owned()], &lines[lines.len() - tail..]].concat().join("\n")
}

// State

impl Talk {
    fn new(id: i64, scope: Scope, turns: Vec<Turn>) -> Self {
        Talk { id, scope, turns, shown: true, full: false, offset: Rc::new(Cell::new((0.0, true))) }
    }

    fn key(&self) -> String {
        format!("chat-{}", self.id)
    }

    fn last(&self) -> Option<&Turn> {
        self.turns.last()
    }

    #[cfg(test)]
    pub fn question(&self) -> &str {
        &self.last().unwrap().question
    }

    #[cfg(test)]
    pub fn answered(&self) -> bool {
        self.last().is_some_and(|t| matches!(t.reply, Reply::Answer(_)))
    }
}

impl State {
    /// The chat that belongs to the page, also while it is hidden.
    fn any_talk(&self) -> Option<&Talk> {
        self.open.as_ref().map_or(self.chat.talk.as_ref(), |o| o.talk.as_ref())
    }

    /// What the chat is about, the question and the answer as it is shown, if there is one.
    pub fn answered_turn(&self, id: i64) -> Option<(&Scope, &str, &str)> {
        let talk = self.any_talk()?;
        let turn = talk.turns.iter().find(|t| t.id == id)?;
        let Reply::Answer(answer) = &turn.reply else { return None };
        Some((&talk.scope, &turn.question, answer))
    }

    /// The visible chat.
    pub fn talk(&self) -> Option<&Talk> {
        self.any_talk().filter(|t| t.shown)
    }

    /// The chat that has the page to itself.
    pub fn full_talk(&self) -> Option<&Talk> {
        self.talk().filter(|t| t.full)
    }

    /// The chat that floats above the page.
    pub fn floating_talk(&self) -> Option<&Talk> {
        self.talk().filter(|t| !t.full)
    }

    /// Whether a floating chat would have room for about six lines. If not, it starts out large.
    pub fn roomy(&self) -> bool {
        panel_height(self.height.get()) >= 196.0
    }

    fn draft(&mut self) -> &mut TextEdit {
        self.open.as_mut().map_or(&mut self.chat.draft, |o| &mut o.draft)
    }

    /// The question the open chat is waiting for.
    fn waiting(&self) -> Option<&Run> {
        self.chat.runs.get(&self.any_talk()?.last()?.id)
    }

    /// The latest answer, if it is what someone is looking at rather than the summary.
    pub fn answer_to_copy(&mut self) -> Option<(String, Arc<str>)> {
        let writing = self.draft().focused;
        let talk = self.talk().filter(|t| t.full || writing || self.open.is_none())?;
        talk.turns.iter().rev().find_map(|turn| match &turn.reply {
            Reply::Answer(text) => Some((copy_key(turn), text.clone())),
            _ => None,
        })
    }

    /// Asks what is in the field.
    fn ask(&mut self, tx: &mut Tx) {
        let question = self.draft().text.trim().to_owned();
        if self.ask_for(question, tx) {
            *self.draft() = TextEdit::new("");
        }
    }

    /// What the next question is about.
    pub fn scope(&self) -> Scope {
        if let Some(talk) = self.any_talk() {
            return talk.scope.clone();
        }
        let place = match self.manage.place {
            Place::All => Scope::All,
            Place::Folder(id) => Scope::Folder(Some(id)),
        };
        self.open.as_ref().map_or(place, |o| Scope::Meeting(o.id.clone()))
    }

    pub fn pick_question(&mut self, tx: &mut Tx) {
        let ids = vec![self.open.as_ref().map_or_else(String::new, |o| o.id.clone())];
        self.pick(Pick::Questions, ids, None, tx);
    }

    /// Asks a saved question, or puts it in the field while another one is being answered.
    pub fn ask_saved(&mut self, question: &str, tx: &mut Tx) {
        if !self.ask_for(question.trim().to_owned(), tx) {
            *self.draft() = TextEdit::new(question.trim());
            tx.focus_when_shown(FIELD, false);
        }
    }

    /// Asks in the open chat or in a new one. `false`: not possible right now.
    pub fn ask_for(&mut self, question: String, tx: &mut Tx) -> bool {
        // Before Hex has given the recording an id, there is nothing to ask about.
        let draft = self.open.as_ref().is_some_and(|o| live::is_draft(&o.id));
        if question.is_empty() || self.back.is_none() {
            return false;
        }
        if draft || self.waiting().is_some() {
            let why = match draft {
                true if self.record.starting.is_some() => "Available once the recording has started",
                true => "Available once this is a meeting",
                false => "Wait for the answer, or stop it",
            };
            self.hint(why, tx);
            return false;
        }
        // Counts up even if the clock is set back.
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64);
        let known = self.chat.list.first().map_or(0, |c| c.id);
        let id = now.max(self.chat.last_id + 1).max(known + 1);
        self.chat.last_id = id;
        if self.any_talk().is_none() {
            let scope = self.scope();
            self.show_talk(Talk::new(id, scope, Vec::new()), tx);
        }
        let roomy = self.roomy();
        let Some(talk) = self.talk_mut() else { return false };
        talk.full |= !talk.shown && !roomy;
        talk.shown = true;
        talk.turns.push(Turn { id, question, reply: Reply::None, as_of: None });
        tx.scroll_to_bottom_instant(talk.key());
        tx.focus_when_shown(FIELD, false);
        self.send();
        true
    }

    /// In a chat of its own, not after what was asked before.
    pub fn ask_anew(&mut self, question: String, tx: &mut Tx) {
        if self.waiting().is_none() {
            self.drop_talk(tx);
        }
        if !self.ask_for(question.clone(), tx) {
            *self.draft() = TextEdit::new(question);
        }
    }

    fn talk_mut(&mut self) -> Option<&mut Talk> {
        match &mut self.open {
            Some(open) => open.talk.as_mut(),
            None => self.chat.talk.as_mut(),
        }
    }

    fn show_talk(&mut self, mut talk: Talk, tx: &mut Tx) {
        tx.instant();
        talk.full = !self.roomy();
        match &mut self.open {
            Some(open) => {
                open.talk = Some(talk);
            }
            None => self.chat.talk = Some(talk),
        }
    }

    fn ask_again(&mut self) {
        if let Some(turn) = self.talk_mut().and_then(|t| t.turns.last_mut()) {
            turn.reply = Reply::None;
            self.send();
        }
    }

    /// Sends the last question of the open chat. Every one has a thread and a connection of its own, so neither
    /// summaries nor other chats wait.
    fn send(&mut self) {
        // The notes go along, also what was written a moment ago.
        self.save();
        let as_of = self.open.as_ref().and_then(|o| self.record.elapsed(&o.id));
        let Some(talk) = self.talk_mut() else { return };
        let (chat, scope) = (talk.id, talk.scope.clone());
        let Some(last) = talk.turns.last_mut() else { return };
        last.as_of = as_of;
        let asked = Turn { id: last.id, question: last.question.clone(), reply: Reply::None, as_of };
        let turn = asked.id;
        let Some(back) = &self.back else { return };
        let hex_dir = back.hex.dir.clone();
        let meeting = if let Scope::Meeting(id) = &scope { Some(id.clone()) } else { None };
        let run = Run { cancel: Arc::default(), text: None, status: "Thinking…", meeting };
        let (app, ask, dir, cancel) = (back.app.clone(), back.ask.clone(), back.dir.clone(), run.cancel.clone());
        self.chat.runs.insert(turn, run);
        back.store.run(move |conn| {
            let saved = save_question(conn, chat, &scope, &asked).and_then(|()| list(conn));
            let chats = match saved {
                Ok(chats) => chats,
                Err(e) => {
                    let reply = Reply::Failed(e.to_string());
                    return app.update(move |s: &mut State, _: &mut Tx| s.answered(turn, reply));
                }
            };
            app.update(move |s: &mut State, _: &mut Tx| s.chat.list = chats);
            std::thread::spawn(move || {
                let show = |text, status| {
                    app.update(move |s: &mut State, _: &mut Tx| {
                        if let Some(run) = s.chat.runs.get_mut(&turn) {
                            (run.text, run.status) = (text, status);
                        }
                    });
                };
                let reply = db::open(&dir)
                    .and_then(|conn| answer(&conn, (&dir, &hex_dir), (chat, turn), &*ask, &cancel, show))
                    .unwrap_or_else(|e| Reply::Failed(e.to_string()));
                app.update(move |s: &mut State, _: &mut Tx| s.answered(turn, reply));
            });
        });
    }

    fn answered(&mut self, turn: i64, reply: Reply) {
        self.chat.runs.remove(&turn);
        let talks = self.chat.talk.iter_mut().chain(self.open.iter_mut().filter_map(|o| o.talk.as_mut()));
        if let Some(turn) = talks.flat_map(|t| &mut t.turns).find(|t| t.id == turn) {
            turn.reply = reply;
        }
    }

    /// Checks the references of the open chats again after transcripts have changed.
    pub fn reload_talks(&self) {
        let Some(back) = &self.back else { return };
        let talks = self.chat.talk.iter().chain(self.open.iter().filter_map(|o| o.talk.as_ref()));
        for id in talks.map(|t| t.id) {
            let (app, hex_dir) = (back.app.clone(), back.hex.dir.clone());
            back.store.run(move |conn| {
                let Ok((_, loaded)) = load(conn, &hex_dir, id) else { return };
                app.update(move |s: &mut State, _: &mut Tx| {
                    // Only finished answers: one may have arrived or been asked for again in the meantime.
                    for new in loaded.into_iter().filter(|t| matches!(t.reply, Reply::Answer(_))) {
                        if !s.chat.runs.contains_key(&new.id) {
                            s.answered(new.id, new.reply);
                        }
                    }
                });
            });
        }
    }

    /// Stops answers about these meetings.
    pub fn cancel_answers(&self, ids: &[String]) {
        for run in self.chat.runs.values().filter(|r| r.meeting.as_ref().is_some_and(|m| ids.contains(m))) {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Chats that are about something else from now on; an answer on its way comes along.
    pub fn move_chats(&mut self, from: &Scope, to: Scope) {
        let talk = self.open.iter_mut().filter_map(|o| o.talk.as_mut()).map(|t| &mut t.scope);
        for scope in self.chat.list.iter_mut().map(|c| &mut c.scope).chain(talk).filter(|s| **s == *from) {
            *scope = to.clone();
        }
        if let (Scope::Meeting(from), Scope::Meeting(to)) = (from, &to) {
            for id in self.chat.runs.values_mut().filter_map(|r| r.meeting.as_mut()).filter(|id| *id == from) {
                *id = to.clone();
            }
        }
    }

    fn cancel_answer(&mut self) {
        if let Some(run) = self.waiting() {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Earlier chats that fit the current view; outside of folders and meetings all but those about a meeting.
    pub fn chats(&self) -> impl Iterator<Item = &Chat> {
        self.chat.list.iter().filter(|c| match (&self.open, &c.scope) {
            (Some(open), Scope::Meeting(id)) => open.id == *id,
            (Some(_), _) | (None, Scope::Meeting(_)) => false,
            (None, scope) => match self.manage.place {
                Place::All => true,
                Place::Folder(id) => *scope == Scope::Folder(Some(id)),
            },
        })
    }

    pub fn open_chat(&mut self, id: i64, tx: &mut Tx) {
        let Some(back) = &self.back else { return };
        let (app, hex_dir) = (back.app.clone(), back.hex.dir.clone());
        back.store.run(move |conn| {
            let loaded = load(conn, &hex_dir, id);
            app.update(move |s: &mut State, tx: &mut Tx| match loaded {
                Ok((scope, turns)) => {
                    let talk = Talk::new(id, scope, turns);
                    let fits = match (&talk.scope, &s.open) {
                        (Scope::Meeting(id), open) => open.as_ref().is_some_and(|o| o.id == *id),
                        (_, open) => open.is_none(),
                    };
                    if fits {
                        tx.scroll_to_bottom_instant(talk.key());
                        tx.focus_when_shown(FIELD, false);
                        s.show_talk(talk, tx);
                    }
                }
                Err(e) => s.problems.push(format!("The chat can’t be opened: {e}")),
            });
        });
        tx.instant();
    }

    /// Hides the chat; an answer goes on, and ⌘J brings it back.
    pub fn close_talk(&mut self, tx: &mut Tx) {
        tx.instant();
        self.dismiss();
        let list = self.open.is_none() && self.full_talk().is_some();
        if let Some(talk) = self.talk_mut() {
            (talk.shown, talk.full) = (false, false);
        }
        if list {
            self.show_list(tx);
        }
    }

    /// The page starts over without a chat; the old one stays among the earlier ones.
    fn drop_talk(&mut self, tx: &mut Tx) {
        self.close_talk(tx);
        match &mut self.open {
            Some(open) => open.talk = None,
            None => self.chat.talk = None,
        }
    }

    /// Between floating and a place of its own; what is being written and read stays.
    fn resize_talk(&mut self, tx: &mut Tx) {
        let Some(talk) = self.talk_mut().filter(|t| t.shown) else { return };
        talk.full = !talk.full;
        tx.instant();
        self.dismiss();
        if self.draft().focused {
            tx.focus_when_shown(FIELD, false);
        }
        if self.open.is_none() && self.full_talk().is_none() {
            self.show_list(tx);
        }
        self.restore_talk(tx);
    }

    fn delete_talk(&mut self, tx: &mut Tx) {
        self.cancel_answer();
        let Some(id) = self.talk().map(|t| t.id) else { return };
        self.drop_talk(tx);
        self.delete_chat(id, true);
    }

    pub fn open_reference(&mut self, url: &str, tx: &mut Tx) {
        let Some((id, seq)) = url.strip_prefix(LINK).and_then(|u| u.rsplit_once('/')) else { return };
        tx.instant();
        let second = seq.strip_prefix(AT).and_then(|s| s.parse().ok());
        let line = second.and_then(|s| self.open.as_ref()?.line_at(s));
        let (id, seq) = (id.to_owned(), line.or(seq.parse().ok()));
        if let Some(open) = &mut self.open {
            // Both fit next to each other once the chat floats.
            if let Some(talk) = &mut open.talk {
                talk.full = false;
            }
            // Even without a place, for looking oneself.
            self.transcript_open = true;
        }
        // Another page, but the way back leads to this chat.
        let talk = self.chat.talk.take();
        self.open(id, seq, tx);
        self.chat.talk = talk;
        tx.blur();
    }

    /// Shows the open chat again where it was.
    pub fn restore_talk(&self, tx: &mut Tx) {
        tx.instant();
        if let Some(talk) = self.talk() {
            match talk.offset.get() {
                (_, true) => tx.scroll_to_bottom_instant(talk.key()),
                (y, false) => tx.scroll_to_y(talk.key(), y),
            }
        }
    }
}

/// Keys that work everywhere, also while writing in a text.
pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.is_command('j') && ev.mods.shift {
        s.resize_talk(tx);
        return true;
    }
    if ev.is_command('j') {
        let roomy = s.roomy();
        if let Some(talk) = s.talk_mut().filter(|t| !t.shown) {
            tx.instant();
            (talk.shown, talk.full) = (true, !roomy);
            s.restore_talk(tx);
        } else if s.is_silent() && s.talk().is_none() {
            s.hint("Not sent to the AI, so there are no questions here.", tx);
        }
        if !s.is_silent() {
            tx.focus_when_shown(FIELD, false);
        }
        return true;
    }
    false
}

fn field_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.key == Key::Text("/".into()) && s.draft().text.is_empty() {
        s.pick_question(tx);
        return true;
    }
    // A popover above closes first.
    if ev.key != Key::Escape || s.floating() {
        return false;
    }
    // Straight away, without a stop to leave the field; a question in it stays there.
    let floats = s.floating_talk().is_some();
    if floats || s.full_talk().is_some() && s.draft().text.trim().is_empty() {
        s.close_talk(tx);
        tx.blur();
        // During a meeting, back to writing.
        if floats && s.open.as_ref().is_some_and(|o| s.record.is_open(&o.id)) {
            tx.focus(crate::detail::DOC, false);
        }
        return true;
    }
    false
}

// Views

/// The field for questions, for `docked`. `hint` says what about.
pub fn field(s: &State, hint: &str, k: &Kit) -> El {
    // Also while the chat is hidden: the next question continues it.
    let hint = if s.any_talk().is_some() { "Ask a follow-up question…" } else { hint };
    let draft = s.open.as_ref().map_or(&s.chat.draft, |o| &o.draft);
    let running = s.waiting().is_some();
    let ready = !draft.text.trim().is_empty();
    let send = if running {
        IconButton::new(&STOP).help("Stop").on_press(|s: &mut State, _: &mut Tx| s.cancel_answer())
    } else {
        IconButton::new(&SEND).help("Ask  ↩").on_press(|s: &mut State, tx: &mut Tx| s.ask(tx))
    };
    let send = send
        .variant(if ready || running { IconButtonVariant::Contrast } else { IconButtonVariant::GhostMuted })
        .control_size(ControlSize::Large)
        .build(k)
        .key("send");
    let mut large = k.clone();
    large.metrics.text_area = Some(rune_kit::TextAreaMetrics { style: BODY.lh(20.0), padding: 8.0 });
    let input = TextArea::new(draft)
        .plain()
        .width(None)
        .auto_grow(1, 6)
        .label(hint)
        .placeholder(hint)
        .on_edit(|s: &mut State| s.draft())
        .on_submit(|s: &mut State, tx: &mut Tx| s.ask(tx))
        .on_key(field_key)
        .build(&large)
        .key(FIELD);
    let saved = button(&SAVED, "Saved questions  /", "saved", k);
    let mut line = row()
        .key("ask-box")
        .w_full()
        .items_end()
        .gap(2.0)
        // What is typed begins at the axis, not the box around it.
        .child(input.grow(1.0).min_w(0.0).ml(-8.0))
        .child(saved.mb(3.0).on_press(|s: &mut State, tx: &mut Tx| s.pick_question(tx)));
    if s.chats().next().is_some() {
        line = line.child(button(&glyphs::CLOCK, "Earlier chats", HISTORY, k).mb(3.0).on_press(
            |s: &mut State, tx: &mut Tx| {
                let ids = vec![s.open.as_ref().map_or_else(String::new, |o| o.id.clone())];
                s.pick(Pick::Chats, ids, None, tx);
            },
        ));
    }
    line.child(send.mb(3.0).mr(-8.0))
}

/// During a meeting: questions one has no time to type.
pub fn quick(s: &State, k: &Kit) -> Option<El> {
    let open = s.open.as_ref().filter(|o| s.record.elapsed(&o.id).is_some())?;
    if !open.draft.text.trim().is_empty() || s.waiting().is_some() {
        return None;
    }
    let ask = |question: &'static str| {
        Button::new(question)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(move |s: &mut State, tx: &mut Tx| _ = s.ask_for(question.into(), tx))
            .build(k)
            .key(question)
    };
    Some(row().key("quick").w_full().flex_wrap().gap(6.0).pb(12.0).children(QUICK.map(ask)))
}

/// The field at the bottom of a page or column; it has its own space and covers nothing.
pub fn docked(field: El, above: Option<El>, axis: Axis, k: &Kit) -> El {
    let sign = icon(&SAY, 16.0).color(k.c.icon_muted).a11y_hidden();
    let sign = row().absolute(axis.at - axis.gap - 16.0, if axis.low { 13.0 } else { 16.0 }).child(sign);
    let foot = axis.column(field).py(if axis.low { 3.0 } else { 5.5 }).child(sign);
    let foot = foot.fill(k.c.bg_base).border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted);
    col().key("dock").w_full().children(above.map(|a| axis.column(a))).child(foot)
}

fn button(icon: &'static Icon, label: &str, key: &str, k: &Kit) -> El {
    IconButton::new(icon)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Large)
        .help(label.to_owned())
        .build(k)
        .key(key.to_owned())
}

/// Buttons for the open chat, in the toolbar or in the panel.
pub fn actions(full: bool, k: &Kit) -> El {
    let (icon, label) = if full { (&SHRINK, "Show as panel  ⇧⌘J") } else { (&GROW, "Show large  ⇧⌘J") };
    row()
        .gap(2.0)
        .center_y()
        .child(button(icon, label, "resize-chat", k).on_press(|s: &mut State, tx: &mut Tx| s.resize_talk(tx)))
        .child(button(&glyphs::PLUS, "New chat", "new-chat", k).on_press(|s: &mut State, tx: &mut Tx| {
            s.drop_talk(tx);
            tx.focus_when_shown(FIELD, false);
        }))
        .child(button(&TRASH, "Delete chat", "delete-chat", k).on_press(|s: &mut State, tx: &mut Tx| s.delete_talk(tx)))
}

/// A chat that fills the page.
pub fn page(s: &State, talk: &Talk, axis: Axis, k: &Rc<Kit>) -> El {
    col()
        .key(talk.key() + "-page")
        .w_full()
        .h_full()
        .child(thread(s, talk, axis, None, k))
        .child(foot(s, talk, axis, k))
}

/// Name of what the chat is about, for the toolbar.
pub fn place_name(s: &State, talk: &Talk) -> String {
    match &talk.scope {
        Scope::Folder(id) => s.folder(*id).map_or("Deleted folder".into(), |f| f.name.clone()),
        Scope::Meeting(_) => {
            s.open.as_ref().map(|o| o.title()).filter(|t| !t.is_empty()).unwrap_or("New meeting".into())
        }
        _ => "All meetings".into(),
    }
}

/// How high the chat above a page of this height may get: the lower half of the text, without toolbar and question
/// field. So the caret, which stays in the upper half (`scroll_margin`), is never behind it. The page can scroll that
/// much further.
pub fn panel_height(page: f32) -> f32 {
    ((page - 180.0) / 2.0).clamp(110.0, 400.0)
}

/// The chat above the page, right on top of the question field. It leaves the page usable. `axis`: of the page.
pub fn panel(s: &State, talk: &Talk, height: f32, axis: Axis, k: &Rc<Kit>) -> El {
    let tones = tones(k);
    // References and code keep their distance from the ground.
    let mut raised = (**k).clone();
    (raised.c.bg_base, raised.c.layer_02) = (tones.raised, k.c.layer_03);
    raised.c.bg_button_neutral = k.c.layer_03;
    let k = &Rc::new(raised);
    // A little wider than the text of the page, whose column its own text keeps.
    let out = if axis.narrow { 8.0 } else { 20.0 };
    let close = button(&glyphs::CLOSE, "Close chat  Esc", "close-chat", k)
        .on_press(|s: &mut State, tx: &mut Tx| s.close_talk(tx));
    // The rest only shows with the pointer or the keyboard in the panel, on a ground of its own.
    let rest = actions(false, k).radius(9.0).fill(k.c.bg_base).group_opacity(0.0, 1.0);
    let buttons = row().gap(2.0).pin(None, Some(8.0), Some(8.0), None).child(rest).child(close);
    let surface = col()
        .key("chat-panel")
        .label("Chat")
        .w_full()
        .max_w(COLUMN - 2.0 * out)
        .corners([14.0, 14.0, 0.0, 0.0])
        .shadow(-4.0, 24.0, rune::Color::BLACK.alpha(if k.dark { 0.45 } else { 0.14 }))
        .border(1.0, tones.raised_line)
        // Nothing of the page shows through: this is text to read.
        .fill(k.c.bg_base)
        .hover_group()
        .child(thread(s, talk, Axis { at: axis.at - out, right: 60.0, ..axis }, Some(panel_height(height)), k))
        .child(buttons);
    // Only the panel itself takes clicks.
    row().key("chat-place").pin(Some(out), None, Some(out), Some(0.0)).justify_center().child(moves_in(surface))
}

/// Coming in, a chat moves a few points; what it takes the place of is gone at once.
pub fn moves_in(chat: El) -> El {
    chat.transition(Transition::offset(0.0, 10.0))
        .transition_motion(Curve::tween(0.15, Easing::EASE_OUT), Anim::INSTANT)
        .enter_in_instant()
}

fn foot(s: &State, talk: &Talk, axis: Axis, k: &Kit) -> El {
    if matches!(talk.scope, Scope::Folder(id) if s.folder(id).is_none()) {
        let note = text("The folder of this chat was deleted. You can still read it.");
        return docked(note.font(k.ty.ui).color(k.c.text_muted).wrap(), None, axis, k);
    }
    if s.is_silent() {
        return docked(gate::instead_of_chat(s, k), None, axis, k);
    }
    docked(field(s, "Ask a follow-up question…", k), quick(s, k), axis, k)
}

/// `up_to`: only as high as its content, but no higher than this.
fn thread(s: &State, talk: &Talk, axis: Axis, up_to: Option<f32>, k: &Rc<Kit>) -> El {
    let mut turns = col().w_full().max_w(COLUMN).pl(axis.at).pr(axis.right).pt(18.0).pb(20.0).gap(22.0);
    for (i, turn) in talk.turns.iter().enumerate() {
        // A saved question goes by its name, as in the menu it was picked from.
        let saved = s.questions.iter().find(|q| q.text == turn.question);
        let question = text(saved.map_or(&*turn.question, |q| q.label()).to_owned())
            .font(TextStyle { weight: 600.0, ..BODY })
            .color(k.c.text_base)
            .wrap()
            .grow(1.0)
            .min_w(0.0)
            .selectable(true)
            .selection_color(k.selection());
        // The same sign as everything the user wrote.
        let bar = el().w(3.0).radius(1.5).fill(k.c.bg_accent).pin(Some(6.5), Some(1.0), None, Some(1.0));
        let asked = row().key(format!("question-{}", turn.id)).w_full().pl(INDENT).child(question).child(bar);
        let asked = if saved.is_some() { asked.help(turn.question.clone()) } else { asked };
        let last = i + 1 == talk.turns.len();
        let answer = reply(s, turn, last, k).key(format!("answer-{}", turn.id));
        turns = turns.child(col().w_full().gap(10.0).child(asked).child(el().w_full().pl(INDENT).child(answer)));
    }
    let offset = talk.offset.clone();
    let list = col()
        .key(talk.key())
        .w_full()
        .items_center()
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_edge_fade(20.0)
        .child(turns)
        .on_scroll_offset(move |p| offset.set((p.offset[1], p.offset[1] >= p.max[1] - 1.0)));
    match up_to {
        Some(height) => k.scroll_bar(list.max_h(height)),
        None => col().w_full().grow(1.0).min_h(0.0).child(k.scroll_bar(list.h_full())),
    }
}

/// Key of the button that copies this answer.
fn copy_key(turn: &Turn) -> String {
    format!("copy-{}", turn.id)
}

fn reply(s: &State, turn: &Turn, last: bool, k: &Rc<Kit>) -> El {
    let again = |label: &str| {
        Button::new(label)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut State, _: &mut Tx| s.ask_again())
            .build(k)
            .key("ask-again")
    };
    let quiet = |label: &str| {
        let label = text(label.to_owned()).font(BODY).color(k.c.text_muted);
        row().w_full().gap(10.0).center_y().min_h(28.0).child(label)
    };
    if let Some(run) = s.chat.runs.get(&turn.id) {
        return match &run.text {
            Some(text) => markdown(text, true, k),
            None => {
                let spinner = Spinner::new().size(14.0).color(k.c.text_muted).build(k);
                let label = text(run.status).font(BODY).color(k.c.text_muted);
                row().w_full().gap(10.0).center_y().min_h(28.0).child(spinner).child(label)
            }
        };
    }
    let offer = |line: El| line.children(last.then(|| again("Try again")));
    match &turn.reply {
        Reply::Answer(text) => {
            let as_of = turn.as_of.map(|at| {
                let label = rune::text(format!("as of {}", clock(at)));
                label
                    .font(crate::ui::TIME)
                    .color(k.c.text_muted)
                    .key("as-of")
                    .help("How far the meeting was when you asked")
            });
            let copy = copy::button(s, &copy_key(turn), Some(text.clone()), k);
            let id = turn.id;
            let mail = s.offers_mail(id).then(|| {
                Button::new("Review as email")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut State, tx: &mut Tx| s.draft_mail(id, tx))
                    .build(k)
                    .key(format!("mail-{id}"))
                    .help("Check recipients, subject and text. Nothing is sent.")
            });
            let below = row().gap(6.0).center_y().ml(-6.0).child(copy).children(mail).children(as_of);
            col().w_full().gap(4.0).child(markdown(text, false, k)).child(below)
        }
        Reply::Failed(e) if e == ai::CANCELLED => offer(quiet("Stopped.")),
        Reply::None => offer(quiet("Meety quit before the answer was finished.")),
        Reply::Failed(e) => offer(
            col()
                .w_full()
                .gap(10.0)
                .items_start()
                .child(Callout::danger().title("Couldn’t answer this question").description(e.clone()).build(k)),
        ),
    }
}

fn markdown(source: &Arc<str>, streaming: bool, k: &Kit) -> El {
    let style = MarkdownStyle::from_kit(k).body_font(BODY);
    let chip = PillStyle::new().bg(k.c.layer_02).fg(k.c.text_accent).radius(5.0).pad_x(5.0);
    let text = Markdown::from_shared(source.clone())
        .streaming(streaming)
        .streaming_motion(false)
        .selectable(true)
        .html_as_text(true)
        .autolink(false)
        .link_targets(|url| url.starts_with(LINK))
        .link_pill(move |_| Some((chip, None)))
        .link_pill_key(k.dark)
        .link_menu(false)
        .on_link_tx(|s: &mut State, url, tx| s.open_reference(url, tx))
        .render(&style);
    copy::selectable(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{wait, with_ai};
    use rune::{Mods, Runtime};
    use std::sync::Mutex;

    /// Three made-up meetings, `m1` in the folder "Garden".
    fn setup(name: &str) -> (std::path::PathBuf, Connection, i64) {
        let dir = crate::hex::tests::temp_dir(name);
        let mut conn = db::open(&dir).unwrap();
        for (id, ms) in [("m1", 1_767_260_000_000), ("m2", 1_767_250_000_000), ("m3", 1_767_240_000_000)] {
            db::save(&mut conn, &db::tests::meeting(id, ms)).unwrap();
        }
        let folder = filing::create_folder(&conn, "Garden").unwrap();
        filing::place(&mut conn, &["m1".into()], Some(folder), filing::Scope::Auto).unwrap();
        (dir, conn, folder)
    }

    /// No Hex.
    const NOWHERE: &str = "/nonexistent";

    /// Without the invisible characters around the label of a reference, see `copy::mark`.
    fn bare(answer: &str) -> String {
        answer.replace('\u{2060}', "")
    }

    fn new_turn(id: i64, question: &str) -> Turn {
        Turn { id, question: question.into(), reply: Reply::None, as_of: None }
    }

    #[test]
    fn services_only_join_when_turned_on_and_leave_the_folder_closed() {
        let (dir, mut conn, folder) = setup("chat-services");
        let seen = Arc::new(Mutex::new((String::new(), None::<(Option<String>, String, Option<String>)>)));
        let requests = seen.clone();
        let ask = move |r: &Checked, _: &AtomicBool, on: &mut dyn FnMut(ai::Event)| {
            let mcp = r.mcp.as_ref().map(|m| (m.config.map(Into::into), m.tools.join(","), m.only.map(Into::into)));
            *requests.lock().unwrap() = (r.system.to_owned() + r.input, mcp);
            if r.system.contains("Missive") {
                on(ai::Event::Tool("mcp__claude_ai_Missive__search_conversations".into()));
            }
            Ok("Yes (Missive, 2026-03-04) [Missive].".into())
        };
        let run = |conn: &mut Connection, turn, scope: &Scope| {
            save_question(conn, turn / 10, scope, &new_turn(turn, "Any mail?")).unwrap();
            let mut states = Vec::new();
            let reply =
                answer(conn, (&dir, NOWHERE.as_ref()), (turn / 10, turn), &ask, &AtomicBool::new(false), |_, s| {
                    states.push(s)
                });
            let Reply::Answer(text) = reply.unwrap() else { panic!() };
            let (text_seen, mcp) = seen.lock().unwrap().clone();
            (text.to_string(), states, text_seen, mcp)
        };
        let meeting = Scope::Meeting("m1".into());
        let (text, _, input, mcp) = run(&mut conn, 10, &meeting);
        assert!(mcp.is_none() && !input.contains("Missive") && !text.contains("Also searched"));
        assert!(run(&mut conn, 20, &Scope::All).3.unwrap().2.is_none());
        // What users wrote about themselves goes along; only stored questions are marked as such.
        db::set_setting(&conn, ai::ABOUT, Some("Mia Berg")).unwrap();
        db::set_setting(&conn, questions::KEY, Some(r#"[{"text":"Any mail?"}]"#)).unwrap();
        let input = run(&mut conn, 13, &meeting).2;
        assert!(input.starts_with("<about>\nMia Berg") && input.contains("Saved question: yes\n<question>"));
        assert!(!input.contains("Email: yes\n"));
        db::set_setting(&conn, questions::KEY, Some(r#"[{"text":"Any mail?","mail":true}]"#)).unwrap();
        assert!(run(&mut conn, 15, &meeting).2.contains("Email: yes\n"));
        assert!(!run(&mut conn, 25, &Scope::All).2.contains("Email: yes\n"), "no guests, no draft");
        db::set_setting(&conn, questions::KEY, None).unwrap();
        assert!(!run(&mut conn, 14, &meeting).2.contains("Saved question: yes\n<question>"));

        db::set_setting(&conn, connectors::KEY, Some(r#"{"Missive":["deliver_draft"]}"#)).unwrap();
        let (text, states, _, mcp) = run(&mut conn, 11, &meeting);
        assert_eq!(text, "Yes (Missive, 2026-03-04) [Missive].\n\n*Also searched: Missive*");
        assert_eq!(states, ["Searching Missive…"]);
        let (config, tools, only) = mcp.unwrap();
        assert!(config.is_none() && !tools.contains("meety") && !only.unwrap().contains("serverCommand"));
        // The line is Meety's; the AI does not get to see it.
        assert!(!run(&mut conn, 12, &meeting).2.contains("Also searched"));

        let (config, _, only) = run(&mut conn, 30, &Scope::Folder(Some(folder))).3.unwrap();
        assert!(config.unwrap().contains("--folder"));
        let only: serde_json::Value = serde_json::from_str(&only.unwrap()).unwrap();
        assert_eq!(only["allowedMcpServers"].as_array().unwrap().len(), 2);
        // Also a server for all meetings that the user registered with Claude Code must not get in.
        let command = &only["allowedMcpServers"][1]["serverCommand"];
        assert_eq!(
            (&command[1], &command[2], &command[3]),
            (&"mcp".into(), &"--folder".into(), &folder.to_string().into())
        );
    }

    #[test]
    fn a_mail_never_sees_what_was_only_for_the_user() {
        let (dir, mut conn, folder) = setup("chat-private");
        db::set_setting(&conn, questions::KEY, Some(r#"[{"text":"Mail?","mail":true}]"#)).unwrap();
        conn.execute("UPDATE folders SET context = 'SECRET folder' WHERE id = ?1", [folder]).unwrap();
        filing::place(&mut conn, &["m1".into()], Some(folder), filing::Scope::Auto).unwrap();
        db::save_summary(&mut conn, "m1", "<p>SECRET summary</p>").unwrap();
        live::save_notes(&conn, "m1", "<p>SECRET note</p><p>SECRET plan</p>").unwrap();
        conn.execute("UPDATE notes SET prep = '<p>SECRET plan</p>' WHERE id = 'm1'", []).unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let requests = seen.clone();
        let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            *requests.lock().unwrap() = r.system.to_owned() + r.input;
            Ok("SECRET answer".into())
        };
        let run = |conn: &mut Connection, turn, question| {
            save_question(conn, 1, &Scope::Meeting("m1".into()), &new_turn(turn, question)).unwrap();
            answer(conn, (&dir, NOWHERE.as_ref()), (1, turn), &ask, &AtomicBool::new(false), |_, _| {}).unwrap();
            seen.lock().unwrap().clone()
        };
        let all = ["folder", "summary", "note", "plan"].map(|s| format!("SECRET {s}"));
        let asked = run(&mut conn, 1, "Else?");
        assert!(all.iter().all(|s| asked.contains(s)), "{asked}");
        assert!(run(&mut conn, 2, "Else?").contains("SECRET answer"));
        let mail = run(&mut conn, 3, "Mail?");
        assert!(mail.contains("<transcript>") && !mail.contains("SECRET"), "{mail}");
        // Without a recording, there is nothing but the notes.
        conn.execute("UPDATE meetings SET from_notes = 1 WHERE id = 'm1'", []).unwrap();
        let mail = run(&mut conn, 4, "Mail?");
        assert!(mail.contains("<notes>\nSECRET note\n</notes>") && mail.matches("SECRET").count() == 1, "{mail}");
    }

    #[test]
    fn a_chat_before_an_event_only_reaches_its_earlier_meetings() {
        let scope = Scope::Meeting("event-e1".into());
        let args = |event: Option<&Upcoming>| {
            tools("/data".as_ref(), 1, &scope, event).unwrap().0["mcpServers"]["meety"]["args"].clone()
        };
        assert_eq!(args(None), json!(["mcp", "--meetings", "none"]), "never all of them");
        let mut event = crate::today::tests::upcoming("e1", "");
        event.meetings = vec!["m1".into(), "m2".into()];
        assert_eq!(args(Some(&event)), json!(["mcp", "--meetings", "m1", "m2"]));
    }

    #[test]
    fn only_existing_references_become_links() {
        let (_, mut conn, _) = setup("chat-links");
        db::rename_meeting(&mut conn, "m1", "Beds [new] and *plans* for the coming garden season").unwrap();
        let ms = db::transcript(&conn, "m1").unwrap().lines[0].start_ms;
        let (at, seen) = (format!("{:02}:{:02}", ms / 60_000, ms / 1000 % 60), clock(ms));
        let title = r"Beds \[new\] and \*plans\* for t…";

        let mut all = Links::new(&conn, NOWHERE.as_ref(), &Scope::All);
        let mut check = |text: String, want: String| assert_eq!(bare(&all.resolve(&text, true)), want, "{text}");
        let link = format!("[{title} · {seen}](<meety:m1/0>)");
        check(format!("Yes [m1@{at}]."), format!("Yes. {link}"));
        check(format!("Yes [m1@{at}, m1@{at}; m1]."), format!("Yes. {link} [{title}](<meety:m1/>)"));
        let again = format!("[{seen}](<meety:m1/0>)");
        check(format!(" [m1@{at}] [m1@{at}], but [m1@{at}]"), format!(", {link} {again} but {again}"));
        // The name comes back with every section, but not with every item of a list.
        let list = |mark: &str, again: &str| {
            format!("See {mark}\n\n- a {again}\n\n- b {again}\n1. c {again}\n\n**Costs** {mark}\n# D\nd {mark}")
        };
        let mark = format!("[m1@{at}]");
        check(list(&mark, &mark), list(&link, &again));
        let other = format!("[Meeting — 10\\:01 · {seen}](<meety:m2/0>)");
        check(format!("{mark} and [m2@{at}] and {mark}"), format!("{link} and {other} and {link}"));
        for invented in ["m1@59:59", "m9@00:00", "00:00", "1766412345678-99999", "m9@00:00, m1@59:59"] {
            check(format!("Yes [{invented}]."), "Yes.".into());
        }
        for text in ["an [aside]", "- [ ] todo", "[a@b.example]", "[Note: later]", "open ["] {
            check(text.into(), text.into());
        }
        // No links of its own, however they are written.
        check("[x](meety:m9/1) ![i](http://a.example)".into(), "[x]\\(meety:m9/1) ![i]\\(http://a.example)".into());
        check("[x]: http://a.example".into(), "[x]\\: http://a.example".into());
        check("<http://a.example>".into(), "\\<http://a.example>".into());

        let mut one = Links::new(&conn, NOWHERE.as_ref(), &Scope::Meeting("m1".into()));
        assert_eq!(
            bare(&one.resolve(&format!("Yes [{at}] [58:00] [m2]."), true)),
            format!("Yes [{seen}](<meety:m1/0>) [m2].")
        );
        // While writing, there are never halves.
        for end in ["[", "[0", "[00:0"] {
            assert_eq!(one.resolve(&format!("Yes {end}"), false), "Yes ");
        }
    }

    /// The form is `[ID@12:34]`, but the AI may write it in another way. What it cites stays out of sight as an id.
    #[test]
    fn nobody_ever_sees_a_reference_as_it_is_written() {
        let (_, mut conn, _) = setup("chat-raw");
        let (id, gone) = ("1766412345678-99999", "1766000000000-12345");
        let mut meeting = db::tests::meeting(id, 1_767_230_000_000);
        (meeting.title, meeting.default_title) = ("Weekly".into(), false);
        db::save(&mut conn, &meeting).unwrap();
        let ms = db::transcript(&conn, id).unwrap().lines[0].start_ms;
        let (at, link) = (clock(ms), format!("[Weekly · {}](<meety:{id}/0>)", clock(ms)));
        let mut all = Links::new(&conn, NOWHERE.as_ref(), &Scope::All);
        for (text, want) in [
            ("Yes [ID AT].", "Yes. LINK"),
            ("Yes [ID, AT].", "Yes. LINK"),
            ("Yes [ID @ AT].", "Yes. LINK"),
            ("Yes [ID@AT - 58:00].", "Yes. LINK"),
            ("Yes [ID@AT and ID@AT].", "Yes. LINK"),
            ("Yes [Weekly, ID@AT].", "Yes. LINK"),
            ("Yes [ID@AT, roughly].", "Yes. (roughly) LINK"),
            ("Yes [GONE@AT, ID@AT].", "Yes. LINK"),
            ("Yes [ID@AT; GONE AT].", "Yes. LINK"),
            ("Yes (ID@AT).", "Yes (LINK)."),
            ("Yes ID@AT.", "Yes. LINK"),
            ("Yes `[ID@AT]`.", "Yes. LINK"),
            ("Yes `ID@AT`.", "Yes. LINK"),
            ("Yes [ID@AT", "Yes LINK"),
            ("Yes [ID@AT\nNo", "Yes LINK\nNo"),
            // Invented.
            ("Yes [GONE AT].", "Yes."),
            ("Yes [o9 AT].", "Yes."),
            ("Yes [GONE@99].", "Yes."),
            ("Yes (GONE@AT).", "Yes."),
            ("Yes GONE@AT.", "Yes."),
            ("Yes [GONE@AT", "Yes"),
            // Not meant as one.
            ("On [2026-12-22 10:30] or [Room 3 10:30]", "On [2026-12-22 10:30] or [Room 3 10:30]"),
            ("[Note: 10:30] and [see below]", "[Note: 10:30] and [see below]"),
            ("someone.with.numbers12345@a.example", "someone.with.numbers12345@a.example"),
            ("[someonewithnumbers12345@a.example]", "[someonewithnumbers12345@a.example]"),
            ("Order 1766412345678-99999 is late", "Order 1766412345678-99999 is late"),
        ] {
            let put = |s: &str| s.replace("GONE", gone).replace("ID", id).replace("AT", &at);
            assert_eq!(bare(&all.resolve(&put(text), true)), put(&want.replace("LINK", &link)), "{text}");
        }

        // Whatever has arrived so far, there is no id and no half of one, and what was shown stays.
        for scope in [Scope::All, Scope::Meeting(id.into())] {
            let mut links = Links::new(&conn, NOWHERE.as_ref(), &scope);
            let text = format!("A [{id}@{at}]. B [{gone}@{at}, {id} {at}] C {id}@{at}, D ({gone}@{at}) E.");
            for end in 0..=text.len() {
                let shown = bare(&links.resolve(&text[..end], false));
                let seen = shown.replace(&format!("(<meety:{id}/0>)"), "");
                assert!(!seen.contains("1766") && !seen.contains('@'), "{shown}");
            }
        }
        let mut one = Links::new(&conn, NOWHERE.as_ref(), &Scope::Meeting(id.into()));
        let mut shown = |text: String| bare(&one.resolve(&text, true));
        let own = format!("Yes [{at}](<meety:{id}/0>)");
        for text in [format!("[{id} {at}]"), format!("[{gone} {at}]"), format!("{id}@{at}"), format!("[{at}–58:00]")]
        {
            assert_eq!(shown(format!("Yes {text}")), own, "{text}");
        }
        assert_eq!(shown(format!("Yes [{gone}] [{gone}@58:59]")), "Yes");
        assert_eq!(shown(format!("Yes [about {at}]")), format!("Yes [about {at}]"));
    }

    #[test]
    fn references_to_deleted_meetings_lead_nowhere() {
        let (dir, mut conn, _) = setup("chat-geloescht");
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            assert!(!r.input.contains("m1@"), "the AI does not see it again: {}", r.input);
            Ok("Yes [m1@00:00, m1@00:00] [m1@00:00]. No [m2@00:00].".into())
        };
        save_question(&mut conn, 1, &Scope::All, &new_turn(1, "Agreed?")).unwrap();
        save_question(&mut conn, 2, &Scope::Meeting("m1".into()), &new_turn(2, "Agreed?")).unwrap();
        let run = |conn: &Connection, chat, turn| {
            answer(conn, (&dir, NOWHERE.as_ref()), (chat, turn), &ask, &AtomicBool::new(false), |_, _| {})
        };
        run(&conn, 1, 1).unwrap();
        let shown = |conn: &Connection| match &load(conn, NOWHERE.as_ref(), 1).unwrap().1[0].reply {
            Reply::Answer(a) => a.to_string(),
            r => format!("{r:?}"),
        };
        let before = shown(&conn);
        assert!(before.contains("<meety:m1/0>"));

        trash::delete(&mut conn, &["m1".into()], 1).unwrap();
        let after = shown(&conn);
        assert!(after.starts_with("Yes *(deleted meeting)*. No. [") && !after.contains("meety:m1"), "{after}");
        assert!(after.contains("<meety:m2/0>"));
        trash::restore(&mut conn, 1).unwrap();
        assert_eq!(shown(&conn), before);
        trash::delete(&mut conn, &["m1".into()], 2).unwrap();
        trash::purge(&mut conn, None).unwrap();
        assert_eq!(shown(&conn), after);
        save_question(&mut conn, 1, &Scope::All, &new_turn(3, "And now?")).unwrap();
        run(&conn, 1, 3).unwrap();

        // An answer about the meeting itself that comes too late finds nothing to write to.
        let _ = run(&conn, 2, 2);
        let left: i64 = conn.query_row("SELECT count(*) FROM turns WHERE chat_id = 2", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn lines_of_an_answer_stay_lines() {
        for (text, want) in [
            ("Best regards\nFelicity", "Best regards  \nFelicity"),
            ("- a\n  b\n- c", "- a  \n  b\n- c"),
            ("One.\n\nTwo.  \nThree", "One.\n\nTwo.  \nThree"),
            ("| A |\n|---|\n| b |\n\n```\nx\ny\n```", "| A |\n|---|\n| b |\n\n```\nx\ny\n```"),
        ] {
            assert_eq!(with_breaks(text), want);
            assert_eq!(with_breaks(want), want, "only once");
        }
    }

    #[test]
    fn answers_do_not_keep_what_was_deleted_meanwhile() {
        let (dir, mut conn, folder) = setup("chat-meanwhile");
        type Change = fn(&mut Connection);
        let nothing: Change = |_| {};
        let delete: Change = |c| trash::delete(c, &["m1".into()], 1).unwrap();
        let undone: Change = |c| {
            trash::delete(c, &["m1".into()], 1).unwrap();
            trash::restore(c, 1).unwrap();
        };
        let remove: Change = |c| trash::remove_lines(c, "m1", 1, &[0], 2).unwrap();
        let mut turn = 0;
        for (change, kept) in [(nothing, true), (undone, true), (remove, false), (delete, false)] {
            for scope in [Scope::All, Scope::Folder(Some(folder)), Scope::Meeting("m2".into())] {
                let kept = kept || matches!(scope, Scope::Meeting(_));
                turn += 1;
                save_question(&mut conn, turn, &scope, &new_turn(turn, "What did they say?")).unwrap();
                let path = dir.clone();
                let ask = move |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                    change(&mut db::open(&path).unwrap());
                    Ok("The secret.".into())
                };
                let reply =
                    answer(&conn, (&dir, NOWHERE.as_ref()), (turn, turn), &ask, &AtomicBool::new(false), |_, _| {});
                let saved: Option<String> =
                    conn.query_row("SELECT answer FROM turns WHERE id = ?1", [turn], |r| r.get(0)).unwrap();
                assert_eq!((matches!(reply.unwrap(), Reply::Answer(_)), saved.is_some()), (kept, kept), "turn {turn}");
                // For the next one.
                trash::restore(&mut conn, 1).unwrap();
                trash::restore_lines(&mut conn, 2).unwrap();
            }
        }
    }

    #[test]
    fn references_are_outdated_once_the_transcript_was_replaced() {
        let (dir, mut conn, _) = setup("chat-version");
        let seg = |ms, text: &str| db::NewSegment {
            source: "system",
            speaker: None,
            start_ms: ms,
            end_ms: ms + 1,
            text: text.into(),
        };
        let mut meeting = db::tests::meeting("v", 1);
        meeting.segments = vec![seg(5_000, "The offer is 40,000 euros.")];
        db::save(&mut conn, &meeting).unwrap();
        let shown = |conn: &Connection, turn: usize| match &load(conn, NOWHERE.as_ref(), 1).unwrap().1[turn].reply {
            Reply::Answer(a) => bare(a),
            r => format!("{r:?}"),
        };
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            assert!(r.input.contains("Also this") || !r.input.contains("<history>") || r.input.contains("Is [00:05]."));
            Ok("Is [00:05].".into())
        };
        let run = |conn: &mut Connection, turn, question: &str| {
            save_question(conn, 1, &Scope::Meeting("v".into()), &new_turn(turn, question)).unwrap();
            answer(conn, (&dir, NOWHERE.as_ref()), (1, turn), &ask, &AtomicBool::new(false), |_, _| {}).unwrap()
        };
        run(&mut conn, 1, "How much?");
        // As from before versions were recorded.
        run(&mut conn, 2, "And again?");
        conn.execute("UPDATE turns SET versions = NULL WHERE id = 2", []).unwrap();
        assert_eq!(
            (shown(&conn, 0), shown(&conn, 1)),
            ("Is. [0:05](<meety:v/0>)".into(), "Is. [0:05](<meety:v/0>)".into())
        );

        meeting.segments = vec![seg(5_000, "Good morning everybody."), seg(9_000, "The offer is 40,000 euros.")];
        db::save(&mut conn, &meeting).unwrap();
        for turn in 0..2 {
            assert_eq!(shown(&conn, turn), "Is. [0:05 · older transcript](<meety:v/old-5>)");
        }
        // The AI does not get to see the old times again, but a new answer may use the new ones.
        save_question(&mut conn, 1, &Scope::Meeting("v".into()), &new_turn(3, "Also this?")).unwrap();
        let (_, input, _) =
            input(&conn, NOWHERE.as_ref(), 1, 3, &Scope::Meeting("v".into()), None, &HashSet::new()).unwrap();
        assert!(input.contains("Answer: Is.\n") && !input.contains("Is [00:05]"), "{input}");
        assert_eq!(
            run(&mut conn, 3, "Also this?"),
            Reply::Answer(format!("Is. {}", copy::mark("0:05", "meety:v/0")).into())
        );

        // Replaced while the AI is answering: what it read is no longer there.
        let replaced = std::sync::Mutex::new((db::open(&dir).unwrap(), meeting));
        let ask = move |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            let (conn, meeting) = &mut *replaced.lock().unwrap();
            meeting.segments.remove(0);
            db::save(conn, meeting).unwrap();
            Ok("Is [00:09].".into())
        };
        save_question(&mut conn, 1, &Scope::Meeting("v".into()), &new_turn(4, "Now?")).unwrap();
        let reply = answer(&conn, (&dir, NOWHERE.as_ref()), (1, 4), &ask, &AtomicBool::new(false), |_, _| {}).unwrap();
        assert_eq!(
            reply,
            Reply::Answer(format!("Is. {}", copy::mark("0:09 · older transcript", "meety:v/old-9")).into())
        );
    }

    #[test]
    fn a_follow_up_gets_the_chat_so_far_and_the_own_template() {
        let (dir, mut conn, folder) = setup("chat-verlauf");
        db::set_setting(&conn, Prompt::AllMeetingsChat.key(), Some("Talk like a gardener.")).unwrap();
        filing::set_field(&conn, folder, filing::Field::Context, Some("Ms Mayr grows beans")).unwrap();
        let asked = Mutex::new(Vec::new());
        let ask = move |r: &Checked, _: &AtomicBool, on: &mut dyn FnMut(ai::Event)| {
            on(ai::Event::Delta("Let me look".into()));
            on(ai::Event::Tool("mcp__meety__get_summary".into()));
            asked.lock().unwrap().push((
                r.system.to_owned(),
                r.input.to_owned(),
                r.mcp.as_ref().map(|m| m.config.unwrap_or_default().to_owned()),
            ));
            Ok(serde_json::to_string(&*asked.lock().unwrap()).unwrap())
        };
        let mut run = |chat, turn, scope: &Scope, question| {
            save_question(&mut conn, chat, scope, &new_turn(turn, question)).unwrap();
            let mut seen = Vec::new();
            let reply = answer(&conn, (&dir, NOWHERE.as_ref()), (chat, turn), &ask, &AtomicBool::new(false), |t, s| {
                seen.push((t, s))
            });
            assert_eq!(seen, [(None, "Reading summaries…")]);
            assert!(matches!(reply.unwrap(), Reply::Answer(_)));
            let sql = "SELECT answer FROM turns WHERE id = ?1";
            let all: String = conn.query_row(sql, [turn], |r| r.get(0)).unwrap();
            serde_json::from_str::<Vec<(String, String, Option<String>)>>(&all).unwrap().pop().unwrap()
        };
        let garden = Scope::Folder(Some(folder));
        let (system, input, config) = run(1, 1, &garden, "What about the beds?");
        assert!(system.starts_with("<folder>\nName of the folder: Garden\nMs Mayr grows beans"));
        assert!(system.contains("Talk like a gardener.") && !input.contains("<history>"));
        assert!(
            input.contains("only about the folder: Garden") && input.ends_with("What about the beds?\n</question>\n")
        );
        let config: serde_json::Value = serde_json::from_str(&config.unwrap()).unwrap();
        assert_eq!(config["mcpServers"]["meety"]["args"], json!(["mcp", "--folder", folder.to_string()]));
        let (_, input, _) = run(1, 2, &garden, "And who?");
        assert!(input.contains("<history>\nQuestion: What about the beds?\nAnswer: "), "{input}");

        assert!(!run(2, 4, &Scope::All, "And everywhere?").0.contains("Ms Mayr"), "that holds for one folder only");

        let (system, input, config) = run(3, 3, &Scope::Meeting("m1".into()), "How much?");
        assert!(system.contains("Ms Mayr"), "the meeting is in the folder");
        assert!(!system.contains("gardener") && config.is_none(), "no tools, the transcript is all it needs");
        assert!(input.contains("<transcript>\n[00:00] ") && !input.contains("<history>"), "{input}");
    }

    #[test]
    fn a_deleted_folder_never_widens_its_chat() {
        let (dir, mut conn, folder) = setup("chat-ordner");
        let garden = Scope::Folder(Some(folder));
        save_question(&mut conn, 1, &garden, &new_turn(1, "Beds?")).unwrap();
        let undo = filing::delete_folder(&mut conn, folder).unwrap();
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| panic!("must not ask");
        let run = |conn: &Connection| {
            answer(conn, (&dir, NOWHERE.as_ref()), (1, 1), &ask, &AtomicBool::new(false), |_, _| {})
        };
        assert!(run(&conn).unwrap_err().to_string().contains("no longer exists"));
        filing::undo(&mut conn, &undo).unwrap();
        assert_eq!(load(&conn, NOWHERE.as_ref(), 1).unwrap().0, garden, "undo brings the folder back to its chat");
        filing::delete_folder(&mut conn, folder).unwrap();
        assert_ne!(filing::create_folder(&conn, "Other").unwrap(), folder, "never the same id again");
        assert!(run(&conn).is_err());
    }

    #[test]
    fn chats_can_be_reopened_deleted_and_brought_back() {
        let (_, mut conn, _) = setup("chat-liste");
        save_question(&mut conn, 1, &Scope::All, &new_turn(1, "First?")).unwrap();
        save_question(&mut conn, 2, &Scope::Meeting("m2".into()), &new_turn(2, "Second?")).unwrap();
        save_question(&mut conn, 1, &Scope::All, &new_turn(3, "Third?")).unwrap();
        conn.execute("UPDATE turns SET error = 'No network' WHERE id = 3", []).unwrap();
        let ids = |conn: &Connection| list(conn).unwrap().iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(ids(&conn), [1, 2]);
        let (scope, turns) = load(&conn, NOWHERE.as_ref(), 1).unwrap();
        assert_eq!((scope, turns.len(), &turns[1].reply), (Scope::All, 2, &Reply::Failed("No network".into())));
        save_question(&mut conn, 1, &Scope::All, &new_turn(3, "Third?")).unwrap();
        assert_eq!(load(&conn, NOWHERE.as_ref(), 1).unwrap().1[1].reply, Reply::None, "asked again");
        set_deleted(&conn, 1, true).unwrap();
        assert_eq!(ids(&conn), [2]);
        set_deleted(&conn, 1, false).unwrap();
        purge(&conn).unwrap();
        assert_eq!(ids(&conn), [1, 2]);
        set_deleted(&conn, 1, true).unwrap();
        purge(&conn).unwrap();
        assert!(load(&conn, NOWHERE.as_ref(), 1).is_err());
    }

    #[test]
    fn very_long_transcripts_lose_their_middle() {
        let lines: Vec<String> = (0..TRANSCRIPT_CHARS / 50).map(|i| format!("{i:0>99}")).collect();
        let text = shortened(&lines);
        assert!(text.chars().count() <= TRANSCRIPT_CHARS + 200 && text.contains("is missing here"));
        assert!(text.starts_with(&lines[0]) && text.ends_with(&lines[lines.len() - 1]));
        assert_eq!(shortened(&lines[..2]), lines[..2].join("\n"));
    }

    fn press(rt: &mut Runtime<State>, key: Key) {
        rt.key(KeyEvent { key, mods: Mods::default() });
        rt.frame(1.0 / 60.0);
    }

    fn type_question(rt: &mut Runtime<State>, question: &str) {
        press(rt, Key::Command('j'));
        press(rt, Key::Text(question.into()));
        press(rt, Key::Enter);
    }

    fn reply(s: &State) -> &Reply {
        s.talk().and_then(|t| t.last()).map_or(&Reply::None, |t| &t.reply)
    }

    #[test]
    fn a_reference_leads_to_the_transcript_and_back() {
        let (mut rt, _dir, _say) = with_ai("chat-wege");
        type_question(&mut rt, "How much?");
        wait(&mut rt, |s| matches!(reply(s), Reply::Answer(_)));
        let Reply::Answer(text) = reply(&rt.state).clone() else { unreachable!() };
        let url = text.split(['<', '>']).nth(1).unwrap().to_owned();
        assert_eq!(url, "meety:m1/0");
        rt.update(|s, tx| s.open_reference(&url, tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.marked.is_some_and(|(seq, _)| seq == 0)));
        press(&mut rt, Key::Escape);
        assert!(rt.state.open.is_none() && rt.state.talk().is_some(), "back in the chat");

        // The same within a meeting: next to the floating chat there is room for the transcript.
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        rt.update(|s, _| s.transcript_open = false);
        type_question(&mut rt, "And here?");
        wait(&mut rt, |s| matches!(reply(s), Reply::Answer(_)));
        rt.update(|s, tx| s.open_reference(&url, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.transcript_open && rt.state.floating_talk().is_some());
        // From a large one it leads back to the meeting, with both.
        rt.update(|s, _| s.transcript_open = false);
        rt.update(|s, tx| s.resize_talk(tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("summary").is_none() && rt.state.full_talk().is_some());
        rt.update(|s, tx| s.open_reference(&url, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.transcript_open && rt.state.floating_talk().is_some_and(|t| t.turns.len() == 1));
        rt.update(|s, tx| s.resize_talk(tx));
        press(&mut rt, Key::Escape);
        assert!(rt.state.open.is_some() && rt.state.talk().is_none(), "back in the meeting");
        press(&mut rt, Key::Escape);
        assert!(rt.state.open.is_none());
        assert_eq!(rt.state.chats().map(|c| c.question.as_str()).collect::<Vec<_>>(), ["How much?"]);
    }

    #[test]
    fn fast_typing_loses_nothing_when_a_question_is_sent() {
        let (mut rt, _dir, _say) = with_ai("chat-tempo");
        let key = |rt: &mut Runtime<State>, key: Key| rt.key(KeyEvent { key, mods: Mods::default() });
        press(&mut rt, Key::Command('j'));
        // All within one frame, also what is typed on while the chat opens.
        for (question, next) in [("What is open?", "And "), ("then?", "more")] {
            question.chars().for_each(|c| key(&mut rt, Key::Text(c.into())));
            key(&mut rt, Key::Enter);
            next.chars().for_each(|c| key(&mut rt, Key::Text(c.into())));
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.chat.draft.text, next);
            wait(&mut rt, |s| matches!(reply(s), Reply::Answer(_)));
            assert_eq!(rt.state.chat.draft.text, next);
        }
        let asked: Vec<_> = rt.state.talk().unwrap().turns.iter().map(|t| t.question.as_str()).collect();
        assert_eq!(asked, ["What is open?", "And then?"]);
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.chat.draft.text, "", "nothing stays behind");
    }

    #[test]
    fn a_long_question_wraps_beside_the_cross() {
        let (mut rt, _dir, _say) = with_ai("chat-long");
        let question = format!("Please wait {}{}", "for all of the others ".repeat(12), "Donaudampf".repeat(20));
        type_question(&mut rt, &question);
        let shown = format!("question-{}", rt.state.talk().unwrap().turns[0].id);
        for size in [(1080.0, 720.0), (720.0, 560.0), (480.0, 400.0)] {
            rt.set_viewport(size, 1.0);
            (0..10).for_each(|_| _ = rt.frame(1.0 / 60.0));
            let of = |rt: &mut Runtime<State>, key: String| {
                let (tell, told) = std::sync::mpsc::channel();
                rt.update(move |_, tx| tx.read_layout(key, move |_: &mut State, at, _| tell.send(at).unwrap()));
                (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
                told.recv().unwrap()
            };
            let asked = of(&mut rt, shown.clone()).unwrap();
            assert!(asked[3] > 60.0, "one line only at {size:?}: {asked:?}");
            assert!(asked[0] + asked[2] <= size.0, "{asked:?} at {size:?}");
            if let Some(cross) = of(&mut rt, "close-chat".into()) {
                assert!(asked[0] + asked[2] <= cross[0], "{asked:?} under {cross:?} at {size:?}");
            }
        }
    }

    #[test]
    fn a_floating_chat_leaves_the_page_usable() {
        let (mut rt, _dir, _say) = with_ai("chat-panel");
        type_question(&mut rt, "Please wait");
        assert!(rt.state.floating_talk().is_some() && rt.find("chat-panel").is_some() && rt.find("m1").is_some());
        // Large and back: what is being written stays, and the answer goes on.
        press(&mut rt, Key::Command('j'));
        press(&mut rt, Key::Text("And".into()));
        let resize = KeyEvent { key: Key::Command('j'), mods: Mods { cmd: true, shift: true, ..Default::default() } };
        rt.key(resize.clone());
        rt.frame(1.0 / 60.0);
        assert!(rt.state.full_talk().is_some() && rt.find("chat-panel").is_none() && rt.find("m1").is_none());
        press(&mut rt, Key::Text(" then".into()));
        rt.key(resize);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.floating_talk().is_some() && rt.state.waiting().is_some());
        press(&mut rt, Key::Text("?".into()));
        assert_eq!(rt.state.chat.draft.text, "And then?");

        // Esc hides it, together with its question; ⌘J brings both back.
        press(&mut rt, Key::Escape);
        assert!(rt.state.talk().is_none() && rt.state.waiting().is_some());
        press(&mut rt, Key::Command('j'));
        assert!(rt.state.floating_talk().is_some_and(|t| t.turns.len() == 1));
        assert_eq!(rt.state.chat.draft.text, "And then?");

        // A click into the page does not close it, but leaving the page does.
        rt.update(|_, tx| tx.blur());
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        rt.update(|s, tx| s.back(tx));
        assert!(rt.state.talk().is_none());
        // The writer may take a moment.
        wait(&mut rt, |s| s.chats().count() == 1);

        // Where only a few lines would fit, a chat starts out large.
        rt.set_viewport((720.0, 480.0), 1.0);
        rt.frame(1.0 / 60.0);
        type_question(&mut rt, "Please wait again");
        assert!(rt.state.full_talk().is_some());
        press(&mut rt, Key::Escape);
        press(&mut rt, Key::Command('j'));
        assert!(rt.state.full_talk().is_some_and(|t| t.turns.len() == 1));
        // Its thread may still have to open the database, which would bring back the folder of this test.
        rt.state.chat.runs.values().for_each(|r| r.cancel.store(true, Ordering::Relaxed));
        wait(&mut rt, |s| s.chat.runs.is_empty());
    }

    #[test]
    fn of_many_earlier_chats_the_search_finds_those_not_shown() {
        let (mut rt, _dir, _say) = with_ai("chat-many");
        let chat = |id| Chat { id, scope: Scope::All, question: format!("Question no. {id}."), day: "Today".into() };
        rt.update(|s, tx| {
            s.chat.list = (1..=150).map(chat).collect();
            s.pick(Pick::Chats, vec![String::new()], None, tx);
        });
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        assert!(rt.find("pick-100").is_some() && rt.find("pick-101").is_none());
        press(&mut rt, Key::Text("no. 150.".into()));
        assert!(rt.find("pick-150").is_some() && rt.find("pick-100").is_none());
    }

    /// Asked during the recording, read after it.
    #[test]
    fn answers_from_the_recording_are_checked_against_the_final_transcript() {
        let (dir, mut conn, _) = setup("chat-aufnahme");
        let hex_dir = dir.join("hex");
        std::fs::create_dir_all(hex_dir.join("r1")).unwrap();
        let line = |start: i64, text: &str| {
            format!("{{\"source\":\"system\",\"start_ms\":{start},\"end_ms\":{start},\"text\":\"{text}\"}}\n")
        };
        let (budget, others) = ("The budget is 500 euros for now.", "Nobody ever says this again.");
        let lines = line(2_000, "Satz") + &line(9_000, budget) + &line(11_000, others);
        std::fs::write(hex_dir.join("r1/transcript.rolling.ndjson"), lines).unwrap();
        live::save_notes(&conn, "r1", "<p>max 42k</p>").unwrap();
        let scope = Scope::Meeting("r1".into());
        let question = Turn { as_of: Some(12_000), ..new_turn(1, "Now?") };
        save_question(&mut conn, 1, &scope, &question).unwrap();
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            assert!(r.input.contains("still going on, 0:12 so far") && r.input.contains("max 42k"), "{}", r.input);
            Ok("One [00:02], two [00:09], three [00:11], none [00:30].".into())
        };
        let answer = answer(&conn, (&dir, &hex_dir), (1, 1), &ask, &AtomicBool::new(false), |_, _| {}).unwrap();
        let Reply::Answer(text) = answer else { panic!("{answer:?}") };
        assert!(text.contains("r1/at-2>") && text.contains("r1/at-9>") && !text.contains("0:30"), "{text}");

        let mut meeting = db::tests::meeting("r1", 5);
        let first = |text: &str, start_ms| {
            let first = &db::tests::meeting("r1", 5).segments[0];
            db::NewSegment { source: first.source, speaker: None, start_ms, end_ms: start_ms, text: text.into() }
        };
        // Divided anew at the end, with another number not far away.
        let other = budget.replace("500", "600");
        meeting.segments =
            vec![first("Satz.", 2_400), first(&other, 10_000), first("So the budget is 500 euros for now.", 14_000)];
        db::save(&mut conn, &meeting).unwrap();
        let shown = |conn: &Connection| {
            let (_, turns) = load(conn, &hex_dir, 1).unwrap();
            assert_eq!(turns[0].as_of, Some(12_000));
            let Reply::Answer(text) = &turns[0].reply else { panic!() };
            text.to_string()
        };
        let text = shown(&conn);
        assert!(text.contains("r1/0>") && text.contains("0:14") && text.contains("r1/2>"), "{text}");
        assert!(text.contains("0:11 · older transcript") && text.contains("r1/old-11>"), "{text}");
        assert!(!text.contains("0:30"), "invented, then as now: {text}");
        // Another transcript after that: nothing is certain anymore.
        meeting.segments[0].text = "Something else.".into();
        db::save(&mut conn, &meeting).unwrap();
        assert!(shown(&conn).contains("r1/old-2>"));
    }

    /// How an answer from the recording, `live` its transcript then, reads once `last` is the final one.
    fn after_recording(name: &str, live: &[(i64, &str)], answer: &str, last: &[(i64, &str)]) -> String {
        let (dir, mut conn, _) = setup(name);
        let hex_dir = dir.join("hex");
        std::fs::create_dir_all(hex_dir.join("r1")).unwrap();
        let line = |(at, text): &(i64, &str)| {
            format!("{{\"source\":\"system\",\"start_ms\":{at},\"end_ms\":{at},\"text\":\"{text}\"}}\n")
        };
        std::fs::write(hex_dir.join("r1/transcript.rolling.ndjson"), live.iter().map(line).collect::<String>())
            .unwrap();
        live::save_notes(&conn, "r1", "<p>x</p>").unwrap();
        let question = Turn { as_of: Some(200_000), ..new_turn(1, "Now?") };
        save_question(&mut conn, 1, &Scope::Meeting("r1".into()), &question).unwrap();
        let words = answer.to_owned();
        let ask = move |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Ok(words.clone());
        super::answer(&conn, (&dir, &hex_dir), (1, 1), &ask, &AtomicBool::new(false), |_, _| {}).unwrap();
        let mut meeting = db::tests::meeting("r1", 5);
        let source = meeting.segments[0].source;
        let line = |&(at, text): &(i64, &str)| db::NewSegment {
            source,
            speaker: None,
            start_ms: at,
            end_ms: at,
            text: text.into(),
        };
        meeting.segments = last.iter().map(line).collect();
        db::save(&mut conn, &meeting).unwrap();
        let (_, turns) = load(&conn, &hex_dir, 1).unwrap();
        let Reply::Answer(text) = &turns[0].reply else { panic!() };
        text.to_string()
    }

    #[test]
    fn a_reference_from_the_recording_never_leads_to_another_line() {
        let budget = "The budget is 500 euros for now.";
        let shown = |name, last: &[(i64, &str)]| after_recording(name, &[(10_000, budget)], "It is 500 [00:10].", last);
        // The line moved by a second, and another one starts where it was, or both within the same one.
        for (name, at) in [("ref-second", 9_400), ("ref-both", 10_900)] {
            let mut last = [(at, budget), (10_800, "Nice weather today.")];
            last.sort();
            let seq = last.iter().position(|l| l.1 == budget).unwrap();
            let text = shown(name, &last);
            assert!(text.contains(&format!("r1/{seq}>")), "{text}");
        }
        assert!(shown("ref-gone", &[(10_800, "Nice weather today.")]).contains("r1/old-10>"));
        // A little better in the end, or in one with what followed: still the same.
        for (name, last) in [
            ("ref-better", "So the budget is 500 Euro for now."),
            (
                "ref-longer",
                "The budget is 500 euros for now. Everybody was fine with that, and we go on with the garden.",
            ),
        ] {
            assert!(shown(name, &[(10_200, last)]).contains("r1/0>"), "{last}");
        }
    }

    #[test]
    fn references_from_the_recording_outlive_it() {
        let (name, budget) = ("ref-outlive", "The budget is 500 euros for now.");
        let shown = |conn: &Connection, hex_dir: &Path| {
            let (_, turns) = load(conn, hex_dir, 1).unwrap();
            let Reply::Answer(text) = &turns[0].reply else { panic!() };
            text.to_string()
        };
        let (dir, mut conn, _) = setup(name);
        let hex_dir = dir.join("hex");
        let folder = hex_dir.join("r1");
        std::fs::create_dir_all(&folder).unwrap();
        let line = |at: i64, text: &str| {
            format!("{{\"source\":\"system\",\"start_ms\":{at},\"end_ms\":{at},\"text\":\"{text}\"}}\n")
        };
        let live = line(10_000, budget) + &line(20_000, "See you on Monday.");
        std::fs::write(folder.join("transcript.rolling.ndjson"), live).unwrap();
        live::save_notes(&conn, "r1", "<p>x</p>").unwrap();
        let question = Turn { as_of: Some(200_000), ..new_turn(1, "Now?") };
        save_question(&mut conn, 1, &Scope::Meeting("r1".into()), &question).unwrap();
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Ok("500 [00:10], bye [00:20].".into());
        super::answer(&conn, (&dir, &hex_dir), (1, 1), &ask, &AtomicBool::new(false), |_, _| {}).unwrap();

        // Hex finishes the recording and lets go of it before the chat is opened again. The line is the second one
        // in its second now, and the other reference has no line anymore.
        let last = line(10_100, "Nice weather today.") + &line(10_900, budget);
        std::fs::write(folder.join("transcript.ndjson"), last).unwrap();
        let manifest = r#"{"status":"complete","title":"T","created_at_ms":5,"duration_ms":30000}"#;
        std::fs::write(folder.join("manifest.json"), manifest).unwrap();
        let report = crate::hex::scan(&hex_dir, &mut conn);
        assert!(report.changed && report.problems.is_empty(), "{report:?}");
        std::fs::remove_dir_all(&folder).unwrap();
        let text = shown(&conn, &hex_dir);
        assert!(text.contains("r1/1>") && text.contains("r1/old-20>") && !text.contains("r1/0>"), "{text}");
        let kept: String = conn.query_row("SELECT versions FROM turns", [], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&kept).unwrap(), json!({ "r1": 0, "r1@10": 1 }));

        // Without the passage it leads nowhere, and with it back to the same line.
        trash::remove_lines(&mut conn, "r1", 1, &[1], 7).unwrap();
        assert!(shown(&conn, &hex_dir).contains("r1/old-10>"));
        trash::restore_lines(&mut conn, 7).unwrap();
        assert_eq!(shown(&conn, &hex_dir), text);

        // Another transcript counts its lines anew.
        conn.execute("UPDATE meetings SET transcript_version = 2", []).unwrap();
        let text = shown(&conn, &hex_dir);
        assert!(text.contains("r1/old-10>") && !text.contains("r1/1>"), "{text}");
    }

    #[test]
    fn a_phrase_said_again_and_again_is_only_found_where_it_is_certain() {
        let (yes, price) = ("Yes, exactly.", "And that is the price we agreed on last week? Yes, exactly.");
        let shown =
            |name, live: &[(i64, &str)], last: &[(i64, &str)]| after_recording(name, live, "Agreed [00:10].", last);
        let (once, twice) = ([(10_000, yes)], [(10_000, yes), (30_000, yes)]);
        // Now part of a longer line, there twice, or once but said twice.
        for (name, live, last) in [
            ("again-longer", &once[..], [(9_000, price), (31_000, yes)]),
            ("again-twice", &once, [(9_000, yes), (31_000, yes)]),
            ("again-lost", &twice, [(9_000, "Hm."), (31_000, yes)]),
        ] {
            assert!(shown(name, live, &last).contains("r1/old-10>"), "{name}");
        }
        assert!(shown("again-once", &once, &[(9_000, yes), (31_000, "Good.")]).contains("r1/0>"));
        assert!(shown("again-there", &twice, &[(10_300, yes), (31_000, yes)]).contains("r1/0>"), "the very second");
    }

    #[test]
    fn next_to_a_right_reference_an_invented_one_goes_as_well() {
        let answer = "a [00:10] b [] c [x] d [1] e [10:30 Uhr] f [note: 5] g [00:10, 00:50] h [ ] i [r1@00:50, r1@00:10, roughly].";
        // In the end, a line does begin in the invented second.
        let text = after_recording("ref-mixed", &[(10_000, "One.")], answer, &[(10_000, "One."), (50_000, "Two.")]);
        assert_eq!(text.matches("r1/0>").count(), 3, "{text}");
        assert!(!text.contains("0:50"), "{text}");
        for part in ["b [] c [x] d [1] e [10:30 Uhr] f [note: 5] g ", " h [ ] i", "(roughly)"] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    #[test]
    fn an_open_chat_notices_a_new_transcript() {
        let (mut rt, dir, _say) = with_ai("chat-neu");
        type_question(&mut rt, "How much?");
        wait(&mut rt, |s| matches!(reply(s), Reply::Answer(_)));
        let mut meeting = db::tests::meeting("m1", 1_767_260_000_000);
        meeting.segments[0].text = "Something else.".into();
        db::save(&mut db::open(&dir).unwrap(), &meeting).unwrap();
        rt.update(|s, tx| s.imported(None, crate::calendar::Access::Denied, true, vec![], tx));
        wait(&mut rt, |s| matches!(reply(s), Reply::Answer(a) if a.contains("older transcript")));
        // Within the meeting: the transcript opens, but at no particular line.
        rt.update(|s, tx| s.open_reference("meety:m1/old-0", tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.transcript.is_some()));
        assert!(rt.state.open.as_ref().unwrap().marked.is_none());
    }

    #[test]
    fn stopping_retrying_and_summaries_do_not_get_in_each_others_way() {
        let (mut rt, _dir, say) = with_ai("chat-halt");
        type_question(&mut rt, "Please wait");
        wait(&mut rt, |s| !s.chats().collect::<Vec<_>>().is_empty());
        assert!(rt.state.waiting().is_some());
        // The question is still running while a summary comes in.
        say.send("TITLE: Beratung\n\n- Nachlass steht ⟦1⟧").unwrap();
        wait(&mut rt, |s| s.meetings[0].title == "Beratung");
        type_question(&mut rt, "Too early");
        assert_eq!(rt.state.talk().unwrap().turns.len(), 1, "one question at a time");
        let (x, y) = rt.find("send").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        wait(&mut rt, |s| *reply(s) == Reply::Failed(ai::CANCELLED.into()));
        rt.update(|s, _| s.ask_again());
        assert!(rt.state.waiting().is_some());
        // Deleting stops it as well, and undo brings the chat back.
        rt.update(|s, tx| s.delete_talk(tx));
        wait(&mut rt, |s| s.chat.list.is_empty() && s.chat.runs.is_empty());
        press(&mut rt, Key::Escape);
        press(&mut rt, Key::Command('z'));
        wait(&mut rt, |s| s.chat.list.len() == 1);
    }

    #[test]
    fn deleted_preparation_is_not_sent() {
        let (_, mut conn, _) = setup("chat-prep");
        live::save_notes(&conn, "event-e1", "<p>They pay late</p><p>Ask for the price</p>").unwrap();
        live::adopt_draft(&conn, "event-e1", "m1").unwrap();
        live::save_notes(&conn, "m1", "<p>Ask for the price</p><p>Only this</p>").unwrap();
        let scope = Scope::Meeting("m1".into());
        save_question(&mut conn, 1, &scope, &new_turn(1, "?")).unwrap();
        let (_, input, _) = input(&conn, NOWHERE.as_ref(), 1, 1, &scope, None, &HashSet::new()).unwrap();
        assert!(!input.contains("pay late"), "{input}");
        assert!(input.contains(&ai::block("prepared", "Ask for the price")), "{input}");
    }
}
