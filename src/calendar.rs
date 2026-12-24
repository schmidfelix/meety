//! Reads events from the macOS calendar (EventKit) and matches them to Hex meetings. The only things ever written are
//! blocks of time and reminders the user clicked to add, and only those can be removed again; see `Planner`.
//! `events` blocks and therefore does not belong on the UI thread.
#![allow(unsafe_code)] // objc2 marks every EventKit call as unsafe.

use std::collections::{HashMap, HashSet};

use block2::RcBlock;
use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::Bool;
use objc2_event_kit::{
    EKAlarm, EKAuthorizationStatus, EKCalendar, EKCalendarItem, EKEntityType, EKEvent, EKEventAvailability,
    EKEventStatus, EKEventStore, EKParticipant, EKParticipantStatus, EKParticipantType, EKReminder, EKSpan,
};
use objc2_foundation::{
    NSCalendar, NSCalendarIdentifierGregorian, NSCalendarUnit, NSDate, NSError, NSString, NSTimeZone, NSURL,
};
use serde::{Deserialize, Serialize};

use crate::db::Result;
use crate::summary;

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

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(debug_assertions, derive(serde::Deserialize))]
pub struct Attendee {
    pub name: Option<String>,
    pub email: Option<String>,
    pub is_me: bool,
    pub reply: Reply,
}

#[derive(Clone, Debug, PartialEq)]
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
    /// Identifier and series of the same event in other calendars, see [`distinct`]. A stored assignment
    /// may point to any of them.
    #[cfg_attr(debug_assertions, serde(default))]
    pub copies: Vec<(String, Option<String>)>,
}

impl Event {
    pub fn is(&self, id: &str) -> bool {
        self.id == id || self.copies.iter().any(|(copy, _)| copy == id)
    }

    /// Series identifiers of this event and its copies.
    pub fn all_series(&self) -> impl Iterator<Item = &String> {
        self.series.iter().chain(self.copies.iter().filter_map(|(_, series)| series.as_ref()))
    }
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
    status(EKEntityType::Event)
}

/// The same for Reminders, a permission of its own.
pub fn reminders_access() -> Access {
    #[cfg(debug_assertions)]
    if cfg!(test) || invented().is_some() {
        // For trying out the interface: `not-asked` or `denied`.
        return match std::env::var("MEETY_TEST_REMINDERS").as_deref() {
            Ok("not-asked") => Access::NotAsked,
            Ok("denied") => Access::Denied,
            Err(_) if cfg!(test) => Access::Denied,
            _ => Access::Granted,
        };
    }
    status(EKEntityType::Reminder)
}

fn status(of: EKEntityType) -> Access {
    // EventKit answers from any connection to the calendar service that is still alive, and each one keeps
    // its first answer. On a thread without a pool that connection never dies, and the app would not see
    // the user's permission until a restart.
    let status = autoreleasepool(|_| unsafe { EKEventStore::authorizationStatusForEntityType(of) });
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
    if cfg!(test) || invented().is_some() {
        return done(Access::Denied);
    }
    request(EKEntityType::Event, done);
}

/// The same for Reminders.
pub fn request_reminders(done: impl Fn(Access) + Send + 'static) {
    #[cfg(debug_assertions)]
    if cfg!(test) || invented().is_some() {
        return done(Access::Denied);
    }
    request(EKEntityType::Reminder, done);
}

fn request(what: EKEntityType, done: impl Fn(Access) + Send + 'static) {
    if status(what) != Access::NotAsked {
        return done(status(what));
    }
    autoreleasepool(|_| {
        let store = unsafe { EKEventStore::new() };
        let keep_alive = store.clone();
        let block = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
            let _ = &keep_alive;
            done(answered(granted.as_bool(), status(what)));
        });
        let block = RcBlock::as_ptr(&block);
        if what == EKEntityType::Event {
            unsafe { store.requestFullAccessToEventsWithCompletion(block) }
        } else {
            unsafe { store.requestFullAccessToRemindersWithCompletion(block) }
        }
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

/// All events touching the period, sorted by start, each only once even if it is in several calendars.
/// Without access an error, never a dialog.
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
        return invented_events(std::path::Path::new(&path), from_ms, to_ms);
    }
    let date = |ms: i64| NSDate::dateWithTimeIntervalSince1970(ms as f64 / 1000.0);
    let events: Vec<Event> = autoreleasepool(|_| unsafe {
        let store = EKEventStore::new();
        let range = store.predicateForEventsWithStartDate_endDate_calendars(&date(from_ms), &date(to_ms), None);
        store.eventsMatchingPredicate(&range).iter().filter_map(|e| convert(&e)).collect()
    });
    Ok(distinct(events))
}

