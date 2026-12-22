//! The recording overlay: a small capsule above all windows with the time, a switch for the user's own microphone and
//! a button to stop. It never takes the focus, and it does nothing while nothing is recorded.

use std::path::Path;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use rune::{
    App, AppHandle, Color, Cx, Display, El, KeyPolicy, LiveRegion, OverlayHandle, OverlayInput, OverlayOptions,
    OverlayPlacement, OverlaySpec, Phase, SystemMaterial, Tx, WakeKey, col, el, icon, row, text,
};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, glyphs};

use crate::db;
use crate::live::{Hex, Status};
use crate::record::{dot, now, time};
use crate::ui::{self, BODY, Back, State, card};
use crate::unsaved::Place;

/// Setting: "off" if the user does not want the overlay.
const KEY: &str = "recording_overlay";
/// Setting: where the user dragged it, as "x,y".
const PLACE: &str = "recording_overlay_place";
/// Setting: whether Hex showed its own indicator before Meety turned it off. Without it, Meety has not touched it.
const BEFORE: &str = "hex_indicator_before";

/// Dot and time. They sit in the middle of the window and never move; the rest unfolds towards the middle of the
/// screen, so a click on the time can't hit a button that just came up.
const LEAD: f32 = 92.0;
const HEIGHT: f32 = 34.0;
/// Room for what unfolds, on either side.
const REST: f32 = 230.0;
/// Room for a sentence above or below.
const NOTE: f32 = 88.0;
const SIZE: (f32, f32) = (LEAD + 2.0 * REST, HEIGHT + 2.0 * NOTE);
/// Least distance to the edge of the screen.
const MARGIN: f32 = 12.0;
const FADE: Duration = Duration::from_millis(100);
const TICK: WakeKey = WakeKey::new(1);
/// Seconds between two looks at the microphone switch. Each one is a process of about 15 ms.
const LOOK: i64 = 3;
/// "Stop now?" takes no click right away, as it may be the second one of a double click, and gives up after a while.
const ARMED: std::ops::Range<f64> = 0.5..4.0;
const NOTE_SECONDS: f64 = 12.0;

/// What the app knows about the overlay.
#[derive(Default)]
pub struct Overlay {
    handle: Option<OverlayHandle<Hud>>,
    off: bool,
    /// What it was last told.
    told: Option<Shown>,
    /// Why Hex's own indicator is not as it should be yet.
    problem: Option<String>,
}

#[derive(Clone, PartialEq)]
struct Shown {
    id: String,
    started_at_ms: i64,
    /// Hex has really started.
    recording: bool,
    stopping: bool,
}

impl Overlay {
    pub fn new(app: &mut App<State>, back: &Back, force_dark: Option<bool>) -> Self {
        let read = db::open(&back.dir).and_then(|conn| Ok((db::setting(&conn, KEY)?, db::setting(&conn, PLACE)?)));
        let (on, place) = read.unwrap_or_default();
        let place = place.and_then(|p| p.split_once(',').and_then(|(x, y)| Some([x.parse().ok()?, y.parse().ok()?])));
        let hud = Hud::new(back.app.clone(), back.hex.clone(), force_dark, place);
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
        Overlay { handle: Some(handle), off: on.as_deref() == Some("off"), ..Default::default() }
    }

