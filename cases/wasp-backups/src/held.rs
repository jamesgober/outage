//! `held`: one order a power cut can't make, forced every time. A backup
//! pass is held by `strace` right after it wrote part of a record into the
//! backup's log; a restore begins while it is held, and must wait for the
//! pass or refuse, cutting nothing. Then the pass goes on, and the next
//! pass must add to the backup as usual.
//!
//! A restore reading the log during that write sees the record cut short.
//! The test makes that state as nex-db's own test of its lock does: the
//! record's last 100 bytes are taken off while the pass is held, and put
//! back before it goes on. A restore that opens the log then cuts the
//! record, and the pass writes on past the cut: the backup reports success
//! and is damaged from then on.
//!
//! The site runs in a child process under `strace`, which holds its write.
//! A first run without the hold counts the writes into the log per pass,
//! so the hold falls in the middle of pass 2's.

use std::{
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use super::{RACE_POSTS, Site, new_secret, race_round, restore_whole, tally, text};

/// The passes the site makes: 0 and 1 before the hold, 2 held, 3 after.
const PASSES: usize = 4;

/// How long the write is held, in milliseconds.
const HOLD_MS: u64 = 20_000;

/// The record cut short, as a restore reading during the write sees it.
const IN_FLIGHT: u64 = 100;

fn segment(dir: &Path) -> PathBuf {
    dir.join("backup")
        .join("nex")
        .join("log")
        .join("00000000000000000000.wal")
}

/// `held-site DIR [--sealed]`: the site, in the child. Before each pass it
/// opens the backup's log segment once, read only, which a trace of that
/// file shows. What each pass did goes to `DIR/site-result`.
pub(super) fn site(args: &[String]) -> Result<(), String> {
    let dir = PathBuf::from(args.first().ok_or("held-site DIR")?);
    let sealed = args.iter().any(|a| a == "--sealed");
    let secret = sealed.then(|| dir.join("gate.key"));
    let site = Site::open(&dir, sealed)?;
    let to = dir.join("backup");
    let mut said = Vec::new();
    let outcome = (|| {
        for r in 0..PASSES {
            race_round(&site, r)?;
            if r == 2 {
                std::fs::write(dir.join("pass2-begun"), b"").map_err(text)?;
            }
            let _ = std::fs::File::open(segment(&dir));
            let pass = site.pass(&dir);
            let posts = tally(&site, true)?.posts;
            let (incremental, aside) = match &pass.made {
                Ok(m) => (m.incremental, m.set_aside.is_some()),
                Err(_) => (false, false),
            };
            said.push(format!(
                "pass {r} finished={} incremental={incremental} set_aside={aside} posts={posts} made={:?}",
                pass.finished,
                pass.made.as_ref().map(|_| ()).map_err(|e| e.chars().take(300).collect::<String>())
            ));
        }
        let verify = wasp::backup::verify(&to, secret.as_deref());
        said.push(format!(
            "verify {}",
            verify.map_or_else(|e| format!("refused: {e}"), |_| "clean".to_owned())
        ));
        let scratch = dir.join("restored-after");
        let _ = std::fs::remove_dir_all(&scratch);
        let restored = restore_whole(&to, &scratch, secret.as_deref()).and_then(|_| {
            let s = Site::open(&scratch, sealed)?;
            let posts = tally(&s, true).map(|t| t.posts);
            s.close()?;
            posts
        });
        let _ = std::fs::remove_dir_all(&scratch);
        said.push(format!(
            "restore {}",
            restored.map_or_else(|e| format!("refused: {e}"), |p| format!("posts={p}"))
        ));
        Ok::<(), String>(())
    })();
    let closed = site.close();
    std::fs::write(dir.join("site-result"), said.join("\n")).map_err(text)?;
    outcome?;
    closed
}

/// Runs the site in a child under `strace`, holding its `when`-th write
/// into the backup's log segment (none with `when` 0), and returns the
/// child and where its trace goes.
fn spawn_site(dir: &Path, sealed: bool, when: u64) -> Result<std::process::Child, String> {
    let me = std::env::current_exe().map_err(text)?;
    let mut cmd = Command::new("strace");
    cmd.arg("-f")
        .arg("-o")
        .arg(dir.join("site.strace"))
        .arg("-P")
        .arg(segment(dir))
        .arg("-e")
        .arg("trace=openat,pwrite64");
    if when > 0 {
        cmd.arg("-e").arg(format!(
            "inject=pwrite64:delay_exit={}:when={when}",
            HOLD_MS * 1000
        ));
    }
    cmd.arg(&me).arg("held-site").arg(dir);
    if sealed {
        cmd.arg("--sealed");
    }
    cmd.stdout(std::process::Stdio::null());
    cmd.spawn()
        .map_err(|e| format!("strace could not be started (is it installed?): {e}"))
}

/// The site's writes into the log, per pass, from a trace: a pass opens
/// the segment to write once.
fn writes_per_pass(trace: &Path) -> Result<Vec<u64>, String> {
    let text = std::fs::read_to_string(trace).map_err(text)?;
    let mut per: Vec<u64> = Vec::new();
    for line in text.lines() {
        if line.contains("openat(") && line.contains("O_RDWR") {
            per.push(0);
        } else if line.contains("pwrite64(")
            && let Some(n) = per.last_mut()
        {
            *n += 1;
        }
    }
    Ok(per)
}

fn fresh(dir: &Path, sealed: bool) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(text)?;
    if sealed {
        new_secret(&dir.join("gate.key"))?;
    }
    Ok(())
}

