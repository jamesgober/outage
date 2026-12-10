//! Runs outage's kernel backend against published storage crates.
//!
//! ```text
//! survey list
//! survey dry [--load plain|churn] [TARGET...]
//! survey kernel --fs ext4|xfs --work DIR --mount DIR [--load plain|churn]
//!               [--tears N] [--second-crash] [--faults STEP]
//!               [--show-failures | --failures FILE] [TARGET...]
//! ```
//!
//! `plain` is sixteen records written once each. `churn` is the larger
//! workload: values written, written again and deleted, with the crate's
//! housekeeping run half-way.
//!
//! Without `--tears` and `--second-crash` a run is the one docs/SURVEY.md
//! tabulates: every write whole or absent, one power cut. `--tears N` also
//! cuts each write short at up to N block boundaries, and `--second-crash`
//! cuts the recovery each crash state triggers. `--faults STEP` is another
//! run altogether: the workload once for every STEPth acknowledgement, on a
//! device that fails right after it, first every write and flush and then
//! every request. A store there may return errors; it must not acknowledge
//! what it could not make durable.
//!
//! `kernel` needs Linux, root or passwordless `sudo`, and the
//! `dm-log-writes` module. Each target runs in a process of its own, one
//! after another: a store that leaves a thread behind cannot hold the next
//! one's file system busy, and a crash in one does not end the run.
//!
//! When a target fails its check, this program prints only that one did,
//! unless `--show-failures` is given; `--failures FILE` writes the whole
//! result to a file instead. docs/SURVEY.md says why.

mod common;
mod targets;

use std::{
    env,
    path::PathBuf,
    process::{Command, ExitCode},
};

use common::{Load, Mode, Verdict};
use outage::kernel::{FileSystem, Kernel};
use targets::{TARGETS, Target};

/// This crate's lock file: the exact version of everything that was built.
const LOCK: &str = include_str!("../Cargo.lock");

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("list") => list(),
        Some("dry") => dry(&args[1..]),
        Some("kernel") => kernel(&args[1..]),
        // One target, in this process. What `dry` and `kernel` start.
        Some("one") => one(&args[1..]),
        _ => Err(
            "usage: survey list | dry [--load plain|churn] [TARGET...] | \
             kernel --fs ext4|xfs --work DIR --mount DIR [--load plain|churn] \
             [--tears N] [--second-crash] [--faults STEP] \
             [--show-failures | --failures FILE] [TARGET...]"
                .to_owned(),
        ),
    };
    match outcome {
        Ok(code) => code,
        Err(message) => {
            eprintln!("survey: {message}");
            ExitCode::from(2)
        }
    }
}

/// How the targets of one invocation are run.
enum Run {
    Dry,
    Kernel {
        fs: String,
        work: String,
        mount: String,
        show_failures: bool,
        /// Where the whole result goes when a failure keeps it from being
        /// printed.
        failures: Option<String>,
        /// Block boundaries each write is also cut at.
        tears: usize,
        /// Whether recovery is cut by a second power cut.
        second: bool,
        /// A device that fails after every so many acknowledgements.
        faults: Option<usize>,
    },
}

fn list() -> Result<ExitCode, String> {
    for target in TARGETS {
        println!(
            "{:<16} {:<34} {}",
            target.id,
            versions(target),
            target.durable_by
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn dry(args: &[String]) -> Result<ExitCode, String> {
    let mut load = Load::Plain;
    let mut names = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--load" => load = Load::parse(args.next().map_or("", String::as_str))?,
            other => names.push(other.to_owned()),
        }
    }
    all(&Run::Dry, load, &names)
}

fn kernel(args: &[String]) -> Result<ExitCode, String> {
    let (mut fs, mut work, mut mount, mut show_failures) = (None, None, None, false);
    let mut failures = None;
    let mut load = Load::Plain;
    let (mut tears, mut second) = (0, false);
    let mut faults = None;
    let mut names = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tears" => {
                tears = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or("--tears takes a number")?;
            }
            "--second-crash" => second = true,
            "--faults" => {
                faults = Some(
                    args.next()
                        .and_then(|n| n.parse().ok())
                        .filter(|n| *n > 0)
                        .ok_or("--faults takes a step of 1 or more")?,
                );
            }
            "--fs" => fs = args.next().cloned(),
            "--work" => work = args.next().cloned(),
            "--mount" => mount = args.next().cloned(),
            "--show-failures" => show_failures = true,
            "--failures" => failures = args.next().cloned(),
            "--load" => load = Load::parse(args.next().map_or("", String::as_str))?,
            other => names.push(other.to_owned()),
        }
    }
    let run = Run::Kernel {
        fs: fs.ok_or("--fs ext4|xfs is missing")?,
        work: work.ok_or("--work DIR is missing")?,
        mount: mount.ok_or("--mount DIR is missing")?,
        show_failures,
        failures,
        tears,
        second,
        faults,
    };
    all(&run, load, &names)
}