#[cfg(debug_assertions)]
fn invented_events(path: &std::path::Path, from_ms: i64, to_ms: i64) -> Result<Vec<Event>> {
    let mut events: Vec<Event> = serde_json::from_slice(&std::fs::read(path)?)?;
    events.retain(|e| e.end_ms > from_ms && e.start_ms < to_ms);
    Ok(distinct(events))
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
        let link = [text(url), text(e.location()), text(e.notes())].iter().find_map(|t| meeting_link(t));
        // The address that was invited, or else the account of the calendar. One that can't be changed may be a
        // colleague's, and is named after them.
        let account = calendar.as_ref().and_then(|c| c.source()).map(|s| s.title().to_string());
        let own = calendar.as_ref().filter(|c| c.allowsContentModifications());
        let own = own.map(|c| text(msg_send![&**c, title]));
        let me = attendees.iter().find(|a| a.is_me).and_then(|a| a.email.clone());
        let me = me.or_else(|| [account, own].into_iter().flatten().find(|name| is_address(name)));
        Some(Event {
            id,
            series,
            title: text(title).trim().to_owned(),
            start_ms,
            end_ms,
            all_day: e.isAllDay(),
            canceled: e.status() == EKEventStatus::Canceled,
            attendees,
            link: link.map(|link| as_account(link, me.as_deref())),
            calendar: text(calendar.and_then(|c| msg_send![&c, title])),
            copies: Vec::new(),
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
    ("teams", "teams.cloud.microsoft"),
    ("zoom", "zoom.us"),
    ("webex", "webex.com"),
    ("whereby", "whereby.com"),
    ("jitsi", "meet.jit.si"),
];

/// What stands in an invitation comes from others, and this address may get opened: only https, and only a plain host
/// name of a known service, without anything that could make it lead elsewhere.
fn service_of_link(link: &str) -> Option<&'static str> {
    let host = link.strip_prefix("https://")?.split(['/', '?', '#']).next()?.to_lowercase();
    let plain = host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if !plain || !link.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    if host.starts_with("tel.") || host.starts_with("support.") {
        return None; // Dial-in numbers and help pages
    }
    let fits = |domain: &str| host.strip_suffix(domain).is_some_and(|sub| sub.is_empty() || sub.ends_with('.'));
    SERVICES.iter().find(|(_, domain)| fits(domain)).map(|(name, _)| *name)
}

fn service_of_app(app: &str) -> Option<&'static str> {
    let app = app.to_lowercase();
    SERVICES.iter().find(|(name, _)| app.contains(name)).map(|(name, _)| *name)
}

/// Whether this call can be one in Google Meet: neither the app Hex recorded nor else the link of the event is that of
/// another service. A browser, or no app at all, says nothing.
pub fn may_be_meet(app: Option<&str>, link: Option<&str>) -> bool {
    app.and_then(service_of_app).or_else(|| link.and_then(service_of_link)).is_none_or(|s| s == "google meet")
}

fn meeting_link(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || "<>\"'()[]".contains(c))
        .find(|word| service_of_link(word).is_some())
        .map(|word| word.trim_end_matches(['.', ',', ';']).replace("&amp;", "&"))
}

/// Whether the title of a recording has that of the event in it. Single words such as "Meeting" prove nothing.
pub fn names(recording: &str, event: &str) -> bool {
    let event = words(event);
    event.contains(' ') && format!(" {} ", words(recording)).contains(&format!(" {event} "))
}

/// Matches a recording to its event. When in doubt `Open`, because a wrong match is worse than none.
/// `events` should cover one day before and after the recording and contain no duplicates.
pub fn assign<'a>(rec: &Recording, events: &'a [Event]) -> Assignment<'a> {
    /// A recording may start this much earlier than planned.
    const EARLY: i64 = 15 * MINUTE;
    let length = rec.duration_ms.filter(|d| *d > 0).unwrap_or(30 * MINUTE);
    let rec_title = words(rec.title);
    let app = rec.app.and_then(service_of_app);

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
        let telling = title.contains(' ');
        let titled = names(rec.title, &event.title);
        let service = event.link.as_deref().and_then(service_of_link);
        let other_service = app.is_some() && service.is_some() && app != service;
        // Has guests, but not me: the event comes from a colleague's calendar.
        let not_mine = !event.attendees.is_empty() && my_reply(event).is_none();
        // Without guests and link it is usually a focus block, unless the recording has the same name.
        let is_block = event.link.is_none() && event.attendees.iter().all(|a| a.is_me);
        Some(Rated {
            event,
            strong: !other_service
                && !not_mine
                && !is_placeholder(event)
                && (!is_block || telling && rec_title == title),
            titled,
            in_time: rec.start_ms >= event.start_ms - EARLY && 2 * shared >= length.min(planned),
            fit: shared as f64 / (length + planned - shared) as f64,
        })
    };
    let possible =
        |e: &&Event| !e.all_day && !e.canceled && e.end_ms > e.start_ms && my_reply(e) != Some(Reply::Declined);
    let mut rated: Vec<_> = events.iter().filter(possible).filter_map(rate).collect();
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

/// Merges the copies of an event from several calendars into its fullest version and drops placeholders
/// such as "Busy" next to a named event. The result does not depend on the order of `events`.
fn distinct(mut events: Vec<Event>) -> Vec<Event> {
    let canceled: HashSet<String> = events.iter().filter(|e| e.canceled).map(|e| e.id.clone()).collect();
    for e in &mut events {
        e.canceled = canceled.contains(&e.id);
    }
    // A guest list in one calendar can contain my address of another one.
    let my_emails: HashSet<String> =
        events.iter().flat_map(|e| &e.attendees).filter(|a| a.is_me).filter_map(|a| a.email.clone()).collect();

    // Fullest version first. My reply counts more than the copy in a colleague's calendar.
    events.sort_by(|a, b| {
        let full = |e: &Event| (my_reply(e), e.attendees.len(), e.link.is_some(), e.series.is_some());
        let rest =
            |e: &Event| (e.id.clone(), e.start_ms, e.end_ms, e.calendar.clone(), e.title.clone(), e.link.clone());
        full(b).partial_cmp(&full(a)).unwrap().then_with(|| rest(a).cmp(&rest(b)))
    });
    let (placeholders, named): (Vec<_>, Vec<_>) = events.into_iter().partition(is_placeholder);
    let mut result: Vec<Event> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut by_time: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for e in named.into_iter().chain(placeholders) {
        let time = by_time.entry((e.start_ms, e.end_ms)).or_default();
        let mut same = by_id.get(&e.id).copied();
        same = same.or_else(|| time.iter().copied().find(|i| is_copy(&result[*i], &e, &my_emails)));
        if same.is_none() && is_placeholder(&e) {
            let mut events = time.iter().copied().filter(|i| !result[*i].canceled && !is_placeholder(&result[*i]));
            if let Some(first) = events.next() {
                // With several events at this time, nobody knows which one the placeholder stands for.
                if events.next().is_none() {
                    // Without its series: a "Busy" series can cover events of different series.
                    result[first].copies.push((e.id, None));
                }
                continue;
            }
        }
        match same {
            Some(i) => {
                by_id.insert(e.id.clone(), i);
                merge(&mut result[i], e, &my_emails);
            }
            None => {
                by_id.insert(e.id.clone(), result.len());
                time.push(result.len());
                result.push(e);
            }
        }
    }
    result.sort_by(|a, b| (a.start_ms, a.end_ms, &a.id).cmp(&(b.start_ms, b.end_ms, &b.id)));
    result
}

