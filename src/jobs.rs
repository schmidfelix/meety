//! Background work: the writer for everything the user changes, and the AI that summarizes meetings
//! one after another.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use rune::TextEdit;
use rusqlite::Connection;

use crate::ai::Choice;
use crate::db::{self, Result};
use crate::gate::{self, About, Checked};
use crate::trouble::Outlasting;
use crate::{ai, filing, folder, language, live, moment, summary, trash};

/// How long quitting waits for the writer: two attempts at a database that is locked for its full time limit.
pub const PATIENCE: Duration = Duration::from_secs(12);

/// How often the `Store` catches up on erasing text that is gone, if nobody asks. Rarely, as that writes the whole
/// file anew.
const TIDY: Duration = Duration::from_secs(60);
/// The same after several errors in a row.
const TIDY_AT_LEAST: Duration = Duration::from_secs(60 * 60);

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// Runs jobs from the interface in order on a connection of its own. Loading runs here as well, so
/// it never reads a state from before the last save.
#[derive(Clone)]
pub struct Store {
    jobs: Sender<Job>,
    tidy: Sender<()>,
}

impl Store {
    pub fn start(mut conn: Connection) -> Self {
        let ((jobs, rx), (tidy, asked)) = (channel::<Job>(), channel());
        let dir = conn.path().and_then(|p| Path::new(p).parent()).map(Path::to_owned);
        std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                job(&mut conn);
            }
        });
        // Apart from the jobs, as loading does not have to wait for it. Changes do, which `busy_timeout` sees to.
        // Quitting does not either: SQLite drops what is half done, and it is caught up on after the next start.
        std::thread::spawn(move || match dir.ok_or("no file".into()).and_then(|dir| db::open(&dir)) {
            Ok(conn) => erase(&conn, &asked),
            Err(e) => eprintln!("Cannot erase what is deleted: {e}"),
        });
        Store { jobs, tidy }
    }

    pub fn run(&self, job: impl FnOnce(&mut Connection) + Send + 'static) {
        let _ = self.jobs.send(Box::new(job));
    }

    /// Erases from the file what the jobs up to now have deleted for good.
    pub fn tidy(&self) {
        let tidy = self.tidy.clone();
        self.run(move |_| _ = tidy.send(()));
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

fn erase(conn: &Connection, asked: &Receiver<()>) {
    let mut pause = TIDY;
    while asked.recv_timeout(pause) != Err(RecvTimeoutError::Disconnected) {
        asked.try_iter().for_each(drop);
        pause = match trash::tidy(conn) {
            Ok(()) => TIDY,
            Err(e) => {
                eprintln!("Cannot erase what was deleted yet: {e}");
                // Each attempt can write as much as the whole file.
                (2 * pause).min(TIDY_AT_LEAST)
            }
        };
    }
}

/// A running request, shared between the AI and the interface.
#[derive(Clone, Default)]
pub struct Run {
    pub cancel: Arc<AtomicBool>,
    /// The user is writing in this meeting right now; their text then stays in front.
    pub touched: Arc<AtomicBool>,
}

/// A summary the user asks for.
pub struct Wanted {
    pub id: String,
    /// Although AI is off for the meeting; the user was asked.
    pub confirmed: bool,
}

#[allow(clippy::large_enum_variant)] // Sent one at a time, never collected.
pub enum Progress {
    Started(Run),
    /// The text so far.
    Text(TextEdit),
    /// Saved, even if it is an error.
    Done,
    /// Why no summary gets through, once that is worth telling; `None`: it is over.
    Trouble(Option<ai::Outage>),
}

/// This many errors in a row suggest the individual meeting is not the cause (no network, limit).
const FAILURES: u32 = 2;
/// Also how long a meeting waits for another attempt after an error.
const REST: Duration = Duration::from_secs(15 * 60);
const POLL: Duration = Duration::from_secs(3);

/// Summarizes whatever is due, one after another; requests from `wanted` first. Returns once nobody
/// can send requests anymore.
/// `ready`: the AI is there and lets the user in.
pub fn summarize_with(
    conn: &mut Connection,
    wanted: &Receiver<Wanted>,
    ask: impl Fn(&Checked, &AtomicBool, &mut dyn FnMut(ai::Event)) -> std::result::Result<String, String>,
    notify: impl Fn(&str, Progress),
    ready: impl Fn() -> bool,
) {
    let mut trouble: Option<Outlasting> = None;
    let (mut failures, mut rest_until, mut wait) = (0, Instant::now(), Duration::ZERO);
    let (mut requests, mut last) = (VecDeque::new(), None);
    // Not in the database: a new start is a good time to try again.
    let mut failed: Vec<(String, Instant)> = Vec::new();
    let mut choice = Choice::of(conn).unwrap_or_default();
    loop {
        // What failed with one AI says nothing about another.
        if let Some(now) = Choice::of(conn).ok().filter(|now| !now.is_same(&choice)) {
            choice = now;
            failed.clear();
            (failures, rest_until, last) = (0, Instant::now(), None);
            if trouble.take().is_some() {
                notify("", Progress::Trouble(None));
            }
        }
        let next = requests.pop_front().map_or_else(|| wanted.recv_timeout(wait), Ok);
        let id = match next {
            Ok(wanted) => Some(wanted),
            Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) if Instant::now() < rest_until => None,
            Err(RecvTimeoutError::Timeout) => {
                drop(crate::hex::IMPORTING.lock());
                // Whatever left it undone, for example a refusal: never the same one again without a pause.
                let next = next_due(conn, &failed).filter(|id| last.as_ref() != Some(id));
                next.map(|id| Wanted { id, confirmed: false })
            }
        };
        wait = if id.is_some() { Duration::ZERO } else { POLL };
        last = id.as_ref().map(|w| w.id.clone());
        let Some(Wanted { id, confirmed }) = id else {
            let now = Instant::now();
            let Some(lasting) = trouble.as_mut() else { continue };
            if !lasting.may_look(now) {
                continue;
            }
            let waiting = db::all_pending(conn).unwrap_or_default();
            if lasting.is_solved(&ready) {
                failed.clear();
                rest_until = now;
            } else if waiting.is_empty() {
                trouble = None;
                notify("", Progress::Trouble(None));
            } else if !lasting.told && lasting.is_due(now) {
                lasting.told = true;
                notify(&waiting[0].0, Progress::Trouble(Some(lasting.outage)));
            }
            continue;
        };
        let known = failed.iter().position(|(f, _)| *f == id).map(|at| failed.remove(at)).is_some();
        let done = generate(conn, &id, confirmed, &ask, &notify);
        if !matches!(done, Ok(true)) {
            failed.push((id.clone(), Instant::now()));
        }
        match done {
            Ok(true) => {
                failures = 0;
                if trouble.take().is_some() {
                    // What failed because of it need not wait any longer.
                    failed.clear();
                    notify(&id, Progress::Trouble(None));
                }
            }
            // Deleted in the meantime: nobody needs the result anymore, and nothing is wrong.
            _ if db::title(conn, &id).is_ok_and(|t| t.is_none()) => {}
            // The same meeting over and over says nothing about the others.
            Ok(false) => {
                failures += u32::from(!known);
                let error = db::summary(conn, &id).ok().and_then(|s| s.error);
                if let Some(outage) = error.and_then(|e| ai::outage(&e)) {
                    let now = Instant::now();
                    let mut lasting = Outlasting::go_on(trouble.take(), outage, now, &ready);
                    if lasting.is_due(now) {
                        lasting.told = true;
                        notify(&id, Progress::Trouble(Some(outage)));
                    }
                    trouble = Some(lasting);
                }
            }
            // Without the database there is no record that an attempt was made. So pause.
            Err(e) => {
                eprintln!("Summary {id}: {e}");
                failures = FAILURES;
            }
        }
        // Asked for again before this run had begun: that is done now.
        requests.extend(wanted.try_iter());
        // Unless only this one may be answered.
        requests.retain(|r| r.id != id || r.confirmed && !confirmed);
        rest_until = Instant::now() + if failures >= FAILURES { REST } else { Duration::ZERO };
        notify(&id, Progress::Done);
    }
}

