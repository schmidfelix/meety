//! Meetings and folders without AI, and the only way to Claude for everything else.
//!
//! `meetings.no_ai` is what counts, for a recording that is no meeting yet `notes.no_ai`: 1 set there, 2 because of
//! the folder. A meeting keeps its mark when it leaves such a folder or the folder is deleted, so that nothing gets out
//! by being moved; only turning AI on again removes it. The MCP server never shows these meetings, see `db::briefs`.

use std::collections::HashSet;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use rune::Tx;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::db::{self, Result};
use crate::ui::State;
use crate::{ai, filing};

pub const OFF: &str = "AI is turned off for this meeting.";
const CHANGED: &str = "AI was turned off for a meeting while Claude was at work, so the answer was dropped. Please try \
    again.";

/// How often a running call looks whether AI has been turned off meanwhile.
const LOOK: Duration = Duration::from_millis(200);

/// Only `ask` makes these, and the call to Claude takes nothing else.
pub struct Checked<'a>(ai::Request<'a>);

impl<'a> Deref for Checked<'a> {
    type Target = ai::Request<'a>;
    fn deref(&self) -> &ai::Request<'a> {
        &self.0
    }
}

type Answer = std::result::Result<String, String>;
type Call<'c> = dyn Fn(&Checked, &AtomicBool, &mut dyn FnMut(ai::Event)) -> Answer + 'c;

/// Whose content a request has.
pub struct About<'a> {
    /// Meetings, recordings or notes that are in the text itself.
    pub meetings: &'a [String],
    /// Where they belong, if that is known in another way than by filing.
    pub folder: Option<i64>,
    /// Also what is open to AI in general: names of folders, or tools that look into the meetings.
    pub others: bool,
    /// The user wants this one call although AI is off.
    pub confirmed: bool,
}

/// Asks Claude unless AI is off for something in the request. If it is turned off before the answer is there, the call
/// ends and the answer is dropped. `OFF` and `CHANGED` are no errors of the network or the account.
pub fn ask(
    call: &Call,
    conn: &Connection,
    about: &About,
    request: ai::Request,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(ai::Event),
) -> Answer {
    let marked = |conn: &Connection| marked(conn).map_err(|e| e.to_string());
    let before = marked(conn)?;
    let check = |now: &HashSet<String>| {
        let off = about.meetings.iter().any(|m| now.contains(m)) || about.folder.is_some_and(|f| now.contains(&key(f)));
        match about.confirmed {
            false if off => Err(OFF.to_owned()),
            false if about.others && !now.is_subset(&before) => Err(CHANGED.to_owned()),
            _ => Ok(()),
        }
    };
    check(&before)?;
    let path = conn.path().map(str::to_owned);
    let answer = std::thread::scope(|scope| {
        let (running, over) = channel::<()>();
        scope.spawn(move || {
            let conn = path.and_then(|p| Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY).ok());
            // Without it, the check at the end still holds.
            let Some(conn) = conn else { return };
            while over.recv_timeout(LOOK) == Err(RecvTimeoutError::Timeout) {
                if marked(&conn).is_ok_and(|now| check(&now).is_err()) {
                    return cancel.store(true, Ordering::Relaxed);
                }
            }
        });
        let answer = call(&Checked(request), cancel, on_event);
        drop(running);
        answer
    });
    check(&marked(conn)?)?;
    answer
}

/// The answer was refused or dropped here, so nothing is wrong.
pub fn is_refusal(error: &str) -> bool {
    [OFF, CHANGED].contains(&error)
}

fn key(folder: i64) -> String {
    format!("folder/{folder}")
}