/// Same title at the same time, unless guests or links clearly say otherwise.
fn is_copy(a: &Event, b: &Event, my_emails: &HashSet<String>) -> bool {
    let guests = |e| guests(e, my_emails).collect::<Vec<_>>();
    let (of_a, of_b) = (guests(a), guests(b));
    let other_guests =
        !of_a.is_empty() && !of_b.is_empty() && !of_a.iter().any(|p| of_b.iter().any(|q| same_person(p, q)));
    let address = |e: &Event| {
        let link = e.link.as_deref()?.split(['?', '#']).next()?;
        Some(link.trim_end_matches('/').to_lowercase())
    };
    let other_link = address(a).zip(address(b)).is_some_and(|(a, b)| a != b);
    let title = |e: &Event| Some(words(&e.title)).filter(|t| !t.is_empty()).unwrap_or_else(|| e.title.clone());
    (a.start_ms, a.end_ms, a.canceled) == (b.start_ms, b.end_ms, b.canceled)
        && title(a) == title(b)
        && !other_guests
        && !other_link
}
fn is_address(text: &str) -> bool {
    text.split_once('@').is_some_and(|(name, host)| !name.is_empty() && host.contains('.'))
        && !text.contains(char::is_whitespace)
}

/// Google Meet opens with the first account of the browser unless the link names another one. A number that is in it
/// already counts the accounts of whoever sent it.
fn as_account(link: String, me: Option<&str>) -> String {
    let Some(me) = me.filter(|_| service_of_link(&link) == Some("google meet")) else { return link };
    let page = link.split('#').next().unwrap_or_default();
    let (page, query) = page.split_once('?').unwrap_or((page, ""));
    let mut to = format!("{page}?");
    for part in query.split('&').filter(|part| !part.is_empty() && !part.starts_with("authuser=")) {
        to += &format!("{part}&");
    }
    to += "authuser=";
    for b in me.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'@' => to.push(b as char),
            _ => to += &format!("%{b:02X}"),
        }
    }
    to
}

fn merge(into: &mut Event, copy: Event, my_emails: &HashSet<String>) {
    let new: Vec<Attendee> =
        guests(&copy, my_emails).filter(|p| !into.attendees.iter().any(|q| same_person(p, q))).cloned().collect();
    into.attendees.extend(new);
    if !into.is(&copy.id) {
        into.copies.push((copy.id, copy.series.clone()));
    }
    into.series = into.series.take().or(copy.series);
    into.link = into.link.take().or(copy.link);
}

fn guests<'a>(e: &'a Event, my_emails: &HashSet<String>) -> impl Iterator<Item = &'a Attendee> {
    e.attendees.iter().filter(|a| !a.is_me && !a.email.as_ref().is_some_and(|m| my_emails.contains(m)))
}

fn same_person(a: &Attendee, b: &Attendee) -> bool {
    if a.email.is_some() && b.email.is_some() { a.email == b.email } else { a.name.is_some() && a.name == b.name }
}

/// Blocks time in one calendar for an event in another, without saying which.
pub fn is_placeholder(e: &Event) -> bool {
    const TITLES: &[&str] = &[
        "busy",
        "beschäftigt",
        "gebucht",
        "booked",
        "belegt",
        "reserviert",
        "reserved",
        "blocked",
        "blockiert",
        "geblockt",
        "blocker",
        "unavailable",
        "nicht verfügbar",
        "private",
        "privat",
        "private event",
        "private appointment",
        "privater termin",
        "no title",
        "untitled",
        "kein titel",
        "ohne titel",
    ];
    let title = e.title.trim();
    (title.is_empty() || TITLES.contains(&words(title).as_str()))
        && e.link.is_none()
        && e.attendees.iter().all(|a| a.is_me)
}

/// The address to join, if it is safe to open.
pub fn join_link(e: &Event) -> Option<&str> {
    e.link.as_deref().filter(|link| service_of_link(link).is_some())
}

/// Something to be reminded of: I take part, and there is somebody to talk to. A block of time, also one Meety added
/// itself, has neither guests nor a link.
pub fn is_call(e: &Event) -> bool {
    let reply = my_reply(e);
    let with_others = e.attendees.iter().any(|a| !a.is_me);
    !e.all_day
        && !e.canceled
        && e.end_ms > e.start_ms
        && reply != Some(Reply::Declined)
        // Out of the calendar of a colleague otherwise.
        && (reply.is_some() || e.attendees.is_empty())
        && (with_others || join_link(e).is_some())
}

pub fn my_reply(e: &Event) -> Option<Reply> {
    e.attendees.iter().find(|a| a.is_me).map(|a| a.reply)
}

/// Only words, lowercase and separated by one space each.
pub fn words(s: &str) -> String {
    let lower = s.to_lowercase();
    lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// A calendar that can take a block of time, or a list for reminders.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub id: String,
    pub title: String,
    /// Account it belongs to, such as "Google". A colleague's calendar can be among those of an account.
    pub account: String,
}

