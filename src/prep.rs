//! The page of an event that has not been recorded yet: what to know from earlier meetings, and the user's notes to
//! prepare it. The notes belong to the event and never join a recording that is not certain to be its own.

use std::rc::Rc;

use rune::{Block, El, Tx, col, icon, row, text};

use rune_kit::{Button, ButtonVariant, ControlSize, Kit, glyphs};
use rusqlite::{Connection, OptionalExtension};

use crate::briefing::{self, Upcoming};
use crate::calendar::{self, Assignment, Event, Reply};
use crate::chat::Scope;
use crate::db::{Meeting, Result};
use crate::detail::{self, DOC, Open};
use crate::live::{self, Loose, Status};
use crate::ui::State;
use crate::{ai, filing, folder, gate, manage, summary, today};

/// A recording that starts this much earlier than planned may still be the one of the event.
const EARLY: i64 = 15 * 60 * 1000;

// For the AI

/// The event these notes are for, as long as it is not over.
pub fn upcoming(conn: &Connection, notes: &str) -> Result<Option<Upcoming>> {
    let sql = "SELECT event_id FROM notes WHERE id = ?1";
    let event: Option<String> = conn.query_row(sql, [notes], |r| r.get(0)).optional()?.flatten();
    briefing::of_event(conn, event.as_deref().or(live::event_of(notes)).unwrap_or_default())
}

pub fn for_ai(event: Option<&Upcoming>, notes: Option<&live::Notes>) -> String {
    let about = event.map(|u| format!("{}\n{}", briefing::about_event(&u.event), u.when_and_day()));
    let mut input = "This chat helps to prepare one event.\n".to_owned();
    input += &ai::block("event", about.as_deref().unwrap_or("(over)"));
    if event.is_none_or(|u| u.meetings.is_empty()) {
        input += "It has no earlier meetings to look into.\n";
    }
    let notes = notes.map(|n| summary::markdown(&n.html)).filter(|n| !n.trim().is_empty());
    input + &notes.map_or(String::new(), |n| ai::block("notes", &n))
}

// State

impl State {
    /// Notes written for this event, no matter whether it is being recorded by now.
    pub fn notes_for(&self, event: &Event) -> Option<&Loose> {
        self.record.loose.iter().find(|l| !live::is_draft(&l.id) && l.event.as_ref().is_some_and(|e| event.is(&e.id)))
    }

    /// These notes for an event still need a recording, maybe because the first one failed.
    fn waits(&self, l: &Loose) -> bool {
        live::is_event(&l.id) || self.record.has_failed(&l.id)
    }

    /// What a click on the event opens: its meeting, else its recording, else its notes, which may not exist yet.
    fn page_of(&self, event: &Event) -> String {
        let meeting = self.meetings.iter().find(|m| m.event.as_ref().is_some_and(|e| event.is(e)));
        let recorded = self.today.recorded.iter().find(|(e, id)| event.is(e) && self.record.is_busy(id));
        meeting
            .map(|m| &m.id)
            .or(recorded.map(|(_, id)| id))
            .or(self.notes_for(event).map(|l| &l.id))
            .cloned()
            .unwrap_or_else(|| live::event_notes(&event.id))
    }

    /// The coming event this page is about.
    pub fn event_of(&self, page: &str) -> Option<&Upcoming> {
        let own = |u: &&Upcoming| live::event_of(page).is_some_and(|e| u.event.is(e));
        let mut list = self.today.list.iter();
        list.clone().find(own).or_else(|| list.find(|u| self.page_of(&u.event) == page))
    }

    /// The column with the transcript is open.
    pub fn shows_transcript(&self) -> bool {
        self.transcript_open && self.open.is_some() && self.why_no_transcript().is_none()
    }

