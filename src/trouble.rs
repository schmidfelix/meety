//! Summaries that hang, said once and quietly on the home page, with the one step that helps. At once if only the
//! user can help, otherwise only when it takes long. It goes by itself as soon as a summary gets through.

use std::time::{Duration, Instant};

use rune::{El, Tx, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, glyphs};

use crate::ai::Outage;
use crate::jobs::Wanted;
use crate::ui::State;
use crate::{manage, steps};

/// Whatever is over before that is nobody's business. The clock stands still while the Mac sleeps.
const LONG: Duration = Duration::from_secs(30 * 60);
/// So often the queue looks whether the user has helped.
const LOOK: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
const LOGIN: &str = "claude auth login";
const GET: &str = "https://claude.com/claude-code";
const COPY: &str = "trouble-copy";

/// What the queue knows of an outage that lasts.
pub struct Outlasting {
    pub outage: Outage,
    since: Instant,
    looked: Instant,
    /// Claude Code was ready at the last look. `None` if that says nothing about this outage.
    ready: Option<bool>,
    pub told: bool,
}

impl Outlasting {
    /// Another attempt has failed. `ready` is only asked where it matters.
    pub fn go_on(before: Option<Self>, outage: Outage, now: Instant, ready: impl Fn() -> bool) -> Self {
        let since = before.map_or(now, |b| b.since);
        let ready = (outage == Outage::Missing || outage == Outage::SignedOut).then(ready);
        Outlasting { outage, since, looked: now, ready, told: false }
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.ready.is_some() || self.outage == Outage::Account || now - self.since >= LONG
    }

    pub fn may_look(&mut self, now: Instant) -> bool {
        let may = now - self.looked >= LOOK;
        if may {
            self.looked = now;
        }
        may
    }

    /// The user has installed Claude Code or signed in. If it claimed to be ready all along, that means nothing.
    pub fn is_solved(&mut self, ready: impl Fn() -> bool) -> bool {
        let Some(before) = self.ready.filter(|r| !r) else { return false };
        self.ready = Some(ready());
        self.ready != Some(before)
    }
}

/// What the home page says.
pub struct Trouble {
    /// A meeting that waits.
    id: String,
    outage: Outage,
    /// The one that was there when the user hid the line.
    hidden: Option<Outage>,
    trying: bool,
}

impl Trouble {
    /// Hidden is all of it until a summary gets through, except for something else that only the user can solve.
    pub fn is_hidden(&self) -> bool {
        let users = matches!(self.outage, Outage::Missing | Outage::SignedOut | Outage::Account);
        self.hidden.is_some_and(|hidden| !users || hidden == self.outage)
    }
}

impl State {
    pub fn trouble(&mut self, id: &str, outage: Option<Outage>) {
        let hidden = self.trouble.as_ref().and_then(|t| t.hidden);
        self.trouble = outage.map(|outage| Trouble { id: id.to_owned(), outage, hidden, trying: false });
    }

    /// An attempt is over, whatever came of it.
    pub fn tried(&mut self) {
        if let Some(trouble) = &mut self.trouble {
            trouble.trying = false;
        }
    }

    fn help(&mut self, tx: &mut Tx) {
        tx.instant();
        let Some(trouble) = &mut self.trouble else { return };
        match trouble.outage {
            Outage::Missing => {
                if let Err(e) = steps::open_outside(GET) {
                    self.failed(format!("{GET} can’t be opened: {e}"), tx);
                }
            }
            Outage::SignedOut => self.copy(COPY.into(), rune::ClipboardContent::new(LOGIN), tx),
            Outage::Account | Outage::Limit | Outage::Offline | Outage::Overloaded => {
                if let Some(back) = &self.back {
                    trouble.trying = back.wanted.send(Wanted { id: trouble.id.clone(), confirmed: false }).is_ok();
                }
            }
        }
    }
}

