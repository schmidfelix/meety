//! Who said which line, from what the browser knows about a call in Google Meet.

use rusqlite::{Connection, TransactionBehavior, params};

use crate::db::Result;
use crate::trash;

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
}
