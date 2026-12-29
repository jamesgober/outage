//! One kernel run split across jobs, for a workload whose crash states take
//! longer to check than one job may run.
//!
//! `record` runs the workload once on a logged device, exactly as `kernel`
//! does, and keeps the device's log and the acknowledgements instead of
//! checking. It counts the crash states the log holds with the same
//! replay settings.
//!
//! `shard --index K --of N` replays that log and checks state `i` when
//! `i % N == K`: the N shards together check every state `kernel` would,
//! each once. A shard's share of `--second` (the second power cuts during
//! recovery) is spread evenly over its states. A second power cut is
//! replayed onto the first state's image: the state is written through a
//! logged device of its own first, so the recovery log starts with it.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::Duration,
};

use outage::{
    Acks, Outage,
    kernel::{FileSystem, Kernel, Log, Replayer},
};

use crate::{Ack, Options, Version, Writer, batches_said, run_check, run_workload, text};

/// The logged device: `Kernel::new`'s size and log size.
const SIZE: u64 = 512 << 20;
const LOG_SIZE: u64 = 2 << 30;

/// Second power cuts are replayed with at most this many subsets and tears
/// at each entry, as `Budget::new(8, ..)` gives `kernel`.
const PER_POINT: usize = 8;

/// The tears per write `Kernel::new` and `Replayer::new` use.
const TEARS: usize = 3;

/// The acknowledgements the workload pushed, kept while recording.
static RECORDED: Mutex<Option<Vec<Ack>>> = Mutex::new(None);

/// Pushes `ack`, and keeps it when recording.
pub(crate) fn push(acks: &mut Acks<Ack>, ack: Ack) {
    if let Some(kept) = RECORDED.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
        kept.push(ack.clone());
    }
    acks.push(ack);
}

/// What the record's check answers, so the run stops at its first state.
const STOP: &str = "recorded: the run stops at its first crash state";

fn replayer(options: &Options, work: &Path) -> Replayer {
    Replayer::new(work, SIZE)
        .subsets(options.subsets)
        .tears(TEARS)
        .block(options.block)
        .seed(0)
}

fn fs_name(fs: FileSystem) -> &'static str {
    match fs {
        FileSystem::Xfs => "xfs",
        _ => "ext4",
    }
}

fn store_name(options: &Options) -> &'static str {
    if options.sealed { "sealed" } else { "plain" }
}

/// The workload on a logged device; the log, the acknowledgements and the
/// number of crash states go to `--out`.
pub(crate) fn record(options: &Options) -> Result<(), String> {
    let out = options.out.as_deref().ok_or("--out DIR is missing")?;
    *RECORDED.lock().unwrap_or_else(|p| p.into_inner()) = Some(Vec::new());
    let kernel = Kernel::new(&options.work, &options.mount)
        .file_system(options.fs)
        .subsets(options.subsets)
        .block(options.block);
    let (sealed, writer) = (options.sealed, &options.writer);
    let result = Outage::new().kernel(kernel).without_recovery_crashes().run(
        |dir: &Path, acks: &mut Acks<Ack>| run_workload(dir, acks, sealed, writer),
        |_: &Path, _: &[Ack]| Err::<(), _>(STOP),
    );
    match result {
        Err(outage::Error::Failed(failure)) if failure.message() == STOP => {}
        Err(outage::Error::Failed(failure)) => {
            return Err(format!("the record stopped on {}", failure.message()));
        }
        Err(other) => return Err(text(other)),
        Ok(_) => return Err("the record went on past its first crash state".to_owned()),
    }
    let acks = RECORDED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
        .ok_or("nothing was recorded")?;
    std::fs::create_dir_all(out).map_err(text)?;
    let log_path = out.join("log.img");
    let copied = Command::new("cp")
        .arg("--sparse=always")
        .arg("--")
        .arg(options.work.join("outage-log.img"))
        .arg(&log_path)
        .status()
        .map_err(text)?;
    if !copied.success() {
        return Err("the device log could not be copied".to_owned());
    }
    let mut lines = String::new();
    for ack in &acks {
        lines.push_str(&ack_line(ack));
        lines.push('\n');
    }
    std::fs::write(out.join("acks.txt"), lines).map_err(text)?;

    // The states, counted with the replay the shards use.
    let log = Log::open(&log_path).map_err(text)?;
    let count = options.work.join("count");
    std::fs::create_dir_all(&count).map_err(text)?;
    let report = replayer(options, &count)
        .run(&log, &acks, |_, _| Ok(()))
        .map_err(text)?;
    let info = format!(
        "fs {}\nstore {}\nstates {}\noperations {}\nacks {}\n",
        fs_name(options.fs),
        store_name(options),
        report.states_checked,
        report.operations,
        acks.len()
    );
    std::fs::write(out.join("info.txt"), &info).map_err(text)?;
    println!(
        "recorded ({}, {}, on {}): {} operations, {} acknowledgements, {} crash points, \
         {} crash states to check",
        store_name(options),
        writer.label(),
        fs_name(options.fs),
        report.operations,
        acks.len(),
        report.crash_points,
        report.states_checked
    );
    if let Writer::Threads(_) = writer {
        println!("{}", batches_said());
    }
    Ok(())
}

