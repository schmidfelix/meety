//! Recording from the interface: starting, stopping, notes during the meeting and what becomes of them afterwards.
//! An open recording is an ordinary open meeting (`Open`) whose text is the notes and that has no `Meeting` yet.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rune::{El, Icon, KeyEvent, MenuItem, TextEdit, Tx, WakeKey, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, Callout, ControlSize, Kit, Spinner, glyphs};

use crate::calendar;
use crate::call;
use crate::db::{Segment, Transcript};
use crate::detail::{self, DOC, Open, line_icon};
use crate::gate;
use crate::hotkey;
use crate::hud;
use crate::live::{self, Event, Loose, Recording, Status};
use crate::manage::{self, MenuFor};
use crate::moment;
use crate::ready::Ready;
use crate::ui::{Axis, FACTS, NUMBER, State, clock, list_row};
use crate::unsaved::Place;

pub static RECORD: Icon =
    line_icon("record", r#"<circle cx="8" cy="8" r="6.2" stroke="currentColor" stroke-width="1.6"/>"#);

const CLOCK: WakeKey = WakeKey::new(1);

#[derive(Default)]
pub struct Recorder {
    /// What Hex is recording or transcribing right now, no matter who started it.
    pub current: Option<Recording>,
    /// Its transcript so far.
    lines: Vec<Segment>,
    /// Draft for which Hex is being asked to start.
    pub starting: Option<String>,
    /// The last draft for which Hex was asked to start, and when.
    tried: Option<(String, i64)>,
    /// Hex was asked to stop the current recording.
    pub stopping: bool,
    /// Finished in Hex, on its way through the import.
    pub ended: Option<String>,
    /// Its notes are awaited, or have just come.
    pub ready: Option<Ready>,
    /// Why there is no transcript for these notes.
    failed: HashMap<String, String>,
    /// Notes without a meeting, newest first.
    pub loose: Vec<Loose>,
    /// The capsule that shows the recording above all windows.
    pub hud: hud::Overlay,
    /// Marks a moment from any app.
    pub hotkey: hotkey::Hotkey,
    /// The menu offers to stop.
    in_menu: bool,
    /// The time last shown, in seconds.
    shown: i64,
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

impl Recorder {
    pub fn is_current(&self, id: &str) -> bool {
        self.current.as_ref().is_some_and(|r| r.id == id)
    }

    /// A recording can be started.
    pub fn idle(&self) -> bool {
        self.current.is_none() && self.starting.is_none()
    }

    /// Hex is busy with a recording that is over.
    pub fn is_finishing(&self) -> bool {
        self.current.as_ref().is_some_and(|r| self.stopping || r.status == Status::Transcribing)
    }

    /// How long this recording has been going on; `None` if it is not being recorded.
    pub fn elapsed(&self, id: &str) -> Option<i64> {
        let r = self.current.as_ref().filter(|r| r.id == id && r.status != Status::Transcribing)?;
        Some((now() - r.started_at_ms).max(0))
    }

    /// The title Hex has for the current recording.
    pub fn title(&self, id: &str) -> Option<String> {
        self.current.as_ref().filter(|r| r.id == id)?.title.clone()
    }

    /// The transcript of the current recording.
    pub fn transcript(&self, id: &str) -> Option<Transcript> {
        self.is_current(id).then(|| Transcript { lines: self.lines.clone(), ..Transcript::default() })
    }

    /// It is being recorded, or still on its way from Hex.
    pub fn is_busy(&self, id: &str) -> bool {
        self.is_open(id) || self.ended.as_deref() == Some(id)
    }

    /// Hex was asked to start for this draft shortly before the recording began or was noticed.
    fn just_tried(&self, draft: &str, started_at_ms: i64) -> bool {
        let tried = self.tried.as_ref().filter(|(id, _)| id == draft).map(|(_, at)| *at);
        // From before the app was last quit.
        let tried = tried.or_else(|| self.loose.iter().find(|l| l.id == draft)?.tried_at_ms);
        tried.is_some_and(|at| (started_at_ms - at).abs().min((now() - at).abs()) < live::RECENT_MS)
    }

    /// There will be no transcript, unless Hex finishes it later after all.
    pub fn has_failed(&self, id: &str) -> bool {
        self.failed.contains_key(id)
    }

    /// Words said now still reach the recording with this id.
    pub fn is_open(&self, id: &str) -> bool {
        self.is_current(id) || self.starting.as_deref() == Some(id)
    }
}

impl State {
    /// Starts a recording and opens its page, ready for notes. If there is one already, shows it.
    pub fn record(&mut self, tx: &mut Tx) {
        let folder = match self.manage.place {
            manage::Place::Folder(id) => Some(id),
            manage::Place::All => None,
        };
        let due = self.due().cloned();
        if self.record_next(due.as_ref(), folder, tx) {
            return;
        }
        if let Some(id) = self.record.current.as_ref().map(|r| r.id.clone()).or(self.record.starting.clone()) {
            return self.open_recording(id, tx);
        }
        if let Some(event) = due {
            return self.record_event(&event, tx);
        }
        let draft = live::draft_id();
        self.open_recording(draft.clone(), tx);
        self.start(draft, folder, None);
    }

    /// The event the button on the home page is about: the latest to begin around now, unless two do at once.
    fn due(&self) -> Option<&calendar::Event> {
        if self.open.is_some() || self.settings.is_some() || self.manage.place != manage::Place::All {
            return None;
        }
        let near = || self.today.list.iter().filter(|u| u.near).map(|u| &u.event);
        let event = near().max_by_key(|e| e.start_ms)?;
        (near().filter(|e| e.start_ms == event.start_ms).count() == 1).then_some(event)
    }

    /// Records right from an event: it has its title, and it gets assigned to it even if it starts at another time.
    pub fn record_event(&mut self, event: &calendar::Event, tx: &mut Tx) {
        self.record_event_on(event, true, tx);
    }

    /// `page`: goes to its page. Not if it begins by itself while the user is busy on another one.
    pub fn record_event_on(&mut self, event: &calendar::Event, page: bool, tx: &mut Tx) {
        if self.record_next(Some(event), None, tx) {
            return;
        }
        if !self.record.idle() {
            return self.record(tx);
        }
        // Maybe still with a recording that came to nothing.
        let waiting = self.notes_for(event).filter(|l| !self.record.is_busy(&l.id));
        let title = waiting.and_then(|l| l.title.clone()).unwrap_or_else(|| event.title.clone());
        let notes = waiting.map_or_else(|| live::event_notes(&event.id), |l| l.id.clone());
        if page {
            self.open_recording(notes.clone(), tx);
        }
        // The list of what is coming up leaves out some events one can still be reminded of.
        if let Some(open) = self.open.as_mut().filter(|o| o.id == notes && o.title.text.is_empty()) {
            open.title = TextEdit::new(event.title.clone());
        }
        self.save();
        self.start(notes.clone(), None, Some((event.id.clone(), title)));
        // Its series decides whether there is to be AI, and is not known anymore once the event is over.
        let (Some(back), event) = (&self.back, event.clone()) else { return };
        back.store.run(move |conn| {
            if let Err(e) = live::plan(conn, &notes, &event) {
                eprintln!("Cannot record the event of the notes: {e}");
            }
        });
    }

    /// The title on the page goes along to Hex. `event`: its id, and the title in case another page is open.
    pub fn start(&mut self, draft: String, folder: Option<i64>, event: Option<(String, String)>) {
        self.stop_listening();
        let (event, title) = event.unzip();
        let title = self.open.as_ref().filter(|o| o.id == draft).map(Open::title).or(title);
        let Some(back) = &self.back else { return };
        let (hex, app) = (back.hex.clone(), back.app.clone());
        let id = draft.clone();
        self.record.failed.remove(&draft);
        self.record.starting = Some(draft.clone());
        self.record.tried = Some((draft.clone(), now()));
        back.store.run(move |conn| {
            // Only costs the folder and the way back after a crash.
            if let Err(e) = live::begin(conn, &id, folder, event.as_deref()) {
                eprintln!("Cannot prepare notes: {e}");
            }
        });
        std::thread::spawn(move || {
            let result = hex.start(title.as_deref());
            app.update(move |s: &mut State, tx: &mut Tx| {
                // Hex reported the recording in the meantime, and the draft belongs to it already.
                if s.record.starting.as_ref() != Some(&draft) {
                    return;
                }
                s.record.starting = None;
                match result {
                    // Right away instead of with the next look at Hex, which then brings the exact time.
                    // The only recording that is certain to be the one for the notes of an event.
                    Ok(Some(id)) if !live::is_draft(&draft) => {
                        s.adopt(&draft, id.clone(), tx);
                        if !s.record.is_current(&id) {
                            let started_at_ms = now();
                            let r = Recording { id, title: None, started_at_ms, status: Status::Recording };
                            s.recorded(Event::Changed(r), tx);
                        }
                    }
                    Ok(Some(id)) => {
                        s.record.starting = Some(draft);
                        let started_at_ms = now();
                        let r = Recording { id, title: None, started_at_ms, status: Status::Recording };
                        s.recorded(Event::Changed(r), tx);
                    }
                    // If Hex reports a recording shortly, it takes the draft along.
                    Ok(None) => {
                        s.record.failed.insert(draft, "Hex has not confirmed the recording yet.".into());
                        s.call_failed();
                    }
                    Err(e) => {
                        s.call_failed();
                        s.record.hud.failed(&e);
                        tx.announce(e.clone(), rune::LiveRegion::Assertive);
                        s.record.failed.insert(draft, e);
                    }
                }
            });
        });
    }

    /// Stops the current recording, whatever page is open. There is only ever one.
    pub fn stop(&mut self, tx: &mut Tx) {
        let Some(id) = self.record.current.as_ref().map(|r| r.id.clone()) else { return };
        if self.record.stopping || self.record.elapsed(&id).is_none() {
            return;
        }
        self.save();
        // Without the cursor in the notes, the summary can take their place.
        if self.open.as_ref().is_some_and(|o| o.id == id) {
            tx.blur();
        }
        let Some(back) = &self.back else { return };
        let (hex, app) = (back.hex.clone(), back.app.clone());
        self.record.stopping = true;
        self.refresh_hud();
        std::thread::spawn(move || {
            let result = hex.stop(&id);
            app.update(move |s: &mut State, tx: &mut Tx| {
                if let (Err(e), true) = (result, s.record.is_current(&id)) {
                    s.record.stopping = false;
                    s.stop_failed();
                    s.record.hud.failed(&e);
                    s.failed(e, tx);
                }
            });
        });
    }

    pub fn open_recording(&mut self, id: String, tx: &mut Tx) {
        self.open(id, None, tx);
        tx.focus_when_shown(DOC, false);
    }

    /// The draft was written for the recording that now has an id. The page stays as it is, with cursor and undo.
    pub fn adopt(&mut self, draft: &str, id: String, tx: &mut Tx) {
        // The recording may have notes already, unless it has only just begun for this draft.
        let join = !live::is_draft(draft) || self.calls.passed_over.as_ref().is_some_and(|(notes, _)| notes == draft);
        self.has_recording(draft);
        if join {
            // Under the old id, as it was written before the recording.
            self.save();
            self.join_notes(draft, &id);
            self.adopted(draft, &id);
        }
        if let Some(open) = self.open.as_mut().filter(|o| o.id == draft) {
            open.id = id.clone();
        }
        if join {
            self.adopt_joined(draft, &id);
        } else {
            let (from, to) = (draft.to_owned(), id.clone());
            if let Some(back) = &self.back {
                back.store.run(move |conn| match live::assign(conn, &from, &to, false) {
                    Ok(_) => {}
                    // The text follows below; the draft at least stays among the notes without a recording.
                    Err(e) => eprintln!("Cannot assign notes: {e}"),
                });
            }
            self.move_unsaved(draft, &id);
        }
        self.record.failed.remove(draft);
        self.save();
        self.reload();
        if self.open.as_ref().is_some_and(|o| o.id == id) {
            self.load_transcript(tx);
        }
    }

    /// News from Hex.
    pub fn recorded(&mut self, event: Event, tx: &mut Tx) {
        match event {
            Event::Lines { id, from, lines } => {
                if !self.record.is_current(&id) {
                    return;
                }
                self.record.lines.truncate(from);
                self.record.lines.extend(lines);
                if self.open.as_ref().is_some_and(|o| o.id == id) {
                    self.load_transcript(tx);
                    // Nobody in this window caused it, so Rune would not show the motion otherwise.
                    tx.animated();
                }
            }
            Event::Heard { id, heard } => return self.record.hud.heard(id, heard),
            Event::Changed(r) if r.status.active() => {
                if self.record.current.as_ref().is_some_and(|c| c.id != r.id && c.started_at_ms > r.started_at_ms) {
                    return;
                }
                if !self.record.is_current(&r.id) {
                    (self.record.lines, self.record.stopping) = (Vec::new(), false);
                    let open = self.open.as_ref().map(|o| o.id.clone()).filter(|id| live::is_draft(id));
                    // Older notes are about something else, even if they are open right now.
                    let open = open.filter(|id| self.record.just_tried(id, r.started_at_ms));
                    let (id, started) = (r.id.clone(), r.started_at_ms);
                    // Notes for an event wait for the answer to `start`: this may be another recording.
                    let waiting = self.record.starting.take_if(|d| live::is_draft(d));
                    if let Some(draft) = waiting.or(open) {
                        self.adopt(&draft, id, tx);
                    } else if let Some(back) = &self.back {
                        back.store.run(move |conn| {
                            if let Err(e) = live::adopt_recent(conn, &id, started) {
                                eprintln!("Cannot assign notes: {e}");
                            }
                        });
                    }
                }
                self.record.failed.remove(&r.id);
                (self.record.ended, self.record.ready) = (None, None);
                self.record.current = Some(r);
                self.join_event(tx);
                self.reload();
            }
            Event::Changed(r) => {
                if self.record.is_current(&r.id) {
                    if !matches!(r.status, Status::Failed(_)) {
                        self.await_notes(&r);
                    }
                    self.save();
                    (self.record.current, self.record.stopping) = (None, false);
                    if let Some(open) = &mut self.open {
                        open.wrote = false;
                    }
                }
                match r.status {
                    Status::Failed(why) => _ = self.record.failed.insert(r.id, why),
                    _ => self.record.ended = Some(r.id),
                }
                self.reload();
            }
        }
        let recording = self.record.current.as_ref().is_some_and(|r| r.status != Status::Transcribing);
        if recording {
            self.stop_listening();
        }
        // Hex is certainly running now, whether the overlay is on or not.
        if recording && !self.record.in_menu && self.record.hud.problem.is_some() {
            self.sync_hex();
        }
        if recording != std::mem::replace(&mut self.record.in_menu, recording)
            && let Some(back) = &self.back
            && let Err(e) = back.app.set_menu(menu(recording))
        {
            eprintln!("Cannot update the menu: {e:?}");
        }
        self.record_waiting(false, tx);
        self.refresh_hud();
        self.sync_hotkey();
        self.record_tick(tx);
    }

    /// Keeps the shown time going. `true`: it has changed.
    pub fn record_tick(&mut self, tx: &mut Tx) -> bool {
        // Goes on once the window shows again (`on_visibility`).
        if !tx.window_visible() {
            return false;
        }
        let Some(ms) = self.record.current.as_ref().and_then(|r| self.record.elapsed(&r.id)) else { return false };
        tx.wake_after_key(CLOCK, Duration::from_millis(1000 - (ms % 1000) as u64));
        std::mem::replace(&mut self.record.shown, ms / 1000) != ms / 1000
    }

    fn discard_notes(&mut self, tx: &mut Tx) {
        let id = self.open.as_ref().map(|o| o.id.clone());
        self.delete(id.into_iter().collect(), tx);
    }
}

/// What Meety adds to the menu bar. It also works while the window is closed. Nothing begins behind the setup.
pub fn menu(recording: bool) -> [MenuItem<State>; 5] {
    let keys = |keys: &str| keys.parse().expect("valid shortcut");
    [
        MenuItem::new("Settings…", |s: &mut State, tx| {
            s.show_window();
            if s.setup.is_none() {
                s.open_settings(tx);
            }
        })
        .key_equivalent(keys("cmd+,")),
        MenuItem::new("New Meeting", |s: &mut State, tx| {
            s.show_window();
            if s.setup.is_none() {
                s.record(tx);
            }
        })
        .menu("File")
        .key_equivalent(keys("cmd+n")),
        MenuItem::new("New Notes Without Recording", |s: &mut State, tx| {
            s.show_window();
            if s.setup.is_none() {
                s.take_notes(tx);
            }
        })
        .menu("File")
        .key_equivalent(keys("cmd+alt+n")),
        MenuItem::new("Mark This Moment", |s: &mut State, tx| s.mark_moment(tx))
            .menu("File")
            .key_equivalent(keys("cmd+d"))
            .enabled(recording),
        // Without opening the window: often the next call is waiting.
        MenuItem::new("Stop Recording", |s: &mut State, tx| s.stop(tx))
            .menu("File")
            .key_equivalent(keys("cmd+shift+s"))
            .enabled(recording),
    ]
}

pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.is_command('n') && ev.mods.alt {
        s.take_notes(tx);
    } else if ev.is_command('n') && !ev.mods.shift {
        s.record(tx);
    } else if ev.is_command('s') && ev.mods.shift {
        s.stop(tx);
    } else {
        return false;
    }
    true
}

// Views

/// The sign for recording: an empty ring, filled red while it goes on, dashed while it waits.
#[derive(Clone, Copy, PartialEq)]
pub enum Ring {
    Off,
    On,
    Waiting,
}

pub fn ring(state: Ring, k: &Kit) -> El {
    let on = state == Ring::On;
    let color = if on { k.c.danger.fg } else { k.c.icon_muted };
    let ring = row().size(14.0, 14.0).radius(7.0).center().border(1.6, color).a11y_hidden();
    match state {
        Ring::Off => ring,
        Ring::On => ring.child(el().size(6.4, 6.4).radius(3.2).fill(color)),
        Ring::Waiting => ring.border_dash(2.6, 2.0),
    }
}

pub fn time(ms: i64, k: &Kit) -> El {
    text(clock(ms)).font(NUMBER).color(k.c.text_base)
}

fn chip(k: &Kit, content: Vec<El>) -> El {
    let chip = row().h(30.0).gap(8.0).px(12.0).radius(9.0).center_y().fill(k.c.layer_02).children(content);
    k.focus_ring(k.interactive(chip.role("button").focusable(true)), 2.0, 0.0)
}

/// The other half of the button on the home page: what else can begin here.
fn more(k: &Kit) -> El {
    const KEY: &str = "record-more";
    let arrow = icon(&glyphs::CHEVRON_DOWN, 12.0).color(k.c.icon_muted);
    let chip = chip(k, vec![arrow]).px(7.0).corners([3.0, 9.0, 9.0, 3.0]).key(KEY);
    chip.label("More ways to begin")
        .help("Notes without a recording")
        .on_press(|_: &mut State, tx: &mut Tx| manage::open_below(KEY, manage::MenuFor::Record, tx))
}

/// Always at the same place in the toolbar: what is being recorded, or the button to begin.
pub fn toolbar(s: &State, k: &Kit) -> Option<El> {
    let small = |label: &str| Button::new(label).variant(ButtonVariant::Neutral).control_size(ControlSize::Small);
    let page = s.open.as_ref().filter(|o| live::is_event(&o.id) && s.settings.is_none());
    // Whatever is said now is not the meeting of another day.
    let event = page.and_then(|o| Some(o.event.as_ref().filter(|u| u.day.is_none())?.event.clone()));
    let join = event.as_ref().and_then(|e| call::join_button(s, e, k));
    let beside = |el: El| row().gap(6.0).center_y().children(join).child(el);
    let here = |id: &str| s.settings.is_none() && s.open.as_ref().is_some_and(|o| o.id == id);
    // Hex is not done with the last one, which is no reason not to begin the next.
    let last = s.record.current.as_ref().filter(|r| s.record.is_finishing() && !here(&r.id));
    let transcribing = |r: &Recording| {
        let id = r.id.clone();
        let words = text("Transcribing…").font(k.ty.ui).color(k.c.text_muted);
        let chip = chip(k, vec![words]).key("recording").label("Show the last recording");
        chip.on_press(move |s: &mut State, tx: &mut Tx| s.open_recording(id.clone(), tx))
    };
    if let Some(last) = last.filter(|_| s.is_next(None)) {
        // Its page says so itself, see `status`. This is why.
        if s.settings.is_none() && s.open.as_ref().is_some_and(|o| s.is_next(Some(o))) {
            return Some(beside(transcribing(last)));
        }
        let words = text("Not recording yet").font(k.ty.ui_medium).color(k.c.text_base);
        let chip = chip(k, vec![ring(Ring::Waiting, k), words])
            .key("next")
            .label("Not recording yet. Show the next recording");
        let chip = chip.help("Starts when Hex is done with the last recording");
        return Some(beside(chip.on_press(|s: &mut State, tx: &mut Tx| _ = s.record_next(None, None, tx))));
    }
    let Some(r) = s.record.current.as_ref().filter(|_| last.is_none()) else {
        let last = last.map(transcribing);
        // On a page of its own it would only distract; ⌘N works there as well.
        let home = s.open.is_none() && s.settings.is_none();
        // Notes nobody records yet. After an error, "Try again" is above them.
        let quiet = |o: &&Open| live::is_draft(&o.id) && !s.record.is_busy(&o.id) && !s.record.has_failed(&o.id);
        let notes = s.open.as_ref().filter(|_| s.settings.is_none() && last.is_none()).filter(quiet);
        let notes = notes.map(|o| o.id.clone());
        let starting = s.record.starting.is_some();
        let call = event.as_ref().is_some_and(|e| calendar::join_link(e).is_some());
        let begin = ((home || event.is_some() || notes.is_some()) && s.back.is_some()).then(|| {
            let due = s.due().filter(|_| !starting && home);
            let label = match due {
                // The event itself has "Join & record" then.
                Some(event) if calendar::join_link(event).is_none() => format!("Record {}", event.title),
                _ if starting => "Starting…".into(),
                _ => if call { "Join & record" } else { "Record" }.into(),
            };
            let label = text(label).font(k.ty.ui_medium).color(k.c.text_base).truncate().shrink();
            let chip = chip(k, vec![ring(if starting { Ring::Waiting } else { Ring::Off }, k), label])
                .max_w(240.0)
                .key("record");
            if home {
                let chip = match due {
                    Some(event) => {
                        chip.label(format!("Record “{}”", event.title)).help("Record this meeting  ⌘N").max_w(214.0)
                    }
                    None => chip.help("Record a meeting and take notes  ⌘N"),
                };
                let chip = chip.on_press(|s: &mut State, tx: &mut Tx| s.record(tx));
                return row().gap(1.0).center_y().child(chip.corners([9.0, 3.0, 3.0, 9.0])).child(more(k));
            }
            match event {
                Some(event) if call => beside(
                    chip.help("Open the call in your browser and record it")
                        .on_press(move |s: &mut State, tx: &mut Tx| s.join_and_record(&event, tx)),
                ),
                Some(event) => chip
                    .help("Record this meeting")
                    .on_press(move |s: &mut State, tx: &mut Tx| s.record_event(&event, tx)),
                None => match notes {
                    Some(id) => {
                        chip.help("Record along with these notes").on_press(move |s: &mut State, _: &mut Tx| {
                            s.save();
                            s.start(id.clone(), None, None);
                        })
                    }
                    // Elsewhere there is nothing to record along with.
                    None => chip,
                },
            }
        });
        return match (last, begin) {
            (Some(last), begin) => Some(row().gap(6.0).center_y().child(last).children(begin)),
            (None, begin) => begin,
        };
    };
    let here = here(&r.id);
    let state = match s.record.elapsed(&r.id) {
        Some(ms) => vec![ring(Ring::On, k), time(ms, k).mt(2.0)],
        None => vec![text("Transcribing…").font(k.ty.ui).color(k.c.text_muted)],
    };
    if !here {
        let line = chip(k, state).key("recording").label("Show the recording").help("Show the recording  ⌘N");
        return Some(beside(line.on_press(|s: &mut State, tx: &mut Tx| s.record(tx))));
    }
    let line = row().gap(7.0).px(10.0).center_y().key("recording").children(state);
    let stop = s.record.elapsed(&r.id).map(|_| {
        let label = if s.record.stopping { "Stopping…" } else { "Stop" };
        small(label)
            .on_press(|s: &mut State, tx: &mut Tx| s.stop(tx))
            .build(k)
            .key("stop-recording")
            .help("Stop the recording  ⇧⌘S")
    });
    Some(row().center_y().gap(2.0).child(line).children(stop))
}

/// The line below the title while there is no meeting.
pub fn meta(s: &State, open: &Open, k: &Kit) -> El {
    let loose = s.record.loose.iter().find(|l| l.id == open.id);
    let label = match (s.record.is_open(&open.id), loose) {
        (true, _) => "Recording".into(),
        (false, Some(l)) if !live::is_draft(&open.id) || s.record.failed.contains_key(&open.id) => {
            format!("Notes, {}, {}", l.day, l.time)
        }
        _ => "Notes".to_owned(),
    };
    let label = text(label).font(k.ty.ui).color(k.c.text_muted);
    let line = row().key("meta").w_full().pt(7.0).pb(2.0).gap(14.0).center_y();
    line.child(label).children(gate::sign_of(s, &open.id, k))
}

/// What is above the notes while there is no meeting.
pub fn status(s: &State, open: &Open, k: &Kit) -> Option<El> {
    let busy = |label: &str| {
        let spinner = Spinner::new().size(14.0).color(k.c.text_muted).build(k);
        Some(detail::notice(spinner, detail::sentence(label, k), None))
    };
    let r = &s.record;
    if r.starting.as_deref() == Some(&open.id) {
        return busy("Starting the recording in Hex…");
    }
    if s.is_next(Some(open)) {
        let words = "Not recording yet. It starts when Hex is done with the last recording.";
        let button = Button::new("Don’t record").variant(ButtonVariant::Neutral).control_size(ControlSize::Regular);
        let button = button.on_press(|s: &mut State, _: &mut Tx| s.drop_waiting()).build(k).key("drop-next");
        let sign = ring(Ring::Waiting, k);
        return Some(detail::notice(sign, detail::sentence(words, k).grow(1.0).min_w(0.0), Some(button)));
    }
    if r.elapsed(&open.id).is_some() {
        return None;
    }
    if r.is_current(&open.id) {
        return busy("Hex is transcribing the recording. Your notes stay here.");
    }
    if r.ended.as_deref() == Some(&open.id) {
        return busy("The recording is on its way into Meety. Your notes stay here.");
    }
    // Nobody wanted a recording, or not anymore.
    if (live::is_event(&open.id) || live::is_draft(&open.id)) && !r.failed.contains_key(&open.id) {
        return None;
    }
    let button = |label: &str, key: &str| {
        Button::new(label)
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .build(k)
            .key(key.to_owned())
    };
    let tried = r.tried.as_ref().is_some_and(|(id, _)| *id == open.id);
    let draft = tried || live::is_draft(&open.id) || live::is_event(&open.id);
    let again = (draft && r.current.is_none() && r.starting.is_none()).then(|| {
        let id = open.id.clone();
        button("Try again", "record-again").on_press(move |s: &mut State, _: &mut Tx| {
            s.save();
            s.start(id.clone(), None, None);
        })
    });
    let delete = (!open.is_blank())
        .then(|| button("Delete notes", "delete-notes").on_press(|s: &mut State, tx: &mut Tx| s.discard_notes(tx)));
    let why = r.failed.get(&open.id).cloned();
    let title = if draft { "The recording has not started" } else { "There is no transcript for these notes" };
    let callout = Callout::warning().title(title).description(why.unwrap_or_else(|| {
        let later = if draft { "" } else { " If Hex finishes the recording later, they join it on their own." };
        format!("Your notes are kept.{later}")
    }));
    let buttons = row().gap(8.0).children(again).children(delete);
    Some(col().w_full().gap(10.0).pb(16.0).items_start().child(callout.build(k)).child(buttons))
}

/// Notes without a meeting, in the list of meetings.
pub fn loose_row(l: &Loose, chosen: bool, axis: Axis, k: &Kit) -> El {
    let (id, of) = (l.id.clone(), l.id.clone());
    let facts = text("Only notes, no recording").font(FACTS).color(k.c.text_muted).truncate();
    list_row(&l.time, loose_title(l), Some(facts), None, chosen, axis, k)
        .on_press(move |s: &mut State, tx: &mut Tx| s.open(id.clone(), None, tx))
        .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| {
            tx.instant();
            s.manage.menu = Some((MenuFor::Meetings(vec![of.clone()]), at.x, at.y));
        })
}

