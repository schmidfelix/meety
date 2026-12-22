//! Names the speech recognition gets wrong: teaches them to Hex through its vocabulary, which also applies to meetings
//! from the next piece of audio on, and corrects them in existing meetings without touching what Hex wrote.

use std::ops::Range;

use rusqlite::{Connection, TransactionBehavior};
use serde_json::Value;

use crate::db::{self, Result};
use crate::live::{Hex, clean};

/// Hex's own limit for terms and spellings.
const MAX_CHARS: usize = 64;

/// Both cleaned up, or a sentence about what is wrong with them.
pub fn check(heard: &str, correct: &str) -> std::result::Result<(String, String), String> {
    let (heard, correct) = (clean(heard), clean(correct));
    if heard.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
        return Err("Choose the misheard word first. It needs at least two letters.".into());
    }
    if !correct.chars().any(char::is_alphanumeric) {
        return Err("Enter the correct spelling.".into());
    }
    if [&heard, &correct].iter().any(|s| s.chars().count() > MAX_CHARS) {
        return Err(format!("That is too long. Choose a name of at most {MAX_CHARS} characters."));
    }
    // Hex takes a comma for the start of the next spelling.
    if heard.contains(',') || correct.contains(',') {
        return Err("Names with a comma do not work. Correct one name at a time.".into());
    }
    if heard == correct {
        return Err("Both spellings are the same.".into());
    }
    Ok((heard, correct))
}

impl Hex {
    /// From now on, Hex writes `correct` wherever it would write `heard`, in meetings and dictation. Existing
    /// transcripts stay as they are. `true`: the term is new to Hex, so `forget` can undo this. Blocks for a moment.
    pub fn teach(&self, heard: &str, correct: &str) -> std::result::Result<bool, String> {
        let (heard, correct) = check(heard, correct)?;
        if same(&heard, &correct) {
            return Err("Hex ignores differences in upper and lower case only.".into());
        }
        let known = self.vocabulary()?;
        if known.iter().any(|(term, _)| same(term, &heard)) {
            return Err(format!("“{heard}” is itself a term in the vocabulary of Hex. Remove it there first."));
        }
        let other = known.iter().find(|(term, heards)| !same(term, &correct) && heards.iter().any(|h| same(h, &heard)));
        if let Some((term, _)) = other {
            return Err(format!("Hex already writes “{term}” for “{heard}”. Change that in Hex under Vocabulary."));
        }
        // Everything after "--" is text, even with a dash in front.
        self.call(&["vocabulary", "add", "--json", &format!("--sounds-like={heard}"), "--", &correct])
            .map_err(|e| e.message)?;
        Ok(!known.iter().any(|(term, _)| same(term, &correct)))
    }

    /// Undoes a `teach` that returned `true`. Hex only removes whole terms, so this refuses once there is more to it
    /// than this one spelling.
    pub fn forget(&self, heard: &str, correct: &str) -> std::result::Result<(), String> {
        let (heard, correct) = check(heard, correct)?;
        match self.vocabulary()?.iter().find(|(term, _)| same(term, &correct)) {
            None => Ok(()),
            Some((_, heards)) if heards.len() == 1 && same(&heards[0], &heard) => {
                self.call(&["vocabulary", "remove", "--json", "--", &correct]).map(|_| ()).map_err(|e| e.message)
            }
            _ => Err(format!("“{correct}” was changed in Hex meanwhile. Edit it there under Vocabulary.")),
        }
    }

    /// Terms with their misheard spellings.
    fn vocabulary(&self) -> std::result::Result<Vec<(String, Vec<String>)>, String> {
        let reply = self.call(&["vocabulary", "list", "--json"]).map_err(|e| e.message)?;
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let list = |v: &Value| v.as_array().map(|l| l.iter().map(text).collect()).unwrap_or_default();
        let entries = reply["entries"].as_array().ok_or("Hex gave no clear answer. An update of Hex may help.")?;
        Ok(entries.iter().map(|e| (text(&e["term"]), list(&e["sounds_like"]))).collect())
    }
}

