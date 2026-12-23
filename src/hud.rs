//! The recording overlay: a small capsule above all windows with the time, which opens into a switch for the user's own
//! microphone and a button to stop. It never takes the focus, and it does nothing while nothing is recorded. A seal says
//! what goes on. It lies in the corner of the screen the capsule belongs to, and everything grows away from it.

use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use rune::{
    App, AppHandle, Color, Cx, Display, El, Icon, KeyPolicy, LiveRegion, OverlayHandle, OverlayInput, OverlayOptions,
    OverlayPlacement, OverlaySpec, Phase, Shadow, Spring, TextStyle, Transition, Tx, WakeKey, col, el, icon, row, text,
};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use rusqlite::Connection;

use crate::audio;
use crate::briefing::Upcoming;
use crate::calendar::{self, Event};
use crate::call;
use crate::db;
use crate::detail::line_icon;
use crate::ending::Ending;
use crate::live::{self, Heard, Hex, Missing, Status, Trouble};
use crate::moment;
use crate::notice::Notice;
use crate::record::now;
use crate::takeover::{self, INDICATOR, ONE_AT_A_TIME, take_over};
use crate::ui::{BODY, Back, NUMBER, State, card, clock};
use crate::unsaved::Place;

/// Setting: "off" if the user does not want the overlay.
const KEY: &str = "recording_overlay";
/// Setting: "off" if a recording must not end by itself.
const AUTO_STOP: &str = "stop_after_call";
/// Setting: where the user dragged it, as "x,y".
const PLACE: &str = "recording_overlay_place";
/// The capsule at rest. It sits in the middle of the window, with its seal at the outer end; the rest opens towards the
/// middle of the screen, so a click on the time can't hit a button that just came up.
const LEAD: f32 = 100.0;
const HEIGHT: f32 = 40.0;
/// The capsule when it is open.
const PANEL: f32 = 256.0;
/// A sentence next to it, at most.
const NOTE: f32 = 276.0;
const RADIUS: f32 = 20.0;
const PAD: f32 = 6.0;
const SEAL: f32 = 28.0;
/// From the seal to the time, and from the time to the edge.
const GAP: f32 = 9.0;
const EDGE: f32 = 16.0;
/// Rows and buttons.
const ROW: f32 = 32.0;
const ROW_RADIUS: f32 = 14.0;
/// The row of the microphone, with the line under it.
const TALL: f32 = 45.0;
/// Between two buttons.
const APART: f32 = 6.0;
/// Two lines that say what a question is about.
const TITLE: f32 = 52.0;
/// The rows at their highest.
const STAGE: f32 = 10.0 + 3.0 * ROW + TALL;
/// Room for what opens, for a sentence and for the shadow, on every side.
const REST: (f32, f32) = (NOTE - LEAD + 28.0, 284.0);
const SIZE: (f32, f32) = (LEAD + 2.0 * REST.0, HEIGHT + 2.0 * REST.1);
/// Least distance to the edge of the screen.
const MARGIN: f32 = 12.0;
const FADE: Duration = Duration::from_millis(160);
const OPEN: Spring = Spring::new(0.28, 0.0);
const CLOSE: Spring = Spring::new(0.24, 0.0);
/// How rows come and go.
const ENTER: Spring = Spring::new(0.2, 0.0);
const EXIT: Spring = Spring::new(0.16, 0.0);
const TICK: WakeKey = WakeKey::new(1);
/// Seconds between two looks at the microphone switch. Each one is a process of about 15 ms.
const LOOK: i64 = 3;
/// "Stop now?" takes no click right away, as it may be the second one of a double click, and gives up after a while.
const ARMED: std::ops::Range<f64> = 0.5..4.0;
/// How long the notes are announced.
const READY: f64 = 8.0;
/// A question takes no click right away, as it may have been meant for what was there before.
const SETTLED: f64 = 0.5;
const NOTE_SECONDS: f64 = 12.0;
const MARKED_SECONDS: f64 = 2.5;
/// The same with a sentence to read.
const READING_SECONDS: f64 = 8.0;
const COPIED: &str = "Notice copied";

/// What the app knows about the overlay.
#[derive(Default)]
pub struct Overlay {
    handle: Option<OverlayHandle<Hud>>,
    pub off: bool,
    /// A recording only ends by hand.
    by_hand: bool,
    /// What it was last told.
    told: (Option<Shown>, Option<Prompt>),
    /// Why Hex's own indicator is not as it should be yet.
    pub problem: Option<String>,
}

#[derive(Clone, PartialEq)]
pub struct Shown {
    id: String,
    started_at_ms: i64,
    /// Hex has really started.
    recording: bool,
    /// It may end by itself once the call is over, and when its event was planned to.
    may_end: bool,
    event_end: Option<i64>,
    stopping: bool,
}

/// Something to decide. It takes the place of the rows, and the capsule opens for it by itself.
#[derive(Clone, PartialEq)]
pub enum Prompt {
    /// An event is about to begin. While something else is recorded, its name stays out of sight.
    Call { event: Event, recording: bool, trouble: Option<Trouble> },
    /// The user wants an event recorded, and Hex has to finish something first or is `starting` it.
    Waiting { starting: bool },
    /// Hex took too long for that, so nothing is being recorded, and nothing starts by itself anymore.
    Missed,
    /// The call seems to be over, and the recording ends at this time.
    Ending { at: i64 },
    /// Nothing to decide: the notes of the last recording are there, for some seconds.
    Ready { steps: usize },
}

impl Prompt {
    /// What it is about, in two lines.
    pub fn wording(&self) -> (String, String) {
        match self {
            Prompt::Ending { at } => {
                let seconds = ((at - now()).max(0) + 999) / 1000;
                ("Call seems over".into(), format!("Stopping in {seconds} s"))
            }
            Prompt::Ready { steps: 0 } => ("Summary ready".into(), String::new()),
            Prompt::Ready { steps: 1 } => ("Summary ready".into(), "1 next step".into()),
            Prompt::Ready { steps } => ("Summary ready".into(), format!("{steps} next steps")),
            Prompt::Missed => ("Not recording".into(), "Hex took too long with the last one".into()),
            Prompt::Waiting { .. } => ("Not recording yet".into(), "Starts when Hex is done with the last one".into()),
            Prompt::Call { event, recording: true, .. } => {
                let next = format!("Next call {}", call::when(event.start_ms, now()));
                (next, "This recording goes on until you stop it".into())
            }
            Prompt::Call { event, trouble, .. } => {
                let title = if event.title.is_empty() { "Meeting".into() } else { event.title.clone() };
                let link = calendar::join_link(event).and_then(|l| l.strip_prefix("https://"));
                let host = link.and_then(|l| l.split(['/', '?', '#']).next());
                let more = match trouble {
                    Some(Trouble::NotRunning) => "Hex isn’t running",
                    Some(Trouble::MeetingsOff) => "Meetings are turned off in Hex",
                    None => host.unwrap_or("The event has no link to a call"),
                };
                (title, more.into())
            }
        }
    }
}

impl Overlay {
    pub fn new(app: &mut App<State>, back: &Back) -> Self {
        let read =
            db::open(&back.dir).map(|conn| [KEY, PLACE, AUTO_STOP].map(|key| db::setting(&conn, key).ok().flatten()));
        let [on, place, auto_stop] = read.unwrap_or_default();
        let place = place.and_then(|p| p.split_once(',').and_then(|(x, y)| Some([x.parse().ok()?, y.parse().ok()?])));
        let hud = Hud::new(back.app.clone(), back.dir.clone(), back.hex.clone(), place);
        let options = OverlayOptions {
            keys: KeyPolicy::None,
            input: OverlayInput::Regions,
            // A courtesy while sharing the screen, no guarantee.
            exclude_from_capture: true,
            ..Default::default()
        };
        let spec = OverlaySpec::new("recording", SIZE, view)
            .options(options)
            .poll(|h, _, tx| h.tick(tx))
            .on_displays(|h, _, displays, _| h.settle(displays))
            .release_gpu_when_hidden();
        let handle = app.overlay(spec, hud);
        let me = handle.clone();
        handle.update(move |h, _| h.me = Some(me));
        Overlay {
            handle: Some(handle),
            off: on.as_deref() == Some("off"),
            by_hand: auto_stop.as_deref() == Some("off"),
            ..Default::default()
        }
    }

    pub fn failed(&self, error: &str) {
        let error = error.to_owned();
        if let Some(handle) = &self.handle {
            handle.update(move |h, tx| h.say(error, tx));
        }
    }

    pub fn is_off(&self) -> bool {
        self.off
    }

    /// A moment was marked, so far into the recording.
    pub fn marked(&self, ms: i64) {
        if let Some(handle) = &self.handle {
            handle.update(move |h, tx| h.confirm(ms, tx));
        }
    }

    /// The notice for the chat was copied, and what it can't say. `false`: there is no overlay to tell.
    pub fn notice_copied(&self, left_out: Option<&'static str>) -> bool {
        let handle = self.handle.as_ref().filter(|_| self.told.0.is_some());
        handle.inspect(|handle| handle.update(move |h, tx| h.confirm_copy(left_out, tx))).is_some()
    }

    pub fn heard(&self, id: String, heard: Heard) {
        if let Some(handle) = &self.handle {
            handle.update(move |h, tx| h.listen(&id, heard, tx));
        }
    }
}

impl State {
    /// Shows, updates or hides the overlay, whatever has just happened.
    pub fn refresh_hud(&mut self) {
        let current = self.record.current.as_ref().filter(|r| r.status != Status::Transcribing && !self.record.hud.off);
        let shown = current.map(|r| Shown {
            id: r.id.clone(),
            started_at_ms: r.started_at_ms,
            recording: r.status == Status::Recording,
            may_end: !self.record.hud.by_hand,
            event_end: self.event_end(r),
            stopping: self.record.stopping,
        });
        let new = (shown, self.call_prompt());
        let hud = &mut self.record.hud;
        let before = std::mem::replace(&mut hud.told, new.clone());
        let Some(handle) = hud.handle.clone().filter(|_| before != new) else { return };
        if new == (None, None) {
            handle.update(|h, _| h.expected = false);
            handle.fade_out(FADE);
            handle.after_hidden(|h, _| {
                if !h.expected {
                    (h.shown, h.prompt) = (None, None);
                }
            });
            return;
        }
        handle.update(move |h, tx| h.show(new.0, new.1, tx));
        if before == (None, None) {
            handle.fade_in(FADE);
        }
    }