impl Target {
    /// The name, with the account if another one has the same.
    pub fn label(&self, all: &[Target]) -> String {
        let same = all.iter().any(|t| t.id != self.id && t.title == self.title);
        if same && !self.account.is_empty() { format!("{} ({})", self.title, self.account) } else { self.title.clone() }
    }
}

/// What to add. Never has guests, so nobody gets an invitation.
#[derive(Debug)]
pub enum New<'a> {
    /// `calendar`: id of a [`Target`].
    Block { title: &'a str, start_ms: i64, end_ms: i64, calendar: &'a str },
    Reminder {
        title: &'a str,
        due_ms: i64,
        /// Id of a [`Target`]. `None`: the one macOS uses.
        list: Option<&'a str>,
    },
}

/// Something Meety added, enough to find it again and to notice changes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Created {
    id: String,
    /// Survives if an account is synced anew.
    external: Option<String>,
    /// Checksum of how it was right after saving.
    seen: u32,
    /// The same for the finer points. `None`: added before Meety looked at them.
    #[serde(default)]
    extras: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Removal {
    Removed,
    /// Somebody deleted it already.
    Gone,
    /// Somebody changed it, so it stays.
    Changed,
}

/// Where blocks and reminders go. Blocks the thread, like `events`.
pub enum Planner {
    #[cfg_attr(test, allow(dead_code))]
    Mac,
    /// Made-up events from a JSON file; what is added goes into a file next to it.
    #[cfg(debug_assertions)]
    Invented(std::path::PathBuf),
}

impl Planner {
    /// Like `events`, the invented calendar if there is one.
    pub fn current() -> Self {
        #[cfg(debug_assertions)]
        if let Some(path) = invented() {
            return Planner::Invented(path.into());
        }
        // A test must never write to the real calendar. Without one of its own, everything fails.
        #[cfg(test)]
        return Planner::Invented("/nowhere/calendar.json".into());
        #[cfg(not(test))]
        Planner::Mac
    }

    pub fn events(&self, from_ms: i64, to_ms: i64) -> Result<Vec<Event>> {
        match self {
            Planner::Mac => events(from_ms, to_ms),
            #[cfg(debug_assertions)]
            Planner::Invented(path) => invented_events(path, from_ms, to_ms),
        }
    }

    /// Times that are taken, in no order.
    pub fn busy(&self, from_ms: i64, to_ms: i64) -> Result<Vec<(i64, i64)>> {
        match self {
            Planner::Mac => mac::busy(from_ms, to_ms),
            #[cfg(debug_assertions)]
            Planner::Invented(path) => {
                let events = invented_events(path, from_ms, to_ms)?;
                let others = people(events.iter());
                let taken = events.iter().filter(|e| takes_time(e, true, None, &others));
                let mut busy: Vec<_> = taken.map(|e| (e.start_ms, e.end_ms)).collect();
                busy.extend(file::load(path)?.iter().filter(|i| !i.reminder).map(|i| (i.start_ms, i.end_ms)));
                Ok(busy)
            }
        }
    }

    /// Whether calendars, or lists for reminders, can be read. Never shows a dialog.
    pub fn access(&self, reminders: bool) -> Access {
        match self {
            Planner::Mac if reminders => reminders_access(),
            Planner::Mac => access(),
            #[cfg(debug_assertions)]
            Planner::Invented(path) => match path.to_str() {
                Some("not-asked") => Access::NotAsked,
                Some("denied") => Access::Denied,
                _ if reminders && !cfg!(test) => reminders_access(),
                _ => Access::Granted,
            },
        }
    }

    /// Calendars, or lists for reminders, that can be written to and the id of the one macOS uses for new entries, if
    /// it is among them. Fails without access and never asks for it.
    pub fn targets(&self, reminders: bool) -> Result<(Vec<Target>, Option<String>)> {
        match self {
            Planner::Mac => mac::targets(if reminders { EKEntityType::Reminder } else { EKEntityType::Event }),
            #[cfg(debug_assertions)]
            Planner::Invented(_) if self.access(reminders) != Access::Granted => Err("No access.".into()),
            #[cfg(debug_assertions)]
            Planner::Invented(_) => {
                let target =
                    |id: &str, account: &str| Target { id: id.into(), title: id.into(), account: account.into() };
                Ok(match reminders {
                    false => (vec![target("Work", "Google"), target("Private", "iCloud")], Some("Work".into())),
                    true => {
                        (vec![target("Reminders", "iCloud"), target("Errands", "iCloud")], Some("Reminders".into()))
                    }
                })
            }
        }
    }

    pub fn add(&self, new: &New) -> Result<Created> {
        match self {
            Planner::Mac => mac::add(new),
            #[cfg(debug_assertions)]
            Planner::Invented(path) => file::add(path, new),
        }
    }

    /// Only what Meety added itself, and only if it is unchanged.
    pub fn remove(&self, created: &Created) -> Result<Removal> {
        match self {
            Planner::Mac => mac::remove(created),
            #[cfg(debug_assertions)]
            Planner::Invented(path) => file::remove(path, created),
        }
    }
}

/// Whether nothing else fits next to this event. `mine`: it is in a calendar I can write to; `busy`: as the event
/// says itself, if it does; `others`: see [`people`].
fn takes_time(e: &Event, mine: bool, busy: Option<bool>, others: &HashSet<String>) -> bool {
    let me = my_reply(e);
    if e.canceled || me == Some(Reply::Declined) {
        return false;
    }
    if e.all_day && is_holiday_calendar(&e.calendar) {
        return true;
    }
    if !(if e.attendees.is_empty() { mine } else { me.is_some() }) {
        return false;
    }
    if !e.all_day {
        return busy != Some(false);
    }
    let title = words(&e.title);
    let about_others = others.contains(&words(&e.calendar)) || title.split(' ').any(|w| others.contains(w));
    // Calendars tend to mark days off as free, so the title counts more.
    !about_others
        && !["geburtstag", "birthday"].iter().any(|w| title.contains(w))
        && (busy == Some(true) || is_absence(&title))
}

