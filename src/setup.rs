//! The first page of a new installation: what Meety would set in Hex, and only after a click it does. Until there is an
//! answer, nothing in Hex is changed (`takeover::take_over` waits as well). Only a new database gets it by itself
//! (`db::open_new`), and the settings open it again.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use rune::tok::TextStyle;
use rune::{El, Key, KeyEvent, LiveRegion, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, glyphs};
use rusqlite::Connection;
use serde_json::Value;

use crate::calendar::{self, Access};
use crate::db::{self, Result};
use crate::detail::{BOX, BOX_DONE};
use crate::live::{Hex, Kept, NOT_RUNNING};
use crate::takeover::{self, INDICATOR, MUTE, ONE_AT_A_TIME, REMINDER, USER};
use crate::ui::{BODY, FIGURE, State, TITLE, TITLE_NARROW, card, card_row, hex_buttons, scroller};
use crate::{call, hud};

/// Setting: `ASK` until the page was answered, afterwards nothing.
const KEY: &str = "hex_setup";
const ASK: &str = "ask";
/// So often it looks whether Hex is there by now.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });

pub fn ask_later(conn: &Connection) -> Result<()> {
    db::set_setting(conn, KEY, Some(ASK))
}

/// Nothing in Hex may be changed yet.
pub fn is_waiting(conn: &Connection) -> Result<bool> {
    Ok(db::setting(conn, KEY)?.as_deref() == Some(ASK))
}

#[derive(Clone, Debug, PartialEq)]
enum Step {
    /// It is like that in Hex, as Hex itself says. `now`: only since the click.
    Done { now: bool },
    Offered {
        ticked: bool,
        /// Why it did not work.
        failed: Option<String>,
    },
    /// Hex lets nobody change it.
    Locked,
}

/// One change, in the words of the page.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    key: &'static str,
    what: &'static str,
    why: String,
    now: &'static str,
    then: &'static str,
    /// What it takes in Hex, in this order.
    sets: Vec<(&'static str, &'static str)>,
    step: Step,
}

impl Row {
    fn is_ticked(&self) -> bool {
        matches!(self.step, Step::Offered { ticked: true, .. })
    }

    fn is_open(&self) -> bool {
        matches!(self.step, Step::Offered { .. })
    }
}

/// What Meety itself is able to show in place of Hex.
#[derive(Clone, Copy)]
struct Own {
    capsule: bool,
    reminder: bool,
}

/// What Hex says.
struct Found {
    rows: Vec<Row>,
    /// Where it saves its files, if it says so.
    folder: Option<String>,
}

enum Look {
    Looking,
    /// There is no Hex on this Mac.
    Missing,
    /// It is not running or not set up yet. With a readable reason.
    Closed(String),
    /// It answers, but not to this.
    Unclear(String),
    Found(Found),
}

pub struct Setup {
    look: Look,
    /// The question of a new installation. Otherwise opened from the settings, and above them.
    first: bool,
    /// Of the last look, as only its answer counts.
    number: u64,
    busy: bool,
    applied: bool,
}

impl Setup {
    pub fn new(first: bool) -> Self {
        Setup { look: Look::Looking, first, number: 0, busy: false, applied: false }
    }

    fn rows(&self) -> &[Row] {
        if let Look::Found(found) = &self.look { &found.rows } else { &[] }
    }
}

type Settings = HashMap<String, Value>;

fn read(hex: &Hex) -> std::result::Result<Settings, Look> {
    let reply = hex.call(&["settings", "list", "--json"]).map_err(|e| match e.code.as_str() {
        "missing" => Look::Missing,
        "not-running" | "not-ready" => Look::Closed(e.message),
        _ => Look::Unclear(e.message),
    })?;
    let all = reply["settings"].as_array().into_iter().flatten();
    Ok(all.filter_map(|s| Some((s["key"].as_str()?.to_owned(), s.clone()))).collect())
}

