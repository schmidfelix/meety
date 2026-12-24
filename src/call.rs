//! Reminds of a call shortly before it begins, in the capsule of the recording overlay, and joins and records it on a
//! click. Nothing here ever starts, stops or opens anything by itself.

use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rune::{El, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use rusqlite::Connection;

use crate::calendar::{self, Access, Event};
use crate::db::{self, Result};
use crate::detail::Open;
use crate::hud::{self, Prompt};
use crate::live::{self, Hex, Status, Trouble};
use crate::manage;
use crate::record::now;
use crate::steps;
use crate::takeover::{ONE_AT_A_TIME, REMINDER, USER, take_over};
use crate::ui::{BODY, State};
use crate::unsaved::Place;

/// Setting: minutes before an event, "0" for no reminder.
const LEAD: &str = "call_reminder";
const LEADS: [i64; 3] = [0, 1, 5];
const DEFAULT_LEAD: i64 = 1;
/// Setting: the events the user has been reminded of, so that a restart does not do it again.
const REMINDED: &str = "calls_reminded";

const MINUTE: i64 = 60_000;
/// A reminder goes this long after the event has begun. A Mac that was asleep still gets it until then.
const LATE: i64 = 5 * MINUTE;
const POLL: Duration = Duration::from_secs(5);
/// The calendar is read anew this often, and right before reminding.
const READ: Duration = Duration::from_secs(60);
/// A recording that has to wait for Hex begins within this time after the click, or not at all.
const PATIENCE: i64 = 10 * MINUTE;

#[derive(Default)]
pub struct Calls {
    /// Events to be reminded of right now, from `watch`.
    due: Vec<Event>,
    /// Hex could not record them.
    trouble: Option<Trouble>,
    /// Those the user has answered, by identifier and start.
    answered: Vec<(String, i64)>,
    /// To be recorded as soon as Hex can. There is only ever one.
    waiting: Option<Waiting>,
    /// Notes that were to be recorded, and the recording that began in Hex instead. The user is asked whether they
    /// belong together.
    // ponytail: only until Meety quits; the notes stay in the list.
    pub passed_over: Option<(String, String)>,
    minutes: Option<i64>,
    /// `None`: not known yet.
    who: Option<Who>,
}

/// A recording the user wants while Hex is still busy with the last one.
struct Waiting {
    what: What,
    /// When the user said so.
    since: i64,
    /// The recording that has to end first. Any other one means that the user has decided otherwise.
    after: Option<String>,
    /// It took too long, so it no longer starts by itself. This stays until the user has seen it.
    missed: bool,
}

enum What {
    Event(Event),
    /// A page of notes that is already open, and the folder it goes into.
    Notes(String, Option<i64>),
}

/// Who reminds of calls.
#[derive(Debug, PartialEq)]
pub enum Who {
    Meety,
    /// Only one of both ever does.
    Hex,
    /// Meety can't, for lack of the calendar or of the capsule. So Hex may.
    NoAccess,
    NoOverlay,
    /// It is unclear whether Hex does.
    Unknown(String),
}

/// Runs as long as the app and says which events to remind of whenever that changes.
pub fn watch(conn: &Connection, hex: &Hex, synced: impl Fn(), show: impl Fn(Vec<Event>, Option<Trouble>)) {
    let (mut due, mut events, mut read) = (Vec::new(), Vec::new(), None::<i64>);
    let (mut tried, mut trouble) = (None::<Instant>, None);
    loop {
        let before = due.clone();
        let mut round = || -> Result<()> {
            let lead = lead(db::setting(conn, LEAD)?.as_deref()) * MINUTE;
            let granted = calendar::access() == Access::Granted;
            let works = lead > 0 && granted && hud::is_on(conn)?;
            // As soon as the calendar is connected or taken away, and again if Hex did not answer.
            if due_for_change(conn, works)? && tried.is_none_or(|at| at.elapsed() >= READ) {
                tried = Some(Instant::now());
                synced();
            }
            if !works {
                due.clear();
                return Ok(());
            }
            // By the clock on the wall, as an `Instant` stands still while the Mac is asleep.
            if read.is_none_or(|at| !(0..READ.as_millis() as i64).contains(&(now() - at))) {
                (events, read) = (nearby(now())?, Some(now()));
            }
            let mut seen: Vec<(String, i64)> =
                db::setting(conn, REMINDED)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            still(&mut due, &events, now());
            if fresh(&events, &seen, lead, now()).is_empty() {
                return Ok(());
            }
            // It may have been moved or canceled just now.
            (events, read) = (nearby(now())?, Some(now()));
            let new = fresh(&events, &seen, lead, now());
            // In doubt, it is up to Hex.
            if new.is_empty() || reminds(hex).unwrap_or(true) {
                return Ok(());
            }
            seen.retain(|(_, start)| *start > now() - 24 * 60 * MINUTE);
            for e in &new {
                seen.push((e.id.clone(), e.start_ms));
                seen.extend(e.copies.iter().map(|(id, _)| (id.clone(), e.start_ms)));
            }
            db::set_setting(conn, REMINDED, Some(&serde_json::to_string(&seen)?))?;
            due.extend(new);
            Ok(())
        };
        if let Err(e) = round() {
            eprintln!("Cannot remind of calls: {e}");
        }
        let still = std::mem::replace(&mut trouble, if due.is_empty() { None } else { hex.trouble() });
        if due != before || trouble != still {
            show(due.clone(), trouble);
        }
        std::thread::sleep(POLL);
    }
}

fn nearby(now: i64) -> Result<Vec<Event>> {
    let mut events = calendar::events(now - LATE, now + 15 * MINUTE)?;
    events.retain(calendar::is_call);
    Ok(events)
}

fn lead(setting: Option<&str>) -> i64 {
    setting.and_then(|s| s.parse().ok()).filter(|m| LEADS.contains(m)).unwrap_or(DEFAULT_LEAD)
}

/// Keeps what is still to be reminded of, as the calendar has it now.
fn still(due: &mut Vec<Event>, events: &[Event], now: i64) {
    let same = |d: &Event| events.iter().find(|e| e.is(&d.id) && e.start_ms == d.start_ms).cloned();
    *due = due.iter().filter_map(same).filter(|e| now < until(e)).collect();
}

fn fresh(events: &[Event], seen: &[(String, i64)], lead: i64, now: i64) -> Vec<Event> {
    let known = |e: &Event| seen.iter().any(|(id, start)| e.is(id) && *start == e.start_ms);
    events.iter().filter(|e| e.start_ms - lead <= now && now < until(e) && !known(e)).cloned().collect()
}

fn until(e: &Event) -> i64 {
    e.end_ms.min(e.start_ms + LATE)
}

/// "in 2 min", "now" or "2 min ago".
pub fn when(start_ms: i64, now: i64) -> String {
    match (start_ms - now + MINUTE - 1).div_euclid(MINUTE) {
        ahead @ 1.. => format!("in {ahead} min"),
        0 => "now".into(),
        late => format!("{} min ago", -late),
    }
}

/// Whether Hex reminds of calls. It can't while it is not running.
fn reminds(hex: &Hex) -> std::result::Result<bool, String> {
    for key in [live::REMINDER, "meetings.calendar.connected"] {
        match hex.setting(key) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) if e == live::NOT_RUNNING => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// The reminder of Hex is not yet as it should be. `works`: Meety itself is able to remind.
fn due_for_change(conn: &Connection, works: bool) -> Result<bool> {
    let taken = db::setting(conn, REMINDER.note)?;
    Ok(match works {
        true => taken.is_none_or(|t| t == "trying"),
        false => taken.is_some_and(|t| t != USER),
    })
}

/// Turns the reminder of Hex off or back on, and says who reminds then.
pub fn sync(conn: &Connection, hex: &Hex) -> Result<(i64, Who)> {
    settle(conn, hex, calendar::access() == Access::Granted)
}

/// Meety itself is able to remind.
pub fn can_remind(conn: &Connection, granted: bool) -> Result<bool> {
    Ok(granted && lead(db::setting(conn, LEAD)?.as_deref()) > 0 && hud::is_on(conn)?)
}

fn settle(conn: &Connection, hex: &Hex, granted: bool) -> Result<(i64, Who)> {
    let _one = ONE_AT_A_TIME.lock();
    let (minutes, overlay) = (lead(db::setting(conn, LEAD)?.as_deref()), hud::is_on(conn)?);
    // Only while Meety is able to remind, or nobody would.
    let done = take_over(conn, hex, &REMINDER, can_remind(conn, granted)?);
    let who = match done {
        _ if !granted => Who::NoAccess,
        _ if !overlay => Who::NoOverlay,
        Err(e) if e != live::NOT_RUNNING => Who::Unknown(e),
        _ => match reminds(hex) {
            Ok(true) => Who::Hex,
            Ok(false) => Who::Meety,
            Err(e) => Who::Unknown(e),
        },
    };
    Ok((minutes, who))
}

impl Calls {
    /// Meety is the one to remind.
    pub fn is_mine(&self) -> bool {
        self.minutes != Some(0) && self.who == Some(Who::Meety)
    }

    pub fn synced(&mut self, to: Result<(i64, Who)>) {
        match to {
            Ok((minutes, who)) => {
                (self.minutes, self.who) = (Some(minutes), Some(who));
            }
            Err(e) => eprintln!("Cannot read the reminder: {e}"),
        }
    }
}

/// Opens the call of an event, wherever it is shown. `None` if it has no link, or one is in it already.
pub fn join_button(s: &State, event: &Event, k: &Kit) -> Option<El> {
    calendar::join_link(event).filter(|_| !s.records(event))?;
    let of = event.clone();
    let button = Button::new("Join").variant(ButtonVariant::Neutral).control_size(ControlSize::Regular);
    let button = button.on_press(move |s: &mut State, tx: &mut Tx| s.join(&of, tx)).build(k);
    let button =
        button.label(format!("Join “{}”", event.title)).help("Open the call in your browser, without recording");
    Some(button.key(format!("join-{}", event.id)))
}

impl State {
    pub fn remind(&mut self, due: Vec<Event>, trouble: Option<Trouble>) {
        self.calls.trouble = trouble;
        self.calls.answered.retain(|(id, start)| due.iter().any(|e| e.is(id) && e.start_ms == *start));
        self.calls.due = due;
        self.refresh_hud();
    }

    /// Opens the call in the browser and nothing else.
    pub fn join(&mut self, event: &Event, tx: &mut Tx) {
        self.open_call(event, tx);
        self.refresh_hud();
    }

    /// Whoever chooses one call has no use for the reminder of another one at the same time.
    fn answer_all(&mut self) {
        self.calls.answered.extend(self.calls.due.iter().map(|e| (e.id.clone(), e.start_ms)));
    }

    fn open_call(&mut self, event: &Event, tx: &mut Tx) {
        self.answer_all();
        let Some(link) = calendar::join_link(event) else { return };
        if let Err(e) = steps::open_outside(link) {
            let e = format!("The call could not be opened: {e}");
            self.record.hud.failed(&e);
            self.failed(e, tx);
        }
    }

    /// Also opens the call if it has an address. A recording that is going on just continues, see `switch_to`.
    pub fn join_and_record(&mut self, event: &Event, tx: &mut Tx) {
        self.open_call(event, tx);
        if self.recording().is_none() {
            self.record_soon(event, tx);
        }
        // Only now, as the capsule would close and open again in between.
        self.refresh_hud();
    }

    /// Ends the recording that is going on and then records this event.
    pub fn switch_to(&mut self, event: &Event, tx: &mut Tx) {
        self.stop(tx);
        self.answer_all();
        self.record_soon(event, tx);
        self.refresh_hud();
    }

    fn record_soon(&mut self, event: &Event, tx: &mut Tx) {
        self.calls.answered.push((event.id.clone(), event.start_ms));
        self.wait_for_hex(What::Event(event.clone()), tx);
    }

    fn wait_for_hex(&mut self, what: What, tx: &mut Tx) {
        let after = self.record.current.as_ref().map(|r| r.id.clone());
        self.calls.waiting = Some(Waiting { what, since: now(), after, missed: false });
        self.record_waiting(true, tx);
        self.refresh_hud();
        // Hex may never say anything again.
        if let (Some(_), Some(back)) = (&self.calls.waiting, &self.back) {
            let app = back.app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(PATIENCE as u64 + 1000));
                app.update(|s: &mut State, tx| s.record_waiting(false, tx));
            });
        }
    }

    /// Hex is not done with the last recording and refuses another one until then, so this one is put down to be next.
    /// Its page is there right away. `false`: Hex is not in the way.
    pub fn record_next(&mut self, event: Option<&Event>, folder: Option<i64>, tx: &mut Tx) -> bool {
        if !self.record.is_finishing() {
            return false;
        }
        if let Some(event) = event {
            // Clicking again changes nothing, another event takes the place.
            if !self.waits_for(event) || !self.is_next(None) {
                self.open_event(event, tx);
                self.record_soon(event, tx);
            }
            return true;
        }
        match self.calls.waiting.as_ref().map(|w| &w.what) {
            Some(What::Notes(id, _)) => {
                self.open_recording(id.clone(), tx);
                self.record_missed(tx);
            }
            Some(What::Event(event)) if self.is_next(None) => self.open_event(&event.clone(), tx),
            _ => {
                let draft = live::draft_id();
                self.open_recording(draft.clone(), tx);
                self.wait_for_hex(What::Notes(draft, folder), tx);
            }
        }
        true
    }

    fn waits_for(&self, event: &Event) -> bool {
        self.calls.waiting.as_ref().is_some_and(|w| matches!(&w.what, What::Event(e) if e.id == event.id))
    }

    /// A recording is put down to be next: for this page, or for any if `None`.
    pub fn is_next(&self, page: Option<&Open>) -> bool {
        let Some(waiting) = self.calls.waiting.as_ref().filter(|w| !w.missed) else { return false };
        page.is_none_or(|open| match &waiting.what {
            What::Notes(id, _) => open.id == *id,
            What::Event(event) => {
                open.id == live::event_notes(&event.id) || open.event.as_ref().is_some_and(|u| u.event.id == event.id)
            }
        })
    }

    /// The capsule stays, and offers to record as soon as Hex can.
    pub fn open_hex(&mut self, _: &Event, tx: &mut Tx) {
        if let Err(e) = self.launch_hex() {
            self.record.hud.failed(&e);
            self.failed(e, tx);
        }
    }

    pub fn launch_hex(&self) -> std::result::Result<(), String> {
        let cli = self.back.as_ref().and_then(|b| b.hex.cli()).and_then(|cli| cli.canonicalize().ok());
        let app =
            cli.and_then(|cli| cli.ancestors().find(|p| p.extension() == Some("app".as_ref())).map(Path::to_owned));
        let app = app.unwrap_or_else(|| "/Applications/Hex.app".into());
        steps::open_outside(&app.to_string_lossy()).map_err(|e| format!("Hex could not be opened: {e}"))
    }

    pub fn dismiss_call(&mut self, event: &Event) {
        self.calls.answered.push((event.id.clone(), event.start_ms));
        self.refresh_hud();
    }

    pub fn drop_waiting(&mut self) {
        self.calls.waiting = None;
        self.refresh_hud();
    }

    /// These notes are gone, and with them what was to be recorded for them. Undo does not bring that back: a recording
    /// must never come as a surprise.
    pub fn drop_waiting_for(&mut self, ids: &[String]) {
        let Some(waiting) = &self.calls.waiting else { return };
        let page = self.notes_of(&waiting.what);
        if ids.contains(&page) || self.open.as_ref().is_some_and(|o| ids.contains(&o.id) && self.is_next(Some(o))) {
            self.drop_waiting();
        }
    }

    fn notes_of(&self, what: &What) -> String {
        match what {
            What::Notes(id, _) => id.clone(),
            What::Event(e) => self.notes_for(e).map_or_else(|| live::event_notes(&e.id), |l| l.id.clone()),
        }
    }

    /// These notes have a recording now.
    pub fn has_recording(&mut self, notes: &str) {
        self.calls.waiting.take_if(|w| matches!(&w.what, What::Notes(id, _) if id == notes));
        self.calls.passed_over.take_if(|(id, _)| id == notes);
    }

    /// Another recording began before the one that was to be next, which therefore does not start anymore.
    fn pass_over(&mut self, waiting: Waiting, recording: String, tx: &mut Tx) {
        // While Hex is being asked for the notes of an event, this may be theirs. The answer tells.
        let own = matches!(&waiting.what, What::Event(e) if self.records(e));
        if own || self.record.starting.is_some() {
            return;
        }
        self.calls.passed_over = Some((self.notes_of(&waiting.what), recording));
        if !waiting.missed {
            let words = "Another recording has begun in Hex, so yours doesn’t start.";
            self.record.hud.failed(words);
            self.failed(words.into(), tx);
        }
    }

    /// Once more, for a recording that has not started by itself.
    pub fn record_missed(&mut self, tx: &mut Tx) {
        if let Some(waiting) = self.calls.waiting.take_if(|w| w.missed) {
            self.wait_for_hex(waiting.what, tx);
        }
    }

    /// Hex takes a new recording only once it is done with the last one. `clicked`: the user asked for it just now.
    pub fn record_waiting(&mut self, clicked: bool, tx: &mut Tx) {
        let other = self.recording().filter(|_| !self.record.stopping).map(|r| r.id.clone());
        if let Some(other) = other
            && let Some(waiting) = self.calls.waiting.take_if(|w| w.after.as_ref() != Some(&other))
        {
            self.pass_over(waiting, other, tx);
        }
        let recording = self.recording().is_some();
        let (idle, starting) = (self.record.idle(), self.record.starting.is_some());
        let Some(waiting) = self.calls.waiting.as_mut().filter(|w| !w.missed && !starting) else { return };
        // If it was over already when the user said so, it goes on longer than planned.
        let over = matches!(&waiting.what, What::Event(e) if (waiting.since..=now()).contains(&e.end_ms));
        if over || now() - waiting.since > PATIENCE {
            // Nobody counts on it anymore, and a recording must never come as a surprise.
            waiting.missed = true;
            if recording {
                self.calls.waiting = None;
                self.record.hud.failed("The next recording has not started, as this one is still going on.");
            }
            return self.refresh_hud();
        }
        // Whoever is writing somewhere else must not find the rest of the sentence in these notes.
        let page = clicked || !self.front.get() || self.is_next(self.open.as_ref()) && self.open.is_some();
        let Some(waiting) = self.calls.waiting.take_if(|_| idle) else { return };
        match &waiting.what {
            What::Event(event) => self.record_event_on(event, page, tx),
            What::Notes(id, folder) => self.start(id.clone(), *folder, None),
        }
        // Until Hex has confirmed it.
        self.calls.waiting = Some(waiting);
    }

    /// It did not work, so the capsule offers it again.
    pub fn call_failed(&mut self) {
        self.offer_again();
        self.calls.waiting = None;
        self.refresh_hud();
    }

    /// Hex may still be stopping the last one, so what is to follow stays. If it is not, the reminder is back.
    pub fn stop_failed(&mut self) {
        self.offer_again();
        self.refresh_hud();
    }

    fn offer_again(&mut self) {
        if let Some(Waiting { what: What::Event(event), .. }) = &self.calls.waiting {
            self.calls.answered.retain(|(id, start)| !event.is(id) || *start != event.start_ms);
        }
    }

    /// What Hex records right now, no longer while it transcribes.
    fn recording(&self) -> Option<&live::Recording> {
        self.record.current.as_ref().filter(|r| r.status != Status::Transcribing)
    }

    /// What is being recorded is this event.
    fn records(&self, e: &Event) -> bool {
        self.recording().is_some_and(|r| {
            let titled = r.title.as_ref().is_some_and(|t| calendar::names(t, &e.title));
            titled || self.today.recorded.iter().any(|(id, of)| e.is(id) && *of == r.id)
        })
    }

    pub fn call_prompt(&self) -> Option<Prompt> {
        let (recording, starting) = (self.recording(), self.record.starting.is_some());
        let waiting = self.calls.waiting.as_ref().filter(|_| recording.is_none());
        if waiting.is_some_and(|w| !w.missed) {
            return Some(Prompt::Waiting { starting });
        }
        let open = |e: &&Event| !self.calls.answered.iter().any(|(id, start)| e.is(id) && *start == e.start_ms);
        let Some(event) = self.calls.due.iter().filter(open).find(|e| !self.records(e)) else {
            return waiting.filter(|_| !starting).map(|_| Prompt::Missed).or_else(|| self.ready_prompt());
        };
        let trouble = self.calls.trouble.filter(|_| recording.is_none());
        Some(Prompt::Call { event: event.clone(), recording: recording.is_some(), trouble })
    }

    /// For its page, from the overlay.
    pub fn show_event(&mut self, event: &Event, tx: &mut Tx) {
        self.show_window();
        self.open_event(event, tx);
    }

    /// The same as the answer to the reminder. The page has everything it offers.
    pub fn go_to_event(&mut self, event: &Event, tx: &mut Tx) {
        self.dismiss_call(event);
        self.show_event(event, tx);
    }

    fn set_reminder(&mut self, key: &'static str, value: Option<String>) {
        self.calls.who = None;
        self.keep(Place::Setting(key), value);
        let Some(app) = self.back.as_ref().map(|b| b.app.clone()) else { return };
        self.write_then(Place::Setting(key), move |_| {
            app.update(|s: &mut State, _| s.sync_hex());
            Ok(())
        });
    }
}

