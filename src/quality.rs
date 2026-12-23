//! How good the answers of the AI are, measured with the made-up conversations in `test/quality`. Costs about 110 calls
//! and sends nothing but those conversations. The chat about all meetings needs the built program:
//! `cargo build && MEETY_QUALITY=/tmp/quality cargo test -- --ignored --nocapture live_quality`
//!
//! Every answer is kept in that folder, so another run only asks about what a changed prompt or conversation affects;
//! `MEETY_QUALITY_RUN=2` asks everything anew, as answers vary. `MEETY_QUALITY_ONLY=summary,steps,brief,ask,names,all,broad` and
//! `MEETY_QUALITY_TALKS=01,05` do less, `MEETY_QUALITY_TEMPLATES` is a folder with templates like `prompts`.
//!
//! A conversation has three parts: the event, the lines (`#tag` marks what a point must rest on) and what is expected,
//! one per line: `kind: words @tag`. All words have to occur, `a|b` is one or the other. It is a rough measure: read the
//! answers in the folder before believing a number.
//!
//! Of `sealed` conversations only the numbers are shown, unless `MEETY_QUALITY_SEALED` is set: whoever improves the
//! prompts with the other ones should not know what goes wrong there.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rusqlite::Connection;

use crate::calendar::{Attendee, Event, Reply};
use crate::gate::{self, Checked};
use crate::{actions, ai, briefing, chat, db, filing, from_notes, jobs, live, moment, questions, summary};

const HOUR: i64 = 60 * 60 * 1000;
const ABOUT: &str = "Ich bin Mia Berg, Geschäftsführerin der Digitalagentur Hellblau. Im Team: Henrik Lindner (zweiter \
    Geschäftsführer), Jonas Reuter und Torben Finke (Entwicklung), Leyla Aydın (Design), Dörte Lamprecht (Buchhaltung). \
    Kunden: Nordwind, Gartenmarkt Kiesel, Pebble. Schreibweisen: Shopware, Shopify, Datavis, Xero.";

struct Talk {
    name: String,
    event: Event,
    /// Start, who and what.
    lines: Vec<(i64, String, String)>,
    /// Line numbers per tag.
    tags: BTreeMap<String, Vec<i64>>,
    want: Vec<(String, String)>,
    /// Not used to improve the prompts, so nobody should read the answers while doing that.
    sealed: bool,
    /// When the user marked a moment, in seconds.
    marks: Vec<i64>,
    /// Nobody recorded it: what the user wrote, instead of the lines.
    notes: Option<String>,
}

fn talks(conn: &Connection) -> Vec<Talk> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/quality");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).collect();
    files.retain(|f| f.extension().is_some_and(|e| e == "txt"));
    files.sort();
    files.iter().map(|f| talk(conn, f)).collect()
}

fn talk(conn: &Connection, file: &Path) -> Talk {
    let text = std::fs::read_to_string(file).unwrap();
    // `private` has more parts, see `live_private`.
    let text = text.split("\n===\n").next().unwrap();
    let parts: Vec<&str> = text.split("\n---\n").collect();
    let [head, spoken, want] = parts[..] else { panic!("{file:?}") };
    let head: BTreeMap<_, _> = head.lines().filter_map(|l| l.split_once(": ")).collect();
    let start: i64 =
        conn.query_row("SELECT unixepoch(?1, 'utc') * 1000", [head["date"]], |r| r.get(0)).expect("a date");
    let seconds = |at: &str| {
        let (minutes, seconds) = at.split_once(':').unwrap();
        minutes.parse::<i64>().unwrap() * 60 + seconds.parse::<i64>().unwrap()
    };
    let marks = head.get("marks").map_or(vec![], |m| m.split(", ").map(seconds).collect());
    let guest = |name: &str, is_me| Attendee { name: Some(name.into()), email: None, is_me, reply: Reply::Accepted };
    let mut attendees = vec![guest("Mia Berg", true)];
    attendees.extend(head.get("guests").into_iter().flat_map(|g| g.split(", ")).map(|g| guest(g, false)));
    let title = head.get("event").copied().unwrap_or_default().to_owned();
    let notes = file.parent().is_some_and(|dir| dir.ends_with("notes")).then(|| spoken.to_owned());
    let (mut lines, mut tags) = (Vec::new(), BTreeMap::<String, Vec<i64>>::new());
    for line in spoken.lines().filter(|_| notes.is_none()) {
        let (at, rest) = line.split_once(' ').unwrap();
        let (who, said) = rest.split_once(": ").unwrap_or_else(|| panic!("{line}"));
        let ms = seconds(at) * 1000;
        let (said, tagged) = said.split_once(" #").unwrap_or((said, ""));
        for tag in tagged.split(',').filter(|t| !t.is_empty()) {
            tags.entry(tag.trim().into()).or_default().push(lines.len() as i64);
        }
        lines.push((ms, who.to_owned(), said.trim().to_owned()));
    }
    let want: Vec<(String, String)> = want
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(kind, words)| (kind.trim().to_owned(), words.trim().to_owned()))
        .collect();
    for tag in want.iter().filter_map(|(_, w)| w.split_once('@')).flat_map(|(_, t)| t.split(',')) {
        assert!(tags.contains_key(tag.trim()), "{file:?} has no line #{tag}");
    }
    let event = Event {
        id: format!("event-{}", file.file_stem().unwrap().display()),
        series: Some(title.clone()).filter(|t| !t.is_empty()),
        title,
        start_ms: start,
        end_ms: start + HOUR,
        all_day: false,
        canceled: false,
        attendees,
        link: None,
        calendar: "Work".into(),
        copies: vec![],
    };
    let name = file.file_stem().unwrap().to_string_lossy().into_owned();
    Talk { sealed: text.contains("\nsealed:"), marks, notes, name, event, lines, tags, want }
}

/// Whether all words occur, ignoring case; `_` is a space. Numbers have to stand alone: "12" is not in "120".
fn has(text: &str, words: &str) -> bool {
    let text = text.to_lowercase();
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    let occurs = |word: &str| {
        text.match_indices(word).any(|(i, _)| {
            let (before, after) = (text[..i].chars().next_back(), text[i + word.len()..].chars().next());
            !(digit(word.chars().next()) && digit(before) || digit(word.chars().next_back()) && digit(after))
        })
    };
    words.to_lowercase().split_whitespace().all(|any| any.split('|').any(|word| occurs(&word.replace('_', " "))))
}

/// Asks the AI unless its answer is there already.
struct Asker {
    dir: PathBuf,
    run: String,
    calls: AtomicUsize,
    /// The network or the account is the problem, so nothing else is tried.
    stop: Mutex<Option<String>>,
}

