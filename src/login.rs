//! Opens Meety when the user logs in, in the background: reminders, the capsule and stopping after a call only work
//! while it runs. macOS keeps the entry (System Settings, General, Login Items) by the identity of the app, so it
//! stays through an update.

use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;

use rune::login_item::{self, LoginItemStatus as Status};
use rune::{El, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};

use crate::db;
use crate::record::now;
use crate::ui::{BODY, State};
use crate::unsaved::Place;

/// Setting: the user has been offered this, or has decided it in the settings.
const OFFERED: &str = "open_at_login_offered";
/// macOS does not say why it opens an app. What it opens this soon after the login is not the user yet.
const LOGIN: i64 = 3 * 60_000;

#[derive(Default)]
pub struct Login {
    /// `None`: not known yet.
    status: Option<Status>,
    offered: bool,
    error: Option<String>,
}

/// A debug build and a copy for trying things out never touch the login items of this Mac. `MEETY_TEST_LOGIN` names a
/// file with "on", "off" or "denied" instead.
fn stand_in() -> Option<Option<PathBuf>> {
    (cfg!(debug_assertions) || std::env::var_os("MEETY_DATA_DIR").is_some())
        .then(|| std::env::var_os("MEETY_TEST_LOGIN").map(PathBuf::from))
}

fn status() -> Status {
    match stand_in() {
        None => login_item::status(),
        Some(None) => Status::Unsupported,
        Some(Some(file)) => match std::fs::read_to_string(file).unwrap_or_default().trim() {
            "on" => Status::Enabled,
            "denied" => Status::RequiresApproval,
            _ => Status::Disabled,
        },
    }
}

fn set(on: bool) -> Result<Status, String> {
    match stand_in() {
        None => login_item::set_enabled(on).map_err(|e| e.to_string()),
        Some(file) => {
            let write = |f| std::fs::write(f, if on { "on" } else { "off" });
            file.map_or(Ok(()), write).map_err(|e| e.to_string())?;
            Ok(status())
        }
    }
}

/// macOS has just opened Meety along with everything else, so its window would only be in the way.
pub fn is_opening() -> bool {
    stand_in().is_none() && status() == Status::Enabled && logged_in_at().is_some_and(|at| is_soon_after(at, now()))
}

fn is_soon_after(login: i64, now: i64) -> bool {
    (0..=LOGIN).contains(&(now - login))
}

/// To the minute, which is all macOS notes.
fn logged_in_at() -> Option<i64> {
    let say = |command: &mut Command| {
        let output = command.env("LC_ALL", "C").output().ok().filter(|o| o.status.success())?;
        String::from_utf8(output.stdout).ok()
    };
    let who = say(&mut Command::new("/usr/bin/who"))?;
    let date = console(&who)?;
    // Without a year it is this one. Right after New Year's Eve the window opens, which does no harm.
    let args = ["-j", "-f", "%b %d %H:%M %S", &format!("{date} 00"), "+%s"];
    Some(say(Command::new("/bin/date").args(args))?.trim().parse::<i64>().ok()? * 1000)
}

/// "Dec 15 01:11", as the last one to log in at the screen.
fn console(who: &str) -> Option<String> {
    let mut words = who.lines().map(|l| l.split_whitespace().collect::<Vec<_>>());
    words.rfind(|w| w.len() >= 5 && w[1] == "console").map(|w| w[2..5].join(" "))
}

impl State {
    /// The user may have changed it in System Settings.
    pub fn check_login(&self) {
        let Some(back) = &self.back else { return };
        let (app, dir) = (back.app.clone(), back.dir.clone());
        std::thread::spawn(move || {
            let status = status();
            let offered = db::open(&dir).and_then(|conn| db::setting(&conn, OFFERED));
            app.update_if(move |s: &mut State, _| {
                // In doubt it was, as asking twice is worse than not at all.
                let offered = s.login.offered || !matches!(offered, Ok(None));
                let same = s.login.status == Some(status) && s.login.offered == offered;
                (s.login.status, s.login.offered) = (Some(status), offered);
                !same
            });
        });
    }