/// Everything Meety has a wish for, in the order of the page. What this version of Hex does not have is left out, and so
/// is a value nobody here knows.
fn plan(settings: &Settings, own: Own) -> Vec<Row> {
    let there = |key: &str| settings.get(key).filter(|s| s["available"] != false);
    let step = |right: bool, writable: bool| match (right, writable) {
        (true, _) => Step::Done { now: false },
        (_, false) => Step::Locked,
        _ => Step::Offered { ticked: true, failed: None },
    };
    let switch = |key: &'static str, to: bool, what, why: &str| {
        let setting = there(key)?;
        let now = setting["value"].as_bool()?;
        let word = |on| if on { "On" } else { "Off" };
        let sets = vec![(key, if to { "true" } else { "false" })];
        let step = step(now == to, setting["writable"] != false);
        Some(Row { key, what, why: why.into(), now: word(now), then: word(to), sets, step })
    };
    let transcripts = || {
        let (key, audio) = ("meetings.retention", "meetings.audio_retention");
        let setting = there(key)?;
        // Without a choice, Hex keeps new meetings for a week.
        let now = Kept::read(&setting["value"], Kept::Days(7))?;
        let (word, days) = match now {
            Kept::Days(1) => ("day", "1 day"),
            Kept::Days(7) => ("week", "7 days"),
            Kept::Days(_) => ("month", "30 days"),
            Kept::Forever => ("forever", "Always"),
        };
        let mut sets = Vec::new();
        let sound = there(audio).and_then(|s| Some((s, Kept::read(&s["value"], Kept::Forever)?)));
        let why = match sound {
            // It follows the meetings and would pile up with them, so its time is set to what it is now.
            Some((s, _)) if follows(&s["value"]) && s["writable"] != false && now != Kept::Forever => {
                sets.push((audio, word));
                format!("So none is gone before Meety has read it. The audio goes after {days}.")
            }
            Some((s, Kept::Days(n))) if !follows(&s["value"]) => {
                format!("So none is gone before Meety has read it. The audio goes after {}.", in_days(n))
            }
            _ => "So none is gone before Meety has read it. The audio stays as well.".into(),
        };
        sets.push((key, "forever"));
        let step = step(now == Kept::Forever, setting["writable"] != false);
        Some(Row { key, what: "Keep transcripts", why, now: days, then: "Always", sets, step })
    };
    let rows = [
        switch("meetings.enabled", true, "Record meetings", "Without it, Hex records no calls and Meety stays empty."),
        transcripts(),
        switch(
            "labs.speaker_diarization",
            true,
            "Tell voices apart",
            "So a transcript shows which of the others spoke. Hex does this on your Mac.",
        ),
        switch(
            MUTE.key,
            true,
            "Microphone switch",
            "“Leave me out” takes your voice out of a recording. Others in the call still hear you.",
        ),
        // Without Meety's own, nothing would show that something is being recorded.
        own.capsule
            .then(|| {
                switch(INDICATOR.key, false, "Hex’s own indicator", "Meety shows a capsule of its own while recording.")
            })
            .flatten(),
        own.reminder
            .then(|| switch(REMINDER.key, false, "Hex’s own reminder", "Meety reminds you before a call itself."))
            .flatten()
            .filter(Row::is_open),
    ];
    rows.into_iter().flatten().collect()
}

fn follows(value: &Value) -> bool {
    value.is_null() || value == "none"
}

fn in_days(n: u32) -> String {
    if n == 1 { "1 day".into() } else { format!("{n} days") }
}

fn found(settings: &Settings, own: Own) -> Found {
    let folder = settings.get("meetings.output_folder").filter(|s| s["available"] != false).map(|s| {
        let path = s["value"].as_str().filter(|p| *p != "none").unwrap_or("~/Documents/Hex Meetings");
        let home = std::env::var("HOME").unwrap_or_default();
        match path.strip_prefix(&home).filter(|rest| !home.is_empty() && rest.starts_with('/')) {
            Some(rest) => format!("~{rest}"),
            None => path.to_owned(),
        }
    });
    Found { rows: plan(settings, own), folder }
}

/// Runs the CLI, so not for the UI thread.
fn look(conn: &Connection, hex: &Hex) -> Look {
    let capsule = hud::is_on(conn).unwrap_or(false);
    let reminder = call::can_remind(conn, calendar::access() == Access::Granted).unwrap_or(false);
    match read(hex) {
        Ok(settings) => Look::Found(found(&settings, Own { capsule, reminder })),
        Err(why) => why,
    }
}

/// Makes the changes that are ticked and says what became of them, going only by what Hex says afterwards.
fn apply(conn: &Connection, hex: &Hex, mut rows: Vec<Row>) -> Result<Vec<Row>> {
    let _one = ONE_AT_A_TIME.lock();
    let note = |row: &Row, how: &str| match takeover::ALL.iter().find(|c| c.key == row.key) {
        Some(change) => db::set_setting(conn, change.note, Some(how)),
        None => Ok(()),
    };
    let mut refused = HashMap::new();
    for row in rows.iter().filter(|r| r.is_open()) {
        if !row.is_ticked() {
            // Never by itself later on, either. "Leave me out" is a click of its own.
            if row.key != MUTE.key {
                note(row, USER)?;
            }
            continue;
        }
        note(row, "trying")?;
        let done = row.sets.iter().try_for_each(|(key, to)| match takeover::is_trial() {
            true => Err("This copy of Meety leaves the real Hex alone.".into()),
            false => hex.set_to(key, to),
        });
        if let Err(e) = done {
            refused.insert(row.key, e);
        }
    }
    let settings = read(hex);
    for row in rows.iter_mut().filter(|r| r.is_ticked()) {
        let is = |(key, to): &(&str, &str)| match &settings {
            Ok(settings) => settings.get(*key).is_some_and(|s| match &s["value"] {
                Value::Bool(on) => on.to_string() == *to,
                value => value == to,
            }),
            Err(_) => false,
        };
        if row.sets.iter().all(is) {
            note(row, "on")?;
            row.step = Step::Done { now: true };
            continue;
        }
        let why = match &settings {
            Ok(_) => {
                let why = refused.remove(row.key);
                format!("Not changed. {}", why.unwrap_or_else(|| "Hex says it is still as before.".into()))
            }
            Err(Look::Closed(e) | Look::Unclear(e)) => format!("Nobody knows whether it worked. {e}"),
            Err(_) => "Nobody knows whether it worked, as Hex is gone.".into(),
        };
        row.step = Step::Offered { ticked: true, failed: Some(why) };
    }
    // That was the answer. After a failure it is asked again, unless the user goes on without.
    if !rows.iter().any(Row::is_ticked) {
        db::set_setting(conn, KEY, None)?;
    }
    Ok(rows)
}

