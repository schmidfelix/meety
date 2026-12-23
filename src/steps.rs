//! "Next steps" below the summary: what `actions.rs` suggests, as cards. A card shows every value; a click on one
//! changes only that one, and "Add" does exactly what the card says.

use std::collections::HashMap;

use rune::{El, Icon, Key, KeyEvent, TextEdit, TextStyle, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Placement, TextArea, TextInput, glyphs};
use rusqlite::{Connection, OptionalExtension};

use crate::actions::{self, Change, Draft, Recipient};
use crate::calendar::{self, Access, Planner, Target};
use crate::db::{self, Result};
use crate::detail::{self, Open, Overlay, line_icon};
use crate::lines::{INDENT, above_heading};
use crate::manage::{Note, Revert, pressed_chip, short_day, small};
use crate::settings::Area;
use crate::summary::{self, Source};
use crate::ui::{Axis, HEADING, State, TIME, clock, duration};
use crate::unsaved::Place;

const FIELD: &str = "step-field";
const MINUTES: [i64; 6] = [15, 30, 45, 60, 90, 120];
const REMINDERS: &str = "Meety isn’t allowed to add reminders. Turn it on in System Settings under Privacy & Security, \
                         Reminders, then try again.";

static BELL: Icon = line_icon(
    "bell",
    r#"<path d="M4 7A4 4 0 0 1 12 7C12 9.6 13 10.4 13 11.25H3C3 10.4 4 9.6 4 7Z M6.75 13.25H9.25" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);
static MAIL: Icon = line_icon(
    "mail",
    r#"<path d="M4 3.75H12C12.7 3.75 13.25 4.3 13.25 5V11C13.25 11.7 12.7 12.25 12 12.25H4C3.3 12.25 2.75 11.7 2.75 11V5C2.75 4.3 3.3 3.75 4 3.75Z M3 5L8 8.75L13 5" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"/>"#,
);

#[derive(Default)]
pub struct Steps {
    cards: Vec<Card>,
    /// Added since the page was opened.
    done: Vec<Done>,
    /// All that was added, now or earlier.
    added: Vec<(summary::Step, &'static Icon)>,
    /// Calendars for a block. Empty: no access.
    targets: Vec<Target>,
    /// The same for a reminder.
    lists: Vec<Target>,
    /// The next days, `YYYY-MM-DD` and to show. The first one is today.
    days: Vec<(String, String)>,
    state: Option<actions::State>,
    /// The event of the meeting, whose guests get the mails.
    event: Option<String>,
    /// The user asked for suggestions and there is no answer yet.
    asked: bool,
    /// The mail to open once it is loaded.
    review: Option<i64>,
    /// Counts what shows before it is saved. Anything loaded that was requested before is outdated, also by an earlier
    /// visit.
    edits: u64,
}

struct Card {
    id: i64,
    /// Stays when the user changes the title.
    about: summary::Step,
    sources: Vec<(String, i64)>,
    shown: Shown,
    /// The user changed something, so loading again must not take it back.
    changed: bool,
    /// Not yet on its way to the database.
    unsaved: bool,
    /// Being added.
    busy: bool,
    error: Option<String>,
}

impl Card {
    fn rename(&mut self, new: String) {
        if let Draft::Block { title, .. } | Draft::Reminder { title, .. } = &mut self.shown.draft {
            *title = new;
        }
    }
}

/// What is left of a card once it was added.
struct Done {
    id: i64,
    /// Its place among all lines.
    at: usize,
    title: String,
    text: String,
    /// The task it is shown at.
    about: summary::Step,
}

/// A draft with everything about it in words.
#[derive(Clone)]
struct Shown {
    draft: Draft,
    overlaps: bool,
    late: bool,
    /// The time is another one because of the last change.
    moved: bool,
    alternatives: Vec<(i64, String)>,
    /// `YYYY-MM-DD`.
    date: Option<String>,
    day: String,
    time: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Title,
    Minutes,
    Day,
    Time,
    Calendar,
}

/// One value being changed, right at its place.
pub struct Editing {
    id: i64,
    value: Value,
    /// Why this comes first.
    hint: Option<&'static str>,
    field: TextEdit,
    cursor: usize,
    error: Option<String>,
}

/// The whole mail.
pub struct Mail {
    id: i64,
    to: TextEdit,
    subject: TextEdit,
    body: TextEdit,
    error: Option<String>,
}

enum Line<'a> {
    Card(&'a Card),
    Done(&'a Done),
}

#[derive(Clone)]
enum Choice {
    Change(Change),
    /// On this day, minutes after midnight.
    At(String, i64),
    Calendar(String),
    Title(String),
}

fn now() -> i64 {
    std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_millis() as i64
}

fn shown(
    conn: &Connection,
    planner: &Planner,
    draft: &Draft,
    others: &[Draft],
    change: Option<Change>,
) -> Result<Shown> {
    let new = actions::adjust(conn, planner, draft, others, change, now())?;
    let start = |draft: &Draft| match draft {
        Draft::Block { start_ms, .. } => *start_ms,
        Draft::Reminder { due_ms, .. } => *due_ms,
        Draft::Mail { .. } => None,
    };
    let when = |ms: i64| -> Result<(String, String)> { Ok((short_day(&db::day_of(conn, ms)?, true), time(conn, ms)?)) };
    let ms = start(&new.draft);
    let mut date = ms.map(|ms| actions::date(conn, ms)).transpose()?;
    let (mut day, mut hours) = ms.map(when).transpose()?.unwrap_or_default();
    if let (None, Draft::Block { day: Some(chosen), .. }) = (ms, &new.draft) {
        day = when(actions::at(conn, chosen, 12 * 60)?)?.0;
        date = Some(chosen.clone());
    }
    if let (Draft::Block { minutes, .. }, Some(ms)) = (&new.draft, ms) {
        hours = format!("{hours}–{}", time(conn, ms + minutes * 60_000)?);
    }
    let alternative = |ms: i64| when(ms).map(|(day, time)| (ms, format!("{day}, {time}")));
    Ok(Shown {
        moved: false,
        overlaps: new.overlaps,
        late: new.late,
        alternatives: new.alternatives.into_iter().map(alternative).collect::<Result<_>>()?,
        date,
        day,
        time: hours,
        draft: new.draft,
    })
}

fn time(conn: &Connection, ms: i64) -> Result<String> {
    Ok(conn.query_row("SELECT strftime('%H:%M', ?1 / 1000, 'unixepoch', 'localtime')", [ms], |r| r.get(0))?)
}

/// "45", "1:15", "1 h 30", "1.5 h" or "90 min" as minutes.
fn parse_minutes(s: &str) -> Option<i64> {
    let s = s.trim().to_lowercase().replace(',', ".");
    let split = s.split_once(['h', ':']).or_else(|| Some(("0", &*s)).filter(|(_, m)| !m.contains('.')));
    let (hours, minutes) = split?;
    let minutes = minutes.trim_start_matches("ours").trim_start_matches("our").trim();
    let minutes = minutes.trim_end_matches(|c: char| c.is_alphabetic() || c == '.').trim();
    let minutes: i64 = if minutes.is_empty() { 0 } else { minutes.parse().ok()? };
    let hours: f64 = hours.trim().parse().ok()?;
    let all = (hours * 60.0).round() as i64 + minutes;
    (hours >= 0.0 && minutes >= 0 && (1..=24 * 60).contains(&all)).then_some(all)
}

/// "7:30", "7.30", "730" or "7" as minutes after midnight, up to 24:00.
pub fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.chars().all(|c| c.is_ascii_digit() || c == ':' || c == '.') {
        return None;
    }
    let (hours, minutes) = match s.split_once([':', '.']) {
        Some((_, m)) if m.len() != 2 => return None,
        Some(parts) => parts,
        None if (3..=4).contains(&s.len()) => s.split_at(s.len() - 2),
        None => (s, "0"),
    };
    let (hours, minutes): (i64, i64) = (hours.parse().ok()?, minutes.parse().ok()?);
    (minutes < 60 && hours * 60 + minutes <= 24 * 60).then_some(hours * 60 + minutes)
}

/// "2026-12-24", "24.12.", "24.12.2026", "Dec 24", "Friday" or "tomorrow" as `YYYY-MM-DD`, in English or German and
/// with names as short as they are clear. Without a year the next one from today on, which is the first of `days`.
fn parse_day(s: &str, days: &[(String, String)]) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "january januar",
        "february februar",
        "march märz maerz mrz",
        "april",
        "may mai",
        "june juni",
        "july juli",
        "august",
        "september",
        "october oktober",
        "november",
        "december dezember",
    ];
    const WEEKDAYS: [&str; 7] = [
        "sunday sonntag",
        "monday montag",
        "tuesday dienstag",
        "wednesday mittwoch",
        "thursday donnerstag",
        "friday freitag",
        "saturday samstag sonnabend",
    ];
    let named = |names: &[&str], s: &str, min: usize| {
        let fits = |names: &&str| names.split(' ').any(|n| n.starts_with(s));
        names.iter().position(fits).filter(|_| s.chars().count() >= min)
    };
    let number = |s: &str| s.parse::<u32>().ok();
    let month = |s: &str| named(&MONTHS, s, 3).map(|i| i as u32 + 1);
    let today = &*days.first()?.0;
    let weekday = {
        let [y, m, d] = today.split('-').map(number).collect::<Option<Vec<_>>>()?[..] else { return None };
        let y = if m < 3 { y - 1 } else { y };
        (y + y / 4 - y / 100 + y / 400 + [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4][m as usize - 1] + d) % 7
    };
    let s = s.trim().to_lowercase();
    let mut parts: Vec<&str> = s.split(|c: char| !c.is_alphanumeric()).filter(|p| !p.is_empty()).collect();
    if let [word] = parts[..] {
        let ahead = match word {
            "today" | "heute" => 0,
            "tomorrow" | "morgen" => 1,
            "übermorgen" | "uebermorgen" => 2,
            _ => (named(&WEEKDAYS, word, 2)? + 7 - weekday as usize) % 7,
        };
        return days.get(ahead).map(|d| d.0.clone());
    }
    // "Thu, Jan 14", as the card has it.
    if parts.len() > 2 && named(&WEEKDAYS, parts[0], 2).is_some() {
        parts.remove(0);
    }
    let (year, month, day) = match parts[..] {
        [y, m, d] if y.len() == 4 => (number(y), number(m)?, number(d)?),
        [m, d, ref y @ ..] if month(m).is_some() => (y.first().and_then(|y| number(y)), month(m)?, number(d)?),
        [d, m, ref y @ ..] => (y.first().and_then(|y| number(y)), number(m).or(month(m))?, number(d)?),
        _ => return None,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let of = |year: u32| format!("{year:04}-{month:02}-{day:02}");
    let this = number(today.get(..4)?)?;
    Some(match year {
        Some(y) => of(if y < 100 { 2000 + y } else { y }),
        None if of(this).as_str() < today => of(this + 1),
        None => of(this),
    })
}

fn length(minutes: i64) -> String {
    duration(minutes * 60_000)
}

/// Only for a click of the user: mail program and System Settings. A build for trying things out never does.
pub fn open_outside(address: &str) -> std::io::Result<()> {
    #[cfg(debug_assertions)]
    if cfg!(test) || std::env::var_os("MEETY_TEST_CALENDAR").is_some() {
        return match std::env::var_os("MEETY_TEST_OPEN") {
            Some(file) => std::fs::write(file, address),
            None => Ok(()),
        };
    }
    std::process::Command::new("/usr/bin/open").arg(address).spawn().map(drop)
}

impl Open {
    fn task_for(&self, step: &summary::Step) -> Option<(summary::Task, String)> {
        let translated = matches!(&self.summary, Some(Ok(s)) if s.translated);
        summary::task_for(&self.doc, step, translated)
    }

    /// The suggestions to see. Ticking off its task hides one, with everything the user changed on it, and it is back
    /// when the tick is gone; not while the user is at it.
    fn cards(&self) -> impl Iterator<Item = &Card> {
        let edited = match &self.overlay {
            Some(Overlay::Step(e)) => Some(e.id),
            Some(Overlay::Mail(m)) => Some(m.id),
            _ => None,
        };
        let task_done = |c: &Card| self.task_for(&c.about).is_some_and(|(task, _)| task.done);
        self.steps.cards.iter().filter(move |c| self.notes || c.busy || edited == Some(c.id) || !task_done(c))
    }

    /// Everything to see, what was added at the place of its card.
    fn step_lines(&self) -> Vec<Line<'_>> {
        let mut lines: Vec<_> = self.cards().map(Line::Card).collect();
        // In the order of their places.
        for done in &self.steps.done {
            lines.insert(done.at.min(lines.len()), Line::Done(done));
        }
        lines
    }

    /// Of the task it is shown at, if there is one: where that begins and the id of its reference.
    fn place(&self, line: &Line) -> Option<(usize, String)> {
        let about = match line {
            Line::Card(c) => &c.about,
            Line::Done(d) => &d.about,
        };
        let translated = matches!(&self.summary, Some(Ok(s)) if s.translated);
        let people: Vec<_> = self.people.iter().map(|(_, name)| &**name).collect();
        let at = summary::shown_at(&self.doc, about, translated, &people).filter(|_| !self.notes);
        at.map(|(task, id)| (task.range.start, id))
    }

    /// The suggestions from top to bottom of the page.
    fn in_order(&self) -> Vec<i64> {
        let place = |c: &Card| self.place(&Line::Card(c)).map_or(usize::MAX, |(at, _)| at);
        let mut cards: Vec<_> = self.cards().map(|c| (place(c), c.id)).collect();
        cards.sort_by_key(|(at, _)| *at);
        cards.into_iter().map(|(_, id)| id).collect()
    }

    /// The tasks with a next step, by the id of their reference: its symbol, and its card unless it was added.
    pub fn linked_tasks(&self) -> HashMap<String, (&'static Icon, Option<i64>)> {
        let mut found = HashMap::new();
        if self.notes {
            return found;
        }
        let cards = self.cards().map(|c| (&c.about, glyph(&c.shown.draft), Some(c.id)));
        // What is still to do comes first.
        for (about, icon, card) in cards.chain(self.steps.added.iter().map(|(about, icon)| (about, *icon, None))) {
            if let Some((_, id)) = self.task_for(about).filter(|(task, _)| !task.done) {
                found.entry(id).or_insert((icon, card));
            }
        }
        found
    }
}

