//! Data layer: SQLite file with meetings, transcript lines and full-text index.
//! Every function blocks and therefore does not belong on the UI thread.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::{ai, first, gate, language, setup, spelling, summary, trash};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Step `i` raises `user_version` from `i` to `i + 1`. New steps are only ever appended.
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

    -- kind: 'title' (seq NULL) or 'segment'. Further kinds of text get values of their own.
    CREATE VIRTUAL TABLE search USING fts5(
        text, meeting_id UNINDEXED, kind UNINDEXED, seq UNINDEXED,
        tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3'
    );
",
    "
    -- Rises whenever the transcript changes. Whoever remembers a line (seq) also remembers this
    -- version; if it differs later, the line may be elsewhere.
    ALTER TABLE meetings ADD COLUMN transcript_version INTEGER NOT NULL DEFAULT 1;
",
    "
    -- What the user or the AI adds is kept apart from the imported data; no import touches it.
    -- default_title: Hex only knew app and time, so the title may give way to the AI's.
    ALTER TABLE meetings ADD COLUMN default_title INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE meetings ADD COLUMN ai_title TEXT;
    ALTER TABLE meetings ADD COLUMN user_title TEXT;
    -- Read once more so that default_title is right.
    UPDATE meetings SET source_stamp = '';

    -- key: from Hex, or 'system' for voices that were not told apart.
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
        -- Search terms from the AI, only for the index.
        keywords      TEXT NOT NULL DEFAULT '',
        -- Transcript version of the last attempt, attempts started but not finished, last error.
        tried_version INTEGER,
        attempts      INTEGER NOT NULL DEFAULT 0,
        error         TEXT
    );

    -- Trigrams find parts of words: 'Nachlass' also in 'Preisnachlass'.
    -- kind: 'title', 'segment' (with seq), 'summary', 'keywords', 'folder', 'tags' or 'participants'.
    CREATE VIRTUAL TABLE search_new USING fts5(
        text, meeting_id UNINDEXED, kind UNINDEXED, seq UNINDEXED,
        tokenize = 'trigram remove_diacritics 1'
    );
    INSERT INTO search_new SELECT text, meeting_id, kind, seq FROM search;
    DROP TABLE search;
    ALTER TABLE search_new RENAME TO search;
",
    "
    -- Read once more: titles without the app name in front, index with AI and calendar titles.
    UPDATE meetings SET source_stamp = '';
",
    "
    CREATE TABLE folders (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE);
    -- Folder of a series. Its meetings are in there, future ones too, unless folder_by_user says otherwise.
    CREATE TABLE series (id TEXT PRIMARY KEY, folder_id INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE);
    -- Only counts with folder_by_user; NULL then explicitly means: in no folder.
    ALTER TABLE meetings ADD COLUMN folder_id INTEGER REFERENCES folders(id) ON DELETE SET NULL;
    ALTER TABLE meetings ADD COLUMN folder_by_user INTEGER NOT NULL DEFAULT 0;
    -- One tag per line. NULL: neither Hex nor the user ever assigned any.
    ALTER TABLE meetings ADD COLUMN tags TEXT;
    -- The assigned event. With event_by_user chosen by the user, or (event_id NULL) explicitly none.
    ALTER TABLE meetings ADD COLUMN event_id TEXT;
    ALTER TABLE meetings ADD COLUMN event_title TEXT;
    ALTER TABLE meetings ADD COLUMN series TEXT;
    -- One name per line, without me and those who declined.
    ALTER TABLE meetings ADD COLUMN attendees TEXT;
    ALTER TABLE meetings ADD COLUMN event_by_user INTEGER NOT NULL DEFAULT 0;
    -- Older versions stored the names from Hex in German.
    UPDATE speakers SET name = 'Speaker ' || substr(name, 10) WHERE name GLOB 'Sprecher [0-9]*';
    UPDATE summaries SET error = 'Cancelled.' WHERE error = 'Abgebrochen.';
    -- Read once more because of the tags.
    UPDATE meetings SET source_stamp = '';
",
    "
    -- Chats with the AI. Ids are the microseconds at which something was asked.
    CREATE TABLE chats (
        id         INTEGER PRIMARY KEY,
        scope      TEXT NOT NULL CHECK (scope IN ('all', 'folder', 'meeting')),
        meeting_id TEXT REFERENCES meetings(id) ON DELETE CASCADE,
        -- Stays when the folder is deleted, so that the chat never quietly turns into one about everything
        -- and undo brings it back. Cleared once a new folder gets the same id.
        folder_id  INTEGER,
        deleted    INTEGER NOT NULL DEFAULT 0
    );
    -- answer and error both NULL: the app quit while the AI was answering.
    CREATE TABLE turns (
        id       INTEGER PRIMARY KEY,
        chat_id  INTEGER NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
        question TEXT NOT NULL,
        answer   TEXT,
        error    TEXT
    );
    CREATE INDEX turns_chat ON turns(chat_id);
    -- What differs from the defaults.
    CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
",
    "
    -- Folder the AI suggests: an existing one, or the name of a new one. Neither: asked, but nothing fits.
    -- A meeting with a row here is never asked about again.
    CREATE TABLE suggestions (
        meeting_id TEXT PRIMARY KEY REFERENCES meetings(id) ON DELETE CASCADE,
        folder_id  INTEGER REFERENCES folders(id) ON DELETE SET NULL,
        name       TEXT,
        dismissed  INTEGER NOT NULL DEFAULT 0
    );
    -- Web domains of the guests' companies, one per line. NULL: not read from the event yet.
    ALTER TABLE meetings ADD COLUMN companies TEXT;
",
    "
    -- The other versions of a summary, the next one to show first (lowest id). At most one is the AI's; those with
    -- text of the user all stay. Who wrote what was kept so far is not known, so it counts as the user's.
    CREATE TABLE versions (
        id         INTEGER PRIMARY KEY,
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        html       TEXT NOT NULL,
        by_user    INTEGER NOT NULL
    );
    CREATE INDEX versions_meeting ON versions(meeting_id);
    INSERT INTO versions (meeting_id, html, by_user)
        SELECT meeting_id, previous_html, 1 FROM summaries WHERE previous_html <> '';
    ALTER TABLE summaries DROP COLUMN previous_html;
    -- The user changed or chose the text since the AI began its latest attempt.
    ALTER TABLE summaries ADD COLUMN touched INTEGER NOT NULL DEFAULT 0;
",
    "
    -- AUTOINCREMENT: the id of a deleted folder is never given to another one, or a chat and an MCP server for the
    -- old folder would show the new one. The tables that refer to folders do so by name and stay as they are;
    -- `open` turns foreign keys off meanwhile, as dropping a table otherwise clears every reference to it.
    CREATE TABLE folders_new (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE COLLATE NOCASE);
    INSERT INTO folders_new SELECT id, name FROM folders;
    DROP TABLE folders;
    ALTER TABLE folders_new RENAME TO folders;
    DELETE FROM sqlite_sequence WHERE name = 'folders';
    -- Which ids were in use before is only known from chats, hence the distance.
    INSERT INTO sqlite_sequence (name, seq) SELECT 'folders', 100 + max(
        (SELECT coalesce(max(id), 0) FROM folders), (SELECT coalesce(max(folder_id), 0) FROM chats));
",
    "
    -- How often the AI gave no usable answer about a folder when this meeting was among those asked about.
    ALTER TABLE meetings ADD COLUMN folder_attempts INTEGER NOT NULL DEFAULT 0;
",
    "
    -- Transcript version of each meeting the answer refers to, as JSON: {\"<id>\": 1}. A time in the answer only
    -- leads to the right place while the meeting still has that version. NULL: from before this was recorded.
    ALTER TABLE turns ADD COLUMN versions TEXT;
",
    "
    -- What the user writes during a meeting, always apart from the summary. id is that of the recording in Hex and
    -- thus of the later meeting, or a draft's. Deliberately no foreign key: notes come before the meeting and stay
    -- if there never is one.
    CREATE TABLE notes (
        id            TEXT PRIMARY KEY,
        html          TEXT NOT NULL DEFAULT '',
        -- As they were before the first change after the import.
        original      TEXT,
        -- As the current summary knows them.
        used          TEXT,
        -- Set by the user during the recording; moves to the meeting on import.
        title         TEXT,
        created_at_ms INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER))
    );
",
    "
    -- Folder the recording was started from; moves to the meeting on import.
    ALTER TABLE notes ADD COLUMN folder_id INTEGER REFERENCES folders(id) ON DELETE SET NULL;
    -- How far the recording was when the question was asked. NULL: the meeting was over.
    ALTER TABLE turns ADD COLUMN as_of_ms INTEGER;
    -- Without the foreign key to meetings: questions come before the meeting, like notes, and stay with its id.
    CREATE TABLE chats_new (
        id         INTEGER PRIMARY KEY,
        scope      TEXT NOT NULL CHECK (scope IN ('all', 'folder', 'meeting')),
        meeting_id TEXT,
        folder_id  INTEGER,
        deleted    INTEGER NOT NULL DEFAULT 0
    );
    INSERT INTO chats_new SELECT id, scope, meeting_id, folder_id, deleted FROM chats;
    DROP TABLE chats;
    ALTER TABLE chats_new RENAME TO chats;
",
    "
    -- Deleted meetings and notes while there is undo, as JSON per row; see trash.rs.
    CREATE TABLE trash (batch INTEGER NOT NULL, tbl TEXT NOT NULL, row TEXT NOT NULL);
    -- Meetings the import leaves out. Nothing but the id.
    CREATE TABLE deleted (id TEXT PRIMARY KEY) WITHOUT ROWID;
    -- Notes without a meeting were only hidden when they were deleted.
    DELETE FROM notes WHERE html = '' AND original IS NOT NULL AND id NOT IN (SELECT id FROM meetings);
    -- The index drops the words of deleted rows at once instead of just marking them.
    INSERT INTO search (search, rank) VALUES ('secure-delete', 1);
",
    "
    -- NULL everywhere: a folder as it was before. color is the name of one of the tones in folder.rs.
    ALTER TABLE folders ADD COLUMN emoji TEXT;
    ALTER TABLE folders ADD COLUMN color TEXT;
    -- What the AI should know about the meetings in this folder, and the user's template for their summaries.
    ALTER TABLE folders ADD COLUMN context TEXT;
    ALTER TABLE folders ADD COLUMN template TEXT;
",
    "
    -- What to know before an event, from earlier meetings; see briefing.rs. Gone once the event is over.
    CREATE TABLE briefings (
        event_id TEXT PRIMARY KEY,
        end_ms   INTEGER NOT NULL,
        -- Every meeting the AI got to see, as a JSON list of ids. Deleting one deletes the briefing.
        meetings TEXT NOT NULL,
        -- Transcript versions and summaries it rests on. If they differ by now, it is out of date.
        state    TEXT NOT NULL,
        -- Calls to the AI for this event, counted before they begin.
        calls    INTEGER NOT NULL,
        -- JSON, empty list: nothing worth knowing. NULL: no usable answer yet.
        points   TEXT
    ) WITHOUT ROWID;