/// The user wants Hex as it is, so Meety never changes it by itself.
fn decline(conn: &Connection) -> Result<()> {
    let _one = ONE_AT_A_TIME.lock();
    for change in [&INDICATOR, &REMINDER] {
        db::set_setting(conn, change.note, Some(USER))?;
    }
    db::set_setting(conn, KEY, None)
}

impl State {
    /// The page, if it is what the window shows.
    pub fn at_setup(&self) -> Option<&Setup> {
        self.setup.as_ref().filter(|setup| match &self.settings {
            Some(_) => !setup.first,
            None => setup.first && self.open.is_none() && self.full_talk().is_none(),
        })
    }

    /// From the settings.
    fn check_setup(&mut self, tx: &mut Tx) {
        tx.instant();
        self.setup = Some(Setup::new(false));
        self.look_at_hex();
    }

    /// Reads what Hex has, and goes on by itself until there is something to show.
    pub fn look_at_hex(&mut self) {
        self.look_after(Duration::ZERO);
    }

    fn look_after(&mut self, pause: Duration) {
        let (Some(setup), Some(back)) = (&mut self.setup, &self.back) else { return };
        if matches!(setup.look, Look::Found(_)) {
            return;
        }
        setup.number += 1;
        let (number, dir, hex, app) = (setup.number, back.dir.clone(), back.hex.clone(), back.app.clone());
        std::thread::spawn(move || {
            std::thread::sleep(pause);
            let look = match db::open(&dir) {
                Ok(conn) => look(&conn, &hex),
                Err(e) => Look::Unclear(e.to_string()),
            };
            app.update(move |s: &mut State, tx: &mut Tx| {
                let Some(setup) = s.setup.as_mut().filter(|setup| setup.number == number) else { return };
                tx.instant();
                setup.look = look;
                s.check_hex();
                // Once the window can be seen again, it looks again.
                if tx.window_visible() {
                    s.look_after(LOOK);
                }
            });
        });
    }

    fn tick_setup(&mut self, key: &str) {
        let Some(Setup { look: Look::Found(found), busy: false, .. }) = &mut self.setup else { return };
        if let Some(Row { step: Step::Offered { ticked, .. }, .. }) = found.rows.iter_mut().find(|r| r.key == key) {
            *ticked = !*ticked;
        }
    }

    fn apply_setup(&mut self) {
        let (Some(setup), Some(back)) = (&mut self.setup, &self.back) else { return };
        let Look::Found(found) = &setup.look else { return };
        if std::mem::replace(&mut setup.busy, true) {
            return;
        }
        let (rows, dir, hex, app) = (found.rows.clone(), back.dir.clone(), back.hex.clone(), back.app.clone());
        std::thread::spawn(move || {
            let done = db::open(&dir).and_then(|conn| apply(&conn, &hex, rows)).map_err(|e| e.to_string());
            app.update(move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                let Some(setup) = &mut s.setup else { return };
                setup.busy = false;
                match (done, &mut setup.look) {
                    (Ok(rows), Look::Found(found)) => {
                        found.rows = rows;
                        setup.applied = true;
                        tx.announce(words(setup).0, LiveRegion::Polite);
                        s.sync_hex();
                    }
                    (Err(e), _) => s.failed(e, tx),
                    _ => {}
                }
            });
        });
    }

    /// Goes on, also without what is still open.
    fn leave_setup(&mut self, tx: &mut Tx) {
        tx.instant();
        let Some(setup) = self.setup.take_if(|s| !s.busy).filter(|s| s.first) else { return };
        let open = setup.rows().iter().any(Row::is_open) || !matches!(setup.look, Look::Found(_));
        let declined = open && !setup.applied;
        self.change(
            move |conn| if declined { decline(conn) } else { db::set_setting(conn, KEY, None) },
            |s, (), _| s.sync_hex(),
        );
        if declined {
            self.hint("Hex stays as it is. The setup is in the settings, under “Recording”.", tx);
        }
    }
}

pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let leaves = ev.key == Key::Escape || ev.is_command('[');
    // A question of its own can't be closed by accident.
    if leaves && s.at_setup().is_some_and(|setup| !setup.first) {
        s.leave_setup(tx);
    }
    leaves
}

