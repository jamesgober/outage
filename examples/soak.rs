//! Long seeded runs over the planted-bug stores.
//!
//! ```text
//! cargo run --release --example soak -- --seconds 600 --seed 1
//! ```
//!
//! Each round draws a workload size, a model and a budget from its seed and
//! runs every store of `examples/toys` under them, the careful version and
//! the one with the bug. Four things have to hold in every round, and the
//! program stops with the round's seed at the first that does not:
//!
//! - the careful store passes, whatever the model and the budget;
//! - the same run twice gives the same report or the same failure;
//! - a failure replays: `Outage::replay` with what the failure names fails
//!   again, at the same crash point;
//! - a run that checked every state under the rule that shows the bug did
//!   find it.
//!
//! A bounded run may miss a bug. The table at the end says how often each
//! was caught.

#![allow(clippy::print_stdout, clippy::print_stderr)]

mod toys;

use std::{
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

use outage::{Acks, Budget, Error, Model, Names, Outage, RecoveryCrash, Report};
use toys::{CellFlavor, FoldFlavor, Log, LogFlavor, PageFlavor, ShelfFlavor, Spool, SpoolFlavor};

/// A small generator: the soak only needs its draws to follow from the seed.
struct Draw(u64);

impl Draw {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[(self.next() % from.len() as u64) as usize]
    }
}

type Run = fn(u64, bool, &Outage) -> Result<Report, Error>;

/// One store: how to run it, and the models under which a run that checks
/// every state must find its bug.
struct Store {
    name: &'static str,
    run: Run,
    shows: fn(&Model) -> bool,
}

fn in_order(acked: &[u64], found: &[u64]) -> Result<(), String> {
    match acked
        .iter()
        .zip(found.iter().chain(std::iter::repeat(&0)))
        .find(|(a, f)| a != f)
    {
        None => Ok(()),
        Some((want, _)) => Err(format!(
            "value {want} was acknowledged and is gone: found {found:?}"
        )),
    }
}