",
    "
    -- Misheard names in one meeting. segments keeps what Hex wrote; see spelling.rs.
    CREATE TABLE corrections (
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        heard      TEXT NOT NULL,
        correct    TEXT NOT NULL,
        PRIMARY KEY (meeting_id, heard)
    ) WITHOUT ROWID;
",
    "
    -- Passages removed from a transcript for good: only when they were said, never what; see trash.rs.
    CREATE TABLE removed (
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        source     TEXT NOT NULL,
        start_ms   INTEGER NOT NULL,
        end_ms     INTEGER NOT NULL,
        PRIMARY KEY (meeting_id, source, start_ms, end_ms)
    ) WITHOUT ROWID;
",
    "
    -- 1: written before a passage was removed from the transcript, so it may still have it.
    ALTER TABLE summaries ADD COLUMN stale INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE versions ADD COLUMN stale INTEGER NOT NULL DEFAULT 0;
",
    "
    -- The event whose recording was started from the home page, until the meeting is assigned to it.
    ALTER TABLE notes ADD COLUMN event_id TEXT;
",
    "
    -- Suggestions for what to do after a meeting; see actions.rs.
    -- state: transcript version and number of lines, which removing a passage changes and undo restores.
    CREATE TABLE action_runs (
        meeting_id TEXT PRIMARY KEY REFERENCES meetings(id) ON DELETE CASCADE,
        state      TEXT NOT NULL,
        -- Calls to the AI for this state, counted before they begin.
        calls      INTEGER NOT NULL DEFAULT 0,
        finished   INTEGER NOT NULL DEFAULT 0,
        -- The user asked for it, and why that failed.
        wanted     INTEGER NOT NULL DEFAULT 0,
        error      TEXT
    ) WITHOUT ROWID;
    -- AUTOINCREMENT: a click on a suggestion that is gone must not reach another one.
    CREATE TABLE actions (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        state      TEXT NOT NULL,
        status     TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'done', 'dismissed')),
        kind       TEXT NOT NULL CHECK (kind IN ('block', 'reminder', 'mail')),
        -- JSON. NULL: handled, but what it rests on was removed; the rest keeps it from being suggested again.
        content    TEXT,
        -- JSON: line number and start of every transcript line it rests on.
        sources    TEXT NOT NULL,
        -- JSON: what was created in Calendar or Reminders, for undo.
        created    TEXT
    );
    CREATE INDEX actions_meeting ON actions(meeting_id);
",
    "
    -- Notes for a coming event have the id event-<event_id> until its recording takes them along; see prep.rs.
    ALTER TABLE notes ADD COLUMN event_title TEXT;
    ALTER TABLE notes ADD COLUMN event_start_ms INTEGER;
    ALTER TABLE notes ADD COLUMN event_end_ms INTEGER;
    -- The recording they do not belong to, as the user said.
    ALTER TABLE notes ADD COLUMN not_for TEXT;
    -- What was there before the recording: planned, not said.
    ALTER TABLE notes ADD COLUMN prep TEXT;
",
    "
    -- Without AI; see gate.rs. In meetings and notes 1: set there, 2: because of a folder they were in since.
    ALTER TABLE folders ADD COLUMN no_ai INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE meetings ADD COLUMN no_ai INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE notes ADD COLUMN no_ai INTEGER NOT NULL DEFAULT 0;
",
    "
    -- Suggested once per meeting: another spelling for a word, or the name of a guest for a voice; see names.rs.
    CREATE TABLE name_offers (
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        kind       TEXT NOT NULL CHECK (kind IN ('word', 'speaker')),
        -- The word in the transcript or the key of the voice.
        heard      TEXT NOT NULL,
        correct    TEXT NOT NULL,
        state      TEXT NOT NULL CHECK (state IN ('open', 'taken', 'dismissed')),
        PRIMARY KEY (meeting_id, kind)
    );
",
    "
    -- What is without AI, see gate.rs: meetings, recordings and notes, whether or not there is a row for them already
    -- or still. Folders have a mark of their own.
    CREATE TABLE no_ai (
        id        TEXT PRIMARY KEY,
        -- Only because of a folder it was in since.
        by_folder INTEGER NOT NULL
    );
    INSERT OR IGNORE INTO no_ai
        SELECT id, no_ai = 2 FROM meetings WHERE no_ai
        UNION ALL SELECT id, no_ai = 2 FROM notes WHERE no_ai
        UNION ALL SELECT json_extract(row, '$.id'), json_extract(row, '$.no_ai') = 2 FROM trash
            WHERE tbl IN ('meetings', 'notes') AND json_extract(row, '$.no_ai');
    ALTER TABLE meetings DROP COLUMN no_ai;
    ALTER TABLE notes DROP COLUMN no_ai;
    -- The series of the event, one id per line, as only the calendar knows it and not for long.
    ALTER TABLE notes ADD COLUMN event_series TEXT;
",
    "
    -- Every meeting the answer may have something from, as a list of ids, for when AI is turned off for one of them.
    -- NULL: not known, as for answers from before.
    ALTER TABLE turns ADD COLUMN read TEXT;
",
    "
    -- Nobody recorded it, the user made it from their notes; see from_notes.rs.
    ALTER TABLE meetings ADD COLUMN from_notes INTEGER NOT NULL DEFAULT 0;
    -- Errors from before are final until the user tries again, now that attempts count across errors.
    UPDATE summaries SET attempts = 3 WHERE error IS NOT NULL;
",
    "
    -- Who was audible when in Google Meet, as the browser says, in Unix time. By recording, as there is no meeting yet;
    -- gone once there is one, see voices.rs.
    CREATE TABLE heard (
        recording_id TEXT NOT NULL,
        voice        INTEGER NOT NULL,
        start_ms     INTEGER NOT NULL,
        end_ms       INTEGER NOT NULL,
        PRIMARY KEY (recording_id, voice, start_ms)
    ) WITHOUT ROWID;
    CREATE TABLE heard_names (
        recording_id TEXT NOT NULL,
        voice        INTEGER NOT NULL,
        name         TEXT NOT NULL,
        sure         REAL NOT NULL,
        PRIMARY KEY (recording_id, voice)
    ) WITHOUT ROWID;
",
    "
    -- One word per meeting as before, but a name for each voice.
    ALTER TABLE name_offers RENAME TO old_offers;
    CREATE TABLE name_offers (
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        kind       TEXT NOT NULL CHECK (kind IN ('word', 'speaker')),
        -- The word in the transcript or the key of the voice.
        heard      TEXT NOT NULL,
        correct    TEXT NOT NULL,
        state      TEXT NOT NULL CHECK (state IN ('open', 'taken', 'dismissed')),
        PRIMARY KEY (meeting_id, kind, heard)
    );
    CREATE UNIQUE INDEX one_word ON name_offers (meeting_id) WHERE kind = 'word';
    INSERT INTO name_offers SELECT * FROM old_offers;
    DROP TABLE old_offers;
",
    "
    -- Who said a line according to Google Meet. Only a suggestion until taken; see voices.rs.
    CREATE TABLE meet_lines (
        meeting_id TEXT NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
        start_ms   INTEGER NOT NULL,
        end_ms     INTEGER NOT NULL,
        -- Two people can have the same name.
        voice      INTEGER NOT NULL,
        name       TEXT NOT NULL,
        taken      INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (meeting_id, start_ms, end_ms)
    ) WITHOUT ROWID;
",
    "
    -- When Hex was last asked to record for these notes. NULL: never, so no recording takes them by itself.
    ALTER TABLE notes ADD COLUMN tried_at_ms INTEGER;
",
    "
    -- What the user wished for this version, and in a second line what the AI could not do of it.
    ALTER TABLE summaries ADD COLUMN wish TEXT;
    ALTER TABLE versions ADD COLUMN wish TEXT;
    -- The wish for a run still to come, '' for none. NULL: that of the version on the page.
    ALTER TABLE summaries ADD COLUMN asked TEXT;
",
    "
    -- JSON: the event of the meeting at that time and the suggestion as the user changed it. \"content\" stays what was
    -- suggested until it is done.
    ALTER TABLE actions ADD COLUMN edited TEXT;
",
];