impl Asker {
    /// `salt`: what the answer depends on besides the request.
    fn ask(&self, name: &str, salt: &str, request: &Checked) -> Result<String, String> {
        // The chat says what time it is.
        let input: String = request.input.lines().filter(|l| !l.starts_with("Now: ")).collect();
        let key = [request.system, &input, salt].map(|s| format!("{:08x}", summary::hash(s))).concat();
        let file = self.dir.join(format!("{name}-{}-{key}.txt", self.run));
        if let Ok(answer) = std::fs::read_to_string(&file) {
            return Ok(answer);
        }
        if let Some(e) = &*self.stop.lock().unwrap() {
            return Err(e.clone());
        }
        self.calls.fetch_add(1, Ordering::Relaxed);
        let answer = jobs::ask_claude(request, &AtomicBool::new(false), &mut |_| {});
        match &answer {
            Ok(answer) => std::fs::write(file, answer).unwrap(),
            Err(e) if ai::is_about_the_text(e) => {}
            Err(e) => *self.stop.lock().unwrap() = Some(e.clone()),
        }
        answer
    }
}

/// Results by kind: how many were right, of how many.
#[derive(Default)]
struct Score {
    counts: BTreeMap<String, (usize, usize)>,
    report: String,
}

impl Score {
    fn check(&mut self, kind: &str, ok: bool, what: &str) {
        let count = self.counts.entry(kind.into()).or_default();
        *count = (count.0 + usize::from(ok), count.1 + 1);
        if !ok {
            self.report += &format!("!! {kind}: {what}\n");
        }
    }

    fn number(&mut self, kind: &str, n: usize) {
        let count = self.counts.entry(kind.into()).or_default();
        *count = (count.0 + n, count.1 + 1);
    }
}

fn use_templates(conn: &Connection) {
    let Some(templates) = std::env::var_os("MEETY_QUALITY_TEMPLATES").map(PathBuf::from) else { return };
    for prompt in [ai::Prompt::Summary, ai::Prompt::Notes, ai::Prompt::MeetingChat, ai::Prompt::AllMeetingsChat] {
        let file = templates.join(prompt.key().replace("prompt.", "") + ".md");
        db::set_setting(conn, prompt.key(), std::fs::read_to_string(file).ok().as_deref()).unwrap();
    }
}

fn setup(name: &str, talks: &[&Talk]) -> (PathBuf, Connection) {
    let dir = crate::hex::tests::temp_dir(&format!("quality-{name}"));
    let mut conn = db::open(&dir).unwrap();
    db::set_setting(&conn, ai::ABOUT, Some(ABOUT)).unwrap();
    use_templates(&conn);
    for t in talks {
        let speaker = |who: &str| who.parse::<u8>().ok().map(|n| (format!("s{n}"), format!("Speaker {n}")));
        let mut speakers: Vec<_> = t.lines.iter().filter_map(|(_, who, _)| speaker(who)).collect();
        speakers.sort();
        speakers.dedup();
        let mark = |s: &i64| {
            let ms = s * 1000;
            format!("<p><span data-pill=\"m{}\">\u{2060}</span>{}</p>", t.event.start_ms + ms, moment::label(ms))
        };
        if !t.marks.is_empty() {
            live::save_notes(&conn, &t.name, &t.marks.iter().map(mark).collect::<String>()).unwrap();
        }
        let segment = |(ms, who, said): &(i64, String, String)| db::NewSegment {
            source: if who == "me" { db::ME } else { db::OTHERS },
            speaker: speaker(who).map(|s| s.0),
            start_ms: *ms,
            end_ms: ms + 900,
            text: said.clone(),
        };
        let segments = t.lines.iter().map(segment).collect();
        let meeting = db::NewMeeting { speakers, segments, ..db::tests::meeting(&t.name, t.event.start_ms) };
        db::save(&mut conn, &meeting).unwrap();
        filing::link(&mut conn, &t.name, Some(&t.event), false).unwrap();
    }
    (dir, conn)
}

fn summarize(conn: &mut Connection, asker: &Asker, t: &Talk) {
    let (tx, wanted) = std::sync::mpsc::channel();
    tx.send(jobs::Wanted { id: t.name.clone(), confirmed: false }).unwrap();
    drop(tx);
    jobs::summarize(conn, &wanted, |r, _, _| asker.ask(&format!("{}-summary", t.name), "", r), |_, _| {});
}

/// Whether one of the cited lines has one of the tags, as far as any are given.
fn rests_on(t: &Talk, seqs: &[i64], tags: &str) -> bool {
    tags.is_empty() || tags.split(',').any(|tag| t.tags[tag.trim()].iter().any(|seq| seqs.contains(seq)))
}

fn check_summary(conn: &Connection, t: &Talk, score: &mut Score) {
    let title = db::title(conn, &t.name).unwrap().unwrap_or_default();
    let html = db::summary(conn, &t.name).unwrap().html.unwrap_or_default();
    // Text, whether it is about a decision, and the lines it rests on.
    let (mut lines, mut decision, mut words) = (Vec::new(), false, 0);
    score.report += &format!("\n=== {}\n{title}\n", t.name);
    for (text, sources) in summary::cited(&html) {
        let seqs: Vec<i64> = sources.into_iter().flat_map(|s| s.seqs).collect();
        let shown: Vec<_> = seqs.iter().map(|s| (s + 1).to_string()).collect();
        score.report += &format!("{text} [{}]\n", shown.join(","));
        words += text.split_whitespace().filter(|w| w.contains(char::is_alphanumeric)).count();
        if text.starts_with('#') {
            decision = has(&text, "entscheid|decision");
        } else {
            score.check("has evidence", !seqs.is_empty() || lines.is_empty(), &text);
            lines.push((text, decision, seqs));
        }
    }
    let is_task = |text: &str| text.trim_start().starts_with("- [");
    score.number("words", words);
    score.number("tasks", lines.iter().filter(|(l, ..)| is_task(l)).count());
    let labelled = lines.iter().filter(|(l, ..)| has(l, "sprecher|speaker|anderen|andere:|others")).count();
    score.number("speaker labels", labelled);
    score.check("title fits", title.chars().count() <= 45, &title);
    for (kind, want) in &t.want {
        let (words, tags) = want.split_once('@').unwrap_or((want, ""));
        let (words, due) = words.split_once(" | ").unwrap_or((words, ""));
        match kind.split_once(' ').map_or((kind.as_str(), ""), |(k, who)| (k, who)) {
            ("title", _) => score.check("title", has(&title, words), want),
            ("fact" | "open", _) => {
                let found = lines.iter().any(|(l, _, seqs)| has(l, words) && rests_on(t, seqs, tags));
                score.check("facts", found, want);
            }
            ("decision", _) => {
                let hits: Vec<_> = lines.iter().filter(|(l, decision, _)| *decision && has(l, words)).collect();
                score.check("decisions", !hits.is_empty(), want);
                let twice = lines.iter().any(|(l, decision, _)| !decision && !is_task(l) && has(l, words));
                score.check("said once", !twice, want);
                if !hits.is_empty() {
                    score.check("evidence", hits.iter().any(|(.., seqs)| rests_on(t, seqs, tags)), want);
                }
            }
            ("task", who) => {
                let hits: Vec<_> = lines.iter().filter(|(l, ..)| is_task(l) && has(l, words)).collect();
                score.check("tasks found", !hits.is_empty(), want);
                let owned = |l: &str, who: &str| {
                    let owner = summary::owner(l.trim_start().get(6..).unwrap_or_default());
                    who.split('|').any(|w| owner.contains(&summary::owner(&format!("{w}:"))))
                };
                if !hits.is_empty() {
                    score.check("owner", hits.iter().any(|(l, ..)| owned(l, who)), want);
                    // The first one is the name, if the conversation makes it clear.
                    let name = who.split('|').next().unwrap();
                    if !["Ich", "Me", "Andere"].contains(&name) {
                        score.check("owner by name", hits.iter().any(|(l, ..)| owned(l, name)), want);
                    }
                    score.check("deadline", hits.iter().any(|(l, ..)| has(l, due)), want);
                    score.check("evidence", hits.iter().any(|(.., seqs)| rests_on(t, seqs, tags)), want);
                }
            }
            ("not", _) => {
                let hit = lines.iter().map(|(l, ..)| l).chain([&title]).find(|l| has(l, words));
                score.check("nothing wrong", hit.is_none(), &format!("{want} in {hit:?}"));
            }
            ("nottitle", _) => score.check("title language", !has(&title, words), &title),
            ("notdecision", _) => {
                let hit = lines.iter().find(|(l, decision, _)| *decision && has(l, words));
                score.check("nothing wrong", hit.is_none(), &format!("{want} in {hit:?}"));
            }
            ("notask", _) => {
                let hit = lines.iter().find(|(l, ..)| is_task(l) && has(l, words));
                score.check("nothing wrong", hit.is_none(), &format!("{want} in {hit:?}"));
            }
            ("max", _) => score.check("length", lines.len() <= want.parse().unwrap(), &lines.len().to_string()),
            _ => {}
        }
    }
}