/// Ids of the meetings and notes without AI, and the `key` of such folders.
pub fn marked(conn: &Connection) -> Result<HashSet<String>> {
    let mut q = conn.prepare_cached(
        "SELECT id FROM meetings WHERE no_ai UNION SELECT id FROM notes WHERE no_ai
         UNION SELECT 'folder/' || id FROM folders WHERE no_ai",
    )?;
    Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

pub fn is_off(conn: &Connection, id: &str) -> Result<bool> {
    Ok(marked(conn)?.contains(id))
}

/// Everything in a folder without AI is without it as well. Has to follow every change of what is where, which
/// `db::index_filing` sees to. Returns the meetings that are so from now on.
pub fn follow(conn: &Connection) -> Result<Vec<String>> {
    let folders = "(SELECT id FROM folders WHERE no_ai)";
    conn.execute(&format!("UPDATE notes SET no_ai = 2 WHERE NOT no_ai AND folder_id IN {folders}"), [])?;
    let sql = format!("UPDATE meetings SET no_ai = 2 WHERE NOT no_ai AND {} IN {folders} RETURNING id", db::FOLDER);
    let mut q = conn.prepare(&sql)?;
    Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

fn begin(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?)
}

/// Turns AI off or on again for one meeting, also for a recording, a draft or the notes for an event. It can’t be on
/// inside a folder without AI. On again, the AI does by itself what it has not done yet.
pub fn set_meeting(conn: &Connection, id: &str, off: bool) -> Result<()> {
    let tx = begin(conn)?;
    let sql = format!(
        "SELECT name FROM folders WHERE no_ai AND id = coalesce(
             (SELECT {} FROM meetings WHERE id = ?1), (SELECT folder_id FROM notes WHERE id = ?1))",
        db::FOLDER
    );
    let folder: Option<String> = tx.query_row(&sql, [id], |r| r.get(0)).optional()?;
    if let (Some(name), false) = (folder, off) {
        return Err(format!("AI is turned off for everything in “{name}”.").into());
    }
    if tx.execute("UPDATE meetings SET no_ai = ?2 WHERE id = ?1", params![id, off])? == 0 {
        tx.execute(
            "INSERT INTO notes (id, no_ai) VALUES (?1, ?2) ON CONFLICT (id) DO UPDATE SET no_ai = excluded.no_ai",
            params![id, off],
        )?;
    }
    Ok(tx.commit()?)
}

/// The same for a folder and all that is in it. Meetings where the user turned AI off themselves stay without it, and
/// so do those that have left the folder.
pub fn set_folder(conn: &Connection, id: i64, off: bool) -> Result<()> {
    let tx = begin(conn)?;
    tx.execute("UPDATE folders SET no_ai = ?2 WHERE id = ?1", params![id, off])?;
    if off {
        follow(&tx)?;
    } else {
        tx.execute(&format!("UPDATE meetings SET no_ai = 0 WHERE no_ai = 2 AND {} = ?1", db::FOLDER), [id])?;
        tx.execute("UPDATE notes SET no_ai = 0 WHERE no_ai = 2 AND folder_id = ?1", [id])?;
    }
    Ok(tx.commit()?)
}

impl State {
    /// AI is off for the meeting, recording or notes with this id.
    pub fn no_ai(&self, id: &str) -> bool {
        let folder = |f: Option<i64>| self.folder(f).is_some_and(|f| f.no_ai);
        match self.meetings.iter().find(|m| m.id == id) {
            Some(m) => m.no_ai,
            None => {
                let open = self.open.as_ref().filter(|o| o.id == id);
                open.and_then(|o| o.written.as_ref()).is_some_and(|n| n.no_ai)
                    || self.event_of(id).is_some_and(|e| folder(e.folder))
            }
        }
    }

    /// For the switch of a meeting; on a page also during the recording and before it.
    pub fn set_no_ai(&mut self, id: String, off: bool) {
        self.switch(move |conn| set_meeting(conn, &id, off));
    }

    /// For the switch of a folder.
    pub fn set_folder_no_ai(&mut self, id: i64, off: bool) {
        self.switch(move |conn| set_folder(conn, id, off));
    }

