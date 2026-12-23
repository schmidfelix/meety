//! Opens Meety when the user logs in, in the background: reminders, the capsule and stopping after a call only work
//! while it runs. macOS keeps the entry (System Settings, General, Login Items) by the identity of the app, so it
//! stays through an update.
#![allow(unsafe_code)] // The event that starts the app, which objc2 only knows in part.

use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::Rc;

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSNotification, NSNotificationCenter, NSString};
use rune::login_item::{self, LoginItemStatus as Status};
use rune::{El, Tx, col, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};

use crate::db;
use crate::ui::{BODY, State};
use crate::unsaved::Place;

/// Setting: the user has been offered this, or has decided it in the settings.
const OFFERED: &str = "open_at_login_offered";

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

/// macOS may be opening Meety because of the login. Whether it is, only `unless_at_login` can tell.
pub fn may_be_opening() -> bool {
    stand_in().is_none() && status() == Status::Enabled
}

/// Runs `open` on the main thread once the app has started, unless macOS has started it as a login item. If macOS says
/// nothing, it was the user: a window too many is better than none.
pub fn unless_at_login(open: impl Fn() + 'static) {
    let launched = RcBlock::new(move |_: NonNull<NSNotification>| {
        // It is there only until this returns.
        let event = NSAppleEventManager::sharedAppleEventManager().currentAppleEvent();
        if !event.is_some_and(|e| is_login(&e)) {
            open();
        }
    });
    let name = NSString::from_str("NSApplicationDidFinishLaunchingNotification");
    // SAFETY: AppKit posts it on the main thread, where this was made, and without a queue the block runs right there.
    // The center keeps the block.
    unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(&name),
            None,
            None,
            &launched,
        );
    }
}

/// `keyAELaunchedAsLogInItem` in the event that starts an app.
fn is_login(event: &NSAppleEventDescriptor) -> bool {
    let [oapp, prdt, lgit] = [b"oapp", b"prdt", b"lgit"].map(|code| u32::from_be_bytes(*code));
    // SAFETY: the signatures of NSAppleEventDescriptor.h, which objc2 leaves out for the types of the codes.
    unsafe {
        let why: Option<Retained<NSAppleEventDescriptor>> = msg_send![event, paramDescriptorForKeyword: prdt];
        let (id, why): (u32, Option<u32>) = (msg_send![event, eventID], why.map(|why| msg_send![&*why, enumCodeValue]));
        (id, why) == (oapp, Some(lgit))
    }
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
pub fn offers(s: &State) -> bool {
    !s.login.offered && s.login.status == Some(Status::Disabled) && s.calls.is_mine()
}

pub fn offer(s: &State, k: &Kit) -> Option<El> {
    if !offers(s) {
        return None;
    }
    let button = |label: &str, key: &str, variant| {
        Button::new(label).variant(variant).control_size(ControlSize::Small).build(k).key(key.to_owned())
    };
    let words = "Meety only reminds you of calls while it is running. Open it at login?";
    let words = text(words).font(k.ty.ui).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0);
    let yes = button("Open at login", "login-yes", ButtonVariant::Outline);
    let no = button("Not now", "login-no", ButtonVariant::Ghost).mr(-10.0);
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
    use objc2::class;

    #[test]
    fn knows_a_start_at_login() {
        let code = |code: &[u8; 4]| u32::from_be_bytes(*code);
        let event = |id: &[u8; 4], why: Option<&[u8; 4]>| {
            let (class, target) = (class!(NSAppleEventDescriptor), None::<&NSAppleEventDescriptor>);
            // SAFETY: as in `is_login`; -1 and 0 are "any" and "none".
            unsafe {
                let event: Retained<NSAppleEventDescriptor> = msg_send![class,
                    appleEventWithEventClass: code(b"aevt"), eventID: code(id), targetDescriptor: target,
                    returnID: -1i16, transactionID: 0i32];
                if let Some(why) = why {
                    let why: Retained<NSAppleEventDescriptor> = msg_send![class, descriptorWithEnumCode: code(why)];
                    let () = msg_send![&*event, setParamDescriptor: &*why, forKeyword: code(b"prdt")];
                }
                is_login(&event)
            }
        };
        assert!(event(b"oapp", Some(b"lgit")));
        assert!(!event(b"oapp", None), "the user");
        assert!(!event(b"oapp", Some(b"svit")) && !event(b"rapp", Some(b"lgit")));
    }

    #[test]
    fn a_debug_build_never_touches_the_login_items() {
        assert!(stand_in().is_some() && !may_be_opening());
        assert_eq!(status(), Status::Unsupported);
        assert_eq!(set(true), Ok(Status::Unsupported));
    }
}
