//! Filing: folders, tags and the assignment to events and series.
//! Every function blocks and therefore does not belong on the UI thread.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::calendar::{self, Access, Assignment, Event, Recording, Reply};
use crate::db::{self, Meeting, Result};
use crate::{actions, gate, suggest};

const DAY: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Folder {
    pub id: i64,
    pub name: String,
    pub emoji: Option<String>,
    /// Name of a tone, see `folder::color`.
    pub color: Option<String>,
    /// What the AI should know about its meetings.
    pub context: Option<String>,
    /// Takes the place of the general template for summaries.
    pub template: Option<String>,
    /// Nothing in it goes to Claude; see gate.rs.
    pub no_ai: bool,
}

/// What one can choose for a folder besides its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Field {
    Emoji,
    Color,
    Context,
    Template,
}

impl Folder {
    pub fn field(&mut self, field: Field) -> &mut Option<String> {
        match field {
            Field::Emoji => &mut self.emoji,
            Field::Color => &mut self.color,
            Field::Context => &mut self.context,
            Field::Template => &mut self.template,
        }
    }
}

/// What applies when a meeting of a series is filed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scope {
    /// If the series has no folder yet, it gets this one. Otherwise it is an exception.
    Auto,
    Single,
    Series,
}

/// Folder, name of a new one, dismissed.
type Suggestion = (Option<i64>, Option<String>, bool);

/// The state before a change, for "Undo".
#[derive(Clone, Debug, Default)]
pub struct Undo {
    /// Id, folder, chosen by hand.
    meetings: Vec<(String, Option<i64>, bool)>,
    series: Vec<(String, Option<i64>)>,
    /// As the table has them; `None`: there was none.
    suggestions: Vec<(String, Option<Suggestion>)>,
    folder: Option<Folder>,
    /// Without AI since then, because of their new folder.
    no_ai: Vec<String>,
    /// Folders that were created along the way.
    pub created: Vec<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Placed {
    /// Only the given meetings, no series.
    Meetings,
    /// The whole series, including future events.
    Series,
    /// One event differs from its series.
    Exception,
}

/// Names of folders and tags, event titles, guests: one line without repeated spaces.
fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A readable name for an invited person and, if it is only derived from an email address, that address's domain.
/// `anna.hoffmann@nordwind.example` becomes "Anna Hoffmann" and "nordwind.example".
pub fn guest(raw: &str) -> (String, Option<&str>) {
    let Some((local, domain)) =
        raw.split_once('@').filter(|(l, d)| !l.is_empty() && !d.is_empty() && !raw.contains(' '))
    else {
        return (raw.to_owned(), None);
    };
    let local = local.split('+').next().unwrap_or(local);
    let word = |w: &str| {
        let mut chars = w.chars();
        let first: String = chars.next().into_iter().flat_map(char::to_uppercase).collect();
        // A single letter stands for a first name.
        if w.chars().count() == 1 { first + "." } else { first + chars.as_str() }
    };
    let part = |p: &str| p.split('-').filter(|w| !w.is_empty()).map(word).collect::<Vec<_>>().join("-");
    let parts = local.split(['.', '_']).map(|p| p.trim_end_matches(|c: char| c.is_ascii_digit()));
    let name = parts.filter(|p| !p.is_empty()).map(part).collect::<Vec<_>>().join(" ");
    // Nothing but digits, for example.
    if name.is_empty() { (raw.to_owned(), None) } else { (name, Some(domain)) }
}

/// For the AI, which gets no addresses and must not take a guessed name for a certain one.
pub fn guest_for_ai(raw: &str) -> String {
    match guest(raw) {
        (name, Some(domain)) => format!("{name} (name guessed from an address at {domain})"),
        (name, None) => without_addresses(&name),
    }
}

/// Only the name, without where it comes from.
pub fn guest_name_for_ai(raw: &str) -> String {
    without_addresses(&guest(raw).0)
}

/// What a calendar calls a name can be an address or contain one: "Anna <anna@nordwind.example>".
fn without_addresses(name: &str) -> String {
    let words: Vec<_> = name.split_whitespace().filter(|w| !w.contains('@')).collect();
    if words.is_empty() { "Someone without a name".into() } else { words.join(" ") }
}

fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    Ok(conn.transaction_with_behavior(TransactionBehavior::Immediate)?)
}

pub fn finish(tx: Transaction) -> Result<()> {
    db::index_filing(&tx)?;
    Ok(tx.commit()?)
}

pub fn folders(conn: &Connection) -> Result<Vec<Folder>> {
    let mut q = conn.prepare("SELECT id, name, emoji, color, context, template, no_ai FROM folders")?;
    let rows = q.query_map([], |r| {
        Ok(Folder {
            id: r.get(0)?,
            name: r.get(1)?,
            emoji: r.get(2)?,
            color: r.get(3)?,
            context: r.get(4)?,
            template: r.get(5)?,
            no_ai: r.get(6)?,
        })
    })?;
    let mut folders: Vec<Folder> = rows.collect::<rusqlite::Result<_>>()?;
    folders.sort_by_cached_key(|f| crate::ui::fold(&f.name));
    Ok(folders)
}

/// What the interface always keeps in memory.
pub type Library = (Vec<Meeting>, Vec<Folder>);

pub fn library(conn: &Connection) -> Result<Library> {
    let mut meetings = db::meetings(conn)?;
    actions::count_open(conn, &mut meetings)?;
    Ok((meetings, folders(conn)?))
}

