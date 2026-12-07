//! Rebuilds the device as a crash would have left it, from a
//! `dm-log-writes` log, and checks each state.

use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use super::log::{Entry, Log};
use crate::{
    rng::Rng,
    run::{Error, Failure, Report},
};

/// Which members of a run of `k` cached writes a crash before their flush
/// could have kept, besides none and all (the prefix states cover those):
/// at most `cap` distinct subsets, each sorted. Every proper subset when
/// they fit; otherwise each write alone and all but each one (as many as
/// fit), then seeded random subsets.
///
/// ```
/// // Three writes: the six subsets that are neither empty nor all three.
/// assert_eq!(outage::kernel::subsets(3, 16, 0).len(), 6);
/// // Too many to list: capped, each write alone first.
/// let some = outage::kernel::subsets(10, 8, 0);
/// assert_eq!(some.len(), 8);
/// assert_eq!(some[0], vec![0]);
/// ```
#[must_use]
pub fn subsets(k: usize, cap: usize, seed: u64) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    if k < 2 || cap == 0 {
        return out;
    }
    if k < 63 && (1u64 << k) - 2 <= cap as u64 {
        for mask in 1..(1u64 << k) - 1 {
            out.push((0..k).filter(|i| mask & (1 << i) != 0).collect());
        }
        return out;
    }
    let mut seen = BTreeSet::new();
    let mut add = |s: Vec<usize>, out: &mut Vec<Vec<usize>>| {
        if out.len() < cap && !s.is_empty() && s.len() < k && seen.insert(s.clone()) {
            out.push(s);
        }
    };
    for i in 0..k {
        add(vec![i], &mut out);
        add((0..k).filter(|j| *j != i).collect(), &mut out);
    }
    let mut rng = Rng::new(seed);
    // Bounded: duplicates are skipped, never retried for ever.
    for _ in 0..cap.saturating_mul(8) {
        if out.len() == cap {
            break;
        }
        let s: Vec<usize> = (0..k).filter(|_| rng.next() >> 63 == 1).collect();
        add(s, &mut out);
    }
    out
}

/// How a replay explores a log.
#[derive(Debug, Clone)]
pub struct Replayer {
    work: PathBuf,
    size: u64,
    subsets: usize,
    tears: usize,
    seed: u64,
}

impl Replayer {
    /// A replay onto images of `size` bytes (the size of the logged device),
    /// built in the directory `work`. 16 subsets per run of cached writes,
    /// no tears, seed 0.
    #[must_use]
    pub fn new(work: impl Into<PathBuf>, size: u64) -> Self {
        Self {
            work: work.into(),
            size,
            subsets: 16,
            tears: 0,
            seed: 0,
        }
    }

    /// The most subsets checked for one run of cached writes; `0` checks
    /// prefix states only.
    #[must_use]
    pub fn subsets(mut self, cap: usize) -> Self {
        self.subsets = cap;
        self
    }

    /// Also checks, for each cached write, up to `per_write` states in which
    /// only its first sectors reached the device (everything before the
    /// write kept, nothing after it). Off (`0`) by default.
    #[must_use]
    pub fn tears(mut self, per_write: usize) -> Self {
        self.tears = per_write;
        self
    }

