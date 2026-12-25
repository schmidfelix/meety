//! Meetings and folders without AI, and the only way to an AI for everything else.
//!
//! The table `no_ai` is what counts, for meetings as well as for recordings and notes that are none yet: by id, so it
//! holds whatever happens to the rest. A meeting stays in there when it leaves a folder without AI or the folder is
//! deleted, so that nothing gets out by being moved; only turning AI on again takes it out. The MCP server never shows
//! these meetings, see `db::briefs`.

use std::collections::HashSet;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use rune::{El, Icon, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, Kit, MenuItem, Placement};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::ai::Choice;
use crate::db::{self, Result};
use crate::detail::{self, line_icon};
use crate::filing::Folder;
use crate::manage::{Note, Place};
use crate::ui::{BODY, State};
use crate::{ai, calendar, filing, live};

pub const OFF: &str = "This meeting is not sent to the AI.";
const EARLIER: &str = "An earlier meeting this is about is not sent to the AI.";
/// The user has chosen another AI meanwhile. The one that was at work gets nothing more.
pub const SWITCHED: &str = "Another AI was chosen while this one was at work. Please try again.";
const CHANGED: &str = "A meeting was excluded from the AI while it was at work, so the answer was dropped. Please try \
    again.";

/// How often a running call looks whether AI has been turned off meanwhile.
const LOOK: Duration = Duration::from_millis(200);

/// Only `ask` makes these, and the call to the AI takes nothing else. With the choice as it was right before the call.
pub struct Checked<'a> {
    request: ai::Request<'a>,
    pub to: Choice,
}

impl<'a> Deref for Checked<'a> {
    type Target = ai::Request<'a>;
    fn deref(&self) -> &ai::Request<'a> {
        &self.request
    }
}

type Answer = std::result::Result<String, String>;
type Call<'c> = dyn Fn(&Checked, &AtomicBool, &mut dyn FnMut(ai::Event)) -> Answer + 'c;

/// Whose content a request has.
pub struct About<'a> {
    /// Meetings, recordings or notes that are in the text itself, first the one it is about.
    pub meetings: &'a [String],
    /// Where they belong, if that is known in another way than by filing.
    pub folder: Option<i64>,
    /// Also what is open to AI in general: names of folders, or tools that look into the meetings. What was `marked`
    /// before any of it was read.
    pub others: Option<&'a HashSet<String>>,
    /// The user wants this one call although AI is off.
    pub confirmed: bool,
}

/// Asks the chosen AI unless AI is off for something in the request. If it is turned off before the answer is there, the
/// call ends and the answer is dropped. It also ends if another AI is chosen, though an answer that is there by then
/// counts. `OFF`, `CHANGED` and `SWITCHED` are no errors of the network or the account.
pub fn ask(
    call: &Call,
    conn: &Connection,
    about: &About,
    request: ai::Request,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(ai::Event),
) -> Answer {
    let marked = |conn: &Connection| marked(conn).map_err(|e| e.to_string());
    let check = |now: &HashSet<String>| {
        let off = |m: &String| now.contains(m);
        if about.confirmed {
            Ok(())
        } else if about.meetings.first().is_some_and(off) || about.folder.is_some_and(|f| off(&key(f))) {
            Err(OFF.to_owned())
        } else if about.meetings.iter().any(off) {
            Err(EARLIER.to_owned())
        } else if about.others.is_some_and(|before| !now.is_subset(before)) {
            Err(CHANGED.to_owned())
        } else {
            Ok(())
        }
    };
    check(&marked(conn)?)?;
    let to = Choice::of(conn).map_err(|e| e.to_string())?;
    let chosen = to.clone();
    let switched = &AtomicBool::new(false);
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
                if Choice::of(&conn).is_ok_and(|now| !now.is_same(&chosen)) {
                    // Unless the user has stopped it just before.
                    return switched.store(!cancel.swap(true, Ordering::Relaxed), Ordering::Relaxed);
                }
            }
        });
        let answer = call(&Checked { request, to }, cancel, on_event);
        drop(running);
        answer
    });
    check(&marked(conn)?)?;
    let stopped = answer.as_ref().is_err_and(|e| e == ai::CANCELLED);
    if stopped && switched.load(Ordering::Relaxed) { Err(SWITCHED.into()) } else { answer }
}

/// The answer was refused or dropped here, so nothing is wrong.
pub fn is_refusal(error: &str) -> bool {
    [OFF, EARLIER, CHANGED, SWITCHED].contains(&error)
}

pub fn key(folder: i64) -> String {
    format!("folder/{folder}")
}