/// Creates a folder; if the name exists already, returns that one.
pub fn create_folder(conn: &Connection, name: &str) -> Result<i64> {
    let name = clean(name);
    if name.is_empty() {
        return Err("The folder needs a name.".into());
    }
    conn.execute("INSERT OR IGNORE INTO folders (name) VALUES (?1)", [&name])?;
    Ok(conn.query_row("SELECT id FROM folders WHERE name = ?1", [&name], |r| r.get(0))?)
}

pub fn rename_folder(conn: &mut Connection, id: i64, name: &str) -> Result<()> {
    let name = clean(name);
    if name.is_empty() {
        return Ok(());
    }
    let tx = begin(conn)?;
    if tx.execute("UPDATE OR IGNORE folders SET name = ?2 WHERE id = ?1", params![id, name])? == 0 {
        return Err(format!("There’s already a folder named “{name}”.").into());
    }
    finish(tx)
}

/// `None` returns to a folder without it.
pub fn set_field(conn: &Connection, id: i64, field: Field, value: Option<&str>) -> Result<()> {
    let column = match field {
        Field::Emoji => "emoji",
        Field::Color => "color",
        Field::Context => "context",
        Field::Template => "template",
    };
    conn.execute(&format!("UPDATE folders SET {column} = ?2 WHERE id = ?1"), params![id, value])?;
    Ok(())
}