    /// Mixed into the seed of each run's random subsets. With `0` the
    /// subsets are those of a run's first entry index alone.
    #[must_use]
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Replays `log` and calls `check_image` on a copy of the device for
    /// each crash state, with the acknowledgements whose marks precede it.
    ///
    /// Acknowledgement `n` is the mark `a<n>` in the log; other marks are
    /// ignored. States start at the first acknowledgement's mark:
    ///
    /// - after **every** entry from there on, the device as the log has it
    ///   up to and including that entry;
    /// - for each run of cached writes, the device with only some of them
    ///   applied (in log order), as [`subsets`] chooses;
    /// - with [`tears`](Self::tears), each cached write cut short.
    ///
    /// `check_image` gets the path of the image file; mounting it is the
    /// caller's part (the kernel backend does it with `mount -o loop`). An
    /// image that passes is removed; the failing one is kept and named in
    /// the [`Failure`].
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] for the first state `check_image` rejects;
    /// [`Error::Io`] if an image cannot be built or the log's marks do not
    /// match `acks` (missing, or out of order).
    pub fn run<A>(
        &self,
        log: &Log,
        acks: &[A],
        mut check_image: impl FnMut(&Path, &[A]) -> Result<(), String>,
    ) -> Result<Report, Error> {
        let entries = log.entries();
        let base_path = self.work.join("outage-base.img");
        let state_path = self.work.join("outage-state.img");
        let base = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&base_path)?;
        base.set_len(self.size)?;
        let mut report = Report {
            operations: entries.len(),
            acknowledgements: acks.len(),
            crash_points: 0,
            states_checked: 0,
            duplicates_skipped: 0,
            exhaustive: false,
            seed: self.seed,
            recovery_crash_points: 0,
            recovery_states_checked: 0,
            recovery_exhaustive: false,
        };
        let mut passed = 0usize;
        let mut run_end = 0usize;
        for (n, entry) in entries.iter().enumerate() {
            let acked = acks.get(..passed).unwrap_or(acks);
            if passed > 0 && n >= run_end && entry.is_cached_write() {
                run_end = n + entries[n..]
                    .iter()
                    .take_while(|e| e.is_cached_write())
                    .count();
                let run = &entries[n..run_end];
                for kept in subsets(run.len(), self.subsets, self.seed ^ n as u64) {
                    let extra: Vec<(&Entry, u64)> =
                        kept.iter().map(|i| (&run[*i], run[*i].len())).collect();
                    report.states_checked += 1;
                    self.state(
                        log,
                        &base_path,
                        &state_path,
                        &extra,
                        acked,
                        &mut check_image,
                    )
                    .map_err(|outcome| {
                        outcome.into_error(|message| {
                            self.failure(
                                entries,
                                run_end - 1,
                                passed,
                                message,
                                vec![format!(
                                    "of the {} writes cached before entry {run_end}, only {kept:?} \
                                     reached the device (the run starts at entry {n})",
                                    run.len()
                                )],
                                &state_path,
                            )
                        })
                    })?;
                }
            }
            if passed > 0 && self.tears > 0 && entry.is_cached_write() {
                let sectors = entry.len() / log.sector_size();
                let mut cuts = vec![1, sectors / 2, sectors.saturating_sub(1)];
                cuts.retain(|c| *c > 0 && *c < sectors);
                cuts.dedup();
                for cut in cuts.into_iter().take(self.tears) {
                    let extra = [(entry, cut * log.sector_size())];
                    report.states_checked += 1;
                    self.state(
                        log,
                        &base_path,
                        &state_path,
                        &extra,
                        acked,
                        &mut check_image,
                    )
                    .map_err(|outcome| {
                        outcome.into_error(|message| {
                            self.failure(
                                entries,
                                n,
                                passed,
                                message,
                                vec![format!(
                                    "entry {n} was torn: its first {cut} of {sectors} sectors \
                                     reached the device, nothing after it"
                                )],
                                &state_path,
                            )
                        })
                    })?;
                }
            }
            log.apply(&base, entry)?;
            if let Some(number) = entry
                .mark()
                .and_then(|m| m.strip_prefix('a')?.parse::<usize>().ok())
            {
                if number != passed || number >= acks.len() {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "outage: the log's mark a{number} is out of order: {passed} of {} \
                             acknowledgements were marked before it",
                            acks.len()
                        ),
                    )));
                }
                passed += 1;
            }
            if passed == 0 {
                continue;
            }
            let acked = acks.get(..passed).unwrap_or(acks);
            report.crash_points += 1;
            report.states_checked += 1;
            self.state(log, &base_path, &state_path, &[], acked, &mut check_image)
                .map_err(|outcome| {
                    outcome.into_error(|message| {
                        self.failure(entries, n, passed, message, Vec::new(), &state_path)
                    })
                })?;
        }
        drop(base);
        std::fs::remove_file(&base_path)?;
        if passed != acks.len() {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "outage: the log holds the marks of {passed} of {} acknowledgements",
                    acks.len()
                ),
            )));
        }
        Ok(report)
    }

    /// Copies the base image, applies `extra` (entry, bytes of it), and
    /// checks the copy. The copy is removed if it passes.
    fn state<A>(
        &self,
        log: &Log,
        base: &Path,
        state: &Path,
        extra: &[(&Entry, u64)],
        acked: &[A],
        check_image: &mut impl FnMut(&Path, &[A]) -> Result<(), String>,
    ) -> Result<(), Outcome> {
        copy_image(base, state).map_err(Outcome::Broken)?;
        if !extra.is_empty() {
            let image: File = OpenOptions::new()
                .write(true)
                .open(state)
                .map_err(Outcome::Broken)?;
            for (entry, bytes) in extra {
                log.apply_part(&image, entry, *bytes)
                    .map_err(Outcome::Broken)?;
            }
        }
        check_image(state, acked).map_err(Outcome::Rejected)?;
        std::fs::remove_file(state).map_err(Outcome::Broken)
    }

    fn failure(
        &self,
        entries: &[Entry],
        point: usize,
        acknowledged: usize,
        message: String,
        lost: Vec<String>,
        kept_at: &Path,
    ) -> Failure {
        let first = point.saturating_sub(39);
        let mut trace = Vec::new();
        if first > 0 {
            trace.push(format!("... {first} earlier log entries"));
        }
        for (i, e) in entries.iter().enumerate().take(point + 1).skip(first) {
            trace.push(format!("{i:>5}  {}", e.describe()));
        }
        Failure {
            message,
            point,
            operations: entries.len(),
            at: entries.get(point).map(Entry::describe).unwrap_or_default(),
            acknowledged,
            lost,
            trace,
            replay: None,
            seed: self.seed,
            rules: "dm-log-writes: the device after each logged entry, and subsets of the \
                    writes cached before each flush"
                .to_owned(),
            image: None,
            kept_at: Some(kept_at.to_path_buf()),
            recovery: None,
        }
    }
}

