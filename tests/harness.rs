//! How a run behaves: what it refuses to judge, what it reports, and that
//! the same inputs give the same states.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{io::Write, path::Path};

use outage::{Acks, Budget, Error, Model, Outage, Replay, fs};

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
    // 2 lengths, 2 choices per block.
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
    // The empty file, and the full length with each of the 8 block patterns.
    let seen = seen.borrow();
    assert_eq!(seen.len(), 9, "{report}");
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
        .replay(Replay {
            point: found.point(),
            state: 9_999,
        })
        .run(workload(), check);
    assert!(matches!(none, Err(Error::NoSuchState(_))));
    let none = Outage::new()
        .replay(Replay {
            point: 9_999,
            state: 0,
        })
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
