# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `survey/` and `docs/SURVEY.md`: the kernel backend run against published
  storage crates (redb, sled, fjall, okaywal, SQLite through rusqlite,
  wal-db, lsm-db, page-db, emdb) on ext4 and XFS, with a workflow that
  reruns it by hand and weekly. The `survey/` crate is not part of the
  published package.

## [0.2.0] - 2026-12-07

### Added

- Crashes during recovery (in-process backend). When the check passes on a
  crash state and wrote to the disk while doing so, those operations are cut
  like the workload's, and the check runs again on each state a second crash
  could leave. On by default; a check that only reads costs nothing more.
- `Outage::recovery(Budget)` sizes it (default: 16 states per crash point
  inside recovery, 20,000 checks per run, spread evenly over the workload's
  crash states) and `Outage::without_recovery_crashes()` turns it off.
- `Report::recovery_crash_points`, `Report::recovery_states_checked` and
  `Report::recovery_exhaustive`.
- `Failure::during_recovery()` and `RecoveryCrash`: the second crash of a
  failure that needs two, with what it took of recovery's own operations.
  The printed report shows both crashes.
- `Replay::new(point, state)` and `Replay::during_recovery(point, state)`.
- A planted bug that only a second crash catches: a store whose recovery
  empties its journal before syncing the data file it rebuilt
  (`examples/toys`, `tests/planted_bugs.rs`).
- `cases/wal-db`: one command that reruns a finding against wal-db 1.4.0 and
  1.4.1 from crates.io. In 1.4.0 a `truncate_after` on a segment boundary
  returned without having flushed anything on Windows; 1.4.1 passes. Loss on
  a real NTFS disk was not demonstrated.

### Changed

- **Breaking:** `Replay` is `#[non_exhaustive]` and has a `recovery` field.
  Build one with `Replay::new(point, state)` instead of a struct literal.
- **Breaking in effect:** a check that writes is now run again after a second
  crash. A test whose check leaves something behind and later takes it for
  damage fails where it passed under 0.1; the report says "a crash during
  recovery". `without_recovery_crashes()` restores the old behaviour.
- A failure prints `Replay::new(..)` in its "check it again" line.

## [0.1.0] - 2026-12-03

### Added

- `outage::check` and `Outage`: run a workload once, then run a check on the
  disk states a power cut could leave at every crash point from the first
  acknowledgement on.
- The in-process backend: a simulated disk with a written-down crash model
  (`Model`, `Names`): blocks that keep a prefix of their pending writes,
  lengths chosen apart from blocks, names durable at a directory sync
  (strict) or at any sync in order (ordered).
- `outage::fs`: the part of `std::fs` that storage code uses, recording on a
  simulated disk and passing every other path to the real file system.
- `Budget`: bounded exploration by default, every state of the model on
  request; `Report` says which of the two a run was.
- `Failure`: the earliest failing crash point explored, the losses needed
  for it, the recorded operations up to it, and a `Replay` that checks the
  same state again.
- The kernel backend (`outage::kernel`, Linux): a real file system on a
  `dm-log-writes` device, rebuilt after every logged entry and for subsets of
  the writes cached before each flush. `Log` and `Replayer` read and replay
  such a log on any platform.
- `outage::failpoint`: named points armed per thread or process-wide, with
  count-based triggers; the simulated disk reaches one before every
  operation.
- Examples `quick_start` and `planted_bugs`.

[Unreleased]: https://github.com/jamesgober/outage/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/jamesgober/outage/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/jamesgober/outage/releases/tag/v0.1.0