/// The user's title, otherwise the first line.
pub fn loose_title(l: &Loose) -> String {
    let first = || {
        let text = moment::own_words(&crate::summary::plain(&l.html));
        text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("Notes").chars().take(80).collect()
    };
    let event = || l.event.as_ref().map(|e| e.title.clone());
    l.title.clone().or_else(event).filter(|t| !t.is_empty()).unwrap_or_else(first)
}

/// The title a page starts with before there is a meeting.
pub fn title(s: &State, id: &str) -> TextEdit {
    let own = s.record.loose.iter().find(|l| l.id == id);
    let own = own.and_then(|l| l.title.clone().or_else(|| Some(l.event.as_ref()?.title.clone())));
    let own = own.or_else(|| Some(s.event_of(id)?.event.title.clone()));
    let unsaved = s.unsaved.value(&Place::Title(id.to_owned())).cloned().flatten();
    TextEdit::new(unsaved.or(own).or(s.record.title(id)).unwrap_or_default())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::db::{self, Segment};
    use crate::ui::tests::{opened, wait};
    use crate::{calendar::Access, filing};
    use rune::{Key, Mods, Runtime};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    /// A stand-in for the `hex` CLI that notes its arguments.
    pub fn cli(dir: &Path, reply: &str) {
        let script = format!("#!/bin/sh\necho \"$@\" >> \"$(dirname \"$0\")/args\"\necho '{reply}'\n");
        // Never in place: a script being written can’t be run.
        fs::write(dir.join("new"), script).unwrap();
        fs::set_permissions(dir.join("new"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(dir.join("new"), dir.join("hex-cli")).unwrap();
        fs::create_dir_all(dir.join("hex")).unwrap();
    }

    fn cmd(rt: &mut Runtime<State>, c: char, shift: bool) {
        rt.key(KeyEvent { key: Key::Command(c), mods: Mods { cmd: true, shift, ..Default::default() } });
        rt.frame(1.0 / 60.0);
    }

    fn write(rt: &mut Runtime<State>, text: &str) {
        rt.key(KeyEvent { key: Key::Text(text.into()), mods: Mods::default() });
        rt.frame(1.0 / 60.0);
    }

    fn news(rt: &mut Runtime<State>, id: &str, status: Status) {
        let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64 - 760_000;
        let r = Recording { id: id.into(), title: None, started_at_ms: started, status };
        rt.update(|s, tx| s.recorded(Event::Changed(r), tx));
        rt.frame(1.0 / 60.0);
    }

    fn said(rt: &mut Runtime<State>, from: i64, count: i64) {
        let line = |seq| Segment {
            seq,
            key: db::OTHERS.into(),
            speaker: "Others".into(),
            start_ms: seq * 5000,
            text: format!("Satz {seq}"),
        };
        let lines = (from..from + count).map(line).collect();
        rt.update(|s, tx| s.recorded(Event::Lines { id: "r1".into(), from: from as usize, lines }, tx));
        rt.frame(1.0 / 60.0);
    }

    fn page(s: &State) -> (&str, &str, bool) {
        s.open.as_ref().map_or(("", "", false), |o| (&o.id, &o.doc.text, o.notes))
    }

    fn import(rt: &mut Runtime<State>, dir: &Path, text: &str) {
        let mut conn = db::open(dir).unwrap();
        let mut m = db::tests::meeting("r1", 1_767_270_000_000);
        m.segments[0].text = text.into();
        db::save(&mut conn, &m).unwrap();
        let library = filing::library(&conn).unwrap();
        rt.update(|s, tx| s.imported(Some(library), Access::Denied, true, vec![], tx));
    }

    #[test]
    fn notes_accompany_the_recording_and_turn_into_its_summary() {
        let (mut rt, dir, say) = opened("aufnahme", "Text");
        cli(&dir, r#"{"status":"done","changed":true,"id":"r1"}"#);
        let folder = filing::create_folder(&db::open(&dir).unwrap(), "Kiesel").unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.folder(Some(folder)).is_some());
        rt.update(|s, tx| s.go(manage::Place::Folder(folder), tx));
        cmd(&mut rt, 'n', false);
        assert!(live::is_draft(page(&rt.state).0));
        // Right away, before Hex has answered.
        write(&mut rt, "Preis 42");
        wait(&mut rt, |s| page(s).0 == "r1");
        news(&mut rt, "r1", Status::Recording);
        rt.update(|s, tx| s.delete(vec!["r1".into()], tx));
        assert_eq!(page(&rt.state).0, "r1", "a recording has to stop first");
        for i in 0..5 {
            write(&mut rt, "!");
            said(&mut rt, i * 2, 2);
        }
        assert_eq!(page(&rt.state), ("r1", "Preis 42!!!!!", true), "the cursor stays while lines arrive");
        // A line that moves up changes nothing either.
        said(&mut rt, 3, 9);
        write(&mut rt, "?");
        assert_eq!(page(&rt.state).1, "Preis 42!!!!!?");

        // ⌘J asks about what was said so far.
        cmd(&mut rt, 'j', false);
        write(&mut rt, "Wie viel?");
        rt.key(KeyEvent { key: Key::Enter, mods: Mods::default() });
        wait(&mut rt, |_| {
            let conn = db::open(&dir).unwrap();
            let sql = "SELECT count(*) FROM turns WHERE answer IS NOT NULL AND as_of_ms BETWEEN 760000 AND 800000";
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() == 1
        });
        // The database has it a moment before the interface does.
        for _ in 0..200 {
            rt.frame(1.0 / 60.0);
            if rt.find("as-of").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(rt.find("as-of").is_some());

        cmd(&mut rt, 's', true);
        wait(&mut rt, |_| fs::read_to_string(dir.join("args")).unwrap().contains("stop"));
        assert_eq!(
            fs::read_to_string(dir.join("args")).unwrap(),
            "meetings record --json\nmeetings stop --json --id=r1\n"
        );
        news(&mut rt, "r1", Status::Transcribing);
        news(&mut rt, "r1", Status::Finished);
        assert_eq!(page(&rt.state).1, "Preis 42!!!!!?");
        import(&mut rt, &dir, &"Das Angebot liegt bei 42 Euro. ".repeat(12));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.summary.is_some()));
        assert_eq!(page(&rt.state), ("r1", "Preis 42!!!!!?", true), "until there is a summary");
        // A list read right before the import may still be on its way.
        wait(&mut rt, |s| s.meetings[0].folder == Some(folder));
        rt.update(|s, _| {
            s.back.as_ref().unwrap().wanted.send(crate::jobs::Wanted { id: "r1".into(), confirmed: false }).unwrap()
        });
        say.send("TITLE: Angebot\n\n- {{N1}}\n  - Von der KI ⟦1⟧").unwrap();
        wait(&mut rt, |s| page(s).1.contains("Von der KI"));
        let (_, text, notes) = page(&rt.state);
        assert!(!notes && text.starts_with("Preis 42!!!!!?"), "{text}");

        // The notes stay within reach, can be changed and count for the next version.
        cmd(&mut rt, 'm', true);
        wait(&mut rt, |s| page(s) == ("r1", "Preis 42!!!!!?", true));
        rt.update(|_, tx| tx.focus(DOC, false));
        rt.frame(1.0 / 60.0);
        write(&mut rt, "Neu ");
        rt.update(|s, _| s.save());
        wait(&mut rt, |_| {
            let notes = live::notes(&db::open(&dir).unwrap(), "r1").unwrap().unwrap();
            notes.changed && notes.html.contains("Neu") && notes.original.is_some()
        });
        for _ in 0..20 {
            rt.frame(1.0 / 60.0);
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(rt.find("again-with-notes").is_some());
        cmd(&mut rt, 'm', true);
        wait(&mut rt, |s| !page(s).2 && page(s).1.contains("Von der KI"));
    }

    #[test]
    fn the_menu_records_and_stops_from_any_page() {
        let (mut rt, dir, _say) = opened("aufnahme-menue", "Text");
        cli(&dir, r#"{"status":"done","changed":true,"id":"r1"}"#);
        let press = |rt: &mut Runtime<State>, title: &str| {
            let item = menu(true).into_iter().find(|i| i.title() == title).unwrap();
            rt.update(|s, tx| assert!(item.invoke(s, tx)));
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, "New Meeting");
        wait(&mut rt, |s| page(s).0 == "r1");
        news(&mut rt, "r1", Status::Recording);
        assert!(rt.state.record.in_menu);
        rt.update(|s, tx| s.open("m2".into(), None, tx));
        press(&mut rt, "Stop Recording");
        wait(&mut rt, |_| fs::read_to_string(dir.join("args")).unwrap().contains("stop"));
        assert_eq!(page(&rt.state).0, "m2");
        news(&mut rt, "r1", Status::Transcribing);
        assert!(!rt.state.record.in_menu);
    }

    #[test]
    fn old_notes_do_not_join_another_recording() {
        let (mut rt, dir, _say) = opened("alter-entwurf", "Text");
        let conn = db::open(&dir).unwrap();
        // A start that failed last week, with notes about client A.
        let a = filing::create_folder(&conn, "Kunde A").unwrap();
        live::begin(&conn, "draft-1", Some(a), None).unwrap();
        live::save_notes(&conn, "draft-1", "<p>Kunde A: Budget 42</p>").unwrap();
        db::rename_meeting(&mut db::open(&dir).unwrap(), "draft-1", "Kunde A").unwrap();
        conn.execute(
            "UPDATE notes SET created_at_ms = created_at_ms - 604800000, tried_at_ms = tried_at_ms - 604800000",
            [],
        )
        .unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.record.loose.len() == 1);
        // Read again, while Hex begins to record a call with client B by itself.
        rt.update(|s, tx| s.open("draft-1".into(), None, tx));
        rt.frame(1.0 / 60.0);
        news(&mut rt, "r1", Status::Recording);
        assert_eq!(page(&rt.state).0, "draft-1");
        news(&mut rt, "r1", Status::Finished);
        import(&mut rt, &dir, "Text");
        rt.state.back.as_ref().unwrap().store.flush();
        let b = db::meetings(&conn).unwrap().into_iter().find(|m| m.id == "r1").unwrap();
        assert_eq!((b.title.as_str(), b.folder), ("Meeting — 10:01", None));
        assert_eq!(live::notes(&conn, "r1").unwrap(), None);
        assert_eq!(live::notes(&conn, "draft-1").unwrap().unwrap().html, "<p>Kunde A: Budget 42</p>");
    }

    #[test]
    fn old_notes_join_the_recording_started_for_them() {
        let (mut rt, dir, _say) = opened("vorbereitet", "Text");
        cli(&dir, r#"{"status":"error","code":"not-running"}"#);
        let conn = db::open(&dir).unwrap();
        live::begin(&conn, "draft-1", None, Some("e1")).unwrap();
        live::save_notes(&conn, "draft-1", "<p>Vorbereitet</p>").unwrap();
        conn.execute("UPDATE notes SET created_at_ms = created_at_ms - 604800000", []).unwrap();
        rt.update(|s, tx| s.open("draft-1".into(), None, tx));
        wait(&mut rt, |s| page(s).1 == "Vorbereitet");
        // Whether or not Hex managed to start by itself.
        rt.update(|s, _| s.start("draft-1".into(), None, Some(("e1".into(), "Beet".into()))));
        wait(&mut rt, |s| !s.record.failed.is_empty());
        news(&mut rt, "r1", Status::Recording);
        assert_eq!(page(&rt.state), ("r1", "Vorbereitet", true));
        rt.state.back.as_ref().unwrap().store.flush();
        let event: Option<String> =
            conn.query_row("SELECT event_id FROM notes WHERE id = 'r1'", [], |r| r.get(0)).unwrap();
        assert_eq!(event.as_deref(), Some("e1"));
    }

    #[test]
    fn the_meeting_recorded_last_can_be_deleted() {
        let (mut rt, dir, _say) = opened("zuletzt", "Text");
        news(&mut rt, "r1", Status::Recording);
        news(&mut rt, "r1", Status::Finished);
        assert!(rt.state.record.is_busy("r1"), "on its way");
        import(&mut rt, &dir, "Text");
        assert!(!rt.state.record.is_busy("r1"));
        rt.update(|s, tx| s.delete(vec!["r1".into()], tx));
        rt.state.back.as_ref().unwrap().store.flush();
        assert!(!db::meetings(&db::open(&dir).unwrap()).unwrap().iter().any(|m| m.id == "r1"));
    }

    #[test]
    fn notes_without_a_meeting_stay_within_reach() {
        let (mut rt, dir, _say) = opened("lose", "Text");
        cli(&dir, r#"{"status":"error","code":"not-running"}"#);
        cmd(&mut rt, 'n', false);
        write(&mut rt, "Wichtig");
        wait(&mut rt, |s| !s.record.failed.is_empty());
        assert!(rt.find("record-again").is_some());
        assert_eq!(page(&rt.state).1, "Wichtig");
        // The user starts it in Hex; the open notes belong to it.
        news(&mut rt, "r1", Status::Recording);
        assert_eq!(page(&rt.state).0, "r1");
        rt.update(|s, tx| s.back(tx));
        assert!(rt.find("recording").is_some(), "in view everywhere");
        news(&mut rt, "r1", Status::Failed("Hex discarded this recording.".into()));
        wait(&mut rt, |s| s.record.loose.iter().map(|l| &l.id[..]).eq(["r1"]));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("notes/r1").is_some(), "in the list");
        // Like any other row, only that notes can’t be filed.
        let key = |rt: &mut Runtime<State>, key, shift| {
            rt.key(KeyEvent { key, mods: Mods { shift, ..Default::default() } });
            rt.frame(1.0 / 60.0);
        };
        let at = rt.state.position("r1").unwrap();
        (0..=at).for_each(|_| key(&mut rt, Key::Down, false));
        assert_eq!(rt.state.chosen_id().as_deref(), Some("r1"));
        key(&mut rt, Key::Enter, false);
        wait(&mut rt, |s| page(s) == ("r1", "Wichtig", true));
        rt.update(|s, tx| s.back(tx));
        rt.key(KeyEvent { key: Key::Backspace, mods: Mods { cmd: true, ..Default::default() } });
        wait(&mut rt, |s| s.record.loose.is_empty());
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| s.record.loose.len() == 1);

        rt.update(|s, tx| s.open("r1".into(), None, tx));
        wait(&mut rt, |s| page(s) == ("r1", "Wichtig", true));
        rt.update(|s, tx| s.discard_notes(tx));
        wait(&mut rt, |s| s.record.loose.is_empty());
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| s.record.loose.len() == 1);

        // Too short for a summary: the notes are what there is.
        import(&mut rt, &dir, "Ja.");
        wait(&mut rt, |s| s.record.loose.is_empty());
        rt.update(|s, tx| s.open("r1".into(), None, tx));
        wait(&mut rt, |s| page(s) == ("r1", "Wichtig", true) && s.open.as_ref().unwrap().summary.is_some());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("status").is_some(), "says why");
    }

    #[test]
    fn notes_move_on_to_yesterday_at_midnight() {
        let (mut rt, dir, _say) = opened("mitternacht", "Text");
        let conn = db::open(&dir).unwrap();
        live::save_notes(&conn, "draft-1", "<p>spät</p>").unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.record.loose.first().is_some_and(|l| l.day == "Today"));
        let yesterday = "unixepoch('now', 'localtime', 'start of day', '-1 minute', 'utc') * 1000";
        conn.execute(&format!("UPDATE notes SET created_at_ms = {yesterday}"), []).unwrap();
        // What the import reports when the date changes, although no meeting has.
        let library = filing::library(&conn).unwrap();
        rt.update(|s, tx| s.imported(Some(library), Access::Denied, false, vec![], tx));
        wait(&mut rt, |s| s.record.loose[0].day == "Yesterday");
    }

    #[test]
    fn a_draft_finds_its_recording_after_a_restart() {
        let (mut rt, dir, _say) = opened("neustart", "Text");
        let conn = db::open(&dir).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
        let draft = live::draft_id();
        live::begin(&conn, &draft, None, None).unwrap();
        live::save_notes(&conn, &draft, "<p>vor dem Absturz</p>").unwrap();
        // Written at the same time, but Hex was not asked for these.
        live::save_notes(&conn, "draft-9", "<p>etwas anderes</p>").unwrap();
        let r =
            Recording { id: "r1".into(), title: Some("Beet".into()), started_at_ms: now, status: Status::Recording };
        rt.update(|s, tx| s.recorded(Event::Changed(r), tx));
        rt.frame(1.0 / 60.0);
        cmd(&mut rt, 'n', false);
        wait(&mut rt, |s| page(s) == ("r1", "vor dem Absturz", true));
        assert!(!dir.join("args").exists(), "shows the running one instead of starting another");
    }
}