/// Runs the named targets (all of them when none is named), each in a
/// process of its own, and prints the result.
fn all(run: &Run, load: Load, names: &[String]) -> Result<ExitCode, String> {
    let chosen: Vec<&Target> = if names.is_empty() {
        TARGETS.iter().collect()
    } else {
        names
            .iter()
            .map(|name| find(name))
            .collect::<Result<_, _>>()?
    };
    // A target whose plain workload is already known to fail is not given
    // the larger one: there is nothing more for it to show.
    let chosen: Vec<&Target> = chosen
        .into_iter()
        .filter(|t| load == Load::Plain || t.known.is_none())
        .collect();
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for target in &chosen {
        let mut command = Command::new(&exe);
        let _ = command.arg("one").arg(target.id).arg(load.name());
        match run {
            Run::Dry => {
                let _ = command.arg("dry");
            }
            Run::Kernel {
                fs,
                work,
                mount,
                tears,
                second,
                faults,
                ..
            } => {
                let _ = command.args(["kernel", fs, work, mount]);
                let _ = command.arg(tears.to_string()).arg(second.to_string());
                let _ = command.arg(faults.unwrap_or(0).to_string());
            }
        }
        eprintln!("running a target ({} of {})", rows.len() + 1, chosen.len());
        let output = command.output().map_err(|e| e.to_string())?;
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        let verdict = match (parse(&text), run) {
            // On a device that fails, a store that panics or never returns
            // is a result about the store, not about the run: it is kept
            // with the failures and out of the log.
            (
                Verdict::Error(e),
                Run::Kernel {
                    faults: Some(_), ..
                },
            ) => Verdict::Fail {
                message: format!("no verdict on a device that fails: {e}"),
                report: text.clone(),
            },
            (verdict, _) => verdict,
        };
        rows.push((*target, verdict));
    }

    // A failure docs/SURVEY.md already describes is printed like a pass: it
    // is public. Any other failure is new. With no power cut nothing is
    // expected to fail.
    let stated = |target: &Target| matches!(run, Run::Kernel { .. }) && target.known.is_some();
    let failed = rows
        .iter()
        .filter(|(t, v)| matches!(v, Verdict::Fail { .. }) && !stated(t))
        .count();
    let errors = rows
        .iter()
        .filter(|(_, v)| matches!(v, Verdict::Error(_)))
        .count();
    // A target the page says fails, and that passed: the page is out of date.
    let stale = rows
        .iter()
        .filter(|(t, v)| matches!(v, Verdict::Pass { .. }) && stated(t))
        .count();
    let passed = rows
        .iter()
        .filter(|(_, v)| matches!(v, Verdict::Pass { .. }))
        .count();
    let show_failures = match run {
        Run::Dry => true,
        Run::Kernel { show_failures, .. } => *show_failures,
    };
    let what = match run {
        Run::Dry => "no power cut, a plain directory".to_owned(),
        Run::Kernel {
            fs,
            second,
            faults: Some(step),
            ..
        } => format!(
            "{fs} on dm-log-writes, a device that fails after {}, {}",
            match step {
                1 => "each acknowledgement".to_owned(),
                n => format!("one acknowledgement in every {n}"),
            },
            if *second {
                "and a power cut during recovery"
            } else {
                "one power cut"
            }
        ),
        Run::Kernel {
            fs, tears, second, ..
        } => format!(
            "{fs} on dm-log-writes, {}, {}",
            match tears {
                0 => "whole writes".to_owned(),
                n => format!("writes torn at up to {n} block boundaries"),
            },
            if *second {
                "a second power cut during recovery"
            } else {
                "one power cut"
            }
        ),
    };

    // A run that could not reach a verdict says nothing about the crate, so
    // it is always printed.
    for (target, verdict) in &rows {
        if let Verdict::Error(e) = verdict {
            println!("{}: the run did not reach a verdict: {e}", target.id);
        }
    }
    // The whole result: the table, then the report of each failure.
    let mut result = match load {
        Load::Plain => format!("{what}, {} records per workload\n", load.len()),
        Load::Churn => format!("{what}, the larger workload, {} steps\n", load.len()),
    };
    result.push_str(
        "| Crate | Version | A record is durable after | Result | States checked |\n|---|---|---|---|---|\n",
    );
    for (target, verdict) in &rows {
        let (outcome, states) = match verdict {
            Verdict::Pass {
                states,
                second,
                crash_points,
                entries,
            } => (
                "passes".to_owned(),
                if matches!(run, Run::Kernel { second: true, .. }) {
                    format!(
                        "{states} at {crash_points} crash points ({entries} log entries), \
                         {second} after a second crash"
                    )
                } else {
                    format!("{states} at {crash_points} crash points ({entries} log entries)")
                },
            ),
            Verdict::Fail { message, .. } if stated(target) => (
                format!("**fails**, as docs/SURVEY.md says: {message}"),
                String::new(),
            ),
            Verdict::Fail { message, .. } => (format!("**fails**: {message}"), String::new()),
            Verdict::Error(_) => ("not run".to_owned(), String::new()),
        };
        result.push_str(&format!(
            "| {} | {} | {} | {outcome} | {states} |\n",
            target.name,
            versions(target),
            target.durable_by
        ));
    }
    for (target, verdict) in &rows {
        if let Verdict::Fail { report, .. } = verdict {
            result.push_str(&format!("\n== {}\n{report}\n", target.id));
        }
    }

    if failed > 0 && !show_failures {
        // Not printed: the whole result goes to the file, if one was named.
        if let Run::Kernel {
            failures: Some(path),
            ..
        } = run
        {
            std::fs::write(path, &result).map_err(|e| format!("{path}: {e}"))?;
        }
        println!(
            "{what}: {passed} passed, {failed} failed the check and are not in docs/SURVEY.md, \
             {errors} did not reach a verdict."
        );
        println!(
            "Which ones is not printed here: the maintainer of a crate hears of a failure first."
        );
        return Ok(ExitCode::from(1));
    }
    print!("{result}");
    if stale > 0 {
        println!(
            "\n{stale} target(s) passed that docs/SURVEY.md says fail: the page is out of date."
        );
    }
    Ok(ExitCode::from(if failed > 0 || stale > 0 {
        1
    } else if errors > 0 {
        2
    } else {
        0
    }))
}

