//! Notices that a call is over although it is still being recorded. One sign alone is never enough, and in doubt the
//! recording goes on. Hex stops some recordings by itself; those are left to it, so that only one of them ever asks.

use std::collections::HashMap;

use crate::audio::Process;
use crate::live::Heard;

const SECOND: i64 = 1000;
const MINUTE: i64 = 60 * SECOND;
/// An app that had the microphone this long without a break was in a call. Dictating a sentence is not one.
const CALL: i64 = MINUTE;
/// The call app has neither microphone nor sound anymore. Longer than Hex takes to stop by itself (33 s), and enough
/// to join again after the connection was lost.
const GONE: i64 = 90 * SECOND;
/// Until the event is planned to end. Some apps let go of the microphone while muted, and cutting off a call is far
/// worse than a minute too much.
const GONE_EARLY: i64 = 3 * MINUTE;
/// Nobody has said anything since.
const SILENT: i64 = MINUTE;
/// Without a call app, around one table: as long nobody has said anything, and the event is over by this much.
const SILENT_ROOM: i64 = 10 * MINUTE;
const OVERTIME: i64 = 5 * MINUTE;
/// A page of a call that was left, or one to join, can keep the microphone for as long as it is open. In real calls
/// nobody spoke for 102 seconds at most.
const STUCK: i64 = 15 * MINUTE;
/// Hex writes what it has heard about every 14 seconds. If it is further behind, silence proves nothing.
const BEHIND: i64 = 40 * SECOND;
/// Between two looks. After a longer pause the Mac was asleep, and everything is to be seen anew.
const PAUSE: i64 = 15 * SECOND;
/// Hex looks for a native call app when a recording starts.
const START: i64 = 10 * SECOND;
/// So much time to say no.
const COUNTDOWN: i64 = MINUTE;

/// Which recordings Hex stops by itself.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Hex {
    /// Not known, or this one.
    #[default]
    Any,
    /// This one if a native call app had the microphone when it began.
    Native,
    Never,
}

#[derive(Default)]
pub struct Ending {
    /// Whether to look out for it at all.
    pub hex: Hex,
    /// How long each app has had the microphone without a break. From `CALL` on it stays.
    held: HashMap<String, i64>,
    /// Native call apps Hex does not know of, as they came to the microphone after the start.
    late: Vec<String>,
    /// Looked at right after the start, so whoever comes later is known to.
    seen_start: bool,
    looked: Option<i64>,
    /// Since when no call app has microphone or sound.
    gone: Option<i64>,
    /// Somebody else uses the microphone.
    busy: bool,
    /// These are browsers only.
    browser: bool,
    /// Since when no browser plays anything.
    quiet: Option<i64>,
    /// The user wants this recording to go on.
    kept: bool,
    pub stops_at: Option<i64>,
}

impl Ending {
    /// The apps as they are now. `elapsed`: how far the recording is.
    pub fn look(&mut self, now: i64, elapsed: i64, processes: Option<Vec<Process>>) {
        let since = self.looked.map_or(0, |at| now - at);
        self.looked = Some(now);
        let Some(mut processes) = processes else {
            (self.looked, self.gone, self.quiet) = (None, None, None);
            return;
        };
        processes.retain(|p| !is_other(&p.app));
        if !(0..=PAUSE).contains(&since) {
            (self.gone, self.quiet) = (None, None);
        }
        let since = since.clamp(0, PAUSE);
        self.busy = processes.iter().any(|p| p.input);
        self.browser = self.busy && processes.iter().all(|p| !p.input || is_browser(&p.app));
        if processes.iter().any(|p| p.output && is_browser(&p.app)) {
            self.quiet = None;
        } else {
            self.quiet.get_or_insert(now);
        }
        for (app, held) in self.held.iter_mut().filter(|(_, held)| **held < CALL) {
            if !processes.iter().any(|p| p.input && p.app == **app) {
                *held = 0;
            }
        }
        for app in processes.iter().filter(|p| p.input && !dictates(&p.app)).map(|p| &p.app) {
            if !self.held.contains_key(app) && self.seen_start && elapsed > START {
                self.late.push(app.clone());
            }
            *self.held.entry(app.clone()).or_default() += since;
        }
        self.seen_start |= elapsed <= START;
        let there = |app: &str| processes.iter().any(|p| p.app == app && (p.input || p.output));
        if self.busy || self.calls().next().is_none() || self.calls().any(there) {
            self.gone = None;
        } else {
            self.gone.get_or_insert(now);
        }
    }

