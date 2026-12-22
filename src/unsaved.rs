//! What the user wrote and the database does not have yet. It stays here until it is written: whatever is loaded in
//! the meantime gives way to it, a failed write is tried again, and quitting waits for it.

use std::collections::BTreeMap;
use std::sync::mpsc::channel;

use rune::{El, QuitResponse, Tx};
use rune_kit::{Callout, Kit};
use rusqlite::Connection;

use crate::db::{self, Result};
use crate::filing::{self, Field};
use crate::ui::State;
use crate::{jobs, live};

/// Tries again this long after a failed write.
const RETRY_SECONDS: f64 = 5.0;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    /// Of the meeting with this id.
    Title(String),
    Summary(String),
    Notes(String),
    /// Key of a setting; without a value it returns to the default.
    Setting(&'static str),
    /// Of the folder with this id.
    Folder(i64, Field),
}

struct Change {
    value: Option<String>,
    /// Tells the result of this write from that of an earlier one.
    number: u64,
    error: Option<String>,
}

#[derive(Default)]
pub struct Unsaved {
    changes: BTreeMap<Place, Change>,
    count: u64,
    retry_at: Option<f64>,
    /// The user was told that quitting would lose something.
    warned: bool,
}

impl Unsaved {
    /// `None`: the database is up to date.
    pub fn value(&self, place: &Place) -> Option<&Option<String>> {
        self.changes.get(place).map(|c| &c.value)
    }

    /// Everything about these meetings.
    pub fn about(&self, ids: &[String]) -> Vec<(Place, Option<String>)> {
        let mine = |place: &Place| match place {
            Place::Title(id) | Place::Summary(id) | Place::Notes(id) => ids.contains(id),
            Place::Setting(_) | Place::Folder(..) => false,
        };
        self.changes.iter().filter(|(place, _)| mine(place)).map(|(p, c)| (p.clone(), c.value.clone())).collect()
    }

    pub fn forget(&mut self, places: &[(Place, Option<String>)]) {
        self.changes.retain(|place, _| !places.iter().any(|(p, _)| p == place));
    }
}

pub fn write(conn: &mut Connection, place: &Place, value: Option<&str>) -> Result<()> {
    match place {
        Place::Title(id) => db::rename_meeting(conn, id, value.unwrap_or_default()),
        Place::Summary(id) => db::save_summary(conn, id, value.unwrap_or_default()),
        Place::Notes(id) => live::save_notes(conn, id, value.unwrap_or_default()),
        Place::Setting(key) => db::set_setting(conn, key, value),
        Place::Folder(id, field) => filing::set_field(conn, *id, *field, value),
    }
}

impl State {
    /// Writes a change of the user and does not let go of it before that has worked.
    pub fn keep(&mut self, place: Place, value: Option<String>) {
        self.unsaved.count += 1;
        let change = Change { value, number: self.unsaved.count, error: None };
        self.unsaved.changes.insert(place.clone(), change);
        self.write_then(place, |_| Ok(()));
    }

    /// Writes the change, if there is one, and then runs `then` on the writer. If the change can’t be written, `then`
    /// does not run, as it would work with the old state.
    pub fn write_then(&mut self, place: Place, then: impl FnOnce(&mut Connection) -> Result<()> + Send + 'static) {
        let Some(back) = &self.back else { return };
        let app = back.app.clone();
        let change = self.unsaved.changes.get(&place).map(|c| (c.number, c.value.clone()));
        // A second write from behind could undo what `then` does.
        self.unsaved.retry_at = None;
        back.store.run(move |conn| {
            let saved = change.as_ref().map_or(Ok(()), |(_, value)| write(conn, &place, value.as_deref()));
            let (saved, rest) = match saved {
                Ok(()) => (None, then(conn).err().map(|e| e.to_string())),
                Err(e) => (Some(e.to_string()), None),
            };
            let number = change.map(|(number, _)| number);
            app.update(move |s: &mut State, tx: &mut Tx| {
                s.written(&place, number, saved, tx);
                if let Some(e) = rest {
                    s.failed(e, tx);
                }
            });
        });
    }

