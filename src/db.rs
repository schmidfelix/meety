//! Datenschicht: SQLite-Datei mit Meetings, Transkriptzeilen und Volltextindex.
//! Alle Funktionen blockieren und gehören deshalb nicht auf den UI-Thread.

use std::collections::HashMap;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::summary;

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
    "
    -- Was der Nutzer oder die KI hinzufügt, steht getrennt von den Importdaten; kein Import fasst es an.
    -- default_title: Hex kannte nur App und Uhrzeit, der Titel darf dem der KI weichen.
    ALTER TABLE meetings ADD COLUMN default_title INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE meetings ADD COLUMN ai_title TEXT;
    ALTER TABLE meetings ADD COLUMN user_title TEXT;
    -- Einmal neu einlesen, damit default_title stimmt.
    UPDATE meetings SET source_stamp = '';

    -- key: Kennung aus Hex, oder 'system' für nicht getrennte Stimmen.
    CREATE TABLE speaker_names (
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        key        TEXT NOT NULL,
        name       TEXT NOT NULL,
        PRIMARY KEY (meeting_id, key)
    ) WITHOUT ROWID;

    CREATE TABLE summaries (
        meeting_id    TEXT PRIMARY KEY REFERENCES meetings(id) ON DELETE CASCADE,
        html          TEXT,
        edited        INTEGER NOT NULL DEFAULT 0,
        previous_html TEXT,
        -- Suchbegriffe der KI, nur für den Index.
        keywords      TEXT NOT NULL DEFAULT '',
        -- Transkriptversion des letzten Versuchs, begonnene und nicht beendete Versuche, letzter Fehler.
        tried_version INTEGER,
        attempts      INTEGER NOT NULL DEFAULT 0,
        error         TEXT
    );

    -- Trigramme finden Wortteile: „Nachlass“ auch in „Preisnachlass“.
    -- kind: 'title', 'segment' (mit seq), 'summary', 'keywords', 'folder', 'tags' oder 'participants'.
    CREATE VIRTUAL TABLE search_new USING fts5(
        text, meeting_id UNINDEXED, kind UNINDEXED, seq UNINDEXED,
        tokenize = 'trigram remove_diacritics 1'
    );
    INSERT INTO search_new SELECT text, meeting_id, kind, seq FROM search;
    DROP TABLE search;
    ALTER TABLE search_new RENAME TO search;
",
    "
    -- Einmal neu einlesen: Titel ohne App-Namen davor, Index mit KI- und Kalendertitel.
    UPDATE meetings SET source_stamp = '';
",
    "
    CREATE TABLE folders (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE);
    -- Ordner einer Terminserie. Ihre Meetings liegen dort, auch künftige, außer folder_by_user sagt es anders.
    CREATE TABLE series (id TEXT PRIMARY KEY, folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE);
    -- Gilt nur mit folder_by_user; dann heißt NULL ausdrücklich: in keinem Ordner.
    ALTER TABLE meetings ADD COLUMN folder_id INTEGER REFERENCES folders(id) ON DELETE SET NULL;
    ALTER TABLE meetings ADD COLUMN folder_by_user INTEGER NOT NULL DEFAULT 0;
    -- Je Zeile ein Tag. NULL: Weder Hex noch der Nutzer hat je welche vergeben.
    ALTER TABLE meetings ADD COLUMN tags TEXT;
    -- Der zugeordnete Termin. Mit event_by_user gewählt oder (event_id NULL) ausdrücklich keiner.
    ALTER TABLE meetings ADD COLUMN event_id TEXT;
    ALTER TABLE meetings ADD COLUMN event_title TEXT;
    ALTER TABLE meetings ADD COLUMN series TEXT;
    -- Je Zeile ein Name, ohne mich und Absagen.
    ALTER TABLE meetings ADD COLUMN attendees TEXT;
    ALTER TABLE meetings ADD COLUMN event_by_user INTEGER NOT NULL DEFAULT 0;
    -- Einmal neu einlesen, wegen der Tags.
    UPDATE meetings SET source_stamp = '';
",
];

