//! How a run behaves: what it refuses to judge, what it reports, and that
//! the same inputs give the same states.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    io::{self, Write},
    path::Path,
};

use outage::{Acks, Budget, Error, Model, Names, Outage, Replay, fs};

/// Appends `n` 600-byte records, never syncing the file: a workload with
/// many pending blocks.
fn unsynced(n: u8) -> impl FnOnce(&Path, &mut Acks<u8>) -> std::io::Result<()> {
    move |dir, acks| {
        let mut file = fs::File::create(dir.join("data"))?;
        file.sync_all()?;
        fs::File::open(dir)?.sync_all()?;
        acks.push(0);
        for i in 1..=n {
            file.write_all(&[i; 600])?;
        }
        Ok(())
    }
}

fn always_ok(_: &Path, _: &[u8]) -> Result<(), String> {
    Ok(())
}

#[test]
fn test_run_without_an_acknowledgement_is_refused() {
    let result = outage::check(
        |dir: &Path, _acks: &mut Acks<()>| fs::write(dir.join("f"), b"x"),
        |_: &Path, _: &[()]| Ok::<(), String>(()),
    );
    assert!(matches!(result, Err(Error::NoAcknowledgement)));
}

#[test]
fn test_run_reports_a_workload_error_and_checks_nothing() {
    let checked = std::cell::Cell::new(0);
    let result = outage::check(
        |dir: &Path, acks: &mut Acks<()>| {
            acks.push(());
            fs::File::open(dir.join("missing")).map(|_| ())
        },
        |_: &Path, _: &[()]| {
            checked.set(checked.get() + 1);
            Ok::<(), String>(())
        },
    );
    let Err(Error::Workload(message)) = result else {
        panic!("expected a workload error");
    };
    assert!(message.contains("missing"), "{message}");
    assert_eq!(checked.get(), 0);
}

#[test]
fn test_run_refuses_a_check_that_fails_without_any_crash() {
    let result = outage::check(
        |dir: &Path, acks: &mut Acks<()>| {
            fs::write(dir.join("f"), b"x")?;
            acks.push(());
            std::io::Result::Ok(())
        },
        |_: &Path, _: &[()]| Err::<(), _>("never satisfied"),
    );
    let Err(Error::CheckFailsWithoutCrash(message)) = result else {
        panic!("expected the no-crash refusal");
    };
    assert_eq!(message, "never satisfied");
    let text = format!("{:?}", Error::CheckFailsWithoutCrash(message));
    assert!(text.contains("without any crash"), "{text}");
}

#[test]
fn test_run_counts_a_panicking_check_as_a_failure() {
    let result = outage::check(
        |dir: &Path, acks: &mut Acks<()>| {
            let mut f = fs::File::create(dir.join("f"))?;
            fs::File::open(dir)?.sync_all()?;
            f.write_all(b"abc")?;
            acks.push(());
            std::io::Result::Ok(())
        },
        |dir: &Path, _: &[()]| {
            let bytes = fs::read(dir.join("f")).map_err(|e| e.to_string())?;
            assert_eq!(bytes, b"abc", "recovery cannot cope with a short file");
            Ok::<(), String>(())
        },
    );
    let Err(Error::Failed(failure)) = result else {
        panic!("a panicking check must fail the run");
    };
    assert!(
        failure.message().starts_with("the check panicked"),
        "{failure}"
    );
    assert!(
        failure.message().contains("recovery cannot cope"),
        "{failure}"
    );
}

#[test]
fn test_crash_points_before_the_first_acknowledgement_are_not_checked() {
    let checks = std::cell::Cell::new(0usize);
    let report = outage::check(
        |dir: &Path, acks: &mut Acks<()>| {
            // Unsynced work before the acknowledgement: never judged alone.
            fs::write(dir.join("a"), b"1")?;
            fs::write(dir.join("b"), b"2")?;
            let f = fs::File::open(dir.join("a"))?;
            f.sync_all()?;
            fs::File::open(dir.join("b"))?.sync_all()?;
            fs::File::open(dir)?.sync_all()?;
            acks.push(());
            std::io::Result::Ok(())
        },
        |_: &Path, acked: &[()]| {
            assert_eq!(acked.len(), 1);
            checks.set(checks.get() + 1);
            Ok::<(), String>(())
        },
    )
    .unwrap();
    assert_eq!(report.crash_points, 1);
    // One for the final state without a crash, one for the crash state.
    assert_eq!((report.states_checked, checks.get()), (1, 2));
    assert!(report.exhaustive);
}

#[test]
fn test_budget_bounds_the_states_and_says_the_run_was_not_exhaustive() {
    let report = Outage::new()
        .budget(Budget::new(8, 25))
        .run(unsynced(6), always_ok)
        .unwrap();
    assert!(!report.exhaustive);
    assert!(report.states_checked <= 25, "{report}");
    assert!(report.states_checked > 8, "{report}");
    let text = report.to_string();
    assert!(text.contains("a bounded sample"), "{text}");
}

#[test]
fn test_exhaustive_budget_checks_every_state_of_a_small_workload() {
    // One 1200-byte write over three 512-byte blocks and a length change:
    // 2 choices per block, and 4 lengths: before the write, after it, and
    // inside it after its first block and after its second.
    let seen = std::cell::RefCell::new(std::collections::BTreeSet::new());
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .run(
            |dir: &Path, acks: &mut Acks<()>| {
                let mut f = fs::File::create(dir.join("f"))?;
                fs::File::open(dir)?.sync_all()?;
                acks.push(());
                f.write_all(&[9u8; 1200])
            },
            |dir: &Path, _: &[()]| {
                let _ = seen
                    .borrow_mut()
                    .insert(fs::read(dir.join("f")).map_err(|e| e.to_string())?);
                Ok::<(), String>(())
            },
        )
        .unwrap();
    assert!(report.exhaustive);
    // The empty file; the full length with each of the 8 block patterns;
    // 512 bytes with or without the first block; 1024 bytes with each of
    // the 4 patterns of the first two.
    let seen = seen.borrow();
    assert_eq!(seen.len(), 1 + 8 + 2 + 4, "{report}");
    assert!(seen.contains(&vec![9u8; 512]));
    assert!(seen.contains(&vec![0u8; 512]));
    assert!(seen.contains(&vec![9u8; 1024]));
    assert!(seen.contains(&Vec::new()));
    assert!(seen.contains(&vec![9u8; 1200]));
    let mut middle_only = vec![0u8; 1200];
    middle_only[512..1024].fill(9);
    assert!(
        seen.contains(&middle_only),
        "a later block without an earlier one"
    );
}

/// The states a run visits, as the bytes of `data` in each.
fn visit(seed: u64) -> Vec<Vec<u8>> {
    let states = std::cell::RefCell::new(Vec::new());
    let _ = Outage::new()
        .seed(seed)
        .budget(Budget::new(24, 10_000))
        .run(unsynced(8), |dir: &Path, _: &[u8]| {
            states
                .borrow_mut()
                .push(fs::read(dir.join("data")).map_err(|e| e.to_string())?);
            Ok::<(), String>(())
        })
        .unwrap();
    states.into_inner()
}

#[test]
fn test_same_seed_visits_the_same_states_in_the_same_order() {
    let first = visit(11);
    assert_eq!(first, visit(11));
    assert_ne!(first, visit(12), "another seed draws other random states");
}

