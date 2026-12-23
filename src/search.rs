//! Looks for the words of the search field in what was said and written: summaries, own notes and transcripts. Titles
//! are matched at once in `ui.rs` and stay on top; this runs beside it and adds the meetings below them. Guests and named
//! speakers count as well, and words such as "October" or "gestern" say when it was.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rune::{El, Latest, TextHighlight, Tx, icon, row, text};
use rune_kit::{Kit, glyphs};
use rusqlite::Connection;

use crate::db::{self, Result};
use crate::find;
use crate::manage::{self, pressed_chip, short_day};
use crate::names;
use crate::record;
use crate::summary;
use crate::ui::{Answer, Axis, FACTS, State, clock, list_row, pressable, tones};

/// Meetings shown before "Show all".
pub const SHOWN: usize = 5;
/// Id of the row that shows the rest.
pub const ALL: &str = "show-all";
const PERIOD: &str = "period";

#[derive(Clone, Debug, PartialEq)]
pub enum Spot {
    Summary,
    Notes,
    /// `Segment::seq` of the line.
    Said {
        seq: i64,
        speaker: String,
        start_ms: i64,
    },
    /// Nothing was found but the people.
    People,
}

/// The best place in a meeting, or in notes without one.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub spot: Spot,
    pub line: String,
    /// How many lines are as good.
    pub count: usize,
    /// Guests and speakers whose names match.
    pub people: Vec<String>,
    pub at_ms: i64,
}

/// What the words for a time in the field stand for.
#[derive(Clone, Debug, PartialEq)]
pub struct Period {
    pub label: String,
    /// From the first moment to the one after the last.
    pub range: Range<i64>,
    /// Those words, folded. They are not looked for.
    words: Vec<String>,
}

impl Period {
    /// For the middle of a sentence.
    pub fn named(&self) -> String {
        if self.label.ends_with(|c: char| c.is_ascii_digit()) { self.label.clone() } else { self.label.to_lowercase() }
    }
}

/// One way to read the field: what is looked for, and when it was. A word for a time makes two of them, one in which it
/// is a time and one in which it is a word. The likelier one comes first, and the first one that finds something counts;
/// if none does, the first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub terms: Vec<String>,
    pub period: Option<Period>,
}

impl Reading {
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty() && self.period.is_none()
    }

    pub fn includes(&self, at_ms: i64) -> bool {
        self.period.as_ref().is_none_or(|p| p.range.contains(&at_ms))
    }

    fn fits(&self, f: &Found) -> bool {
        self.includes(f.at_ms)
            && self
                .terms
                .iter()
                .map(|t| find::folded(t))
                .all(|t| !find::hits(&f.line, &t).is_empty() || f.people.iter().any(|name| in_name(name, &t).is_some()))
    }
}

#[derive(Default)]
pub struct Inside {
    pub found: Vec<Found>,
    /// All of them are shown.
    pub all: bool,
    /// The answer for what is in the field has not come yet.
    pub looking: bool,
    /// What the field can mean, the likelier one first.
    pub readings: Vec<Reading>,
    /// The one that counts.
    pub now: Reading,
    /// The answer has decided that. Until then what is shown stays if it fits any of them.
    pub decided: bool,
    /// The words were found, but they could also be a time.
    offer: bool,
    /// Words that could be a time, and whether the user wants them to be one.
    choice: Option<(Vec<String>, bool)>,
    /// What was found with each of `readings`, up to the first that finds something.
    answers: Latest<(String, Answer<Vec<Vec<Found>>>)>,
    /// Counts the questions, so that a search nobody waits for any more ends early.
    turn: Arc<AtomicU64>,
}

impl Inside {
    pub fn set_waker(&mut self, waker: rune::Waker) {
        self.answers.set_waker(waker);
    }
}

/// The words, and what is in quotes as one piece (`true`).
fn pieces(query: &str) -> Vec<(String, bool)> {
    let mut pieces = Vec::new();
    for (i, part) in query.split(['"', '“', '”', '„', '«', '»']).enumerate() {
        let words = part.split_whitespace();
        // A quote that is still open counts as well.
        let found =
            if i % 2 == 1 { vec![words.collect::<Vec<_>>().join(" ")] } else { words.map(str::to_owned).collect() };
        let found = found.into_iter().filter(|t| !find::folded(t).is_empty());
        pieces.extend(found.map(|t| (t, i % 2 == 1)));
    }
    pieces
}

/// All of them have to occur.
fn terms(pieces: Vec<(String, bool)>) -> Vec<String> {
    let mut terms = Vec::new();
    for (term, _) in pieces {
        if !terms.contains(&term) && terms.len() < 16 {
            terms.push(term);
        }
    }
    terms
}

/// What the field can mean, the likelier one first; only one if the user has chosen. The choice lasts as long as those
/// words are there.
fn readings(query: &str, choice: &mut Option<(Vec<String>, bool)>) -> Vec<Reading> {
    let words = pieces(query);
    let mut rest = words.clone();
    let word = Reading { terms: terms(words), period: None };
    // Without a date the words are words.
    let period = period(&mut rest).unwrap_or_default();
    choice.take_if(|(words, _)| period.as_ref().is_none_or(|(p, _)| p.words != *words));
    let Some((period, clear)) = period else { return vec![word] };
    let time = Reading { terms: terms(rest), period: Some(period) };
    match choice.as_ref().map(|c| c.1) {
        Some(true) => vec![time],
        Some(false) => vec![word],
        None if clear => vec![time, word],
        None => vec![word, time],
    }
}

