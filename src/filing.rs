//! Ablage: Ordner, Tags und die Zuordnung zu Terminen und Serien.
//! Alle Funktionen blockieren und gehören deshalb nicht auf den UI-Thread.

use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::calendar::{self, Access, Assignment, Event, Recording, Reply};
use crate::db::{self, Meeting, Result};

const DAY: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub id: i64,
    pub name: String,
}

/// Was gilt, wenn ein Meeting einer Serie abgelegt wird.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scope {
    /// Hat die Serie noch keinen Ordner, bekommt sie ihn. Sonst ist es eine Ausnahme.
    Auto,
    Single,
    Series,
}

/// Der Stand vor einer Änderung, für „Rückgängig“.
#[derive(Clone, Debug, Default)]
pub struct Undo {
    /// Kennung, Ordner, von Hand gewählt.
    meetings: Vec<(String, Option<i64>, bool)>,
    series: Vec<(String, Option<i64>)>,
    folder: Option<Folder>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Placed {
    /// Nur die genannten Meetings, ohne Serie.
    Meetings,
    /// Die ganze Serie, auch künftige Termine.
    Series,
    /// Ein Termin weicht von seiner Serie ab.
    Exception,
}

/// Namen von Ordnern und Tags, Termintitel, Teilnehmer: eine Zeile ohne doppelte Leerzeichen.
fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn begin(conn: &mut Connection) -> Result<Transaction<'_>> {
    Ok(conn.transaction_with_behavior(TransactionBehavior::Immediate)?)
}

fn finish(tx: Transaction) -> Result<()> {
    db::index_filing(&tx)?;
    Ok(tx.commit()?)
}

pub fn folders(conn: &Connection) -> Result<Vec<Folder>> {
    let mut q = conn.prepare("SELECT id, name FROM folders")?;
    let rows = q.query_map([], |r| Ok(Folder { id: r.get(0)?, name: r.get(1)? }))?;
    let mut folders: Vec<Folder> = rows.collect::<rusqlite::Result<_>>()?;
    folders.sort_by_cached_key(|f| crate::ui::fold(&f.name));
    Ok(folders)
}

/// Was die Oberfläche immer im Speicher hat.
pub type Library = (Vec<Meeting>, Vec<Folder>);

pub fn library(conn: &Connection) -> Result<Library> {
    Ok((db::meetings(conn)?, folders(conn)?))
}

/// Legt einen Ordner an; gibt es den Namen schon, ist es dieser.
pub fn create_folder(conn: &Connection, name: &str) -> Result<i64> {
    let name = clean(name);
    if name.is_empty() {
        return Err("Der Ordner braucht einen Namen.".into());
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
        return Err(format!("Einen Ordner „{name}“ gibt es schon.").into());
    }
    finish(tx)
}

/// Löscht nur den Ordner. Seine Meetings liegen danach in keinem.
pub fn delete_folder(conn: &mut Connection, id: i64) -> Result<Undo> {
    let tx = begin(conn)?;
    let name = tx.query_row("SELECT name FROM folders WHERE id = ?1", [id], |r| r.get(0))?;
    let column = |sql: &str| -> Result<Vec<String>> {
        Ok(tx.prepare(sql)?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    };
    let meetings = column("SELECT id FROM meetings WHERE folder_id = ?1")?;
    let series = column("SELECT id FROM series WHERE folder_id = ?1")?;
    tx.execute("UPDATE meetings SET folder_id = NULL, folder_by_user = 0 WHERE folder_id = ?1", [id])?;
    tx.execute("DELETE FROM folders WHERE id = ?1", [id])?;
    finish(tx)?;
    Ok(Undo {
        meetings: meetings.into_iter().map(|m| (m, Some(id), true)).collect(),
        series: series.into_iter().map(|s| (s, Some(id))).collect(),
        folder: Some(Folder { id, name }),
    })
}

/// Legt Meetings in einen Ordner oder nimmt sie heraus (`None`).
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
        // Wer dort liegt, wo auch seine Serie liegt, folgt ihr weiter.
        let by_user = folder != rule;
        tx.execute(
            "UPDATE meetings SET folder_id = ?2, folder_by_user = ?3 WHERE id = ?1",
            params![id, folder.filter(|_| by_user), by_user],
        )?;
    }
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
        tx.execute("INSERT INTO folders VALUES (?1, ?2)", params![folder.id, folder.name])?;
    }
    // Rückwärts, falls eine Serie zweimal vorkommt: Der älteste Stand gewinnt.
    for (series, folder) in undo.series.iter().rev() {
        set_rule(&tx, series, *folder)?;
    }
    for (id, folder, by_user) in &undo.meetings {
        tx.execute(
            "UPDATE meetings SET folder_id = ?2, folder_by_user = ?3 WHERE id = ?1",
            params![id, folder, by_user],
        )?;
    }
    finish(tx)
}