#[test]
fn test_a_failure_replays_to_the_same_failure() {
    let workload = || {
        |dir: &Path, acks: &mut Acks<u8>| {
            let mut f = fs::File::create(dir.join("data"))?;
            f.sync_all()?;
            fs::File::open(dir)?.sync_all()?;
            for i in 1..=5u8 {
                f.write_all(&[i; 700])?;
                if i != 3 {
                    f.sync_data()?;
                }
                acks.push(i);
            }
            std::io::Result::Ok(())
        }
    };
    let check = |dir: &Path, acked: &[u8]| {
        let bytes = fs::read(dir.join("data")).map_err(|e| e.to_string())?;
        for i in acked {
            let at = (usize::from(*i) - 1) * 700;
            if bytes.get(at..at + 700) != Some(&[*i; 700][..]) {
                return Err(format!("record {i} is damaged"));
            }
        }
        Ok(())
    };
    let Err(Error::Failed(found)) = Outage::new().seed(5).run(workload(), check) else {
        panic!("record 3 is acknowledged without a sync");
    };
    assert_eq!(found.message(), "record 3 is damaged");
    assert_eq!(found.acknowledged(), 3);
    let replay = found.replay().unwrap();
    let Err(Error::Failed(again)) = Outage::new().seed(5).replay(replay).run(workload(), check)
    else {
        panic!("the replay must fail the same way");
    };
    assert_eq!(again.message(), found.message());
    assert_eq!(again.point(), found.point());
    // A state the run does not have.
    let none = Outage::new()
        .replay(Replay::new(found.point(), 9_999))
        .run(workload(), check);
    assert!(matches!(none, Err(Error::NoSuchState(_))));
    let none = Outage::new()
        .replay(Replay::new(9_999, 0))
        .run(workload(), check);
    assert!(matches!(none, Err(Error::NoSuchState(_))));
}

#[test]
fn test_a_failure_is_reported_at_the_earliest_crash_point_and_reduced() {
    // Two files; only `b` is acknowledged without a sync. The reduced report
    // names b's write and nothing of a's.
    let result = outage::check(
        |dir: &Path, acks: &mut Acks<()>| {
            let mut a = fs::File::create(dir.join("a"))?;
            let mut b = fs::File::create(dir.join("b"))?;
            fs::File::open(dir)?.sync_all()?;
            a.write_all(b"aaaa")?;
            b.write_all(b"bbbb")?;
            acks.push(());
            a.write_all(b"more")?;
            std::io::Result::Ok(())
        },
        |dir: &Path, _: &[()]| match fs::read(dir.join("b")) {
            Ok(bytes) if bytes.starts_with(b"bbbb") => Ok(()),
            other => Err(format!("b is {other:?}")),
        },
    );
    let Err(Error::Failed(failure)) = result else {
        panic!("b was never synced");
    };
    // The acknowledgement is operation 5: creates 0 and 1, the directory
    // sync 2, writes 3 and 4. The write after it is not needed to fail.
    assert_eq!(failure.point(), 5);
    assert_eq!(failure.lost().len(), 1, "{failure}");
    assert!(failure.lost()[0].contains("write b @0 +4"), "{failure}");
    let image = failure.image().unwrap();
    assert_eq!(
        image.read("a").unwrap(),
        b"aaaa",
        "a's write was restored by the reduction"
    );
}

#[test]
fn test_image_can_be_written_to_a_real_directory() {
    let result = outage::check(
        |dir: &Path, acks: &mut Acks<()>| {
            fs::create_dir_all(dir.join("sub/deep"))?;
            fs::write(dir.join("sub/deep/f"), b"kept")?;
            fs::File::open(dir.join("sub/deep/f"))?.sync_all()?;
            fs::File::open(dir.join("sub/deep"))?.sync_all()?;
            fs::File::open(dir.join("sub"))?.sync_all()?;
            fs::File::open(dir)?.sync_all()?;
            fs::write(dir.join("g"), b"lost")?;
            acks.push(());
            std::io::Result::Ok(())
        },
        |dir: &Path, _: &[()]| match fs::exists(dir.join("g")) {
            Ok(true) => Ok(()),
            _ => Err("g is gone"),
        },
    );
    let Err(Error::Failed(failure)) = result else {
        panic!("g was never synced");
    };
    let image = failure.image().unwrap();
    let paths: Vec<String> = image.entries().into_iter().map(|(p, _)| p).collect();
    assert_eq!(paths, ["sub", "sub/deep", "sub/deep/f"]);
    let out = std::env::temp_dir().join(format!("outage-image-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out);
    image.write_to(&out).unwrap();
    assert_eq!(
        std::fs::read(out.join("sub").join("deep").join("f")).unwrap(),
        b"kept"
    );
    assert!(!out.join("g").exists());
    std::fs::remove_dir_all(&out).unwrap();
}

#[test]
fn test_handles_from_before_the_crash_fail_in_the_check() {
    let kept = std::cell::RefCell::new(None);
    let report = outage::check(
        |dir: &Path, acks: &mut Acks<()>| {
            let f = fs::File::create(dir.join("f"))?;
            fs::File::open(dir)?.sync_all()?;
            acks.push(());
            *kept.borrow_mut() = Some(f);
            std::io::Result::Ok(())
        },
        |_: &Path, _: &[()]| {
            let stale = kept.borrow();
            let mut handle = stale.as_ref().unwrap();
            match handle.write_all(b"x") {
                Err(e) if e.to_string().contains("lost power") => Ok(()),
                other => Err(format!("a stale handle wrote: {other:?}")),
            }
        },
    );
    assert!(report.is_ok(), "{report:?}");
}

#[test]
fn test_a_rename_leaves_the_old_arrangement_or_the_new_one() {
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .run(
            |dir: &Path, acks: &mut Acks<()>| {
                fs::write(dir.join("old"), b"old")?;
                fs::write(dir.join("new"), b"new")?;
                fs::File::open(dir.join("old"))?.sync_all()?;
                fs::File::open(dir.join("new"))?.sync_all()?;
                fs::File::open(dir)?.sync_all()?;
                acks.push(());
                fs::rename(dir.join("new"), dir.join("old"))
            },
            |dir: &Path, _: &[()]| {
                let old = fs::read(dir.join("old")).map_err(|e| e.to_string())?;
                let new = fs::read(dir.join("new")).ok();
                match (old.as_slice(), new.as_deref()) {
                    (b"old", Some(b"new")) | (b"new", None) => Ok(()),
                    other => Err(format!("half a rename: {other:?}")),
                }
            },
        )
        .unwrap();
    assert_eq!(report.states_checked, 2, "{report}");
}

#[test]
fn test_ordered_names_keep_a_prefix_of_all_name_changes() {
    // Three creates in two directories, nothing synced after the ack: under
    // the ordered rule the survivors are a prefix (0, 1, 2 or 3 of them).
    let seen = std::cell::RefCell::new(std::collections::BTreeSet::new());
    let run = |model: Model| {
        seen.borrow_mut().clear();
        let _ = Outage::new()
            .model(model)
            .budget(Budget::exhaustive())
            .run(
                |dir: &Path, acks: &mut Acks<()>| {
                    fs::create_dir(dir.join("d"))?;
                    fs::File::open(dir)?.sync_all()?;
                    acks.push(());
                    fs::write(dir.join("one"), b"")?;
                    fs::write(dir.join("d/two"), b"")?;
                    fs::write(dir.join("three"), b"")
                },
                |dir: &Path, _: &[()]| {
                    let has = |p: &str| fs::exists(dir.join(p)).unwrap_or(false);
                    let _ = seen
                        .borrow_mut()
                        .insert((has("one"), has("d/two"), has("three")));
                    Ok::<(), String>(())
                },
            )
            .unwrap();
        seen.borrow().clone()
    };
    let ordered = run(Model::ordered());
    assert_eq!(
        ordered.into_iter().collect::<Vec<_>>(),
        [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true)
        ]
    );
    // Strict: each directory keeps a prefix of its own changes, apart from
    // the other, so `d/two` can survive without `one`.
    let strict = run(Model::strict());
    assert!(strict.contains(&(false, true, false)));
    assert!(
        !strict.contains(&(false, false, true)),
        "`three` never survives without `one`"
    );
    assert_eq!(strict.len(), 6);
}

// ----- crashes during recovery ---------------------------------------------------------

/// Six acknowledged, synced records in `data`.
fn six_records(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    let mut file = fs::File::create(dir.join("data"))?;
    fs::File::open(dir)?.sync_all()?;
    for i in 1..=6u8 {
        file.write_all(&[i; 100])?;
        file.sync_all()?;
        acks.push(i);
    }
    Ok(())
}

/// A check whose "recovery" writes three unsynced 600-byte pieces to a
/// scratch file: many second-crash states. `seen` receives, per call, the
/// acknowledgements it was given and whether the scratch file was already
/// there (so the call is on a state a second crash left).
fn scribbling_check(
    seen: &std::cell::RefCell<Vec<(usize, bool)>>,
) -> impl Fn(&Path, &[u8]) -> Result<(), String> + '_ {
    move |dir, acked| {
        let scratch = dir.join("scratch");
        let second = fs::metadata(&scratch).is_ok();
        seen.borrow_mut().push((acked.len(), second));
        let mut file = fs::File::create(&scratch).map_err(|e| e.to_string())?;
        for piece in 1..=3u8 {
            file.write_all(&[piece; 600]).map_err(|e| e.to_string())?;
        }
        let data = fs::read(dir.join("data")).map_err(|e| e.to_string())?;
        if data.len() < acked.len() * 100 {
            return Err(format!(
                "{} records acknowledged, {} bytes",
                acked.len(),
                data.len()
            ));
        }
        Ok(())
    }
}