impl Steps {
    /// `edits` differ for each visit.
    pub fn new(edits: u64) -> Self {
        Steps { edits, ..Steps::default() }
    }

    fn card(&self, id: i64) -> Option<&Card> {
        self.cards.iter().find(|c| c.id == id)
    }

    /// The other drafts, whose times are taken as well.
    fn others(&self, id: i64) -> Vec<Draft> {
        self.cards.iter().filter(|c| c.id != id).map(|c| c.shown.draft.clone()).collect()
    }

    fn set(&mut self, new: Loaded) {
        let mut old = std::mem::take(&mut self.cards);
        let Loaded { cards, added, targets, lists, days, state, event } = new;
        let other_event = self.event != event;
        (self.cards, self.added) = (cards, added);
        self.done.retain(|d| self.cards.iter().all(|c| c.id != d.id));
        for card in &mut self.cards {
            if let Some(i) = old.iter().position(|o| o.id == card.id && (o.changed || o.busy || o.error.is_some())) {
                let new = std::mem::replace(card, old.swap_remove(i)).shown.draft;
                if !card.busy {
                    let there = if matches!(new, Draft::Reminder { .. }) { &lists } else { &targets };
                    card.shown.draft.follow_calendar(&new, there);
                    // Never to the guests of an event it no longer belongs to. What the user wrote stays.
                    if let (true, Draft::Mail { to, .. }, Draft::Mail { to: new, .. }) =
                        (other_event, &mut card.shown.draft, new)
                    {
                        *to = new;
                    }
                }
            }
        }
        (self.targets, self.lists, self.days) = (targets, lists, days);
        self.asked &= state == actions::State::Waiting;
        (self.state, self.event) = (Some(state), event);
    }

    /// What there is to choose from for this value.
    fn options(&self, id: i64, value: Value) -> Vec<(String, Choice)> {
        let Some(card) = self.card(id) else { return vec![] };
        match value {
            Value::Title => vec![],
            Value::Minutes => MINUTES.map(|m| (length(m), Choice::Change(Change::Minutes(m)))).into(),
            Value::Day => {
                self.days.iter().map(|(d, name)| (name.clone(), Choice::Change(Change::Day(d.clone())))).collect()
            }
            Value::Time => {
                let all = card.shown.alternatives.iter();
                all.map(|(ms, name)| (name.clone(), Choice::Change(Change::Time(*ms)))).collect()
            }
            Value::Calendar => {
                let all = self.places(&card.shown.draft);
                all.iter().map(|t| (t.label(all), Choice::Calendar(t.id.clone()))).collect()
            }
        }
    }

    fn typed(&self, editing: &Editing) -> std::result::Result<Choice, &'static str> {
        let typed = editing.field.text.trim();
        match editing.value {
            Value::Title if typed.is_empty() => Err("Please enter a title."),
            Value::Title => Ok(Choice::Title(typed.to_owned())),
            Value::Minutes => {
                let minutes = parse_minutes(typed).ok_or("Please enter a duration such as 50 or 1:15.")?;
                Ok(Choice::Change(Change::Minutes(minutes)))
            }
            Value::Day => {
                let day = parse_day(typed, &self.days).ok_or("Please enter a day such as Dec 24 or Friday.")?;
                Ok(Choice::Change(Change::Day(day)))
            }
            Value::Time => {
                let time = parse_time(typed).filter(|t| *t < 24 * 60).ok_or("Please enter a time such as 14:30.")?;
                let day = self.card(editing.id).and_then(|c| c.shown.date.clone());
                Ok(Choice::At(day.ok_or("Please choose the day first.")?, time))
            }
            Value::Calendar => Err("Please choose a calendar."),
        }
    }
}