/// Ein Meeting, wie es aus der Quelle kommt.
pub struct NewMeeting {
    pub id: String,
    pub title: String,
    /// Der Titel ist nur ein Platzhalter aus App und Uhrzeit.
    pub default_title: bool,
    pub app: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub source_stamp: String,
    pub tags: Vec<String>,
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
    /// Titel des Termins; kann `title` gleichen.
    pub planned: Option<String>,
    pub app: Option<String>,
    /// „Heute“, „Gestern“ oder „Donnerstag, 17. Dezember“.
    pub day: String,
    /// Beginn in Ortszeit, `HH:MM`.
    pub time: String,
    pub duration_ms: Option<i64>,
    pub folder: Option<i64>,
    pub tags: Vec<String>,
    /// Kennung des zugeordneten Termins.
    pub event: Option<String>,
    /// Der Nutzer hat den Termin gewählt oder ausdrücklich keinen.
    pub event_by_user: bool,
    /// Kennung der Serie, zu der der Termin gehört.
    pub series: Option<String>,
    /// Eingeladene außer mir.
    pub attendees: Vec<String>,
}

/// Sprecherkennung des eigenen Mikrofons.
pub const ME: &str = "microphone";
/// Sprecherkennung für Stimmen, die Hex nicht trennen konnte.
pub const OTHERS: &str = "system";

pub struct Transcript {
    /// Zusammen mit `Segment::seq` eine überprüfbare Fundstelle.
    pub version: i64,
    pub lines: Vec<Segment>,
}

