//! The recording overlay: a small capsule above all windows with the time, which opens into a switch for the user's own
//! microphone and a button to stop. It never takes the focus, and it does nothing while nothing is recorded. Measures,
//! colours and springs are those of Hex's own capsule, which it stands in for.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::Duration;

use rune::{
    Align, App, AppHandle, Color, Cx, Cycle, Display, DotCycle, DotCycleDot, El, Icon, KeyPolicy, LiveRegion,
    OverlayHandle, OverlayInput, OverlayOptions, OverlayPlacement, OverlaySpec, Phase, Spring, Transition, Tx, WakeKey,
    col, el, icon, row, text,
};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, glyphs};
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
use crate::record::{RECORD, now};
use crate::takeover::{self, INDICATOR, ONE_AT_A_TIME, take_over};
use crate::ui::{self, BODY, Back, State, card, clock};
use crate::unsaved::Place;

/// Setting: "off" if the user does not want the overlay.
const KEY: &str = "recording_overlay";
/// Setting: "off" if a recording must not end by itself.
const AUTO_STOP: &str = "stop_after_call";
/// Setting: where the user dragged it, as "x,y".
const PLACE: &str = "recording_overlay_place";
/// Threads and time. They sit in the middle of the window and never move; the rest opens towards the middle of the
/// screen, so a click on the time can't hit a button that just came up.
const LEAD: f32 = 150.0;
const HEIGHT: f32 = 36.0;
/// The capsule when it is open.
const PANEL: f32 = 252.0;
const RADIUS: f32 = 14.0;
const PAD: f32 = 6.0;
const ROW: f32 = 32.0;
const GAP: f32 = 2.0;
/// The line under the switch for the microphone.
const LINE: f32 = 18.0;
/// Two lines that say what a question is about.
const TITLE: f32 = 44.0;
/// Room for what opens and for a sentence, on every side.
const REST: (f32, f32) = (PANEL - LEAD + 16.0, 260.0);
const SIZE: (f32, f32) = (LEAD + 2.0 * REST.0, HEIGHT + 2.0 * REST.1);
/// Least distance to the edge of the screen.
const MARGIN: f32 = 12.0;
const FADE: Duration = Duration::from_millis(160);
const OPEN: Spring = Spring::new(0.28, 0.0);
const CLOSE: Spring = Spring::new(0.24, 0.0);
/// How rows come and go.
const ENTER: Spring = Spring::new(0.2, 0.0);
const EXIT: Spring = Spring::new(0.16, 0.0);
static STOP: Icon = line_icon("stop", r#"<rect x="3" y="3" width="10" height="10" rx="1" fill="currentColor"/>"#);
static OUT: Icon = line_icon(
    "out",
    r#"<path d="M8 3H4.5A1.5 1.5 0 0 0 3 4.5V11.5A1.5 1.5 0 0 0 4.5 13H11.5A1.5 1.5 0 0 0 13 11.5V8 M10 3H13V6 M13 3L8 8" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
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
    kit: Rc<Kit>,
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
            // Dark on any screen, as in Hex.
            kit: ui::kits()[1].clone(),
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
        if std::mem::replace(&mut self.second, ms / 1000) == ms / 1000 {
            return false;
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
            self.place = Some(self.seen);
            let place = format!("{},{}", self.seen[0], self.seen[1]);
            self.app.update(move |s: &mut State, _| s.keep(Place::Setting(PLACE), Some(place)));
            self.settle(&rune::displays());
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
        let same = self.mic.known == known && self.mic.out == out && !self.mic.switching;
        self.mic = Mic { known, out, follow: self.mic.follow || out.is_some(), asked: number, ..Mic::default() };
        let error = refused.or(error);
        let same = same && error.is_none();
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

fn view(h: &Hud, _: &mut Cx<Hud>) -> El {
    let k = &h.kit;
    let window = el().w_full().h_full();
    if h.shown.is_none() && h.prompt.is_none() {
        return window;
    }
    // No glass: Hex's capsule is one opaque colour, so the text reads the same above any window.
    let surface = |e: El| {
        let base = e.radius(RADIUS).fill(Color::srgb_u8(22, 22, 22)).border(0.5, Color::srgb_u8(58, 58, 58));
        base.shadow(8.0, 16.0, Color::BLACK.alpha(0.25)).shadow(1.0, 3.0, Color::BLACK.alpha(0.2))
    };
    let ready = h.prompt.as_ref().filter(|p| h.shown.is_none() && matches!(p, Prompt::Ready { .. }));
    let label = match h.shown {
        _ if ready.is_some() => "Show the notes in Meety",
        Some(_) => "Show the recording in Meety",
        None => "Show the event in Meety",
    };
    // The time and what stood there before the recording fade into each other.
    let inside = |key: &'static str| {
        let inside = row().key(key).absolute(0.0, 0.0).size(LEAD, HEIGHT).pl(12.0).pr(16.0).gap(6.0).center_y();
        inside.transition(Transition::opacity()).transition_motion(ENTER, EXIT)
    };
    let inside = match &h.shown {
        Some(shown) => {
            let ms = (now() - shown.started_at_ms).max(0);
            // From one hour on, the time takes its room from the threads.
            let digits = if ms < 3_600_000 { 38.0 } else { 50.0 };
            let elapsed = text(clock(ms)).font(k.ty.ui_medium.features("'tnum' 1")).color(k.c.text_muted);
            let threads = threads(h, shown, FIELD + 38.0 - digits);
            inside("elapsed").child(threads).child(elapsed.w(digits).align(Align::End))
        }
        None => {
            let label = match &h.prompt {
                Some(Prompt::Call { event, .. }) => call::when(event.start_ms, now()),
                Some(Prompt::Waiting { starting: true }) => "Starting…".into(),
                Some(Prompt::Ready { .. }) => "Summary ready".into(),
                Some(Prompt::Missed) => "Not recording".into(),
                _ => "Waiting for Hex".into(),
            };
            let glyph = if ready.is_some() { &glyphs::CHECK } else { &glyphs::CALENDAR };
            let label = text(label).font(k.ty.ui_medium.features("'tnum' 1")).color(k.c.text_muted);
            let line = inside("soon").pl(16.0).gap(8.0);
            // At the edge that stays, like the time.
            let line = if h.left { line.child(el().grow(1.0)) } else { line };
            line.child(icon(glyph, 16.0).color(k.c.text_muted)).child(label)
        }
    };
    let lead = el()
        .key("time")
        .size(LEAD, HEIGHT)
        .role("button")
        .label(label)
        .on_screen_layout(|h: &mut Hud, [x, y, w, height]| h.seen = [x + w / 2.0, y + height / 2.0])
        .on_drag(|h: &mut Hud, d, tx| match d.phase {
            Phase::Down => h.dragging = false,
            Phase::Move if !h.dragging && d.dx.hypot(d.dy) > 3.0 => {
                h.dragging = true;
                tx.drag_window();
            }
            _ => {}
        })
        .on_press(|h: &mut Hud| h.open())
        .child(inside);
    let question = h.question();
    let asks = questions(h, question.as_ref());
    let out = h.mic.out == Some(true);
    let stopping = h.shown.as_ref().is_some_and(|s| s.stopping);
    let open = asks.is_some() || h.shown.is_some() && (h.hovered || h.armed.is_some() || stopping);
    let fade = |e: El, on: bool| {
        let e = e.opacity(if on { 1.0 } else { 0.0 }).opacity_motion(if on { ENTER } else { EXIT });
        if on { e } else { e.inert().a11y_hidden() }
    };
    let beside = |words: &str, on: bool| {
        let line = text(words.to_owned()).font(k.ty.small).color(k.c.text_muted);
        let from = if h.left { 16.0 } else { -6.0 };
        fade(row().key(words.to_owned()).absolute(from, 0.0).h(HEIGHT).center_y().child(line), on)
    };
    // Without the pointer it must not go unnoticed that something is missing from the recording. With it, there is a
    // row for that, and here is what a click on the time does.
    // Without a link there is a row for that.
    let leads = match &question {
        Some(Prompt::Call { event, recording: false, .. }) => calendar::join_link(event).is_some(),
        Some(Prompt::Waiting { .. } | Prompt::Missed) => false,
        _ => true,
    };
    // What follows from the call, and with the pointer what a click does.
    let steps = ready.map(|r| r.wording().1).filter(|s| !s.is_empty());
    let to_notes = ready.is_some() && h.hovered;
    let wide = to_notes || steps.is_some() || out && h.shown.is_some();
    let steps = steps.map(|s| beside(&s, !to_notes));
    let link = beside("Open in Meety", open && leads || to_notes).role("button").label("Open in Meety");
    let beside = el()
        .key("beside")
        .size(PANEL - LEAD, HEIGHT)
        .child(beside("Not recording you", out && !open))
        .children(steps)
        .child(link.on_press(|h: &mut Hud| h.open()));
    let known = h.mic.known;
    let (above, below) = if h.above { (PAD, 0.0) } else { (0.0, PAD) };
    let rows = |key: &'static str| {
        let rows = col().key(key).w(PANEL).px(PAD).pt(above).pb(below).gap(GAP);
        rows.transition(Transition::opacity()).transition_motion(ENTER, EXIT)
    };
    let (rows, full) = match (asks, &h.shown) {
        (Some((key, asks)), _) => {
            let full = HEIGHT + PAD + TITLE + (asks.len() - 1) as f32 * (GAP + ROW);
            (rows(key).children(asks), full)
        }
        (None, Some(shown)) => {
            let (stop, mic, mark) = (stop(h, shown), known.then(|| mic(h, shown)), mark(h, shown));
            let copy = copy(h, shown);
            // Stop is next to the time, whichever way it opens.
            let all = if h.above {
                [mic, Some(copy), Some(mark), Some(stop)]
            } else {
                [Some(stop), Some(mark), Some(copy), mic]
            };
            let full = HEIGHT + PAD + 3.0 * ROW + 2.0 * GAP + if known { ROW + LINE + GAP } else { 0.0 };
            // They are there before it opens: a row that only arrives with the edge would travel with it, over the time.
            (fade(rows("rows").children(all.into_iter().flatten()), open), full)
        }
        (None, None) => (rows("nothing"), HEIGHT),
    };
    let (width, height) = (if open || wide { PANEL } else { LEAD }, if open { full } else { HEIGHT });

    // What is inside keeps its place on the screen, only the edge moves over it.
    let pin = |e: El, x: f32, y: f32| {
        let (left, right) = if h.left { (None, Some(x)) } else { (Some(x), None) };
        let (top, bottom) = if h.above { (None, Some(y)) } else { (Some(y), None) };
        e.pin(left, top, right, bottom)
    };
    let header = pin(row().key("header").h(HEIGHT).center_y(), 0.0, 0.0);
    let header = if h.left { header.child(beside).child(lead) } else { header.child(lead).child(beside) };
    // Clipped one level further in, as the clip would take the shadow too.
    let inside = el().size(width, height).clip_rounded(RADIUS).child(header).child(pin(rows, 0.0, HEIGHT));
    let capsule = surface(pin(el().key("capsule"), REST.0, REST.1).size(width, height))
        .hit()
        .window_drag_only()
        .on_hover_change(|h: &mut Hud, on, tx| h.hover(on, tx))
        .child(inside);
    let bubble = |key: &'static str| surface(pin(row().key(key), REST.0, REST.1 + height + 8.0)).px(16.0).py(9.0);
    let note = h.note.as_ref().map(|(note, _)| {
        let line = text(note.clone()).font(k.ty.ui).color(k.c.danger.fg).wrap().max_lines(4).max_w(PANEL - 32.0);
        bubble("note").child(line)
    });
    // Marked by its key or copied in the window: its row can't say so.
    let marked = h.marked.map(|(ms, _)| moment::label(ms)).or(h.copied.map(|_| COPIED.to_owned()));
    let marked = marked.filter(|_| !open);
    // No row has room for that.
    let left_out = h.copied.and_then(|(_, left_out)| left_out).map(str::to_owned);
    let marked = left_out.or(marked).filter(|_| note.is_none()).map(|words| {
        let words = text(words).font(k.ty.ui).color(k.c.text_base).wrap().max_w(PANEL - 32.0);
        bubble("marked").child(words)
    });
    // No fault for sure, so it is no red either, and an error goes first.
    let hint = h.hint.filter(|_| note.is_none() && marked.is_none() && !stopping).map(|who| {
        let (what, next) = h.missing(who);
        let line = |s: &str, font, ink| text(s.to_owned()).font(font).color(ink).wrap().a11y_hidden();
        let words = col().gap(2.0).max_w(PANEL - 40.0);
        let words = words.child(line(&what, k.ty.ui, k.c.text_base)).child(line(next, k.ty.small, k.c.text_muted));
        let hint = bubble("hint").hit().role("button").label(format!("{what}. {next} Dismiss"));
        let close = icon(&glyphs::CLOSE, 12.0).color(k.c.icon_muted);
        let hint = hint.pr(12.0).gap(10.0).hover(Color::srgb_u8(32, 32, 32)).child(words).child(close);
        hint.on_press(|h: &mut Hud| h.hint = None)
    });
    window.child(capsule).children(note).children(marked).children(hint)
}

fn entry(k: &Kit, glyph: &'static Icon, label: &str, ink: Color) -> El {
    let words = text(label.to_owned()).font(k.ty.ui).color(ink).a11y_hidden();
    let entry = row().h(ROW).px(10.0).gap(8.0).center_y().radius(RADIUS - PAD).role("button").label(label);
    entry.hover(k.c.hover).child(icon(glyph, 16.0).color(ink)).child(words)
}

/// What there is to decide and the rows to do so, with a key of its own.
fn questions(h: &Hud, prompt: Option<&Prompt>) -> Option<(&'static str, Vec<El>)> {
    let k = &h.kit;
    let prompt = prompt?;
    let (what, more) = prompt.wording();
    let what = text(what).font(k.ty.ui_medium).color(k.c.text_strong).truncate();
    let more = text(more).font(k.ty.small).color(k.c.text_muted).truncate();
    let title = col().key("question").w_full().h(TITLE).px(10.0).pt(5.0).gap(2.0).child(what).child(more);
    let row = |key: &'static str, glyph, label: &str, main: bool| {
        entry(k, glyph, label, if main { k.c.text_strong } else { k.c.text_muted }).key(key)
    };
    match prompt {
        Prompt::Ending { .. } => {
            let keep = row("keep", &RECORD, "Keep recording", true);
            let keep = keep.on_press(|h: &mut Hud, tx: &mut Tx| h.keep_recording(tx));
            let stop = row("stop-now", &STOP, "Stop now", false).on_press(|h: &mut Hud, tx: &mut Tx| {
                if h.settled(tx) {
                    h.stop_now(tx);
                }
            });
            Some(("ending", vec![title, keep, stop]))
        }
        Prompt::Waiting { starting: true } | Prompt::Ready { .. } => None,
        Prompt::Waiting { .. } => {
            let drop = row("drop", &glyphs::CLOSE, "Don’t record", false)
                .on_press(|h: &mut Hud, tx: &mut Tx| h.answer(tx, |s, _| s.drop_waiting()));
            Some(("waiting", vec![title, drop]))
        }
        Prompt::Missed => {
            let record = row("record", &RECORD, "Record now", true)
                .on_press(|h: &mut Hud, tx: &mut Tx| h.answer(tx, |s, tx| s.record_missed(tx)));
            let drop = row("drop", &glyphs::CLOSE, "Don’t record", false)
                .on_press(|h: &mut Hud, tx: &mut Tx| h.answer(tx, |s, _| s.drop_waiting()));
            Some(("missed", vec![title, record, drop]))
        }
        Prompt::Call { event, recording, trouble } => {
            let link = calendar::join_link(event);
            let act = |row: El, act: fn(&mut State, &Event, &mut Tx)| {
                let event = event.clone();
                row.on_press(move |h: &mut Hud, tx: &mut Tx| {
                    let event = event.clone();
                    h.answer(tx, move |s, tx| act(s, &event, tx));
                })
            };
            let joins = |row: El| row.help(link.unwrap_or_default().to_owned());
            let (join, open) = ("Join", &OUT);
            let mut rows = vec![title];
            match (recording, link.is_some()) {
                // "Record" would only lead to an error now.
                (false, joinable) if trouble.is_some() => {
                    rows.push(act(row("hex", open, "Open Hex", true), State::open_hex));
                    if joinable {
                        rows.push(joins(act(row("join", open, join, false), State::join)));
                    }
                }
                (false, true) => {
                    rows.push(joins(act(row("record", &RECORD, "Join & record", true), State::join_and_record)));
                    rows.push(joins(act(row("join", open, join, false), State::join)));
                }
                (false, false) => {
                    rows.push(act(row("record", &RECORD, "Record", true), State::join_and_record));
                    rows.push(act(row("event", open, "Open event", false), State::go_to_event));
                }
                (true, joinable) => {
                    if joinable {
                        rows.push(joins(act(row("join", open, join, true), State::join)));
                    }
                    rows.push(act(row("switch", &STOP, "Stop, then record the next", false), State::switch_to));
                }
            }
            rows.push(act(row("dismiss", &glyphs::CLOSE, "Not now", false), |s, e, _| s.dismiss_call(e)));
            Some(("call", rows))
        }
    }
}