pub fn notice(s: &State, k: &Kit) -> Option<El> {
    let trouble = s.trouble.as_ref().filter(|t| !t.is_hidden())?;
    let words = match trouble.outage {
        Outage::Missing => "Summaries are waiting: Meety needs Claude Code for them.",
        Outage::SignedOut => {
            "Summaries are waiting: Claude Code is not signed in. Run “claude auth login” in Terminal."
        }
        Outage::Account => "Summaries are waiting: your Claude account doesn’t allow requests right now.",
        Outage::Limit => "Summaries are waiting: your Claude limit is reached. Meety keeps trying.",
        Outage::Offline => "Summaries are waiting: no connection to Claude. Meety keeps trying.",
        Outage::Overloaded => "Summaries are waiting: Claude is overloaded. Meety keeps trying.",
    };
    let label = match trouble.outage {
        Outage::Missing => "Get Claude Code",
        Outage::SignedOut if s.copied.as_ref().is_some_and(|(key, _)| key == COPY) => "Copied",
        Outage::SignedOut => "Copy command",
        _ if trouble.trying => "Trying…",
        _ => "Try now",
    };
    let help = Button::new(label).variant(ButtonVariant::Outline).control_size(ControlSize::Small).build(k);
    let help = help.key("trouble-help").on_press(|s: &mut State, tx: &mut Tx| s.help(tx));
    let hide = manage::small(&glyphs::CLOSE, "Hide", "trouble-hide", k).on_press(|s: &mut State, tx: &mut Tx| {
        tx.instant();
        if let Some(trouble) = &mut s.trouble {
            trouble.hidden = Some(trouble.outage);
        }
    });
    let words = text(words).font(k.ty.ui).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0);
    Some(row().w_full().gap(8.0).pt(10.0).center_y().child(words).child(help).child(hide.mr(-8.0)).key("trouble"))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::channel;

    use super::*;
    use crate::db;
    use crate::gate::Checked;
    use crate::jobs::{Progress, summarize_with};
    use crate::ui::tests::with_ai;

    #[test]
    fn a_short_outage_is_not_worth_a_word() {
        let start = Instant::now();
        let later = |minutes: u64| start + Duration::from_secs(60 * minutes);
        for outage in [Outage::Offline, Outage::Limit, Outage::Overloaded] {
            let mut lasting = Outlasting::go_on(None, outage, start, || panic!("says nothing about it"));
            assert!(!lasting.is_due(later(29)));
            // One outage, whatever its attempts end with.
            lasting = Outlasting::go_on(Some(lasting), Outage::Offline, later(15), || panic!());
            assert!(!lasting.is_due(later(29)) && lasting.is_due(later(30)));
            assert!(!lasting.is_solved(|| panic!()));
        }
        let account = Outlasting::go_on(None, Outage::Account, start, || panic!());
        assert!(account.is_due(start), "waiting does not help");
        let mut signed_out = Outlasting::go_on(None, Outage::SignedOut, start, || false);
        assert!(signed_out.is_due(start));
        assert!(!signed_out.is_solved(|| false) && signed_out.is_solved(|| true));
        // Signed in as far as the CLI knows, and refused all the same: trying every minute would be no use.
        let mut refused = Outlasting::go_on(None, Outage::SignedOut, start, || true);
        assert!(refused.is_due(start) && !refused.is_solved(|| true));
    }

    /// Nobody clicks anything in Meety.
    #[test]
    fn signing_in_is_enough() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("trouble")).unwrap();
        for i in 1..=3 {
            db::save(&mut conn, &db::tests::meeting(&format!("m{i}"), i)).unwrap();
        }
        let (tx, wanted) = channel();
        let (tx, looks, dones, told) = (RefCell::new(Some(tx)), Cell::new(0), Cell::new(0), RefCell::new(vec![]));
        // Once after each of the two failed attempts, then every minute. By the third time they have signed in.
        let ready = || {
            looks.set(looks.get() + 1);
            looks.get() > 2
        };
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(crate::ai::Event)| match looks.get() {
            ..=2 => Err("Claude is not signed in. Run it.".into()),
            _ => Ok("TITLE: X\n\n- Da".into()),
        };
        let notify = |_: &str, progress| match progress {
            Progress::Trouble(outage) => told.borrow_mut().push(outage),
            Progress::Done => {
                dones.set(dones.get() + 1);
                if dones.get() == 5 {
                    tx.take();
                }
            }
            _ => {}
        };
        let begun = Instant::now();
        summarize_with(&mut conn, &wanted, ask, notify, ready);
        assert!(begun.elapsed() < Duration::from_secs(60), "not only after the pause");
        assert_eq!(told.take(), [Some(Outage::SignedOut), Some(Outage::SignedOut), None]);
        assert!(db::all_pending(&conn).unwrap().is_empty(), "all of them");
    }

    #[test]
    fn says_it_once_and_goes_by_itself() {
        let (mut rt, _dir, _say) = with_ai("trouble-page");
        let there = |rt: &mut rune::Runtime<State>| {
            rt.frame(1.0 / 60.0);
            rt.find("trouble-help").is_some()
        };
        rt.update(|s, _| s.progress("m1", Progress::Trouble(Some(Outage::Limit))));
        assert!(there(&mut rt));
        rt.update(|s, tx| s.help(tx));
        assert!(rt.state.trouble.as_ref().unwrap().trying);
        rt.update(|s, _| s.progress("m1", Progress::Done));
        assert!(!rt.state.trouble.as_ref().unwrap().trying);
        rt.update(|s, _| s.trouble.as_mut().unwrap().hidden = Some(Outage::Limit));
        rt.update(|s, _| s.progress("m2", Progress::Trouble(Some(Outage::Offline))));
        assert!(!there(&mut rt), "still the same trouble");
        rt.update(|s, _| s.progress("m2", Progress::Trouble(None)));
        rt.update(|s, _| s.progress("m2", Progress::Trouble(Some(Outage::Offline))));
        assert!(there(&mut rt), "a new one");
    }

    #[test]
    fn hiding_one_does_not_hide_what_only_the_user_can_solve() {
        let (mut rt, _dir, _say) = with_ai("trouble-hidden");
        let mut shown = |outage: Outage| {
            rt.update(|s, _| s.progress("m1", Progress::Trouble(Some(outage))));
            rt.frame(1.0 / 60.0);
            let shown = rt.find("trouble-help").is_some();
            if shown {
                crate::prep::tests::tap(&mut rt, "trouble-hide");
            }
            shown
        };
        assert!(shown(Outage::Limit) && !shown(Outage::Limit) && !shown(Outage::Offline));
        assert!(shown(Outage::SignedOut), "never told that they have to sign in");
        assert!(!shown(Outage::SignedOut) && !shown(Outage::Limit) && !shown(Outage::SignedOut), "said already");
        assert!(shown(Outage::Missing));
    }
}
