//! sled 0.34.7: one insert per record, then `flush()`.
//!
//! This one fails, and docs/SURVEY.md says how and why: on Linux `flush()`
//! in this version returns before anything is fsynced. That is a known, open
//! report against sled (spacejam/sled#1452), not something found here.

use std::path::Path;

use super::Target;
use crate::common::{Mode, RECORDS, Verdict, drive, judge, key, payload, text};

pub const TARGET: Target = Target {
    id: "sled",
    name: "sled",
    packages: &["sled"],
    also: None,
    known: Some("on Linux, flush() returns before anything is fsynced"),
    durable_by: "`Db::flush()`",
    run,
};

fn run(mode: &Mode) -> Verdict {
    drive(mode, workload, check)
}

fn workload(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let db = sled::open(dir.join("db")).map_err(text)?;
    for i in 0..RECORDS {
        let _ = db.insert(key(i), payload(i)).map_err(text)?;
        let _ = db.flush().map_err(text)?;
        ack(i);
    }
    drop(db);
    Ok(())
}

fn check(dir: &Path, acked: usize) -> Result<(), String> {
    let db = sled::open(dir.join("db")).map_err(|e| format!("the database does not open: {e}"))?;
    let mut found = Vec::new();
    for item in db.iter() {
        let (k, v) = item.map_err(|e| format!("a record does not read: {e}"))?;
        let k = <[u8; 8]>::try_from(&*k).map_err(|_| "a key is not 8 bytes".to_owned())?;
        found.push((u64::from_be_bytes(k), v.to_vec()));
    }
    drop(db);
    judge(acked, &found)
}
