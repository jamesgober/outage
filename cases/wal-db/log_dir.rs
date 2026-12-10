//! The directories a segmented wal-db log's open makes, with a power cut
//! tried at every point.
//!
//! A new directory's name is kept in the directory that holds it, and under
//! the strict rule it is durable only once that directory has been synced.
//! A record in a log is no more durable than the path to it.
//!
//! Two workloads, each one run:
//!
//! - **an open that failed**: the first open makes the log directory, and
//!   its first sync is made to fail, so the open returns an error. The
//!   caller opens again, which works, and appends three records, syncing
//!   each;
//! - **a directory made above the log**: the log is opened at `data/log`
//!   with `data` missing, so the open makes both. Nothing fails. Three
//!   records are appended, each synced.
//!
//! The check reopens the log on each crash state, with nothing failing, and
//! counts the records. Every record the caller was told is durable must be
//! there.
//!
//! The runner (`src/main.rs`) copies this file into a generated crate and
//! sets `CASE_RULES` to the name rules to run under.

use std::path::{Path, PathBuf};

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

const SEGMENT: u64 = 2048;
const RECORDS: u64 = 3;

/// Which of the two workloads a run is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    AnOpenThatFailed,
    ADirectoryAbove,
}

impl Way {
    fn words(self) -> &'static str {
        match self {
            Way::AnOpenThatFailed => "the first open failed and the caller opened again",
            Way::ADirectoryAbove => "the open made a directory above the log",
        }
    }

    /// Where the log is, under the run's directory.
    fn log(self, dir: &Path) -> PathBuf {
        match self {
            Way::AnOpenThatFailed => dir.join("log"),
            Way::ADirectoryAbove => dir.join("data").join("log"),
        }
    }
}

fn open(way: Way, dir: &Path) -> Result<Log, String> {
    Wal::open_segmented(way.log(dir), SEGMENT).map_err(|e| e.to_string())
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

/// An open whose first sync fails. It has made the log directory by then.
fn an_open_that_fails(way: Way, dir: &Path) -> Result<(), String> {
    let mut scope = failpoint::scope();
    let _ = scope.arm(
        "outage.fs.sync",
        failpoint::When::Nth(1),
        failpoint::Action::Error(std::io::ErrorKind::Other),
    );
    match open(way, dir) {
        Ok(_) => Err("the first open was to fail".to_owned()),
        Err(_) => Ok(()),
    }
}

/// One run of one workload. An acknowledgement is a count: records 0 to n-1
/// are durable.
fn run(model: Model, way: Way) -> Result<Report, Error> {
    Outage::new()
        .model(model)
        // Every state of the model, and every second crash during the
        // recovery that reopening does.
        .budget(Budget::exhaustive())
        .recovery(Budget::exhaustive())
        .run(
            move |dir: &Path, acks: &mut Acks<u64>| -> Result<(), String> {
                if way == Way::AnOpenThatFailed {
                    an_open_that_fails(way, dir)?;
                }
                let log = open(way, dir)?;
                for i in 0..RECORDS {
                    let _ = log
                        .append_and_sync(&payload(i))
                        .map_err(|e| e.to_string())?;
                    acks.push(i + 1);
                }
                Ok(())
            },
            move |dir: &Path, acked: &[u64]| -> Result<(), String> {
                let wal = open(way, dir).map_err(|e| format!("the log does not open: {e}"))?;
                let found = count(&wal)?;
                let want = acked.last().copied().unwrap_or(0);
                if found < want {
                    let acknowledged = if want == 1 {
                        "1 record was".to_owned()
                    } else {
                        format!("{want} records were")
                    };
                    return Err(format!("{acknowledged} acknowledged and {found} came back"));
                }
                Ok(())
            },
        )
}

/// Both workloads. Each one that fails is in the summary, with its report.
fn both_workloads(model: Model) -> Result<String, (String, String)> {
    let (mut states, mut second) = (0usize, 0usize);
    let mut every_state = true;
    let mut failed: Vec<String> = Vec::new();
    let mut reports = String::new();
    for way in [Way::AnOpenThatFailed, Way::ADirectoryAbove] {
        match run(model, way) {
            Ok(report) => {
                states += report.states_checked;
                second += report.recovery_states_checked;
                every_state &= report.exhaustive && report.recovery_exhaustive;
            }
            Err(Error::Failed(failure)) => {
                failed.push(format!("{}: {}", way.words(), failure.message()));
                reports.push_str(&format!("{}:\n{failure}\n", way.words()));
            }
            Err(other) => panic!("outage could not judge the run: {other}"),
        }
    }
    if !failed.is_empty() {
        return Err((failed.join("; "), reports));
    }
    let covered = if every_state {
        "every state of the model"
    } else {
        "a budget cut the search short"
    };
    Ok(format!(
        "2 runs, an open that failed and a directory made above the log; \
         {states} crash states and {second} more after a second crash, {covered}"
    ))
}

/// Prints one `CASE|rule|PASS or FAIL|summary` line per rule for the runner,
/// and the whole report of a failure after it. Never fails by itself: which
/// outcome is expected depends on the wal-db version, and the runner knows.
#[test]
fn log_dir() {
    let rules = std::env::var("CASE_RULES").unwrap_or_else(|_| "strict".to_owned());
    for rule in rules.split(',') {
        let model = match rule {
            "strict" => Model::strict(),
            "ordered" => Model::ordered(),
            other => panic!("unknown rule {other}"),
        };
        match both_workloads(model) {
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