/// Deletes only the folder. Its meetings are in none afterwards.
pub fn delete_folder(conn: &mut Connection, id: i64) -> Result<Undo> {
    let tx = begin(conn)?;
    let folder = folders(&tx)?.into_iter().find(|f| f.id == id).ok_or("This folder no longer exists.")?;
    let column = |sql: &str| -> Result<Vec<String>> {
        Ok(tx.prepare(sql)?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    };
    let meetings = column("SELECT id FROM meetings WHERE folder_id = ?1")?;
    let series = column("SELECT id FROM series WHERE folder_id = ?1")?;
    // The AI would suggest the same folder again, for its meetings as well as for those it was suggested for.
    let suggested = column(&format!(
        "SELECT id FROM meetings WHERE {} = ?1
         UNION SELECT meeting_id FROM suggestions
             WHERE folder_id = ?1 OR name = (SELECT name FROM folders WHERE id = ?1) COLLATE NOCASE",
        db::FOLDER
    ))?;
    let suggestions = dismiss(&tx, suggested)?;
    tx.execute("UPDATE meetings SET folder_id = NULL, folder_by_user = 0 WHERE folder_id = ?1", [id])?;
    tx.execute("DELETE FROM folders WHERE id = ?1", [id])?;
    finish(tx)?;
    Ok(Undo {
        meetings: meetings.into_iter().map(|m| (m, Some(id), true)).collect(),
        series: series.into_iter().map(|s| (s, Some(id))).collect(),
        suggestions,
        folder: Some(folder),
        ..Undo::default()
    })
}

/// Rejects suggestions for these meetings, also those the AI has not made yet. Returns the state before.
fn dismiss(tx: &Transaction, meetings: Vec<String>) -> Result<Vec<(String, Option<Suggestion>)>> {
    let mut before = Vec::new();
    for id in meetings {
        let row = tx
            .query_row("SELECT folder_id, name, dismissed FROM suggestions WHERE meeting_id = ?1", [&id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        tx.execute(
            "INSERT INTO suggestions (meeting_id, dismissed) VALUES (?1, 1)
             ON CONFLICT (meeting_id) DO UPDATE SET dismissed = 1",
            [&id],
        )?;
        before.push((id, row));
    }
    Ok(before)
}

/// Puts meetings into a folder or takes them out (`None`).
pub fn place(conn: &mut Connection, ids: &[String], folder: Option<i64>, scope: Scope) -> Result<(Undo, Placed)> {
    let tx = begin(conn)?;
    let (mut undo, mut placed) = (Undo::default(), Placed::Meetings);
    for id in ids {
        let (old, by_user, series): (_, _, Option<String>) =
            tx.query_row("SELECT folder_id, folder_by_user, series FROM meetings WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
        undo.meetings.push((id.clone(), old, by_user));
        let mut rule: Option<i64> = None;
        if let Some(series) = &series {
            rule = tx.query_row("SELECT folder_id FROM series WHERE id = ?1", [series], |r| r.get(0)).optional()?;
            let whole = match scope {
                Scope::Auto => rule.is_none() && folder.is_some(),
                Scope::Single => false,
                Scope::Series => true,
            };
            if whole {
                undo.series.push((series.clone(), rule));
                set_rule(&tx, series, folder)?;
                rule = folder;
                placed = Placed::Series;
            } else if folder != rule && placed == Placed::Meetings {
                placed = Placed::Exception;
            }
        }
        // A meeting in the same place as its series keeps following it.
        let by_user = folder != rule;
        tx.execute(
            "UPDATE meetings SET folder_id = ?2, folder_by_user = ?3 WHERE id = ?1",
            params![id, folder.filter(|_| by_user), by_user],
        )?;
    }
    if folder.is_none() {
        // Out of a folder is where the user wants them, so no suggestion follows. With the series out, all of it.
        let whole = |id: &String| -> Result<Vec<String>> {
            let sql = "SELECT id FROM meetings WHERE id = ?1
                 OR ?2 AND NOT folder_by_user AND series = (SELECT series FROM meetings WHERE id = ?1)";
            let mut q = tx.prepare(sql)?;
            let ids = q.query_map(params![id, scope == Scope::Series], |r| r.get(0))?;
            Ok(ids.collect::<rusqlite::Result<_>>()?)
        };
        let out: BTreeSet<String> = ids.iter().map(whole).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect();
        undo.suggestions = dismiss(&tx, out.into_iter().collect())?;
    }
    undo.no_ai = gate::follow(&tx)?;
    finish(tx)?;
    Ok((undo, placed))
}

fn set_rule(conn: &Connection, series: &str, folder: Option<i64>) -> Result<()> {
    match folder {
        Some(folder) => conn.execute("INSERT OR REPLACE INTO series VALUES (?1, ?2)", params![series, folder])?,
        None => conn.execute("DELETE FROM series WHERE id = ?1", [series])?,
    };
    Ok(())
}

pub fn undo(conn: &mut Connection, undo: &Undo) -> Result<()> {
    let tx = begin(conn)?;
    if let Some(folder) = &undo.folder {
        tx.execute(
            "INSERT INTO folders (id, name, emoji, color, context, template, no_ai) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![folder.id, folder.name, folder.emoji, folder.color, folder.context, folder.template, folder.no_ai],
        )?;
    }
    // Backwards, in case a series occurs twice: the oldest state wins.
    for (series, folder) in undo.series.iter().rev() {
        set_rule(&tx, series, *folder)?;
    }
    for (id, folder, by_user) in &undo.meetings {
        tx.execute(
            "UPDATE meetings SET folder_id = ?2, folder_by_user = ?3 WHERE id = ?1",
            params![id, folder, by_user],
        )?;
    }
    for id in &undo.no_ai {
        tx.execute("DELETE FROM no_ai WHERE id = ?1 AND by_folder", [id])?;
    }
    for (id, before) in &undo.suggestions {
        match before {
            Some((folder, name, dismissed)) => tx.execute(
                // The folder may be gone by now.
                "INSERT OR REPLACE INTO suggestions (meeting_id, folder_id, name, dismissed)
                 VALUES (?1, (SELECT id FROM folders WHERE id = ?2), ?3, ?4)",
                params![id, folder, name, dismissed],
            )?,
            None => tx.execute("DELETE FROM suggestions WHERE meeting_id = ?1", [id])?,
        };
    }
    for id in &undo.created {
        // Unless something else has been filed there since.
        tx.execute(
            "DELETE FROM folders WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM meetings WHERE folder_id = ?1)
                 AND NOT EXISTS (SELECT 1 FROM series WHERE folder_id = ?1)",
            [id],
        )?;
    }
    finish(tx)
}

/// Files meetings where the AI suggests, by folder name. Missing folders are created. Returns what `place` returned
/// last and that folder.
pub fn accept(conn: &mut Connection, list: &[(String, String)]) -> Result<(Undo, Placed, i64)> {
    let mut names: Vec<&String> = list.iter().map(|(_, name)| name).collect();
    names.sort();
    names.dedup();
    let (mut all, mut last) = (Undo::default(), (Placed::Meetings, 0));
    for name in names {
        let before = folders(conn)?;
        let folder = create_folder(conn, name)?;
        if !before.iter().any(|f| f.id == folder) {
            all.created.push(folder);
        }
        let ids: Vec<String> = list.iter().filter(|(_, n)| n == name).map(|(id, _)| id.clone()).collect();
        let (undo, placed) = place(conn, &ids, Some(folder), Scope::Auto)?;
        all.meetings.extend(undo.meetings);
        all.series.extend(undo.series);
        all.suggestions.extend(undo.suggestions);
        all.no_ai.extend(undo.no_ai);
        last = (placed, folder);
    }
    Ok((all, last.0, last.1))
}

/// Adds or removes a tag. From then on, only the tags in Meety count for these meetings.
pub fn tag(conn: &mut Connection, ids: &[String], name: &str, on: bool) -> Result<()> {
    let name = clean(name);
    if name.is_empty() {
        return Ok(());
    }
    let tx = begin(conn)?;
    for id in ids {
        let old: Option<String> = tx.query_row("SELECT tags FROM meetings WHERE id = ?1", [id], |r| r.get(0))?;
        let mut tags = db::split_lines(old);
        tags.retain(|t| t.to_lowercase() != name.to_lowercase());
        if on {
            tags.push(name.clone());
        }
        tx.execute("UPDATE meetings SET tags = ?2 WHERE id = ?1", [id, &tags.join("\n")])?;
    }
    finish(tx)
}

/// Records which event a meeting belongs to. Only the user changes a choice of the user.
pub fn link(conn: &mut Connection, id: &str, event: Option<&Event>, by_user: bool) -> Result<()> {
    let tx = begin(conn)?;
    link_in(&tx, id, event, by_user)?;
    finish(tx)
}

/// The same as part of something bigger; `finish` has to follow.
pub fn link_in(tx: &Transaction, id: &str, event: Option<&Event>, by_user: bool) -> Result<()> {
    let series = match event {
        Some(e) => known_series(tx, e.all_series())?.or(e.series.clone()),
        None => None,
    };
    let title = event.map(|e| clean(&e.title)).filter(|t| !t.is_empty());
    let attendees = event.map(|e| {
        let here = e.attendees.iter().filter(|a| !a.is_me && a.reply != Reply::Declined);
        let names = here.filter_map(|a| a.name.as_ref().or(a.email.as_ref())).map(|n| clean(n));
        names.filter(|n| !n.is_empty()).take(50).collect::<Vec<_>>().join("\n")
    });
    let sql = "SELECT event_id FROM meetings WHERE id = ?1";
    let before: Option<String> = tx.query_row(sql, [id], |r| r.get(0)).optional()?.flatten();
    tx.execute(
        "UPDATE meetings SET event_id = ?2, event_title = ?3, attendees = ?4, series = ?5, event_by_user = ?6,
             companies = ?7
         WHERE id = ?1 AND (?6 OR NOT event_by_user)",
        params![id, event.map(|e| &e.id), title, attendees, series, by_user, event.map(companies)],
    )?;
    if let Some(own) = event.and_then(|e| e.attendees.iter().find(|a| a.is_me)?.email.as_deref()) {
        suggest::company(own).map_or(Ok(()), |own| suggest::remember_own_domain(tx, &own))?;
    }
    // What the user said about the event before there was a meeting.
    if let Some(event) = event
        && let Some(notes) = gate::of_event(tx, event)?
    {
        // Unless its recording knew that already, and AI may have been turned on for it since.
        let sql = "SELECT event_id FROM notes WHERE id = ?1";
        let known: Option<String> = tx.query_row(sql, [id], |r| r.get(0)).optional()?.flatten();
        if !known.is_some_and(|e| event.is(&e)) {
            gate::hand_over(tx, &notes, id)?;
        }
    }
    // And about the meeting made from their notes. Once, as AI may be turned on for this one alone.
    if let Some(event) = event.filter(|e| !before.is_some_and(|b| e.is(&b))) {
        let sql = "SELECT id, event_id FROM meetings WHERE from_notes AND id <> ?1 AND event_id <> ''
                       AND id IN (SELECT id FROM no_ai)";
        let mut q = tx.prepare(sql)?;
        let off: Vec<(String, String)> =
            q.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        if let Some((notes, _)) = off.iter().find(|(_, of)| event.is(of)) {
            gate::hand_over(tx, notes, id)?;
        }
    }
    db::index_title(tx, id)
}

/// The one of these series that meetings or a folder already use, so that copies of an event in several
/// calendars stay one series. A folder counts most, then the number of meetings.
fn known_series<'a>(conn: &Connection, series: impl Iterator<Item = &'a String>) -> Result<Option<String>> {
    let mut best: Option<((bool, i64), &String)> = None;
    for id in series {
        let used: (bool, i64) = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM series WHERE id = ?1), (SELECT count(*) FROM meetings WHERE series = ?1)",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if used != (false, 0) && best.is_none_or(|(b, old)| (used, old) > (b, id)) {
            best = Some((used, id));
        }
    }
    Ok(best.map(|(_, id)| id.clone()))
}

/// Joins series that turn out to be copies of each other in several calendars. The folder a meeting is
/// in never changes silently: if the joined series has another one, the meeting becomes an exception.
fn join_series(conn: &mut Connection, events: &[Event]) -> Result<bool> {
    // Series that share an event, across all events.
    let mut groups: Vec<BTreeSet<&String>> = Vec::new();
    for e in events.iter().filter(|e| !e.copies.is_empty()) {
        let mut group: BTreeSet<&String> = e.all_series().collect();
        groups.retain(|g| {
            let apart = g.is_disjoint(&group);
            if !apart {
                group.extend(g);
            }
            apart
        });
        groups.push(group);
    }

    let tx = begin(conn)?;
    let mut changed = false;
    let stored: Vec<(String, String, Option<String>)> = tx
        .prepare("SELECT id, event_id, series FROM meetings WHERE event_id IS NOT NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for group in groups.iter().filter(|g| !g.is_empty()) {
        let Some(target) = known_series(&tx, group.iter().copied())? else { continue };
        for (id, _, series) in &stored {
            if series.as_ref().is_some_and(|s| *s != target && group.contains(s)) {
                move_to_series(&tx, id, &target)?;
                changed = true;
            }
        }
        for old in group.iter().filter(|s| ***s != target) {
            changed |= tx.execute("DELETE FROM series WHERE id = ?1", [old])? > 0;
        }
    }
    // Assigned to a copy that says less, such as "Busy" without the series.
    for e in events.iter().filter(|e| !e.copies.is_empty()) {
        let Some(own) = &e.series else { continue };
        let group = groups.iter().find(|g| g.contains(own));
        for (id, _, series) in stored.iter().filter(|(_, event, _)| e.is(event)) {
            if series.as_ref().is_some_and(|s| s == own || group.is_some_and(|g| g.contains(s))) {
                continue;
            }
            let target = match group {
                Some(g) => known_series(&tx, g.iter().copied())?,
                None => None,
            };
            move_to_series(&tx, id, target.as_ref().unwrap_or(own))?;
            changed = true;
        }
    }
    if changed {
        finish(tx)?;
    }
    Ok(changed)
}

fn move_to_series(conn: &Connection, meeting: &str, series: &str) -> Result<()> {
    conn.execute(
        "UPDATE meetings SET folder_id = old.folder_id, folder_by_user = 1 FROM series AS old
         WHERE meetings.id = ?1 AND NOT folder_by_user AND old.id = meetings.series
           AND old.folder_id IS NOT (SELECT folder_id FROM series WHERE id = ?2)",
        [meeting, series],
    )?;
    conn.execute("UPDATE meetings SET series = ?2 WHERE id = ?1", [meeting, series])?;
    Ok(())
}

/// Domains of the guests' companies, without the user's own.
pub fn companies(event: &Event) -> String {
    let domain = |a: &calendar::Attendee| suggest::company(a.email.as_deref()?);
    let own: Vec<_> = event.attendees.iter().filter(|a| a.is_me).filter_map(domain).collect();
    let mut all: Vec<_> = event.attendees.iter().filter_map(domain).filter(|d| !own.contains(d)).collect();
    all.sort();
    all.dedup();
    all.join("\n")
}

struct Candidate {
    id: String,
    start_ms: i64,
    duration_ms: Option<i64>,
    title: String,
    app: Option<String>,
}

impl Candidate {
    fn recording(&self) -> Recording<'_> {
        let app = self.app.as_deref();
        Recording { start_ms: self.start_ms, duration_ms: self.duration_ms, title: &self.title, app }
    }
}