/// `held [--sealed] [DIR]`.
pub(super) fn held(args: &[String]) -> Result<(), String> {
    let sealed = args.iter().any(|a| a == "--sealed");
    let root = args.iter().find(|a| !a.starts_with("--")).map_or_else(
        || std::env::temp_dir().join(format!("outage-wasp-held-{}", std::process::id())),
        PathBuf::from,
    );
    let root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir().map_err(text)?.join(root)
    };
    let store = if sealed { "sealed" } else { "plain" };

    // The writes per pass, without a hold.
    let probe = root.join("probe");
    fresh(&probe, sealed)?;
    let status = spawn_site(&probe, sealed, 0)?.wait().map_err(text)?;
    if !status.success() {
        return Err(format!(
            "the site without a hold failed ({status}): {}",
            result_of(&probe)
        ));
    }
    let per = writes_per_pass(&probe.join("site.strace"))?;
    if per.len() < 3 || per[2] < 4 {
        return Err(format!(
            "the trace shows too few writes into the log per pass: {per:?}"
        ));
    }
    let when = per[0] + per[1] + per[2] / 2;

    // The hold, and a restore beside it.
    let dir = root.join("held");
    fresh(&dir, sealed)?;
    let child = spawn_site(&dir, sealed, when)?;
    let began = Instant::now();
    while !dir.join("pass2-begun").exists() {
        if began.elapsed() > Duration::from_secs(600) {
            return Err("pass 2 never began".to_owned());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(HOLD_MS / 4));
    let seg = segment(&dir);
    let whole = std::fs::read(&seg).map_err(text)?;
    let part = whole.len() as u64 - IN_FLIGHT;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&seg)
        .map_err(text)?;
    file.set_len(part).map_err(text)?;
    let (from, into, secret) = (
        dir.join("backup"),
        dir.join("restored-beside"),
        sealed.then(|| dir.join("gate.key")),
    );
    let restoring =
        std::thread::spawn(move || restore_whole(&from, &into, secret.as_deref()).map(|_| ()));
    std::thread::sleep(Duration::from_millis(2000));
    let seen = std::fs::metadata(&seg).map(|m| m.len()).unwrap_or(0);
    let ended_early = restoring.is_finished();
    file.seek(SeekFrom::Start(part)).map_err(text)?;
    file.write_all(&whole[part as usize..]).map_err(text)?;
    file.sync_all().map_err(text)?;
    drop(file);
    let restore = restoring
        .join()
        .map_err(|_| "the restore beside the held pass panicked".to_owned())?;
    let status = child.wait_with_output().map_err(text)?.status;
    let site = result_of(&dir);
    let held = std::fs::read_to_string(dir.join("site.strace"))
        .unwrap_or_default()
        .contains("DELAYED");

    let mut wrong = Vec::new();
    if !held {
        wrong.push("the pass was never held (no write delayed in the trace)".to_owned());
    }
    if seen < part {
        wrong.push(format!(
            "the restore cut the record in flight: the log's segment went from {part} to {seen} bytes"
        ));
    }
    match &restore {
        Ok(()) if ended_early => wrong.push(
            "the restore ended while the pass was held: it read a backup a pass was writing"
                .to_owned(),
        ),
        Ok(()) => {}
        Err(e) if e.contains("NEX-1006") || e.contains("ocked") || e.contains("busy") => {}
        Err(e) => wrong.push(format!("the restore beside the held pass failed: {e}")),
    }
    if !status.success() {
        wrong.push(format!("the site failed ({status})"));
    }
    let want = |pass: usize, what: &str| {
        site.lines()
            .find(|l| l.starts_with(&format!("pass {pass} ")))
            .is_some_and(|l| l.contains(what))
    };
    for p in 0..PASSES {
        if !want(p, "finished=true") {
            wrong.push(format!("pass {p} did not finish"));
        }
    }
    if !want(3, "incremental=true") || want(3, "set_aside=true") {
        wrong.push("pass 3 did not add to the backup as usual (it began a new base)".to_owned());
    }
    if !site.contains("verify clean") {
        wrong.push("--verify refuses the folder after the passes".to_owned());
    }
    let posts = RACE_POSTS * PASSES;
    if !site.contains(&format!("restore posts={posts}")) {
        wrong.push(format!("the folder does not restore whole ({posts} posts)"));
    }
    let said = format!(
        "held ({store}): pass 2 held after write {when} of its log ({per:?} per pass), a restore begun \
         beside it with the record's last {IN_FLIGHT} bytes not yet written"
    );
    if wrong.is_empty() {
        println!(
            "{said}; the restore {}, nothing was cut, and the passes after it are whole",
            match &restore {
                Ok(()) => "waited for the pass".to_owned(),
                Err(e) => format!("refused: {}", e.chars().take(120).collect::<String>()),
            }
        );
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    } else {
        Err(format!(
            "{said}; it failed:\n  {}\nwhat the site said:\n{site}\n(the folders are kept in {})",
            wrong.join("\n  "),
            root.display()
        ))
    }
}

