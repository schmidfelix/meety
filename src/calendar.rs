//! Reads events from the macOS calendar (EventKit), never writes, and matches them to Hex meetings.
//! `events` blocks and therefore does not belong on the UI thread.
#![allow(unsafe_code)] // objc2 marks every EventKit call as unsafe.

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::Bool;
use objc2_event_kit::{
    EKAuthorizationStatus, EKCalendar, EKEntityType, EKEvent, EKEventStatus, EKEventStore, EKParticipant,
    EKParticipantStatus, EKParticipantType,
};
use objc2_foundation::{NSDate, NSError, NSString, NSURL};

use crate::db::Result;

const MINUTE: i64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Access {
    NotAsked,
    Granted,
    /// Denied, restricted or write-only. Only the user can change that, in System Settings.
    Denied,
}

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
#[cfg_attr(debug_assertions, derive(serde::Deserialize))]
pub enum Reply {
    Declined,
    Pending,
    Tentative,
    Accepted,
}

#[derive(Clone, Debug)]
#[cfg_attr(debug_assertions, derive(serde::Deserialize))]
pub struct Attendee {
    pub name: Option<String>,
    pub email: Option<String>,
    pub is_me: bool,
    pub reply: Reply,
}

#[derive(Clone, Debug)]
#[cfg_attr(debug_assertions, derive(serde::Deserialize))]
pub struct Event {
    /// Identifies this one occurrence. Survives rescheduling and is the same in every calendar.
    pub id: String,
    /// Identifies the series, `None` for single events. See [`series_key`].
    pub series: Option<String>,
    pub title: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// All-day events start and end in the Mac's time zone.
    pub all_day: bool,
    pub canceled: bool,
    /// People including the organizer, without rooms and equipment. Empty if nobody is invited.
    pub attendees: Vec<Attendee>,
    pub link: Option<String>,
    pub calendar: String,
}

/// What matching needs to know about a Hex recording.
#[derive(Clone, Copy)]
pub struct Recording<'a> {
    pub start_ms: i64,
    pub duration_ms: Option<i64>,
    pub title: &'a str,
    pub app: Option<&'a str>,
}

#[derive(Debug)]
pub enum Assignment<'a> {
    Sure(&'a Event),
    /// Ambiguous: suggestions for the user, best first. Empty means no event fits.
    Open(Vec<&'a Event>),
}

/// For screenshots and manual tests: `not-asked`, `denied` or the path of a JSON list of made-up events.
#[cfg(debug_assertions)]
fn invented() -> Option<String> {
    std::env::var("MEETY_TEST_CALENDAR").ok()
}

/// Only reads the current state and never shows a dialog.
pub fn access() -> Access {
    #[cfg(debug_assertions)]
    if let Some(calendar) = invented() {
        return match calendar.as_str() {
            "not-asked" => Access::NotAsked,
            "denied" => Access::Denied,
            _ => Access::Granted,
        };
    }
    // EventKit answers from any connection to the calendar service that is still alive, and each one keeps
    // its first answer. On a thread without a pool that connection never dies, and the app would not see
    // the user's permission until a restart.
    let status = autoreleasepool(|_| unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) });
    match status {
        EKAuthorizationStatus::NotDetermined => Access::NotAsked,
        EKAuthorizationStatus::FullAccess => Access::Granted,
        _ => Access::Denied,
    }
}

/// Asks for read access and returns at once. The first time, macOS shows its dialog, so call this
/// only in response to a click. `done` runs on some other thread.
pub fn request_access(done: impl Fn(Access) + Send + 'static) {
    #[cfg(debug_assertions)]
    if invented().is_some() {
        return done(Access::Denied);
    }
    if access() != Access::NotAsked {
        return done(access());
    }
    autoreleasepool(|_| {
        let store = unsafe { EKEventStore::new() };
        let keep_alive = store.clone();
        let block = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
            let _ = &keep_alive;
            done(answered(granted.as_bool(), access()));
        });
        unsafe { store.requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&block)) };
    });
}

/// The state after the macOS dialog. The answer itself counts more than a status that lags behind.
fn answered(granted: bool, status: Access) -> Access {
    match status {
        _ if granted => Access::Granted,
        Access::NotAsked => Access::Denied,
        status => status,
    }
}