    /// Why this page can’t have one.
    pub fn why_no_transcript(&self) -> Option<&'static str> {
        let id = &self.open.as_ref()?.id;
        if live::is_event(id) {
            return Some("Available once it is recorded");
        }
        let m = self.meetings.iter().find(|m| m.id == *id)?;
        m.from_notes.then_some("This meeting was not recorded")
    }

    pub fn open_event(&mut self, event: &Event, tx: &mut Tx) {
        let page = self.page_of(event);
        self.open_recording(page, tx);
    }

    /// The page follows the calendar and the briefing. An event that is over or gone stays on it as it was.
    pub fn refresh_event(&mut self) {
        let Some(open) = &self.open else { return };
        let now = match &open.event {
            Some(old) => self.today.list.iter().find(|u| u.event.is(&old.event.id)),
            None => self.event_of(&open.id),
        };
        if let Some(now) = now.cloned()
            && let Some(open) = &mut self.open
        {
            open.event = Some(Box::new(now));
        }
    }

    /// Notes just saved for an event also say which one it is, for when it is over.
    pub fn plan_notes(&self) {
        let (Some(open), Some(back)) = (&self.open, &self.back) else { return };
        let Some(event) = open.event.as_ref().map(|u| u.event.clone()).filter(|_| live::is_event(&open.id)) else {
            return;
        };
        let id = open.id.clone();
        back.store.run(move |conn| {
            // `briefing::watch` does it as well, up to a minute later.
            if let Err(e) = live::plan(conn, &id, &event) {
                eprintln!("Cannot record the event of the notes: {e}");
            }
        });
    }

    /// The notes of an event now are those of a recording. The page and its chat stay.
    pub fn adopted(&mut self, notes: &str, recording: &str) {
        let planned = self.record.loose.iter().find(|l| l.id == notes).and_then(|l| Some(l.event.as_ref()?.id.clone()));
        if let Some(event) = live::event_of(notes).map(str::to_owned).or(planned) {
            self.today.recorded.insert(event, recording.to_owned());
        }
        let event = self.event_of(notes).cloned().map(Box::new);
        if let Some(open) = self.open.as_mut().filter(|o| o.id == notes || o.id == recording) {
            open.event = open.event.take().or(event);
        }
        self.record.loose.retain(|l| l.id != notes);
        self.move_chats(&Scope::Meeting(notes.to_owned()), Scope::Meeting(recording.to_owned()));
    }

    /// Hex began to record by itself. Only if the recording has the name of an event as well as its time, the notes
    /// for it join without asking. Never those for another day.
    pub fn join_event(&mut self, tx: &mut Tx) {
        let Some(r) = self.record.current.as_ref().filter(|r| r.status == Status::Recording) else { return };
        let (Some(title), true) = (&r.title, self.record.starting.is_none()) else { return };
        let events: Vec<Event> = self.today.list.iter().filter(|u| u.day.is_none()).map(|u| u.event.clone()).collect();
        let recording = calendar::Recording { start_ms: r.started_at_ms, duration_ms: None, title, app: None };
        let Assignment::Sure(event) = calendar::assign(&recording, &events) else { return };
        if !calendar::names(title, &event.title) {
            return;
        }
        // They may have joined already, and the list is from right before.
        let joined = |l: &Loose, e: &live::Planned| {
            self.today.recorded.get(live::event_of(&l.id).unwrap_or(&e.id)) == Some(&r.id)
        };
        let fits = |l: &Loose, e: &live::Planned| allowed(e, &r.id) && !joined(l, e);
        let waiting = |l: &&Loose| self.waits(l) && l.event.as_ref().is_some_and(|e| fits(l, e));
        if let Some(notes) = self.notes_for(event).filter(waiting).map(|l| l.id.clone()) {
            let id = r.id.clone();
            self.adopt(&notes, id, tx);
        }
    }

    /// The user said so.
    fn use_notes(&mut self, notes: &str, recording: String, tx: &mut Tx) {
        self.adopt(notes, recording.clone(), tx);
        let over = self.meetings.iter().any(|m| m.id == recording);
        if let Some(open) = self.open.as_mut().filter(|_| over) {
            open.wanted = Some(true);
        }
    }

    fn leave_notes(&mut self, notes: String, recording: String, tx: &mut Tx) {
        tx.instant();
        self.calls.passed_over.take_if(|(id, _)| *id == notes);
        let of = self.record.loose.iter_mut().find(|l| l.id == notes);
        if let Some(event) = of.and_then(|l| l.event.as_mut()) {
            event.not_for.push(recording.clone());
        }
        self.change(move |conn| live::set_not_for(conn, &notes, &recording), |_, (), _| {});
    }

    /// Puts a point of the briefing below the notes. From then on, it is the user's text.
    fn take_point(&mut self, point: &str, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let doc = &mut open.doc;
        doc.set_caret(doc.text.len());
        // Always a line of its own below what is written, wherever the caret was; the next words get their own as well.
        if !doc.text.rsplit('\n').next().unwrap_or_default().trim().is_empty() {
            doc.insert("\n");
        }
        if !matches!(doc.current_block(), Block::Bullet(_)) {
            doc.toggle_block(Block::Bullet(0));
        }
        doc.insert(point);
        doc.insert("\n");
        self.doc_edited(tx);
        tx.focus(DOC, false);
    }
}

fn allowed(event: &live::Planned, recording: &str) -> bool {
    !event.not_for.iter().any(|id| id == recording)
}

/// Notes and the recording on this page or going on that may belong together, but nobody can be sure. Their title is
/// only for the page of the recording.
fn maybe(s: &State, open: &Open, m: Option<&Meeting>) -> Option<(String, Option<String>, String)> {
    let current = s.record.current.as_ref().filter(|r| r.status != Status::Transcribing);
    let title = |l: &Loose| Some(crate::record::loose_title(l));
    if let Some((notes, recording)) = &s.calls.passed_over {
        let here = *notes == open.id && current.is_some_and(|r| r.id == *recording) && !open.is_blank();
        let there = || s.record.loose.iter().find(|l| l.id == *notes && open.id == *recording);
        if here || there().is_some() {
            return Some((notes.clone(), there().and_then(title), recording.clone()));
        }
    }
    let (id, start) = match m {
        Some(m) => (&m.id, m.started_at_ms),
        None => current.filter(|r| r.id == open.id || live::is_event(&open.id)).map(|r| (&r.id, r.started_at_ms))?,
    };
    let fits = |l: &&Loose| {
        let Some(e) = l.event.as_ref().filter(|e| s.waits(l) && allowed(e, id)) else { return false };
        match m.and_then(|m| m.event.as_ref()) {
            Some(event) => *event == e.id,
            None => !m.is_some_and(|m| m.event_by_user) && start >= e.start_ms - EARLY && start < e.end_ms,
        }
    };
    let own = |l: &&Loose| !live::is_event(&open.id) || l.id == open.id;
    let distance = |l: &&Loose| l.event.as_ref().map(|e| e.start_ms.abs_diff(start));
    let notes = s.record.loose.iter().filter(own).filter(fits).min_by_key(distance)?;
    Some((notes.id.clone(), title(notes).filter(|_| !live::is_event(&open.id)), id.clone()))
}

// Views

pub fn ask_hint(open: &Open) -> &'static str {
    match &open.event {
        Some(u) if live::is_event(&open.id) && !u.meetings.is_empty() => "Ask about the earlier meetings…",
        _ => "Ask about this meeting…",
    }
}

/// The line below the title: when, folder and people.
pub fn meta(s: &State, open: &Open, width: f32, k: &Kit) -> Option<El> {
    let u = open.event.as_ref()?;
    let label = |words: String| text(words).font(k.ty.ui).color(k.c.text_muted);
    let folder = s.folder(u.folder).map(|f| {
        let mark = folder::mark(f, 14.0, false, k.c.icon_muted, k);
        row().gap(6.0).center_y().min_w(0.0).max_w(200.0).child(mark).child(label(f.name.clone()).truncate().shrink())
    });
    let guests = u.event.attendees.iter().filter(|a| !a.is_me && a.reply != Reply::Declined);
    let guests: Vec<String> =
        guests.filter_map(|a| a.name.as_ref().or(a.email.as_ref())).map(|raw| filing::guest(raw).0).collect();
    let named = if width < 420.0 { 1 } else { 3 };
    let more = guests.len().saturating_sub(named);
    let mut names = guests[..guests.len().min(named)].join(", ");
    if more > 0 {
        names += &format!(" +{more}");
    }
    let people = (!names.is_empty()).then(|| label(names).truncate().shrink().min_w(0.0));
    let day = u.day.as_ref().map(|day| manage::short_day(day, true) + ", ");
    let when = day.unwrap_or_default() + &u.when;
    let line = row().key("meta").w_full().gap(14.0).pt(7.0).pb(2.0).center_y().child(label(when).nowrap());
    Some(line.children(folder).children(gate::sign_of(s, &open.id, k)).children(people))
}

