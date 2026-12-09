//! lsm-db with its `durability` feature: one put or delete per step. The
//! larger workload flushes the write buffer to a run half-way.

use std::path::Path;

use lsm_db::Lsm;

use super::Target;
use crate::common::{Load, Mode, Step, Verdict, drive, judge_keys, key, text};

pub const TARGET: Target = Target {
    id: "lsm-db",
    name: "lsm-db",
    packages: &["lsm-db"],
    also: None,
    known: None,
    durable_by: "`Lsm::put` (feature `durability`)",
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
    let db = Lsm::open(dir.join("db")).map_err(text)?;
    for n in 0..load.len() {
        if load.housekeeping() == Some(n) {
            db.flush().map_err(text)?;
        }
        match load.step(n) {
            Step::Put { key: k, value } => db.put(key(k), value).map_err(text)?,
            Step::Delete { key: k } => db.delete(key(k)).map_err(text)?,
        }
        ack(n);
    }
    db.close().map_err(text)
}

fn check(load: Load, dir: &Path, acked: usize) -> Result<(), String> {
    let db = Lsm::open(dir.join("db")).map_err(|e| format!("the database does not open: {e}"))?;
    let mut found = Vec::new();
    for (k, v) in db.scan(..).map_err(|e| format!("the scan fails: {e}"))? {
        let k = <[u8; 8]>::try_from(k.as_slice()).map_err(|_| "a key is not 8 bytes".to_owned())?;
        found.push((u64::from_be_bytes(k), v));
    }
    db.close().map_err(text)?;
    judge_keys(load, acked, &found)
}