/// All events touching the period, sorted by start. Without access an error, never a dialog.
// ponytail: opens the calendar anew on every call and so always sees the current state. To ask often,
// keep an EKEventStore and listen for EKEventStoreChangedNotification.
pub fn events(from_ms: i64, to_ms: i64) -> Result<Vec<Event>> {
    if access() != Access::Granted {
        return Err("Meety is not allowed to read the calendar.".into());
    }
    if to_ms - from_ms > 4 * 365 * 24 * 60 * MINUTE {
        return Err("EventKit returns at most four years at once.".into());
    }
    #[cfg(debug_assertions)]
    if let Some(path) = invented() {
        let mut events: Vec<Event> = serde_json::from_slice(&std::fs::read(path)?)?;
        events.retain(|e| e.end_ms > from_ms && e.start_ms < to_ms);
        return Ok(events);
    }
    let date = |ms: i64| NSDate::dateWithTimeIntervalSince1970(ms as f64 / 1000.0);
    let mut events: Vec<Event> = autoreleasepool(|_| unsafe {
        let store = EKEventStore::new();
        let range = store.predicateForEventsWithStartDate_endDate_calendars(&date(from_ms), &date(to_ms), None);
        store.eventsMatchingPredicate(&range).iter().filter_map(|e| convert(&e)).collect()
    });
    events.sort_by_key(|e| e.start_ms);
    Ok(events)
}

/// `None` only for events without a time. Fields that are `null_unspecified` in Apple's headers or can be
/// missing in practice are read with `msg_send!`, because objc2 otherwise aborts on `nil`.
unsafe fn convert(e: &EKEvent) -> Option<Event> {
    let ms = |d: Retained<NSDate>| (d.timeIntervalSince1970() * 1000.0).round() as i64;
    let text = |s: Option<Retained<NSString>>| s.map(|s| s.to_string()).unwrap_or_default();
    unsafe {
        let start: Option<Retained<NSDate>> = msg_send![e, startDate];
        let end: Option<Retained<NSDate>> = msg_send![e, endDate];
        let title: Option<Retained<NSString>> = msg_send![e, title];
        let calendar: Option<Retained<EKCalendar>> = msg_send![e, calendar];
        let (start_ms, end_ms) = (ms(start?), ms(end?));

        let uid = Some(text(e.calendarItemExternalIdentifier())).filter(|s| !s.is_empty());
        let uid = uid.unwrap_or_else(|| e.calendarItemIdentifier().to_string());
        let recurring = e.hasRecurrenceRules() || e.isDetached();
        let (id, series) = identify(&uid, recurring, e.occurrenceDate().map_or(start_ms, ms));

        let mut attendees: Vec<Attendee> =
            e.attendees().map(|a| a.iter().filter_map(|p| attendee(&p)).collect()).unwrap_or_default();
        if let Some(mut organizer) = e.organizer().and_then(|p| attendee(&p)) {
            organizer.reply = Reply::Accepted;
            // For events in secondary calendars, Google names the calendar itself as organizer.
            let is_calendar = organizer.email.as_ref().is_some_and(|m| m.ends_with("calendar.google.com"));
            let known = attendees.iter().any(|a| a.email == organizer.email || a.is_me && organizer.is_me);
            if !is_calendar && !known {
                attendees.push(organizer);
            }
        }
        let url = e.URL().and_then(|u| u.absoluteString());
        Some(Event {
            id,
            series,
            title: text(title).trim().to_owned(),
            start_ms,
            end_ms,
            all_day: e.isAllDay(),
            canceled: e.status() == EKEventStatus::Canceled,
            attendees,
            link: [text(url), text(e.location()), text(e.notes())].iter().find_map(|t| meeting_link(t)),
            calendar: text(calendar.and_then(|c| msg_send![&c, title])),
        })
    }
}