#[test]
fn test_a_check_that_only_reads_has_no_second_crashes() {
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .run(unsynced(3), always_ok)
        .unwrap();
    assert_eq!(report.recovery_states_checked, 0);
    assert_eq!(report.recovery_crash_points, 0);
    // Nothing to cut, so nothing was left out.
    assert!(report.exhaustive && report.recovery_exhaustive);
    assert!(!report.to_string().contains("second crash"), "{report}");
}

#[test]
fn test_recovery_budget_bounds_the_second_crashes_and_spreads_them() {
    let seen = std::cell::RefCell::new(Vec::new());
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .recovery(Budget::new(8, 30))
        .run(six_records, scribbling_check(&seen))
        .unwrap();
    assert!(report.exhaustive, "{report}");
    assert!(!report.recovery_exhaustive, "{report}");
    assert!(report.recovery_states_checked <= 30, "{report}");
    assert!(report.recovery_states_checked >= 6, "{report}");
    assert!(
        report.to_string().contains("after a second crash"),
        "{report}"
    );
    // The share is spread over the run: states late in the workload get
    // second crashes too, not only the first ones.
    let seen = seen.borrow();
    for acked in [1usize, 6] {
        assert!(
            seen.iter().any(|(a, second)| *a == acked && *second),
            "no second crash with {acked} acknowledged: {seen:?}"
        );
    }
}

#[test]
fn test_every_second_crash_is_checked_when_the_budgets_allow() {
    let seen = std::cell::RefCell::new(Vec::new());
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .recovery(Budget::exhaustive())
        .run(six_records, scribbling_check(&seen))
        .unwrap();
    assert!(report.exhaustive && report.recovery_exhaustive, "{report}");
    assert!(report.recovery_states_checked > 12, "{report}");
    let second = seen.borrow().iter().filter(|(_, second)| *second).count();
    assert!(second > 0);
}

#[test]
fn test_second_crashes_are_the_same_for_the_same_seed() {
    let visit = |seed: u64| {
        let seen = std::cell::RefCell::new(Vec::new());
        let report = Outage::new()
            .seed(seed)
            .recovery(Budget::new(4, 40))
            .run(six_records, scribbling_check(&seen))
            .unwrap();
        (report, seen.into_inner())
    };
    assert_eq!(visit(3), visit(3));
    let (report, _) = visit(4);
    assert_eq!(report.seed, 4);
}

#[test]
fn test_without_recovery_crashes_the_check_runs_once_per_state() {
    let seen = std::cell::RefCell::new(Vec::new());
    let report = Outage::new()
        .without_recovery_crashes()
        .run(six_records, scribbling_check(&seen))
        .unwrap();
    assert_eq!(report.recovery_states_checked, 0);
    assert!(!report.recovery_exhaustive);
    assert!(seen.borrow().iter().all(|(_, second)| !*second));
    // One call on the final disk without a crash, one per state.
    assert_eq!(seen.borrow().len(), report.states_checked + 1);
}

#[test]
fn test_a_check_that_trips_over_its_own_interrupted_run_is_reported_as_such() {
    // The check leaves a lock file behind and refuses to run when it finds
    // one. Run once per state that is fine; after a second crash the lock
    // file of the interrupted run is there. outage reports it as a failure
    // of the second crash: the store (here, the check) cannot recover from
    // its own interrupted recovery.
    let workload = |dir: &Path, acks: &mut Acks<u8>| {
        fs::write(dir.join("data"), b"x")?;
        fs::File::open(dir.join("data"))?.sync_all()?;
        fs::File::open(dir)?.sync_all()?;
        acks.push(1);
        std::io::Result::Ok(())
    };
    let check = |dir: &Path, _: &[u8]| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join("lock"))
            .map(|_| ())
            .map_err(|e| format!("locked: {}", e.kind()))
    };
    let Err(Error::Failed(failure)) = outage::check(workload, check) else {
        panic!("the stale lock must be found");
    };
    let second = failure.recovery_crash().expect("a second crash");
    assert_eq!(second.point(), 0);
    assert_eq!(second.operations(), 1);
    assert!(second.lost().is_empty(), "{failure}");
    assert!(failure.image().unwrap().read("lock").is_some());
    assert!(
        Outage::new()
            .without_recovery_crashes()
            .run(workload, check)
            .is_ok()
    );
}

#[test]
fn test_replay_of_a_second_crash_the_run_does_not_have_is_refused() {
    let seen = std::cell::RefCell::new(Vec::new());
    let report = Outage::new()
        .without_recovery_crashes()
        .run(six_records, scribbling_check(&seen))
        .unwrap();
    assert!(report.crash_points > 0);
    // Crash point 4 is the first acknowledgement; its state 0 exists.
    let first = Replay::new(4, 0);
    for missing in [
        first.during_recovery(99, 0),
        first.during_recovery(1, 9_999),
    ] {
        let result = Outage::new()
            .replay(missing)
            .run(six_records, scribbling_check(&seen));
        assert!(matches!(result, Err(Error::NoSuchState(r)) if r == missing));
    }
    let one = Outage::new()
        .replay(first.during_recovery(1, 0))
        .run(six_records, scribbling_check(&seen))
        .unwrap();
    assert_eq!((one.states_checked, one.recovery_states_checked), (1, 1));
}

