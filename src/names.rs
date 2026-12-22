//! Names the transcript probably got wrong, found on this Mac without AI: a word that sounds like someone invited or
//! like a term the user wrote down, but is spelled in another way, and who the only other voice belongs to. Both are
//! only suggestions. Rather none than a wrong one, so a meeting gets one word at most, ever.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use rune::{El, Tx, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, glyphs};
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::{self, Result, Segment};
use crate::detail::Open;
use crate::manage::{Next, Revert, small};
use crate::ui::State;
use crate::{ai, filing, folder, spelling, voices};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Offers {
    pub word: Option<Word>,
    /// Who spoke according to Google Meet.
    pub meet: Vec<String>,
    /// Since when all of them are shown, if the user asked for that.
    pub meet_all: Option<Instant>,
    pub speaker: Option<Speaker>,
}

impl Offers {
    pub fn any(&self) -> bool {
        self.word.is_some() || !self.meet.is_empty() || self.speaker.is_some()
    }
}

/// "Maier → Mayr, 4 places".
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub heard: String,
    pub correct: String,
    pub places: usize,
}

/// The one guest is probably the one other voice.
#[derive(Clone, Debug, PartialEq)]
pub struct Speaker {
    pub key: String,
    /// What the transcript calls the voice so far.
    pub now: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Word,
    Meet,
    Speaker,
}

/// What to suggest for a meeting. Remembers the word, so that no other one comes after it.
pub fn offers(conn: &Connection, id: &str) -> Result<Offers> {
    let guests: Option<Option<String>> =
        conn.query_row("SELECT attendees FROM meetings WHERE id = ?1", [id], |r| r.get(0)).optional()?;
    // Not while it is recorded, the best word may still come.
    let Some(guests) = guests.map(db::split_lines) else { return Ok(Offers::default()) };
    let lines = db::transcript(conn, id)?.lines;
    Ok(Offers {
        word: word(conn, id, &guests, &lines)?,
        meet: voices::offer(conn, id)?,
        meet_all: None,
        speaker: speaker(conn, id, &guests, &lines)?,
    })
}

/// The user took a suggestion or does not want it.
pub fn answer(conn: &Connection, id: &str, kind: Kind, heard: &str, correct: &str, taken: bool) -> Result<()> {
    let state = if taken { "taken" } else { "dismissed" };
    let kind = match kind {
        Kind::Word => "word",
        Kind::Speaker => "speaker",
        // It keeps its own books, for each line.
        Kind::Meet => return voices::dismiss(conn, id),
    };
    conn.execute(
        "INSERT OR REPLACE INTO name_offers (meeting_id, kind, heard, correct, state) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, kind, heard, correct, state],
    )?;
    Ok(())
}

fn speaker(conn: &Connection, id: &str, guests: &[String], lines: &[Segment]) -> Result<Option<Speaker>> {
    let others: HashSet<&str> = lines.iter().map(|l| l.key.as_str()).filter(|k| *k != db::ME).collect();
    let ([guest], [key]) = (guests, &others.into_iter().collect::<Vec<_>>()[..]) else { return Ok(None) };
    let Some(name) = person(guest) else { return Ok(None) };
    let settled = "SELECT EXISTS (SELECT 1 FROM speaker_names WHERE meeting_id = ?1 AND key = ?2)
                       OR EXISTS (SELECT 1 FROM name_offers WHERE meeting_id = ?1 AND kind = 'speaker' AND heard = ?2)";
    if conn.query_row(settled, [id, key], |r| r.get(0))? {
        return Ok(None);
    }
    let now = lines.iter().find(|l| l.key == *key).map(|l| l.speaker.clone()).unwrap_or_default();
    // Hex may know the voice by its real name.
    Ok(unnamed(&now).then(|| Speaker { key: (*key).to_owned(), now, name }))
}

pub fn unnamed(speaker: &str) -> bool {
    speaker == "Others" || speaker.strip_prefix("Speaker ").is_some_and(|n| n.parse::<u32>().is_ok())
}

/// Somebody's name as the calendar has it, `None` for a shared mailbox.
pub fn person(guest: &str) -> Option<String> {
    let name = filing::guest(guest).0;
    let name = name.split_whitespace().filter(|w| !w.contains('@')).collect::<Vec<_>>().join(" ");
    let shared = [
        "info",
        "office",
        "kontakt",
        "contact",
        "mail",
        "email",
        "hello",
        "hallo",
        "team",
        "support",
        "sales",
        "post",
        "admin",
        "buchhaltung",
        "accounting",
        "noreply",
    ];
    (!name.is_empty() && !shared.contains(&name.to_lowercase().as_str())).then_some(name)
}

/// A correct spelling and what it sounds like.
struct Target {
    name: String,
    sound: Vec<char>,
    /// One of the guests. Else a term, which can be an ordinary noun and has to sound exactly the same.
    guest: bool,
}

fn word(conn: &Connection, id: &str, guests: &[String], lines: &[Segment]) -> Result<Option<Word>> {
    let before: Option<(String, String, String)> = conn
        .query_row("SELECT heard, correct, state FROM name_offers WHERE meeting_id = ?1 AND kind = 'word'", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let places = |heard: &str| lines.iter().map(|l| spelling::count(&l.text, heard)).sum::<usize>();
    if let Some((heard, correct, state)) = before {
        // It may be gone by now, corrected by hand or removed.
        let places = if state == "open" { places(&heard) } else { 0 };
        return Ok((places > 0).then_some(Word { heard, correct, places }));
    }

    let targets = targets(conn, id, guests)?;
    if targets.is_empty() {
        return Ok(None);
    }
    let everyone = everyone(conn)?;
    let known = known(conn, &everyone, &targets)?;
    let mut found: Vec<_> = candidates(lines, &targets)
        .into_iter()
        .filter(|(heard, _, _)| !known.contains(&heard.to_lowercase()))
        .map(|(heard, target, distance)| (places(&heard), heard, target, distance))
        .collect();
    // The surest first: same sound, a guest, many places.
    found.sort_by_key(|(places, heard, t, distance)| (*distance, !t.guest, Reverse(*places), heard.clone()));
    for (places, heard, target, _) in found {
        let refused = "SELECT EXISTS (SELECT 1 FROM name_offers
             WHERE state = 'dismissed' AND kind = 'word' AND lower(heard) = lower(?1) AND lower(correct) = lower(?2))";
        if conn.query_row(refused, [&heard, &target.name], |r| r.get(0))? {
            continue;
        }
        let seen = spelling::seen(conn, &heard)?;
        // Whom one talks about without this guest is someone else.
        let invited = |m: &String| everyone.get(m).is_some_and(|g| g.contains(&target.name.to_lowercase()));
        let elsewhere = seen.meetings.iter().filter(|m| *m != id && !invited(m)).count();
        if seen.is_ordinary(&heard) || target.guest && elsewhere >= 3 {
            continue;
        }
        conn.execute(
            "INSERT INTO name_offers (meeting_id, kind, heard, correct, state) VALUES (?1, 'word', ?2, ?3, 'open')",
            [id, &heard, &target.name],
        )?;
        return Ok(Some(Word { heard, correct: target.name.clone(), places }));
    }
    Ok(None)
}