/// Takes the words for a time out of `pieces`, unless they are in quotes. `true`: they hardly mean anything else. Those
/// that often do, as in "we may order", "August Müller" and "Budget 2025", need another word for that, or to be alone.
fn period(pieces: &mut Vec<(String, bool)>) -> Result<Option<(Period, bool)>> {
    // German and English, folded.
    const MONTHS: [&[&str]; 12] = [
        &["januar", "janner", "january"],
        &["februar", "february"],
        &["marz", "march"],
        &["april"],
        &["mai", "may"],
        &["juni", "june"],
        &["juli", "july"],
        &["august"],
        &["september"],
        &["oktober", "october"],
        &["november"],
        &["dezember", "december"],
    ];
    const NOT_ONLY_MONTHS: [&str; 6] = ["mai", "may", "march", "april", "june", "august"];
    const LAST: [&str; 7] = ["letzte", "letzten", "letzter", "vergangene", "vergangenen", "vorige", "last"];
    let words: Vec<String> = pieces
        .iter()
        .map(|(word, quoted)| {
            let word = word.trim_matches(|c: char| !c.is_alphanumeric());
            let word: String = find::folded(word).into_iter().map(|c| c.0).collect();
            if *quoted { String::new() } else { word }
        })
        .collect();
    let find = |fits: &dyn Fn(&str) -> bool| words.iter().position(|w| fits(w));
    let is_year = |w: &str| w.len() == 4 && w.starts_with("20") && w.bytes().all(|c| c.is_ascii_digit());
    let next_to_year = |at: usize| {
        words.get(at + 1).is_some_and(|w| is_year(w)) || at.checked_sub(1).is_some_and(|before| is_year(&words[before]))
    };
    let alone = words.iter().filter(|w| !w.is_empty()).count() == 1;
    // "im Oktober", "last October"
    let introduced = |at: usize| at > 0 && (["im", "in"].contains(&&*words[at - 1]) || LAST.contains(&&*words[at - 1]));
    let is_month = |w: &str| MONTHS.iter().any(|m| m.contains(&w));
    let clear_month = (0..words.len()).find(|at| {
        let word = &*words[*at];
        is_month(word) && (!NOT_ONLY_MONTHS.contains(&word) || alone || introduced(*at) || next_to_year(*at))
    });
    let clear_year =
        (0..words.len()).find(|at| is_year(&words[*at]) && (clear_month.is_some() || alone || introduced(*at)));
    let yesterday = find(&|w| ["gestern", "yesterday"].contains(&w));
    let week = (1..words.len()).find(|i| ["woche", "week"].contains(&&*words[*i]) && LAST.contains(&&*words[i - 1]));
    let clear = clear_month.or(clear_year).or(yesterday).or(week).is_some();
    let (month, year) = if clear { (clear_month, clear_year) } else { (find(&is_month), find(&is_year)) };
    if !clear && month.or(year).is_none() {
        return Ok(None);
    }
    // Only for the local time.
    let conn = Connection::open_in_memory()?;
    let now = "SELECT CAST(strftime('%Y', 'now', 'localtime') AS INTEGER), strftime('%m', 'now', 'localtime') + 0";
    let (this_year, this_month): (i32, usize) = conn.query_row(now, [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    // "Budget 2030" is not about when the meeting was.
    let year = year.and_then(|at| Some((at, words[at].parse().ok().filter(|y| *y <= this_year)?)));
    let (mut taken, label, from, length) = if let Some(at) = month {
        let month = MONTHS.iter().position(|m| m.contains(&&*words[at])).unwrap_or_default() + 1;
        // Without a year the last one there was, which can be the one that is not over yet.
        let past = this_year - i32::from(month > this_month);
        let of = year.map_or(past, |(_, year)| year);
        let taken = [Some(at), year.map(|y| y.0)].into_iter().flatten().collect();
        (taken, format!("{} {of}", db::MONTHS[month - 1]), format!("'{of}-{month:02}-01'"), "+1 month")
    } else if let Some((at, year)) = year {
        (vec![at], year.to_string(), format!("'{year}-01-01'"), "+1 year")
    } else if let Some(at) = yesterday {
        (vec![at], "Yesterday".into(), "'now', 'localtime', 'start of day', '-1 day'".into(), "+1 day")
    } else if let Some(at) = week {
        // From Monday to Sunday.
        let from = "'now', 'localtime', 'start of day', 'weekday 0', '-13 days'";
        (vec![at - 1, at], "Last week".into(), from.into(), "+7 days")
    } else {
        return Ok(None);
    };
    let sql = format!("SELECT unixepoch({from}, 'utc') * 1000, unixepoch({from}, '{length}', 'utc') * 1000");
    let range = conn.query_row(&sql, [], |r| Ok(r.get(0)?..r.get(1)?))?;
    let named = taken.iter().map(|at| words[*at].clone()).collect();
    taken.extend(month.or(year.map(|y| y.0)).filter(|at| introduced(*at)).map(|at| at - 1));
    let mut at = 0..;
    pieces.retain(|_| !at.next().is_some_and(|at| taken.contains(&at)));
    Ok(Some((Period { label, range, words: named }, clear)))
}

/// The index knows words from three letters on. Shorter ones only narrow down what the others find.
pub fn is_long(term: &str) -> bool {
    find::folded(term).len() >= 3
}

/// What the index is asked for. It folds case and accents, but not "ß".
fn expression(term: &str) -> String {
    let all = [term.to_owned(), term.replace("ss", "ß").replace("SS", "ß"), term.replace(['ß', 'ẞ'], "ss")];
    let long = all.iter().filter(|t| t.chars().count() >= 3);
    long.map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect::<Vec<_>>().join(" OR ")
}

/// Where the terms occur in `text`, in its order.
fn marks(text: &str, terms: &[String]) -> Vec<Range<usize>> {
    let mut all: Vec<_> = terms.iter().flat_map(|t| find::hits(text, &find::folded(t))).collect();
    all.sort_by_key(|r| (r.start, r.end));
    all
}

/// Which of the terms occur, one bit each.
fn mask(text: &str, terms: &[Vec<(char, Range<usize>)>]) -> u16 {
    let text = find::folded(text);
    let has = |term: &[(char, Range<usize>)]| {
        text.windows(term.len()).any(|part| part.iter().zip(term).all(|(a, b)| a.0 == b.0))
    };
    terms.iter().enumerate().map(|(i, t)| u16::from(has(t)) << i).sum()
}

/// Where a term is in a name. The address "anna.berg@nordwind.example" is Anna Berg, also as "Berg, Anna": the calendar
/// mostly has the name alone, so the domain can't be compared.
fn in_name(name: &str, term: &[(char, Range<usize>)]) -> Option<Range<usize>> {
    if let Some(at) = word_in_name(name, term) {
        return Some(at);
    }
    let term: String = term.iter().map(|c| c.0).collect();
    if term.contains(char::is_whitespace) || !term.contains(['.', '_', '@']) {
        return None;
    }
    let words = term.split('@').next()?.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
    let mut all: Option<Range<usize>> = None;
    for word in words {
        // Addresses have no umlauts.
        let plain = word.replace("ae", "a").replace("oe", "o").replace("ue", "u");
        let at = [word, &plain].iter().find_map(|w| word_in_name(name, &find::folded(w)))?;
        all = Some(all.map_or(at.clone(), |a| a.start.min(at.start)..a.end.max(at.end)));
    }
    all
}

/// At the start of a word, as "Anna" is not Johanna, and as all of it if it is short.
fn word_in_name(name: &str, term: &[(char, Range<usize>)]) -> Option<Range<usize>> {
    let name = find::folded(name);
    let ends = |at: usize| name.get(at).is_none_or(|c| !c.0.is_alphanumeric());
    let at = name.windows(term.len().max(1)).enumerate().position(|(at, part)| {
        (at == 0 || ends(at - 1))
            && (term.len() >= 3 || ends(at + term.len()))
            && part.iter().zip(term).all(|(a, b)| a.0 == b.0)
    })?;
    Some(name[at].1.start..name.get(at + term.len() - 1)?.1.end)
}

#[derive(Default)]
struct Candidate {
    id: String,
    at_ms: i64,
    /// Terms in the title, which the row shows as well.
    title: u16,
    /// Terms in the names of guests and speakers, and those names.
    people: u16,
    names: Vec<String>,
    notes: String,
    /// Rows of the index: number, line of the transcript, terms.
    said: Vec<(i64, i64, u16)>,
    summary: Option<i64>,
}

impl Candidate {
    /// The terms the name has. It is known from now on if there are any.
    fn person(&mut self, name: String, terms: &[Vec<(char, Range<usize>)>]) -> u16 {
        let has = terms.iter().enumerate().map(|(i, t)| u16::from(in_name(&name, t).is_some()) << i).sum();
        self.people |= has;
        if has != 0 && !self.names.contains(&name) {
            self.names.push(name);
        }
        has
    }
}

/// Meetings with all terms in them, their title or the names of the people, and at least one of them not in the title.
/// First those with the most terms in one line and the people, then the newest. `stop`: nobody waits for the answer any
/// more.
pub fn run(
    conn: &Connection,
    terms: &[String],
    within: Option<Range<i64>>,
    stop: impl Fn() -> bool,
) -> Result<Vec<Found>> {
    // All queries on the same state, even if the import comes in between.
    let conn = conn.unchecked_transaction()?;
    let folded: Vec<_> = terms.iter().map(|t| find::folded(t)).collect();
    let mut all: Vec<Candidate> = Vec::new();
    let sql = format!(
        "SELECT * FROM (SELECT m.id, m.started_at_ms AS at, {}, coalesce(n.html, ''), m.attendees
         FROM meetings m LEFT JOIN notes n ON n.id = m.id
         UNION ALL SELECT id, coalesce(event_start_ms, created_at_ms), coalesce(title, event_title, ''), html, NULL
         FROM notes WHERE id NOT IN (SELECT id FROM meetings)) WHERE ?1 IS NULL OR at >= ?1 AND at < ?2",
        "coalesce(m.user_title, m.ai_title, m.event_title, m.title)"
    );
    let mut q = conn.prepare(&sql)?;
    let mut rows = q.query([within.as_ref().map(|w| w.start), within.as_ref().map(|w| w.end)])?;
    while let Some(r) = rows.next()? {
        let (title, html): (String, String) = (r.get(2)?, r.get(3)?);
        let notes = if html.is_empty() { html } else { summary::plain(&html) };
        all.push(Candidate {
            id: r.get(0)?,
            at_ms: r.get(1)?,
            title: mask(&title, &folded),
            notes,
            ..Default::default()
        });
        let guests = db::split_lines(r.get(4)?);
        let candidate = all.last_mut().into_iter();
        candidate.for_each(|c| guests.iter().filter_map(|g| names::person(g)).for_each(|n| _ = c.person(n, &folded)));
    }
    let index: HashMap<String, usize> = all.iter().enumerate().map(|(i, c)| (c.id.clone(), i)).collect();

    // Number in the index -> place in `said`, for a second term in the same line.
    let mut known: HashMap<i64, usize> = HashMap::new();
    let mut q = conn.prepare(
        "SELECT rowid, meeting_id, seq FROM search WHERE search MATCH ?1 AND kind IN ('segment', 'summary')",
    )?;
    let several = terms.len() > 1;
    for (bit, term) in terms.iter().enumerate().filter(|(_, t)| is_long(t)) {
        let mut rows = q.query([expression(term)])?;
        while let Some(r) = rows.next()? {
            let rowid: i64 = r.get(0)?;
            if rowid % 256 == 0 && stop() {
                return Ok(vec![]);
            }
            let Some(c) = index.get(r.get_ref(1)?.as_str()?).map(|i| &mut all[*i]) else { continue };
            let Some(seq) = r.get(2)? else {
                c.summary = Some(rowid);
                continue;
            };
            match known.get(&rowid) {
                Some(at) => c.said[*at].2 |= 1 << bit,
                None => {
                    if several {
                        known.insert(rowid, c.said.len());
                    }
                    c.said.push((rowid, seq, 1 << bit));
                }
            }
        }
    }
    let mut q = conn.prepare(
        "WITH p AS (SELECT meeting_id, key, name FROM speakers
                    UNION SELECT meeting_id, 'meet:' || voice, name FROM meet_lines WHERE taken)
         SELECT meeting_id, key, name FROM speaker_names UNION ALL SELECT meeting_id, key, name FROM p
         WHERE NOT EXISTS (SELECT 1 FROM speaker_names WHERE meeting_id = p.meeting_id AND key = p.key)",
    )?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        let Some(c) = index.get(r.get_ref(0)?.as_str()?).map(|i| &mut all[*i]) else { continue };
        let (key, name): (String, String) = (r.get(1)?, r.get(2)?);
        if key == db::ME || names::unnamed(&name) || !folded.iter().any(|t| in_name(&name, t).is_some()) {
            continue;
        }
        // Without those of whom everything was removed.
        let sql = format!("SELECT seq FROM {} WHERE meeting_id = ?1 AND key = ?2", db::SPOKEN);
        let mut q = conn.prepare_cached(&sql)?;
        let lines: HashSet<i64> = q.query_map([&c.id, &key], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        if !lines.is_empty() {
            let has = c.person(name, &folded);
            // Their own words come first.
            c.said.iter_mut().filter(|l| lines.contains(&l.1)).for_each(|l| l.2 |= has);
        }
    }
    let short: Vec<usize> = (0..terms.len()).filter(|i| !is_long(&terms[*i])).collect();
    // Said somewhere in the meeting, by the short terms.
    let mut elsewhere: HashMap<usize, u16> = HashMap::new();
    if !short.is_empty() {
        // ponytail: reads every line, as trigrams do not know short words. It is off the UI thread; if it ever takes
        // too long, only the lines of the candidates by `segments`.
        let wanted: u16 = short.iter().map(|i| 1 << i).sum();
        let words: Vec<_> = short.iter().map(|i| folded[*i].clone()).collect();
        let mut q = conn.prepare("SELECT rowid, meeting_id, text FROM search WHERE kind = 'segment'")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let rowid: i64 = r.get(0)?;
            if rowid % 256 == 0 && stop() {
                return Ok(vec![]);
            }
            let Some(i) = index.get(r.get_ref(1)?.as_str()?) else { continue };
            let c = &mut all[*i];
            let hit = known.get(&rowid);
            let has = elsewhere.entry(*i).or_default();
            let nothing = c.people == 0 && c.said.is_empty() && c.summary.is_none() && c.notes.is_empty();
            if hit.is_none() && (*has == wanted || nothing) {
                continue;
            }
            let m = mask(r.get_ref(2)?.as_str()?, &words);
            let m = short.iter().enumerate().map(|(at, i)| ((m >> at) & 1) << i).sum::<u16>();
            *has |= m;
            if let Some(at) = hit {
                c.said[*at].2 |= m;
            }
        }
    }

    let mut found = Vec::new();
    for (i, c) in all.iter().enumerate() {
        if stop() {
            return Ok(vec![]);
        }
        let written = match c.summary {
            None => String::new(),
            // Lines of a summary that rest on a removed passage would show it.
            Some(rowid) => match db::rest(&conn, &c.id)? {
                Some(rest) => {
                    let html: Option<String> =
                        conn.query_row("SELECT html FROM summaries WHERE meeting_id = ?1", [&c.id], |r| r.get(0))?;
                    summary::plain_without(&html.unwrap_or_default(), &rest)
                }
                None => {
                    conn.prepare_cached("SELECT text FROM search WHERE rowid = ?1")?.query_row([rowid], |r| r.get(0))?
                }
            },
        };
        let lines = |text| str::lines(text).map(|l| (l, mask(l, &folded))).filter(|(_, m)| *m != 0);
        let summary: Vec<_> = lines(&written).collect();
        let notes: Vec<_> = lines(&c.notes).collect();
        let masks = || summary.iter().chain(&notes).map(|l| l.1).chain(c.said.iter().map(|l| l.2));
        let here = masks().fold(0, |a, b| a | b);
        let everywhere = here | c.title | c.people | elsewhere.get(&i).copied().unwrap_or_default();
        if here | c.people == 0 || everywhere.count_ones() as usize != terms.len() {
            continue;
        }
        let best = masks().map(u16::count_ones).max().unwrap_or_default();
        let count = masks().filter(|m| m.count_ones() == best).count();
        let text = |lines: &[(&str, u16)]| Some(lines.iter().find(|l| l.1.count_ones() == best)?.0.trim().to_owned());
        let (spot, line) = if here == 0 {
            (Spot::People, String::new())
        } else if let Some(line) = text(&summary) {
            (Spot::Summary, line)
        } else if let Some(line) = text(&notes) {
            (Spot::Notes, line)
        } else {
            let first = c.said.iter().filter(|l| l.2.count_ones() == best).min_by_key(|l| l.1);
            let Some(line) = first.map(|(_, seq, _)| db::line(&conn, &c.id, *seq)).transpose()?.flatten() else {
                continue;
            };
            (Spot::Said { seq: line.seq, speaker: line.speaker, start_ms: line.start_ms }, line.text)
        };
        let best = masks().map(|m| (m | c.people).count_ones()).max().unwrap_or(c.people.count_ones());
        let people = c.names.clone();
        found.push((best, c.at_ms, Found { id: c.id.clone(), spot, line, count, people, at_ms: c.at_ms }));
    }
    found.sort_by_key(|(best, at, _)| std::cmp::Reverse((*best, *at)));
    Ok(found.into_iter().map(|(_, _, f)| f).collect())
}