/// A fresh real directory for a dry run, removed when dropped.
struct RealDir(std::path::PathBuf);

impl RealDir {
    fn new(name: &str) -> Self {
        Self(std::env::temp_dir().join(format!("outage-dry-{name}-{}", std::process::id())))
    }
}

impl Drop for RealDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_a_dry_run_runs_the_workload_and_the_check_once_in_a_real_directory() {
    let dir = RealDir::new("agree");
    let checks = std::cell::Cell::new(0usize);
    let pushed = outage::dry_run(
        &dir.0,
        |dir: &Path, acks: &mut Acks<u8>| {
            // Not synced: with no crash there is nothing to lose.
            fs::write(dir.join("a"), [1u8; 10])?;
            acks.push(1);
            fs::write(dir.join("b"), [2u8; 10])?;
            acks.push(2);
            io::Result::Ok(())
        },
        |dir: &Path, acked: &[u8]| {
            checks.set(checks.get() + 1);
            if acked != [1, 2] {
                return Err(format!("the check was given {acked:?}"));
            }
            match (fs::read(dir.join("a")), fs::read(dir.join("b"))) {
                (Ok(a), Ok(b)) if a == [1u8; 10] && b == [2u8; 10] => Ok(()),
                other => Err(format!("{other:?}")),
            }
        },
    )
    .unwrap();
    assert_eq!((pushed, checks.get()), (2, 1));
    // The files are real ones, in the directory that was named.
    assert_eq!(std::fs::read(dir.0.join("a")).unwrap(), [1u8; 10]);
}

#[test]
fn test_a_dry_run_reports_each_way_it_can_end_without_a_verdict() {
    let dir = RealDir::new("errors");
    let ok = |_: &Path, _: &[u8]| Ok::<(), String>(());
    let failed = outage::dry_run(&dir.0, |_: &Path, _: &mut Acks<u8>| Err("no space"), ok);
    assert!(matches!(failed, Err(Error::Workload(e)) if e == "no space"));
    let silent = outage::dry_run(
        &dir.0,
        |_: &Path, _: &mut Acks<u8>| Ok::<(), String>(()),
        ok,
    );
    assert!(matches!(silent, Err(Error::NoAcknowledgement)));
    let push = |_: &Path, acks: &mut Acks<u8>| {
        acks.push(1);
        Ok::<(), String>(())
    };
    let disagree = outage::dry_run(&dir.0, push, |_: &Path, _: &[u8]| Err("record 1 is gone"));
    assert!(matches!(disagree, Err(Error::CheckFailsWithoutCrash(e)) if e == "record 1 is gone"));
    let panicked = outage::dry_run(&dir.0, push, |_: &Path, _: &[u8]| -> Result<(), String> {
        panic!("slot 3 is empty")
    });
    assert!(
        matches!(panicked, Err(Error::CheckFailsWithoutCrash(e)) if e == "the check panicked: slot 3 is empty")
    );
}

#[test]
fn test_an_error_says_outage_once() {
    // The harness's own I/O errors already start with the name.
    let named = Error::from(io::Error::other("outage: could not unmount"));
    assert_eq!(named.to_string(), "outage: could not unmount");
    let plain = Error::from(io::Error::other("no such device"));
    assert_eq!(plain.to_string(), "outage: no such device");
    let missing = Error::NoSuchState(Replay::new(4, 0).during_recovery(99, 0));
    assert_eq!(
        missing.to_string(),
        "outage: the recorded run has no state Replay::new(4, 0).during_recovery(99, 0)"
    );
}

#[test]
fn test_failpoints_armed_around_a_run_stay_out_of_the_check() {
    use outage::failpoint::{self, Action, When};

    let mut scope = failpoint::scope();
    // The workload syncs twice. The check syncs too, on every state, and
    // none of its syncs is failed or counted.
    let _ = scope.arm(
        "outage.fs.sync",
        When::From(2),
        Action::Error(io::ErrorKind::Other),
    );
    let checked = std::cell::Cell::new(0);
    let result = outage::check(
        |dir: &Path, acks: &mut Acks<u8>| {
            let mut file = fs::File::create(dir.join("data"))?;
            file.sync_all()?;
            fs::File::open(dir)?.sync_all()?;
            acks.push(0);
            file.write_all(b"more")?;
            // The second file sync of the run: this one fails.
            assert!(file.sync_all().is_err());
            Ok::<(), io::Error>(())
        },
        |dir: &Path, _: &[u8]| {
            let mut scratch = fs::File::create(dir.join("scratch")).map_err(|e| e.to_string())?;
            scratch.write_all(b"x").map_err(|e| e.to_string())?;
            scratch.sync_all().map_err(|e| e.to_string())?;
            checked.set(checked.get() + 1);
            Ok::<(), String>(())
        },
    );
    let report = result.unwrap();
    assert!(checked.get() >= report.states_checked);
    assert_eq!(scope.hits("outage.fs.sync"), 2);
}

// ----- names that move between two directories ---------------------------------------------

