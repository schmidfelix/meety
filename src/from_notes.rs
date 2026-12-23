//! Meetings nobody recorded, such as a phone call: made from the user's notes, only when they ask for it. From then on
//! it is a meeting like any other, except that `meetings.from_notes` is set and there is no transcript. The notes are
//! the row in `notes` with the id of the meeting, as for every meeting, and the AI only puts them in order.

use std::sync::atomic::Ordering;

use rune::{El, Tx, row};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::calendar::{self, Assignment, Event};
use crate::db::{self, Result, Segment};
use crate::detail::Open;
use crate::jobs::Wanted;
use crate::manage::{self, Note, Revert};
use crate::ui::State;
use crate::unsaved::Place;
use crate::{actions, ai, chat, filing, gate, live, moment, summary, trash};

/// Speaker of what was written before the meeting.
pub const PREPARED: &str = "Prepared";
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
        "INSERT INTO meetings (id, title, default_title, started_at_ms, source_stamp, from_notes)
         VALUES (?1, '', 1, ?2, '', 1)",
        params![id, noted.start_ms],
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
                   AND NOT EXISTS (SELECT 1 FROM actions WHERE meeting_id = ?1 AND edited IS NOT NULL)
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

/// What it takes to tell a meeting from notes and its recording apart again.
#[derive(Clone)]
pub struct Joined {
    pub batch: i64,
    notes: String,
    recording: String,
    /// The recording right after, see `state`.
    state: String,
    /// The folder the user had put the notes in, if the recording stays in another one.
    folder: Option<String>,
}

/// Everything the user can have changed since, and the summary.
fn state(conn: &Connection, id: &str) -> Result<Option<String>> {
    let sql = "SELECT json_array(transcript_version, user_title, folder_id, folder_by_user, tags, event_id,
                   (SELECT html FROM notes WHERE id = m.id), (SELECT html FROM summaries WHERE meeting_id = m.id),
                   (SELECT group_concat(key || name) FROM speaker_names WHERE meeting_id = m.id),
                   (SELECT group_concat(heard || correct) FROM corrections WHERE meeting_id = m.id),
                   (SELECT count(*) FROM turns WHERE chat_id IN (SELECT id FROM chats WHERE meeting_id = m.id)),
                   (SELECT group_concat(id || status) FROM actions WHERE meeting_id = m.id AND status <> 'open'),
                   (SELECT group_concat(id || edited) FROM actions WHERE meeting_id = m.id),
                   (SELECT group_concat(source || start_ms || '-' || end_ms) FROM removed WHERE meeting_id = m.id),
                   (SELECT group_concat(voice || name) FROM meet_lines WHERE meeting_id = m.id AND taken),
                   EXISTS (SELECT 1 FROM no_ai WHERE id = m.id))
               FROM meetings m WHERE id = ?1";
    Ok(conn.query_row(sql, [id], |r| r.get(0)).optional()?)
}

