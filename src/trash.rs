//! Deleting meetings, notes and passages of a transcript. What is deleted leaves its tables at once, so nothing in the app, in a chat or on the
//! MCP server can still come across it, and waits as JSON in `trash` until undo is no longer possible. Then it is
//! gone for good. If the app quits before that, the next start finishes it.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::db::{self, Result};
use crate::summary;

/// Every table with something about a meeting, and which rows; `?1` is a JSON list of meetings. In the order for
/// bringing them back, because later ones refer to earlier ones. A new table belongs in here, a test reminds of it.
const TABLES: [(&str, &str); 14] = [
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
    for (table, rows) in TABLES.iter().rev() {
        tx.execute(&format!("DELETE FROM {table} WHERE {rows}"), [&list])?;
    }
    tx.commit()?;
    Ok(())
}

/// Brings everything back as it was. Returns the meetings and notes.
pub fn restore(conn: &mut Connection, batch: i64) -> Result<Vec<String>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // A folder may have been deleted meanwhile.
    tx.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
    // The event may have a new briefing by now, from the meetings that were left.
    tx.execute(
        "DELETE FROM briefings WHERE event_id IN
             (SELECT json_extract(row, '$.event_id') FROM trash WHERE batch = ?1 AND tbl = 'briefings')",
        [batch],
    )?;
    for (table, _) in TABLES {
        bring_back(&tx, table, batch)?;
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
    db::index_filing(&tx)?;
    tx.commit()?;
    Ok(ids)
}

