//! Who said which line, from what the browser knows about a call in Google Meet and the voices Hex tells apart. The
//! limits in here come from measurements with made-up calls. Rather no name than a wrong one.

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::db::Result;
use crate::live::micros;
use crate::{names, trash};

/// One voice was audible, in Unix time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Heard {
    pub voice: u32,
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Whom a voice belongs to. Several can have the same name.
#[derive(Clone, Debug, PartialEq)]
pub struct Named {
    pub voice: u32,
    pub name: String,
    /// From 0 to 1.
    pub sure: f64,
}

/// Keeps what the browser says while `recording`, the id from Hex, runs. The latest name of a voice counts. The caller
/// has checked everything. What comes after the import, or for something deleted, is too late.
#[cfg_attr(not(test), expect(dead_code, reason = "called by the receiver"))]
pub fn keep(conn: &mut Connection, recording: &str, heard: &[Heard], named: &[Named]) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let imported = "SELECT EXISTS (SELECT 1 FROM meetings WHERE id = ?1)";
    if tx.query_row(imported, [recording], |r| r.get(0))? || trash::is_deleted(&tx, recording)? {
        return Ok(());
    }
    for h in heard {
        let sql = "INSERT OR IGNORE INTO heard (recording_id, voice, start_ms, end_ms) VALUES (?1, ?2, ?3, ?4)";
        tx.execute(sql, params![recording, h.voice, h.start_ms, h.end_ms])?;
    }
    for n in named {
        let sql = "INSERT OR REPLACE INTO heard_names (recording_id, voice, name, sure) VALUES (?1, ?2, ?3, ?4)";
        tx.execute(sql, params![recording, n.voice, n.name, n.sure])?;
    }
    Ok(tx.commit()?)
}

/// What the browser has heard goes after this long, even if Hex never finishes the recording.
const MAX_AGE_MS: i64 = 3 * 24 * 3_600_000;

/// Finds out who said which line of a meeting that was just imported, and drops what the browser heard. `start_ms`:
/// when its transcript begins, in Unix time. Lines of people Hex knows by name are left alone.
// ponytail: only once and by the times of the lines. If Hex cuts them anew later, those have no name from Meet anymore.
pub fn settle(conn: &mut Connection, id: &str, start_ms: i64) -> Result<()> {
    let heard: Vec<Heard> = conn
        .prepare("SELECT voice, start_ms - ?2, end_ms - ?2 FROM heard WHERE recording_id = ?1")?
        .query_map(params![id, start_ms], |r| Ok(Heard { voice: r.get(0)?, start_ms: r.get(1)?, end_ms: r.get(2)? }))?
        .collect::<rusqlite::Result<_>>()?;
    if heard.is_empty() {
        return Ok(());
    }
    let named: Vec<Named> = conn
        .prepare("SELECT voice, name, sure FROM heard_names WHERE recording_id = ?1")?
        .query_map([id], |r| Ok(Named { voice: r.get(0)?, name: r.get(1)?, sure: r.get(2)? }))?
        .collect::<rusqlite::Result<_>>()?;
    let rows: Vec<(i64, i64, Option<String>, Option<String>)> = conn
        .prepare(
            "SELECT start_ms, end_ms, speaker, name FROM segments s
             LEFT JOIN speakers p ON p.meeting_id = s.meeting_id AND p.key = s.speaker
             WHERE s.meeting_id = ?1 AND source = 'system'",
        )?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let lines =
        rows.iter().map(|(start_ms, end_ms, v, _)| Line { start_ms: *start_ms, end_ms: *end_ms, voice: v.as_deref() });
    let said = assign(&lines.collect::<Vec<_>>(), heard, &named);

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for ((start_ms, end_ms, _, known), said) in rows.iter().zip(said) {
        let Some((voice, name)) = said.filter(|_| known.as_ref().is_none_or(|n| names::unnamed(n))) else { continue };
        let sql = "INSERT OR REPLACE INTO meet_lines (meeting_id, start_ms, end_ms, voice, name)
                   SELECT id, ?2, ?3, ?4, ?5 FROM meetings WHERE id = ?1";
        tx.execute(sql, params![id, start_ms, end_ms, voice, name])?;
    }
    forget(&tx, &json!([id]).to_string())?;
    forget_old(&tx)?;
    Ok(tx.commit()?)
}

/// Drops what the browser has heard during these recordings, a JSON list.
pub fn forget(tx: &Transaction, recordings: &str) -> Result<()> {
    for table in ["heard", "heard_names"] {
        let sql = format!("DELETE FROM {table} WHERE recording_id IN (SELECT value FROM json_each(?1))");
        tx.execute(&sql, [recordings])?;
    }
    Ok(())
}

