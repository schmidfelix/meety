//! Meetings nobody recorded, such as a phone call: made from the user's notes, only when they ask for it. From then on
//! it is a meeting like any other, except that `meetings.from_notes` is set and there is no transcript. The notes are
//! the row in `notes` with the id of the meeting, as for every meeting, and the AI only puts them in order.

use rune::Tx;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::calendar::{self, Assignment, Event};
use crate::db::{self, Result, Segment};
use crate::jobs::Wanted;
use crate::manage::{Note, Revert};
use crate::ui::State;
use crate::unsaved::Place;
use crate::{ai, chat, filing, gate, live, moment, summary, trash};

const DAY: i64 = 24 * 60 * 60 * 1000;

/// Turns notes into the meeting `id`. It belongs to the event they were written for, otherwise to the one that was
/// certainly going on.
pub fn make(
    conn: &mut Connection,
    notes: &str,
    id: &str,
    now: i64,
    events: impl Fn(i64, i64) -> Result<Vec<Event>>,
) -> Result<()> {
    let sql = "SELECT html, title, created_at_ms, coalesce(event_start_ms, created_at_ms), event_end_ms,
                   coalesce(event_id, substr(id, 7)), coalesce(event_title, ''), event_series
               FROM notes WHERE id = ?1 AND id NOT IN (SELECT id FROM meetings)";
    let row = conn.query_row(sql, [notes], |r| {
        let (created, start_ms, series): (i64, i64, Option<String>) = (r.get(2)?, r.get(3)?, r.get(7)?);
        let mut series = db::split_lines(series).into_iter();
        let event = Event {
            id: r.get(5)?,
            title: r.get(6)?,
            start_ms,
            end_ms: r.get::<_, Option<i64>>(4)?.unwrap_or(start_ms),
            series: series.next(),
            copies: series.map(|s| (String::new(), Some(s))).collect(),
            all_day: false,
            canceled: false,
            attendees: vec![],
            link: None,
            calendar: String::new(),
        };
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, created, event))
    });
    let (html, title, created, noted) = row.optional()?.ok_or("These notes are no longer there.")?;
    if moment::own_words(&summary::markdown(&html)).trim().is_empty() {
        return Err("There is nothing in these notes yet.".into());
    }
    if !noted.title.is_empty() && noted.start_ms > now {
        return Err("This event has not begun yet.".into());
    }
    // Without the calendar, there is what the notes know of their event.
    let near = events(noted.start_ms - DAY, noted.start_ms + DAY).unwrap_or_default();
    let planned = !noted.title.is_empty();
    let found = near.iter().find(|e| planned && e.is(&noted.id));
    let known = found.is_some();
    let going_on = || {
        let title = title.as_deref().unwrap_or_default();
        let notes = calendar::Recording { start_ms: created, duration_ms: None, title, app: None };
        match calendar::assign(&notes, &near) {
            Assignment::Sure(event) => Some(event),
            Assignment::Open(_) => None,
        }
    };
    let event = found.or_else(|| if planned { Some(&noted) } else { going_on() });

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO meetings (id, title, default_title, started_at_ms, source_stamp, from_notes, known)
         SELECT ?1, '', 1, ?2, '', 1, json_group_array(id) FROM meetings WHERE abs(started_at_ms - ?2) < ?3",
        params![id, noted.start_ms, DAY],
    )?;
    rename(&tx, notes, id)?;
    db::take_over_notes(&tx, id)?;
    if event.is_some() {
        filing::link_in(&tx, id, event, planned)?;
    }
    if known {
        // Otherwise the import looks for the event again, for its guests.
        tx.execute("UPDATE notes SET event_id = NULL WHERE id = ?1", [id])?;
    }
    db::index_title(&tx, id)?;
    filing::finish(tx)
}

/// Notes, their chats and whether there may be AI, from one id to another that has none of it yet.
fn rename(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    if from != to {
        tx.execute("UPDATE notes SET id = ?2 WHERE id = ?1", [from, to])?;
        tx.execute("UPDATE chats SET meeting_id = ?2 WHERE meeting_id = ?1", [from, to])?;
        gate::hand_over(tx, from, to)?;
    }
    Ok(())
}