/// The names of the guests, and what looks like a name in "About you" and in the folder.
fn targets(conn: &Connection, id: &str, guests: &[String]) -> Result<Vec<Target>> {
    let mut texts = vec![db::setting(conn, ai::ABOUT)?.unwrap_or_default()];
    if let Some(folder) = folder::of_meeting(conn, id)? {
        let sql = "SELECT name || char(10) || coalesce(context, '') FROM folders WHERE id = ?1";
        texts.push(conn.query_row(sql, [folder], |r| r.get(0))?);
    }
    let guests: Vec<String> = guests.iter().filter_map(|g| person(g)).collect();
    let mut all: Vec<Target> = Vec::new();
    for (text, guest) in guests.iter().map(|g| (g, true)).chain(texts.iter().map(|t| (t, false))) {
        for word in words(text) {
            let sound = sound(word.text);
            let long = sound.len() >= if guest { 3 } else { 5 };
            let is_name = word.text.starts_with(char::is_uppercase) && word.text.chars().all(char::is_alphabetic);
            if is_name && long && !all.iter().any(|t| t.name.to_lowercase() == word.text.to_lowercase()) {
                all.push(Target { name: word.text.to_owned(), sound, guest });
            }
        }
    }
    Ok(all)
}

/// The words of all guests, by meeting, in lower case.
fn everyone(conn: &Connection) -> Result<HashMap<String, HashSet<String>>> {
    let mut q = conn.prepare("SELECT id, attendees FROM meetings WHERE attendees <> ''")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let of = |guests| {
        let names = db::split_lines(guests).iter().filter_map(|g| person(g)).collect::<Vec<_>>().join(" ");
        words(&names).iter().map(|w| w.text.to_lowercase()).collect()
    };
    Ok(rows.into_iter().map(|(id, guests)| (id, of(guests))).collect())
}

/// Spellings that are right as they are: of people the user meets or has named, and what they corrected something to.
fn known(
    conn: &Connection,
    everyone: &HashMap<String, HashSet<String>>,
    targets: &[Target],
) -> Result<HashSet<String>> {
    let mut q = conn.prepare("SELECT name FROM speaker_names UNION SELECT correct FROM corrections")?;
    let names = q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?.join(" ");
    let mut known: HashSet<String> = everyone.values().flatten().cloned().collect();
    known.extend(words(&names).iter().map(|w| w.text.to_lowercase()));
    known.extend(targets.iter().map(|t| t.name.to_lowercase()));
    Ok(known)
}

/// A word in a text.
#[derive(Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    at: usize,
    /// Written in upper case only because of its place.
    starts: bool,
}

fn words(text: &str) -> Vec<Token<'_>> {
    let mut all = Vec::new();
    let (mut at, mut starts) = (0, true);
    for part in text.split(|c: char| !c.is_alphanumeric()) {
        if !part.is_empty() {
            all.push(Token { text: part, at, starts });
            starts = false;
        }
        at += part.len();
        if let Some(c) = text[at..].chars().next() {
            starts |= ".!?:…\n„“\"".contains(c);
            at += c.len_utf8();
        }
    }
    all
}

/// Words, and pairs of them, that sound like one of the targets but are not spelled like it. With the distance.
fn candidates<'a>(lines: &[Segment], targets: &'a [Target]) -> Vec<(String, &'a Target, usize)> {
    let mut found: Vec<(String, &Target, usize)> = Vec::new();
    // Something speaks against these.
    let mut out: HashSet<String> = HashSet::new();
    let mut within: HashSet<String> = HashSet::new();
    for line in lines {
        let words = words(&line.text);
        let has = |name: &str| words.iter().any(|w| w.text.to_lowercase() == name.to_lowercase());
        for (i, word) in words.iter().enumerate() {
            if !word.text.starts_with(char::is_uppercase) {
                continue;
            }
            let lower = word.text.to_lowercase();
            // "The baker" has a trade, "Baker" may have a name.
            if i > 0 && !word.starts && ARTICLES.contains(&words[i - 1].text.to_lowercase().as_str())
                || ALIKE.contains(&lower.as_str())
            {
                out.insert(lower.clone());
            }
            if !word.starts {
                within.insert(lower);
            }
            let next = words.get(i + 1).filter(|n| &line.text[word.at + word.text.len()..n.at] == " ");
            let pair = next.map(|n| &line.text[word.at..n.at + n.text.len()]);
            for heard in [Some(word.text), pair].into_iter().flatten() {
                if found.iter().any(|(h, _, _)| h.to_lowercase() == heard.to_lowercase()) {
                    continue;
                }
                let sound = sound(heard);
                let closest = targets
                    .iter()
                    .filter(|t| !same_letters(heard, &t.name) && !has(&t.name))
                    .filter_map(|t| Some((t, distance(&sound, &t.sound)?)))
                    .filter(|(t, d)| *d == 0 || t.guest && !heard.contains(' '))
                    .filter(|_| !heard.contains(' ') || sound.len() >= 6)
                    .min_by_key(|(_, d)| *d);
                found.extend(closest.map(|(t, d)| (heard.to_owned(), t, d)));
            }
        }
    }
    // Seen only where any word has a capital, it could be anything.
    let fits = |heard: &String| heard.contains(' ') || within.contains(heard) && !out.contains(heard);
    found.retain(|(heard, _, _)| fits(&heard.to_lowercase()) && spelling::check(heard, "Aa").is_ok());
    found
}