    /// When the event of this recording is planned to end. It leaves the list right then, so what was known counts.
    fn event_end(&self, r: &live::Recording) -> Option<i64> {
        let is_it = |u: &&Upcoming| {
            let recorded = self.today.recorded.iter().any(|(event, id)| *id == r.id && u.event.is(event));
            recorded || r.title.as_ref().is_some_and(|t| calendar::names(t, &u.event.title))
        };
        let mut today = self.today.list.iter().filter(|u| u.day.is_none());
        let told = self.record.hud.told.0.as_ref().filter(|told| told.id == r.id);
        today.find(is_it).map(|u| u.event.end_ms).or(told?.event_end)
    }

    /// Stops this recording and no other.
    fn stop_shown(&mut self, id: &str, tx: &mut Tx) {
        if self.record.is_current(id) {
            self.stop(tx);
        }
        // The overlay already says that it stops; whatever is true, it has to hear it.
        if let Some(told) = &mut self.record.hud.told.0 {
            told.stopping = !self.record.stopping;
        }
        self.refresh_hud();
    }

    fn show_recording(&mut self, id: String, tx: &mut Tx) {
        self.show_window();
        if self.record.is_current(&id) {
            self.open_recording(id, tx);
        }
    }

    fn set_auto_stop(&mut self, on: bool) {
        self.record.hud.by_hand = !on;
        self.keep(Place::Setting(AUTO_STOP), (!on).then(|| "off".into()));
        self.refresh_hud();
    }

    fn set_overlay(&mut self, on: bool) {
        self.record.hud.off = !on;
        self.record.hud.problem = None;
        self.keep(Place::Setting(KEY), (!on).then(|| "off".into()));
        self.refresh_hud();
        let Some(app) = self.back.as_ref().map(|b| b.app.clone()) else { return };
        // Only once it is written: what is in the database counts.
        self.write_then(Place::Setting(KEY), move |_| {
            app.update(|s: &mut State, _| s.sync_hex());
            Ok(())
        });
    }
}

/// The one of Hex goes while this overlay is there.
pub fn indicator(conn: &Connection, hex: &Hex) -> Result<(), String> {
    let _one = ONE_AT_A_TIME.lock();
    take_over(conn, hex, &INDICATOR, is_on(conn).map_err(|e| e.to_string())?)
}

pub fn is_on(conn: &Connection) -> db::Result<bool> {
    Ok(db::setting(conn, KEY)?.as_deref() != Some("off"))
}

/// The overlay itself. It has a state of its own and lives on while the main window is closed.
pub struct Hud {
    app: AppHandle<State>,
    dir: PathBuf,
    hex: Hex,
    me: Option<OverlayHandle<Hud>>,
    /// Stays until it has faded out.
    pub shown: Option<Shown>,
    prompt: Option<Prompt>,
    /// Since when it asks that.
    asks: f64,
    expected: bool,
    second: i64,
    hovered: bool,
    mic: Mic,
    /// Since when Stop asks to be clicked again.
    armed: Option<f64>,
    note: Option<(String, f64)>,
    /// Who was heard when, as far as Hex has got.
    heard: Heard,
    /// Until when the user had the microphone left out, in milliseconds of the recording.
    left_out: i64,
    ending: Ending,
    looking: bool,
    /// Says that someone seems to be missing, once per recording for each of them.
    hint: Option<Missing>,
    hinted: Vec<Missing>,
    /// The moment just marked, in milliseconds of the recording, and until when to say so.
    marked: Option<(i64, f64)>,
    /// Until when to say that the notice for the guests was copied, and what it can't say.
    copied: Option<(f64, Option<&'static str>)>,
    /// Where the user wants the middle of the time, in points of the whole desktop.
    place: Option<[f32; 2]>,
    /// Where Meety put it, and where it was last seen.
    put: Option<[f32; 2]>,
    pub seen: [f32; 2],
    /// The pointer was here, so the user may have moved it.
    touched: bool,
    dragging: bool,
    /// It opens to the left, and upwards.
    left: bool,
    above: bool,
}

/// The microphone as Hex reports it.
#[derive(Default)]
struct Mic {
    /// The installed Hex can leave it out.
    known: bool,
    /// `None`: Hex does not say, so the recording has it.
    out: Option<bool>,
    /// Hex said something about it during this recording, so it is worth asking again.
    follow: bool,
    /// Number of the last question; older answers no longer count.
    asked: u64,
    waiting: bool,
    switching: bool,
}

impl Hud {
    fn new(app: AppHandle<State>, dir: PathBuf, hex: Hex, place: Option<[f32; 2]>) -> Self {
        Hud {
            app,
            dir,
            hex,
            me: None,
            shown: None,
            prompt: None,
            asks: 0.0,
            expected: false,
            second: 0,
            hovered: false,
            mic: Mic::default(),
            armed: None,
            note: None,
            heard: Heard::default(),
            left_out: 0,
            ending: Ending::default(),
            looking: false,
            hint: None,
            hinted: Vec::new(),
            marked: None,
            copied: None,
            place,
            put: None,
            seen: [0.0; 2],
            touched: false,
            dragging: false,
            left: true,
            above: true,
        }
    }

    /// One of them at least.
    pub fn show(&mut self, new: Option<Shown>, prompt: Option<Prompt>, tx: &mut Tx) {
        let visible = self.expected;
        self.expected = true;
        if !visible {
            tx.instant();
            (self.hovered, self.touched, self.note) = (false, false, None);
            self.settle(&rune::displays());
        }
        // Anything else must not cut a motion short: Hex tells the exact time of a start right after.
        if prompt != self.prompt {
            self.asked(tx);
            if let Some(ask @ Prompt::Call { event, recording, .. }) = &prompt {
                let when = if *recording { String::new() } else { format!(", {}", call::when(event.start_ms, now())) };
                tx.announce(format!("{}{when}", ask.wording().0), LiveRegion::Polite);
            }
            self.prompt = prompt;
            // A reminder becomes the recording in the same place.
            if visible {
                self.turn(tx);
            }
        }
        let before = std::mem::replace(&mut self.shown, new);
        let Some(new) = &self.shown else {
            _ = self.tick(tx);
            return;
        };
        let before = before.filter(|b| b.id == new.id);
        let starts = new.recording && before.as_ref().is_none_or(|b| !b.recording);
        if before.is_none() {
            self.mic = Mic { asked: self.mic.asked + 1, ..Mic::default() };
            (self.armed, self.note, self.marked, self.copied) = (None, None, None, None);
            (self.heard, self.left_out, self.hint, self.hinted) = (Heard::default(), 0, None, Vec::new());
            self.ending = Ending::default();
            self.find_out(new.id.clone());
        }
        if starts {
            self.ask(None);
        }
        self.tick(tx);
    }

    fn confirm_copy(&mut self, left_out: Option<&'static str>, tx: &mut Tx) {
        let seconds = if left_out.is_some() { READING_SECONDS } else { MARKED_SECONDS };
        self.copied = Some((tx.clock() + seconds, left_out));
        if let Some(words) = left_out {
            tx.announce(words.to_owned(), rune::LiveRegion::Polite);
        }
    }

    /// Once per second while something is shown. `true`: it looks different now.
    fn tick(&mut self, tx: &mut Tx) -> bool {
        if self.shown.is_none() && self.prompt.is_none() {
            return false;
        }
        let ms = (now() - self.shown.as_ref().map_or(0, |s| s.started_at_ms)).max(0);
        tx.wake_after_key(TICK, Duration::from_millis(1000 - (ms % 1000) as u64));
        if self.mic.out == Some(true) {
            self.left_out = ms;
        }
        let before = std::mem::replace(&mut self.second, ms / 1000);
        if before == self.second {
            return false;
        }
        // One more digit slides in. Anything longer ago is no motion, but another recording.
        if before + 1 == self.second && clock(before * 1000).len() != clock(ms).len() {
            tx.animated();
            tx.motion(OPEN);
        }
        let clock = tx.clock();
        self.armed.take_if(|at| clock - *at > ARMED.end);
        self.marked.take_if(|(_, until)| clock > *until);
        self.copied.take_if(|(until, _)| clock > *until);
        self.note.take_if(|(_, until)| clock > *until && !self.hovered);
        if self.mic.follow && self.second % LOOK == 0 {
            self.ask(None);
        }
        self.look_for_end(ms, tx);
        if matches!(self.prompt, Some(Prompt::Ready { .. })) && !self.hovered && clock - self.asks > READY {
            self.app.update(|s: &mut State, _| s.forget_ready());
        }
        let moved = self.put.is_some_and(|p| (p[0] - self.seen[0]).abs() + (p[1] - self.seen[1]).abs() > 1.0);
        if self.touched && moved {
            if self.place != Some(self.seen) {
                self.place = Some(self.seen);
                let place = format!("{},{}", self.seen[0], self.seen[1]);
                self.app.update(move |s: &mut State, _| s.keep(Place::Setting(PLACE), Some(place)));
            }
            // It may change sides then, which is nothing to do under the pointer.
            if !self.hovered {
                self.settle(&rune::displays());
            }
        }
        self.touched = self.hovered;
        true
    }

    /// What there is to decide right now. The end of this recording goes before the next call.
    fn question(&self) -> Option<Prompt> {
        self.ending.stops_at.map(|at| Prompt::Ending { at }).or(self.prompt.clone())
    }

