//! Datenschicht: SQLite-Datei mit Meetings, Transkriptzeilen und Volltextindex.
//! Alle Funktionen blockieren und gehören deshalb nicht auf den UI-Thread.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, Row, Transaction, TransactionBehavior, params};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Schritt `i` hebt `user_version` von `i` auf `i + 1`. Neue Etappen hängen nur hinten an.
const MIGRATIONS: &[&str] = &[
    "
    CREATE TABLE meetings (
        id            TEXT PRIMARY KEY,
        title         TEXT NOT NULL,
        app           TEXT,
        started_at_ms INTEGER NOT NULL,
        ended_at_ms   INTEGER,
        duration_ms   INTEGER,
        source_stamp  TEXT NOT NULL
    );
    CREATE INDEX meetings_started ON meetings(started_at_ms);

    CREATE TABLE speakers (
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        key        TEXT NOT NULL,
        name       TEXT NOT NULL,
        PRIMARY KEY (meeting_id, key)
    ) WITHOUT ROWID;

    CREATE TABLE segments (
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        seq        INTEGER NOT NULL,
        source     TEXT NOT NULL CHECK (source IN ('microphone', 'system')),
        speaker    TEXT,
        start_ms   INTEGER NOT NULL,
        end_ms     INTEGER NOT NULL,
        text       TEXT NOT NULL,
        PRIMARY KEY (meeting_id, seq)
    ) WITHOUT ROWID;

    -- kind: 'title' (seq NULL) oder 'segment'. Weitere Textarten bekommen eigene Werte.
    CREATE VIRTUAL TABLE search USING fts5(
        text, meeting_id UNINDEXED, kind UNINDEXED, seq UNINDEXED,
        tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3'
    );
",
    "
    -- Steigt, sobald sich das Transkript ändert. Wer sich eine Zeile (seq) merkt, merkt sich diese
    -- Version dazu; weicht sie später ab, kann die Zeile woanders stehen.
    ALTER TABLE meetings ADD COLUMN transcript_version INTEGER NOT NULL DEFAULT 1;
",
];

/// Ein Meeting, wie es aus der Quelle kommt.
pub struct NewMeeting {
    pub id: String,
    pub title: String,
    pub app: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub source_stamp: String,
    pub speakers: Vec<(String, String)>,
    pub segments: Vec<NewSegment>,
}