#[derive(Clone, Debug)]
pub struct Segment {
    /// Zeilennummer ab 0; gilt, solange `transcript_version` des Meetings gleich bleibt.
    pub seq: i64,
    /// Kennung aus Hex, `ME` oder `OTHERS`.
    pub key: String,
    pub speaker: String,
    pub start_ms: i64,
    pub text: String,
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

/// Öffnet die vorhandene Datenbank nur zum Lesen, auch neben der laufenden App. Legt nichts an und hebt kein
/// Schema an.
pub fn open_read_only(data_dir: &Path) -> Result<Connection> {
    let path = data_dir.join("meety.db");
    if !path.is_file() {
        return Err("Es gibt noch keine Meety-Datenbank. Bitte die App Meety einmal starten.".into());
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    let version: usize = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < MIGRATIONS.len() {
        return Err("Die Meety-Datenbank ist auf einem älteren Stand. Bitte die App Meety einmal starten.".into());
    }
    if version > MIGRATIONS.len() {
        return Err("Die Meety-Datenbank ist neuer als dieser Server. Bitte ihn neu starten, etwa durch eine neue \
                    Claude-Sitzung, und prüfen, ob er aus der aktuellen Meety-App stammt."
            .into());
    }
    Ok(conn)
}

/// Kopfdaten eines Meetings für den MCP-Server.
pub struct Brief {
    pub id: String,
    pub title: String,
    pub planned: Option<String>,
    pub folder: Option<String>,
    pub tags: Vec<String>,
    pub series: Option<String>,
    pub attendees: Vec<String>,
    /// Beginn in Ortszeit, `JJJJ-MM-TT HH:MM`.
    pub date: String,
    /// Aktuelle Fassung der Zusammenfassung als HTML.
    pub html: Option<String>,
}

/// Meetings im Zeitraum (`JJJJ-MM-TT`, beide Tage eingeschlossen), neueste zuerst.
pub fn briefs(conn: &Connection, from: &str, to: &str) -> Result<Vec<Brief>> {
    let mut q = conn.prepare(&format!(
        "SELECT id, {TITLE}, strftime('%Y-%m-%d %H:%M', started_at_ms / 1000, 'unixepoch', 'localtime') AS date, html,
             {PLANNED}, (SELECT name FROM folders WHERE id = {FOLDER}), tags, series, attendees
         FROM meetings LEFT JOIN summaries ON meeting_id = id
         WHERE substr(date, 1, 10) BETWEEN ?1 AND ?2 ORDER BY started_at_ms DESC, id"
    ))?;
    let rows = q.query_map([from, to], |r| {
        Ok(Brief {
            id: r.get(0)?,
            title: r.get(1)?,
            date: r.get(2)?,
            html: r.get(3)?,
            planned: r.get(4)?,
            folder: r.get(5)?,
            tags: split_lines(r.get(6)?),
            series: r.get(7)?,
            attendees: split_lines(r.get(8)?),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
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
        "INSERT INTO meetings (id, title, default_title, app, started_at_ms, ended_at_ms, duration_ms, source_stamp)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (id) DO UPDATE SET title = excluded.title, default_title = excluded.default_title,
             app = excluded.app,
             started_at_ms = excluded.started_at_ms, ended_at_ms = excluded.ended_at_ms,
             duration_ms = excluded.duration_ms, source_stamp = excluded.source_stamp",
        params![m.id, m.title, m.default_title, m.app, m.started_at_ms, m.ended_at_ms, m.duration_ms, m.source_stamp],
    )?;
    // Tags aus Hex gelten nur, solange Meety keine kennt; sonst kämen entfernte wieder.
    let tags = m.tags.join("\n");
    if tx.execute("UPDATE meetings SET tags = ?2 WHERE id = ?1 AND tags IS NULL AND ?2 <> ''", [&m.id, &tags])? > 0 {
        index_filing(&tx)?;
    }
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
    tx.execute("DELETE FROM search WHERE meeting_id = ?1 AND kind = 'segment'", [&m.id])?;
    index_title(tx, &m.id)?;

    let mut speaker = tx.prepare("INSERT OR REPLACE INTO speakers (meeting_id, key, name) VALUES (?1, ?2, ?3)")?;
    for (key, name) in &m.speakers {
        speaker.execute([&m.id, key, name])?;
    }
    let mut index = tx.prepare("INSERT INTO search (text, meeting_id, kind, seq) VALUES (?1, ?2, ?3, ?4)")?;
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

/// Der angezeigte Titel: der eigene, sonst der von der KI, sonst der des Termins, sonst der aus Hex.
const TITLE: &str = "coalesce(user_title, ai_title, event_title, title)";
/// Der Titel des Termins, aus dem Kalender oder von Hex; Platzhalter aus App und Uhrzeit sind keiner.
const PLANNED: &str = "coalesce(event_title, CASE WHEN NOT default_title THEN title END)";
const FOLDER: &str =
    "CASE WHEN folder_by_user THEN folder_id ELSE (SELECT folder_id FROM series WHERE id = meetings.series) END";

pub fn split_lines(s: Option<String>) -> Vec<String> {
    s.iter().flat_map(|s| s.lines()).map(str::to_owned).collect()
}

/// Macht Ordner, Tags und Teilnehmer aller Meetings auffindbar.
// ponytail: immer alle neu, denn ein Ordnername oder eine Serie betrifft viele Meetings auf einmal. Das kostet
// einen Durchlauf des Index je Änderung; siehe `save_details` für die Grenze.
pub fn index_filing(tx: &Transaction) -> Result<()> {
    tx.execute_batch(&format!(
        "DELETE FROM search WHERE kind IN ('folder', 'tags', 'participants');
         INSERT INTO search (text, meeting_id, kind)
             SELECT f.name, m.id, 'folder' FROM (SELECT id, {FOLDER} AS folder FROM meetings) m
             JOIN folders f ON f.id = m.folder;
         INSERT INTO search (text, meeting_id, kind) SELECT tags, id, 'tags' FROM meetings WHERE tags <> '';
         INSERT INTO search (text, meeting_id, kind)
             SELECT attendees, id, 'participants' FROM meetings WHERE attendees <> '';"
    ))?;
    Ok(())
}

/// Zu finden ist ein Meeting unter dem angezeigten Titel und dem des Termins.
pub fn index_title(tx: &Transaction, id: &str) -> Result<()> {
    let sql = format!("SELECT {TITLE} || coalesce(char(10) || {PLANNED}, '') FROM meetings WHERE id = ?1");
    let title = tx.query_row(&sql, [id], |r| r.get(0))?;
    index_text(tx, id, "title", title)
}

/// Ersetzt den Indextext einer Art, die es je Meeting einmal gibt.
fn index_text(tx: &Transaction, id: &str, kind: &str, text: String) -> Result<()> {
    tx.execute("DELETE FROM search WHERE meeting_id = ?1 AND kind = ?2", [id, kind])?;
    tx.execute("INSERT INTO search (text, meeting_id, kind) VALUES (?1, ?2, ?3)", [&text, id, kind])?;
    Ok(())
}

const MEETING_COLUMNS: &str = "app, duration_ms,
    date(started_at_ms / 1000, 'unixepoch', 'localtime') AS day,
    strftime('%H:%M', started_at_ms / 1000, 'unixepoch', 'localtime'),
    CAST(strftime('%w', started_at_ms / 1000, 'unixepoch', 'localtime') AS INTEGER),
    date('now', 'localtime'), date('now', 'localtime', '-1 day')";

fn meeting(r: &Row) -> rusqlite::Result<Meeting> {
    let title: String = r.get(8)?;
    let (day, weekday): (String, usize) = (r.get(2)?, r.get(4)?);
    Ok(Meeting {
        id: r.get(7)?,
        planned: r.get(9)?,
        title: if title.is_empty() { "Ohne Titel".into() } else { title },
        app: r.get(0)?,
        duration_ms: r.get(1)?,
        day: day_label(&day, weekday, &r.get::<_, String>(5)?, &r.get::<_, String>(6)?),
        time: r.get(3)?,
        folder: r.get(10)?,
        tags: split_lines(r.get(11)?),
        event: r.get(12)?,
        series: r.get(13)?,
        attendees: split_lines(r.get(14)?),
        event_by_user: r.get(15)?,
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
    let mut q = conn.prepare(&format!(
        "SELECT {MEETING_COLUMNS}, id, {TITLE}, {PLANNED}, {FOLDER}, tags, event_id, series, attendees, event_by_user
         FROM meetings ORDER BY started_at_ms DESC, id"
    ))?;
    let rows = q.query_map([], meeting)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn transcript(conn: &Connection, id: &str) -> Result<Transcript> {
    // Version und Zeilen aus demselben Stand, auch wenn der Import dazwischenkommt.
    let conn = conn.unchecked_transaction()?;
    let version = conn.query_row("SELECT transcript_version FROM meetings WHERE id = ?1", [id], |r| r.get(0))?;
    let mut q = conn.prepare(
        "WITH g AS (SELECT *, CASE source WHEN 'system' THEN coalesce(speaker, 'system') ELSE source END AS key
                    FROM segments WHERE meeting_id = ?1)
         SELECT g.seq, g.key, coalesce(n.name, p.name), g.start_ms, g.text FROM g
         LEFT JOIN speakers p ON p.meeting_id = ?1 AND p.key = g.key
         LEFT JOIN speaker_names n ON n.meeting_id = ?1 AND n.key = g.key
         ORDER BY g.seq",
    )?;
    let rows = q.query_map([id], |r| {
        let (key, name): (String, Option<String>) = (r.get(1)?, r.get(2)?);
        let speaker = name.unwrap_or_else(|| if key == ME { "Ich" } else { "Andere" }.into());
        Ok(Segment { seq: r.get(0)?, key, speaker, start_ms: r.get(3)?, text: r.get(4)? })
    })?;
    Ok(Transcript { version, lines: rows.collect::<rusqlite::Result<_>>()? })
}

/// Setzt den Namen eines Sprechers für dieses Meeting; leer gilt wieder der aus Hex.
// ponytail: hängt an der Kennung aus Hex. Trennt Hex die Stimmen neu, kann der Name bei jemand anderem landen.
pub fn rename_speaker(conn: &Connection, id: &str, key: &str, name: &str) -> Result<()> {
    if name.trim().is_empty() {
        conn.execute("DELETE FROM speaker_names WHERE meeting_id = ?1 AND key = ?2", [id, key])?;
    } else {
        conn.execute("INSERT OR REPLACE INTO speaker_names VALUES (?1, ?2, ?3)", [id, key, name.trim()])?;
    }
    Ok(())
}

/// Setzt den eigenen Titel; leer gilt wieder der automatische.
pub fn rename_meeting(conn: &mut Connection, id: &str, title: &str) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("UPDATE meetings SET user_title = nullif(?2, '') WHERE id = ?1", [id, title.trim()])?;
    index_title(&tx, id)?;
    tx.commit()?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub html: Option<String>,
    /// Vom Nutzer geändert; dann ersetzt die KI sie nur auf Wunsch.
    pub edited: bool,
    /// Es gibt eine andere Fassung zum Zurückholen.
    pub has_previous: bool,
    pub error: Option<String>,
    /// Das Transkript enthält genug für eine Zusammenfassung.
    pub worthwhile: bool,
    /// Die KI kommt von selbst noch dran.
    pub pending: bool,
}

/// Darunter (etwa 20 Sekunden Gespräch) gibt es nichts zusammenzufassen.
const MIN_CHARS: i64 = 250;
/// Abgebrochene Anläufe, etwa durch Beenden der App, werden so oft von selbst wiederholt.
const MAX_ATTEMPTS: i64 = 3;

fn worthwhile() -> String {
    format!("(SELECT total(length(text)) FROM segments WHERE meeting_id = m.id) >= {MIN_CHARS}")
}

/// Je Transkriptversion ein Versuch. Nach einem Fehler ist Schluss, bis der Nutzer es selbst anstößt.
fn pending() -> String {
    format!(
        "(coalesce(s.edited, 0) = 0 AND (s.tried_version IS NULL OR s.tried_version < m.transcript_version
          OR (s.error IS NULL AND s.attempts > 0 AND s.attempts < {MAX_ATTEMPTS})) AND {})",
        worthwhile()
    )
}

pub fn summary(conn: &Connection, id: &str) -> Result<Summary> {
    let sql = format!(
        "SELECT s.html, coalesce(s.edited, 0), s.previous_html IS NOT NULL, s.error, {}, {}
         FROM meetings m LEFT JOIN summaries s ON s.meeting_id = m.id WHERE m.id = ?1",
        worthwhile(),
        pending()
    );
    Ok(conn.query_row(&sql, [id], |r| {
        Ok(Summary {
            html: r.get(0)?,
            edited: r.get(1)?,
            has_previous: r.get(2)?,
            error: r.get(3)?,
            worthwhile: r.get(4)?,
            pending: r.get(5)?,
        })
    })?)
}

/// Das neueste Meeting, das die KI noch zusammenfassen soll.
pub fn next_pending(conn: &Connection) -> Result<Option<String>> {
    let sql = format!(
        "SELECT m.id FROM meetings m LEFT JOIN summaries s ON s.meeting_id = m.id
         WHERE {} ORDER BY m.started_at_ms DESC, m.id LIMIT 1",
        pending()
    );
    Ok(conn.query_row(&sql, [], |r| r.get(0)).optional()?)
}

/// Hält einen Versuch fest, bevor er beginnt: So kostet auch ein Absturz höchstens `MAX_ATTEMPTS` Aufrufe.
pub fn begin_summary(conn: &Connection, id: &str, version: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO summaries (meeting_id, tried_version, attempts) VALUES (?1, ?2, 1)
         ON CONFLICT (meeting_id) DO UPDATE SET error = NULL, tried_version = ?2,
             attempts = CASE WHEN tried_version IS ?2 AND error IS NULL THEN attempts + 1 ELSE 1 END",
        params![id, version],
    )?;
    Ok(())
}

pub fn fail_summary(conn: &Connection, id: &str, error: &str) -> Result<()> {
    conn.execute("UPDATE summaries SET error = ?2 WHERE meeting_id = ?1", [id, error])?;
    Ok(())
}

/// Übernimmt eine fertige KI-Fassung. Bei `keep_current` bleibt der Text des Nutzers stehen und die neue
/// Fassung wird die andere; sonst umgekehrt. Verloren geht keine.
pub fn finish_summary(
    conn: &mut Connection,
    id: &str,
    html: &str,
    title: Option<&str>,
    keywords: &str,
    keep_current: bool,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        if keep_current {
            "UPDATE summaries SET previous_html = ?2, keywords = ?3, attempts = 0, error = NULL WHERE meeting_id = ?1"
        } else {
            "UPDATE summaries SET previous_html = coalesce(nullif(html, ''), previous_html), html = ?2, edited = 0,
                 keywords = ?3, attempts = 0, error = NULL WHERE meeting_id = ?1"
        },
        [id, html, keywords],
    )?;
    tx.execute("UPDATE meetings SET ai_title = coalesce(nullif(?2, ''), ai_title) WHERE id = ?1", params![id, title])?;
    index_title(&tx, id)?;
    index_text(&tx, id, "keywords", keywords.into())?;
    index_summary(&tx, id)?;
    tx.commit()?;
    Ok(())
}

/// Speichert den vom Nutzer bearbeiteten Text.
pub fn save_summary(conn: &mut Connection, id: &str, html: &str) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO summaries (meeting_id, html, edited) VALUES (?1, ?2, 1)
         ON CONFLICT (meeting_id) DO UPDATE SET html = ?2, edited = 1",
        [id, html],
    )?;
    index_summary(&tx, id)?;
    tx.commit()?;
    Ok(())
}

/// Tauscht die aktuelle gegen die andere Fassung; nochmals aufgerufen, wieder zurück.
pub fn swap_summary(conn: &mut Connection, id: &str) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE summaries SET html = previous_html, previous_html = html, edited = 1
         WHERE meeting_id = ?1 AND previous_html IS NOT NULL",
        [id],
    )?;
    index_summary(&tx, id)?;
    tx.commit()?;
    Ok(())
}