    /// Something else is to be decided, or nothing anymore.
    fn turn(&mut self, tx: &mut Tx) {
        // Nobody in this window caused it, so Rune would not show the motion otherwise.
        tx.animated();
        tx.motion(if self.question().is_some() { OPEN } else { CLOSE });
        self.asked(tx);
    }

    fn asked(&mut self, tx: &Tx) {
        self.asks = tx.clock();
        // The pointer is still where the answer was; the other rows wait until it comes back.
        (self.hovered, self.armed) = (false, None);
    }

    /// Whether Hex ends this recording by itself.
    fn find_out(&self, id: String) {
        let Some(me) = self.me.clone() else { return };
        let hex = self.hex.clone();
        std::thread::spawn(move || {
            let ends = hex.ends(&id);
            me.update(move |h, _| {
                if h.shown.as_ref().is_some_and(|s| s.id == id) {
                    h.ending.hex = ends;
                }
            });
        });
    }

    /// Asks before it stops a recording whose call is over, `ms` into it.
    fn look_for_end(&mut self, ms: i64, tx: &mut Tx) {
        let Some(shown) = self.shown.clone().filter(|s| s.recording && !s.stopping && s.may_end) else {
            if self.ending.stops_at.take().is_some() {
                self.turn(tx);
            }
            return;
        };
        if let Some(me) = self.me.clone().filter(|_| !self.looking && self.second % LOOK == 0) {
            self.looking = true;
            let id = shown.id.clone();
            std::thread::spawn(move || {
                let processes = audio::processes();
                me.update_if(move |h, _| {
                    h.looking = false;
                    if let Some(s) = h.shown.as_ref().filter(|s| s.id == id) {
                        h.ending.look(now(), now() - s.started_at_ms, processes);
                    }
                    false
                });
            });
        }
        let before = self.ending.stops_at.is_some();
        let due = self.ending.is_due(now(), ms, &self.heard, self.left_out, shown.event_end);
        if due {
            self.stop_now(tx);
        } else if before != self.ending.stops_at.is_some() {
            self.turn(tx);
            if !before {
                self.hint = None;
                tx.announce("The call seems to be over. The recording stops in one minute.", LiveRegion::Polite);
            }
        }
    }

    fn keep_recording(&mut self, tx: &mut Tx) {
        if self.settled(tx) {
            // That it is quiet is no news to whoever has just answered.
            if let Some((Missing::Everyone, _)) = self.heard.missing(self.left_out) {
                self.hinted.push(Missing::Everyone);
            }
            self.ending.keep();
            self.turn(tx);
        }
    }

    fn stop_now(&mut self, tx: &mut Tx) {
        // Were it refused, it would not ask the same again and again.
        self.ending.keep();
        self.turn(tx);
        if let Some(shown) = self.shown.as_mut().filter(|s| !s.stopping) {
            shown.stopping = true;
            let id = shown.id.clone();
            self.app.update(move |s: &mut State, tx| s.stop_shown(&id, tx));
        }
    }

    /// Hands a click on a row of the question on.
    fn answer(&mut self, tx: &mut Tx, then: impl FnOnce(&mut State, &mut Tx) + Send + 'static) {
        if self.settled(tx) {
            self.app.update(then);
        }
    }

    pub fn settled(&self, tx: &Tx) -> bool {
        tx.clock() - self.asks >= SETTLED
    }

    /// Puts it where the user wants it, but always on a screen that is there.
    fn settle(&mut self, displays: &[Display]) {
        let Some((at, screen)) = spot(self.place, &displays.iter().map(work_area).collect::<Vec<_>>()) else { return };
        self.put = Some(at);
        self.left = at[0] > screen[0] + screen[2] / 2.0;
        self.above = at[1] > screen[1] + screen[3] / 2.0;
        if let Some(me) = &self.me {
            let (x, y) = (at[0] - SIZE.0 / 2.0, at[1] - SIZE.1 / 2.0);
            me.set_placement(Some(OverlayPlacement::Rect { x, y, width: SIZE.0, height: SIZE.1 }));
        }
    }

    /// Asks Hex about the microphone, if wanted after switching it. What is shown only ever comes from the answer.
    fn ask(&mut self, out: Option<bool>) {
        let (Some(shown), Some(me)) = (&self.shown, &self.me) else { return };
        if self.mic.switching || self.mic.waiting && out.is_none() {
            return;
        }
        self.mic.asked += 1;
        (self.mic.waiting, self.mic.switching) = (true, out.is_some());
        let (id, me, known, number) = (shown.id.clone(), me.clone(), self.mic.known, self.mic.asked);
        let (dir, hex) = (self.dir.clone(), self.hex.clone());
        std::thread::spawn(move || {
            let refused = out.and_then(|out| takeover::mute(&dir, &hex, &id, out).err());
            // Asked for every recording, so an update of Hex is enough.
            let known = known || hex.can_mute();
            let answer = if known { hex.muted(&id) } else { Ok(None) };
            me.update_if(move |h, tx| h.heard(number, known, answer, refused, tx));
        });
    }

    fn heard(
        &mut self,
        number: u64,
        known: bool,
        answer: Result<Option<bool>, String>,
        refused: Option<String>,
        tx: &mut Tx,
    ) -> bool {
        if number != self.mic.asked {
            return false;
        }
        let (out, error) = match answer {
            Ok(out) => (out, None),
            Err(e) => (None, Some(e)),
        };
        let was_out = self.mic.out == Some(true);
        let same = self.mic.known == known && self.mic.out == out && !self.mic.switching;
        self.mic = Mic { known, out, follow: self.mic.follow || out.is_some(), asked: number, ..Mic::default() };
        let error = refused.or(error);
        let same = same && error.is_none();
        if (self.mic.out == Some(true)) != was_out {
            tx.animated();
            tx.motion(CLOSE);
        }
        if let Some(error) = error {
            self.say(error, tx);
        }
        !same
    }

    fn say(&mut self, text: String, tx: &mut Tx) {
        tx.instant();
        tx.announce(text.clone(), LiveRegion::Polite);
        self.note = Some((text, tx.clock() + NOTE_SECONDS));
    }

    fn confirm(&mut self, ms: i64, tx: &mut Tx) {
        tx.announce(moment::label(ms), LiveRegion::Polite);
        self.marked = Some((ms, tx.clock() + MARKED_SECONDS));
    }

    /// Speaks up once if someone seems to be missing, and takes it back as soon as they are heard.
    fn listen(&mut self, id: &str, heard: Heard, tx: &mut Tx) {
        let Some(shown) = self.shown.as_ref().filter(|s| s.id == id && !s.stopping) else { return };
        let ms = (now() - shown.started_at_ms).max(0);
        self.heard = heard;
        // First, as the same silence may mean that the call is over, which says it better.
        self.look_for_end(ms, tx);
        let missing = heard.missing(self.left_out).map(|(who, _)| who);
        self.hint.take_if(|who| Some(*who) != missing);
        // The question about the end says it already. If that goes by itself, it is still to be said.
        let new = |who: &Missing| !self.hinted.contains(who) && self.ending.stops_at.is_none();
        if let Some(who) = missing.filter(new) {
            self.hinted.push(who);
            self.hint = Some(who);
            let (what, next) = self.missing(who);
            tx.announce(format!("{what}. {next}"), LiveRegion::Polite);
        }
    }

    /// What is wrong, and what helps.
    fn missing(&self, who: Missing) -> (String, &'static str) {
        let minutes = self.heard.missing(self.left_out).map_or(0, |(_, ms)| ms / 60_000);
        match who {
            Missing::Others => (format!("Others not heard for {minutes} min"), "Is the call playing on this Mac?"),
            Missing::Me if self.heard.dead_mic => {
                ("No sound from your microphone".into(), "Is the right one chosen in Hex?")
            }
            Missing::Me => {
                (format!("Nothing heard from you for {minutes} min"), "Is the right microphone chosen in Hex?")
            }
            Missing::Everyone => (format!("Nothing heard for {minutes} min"), "If the call is over, you can stop."),
        }
    }

    fn hover(&mut self, on: bool, tx: &mut Tx) {
        tx.motion(if on { OPEN } else { CLOSE });
        self.hovered = on;
        self.touched |= on;
        if !on {
            self.armed = None;
        } else if self.mic.known {
            self.ask(None);
        }
    }

    /// The first click asks, the second one stops.
    fn stop(&mut self, tx: &mut Tx) {
        tx.instant();
        let Some(shown) = self.shown.as_mut().filter(|s| !s.stopping) else { return };
        match self.armed.map(|at| tx.clock() - at) {
            Some(waited) if waited < ARMED.start => {}
            Some(waited) if waited <= ARMED.end => {
                (self.armed, self.note, shown.stopping) = (None, None, true);
                let id = shown.id.clone();
                self.app.update(move |s: &mut State, tx| s.stop_shown(&id, tx));
            }
            _ => self.armed = Some(tx.clock()),
        }
    }