/// One target in this process. Prints one `SURVEY|` line, and a failure's
/// report after it.
fn one(args: &[String]) -> Result<ExitCode, String> {
    let target = find(args.first().ok_or("one: which target?")?)?;
    let load = Load::parse(args.get(1).ok_or("one: which workload?")?)?;
    let args = &args[1..];
    let mode = match args.get(1).map(String::as_str) {
        Some("dry") => {
            let dir = env::temp_dir().join(format!(
                "outage-survey-{}-{}",
                target.id,
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            Mode::Dry(dir)
        }
        Some("kernel") => {
            let fs = match args.get(2).map(String::as_str) {
                Some("ext4") => FileSystem::Ext4,
                Some("xfs") => FileSystem::Xfs,
                other => return Err(format!("unknown file system {other:?}")),
            };
            let work = PathBuf::from(args.get(3).ok_or("one: no work directory")?);
            let mount = args.get(4).ok_or("one: no mount point")?;
            let tears = args.get(5).and_then(|n| n.parse().ok()).unwrap_or(0);
            let second = args.get(6).is_some_and(|s| s == "true");
            let faults = args
                .get(7)
                .and_then(|n| n.parse().ok())
                .filter(|n: &usize| *n > 0);
            let kernel = Kernel::new(work.join(target.id), mount)
                .file_system(fs)
                .size(512 << 20)
                .log_size(2 << 30)
                .tears(tears);
            Mode::Kernel {
                kernel: match load {
                    Load::Plain => kernel.subsets(16),
                    // Six times the steps and larger values: fewer states
                    // at each flush, so that a run ends.
                    Load::Churn => kernel.subsets(4),
                },
                second,
                faults,
            }
        }
        other => return Err(format!("one: unknown mode {other:?}")),
    };
    let verdict = (target.run)(&mode, load);
    if let Mode::Dry(dir) = &mode {
        let _ = std::fs::remove_dir_all(dir);
    }
    match verdict {
        Verdict::Pass {
            states,
            second,
            crash_points,
            entries,
        } => println!("SURVEY|PASS|{states}|{crash_points}|{entries}|{second}"),
        Verdict::Fail { message, report } => {
            println!("SURVEY|FAIL|{}", message.replace('\n', " "));
            println!("REPORT-BEGIN\n{report}\nREPORT-END");
        }
        Verdict::Error(e) => println!("SURVEY|ERROR|{}", e.replace('\n', " ")),
    }
    Ok(ExitCode::SUCCESS)
}

/// Reads what `one` printed. Anything else (a panic, a kill) is an error
/// with the output's last lines.
fn parse(output: &str) -> Verdict {
    let Some(line) = output.lines().find(|l| l.starts_with("SURVEY|")) else {
        let tail: Vec<&str> = output.lines().rev().take(12).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Verdict::Error(format!(
            "the target's process ended without a verdict: {}",
            tail.join(" / ")
        ));
    };
    let mut parts = line.splitn(3, '|').skip(1);
    match (parts.next(), parts.next()) {
        (Some("PASS"), Some(counts)) => {
            let mut n = counts.split('|').map(|c| c.parse().unwrap_or(0));
            Verdict::Pass {
                states: n.next().unwrap_or(0),
                crash_points: n.next().unwrap_or(0),
                entries: n.next().unwrap_or(0),
                second: n.next().unwrap_or(0),
            }
        }
        (Some("FAIL"), Some(message)) => Verdict::Fail {
            message: message.to_owned(),
            report: output
                .lines()
                .skip_while(|l| *l != "REPORT-BEGIN")
                .skip(1)
                .take_while(|l| *l != "REPORT-END")
                .collect::<Vec<_>>()
                .join("\n"),
        },
        (_, rest) => Verdict::Error(rest.unwrap_or("no text").to_owned()),
    }
}

fn find(name: &str) -> Result<&'static Target, String> {
    TARGETS
        .iter()
        .find(|t| t.id == name)
        .ok_or_else(|| format!("no target named {name}; `survey list` prints them"))
}

/// The versions a target was built with, from the lock file, and whatever
/// the target adds (the SQLite library's own version).
fn versions(target: &Target) -> String {
    let mut out: Vec<String> = target
        .packages
        .iter()
        .map(|name| match locked(name) {
            Some(version) if target.packages.len() == 1 && target.also.is_none() => version,
            Some(version) => format!("{name} {version}"),
            None => format!("{name} (not in the lock file)"),
        })
        .collect();
    if let Some(extra) = target.also {
        out.push(extra());
    }
    out.join(", ")
}

/// The version of package `name` in the lock file.
fn locked(name: &str) -> Option<String> {
    let wanted = format!("name = \"{name}\"");
    let mut lines = LOCK.lines();
    while let Some(line) = lines.next() {
        if line == wanted {
            let version = lines.next()?;
            return Some(
                version
                    .strip_prefix("version = \"")?
                    .strip_suffix('"')?
                    .to_owned(),
            );
        }
    }
    None
}
