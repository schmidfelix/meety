//! Looks for the words of the search field in what was said and written: summaries, own notes and transcripts. Titles
//! are matched at once in `ui.rs` and stay on top; this runs beside it and adds the meetings below them.

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rune::{El, Latest, TextHighlight, Tx, row, text};
use rune_kit::Kit;
use rusqlite::Connection;

use crate::db::{self, Result};
use crate::detail::{NOTES, QUOTE};
use crate::find;
use crate::manage::{self, short_day};
use crate::record;
use crate::summary;
use crate::ui::{Answer, State, clock, list_row, pressable};

/// Meetings shown before "Show all".
pub const SHOWN: usize = 5;
/// Id of the row that shows the rest.
pub const ALL: &str = "show-all";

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
}

/// The best place in a meeting, or in notes without one.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub spot: Spot,
    pub line: String,
    /// How many lines are as good.
    pub count: usize,
}

#[derive(Default)]
pub struct Inside {
    pub found: Vec<Found>,
    /// All of them are shown.
    pub all: bool,
    /// The answer for what is in the field has not come yet.
    pub looking: bool,
    answers: Latest<(String, Answer<Vec<Found>>)>,
    /// Counts the questions, so that a search nobody waits for any more ends early.
    turn: Arc<AtomicU64>,
}

impl Inside {
    pub fn set_waker(&mut self, waker: rune::Waker) {
        self.answers.set_waker(waker);
    }
}