const ARTICLES: [&str; 60] = [
    "der", "die", "das", "den", "dem", "des", "ein", "eine", "einen", "einem", "einer", "eines", "kein", "keine",
    "keinen", "keinem", "keiner", "mein", "meine", "meinen", "meinem", "dein", "deine", "deinen", "sein", "seine",
    "seinen", "ihr", "ihre", "ihren", "unser", "unsere", "unseren", "unserem", "euer", "eure", "euren", "diese",
    "dieser", "diesen", "diesem", "dieses", "zum", "zur", "beim", "vom", "im", "am", "ins", "jeder", "the", "a", "an",
    "my", "our", "your", "their", "this", "that", "every",
];

/// German nouns that sound like surnames such as Becker, Rath or Hertz and often come without an article.
const ALIKE: [&str; 37] = [
    "bäcker", "rat", "rad", "wal", "wahl", "moor", "bär", "bären", "kurs", "berg", "herz", "kraft", "tal", "rot",
    "not", "mut", "bart", "brand", "feld", "wald", "hof", "wolf", "markt", "papst", "groß", "stadt", "statt", "zoll",
    "seil", "mehl", "wirt", "hain", "stall", "hass", "reis", "dill", "pfeifer",
];

/// Only umlauts, accents or capitals apart: an address has no "ü", so the transcript may well know better.
fn same_letters(a: &str, b: &str) -> bool {
    let plain = |s: &str, umlauts: &[&str; 3]| {
        let mut out = s.to_lowercase().replace('ß', "ss");
        for (from, to) in ["ä", "ö", "ü"].iter().zip(umlauts) {
            out = out.replace(from, to);
        }
        out.chars().map(without_accent).collect::<String>()
    };
    let ways = [["a", "o", "u"], ["ae", "oe", "ue"]];
    ways.iter().any(|x| ways.iter().any(|y| plain(a, x) == plain(b, y)))
}

fn without_accent(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'å' => 'a',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ò' | 'ó' | 'ô' => 'o',
        'ù' | 'ú' | 'û' => 'u',
        'ç' | 'š' => 's',
        'ñ' => 'n',
        c => c,
    }
}

const VOWELS: &str = "aeiouäöüAOU";

/// Letters to sounds, the longest first. Capitals stand for "ei", "eu", "au", "sch" and "tsch".
const SOUNDS: [(&str, &str); 41] = [
    ("tsch", "C"),
    ("sch", "S"),
    ("chs", "ks"),
    ("chr", "kr"),
    ("sh", "S"),
    ("ch", "x"),
    ("ck", "k"),
    ("qu", "kv"),
    ("ph", "f"),
    ("pf", "f"),
    ("tz", "z"),
    ("ts", "z"),
    ("th", "t"),
    ("dt", "t"),
    ("ai", "A"),
    ("ay", "A"),
    ("ei", "A"),
    ("ey", "A"),
    ("äu", "O"),
    ("eu", "O"),
    ("oi", "O"),
    ("oy", "O"),
    ("au", "U"),
    ("ie", "i"),
    ("oe", "ö"),
    ("ue", "ü"),
    ("oo", "o"),
    ("ce", "ze"),
    ("ci", "zi"),
    ("cy", "zi"),
    ("ä", "e"),
    ("c", "k"),
    ("w", "v"),
    ("v", "f"),
    ("x", "ks"),
    ("y", "i"),
    ("ß", "s"),
    ("-", ""),
    ("'", ""),
    ("’", ""),
    (" ", ""),
];

/// Roughly how a German speaker says it: the same for Maier and Mayr, Schmidt and Schmitt, Philipp and Filip.
fn sound(word: &str) -> Vec<char> {
    let lower: String = word.to_lowercase().chars().map(without_accent).collect();
    let mut out: Vec<char> = Vec::new();
    let mut rest = lower.as_str();
    if let Some(after) = rest.strip_prefix('y') {
        out.push('j');
        rest = after;
    }
    while let Some(c) = rest.chars().next() {
        let after = |s: &str| VOWELS.contains(s.chars().next().unwrap_or('-'));
        let vowel = out.last().is_some_and(|l| VOWELS.contains(*l));
        let (from, to) = SOUNDS.iter().find(|(from, _)| rest.starts_with(from)).copied().unwrap_or(("", ""));
        let from = if c == 'h' && vowel && !after(&rest[1..]) {
            // Only makes the vowel long.
            "h"
        } else if from.is_empty() {
            out.push(c);
            &rest[..c.len_utf8()]
        } else {
            out.extend(to.chars());
            from
        };
        rest = &rest[from.len()..];
        out.dedup();
    }
    if let [.., 'A' | 'O' | 'U', 'e', 'r'] = out[..] {
        out.remove(out.len() - 2);
    } else if out.len() > 3 && out.ends_with(&['e', 'r']) {
        out.truncate(out.len() - 2);
        out.push('R');
    }
    if let Some(last) = out.last_mut() {
        *last = match *last {
            'b' => 'p',
            'd' => 't',
            'g' => 'k',
            c => c,
        };
    }
    out
}

/// 0: the same, 1: one sound is easily taken for the other, and the word is long enough for that to mean something.
fn distance(a: &[char], b: &[char]) -> Option<usize> {
    if a == b {
        return Some(0);
    }
    let close = |a: char, b: char| {
        [('b', 'p'), ('d', 't'), ('g', 'k'), ('f', 'v'), ('s', 'z'), ('e', 'i'), ('o', 'u'), ('i', 'ü'), ('R', 'a')]
            .iter()
            .any(|pair| *pair == (a, b) || *pair == (b, a))
    };
    if a.len() != b.len() || a.len() < 6 {
        return None;
    }
    let mut apart = a.iter().zip(b).enumerate().filter(|(_, (a, b))| a != b);
    let ((i, (x, y)), None) = (apart.next()?, apart.next()) else { return None };
    // Christina and Christine are two people.
    let ending = i + 1 == a.len() && !(*x == 'R' || *y == 'R');
    (close(*x, *y) && !ending).then_some(1)
}