/// Where a click on a result leads, until its text is loaded.
pub struct Seek {
    spot: Spot,
    line: String,
    terms: Vec<String>,
}

impl State {
    /// Asks for what is in the field now. What is shown stays until the answer is there.
    pub fn look_inside(&mut self) {
        let turn = self.inside.turn.fetch_add(1, Ordering::Relaxed) + 1;
        let readings = self.inside.readings.clone();
        let from_then = |r: &Reading| {
            let mut all =
                self.meetings.iter().map(|m| m.started_at_ms).chain(self.record.loose.iter().map(|l| l.at_ms));
            all.any(|at| r.includes(at))
        };
        // Only a time needs no search, as long as there is something from then.
        let all_from_then = readings.first().is_some_and(|r| r.terms.is_empty() && from_then(r));
        let long = readings.iter().any(|r| r.terms.iter().any(|t| is_long(t)));
        let dir = self.back.as_ref().map(|b| b.dir.clone()).filter(|_| long && !all_from_then);
        self.inside.looking = dir.is_some();
        let Some(dir) = dir else {
            self.inside.answers.cancel();
            return self.decide(vec![]);
        };
        let now = self.inside.turn.clone();
        self.inside.answers.request(self.query.text.clone(), move |query| {
            let search = |dir: &Path| -> Result<Vec<Vec<Found>>> {
                // Its own connection: opening a meeting must not wait for this.
                let conn = db::open_read_only(dir)?;
                let mut answers = Vec::new();
                for Reading { terms, period } in readings {
                    let within = period.map(|p| p.range);
                    let stop = || now.load(Ordering::Relaxed) != turn;
                    let found = if terms.is_empty() { vec![] } else { run(&conn, &terms, within, stop)? };
                    let enough = !found.is_empty();
                    answers.push(found);
                    if enough {
                        break;
                    }
                }
                Ok(answers)
            };
            (query, search(&dir).map_err(|e| e.to_string()))
        });
    }