/// A sentence to show before `teach` if Hex would then replace more than a misheard name.
// ponytail: English words come from the list in macOS, those of other languages only from what was said in meetings, and
// nouns written in upper case only count by how often they occur. The spelling dictionaries of macOS would know more.
pub fn warning(conn: &Connection, heard: &str) -> Result<Option<String>> {
    let heard = clean(heard);
    let seen = seen(conn, &heard)?;
    let (lines, meetings) = (seen.lines, seen.meetings.len());
    let everywhere = "Hex would replace it every time, also in dictation.";
    Ok(if seen.is_ordinary(&heard) {
        Some(format!("“{heard}” also looks like an ordinary word. {everywhere}"))
    } else if lines >= 10 || meetings >= 3 {
        let plural = if meetings == 1 { "" } else { "s" };
        Some(format!("“{heard}” occurs in {lines} lines of {meetings} meeting{plural}. {everywhere}"))
    } else {
        None
    })
}

/// Where a word occurs in all transcripts, as Hex wrote them.
#[derive(Default)]
pub struct Seen {
    lines: usize,
    pub meetings: Vec<String>,
    /// Once at least without a capital.
    small: bool,
}

impl Seen {
    pub fn is_ordinary(&self, word: &str) -> bool {
        let listed = || {
            let words = std::fs::read_to_string("/usr/share/dict/words").unwrap_or_default();
            words.lines().any(|w| w == word.to_lowercase())
        };
        self.small || listed()
    }
}

pub fn seen(conn: &Connection, word: &str) -> Result<Seen> {
    let mut q = conn.prepare("SELECT meeting_id, text FROM segments ORDER BY meeting_id")?;
    let mut rows = q.query([])?;
    let mut seen = Seen::default();
    while let Some(row) = rows.next()? {
        let (id, text): (String, String) = (row.get(0)?, row.get(1)?);
        let found = find(&text, &[word]);
        if found.is_empty() {
            continue;
        }
        seen.lines += 1;
        if seen.meetings.last() != Some(&id) {
            seen.meetings.push(id);
        }
        seen.small |= found.iter().any(|(at, _)| !text[at.clone()].contains(char::is_uppercase));
    }
    Ok(seen)
}

/// The words that `range` touches, if they could be a name.
pub fn name_at(text: &str, range: Range<usize>) -> Option<String> {
    let mut chosen = text.get(range.clone())?.trim_matches(|c: char| !c.is_alphanumeric());
    if chosen.is_empty() {
        return None;
    }
    let mut at = range.start + text[range].find(chosen)?;
    let before = text[..at].chars().rev().take_while(|c| c.is_alphanumeric()).map(char::len_utf8).sum::<usize>();
    let end = at + chosen.len();
    let after = text[end..].chars().take_while(|c| c.is_alphanumeric()).map(char::len_utf8).sum::<usize>();
    at -= before;
    chosen = &text[at..end + after];
    // Any other spelling will do to see whether this one could be corrected.
    (chosen.split_whitespace().count() <= 4 && check(chosen, "Aa").is_ok()).then(|| clean(chosen))
}

/// How often `heard` occurs in `text`, as `correct` counts it.
pub fn count(text: &str, heard: &str) -> usize {
    find(text, &[heard]).len()
}

/// Misheard and correct, for one meeting.
pub type Corrections = Vec<(String, String)>;

/// Shows `heard` as `correct` in this meeting from now on: in the transcript, in search, for the AI and thus in the
/// next summary. Returns the number of lines with it; if there is none, nothing is stored. To undo it, pass what
/// `corrections` said before to `set_corrections`.
pub fn correct(conn: &mut Connection, id: &str, heard: &str, correct: &str) -> Result<usize> {
    let (heard, correct) = check(heard, correct)?;
    let lines = db::transcript(conn, id)?.lines;
    let count = lines.iter().filter(|l| !find(&l.text, &[&heard]).is_empty()).count();
    if count > 0 {
        let mut all = corrections(conn, id)?;
        // The user sees earlier corrections, so `heard` may be the result of one.
        all.iter_mut().filter(|(_, c)| same(c, &heard)).for_each(|(_, c)| c.clone_from(&correct));
        all.retain(|(h, _)| !same(h, &heard));
        all.push((heard, correct));
        set_corrections(conn, id, &all)?;
    }
    Ok(count)
}

