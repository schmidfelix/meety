//! Termine aus dem macOS-Kalender (EventKit), nur lesend, und ihre Zuordnung zu Hex-Meetings.
//! `events` blockiert und gehört deshalb nicht auf den UI-Thread.
#![allow(unsafe_code)] // Alle EventKit-Aufrufe gelten in objc2 als unsafe.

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
    /// Abgelehnt, gesperrt oder nur Schreibzugriff. Ändern kann das nur der Nutzer in den Systemeinstellungen.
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
    /// Kennung dieses einen Vorkommens. Bleibt beim Verschieben gleich und ist in allen Kalendern dieselbe.
    pub id: String,
    /// Kennung der Serie, `None` bei Einzelterminen. Siehe [`series_key`].
    pub series: Option<String>,
    pub title: String,
    pub start_ms: i64,
    pub end_ms: i64,
    /// Ganztägige Termine beginnen und enden in der Zeitzone des Macs.
    pub all_day: bool,
    pub canceled: bool,
    /// Personen samt Organisator, ohne Räume und Geräte. Leer, wenn niemand eingeladen ist.
    pub attendees: Vec<Attendee>,
    pub link: Option<String>,
    pub calendar: String,
}

/// Was die Zuordnung von einer Hex-Aufnahme wissen muss.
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
    /// Nicht eindeutig: Vorschläge für den Nutzer, beste zuerst. Leer heißt, es gibt keinen passenden Termin.
    Open(Vec<&'a Event>),
}

/// Für Bilder und Handversuche: `offen`, `verweigert` oder der Pfad einer JSON-Liste erfundener Termine.
#[cfg(debug_assertions)]
fn invented() -> Option<String> {
    std::env::var("MEETY_TEST_KALENDER").ok()
}

/// Fragt nur den Stand ab und zeigt nie einen Dialog.
pub fn access() -> Access {
    #[cfg(debug_assertions)]
    if let Some(calendar) = invented() {
        return match calendar.as_str() {
            "offen" => Access::NotAsked,
            "verweigert" => Access::Denied,
            _ => Access::Granted,
        };
    }
    match unsafe { EKEventStore::authorizationStatusForEntityType(EKEntityType::Event) } {
        EKAuthorizationStatus::NotDetermined => Access::NotAsked,
        EKAuthorizationStatus::FullAccess => Access::Granted,
        _ => Access::Denied,
    }
}

/// Bittet um Lesezugriff und kehrt sofort zurück. Beim ersten Mal zeigt macOS seinen Dialog, deshalb
/// nur auf einen Klick hin aufrufen. `done` läuft auf einem fremden Thread.
pub fn request_access(done: impl Fn(Access) + Send + 'static) {
    #[cfg(debug_assertions)]
    if invented().is_some() {
        return done(Access::Denied);
    }
    if access() != Access::NotAsked {
        return done(access());
    }
    let store = unsafe { EKEventStore::new() };
    let keep_alive = store.clone();
    let block = RcBlock::new(move |_granted: Bool, _error: *mut NSError| {
        let _ = &keep_alive;
        done(access());
    });
    unsafe { store.requestFullAccessToEventsWithCompletion(RcBlock::as_ptr(&block)) };
}

