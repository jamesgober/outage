//! emdb: one insert or removal per step, then `flush()`. The larger
//! workload compacts the file half-way.

use std::path::Path;

use emdb::Emdb;

use super::Target;
use crate::common::{Load, Mode, Step, Verdict, drive, judge_keys, key, text};

pub const TARGET: Target = Target {
    id: "emdb",
    name: "emdb",
    packages: &["emdb"],
    also: None,
    known: None,
    durable_by: "`Emdb::flush()`",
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
    let db = Emdb::builder()
        .path(dir.join("survey.emdb"))
        .build()
        .map_err(text)?;
    for n in 0..load.len() {
        if load.housekeeping() == Some(n) {
            db.compact().map_err(text)?;
        }
        match load.step(n) {
            Step::Put { key: k, value } => db.insert(key(k), value).map_err(text)?,
            Step::Delete { key: k } => drop(db.remove(key(k)).map_err(text)?),
        }
        db.flush().map_err(text)?;
        ack(n);
    }
    drop(db);
    Ok(())
}

fn check(load: Load, dir: &Path, acked: usize) -> Result<(), String> {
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
    judge_keys(load, acked, &found)
}