fn result_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("site-result")).unwrap_or_else(|_| "(nothing)".to_owned())
}

/// `held-restore DIR [--sealed]`: one restore of `DIR/backup`, in the
/// child; what it did goes to `DIR/restore-result`.
pub(super) fn restore_child(args: &[String]) -> Result<(), String> {
    let dir = PathBuf::from(args.first().ok_or("held-restore DIR")?);
    let sealed = args.iter().any(|a| a == "--sealed");
    let secret = sealed.then(|| dir.join("gate.key"));
    let into = dir.join("restored-held");
    let got = restore_whole(&dir.join("backup"), &into, secret.as_deref()).and_then(|_| {
        let s = Site::open(&into, sealed)?;
        let posts = tally(&s, true).map(|t| t.posts);
        s.close()?;
        posts
    });
    let said = got.map_or_else(|e| format!("refused: {e}"), |p| format!("posts={p}"));
    std::fs::write(dir.join("restore-result"), said).map_err(text)
}

/// How many backups failed in a row, as the site's status says.
fn failures() -> u64 {
    wasp::backup::status_fields()
        .iter()
        .find(|(k, _)| *k == "backup_failures")
        .map_or(0, |(_, v)| *v)
}

/// A pass that found a restore reading the folder and did nothing.
fn skipped(pass: &wasp::backup::Pass) -> bool {
    !pass.finished
        && matches!(&pass.made, Err(e)
            if e.contains("restore") && (e.contains("lock") || e.contains("skipped") || e.contains("busy")))
}