    fn open(&mut self) {
        // The end of a drag is no click.
        if std::mem::take(&mut self.dragging) {
            return;
        }
        if let Some(id) = self.shown.as_ref().map(|s| s.id.clone()) {
            self.app.update(move |s: &mut State, tx| s.show_recording(id, tx));
        } else if let Some(Prompt::Call { event, recording: false, .. }) = self.prompt.clone() {
            self.app.update(move |s: &mut State, tx| s.show_event(&event, tx));
        } else if let Some(Prompt::Ready { .. }) = self.prompt {
            self.app.update(|s: &mut State, tx| s.show_ready(tx));
        }
    }
}

/// Without menu bar and Dock, in points.
fn work_area(d: &Display) -> [f32; 4] {
    let ((x, y), (w, h)) = d.work_area();
    let points = |v: f64| (v / d.scale) as f32;
    [points(x.into()), points(y.into()), points(w.into()), points(h.into())]
}

/// The closest place to `wanted` that is fully on one of the screens, and that screen. Without a wish the lower right
/// corner of the first one: Hex shows its hints at the top right.
fn spot(wanted: Option<[f32; 2]>, screens: &[[f32; 4]]) -> Option<([f32; 2], [f32; 4])> {
    let (dx, dy) = (MARGIN + LEAD / 2.0, MARGIN + HEIGHT / 2.0);
    let [x, y] = wanted.unwrap_or([f32::MAX; 2]);
    let inside = |s: &[f32; 4]| {
        let fit = |v: f32, from: f32, size: f32, d: f32| v.min(from + size - d).max(from + d);
        [fit(x, s[0], s[2], dx), fit(y, s[1], s[3], dy)]
    };
    let far = |s: &[f32; 4]| (inside(s)[0] - x).hypot(inside(s)[1] - y);
    let near = screens.iter().filter(|_| wanted.is_some()).min_by(|a, b| far(a).total_cmp(&far(b)));
    near.or(screens.first()).map(|s| (inside(s), *s))
}

/// The colours of the capsule. The first of two is the upper one.
struct Ink {
    surface: [Color; 2],
    /// The line around it, and the light on its upper edge.
    line: Color,
    light: Color,
    shade: [Color; 2],
    text: Color,
    quiet: Color,
    /// Under the pointer, and a button at rest.
    fill: Color,
    strong_fill: Color,
    /// What is being recorded, and only that.
    red: [Color; 2],
    ring: Color,
    fault: Color,
    fault_fill: Color,
    /// The one button that goes on.
    main: [Color; 2],
    on_main: Color,
}

fn ink(dark: bool) -> Ink {
    let (c, a) = (Color::srgb, Color::srgba);
    if dark {
        return Ink {
            surface: [c(0x2f2827), c(0x282221)],
            line: a(0x0c0706d0),
            light: a(0xffffff24),
            shade: [a(0x00000066), a(0x00000099)],
            text: c(0xf6eeec),
            quiet: c(0xb9aaa7),
            fill: a(0xffe9e312),
            strong_fill: a(0xffe9e31f),
            red: [c(0xf0445a), c(0xde2c46)],
            ring: c(0xff4d63),
            fault: c(0xff8c98),
            fault_fill: a(0xff4d6324),
            main: [c(0xff8265), c(0xff9176)],
            on_main: c(0x2f0f0b),
        };
    }
    Ink {
        surface: [c(0xffffff), c(0xfbf8f8)],
        line: a(0x3a141026),
        light: c(0xffffff),
        shade: [a(0x1a080624), a(0x1a080638)],
        text: c(0x2a1a18),
        quiet: c(0x75625f),
        fill: a(0x3a14100f),
        strong_fill: a(0x3a14101c),
        red: [c(0xdc2a43), c(0xc4122f)],
        ring: c(0xc8142f),
        fault: c(0xa50e27),
        fault_fill: a(0xc8142f14),
        main: [c(0xff7a5c), c(0xff8a6e)],
        on_main: c(0x3a1410),
    }
}

const WORDS: TextStyle = TextStyle::new(13.0, 500.0).lh(18.0).features("'tnum' 1");
const STRONG: TextStyle = TextStyle { weight: 600.0, ..WORDS };
const SMALL: TextStyle = TextStyle::new(12.0, 400.0).lh(16.0).features("'tnum' 1");
/// Under the time.
const LESS: TextStyle = TextStyle::new(11.0, 500.0).lh(12.0);
const HEAD: TextStyle = TextStyle::new(14.0, 650.0).lh(20.0).features("'tnum' 1");
/// Widths of a digit and a colon in `NUMBER`.
const DIGIT: f32 = 9.0;
const COLON: f32 = 3.9;

static MIC: Icon = line_icon(
    "capsule-mic",
    r#"<g stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><rect x="5.7" y="1.5" width="4.6" height="8" rx="2.3"/><path d="M3 7.5a5 5 0 0 0 10 0M8 12.5v2"/></g>"#,
);
static COPY: Icon = line_icon(
    "capsule-copy",
    r#"<g stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><rect x="2.3" y="4.8" width="8.6" height="8.8" rx="2"/><path d="M5 2.4h6.4c1.1 0 2 .9 2 2v6.4"/></g>"#,
);
static FLAG: Icon = line_icon(
    "capsule-flag",
    r#"<path d="M3.5 14.5V2M3.5 3h9l-2 3 2 3h-9" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
static STOP: Icon =
    line_icon("capsule-stop", r#"<rect x="2.8" y="2.8" width="10.4" height="10.4" rx="2.7" fill="currentColor"/>"#);
static CHECK: Icon = line_icon(
    "capsule-check",
    r#"<path d="M3.5 8.5l3 3 6-7" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
static WARN: Icon = line_icon(
    "capsule-warn",
    r#"<path d="M6.9 2.6 1.7 11.7a1.3 1.3 0 0 0 1.1 1.9h10.4a1.3 1.3 0 0 0 1.1-1.9L9.1 2.6a1.3 1.3 0 0 0-2.2 0ZM8 6v3.2M8 11.3v.05" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
static CROSS: Icon = line_icon(
    "capsule-cross",
    r#"<path d="M4 4l8 8M12 4l-8 8" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>"#,
);
/// The M of the app icon, without its eyes and with a deeper hollow, so that it still reads as one this small.
static M: Icon = line_icon(
    "capsule-m",
    r#"<path d="M0.55 14.14V2.68C0.55 0.23 2.5 -0.14 3.86 1.32L7.05 5.32C7.59 6 8.41 6 8.95 5.32L12.14 1.32C13.5 -0.14 15.45 0.23 15.45 2.68V14.14C15.45 15.27 14.68 15.82 13.73 15.82H11.95C11.05 15.82 10.64 15.23 10.59 14.64C10.45 13.41 9.36 12.73 8 12.73C6.64 12.73 5.55 13.41 5.41 14.64C5.36 15.23 4.95 15.82 4.05 15.82H2.27C1.32 15.82 0.55 15.27 0.55 14.14Z" fill="currentColor"/>"#,
);
/// The edges of the seal, 28 points wide: closed, twelve dashes, and an open one that turns.
static RING: Icon = Icon {
    name: "capsule-ring",
    view: SEAL,
    body: r#"<circle cx="14" cy="14" r="13.2" stroke="currentColor" stroke-width="1.6"/>"#,
};
static DASHES: Icon = Icon {
    name: "capsule-dashes",
    view: SEAL,
    body: r#"<circle cx="14" cy="14" r="13.2" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-dasharray="2.9 4.01"/>"#,
};
static ARC: Icon = Icon {
    name: "capsule-arc",
    view: SEAL,
    body: r#"<path d="M14 0.8A13.2 13.2 0 1 1 1.446 18.079" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"><animateTransform attributeName="transform" type="rotate" from="0 14 14" to="360 14 14" dur="1.2s" repeatCount="indefinite"/></path>"#,
};

/// What goes on. What is filled is being recorded, the edge tells of a change, and the middle what it is about. Each
/// one differs from all others in more than its colour.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Seal {
    Records,
    /// Without the user's own microphone.
    WithoutMe,
    Waits,
    Starts,
    Stops,
    Fault,
    Asks,
    Done,
    Dismiss,
}

fn seal(i: &Ink, what: Seal) -> El {
    let layer = |glyph: &'static Icon, size: f32, ink: Color| {
        let at = (SEAL - size) / 2.0;
        icon(glyph, size).color(ink).absolute(at, at)
    };
    let disc = |fill: Color| el().size(SEAL, SEAL).radius(SEAL / 2.0).fill(fill);
    let clear = Color::TRANSPARENT;
    let seal = match what {
        Seal::Records => {
            let light = Shadow { y: 0.5, color: Color::WHITE.alpha(0.4), inset: true, ..Shadow::default() };
            let disc = disc(i.red[1]).gradient(i.red[0], i.red[1]).box_shadow(light).shadow(0.5, 1.0, i.shade[0]);
            disc.child(layer(&M, 16.0, Color::WHITE))
        }
        Seal::WithoutMe => disc(clear).child(layer(&RING, SEAL, i.ring)).child(layer(&M, 16.0, i.ring)),
        Seal::Waits => disc(clear).child(layer(&DASHES, SEAL, i.quiet)).child(layer(&M, 16.0, i.quiet)),
        Seal::Starts => disc(clear).child(layer(&ARC, SEAL, i.text).icon_anim_fps(12.0)).child(layer(&M, 16.0, i.text)),
        Seal::Stops => {
            disc(clear).child(layer(&ARC, SEAL, i.ring).icon_anim_fps(12.0)).child(layer(&STOP, 14.0, i.ring))
        }
        // A triangle looks too low in the middle.
        Seal::Fault => disc(i.fault_fill).child(icon(&WARN, 18.0).color(i.fault).absolute(5.0, 4.0)),
        Seal::Asks => disc(i.fill).child(layer(&M, 16.0, i.quiet)),
        Seal::Done => disc(i.fill).child(layer(&CHECK, 16.0, i.text)),
        Seal::Dismiss => disc(i.fill).group_fill(i.strong_fill).child(layer(&CROSS, 14.0, i.quiet)),
    };
    seal.key(format!("seal-{what:?}")).a11y_hidden()
}

/// The last four signs keep their place, what comes in front of them slides open.
fn time(i: &Ink, ms: i64, line: f32) -> El {
    let time = clock(ms);
    let (front, end) = time.split_at(time.len() - 4);
    let colons = front.matches(':').count() as f32;
    let width = (front.len() as f32 - colons) * DIGIT + colons * COLON;
    let part = |s: &str| text(s.to_owned()).font(NUMBER.lh(line)).color(i.text).nowrap();
    let front = part(front).pin(None, Some(0.0), Some(0.0), None);
    let front = el().key("front").h(line).animated_width(width, OPEN).clip_x().child(front);
    row().key("digits").child(front).child(part(end))
}

/// What stands next to the seal: `line` in bold, and `more` small below it.
fn words(ink: Color, quiet: Color, line: String, more: Option<String>) -> El {
    let more = more.map(|more| text(more).font(SMALL.lh(14.0)).color(quiet));
    col().child(text(line).font(STRONG).color(ink)).children(more)
}

fn view(h: &Hud, cx: &mut Cx<Hud>) -> El {
    let i = &ink(cx.system_dark());
    let window = el().w_full().h_full();
    if h.shown.is_none() && h.prompt.is_none() {
        return window;
    }
    let question = h.question();
    let ready = h.prompt.as_ref().filter(|p| h.shown.is_none() && matches!(p, Prompt::Ready { .. }));
    let label = match h.shown {
        _ if ready.is_some() => "Show the notes in Meety",
        Some(_) => "Show the recording in Meety",
        None => "Show the event in Meety",
    };
    let stopping = h.shown.as_ref().is_some_and(|s| s.stopping);
    let out = h.mic.out == Some(true);
    let message = |line: &str| words(i.text, i.quiet, line.to_owned(), None).key("message");
    // The time and what stood there before the recording fade into each other.
    let (what, beside) = match (&h.shown, &h.prompt) {
        (Some(shown), _) if !shown.recording && !stopping => (Seal::Starts, Some(message("Starting…"))),
        (Some(shown), _) => {
            let ms = (now() - shown.started_at_ms).max(0);
            // It must not go unnoticed that something is missing from the recording.
            let less = out.then(|| text("Not recording you").font(LESS));
            let time = time(i, ms, if out { 16.0 } else { 20.0 });
            let time = col().key("elapsed").child(time).children(less.map(|less| less.color(i.quiet)));
            let time = if h.left { time.items_end() } else { time };
            let what = match (stopping, out) {
                (true, _) => Seal::Stops,
                (_, true) => Seal::WithoutMe,
                _ => Seal::Records,
            };
            // The figures have no descenders, so they look too high.
            (what, Some(if out { time } else { time.pt(1.0) }))
        }
        (_, Some(Prompt::Call { event, trouble, .. })) => {
            let what = if trouble.is_some() { Seal::Fault } else { Seal::Asks };
            (what, Some(message(&call::when(event.start_ms, now()))))
        }
        (_, Some(Prompt::Waiting { starting: true })) => (Seal::Starts, Some(message("Starting…"))),
        (_, Some(Prompt::Missed)) => (Seal::Fault, None),
        (_, Some(ready @ Prompt::Ready { .. })) => {
            let (line, more) = ready.wording();
            // What follows from the call, and with the pointer what a click does.
            let more = if h.hovered { "Open in Meety".into() } else { more };
            (Seal::Done, Some(words(i.text, i.quiet, line, Some(more).filter(|m| !m.is_empty())).key("message")))
        }
        _ => (Seal::Waits, Some(message("Waiting for Hex"))),
    };
    let fade_in = |e: El| e.transition(Transition::opacity()).transition_motion(ENTER, EXIT);
    // The seal is always at the outer end, and everything keeps its place on the screen while the edge moves over it.
    let outward = |inner: Option<El>, outer: El, row: El| {
        if h.left {
            row.pl(EDGE).pr(PAD).children(inner).child(outer)
        } else {
            row.pl(PAD).pr(EDGE).child(outer).children(inner)
        }
    };
    // Only as wide as the words next to the seal, which the capsule at rest goes by. They are drawn further below.
    let room = outward(beside.clone(), el().size(SEAL, SEAL), row().h(HEIGHT).gap(GAP).center_y());
    let lead = el()
        .key("time")
        .child(room.opacity(0.0).a11y_hidden())
        .role("button")
        .label(label)
        .on_screen_layout(|h: &mut Hud, [x, y, w, height]| {
            let middle = if h.left { x + w - LEAD / 2.0 } else { x + LEAD / 2.0 };
            h.seen = [middle, y + height / 2.0];
        })
        .on_drag(|h: &mut Hud, d, tx| match d.phase {
            Phase::Down => h.dragging = false,
            Phase::Move if !h.dragging && d.dx.hypot(d.dy) > 3.0 => {
                h.dragging = true;
                tx.drag_window();
            }
            _ => {}
        })
        .on_press(|h: &mut Hud| h.open());

    let asks = questions(i, question.as_ref());
    let open = asks.is_some() || h.shown.is_some() && (h.hovered || h.armed.is_some() || stopping);
    let fade = |e: El, on: bool| {
        let e = fade_in(e).opacity(if on { 1.0 } else { 0.0 }).opacity_motion(if on { ENTER } else { EXIT });
        if on { e } else { e.inert().a11y_hidden() }
    };
    let (key, rows, silent, height) = match (asks, &h.shown) {
        (Some(ask), _) => {
            let buttons = ask.buttons.len() as f32;
            let height = HEIGHT + TITLE + 10.0 + (buttons * (ROW + APART) - APART).max(0.0);
            // Next to the time there is less room above the title.
            let title = if h.above { ask.title.pt(PAD) } else { ask.title.pt(PAD - 2.0).h(TITLE - 2.0).mb(2.0) };
            let buttons = col().gap(APART).children(ask.buttons);
            (ask.key, vec![title, buttons], Some(ask.silent), height)
        }
        (None, Some(shown)) => {
            let known = h.mic.known;
            let all = [
                Some(stop(h, i, shown)),
                Some(mark(h, i, shown)),
                Some(copy(h, i, shown)),
                known.then(|| mic(h, i, shown)),
            ];
            // Stop is next to the time, whichever way it opens.
            let mut all: Vec<_> = all.into_iter().flatten().collect();
            if h.above {
                all.reverse();
            }
            let link = silent(i, "open", "Open in Meety").on_press(|h: &mut Hud| h.open());
            ("rows", all, Some(link), HEIGHT + STAGE - if known { 0.0 } else { TALL })
        }
        (None, None) => ("nothing", vec![], None, HEIGHT),
    };
    let height = if open { height } else { HEIGHT };

    let pin = |e: El, x: f32, y: f32| {
        let (left, right) = if h.left { (None, Some(x)) } else { (Some(x), None) };
        let (top, bottom) = if h.above { (None, Some(y)) } else { (Some(y), None) };
        e.pin(left, top, right, bottom)
    };
    // From here on, what is pinned is always there and never changes its size. What comes or goes in it has a fixed place
    // on the screen that way; otherwise it would travel with the edge, over the time.
    let (above, below) = if h.above { (PAD, PAD - 2.0) } else { (PAD - 2.0, PAD) };
    let rows = fade(col().key(key).w_full().px(PAD).pt(above).pb(below).children(rows), open);
    let stage = pin(col().key("stage").size(PANEL, STAGE), 0.0, HEIGHT);
    let stage = if h.above { stage.justify_end() } else { stage }.child(rows);
    let mark = el().key("seal").size(SEAL, SEAL).child(fade_in(seal(i, what)));
    let mark = pin(mark, PAD, PAD);
    // The time is as wide as its place, so that a line that comes under it doesn't travel either.
    let timed = matches!(what, Seal::Records | Seal::WithoutMe | Seal::Stops);
    let beside = beside.map(|beside| fade_in(if timed { beside.w_full() } else { beside }));
    let after = PAD + SEAL + GAP;
    let place = pin(row().key("beside").size(PANEL - after - EDGE, HEIGHT).center_y(), after, 0.0);
    let place = if h.left { place.justify_end() } else { place }.children(beside);
    let silent = silent.map(|silent| fade(silent, open));
    let opposite = pin(row().key("opposite").size(PANEL, HEIGHT).px(PAD).center_y(), 0.0, 0.0);
    let opposite = if h.left { opposite } else { opposite.justify_end() }.children(silent);
    let foot = [place, mark, opposite];
    let inside = col().key("inside").h(height).radius(RADIUS).continuous_corners().clip_rounded(RADIUS);
    let inside = if open { inside.w(PANEL) } else { inside };
    let inside = if h.left { inside.items_end() } else { inside.items_start() };
    let inside = if h.above { inside.justify_end() } else { inside };
    let inside = inside.child(stage).children(foot).child(lead);
    let surface = |e: El| {
        let line = Shadow { spread: 0.5, color: i.line, ..Shadow::default() };
        let far = Shadow { y: 10.0, blur: 26.0, spread: -4.0, color: i.shade[1], ..Shadow::default() };
        let light = Shadow { y: 1.0, color: i.light, inset: true, ..Shadow::default() };
        let e = e.radius(RADIUS).continuous_corners().fill(i.surface[1]).gradient(i.surface[0], i.surface[1]);
        e.box_shadow(line).shadow(1.0, 2.0, i.shade[0]).box_shadow(far).box_shadow(light)
    };
    // Clipped one level further in, as the clip would take the shadow too.
    let capsule = surface(pin(el().key("capsule"), REST.0, REST.1))
        .hit()
        .window_drag_only()
        .on_hover_change(|h: &mut Hud, on, tx| h.hover(on, tx))
        .child(inside);

    let bubble = |key: &'static str, words: El, what: Seal| {
        let row = row().key(key).gap(GAP).center_y().py(4.0).min_h(HEIGHT).max_w(NOTE);
        surface(pin(outward(Some(words.shrink()), seal(i, what), row), REST.0, REST.1 + height + 8.0))
    };
    let sentence = |ink: Color, words: String| text(words).font(STRONG).color(ink).wrap().max_lines(4).py(4.0);
    let note = h.note.as_ref().map(|(note, _)| bubble("note", sentence(i.fault, note.clone()), Seal::Fault));
    // Marked by its key or copied in the window: its row can't say so.
    let marked = h.marked.map(|(ms, _)| moment::label(ms)).or(h.copied.map(|_| COPIED.to_owned()));
    let marked = marked.filter(|_| !open);
    // No row has room for that.
    let left_out = h.copied.and_then(|(_, left_out)| left_out).map(str::to_owned);
    let marked = left_out.or(marked).filter(|_| note.is_none());
    let marked = marked.map(|said| bubble("marked", sentence(i.text, said), Seal::Done));
    // No fault for sure, so it is no red either, and an error goes first.
    let hint = h.hint.filter(|_| note.is_none() && marked.is_none() && !stopping).map(|who| {
        let (what, next) = h.missing(who);
        let label = format!("{what}. {next} Dismiss");
        let hint = bubble("hint", words(i.text, i.quiet, what, Some(next.into())).a11y_hidden(), Seal::Dismiss);
        hint.hit().hover_group().role("button").label(label).on_press(|h: &mut Hud| h.hint = None)
    });
    window.child(capsule).children(note).children(marked).children(hint)
}

/// The quiet way out, opposite the seal.
fn silent(i: &Ink, key: &'static str, label: &str) -> El {
    let words = text(label.to_owned()).font(TextStyle { size: 12.5, ..WORDS }).color(i.quiet).group_color(i.text);
    let silent = row().key(key).h(SEAL).px(10.0).center_y().radius(ROW_RADIUS).role("button").label(label);
    silent.hover_group().hover(i.fill).child(words.a11y_hidden())
}

/// A row of the open capsule.
fn entry(h: &Hud, i: &Ink, glyph: &'static Icon, glyph_ink: Color, line: El, more: Option<&str>) -> El {
    let more = more.map(|more| text(more.to_owned()).font(SMALL).color(i.quiet));
    let glyph = icon(glyph, 16.0).color(glyph_ink);
    // On the left, the symbols are below the seal and the words below the time.
    let (edge, gap) = if h.left { (10.0, 10.0) } else { (PAD, 15.0) };
    let entry = row().w_full().px(edge).gap(gap).radius(ROW_RADIUS).role("button").hover(i.fill);
    let (entry, glyph) = match more {
        Some(_) => (entry.h(TALL).pt(6.0).items_start(), glyph.mt(1.0)),
        None => (entry.h(ROW).center_y(), glyph),
    };
    entry.child(glyph).child(col().child(line).children(more).a11y_hidden())
}

/// What there is to decide.
struct Ask {
    key: &'static str,
    title: El,
    /// The main one first.
    buttons: Vec<El>,
    silent: El,
}

fn questions(i: &Ink, prompt: Option<&Prompt>) -> Option<Ask> {
    let prompt = prompt?;
    let (what, more) = prompt.wording();
    let trouble = matches!(prompt, Prompt::Call { recording: false, trouble: Some(_), .. });
    let what = text(what).font(HEAD).color(i.text).truncate();
    // A little tighter, or the longest one would lose its last word.
    let more = text(more).font(if trouble { TextStyle { weight: 500.0, ..SMALL } } else { SMALL.tracking(-0.08) });
    let more = more.color(if trouble { i.fault } else { i.quiet }).truncate();
    let title = col().key("question").w_full().h(TITLE).pl(10.0).child(what).child(more);
    let button = |key: &'static str, label: &str, main: bool| {
        let (fill, hover, ink) = if main { (i.main[0], i.main[1], i.on_main) } else { (i.fill, i.strong_fill, i.text) };
        let button = row().key(key).w_full().h(ROW).center().radius(ROW_RADIUS).fill(fill).hover(hover);
        let light = Shadow { y: 0.5, color: Color::WHITE.alpha(0.35), inset: true, ..Shadow::default() };
        let button = if main { button.box_shadow(light) } else { button };
        button.role("button").label(label).child(text(label.to_owned()).font(STRONG).color(ink).a11y_hidden())
    };
    let drop =
        || silent(i, "drop", "Don’t record").on_press(|h: &mut Hud, tx: &mut Tx| h.answer(tx, |s, _| s.drop_waiting()));
    match prompt {
        Prompt::Ending { .. } => {
            let keep = button("keep", "Keep recording", true);
            let keep = keep.on_press(|h: &mut Hud, tx: &mut Tx| h.keep_recording(tx));
            let stop = silent(i, "stop-now", "Stop now").on_press(|h: &mut Hud, tx: &mut Tx| {
                if h.settled(tx) {
                    h.stop_now(tx);
                }
            });
            Some(Ask { key: "ending", title, buttons: vec![keep], silent: stop })
        }
        Prompt::Waiting { starting: true } | Prompt::Ready { .. } => None,
        Prompt::Waiting { .. } => Some(Ask { key: "waiting", title, buttons: vec![], silent: drop() }),
        Prompt::Missed => {
            let record = button("record", "Record now", true)
                .on_press(|h: &mut Hud, tx: &mut Tx| h.answer(tx, |s, tx| s.record_missed(tx)));
            Some(Ask { key: "missed", title, buttons: vec![record], silent: drop() })
        }
        Prompt::Call { event, recording, trouble } => {
            let link = calendar::join_link(event);
            let act = |button: El, act: fn(&mut State, &Event, &mut Tx)| {
                let event = event.clone();
                button.on_press(move |h: &mut Hud, tx: &mut Tx| {
                    let event = event.clone();
                    h.answer(tx, move |s, tx| act(s, &event, tx));
                })
            };
            let join = |main| {
                let join = button("join", "Join", main).help(link.unwrap_or_default().to_owned());
                link.map(|_| act(join, State::join))
            };
            let record = |label| act(button("record", label, true), State::join_and_record);
            let buttons = match (recording, link) {
                // "Record" would only lead to an error now.
                (false, _) if trouble.is_some() => {
                    vec![Some(act(button("hex", "Open Hex", true), State::open_hex)), join(false)]
                }
                (false, Some(link)) => vec![Some(record("Join & record").help(link.to_owned())), join(false)],
                (false, None) => {
                    vec![Some(record("Record")), Some(act(button("event", "Open event", false), State::go_to_event))]
                }
                (true, link) => {
                    let switch = button("switch", "Stop, then record the next", link.is_none());
                    vec![join(true), Some(act(switch, State::switch_to))]
                }
            };
            let dismiss = act(silent(i, "dismiss", "Not now"), |s, e, _| s.dismiss_call(e));
            Some(Ask { key: "call", title, buttons: buttons.into_iter().flatten().collect(), silent: dismiss })
        }
    }
}

/// It says what happens to the recording, and below that what does not: "Mute" and a crossed-out microphone would look
/// like being muted in the call.
fn mic(h: &Hud, i: &Ink, shown: &Shown) -> El {
    let out = h.mic.out == Some(true);
    let line = text(if out { "Record me again" } else { "Leave me out" }).font(WORDS).color(i.text);
    let entry = entry(h, i, &MIC, i.quiet, line, Some("Others in the call still hear you"))
        .label(if out { "Record my microphone again" } else { "Leave my microphone out of the recording" })
        .on_press(move |h: &mut Hud| h.ask(Some(!out)));
    let idle = h.mic.switching || shown.stopping;
    entry.key("mic").disabled(idle).opacity(if idle { 0.5 } else { 1.0 })
}

/// It says in its own place that it worked.
fn mark(h: &Hud, i: &Ink, shown: &Shown) -> El {
    let (glyph, ink, label) = match h.marked {
        Some((ms, _)) => (&CHECK, i.text, moment::label(ms)),
        None => (&FLAG, i.quiet, "Mark this moment".into()),
    };
    let idle = !shown.recording || shown.stopping;
    let row = entry(h, i, glyph, ink, text(label.clone()).font(WORDS).color(i.text), None).label(label).key("mark");
    let row = row.disabled(idle || h.marked.is_some()).opacity(if idle { 0.5 } else { 1.0 });
    row.on_press(|h: &mut Hud| h.app.update(|s: &mut State, tx| s.mark_moment(tx)))
}

/// For the guests, to paste into the chat of the call.
fn copy(h: &Hud, i: &Ink, shown: &Shown) -> El {
    let (glyph, ink, label) = match h.copied {
        Some(_) => (&CHECK, i.text, COPIED),
        None => (&COPY, i.quiet, Notice::Chat.label()),
    };
    let (id, idle) = (shown.id.clone(), shown.stopping);
    let row = entry(h, i, glyph, ink, text(label).font(WORDS).color(i.text), None).label(label).key("copy-notice");
    let row = row.disabled(idle || h.copied.is_some()).opacity(if idle { 0.5 } else { 1.0 });
    row.on_press(move |h: &mut Hud| {
        let id = id.clone();
        h.app.update(move |s: &mut State, tx| s.copy_notice(Notice::Chat, &id, tx));
    })
}

fn stop(h: &Hud, i: &Ink, shown: &Shown) -> El {
    let (label, ink) = match h.armed {
        _ if shown.stopping => ("Stopping…", i.quiet),
        Some(_) => ("Stop now? Click again", i.fault),
        None => ("Stop", i.text),
    };
    let row = entry(h, i, &STOP, ink, text(label).font(STRONG).color(ink), None).label(label).key("stop");
    let row = if h.armed.is_some() { row.fill(i.fault_fill).hover(i.fault_fill) } else { row };
    row.disabled(shown.stopping).on_press(|h: &mut Hud, tx: &mut Tx| h.stop(tx))
}

/// The part of the settings page.
pub fn setting(s: &State, k: &Rc<Kit>) -> El {
    let on = !s.record.hud.off;
    let muted = |s: String| text(s).font(k.ty.ui).color(k.c.text_muted).wrap();
    let about = "A small timer above all windows while Hex records, in place of Hex’s own.";
    let state = text(if on { "On" } else { "Off" }).font(BODY).color(k.c.text_base);
    let problem =
        s.record.hud.problem.as_ref().map(|e| {
            muted(format!("Hex’s own indicator is unchanged. Meety tries again with the next recording. {e}"))
        });
    let button = |on: bool, key: &'static str, what: &str, set: fn(&mut State, bool)| {
        Button::new(if on { "Turn off" } else { "Turn on" })
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(move |s: &mut State, _: &mut Tx| set(s, !on))
            .build(k)
            .key(key)
            .label(format!("{} {what}", if on { "Turn off" } else { "Turn on" }))
    };
    let line = |words: El, button: El| {
        row().w_full().px(14.0).py(10.0).gap(12.0).center_y().child(words.grow(1.0).min_w(0.0)).child(button)
    };
    let toggle = button(on, "overlay", "the recording overlay", State::set_overlay);
    let card = card(k).child(line(col().child(state).children(problem), toggle));
    // Nobody could see that it is about to happen without the capsule.
    let ends = on.then(|| {
        let ends = !s.record.hud.by_hand;
        let what = text("Stop when the call is over").font(BODY).color(k.c.text_base);
        let how = "The overlay says so a minute before, and one click keeps recording.";
        let words = col().child(what).child(muted(how.into()));
        line(words, button(ends, "auto-stop", "stopping when the call is over", State::set_auto_stop))
    });
    let border = ends.is_some().then(|| el().w_full().h(1.0).fill(k.c.border_muted));
    col().w_full().child(muted(about.into())).child(card.children(border).children(ends))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::live::tests::{answer, asked, fake};
    use crate::live::{Event, Recording};
    use crate::ui::tests::opened;
    use rune::{Env, Runtime};