struct Loaded {
    cards: Vec<Card>,
    added: Vec<(summary::Step, &'static Icon)>,
    targets: Vec<Target>,
    lists: Vec<Target>,
    days: Vec<(String, String)>,
    state: actions::State,
    event: Option<String>,
}

/// `unsaved`: what could not be written yet counts, not what the database has.
fn load(conn: &Connection, planner: &Planner, meeting: &str, unsaved: Vec<(Place, Option<String>)>) -> Result<Loaded> {
    let mut list = actions::list(conn, planner, meeting, now())?;
    for (place, edited) in unsaved {
        let of = |a: &&mut actions::Action| !a.done && place == Place::Step(meeting.to_owned(), a.id);
        if let Some((action, edited)) = list.actions.iter_mut().find(of).zip(edited) {
            action.draft = serde_json::from_str::<actions::Edited>(&edited)?.1;
        }
    }
    let sql = "SELECT event_id, transcript_version FROM meetings WHERE id = ?1";
    let found = conn.query_row(sql, [meeting], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let (event, version) = found.unwrap_or_default();
    let about = |a: &actions::Action| {
        let seqs = a.sources.iter().filter_map(|(link, _)| link.rsplit_once('/')?.1.parse().ok());
        actions::about(&a.title, version, seqs)
    };
    let (done, open): (Vec<_>, Vec<_>) = list.actions.into_iter().partition(|a| a.done);
    let added = done.iter().map(|a| (about(a), glyph(&a.draft))).collect();
    let mut cards = Vec::new();
    for action in &open {
        let others: Vec<_> = open.iter().filter(|o| o.id != action.id).map(|o| o.draft.clone()).collect();
        let shown = shown(conn, planner, &action.draft, &others, None)?;
        let sources = action.sources.clone();
        cards.push(Card {
            id: action.id,
            about: about(action),
            sources,
            shown,
            changed: false,
            unsaved: false,
            busy: false,
            error: None,
        });
    }
    let places = |reminders: bool| {
        let any = open.iter().any(|a| match a.draft {
            Draft::Block { .. } => !reminders,
            Draft::Reminder { .. } => reminders,
            Draft::Mail { .. } => false,
        });
        if any { planner.targets(reminders).map(|t| t.0).unwrap_or_default() } else { vec![] }
    };
    let (targets, lists) = (places(false), places(true));
    let day = |i: i64| -> Result<(String, String)> {
        let sql = "SELECT date('now', 'localtime', ?1 || ' days'),
                       unixepoch(date('now', 'localtime', ?1 || ' days') || ' 12:00', 'utc') * 1000";
        let (day, noon): (String, i64) = conn.query_row(sql, [i], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok((day, short_day(&db::day_of(conn, noon)?, true)))
    };
    let days = if open.is_empty() { vec![] } else { (0..7).map(day).collect::<Result<_>>()? };
    Ok(Loaded { cards, added, targets, lists, days, state: list.state, event })
}

impl State {
    /// Reads the suggestions for the open meeting. What the user has changed on a card stays.
    pub fn load_steps(&self) {
        let (Some(open), Some(back)) = (&self.open, &self.back) else { return };
        let (id, edits) = (open.id.clone(), open.steps.edits);
        let (app, planner) = (back.app.clone(), back.planner.clone());
        let unsaved = self.unsaved.about(std::slice::from_ref(&id));
        back.store.run(move |conn| match load(conn, &planner, &id, unsaved) {
            Ok(new) => app.update(move |s: &mut State, tx: &mut Tx| {
                let Some(open) = s.open.as_mut().filter(|o| o.id == id) else { return };
                if open.steps.edits != edits {
                    return s.load_steps();
                }
                let asked = open.steps.asked;
                let other_event = open.steps.event != new.event;
                open.steps.set(new);
                if let (true, Some(Overlay::Mail(mail))) = (other_event, &mut open.overlay)
                    && let Some(card) = open.steps.card(mail.id)
                {
                    mail.to = TextEdit::new(addresses(&card.shown.draft));
                }
                let review = open.steps.review.take_if(|id| open.steps.cards.iter().any(|c| c.id == *id));
                // One that is gone can’t be edited any more.
                let edited = match &open.overlay {
                    Some(Overlay::Step(e)) => Some(e.id),
                    Some(Overlay::Mail(m)) => Some(m.id),
                    _ => None,
                };
                if edited.is_some_and(|id| open.steps.card(id).is_none()) {
                    open.overlay = None;
                }
                if asked && open.steps.cards.is_empty() && open.steps.state == Some(actions::State::Ready) {
                    let text = "Nothing in this meeting calls for a next step.".into();
                    s.note(Note { text, undo: None, instead: None, next: None, until: 0.0 }, tx);
                }
                if let Some(id) = review {
                    tx.scroll_into_view(format!("step-{id}-add"));
                    s.review_mail(id, tx);
                }
            }),
            Err(e) => eprintln!("Next steps: {e}"),
        });
    }

    /// The open meeting may belong to another event now.
    pub fn steps_follow_event(&self) {
        let Some(open) = self.open.as_ref().filter(|o| !o.steps.cards.is_empty()) else { return };
        if self.meetings.iter().any(|m| m.id == open.id && m.event != open.steps.event) {
            self.load_steps();
        }
    }

    /// The AI has looked at a meeting.
    pub fn steps_changed(&mut self, id: &str) {
        // The home page says which meetings have some.
        self.reload();
        if self.open.as_ref().is_some_and(|o| o.id == id) {
            self.load_steps();
        }
    }

    pub fn can_suggest_steps(&self) -> bool {
        self.open.as_ref().is_some_and(|o| {
            matches!(&o.summary, Some(Ok(s)) if s.html.is_some() && !s.up_next())
                && !o.steps.asked
                && !self.no_ai(&o.id)
                && o.steps.state.as_ref().is_some_and(|s| *s != actions::State::Waiting)
        })
    }

    pub fn suggest_steps(&mut self, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        tx.instant();
        open.steps.asked = true;
        open.steps.edits += 1;
        let id = open.id.clone();
        self.change(move |conn| actions::request(conn, &id), |s, (), _| s.load_steps());
    }

    /// Open suggestions of this page.
    pub fn open_steps(&self) -> usize {
        self.open.as_ref().filter(|o| !o.notes).map_or(0, |o| o.cards().count())
    }

    /// Moves the focus to the first suggestion.
    pub fn go_to_steps(&self, tx: &mut Tx) {
        if let Some(card) = self.open.as_ref().filter(|o| !o.notes).and_then(|o| o.in_order().first().copied()) {
            tx.scroll_into_view(format!("step-{card}"));
            tx.focus(format!("step-{card}-title"), true);
        }
    }

    /// What the user changed stays, also when the page or the app closes.
    pub fn save_steps(&mut self) {
        let Some(open) = &mut self.open else { return };
        let (meeting, event) = (open.id.clone(), open.steps.event.clone());
        let unsaved = open
            .steps
            .cards
            .iter_mut()
            .filter_map(|c| std::mem::take(&mut c.unsaved).then(|| (c.id, c.shown.draft.clone())));
        let unsaved: Vec<_> = unsaved.collect();
        // What is being loaded does not know it and may lack the whole card.
        open.steps.edits += u64::from(!unsaved.is_empty());
        for (id, draft) in unsaved {
            self.keep_step(&meeting, id, (event.clone(), draft));
        }
    }

    fn keep_step(&mut self, meeting: &str, id: i64, edited: actions::Edited) {
        match serde_json::to_string(&edited) {
            Ok(json) => self.keep(Place::Step(meeting.to_owned(), id), Some(json)),
            Err(e) => eprintln!("Next steps: {e}"),
        }
    }

    fn step_card(&mut self, id: i64) -> Option<&mut Card> {
        self.open.as_mut()?.steps.cards.iter_mut().find(|c| c.id == id)
    }

    fn edit_step(&mut self, id: i64, value: Value, tx: &mut Tx) {
        let Some(open) = &self.open else { return };
        let Some(card) = open.steps.card(id).filter(|c| !c.busy) else { return };
        // Never quietly today.
        let day_first = value == Value::Time && card.shown.date.is_none();
        let value = if day_first { Value::Day } else { value };
        let hint = day_first.then_some("The day first, then the time.");
        let field = TextEdit::new(if value == Value::Title { title(&card.shown.draft) } else { "" });
        let current = match (value, &card.shown.draft) {
            (Value::Minutes, Draft::Block { minutes, .. }) => MINUTES.iter().position(|m| m == minutes),
            (Value::Calendar, draft @ (Draft::Block { calendar, .. } | Draft::Reminder { calendar, .. })) => {
                open.steps.places(draft).iter().position(|t| Some(&t.id) == calendar.as_ref())
            }
            (Value::Day, _) => open.steps.days.iter().position(|(d, _)| Some(d) == card.shown.date.as_ref()),
            _ => None,
        };
        let editing = Editing { id, value, hint, field, cursor: current.unwrap_or(0), error: None };
        tx.focus_when_shown(FIELD, false);
        self.show(Overlay::Step(editing), tx);
    }

    /// Return in the field: what was typed, else the marked option.
    fn step_entered(&mut self, tx: &mut Tx) {
        tx.instant();
        let Some(open) = &mut self.open else { return };
        let Some(Overlay::Step(editing)) = &mut open.overlay else { return };
        let option = open.steps.options(editing.id, editing.value).into_iter().nth(editing.cursor);
        let choice = match option.filter(|_| editing.field.text.trim().is_empty()) {
            Some((_, choice)) => Ok(choice),
            None => open.steps.typed(editing),
        };
        match choice {
            Ok(choice) => {
                let id = editing.id;
                self.choose(id, choice, tx);
            }
            Err(e) => editing.error = Some(e.into()),
        }
    }

    /// A click next to the field: takes what was typed, like Return. What makes no sense is said once, then it goes.
    fn step_left(&mut self, tx: &mut Tx) {
        let Some(open) = &self.open else { return };
        let Some(Overlay::Step(e)) = &open.overlay else { return };
        let typed = e.field.text.trim();
        let same = match e.value {
            Value::Title => open.steps.card(e.id).is_none_or(|c| title(&c.shown.draft) == typed),
            _ => typed.is_empty(),
        };
        if same || e.error.is_some() { detail::close_overlay(self, tx) } else { self.step_entered(tx) }
    }

    /// The page or the app closes with a title still in its field: it counts, as with a click next to it.
    pub fn take_title(&mut self) {
        let Some(open) = &mut self.open else { return };
        let Some(Overlay::Step(e)) = open.overlay.take_if(|o| matches!(o, Overlay::Step(e) if e.value == Value::Title))
        else {
            return;
        };
        let (typed, card) = (e.field.text.trim(), open.steps.cards.iter_mut().find(|c| c.id == e.id));
        if let Some(card) = card.filter(|c| !typed.is_empty() && title(&c.shown.draft) != typed) {
            card.rename(typed.to_owned());
            (card.changed, card.unsaved) = (true, true);
        }
    }

    fn choose(&mut self, id: i64, choice: Choice, tx: &mut Tx) {
        detail::close_overlay(self, tx);
        let Some(others) = self.open.as_ref().map(|o| o.steps.others(id)) else { return };
        let back = self.back.as_ref().map(|b| (b.app.clone(), b.planner.clone()));
        let Some(card) = self.step_card(id) else { return };
        (card.changed, card.error) = (true, None);
        card.unsaved = matches!(choice, Choice::Title(_) | Choice::Calendar(_));
        let (day, change) = match choice {
            Choice::Title(new) => {
                card.rename(new);
                return self.save_steps();
            }
            Choice::Calendar(new) => {
                if let Draft::Block { calendar, own_calendar, .. } | Draft::Reminder { calendar, own_calendar, .. } =
                    &mut card.shown.draft
                {
                    // Only here, the setting stays.
                    (*calendar, *own_calendar) = (Some(new), true);
                }
                return self.save_steps();
            }
            Choice::Change(change) => (None, change),
            Choice::At(day, minutes) => (Some(day), Change::Time(minutes)),
        };
        // Nothing can be added until the time is known.
        card.busy = true;
        let draft = card.shown.draft.clone();
        let Some((meeting, event)) = self.open.as_ref().map(|o| (o.id.clone(), o.steps.event.clone())) else { return };
        let (Some((app, planner)), Some(back)) = (back, &self.back) else { return };
        back.store.run(move |conn| {
            let change = match (change, day) {
                (Change::Time(minutes), Some(day)) => actions::at(conn, &day, minutes).map(Change::Time),
                (change, _) => Ok(change),
            };
            // Asked for by the user, so no surprise.
            let expected = !matches!(change, Ok(Change::Minutes(_)));
            let new = change.and_then(|c| shown(conn, &planner, &draft, &others, Some(c))).map_err(|e| e.to_string());
            app.update(move |s: &mut State, tx: &mut Tx| {
                // Also if the user has left the page meanwhile.
                if let Ok(new) = &new {
                    s.keep_step(&meeting, id, (event, new.draft.clone()));
                }
                let Some(open) = s.open.as_mut().filter(|o| o.id == meeting) else { return };
                // On another visit, what is on its way does not know it yet.
                open.steps.edits += 1;
                tx.instant();
                let Some(card) = s.step_card(id) else { return s.load_steps() };
                card.busy = false;
                match new {
                    Ok(new) => {
                        let start = |time: &str| time.split('–').next().map(str::to_owned);
                        let same = card.shown.date == new.date && start(&card.shown.time) == start(&new.time);
                        let both = !card.shown.time.is_empty() && !new.time.is_empty();
                        card.shown = Shown { moved: !expected && !same && both, ..new };
                    }
                    Err(e) => card.error = Some(e),
                }
            });
        });
    }

    /// Does what the card says.
    fn add_step(&mut self, id: i64, tx: &mut Tx) {
        let Some(back) = &self.back else { return };
        let app = back.app.clone();
        let Some(card) = self.step_card(id).filter(|c| !c.busy && c.shown.is_complete()) else { return };
        (card.busy, card.error) = (true, None);
        let (draft, day, time) = (card.shown.draft.clone(), card.shown.day.clone(), card.shown.time.clone());
        let place = self.open.as_ref().and_then(|o| o.steps.calendar(&draft));
        tx.instant();
        // macOS only asks now that there is something to add.
        if matches!(draft, Draft::Reminder { .. }) {
            let granted = move |access: Access| {
                let to = place.as_ref().map_or(" to Reminders".into(), |p| format!(" to {p}"));
                let (draft, text) = (draft.clone(), format!("Added{to}: {day}, {time}"));
                app.update(move |s: &mut State, _: &mut Tx| {
                    if access == Access::Granted {
                        return s.accept_step(id, draft, text, false);
                    }
                    if let Some(card) = s.step_card(id) {
                        (card.busy, card.error) = (false, Some(REMINDERS.into()));
                    }
                });
            };
            std::thread::spawn(move || match calendar::reminders_access() {
                Access::NotAsked => calendar::request_reminders(granted),
                access => granted(access),
            });
            return;
        }
        let text = format!("Added to {}: {day}, {time}", place.as_deref().unwrap_or("the calendar"));
        self.accept_step(id, draft, text, false);
    }

    /// `opens`: a mail goes on in the mail program.
    fn accept_step(&mut self, id: i64, draft: Draft, text: String, opens: bool) {
        let Some(back) = &self.back else { return };
        let Some(meeting) = self.open.as_ref().map(|o| o.id.clone()) else { return };
        let (app, planner) = (back.app.clone(), back.planner.clone());
        back.store.run(move |conn| {
            let done = actions::accept(conn, &planner, id, &draft, now()).and_then(|link| {
                if let Some(link) = link.filter(|_| opens)
                    && let Err(e) = open_outside(&link)
                {
                    actions::undo(conn, &planner, id)?;
                    return Err(format!("Your mail program can’t be opened: {e}").into());
                }
                Ok(())
            });
            let done = done.map_err(|e| e.to_string());
            app.update(move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                match done {
                    Ok(()) => {
                        let undo = Revert::Step { id, added: true };
                        if s.step_added(id, &text, tx) {
                            s.quiet_note(text, undo, tx);
                        } else {
                            s.note(Note { text, undo: Some(undo), instead: None, next: None, until: 0.0 }, tx);
                        }
                        s.steps_changed(&meeting);
                    }
                    Err(e) => match s.step_card(id) {
                        Some(card) => (card.busy, card.error) = (false, Some(e)),
                        None => s.failed(e, tx),
                    },
                }
            });
        });
    }

    /// Leaves a line in place of the card, if it is still there to see.
    fn step_added(&mut self, id: i64, text: &str, tx: &mut Tx) -> bool {
        let Some(open) = &mut self.open else { return false };
        let at = open.step_lines().iter().position(|l| matches!(l, Line::Card(c) if c.id == id));
        let Some(at) = at else { return false };
        let next = after(&open.in_order(), id).map(|next| format!("step-{next}-title"));
        let steps = &mut open.steps;
        let card = steps.card(id).unwrap();
        let draft = &card.shown.draft;
        let done = Done { id, at, title: title(draft).to_owned(), text: text.to_owned(), about: card.about.clone() };
        steps.done.push(done);
        steps.done.sort_by_key(|d| d.at);
        steps.cards.retain(|c| c.id != id);
        tx.focus(next.unwrap_or_else(|| format!("step-{id}-undo")), false);
        !open.notes
    }

    fn remove_step(&mut self, id: i64, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let Some(i) = open.steps.cards.iter().position(|c| c.id == id) else { return };
        let at = open.step_lines().iter().position(|l| matches!(l, Line::Card(c) if c.id == id));
        let next = after(&open.in_order(), id);
        if let Some(at) = at {
            open.steps.done.iter_mut().filter(|d| d.at > at).for_each(|d| d.at -= 1);
        }
        open.steps.cards.remove(i);
        open.steps.edits += 1;
        // The keyboard goes on with the next one.
        if let Some(next) = next {
            tx.focus(format!("step-{next}-title"), false);
        }
    }

    fn dismiss_step(&mut self, id: i64, tx: &mut Tx) {
        tx.instant();
        // For undo.
        self.save_steps();
        self.remove_step(id, tx);
        self.change(
            move |conn| actions::dismiss(conn, id, true),
            move |s, (), tx| {
                let (text, undo) = ("Dismissed the suggestion.".into(), Some(Revert::Step { id, added: false }));
                s.note(Note { text, undo, instead: None, next: None, until: 0.0 }, tx);
            },
        );
    }

    pub fn undo_step(&mut self, id: i64, added: bool) {
        let Some(planner) = self.back.as_ref().map(|b| b.planner.clone()) else { return };
        self.change(
            move |conn| if added { actions::undo(conn, &planner, id) } else { actions::dismiss(conn, id, false) },
            |s, (), _| s.load_steps(),
        );
    }

    /// Shows a mail that was just added to the suggestions, unless the user has moved on.
    pub fn review_when_loaded(&mut self, meeting: &str, id: i64) {
        if let Some(open) = self.open.as_mut().filter(|o| o.id == meeting) {
            open.steps.review = Some(id);
        }
        self.steps_changed(meeting);
    }

    fn review_mail(&mut self, id: i64, tx: &mut Tx) {
        let Some(card) = self.step_card(id).filter(|c| !c.busy) else { return };
        let Draft::Mail { subject, body, .. } = &card.shown.draft else { return };
        let to = addresses(&card.shown.draft);
        let field = |s: &str| TextEdit::new(s);
        let mail = Mail { id, to: field(&to), subject: field(subject), body: field(body.as_str()), error: None };
        tx.focus_when_shown("mail-body", false);
        self.show(Overlay::Mail(mail), tx);
    }

    /// The card takes over what was written, so that nothing is lost when the text closes.
    fn mail_changed(&mut self, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let Some(Overlay::Mail(mail)) = &mut open.overlay else { return };
        mail.error = None;
        let Some(card) = open.steps.cards.iter_mut().find(|c| c.id == mail.id) else { return };
        let Draft::Mail { to, subject, body } = &mut card.shown.draft else { return };
        let known = std::mem::take(to);
        let typed = mail.to.text.split([',', ';', ' ', '\n']).map(str::trim).filter(|a| !a.is_empty());
        *to = typed
            .map(|email| {
                let name = known.iter().find(|r| r.email.as_deref() == Some(email)).map(|r| r.name.clone());
                Recipient { name: name.unwrap_or_else(|| email.to_owned()), email: Some(email.to_owned()) }
            })
            // Whoever has no address yet is still named on the card.
            .chain(known.iter().filter(|r| r.email.is_none()).cloned())
            .collect();
        (*subject, *body) = (mail.subject.text.clone(), mail.body.text.clone());
        card.unsaved = true;
        if std::mem::replace(&mut card.changed, true) {
            open.save_soon(tx);
        } else {
            // From the first letter on it is the user's, so that a new answer of the AI does not replace it.
            self.save_steps();
        }
    }

    fn mail_done(&mut self, opens: bool, tx: &mut Tx) {
        self.mail_changed(tx);
        self.save_steps();
        let Some(Overlay::Mail(mail)) = self.open.as_mut().and_then(|o| o.overlay.as_mut()) else { return };
        tx.instant();
        let wrong = mail.to.text.split([',', ';', ' ', '\n']).find(|a| !a.is_empty() && !actions::is_address(a));
        if let Some(wrong) = wrong {
            mail.error = Some(format!("“{wrong}” is not a valid address."));
            return;
        }
        let (id, body) = (mail.id, mail.body.text.clone());
        let Some(card) = self.step_card(id).filter(|c| !c.busy) else { return };
        card.busy = true;
        let draft = card.shown.draft.clone();
        detail::close_overlay(self, tx);
        let text = if opens {
            "Opened as a draft in your mail program"
        } else {
            tx.copy(body);
            "Copied the text of the mail"
        };
        self.accept_step(id, draft, text.into(), opens);
    }
}

/// The suggestion below this one, else the one above.
fn after(all: &[i64], id: i64) -> Option<i64> {
    all.iter().skip_while(|c| **c != id).nth(1).or(all.iter().rfind(|c| **c != id)).copied()
}

fn addresses(draft: &Draft) -> String {
    let Draft::Mail { to, .. } = draft else { return String::new() };
    to.iter().filter_map(|r| r.email.as_deref()).collect::<Vec<_>>().join(", ")
}

/// Who gets a mail, with the address, since a name alone does not show a wrong one.
fn recipients(to: &[Recipient]) -> String {
    let one = |r: &Recipient| match &r.email {
        Some(email) if *email == r.name => email.clone(),
        Some(email) => format!("{} ({email})", r.name),
        None => format!("{} (no address)", r.name),
    };
    match to {
        [] => "Draft of a mail".into(),
        to => format!("To {}", to.iter().map(one).collect::<Vec<_>>().join(", ")),
    }
}

fn title(draft: &Draft) -> &str {
    match draft {
        Draft::Block { title, .. } | Draft::Reminder { title, .. } => title,
        Draft::Mail { subject, .. } => subject,
    }
}

fn glyph(draft: &Draft) -> &'static Icon {
    match draft {
        Draft::Block { .. } => &glyphs::CALENDAR,
        Draft::Reminder { .. } => &BELL,
        Draft::Mail { .. } => &MAIL,
    }
}

impl Shown {
    /// Every value is there, so that nothing happens the card does not show.
    fn is_complete(&self) -> bool {
        match &self.draft {
            Draft::Block { start_ms, calendar, .. } => start_ms.is_some() && calendar.is_some(),
            Draft::Reminder { due_ms, .. } => due_ms.is_some(),
            Draft::Mail { .. } => true,
        }
    }
}

impl Steps {
    /// Where this can go.
    fn places(&self, draft: &Draft) -> &[Target] {
        if matches!(draft, Draft::Reminder { .. }) { &self.lists } else { &self.targets }
    }