    pub fn failed(&self, error: &str) {
        let error = error.to_owned();
        if let Some(handle) = &self.handle {
            handle.update(move |h, tx| h.say(error, tx));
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
            stopping: self.record.stopping,
        });
        let hud = &mut self.record.hud;
        let before = std::mem::replace(&mut hud.told, shown.clone());
        let Some(handle) = hud.handle.clone().filter(|_| before != shown) else { return };
        let begins = before.is_none();
        match shown {
            Some(shown) => {
                handle.update(move |h, tx| h.show(shown, tx));
                if begins {
                    handle.fade_in(FADE);
                }
            }
            None => {
                handle.update(|h, _| h.expected = false);
                handle.fade_out(FADE);
                handle.after_hidden(|h, _| {
                    if !h.expected {
                        h.shown = None;
                    }
                });
            }
        }
        // Hex is certainly running now.
        if begins && self.record.hud.problem.is_some() {
            self.sync_indicator();
        }
    }

    /// Stops this recording and no other.
    fn stop_shown(&mut self, id: &str, tx: &mut Tx) {
        if self.record.is_current(id) {
            self.stop(tx);
        }
        // The overlay already says that it stops; whatever is true, it has to hear it.
        if let Some(told) = &mut self.record.hud.told {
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

    fn set_overlay(&mut self, on: bool) {
        self.record.hud.off = !on;
        self.record.hud.problem = None;
        self.keep(Place::Setting(KEY), (!on).then(|| "off".into()));
        self.refresh_hud();
        let Some(app) = self.back.as_ref().map(|b| b.app.clone()) else { return };
        // Only once it is written: what is in the database counts.
        self.write_then(Place::Setting(KEY), move |_| {
            app.update(|s: &mut State, _| s.sync_indicator());
            Ok(())
        });
    }

    /// Two indicators would be one too many. What Hex can't do now, it does with the next recording or start.
    pub fn sync_indicator(&self) {
        // A copy for trying things out must not touch the settings of the real Hex.
        let set = |name| std::env::var_os(name).is_some();
        if set("MEETY_DATA_DIR") && !set("MEETY_HEX_DIR") {
            return;
        }
        let Some(back) = &self.back else { return };
        let (dir, hex, app) = (back.dir.clone(), back.hex.clone(), back.app.clone());
        std::thread::spawn(move || {
            let problem = indicator(&dir, &hex).err();
            app.update(move |s: &mut State, _| s.record.hud.problem = problem);
        });
    }
}

/// Turns Hex's own indicator off once and remembers how it was, or puts it back. If the user turns it on again in
/// Hex, it stays on.
fn indicator(dir: &Path, hex: &Hex) -> Result<(), String> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock();
    let text = |e: Box<dyn std::error::Error + Send + Sync>| e.to_string();
    let conn = db::open(dir).map_err(text)?;
    let on = db::setting(&conn, KEY).map_err(text)?.as_deref() != Some("off");
    match (on, db::setting(&conn, BEFORE).map_err(text)?) {
        (true, None) => {
            let was = hex.indicator()?;
            // First the note, then the change: the way back must not get lost in between.
            db::set_setting(&conn, BEFORE, Some(if was { "on" } else { "off" })).map_err(text)?;
            if was && let Err(e) = hex.set_indicator(false) {
                db::set_setting(&conn, BEFORE, None).map_err(text)?;
                return Err(e);
            }
        }
        (false, Some(was)) => {
            if was == "on" {
                hex.set_indicator(true)?;
            }
            db::set_setting(&conn, BEFORE, None).map_err(text)?;
        }
        _ => {}
    }
    Ok(())
}

/// The overlay itself. It has a state of its own and lives on while the main window is closed.
struct Hud {
    app: AppHandle<State>,
    hex: Hex,
    me: Option<OverlayHandle<Hud>>,
    kits: [Rc<Kit>; 2],
    force_dark: Option<bool>,
    /// Stays until it has faded out.
    shown: Option<Shown>,
    expected: bool,
    second: i64,
    hovered: bool,
    mic: Mic,
    on_mic: bool,
    /// Since when Stop asks to be clicked again.
    armed: Option<f64>,
    note: Option<(String, f64)>,
    /// Where the user wants the middle of the time, in points of the whole desktop.
    place: Option<[f32; 2]>,
    /// Where Meety put it, and where it was last seen.
    put: Option<[f32; 2]>,
    seen: [f32; 2],
    /// The pointer was here, so the user may have moved it.
    touched: bool,
    dragging: bool,
    /// The rest unfolds to the left, a sentence shows above.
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
    fn new(app: AppHandle<State>, hex: Hex, force_dark: Option<bool>, place: Option<[f32; 2]>) -> Self {
        Hud {
            app,
            hex,
            me: None,
            kits: ui::kits(),
            force_dark,
            shown: None,
            expected: false,
            second: 0,
            hovered: false,
            mic: Mic::default(),
            on_mic: false,
            armed: None,
            note: None,
            place,
            put: None,
            seen: [0.0; 2],
            touched: false,
            dragging: false,
            left: true,
            above: true,
        }
    }

