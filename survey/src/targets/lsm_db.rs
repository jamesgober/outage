//! lsm-db with its `durability` feature: one put per record.

use std::path::Path;

use lsm_db::Lsm;

use super::Target;
use crate::common::{Mode, RECORDS, Verdict, drive, judge, key, payload, text};

pub const TARGET: Target = Target {
    id: "lsm-db",
    name: "lsm-db",
    packages: &["lsm-db"],
    also: None,
    known: None,
    durable_by: "`Lsm::put` (feature `durability`)",
    run,
};

fn run(mode: &Mode) -> Verdict {
    drive(mode, workload, check)
}

fn workload(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let db = Lsm::open(dir.join("db")).map_err(text)?;
    for i in 0..RECORDS {
        db.put(key(i), payload(i)).map_err(text)?;
        ack(i);
    }
    db.close().map_err(text)
}

fn check(dir: &Path, acked: usize) -> Result<(), String> {
    let db = Lsm::open(dir.join("db")).map_err(|e| format!("the database does not open: {e}"))?;
    let mut found = Vec::new();
    for (k, v) in db.scan(..).map_err(|e| format!("the scan fails: {e}"))? {
        let k = <[u8; 8]>::try_from(k.as_slice()).map_err(|_| "a key is not 8 bytes".to_owned())?;
        found.push((u64::from_be_bytes(k), v));
    }
    db.close().map_err(text)?;
    judge(acked, &found)
}