/// Alle Termine, die den Zeitraum berühren, nach Beginn sortiert. Ohne Zugriff ein Fehler, nie ein Dialog.
// ponytail: öffnet den Kalender bei jedem Aufruf neu und sieht so immer den aktuellen Stand. Wer oft
// fragt, hält einen EKEventStore und hört auf EKEventStoreChangedNotification.
pub fn events(from_ms: i64, to_ms: i64) -> Result<Vec<Event>> {
    if access() != Access::Granted {
        return Err("Meety darf den Kalender nicht lesen.".into());
    }
    if to_ms - from_ms > 4 * 365 * 24 * 60 * MINUTE {
        return Err("EventKit liefert höchstens vier Jahre auf einmal.".into());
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

/// `None` nur bei Terminen ohne Zeit. Felder, die laut Apple-Header `null_unspecified` sind oder in der
/// Praxis fehlen können, werden per `msg_send!` gelesen, weil objc2 bei `nil` sonst abbricht.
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
            // Bei Terminen in Zweitkalendern nennt Google den Kalender selbst als Organisator.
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

/// Termin- und Serienkennung. `original_ms` ist der ursprünglich geplante Beginn (`occurrenceDate`),
/// er ändert sich nicht, wenn das Vorkommen verschoben wird.
fn identify(uid: &str, recurring: bool, original_ms: i64) -> (String, Option<String>) {
    let series = series_key(uid);
    if recurring || series != uid {
        (format!("{series}/{}", original_ms / 1000), Some(series))
    } else {
        (uid.to_owned(), None)
    }
}

/// Kürzt die externe Kennung auf den Teil, der über die ganze Serie gleich bleibt:
/// - Geänderte Einzeltermine tragen bei EventKit teils `/RID=…` oder `<!ExceptionDate!>…` am Ende.
/// - „Dieser und alle folgenden“ legt bei Google eine neue Serie `<id>_R<Zeitpunkt>@google.com` an.
// ponytail: beides ist beobachtet, nicht dokumentiert. Ändert Google das Format, zerfällt eine geteilte
// Serie in zwei, es wird aber nichts falsch zusammengelegt. Bei Outlook-Serien greift es nicht.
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

/// Dienst, wie Hex ihn als App nennt, und seine Adresse.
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
        return None; // Einwahlnummern und Hilfeseiten
    }
    let fits = |domain: &str| host.strip_suffix(domain).is_some_and(|sub| sub.is_empty() || sub.ends_with('.'));
    SERVICES.iter().find(|(_, domain)| fits(domain)).map(|(name, _)| *name)
}

fn meeting_link(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || "<>\"'()[]".contains(c))
        .find(|word| service_of_link(word).is_some())
        .map(|word| word.trim_end_matches(['.', ',', ';']).replace("&amp;", "&"))
}

/// Ordnet eine Aufnahme ihrem Termin zu. Im Zweifel `Open`, denn eine falsche Zuordnung ist schlimmer als keine.
/// `events` sollte einen Tag vor und nach der Aufnahme abdecken.
pub fn assign<'a>(rec: &Recording, events: &'a [Event]) -> Assignment<'a> {
    /// So viel früher als geplant darf eine Aufnahme beginnen.
    const EARLY: i64 = 15 * MINUTE;
    let length = rec.duration_ms.filter(|d| *d > 0).unwrap_or(30 * MINUTE);
    let rec_title = words(rec.title);
    let app = rec.app.unwrap_or_default().to_lowercase();
    let app = SERVICES.iter().find(|(name, _)| app.contains(name)).map(|(name, _)| *name);

    struct Rated<'a> {
        event: &'a Event,
        /// Ein echtes Treffen, das zur Aufnahme passen kann. Alles andere ist höchstens ein Vorschlag.
        strong: bool,
        titled: bool,
        in_time: bool,
        /// Anteil der gemeinsamen an der gesamten Zeit von Aufnahme und Termin.
        fit: f64,
    }
    let rate = |event: &'a Event| {
        let planned = event.end_ms - event.start_ms;
        let shared = event.end_ms.min(rec.start_ms + length) - event.start_ms.max(rec.start_ms);
        if shared <= 0 {
            return None;
        }
        let title = words(&event.title);
        // Einzelne Wörter wie „Meeting“ oder „Call“ belegen nichts.
        let telling = title.contains(' ');
        let titled = telling && format!(" {rec_title} ").contains(&format!(" {title} "));
        let service = event.link.as_deref().and_then(service_of_link);
        let other_service = app.is_some() && service.is_some() && app != service;
        // Eingeladen, aber ohne mich: der Termin aus dem Kalender eines Kollegen.
        let not_mine = !event.attendees.is_empty() && my_reply(event).is_none();
        // Ohne Gäste und Link ist es meist ein Fokus-Block, außer die Aufnahme heißt genauso.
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

