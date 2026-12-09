//! redb: one write transaction per step, committed with the default
//! durability (`Durability::Immediate`). The larger workload compacts the
//! database half-way.

use std::path::Path;

use redb::{
    CompactionMode, Database, ReadableDatabase, ReadableTable, TableDefinition, TableError,
};

use super::Target;
use crate::common::{Load, Mode, Step, Verdict, drive, judge_keys, text};

const RECORDS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("records");

pub const TARGET: Target = Target {
    id: "redb",
    name: "redb",
    packages: &["redb"],
    also: None,
    known: None,
    durable_by: "`WriteTransaction::commit()` (`Durability::Immediate`, the default)",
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
    let mut db = Database::create(dir.join("survey.redb")).map_err(text)?;
    for n in 0..load.len() {
        if load.housekeeping() == Some(n) {
            let _ = db.compact(CompactionMode::Balanced).map_err(text)?;
        }
        let txn = db.begin_write().map_err(text)?;
        {
            let mut table = txn.open_table(RECORDS_TABLE).map_err(text)?;
            match load.step(n) {
                Step::Put { key, value } => {
                    let _ = table.insert(key, value.as_slice()).map_err(text)?;
                }
                Step::Delete { key } => {
                    let _ = table.remove(key).map_err(text)?;
                }
            }
        }
        txn.commit().map_err(text)?;
        ack(n);
    }
    db.close().map_err(text)
}

fn check(load: Load, dir: &Path, acked: usize) -> Result<(), String> {
    let db = Database::open(dir.join("survey.redb"))
        .map_err(|e| format!("the database does not open: {e}"))?;
    let txn = db.begin_read().map_err(text)?;
    let mut found = Vec::new();
    match txn.open_table(RECORDS_TABLE) {
        Ok(table) => {
            for item in table.iter().map_err(text)? {
                let (k, v) = item.map_err(|e| format!("a record does not read: {e}"))?;
                found.push((k.value(), v.value().to_vec()));
            }
        }
        // No commit survived: no table yet.
        Err(TableError::TableDoesNotExist(_)) => {}
        Err(e) => return Err(format!("the table does not open: {e}")),
    }
    drop(txn);
    db.close().map_err(text)?;
    judge_keys(load, acked, &found)
}