/// What is known from earlier meetings. Never part of the notes: it may change until the event begins.
pub fn briefing(s: &State, open: &Open, width: f32, k: &Rc<Kit>) -> Option<El> {
    let u = open.event.as_ref()?;
    let points = today::points(u).iter().enumerate().map(|(i, p)| {
        let words = today::wording(p).to_owned();
        let taken = open.doc.text.contains(&words);
        let (glyph, label) =
            if taken { (&glyphs::CHECK, "In your notes") } else { (&glyphs::PLUS, "Add to your notes") };
        let add = manage::small(glyph, label, &format!("take-{i}"), k).mt(3.0);
        let add = match taken {
            true => add.focusable(false),
            false => add.on_press(move |s: &mut State, tx: &mut Tx| s.take_point(&words, tx)),
        };
        let line = today::point(s, u, i, p, width < 420.0, k).grow(1.0).min_w(0.0);
        row().w_full().gap(6.0).items_start().child(line).child(add).key(format!("known-{i}"))
    });
    let mut points: Vec<El> = points.collect();
    let earlier = u.meetings.iter().filter_map(|id| s.meetings.iter().find(|m| m.id == *id));
    let earlier = earlier.take(if width < 420.0 { 1 } else { 3 }).map(|m| {
        let id = m.id.clone();
        let day = text(manage::short_day(&m.day, false)).font(k.ty.ui).color(k.c.text_muted).nowrap();
        let title = text(m.title.clone()).font(k.ty.ui).color(k.c.text_base).truncate().shrink();
        manage::pressed_chip(row().child(title).child(day), false, k)
            .min_w(0.0)
            .shrink()
            .key(format!("earlier-{id}"))
            .help("Open this earlier meeting")
            .on_press(move |s: &mut State, tx: &mut Tx| s.open(id.clone(), None, tx))
    });
    let mut earlier: Vec<El> = earlier.collect();
    if points.is_empty() && earlier.is_empty() {
        return None;
    }
    // In a low window the notes would be out of sight.
    let folded = s.height.get() < today::LOW && !open.briefed && points.len() > 1;
    let more = folded.then(|| {
        let label = text(format!("{} more", points.len() - 1)).font(k.ty.ui).color(k.c.text_muted);
        points.truncate(1);
        earlier.clear();
        let chip = manage::pressed_chip(row().child(label), false, k).key("briefing-more");
        row().w_full().ml(-8.0).child(chip.on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            if let Some(open) = &mut s.open {
                open.briefed = true;
            }
        }))
    });
    let head = text("From earlier meetings").font(k.ty.ui_medium).color(k.c.text_muted).role("heading");
    let links = (!earlier.is_empty()).then(|| row().w_full().ml(-8.0).gap(2.0).children(earlier));
    // Its words line up with the title, the surface reaches beyond.
    let block = col().key("briefing").mx(-14.0).gap(2.0).px(14.0).py(10.0).mb(16.0).radius(12.0).fill(k.c.layer_02);
    Some(block.child(head).children(points).children(more).children(links))
}

/// `offer` has something to ask.
pub fn asks(s: &State, open: &Open, m: Option<&Meeting>) -> bool {
    maybe(s, open, m).is_some() || m.is_some_and(|m| to_join(s, m).is_some())
}

/// Asks quietly where notes for an event belong, or those another recording got ahead of.
pub fn offer(s: &State, open: &Open, m: Option<&Meeting>, k: &Kit) -> Option<El> {
    let Some((notes, title, recording)) = maybe(s, open, m) else { return offer_to_join(s, m?, k) };
    let button = |label: &str, key: &str, variant| {
        Button::new(label).variant(variant).control_size(ControlSize::Regular).build(k).key(key.to_owned())
    };
    let words = match title {
        None => "Hex is recording. Do these notes belong to it?".to_owned(),
        Some(title) => format!("Use your notes for “{title}”?"),
    };
    let (id, of) = (notes.clone(), recording.clone());
    let accept = button("Use notes", "use-notes", ButtonVariant::Neutral)
        .on_press(move |s: &mut State, tx: &mut Tx| s.use_notes(&id, of.clone(), tx));
    let decline = button("No", "leave-notes", ButtonVariant::GhostMuted)
        .on_press(move |s: &mut State, tx: &mut Tx| s.leave_notes(notes.clone(), recording.clone(), tx));
    Some(question(&words, accept, decline, k))
}

fn question(words: &str, accept: El, decline: El, k: &Kit) -> El {
    let mark = icon(&crate::detail::NOTES, 14.0).color(k.c.icon_muted);
    let buttons = row().gap(4.0).child(accept).child(decline);
    detail::notice(mark, detail::sentence(words, k), Some(buttons)).key("offer")
}

fn to_join<'a>(s: &'a State, m: &Meeting) -> Option<&'a Meeting> {
    s.meetings.iter().find(|n| n.recording.as_ref().is_some_and(|r| n.id == m.id || *r == m.id))
}