    fn switch(&mut self, set: impl FnOnce(&Connection) -> Result<()> + Send + 'static) {
        let work = move |conn: &mut Connection| {
            set(conn)?;
            filing::library(conn)
        };
        self.change(work, |s: &mut State, library, _: &mut Tx| {
            s.set_library(library);
            s.load_steps();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{Attendee, Event, Reply};
    use crate::chat::{self, Ask, Reply as Said};
    use crate::filing::{Scope, place};
    use crate::hex::tests::temp_dir;
    use crate::jobs::{self, Wanted};
    use crate::steps::tests::click;
    use crate::ui::tests::{opened, wait};
    use crate::{actions, briefing, live, suggest};
    use std::path::Path;
    use std::sync::Mutex;

    /// Only in what is without AI.
    const RARE: &str = "Quastenflosser";
    const NOW: i64 = 1_780_272_000_000;
    const HOUR: i64 = 3_600_000;

    fn guest(name: &str) -> Attendee {
        Attendee { name: Some(name.into()), email: None, is_me: false, reply: Reply::Accepted }
    }

    fn event(id: &str, start_ms: i64) -> Event {
        Event {
            id: id.into(),
            series: Some("weekly".into()),
            title: format!("{RARE} weekly"),
            start_ms,
            end_ms: start_ms + HOUR,
            all_day: false,
            canceled: false,
            attendees: vec![guest(RARE)],
            link: None,
            calendar: "Work".into(),
            copies: vec![],
        }
    }

    fn add(conn: &mut Connection, id: &str, hours: i64, text: &str, summary: bool) {
        let mut m = db::tests::meeting(id, NOW - hours * HOUR);
        (m.title, m.default_title) = (format!("{text} call"), false);
        m.segments[0].text = format!("{text} is what this is about. ").repeat(20);
        db::save(conn, &m).unwrap();
        if summary {
            db::begin_summary(conn, id, 1).unwrap();
            db::finish_summary(conn, id, &format!("<p>- [ ] {text}</p>"), Some(text), text, false).unwrap();
        }
    }

    fn off(conn: &Connection) -> Vec<String> {
        let mut off: Vec<_> = marked(conn).unwrap().into_iter().collect();
        off.sort();
        off
    }

    fn summarize(conn: &mut Connection, wanted: &[(&str, bool)], ask: &Ask) {
        let (tx, requests) = channel();
        for (id, confirmed) in wanted {
            tx.send(Wanted { id: id.to_string(), confirmed: *confirmed }).unwrap();
        }
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(tx);
        });
        jobs::summarize(conn, &requests, ask, |_, _| {});
    }

    fn chat(conn: &Connection, dir: &Path, scope: &str, meeting: Option<&str>, folder: Option<i64>, ask: &Ask) -> Said {
        let id = live::micros();
        conn.execute("INSERT INTO chats VALUES (?1, ?2, ?3, ?4, 0)", params![id, scope, meeting, folder]).unwrap();
        // The first answer is from before AI was turned off.
        for (turn, answer) in [(id, Some(format!("{RARE} [secret@00:00]."))), (id + 1, None)] {
            conn.execute(
                "INSERT INTO turns (id, chat_id, question, answer) VALUES (?1, ?2, 'What now?', ?3)",
                params![turn, id, answer],
            )
            .unwrap();
        }
        let hex = Path::new("/nonexistent");
        chat::answer(conn, (dir, hex), (id, id + 1), ask, &AtomicBool::new(false), |_, _| {}).unwrap()
    }

    /// Every way to Claude there is. One that is new belongs in here as well, see the test below.
    #[test]
    fn nothing_without_ai_reaches_claude() {
        let dir = temp_dir("gate-all");
        let mut conn = db::open(&dir).unwrap();
        add(&mut conn, "secret", 2, RARE, true);
        add(&mut conn, "secret-new", 3, RARE, false);
        add(&mut conn, "secret-alone", 4, RARE, true);
        add(&mut conn, "secret-loose", 7, RARE, true);
        add(&mut conn, "open", 5, "Garden", true);
        add(&mut conn, "open-new", 6, "Garden", false);
        filing::link(&mut conn, "secret", Some(&event("past", NOW - 2 * HOUR)), true).unwrap();
        let garden = Event {
            series: None,
            title: "Garden plans".into(),
            attendees: vec![guest("Ben")],
            ..event("garden", NOW - 5 * HOUR)
        };
        filing::link(&mut conn, "open", Some(&garden), true).unwrap();
        filing::tag(&mut conn, &["secret-alone".into()], RARE, true).unwrap();
        live::save_notes(&conn, "secret-new", &format!("<p>{RARE}</p>")).unwrap();
        conn.execute("INSERT INTO suggestions (meeting_id, name) VALUES ('secret-alone', ?1)", [RARE]).unwrap();
        let folder = filing::create_folder(&conn, &format!("{RARE} Ltd")).unwrap();
        filing::set_field(&conn, folder, filing::Field::Context, Some(RARE)).unwrap();
        place(&mut conn, &["secret".into(), "secret-new".into()], Some(folder), Scope::Auto).unwrap();
        let mixed = filing::create_folder(&conn, "Mixed").unwrap();
        place(&mut conn, &["secret-alone".into()], Some(mixed), Scope::Auto).unwrap();
        set_folder(&conn, folder, true).unwrap();
        set_meeting(&conn, "secret-alone", true).unwrap();
        set_meeting(&conn, "secret-loose", true).unwrap();

        let count = std::sync::Arc::new(Mutex::new(0));
        let seen = count.clone();
        let asked = || std::mem::take(&mut *count.lock().unwrap());
        let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            let all = format!("{}\n{}\n{:?}", r.system, r.input, r.mcp.as_ref().map(|m| m.config));
            assert!(!all.contains(RARE), "{all}");
            // The chat about one meeting names its own guests, and only those.
            assert!(r.mcp.is_some() || !all.contains("<question>") || all.contains("Invited: Ben\n"), "{all}");
            *seen.lock().unwrap() += 1;
            Ok("[]".into())
        };
        summarize(&mut conn, &[("secret", false), ("secret-new", false)], &ask);
        assert_eq!(asked(), 1, "only the open one");
        while suggest::suggest(&mut conn, &ask).unwrap() {}
        assert!(asked() > 0);
        for id in ["secret", "secret-new", "secret-alone"] {
            actions::suggest(&mut conn, &ask, id, NOW).unwrap();
            assert!(actions::request(&conn, id).is_err());
        }
        assert_eq!(asked(), 0);
        while let Some(id) = actions::next(&conn, NOW, true).unwrap() {
            actions::suggest(&mut conn, &ask, &id, NOW).unwrap();
        }
        assert_eq!(asked(), 2);
        let next = event("next", NOW + HOUR);
        let (upcoming, history) = briefing::gather(&conn, std::slice::from_ref(&next), NOW).unwrap().remove(0);
        assert_eq!(upcoming.meetings, ["secret"], "to-dos need no AI");
        assert!(!upcoming.pending && !upcoming.todos.is_empty());
        briefing::write(&mut conn, &ask, &next, &history).unwrap();
        assert_eq!(asked(), 0);
        for (scope, meeting, folder, answered) in [
            ("all", None, None, true),
            ("folder", None, Some(mixed), true),
            ("folder", None, Some(folder), false),
            ("meeting", Some("open"), None, true),
            ("meeting", Some("secret"), None, false),
            ("meeting", Some("secret-alone"), None, false),
        ] {
            let reply = chat(&conn, &dir, scope, meeting, folder, &ask);
            assert_eq!(matches!(reply, Said::Answer(_)), answered, "{scope} {meeting:?}: {reply:?}");
            assert_eq!(asked(), usize::from(answered));
        }
        assert!(db::briefs(&conn, "", "~").unwrap().iter().all(|m| m.id.starts_with("open")), "the MCP server");
    }