/// It says what happens to the recording, and below that what does not: "Mute" and a crossed-out microphone would look
/// like being muted in the call.
fn mic(h: &Hud, shown: &Shown) -> El {
    let k = &h.kit;
    let out = h.mic.out == Some(true);
    let entry = entry(k, &glyphs::MIC, if out { "Record me again" } else { "Leave me out" }, k.c.text_muted)
        .label(if out { "Record my microphone again" } else { "Leave my microphone out of the recording" })
        .on_press(move |h: &mut Hud| h.ask(Some(!out)));
    let idle = h.mic.switching || shown.stopping;
    let entry = entry.disabled(idle).opacity(if idle { 0.5 } else { 1.0 });
    let line = text("Others in the call still hear you").font(k.ty.small).color(k.c.text_muted);
    col().key("mic").child(entry).child(row().h(LINE).pl(34.0).child(line))
}

/// It says in its own place that it worked.
fn mark(h: &Hud, shown: &Shown) -> El {
    let k = &h.kit;
    let row = match h.marked {
        Some((ms, _)) => entry(k, &glyphs::CHECK, &moment::label(ms), k.c.text_strong),
        None => entry(k, &moment::FLAG, "Mark this moment", k.c.text_muted),
    };
    let idle = !shown.recording || shown.stopping;
    let row = row.key("mark").disabled(idle || h.marked.is_some()).opacity(if idle { 0.5 } else { 1.0 });
    row.on_press(|h: &mut Hud| h.app.update(|s: &mut State, tx| s.mark_moment(tx)))
}