/// The user said that these notes belong to this recording: both become one meeting, with everything they wrote and
/// set. The AI is not asked for that. As they were before, both are in the trash under `batch`.
pub fn join(conn: &mut Connection, id: &str, recording: &str, batch: i64) -> Result<Joined> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sql = "SELECT count(*) FROM meetings WHERE id = ?1 AND from_notes OR id = ?2 AND NOT from_notes";
    if tx.query_row(sql, [id, recording], |r| r.get::<_, i64>(0))? < 2 {
        return Err("One of the two meetings is no longer there.".into());
    }
    trash::keep_state(&tx, &[id, recording], batch)?;
    let worthwhile = db::summary(&tx, recording)?.worthwhile;
    let set = |column: &str| -> Result<Option<String>> {
        let sql = format!(
            "SELECT {column} FROM meetings old JOIN meetings m ON m.id = ?2 LEFT JOIN folders f ON f.id = old.folder_id
             WHERE old.id = ?1"
        );
        Ok(tx.query_row(&sql, [id, recording], |r| r.get(0))?)
    };
    let title = set("CASE WHEN old.user_title <> m.user_title THEN old.user_title END")?;
    let folder =
        set("CASE WHEN old.folder_by_user AND m.folder_by_user AND old.folder_id IS NOT m.folder_id THEN f.name END")?;

    let text = |id: &str| -> Result<Option<String>> {
        Ok(tx.query_row("SELECT html FROM notes WHERE id = ?1", [id], |r| r.get(0)).optional()?)
    };
    let (notes, own) = (text(id)?.unwrap_or_default(), text(recording)?);
    // There is room for one title only, so the other one stands above its notes.
    let escaped = |t: String| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let head = title.map_or(String::new(), |t| format!("<h3>{}</h3>", escaped(t)));
    let html = match own.as_deref().filter(|own| !own.is_empty()) {
        Some(own) => head + summary::text_of(&notes) + own,
        None => head + &notes,
    };
    if own.is_some() {
        tx.execute(
            "UPDATE notes SET original = coalesce(notes.original, old.original),
                 prep = nullif(coalesce(old.prep, '') || coalesce(notes.prep, ''), '')
             FROM notes AS old WHERE notes.id = ?2 AND old.id = ?1",
            [id, recording],
        )?;
        tx.execute("DELETE FROM notes WHERE id = ?1", [id])?;
    }
    rename(&tx, id, recording)?;
    // The summary does not know them.
    tx.execute("UPDATE notes SET html = ?2, used = NULL WHERE id = ?1", [recording, &html])?;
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
             folder_by_user = meetings.folder_by_user OR old.folder_by_user, from_notes = ?4
         FROM meetings AS old WHERE meetings.id = ?2 AND old.id = ?1",
        params![id, recording, all.join("\n"), !worthwhile],
    )?;

    // Suggestions nobody has decided about or worked on rest on the notes alone. The others are not made again.
    tx.execute(&format!("DELETE FROM actions WHERE meeting_id = ?1 AND {}", actions::REPLACED), [id])?;
    tx.execute("UPDATE actions SET meeting_id = ?2, sources = '[]' WHERE meeting_id = ?1", [id, recording])?;
    tx.execute("UPDATE OR IGNORE suggestions SET meeting_id = ?2 WHERE meeting_id = ?1", [id, recording])?;

    // What the user wrote stays among the other versions. Without a summary, it is the one to show.
    tx.execute("INSERT OR IGNORE INTO summaries (meeting_id) VALUES (?1)", [recording])?;
    let sql = "SELECT coalesce(html, ''), edited, stale, keywords, wish FROM summaries WHERE meeting_id = ?1";
    type Kept = (String, bool, bool, String, Option<String>);
    let of = |id: &str| -> Result<Option<Kept>> {
        Ok(tx.query_row(sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).optional()?)
    };
    if let (Some((html, edited, stale, keywords, wish)), Some((now, ..))) = (of(id)?, of(recording)?) {
        if now.is_empty() {
            tx.execute(
                "UPDATE summaries SET html = nullif(?2, ''), edited = ?3, stale = ?4, keywords = ?5, wish = ?6, asked = NULL
                 WHERE meeting_id = ?1",
                params![recording, html, edited, stale, keywords, wish],
            )?;
            db::index_text(&tx, recording, "keywords", keywords)?;
            if !worthwhile && !html.is_empty() {
                // It is all there is, and nothing new came along.
                let sql = "UPDATE summaries SET tried_version = m.transcript_version, attempts = 0, error = NULL
                           FROM meetings m WHERE m.id = meeting_id AND meeting_id = ?1";
                tx.execute(sql, [recording])?;
            }
        } else if edited {
            db::add_version(&tx, recording, &html, (true, stale), wish.as_deref(), db::Next::First)?;
        }
    }
    tx.execute("UPDATE versions SET meeting_id = ?2 WHERE meeting_id = ?1 AND by_user", [id, recording])?;
    db::set_setting(&tx, &db::turned_key(recording), None)?;

    drop_meeting(&tx, id)?;
    db::index_title(&tx, recording)?;
    db::index_summary(&tx, recording)?;
    trash::replaced(&tx, recording)?;
    db::index_filing(&tx)?;
    let state = state(&tx, recording)?.unwrap_or_default();
    filing::finish(tx)?;
    Ok(Joined { batch, notes: id.into(), recording: recording.into(), state, folder })
}

/// Undo: both are again what they were. Refused if that would undo more than the joining.
pub fn separate(conn: &mut Connection, joined: &Joined) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if state(&tx, &joined.recording)?.as_ref() != Some(&joined.state) {
        return Err("the meeting has been changed since.".into());
    }
    trash::put_back(&tx, &[&joined.notes, &joined.recording], joined.batch)?;
    Ok(tx.commit()?)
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
        speaker: if prepared.iter().any(|p| p == text) { PREPARED } else { "Note" }.into(),
        start_ms: 0,
        text: text.into(),
    };
    Ok((0..).zip(ai::note_lines(&notes)).map(line).collect())
}