fn index_summary(tx: &Transaction, id: &str) -> Result<()> {
    let html: Option<String> = tx.query_row("SELECT html FROM summaries WHERE meeting_id = ?1", [id], |r| r.get(0))?;
    index_text(tx, id, "summary", summary::plain(&html.unwrap_or_default()))
}

/// Zerlegte Umlaute (`u` + U+0308) aus kopiertem Text sollen das Wort nicht trennen.
pub fn is_combining(c: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&c)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Meetings, in deren Index die Wörter in einer Zeile stehen.
    pub fn hits(conn: &Connection, text: &str) -> usize {
        let sql = "SELECT count(DISTINCT meeting_id) FROM search WHERE search MATCH ?1";
        let query: Vec<_> = text.split(' ').map(|w| format!("\"{w}\"")).collect();
        conn.query_row(sql, [query.join(" ")], |r| r.get(0)).unwrap()
    }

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

    fn setup(name: &str) -> Connection {
        let mut conn = open(&crate::hex::tests::temp_dir(name)).unwrap();
        save(&mut conn, &meeting("m1", 1)).unwrap();
        conn
    }

    pub fn meeting(id: &str, started_at_ms: i64) -> NewMeeting {
        NewMeeting {
            id: id.into(),
            title: "Meeting — 10:01".into(),
            default_title: true,
            app: None,
            started_at_ms,
            ended_at_ms: None,
            duration_ms: None,
            source_stamp: String::new(),
            tags: vec![],
            speakers: vec![],
            segments: vec![NewSegment {
                source: "system",
                speaker: None,
                start_ms: 0,
                end_ms: 1,
                text: "Der Preisnachlass für die KI-Beratung steht. ".repeat(9),
            }],
        }
    }

    #[test]
    fn migration_keeps_existing_data() {
        let dir = crate::hex::tests::temp_dir("migration");
        let old = Connection::open(dir.join("meety.db")).unwrap();
        old.execute_batch(MIGRATIONS[0]).unwrap();
        old.execute_batch(MIGRATIONS[1]).unwrap();
        old.execute_batch(
            "INSERT INTO meetings (id, title, started_at_ms, source_stamp) VALUES ('m1', 'Gartenrunde', 1, 'x');
             INSERT INTO segments VALUES ('m1', 0, 'microphone', NULL, 5, 6, 'Kürbisse säen');
             INSERT INTO search VALUES ('Gartenrunde', 'm1', 'title', NULL), ('Kürbisse säen', 'm1', 'segment', 0);
             PRAGMA user_version = 2;",
        )
        .unwrap();
        drop(old);
        let conn = open(&dir).unwrap();
        assert_eq!(hits(&conn, "tenrun"), 1);
        assert_eq!(hits(&conn, "kurbis"), 1);
    }

    #[test]
    fn titles_from_the_user_beat_the_ai_and_the_ai_beats_hex() {
        let mut conn = setup("titel");
        let title = |c: &Connection| meetings(c).unwrap()[0].title.clone();
        let finish = |c: &mut Connection, title: Option<&str>| {
            begin_summary(c, "m1", 1).unwrap();
            finish_summary(c, "m1", "<p>x</p>", title, "", false).unwrap();
        };
        finish(&mut conn, Some("Beratung"));
        assert_eq!(title(&conn), "Beratung", "ersetzt den Platzhalter");
        assert_eq!(hits(&conn, "Beratung"), 1);
        finish(&mut conn, None);
        assert_eq!(title(&conn), "Beratung", "ohne neuen Titel bleibt der alte");
        save(&mut conn, &meeting("m1", 1)).unwrap();
        assert_eq!(title(&conn), "Beratung", "ein Import ändert daran nichts");
        rename_meeting(&mut conn, "m1", " Eigener Titel ").unwrap();
        finish(&mut conn, Some("Anders"));
        save(&mut conn, &meeting("m1", 1)).unwrap();
        assert_eq!(title(&conn), "Eigener Titel");
        assert_eq!(hits(&conn, "Eigener"), 1);
        rename_meeting(&mut conn, "m1", "").unwrap();
        assert_eq!(title(&conn), "Anders");
        // Der Titel des Termins steht dahinter zurück, bleibt aber sichtbar und auffindbar.
        save(&mut conn, &NewMeeting { title: "Jour fixe".into(), default_title: false, ..meeting("m1", 1) }).unwrap();
        assert_eq!(title(&conn), "Anders");
        assert_eq!(meetings(&conn).unwrap()[0].planned.as_deref(), Some("Jour fixe"));
        assert_eq!(hits(&conn, "Jour"), 1);
    }

    #[test]
    fn no_text_is_ever_lost_to_the_ai() {
        let mut conn = setup("fassungen");
        let html = |c: &Connection| summary(c, "m1").unwrap().html.unwrap();
        begin_summary(&conn, "m1", 1).unwrap();
        finish_summary(&mut conn, "m1", "<p>KI eins</p>", None, "Rabatt", false).unwrap();
        assert!(!summary(&conn, "m1").unwrap().has_previous);
        assert_eq!(hits(&conn, "Rabatt"), 1, "Suchbegriffe finden das Meeting");

        save_summary(&mut conn, "m1", "<p>Meine Fassung</p>").unwrap();
        assert!(summary(&conn, "m1").unwrap().edited);
        assert_eq!(hits(&conn, "Meine Fassung"), 1);
        assert_eq!(hits(&conn, "eins"), 0, "der alte Text ist aus dem Index");

        // Auf Wunsch neu erzeugt: die eigene Fassung wird die andere.
        finish_summary(&mut conn, "m1", "<p>KI zwei</p>", None, "", false).unwrap();
        assert_eq!(html(&conn), "<p>KI zwei</p>");
        assert!(!summary(&conn, "m1").unwrap().edited);
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(html(&conn), "<p>Meine Fassung</p>");
        // Währenddessen bearbeitet: der Text des Nutzers bleibt vorn.
        finish_summary(&mut conn, "m1", "<p>KI drei</p>", None, "", true).unwrap();
        assert_eq!(html(&conn), "<p>Meine Fassung</p>");
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(html(&conn), "<p>KI drei</p>");
        // Import und Umbenennen lassen alles stehen.
        save(&mut conn, &meeting("m1", 1)).unwrap();
        assert_eq!(html(&conn), "<p>KI drei</p>");
    }

    #[test]
    fn failures_and_interruptions_never_loop() {
        let mut conn = setup("schleife");
        save(&mut conn, &meeting("m2", 2)).unwrap();
        save(&mut conn, &NewMeeting { segments: vec![], ..meeting("leer", 9) }).unwrap();
        let next = |c: &Connection| next_pending(c).unwrap();
        assert_eq!(next(&conn).as_deref(), Some("m2"), "neueste zuerst, leere nie");
        begin_summary(&conn, "m2", 1).unwrap();
        fail_summary(&conn, "m2", "Kein Netz").unwrap();
        assert_eq!(next(&conn).as_deref(), Some("m1"), "nach einem Fehler kein zweiter Versuch");
        for _ in 0..MAX_ATTEMPTS {
            assert_eq!(next(&conn).as_deref(), Some("m1"));
            begin_summary(&conn, "m1", 1).unwrap(); // und die App stürzt ab
        }
        assert_eq!(next(&conn), None);

        // Ein geändertes Transkript zählt neu, aber nicht über eine bearbeitete Fassung hinweg.
        let changed = |id: &str| {
            let mut m = meeting(id, 1);
            m.segments[0].text += "Neu.";
            m
        };
        save(&mut conn, &changed("m1")).unwrap();
        assert_eq!(next(&conn).as_deref(), Some("m1"));
        begin_summary(&conn, "m1", 2).unwrap();
        finish_summary(&mut conn, "m1", "<p>Fertig</p>", None, "", false).unwrap();
        assert_eq!(next(&conn), None);
        save_summary(&mut conn, "m2", "<p>Von Hand</p>").unwrap();
        save(&mut conn, &changed("m2")).unwrap();
        assert_eq!(next(&conn), None);
    }
}