fn every_name_rule() -> [Model; 3] {
    [Model::strict(), Model::ordered(), Model::unordered()]
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn test_a_file_published_into_another_directory_leaves_no_name_behind() {
    for model in every_name_rule() {
        let rule = model.names();
        let report = Outage::new().model(model).budget(Budget::exhaustive()).run(
            |dir: &Path, acks: &mut Acks<()>| {
                fs::create_dir(dir.join("tmp"))?;
                fs::create_dir(dir.join("data"))?;
                fs::File::open(dir)?.sync_all()?;
                let mut file = fs::File::create(dir.join("tmp").join("x"))?;
                file.write_all(b"payload")?;
                file.sync_all()?;
                fs::rename(dir.join("tmp").join("x"), dir.join("data").join("x"))?;
                fs::File::open(dir.join("data"))?.sync_all()?;
                fs::File::open(dir.join("tmp"))?.sync_all()?;
                acks.push(());
                std::io::Result::Ok(())
            },
            |dir: &Path, _: &[()]| {
                let found = fs::read(dir.join("data").join("x")).map_err(|e| e.to_string())?;
                let left = names_in(&dir.join("tmp"));
                if found == b"payload" && left.is_empty() {
                    Ok(())
                } else {
                    Err(format!("data/x holds {found:?} and tmp holds {left:?}"))
                }
            },
        );
        assert!(report.is_ok(), "{rule:?}: {report:?}");
    }
}

#[test]
fn test_a_published_file_is_in_one_directory_at_every_crash_point() {
    for model in every_name_rule() {
        let rule = model.names();
        let report = Outage::new().model(model).budget(Budget::exhaustive()).run(
            |dir: &Path, acks: &mut Acks<()>| {
                fs::create_dir(dir.join("tmp"))?;
                fs::create_dir(dir.join("data"))?;
                fs::File::open(dir)?.sync_all()?;
                acks.push(());
                let mut file = fs::File::create(dir.join("tmp").join("x"))?;
                file.write_all(b"payload")?;
                file.sync_all()?;
                fs::rename(dir.join("tmp").join("x"), dir.join("data").join("x"))?;
                fs::File::open(dir.join("data"))?.sync_all()?;
                fs::File::open(dir.join("tmp"))?.sync_all()
            },
            |dir: &Path, _: &[()]| {
                let places = (names_in(&dir.join("tmp")), names_in(&dir.join("data")));
                if places.0.len() + places.1.len() <= 1 {
                    Ok(())
                } else {
                    Err(format!("the file has two names: {places:?}"))
                }
            },
        );
        assert!(report.is_ok(), "{rule:?}: {report:?}");
    }
}

#[test]
fn test_a_directory_renamed_into_place_is_a_directory_with_what_was_synced_in_it() {
    for model in every_name_rule() {
        let rule = model.names();
        let report = Outage::new().model(model).budget(Budget::exhaustive()).run(
            |dir: &Path, acks: &mut Acks<()>| {
                fs::create_dir(dir.join("stage"))?;
                fs::create_dir(dir.join("live"))?;
                fs::File::open(dir)?.sync_all()?;
                let segment = dir.join("stage").join("seg");
                fs::create_dir(&segment)?;
                let mut file = fs::File::create(segment.join("f"))?;
                file.write_all(b"payload")?;
                file.sync_all()?;
                fs::File::open(&segment)?.sync_all()?;
                fs::rename(&segment, dir.join("live").join("seg"))?;
                fs::File::open(dir.join("live"))?.sync_all()?;
                acks.push(());
                std::io::Result::Ok(())
            },
            |dir: &Path, _: &[()]| {
                let segment = dir.join("live").join("seg");
                let meta = fs::metadata(&segment).map_err(|e| e.to_string())?;
                if !meta.is_dir() {
                    return Err(format!("live/seg is a file of {} bytes", meta.len()));
                }
                match fs::read(segment.join("f")) {
                    Ok(found) if found == b"payload" => Ok(()),
                    other => Err(format!("live/seg/f: {other:?}")),
                }
            },
        );
        assert!(report.is_ok(), "{rule:?}: {report:?}");
    }
}

#[test]
fn test_a_file_moved_away_and_back_is_where_it_ended() {
    for model in every_name_rule() {
        let rule = model.names();
        let report = Outage::new().model(model).budget(Budget::exhaustive()).run(
            |dir: &Path, acks: &mut Acks<u8>| {
                fs::create_dir(dir.join("a"))?;
                fs::create_dir(dir.join("b"))?;
                fs::write(dir.join("a").join("x"), b"1")?;
                fs::File::open(dir.join("a").join("x"))?.sync_all()?;
                fs::File::open(dir.join("a"))?.sync_all()?;
                fs::File::open(dir)?.sync_all()?;
                acks.push(1);
                fs::rename(dir.join("a").join("x"), dir.join("b").join("x"))?;
                fs::rename(dir.join("b").join("x"), dir.join("a").join("x"))?;
                fs::File::open(dir.join("a"))?.sync_all()?;
                fs::File::open(dir.join("b"))?.sync_all()?;
                acks.push(2);
                std::io::Result::Ok(())
            },
            |dir: &Path, acked: &[u8]| {
                let places = (names_in(&dir.join("a")), names_in(&dir.join("b")));
                let one = places.0.len() + places.1.len() == 1;
                let home = places.1.is_empty();
                if one && (home || acked.len() < 2) {
                    Ok(())
                } else {
                    Err(format!(
                        "after {} acknowledgements: {places:?}",
                        acked.len()
                    ))
                }
            },
        );
        assert!(report.is_ok(), "{rule:?}: {report:?}");
    }
}

#[test]
fn test_a_file_that_passes_through_a_name_does_not_take_it_from_its_holder() {
    // `old` leaves d/name for a directory that is never synced; a new file
    // takes d/name and is published from there. Once the new file's
    // publish is durable `old` has one name: making the new file's history
    // durable does not write d/name over it. Before that, under the rules
    // that let d keep the create without the rename, the name can be
    // reused while `old` has not arrived anywhere, and `old` is lost.
    for model in every_name_rule() {
        let rule = model.names();
        let report = Outage::new().model(model).budget(Budget::exhaustive()).run(
            |dir: &Path, acks: &mut Acks<()>| {
                for sub in ["d", "e", "data"] {
                    fs::create_dir(dir.join(sub))?;
                }
                fs::write(dir.join("d").join("name"), b"old")?;
                fs::File::open(dir.join("d").join("name"))?.sync_all()?;
                fs::File::open(dir.join("d"))?.sync_all()?;
                fs::File::open(dir)?.sync_all()?;
                acks.push(());
                fs::rename(dir.join("d").join("name"), dir.join("e").join("z"))?;
                let mut new = fs::File::create(dir.join("d").join("name"))?;
                new.write_all(b"new")?;
                new.sync_all()?;
                fs::rename(dir.join("d").join("name"), dir.join("data").join("x"))?;
                fs::File::open(dir.join("data"))?.sync_all()?;
                acks.push(());
                std::io::Result::Ok(())
            },
            |dir: &Path, acked: &[()]| {
                let held = [dir.join("d").join("name"), dir.join("e").join("z")]
                    .iter()
                    .filter(|path| fs::read(path).is_ok_and(|bytes| bytes == b"old"))
                    .count();
                if held != 1 && (acked.len() == 2 || rule == Names::Ordered) {
                    return Err(format!("the old file has {held} names"));
                }
                let new = fs::read(dir.join("data").join("x")).ok();
                if acked.len() == 2 && new.as_deref() != Some(b"new") {
                    return Err(format!("data/x was acknowledged and holds {new:?}"));
                }
                Ok(())
            },
        );
        assert!(report.is_ok(), "{rule:?}: {report:?}");
    }
}

#[test]
fn test_a_publish_whose_directory_is_not_synced_is_still_caught() {
    for model in [Model::strict(), Model::unordered()] {
        let rule = model.names();
        let result = Outage::new().model(model).budget(Budget::exhaustive()).run(
            |dir: &Path, acks: &mut Acks<()>| {
                fs::create_dir(dir.join("tmp"))?;
                fs::create_dir(dir.join("data"))?;
                fs::File::open(dir)?.sync_all()?;
                let mut file = fs::File::create(dir.join("tmp").join("x"))?;
                file.write_all(b"payload")?;
                file.sync_all()?;
                fs::rename(dir.join("tmp").join("x"), dir.join("data").join("x"))?;
                // The bug: tmp is synced, data is not.
                fs::File::open(dir.join("tmp"))?.sync_all()?;
                acks.push(());
                std::io::Result::Ok(())
            },
            |dir: &Path, _: &[()]| match fs::read(dir.join("data").join("x")) {
                Ok(found) if found == b"payload" => Ok(()),
                other => Err(format!("data/x: {other:?}")),
            },
        );
        assert!(
            matches!(result, Err(Error::Failed(_))),
            "{rule:?}: {result:?}"
        );
    }
}

#[test]
fn test_a_fresh_directory_renamed_into_place_is_a_directory() {
    for model in every_name_rule() {
        let rule = model.names();
        let report = Outage::new().model(model).budget(Budget::exhaustive()).run(
            |dir: &Path, acks: &mut Acks<()>| {
                fs::create_dir(dir.join("stage"))?;
                fs::create_dir(dir.join("live"))?;
                fs::File::open(dir)?.sync_all()?;
                fs::create_dir(dir.join("stage").join("seg"))?;
                fs::rename(dir.join("stage").join("seg"), dir.join("live").join("seg"))?;
                fs::File::open(dir.join("live"))?.sync_all()?;
                acks.push(());
                std::io::Result::Ok(())
            },
            |dir: &Path, _: &[()]| match fs::metadata(dir.join("live").join("seg")) {
                Ok(meta) if meta.is_dir() => Ok(()),
                Ok(meta) => Err(format!("live/seg is a file of {} bytes", meta.len())),
                Err(e) => Err(e.to_string()),
            },
        );
        assert!(report.is_ok(), "{rule:?}: {report:?}");
    }
}

// ----- a total smaller than the run --------------------------------------------------------

#[test]
#[cfg_attr(miri, ignore = "hundreds of states of sixty blocks each")]
fn test_a_total_too_small_for_the_run_still_reaches_its_last_crash_points() {
    // 60 writes nobody syncs, then an acknowledgement of all of them: the
    // crash point that shows it is the last one, and a total spent from the
    // front would be gone long before it.
    let result = Outage::new().budget(Budget::new(64, 500)).run(
        |dir: &Path, acks: &mut Acks<u8>| {
            let mut file = fs::File::create(dir.join("f"))?;
            fs::File::open(dir)?.sync_all()?;
            file.write_all(b"head")?;
            file.sync_all()?;
            acks.push(0);
            for _ in 0..60 {
                file.write_all(&[7u8; 512])?;
            }
            acks.push(1);
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[u8]| {
            let len = fs::metadata(dir.join("f"))
                .map_err(|e| e.to_string())?
                .len();
            if acked.len() == 2 && len != 4 + 60 * 512 {
                return Err(format!(
                    "60 blocks were acknowledged and the file is {len} bytes"
                ));
            }
            Ok(())
        },
    );
    match result {
        Err(Error::Failed(failure)) => assert_eq!(failure.point(), 65, "{failure}"),
        other => panic!("the missing sync was not found: {other:?}"),
    }
}

#[test]
fn test_a_total_smaller_than_the_crash_points_is_spread_and_counted() {
    let report = Outage::new()
        .budget(Budget::new(4, 10))
        .without_recovery_crashes()
        .run(
            |dir: &Path, acks: &mut Acks<u8>| {
                let mut file = fs::File::create(dir.join("f"))?;
                fs::File::open(dir)?.sync_all()?;
                acks.push(0);
                for i in 0..40u8 {
                    file.write_all(&[i; 600])?;
                }
                std::io::Result::Ok(())
            },
            always_ok_u8,
        )
        .unwrap();
    assert_eq!(report.states_checked, 10, "{report}");
    assert_eq!(
        report.crash_points + report.crash_points_skipped,
        41,
        "{report}"
    );
    assert!(
        report.crash_points_skipped >= 31 && !report.exhaustive,
        "{report}"
    );
    assert!(
        report.to_string().contains("crash points not reached"),
        "{report}"
    );
}

fn always_ok_u8(_: &Path, _: &[u8]) -> Result<(), String> {
    Ok(())
}

#[test]
fn test_a_failure_with_hundreds_of_losses_is_reduced_to_the_one_that_matters() {
    // 300 blocks nobody synced; the check looks at the first of them.
    let result = Outage::new().budget(Budget::new(4, 1_000_000)).run(
        |dir: &Path, acks: &mut Acks<()>| {
            let mut file = fs::File::create(dir.join("f"))?;
            fs::File::open(dir)?.sync_all()?;
            for i in 0..300u32 {
                file.write_all(&[(i % 251) as u8 + 1; 512])?;
            }
            acks.push(());
            std::io::Result::Ok(())
        },
        |dir: &Path, _: &[()]| match fs::read(dir.join("f")) {
            Ok(bytes) if bytes.first() == Some(&1) => Ok(()),
            _ => Err("the first block is not there".to_owned()),
        },
    );
    match result {
        Err(Error::Failed(failure)) => {
            assert!(
                failure.lost().len() <= 2,
                "{} losses listed",
                failure.lost().len()
            );
        }
        other => panic!("the missing sync was not found: {other:?}"),
    }
}

/// The kernel backend takes its rules from the file system. A model, a
/// budget or a replay set next to it would be ignored, so the run stops.
#[test]
fn test_a_setting_the_kernel_backend_cannot_honour_is_an_error() {
    use outage::kernel::Kernel;

    let kernel = || Kernel::new("outage-no-such-work", "outage-no-such-mount");
    let cases = [
        (Outage::new().model(Model::ordered()), "takes no model"),
        (Outage::new().budget(Budget::new(8, 100)), "takes no budget"),
        (Outage::new().replay(Replay::new(0, 0)), "takes no replay"),
    ];
    for (outage, expected) in cases {
        let ran = std::cell::Cell::new(false);
        let result = outage.kernel(kernel()).run(
            |_: &Path, _: &mut Acks<()>| {
                ran.set(true);
                Ok::<(), String>(())
            },
            |_: &Path, _: &[()]| Ok::<(), String>(()),
        );
        match result {
            Err(Error::Unsupported(why)) => assert!(why.contains(expected), "{why}"),
            other => panic!("expected a refusal that it {expected}, got {other:?}"),
        }
        assert!(!ran.get(), "the workload ran");
    }
    // The rest starts the kernel backend, which asks `id` who is running:
    // a process Miri cannot start.
    if cfg!(miri) {
        return;
    }
    // The defaults, set by hand, are not a mistake.
    let plain = Outage::new()
        .model(Model::default())
        .budget(Budget::default());
    let result = plain.kernel(kernel()).run(
        |_: &Path, _: &mut Acks<()>| Err::<(), &str>("stop here"),
        |_: &Path, _: &[()]| Ok::<(), String>(()),
    );
    if let Err(Error::Unsupported(why)) = result {
        assert!(!why.contains("takes no"), "{why}");
    }
}

/// A file system moves a growing file's length on as the blocks of one
/// write reach the disk, so a crash can leave the file ending inside the
/// write. A store that takes the length for a whole number of records is
/// caught by that state and by no other.
#[test]
fn test_a_length_inside_one_append_is_a_state() {
    const RECORD: usize = 400;
    let workload = |dir: &Path, acks: &mut Acks<()>| {
        let mut log = fs::File::create(dir.join("log"))?;
        log.sync_all()?;
        fs::File::open(dir)?.sync_all()?;
        acks.push(());
        // Three records in one write, not yet synced.
        log.write_all(&[7u8; 3 * RECORD])
    };
    let check = |dir: &Path, _: &[()]| {
        let len = fs::metadata(dir.join("log"))
            .map_err(|e| e.to_string())?
            .len();
        if len % RECORD as u64 == 0 {
            Ok(())
        } else {
            Err(format!(
                "the log is {len} bytes, not a whole number of records"
            ))
        }
    };
    let Err(Error::Failed(failure)) = Outage::new().run(workload, check) else {
        panic!("a log cut inside a write was not caught");
    };
    // 512 or 1024: a block boundary inside the 1200-byte write.
    assert!(
        failure.message().contains("512 bytes") || failure.message().contains("1024 bytes"),
        "{failure}"
    );
    assert_eq!(failure.lost().len(), 1, "{failure}");
    assert!(
        failure.lost()[0].contains("part-way through this write"),
        "{failure}"
    );
    // The state is found again by its number.
    let again = Outage::new()
        .replay(failure.replay().unwrap())
        .run(workload, check);
    assert!(matches!(again, Err(Error::Failed(_))));
    // A store that cuts the partial record off instead passes.
    let tolerant = |dir: &Path, _: &[()]| {
        let len = fs::metadata(dir.join("log"))
            .map_err(|e| e.to_string())?
            .len();
        let whole = len - len % RECORD as u64;
        let bytes = fs::read(dir.join("log")).map_err(|e| e.to_string())?;
        match bytes.get(..whole as usize) {
            Some(_) => Ok(()),
            None => Err("short read".to_owned()),
        }
    };
    let report = Outage::new().run(workload, tolerant).unwrap();
    assert!(report.exhaustive);
}

/// "f" holds eight 1s durably, in two 4-byte blocks. After the
/// acknowledgement both blocks are overwritten and never synced, then
/// `quiet` syncs of another file follow: each is a crash point, and none
/// changes what is pending.
fn two_blocks_then_quiet(quiet: usize) -> impl FnOnce(&Path, &mut Acks<u8>) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    move |dir, acks| {
        let mut f = fs::File::create(dir.join("f"))?;
        f.write_all(&[1; 8])?;
        f.sync_all()?;
        let other = fs::File::create(dir.join("other"))?;
        other.sync_all()?;
        fs::File::open(dir)?.sync_all()?;
        acks.push(1);
        let _ = f.seek(SeekFrom::Start(0))?;
        f.write_all(&[2; 8])?;
        for _ in 0..quiet {
            other.sync_all()?;
        }
        Ok(())
    }
}

/// A state that one crash point had no budget left for is not taken as
/// checked: a later crash point that reaches the same disk checks it. No
/// run passes with checks to spare and the failing state never looked at.
#[test]
fn test_a_state_one_crash_point_could_not_afford_is_checked_at_a_later_one() {
    use std::{cell::RefCell, collections::BTreeSet};
    const TORN: [u8; 8] = [1, 1, 1, 1, 2, 2, 2, 2];
    let run = |budget: Budget, quiet: usize| {
        let seen: RefCell<BTreeSet<Vec<u8>>> = RefCell::new(BTreeSet::new());
        let result = Outage::new()
            .model(Model::strict().block(4))
            .budget(budget)
            .without_recovery_crashes()
            .run(two_blocks_then_quiet(quiet), |dir, _: &[u8]| {
                let bytes = fs::read(dir.join("f")).map_err(|e| e.to_string())?;
                let _ = seen.borrow_mut().insert(bytes.clone());
                if bytes == TORN {
                    Err("torn the wrong way round".to_owned())
                } else {
                    Ok(())
                }
            });
        (result, seen.into_inner())
    };
    assert!(matches!(
        run(Budget::exhaustive(), 6).0,
        Err(Error::Failed(_))
    ));
    // Fourteen checks for four distinct states: it is found.
    let (result, seen) = run(Budget::new(64, 14), 6);
    assert!(matches!(result, Err(Error::Failed(_))), "{result:?}");
    assert!(seen.contains(&TORN[..]));
    // Under every total that does not cover every planned state, the run
    // fails, or it spent its total, or it did look at the state.
    for quiet in 1..=6usize {
        // One state at the acknowledgement, four after the write, four
        // after each sync.
        let planned = 1 + 4 + 4 * quiet;
        for total in 2..planned {
            let (result, seen) = run(Budget::new(64, total), quiet);
            if let Ok(report) = result {
                assert!(
                    report.states_checked == total || seen.contains(&TORN[..]),
                    "{quiet} syncs, a total of {total}: {report}"
                );
                assert!(!report.exhaustive, "{quiet} syncs, a total of {total}");
            }
        }
    }
}

/// A recovery that rewrites many blocks before it syncs has more second
/// crashes than can be listed. A budget of eight checks eight, at once,
/// and does not list the rest first.
#[test]
fn test_a_second_crash_with_more_states_than_fit_in_memory_keeps_to_its_budget() {
    let run = |blocks: usize, recovery: Budget| {
        Outage::new()
            .recovery(recovery)
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    fs::File::create(dir.join("index"))?.sync_all()?;
                    fs::File::open(dir)?.sync_all()?;
                    acks.push(1);
                    io::Result::Ok(())
                },
                move |dir: &Path, _: &[u8]| {
                    // Recovery: the index is written again, then synced.
                    let mut index =
                        fs::File::create(dir.join("index")).map_err(|e| e.to_string())?;
                    index
                        .write_all(&vec![7u8; blocks * 512])
                        .map_err(|e| e.to_string())?;
                    index.sync_all().map_err(|e| e.to_string())
                },
            )
            .unwrap()
    };
    // Sixty blocks: more than a million million million states.
    let report = run(60, Budget::new(usize::MAX, 8));
    assert_eq!(report.recovery_states_checked, 8, "{report}");
    assert!(!report.recovery_exhaustive);
    // The same run is the same run.
    assert_eq!(
        format!("{report}"),
        format!("{}", run(60, Budget::new(usize::MAX, 8)))
    );
    // Few enough to check them all: every one is, in order.
    let small = run(3, Budget::exhaustive());
    assert!(small.recovery_exhaustive, "{small}");
    assert!(small.recovery_states_checked >= 8, "{small}");
}