    /// The notes and the title written for `from` now belong to `to`.
    pub fn move_unsaved(&mut self, from: &str, to: &str) {
        for place in [Place::Title, Place::Notes] {
            if let Some(change) = self.unsaved.changes.remove(&place(from.to_owned())) {
                self.keep(place(to.to_owned()), change.value);
            }
        }
    }

    fn written(&mut self, place: &Place, number: Option<u64>, error: Option<String>, tx: &mut Tx) {
        match self.unsaved.changes.get_mut(place).filter(|c| Some(c.number) == number) {
            Some(change) if error.is_some() => {
                change.error = error;
                // The request for a new version did not go out either.
                if let Place::Summary(id) = place
                    && self.asked.remove(id)
                {
                    self.reload();
                }
            }
            Some(_) => _ = self.unsaved.changes.remove(place),
            None => {}
        }
        if self.unsaved.changes.values().any(|c| c.error.is_some()) {
            let at = tx.clock() + RETRY_SECONDS;
            self.unsaved.retry_at = Some(at);
            tx.wake_at(at);
        } else {
            self.unsaved.warned = false;
        }
    }

    /// Runs every frame, for trying again after a pause.
    pub fn retry(&mut self, now: f64) {
        if self.unsaved.retry_at.take_if(|at| now >= *at).is_none() {
            return;
        }
        let failed = self.unsaved.changes.iter().filter(|(_, c)| c.error.is_some());
        for place in failed.map(|(place, _)| place.clone()).collect::<Vec<_>>() {
            self.write_then(place, |_| Ok(()));
        }
    }

    /// Writes everything that is still open and waits for it. `false`: something could not be written.
    pub fn settle(&mut self) -> bool {
        self.keep_early();
        self.save();
        self.save_template();
        let Some(back) = &self.back else { return true };
        let open: Vec<_> = self.unsaved.changes.iter().map(|(place, c)| (place.clone(), c.value.clone())).collect();
        let (tx, rx) = channel();
        back.store.run(move |conn| {
            for (place, value) in open {
                let _ = tx.send((write(conn, &place, value.as_deref()).map_err(|e| e.to_string()), place));
            }
        });
        // Ends once the job is done; also waits for everything the writer had to do before.
        while let Ok((result, place)) = rx.recv_timeout(jobs::PATIENCE) {
            match result {
                Ok(()) => _ = self.unsaved.changes.remove(&place),
                Err(e) => {
                    if let Some(change) = self.unsaved.changes.get_mut(&place) {
                        change.error = Some(e);
                    }
                }
            }
        }
        self.unsaved.changes.is_empty()
    }

    /// Quitting would lose what can’t be written, so the first attempt only says so. The second one goes through.
    pub fn may_quit(&mut self, tx: &mut Tx) -> QuitResponse {
        if self.settle() || std::mem::replace(&mut self.unsaved.warned, true) {
            return QuitResponse::Quit;
        }
        for change in self.unsaved.changes.values_mut() {
            change.error.get_or_insert_with(|| "The database is busy.".into());
        }
        let at = tx.clock() + RETRY_SECONDS;
        self.unsaved.retry_at = Some(at);
        tx.wake_at(at);
        // The window may be closed, and it has the notice.
        self.show_window();
        QuitResponse::Defer
    }
}