#[cfg(test)]
pub fn summarize(
    conn: &mut Connection,
    wanted: &Receiver<Wanted>,
    ask: impl Fn(&Checked, &AtomicBool, &mut dyn FnMut(ai::Event)) -> std::result::Result<String, String>,
    notify: impl Fn(&str, Progress),
) {
    summarize_with(conn, wanted, ask, notify, || false);
}

/// The newest meeting without a failed attempt, else the one whose attempt is the longest ago, so that none holds up
/// the others.
fn next_due(conn: &Connection, failed: &[(String, Instant)]) -> Option<String> {
    let tried = |id: &String| failed.iter().find(|(f, _)| f == id).map(|(_, at)| *at);
    let pending = db::all_pending(conn).unwrap_or_default().into_iter().map(|(id, _)| id);
    pending.filter(|id| tried(id).is_none_or(|at| at.elapsed() >= REST)).min_by_key(tried)
}

/// `false`: the AI did not deliver; the reason is in the database.
fn generate(
    conn: &mut Connection,
    id: &str,
    confirmed: bool,
    ask: &impl Fn(&Checked, &AtomicBool, &mut dyn FnMut(ai::Event)) -> std::result::Result<String, String>,
    notify: &impl Fn(&str, Progress),
) -> Result<bool> {
    // Before the transcript, so that no passage removed from here on is missed.
    let removed = db::removed(conn, id)?;
    let transcript = db::transcript(conn, id)?;
    let meeting = db::meetings(conn)?.into_iter().find(|m| m.id == id).ok_or("This meeting no longer exists.")?;
    db::begin_summary(conn, id, transcript.version)?;
    let run = Run::default();
    notify(id, Progress::Started(run.clone()));

    let seqs: Vec<i64> = transcript.lines.iter().map(|l| l.seq).collect();
    let written = live::notes(conn, id)?;
    let (written, prep) = written.map(|n| (n.html, n.prep.unwrap_or_default())).unwrap_or_default();
    let notes = moment::own_words(&summary::markdown(&written));
    let wish = db::asked(conn, id)?;
    let before = db::summary(conn, id)?.html.unwrap_or_default();
    let current = summary::load(&before);
    let was_in = language::of(summary::plain(&before).lines());
    let rest = db::rest(conn, id)?;
    let gone = |t: &summary::Task| rest.as_ref().is_some_and(|r| summary::rests_on_removed(&current, t.range.start, r));
    // One from before a passage was removed can repeat it without a reference. `carry_ticks` still finds the same words.
    let stale = trash::leftovers(conn, id)?.is_some_and(|l| l.summary.is_some());
    let done_tasks = summary::tasks(&current).into_iter().filter(|t| t.done && !stale && !gone(t));
    let done_tasks: Vec<_> = done_tasks.map(|t| t.text).collect();
    let document = |text: &str, done| {
        let markdown = ai::split_summary(text).markdown;
        let mut lines = match meeting.from_notes {
            true => ai::arranged(markdown, &notes, done),
            false => ai::lines(markdown, &notes, seqs.len(), done),
        };
        // Between languages, only the AI can tell which tasks were ticked; never more than there were. In the same
        // one, or if there is too little text to say, `carry_ticks` goes by the words.
        let is_in = || language::of(lines.iter().map(|l| l.text.as_str()));
        let translated = wish.is_some() && was_in.is_some() && is_in().is_some_and(|l| Some(l) != was_in);
        let mut ticks = if translated { done_tasks.len() } else { 0 };
        for line in lines.iter_mut().filter(|l| !l.own && l.text.trim_start().starts_with("- [x]")) {
            match ticks.checked_sub(1) {
                Some(left) => ticks = left,
                None => line.text = line.text.replacen("- [x]", "- [ ]", 1),
            }
        }
        summary::document(&lines, transcript.version, &seqs)
    };
    let mut so_far = String::new();
    let mut shown = Instant::now();
    let (context, template) = folder::for_ai(conn, meeting.folder)?;
    let own = template.or(db::setting(conn, ai::Prompt::Summary.key())?);
    let own_notes = db::setting(conn, ai::Prompt::Notes.key())?;
    let about = ai::about(db::setting(conn, ai::ABOUT)?.as_deref());
    let mut system = vec![(ai::Prompt::Summary, own.as_deref())];
    let mut input = prompt(&meeting, &transcript.lines);
    let numbered = ai::numbered(&notes, &summary::markdown(&prep), meeting.from_notes);
    if meeting.from_notes && numbered.is_empty() {
        db::fail_summary(conn, id, ai::NO_NOTES)?;
        return Ok(true);
    }
    if !numbered.is_empty() {
        system.push((ai::Prompt::Notes, own_notes.as_deref()));
        input += &ai::block("notes", numbered.trim_end());
    }
    let system = if meeting.from_notes { ai::from_notes(own.as_deref()) } else { ai::system(&system) };
    let mut system = about + &context + &system;
    if !done_tasks.is_empty() {
        system += include_str!("../prompts/done.rules.md");
        input += &ai::block("done", &done_tasks.join("\n"));
    }
    let marked = moment::for_ai(&written, meeting.started_at_ms, &transcript.lines);
    if !marked.is_empty() && !meeting.from_notes {
        system += include_str!("../prompts/marked.rules.md");
        input += &marked;
    }
    // Last, as a template and details in another language otherwise win over the rules now and then.
    let words = if meeting.from_notes { notes.lines().collect() } else { said(&transcript.lines) };
    if let Some(code) = language::of(words.into_iter()) {
        input += &format!("Language: {code}. Title and notes are in this language, whatever the template is in.\n");
    }
    if let Some(wish) = &wish {
        system += include_str!("../prompts/wish.rules.md");
        input += &ai::block("wish", wish);
    }
    let request = ai::Request { system: &system, input: &input, model: "sonnet", effort: "low", mcp: None };
    let about = About { meetings: &[id.to_owned()], folder: meeting.folder, others: None, confirmed };
    let answer = gate::ask(ask, conn, &about, request, &run.cancel, &mut |event| {
        let ai::Event::Delta(delta) = event else { return };
        so_far += &delta;
        // Smooth enough to read along without laying out the text again for every fragment.
        if shown.elapsed() > Duration::from_millis(60) {
            shown = Instant::now();
            notify(id, Progress::Text(document(&so_far, false).0));
        }
    });
    match answer {
        // The AI has read passages that were removed meanwhile, so its text must not be kept.
        Ok(_) if db::removed(conn, id)?.iter().any(|r| !removed.contains(r)) => {
            if db::summary(conn, id)?.worthwhile {
                generate(conn, id, confirmed, ask, notify)
            } else {
                Ok(true)
            }
        }
        Ok(text) => {
            let ai::Summary { title, keywords, refused, .. } = ai::split_summary(&text);
            let wish = wish.as_ref().map(|w| w.to_owned() + &refused.map(|r| format!("\n{r}")).unwrap_or_default());
            let (edit, from_ai) = document(&text, true);
            let html = summary::to_html(&edit, &from_ai);
            let touched = run.touched.load(Ordering::SeqCst);
            let behind = db::finish_summary(conn, id, &html, title, keywords, touched, wish.as_deref())?;
            // The interface may not have noticed.
            run.touched.store(behind, Ordering::SeqCst);
            live::notes_used(conn, id, &written)?;
            Ok(true)
        }
        // The one chosen now gets it instead. Only the user can say so again if they were asked about this meeting: that
        // was about the other one.
        Err(e) if e == gate::SWITCHED && !confirmed => generate(conn, id, confirmed, ask, notify),
        Err(e) if gate::is_refusal(&e) => {
            db::drop_summary(conn, id)?;
            Ok(true)
        }
        Err(e) => {
            db::fail_summary(conn, id, &e)?;
            // Cancelling on purpose is no sign of an outage.
            Ok(e == ai::CANCELLED)
        }
    }
}