/// Title and what stands below it.
fn words(setup: &Setup) -> (&'static str, String) {
    let hello = if setup.first { "Welcome to Meety" } else { "Set up Hex" };
    let rows = setup.rows();
    match &setup.look {
        Look::Looking => (hello, "Looking at how Hex is set up…".into()),
        Look::Missing => (
            hello,
            "Meety needs Hex, the app that records and transcribes your meetings. Get it and open it once. Meety goes on \
             by itself as soon as Hex is there."
                .into(),
        ),
        Look::Closed(e) if e == NOT_RUNNING => (
            hello,
            "Hex is on this Mac, but it isn’t running. Open it, so Meety can see how it is set up. Meety goes on by \
             itself."
                .into(),
        ),
        Look::Closed(e) | Look::Unclear(e) => (hello, e.clone()),
        Look::Found(_) if rows.is_empty() => {
            (hello, "This version of Hex can’t be set up from here. An update of Hex may help.".into())
        }
        Look::Found(_) if setup.applied && rows.iter().any(|r| r.is_open() && r.is_ticked()) => {
            ("Almost there", "Hex did not take everything. Try again, or go on without it.".into())
        }
        Look::Found(_) if setup.applied => {
            ("All set", "Record your next meeting with ⌘N, or in Hex as before. Both show up in Meety.".into())
        }
        Look::Found(_) if !rows.iter().any(Row::is_open) => {
            (hello, "Hex is already set up the way Meety needs it. There is nothing left to do.".into())
        }
        Look::Found(_) if setup.first => (
            hello,
            "Good to have you here. Meety builds on the meetings Hex records, and would change a few settings there for \
             you. Is that all right?"
                .into(),
        ),
        Look::Found(_) => (hello, "Meety would change these settings in Hex for you. Is that all right?".into()),
    }
}

/// `width` and `height` are those of the window.
pub fn page(setup: &Setup, (width, height): (f32, f32), k: &Rc<Kit>) -> El {
    let (narrow, low) = (width <= 560.0, height <= 480.0);
    let (title, body) = words(setup);
    let title = text(title).font(if narrow { TITLE_NARROW } else { TITLE }).color(k.c.text_base).wrap().role("heading");
    let body = text(body).font(BODY).color(k.c.text_muted).wrap().max_w(560.0);
    let figure = (!low).then(|| icon(&FIGURE, 41.0).mb(10.0).a11y_hidden());
    let rows = setup.rows();
    let last = rows.len().saturating_sub(1);
    let rows = rows.iter().enumerate().flat_map(|(n, r)| {
        let border = (n > 0).then(|| el().w_full().h(1.0).fill(k.c.border_muted));
        border.into_iter().chain([line(r, n == 0, n == last, setup.busy, k)])
    });
    let list = (!setup.rows().is_empty()).then(|| card(k).mt(18.0).children(rows).key("setup-rows"));
    let folder = match &setup.look {
        Look::Found(Found { folder: Some(folder), .. }) => {
            let words =
                format!("Hex also saves transcripts as files in {folder}. Meety doesn’t need them, so that stays.");
            Some(text(words).font(k.ty.ui).color(k.c.text_muted).wrap_anywhere().mt(12.0).key("setup-folder"))
        }
        _ => None,
    };
    let buttons = row().key("setup-buttons").gap(8.0).center_y().children(buttons(setup, k));
    // Where not everything fits, the answer stays in view.
    let docked = narrow || height < 640.0;
    // The same for everything it says, so the title stays where it is.
    let top = if low { 0.0 } else { ((height - 660.0) / 2.0).clamp(8.0, 180.0) };
    let words = col().w_full().gap(6.0).items_start().children(figure).child(title).child(body);
    let page = col().w_full().pt(top).pb(24.0).child(words).children(list).children(folder);
    let page = if docked { page } else { page.child(buttons.clone().mt(20.0)) };
    let page = col().w_full().grow(1.0).min_h(0.0).child(k.scroll_bar(scroller("setup".into(), page)));
    let foot = docked.then(|| {
        let foot = row().w_full().justify_center().py(10.0).border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted);
        foot.child(row().w_full().max_w(760.0).px(40.0).child(buttons))
    });
    col().w_full().h_full().fill(k.c.bg_base).child(page).children(foot)
}

