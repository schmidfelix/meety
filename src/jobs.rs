//! Background work: the writer for everything the user changes, and the AI that summarizes meetings
//! one after another.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use rune::TextEdit;
use rusqlite::Connection;

use crate::db::{self, Result};
use crate::{ai, filing, summary};

/// How long quitting waits for the writer: two attempts at a database that is locked for its full time limit.
pub const PATIENCE: Duration = Duration::from_secs(12);

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// Runs jobs from the interface in order on a connection of its own. Loading runs here as well, so
/// it never reads a state from before the last save.
#[derive(Clone)]
pub struct Store(Sender<Job>);

impl Store {
    pub fn start(mut conn: Connection) -> Self {
        let (tx, rx) = channel::<Job>();
        std::thread::spawn(move || rx.into_iter().for_each(|job| job(&mut conn)));
        Store(tx)
    }

    pub fn run(&self, job: impl FnOnce(&mut Connection) + Send + 'static) {
        let _ = self.0.send(Box::new(job));
    }

    #[cfg(test)]
    pub fn flush(&self) {
        let (tx, rx) = channel();
        self.run(move |_| {
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(PATIENCE);
    }
}

/// A running request, shared between the AI and the interface.
#[derive(Clone, Default)]
pub struct Run {
    pub cancel: Arc<AtomicBool>,
    /// The user is writing in this meeting right now; their text then stays in front.
    pub touched: Arc<AtomicBool>,
}

#[allow(clippy::large_enum_variant)] // Sent one at a time, never collected.
pub enum Progress {
    Started(Run),
    /// The text so far.
    Text(TextEdit),
    /// Saved, even if it is an error.
    Done,
}

/// This many errors in a row suggest the individual meeting is not the cause (no network, limit).
const FAILURES: u32 = 2;
const REST: Duration = Duration::from_secs(60 * 60);
const POLL: Duration = Duration::from_secs(3);

/// Summarizes whatever is due, one after another; requests from `wanted` first. Returns once nobody
/// can send requests anymore.
pub fn summarize(
    conn: &mut Connection,
    wanted: &Receiver<String>,
    ask: impl Fn(&ai::Request, &AtomicBool, &mut dyn FnMut(ai::Event)) -> std::result::Result<String, String>,
    notify: impl Fn(&str, Progress),
) {
    let (mut failures, mut rest_until, mut wait) = (0, Instant::now(), Duration::ZERO);
    let mut requests = VecDeque::new();
    loop {
        let next = requests.pop_front().map_or_else(|| wanted.recv_timeout(wait), Ok);
        let id = match next {
            Ok(id) => Some(id),
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) if Instant::now() < rest_until => None,
            Err(RecvTimeoutError::Timeout) => {
                drop(crate::hex::IMPORTING.lock());
                db::next_pending(conn).ok().flatten()
            }
        };
        wait = if id.is_some() { Duration::ZERO } else { POLL };
        let Some(id) = id else { continue };
        match generate(conn, &id, &ask, &notify) {
            Ok(ok) => failures = if ok { 0 } else { failures + 1 },
            // Without the database there is no record that an attempt was made. So pause.
            Err(e) => {
                eprintln!("Summary {id}: {e}");
                failures = FAILURES;
            }
        }
        // Asked for again before this run had begun: that is done now.
        requests.extend(wanted.try_iter());
        requests.retain(|r| *r != id);
        rest_until = Instant::now() + if failures >= FAILURES { REST } else { Duration::ZERO };
        notify(&id, Progress::Done);
    }
}

/// `false`: the AI did not deliver; the reason is in the database.
fn generate(
    conn: &mut Connection,
    id: &str,
    ask: &impl Fn(&ai::Request, &AtomicBool, &mut dyn FnMut(ai::Event)) -> std::result::Result<String, String>,
    notify: &impl Fn(&str, Progress),
) -> Result<bool> {
    let transcript = db::transcript(conn, id)?;
    let meeting = db::meetings(conn)?.into_iter().find(|m| m.id == id).ok_or("This meeting no longer exists.")?;
    db::begin_summary(conn, id, transcript.version)?;
    let run = Run::default();
    notify(id, Progress::Started(run.clone()));

    let seqs: Vec<i64> = transcript.lines.iter().map(|l| l.seq).collect();
    let document = |text: &str, done| {
        let lines = ai::lines(ai::split_summary(text).markdown, "", seqs.len(), done);
        summary::document(&lines, transcript.version, &seqs)
    };
    let mut so_far = String::new();
    let mut shown = Instant::now();
    let own = db::setting(conn, ai::Prompt::Summary.key())?;
    let request = ai::Request {
        system: &ai::system(&[(ai::Prompt::Summary, own.as_deref())]),
        input: &prompt(&meeting, &transcript.lines),
        model: "sonnet",
        effort: "low",
        mcp: None,
    };
    let answer = ask(&request, &run.cancel, &mut |event| {
        let ai::Event::Delta(delta) = event else { return };
        so_far += &delta;
        // Smooth enough to read along without laying out the text again for every fragment.
        if shown.elapsed() > Duration::from_millis(60) {
            shown = Instant::now();
            notify(id, Progress::Text(document(&so_far, false).0));
        }
    });
    match answer {
        Ok(text) => {
            let ai::Summary { title, keywords, .. } = ai::split_summary(&text);
            let (edit, from_ai) = document(&text, true);
            let html = summary::to_html(&edit, &from_ai);
            let behind = db::finish_summary(conn, id, &html, title, keywords, run.touched.load(Ordering::SeqCst))?;
            // The interface may not have noticed.
            run.touched.store(behind, Ordering::SeqCst);
            Ok(true)
        }
        Err(e) => {
            db::fail_summary(conn, id, &e)?;
            // Cancelling on purpose is no sign of an outage.
            Ok(e == ai::CANCELLED)
        }
    }
}

/// Transcript lines as the AI gets them: "[mm:ss] Speaker: Text".
pub fn spoken(lines: &[db::Segment]) -> Vec<String> {
    let line = |l: &db::Segment| {
        let s = l.start_ms.max(0) / 1000;
        format!("[{:02}:{:02}] {}: {}", s / 60, s % 60, l.speaker, l.text.replace(['\n', '\r'], " "))
    };
    lines.iter().map(line).collect()
}

fn prompt(m: &db::Meeting, lines: &[db::Segment]) -> String {
    let clean = |s: &str| s.replace(['\n', '\r', '<'], " ");
    let transcript = ai::numbered_transcript(spoken(lines).iter().map(String::as_str));
    let planned = m.planned.as_ref().map_or(String::new(), |p| format!("Calendar title: {}\n", clean(p)));
    // Invitations are written by others: names only, and neither too many nor too long.
    let names: Vec<String> =
        m.attendees.iter().take(30).map(|n| clean(&filing::guest_for_ai(n)).chars().take(90).collect()).collect();
    let invited = if names.is_empty() { String::new() } else { format!("Invited: {}\n", names.join(", ")) };
    format!("{planned}{invited}Date: {}\n{}", clean(&m.day), ai::block("transcript", &transcript))
}

/// The real call.
pub fn ask_claude(
    request: &ai::Request,
    cancel: &AtomicBool,
    on_event: &mut dyn FnMut(ai::Event),
) -> std::result::Result<String, String> {
    // For screenshots and manual tests without AI: streams the content of a file. If it starts with
    // "ERROR", the rest is the error message.
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("MEETY_TEST_ANSWER") {
        let answer = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        if request.mcp.is_some() {
            on_event(ai::Event::Tool("mcp__meety__search_meetings".into()));
            std::thread::sleep(Duration::from_millis(500));
        }
        for word in answer.split_inclusive(' ') {
            if cancel.load(Ordering::Relaxed) {
                return Err(ai::CANCELLED.into());
            }
            std::thread::sleep(Duration::from_millis(8));
            if !answer.starts_with("ERROR") {
                on_event(ai::Event::Delta(word.into()));
            }
        }
        return answer.strip_prefix("ERROR").map_or(Ok(answer.clone()), |e| Err(e.trim().into()));
    }
    ai::run(request, cancel, on_event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Runs the loop briefly over three meetings and returns the input of every call.
    fn run(name: &str, answer: std::result::Result<String, String>) -> (Connection, Vec<String>) {
        let mut conn = db::open(&crate::hex::tests::temp_dir(name)).unwrap();
        for i in 1..=3 {
            db::save(&mut conn, &db::tests::meeting(&format!("m{i}"), i)).unwrap();
        }
        let (tx, wanted) = channel();
        // Plenty of time for unwanted further calls, then the loop ends.
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(tx);
        });
        let asked = RefCell::new(Vec::new());
        let ask = |request: &ai::Request, _: &AtomicBool, on_event: &mut dyn FnMut(ai::Event)| {
            asked.borrow_mut().push(request.input.to_owned());
            on_event(ai::Event::Delta("TITLE: Bera".into()));
            answer.clone()
        };
        summarize(&mut conn, &wanted, ask, |_, _| {});
        (conn, asked.take())
    }

