//! Reruns three findings against the wal-db releases they are about, all
//! taken from crates.io: a truncation that no flush made durable (1.4.0,
//! fixed in 1.4.1), records acknowledged after a failed sync (1.5.0, fixed
//! in 1.6.0), and a log directory whose name no sync flushed (1.6.0, fixed
//! in 1.6.1).
//!
//! ```text
//! cargo run --manifest-path cases/wal-db/Cargo.toml
//! ```
//!
//! For each version it
//!
//! 1. fetches the published crate (`cargo fetch`, pinned with `=`),
//! 2. copies cargo's unpacked source and applies `seam-<version>.diff` to
//!    the copy, which routes wal-db's file calls through `outage::fs`,
//! 3. generates a small crate that depends on the copy and holds the
//!    finding's test (`boundary.rs`, `failed_sync.rs` or `log_dir.rs`),
//! 4. runs that test and prints what outage reported.
//!
//! It exits 0 when the outcomes are the ones the README of this folder
//! states, and 1 when any differs. Needs `cargo` and `git` (for
//! `git apply`), and the network the first time.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

/// One finding: the test that shows it and the two releases it is about.
struct Finding {
    /// The name in the result table.
    name: &'static str,
    /// The test file in this folder, without `.rs`.
    test: &'static str,
    /// The release that has it.
    broken: &'static str,
    /// The release that fixed it.
    fixed: &'static str,
    /// The name rules to run the Windows code path under. `None` for a
    /// finding that code path has no part in: it is then run on a Unix host
    /// alone.
    windows_rules: Option<&'static str>,
    /// Whether the Unix code path has it too.
    on_unix: bool,
}

const FINDINGS: [Finding; 3] = [
    Finding {
        name: "truncate_after",
        test: "boundary",
        broken: "1.4.0",
        fixed: "1.4.1",
        windows_rules: Some("ordered,strict"),
        // On Unix wal-db flushes the directory, and that covers the cut.
        on_unix: false,
    },
    Finding {
        name: "failed sync",
        test: "failed_sync",
        broken: "1.5.0",
        fixed: "1.6.0",
        windows_rules: Some("ordered"),
        on_unix: true,
    },
    Finding {
        name: "log directory",
        test: "log_dir",
        broken: "1.6.0",
        fixed: "1.6.1",
        // It is about flushing a directory, which wal-db does on Unix and
        // has no way to do on Windows.
        windows_rules: None,
        on_unix: true,
    },
];