/// The part of the settings page.
pub fn setting(s: &State, k: &Rc<Kit>) -> El {
    let calls = &s.calls;
    let minutes = calls.minutes.unwrap_or(DEFAULT_LEAD);
    let muted = |s: String| text(s).font(k.ty.ui).color(k.c.text_muted).wrap();
    let about = "The overlay offers to open the call and to record it. Nothing starts without a click.";
    let chips = LEADS.map(|lead| {
        let on = lead == minutes;
        let label = if lead == 0 { "Off".to_owned() } else { format!("{lead} min before") };
        let color = if on { k.c.text_base } else { k.c.text_muted };
        manage::pressed_chip(row().child(text(label).font(k.ty.ui).color(color)), on, k)
            .key(format!("call-reminder-{lead}"))
            .on_press(move |s: &mut State, _: &mut Tx| {
                s.calls.minutes = Some(lead);
                s.set_reminder(LEAD, Some(lead.to_string()));
            })
    });
    let mut button = None;
    let words = match &calls.who {
        _ if minutes == 0 => None,
        Some(Who::Meety) => Some("In place of Hex’s reminder, as long as Meety is running.".to_owned()),
        Some(Who::Hex) => {
            button = Some(Button::new("Use Meety’s reminder instead of Hex’s"));
            Some("Hex reminds you already, so Meety stays quiet.".into())
        }
        Some(Who::NoAccess) => Some("Meety can only remind you once the calendar is connected.".into()),
        Some(Who::NoOverlay) => Some("Meety can only remind you while the recording overlay is on.".into()),
        Some(Who::Unknown(e)) => Some(format!("It is unclear whether Hex reminds you, so Meety stays quiet. {e}")),
        None => None,
    };
    let button = button.map(|button| {
        button
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(move |s: &mut State, _: &mut Tx| {
                // As if Meety had never touched it, so it takes over once more.
                s.set_reminder(REMINDER.note, None);
            })
            .build(k)
            .key("replace-hex-reminder")
    });
    let line = row().w_full().gap(2.0).center_y().children(chips);
    let more = words.map(|w| col().w_full().px(8.0).gap(8.0).items_start().child(muted(w)).children(button));
    let inside = col().w_full().px(6.0).py(8.0).gap(8.0).child(line).children(more);
    col().w_full().child(muted(about.into())).child(crate::ui::card(k).child(inside.font(BODY)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{Attendee, Reply};
    use crate::hud::{Hud, tests::hud};
    use crate::live::Recording;
    use crate::live::tests::{answer, asked, fake};
    use crate::prep::tests::tap;
    use crate::ui::tests::{opened, wait, write};
    use rune::Runtime;

    const MEET: &str = "https://meet.google.com/abc-defg-hij";

    fn person(is_me: bool, reply: Reply) -> Attendee {
        Attendee { name: Some(if is_me { "Ich" } else { "Gast" }.into()), email: None, is_me, reply }
    }

    /// In `minutes` from now, for half an hour.
    fn event(id: &str, minutes: i64) -> Event {
        let start_ms = now() + minutes * MINUTE;
        Event {
            id: id.into(),
            series: None,
            title: format!("Beet {id} planen"),
            start_ms,
            end_ms: start_ms + 30 * MINUTE,
            all_day: false,
            canceled: false,
            attendees: vec![person(true, Reply::Accepted), person(false, Reply::Pending)],
            link: Some(MEET.into()),
            calendar: "Arbeit".into(),
            copies: vec![],
        }
    }

    #[test]
    fn reminds_only_of_calls_i_take_part_in() {
        let e = event("a", 1);
        assert!(calendar::is_call(&e));
        assert!(calendar::is_call(&Event { link: None, ..e.clone() }), "guests are enough");
        assert!(calendar::is_call(&Event { attendees: vec![], ..e.clone() }), "so is a link");
        let not = [
            Event { attendees: vec![], link: None, ..e.clone() }, // a block of time, also one Meety added
            Event { attendees: vec![], link: Some("https://example.org/x".into()), ..e.clone() },
            Event { canceled: true, ..e.clone() },
            Event { all_day: true, ..e.clone() },
            Event { attendees: vec![person(true, Reply::Declined), person(false, Reply::Accepted)], ..e.clone() },
            Event { attendees: vec![person(false, Reply::Accepted)], ..e.clone() },
        ];
        assert!(not.iter().all(|e| !calendar::is_call(e)));
    }

    #[test]
    fn only_a_known_service_gets_opened() {
        let link = |l: &str| {
            let e = Event { link: Some(l.into()), ..event("a", 1) };
            calendar::join_link(&e).is_some()
        };
        for good in [MEET, "https://acme.zoom.us/j/123?pwd=x", "https://teams.microsoft.com/l/meetup-join/19%3a/0"] {
            assert!(link(good), "{good}");
        }
        for bad in [
            "http://meet.google.com/abc",
            "HTTPS://evil.example/meet.google.com",
            "https://meet.google.com@evil.example/",
            "https://meet.google.com:x@evil.example/",
            "https://meet.google.com\\@evil.example/",
            "https://meet.google.com.evil.example/",
            "https://evilzoom.us/j/1",
            "https://zoom.us/j/1\n--args",
            "file:///Applications/Zoom.app",
            "zoommtg://zoom.us/join?confno=1",
            "-a Calculator",
            "",
        ] {
            assert!(!link(bad), "{bad}");
        }
    }

    #[test]
    fn once_per_event_and_not_for_long() {
        let (e, now) = (event("a", 1), now());
        let copy = Event { copies: vec![("b".into(), None)], ..e.clone() };
        let new = |events: &[Event], seen: &[(String, i64)], at: i64| fresh(events, seen, MINUTE, at).len();
        assert_eq!(new(std::slice::from_ref(&e), &[], now - 2000), 0, "too early");
        assert_eq!(new(std::slice::from_ref(&e), &[], e.start_ms - MINUTE), 1);
        assert_eq!(new(std::slice::from_ref(&e), &[], e.start_ms + LATE - 1), 1, "asleep until now");
        assert_eq!(new(std::slice::from_ref(&e), &[], e.start_ms + LATE), 0);
        assert_eq!(new(&[copy], &[("b".into(), e.start_ms)], e.start_ms), 0, "seen in another calendar");
        let moved = Event { start_ms: e.start_ms + 60 * MINUTE, end_ms: e.end_ms + 60 * MINUTE, ..e.clone() };
        assert_eq!(new(std::slice::from_ref(&moved), &[("a".into(), e.start_ms)], moved.start_ms), 1);

        let mut due = vec![e.clone()];
        still(&mut due, &[Event { title: "Neu".into(), ..e.clone() }], e.start_ms);
        assert_eq!(due[0].title, "Neu");
        still(&mut due, &[moved], e.start_ms);
        assert!(due.is_empty(), "moved away");
        assert_eq!(
            [61, 60, 1, 0, -59, -60, -121].map(|s| when(s * 1000, 0)),
            ["in 2 min", "in 1 min", "in 1 min", "now", "now", "1 min ago", "2 min ago"]
        );
        assert_eq!([None, Some("0"), Some("5"), Some("7"), Some("x")].map(lead), [1, 0, 5, 1, 1]);
    }

    #[test]
    fn hex_and_meety_never_both_remind() {
        let hex = fake("erinnern");
        let conn = db::open(&hex.dir).unwrap();
        let says = |on: bool| answer(&hex, 0, &format!(r#"{{"status":"settings","settings":[{{"value":{on}}}]}}"#));
        let put = |on: bool| format!("settings|set|meetings.calendar.remind|{on}|--json|\n");
        let set = |key, value| db::set_setting(&conn, key, value).unwrap();
        says(true);
        assert_eq!(settle(&conn, &hex, false).unwrap().1, Who::NoAccess);
        set("recording_overlay", Some("off"));
        assert_eq!(settle(&conn, &hex, true).unwrap().1, Who::NoOverlay);
        assert!(!asked(&hex).contains("|set|"), "Meety can't remind, so Hex goes on");
        assert!(!due_for_change(&conn, false).unwrap());
        set("recording_overlay", None);
        set(REMINDER.note, Some(USER));
        assert_eq!(settle(&conn, &hex, true).unwrap(), (1, Who::Hex));
        assert!(!asked(&hex).contains("|set|"), "the user does not want it");
        assert!(!due_for_change(&conn, true).unwrap() && !due_for_change(&conn, false).unwrap());
        set(REMINDER.note, None);

        answer(&hex, 1, r#"{"status":"error","code":"new","message":"no"}"#);
        assert!(matches!(settle(&conn, &hex, true).unwrap().1, Who::Unknown(_)), "so Meety stays quiet");
        assert!(due_for_change(&conn, true).unwrap(), "and tries again");
        says(true);
        settle(&conn, &hex, true).unwrap();
        assert!(asked(&hex).contains(&put(false)));
        assert!(!due_for_change(&conn, true).unwrap());
        says(true);
        assert_eq!(settle(&conn, &hex, true).unwrap().1, Who::Hex, "the user turned it on again in Hex");
        says(false);
        assert_eq!(settle(&conn, &hex, true).unwrap().1, Who::Meety);
        assert!(!asked(&hex).contains("|set|"));

        assert!(due_for_change(&conn, false).unwrap());
        settle(&conn, &hex, false).unwrap();
        assert!(asked(&hex).contains(&put(true)), "without the calendar, Hex takes over again");
        says(true);
        settle(&conn, &hex, true).unwrap();
        set(LEAD, Some("0"));
        says(false);
        settle(&conn, &hex, true).unwrap();
        assert!(asked(&hex).contains(&put(true)), "as it was before");
        answer(&hex, 3, "");
        assert_eq!(reminds(&hex), Ok(false), "it does not even run");
        answer(&hex, 1, "");
        assert!(reminds(&hex).is_err());
    }

    #[test]
    fn a_new_recording_waits_until_hex_is_done() {
        let (mut rt, _dir, _ai) = opened("naechste", "Beet");
        let hex = fake("naechste-hex");
        answer(&hex, 0, r#"{"version":6,"status":"done","changed":true,"id":"7-2"}"#);
        rt.state.back.as_mut().unwrap().hex = hex.clone();
        let is_waiting = |rt: &Runtime<State>| matches!(rt.state.call_prompt(), Some(Prompt::Waiting { .. }));
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Recording);
        rt.update(|s, tx| s.record(tx));
        assert!(!is_waiting(&rt) && rt.state.open.as_ref().unwrap().id == "7-1", "it is still being recorded");

        recorded(&mut rt, "7-1", "Etwas anderes", Status::Transcribing);
        rt.update(|s, tx| s.record(tx));
        let page = rt.state.open.as_ref().unwrap().id.clone();
        assert!(is_waiting(&rt) && live::is_draft(&page) && rt.state.is_next(rt.state.open.as_ref()));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("drop-next").is_some() && rt.find("next").is_none(), "says it once");
        rt.update(|s, _| s.drop_waiting());
        assert!(!is_waiting(&rt));
        rt.update(|s, tx| s.record(tx));
        let page = rt.state.open.as_ref().unwrap().id.clone();
        rt.update(|s, tx| s.back(tx));
        rt.update(|s, tx| s.record(tx));
        assert_eq!(rt.state.open.as_ref().unwrap().id, page, "again: only shows it");
        assert_eq!(asked(&hex), "", "Hex would refuse");

        recorded(&mut rt, "7-1", "Etwas anderes", Status::Finished);
        // More news from Hex while it is starting.
        rt.update(|s, tx| s.record_waiting(false, tx));
        rt.update(|s, tx| s.record(tx));
        wait(&mut rt, |s| s.record.is_current("7-2"));
        assert_eq!(asked(&hex).matches("record|").count(), 1);
        assert!(rt.state.call_prompt().is_none() && rt.state.open.as_ref().unwrap().id == "7-2");

        // Much later it would come as a surprise.
        recorded(&mut rt, "7-2", "Beet", Status::Transcribing);
        rt.update(|s, tx| s.record(tx));
        rt.state.calls.waiting.as_mut().unwrap().since -= PATIENCE + 1;
        recorded(&mut rt, "7-2", "Beet", Status::Finished);
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Missed)) && rt.state.record.starting.is_none());
        assert!(!rt.state.is_next(rt.state.open.as_ref()));
        rt.update(|s, tx| s.record_missed(tx));
        assert!(rt.state.record.starting.is_some(), "only if the user still wants it");
    }

    #[test]
    fn begins_without_taking_the_page_away() {
        let (mut rt, _dir, _ai) = opened("ungestoert", "Beet");
        let hex = fake("ungestoert-hex");
        answer(&hex, 0, r#"{"version":6,"status":"done","changed":true,"id":"7-2"}"#);
        rt.state.back.as_mut().unwrap().hex = hex.clone();
        let open = |rt: &Runtime<State>| rt.state.open.as_ref().unwrap().id.clone();
        let next = event("a", 1);
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Transcribing);
        rt.update(|s, tx| s.join_and_record(&next, tx));
        assert_eq!(open(&rt), "m1");
        rt.state.front.set(true);
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Finished);
        wait(&mut rt, |s| s.record.is_current("7-2"));
        assert_eq!(open(&rt), "m1", "the user is writing there");
        assert!(asked(&hex).contains(&format!("--title={}", next.title)), "{}", asked(&hex));

        recorded(&mut rt, "7-2", &next.title, Status::Transcribing);
        rt.update(|s, tx| s.join_and_record(&event("b", 1), tx));
        rt.state.front.set(false);
        recorded(&mut rt, "7-2", &next.title, Status::Finished);
        assert_eq!(open(&rt), "event-b", "ready for notes when the user comes back");
    }

    #[test]
    fn keeps_the_promise_although_stopping_seems_to_fail() {
        let (mut rt, _dir, _ai) = opened("langsam", "Beet");
        let hex = fake("langsam-hex");
        answer(&hex, 1, r#"{"status":"error","code":"timeout","message":"Hex did not answer in time"}"#);
        rt.state.back.as_mut().unwrap().hex = hex.clone();
        let next = event("a", -4);
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Recording);
        rt.update(|s, _| s.remind(vec![next.clone()], None));
        rt.update(|s, tx| s.switch_to(&next, tx));
        wait(&mut rt, |s| !s.record.stopping);
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Call { recording: true, .. })), "it can be tried again");
        answer(&hex, 0, r#"{"version":6,"status":"done","changed":true,"id":"7-2"}"#);
        rt.update(|s, _| s.remind(vec![], None));
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Recording);
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Transcribing);
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Waiting { .. })));
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Finished);
        wait(&mut rt, |s| s.record.is_current("7-2"));
        assert!(rt.state.calls.waiting.is_none());
    }

    #[test]
    fn says_so_if_hex_never_gets_done() {
        let (mut rt, _dir, _ai) = opened("nie", "Beet");
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Transcribing);
        rt.update(|s, tx| s.record(tx));
        let page = rt.state.open.as_ref().unwrap().id.clone();
        rt.state.calls.waiting.as_mut().unwrap().since -= PATIENCE + 1;
        rt.update(|s, tx| s.record_waiting(false, tx));
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Missed)), "without any news from Hex");
        rt.update(|s, tx| s.record(tx));
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Waiting { .. })), "the user still wants it");
        assert_eq!(rt.state.open.as_ref().unwrap().id, page);

        let mut over = event("a", -40);
        rt.update(|s, tx| s.record_event(&over, tx));
        assert!(rt.state.is_next(None), "it goes on longer than planned");
        rt.state.calls.waiting.as_mut().unwrap().since -= 20 * MINUTE;
        rt.update(|s, tx| s.record_waiting(false, tx));
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Missed)));
        over.id = "b".into();
        rt.update(|s, _| s.remind(vec![over], None));
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Call { .. })), "the next call goes first");
        recorded(&mut rt, "7-9", "Von Hand", Status::Recording);
        assert!(rt.state.calls.waiting.is_none(), "recorded after all");
    }

    #[test]
    fn records_the_event_of_the_page_next() {
        let (mut rt, _dir, _ai) = opened("naechster-termin", "Beet");
        let (a, b) = (event("a", 1), event("b", 1));
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Transcribing);
        rt.update(|s, tx| s.record_event(&a, tx));
        assert!(rt.state.waits_for(&a) && rt.state.is_next(rt.state.open.as_ref()));
        rt.update(|s, tx| s.record_event(&b, tx));
        assert!(rt.state.waits_for(&b) && !rt.state.waits_for(&a), "the last word counts");
    }

    fn recorded(rt: &mut Runtime<State>, id: &str, title: &str, status: Status) {
        let r = Recording { id: id.into(), title: Some(title.into()), started_at_ms: now(), status };
        rt.update(|s, tx| s.recorded(live::Event::Changed(r), tx));
    }

    #[test]
    fn a_click_records_the_right_event_and_never_ends_another_recording() {
        let (mut rt, _dir, _ai) = opened("anruf", "Beet");
        let hex = fake("anruf-hex");
        answer(&hex, 0, r#"{"version":6,"status":"done","changed":true,"id":"7-2"}"#);
        rt.state.back.as_mut().unwrap().hex = hex.clone();
        let next = event("a", 1);
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Recording);
        rt.update(|s, _| s.remind(vec![next.clone()], None));
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Call { recording: true, .. })));
        rt.update(|s, tx| s.join_and_record(&next, tx));
        assert_eq!((asked(&hex).as_str(), rt.state.call_prompt().is_none()), ("", true), "only joins");
        assert!(rt.state.calls.waiting.is_none());

        rt.update(|s, _| s.calls.answered.clear());
        rt.update(|s, tx| s.show_event(&next, tx));
        assert!(rt.state.call_prompt().is_some(), "only a look");
        rt.update(|s, tx| s.go_to_event(&next, tx));
        assert!(rt.state.call_prompt().is_none() && rt.state.open.as_ref().unwrap().id == "event-a");

        rt.update(|s, _| s.calls.answered.clear());
        // Two at the same time: choosing one answers both.
        rt.update(|s, _| s.remind(vec![next.clone(), Event { link: None, ..event("b", 1) }], None));
        rt.update(|s, tx| s.switch_to(&next, tx));
        wait(&mut rt, |_| asked(&hex).contains("meetings|stop|--json|--id=7-1|"));
        assert!(rt.state.calls.waiting.is_some() && !asked(&hex).contains("record|"));
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Transcribing);
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Waiting { starting: false })));
        assert!(!asked(&hex).contains("record|"), "Hex would refuse");
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Finished);
        assert_eq!(rt.state.open.as_ref().unwrap().id, live::event_notes("a"), "with the notes for this event");
        wait(&mut rt, |s| s.record.is_current("7-2"));
        assert!(asked(&hex).contains("record|--json|--title=Beet a planen|"));
        assert!(rt.state.calls.waiting.is_none() && rt.state.call_prompt().is_none());
        assert_eq!(rt.state.today.recorded.get("a").map(String::as_str), Some("7-2"));
    }

    #[test]
    fn a_call_can_be_joined_where_its_event_is_shown() {
        let (mut rt, _dir, _ai) = opened("anruf-zeile", "Beet");
        let hex = fake("anruf-zeile-hex");
        answer(&hex, 0, r#"{"version":6,"status":"done","changed":true,"id":"7-2"}"#);
        rt.state.back.as_mut().unwrap().hex = hex.clone();
        let soon = |id: &str, minutes, link: bool| {
            let mut u = crate::today::tests::upcoming(id, "");
            u.event = Event { link: link.then(|| MEET.into()), ..event(id, minutes) };
            u.near = minutes < 10;
            u
        };
        rt.set_viewport((1080.0, 720.0), 1.0);
        let show = |rt: &mut Runtime<State>, list: Vec<crate::briefing::Upcoming>| {
            rt.update(|s, tx| {
                s.today.list = list;
                s.back(tx);
            });
            rt.frame(1.0 / 60.0);
        };
        let has = |rt: &Runtime<State>, key: &str| rt.find(key).is_some();
        show(&mut rt, vec![soon("a", 60, true), soon("b", 90, true)]);
        assert!(!has(&rt, "join-record-a") && !has(&rt, "join-a") && has(&rt, "record-a"), "not yet");
        show(&mut rt, vec![soon("a", 1, false)]);
        assert!(!has(&rt, "join-record-a") && has(&rt, "record-a"), "no link");
        show(&mut rt, vec![soon("a", 1, true), soon("b", 2, true)]);
        assert!(has(&rt, "join-record-a") && !has(&rt, "record-a") && !has(&rt, "join-record-b"));

        // Its page has both. During another recording one can only join.
        let next = soon("a", 1, true);
        rt.update(|s, tx| s.open_event(&next.event, tx));
        rt.frame(1.0 / 60.0);
        assert!(has(&rt, "join-a") && has(&rt, "record"));
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Recording);
        rt.frame(1.0 / 60.0);
        assert!(has(&rt, "join-a") && !has(&rt, "record"));
        show(&mut rt, vec![next]);
        assert!(has(&rt, "join-a") && !has(&rt, "join-record-a"));
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Finished);
        rt.frame(1.0 / 60.0);
        crate::steps::tests::click(&mut rt, "join-record-a");
        wait(&mut rt, |s| s.record.is_current("7-2"));
        assert!(asked(&hex).contains("record|--json|--title=Beet a planen|"));
        rt.update(|s, tx| s.back(tx));
        rt.frame(1.0 / 60.0);
        assert!(!has(&rt, "join-a"), "one is in it");
    }

    #[test]
    fn a_refused_start_is_offered_again() {
        let (mut rt, _dir, _ai) = opened("anruf-nein", "Beet");
        let hex = fake("anruf-nein-hex");
        answer(&hex, 3, "");
        rt.state.back.as_mut().unwrap().hex = hex;
        let next = event("a", 1);
        rt.update(|s, _| s.remind(vec![next.clone()], None));
        rt.update(|s, tx| s.join_and_record(&next, tx));
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Waiting { starting: true })));
        wait(&mut rt, |s| s.record.starting.is_none());
        assert!(matches!(rt.state.call_prompt(), Some(Prompt::Call { recording: false, .. })));
        rt.update(|s, _| s.dismiss_call(&next));
        rt.update(|s, _| s.remind(vec![next.clone()], None));
        assert!(rt.state.call_prompt().is_none(), "answered");
    }

    #[test]
    fn a_recording_of_the_same_event_needs_no_reminder() {
        let (mut rt, _dir, _ai) = opened("anruf-schon", "Beet");
        recorded(&mut rt, "7-1", "Beet a planen", Status::Recording);
        rt.update(|s, _| s.remind(vec![event("a", 1)], None));
        assert!(rt.state.call_prompt().is_none(), "Hex records it already");
    }

    #[test]
    fn the_reminder_becomes_the_recording_in_the_same_place() {
        let mut rt = hud();
        let ask = Prompt::Call { event: event("a", 1), recording: true, trouble: None };
        assert_eq!(ask.wording().0, "Next call in 1 min", "without the name, as the screen may be shared");
        let recording = rt.state.shown.clone();
        rt.update(|h, tx| h.show(recording.clone(), Some(ask), tx));
        rt.frame(0.1);
        let settled = |rt: &mut Runtime<Hud>| {
            let mut settled = false;
            rt.update(|h, tx| settled = h.settled(tx));
            settled
        };
        assert!(!settled(&mut rt), "a click now was meant for what was there before");
        rt.frame(0.6);
        assert!(settled(&mut rt));
        let ask = Prompt::Call { event: event("a", 1), recording: false, trouble: None };
        assert_eq!(ask.wording(), ("Beet a planen".into(), "meet.google.com".into()));
        rt.update(|h, tx| h.show(None, Some(ask), tx));
        rt.frame(0.6);
        let seen = rt.state.seen;
        rt.update(|h, tx| h.show(recording, None, tx));
        rt.frame(0.01);
        assert!(rt.animating(), "no jump");
        rt.frame(1.0);
        assert_eq!(rt.state.seen, seen);
    }

    #[test]
    fn nothing_is_recorded_for_deleted_notes() {
        type Delete<'a> = &'a dyn Fn(&mut Runtime<State>, &str);
        let (mut rt, _dir, _ai) = opened("call-deleted", "Beet");
        let hex = fake("call-deleted-hex");
        answer(&hex, 0, r#"{"version":6,"status":"done","changed":true,"id":"7-2"}"#);
        rt.state.back.as_mut().unwrap().hex = hex.clone();
        let from_list = |rt: &mut Runtime<State>, page: &str| {
            rt.update(|s, tx| s.back(tx));
            rt.update(|s, tx| s.delete(vec![page.into()], tx));
        };
        let with_key = |rt: &mut Runtime<State>, _: &str| {
            rt.frame(1.0 / 60.0);
            rt.update(|_, tx| tx.blur());
            rt.frame(1.0 / 60.0);
            let mods = rune::Mods { cmd: true, ..Default::default() };
            rt.key(rune::KeyEvent { key: rune::Key::Backspace, mods });
            rt.frame(1.0 / 60.0);
            assert!(rt.state.open.is_none());
        };
        let made = |rt: &mut Runtime<State>, page: &str| rt.update(|s, tx| s.make_meeting(page.into(), tx));
        let gone: [Delete; 3] = [&from_list, &with_key, &made];
        for (i, gone) in gone.iter().enumerate() {
            recorded(&mut rt, "7-1", "Etwas anderes", Status::Transcribing);
            rt.update(|s, tx| s.record(tx));
            let page = rt.state.open.as_ref().unwrap().id.clone();
            assert!(rt.state.is_next(None));
            gone(&mut rt, &page);
            assert!(!rt.state.is_next(None), "{i}");
            rt.update(|s, tx| s.undo(tx));
            recorded(&mut rt, "7-1", "Etwas anderes", Status::Finished);
            assert!(!rt.state.is_next(None) && rt.state.record.starting.is_none(), "{i}, also after undo");
        }

        // The same for an event, but not for other notes.
        recorded(&mut rt, "7-1", "Etwas anderes", Status::Transcribing);
        let event = event("a", 1);
        rt.update(|s, tx| assert!(s.record_next(Some(&event), None, tx)));
        rt.update(|s, tx| s.delete(vec!["m2".into()], tx));
        assert!(rt.state.is_next(None));
        rt.update(|s, tx| s.delete(vec![live::event_notes("a")], tx));
        assert!(!rt.state.is_next(None));
    }

    /// One started in Hex itself gets ahead of the one that is to be next.
    #[test]
    fn asks_about_the_notes_another_recording_got_ahead_of() {
        for (case, own, answer) in
            [("draft", false, "use-notes"), ("there", true, "use-notes"), ("no", false, "leave-notes")]
        {
            let (mut rt, dir, _ai) = opened(&format!("zuvor-{case}"), "Beet");
            recorded(&mut rt, "7-1", "x", Status::Transcribing);
            rt.update(|s, tx| s.record(tx));
            let page = rt.state.open.as_ref().unwrap().id.clone();
            write(&mut rt, "Agenda");
            recorded(&mut rt, "7-2", "x", Status::Recording);
            assert!(rt.state.calls.waiting.is_none() && rt.state.record.starting.is_none(), "one at a time");
            assert!(rt.state.manage.note.as_ref().unwrap().text.starts_with("Another recording has begun"));
            assert_eq!(rt.state.open.as_ref().unwrap().id, page, "not without asking");
            rt.frame(1.0 / 60.0);
            assert!(rt.find("offer").is_some(), "on the page of the notes");
            if own {
                rt.update(|s, tx| s.open("7-2".into(), None, tx));
                rt.frame(1.0 / 60.0);
                write(&mut rt, "Own");
                wait(&mut rt, |s| s.record.loose.iter().any(|l| l.id == page));
            }
            tap(&mut rt, answer);
            assert!(rt.find("offer").is_none());
            // Nothing is written before the page knows what there is.
            wait(&mut rt, |s| s.open.as_ref().unwrap().loaded);
            rt.update(|s, _| s.save());
            rt.state.back.as_ref().unwrap().store.flush();
            let conn = db::open(&dir).unwrap();
            let html = |id: &str| live::notes(&conn, id).unwrap().map_or(String::new(), |n| n.html);
            let (theirs, left) = (html("7-2"), html(&page));
            let used = answer == "use-notes";
            assert_eq!((theirs.contains("Agenda"), left.contains("Agenda")), (used, !used), "{case}");
            assert_eq!(theirs.contains("Own"), own, "{case}: {theirs}");
        }
    }

    #[test]
    fn an_event_that_is_being_recorded_was_not_passed_over() {
        let (mut rt, _dir, _ai) = opened("zuvor-termin", "Beet");
        for (id, title, passed) in [("7-2", "Beet a planen", false), ("7-3", "Etwas anderes", true)] {
            recorded(&mut rt, "7-1", "x", Status::Transcribing);
            rt.update(|s, tx| s.record_event(&event("a", 1), tx));
            recorded(&mut rt, id, title, Status::Recording);
            assert_eq!(rt.state.calls.passed_over.is_some(), passed, "{title}");
            recorded(&mut rt, id, title, Status::Finished);
        }
    }

    #[test]
    fn a_recording_or_notes_can_do_without_their_folder() {
        let (mut rt, dir, _ai) = opened("ordner-weg", "Beet");
        let hex = fake("ordner-weg-hex");
        rt.state.back.as_mut().unwrap().hex = hex.clone();
        let conn = db::open(&dir).unwrap();
        conn.execute("INSERT INTO folders (id, name) VALUES (7, 'Beete')", []).unwrap();
        let row = |id: &str| {
            let sql = "SELECT folder_id, tried_at_ms IS NOT NULL FROM notes WHERE id = ?1";
            conn.query_row(sql, [id], |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, bool>(1)?))).unwrap()
        };
        let page = |rt: &Runtime<State>| rt.state.open.as_ref().unwrap().id.clone();
        recorded(&mut rt, "7-1", "x", Status::Transcribing);
        rt.update(|s, tx| {
            s.back(tx);
            s.manage.place = manage::Place::Folder(7);
            s.record(tx);
        });
        conn.execute("DELETE FROM folders WHERE id = 7", []).unwrap();
        answer(&hex, 1, r#"{"status":"error","code":"timeout","message":"late"}"#);
        recorded(&mut rt, "7-1", "x", Status::Finished);
        let draft = page(&rt);
        wait(&mut rt, |s| s.record.starting.is_none());
        rt.state.back.as_ref().unwrap().store.flush();
        assert_eq!(row(&draft), (None, true), "a recording that turns up late still finds them");

        rt.update(|s, tx| {
            s.back(tx);
            s.manage.place = manage::Place::Folder(7);
            s.take_notes(tx);
        });
        rt.state.back.as_ref().unwrap().store.flush();
        assert_eq!(row(&page(&rt)), (None, false));
    }
}