    #[test]
    fn summarizes_one_after_the_other() {
        let answer = "TITLE: Beratung\nSEARCH: Rabatt, Angebot\n\n### Preis\n- Nachlass steht ⟦1⟧";
        let (conn, asked) = run("reihe", Ok(answer.into()));
        assert_eq!(asked.len(), 3);
        assert!(asked[0].contains("<transcript>\n1 [00:00] Others: Der Preisnachlass"), "{}", asked[0]);
        for m in db::meetings(&conn).unwrap() {
            assert_eq!(m.title, "Beratung");
            let html = db::summary(&conn, &m.id).unwrap().html.unwrap();
            let edit = summary::load(&html);
            let (_, id) = summary::sources_at(&edit, edit.text.find("steht").unwrap()).remove(0);
            let source = summary::Source::parse(&id).unwrap();
            assert_eq!((source.version, source.seqs), (1, vec![0]));
        }
        assert_eq!(db::next_pending(&conn).unwrap(), None);
    }

    /// Asks the real AI, so it costs one call. Summarizes the made-up meeting in `MEETY_LIVE_HEX`, a folder
    /// like the one of Hex: `MEETY_LIVE_HEX=/tmp/x cargo test -- --ignored --nocapture live_summary`
    #[test]
    #[ignore]
    fn live_summary() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("live")).unwrap();
        crate::hex::scan(std::path::Path::new(&std::env::var_os("MEETY_LIVE_HEX").unwrap()), &mut conn);
        let id = db::next_pending(&conn).unwrap().unwrap();
        let guests = std::env::var("MEETY_LIVE_GUESTS").unwrap_or_default().replace(", ", "\n");
        conn.execute("UPDATE meetings SET attendees = nullif(?1, '')", [guests]).unwrap();
        let ask = |request: &ai::Request, cancel: &AtomicBool, on_event: &mut dyn FnMut(ai::Event)| {
            println!("{}\n", request.input.lines().take(5).collect::<Vec<_>>().join("\n"));
            ask_claude(request, cancel, on_event)
        };
        let done = generate(&mut conn, &id, &ask, &|_, _| {}).unwrap();
        let summary = db::summary(&conn, &id).unwrap();
        println!("{}\n{}", db::meetings(&conn).unwrap()[0].title, summary::markdown(&summary.html.unwrap_or_default()));
        assert!(done, "{:?}", summary.error);
    }

    #[test]
    fn repeated_failures_pause_the_queue() {
        let (conn, asked) = run("stoerung", Err("Kein Netz".into()));
        assert_eq!(asked.len(), 2, "then a pause instead of further calls");
        assert_eq!(db::summary(&conn, "m3").unwrap().error.as_deref(), Some("Kein Netz"));
        assert_eq!(db::next_pending(&conn).unwrap().as_deref(), Some("m1"), "the third stays queued");
    }

    fn html(conn: &Connection) -> String {
        db::summary(conn, "m1").unwrap().html.unwrap()
    }

    /// The transcript changes after a summary was edited and written again on request.
    #[test]
    fn the_users_version_survives_a_run_by_itself() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("survives")).unwrap();
        let mut meeting = db::tests::meeting("m1", 1);
        db::save(&mut conn, &meeting).unwrap();
        db::save_summary(&mut conn, "m1", "<p>MINE</p>").unwrap();
        db::begin_summary(&conn, "m1", 1).unwrap();
        db::finish_summary(&mut conn, "m1", "<p>AI</p>", None, "", false).unwrap();
        meeting.segments[0].text += "New.";
        db::save(&mut conn, &meeting).unwrap();
        let (tx, wanted) = channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(tx);
        });
        let ask = |_: &ai::Request, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Ok("TITLE: X\n\n- Newer".into());
        summarize(&mut conn, &wanted, ask, |_, _| {});
        assert!(html(&conn).contains("Newer"));
        db::swap_summary(&mut conn, "m1").unwrap();
        db::swap_summary(&mut conn, "m1").unwrap();
        assert!(html(&conn).contains("MINE"));
    }

    /// Saved while the AI works, without the interface knowing of the run.
    #[test]
    fn text_saved_during_a_run_stays_in_front() {
        let dir = crate::hex::tests::temp_dir("during");
        let mut conn = db::open(&dir).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        let ask = |_: &ai::Request, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            db::save_summary(&mut db::open(&dir).unwrap(), "m1", "<p>MINE</p>").unwrap();
            Ok("TITLE: X\n\n- AI".into())
        };
        let told = RefCell::new(None);
        let notify = |_: &str, p: Progress| {
            if let Progress::Started(run) = p {
                *told.borrow_mut() = Some(run);
            }
        };
        assert!(generate(&mut conn, "m1", &ask, &notify).unwrap());
        assert!(html(&conn).contains("MINE"));
        assert!(told.take().unwrap().touched.load(Ordering::SeqCst), "and the interface learns of it");
    }
}