/// What the page and the list say about such a meeting.
pub const FROM_NOTES: &str = "From your notes";

/// Below notes nobody recorded, once there is something in them and their event has begun.
pub fn offer(s: &State, open: &Open, k: &Kit) -> Option<El> {
    let known = |m: &db::Meeting| m.id == open.id;
    // About to be recorded, it becomes one by itself.
    if s.record.is_busy(&open.id) || s.is_next(Some(open)) || s.meetings.iter().any(known) {
        return None;
    }
    let planned = s.record.loose.iter().find(|l| l.id == open.id).and_then(|l| Some(l.event.as_ref()?.start_ms));
    let start = open.event.as_ref().map(|u| u.event.start_ms).or(planned);
    if start.is_some_and(|at| at > crate::record::now())
        || moment::own_words(&open.doc.text.replace(summary::LABEL, "")).trim().is_empty()
    {
        return None;
    }
    let button = Button::new("Make it a meeting").variant(ButtonVariant::Neutral).control_size(ControlSize::Regular);
    let button = button.help("For a call nobody recorded. The summary is made from these notes").build(k);
    Some(row().key("make-meeting-at").child(button.key("make-meeting").on_press(|s: &mut State, tx: &mut Tx| {
        if let Some(id) = s.open.as_ref().map(|o| o.id.clone()) {
            s.make_meeting(id, tx);
        }
    })))
}

impl State {
    /// A page for notes of a call nobody records, such as one on the phone.
    pub fn take_notes(&mut self, tx: &mut Tx) {
        let (draft, folder) = (live::draft_id(), self.manage.place);
        self.open_recording(draft.clone(), tx);
        if let (Some(back), manage::Place::Folder(folder)) = (&self.back, folder) {
            back.store.run(move |conn| {
                // The folder may be gone by now.
                let sql = "INSERT INTO notes (id, folder_id) VALUES (?1, (SELECT id FROM folders WHERE id = ?2))
                           ON CONFLICT (id) DO UPDATE SET folder_id = excluded.folder_id";
                let noted = conn.execute(sql, rusqlite::params![draft, folder]).map_err(Into::into);
                if let Err(e) = noted.and_then(|_| gate::follow(conn)) {
                    eprintln!("Cannot note the folder: {e}");
                }
            });
        }
    }

