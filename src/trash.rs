//! Deleting meetings, notes and passages of a transcript. What is deleted leaves its tables at once, so nothing in the
//! app, in a chat or on the MCP server can still come across it, and waits as JSON in `trash` until undo is no longer
//! possible. Then it is gone for good. If the app quits before that, the next start finishes it.

use std::path::Path;
use std::process::Command;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::actions;
use crate::db::{self, Result};
use crate::spelling;
use crate::voices;

/// Every table with something about a meeting, and which rows; `?1` is a JSON list of meetings. In the order for
/// bringing them back, because later ones refer to earlier ones. A new table belongs in here, a test reminds of it.
const TABLES: [(&str, &str); 18] = [
    ("meetings", "id IN (SELECT value FROM json_each(?1))"),
    ("speakers", OF_MEETING),
    ("segments", OF_MEETING),
    ("speaker_names", OF_MEETING),
    ("corrections", OF_MEETING),
    ("removed", OF_MEETING),
    ("summaries", OF_MEETING),
    ("versions", OF_MEETING),
    ("suggestions", OF_MEETING),
    ("search", OF_MEETING),
    ("notes", "id IN (SELECT value FROM json_each(?1))"),
    ("chats", OF_MEETING),
    ("turns", "chat_id IN (SELECT id FROM chats WHERE meeting_id IN (SELECT value FROM json_each(?1)))"),
    (
        "briefings",
        "event_id IN (SELECT b.event_id FROM briefings b, json_each(b.meetings) m
             WHERE m.value IN (SELECT value FROM json_each(?1)))",
    ),
    ("action_runs", OF_MEETING),
    ("actions", OF_MEETING),
    ("name_offers", OF_MEETING),
    ("meet_lines", OF_MEETING),
];
const OF_MEETING: &str = "meeting_id IN (SELECT value FROM json_each(?1))";

fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut q = conn.prepare("SELECT name FROM pragma_table_info(?1)")?;
    Ok(q.query_map([table], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// Copies rows to the trash; `?1` in `rows` is `which`.
fn keep(tx: &Transaction, table: &str, rows: &str, which: &str, batch: i64) -> Result<()> {
    let pairs = columns(tx, table)?.iter().map(|c| format!("'{c}', {c}")).collect::<Vec<_>>().join(", ");
    tx.execute(
        &format!("INSERT INTO trash SELECT ?2, '{table}', json_object({pairs}) FROM {table} WHERE {rows}"),
        params![which, batch],
    )?;
    Ok(())
}

/// Copies the rows of a table back from the trash.
fn bring_back(tx: &Transaction, table: &str, batch: i64) -> Result<()> {
    let columns = columns(tx, table)?;
    let values = columns.iter().map(|c| format!("json_extract(row, '$.{c}')")).collect::<Vec<_>>().join(", ");
    tx.execute(
        &format!(
            "INSERT INTO {table} ({}) SELECT {values} FROM trash WHERE batch = ?1 AND tbl = '{table}' ORDER BY rowid",
            columns.join(", ")
        ),
        [batch],
    )?;
    Ok(())
}

/// The import must not bring this meeting back, as long as Hex still has it.
pub fn is_deleted(conn: &Connection, id: &str) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS (SELECT 1 FROM deleted WHERE id = ?1)", [id], |r| r.get(0))?)
}

/// Deletes meetings and notes without one, along with their chats. All or nothing.
pub fn delete(conn: &mut Connection, ids: &[String], batch: i64) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let list = json!(ids).to_string();
    // Only the id stays. Notes whose recording came to nothing do not keep Hex from finishing it after all.
    tx.execute(
        "INSERT OR IGNORE INTO deleted SELECT id FROM meetings WHERE id IN (SELECT value FROM json_each(?1))",
        [&list],
    )?;
    for (table, rows) in TABLES {
        keep(&tx, table, rows, &list, batch)?;
    }
    remove(&tx, &list)?;
    voices::forget(&tx, &list)?;
    tx.commit()?;
    Ok(())
}

fn remove(tx: &Transaction, list: &str) -> Result<()> {
    for (table, rows) in TABLES.iter().rev() {
        tx.execute(&format!("DELETE FROM {table} WHERE {rows}"), [list])?;
    }
    Ok(())
}

/// Keeps all of these meetings as they are now, for `put_back`, and the answers in other chats that name the first.
pub fn keep_state(tx: &Transaction, ids: &[&str], batch: i64) -> Result<()> {
    let list = json!(ids).to_string();
    for (table, rows) in TABLES {
        keep(tx, table, rows, &list, batch)?;
    }
    let elsewhere = "chat_id NOT IN (SELECT id FROM chats WHERE meeting_id IN (SELECT value FROM json_each(?1)))
        AND instr(coalesce(answer, '') || coalesce(versions, '') || coalesce(read, ''), json_extract(?1, '$[0]'))";
    keep(tx, "turns", elsewhere, &list, batch)
}

/// Makes them again what they were then. Whatever has happened to them since is gone.
pub fn put_back(tx: &Transaction, ids: &[&str], batch: i64) -> Result<()> {
    // Rows go and come back, which only has to add up in the end.
    tx.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
    remove(tx, &json!(ids).to_string())?;
    let sql = "DELETE FROM turns WHERE id IN
                   (SELECT json_extract(row, '$.id') FROM trash WHERE batch = ?1 AND tbl = 'turns')";
    tx.execute(sql, [batch])?;
    restore_in(tx, batch)?;
    Ok(())
}

/// Brings everything back as it was. Returns the meetings and notes.
pub fn restore(conn: &mut Connection, batch: i64) -> Result<Vec<String>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = restore_in(&tx, batch)?;
    tx.commit()?;
    Ok(ids)
}