fn said(lines: &[db::Segment]) -> Vec<&str> {
    lines.iter().map(|l| l.text.as_str()).collect()
}

/// Transcript lines as the AI gets them: "[mm:ss] Speaker: Text".
pub fn spoken(lines: &[db::Segment]) -> Vec<String> {
    let line = |l: &db::Segment| {
        let s = l.start_ms.max(0) / 1000;
        format!("[{:02}:{:02}] {}: {}", s / 60, s % 60, l.speaker, l.text.replace(['\n', '\r'], " "))
    };
    lines.iter().map(line).collect()
}

/// What the calendar says about a meeting: its title and the guests, a line each as far as there is anything.
pub fn planned(m: &db::Meeting) -> String {
    let clean = |s: &str| s.replace(['\n', '\r', '<'], " ");
    let planned = m.planned.as_ref().map_or(String::new(), |p| format!("Calendar title: {}\n", clean(p)));
    // Invitations are written by others: names only, and neither too many nor too long.
    let names: Vec<String> =
        m.attendees.iter().take(30).map(|n| clean(&filing::guest_for_ai(n)).chars().take(90).collect()).collect();
    let invited = if names.is_empty() { String::new() } else { format!("Invited: {}\n", names.join(", ")) };
    planned + &invited
}

fn prompt(m: &db::Meeting, lines: &[db::Segment]) -> String {
    let transcript = ai::numbered_transcript(spoken(lines).iter().map(String::as_str));
    let transcript = if m.from_notes { String::new() } else { ai::block("transcript", &transcript) };
    format!("{}Date: {}\n{transcript}", planned(m), m.day)
}

