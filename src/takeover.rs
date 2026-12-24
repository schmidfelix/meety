//! Settings of Hex that Meety changes so that both work well together: which ones, how they were before, and the way
//! back. Each is changed only once; if the user changes it again in Hex, that counts.

use std::path::Path;
use std::rc::Rc;
use std::sync::Mutex;

use rune::{El, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use rusqlite::Connection;

use crate::call;
use crate::db;
use crate::hud;
use crate::live::{self, Hex};
use crate::setup;
use crate::ui::{BODY, State, card};

#[derive(Debug, PartialEq)]
pub struct Change {
    pub key: &'static str,
    /// Our setting that remembers it: "on" if Meety changed it, "off" if it was like that already, "user" if the user
    /// has changed it since, which is final. Without it, Meety has not touched it. "trying": it is changing it or
    /// putting it back, and Hex has not confirmed yet. It may have, as an answer can come too late.
    pub note: &'static str,
    /// What Meety needs it to be.
    to: bool,
    what: &'static str,
    why: &'static str,
}

pub const USER: &str = "user";

/// Two indicators or two reminders would be one too many.
pub const INDICATOR: Change = Change {
    key: live::INDICATOR,
    note: "hex_indicator_before",
    to: false,
    what: "Recording indicator",
    why: "Turned off, as the overlay shows the same.",
};
pub const REMINDER: Change = Change {
    key: live::REMINDER,
    note: "hex_reminder_before",
    to: false,
    what: "Reminder of calls",
    why: "Turned off, as Meety reminds you.",
};
/// "Leave me out" needs it.
pub const MUTE: Change = Change {
    key: "labs.meeting_microphone_mute",
    note: "hex_mute_before",
    to: true,
    what: "Mute the microphone while recording",
    why: "Turned on under Labs, for “Leave me out”.",
};
pub const ALL: [&Change; 3] = [&INDICATOR, &REMINDER, &MUTE];

/// Held from reading what the user wants until Hex has it.
pub static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A copy for trying things out must not touch the settings of the real Hex.
pub fn is_trial() -> bool {
    let set = |name| std::env::var_os(name).is_some();
    set("MEETY_DATA_DIR") && !set("MEETY_HEX_DIR")
}

/// Changes it in Hex once and remembers how it was, or puts it back. Nothing before the user has agreed to it on the
/// first page.
pub fn take_over(conn: &Connection, hex: &Hex, change: &Change, on: bool) -> Result<(), String> {
    let text = |e: Box<dyn std::error::Error + Send + Sync>| e.to_string();
    if is_trial() || setup::is_waiting(conn).map_err(text)? {
        return Ok(());
    }
    let Change { key, note, to, .. } = *change;
    match (on, db::setting(conn, note).map_err(text)?) {
        (true, before) if before.as_deref().is_none_or(|b| b == "trying") => {
            let differs = hex.setting(key)? != to;
            if differs {
                // First the note, then the change: the way back must not get lost in between.
                db::set_setting(conn, note, Some("trying")).map_err(text)?;
                hex.set(key, to)?;
            }
            let before = if differs || before.is_some() { "on" } else { "off" };
            db::set_setting(conn, note, Some(before)).map_err(text)?;
        }
        (false, Some(before)) if before != USER => {
            let is_ours = hex.setting(key)? == to;
            let after = (!is_ours && before != "trying").then_some(USER);
            if is_ours && before != "off" {
                db::set_setting(conn, note, Some("trying")).map_err(text)?;
                hex.set(key, !to)?;
            }
            db::set_setting(conn, note, after).map_err(text)?;
        }
        _ => {}
    }
    Ok(())
}

/// The user wants it as it was, so Meety does not change it again.
fn put_back(dir: &Path, hex: &Hex, change: &Change) -> Result<(), String> {
    let _one = ONE_AT_A_TIME.lock();
    let conn = db::open(dir).map_err(|e| e.to_string())?;
    hex.set(change.key, !change.to)?;
    db::set_setting(&conn, change.note, Some(USER)).map_err(|e| e.to_string())
}

/// Leaves the microphone out or takes it back in. The first time, Meety turns on what Hex needs for that.
pub fn mute(dir: &Path, hex: &Hex, id: &str, out: bool) -> Result<(), String> {
    let mut done = hex.mute(id, out);
    if out && done.as_ref().is_err_and(|e| e.code == live::DISABLED) {
        let _one = ONE_AT_A_TIME.lock();
        let conn = db::open(dir).map_err(|e| e.to_string())?;
        take_over(&conn, hex, &MUTE, true)?;
        done = hex.mute(id, out);
    }
    done.map_err(|e| e.message)
}

/// What is different in Hex right now because of Meety.
fn changed(conn: &Connection, hex: &Hex) -> Vec<&'static Change> {
    let ours = |c: &&Change| matches!(db::setting(conn, c.note), Ok(Some(note)) if note != "off" && note != USER);
    ALL.into_iter().filter(ours).filter(|c| hex.setting(c.key).is_ok_and(|now| now == c.to)).collect()
}