    fn calendar(&self, draft: &Draft) -> Option<String> {
        let (Draft::Block { calendar, .. } | Draft::Reminder { calendar, .. }) = draft else { return None };
        let all = self.places(draft);
        all.iter().find(|t| Some(&t.id) == calendar.as_ref()).map(|t| t.label(all))
    }
}

// Views

/// What stands right below the tasks, by the id of the reference of each.
pub fn at_tasks(s: &State, open: &Open, axis: Axis, k: &Kit) -> HashMap<String, Vec<El>> {
    let mut found: HashMap<String, Vec<El>> = HashMap::new();
    if open.notes {
        return found;
    }
    for line in open.step_lines() {
        if let Some((_, id)) = open.place(&line) {
            let seqs = Source::parse(&id).map(|s| s.seqs).unwrap_or_default();
            let said = open.lines().iter().filter(|l| seqs.contains(&l.seq)).map(|l| l.start_ms).collect();
            found.entry(id).or_default().push(line_view(s, open, &line, Some(said), axis, k));
        }
    }
    found
}

/// `said`: times the task it stands below already shows; `None`: it stands for itself.
fn line_view(s: &State, open: &Open, line: &Line, said: Option<Vec<i64>>, axis: Axis, k: &Kit) -> El {
    match line {
        Line::Card(c) => step(s, &open.steps, c, said, axis, k).key(format!("step-{}", c.id)),
        Line::Done(d) => done(d, k).key(format!("step-{}-done", d.id)),
    }
}

/// Below the summary: what belongs to none of its tasks. `None` if there is nothing to suggest.
pub fn section(s: &State, open: &Open, axis: Axis, k: &Kit) -> Option<El> {
    let steps = &open.steps;
    let quiet = |s: &str| text(s.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap();
    let lines = open.step_lines();
    let loose: Vec<_> = lines.iter().filter(|line| open.place(line).is_none()).collect();
    let content = if !loose.is_empty() || steps.asked {
        let looking = if lines.is_empty() { "Looking for something worth doing…" } else { "Looking for more…" };
        let loose = loose.into_iter().map(|line| line_view(s, open, line, None, axis, k));
        col().w_full().gap(8.0).children(loose.collect::<Vec<_>>()).children(steps.asked.then(|| quiet(looking)))
    } else if let (true, Some(actions::State::Failed(e))) = (lines.is_empty(), &steps.state) {
        let again = Button::new("Try again").variant(ButtonVariant::Neutral).control_size(ControlSize::Small);
        let again = again.on_press(|s: &mut State, tx: &mut Tx| s.suggest_steps(tx)).build(k).key("steps-again");
        row().w_full().gap(10.0).center_y().child(quiet(e).shrink()).child(again)
    } else {
        return None;
    };
    let head = text("Next steps").font(HEADING).color(k.c.text_base).role("heading").pb(8.0);
    Some(col().key("steps").w_full().pt(above_heading(axis) - 4.0).child(head).child(content.pl(INDENT)))
}

const STEP: TextStyle = TextStyle::new(13.0, 500.0).lh(20.0);
const VALUE: TextStyle = TextStyle::new(12.5, 400.0).lh(20.0).features("\"tnum\"");

fn done(d: &Done, k: &Kit) -> El {
    let id = d.id;
    let undo = Button::new("Undo")
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut State, _: &mut Tx| {
            s.forget_step(id);
            s.undo_step(id, true);
        })
        .build(k)
        .label(format!("Undo “{}”", d.title))
        .key(format!("step-{id}-undo"));
    let line = |s: &str, font| text(s.to_owned()).font(font).color(k.c.text_muted).truncate();
    let words = col().grow(1.0).min_w(0.0).child(line(&d.title, STEP)).child(line(&d.text, VALUE));
    let row = row().w_full().pt(3.0).pb(5.0).gap(10.0).items_start();
    row.child(icon(&glyphs::CHECK, 16.0).color(k.c.icon_muted).mt(2.0)).child(words).child(undo)
}

fn step(s: &State, steps: &Steps, c: &Card, near: Option<Vec<i64>>, axis: Axis, k: &Kit) -> El {
    let id = c.id;
    let shown = &c.shown;
    let key = |value: &str| format!("step-{id}-{value}");
    let value = |label: &str, missing: &str, value: Value, changed: bool, help: &'static str| {
        let set = !label.is_empty();
        let label = if set { label } else { missing };
        let color = if set && !changed { k.c.text_muted } else { k.c.text_accent };
        let label = text(label.to_owned()).font(VALUE).color(color).truncate().shrink();
        let chip = pressed_chip(row().child(label), false, k).px(5.0).py(0.0).radius(5.0).max_w(220.0);
        let chip = if set { chip } else { chip.fill(k.c.text_accent.alpha(0.1)) };
        chip.key(key(value.name())).help(help).on_press(move |s: &mut State, tx: &mut Tx| s.edit_step(id, value, tx))
    };
    let dot = || text("·").font(VALUE).color(k.c.text_muted).a11y_hidden();
    let mut values = row().w_full().flex_wrap().gap(1.0).center_y().ml(-5.0);
    let mut hints: Vec<String> = Vec::new();
    match &shown.draft {
        Draft::Block { minutes, .. } => {
            if steps.targets.is_empty() && s.manage.access != Some(Access::Granted) {
                let denied = s.manage.access == Some(Access::Denied);
                let ask = if denied {
                    "Meety needs access to your calendar to find a free time."
                } else {
                    "Connect your calendar to find a free time."
                };
                hints.push(ask.into());
                let connect = Button::new("Calendar settings…").variant(ButtonVariant::Neutral);
                let connect = connect
                    .control_size(ControlSize::Small)
                    .on_press(|s: &mut State, tx: &mut Tx| s.open_settings_at(Area::Calendar, tx))
                    .build(k)
                    .key(key("connect"));
                values = values
                    .child(value(&length(*minutes), "", Value::Minutes, false, "Change the duration"))
                    .child(connect.ml(6.0));
            } else {
                let calendar = steps.calendar(&shown.draft).unwrap_or_default();
                values = values
                    .child(value(&shown.day, "Choose day", Value::Day, shown.moved, "Change the day"))
                    .child(dot())
                    .child(value(&shown.time, "Choose time", Value::Time, shown.moved, "Change the time"))
                    .child(dot())
                    .child(value(&length(*minutes), "", Value::Minutes, false, "Change the duration"))
                    .child(dot())
                    .child(value(&calendar, "Choose calendar", Value::Calendar, false, "Change the calendar"));
                if steps.targets.is_empty() {
                    hints.push("There is no calendar Meety can add something to.".into());
                } else if shown.date.is_none() {
                    hints.push("There is no free time for this before it is due.".into());
                } else if shown.time.is_empty() {
                    let day = if shown.day == "Today" { "today".into() } else { format!("on {}", shown.day) };
                    let length = length(*minutes);
                    hints.push(format!("No free {length} {day}. Choose a time or make it shorter."));
                }
            }
        }
        Draft::Reminder { .. } => {
            values = values
                .child(value(&shown.day, "Choose day", Value::Day, false, "Change the day"))
                .child(dot())
                .child(value(&shown.time, "Choose time", Value::Time, false, "Change the time"));
            // Not known before macOS has allowed it, and nothing to choose with only one.
            if steps.lists.len() > 1 {
                let list = steps.calendar(&shown.draft).unwrap_or_default();
                values =
                    values.child(dot()).child(value(&list, "Choose list", Value::Calendar, false, "Change the list"));
            }
        }
        Draft::Mail { to, .. } => {
            let to = recipients(to);
            let line = text(to.clone()).font(VALUE).color(k.c.text_muted).wrap().max_lines(2);
            let line = col().key(key("to")).help(to).min_w(0.0).shrink().child(line);
            values = row().w_full().gap(6.0).items_start().child(line);
        }
    };
    hints.extend(shown.moved.then(|| "Moved to the next free time that is long enough.".into()));
    hints.extend(shown.overlaps.then(|| "Something else is in your calendar at that time.".into()));
    hints.extend(shown.late.then(|| "Later than mentioned in the meeting.".into()));
    let link = |i: usize, (link, ms): &(String, i64), chip: El| {
        let link = link.clone();
        k.focus_ring(k.interactive(chip.role("button").focusable(true)), 2.0, 0.0)
            .group_opacity(0.0, 1.0)
            .key(key(&format!("said-{i}")))
            .help("Show where this was said")
            .label(format!("Show where this was said, at {}", clock(*ms)))
            .on_press(move |s: &mut State, tx: &mut Tx| s.open_reference(&link, tx))
    };
    let time = |ms: i64, color| text(clock(ms)).color(color).nowrap();
    let alone = near.is_none();
    let near = near.unwrap_or_default();
    let said = c.sources.iter().filter(|(_, ms)| !near.contains(ms)).take(2).enumerate();
    let mut said: Vec<_> = said.collect();
    // Where a line has its time, if there is no line above that shows it.
    let margin = (alone && !said.is_empty()).then(|| {
        let (i, source) = said.remove(0);
        let label = time(source.1, k.c.text_muted).font(TIME);
        let button = link(i, source, row().px(6.0).py(5.0).radius(7.0).child(label));
        let (left, right) = (axis.at + INDENT, axis.gap + INDENT);
        row().w(left).justify_end().absolute(-right - left, -2.0).child(button)
    });
    let said = said.into_iter().map(|(i, source)| {
        let label = time(source.1, k.c.text_accent).font(VALUE);
        link(i, source, row().px(4.0).radius(5.0).child(label))
    });
    values = values.children(said.collect::<Vec<_>>());