pub struct NewSegment {
    /// `microphone` oder `system`.
    pub source: &'static str,
    pub speaker: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Meeting {
    pub id: String,
    pub title: String,
    pub app: Option<String>,
    /// „Heute“, „Gestern“ oder „Donnerstag, 17. Dezember“.
    pub day: String,
    /// Beginn in Ortszeit, `HH:MM`.
    pub time: String,
    pub duration_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct Segment {
    /// Zeilennummer ab 0; gilt, solange `transcript_version` des Meetings gleich bleibt.
    pub seq: i64,
    pub speaker: String,
    pub start_ms: i64,
    pub text: String,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // liest erst Etappe 4
pub struct Hit {
    pub meeting: Meeting,
    /// Trefferzeilen im Transkript insgesamt; `snippets` zeigt davon die besten.
    pub count: usize,
    pub snippets: Vec<Snippet>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // liest erst Etappe 4
pub struct Snippet {
    pub seq: i64,
    pub start_ms: i64,
    pub text: String,
    /// Bytebereiche der Treffer in `text`.
    pub marks: Vec<Range<usize>>,
}

/// Öffnet (und erstellt) `meety.db` im Datenordner und bringt das Schema auf Stand.
pub fn open(data_dir: &Path) -> Result<Connection> {
    // Nur für den Nutzer lesbar, wie der Hex-Ordner auch.
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(data_dir)?;
    let mut conn = Connection::open(data_dir.join("meety.db"))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: usize = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > MIGRATIONS.len() {
        return Err("Die Datenbank stammt von einer neueren Meety-Version.".into());
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i + 1)?;
    }
    tx.commit()?;
    Ok(conn)
}

pub fn stamps(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut q = conn.prepare("SELECT id, source_stamp FROM meetings")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn segment_count(conn: &Connection, id: &str) -> Result<usize> {
    Ok(conn.query_row("SELECT count(*) FROM segments WHERE meeting_id = ?1", [id], |r| r.get(0))?)
}

/// Legt ein Meeting an oder ersetzt seine Quelldaten, ganz oder gar nicht.
pub fn save(conn: &mut Connection, m: &NewMeeting) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Upsert statt REPLACE: REPLACE würde per CASCADE auch alles löschen, was am Meeting hängt.
    tx.execute(
        "INSERT INTO meetings (id, title, app, started_at_ms, ended_at_ms, duration_ms, source_stamp)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (id) DO UPDATE SET title = excluded.title, app = excluded.app,
             started_at_ms = excluded.started_at_ms, ended_at_ms = excluded.ended_at_ms,
             duration_ms = excluded.duration_ms, source_stamp = excluded.source_stamp",
        params![m.id, m.title, m.app, m.started_at_ms, m.ended_at_ms, m.duration_ms, m.source_stamp],
    )?;
    save_details(&tx, m)?;
    tx.commit()?;
    Ok(())
}

fn save_details(tx: &Transaction, m: &NewMeeting) -> Result<()> {
    if transcript_differs(tx, m)? {
        tx.execute("UPDATE meetings SET transcript_version = transcript_version + 1 WHERE id = ?1", [&m.id])?;
    }
    tx.execute("DELETE FROM speakers WHERE meeting_id = ?1", [&m.id])?;
    tx.execute("DELETE FROM segments WHERE meeting_id = ?1", [&m.id])?;
    // ponytail: durchsucht den ganzen Index, weil meeting_id dort nicht indiziert ist. Fällt nur
    // beim Import an; ab einigen hunderttausend Zeilen eine Zuordnungstabelle rowid -> Meeting.
    tx.execute("DELETE FROM search WHERE meeting_id = ?1 AND kind IN ('title', 'segment')", [&m.id])?;

    let mut speaker = tx.prepare("INSERT OR REPLACE INTO speakers (meeting_id, key, name) VALUES (?1, ?2, ?3)")?;
    for (key, name) in &m.speakers {
        speaker.execute([&m.id, key, name])?;
    }
    let mut index = tx.prepare("INSERT INTO search (text, meeting_id, kind, seq) VALUES (?1, ?2, ?3, ?4)")?;
    index.execute(params![m.title, m.id, "title", None::<i64>])?;
    let mut segment = tx.prepare(
        "INSERT INTO segments (meeting_id, seq, source, speaker, start_ms, end_ms, text)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for (seq, s) in m.segments.iter().enumerate() {
        let seq = seq as i64;
        segment.execute(params![m.id, seq, s.source, s.speaker, s.start_ms, s.end_ms, s.text])?;
        index.execute(params![s.text, m.id, "segment", seq])?;
    }
    Ok(())
}

/// Ob das gespeicherte Transkript von `m` abweicht; beim ersten Import gibt es noch keins.
fn transcript_differs(tx: &Transaction, m: &NewMeeting) -> Result<bool> {
    let mut q =
        tx.prepare("SELECT source, speaker, start_ms, end_ms, text FROM segments WHERE meeting_id = ?1 ORDER BY seq")?;
    let old = q.query_map([&m.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
    let old: Vec<(String, Option<String>, i64, i64, String)> = old.collect::<rusqlite::Result<_>>()?;
    let new = m.segments.iter().map(|s| (s.source.into(), s.speaker.clone(), s.start_ms, s.end_ms, s.text.clone()));
    Ok(!old.is_empty() && !new.eq(old))
}

/// Aktuelle Version des Transkripts, zusammen mit `Segment::seq` eine überprüfbare Fundstelle.
#[cfg_attr(not(test), expect(dead_code, reason = "Belege der Zusammenfassung, Etappe 2"))]
pub fn transcript_version(conn: &Connection, id: &str) -> Result<i64> {
    Ok(conn.query_row("SELECT transcript_version FROM meetings WHERE id = ?1", [id], |r| r.get(0))?)
}

const MEETING_COLUMNS: &str = "id, title, app, duration_ms,
    date(started_at_ms / 1000, 'unixepoch', 'localtime') AS day,
    strftime('%H:%M', started_at_ms / 1000, 'unixepoch', 'localtime'),
    CAST(strftime('%w', started_at_ms / 1000, 'unixepoch', 'localtime') AS INTEGER),
    date('now', 'localtime'), date('now', 'localtime', '-1 day')";

fn meeting(r: &Row) -> rusqlite::Result<Meeting> {
    let title: String = r.get(1)?;
    let (day, weekday): (String, usize) = (r.get(4)?, r.get(6)?);
    Ok(Meeting {
        id: r.get(0)?,
        title: if title.is_empty() { "Ohne Titel".into() } else { title },
        app: r.get(2)?,
        duration_ms: r.get(3)?,
        day: day_label(&day, weekday, &r.get::<_, String>(7)?, &r.get::<_, String>(8)?),
        time: r.get(5)?,
    })
}

/// `day`, `today` und `yesterday` als `JJJJ-MM-TT`.
fn day_label(day: &str, weekday: usize, today: &str, yesterday: &str) -> String {
    const DAYS: [&str; 7] = ["Sonntag", "Montag", "Dienstag", "Mittwoch", "Donnerstag", "Freitag", "Samstag"];
    const MONTHS: [&str; 12] = [
        "Januar",
        "Februar",
        "März",
        "April",
        "Mai",
        "Juni",
        "Juli",
        "August",
        "September",
        "Oktober",
        "November",
        "Dezember",
    ];
    if day == today {
        return "Heute".into();
    }
    if day == yesterday {
        return "Gestern".into();
    }
    let mut parts = day.split('-').map(|p| p.parse::<usize>().unwrap_or(1));
    let (year, month, d) = (parts.next().unwrap_or(1), parts.next().unwrap_or(1), parts.next().unwrap_or(1));
    let label = format!("{}, {d}. {}", DAYS[weekday % 7], MONTHS[(month - 1) % 12]);
    if today.starts_with(&format!("{year:04}")) { label } else { format!("{label} {year}") }
}

/// Alle Meetings, neueste zuerst.
pub fn meetings(conn: &Connection) -> Result<Vec<Meeting>> {
    let mut q = conn.prepare(&format!("SELECT {MEETING_COLUMNS} FROM meetings ORDER BY started_at_ms DESC, id"))?;
    let rows = q.query_map([], meeting)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn transcript(conn: &Connection, id: &str) -> Result<Vec<Segment>> {
    let mut q = conn.prepare(
        "SELECT g.seq, g.source, p.name, g.start_ms, g.text FROM segments g
         LEFT JOIN speakers p ON p.meeting_id = g.meeting_id AND p.key = g.speaker
         WHERE g.meeting_id = ?1 ORDER BY g.seq",
    )?;
    let rows = q.query_map([id], |r| {
        let is_me = r.get::<_, String>(1)? == "microphone";
        let name: Option<String> = r.get(2)?;
        Ok(Segment {
            seq: r.get(0)?,
            // `system` ohne Zuordnung: Hex konnte die anderen Stimmen nicht trennen.
            speaker: if is_me { "Ich".into() } else { name.unwrap_or_else(|| "Andere".into()) },
            start_ms: r.get(3)?,
            text: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

const SNIPPETS_PER_MEETING: usize = 3;

/// Meetings, in denen jedes Suchwort (als Wortanfang) im Titel oder Transkript vorkommt, neueste
/// zuerst. Die Wörter dürfen in verschiedenen Zeilen stehen.
/// Werkzeug für die KI-Fragen; die Oberfläche sucht nur in Titeln.
#[cfg_attr(not(test), expect(dead_code, reason = "KI-Fragen, Etappe 4"))]
pub fn search(conn: &Connection, input: &str) -> Result<Vec<Hit>> {
    // In Anführungszeichen ist jede Eingabe ein Literal, auch `AND`, `*` oder `"`.
    let terms: Vec<String> = input
        .split(|c: char| !c.is_alphanumeric() && !is_combining(c))
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\"*"))
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let any = terms.join(" OR ");

    // Je Suchwort die Trefferzeilen aller Meetings, beste zuerst. Reine Titeltreffer ergeben leere Listen.
    let mut ranked = conn
        .prepare("SELECT meeting_id, rowid, kind = 'segment' FROM search WHERE search MATCH ?1 ORDER BY rank, rowid")?;
    let mut rows_for = |query: &str| -> Result<HashMap<String, Vec<i64>>> {
        let mut found: HashMap<String, Vec<i64>> = HashMap::new();
        for row in ranked.query_map([query], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
            let (id, rowid, in_transcript): (String, i64, bool) = row?;
            let rows = found.entry(id).or_default();
            if in_transcript {
                rows.push(rowid);
            }
        }
        Ok(found)
    };
    let by_term = terms.iter().map(|t| rows_for(t)).collect::<Result<Vec<_>>>()?;
    let by_all = rows_for(&terms.join(" AND "))?;
    let by_any = rows_for(&any)?;

    let mut excerpt = conn.prepare(
        "SELECT snippet(search, 0, char(1), char(2), '…', 24), g.seq, g.start_ms
         FROM search JOIN segments g ON g.meeting_id = search.meeting_id AND g.seq = search.seq
         WHERE search MATCH ?1 AND search.rowid = ?2",
    )?;
    let mut hits = Vec::new();
    for meeting in meetings(conn)?.into_iter().filter(|m| by_term.iter().all(|t| t.contains_key(&m.id))) {
        let rows = |found: &HashMap<String, Vec<i64>>| found.get(&meeting.id).cloned().unwrap_or_default();
        // Zeilen mit allen Wörtern, dann je Wort die beste, dann der Rest.
        let mut best = rows(&by_all);
        best.extend(by_term.iter().filter_map(|t| rows(t).first().copied()));
        let any_rows = rows(&by_any);
        best.extend(&any_rows);
        let mut seen = HashSet::new();
        best.retain(|rowid| seen.insert(*rowid));

        let mut snippets = Vec::new();
        for rowid in best.iter().take(SNIPPETS_PER_MEETING) {
            snippets.push(excerpt.query_row(params![any, rowid], |r| {
                let (text, marks) = split_marks(&r.get::<_, String>(0)?);
                Ok(Snippet { seq: r.get(1)?, start_ms: r.get(2)?, text, marks })
            })?);
        }
        snippets.sort_by_key(|s| s.seq);
        hits.push(Hit { meeting, count: any_rows.len(), snippets });
    }
    Ok(hits)
}

/// Zerlegte Umlaute (`u` + U+0308) aus kopiertem Text sollen das Wort nicht trennen.
fn is_combining(c: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&c)
}

fn split_marks(marked: &str) -> (String, Vec<Range<usize>>) {
    let (mut text, mut marks, mut start) = (String::with_capacity(marked.len()), Vec::new(), 0);
    for c in marked.chars() {
        match c {
            '\u{1}' => start = text.len(),
            '\u{2}' => marks.push(start..text.len()),
            _ => text.push(c),
        }
    }
    (text, marks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_labels() {
        let label = |d, w| day_label(d, w, "2026-12-22", "2026-12-21");
        assert_eq!(label("2026-12-22", 2), "Heute");
        assert_eq!(label("2026-12-21", 1), "Gestern");
        assert_eq!(label("2026-03-05", 4), "Donnerstag, 5. März");
        assert_eq!(label("2025-12-31", 3), "Mittwoch, 31. Dezember 2025");
    }

    #[test]
    fn refuses_a_newer_database() {
        let dir = crate::hex::tests::temp_dir("neuer");
        open(&dir).unwrap().pragma_update(None, "user_version", 999).unwrap();
        assert!(open(&dir).is_err());
    }
}