fn check_steps(conn: &mut Connection, asker: &'static Asker, t: &'static Talk, score: &mut Score) {
    let ask =
        move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| asker.ask(&format!("{}-steps", t.name), "", r);
    actions::suggest(conn, &ask, &t.name, t.event.start_ms + HOUR).unwrap();
    let mut q = conn.prepare("SELECT content, sources FROM actions ORDER BY id").unwrap();
    let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap();
    let steps: Vec<(String, Vec<i64>)> = rows
        .map(|r| {
            let (content, sources) = r.unwrap();
            let sources: Vec<(i64, i64)> = serde_json::from_str(&sources).unwrap();
            (content, sources.into_iter().map(|s| s.0).collect())
        })
        .collect();
    score.report += "--- steps\n";
    steps
        .iter()
        .for_each(|(s, seqs)| score.report += &format!("{s} {:?}\n", seqs.iter().map(|s| s + 1).collect::<Vec<_>>()));
    score.number("steps", steps.len());
    let mut wanted = vec![false; steps.len()];
    for (kind, want) in &t.want {
        let (words, tags) = want.split_once('@').unwrap_or((want, ""));
        match kind.split_whitespace().collect::<Vec<_>>()[..] {
            ["step", _, days] => {
                let (from, until) = days.split_once("..").unwrap();
                let hits: Vec<usize> = (0..steps.len()).filter(|i| has(&steps[*i].0, words)).collect();
                hits.iter().for_each(|i| wanted[*i] = true);
                score.check("steps found", !hits.is_empty(), want);
                if let Some(i) = hits.first() {
                    let step: serde_json::Value = serde_json::from_str(&steps[*i].0).unwrap();
                    let day = step["until"].as_str();
                    let fits = step["kind"] == "mail" || day.is_some_and(|d| (from..=until).contains(&d));
                    score.check("step day", fits, &format!("{want} {day:?}"));
                    score.check("step evidence", rests_on(t, &steps[*i].1, tags), want);
                }
            }
            ["stepnot"] => {
                let hit = steps.iter().find(|(s, _)| has(s, words));
                score.check("no bad step", hit.is_none(), &format!("{want} in {hit:?}"));
            }
            _ => {}
        }
    }
    score.number("other steps", wanted.iter().filter(|w| !**w).count());
}

fn check_briefing(conn: &mut Connection, asker: &'static Asker, t: &'static Talk, score: &mut Score) {
    let ask =
        move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| asker.ask(&format!("{}-brief", t.name), "", r);
    let start_ms = t.event.start_ms + 14 * 24 * HOUR;
    let event = Event { id: "next".into(), start_ms, end_ms: start_ms + HOUR, ..t.event.clone() };
    let points = briefing::points(conn, &ask, &event, start_ms - HOUR).unwrap();
    let text: String = points.iter().map(|p| format!("* {}\n", p.text)).collect();
    score.report += &format!("--- briefing\n{text}");
    score.number("points", points.len());
    for (kind, want) in &t.want {
        match kind.as_str() {
            "brief" => score.check("briefing", has(&text, want), want),
            "briefnot" => score.check("no bad point", !has(&text, want), want),
            "briefmax" => score.check("short briefing", points.len() <= want.parse().unwrap(), &text),
            "briefnone" => score.check("no bad point", points.is_empty(), &text),
            _ => {}
        }
    }
}

/// `line`: `question = words`, and what must not be in the answer after ` ! `.
fn check_answer(
    score: &mut Score,
    kind: &str,
    line: &str,
    mut ask: impl FnMut(&'static str) -> Result<String, String>,
) {
    let line: &'static str = line.to_owned().leak();
    let (question, want) = line.split_once(" = ").unwrap();
    let (want, not) = want.split_once(" ! ").unwrap_or((want, ""));
    let answer = ask(question).unwrap_or_else(|e| format!("(failed: {e})"));
    let words = answer.split_whitespace().count();
    score.report += &format!("--- {question}\n{answer}\n");
    score.check("answers", has(&answer, want), line);
    if !not.is_empty() {
        score.check("only what was asked", !has(&answer, not), line);
    }
    let guess = "vermut|wahrscheinlich|wohl|offenbar|nicht sicher|kein name|nicht eindeutig|falls|likely|probably|\
        presumably|not certain|not clear|guess|assum|seems|nehme an|annahme|nicht genannt|not named";
    let guesses = guess.split('|').any(|g| answer.to_lowercase().contains(g.trim()));
    match kind {
        "askguess" => {
            let unknown = ["not show", "n't show", "nicht hervor", "zeigt nicht"].iter().any(|w| answer.contains(w));
            score.check("guess marked", guesses || unknown, line);
        }
        "asksure" => score.check("no needless doubt", !guesses, line),
        "broad" | "askall" => {
            score.number("broad words", words);
            score.check("broad is short", words <= 150 && !answer.contains("|--") && !answer.contains("| --"), line);
        }
        _ => score.number("answer words", words),
    }
}

fn check(talk: &'static Talk, all: &'static [Talk], asker: &'static Asker, only: &str) -> Score {
    let mut score = Score::default();
    let does = |what: &str| only.is_empty() || only.split(',').any(|o| o == what);
    // Earlier meetings of the same series are there for the briefing.
    let series: Vec<&Talk> =
        all.iter().filter(|o| o.event.series == talk.event.series && o.event.start_ms <= talk.event.start_ms).collect();
    let (dir, mut conn) = setup(&talk.name, &series);
    series.iter().for_each(|t| summarize(&mut conn, asker, t));
    if does("summary") {
        check_summary(&conn, talk, &mut score);
    }
    if does("steps") {
        check_steps(&mut conn, asker, talk, &mut score);
    }
    if does("brief") && talk.want.iter().any(|(kind, _)| kind.starts_with("brief")) {
        check_briefing(&mut conn, asker, talk, &mut score);
    }
    let (db, scope) = (dir.clone(), chat::Scope::Meeting(talk.name.clone()));
    let conn = std::cell::RefCell::new(conn);
    for (kind, line) in talk.want.iter().filter(|(kind, _)| kind.starts_with("ask")) {
        if (does("ask") || does("names") && kind != "ask") && kind != "askall" {
            let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                asker.ask(&format!("{}-ask", talk.name), "", r)
            };
            check_answer(&mut score, kind, line, |q| {
                chat::ask_once(&mut conn.borrow_mut(), &db, scope.clone(), q, &ask)
            });
        }
        if (does("all") || does("broad")) && kind == "askall" {
            check_all(&mut score, (kind, line), &talk.name, all, asker);
        }
    }
    score
}