/// What chats and briefings say about the meeting `from` is about `to` from now on, above all for `gate`.
fn redirect(tx: &Transaction, from: &str, to: &str) -> Result<()> {
    let columns = ["turns.answer", "turns.versions", "turns.read", "briefings.meetings", "briefings.points"];
    for (table, column) in columns.iter().filter_map(|c| c.split_once('.')) {
        let sql = format!("UPDATE {table} SET {column} = replace({column}, ?1, ?2) WHERE instr({column}, ?1)");
        tx.execute(&sql, [from, to])?;
    }
    Ok(())
}

/// Removes what is left of a meeting whose notes have gone elsewhere.
fn drop_meeting(tx: &Transaction, id: &str) -> Result<()> {
    tx.execute("DELETE FROM search WHERE meeting_id = ?1", [id])?;
    tx.execute("DELETE FROM meetings WHERE id = ?1", [id])?;
    db::set_setting(tx, &db::turned_key(id), None)
}

/// Undo: only the notes are left, as they were before.
pub fn unmake(conn: &mut Connection, id: &str, notes: &str) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sql = "SELECT from_notes AND NOT EXISTS (SELECT 1 FROM summaries WHERE meeting_id = ?1 AND edited)
                   AND NOT EXISTS (SELECT 1 FROM versions WHERE meeting_id = ?1 AND by_user)
                   AND (?1 = ?2 OR NOT EXISTS (SELECT 1 FROM notes WHERE id = ?2))
               FROM meetings WHERE id = ?1";
    if tx.query_row(sql, [id, notes], |r| r.get(0)).optional()? != Some(true) {
        return Err("the meeting has been changed since.".into());
    }
    tx.execute(
        "UPDATE notes SET title = m.user_title, folder_id = CASE WHEN m.folder_by_user THEN m.folder_id END,
             event_id = coalesce(notes.event_id, CASE WHEN notes.event_title IS NOT NULL THEN m.event_id END)
         FROM meetings m WHERE m.id = ?1 AND notes.id = ?1",
        [id],
    )?;
    rename(&tx, id, notes)?;
    if id != notes {
        tx.execute("DELETE FROM no_ai WHERE id = ?1", [id])?;
        redirect(&tx, id, notes)?;
    }
    drop_meeting(&tx, id)?;
    Ok(tx.commit()?)
}

/// There is a recording of the event after all, so both become one meeting, which has everything. Its summary is
/// written anew unless the user changed it. `false`: one of them is gone by now.
pub fn join(conn: &mut Connection, id: &str, recording: &str) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sql = "SELECT count(*) FROM meetings WHERE id = ?1 AND from_notes OR id = ?2 AND NOT from_notes";
    if tx.query_row(sql, [id, recording], |r| r.get::<_, i64>(0))? < 2 {
        return Ok(false);
    }
    let worthwhile = db::summary(&tx, recording)?.worthwhile;

    let text = |id: &str| -> Result<Option<String>> {
        Ok(tx.query_row("SELECT html FROM notes WHERE id = ?1", [id], |r| r.get(0)).optional()?)
    };
    if let (Some(notes), Some(own)) = (text(id)?, text(recording)?) {
        let both = summary::text_of(&notes).to_owned() + &own;
        tx.execute(
            "UPDATE notes SET html = ?3, original = coalesce(notes.original, old.original),
                 prep = nullif(coalesce(old.prep, '') || coalesce(notes.prep, ''), '')
             FROM notes AS old WHERE notes.id = ?2 AND old.id = ?1",
            params![id, recording, if own.is_empty() { &notes } else { &both }],
        )?;
        tx.execute("DELETE FROM notes WHERE id = ?1", [id])?;
    }
    rename(&tx, id, recording)?;
    tx.execute("DELETE FROM no_ai WHERE id = ?1", [id])?;
    redirect(&tx, id, recording)?;

    let tags = |id: &str| -> Result<Vec<String>> {
        Ok(db::split_lines(tx.query_row("SELECT tags FROM meetings WHERE id = ?1", [id], |r| r.get(0))?))
    };
    let mut all = tags(recording)?;
    let more = tags(id)?;
    all.extend(more.into_iter().filter(|t| !all.contains(t)).collect::<Vec<_>>());
    tx.execute(
        "UPDATE meetings SET user_title = coalesce(meetings.user_title, old.user_title),
             ai_title = coalesce(meetings.ai_title, old.ai_title), tags = nullif(?3, ''),
             folder_id = CASE WHEN NOT meetings.folder_by_user AND old.folder_by_user THEN old.folder_id
                 ELSE meetings.folder_id END,
             folder_by_user = meetings.folder_by_user OR old.folder_by_user, from_notes = ?4, known = old.known
         FROM meetings AS old WHERE meetings.id = ?2 AND old.id = ?1",
        params![id, recording, all.join("\n"), !worthwhile],
    )?;

    // Suggestions nobody has decided about rest on the notes alone. The others are not made again.
    tx.execute("DELETE FROM actions WHERE meeting_id = ?1 AND status = 'open' AND sources <> '[]'", [id])?;
    tx.execute("UPDATE actions SET meeting_id = ?2, sources = '[]' WHERE meeting_id = ?1", [id, recording])?;
    tx.execute("UPDATE OR IGNORE suggestions SET meeting_id = ?2 WHERE meeting_id = ?1", [id, recording])?;

    // What the user wrote stays among the other versions. Without a summary, it is the one to show.
    tx.execute("INSERT OR IGNORE INTO summaries (meeting_id) VALUES (?1)", [recording])?;
    let sql = "SELECT coalesce(html, ''), edited, stale, keywords FROM summaries WHERE meeting_id = ?1";
    let of = |id: &str| -> Result<Option<(String, bool, bool, String)>> {
        Ok(tx.query_row(sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?)
    };
    if let (Some((html, edited, stale, keywords)), Some((now, ..))) = (of(id)?, of(recording)?) {
        if now.is_empty() {
            tx.execute(
                "UPDATE summaries SET html = nullif(?2, ''), edited = ?3, stale = ?4, keywords = ?5 WHERE meeting_id = ?1",
                params![recording, html, edited, stale, keywords],
            )?;
            db::index_text(&tx, recording, "keywords", keywords)?;
        } else if edited {
            db::add_version(&tx, recording, &html, (true, stale), db::Next::First)?;
        }
    }
    tx.execute("UPDATE versions SET meeting_id = ?2 WHERE meeting_id = ?1 AND by_user", [id, recording])?;
    tx.execute("UPDATE summaries SET tried_version = NULL, error = NULL WHERE meeting_id = ?1", [recording])?;
    db::set_setting(&tx, &db::turned_key(recording), None)?;

    drop_meeting(&tx, id)?;
    db::index_title(&tx, recording)?;
    db::index_summary(&tx, recording)?;
    trash::replaced(&tx, recording)?;
    filing::finish(tx)?;
    Ok(true)
}