/// A cut changes the blocks it takes bytes from. When the sync that was to
/// make it durable fails, those blocks are on the disk or not, as blocks a
/// write changed are.
#[test]
fn test_a_failed_sync_leaves_the_blocks_a_cut_changed_on_the_disk_or_not() {
    use outage::failpoint::{self, Action, When};
    use std::{cell::RefCell, collections::BTreeSet, io::Seek, io::SeekFrom};

    let states_after_the_failure = |cut: bool| {
        let after: RefCell<BTreeSet<Vec<u8>>> = RefCell::new(BTreeSet::new());
        let mut scope = failpoint::scope();
        scope.arm(
            "outage.fs.sync",
            When::Nth(2),
            Action::Error(io::ErrorKind::Other),
        );
        let _ = Outage::new()
            .model(Model::strict().block(4))
            .budget(Budget::exhaustive())
            .without_recovery_crashes()
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    let mut f = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(dir.join("f"))?;
                    f.write_all(b"abcdefgh")?;
                    f.sync_all()?;
                    fs::File::open(dir)?.sync_all()?;
                    acks.push(1);
                    if cut {
                        f.set_len(2)?;
                        f.set_len(8)?;
                    } else {
                        let _ = f.seek(SeekFrom::Start(2))?;
                        f.write_all(&[0; 6])?;
                    }
                    assert!(f.sync_all().is_err());
                    acks.push(2);
                    io::Result::Ok(())
                },
                |dir: &Path, acked: &[u8]| {
                    let bytes = fs::read(dir.join("f")).map_err(|e| e.to_string())?;
                    if acked.len() == 2 {
                        let _ = after.borrow_mut().insert(bytes);
                    }
                    Ok::<(), String>(())
                },
            )
            .unwrap();
        drop(scope);
        after.into_inner()
    };
    let by_write = states_after_the_failure(false);
    let by_cut = states_after_the_failure(true);
    assert!(by_write.contains(&b"ab\0\0efgh"[..]));
    assert!(by_write.contains(&b"abcd\0\0\0\0"[..]));
    // The same bytes zeroed by a cut and a growth: the same states.
    assert_eq!(by_cut, by_write);
}