/// The meeting `only`, otherwise all without an event where the user has not decided anything.
fn unlinked(conn: &Connection, only: Option<&str>) -> Result<Vec<Candidate>> {
    let mut q = conn.prepare(
        "SELECT id, started_at_ms, duration_ms, title, app FROM meetings
         WHERE CASE WHEN ?1 IS NULL THEN event_id IS NULL AND NOT event_by_user ELSE id = ?1 END",
    )?;
    let rows = q.query_map([only], |r| {
        Ok(Candidate { id: r.get(0)?, start_ms: r.get(1)?, duration_ms: r.get(2)?, title: r.get(3)?, app: r.get(4)? })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Assigns what is certain and joins duplicate series. `true`: something changed.
// ponytail: an assigned event is not updated if its title or guests change in the calendar later. That
// would take a comparison by `event_id`.
fn link_sure(conn: &mut Connection, events: impl Fn(i64, i64) -> Result<Vec<Event>>) -> Result<bool> {
    /// EventKit returns at most four years at once; older recordings stay without an event.
    const SPAN: i64 = 4 * 364 * DAY;
    let (first, last): (Option<i64>, Option<i64>) = conn.query_row(
        "SELECT min(started_at_ms), max(started_at_ms) FROM meetings WHERE event_id IS NOT NULL OR NOT event_by_user",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (Some(first), Some(last)) = (first, last) else { return Ok(false) };
    let events = events(first.max(last - SPAN) - DAY, last + DAY)?;
    // Assigned by an older version that did not know companies yet.
    let old: Vec<(String, String)> = conn
        .prepare("SELECT id, event_id FROM meetings WHERE event_id IS NOT NULL AND companies IS NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, event) in &old {
        let found = events.iter().find(|e| e.is(event)).map(companies).unwrap_or_default();
        conn.execute("UPDATE meetings SET companies = ?2 WHERE id = ?1", [id, &found])?;
    }
    // Before assigning, so that a new meeting does not pick up the folder of a series about to be joined.
    let mut changed = join_series(conn, &events)?;
    // Recorded from an event on the home page: that is the user's choice.
    let chosen: Vec<(String, String)> = conn
        .prepare("SELECT id, event_id FROM notes WHERE event_id IS NOT NULL AND id IN (SELECT id FROM meetings)")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, event) in chosen {
        if let Some(event) = events.iter().find(|e| e.is(&event)) {
            link(conn, &id, Some(event), true)?;
            changed = true;
        }
        conn.execute("UPDATE notes SET event_id = NULL WHERE id = ?1", [&id])?;
    }
    for m in unlinked(conn, None)? {
        let near = |e: &&Event| e.end_ms > m.start_ms - DAY && e.start_ms < m.start_ms + DAY;
        let near: Vec<Event> = events.iter().filter(near).cloned().collect();
        if let Assignment::Sure(event) = calendar::assign(&m.recording(), &near) {
            link(conn, &m.id, Some(event), false)?;
            changed = true;
        }
    }
    Ok(join_series(conn, &events)? || changed)
}

/// An event that can be assigned to a meeting.
pub struct Choice {
    pub event: Event,
    pub when: String,
    /// Overlaps with the recording.
    pub likely: bool,
}

/// Events around a meeting: first those that fit, best first, then the closest in time.
pub fn choices(conn: &Connection, id: &str) -> Result<Vec<Choice>> {
    let m = unlinked(conn, Some(id))?.pop().ok_or("This meeting no longer exists.")?;
    let mut events = calendar::events(m.start_ms - DAY, m.start_ms + DAY)?;
    let chosen: Option<String> = conn.query_row("SELECT event_id FROM meetings WHERE id = ?1", [id], |r| r.get(0))?;
    mark_chosen(&mut events, chosen);
    let fitting = match calendar::assign(&m.recording(), &events) {
        Assignment::Sure(e) => vec![e],
        Assignment::Open(list) => list,
    };
    let mut others: Vec<&Event> = events.iter().filter(|e| !e.all_day && !e.canceled).collect();
    others.retain(|e| !fitting.iter().any(|f| f.id == e.id));
    others.sort_by_key(|e| e.start_ms.abs_diff(m.start_ms));
    let list = fitting.into_iter().map(|e| (e, true)).chain(others.into_iter().map(|e| (e, false)));
    let when = |e: &Event| -> Result<String> {
        let sql = "SELECT strftime('%H:%M', ?1 / 1000, 'unixepoch', 'localtime')
                   || '–' || strftime('%H:%M', ?2 / 1000, 'unixepoch', 'localtime')";
        let time: String = conn.query_row(sql, [e.start_ms, e.end_ms], |r| r.get(0))?;
        Ok(if e.all_day { "all day".into() } else { time })
    };
    list.take(8).map(|(e, likely)| Ok(Choice { when: when(e)?, event: e.clone(), likely })).collect()
}

/// Lets an event answer to the identifier of its copy if that is the one stored with the meeting.
fn mark_chosen(events: &mut [Event], chosen: Option<String>) {
    let Some(chosen) = chosen else { return };
    if let Some(e) = events.iter_mut().find(|e| e.is(&chosen)) {
        let copy = e.copies.iter_mut().find(|(id, _)| *id == chosen);
        if let Some((id, _)) = copy {
            std::mem::swap(id, &mut e.id);
        }
    }
}

/// Keeps assignments up to date; runs in the import after every pass.
pub struct Linker {
    access: Access,
    next: Instant,
}

impl Linker {
    pub fn new() -> Self {
        Linker { access: Access::NotAsked, next: Instant::now() }
    }

    /// `imported`: there are new or changed meetings. `true`: something changed.
    pub fn run(&mut self, conn: &mut Connection, imported: bool) -> bool {
        let access = calendar::access();
        let was = std::mem::replace(&mut self.access, access);
        if access != Access::Granted || !(imported || access != was || Instant::now() >= self.next) {
            return access != was;
        }
        self.next = Instant::now() + Duration::from_secs(5 * 60);
        let linked = link_sure(conn, calendar::events).unwrap_or_else(|e| {
            eprintln!("Assigning events: {e}");
            false
        });
        linked || access != was
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::Attendee;
    use crate::db::NewMeeting;
    use crate::db::tests::hits;

    fn setup(name: &str, count: i64) -> Connection {
        let mut conn = db::open(&crate::hex::tests::temp_dir(name)).unwrap();
        for i in 1..=count {
            db::save(&mut conn, &recording(i)).unwrap();
        }
        conn
    }

    /// Meeting `m<i>`, on day i, one hour long.
    fn recording(i: i64) -> NewMeeting {
        NewMeeting { duration_ms: Some(DAY / 24), ..db::tests::meeting(&format!("m{i}"), i * DAY) }
    }

    fn event(day: i64, series: Option<&str>) -> Event {
        let person = |name: &str, is_me, reply| Attendee { name: Some(name.into()), email: None, is_me, reply };
        Event {
            id: format!("e{day}"),
            series: series.map(str::to_owned),
            title: "Garten  Jour fixe".into(),
            start_ms: day * DAY,
            end_ms: day * DAY + DAY / 24,
            all_day: false,
            canceled: false,
            attendees: vec![
                person("Ich Selbst", true, Reply::Accepted),
                person("Anna Beispiel", false, Reply::Pending),
                person("Ben Absage", false, Reply::Declined),
            ],
            link: None,
            calendar: "Verein".into(),
            copies: vec![],
        }
    }

    fn get(conn: &Connection, id: &str) -> Meeting {
        db::meetings(conn).unwrap().into_iter().find(|m| m.id == id).unwrap()
    }

    /// Folders of m1, m2, … as a string, `-` without one.
    fn map(conn: &Connection) -> String {
        let folders = folders(conn).unwrap();
        let name = |id: i64| folders.iter().find(|f| f.id == id).unwrap().name.clone();
        let list = db::meetings(conn).unwrap();
        list.iter().rev().map(|m| m.folder.map_or("-".into(), name)).collect()
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Only changes are written to the index. It has to be the same as if it were built anew.
    #[test]
    fn the_index_follows_every_change() {
        let mut conn = setup("index-folgt", 6);
        let check = |conn: &Connection, after: &str| {
            let rows = |sql: &str| {
                let mut q = conn.prepare(sql).unwrap();
                let rows = q.query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?])).unwrap();
                rows.collect::<rusqlite::Result<Vec<[String; 3]>>>().unwrap()
            };
            let index = rows(
                "SELECT kind, meeting_id, text FROM search WHERE kind IN ('folder', 'tags', 'participants') ORDER BY 1, 2, 3",
            );
            let anew = rows(&format!(
                "SELECT 'folder', m.id, f.name FROM (SELECT id, {} AS folder FROM meetings) m
                     JOIN folders f ON f.id = m.folder
                 UNION ALL SELECT 'tags', id, tags FROM meetings WHERE tags <> ''
                 UNION ALL SELECT 'participants', id, attendees FROM meetings WHERE attendees <> '' ORDER BY 1, 2, 3",
                db::FOLDER
            ));
            assert_eq!(index, anew, "{after}");
            conn.execute("INSERT INTO search (search) VALUES ('integrity-check')", []).expect(after);
            index
        };
        let (garden, pond) = (create_folder(&conn, "Garden").unwrap(), create_folder(&conn, "Pond").unwrap());
        for day in 1..=4 {
            link(&mut conn, &format!("m{day}"), Some(&event(day, (day < 4).then_some("weekly"))), false).unwrap();
            check(&conn, "event");
        }
        place(&mut conn, &ids(&["m1"]), Some(garden), Scope::Series).unwrap();
        assert_eq!(check(&conn, "folder of a series").iter().filter(|r| r[0] == "folder").count(), 3);
        let (back, _) = place(&mut conn, &ids(&["m2", "m5"]), Some(pond), Scope::Single).unwrap();
        check(&conn, "folder of single meetings");
        undo(&mut conn, &back).unwrap();
        assert_eq!(check(&conn, "undone").iter().filter(|r| r[0] == "folder").count(), 3);
        tag(&mut conn, &ids(&["m1", "m6"]), "Beet", true).unwrap();
        tag(&mut conn, &ids(&["m1"]), "Zaun", true).unwrap();
        check(&conn, "tags");
        tag(&mut conn, &ids(&["m1", "m6"]), "Beet", false).unwrap();
        assert_eq!(check(&conn, "a tag less").iter().filter(|r| r[0] == "tags").count(), 1);
        rename_folder(&mut conn, garden, "Greenhouse").unwrap();
        assert!(check(&conn, "renamed").iter().any(|r| r[2] == "Greenhouse"));
        crate::trash::delete(&mut conn, &ids(&["m1", "m2"]), 1).unwrap();
        check(&conn, "deleted");
        rename_folder(&mut conn, garden, "Garden").unwrap();
        crate::trash::restore(&mut conn, 1).unwrap();
        assert_eq!(check(&conn, "brought back").iter().filter(|r| r[2] == "Garden").count(), 3);
        let back = delete_folder(&mut conn, garden).unwrap();
        assert!(check(&conn, "folder deleted").iter().all(|r| r[0] != "folder"));
        undo(&mut conn, &back).unwrap();
        assert_eq!(check(&conn, "folder back").iter().filter(|r| r[0] == "folder").count(), 3);
        link(&mut conn, "m1", None, true).unwrap();
        check(&conn, "no event");
    }

    #[test]
    fn addresses_become_readable_names() {
        let names = [
            ("hoffmann@nordwind.example", "Hoffmann"),
            ("anna.beispiel2@nordwind.example", "Anna Beispiel"),
            ("b.muster+termine@nordwind.example", "B. Muster"),
            ("clara_müller-lang@nordwind.example", "Clara Müller-Lang"),
        ];
        for (raw, name) in names {
            assert_eq!(guest(raw), (name.to_owned(), Some("nordwind.example")));
        }
        for whole in ["Anna Beispiel", "4711@nordwind.example", "@anna", "Anna (anna@nordwind.example)"] {
            assert_eq!(guest(whole), (whole.to_owned(), None));
        }
    }

    #[test]
    fn folders_hold_meetings_and_deleting_one_keeps_them() {
        let mut conn = setup("folders", 3);
        let a = create_folder(&conn, "  A ").unwrap();
        let b = create_folder(&conn, "B").unwrap();
        assert_eq!(create_folder(&conn, "a").unwrap(), a, "a name exists only once");
        assert!(create_folder(&conn, " ").is_err());
        assert!(rename_folder(&mut conn, b, "A").is_err());

        let (_, placed) = place(&mut conn, &ids(&["m1", "m3"]), Some(a), Scope::Auto).unwrap();
        assert_eq!((placed, map(&conn).as_str()), (Placed::Meetings, "A-A"));
        let (back, _) = place(&mut conn, &ids(&["m1", "m2"]), Some(b), Scope::Auto).unwrap();
        assert_eq!(map(&conn), "BBA", "a meeting is in one folder only");
        undo(&mut conn, &back).unwrap();
        assert_eq!(map(&conn), "A-A");
        db::save(&mut conn, &recording(1)).unwrap();
        assert_eq!(map(&conn), "A-A", "an import changes nothing");

        rename_folder(&mut conn, a, "Kunde Nordwind").unwrap();
        assert_eq!(hits(&conn, "Nordwind"), 2, "found by its folder, too");
        for (field, value) in
            [(Field::Emoji, "🌱"), (Field::Color, "green"), (Field::Context, "c"), (Field::Template, "t")]
        {
            set_field(&conn, a, field, Some(value)).unwrap();
        }
        let before = folders(&conn).unwrap();
        let back = delete_folder(&mut conn, a).unwrap();
        assert_eq!((map(&conn).as_str(), hits(&conn, "Nordwind")), ("---", 0));
        undo(&mut conn, &back).unwrap();
        assert_eq!(folders(&conn).unwrap(), before, "with everything about it");
        assert!(before.iter().any(|f| f.template.is_some() && f.emoji.as_deref() == Some("🌱")));
        assert_eq!(hits(&conn, "Nordwind"), 2);
    }

    #[test]
    fn a_series_takes_its_folder_along_except_for_exceptions() {
        let mut conn = setup("serie", 4);
        let a = create_folder(&conn, "A").unwrap();
        let b = create_folder(&conn, "B").unwrap();
        for i in 1..=3 {
            link(&mut conn, &format!("m{i}"), Some(&event(i, Some("s"))), false).unwrap();
        }
        place(&mut conn, &ids(&["m3"]), Some(b), Scope::Single).unwrap();
        let (back, placed) = place(&mut conn, &ids(&["m1"]), Some(a), Scope::Auto).unwrap();
        assert_eq!((placed, map(&conn).as_str()), (Placed::Series, "AAB-"), "the exception stays");
        undo(&mut conn, &back).unwrap();
        assert_eq!(map(&conn), "--B-");

        place(&mut conn, &ids(&["m1"]), Some(a), Scope::Auto).unwrap();
        link(&mut conn, "m4", Some(&event(4, Some("s"))), false).unwrap();
        assert_eq!(map(&conn), "AABA", "a future event ends up there by itself");
        let (_, placed) = place(&mut conn, &ids(&["m2"]), None, Scope::Auto).unwrap();
        assert_eq!((placed, map(&conn).as_str()), (Placed::Exception, "A-BA"), "\"no folder\" is an exception, too");
        place(&mut conn, &ids(&["m2"]), Some(a), Scope::Auto).unwrap();
        let (_, placed) = place(&mut conn, &ids(&["m2"]), Some(b), Scope::Series).unwrap();
        assert_eq!((placed, map(&conn).as_str()), (Placed::Series, "BBBB"));

        let back = delete_folder(&mut conn, b).unwrap();
        assert_eq!(map(&conn), "----");
        undo(&mut conn, &back).unwrap();
        assert_eq!(map(&conn), "BBBB", "including the series rule");
    }

    #[test]
    fn sure_events_are_linked_and_the_users_choice_stays() {
        let mut conn = setup("termin", 3);
        // m2 fits two simultaneous events, m3 none.
        let other = Event { id: "x".into(), title: "Beete planen".into(), ..event(2, None) };
        let events = |_, _| Ok(vec![event(1, Some("s")), event(2, None), other.clone()]);
        assert!(link_sure(&mut conn, events).unwrap());
        let m = get(&conn, "m1");
        assert_eq!((m.title.as_str(), m.series.as_deref()), ("Garten Jour fixe", Some("s")));
        assert_eq!((m.event.as_deref(), m.attendees), (Some("e1"), ids(&["Anna Beispiel"])));
        assert_eq!((get(&conn, "m2").event, get(&conn, "m3").event), (None, None));
        assert_eq!((hits(&conn, "Jour"), hits(&conn, "Beispiel")), (1, 1));
        assert!(!link_sure(&mut conn, events).unwrap(), "nothing left to do");

        // Precedence of titles: own before AI before event.
        db::begin_summary(&conn, "m1", 1).unwrap();
        db::finish_summary(&mut conn, "m1", "", Some("Hochbeet"), "", false, None).unwrap();
        assert_eq!(
            (get(&conn, "m1").title.as_str(), get(&conn, "m1").planned.unwrap().as_str()),
            ("Hochbeet", "Garten Jour fixe")
        );
        db::rename_meeting(&mut conn, "m1", "Mein Titel").unwrap();
        assert_eq!(get(&conn, "m1").title, "Mein Titel");

        link(&mut conn, "m1", None, true).unwrap();
        assert!(!link_sure(&mut conn, events).unwrap(), "\"No event\" stays");
        link(&mut conn, "m1", Some(&event(1, Some("s"))), false).unwrap();
        assert_eq!(get(&conn, "m1").event, None);
        link(&mut conn, "m1", Some(&Event { title: "Andere Runde".into(), ..event(9, None) }), true).unwrap();
        db::save(&mut conn, &recording(1)).unwrap();
        assert_eq!(get(&conn, "m1").planned.as_deref(), Some("Andere Runde"));

        // Started from one of the two events that are at the same time.
        crate::live::begin(&conn, "m2", None, Some("x")).unwrap();
        crate::live::begin(&conn, "m3", None, Some("gone")).unwrap();
        assert!(link_sure(&mut conn, events).unwrap());
        assert_eq!((get(&conn, "m2").event.as_deref(), get(&conn, "m2").event_by_user), (Some("x"), true));
        assert_eq!(get(&conn, "m3").event, None);
        link(&mut conn, "m2", None, true).unwrap();
        assert!(!link_sure(&mut conn, events).unwrap());
        assert_eq!(get(&conn, "m2").event, None, "a later choice stays");
    }

    #[test]
    fn copies_in_two_calendars_stay_one_series() {
        let mut conn = setup("copies", 5);
        let (a, b) = (create_folder(&conn, "A").unwrap(), create_folder(&conn, "B").unwrap());
        let copy = |day, series| Event { id: format!("copy{day}"), ..event(day, Some(series)) };
        // Before copies were merged: m1 and m3 went to one calendar, m2 to the other, m4 to "Busy".
        for (id, event) in [
            ("m1", event(1, Some("s"))),
            ("m2", copy(2, "t")),
            ("m3", event(3, Some("s"))),
            ("m4", Event { id: "busy".into(), title: "Busy".into(), ..event(4, Some("busy")) }),
        ] {
            link(&mut conn, id, Some(&event), true).unwrap();
        }
        place(&mut conn, &ids(&["m1"]), Some(a), Scope::Series).unwrap();
        place(&mut conn, &ids(&["m2"]), Some(b), Scope::Series).unwrap();
        assert_eq!(map(&conn), "ABA--");

        let both = |day| Event { copies: vec![(format!("copy{day}"), Some("t".into()))], ..event(day, Some("s")) };
        let busy = Event { copies: vec![("busy".into(), None)], ..event(4, Some("s")) };
        // On day 5, only the other calendar has the event.
        let events = |_, _| Ok(vec![both(1), both(2), both(3), busy.clone(), copy(5, "t")]);
        assert!(link_sure(&mut conn, events).unwrap());
        let series: Vec<_> = (1..=5).map(|i| get(&conn, &format!("m{i}")).series.unwrap()).collect();
        assert_eq!(series, ["s"; 5]);
        assert_eq!(map(&conn), "ABAAA", "m2 stays in its folder");
        assert!(get(&conn, "m2").event_by_user && get(&conn, "m2").event.as_deref() == Some("copy2"));
        assert!(!link_sure(&mut conn, events).unwrap(), "settles after one pass");

        // The other copy being the fullest one today does not start a second series.
        let turned = Event { copies: vec![("e2".into(), Some("s".into()))], ..copy(2, "t") };
        link(&mut conn, "m2", Some(&turned), true).unwrap();
        assert_eq!(get(&conn, "m2").series.as_deref(), Some("s"));

        let mut events = [both(1), both(2)];
        mark_chosen(&mut events, Some("copy2".into()));
        assert_eq!((events[0].id.as_str(), events[1].id.as_str(), events[1].is("e2")), ("e1", "copy2", true));
    }

    #[test]
    fn hex_tags_are_taken_once() {
        let mut conn = setup("tags", 0);
        let hex = |conn: &mut Connection, tags: &[&str]| {
            db::save(conn, &NewMeeting { tags: ids(tags), ..recording(1) }).unwrap();
            get(conn, "m1").tags
        };
        assert!(hex(&mut conn, &[]).is_empty());
        assert_eq!(hex(&mut conn, &["angebot", "garten"]), ["angebot", "garten"]);
        assert_eq!(hits(&conn, "angebot"), 1);
        tag(&mut conn, &ids(&["m1"]), "Angebot", false).unwrap();
        tag(&mut conn, &ids(&["m1"]), " neu ", true).unwrap();
        assert_eq!((hits(&conn, "angebot"), hits(&conn, "neu")), (0, 1));
        assert_eq!(hex(&mut conn, &["angebot", "garten", "spät"]), ["garten", "neu"]);
        for t in ["garten", "neu"] {
            tag(&mut conn, &ids(&["m1"]), t, false).unwrap();
        }
        assert!(hex(&mut conn, &["angebot"]).is_empty(), "what was removed does not come back");
    }
}