/// The notes from before the meeting: what the user wanted to raise. Whether it came up, nobody knows.
pub fn prepared(conn: &Connection, id: &str) -> Result<Vec<String>> {
    let prep = live::notes(conn, id)?.and_then(|n| n.prep).unwrap_or_default();
    Ok(ai::note_lines(&summary::markdown(&prep)).into_iter().map(str::to_owned).collect())
}

/// The notes line by line, for what otherwise reads a transcript. Nobody can tell when something was said.
pub fn lines(conn: &Connection, id: &str) -> Result<Vec<Segment>> {
    let html = live::notes(conn, id)?.map(|n| n.html).unwrap_or_default();
    let notes = moment::own_words(&summary::markdown(&html));
    let prepared = prepared(conn, id)?;
    let line = |(seq, text): (i64, &str)| Segment {
        seq,
        key: db::ME.into(),
        speaker: if prepared.iter().any(|p| p == text) { "Prepared" } else { "Note" }.into(),
        start_ms: 0,
        text: text.into(),
    };
    Ok((0..).zip(ai::note_lines(&notes)).map(line).collect())
}

impl State {
    /// Makes a meeting from notes without a recording, on the page or in the list, and has it summarized.
    pub fn make_meeting(&mut self, notes: String, tx: &mut Tx) {
        if self.record.is_busy(&notes) || self.meetings.iter().any(|m| m.id == notes) {
            return;
        }
        let Some(planner) = self.back.as_ref().map(|b| b.planner.clone()) else { return };
        tx.instant();
        self.keep_early();
        self.save();
        self.plan_notes();
        // Hex may still finish a recording, and then finds its meeting under the same id.
        let own = live::is_draft(&notes) || live::is_event(&notes);
        let id = if own { format!("notes-{}", live::micros()) } else { notes.clone() };
        // At once, as whatever is written from here on belongs there.
        self.turn_into(&notes, &id);
        let (from, to) = (notes.clone(), id.clone());
        self.change(
            move |conn| {
                let made = make(conn, &from, &to, crate::record::now(), |a, b| planner.events(a, b));
                Ok((made.map_err(|e| e.to_string()), gate::is_off(conn, &to)?))
            },
            move |s, (made, off), tx| {
                if let Err(e) = made {
                    s.turn_into(&id, &notes);
                    s.move_unsaved(&id, &notes);
                    s.reload();
                    return s.failed(e, tx);
                }
                s.move_unsaved(&notes, &id);
                if let (Some(back), false) = (&s.back, off) {
                    let (wanted, id) = (back.wanted.clone(), id.clone());
                    s.asked.insert(id.clone());
                    s.write_then(
                        Place::Summary(id.clone()),
                        move |_| Ok(wanted.send(Wanted { id, confirmed: false })?),
                    );
                }
                s.reload();
                let undo = Some(Revert::Made { id, notes });
                let text = "Made a meeting from your notes.".into();
                s.note(Note { text, undo, instead: None, next: None, until: 0.0 }, tx);
            },
        );
    }