/// Termine, die überhaupt infrage kommen, jeder nur einmal, auch wenn er in mehreren Kalendern steht.
// ponytail: quadratisch, gedacht für die Termine weniger Tage.
fn distinct(events: &[Event]) -> Vec<&Event> {
    // Vollste Fassung zuerst: Meine Antwort zählt mehr als die Kopie im Kalender eines Kollegen.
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
    // Von Hand kopierte Termine haben eine eigene Kennung.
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

/// Nur Wörter, klein geschrieben und mit je einem Leerzeichen getrennt.
fn words(s: &str) -> String {
    let lower = s.to_lowercase();
    lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// `meety kalender [fragen]`: Stand und Termine von gestern bis in sieben Tagen, ohne Fenster.
/// Nur mit `fragen` erscheint der Dialog von macOS.
pub fn diagnose(ask: bool) {
    if ask {
        let (tx, rx) = std::sync::mpsc::channel();
        request_access(move |access| tx.send(access).unwrap_or_default());
        let _ = rx.recv();
    }
    println!("Kalenderzugriff: {:?}", access());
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

    /// Termin mit mir und einem Gast, Zeiten in Minuten.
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

    /// Sichere Zuordnung als `=a`, sonst die Vorschläge als `a b`.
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
            (46, 115, "=a"), // zu früh begonnen
            (85, 125, "=a"), // spät dazugekommen
            (62, 200, "=a"), // stark überzogen
            (70, 75, "=a"),  // nur ein Stück aufgenommen
            (30, 110, "a"),  // eine halbe Stunde früher, vermutlich etwas anderes
            (110, 160, "a"), // streift den Termin nur am Ende
            (40, 60, ""),    // endet, bevor er beginnt
            (120, 150, ""),  // beginnt danach
        ] {
            assert_eq!(result(&rec(start, end), &events), expected, "{start} bis {end}");
        }
        assert_eq!(result(&Recording { duration_ms: None, ..rec(58, 58) }, &events), "=a", "Dauer unbekannt");
    }

    #[test]
    fn adjacent_and_overlapping_events() {
        let row = [event("a", 0, 60), event("b", 60, 120)];
        assert_eq!(result(&rec(56, 115), &row), "=b", "vor dem Ende von a begonnen");
        assert_eq!(result(&rec(2, 80), &row), "=a", "a überzogen");
        assert_eq!(result(&rec(0, 120), &row), "a b", "beide in einer Aufnahme");
        assert_eq!(result(&rec(50, 70), &row), "a b");

        let same = [event("a", 0, 60), event("b", 0, 60)];
        assert_eq!(result(&rec(0, 60), &same), "a b");
        let titled = |title| Recording { title, ..rec(0, 60) };
        assert_eq!(result(&titled("Meet – TERMIN B"), &same), "=b", "der Titel entscheidet");
        assert_eq!(result(&titled("Termin Berta"), &same), "a b", "nur ganze Wörter zählen");
        let vague = same.map(|e| Event { title: if e.id == "a" { "Meeting" } else { "Planung" }.into(), ..e });
        assert_eq!(result(&rec(0, 60), &vague), "a b", "„Meeting“ ist kein Beleg");
        let far = [event("a", 0, 60), event("b", 50, 120)];
        assert_eq!(result(&titled("Termin b"), &far), "b a", "Titel und Zeit widersprechen sich");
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
        assert_eq!(result(&Recording { title: "Termin a", ..rec(0, 60) }, &own), "=a", "gleicher Titel");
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
        assert_eq!(result(&rec(0, 60), &[colleague.clone(), declined.clone()]), "", "meine Absage gilt");
        assert_eq!(result(&rec(0, 60), &[declined, mine.clone()]), "=a", "mit anderem Konto zugesagt");
        let canceled = Event { canceled: true, ..mine.clone() };
        assert_eq!(result(&rec(0, 60), &[mine.clone(), canceled]), "");

        let mut other = Event { id: "b".into(), ..mine.clone() };
        other.attendees[1].email = Some("andere@example.org".into());
        assert_eq!(result(&rec(0, 60), &[mine, other]), "a b", "gleicher Titel, andere Gäste");
    }

    #[test]
    fn identifiers_survive_changes_to_the_series() {
        let series = Some("0abc123@google.com".to_owned());
        let plain = identify("0abc123@google.com", true, 1_000_000);
        assert_eq!(plain, ("0abc123@google.com/1000".into(), series.clone()));
        assert_eq!(identify("0abc123@google.com/RID=505299600", true, 1_000_000), plain, "verschoben");
        assert_eq!(identify("0abc123@google.com<!ExceptionDate!>20161205", true, 1_000_000), plain);
        for split in ["0abc123_R20261015T080000@google.com", "0abc123_R20261015@google.com/RID=5"] {
            assert_eq!(identify(split, true, 1_000_000).1, series, "dieser und alle folgenden");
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
    fn reading_the_status_works_without_a_dialog() {
        access();
    }
}
