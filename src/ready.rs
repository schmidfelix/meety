//! The notes of a call are there: the capsule says so for some seconds, without a name, as the screen may be shared.
//! Only for a recording that ended just now, and only if there is nothing else going on.

use rune::Tx;

use crate::hud::Prompt;
use crate::live::Recording;
use crate::record::now;
use crate::ui::State;

const MINUTE: i64 = 60_000;
/// Later, the user has moved on: the AI could not be reached at first, for example.
const LATE: i64 = 15 * MINUTE;
/// This close to an event nobody reads notes.
const SOON: i64 = 5 * MINUTE;

pub struct Ready {
    id: String,
    /// When Hex was done with it.
    since: i64,
    shown: bool,
}

impl State {
    /// Hex is done with this recording, so its notes are next.
    pub fn await_notes(&mut self, r: &Recording) {
        self.record.ready = Some(Ready { id: r.id.clone(), since: now(), shown: false });
    }

    /// The summary is there, and the AI has looked for next steps. Either it is said now or never.
    pub fn notes_ready(&mut self, id: &str, tx: &Tx) {
        let Some(mut ready) = self.record.ready.take_if(|r| r.id == id && !r.shown) else { return };
        let on_page = self.settings.is_none() && self.open.as_ref().is_some_and(|o| o.id == id);
        let seen = on_page && self.front.get() && tx.window_visible();
        if !seen && now() - ready.since < LATE && self.call_prompt().is_none() && self.has_time() {
            ready.shown = true;
            self.record.ready = Some(ready);
        }
        self.refresh_hud();
    }

    /// No recording, and no event right ahead.
    fn has_time(&self) -> bool {
        let soon = |start: i64| (0..SOON).contains(&(start - now()));
        self.record.idle() && !self.today.list.iter().any(|u| !u.event.all_day && soon(u.event.start_ms))
    }

    pub fn ready_prompt(&self) -> Option<Prompt> {
        let ready = self.record.ready.as_ref().filter(|r| r.shown && !self.record.hud.off && self.has_time())?;
        let meeting = self.meetings.iter().find(|m| m.id == ready.id)?;
        Some(Prompt::Ready { steps: meeting.steps })
    }

    pub fn forget_ready(&mut self) {
        self.record.ready.take_if(|r| r.shown);
        self.refresh_hud();
    }

    /// From the overlay.
    pub fn show_ready(&mut self, tx: &mut Tx) {
        let Some(ready) = self.record.ready.take_if(|r| r.shown) else { return };
        self.show_window();
        self.open(ready.id, None, tx);
        self.refresh_hud();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{Event, Status};
    use crate::ui::tests::opened;
    use rune::Runtime;

    /// The recording of the meeting "m1" has just ended, and the AI is done with it.
    fn finished(rt: &mut Runtime<State>) {
        let r = |status| Recording { id: "m1".into(), title: None, started_at_ms: now(), status };
        rt.update(|s, tx| s.recorded(Event::Changed(r(Status::Transcribing)), tx));
        rt.update(|s, tx| s.recorded(Event::Changed(r(Status::Finished)), tx));
        assert!(rt.state.call_prompt().is_none(), "not before the summary");
        rt.update(|s, tx| s.notes_ready("m2", tx));
        assert!(rt.state.call_prompt().is_none(), "an older meeting");
    }

    fn is_shown(rt: &Runtime<State>) -> bool {
        matches!(rt.state.call_prompt(), Some(Prompt::Ready { .. }))
    }

    #[test]
    fn says_once_that_the_notes_are_there() {
        let (mut rt, _dir, _ai) = opened("fertig", "Beet");
        rt.update(|s, tx| s.notes_ready("m1", tx));
        assert!(!is_shown(&rt), "it did not end just now");

        finished(&mut rt);
        rt.state.front.set(true);
        rt.update(|s, tx| s.notes_ready("m1", tx));
        assert!(!is_shown(&rt), "it is on the screen already");

        finished(&mut rt);
        rt.state.front.set(false);
        rt.update(|s, tx| s.notes_ready("m1", tx));
        assert!(is_shown(&rt));
        rt.update(|s, tx| s.back(tx));
        rt.update(|s, tx| s.show_ready(tx));
        assert!(!is_shown(&rt) && rt.state.open.as_ref().unwrap().id == "m1");
        rt.update(|s, tx| s.notes_ready("m1", tx));
        assert!(!is_shown(&rt), "once is enough");
    }

    #[test]
    fn keeps_quiet_when_it_would_disturb() {
        let (mut rt, _dir, _ai) = opened("fertig-ruhe", "Beet");
        rt.update(|s, tx| s.back(tx));
        rt.state.front.set(false);
        finished(&mut rt);
        rt.state.record.ready.as_mut().unwrap().since -= LATE;
        rt.update(|s, tx| s.notes_ready("m1", tx));
        assert!(!is_shown(&rt), "too late");

        finished(&mut rt);
        rt.state.record.hud.off = true;
        rt.update(|s, tx| s.notes_ready("m1", tx));
        assert!(!is_shown(&rt), "no overlay wanted");
        rt.state.record.hud.off = false;

        finished(&mut rt);
        rt.update(|s, tx| s.notes_ready("m1", tx));
        assert!(is_shown(&rt));
        let next = Recording { id: "7-9".into(), title: None, started_at_ms: now(), status: Status::Recording };
        rt.update(|s, tx| s.recorded(Event::Changed(next), tx));
        assert!(!is_shown(&rt), "something is being recorded");
    }
}
