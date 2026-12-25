//! Before anything is sent to an AI for the first time, Meety asks once, and until then nothing goes there by itself.
//! What the user asks for with a click does. Only a new database gets the question (`db::open_new`): whoever had Meety
//! before this never sees it.

use rune::{El, Tx, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use rusqlite::Connection;

use crate::ai;
use crate::db::{self, Result};
use crate::settings::Area;
use crate::ui::{BODY, State, card};

/// Setting: `ASK` until there is an answer. Afterwards nothing, or with "Only new ones" the time of the answer in
/// milliseconds.
const KEY: &str = "first_summaries";
const ASK: &str = "ask";

pub fn ask_later(conn: &Connection) -> Result<()> {
    db::set_setting(conn, KEY, Some(ASK))
}

/// Nothing may go to the AI by itself yet.
pub fn is_waiting(conn: &Connection) -> Result<bool> {
    Ok(db::setting(conn, KEY)?.as_deref() == Some(ASK))
}

/// SQL: the meeting `m` with its summary `s` waits for the answer, or was before "Only new ones".
pub fn held() -> String {
    format!(
        "EXISTS (SELECT 1 FROM settings WHERE key = '{KEY}' AND (value = '{ASK}'
             OR s.tried_version IS NULL AND coalesce(m.ended_at_ms, m.started_at_ms) < CAST(value AS INTEGER)))"
    )
}

/// How many meetings the question is about. 0: there is nothing to ask.
pub fn count(conn: &Connection) -> Result<usize> {
    if !is_waiting(conn)? {
        return Ok(0);
    }
    let sql = format!(
        "SELECT count(*) FROM meetings m LEFT JOIN summaries s ON s.meeting_id = m.id WHERE {}",
        db::unanswered()
    );
    Ok(conn.query_row(&sql, [], |r| r.get(0))?)
}

fn answer(conn: &Connection, all: bool) -> Result<()> {
    let now = "SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER)";
    let since: Option<i64> = (!all).then(|| conn.query_row(now, [], |r| r.get(0))).transpose()?;
    db::set_setting(conn, KEY, since.map(|ms| ms.to_string()).as_deref())
}

impl State {
    fn answer_first(&mut self, all: bool, tx: &mut Tx) {
        tx.instant();
        self.unasked = 0;
        // `change` reloads the page as well, which then says what comes next.
        self.change(move |conn| answer(conn, all), |_, (), _| {});
    }
}