fn log(steps: u64, flavor: LogFlavor, outage: &Outage) -> Result<Report, Error> {
    outage.run(
        move |dir: &Path, acks: &mut Acks<u64>| {
            let mut log = Log::create(dir, flavor)?;
            for value in 1..=steps {
                log.append(value)?;
                acks.push(value);
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[u64]| {
            let found = Log::recover(dir).map_err(|e| format!("the log does not open: {e}"))?;
            in_order(acked, &found)
        },
    )
}

fn log_without_fsync(steps: u64, bug: bool, outage: &Outage) -> Result<Report, Error> {
    let flavor = if bug {
        LogFlavor::NoFsync
    } else {
        LogFlavor::Careful
    };
    log(steps, flavor, outage)
}

fn log_without_directory_sync(steps: u64, bug: bool, outage: &Outage) -> Result<Report, Error> {
    let flavor = if bug {
        LogFlavor::NoDirSync
    } else {
        LogFlavor::Careful
    };
    log(steps, flavor, outage)
}

fn cell(steps: u64, bug: bool, outage: &Outage) -> Result<Report, Error> {
    let flavor = if bug {
        CellFlavor::RenameBeforeDataSync
    } else {
        CellFlavor::Careful
    };
    outage.run(
        move |dir: &Path, acks: &mut Acks<u64>| {
            for value in 1..=steps {
                toys::cell_put(dir, value, flavor)?;
                acks.push(value);
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[u64]| {
            let last = acked.last().copied().unwrap_or(0);
            match toys::cell_get(dir) {
                Ok(value) if value == last || value == last + 1 => Ok(()),
                Ok(value) => Err(format!("the cell holds {value}; {last} was acknowledged")),
                Err(e) => Err(format!(
                    "the cell is unreadable ({e}); {last} was acknowledged"
                )),
            }
        },
    )
}

fn page(steps: u64, bug: bool, outage: &Outage) -> Result<Report, Error> {
    let flavor = if bug {
        PageFlavor::InPlace
    } else {
        PageFlavor::Careful
    };
    outage.run(
        move |dir: &Path, acks: &mut Acks<u64>| {
            toys::page_create(dir)?;
            acks.push(0);
            for version in 1..=steps {
                toys::page_put(dir, version, flavor)?;
                acks.push(version);
            }
            std::io::Result::Ok(())
        },
        move |dir: &Path, acked: &[u64]| {
            let last = acked.last().copied().unwrap_or(0);
            let (version, whole) =
                toys::page_get(dir, flavor).map_err(|e| format!("the page does not open: {e}"))?;
            if !whole {
                return Err(format!(
                    "the page claims version {version} and holds parts of two versions"
                ));
            }
            if version != last && version != last + 1 {
                return Err(format!(
                    "the page holds version {version}; {last} was acknowledged"
                ));
            }
            Ok(())
        },
    )
}

fn fold(steps: u64, bug: bool, outage: &Outage) -> Result<Report, Error> {
    let flavor = if bug {
        FoldFlavor::TruncatesBeforeSync
    } else {
        FoldFlavor::Careful
    };
    outage.run(
        move |dir: &Path, acks: &mut Acks<u64>| {
            let mut journal = toys::fold_create(dir)?;
            for index in 0..steps {
                toys::fold_append(&mut journal, index, index + 100)?;
                acks.push(index + 100);
            }
            std::io::Result::Ok(())
        },
        move |dir: &Path, acked: &[u64]| {
            let found = toys::fold_open(dir, flavor)
                .map_err(|e| format!("the store does not open: {e}"))?;
            in_order(acked, &found)
        },
    )
}

fn shelf(steps: u64, bug: bool, outage: &Outage) -> Result<Report, Error> {
    let flavor = if bug {
        ShelfFlavor::OneDirSync
    } else {
        ShelfFlavor::Careful
    };
    outage.run(
        move |dir: &Path, acks: &mut Acks<u64>| {
            for generation in 0..steps {
                toys::shelf_put(dir, generation, 100 + generation, flavor)?;
                acks.push(100 + generation);
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[u64]| {
            let last = acked.last().copied().unwrap_or(0);
            match toys::shelf_get(dir).map_err(|e| format!("the shelf does not open: {e}"))? {
                Some(value) if value == last || value == last + 1 => Ok(()),
                Some(value) => Err(format!("the shelf holds {value}; {last} was acknowledged")),
                None => Err(format!(
                    "value {last} was acknowledged and no generation is left"
                )),
            }
        },
    )
}

/// Each acknowledgement is the list of contents the spool may have from
/// then on: one when nothing is in flight, two around an append or a reset.
fn spool(steps: u64, bug: bool, outage: &Outage) -> Result<Report, Error> {
    let flavor = if bug {
        SpoolFlavor::CutsAndRewrites
    } else {
        SpoolFlavor::Careful
    };
    outage.run(
        move |dir: &Path, acks: &mut Acks<Vec<Vec<u64>>>| {
            let mut spool = Spool::create(dir, flavor)?;
            let mut held: Vec<u64> = Vec::new();
            for round in 0..2u64 {
                for value in 1..=steps.min(4) {
                    let mut next = held.clone();
                    next.push(10 * round + value);
                    acks.push(vec![held.clone(), next.clone()]);
                    spool.append(10 * round + value)?;
                    held = next;
                    acks.push(vec![held.clone()]);
                }
                if round == 0 {
                    acks.push(vec![held.clone(), Vec::new()]);
                    spool.reset()?;
                    held.clear();
                    acks.push(vec![held.clone()]);
                }
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[Vec<Vec<u64>>]| {
            let found = Spool::recover(dir).map_err(|e| format!("the spool does not open: {e}"))?;
            match acked.last() {
                Some(allowed) if !allowed.contains(&found) => Err(format!(
                    "the spool holds {found:?}; it may hold {allowed:?}"
                )),
                _ => Ok(()),
            }
        },
    )
}

const STORES: &[Store] = &[
    Store {
        name: "log, no fsync",
        run: log_without_fsync,
        shows: |_| true,
    },
    Store {
        name: "log, no directory sync",
        run: log_without_directory_sync,
        shows: |m| m.names() == Names::Strict,
    },
    Store {
        name: "cell, rename before the data sync",
        run: cell,
        shows: |m| m.names() == Names::Strict,
    },
    Store {
        name: "page, overwritten in place",
        run: page,
        shows: |m| m.block_size() == 512,
    },
    Store {
        name: "fold, journal emptied before the sync",
        run: fold,
        shows: |m| m.names() == Names::Strict,
    },
    Store {
        name: "shelf, one directory sync for two changes",
        run: shelf,
        shows: |m| m.names() == Names::Unordered,
    },
    Store {
        name: "spool, cut and written again",
        run: spool,
        shows: |m| m.stale_bytes() && m.names() == Names::Strict,
    },
];

/// What a run came to, as text: two runs agree when this is equal.
fn outcome(result: &Result<Report, Error>) -> String {
    match result {
        Ok(report) => format!("passed: {report}"),
        Err(error) => error.to_string(),
    }
}

#[derive(Default, Clone, Copy)]
struct Tally {
    runs: u64,
    caught: u64,
    shown: u64,
    shown_caught: u64,
    states: u64,
}

struct Round {
    seed: u64,
    steps: u64,
    model: Model,
    budget: Budget,
    recovery: Budget,
}

impl Round {
    fn draw(seed: u64) -> Self {
        let mut draw = Draw(seed);
        let steps = 2 + draw.next() % 7;
        let model = match draw.next() % 3 {
            0 => Model::strict(),
            1 => Model::ordered(),
            _ => Model::unordered(),
        }
        .block(draw.pick(&[512, 1024, 4096]))
        .stale(draw.next() % 2 == 0);
        let budget = Budget::new(draw.pick(&[2, 8, 64, 1024]), draw.pick(&[50, 500, 20_000]));
        let recovery = Budget::new(draw.pick(&[2, 16]), draw.pick(&[100, 5_000]));
        Self {
            seed,
            steps,
            model,
            budget,
            recovery,
        }
    }

    fn outage(&self) -> Outage {
        Outage::new()
            .model(self.model.clone())
            .budget(self.budget)
            .recovery(self.recovery)
            .seed(self.seed)
    }

    fn describe(&self) -> String {
        format!(
            "seed {}: {} steps, {:?}, {:?}, recovery {:?}",
            self.seed, self.steps, self.model, self.budget, self.recovery
        )
    }
}

fn round(round: &Round, tallies: &mut [Tally]) -> Result<(), String> {
    let outage = round.outage();
    for (store, tally) in STORES.iter().zip(tallies.iter_mut()) {
        let name = store.name;
        // The careful store passes under every model and budget.
        match (store.run)(round.steps, false, &outage) {
            Ok(report) => tally.states += report.states_checked as u64,
            Err(error) => return Err(format!("{name}: the careful store did not pass\n{error}")),
        }
        // The store with the bug: the same run twice is the same run.
        let first = (store.run)(round.steps, true, &outage);
        let second = (store.run)(round.steps, true, &outage);
        if outcome(&first) != outcome(&second) {
            return Err(format!(
                "{name}: two runs of one seed differ\n-- first\n{}\n-- second\n{}",
                outcome(&first),
                outcome(&second)
            ));
        }
        tally.runs += 1;
        let shows = (store.shows)(&round.model);
        tally.shown += u64::from(shows);
        match &first {
            Ok(report) => {
                tally.states += report.states_checked as u64;
                if shows && report.exhaustive && report.recovery_exhaustive {
                    return Err(format!(
                        "{name}: every state was checked under a rule that shows the bug, \
                         and the bug was not found\n{report}"
                    ));
                }
            }
            Err(Error::Failed(failure)) => {
                tally.caught += 1;
                tally.shown_caught += u64::from(shows);
                let Some(replay) = failure.replay() else {
                    return Err(format!(
                        "{name}: a failure names no state to replay\n{failure}"
                    ));
                };
                // The replay is the state as it was first found. The failure
                // printed is that state reduced, so the two can differ in
                // what was lost and in what the check said: the crash
                // points are what they share.
                match (store.run)(round.steps, true, &outage.clone().replay(replay)) {
                    Err(Error::Failed(again))
                        if again.point() == failure.point()
                            && again.during_recovery().map(RecoveryCrash::point)
                                == failure.during_recovery().map(RecoveryCrash::point) => {}
                    other => {
                        return Err(format!(
                            "{name}: {replay} did not give a failure at the same crash point\n\
                             -- the failure\n{failure}\n-- its replay\n{}",
                            outcome(&other)
                        ));
                    }
                }
            }
            Err(other) => return Err(format!("{name}: the run reached no verdict: {other}")),
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |flag: &str, default: u64| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let seconds = value("--seconds", 60);
    let first = value("--seed", 1);
    let most = value("--rounds", u64::MAX);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut tallies = vec![Tally::default(); STORES.len()];
    let mut rounds = 0u64;
    while Instant::now() < deadline && rounds < most {
        let this = Round::draw(first.wrapping_add(rounds));
        if let Err(what) = round(&this, &mut tallies) {
            eprintln!(
                "soak: FAILED in round {}\n{}\n{what}",
                rounds + 1,
                this.describe()
            );
            return ExitCode::FAILURE;
        }
        rounds += 1;
    }
    println!(
        "{rounds} rounds from seed {first}; every careful store passed, every run was \
         repeatable, every failure replayed"
    );
    println!(
        "| Store with the bug | Runs | Caught | Under a rule that shows it | States checked |"
    );
    println!("|---|---|---|---|---|");
    for (store, t) in STORES.iter().zip(&tallies) {
        println!(
            "| {} | {} | {} | {} of {} | {} |",
            store.name, t.runs, t.caught, t.shown_caught, t.shown, t.states
        );
    }
    ExitCode::SUCCESS
}
