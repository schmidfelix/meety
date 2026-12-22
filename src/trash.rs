//! Deleting meetings and notes. What is deleted leaves its tables at once, so nothing in the app, in a chat or on the
//! MCP server can still come across it, and waits as JSON in `trash` until undo is no longer possible. Then it is
//! gone for good. If the app quits before that, the next start finishes it.

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::json;

use crate::db::{self, Result};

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
        let pairs = columns(&tx, table)?.iter().map(|c| format!("'{c}', {c}")).collect::<Vec<_>>().join(", ");
        tx.execute(
            &format!("INSERT INTO trash SELECT ?2, '{table}', json_object({pairs}) FROM {table} WHERE {rows}"),
            params![list, batch],
        )?;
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
        let columns = columns(&tx, table)?;
        let values = columns.iter().map(|c| format!("json_extract(row, '$.{c}')")).collect::<Vec<_>>().join(", ");
        tx.execute(
            &format!(
                "INSERT INTO {table} ({}) SELECT {values} FROM trash WHERE batch = ?1 AND tbl = '{table}'
                 ORDER BY rowid",
                columns.join(", ")
            ),
            [batch],
        )?;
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
}