/// On the home page, and on the page of a meeting in the place of its summary.
pub fn question(s: &State, k: &Kit) -> Option<El> {
    let title = match s.unasked {
        0 => return None,
        1 => "Summarize your meeting from Hex?".to_owned(),
        n => format!("Summarize your {n} meetings from Hex?"),
    };
    let (name, to) = (ai::begin(s.ai.choice.which.name()), s.ai.choice.receiver());
    let body = format!(
        "{name} writes the summaries, so transcripts are sent to {to}, from then on after each meeting. To keep one out, \
         first choose “Never send to the AI” in its menu. Until you decide, nothing is sent by itself."
    );
    let button = |label: &str, key: &str, variant| {
        Button::new(label).variant(variant).control_size(ControlSize::Regular).build(k).key(key.to_owned())
    };
    let yes = button("Summarize", "first-all", ButtonVariant::Contrast);
    let new = button("Only new ones", "first-new", ButtonVariant::Neutral);
    let other = button("Other AI…", "first-ai", ButtonVariant::Ghost);
    let buttons = row()
        .flex_wrap()
        .gap(8.0)
        .pt(8.0)
        .child(yes.on_press(|s: &mut State, tx: &mut Tx| s.answer_first(true, tx)))
        .child(new.on_press(|s: &mut State, tx: &mut Tx| s.answer_first(false, tx)))
        .child(other.on_press(|s: &mut State, tx: &mut Tx| s.open_settings_at(Area::Ai, tx)));
    let card = card(k).gap(4.0).px(14.0).py(12.0).mb(22.0).key("first");
    Some(
        card.child(text(title).font(k.ty.ui_medium).color(k.c.text_base).wrap().role("heading"))
            .child(text(body).font(BODY).color(k.c.text_muted).wrap())
            .child(buttons),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    use super::*;
    use crate::calendar::Event;
    use crate::db::tests::{at_version, meeting};
    use crate::gate::{self, Checked};
    use crate::hex::tests::temp_dir;
    use crate::jobs::{Wanted, summarize};
    use crate::today::tests::upcoming;
    use crate::ui::tests::{wait, with_ai_after};
    use crate::{actions, briefing, filing, suggest};

    fn pending(conn: &Connection) -> Vec<String> {
        db::all_pending(conn).unwrap().into_iter().map(|(id, _)| id).collect()
    }

    /// Runs the queue for a moment and counts what goes to the AI.
    fn sent(conn: &mut Connection, wanted: &[&str]) -> usize {
        let count = Mutex::new(0);
        let (tx, requests) = channel();
        for id in wanted {
            tx.send(Wanted { id: (*id).into(), confirmed: false }).unwrap();
        }
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(tx);
        });
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            *count.lock().unwrap() += 1;
            Ok("TITLE: X\n\n- Me: Send the offer ⟦1⟧".into())
        };
        summarize(conn, &requests, ask, |_, _| {});
        count.into_inner().unwrap()
    }

    /// As released before there was the question: one meeting has a summary, one is next.
    #[test]
    fn an_update_never_asks() {
        let text = "x".repeat(300);
        let dir = at_version(
            "first-update",
            22,
            &format!(
                "INSERT INTO meetings (id, title, started_at_ms, source_stamp) VALUES ('old', 'x', 1, 'x'), ('next', 'x', 2, 'x');
                 INSERT INTO segments (meeting_id, seq, source, start_ms, end_ms, text)
                     VALUES ('old', 0, 'microphone', 0, 1, '{text}'), ('next', 0, 'microphone', 0, 1, '{text}');
                 INSERT INTO summaries (meeting_id, html, tried_version) VALUES ('old', '<p>A</p>', 1);"
            ),
        );
        let mut conn = db::open_new(&dir).unwrap();
        assert!(!is_waiting(&conn).unwrap());
        assert_eq!((count(&conn).unwrap(), db::setting(&conn, KEY).unwrap()), (0, None));
        assert_eq!(pending(&conn), ["next"], "goes on as before");
        assert_eq!(sent(&mut conn, &[]), 1);

        // Nor does one without any meeting yet, or a second start.
        let conn = db::open_new(&at_version("first-update-empty", 22, "")).unwrap();
        assert!(!is_waiting(&conn).unwrap());
        assert!(!is_waiting(&db::open(&temp_dir("first-elsewhere")).unwrap()).unwrap());
    }

    #[test]
    fn nothing_is_sent_before_the_answer() {
        let dir = temp_dir("first-new");
        let mut conn = db::open_new(&dir).unwrap();
        assert_eq!(count(&conn).unwrap(), 0, "without a meeting there is nothing to ask");
        let now = briefing::now();
        for (i, id) in ["a", "b", "secret"].into_iter().enumerate() {
            db::save(&mut conn, &meeting(id, now - 1_000 * i as i64)).unwrap();
        }
        assert_eq!((count(&conn).unwrap(), pending(&conn).len()), (3, 0));
        gate::set_meeting(&conn, "secret", true).unwrap();
        assert_eq!(count(&conn).unwrap(), 2, "can be left out before");
        assert_eq!(sent(&mut conn, &[]), 0);

        // A click is an answer for this one meeting. What would follow by itself still waits.
        assert_eq!(sent(&mut conn, &["a"]), 1);
        let never = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| panic!("not yet");
        assert!(!suggest::suggest(&mut conn, &never).unwrap());
        assert_eq!(actions::next(&conn, now, true).unwrap(), None);
        // An event with that meeting in its past, in one hour.
        let folder = filing::create_folder(&conn, "Event").unwrap();
        filing::place(&mut conn, &["a".into()], Some(folder), filing::Scope::Auto).unwrap();
        let event = Event { start_ms: now + 3_600_000, end_ms: now + 7_200_000, ..upcoming("e", "").event };
        let due = |conn: &Connection| {
            let (upcoming, _) = briefing::gather(conn, std::slice::from_ref(&event), now).unwrap().remove(0);
            assert_eq!(upcoming.meetings, ["a"]);
            upcoming.pending
        };
        assert!(!due(&conn));
        // Also after another start.
        let mut conn = db::open_new(&dir).unwrap();
        assert_eq!((count(&conn).unwrap(), sent(&mut conn, &[])), (1, 0));

        answer(&conn, true).unwrap();
        assert_eq!((count(&conn).unwrap(), pending(&conn)), (0, vec!["b".to_owned()]), "never the one left out");
        assert_eq!(actions::next(&conn, now, true).unwrap().as_deref(), Some("a"));
        assert!(due(&conn));
        assert_eq!(sent(&mut conn, &[]), 1);
    }

    #[test]
    fn only_new_ones_leaves_the_others_alone() {
        let mut conn = db::open_new(&temp_dir("first-only-new")).unwrap();
        db::save(&mut conn, &meeting("old", briefing::now() - 60_000)).unwrap();
        answer(&conn, false).unwrap();
        // Began before the answer, and ended after it.
        let during = db::NewMeeting { ended_at_ms: Some(briefing::now() + 60_000), ..meeting("during", 1) };
        db::save(&mut conn, &during).unwrap();
        db::save(&mut conn, &meeting("new", briefing::now() + 1_000)).unwrap();
        assert_eq!(pending(&conn), ["new", "during"]);
        assert_eq!(sent(&mut conn, &[]), 2);
        assert_eq!(sent(&mut conn, &["old"]), 1, "on request");
    }

    #[test]
    fn asks_on_the_home_page_and_on_the_page_of_the_meeting() {
        let (mut rt, dir, _say) = with_ai_after("first-page", |conn| ask_later(conn).unwrap());
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.unasked == 2);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("first-all").is_some() && rt.state.live.is_none());
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.summary.is_some()));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("first-new").is_some());
        // The suggestions wait for it, but only where it is.
        let offers = |s: &mut State| {
            let open = s.open.as_mut().unwrap();
            let (key, now, name) = ("system".into(), "Others".into(), "Mia Berg".into());
            open.offers.speaker = Some(crate::names::Speaker { key, now, name });
            let m = s.meetings.iter().find(|m| m.id == "m1").unwrap();
            s.turn_of(m, s.open.as_ref().unwrap()).is_some()
        };
        let summary = |s: &mut State, worthwhile| match &mut s.open.as_mut().unwrap().summary {
            Some(Ok(summary)) => summary.worthwhile = worthwhile,
            _ => panic!("no summary"),
        };
        let mut seen = |change: &dyn Fn(&mut State)| {
            change(&mut rt.state);
            let offers = offers(&mut rt.state);
            rt.update(|_, _| {});
            rt.frame(1.0 / 60.0);
            (rt.find("first-new").is_some(), offers)
        };
        assert_eq!(seen(&|_| {}), (true, false));
        assert_eq!(seen(&|s| summary(s, false)), (false, true), "too short");
        assert_eq!(seen(&|s| summary(s, true)), (true, false));
        assert_eq!(seen(&|s| s.open.as_mut().unwrap().no_ai = true), (false, true), "never sent to Claude");
        rt.update(|s, _| s.open.as_mut().unwrap().no_ai = false);
        rt.update(|s, tx| s.answer_first(true, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("first-all").is_none(), "gone at once");
        wait(&mut rt, |s| s.live.is_some());
        assert!(!is_waiting(&db::open(&dir).unwrap()).unwrap());
    }
}
