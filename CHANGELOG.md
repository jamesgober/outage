# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.9.4] - 2026-12-14

One fix on the kernel backend. No change to the API, and nothing changes
on the in-process backend.

### Fixed

- The kernel backend flushes its own setup to the device before the
  workload starts: the file system, its mount, and the directory given to
  the workload with the caller as its owner. It did not, so that setup was
  only as durable as the workload's first sync made it. A workload that
  acknowledged something before anything of its own was durable could get
  a first crash state that was the file system as `mkfs` left it, with its
  root directory still root's. A check that had to make a file or a
  directory there was refused, and the run reported that refusal in place
  of what the check had to say about the state.

  On ext4 and XFS a sync of the workload's own files commits the journal,
  and the owner change with it, so a store whose first acknowledgement
  follows a sync was not affected. A store that acknowledges with nothing
  durable fails either way; what changes for it is that the report now
  says what was lost.

  `sync` was already among the commands the backend runs as root, so
  nothing new has to be allowed.

### Changed

- A run on the kernel backend has a few more log entries before the first
  acknowledgement: the flush of the setup. On XFS the crash points from
  there on are the ones 0.9.3 had. On ext4 a run has about two more crash
  points and a few more states. No outcome changed: CI's kernel runs, the
  store-io case and every row of the survey pass or fail as before.