/// Ids of the meetings and notes without AI, and the `key` of such folders.
pub fn marked(conn: &Connection) -> Result<HashSet<String>> {
    let mut q =
        conn.prepare_cached("SELECT id FROM no_ai UNION ALL SELECT 'folder/' || id FROM folders WHERE no_ai")?;
    Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

pub fn is_off(conn: &Connection, id: &str) -> Result<bool> {
    Ok(marked(conn)?.contains(id))
}

/// The folder of every meeting, and the one that notes without a meeting are headed for.
fn filed() -> String {
    format!(
        "SELECT id, {} AS folder FROM meetings UNION ALL
         SELECT id, coalesce(folder_id, (SELECT s.folder_id FROM series s
             WHERE instr(char(10) || event_series || char(10), char(10) || s.id || char(10)))) FROM notes
         WHERE id NOT IN (SELECT id FROM meetings)",
        db::FOLDER
    )
}

/// Everything in a folder without AI is without it as well. Has to follow every change of what is where, for meetings
/// `db::index_filing` sees to it. Returns what is so from now on.
pub fn follow(conn: &Connection) -> Result<Vec<String>> {
    let mut q = conn.prepare(&format!(
        "INSERT OR IGNORE INTO no_ai SELECT id, 1 FROM ({}) WHERE folder IN (SELECT id FROM folders WHERE no_ai)
         RETURNING id",
        filed()
    ))?;
    Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// What was said about notes goes along to the recording or meeting they belong to. It stays with them as well if they
/// stay themselves, and with an event, as that can be recorded in two parts.
pub fn hand_over(conn: &Connection, notes: &str, id: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO no_ai SELECT ?2, by_folder FROM no_ai WHERE id = ?1
         ON CONFLICT (id) DO UPDATE SET by_folder = min(by_folder, excluded.by_folder)",
        [notes, id],
    )?;
    conn.execute(
        "DELETE FROM no_ai WHERE id = ?1 AND id LIKE 'draft-%' AND id NOT IN (SELECT id FROM notes)",
        [notes],
    )?;
    Ok(())
}

/// The id of the notes for this event, or for one of its copies, if AI is off for them. There may be no notes.
pub fn of_event(conn: &Connection, event: &calendar::Event) -> Result<Option<String>> {
    let mut q = conn.prepare(
        "SELECT id, coalesce((SELECT event_id FROM notes WHERE notes.id = no_ai.id), substr(id, 7)) FROM no_ai
         WHERE id LIKE 'event-%'",
    )?;
    let all = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let all: Vec<(String, String)> = all.collect::<rusqlite::Result<_>>()?;
    Ok(all.into_iter().find(|(_, of)| event.is(of)).map(|(id, _)| id))
}

/// The same for a page: before its recording, an event counts whichever of its copies it was turned off for.
pub fn is_page_off(conn: &Connection, page: &str, event: Option<&calendar::Event>) -> Result<bool> {
    let event = event.filter(|_| live::is_event(page) || live::is_draft(page));
    Ok(is_off(conn, page)? || event.map_or(Ok(None), |e| of_event(conn, e))?.is_some())
}

fn begin(conn: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?)
}

/// Turns AI off or on again for one meeting, also for a recording, a draft or the notes for an event. It can’t be on
/// inside a folder without AI. On again, the AI does by itself what it has not done yet.
pub fn set_meeting(conn: &Connection, id: &str, off: bool) -> Result<()> {
    let tx = begin(conn)?;
    let sql = format!("SELECT name FROM folders WHERE no_ai AND id = (SELECT folder FROM ({}) WHERE id = ?1)", filed());
    let folder: Option<String> = tx.query_row(&sql, [id], |r| r.get(0)).optional()?;
    if let (Some(name), false) = (folder, off) {
        return Err(format!("Nothing in “{name}” is sent to the AI.").into());
    }
    match off {
        true => tx.execute("INSERT OR REPLACE INTO no_ai VALUES (?1, 0)", [id])?,
        false => tx.execute("DELETE FROM no_ai WHERE id = ?1", [id])?,
    };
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
        let sql = "DELETE FROM no_ai WHERE by_folder AND id IN";
        tx.execute(&format!("{sql} (SELECT id FROM ({}) WHERE folder = ?1)", filed()), [id])?;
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
                open.is_some_and(|o| o.no_ai) || self.event_of(id).is_some_and(|e| folder(e.folder))
            }
        }
    }

    /// For the switch of a meeting; on a page also during the recording and before it.
    pub fn set_no_ai(&mut self, id: String, off: bool) {
        let open = self.open.as_ref().filter(|o| o.id == id).and_then(|o| o.event.as_deref());
        let event = open.or(self.event_of(&id)).map(|u| u.event.clone());
        let event = event.filter(|_| !off && (live::is_event(&id) || live::is_draft(&id)));
        self.switch(move |conn| {
            set_meeting(conn, &id, off)?;
            // On again for all copies, or the next one would turn it off.
            while let Some(marked) = event.as_ref().map_or(Ok(None), |e| of_event(conn, e))? {
                conn.execute("DELETE FROM no_ai WHERE id = ?1", [marked])?;
            }
            Ok(())
        });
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
            // What is open may be no meeting yet.
            s.reload();
        });
    }

    /// The folder that settles it for a page.
    fn locked_by(&self, id: &str) -> Option<&Folder> {
        let event = || self.event_of(id).or(self.open.as_ref().filter(|o| o.id == id)?.event.as_deref());
        let folder = match self.meetings.iter().find(|m| m.id == id) {
            Some(m) => m.folder,
            None => event().and_then(|e| e.folder),
        };
        self.folder(folder).filter(|f| f.no_ai)
    }

    fn is_excluded(&self, what: &What) -> bool {
        match what {
            What::Page(id) => self.no_ai(id),
            What::Folder(id) => self.folder(Some(*id)).is_some_and(|f| f.no_ai),
        }
    }

    /// There is nothing to ask about what is shown.
    pub fn is_silent(&self) -> bool {
        match (&self.open, &self.manage.place) {
            (Some(open), _) => self.no_ai(&open.id),
            (None, Place::Folder(id)) => self.is_excluded(&What::Folder(*id)),
            (None, Place::All) => false,
        }
    }

    /// Out at once. Back in only after a question, as the AI then gets right away what is missing.
    fn exclude(&mut self, what: What, at: (f32, f32), tx: &mut Tx) {
        self.dismiss();
        tx.instant();
        if self.is_excluded(&what) {
            self.manage.allowing = Some((what, at));
            return;
        }
        let text = "No longer sent to the AI. What was sent before can’t be taken back.".into();
        self.note(Note { text, undo: None, instead: None, next: None, until: 0.0 }, tx);
        self.set(what, true);
    }

    fn set(&mut self, what: What, off: bool) {
        match what {
            What::Page(id) => self.set_no_ai(id, off),
            What::Folder(id) => self.set_folder_no_ai(id, off),
        }
    }
}