/// The same for recordings that came to nothing.
pub fn forget_old(tx: &Transaction) -> Result<()> {
    let sql = "DELETE FROM heard WHERE recording_id IN
                   (SELECT recording_id FROM heard GROUP BY recording_id HAVING max(end_ms) < ?1)";
    tx.execute(sql, [micros() / 1000 - MAX_AGE_MS])?;
    tx.execute("DELETE FROM heard_names WHERE recording_id NOT IN (SELECT recording_id FROM heard)", [])?;
    Ok(())
}

/// A line that has a name from Meet, unless the user has named that voice. `?1` is the meeting.
const OPEN: &str = "meeting_id = ?1 AND NOT taken AND EXISTS (SELECT 1 FROM segments s
    WHERE s.meeting_id = ?1 AND s.source = 'system' AND s.start_ms = meet_lines.start_ms AND s.end_ms = meet_lines.end_ms
        AND NOT EXISTS (SELECT 1 FROM speaker_names n WHERE n.meeting_id = ?1 AND n.key = coalesce(s.speaker, 'system')))";

/// The names to suggest, in the order they speak.
pub fn offer(conn: &Connection, id: &str) -> Result<Vec<String>> {
    let sql = format!("SELECT name FROM meet_lines WHERE {OPEN} GROUP BY name ORDER BY min(start_ms)");
    Ok(conn.prepare(&sql)?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// Gives the lines their names.
pub fn take(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(&format!("UPDATE meet_lines SET taken = 1 WHERE {OPEN}"), [id])?;
    Ok(())
}

/// Takes the names away again.
pub fn give_back(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("UPDATE meet_lines SET taken = 0 WHERE meeting_id = ?1", [id])?;
    Ok(())
}

/// The user does not want them.
pub fn dismiss(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("DELETE FROM meet_lines WHERE meeting_id = ?1 AND NOT taken", [id])?;
    Ok(())
}

/// A line of the transcript that is not from the user's microphone.
#[derive(Clone, Copy, Debug)]
pub struct Line<'a> {
    pub start_ms: i64,
    pub end_ms: i64,
    /// The voice, if Hex can tell.
    pub voice: Option<&'a str>,
}

/// Who said each line, as voice and name, `None` if that is not clear. All times count from the same moment, give or
/// take a few seconds.
pub fn assign(lines: &[Line], mut heard: Vec<Heard>, named: &[Named]) -> Vec<Option<(u32, String)>> {
    let names: HashMap<u32, &str> = named.iter().map(|n| (n.voice, n.name.as_str())).collect();
    one_voice_each(&mut heard, &names);
    let late = delay(lines, &heard);
    heard.iter_mut().for_each(|h| (h.start_ms, h.end_ms) = (h.start_ms - late, h.end_ms - late));
    let voices = same_voices(lines, &heard);
    let who = |l: &Line| {
        let shares = shares(l, &heard);
        // Where the browser heard somebody but is not sure who, the voice is no better.
        if shares.is_empty() {
            return voices.get(l.voice?).copied();
        }
        let (voice, ms) = leader(&shares, 80)?;
        (ms >= 250 && ms * 100 >= 40 * (l.end_ms - l.start_ms)).then_some(voice)
    };
    lines.iter().map(|l| who(l).and_then(|voice| Some((voice, names.get(&voice)?.to_string())))).collect()
}

/// How long each voice was audible during a line.
fn shares(line: &Line, heard: &[Heard]) -> BTreeMap<u32, i64> {
    let mut shares = BTreeMap::new();
    for h in heard {
        let both = line.end_ms.min(h.end_ms) - line.start_ms.max(h.start_ms);
        if both > 0 {
            *shares.entry(h.voice).or_default() += both;
        }
    }
    shares
}

/// Who has at least this part of the time, and how much that is.
fn leader(shares: &BTreeMap<u32, i64>, percent: i64) -> Option<(u32, i64)> {
    let (voice, ms) = shares.iter().max_by_key(|(_, ms)| **ms)?;
    (ms * 100 >= percent * shares.values().sum::<i64>()).then_some((*voice, *ms))
}

/// Which voice from Hex is which one in the browser. Only counts while Hex hears no other one. A person can have several;
/// one that Hex made of several people belongs to nobody.
fn same_voices<'a>(lines: &[Line<'a>], heard: &[Heard]) -> HashMap<&'a str, u32> {
    let mut common: HashMap<&str, BTreeMap<u32, i64>> = HashMap::new();
    for l in lines {
        let Some(voice) = l.voice else { continue };
        let other = |o: &Line| o.voice.is_some_and(|v| v != voice) && o.start_ms < l.end_ms && o.end_ms > l.start_ms;
        if !lines.iter().any(other) {
            let all = common.entry(voice).or_default();
            shares(l, heard).into_iter().for_each(|(v, ms)| *all.entry(v).or_default() += ms);
        }
    }
    let sure = |all: &BTreeMap<u32, i64>| leader(all, 90).filter(|(_, ms)| *ms >= 5_000);
    common.iter().filter_map(|(voice, all)| Some((*voice, sure(all)?.0))).collect()
}

