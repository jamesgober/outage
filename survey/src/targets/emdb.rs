//! emdb: one insert per record, then `flush()`.

use std::path::Path;

use emdb::Emdb;

use super::Target;
use crate::common::{Mode, RECORDS, Verdict, drive, judge, key, payload, text};

pub const TARGET: Target = Target {
    id: "emdb",
    name: "emdb",
    packages: &["emdb"],
    also: None,
    known: None,
    durable_by: "`Emdb::flush()`",
    run,
};

fn run(mode: &Mode) -> Verdict {
    drive(mode, workload, check)
}

fn workload(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let db = Emdb::builder()
        .path(dir.join("survey.emdb"))
        .build()
        .map_err(text)?;
    for i in 0..RECORDS {
        db.insert(key(i), payload(i)).map_err(text)?;
        db.flush().map_err(text)?;
        ack(i);
    }
    drop(db);
    Ok(())
}

fn check(dir: &Path, acked: usize) -> Result<(), String> {
    let db = Emdb::builder()
        .path(dir.join("survey.emdb"))
        .build()
        .map_err(|e| format!("the database does not open: {e}"))?;
    // `iter` gives records in no particular order: sort them by key.
    let mut found = Vec::new();
    for (k, v) in db
        .iter()
        .map_err(|e| format!("the records do not read: {e}"))?
    {
        let k = <[u8; 8]>::try_from(k.as_slice()).map_err(|_| "a key is not 8 bytes".to_owned())?;
        found.push((u64::from_be_bytes(k), v));
    }
    found.sort();
    drop(db);
    judge(acked, &found)
}
