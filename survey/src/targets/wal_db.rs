//! wal-db: a segmented log, small segments so the workload rolls over
//! several times.

use std::path::Path;

use wal_db::Wal;

use super::Target;
use crate::common::{Load, Mode, Verdict, drive, judge_log, text};

/// Small enough that sixteen records fill several segments.
const SEGMENT: u64 = 16 * 1024;

pub const TARGET: Target = Target {
    id: "wal-db",
    name: "wal-db",
    packages: &["wal-db"],
    also: None,
    known: None,
    durable_by: "`append_and_sync` (segmented log, 16 KiB segments)",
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
    let wal = Wal::open_segmented(dir.join("log"), SEGMENT).map_err(text)?;
    for n in 0..load.len() {
        let _ = wal.append_and_sync(&load.bytes(n)).map_err(text)?;
        ack(n);
    }
    Ok(())
}

fn check(load: Load, dir: &Path, acked: usize) -> Result<(), String> {
    let wal = Wal::open_segmented(dir.join("log"), SEGMENT)
        .map_err(|e| format!("the log does not open: {e}"))?;
    let mut found = Vec::new();
    for record in wal.iter().map_err(text)? {
        let data = record
            .map_err(|e| format!("a record does not read: {e}"))?
            .into_data();
        found.push(data);
    }
    // A log has no keys: the position is the record number, and the rule
    // compares each record's bytes with the ones written at that position.
    judge_log(load, acked, &found)
}