unsafe fn attendee(p: &EKParticipant) -> Option<Attendee> {
    unsafe {
        if matches!(p.participantType(), EKParticipantType::Room | EKParticipantType::Resource) {
            return None;
        }
        let url: Option<Retained<NSURL>> = msg_send![p, URL];
        let url = url.and_then(|u| u.absoluteString()).map(|s| s.to_string().to_lowercase());
        Some(Attendee {
            name: p.name().map(|n| n.to_string()),
            email: url.and_then(|u| u.strip_prefix("mailto:").map(str::to_owned)),
            is_me: p.isCurrentUser(),
            reply: match p.participantStatus() {
                EKParticipantStatus::Accepted => Reply::Accepted,
                EKParticipantStatus::Declined => Reply::Declined,
                EKParticipantStatus::Tentative => Reply::Tentative,
                _ => Reply::Pending,
            },
        })
    }
}

/// Event and series identifier. `original_ms` is the originally planned start (`occurrenceDate`);
/// it does not change when the occurrence is moved.
fn identify(uid: &str, recurring: bool, original_ms: i64) -> (String, Option<String>) {
    let series = series_key(uid);
    if recurring || series != uid {
        (format!("{series}/{}", original_ms / 1000), Some(series))
    } else {
        (uid.to_owned(), None)
    }
}

/// Shortens the external identifier to the part that stays the same across the whole series:
/// - Modified occurrences sometimes end in `/RID=…` or `<!ExceptionDate!>…` in EventKit.
/// - "This and following events" makes Google create a new series `<id>_R<timestamp>@google.com`.
// ponytail: both are observed, not documented. If Google changes the format, a split series falls into
// two, but nothing is merged wrongly. It does not cover Outlook series.
fn series_key(uid: &str) -> String {
    let uid = uid.split("/RID=").next().unwrap_or(uid);
    let uid = uid.split("<!ExceptionDate!>").next().unwrap_or(uid);
    let split = uid.strip_suffix("@google.com").and_then(|id| id.split_once("_R"));
    match split {
        Some((base, stamp)) if stamp.len() >= 8 && stamp.bytes().take(8).all(|b| b.is_ascii_digit()) => {
            format!("{base}@google.com")
        }
        _ => uid.to_owned(),
    }
}

/// A service as Hex names it as an app, and its address.
const SERVICES: &[(&str, &str)] = &[
    ("google meet", "meet.google.com"),
    ("teams", "teams.microsoft.com"),
    ("teams", "teams.live.com"),
    ("zoom", "zoom.us"),
    ("webex", "webex.com"),
    ("whereby", "whereby.com"),
    ("jitsi", "meet.jit.si"),
];

fn service_of_link(link: &str) -> Option<&'static str> {
    let host = link.strip_prefix("https://")?.split(['/', '?', '#', ':']).next()?.to_lowercase();
    if host.starts_with("tel.") || host.starts_with("support.") {
        return None; // Dial-in numbers and help pages
    }
    let fits = |domain: &str| host.strip_suffix(domain).is_some_and(|sub| sub.is_empty() || sub.ends_with('.'));
    SERVICES.iter().find(|(_, domain)| fits(domain)).map(|(name, _)| *name)
}

fn meeting_link(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || "<>\"'()[]".contains(c))
        .find(|word| service_of_link(word).is_some())
        .map(|word| word.trim_end_matches(['.', ',', ';']).replace("&amp;", "&"))
}

