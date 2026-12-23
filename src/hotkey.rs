//! A shortcut that marks a moment from any app. Off until the user picks one, and Meety only takes it away from the
//! other apps while Hex records. A plain hot key of macOS, which needs no permission.

use std::rc::Rc;

use rune::{El, Shortcut, ShortcutError, ShortcutId, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Kit, ShortcutRecorder, ShortcutRecorderState, shortcut_error_message,
};

use crate::live::Status;
use crate::ui::{BODY, State, card};
use crate::unsaved::Place;

pub const KEY: &str = "mark_hotkey";

#[derive(Default)]
pub struct Hotkey {
    recorder: ShortcutRecorderState,
    chosen: Option<Shortcut>,
    /// What this recording has tried to register, and whether that worked.
    tried: Option<(Shortcut, Option<ShortcutId>)>,
    /// It could not be registered for this recording.
    problem: Option<String>,
    /// What Hex dictates with, in its own words.
    pub dictation: Option<String>,
}

impl Hotkey {
    pub fn new(saved: Option<&str>) -> Self {
        let chosen: Option<Shortcut> = saved.and_then(|s| s.parse().ok());
        Self { recorder: ShortcutRecorderState::new(chosen.clone()), chosen, ..Self::default() }
    }
}

#[cfg(not(test))]
fn register(s: &State, chord: &Shortcut) -> Result<ShortcutId, ShortcutError> {
    let app = &s.back.as_ref().ok_or(ShortcutError::NotRunning)?.app;
    // Runs before anything is read or written, so the mark has the time of the key press.
    app.register_shortcut(chord.clone(), |s: &mut State, tx| s.mark_moment(tx))
}

#[cfg(not(test))]
fn unregister(s: &State, id: ShortcutId) {
    if let Some(back) = &s.back
        && let Err(e) = back.app.unregister_shortcut(id)
    {
        eprintln!("Cannot give the shortcut back: {e}");
    }
}

/// Tests never get to the real ones.
#[cfg(test)]
use tests::{register, unregister};

/// Whether Hex may take this for its own shortcut. One of modifiers alone counts as soon as they are held.
fn dictates(chord: &Shortcut, hex: &str) -> bool {
    // A global hot key does not tell the sides apart.
    let hex = hex.replace("left-", "").replace("right-", "");
    let all = chord.to_string();
    let part_of = |other: Shortcut| other.to_string().split('+').all(|key| all.split('+').any(|k| k == key));
    let key = all.rsplit('+').next().unwrap_or_default();
    hex.parse().is_ok_and(|other: Shortcut| other == *chord) || format!("{hex}+{key}").parse().is_ok_and(part_of)
}

fn refusal(e: &ShortcutError, chord: Option<&Shortcut>, owner: Option<&str>) -> String {
    match chord {
        Some(chord) if *e == ShortcutError::Conflict => {
            format!("{} already belongs to {}.", chord.keycaps().concat(), owner.unwrap_or("another app"))
        }
        _ => shortcut_error_message(e, chord),
    }
}

impl State {
    fn hotkey_owner(&self, chord: &Shortcut) -> Option<String> {
        self.back.as_ref()?.app.shortcut_owner(chord)
    }

    /// Takes the shortcut when a recording begins and gives it back when that is over.
    pub fn sync_hotkey(&mut self) {
        let recording = self.record.current.as_ref().is_some_and(|r| r.status == Status::Recording);
        let wanted = self.record.hotkey.chosen.clone().filter(|_| recording);
        if wanted.as_ref() == self.record.hotkey.tried.as_ref().map(|(chord, _)| chord) {
            return;
        }
        if let Some((_, Some(id))) = self.record.hotkey.tried.take() {
            unregister(self, id);
        }
        self.record.hotkey.problem = None;
        let Some(chord) = wanted else { return };
        let done = register(self, &chord);
        if let Err(e) = &done {
            let why = refusal(e, Some(&chord), self.hotkey_owner(&chord).as_deref());
            let problem = format!("{why} It marks nothing in this recording.");
            self.record.hud.failed(&problem);
            self.record.hotkey.problem = Some(problem);
        }
        self.record.hotkey.tried = Some((chord, done.ok()));
    }

    fn choose_hotkey(&mut self, chord: Option<&Shortcut>) -> Result<(), ShortcutError> {
        if let Some(chord) = chord {
            // Only to hear now, and not in the next call, that it is taken.
            let id = register(self, chord)?;
            unregister(self, id);
        }
        self.record.hotkey.chosen = chord.cloned();
        self.keep(Place::Setting(KEY), chord.map(Shortcut::to_string));
        self.sync_hotkey();
        Ok(())
    }
}