/// One line of `acks.txt`.
fn ack_line(ack: &Ack) -> String {
    match ack {
        Ack::Ready => "ready".to_owned(),
        Ack::SaveTry { w, r } => format!("save-try {w} {r}"),
        Ack::Saved { w, r } => format!("saved {w} {r}"),
        Ack::BatchTry { n, saves } => {
            let mut line = format!("batch-try {n}");
            for (w, r) in saves {
                line.push_str(&format!(" {w}:{r}"));
            }
            line
        }
        Ack::Batch { n } => format!("batch {n}"),
        Ack::Child { save, slug } => format!(
            "child {} {slug}",
            match save {
                Version::One => 1,
                Version::Two => 2,
                Version::Moved => 3,
            }
        ),
        Ack::Killed => "killed".to_owned(),
        Ack::Closed => "closed".to_owned(),
    }
}

fn parse_ack(line: &str) -> Option<Ack> {
    let words: Vec<&str> = line.split(' ').collect();
    let num = |s: &str| s.parse::<usize>().ok();
    Some(match words[..] {
        ["ready"] => Ack::Ready,
        ["save-try", w, r] => Ack::SaveTry {
            w: num(w)?,
            r: num(r)?,
        },
        ["saved", w, r] => Ack::Saved {
            w: num(w)?,
            r: num(r)?,
        },
        ["batch-try", n, ..] => Ack::BatchTry {
            n: num(n)?,
            saves: words[2..]
                .iter()
                .map(|s| {
                    let (w, r) = s.split_once(':')?;
                    Some((num(w)?, num(r)?))
                })
                .collect::<Option<_>>()?,
        },
        ["batch", n] => Ack::Batch { n: num(n)? },
        ["child", save, slug] => Ack::Child {
            save: match save {
                "1" => Version::One,
                "2" => Version::Two,
                "3" => Version::Moved,
                _ => return None,
            },
            slug: slug.to_owned(),
        },
        ["killed"] => Ack::Killed,
        ["closed"] => Ack::Closed,
        _ => return None,
    })
}

