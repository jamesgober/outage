//! SQLite through rusqlite, with the bundled library: one row written or
//! deleted per transaction, in each of its two journal modes. The larger
//! workload runs a `wal_checkpoint(TRUNCATE)` or a `VACUUM` half-way.
//!
//! The `synchronous` setting is the one SQLite's documentation gives for a
//! commit that survives a power cut in that mode. With a write-ahead log
//! that is `FULL`. With a rollback journal it is `EXTRA`: a commit there
//! ends by deleting the journal, and only `EXTRA` syncs the directory after
//! that. Under `FULL` a power cut soon after a commit can bring the journal
//! back, and the last commit is rolled back with it. This survey saw exactly
//! that when it first ran this mode under `FULL`; it is SQLite doing what
//! its documentation says, and the mistake was the workload's.

use std::path::Path;

use rusqlite::{Connection, params};

use super::Target;
use crate::common::{Load, Step, drive, judge_keys, text};

pub const ROLLBACK: Target = Target {
    id: "sqlite-rollback",
    name: "SQLite (rollback journal)",
    packages: &["rusqlite"],
    also: Some(library),
    known: None,
    durable_by: "`COMMIT`, `journal_mode=DELETE`, `synchronous=EXTRA`",
    run: |mode, load| {
        drive(
            mode,
            load,
            |d, a| workload(load, d, "DELETE", "EXTRA", a),
            |d, n| check(load, d, n),
        )
    },
};

pub const WAL: Target = Target {
    id: "sqlite-wal",
    name: "SQLite (write-ahead log)",
    packages: &["rusqlite"],
    also: Some(library),
    known: None,
    durable_by: "`COMMIT`, `journal_mode=WAL`, `synchronous=FULL`",
    run: |mode, load| {
        drive(
            mode,
            load,
            |d, a| workload(load, d, "WAL", "FULL", a),
            |d, n| check(load, d, n),
        )
    },
};

/// The SQLite library that was linked.
fn library() -> String {
    format!("SQLite {}", rusqlite::version())
}

fn workload(
    load: Load,
    dir: &Path,
    journal: &str,
    synchronous: &str,
    ack: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let mut conn = Connection::open(dir.join("survey.db")).map_err(text)?;
    let mode: String = conn
        .pragma_update_and_check(None, "journal_mode", journal, |row| row.get(0))
        .map_err(text)?;
    if !mode.eq_ignore_ascii_case(journal) {
        return Err(format!("journal_mode is {mode}, not {journal}"));
    }
    conn.pragma_update(None, "synchronous", synchronous)
        .map_err(text)?;
    conn.execute_batch("CREATE TABLE kv (k INTEGER PRIMARY KEY, v BLOB NOT NULL)")
        .map_err(text)?;
    for n in 0..load.len() {
        if load.housekeeping() == Some(n) {
            // What each mode has for it: the log copied into the database
            // and cut, or the database file rebuilt.
            if journal == "WAL" {
                conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                    .map_err(text)?;
            } else {
                conn.execute_batch("VACUUM").map_err(text)?;
            }
        }
        let tx = conn.transaction().map_err(text)?;
        let _ = match load.step(n) {
            Step::Put { key, value } => tx.execute(
                "INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)",
                params![key as i64, value],
            ),
            Step::Delete { key } => tx.execute("DELETE FROM kv WHERE k = ?1", params![key as i64]),
        }
        .map_err(text)?;
        tx.commit().map_err(text)?;
        ack(n);
    }
    conn.close().map_err(|(_, e)| e.to_string())
}

fn check(load: Load, dir: &Path, acked: usize) -> Result<(), String> {
    let conn = Connection::open(dir.join("survey.db"))
        .map_err(|e| format!("the database does not open: {e}"))?;
    let mut said = Vec::new();
    conn.pragma_query(None, "integrity_check", |row| {
        said.push(row.get::<_, String>(0)?);
        Ok(())
    })
    .map_err(|e| format!("integrity_check does not run: {e}"))?;
    if said != ["ok"] {
        return Err(format!("integrity_check says: {}", said.join("; ")));
    }
    let found = {
        let mut rows = conn
            .prepare("SELECT k, v FROM kv ORDER BY k")
            .map_err(|e| format!("the table does not read: {e}"))?;
        rows.query_map([], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(text)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("a row does not read: {e}"))?
    };
    conn.close().map_err(|(_, e)| e.to_string())?;
    judge_keys(load, acked, &found)
}