/// Why a state did not pass.
enum Outcome {
    /// The check rejected it.
    Rejected(String),
    /// The image could not be built.
    Broken(io::Error),
}

impl Outcome {
    /// The run's error: a failure built from the check's message, or the
    /// harness's own error.
    fn into_error(self, failure: impl FnOnce(String) -> Failure) -> Error {
        match self {
            Outcome::Rejected(message) => Error::Failed(Box::new(failure(message))),
            Outcome::Broken(e) => Error::Io(e),
        }
    }
}

/// Copies a device image, keeping it sparse where the platform's `cp` can.
fn copy_image(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let done = std::process::Command::new("cp")
            .arg("--sparse=always")
            .arg(from)
            .arg(to)
            .status()?;
        if done.success() {
            return Ok(());
        }
    }
    std::fs::copy(from, to).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::log::testlog::Builder;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("outage-replay-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn log_of(dir: &Path, b: &Builder) -> Log {
        std::fs::write(dir.join("log"), b.bytes()).unwrap();
        Log::open(&dir.join("log")).unwrap()
    }

    /// The reference: store-io's `subsets` (tests/crash.rs),
    /// copied to compare against.
    fn store_io_subsets(k: usize, cap: usize, seed: u64) -> Vec<Vec<usize>> {
        let mut out: Vec<Vec<usize>> = Vec::new();
        if k < 2 || cap == 0 {
            return out;
        }
        if k < 63 && (1u64 << k) - 2 <= cap as u64 {
            for mask in 1..(1u64 << k) - 1 {
                out.push((0..k).filter(|i| mask & (1 << i) != 0).collect());
            }
            return out;
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut add = |s: Vec<usize>, out: &mut Vec<Vec<usize>>| {
            if out.len() < cap && !s.is_empty() && s.len() < k && seen.insert(s.clone()) {
                out.push(s);
            }
        };
        for i in 0..k {
            add(vec![i], &mut out);
            add((0..k).filter(|j| *j != i).collect(), &mut out);
        }
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        for _ in 0..cap.saturating_mul(8) {
            if out.len() == cap {
                break;
            }
            let s: Vec<usize> = (0..k).filter(|_| next() >> 63 == 1).collect();
            add(s, &mut out);
        }
        out
    }

    #[test]
    fn test_subsets_match_store_io_for_the_same_inputs() {
        for k in [0usize, 1, 2, 3, 6, 7, 10, 40, 200] {
            for cap in [0usize, 1, 16, 64, 126] {
                for seed in [0u64, 1, 99, 12_345] {
                    assert_eq!(
                        subsets(k, cap, seed),
                        store_io_subsets(k, cap, seed),
                        "k {k} cap {cap} seed {seed}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_subsets_are_proper_distinct_and_bounded() {
        assert!(subsets(1, 16, 1).is_empty());
        assert_eq!(subsets(3, 16, 1).len(), 6);
        for (k, cap) in [(5usize, 16usize), (7, 16), (40, 64), (200, 64)] {
            let s = subsets(k, cap, 3);
            assert_eq!(s.len(), cap);
            let distinct: BTreeSet<_> = s.iter().collect();
            assert_eq!(distinct.len(), s.len());
            assert!(s.iter().all(|x| !x.is_empty() && x.len() < k));
            assert!(s.iter().all(|x| x.windows(2).all(|w| w[0] < w[1])));
        }
    }

    /// The image as one byte per sector, for comparing states.
    fn sectors(image: &Path) -> Vec<u8> {
        std::fs::read(image)
            .unwrap()
            .chunks(512)
            .map(|c| c[0])
            .collect()
    }

    #[test]
    fn test_replay_checks_a_prefix_state_after_every_entry_from_the_first_ack() {
        let dir = temp("prefix");
        let mut b = Builder::new(512);
        // Before the first ack: not checked. Then FUA, a mark, a flush.
        let _ = b
            .write(0, 1, 1, true)
            .mark("a0")
            .write(1, 1, 2, true)
            .mark("other")
            .mark("a1")
            .flush();
        let log = log_of(&dir, &b);
        let mut states = Vec::new();
        let report = Replayer::new(&dir, 4 * 512)
            .run(&log, &["first", "second"], |image, acked| {
                states.push((sectors(image), acked.to_vec()));
                Ok(())
            })
            .unwrap();
        assert_eq!((report.crash_points, report.states_checked), (5, 5));
        assert_eq!(states[0], (vec![1, 0, 0, 0], vec!["first"]));
        assert_eq!(states[1], (vec![1, 2, 0, 0], vec!["first"]));
        assert_eq!(states[2].1, vec!["first"]);
        assert_eq!(states[3], (vec![1, 2, 0, 0], vec!["first", "second"]));
        assert_eq!(states.len(), 5);
        assert!(!dir.join("outage-base.img").exists());
        assert!(!dir.join("outage-state.img").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_checks_subsets_of_each_run_of_cached_writes_once() {
        let dir = temp("subsets");
        let mut b = Builder::new(512);
        let _ = b
            .mark("a0")
            .write(0, 1, 1, false)
            .write(1, 1, 2, false)
            .write(2, 1, 3, false)
            .flush();
        let log = log_of(&dir, &b);
        let mut states = Vec::new();
        let report = Replayer::new(&dir, 3 * 512)
            .run(&log, &[()], |image, _| {
                states.push(sectors(image));
                Ok(())
            })
            .unwrap();
        // The mark, then six proper subsets of the run, then four prefixes.
        assert_eq!(report.states_checked, 1 + 6 + 4);
        assert_eq!(report.crash_points, 5);
        let subset_states: BTreeSet<Vec<u8>> = states[1..7].iter().cloned().collect();
        let want: BTreeSet<Vec<u8>> = [
            vec![1, 0, 0],
            vec![0, 2, 0],
            vec![1, 2, 0],
            vec![0, 0, 3],
            vec![1, 0, 3],
            vec![0, 2, 3],
        ]
        .into_iter()
        .collect();
        assert_eq!(subset_states, want);
        assert_eq!(
            &states[7..],
            &[vec![1, 0, 0], vec![1, 2, 0], vec![1, 2, 3], vec![1, 2, 3]]
        );
        // Prefix states only.
        let only = Replayer::new(&dir, 3 * 512)
            .subsets(0)
            .run(&log, &[()], |_, _| Ok(()))
            .unwrap();
        assert_eq!(only.states_checked, 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_tears_a_cached_write_at_sector_boundaries() {
        let dir = temp("tears");
        let mut b = Builder::new(512);
        let _ = b.mark("a0").write(0, 4, 7, false).flush();
        let log = log_of(&dir, &b);
        let mut states = Vec::new();
        let _ = Replayer::new(&dir, 4 * 512)
            .tears(8)
            .run(&log, &[()], |image, _| {
                states.push(sectors(image));
                Ok(())
            })
            .unwrap();
        assert!(states.contains(&vec![7, 0, 0, 0]));
        assert!(states.contains(&vec![7, 7, 0, 0]));
        assert!(states.contains(&vec![7, 7, 7, 0]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_reports_the_failing_entry_and_keeps_its_image() {
        let dir = temp("fail");
        let mut b = Builder::new(512);
        let _ = b
            .mark("a0")
            .write(0, 1, 1, false)
            .write(1, 1, 2, false)
            .flush();
        let log = log_of(&dir, &b);
        let result = Replayer::new(&dir, 2 * 512).run(&log, &[()], |image, _| {
            // Sector 1 without sector 0 is the state that fails.
            if sectors(image) == [0, 2] {
                Err("sector 1 without sector 0".to_owned())
            } else {
                Ok(())
            }
        });
        let Err(Error::Failed(failure)) = result else {
            panic!("the subset state should fail");
        };
        assert_eq!(failure.message(), "sector 1 without sector 0");
        assert_eq!(failure.acknowledged(), 1);
        assert!(
            failure.lost()[0].contains("only [1]"),
            "{:?}",
            failure.lost()
        );
        assert!(failure.replay().is_none());
        let kept = failure.kept_at().unwrap();
        assert_eq!(sectors(kept), [0, 2]);
        assert!(failure.to_string().contains("device image"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_refuses_a_log_whose_marks_do_not_match_the_acks() {
        let dir = temp("marks");
        let mut b = Builder::new(512);
        let _ = b.mark("a0");
        let log = log_of(&dir, &b);
        let missing = Replayer::new(&dir, 512).run(&log, &[(), ()], |_, _| Ok(()));
        assert!(matches!(missing, Err(Error::Io(_))));
        let mut b = Builder::new(512);
        let _ = b.mark("a1").mark("a0");
        let log = log_of(&dir, &b);
        let disorder = Replayer::new(&dir, 512).run(&log, &[(), ()], |_, _| Ok(()));
        assert!(matches!(disorder, Err(Error::Io(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