    /// `ai::run` and `ai::bare` are the only ways to start Claude. `Checked` can’t be made elsewhere, so whoever calls
    /// Claude with it went through `ask`.
    #[test]
    fn every_way_to_claude_is_known() {
        let of = |needle: &str| {
            let mut found = Vec::new();
            for file in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("src")).unwrap() {
                let path = file.unwrap().path();
                let code = std::fs::read_to_string(&path).unwrap();
                let code = code.split("\nmod tests {").next().unwrap();
                if code.contains(needle) {
                    found.push(path.file_stem().unwrap().to_str().unwrap().to_owned());
                }
            }
            found.sort();
            found
        };
        assert_eq!(of("find_cli(\"claude\")"), ["ai"]);
        assert_eq!(of("ai::run("), ["jobs"], "in `ask_claude`");
        assert_eq!(of("ai::bare("), ["connectors"], "asks which services are there, without any content");
        assert_eq!(of("jobs::ask_claude"), ["main", "quality"], "the second only in tests, with made-up meetings");
        let known = ["actions", "briefing", "chat", "jobs", "suggest"];
        assert_eq!(of("gate::ask("), known, "a new one has to be in `nothing_without_ai_reaches_claude` as well");
        assert_eq!(of("db::briefs("), ["mcp"], "what other programs get to see");
    }

    #[test]
    fn a_running_call_ends_when_ai_is_turned_off() {
        let dir = temp_dir("gate-running");
        let mut conn = db::open(&dir).unwrap();
        add(&mut conn, "m", 2, "Garden", false);
        add(&mut conn, "other", 3, "Pond", true);
        let folder = filing::create_folder(&conn, "Client").unwrap();
        set_folder(&conn, folder, true).unwrap();
        let ways: [fn(&mut Connection, i64); 2] = [
            |conn, _| set_meeting(conn, "m", true).unwrap(),
            |conn, folder| _ = place(conn, &["m".into()], Some(folder), Scope::Auto).unwrap(),
        ];
        for way in ways {
            let (path, stopped) = (dir.clone(), Mutex::new(0));
            let ask = move |_: &Checked, cancel: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                way(&mut db::open(&path).unwrap(), folder);
                for _ in 0..500 {
                    if cancel.load(Ordering::Relaxed) {
                        *stopped.lock().unwrap() += 1;
                        // Too late to stop, so there is an answer all the same.
                        return Ok("TITLE: Late\n\n- Late".into());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("goes on");
            };
            let reply = chat(&conn, &dir, "all", None, None, &ask);
            assert_eq!(reply, Said::Failed(CHANGED.into()), "it may have read the meeting");
            set_meeting(&conn, "m", false).unwrap_or_else(|_| {
                place(&mut conn, &["m".into()], None, Scope::Auto).unwrap();
                set_meeting(&conn, "m", false).unwrap();
            });
            summarize(&mut conn, &[], &ask);
            let s = db::summary(&conn, "m").unwrap();
            assert!(s.html.is_none() && s.error.is_none() && !s.pending, "{s:?}");
            assert_eq!(db::title(&conn, "m").unwrap().unwrap(), "Garden call");
            place(&mut conn, &["m".into()], None, Scope::Auto).unwrap();
            set_meeting(&conn, "m", false).unwrap();
            assert!(db::summary(&conn, "m").unwrap().pending, "now the AI may");
        }
    }

    #[test]
    fn a_confirmed_summary_is_the_only_exception() {
        let mut conn = db::open(&temp_dir("gate-once")).unwrap();
        add(&mut conn, "m", 2, "Garden", false);
        set_meeting(&conn, "m", true).unwrap();
        let calls = std::sync::Arc::new(Mutex::new(0));
        let count = calls.clone();
        let ask = move |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            *count.lock().unwrap() += 1;
            Ok("TITLE: Beds\n\n- Seeds".into())
        };
        summarize(&mut conn, &[("m", true)], &ask);
        assert_eq!((*calls.lock().unwrap(), db::title(&conn, "m").unwrap().as_deref()), (1, Some("Beds")));
        summarize(&mut conn, &[("m", false)], &ask);
        assert_eq!(actions::next(&conn, NOW, true).unwrap(), None);
        assert!(*calls.lock().unwrap() == 1 && is_off(&conn, "m").unwrap());
    }

    #[test]
    fn moving_or_deleting_lets_nothing_out() {
        let mut conn = db::open(&temp_dir("gate-moving")).unwrap();
        for (i, id) in ["a", "b", "c", "own"].into_iter().enumerate() {
            add(&mut conn, id, i as i64, "Garden", false);
        }
        for id in ["b", "c"] {
            filing::link(&mut conn, id, Some(&event(id, NOW - HOUR)), true).unwrap();
        }
        let closed = filing::create_folder(&conn, "Closed").unwrap();
        let other = filing::create_folder(&conn, "Other").unwrap();
        set_folder(&conn, closed, true).unwrap();
        let mark = key(closed);
        assert_eq!(off(&conn), [mark.as_str()]);

        // In, also with the whole series, and back with undo.
        let (undo, _) = place(&mut conn, &["a".into(), "b".into()], Some(closed), Scope::Auto).unwrap();
        assert_eq!(off(&conn), ["a", "b", "c", &mark]);
        assert!(set_meeting(&conn, "a", false).is_err(), "the folder counts");
        filing::undo(&mut conn, &undo).unwrap();
        assert_eq!(off(&conn), [mark.as_str()]);

        // Out, elsewhere, or without the folder: it stays.
        place(&mut conn, &["a".into(), "b".into()], Some(closed), Scope::Auto).unwrap();
        place(&mut conn, &["a".into()], Some(other), Scope::Auto).unwrap();
        assert_eq!(off(&conn), ["a", "b", "c", &mark]);
        let undo = filing::delete_folder(&mut conn, closed).unwrap();
        assert_eq!(off(&conn), ["a", "b", "c"]);
        filing::undo(&mut conn, &undo).unwrap();
        assert_eq!(off(&conn), ["a", "b", "c", &mark]);
        // A new one in the series, and one the user turned off.
        add(&mut conn, "d", 9, "Garden", false);
        filing::link(&mut conn, "d", Some(&event("d", NOW - HOUR)), false).unwrap();
        assert_eq!(off(&conn), ["a", "b", "c", "d", &mark]);
        place(&mut conn, &["own".into()], Some(closed), Scope::Auto).unwrap();
        set_meeting(&conn, "own", true).unwrap();
        assert_eq!(off(&conn), ["a", "b", "c", "d", &mark, "own"]);
        // On again for what is in there.
        set_folder(&conn, closed, false).unwrap();
        assert_eq!(off(&conn), ["a", "own"]);
        set_meeting(&conn, "a", false).unwrap();
        assert_eq!(off(&conn), ["own"]);
    }

    #[test]
    fn a_recording_hands_it_over_to_its_meeting() {
        let mut conn = db::open(&temp_dir("gate-recording")).unwrap();
        let folder = filing::create_folder(&conn, "Closed").unwrap();
        // During the recording, or before Hex has given it an id.
        set_meeting(&conn, "r1", true).unwrap();
        set_meeting(&conn, "draft-1", true).unwrap();
        live::adopt_draft(&conn, "draft-1", "r2").unwrap();
        // It has notes of its own already.
        set_meeting(&conn, "draft-2", true).unwrap();
        live::save_notes(&conn, "r3", "<p>x</p>").unwrap();
        assert!(!live::adopt_draft(&conn, "draft-2", "r3").unwrap());
        // For an event, and one Hex recorded by itself.
        set_meeting(&conn, "event-e4", true).unwrap();
        live::save_notes(&conn, "r4", "<p>x</p>").unwrap();
        live::adopt_draft(&conn, "event-e4", "r4").unwrap();
        set_meeting(&conn, "event-e5", true).unwrap();
        // Started from a folder that is gone before the import.
        set_folder(&conn, folder, true).unwrap();
        live::begin(&conn, "r6", Some(folder), None).unwrap();
        filing::delete_folder(&mut conn, folder).unwrap();
        // Turned on again.
        set_meeting(&conn, "r7", true).unwrap();
        set_meeting(&conn, "r7", false).unwrap();
        for i in 1..=7 {
            let id = format!("r{i}");
            if i != 5 {
                assert_eq!(is_off(&conn, &id).unwrap(), i != 7, "{id}");
            }
            add(&mut conn, &id, i, "Garden", false);
            filing::link(&mut conn, &id, Some(&event(&format!("e{i}"), NOW)), false).unwrap();
            assert_eq!(is_off(&conn, &id).unwrap(), i != 7, "{id}");
        }
        // Once handed over, the next import does not bring it back.
        set_meeting(&conn, "r1", false).unwrap();
        add(&mut conn, "r1", 1, "Pond", false);
        assert!(!is_off(&conn, "r1").unwrap());
        assert_eq!(db::next_pending(&conn).unwrap().as_deref(), Some("r1"));
    }

    #[test]
    fn a_click_on_summarize_asks_first() {
        let (mut rt, _dir, say) = opened("gate-ui", "Text");
        rt.update(|s, _| s.set_no_ai("m1".into(), true));
        wait(&mut rt, |s| s.no_ai("m1"));
        rt.update(|s, tx| s.regenerate(true, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.asked.is_empty() && rt.state.open.as_ref().unwrap().overlay.is_some());
        click(&mut rt, "confirm");
        assert!(rt.state.asked.contains("m1"));
        say.send("TITLE: A\n\n- Anyway").unwrap();
        wait(&mut rt, |s| s.open.as_ref().unwrap().doc.text.starts_with("Anyway"));
        assert!(rt.state.no_ai("m1"));
        // The same for a folder.
        rt.update(|s, _| {
            s.change(|conn| filing::create_folder(conn, "Client"), |s, id, _| s.set_folder_no_ai(id, true))
        });
        wait(&mut rt, |s| s.manage.folders.iter().any(|f| f.no_ai));
        // A question gets no answer.
        rt.update(|s, tx| _ = s.ask_for("What?".into(), tx));
        wait(&mut rt, |s| s.chats().count() == 1 && !s.talk().unwrap().answered());
    }
}
