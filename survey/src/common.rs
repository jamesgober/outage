//! What every target shares: the two workloads, the rules a reopened store
//! is judged by, and the two ways a target is run.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use outage::{
    Acks, Budget, Error, Outage,
    kernel::{Fault, Kernel},
};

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

/// Which workload a target runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Load {
    /// `RECORDS` records, written once each. The table in docs/SURVEY.md.
    Plain,
    /// `STEPS` steps over `KEYS` keys: values written, written again and
    /// deleted, some of them large, and the crate's own housekeeping run
    /// half-way where it has a call for it.
    Churn,
}

impl Load {
    pub fn name(self) -> &'static str {
        match self {
            Load::Plain => "plain",
            Load::Churn => "churn",
        }
    }

    pub fn parse(name: &str) -> Result<Load, String> {
        match name {
            "plain" => Ok(Load::Plain),
            "churn" => Ok(Load::Churn),
            other => Err(format!("unknown workload {other:?}: plain or churn")),
        }
    }

    /// How many acknowledgements a whole run of this workload pushes.
    pub fn len(self) -> u64 {
        match self {
            Load::Plain => RECORDS,
            Load::Churn => STEPS,
        }
    }

    /// The step before which a target runs its housekeeping, if it has any.
    pub fn housekeeping(self) -> Option<u64> {
        match self {
            Load::Plain => None,
            Load::Churn => Some(STEPS / 2),
        }
    }

    /// The bytes step `n` writes: of a log, the record at position `n`.
    pub fn bytes(self, n: u64) -> Vec<u8> {
        match self {
            Load::Plain => payload(n),
            Load::Churn => value(n),
        }
    }

    /// Step `n` of this workload on a store with keys.
    pub fn step(self, n: u64) -> Step {
        match self {
            Load::Plain => Step::Put {
                key: n,
                value: payload(n),
            },
            // Every sixth step deletes the key written two steps before,
            // which no step in between touches.
            Load::Churn if n % 6 == 5 => Step::Delete {
                key: churn_key(n - 2),
            },
            Load::Churn => Step::Put {
                key: churn_key(n),
                value: value(n),
            },
        }
    }
}

/// Steps of the larger workload.
pub const STEPS: u64 = 96;

/// Keys the larger workload writes to.
pub const KEYS: u64 = 24;

/// One step on a store with keys.
pub enum Step {
    Put { key: u64, value: Vec<u8> },
    Delete { key: u64 },
}

fn churn_key(n: u64) -> u64 {
    (n * 7 + n / 5) % KEYS
}

/// What step `n` of the larger workload writes: 64 to 6,063 bytes, and
/// every eighth step 40,000 to 48,999, that say which step wrote them.
pub fn value(n: u64) -> Vec<u8> {
    let len = if n % 8 == 3 {
        40_000 + (n * 977 % 9_000) as usize
    } else {
        64 + (n * 1237 % 6000) as usize
    };
    let mut v: Vec<u8> = (0..len)
        .map(|j| (n as usize * 113 + j * 11) as u8)
        .collect();
    v[..8].copy_from_slice(&(n | 1 << 40).to_le_bytes());
    v
}

/// What a store with keys holds after the first `steps` steps of the larger
/// workload.
fn held(steps: u64) -> BTreeMap<u64, Vec<u8>> {
    let mut map = BTreeMap::new();
    for n in 0..steps.min(STEPS) {
        match Load::Churn.step(n) {
            Step::Put { key, value } => drop(map.insert(key, value)),
            Step::Delete { key } => drop(map.remove(&key)),
        }
    }
    map
}

/// Which step wrote these bytes, if any did.
fn written_by(bytes: &[u8]) -> Option<u64> {
    let head = <[u8; 8]>::try_from(bytes.get(..8)?).ok()?;
    let n = u64::from_le_bytes(head) ^ (1 << 40);
    (n < STEPS && value(n) == bytes).then_some(n)
}

/// The rule for a store with keys, either workload. `found` is every key
/// the reopened store holds with its value; `acked` is how many steps were
/// acknowledged before the power cut.
///
/// Each step is made durable and acknowledged before the next starts. So
/// the store must hold exactly what the acknowledged steps left, or that
/// with the one step after them applied. Nothing else.
pub fn judge_keys(load: Load, acked: usize, found: &[(u64, Vec<u8>)]) -> Result<(), String> {
    if load == Load::Plain {
        return judge(acked, found);
    }
    let mut got = BTreeMap::new();
    for (key, value) in found {
        if got.insert(*key, value.clone()).is_some() {
            return Err(format!("key {key} came back twice"));
        }
    }
    let acked = acked as u64;
    let want = held(acked);
    if got == want || got == held(acked + 1) {
        return Ok(());
    }
    // Say what is wrong with the first key that is, against what was
    // acknowledged. The step that was running may have changed one key.
    let running = match (acked < STEPS).then(|| Load::Churn.step(acked)) {
        Some(Step::Put { key, .. } | Step::Delete { key }) => Some(key),
        None => None,
    };
    let after = held(acked + 1);
    for key in 0..KEYS.max(got.keys().next_back().map_or(0, |k| k + 1)) {
        let (have, was) = (got.get(&key), want.get(&key));
        if have == was || (running == Some(key) && have == after.get(&key)) {
            continue;
        }
        let holds = |bytes: &Vec<u8>| match written_by(bytes) {
            Some(n) => format!("what step {n} wrote"),
            None => format!("{} bytes that no step wrote", bytes.len()),
        };
        let step_of = |bytes: &Vec<u8>| written_by(bytes).unwrap_or(u64::MAX);
        return Err(match (have, was) {
            (None, Some(was)) => format!(
                "key {key} is gone: step {} wrote it and was acknowledged ({acked} steps were)",
                step_of(was)
            ),
            (Some(have), None) => format!(
                "key {key} holds {}; after the {acked} acknowledged steps it has no value",
                holds(have)
            ),
            (Some(have), Some(was)) => format!(
                "key {key} holds {}; step {} wrote it last and was acknowledged ({acked} steps were)",
                holds(have),
                step_of(was)
            ),
            (None, None) => continue,
        });
    }
    Err(format!(
        "the store holds neither what {acked} acknowledged steps left nor that with the next step"
    ))
}