/// Public holidays come from calendars such as "Feiertage in Deutschland" or "US Holidays".
fn is_holiday_calendar(name: &str) -> bool {
    /// Whose days off say nothing about mine.
    const OTHERS: [&str; 7] = ["team", "kolleg", "mitarbeiter", "colleague", "staff", "school", "schul"];
    let name = words(name);
    ["feiertag", "holiday"].iter().any(|w| name.contains(w)) && !OTHERS.iter().any(|w| name.contains(w))
}

/// `title` as from `words`.
// ponytail: a list of words in German and English. An all-day event with another one still counts if it is marked busy.
fn is_absence(title: &str) -> bool {
    const WORDS: [&str; 17] = [
        "frei",
        "krank",
        "krankgeschrieben",
        "abwesend",
        "abwesenheit",
        "elternzeit",
        "feiertag",
        "betriebsferien",
        "urlaubstag",
        "urlaubstage",
        "vacation",
        "holiday",
        "holidays",
        "ooo",
        "pto",
        "sick",
        "absent",
    ];
    const PHRASES: [&str; 6] = ["out of office", "day off", "days off", "time off", "on leave", "parental leave"];
    /// Something to do about it, not the time itself.
    const NOTES: [&str; 9] =
        ["planen", "beantragen", "buchen", "einreichen", "eintragen", "plan", "book", "request", "party"];
    let mut each = title.split(' ');
    let absent = each.clone().any(|w| WORDS.contains(&w) || w.ends_with("urlaub"))
        || PHRASES.iter().any(|p| format!(" {title} ").contains(&format!(" {p} ")));
    absent && !each.any(|w| NOTES.contains(&w))
}

/// Other people in these events, by address, full and first name as from `words`. Their shared calendars are named
/// after them, and "Urlaub Anna" is not my own.
// ponytail: EventKit does not say whose a calendar is. A colleague who is in none of the events is not recognized.
fn people<'a>(events: impl Iterator<Item = &'a Event> + Clone) -> HashSet<String> {
    let names = |a: &Attendee| {
        let name = a.name.as_deref().map(words).unwrap_or_default();
        let first = name.split(' ').next().unwrap_or_default().to_owned();
        [a.email.as_deref().map(words).unwrap_or_default(), name, first]
    };
    let all = || events.clone().flat_map(|e| &e.attendees);
    let me: HashSet<String> = all().filter(|a| a.is_me).flat_map(names).collect();
    all().filter(|a| !a.is_me).flat_map(names).filter(|n| !n.is_empty() && !me.contains(n)).collect()
}

mod mac {
    use super::*;

    const NO_ACCESS: &str = "Meety is not allowed to add anything there. You can change that in System Settings under \
                             Privacy & Security.";

    fn store(what: EKEntityType) -> Result<Retained<EKEventStore>> {
        // Never a dialog, that is up to `request_access` and `request_reminders`.
        if status(what) != Access::Granted {
            return Err(NO_ACCESS.into());
        }
        Ok(unsafe { EKEventStore::new() })
    }

    fn date(ms: i64) -> Retained<NSDate> {
        NSDate::dateWithTimeIntervalSince1970(ms as f64 / 1000.0)
    }

    fn failed(e: Retained<NSError>) -> Box<dyn std::error::Error + Send + Sync> {
        e.localizedDescription().to_string().into()
    }

    pub fn busy(from_ms: i64, to_ms: i64) -> Result<Vec<(i64, i64)>> {
        autoreleasepool(|_| unsafe {
            let store = store(EKEntityType::Event)?;
            let range = store.predicateForEventsWithStartDate_endDate_calendars(&date(from_ms), &date(to_ms), None);
            let read = |e: Retained<EKEvent>| {
                let mine = e.calendar().is_some_and(|c| c.allowsContentModifications());
                let busy = match e.availability() {
                    EKEventAvailability::Free => Some(false),
                    EKEventAvailability::Busy | EKEventAvailability::Unavailable => Some(true),
                    _ => None,
                };
                Some((convert(&e)?, mine, busy))
            };
            let events: Vec<_> = store.eventsMatchingPredicate(&range).iter().filter_map(read).collect();
            let others = people(events.iter().map(|(e, ..)| e));
            let taken = events.iter().filter(|(e, mine, busy)| takes_time(e, *mine, *busy, &others));
            Ok(taken.map(|(e, ..)| (e.start_ms, e.end_ms)).collect())
        })
    }

    /// Not those of an account somebody else shared as a whole, nor subscribed ones.
    fn usable(c: &EKCalendar) -> bool {
        unsafe { c.allowsContentModifications() && !c.isSubscribed() && !c.source().is_some_and(|s| s.isDelegate()) }
    }

    pub fn targets(what: EKEntityType) -> Result<(Vec<Target>, Option<String>)> {
        autoreleasepool(|_| unsafe {
            let store = store(what)?;
            let list = store.calendarsForEntityType(what);
            let list = list.iter().filter(|c| usable(c)).map(|c| Target {
                id: c.calendarIdentifier().to_string(),
                title: c.title().to_string(),
                account: c.source().map(|s| s.title().to_string()).unwrap_or_default(),
            });
            let default = match what {
                EKEntityType::Reminder => store.defaultCalendarForNewReminders(),
                _ => store.defaultCalendarForNewEvents(),
            };
            let default = default.filter(|c| usable(c));
            Ok((list.collect(), default.map(|c| c.calendarIdentifier().to_string())))
        })
    }