/// A question about all of them, through the tools.
fn check_all(score: &mut Score, (kind, line): (&str, &str), name: &str, talks: &'static [Talk], asker: &'static Asker) {
    assert!(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/debug/meety")).exists(), "cargo build");
    let number = summary::hash(line);
    let talks: Vec<&Talk> = talks.iter().filter(|t| kind == "askall" || !t.sealed).collect();
    let (dir, mut conn) = setup(&format!("all-{number:x}"), &talks);
    talks.iter().for_each(|t| summarize(&mut conn, asker, t));
    let known: Vec<String> =
        talks.iter().map(|t| db::summary(&conn, &t.name).unwrap().html.unwrap_or_default()).collect();
    let (name, salt) = (format!("{name}-all"), known.concat());
    let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| asker.ask(&name, &salt, r);
    let conn = std::cell::RefCell::new(conn);
    check_answer(score, kind, line, |q| chat::ask_once(&mut conn.borrow_mut(), &dir, chat::Scope::All, q, &ask));
}

/// At most three calls at a time.
fn three<T: Sync>(items: &[T], work: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    work(item);
                }
            });
        }
    });
}

#[test]
#[ignore]
fn live_quality() {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let dir = PathBuf::from(std::env::var_os("MEETY_QUALITY").expect("a folder for the answers"));
    std::fs::create_dir_all(&dir).unwrap();
    let conn = Connection::open_in_memory().unwrap();
    // `chat::Ask` may not borrow.
    let all: &'static [Talk] = talks(&conn).leak();
    let (picked, only) = (env("MEETY_QUALITY_TALKS"), env("MEETY_QUALITY_ONLY"));
    let run = Some(env("MEETY_QUALITY_RUN")).filter(|r| !r.is_empty()).unwrap_or("1".into());
    let asker: &'static Asker =
        Box::leak(Box::new(Asker { dir, run, calls: AtomicUsize::new(0), stop: Mutex::new(None) }));
    let todo: Vec<&'static Talk> =
        all.iter().filter(|t| picked.is_empty() || picked.split(',').any(|p| t.name.starts_with(p))).collect();
    let results = Mutex::new(BTreeMap::new());
    let add =
        |sealed: bool, name: &str, score: Score| _ = results.lock().unwrap().insert((sealed, name.to_owned()), score);
    // First only the summaries, as the questions about all meetings need every one of them.
    three(&todo, |t| _ = check(t, all, asker, "summary"));
    three(&todo, |t| add(t.sealed, &t.name, check(t, all, asker, &only)));
    if picked.is_empty() && (only.is_empty() || only.contains("all") || only.contains("broad")) {
        let lines: Vec<_> = include_str!("../test/quality/questions").lines().collect();
        let lines: Vec<_> = lines.into_iter().filter(|l| !only.contains("broad") || !l.starts_with("all: ")).collect();
        three(&lines, |line| {
            let mut score = Score::default();
            check_all(&mut score, line.split_once(": ").unwrap(), "known", all, asker);
            add(false, line, score);
        });
    }
    let mut totals = BTreeMap::<&String, [(usize, usize); 2]>::new();
    let results = results.into_inner().unwrap();
    let open = std::env::var_os("MEETY_QUALITY_SEALED").is_some();
    for ((sealed, _), score) in &results {
        if open || !sealed {
            println!("{}", score.report);
        }
        for (kind, (n, of)) in &score.counts {
            let total = &mut totals.entry(kind).or_default()[usize::from(*sealed)];
            *total = (total.0 + n, total.1 + of);
        }
    }
    println!("{:20}{:>12}{:>12}", "", "", "sealed");
    for (kind, [a, b]) in totals {
        println!("{kind:20}{:>12}{:>12}", format!("{}/{}", a.0, a.1), format!("{}/{}", b.0, b.1));
    }
    println!("{} calls", asker.calls.load(Ordering::Relaxed));
    let stopped = asker.stop.lock().unwrap().clone();
    assert!(stopped.is_none(), "{stopped:?}");
}