fn restore_in(tx: &Transaction, batch: i64) -> Result<Vec<String>> {
    // A folder may have been deleted meanwhile.
    tx.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
    // The event may have a new briefing by now, from the meetings that were left.
    tx.execute(
        "DELETE FROM briefings WHERE event_id IN
             (SELECT json_extract(row, '$.event_id') FROM trash WHERE batch = ?1 AND tbl = 'briefings')",
        [batch],
    )?;
    // Notes whose recording Hex finished after all may have been written anew. Both stay, and without AI if they were.
    tx.execute(
        "INSERT INTO no_ai SELECT 'draft-' || batch || '-' || t.rowid, by_folder FROM trash t
             JOIN no_ai ON id = json_extract(row, '$.id')
         WHERE batch = ?1 AND tbl = 'notes' AND id IN (SELECT id FROM notes)",
        [batch],
    )?;
    tx.execute(
        "UPDATE trash SET row = json_set(row, '$.id', 'draft-' || batch || '-' || rowid)
         WHERE batch = ?1 AND tbl = 'notes' AND json_extract(row, '$.id') IN (SELECT id FROM notes)",
        [batch],
    )?;
    for (table, _) in TABLES {
        bring_back(tx, table, batch)?;
    }
    for table in ["meetings", "suggestions", "notes"] {
        let sql = "folder_id = NULL WHERE folder_id NOT IN (SELECT id FROM folders)";
        tx.execute(&format!("UPDATE {table} SET {sql}"), [])?;
    }
    let ids: Vec<String> = tx
        .prepare(
            "SELECT DISTINCT json_extract(row, '$.id') FROM trash WHERE batch = ?1 AND tbl IN ('meetings', 'notes')",
        )?
        .query_map([batch], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tx.execute("DELETE FROM deleted WHERE id IN (SELECT value FROM json_each(?1))", [json!(ids).to_string()])?;
    tx.execute("DELETE FROM trash WHERE batch = ?1", [batch])?;
    // Folders may have been renamed meanwhile.
    db::index_filing(tx)?;
    Ok(ids)
}

const BRIEFINGS_GO: &str = "DELETE FROM briefings WHERE EXISTS (SELECT 1 FROM json_each(meetings) WHERE value = ?1)";

/// Removes lines from the transcript the user sees as `version`. Only their times stay, so that the import leaves
/// them out from now on, and the other lines keep their numbers. For good with `purge`, like everything else.
pub fn remove_lines(conn: &mut Connection, id: &str, version: i64, seqs: &[i64], batch: i64) -> Result<()> {
    const LINES: &str = "meeting_id = json_extract(?1, '$.id') AND seq IN (SELECT value FROM json_each(?1, '$.seqs'))";
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if db::transcript_in(&tx, id)?.version != version {
        return Err("The transcript has been recreated meanwhile. Please select the passage again.".into());
    }
    let which = json!({ "id": id, "seqs": seqs }).to_string();
    keep(&tx, "segments", LINES, &which, batch)?;
    let stale = leftovers(&tx, id)?.is_some();
    tx.execute(
        "INSERT INTO trash VALUES (?1, 'passage', json_object('id', ?2, 'version', ?3, 'stale', ?4))",
        params![batch, id, version, stale],
    )?;
    tx.execute("UPDATE summaries SET stale = 1 WHERE meeting_id = ?1 AND html <> ''", [id])?;
    tx.execute("UPDATE versions SET stale = 1 WHERE meeting_id = ?1", [id])?;
    // They are written again, without the passage.
    tx.execute(BRIEFINGS_GO, [id])?;
    let sql = format!(
        "INSERT OR IGNORE INTO removed SELECT meeting_id, source, start_ms, end_ms FROM segments WHERE {LINES}"
    );
    tx.execute(&sql, [&which])?;
    tx.execute(&format!("DELETE FROM segments WHERE {LINES}"), [&which])?;
    db::index_transcript(&tx, id)?;
    tx.commit()?;
    Ok(())
}

/// Brings removed lines back. Returns the meeting, `None` if there is nothing left to bring back.
pub fn restore_lines(conn: &mut Connection, batch: i64) -> Result<Option<String>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sql = "SELECT json_extract(row, '$.id'), json_extract(row, '$.version'), json_extract(row, '$.stale')
               FROM trash WHERE batch = ?1 AND tbl = 'passage'";
    let passage = tx.query_row(sql, [batch], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    let Some((id, version, stale)): Option<(String, i64, bool)> = passage else { return Ok(None) };
    tx.execute(
        "DELETE FROM removed WHERE meeting_id = ?2 AND (source, start_ms, end_ms) IN
             (SELECT json_extract(row, '$.source'), json_extract(row, '$.start_ms'), json_extract(row, '$.end_ms')
              FROM trash WHERE batch = ?1 AND tbl = 'segments')",
        params![batch, id],
    )?;
    if db::transcript_in(&tx, &id)?.version == version {
        bring_back(&tx, "segments", batch)?;
        db::index_transcript(&tx, &id)?;
    } else {
        // Hex has written the transcript anew within these seconds, so the old lines no longer fit in. The next
        // import reads it again, now with the passage.
        tx.execute("UPDATE meetings SET source_stamp = '' WHERE id = ?1", [&id])?;
    }
    if !stale {
        keep_leftovers(&tx, &id)?;
    }
    tx.execute("DELETE FROM trash WHERE batch = ?1", [batch])?;
    tx.commit()?;
    Ok(Some(id))
}

/// Where a removed passage may still be. Nothing of it is changed without asking.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Leftovers {
    /// The summary with its title and search keywords is from before. `Some(true)`: it has text of the user.
    pub summary: Option<bool>,
    /// Earlier versions of the summary from before, by the AI and with text of the user.
    pub versions: usize,
    pub own_versions: usize,
    /// Suggestions from before that the user has changed.
    pub own_steps: usize,
    pub notes: bool,
    /// Chats about the meeting, and others with an answer that names it.
    pub chats: usize,
}