    pub fn add(new: &New) -> Result<Created> {
        autoreleasepool(|_| unsafe {
            // Has to outlive the item, which only knows it weakly.
            let store = store(match new {
                New::Block { .. } => EKEntityType::Event,
                New::Reminder { .. } => EKEntityType::Reminder,
            })?;
            let item: Retained<EKCalendarItem> = match *new {
                New::Block { title, start_ms, end_ms, calendar } => {
                    let calendar = store.calendarWithIdentifier(&NSString::from_str(calendar)).filter(|c| usable(c));
                    let calendar = calendar.ok_or("This calendar can’t be written to. Please choose another one.")?;
                    let event = EKEvent::eventWithEventStore(&store);
                    event.setTitle(Some(&NSString::from_str(title)));
                    event.setTimeZone(Some(&NSTimeZone::systemTimeZone()));
                    event.setStartDate(Some(&date(start_ms)));
                    event.setEndDate(Some(&date(end_ms)));
                    event.setCalendar(Some(&calendar));
                    store.saveEvent_span_commit_error(&event, EKSpan::ThisEvent, true).map_err(failed)?;
                    Retained::into_super(event)
                }
                New::Reminder { title, due_ms, list } => {
                    let list = match list {
                        Some(id) => store
                            .calendarWithIdentifier(&NSString::from_str(id))
                            .filter(|c| usable(c))
                            .ok_or("This list can’t be written to. Please choose another one.")?,
                        None => store.defaultCalendarForNewReminders().ok_or("There is no list for reminders yet.")?,
                    };
                    let gregorian = NSCalendar::calendarWithIdentifier(NSCalendarIdentifierGregorian)
                        .ok_or("There is no calendar for the date.")?;
                    let units = NSCalendarUnit::Year
                        | NSCalendarUnit::Month
                        | NSCalendarUnit::Day
                        | NSCalendarUnit::Hour
                        | NSCalendarUnit::Minute;
                    let reminder = EKReminder::reminderWithEventStore(&store);
                    reminder.setTitle(Some(&NSString::from_str(title)));
                    reminder.setDueDateComponents(Some(&gregorian.components_fromDate(units, &date(due_ms))));
                    // Without an alarm there is no notification.
                    reminder.addAlarm(&EKAlarm::alarmWithAbsoluteDate(&date(due_ms)));
                    reminder.setCalendar(Some(&list));
                    store.saveReminder_commit_error(&reminder, true).map_err(failed)?;
                    Retained::into_super(reminder)
                }
            };
            Ok(Created {
                id: item.calendarItemIdentifier().to_string(),
                external: item.calendarItemExternalIdentifier().map(|s| s.to_string()),
                seen: seen(&item),
                extras: Some(extras(&item)),
            })
        })
    }

    pub fn remove(created: &Created) -> Result<Removal> {
        autoreleasepool(|_| unsafe {
            // Either permission may be there, and an identifier says nothing about the kind.
            if status(EKEntityType::Event) != Access::Granted && status(EKEntityType::Reminder) != Access::Granted {
                return Err(NO_ACCESS.into());
            }
            let store = EKEventStore::new();
            let item = store.calendarItemWithIdentifier(&NSString::from_str(&created.id)).or_else(|| {
                let external = NSString::from_str(created.external.as_ref()?);
                store.calendarItemsWithExternalIdentifier(&external).iter().next()
            });
            let Some(item) = item else { return Ok(Removal::Gone) };
            if seen(&item) != created.seen || created.extras.is_some_and(|e| e != extras(&item)) {
                return Ok(Removal::Changed);
            }
            match item.downcast::<EKEvent>() {
                Ok(event) => store.removeEvent_span_commit_error(&event, EKSpan::ThisEvent, true),
                Err(item) => match item.downcast::<EKReminder>() {
                    Ok(reminder) => store.removeReminder_commit_error(&reminder, true),
                    Err(_) => return Ok(Removal::Gone),
                },
            }
            .map_err(failed)?;
            Ok(Removal::Removed)
        })
    }

    /// Checksum of what a user may add without changing the entry itself.
    // ponytail: not the alarms of an event, since accounts may add their default ones while syncing, and then nothing
    // could be undone. An alarm the user has set goes with the event.
    unsafe fn extras(item: &EKCalendarItem) -> u32 {
        unsafe {
            let url = item.URL().and_then(|u| u.absoluteString()).map(|u| u.to_string());
            let own = if let Some(e) = item.downcast_ref::<EKEvent>() {
                format!("{:?}", e.availability())
            } else if let Some(r) = item.downcast_ref::<EKReminder>() {
                format!("{:?}", (r.priority(), r.alarms().map_or(0, |a| a.len())))
            } else {
                String::new()
            };
            summary::hash(&format!("{url:?} {own}"))
        }
    }

    /// Checksum of what a user would change, without what an account adds on its own.
    unsafe fn seen(item: &EKCalendarItem) -> u32 {
        unsafe {
            let ms = |d: Option<Retained<NSDate>>| d.map(|d| (d.timeIntervalSince1970() * 1000.0).round() as i64);
            let text = |s: Option<Retained<NSString>>| s.map(|s| s.to_string()).unwrap_or_default();
            let common = (
                text(msg_send![item, title]),
                text(item.notes()),
                text(item.location()),
                item.calendar().map(|c| c.calendarIdentifier().to_string()),
                item.attendees().map_or(0, |a| a.len()),
                item.hasRecurrenceRules(),
            );
            let own = if let Some(e) = item.downcast_ref::<EKEvent>() {
                format!("{:?}", (ms(msg_send![e, startDate]), ms(msg_send![e, endDate]), e.isAllDay()))
            } else if let Some(r) = item.downcast_ref::<EKReminder>() {
                let due = r.dueDateComponents();
                let due = due.map(|d| (d.year(), d.month(), d.day(), d.hour(), d.minute()));
                format!("{:?}", (due, r.isCompleted()))
            } else {
                String::new()
            };
            summary::hash(&format!("{common:?} {own}"))
        }
    }
}