/// Stays until everything is written.
pub fn notice(s: &State, k: &Kit) -> Option<El> {
    let failed = s.unsaved.changes.iter().find_map(|(place, c)| Some((place, c.error.as_ref()?)));
    let (place, error) = failed?;
    let title = |id: &str| s.meetings.iter().find(|m| m.id == id).map_or("", |m| m.title.as_str()).to_owned();
    let what = match place {
        Place::Title(id) => format!("The title of “{}”", title(id)),
        Place::Summary(id) => format!("Your text in “{}”", title(id)),
        Place::Notes(_) => "Your notes".into(),
        Place::Setting(_) => "Your settings".into(),
        Place::Folder(..) => "What you changed about the folder".into(),
    };
    let quit = if s.unsaved.warned { "Quit again to leave without it." } else { "Quitting now would lose it." };
    let callout = Callout::danger()
        .title(format!("{what} can’t be saved right now"))
        .description(format!("Meety has kept it and tries again every few seconds. {quit} ({error})"));
    Some(callout.build(k).key("unsaved"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manage::Pick;
    use crate::ui::tests::{opened, wait, write as type_text};

    fn doc(s: &State) -> &str {
        s.open.as_ref().map_or("", |o| &o.doc.text)
    }

    /// Every write fails, as with a full disk.
    #[test]
    fn a_failed_save_is_kept_shown_and_tried_again() {
        let (mut rt, dir, _say) = opened("unsaved", "Text");
        let conn = db::open(&dir).unwrap();
        let fail = "CREATE TRIGGER full BEFORE UPDATE ON summaries BEGIN SELECT RAISE(ABORT, 'disk full'); END;";
        conn.execute_batch(fail).unwrap();
        type_text(&mut rt, "MINE ");
        rt.update(|s, _| s.close());
        wait(&mut rt, |s| s.unsaved.changes.values().any(|c| c.error.is_some()));
        assert!(rt.find("unsaved").is_some(), "shown on the home page");

        // Opened again it is there, and further changes build on it.
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| doc(s).contains("MINE"));
        assert!(rt.find("unsaved").is_some(), "and in the meeting");
        type_text(&mut rt, "STILL ");
        rt.update(|s, _| s.close());

        let mut quit = None;
        rt.update(|s, tx| quit = Some(s.may_quit(tx)));
        assert!(matches!(quit, Some(QuitResponse::Defer)), "the first attempt to quit warns");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("unsaved").is_some());

        conn.execute_batch("DROP TRIGGER full").unwrap();
        // By itself, after the pause.
        for _ in 0..400 {
            rt.frame(1.0 / 60.0);
        }
        wait(&mut rt, |s| s.unsaved.changes.is_empty());
        assert!(rt.find("unsaved").is_none());
        let html = db::summary(&conn, "m1").unwrap().html.unwrap();
        assert!(html.contains("MINE") && html.contains("STILL"), "{html}");
        rt.update(|s, tx| quit = Some(s.may_quit(tx)));
        assert!(matches!(quit, Some(QuitResponse::Quit)));
    }

    #[test]
    fn quitting_right_after_a_failure_still_saves() {
        let (mut rt, dir, _say) = opened("unsaved-quit", "Text");
        let conn = db::open(&dir).unwrap();
        let fail = "CREATE TRIGGER full BEFORE UPDATE ON summaries BEGIN SELECT RAISE(ABORT, 'disk full'); END;";
        conn.execute_batch(fail).unwrap();
        type_text(&mut rt, "MINE ");
        rt.update(|s, _| s.close());
        wait(&mut rt, |s| s.unsaved.changes.values().any(|c| c.error.is_some()));
        conn.execute_batch("DROP TRIGGER full").unwrap();
        rt.update(|s, _| s.quit());
        assert!(db::summary(&conn, "m1").unwrap().html.unwrap().contains("MINE"));
    }

    #[test]
    fn closing_the_window_saves_at_once_and_keeps_what_fails() {
        let (mut rt, dir, _say) = opened("closed-window", "Text");
        let conn = db::open(&dir).unwrap();
        let html = || db::summary(&conn, "m1").unwrap().html.unwrap();
        type_text(&mut rt, "FIRST ");
        rt.update(|s, tx| {
            s.pick(Pick::Folder, vec!["m1".into()], None, tx);
            assert!(s.floating());
            s.window_closed();
        });
        rt.state.back.as_ref().unwrap().store.flush();
        assert!(html().contains("FIRST"), "without waiting for the pause in typing");
        assert!(!rt.state.floating() && rt.state.open.is_some(), "same page, nothing above it");

        let fail = "CREATE TRIGGER full BEFORE UPDATE ON summaries BEGIN SELECT RAISE(ABORT, 'disk full'); END;";
        conn.execute_batch(fail).unwrap();
        type_text(&mut rt, "SECOND ");
        rt.update(|s, _| s.window_closed());
        wait(&mut rt, |s| s.unsaved.changes.values().any(|c| c.error.is_some()));
        assert!(doc(&rt.state).contains("SECOND"));
        conn.execute_batch("DROP TRIGGER full").unwrap();
        for _ in 0..400 {
            rt.frame(1.0 / 60.0);
        }
        wait(&mut rt, |s| s.unsaved.changes.is_empty());
        assert!(html().contains("SECOND"));
    }
}