    let mail = matches!(shown.draft, Draft::Mail { .. });
    let name = text(title(&shown.draft).to_owned()).font(STEP).color(k.c.text_base).wrap().max_lines(2);
    let name = col().radius(6.0).px(4.0).mx(-4.0).child(name);
    let name = k.focus_ring(k.interactive(name.role("button").focusable(true)), 2.0, 0.0).key(key("title"));
    let name = name.help(if mail { "Review the mail" } else { "Change the title" }).on_press(
        move |s: &mut State, tx: &mut Tx| {
            if mail { s.review_mail(id, tx) } else { s.edit_step(id, Value::Title, tx) }
        },
    );
    let add = Button::new(if mail { "Review" } else { "Add" })
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .disabled(c.busy || !shown.is_complete())
        .on_press(move |s: &mut State, tx: &mut Tx| if mail { s.review_mail(id, tx) } else { s.add_step(id, tx) })
        .build(k)
        .label(format!("{} “{}”", if mail { "Review" } else { "Add" }, title(&shown.draft)))
        .key(key("add"));
    let no = small(&glyphs::CLOSE, "Dismiss", &key("dismiss"), k)
        .label(format!("Dismiss “{}”", title(&shown.draft)))
        .on_press(move |s: &mut State, tx: &mut Tx| s.dismiss_step(id, tx));
    let hint = |s: &str| text(s.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap().pt(4.0);
    let buttons = row().gap(10.0).center_y().mr(-2.0).child(add).child(no);
    let main = col()
        .grow(1.0)
        .min_w(0.0)
        .child(row().w_full().child(name.shrink().min_w(0.0)))
        .child(values)
        .children(hints.iter().map(|h| hint(h)))
        .children(c.error.as_ref().map(|e| hint(e).color(k.c.danger.fg).key(key("error"))));
    row()
        .w_full()
        .pt(3.0)
        .pb(5.0)
        .gap(10.0)
        .items_start()
        .hover_group()
        .children(margin)
        .child(icon(glyph(&shown.draft), 16.0).color(k.c.icon_muted).mt(2.0))
        .child(main)
        .child(buttons)
}

impl Value {
    fn name(self) -> &'static str {
        match self {
            Value::Title => "title",
            Value::Minutes => "minutes",
            Value::Day => "day",
            Value::Time => "time",
            Value::Calendar => "calendar",
        }
    }
}

fn error(e: &str, k: &Kit) -> El {
    text(e.to_owned()).font(k.ty.ui).color(k.c.danger.fg).wrap().px(8.0).pt(6.0)
}

pub fn value_view(open: &Open, e: &Editing, k: &Kit, glass: bool, layer: &mut Vec<El>) {
    let (label, placeholder) = match e.value {
        Value::Title => ("Title", "Title"),
        Value::Minutes => ("Duration", "Other, such as 50 or 1:15"),
        Value::Day => ("Day", "Other, such as Dec 24"),
        Value::Time => ("Time", "Other, such as 14:30"),
        Value::Calendar => ("Calendar", ""),
    };
    let options = open.steps.options(e.id, e.value);
    let count = options.len();
    let typing = !e.field.text.trim().is_empty();
    let id = e.id;
    let rows = options.into_iter().enumerate().map(|(i, (name, choice))| {
        let line = row().w_full().min_h(30.0).px(10.0).radius(8.0).center_y().role("option").focusable(false);
        let line = line.preserve_focus_on_press(true).key(format!("step-option-{i}"));
        let line = line.child(text(name).font(k.ty.ui).color(k.c.text_base).truncate().shrink());
        let line = k.interactive(line).on_press(move |s: &mut State, tx: &mut Tx| s.choose(id, choice.clone(), tx));
        if i == e.cursor && !typing { line.fill(k.c.pressed) } else { line }
    });
    let list = col().w_full().role("listbox").children(rows.collect::<Vec<_>>());
    let keys = move |s: &mut State, ev: &KeyEvent, tx: &mut Tx| {
        let Some(Overlay::Step(e)) = s.open.as_mut().and_then(|o| o.overlay.as_mut()) else { return false };
        match ev.key {
            Key::Down => e.cursor = (e.cursor + 1).min(count.saturating_sub(1)),
            Key::Up => e.cursor = e.cursor.saturating_sub(1),
            Key::Enter => s.step_entered(tx),
            _ => return false,
        }
        tx.instant();
        true
    };
    let field = TextInput::new(&e.field)
        .label(label)
        .placeholder(placeholder)
        .width(None)
        .on_edit_opt(|s: &mut State| match s.open.as_mut()?.overlay.as_mut()? {
            Overlay::Step(e) => Some(&mut e.field),
            _ => None,
        })
        .on_change(|s: &mut State, _: &mut Tx| {
            if let Some(Overlay::Step(e)) = s.open.as_mut().and_then(|o| o.overlay.as_mut()) {
                e.error = None;
            }
        })
        .on_key(keys)
        .build(k)
        .key(FIELD);
    let anchor = format!("step-{id}-{}", e.value.name());
    // Nothing to type for a calendar, but the list needs the keys.
    let field = if e.value == Value::Calendar {
        list.key(FIELD).focusable(true).on_key(keys)
    } else {
        col().w_full().gap(6.0).child(field).child(list)
    };
    // Escape forgets what was typed, only a click outside gets to `step_left`.
    let field = field.on_escape(detail::close_overlay);
    detail::popover("step-value", label, k, glass)
        .on_close_tx(State::step_left)
        .anchor_key(anchor.clone())
        .focus_return_key(anchor)
        .placement(Placement::BottomStart)
        .width(if e.value == Value::Title { 380.0 } else { 240.0 })
        .child(col().w_full().children(
            e.hint.map(|h| text(h).font(k.ty.ui).color(k.c.text_muted).wrap().px(8.0).pb(6.0).key("step-field-hint")),
        ))
        .child(field)
        .child(col().w_full().children(e.error.as_ref().map(|e| error(e, k).key("step-field-error"))))
        .build_overlay(k, layer);
}

/// The AI does not get lines the user wrote or changed, as a mail could repeat what is private in them. So it does not
/// know of a corrected deadline either.
fn edited_hint(s: &State, open: &Open) -> Option<&'static str> {
    let edited = matches!(&open.summary, Some(Ok(summary)) if summary.edited);
    let from_notes = s.meetings.iter().any(|m| m.id == open.id && m.from_notes);
    edited.then_some(match from_notes {
        true => "You edited the summary. This email goes by your notes, so check dates and numbers.",
        false => "You edited the summary. This email goes by what was said, so check dates and numbers.",
    })
}