impl State {
    /// Looks for suggestions for the open meeting. To be called once its transcript is loaded, and again whenever that
    /// changes.
    pub fn load_offers(&self) {
        let (Some(open), Some(back)) = (&self.open, &self.back) else { return };
        let (id, app) = (open.id.clone(), back.app.clone());
        back.store.run(move |conn| match offers(conn, &id) {
            Ok(offers) => app.update(move |s: &mut State, _| {
                if let Some(open) = s.open.as_mut().filter(|o| o.id == id) {
                    open.offers = offers;
                }
            }),
            Err(e) => eprintln!("Names: {e}"),
        });
    }

    /// Corrects the word everywhere in this meeting, with the notice and undo of every correction. Hex learns nothing;
    /// for that, the user goes through the window of a correction, which also warns.
    pub fn take_word(&mut self, tx: &mut Tx) {
        let Some((id, Word { heard, correct, .. })) =
            self.open.as_mut().and_then(|o| Some((o.id.clone(), o.offers.word.take()?)))
        else {
            return;
        };
        tx.instant();
        let both = (heard.clone(), correct.clone());
        self.change(move |conn| answer(conn, &id, Kind::Word, &both.0, &both.1, true), |_, (), _| {});
        self.replace_name(heard, correct, Some(false));
    }

    fn show_meet(&mut self, tx: &mut Tx) {
        tx.instant();
        if let Some(open) = &mut self.open {
            open.offers.meet_all = Some(Instant::now());
        }
    }

    /// Names the speakers as in Google Meet, only those the user has seen.
    fn take_meet(&mut self, tx: &mut Tx) {
        // The button takes the place of "Show all", so a double click there would take them.
        let seen = |o: &&mut Open| o.offers.meet_all.is_none_or(|at| at.elapsed() > Duration::from_millis(700));
        let Some(open) = self.open.as_mut().filter(|o| !o.offers.meet.is_empty()).filter(seen) else { return };
        let (id, names) = (open.id.clone(), std::mem::take(&mut open.offers.meet));
        tx.instant();
        self.change(
            move |conn| voices::take(conn, &id, &names).map(|()| (id, names)),
            move |s, (id, names), tx| {
                s.load_transcript(tx);
                s.offer(format!("Named {}.", listed(&names)), Some(Revert::Voices(id)), Next::Again, tx);
            },
        );
    }

    /// Gives the other voice the name of the guest.
    pub fn take_speaker(&mut self, tx: &mut Tx) {
        let Some((id, Speaker { key, name, .. })) =
            self.open.as_mut().and_then(|o| Some((o.id.clone(), o.offers.speaker.take()?)))
        else {
            return;
        };
        tx.instant();
        self.change(
            move |conn| {
                db::rename_speaker(conn, &id, &key, &name)?;
                answer(conn, &id, Kind::Speaker, &key, &name, true)
            },
            |s, (), tx| s.load_transcript(tx),
        );
    }

    /// Not for this meeting; a word not for any other one either.
    pub fn dismiss_offer(&mut self, kind: Kind, tx: &mut Tx) {
        let Some(open) = &mut self.open else { return };
        let (id, offers) = (open.id.clone(), &mut open.offers);
        let gone = match kind {
            Kind::Word => offers.word.take().map(|w| (w.heard, w.correct)),
            Kind::Meet => Some(std::mem::take(&mut offers.meet)).filter(|m| !m.is_empty()).map(|_| Default::default()),
            Kind::Speaker => offers.speaker.take().map(|s| (s.key, s.name)),
        };
        let Some((heard, correct)) = gone else { return };
        tx.instant();
        self.change(move |conn| answer(conn, &id, kind, &heard, &correct, false), |_, (), _| {});
    }
}

// Views

/// The one suggestion above the transcript.
pub fn offer(open: &Open, k: &Kit) -> Option<El> {
    let Some(Word { heard, correct, places }) = &open.offers.word else { return speaker_offer(open, k) };
    let places = if *places == 1 { "1 place".into() } else { format!("{places} places") };
    let both = (heard.clone(), correct.clone());
    let teach = Button::new("Teach Hex…")
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut State, tx: &mut Tx| s.correct_to(both.0.clone(), both.1.clone(), None, tx))
        .build(k)
        .help("Correct it here and in future recordings and dictation")
        .key("offer-teach");
    let take = ("Correct", format!("Correct “{heard}” to “{correct}” in this transcript"));
    let line = format!("{heard} → {correct}, {places}");
    Some(quiet(line, take, State::take_word, Some(teach), Kind::Word, k))
}

/// "Anna, Ben and 3 more"
fn listed(names: &[String]) -> String {
    match names {
        [all @ .., last] if (1..3).contains(&all.len()) => format!("{} and {last}", all.join(", ")),
        [a, b, rest @ ..] if !rest.is_empty() => format!("{a}, {b} and {} more", rest.len()),
        _ => names.join(""),
    }
}

/// Above the transcript or at the people.
pub fn speaker_offer(open: &Open, k: &Kit) -> Option<El> {
    if !open.offers.meet.is_empty() {
        // They come from other people and go to Claude with the transcript, so nobody takes one unseen.
        let all = &open.offers.meet;
        let short = listed(all);
        let hidden = open.offers.meet_all.is_none() && all.len() > 3;
        let names = if hidden { short } else { all.join(", ") };
        let line = format!("Name the speakers from Meet? {names}");
        let all = format!("the {} names from Meet", all.len());
        return Some(if hidden {
            quiet(line, ("Show all", format!("Show all of {all}")), State::show_meet, None, Kind::Meet, k)
        } else {
            quiet(
                line,
                ("Name", format!("Name the speakers from Meet: {names}")),
                State::take_meet,
                None,
                Kind::Meet,
                k,
            )
        });
    }
    let Speaker { now, name, .. } = open.offers.speaker.as_ref()?;
    let line = format!("Is “{now}” {name}?");
    let take = ("Yes", format!("Call “{now}” {name} in this meeting"));
    Some(quiet(line, take, State::take_speaker, None, Kind::Speaker, k))
}

