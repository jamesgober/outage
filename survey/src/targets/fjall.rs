//! fjall: one insert per record, then `persist(SyncAll)`.

use std::path::Path;

use fjall::{Database, KeyspaceCreateOptions, PersistMode};

use super::Target;
use crate::common::{Mode, RECORDS, Verdict, drive, judge, key, payload, text};

pub const TARGET: Target = Target {
    id: "fjall",
    name: "fjall",
    packages: &["fjall"],
    also: None,
    known: None,
    durable_by: "`Database::persist(PersistMode::SyncAll)`",
    run,
};

fn run(mode: &Mode) -> Verdict {
    drive(mode, workload, check)
}

fn workload(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let db = Database::builder(dir.join("db")).open().map_err(text)?;
    let records = db
        .keyspace("records", KeyspaceCreateOptions::default)
        .map_err(text)?;
    for i in 0..RECORDS {
        records.insert(key(i), payload(i)).map_err(text)?;
        db.persist(PersistMode::SyncAll).map_err(text)?;
        ack(i);
    }
    drop(records);
    drop(db);
    Ok(())
}

fn check(dir: &Path, acked: usize) -> Result<(), String> {
    let db = Database::builder(dir.join("db"))
        .open()
        .map_err(|e| format!("the database does not open: {e}"))?;
    let records = db
        .keyspace("records", KeyspaceCreateOptions::default)
        .map_err(|e| format!("the keyspace does not open: {e}"))?;
    let mut found = Vec::new();
    for guard in records.iter() {
        let (k, v) = guard
            .into_inner()
            .map_err(|e| format!("a record does not read: {e}"))?;
        let k = <[u8; 8]>::try_from(&*k).map_err(|_| "a key is not 8 bytes".to_owned())?;
        found.push((u64::from_be_bytes(k), v.to_vec()));
    }
    drop(records);
    drop(db);
    judge(acked, &found)
}