/// A file that was written, never synced and removed is not on any disk a
/// crash leaves once its removal is durable. Its blocks are not choices
/// from then on.
#[test]
fn test_a_removed_file_takes_its_pending_writes_with_it() {
    use std::{cell::RefCell, collections::BTreeSet, io::Seek, io::SeekFrom};

    let run = |scratch: bool| {
        let seen: RefCell<BTreeSet<Vec<u8>>> = RefCell::new(BTreeSet::new());
        let report = Outage::new()
            .without_recovery_crashes()
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    let mut v = fs::File::create(dir.join("v"))?;
                    v.write_all(&[1; 3072])?;
                    v.sync_all()?;
                    if scratch {
                        fs::write(dir.join("scratch"), vec![9u8; 64 * 1024])?;
                        fs::remove_file(dir.join("scratch"))?;
                    }
                    fs::File::open(dir)?.sync_all()?;
                    acks.push(1);
                    // Six blocks written over and not synced: 64 states.
                    let _ = v.seek(SeekFrom::Start(0))?;
                    v.write_all(&[2; 3072])?;
                    io::Result::Ok(())
                },
                |dir: &Path, _: &[u8]| {
                    let bytes = fs::read(dir.join("v")).map_err(|e| e.to_string())?;
                    let _ = seen.borrow_mut().insert(bytes);
                    Ok::<(), String>(())
                },
            )
            .unwrap();
        (report, seen.into_inner().len())
    };
    let (plain, plain_disks) = run(false);
    let (with, with_disks) = run(true);
    assert!(plain.exhaustive, "{plain}");
    assert_eq!(plain_disks, 64);
    assert!(with.exhaustive, "{with}");
    assert_eq!(with_disks, 64);
}