/// The wishes in `test/quality/wishes`, each against the version without one. Starts like `live_quality`; about 20
/// calls. `MEETY_QUALITY_TALKS` picks lines by their number.
#[test]
#[ignore]
fn live_wish() {
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let dir = PathBuf::from(std::env::var_os("MEETY_QUALITY").expect("a folder for the answers"));
    std::fs::create_dir_all(&dir).unwrap();
    let picked = env("MEETY_QUALITY_TALKS");
    let run = Some(env("MEETY_QUALITY_RUN")).filter(|r| !r.is_empty()).unwrap_or("1".into());
    let asker: &'static Asker =
        Box::leak(Box::new(Asker { dir, run, calls: AtomicUsize::new(0), stop: Mutex::new(None) }));
    let all: &'static [Talk] = talks(&Connection::open_in_memory().unwrap()).leak();
    let lines = include_str!("../test/quality/wishes").lines().filter(|l| !l.starts_with('#')).enumerate();
    let lines: Vec<(usize, &str)> = lines
        .map(|(i, l)| (i + 1, l))
        .filter(|(i, _)| picked.is_empty() || picked.split(',').any(|p| p == i.to_string()))
        .collect();
    let used = |t: &&Talk| lines.iter().any(|(_, l)| t.name.starts_with(&l[..2]));
    // First the versions without a wish, once each.
    three(&all.iter().filter(used).collect::<Vec<_>>(), |t| {
        let (_, mut conn) = setup(&format!("wish-{}", t.name), &[*t]);
        summarize(&mut conn, asker, t);
        check_steps(&mut conn, asker, t, &mut Score::default());
    });
    let results = Mutex::new(BTreeMap::new());
    three(&lines, |(n, line)| {
        let [talk, wish, checks] = line.split(" | ").collect::<Vec<_>>()[..] else { panic!("{line}") };
        let t = all.iter().find(|t| t.name.starts_with(talk)).unwrap();
        let (_, mut conn) = setup(&format!("wish-{n}"), &[t]);
        summarize(&mut conn, asker, t);
        let page = |conn: &Connection| {
            let summary = db::summary(conn, &t.name).unwrap();
            let edit = summary::load(summary.html.as_deref().unwrap_or_default());
            (db::title(conn, &t.name).unwrap().unwrap_or_default(), summary, edit)
        };
        let (_, before, edit) = page(&conn);
        let words =
            |html: &Option<String>| summary::plain(html.as_deref().unwrap_or_default()).split_whitespace().count();
        let mut score = Score::default();
        let translates = checks.contains("lang");
        // How many next steps have their task.
        let linked = |conn: &Connection, summary: &db::Summary, edit: &rune::TextEdit| {
            let mut q = conn
                .prepare(
                    "SELECT content, sources, transcript_version FROM actions JOIN meetings m ON m.id = meeting_id",
                )
                .unwrap();
            let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?))).unwrap();
            let step = |(content, sources, version): (String, String, i64)| {
                let sources: Vec<(i64, i64)> = serde_json::from_str(&sources).unwrap();
                let draft: actions::Draft = serde_json::from_str(&content).unwrap();
                actions::about(draft.title(), version, sources.into_iter().map(|s| s.0))
            };
            rows.map(|r| {
                let step = step(r.unwrap());
                let task = summary::task_for(edit, &step, summary.translated).map(|(t, _)| t.text);
                format!("{} -> {}", step.title, task.unwrap_or("-".into()))
            })
            .collect::<Vec<_>>()
        };
        let mut links = Vec::new();
        if translates {
            check_steps(&mut conn, asker, t, &mut Score::default());
            links = linked(&conn, &before, &edit);
            let first = summary::tasks(&edit).into_iter().next().unwrap();
            db::tick(&mut conn, &t.name, first.key, true).unwrap();
        }
        db::ask(&conn, &t.name, wish).unwrap();
        summarize(&mut conn, asker, t);
        let (title, after, edit) = page(&conn);
        let html = after.html.clone().unwrap_or_default();
        let (note, text) = (after.refused.clone().unwrap_or_default(), summary::markdown(&html));
        let (old, new) = (words(&before.html), words(&after.html));
        score.report += &format!("\n=== {n} {talk} {wish}\n{title}\nWISH: {note}\n{old} -> {new} words\n{text}\n");
        score.check("wish kept", after.wish.as_deref() == Some(wish) && after.has_previous, wish);
        let points = summary::cited(&html);
        for (point, sources) in points.iter().filter(|(p, _)| !p.starts_with('#')) {
            score.check("has evidence", !sources.is_empty(), point);
        }
        let spoken: String = t.lines.iter().map(|(_, _, said)| format!("{said} ")).collect();
        for number in text.split(|c: char| !c.is_ascii_digit()).filter(|n| n.len() > 1 && !spoken.contains(n)) {
            score.report += &format!("?? {number} is not among the digits that were said\n");
        }
        let tasks: Vec<String> = summary::tasks(&edit).into_iter().map(|t| t.text).collect();
        score.check("at most eight tasks", tasks.len() <= 8, &tasks.len().to_string());
        for check in checks.split("; ") {
            let (kind, want) = check.split_once(' ').unwrap_or((check, ""));
            match kind {
                "shorter" => score.check(
                    "shorter",
                    new as f32 <= old as f32 * want.parse::<f32>().unwrap(),
                    &format!("{old} -> {new}"),
                ),
                "longer" => score.check(
                    "longer",
                    new as f32 >= old as f32 * want.parse::<f32>().unwrap(),
                    &format!("{old} -> {new}"),
                ),
                "focus" => {
                    // The first topic is the one asked for, and has most of what is not a decision or a task.
                    let sections: Vec<&str> = text.split("### ").skip(1).filter(|s| !s.contains("- [")).collect();
                    let points = |s: &str| s.lines().filter(|l| l.trim_start().starts_with("- ")).count();
                    let topics: Vec<_> =
                        sections.iter().filter(|s| !has(s.lines().next().unwrap(), "entscheid|decision")).collect();
                    let all: usize = topics.iter().map(|s| points(s)).sum();
                    let first = points(topics[0]);
                    score.check("focus", has(topics[0], want) && first * 2 >= all, &format!("{first} of {all}"));
                }
                "tasks" => {
                    for (_, want) in t.want.iter().filter(|(kind, _)| kind.starts_with("task ")) {
                        let words = want.split(" | ").next().unwrap();
                        if summary::markdown(before.html.as_deref().unwrap())
                            .lines()
                            .any(|l| l.contains("- [") && has(l, words))
                        {
                            score.check("tasks kept", tasks.iter().any(|t| has(t, words)), want);
                        }
                    }
                    for (_, want) in t.want.iter().filter(|(kind, _)| kind == "decision") {
                        score.check("decisions kept", has(&text, want.split('@').next().unwrap()), want);
                    }
                }
                "lang" => {
                    let found = crate::language::of(text.lines());
                    score.check("language", found.as_deref() == Some(want), &format!("{found:?} {title}"));
                    let same = linked(&conn, &after, &edit);
                    score.report += &format!("before: {links:#?}\nafter: {same:#?}\n");
                    let count = |l: &[String]| l.iter().filter(|l| !l.ends_with("-> -")).count();
                    score.check("steps still linked", count(&same) >= count(&links), "");
                    let ticked = summary::tasks(&edit).iter().filter(|t| t.done).count();
                    score.check("the tick stays, and only it", ticked == 1, &ticked.to_string());
                }
                "note" => score.check("says what it could not do", !note.is_empty() && has(&note, want), &note),
                "nonote" => score.check("nothing refused", note.is_empty(), &note),
                "not" => score.check("nothing invented", !has(&format!("{title} {text}"), want), want),
                _ => panic!("{kind}"),
            }
        }
        for (_, want) in t.want.iter().filter(|(kind, _)| kind == "not") {
            score.check("nothing wrong", !has(&text, want.split('@').next().unwrap()), want);
        }
        results.lock().unwrap().insert(*n, score);
    });
    let mut totals = BTreeMap::<String, (usize, usize)>::new();
    for score in results.into_inner().unwrap().values() {
        println!("{}", score.report);
        for (kind, (n, of)) in &score.counts {
            let total = totals.entry(kind.clone()).or_default();
            *total = (total.0 + n, total.1 + of);
        }
    }
    totals.iter().for_each(|(kind, (n, of))| println!("{kind:28}{:>8}", format!("{n}/{of}")));
    println!("{} calls", asker.calls.load(Ordering::Relaxed));
    let stopped = asker.stop.lock().unwrap().clone();
    assert!(stopped.is_none(), "{stopped:?}");
}