    /// The field changed. What no longer fits goes at once, the rest is shown right away with the new marks.
    pub fn narrow(&mut self) {
        let inside = &mut self.inside;
        let readings = readings(&self.query.text, &mut inside.choice);
        // Until the answer is there, words for a time stay what they are, and new ones are words.
        let same = readings.iter().find(|r| r.period.is_some() == inside.now.period.is_some());
        inside.now = same.unwrap_or(&readings[0]).clone();
        inside.offer &= readings.len() > 1;
        inside.decided &= inside.readings == readings;
        inside.found.retain(|f| readings.iter().any(|r| r.fits(f)));
        inside.readings = readings;
        inside.all = false;
    }

    /// The first way to read the field that finds something in the titles or in `answers` counts.
    fn decide(&mut self, answers: Vec<Vec<Found>>) {
        // The list still stands for the old results.
        let chosen = self.chosen_id();
        self.inside.decided = true;
        let mut answers = answers.into_iter();
        let readings = self.inside.readings.clone();
        // If there is nothing at all, it ends with the first.
        for (i, reading) in readings.iter().enumerate().chain(readings.first().map(|r| (0, r))) {
            self.inside.now = reading.clone();
            self.inside.found = answers.next().unwrap_or_default();
            self.filter();
            if self.ids().next().is_some() {
                self.inside.offer = i + 1 < readings.len() && reading.period.is_none();
                break;
            }
            self.inside.offer = false;
        }
        let first = self.ids().next().map(|_| 0);
        self.cursor = chosen.and_then(|id| self.position(&id)).or(first);
    }

    /// The user says whether the words for a time are one.
    fn choose_period(&mut self, time: bool, tx: &mut Tx) {
        let Some(period) = self.inside.readings.iter().find_map(|r| r.period.as_ref()) else { return };
        self.inside.choice = Some((period.words.clone(), time));
        self.query_changed(tx);
        self.focus_search(tx);
    }

    /// Takes the answer in. Titles and the row chosen stay where they are.
    pub fn looked_inside(&mut self, tx: &mut Tx) -> bool {
        let answer = self.inside.answers.take().filter(|(query, _)| *query == self.query.text);
        let Some((_, answers)) = answer else { return false };
        tx.instant();
        self.inside.looking = false;
        match answers {
            Ok(answers) => self.decide(answers),
            Err(e) => self.failed(format!("The search in your meetings didn’t work: {e}"), tx),
        }
        true
    }

    /// Opens a row of the list, a result right at its place.
    pub fn open_row(&mut self, id: String, tx: &mut Tx) {
        if id == ALL {
            tx.instant();
            self.inside.all = true;
            return self.filter();
        }
        let found = self.searching().then(|| self.shown_inside().find(|f| f.id == id).cloned()).flatten();
        self.open(id, None, tx);
        let (Some(found), Some(open)) = (found, &mut self.open) else { return };
        if found.spot == Spot::People {
            return;
        }
        let said = matches!(found.spot, Spot::Said { .. });
        if !said {
            open.wanted = Some(found.spot == Spot::Notes);
        }
        open.seek = Some(Seek { spot: found.spot, line: found.line, terms: self.inside.now.terms.clone() });
        if said || !self.roomy() {
            self.transcript_open = said;
        }
        self.arrive(false, tx);
    }

    /// The results in the list; titles that match are above and not repeated.
    fn shown_inside(&self) -> impl Iterator<Item = &Found> {
        self.results()
    }

    /// Shows the place a result stands for, once its text is there. `written`: the summary or the notes are.
    pub fn arrive(&mut self, written: bool, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let Some(seek) = &open.seek else { return };
        if let Spot::Said { seq, .. } = seek.spot {
            if open.transcript.is_some() {
                let found = seek.terms.iter().filter(|t| !find::hits(&seek.line, &find::folded(t)).is_empty());
                let word = found.max_by_key(|t| t.chars().count()).cloned();
                open.seek = None;
                self.find_word(word.unwrap_or_default(), seq, tx);
            }
        } else if written && let Some(seek) = open.seek.take() {
            open.show_line(&seek.line, |line| marks(line, &seek.terms), tx);
        }
    }
}

/// Part of a long line in which the first mark is in view.
fn excerpt(line: &str, terms: &[String]) -> String {
    const BEFORE: usize = 28;
    let first = marks(line, terms).first().map_or(0, |r| r.start);
    let before = line[..first].chars().count();
    if before <= BEFORE {
        return line.to_owned();
    }
    let from = line.char_indices().nth(before - BEFORE).map_or(0, |(at, _)| at);
    // From the next word on, unless that is the hit.
    let from = line[from..first].find(' ').map_or(from, |at| from + at + 1);
    format!("…{}", &line[from..])
}

/// A meeting in which something was found: title, date and the line.
pub fn result(s: &State, found: &Found, chosen: bool, axis: Axis, k: &Kit) -> El {
    let terms = &s.inside.now.terms;
    let line = excerpt(&found.line, terms);
    let color = tones(k).hit;
    let marked = marks(&line, terms).into_iter().map(|r| TextHighlight::new(r, color).color(k.c.text_base));
    let folded: Vec<_> = terms.iter().map(|t| find::folded(t)).collect();
    let speaker = match &found.spot {
        Spot::Said { speaker, .. } => speaker.as_str(),
        _ => "",
    };
    // Who says the line stands before it already.
    let others: Vec<&str> = found.people.iter().map(String::as_str).filter(|n| *n != speaker).collect();
    let alone = found.spot == Spot::People;
    let people = (!others.is_empty()).then(|| {
        let mut label = String::from("with ");
        let mut marked = Vec::new();
        for (i, name) in others.iter().enumerate() {
            label += if i > 0 { ", " } else { "" };
            let at = label.len();
            marked.extend(folded.iter().filter_map(|t| in_name(name, t)).map(|r| r.start + at..r.end + at));
            label += name;
        }
        marked.sort_by_key(|r| r.start);
        // The line gives way, not the name.
        let whole = label.chars().count() <= 24;
        let label = text(label).font(k.ty.ui_medium).color(k.c.text_muted);
        let label = match alone {
            true => label.truncate().shrink(),
            false if whole => label,
            false => label.truncate().min_w(100.0).max_w(180.0),
        };
        label
            .text_highlights(marked.into_iter().map(|r| TextHighlight::new(r, color).color(k.c.text_base)))
            .key("people")
    });
    let who = match &found.spot {
        Spot::Said { speaker, start_ms, .. } => Some(format!("{speaker} {}", clock(*start_ms))),
        _ => None,
    };
    let said = text(line).font(FACTS).color(k.c.text_muted).truncate().shrink();
    let more = (found.count > 1).then(|| {
        text(format!("+{}", found.count - 1))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .label(format!("{} more places", found.count - 1))
            .key("more")
    });
    let facts = row()
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .center_y()
        .children(who.map(|who| {
            let marked: Vec<_> = folded.iter().filter_map(|t| in_name(speaker, t)).collect();
            let who = text(who).font(k.ty.ui_medium).color(k.c.text_muted).key("who");
            who.text_highlights(marked.into_iter().map(|r| TextHighlight::new(r, color).color(k.c.text_base)))
        }))
        .children((!alone).then(|| said.text_highlights(marked).key("line")))
        .children(people)
        .children(more);
    let id = found.id.clone();
    let press = move |s: &mut State, tx: &mut Tx| s.row_pressed(id.clone(), tx);
    let m = s.meetings.iter().find(|m| m.id == found.id);
    let l = s.record.loose.iter().find(|l| l.id == found.id);
    let Some(day) = m.map(|m| &m.day).or(l.map(|l| &l.day)) else { return row() };
    // Narrow, there is no room for it left of the axis.
    let day = if axis.narrow { short_day(day, false) } else { short_day(day, true) };
    let (when, facts) = if axis.narrow {
        let day = text(format!("{day} ·")).font(FACTS).color(k.c.text_muted).nowrap().key("day");
        ("", row().w_full().min_w(0.0).gap(4.0).center_y().child(day).child(facts.shrink()))
    } else {
        (&*day, facts)
    };
    match (m, l) {
        (Some(m), _) => {
            let folder = manage::folder_of(s, m, chosen, axis, k);
            let line = list_row(when, m.title.clone(), Some(facts), Some(folder), chosen, axis, k);
            manage::row_actions(line.on_press(press), m)
        }
        (_, Some(l)) => list_row(when, record::loose_title(l), Some(facts), None, chosen, axis, k).on_press(press),
        _ => row(),
    }
}

