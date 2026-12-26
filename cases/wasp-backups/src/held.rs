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
//! The site runs in a child process under `strace`, which stops it
//! (`SIGSTOP`) as it begins a write into the log; a first run without the
//! stop counts the writes per pass, so the stop falls in the middle of
//! pass 2's. Everything after goes by what is seen, never by a clock: the
//! restore, in a child of its own under `strace`, is seen waiting when it
//! first finds the folder's lock taken, and seen ending when it exits.
//! Twice: once the pass goes on as soon as the restore is seen waiting
//! (the restore must then be let in and be whole), once the pass stays
//! stopped until the restore ends (it must refuse). A wait that runs past
//! a generous limit is said apart: the test proves nothing then.

use std::{
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use super::{RACE_POSTS, Site, new_secret, race_round, restore_whole, tally, text};

/// The passes the site makes: 0 and 1 before the hold, 2 held, 3 after.
const PASSES: usize = 4;

/// The most any one step is waited for before the test gives up, saying
/// it proves nothing: far past anything a pass or a restore takes.
const FAILSAFE: Duration = Duration::from_secs(900);

/// Written by the site when pass 2 has returned.
const PASS2_ENDED: &str = "pass2-ended";

/// In the site's folder while the restore beside the held pass runs: the
/// site begins pass 3 only once it is gone, so the pass is not skipped.
const RESTORING: &str = "restore-beside-running";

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
            let waiting = Instant::now();
            while r >= 3 && dir.join(RESTORING).exists() {
                if waiting.elapsed() > FAILSAFE {
                    return Err(format!(
                        "the restore beside pass 2 still running before pass {r}"
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = std::fs::File::open(segment(&dir));
            let began = Instant::now();
            let pass = site.pass(&dir);
            let took = began.elapsed().as_millis();
            if r == 2 {
                std::fs::write(dir.join(PASS2_ENDED), b"").map_err(text)?;
            }
            let posts = tally(&site, true)?.posts;
            let (incremental, aside) = match &pass.made {
                Ok(m) => (m.incremental, m.set_aside.is_some()),
                Err(_) => (false, false),
            };
            said.push(format!(
                "pass {r} finished={} incremental={incremental} set_aside={aside} posts={posts} took_ms={took} made={:?}",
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

/// Runs the site in a child under `strace`, stopping it as it begins its
/// `when`-th write into the backup's log segment (never with `when` 0).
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
        cmd.arg("-e")
            .arg(format!("inject=pwrite64:signal=SIGSTOP:when={when}"));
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

/// How the stopped pass and the restore beside it are ordered.
#[derive(Clone, Copy, PartialEq)]
enum Order {
    /// The pass goes on once the restore is seen waiting.
    Waits,
    /// The pass stays stopped until the restore ends.
    Refuses,
}

/// Why one order failed: wasp, or a step that ran past [`FAILSAFE`], which
/// proves nothing.
enum Failed {
    Wasp(String),
    Nothing(String),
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

    // The writes per pass, without a stop.
    let probe = root.join("probe");
    fresh(&probe, sealed)?;
    let status = spawn_site(&probe, sealed, 0)?.wait().map_err(text)?;
    if !status.success() {
        return Err(format!(
            "the site without a stop failed ({status}): {}",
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
    let (mut wasp, mut nothing) = (Vec::new(), Vec::new());
    for order in [Order::Waits, Order::Refuses] {
        match held_once(&root, sealed, when, &per, order) {
            Ok(()) => {}
            Err(Failed::Wasp(e)) => wasp.push(e),
            Err(Failed::Nothing(e)) => nothing.push(e),
        }
    }
    if wasp.is_empty() && nothing.is_empty() {
        let _ = std::fs::remove_dir_all(&root);
        return Ok(());
    }
    let kept = format!("(the folders are kept in {})", root.display());
    if wasp.is_empty() {
        eprintln!(
            "held: the test timed out and proves nothing:\n{}\n{kept}",
            nothing.join("\n")
        );
        std::process::exit(2);
    }
    wasp.extend(
        nothing
            .into_iter()
            .map(|e| format!("(and, proving nothing) {e}")),
    );
    Err(format!("{}\n{kept}", wasp.join("\n")))
}

/// Waits for `seen` to hold, giving up after [`FAILSAFE`] with `what`.
fn until(what: &str, mut seen: impl FnMut() -> bool) -> Result<(), Failed> {
    let began = Instant::now();
    while !seen() {
        if began.elapsed() > FAILSAFE {
            return Err(Failed::Nothing(format!(
                "{what}, not seen after {} s",
                FAILSAFE.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn exited(child: &mut std::process::Child) -> bool {
    child.try_wait().ok().flatten().is_some()
}

/// One order: the site stopped as it begins write `when` into the log,
/// the record before it cut short by [`IN_FLIGHT`] bytes, and a restore
/// begun beside it.
fn held_once(
    root: &Path,
    sealed: bool,
    when: u64,
    per: &[u64],
    order: Order,
) -> Result<(), Failed> {
    let fault = Failed::Wasp;
    let store = if sealed { "sealed" } else { "plain" };
    let name = if order == Order::Waits {
        "waits"
    } else {
        "refuses"
    };
    let dir = root.join(format!("held-{name}"));
    fresh(&dir, sealed).map_err(fault)?;
    // Pass 3 waits for this to go: the restore beside pass 2 has ended.
    std::fs::write(dir.join(RESTORING), b"").map_err(|e| fault(text(e)))?;
    let mut site_child = spawn_site(&dir, sealed, when).map_err(fault)?;
    let trace = dir.join("site.strace");
    let mut stopped = String::new();
    until("the site stopped in pass 2", || {
        let t = std::fs::read_to_string(&trace).unwrap_or_default();
        if let Some(line) = t.lines().find(|l| l.contains("SIGSTOP")) {
            stopped = line.split_whitespace().next().unwrap_or("").to_owned();
        }
        !stopped.is_empty() || exited(&mut site_child)
    })?;
    if stopped.is_empty() {
        return Err(fault(format!(
            "the site ended without being stopped in pass 2: {}",
            result_of(&dir)
        )));
    }
    let go_on = |pid: &str| {
        let _ = Command::new("kill").arg("-CONT").arg(pid).status();
    };

    let seg = segment(&dir);
    let whole = std::fs::read(&seg).map_err(|e| fault(text(e)))?;
    let part = whole.len() as u64 - IN_FLIGHT;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&seg)
        .map_err(|e| fault(text(e)))?;
    file.set_len(part).map_err(|e| fault(text(e)))?;
    let put_back = |file: &mut std::fs::File| -> Result<(), Failed> {
        file.seek(SeekFrom::Start(part))
            .map_err(|e| fault(text(e)))?;
        file.write_all(&whole[part as usize..])
            .map_err(|e| fault(text(e)))?;
        file.sync_all().map_err(|e| fault(text(e)))
    };

    // The restore, in a child under strace: seen waiting when it first
    // finds the folder's lock taken.
    let me = std::env::current_exe().map_err(|e| fault(text(e)))?;
    let rtrace = dir.join("restore.strace");
    let mut cmd = Command::new("strace");
    cmd.arg("-f")
        .arg("-o")
        .arg(&rtrace)
        .arg("-P")
        .arg(dir.join("backup").join(wasp::backup::LOCK))
        .arg("-e")
        .arg("trace=flock")
        .arg(&me)
        .arg("held-restore")
        .arg(&dir)
        .stdout(std::process::Stdio::null());
    if sealed {
        cmd.arg("--sealed");
    }
    let mut restore_child = cmd
        .spawn()
        .map_err(|e| fault(format!("strace could not be started: {e}")))?;
    let waiting = |t: &Path| {
        std::fs::read_to_string(t)
            .unwrap_or_default()
            .lines()
            .any(|l| l.contains("flock(") && (l.contains("EWOULDBLOCK") || l.contains("EAGAIN")))
    };
    let mut ended_early = false;
    let seen_wait = until("the restore waiting or ending", || {
        if waiting(&rtrace) {
            return true;
        }
        ended_early = exited(&mut restore_child);
        ended_early
    });
    if let Err(e) = seen_wait {
        go_on(&stopped);
        let _ = restore_child.kill();
        let _ = site_child.kill();
        return Err(e);
    }
    let mut seen = std::fs::metadata(&seg).map(|m| m.len()).unwrap_or(0);
    let mut pass_ended_first = false;
    let restore_end = |child: &mut std::process::Child, ended: &mut bool| {
        until("the restore ending", || {
            let done = exited(child);
            if done {
                *ended = dir.join(PASS2_ENDED).exists();
            }
            done
        })
    };
    let finished = if order == Order::Waits || ended_early {
        put_back(&mut file)?;
        go_on(&stopped);
        restore_end(&mut restore_child, &mut pass_ended_first)
    } else {
        let r = restore_end(&mut restore_child, &mut pass_ended_first);
        seen = seen.min(std::fs::metadata(&seg).map(|m| m.len()).unwrap_or(0));
        put_back(&mut file)?;
        go_on(&stopped);
        r
    };
    drop(file);
    let _ = std::fs::remove_file(dir.join(RESTORING));
    if let Err(e) = finished {
        let _ = restore_child.kill();
        let _ = site_child.kill();
        return Err(e);
    }
    until("the site ending", || exited(&mut site_child))?;
    let status = site_child.wait().map_err(|e| fault(text(e)))?;
    let site = result_of(&dir);
    let restored = std::fs::read_to_string(dir.join("restore-result"))
        .unwrap_or_else(|_| "(nothing)".to_owned());
    let left = dir
        .join("restored-held")
        .read_dir()
        .is_ok_and(|mut d| d.next().is_some());

    let mut wrong = Vec::new();
    if seen < part {
        wrong.push(format!(
            "the restore cut the record in flight: the log's segment went from {part} to {seen} bytes"
        ));
    }
    if ended_early {
        wrong.push(format!(
            "the restore ended while the pass was stopped, never waiting for it: {restored}"
        ));
    }
    let refused_late = restored.starts_with("refused:") && restored.contains("still after");
    match order {
        _ if ended_early => {}
        Order::Waits => {
            let posts = RACE_POSTS * 3;
            if refused_late && !pass_ended_first {
                return Err(Failed::Nothing(format!(
                    "held ({store}, waits): the rest of pass 2 outlasted the restore's wait on \
                     this machine, so the restore refused before the pass ended: {restored}"
                )));
            }
            if restored != format!("posts={posts}") {
                wrong.push(format!(
                    "the restore let go on once the pass ended is not whole at pass 2 ({posts} \
                     posts): {restored}"
                ));
            }
        }
        Order::Refuses => {
            if !refused_late {
                wrong.push(format!(
                    "the restore beside a pass stopped until it ended did not refuse, saying it \
                     waited: {restored}"
                ));
            }
            if left {
                wrong.push("the restore that refused left something in its folder".to_owned());
            }
        }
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
        "held ({store}, {name}): pass 2 stopped before write {when} of its log ({per:?} per \
         pass), a restore begun beside it with the record's last {IN_FLIGHT} bytes not yet written"
    );
    if wrong.is_empty() {
        println!(
            "{said}; the restore {}, nothing was cut, and the passes after it are whole",
            if order == Order::Waits {
                "waited for the pass and is whole".to_owned()
            } else {
                restored.chars().take(170).collect::<String>()
            }
        );
        Ok(())
    } else {
        Err(fault(format!(
            "{said}; it failed:\n  {}\nwhat the site said:\n{site}",
            wrong.join("\n  ")
        )))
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

/// A pass that found a restore or a check reading the folder and did
/// nothing, said so.
fn skipped(pass: &wasp::backup::Pass) -> bool {
    pass.skipped
        && !pass.finished
        && matches!(&pass.made, Err(e)
            if e.contains("is being read by a restore or a check") && e.contains("this pass is skipped"))
}

/// The prints of the folder's files, its lock file left out: a pass may
/// make that, and nothing else, while a restore reads.
fn prints_but_lock(to: &Path) -> std::collections::BTreeMap<String, u64> {
    super::all_prints(to)
        .into_iter()
        .filter(|(f, _)| !f.ends_with(wasp::backup::LOCK))
        .collect()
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
            if began.elapsed() > FAILSAFE {
                eprintln!(
                    "held --restore: the test timed out and proves nothing: the restore never \
                     reached its first read of the log"
                );
                std::process::exit(2);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let before = prints_but_lock(&to);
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
            let counted = now > failed_before;
            if k < 2 {
                if !skipped(&p) {
                    wrong.push(format!(
                        "pass {r} was not skipped beside the stopped restore"
                    ));
                }
                if counted {
                    wrong.push(format!(
                        "pass {r}, skipped number {}, counted as a failure",
                        k + 1
                    ));
                }
            } else {
                let said_so =
                    matches!(&p.made, Err(e) if e.contains("3 backup passes in a row skipped"));
                if p.skipped || p.finished || !said_so || now != failed_before + 1 {
                    wrong.push(format!(
                        "pass {r}, the third in a row beside the restore, was not a failure counted \
                         once and said as 3 passes in a row skipped"
                    ));
                }
            }
        }
        let after = prints_but_lock(&to);
        if after != before {
            let changed: Vec<&String> = after
                .iter()
                .filter(|(f, p)| before.get(*f) != Some(p))
                .map(|(f, _)| f)
                .chain(before.keys().filter(|f| !after.contains_key(*f)))
                .take(12)
                .collect();
            wrong.push(format!(
                "a pass beside the restore changed the backup folder (its lock file aside): {changed:?}"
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
            "{what}; two skipped, the third a failure said as such, nothing changed, the restore \
             whole, the pass after it as usual"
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