/// The real call.
pub fn ask_ai(
    request: &Checked,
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
    ai::run(request, &request.to, cancel, on_event)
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
        let ask = |request: &Checked, _: &AtomicBool, on_event: &mut dyn FnMut(ai::Event)| {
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

    /// Here a trigger brings it back every time.
    #[test]
    fn what_stays_undone_does_not_go_around_in_circles() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("circles")).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER again AFTER UPDATE OF html ON summaries WHEN new.html IS NOT NULL BEGIN
                 UPDATE meetings SET transcript_version = transcript_version + 1; END",
        )
        .unwrap();
        let (tx, wanted) = channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(tx);
        });
        let rounds = std::cell::Cell::new(0);
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            rounds.set(rounds.get() + 1);
            Ok("TITLE: A\n\n- B".into())
        };
        summarize(&mut conn, &wanted, ask, |_, _| {});
        assert!(db::next_pending(&conn).unwrap().is_some());
        assert_eq!(rounds.get(), 1);
    }

    /// The summary's lines, those in the user's own words with "* " in front.
    const LANGUAGE: &str = "Language: de. Title and notes are in this language, whatever the template is in.\n";

    fn marked(conn: &Connection, id: &str) -> Vec<String> {
        let html = db::summary(conn, id).unwrap().html.unwrap();
        let (edit, ai) = (summary::load(&html), summary::ai_lines(&html));
        let line = |p: rune::ParagraphInfo| {
            let own = if summary::is_ai(&edit, p.range.start, &ai) { "" } else { "* " };
            format!("{own}{}", edit.text[p.range].replace('\u{2060}', ""))
        };
        edit.paragraphs().into_iter().map(line).collect()
    }

    #[test]
    fn notes_keep_their_wording_and_can_change_later() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("anreichern")).unwrap();
        let notes = "<h3>Preis</h3><ul><li>#1: 2**3 k!!</li><li>-5 % ok?</li></ul><p>Anna fragen</p>";
        live::save_notes(&conn, "m1", notes).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        let answer = "TITLE: Rabatt\nSEARCH: x\n\n### {{N1}}\n- **{{N2}}**\n  - Nachlass steht ⟦1⟧\n- Anna fragen";
        let asked = RefCell::new(String::new());
        let ask = |request: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            assert!(request.system.contains(ai::Prompt::Notes.template().trim()));
            asked.replace(request.input.to_owned());
            Ok(answer.to_owned())
        };
        assert!(generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap());
        let want =
            "<notes>\n{{N1}} Heading: Preis\n{{N2}} #1: 2**3 k!!\n{{N3}} -5 % ok?\n{{N4}} Anna fragen\n</notes>\n";
        assert!(asked.borrow().ends_with(&(want.to_owned() + LANGUAGE)), "{}", asked.borrow());
        // Forgotten notes follow at the end; repeated by the AI word for word, a note is still the user's.
        let lines = ["* Preis", "* #1: 2**3 k!!", "Nachlass steht", "* Anna fragen", "* -5 % ok?", "* Anna fragen"];
        assert_eq!(marked(&conn, "m1"), lines);
        assert!(!db::summary(&conn, "m1").unwrap().edited);
        assert!(!live::notes(&conn, "m1").unwrap().unwrap().changed);

        live::save_notes(&conn, "m1", "<p>Neu</p>").unwrap();
        assert!(live::notes(&conn, "m1").unwrap().unwrap().changed);
        assert!(generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap());
        assert_eq!(marked(&conn, "m1")[0], "* Neu");
        assert!(!marked(&conn, "m1").contains(&"* Preis".into()));
        let after = live::notes(&conn, "m1").unwrap().unwrap();
        assert_eq!((after.html.as_str(), after.original.as_deref()), ("<p>Neu</p>", Some(notes)));
    }

    #[test]
    fn marked_moments_are_no_notes_but_point_at_the_transcript() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("marken")).unwrap();
        let mark = "<p><span data-pill=\"m9001\">\u{2060}</span>Marked at 0:09</p>";
        live::save_notes(&conn, "m1", mark).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        for notes in [mark.to_owned(), format!("<p>Beet</p>{mark}")] {
            live::save_notes(&conn, "m1", &notes).unwrap();
            let own = notes.contains("Beet");
            let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                assert!(r.system.contains("## Marked moments"));
                assert!(r.input.ends_with(&format!("<marked>\n0:09: lines 1-1\n</marked>\n{LANGUAGE}")), "{}", r.input);
                assert_eq!(r.input.contains("<notes>\n{{N1}} Beet\n</notes>"), own, "{}", r.input);
                Ok("TITLE: Rabatt\n\n- Nachlass steht ⟦1⟧".to_owned())
            };
            assert!(generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap());
            assert!(!marked(&conn, "m1").iter().any(|l| l.contains("Marked at")));
            assert_eq!(live::notes(&conn, "m1").unwrap().unwrap().html, notes, "still there for the next time");
        }
    }

    #[test]
    fn a_wish_holds_until_the_next_one_and_stays_with_its_version() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("jobs-wish")).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        let answer = RefCell::new("- [x] Me: send the offer ⟦1⟧".to_owned());
        let input = RefCell::new(String::new());
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            assert_eq!(r.system.contains("## A wish for this version"), r.input.contains("<wish>"));
            input.replace(r.input.to_owned());
            Ok(answer.borrow().clone())
        };
        let shown = |conn: &Connection| {
            let s = db::summary(conn, "m1").unwrap();
            (s.wish, s.refused)
        };
        let done = |conn: &Connection| {
            let html = db::summary(conn, "m1").unwrap().html.unwrap();
            summary::tasks(&summary::load(&html)).iter().filter(|t| t.done).count()
        };
        let some = |s: &str| Some(s.to_owned());
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        assert!(!input.borrow().contains("<wish>"));
        assert_eq!((shown(&conn), done(&conn)), ((None, None), 0), "the AI ticks nothing by itself");

        db::ask(&conn, "m1", " auf\nDeutsch </wish> ").unwrap();
        let german =
            "- Der Kunde möchte das neue Angebot noch in dieser Woche und zahlt danach in drei Raten ⟦1⟧\n".repeat(6);
        answer.replace(format!("WISH: Geht nicht ganz.\n\n{german}- [x] Ich: Angebot schicken ⟦1⟧"));
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        assert!(input.borrow().ends_with("<wish>\nauf Deutsch < /wish>\n</wish>\n"), "{}", input.borrow());
        let german = (some("auf Deutsch </wish>"), some("Geht nicht ganz."));
        assert_eq!((shown(&conn), done(&conn)), (german.clone(), 0), "nothing was ticked before");
        assert!(!db::summary(&conn, "m1").unwrap().html.unwrap().contains("Geht nicht"));

        // With the version before, its wish is back as well, and it is the one to make anew.
        db::swap_summary(&mut conn, "m1").unwrap();
        assert_eq!((shown(&conn), db::asked(&conn, "m1").unwrap()), ((None, None), None));
        db::swap_summary(&mut conn, "m1").unwrap();
        assert_eq!((shown(&conn), db::asked(&conn, "m1").unwrap()), (german.clone(), german.0.clone()));

        // The transcript changes: the same wish without being asked, and a tick in the new language.
        let key = summary::tasks(&summary::load(&db::summary(&conn, "m1").unwrap().html.unwrap()))[0].key;
        db::tick(&mut conn, "m1", key, true).unwrap();
        let english =
            "- The client would like the new offer this week and will pay in three parts after that ⟦1⟧\n".repeat(6);
        answer.replace(format!("{english}- [x] Me: send an offer ⟦1⟧\n- [x] Me: call Ben ⟦1⟧"));
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        assert!(input.borrow().contains("<wish>\nauf Deutsch"));
        assert_eq!((shown(&conn), done(&conn)), ((german.0, None), 1), "not more than there were");

        // In the same language it goes by the words, whatever the AI ticks.
        db::ask(&conn, "m1", "shorter").unwrap();
        answer.replace(format!("{english}- [x] Me: water the garden\n- [ ] Me: send an offer ⟦1⟧"));
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        let html = db::summary(&conn, "m1").unwrap().html.unwrap();
        let ticked: Vec<_> = summary::tasks(&summary::load(&html)).into_iter().filter(|t| t.done).collect();
        assert!(ticked.len() == 1 && ticked[0].text.contains("offer"), "{}", summary::markdown(&html));

        // A new version without a wish is one like before.
        db::ask(&conn, "m1", "").unwrap();
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        assert!(!input.borrow().contains("<wish>"));
        assert_eq!(shown(&conn), (None, None));
    }

    #[test]
    fn a_wish_outlasts_a_failure_but_not_a_cancellation() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("jobs-wish-end")).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        let answer = RefCell::new(Ok(String::new()));
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| answer.borrow().clone();
        let mut run = |wish: Option<&str>, result: std::result::Result<&str, &str>| {
            if let Some(wish) = wish {
                db::ask(&conn, "m1", wish).unwrap();
            }
            *answer.borrow_mut() = result.map(str::to_owned).map_err(str::to_owned);
            generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
            (db::summary(&conn, "m1").unwrap().wish, db::asked(&conn, "m1").unwrap())
        };
        let some = |s: &str| Some(s.to_owned());
        // Nothing to go back to: no wish.
        assert_eq!(run(None, Ok("- Text ⟦1⟧")), (None, None));
        assert_eq!(run(Some("shorter"), Err(ai::CANCELLED)), (None, None));
        // Limit, network, anything that is not the user: the next attempt is the same, and works.
        for error in ["No connection to Claude.", "You've hit your session limit", "Broken"] {
            assert_eq!(run(Some("shorter"), Err(error)), (None, some("shorter")), "{error}");
        }
        assert_eq!(run(None, Ok("WISH: Not all of it.\n\n- Text ⟦1⟧")), (some("shorter"), some("shorter")));
        // Back to the wish of the version on the page, without what the AI said about it.
        for error in [ai::CANCELLED, gate::OFF] {
            assert_eq!(run(Some("in German"), Err(error)), (some("shorter"), some("shorter")), "{error}");
            assert_eq!(run(Some(""), Err(error)), (some("shorter"), some("shorter")), "{error}");
        }
    }

    #[test]
    fn a_wish_on_its_way_outlasts_a_look_at_the_other_version() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("jobs-wish-swap")).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        let input = RefCell::new(String::new());
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            input.replace(r.input.to_owned());
            Ok("- Text ⟦1⟧".to_owned())
        };
        for _ in 0..2 {
            generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        }
        db::save_summary(&mut conn, "m1", "<p>Mine</p>").unwrap();
        db::finish_summary(&mut conn, "m1", "<p>Other</p>", None, "", false, None).unwrap();
        db::ask(&conn, "m1", "in German").unwrap();
        db::swap_summary(&mut conn, "m1").unwrap();
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        assert!(input.borrow().contains("in German"), "the wish is gone without a word");
        // Neither does the wish of another version get into a run that is to have none.
        db::swap_summary(&mut conn, "m1").unwrap();
        db::ask(&conn, "m1", "").unwrap();
        while db::summary(&conn, "m1").unwrap().wish.is_none() {
            db::swap_summary(&mut conn, "m1").unwrap();
        }
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        assert!(!input.borrow().contains("<wish>"));
    }

    #[test]
    fn ticks_survive_a_new_version() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("jobs-done")).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        let answer = RefCell::new("- [ ] Me: send the offer by Friday ⟦1⟧\n- [ ] Anna: pictures ⟦1⟧".to_owned());
        let asked = RefCell::new((String::new(), String::new()));
        let during = RefCell::new(None::<Box<dyn FnOnce()>>);
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            asked.replace((r.system.to_owned(), r.input.to_owned()));
            if let Some(f) = during.take() {
                f();
            }
            Ok(answer.borrow().clone())
        };
        let list = |conn: &Connection| {
            let html = db::summary(conn, "m1").unwrap().html.unwrap();
            summary::tasks(&summary::load(&html))
        };
        let done = |conn: &Connection| list(conn).into_iter().map(|t| t.done).collect::<Vec<_>>();
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        assert!(!asked.borrow().0.contains("already done") && !asked.borrow().1.contains("<done>"));
        let (offer, pictures) = (list(&conn)[0].key, list(&conn)[1].key);
        db::tick(&mut conn, "m1", offer, true).unwrap();
        assert!(!db::summary(&conn, "m1").unwrap().edited, "a tick is no text to protect");

        // Another one is ticked while the AI writes, and it words the first one differently.
        answer.replace("- [ ] Anna: pictures ⟦1⟧\n- [ ] Me: send offer by Friday ⟦1⟧\n- [ ] Me: call Ben ⟦1⟧".into());
        let path = conn.path().unwrap().to_owned();
        during.replace(Some(Box::new(move || {
            let mut other = db::open(std::path::Path::new(&path).parent().unwrap()).unwrap();
            db::tick(&mut other, "m1", pictures, true).unwrap();
        })));
        generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
        assert!(asked.borrow().0.contains("already done"));
        assert!(
            asked.borrow().1.ends_with(&format!("<done>\nMe: send the offer by Friday\n</done>\n{LANGUAGE}")),
            "{}",
            asked.borrow().1
        );
        assert_eq!(done(&conn), [true, true, false]);
        // What was ticked last holds in the other version, too.
        db::tick(&mut conn, "m1", pictures, false).unwrap();
        db::swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(done(&conn), [true, false]);
        db::tick(&mut conn, "m1", offer, false).unwrap();

        // Text of the user is protected as before, and a tick does not lift that.
        let html = db::summary(&conn, "m1").unwrap().html.unwrap().replace("pictures", "photos");
        db::save_summary(&mut conn, "m1", &html).unwrap();
        db::tick(&mut conn, "m1", offer, true).unwrap();
        assert!(db::summary(&conn, "m1").unwrap().edited);
        assert!(db::tick(&mut conn, "m1", pictures, true).is_err(), "its line reads differently now");
    }

    #[test]
    fn the_folder_has_its_say() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("jobs-folder")).unwrap();
        let id = filing::create_folder(&conn, "Shop").unwrap();
        filing::set_field(&conn, id, filing::Field::Context, Some("It is spelled Kiesel")).unwrap();
        filing::set_field(&conn, id, filing::Field::Template, Some("Only decisions")).unwrap();
        db::set_setting(&conn, ai::Prompt::Summary.key(), Some("My general one")).unwrap();
        for (i, own) in [(1, true), (2, false)] {
            let meeting = format!("m{i}");
            db::save(&mut conn, &db::tests::meeting(&meeting, i)).unwrap();
            if own {
                filing::place(&mut conn, std::slice::from_ref(&meeting), Some(id), filing::Scope::Single).unwrap();
            }
            let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                assert_eq!(r.system.contains("It is spelled Kiesel") && r.system.contains("Only decisions"), own);
                assert_eq!(r.system.contains("My general one"), !own);
                Ok("- x".to_owned())
            };
            generate(&mut conn, &meeting, false, &ask, &|_, _| {}).unwrap();
        }
    }

    /// Asks the real AI, so it costs one call: `cargo test -- --ignored --nocapture live_notes`
    #[test]
    #[ignore]
    fn live_notes() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("live-notizen")).unwrap();
        let talk = [
            "system|Hallo, schön, dass es klappt. Heute geht es um den neuen Webshop der Gärtnerei.",
            "microphone|Genau. Unser Angebot liegt bei 48.000 Euro, darin ist die Schulung enthalten.",
            "system|Das ist mehr als gedacht. Unser Budget für dieses Jahr sind 42.000 Euro.",
            "microphone|Wir könnten die Schulung ins nächste Jahr schieben, dann kommen wir auf 43.500 Euro.",
            "system|Gut, so machen wir das. Schulung im Januar, der Rest noch dieses Jahr.",
            "microphone|Dann schicke ich das geänderte Angebot bis Freitag.",
            "system|Der Start soll am 15. März sein, nicht am 1. März, weil vorher noch die Inventur läuft.",
            "microphone|Der 15. März passt. Wer liefert die Produktbilder?",
            "system|Die Bilder macht Frau Winkler, sie braucht dafür noch unsere Vorgaben zur Größe.",
            "microphone|Die Vorgaben bekommt sie morgen von mir.",
            "system|Noch etwas: Unser alter Server fällt ständig aus. Können Sie den Shop auch betreiben?",
            "microphone|Ja, das kostet 90 Euro im Monat. Ich nehme es als Option ins Angebot auf.",
        ];
        let segments = (0..).zip(talk).map(|(i, line)| {
            let (source, text) = line.split_once('|').unwrap();
            let source = if source == "system" { "system" } else { "microphone" };
            db::NewSegment { source, speaker: None, start_ms: i * 9000, end_ms: i * 9000 + 8000, text: text.into() }
        });
        let meeting = db::NewMeeting { segments: segments.collect(), ..db::tests::meeting("m1", 1) };
        // Written before the meeting: the first came up, the others did not.
        let prep = "<p>Wer liefert die Bilder?</p><p>Newsletter-Anbindung vorschlagen</p>\
                    <p>Vertrag bis Montag an Anwalt schicken</p>";
        let notes = "<h3>Geld</h3><ul><li>max 42k!!</li><li>schulung -&gt; später</li></ul>\
                     <p>Start 1. März</p><p>winkler bilder</p><p>#1 Hund heißt Bruno</p>";
        live::save_notes(&conn, "event-e1", prep).unwrap();
        live::save_notes(&conn, "m1", notes).unwrap();
        live::adopt_draft(&conn, "event-e1", "m1").unwrap();
        db::save(&mut conn, &meeting).unwrap();
        assert!(generate(&mut conn, "m1", false, &ask_ai, &|_, _| {}).unwrap());
        let lines = marked(&conn, "m1");
        println!("{}\n{}", db::meetings(&conn).unwrap()[0].title, lines.join("\n"));
        let own = ["Geld", "max 42k!!", "schulung -> später", "Start 1. März", "winkler bilder", "#1 Hund heißt Bruno"];
        let open = ["Newsletter-Anbindung vorschlagen", "Vertrag bis Montag an Anwalt schicken"];
        for note in own.iter().chain(&open).chain(&["Wer liefert die Bilder?"]) {
            assert_eq!(lines.iter().filter(|l| **l == format!("* {note}")).count(), 1, "{note}");
        }
        assert_eq!(lines.iter().filter(|l| l.starts_with("* ")).count(), 9, "nothing else counts as the user's");
        let apart = lines.iter().position(|l| l.contains("Nicht besprochen")).expect("a section of its own");
        for note in open {
            assert!(lines[apart..].contains(&format!("* {note}")), "{note}");
        }
        let ai = lines.iter().filter(|l| !l.starts_with("* ")).cloned().collect::<String>().to_lowercase();
        assert!(!ai.contains("newsletter") && !ai.contains("anwalt"), "nobody said that");
    }

    /// Asks the real AI, so it costs one call: `cargo test -- --ignored --nocapture live_marked`. Another one than Claude
    /// is asked with `MEETY_LIVE_AI='{"which":"endpoint","endpoint":{"address":"http://127.0.0.1:8080/v1","model":"x"}}'`.
    #[test]
    #[ignore]
    fn live_marked() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("live-marken")).unwrap();
        db::set_setting(&conn, ai::Choice::KEY, std::env::var("MEETY_LIVE_AI").ok().as_deref()).unwrap();
        // Ten seconds each. The first mark is on a side issue, the second one on small talk.
        let talk = [
            "system|Guten Morgen. Heute geht es um den neuen Webshop der Gärtnerei.",
            "microphone|Genau. Unser Angebot liegt bei 48.000 Euro, darin ist die Schulung enthalten.",
            "system|Unser Budget für dieses Jahr sind 42.000 Euro.",
            "microphone|Wir könnten die Schulung ins nächste Jahr schieben, dann sind es 41.500 Euro.",
            "system|Gut, so machen wir das. Die Schulung kommt im Januar.",
            "microphone|Dann schicke ich das geänderte Angebot bis Freitag.",
            "system|Der Start soll am 15. März sein, weil vorher noch die Inventur läuft.",
            "microphone|Der 15. März passt uns gut.",
            "system|Ach, und wenn Sie kommen: Der Hof vorne ist gesperrt, da wird gebaut.",
            "microphone|Wo können wir dann parken?",
            "system|Hinten am Tor 3, da ist auch der Aufzug.",
            "microphone|Gut zu wissen.",
            "system|Die Produktbilder macht Frau Winkler. Sie braucht noch die Vorgaben zur Größe.",
            "microphone|Die bekommt sie morgen von mir.",
            "system|Und der alte Server fällt ständig aus. Können Sie den Shop auch betreiben?",
            "microphone|Ja, das kostet 90 Euro im Monat. Ich nehme es als Option ins Angebot auf.",
            "system|Prima. Bei uns regnet es übrigens schon den ganzen Tag.",
            "microphone|Hier auch, richtiges Novemberwetter.",
            "system|Na ja, die Pflanzen freuen sich.",
            "microphone|Das stimmt.",
            "system|So ein Regen tut auch mal gut.",
            "microphone|Ja, wirklich.",
            "system|Morgen soll es besser werden.",
            "microphone|Hoffen wir es.",
        ];
        let segments = (0..).zip(talk).map(|(i, line)| {
            let (source, text) = line.split_once('|').unwrap();
            let start_ms = i * 10_000;
            db::NewSegment { source, speaker: None, start_ms, end_ms: start_ms + 9000, text: text.into() }
        });
        db::save(&mut conn, &db::NewMeeting { segments: segments.collect(), ..db::tests::meeting("m1", 1) }).unwrap();
        let mark = |s: i64| format!("<p><span data-pill=\"m{}\">\u{2060}</span>Marked at x</p>", s * 1000 + 1);
        live::save_notes(&conn, "m1", &(mark(113) + &mark(238)).replace("at x", "at 1:00")).unwrap();
        assert!(generate(&mut conn, "m1", false, &ask_ai, &|_, _| {}).unwrap());
        let text = marked(&conn, "m1").join("\n");
        println!("{}\n{text}", db::meetings(&conn).unwrap()[0].title);
        assert!(text.contains("Tor 3"));
        assert!(!["Regen", "Wetter", "arkiert", "Mark"].iter().any(|w| text.contains(w)));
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
        db::set_setting(&conn, ai::ABOUT, std::env::var("MEETY_LIVE_ABOUT").ok().as_deref()).unwrap();
        let ask = |request: &Checked, cancel: &AtomicBool, on_event: &mut dyn FnMut(ai::Event)| {
            println!("{}\n", request.input.lines().take(5).collect::<Vec<_>>().join("\n"));
            ask_ai(request, cancel, on_event)
        };
        let done = generate(&mut conn, &id, false, &ask, &|_, _| {}).unwrap();
        let summary = db::summary(&conn, &id).unwrap();
        println!("{}\n{}", db::meetings(&conn).unwrap()[0].title, summary::markdown(&summary.html.unwrap_or_default()));
        assert!(done, "{:?}", summary.error);
    }

    /// Deleted while the AI is writing: nothing comes back, and the next ones do not have to wait.
    #[test]
    fn a_late_summary_does_not_bring_a_meeting_back() {
        for late in [Ok("TITLE: Late\n\n- Late".to_owned()), Err("Late".to_owned())] {
            let dir = crate::hex::tests::temp_dir("late-summary");
            let mut conn = db::open(&dir).unwrap();
            for i in 1..=4 {
                db::save(&mut conn, &db::tests::meeting(&format!("m{i}"), i)).unwrap();
            }
            let (tx, wanted) = channel();
            // Ends the loop after the last one, or when it pauses instead of going on.
            let end = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
            let late_end = end.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(10));
                late_end.lock().unwrap().take();
            });
            let asked = RefCell::new(0);
            let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                *asked.borrow_mut() += 1;
                let mut other = db::open(&dir).unwrap();
                let id = db::meetings(&other).unwrap()[0].id.clone();
                crate::trash::delete(&mut other, &[id], 1).unwrap();
                if *asked.borrow() == 4 {
                    end.lock().unwrap().take();
                }
                late.clone()
            };
            summarize(&mut conn, &wanted, ask, |_, _| {});
            assert_eq!((asked.take(), db::meetings(&conn).unwrap().len()), (4, 0), "{late:?}");
            for table in ["summaries", "versions", "notes", "search", "suggestions"] {
                let sql = format!("SELECT count(*) FROM {table}");
                assert_eq!(conn.query_row(&sql, [], |r| r.get::<_, i64>(0)).unwrap(), 0, "{table}");
            }
        }
    }

    /// Erasing takes long, here because of a reader. Jobs do not wait for that, and nothing they write is lost.
    #[test]
    fn jobs_run_while_deleted_text_is_erased() {
        let dir = crate::hex::tests::temp_dir("erase-aside");
        let mut conn = db::open(&dir).unwrap();
        for i in 1..=2 {
            db::save(&mut conn, &db::tests::meeting(&format!("m{i}"), i)).unwrap();
        }
        trash::delete(&mut conn, &["m1".into()], 1).unwrap();
        let store = Store::start(db::open(&dir).unwrap());
        let reader = db::open_read_only(&dir).unwrap();
        reader.execute_batch("BEGIN; SELECT count(*) FROM segments;").unwrap();
        store.run(|conn| trash::purge(conn, None).unwrap());
        store.tidy();
        store.flush();
        let file = |c: &Connection| db::setting(c, "file").unwrap().unwrap();
        let start = Instant::now();
        store.run(|conn| _ = db::meetings(conn).unwrap());
        store.flush();
        assert!(start.elapsed() < Duration::from_secs(2), "loading does not wait");
        assert_ne!(file(&conn), "tidy");
        store.run(|conn| crate::live::save_notes(conn, "m2", "<p>Kept</p>").unwrap());
        reader.execute_batch("COMMIT").unwrap();
        store.flush();
        assert_eq!(crate::live::notes(&conn, "m2").unwrap().unwrap().html, "<p>Kept</p>");
        for _ in 0..500 {
            if file(&conn) == "tidy" {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("erased as soon as nobody is reading anymore");
    }

    #[test]
    fn repeated_failures_pause_the_queue() {
        let (mut conn, asked) = run("stoerung", Err("No connection to Claude.".into()));
        assert_eq!(asked.len(), 2, "then a pause instead of further calls");
        assert_eq!(db::summary(&conn, "m3").unwrap().error.as_deref(), Some("No connection to Claude."));
        let ids = |all: Vec<(String, bool)>| all.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(ids(db::all_pending(&conn).unwrap()), ["m3", "m2", "m1"], "none is given up");
        // As after a new start, now with network.
        let (tx, wanted) = channel();
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Ok("TITLE: X\n\n- Da".into());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(tx);
        });
        summarize(&mut conn, &wanted, ask, |_, _| {});
        assert!(db::meetings(&conn).unwrap().iter().all(|m| m.title == "X"));
    }

    #[test]
    fn a_failed_meeting_waits_and_lets_the_others_go_first() {
        let (conn, _) = run("vortritt", Err("No connection to Claude.".into()));
        let ago = |id: &str, minutes: u64| (id.to_owned(), Instant::now() - Duration::from_secs(minutes * 60));
        let next = |failed: &[(String, Instant)]| next_due(&conn, failed);
        assert_eq!(next(&[]).as_deref(), Some("m3"));
        assert_eq!(next(&[ago("m3", 20), ago("m2", 1)]).as_deref(), Some("m1"));
        assert_eq!(next(&[ago("m3", 20), ago("m2", 30), ago("m1", 1)]).as_deref(), Some("m2"));
        assert_eq!(next(&[ago("m3", 1), ago("m2", 1), ago("m1", 1)]), None);
        gate::set_meeting(&conn, "m3", true).unwrap();
        assert_eq!(next(&[ago("m2", 1), ago("m1", 1)]), None, "not without AI, also when catching up");
    }

    #[test]
    fn a_meeting_that_always_fails_does_not_stop_the_queue() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("dauerfehler")).unwrap();
        for i in 1..=4 {
            db::save(&mut conn, &db::tests::meeting(&format!("m{i}"), i)).unwrap();
        }
        let (tx, wanted) = channel();
        for _ in 0..3 {
            tx.send(Wanted { id: "m4".into(), confirmed: false }).unwrap();
        }
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(tx);
        });
        let count = RefCell::new(0);
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            *count.borrow_mut() += 1;
            if *count.borrow() == 1 { Err("API Error".into()) } else { Ok("TITLE: X\n\n- Da".into()) }
        };
        summarize(&mut conn, &wanted, ask, |_, _| {});
        assert_eq!(db::all_pending(&conn).unwrap(), [("m4".into(), true)]);
        assert_eq!(count.take(), 4, "and it is not asked about again right away");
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
        db::finish_summary(&mut conn, "m1", "<p>AI</p>", None, "", false, None).unwrap();
        meeting.segments[0].text += "New.";
        db::save(&mut conn, &meeting).unwrap();
        let (tx, wanted) = channel();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(tx);
        });
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Ok("TITLE: X\n\n- Newer".into());
        summarize(&mut conn, &wanted, ask, |_, _| {});
        assert!(html(&conn).contains("Newer"));
        db::swap_summary(&mut conn, "m1").unwrap();
        db::swap_summary(&mut conn, "m1").unwrap();
        assert!(html(&conn).contains("MINE"));
    }

    #[test]
    fn a_passage_removed_during_a_run_is_not_summarized() {
        let dir = crate::hex::tests::temp_dir("removed-during");
        let mut conn = db::open(&dir).unwrap();
        let mut meeting = db::tests::meeting("m1", 1);
        let secret =
            db::NewSegment { start_ms: 9000, end_ms: 9900, text: "Geheim".into(), ..meeting.segments[0].clone() };
        meeting.segments.push(secret);
        db::save(&mut conn, &meeting).unwrap();
        let ask = |request: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            if !request.input.contains("Geheim") {
                return Ok("TITLE: X\n\n- Ohne ⟦1⟧".into());
            }
            crate::trash::remove_lines(&mut db::open(&dir).unwrap(), "m1", 1, &[1], 1).unwrap();
            Ok("TITLE: Geheim\n\n- Geheim ⟦2⟧".into())
        };
        assert!(generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap());
        assert!(html(&conn).contains("Ohne") && !html(&conn).contains("Geheim"));
        assert_eq!(db::meetings(&conn).unwrap()[0].title, "X");
    }

    /// Saved while the AI works, without the interface knowing of the run.
    #[test]
    fn text_saved_during_a_run_stays_in_front() {
        let dir = crate::hex::tests::temp_dir("during");
        let mut conn = db::open(&dir).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
        let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            db::save_summary(&mut db::open(&dir).unwrap(), "m1", "<p>MINE</p>").unwrap();
            Ok("TITLE: X\n\n- AI".into())
        };
        let told = RefCell::new(None);
        let notify = |_: &str, p: Progress| {
            if let Progress::Started(run) = p {
                *told.borrow_mut() = Some(run);
            }
        };
        assert!(generate(&mut conn, "m1", false, &ask, &notify).unwrap());
        assert!(html(&conn).contains("MINE"));
        assert!(told.take().unwrap().touched.load(Ordering::SeqCst), "and the interface learns of it");
    }

    /// Every quarter of an hour, for a day, with a new start in between.
    #[test]
    fn catching_up_without_end_is_only_for_outages() {
        let attempts = |error: &str, name: &str| {
            let dir = crate::hex::tests::temp_dir(name);
            let mut conn = db::open(&dir).unwrap();
            db::save(&mut conn, &db::tests::meeting("m1", 1)).unwrap();
            let ask = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Err(error.to_owned());
            let mut calls = 0;
            while calls < 96 && !db::all_pending(&conn).unwrap().is_empty() {
                generate(&mut conn, "m1", false, &ask, &|_, _| {}).unwrap();
                calls += 1;
                conn = db::open(&dir).unwrap();
            }
            (calls, conn)
        };
        for (i, error) in [
            "Claude stopped responding. Please try again.",
            "Claude quit unexpectedly.",
            "Claude reported an error. (API Error: 400)",
        ]
        .iter()
        .enumerate()
        {
            let (calls, conn) = attempts(error, &format!("attempts-{i}"));
            assert_eq!(calls, 3, "{error}");
            let summary = db::summary(&conn, "m1").unwrap();
            assert!(!summary.pending && summary.error.is_some(), "shown with a button to try again");
            db::begin_summary(&conn, "m1", 1).unwrap();
            db::fail_summary(&conn, "m1", "No connection to Claude.").unwrap();
            assert!(db::summary(&conn, "m1").unwrap().pending, "the user tried again, without network");
        }
        assert_eq!(attempts("No connection to Claude. Check your internet connection.", "attempts-offline").0, 96);
    }
}