/// Checks this shard's crash states of the recorded log in `--from`.
pub(crate) fn shard(options: &Options) -> Result<(), String> {
    let from = options.from.as_deref().ok_or("--from DIR is missing")?;
    let (index, of) = match (options.index, options.of) {
        (Some(k), Some(n)) if n > 0 && k < n => (k, n),
        _ => return Err("--index K --of N, with K below N".to_owned()),
    };
    let info = std::fs::read_to_string(from.join("info.txt")).map_err(text)?;
    let field = |name: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
            .map(str::to_owned)
            .ok_or(format!("info.txt has no {name}"))
    };
    if field("fs")? != fs_name(options.fs) || field("store")? != store_name(options) {
        return Err(format!(
            "the record is of {} on {}, the shard of {} on {}",
            field("store")?,
            field("fs")?,
            store_name(options),
            fs_name(options.fs)
        ));
    }
    let states: usize = field("states")?.parse().map_err(text)?;
    let acks: Vec<Ack> = std::fs::read_to_string(from.join("acks.txt"))
        .map_err(text)?
        .lines()
        .map(|l| parse_ack(l).ok_or(format!("acks.txt: {l:?}")))
        .collect::<Result<_, _>>()?;
    let log = Log::open(from.join("log.img")).map_err(text)?;

    let first = options.work.join("first");
    std::fs::create_dir_all(&first).map_err(text)?;
    // This shard's states, and its share of the second power cuts.
    let mine = states.saturating_sub(index).div_ceil(of);
    let budget = options.second / of + usize::from(index < options.second % of);
    let trouble: RefCell<Option<String>> = RefCell::new(None);
    let (mut walked, mut checked, mut seconds, mut recoveries) = (0usize, 0usize, 0usize, 0usize);
    let outcome = replayer(options, &first).run(&log, &acks, |image, acked| {
        let i = walked;
        walked += 1;
        if i % of != index {
            return Ok(());
        }
        checked += 1;
        let j = i / of;
        let share = (j + 1) * budget / mine.max(1) - j * budget / mine.max(1);
        if share == 0 {
            return mounted_check(options, image, acked, &trouble);
        }
        let recovery_log = logged_check(options, image, acked, &trouble)?;
        recoveries += 1;
        seconds += second(options, &recovery_log, acked, share, i, &trouble)?;
        Ok(())
    });
    if let Some(trouble) = trouble.take() {
        return Err(trouble);
    }
    match outcome {
        Ok(_) => {}
        Err(outage::Error::Failed(failure)) => {
            let replay = format!(
                "replay: the recorded log in a directory DIR, then\n  wasp-saves-case shard \
                 --index {index} --of {of} --from DIR --fs {} --work WORK --mount MOUNT {}{} \
                 --subsets {} --block {} --second {}",
                fs_name(options.fs),
                if options.sealed { "--sealed " } else { "" },
                match &options.writer {
                    Writer::Threads(n) => format!("--writers {n}"),
                    Writer::Child { .. } => "--child -".to_owned(),
                },
                options.subsets,
                options.block,
                options.second
            );
            return Err(options.failed(
                &format!(
                    "power cut, shard {index} of {of}, crash state {}",
                    walked - 1
                ),
                &format!("{failure}\n{replay}"),
            ));
        }
        Err(other) => return Err(text(other)),
    }
    if walked != states {
        return Err(format!(
            "the replay walked {walked} crash states; the record counted {states}"
        ));
    }
    println!(
        "shard {index} of {of} ({}, {}, on {}): {checked} crash states checked of {states} \
         (every {of}th from {index}), {seconds} more after a second crash during recovery, \
         in {recoveries} recoveries",
        store_name(options),
        options.writer.label(),
        fs_name(options.fs)
    );
    println!("{checked} crash states checked");
    println!(
        "shard-result index={index} of={of} states={states} checked={checked} second={seconds} budget={budget}"
    );
    println!("checks run, by where the crash fell:");
    for (phase, n) in crate::PHASES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
    {
        println!("  {n:>7}  {phase}");
    }
    Ok(())
}

