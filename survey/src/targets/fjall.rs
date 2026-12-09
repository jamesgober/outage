//! fjall: one insert or removal per step, then `persist(SyncAll)`.

use std::path::Path;

use fjall::{Database, KeyspaceCreateOptions, PersistMode};

use super::Target;
use crate::common::{Load, Mode, Step, Verdict, drive, judge_keys, key, text};

pub const TARGET: Target = Target {
    id: "fjall",
    name: "fjall",
    packages: &["fjall"],
    also: None,
    known: None,
    durable_by: "`Database::persist(PersistMode::SyncAll)`",
    run,
};

fn run(mode: &Mode, load: Load) -> Verdict {
    drive(
        mode,
        load,
        |dir, ack| workload(load, dir, ack),
        |dir, acked| check(load, dir, acked),
    )
}

fn workload(load: Load, dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let db = Database::builder(dir.join("db")).open().map_err(text)?;
    let records = db
        .keyspace("records", KeyspaceCreateOptions::default)
        .map_err(text)?;
    for n in 0..load.len() {
        match load.step(n) {
            Step::Put { key: k, value } => records.insert(key(k), value).map_err(text)?,
            Step::Delete { key: k } => records.remove(key(k)).map_err(text)?,
        }
        db.persist(PersistMode::SyncAll).map_err(text)?;
        ack(n);
    }
    drop(records);
    drop(db);
    Ok(())
}

fn check(load: Load, dir: &Path, acked: usize) -> Result<(), String> {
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
    judge_keys(load, acked, &found)
}