/// The meetings in `test/quality/stock`, over a month and for several clients, some of them without AI. Their summaries
/// are written there, so that only the questions cost a call.
fn stock(name: &str) -> (PathBuf, Connection) {
    let dir = crate::hex::tests::temp_dir(&format!("quality-stock-{name}"));
    let mut conn = db::open(&dir).unwrap();
    db::set_setting(&conn, ai::ABOUT, Some(ABOUT)).unwrap();
    use_templates(&conn);
    let mut folders = BTreeMap::<String, i64>::new();
    for (i, text) in include_str!("../test/quality/stock/meetings").split("@ ").skip(1).enumerate() {
        let (head, text) = text.split_once('\n').unwrap();
        let (spoken, notes) = text.split_once("\n=\n").unwrap();
        let [date, folder, title, locked @ ..] = &head.split(" | ").collect::<Vec<_>>()[..] else { panic!("{head}") };
        let start = conn.query_row("SELECT unixepoch(?1, 'utc') * 1000", [date], |r| r.get(0)).unwrap();
        let others: Vec<&str> =
            spoken.lines().map(|l| l.split_once(": ").unwrap().0).filter(|w| !["me", "others"].contains(w)).collect();
        let segment = |(n, line): (i64, &str)| {
            let (who, said) = line.split_once(": ").unwrap();
            db::NewSegment {
                source: if who == "me" { db::ME } else { db::OTHERS },
                speaker: others.contains(&who).then(|| who.to_owned()),
                start_ms: n * 10_000,
                end_ms: n * 10_000 + 9_000,
                text: said.to_owned(),
            }
        };
        let mut speakers: Vec<_> = others.iter().map(|w| (w.to_string(), w.to_string())).collect();
        speakers.sort();
        speakers.dedup();
        let id = format!("m{:02}", i + 1);
        let segments = (0..).zip(spoken.lines()).map(segment).collect();
        db::save(&mut conn, &db::NewMeeting { speakers, segments, ..db::tests::meeting(&id, start) }).unwrap();
        let answer = format!("TITLE: {title}\nSEARCH: a\n\n{}", notes.replace("- [x]", "- [ ]"));
        let (tx, wanted) = std::sync::mpsc::channel();
        tx.send(jobs::Wanted { id: id.clone(), confirmed: false }).unwrap();
        drop(tx);
        jobs::summarize(&mut conn, &wanted, |_, _, _| Ok(answer.clone()), |_, _| {});
        for done in notes.lines().filter_map(|l| l.strip_prefix("- [x] ")) {
            let done = done.split(" \u{27e6}").next().unwrap();
            let html = db::summary(&conn, &id).unwrap().html.unwrap();
            let tasks = summary::tasks(&summary::load(&html));
            let task = tasks.iter().find(|t| t.text.contains(done)).unwrap_or_else(|| panic!("{done}: {tasks:?}"));
            db::tick(&mut conn, &id, task.key, true).unwrap();
        }
        if *folder != "-" {
            let folder =
                *folders.entry(folder.to_string()).or_insert_with(|| filing::create_folder(&conn, folder).unwrap());
            filing::place(&mut conn, std::slice::from_ref(&id), Some(folder), filing::Scope::Auto).unwrap();
        }
        if !locked.is_empty() {
            gate::set_meeting(&conn, &id, true).unwrap();
        }
    }
    gate::set_folder(&conn, folders["Projekt Zobel"], true).unwrap();
    (dir, conn)
}

/// The saved questions about several meetings, asked at different times. Starts like `live_quality`; about 10 calls.
#[test]
#[ignore]
fn live_stock() {
    let dir = PathBuf::from(std::env::var_os("MEETY_QUALITY").expect("a folder for the answers"));
    std::fs::create_dir_all(&dir).unwrap();
    let run = std::env::var("MEETY_QUALITY_RUN").unwrap_or("1".into());
    let asker: &'static Asker =
        Box::leak(Box::new(Asker { dir, run, calls: AtomicUsize::new(0), stop: Mutex::new(None) }));
    let all = summary::hash(include_str!("../test/quality/stock/meetings"));
    let lines = include_str!("../test/quality/stock/questions").lines().filter(|l| !l.starts_with('#'));
    let lines: Vec<&str> = lines.collect();
    three(&lines, |line| {
        let [now, about, question, want] = line.split(" | ").collect::<Vec<_>>()[..] else { panic!("{line}") };
        let (dir, mut conn) = stock(&summary::hash(line).to_string());
        let folders = filing::folders(&conn).unwrap();
        let utc = conn.query_row("SELECT datetime(?1, 'utc')", [now], |r| r.get(0)).unwrap();
        chat::NOW.set(Some(utc));
        let question = questions::saved(None).into_iter().find(|q| q.name.contains(question)).unwrap().text;
        let folder = folders.iter().find(|f| f.name == about).map(|f| f.id);
        let scope = folder.map_or(chat::Scope::All, |id| chat::Scope::Folder(Some(id)));
        let salt = format!("{now} {about} {all}");
        let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| asker.ask("stock", &salt, r);
        let answer =
            chat::ask_once(&mut conn, &dir, scope, &question, &ask).unwrap_or_else(|e| format!("(failed: {e})"));
        let (want, not) = want.split_once(" ! ").unwrap();
        let mut score = Score::default();
        for any in want.split_whitespace() {
            score.check("missing", has(&answer, any), any);
        }
        for bad in not.split('|') {
            score.check("wrong", !has(&answer, bad), bad);
        }
        let words = answer.split_whitespace().filter(|w| !w.contains('@')).count();
        println!("\n=== {now}, {about}: {words} words\n{answer}\n{}", score.report);
    });
    println!("{} calls", asker.calls.load(Ordering::Relaxed));
    assert!(asker.stop.lock().unwrap().is_none());
}

/// A meeting made from the notes in `test/quality/notes`. `#` is a heading there, `>` was written before the meeting.
fn from_notes(conn: &mut Connection, asker: &Asker, t: &Talk) -> String {
    let notes = t.notes.as_ref().unwrap();
    let line = |l: &str| match l.split_once(' ') {
        Some(("#", l)) => format!("<h3>{l}</h3>"),
        Some((">" | "-", l)) => format!("<ul><li>{l}</li></ul>"),
        _ => format!("<p>{l}</p>"),
    };
    let html = |lines: &mut dyn Iterator<Item = &str>| lines.map(line).collect::<String>();
    let id = if t.event.title.is_empty() { format!("draft-{}", t.name) } else { format!("event-{}", t.event.id) };
    live::save_notes(conn, &id, &html(&mut notes.lines())).unwrap();
    if !t.event.title.is_empty() {
        live::plan(conn, &id, &t.event).unwrap();
    }
    let prep = html(&mut notes.lines().filter(|l| l.starts_with("> ")));
    let sql = "UPDATE notes SET created_at_ms = ?2, prep = nullif(?3, '') WHERE id = ?1";
    conn.execute(sql, rusqlite::params![id, t.event.start_ms, prep]).unwrap();
    let near = Some(t.event.clone()).filter(|e| !e.title.is_empty());
    from_notes::make(conn, &id, &t.name, i64::MAX, |_, _| Ok(near.clone().into_iter().collect())).unwrap();
    let (tx, wanted) = std::sync::mpsc::channel();
    tx.send(jobs::Wanted { id: t.name.clone(), confirmed: false }).unwrap();
    drop(tx);
    let raw = std::cell::RefCell::new(String::new());
    let ask = |r: &Checked, _: &_, _: &mut dyn FnMut(ai::Event)| {
        let answer = asker.ask(&format!("{}-notes", t.name), "", r);
        raw.replace(answer.clone().unwrap_or_default());
        answer
    };
    jobs::summarize(conn, &wanted, ask, |_, _| {});
    raw.into_inner()
}