    fn show(&mut self, new: Shown, tx: &mut Tx) {
        tx.instant();
        let before = self.shown.replace(new.clone()).filter(|b| b.id == new.id);
        self.expected = true;
        if before.is_none() {
            self.mic = Mic { asked: self.mic.asked + 1, ..Mic::default() };
            (self.armed, self.note, self.hovered, self.on_mic, self.touched) = (None, None, false, false, false);
            self.settle(&rune::displays());
        }
        if new.recording && before.is_none_or(|b| !b.recording) {
            self.ask(None);
        }
        self.tick(tx);
    }

    /// Once per second while something is shown. `true`: it looks different now.
    fn tick(&mut self, tx: &mut Tx) -> bool {
        let Some(shown) = &self.shown else { return false };
        let ms = (now() - shown.started_at_ms).max(0);
        tx.wake_after_key(TICK, Duration::from_millis(1000 - (ms % 1000) as u64));
        if std::mem::replace(&mut self.second, ms / 1000) == ms / 1000 {
            return false;
        }
        let clock = tx.clock();
        self.armed.take_if(|at| clock - *at > ARMED.end);
        self.note.take_if(|(_, until)| clock > *until && !self.hovered);
        if self.mic.follow && self.second % LOOK == 0 {
            self.ask(None);
        }
        let moved = self.put.is_some_and(|p| (p[0] - self.seen[0]).abs() + (p[1] - self.seen[1]).abs() > 1.0);
        if self.touched && moved {
            self.place = Some(self.seen);
            let place = format!("{},{}", self.seen[0], self.seen[1]);
            self.app.update(move |s: &mut State, _| s.keep(Place::Setting(PLACE), Some(place)));
            self.settle(&rune::displays());
        }
        self.touched = self.hovered;
        tx.instant();
        true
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
        let (id, me, hex, known, number) =
            (shown.id.clone(), me.clone(), self.hex.clone(), self.mic.known, self.mic.asked);
        std::thread::spawn(move || {
            let refused = out.and_then(|out| hex.mute(&id, out).err());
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
        tx.instant();
        !same
    }

    fn say(&mut self, text: String, tx: &mut Tx) {
        tx.instant();
        tx.announce(text.clone(), LiveRegion::Polite);
        self.note = Some((text, tx.clock() + NOTE_SECONDS));
    }

    fn hover(&mut self, on: bool, tx: &mut Tx) {
        tx.instant();
        self.hovered = on;
        self.touched |= on;
        if !on {
            (self.armed, self.on_mic) = (None, false);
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

fn view(h: &Hud, cx: &mut Cx<Hud>) -> El {
    let k = &h.kits[h.force_dark.unwrap_or(cx.system_dark()) as usize];
    let window = el().w_full().h_full();
    let Some(shown) = &h.shown else { return window };
    let glass = !cx.system_reduced_transparency();
    let edge = if k.dark { Color::WHITE.alpha(0.16) } else { Color::BLACK.alpha(0.12) };
    let surface = |radius: f32| {
        let veil = if glass { k.c.layer_01.alpha(if k.dark { 0.75 } else { 0.7 }) } else { k.c.layer_01 };
        let base = el().radius(radius).fill(k.c.layer_01).shadow(3.0, 10.0, Color::BLACK.alpha(0.22));
        let base = if glass { base.system_material(SystemMaterial::Glass) } else { base };
        (base, el().radius(radius).fill(veil).border(0.5, edge))
    };
    let ms = (now() - shown.started_at_ms).max(0);
    let lead = row()
        .key("time")
        .w(LEAD)
        .h(HEIGHT)
        .gap(8.0)
        .center()
        .role("button")
        .label("Show the recording in Meety")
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
        .child(dot(k))
        .child(time(ms, k));
    let out = h.mic.out == Some(true);
    let quiet = |s: &str| text(s.to_owned()).font(k.ty.ui).color(k.c.text_muted);
    let unfolded = h.hovered || h.armed.is_some();
    let rest = if shown.stopping {
        Some(row().px(10.0).child(quiet("Stopping…")))
    } else if unfolded {
        // Stop is next to the time, so it does not move when the other label changes.
        let (mic, stop) = (h.mic.known.then(|| mic(h, k)), Some(stop(h, k)));
        let buttons = if h.left { [mic, stop] } else { [stop, mic] };
        Some(row().gap(4.0).px(6.0).center_y().children(buttons.into_iter().flatten()))
    } else {
        // Without the pointer too: it must not go unnoticed that something is missing from the recording.
        out.then(|| {
            let sign = icon(&glyphs::MIC, 13.0).color(k.c.icon_muted);
            row().px(10.0).gap(5.0).center_y().child(sign).child(quiet("Not recording you"))
        })
    };
    let (lead, rest) = (Some(lead), rest.map(|r| r.h(HEIGHT).key("rest")));
    let (base, face) = surface(HEIGHT / 2.0);
    let parts = if h.left { [rest, lead] } else { [lead, rest] };
    let side = (SIZE.0 - LEAD) / 2.0;
    let (from_left, from_right) = if h.left { (None, Some(side)) } else { (Some(side), None) };
    let capsule = base
        .key("capsule")
        .pin(from_left, Some(NOTE), from_right, None)
        .hit()
        .window_drag_only()
        .on_hover_change(|h: &mut Hud, on, tx| h.hover(on, tx))
        .child(face.child(row().h(HEIGHT).center_y().children(parts.into_iter().flatten())));

    let hint = match (&h.note, out) {
        (Some((note, _)), _) => Some((note.as_str(), true)),
        (None, true) if unfolded => Some(("Not recording you, others still hear you.", false)),
        (None, false) if h.on_mic => {
            Some(("Leaves your voice out of the recording only. Others in the call still hear you.", false))
        }
        _ => None,
    };
    let hint = hint.filter(|_| !shown.stopping || h.note.is_some()).map(|(hint, problem)| {
        let (base, face) = surface(12.0);
        let color = if problem { k.c.danger.fg } else { k.c.text_base };
        let line = text(hint.to_owned()).font(k.ty.ui).color(color).wrap().max_w(LEAD + REST - 40.0);
        let gap = Some(NOTE + HEIGHT + 8.0);
        let (top, bottom) = if h.above { (None, gap) } else { (gap, None) };
        base.key("hint").pin(from_left, top, from_right, bottom).child(face.px(12.0).py(7.0).child(line))
    });
    window.child(capsule).children(hint)
}

/// It says what happens to the recording: a crossed-out microphone would look like being muted in the call.
fn mic(h: &Hud, k: &Rc<Kit>) -> El {
    let out = h.mic.out == Some(true);
    let button = Button::new(if out { "Record me again" } else { "Leave me out" })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .icon(&glyphs::MIC)
        .on_press(move |h: &mut Hud, tx: &mut Tx| {
            tx.instant();
            h.ask(Some(!out));
        });
    let label = if out { "Record my microphone again" } else { "Leave my microphone out of the recording" };
    let button = button.build(k).radius(11.0).key("mic").label(label);
    button.opacity(if h.mic.switching { 0.5 } else { 1.0 }).on_hover_change(|h: &mut Hud, on, tx| {
        tx.instant();
        h.on_mic = on;
    })
}

fn stop(h: &Hud, k: &Rc<Kit>) -> El {
    let (label, variant) =
        if h.armed.is_some() { ("Stop now?", ButtonVariant::Danger) } else { ("Stop", ButtonVariant::Neutral) };
    let button = Button::new(label)
        .variant(variant)
        .control_size(ControlSize::Small)
        .on_press(|h: &mut Hud, tx: &mut Tx| h.stop(tx));
    // As wide as the question, so that it stays under the pointer.
    button.build(k).radius(11.0).min_w(82.0).key("stop")
}

/// The part of the settings page.
pub fn setting(s: &State, k: &Rc<Kit>) -> El {
    let on = !s.record.hud.off;
    let muted = |s: String| text(s).font(k.ty.ui).color(k.c.text_muted).wrap();
    let about = "A small timer above all windows while Hex records, with a button to stop. It takes the place of \
                 Hex’s own indicator, which Meety turns off once and puts back when you turn this off. While Meety \
                 is not running, neither shows.";
    let state = text(if on { "On" } else { "Off" }).font(BODY).color(k.c.text_base);
    let problem =
        s.record.hud.problem.as_ref().map(|e| {
            muted(format!("Hex’s own indicator is unchanged. Meety tries again with the next recording. {e}"))
        });
    let toggle = Button::new(if on { "Turn off" } else { "Turn on" })
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press(move |s: &mut State, _: &mut Tx| s.set_overlay(!on))
        .build(k)
        .key("overlay")
        .label(if on { "Turn off the recording overlay" } else { "Turn on the recording overlay" });
    let words = col().grow(1.0).min_w(0.0).child(state).children(problem);
    let line = row().w_full().px(14.0).py(10.0).gap(12.0).center_y().child(words).child(toggle);
    col().w_full().child(muted(about.into())).child(card(k).child(line))
}

#[cfg(test)]
mod tests {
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

    fn hud() -> Runtime<Hud> {
        let hex = Hex { dir: "/nowhere".into(), cli: None };
        let hud = Hud::new(App::new(ui::spec()).handle(), hex, None, None);
        let mut rt = Runtime::new(hud, view, SIZE, Env { system_dark: false, scale: 1.0 });
        let shown = Shown { id: "7-1".into(), started_at_ms: now() - 61_000, recording: true, stopping: false };
        rt.update(|h, tx| h.show(shown, tx));
        rt.frame(0.1);
        rt
    }

    fn click(rt: &mut Runtime<Hud>, x: f32, wait: f64) {
        rt.pointer_move(x, SIZE.1 / 2.0);
        rt.frame(wait);
        rt.pointer_down(x, SIZE.1 / 2.0);
        rt.pointer_up(x, SIZE.1 / 2.0);
        rt.frame(0.01);
    }

    #[test]
    fn stops_only_after_a_second_deliberate_click() {
        let mut rt = hud();
        // Right next to the time, on the left of it.
        let stop = (SIZE.0 - LEAD) / 2.0 - 45.0;
        click(&mut rt, stop, 0.1);
        assert!(!rt.state.hovered && rt.state.armed.is_none(), "folded, there is nothing to hit");
        rt.pointer_move(SIZE.0 / 2.0, SIZE.1 / 2.0);
        rt.frame(0.1);
        assert!(rt.state.hovered);
        click(&mut rt, stop, 0.1);
        click(&mut rt, stop, 0.1);
        assert!(rt.state.armed.is_some(), "a double click only asks");
        assert!(!rt.state.shown.as_ref().unwrap().stopping);
        rt.pointer_move(5.0, 5.0);
        rt.frame(0.1);
        assert!(rt.state.armed.is_none(), "leaving takes it back");
        rt.pointer_move(SIZE.0 / 2.0, SIZE.1 / 2.0);
        rt.frame(0.1);
        click(&mut rt, stop, 0.1);
        click(&mut rt, stop, 0.8);
        assert!(rt.state.shown.as_ref().unwrap().stopping);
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
        assert!(indicator(&dir, &hex).unwrap_err().contains("not running"));
        says(true);
        indicator(&dir, &hex).unwrap();
        assert_eq!(asked(&hex), format!("{get}{}", put(false)), "made up for");
        says(true);
        indicator(&dir, &hex).unwrap();
        assert_eq!(asked(&hex), "", "turned on again by the user: stays on");
        set(Some("off"));
        indicator(&dir, &hex).unwrap();
        assert_eq!(asked(&hex), put(true));

        says(false);
        set(None);
        indicator(&dir, &hex).unwrap();
        set(Some("off"));
        indicator(&dir, &hex).unwrap();
        assert_eq!(asked(&hex), get, "it was off before, so it stays off");
    }

    #[test]
    fn follows_the_recording_and_the_setting() {
        let (mut rt, _dir, _ai) = opened("overlay", "Beet");
        let mut news = |status: Status| {
            let r = Recording { id: "7-1".into(), title: None, started_at_ms: now(), status };
            rt.update(|s, tx| s.recorded(Event::Changed(r), tx));
            rt.state.record.hud.told.as_ref().map(|t| t.recording)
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
        assert!(rt.state.record.hud.told.is_none());
        rt.update(|s, tx| s.stop_shown("another", tx));
        assert!(!rt.state.record.stopping);
    }
}