/// `held --restore [--sealed] [DIR]`: a restore stopped (SIGSTOP from
/// `strace`) at its first read of the backup's log, three passes while it
/// is stopped, then the restore goes on, then a fourth pass. The passes
/// beside it must be skipped, change nothing in the folder, and count as a
/// failure only from the third; the restore must be whole, and the pass
/// after it add to the backup as usual.
pub(super) fn held_restore(args: &[String]) -> Result<(), String> {
    let sealed = args.iter().any(|a| a == "--sealed");
    let root = args.iter().find(|a| !a.starts_with("--")).map_or_else(
        || std::env::temp_dir().join(format!("outage-wasp-held-restore-{}", std::process::id())),
        PathBuf::from,
    );
    let dir = if root.is_absolute() {
        root
    } else {
        std::env::current_dir().map_err(text)?.join(root)
    };
    let store = if sealed { "sealed" } else { "plain" };
    fresh(&dir, sealed)?;
    let secret = sealed.then(|| dir.join("gate.key"));
    let site = Site::open(&dir, sealed)?;
    let to = dir.join("backup");
    let mut wrong = Vec::new();
    let mut said = Vec::new();
    let outcome = (|| {
        for r in 0..2 {
            race_round(&site, r)?;
            let p = site.pass(&dir);
            if !p.finished {
                return Err(format!(
                    "pass {r} before the restore did not finish: {:?}",
                    p.made
                ));
            }
        }
        let at_restore = tally(&site, true)?.posts;
        let me = std::env::current_exe().map_err(text)?;
        let trace = dir.join("restore.strace");
        let mut cmd = Command::new("strace");
        cmd.arg("-f")
            .arg("-o")
            .arg(&trace)
            .arg("-P")
            .arg(segment(&dir))
            .arg("-e")
            .arg("trace=openat,pread64")
            .arg("-e")
            .arg("inject=pread64:signal=SIGSTOP:when=1")
            .arg(&me)
            .arg("held-restore")
            .arg(&dir)
            .stdout(std::process::Stdio::null());
        if sealed {
            cmd.arg("--sealed");
        }
        let child = cmd
            .spawn()
            .map_err(|e| format!("strace could not be started (is it installed?): {e}"))?;
        let began = Instant::now();
        let pid = loop {
            let t = std::fs::read_to_string(&trace).unwrap_or_default();
            if let Some(line) = t.lines().find(|l| l.contains("SIGSTOP")) {
                break line.split_whitespace().next().unwrap_or("").to_owned();
            }
            if began.elapsed() > Duration::from_secs(120) {
                return Err("the restore never reached its first read of the log".to_owned());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let before = super::all_prints(&to);
        let failed_before = failures();
        for (k, r) in (2..5).enumerate() {
            race_round(&site, r)?;
            let p = site.pass(&dir);
            let now = failures();
            said.push(format!(
                "pass {r} beside the stopped restore: finished={} skipped={} failures {failed_before}->{now}: {:?}",
                p.finished,
                skipped(&p),
                p.made.as_ref().map(|_| ())
            ));
            if !skipped(&p) {
                wrong.push(format!(
                    "pass {r} was not skipped beside the stopped restore"
                ));
            }
            let counted = now > failed_before;
            if k < 2 && counted {
                wrong.push(format!(
                    "pass {r}, skipped number {}, counted as a failure",
                    k + 1
                ));
            }
            if k == 2 && !counted {
                wrong.push(format!(
                    "pass {r}, skipped the third time, was not counted as a failure"
                ));
            }
        }
        let after = super::all_prints(&to);
        if after != before {
            let changed: Vec<&String> = after
                .iter()
                .filter(|(f, p)| before.get(*f) != Some(p))
                .map(|(f, _)| f)
                .chain(before.keys().filter(|f| !after.contains_key(*f)))
                .take(12)
                .collect();
            wrong.push(format!(
                "a skipped pass changed the backup folder: {changed:?}"
            ));
        }
        Command::new("kill")
            .arg("-CONT")
            .arg(&pid)
            .status()
            .map_err(text)?;
        let status = child.wait_with_output().map_err(text)?.status;
        let restored = std::fs::read_to_string(dir.join("restore-result"))
            .unwrap_or_else(|_| "(nothing)".to_owned());
        said.push(format!("the restore went on ({status}): {restored}"));
        if restored != format!("posts={at_restore}") {
            wrong.push(format!(
                "the restore is not whole at pass 1 ({at_restore} posts): {restored}"
            ));
        }
        race_round(&site, 5)?;
        let p = site.pass(&dir);
        said.push(format!(
            "pass 5 after it: finished={} {:?}",
            p.finished,
            p.made
                .as_ref()
                .map(|m| (m.incremental, m.set_aside.is_some()))
        ));
        if !p.finished || !matches!(&p.made, Ok(m) if m.incremental && m.set_aside.is_none()) {
            wrong.push("the pass after the restore did not add to the backup as usual".to_owned());
        }
        if failures() != 0 {
            wrong.push(
                "the failures in a row did not go back to 0 after a finished pass".to_owned(),
            );
        }
        if let Err(e) = wasp::backup::verify(&to, secret.as_deref()) {
            wrong.push(format!("--verify refuses the folder at the end: {e}"));
        }
        Ok::<(), String>(())
    })();
    let closed = site.close();
    outcome?;
    closed?;
    let what = format!(
        "held --restore ({store}): a restore stopped at its first read of the log, three passes beside it"
    );
    if wrong.is_empty() {
        println!(
            "{what}; skipped, the third counted, the restore whole, the pass after it as usual"
        );
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    } else {
        Err(format!(
            "{what}; it failed:\n  {}\n{}\n(the folder is kept in {})",
            wrong.join("\n  "),
            said.join("\n"),
            dir.display()
        ))
    }
}