/// For the guests, to paste into the chat of the call.
fn copy(h: &Hud, shown: &Shown) -> El {
    let (k, id) = (&h.kit, shown.id.clone());
    let row = match h.copied {
        Some(_) => entry(k, &glyphs::CHECK, COPIED, k.c.text_strong),
        None => entry(k, &glyphs::COPY, Notice::Chat.label(), k.c.text_muted),
    };
    row.key("copy-notice").disabled(h.copied.is_some()).on_press(move |h: &mut Hud| {
        let id = id.clone();
        h.app.update(move |s: &mut State, tx| s.copy_notice(Notice::Chat, &id, tx));
    })
}

fn stop(h: &Hud, shown: &Shown) -> El {
    let k = &h.kit;
    let (label, ink) = match h.armed {
        _ if shown.stopping => ("Stopping…", k.c.text_muted),
        Some(_) => ("Stop now? Click again", k.c.danger.fg),
        None => ("Stop", k.c.text_strong),
    };
    entry(k, &STOP, label, ink).key("stop").disabled(shown.stopping).on_press(|h: &mut Hud, tx: &mut Tx| h.stop(tx))
}

const FIELD: f32 = 78.0;
const TURNS: usize = 24;

/// Two threads of light that wind around each other at an even pace, on the grid of dots Hex shows the voices on. Hex
/// tells nobody else how loud it is, so they are always equally high and never react to anything.
fn threads(h: &Hud, shown: &Shown, width: f32) -> El {
    static DOTS: LazyLock<[&[DotCycleDot]; 2]> = LazyLock::new(|| [dots(false), dots(true)]);
    let runs = shown.recording && !shown.stopping && h.note.is_none();
    // The others are still being recorded, only less is. Just below 1, as Rune hands a fully opaque grid to Core
    // Animation, which moves each dot at the full rate of the screen for as long as the recording takes.
    let light = if runs && h.mic.out != Some(true) { 0.98 } else { 0.4 };
    let grid = DotCycle {
        view: FIELD,
        color: Color::srgb_u8(241, 236, 226),
        fps: 12.0,
        dots: DOTS[runs as usize],
        essential: false,
    };
    // The grid is square, its rows are in the middle.
    let grid =
        el().key("threads").pin(Some(0.0), Some((HEIGHT - width) / 2.0), None, None).size(width, width).dot_cycle(grid);
    el().size(width, HEIGHT).child(grid.opacity(light)).a11y_hidden()
}