pub fn mail_view(s: &State, open: &Open, m: &Mail, k: &Kit, glass: bool, layer: &mut Vec<El>) {
    fn field(s: &mut State, of: fn(&mut Mail) -> &mut TextEdit) -> Option<&mut TextEdit> {
        match s.open.as_mut()?.overlay.as_mut()? {
            Overlay::Mail(mail) => Some(of(mail)),
            _ => None,
        }
    }
    let line = |edit: &TextEdit, label: &'static str, hint: &'static str, of: fn(&mut Mail) -> &mut TextEdit| {
        let input = TextInput::new(edit)
            .label(label)
            .placeholder(hint)
            .width(None)
            .on_edit_opt(move |s: &mut State| field(s, of))
            .on_change(|s: &mut State, tx: &mut Tx| s.mail_changed(tx))
            .build(k)
            .key(format!("mail-{}", label.to_lowercase()));
        let name = text(label).font(k.ty.ui).color(k.c.text_muted).w(56.0);
        row().w_full().gap(8.0).pb(6.0).center_y().child(name).child(col().grow(1.0).min_w(0.0).child(input))
    };
    let body = TextArea::new(&m.body)
        .width(None)
        .auto_grow(6, if s.height.get() < 560.0 { 6 } else { 14 })
        .return_inserts_newline(true)
        .line_home_end(true)
        .scroll_bar(true)
        .label("Text")
        .on_edit_opt(|s: &mut State| field(s, |m| &mut m.body))
        .on_change(|s: &mut State, tx: &mut Tx| s.mail_changed(tx))
        .build(k)
        .key("mail-body");
    let missing: Vec<&str> = match open.steps.card(m.id).map(|c| &c.shown.draft) {
        Some(Draft::Mail { to, .. }) => to.iter().filter(|r| r.email.is_none()).map(|r| &*r.name).collect(),
        _ => vec![],
    };
    let missing = (!missing.is_empty()).then(|| {
        let hint = format!("No address known for {}.", missing.join(", "));
        text(hint).font(k.ty.ui).color(k.c.text_muted).wrap().px(8.0).pb(6.0)
    });
    let edited = edited_hint(s, open)
        .map(|hint| text(hint).font(k.ty.ui).color(k.c.text_muted).wrap().px(8.0).pt(6.0).key("mail-edited"));
    let copy = Button::new("Copy text")
        .variant(ButtonVariant::Ghost)
        .on_press(|s: &mut State, tx: &mut Tx| s.mail_done(false, tx))
        .build(k)
        .key("mail-copy");
    let go = Button::new("Open in Mail")
        .variant(ButtonVariant::Contrast)
        .on_press(|s: &mut State, tx: &mut Tx| s.mail_done(true, tx))
        .build(k)
        .key("mail-open")
        .help("Opens a draft in your mail program. Nothing is sent.");
    let anchor = format!("step-{}-add", m.id);
    detail::popover("mail", "Mail", k, glass)
        .on_close_tx(detail::close_overlay)
        .anchor_key(anchor.clone())
        .focus_return_key(anchor)
        .placement(Placement::TopEnd)
        .width(480.0)
        .child(line(&m.to, "To", "Addresses", |m| &mut m.to))
        .child(col().w_full().children(missing))
        .child(line(&m.subject, "Subject", "Subject", |m| &mut m.subject))
        .child(body)
        .child(col().w_full().children(edited))
        .child(col().w_full().children(m.error.as_ref().map(|e| error(e, k).key("mail-error"))))
        .child(row().w_full().gap(6.0).justify_end().pt(8.0).child(copy).child(go))
        .build_overlay(k, layer);
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::detail::DOC;
    use crate::ui::tests::{opened, wait};
    use rune::{Mods, Runtime};
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;

    type App = (Runtime<State>, PathBuf, Sender<&'static str>);

    /// The open meeting with a block of 50 minutes, a reminder and a mail.
    pub fn setup(name: &str) -> App {
        let (mut rt, dir, say) = opened(name, "Text");
        std::fs::write(dir.join("calendar.json"), "[]").unwrap();
        let conn = db::open(&dir).unwrap();
        conn.execute_batch(
            r#"INSERT INTO action_runs (meeting_id, state, calls, finished) SELECT id, transcript_version || ':' ||
                   (SELECT count(*) FROM segments WHERE meeting_id = id), 1, 1 FROM meetings WHERE id = 'm1';
               INSERT INTO actions (meeting_id, state, kind, content, sources)
               SELECT 'm1', state, json_extract(value, '$.kind'), value, '[[0, 0]]' FROM action_runs, json_each('[
                 {"kind":"block","title":"Write offer","start_ms":null,"minutes":50,"calendar":null,"from":null,"until":null},
                 {"kind":"reminder","title":"Call Ben","due_ms":null,"from":null,"until":null},
                 {"kind":"mail","to":[{"name":"Anna","email":null}],"subject":"Slides","body":"Hi Anna"}]');"#,
        )
        .unwrap();
        rt.update(|s, _| s.steps_changed("m1"));
        wait(&mut rt, |s| cards(s).len() == 3 && s.meetings[0].steps == 3);
        (rt, dir, say)
    }

    fn cards(s: &State) -> &[Card] {
        s.open.as_ref().map_or(&[], |o| &o.steps.cards)
    }

    /// The name of the calendar or list on each card.
    pub fn calendars(s: &State) -> Vec<Option<String>> {
        cards(s).iter().map(|c| s.open.as_ref()?.steps.calendar(&c.shown.draft)).collect()
    }

    fn press(rt: &mut Runtime<State>, key: Key, cmd: bool) {
        rt.key(KeyEvent { key, mods: Mods { cmd, ..Default::default() } });
        rt.frame(1.0 / 60.0);
    }

    pub fn click(rt: &mut Runtime<State>, key: &str) {
        rt.update({
            let key = key.to_owned();
            move |_, tx| tx.scroll_into_view(key)
        });
        (0..40).for_each(|_| _ = rt.frame(1.0 / 60.0));
        rt.click(key);
        rt.frame(1.0 / 60.0);
    }

    fn created(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("calendar.created.json")).unwrap_or_default()
    }

    #[test]
    fn a_block_is_added_as_shown_after_changing_only_its_duration() {
        let (mut rt, dir, _say) = setup("steps-block");
        let before = cards(&rt.state)[0].shown.clone();
        assert!(before.is_complete());
        click(&mut rt, "step-1-minutes");
        press(&mut rt, Key::Text("abc".into()), false);
        press(&mut rt, Key::Enter, false);
        assert!(rt.find("step-field-error").is_some());
        // Escape only closes the field.
        press(&mut rt, Key::Escape, false);
        assert!(rt.state.open.as_ref().unwrap().overlay.is_none());
        click(&mut rt, "step-1-minutes");
        press(&mut rt, Key::Text("0:45".into()), false);
        press(&mut rt, Key::Enter, false);
        wait(&mut rt, |s| !cards(s)[0].busy);
        let shown = cards(&rt.state)[0].shown.clone();
        assert!(matches!(shown.draft, Draft::Block { minutes: 45, .. }) && shown.day == before.day && !shown.moved);

        // Loading again does not take the change back.
        rt.update(|s, _| {
            s.open.as_mut().unwrap().steps.state = None;
            s.load_steps();
        });
        wait(&mut rt, |s| s.open.as_ref().unwrap().steps.state.is_some());
        let shown = cards(&rt.state)[0].shown.clone();
        assert!(matches!(shown.draft, Draft::Block { minutes: 45, .. }));

        click(&mut rt, "step-1-add");
        let Draft::Block { start_ms: Some(start), .. } = shown.draft else { panic!() };
        wait(&mut rt, |s| cards(s).len() == 2 && !s.open.as_ref().unwrap().steps.done.is_empty());
        let text = created(&dir);
        assert!(text.contains(&start.to_string()) && text.contains(&(start + 45 * 60_000).to_string()), "{text}");
        // The page says so itself, in place of the card.
        let open = rt.state.open.as_ref().unwrap();
        assert!(matches!(open.step_lines()[0], Line::Done(d) if d.text.contains(&shown.time)));
        assert!(rt.state.manage.note.is_none());
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| cards(s).len() == 3 && s.open.as_ref().unwrap().steps.done.is_empty());
        assert!(!created(&dir).contains("Write offer"), "{}", created(&dir));
        click(&mut rt, "step-1-add");
        wait(&mut rt, |s| cards(s).len() == 2 && !s.open.as_ref().unwrap().steps.done.is_empty());
        click(&mut rt, "step-1-undo");
        wait(&mut rt, |s| cards(s).len() == 3 && s.open.as_ref().unwrap().steps.done.is_empty());
        assert!(!created(&dir).contains("Write offer"), "{}", created(&dir));

        click(&mut rt, "step-1-dismiss");
        wait(&mut rt, |s| cards(s).len() == 2 && s.manage.note.is_some());
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| cards(s).len() == 3);

        // What was added before does not speak up again once something else is taken back, but can be taken back next.
        click(&mut rt, "step-1-add");
        wait(&mut rt, |s| cards(s).len() == 2 && !s.open.as_ref().unwrap().steps.done.is_empty());
        click(&mut rt, "step-2-dismiss");
        wait(&mut rt, |s| cards(s).len() == 1 && s.manage.note.is_some());
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| cards(s).len() == 2);
        assert!(rt.state.manage.note.is_none(), "the page says it");
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| cards(s).len() == 3 && s.open.as_ref().unwrap().steps.done.is_empty());
    }

    #[test]
    fn ticking_off_its_task_hides_a_card_and_loses_nothing() {
        let (mut rt, dir, _say) = setup("steps-task");
        let conn = db::open(&dir).unwrap();
        let version: i64 = conn.query_row("SELECT transcript_version FROM meetings", [], |r| r.get(0)).unwrap();
        let task = |text: &str, id| {
            let pill = |id: &str| format!("<span data-pill=\"{id}\">\u{2060}</span>");
            format!("<p>{}{text}{}</p>", pill("todo"), pill(id))
        };
        let own = format!("q{version}:1:0");
        let html = task("Me: Write the offer (by Friday)", &own) + &task("Ben: Sort seeds", "q9:2:0");
        conn.execute("UPDATE summaries SET html = ?1", [html]).unwrap();
        // The list only counts for new ones.
        conn.execute("UPDATE meetings SET started_at_ms = unixepoch() * 1000", []).unwrap();
        rt.update(|s, _| s.steps_changed("m1"));
        wait(&mut rt, |s| s.open.as_ref().unwrap().doc.text.contains("offer"));
        let seen = |s: &State| s.open.as_ref().unwrap().cards().map(|c| c.id).collect::<Vec<_>>();
        let linked = |s: &State| {
            let linked = s.open.as_ref().unwrap().linked_tasks();
            linked.into_iter().map(|(id, (icon, card))| (id, icon.name, card)).collect::<Vec<_>>()
        };
        assert_eq!(linked(&rt.state), [(own.clone(), glyphs::CALENDAR.name, Some(1))]);
        // It stands right below its task, the others below the summary, and none of it is text.
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        let top = |rt: &Runtime<State>, key: &str| rt.find(key).map(|at| at.1).unwrap();
        assert!(top(&rt, "step-1") < top(&rt, "steps") && top(&rt, "steps") < top(&rt, "step-2"));
        assert_eq!(rt.state.open.as_ref().unwrap().in_order(), [1, 2, 3]);
        assert!(!rt.state.open.as_ref().unwrap().doc.to_html().contains("Write offer"));

        // Changed, then ticked off and open again.
        enter(&mut rt, "step-1-title", " for Anna");
        let tick = |rt: &mut Runtime<State>, done| {
            rt.update(move |s, tx| {
                let key = summary::tasks(&s.open.as_ref().unwrap().doc)[0].key;
                s.tick_task("m1", key, done, tx);
            });
            rt.frame(1.0 / 60.0);
        };
        tick(&mut rt, true);
        assert_eq!((seen(&rt.state), rt.find("step-1").is_some()), (vec![2, 3], false));
        assert!(linked(&rt.state).is_empty() && rt.state.open_steps() == 2);
        wait(&mut rt, |s| s.meetings[0].steps == 2);
        rt.update(|s, _| s.load_steps());
        tick(&mut rt, false);
        wait(&mut rt, |s| s.meetings[0].steps == 3);
        assert_eq!(seen(&rt.state), [1, 2, 3]);
        assert_eq!(title(&cards(&rt.state)[0].shown.draft), "Write offer for Anna");

        // Until the tick is written and has been read again: the undo must survive that as well.
        let settle = |rt: &mut Runtime<State>| {
            for _ in 0..2 {
                let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let (set, app) = (done.clone(), rt.state.back.as_ref().unwrap().app.clone());
                rt.state.back.as_ref().unwrap().store.run(move |_| {
                    app.update(move |_: &mut State, _: &mut Tx| set.store(true, std::sync::atomic::Ordering::SeqCst));
                });
                wait(rt, |_| done.load(std::sync::atomic::Ordering::SeqCst));
            }
        };
        // A click on the checkbox, and ⌘Z takes it back: with the notice about it, and as an edit while writing.
        for writing in [false, true] {
            rt.update(move |_, tx| if writing { tx.focus(DOC, false) } else { tx.blur() });
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.open.as_ref().unwrap().doc.focused, writing);
            rt.update(|s, tx| {
                let task = summary::tasks(&s.open.as_ref().unwrap().doc).remove(0);
                s.click_task(task, tx);
            });
            rt.frame(1.0 / 60.0);
            assert_eq!((seen(&rt.state), rt.find("step-1").is_some()), (vec![2, 3], false), "{writing}");
            settle(&mut rt);
            press(&mut rt, Key::Command('z'), true);
            rt.frame(1.0 / 60.0);
            assert_eq!((seen(&rt.state), rt.find("step-1").is_some()), (vec![1, 2, 3], true), "{writing}");
            assert!(!summary::tasks(&rt.state.open.as_ref().unwrap().doc)[0].done);
            settle(&mut rt);
        }

        // Not while it is being changed.
        click(&mut rt, "step-1-minutes");
        tick(&mut rt, true);
        assert_eq!(seen(&rt.state), [1, 2, 3]);
        press(&mut rt, Key::Escape, false);
        assert_eq!(seen(&rt.state), [2, 3]);
        tick(&mut rt, false);

        // Added: the task stays open and says so, and ticking it off removes nothing from the calendar.
        click(&mut rt, "step-1-add");
        wait(&mut rt, |s| linked(s) == [(own.clone(), glyphs::CALENDAR.name, None)]);
        assert!(!summary::tasks(&rt.state.open.as_ref().unwrap().doc)[0].done);
        tick(&mut rt, true);
        wait(&mut rt, |s| s.meetings[0].steps == 2);
        assert!(created(&dir).contains("Write offer for Anna"));
    }

    #[test]
    fn the_line_below_the_title_leads_to_the_cards_while_there_are_any() {
        let (mut rt, _dir, _say) = setup("steps-hint");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.open_steps(), 3);
        rt.click("go-to-steps");
        (0..40).for_each(|_| _ = rt.frame(1.0 / 60.0));
        let first = cards(&rt.state)[0].id;
        assert!(rt.find(&format!("step-{first}-title")).is_some(), "scrolled to");
        for left in [2, 1, 0] {
            let id = cards(&rt.state)[0].id;
            click(&mut rt, &format!("step-{id}-dismiss"));
            wait(&mut rt, |s| s.open_steps() == left);
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.find("go-to-steps").is_some(), left > 0);
        }
    }

    /// Reads the suggestions, and what `then` does comes after that but before the answer is here.
    fn overtake(rt: &mut Runtime<State>, then: impl FnOnce(&mut State, &mut Tx) + 'static) {
        rt.update(|s, tx| {
            s.load_steps();
            s.back.as_ref().unwrap().store.flush();
            then(s, tx);
        });
        rt.frame(1.0 / 60.0);
    }

    /// Everything asked for so far has arrived.
    fn settle(rt: &mut Runtime<State>) {
        for _ in 0..4 {
            rt.state.back.as_ref().unwrap().store.flush();
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn an_older_answer_brings_no_card_back() {
        let (mut rt, _dir, _say) = setup("steps-dismiss-race");
        let ids = |rt: &Runtime<State>| cards(&rt.state).iter().map(|c| c.id).collect::<Vec<_>>();
        overtake(&mut rt, |s, tx| s.dismiss_step(1, tx));
        assert_eq!(ids(&rt), [2, 3]);
        settle(&mut rt);
        assert_eq!(ids(&rt), [2, 3]);
        overtake(&mut rt, |s, _| s.undo_step(1, false));
        settle(&mut rt);
        assert_eq!(ids(&rt), [1, 2, 3]);
        overtake(&mut rt, |s, tx| s.add_step(1, tx));
        settle(&mut rt);
        assert_eq!((ids(&rt), rt.state.open.as_ref().unwrap().steps.done.len()), (vec![2, 3], 1));
        overtake(&mut rt, |s, _| s.undo_step(1, true));
        settle(&mut rt);
        assert_eq!((ids(&rt), rt.state.open.as_ref().unwrap().steps.done.len()), (vec![1, 2, 3], 0));
    }

    #[test]
    fn an_answer_for_an_earlier_visit_brings_no_card_back() {
        let (mut rt, _dir, _say) = setup("steps-visit-race");
        overtake(&mut rt, |s, tx| {
            s.dismiss_step(1, tx);
            s.close();
            s.open("m1".into(), None, tx);
        });
        for _ in 0..4 {
            assert!(cards(&rt.state).iter().all(|c| c.id != 1));
            rt.state.back.as_ref().unwrap().store.flush();
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(cards(&rt.state).len(), 2);
    }

    /// Closes the page and opens it again.
    fn reopen(rt: &mut Runtime<State>, count: usize) {
        rt.update(|s, tx| {
            s.close();
            s.open("m1".into(), None, tx);
        });
        wait(rt, |s| cards(s).len() == count);
        rt.frame(1.0 / 60.0);
    }

    fn mail(rt: &Runtime<State>) -> (String, String) {
        let card = cards(&rt.state).iter().find(|c| c.id == 3).unwrap();
        let Draft::Mail { body, .. } = &card.shown.draft else { panic!() };
        (addresses(&card.shown.draft), body.clone())
    }

    fn write_mail(rt: &mut Runtime<State>, to: &'static str, body: &'static str) {
        rt.update(|s, tx| {
            s.review_mail(3, tx);
            let Some(Overlay::Mail(m)) = &mut s.open.as_mut().unwrap().overlay else { panic!() };
            (m.to, m.body) = (TextEdit::new(to), TextEdit::new(body));
            s.mail_changed(tx);
            detail::close_overlay(s, tx);
        });
    }

    #[test]
    fn what_the_user_changed_on_a_card_outlives_the_page() {
        let (mut rt, dir, _say) = setup("steps-kept");
        let conn = db::open(&dir).unwrap();
        let mine = ("ben@example.com".to_owned(), "Mine".to_owned());
        write_mail(&mut rt, "ben@example.com", "Mine");
        enter(&mut rt, "step-1-minutes", "35");
        enter(&mut rt, "step-2-title", " again");
        let before = |rt: &Runtime<State>| {
            cards(&rt.state).iter().map(|c| (c.shown.draft.clone(), c.about.title.clone())).collect::<Vec<_>>()
        };
        let all = before(&rt);
        assert_eq!(title(&all[1].0), "Call Ben again");
        assert!(matches!(all[0].0, Draft::Block { minutes: 35, .. }));
        reopen(&mut rt, 3);
        assert_eq!(before(&rt), all, "with the task each is about");
        assert_eq!(mail(&rt), mine);

        // A full day the user chose is no value to replace either.
        let day = cards(&rt.state)[0].shown.date.clone();
        let full = "UPDATE actions SET edited = json_set(edited, '$[1].start_ms', NULL, '$[1].day', ?1,
                        '$[1].minutes', 1440) WHERE id = 1";
        conn.execute(full, [&day]).unwrap();
        reopen(&mut rt, 3);
        assert!(cards(&rt.state)[0].shown.date == day && !cards(&rt.state)[0].shown.is_complete());

        // Quitting does not wait for the pause in typing.
        write_mail(&mut rt, "ben@example.com", "Mine too");
        rt.update(|s, _| assert!(s.settle()));
        let saved: String = conn.query_row("SELECT edited FROM actions WHERE id = 3", [], |r| r.get(0)).unwrap();
        assert!(saved.contains("Mine too"));

        // What was typed last is back after undo.
        write_mail(&mut rt, "ben@example.com", "Mine");
        rt.update(|s, tx| s.dismiss_step(3, tx));
        reopen(&mut rt, 2);
        rt.update(|s, _| s.undo_step(3, false));
        wait(&mut rt, |s| cards(s).len() == 3);
        assert_eq!(mail(&rt), mine);

        // Never to the guests of another event, but the text stays.
        conn.execute("UPDATE meetings SET event_id = 'other' WHERE id = 'm1'", []).unwrap();
        reopen(&mut rt, 3);
        assert_eq!(mail(&rt), (String::new(), "Mine".into()));
    }

    /// Typing without a pause while the final transcript and other suggestions come in.
    #[test]
    fn a_mail_being_written_is_not_replaced() {
        let (mut rt, dir, _say) = setup("steps-typing");
        let body = |s: &State| match &s.open.as_ref().unwrap().overlay {
            Some(Overlay::Mail(m)) => m.body.text.clone(),
            _ => String::new(),
        };
        let mut conn = db::open(&dir).unwrap();
        overtake(&mut rt, |s, tx| s.review_mail(3, tx));
        // The answer is there before the first letter, the page only hears of it afterwards.
        let nothing = |_: &crate::gate::Checked,
                       _: &std::sync::atomic::AtomicBool,
                       _: &mut dyn FnMut(crate::ai::Event)| Ok("[]".to_owned());
        actions::suggest(&mut conn, &nothing, "m1", now()).unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM actions", [], |r| r.get(0)), Ok(0));
        overtake(&mut rt, |s, tx| {
            let Some(Overlay::Mail(m)) = &mut s.open.as_mut().unwrap().overlay else { panic!() };
            m.body = TextEdit::new("Mine");
            s.mail_changed(tx);
        });
        settle(&mut rt);
        assert_eq!((body(&rt.state).as_str(), cards(&rt.state).len()), ("Mine", 1), "goes on");

        let mut m = db::tests::meeting("m1", 1_767_260_000_000);
        m.segments[0].text = "Final words.".into();
        db::save(&mut conn, &m).unwrap();
        actions::suggest(&mut conn, &nothing, "m1", now()).unwrap();
        rt.update(|s, _| s.steps_changed("m1"));
        settle(&mut rt);
        assert_eq!(body(&rt.state), "Mine");
        reopen(&mut rt, 1);
        assert_eq!(mail(&rt).1, "Mine");
        let content: String = conn.query_row("SELECT content FROM actions", [], |r| r.get(0)).unwrap();
        assert!(!content.contains("Mine"), "that goes to the AI");
    }

    #[test]
    fn a_title_still_in_its_field_counts_when_the_page_closes() {
        let (mut rt, _dir, _say) = setup("steps-title-open");
        let write = |rt: &mut Runtime<State>| {
            click(rt, "step-1-title");
            press(rt, Key::Text(" again".into()), false);
        };
        let now = |rt: &Runtime<State>| title(&cards(&rt.state)[0].shown.draft).to_owned();
        write(&mut rt);
        press(&mut rt, Key::Escape, false);
        reopen(&mut rt, 3);
        assert_eq!(now(&rt), "Write offer", "Escape forgets it");
        write(&mut rt);
        reopen(&mut rt, 3);
        assert_eq!(now(&rt), "Write offer again");
        write(&mut rt);
        rt.update(|s, _| s.window_closed());
        assert_eq!(now(&rt), "Write offer again again");
        write(&mut rt);
        rt.update(|s, _| assert!(s.settle()));
        reopen(&mut rt, 3);
        assert_eq!(now(&rt), "Write offer again again again");
    }

    #[test]
    fn a_mail_that_cant_be_saved_is_kept_and_tried_again() {
        let (mut rt, dir, _say) = setup("steps-unsaved");
        let conn = db::open(&dir).unwrap();
        let fail = "CREATE TRIGGER full BEFORE UPDATE ON actions BEGIN SELECT RAISE(ABORT, 'disk full'); END;";
        conn.execute_batch(fail).unwrap();
        write_mail(&mut rt, "", "Mine");
        reopen(&mut rt, 3);
        assert_eq!(mail(&rt).1, "Mine");
        wait(&mut rt, |s| s.unsaved.value(&Place::Step("m1".into(), 3)).is_some());
        assert!(rt.find("unsaved").is_some());
        conn.execute_batch("DROP TRIGGER full").unwrap();
        for _ in 0..400 {
            rt.frame(1.0 / 60.0);
        }
        wait(&mut rt, |s| s.unsaved.value(&Place::Step("m1".into(), 3)).is_none());
        reopen(&mut rt, 3);
        assert_eq!(mail(&rt).1, "Mine");
    }

    #[test]
    fn loading_again_keeps_what_was_written_and_why_it_failed() {
        let (mut rt, _dir, _say) = setup("steps-error-race");
        overtake(&mut rt, |s, tx| {
            s.step_card(2).unwrap().error = Some(REMINDERS.into());
            s.review_mail(3, tx);
            let Some(Overlay::Mail(m)) = &mut s.open.as_mut().unwrap().overlay else { panic!() };
            m.body = TextEdit::new("Hello");
            s.mail_changed(tx);
        });
        for _ in 0..2 {
            settle(&mut rt);
            let cards = cards(&rt.state);
            assert!(cards[1].error.is_some());
            assert!(matches!(&cards[2].shown.draft, Draft::Mail { body, .. } if body == "Hello"));
            rt.update(|s, _| s.load_steps());
        }
    }

    #[test]
    fn an_older_answer_does_not_end_the_search_for_more() {
        let (mut rt, _dir, _say) = setup("steps-ask-race");
        overtake(&mut rt, |s, tx| s.suggest_steps(tx));
        settle(&mut rt);
        let steps = &rt.state.open.as_ref().unwrap().steps;
        assert!(steps.asked && steps.state == Some(actions::State::Waiting));
    }

    #[test]
    fn nothing_is_added_without_a_time() {
        let (mut rt, dir, _say) = setup("steps-missing");
        // Only the user takes the time off a card, and what they change no older answer takes back.
        overtake(&mut rt, |s, _| {
            let card = s.step_card(1).unwrap();
            let Draft::Block { start_ms, .. } = &mut card.shown.draft else { panic!() };
            (*start_ms, card.changed) = (None, true);
        });
        settle(&mut rt);
        click(&mut rt, "step-1-add");
        assert!(!cards(&rt.state)[0].busy && created(&dir).is_empty());
        click(&mut rt, "step-1-time");
        press(&mut rt, Key::Text("23:30".into()), false);
        press(&mut rt, Key::Enter, false);
        wait(&mut rt, |s| cards(s)[0].shown.time.starts_with("23:30"));
        assert!(cards(&rt.state)[0].shown.is_complete());
    }

    /// As the user does it: a click on the value, then what is typed and Return.
    pub fn enter(rt: &mut Runtime<State>, key: &str, typed: &str) {
        click(rt, key);
        press(rt, Key::Text(typed.into()), false);
        press(rt, Key::Enter, false);
        wait(rt, |s| cards(s).iter().all(|c| !c.busy));
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn the_day_the_user_chooses_is_the_day_on_the_card() {
        let (mut rt, dir, _say) = setup("steps-day");
        let conn = db::open(&dir).unwrap();
        let day = |modifiers: &str| -> String {
            let sql = format!("SELECT date('now', 'localtime', {modifiers})");
            conn.query_row(&sql, [], |r| r.get(0)).unwrap()
        };
        // Four hours due yesterday, so nothing fits. A Thursday in some weeks is taken until two.
        let (due, thursday, saturday) =
            (day("'-1 day'"), day("'+21 days', 'weekday 4'"), day("'+21 days', 'weekday 6'"));
        let at = |minutes: i64| actions::at(&conn, &thursday, minutes).unwrap();
        let event = serde_json::json!([{ "id": "x", "series": null, "title": "Workshop", "start_ms": at(9 * 60),
            "end_ms": at(14 * 60), "all_day": false, "canceled": false, "link": null, "calendar": "Work",
            "attendees": [] }]);
        std::fs::write(dir.join("calendar.json"), event.to_string()).unwrap();
        let sql = "UPDATE actions SET content = json_set(content, '$.minutes', 240, '$.until', ?1) WHERE id = 1";
        conn.execute(sql, [&due]).unwrap();
        rt.update(|s, _| s.steps_changed("m1"));
        wait(&mut rt, |s| cards(s)[0].shown.date.is_none());
        let shown = |rt: &Runtime<State>| cards(&rt.state)[0].shown.clone();
        let time = |rt: &Runtime<State>| shown(rt).time;

        // A time needs a day, so that comes first and is never quietly today.
        click(&mut rt, "step-1-time");
        assert!(rt.find("step-field-hint").is_some());
        press(&mut rt, Key::Text("someday".into()), false);
        press(&mut rt, Key::Enter, false);
        assert!(rt.find("step-field-error").is_some());
        press(&mut rt, Key::Escape, false);

        // A full day stays, without a time and nothing to add, until it is shorter.
        enter(&mut rt, "step-1-day", &thursday);
        assert_eq!(shown(&rt).date.as_ref(), Some(&thursday));
        assert!(shown(&rt).day.starts_with("Thu") && time(&rt).is_empty() && shown(&rt).late);
        assert!(!shown(&rt).is_complete() && cards(&rt.state)[0].error.is_none());
        enter(&mut rt, "step-1-minutes", "3 h");
        assert_eq!((shown(&rt).date.as_ref(), &*time(&rt)), (Some(&thursday), "14:00–17:00"));
        assert!(!shown(&rt).moved);
        // Too long again: still that day.
        enter(&mut rt, "step-1-minutes", "4 h");
        assert_eq!((shown(&rt).date.as_ref(), &*time(&rt)), (Some(&thursday), ""));
        // By hand on that day, on top of something else.
        enter(&mut rt, "step-1-time", "11:00");
        assert_eq!((shown(&rt).date.as_ref(), &*time(&rt)), (Some(&thursday), "11:00–15:00"));
        assert!(shown(&rt).overlaps && shown(&rt).is_complete());

        // A weekend after the deadline.
        enter(&mut rt, "step-1-day", &saturday);
        assert_eq!((shown(&rt).date.as_ref(), &*time(&rt)), (Some(&saturday), "09:00–13:00"));
        assert!(shown(&rt).late && !shown(&rt).overlaps);
        click(&mut rt, "step-1-time");
        let options = rt.state.open.as_ref().unwrap().steps.options(1, Value::Time);
        assert!(!options.is_empty() && options.iter().all(|(name, _)| name.starts_with("Sat")), "that day only");
        press(&mut rt, Key::Escape, false);
        // What can’t be says so.
        enter(&mut rt, "step-1-day", &due);
        assert!(cards(&rt.state)[0].error.is_some() && shown(&rt).date.as_ref() == Some(&saturday));

        enter(&mut rt, "step-2-day", &saturday);
        let reminder = &cards(&rt.state)[1].shown;
        assert_eq!((reminder.date.as_ref(), &*reminder.time), (Some(&saturday), "09:00"));

        click(&mut rt, "step-1-add");
        wait(&mut rt, |s| cards(s).len() == 2);
        assert!(created(&dir).contains(&actions::at(&conn, &saturday, 9 * 60).unwrap().to_string()));
    }

    #[test]
    fn a_click_next_to_the_field_takes_what_was_typed() {
        let (mut rt, dir, _say) = setup("steps-outside");
        let minutes = |rt: &Runtime<State>| match cards(&rt.state)[0].shown.draft {
            Draft::Block { minutes, .. } => minutes,
            _ => panic!(),
        };
        let open = |rt: &Runtime<State>| rt.state.open.as_ref().unwrap().overlay.is_some();
        // Right on a button, which must not react.
        let beside = |rt: &mut Runtime<State>| {
            let (x, y) = rt.find("step-1-add").unwrap();
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
            wait(rt, |s| !cards(s)[0].busy);
        };
        let write = |rt: &mut Runtime<State>, key: &str, typed: &str| {
            click(rt, key);
            press(rt, Key::Text(typed.into()), false);
        };
        write(&mut rt, "step-1-minutes", "45");
        beside(&mut rt);
        assert_eq!((minutes(&rt), open(&rt)), (45, false));
        write(&mut rt, "step-1-minutes", "20");
        press(&mut rt, Key::Escape, false);
        assert_eq!((minutes(&rt), open(&rt)), (45, false));
        // Nonsense stays with a word about it, another click closes it.
        write(&mut rt, "step-1-minutes", "abc");
        beside(&mut rt);
        assert!(open(&rt) && rt.find("step-field-error").is_some());
        beside(&mut rt);
        assert_eq!((minutes(&rt), open(&rt)), (45, false));

        write(&mut rt, "step-1-day", "tomorrow");
        beside(&mut rt);
        let tomorrow = rt.state.open.as_ref().unwrap().steps.days[1].0.clone();
        assert_eq!(cards(&rt.state)[0].shown.date.as_ref(), Some(&tomorrow));
        write(&mut rt, "step-1-time", "23:10");
        beside(&mut rt);
        assert!(cards(&rt.state)[0].shown.time.starts_with("23:10"));
        write(&mut rt, "step-1-title", " again");
        beside(&mut rt);
        assert_eq!(title(&cards(&rt.state)[0].shown.draft), "Write offer again");
        // Only looked at: nothing changes.
        click(&mut rt, "step-2-day");
        beside(&mut rt);
        assert!(!open(&rt) && !cards(&rt.state)[1].changed);
        assert!(created(&dir).is_empty() && cards(&rt.state).len() == 3);
        click(&mut rt, "step-1-add");
        wait(&mut rt, |s| cards(s).len() == 2);
    }

    #[test]
    fn a_mail_opens_as_edited_and_a_reminder_explains_what_is_not_allowed() {
        let (mut rt, dir, _say) = setup("steps-mail");
        click(&mut rt, "step-2-add");
        wait(&mut rt, |s| cards(s)[1].error.is_some());
        assert!(cards(&rt.state)[1].error.as_ref().unwrap().contains("System Settings") && created(&dir).is_empty());

        click(&mut rt, "step-3-add");
        press(&mut rt, Key::Text("Hello, ".into()), false);
        // What was written is still there after closing.
        press(&mut rt, Key::Escape, false);
        assert!(matches!(&cards(&rt.state)[2].shown.draft, Draft::Mail { body, .. } if body.contains("Hello, ")));
        click(&mut rt, "step-3-add");
        rt.update(|s, _| {
            let Some(Overlay::Mail(m)) = &mut s.open.as_mut().unwrap().overlay else { panic!() };
            m.to = TextEdit::new("not an address");
        });
        rt.frame(1.0 / 60.0);
        rt.click("mail-open");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("mail-error").is_some());
        rt.update(|s, _| {
            let Some(Overlay::Mail(m)) = &mut s.open.as_mut().unwrap().overlay else { panic!() };
            m.to = TextEdit::new("anna@firma.example");
        });
        rt.frame(1.0 / 60.0);
        rt.click("mail-open");
        wait(&mut rt, |s| cards(s).len() == 2);
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |s| cards(s).len() == 3);
    }

    #[test]
    fn a_mail_follows_the_event_and_keeps_what_was_written() {
        let (mut rt, dir, _say) = setup("steps-event");
        let mut conn = db::open(&dir).unwrap();
        let ms: i64 = conn.query_row("SELECT started_at_ms FROM meetings WHERE id = 'm1'", [], |r| r.get(0)).unwrap();
        let event = |id: &str, email: &str| {
            let guest = |name: &str, email: &str, is_me: bool| serde_json::json!({ "name": name, "email": email, "is_me": is_me, "reply": "Accepted" });
            serde_json::json!({ "id": id, "series": null, "title": id, "start_ms": ms, "end_ms": ms + 3_600_000,
                "all_day": false, "canceled": false, "link": null, "calendar": "Work",
                "attendees": [guest("Me", "me@own.example", true), guest("Anna", email, false)] })
        };
        let list = serde_json::json!([event("old", "anna@old.example"), event("new", "anna@new.example")]);
        std::fs::write(dir.join("calendar.json"), list.to_string()).unwrap();
        let events = calendar::Planner::Invented(dir.join("calendar.json")).events(ms, ms + 1).unwrap();
        let mut link = |rt: &mut Runtime<State>, id: &str| {
            crate::filing::link(&mut conn, "m1", events.iter().find(|e| e.id == id), true).unwrap();
            rt.update(|s, _| s.reload());
        };
        let to = |s: &State| addresses(&cards(s)[2].shown.draft);
        link(&mut rt, "old");
        wait(&mut rt, |s| to(s) == "anna@old.example");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("step-3-to").is_some());
        assert!(matches!(&cards(&rt.state)[2].shown.draft, Draft::Mail { to, .. }
            if recipients(to) == "To Anna (anna@old.example)"));
        click(&mut rt, "step-3-add");
        press(&mut rt, Key::Text("Hello, ".into()), false);

        // Another event while the mail is open.
        link(&mut rt, "new");
        wait(&mut rt, |s| to(s) == "anna@new.example");
        press(&mut rt, Key::Text("again ".into()), false);
        let Some(Overlay::Mail(mail)) = &rt.state.open.as_ref().unwrap().overlay else { panic!() };
        assert_eq!((&*mail.to.text, to(&rt.state).as_str()), ("anna@new.example", "anna@new.example"));
        let Draft::Mail { body, .. } = &cards(&rt.state)[2].shown.draft else { panic!() };
        assert!(body.contains("Hello, ") && body.contains("again ") && body.contains("Hi Anna"), "{body}");
    }

    #[test]
    fn a_mail_says_that_it_does_not_know_an_edited_summary() {
        let (mut rt, dir, _say) = setup("steps-edited");
        let mut conn = db::open(&dir).unwrap();
        db::save_summary(&mut conn, "m1", "<ul data-list=\"todo\"><li>Ben: Slides by Friday</li></ul>").unwrap();
        for (edited, sql) in [(false, "UPDATE summaries SET edited = 0"), (true, "UPDATE summaries SET edited = 1")] {
            conn.execute(sql, []).unwrap();
            let summary = db::summary(&conn, "m1").unwrap();
            rt.update(|s, _| s.open.as_mut().unwrap().summary = Some(Ok(summary)));
            click(&mut rt, "step-3-add");
            assert_eq!(rt.find("mail-edited").is_some(), edited);
            press(&mut rt, Key::Escape, false);
        }
        rt.update(|s, _| s.meetings.iter_mut().for_each(|m| m.from_notes = true));
        assert!(edited_hint(&rt.state, rt.state.open.as_ref().unwrap()).unwrap().contains("your notes"));
    }

    /// What was removed from the transcript must not live on in a suggestion.
    #[test]
    fn suggestions_go_with_the_lines_they_are_from() {
        let (mut rt, dir, _say) = setup("steps-removed");
        let mut conn = db::open(&dir).unwrap();
        crate::trash::remove_lines(&mut conn, "m1", 1, &[0], 7).unwrap();
        rt.update(|s, _| s.steps_changed("m1"));
        wait(&mut rt, |s| cards(s).is_empty() && s.meetings[0].steps == 0);
        assert!(rt.find("steps").is_none());
        crate::trash::restore_lines(&mut conn, 7).unwrap();
        rt.update(|s, _| s.steps_changed("m1"));
        wait(&mut rt, |s| cards(s).len() == 3 && s.meetings[0].steps == 3);
    }

    #[test]
    fn typed_values_are_understood() {
        let all = ["45", "1:15", "1 h 30", "1.5 h", "90 min", "2 hours", "1h30m", "0", "x", "-5", "1.5", "99:00"];
        let minutes =
            [Some(45), Some(75), Some(90), Some(90), Some(90), Some(120), Some(90), None, None, None, None, None];
        assert_eq!(all.map(parse_minutes), minutes);
        let all = ["7:30", "7.30", "730", "7", "16:00", "24:00", "24:01", "7:5", "", "-1", "12:60", "1630"];
        let times = [
            Some(450),
            Some(450),
            Some(450),
            Some(420),
            Some(960),
            Some(1440),
            None,
            None,
            None,
            None,
            None,
            Some(990),
        ];
        assert_eq!(all.map(parse_time), times);
        // A Tuesday.
        let week = [22, 23, 24, 25, 26, 27, 28].map(|d| (format!("2026-12-{d}"), String::new()));
        let day = |s: &str| parse_day(s, &week).map_or_else(|| "-".to_owned(), |d| d[2..].to_owned());
        for (typed, expected) in [
            ("14. Jan", "27-01-14"),
            ("14. Januar", "27-01-14"),
            ("Jan 14", "27-01-14"),
            ("Thu, Jan 14", "27-01-14"),
            ("Do, 14. Jan. 2027", "27-01-14"),
            ("1. Mär", "27-03-01"),
            ("1 März", "27-03-01"),
            ("Mai 3", "27-05-03"),
            ("3. Okt.", "27-10-03"),
            ("24. Dez", "26-12-24"),
            ("heute", "26-12-22"),
            ("Morgen", "26-12-23"),
            ("tomorrow", "26-12-23"),
            ("übermorgen", "26-12-24"),
            ("Tuesday", "26-12-22"),
            ("Mi", "26-12-23"),
            ("do.", "26-12-24"),
            ("fri", "26-12-25"),
            ("Samstag", "26-12-26"),
            ("So", "26-12-27"),
            ("Mo", "26-12-28"),
            ("m", "-"),
            ("ja 14", "-"),
            ("32.1.", "-"),
            ("14.13.", "-"),
            ("", "-"),
        ] {
            assert_eq!(day(typed), expected, "{typed}");
        }
        let all = ["24.12.", "Dec 24", "24 December", "2027-01-05", "3.1.27", "3.1.", "24", "abc"];
        let days = ["2026-12-24", "2026-12-24", "2026-12-24", "2027-01-05", "2027-01-03", "2027-01-03"].map(Some);
        let days: Vec<_> = days.into_iter().chain([None, None]).map(|d| d.map(str::to_owned)).collect();
        assert_eq!(all.map(|d| parse_day(d, &week)).to_vec(), days);
    }
}