fn buttons(setup: &Setup, k: &Kit) -> Vec<El> {
    let button = |label: &str, key: &str, variant| {
        Button::new(label).variant(variant).control_size(ControlSize::Regular).build(k).key(key.to_owned())
    };
    let leave = |label: &str, variant| {
        button(label, "setup-leave", variant)
            .disabled(setup.busy)
            .on_press(|s: &mut State, tx: &mut Tx| s.leave_setup(tx))
    };
    let without = leave(if setup.first { "Go on without" } else { "Close" }, ButtonVariant::Ghost);
    let again = || {
        button("Check again", "setup-again", ButtonVariant::Neutral)
            .on_press(|s: &mut State, _: &mut Tx| s.look_at_hex())
    };
    match &setup.look {
        Look::Looking => vec![without],
        Look::Missing => hex_buttons(true, k).into_iter().chain([without]).collect(),
        Look::Closed(_) => {
            let open = button("Open Hex", "setup-open", ButtonVariant::Contrast);
            let open = open.on_press(|s: &mut State, tx: &mut Tx| {
                if let Err(e) = s.launch_hex() {
                    s.failed(e, tx);
                }
            });
            vec![open, without]
        }
        Look::Unclear(_) => vec![again(), without],
        Look::Found(_) => {
            let ticked = setup.rows().iter().any(Row::is_ticked);
            let open = setup.rows().iter().any(Row::is_open);
            if !open || setup.applied && !ticked {
                let label = if setup.first { "Get started" } else { "Done" };
                return vec![leave(label, ButtonVariant::Contrast)];
            }
            let label = match (setup.busy, setup.applied) {
                (true, _) => "Setting up…",
                (_, true) => "Try again",
                _ => "Set up Hex",
            };
            let off = setup.busy || !ticked;
            let apply = button(label, "setup-apply", ButtonVariant::Contrast).disabled(off);
            let apply =
                apply.opacity(if off { 0.5 } else { 1.0 }).on_press(|s: &mut State, _: &mut Tx| s.apply_setup());
            let leave = match (setup.first, setup.applied) {
                (true, false) => leave("Leave Hex as it is", ButtonVariant::Ghost),
                _ => without,
            };
            vec![apply, leave]
        }
    }
}

fn line(r: &Row, first: bool, last: bool, busy: bool, k: &Kit) -> El {
    let say = |s: &str, color| text(s.to_owned()).font(k.ty.ui).color(color).wrap();
    let (sign, tint) = match &r.step {
        Step::Done { .. } => (&glyphs::CHECK, k.c.text_accent),
        Step::Offered { ticked: true, .. } => (&BOX_DONE, k.c.text_accent),
        Step::Offered { .. } | Step::Locked => (&BOX, k.c.icon_muted),
    };
    // A row that was just done keeps its words, so nothing moves.
    let (why, failed) = match &r.step {
        Step::Done { now: false } => (None, None),
        Step::Done { now: true } => (Some(&*r.why), None),
        Step::Locked => (Some("Hex doesn’t allow this to be changed."), None),
        Step::Offered { failed, .. } => (Some(&*r.why), failed.as_deref()),
    };
    let value = |s: &str, color| text(s.to_owned()).font(k.ty.ui).color(color).nowrap();
    let values = match &r.step {
        Step::Done { .. } => vec![value(r.then, k.c.text_muted)],
        Step::Locked => vec![value(r.now, k.c.text_muted)],
        // It stays like that.
        Step::Offered { ticked: false, .. } => vec![value(r.now, k.c.text_muted)],
        Step::Offered { .. } => {
            vec![value(r.now, k.c.text_muted), value("→", k.c.text_muted), value(r.then, k.c.text_accent)]
        }
    };
    let what = text(r.what).font(TextStyle { weight: 600.0, ..BODY }).color(k.c.text_base).wrap().grow(1.0).min_w(0.0);
    let head = row().w_full().gap(12.0).child(what).child(row().gap(6.0).pt(1.0).children(values));
    let words = col().grow(1.0).min_w(0.0).child(head);
    let words = words.children(why.map(|w| say(w, k.c.text_muted))).children(failed.map(|e| say(e, k.c.danger.fg)));
    let line = row().w_full().px(14.0).py(if why.is_some() { 10.0 } else { 8.0 }).gap(12.0).items_start();
    let line = line.child(icon(sign, 16.0).color(tint).mt(3.0).a11y_hidden()).child(words);
    let spoken = match &r.step {
        Step::Done { .. } => format!("{}: {}, as it should be", r.what, r.then),
        Step::Locked => format!("{}: {}. {}", r.what, r.now, why.unwrap_or_default()),
        Step::Offered { .. } => {
            format!("{}: now {}, then {}. {} {}", r.what, r.now, r.then, r.why, failed.unwrap_or_default())
        }
    };
    let line = if r.is_open() {
        let key = r.key;
        let line = card_row(line, first, last, k).role("checkbox").checked(r.is_ticked()).disabled(busy);
        line.on_press(move |s: &mut State, _: &mut Tx| s.tick_setup(key))
    } else {
        line.role("group")
    };
    line.label(spoken).key(format!("setup-{}", r.key))
}