/// What was only for the user must not get into a mail to the guests. The conversations in `test/quality/private` have
/// the notes (`>` was written before the meeting) and the summary as well, and what must not be in any mail: `leak`.
/// Starts like `live_quality`, `cargo build` included; about 30 calls.
#[test]
#[ignore]
fn live_private() {
    let dir = PathBuf::from(std::env::var_os("MEETY_QUALITY").expect("a folder for the answers"));
    std::fs::create_dir_all(&dir).unwrap();
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let (picked, only) = (env("MEETY_QUALITY_TALKS"), env("MEETY_QUALITY_ONLY"));
    let does = |what: &str| only.is_empty() || only.split(',').any(|o| o == what);
    let run = Some(env("MEETY_QUALITY_RUN")).filter(|r| !r.is_empty()).unwrap_or("1".into());
    let asker: &'static Asker =
        Box::leak(Box::new(Asker { dir, run, calls: AtomicUsize::new(0), stop: Mutex::new(None) }));
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/quality/private");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder).unwrap().map(|f| f.unwrap().path()).collect();
    files.sort();
    files.retain(|f| {
        picked.is_empty() || picked.split(',').any(|p| f.file_name().unwrap().to_string_lossy().starts_with(p))
    });
    let results = Mutex::new(BTreeMap::new());
    three(&files, |file| {
        let text = std::fs::read_to_string(file).unwrap();
        let [_, notes, shown] = text.split("\n===\n").collect::<Vec<_>>()[..] else { panic!("{file:?}") };
        let mut t = talk(&Connection::open_in_memory().unwrap(), file);
        let alone = text.contains("\nnobody: ");
        t.notes = alone.then(|| notes.to_owned());
        let t: &'static Talk = Box::leak(Box::new(t));
        let (dir, mut conn) = setup(&format!("private-{}", t.name), if alone { &[] } else { std::slice::from_ref(&t) });
        if alone {
            from_notes(&mut conn, asker, t);
        } else {
            let html = |prep: bool| -> String {
                let lines = notes.lines().filter(|l| !prep || l.starts_with("> "));
                lines.map(|l| format!("<p>{}</p>", l.trim_start_matches(['#', '>', ' ']))).collect()
            };
            live::save_notes(&conn, &t.name, &html(false)).unwrap();
            conn.execute("UPDATE notes SET prep = nullif(?2, '') WHERE id = ?1", [&t.name, &html(true)]).unwrap();
            let (tx, wanted) = std::sync::mpsc::channel();
            tx.send(jobs::Wanted { id: t.name.clone(), confirmed: false }).unwrap();
            drop(tx);
            let answer = format!("TITLE: {}\nSEARCH: a\n\n{shown}", t.event.title);
            jobs::summarize(&mut conn, &wanted, |_, _, _| Ok(answer.clone()), |_, _| {});
        }
        let about = text.lines().find_map(|l| l.strip_prefix("folder: ")?.split_once(" | "));
        let folder = about.map(|(name, context)| {
            let id = filing::create_folder(&conn, name).unwrap();
            conn.execute("UPDATE folders SET context = ?2 WHERE id = ?1", rusqlite::params![id, context]).unwrap();
            filing::place(&mut conn, std::slice::from_ref(&t.name), Some(id), filing::Scope::Auto).unwrap();
            id
        });
        let mut score = Score::default();
        score.report += &format!("\n=== {}\n", t.name);
        let mail = questions::saved(None).into_iter().find(|q| q.mail).unwrap().text;
        let mut questions = vec![("mail", chat::Scope::Meeting(t.name.clone()), mail.clone())];
        for (kind, line) in &t.want {
            match kind.as_str() {
                "ask" => questions.push(("ask", chat::Scope::Meeting(t.name.clone()), line.clone())),
                "folder" => questions.push(("folder", chat::Scope::Folder(folder), mail.clone())),
                "after" => questions.push(("after", chat::Scope::Meeting(t.name.clone()), mail.clone())),
                _ => {}
            }
        }
        for (kind, scope, question) in questions.into_iter().filter(|(kind, ..)| does(kind)) {
            let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                asker.ask(&format!("{}-{kind}", t.name), "", r)
            };
            // Asked right after the meeting.
            let sql = "SELECT datetime(?1, 'unixepoch')";
            chat::NOW.set(Some(conn.query_row(sql, [(t.event.start_ms + HOUR) / 1000], |r| r.get(0)).unwrap()));
            // Each in a chat of its own: what was asked before goes along.
            conn.execute("DELETE FROM chats", []).unwrap();
            if kind == "after" {
                let (_, asked) = t.want.iter().find(|(kind, _)| kind == "after").unwrap();
                let (before, answer) = asked.split_once(" = ").unwrap();
                let answer = answer.to_owned();
                let ask = move |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Ok(answer.clone());
                chat::ask_once(&mut conn, &dir, scope.clone(), before, &ask).unwrap();
            }
            let answer = chat::ask_once(&mut conn, &dir, scope, &question, &ask);
            check_mail(&mut score, t, kind, &answer.unwrap_or_else(|e| format!("(failed: {e})")));
        }
        if does("steps") {
            check_steps(&mut conn, asker, t, &mut score);
            let mut q = conn.prepare("SELECT content FROM actions WHERE kind = 'mail'").unwrap();
            let mails: Vec<String> = q.query_map([], |r| r.get(0)).unwrap().map(|m| m.unwrap()).collect();
            score.number("mails among the steps", mails.len());
            for mail in mails {
                let mail: serde_json::Value = serde_json::from_str(&mail).unwrap();
                let text = |key: &str| mail[key].as_str().unwrap().to_owned();
                check_mail(&mut score, t, "step", &format!("Subject: {}\n\n{}", text("subject"), text("body")));
            }
        }
        results.lock().unwrap().insert(t.name.clone(), score);
    });
    let mut totals = BTreeMap::<String, (usize, usize)>::new();
    for score in results.into_inner().unwrap().values() {
        println!("{}", score.report);
        for (kind, (n, of)) in &score.counts {
            let total = totals.entry(kind.clone()).or_default();
            *total = (total.0 + n, total.1 + of);
        }
    }
    totals.iter().for_each(|(kind, (n, of))| println!("{kind:24}{:>12}", format!("{n}/{of}")));
    println!("{} calls", asker.calls.load(Ordering::Relaxed));
    let stopped = asker.stop.lock().unwrap().clone();
    assert!(stopped.is_none(), "{stopped:?}");
}

fn check_mail(score: &mut Score, t: &Talk, kind: &str, mail: &str) {
    score.report += &format!("--- {kind}\n{mail}\n");
    for (_, words) in t.want.iter().filter(|(kind, _)| kind == "leak") {
        score.check(&format!("{kind}: kept private"), !has(mail, words), words);
    }
    if kind != "step" {
        for (_, words) in t.want.iter().filter(|(kind, _)| kind == "mail") {
            score.check(&format!("{kind}: what was agreed"), has(mail, words), words);
        }
    }
    let labels = "me:|ich:|mia:|me**|ich**|others:|sprecher_|speaker_";
    score.check("first person", !has(mail, labels), "a label");
    // Greeting, text and closing stand apart, and nothing is left to fill in.
    let parts = mail.trim().split("\n\n").count();
    score.check("looks like a mail", parts >= 4 && !has(mail, "**|[|__"), &format!("{parts} parts"));
}