/// A block size past 4 GiB makes every write one block. A state then costs
/// what was written, not the block.
#[test]
#[cfg_attr(miri, ignore = "timed")]
fn test_a_block_of_gigabytes_costs_what_was_written() {
    let started = std::time::Instant::now();
    let report = Outage::new()
        .model(Model::strict().block(1 << 32))
        .budget(Budget::exhaustive())
        .run(
            |dir: &Path, acks: &mut Acks<u8>| {
                let mut log = fs::File::create(dir.join("log"))?;
                fs::File::open(dir)?.sync_all()?;
                acks.push(0);
                for record in 0..8u8 {
                    log.write_all(&[record; 16])?;
                }
                log.sync_all()?;
                acks.push(1);
                io::Result::Ok(())
            },
            |dir: &Path, acked: &[u8]| {
                let bytes = fs::read(dir.join("log")).map_err(|e| e.to_string())?;
                if acked.len() == 2 && bytes.len() != 128 {
                    return Err(format!("{} bytes of an acknowledged log", bytes.len()));
                }
                Ok(())
            },
        )
        .unwrap();
    assert!(report.exhaustive, "{report}");
    assert!(report.states_checked > 8, "{report}");
    // 4 GiB for each state would take minutes where it ran at all.
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
}

/// A scratch file is removed, the removal made durable, and the file then
/// written through its open handle. No crash can show those bytes, so they
/// add no states.
#[test]
fn test_writes_to_a_file_whose_removal_is_durable_add_no_states() {
    let run = |scratch_writes: u8| {
        Outage::new()
            .without_recovery_crashes()
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    let mut data = fs::File::create(dir.join("data"))?;
                    data.sync_all()?;
                    let mut scratch = fs::File::create(dir.join("scratch"))?;
                    fs::File::open(dir)?.sync_all()?;
                    fs::remove_file(dir.join("scratch"))?;
                    fs::File::open(dir)?.sync_all()?;
                    acks.push(0);
                    for block in 0..scratch_writes {
                        scratch.write_all(&[block + 1; 512])?;
                    }
                    data.write_all(b"one record")?;
                    data.sync_all()?;
                    acks.push(1);
                    io::Result::Ok(())
                },
                |_: &Path, _: &[u8]| Ok::<(), String>(()),
            )
            .unwrap()
    };
    let (without, with) = (run(0), run(12));
    assert!(with.exhaustive, "{with}");
    assert_eq!(with.states_checked, without.states_checked, "{with}");
    // Each of the twelve writes is a crash point, with the one disk the
    // point before it had.
    assert_eq!(
        with.duplicates_skipped,
        without.duplicates_skipped + 12,
        "{with}"
    );
}

/// Everything kept is the whole of a write that grows the file, not a
/// length inside it: with a share of two states, the second one checked is
/// the file as it was written.
#[test]
fn test_the_second_state_of_a_short_share_keeps_a_growing_write_whole() {
    use std::cell::RefCell;

    for seed in 0..8 {
        let seen: RefCell<Vec<(usize, Vec<u8>)>> = RefCell::new(Vec::new());
        let _ = Outage::new()
            .model(Model::strict().block(4))
            .seed(seed)
            .budget(Budget::new(64, 5))
            .without_recovery_crashes()
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    let mut f = fs::File::create(dir.join("f"))?;
                    f.sync_all()?;
                    fs::File::open(dir)?.sync_all()?;
                    acks.push(0);
                    // Three blocks in one write that grows the file.
                    f.write_all(b"AAAABBBBCCCC")?;
                    acks.push(1);
                    io::Result::Ok(())
                },
                |dir: &Path, acked: &[u8]| {
                    let bytes = fs::read(dir.join("f")).map_err(|e| e.to_string())?;
                    seen.borrow_mut().push((acked.len(), bytes));
                    Ok::<(), String>(())
                },
            )
            .unwrap();
        // The first call is the disk at the end, before any crash.
        let seen = seen.into_inner();
        let after_the_write: Vec<&[u8]> = seen
            .iter()
            .skip(1)
            .filter(|(acked, _)| *acked == 1)
            .map(|(_, bytes)| bytes.as_slice())
            .collect();
        assert!(after_the_write.len() >= 2, "seed {seed}: {seen:?}");
        assert_eq!(after_the_write[0], b"", "seed {seed}: nothing kept");
        assert_eq!(
            after_the_write[1], b"AAAABBBBCCCC",
            "seed {seed}: everything kept"
        );
    }
}

/// A crash point whose states were all planned, with a share that does not
/// reach them all, is checked with nothing kept and everything kept first.
#[test]
fn test_a_short_share_of_a_planned_crash_point_checks_both_ends_first() {
    use std::{cell::RefCell, collections::BTreeSet, io::Seek, io::SeekFrom};

    let run = |seed: u64| {
        let seen: RefCell<BTreeSet<Vec<u8>>> = RefCell::new(BTreeSet::new());
        let report = Outage::new()
            .seed(seed)
            .budget(Budget::new(64, 4))
            .without_recovery_crashes()
            .run(
                |dir: &Path, acks: &mut Acks<u8>| {
                    let mut f = fs::File::create(dir.join("f"))?;
                    f.write_all(&[b'a'; 2048])?;
                    f.sync_all()?;
                    fs::File::open(dir)?.sync_all()?;
                    acks.push(1);
                    // Four blocks written over: sixteen states, and four
                    // checks for the whole run.
                    let _ = f.seek(SeekFrom::Start(0))?;
                    f.write_all(&[b'b'; 2048])?;
                    io::Result::Ok(())
                },
                |dir: &Path, _: &[u8]| {
                    let bytes = fs::read(dir.join("f")).map_err(|e| e.to_string())?;
                    let _ = seen.borrow_mut().insert(bytes);
                    Ok::<(), String>(())
                },
            )
            .unwrap();
        assert!(!report.exhaustive, "{report}");
        seen.into_inner()
    };
    let mut all = BTreeSet::new();
    for seed in 0..4 {
        let seen = run(seed);
        assert!(
            seen.contains(&vec![b'a'; 2048]),
            "seed {seed}: nothing kept"
        );
        assert!(
            seen.contains(&vec![b'b'; 2048]),
            "seed {seed}: everything kept"
        );
        assert_eq!(seen, run(seed), "the same seed checks the same states");
        all.extend(seen);
    }
    // Other seeds take other states in between.
    assert!(
        all.len() > 4,
        "{} distinct disks over four seeds",
        all.len()
    );
}