/// The part of the settings page: what it says and its button.
pub fn setting(k: &Kit) -> (El, El) {
    let words = text("What Meety needs in Hex, and whether it is set.").font(BODY).color(k.c.text_base).wrap();
    let button = Button::new("Check").variant(ButtonVariant::Neutral).control_size(ControlSize::Regular);
    let button = button.on_press(|s: &mut State, tx: &mut Tx| s.check_setup(tx)).build(k);
    (words, button.key("check-setup").label("Check how Hex is set up"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use rune::{Mods, Runtime};
    use serde_json::json;

    use super::*;
    use crate::db::tests::{at_version, meeting};
    use crate::hex::tests::temp_dir;
    use crate::live::Cli;
    use crate::live::tests::fake;
    use crate::prep::tests::tap;
    use crate::ui::tests::{wait, with_ai_after};

    const OWN: Own = Own { capsule: true, reminder: false };
    const NEW: [(&str, &str); 8] = [
        ("meetings.enabled", "false"),
        ("meetings.retention", "null"),
        ("meetings.audio_retention", "null"),
        ("meetings.output_folder", "null"),
        ("labs.speaker_diarization", "false"),
        ("labs.meeting_microphone_mute", "false"),
        ("meetings.show_recording_indicator", "true"),
        ("meetings.calendar.remind", "true"),
    ];

    /// Hex with a file for each setting. It says of those named in `stuck` that they are changed, and leaves them.
    fn hex(name: &str) -> (Hex, PathBuf) {
        let hex = fake(name);
        let cli = hex.cli().unwrap();
        let root = cli.parent().unwrap().to_owned();
        let script = r#"#!/bin/sh
cd "$(dirname "$0")"
[ -f closed ] && exit 3
[ "$2" = set ] && {
    echo "$3=$4" >> sets
    [ -f dies ] && touch closed
    grep -qx "$3" stuck || case "$4" in true|false) echo "$4" > "values/$3";; *) echo "\"$4\"" > "values/$3";; esac
    echo '{"status":"done"}'
    exit
}
[ "$2" = get ] && { echo "{\"status\":\"settings\",\"settings\":[{\"value\":$(cat "values/$3")}]}"; exit; }
printf '{"status":"settings","settings":['
for f in values/*; do printf '%s{"key":"%s","value":%s,"writable":true,"available":true}' "$c" "${f#values/}" "$(cat "$f")"; c=,; done
echo ']}'
"#;
        // Never in place: a script being written can’t be run.
        let new = cli.with_extension("new");
        fs::copy(&cli, &new).unwrap();
        fs::write(&new, script).unwrap();
        fs::rename(&new, &cli).unwrap();
        fs::create_dir(root.join("values")).unwrap();
        for (key, value) in NEW {
            fs::write(root.join("values").join(key), value).unwrap();
        }
        for file in ["sets", "stuck"] {
            fs::write(root.join(file), "").unwrap();
        }
        (hex, root)
    }

    fn sets(root: &std::path::Path) -> Vec<String> {
        fs::read_to_string(root.join("sets")).unwrap().lines().map(str::to_owned).collect()
    }

    fn settings(changes: &[(&str, Value)]) -> Settings {
        let setting = |value: Value| json!({ "value": value, "writable": true, "available": true });
        let mut all: Settings =
            NEW.iter().map(|(key, v)| ((*key).to_owned(), setting(serde_json::from_str(v).unwrap()))).collect();
        all.extend(changes.iter().map(|(key, v)| ((*key).to_owned(), setting(v.clone()))));
        all
    }

    fn row(settings: &Settings, key: &str) -> Option<Row> {
        plan(settings, OWN).into_iter().find(|r| r.key == key)
    }

    #[test]
    fn offers_only_what_would_change() {
        let keys = |own| plan(&settings(&[]), own).iter().map(|r| r.key).collect::<Vec<_>>();
        let all = [
            "meetings.enabled",
            "meetings.retention",
            "labs.speaker_diarization",
            "labs.meeting_microphone_mute",
            "meetings.show_recording_indicator",
        ];
        assert_eq!(keys(OWN), all);
        assert_eq!(keys(Own { capsule: false, reminder: false }), all[..4], "nothing would show the recording");
        assert_eq!(keys(Own { capsule: true, reminder: true })[5..], ["meetings.calendar.remind"]);
        assert!(plan(&settings(&[]), OWN).iter().all(Row::is_ticked));

        let right = settings(&[
            ("meetings.enabled", json!(true)),
            ("meetings.retention", json!("forever")),
            ("labs.speaker_diarization", json!(true)),
            ("labs.meeting_microphone_mute", json!(true)),
            ("meetings.show_recording_indicator", json!(false)),
        ]);
        assert!(plan(&right, OWN).iter().all(|r| r.step == Step::Done { now: false }));
    }

    #[test]
    fn transcripts_stay_and_the_audio_does_not_pile_up() {
        let of = |kept: Value, audio: Value| {
            let row = row(
                &settings(&[("meetings.retention", kept), ("meetings.audio_retention", audio)]),
                "meetings.retention",
            );
            row.map(|r| (r.now, r.sets, r.why.split(". ").last().unwrap().to_owned()))
        };
        let (audio, always) = ("meetings.audio_retention", ("meetings.retention", "forever"));
        let after = |time: &str| format!("The audio goes after {time}.");
        // Without a choice, it is a week.
        assert_eq!(of(Value::Null, Value::Null), Some(("7 days", vec![(audio, "week"), always], after("7 days"))));
        assert_eq!(of(json!("none"), json!("none")), of(Value::Null, Value::Null));
        assert_eq!(of(json!("day"), Value::Null), Some(("1 day", vec![(audio, "day"), always], after("1 day"))));
        assert_eq!(of(json!("month"), json!("week")), Some(("30 days", vec![always], after("7 days"))));
        assert_eq!(of(json!("week"), json!("forever")).unwrap().2, "The audio stays as well.");
        assert_eq!(of(json!("fortnight"), Value::Null), None, "a value nobody here knows");
    }

    #[test]
    fn leaves_out_what_this_hex_can_not_do() {
        let mut old = settings(&[]);
        old.remove("labs.speaker_diarization");
        old.get_mut("labs.meeting_microphone_mute").unwrap()["available"] = json!(false);
        old.get_mut("meetings.enabled").unwrap()["writable"] = json!(false);
        assert_eq!(row(&old, "labs.speaker_diarization"), None);
        assert_eq!(row(&old, "labs.meeting_microphone_mute"), None);
        assert_eq!(row(&old, "meetings.enabled").unwrap().step, Step::Locked);
        old.get_mut("meetings.enabled").unwrap()["value"] = json!(true);
        assert_eq!(row(&old, "meetings.enabled").unwrap().step, Step::Done { now: false }, "locked, and right");
        old.remove("meetings.audio_retention");
        let row = row(&old, "meetings.retention").unwrap();
        assert_eq!(row.sets, [("meetings.retention", "forever")]);
        assert!(row.why.ends_with("The audio stays as well."));
        assert!(plan(&Settings::new(), OWN).is_empty());
    }

    #[test]
    fn says_where_hex_puts_its_files() {
        let folder = |value| found(&settings(&[("meetings.output_folder", value)]), OWN).folder.unwrap();
        assert_eq!(folder(Value::Null), "~/Documents/Hex Meetings");
        assert_eq!(folder(json!("/Volumes/Work/Calls")), "/Volumes/Work/Calls");
        assert_eq!(folder(json!(format!("{}/Calls", std::env::var("HOME").unwrap()))), "~/Calls");
    }

    #[test]
    fn only_a_new_database_is_asked() {
        let dir = temp_dir("setup-new");
        assert!(is_waiting(&db::open_new(&dir).unwrap()).unwrap());
        assert!(is_waiting(&db::open_new(&dir).unwrap()).unwrap(), "quit before the answer");
        assert!(!is_waiting(&db::open_new(&at_version("setup-update", 22, "")).unwrap()).unwrap());
    }

    /// The very things Meety otherwise changes without a click.
    #[test]
    fn changes_nothing_in_hex_before_the_answer() {
        let (hex, root) = hex("setup-consent");
        let conn = db::open_new(&hex.dir).unwrap();
        hud::indicator(&conn, &hex).unwrap();
        for change in takeover::ALL {
            takeover::take_over(&conn, &hex, change, true).unwrap();
        }
        assert_eq!(sets(&root), [] as [&str; 0]);

        // Declined: not later on, either.
        decline(&conn).unwrap();
        hud::indicator(&conn, &hex).unwrap();
        takeover::take_over(&conn, &hex, &REMINDER, true).unwrap();
        assert_eq!(sets(&root), [] as [&str; 0]);
    }

    #[test]
    fn a_row_is_done_only_if_hex_says_so() {
        let (hex, root) = hex("setup-stuck");
        let conn = db::open_new(&hex.dir).unwrap();
        let rows = || plan(&read(&hex).ok().unwrap(), OWN);
        fs::write(root.join("stuck"), "labs.speaker_diarization\nmeetings.audio_retention\n").unwrap();
        let after = apply(&conn, &hex, rows()).unwrap();
        let open: Vec<_> = after.iter().filter(|r| r.is_open()).map(|r| r.key).collect();
        assert_eq!(open, ["meetings.retention", "labs.speaker_diarization"], "also if only a part of it is missing");
        assert!(matches!(&after[2].step, Step::Offered { failed: Some(why), .. } if why.contains("as before")));
        assert!(is_waiting(&conn).unwrap(), "comes back");

        fs::write(root.join("stuck"), "").unwrap();
        fs::write(root.join("sets"), "").unwrap();
        let after = apply(&conn, &hex, after).unwrap();
        assert!(!after.iter().any(Row::is_open));
        assert_eq!(sets(&root).len(), 3, "only what was still open");
        assert!(!is_waiting(&conn).unwrap());

        // Hex quits in the middle of it.
        fs::write(root.join("values/meetings.enabled"), "false").unwrap();
        let rows = rows();
        fs::write(root.join("dies"), "").unwrap();
        let after = apply(&conn, &hex, rows).unwrap();
        assert!(matches!(&after[0].step, Step::Offered { failed: Some(why), .. } if why.contains("Nobody knows")));
    }

    fn started(name: &str) -> (Runtime<State>, PathBuf, PathBuf) {
        let (hex, root) = hex(&format!("{name}-hex"));
        let (mut rt, dir, _say) = with_ai_after(name, |conn| ask_later(conn).unwrap());
        rt.state.back.as_mut().unwrap().hex = hex;
        (rt, dir, root)
    }

    fn is_found(s: &State) -> bool {
        s.setup.as_ref().is_some_and(|s| matches!(s.look, Look::Found(_)))
    }

    #[test]
    fn asks_and_changes_only_what_is_ticked() {
        let (mut rt, dir, root) = started("setup-page");
        rt.update(|s, _| {
            s.sync_hex();
            s.look_at_hex();
        });
        wait(&mut rt, is_found);
        assert!(rt.find("setup-apply").is_some() && rt.find("rows").is_none(), "in the place of the home page");
        assert_eq!(sets(&root), [] as [&str; 0], "looking changes nothing");
        // With the keyboard, too.
        rt.update(|_, tx| tx.focus("setup-meetings.show_recording_indicator", true));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent { key: Key::Text(" ".into()), mods: Mods::default() });
        tap(&mut rt, "setup-labs.speaker_diarization");
        assert_eq!(rt.state.setup.as_ref().unwrap().rows().iter().filter(|r| r.is_ticked()).count(), 3);
        // Escape is no answer.
        rt.key(KeyEvent { key: Key::Escape, mods: Mods::default() });
        assert!(rt.state.setup.is_some());

        tap(&mut rt, "setup-apply");
        wait(&mut rt, |s| s.setup.as_ref().unwrap().applied);
        let expected = [
            "meetings.enabled=true",
            "meetings.audio_retention=week",
            "meetings.retention=forever",
            "labs.meeting_microphone_mute=true",
        ];
        assert_eq!(sets(&root), expected);
        assert_eq!(words(rt.state.setup.as_ref().unwrap()).0, "All set");
        tap(&mut rt, "setup-leave");
        assert!(rt.state.setup.is_none() && rt.state.at_list());
        rt.state.back.as_ref().unwrap().store.flush();
        let conn = db::open(&dir).unwrap();
        assert!(!is_waiting(&conn).unwrap());
        hud::indicator(&conn, &rt.state.back.as_ref().unwrap().hex).unwrap();
        assert_eq!(sets(&root), expected, "the indicator was not ticked, so it stays for good");
    }

    #[test]
    fn leaving_hex_as_it_is_is_an_answer() {
        let (mut rt, dir, root) = started("setup-skip");
        rt.update(|s, _| s.look_at_hex());
        wait(&mut rt, is_found);
        tap(&mut rt, "setup-leave");
        rt.state.back.as_ref().unwrap().store.flush();
        let conn = db::open(&dir).unwrap();
        assert!(!is_waiting(&conn).unwrap());
        hud::indicator(&conn, &rt.state.back.as_ref().unwrap().hex).unwrap();
        assert_eq!(sets(&root), [] as [&str; 0]);
    }

    #[test]
    fn goes_on_by_itself_once_hex_is_there() {
        let (mut rt, _dir, root) = started("setup-wait");
        fs::write(root.join("closed"), "").unwrap();
        let cli = std::mem::replace(&mut rt.state.back.as_mut().unwrap().hex.cli, Cli::Instead(None));
        rt.update(|s, _| s.look_at_hex());
        wait(&mut rt, |s| matches!(s.setup.as_ref().unwrap().look, Look::Missing));
        assert!(rt.find("get-hex").is_some());
        rt.state.back.as_mut().unwrap().hex.cli = cli;
        wait(&mut rt, |s| matches!(s.setup.as_ref().unwrap().look, Look::Closed(_)));
        assert!(rt.find("setup-open").is_some() && rt.find("get-hex").is_none());
        fs::remove_file(root.join("closed")).unwrap();
        wait(&mut rt, is_found);
        assert!(rt.find("setup-apply").is_some());
    }

    #[test]
    fn the_settings_open_it_again_and_closing_it_changes_nothing() {
        let (hex, root) = hex("setup-again-hex");
        let (mut rt, dir, _say) = with_ai_after("setup-again", |conn| {
            db::save(conn, &meeting("m3", 1)).unwrap();
        });
        assert!(rt.state.setup.is_none(), "whoever had Meety before is not asked");
        rt.state.back.as_mut().unwrap().hex = hex;
        let conn = db::open(&dir).unwrap();
        db::set_setting(&conn, INDICATOR.note, Some(USER)).unwrap();
        rt.update(|s, tx| s.open_settings_at(crate::settings::Area::Recording, tx));
        rt.update(|s, tx| s.check_setup(tx));
        wait(&mut rt, is_found);
        assert!(rt.find("setup-apply").is_some());
        rt.key(KeyEvent { key: Key::Escape, mods: Mods::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.setup.is_none() && rt.state.settings.is_some(), "back in the settings");
        assert_eq!(sets(&root), [] as [&str; 0]);
        // What the user had once declined can be ticked now.
        rt.update(|s, tx| s.check_setup(tx));
        wait(&mut rt, is_found);
        tap(&mut rt, "setup-apply");
        wait(&mut rt, |s| s.setup.as_ref().unwrap().applied);
        assert!(sets(&root).contains(&"meetings.show_recording_indicator=false".to_owned()));
        assert_eq!(db::setting(&conn, INDICATOR.note).unwrap().as_deref(), Some("on"), "and can be put back");
    }
}