    #[test]
    fn stays_on_a_screen_that_is_there() {
        let (main, right) = ([0.0, 25.0, 1000.0, 700.0], [1000.0, 0.0, 800.0, 600.0]);
        let corner = [1000.0 - MARGIN - LEAD / 2.0, 725.0 - MARGIN - HEIGHT / 2.0];
        assert_eq!(spot(None, &[main, right]), Some((corner, main)), "never at the top right, where Hex shows hints");
        assert_eq!(spot(Some([1500.0, 300.0]), &[main, right]), Some(([1500.0, 300.0], right)));
        assert_eq!(spot(Some([1500.0, 300.0]), &[main]), Some(([corner[0], 300.0], main)), "that screen is gone");
        assert_eq!(spot(Some([-50.0, 0.0]), &[main]).unwrap().0, [MARGIN + LEAD / 2.0, 25.0 + MARGIN + HEIGHT / 2.0]);
        assert_eq!(spot(None, &[]), None);
    }

    pub fn hud() -> Runtime<Hud> {
        let hex = Hex { dir: "/nowhere".into(), cli: crate::live::Cli::Instead(None) };
        let hud = Hud::new(App::new(crate::ui::spec()).handle(), hex.dir.clone(), hex, None);
        let mut rt = Runtime::new(hud, view, SIZE, Env { system_dark: false, scale: 1.0 });
        let shown = Shown {
            id: "7-1".into(),
            started_at_ms: now() - 61_000,
            recording: true,
            may_end: true,
            event_end: None,
            stopping: false,
        };
        rt.update(|h, tx| h.show(Some(shown), None, tx));
        rt.frame(0.1);
        rt
    }