/// The part of the settings page.
pub fn setting(s: &State, k: &Rc<Kit>) -> El {
    let hotkey = &s.record.hotkey;
    let muted = |s: &str| text(s.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap();
    let about = "Marks a moment while another app is in front, such as the browser with your call. Meety stays in the \
                 background, and outside a recording the shortcut belongs to your other apps.";
    let owner = hotkey.recorder.refused().and_then(|chord| s.hotkey_owner(chord));
    let recorder =
        ShortcutRecorder::new("mark-hotkey", &hotkey.recorder, |s: &mut State| &mut s.record.hotkey.recorder)
            .label("Mark this moment from any app")
            .width(180.0)
            .on_change(|s, chord, _| s.choose_hotkey(chord))
            .error_message(move |e, chord| refusal(e, chord, owner.as_deref()))
            .build(k);
    let off = hotkey.chosen.is_some().then(|| {
        Button::new("Turn off")
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(|s: &mut State, _: &mut Tx| {
                if s.choose_hotkey(None).is_ok() {
                    s.record.hotkey.recorder = ShortcutRecorderState::default();
                }
            })
            .build(k)
            .key("mark-hotkey-off")
            .label("Turn off the shortcut for marking a moment")
    });
    let state = text(if hotkey.chosen.is_some() { "On" } else { "Off" }).font(BODY).color(k.c.text_base);
    let hex = hotkey.dictation.as_deref().filter(|hex| hotkey.chosen.as_ref().is_some_and(|c| dictates(c, hex)));
    let hex = hex.map(|hex| format!("Hex dictates with “{hex}”, so it may react to this shortcut as well."));
    let unseen = hotkey.chosen.is_some() && s.record.hud.is_off();
    let unseen = unseen.then(|| "The recording overlay is off, so nothing confirms the mark.".to_owned());
    let notes = [hotkey.problem.clone(), hex, unseen].into_iter().flatten().map(|note| muted(&note));
    let words = col().grow(1.0).min_w(0.0).child(state).children(notes);
    let line = row().w_full().px(14.0).py(10.0).gap(12.0).center_y().child(words).child(recorder).children(off);
    col().w_full().child(muted(about)).child(card(k).child(line))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use rune::Runtime;

    use super::*;
    use crate::db;
    use crate::live::{Event, Recording};
    use crate::record::now;
    use crate::ui::tests::{opened, wait};

    thread_local! {
        /// Registered by Meety, and taken by other apps.
        static KEYS: RefCell<(Vec<String>, Vec<String>)> = RefCell::default();
    }

    pub fn register(_: &State, chord: &Shortcut) -> Result<ShortcutId, ShortcutError> {
        KEYS.with_borrow_mut(|(held, taken)| {
            if taken.contains(&chord.to_string()) || held.contains(&chord.to_string()) {
                return Err(ShortcutError::Conflict);
            }
            held.push(chord.to_string());
            Ok(ShortcutId(held.len() as u32))
        })
    }

    pub fn unregister(_: &State, id: ShortcutId) {
        KEYS.with_borrow_mut(|(held, _)| held.remove(id.0 as usize - 1));
    }

    fn held() -> Vec<String> {
        KEYS.with_borrow(|k| k.0.clone())
    }

    fn take(chord: &str) {
        KEYS.with_borrow_mut(|k| k.1 = vec![chord.to_owned()]);
    }

    fn news(rt: &mut Runtime<State>, id: &str, status: Status) {
        let r = Recording { id: id.into(), title: None, started_at_ms: now() - 60_000, status };
        rt.update(|s, tx| s.recorded(Event::Changed(r), tx));
    }

    #[test]
    fn belongs_to_the_other_apps_unless_hex_records() {
        let (mut rt, dir, _ai) = opened("hotkey", "Beet");
        let chord = |s: &str| s.parse::<Shortcut>().unwrap();
        news(&mut rt, "7-1", Status::Recording);
        assert!(held().is_empty(), "off until the user picks one");
        news(&mut rt, "7-1", Status::Finished);

        rt.state.choose_hotkey(Some(&chord("ctrl+cmd+m"))).unwrap();
        assert!(held().is_empty(), "nothing is recorded");
        news(&mut rt, "7-2", Status::Starting);
        assert!(held().is_empty(), "not yet");
        news(&mut rt, "7-2", Status::Recording);
        news(&mut rt, "7-2", Status::Recording);
        assert_eq!(held(), ["ctrl+super+m"]);

        // Another one while recording: the old one stays if the new one is taken.
        take("ctrl+super+j");
        let refused = rt.state.choose_hotkey(Some(&chord("ctrl+cmd+j")));
        assert_eq!((refused, held()), (Err(ShortcutError::Conflict), vec!["ctrl+super+m".into()]));
        rt.state.choose_hotkey(Some(&chord("f13"))).unwrap();
        assert_eq!(held(), ["f13"]);
        news(&mut rt, "7-2", Status::Transcribing);
        assert!(held().is_empty(), "given back");
        wait(&mut rt, |s| s.unsaved.value(&Place::Setting(KEY)).is_none());
        let saved = db::setting(&db::open(&dir).unwrap(), KEY).unwrap();
        assert_eq!(Hotkey::new(saved.as_deref()).chosen, Some(chord("f13")));

        // Taken by another app in the meantime: said once, tried again with the next recording.
        take("f13");
        news(&mut rt, "7-3", Status::Recording);
        assert_eq!(
            rt.state.record.hotkey.problem.as_deref(),
            Some("F13 already belongs to another app. It marks nothing in this recording.")
        );
        take("");
        news(&mut rt, "7-3", Status::Recording);
        assert!(held().is_empty());
        news(&mut rt, "7-3", Status::Finished);
        news(&mut rt, "7-4", Status::Recording);
        assert_eq!((held(), &rt.state.record.hotkey.problem), (vec!["f13".into()], &None));
        rt.state.choose_hotkey(None).unwrap();
        assert!(held().is_empty(), "turned off while recording");
    }

    #[test]
    fn warns_of_what_hex_dictates_with() {
        let warns = |chord: &str, hex| dictates(&chord.parse().unwrap(), hex);
        assert!(warns("ctrl+space", "control+space"));
        assert!(warns("alt+m", "option") && warns("alt+cmd+m", "right-option"), "held first");
        assert!(warns("ctrl+alt+m", "control+option"));
        assert!(!warns("ctrl+m", "control+option") && !warns("ctrl+cmd+m", "option"));
        assert!(!warns("alt+m", "left-option+right-option"), "both at once");
        for hex in ["fn", "none", "", "mouse4", "f5", "option+space"] {
            assert!(!warns("alt+m", hex), "{hex}");
        }
    }
}
