//! redb: one write transaction per record, committed with the default
//! durability (`Durability::Immediate`).

use std::path::Path;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, TableError};

use super::Target;
use crate::common::{Mode, RECORDS, Verdict, drive, judge, payload, text};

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

fn run(mode: &Mode) -> Verdict {
    drive(mode, workload, check)
}

fn workload(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let db = Database::create(dir.join("survey.redb")).map_err(text)?;
    for i in 0..RECORDS {
        let txn = db.begin_write().map_err(text)?;
        {
            let mut table = txn.open_table(RECORDS_TABLE).map_err(text)?;
            let _ = table.insert(i, payload(i).as_slice()).map_err(text)?;
        }
        txn.commit().map_err(text)?;
        ack(i);
    }
    db.close().map_err(text)
}

fn check(dir: &Path, acked: usize) -> Result<(), String> {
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
    judge(acked, &found)
}