/// Somebody who reloads the page comes back as another voice of the same name. Two people of the same name are there at
/// the same time.
fn one_voice_each(heard: &mut [Heard], names: &HashMap<u32, &str>) {
    let mut times: BTreeMap<u32, (i64, i64)> = BTreeMap::new();
    for h in heard.iter() {
        let (from, to) = times.entry(h.voice).or_insert((h.start_ms, h.end_ms));
        (*from, *to) = (h.start_ms.min(*from), h.end_ms.max(*to));
    }
    let mut order: Vec<_> = times.into_iter().collect();
    order.sort_by_key(|(_, (from, _))| *from);
    let mut people: Vec<(u32, i64)> = Vec::new();
    let mut first: HashMap<u32, u32> = HashMap::new();
    for (voice, (from, to)) in order {
        let name = names.get(&voice);
        match people.iter_mut().find(|(p, until)| name.is_some() && names.get(p) == name && *until <= from) {
            Some((person, until)) => {
                first.insert(voice, *person);
                *until = to;
            }
            None => people.push((voice, to)),
        }
    }
    heard.iter_mut().for_each(|h| h.voice = first.get(&h.voice).copied().unwrap_or(h.voice));
}

/// By how much the browser is late, up to five seconds: where most of what it heard falls into lines. With less than
/// half a minute that could be chance.
fn delay(lines: &[Line], heard: &[Heard]) -> i64 {
    const STEP: i64 = 50;
    let steps = |start: i64, end: i64| start.div_euclid(STEP)..end.div_euclid(STEP);
    let said: HashSet<i64> = lines.iter().flat_map(|l| steps(l.start_ms, l.end_ms)).collect();
    let heard: HashSet<i64> = heard.iter().flat_map(|h| steps(h.start_ms, h.end_ms)).collect();
    if heard.len() < 600 {
        return 0;
    }
    let fits = |late: i64| heard.iter().filter(|h| said.contains(&(*h - late))).count();
    (-100..=100).max_by_key(|late| (fits(*late), -late.abs())).unwrap_or(0) * STEP
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn keeps_what_comes_before_the_import() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("voices-keep")).unwrap();
        let count = |conn: &Connection| -> (i64, Option<String>) {
            let sql = "SELECT (SELECT count(*) FROM heard), (SELECT group_concat(name) FROM heard_names)";
            conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
        };
        let heard = Heard { voice: 7, start_ms: 1_000, end_ms: 2_000 };
        let named = |name: &str| Named { voice: 7, name: name.into(), sure: 0.8 };
        keep(&mut conn, "m1", &[heard, heard], &[named("Anna")]).unwrap();
        keep(&mut conn, "m1", &[heard], &[named("Anna Berg")]).unwrap();
        assert_eq!(count(&conn), (1, Some("Anna Berg".into())));

        db::save(&mut conn, &db::tests::meeting("m2", 1)).unwrap();
        keep(&mut conn, "m2", &[heard], &[named("Ben")]).unwrap();
        trash::delete(&mut conn, &["m2".into()], 1).unwrap();
        keep(&mut conn, "m2", &[heard], &[named("Ben")]).unwrap();
        assert_eq!(count(&conn), (1, Some("Anna Berg".into())), "too late");
    }

    fn heard(all: &[(u32, i64, i64)]) -> Vec<Heard> {
        all.iter()
            .map(|(voice, start_ms, end_ms)| Heard { voice: *voice, start_ms: *start_ms, end_ms: *end_ms })
            .collect()
    }

    /// The first letters of the names, `-` for nobody. Voices are named "Anna", "Ben" and so on, from 1.
    fn who(lines: &[(i64, i64, &'static str)], heard: &[(u32, i64, i64)]) -> String {
        let names = ["Anna", "Ben", "Cem", "Anna", "Anna"];
        let named: Vec<_> = (1..).zip(names).map(|(voice, n)| Named { voice, name: n.into(), sure: 0.8 }).collect();
        let line = |l: &(i64, i64, &'static str)| Line {
            start_ms: l.0,
            end_ms: l.1,
            voice: Some(l.2).filter(|v| !v.is_empty()),
        };
        let lines: Vec<_> = lines.iter().map(line).collect();
        let said = assign(&lines, self::heard(heard), &named);
        said.iter().map(|s| s.as_ref().map_or('-', |(_, n)| n.chars().next().unwrap())).collect()
    }

    #[test]
    fn a_line_needs_one_clear_speaker() {
        let two = [(1, 0, 3_000), (2, 3_000, 6_000)];
        assert_eq!(who(&[(0, 2_900, ""), (3_100, 6_000, ""), (2_000, 4_000, ""), (9_000, 9_900, "")], &two), "AB--");
        // Somebody else says a word meanwhile, or half as much.
        assert_eq!(who(&[(0, 10_000, "")], &[(1, 0, 9_000), (2, 4_000, 5_000)]), "A");
        assert_eq!(who(&[(0, 10_000, "")], &[(1, 0, 9_000), (2, 4_000, 8_500)]), "-");
        // Too little of the line, or of anything.
        assert_eq!(who(&[(0, 10_000, "")], &[(1, 0, 3_900)]), "-");
        assert_eq!(who(&[(0, 10_000, "")], &[(1, 0, 4_000)]), "A");
        assert_eq!(who(&[(0, 400, "")], &[(1, 0, 200)]), "-");
        // Somebody without a name, and nothing from the browser at all.
        assert_eq!(who(&[(0, 3_000, "s1")], &[(9, 0, 3_000)]), "-");
        assert_eq!(who(&[(0, 3_000, "s1"), (3_000, 6_000, "")], &[]), "--");
    }

    #[test]
    fn a_voice_gets_its_name_only_with_enough_in_common() {
        // The browser comes in late, or leaves early.
        let lines = [(0, 6_000, "s1"), (6_000, 12_000, "s2"), (20_000, 23_000, "s1"), (24_000, 27_000, "s2")];
        assert_eq!(who(&lines, &[(1, 0, 6_000), (2, 6_000, 10_900)]), "ABA-", "five seconds");
        // One voice for two people is nobody's, but where the browser was there it is clear.
        let merged = [(0, 6_000, "s1"), (6_000, 12_000, "s1"), (20_000, 23_000, "s1")];
        assert_eq!(who(&merged, &[(1, 0, 6_000), (2, 6_000, 12_000)]), "AB-");
        // Two voices for one person.
        let split = [(0, 6_000, "s1"), (6_000, 12_000, "s2"), (20_000, 23_000, "s1"), (24_000, 27_000, "s2")];
        assert_eq!(who(&split, &[(1, 0, 12_000)]), "AAAA");
        // The browser was there but unsure: the voice does not help out.
        let both = [(0, 6_000, "s1"), (20_000, 23_000, "s1")];
        assert_eq!(who(&both, &[(1, 0, 6_000), (1, 20_000, 23_000), (2, 20_000, 23_000)]), "A-");
        // While Hex hears two voices, nothing counts for either.
        let over = [(0, 6_000, "s1"), (1_000, 5_000, "s2"), (20_000, 23_000, "s1")];
        assert_eq!(who(&over, &[(1, 0, 6_000)]), "AA-");
    }

    #[test]
    fn the_same_name_is_one_person_unless_both_are_there() {
        let named: Vec<_> = [1, 2].map(|voice| Named { voice, name: "Anna".into(), sure: 0.8 }).into();
        let line = |start_ms: i64| Line { start_ms, end_ms: start_ms + 3_000, voice: None };
        let voices = |all: &[(u32, i64, i64)]| -> Vec<u32> {
            let lines: Vec<_> = all.iter().map(|h| line(h.1)).collect();
            assign(&lines, heard(all), &named).into_iter().map(|w| w.unwrap().0).collect()
        };
        assert_eq!(voices(&[(2, 0, 3_000), (2, 5_000, 8_000), (1, 60_000, 63_000)]), [2, 2, 2], "reloaded");
        assert_eq!(voices(&[(1, 0, 3_000), (2, 5_000, 8_000), (1, 60_000, 63_000)]), [1, 2, 1], "two people");
    }

    #[test]
    fn clocks_may_be_apart() {
        let lines: Vec<_> =
            (0..12).map(|i| (i * 7_000 + (i % 5) * 700, i * 7_000 + (i % 5) * 700 + 4_000, "")).collect();
        for late in [-4_000, -300, 0, 2_600, 5_000] {
            let heard: Vec<_> = (0..).zip(&lines).map(|(i, l)| (1 + i % 2, l.0 + late, l.1 + late)).collect();
            assert_eq!(who(&lines, &heard), "ABABABABABAB", "{late}");
        }
        let line = Line { start_ms: 0, end_ms: 3_000, voice: None };
        assert_eq!(delay(&[line], &heard(&[(1, 3_000, 6_000)])), 0, "too little to tell");
    }
}