pub fn corrections(conn: &Connection, id: &str) -> Result<Corrections> {
    let mut q = conn.prepare("SELECT heard, correct FROM corrections WHERE meeting_id = ?1 ORDER BY heard")?;
    Ok(q.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}

/// Replaces all corrections of a meeting; without any, it shows again what Hex wrote.
pub fn set_corrections(conn: &mut Connection, id: &str, all: &Corrections) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM corrections WHERE meeting_id = ?1", [id])?;
    for (heard, correct) in all {
        tx.execute("INSERT INTO corrections VALUES (?1, ?2, ?3)", [id, heard, correct])?;
    }
    db::index_transcript(&tx, id)?;
    tx.commit()?;
    Ok(())
}

/// `text` with every misheard name replaced.
pub fn corrected(text: &str, all: &Corrections) -> String {
    // Correct names are looked for as well: with "Next" for "Next.js", an existing "Next.js" stays whole.
    let names: Vec<&str> = all.iter().map(|(h, _)| h.as_str()).chain(all.iter().map(|(_, c)| c.as_str())).collect();
    let (mut out, mut at) = (String::new(), 0);
    for (range, i) in find(text, &names) {
        out += &text[at..range.start];
        out += &all[i % all.len()].1;
        at = range.end;
    }
    out + &text[at..]
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Where `names` occur as whole words in any case, with the index of the name. The longest one wins, the first one
/// if they are equally long.
fn find(text: &str, names: &[&str]) -> Vec<(Range<usize>, usize)> {
    let mut found = Vec::new();
    let (mut at, mut before) = (0, None);
    while let Some(c) = text[at..].chars().next() {
        let starts = !before.is_some_and(char::is_alphanumeric);
        let ends = names.iter().map(|name| if starts { matches(&text[at..], name) } else { None });
        let longest =
            ends.enumerate().filter_map(|(i, len)| Some((len?, i))).max_by_key(|(len, i)| (*len, usize::MAX - i));
        let end = at + longest.map_or(c.len_utf8(), |(len, _)| len);
        if let Some((_, i)) = longest {
            found.push((at..end, i));
        }
        before = text[at..end].chars().next_back();
        at = end;
    }
    found
}

/// Length of `name` at the start of `text`, if it ends there with a word.
fn matches(text: &str, name: &str) -> Option<usize> {
    let mut rest = text.chars();
    let alike = |a: char, b: char| a == b || a.is_whitespace() && b == ' ' || a.to_lowercase().eq(b.to_lowercase());
    if name.is_empty() || !name.chars().all(|n| rest.next().is_some_and(|t| alike(t, n))) {
        return None;
    }
    let len = text.len() - rest.as_str().len();
    (!rest.next().is_some_and(char::is_alphanumeric)).then_some(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::live::tests::{answer, asked, fake};

    const LIST: &str =
        r#"{"status":"vocabulary","entries":[{"term":"Winkler","sounds_like":["Winkla"]},{"term":"Synter"}]}"#;

    #[test]
    fn teaches_hex_without_a_shell_and_never_harms_other_terms() {
        let hex = fake("vokabular");
        answer(&hex, 0, LIST);
        assert_eq!(hex.teach(" -Mei;er\n$(x) ", "--Meyer"), Ok(true));
        let add = "vocabulary|add|--json|--sounds-like=-Mei;er $(x)|--|--Meyer|\n";
        assert_eq!(asked(&hex), format!("vocabulary|list|--json|\n{add}"));
        assert_eq!(hex.teach("Winkel A", "winkler"), Ok(false), "the user's own term, so no undo");

        answer(&hex, 0, LIST);
        assert!(hex.teach("synter", "Center").unwrap_err().contains("itself a term"));
        assert!(hex.teach("winkla", "Vinkla").unwrap_err().contains("already writes “Winkler”"));
        assert!(hex.forget("Synta", "Synter").is_err(), "not only this spelling");
        assert_eq!(hex.forget("Meier", "Meyer"), Ok(()), "already gone");
        assert!(!asked(&hex).contains("add") && !asked(&hex).contains("remove"));
        assert_eq!(hex.forget("winkla", "Winkler"), Ok(()));
        assert!(asked(&hex).ends_with("\nvocabulary|remove|--json|--|Winkler|\n"));

        answer(&hex, 0, LIST);
        let long = "ä".repeat(65);
        for (heard, correct) in
            [("", "Anna"), ("!x", "Anna"), ("Ana", " - "), ("Ana,Hanna", "Anna"), ("Ana", "A, B"), ("Ana", "Ana")]
        {
            assert!(hex.teach(heard, correct).is_err(), "{heard} {correct}");
        }
        assert!(
            hex.teach(&long, "Anna").is_err() && hex.teach("Ana", &long).is_err() && hex.teach("anna", "Anna").is_err()
        );
        assert_eq!(asked(&hex), "", "refused before asking Hex");
        answer(&hex, 3, "");
        assert!(hex.teach("Ana", "Anna").unwrap_err().contains("not running"));
        answer(&hex, 0, "{\"status\":\"done\"}");
        assert!(hex.teach("Ana", "Anna").is_err(), "no list, no change");
    }

    #[test]
    fn corrections_show_everywhere_and_the_original_stays() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("korrektur")).unwrap();
        let mut m = db::tests::meeting("m1", 1);
        let original = "Frau Quarzig, QUARZIG und Quarzigs. Next, next.js";
        m.segments[0].text = original.into();
        db::save(&mut conn, &m).unwrap();
        let shown = |c: &Connection| db::transcript(c, "m1").unwrap().lines[0].text.clone();
        let hits = db::tests::hits;
        assert_eq!(correct(&mut conn, "m1", "fehlt", "Anna").unwrap(), 0);
        assert!(corrections(&conn, "m1").unwrap().is_empty());
        assert_eq!(correct(&mut conn, "m1", "quarzig", "Kwarcik").unwrap(), 1);
        assert_eq!(correct(&mut conn, "m1", "next", "Next.js").unwrap(), 1);
        let first = "Frau Kwarcik, Kwarcik und Quarzigs. Next.js, Next.js";
        assert_eq!(shown(&conn), first);
        assert_eq!((hits(&conn, "Kwarcik"), hits(&conn, "Quarzig,")), (1, 0));
        // Corrected once more, from what is shown now, and undone.
        let before = corrections(&conn, "m1").unwrap();
        assert_eq!(correct(&mut conn, "m1", "Kwarcik", "Kwarczik").unwrap(), 1);
        assert_eq!(shown(&conn), first.replace("Kwarcik", "Kwarczik"));
        set_corrections(&mut conn, "m1", &before).unwrap();
        assert_eq!(shown(&conn), first);

        // Survives a new import, and references stay valid.
        db::save(&mut conn, &m).unwrap();
        assert_eq!((shown(&conn).as_str(), hits(&conn, "Kwarcik")), (first, 1));
        assert_eq!(db::transcript(&conn, "m1").unwrap().version, 1);
        set_corrections(&mut conn, "m1", &vec![]).unwrap();
        assert_eq!(shown(&conn), original);
        assert_eq!((hits(&conn, "Kwarcik"), hits(&conn, "Quarzig,")), (0, 1));
    }

    #[test]
    fn a_selection_becomes_whole_words() {
        let text = "Frau Österle-Quarzig, und Müllers Büro";
        let at = |part: &str| name_at(text, text.find(part).unwrap()..text.find(part).unwrap() + part.len());
        for (part, name) in [("sterle-Qua", "Österle-Quarzig"), (" Mül", "Müllers"), ("g,", "Quarzig")] {
            assert_eq!(at(part).as_deref(), Some(name));
        }
        assert_eq!((at(", "), at("Quarzig, und")), (None, None));
        assert_eq!(
            (name_at("Anna von der Au", 0..15).is_some(), name_at("a sentence is no name", 0..21)),
            (true, None)
        );
    }

    #[test]
    fn warns_about_words_hex_would_replace_too_often() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("alltagswort")).unwrap();
        for i in 1..=3 {
            let mut m = db::tests::meeting(&format!("m{i}"), i);
            m.segments[0].text = "Herr Quarzig fragt nach dem Übermut, wobei die Quarzigen fehlen.".into();
            m.segments[0].text += if i == 1 { " Frau Brömsel auch." } else { "" };
            db::save(&mut conn, &m).unwrap();
        }
        let warn = |heard| warning(&conn, heard).unwrap().unwrap_or_default();
        assert!(warn("quarzig").contains("3 lines of 3 meetings"));
        assert!(warn("Wobei").contains("ordinary word"), "in lower case in the transcripts");
        assert!(warn("Center").contains("ordinary word"), "in the list of macOS");
        assert_eq!(warn("Brömsel"), "");
        assert_eq!(warn("Quarz"), "", "only a part of a word");
    }
}