    fn calls(&self) -> impl Iterator<Item = &str> {
        self.held.iter().filter(|(_, held)| **held >= CALL).map(|(app, _)| app.as_str())
    }

    fn is_over(&self, now: i64, elapsed: i64, heard: &Heard, left_out: i64, event_end: Option<i64>) -> bool {
        let native = |app: &str| !is_browser(app) && !self.late.iter().any(|l| l == app);
        let up_to_hex = match self.hex {
            Hex::Any => true,
            Hex::Native => self.calls().any(native),
            Hex::Never => false,
        };
        if up_to_hex || self.kept || self.looked.is_none_or(|at| now - at > PAUSE) || elapsed - heard.until > BEHIND {
            return false;
        }
        let silent = heard.until - heard.me.max(heard.others);
        if let Some(gone) = self.gone {
            let early = event_end.is_some_and(|end| now < end);
            return now - gone >= if early { GONE_EARLY } else { GONE } && silent >= SILENT;
        }
        // Whoever left the microphone out may be talking all the time.
        let silent = silent.min(heard.until - left_out);
        let overtime = event_end.is_some_and(|end| now >= end + OVERTIME);
        if self.browser {
            // Before anybody else has spoken, this may be the wait to be let in.
            let left = heard.others > 0 && self.quiet.is_some_and(|since| now - since >= STUCK);
            return self.calls().next().is_some() && silent >= STUCK && (overtime || left);
        }
        self.calls().next().is_none() && !self.busy && silent >= SILENT_ROOM && overtime
    }

    /// Announces the end or takes that back. `true`: it is time to stop, which happens only once.
    pub fn is_due(&mut self, now: i64, elapsed: i64, heard: &Heard, left_out: i64, event_end: Option<i64>) -> bool {
        if !self.is_over(now, elapsed, heard, left_out, event_end) {
            self.stops_at = None;
            return false;
        }
        let due = now >= *self.stops_at.get_or_insert(now + COUNTDOWN);
        if due {
            self.keep();
        }
        due
    }

    pub fn keep(&mut self) {
        (self.kept, self.stops_at) = (true, None);
    }
}

/// Neither a call nor anybody who could be in one: Hex itself, and what macOS listens with, as for "Hey Siri".
fn is_other(app: &str) -> bool {
    let call =
        is_browser(app) || ["facetime", "mobilephone", "avconference"].iter().any(|a| app.to_lowercase().contains(a));
    app.starts_with("anomaly.hex") || app.starts_with("de.felix-schmid.meety") || app.starts_with("com.apple.") && !call
}

/// It listens for a long time as well, but to one person.
fn dictates(app: &str) -> bool {
    let app = app.to_lowercase();
    ["whisper", "wispr", "voiceink", "dictat"].iter().any(|d| app.contains(d))
}