    pub fn unmake_meeting(&mut self, id: String, notes: String) {
        self.save();
        let (from, to) = (id.clone(), notes.clone());
        self.take_back(
            Revert::Made { id: id.clone(), notes: notes.clone() },
            move |conn| unmake(conn, &from, &to),
            move |s, (), _| {
                s.asked.remove(&id);
                s.turn_into(&id, &notes);
                s.move_unsaved(&id, &notes);
                s.reload();
            },
        );
    }

    /// The page and its chats go on under another id. What is being written follows once the notes have moved.
    fn turn_into(&mut self, from: &str, to: &str) {
        if let Some(open) = self.open.as_mut().filter(|o| o.id == from) {
            open.id = to.to_owned();
            open.edits += 1;
            // The summary shows as soon as there is one.
            (open.wanted, open.wrote) = (None, false);
        }
        self.move_chats(&chat::Scope::Meeting(from.to_owned()), chat::Scope::Meeting(to.to_owned()));
        self.record.loose.retain(|l| l.id != from);
    }

    /// Meetings from notes whose event has a recording by now become part of it.
    // ponytail: waits until neither page is open, so that nothing changes under the cursor, and tries once until Meety
    // is started again.
    pub fn join_recordings(&mut self) {
        let free = |id: &String| {
            self.open.as_ref().is_none_or(|o| o.id != *id) && self.unsaved.about(std::slice::from_ref(id)).is_empty()
        };
        let pairs = self.meetings.iter().filter_map(|m| Some((m.id.clone(), m.recording.clone()?)));
        let due: Vec<_> = pairs.filter(|(a, b)| free(a) && free(b) && !self.record.joined.contains(a)).collect();
        for (id, recording) in due {
            self.record.joined.insert(id.clone());
            let (from, to) = (id.clone(), recording.clone());
            self.change(
                move |conn| Ok((join(conn, &from, &to)?, chat::list(conn)?)),
                move |s, (joined, chats), tx| {
                    s.chat.list = chats;
                    if joined {
                        s.reload_talks();
                        let name = s.meetings.iter().find(|m| m.id == recording).map(|m| m.title.clone());
                        let text = format!("“{}” now includes the meeting from your notes.", name.unwrap_or_default());
                        s.note(Note { text, undo: None, instead: None, next: None, until: 0.0 }, tx);
                    }
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{Attendee, Reply};
    use crate::db::tests::{hits, meeting};
    use crate::filing::Scope;
    use crate::hex::tests::temp_dir;
    use crate::jobs;
    use crate::ui::tests::{opened, wait, write};
    use std::cell::RefCell;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::channel;

    const START: i64 = 1_767_260_000_000;
    const NOW: i64 = START + DAY;
    const NOTES: &str = "<h3>Price</h3><ul><li>Rebate of 5 %</li><li>Anna sends the pictures by Friday</li></ul>";

    fn event(id: &str) -> Event {
        let guest =
            |name: &str, is_me| Attendee { name: Some(name.into()), email: None, is_me, reply: Reply::Accepted };
        Event {
            id: id.into(),
            series: Some("weekly".into()),
            title: "Nordwind weekly".into(),
            start_ms: START,
            end_ms: START + 3_600_000,
            all_day: false,
            canceled: false,
            attendees: vec![guest("Me", true), guest("Anna Hoffmann", false)],
            link: None,
            calendar: "Work".into(),
            copies: vec![],
        }
    }

    /// Notes for an event, with the calendar there or not.
    fn noted(name: &str, calendar: bool) -> Connection {
        let mut conn = db::open(&temp_dir(name)).unwrap();
        live::save_notes(&conn, "event-e", NOTES).unwrap();
        live::plan(&conn, "event-e", &event("e")).unwrap();
        make(&mut conn, "event-e", "notes-1", NOW, |_, _| if calendar { Ok(vec![event("e")]) } else { Err("".into()) })
            .unwrap();
        conn
    }

    fn get(conn: &Connection, id: &str) -> db::Meeting {
        db::meetings(conn).unwrap().into_iter().find(|m| m.id == id).unwrap()
    }

    fn summarize(conn: &mut Connection, answer: &str) -> Vec<(String, String)> {
        let asked = RefCell::new(Vec::new());
        let (tx, wanted) = channel();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(tx);
        });
        let ask = |r: &gate::Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            asked.borrow_mut().push((r.system.to_owned(), r.input.to_owned()));
            Ok(answer.to_owned())
        };
        jobs::summarize(conn, &wanted, ask, |_, _| {});
        asked.take()
    }

    const ANSWER: &str = "TITLE: Rebate for Nordwind\nSEARCH: discount\n\n### {{N1}}\n- {{N2}}\n- They will accept it\n\
                          - {{N3}}\n\n### To-dos\n- [ ] Anna: send the pictures (Friday) ⟦3⟧\n- [ ] Me: call Ben";

    #[test]
    fn becomes_a_meeting_with_all_that_is_known_and_nothing_else() {
        let mut conn = noted("notes-make", true);
        let m = get(&conn, "notes-1");
        assert_eq!((m.title.as_str(), m.started_at_ms, m.from_notes), ("Nordwind weekly", START, true));
        assert_eq!((m.attendees, m.series.as_deref()), (vec!["Anna Hoffmann".to_owned()], Some("weekly")));
        assert!(live::loose_notes(&conn).unwrap().is_empty(), "not in the list twice");

        let asked = summarize(&mut conn, ANSWER);
        assert_eq!(asked.len(), 1);
        let (system, input) = &asked[0];
        assert!(system.contains("The meeting was not recorded") && !system.contains("You turn the transcript"));
        assert!(input.contains("{{N3}} Anna sends the pictures") && !input.contains("<transcript>"), "{input}");
        let html = db::summary(&conn, "notes-1").unwrap().html.unwrap();
        let text = summary::markdown(&html);
        for there in ["Price", "Rebate of 5 %", "Anna sends the pictures by Friday", "Anna: send the pictures (Friday)"]
        {
            assert!(text.contains(there), "{there}: {text}");
        }
        assert!(!text.contains("accept") && !text.contains("Ben"), "without a note behind it: {text}");
        assert!(summary::cited(&html).iter().all(|(_, sources)| sources.is_empty()));
        assert_eq!((hits(&conn, "discount"), hits(&conn, "Rebate")), (1, 1));
        assert_eq!(live::notes(&conn, "notes-1").unwrap().unwrap().html, NOTES);
        assert_eq!(lines(&conn, "notes-1").unwrap().len(), 3);

        // Changed notes alone cost no call.
        live::save_notes(&conn, "notes-1", "<p>New</p>").unwrap();
        assert_eq!(db::next_pending(&conn).unwrap(), None);
    }

    #[test]
    fn refuses_what_is_no_meeting_yet() {
        let mut conn = db::open(&temp_dir("notes-refuse")).unwrap();
        live::save_notes(&conn, "event-e", NOTES).unwrap();
        live::plan(&conn, "event-e", &event("e")).unwrap();
        live::save_notes(&conn, "draft-1", "<p> </p>").unwrap();
        let none = |_, _| Ok(vec![]);
        assert!(make(&mut conn, "event-e", "notes-1", START - 1, none).unwrap_err().to_string().contains("not begun"));
        assert!(make(&mut conn, "draft-1", "notes-2", NOW, none).unwrap_err().to_string().contains("nothing in"));
        assert!(make(&mut conn, "gone", "notes-3", NOW, none).is_err());
        assert!(db::meetings(&conn).unwrap().is_empty());
    }

    #[test]
    fn undo_brings_the_notes_back_as_they_were() {
        let mut conn = noted("notes-undo", false);
        assert_eq!(get(&conn, "notes-1").title, "Nordwind weekly", "also without the calendar");
        let folder = filing::create_folder(&conn, "Nordwind").unwrap();
        filing::place(&mut conn, &["notes-1".into()], Some(folder), Scope::Single).unwrap();
        db::rename_meeting(&mut conn, "notes-1", "Phone call").unwrap();
        unmake(&mut conn, "notes-1", "event-e").unwrap();
        assert!(db::meetings(&conn).unwrap().is_empty() && hits(&conn, "Phone") == 0);
        let loose = live::loose_notes(&conn).unwrap();
        assert_eq!((loose[0].id.as_str(), loose[0].html.as_str()), ("event-e", NOTES));
        assert_eq!((loose[0].title.as_deref(), loose[0].event.is_some()), (Some("Phone call"), true));

        make(&mut conn, "event-e", "notes-1", NOW, |_, _| Ok(vec![event("e")])).unwrap();
        assert_eq!(get(&conn, "notes-1").folder, Some(folder));
        db::save_summary(&mut conn, "notes-1", "<p>Mine</p>").unwrap();
        assert!(unmake(&mut conn, "notes-1", "event-e").is_err(), "nothing written gets lost");
        assert_eq!(get(&conn, "notes-1").title, "Phone call");
    }

    #[test]
    fn a_folder_without_ai_holds_for_the_meeting() {
        let mut conn = db::open(&temp_dir("notes-gate")).unwrap();
        live::save_notes(&conn, "draft-1", NOTES).unwrap();
        gate::set_meeting(&conn, "draft-1", true).unwrap();
        make(&mut conn, "draft-1", "notes-1", NOW, |_, _| Ok(vec![])).unwrap();
        assert!(gate::is_off(&conn, "notes-1").unwrap());
        assert!(summarize(&mut conn, ANSWER).is_empty());
    }

    #[test]
    fn a_later_recording_of_the_event_takes_everything_in() {
        let mut conn = noted("notes-join", true);
        summarize(&mut conn, ANSWER);
        db::save_summary(&mut conn, "notes-1", "<p>My wording</p>").unwrap();
        filing::tag(&mut conn, &["notes-1".into()], "offer", true).unwrap();
        conn.execute_batch(
            "INSERT INTO chats VALUES (1, 'meeting', 'notes-1', NULL, 0), (2, 'all', NULL, NULL, 0);
             INSERT INTO turns (id, chat_id, question, answer, read)
                 VALUES (1, 2, 'What?', 'See [x](meety:notes-1/)', '[\"notes-1\"]');",
        )
        .unwrap();
        gate::set_meeting(&conn, "notes-1", true).unwrap();

        db::save(&mut conn, &meeting("7-1", START)).unwrap();
        assert_eq!(get(&conn, "notes-1").recording, None, "of something else, for all we know");
        live::save_notes(&conn, "7-1", "<p>During it</p>").unwrap();
        filing::link(&mut conn, "7-1", Some(&event("e")), false).unwrap();
        assert_eq!(get(&conn, "notes-1").recording.as_deref(), Some("7-1"));
        assert!(join(&mut conn, "notes-1", "7-1").unwrap());
        assert!(!join(&mut conn, "notes-1", "7-1").unwrap(), "only once");

        let all = db::meetings(&conn).unwrap();
        assert_eq!((all.len(), all[0].id.as_str(), all[0].from_notes), (1, "7-1", false));
        assert_eq!((all[0].tags.clone(), all[0].no_ai), (vec!["offer".to_owned()], true), "still without AI");
        let notes = live::notes(&conn, "7-1").unwrap().unwrap();
        let text = summary::plain(&notes.html);
        assert!(text.contains("Rebate") && text.contains("During it"), "{text}");
        assert_eq!(notes.prep, None, "that was said, not planned");
        let kept = db::summary(&conn, "7-1").unwrap();
        assert!(kept.html.unwrap().contains("My wording") && kept.edited);
        let of = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(of("SELECT meeting_id FROM chats WHERE id = 1"), "7-1");
        assert_eq!(of("SELECT read FROM turns"), "[\"7-1\"]", "for the gate");
        assert_eq!(of("SELECT group_concat(DISTINCT meeting_id) FROM search"), "7-1");
    }

    #[test]
    fn an_empty_or_earlier_recording_takes_nothing_over() {
        let mut conn = db::open(&temp_dir("notes-short")).unwrap();
        db::save(&mut conn, &meeting("6-1", START)).unwrap();
        filing::link(&mut conn, "6-1", Some(&event("e")), true).unwrap();
        live::save_notes(&conn, "event-e", NOTES).unwrap();
        live::plan(&conn, "event-e", &event("e")).unwrap();
        make(&mut conn, "event-e", "notes-1", NOW, |_, _| Ok(vec![event("e")])).unwrap();
        assert_eq!(get(&conn, "notes-1").recording, None, "the user knew that one");

        db::save(&mut conn, &db::NewMeeting { segments: vec![], ..meeting("7-1", START) }).unwrap();
        filing::link(&mut conn, "7-1", Some(&event("e")), true).unwrap();
        summarize(&mut conn, ANSWER);
        assert!(join(&mut conn, "notes-1", "7-1").unwrap());
        assert!(get(&conn, "7-1").from_notes, "there still is nothing else");
        assert!(summary::plain(&db::summary(&conn, "7-1").unwrap().html.unwrap()).contains("Rebate"));
    }

    #[test]
    fn comes_back_from_the_trash_whole_and_still_finds_its_recording() {
        let mut conn = noted("notes-trash", true);
        summarize(&mut conn, ANSWER);
        trash::delete(&mut conn, &["notes-1".into()], 1).unwrap();
        assert!(db::meetings(&conn).unwrap().is_empty() && live::loose_notes(&conn).unwrap().is_empty());
        db::save(&mut conn, &meeting("7-1", START)).unwrap();
        filing::link(&mut conn, "7-1", Some(&event("e")), false).unwrap();
        trash::restore(&mut conn, 1).unwrap();
        let m = get(&conn, "notes-1");
        assert!(m.from_notes && db::summary(&conn, "notes-1").unwrap().html.is_some());
        assert_eq!(live::notes(&conn, "notes-1").unwrap().unwrap().html, NOTES);
        assert_eq!(m.recording.as_deref(), Some("7-1"));
    }

    #[test]
    fn a_meeting_that_was_there_before_never_takes_it_in() {
        let mut conn = db::open(&temp_dir("notes-before")).unwrap();
        db::save(&mut conn, &meeting("6-1", START)).unwrap();
        live::save_notes(&conn, "event-e", NOTES).unwrap();
        live::plan(&conn, "event-e", &event("e")).unwrap();
        make(&mut conn, "event-e", "notes-1", NOW, |_, _| Ok(vec![event("e")])).unwrap();
        trash::delete(&mut conn, &["6-1".into()], 1).unwrap();
        trash::restore(&mut conn, 1).unwrap();
        filing::link(&mut conn, "6-1", Some(&event("e")), true).unwrap();
        assert_eq!(get(&conn, "notes-1").recording, None);
    }

    #[test]
    fn everything_that_reads_a_transcript_gets_the_notes() {
        let mut conn = noted("notes-readers", true);
        summarize(&mut conn, ANSWER);
        let path = conn.path().unwrap().to_owned();
        let dir = std::path::Path::new(&path).parent().unwrap();

        let asked = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let (seen, reply) = (asked.clone(), r#"[{"kind": "reminder", "title": "Look at the pictures", "lines": [3]}]"#);
        let ask = move |r: &gate::Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            *seen.lock().unwrap() = format!("{}{}", r.system, r.input);
            Ok(reply.to_owned())
        };
        crate::actions::suggest(&mut conn, &ask, "notes-1", NOW).unwrap();
        let text = std::mem::take(&mut *asked.lock().unwrap());
        assert!(
            text.contains("This meeting was not recorded") && text.contains("3 [00:00] Note: Anna sends"),
            "{text}"
        );
        let steps = "SELECT count(*) FROM actions WHERE meeting_id = 'notes-1'";
        assert_eq!(conn.query_row(steps, [], |r| r.get::<_, i64>(0)).unwrap(), 1);

        conn.execute_batch(
            "INSERT INTO chats VALUES (1, 'meeting', 'notes-1', NULL, 0);
             INSERT INTO turns (id, chat_id, question) VALUES (1, 1, 'What about the rebate?');",
        )
        .unwrap();
        let hex = std::path::Path::new("/nonexistent");
        chat::answer(&conn, (dir, hex), (1, 1), &ask, &AtomicBool::new(false), |_, _| {}).unwrap();
        let text = std::mem::take(&mut *asked.lock().unwrap());
        assert!(text.contains("Nobody recorded this meeting") && text.contains("Rebate of 5 %"), "{text}");
        assert!(!text.contains("<transcript>\n"), "{text}");
    }

    #[test]
    fn what_was_prepared_is_told_from_what_was_noted() {
        let mut conn = noted("notes-prepared", true);
        conn.execute("UPDATE notes SET prep = '<p>Rebate of 5 %</p>' WHERE id = 'notes-1'", []).unwrap();
        summarize(&mut conn, ANSWER);
        let who: Vec<String> = lines(&conn, "notes-1").unwrap().into_iter().map(|l| l.speaker).collect();
        assert_eq!(who, ["Note", "Prepared", "Note"]);
        let next = Event { id: "next".into(), start_ms: NOW, end_ms: NOW + 1, ..event("e") };
        let ask = |r: &gate::Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            assert!(r.input.contains("(not recorded; only"), "{}", r.input);
            assert!(r.input.contains("Rebate of 5 % (written before the meeting;"), "{}", r.input);
            assert!(!r.input.contains("Friday (written"), "{}", r.input);
            Ok("[]".into())
        };
        crate::briefing::points(&mut conn, &ask, &next, NOW - 1000).unwrap();
        let asked: i64 = conn.query_row("SELECT count(*) FROM briefings", [], |r| r.get(0)).unwrap();
        assert_eq!(asked, 1);
    }