/// `None`: nothing was removed from this meeting, or the summary, its versions and the suggestions are settled.
pub fn leftovers(conn: &Connection, id: &str) -> Result<Option<Leftovers>> {
    let sql = format!(
        "SELECT (SELECT edited FROM summaries WHERE meeting_id = ?1 AND stale),
                   (SELECT count(*) FROM versions WHERE meeting_id = ?1 AND stale AND NOT by_user),
                   (SELECT count(*) FROM versions WHERE meeting_id = ?1 AND stale AND by_user),
                   EXISTS (SELECT 1 FROM notes WHERE id = ?1 AND html <> ''),
                   (SELECT count(*) FROM chats c WHERE NOT deleted AND EXISTS (SELECT 1 FROM turns WHERE chat_id = c.id
                        AND (c.meeting_id IS ?1 OR instr(answer, ?1)))),
                   (SELECT count(*) FROM actions WHERE {})",
        old_steps()
    );
    let found = conn.query_row(&sql, [id], |r| {
        let (summary, versions, own_versions) = (r.get(0)?, r.get(1)?, r.get(2)?);
        Ok(Leftovers { summary, versions, own_versions, notes: r.get(3)?, chats: r.get(4)?, own_steps: r.get(5)? })
    })?;
    Ok(Some(found).filter(|l| l.summary.is_some() || l.versions + l.own_versions + l.own_steps > 0))
}

/// SQL: what the user has changed in the suggestions of meeting `?1` and is from before a passage was removed.
fn old_steps() -> String {
    format!("meeting_id = ?1 AND {} AND NOT {}", db::WORKED_ON, db::untouched())
}

/// Whatever is from before a passage was removed stays as it is.
pub fn keep_leftovers(conn: &Connection, id: &str) -> Result<()> {
    conn.execute("UPDATE summaries SET stale = 0 WHERE meeting_id = ?1", [id])?;
    conn.execute("UPDATE versions SET stale = 0 WHERE meeting_id = ?1", [id])?;
    // Without the lines, as some are gone, and without the words of the AI, which would be sent to it again.
    let sql = format!(
        "UPDATE actions SET state = {}, sources = '[]', content = {} WHERE {}",
        db::TRANSCRIPT_STATE,
        actions::wordless("content"),
        old_steps()
    );
    conn.execute(&sql, [id])?;
    Ok(())
}

/// Removes the versions of the summary from before a passage was removed, for good; those with text of the user, and
/// suggestions they changed, only with `own`. The current one has to be new by then, or it goes as well (`current`),
/// with title and search keywords. `false`: it is not new, so nothing was changed.
pub fn clean(conn: &mut Connection, id: &str, own: bool, current: bool) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sql = "SELECT EXISTS (SELECT 1 FROM summaries WHERE meeting_id = ?1 AND stale)";
    let old: bool = tx.query_row(sql, [id], |r| r.get(0))?;
    if old && !current {
        return Ok(false);
    }
    tx.execute("DELETE FROM versions WHERE meeting_id = ?1 AND stale AND (?2 OR NOT by_user)", params![id, own])?;
    if own {
        tx.execute(&format!("DELETE FROM actions WHERE {}", old_steps()), [id])?;
    }
    // A wish can name what is to go, and it would be sent again with the version it belongs to.
    tx.execute("UPDATE versions SET wish = NULL WHERE meeting_id = ?1 AND stale", [id])?;
    if old {
        let sql = "UPDATE summaries SET html = CASE WHEN edited AND NOT ?2 THEN html END, edited = edited AND NOT ?2,
                       keywords = '', wish = NULL, asked = NULL WHERE meeting_id = ?1";
        tx.execute(sql, params![id, own])?;
        tx.execute("UPDATE meetings SET ai_title = NULL WHERE id = ?1", [id])?;
        db::index_title(&tx, id)?;
        db::index_summary(&tx, id)?;
        db::index_text(&tx, id, "keywords", String::new())?;
    }
    tx.execute(BRIEFINGS_GO, [id])?;
    // The name of a folder may be from the old summary, and the series has it as well. Asked for again, unless the user
    // did not want any.
    let series = "meeting_id IN (SELECT o.id FROM meetings m JOIN meetings o ON o.id = m.id OR o.series = m.series
                                 WHERE m.id = ?1)";
    let sql = "UPDATE suggestions SET name = NULL WHERE name = (SELECT name FROM suggestions WHERE meeting_id = ?1)";
    tx.execute(&format!("{sql} AND {series}"), [id])?;
    let sql = "DELETE FROM suggestions WHERE name IS NULL AND folder_id IS NULL AND NOT dismissed";
    tx.execute(&format!("{sql} AND {series}"), [id])?;
    // What is left now was kept on purpose.
    keep_leftovers(&tx, id)?;
    untidy(&tx)?;
    tx.commit()?;
    Ok(true)
}

/// Setting: `TIDY` once nothing that is gone can be read from the file anymore. Anything else is a random mark, so that
/// `tidy` does not miss what went while it was at work.
const FILE: &str = "file";
const TIDY: &str = "tidy";

/// To be called in the transaction that lets text go for good; `tidy` follows in the `Store`, if need be after the
/// next start.
pub fn untidy(conn: &Connection) -> Result<()> {
    conn.execute("INSERT OR REPLACE INTO settings VALUES (?1, hex(randomblob(8)))", [FILE])?;
    Ok(())
}

/// The same for a text that replaces another one: it only matters if the old one may have a removed passage.
pub fn replaced(conn: &Connection, id: &str) -> Result<()> {
    let removed = "SELECT EXISTS (SELECT 1 FROM removed WHERE meeting_id = ?1)";
    if conn.query_row(removed, [id], |r| r.get(0))? { untidy(conn) } else { Ok(()) }
}

/// For what else is written meanwhile, in bytes.
const RESERVE: u64 = 20_000_000;

/// On the volume with this file, in bytes. Asks `df`, as the standard library does not know and it takes `unsafe` to
/// ask the system.
fn free_space(path: &Path) -> Option<u64> {
    let df = Command::new("/bin/df").args(["-P", "-k"]).arg(path).output().ok()?;
    let text = String::from_utf8_lossy(&df.stdout);
    // The number before the percentage; names of volumes around it can have spaces.
    let words: Vec<_> = text.lines().nth(1)?.split_whitespace().collect();
    let capacity = words.iter().position(|w| w.strip_suffix('%').is_some_and(|n| n.parse::<u32>().is_ok()))?;
    Some(words.get(capacity.checked_sub(1)?)?.parse::<u64>().ok()? * 1024)
}