/// A root command; its output.
fn root(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new("sudo")
        .arg("-n")
        .arg(program)
        .args(args)
        .output()
        .map_err(|e| format!("sudo {program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(format!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn path_text(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or(format!("{} is not UTF-8", path.display()))
}

fn unmount(at: &Path) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..100 {
        match root("umount", &[path_text(at)?]) {
            Ok(_) => return Ok(()),
            Err(e) => last = e,
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(last)
}

/// The check, guarded as outage guards it.
fn guarded(options: &Options, acked: &[Ack]) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(|| {
        run_check(&options.mount, acked, options.sealed, &options.writer)
    })) {
        Ok(outcome) => outcome,
        Err(panic) => Err(format!(
            "the check panicked: {}",
            panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("(no message)")
        )),
    }
}

/// Mounts the image as `kernel` does and runs the check on it.
fn mounted_check(
    options: &Options,
    image: &Path,
    acked: &[Ack],
    trouble: &RefCell<Option<String>>,
) -> Result<(), String> {
    let mount_options = match options.fs {
        FileSystem::Xfs => "loop,nosuid,nodev,nouuid",
        _ => "loop,nosuid,nodev",
    };
    root(
        "mount",
        &[
            "-o",
            mount_options,
            path_text(image)?,
            path_text(&options.mount)?,
        ],
    )
    .map_err(|e| format!("the file system does not mount: {e}"))?;
    let checked = guarded(options, acked);
    if let Err(e) = unmount(&options.mount) {
        *trouble.borrow_mut() = Some(format!("could not unmount the state: {e}"));
        return Err("could not unmount the state".to_owned());
    }
    checked
}

/// A `log-writes` device over two fresh images, torn down however the
/// check ends.
struct Logged {
    name: String,
    loops: Vec<String>,
    mounted: Option<PathBuf>,
}

impl Logged {
    fn teardown(&mut self) -> Result<(), String> {
        if let Some(at) = self.mounted.take() {
            unmount(&at)?;
        }
        if !self.name.is_empty() {
            root("dmsetup", &["remove", "--retry", &self.name])?;
            self.name.clear();
        }
        while let Some(device) = self.loops.pop() {
            root("losetup", &["-d", &device])?;
        }
        Ok(())
    }
}

impl Drop for Logged {
    fn drop(&mut self) {
        let _ = self.teardown();
    }
}

fn fresh_image(path: &Path, len: u64) -> Result<(), String> {
    let _ = std::fs::remove_file(path);
    std::fs::File::create(path)
        .and_then(|f| f.set_len(len))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Writes the crash state `image` through a logged device of its own,
/// mounts it and runs the check, so that what the mount and the check
/// write is logged. The log has the mark `a0` where the check starts and
/// `a1` where it has returned. The log's path, or the check's message.
fn logged_check(
    options: &Options,
    image: &Path,
    acked: &[Ack],
    trouble: &RefCell<Option<String>>,
) -> Result<PathBuf, String> {
    let fail = |e: String| {
        *trouble.borrow_mut() = Some(format!("the logged check could not be set up: {e}"));
        "the logged check could not be set up".to_owned()
    };
    let dir = options.work.join("recovery");
    std::fs::create_dir_all(&dir).map_err(|e| fail(text(e)))?;
    let (data, log) = (dir.join("data.img"), dir.join("log.img"));
    fresh_image(&data, SIZE).map_err(fail)?;
    fresh_image(&log, LOG_SIZE).map_err(fail)?;
    let mut logged = Logged {
        name: String::new(),
        loops: Vec::new(),
        mounted: None,
    };
    let data_loop = root("losetup", &["--show", "-f", path_text(&data)?]).map_err(fail)?;
    logged.loops.push(data_loop.clone());
    let log_loop = root("losetup", &["--show", "-f", path_text(&log)?]).map_err(fail)?;
    logged.loops.push(log_loop.clone());
    let name = format!("wasp-shard-{}", std::process::id());
    let table = format!("0 {} log-writes {data_loop} {log_loop}", SIZE / 512);
    root("dmsetup", &["create", &name, "--table", &table]).map_err(fail)?;
    logged.name = name.clone();
    let device = format!("/dev/mapper/{name}");
    root(
        "dd",
        &[
            &format!("if={}", path_text(image)?),
            &format!("of={device}"),
            "bs=1M",
            "conv=sparse,fsync",
            "status=none",
        ],
    )
    .map_err(fail)?;
    // noatime: a check that only reads must log nothing.
    let mount_options = match options.fs {
        FileSystem::Xfs => "noatime,nosuid,nodev,nouuid",
        _ => "noatime,nosuid,nodev",
    };
    let at = path_text(&options.mount)?;
    if let Err(e) = root("mount", &["-o", mount_options, &device, at]) {
        logged.teardown().map_err(fail)?;
        return Err(format!("the file system does not mount: {e}"));
    }
    logged.mounted = Some(options.mount.clone());
    root("sync", &["-f", at]).map_err(fail)?;
    root("dmsetup", &["message", &name, "0", "mark", "a0"]).map_err(fail)?;
    let checked = guarded(options, acked);
    if checked.is_ok() {
        root("sync", &["-f", at]).map_err(fail)?;
        root("dmsetup", &["message", &name, "0", "mark", "a1"]).map_err(fail)?;
    }
    logged.teardown().map_err(fail)?;
    let _ = std::fs::remove_file(&data);
    checked.map(|()| log)
}

/// Up to `share` states of a second power cut during the check's own
/// writes, picked from all of them with a seed of the first state's.
/// How many were checked.
fn second(
    options: &Options,
    recovery_log: &Path,
    acked: &[Ack],
    share: usize,
    state: usize,
    trouble: &RefCell<Option<String>>,
) -> Result<usize, String> {
    let log = Log::open(recovery_log).map_err(|e| {
        *trouble.borrow_mut() = Some(format!("the recovery log does not open: {e}"));
        "the recovery log does not open".to_owned()
    })?;
    let dir = options.work.join("second");
    std::fs::create_dir_all(&dir).map_err(text)?;
    let seed = (state as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let replay = Replayer::new(&dir, SIZE)
        .subsets(options.subsets.min(PER_POINT))
        .tears(TEARS.min(PER_POINT))
        .block(options.block)
        .seed(seed);
    // The marks: the check starts, the check has returned. States after
    // the second are the unmount's, which no crash during recovery leaves.
    let marks = [(), ()];
    let mut during = 0;
    let counted = replay.run(&log, &marks, |_, seen| {
        if seen.len() == 1 {
            during += 1;
        }
        Ok(())
    });
    if let Err(e) = counted {
        *trouble.borrow_mut() = Some(format!("the recovery log does not replay: {e}"));
        return Err("the recovery log does not replay".to_owned());
    }
    let picked = pick(during, share, seed);
    let (mut k, mut n) = (0usize, 0usize);
    let outcome = replay.run(&log, &marks, |image, seen| {
        if seen.len() != 1 {
            return Ok(());
        }
        let me = k;
        k += 1;
        if !picked.contains(&me) {
            return Ok(());
        }
        n += 1;
        mounted_check(options, image, acked, trouble)
    });
    match outcome {
        Ok(_) => Ok(n),
        Err(outage::Error::Failed(failure)) => Err(format!(
            "a second power cut, while the check recovered this state, leaves one it \
             rejects: recovery state {} of {during}\n{failure}",
            k - 1
        )),
        Err(other) => {
            *trouble.borrow_mut() = Some(format!("the recovery replay stopped: {other}"));
            Err("the recovery replay stopped".to_owned())
        }
    }
}

/// `share` of `0..all`, picked with `seed`; all of them when they fit.
fn pick(all: usize, share: usize, seed: u64) -> BTreeSet<usize> {
    if share >= all {
        return (0..all).collect();
    }
    let mut x = seed | 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut picked = BTreeSet::new();
    while picked.len() < share {
        let _ = picked.insert((next() % all as u64) as usize);
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_ack_reads_back() {
        let acks = [
            Ack::Ready,
            Ack::SaveTry { w: 3, r: 5 },
            Ack::Saved { w: 0, r: 1 },
            Ack::BatchTry {
                n: 7,
                saves: vec![(1, 2), (3, 4)],
            },
            Ack::BatchTry {
                n: 8,
                saves: Vec::new(),
            },
            Ack::Batch { n: 7 },
            Ack::Child {
                save: Version::Moved,
                slug: "c2-10".to_owned(),
            },
            Ack::Child {
                save: Version::One,
                slug: "c0-1".to_owned(),
            },
            Ack::Killed,
            Ack::Closed,
        ];
        for ack in acks {
            assert_eq!(parse_ack(&ack_line(&ack)), Some(ack));
        }
    }

    #[test]
    fn the_shards_split_the_states_and_the_second_cuts() {
        for (states, of, second) in [(0, 6, 2000), (5, 6, 2000), (25_001, 6, 2000), (7, 3, 0)] {
            let mut each = vec![0usize; states];
            let mut seconds = 0;
            for index in 0..of {
                let mine = usize::saturating_sub(states, index).div_ceil(of);
                let budget = second / of + usize::from(index < second % of);
                for i in (index..states).step_by(of) {
                    each[i] += 1;
                    let j = i / of;
                    seconds += (j + 1) * budget / mine.max(1) - j * budget / mine.max(1);
                }
                assert_eq!((index..states).step_by(of).count(), mine);
            }
            assert!(each.iter().all(|&n| n == 1));
            assert_eq!(seconds, if states >= of { second } else { seconds });
        }
        assert_eq!(pick(10, 3, 99).len(), 3);
        assert_eq!(pick(3, 10, 99).len(), 3);
    }
}