/// The stand-in for tests and for trying out the interface.
#[cfg(debug_assertions)]
mod file {
    use super::*;
    use std::path::{Path, PathBuf};

    #[derive(Debug, Serialize, Deserialize)]
    pub struct Item {
        pub id: String,
        pub reminder: bool,
        pub title: String,
        pub start_ms: i64,
        pub end_ms: i64,
        pub calendar: String,
    }

    fn path(calendar: &Path) -> PathBuf {
        calendar.with_extension("created.json")
    }

    pub fn load(calendar: &Path) -> Result<Vec<Item>> {
        let path = path(calendar);
        Ok(if path.exists() { serde_json::from_slice(&std::fs::read(path)?)? } else { Vec::new() })
    }

    fn save(calendar: &Path, items: &[Item]) -> Result<()> {
        Ok(std::fs::write(path(calendar), serde_json::to_vec_pretty(items)?)?)
    }

    fn seen(item: &Item) -> u32 {
        summary::hash(&format!("{item:?}"))
    }

    pub fn add(calendar: &Path, new: &New) -> Result<Created> {
        let mut items = load(calendar)?;
        let id = format!("created-{}", items.len() + 1);
        let item = match *new {
            New::Block { title, start_ms, end_ms, calendar } => {
                Item { id, reminder: false, title: title.into(), start_ms, end_ms, calendar: calendar.into() }
            }
            New::Reminder { title, due_ms, list } => Item {
                id,
                reminder: true,
                title: title.into(),
                start_ms: due_ms,
                end_ms: due_ms,
                calendar: list.unwrap_or("Reminders").into(),
            },
        };
        let created = Created { id: item.id.clone(), external: None, seen: seen(&item), extras: None };
        items.push(item);
        save(calendar, &items)?;
        Ok(created)
    }