/// Matches a recording to its event. When in doubt `Open`, because a wrong match is worse than none.
/// `events` should cover one day before and after the recording.
pub fn assign<'a>(rec: &Recording, events: &'a [Event]) -> Assignment<'a> {
    /// A recording may start this much earlier than planned.
    const EARLY: i64 = 15 * MINUTE;
    let length = rec.duration_ms.filter(|d| *d > 0).unwrap_or(30 * MINUTE);
    let rec_title = words(rec.title);
    let app = rec.app.unwrap_or_default().to_lowercase();
    let app = SERVICES.iter().find(|(name, _)| app.contains(name)).map(|(name, _)| *name);

    struct Rated<'a> {
        event: &'a Event,
        /// A real meeting that can fit the recording. Everything else is at most a suggestion.
        strong: bool,
        titled: bool,
        in_time: bool,
        /// Share of common time in the total time of recording and event.
        fit: f64,
    }
    let rate = |event: &'a Event| {
        let planned = event.end_ms - event.start_ms;
        let shared = event.end_ms.min(rec.start_ms + length) - event.start_ms.max(rec.start_ms);
        if shared <= 0 {
            return None;
        }
        let title = words(&event.title);
        // Single words such as "Meeting" or "Call" prove nothing.
        let telling = title.contains(' ');
        let titled = telling && format!(" {rec_title} ").contains(&format!(" {title} "));
        let service = event.link.as_deref().and_then(service_of_link);
        let other_service = app.is_some() && service.is_some() && app != service;
        // Has guests, but not me: the event comes from a colleague's calendar.
        let not_mine = !event.attendees.is_empty() && my_reply(event).is_none();
        // Without guests and link it is usually a focus block, unless the recording has the same name.
        let is_block = event.link.is_none() && event.attendees.iter().all(|a| a.is_me);
        Some(Rated {
            event,
            strong: !other_service && !not_mine && (!is_block || telling && rec_title == title),
            titled,
            in_time: rec.start_ms >= event.start_ms - EARLY && 2 * shared >= length.min(planned),
            fit: shared as f64 / (length + planned - shared) as f64,
        })
    };
    let mut rated: Vec<_> = distinct(events).into_iter().filter_map(rate).collect();
    rated.sort_by(|a, b| {
        (b.strong, b.strong && b.titled).cmp(&(a.strong, a.strong && a.titled)).then(b.fit.total_cmp(&a.fit))
    });

    if let Some((best, rest)) = rated.split_first()
        && best.strong
        && best.in_time
    {
        let mut rivals = rest.iter().filter(|r| r.strong);
        let clear = if best.titled { rivals.all(|r| !r.titled) } else { rivals.all(|r| 3.0 * r.fit < best.fit) };
        if clear {
            return Assignment::Sure(best.event);
        }
    }
    Assignment::Open(rated.into_iter().map(|r| r.event).collect())
}

/// Events worth considering at all, each only once even if it is in several calendars.
// ponytail: quadratic, meant for the events of a few days.
fn distinct(events: &[Event]) -> Vec<&Event> {
    // Fullest version first: my reply counts more than the copy in a colleague's calendar.
    let mut sorted: Vec<&Event> = events.iter().filter(|e| !e.all_day && e.end_ms > e.start_ms).collect();
    sorted.sort_by(|a, b| {
        let key = |e: &Event| (my_reply(e), e.attendees.len(), e.link.is_some());
        key(b).partial_cmp(&key(a)).unwrap().then_with(|| (&a.calendar, &a.id).cmp(&(&b.calendar, &b.id)))
    });
    let canceled = |id: &str| events.iter().any(|e| e.canceled && e.id == id);
    let mut by_id: Vec<&Event> = Vec::new();
    for e in sorted {
        if !canceled(&e.id) && by_id.iter().all(|o| o.id != e.id) {
            by_id.push(e);
        }
    }
    // Events copied by hand have an identifier of their own.
    let mut result: Vec<&Event> = Vec::new();
    for e in by_id.into_iter().filter(|e| my_reply(e) != Some(Reply::Declined)) {
        if !result.iter().any(|o| is_copy(o, e)) {
            result.push(e);
        }
    }
    result
}

fn is_copy(a: &Event, b: &Event) -> bool {
    let includes = |a: &Event, b: &Event| {
        b.attendees.iter().filter(|p| !p.is_me).all(|p| a.attendees.iter().any(|q| q.email == p.email))
    };
    (a.start_ms, a.end_ms) == (b.start_ms, b.end_ms)
        && words(&a.title) == words(&b.title)
        && (includes(a, b) || includes(b, a))
}

fn my_reply(e: &Event) -> Option<Reply> {
    e.attendees.iter().find(|a| a.is_me).map(|a| a.reply)
}

