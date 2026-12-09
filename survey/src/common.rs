//! What every target shares: the records, the rule a reopened store is
//! judged by, and the two ways a target is run.

use std::path::{Path, PathBuf};

use outage::{Acks, Error, Outage, kernel::Kernel};

/// Records each workload writes, one at a time.
pub const RECORDS: u64 = 16;

/// Record `i`: 64 to 6,063 bytes that say which record they are. The longer
/// ones span more than one 4,096-byte block.
pub fn payload(i: u64) -> Vec<u8> {
    let len = 64 + (i * 1237 % 6000) as usize;
    let mut p: Vec<u8> = (0..len).map(|j| (i as usize * 131 + j * 7) as u8).collect();
    p[..8].copy_from_slice(&i.to_le_bytes());
    p
}

/// The key of record `i` for stores that order keys as bytes.
pub fn key(i: u64) -> [u8; 8] {
    i.to_be_bytes()
}

/// The rule. `found` is what the reopened store holds, in its own order, as
/// (record number, bytes); `acked` is how many records were acknowledged
/// before the power cut.
///
/// Every workload writes record 0, makes it durable the way the crate
/// documents, acknowledges it, and only then starts record 1. So after a
/// power cut the store must hold records 0 to `acked - 1` unchanged, and may
/// also hold record `acked` (it was being written, or was durable and not
/// yet acknowledged). Nothing else: no gap, no record out of order, no
/// record with other bytes.
pub fn judge(acked: usize, found: &[(u64, Vec<u8>)]) -> Result<(), String> {
    for (n, (i, bytes)) in found.iter().enumerate() {
        if *i != n as u64 {
            return Err(format!(
                "record {n} is missing: record {i} came back in its place"
            ));
        }
        if *bytes != payload(*i) {
            return Err(format!(
                "record {i} came back with {} bytes that are not the ones written",
                bytes.len()
            ));
        }
    }
    if found.len() < acked {
        Err(format!(
            "{acked} records were acknowledged and {} came back",
            found.len()
        ))
    } else if found.len() > acked + 1 {
        Err(format!(
            "{} records came back when at most {} had been started",
            found.len(),
            acked + 1
        ))
    } else {
        Ok(())
    }
}

/// How a target is run.
pub enum Mode {
    /// No power cut: the workload runs in a plain directory and the check
    /// runs once on what it left. Shows that the workload and the check
    /// agree before any crash state is tried.
    Dry(PathBuf),
    /// The kernel backend: a real file system on a `dm-log-writes` device.
    /// With `second`, the recovery each crash state triggers is cut too.
    Kernel { kernel: Kernel, second: bool },
}

/// What a run came to.
pub enum Verdict {
    /// Every state checked passed. Counts for the table.
    Pass {
        states: usize,
        /// States after a second power cut, during recovery.
        second: usize,
        crash_points: usize,
        entries: usize,
    },
    /// A crash state failed the check: its message and the whole report.
    Fail { message: String, report: String },
    /// The run did not reach a verdict.
    Error(String),
}

/// Runs one target. `workload` gets the directory and a function to call
/// with a record's number once that record is durable; `check` gets the
/// directory of a crash state and how many records were acknowledged.
pub fn drive<W, C>(mode: &Mode, workload: W, check: C) -> Verdict
where
    W: FnOnce(&Path, &mut dyn FnMut(u64)) -> Result<(), String>,
    C: Fn(&Path, usize) -> Result<(), String>,
{
    match mode {
        Mode::Dry(dir) => {
            let result = outage::dry_run(
                dir,
                |dir: &Path, acks: &mut Acks<u64>| workload(dir, &mut |i| acks.push(i)),
                |dir: &Path, acked: &[u64]| check(dir, acked.len()),
            );
            match result {
                Ok(pushed) if pushed as u64 == RECORDS => Verdict::Pass {
                    states: 1,
                    second: 0,
                    crash_points: 0,
                    entries: 0,
                },
                Ok(pushed) => Verdict::Error(format!(
                    "the workload acknowledged {pushed} of {RECORDS} records"
                )),
                Err(Error::CheckFailsWithoutCrash(message)) => Verdict::Fail {
                    report: message.clone(),
                    message,
                },
                Err(other) => Verdict::Error(other.to_string()),
            }
        }
        Mode::Kernel { kernel, second } => {
            let outage = if *second {
                Outage::new()
            } else {
                Outage::new().without_recovery_crashes()
            };
            let result = outage.kernel(kernel.clone()).run(
                |dir: &Path, acks: &mut Acks<u64>| workload(dir, &mut |i| acks.push(i)),
                |dir: &Path, acked: &[u64]| check(dir, acked.len()),
            );
            match result {
                Ok(report) => Verdict::Pass {
                    states: report.states_checked,
                    second: report.recovery_states_checked,
                    crash_points: report.crash_points,
                    entries: report.operations,
                },
                Err(Error::Failed(failure)) => Verdict::Fail {
                    message: failure.message().to_owned(),
                    report: failure.to_string(),
                },
                Err(other) => Verdict::Error(other.to_string()),
            }
        }
    }
}

/// An error as text, for workloads and checks.
pub fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}