/// The same for notes that are a meeting by now, on its page and on that of the recording.
fn offer_to_join(s: &State, m: &Meeting, k: &Kit) -> Option<El> {
    let notes = to_join(s, m)?;
    let words = match notes.id == m.id {
        true => "There is a recording of this event. Add these notes to it?",
        false => "Add your notes from this meeting?",
    };
    let button = |label: &str, variant| Button::new(label).variant(variant).control_size(ControlSize::Regular).build(k);
    let (id, recording) = (notes.id.clone(), notes.recording.clone()?);
    let of = (id.clone(), recording.clone());
    let accept = button("Add notes", ButtonVariant::Neutral)
        .key("join-notes")
        .on_press(move |s: &mut State, tx: &mut Tx| s.join_recording(of.0.clone(), of.1.clone(), tx));
    let decline =
        button("No", ButtonVariant::GhostMuted).key("keep-apart").on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            let (id, recording) = (id.clone(), recording.clone());
            s.meetings.iter_mut().filter(|n| n.id == id).for_each(|n| n.recording = None);
            s.change(move |conn| live::set_not_for(conn, &id, &recording), |_, (), _| {});
        });
    Some(question(words, accept, decline, k))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::db;
    use crate::live::Recording;
    use crate::manage::Place;
    use crate::record::{now, tests::cli};
    use crate::ui::tests::{opened, wait, write};
    use rune::Runtime;
    use std::path::Path;

    /// Two events, the first with a point from an earlier meeting: one is on, the other begins in three hours.
    fn events() -> Vec<Upcoming> {
        let mut list = vec![today::tests::upcoming("a", "One thing"), today::tests::upcoming("b", "")];
        for (u, (title, hours)) in list.iter_mut().zip([("Nordwind weekly", 0), ("Kiesel offer", 3)]) {
            u.event.title = title.into();
            u.event.start_ms = now() + hours * 3_600_000 - 60_000;
            u.event.end_ms = u.event.start_ms + 1_800_000;
            u.event.link = Some("https://meet.google.com/x".into());
        }
        list
    }

    pub fn start(name: &str) -> (Runtime<State>, std::path::PathBuf) {
        let (mut rt, dir, _say) = opened(name, "Text");
        cli(&dir, r#"{"status":"done","changed":true,"id":"r1"}"#);
        rt.update(|s, tx| {
            s.go(Place::All, tx);
            s.set_today(events());
        });
        rt.frame(1.0 / 60.0);
        (rt, dir)
    }

    pub fn tap(rt: &mut Runtime<State>, key: &str) {
        rt.frame(1.0 / 60.0);
        assert!(rt.find(key).is_some(), "{key} is not there");
        rt.click(key);
        rt.frame(1.0 / 60.0);
    }

    /// Notes for the first event, saved, and back to the home page.
    fn prepared(rt: &mut Runtime<State>) {
        tap(rt, "event-a");
        write(rt, "Ask for the price");
        rt.update(|s, tx| s.back(tx));
        wait(rt, |s| s.record.loose.len() == 1 && s.record.loose[0].event.is_some());
    }

    fn hex(rt: &mut Runtime<State>, id: &str, title: Option<&str>, status: Status) {
        let r = Recording { id: id.into(), title: title.map(Into::into), started_at_ms: now(), status };
        rt.update(|s, tx| s.recorded(live::Event::Changed(r), tx));
        rt.frame(1.0 / 60.0);
        rt.state.back.as_ref().unwrap().store.flush();
        rt.frame(1.0 / 60.0);
    }

    fn page(s: &State) -> (&str, &str) {
        s.open.as_ref().map_or(("", ""), |o| (&o.id, &o.doc.text))
    }

    fn rows(dir: &Path) -> Vec<(String, String, Option<String>)> {
        let conn = db::open(dir).unwrap();
        let mut q = conn.prepare("SELECT id, html, prep FROM notes ORDER BY id").unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(rusqlite::Result::unwrap).collect()
    }

    #[test]
    fn prepares_an_event_and_records_it_on_the_same_page() {
        let (mut rt, dir) = start("prep-record");
        tap(&mut rt, "event-a");
        assert_eq!(page(&rt.state), ("event-a", ""));
        assert_eq!(rt.state.open.as_ref().unwrap().title(), "Nordwind weekly");
        assert!(rt.find("point-a-0").is_some() && rt.find("offer").is_none());
        // Low: only the first point, so that there is room for the notes.
        rt.set_viewport((480.0, 400.0), 1.0);
        rt.update(|s, _| {
            let mut list = events();
            let second = list[0].points[0].clone();
            list[0].points.push(second);
            s.set_today(list);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("known-0").is_some() && rt.find("known-1").is_none());
        tap(&mut rt, "briefing-more");
        assert!(rt.find("known-1").is_some() && rt.find("briefing-more").is_none());
        rt.set_viewport((1080.0, 720.0), 1.0);
        rt.update(|s, _| s.set_today(events()));
        rt.update(|s, tx| s.back(tx));
        rt.state.back.as_ref().unwrap().store.flush();
        assert!(rows(&dir).is_empty(), "only opened");

        prepared(&mut rt);
        assert!(rt.find("notes/event-a").is_none(), "with its event, not in the list as well");
        tap(&mut rt, "event-a");
        wait(&mut rt, |s| page(s).1 == "Ask for the price");
        tap(&mut rt, "take-0");
        assert_eq!(page(&rt.state).1, "Ask for the price\nOne thing\n");
        // The briefing changes, the notes do not.
        rt.update(|s, _| {
            let mut list = events();
            list[0].points[0].text = "Another thing".into();
            s.set_today(list);
        });
        assert_eq!(page(&rt.state).1, "Ask for the price\nOne thing\n");
        assert_eq!(rt.state.open.as_ref().unwrap().event.as_ref().unwrap().points[0].text, "Another thing");

        rt.update(|s, tx| _ = s.ask_for("What was open?".into(), tx));
        tap(&mut rt, "record");
        wait(&mut rt, |s| page(s).0 == "r1");
        rt.state.back.as_ref().unwrap().store.flush();
        write(&mut rt, "!");
        rt.update(|s, _| s.save());
        rt.state.back.as_ref().unwrap().store.flush();
        let rows = rows(&dir);
        assert_eq!((rows.len(), &*rows[0].0), (1, "r1"));
        let words = |html: &str| crate::summary::plain(html).split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words(&rows[0].1).ends_with("One thing !"), "{rows:?}");
        assert!(words(rows[0].2.as_ref().unwrap()).ends_with("One thing"), "{rows:?}");
        let conn = db::open(&dir).unwrap();
        let chat: String = conn.query_row("SELECT meeting_id FROM chats", [], |r| r.get(0)).unwrap();
        assert_eq!(chat, "r1");
        rt.update(|s, tx| s.back(tx));
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "event-a");
        assert_eq!(page(&rt.state).0, "r1", "the event leads to its recording");
    }

    #[test]
    fn around_its_start_recording_is_about_the_event() {
        let (mut rt, _dir) = start("prep-near");
        let set = |rt: &mut Runtime<State>, near: [bool; 2], same: bool| {
            let mut list = events();
            list.iter_mut().zip(near).for_each(|(u, near)| u.near = near);
            if same {
                list[1].event.start_ms = list[0].event.start_ms;
            }
            rt.update(|s, _| s.set_today(list));
        };
        let press = |rt: &mut Runtime<State>| {
            rt.update(|s, tx| s.record(tx));
            let id = page(&rt.state).0.to_owned();
            rt.update(|s, tx| {
                s.record.starting = None;
                s.back(tx);
            });
            id
        };
        set(&mut rt, [true, true], false);
        assert_eq!(press(&mut rt), "event-b", "the next one, although the first is still on");
        set(&mut rt, [true, true], true);
        assert!(live::is_draft(&press(&mut rt)), "two at once: the user has to say which");
        set(&mut rt, [false, false], false);
        assert!(live::is_draft(&press(&mut rt)));
    }

    #[test]
    fn notes_for_another_day_never_join_what_is_recorded_now() {
        let (mut rt, dir) = start("prep-tomorrow");
        prepared(&mut rt);
        let other_day = |s: &mut State, day: Option<&str>| {
            let mut list = events();
            list[0].day = day.map(Into::into);
            s.set_today(list);
        };
        rt.update(move |s, _| other_day(s, Some("Tomorrow, December 23")));
        // Same title and, only here, the same time.
        hex(&mut rt, "r1", Some("Nordwind weekly"), Status::Recording);
        assert_eq!(rt.state.record.loose.iter().filter(|l| l.id == "event-a").count(), 1);
        assert!(rows(&dir).iter().all(|(id, ..)| id != "r1"));
        // On its page, a new recording is one of its own.
        hex(&mut rt, "r1", Some("Nordwind weekly"), Status::Finished);
        tap(&mut rt, "today-next");
        tap(&mut rt, "event-a");
        cli(&dir, r#"{"status":"done","changed":true,"id":"r2"}"#);
        rt.update(|s, tx| s.record(tx));
        assert!(live::is_draft(page(&rt.state).0));
        hex(&mut rt, "r2", None, Status::Recording);
        assert_eq!(page(&rt.state).0, "r2");
        rt.state.back.as_ref().unwrap().store.flush();
        let rows = rows(&dir);
        assert!(rows.iter().any(|(id, html, _)| id == "event-a" && html.contains("price")), "{rows:?}");
        assert!(rows.iter().all(|(id, html, prep)| id == "event-a" || !html.contains("price") && prep.is_none()));
        let conn = db::open(&dir).unwrap();
        let of: Option<String> =
            conn.query_row("SELECT max(event_id) FROM notes WHERE id = 'r2'", [], |r| r.get(0)).unwrap();
        assert_eq!(of, None);
        // The very same on the day itself.
        rt.update(move |s, _| {
            s.record.current = None;
            other_day(s, None);
        });
        hex(&mut rt, "r3", Some("Nordwind weekly"), Status::Recording);
        assert!(rt.state.record.loose.iter().all(|l| l.id != "event-a"));
    }

    #[test]
    fn only_lists_have_signs_among_notes() {
        let (mut rt, _dir) = start("prep-signs");
        tap(&mut rt, "event-a");
        write(&mut rt, "mine");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("sign-0").is_none(), "it is all the user's");
        rt.update(|s, tx| s.take_point("One thing", tx));
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("sign-0").is_none() && rt.find("sign-1").is_some(), "a dot");
    }

    #[test]
    fn a_point_never_sticks_to_what_the_user_writes() {
        let (mut rt, _dir) = start("prep-point");
        tap(&mut rt, "event-a");
        let bullets = |s: &State| {
            let doc = &s.open.as_ref().unwrap().doc;
            doc.paragraphs().iter().map(|p| matches!(p.block, Block::Bullet(_))).collect::<Vec<_>>()
        };
        let mut take = |text: &str, list: bool, caret: usize| {
            rt.update(|s, tx| {
                let mut doc = crate::summary::load("");
                doc.set_selection(0, 0);
                doc.insert(text);
                doc.set_selection(0, text.len());
                if list {
                    doc.set_block(Block::Bullet(0));
                }
                doc.toggle_mark(rune::Mark::Bold);
                doc.set_caret(caret);
                s.open.as_mut().unwrap().doc = doc;
                s.take_point("One thing", tx);
            });
            write(&mut rt, "mine");
            rt.update(|s, tx| s.take_point("Another", tx));
            write(&mut rt, "x");
            let doc = &rt.state.open.as_ref().unwrap().doc;
            assert!(!doc.has_mark(&rune::Mark::Bold), "{text:?}");
            (page(&rt.state).1.to_owned(), bullets(&rt.state))
        };
        let end = "One thing\nmine\nAnother\nx";
        assert_eq!(take("", false, 0), (end.into(), vec![true, false, true, false]));
        // In the middle of a word, of a list, and on an empty line at the end of one.
        assert_eq!(
            take("Preis klären", false, 3),
            (format!("Preis klären\n{end}"), vec![false, true, false, true, false])
        );
        assert_eq!(
            take("a word\nb", true, 4),
            (format!("a word\nb\n{end}"), vec![true, true, true, false, true, false])
        );
        assert_eq!(take("a\n", true, 2), (format!("a\n{end}"), vec![true, true, false, true, false]));
    }

    #[test]
    fn notes_never_join_a_recording_that_may_be_another() {
        let (mut rt, dir) = start("prep-foreign");
        cli(&dir, r#"{"status":"error","code":"busy","message":"x"}"#);
        prepared(&mut rt);
        // Hex begins with something else while it is asked to record the event, with the page open.
        tap(&mut rt, "record-a");
        hex(&mut rt, "x1", Some("Call with somebody"), Status::Recording);
        wait(&mut rt, |s| s.record.starting.is_none());
        assert_eq!(page(&rt.state).0, "event-a");
        assert_eq!(rows(&dir)[0].0, "event-a");
        assert!(rt.find("offer").is_some(), "it is the time of the event");
        tap(&mut rt, "leave-notes");
        assert!(rt.find("offer").is_none());
        rt.state.back.as_ref().unwrap().store.flush();
        rt.update(|s, _| s.reload());
        hex(&mut rt, "x1", Some("Nordwind weekly"), Status::Recording);
        assert_eq!(rows(&dir)[0].0, "event-a", "the user said no");
        assert!(rt.find("offer").is_none());

        // The other event is hours away.
        hex(&mut rt, "x1", None, Status::Finished);
        hex(&mut rt, "x2", Some("Kiesel offer"), Status::Recording);
        rt.update(|s, tx| s.open("x2".into(), None, tx));
        rt.frame(1.0 / 60.0);
        assert_eq!(rows(&dir)[0].0, "event-a");
        tap(&mut rt, "use-notes");
        wait(&mut rt, |s| page(s) == ("x2", "Ask for the price"));
        // The page may be ahead of the disk.
        rt.state.back.as_ref().unwrap().store.flush();
        assert_eq!(rows(&dir)[0].0, "x2");
    }

    /// The writer stops before the recording has notes of its own, before its page opens or right before the answer.
    #[test]
    fn notes_join_while_the_writer_is_behind() {
        for (stop, own) in [(0, true), (1, true), (2, true), (1, false), (2, false)] {
            let case = format!("prep-behind-{stop}-{own}");
            let (mut rt, dir) = start(&case);
            prepared(&mut rt);
            hex(&mut rt, "x2", Some("Kiesel offer"), Status::Recording);
            // What was loaded can turn out to be outdated and be asked for again, so more than once.
            let settle = |rt: &mut Runtime<State>| {
                for _ in 0..4 {
                    rt.frame(1.0 / 60.0);
                    rt.state.back.as_ref().unwrap().store.flush();
                }
                rt.frame(1.0 / 60.0);
            };
            let (go, held) = std::sync::mpsc::channel::<()>();
            let mut held = Some(held);
            let mut reached = |rt: &mut Runtime<State>, now| {
                if stop == now {
                    let held = held.take().unwrap();
                    rt.state.back.as_ref().unwrap().store.run(move |_| _ = held.recv());
                } else if stop > now {
                    settle(rt);
                }
            };
            reached(&mut rt, 0);
            if own {
                rt.update(|s, tx| s.open("x2".into(), None, tx));
                write(&mut rt, "Own");
                rt.update(|s, tx| s.back(tx));
            }
            reached(&mut rt, 1);
            rt.update(|s, tx| s.open("x2".into(), None, tx));
            rt.frame(1.0 / 60.0);
            if stop == 2 {
                settle(&mut rt);
            }
            reached(&mut rt, 2);
            tap(&mut rt, "use-notes");
            assert_eq!(page(&rt.state).1.starts_with("Ask for the price"), stop == 2, "{case}: at once if loaded");
            assert_eq!(rows(&dir)[0].0, "event-a", "{case}: not on disk yet");
            write(&mut rt, " Late");
            go.send(()).unwrap();
            settle(&mut rt);
            rt.update(|s, _| s.save());
            settle(&mut rt);
            let rows = rows(&dir);
            assert_eq!((rows.len(), &*rows[0].0), (1, "x2"), "{case}");
            for part in ["Ask for the price", "Late"].into_iter().chain(own.then_some("Own")) {
                assert_eq!(rows[0].1.matches(part).count(), 1, "{case}: {} | {:?}", rows[0].1, page(&rt.state));
            }
        }
    }

    /// What the recording has is still on its way to the disk, so that only the writer knows all of it.
    #[test]
    fn notes_join_what_the_writer_is_still_adding() {
        // Left before it was loaded, or a moment marked while the page for the event is open.
        for (marked, quit) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("prep-adding-{marked}-{quit}");
            let (mut rt, dir) = start(&case);
            prepared(&mut rt);
            hex(&mut rt, "x2", Some("Kiesel offer"), Status::Recording);
            tap(&mut rt, "event-a");
            wait(&mut rt, |s| page(s).1 == "Ask for the price");
            let (go, held) = std::sync::mpsc::channel::<()>();
            rt.state.back.as_ref().unwrap().store.run(move |_| _ = held.recv());
            write(&mut rt, "First. ");
            if marked {
                rt.update(|s, tx| s.mark_moment(tx));
            } else {
                rt.update(|s, tx| s.open("x2".into(), None, tx));
                write(&mut rt, "Own");
                rt.update(|s, tx| s.back(tx));
            }
            rt.update(|s, tx| s.use_notes("event-a", "x2".into(), tx));
            if !marked {
                rt.update(|s, tx| s.open("x2".into(), None, tx));
            }
            rt.frame(1.0 / 60.0);
            write(&mut rt, "Late");
            go.send(()).unwrap();
            if quit {
                rt.update(|s, _| assert!(s.settle()));
            }
            for _ in 0..4 {
                rt.frame(1.0 / 60.0);
                rt.state.back.as_ref().unwrap().store.flush();
            }
            rt.frame(1.0 / 60.0);
            rt.update(|s, _| assert!(s.settle()));
            let rows = rows(&dir);
            assert_eq!((rows.len(), &*rows[0].0), (1, "x2"), "{case}: {rows:?}");
            for part in ["First. ", "Ask for the price", "Late", if marked { "Marked at" } else { "Own" }] {
                let text = crate::summary::plain(&rows[0].1);
                assert_eq!(text.matches(part).count(), 1, "{case}: {part} in {text}");
            }
        }
    }

    /// The page of a meeting shows its summary first, and nothing in memory says that it has notes.
    #[test]
    fn notes_join_those_of_a_meeting_before_its_page_is_loaded() {
        let (mut rt, dir) = start("prep-meeting");
        prepared(&mut rt);
        live::save_notes(&db::open(&dir).unwrap(), "m1", "<p>Own</p>").unwrap();
        tap(&mut rt, "event-a");
        wait(&mut rt, |s| page(s).1 == "Ask for the price");
        let (go, held) = std::sync::mpsc::channel::<()>();
        rt.state.back.as_ref().unwrap().store.run(move |_| _ = held.recv());
        write(&mut rt, "First. ");
        rt.update(|s, tx| {
            s.open("m1".into(), None, tx);
            s.use_notes("event-a", "m1".into(), tx);
        });
        go.send(()).unwrap();
        wait(&mut rt, |s| page(s).1.contains("First. "));
        rt.update(|s, _| assert!(s.settle()));
        let rows = rows(&dir);
        assert!(rows.len() == 1 && rows[0].1.contains("First. ") && rows[0].1.contains("Own"), "{rows:?}");
    }

    #[test]
    fn notes_that_cannot_be_written_stay_apart_from_the_recording() {
        let (mut rt, dir) = start("prep-full");
        prepared(&mut rt);
        hex(&mut rt, "x2", Some("Kiesel offer"), Status::Recording);
        let conn = db::open(&dir).unwrap();
        live::save_notes(&conn, "x2", "<p>Own</p>").unwrap();
        tap(&mut rt, "event-a");
        wait(&mut rt, |s| page(s).1 == "Ask for the price");
        let fail = "CREATE TRIGGER full BEFORE UPDATE ON notes BEGIN SELECT RAISE(ABORT, 'disk full'); END;";
        conn.execute_batch(fail).unwrap();
        write(&mut rt, "First. ");
        rt.update(|s, tx| {
            s.back(tx);
            s.use_notes("event-a", "x2".into(), tx);
            assert!(!s.settle());
        });
        conn.execute_batch("DROP TRIGGER full").unwrap();
        rt.update(|s, _| assert!(s.settle()));
        let rows = rows(&dir);
        assert!(rows.len() == 2 && rows[0].1.contains("First. ") && rows[1].1.contains("Own"), "{rows:?}");
    }

    #[test]
    fn notes_join_a_recording_with_the_name_and_time_of_the_event() {
        let (mut rt, dir) = start("prep-sure");
        prepared(&mut rt);
        hex(&mut rt, "x1", None, Status::Recording);
        assert_eq!(rows(&dir)[0].0, "event-a", "the time alone proves nothing");
        // Something was written before the title came.
        rt.update(|s, tx| s.open("x1".into(), None, tx));
        write(&mut rt, "Late");
        rt.update(|s, _| s.save());
        hex(&mut rt, "x1", Some("Google Meet – Nordwind weekly"), Status::Recording);
        wait(&mut rt, |s| page(s).1 == "Ask for the price\nLate");
        let rows = rows(&dir);
        assert_eq!((rows.len(), &*rows[0].0), (1, "x1"));
        assert!(!rows[0].2.as_ref().unwrap().contains("Late"));
    }

    #[test]
    fn notes_follow_their_event_and_outlive_it() {
        let (mut rt, dir) = start("prep-moved");
        prepared(&mut rt);
        let conn = db::open(&dir).unwrap();
        let mut event = events().remove(0).event;
        // Seen through another calendar by now, an hour later.
        event.copies = vec![(std::mem::replace(&mut event.id, "copy".into()), None)];
        (event.title, event.start_ms) = ("Moved".into(), event.start_ms + 3_600_000);
        let notes = live::waiting_for(&conn, &event).unwrap().unwrap();
        live::plan(&conn, &notes, &event).unwrap();
        // Over or canceled: no longer among the events of today.
        rt.update(|s, _| {
            s.set_today(vec![]);
            s.reload();
        });
        wait(&mut rt, |s| s.record.loose[0].event.as_ref().is_some_and(|e| e.title == "Moved"));
        let l = &rt.state.record.loose[0];
        assert_eq!((crate::record::loose_title(l), l.at_ms), ("Moved".into(), event.start_ms));
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "notes/event-a");
        wait(&mut rt, |s| page(s).1 == "Ask for the price");
        assert!(rt.find("status").is_none(), "nothing has failed");
    }

    #[test]
    fn notes_wait_for_the_next_recording_if_the_first_one_failed() {
        let (mut rt, dir) = start("prep-again");
        prepared(&mut rt);
        let failed = |rt: &mut Runtime<State>, id: &str| {
            hex(rt, id, None, Status::Failed("discarded".into()));
            rt.update(|s, tx| s.back(tx));
            wait(rt, |s| s.record.loose.iter().any(|l| l.id == id && l.event.is_some()));
        };
        tap(&mut rt, "record-a");
        wait(&mut rt, |s| page(s) == ("r1", "Ask for the price"));
        failed(&mut rt, "r1");
        cli(&dir, r#"{"status":"done","changed":true,"id":"r2"}"#);
        tap(&mut rt, "record-a");
        wait(&mut rt, |s| page(s) == ("r2", "Ask for the price"));
        failed(&mut rt, "r2");
        // Hex begins the next one by itself: first nobody knows, then it has the name.
        hex(&mut rt, "r3", None, Status::Recording);
        rt.update(|s, tx| s.open("r3".into(), None, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("offer").is_some());
        hex(&mut rt, "r3", Some("Nordwind weekly"), Status::Recording);
        wait(&mut rt, |s| page(s) == ("r3", "Ask for the price"));
        let rows = rows(&dir);
        assert_eq!((rows.len(), &*rows[0].0), (1, "r3"));
    }

    #[test]
    fn typing_while_notes_join_loses_nothing() {
        let (mut rt, dir) = start("prep-typing");
        prepared(&mut rt);
        hex(&mut rt, "x1", None, Status::Recording);
        rt.update(|s, tx| s.open("x1".into(), None, tx));
        write(&mut rt, "Late");
        rt.update(|s, _| s.save());
        rt.state.back.as_ref().unwrap().store.flush();
        rt.frame(1.0 / 60.0);
        let title = Some("Nordwind weekly".into());
        let r = Recording { id: "x1".into(), title, started_at_ms: now(), status: Status::Recording };
        rt.update(|s, tx| s.recorded(live::Event::Changed(r), tx));
        // The next key comes before the database has answered.
        rt.key(rune::KeyEvent { key: rune::Key::Text("r".into()), mods: Default::default() });
        for _ in 0..20 {
            rt.frame(1.0 / 60.0);
            rt.state.back.as_ref().unwrap().store.flush();
        }
        assert_eq!(page(&rt.state).1, "Ask for the price\nLater", "with the cursor where it was");
        rt.update(|s, _| s.save());
        rt.state.back.as_ref().unwrap().store.flush();
        let rows = rows(&dir);
        assert!(rows.len() == 1 && rows[0].1.contains("Ask for the price") && rows[0].1.contains("Later"), "{rows:?}");
    }

    #[test]
    fn typing_after_using_notes_keeps_those_of_the_recording() {
        let (mut rt, dir) = start("prep-typing-there");
        prepared(&mut rt);
        hex(&mut rt, "x1", None, Status::Recording);
        rt.update(|s, tx| s.open("x1".into(), None, tx));
        write(&mut rt, "Late");
        rt.update(|s, tx| s.back(tx));
        wait(&mut rt, |s| s.record.loose.len() == 2);
        rt.update(|s, tx| s.open("event-a".into(), None, tx));
        wait(&mut rt, |s| page(s).1 == "Ask for the price");
        tap(&mut rt, "use-notes");
        write(&mut rt, "?");
        rt.update(|s, _| s.save());
        rt.state.back.as_ref().unwrap().store.flush();
        let rows = rows(&dir);
        assert_eq!((rows.len(), &*rows[0].0), (1, "x1"));
        assert!(rows[0].1.contains("Late") && rows[0].1.contains('?'), "{rows:?}");
    }

    #[test]
    fn every_no_counts() {
        let (mut rt, dir) = start("prep-no");
        prepared(&mut rt);
        hex(&mut rt, "x2", Some("Call"), Status::Recording);
        let notes = "event-a".to_owned();
        rt.update(|s, tx| s.leave_notes(notes.clone(), "x2".into(), tx));
        rt.update(|s, tx| s.leave_notes(notes.clone(), "x1".into(), tx));
        rt.state.back.as_ref().unwrap().store.flush();
        hex(&mut rt, "x2", Some("Nordwind weekly"), Status::Recording);
        assert_eq!(rows(&dir)[0].0, "event-a", "the user said no");
    }

    /// Notes go to their recording before the list is made anew.
    #[test]
    fn notes_can_join_while_the_list_shows_them() {
        for (i, query) in ["", "nordwind"].into_iter().enumerate() {
            let (mut rt, dir) = start(&format!("prep-list-{i}"));
            prepared(&mut rt);
            let conn = db::open(&dir).unwrap();
            live::save_notes(&conn, "draft-1", "<p>Nordwind old</p>").unwrap();
            conn.execute("UPDATE notes SET created_at_ms = 1000 WHERE id = 'draft-1'", []).unwrap();
            rt.update(|s, _| s.reload());
            wait(&mut rt, |s| s.record.loose.len() == 2);
            assert_eq!(rt.state.record.loose[1].id, "draft-1", "below the one that goes");
            rt.update(|s, tx| {
                s.query = rune::TextEdit::new(query);
                s.query_changed(tx);
            });
            rt.frame(1.0 / 60.0);
            assert!(rt.state.open.is_none() && rt.find("notes/draft-1").is_some());
            assert_eq!(rt.find("notes/event-a").is_some(), !query.is_empty());
            // Hex begins by itself, as it does with the call.
            hex(&mut rt, "r1", Some("Nordwind weekly"), Status::Recording);
            wait(&mut rt, |s| s.record.loose.iter().all(|l| l.id != "event-a"));
            assert!(rt.find("notes/draft-1").is_some());
        }
    }

    /// The writer is busy, for example with the import, while the user opens the page and types.
    #[test]
    fn typing_before_the_notes_are_loaded_adds_to_them() {
        let (mut rt, dir) = start("prep-busy");
        prepared(&mut rt);
        let type_early = |rt: &mut Runtime<State>, text: &str| {
            let store = &rt.state.back.as_ref().unwrap().store;
            store.run(|_| std::thread::sleep(std::time::Duration::from_millis(300)));
            tap(rt, "event-a");
            (0..5).for_each(|_| _ = rt.frame(1.0 / 60.0));
            for c in text.chars() {
                rt.key(rune::KeyEvent { key: rune::Key::Text(c.to_string()), mods: Default::default() });
            }
            rt.frame(1.0 / 60.0);
            assert_eq!(page(&rt.state).1, text, "not loaded yet");
        };
        let text = |s: &State| s.open.as_ref().map_or(String::new(), |o| o.doc.text.clone());
        type_early(&mut rt, "XY");
        wait(&mut rt, |s| text(s).contains("price"));
        rt.key(rune::KeyEvent { key: rune::Key::Text("Z".into()), mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(text(&rt.state).ends_with("XYZ"), "the cursor stays with the words: {}", text(&rt.state));
        rt.update(|s, _| s.save());
        let saved = |rt: &Runtime<State>| {
            rt.state.back.as_ref().unwrap().store.flush();
            rows(&dir)[0].1.clone()
        };
        let html = saved(&rt);
        assert!(html.contains("price") && html.contains("XYZ"), "{html}");

        // Gone again before anything has arrived.
        rt.update(|s, _| s.close());
        type_early(&mut rt, "early");
        rt.update(|s, _| s.close());
        let html = saved(&rt);
        assert!(html.contains("price") && html.contains("XYZ") && html.contains("early"), "{html}");
        type_early(&mut rt, "last");
        rt.update(|s, _| assert!(s.settle()));
        let html = saved(&rt);
        assert!(html.contains("price") && html.contains("early") && html.contains("last"), "{html}");
        // Not quitting after all: the page has it all before it saves again.
        write(&mut rt, "more");
        wait(&mut rt, |s| text(s).contains("last"));
        rt.update(|s, _| s.save());
        let html = saved(&rt);
        assert!(["price", "early", "last", "more"].iter().all(|t| html.matches(t).count() == 1), "{html}");
    }
}