/// Only words, lowercase and separated by one space each.
fn words(s: &str) -> String {
    let lower = s.to_lowercase();
    lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// `meety calendar [request]`: access and events from yesterday until seven days from now, without a window.
/// Only `request` brings up the macOS dialog.
pub fn diagnose(ask: bool) {
    if ask {
        let (tx, rx) = std::sync::mpsc::channel();
        request_access(move |access| tx.send(access).unwrap_or_default());
        let _ = rx.recv();
    }
    println!("Calendar access: {:?}", access());
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_millis() as i64;
    match events(now - 24 * 60 * MINUTE, now + 7 * 24 * 60 * MINUTE) {
        Ok(events) => println!("{events:#?}"),
        Err(e) => println!("{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(email: &str, is_me: bool, reply: Reply) -> Attendee {
        Attendee { name: None, email: Some(email.into()), is_me, reply }
    }

    /// Event with me and one guest, times in minutes.
    fn event(id: &str, start: i64, end: i64) -> Event {
        Event {
            id: id.into(),
            series: None,
            title: format!("Termin {id}"),
            start_ms: start * MINUTE,
            end_ms: end * MINUTE,
            all_day: false,
            canceled: false,
            attendees: vec![
                person("ich@example.org", true, Reply::Accepted),
                person("gast@example.org", false, Reply::Pending),
            ],
            link: None,
            calendar: "Arbeit".into(),
        }
    }

    fn block(id: &str, start: i64, end: i64) -> Event {
        Event { attendees: vec![], ..event(id, start, end) }
    }

    fn rec(start: i64, end: i64) -> Recording<'static> {
        let duration_ms = Some((end - start) * MINUTE);
        Recording { start_ms: start * MINUTE, duration_ms, title: "Meeting — 10:56", app: None }
    }

    /// A sure match as `=a`, otherwise the suggestions as `a b`.
    fn result(rec: &Recording, events: &[Event]) -> String {
        match assign(rec, events) {
            Assignment::Sure(e) => format!("={}", e.id),
            Assignment::Open(list) => list.iter().map(|e| e.id.as_str()).collect::<Vec<_>>().join(" "),
        }
    }

    #[test]
    fn single_event_tolerates_early_late_and_long() {
        let events = [event("a", 60, 120)];
        for (start, end, expected) in [
            (60, 118, "=a"),
            (46, 115, "=a"), // started too early
            (85, 125, "=a"), // joined late
            (62, 200, "=a"), // ran far over
            (70, 75, "=a"),  // only part of it recorded
            (30, 110, "a"),  // half an hour early, probably something else
            (110, 160, "a"), // only touches the end of the event
            (40, 60, ""),    // ends before it starts
            (120, 150, ""),  // starts afterwards
        ] {
            assert_eq!(result(&rec(start, end), &events), expected, "{start} to {end}");
        }
        assert_eq!(result(&Recording { duration_ms: None, ..rec(58, 58) }, &events), "=a", "unknown duration");
    }

    #[test]
    fn adjacent_and_overlapping_events() {
        let row = [event("a", 0, 60), event("b", 60, 120)];
        assert_eq!(result(&rec(56, 115), &row), "=b", "started before a ended");
        assert_eq!(result(&rec(2, 80), &row), "=a", "a ran over");
        assert_eq!(result(&rec(0, 120), &row), "a b", "both in one recording");
        assert_eq!(result(&rec(50, 70), &row), "a b");

        let same = [event("a", 0, 60), event("b", 0, 60)];
        assert_eq!(result(&rec(0, 60), &same), "a b");
        let titled = |title| Recording { title, ..rec(0, 60) };
        assert_eq!(result(&titled("Meet – TERMIN B"), &same), "=b", "the title decides");
        assert_eq!(result(&titled("Termin Berta"), &same), "a b", "only whole words count");
        let vague = same.map(|e| Event { title: if e.id == "a" { "Meeting" } else { "Planung" }.into(), ..e });
        assert_eq!(result(&rec(0, 60), &vague), "a b", "\"Meeting\" is no evidence");
        let far = [event("a", 0, 60), event("b", 50, 120)];
        assert_eq!(result(&titled("Termin b"), &far), "b a", "title and time disagree");
    }

    #[test]
    fn blocks_declined_and_foreign_events_are_never_sure() {
        let day = Event { all_day: true, ..event("tag", -600, 840) };
        let canceled = Event { canceled: true, ..event("x", 0, 60) };
        let mut declined = event("nein", 0, 60);
        declined.attendees[0].reply = Reply::Declined;
        assert_eq!(result(&rec(0, 60), &[day.clone(), canceled, declined.clone()]), "");

        let focus = block("fokus", -60, 180);
        let foreign =
            Event { attendees: vec![person("gast@example.org", false, Reply::Accepted)], ..event("f", 0, 60) };
        assert_eq!(result(&rec(0, 60), &[focus.clone(), foreign.clone()]), "f fokus");
        assert_eq!(result(&rec(0, 60), &[day, focus, foreign, declined, event("a", 0, 60)]), "=a");

        let own = [block("a", 0, 60)];
        assert_eq!(result(&Recording { title: "Termin a", ..rec(0, 60) }, &own), "=a", "same title");
        assert_eq!(result(&Recording { title: "Termin a Angebot", ..rec(0, 60) }, &own), "a");
    }

    #[test]
    fn app_must_not_contradict_the_link() {
        let meet = [Event { link: Some("https://meet.google.com/abc".into()), ..block("a", 0, 60) }];
        let app = |app| Recording { app: Some(app), ..rec(0, 60) };
        assert_eq!(result(&app("Google Meet"), &meet), "=a");
        assert_eq!(result(&app("Helium"), &meet), "=a");
        assert_eq!(result(&app("Microsoft Teams"), &meet), "a");
    }

    #[test]
    fn duplicates_count_once() {
        let mine = event("a", 0, 60);
        let colleague = Event { attendees: mine.attendees[1..].to_vec(), calendar: "Kollege".into(), ..mine.clone() };
        let copy = Event { id: "kopie".into(), ..mine.clone() };
        for events in [[mine.clone(), colleague.clone(), copy.clone()], [copy, colleague.clone(), mine.clone()]] {
            assert_eq!(result(&rec(0, 60), &events), "=a");
        }
        let mut declined = mine.clone();
        declined.attendees[0].reply = Reply::Declined;
        assert_eq!(result(&rec(0, 60), &[colleague.clone(), declined.clone()]), "", "my declining counts");
        assert_eq!(result(&rec(0, 60), &[declined, mine.clone()]), "=a", "accepted with another account");
        let canceled = Event { canceled: true, ..mine.clone() };
        assert_eq!(result(&rec(0, 60), &[mine.clone(), canceled]), "");

        let mut other = Event { id: "b".into(), ..mine.clone() };
        other.attendees[1].email = Some("andere@example.org".into());
        assert_eq!(result(&rec(0, 60), &[mine, other]), "a b", "same title, other guests");
    }

    #[test]
    fn identifiers_survive_changes_to_the_series() {
        let series = Some("0abc123@google.com".to_owned());
        let plain = identify("0abc123@google.com", true, 1_000_000);
        assert_eq!(plain, ("0abc123@google.com/1000".into(), series.clone()));
        assert_eq!(identify("0abc123@google.com/RID=505299600", true, 1_000_000), plain, "moved");
        assert_eq!(identify("0abc123@google.com<!ExceptionDate!>20161205", true, 1_000_000), plain);
        for split in ["0abc123_R20261015T080000@google.com", "0abc123_R20261015@google.com/RID=5"] {
            assert_eq!(identify(split, true, 1_000_000).1, series, "this and following events");
        }
        assert_eq!(identify("0abc123@google.com", false, 0), ("0abc123@google.com".into(), None));
        assert_eq!(series_key("ab_Rest@google.com"), "ab_Rest@google.com");
        assert_eq!(series_key("040000_R20261015@example.org"), "040000_R20261015@example.org");
    }

    #[test]
    fn finds_meeting_links() {
        for (text, link) in [
            ("Beitreten: https://meet.google.com/abc-defg-hij.", Some("https://meet.google.com/abc-defg-hij")),
            ("<a href=\"https://firma.zoom.us/j/1?a=1&amp;pwd=2\">", Some("https://firma.zoom.us/j/1?a=1&pwd=2")),
            ("https://tel.meet.google.com/x https://example.org/zoom.us", None),
            ("https://notzoom.us/j/1 Raum 5", None),
        ] {
            assert_eq!(meeting_link(text).as_deref(), link, "{text}");
        }
    }

    #[test]
    fn the_answer_beats_a_stale_status() {
        assert_eq!(answered(true, Access::NotAsked), Access::Granted);
        assert_eq!(answered(false, Access::NotAsked), Access::Denied);
        assert_eq!(answered(false, Access::Denied), Access::Denied);
        assert_eq!(answered(false, Access::Granted), Access::Granted, "turned on in System Settings meanwhile");
    }

    #[test]
    fn reading_the_status_works_without_a_dialog() {
        access();
    }
}
