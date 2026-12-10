//! A sync that fails, against a segmented wal-db log, with a power cut tried
//! at every point after it.
//!
//! The workload makes the log and appends six records, syncing each. Once
//! the log is made and its first record is durable, one sync of the run is
//! made to fail: the next one in one run, the one after it in the next,
//! until every sync the run makes from there has failed once. When a call
//! fails, the caller does what wal-db's docs say to do: it stops, drops the
//! handle and opens the log again. Then it carries on in one of two ways:
//!
//! - **appending**: it goes on with the records the reopened log holds, and
//!   believes a record only when `append_and_sync` has returned `Ok` for it;
//! - **syncing first**: it calls `sync` on the reopened log, and when that
//!   returns `Ok` it believes every record the log holds.
//!
//! The model is told that a failed sync drops the blocks it was to write.
//! They stay readable, as they would from a page cache, and they are never
//! written: a later sync that returns `Ok` has not written them either.
//!
//! The check reopens the log on each crash state, with nothing failing, and
//! counts the records. Every record the caller was told is durable must be
//! there.
//!
//! The runner (`src/main.rs`) copies this file into a generated crate and
//! sets `CASE_RULES` to the name rules to run under.

use std::path::Path;

use outage::{Acks, Budget, Error, Model, Outage, Report, failpoint};
use wal_db::{SegmentedStore, Wal};

type Log = Wal<SegmentedStore>;

/// Record `i`: 40 to 939 bytes that say which record they are.
fn payload(i: u64) -> Vec<u8> {
    let len = 40 + (i * 197 % 900) as usize;
    let mut p: Vec<u8> = (0..len).map(|j| (i as usize * 131 + j * 7) as u8).collect();
    p[..8].copy_from_slice(&i.to_le_bytes());
    p
}

/// Small segments, so the six records roll over into a second and a third.
const SEGMENT: u64 = 2048;
const RECORDS: u64 = 6;

/// What the caller does once it has opened the log again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Appending,
    SyncingFirst,
}

impl Way {
    fn words(self) -> &'static str {
        match self {
            Way::Appending => "the caller opened the log again and went on appending",
            Way::SyncingFirst => "the caller opened the log again and synced it",
        }
    }
}

fn open(dir: &Path) -> Result<Log, String> {
    Wal::open_segmented(dir.join("log"), SEGMENT).map_err(|e| e.to_string())
}

/// How many records the log holds, each checked to be the one written.
fn count(wal: &Log) -> Result<u64, String> {
    let mut n = 0;
    for entry in wal.iter().map_err(|e| e.to_string())? {
        let data = entry.map_err(|e| e.to_string())?.into_data();
        if data != payload(n) {
            return Err(format!("record {n} is not the one written"));
        }
        n += 1;
    }
    Ok(n)
}

/// The rest of the workload, from an open log that holds one record. An
/// acknowledgement is a count: records 0 to n-1 are durable.
fn workload(way: Way, dir: &Path, log: Log, acks: &mut Acks<u64>) -> Result<(), String> {
    let mut failed = false;
    let mut wal = Some(log);
    // The record to append next.
    let mut next = 1;
    while next < RECORDS {
        let log = match wal.take() {
            Some(log) => log,
            // After the failure: the log is opened again, and the caller
            // goes on from the records it holds.
            None => {
                let log = open(dir).map_err(|e| format!("a second failure: {e}"))?;
                next = count(&log)?;
                if way == Way::SyncingFirst {
                    log.sync().map_err(|e| format!("a second failure: {e}"))?;
                    acks.push(next);
                }
                log
            }
        };
        match log.append_and_sync(&payload(next)) {
            Ok(_) => {
                next += 1;
                acks.push(next);
                wal = Some(log);
            }
            // The one failure of this run: stop, drop the handle, and open
            // the log again at the top of the loop.
            Err(_) if !failed => failed = true,
            Err(e) => return Err(format!("a second failure: {e}")),
        }
    }
    Ok(())
}

