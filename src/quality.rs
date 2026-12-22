//! How good the answers of the AI are, measured with the made-up conversations in `test/quality`. Costs about 70 calls
//! and sends nothing but those conversations. The chat about all meetings needs the built program:
//! `cargo build && MEETY_QUALITY=/tmp/quality cargo test -- --ignored --nocapture live_quality`
//!
//! Every answer is kept in that folder, so another run only asks about what a changed prompt or conversation affects;
//! `MEETY_QUALITY_RUN=2` asks everything anew, as answers vary. `MEETY_QUALITY_ONLY=summary,steps,brief,ask,all` and
//! `MEETY_QUALITY_TALKS=01,05` do less, `MEETY_QUALITY_TEMPLATES` is a folder with templates like `prompts`.
//!
//! A conversation has three parts: the event, the lines (`#tag` marks what a point must rest on) and what is expected,
//! one per line: `kind: words @tag`. All words have to occur, `a|b` is one or the other. It is a rough measure: read the
//! answers in the folder before believing a number.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rusqlite::Connection;

use crate::calendar::{Attendee, Event, Reply};
use crate::{actions, ai, briefing, chat, db, filing, jobs, summary};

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
    held_out: bool,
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
    let parts: Vec<&str> = text.split("\n---\n").collect();
    let [head, spoken, want] = parts[..] else { panic!("{file:?}") };
    let head: BTreeMap<_, _> = head.lines().filter_map(|l| l.split_once(": ")).collect();
    let start: i64 =
        conn.query_row("SELECT unixepoch(?1, 'utc') * 1000", [head["date"]], |r| r.get(0)).expect("a date");
    let guest = |name: &str, is_me| Attendee { name: Some(name.into()), email: None, is_me, reply: Reply::Accepted };
    let mut attendees = vec![guest("Mia Berg", true)];
    attendees.extend(head["guests"].split(", ").map(|g| guest(g, false)));
    let (mut lines, mut tags) = (Vec::new(), BTreeMap::<String, Vec<i64>>::new());
    for line in spoken.lines() {
        let (at, rest) = line.split_once(' ').unwrap();
        let (who, said) = rest.split_once(": ").unwrap_or_else(|| panic!("{line}"));
        let (minutes, seconds) = at.split_once(':').unwrap();
        let ms = (minutes.parse::<i64>().unwrap() * 60 + seconds.parse::<i64>().unwrap()) * 1000;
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
        series: Some(head["event"].to_owned()),
        title: head["event"].to_owned(),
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
    Talk { held_out: text.contains("\nheldout:"), name, event, lines, tags, want }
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
    fn ask(&self, name: &str, salt: &str, request: &ai::Request) -> Result<String, String> {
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
        let answer = ai::run(request, &AtomicBool::new(false), |_| {});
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

fn setup(name: &str, talks: &[&Talk]) -> (PathBuf, Connection) {
    let dir = crate::hex::tests::temp_dir(&format!("quality-{name}"));
    let mut conn = db::open(&dir).unwrap();
    db::set_setting(&conn, ai::ABOUT, Some(ABOUT)).unwrap();
    if let Some(templates) = std::env::var_os("MEETY_QUALITY_TEMPLATES").map(PathBuf::from) {
        for prompt in [ai::Prompt::Summary, ai::Prompt::Notes, ai::Prompt::MeetingChat, ai::Prompt::AllMeetingsChat] {
            let file = templates.join(prompt.key().replace("prompt.", "") + ".md");
            db::set_setting(&conn, prompt.key(), std::fs::read_to_string(file).ok().as_deref()).unwrap();
        }
    }
    for t in talks {
        let speaker = |who: &str| who.parse::<u8>().ok().map(|n| (format!("s{n}"), format!("Speaker {n}")));
        let mut speakers: Vec<_> = t.lines.iter().filter_map(|(_, who, _)| speaker(who)).collect();
        speakers.sort();
        speakers.dedup();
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
    tx.send(t.name.clone()).unwrap();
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
    let ask = move |r: &ai::Request, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
        asker.ask(&format!("{}-steps", t.name), "", r)
    };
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
    let ask = move |r: &ai::Request, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
        asker.ask(&format!("{}-brief", t.name), "", r)
    };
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
            "briefnone" => score.check("no bad point", points.is_empty(), &text),
            _ => {}
        }
    }
}