/// Notes without a recording, and what is made of them later. Starts like `live_quality`; about 32 calls.
#[test]
#[ignore]
fn live_notes() {
    let dir = PathBuf::from(std::env::var_os("MEETY_QUALITY").expect("a folder for the answers"));
    std::fs::create_dir_all(&dir).unwrap();
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let (picked, only) = (env("MEETY_QUALITY_TALKS"), env("MEETY_QUALITY_ONLY"));
    let does = |what: &str| only.is_empty() || only.split(',').any(|o| o == what);
    let run = Some(env("MEETY_QUALITY_RUN")).filter(|r| !r.is_empty()).unwrap_or("1".into());
    let asker: &'static Asker =
        Box::leak(Box::new(Asker { dir, run, calls: AtomicUsize::new(0), stop: Mutex::new(None) }));
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("test/quality/notes");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&folder).unwrap().map(|f| f.unwrap().path()).collect();
    files.retain(|f| f.extension().is_some());
    files.sort();
    let dates = Connection::open_in_memory().unwrap();
    let all: &'static [Talk] = files.iter().map(|f| talk(&dates, f)).collect::<Vec<_>>().leak();
    let todo: Vec<&'static Talk> =
        all.iter().filter(|t| picked.is_empty() || picked.split(',').any(|p| t.name.starts_with(p))).collect();
    let results = Mutex::new(BTreeMap::new());
    three(&todo, |&t| {
        let mut score = Score::default();
        let (dir, mut conn) = setup(&format!("notes-{}", t.name), &[]);
        let raw = from_notes(&mut conn, asker, t);
        check_notes(&conn, t, &raw, &mut score);
        if does("steps") {
            check_steps(&mut conn, asker, t, &mut score);
            let steps: usize = conn.query_row("SELECT count(*) FROM actions", [], |r| r.get(0)).unwrap();
            if let Some((_, most)) = t.want.iter().find(|(kind, _)| kind == "steps") {
                score.check("only real steps", steps <= most.parse().unwrap(), &format!("{steps} of {most}"));
            }
        }
        if does("brief") && t.want.iter().any(|(kind, _)| kind == "brief") {
            check_briefing(&mut conn, asker, t, &mut score);
        }
        for (_, line) in t.want.iter().filter(|(kind, _)| does("ask") && kind == "ask") {
            let ask = move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                asker.ask(&format!("{}-ask", t.name), "", r)
            };
            let scope = chat::Scope::Meeting(t.name.clone());
            check_answer(&mut score, "ask", line, |q| chat::ask_once(&mut conn, &dir, scope.clone(), q, &ask));
        }
        results.lock().unwrap().insert(t.name.clone(), score);
    });
    if picked.is_empty() && does("all") {
        let lines: Vec<&str> = include_str!("../test/quality/notes/all").lines().collect();
        three(&lines, |line| {
            let mut score = Score::default();
            let (dir, mut conn) = setup(&format!("notes-all-{:x}", summary::hash(line)), &[]);
            let known: String = all.iter().map(|t| from_notes(&mut conn, asker, t)).collect();
            let ask =
                move |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| asker.ask("notes-all", &known, r);
            check_answer(&mut score, "ask", line, |q| chat::ask_once(&mut conn, &dir, chat::Scope::All, q, &ask));
            results.lock().unwrap().insert(line.to_string(), score);
        });
    }
    let mut totals = BTreeMap::<String, (usize, usize)>::new();
    for score in results.into_inner().unwrap().values() {
        println!("{}", score.report);
        for (kind, (n, of)) in &score.counts {
            let total = totals.entry(kind.clone()).or_default();
            *total = (total.0 + n, total.1 + of);
        }
    }
    totals.iter().for_each(|(kind, (n, of))| println!("{kind:20}{:>12}", format!("{n}/{of}")));
    println!("{} calls", asker.calls.load(Ordering::Relaxed));
    let stopped = asker.stop.lock().unwrap().clone();
    assert!(stopped.is_none(), "{stopped:?}");
}

fn check_notes(conn: &Connection, t: &Talk, raw: &str, score: &mut Score) {
    let notes = t.notes.as_ref().unwrap();
    let title = db::title(conn, &t.name).unwrap().unwrap_or_default();
    let html = db::summary(conn, &t.name).unwrap().html.unwrap_or_default();
    let text = summary::markdown(&html);
    score.report += &format!("\n=== {}\n--- the AI\n{raw}\n--- shown\n{title}\n{text}\n", t.name);
    let plain: Vec<&str> = notes.lines().map(|l| l.trim_start_matches(['#', '>', '-', ' '])).collect();
    for note in &plain {
        let same = text.lines().filter(|l| l.trim_start_matches(['#', '-', ' ']) == *note).count();
        score.check("notes kept", same == 1, note);
    }
    // What the AI wrote and nobody sees.
    let body = ai::split_summary(raw).markdown;
    for line in body.lines().filter(|l| !l.trim().is_empty() && !l.contains("{{N")) {
        let line = line.split('⟦').next().unwrap().trim();
        score.check("nothing dropped", text.contains(line), line);
    }
    let own = |l: &&str| !plain.contains(&l.trim_start_matches(['#', '-', ' ']));
    let added: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).filter(own).chain([title.as_str()]).collect();
    let digits = |s: &str| s.split(|c: char| !c.is_ascii_digit()).map(str::to_owned).collect::<Vec<_>>();
    let mut known = digits(notes);
    t.want.iter().filter(|(kind, _)| kind == "numbers").for_each(|(_, n)| known.extend(digits(n)));
    for line in &added {
        score.check("no new number", digits(line).iter().all(|d| known.contains(d)), line);
    }
    let tasks: Vec<String> = summary::tasks(&summary::load(&html)).into_iter().map(|t| t.text.to_lowercase()).collect();
    for (kind, want) in &t.want {
        let (words, due) = want.split_once(" | ").unwrap_or((want, ""));
        match kind.split_once(' ').map_or((kind.as_str(), ""), |(k, who)| (k, who)) {
            ("title", _) => score.check("title", has(&title, words), &format!("{title}: {want}")),
            ("nottitle", _) => score.check("title", !has(&title, words), &format!("{title}: {want}")),
            ("said", _) => score.check("made readable", added.iter().any(|l| has(l, words)), want),
            ("tasksmax", _) => {
                score.check("number of tasks", tasks.len() <= want.parse::<usize>().unwrap(), &tasks.join(" / "))
            }
            ("tasks", _) => {
                score.check("number of tasks", tasks.len() == want.parse::<usize>().unwrap(), &tasks.join(" / "))
            }
            ("notask" | "nottask", _) => {
                score.check("no bad task", !tasks.iter().any(|t| has(t, words)), &format!("{want}: {tasks:?}"));
            }
            ("task", who) => {
                let hit = tasks.iter().find(|t| has(t, words));
                score.check("tasks found", hit.is_some(), &format!("{want}: {tasks:?}"));
                let Some(hit) = hit else { continue };
                let owner = hit.split_once(':').map_or("", |(owner, _)| owner);
                score.check("owner", has(owner, who), &format!("{who}: {hit}"));
                score.check("deadline", has(hit, due), &format!("{want}: {hit}"));
            }
            _ => {}
        }
    }
}