/// Erases what is gone from the file and its log. After an error, it is still to do; the `Store` calls this once a
/// minute, on a connection of its own.
// ponytail: writes the whole file anew, which other changes wait for. That is more than their time limit from about
// 1 GB, then less often.
pub fn tidy(conn: &Connection) -> Result<()> {
    let mark = db::setting(conn, FILE)?;
    if mark.as_deref() == Some(TIDY) {
        return Ok(());
    }
    // The file is copied twice: next to it, then into its log. If that runs out of space, the log stays as large as it
    // is, and then not even notes can be saved.
    if let Some(path) = conn.path() {
        let size = std::fs::metadata(path)?.len();
        if free_space(Path::new(path)).is_some_and(|free| free < 2 * size + RESERVE) {
            return Err("There is not enough free disk space.".into());
        }
    }
    // `secure_delete` (see `db::open`) overwrites the rows, `VACUUM` drops what was freed before it was on.
    conn.execute("INSERT INTO search (search) VALUES ('optimize')", [])?;
    conn.execute_batch("VACUUM")?;
    // The log still has the old pages, and the file as well as long as somebody is reading them.
    if conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))? {
        return Err("The database is being read right now.".into());
    }
    let sql = "INSERT OR REPLACE INTO settings
               SELECT ?1, ?2 WHERE (SELECT value FROM settings WHERE key = ?1) IS ?3";
    conn.execute(sql, params![FILE, TIDY, mark])?;
    Ok(())
}