fn check_answer(score: &mut Score, kind: &str, question: &str, want: &str, answer: Result<String, String>) {
    let answer = answer.unwrap_or_else(|e| format!("(failed: {e})"));
    score.report += &format!("--- {question}\n{answer}\n");
    score.check(kind, has(&answer, want), &format!("{question} = {want}"));
    score.number("answer words", answer.split_whitespace().count());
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
    if does("ask") {
        for (i, (_, line)) in talk.want.iter().filter(|(kind, _)| kind == "ask").enumerate() {
            let (question, want) = line.split_once(" = ").unwrap();
            let ask = move |r: &ai::Request, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                asker.ask(&format!("{}-ask{i}", talk.name), "", r)
            };
            let answer = chat::ask_once(&mut conn, &dir, chat::Scope::Meeting(talk.name.clone()), question, &ask);
            check_answer(&mut score, "answers", question, want, answer);
        }
    }
    score
}

/// Questions about all of them, through the tools.
fn check_all(talks: &'static [Talk], asker: &'static Asker) -> Score {
    let mut score = Score::default();
    let (dir, mut conn) = setup("all", &talks.iter().collect::<Vec<_>>());
    talks.iter().for_each(|t| summarize(&mut conn, asker, t));
    let this = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let built = concat!(env!("CARGO_MANIFEST_DIR"), "/target/debug/meety");
    assert!(Path::new(built).exists(), "cargo build");
    for (i, line) in include_str!("../test/quality/questions").lines().enumerate() {
        let (question, want) = line.split_once(" = ").unwrap();
        let this = this.clone();
        let ask = move |r: &ai::Request, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            let mcp = r.mcp.as_ref().unwrap();
            let config = mcp.config.unwrap().replace(&this, built);
            let mcp = ai::Mcp { config: Some(&config), tools: mcp.tools, denied: mcp.denied, only: mcp.only };
            asker.ask(&format!("all-ask{i}"), "", &ai::Request { mcp: Some(mcp), ..*r })
        };
        let answer = chat::ask_once(&mut conn, &dir, chat::Scope::All, question, &ask);
        check_answer(&mut score, "answers", question, want, answer);
    }
    score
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
    let (next, results) = (AtomicUsize::new(0), Mutex::new(BTreeMap::new()));
    // At most three calls at a time.
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                while let Some(t) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let score = check(t, all, asker, &only);
                    results.lock().unwrap().insert((t.held_out, t.name.clone()), score);
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    if picked.is_empty() && (only.is_empty() || only.contains("all")) {
        results.insert((true, "all".into()), check_all(all, asker));
    }
    let mut totals = BTreeMap::<&String, [(usize, usize); 2]>::new();
    for ((held_out, _), score) in &results {
        println!("{}", score.report);
        for (kind, (n, of)) in &score.counts {
            let total = &mut totals.entry(kind).or_default()[usize::from(*held_out)];
            *total = (total.0 + n, total.1 + of);
        }
    }
    println!("{:16}{:>12}{:>12}", "", "", "held out");
    for (kind, [a, b]) in totals {
        println!("{kind:16}{:>12}{:>12}", format!("{}/{}", a.0, a.1), format!("{}/{}", b.0, b.1));
    }
    println!("{} calls", asker.calls.load(Ordering::Relaxed));
    let stopped = asker.stop.lock().unwrap().clone();
    assert!(stopped.is_none(), "{stopped:?}");
}