/// As the settings page shows it.
#[derive(Default)]
pub struct Changed {
    list: Vec<&'static Change>,
    problem: Option<String>,
}

impl State {
    /// Brings Hex in line with the settings. What it can't do now, it does with the next recording or start.
    pub fn sync_hex(&self) {
        let Some(back) = &self.back else { return };
        let (dir, hex, app) = (back.dir.clone(), back.hex.clone(), back.app.clone());
        std::thread::spawn(move || match db::open(&dir) {
            Ok(conn) => {
                let problem = hud::indicator(&conn, &hex).err();
                let calls = call::sync(&conn, &hex);
                let list = changed(&conn, &hex);
                let dictation = hex.dictation();
                app.update(move |s: &mut State, _| {
                    s.record.hud.problem = problem;
                    s.calls.synced(calls);
                    s.changed.list = list;
                    s.record.hotkey.dictation = dictation;
                });
            }
            Err(e) => eprintln!("Cannot read what to change in Hex: {e}"),
        });
    }

    fn put_back(&mut self, change: &'static Change) {
        self.changed.problem = None;
        let Some(back) = &self.back else { return };
        let (dir, hex, app) = (back.dir.clone(), back.hex.clone(), back.app.clone());
        std::thread::spawn(move || {
            let done = put_back(&dir, &hex, change);
            app.update(move |s: &mut State, _| match done {
                Ok(()) => {
                    s.changed.list.retain(|c| *c != change);
                    s.sync_hex();
                }
                Err(e) => s.changed.problem = Some(e),
            });
        });
    }
}