/// One run with sync number `nth` failing. Returns the verdict and whether
/// the run made that many syncs at all.
fn run(model: Model, way: Way, nth: u64) -> (Result<Report, Error>, bool) {
    let hits = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let seen = std::rc::Rc::clone(&hits);
    let result = Outage::new()
        .model(model.failed_sync_drops(true))
        // Every state of the model, and every second crash during the
        // recovery that reopening does.
        .budget(Budget::exhaustive())
        .recovery(Budget::exhaustive())
        .run(
            move |dir: &Path, acks: &mut Acks<u64>| -> Result<(), String> {
                // The log is made, and its first record synced, with
                // nothing failing.
                let log = open(dir)?;
                let _ = log
                    .append_and_sync(&payload(0))
                    .map_err(|e| e.to_string())?;
                acks.push(1);
                // From here on, sync number `nth` fails.
                let mut scope = failpoint::scope();
                let _ = scope.arm(
                    "outage.fs.sync",
                    failpoint::When::Nth(nth),
                    failpoint::Action::Error(std::io::ErrorKind::Other),
                );
                let outcome = workload(way, dir, log, acks);
                seen.set(scope.hits("outage.fs.sync"));
                outcome
            },
            |dir: &Path, acked: &[u64]| -> Result<(), String> {
                let wal = open(dir).map_err(|e| format!("the log does not open: {e}"))?;
                let found = count(&wal)?;
                let want = acked.last().copied().unwrap_or(0);
                if found < want {
                    return Err(format!(
                        "{want} records were acknowledged and {found} came back"
                    ));
                }
                Ok(())
            },
        );
    (result, hits.get() >= nth)
}

/// Every sync of the run failing once, under each way of carrying on. The
/// first failure ends it.
fn every_failing_sync(model: Model) -> Result<String, (String, String)> {
    let (mut runs, mut states, mut second) = (0u64, 0usize, 0usize);
    let mut every_state = true;
    for way in [Way::Appending, Way::SyncingFirst] {
        for nth in 1.. {
            let (result, reached) = run(model, way, nth);
            if !reached {
                // The run makes fewer syncs than this: every one has failed.
                break;
            }
            match result {
                Ok(report) => {
                    runs += 1;
                    states += report.states_checked;
                    second += report.recovery_states_checked;
                    every_state &= report.exhaustive && report.recovery_exhaustive;
                }
                Err(Error::Failed(failure)) => {
                    return Err((
                        format!(
                            "sync {nth} of the run failed, {}: {}",
                            way.words(),
                            failure.message()
                        ),
                        failure.to_string(),
                    ));
                }
                Err(other) => panic!("outage could not judge the run: {other}"),
            }
        }
    }
    let covered = if every_state {
        "every state of the model"
    } else {
        "a budget cut the search short"
    };
    Ok(format!(
        "{runs} runs, one for each sync that can fail and each way of carrying on; \
         {states} crash states and {second} more after a second crash, {covered}"
    ))
}

/// Prints one `CASE|rule|PASS or FAIL|summary` line per rule for the runner,
/// and the whole report of a failure after it. Never fails by itself: which
/// outcome is expected depends on the wal-db version, and the runner knows.
#[test]
fn failed_sync() {
    let rules = std::env::var("CASE_RULES").unwrap_or_else(|_| "ordered".to_owned());
    for rule in rules.split(',') {
        let model = match rule {
            "strict" => Model::strict(),
            "ordered" => Model::ordered(),
            other => panic!("unknown rule {other}"),
        };
        match every_failing_sync(model) {
            Ok(summary) => println!("CASE|{rule}|PASS|{summary}"),
            Err((summary, report)) => {
                println!("CASE|{rule}|FAIL|{summary}");
                println!("REPORT-BEGIN|{rule}");
                print!("{report}");
                println!("REPORT-END|{rule}");
            }
        }
    }
}