/// Computed once and kept.
fn dots(moving: bool) -> &'static [DotCycleDot] {
    const PITCH: f32 = 2.6;
    let light = |x: f32, y: f32, turn: f32| {
        use std::f32::consts::{PI, TAU};
        let lens = (PI * x).sin().max(0.0);
        let thread = |side: f32| {
            let angle = TAU * (1.5 * x - turn) + side;
            let away = y - 2.4 * lens * angle.sin();
            (-away * away / 0.6).exp() * (0.72 + 0.28 * angle.cos())
        };
        (0.07 + thread(0.0).max(thread(PI))).min(1.0) * lens.powf(0.6)
    };
    let dots = (0..30 * 7).map(|i| {
        let (column, line) = ((i % 30) as f32, (i / 30) as f32 - 3.0);
        let at = |turn: usize| light((column + 0.5) / 30.0, line, turn as f32 / TURNS as f32);
        let cycle = moving.then(|| {
            let stops: Vec<_> = (0..=TURNS).map(|t| (t as f32 / TURNS as f32, at(t % TURNS))).collect();
            Cycle { period: 8.0, phase: 0.0, stops: stops.leak(), still: at(0), fps: 12.0 }
        });
        let (x, y) = (column * PITCH + 0.3, FIELD / 2.0 + line * PITCH - 1.0);
        DotCycleDot { x, y, size: 2.0, radius: 1.0, still: at(0), cycle }
    });
    dots.collect::<Vec<_>>().leak()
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
        let hud = Hud::new(App::new(ui::spec()).handle(), hex.dir.clone(), hex, None);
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
            let full = HEIGHT + PAD + 4.0 * ROW + LINE + 3.0 * GAP;
            let top = REST.1 + if open { full } else { HEIGHT } + 8.0;
            assert!(2.0 * middle - top <= SIZE.1, "all of it is in the window: {top} {middle}");
        }
    }

    /// On the row next to the time, above it.
    fn click_stop(rt: &mut Runtime<Hud>, wait: f64) {
        let (x, y) = (SIZE.0 / 2.0, (SIZE.1 - HEIGHT - ROW) / 2.0);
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
    fn moves_slowly_and_only_while_recording() {
        let mut rt = hud();
        assert!((40..=70).contains(&frames(&mut rt)), "about twelve per second");
        rt.set_system_reduced_motion(true);
        assert!(frames(&mut rt) <= 8, "still");
        rt.set_system_reduced_motion(false);
        rt.update(|h, tx| h.say("busy".into(), tx));
        assert!(frames(&mut rt) <= 8, "something is wrong");
        rt.update(|h, _| h.note = None);
        assert!(frames(&mut rt) >= 40);
        rt.update(|h, _| h.shown.as_mut().unwrap().stopping = true);
        assert!(frames(&mut rt) <= 8);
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
        let (x, y) = (SIZE.0 / 2.0, (SIZE.1 - HEIGHT) / 2.0 - 30.0);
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