/// Removes lines from the transcript the user sees as `version`. Only their times stay, so that the import leaves
/// them out from now on, and the other lines keep their numbers. For good with `purge`, like everything else.
#[allow(dead_code)] // The interface follows.
pub fn remove_lines(conn: &mut Connection, id: &str, version: i64, seqs: &[i64], batch: i64) -> Result<()> {
    const LINES: &str = "meeting_id = json_extract(?1, '$.id') AND seq IN (SELECT value FROM json_each(?1, '$.seqs'))";
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if db::transcript_in(&tx, id)?.version != version {
        return Err("The transcript has been recreated meanwhile. Please select the passage again.".into());
    }
    let which = json!({ "id": id, "seqs": seqs }).to_string();
    keep(&tx, "segments", LINES, &which, batch)?;
    tx.execute(
        "INSERT INTO trash VALUES (?1, 'passage', json_object('id', ?2, 'version', ?3))",
        params![batch, id, version],
    )?;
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
#[allow(dead_code)] // The interface follows.
pub fn restore_lines(conn: &mut Connection, batch: i64) -> Result<Option<String>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let sql = "SELECT json_extract(row, '$.id'), json_extract(row, '$.version') FROM trash
               WHERE batch = ?1 AND tbl = 'passage'";
    let passage = tx.query_row(sql, [batch], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((id, version)): Option<(String, i64)> = passage else { return Ok(None) };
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
    tx.execute("DELETE FROM trash WHERE batch = ?1", [batch])?;
    tx.commit()?;
    Ok(Some(id))
}

/// Where the content of removed passages may still be. Nothing of it is changed without asking.
#[allow(dead_code)] // The interface follows.
#[derive(Debug, Default, PartialEq)]
pub struct Leftovers {
    /// Lines of the stored summary, counted from 0, with a reference to a removed passage.
    pub lines: Vec<usize>,
    /// The summary also refers to an earlier transcript, where this can’t be told.
    pub outdated: bool,
    /// How many other versions of the summary there are.
    pub versions: usize,
    pub notes: bool,
    /// Chats about the meeting, and others with an answer that names it.
    pub chats: usize,
}

/// `None`: nothing was removed from this meeting.
#[allow(dead_code)] // The interface follows.
pub fn leftovers(conn: &Connection, id: &str) -> Result<Option<Leftovers>> {
    let tx = conn.unchecked_transaction()?;
    if db::removed(&tx, id)?.is_empty() {
        return Ok(None);
    }
    let transcript = db::transcript_in(&tx, id)?;
    let there: HashSet<i64> = transcript.lines.iter().map(|l| l.seq).collect();
    let html = db::summary(&tx, id)?.html.unwrap_or_default();
    let (lines, outdated) = summary::without_source(&summary::load(&html), transcript.version, &there);
    let sql = "SELECT (SELECT count(*) FROM versions WHERE meeting_id = ?1),
                   EXISTS (SELECT 1 FROM notes WHERE id = ?1 AND html <> ''),
                   (SELECT count(*) FROM chats c WHERE NOT deleted AND EXISTS (SELECT 1 FROM turns WHERE chat_id = c.id
                        AND (c.meeting_id IS ?1 OR instr(answer, ?1))))";
    let rest =
        |r: &rusqlite::Row| Ok(Leftovers { lines, outdated, versions: r.get(0)?, notes: r.get(1)?, chats: r.get(2)? });
    Ok(Some(tx.query_row(sql, [id], rest)?))
}

/// Removes what was deleted for good, `None`: all of it, so that it can’t be read from the file anymore either.
/// Answers in other chats stay, and so do older backups.
pub fn purge(conn: &mut Connection, batch: Option<i64>) -> Result<()> {
    // `secure_delete` (see `db::open`) overwrites the rows, `VACUUM` drops what was freed before it was on.
    if conn.execute("DELETE FROM trash WHERE batch = coalesce(?1, batch)", [batch])? > 0 {
        conn.execute("INSERT INTO search (search) VALUES ('optimize')", [])?;
        // ponytail: writes the whole file anew, which other changes wait for. Too slow with hundreds of MB, then only
        // once per start.
        conn.execute_batch("VACUUM")?;
    }
    // Empties the log, which still has the old pages. If somebody is reading right now, the next start does it.
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::meeting;
    use crate::{chat, filing, live};
    use std::path::Path;

    /// In no other text, so that it can be looked for in the files.
    const RARE: &str = "ǂǂǂ Wühlmaus ǂǂǂ";

    /// Every row of every table, except for the order in the index.
    fn dump(conn: &Connection) -> Vec<String> {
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
                db::finish_summary(&mut conn, id, &format!("<p>{part} {text}</p>"), Some("KI"), text, false).unwrap();
                db::save_summary(&mut conn, id, &format!("<p>meins {part} {text}</p>")).unwrap();
            }
            live::save_notes(&conn, id, &format!("<p>Notiz {text}</p>")).unwrap();
            db::rename_meeting(&mut conn, id, &format!("Titel {text}")).unwrap();
            conn.execute("INSERT INTO speaker_names (meeting_id, key, name) VALUES (?1, 'spk1', ?2)", [id, text])
                .unwrap();
            conn.execute("INSERT INTO corrections VALUES (?1, 'x', ?2)", [id, text]).unwrap();
            conn.execute("INSERT INTO removed VALUES (?1, 'system', 5000, 6000)", [id]).unwrap();
            conn.execute("INSERT INTO suggestions (meeting_id, name) VALUES (?1, ?2)", [id, text]).unwrap();
            let sql = "INSERT INTO briefings VALUES ('e-' || ?1, 1, json_array('other', ?1), '', 1, ?2)";
            conn.execute(sql, [id, text]).unwrap();
        }
        let folder = filing::create_folder(&conn, "Garten").unwrap();
        filing::place(&mut conn, &["m1".into()], Some(folder), filing::Scope::Auto).unwrap();
        live::save_notes(&conn, "lose", &format!("<p>{RARE}</p>")).unwrap();
        conn
    }

    fn ids() -> Vec<String> {
        vec!["m1".into(), "lose".into()]
    }

    fn in_files(dir: &Path) -> bool {
        ["meety.db", "meety.db-wal"].iter().any(|name| {
            let bytes = std::fs::read(dir.join(name)).unwrap_or_default();
            bytes.windows(6).any(|w| w == "ǂǂǂ".as_bytes())
        })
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

    #[test]
    fn tells_where_a_removed_passage_may_still_be() {
        let mut conn = full(&crate::hex::tests::temp_dir("trash-leftovers"));
        conn.execute("DELETE FROM removed", []).unwrap();
        passage(&mut conn);
        let version = db::transcript(&conn, "m1").unwrap().version;
        let answer = "### Kopf\n- eins ⟦1⟧\n- zwei ⟦2,4⟧\n- drei ⟦4⟧";
        let write = |version| {
            let (edit, ai) = summary::document(&crate::ai::lines(answer, "", 5, true), version, &[0, 1, 2, 3, 4]);
            summary::to_html(&edit, &ai)
        };
        db::save_summary(&mut conn, "m1", &write(version)).unwrap();
        let sql = "INSERT INTO chats (id, scope) VALUES (3, 'all'), (4, 'all')";
        conn.execute(sql, []).unwrap();
        let sql = "INSERT INTO turns (chat_id, question, answer) VALUES (3, '?', 'So [m1@00:12].'), (4, '?', 'Nein.')";
        conn.execute(sql, []).unwrap();
        assert_eq!(leftovers(&conn, "m1").unwrap(), None);

        remove_lines(&mut conn, "m1", version, &[1, 2], 7).unwrap();
        let html = db::summary(&conn, "m1").unwrap().html.unwrap();
        assert_eq!(html, write(version), "not changed without asking");
        let versions: usize =
            conn.query_row("SELECT count(*) FROM versions WHERE meeting_id = 'm1'", [], |r| r.get(0)).unwrap();
        let expected = Leftovers { lines: vec![2], outdated: false, versions, notes: true, chats: 2 };
        assert_eq!(leftovers(&conn, "m1").unwrap(), Some(expected));
        db::save_summary(&mut conn, "m1", &write(version - 1)).unwrap();
        let found = leftovers(&conn, "m1").unwrap().unwrap();
        assert_eq!((found.lines, found.outdated), (vec![], true));
    }
}