/// The part of the settings page, if there is anything to show.
pub fn setting(s: &State, k: &Rc<Kit>) -> Option<El> {
    if s.changed.list.is_empty() {
        return None;
    }
    let muted = |s: &str| text(s).font(k.ty.ui).color(k.c.text_muted).wrap();
    let rows = s.changed.list.iter().enumerate().flat_map(|(n, &change)| {
        let button = Button::new("Put back")
            .variant(ButtonVariant::Neutral)
            .control_size(ControlSize::Regular)
            .on_press(move |s: &mut State, _: &mut Tx| s.put_back(change))
            .build(k)
            .key(change.note)
            .label(format!("Put back: {}", change.what));
        let what = text(change.what).font(BODY).color(k.c.text_base).wrap();
        let words = col().grow(1.0).min_w(0.0).child(what).child(muted(change.why));
        let border = (n > 0).then(|| el().w_full().h(1.0).fill(k.c.border_muted));
        let line = row().w_full().px(14.0).py(10.0).gap(12.0).center_y().child(words).child(button);
        border.into_iter().chain([line])
    });
    let problem = s.changed.problem.as_ref().map(|e| muted(&format!("Hex did not take it. {e}")).mt(6.0));
    Some(col().w_full().child(card(k).children(rows)).children(problem))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::tests::{answer, asked, fake};
    use std::fs;

    /// Hex with the switch in Labs in a file and mute depending on it.
    fn labs(name: &str, on: bool) -> Hex {
        let hex = fake(name);
        let cli = hex.cli().unwrap();
        let script = "#!/bin/sh\ncd \"$(dirname \"$0\")\"\necho \"$*\" >> args\ncase \"$*\" in\n\
                      \"settings get\"*) echo '{\"status\":\"settings\",\"settings\":[{\"value\":'$(cat lab)'}]}';;\n\
                      \"settings set\"*) echo $4 > lab; echo '{\"status\":\"done\"}';;\n\
                      *) grep -q true lab && echo '{\"status\":\"done\"}' || { echo \
                      '{\"status\":\"error\",\"code\":\"disabled\"}'; exit 1; };;\nesac\n";
        let new = cli.with_extension("new");
        fs::copy(&cli, &new).unwrap();
        fs::write(&new, script).unwrap();
        fs::rename(&new, &cli).unwrap();
        fs::write(cli.with_file_name("lab"), on.to_string()).unwrap();
        fs::write(cli.with_file_name("args"), "").unwrap();
        hex
    }

    #[test]
    fn leaving_me_out_turns_on_what_it_needs_once() {
        let hex = labs("stumm", false);
        let dir = hex.dir.clone();
        let conn = db::open(&dir).unwrap();
        assert_eq!(mute(&dir, &hex, "7-1", true), Ok(()));
        let (mute_it, key) = ("meetings mute --json --id=7-1\n", MUTE.key);
        let all = format!("{mute_it}settings get {key} --json\nsettings set {key} true --json\n{mute_it}");
        assert_eq!(asked(&hex), all);
        assert_eq!(changed(&conn, &hex), [&MUTE]);

        put_back(&dir, &hex, &MUTE).unwrap();
        assert_eq!(changed(&conn, &hex), [] as [&Change; 0], "put back");
        assert!(mute(&dir, &hex, "7-1", true).unwrap_err().contains("under Labs"));
        assert_eq!(asked(&hex).matches("true --json").count(), 1, "and it stays like that");
    }

    #[test]
    fn a_switch_that_was_on_is_not_ours() {
        let hex = labs("stumm-an", true);
        let conn = db::open(&hex.dir).unwrap();
        assert_eq!(mute(&hex.dir, &hex, "7-1", true), Ok(()));
        assert!(!asked(&hex).contains("settings"));
        take_over(&conn, &hex, &MUTE, true).unwrap();
        assert_eq!(changed(&conn, &hex), [] as [&Change; 0]);
        take_over(&conn, &hex, &MUTE, false).unwrap();
        assert!(!asked(&hex).contains("set "), "so it stays on");
    }

    #[test]
    fn what_the_user_changed_in_hex_stays() {
        // Whether Meety changed it or it was like that before.
        for before in [false, true] {
            let hex = labs(&format!("wille-{before}"), before);
            let conn = db::open(&hex.dir).unwrap();
            let take = |on| take_over(&conn, &hex, &INDICATOR, on).unwrap();
            hex.set(INDICATOR.key, before).unwrap();
            take(true);
            take(false);
            assert_eq!(hex.setting(INDICATOR.key), Ok(before), "nobody else touched it");
            take(true);
            hex.set(INDICATOR.key, true).unwrap();
            for on in [false, true, false, true] {
                take(on);
                assert_eq!(hex.setting(INDICATOR.key), Ok(true), "for good");
            }
        }
    }

    #[test]
    fn putting_back_that_was_cut_short_is_not_the_user() {
        let hex = labs("abgebrochen", true);
        let conn = db::open(&hex.dir).unwrap();
        db::set_setting(&conn, INDICATOR.note, Some("trying")).unwrap();
        take_over(&conn, &hex, &INDICATOR, false).unwrap();
        assert_eq!(db::setting(&conn, INDICATOR.note).unwrap(), None);
        take_over(&conn, &hex, &INDICATOR, true).unwrap();
        assert_eq!(hex.setting(INDICATOR.key), Ok(false));
    }

    #[test]
    fn a_hex_that_refuses_changes_nothing() {
        let hex = fake("stumm-nein");
        answer(&hex, 1, r#"{"status":"error","code":"unknown-setting","message":"unknown"}"#);
        let conn = db::open(&hex.dir).unwrap();
        assert!(take_over(&conn, &hex, &MUTE, true).unwrap_err().contains("unknown"));
        assert!(!asked(&hex).contains("|set|"));
        assert_eq!(db::setting(&conn, MUTE.note).unwrap(), None);
    }
}