/// Removes corrections of words that were only in a removed passage.
fn unspoken(tx: &Transaction, settled: &str) -> Result<usize> {
    let sql = format!("SELECT DISTINCT meeting_id FROM corrections JOIN removed USING (meeting_id) WHERE {settled}");
    let ids = tx.prepare(&sql)?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
    let mut gone = 0;
    for id in ids {
        let mut q = tx.prepare("SELECT text FROM segments WHERE meeting_id = ?1")?;
        let lines = q.query_map([&id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        for (heard, _) in spelling::corrections(tx, &id)? {
            if !lines.iter().any(|l| spelling::count(l, &heard) > 0) {
                gone += tx.execute("DELETE FROM corrections WHERE meeting_id = ?1 AND heard = ?2", [&id, &heard])?;
            }
        }
    }
    Ok(gone)
}

/// Removes what was deleted for good, `None`: all of it. Only after `tidy` can it not be read from the file either.
/// Answers in other chats stay, and so do older backups.
pub fn purge(conn: &mut Connection, batch: Option<i64>) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let gone = tx.execute("DELETE FROM trash WHERE batch = coalesce(?1, batch)", [batch])?;
    // Suggestions rest on the whole transcript, so they go with every part of it, unless another part may come back.
    let settled = "meeting_id NOT IN (SELECT json_extract(row, '$.id') FROM trash WHERE tbl = 'passage')";
    let differs = format!("NOT {} AND {settled}", db::holds());
    // Of what the user works on only the words of the AI go, nobody sees them anyway.
    let blank = actions::wordless("content");
    let blank = format!(
        "UPDATE actions SET content = {blank} WHERE {} AND NOT {} AND {settled} AND content IS NOT {blank}",
        db::WORKED_ON,
        db::untouched()
    );
    let unsaid = "DELETE FROM name_offers WHERE kind = 'word' AND meeting_id IN (SELECT meeting_id FROM removed)
         AND meeting_id NOT IN (SELECT json_extract(row, '$.id') FROM trash WHERE tbl = 'passage')
         AND NOT EXISTS (SELECT 1 FROM segments s WHERE s.meeting_id = name_offers.meeting_id AND instr(s.text, heard))";
    let unheard = "DELETE FROM meet_lines WHERE EXISTS (SELECT 1 FROM removed r WHERE r.source = 'system'
             AND (r.meeting_id, r.start_ms, r.end_ms) = (meet_lines.meeting_id, meet_lines.start_ms, meet_lines.end_ms))
         AND meeting_id NOT IN (SELECT json_extract(row, '$.id') FROM trash WHERE tbl = 'passage')";
    let stale = tx.execute(&format!("DELETE FROM actions WHERE status = 'open' AND {differs}"), [])?
        + tx.execute(
            &format!("UPDATE actions SET content = NULL, edited = NULL WHERE content IS NOT NULL AND {differs}"),
            [],
        )?
        + tx.execute(&blank, [])?
        + tx.execute(unsaid, [])?
        + tx.execute(unheard, [])?
        + unspoken(&tx, settled)?;
    voices::forget_old(&tx)?;
    if gone + stale > 0 {
        untidy(&tx)?;
    }
    Ok(tx.commit()?)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::db::tests::meeting;
    use crate::{chat, filing, live};

    /// Followed by `tidy`, as in the `Store`.
    fn purge(conn: &mut Connection, batch: Option<i64>) -> Result<()> {
        super::purge(conn, batch)?;
        tidy(conn)
    }

    /// In no other text, so that it can be looked for in the files.
    pub const RARE: &str = "ǂǂǂ Wühlmaus ǂǂǂ";

    /// Every row of every table, except for the order in the index.
    pub fn dump(conn: &Connection) -> Vec<String> {
        let names = "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'search_%' ORDER BY name";
        let mut rows = Vec::new();
        for table in conn.prepare(names).unwrap().query_map([], |r| r.get::<_, String>(0)).unwrap() {
            let table = table.unwrap();
            let pairs: Vec<_> = columns(conn, &table).unwrap().iter().map(|c| format!("quote({c})")).collect();
            let sql = format!("SELECT '{table}: ' || concat_ws(' | ', {}) FROM {table} ORDER BY 1", pairs.join(", "));
            rows.extend(conn.prepare(&sql).unwrap().query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()));
        }
        rows
    }

    /// Two meetings and loose notes with everything there can be; the rare words only with `m1` and the notes.
    fn full(dir: &Path) -> Connection {
        let mut conn = db::open(dir).unwrap();
        for (id, text) in [("m1", RARE), ("m2", "Etwas anderes.")] {
            let mut m = meeting(id, 1_767_260_000_000);
            m.tags = vec!["tag".into()];
            m.speakers = vec![("spk1".into(), "Anna".into())];
            m.segments[0].text = text.into();
            db::save(&mut conn, &m).unwrap();
            let sql = "INSERT INTO chats (id, scope, meeting_id) VALUES (?1, 'meeting', ?2)";
            let chat = if id == "m1" { 1 } else { 2 };
            conn.execute(sql, params![chat, id]).unwrap();
            let sql = "INSERT INTO turns (id, chat_id, question, answer) VALUES (?1, ?1, ?2, ?2)";
            conn.execute(sql, params![chat, text]).unwrap();
            for part in ["eins", "zwei"] {
                db::begin_summary(&conn, id, 1).unwrap();
                db::finish_summary(&mut conn, id, &format!("<p>{part} {text}</p>"), Some("KI"), text, false, None)
                    .unwrap();
                db::save_summary(&mut conn, id, &format!("<p>meins {part} {text}</p>")).unwrap();
            }
            live::save_notes(&conn, id, &format!("<p>Notiz {text}</p>")).unwrap();
            db::rename_meeting(&mut conn, id, &format!("Titel {text}")).unwrap();
            conn.execute("INSERT INTO speaker_names (meeting_id, key, name) VALUES (?1, 'spk1', ?2)", [id, text])
                .unwrap();
            conn.execute("INSERT INTO corrections VALUES (?1, 'x', ?2)", [id, text]).unwrap();
            conn.execute("INSERT INTO name_offers VALUES (?1, 'word', 'x', ?2, 'open')", [id, text]).unwrap();
            conn.execute("INSERT INTO removed VALUES (?1, 'system', 5000, 6000)", [id]).unwrap();
            conn.execute("INSERT INTO meet_lines VALUES (?1, 7000, 8000, 1, ?2, 1)", [id, text]).unwrap();
            conn.execute("INSERT INTO suggestions (meeting_id, name) VALUES (?1, ?2)", [id, text]).unwrap();
            let sql = "INSERT INTO briefings VALUES ('e-' || ?1, 1, json_array('other', ?1), '', 1, ?2)";
            conn.execute(sql, [id, text]).unwrap();
            conn.execute("INSERT INTO action_runs (meeting_id, state) VALUES (?1, '1:1 system5000-6000')", [id])
                .unwrap();
            let sql = "INSERT INTO actions (meeting_id, state, status, kind, content, sources)
                       VALUES (?1, '1:1 system5000-6000', ?3, 'mail', ?2, '[[0, 0]]')";
            conn.execute(sql, [id, text, "open"]).unwrap();
            conn.execute(sql, [id, text, "done"]).unwrap();
        }
        let folder = filing::create_folder(&conn, "Garten").unwrap();
        filing::place(&mut conn, &["m1".into()], Some(folder), filing::Scope::Auto).unwrap();
        live::save_notes(&conn, "lose", &format!("<p>{RARE}</p>")).unwrap();
        conn
    }

    fn ids() -> Vec<String> {
        vec!["m1".into(), "lose".into()]
    }

    pub fn in_files(dir: &Path) -> bool {
        ["meety.db", "meety.db-wal"].iter().any(|name| {
            let bytes = std::fs::read(dir.join(name)).unwrap_or_default();
            bytes.windows(6).any(|w| w == "ǂǂǂ".as_bytes())
        })
    }

    #[test]
    fn undo_works_whatever_was_written_meanwhile() {
        let mut c = db::open(&crate::hex::tests::temp_dir("trash-ids")).unwrap();
        let finish = |c: &mut Connection, id: &str, text: &str| {
            db::begin_summary(c, id, 1).unwrap();
            db::finish_summary(c, id, &format!("<p>{id} {text}</p>"), None, "", false, None).unwrap();
        };
        for id in ["m1", "m2", "m3"] {
            db::save(&mut c, &meeting(id, 1)).unwrap();
            finish(&mut c, id, "eins");
        }
        finish(&mut c, "m1", "zwei");
        finish(&mut c, "m2", "zwei");
        let before = dump(&c);
        delete(&mut c, &["m2".into()], 1).unwrap();
        finish(&mut c, "m3", "zwei");
        restore(&mut c, 1).unwrap();
        c.execute("DELETE FROM versions WHERE meeting_id = 'm3'", []).unwrap();
        let m2 = |rows: &[String]| rows.iter().filter(|r| r.contains("m2")).cloned().collect::<Vec<_>>();
        assert_eq!(m2(&dump(&c)), m2(&before));

        live::save_notes(&c, "r1", "<p>alt</p>").unwrap();
        delete(&mut c, &["r1".into()], 2).unwrap();
        live::save_notes(&c, "r1", "<p>neu</p>").unwrap();
        restore(&mut c, 2).unwrap();
        let mut all: Vec<_> = live::loose_notes(&c).unwrap().into_iter().map(|l| l.html).collect();
        all.sort();
        assert_eq!(all, ["<p>alt</p>", "<p>neu</p>"]);
    }

    #[test]
    fn undo_brings_back_every_row() {
        let dir = crate::hex::tests::temp_dir("trash-undo");
        let mut conn = full(&dir);
        let before = dump(&conn);
        for (table, _) in TABLES {
            assert!(before.iter().any(|r| r.starts_with(&format!("{table}: "))), "{table} is covered");
        }
        delete(&mut conn, &ids(), 7).unwrap();
        conn.execute("INSERT INTO briefings VALUES ('e-m1', 1, '[\"m2\"]', '', 1, 'new')", []).unwrap();
        let rest: Vec<_> = dump(&conn).into_iter().filter(|r| !r.starts_with("trash: ")).collect();
        assert!(!rest.iter().any(|r| r.contains("ǂ")), "gone everywhere: {rest:?}");
        assert!(rest.contains(&"deleted: 'm1'".into()) && !rest.contains(&"deleted: 'lose'".into()));
        assert_eq!(db::meetings(&conn).unwrap().len(), 1);
        assert!(live::loose_notes(&conn).unwrap().is_empty());
        assert_eq!(chat::list(&conn).unwrap().len(), 1);

        let mut back = restore(&mut conn, 7).unwrap();
        back.sort();
        assert_eq!(back, ["lose", "m1"]);
        assert_eq!(dump(&conn), before);

        // The folder went in the meantime.
        delete(&mut conn, &ids(), 8).unwrap();
        conn.execute("DELETE FROM folders", []).unwrap();
        restore(&mut conn, 8).unwrap();
        assert_eq!(db::meetings(&conn).unwrap().iter().filter(|m| m.folder.is_some()).count(), 0);
        let broken: i64 = conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0)).unwrap();
        assert_eq!(broken, 0);
    }

    /// Every table that says something about a meeting is known here.
    #[test]
    fn no_table_is_forgotten() {
        let conn = db::open(&crate::hex::tests::temp_dir("trash-tables")).unwrap();
        let sql = "SELECT DISTINCT m.name FROM sqlite_master m, pragma_table_info(m.name) c
                   WHERE m.type = 'table' AND m.name NOT LIKE 'search_%' AND c.name IN ('meeting_id', 'chat_id')";
        let mut q = conn.prepare(sql).unwrap();
        for table in q.query_map([], |r| r.get::<_, String>(0)).unwrap() {
            let table = table.unwrap();
            assert!(TABLES.iter().any(|(t, _)| *t == table), "{table}");
        }
    }

    #[test]
    fn what_is_purged_is_not_in_the_file_anymore() {
        let dir = crate::hex::tests::temp_dir("trash-purge");
        let mut conn = full(&dir);
        delete(&mut conn, &ids(), 7).unwrap();
        drop(conn);
        // Quit while there was undo: nothing of it shows, and the next start finishes it.
        let mut conn = db::open(&dir).unwrap();
        assert_eq!(db::meetings(&conn).unwrap().len(), 1);
        assert!(in_files(&dir));
        purge(&mut conn, None).unwrap();
        assert!(!in_files(&dir));
        assert_eq!(restore(&mut conn, 7).unwrap(), Vec::<String>::new());
        assert_eq!(conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)).unwrap(), "ok");
        assert!(is_deleted(&conn, "m1").unwrap(), "the id stays");

        // Still in Hex, but not coming back.
        db::save(&mut conn, &meeting("m1", 1)).unwrap();
        assert_eq!(db::meetings(&conn).unwrap().len(), 1);
        // The other one is whole, also in search.
        assert!(dump(&conn).iter().any(|r| r.starts_with("search: ") && r.contains("Etwas anderes")));
    }

    /// Five lines of `m1` in `full`, the rare words in the two in the middle.
    fn passage(conn: &mut Connection) -> db::NewMeeting {
        let mut m = meeting("m1", 1_767_260_000_000);
        let first = m.segments.pop().unwrap();
        let line = |i: i64| db::NewSegment {
            start_ms: i * 10_000,
            end_ms: i * 10_000 + 9_900,
            text: if i == 1 || i == 2 { format!("{i} {RARE}") } else { format!("Zeile{i}") },
            ..first.clone()
        };
        m.segments = (0..5).map(line).collect();
        db::save(conn, &m).unwrap();
        m
    }

    fn lines(conn: &Connection) -> Vec<(i64, String)> {
        db::transcript(conn, "m1").unwrap().lines.into_iter().map(|l| (l.seq, l.text)).collect()
    }

    #[test]
    fn a_removed_passage_can_come_back_and_then_no_more() {
        let dir = crate::hex::tests::temp_dir("trash-lines");
        let mut conn = db::open(&dir).unwrap();
        passage(&mut conn);
        let before = dump(&conn);
        assert!(remove_lines(&mut conn, "m1", 2, &[1, 2], 7).is_err(), "numbers of another transcript");
        assert_eq!(dump(&conn), before);

        remove_lines(&mut conn, "m1", 1, &[1, 2], 7).unwrap();
        let rest = [(0, "Zeile0".into()), (3, "Zeile3".into()), (4, "Zeile4".into())];
        assert_eq!(lines(&conn), rest, "the others keep their numbers");
        assert_eq!(db::transcript(&conn, "m1").unwrap().version, 1);
        assert!(!dump(&conn).iter().any(|r| r.contains("ǂ") && !r.starts_with("trash: ")));
        let times: Vec<_> = db::removed(&conn, "m1").unwrap().iter().map(|r| (r.start_ms, r.end_ms)).collect();
        assert_eq!(times, [(10_000, 19_900), (20_000, 29_900)]);

        assert_eq!(restore_lines(&mut conn, 7).unwrap().as_deref(), Some("m1"));
        assert_eq!(dump(&conn), before);
        assert_eq!(restore_lines(&mut conn, 7).unwrap(), None);

        // Quit while there was undo.
        remove_lines(&mut conn, "m1", 1, &[1, 2], 8).unwrap();
        drop(conn);
        let mut conn = db::open(&dir).unwrap();
        assert!(in_files(&dir));
        purge(&mut conn, None).unwrap();
        assert!(!in_files(&dir));
        assert_eq!(restore_lines(&mut conn, 8).unwrap(), None);
        assert_eq!(lines(&conn), rest);
    }

    #[test]
    fn the_import_leaves_a_removed_passage_out() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("trash-import")).unwrap();
        let mut m = passage(&mut conn);
        remove_lines(&mut conn, "m1", 1, &[1, 2], 7).unwrap();
        purge(&mut conn, None).unwrap();
        let before = lines(&conn);

        // The same transcript: neighbours stay, references stay valid.
        m.title = "Neu".into();
        db::save(&mut conn, &m).unwrap();
        assert_eq!((lines(&conn), db::transcript(&conn, "m1").unwrap().version), (before.clone(), 1));

        // One line more within the passage: the same text is left, but under other numbers.
        let half = db::NewSegment { start_ms: 15_000, end_ms: 19_000, ..m.segments[1].clone() };
        m.segments.insert(2, half);
        db::save(&mut conn, &m).unwrap();
        assert_eq!(lines(&conn).iter().map(|l| l.0).collect::<Vec<_>>(), [0, 4, 5]);
        assert_eq!(db::transcript(&conn, "m1").unwrap().version, 2);

        // Cut and timed differently: across the edge of the passage, just beside it, and by the other voice.
        let any = m.segments[0].clone();
        let line = |source, start_ms, end_ms, text: &str| db::NewSegment {
            source,
            start_ms,
            end_ms,
            text: text.into(),
            ..any.clone()
        };
        m.segments = vec![
            line("system", 0, 7_000, "davor"),
            line("system", 7_000, 12_000, RARE),
            line("microphone", 15_000, 16_000, "ich"),
            line("system", 14_000, 25_000, RARE),
            line("system", 30_500, 31_000, RARE),
            line("system", 32_000, 39_000, "danach"),
        ];
        db::save(&mut conn, &m).unwrap();
        let left = [(0, "davor".into()), (2, "ich".into()), (5, "danach".into())];
        assert_eq!(lines(&conn), left);
        assert!(!dump(&conn).iter().any(|r| r.contains("ǂ")));

        // Even if everything was removed, new lines do not pass for the old transcript.
        let version = db::transcript(&conn, "m1").unwrap().version;
        remove_lines(&mut conn, "m1", version, &[0, 2, 5], 8).unwrap();
        m.segments = vec![line("system", 90_000, 91_000, "später")];
        db::save(&mut conn, &m).unwrap();
        assert_eq!(db::transcript(&conn, "m1").unwrap().version, version + 1);
    }

    /// Summary of `m1` by the AI: one line rests on the rare words, one on the first line.
    fn summary_of(conn: &mut Connection, text: &str, ask: bool) {
        let version = db::transcript(conn, "m1").unwrap().version;
        let answer = format!("### To-dos\n- [ ] {text} ⟦2⟧\n- [ ] Bleibt ⟦1⟧");
        let (edit, ai) = crate::summary::document(&crate::ai::lines(&answer, "", 5, true), version, &[0, 1, 2, 3, 4]);
        let html = crate::summary::to_html(&edit, &ai);
        if ask {
            db::begin_summary(conn, "m1", version).unwrap();
            db::finish_summary(conn, "m1", &html, Some(text), text, false, None).unwrap();
        } else {
            db::save_summary(conn, "m1", &html).unwrap();
        }
    }

    #[test]
    fn text_replaced_after_a_removal_leaves_the_file_as_well() {
        let dir = crate::hex::tests::temp_dir("trash-later");
        let mut conn = db::open(&dir).unwrap();
        passage(&mut conn);
        live::save_notes(&conn, "m1", &format!("<p>{RARE}</p>")).unwrap();
        summary_of(&mut conn, RARE, false);
        purge(&mut conn, None).unwrap();
        let mark = |c: &Connection| db::setting(c, FILE).unwrap().unwrap();
        db::save_summary(&mut conn, "m1", &format!("<p>{RARE} mehr</p>")).unwrap();
        assert_eq!(mark(&conn), TIDY, "nothing was removed, so there is nothing to erase");

        remove_lines(&mut conn, "m1", 1, &[1, 2], 1).unwrap();
        purge(&mut conn, None).unwrap();
        // By hand, and by the AI: each new version drops the one before.
        live::save_notes(&conn, "m1", "<p>von Hand</p>").unwrap();
        conn.execute("UPDATE notes SET original = NULL", []).unwrap();
        db::save_summary(&mut conn, "m1", "<p>von Hand</p>").unwrap();
        assert!(in_files(&dir));
        tidy(&conn).unwrap();
        assert!(!in_files(&dir));
        conn.execute("UPDATE summaries SET edited = 0, html = ?1", [RARE]).unwrap();
        for text in ["neu", "noch neuer"] {
            db::begin_summary(&conn, "m1", 1).unwrap();
            db::finish_summary(&mut conn, "m1", text, None, "", false, None).unwrap();
        }
        assert!(in_files(&dir));
        tidy(&conn).unwrap();
        assert!(!in_files(&dir));
    }

    #[test]
    fn knows_the_free_space() {
        let free = free_space(&crate::hex::tests::temp_dir("trash-space")).unwrap();
        assert!((1 << 20..1 << 50).contains(&free), "{free}");
        assert_eq!(free_space(Path::new("/nonexistent")), None);
    }

    #[test]
    fn erasing_is_caught_up_on_after_a_failure() {
        let dir = crate::hex::tests::temp_dir("trash-busy");
        let mut conn = full(&dir);
        conn.busy_timeout(std::time::Duration::from_millis(20)).unwrap();
        delete(&mut conn, &ids(), 7).unwrap();
        let reader = db::open_read_only(&dir).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader.query_row("SELECT count(*) FROM segments", [], |r| r.get(0)).unwrap();
        assert!(purge(&mut conn, None).is_err(), "somebody is still reading the old pages");
        assert_eq!(conn.query_row("SELECT count(*) FROM trash", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert!(in_files(&dir));
        drop(reader);
        // Also after a restart, with nothing in the trash anymore.
        let mut conn = db::open(&dir).unwrap();
        purge(&mut conn, None).unwrap();
        assert!(!in_files(&dir));
        assert_eq!(db::setting(&conn, FILE).unwrap().as_deref(), Some(TIDY));
    }

    #[test]
    fn a_removed_passage_can_leave_the_summaries_too() {
        let dir = crate::hex::tests::temp_dir("trash-leftovers");
        let mut conn = db::open(&dir).unwrap();
        passage(&mut conn);
        summary_of(&mut conn, &format!("meins {RARE}"), false);
        summary_of(&mut conn, RARE, true);
        let chats = "INSERT INTO chats (id, scope) VALUES (3, 'all'), (4, 'all');
                     INSERT INTO turns (chat_id, question, answer) VALUES (3, '?', 'So [m1@00:12].'), (4, '?', '-');
                     INSERT INTO briefings VALUES ('e', 9, '[\"m1\"]', '', 1, 'ǂ')";
        conn.execute_batch(chats).unwrap();
        assert_eq!(leftovers(&conn, "m1").unwrap(), None);

        remove_lines(&mut conn, "m1", 1, &[1, 2], 7).unwrap();
        let old = Leftovers { summary: Some(false), own_versions: 1, chats: 1, ..Default::default() };
        assert_eq!(leftovers(&conn, "m1").unwrap(), Some(old));
        assert!(!dump(&conn).iter().any(|r| r.starts_with("briefings: ")));
        restore_lines(&mut conn, 7).unwrap();
        assert_eq!(leftovers(&conn, "m1").unwrap(), None);

        remove_lines(&mut conn, "m1", 1, &[1, 2], 8).unwrap();
        purge(&mut conn, None).unwrap();
        assert!(!clean(&mut conn, "m1", true, false).unwrap(), "not before there is a new one");
        assert_eq!(leftovers(&conn, "m1").unwrap(), Some(old));
        summary_of(&mut conn, "Neu", true);
        let new = Leftovers { summary: None, versions: 1, own_versions: 1, chats: 1, ..Default::default() };
        assert_eq!(leftovers(&conn, "m1").unwrap(), Some(new));
        db::swap_summary(&mut conn, "m1").unwrap();
        assert_eq!(leftovers(&conn, "m1").unwrap().unwrap().summary, Some(false), "each version knows its age");
        db::swap_summary(&mut conn, "m1").unwrap();
        db::swap_summary(&mut conn, "m1").unwrap();

        assert!(clean(&mut conn, "m1", false, false).unwrap());
        assert_eq!(leftovers(&conn, "m1").unwrap(), None, "what is left was kept on purpose");
        let left = |conn: &Connection| dump(conn).into_iter().filter(|r| r.contains("ǂ")).count();
        assert_eq!(left(&conn), 1, "text of the user");
        conn.execute("UPDATE versions SET stale = 1", []).unwrap();
        assert!(clean(&mut conn, "m1", true, false).unwrap());
        assert_eq!(left(&conn), 0);
        tidy(&conn).unwrap();
        assert!(!in_files(&dir));

        // Too little is left for a new one, so the old one just goes.
        summary_of(&mut conn, RARE, true);
        conn.execute("UPDATE summaries SET stale = 1", []).unwrap();
        assert!(clean(&mut conn, "m1", false, true).unwrap());
        assert_eq!((left(&conn), db::summary(&conn, "m1").unwrap().html), (0, None));
        tidy(&conn).unwrap();
        assert!(!in_files(&dir));
    }

    #[test]
    fn suggestions_go_with_a_part_of_the_transcript() {
        let mut conn = full(&crate::hex::tests::temp_dir("trash-actions"));
        let count = |conn: &Connection| -> (i64, i64) {
            let sql = "SELECT count(*), count(content) FROM actions WHERE meeting_id = 'm1'";
            conn.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
        };
        purge(&mut conn, None).unwrap();
        assert_eq!(count(&conn), (2, 2));
        conn.execute("DELETE FROM segments WHERE meeting_id = 'm1'", []).unwrap();
        conn.execute("INSERT INTO trash VALUES (8, 'passage', json_object('id', 'm1'))", []).unwrap();
        purge(&mut conn, Some(7)).unwrap();
        assert_eq!(count(&conn), (2, 2), "the passage may still come back");
        purge(&mut conn, None).unwrap();
        assert_eq!(count(&conn), (1, 0), "a handled one without its text");
    }

    /// The mail may have nothing to do with the passage, or repeat it. Only the user knows.
    #[test]
    fn a_removed_passage_takes_nothing_the_user_wrote_on_a_card() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("trash-own-card")).unwrap();
        let mut m = meeting("m1", 1);
        let source = m.segments[0].source;
        m.segments = ["Hello", "Nice weather"]
            .iter()
            .zip([0, 60_000])
            .map(|(t, at)| db::NewSegment { source, speaker: None, start_ms: at, end_ms: at + 1000, text: (*t).into() })
            .collect();
        db::save(&mut conn, &m).unwrap();
        let sql = format!(
            "INSERT INTO actions (meeting_id, state, kind, content, sources) SELECT meeting_id, {}, 'mail',
                 '{{\"kind\":\"mail\",\"to\":[],\"subject\":\"ǂ\",\"body\":\"ǂ\"}}', '[[0, 0]]'
             FROM (SELECT 'm1' AS meeting_id)",
            db::TRANSCRIPT_STATE
        );
        conn.execute(&sql, []).unwrap();
        let mine = r#"[null,{"kind":"mail","to":[],"subject":"Offer","body":"My long mail"}]"#;
        actions::save_edited(&conn, "m1", 1, mine).unwrap();
        let version = db::transcript(&conn, "m1").unwrap().version;
        let shown = |conn: &Connection| -> i64 {
            let sql = format!("SELECT count(*) FROM actions WHERE {} AND edited IS NOT NULL", db::holds());
            conn.query_row(&sql, [], |r| r.get(0)).unwrap()
        };
        let before = dump(&conn);
        remove_lines(&mut conn, "m1", version, &[1], 1).unwrap();
        let old = Some(Leftovers { own_steps: 1, ..Default::default() });
        assert_eq!((shown(&conn), leftovers(&conn, "m1").unwrap()), (1, old));
        restore_lines(&mut conn, 1).unwrap();
        assert_eq!(leftovers(&conn, "m1").unwrap(), None);
        assert_eq!(dump(&conn), before);

        remove_lines(&mut conn, "m1", version, &[1], 2).unwrap();
        purge(&mut conn, None).unwrap();
        assert_eq!((shown(&conn), leftovers(&conn, "m1").unwrap()), (1, old));
        assert!(!dump(&conn).iter().any(|r| r.contains("ǂ")), "the words of the AI");
        // Kept, then once more without the user wanting it.
        assert!(clean(&mut conn, "m1", false, true).unwrap());
        assert_eq!((shown(&conn), leftovers(&conn, "m1").unwrap()), (1, None));
        remove_lines(&mut conn, "m1", version, &[0], 3).unwrap();
        assert!(clean(&mut conn, "m1", true, true).unwrap());
        assert_eq!((shown(&conn), leftovers(&conn, "m1").unwrap()), (0, None));
    }
}