/// A meeting as it comes from the source.
pub struct NewMeeting {
    pub id: String,
    pub title: String,
    /// The title is only a placeholder made of app and time.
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

#[derive(Clone)]
pub struct NewSegment {
    /// `microphone` or `system`.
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
    /// Title of the event; may equal `title`.
    pub planned: Option<String>,
    pub app: Option<String>,
    /// "Today", "Yesterday" or "Thursday, December 17".
    pub day: String,
    /// Start in local time, `HH:MM`.
    pub time: String,
    pub started_at_ms: i64,
    pub duration_ms: Option<i64>,
    pub folder: Option<i64>,
    pub tags: Vec<String>,
    /// Id of the assigned event.
    pub event: Option<String>,
    /// The user chose the event, or explicitly none.
    pub event_by_user: bool,
    /// Id of the series the event belongs to.
    pub series: Option<String>,
    /// Guests other than me.
    pub attendees: Vec<String>,
    /// Name of the folder the AI suggests, as long as the meeting is in none and the user has not decided.
    pub suggested: Option<String>,
    /// Open suggestions for what to do next.
    pub steps: usize,
    /// Nothing of it goes to Claude; see gate.rs.
    pub no_ai: bool,
    /// Made from the user's notes, without a recording; see from_notes.rs.
    pub from_notes: bool,
    /// A recording of the same event, which such a meeting may belong to. Only the user can tell.
    pub recording: Option<String>,
}

impl Meeting {
    /// Whether the list says how many next steps there are.
    pub fn has_fresh_steps(&self) -> bool {
        self.steps > 0 && ["Today", "Yesterday"].contains(&&*self.day)
    }
}

/// Speaker key of the user's own microphone.
pub const ME: &str = "microphone";
/// Speaker key for voices Hex could not tell apart.
pub const OTHERS: &str = "system";

#[derive(Default)]
pub struct Transcript {
    /// Together with `Segment::seq` a verifiable location.
    pub version: i64,
    pub lines: Vec<Segment>,
    /// By time.
    pub removed: Vec<Removed>,
    /// Hex still has the recording, see `listen`. Only looked at for the open page.
    pub has_sound: bool,
}

#[derive(Clone, Debug)]
pub struct Segment {
    /// Line number from 0; valid while the meeting's `transcript_version` stays the same.
    pub seq: i64,
    /// Key from Hex, `ME` or `OTHERS`, or `meet:` and the voice there.
    pub key: String,
    pub speaker: String,
    pub start_ms: i64,
    pub text: String,
}

/// Opens (and creates) `meety.db` in the data folder and brings the schema up to date.
pub fn open(data_dir: &Path) -> Result<Connection> {
    open_or_create(data_dir, |_| Ok(()))
}

/// The same for the first one when Meety starts: a database that is new gets the setup of Hex and the question before
/// the first summary.
pub fn open_new(data_dir: &Path) -> Result<Connection> {
    open_or_create(data_dir, |conn| {
        first::ask_later(conn)?;
        setup::ask_later(conn)
    })
}

fn open_or_create(data_dir: &Path, created: fn(&Connection) -> Result<()>) -> Result<Connection> {
    open_and_migrate(data_dir, created).map_err(|e| {
        let backups = data_dir.join("backups");
        if !is_damaged(&*e) || std::fs::read_dir(&backups).map_or(0, Iterator::count) == 0 {
            return e;
        }
        format!(
            "The database is damaged ({e}). Copies from before updates of Meety are in {}. To go back to the latest \
             one, quit Meety, move meety.db, meety.db-wal and meety.db-shm to another folder and put the copy in the \
             place of meety.db. What you did since then is missing in it.",
            backups.display()
        )
        .into()
    })
}

fn is_damaged(e: &(dyn std::error::Error + 'static)) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    let code = e.downcast_ref::<rusqlite::Error>().and_then(|e| e.sqlite_error_code());
    matches!(code, Some(DatabaseCorrupt | NotADatabase))
}

fn open_and_migrate(data_dir: &Path, created: fn(&Connection) -> Result<()>) -> Result<Connection> {
    // Readable only by the user, like Hex's folder.
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(data_dir)?;
    // One process at a time backs up and migrates; whoever comes later finds the work done. Released on return.
    let lock = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(data_dir.join("meety.lock"))?;
    lock.lock()?;
    let mut conn = Connection::open(data_dir.join("meety.db"))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    // Off for the migration, see there. Has no effect inside a transaction.
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = OFF;")?;
    let version: usize = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    // A new database has nothing to lose yet.
    if (1..MIGRATIONS.len()).contains(&version) {
        back_up(&conn, data_dir, version).map_err(|e| {
            if is_damaged(&*e) {
                return e;
            }
            format!(
                "This version of Meety has to update its database, but could not back it up first. Nothing was \
                 changed. Make sure there is enough free disk space and start Meety again. ({e})"
            )
            .into()
        })?;
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: usize = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > MIGRATIONS.len() {
        return Err("The database is from a newer version of Meety.".into());
    }
    if version < MIGRATIONS.len() {
        let broken = "SELECT count(*) FROM pragma_foreign_key_check";
        let before: i64 = tx.query_row(broken, [], |r| r.get(0))?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version) {
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", i + 1)?;
        }
        if tx.query_row(broken, [], |r| r.get::<_, i64>(0))? > before {
            return Err(
                "Updating the database would have lost connections between its entries. Nothing was changed.".into()
            );
        }
        if version == 0 {
            created(&tx)?;
        }
    }
    tx.commit()?;
    // What is deleted is overwritten in the file.
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;")?;
    Ok(conn)
}

/// Copies the database to `backups/` before its schema changes and keeps the last three copies. To go back, quit
/// Meety, remove `meety.db-wal` and `meety.db-shm` and put a copy in the place of `meety.db`.
fn back_up(conn: &Connection, data_dir: &Path, version: usize) -> Result<()> {
    const KEEP: usize = 3;
    let dir = data_dir.join("backups");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let now: String = conn.query_row("SELECT strftime('%Y%m%d-%H%M%S', 'now', 'localtime')", [], |r| r.get(0))?;
    // Under its name only once it is complete. `open` holds the lock, so a file that is there already is a leftover.
    let partial = dir.join("meety-partial.tmp");
    match std::fs::remove_file(&partial) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let copy = || -> Result<()> {
        conn.execute("VACUUM INTO ?1", [partial.to_str().ok_or("The path of the data folder is not valid text.")?])?;
        std::fs::File::open(&partial)?.sync_all()?;
        Ok(std::fs::rename(&partial, dir.join(format!("meety-{now}-v{version}.db")))?)
    };
    if let Err(e) = copy() {
        // Most likely the disk is full, and half a copy only takes up space. SQLite can leave its journal as well.
        for leftover in ["meety-partial.tmp", "meety-partial.tmp-journal"] {
            let _ = std::fs::remove_file(dir.join(leftover));
        }
        return Err(e);
    }

    // Only our own files, recognized by the exact form of the name; the time comes first, so they sort by age.
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let ours = |name: &String| {
        let parts: Vec<&str> = name.split('-').collect();
        matches!(parts[..], ["meety", day, time, v] if digits(day, 8) && digits(time, 6)
            && v.strip_prefix('v').and_then(|v| v.strip_suffix(".db")).is_some_and(|v| v.parse::<u32>().is_ok()))
    };
    let mut copies: Vec<String> =
        std::fs::read_dir(&dir)?.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(ours).collect();
    copies.sort();
    for old in copies.iter().rev().skip(KEEP) {
        // Too many copies do no harm.
        let _ = std::fs::remove_file(dir.join(old));
    }
    Ok(())
}

/// Opens the existing database only for reading, also next to the running app. Creates nothing and does not
/// migrate the schema.
pub fn open_read_only(data_dir: &Path) -> Result<Connection> {
    let conn = open_as_is(data_dir, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    Ok(conn)
}

/// The same for writing.
pub fn open_existing(data_dir: &Path) -> Result<Connection> {
    let conn = open_as_is(data_dir, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;")?;
    Ok(conn)
}

fn open_as_is(data_dir: &Path, flags: OpenFlags) -> Result<Connection> {
    let path = data_dir.join("meety.db");
    if !path.is_file() {
        return Err("There is no Meety database yet. Please start the Meety app once.".into());
    }
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let version: usize = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < MIGRATIONS.len() {
        return Err("The Meety database is from an older version. Please start the Meety app once.".into());
    }
    if version > MIGRATIONS.len() {
        return Err(
            "The Meety database is newer than this server. Please restart it, for example with a new Claude session, \
                    and check that it belongs to the current Meety app."
                .into(),
        );
    }
    Ok(conn)
}

/// Key data of a meeting for the MCP server.
pub struct Brief {
    pub id: String,
    pub title: String,
    pub planned: Option<String>,
    pub folder: Option<String>,
    pub tags: Vec<String>,
    pub series: Option<String>,
    pub attendees: Vec<String>,
    pub from_notes: bool,
    /// Start in local time, `YYYY-MM-DD HH:MM`.
    pub date: String,
    /// Current version of the summary as HTML.
    pub html: Option<String>,
}

/// Meetings in the period (`YYYY-MM-DD`, both days included), newest first, except for those without AI.
pub fn briefs(conn: &Connection, from: &str, to: &str) -> Result<Vec<Brief>> {
    let mut q = conn.prepare(&format!(
        "SELECT id, {TITLE}, strftime('%Y-%m-%d %H:%M', started_at_ms / 1000, 'unixepoch', 'localtime') AS date, html,
             {PLANNED}, (SELECT name FROM folders WHERE id = {FOLDER}), tags, series, attendees, from_notes
         FROM meetings LEFT JOIN summaries ON meeting_id = id
         WHERE substr(date, 1, 10) BETWEEN ?1 AND ?2 AND id NOT IN (SELECT id FROM no_ai) ORDER BY started_at_ms DESC, id"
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
            from_notes: r.get(9)?,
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

/// Creates a meeting or replaces its source data, all or nothing. A deleted one stays deleted.
pub fn save(conn: &mut Connection, m: &NewMeeting) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if trash::is_deleted(&tx, &m.id)? {
        return Ok(());
    }
    let new = tx.query_row("SELECT NOT EXISTS (SELECT 1 FROM meetings WHERE id = ?1)", [&m.id], |r| r.get(0))?;
    // Upsert instead of REPLACE, which would cascade and delete everything attached to the meeting.
    tx.execute(
        "INSERT INTO meetings (id, title, default_title, app, started_at_ms, ended_at_ms, duration_ms, source_stamp)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (id) DO UPDATE SET title = excluded.title, default_title = excluded.default_title,
             app = excluded.app,
             started_at_ms = excluded.started_at_ms, ended_at_ms = excluded.ended_at_ms,
             duration_ms = excluded.duration_ms, source_stamp = excluded.source_stamp",
        params![m.id, m.title, m.default_title, m.app, m.started_at_ms, m.ended_at_ms, m.duration_ms, m.source_stamp],
    )?;
    // Hex finished a recording after all that the user had given up on: now there is more than their notes.
    if m.segments.iter().map(|s| s.text.chars().count() as i64).sum::<i64>() >= MIN_CHARS {
        let sql = "UPDATE meetings SET from_notes = 0, transcript_version = transcript_version + 1
                   WHERE id = ?1 AND from_notes";
        tx.execute(sql, [&m.id])?;
    }
    let filed = take_over_notes(&tx, &m.id)?;
    // Tags from Hex only count while Meety knows none; otherwise removed ones would come back.
    let tags = m.tags.join("\n");
    let tagged =
        tx.execute("UPDATE meetings SET tags = ?2 WHERE id = ?1 AND tags IS NULL AND ?2 <> ''", [&m.id, &tags])?;
    if tagged + filed > 0 {
        index_filing(&tx)?;
    }
    save_details(&tx, m, new)?;
    tx.commit()?;
    Ok(())
}

/// Title and folder the user gave the notes are those of their meeting. Returns how many were filed.
pub fn take_over_notes(tx: &Transaction, id: &str) -> Result<usize> {
    // Handed over once, so that a title removed later does not come back.
    tx.execute(
        "UPDATE meetings SET user_title = n.title FROM notes n
         WHERE meetings.id = ?1 AND n.id = ?1 AND n.title IS NOT NULL",
        [id],
    )?;
    let filed = tx.execute(
        "UPDATE meetings SET folder_id = n.folder_id, folder_by_user = 1 FROM notes n
         WHERE meetings.id = ?1 AND n.id = ?1 AND n.folder_id IS NOT NULL",
        [id],
    )?;
    tx.execute("UPDATE notes SET title = NULL, folder_id = NULL WHERE id = ?1", [id])?;
    Ok(filed)
}

fn save_details(tx: &Transaction, m: &NewMeeting, new: bool) -> Result<()> {
    let segments = without_removed(tx, m)?;
    if transcript_differs(tx, &m.id, &segments)? {
        tx.execute("UPDATE meetings SET transcript_version = transcript_version + 1 WHERE id = ?1", [&m.id])?;
    }
    tx.execute("DELETE FROM speakers WHERE meeting_id = ?1", [&m.id])?;
    tx.execute("DELETE FROM segments WHERE meeting_id = ?1", [&m.id])?;
    // Looking for old rows takes a pass over the whole index, so not for each meeting of a first import.
    if !new {
        tx.execute("DELETE FROM search WHERE meeting_id = ?1 AND kind IN ('title', 'segment')", [&m.id])?;
    }
    add_title(tx, &m.id)?;

    let mut speaker = tx.prepare("INSERT OR REPLACE INTO speakers (meeting_id, key, name) VALUES (?1, ?2, ?3)")?;
    for (key, name) in &m.speakers {
        speaker.execute([&m.id, key, name])?;
    }
    let mut segment = tx.prepare(
        "INSERT INTO segments (meeting_id, seq, source, speaker, start_ms, end_ms, text)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for (seq, s) in segments {
        segment.execute(params![m.id, seq, s.source, s.speaker, s.start_ms, s.end_ms, s.text])?;
    }
    add_transcript(tx, &m.id)
}

/// Makes the transcript searchable as it is shown, with misheard names corrected.
// ponytail: scans the whole index because meeting_id is not indexed there. Only happens on import and after a
// correction; from a few hundred thousand lines, a mapping table rowid -> meeting.
pub fn index_transcript(tx: &Transaction, id: &str) -> Result<()> {
    tx.execute("DELETE FROM search WHERE meeting_id = ?1 AND kind = 'segment'", [id])?;
    add_transcript(tx, id)
}

fn add_transcript(tx: &Transaction, id: &str) -> Result<()> {
    let mut index = tx.prepare("INSERT INTO search (text, meeting_id, kind, seq) VALUES (?1, ?2, 'segment', ?3)")?;
    for line in transcript_in(tx, id)?.lines {
        index.execute(params![line.text, id, line.seq])?;
    }
    Ok(())
}

/// A passage the user removed. Its lines are missing in the transcript, the others keep their numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct Removed {
    /// `microphone` or `system`.
    pub source: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

/// What the user removed from the transcript, by time.
pub fn removed(conn: &Connection, id: &str) -> Result<Vec<Removed>> {
    let mut q = conn.prepare(
        "SELECT source, start_ms, end_ms FROM removed WHERE meeting_id = ?1 ORDER BY start_ms, end_ms, source",
    )?;
    let rows = q.query_map([id], |r| Ok(Removed { source: r.get(0)?, start_ms: r.get(1)?, end_ms: r.get(2)? }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// `None`: nothing was removed from this transcript.
pub fn rest(conn: &Connection, id: &str) -> Result<Option<summary::Rest>> {
    let sql = "SELECT transcript_version, (SELECT json_group_array(seq) FROM segments WHERE meeting_id = m.id)
               FROM meetings m WHERE id = ?1 AND EXISTS (SELECT 1 FROM removed WHERE meeting_id = m.id)";
    let row: Option<(i64, String)> = conn.query_row(sql, [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    row.map(|(version, seqs)| Ok(summary::Rest { version, seqs: serde_json::from_str(&seqs)? })).transpose()
}

/// If Hex cuts or times its lines anew, everything this close to a removed passage stays out as well.
const REMOVED_MARGIN_MS: i64 = 2000;

/// The lines with their numbers, except for removed ones. Lines at the very times of a stored one were there when
/// the user chose, so they stay, however close they are.
fn without_removed<'a>(tx: &Transaction, m: &'a NewMeeting) -> Result<Vec<(i64, &'a NewSegment)>> {
    let removed = removed(tx, &m.id)?;
    let mut q = tx.prepare("SELECT source, start_ms, end_ms FROM segments WHERE meeting_id = ?1")?;
    let stored = q.query_map([&m.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let stored: HashSet<(String, i64, i64)> = stored.collect::<rusqlite::Result<_>>()?;
    let stays = |s: &NewSegment| {
        let mut same_voice = removed.iter().filter(|r| r.source == s.source);
        if stored.contains(&(s.source.into(), s.start_ms, s.end_ms)) {
            return !same_voice.any(|r| (r.start_ms, r.end_ms) == (s.start_ms, s.end_ms));
        }
        !same_voice.any(|r| s.start_ms < r.end_ms + REMOVED_MARGIN_MS && s.end_ms > r.start_ms - REMOVED_MARGIN_MS)
    };
    Ok((0..).zip(&m.segments).filter(|(_, s)| stays(s)).collect())
}

/// Whether the stored transcript differs from `new`; on the first import there is none yet.
fn transcript_differs(tx: &Transaction, id: &str, new: &[(i64, &NewSegment)]) -> Result<bool> {
    let mut q = tx.prepare(
        "SELECT seq, source, speaker, start_ms, end_ms, text FROM segments WHERE meeting_id = ?1 ORDER BY seq",
    )?;
    let old = q.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
    let old: Vec<(i64, String, Option<String>, i64, i64, String)> = old.collect::<rusqlite::Result<_>>()?;
    let new = new.iter().map(|(i, s)| (*i, s.source.into(), s.speaker.clone(), s.start_ms, s.end_ms, s.text.clone()));
    let first = old.is_empty() && removed(tx, id)?.is_empty();
    Ok(!first && !new.eq(old))
}

/// The displayed title: the user's own, else the AI's, else the event's, else the one from Hex.
pub const TITLE: &str = "coalesce(user_title, ai_title, event_title, title)";
/// The title of the event, from the calendar or from Hex; placeholders made of app and time are none.
pub const PLANNED: &str = "coalesce(event_title, CASE WHEN NOT default_title THEN title END)";
pub const FOLDER: &str =
    "CASE WHEN folder_by_user THEN folder_id ELSE (SELECT folder_id FROM series WHERE id = meetings.series) END";

/// For tables with a `meeting_id`: changes with every part of the transcript, see `action_runs`. Names what was
/// removed, as what is left can have just as many lines without another part.
pub const TRANSCRIPT_STATE: &str = "(SELECT m.transcript_version || ':' ||
    (SELECT count(*) FROM segments s WHERE s.meeting_id = m.id) ||
    coalesce((SELECT group_concat(' ' || source || start_ms || '-' || end_ms, '' ORDER BY source, start_ms, end_ms)
              FROM removed r WHERE r.meeting_id = m.id), '') FROM meetings m WHERE m.id = meeting_id)";

/// The lines with the key of their speaker, and the name from Google Meet if the user took it.
pub const SPOKEN: &str = "(SELECT s.meeting_id, s.seq, s.source, s.start_ms, s.text, l.name AS meet,
        CASE source WHEN 'system' THEN coalesce('meet:' || l.voice, speaker, 'system') ELSE source END AS key
    FROM segments s LEFT JOIN meet_lines l ON l.taken AND s.source = 'system' AND l.meeting_id = s.meeting_id
        AND l.start_ms = s.start_ms AND l.end_ms = s.end_ms)";

/// The suggestions that still hold. What rests on another transcript may be about something the user removed. One without
/// a source is from a chat and was asked for, so it only goes with a removed passage. One the user is working on is
/// theirs and never goes without asking, see `trash::Leftovers`.
pub fn holds() -> String {
    format!(
        "(CASE WHEN {WORKED_ON} THEN 1 WHEN sources = '[]' OR actions.edited IS NOT NULL THEN {}
              ELSE state IS {TRANSCRIPT_STATE} END)",
        untouched()
    )
}

/// SQL: a suggestion the user has changed and not decided about yet.
pub const WORKED_ON: &str = "(actions.edited IS NOT NULL AND status = 'open' AND content IS NOT NULL)";

/// SQL: no passage was removed since this suggestion. A state names them after a space.
pub fn untouched() -> String {
    let removed = |state: &str| format!("substr({state}, instr({state} || ' ', ' '))");
    format!("{} IS {}", removed("state"), removed(TRANSCRIPT_STATE))
}

pub fn split_lines(s: Option<String>) -> Vec<String> {
    s.iter().flat_map(|s| s.lines()).map(str::to_owned).collect()
}

/// Makes folders, tags and guests of all meetings searchable.
// ponytail: compares all, since one folder name or series affects many meetings at once, but only writes what changed.
pub fn index_filing(tx: &Transaction) -> Result<()> {
    gate::follow(tx)?;
    let filed = tx
        .prepare(&format!(
            "SELECT f.name, m.id, 'folder' FROM (SELECT id, {FOLDER} AS folder FROM meetings) m
             JOIN folders f ON f.id = m.folder
             UNION ALL SELECT tags, id, 'tags' FROM meetings WHERE tags <> ''
             UNION ALL SELECT attendees, id, 'participants' FROM meetings WHERE attendees <> ''"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut missing: BTreeSet<(String, String, String)> = filed;
    let sql = "SELECT text, meeting_id, kind, rowid FROM search WHERE kind IN ('folder', 'tags', 'participants')";
    let mut q = tx.prepare(sql)?;
    let known = q.query_map([], |r| Ok(((r.get(0)?, r.get(1)?, r.get(2)?), r.get(3)?)))?;
    let known: Vec<(_, i64)> = known.collect::<rusqlite::Result<_>>()?;
    for (row, at) in known {
        if !missing.remove(&row) {
            tx.execute("DELETE FROM search WHERE rowid = ?1", [at])?;
        }
    }
    for (text, id, kind) in missing {
        tx.execute("INSERT INTO search (text, meeting_id, kind) VALUES (?1, ?2, ?3)", [text, id, kind])?;
    }
    Ok(())
}

/// A meeting can be found by its displayed title and by that of its event.
pub fn index_title(tx: &Transaction, id: &str) -> Result<()> {
    tx.execute("DELETE FROM search WHERE meeting_id = ?1 AND kind = 'title'", [id])?;
    add_title(tx, id)
}

fn add_title(tx: &Transaction, id: &str) -> Result<()> {
    let sql = format!("SELECT {TITLE} || coalesce(char(10) || {PLANNED}, '') FROM meetings WHERE id = ?1");
    let title: String = tx.query_row(&sql, [id], |r| r.get(0))?;
    tx.execute("INSERT INTO search (text, meeting_id, kind) VALUES (?1, ?2, 'title')", [&title, id])?;
    Ok(())
}

/// Replaces the index text of a kind that exists once per meeting.
pub fn index_text(tx: &Transaction, id: &str, kind: &str, text: String) -> Result<()> {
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
        title: if title.is_empty() { "Untitled".into() } else { title },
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
        suggested: r.get(16)?,
        started_at_ms: r.get(17)?,
        steps: r.get(18)?,
        no_ai: r.get(19)?,
        from_notes: r.get(20)?,
        recording: r.get(21)?,
    })
}

/// The local day of a point in time, as in the list of meetings.
pub fn day_of(conn: &Connection, ms: i64) -> Result<String> {
    Ok(conn.query_row(
        "SELECT date(?1 / 1000, 'unixepoch', 'localtime'),
             CAST(strftime('%w', ?1 / 1000, 'unixepoch', 'localtime') AS INTEGER),
             date('now', 'localtime'), date('now', 'localtime', '-1 day')",
        [ms],
        |r| {
            let (day, today, yesterday): (String, String, String) = (r.get(0)?, r.get(2)?, r.get(3)?);
            Ok(day_label(&day, r.get(1)?, &today, &yesterday))
        },
    )?)
}

/// The same as a date that stays right, for texts that are read on another day.
pub fn date_of(conn: &Connection, ms: i64) -> Result<String> {
    let sql = "SELECT date(?1 / 1000, 'unixepoch', 'localtime'),
         CAST(strftime('%w', ?1 / 1000, 'unixepoch', 'localtime') AS INTEGER), strftime('%Y', 'now', 'localtime')";
    let label = |r: &rusqlite::Row| Ok(day_label(&r.get::<_, String>(0)?, r.get(1)?, &r.get::<_, String>(2)?, ""));
    Ok(conn.query_row(sql, [ms], label)?)
}

/// The current transcript version of every meeting.
pub fn transcript_versions(conn: &Connection) -> Result<HashMap<String, i64>> {
    let mut q = conn.prepare("SELECT id, transcript_version FROM meetings")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Displayed title of a meeting; `None` if there is no such meeting.
pub fn title(conn: &Connection, id: &str) -> Result<Option<String>> {
    Ok(conn.query_row(&format!("SELECT {TITLE} FROM meetings WHERE id = ?1"), [id], |r| r.get(0)).optional()?)
}

/// What the user set differently from the default.
pub fn setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    Ok(conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()?)
}

/// `None` returns to the default.
pub fn set_setting(conn: &Connection, key: &str, value: Option<&str>) -> Result<()> {
    match value {
        Some(value) => conn.execute("INSERT OR REPLACE INTO settings VALUES (?1, ?2)", [key, value])?,
        None => conn.execute("DELETE FROM settings WHERE key = ?1", [key])?,
    };
    Ok(())
}

pub const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `day`, `today` and `yesterday` as `YYYY-MM-DD`.
fn day_label(day: &str, weekday: usize, today: &str, yesterday: &str) -> String {
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    if day == today {
        return "Today".into();
    }
    if day == yesterday {
        return "Yesterday".into();
    }
    let mut parts = day.split('-').map(|p| p.parse::<usize>().unwrap_or(1));
    let (year, month, d) = (parts.next().unwrap_or(1), parts.next().unwrap_or(1), parts.next().unwrap_or(1));
    let label = format!("{}, {} {d}", DAYS[weekday % 7], MONTHS[(month - 1) % 12]);
    if today.starts_with(&format!("{year:04}")) { label } else { format!("{label}, {year}") }
}

/// For a meeting from notes: a recording of its event, unless the user said that these notes are not for it.
const RECORDING: &str = "(SELECT r.id FROM meetings r
    WHERE r.event_id = meetings.event_id AND NOT r.from_notes AND NOT EXISTS
        (SELECT 1 FROM notes n WHERE n.id = meetings.id
             AND instr(char(10) || n.not_for || char(10), char(10) || r.id || char(10)))
    ORDER BY r.started_at_ms LIMIT 1)";

/// All meetings, newest first.
pub fn meetings(conn: &Connection) -> Result<Vec<Meeting>> {
    let mut q = conn.prepare(&format!(
        "SELECT {MEETING_COLUMNS}, id, {TITLE}, {PLANNED}, {FOLDER}, tags, event_id, series, attendees, event_by_user,
             CASE WHEN {FOLDER} IS NULL AND NOT folder_by_user THEN
                 (SELECT coalesce(f.name, s.name) FROM suggestions s
                  LEFT JOIN folders f ON f.id = s.folder_id OR f.name = s.name
                  WHERE s.meeting_id = meetings.id AND NOT s.dismissed LIMIT 1) END, started_at_ms,
             (SELECT count(*) FROM actions WHERE meeting_id = meetings.id AND status = 'open' AND {}),
             id IN (SELECT id FROM no_ai), from_notes, CASE WHEN from_notes THEN {RECORDING} END
         FROM meetings ORDER BY started_at_ms DESC, id",
        holds()
    ))?;
    let rows = q.query_map([], meeting)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The transcript with the user's names for the speakers and corrected spellings.
pub fn transcript(conn: &Connection, id: &str) -> Result<Transcript> {
    // Version and lines from the same state, even if the import comes in between.
    transcript_in(&conn.unchecked_transaction()?, id)
}

pub fn transcript_in(conn: &Transaction, id: &str) -> Result<Transcript> {
    let version = conn.query_row("SELECT transcript_version FROM meetings WHERE id = ?1", [id], |r| r.get(0))?;
    Ok(Transcript { version, lines: lines(conn, id, None)?, removed: removed(conn, id)?, has_sound: false })
}

/// One line as in `transcript`.
pub fn line(conn: &Connection, id: &str, seq: i64) -> Result<Option<Segment>> {
    Ok(lines(conn, id, Some(seq))?.pop())
}

fn lines(conn: &Connection, id: &str, only: Option<i64>) -> Result<Vec<Segment>> {
    let mut q = conn.prepare_cached(&format!(
        "WITH g AS (SELECT * FROM {SPOKEN} WHERE meeting_id = ?1 AND (?2 IS NULL OR seq = ?2))
         SELECT g.seq, g.key, coalesce(n.name, g.meet, p.name), g.start_ms, g.text FROM g
         LEFT JOIN speakers p ON p.meeting_id = ?1 AND p.key = g.key
         LEFT JOIN speaker_names n ON n.meeting_id = ?1 AND n.key = g.key
         ORDER BY g.seq"
    ))?;
    let rows = q.query_map(params![id, only], |r| {
        let (key, name): (String, Option<String>) = (r.get(1)?, r.get(2)?);
        let speaker = name.unwrap_or_else(|| if key == ME { "Me" } else { "Others" }.into());
        Ok(Segment { seq: r.get(0)?, key, speaker, start_ms: r.get(3)?, text: r.get(4)? })
    })?;
    let mut lines: Vec<Segment> = rows.collect::<rusqlite::Result<_>>()?;
    let corrections = spelling::corrections(conn, id)?;
    if !corrections.is_empty() {
        lines.iter_mut().for_each(|l| l.text = spelling::corrected(&l.text, &corrections));
    }
    Ok(lines)
}

/// Sets the name of a speaker for this meeting; empty restores the one from Hex.
// ponytail: tied to the key from Hex. If Hex separates the voices anew, the name may end up with someone else.
pub fn rename_speaker(conn: &Connection, id: &str, key: &str, name: &str) -> Result<()> {
    if name.trim().is_empty() {
        conn.execute("DELETE FROM speaker_names WHERE meeting_id = ?1 AND key = ?2", [id, key])?;
    } else {
        conn.execute("INSERT OR REPLACE INTO speaker_names VALUES (?1, ?2, ?3)", [id, key, name.trim()])?;
    }
    Ok(())
}

/// Sets the user's own title; empty restores the automatic one. Also works while the meeting is still recorded.
pub fn rename_meeting(conn: &mut Connection, id: &str, title: &str) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if tx.execute("UPDATE meetings SET user_title = nullif(?2, '') WHERE id = ?1", [id, title.trim()])? > 0 {
        index_title(&tx, id)?;
    } else {
        tx.execute(
            "INSERT INTO notes (id, title) VALUES (?1, nullif(?2, ''))
             ON CONFLICT (id) DO UPDATE SET title = excluded.title",
            [id, title.trim()],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub html: Option<String>,
    /// Contains text of the user; the AI then only replaces it on request.
    pub edited: bool,
    /// There is another version to bring back.
    pub has_previous: bool,
    /// How often another version was brought to the front since the newest one was there. That is all versions
    /// but one once the newest is next. -1: the newest has never been there.
    turned: i64,
    others: i64,
    pub error: Option<String>,
    /// The transcript has enough in it for a summary, or there are notes instead of one.
    pub worthwhile: bool,
    /// The AI will still get to it by itself.
    pub pending: bool,
    /// What the user wished for this version.
    pub wish: Option<String>,
    /// What the AI could not do of it.
    pub refused: Option<String>,
    /// Because of the wish, it is in another language than the meeting.
    pub translated: bool,
}

impl Summary {
    /// Pending, and nothing speaks against the AI getting to it soon.
    pub fn up_next(&self) -> bool {
        self.pending && self.error.is_none()
    }

    pub fn is_older(&self) -> bool {
        self.has_previous && self.turned > 0
    }

    /// What the button for the other versions brings.
    pub fn other_label(&self) -> &'static str {
        match self.turned {
            ..0 => "Show new version",
            n if n > 0 && n >= self.others => "Show current version",
            _ => "Show previous version",
        }
    }
}

/// Setting in which `turned` is kept for a summary.
pub fn turned_key(id: &str) -> String {
    format!("version-turned/{id}")
}

/// Below this (about 20 seconds of talking) there is nothing to summarize.
const MIN_CHARS: i64 = 250;
/// So often Meety asks by itself about the same transcript, whether the app quit meanwhile or Claude gave no answer.
const MAX_ATTEMPTS: i64 = 3;

fn worthwhile() -> String {
    format!(
        "((SELECT total(length(text)) FROM segments WHERE meeting_id = m.id) >= {MIN_CHARS}
          OR m.from_notes AND EXISTS (SELECT 1 FROM notes n WHERE n.id = m.id AND n.html <> ''))"
    )
}

/// One answer per transcript version, see `fail_summary` for attempts without one. The length of the transcript
/// comes last, as it takes the longest and this is asked for all meetings every few seconds.
fn pending() -> String {
    format!("iif({}, 0, {})", first::held(), unanswered())
}

/// The same without regard to what the user said about the first ones.
pub fn unanswered() -> String {
    format!(
        "iif(m.id NOT IN (SELECT id FROM no_ai) AND coalesce(s.edited, 0) = 0 AND (s.tried_version IS NULL OR s.tried_version < m.transcript_version
             OR (s.attempts > 0 OR s.error IS NOT NULL) AND s.attempts < {MAX_ATTEMPTS}), {}, 0)",
        worthwhile()
    )
}

pub fn summary(conn: &Connection, id: &str) -> Result<Summary> {
    let sql = format!(
        "SELECT s.html, coalesce(s.edited, 0), EXISTS (SELECT 1 FROM versions v WHERE v.meeting_id = m.id),
             s.error, {}, {}, (SELECT count(*) FROM versions v WHERE v.meeting_id = m.id),
             coalesce((SELECT CAST(value AS INTEGER) FROM settings WHERE key = ?2), 0), s.wish
         FROM meetings m LEFT JOIN summaries s ON s.meeting_id = m.id WHERE m.id = ?1",
        worthwhile(),
        pending()
    );
    let mut found = conn.query_row(&sql, [id, &turned_key(id)], |r| {
        let (wish, refused) = r.get::<_, Option<String>>(8)?.map(split_wish).unzip();
        Ok(Summary {
            wish,
            refused: refused.flatten(),
            translated: false,
            others: r.get(6)?,
            turned: r.get(7)?,
            html: r.get(0)?,
            edited: r.get(1)?,
            has_previous: r.get(2)?,
            error: r.get(3)?,
            worthwhile: r.get(4)?,
            pending: r.get(5)?,
        })
    })?;
    if let (Some(_), Some(html)) = (&found.wish, &found.html) {
        let mut q = conn.prepare_cached("SELECT text FROM segments WHERE meeting_id = ?1 ORDER BY seq")?;
        let said = q.query_map([id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let spoken = language::of(said.iter().map(String::as_str));
        let written = language::of(summary::plain(html).lines());
        found.translated = spoken.zip(written).is_some_and(|(spoken, written)| spoken != written);
    }
    Ok(found)
}

/// As kept with a version: the wish, and in a second line what the AI could not do of it.
fn split_wish(kept: String) -> (String, Option<String>) {
    match kept.split_once('\n') {
        Some((wish, refused)) => (wish.into(), Some(refused.into())),
        None => (kept, None),
    }
}

/// The wish for the next run: what the user asked for if that is still to come, else that of the version on the page.
pub fn asked(conn: &Connection, id: &str) -> Result<Option<String>> {
    let sql = "SELECT coalesce(asked, wish) FROM summaries WHERE meeting_id = ?1";
    let kept: Option<String> = conn.query_row(sql, [id], |r| r.get(0)).optional()?.flatten();
    Ok(kept.map(|kept| split_wish(kept).0).filter(|wish| !wish.is_empty()))
}

/// The user stopped the run: from now on, the wish of the version on the page holds again, if it has one.
fn unask(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("UPDATE summaries SET asked = NULL WHERE meeting_id = ?1", [id])?;
    Ok(())
}

/// The user asks for a new version, with a wish or without one.
pub fn ask(conn: &Connection, id: &str, wish: &str) -> Result<()> {
    let wish: String = wish.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_WISH).collect();
    conn.execute("UPDATE summaries SET asked = ?2 WHERE meeting_id = ?1", [id, &wish])?;
    Ok(())
}

const MAX_WISH: usize = 500;

/// The meetings the AI still has to summarize, newest first, and whether it has failed at them before.
pub fn all_pending(conn: &Connection) -> Result<Vec<(String, bool)>> {
    let mut q = conn.prepare(&format!(
        "SELECT m.id, s.error IS NOT NULL FROM meetings m LEFT JOIN summaries s ON s.meeting_id = m.id
         WHERE {} ORDER BY m.started_at_ms DESC, m.id",
        pending()
    ))?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The newest one the AI has not failed at.
pub fn next_pending(conn: &Connection) -> Result<Option<String>> {
    Ok(all_pending(conn)?.into_iter().find(|(_, failed)| !failed).map(|(id, _)| id))
}

/// Records an attempt before it starts, so that even a crash costs at most `MAX_ATTEMPTS` calls.
pub fn begin_summary(conn: &Connection, id: &str, version: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO summaries (meeting_id, tried_version, attempts) VALUES (?1, ?2, 1)
         ON CONFLICT (meeting_id) DO UPDATE SET error = NULL, touched = 0, tried_version = ?2,
             attempts = CASE WHEN tried_version IS ?2 AND attempts < ?3 THEN attempts + 1 ELSE 1 END",
        params![id, version, MAX_ATTEMPTS],
    )?;
    Ok(())
}

/// AI was turned off before there was an answer. Once it is on again, a meeting without a summary gets one.
pub fn drop_summary(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        "UPDATE summaries SET attempts = 0, error = NULL, tried_version = CASE WHEN html <> '' THEN tried_version END
         WHERE meeting_id = ?1",
        [id],
    )?;
    unask(conn, id)
}

/// After an error about the text or a cancellation, that is it until the user starts another attempt. Without
/// network or account the attempt does not count, and any other error leaves those of `MAX_ATTEMPTS` still to come.
/// Unless it was cancelled, the wish stays for the next attempt.
pub fn fail_summary(conn: &Connection, id: &str, error: &str) -> Result<()> {
    let is_final = error == ai::CANCELLED || ai::is_about_the_text(error);
    conn.execute(
        "UPDATE summaries SET error = ?2, attempts = CASE WHEN ?3 THEN ?4 ELSE attempts - ?5 END WHERE meeting_id = ?1",
        params![id, error, is_final, MAX_ATTEMPTS, ai::is_outage(error)],
    )?;
    if error == ai::CANCELLED { unask(conn, id) } else { Ok(()) }
}

/// Stores a finished AI version. It takes the front, unless the user is writing (`keep_current`) or has changed the
/// text since the AI began. The version behind stays available: text of the user always, that of the AI until the
/// next one. `true`: the new version is the one behind.
pub fn finish_summary(
    conn: &mut Connection,
    id: &str,
    html: &str,
    title: Option<&str>,
    keywords: &str,
    keep_current: bool,
    wish: Option<&str>,
) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    type Current = (Option<String>, bool, bool, bool, Option<String>);
    let (current, edited, touched, stale, before): Current =
        tx.query_row("SELECT html, edited, touched, stale, wish FROM summaries WHERE meeting_id = ?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
    let keep = keep_current || touched;
    tx.execute("DELETE FROM versions WHERE meeting_id = ?1 AND NOT by_user", [id])?;
    if keep {
        add_version(&tx, id, html, (false, false), wish, Next::First)?;
    } else {
        let current = current.unwrap_or_default();
        let html = summary::carry_ticks(&current, html.to_owned());
        add_version(&tx, id, &current, (edited, stale), before.as_deref(), Next::First)?;
        let sql = "UPDATE summaries SET html = ?2, edited = 0, stale = 0, wish = ?3 WHERE meeting_id = ?1";
        tx.execute(sql, params![id, html, wish])?;
    }
    // Done, unless the user asked for something else since.
    let done = wish.and_then(|w| w.lines().next()).unwrap_or_default();
    tx.execute("UPDATE summaries SET asked = nullif(asked, ?2) WHERE meeting_id = ?1", [id, done])?;
    tx.execute("UPDATE summaries SET keywords = ?2, attempts = 0, error = NULL WHERE meeting_id = ?1", [id, keywords])?;
    // Without a new title the old one stays, unless a passage was removed since.
    let sql = "UPDATE meetings SET ai_title = coalesce(nullif(?2, ''), iif(?3, NULL, ai_title)) WHERE id = ?1";
    tx.execute(sql, params![id, title, stale])?;
    index_title(&tx, id)?;
    index_text(&tx, id, "keywords", keywords.into())?;
    index_summary(&tx, id)?;
    trash::replaced(&tx, id)?;
    set_setting(&tx, &turned_key(id), keep.then_some("-1"))?;
    tx.commit()?;
    Ok(keep)
}

/// When a version behind the current one is shown.
pub enum Next {
    First,
    Last,
}

pub fn add_version(
    tx: &Transaction,
    meeting: &str,
    html: &str,
    (by_user, stale): (bool, bool),
    wish: Option<&str>,
    next: Next,
) -> Result<()> {
    if summary::plain(html).trim().is_empty() {
        return Ok(());
    }
    let id = match next {
        Next::First => "min(id) - 1",
        Next::Last => "max(id) + 1",
    };
    // Those in the trash may come back and need their ids.
    tx.execute(
        &format!(
            "INSERT INTO versions (id, meeting_id, html, by_user, stale, wish)
             SELECT coalesce({id}, 0), ?1, ?2, ?3, ?4, ?5 FROM
                 (SELECT id FROM versions UNION ALL SELECT json_extract(row, '$.id') FROM trash WHERE tbl = 'versions')"
        ),
        params![meeting, html, by_user, stale, wish],
    )?;
    Ok(())
}

/// Ticks a task in the summary as it is now, or takes the tick off. The AI may still replace the summary, and an
/// answer it is writing takes the tick over.
pub fn tick(conn: &mut Connection, id: &str, key: summary::TaskKey, done: bool) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sql = "SELECT coalesce(html, '') FROM summaries WHERE meeting_id = ?1";
    let html: Option<String> = tx.query_row(sql, [id], |r| r.get(0)).optional()?;
    let html = html.and_then(|html| summary::tick_html(&html, key, done));
    let html = html.ok_or("This to-do has changed in the meantime.")?;
    tx.execute("UPDATE summaries SET html = ?2 WHERE meeting_id = ?1", [id, &html])?;
    Ok(tx.commit()?)
}

/// Saves the text edited by the user.
pub fn save_summary(conn: &mut Connection, id: &str, html: &str) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sql = "SELECT coalesce(html, '') FROM summaries WHERE meeting_id = ?1";
    let old: Option<String> = tx.query_row(sql, [id], |r| r.get(0)).optional()?;
    let text = old.is_none_or(|old| !summary::only_ticks_differ(&old, html));
    tx.execute(
        "INSERT INTO summaries (meeting_id, html, edited, touched) VALUES (?1, ?2, 1, 1)
         ON CONFLICT (meeting_id) DO UPDATE SET html = ?2, edited = edited OR ?3, touched = touched OR ?3",
        params![id, html, text],
    )?;
    index_summary(&tx, id)?;
    trash::replaced(&tx, id)?;
    tx.commit()?;
    Ok(())
}

/// Shows the next version; called as often as there are versions, the first one is back.
pub fn swap_summary(conn: &mut Connection, id: &str) -> Result<()> {
    let Summary { turned, others, .. } = summary(conn, id)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let next = tx
        .query_row(
            "SELECT id, html, by_user, stale, wish FROM versions WHERE meeting_id = ?1 ORDER BY id LIMIT 1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    type Version = (i64, String, bool, bool, Option<String>);
    let Some((version, html, by_user, old, wish)): Option<Version> = next else { return Ok(()) };
    let sql = "SELECT html, edited, stale, wish FROM summaries WHERE meeting_id = ?1";
    let (current, edited, stale, before): (Option<String>, bool, bool, Option<String>) =
        tx.query_row(sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    let current = current.unwrap_or_default();
    let html = summary::carry_ticks(&current, html);
    add_version(&tx, id, &current, (edited, stale), before.as_deref(), Next::Last)?;
    tx.execute("DELETE FROM versions WHERE id = ?1", [version])?;
    tx.execute(
        "UPDATE summaries SET html = ?2, edited = ?3, stale = ?4, touched = 1, wish = ?5 WHERE meeting_id = ?1",
        params![id, html, by_user, old, wish],
    )?;
    let turned = if (0..others).contains(&turned) { Some((turned + 1).to_string()) } else { None };
    set_setting(&tx, &turned_key(id), turned.as_deref())?;
    index_summary(&tx, id)?;
    tx.commit()?;
    Ok(())
}

/// Back to the newest version from an earlier one.
pub fn show_current(conn: &mut Connection, id: &str) -> Result<()> {
    while summary(conn, id)?.is_older() {
        swap_summary(conn, id)?;
    }
    Ok(())
}

pub fn index_summary(tx: &Transaction, id: &str) -> Result<()> {
    let html: Option<String> = tx.query_row("SELECT html FROM summaries WHERE meeting_id = ?1", [id], |r| r.get(0))?;
    index_text(tx, id, "summary", summary::plain(&html.unwrap_or_default()))
}

/// Decomposed umlauts (`u` + U+0308) from copied text should not split the word.
pub fn is_combining(c: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&c)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Meetings whose index has the words in one line.
    pub fn hits(conn: &Connection, text: &str) -> usize {
        let sql = "SELECT count(DISTINCT meeting_id) FROM search WHERE search MATCH ?1";
        let query: Vec<_> = text.split(' ').map(|w| format!("\"{w}\"")).collect();
        conn.query_row(sql, [query.join(" ")], |r| r.get(0)).unwrap()
    }

    #[test]
    fn day_labels() {
        let label = |d, w| day_label(d, w, "2026-12-22", "2026-12-21");
        assert_eq!(label("2026-12-22", 2), "Today");
        assert_eq!(label("2026-12-21", 1), "Yesterday");
        assert_eq!(label("2026-03-05", 4), "Thursday, March 5");
        assert_eq!(label("2025-12-31", 3), "Wednesday, December 31, 2025");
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
    fn migrating_makes_a_backup_first_or_does_not_happen() {
        let dir = crate::hex::tests::temp_dir("backup");
        let backups = dir.join("backups");
        let files = || {
            let mut all: Vec<String> =
                std::fs::read_dir(&backups).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            all.sort();
            all
        };
        drop(open(&dir).unwrap());
        assert!(!backups.exists(), "nothing to back up in a new database");

        std::fs::remove_file(dir.join("meety.db")).unwrap();
        let old = Connection::open(dir.join("meety.db")).unwrap();
        old.execute_batch(MIGRATIONS[0]).unwrap();
        old.execute_batch(
            "INSERT INTO meetings (id, title, started_at_ms, source_stamp) VALUES ('m1', 'x', 1, 'x');
             PRAGMA user_version = 1;",
        )
        .unwrap();
        drop(old);

        // A damaged one says where the copies are, if there are any.
        let good = std::fs::read(dir.join("meety.db")).unwrap();
        std::fs::write(dir.join("meety.db"), "no database, but long enough to be looked at".repeat(200)).unwrap();
        let error = || open(&dir).unwrap_err().to_string();
        assert!(!error().contains("backups"));
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(backups.join("meety-20200101-000000-v1.db"), "").unwrap();
        assert!(error().contains(backups.to_str().unwrap()));
        std::fs::remove_dir_all(&backups).unwrap();
        std::fs::write(dir.join("meety.db"), good).unwrap();

        // No backup, no migration.
        std::fs::write(&backups, "in the way").unwrap();
        assert!(open(&dir).unwrap_err().to_string().contains("Nothing was changed"));
        let version = |path: &Path| -> usize {
            Connection::open(path).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap()
        };
        assert_eq!(version(&dir.join("meety.db")), 1);
        std::fs::remove_file(&backups).unwrap();
        // Half a copy does not stay.
        let good = std::fs::read(dir.join("meety.db")).unwrap();
        let mut broken = good.clone();
        let half = broken.len() / 2;
        broken[half..].fill(0xff);
        std::fs::write(dir.join("meety.db"), broken).unwrap();
        assert!(open(&dir).is_err());
        assert_eq!(files(), [] as [&str; 0]);
        std::fs::write(dir.join("meety.db"), good).unwrap();
        std::fs::remove_dir(&backups).unwrap();

        std::fs::create_dir(&backups).unwrap();
        let foreign = ["meety-20200101-000000-v1 copy.db", "meety-mine.db", "notes.txt"];
        let own = ["meety-20200101-000000-v1.db", "meety-20210101-000000-v2.db", "meety-20220101-000000-v3.db"];
        foreign.iter().chain(&own).for_each(|f| std::fs::write(backups.join(f), "").unwrap());
        drop(open(&dir).unwrap());
        let now = files();
        assert!(foreign.iter().chain(&own[1..]).all(|f| now.contains(&f.to_string())), "{now:?}");
        assert!(now.len() == 6 && !now.contains(&own[0].to_string()), "{now:?}");
        let new = backups.join(now.iter().find(|f| f.ends_with("-v1.db")).unwrap());
        assert_eq!(version(&new), 1);
        let count: i64 =
            Connection::open(&new).unwrap().query_row("SELECT count(*) FROM meetings", [], |r| r.get(0)).unwrap();
        assert_eq!((count, version(&dir.join("meety.db"))), (1, MIGRATIONS.len()));
        drop(open(&dir).unwrap());
        assert_eq!(files().len(), 6, "nothing to migrate, no further copy");
    }

    /// A database as an older version left it.
    pub fn at_version(name: &str, version: usize, content: &str) -> std::path::PathBuf {
        let dir = crate::hex::tests::temp_dir(name);
        let old = Connection::open(dir.join("meety.db")).unwrap();
        MIGRATIONS[..version].iter().for_each(|m| old.execute_batch(m).unwrap());
        old.execute_batch(content).unwrap();
        old.pragma_update(None, "user_version", version).unwrap();
        dir
    }

    #[test]
    fn what_was_without_ai_stays_so() {
        let dir = at_version(
            "no-ai-table",
            24,
            "INSERT INTO folders (id, name, no_ai) VALUES (1, 'A', 1);
             INSERT INTO meetings (id, title, started_at_ms, source_stamp, folder_id, folder_by_user, no_ai)
                 VALUES ('m1', 'x', 1, 'x', 1, 1, 2), ('m2', 'x', 1, 'x', NULL, 0, 0);
             INSERT INTO summaries (meeting_id, html, edited) VALUES ('m1', '<p>Mine</p>', 1);
             INSERT INTO notes (id, html, no_ai) VALUES ('m1', '<p>N</p>', 0), ('event-e', '<p>P</p>', 1);
             INSERT INTO trash VALUES (5, 'notes', '{\"id\": \"r1\", \"html\": \"\", \"no_ai\": 1}');",
        );
        let conn = open(&dir).unwrap();
        let mut q = conn.prepare("SELECT id || by_folder FROM no_ai ORDER BY id").unwrap();
        let ids: Vec<String> = q.query_map([], |r| r.get(0)).unwrap().map(rusqlite::Result::unwrap).collect();
        assert_eq!(ids, ["event-e0", "m11", "r10"]);
        assert_eq!(summary(&conn, "m1").unwrap().html.as_deref(), Some("<p>Mine</p>"));
        assert_eq!(crate::live::notes(&conn, "event-e").unwrap().unwrap().html, "<p>P</p>");
        crate::gate::set_folder(&conn, 1, false).unwrap();
        assert!(!crate::gate::is_off(&conn, "m1").unwrap());
    }

    #[test]
    fn there_is_room_for_a_name_per_voice() {
        let before = MIGRATIONS.iter().position(|m| m.contains("one_word")).unwrap();
        let dir = at_version(
            "offers-per-voice",
            before,
            "INSERT INTO meetings (id, title, started_at_ms, source_stamp) VALUES ('m1', 'x', 1, 'x');
             INSERT INTO name_offers VALUES ('m1', 'word', 'Maier', 'Mayr', 'dismissed'), ('m1', 'speaker', 's1', 'Anna', 'taken');",
        );
        let conn = open(&dir).unwrap();
        conn.execute_batch(
            "INSERT OR REPLACE INTO name_offers VALUES ('m1', 'word', 'Klara', 'Clara', 'open');
             INSERT OR REPLACE INTO name_offers VALUES ('m1', 'speaker', 's2', 'Ben', 'taken');",
        )
        .unwrap();
        let sql = "SELECT group_concat(heard || ' ' || state, ', ' ORDER BY kind, heard) FROM name_offers";
        let all: String = conn.query_row(sql, [], |r| r.get(0)).unwrap();
        assert_eq!(all, "s1 taken, s2 taken, Klara open", "one word, but each voice");
    }

    #[test]
    fn folders_keep_everything_and_their_ids_are_never_reused() {
        let dir = at_version(
            "ordner-ids",
            7,
            "INSERT INTO folders VALUES (1, 'A'), (4, 'B'), (9, 'Gone');
             INSERT INTO meetings (id, title, started_at_ms, source_stamp, folder_id, folder_by_user, series)
                 VALUES ('m1', 'x', 1, 'x', 1, 1, NULL), ('m2', 'x', 1, 'x', NULL, 0, 's'), ('m3', 'x', 1, 'x', NULL, 0, NULL);
             INSERT INTO series VALUES ('s', 4);
             INSERT INTO suggestions (meeting_id, folder_id, name) VALUES ('m3', 4, NULL);
             INSERT INTO chats (id, scope, folder_id) VALUES (1, 'folder', 4), (2, 'folder', 9);
             INSERT INTO turns (id, chat_id, question) VALUES (1, 1, 'q'), (2, 2, 'q');
             DELETE FROM folders WHERE id = 9;",
        );
        let conn = open(&dir).unwrap();
        let all: Vec<_> = meetings(&conn).unwrap().into_iter().map(|m| (m.id, m.folder, m.suggested)).collect();
        let expected = [("m1", Some(1), None), ("m2", Some(4), None), ("m3", None, Some("B".to_string()))];
        assert_eq!(all, expected.map(|(id, folder, name)| (id.to_string(), folder, name)));
        let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT count(*) FROM turns JOIN chats ON chats.id = chat_id WHERE folder_id IN (4, 9)"), 2);
        let new = crate::filing::create_folder(&conn, "New").unwrap();
        assert!(new > 9, "{new}");
        // The references still work.
        assert_eq!(count("PRAGMA foreign_keys"), 1);
        conn.execute("DELETE FROM folders", []).unwrap();
        assert_eq!(count("SELECT count(folder_id) FROM meetings"), 0);
        assert_eq!(count("SELECT count(*) FROM series"), 0);
        assert_eq!(count("SELECT count(folder_id) FROM suggestions"), 0);
        assert!(crate::filing::create_folder(&conn, "Next").unwrap() > new);
        assert!(conn.execute("INSERT INTO series VALUES ('t', 1)", []).is_err());
    }

    #[test]
    fn chats_survive_the_step_that_frees_them_from_meetings() {
        let dir = at_version(
            "chats-13",
            11,
            "INSERT INTO folders VALUES (1, 'A');
             INSERT INTO meetings (id, title, started_at_ms, source_stamp) VALUES ('m1', 'x', 1, 'x');
             INSERT INTO chats (id, scope, meeting_id, folder_id, deleted)
                 VALUES (1, 'meeting', 'm1', NULL, 0), (2, 'folder', NULL, 1, 1), (7, 'all', NULL, NULL, 0);
             INSERT INTO turns (id, chat_id, question, answer) VALUES (1, 1, 'q1', 'a1'), (2, 2, 'q2', 'a2'), (3, 7, 'q3', 'a3');",
        );
        let conn = open(&dir).unwrap();
        let row = |r: &rusqlite::Row| Ok(format!("{:?}", (0..6).map(|i| r.get_ref(i).unwrap()).collect::<Vec<_>>()));
        let sql = "SELECT chats.id, scope, meeting_id, chats.folder_id, deleted, question || answer
                   FROM chats JOIN turns ON chat_id = chats.id ORDER BY 1";
        let rows: Vec<String> = conn.prepare(sql).unwrap().query_map([], row).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows[1].starts_with("[Integer(2)") && rows[1].contains("Integer(1), Integer(1)"), "{rows:?}");
        // Answers still go with their chat, and a chat can be about a recording without a meeting.
        conn.execute("INSERT INTO chats (scope, meeting_id) VALUES ('meeting', 'live')", []).unwrap();
        conn.execute("DELETE FROM chats WHERE id = 7", []).unwrap();
        assert_eq!(conn.query_row("SELECT count(*) FROM turns", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    }

    #[test]
    fn two_processes_can_start_at_once_after_an_update() {
        for i in 0..20 {
            let dir = at_version(
                "zwei",
                6,
                "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
                 INSERT INTO meetings (id, title, started_at_ms, source_stamp) SELECT 'm' || i, 'x', i, 'x' FROM n;",
            );
            let start = |delay| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_micros(delay));
                    open(&dir).map(|_| ()).map_err(|e| e.to_string())
                })
            };
            for started in [start(0), start(i * 100), start(i * 200)] {
                started.join().unwrap().unwrap();
            }
            let backups: Vec<_> = std::fs::read_dir(dir.join("backups")).unwrap().flatten().collect();
            assert_eq!(backups.len(), 1, "one migration, one backup, no leftovers");
            let copy = Connection::open(backups[0].path()).unwrap();
            assert_eq!(copy.query_row("SELECT count(*) FROM meetings", [], |r| r.get::<_, i64>(0)).unwrap(), 60);
        }
    }

    #[test]
    fn earlier_versions_of_unknown_origin_count_as_the_users() {
        let dir = at_version(
            "herkunft",
            7,
            "INSERT INTO meetings (id, title, started_at_ms, source_stamp) VALUES ('m1', 'x', 1, 'x'), ('m2', 'x', 1, 'x');
             INSERT INTO summaries (meeting_id, html, previous_html) VALUES ('m1', '<p>Now</p>', '<p>Before</p>'), ('m2', 'x', NULL);",
        );
        let mut conn = open(&dir).unwrap();
        assert!(!summary(&conn, "m2").unwrap().has_previous);
        for _ in 0..2 {
            begin_summary(&conn, "m1", 1).unwrap();
            finish_summary(&mut conn, "m1", "<p>AI</p>", None, "", false, None).unwrap();
        }
        let state = |c: &Connection| {
            let s = summary(c, "m1").unwrap();
            (s.html.clone().unwrap(), s.is_older(), s.other_label())
        };
        assert_eq!(state(&conn), ("<p>AI</p>".into(), false, "Show previous version"));
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!((state(&conn).1, state(&conn).2), (true, "Show previous version"));
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(state(&conn), ("<p>Before</p>".into(), true, "Show current version"));
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(state(&conn), ("<p>AI</p>".into(), false, "Show previous version"));
        swap_summary(&mut conn, "m1").unwrap();
        show_current(&mut conn, "m1").unwrap();
        assert_eq!(state(&conn), ("<p>AI</p>".into(), false, "Show previous version"));
        // The user was writing: the new version waits behind.
        finish_summary(&mut conn, "m1", "<p>New</p>", None, "", true, None).unwrap();
        assert_eq!(state(&conn), ("<p>AI</p>".into(), false, "Show new version"));
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(state(&conn), ("<p>New</p>".into(), false, "Show previous version"));
    }

    #[test]
    fn german_defaults_become_english_but_not_the_users_names() {
        let dir = crate::hex::tests::temp_dir("english");
        let old = Connection::open(dir.join("meety.db")).unwrap();
        MIGRATIONS[..4].iter().for_each(|m| old.execute_batch(m).unwrap());
        old.execute_batch(
            "INSERT INTO meetings (id, title, started_at_ms, source_stamp) VALUES ('m1', 'x', 1, 'x');
             INSERT INTO speakers (meeting_id, key, name) VALUES ('m1', 's1', 'Sprecher 1'), ('m1', 's2', 'Sprecherin');
             INSERT INTO speaker_names (meeting_id, key, name) VALUES ('m1', 's1', 'Sprecher 9');
             PRAGMA user_version = 4;",
        )
        .unwrap();
        drop(old);
        let conn = open(&dir).unwrap();
        let names = |table| {
            let sql = format!("SELECT group_concat(name) FROM {table}");
            conn.query_one(&sql, [], |r| r.get::<_, String>(0)).unwrap()
        };
        assert_eq!((names("speakers"), names("speaker_names")), ("Speaker 1,Sprecherin".into(), "Sprecher 9".into()));
    }

    #[test]
    fn titles_from_the_user_beat_the_ai_and_the_ai_beats_hex() {
        let mut conn = setup("title");
        let title = |c: &Connection| meetings(c).unwrap()[0].title.clone();
        let finish = |c: &mut Connection, title: Option<&str>| {
            begin_summary(c, "m1", 1).unwrap();
            finish_summary(c, "m1", "<p>x</p>", title, "", false, None).unwrap();
        };
        finish(&mut conn, Some("Beratung"));
        assert_eq!(title(&conn), "Beratung", "replaces the placeholder");
        assert_eq!(hits(&conn, "Beratung"), 1);
        finish(&mut conn, None);
        assert_eq!(title(&conn), "Beratung", "without a new title the old one stays");
        save(&mut conn, &meeting("m1", 1)).unwrap();
        assert_eq!(title(&conn), "Beratung", "an import does not change that");
        rename_meeting(&mut conn, "m1", " Eigener Titel ").unwrap();
        finish(&mut conn, Some("Anders"));
        save(&mut conn, &meeting("m1", 1)).unwrap();
        assert_eq!(title(&conn), "Eigener Titel");
        assert_eq!(hits(&conn, "Eigener"), 1);
        rename_meeting(&mut conn, "m1", "").unwrap();
        assert_eq!(title(&conn), "Anders");
        // The title of the event steps back behind it but stays visible and searchable.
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
        finish_summary(&mut conn, "m1", "<p>KI eins</p>", None, "Rabatt", false, None).unwrap();
        assert!(!summary(&conn, "m1").unwrap().has_previous);
        assert_eq!(hits(&conn, "Rabatt"), 1, "search terms find the meeting");

        save_summary(&mut conn, "m1", "<p>Meine Fassung</p>").unwrap();
        assert!(summary(&conn, "m1").unwrap().edited);
        assert_eq!(hits(&conn, "Meine Fassung"), 1);
        assert_eq!(hits(&conn, "eins"), 0, "the old text is gone from the index");

        // Regenerated on request: the user's version becomes the other one.
        begin_summary(&conn, "m1", 1).unwrap();
        assert!(!finish_summary(&mut conn, "m1", "<p>KI zwei</p>", None, "", false, None).unwrap());
        assert_eq!(html(&conn), "<p>KI zwei</p>");
        assert!(!summary(&conn, "m1").unwrap().edited);
        // And stays available however often the AI writes again.
        begin_summary(&conn, "m1", 2).unwrap();
        finish_summary(&mut conn, "m1", "<p>KI drei</p>", None, "", false, None).unwrap();
        let mut around = || {
            swap_summary(&mut conn, "m1").unwrap();
            (html(&conn), summary(&conn, "m1").unwrap().edited)
        };
        let all = [("<p>KI zwei</p>", false), ("<p>Meine Fassung</p>", true), ("<p>KI drei</p>", false)];
        for (text, edited) in all.iter().chain(&all[..2]) {
            assert_eq!(around(), (text.to_string(), *edited));
        }
        // Edited in the meantime, whether the interface knows of the run or not: the user's text stays in front.
        for (known, ai) in [(true, "<p>KI vier</p>"), (false, "<p>KI fünf</p>")] {
            begin_summary(&conn, "m1", 2).unwrap();
            if !known {
                save_summary(&mut conn, "m1", "<p>Meine zweite</p>").unwrap();
            }
            assert!(finish_summary(&mut conn, "m1", ai, None, "", known, None).unwrap());
            assert!(html(&conn).contains("Meine"));
        }
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(html(&conn), "<p>KI fünf</p>");
        // A text of the user in front is kept as well, next to an older one.
        swap_summary(&mut conn, "m1").unwrap();
        save_summary(&mut conn, "m1", "<p>Meine dritte</p>").unwrap();
        begin_summary(&conn, "m1", 2).unwrap();
        finish_summary(&mut conn, "m1", "<p>KI sechs</p>", None, "", false, None).unwrap();
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(html(&conn), "<p>Meine dritte</p>");
        swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(html(&conn), "<p>KI sechs</p>");
        // Import and renaming leave everything as it is.
        save(&mut conn, &meeting("m1", 1)).unwrap();
        assert_eq!(html(&conn), "<p>KI sechs</p>");
    }

    #[test]
    fn failures_and_interruptions_never_loop() {
        let mut conn = setup("schleife");
        save(&mut conn, &meeting("m2", 2)).unwrap();
        save(&mut conn, &NewMeeting { segments: vec![], ..meeting("leer", 9) }).unwrap();
        let next = |c: &Connection| next_pending(c).unwrap();
        assert_eq!(next(&conn).as_deref(), Some("m2"), "newest first, empty ones never");
        begin_summary(&conn, "m2", 1).unwrap();
        fail_summary(&conn, "m2", "No connection to Claude.").unwrap();
        let all = |c: &Connection| all_pending(c).unwrap();
        assert_eq!(all(&conn), [("m2".into(), true), ("m1".into(), false)], "not the fault of the meeting");
        assert_eq!(next(&conn).as_deref(), Some("m1"));
        for error in [ai::CANCELLED, "The text is too long for Claude."] {
            begin_summary(&conn, "m2", 1).unwrap();
            fail_summary(&conn, "m2", error).unwrap();
            assert_eq!(all(&conn), [("m1".into(), false)], "no second attempt: {error}");
        }
        for _ in 0..MAX_ATTEMPTS {
            assert_eq!(next(&conn).as_deref(), Some("m1"));
            begin_summary(&conn, "m1", 1).unwrap(); // and the app crashes
        }
        assert_eq!(next(&conn), None);

        // A changed transcript counts anew, but not over an edited version.
        let changed = |id: &str| {
            let mut m = meeting(id, 1);
            m.segments[0].text += "Neu.";
            m
        };
        save(&mut conn, &changed("m1")).unwrap();
        assert_eq!(next(&conn).as_deref(), Some("m1"));
        begin_summary(&conn, "m1", 2).unwrap();
        finish_summary(&mut conn, "m1", "<p>Fertig</p>", None, "", false, None).unwrap();
        assert_eq!(next(&conn), None);
        save_summary(&mut conn, "m2", "<p>Von Hand</p>").unwrap();
        save(&mut conn, &changed("m2")).unwrap();
        assert_eq!(next(&conn), None);
    }
}