    #[test]
    fn says_what_the_copied_notice_leaves_out() {
        let mut rt = hud();
        let words = "Hex didn’t say whether it sends the transcript to an AI service. The notice leaves that out.";
        for open in [false, true] {
            rt.update(|h, tx| {
                (h.hovered, h.mic.known) = (open, true);
                h.confirm_copy(None, tx);
            });
            (0..5).for_each(|_| _ = rt.frame(0.1));
            assert_eq!(rt.find("marked").is_some(), !open, "its row says it");
            rt.update(|h, tx| h.confirm_copy(Some(words), tx));
            (0..5).for_each(|_| _ = rt.frame(0.1));
            let (_, middle) = rt.find("marked").expect("said, open or not");
            let full = HEIGHT + STAGE;
            let top = REST.1 + if open { full } else { HEIGHT } + 8.0;
            assert!(2.0 * middle - top <= SIZE.1, "all of it is in the window: {top} {middle}");
        }
    }

    /// On the row next to the time, above it.
    fn click_stop(rt: &mut Runtime<Hud>, wait: f64) {
        let (x, y) = (SIZE.0 / 2.0, (SIZE.1 - HEIGHT - ROW) / 2.0 - 4.0);
        rt.pointer_move(x, y);
        rt.frame(wait);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.01);
    }

    #[test]
    fn stops_only_after_a_second_deliberate_click() {
        let mut rt = hud();
        click_stop(&mut rt, 0.1);
        assert!(!rt.state.hovered && rt.state.armed.is_none(), "closed, there is nothing to hit");
        rt.pointer_move(SIZE.0 / 2.0, SIZE.1 / 2.0);
        rt.frame(0.1);
        assert!(rt.state.hovered);
        click_stop(&mut rt, 0.1);
        click_stop(&mut rt, 0.1);
        assert!(rt.state.armed.is_some(), "a double click only asks");
        assert!(!rt.state.shown.as_ref().unwrap().stopping);
        rt.pointer_move(5.0, 5.0);
        rt.frame(0.1);
        assert!(rt.state.armed.is_none(), "leaving takes it back");
        rt.pointer_move(SIZE.0 / 2.0, SIZE.1 / 2.0);
        rt.frame(0.1);
        click_stop(&mut rt, 0.1);
        click_stop(&mut rt, 0.8);
        assert!(rt.state.shown.as_ref().unwrap().stopping);
    }

    /// Frames in four seconds, for a host that draws only when there is something to draw.
    fn frames(rt: &mut Runtime<Hud>) -> usize {
        // What the change before set in motion comes to rest first.
        (0..60).for_each(|_| _ = rt.frame(1.0 / 60.0));
        let end = rt.clock() + 4.0;
        let mut count = 0;
        while rt.clock() < end {
            let wait = if rt.animating() { Some(1.0 / 60.0) } else { rt.next_wake().map(|d| d.as_secs_f64()) };
            let Some(wait) = wait else { break };
            rt.frame(wait.max(0.001));
            count += 1;
        }
        count
    }

    #[test]
    fn turns_only_while_it_starts_or_stops() {
        let mut rt = hud();
        assert!(frames(&mut rt) <= 8, "a recording is still, apart from the time");
        rt.update(|h, _| h.shown.as_mut().unwrap().stopping = true);
        assert!((40..=70).contains(&frames(&mut rt)), "about twelve per second");
        rt.set_system_reduced_motion(true);
        assert!(frames(&mut rt) <= 8, "still");
        rt.set_system_reduced_motion(false);
        rt.update(|h, _| {
            let shown = h.shown.as_mut().unwrap();
            (shown.stopping, shown.recording) = (false, false);
        });
        assert!((40..=70).contains(&frames(&mut rt)));
        rt.update(|h, _| h.shown = None);
        assert_eq!(frames(&mut rt), 0, "nothing is recorded");
    }

    #[test]
    fn says_once_who_is_missing_and_takes_it_back() {
        let mut rt = hud();
        let deaf = Heard { until: 360_000, me: 350_000, others: 10_000, waits: 3, dead_mic: false };
        let hear = |rt: &mut Runtime<Hud>, id: &str, heard| {
            rt.update(|h, tx| h.listen(id, heard, tx));
            rt.frame(0.1);
            rt.state.hint
        };
        assert_eq!(hear(&mut rt, "8-1", deaf), None, "another recording");
        assert_eq!(hear(&mut rt, "7-1", deaf), Some(Missing::Others));
        assert!(rt.state.missing(Missing::Others).0.ends_with("for 5 min"));
        assert_eq!(hear(&mut rt, "7-1", Heard { others: 360_000, ..deaf }), None);
        assert_eq!(hear(&mut rt, "7-1", deaf), None, "once is enough");
        let me = Heard { until: 1_000_000, others: 990_000, waits: 0, me: 0, dead_mic: false };
        assert_eq!(hear(&mut rt, "7-1", me), Some(Missing::Me));
        // Above the time, as far from it as the gap and half its height.
        let (x, y) = (SIZE.0 / 2.0, (SIZE.1 - HEIGHT) / 2.0 - 28.0);
        rt.pointer_move(x, y);
        rt.frame(0.1);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.1);
        assert_eq!((rt.state.hint, rt.state.hovered), (None, false), "clicked away");
    }

    #[test]
    fn one_silence_is_not_told_twice() {
        let mut rt = hud();
        let silent = Heard { until: 1_200_000, me: 500_000, others: 400_000, waits: 0, dead_mic: false };
        rt.update(|h, tx| {
            let shown = h.shown.as_mut().unwrap();
            (shown.started_at_ms, shown.event_end) = (now() - 1_210_000, Some(now() - 600_000));
            h.ending.hex = crate::ending::Hex::Never;
            h.ending.look(now(), 1_210_000, Some(vec![]));
            h.listen("7-1", silent, tx);
        });
        assert_eq!((rt.state.hint, rt.state.ending.stops_at.is_some()), (None, true));
        rt.frame(1.0);
        rt.update(|h, tx| {
            h.keep_recording(tx);
            h.listen("7-1", silent, tx);
        });
        assert_eq!((rt.state.hint, rt.state.ending.stops_at), (None, None), "the user has just said that it goes on");
    }

    #[test]
    fn silence_is_told_once_the_end_was_taken_back() {
        let mut rt = hud();
        let silent = Heard { until: 1_200_000, me: 500_000, others: 400_000, waits: 0, dead_mic: false };
        rt.update(|h, tx| {
            let shown = h.shown.as_mut().unwrap();
            (shown.started_at_ms, shown.event_end) = (now() - 1_210_000, Some(now() - 600_000));
            h.ending.hex = crate::ending::Hex::Never;
            h.ending.look(now(), 1_210_000, Some(vec![]));
            h.listen("7-1", silent, tx);
        });
        assert!(rt.state.ending.stops_at.is_some());
        rt.update(|h, tx| {
            let zoom = audio::Process { app: "us.zoom.xos".into(), input: true, output: true };
            h.ending.look(now(), 1_210_000, Some(vec![zoom]));
            h.listen("7-1", silent, tx);
        });
        assert_eq!((rt.state.hint, rt.state.ending.stops_at), (Some(Missing::Everyone), None), "nobody answered");
    }

    #[test]
    fn the_next_second_does_not_cut_the_opening() {
        let mut rt = hud();
        rt.pointer_move(SIZE.0 / 2.0, SIZE.1 / 2.0);
        rt.frame(0.01);
        assert!(rt.state.hovered && rt.animating());
        rt.state.second -= 1;
        rt.update(|h, tx| _ = h.tick(tx));
        rt.frame(0.01);
        assert!(rt.animating());
        (0..60).for_each(|_| _ = rt.frame(1.0 / 60.0));
        assert!(!rt.animating());
    }

    #[test]
    fn the_time_never_moves() {
        let mut rt = hud();
        rt.set_window_origin((300.0, 200.0));
        rt.frame(0.1);
        let seen = rt.state.seen;
        assert_eq!(seen, [300.0 + SIZE.0 / 2.0, 200.0 + SIZE.1 / 2.0]);
        for (left, above) in [(true, true), (true, false), (false, true), (false, false)] {
            rt.update(|h, tx| {
                (h.left, h.above, h.hovered) = (left, above, true);
                (h.mic.known, h.mic.out) = (true, Some(true));
                h.say("A long sentence about what went wrong, as Hex tells it in its own words. ".repeat(2), tx);
            });
            rt.frame(1.0);
            assert_eq!(rt.state.seen, seen);
        }
    }

    #[test]
    fn a_new_digit_slides_in_and_the_others_stay() {
        let mut rt = hud();
        rt.update(|h, tx| {
            h.shown.as_mut().unwrap().started_at_ms = now() - 3_599_500;
            _ = h.tick(tx);
        });
        (0..60).for_each(|_| _ = rt.frame(1.0 / 60.0));
        assert!(!rt.animating(), "another time altogether is no motion");
        let seal = rt.find("seal-Records");
        rt.update(|h, tx| {
            h.shown.as_mut().unwrap().started_at_ms = now() - 3_600_100;
            _ = h.tick(tx);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.animating());
        assert_eq!(rt.find("seal-Records"), seal);
    }

    #[test]
    fn only_the_edge_moves_while_it_opens() {
        for (left, above) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut rt = hud();
            rt.update(|h, tx| {
                (h.left, h.above, h.mic.known) = (left, above, true);
                tx.instant();
            });
            rt.frame(0.1);
            let places = |rt: &Runtime<Hud>| ["seal-Records", "digits", "stop"].map(|key| rt.find(key).unwrap());
            let still = places(&rt);
            let out = if left { 1.0 } else { -1.0 };
            assert_eq!(still[0].0, SIZE.0 / 2.0 + out * (LEAD - HEIGHT) / 2.0, "the seal is at the outer end");
            for on in [true, false] {
                rt.pointer_move(if on { still[0].0 } else { 5.0 }, still[0].1);
                for _ in 0..30 {
                    rt.frame(1.0 / 60.0);
                    assert_eq!(places(&rt), still, "{left} {above} {on}");
                }
                assert_eq!(rt.state.hovered, on);
            }
        }
    }

    #[test]
    fn remembers_only_where_the_user_dragged_it() {
        let mut rt = hud();
        rt.state.put = Some(rt.state.seen);
        rt.set_window_origin((300.0, 200.0));
        let second = |rt: &mut Runtime<Hud>| {
            rt.frame(0.1);
            rt.state.second -= 1;
            rt.update(|h, tx| _ = h.tick(tx));
            rt.state.place
        };
        assert_eq!(second(&mut rt), None, "moved by the system");
        rt.pointer_move(SIZE.0 / 2.0, SIZE.1 / 2.0);
        assert_eq!(second(&mut rt), Some([300.0 + SIZE.0 / 2.0, 200.0 + SIZE.1 / 2.0]));
    }

    #[test]
    fn the_microphone_is_only_what_hex_says() {
        let mut rt = hud();
        let mut heard = |known, answer: Result<Option<bool>, &str>, refused: Option<&str>| {
            let (answer, refused) = (answer.map_err(str::to_owned), refused.map(str::to_owned));
            rt.update(|h, tx| _ = h.heard(h.mic.asked, known, answer, refused, tx));
            let h = &rt.state;
            (h.mic.known, h.mic.out, h.mic.follow, h.note.as_ref().map(|n| n.0.clone()))
        };
        assert_eq!(heard(false, Ok(None), None), (false, None, false, None), "too old: no button");
        assert_eq!(
            heard(true, Ok(None), None),
            (true, None, false, None),
            "its switch in Labs is off: nothing to follow"
        );
        assert_eq!(heard(true, Ok(None), Some("Labs")), (true, None, false, Some("Labs".into())));
        assert_eq!(heard(true, Ok(Some(true)), None).1, Some(true));
        let gone = heard(true, Err("gone"), None);
        assert_eq!(gone, (true, None, true, Some("gone".into())), "no answer is no state, and it asks again");
        rt.update(|h, tx| _ = h.heard(h.mic.asked - 1, true, Ok(Some(true)), None, tx));
        assert_eq!(rt.state.mic.out, None, "an answer from before");
    }

    #[test]
    fn hex_shows_its_indicator_again_only_as_before() {
        let hex = fake("anzeige");
        let dir = hex.dir.clone();
        let says =
            |value: bool| answer(&hex, 0, &format!(r#"{{"status":"settings","settings":[{{"value":{value}}}]}}"#));
        let set = |on: Option<&str>| db::set_setting(&db::open(&dir).unwrap(), KEY, on).unwrap();
        let get = "settings|get|meetings.show_recording_indicator|--json|\n";
        let put = |value: bool| format!("settings|set|meetings.show_recording_indicator|{value}|--json|\n");

        answer(&hex, 3, "");
        assert!(indicator(&db::open(&dir).unwrap(), &hex).unwrap_err().contains("not running"));
        says(true);
        indicator(&db::open(&dir).unwrap(), &hex).unwrap();
        assert_eq!(asked(&hex), format!("{get}{}", put(false)), "made up for");
        says(true);
        indicator(&db::open(&dir).unwrap(), &hex).unwrap();
        assert_eq!(asked(&hex), "", "turned on again by the user: stays on");
        says(false);
        set(Some("off"));
        indicator(&db::open(&dir).unwrap(), &hex).unwrap();
        assert_eq!(asked(&hex), format!("{get}{}", put(true)));

        says(false);
        set(None);
        indicator(&db::open(&dir).unwrap(), &hex).unwrap();
        set(Some("off"));
        indicator(&db::open(&dir).unwrap(), &hex).unwrap();
        assert_eq!(asked(&hex), format!("{get}{get}"), "it was off before, so it stays off");

        says(false);
        set(None);
        db::set_setting(&db::open(&dir).unwrap(), INDICATOR.note, Some("trying")).unwrap();
        indicator(&db::open(&dir).unwrap(), &hex).unwrap();
        assert_eq!(asked(&hex), get, "Hex had turned it off after all");
        set(Some("off"));
        indicator(&db::open(&dir).unwrap(), &hex).unwrap();
        assert_eq!(asked(&hex), format!("{get}{get}{}", put(true)), "and it was Meety that asked for it");
    }

    #[test]
    fn a_refused_change_is_made_up_for() {
        let hex = fake("anzeige-spaet");
        let dir = hex.dir.clone();
        let before = || db::setting(&db::open(&dir).unwrap(), INDICATOR.note).unwrap();
        let cli = hex.cli().unwrap();
        // Hex turns it off, but Meety gets no confirmation.
        let late =
            "#!/bin/sh\n[ \"$2\" = set ] && exit 1\necho '{\"status\":\"settings\",\"settings\":[{\"value\":true}]}'\n";
        let new = cli.with_extension("new");
        std::fs::copy(&cli, &new).unwrap();
        std::fs::write(&new, late).unwrap();
        std::fs::rename(&new, &cli).unwrap();
        assert!(indicator(&db::open(&dir).unwrap(), &hex).is_err());
        assert_eq!(before().as_deref(), Some("trying"));
    }

    #[test]
    fn without_the_overlay_a_recording_still_brings_the_indicator_back() {
        let (mut rt, dir, _ai) = opened("overlay-aus", "Beet");
        db::set_setting(&db::open(&dir).unwrap(), KEY, Some("off")).unwrap();
        db::set_setting(&db::open(&dir).unwrap(), INDICATOR.note, Some("on")).unwrap();
        rt.state.record.hud.off = true;
        rt.state.record.hud.problem = Some("Hex is not running.".into());
        let hex = fake("overlay-aus-hex");
        answer(&hex, 0, r#"{"status":"settings","settings":[{"value":false}]}"#);
        rt.state.back.as_mut().unwrap().hex = hex;
        let r = Recording { id: "7-1".into(), title: None, started_at_ms: now(), status: Status::Recording };
        rt.update(|s, tx| s.recorded(Event::Changed(r), tx));
        let back = || db::setting(&db::open(&dir).unwrap(), INDICATOR.note).unwrap().is_none();
        assert!((0..300).any(|_| back() || {
            std::thread::sleep(Duration::from_millis(10));
            false
        }));
    }

    #[test]
    fn follows_the_recording_and_the_setting() {
        let (mut rt, _dir, _ai) = opened("overlay", "Beet");
        let mut news = |status: Status| {
            let r = Recording { id: "7-1".into(), title: None, started_at_ms: now(), status };
            rt.update(|s, tx| s.recorded(Event::Changed(r), tx));
            rt.state.record.hud.told.0.as_ref().map(|t| t.recording)
        };
        assert_eq!(news(Status::Starting), Some(false));
        assert_eq!(news(Status::Recording), Some(true));
        assert_eq!(news(Status::Transcribing), None);
        news(Status::Recording);
        rt.update(|s, tx| s.show_recording("gone".into(), tx));
        assert_eq!(rt.state.open.as_ref().unwrap().id, "m1", "nothing new starts");
        rt.update(|s, tx| s.show_recording("7-1".into(), tx));
        assert_eq!(rt.state.open.as_ref().unwrap().id, "7-1");
        rt.update(|s, _| s.set_overlay(false));
        assert!(rt.state.record.hud.told.0.is_none());
        rt.update(|s, tx| s.stop_shown("another", tx));
        assert!(!rt.state.record.stopping);
    }
}