    /// Makes a meeting from notes without a recording, on the page or in the list, and has it summarized.
    pub fn make_meeting(&mut self, notes: String, tx: &mut Tx) {
        if self.record.is_busy(&notes) || self.meetings.iter().any(|m| m.id == notes) {
            return;
        }
        let Some(planner) = self.back.as_ref().map(|b| b.planner.clone()) else { return };
        tx.instant();
        self.drop_waiting_for(std::slice::from_ref(&notes));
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

    /// The user said that the notes of this meeting belong to the recording. Its page is the one that stays.
    pub fn join_recording(&mut self, id: String, recording: String, tx: &mut Tx) {
        let both = [id, recording.clone()];
        self.cancel_answers(&both);
        // Closed first, so that nothing written on the pages comes in between or after.
        self.close();
        let batch = live::micros();
        self.change(
            move |conn| Ok((join(conn, &both[0], &both[1], batch)?, chat::list(conn)?)),
            |s, (joined, chats), tx| {
                s.chat.list = chats;
                s.reload_talks();
                s.load_steps();
                let mut text = "Added your notes to the recording.".to_owned();
                if let Some(folder) = &joined.folder {
                    text += &format!(" It stays in its folder, the notes were in “{folder}”.");
                }
                // "Summarize again" is on the page that opens.
                s.note(Note { text, undo: Some(Revert::Joined(joined)), instead: None, next: None, until: 0.0 }, tx);
            },
        );
        // Loads what is there after that.
        self.open(recording, None, tx);
        if let Some(open) = &mut self.open {
            open.wanted = Some(true);
        }
    }

    pub fn take_apart(&mut self, joined: Joined, tx: &mut Tx) {
        let recording = joined.recording.clone();
        self.cancel_answers(std::slice::from_ref(&recording));
        // A summary being written has read the notes.
        if let Some(live) = self.live.as_ref().filter(|l| l.id == recording) {
            live.run.cancel.store(true, Ordering::Relaxed);
        }
        let open = self.open.as_ref().is_some_and(|o| o.id == recording);
        if open {
            self.close();
        } else {
            self.save();
        }
        let undo = joined.clone();
        self.take_back(
            Revert::Joined(undo),
            move |conn| {
                separate(conn, &joined)?;
                chat::list(conn)
            },
            |s, chats, _| {
                s.chat.list = chats;
                s.reload_talks();
                s.load_steps();
            },
        );
        if open {
            self.open(recording, None, tx);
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
    use crate::prep::tests::tap;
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
        let before = dump(&conn);
        let joined = join(&mut conn, "notes-1", "7-1", 1).unwrap();
        assert!(join(&mut conn, "notes-1", "7-1", 2).is_err(), "only once");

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
        separate(&mut conn, &joined).unwrap();
        assert_eq!(dump(&conn), before, "both as they were");
        assert!(gate::is_off(&conn, "notes-1").unwrap() && gate::is_off(&conn, "7-1").unwrap());
    }

    /// All that belongs to meetings.
    fn dump(conn: &Connection) -> Vec<String> {
        let mut all = Vec::new();
        for table in ["meetings", "notes", "summaries", "versions", "chats", "turns", "actions", "search", "segments"] {
            let mut q = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let count = q.column_count();
            let row = |r: &rusqlite::Row| {
                (0..count)
                    .map(|i| Ok(format!("{:?}", r.get::<_, rusqlite::types::Value>(i)?)))
                    .collect::<rusqlite::Result<Vec<_>>>()
            };
            all.extend(q.query_map([], row).unwrap().map(|r| format!("{table}: {:?}", r.unwrap())));
        }
        all.sort();
        all
    }

    #[test]
    fn joining_keeps_the_other_title_and_names_the_other_folder() {
        let mut conn = noted("notes-both", true);
        let folder = |conn: &Connection, name: &str| filing::create_folder(conn, name).unwrap();
        let (a, b) = (folder(&conn, "Notes"), folder(&conn, "Calls"));
        db::rename_meeting(&mut conn, "notes-1", "Price & <pictures>").unwrap();
        filing::place(&mut conn, &["notes-1".into()], Some(a), Scope::Single).unwrap();
        db::save(&mut conn, &meeting("7-1", START)).unwrap();
        db::rename_meeting(&mut conn, "7-1", "Call with Anna").unwrap();
        filing::place(&mut conn, &["7-1".into()], Some(b), Scope::Single).unwrap();
        filing::link(&mut conn, "7-1", Some(&event("e")), false).unwrap();
        let joined = join(&mut conn, "notes-1", "7-1", 1).unwrap();
        assert_eq!((get(&conn, "7-1").title.as_str(), get(&conn, "7-1").folder), ("Call with Anna", Some(b)));
        assert_eq!(joined.folder.as_deref(), Some("Notes"));
        let notes = live::notes(&conn, "7-1").unwrap().unwrap();
        assert!(notes.changed && summary::plain(&notes.html).contains("Price & <pictures>"), "{}", notes.html);

        db::rename_meeting(&mut conn, "7-1", "Changed since").unwrap();
        assert!(separate(&mut conn, &joined).is_err(), "nothing done since gets lost");
        assert_eq!(get(&conn, "7-1").title, "Changed since");
    }

    #[test]
    fn with_an_empty_recording_it_stays_a_meeting_from_notes() {
        let mut conn = noted("notes-short", true);
        db::save(&mut conn, &db::NewMeeting { segments: vec![], ..meeting("7-1", START) }).unwrap();
        filing::link(&mut conn, "7-1", Some(&event("e")), true).unwrap();
        summarize(&mut conn, ANSWER);
        join(&mut conn, "notes-1", "7-1", 1).unwrap();
        assert!(get(&conn, "7-1").from_notes, "there still is nothing else");
        assert_eq!(db::next_pending(&conn).unwrap(), None);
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
        assert!(rt.find("make-meeting").is_none(), "nothing in it");
        write(&mut rt, "Rebate of 5 %");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("transcript-button").is_some());
        // For an event, not before it begins.
        let planned = |start_ms| live::Planned {
            id: "e".into(),
            title: String::new(),
            start_ms,
            end_ms: i64::MAX,
            not_for: vec![],
        };
        let mut row = |start| {
            rt.update(move |s, _| {
                s.record.loose = vec![live::Loose {
                    id: "draft-5".into(),
                    title: None,
                    day: String::new(),
                    time: String::new(),
                    at_ms: 0,
                    tried_at_ms: None,
                    html: String::new(),
                    event: Some(planned(start)),
                }];
            });
            rt.frame(1.0 / 60.0);
            rt.find("make-meeting").is_some()
        };
        assert!(!row(i64::MAX) && row(1));
        crate::steps::tests::click(&mut rt, "make-meeting");
        let id = rt.state.open.as_ref().unwrap().id.clone();
        assert!(id.starts_with("notes-"));
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.id == id && m.from_notes));
        let conn = db::open(&dir).unwrap();
        assert!(live::notes(&conn, &id).unwrap().unwrap().html.contains("Rebate"));
        assert!(live::loose_notes(&conn).unwrap().is_empty());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("from-notes").is_some() && rt.find("make-meeting").is_none());
        rt.update(|s, _| s.transcript_open = true);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("transcript-button").is_none() && rt.find("transcript").is_none(), "there never is one");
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
    fn notes_without_a_recording_have_a_quiet_page_and_the_folder_they_began_in() {
        let (mut rt, dir, _say) = opened("notes-new", "Text");
        rt.update(|s, tx| s.back(tx));
        let conn = db::open(&dir).unwrap();
        conn.execute("INSERT INTO folders (id, name) VALUES (7, 'Client')", []).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.folder(Some(7)).is_some());
        rt.update(|s, tx| s.go(manage::Place::Folder(7), tx));
        rt.frame(1.0 / 60.0);
        let mods = rune::Mods { cmd: true, alt: true, ..Default::default() };
        rt.key(rune::KeyEvent { key: rune::Key::Command('n'), mods });
        rt.frame(1.0 / 60.0);
        let id = rt.state.open.as_ref().unwrap().id.clone();
        assert!(live::is_draft(&id) && rt.state.record.idle(), "nothing records");

        // Also where one sees it: at the button to record.
        rt.update(|s, tx| s.back(tx));
        rt.frame(1.0 / 60.0);
        rt.click("record-more");
        rt.frame(1.0 / 60.0);
        rt.key(rune::KeyEvent { key: rune::Key::Down, mods: Default::default() });
        rt.key(rune::KeyEvent { key: rune::Key::Down, mods: Default::default() });
        rt.key(rune::KeyEvent { key: rune::Key::Enter, mods: Default::default() });
        rt.frame(1.0 / 60.0);
        let id = rt.state.open.as_ref().unwrap().id.clone();
        assert!(live::is_draft(&id) && rt.state.record.idle(), "nothing records");
        rt.frame(1.0 / 60.0);
        write(&mut rt, "Phone with Anna");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("record").is_some() && rt.find("record-again").is_none());
        crate::steps::tests::click(&mut rt, "make-meeting");
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.from_notes && m.folder == Some(7)));
    }

    #[test]
    fn asks_before_a_recording_takes_the_notes_in() {
        let (mut rt, dir, _say) = opened("notes-ask", "Text");
        let mut conn = db::open(&dir).unwrap();
        live::save_notes(&conn, "event-e", NOTES).unwrap();
        live::plan(&conn, "event-e", &event("e")).unwrap();
        make(&mut conn, "event-e", "notes-1", NOW, |_, _| Ok(vec![event("e")])).unwrap();
        for id in ["6-1", "7-1"] {
            db::save(&mut conn, &meeting(id, START)).unwrap();
            // Maybe a slip in the list of events.
            filing::link(&mut conn, id, Some(&event("e")), true).unwrap();
        }
        rt.update(|s, tx| s.open("6-1".into(), None, tx));
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.recording.as_deref() == Some("6-1")));
        assert_eq!(rt.state.meetings.iter().filter(|m| m.from_notes).count(), 1, "never by itself");
        tap(&mut rt, "keep-apart");
        // On its own page, the next one is offered. Never the first again.
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.recording.as_deref() == Some("7-1")));
        rt.update(|s, tx| s.open("notes-1".into(), None, tx));
        tap(&mut rt, "join-notes");
        wait(&mut rt, |s| {
            let open = s.open.as_ref().unwrap();
            open.id == "7-1" && open.notes && open.doc.text.contains("Rebate") && s.manage.note.is_some()
        });
        assert!(!rt.state.meetings.iter().any(|m| m.id == "notes-1"));

        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| s.meetings.iter().any(|m| m.id == "notes-1"));
        assert_eq!(live::notes(&conn, "7-1").unwrap(), None);
        assert_eq!(live::notes(&conn, "notes-1").unwrap().unwrap().html, NOTES);
    }

    #[test]
    fn notes_for_no_recording_never_join_one() {
        for (name, open, folder) in [("open", true, false), ("closed", false, false), ("folder", false, true)] {
            let (mut rt, dir, _say) = opened(&format!("made-foreign-{name}"), "Text");
            let conn = db::open(&dir).unwrap();
            let folder = folder.then(|| filing::create_folder(&conn, "Private").unwrap());
            rt.update(|s, tx| s.back(tx));
            rt.state.manage.place = folder.map_or(manage::Place::All, manage::Place::Folder);
            rt.update(|s, tx| s.take_notes(tx));
            rt.frame(1.0 / 60.0);
            rt.frame(1.0 / 60.0);
            let draft = rt.state.open.as_ref().unwrap().id.clone();
            write(&mut rt, "Phone with my doctor");
            rt.update(|s, _| {
                s.save();
                s.reload();
            });
            wait(&mut rt, |s| !s.record.loose.is_empty());
            if !open {
                rt.update(|s, tx| s.back(tx));
            }
            // Begun in Hex, for something else.
            let (started_at_ms, status) = (crate::record::now() + 20_000, live::Status::Recording);
            let r = live::Recording { id: "7-1".into(), title: None, started_at_ms, status };
            rt.update(|s, tx| s.recorded(live::Event::Changed(r), tx));
            rt.state.back.as_ref().unwrap().store.flush();
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.open.as_ref().map(|o| &o.id), open.then_some(&draft), "{name}");
            assert!(live::notes(&conn, "7-1").unwrap().is_none(), "{name}");
            assert_eq!(live::loose_notes(&conn).unwrap()[0].id, draft);
            let filed: Option<i64> =
                conn.query_row("SELECT folder_id FROM notes WHERE id = ?1", [&draft], |r| r.get(0)).unwrap();
            assert_eq!(filed, folder);
        }
    }

    #[test]
    fn undo_of_joining_takes_back_nothing_else() {
        type Change = fn(&mut Connection);
        let changes: [(&str, Change); 3] = [
            ("passage", |c| {
                let version = db::transcript(c, "7-1").unwrap().version;
                trash::remove_lines(c, "7-1", version, &[0], 2).unwrap();
            }),
            ("lock", |c| gate::set_meeting(c, "7-1", true).unwrap()),
            ("folder", |c| {
                let folder = filing::folders(c).unwrap().into_iter().find(|f| f.name == "Shut").unwrap();
                gate::set_folder(c, folder.id, true).unwrap();
            }),
        ];
        for (name, change) in changes {
            let mut conn = noted(&format!("made-undo-{name}"), true);
            db::save(&mut conn, &meeting("7-1", START)).unwrap();
            filing::link(&mut conn, "7-1", Some(&event("e")), false).unwrap();
            let folder = filing::create_folder(&conn, "Shut").unwrap();
            filing::place(&mut conn, &["7-1".into()], Some(folder), filing::Scope::Single).unwrap();
            let joined = join(&mut conn, "notes-1", "7-1", 1).unwrap();
            change(&mut conn);
            let lines = db::transcript(&conn, "7-1").unwrap().lines.len();
            assert!(separate(&mut conn, &joined).is_err(), "{name}");
            assert_eq!(db::transcript(&conn, "7-1").unwrap().lines.len(), lines);
            assert_eq!(gate::is_off(&conn, "7-1").unwrap(), name != "passage");
        }
    }

    #[test]
    fn undo_never_takes_a_next_step_the_user_has_worked_on() {
        let mine = r#"[null,{"kind":"mail","to":[],"subject":"Offer","body":"Two hours of work"}]"#;
        let mut conn = noted("from-notes-join-step", true);
        db::save(&mut conn, &meeting("7-1", START)).unwrap();
        filing::link(&mut conn, "7-1", Some(&event("e")), false).unwrap();
        let mail = actions::add_mail(&conn, "7-1", "Offer", "Hello Anna").unwrap();
        let joined = join(&mut conn, "notes-1", "7-1", 1).unwrap();
        actions::save_edited(&conn, "7-1", mail, mine).unwrap();
        assert!(separate(&mut conn, &joined).is_err());

        let mut conn = noted("from-notes-unmake-step", true);
        summarize(&mut conn, ANSWER);
        let mail = actions::add_mail(&conn, "notes-1", "Offer", "Hello Anna").unwrap();
        actions::save_edited(&conn, "notes-1", mail, mine).unwrap();
        assert!(unmake(&mut conn, "notes-1", "event-e").is_err());
    }
}