/// One line of the result table.
struct Row {
    finding: &'static str,
    version: &'static str,
    /// Which of wal-db's two code paths was compiled.
    code: &'static str,
    rule: String,
    passed: bool,
    expected: bool,
    summary: String,
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("the case could not be run: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> io::Result<bool> {
    let case = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let outage = case.join("../..").canonicalize()?;
    let work = match env::args().nth(1) {
        Some(dir) => PathBuf::from(dir),
        None => case.join("work"),
    };
    fs::create_dir_all(&work)?;
    let work = work.canonicalize()?;
    println!("outage:  {}", plain(&outage));
    println!("work:    {}", plain(&work));

    let mut rows = Vec::new();
    let mut left_out = Vec::new();
    for finding in &FINDINGS {
        if finding.windows_rules.is_none() && !cfg!(unix) {
            left_out.push(finding.name);
            continue;
        }
        for version in [finding.broken, finding.fixed] {
            println!("\n== {}: wal-db {version}", finding.name);
            let dir = work.join(version);
            let generated = prepare(&case, &outage, &dir, version, finding.test)?;

            // wal-db flushes a directory on Unix and has nothing to flush
            // it with on Windows. `--cfg windows_path` compiles the Windows
            // side on any host; the seam adds that switch and changes
            // nothing else.
            let windows = match finding.windows_rules {
                Some(rules) => test(
                    &generated,
                    finding.test,
                    "--cfg outage --cfg windows_path",
                    rules,
                )?,
                None => Vec::new(),
            };
            for (rule, passed, summary, report) in windows {
                // The finding shows under the ordered rule: the release
                // that has it fails, the one that fixed it passes. Under
                // the strict rule every version fails on this code path,
                // for a reason that is not a finding (see the README).
                let expected = rule == "ordered" && version == finding.fixed;
                if rule == "ordered" && !passed {
                    println!("{report}");
                }
                rows.push(Row {
                    finding: finding.name,
                    version,
                    code: "Windows",
                    rule,
                    passed,
                    expected,
                    summary,
                });
            }
            if cfg!(unix) {
                let unix = test(&generated, finding.test, "--cfg outage", "strict")?;
                for (rule, passed, summary, report) in unix {
                    let expected = !finding.on_unix || version == finding.fixed;
                    if !passed {
                        println!("{report}");
                    }
                    rows.push(Row {
                        finding: finding.name,
                        version,
                        code: "Unix",
                        rule,
                        passed,
                        expected,
                        summary,
                    });
                }
            }
        }
    }

    println!("\n== result");
    println!(
        "{:<14} {:<7} {:<9} {:<8} {:<7} {:<9} what outage said",
        "finding", "wal-db", "code path", "rule", "outcome", "expected"
    );
    let mut as_stated = true;
    for row in &rows {
        let word = |passed: bool| if passed { "passes" } else { "fails" };
        println!(
            "{:<14} {:<7} {:<9} {:<8} {:<7} {:<9} {}",
            row.finding,
            row.version,
            row.code,
            row.rule,
            word(row.passed),
            word(row.expected),
            row.summary
        );
        as_stated &= row.passed == row.expected;
    }
    if !cfg!(unix) {
        println!("(the Unix code path needs a Unix host; it was not run here)");
    }
    for name in left_out {
        println!("({name}: on the Unix code path alone, so nothing of it was run here)");
    }
    if as_stated {
        println!("\nEvery outcome is the one this folder's README states.");
    } else {
        println!("\nAt least one outcome differs from what this folder's README states.");
    }
    Ok(as_stated)
}

/// Steps 1 to 3 for one version, with `test` as the generated crate's test.
/// Returns the generated crate's directory.
fn prepare(
    case: &Path,
    outage: &Path,
    dir: &Path,
    version: &str,
    test: &str,
) -> io::Result<PathBuf> {
    // 1. The published crate, from crates.io: a throwaway crate pins it,
    //    `cargo fetch` downloads it, and `cargo metadata` says where cargo
    //    unpacked it.
    let fetch = dir.join("fetch");
    fs::create_dir_all(fetch.join("src"))?;
    fs::write(
        fetch.join("Cargo.toml"),
        format!(
            "[package]\nname = \"fetch\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
             publish = false\n\n[dependencies]\nwal-db = \"={version}\"\n\n[workspace]\n"
        ),
    )?;
    fs::write(fetch.join("src/lib.rs"), "")?;
    println!("fetching wal-db ={version} from crates.io");
    let _ = command(Command::new(cargo()).arg("fetch").current_dir(&fetch))?;
    let metadata = command(
        Command::new(cargo())
            .args(["metadata", "--format-version", "1"])
            .current_dir(&fetch),
    )?;
    let published = published_source(&metadata, version).ok_or_else(|| {
        io::Error::other(format!("cargo metadata does not list wal-db {version}"))
    })?;
    println!("published source: {}", plain(&published));

    // 2. A copy with the seam applied.
    let copy = dir.join("wal-db");
    if copy.exists() {
        fs::remove_dir_all(&copy)?;
    }
    copy_dir(&published, &copy)?;
    let seam = case.join(format!("seam-{version}.diff"));
    println!("applying {}", plain(&seam));
    let _ = command(
        Command::new("git")
            .args(["apply", "--whitespace=nowarn"])
            .arg(&seam)
            .current_dir(&copy)
            // Keep git from treating the copy as part of a repository above
            // it: the patch's paths are relative to the copy.
            .env("GIT_CEILING_DIRECTORIES", dir),
    )?;

    // 3. The crate that runs the test. The copy asks for `outage = "0.9"`;
    //    the patch table points that at this repository.
    let generated = dir.join("case");
    fs::create_dir_all(generated.join("src"))?;
    fs::create_dir_all(generated.join("tests"))?;
    fs::write(
        generated.join("Cargo.toml"),
        format!(
            "[package]\nname = \"wal-db-{dashed}-case\"\nversion = \"0.0.0\"\n\
             edition = \"2024\"\npublish = false\n\n[dependencies]\n\
             wal-db = {{ path = \"../wal-db\" }}\noutage = \"0.9\"\n\n\
             [patch.crates-io]\noutage = {{ path = \"{outage}\" }}\n\n[workspace]\n",
            dashed = version.replace('.', "-"),
            outage = plain(outage),
        ),
    )?;
    fs::write(generated.join("src/lib.rs"), "")?;
    let _ = fs::copy(
        case.join(format!("{test}.rs")),
        generated.join(format!("tests/{test}.rs")),
    )?;
    Ok(generated)
}

/// Step 4: runs the test `name` under `flags` and `rules`. One entry per
/// rule: its name, whether it passed, the one-line summary, and a failure's
/// report.
fn test(
    generated: &Path,
    name: &str,
    flags: &str,
    rules: &str,
) -> io::Result<Vec<(String, bool, String, String)>> {
    println!("running the crash test (RUSTFLAGS=\"{flags}\", rules: {rules})");
    let output = command(
        Command::new(cargo())
            .args([
                "test",
                "--test",
                name,
                "--",
                "--nocapture",
                "--test-threads=1",
            ])
            .current_dir(generated)
            .env("RUSTFLAGS", flags)
            .env("CASE_RULES", rules),
    )?;
    let mut out = Vec::new();
    for line in output.lines() {
        // The test harness puts "test <name> ... " before the first line.
        let Some(at) = line.find("CASE|") else {
            continue;
        };
        let mut parts = line[at..].splitn(4, '|').skip(1);
        let (Some(rule), Some(verdict), Some(summary)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if verdict == "ERROR" {
            return Err(io::Error::other(format!(
                "outage could not judge the run: {summary}"
            )));
        }
        let report: Vec<&str> = output
            .lines()
            .skip_while(|l| *l != format!("REPORT-BEGIN|{rule}"))
            .skip(1)
            .take_while(|l| *l != format!("REPORT-END|{rule}"))
            .collect();
        out.push((
            rule.to_owned(),
            verdict == "PASS",
            summary.to_owned(),
            report.join("\n"),
        ));
    }
    if out.len() != rules.split(',').count() {
        return Err(io::Error::other(format!(
            "the test did not report every rule:\n{output}"
        )));
    }
    Ok(out)
}

/// Where cargo unpacked wal-db `version`: the directory of the manifest that
/// `cargo metadata` lists for it. The JSON is searched as text; this program
/// has no dependencies.
fn published_source(metadata: &str, version: &str) -> Option<PathBuf> {
    let wanted = format!("/wal-db-{version}/Cargo.toml");
    metadata
        .split("\"manifest_path\":\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .map(|path| path.replace("\\\\", "/"))
        .find(|path| path.ends_with(&wanted))
        .and_then(|path| Path::new(&path).parent().map(Path::to_path_buf))
}

/// The cargo that runs this program, so the same toolchain builds the test.
fn cargo() -> String {
    env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned())
}

/// Runs a command to its end and returns what it printed; its output is the
/// error when it fails.
fn command(command: &mut Command) -> io::Result<String> {
    let output = command.output()?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    if output.status.success() {
        Ok(text)
    } else {
        Err(io::Error::other(format!(
            "{command:?} failed ({}):\n{text}",
            output.status
        )))
    }
}

fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            let _ = fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// A path as cargo and people both read it: forward slashes, and without
/// the `\\?\` prefix Windows puts on a canonical path.
fn plain(path: &Path) -> String {
    let text = path.display().to_string().replace('\\', "/");
    text.strip_prefix("//?/").unwrap_or(&text).to_owned()
}