    pub fn remove(calendar: &Path, created: &Created) -> Result<Removal> {
        let mut items = load(calendar)?;
        let Some(i) = items.iter().position(|i| i.id == created.id) else { return Ok(Removal::Gone) };
        if seen(&items[i]) != created.seen {
            return Ok(Removal::Changed);
        }
        items.remove(i);
        save(calendar, &items)?;
        Ok(Removal::Removed)
    }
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
            copies: vec![],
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
        match assign(rec, &distinct(events.to_vec())) {
            Assignment::Sure(e) => format!("={}", e.id),
            Assignment::Open(list) => list.iter().map(|e| e.id.as_str()).collect::<Vec<_>>().join(" "),
        }
    }

    #[test]
    fn days_off_take_the_day_but_notes_and_colleagues_do_not() {
        let day = |calendar: &str, title: &str| Event {
            all_day: true,
            calendar: calendar.into(),
            title: title.into(),
            ..block("d", 0, 24 * 60 - 1)
        };
        let named = |name: &str, email: &str, is_me| Attendee {
            name: Some(name.into()),
            ..person(email, is_me, Reply::Accepted)
        };
        let team = Event {
            attendees: vec![
                named("Mia Berg", "mia@own.example", true),
                named("Anna Hoffmann", "anna@own.example", false),
            ],
            ..block("t", 0, 60)
        };
        let others = people([&team].into_iter());
        let takes = |e: &Event, mine, busy| takes_time(e, mine, busy, &others);

        // Subscribed, so not mine, and marked as free.
        for name in ["Feiertage in Deutschland", "Deutsche Feiertage", "US Holidays", "Holidays in Germany"] {
            assert!(takes(&day(name, "1. Weihnachtstag"), false, Some(false)), "{name}");
        }
        for name in ["Team Holidays", "School Holidays", "Mondphasen"] {
            assert!(!takes(&day(name, "Anything"), false, None), "{name}");
        }
        for title in [
            "Urlaub",
            "Weihnachtsurlaub",
            "Urlaub Mallorca",
            "Frei",
            "krank",
            "Vacation 🌴",
            "OOO",
            "Out of office",
            "Day off",
            "Urlaub Mia",
        ] {
            assert!(takes(&day("Work", title), true, Some(false)), "{title}");
        }
        for title in [
            "Anna Geburtstag",
            "Müll rausstellen",
            "Urlaub beantragen",
            "Urlaubsantrag",
            "Freigabe",
            "Kick-off",
            "Urlaub Anna",
        ] {
            assert!(!takes(&day("Work", title), true, None), "{title}");
        }
        assert!(takes(&day("Work", "Messe"), true, Some(true)), "marked as busy");
        assert!(!takes(&day("Work", "Bens Geburtstag"), true, Some(true)));
        for calendar in ["Anna Hoffmann", "anna@own.example"] {
            assert!(!takes(&day(calendar, "Urlaub"), true, Some(true)), "shared by a colleague, even to write");
        }
        assert!(!takes(&day("Ben", "Urlaub"), false, Some(true)), "shared to read");
        assert!(takes(&day("Mia Berg", "Urlaub"), true, None), "my own");
        assert!(!takes(&Event { canceled: true, ..day("Work", "Urlaub") }, true, None));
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

        let link = meet[0].link.as_deref();
        let zoom = Some("https://zoom.us/j/1");
        assert!(may_be_meet(None, link) && may_be_meet(Some("Helium"), link) && may_be_meet(Some("Google Meet"), zoom));
        assert!(may_be_meet(None, None) && may_be_meet(Some("Helium"), None), "in doubt");
        assert!(!may_be_meet(Some("Microsoft Teams"), link) && !may_be_meet(Some("Helium"), zoom));
        assert!(!may_be_meet(None, zoom));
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

    /// Merges in both orders and shows title, identifiers and series of what is left.
    fn merged(events: &[Event]) -> Vec<Event> {
        let result = distinct(events.to_vec());
        let reversed = distinct(events.iter().rev().cloned().collect());
        assert_eq!(format!("{result:?}"), format!("{reversed:?}"), "independent of the order");
        result
    }

    #[test]
    fn meet_opens_with_the_account_that_was_invited() {
        let to = |link: &str, me| as_account(link.into(), me);
        let me = Some("lena.mueller@nordwind.example");
        let meet = "https://meet.google.com/abc-defg-hij";
        let mine = format!("{meet}?authuser=lena.mueller@nordwind.example");
        assert_eq!(to(meet, me), mine);
        assert_eq!(to(&format!("{meet}?authuser=2#x"), me), mine, "that was the account of somebody else");
        assert_eq!(
            to(&format!("{meet}?hs=1&authuser=0"), Some("a+b&c@d.example")),
            format!("{meet}?hs=1&authuser=a%2Bb%26c@d.example")
        );
        assert_eq!(to(meet, None), meet);
        let zoom = "https://zoom.us/j/1?pwd=x";
        assert_eq!(to(zoom, me), zoom);
        assert!(service_of_link(&mine).is_some(), "it still gets opened");
        assert!(is_address("a@b.example") && !is_address("Google") && !is_address("Work @ home.example"));
    }

    #[test]
    fn copies_merge_into_the_fullest_event() {
        let series = |s: &str| Some(s.to_owned());
        let rich = Event { title: "Group Weekly".into(), ..event("a", 0, 60) };
        let bare = Event {
            title: "group  weekly ".into(),
            series: series("s2"),
            link: Some("https://meet.google.com/abc".into()),
            ..block("b", 0, 60)
        };
        let list = merged(&[rich.clone(), bare.clone()]);
        assert_eq!(list.len(), 1);
        let e = &list[0];
        assert_eq!((e.id.as_str(), e.attendees.len(), e.series.as_deref()), ("a", 2, Some("s2")));
        assert!(e.link.is_some() && e.is("a") && e.is("b") && !e.is("c"));
        let both = merged(&[Event { series: series("s1"), ..rich.clone() }, bare.clone()]);
        assert_eq!(both[0].all_series().collect::<Vec<_>>(), ["s1", "s2"]);

        let zoom = Event { link: Some("https://zoom.us/j/1".into()), ..rich.clone() };
        assert_eq!(merged(&[zoom, bare.clone()]).len(), 2, "different meeting links");
        let same = Event { link: Some("https://meet.google.com/ABC/?authuser=1".into()), ..rich.clone() };
        assert_eq!(merged(&[same, bare.clone()]).len(), 1);
        assert_eq!(merged(&[rich.clone(), Event { end_ms: 61 * MINUTE, ..bare }]).len(), 2, "different time");
        let emoji = |id: &str, title: &str| Event { title: title.into(), ..block(id, 0, 60) };
        assert_eq!(merged(&[emoji("a", "🎉"), emoji("b", "🚀")]).len(), 2);
    }

    #[test]
    fn duplicates_no_longer_prevent_a_sure_match() {
        let a = event("a", 0, 60);
        // The copy names me with the address of another calendar.
        let mut own = Event { id: "b".into(), ..a.clone() };
        own.attendees = vec![
            person("ich@privat.example", true, Reply::Accepted),
            person("ich@example.org", false, Reply::Accepted),
        ];
        assert_eq!(result(&rec(0, 60), &[a.clone(), own]), "=a");
        // Each copy knows a guest the other does not.
        let with = |id: &str, email: &str| {
            let mut e = Event { id: id.into(), ..a.clone() };
            e.attendees.push(person(email, false, Reply::Pending));
            e
        };
        assert_eq!(result(&rec(0, 60), &[with("a", "x@example.org"), with("b", "y@example.org")]), "=a");
        // Only the copy knows the link.
        let only_me = Event { attendees: a.attendees[..1].to_vec(), ..a.clone() };
        let link = Event { id: "b".into(), link: Some("https://meet.google.com/x".into()), ..block("a", 0, 60) };
        assert_eq!(result(&rec(0, 60), &[only_me, link]), "=a");
    }

    #[test]
    fn placeholders_give_way_to_named_events() {
        let busy = |id: &str, title: &str| Event { title: title.into(), series: Some("b".into()), ..block(id, 0, 60) };
        let real = block("a", 0, 60);
        for title in ["Busy", "beschäftigt", " ", "Reserviert"] {
            let list = merged(&[busy("p", title), real.clone()]);
            assert_eq!(list.len(), 1, "{title}");
            assert!(list[0].id == "a" && list[0].is("p") && list[0].series.is_none(), "{title}");
        }
        assert_eq!(merged(&[busy("p", "Busy"), busy("q", "Busy")]).len(), 1);
        let alone = [busy("p", "Busy")];
        assert_eq!(result(&rec(0, 60), &alone), "p");
        assert_eq!(result(&Recording { title: "nicht verfügbar", ..rec(0, 60) }, &[busy("p", "Nicht verfügbar")]), "p");
        let canceled = Event { canceled: true, ..real.clone() };
        assert_eq!(merged(&[busy("p", "Busy"), canceled]).len(), 2, "a canceled event replaces nothing");
        let list = merged(&[busy("p", "Busy"), real, block("c", 0, 60)]);
        assert!(list.len() == 2 && list.iter().all(|e| !e.is("p")), "belongs to neither for sure");
        let meeting = Event { title: "Busy".into(), ..event("g", 0, 60) };
        assert_eq!(result(&rec(0, 60), &[meeting]), "=g", "guests make it a real event");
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