/// The time the field stands for; a click makes the words for it ordinary ones. If they are, but could be a time, the
/// same the other way round.
pub fn chip(s: &State, k: &Kit) -> Option<El> {
    let on = s.inside.now.period.is_some();
    let offered = || s.inside.readings.iter().find_map(|r| r.period.as_ref()).filter(|_| s.inside.offer);
    let label = &s.inside.now.period.as_ref().or_else(offered)?.label;
    let content = if on {
        row()
            .child(text(label.clone()).font(k.ty.ui).color(k.c.text_base))
            .child(icon(&glyphs::CLOSE, 12.0).color(k.c.icon_muted))
    } else {
        row().child(text(format!("Only {label}")).font(k.ty.ui).color(k.c.text_muted))
    };
    let name = if on { format!("Only {label}, remove") } else { format!("Only {label}") };
    let chip = pressed_chip(content, on, k).label(name).key(PERIOD);
    Some(chip.on_press(move |s: &mut State, tx: &mut Tx| s.choose_period(!on, tx)))
}

/// The row that shows the results that are left out.
pub fn all_row(count: usize, chosen: bool, k: &Kit) -> El {
    let label = text(format!("Show all {count}")).font(k.ty.ui_medium).color(k.c.text_muted);
    pressable(row(), chosen, k)
        .w_full()
        .py(9.0)
        .child(label)
        .on_press(|s: &mut State, tx: &mut Tx| s.open_row(ALL.into(), tx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewSegment;
    use crate::ui::tests::{opened, wait};
    use crate::{spelling, trash};
    use rune::{Key, KeyEvent, Mods, Runtime};
    use std::time::Instant;

    fn meeting(conn: &mut Connection, id: &str, title: &str, at: i64, lines: &[&str]) {
        let segments = (0..).zip(lines).map(|(i, line)| NewSegment {
            source: if i % 2 == 0 { "microphone" } else { "system" },
            speaker: None,
            start_ms: i * 9_000,
            end_ms: i * 9_000 + 5_000,
            text: (*line).into(),
        });
        let new = db::tests::meeting(id, at);
        db::save(conn, &db::NewMeeting { title: title.into(), segments: segments.collect(), ..new }).unwrap();
    }

    fn summarized(conn: &mut Connection, id: &str, html: &str) {
        db::begin_summary(conn, id, 1).unwrap();
        db::finish_summary(conn, id, html, None, "", false, None).unwrap();
    }

    /// Meeting, line and number of places.
    fn search(conn: &Connection, query: &str) -> Vec<(String, String, usize)> {
        let found = run(conn, &terms(pieces(query)), None, || false).unwrap();
        found.into_iter().map(|f| (f.id, f.line, f.count)).collect()
    }

    fn ids(conn: &Connection, query: &str) -> Vec<String> {
        search(conn, query).into_iter().map(|f| f.0).collect()
    }

    #[test]
    fn a_word_of_nothing_but_an_accent_is_none() {
        assert_eq!(terms(pieces("pumpe \u{301} \"\u{301}\"")), ["pumpe"]);
    }

    #[test]
    fn words_are_found_wherever_they_were_said_or_written() {
        let dir = crate::hex::tests::temp_dir("inside");
        let mut conn = db::open(&dir).unwrap();
        let garden = ["Guten Morgen", "Die Kürbisse wachsen", "Der Preisnachlass steht", "Straße \"am Fluss\" 5%"];
        meeting(&mut conn, "garden", "Garden", 3_000, &garden);
        meeting(
            &mut conn,
            "well",
            "Brunnen Müller",
            2_000,
            &["Der Nachlass", "Die Pumpe", "Noch ein Nachlass", "KI hilft"],
        );
        summarized(&mut conn, "garden", "<h3>Beete</h3><p>Kürbisse in die Beete am Hang</p>");
        crate::live::save_notes(&conn, "well", "<p>Pumpe <b>am Hang</b> prüfen</p>").unwrap();
        crate::live::save_notes(&conn, "draft-1", "<p>Zaun am Hang</p>").unwrap();

        // Parts of words, without accents and case, "ß" either way; the summary before the transcript.
        assert_eq!(
            search(&conn, "nachlass"),
            [("garden".into(), "Der Preisnachlass steht".into(), 1), ("well".into(), "Der Nachlass".into(), 2)]
        );
        assert_eq!(search(&conn, "KURBIS"), [("garden".into(), "Kürbisse in die Beete am Hang".into(), 2)]);
        assert_eq!([ids(&conn, "strasse"), ids(&conn, "Straße")], [["garden"], ["garden"]]);
        assert_eq!(ids(&conn, "hang"), ["draft-1", "garden", "well"], "notes as well, also without a meeting");
        // All words, wherever in the meeting; the line has as many as possible.
        assert_eq!(search(&conn, "pumpe hang"), [("well".into(), "Pumpe am Hang prüfen".into(), 1)]);
        assert_eq!(ids(&conn, "müller pumpe"), ["well"], "the title counts along");
        assert!(ids(&conn, "müller garden").is_empty() && ids(&conn, "müller").is_empty(), "but not on its own");
        assert_eq!(ids(&conn, "nachlass ki"), ["well"], "short words narrow it down");
        assert!(ids(&conn, "nachlass xy").is_empty());
        // In quotes as it is.
        assert_eq!(ids(&conn, "\"die pumpe\""), ["well"]);
        assert!(ids(&conn, "„pumpe die“").is_empty());
        assert_eq!(ids(&conn, "\"am fl"), ["garden"], "still being typed");
        for query in ["\"", "\"\"", "AND", "NEAR(", "a*b:c^", "'; --", "(((", "steht*", "{} - +"] {
            assert!(ids(&conn, query).is_empty(), "{query}");
        }
        assert_eq!(ids(&conn, "5% straße"), ["garden"]);

        // What was removed or deleted is not found, corrected names are.
        spelling::correct(&mut conn, "well", "Pumpe", "Pompe").unwrap();
        assert_eq!(search(&conn, "pompe")[0].1, "Die Pompe");
        let version = db::transcript(&conn, "garden").unwrap().version;
        let html = format!("<p>Kürbisse in die Beete am Hang <span data-pill=\"q{version}:0:1\">x</span></p>");
        conn.execute("UPDATE summaries SET html = ?1 WHERE meeting_id = 'garden'", [html]).unwrap();
        assert_eq!(ids(&conn, "kürbis"), ["garden"]);
        trash::remove_lines(&mut conn, "garden", version, &[1], 1).unwrap();
        assert!(ids(&conn, "kürbis").is_empty(), "nor what the summary made of it");
        trash::delete(&mut conn, &["well".into(), "draft-1".into()], 2).unwrap();
        assert!(ids(&conn, "hang").is_empty());
    }

    #[test]
    fn people_count_along_with_the_words() {
        let dir = crate::hex::tests::temp_dir("inside-people");
        let mut conn = db::open(&dir).unwrap();
        let guests = |conn: &Connection, id: &str, guests: &str| {
            conn.execute("UPDATE meetings SET attendees = ?2 WHERE id = ?1", [id, guests]).unwrap();
        };
        meeting(&mut conn, "guest", "Angebot", 4_000, &["Der Preis steht", "KI kommt später"]);
        guests(&conn, "guest", "Johanna Lind\nanna.berg@nordwind.example");
        let lines = ["Der Preis ist hoch", "Gut", "Welcher Preis", "Der Preis bleibt"];
        meeting(&mut conn, "speaker", "Runde", 3_000, &lines);
        db::rename_speaker(&conn, "speaker", db::OTHERS, "Anna").unwrap();
        meeting(&mut conn, "said", "Plan", 2_000, &["Anna will den Preis wissen"]);
        meeting(&mut conn, "neither", "Preis", 1_000, &["Der Preis steht", "Johanna"]);
        guests(&conn, "neither", "Johanna Lind");

        let look = |query: &str| run(&conn, &terms(pieces(query)), None, || false).unwrap();
        let found = look("anna preis");
        let of = |id: &str| found.iter().find(|f| f.id == id).unwrap();
        assert_eq!(ids(&conn, "anna preis"), ["guest", "speaker", "said", "neither"]);
        assert_eq!((&*of("guest").line, &of("guest").people), ("Der Preis steht", &vec!["Anna Berg".to_owned()]));
        assert_eq!((&*of("speaker").line, of("speaker").count), ("Der Preis bleibt", 1), "Anna's own words first");
        assert_eq!(of("speaker").spot, Spot::Said { seq: 3, speaker: "Anna".into(), start_ms: 27_000 });
        assert!(of("said").people.is_empty() && of("neither").people.is_empty(), "Johanna is not Anna");
        // On their own and with the title.
        for query in ["berg", "berg angebot", "\"anna berg\""] {
            let found = look(query);
            assert_eq!((&*found[0].id, &found[0].spot, found.len()), ("guest", &Spot::People, 1), "{query}");
        }
        assert_eq!(ids(&conn, "berg ki"), ["guest"]);
        // By address, however the calendar writes the name.
        guests(&conn, "said", "Müller, Lena");
        for query in ["lena.mueller", "lena.mueller@nordwind.example", "Lena.Müller", "lena.", "mueller_lena"] {
            let found = look(query);
            assert_eq!((found.len(), &*found[0].id, &*found[0].people), (1, "said", &["Müller, Lena".to_owned()][..]));
        }
        for query in ["lena.berg", "ena.mueller", "@nordwind.example", "."] {
            assert!(ids(&conn, query).is_empty(), "{query}");
        }
        guests(&conn, "said", "");
        assert!(ids(&conn, "berg jo").is_empty(), "short ones only as a whole name");
        assert!(ids(&conn, "nordwind").is_empty() && ids(&conn, "others preis").is_empty());

        // With names from Meet, once they are taken.
        let sql = "INSERT INTO meet_lines (meeting_id, start_ms, end_ms, voice, name)
                   SELECT meeting_id, start_ms, end_ms, 1, 'Carla' FROM segments WHERE meeting_id = 'neither' AND seq = 1";
        conn.execute(sql, []).unwrap();
        assert!(ids(&conn, "carla").is_empty());
        crate::voices::take(&conn, "neither", &crate::voices::offer(&conn, "neither").unwrap()).unwrap();
        assert_eq!(look("carla")[0].people, ["Carla"]);
        assert_eq!(look("carla johanna")[0].spot, Spot::Said { seq: 1, speaker: "Carla".into(), start_ms: 9_000 });

        // Nobody is left who said something.
        let version = db::transcript(&conn, "speaker").unwrap().version;
        trash::remove_lines(&mut conn, "speaker", version, &[1, 3], 1).unwrap();
        assert_eq!(ids(&conn, "anna preis"), ["guest", "said", "neither"]);
        trash::delete(&mut conn, &["guest".into()], 2).unwrap();
        assert!(ids(&conn, "berg").is_empty());
    }

    #[test]
    fn words_say_when_it_was() {
        let conn = Connection::open_in_memory().unwrap();
        let sql = |sql: &str| conn.query_row(&format!("SELECT {sql}"), [], |r| r.get::<_, String>(0)).unwrap();
        let reading = |r: Reading| {
            let day = |ms: i64| sql(&format!("datetime({ms} / 1000, 'unixepoch', 'localtime')"));
            (r.terms.join(" "), r.period.map(|p| (p.label, day(p.range.start), day(p.range.end))))
        };
        // The likelier one.
        let read = |query: &str| reading(readings(query, &mut None).remove(0));
        let of = |rest: &str, label: &str, from: &str, to: &str| {
            (rest.to_owned(), Some((label.to_owned(), format!("{from} 00:00:00"), format!("{to} 00:00:00"))))
        };
        let october = of("anna preis", "October 2025", "2025-10-01", "2025-11-01");
        for query in ["anna Oktober 2025 preis", "2025 anna im october, preis", "anna letzten OKTOBER preis 2025"] {
            assert_eq!(read(query), october, "{query}");
        }
        assert_eq!(read("märz 2024"), of("", "March 2024", "2024-03-01", "2024-04-01"));
        assert_eq!(read("2025?"), of("", "2025", "2025-01-01", "2026-01-01"));
        let [today, yesterday] = ["0", "-1"].map(|n| sql(&format!("date('now', 'localtime', '{n} days')")));
        for query in ["gestern", "Yesterday"] {
            assert_eq!(read(query), of("", "Yesterday", &yesterday, &today));
        }
        for query in ["preis letzte Woche", "last week preis"] {
            let (rest, period) = read(query);
            let (label, from, to) = period.unwrap();
            assert_eq!((&*rest, &*label), ("preis", "Last week"));
            let week = format!("strftime('%w', '{from}') = '1' AND julianday('{to}') - julianday('{from}') = 7");
            assert_eq!(sql(&format!("iif({week}, 'whole', '{from} {to}')")), "whole");
            assert!(*to <= *today && sql(&format!("date('{to}', '+7 days')")) > today, "{from} {to}");
        }
        // Without a year it is the last one, this month included.
        let (_, period) = read("august");
        let (_, from, _) = period.unwrap();
        assert!(*from <= *today && sql(&format!("date('{from}', '+1 year')")) > today);
        for query in [
            "\"oktober\" maier",
            "mai preis",
            "budget 2999",
            "Budget 2025",
            "2025 Budget",
            "we may order",
            "May I ask",
            "August Müller",
            "Anna Mai",
            "version 20255 nächste woche",
        ] {
            assert_eq!(read(query), (query.replace('"', ""), None));
        }
        for query in ["we may order in May 2025", "we may order May 2025", "2025 May we may order"] {
            assert_eq!(read(query), of("we may order", "May 2025", "2025-05-01", "2025-06-01"), "{query}");
        }
        assert_eq!(read("budget in 2025"), of("budget", "2025", "2025-01-01", "2026-01-01"));
        for (query, rest) in [("may", ""), ("last may", ""), ("anna im august", "anna"), ("preis oktober", "preis")] {
            let (terms, period) = read(query);
            assert!(terms == rest && period.is_some(), "{query}");
        }
        // The other one is there as well, unless the user has chosen.
        for (query, rest, label) in [("budget 2025", "budget", "2025"), ("mai 2025 budget", "budget", "May 2025")] {
            let both = readings(query, &mut None);
            assert_eq!(both.len(), 2, "{query}");
            let (time, word) = both.into_iter().partition::<Vec<_>, _>(|r| r.period.is_some());
            assert_eq!((&*word[0].terms.join(" "), &*time[0].terms.join(" ")), (query, rest));
            let period = time[0].period.as_ref().unwrap();
            assert_eq!(period.label, label);
            for choice in [true, false] {
                let one = readings(query, &mut Some((period.words.clone(), choice)));
                assert_eq!(one, if choice { time.clone() } else { word.clone() });
            }
        }
        assert_eq!(readings("budget 2999", &mut None).len(), 1);
    }

    #[test]
    fn the_time_can_be_taken_away() {
        let (mut rt, dir, _say) = opened("inside-when", "Pumpe");
        let mut conn = db::open(&dir).unwrap();
        // Noon in UTC on October 5, 2025 and September 5, 2025.
        let [october, september] = [1_759_665_600_000, 1_757_073_600_000];
        meeting(&mut conn, "o1", "Pumpe Hof", october, &["Gut"]);
        meeting(&mut conn, "o2", "Hof", october + 1, &["Die Pumpe"]);
        meeting(&mut conn, "s1", "Pumpe Beet", september, &["Pumpe seit Oktober 2025"]);
        rt.update(|s, tx| {
            s.back(tx);
            s.reload();
        });
        wait(&mut rt, |s| s.meetings.len() == 5);
        let look = |rt: &mut Runtime<State>, query: &str| {
            rt.update(|s, tx| {
                s.query = rune::TextEdit::new(query);
                s.query_changed(tx);
            });
            rt.frame(1.0 / 60.0);
        };
        let list = |s: &State| s.ids().map(str::to_owned).collect::<Vec<_>>();
        look(&mut rt, "pumpe");
        look(&mut rt, "pumpe oktober 2025");
        assert_eq!((list(&rt.state), rt.state.inside.looking), (vec!["o1".into()], true), "titles at once");
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!(list(&rt.state), ["o1", "o2"]);
        assert!(rt.find(PERIOD).is_some());
        // Only the time: all of it, without waiting.
        look(&mut rt, "oktober 2025");
        assert_eq!((list(&rt.state), rt.state.inside.looking), (vec!["o2".into(), "o1".into()], false));
        // Nothing there, but the way back is.
        look(&mut rt, "beet november 2025");
        wait(&mut rt, |s| !s.inside.looking);
        rt.frame(1.0 / 60.0);
        assert!(list(&rt.state).is_empty() && rt.find(PERIOD).is_some());
        // Nothing from then, but somebody said it. Also without another word.
        look(&mut rt, "beet oktober 2025");
        wait(&mut rt, |s| !s.inside.looking);
        rt.frame(1.0 / 60.0);
        assert!(list(&rt.state) == ["s1"] && rt.find(PERIOD).is_none());
        rt.update(|s, _| s.reload());
        rt.state.back.as_ref().unwrap().store.flush();
        rt.frame(1.0 / 60.0);
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!(list(&rt.state), ["s1"], "stays so when the list is read again");
        meeting(&mut conn, "s2", "Zaun", september, &["Bis März 2024"]);
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.meetings.len() == 6);
        look(&mut rt, "märz 2024");
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!(list(&rt.state), ["s2"]);

        look(&mut rt, "pumpe oktober 2025");
        rt.update(|s, tx| s.choose_period(false, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find(PERIOD).is_none() && rt.state.query.text == "pumpe oktober 2025");
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!(list(&rt.state), ["s1"], "it is a word now");
        look(&mut rt, "pumpe");
        look(&mut rt, "pumpe oktober 2025");
        wait(&mut rt, |s| !s.inside.looking);
        rt.frame(1.0 / 60.0);
        assert!(rt.find(PERIOD).is_some(), "only as long as it was there");
    }

    /// After every key: what was there and is there with the answer never goes in between, and neither does the time.
    #[test]
    fn typing_a_time_does_not_flicker() {
        let (mut rt, dir, _say) = opened("inside-typing", "Text");
        rt.update(|s, tx| s.back(tx));
        let mut conn = db::open(&dir).unwrap();
        // Noon in UTC: October 5, September 5 and May 5, 2025; May 5, 2024.
        let [october, september, may, before] =
            [1_759_665_600_000, 1_757_073_600_000, 1_746_446_400_000, 1_714_910_400_000];
        meeting(&mut conn, "o1", "Zaun", october, &["Preis für Holz"]);
        meeting(&mut conn, "s1", "Beet", september, &["Das Beet kommt im Oktober 2025 dran"]);
        meeting(&mut conn, "y5", "Planung", may, &["Das Budget reicht, sagt Anna"]);
        meeting(&mut conn, "y4", "Budget", before, &["Reicht das"]);
        meeting(&mut conn, "a1", "Umzug", october, &["August Müller packt"]);
        meeting(&mut conn, "a2", "Hof", 1_754_395_200_000, &["Frau Müller"]);
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.meetings.len() == 8);
        let list = |s: &State| s.ids().map(str::to_owned).collect::<Vec<_>>();
        let time = |s: &State| s.inside.now.period.as_ref().map(|p| p.label.clone());
        for (query, ids, period) in [
            ("budget mai 2025", &["y5"][..], Some("May 2025")),
            ("budget 2025", &["y5"], Some("2025")),
            ("2025 budget", &["y5"], Some("2025")),
            ("budget im mai 2024", &["y4"], Some("May 2024")),
            ("beet oktober 2025 dran", &["s1"], None),
            ("müller august 2025", &["a2"], Some("August 2025")),
            ("august müller", &["a1"], None),
            ("august müller packt", &["a1"], None),
        ] {
            let mut last = String::new();
            for part in query.char_indices().map(|(i, c)| &query[..i + c.len_utf8()]) {
                let before = (list(&rt.state), time(&rt.state), rt.state.chosen_id());
                let words = |q: &str| super::period(&mut pieces(q)).unwrap();
                // A time alone needs no search.
                let same = words(part).is_some() && !["mai", "2025", "august"].contains(&part.trim());
                rt.update(|s, tx| {
                    s.query = rune::TextEdit::new(part);
                    s.query_changed(tx);
                });
                rt.frame(1.0 / 60.0);
                let (at_once, shown) = (list(&rt.state), time(&rt.state));
                wait(&mut rt, |s| !s.inside.looking);
                rt.frame(1.0 / 60.0);
                let (then, chosen) = (list(&rt.state), rt.state.chosen_id());
                let gone: Vec<_> = before.0.iter().filter(|id| then.contains(id) && !at_once.contains(id)).collect();
                assert!(gone.is_empty(), "{part}: {gone:?} went and came back");
                assert!(!same || shown.is_some() == before.1.is_some(), "{part}: the time changed before the answer");
                if !last.is_empty() && before.2.as_ref().is_some_and(|id| then.contains(id)) {
                    assert_eq!(chosen, before.2, "{part}: another row is chosen");
                }
                last = part.into();
            }
            assert_eq!(
                (list(&rt.state), time(&rt.state).as_deref()),
                (ids.iter().map(|s| (*s).into()).collect(), period),
                "{query}"
            );
            assert_eq!(rt.find(PERIOD).is_some(), period.is_some() || query.starts_with("august"), "{query}");
        }
        // The other way to read it is one click away, and back.
        rt.update(|s, tx| s.choose_period(true, tx));
        wait(&mut rt, |s| !s.inside.looking);
        assert!(time(&rt.state).unwrap().starts_with("August"));
        rt.update(|s, tx| s.choose_period(false, tx));
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!((list(&rt.state), time(&rt.state)), (vec!["a1".to_owned()], None));
        // What fits either way stays from the start, in the titles and below.
        for (year, id) in [("2025", "y5"), ("2024", "y4")] {
            for query in ["budget".to_owned(), format!("budget {year}")] {
                rt.update(|s, tx| {
                    s.query = rune::TextEdit::new(&*query);
                    s.query_changed(tx);
                });
                assert!(query == "budget" || list(&rt.state) == [id], "{query}");
                wait(&mut rt, |s| !s.inside.looking);
            }
            assert_eq!((list(&rt.state), time(&rt.state).as_deref()), (vec![id.to_owned()], Some(year)));
        }
    }

    #[test]
    fn results_come_in_below_the_titles_and_open_at_their_place() {
        let (mut rt, dir, _say) = opened("inside-ui", "Erste Zeile</p><p>Die Pumpe tropft");
        let mut conn = db::open(&dir).unwrap();
        meeting(&mut conn, "m3", "Pumpe", 1_767_240_000_000, &["Gut"]);
        meeting(&mut conn, "m4", "Brunnen", 1_767_230_000_000, &["Gut", "Eine Pumpe", "Nein", "Noch eine Pumpe"]);
        crate::live::save_notes(&conn, "draft-9", "<p>Titel</p><p>Pumpe holen</p>").unwrap();
        for i in 10..16 {
            meeting(&mut conn, &format!("m{i}"), "Regal", 1_767_000_000_000 + i, &["Leiter und Leiter"]);
        }
        rt.update(|s, tx| {
            s.back(tx);
            s.reload();
        });
        wait(&mut rt, |s| s.meetings.len() == 10);
        let key = |rt: &mut Runtime<State>, key: Key, cmd| {
            rt.key(KeyEvent { key, mods: Mods { cmd, ..Default::default() } });
            rt.frame(1.0 / 60.0);
        };
        let list = |s: &State| s.ids().map(str::to_owned).collect::<Vec<_>>();
        key(&mut rt, Key::Command('k'), true);
        rt.frame(1.0 / 60.0);
        key(&mut rt, Key::Text("pu".into()), false);
        assert_eq!((list(&rt.state), rt.state.inside.looking), (vec!["m3".into()], false), "titles only");
        key(&mut rt, Key::Text("mpe".into()), false);
        assert_eq!((list(&rt.state), rt.state.inside.looking), (vec!["m3".into()], true), "titles do not wait");
        // Too short again: nothing may be left of what was found.
        wait(&mut rt, |s| !s.inside.looking);
        (0..3).for_each(|_| key(&mut rt, Key::Backspace, false));
        assert_eq!(list(&rt.state), ["m3"]);
        key(&mut rt, Key::Text("mpe".into()), false);
        let title = rt.find("m3").unwrap();
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!(list(&rt.state), ["m3", "draft-9", "m1", "m2", "m4"]);
        assert_eq!((rt.find("m3").unwrap(), rt.state.cursor), (title, Some(0)), "nothing moves");
        // What still fits stays, without waiting.
        key(&mut rt, Key::Text(" n".into()), false);
        assert_eq!(list(&rt.state), ["draft-9", "m4"]);
        key(&mut rt, Key::Backspace, false);
        key(&mut rt, Key::Backspace, false);
        wait(&mut rt, |s| list(s).len() == 5 && !s.inside.looking);
        // Fewer results than the row chosen has a number.
        (0..4).for_each(|_| key(&mut rt, Key::Down, false));
        rt.update(|s, tx| s.delete(vec!["m2".into(), "m4".into()], tx));
        rt.update(|s, _| s.look_inside());
        wait(&mut rt, |s| list(s).len() == 3 && !s.inside.looking);
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| list(s).len() == 5 && !s.inside.looking);
        rt.update(|s, _| s.cursor = Some(0));

        // The transcript with its search at the first hit.
        (0..4).for_each(|_| key(&mut rt, Key::Down, false));
        key(&mut rt, Key::Enter, false);
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.id == "m4" && o.find.is_some()));
        assert!(rt.state.transcript_open && rt.state.open.as_ref().unwrap().find.as_ref().unwrap().has_hits());
        key(&mut rt, Key::Escape, false);
        key(&mut rt, Key::Escape, false);
        assert_eq!((rt.state.open.is_none(), rt.state.chosen_id().as_deref()), (true, Some("m4")), "back in the list");
        // The line in the summary and in the notes.
        for (id, line) in [("m1", "Die Pumpe tropft"), ("draft-9", "Pumpe holen")] {
            rt.update(|s, tx| s.open_row(id.into(), tx));
            wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.is_lit(line)));
            rt.update(|s, tx| s.back(tx));
        }

        // Only a few at first.
        rt.update(|s, tx| {
            s.query = rune::TextEdit::new("leiter");
            s.query_changed(tx);
        });
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!(list(&rt.state).len(), SHOWN + 1);
        rt.update(|s, _| s.cursor = Some(SHOWN));
        rt.update(|s, tx| s.open_row(s.chosen_id().unwrap(), tx));
        assert_eq!((list(&rt.state).len(), rt.state.open.is_none()), (6, true));
        // Deleted ones go at once.
        rt.update(|s, tx| s.delete(vec!["m15".into()], tx));
        assert_eq!(list(&rt.state).len(), 5);
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| list(s).len() == 6);
    }

    #[test]
    fn the_list_never_points_at_results_that_are_gone() {
        let (mut rt, dir, _say) = opened("inside-gone", "Pumpe");
        let mut conn = db::open(&dir).unwrap();
        for i in 10..13 {
            meeting(&mut conn, &format!("m{i}"), "Regal", 1_767_000_000_000 + i, &["Leiter"]);
        }
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.meetings.len() == 5);
        let look = |rt: &mut Runtime<State>, query: &str| {
            rt.update(|s, tx| {
                s.query = rune::TextEdit::new(query);
                s.query_changed(tx);
            });
        };
        look(&mut rt, "leiter");
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!(rt.state.ids().count(), 3);

        // The answer has fewer results than the list, and the last row is chosen.
        rt.update(|s, _| {
            let more = Found { id: "m1".into(), ..s.inside.found[0].clone() };
            s.inside.found.push(more);
            s.filter();
            s.cursor = Some(3);
            assert_eq!(s.chosen_id().as_deref(), Some("m1"));
            s.look_inside();
        });
        wait(&mut rt, |s| !s.inside.looking);
        assert_eq!((rt.state.ids().count(), rt.state.cursor), (3, Some(0)));

        // One letter is too short to look for, although the results shown contain it.
        look(&mut rt, "t");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.ids().any(|id| id == "m10"));
    }

    /// Creates a database with 1000 made-up meetings of 300 lines each in MEETY_SEARCH_TEST and measures:
    /// `CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true MEETY_SEARCH_TEST=/tmp/x cargo test --release -- --ignored
    /// --nocapture search_times`
    #[test]
    #[ignore]
    fn search_times() {
        let dir = std::path::PathBuf::from(std::env::var_os("MEETY_SEARCH_TEST").unwrap());
        let mut conn = db::open(&dir).unwrap();
        let vocabulary: Vec<&str> = include_str!("../README.md").split_whitespace().collect();
        let mut state = 7_u64;
        let mut line = || {
            let pick = |_| {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                vocabulary[(state >> 33) as usize % vocabulary.len()]
            };
            (0..14).map(pick).collect::<Vec<_>>().join(" ")
        };
        if db::meetings(&conn).unwrap().is_empty() {
            conn.execute_batch("PRAGMA synchronous = OFF").unwrap();
            for m in 0..1000 {
                let lines: Vec<String> = (0..300).map(|_| line()).collect();
                let lines: Vec<_> = lines.iter().map(String::as_str).collect();
                let id = format!("m-{m}");
                // Without the import, which looks for old lines in the whole index each time.
                meeting(&mut conn, &id, &format!("Meeting {m}"), 1_700_000_000_000 + m * 3_600_000, &[]);
                let tx = conn.transaction().unwrap();
                for (i, text) in lines.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO segments (meeting_id, seq, source, start_ms, end_ms, text)
                         VALUES (?1, ?2, 'system', ?2 * 9000, ?2 * 9000 + 5000, ?3)",
                        rusqlite::params![id, i, text],
                    )
                    .unwrap();
                    let sql = "INSERT INTO search (text, meeting_id, kind, seq) VALUES (?1, ?2, 'segment', ?3)";
                    tx.execute(sql, rusqlite::params![text, id, i]).unwrap();
                }
                tx.commit().unwrap();
                let mut html = |n: i32| (0..n).map(|_| format!("<p>{}</p>", line())).collect::<String>();
                let (summary, notes) = (html(20), html(5));
                summarized(&mut conn, &id, &summary);
                crate::live::save_notes(&conn, &id, &notes).unwrap();
            }
        }
        let people = "UPDATE meetings SET attendees = 'Carla Lind' || char(10) || 'anna.berg@nordwind.example';
             INSERT OR IGNORE INTO speaker_names SELECT id, 'system', 'Anna' FROM meetings";
        conn.execute_batch(people).unwrap();
        for query in [
            "the",
            "meeting",
            "transcript",
            "nowhere",
            "meeting transcript",
            "\"in the settings\"",
            "the of",
            "hex cl",
            "anna",
            "anna transcript",
            "transcript november 2023",
            "transcript 2023",
            "nowhere may",
        ] {
            let mut found = 0;
            let mut times: Vec<_> = (0..7)
                .map(|_| {
                    let t = Instant::now();
                    let conn = db::open_read_only(&dir).unwrap();
                    let answers = readings(query, &mut None)
                        .into_iter()
                        .map(|r| run(&conn, &r.terms, r.period.map(|p| p.range), || false).unwrap().len());
                    found = { answers }.find(|n| *n > 0).unwrap_or_default();
                    t.elapsed()
                })
                .collect();
            times.sort_unstable();
            println!("{query}: {found} meetings, median {:.1?}, at most {:.1?}", times[3], times[6]);
        }
    }
}