    fn open_at_login(&mut self, on: bool) {
        self.decline_login();
        let Some(app) = self.back.as_ref().map(|b| b.app.clone()) else { return };
        std::thread::spawn(move || {
            let done = set(on);
            app.update(move |s: &mut State, tx: &mut Tx| match done {
                Ok(status) => (s.login.status, s.login.error) = (Some(status), None),
                // Not in the settings, so it has to say so where the offer was.
                Err(e) if s.settings.is_none() => s.failed(format!("macOS refused to open Meety at login: {e}"), tx),
                Err(e) => s.login.error = Some(e),
            });
        });
    }

    fn decline_login(&mut self) {
        self.login.offered = true;
        self.keep(Place::Setting(OFFERED), Some("yes".into()));
    }
}

/// On the home page, once, and only if Meety really is the one to remind of calls.
pub fn offer(s: &State, k: &Kit) -> Option<El> {
    if s.login.offered || s.login.status != Some(Status::Disabled) || !s.calls.is_mine() {
        return None;
    }
    let button = |label: &str, key: &str, variant| {
        Button::new(label).variant(variant).control_size(ControlSize::Small).build(k).key(key.to_owned())
    };
    let words = "Meety only reminds you of calls while it is running. Open it at login?";
    let words = text(words).font(k.ty.ui).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0);
    let yes = button("Open at login", "login-yes", ButtonVariant::Outline);
    let no = button("Not now", "login-no", ButtonVariant::Ghost);
    let line = row().w_full().gap(8.0).pt(10.0).center_y().child(words).key("offer-login");
    Some(
        line.child(yes.on_press(|s: &mut State, _: &mut Tx| s.open_at_login(true)))
            .child(no.on_press(|s: &mut State, _: &mut Tx| s.decline_login())),
    )
}

/// The part of the settings page: what it says and its button. `None`: this Mac can't do it.
pub fn setting(s: &State, k: &Rc<Kit>) -> Option<(El, El)> {
    let status = s.login.status.filter(|s| *s != Status::Unsupported)?;
    let muted = |s: String| text(s).font(k.ty.ui).color(k.c.text_muted).wrap();
    let on = status == Status::Enabled;
    let denied = status == Status::RequiresApproval;
    let what = if on { "On" } else { "Off" };
    let why = denied.then(|| muted("Turned off in System Settings, under General, Login Items.".into()));
    let error = s.login.error.as_ref().map(|e| muted(format!("macOS refused. {e}")));
    let words = col().child(text(what).font(BODY).color(k.c.text_base)).children(why).children(error);
    let label = match status {
        _ if denied => "Open System Settings",
        _ if on => "Turn off",
        _ => "Turn on",
    };
    let button = Button::new(label).variant(ButtonVariant::Neutral).control_size(ControlSize::Regular);
    let button = button.on_press(move |s: &mut State, _: &mut Tx| {
        if !denied {
            s.open_at_login(!on);
        } else if stand_in().is_none()
            && let Err(e) = login_item::open_settings()
        {
            s.login.error = Some(e.to_string());
        }
    });
    let label = if denied { label.to_owned() } else { format!("{label} opening Meety at login") };
    Some((words, button.build(k).key("login").label(label)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_when_the_user_logged_in() {
        let who = "mia              ttys000      Dec 22 15:11 \nmia              console      Dec  5 01:11 \n";
        assert_eq!(console(who).as_deref(), Some("Dec 5 01:11"));
        assert_eq!(console("mia ttys000 Dec 22 15:11"), None, "over SSH");
        assert_eq!(console(""), None);
        assert!(is_soon_after(0, 0) && is_soon_after(0, LOGIN));
        assert!(!is_soon_after(0, LOGIN + 1) && !is_soon_after(1, 0));
    }

    #[test]
    fn a_debug_build_never_touches_the_login_items() {
        assert!(stand_in().is_some() && !is_opening());
        assert_eq!(status(), Status::Unsupported);
        assert_eq!(set(true), Ok(Status::Unsupported));
    }

    /// The commands of this Mac: `cargo test live_login -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_login() {
        let at = logged_in_at().expect("somebody is logged in");
        println!("{} min ago", (now() - at) / 60_000);
        assert!(at < now());
    }
}
