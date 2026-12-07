//! wal-db: a segmented log, small segments so the workload rolls over
//! several times.

use std::path::Path;

use wal_db::Wal;

use super::Target;
use crate::common::{Mode, RECORDS, Verdict, drive, judge, payload, text};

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

fn run(mode: &Mode) -> Verdict {
    drive(mode, workload, check)
}

fn workload(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let wal = Wal::open_segmented(dir.join("log"), SEGMENT).map_err(text)?;
    for i in 0..RECORDS {
        let _ = wal.append_and_sync(&payload(i)).map_err(text)?;
        ack(i);
    }
    Ok(())
}

fn check(dir: &Path, acked: usize) -> Result<(), String> {
    let wal = Wal::open_segmented(dir.join("log"), SEGMENT)
        .map_err(|e| format!("the log does not open: {e}"))?;
    let mut found = Vec::new();
    for record in wal.iter().map_err(text)? {
        let data = record
            .map_err(|e| format!("a record does not read: {e}"))?
            .into_data();
        found.push((found.len() as u64, data));
    }
    // A log has no keys: the position is the record number, and `judge`
    // compares each record's bytes with the ones written at that position.
    judge(acked, &found)
}