- The numbers in the docs that come from the kernel backend were measured
  once more on this code, in [one CI run](https://github.com/jamesgober/outage/actions/runs/49291445814)
  and [one run of the survey](https://github.com/jamesgober/outage/actions/runs/49282569390):
  - README, the careful log: 107 states on ext4 and 963 more after a
    second crash (0.9.3: 105 and 945), 69 on XFS (68). The careful
    recovery passed 3,106 second crashes on ext4 and 2,361 on XFS (2,994
    and 2,379).
  - [cases/store-io](cases/store-io/README.md): 703 states at 325 crash
    points on ext4 and 486 at 296 on XFS (711 at 336 and 488 at 296). With
    a device that fails, the XFS rows have 1,111 states after a second
    crash, where they had 1,120: that budget is up to 40 for each run.
  - [docs/SURVEY.md](docs/SURVEY.md): both tables. On XFS all but three
    cells are the ones 0.9.3 had; on ext4 every cell moved, most of them
    by a few crash points.
  - [docs/PERFORMANCE.md](docs/PERFORMANCE.md): 7.5 states a second on
    ext4 and 7.7 on XFS in that CI run.

## [0.9.3] - 2026-12-14

The kernel backend stops checking some crash states twice, so a run on it
reports fewer states than it did for the same log. No result changed: every
kernel run in CI and every row of the survey passes or fails as before.
Nothing changes on the in-process backend, and there is no change to the
API.

A release that changes counts would be a minor release once 1.0 is out.
It is made now, in the beta, so that the numbers in these docs do not move
again on its account.

### Changed

- The kernel backend no longer checks a subset of cached writes that is a
  state it checks anyway. Among the subsets of a run of cached writes are
  the ones that keep the run's first writes and no others, and each of
  those is the device after the last of them, which is checked as the
  state after that entry. With three cached writes before a flush, six
  proper subsets were checked and two of them twice; now four are. A run
  reports fewer states for the same log, in `states_checked` and in the
  count after a second crash. No state that was reached is left out, and
  the in-process backend is not touched: `tests/same_states.rs` passes
  unchanged.
- `Kernel::subsets` and `Replayer::subsets` set the most subsets looked at
  for one run of cached writes, as before. The ones left out count towards
  that number, so the states checked for a run can be a few below it.
- Every number in the docs that comes from the kernel backend was measured
  again, in [one CI run](https://github.com/jamesgober/outage/actions/runs/49271712169) and
  [one run of the survey](https://github.com/jamesgober/outage/actions/runs/49271724341),
  both on the code of this release. The outcomes are the ones the pages
  had. The counts are lower, and part of each difference is the file
  system's own writeback, which moves these counts a little from run to
  run:
  - README, the careful log: 105 states on ext4 and 945 more after a
    second crash (were 121 and 1,331), 68 on XFS (was 69). The careful
    recovery passed 2,994 second crashes on ext4 and 2,379 on XFS (were
    3,835 and 2,503).
  - [cases/store-io](cases/store-io/README.md): 711 states on ext4 and 488
    on XFS (were 739 and 493), with 4,000 more after a second crash on
    each, as before. The rows for a device that fails are the same: 99
    and 106 states, 1,120 more after a second crash.
  - [docs/SURVEY.md](docs/SURVEY.md): both tables, every cell that passes.
    In the first, redb on ext4 is 461 states at 208 crash points (was 494
    at 208) and SQLite with a rollback journal is 1,069 at 460 (was 1,218
    at 476). Nine configurations pass and sled 0.34.7 fails at the first
    record on both file systems, as before.
  - [docs/PERFORMANCE.md](docs/PERFORMANCE.md): the kernel backend's
    states a second, from the same CI run: 8.0 on ext4 and 5.1 on XFS.
- [What 1.0 would freeze](docs/STABILITY-1.0.md) has every open call of
  the beta settled, each with its reason, and says what 1.0 still waits
  for.

## [0.9.2] - 2026-12-14

Faster in five places. No change to the API, and a bounded run checks the
same states in the same order as in 0.9.1.

The numbers are from one Windows machine that was doing other work at the
time, so the ratios mean more than the figures.

### Changed

- A directory sync that makes only new names durable costs what is pending
  and no longer a copy of everything durable. Recording a workload that
  creates 16,000 files and syncs the directory after each one took 1.7
  seconds; 0.9.1 took between 105 and 244 seconds over four runs. A sync
  that makes a rename or a removal durable still copies the durable tree
  once, about 3 ms in a directory of 16,000 files.
- The states a second crash has at a point of recovery are counted without
  being built, once recovery has as many unsynced writes as the budget for
  one crash point. A recovery that makes 256 writes of 4 KiB before it
  syncs: 4.9 seconds for the run, was 20.7, with the same 18,227 states
  after a second crash. What is left is the states themselves: each one is
  as large as what recovery wrote.
- `failpoint::hit` takes the lock only while a point of a `global_scope` is
  armed. With 16 threads that each have a point of their own armed, a hit
  of another name costs about 10 ns; it was about 1,000.
- A crash state is built from each file's own choices, not from a search
  through every file's. With 6,400 files that have unsynced writes at one
  crash point, a state takes about 100 ms; it took about 240.
- A failed sync of a file that was cut and grown back keeps one block of
  zeroes for all the blocks that hold nothing else. For a file of 128 MiB
  the run's peak memory went from 554 MiB to 438 MiB.
- The docs of `Budget::new` say which number comes first and what a run
  with the two swapped looks like.

### Added

- `tests/same_states.rs`: thirty bounded runs, five workloads under six
  models, whose reports and states are written down. Each check takes a
  fingerprint of every state it is shown, in order. The lines in the test
  were printed by 0.9.1 and this release prints the same ones; a patch
  release that changes which states a seed gives fails here.

## [0.9.1] - 2026-12-14

No change to the library. A third finding in `cases/wal-db`, one more
store in the planted-bugs example, and a README in the package that says
what the repository says.

### Added

- A third finding in `cases/wal-db`, rerun by the same command against
  wal-db 1.6.0 and 1.6.1 from crates.io. In 1.6.0 on Unix, the name of a
  segmented log's directory could be left unflushed: after an open that
  failed and a second one, or under a directory the open had to make above
  the log, one record was acknowledged and none came back. 1.6.1 passes
  every state. It was shown on the in-process backend under the strict name
  rule, which is what POSIX promises, and on no real file system. It is on
  wal-db's Unix code path alone, so on a Windows host the command leaves it
  out and says so.

### Changed

- `examples/planted_bugs.rs` also runs the log that ignores a failed sync,
  so the example shows all nine planted bugs the tests have. The README
  said eight in one place and listed nine in another; both say nine now.
- The README says that wal-db, from 1.8.0, runs its own crash tests on
  outage's simulated disk, and names the two bugs its release notes say
  those tests found. Both rest on the in-process model, with no power cut
  to a real disk.

## [0.9.0] - 2026-12-10

The beta. Four more things the in-process model can do to a store, files
that no longer cost their whole size at every crash state, and a pass
over the whole API before it is frozen. From here to 1.0 the API changes
only for a defect; `docs/STABILITY-1.0.md` lists what 1.0 would freeze and
what is still open. The numbers 0.5 to 0.8 were not used.

### Added

- `Names::Unordered` and `Model::unordered()`: a directory keeps any of its
  pending name changes at a crash, a later one without an earlier one
  included. For file systems that order nothing. A store that creates the
  new file, removes the old one and syncs the directory once passes under
  the other two rules and loses both files under this one.
- `Model::stale(true)`: where a file grew and the bytes written there were
  lost, the place can read as what was there before instead of zeroes: the
  file's own bytes from before it was cut shorter, or noise. A log that is
  emptied by cutting it and written again gets its old records back, whole.
- `Model::failed_sync_drops`, on by default: when a failpoint fails a file
  sync, the blocks it was to write are dropped. They are on the disk or
  not, and a later sync that succeeds does not settle them unless the
  program wrote them again. This is what Linux does. A store that syncs
  again after a failure and carries on is caught, and the report names the
  failed sync.
- `Model::stale_bytes()` and `Model::drops_on_failed_sync()` read the
  settings.
- `Report::crash_points_skipped`: crash points that got no check because
  the total ran out.
- Three more planted bugs in `examples/planted_bugs.rs` and the tests, one
  for each of the above.
- A second, larger workload in the survey (`--load churn`): 96 steps over
  24 keys, with values written again and deleted, some of 40 KiB and more,
  and the crate's own housekeeping run half-way where it has a call for
  it. Nine of nine configurations pass it on ext4 and on XFS; the table
  is in `docs/SURVEY.md`.
- `--faults N` in the survey: each workload on a device that fails after
  an acknowledgement, as `cases/store-io` does for one crate.
- A second finding in `cases/wal-db`, rerun by the same command against
  wal-db 1.5.0 and 1.6.0 from crates.io. In 1.5.0, after a sync failed and
  the log was opened again, `append_and_sync` acknowledged a record behind
  one that was not on the disk: four acknowledged, two came back. 1.6.0
  passes every state. It was shown on the in-process backend, with a
  failpoint failing the sync and the model's rule for what that leaves
  behind, and not on a device that fails under a real file system.
- `benches/states.rs`: crash states checked per second against the size of
  the store, the length of the workload and the bytes not yet synced.
  `cargo bench --bench states` runs it.
- Four more pages under `docs/`: `PERFORMANCE.md` (the measured tables and
  what to do with a slow test), `ARCHITECTURE.md` (the modules and what
  happens during one run), `PLATFORM-NOTES.md` (what runs where and what
  the kernel backend needs) and `SECURITY.md` (what the kernel backend runs
  as root, the work directory, what a run leaves behind).
- A fuzz target for the `dm-log-writes` log reader and the replay over it
  (`fuzz/`, `cargo +nightly fuzz run log fuzz/seeds/log`). CI runs it for
  two minutes on every push.
- `examples/soak.rs`: seeded rounds over the planted-bug stores, each with
  a workload size, a model and a budget drawn from the seed. It stops at
  the first round where a careful store fails, a run is not repeatable, a
  failure does not replay, or a run that checked every state missed the
  bug. `cargo run --release --example soak -- --seconds 600`.
- `Failure::operations()`, `operation()`, `trace()`, `seed()` and `rules()`,
  and `RecoveryCrash::operation()` and `trace()`: the rest of what the
  report prints, as values.
- More of `std::fs` in `outage::fs`, so that swapping the import compiles
  for more stores: `canonicalize`, `symlink_metadata`, `hard_link`,
  `read_link`, `File::set_modified`, `Metadata::modified`, `accessed`,
  `created` and `is_symlink`, `FileType::is_symlink`, and the platform's
  `OpenOptionsExt` on `OpenOptions`. On a real path each is the `std` call.
  A simulated disk has no links, times, permissions or open flags; the API
  reference says what each one answers there.
- `Model` is `Copy`, and `Model`, `Names`, `Budget`, `Replay`, `Fault`,
  `FileSystem`, `Kernel`, `Replayer`, `failpoint::When`,
  `failpoint::Action` and `fs::FileType` are `Hash`. `Kernel` and
  `Replayer` are `PartialEq` and `Eq`. `Image::read` and `Image::write_to`
  take any path type.
- `tests/names.rs`: a seeded search for false alarms in the name rules.
  Random file and directory operations, then every file and directory
  synced once in a random order: the disk has to be the tree, under each
  rule. It found the two rename cases under Fixed.
- The in-process model can leave a file ending inside one write. A write
  that grows a file over several blocks adds up to three lengths to the
  choices at a crash: after its first block, after half of them, and
  before its last. Real file systems move the length on as the blocks
  reach the device, so a crash during a large append can leave a file that
  is longer than before and shorter than the write made it. A store that
  appends several records at once and takes the length for a whole number
  of records is caught by this and was not before. The report says "the
  file ends at N, part-way through this write".
- Kernel-backend runs in one process take turns by themselves. Kernel
  tests in one test binary no longer need `--test-threads=1`.

### Changed

- **Breaking.** `kernel::subsets` is no longer public. It picked which
  cached writes a crash state keeps; `Kernel::subsets` and
  `Replayer::subsets` set its cap as before. Nothing replaces a direct call.
- **Breaking.** `failpoint::Action::Panic` and the `failpoint!` macro are
  removed. Nothing here used either. `outage::failpoint!("name")` was
  `outage::failpoint::hit("name")?`; write that. A panic at a point is a
  `panic!` behind `if hit("name").is_err()`.
- **Breaking in behaviour.** Failpoints are quiet while the check runs. A
  scope armed around `Outage::run` used to fire inside the check too, on
  whichever crash state reached the count. A check has no way to get a
  failure from a failpoint now; nothing here needed one.
- **Breaking.** `Model::block` takes a `u64` and `Model::block_size`
  returns one, like `Kernel::block` and `Replayer::block`. Migration: a
  literal needs nothing; a `u32` variable needs `u64::from(..)`.
- `Log::open` takes `impl AsRef<Path>` instead of `&Path`. A call with
  `&path` still compiles.
- `kernel::Log`, `Entry`, `Replayer`, `Fault` and `outage::failpoint` are
  now on the list of what is settled in [docs/API.md](docs/API.md).
- **Breaking in behaviour.** A sync that a failpoint fails used to leave
  the file's writes pending, so the next sync that succeeded made them
  durable. Now they are dropped (see above). A test that armed
  `outage.fs.sync` and expects the old behaviour sets
  `Model::failed_sync_drops(false)`.
- A failed file sync is recorded and shown in the trace. It was the one
  operation that left nothing behind.
- File contents on the simulated disk are kept in 64 KiB pieces, in groups
  of 64, that crash states share. A state costs what it changes, not the
  size of its files. On my machine a store of 64 MiB went from 6 states a
  second to 431 with a check that reads the whole file, and to 13,254 with
  a check that reads the tail of it. `docs/PERFORMANCE.md` has the tables.
- A state's files are built in runs of neighbouring blocks that kept the
  same operations, not block by block. With 8 MiB pending at a crash point
  a state took 6.4 ms and takes 4.6.
- `Failure::during_recovery()` is `Failure::recovery_crash()`, and
  `Replay::recovery()` is `Replay::recovery_crash()`. `during_recovery`
  is now only the builder on `Replay`, and `recovery` only the setting on
  `Outage`. Migration: rename the two calls.
- On the kernel backend, a `model`, a `budget` or a `replay` set to
  anything but its default now stops the run with `Error::Unsupported`.
  They were ignored there, so a run looked like it had used them.
  Migration: take the call off the kernel run; the kernel backend's limits
  are on `Kernel`.
- `failpoint::global_scope()` panics on a thread that already holds the
  global scope. It used to wait for itself and never return.
- A run of the same workload checks more states than it did, and a
  bounded run samples different ones, because of the lengths above.

### Fixed

- **A file renamed from one directory into another could end with both
  names, or back under the old one.** Under the strict rule a directory
  sync made durable the name changes that directory owns and left the
  earlier changes of the same file, owned by another directory, to be
  applied later and out of order. A file created in `tmp`, renamed into
  `data`, with `data` and then `tmp` synced, was durably in both. A
  directory made and renamed into place came out as an empty file. A file
  moved to another directory and back ended in the wrong one. These were
  false alarms on correct code, in 0.1 to 0.4. Now the names of one file
  are durable in order: a change that is durable takes every earlier
  pending change of that file with it. The unordered rule had the same
  fault and has the same fix; the ordered rule and the kernel backend
  never had it.
- **A total budget smaller than the run was spent on its first crash
  points, and the rest were never checked.** 600 writes without a sync and
  then an acknowledgement passed with the default budget, because the
  20,000 checks were gone before the crash point that shows it. The total
  is now handed out over all crash points by the states each has, at least
  one check each while there is one for each, and
  `Report::crash_points_skipped` counts the crash points that got none. A
  crash point whose share does not reach all its states gets nothing kept
  and everything kept first, and the rest in an order the seed picks.
  Breaking in behaviour: a bounded run checks other states than it did,
  and a `Replay` from 0.4 names the same state only if the total did not
  bind.
- The losses a failure lists are reduced in halves and again until no
  loss can be restored on its own, within 512 runs of the check. The old
  reduction stopped after 256 and could list hundreds of losses where one
  mattered.
- A write on the simulated disk past 4 GiB is refused, as `set_len`
  already was. It used to make a file of that length.
- `kernel::Log::apply` refuses an entry that reaches past the end of the
  image, with `InvalidData`, and so does a replay. A damaged log could
  name a discard of any length, and that many zeroes were written.
- `fs::Metadata::is_file` and `fs::FileType::is_file` on a real path say
  what `std` says. They were `!is_dir`, so a device or a link that was not
  followed read as a file.
- The kernel backend checks its work directory before root touches it: it
  makes it with mode 0700, and refuses one that belongs to another user or
  that others can write to. Image files are made new by name and never
  through a link. In a directory someone else could write to, root could
  be led to format or mount a file of their choosing.
- The kernel backend's cleanup tries every step. It used to stop at the
  first that failed, so a mount that was still busy left the device-mapper
  devices and two loop devices behind. A device that stays busy is now set
  to go when it is closed, and a run that finds its mount point taken says
  so instead of mounting over it.
- The copy of a state that recovery is cut on is removed however the step
  ends.
- The line a failure prints to check it again says to add the run's model
  and budgets. With a model or a budget of its own the line alone named
  another state.
- A run with a large `per_point` no longer lists every state of a crash
  point before it checks the first. `Budget::exhaustive()` on a crash point
  with thirty unsynced blocks used to build a thousand million states in
  memory; they are now counted through. A sampled crash point holds at
  most 65,536 states.
- On a simulated disk `OpenOptions` refuses `append` with `truncate`, as
  `std` does.
- On Windows the `\\?\` form of a path under a simulated disk is served by
  the disk. It used to go to the real file system and fail.
- A failpoint reached from a destructor while its thread is ending no
  longer panics, and a global point counts a hit that the thread's own
  point of the same name decided.
- **A file that a rename replaced could come back for good.** `x` is
  replaced by a rename, the file that replaced it moves on to another
  directory, and both directories are synced: `x` is gone on any file
  system, and under the strict and the unordered rule the old `x` was
  durable again with nothing pending. A false alarm on correct code, in
  0.1 to 0.4. The directory now keeps the removal of the old file as a
  change of its own until it is synced.
- **A file moved into a directory that was then removed could come back,
  or be lost.** A removed directory can never be synced, so the name
  changes it owned stayed pending for ever: a file moved into `trash`,
  removed there, with `trash` removed and its parent synced, was back
  under its old name. And a file moved through such a directory into a
  third one could be in none of them. Now what happened inside a removed
  directory is durable when its removal is, and a file that moved on
  through it is under its first name until the directory it went to is
  synced.
- **A durable file moved out of a directory that was then removed or
  replaced could be lost.** The crash state kept the removal and not the
  rename that had taken the file out first, so the file was in neither
  place. A false alarm on correct code. A crash that keeps the removal now
  keeps every move out of the directory and the removal of every
  directory that was in it, also when the directory was synced through a
  handle opened before it was removed. In the same way a
  directory that moves out of its parent, with the parent then moved into
  it, is never inside itself, whether a crash or a sync from the bottom
  up decides which of the renames are durable. A second seeded search, which checks at
  every crash that nothing durable is lost, found these and is in the test
  suite (`tests/names_kept.rs`).
- `File::try_clone` on a simulated disk gives a handle that shares the
  position with the first, as `std` does. Each used to have its own, so a
  store that scanned a log through a clone and then appended through the
  handle wrote over the start of the file under outage and nowhere else.
  Two threads that write through clones each start where the last write
  ended.
- A second crash is no longer listed for every state of recovery before
  the budget is applied. A recovery that rewrote 48 blocks before its sync
  ran out of memory with `.recovery(Budget::exhaustive())`, and with a
  budget of eight it built the list all the same. The states are numbered
  and taken in an order the seed picks, and one crash point of recovery
  is held in memory at a time: a recovery that copied 2 MiB in 4 KiB
  writes took over 200 MiB for each state it was cut on, and takes under
  10.
- The budget of second crashes is shared out over the workload states
  that are checked. It was shared out over every planned state, so with a
  workload that rewrites blocks most of it went to duplicates and was
  lost: 5 of 120 second crashes were used where all 120 are now.
- A file that was written, never synced and removed keeps no pending
  writes once its removal is durable. Its blocks stayed as choices at
  every later crash point, so 64 KiB of scratch space turned a run that
  fits the budget into a sample. What is written through an open handle
  after the removal is durable is not a choice either.
- A state is built up to where the file can end and no further. With a
  very large `Model::block`, set to make every write one block, each state
  cost the block: 2.8 s for 285 states at 64 MiB.
- A name with a NUL byte is refused with `InvalidInput` on a simulated
  disk, as `std` refuses it, also in a `rename` and when a `..` follows
  the name.
- The kernel backend checks its mount point as it checks its work
  directory: a link, a file, or a name in a directory others can write to
  is refused before root makes or mounts anything there. A work directory
  under a directory others can write to is refused too, unless that one
  has the sticky bit. Every directory above the two is looked at, up to
  the root and as the real directories behind any link: one that belongs
  to a user other than root and the caller is refused as well. The
  workload and the check are given the mount point without a link on the
  way. Every mount is `nosuid,nodev`. A mount point reached through a
  link, or one with a space in its name, is found in the table of mounts.
- The image a kernel-backend failure keeps is the device as the crash
  left it. It used to be the file the check had mounted, with the journal
  replayed and whatever recovery wrote in it. It is the one image that
  stays: the base it was built from goes, and after a second crash the
  first crash's image goes too.
- A replay that stops with an error removes the images it made, and an
  error about the work directory names it. A state that will not unmount
  stops the run with `Error::Io`; it used to read as a failed check. The
  error says where the state is still mounted and what the check had
  said, and nothing is built over the mounted file.

## [0.4.0] - 2026-12-09

The kernel backend catches up with the in-process one and goes past it in
one place: a second crash during recovery, torn writes on by default, and a
device that fails instead of losing power.

### Added

- **A second crash on the kernel backend.** Each state that passes is
  mounted again through a `log-writes` target of its own; what the check
  writes there once the mount has finished (the store's recovery) is logged
  and cut like the workload's writes. The file system's own journal replay
  at the mount is not cut. `Outage::recovery`
  and `Outage::without_recovery_crashes` now apply to both backends. The
  default budget on the kernel backend is `Budget::new(16, 2_000)`.
  `Failure::during_recovery` reports the second crash, and
  `Failure::kept_at` is then the image that crash left.
- **A device that fails.** `Kernel::fault(Fault::writes(n))` refuses every
  write and flush from the workload's acknowledgement `n` on (`dm-flakey`);
  `Fault::everything(n)` refuses every request (`dm-error`);
  `.until(m)` brings the device back. From the failure on the workload may
  return an error, and the states from there to the end are checked against
  what had been acknowledged. A store that reports success after a failed
  sync is caught this way. A fault the workload never reaches is an error.
- `Kernel::block(bytes)`: the unit a torn write is cut at, 4096 by default.
  `block(512)` tears inside a file system block.
- `Replayer::block(bytes)` and `Entry::is_write()`.
- `cases/store-io`: the `kernel` run tears writes and cuts the writable
  open with a second power cut, and a new `faults` command runs the
  workload on a device that fails after each value it pushes.
- The survey takes `--tears N` and `--second-crash`. Without them it is the
  run its page tabulates: whole writes, one power cut.

### Changed

- **Breaking (behaviour):** `Kernel::tears` and `Replayer::tears` default to
  3 instead of 0, and FUA writes and writes that carry a flush are torn as
  well as cached ones. A run now checks more states and can fail where 0.3
  passed. Migration: `.tears(0)` gives the states of 0.3.
- **Breaking (behaviour):** the kernel backend cuts recovery by default, so
  a check that writes runs more often, and one that takes traces of its own
  interrupted run for damage now fails there as it already did in process.
  Migration: `.without_recovery_crashes()` gives the run of 0.3.
- ext4 is made with `lazy_itable_init=0,lazy_journal_init=0`, so that no
  kernel thread writes to the device behind the workload.
- The kernel backend needs `sync` among the commands it may run as root,
  and the `dm-flakey` module when `Fault::writes` is used.

### Notes

- A tear inside a block (`block(512)`) cuts the file system's own blocks
  too. A file system that then does not mount is reported as a failing
  state; the crash-model document says how to read that.
- There is still no real-file-system backend for macOS or Windows. The
  in-process backend and `dry_run` are what runs there.

## [0.3.0] - 2026-12-09

The API was read again next to two real uses, `cases/wal-db` and the new
`cases/store-io`, and the names are now meant to stay until 1.0.
`docs/API.md` says what is settled and what is not. `Acks`, `Budget` and
`Replay` keep their names.

### Added

- `outage::dry_run(dir, workload, check)`: the workload once in a real
  directory and the check once on what it left, with no crash. For the
  places where the crash states cannot be built, such as a kernel-backend
  test on macOS or Windows. Both the survey and the store-io case had
  written this by hand.
- `Replay::point()`, `Replay::state()` and `Replay::recovery()`, and a
  `Display` for `Replay` that prints the expression which builds it.
- `cases/store-io`: store-io 0.6.1 from crates.io, unchanged, on the kernel
  backend, on ext4 and XFS in CI. store-io writes with direct I/O through
  io_uring, so the in-process backend cannot see it; the folder's README
  says what the run covers and what it leaves out.
- `survey/` and `docs/SURVEY.md`: the kernel backend run against published
  storage crates (redb, sled 0.34.7, fjall, okaywal, SQLite through rusqlite,
  wal-db, lsm-db, page-db, emdb) on ext4 and XFS, with a workflow that
  reruns it by hand and weekly. The `survey/` crate is not part of the
  published package.

### Changed

- **Breaking:** the fields of `Replay` are private and it is no longer
  `#[non_exhaustive]`. Migration: `replay.point` becomes `replay.point()`,
  `replay.state` becomes `replay.state()`, `replay.recovery` becomes
  `replay.recovery()`. Building one is unchanged: `Replay::new(point, state)`
  and `.during_recovery(point, state)`.
- `Error::NoSuchState` prints the whole state it was asked for, a second
  crash included.
- The message of `Error::Unsupported` off Linux names `dry_run`.

### Fixed

- `Error::Io` printed `outage: outage: ...` for errors the kernel backend
  had already named. It prints the name once.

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

[Unreleased]: https://github.com/jamesgober/outage/compare/v0.9.4...HEAD
[0.9.4]: https://github.com/jamesgober/outage/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/jamesgober/outage/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/jamesgober/outage/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/jamesgober/outage/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/jamesgober/outage/compare/v0.4.0...v0.9.0
[0.4.0]: https://github.com/jamesgober/outage/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/jamesgober/outage/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/jamesgober/outage/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/jamesgober/outage/releases/tag/v0.1.0