fn quiet(
    line: String,
    (take, what): (&str, String),
    act: fn(&mut State, &mut Tx),
    more: Option<El>,
    kind: Kind,
    k: &Kit,
) -> El {
    let take = Button::new(take)
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .on_press(act)
        .build(k)
        .label(what)
        .key("offer-take");
    let no = small(&glyphs::CLOSE, "Dismiss", "offer-dismiss", k)
        .on_press(move |s: &mut State, tx: &mut Tx| s.dismiss_offer(kind, tx));
    let line = text(line).font(k.ty.ui).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0);
    let buttons = row().gap(4.0).center_y().child(take).children(more).child(no);
    // Below the names if there is no room next to them.
    row().w_full().flex_wrap().gap(4.0).center_y().child(line).child(buttons)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewSegment;
    use crate::steps::tests::click;
    use crate::ui::tests::{opened, wait};
    use rune::Runtime;

    fn meeting(conn: &mut Connection, id: &str, guests: &[&str], said: &[&str]) {
        let mut m = db::tests::meeting(id, 1);
        let line = |(i, text): (usize, &&str)| NewSegment {
            source: if i % 2 == 0 { db::OTHERS } else { db::ME },
            speaker: None,
            start_ms: i as i64 * 10_000,
            end_ms: i as i64 * 10_000 + 9_000,
            text: text.to_string(),
        };
        m.segments = said.iter().enumerate().map(line).collect();
        db::save(conn, &m).unwrap();
        conn.execute("UPDATE meetings SET attendees = ?2 WHERE id = ?1", [id, &guests.join("\n")]).unwrap();
    }

    fn found(conn: &Connection, id: &str) -> Option<String> {
        offers(conn, id).unwrap().word.map(|w| format!("{} > {}, {}", w.heard, w.correct, w.places))
    }

    #[test]
    fn a_removed_name_is_gone_for_good() {
        let dir = crate::hex::tests::temp_dir("names-removed");
        let mut conn = db::open(&dir).unwrap();
        for (id, other) in [("m", "Ja."), ("n", "Kwarzik kommt.")] {
            meeting(&mut conn, id, &["Katharina Quarzig"], &["Und Frau Kwarzik hat gefragt.", other]);
            assert!(found(&conn, id).is_some());
        }
        let left = |conn: &Connection| -> String {
            let sql = "SELECT group_concat(meeting_id, '' ORDER BY meeting_id) FROM name_offers";
            conn.query_row(sql, [], |r| r.get(0)).unwrap()
        };
        crate::trash::remove_lines(&mut conn, "m", 1, &[0], 1).unwrap();
        crate::trash::remove_lines(&mut conn, "n", 1, &[0], 2).unwrap();
        crate::trash::purge(&mut conn, Some(2)).unwrap();
        assert_eq!(left(&conn), "mn", "one can be undone, and one is still said elsewhere");
        crate::trash::purge(&mut conn, None).unwrap();
        assert_eq!(left(&conn), "n");
        crate::trash::remove_lines(&mut conn, "n", 1, &[1], 3).unwrap();
        crate::trash::purge(&mut conn, None).unwrap();
        crate::trash::tidy(&conn).unwrap();
        for file in ["meety.db", "meety.db-wal"] {
            let file = std::fs::read(dir.join(file)).unwrap_or_default();
            assert!(!file.windows(7).any(|w| w == b"Kwarzik"));
        }
    }

    const ABOUT: &str = "Mia Berg, managing director of the web agency Hellblau. Wir bauen Webseiten für Kunden wie \
                         Brennwerk und nutzen Kirby und Statamic. Meine Kollegen sind Jonas und Ayşe.";

    /// Guests, what was said and what to suggest, each in a database of its own.
    const HITS: [(&[&str], &[&str], &str); 20] = [
        (&["Stefan Mayr"], &["Hallo Herr Maier, schön.", "Und Maier meldet sich dann. Ja, Maier."], "Maier > Mayr, 3"),
        (&["Eva Schmitt"], &["Das klärt Frau Schmidt bis morgen."], "Schmidt > Schmitt, 1"),
        (&["l.hoffmann@nordwind.example"], &["Danke, Frau Hofmann, das passt."], "Hofmann > Hoffmann, 1"),
        (&["Philipp Lang"], &["Hi Philip, are you there?"], "Philip > Philipp, 1"),
        (&["Stephan Vogt"], &["Hallo Stefan, hallo zusammen."], "Stefan > Stephan, 1"),
        (&["Tom Meyer"], &["Then Mister Meier will call us."], "Meier > Meyer, 1"),
        (&["Katharina Quarzig"], &["Und Frau Kwarzik hat gefragt."], "Kwarzik > Quarzig, 1"),
        (&["Ben Winkler"], &["Ja, Herr Winkla ist dabei."], "Winkla > Winkler, 1"),
        (&["Christian Rau"], &["Hallo Kristian, wie geht es dir?"], "Kristian > Christian, 1"),
        (&["Tobias Thiele"], &["Das macht Herr Tiele, sagt er."], "Tiele > Thiele, 1"),
        (&["Nora Pfeiffer"], &["Frau Feifer schickt die Zahlen."], "Feifer > Pfeiffer, 1"),
        (&["Jan Behrens"], &["Dann ruft Herr Berens an."], "Berens > Behrens, 1"),
        (&["Clara Noack"], &["Danke Klara, bis Montag."], "Klara > Clara, 1"),
        (&["Marc Weidner"], &["We ask Tina and Herrn Waidner."], "Waidner > Weidner, 1"),
        (&["Luca Seidel"], &["Bis dann, Luka, danke."], "Luka > Luca, 1"),
        (&["Sophie Brandl"], &["I think Sofie sends it over."], "Sofie > Sophie, 1"),
        (&["Ida Holm"], &["Wir von Hell Blau machen das."], "Hell Blau > Hellblau, 1"),
        (&["Ida Holm"], &["Bei uns läuft alles mit Kirbi, seit Jahren mit Kirbi."], "Kirbi > Kirby, 2"),
        (&["Ida Holm"], &["And then we moved to Statamik last year."], "Statamik > Statamic, 1"),
        (&["Ida Holm"], &["Für Brenn Werk ist das fertig."], "Brenn Werk > Brennwerk, 1"),
    ];

    /// Wrong, but rather not found: in the English word list of macOS, too short for a different vowel, only at the
    /// beginning of a sentence, after an article as in the south, or an ending on it.
    const MISSED: [(&[&str], &[&str]); 5] = [
        (&["Ralf Dietz"], &["Wir reden mit Ralph darüber."]),
        (&["Götz Krüger"], &["Das sagt auch Herr Krieger."]),
        (&["Stefan Mayr"], &["Maier hat das gesagt."]),
        (&["Stefan Mayr"], &["Das hat der Maier gesagt."]),
        (&["Stefan Mayr"], &["Das ist Maiers Angebot."]),
    ];

    /// Nothing is wrong here, or nobody could tell.
    const FINE: [(&[&str], &[&str]); 34] = [
        (&["Stefan Mayr"], &["Hallo Herr Mayr, hallo Stefan.", "Mayrs Angebot liegt vor."]),
        (&["Lena Vogt"], &["Hallo Lena, Lina kommt später.", "Und Leon auch."]),
        (&["Maria Lang"], &["Dann fragt Marie noch einmal nach, und Mario."]),
        (&["Christina Ott"], &["Das macht bei uns Christine, nicht Christian."]),
        (&["Hans Becker"], &["Der Bäcker im Haus hat zu.", "Wir holen das beim Bäcker."]),
        (&["Hans Becker"], &["Bäcker sind heute selten, Bäcker und Metzger."]),
        (&["Jutta Rath"], &["Guter Rat ist teuer, und Rat holen wir uns.", "Im Rat sitzt er auch."]),
        (&["Udo Hertz"], &["Mit Herz und Verstand."]),
        (&["Udo Mohr"], &["Mehr geht nicht. Ein Moor ist nass. Wir wollen mehr."]),
        (&["Tim Stark"], &["Das Team ist stark. Am Tag danach."]),
        (&["Stefan Vogt", "Stephan Lang"], &["Hallo Stefan, hallo Stephan.", "Stefan fängt an."]),
        (&["Stephan Vogt"], &["Stefan und Stephan kommen beide."]),
        (&["Tom Weiß"], &["Weiß ich nicht. Ich weiß es nicht. Frau Weiss sagt es."]),
        (&["mueller@nordwind.example"], &["Hallo Herr Müller, danke."]),
        (&["Rene Kolb"], &["Hallo René, bis gleich."]),
        (&["Hannah Wolff"], &["Hanno kommt, und ein Wolf ist im Wald."]),
        (&["Paul Kaiser"], &["Pauline kommt, und Paula, und Kaisers Büro."]),
        (&["Mark Stein"], &["Mark, are the stones from Stone Street? A steyn."]),
        (&["info@nordwind.example"], &["Die Infos kommen, und Info ist alles."]),
        (&["Peter Lang"], &["Petra ist krank, und Pete auch. Es dauert lange."]),
        (&["Nico Baum"], &["Nicole fragt Niklas nach den Bäumen."]),
        (&["Ina Kern"], &["Im Kern geht es um Ida und Inka."]),
        (&["Simon Sailer"], &["Simone kauft Seile und ein Seil."]),
        (&["Julia Reh"], &["Julian und Juliane reden über die Reha."]),
        (&["Karl Müller"], &["Möller und Miller sind zwei andere, sagt Karla."]),
        (&["Eva Bauer"], &["Ein Bau dauert. Die Bauern warten, Ewa nicht."]),
        (&["Ida Holm"], &["Die Kundin ist zufrieden, und die Webseite auch."]),
        (&["Ida Holm"], &["Der Himmel war hellblau, Hellblau ist auch die Farbe."]),
        (&["Ida Holm"], &["Jona war im Wal. Johannes nicht, sagt Jonathan."]),
        (&["Ida Holm"], &["We talk about the Kirby theme, Static pages and the Agency."]),
        (&["Ida Holm"], &["Berge und Burgen, Werke und Brenner."]),
        (&["Ida Holm"], &["Das Brennholz und das Bergwerk, sagt Brenner."]),
        (&["Marta Kohl"], &["Martha Kohl? Nein. Cola gibt es, und Kohle."]),
        (&["Kay Lutz"], &["Kai ist da. Am Kai liegt ein Schiff."]),
    ];

    #[test]
    fn finds_misheard_names_and_leaves_the_rest() {
        let try_all = |cases: &mut dyn Iterator<Item = (&[&str], &[&str], &str)>, prefix: &str| {
            let mut wrong = Vec::new();
            for (i, (guests, said, expected)) in cases.enumerate() {
                let mut conn = db::open(&crate::hex::tests::temp_dir(&format!("{prefix}-{i}"))).unwrap();
                db::set_setting(&conn, ai::ABOUT, Some(ABOUT)).unwrap();
                meeting(&mut conn, "m", guests, said);
                let found = found(&conn, "m").unwrap_or_default();
                if found != expected {
                    wrong.push(format!("{guests:?} {said:?}: “{found}” instead of “{expected}”"));
                }
            }
            wrong
        };
        let missed = try_all(&mut HITS.into_iter(), "names-hit");
        let alarms = try_all(&mut FINE.into_iter().chain(MISSED).map(|(g, s)| (g, s, "")), "names-fine");
        assert!(missed.is_empty() && alarms.is_empty(), "missed: {missed:#?}\nfalse: {alarms:#?}");
    }

    #[test]
    fn one_word_per_meeting_and_never_again_once_declined() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("names-once")).unwrap();
        db::set_setting(&conn, ai::ABOUT, Some(ABOUT)).unwrap();
        let said = ["Hallo Herr Maier, hier ist Klara.", "Gut, Herr Maier."];
        meeting(&mut conn, "m1", &["Stefan Mayr", "Clara Noack"], &said);
        for _ in 0..2 {
            assert_eq!(found(&conn, "m1").as_deref(), Some("Maier > Mayr, 2"), "the one in more places");
        }
        spelling::correct(&mut conn, "m1", "Maier", "Mayr").unwrap();
        assert_eq!(found(&conn, "m1"), None, "corrected by hand, and nothing comes after it");
        answer(&conn, "m1", Kind::Word, "Maier", "Mayr", false).unwrap();

        // Not elsewhere either; there is room for the other one.
        spelling::set_corrections(&mut conn, "m1", &vec![]).unwrap();
        meeting(&mut conn, "m2", &["Stefan Mayr", "Clara Noack"], &said);
        assert_eq!(found(&conn, "m2").as_deref(), Some("Klara > Clara, 1"));
        answer(&conn, "m2", Kind::Word, "Klara", "Clara", true).unwrap();
        assert_eq!(found(&conn, "m2"), None);
        meeting(&mut conn, "m3", &["Clara Noack"], &said);
        assert_eq!(found(&conn, "m3").as_deref(), Some("Klara > Clara, 1"), "taken there, wanted here");
        assert_eq!(offers(&conn, "unknown").unwrap(), Offers::default());
    }

    #[test]
    fn people_one_knows_keep_their_names() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("names-known")).unwrap();
        let said = ["Das macht Stefan. Danke, Herr Berens."];
        meeting(&mut conn, "m1", &["Stephan Vogt"], &said);
        meeting(&mut conn, "m2", &["Stefan Lang"], &["Hallo."]);
        assert_eq!(found(&conn, "m1"), None, "a guest of another meeting");
        // Without Jan Behrens there, Hex means someone else.
        (0..3).for_each(|i| meeting(&mut conn, &format!("o{i}"), &["Ida Holm"], &["Und Herr Berens auch."]));
        meeting(&mut conn, "m3", &["Jan Behrens"], &said);
        assert_eq!(found(&conn, "m3"), None);
        conn.execute("UPDATE meetings SET attendees = 'Jan Behrens' WHERE id IN ('o1', 'o2')", []).unwrap();
        assert_eq!(found(&conn, "m3").as_deref(), Some("Berens > Behrens, 1"));
    }

    #[test]
    fn a_folder_has_names_too() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("names-folder")).unwrap();
        meeting(&mut conn, "m1", &[], &["Das ist für Nord Wind und Frau Quarzig."]);
        assert_eq!(found(&conn, "m1"), None);
        let folder = filing::create_folder(&conn, "Nordwind").unwrap();
        filing::place(&mut conn, &["m1".into()], Some(folder), filing::Scope::Auto).unwrap();
        assert_eq!(found(&conn, "m1").as_deref(), Some("Nord Wind > Nordwind, 1"));
    }

    #[test]
    fn the_only_guest_may_be_the_only_other_voice() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("names-voice")).unwrap();
        let said = ["Hallo.", "Hi.", "Los."];
        let voice = |conn: &Connection, id: &str| offers(conn, id).unwrap().speaker;
        meeting(&mut conn, "m1", &["anna.hoffmann@nordwind.example"], &said);
        let anna = Speaker { key: db::OTHERS.into(), now: "Others".into(), name: "Anna Hoffmann".into() };
        assert_eq!(voice(&conn, "m1"), Some(anna));
        for guests in [&["Anna", "Ben"][..], &[], &["info@nordwind.example"], &["a@b.c <a@b.c>"]] {
            meeting(&mut conn, "m2", guests, &said);
            assert_eq!(voice(&conn, "m2"), None, "{guests:?}");
        }
        // Two voices, one of them known to Hex by name, one already named by the user.
        meeting(&mut conn, "m3", &["Anna"], &said);
        conn.execute("UPDATE segments SET speaker = 's1' WHERE meeting_id = 'm3' AND seq = 0", []).unwrap();
        assert_eq!(voice(&conn, "m3"), None);
        conn.execute("UPDATE segments SET speaker = 's1' WHERE meeting_id = 'm3' AND seq = 2", []).unwrap();
        for (name, offered) in [("Speaker 1", true), ("Ben", false)] {
            conn.execute("INSERT OR REPLACE INTO speakers (meeting_id, key, name) VALUES ('m3', 's1', ?1)", [name])
                .unwrap();
            assert_eq!(voice(&conn, "m3").is_some(), offered, "{name}");
        }
        db::rename_speaker(&conn, "m1", db::OTHERS, "Ben").unwrap();
        assert_eq!(voice(&conn, "m1"), None);
        db::rename_speaker(&conn, "m1", db::OTHERS, "").unwrap();
        answer(&conn, "m1", Kind::Speaker, db::OTHERS, "Anna Hoffmann", false).unwrap();
        assert_eq!(voice(&conn, "m1"), None, "declined");
        // That says nothing about another voice.
        conn.execute("UPDATE segments SET speaker = 's1' WHERE meeting_id = 'm1'", []).unwrap();
        assert_eq!(voice(&conn, "m1").map(|s| s.key).as_deref(), Some("s1"));
    }

    #[test]
    fn suggestions_change_the_open_meeting_only_when_taken() {
        let (mut rt, dir, _say) = opened("names-ui", "Text");
        let mut conn = db::open(&dir).unwrap();
        let open = |s: &State| s.open.as_ref().unwrap().offers.clone();
        let first = |s: &State| s.open.as_ref().unwrap().lines()[0].clone();
        let reload = |rt: &mut Runtime<State>| {
            rt.update(|s, tx| {
                s.load_transcript(tx);
                s.load_offers();
            })
        };
        meeting(&mut conn, "m1", &["Stefan Mayr"], &["Hier ist Herr Maier.", "Ja."]);
        reload(&mut rt);
        wait(&mut rt, |s| open(s).word.is_some() && open(s).speaker.is_some() && first(s).text.contains("Maier"));
        assert_eq!(first(&rt.state).speaker, "Others", "nothing by itself");

        // One at a time. Hex is not told, unless one goes through the window that asks, which has the right name already.
        rt.update(|s, _| s.transcript_open = true);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("offer-take").is_some());
        click(&mut rt, "offer-teach");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("correct-save").is_some() && first(&rt.state).text.contains("Maier"));
        rt.update(crate::detail::close_overlay);
        rt.frame(1.0 / 60.0);
        click(&mut rt, "offer-take");
        wait(&mut rt, |s| first(s).text == "Hier ist Herr Mayr.");
        wait(&mut rt, |s| s.manage.note.as_ref().is_some_and(|n| n.undo.is_some() && !n.text.contains("Hex")));
        // The other one follows.
        wait(&mut rt, |s| open(s).speaker.is_some() && open(s).word.is_none());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("offer-teach").is_none());
        click(&mut rt, "offer-take");
        wait(&mut rt, |s| first(s).speaker == "Stefan Mayr");
        reload(&mut rt);
        rt.state.back.as_ref().unwrap().store.flush();
        rt.frame(1.0 / 60.0);
        assert_eq!(open(&rt.state), Offers::default());

        meeting(&mut conn, "m2", &["Stefan Mayr"], &["Hier ist Herr Maier.", "Ja."]);
        rt.update(|s, tx| {
            s.open("m2".into(), None, tx);
            s.load_offers();
        });
        wait(&mut rt, |s| open(s).word.is_some());
        rt.update(|s, tx| {
            s.dismiss_offer(Kind::Word, tx);
            s.dismiss_offer(Kind::Speaker, tx);
            assert_eq!(open(s), Offers::default());
            s.load_offers();
        });
        rt.state.back.as_ref().unwrap().store.flush();
        rt.frame(1.0 / 60.0);
        assert_eq!(open(&rt.state), Offers::default(), "for good");
        assert!(first(&rt.state).text.contains("Maier"));
    }

    #[test]
    fn names_from_meet_take_one_click() {
        let (mut rt, dir, _say) = opened("names-meet", "Text");
        let mut conn = db::open(&dir).unwrap();
        meeting(&mut conn, "m1", &["Stefan Mayr"], &["Hier ist Herr Maier.", "Ja.", "Gut."]);
        conn.execute_batch(
            "INSERT INTO meet_lines (meeting_id, start_ms, end_ms, voice, name)
                 VALUES ('m1', 0, 9000, 1, 'Anna'), ('m1', 20000, 29000, 2, 'Ben')",
        )
        .unwrap();
        let speakers = |s: &State| {
            let lines = s.open.as_ref().unwrap().lines();
            lines.iter().map(|l| l.speaker.clone()).collect::<Vec<_>>().join(" ")
        };
        let offers = |s: &State| s.open.as_ref().unwrap().offers.clone();
        rt.update(|s, tx| {
            s.transcript_open = true;
            s.load_transcript(tx);
            s.load_offers();
        });
        wait(&mut rt, |s| offers(s).word.is_some() && speakers(s) == "Others Me Others");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "offer-dismiss");
        rt.frame(1.0 / 60.0);
        assert_eq!((offers(&rt.state).word, offers(&rt.state).meet.len()), (None, 2));
        click(&mut rt, "offer-take");
        wait(&mut rt, |s| speakers(s) == "Anna Me Ben");
        wait(&mut rt, |s| s.manage.note.as_ref().is_some_and(|n| n.text == "Named Anna and Ben." && n.next.is_some()));
        rt.update(|s, tx| s.undo(tx));
        wait(&mut rt, |s| speakers(s) == "Others Me Others" && offers(s).meet.len() == 2);
        // The one about the only guest comes after it, never next to it.
        rt.update(|s, tx| s.dismiss_offer(Kind::Meet, tx));
        assert!(offers(&rt.state).meet.is_empty() && offers(&rt.state).speaker.is_some());
        rt.state.back.as_ref().unwrap().store.flush();
        assert_eq!(voices::offer(&conn, "m1").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn nobody_takes_names_from_meet_unseen() {
        let (mut rt, dir, _say) = opened("names-meet-all", "Text");
        let mut conn = db::open(&dir).unwrap();
        meeting(&mut conn, "m1", &[], &["Eins.", "Ja.", "Zwei.", "Ja.", "Drei.", "Ja.", "Vier."]);
        let add = |i: i64, name: &str| {
            let sql = "INSERT INTO meet_lines (meeting_id, start_ms, end_ms, voice, name) VALUES ('m1', ?1, ?1 + 9000, ?1, ?2)";
            conn.execute(sql, params![i * 20_000, name]).unwrap();
        };
        (0..).zip(["Anna", "Ben", "Cem", "Dora"]).for_each(|(i, name)| add(i, name));
        let offers = |s: &State| s.open.as_ref().unwrap().offers.clone();
        rt.update(|s, tx| {
            s.transcript_open = true;
            s.load_transcript(tx);
            s.load_offers();
        });
        wait(&mut rt, |s| offers(s).meet.len() == 4);
        rt.frame(1.0 / 60.0);
        click(&mut rt, "offer-take");
        rt.frame(1.0 / 60.0);
        click(&mut rt, "offer-take");
        assert!(
            offers(&rt.state).meet_all.is_some() && offers(&rt.state).meet.len() == 4,
            "a double click only shows them"
        );
        std::thread::sleep(Duration::from_millis(750));
        // Something else has come up meanwhile.
        conn.execute("UPDATE meet_lines SET name = 'Eva' WHERE name = 'Dora'", []).unwrap();
        rt.frame(1.0 / 60.0);
        click(&mut rt, "offer-take");
        rt.state.back.as_ref().unwrap().store.flush();
        let sql = "SELECT group_concat(name, ' ') FROM (SELECT name FROM meet_lines WHERE taken ORDER BY start_ms)";
        assert_eq!(conn.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap(), "Anna Ben Cem");
    }

    #[test]
    fn a_few_names_and_how_many_more() {
        let all = ["Anna", "Ben", "Cem", "Dora", "Eva"].map(String::from);
        let shown = (1..=5).map(|n| listed(&all[..n])).collect::<Vec<_>>();
        assert_eq!(
            shown,
            ["Anna", "Anna and Ben", "Anna, Ben and Cem", "Anna, Ben and 2 more", "Anna, Ben and 3 more"]
        );
    }
}