/// Vergibt ein Tag oder nimmt es weg. Danach gelten für diese Meetings nur noch die Tags aus Meety.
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

/// Hält fest, zu welchem Termin ein Meeting gehört. Eine Wahl des Nutzers ändert nur der Nutzer.
pub fn link(conn: &mut Connection, id: &str, event: Option<&Event>, by_user: bool) -> Result<()> {
    let tx = begin(conn)?;
    let title = event.map(|e| clean(&e.title)).filter(|t| !t.is_empty());
    let attendees = event.map(|e| {
        let here = e.attendees.iter().filter(|a| !a.is_me && a.reply != Reply::Declined);
        let names = here.filter_map(|a| a.name.as_ref().or(a.email.as_ref())).map(|n| clean(n));
        names.filter(|n| !n.is_empty()).take(50).collect::<Vec<_>>().join("\n")
    });
    tx.execute(
        "UPDATE meetings SET event_id = ?2, event_title = ?3, attendees = ?4, series = ?5, event_by_user = ?6
         WHERE id = ?1 AND (?6 OR NOT event_by_user)",
        params![id, event.map(|e| &e.id), title, attendees, event.and_then(|e| e.series.as_ref()), by_user],
    )?;
    db::index_title(&tx, id)?;
    finish(tx)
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

/// Das Meeting `only`, sonst alle, die noch keinen Termin haben und bei denen der Nutzer nichts entschieden hat.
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

/// Ordnet zu, was sicher ist. `true`: Es hat sich etwas geändert.
// ponytail: Ein einmal zugeordneter Termin wird nicht nachgezogen, wenn sich im Kalender später Titel oder
// Teilnehmer ändern. Nötig wäre dafür ein Abgleich über `event_id`.
fn link_sure(conn: &mut Connection, events: impl Fn(i64, i64) -> Result<Vec<Event>>) -> Result<bool> {
    /// EventKit liefert höchstens vier Jahre am Stück; ältere Aufnahmen bleiben ohne Termin.
    const SPAN: i64 = 4 * 364 * DAY;
    let open = unlinked(conn, None)?;
    let Some(last) = open.iter().map(|m| m.start_ms).max() else { return Ok(false) };
    let first = open.iter().map(|m| m.start_ms).min().unwrap_or(last).max(last - SPAN);
    let events = events(first - DAY, last + DAY)?;
    let mut changed = false;
    for m in open {
        let near = |e: &&Event| e.end_ms > m.start_ms - DAY && e.start_ms < m.start_ms + DAY;
        let near: Vec<Event> = events.iter().filter(near).cloned().collect();
        if let Assignment::Sure(event) = calendar::assign(&m.recording(), &near) {
            link(conn, &m.id, Some(event), false)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Ein Termin, den man einem Meeting zuordnen kann.
pub struct Choice {
    pub event: Event,
    pub when: String,
    /// Überschneidet sich mit der Aufnahme.
    pub likely: bool,
}

/// Termine rund um ein Meeting: erst die passenden, beste zuerst, dann die zeitlich nächsten.
pub fn choices(conn: &Connection, id: &str) -> Result<Vec<Choice>> {
    let m = unlinked(conn, Some(id))?.pop().ok_or("Das Meeting gibt es nicht mehr.")?;
    let events = calendar::events(m.start_ms - DAY, m.start_ms + DAY)?;
    let fitting = match calendar::assign(&m.recording(), &events) {
        Assignment::Sure(e) => vec![e],
        Assignment::Open(list) => list,
    };
    let mut others: Vec<&Event> = events.iter().filter(|e| !e.all_day && !e.canceled).collect();
    others.retain(|e| !fitting.iter().any(|f| f.id == e.id));
    others.sort_by_key(|e| e.start_ms.abs_diff(m.start_ms));
    others.dedup_by(|a, b| a.id == b.id);
    let list = fitting.into_iter().map(|e| (e, true)).chain(others.into_iter().map(|e| (e, false)));
    let when = |e: &Event| -> Result<String> {
        let sql = "SELECT strftime('%H:%M', ?1 / 1000, 'unixepoch', 'localtime')
                   || '–' || strftime('%H:%M', ?2 / 1000, 'unixepoch', 'localtime')";
        let time: String = conn.query_row(sql, [e.start_ms, e.end_ms], |r| r.get(0))?;
        Ok(if e.all_day { "ganztägig".into() } else { time })
    };
    list.take(8).map(|(e, likely)| Ok(Choice { when: when(e)?, event: e.clone(), likely })).collect()
}

/// Hält die Zuordnung aktuell; läuft im Import nach jeder Runde.
pub struct Linker {
    access: Access,
    next: Instant,
}

impl Linker {
    pub fn new() -> Self {
        Linker { access: Access::NotAsked, next: Instant::now() }
    }

    /// `imported`: Es gibt neue oder geänderte Meetings. `true`: Es hat sich etwas geändert.
    pub fn run(&mut self, conn: &mut Connection, imported: bool) -> bool {
        let access = calendar::access();
        let was = std::mem::replace(&mut self.access, access);
        if access != Access::Granted || !(imported || access != was || Instant::now() >= self.next) {
            return access != was;
        }
        self.next = Instant::now() + Duration::from_secs(5 * 60);
        let linked = link_sure(conn, calendar::events).unwrap_or_else(|e| {
            eprintln!("Termine zuordnen: {e}");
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

    /// Meeting `m<i>`, am i-ten Tag, eine Stunde lang.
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
        }
    }

    fn get(conn: &Connection, id: &str) -> Meeting {
        db::meetings(conn).unwrap().into_iter().find(|m| m.id == id).unwrap()
    }

    /// Ordner von m1, m2, … als Zeichenkette, ohne Ordner `-`.
    fn map(conn: &Connection) -> String {
        let folders = folders(conn).unwrap();
        let name = |id: i64| folders.iter().find(|f| f.id == id).unwrap().name.clone();
        let list = db::meetings(conn).unwrap();
        list.iter().rev().map(|m| m.folder.map_or("-".into(), name)).collect()
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn folders_hold_meetings_and_deleting_one_keeps_them() {
        let mut conn = setup("ordner", 3);
        let a = create_folder(&conn, "  A ").unwrap();
        let b = create_folder(&conn, "B").unwrap();
        assert_eq!(create_folder(&conn, "a").unwrap(), a, "denselben Namen gibt es nur einmal");
        assert!(create_folder(&conn, " ").is_err());
        assert!(rename_folder(&mut conn, b, "A").is_err());

        let (_, placed) = place(&mut conn, &ids(&["m1", "m3"]), Some(a), Scope::Auto).unwrap();
        assert_eq!((placed, map(&conn).as_str()), (Placed::Meetings, "A-A"));
        let (back, _) = place(&mut conn, &ids(&["m1", "m2"]), Some(b), Scope::Auto).unwrap();
        assert_eq!(map(&conn), "BBA", "ein Meeting liegt nur in einem Ordner");
        undo(&mut conn, &back).unwrap();
        assert_eq!(map(&conn), "A-A");
        db::save(&mut conn, &recording(1)).unwrap();
        assert_eq!(map(&conn), "A-A", "ein Import ändert nichts");

        rename_folder(&mut conn, a, "Kunde Nordwind").unwrap();
        assert_eq!(hits(&conn, "Nordwind"), 2, "auch unter dem Ordner zu finden");
        let back = delete_folder(&mut conn, a).unwrap();
        assert_eq!((map(&conn).as_str(), hits(&conn, "Nordwind")), ("---", 0));
        undo(&mut conn, &back).unwrap();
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
        assert_eq!((placed, map(&conn).as_str()), (Placed::Series, "AAB-"), "die Ausnahme bleibt");
        undo(&mut conn, &back).unwrap();
        assert_eq!(map(&conn), "--B-");

        place(&mut conn, &ids(&["m1"]), Some(a), Scope::Auto).unwrap();
        link(&mut conn, "m4", Some(&event(4, Some("s"))), false).unwrap();
        assert_eq!(map(&conn), "AABA", "ein künftiger Termin landet von selbst dort");
        let (_, placed) = place(&mut conn, &ids(&["m2"]), None, Scope::Auto).unwrap();
        assert_eq!((placed, map(&conn).as_str()), (Placed::Exception, "A-BA"), "auch „kein Ordner“ ist eine Ausnahme");
        place(&mut conn, &ids(&["m2"]), Some(a), Scope::Auto).unwrap();
        let (_, placed) = place(&mut conn, &ids(&["m2"]), Some(b), Scope::Series).unwrap();
        assert_eq!((placed, map(&conn).as_str()), (Placed::Series, "BBBB"));

        let back = delete_folder(&mut conn, b).unwrap();
        assert_eq!(map(&conn), "----");
        undo(&mut conn, &back).unwrap();
        assert_eq!(map(&conn), "BBBB", "samt Serienregel");
    }

    #[test]
    fn sure_events_are_linked_and_the_users_choice_stays() {
        let mut conn = setup("termin", 3);
        // m2 passt auf zwei gleichzeitige Termine, m3 auf keinen.
        let other = Event { id: "x".into(), title: "Beete planen".into(), ..event(2, None) };
        let events = |_, _| Ok(vec![event(1, Some("s")), event(2, None), other.clone()]);
        assert!(link_sure(&mut conn, events).unwrap());
        let m = get(&conn, "m1");
        assert_eq!((m.title.as_str(), m.series.as_deref()), ("Garten Jour fixe", Some("s")));
        assert_eq!((m.event.as_deref(), m.attendees), (Some("e1"), ids(&["Anna Beispiel"])));
        assert_eq!((get(&conn, "m2").event, get(&conn, "m3").event), (None, None));
        assert_eq!((hits(&conn, "Jour"), hits(&conn, "Beispiel")), (1, 1));
        assert!(!link_sure(&mut conn, events).unwrap(), "nichts mehr zu tun");

        // Vorrang der Titel: eigener vor KI vor Termin.
        db::begin_summary(&conn, "m1", 1).unwrap();
        db::finish_summary(&mut conn, "m1", "", Some("Hochbeet"), "", false).unwrap();
        assert_eq!(
            (get(&conn, "m1").title.as_str(), get(&conn, "m1").planned.unwrap().as_str()),
            ("Hochbeet", "Garten Jour fixe")
        );
        db::rename_meeting(&mut conn, "m1", "Mein Titel").unwrap();
        assert_eq!(get(&conn, "m1").title, "Mein Titel");

        link(&mut conn, "m1", None, true).unwrap();
        assert!(!link_sure(&mut conn, events).unwrap(), "„Kein Termin“ bleibt");
        link(&mut conn, "m1", Some(&event(1, Some("s"))), false).unwrap();
        assert_eq!(get(&conn, "m1").event, None);
        link(&mut conn, "m1", Some(&Event { title: "Andere Runde".into(), ..event(9, None) }), true).unwrap();
        db::save(&mut conn, &recording(1)).unwrap();
        assert_eq!(get(&conn, "m1").planned.as_deref(), Some("Andere Runde"));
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
        assert!(hex(&mut conn, &["angebot"]).is_empty(), "Entferntes kommt nicht wieder");
    }
}