/// Hex does not look for these when a recording is started by hand.
// ponytail: a list. A browser that is missing counts as an app of its own, so its calls end only if it comes late.
fn is_browser(app: &str) -> bool {
    const BROWSERS: [&str; 13] = [
        "net.imput.helium",
        "com.apple.safari",
        "com.apple.webkit",
        "com.google.chrome",
        "org.chromium",
        "org.mozilla.",
        "com.brave.browser",
        "com.microsoft.edgemac",
        "company.thebrowser.",
        "com.vivaldi.",
        "com.operasoftware.",
        "app.zen-browser.",
        "com.duckduckgo.",
    ];
    let app = app.to_lowercase();
    BROWSERS.iter().any(|b| app.starts_with(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELIUM: &str = "net.imput.helium.helper";
    const ZOOM: &str = "us.zoom.xos";

    fn uses(app: &str, input: bool, output: bool) -> Vec<Process> {
        vec![
            Process { app: "anomaly.hex".into(), input: true, output: false },
            Process { app: "com.apple.CoreSpeech".into(), input: true, output: false },
            Process { app: app.into(), input, output },
        ]
    }

    /// A recording, looked at every three seconds like the overlay does.
    struct Call {
        ending: Ending,
        now: i64,
        heard: Heard,
        left_out: i64,
        event_end: Option<i64>,
        stopped: bool,
    }

    impl Call {
        fn new(hex: Hex) -> Self {
            let ending = Ending { hex, ..Ending::default() };
            Call { ending, now: 0, heard: Heard::default(), left_out: 0, event_end: None, stopped: false }
        }

        /// `talking`: somebody says something all the time. `true`: it announced the end meanwhile.
        fn go(&mut self, seconds: i64, processes: Option<Vec<Process>>, talking: bool) -> bool {
            let (end, mut announced) = (self.now + seconds * SECOND, false);
            while self.now < end {
                self.ending.look(self.now, self.now, processes.clone());
                self.heard.until = (self.now - 14 * SECOND).max(0);
                if talking {
                    self.heard.others = self.heard.until;
                }
                let due = self.ending.is_due(self.now, self.now, &self.heard, self.left_out, self.event_end);
                assert!(!(self.stopped && due), "only once");
                self.stopped |= due;
                announced |= self.ending.stops_at.is_some();
                self.now += 3 * SECOND;
            }
            announced
        }
    }

    fn after_a_call(hex: Hex, app: &str) -> Call {
        let mut call = Call::new(hex);
        call.go(30, Some(uses("", false, false)), false);
        assert!(!call.go(600, Some(uses(app, true, true)), true));
        call
    }

    #[test]
    fn stops_once_the_call_app_is_gone_and_nobody_speaks() {
        let mut call = after_a_call(Hex::Native, HELIUM);
        assert!(!call.go(87, Some(uses(HELIUM, false, false)), false), "Hex would have stopped by now");
        assert!(call.go(30, Some(uses(HELIUM, false, false)), false));
        assert!(!call.stopped);
        call.go(60, Some(uses(HELIUM, false, false)), false);
        assert!(call.stopped);
    }

    #[test]
    fn one_sign_is_not_enough() {
        let mut call = after_a_call(Hex::Never, HELIUM);
        assert!(!call.go(3000, Some(uses(HELIUM, false, false)), true), "they still talk");
        let mut call = after_a_call(Hex::Never, HELIUM);
        assert!(!call.go(3000, Some(uses(HELIUM, true, true)), false), "reading, or a break");
        assert!(!call.go(3000, Some(uses(HELIUM, false, true)), false), "muted in an app that lets go of it");
        assert!(!call.go(3000, Some(uses(ZOOM, true, false)), false), "the next call");
        assert!(!call.go(3000, None, false), "nobody knows");
        let mut call = Call::new(Hex::Never);
        assert!(!call.go(3000, Some(uses("", false, false)), false), "around a table, and no event");
        let mut call = Call::new(Hex::Never);
        call.go(30, Some(uses("com.example.notes", true, false)), true);
        assert!(!call.go(3000, Some(uses("", false, false)), false), "dictation is no call");
    }

    #[test]
    fn dictating_now_and_then_is_no_call() {
        for (app, seconds) in [("com.example.notes", 45), ("com.electron.wispr-flow", 300)] {
            for hex in [Hex::Native, Hex::Never] {
                let mut call = Call::new(hex);
                call.event_end = Some(180 * MINUTE);
                call.go(60, Some(uses("", false, false)), true);
                for _ in 0..5 {
                    call.go(seconds, Some(uses(app, true, false)), true);
                    call.go(300, Some(uses("", false, false)), true);
                }
                assert!(!call.go(1800, Some(uses("", false, false)), false), "{app}, {hex:?}");
            }
        }
    }

    #[test]
    fn waits_longer_while_the_event_goes_on() {
        let mut call = after_a_call(Hex::Never, HELIUM);
        call.event_end = Some(60 * MINUTE);
        assert!(!call.go(177, Some(uses(HELIUM, false, false)), false), "maybe only muted");
        assert!(call.go(30, Some(uses(HELIUM, false, false)), false));
    }

    #[test]
    fn around_a_table_only_long_after_the_event() {
        let mut call = Call::new(Hex::Native);
        call.event_end = Some(20 * MINUTE);
        call.go(23 * 60, Some(uses("", false, false)), true);
        assert!(!call.go(9 * 60, Some(uses("", false, false)), false));
        assert!(call.go(3 * 60, Some(uses("", false, false)), false));
        let mut call = Call::new(Hex::Native);
        (call.event_end, call.left_out) = (Some(0), 30 * MINUTE);
        assert!(!call.go(39 * 60, Some(uses("", false, false)), false), "I was left out until then");
    }

    #[test]
    fn a_page_that_keeps_the_microphone_does_not_record_for_hours() {
        let minutes = |call: &mut Call, minutes: i64, app: &str, output, talking| {
            call.go(minutes * 60, Some(uses(app, true, output)), talking)
        };
        let mut call = after_a_call(Hex::Native, HELIUM);
        assert!(!minutes(&mut call, 15, HELIUM, false, false), "a long break");
        assert!(minutes(&mut call, 2, HELIUM, false, false) && call.stopped);

        let mut call = after_a_call(Hex::Native, HELIUM);
        assert!(!minutes(&mut call, 60, HELIUM, true, false), "the call still plays sound");
        assert!(!minutes(&mut call, 14, HELIUM, false, false));
        assert!(!minutes(&mut call, 60, HELIUM, false, true), "they talk");
        call.event_end = Some(call.now);
        assert!(!minutes(&mut call, 14, HELIUM, true, false));
        assert!(call.go(90, Some(uses(HELIUM, true, true)), false), "its sound stays open too, but the event is over");
        minutes(&mut call, 1, HELIUM, true, true);
        assert!(call.ending.stops_at.is_none() && !call.stopped, "somebody speaks again");

        let mut call = after_a_call(Hex::Never, ZOOM);
        call.event_end = Some(0);
        assert!(!minutes(&mut call, 60, ZOOM, false, false), "an app of its own lets go of it");
        let mut call = Call::new(Hex::Never);
        assert!(!minutes(&mut call, 60, HELIUM, false, false), "waiting to be let in");
        let mut call = after_a_call(Hex::Never, HELIUM);
        call.left_out = 60 * MINUTE;
        assert!(!minutes(&mut call, 45, HELIUM, false, false), "I was left out until then");
    }

    #[test]
    fn whatever_speaks_against_it_takes_it_back() {
        let announced = || {
            let mut call = after_a_call(Hex::Never, HELIUM);
            assert!(call.go(110, Some(uses(HELIUM, false, false)), false));
            assert!(call.ending.stops_at.is_some());
            call
        };
        let mut call = announced();
        call.go(3, Some(uses(HELIUM, false, false)), true);
        assert!(call.ending.stops_at.is_none(), "somebody speaks");
        let mut call = announced();
        call.go(3, Some(uses(HELIUM, true, true)), false);
        assert!(call.ending.stops_at.is_none(), "joined again");
        let mut call = announced();
        call.now += 3600 * SECOND;
        call.go(3, Some(uses(HELIUM, false, false)), false);
        assert!(call.ending.stops_at.is_none() && !call.stopped, "the Mac was asleep");
        let mut call = announced();
        assert!(!call.ending.is_due(call.now, call.now + BEHIND, &call.heard, 0, None));
        assert!(call.ending.stops_at.is_none(), "Hex is behind");
        let mut call = announced();
        call.ending.keep();
        assert!(!call.go(7200, Some(uses(HELIUM, false, false)), false) && !call.stopped, "for all of the recording");
    }

    #[test]
    fn never_asks_where_hex_does() {
        let gone = |mut call: Call, app: &str| call.go(600, Some(uses(app, false, false)), false);
        assert!(!gone(after_a_call(Hex::Any, HELIUM), HELIUM));
        assert!(gone(after_a_call(Hex::Native, ZOOM), ZOOM), "joined after the start, so Hex does not know of it");
        let mut there = Call::new(Hex::Native);
        there.go(600, Some(uses(ZOOM, true, true)), true);
        assert!(!gone(there, ZOOM));
        let mut unseen = Call::new(Hex::Native);
        unseen.now = 60 * SECOND;
        unseen.go(600, Some(uses(ZOOM, true, true)), true);
        assert!(!gone(unseen, ZOOM), "Meety was opened later, so nobody knows");
        let mut there = Call::new(Hex::Never);
        there.go(600, Some(uses(ZOOM, true, true)), true);
        assert!(gone(there, ZOOM), "turned off in Hex");
    }
}