// Views

/// What the switch is for.
#[derive(Clone)]
pub enum What {
    /// A meeting, a recording, notes or an event.
    Page(String),
    Folder(i64),
}

pub static SIGN: Icon = line_icon(
    "no-ai",
    r#"<path d="M5.2 5.6Q3.7 7 1.5 8Q6 10 8 14.5Q9 12.3 10.4 10.8 M12.1 9.2Q13.2 8.5 14.5 8Q10 6 8 1.5Q7.5 2.7 6.9 3.6 M2.5 2.5L13.5 13.5" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);

/// The quiet sign for it.
pub fn sign(k: &Kit) -> El {
    icon(&SIGN, 14.0).color(k.c.icon_muted).label("Not sent to the AI").help("Not sent to the AI")
}

/// In the line below the title.
pub fn sign_of(s: &State, page: &str, k: &Kit) -> Option<El> {
    s.no_ai(page).then(|| sign(k).key("no-ai"))
}

/// In a menu; `at` is where the question opens.
pub fn menu_item(s: &State, what: What, at: (f32, f32)) -> MenuItem {
    let mut item = MenuItem::new("Never send to the AI").checked(s.is_excluded(&what));
    let mut locked = None;
    if let What::Page(id) = &what {
        (item, locked) = (item.icon(&SIGN), s.locked_by(id));
    }
    match locked {
        Some(f) => {
            let hint = format!("Set for the folder “{}”. You can change it there.", f.name);
            item.description("Set for the folder").on_select_tx(move |s: &mut State, tx: &mut Tx| s.hint(&hint, tx))
        }
        None => item.on_select_tx(move |s: &mut State, tx: &mut Tx| s.exclude(what.clone(), at, tx)),
    }
}

/// In the place of the field for questions.
pub fn instead_of_chat(s: &State, k: &Kit) -> El {
    let what = if s.open.is_some() { "Not sent to the AI" } else { "Nothing in this folder is sent to the AI" };
    let line = |line: String| text(line).font(BODY).color(k.c.text_muted).wrap();
    let lines = col()
        .shrink()
        .min_w(0.0)
        .child(line(format!("{what}, so there are no questions here.")))
        .children(s.elsewhere.map(|also| line(also.into()).key("elsewhere")));
    // Looked up for every page, as it may have changed in Hex meanwhile.
    let page = s.open.as_ref().map_or("", |o| &o.id);
    row()
        .key(format!("no-chat-{page}"))
        .w_full()
        .min_h(36.0)
        .gap(8.0)
        .py(7.0)
        .items_start()
        .child(sign(k).mt(4.0))
        .child(lines)
        .on_visible(|s: &mut State, visible, _: &mut Tx| {
            let Some(back) = s.back.as_ref().filter(|_| visible) else { return };
            let (app, hex) = (back.app.clone(), back.hex.clone());
            std::thread::spawn(move || {
                let also = hex.sends_elsewhere();
                app.update(move |s: &mut State, _: &mut Tx| s.elsewhere = also);
            });
        })
}

/// The question before something may be sent again.
pub fn allow_view(s: &State, (what, (x, y)): &(What, (f32, f32)), k: &Kit, glass: bool, layer: &mut Vec<El>) {
    let (title, about) = match what {
        What::Page(_) => (
            "Send this meeting to the AI again?".to_owned(),
            "Meety then does what is missing right away. For a summary it sends the transcript and your notes, and it may \
             suggest a folder and next steps.",
        ),
        What::Folder(id) => (
            format!("Send “{}” to the AI again?", s.folder(Some(*id)).map_or("", |f| &f.name)),
            "Meety then does what is missing right away: it sends the transcripts and notes of all meetings in this folder \
             without a summary. Meetings you excluded one by one stay out.",
        ),
    };
    let go = Button::new("Allow and send").variant(ButtonVariant::Contrast).on_press(|s: &mut State, tx: &mut Tx| {
        tx.instant();
        if let Some((what, _)) = s.manage.allowing.take() {
            s.set(what, false);
        }
    });
    let close = |s: &mut State, tx: &mut Tx| {
        tx.instant();
        s.manage.allowing = None;
    };
    let no = Button::new("Cancel").variant(ButtonVariant::Ghost).on_press(close).build(k);
    let line = |t: String| text(t).font(k.ty.ui).wrap().px(10.0);
    detail::popover("allow-ai", "Send to the AI again", k, glass)
        .on_close_tx(close)
        .at(*x, *y)
        .placement(if let What::Page(_) = what { Placement::BottomEnd } else { Placement::BottomStart })
        .width(320.0)
        .child(line(title).font(k.ty.ui_medium).color(k.c.text_base).pt(6.0))
        .child(line(about.into()).color(k.c.text_muted).py(6.0))
        .child(row().w_full().gap(6.0).justify_end().pt(4.0).child(no).child(go.build(k).key("allow")))
        .build_overlay(k, layer);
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
    use crate::trash::tests::{RARE as SECRET, dump, in_files};
    use crate::ui::tests::{opened, wait};
    use crate::{actions, briefing, suggest, summary, trash};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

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
            db::finish_summary(conn, id, &format!("<p>- [ ] {text}</p>"), Some(text), text, false, None).unwrap();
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

    /// Every way to the AI there is. One that is new belongs in here as well, see the test below.
    #[test]
    fn nothing_without_ai_reaches_one() {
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

    /// What the AI and Hex wrote. The notes, titles and chats of the user stay as they are, so they are not in here.
    #[test]
    fn nothing_of_a_removed_passage_is_left_after_cleaning_up() {
        for case in 0..16 {
            // With the user's own changes, with a new summary, while the passage could still come back, and with next
            // steps suggested in between.
            let [own, again, early, steps] = [1, 2, 4, 8].map(|bit| case & bit != 0);
            let dir = temp_dir(&format!("gate-passage-{case}"));
            let case = format!("own {own}, again {again}, early {early}, steps {steps}");
            let mut conn = db::open(&dir).unwrap();
            let mut m = db::tests::meeting("m1", NOW - 2 * HOUR);
            let first = m.segments.pop().unwrap();
            let line = |i: i64| db::NewSegment {
                start_ms: i * 60_000,
                end_ms: i * 60_000 + 1000,
                text: if i == 1 { SECRET.into() } else { "We talk about the garden. ".repeat(20) },
                ..first.clone()
            };
            m.segments = (0..3).map(line).collect();
            db::save(&mut conn, &m).unwrap();
            add(&mut conn, "m2", 5, "Garden", true);
            for (id, hours) in [("m1", 2), ("m2", 5)] {
                filing::link(&mut conn, id, Some(&event(id, NOW - hours * HOUR)), true).unwrap();
            }
            let finish = |conn: &mut Connection| {
                db::begin_summary(conn, "m1", 1).unwrap();
                let html = summary::document(&crate::ai::lines(&format!("- [x] {SECRET}"), "", 3, true), 1, &[0, 1, 2]);
                let html = summary::to_html(&html.0, &html.1);
                let wish = format!("{SECRET}\n{SECRET}");
                db::finish_summary(conn, "m1", &html, Some(SECRET), SECRET, false, Some(&wish)).unwrap();
            };
            finish(&mut conn);
            db::save_summary(&mut conn, "m1", "<p>Mine</p>").unwrap();
            finish(&mut conn);
            if !again {
                db::save_summary(&mut conn, "m1", "<p>Mine too</p>").unwrap();
            }
            db::ask(&conn, "m1", SECRET).unwrap();
            let card = |title: &str| {
                format!(r#"{{"kind":"reminder","title":"{title}","due_ms":null,"from":null,"until":null}}"#)
            };
            for (status, edited) in [("open", None), ("done", None), ("open", Some("Mine")), ("done", Some("Mine"))] {
                let sql = format!(
                    "INSERT INTO actions (meeting_id, state, status, kind, content, sources, edited)
                     SELECT meeting_id, {}, ?1, 'reminder', ?2, '[[1, 60000]]', ?3 FROM (SELECT 'm1' AS meeting_id)",
                    db::TRANSCRIPT_STATE
                );
                let edited = edited.map(|e| format!("[null,{}]", card(e)));
                conn.execute(&sql, params![status, card(SECRET), edited]).unwrap();
            }
            for sql in [
                "INSERT INTO suggestions (meeting_id, name) VALUES ('m1', ?1), ('m2', ?1)",
                "INSERT INTO name_offers VALUES ('m1', 'word', ?1, 'Ben', 'taken')",
                "INSERT INTO corrections VALUES ('m1', ?1, 'Ben'), ('m1', 'GARDEN', 'Gardens')",
                "INSERT INTO meet_lines VALUES ('m1', 60000, 61000, 1, ?1, 1)",
            ] {
                conn.execute(sql, [SECRET]).unwrap();
            }

            trash::remove_lines(&mut conn, "m1", 1, &[1], 1).unwrap();
            // Written while the old summary was still there.
            let sql = "INSERT INTO briefings VALUES ('next', ?2, '[\"m1\"]', '', 1, ?1)";
            conn.execute(sql, params![SECRET, NOW + HOUR]).unwrap();
            if !early {
                trash::purge(&mut conn, None).unwrap();
            }

            let count = std::sync::Arc::new(Mutex::new(0));
            let seen = count.clone();
            let asked = || std::mem::take(&mut *count.lock().unwrap());
            let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                let all = format!("{}\n{}", r.system, r.input);
                assert!(!all.contains('ǂ'), "{all}");
                *seen.lock().unwrap() += 1;
                Ok("[]".into())
            };
            if steps {
                actions::suggest(&mut conn, &ask, "m1", NOW).unwrap();
                assert_eq!(asked(), 1, "{case}");
            }
            if again {
                // As the button does.
                db::ask(&conn, "m1", "").unwrap();
                summarize(&mut conn, &[("m1", true)], &ask);
                assert_eq!(asked(), 1, "{case}");
            }
            assert!(trash::clean(&mut conn, "m1", own, !again).unwrap());
            trash::purge(&mut conn, None).unwrap();
            let gone = |conn: &Connection| {
                let left: Vec<_> = dump(conn).into_iter().filter(|r| r.contains('ǂ')).collect();
                assert!(left.is_empty(), "{case}: {left:?}");
            };
            gone(&conn);
            let mine = dump(&conn).iter().filter(|r| r.contains("Mine")).count();
            // The versions, their place in the search index and two cards.
            assert_eq!(mine > 0, !own, "{case}: {mine}");
            assert_eq!(crate::spelling::corrections(&conn, "m1").unwrap().len(), 1, "the other word is still there");

            assert!(suggest::suggest(&mut conn, &ask).unwrap());
            assert_eq!(asked(), 1, "{case}");
            actions::suggest(&mut conn, &ask, "m1", NOW).unwrap();
            assert_eq!(asked(), 1, "{case}");
            let next = event("next", NOW + HOUR);
            let (_, history) = briefing::gather(&conn, std::slice::from_ref(&next), NOW).unwrap().remove(0);
            briefing::write(&mut conn, &ask, &next, &history).unwrap();
            assert_eq!(asked(), 1, "{case}");
            for (scope, meeting) in [("meeting", Some("m1")), ("all", None)] {
                chat(&conn, &dir, scope, meeting, None, &ask);
                assert_eq!(asked(), 1, "{case}");
            }
            for m in db::briefs(&conn, "", "~").unwrap() {
                let all = [Some(m.title), m.html, m.planned, m.folder].into_iter().flatten().collect::<String>();
                assert!(!all.contains('ǂ'), "{case}, the MCP server: {all}");
            }
            gone(&conn);
            trash::tidy(&conn).unwrap();
            assert!(!in_files(&dir), "{case}");
        }
    }

    /// `ai::run` and `ai::bare` are the only ways to an AI, whichever it is. `Checked` can’t be made elsewhere, so
    /// whoever calls one with it went through `ask`. `ai::check` has nothing in it from the user.
    #[test]
    fn every_way_to_an_ai_is_known() {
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
        assert_eq!(of("ai::run("), ["jobs"], "in `ask_ai`");
        assert_eq!(of("find_cli(\"codex\")"), ["codex"]);
        assert_eq!(of("find_cli(\"opencode\")"), ["opencode"]);
        assert_eq!(of("codex::run("), ["ai"]);
        assert_eq!(of("opencode::run("), ["ai"]);
        assert_eq!(of("endpoint::run("), ["ai"], "in `ai::run`");
        assert_eq!(of("\"/usr/bin/curl\""), ["endpoint"]);
        assert_eq!(of("ai::bare("), ["connectors"], "asks which services are there, without any content");
        assert_eq!(of("jobs::ask_ai"), ["main", "quality"], "the second only in tests, with made-up meetings");
        let known = ["actions", "briefing", "chat", "jobs", "suggest"];
        assert_eq!(of("gate::ask("), known, "a new one has to be in `nothing_without_ai_reaches_one` as well");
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

    /// What is running ends, what waits goes to the new one, and what the old one has done stays done.
    #[test]
    fn a_new_ai_gets_what_is_left_and_the_old_one_nothing_more() {
        use crate::ai::{Choice, Which};
        use crate::endpoint::Endpoint;
        let dir = temp_dir("gate-switched");
        let mut conn = db::open(&dir).unwrap();
        for (i, id) in ["done", "running", "waiting"].into_iter().enumerate() {
            add(&mut conn, id, i as i64 + 2, "Garden", i == 0);
        }
        let endpoint = Endpoint { address: "https://ai.nordwind.example/v1".into(), ..Default::default() };
        let new = Choice { which: Which::Endpoint, endpoint, ..Default::default() };
        let (path, to, asked) = (dir.clone(), new, Arc::new(Mutex::new(Vec::new())));
        let calls = asked.clone();
        let ask = move |request: &Checked, cancel: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            calls.lock().unwrap().push(request.to.which);
            if request.to.which == Which::Claude {
                to.save(&db::open(&path).unwrap()).unwrap();
                while !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Err(ai::CANCELLED.into());
            }
            Ok("TITLE: New\n\n- New".into())
        };
        summarize(&mut conn, &[], &ask);
        assert_eq!(asked.lock().unwrap()[..], [Which::Claude, Which::Endpoint, Which::Endpoint]);
        assert!(db::all_pending(&conn).unwrap().is_empty());
        assert!(db::summary(&conn, "done").unwrap().html.unwrap().contains("Garden"), "not once more");

        // In the chat, the user decides whether to ask again. And who was asked about one meeting is asked again.
        Choice::default().save(&conn).unwrap();
        assert_eq!(chat(&conn, &dir, "all", None, None, &ask), Said::Failed(SWITCHED.into()));
        Choice::default().save(&conn).unwrap();
        set_meeting(&conn, "running", true).unwrap();
        asked.lock().unwrap().clear();
        summarize(&mut conn, &[("running", true)], &ask);
        assert_eq!(asked.lock().unwrap()[..], [Which::Claude]);
    }

    /// Summaries that failed without network are caught up on by themselves, but not where AI was turned off since.
    #[test]
    fn catching_up_leaves_out_what_is_without_ai() {
        let mut conn = db::open(&temp_dir("gate-catching-up")).unwrap();
        let closed = filing::create_folder(&conn, "Closed").unwrap();
        set_folder(&conn, closed, true).unwrap();
        let ids = ["open", "single", "moved", "series", "back", "late"];
        for (i, id) in ids.into_iter().enumerate() {
            add(&mut conn, id, i as i64, &format!("{id}-text"), false);
            // Fails without network, one run each as the queue pauses.
            db::begin_summary(&conn, id, 1).unwrap();
            db::fail_summary(&conn, id, "No connection to Claude.").unwrap();
        }
        assert_eq!(db::all_pending(&conn).unwrap().len(), ids.len());
        // Each way of turning it off: itself, moved, by its series, deleted and brought back.
        set_meeting(&conn, "single", true).unwrap();
        place(&mut conn, &["moved".into()], Some(closed), Scope::Single).unwrap();
        filing::link(&mut conn, "series", Some(&event("series", NOW - HOUR)), true).unwrap();
        place(&mut conn, &["series".into()], Some(closed), Scope::Series).unwrap();
        crate::trash::delete(&mut conn, &["back".into()], 1).unwrap();
        crate::trash::restore(&mut conn, 1).unwrap();
        place(&mut conn, &["back".into()], Some(closed), Scope::Single).unwrap();

        let (path, asked) =
            (Path::new(conn.path().unwrap()).parent().unwrap().to_owned(), std::sync::Arc::new(Mutex::new(vec![])));
        let log = asked.clone();
        let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            log.lock().unwrap().push(r.input.to_owned());
            // Turned off just before its turn, or while others are at work.
            set_meeting(&db::open(&path).unwrap(), "late", true).unwrap();
            Ok("TITLE: Done\n\n- Done".into())
        };
        summarize(&mut conn, &[], &ask);
        let asked = asked.lock().unwrap();
        assert!(asked.len() == 1 && asked[0].contains("open-text"), "{asked:?}");
        assert!(ids[1..].iter().all(|id| !asked[0].contains(&format!("{id}-text"))));
        assert!(db::all_pending(&conn).unwrap().is_empty());
        for id in &ids[1..] {
            assert_eq!(db::summary(&conn, id).unwrap().html, None, "{id}");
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

    type Sent = std::sync::Arc<Mutex<Vec<String>>>;

    /// Notes what is sent.
    fn listener() -> (Sent, Box<Ask>) {
        let sent = Sent::default();
        let to = sent.clone();
        let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            to.lock().unwrap().push(format!("{}\n{}", r.system, r.input));
            Ok("[]".into())
        };
        (sent, Box::new(ask))
    }

    #[test]
    fn it_does_not_depend_on_the_notes() {
        let mut conn = db::open(&temp_dir("gate-notes")).unwrap();
        // "Use notes" on the page of a finished meeting, with and without any text.
        for (id, text) in [("m1", true), ("m2", false)] {
            add(&mut conn, id, 2, RARE, false);
            if text {
                live::save_notes(&conn, "event-e", &format!("<p>{RARE}</p>")).unwrap();
            }
            set_meeting(&conn, "event-e", true).unwrap();
            live::adopt_draft(&conn, "event-e", id).unwrap();
        }
        assert!(db::briefs(&conn, "", "~").unwrap().is_empty(), "the MCP server");
        assert_eq!(db::next_pending(&conn).unwrap(), None);
        let (sent, ask) = listener();
        summarize(&mut conn, &[], &*ask);
        assert!(sent.lock().unwrap().is_empty());
        set_meeting(&conn, "m1", false).unwrap();
        assert!(!is_off(&conn, "m1").unwrap());

        // Deleted during the recording, and Hex finishes it after all.
        live::save_notes(&conn, "r1", "<p>x</p>").unwrap();
        set_meeting(&conn, "r1", true).unwrap();
        crate::trash::delete(&mut conn, &["r1".into()], 1).unwrap();
        live::save_notes(&conn, "r1", "<p>y</p>").unwrap();
        crate::trash::restore(&mut conn, 1).unwrap();
        let rows = conn.query_row("SELECT count(*) FROM notes WHERE id IN (SELECT id FROM no_ai)", [], |r| r.get(0));
        assert_eq!(rows, Ok(2), "both, as neither replaces the other");
        crate::trash::delete(&mut conn, &["r1".into()], 2).unwrap();
        crate::trash::purge(&mut conn, None).unwrap();
        add(&mut conn, "r1", 1, RARE, false);
        assert!(is_off(&conn, "r1").unwrap());
    }

    #[test]
    fn an_earlier_answer_is_only_repeated_if_all_it_read_may_be() {
        let dir = temp_dir("gate-history");
        let mut conn = db::open(&dir).unwrap();
        add(&mut conn, "secret", 2, RARE, true);
        add(&mut conn, "open", 3, "Garden", true);
        conn.execute_batch(&format!(
            "INSERT INTO chats VALUES (1, 'all', NULL, NULL, 0);
             INSERT INTO turns (id, chat_id, question, answer, read) VALUES
                 (1, 1, 'q', 'From before', NULL), (2, 1, 'q', '{RARE} costs 42', '[\"open\", \"secret\"]'),
                 (3, 1, 'q', 'Seeds', '[\"open\"]');
             INSERT INTO turns (id, chat_id, question) VALUES (4, 1, 'Shorter'), (5, 1, 'Shorter'), (6, 1, 'Shorter');"
        ))
        .unwrap();
        let answer = |turn: i64| {
            let (sent, ask) = listener();
            let hex = Path::new("/nonexistent");
            chat::answer(&conn, (&dir, hex), (1, turn), &*ask, &AtomicBool::new(false), |_, _| {}).unwrap();
            let read = conn.query_row("SELECT read FROM turns WHERE id = ?1", [turn], |r| r.get(0)).unwrap();
            let read: Option<String> = read;
            let mut read: Option<Vec<String>> = read.map(|r| serde_json::from_str(&r).unwrap());
            read.iter_mut().for_each(|r| r.sort());
            let sent = sent.lock().unwrap()[0].clone();
            (["From before", RARE, "Seeds"].map(|t| sent.contains(t)), read)
        };
        assert_eq!(answer(4), ([true, true, true], None), "one of them is not known");
        conn.execute("DELETE FROM turns WHERE id IN (1, 4)", []).unwrap();
        assert_eq!(answer(5), ([false, true, true], Some(vec!["open".into(), "secret".into()])), "it rests on both");
        conn.execute("INSERT INTO turns (id, chat_id, question, answer) VALUES (1, 1, 'q', 'From before')", [])
            .unwrap();
        set_meeting(&conn, "secret", true).unwrap();
        assert_eq!(answer(6), ([false, false, true], Some(vec!["open".into()])));
    }

    #[test]
    fn an_event_without_ai_gets_no_briefing() {
        let mut conn = db::open(&temp_dir("gate-event")).unwrap();
        add(&mut conn, "open", 2, "Garden", true);
        filing::link(&mut conn, "open", Some(&event("past", NOW - 2 * HOUR)), true).unwrap();
        let next = event("next", NOW + HOUR);
        let gather = |conn: &Connection| briefing::gather(conn, std::slice::from_ref(&next), NOW).unwrap().remove(0);
        let (before, history) = gather(&conn);
        assert!(before.pending);
        set_meeting(&conn, "event-next", true).unwrap();
        assert!(!gather(&conn).0.pending);
        // Turned off right before the call.
        let (sent, ask) = listener();
        briefing::write(&mut conn, &*ask, &next, &history).unwrap();
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn a_recording_knows_the_folder_of_its_series() {
        let dir = temp_dir("gate-series");
        let mut conn = db::open(&dir).unwrap();
        add(&mut conn, "secret", 2, RARE, true);
        filing::link(&mut conn, "secret", Some(&event("past", NOW - 2 * HOUR)), true).unwrap();
        let folder = filing::create_folder(&conn, "Closed").unwrap();
        place(&mut conn, &["secret".into()], Some(folder), Scope::Auto).unwrap();
        // The folder is closed before the notes are written, or only during the recording.
        for early in [true, false] {
            set_folder(&conn, folder, early).unwrap();
            let id = format!("r-{early}");
            live::begin(&conn, "event-next", None, Some("next")).unwrap();
            live::plan(&conn, "event-next", &event("next", NOW)).unwrap();
            live::adopt_draft(&conn, "event-next", &id).unwrap();
            set_folder(&conn, folder, true).unwrap();
            // Long after the event, so the calendar does not have it anymore.
            let (sent, ask) = listener();
            let reply = chat(&conn, &dir, "meeting", Some(&id), None, &*ask);
            assert_eq!((reply, sent.lock().unwrap().len()), (Said::Failed(OFF.into()), 0));
            set_folder(&conn, folder, false).unwrap();
            assert!(!is_off(&conn, &id).unwrap());
        }
    }

    #[test]
    fn a_confirmed_summary_is_not_taken_for_the_refused_one() {
        let mut conn = db::open(&temp_dir("gate-queue")).unwrap();
        add(&mut conn, "m", 2, "Garden", false);
        set_meeting(&conn, "m", true).unwrap();
        let (sent, ask) = listener();
        summarize(&mut conn, &[("m", false), ("m", true), ("m", true)], &*ask);
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_page_without_ai_says_what_hex_sends_itself() {
        let (mut rt, dir, _say) = opened("gate-elsewhere", "Text");
        crate::record::tests::cli(&dir, r#"{"status":"settings","settings":[{"value":"opencode"}]}"#);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.elsewhere.is_none(), "nobody asks as long as Claude gets it anyway");
        rt.update(|s, _| s.set_no_ai("m1".into(), true));
        wait(&mut rt, |s| s.elsewhere.is_some());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("elsewhere").is_some());
    }

    #[test]
    fn a_wish_waits_for_the_confirmation() {
        let (mut rt, dir, say) = opened("gate-wish", "Text");
        rt.update(|s, _| s.set_no_ai("m1".into(), true));
        wait(&mut rt, |s| s.no_ai("m1"));
        let state = || {
            let conn = db::open(&dir).unwrap();
            let attempts: i64 =
                conn.query_row("SELECT attempts FROM summaries WHERE meeting_id = 'm1'", [], |r| r.get(0)).unwrap();
            (db::asked(&conn, "m1").unwrap(), attempts)
        };
        let before = state();
        let wish = |rt: &mut rune::Runtime<State>| {
            rt.update(|s, tx| s.wish(true, tx));
            (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
            rt.key(rune::KeyEvent { key: rune::Key::Text("shorter".into()), mods: Default::default() });
            rt.frame(1.0 / 60.0);
            rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: Default::default() });
            rt.frame(1.0 / 60.0);
        };
        wish(&mut rt);
        assert!(rt.find("confirm").is_some(), "asks first");
        // An answer is ready, so a request would show at once.
        say.send("TITLE: A\n\n- Anyway").unwrap();
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.asked.is_empty() && rt.state.live.is_none());
        assert_eq!(state(), before, "nothing was sent or noted");
        click(&mut rt, "confirm");
        wait(&mut rt, |s| s.open.as_ref().unwrap().doc.text.starts_with("Anyway"));
        let shown = rt.state.open.as_ref().unwrap().summary.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(shown.wish.as_deref(), Some("shorter"));
        assert!(rt.state.no_ai("m1"), "for this one only");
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
        // From the menus: out at once, in only after a question, and not at all if the folder says so.
        rt.update(|s, tx| s.exclude(What::Page("m1".into()), (0.0, 0.0), tx));
        click(&mut rt, "allow");
        wait(&mut rt, |s| !s.no_ai("m1") && !s.is_silent() && s.manage.allowing.is_none());
        rt.update(|s, tx| s.exclude(What::Page("m1".into()), (0.0, 0.0), tx));
        assert!(rt.state.manage.allowing.is_none());
        wait(&mut rt, |s| s.is_silent() && s.locked_by("m1").is_none());
        rt.update(|s, _| {
            let id = s.manage.folders[0].id;
            s.change(move |conn| place(conn, &["m1".into()], Some(id), Scope::Auto), |s, _, _| s.reload());
        });
        wait(&mut rt, |s| s.locked_by("m1").is_some_and(|f| f.name == "Client"));
        rt.update(|s, _| s.close());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("no-chat-").is_none(), "there is more than this folder");
        rt.update(|s, tx| s.go(Place::Folder(s.manage.folders[0].id), tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("no-chat-").is_some() && rt.find(chat::FIELD).is_none());
        // A question gets no answer.
        rt.update(|s, tx| _ = s.ask_for("What?".into(), tx));
        wait(&mut rt, |s| s.chats().count() == 1 && !s.talk().unwrap().answered());
    }

    /// The same event is in two calendars, and a reply decides which copy it goes by.
    #[test]
    fn an_event_stays_without_ai_whichever_copy_it_goes_by() {
        let (mut rt, dir, _say) = opened("gate-copies", "Garden");
        let conn = db::open(&dir).unwrap();
        set_meeting(&conn, "event-b", true).unwrap();
        let e = Event { copies: vec![("b".into(), None)], ..event("a", NOW) };

        // On the page, with the chat before the recording.
        let upcoming = crate::briefing::Upcoming { event: e.clone(), ..crate::today::tests::upcoming("a", "") };
        rt.update(|s, tx| {
            s.set_today(vec![upcoming]);
            s.open_recording("event-a".into(), tx);
            s.reload();
        });
        wait(&mut rt, |s| s.no_ai("event-a"));
        rt.update(|s, _| s.set_no_ai("event-a".into(), false));
        wait(&mut rt, |s| !s.no_ai("event-a"));
        assert_eq!(of_event(&conn, &e).unwrap(), None, "on again for all copies");

        // During the recording and after it.
        set_meeting(&conn, "event-b", true).unwrap();
        live::begin(&conn, "event-a", None, Some("a")).unwrap();
        live::plan(&conn, "event-a", &e).unwrap();
        live::adopt_draft(&conn, "event-a", "r1").unwrap();
        let (sent, ask) = listener();
        chat(&conn, &dir, "meeting", Some("r1"), None, &*ask);
        assert_eq!(sent.lock().unwrap().len(), 0);
    }

    #[test]
    fn a_late_recording_is_without_ai_like_the_meeting_from_the_notes() {
        let mut conn = db::open(&temp_dir("gate-late")).unwrap();
        let e = event("e", NOW - 3 * HOUR);
        live::save_notes(&conn, "event-e", "<p>Notes</p>").unwrap();
        live::plan(&conn, "event-e", &e).unwrap();
        crate::from_notes::make(&mut conn, "event-e", "notes-1", NOW, |_, _| Ok(vec![e.clone()])).unwrap();
        set_meeting(&conn, "notes-1", true).unwrap();
        add(&mut conn, "r1", 3, RARE, false);
        filing::link(&mut conn, "r1", Some(&e), false).unwrap();
        let (sent, ask) = listener();
        summarize(&mut conn, &[], &*ask);
        assert!(sent.lock().unwrap().is_empty());
        // Turned on for this one, it stays on when its guests change.
        set_meeting(&conn, "r1", false).unwrap();
        filing::link(&mut conn, "r1", Some(&e), false).unwrap();
        assert!(!is_off(&conn, "r1").unwrap());
    }
}