    #[test]
    fn a_recording_finished_after_all_is_the_same_meeting() {
        let mut conn = db::open(&temp_dir("notes-late")).unwrap();
        live::save_notes(&conn, "7-1", NOTES).unwrap();
        make(&mut conn, "7-1", "7-1", NOW, |_, _| Ok(vec![])).unwrap();
        summarize(&mut conn, ANSWER);
        assert_eq!(db::next_pending(&conn).unwrap(), None);
        db::save(&mut conn, &meeting("7-1", START)).unwrap();
        assert!(!get(&conn, "7-1").from_notes);
        assert_eq!(db::next_pending(&conn).unwrap().as_deref(), Some("7-1"), "now with the transcript");
        assert_eq!(live::notes(&conn, "7-1").unwrap().unwrap().html, NOTES);
    }

    #[test]
    fn the_page_goes_on_as_that_of_the_meeting() {
        let (mut rt, dir, _say) = opened("notes-page", "Text");
        rt.update(|s, tx| s.open_recording("draft-5".into(), tx));
        rt.frame(1.0 / 60.0);
        write(&mut rt, "Rebate of 5 %");
        rt.update(|s, tx| s.make_meeting("draft-5".into(), tx));
        let id = rt.state.open.as_ref().unwrap().id.clone();
        assert!(id.starts_with("notes-"));
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.id == id && m.from_notes));
        let conn = db::open(&dir).unwrap();
        assert!(live::notes(&conn, &id).unwrap().unwrap().html.contains("Rebate"));
        assert!(live::loose_notes(&conn).unwrap().is_empty());
        wait(&mut rt, |s| s.asked.contains(&id));

        rt.update(|s, tx| s.undo(tx));
        assert!(rt.state.asked.contains(&id) || rt.state.open.as_ref().unwrap().id == "draft-5");
        wait(&mut rt, |s| s.open.as_ref().unwrap().id == "draft-5" && s.record.loose.len() == 1);
        assert!(!rt.state.meetings.iter().any(|m| m.id == id));

        // Nothing in it: the page stays what it is.
        rt.update(|s, tx| s.open_recording("draft-6".into(), tx));
        rt.update(|s, tx| s.make_meeting("draft-6".into(), tx));
        wait(&mut rt, |s| s.open.as_ref().unwrap().id == "draft-6");
    }

    #[test]
    fn joins_by_itself_once_both_pages_are_closed() {
        let (mut rt, dir, _say) = opened("notes-auto", "Text");
        let mut conn = db::open(&dir).unwrap();
        live::save_notes(&conn, "event-e", NOTES).unwrap();
        live::plan(&conn, "event-e", &event("e")).unwrap();
        make(&mut conn, "event-e", "notes-1", NOW, |_, _| Ok(vec![event("e")])).unwrap();
        db::save(&mut conn, &meeting("7-1", START)).unwrap();
        filing::link(&mut conn, "7-1", Some(&event("e")), false).unwrap();
        rt.update(|s, tx| s.open("notes-1".into(), None, tx));
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.recording.is_some()));
        assert!(rt.state.record.joined.is_empty(), "not under the cursor");
        rt.update(|s, tx| {
            s.back(tx);
            s.reload();
        });
        wait(&mut rt, |s| !s.meetings.iter().any(|m| m.id == "notes-1"));
        assert!(live::notes(&conn, "7-1").unwrap().unwrap().html.contains("Rebate"));
    }
}