/// The rule for a log, either workload: `found` is the records it holds, in
/// its order. Record `n` must be the bytes step `n` wrote; every
/// acknowledged record is there, and at most the one after them.
pub fn judge_log(load: Load, acked: usize, found: &[Vec<u8>]) -> Result<(), String> {
    if load == Load::Plain {
        let found: Vec<(u64, Vec<u8>)> = found
            .iter()
            .enumerate()
            .map(|(n, bytes)| (n as u64, bytes.clone()))
            .collect();
        return judge(acked, &found);
    }
    for (n, bytes) in found.iter().enumerate() {
        if *bytes != value(n as u64) {
            return Err(match written_by(bytes) {
                Some(other) => format!("record {n} is missing: record {other} is in its place"),
                None => format!(
                    "record {n} came back with {} bytes that are not the ones written",
                    bytes.len()
                ),
            });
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
    /// With `faults`, the workload is run once for every so many
    /// acknowledgements, on a device that fails right after that one.
    Kernel {
        kernel: Kernel,
        second: bool,
        faults: Option<usize>,
    },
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
pub fn drive<W, C>(mode: &Mode, load: Load, workload: W, check: C) -> Verdict
where
    W: Fn(&Path, &mut dyn FnMut(u64)) -> Result<(), String>,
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
                Ok(pushed) if pushed as u64 == load.len() => Verdict::Pass {
                    states: 1,
                    second: 0,
                    crash_points: 0,
                    entries: 0,
                },
                Ok(pushed) => Verdict::Error(format!(
                    "the workload acknowledged {pushed} of {} steps",
                    load.len()
                )),
                Err(Error::CheckFailsWithoutCrash(message)) => Verdict::Fail {
                    report: message.clone(),
                    message,
                },
                Err(other) => Verdict::Error(other.to_string()),
            }
        }
        Mode::Kernel {
            kernel,
            second,
            faults: Some(step),
        } => {
            // A store on a device that fails may return errors and must not
            // acknowledge what it could not make durable. One run for each
            // acknowledgement the device fails after, first with every write
            // and flush failing, then with every request.
            type Make = fn(usize) -> Fault;
            let kinds: [(&str, Make); 2] = [
                ("every write and flush fails", Fault::writes),
                ("every request fails", Fault::everything),
            ];
            let (mut states, mut after_second, mut points, mut entries) = (0, 0, 0, 0);
            for (what, make) in kinds {
                for after in (1..=load.len() as usize).step_by((*step).max(1)) {
                    let outage = if *second {
                        Outage::new().recovery(Budget::new(8, 40))
                    } else {
                        Outage::new().without_recovery_crashes()
                    };
                    let result = outage.kernel(kernel.clone().fault(make(after))).run(
                        |dir: &Path, acks: &mut Acks<u64>| workload(dir, &mut |i| acks.push(i)),
                        |dir: &Path, acked: &[u64]| check(dir, acked.len()),
                    );
                    match result {
                        Ok(report) => {
                            states += report.states_checked;
                            after_second += report.recovery_states_checked;
                            points += report.crash_points;
                            entries += report.operations;
                        }
                        Err(Error::Failed(failure)) => {
                            let at = format!("{what} after acknowledgement {after}");
                            return Verdict::Fail {
                                message: format!("{at}: {}", failure.message()),
                                report: format!("{at}\n{failure}"),
                            };
                        }
                        Err(other) => {
                            return Verdict::Error(format!(
                                "{what} after acknowledgement {after}: {other}"
                            ));
                        }
                    }
                }
            }
            Verdict::Pass {
                states,
                second: after_second,
                crash_points: points,
                entries,
            }
        }
        Mode::Kernel {
            kernel,
            second,
            faults: None,
        } => {
            let outage = match (second, load) {
                (false, _) => Outage::new().without_recovery_crashes(),
                (true, Load::Plain) => Outage::new(),
                (true, Load::Churn) => Outage::new().recovery(Budget::new(8, 1_000)),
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