/// The words, and what is in quotes as one piece. All of them have to occur.
pub fn terms(query: &str) -> Vec<String> {
    let mut terms = Vec::<String>::new();
    for (i, part) in query.split(['"', '“', '”', '„', '«', '»']).enumerate() {
        let words = part.split_whitespace();
        // A quote that is still open counts as well.
        let found =
            if i % 2 == 1 { vec![words.collect::<Vec<_>>().join(" ")] } else { words.map(str::to_owned).collect() };
        for term in found.into_iter().filter(|t| !find::folded(t).is_empty()) {
            if !terms.contains(&term) && terms.len() < 16 {
                terms.push(term);
            }
        }
    }
    terms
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

#[derive(Default)]
struct Candidate {
    id: String,
    at_ms: i64,
    /// Terms in the title, which the row shows as well.
    title: u16,
    notes: String,
    /// Rows of the index: number, line of the transcript, terms.
    said: Vec<(i64, i64, u16)>,
    summary: Option<i64>,
}

/// Meetings with all terms in them, or in their title, and at least one in what was said or written. First those with
/// the most terms in one line, then the newest. `stop`: nobody waits for the answer any more.
pub fn run(conn: &Connection, terms: &[String], stop: impl Fn() -> bool) -> Result<Vec<Found>> {
    // All queries on the same state, even if the import comes in between.
    let conn = conn.unchecked_transaction()?;
    let folded: Vec<_> = terms.iter().map(|t| find::folded(t)).collect();
    let mut all: Vec<Candidate> = Vec::new();
    let sql = format!(
        "SELECT m.id, m.started_at_ms, {}, coalesce(n.html, '') FROM meetings m LEFT JOIN notes n ON n.id = m.id
         UNION ALL SELECT id, coalesce(event_start_ms, created_at_ms), coalesce(title, event_title, ''), html FROM notes
         WHERE id NOT IN (SELECT id FROM meetings)",
        "coalesce(m.user_title, m.ai_title, m.event_title, m.title)"
    );
    let mut q = conn.prepare(&sql)?;
    let mut rows = q.query([])?;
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
            if hit.is_none() && (*has == wanted || c.said.is_empty() && c.summary.is_none() && c.notes.is_empty()) {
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
        let everywhere = here | c.title | elsewhere.get(&i).copied().unwrap_or_default();
        if here == 0 || everywhere.count_ones() as usize != terms.len() {
            continue;
        }
        let best = masks().map(u16::count_ones).max().unwrap_or_default();
        let count = masks().filter(|m| m.count_ones() == best).count();
        let text = |lines: &[(&str, u16)]| Some(lines.iter().find(|l| l.1.count_ones() == best)?.0.trim().to_owned());
        let (spot, line) = if let Some(line) = text(&summary) {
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
        found.push((best, c.at_ms, Found { id: c.id.clone(), spot, line, count }));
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
        let terms = terms(&self.query.text);
        let dir = self.back.as_ref().map(|b| b.dir.clone()).filter(|_| terms.iter().any(|t| is_long(t)));
        self.inside.looking = dir.is_some();
        let Some(dir) = dir else {
            self.inside.answers.cancel();
            self.inside.found.clear();
            return;
        };
        let now = self.inside.turn.clone();
        self.inside.answers.request(self.query.text.clone(), move |query| {
            let search = |dir: &Path| {
                // Its own connection: opening a meeting must not wait for this.
                run(&db::open_read_only(dir)?, &terms, || now.load(Ordering::Relaxed) != turn)
            };
            (query, search(&dir).map_err(|e| e.to_string()))
        });
    }

    /// The field changed. What no longer fits goes at once, the rest is shown right away with the new marks.
    pub fn narrow(&mut self) {
        let terms = terms(&self.query.text);
        self.inside.all = false;
        self.inside.found.retain(|f| terms.iter().all(|t| !find::hits(&f.line, &find::folded(t)).is_empty()));
    }

    /// Takes the answer in. Titles and the row chosen stay where they are.
    pub fn looked_inside(&mut self, tx: &mut Tx) -> bool {
        let answer = self.inside.answers.take().filter(|(query, _)| *query == self.query.text);
        let Some((_, found)) = answer else { return false };
        tx.instant();
        self.inside.looking = false;
        // The list still stands for the old results.
        let chosen = self.chosen_id();
        match found {
            Ok(found) => self.inside.found = found,
            Err(e) => self.failed(format!("The search in your meetings didn’t work: {e}"), tx),
        }
        self.filter();
        let first = self.ids().next().map(|_| 0);
        self.cursor = chosen.and_then(|id| self.position(&id)).or(first);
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
        let said = matches!(found.spot, Spot::Said { .. });
        if !said {
            open.wanted = Some(found.spot == Spot::Notes);
        }
        open.seek = Some(Seek { spot: found.spot, line: found.line, terms: terms(&self.query.text) });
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
pub fn result(s: &State, found: &Found, chosen: bool, k: &Kit) -> El {
    let terms = terms(&s.query.text);
    let line = excerpt(&found.line, &terms);
    let marked = marks(&line, &terms);
    let color = k.c.text_accent.alpha(0.22);
    let who = match &found.spot {
        Spot::Said { speaker, start_ms, .. } => Some(format!("{speaker} {}", clock(*start_ms))),
        _ => None,
    };
    let glyph = match found.spot {
        Spot::Said { .. } => &QUOTE,
        Spot::Summary => &rune_kit::glyphs::FILE_TEXT,
        Spot::Notes => &NOTES,
    };
    let said = text(line).font(k.ty.ui).color(k.c.text_muted).truncate().shrink();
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
        .children(who.map(|who| text(who).font(k.ty.ui_medium).color(k.c.text_muted).key("who")))
        .child(said.text_highlights(marked.into_iter().map(|r| TextHighlight::new(r, color))).key("line"))
        .children(more);
    let id = found.id.clone();
    let press = move |s: &mut State, tx: &mut Tx| s.row_pressed(id.clone(), tx);
    if let Some(m) = s.meetings.iter().find(|m| m.id == found.id) {
        let line = list_row(glyph, m.title.clone(), Some(facts), None, &short_day(&m.day, false), chosen, k);
        return manage::row_actions(line.on_press(press), m);
    }
    let Some(l) = s.record.loose.iter().find(|l| l.id == found.id) else { return row() };
    list_row(glyph, record::loose_title(l), Some(facts), None, &short_day(&l.day, false), chosen, k).on_press(press)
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
        db::finish_summary(conn, id, html, None, "", false).unwrap();
    }

    /// Meeting, line and number of places.
    fn search(conn: &Connection, query: &str) -> Vec<(String, String, usize)> {
        let found = run(conn, &terms(query), || false).unwrap();
        found.into_iter().map(|f| (f.id, f.line, f.count)).collect()
    }

    fn ids(conn: &Connection, query: &str) -> Vec<String> {
        search(conn, query).into_iter().map(|f| f.0).collect()
    }

    #[test]
    fn a_word_of_nothing_but_an_accent_is_none() {
        assert_eq!(terms("pumpe \u{301} \"\u{301}\""), ["pumpe"]);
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
        for query in
            ["the", "meeting", "transcript", "nowhere", "meeting transcript", "\"in the settings\"", "the of", "hex cl"]
        {
            let mut found = 0;
            let mut times: Vec<_> = (0..7)
                .map(|_| {
                    let t = Instant::now();
                    found = run(&db::open_read_only(&dir).unwrap(), &terms(query), || false).unwrap().len();
                    t.elapsed()
                })
                .collect();
            times.sort_unstable();
            println!("{query}: {found} meetings, median {:.1?}, at most {:.1?}", times[3], times[6]);
        }
    }
}
