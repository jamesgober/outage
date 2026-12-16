<h1 align="center">
    <b>outage</b>
    <br>
    <sub><sup>WHAT 1.0 WOULD FREEZE</sup></sub>
</h1>

<br>

0.9 is the beta. This page is the list I would sign at 1.0, and next to it the calls that were open when the beta started, each one settled now. Nothing here is a promise yet: it is a draft to be read during the beta, and what 1.0 still waits for is at the end.

- [What 1.0 freezes](#what-10-freezes)
  - [Names and signatures](#names-and-signatures)
  - [Behaviour](#behaviour)
  - [What can still grow](#what-can-still-grow)
- [What 1.0 does not freeze](#what-10-does-not-freeze)
- [The open points](#the-open-points)
- [Not in 1.0](#not-in-10)
- [What the beta has to show](#what-the-beta-has-to-show)

## What 1.0 freezes

### Names and signatures

Everything the [API reference](./API.md) documents, by the names and signatures it gives:

- `check`, `dry_run`, and `Outage` with `new`, `model`, `budget`, `recovery`, `without_recovery_crashes`, `seed`, `replay`, `kernel` and `run`;
- the two closures, `workload(&Path, &mut Acks<A>)` and `check(&Path, &[A])`, and what each may return;
- `Acks`, `Budget`, `Replay`, `Model` and `Names`;
- `Report`, `Failure`, `RecoveryCrash`, `Image` and `Error`, with their methods, the fields of `Report`, and the traits they implement (`Display` on `Report`, `Failure`, `Error` and `Replay`; `std::error::Error` and `From<io::Error>` on `Error`);
- `outage::fs`: every type and function in it has the signature of its namesake in `std::fs`, and outside a run it is that namesake. The [API reference](./API.md#outagefs) lists which of `std::fs` is there and what each call answers on a simulated disk;
- `outage::failpoint`: `hit`, `scope`, `global_scope`, `Scope`, `When`, `Action`, and the names of the points the simulated disk reaches (`outage.fs.create`, `outage.fs.write`, `outage.fs.set_len`, `outage.fs.sync`, `outage.fs.sync_dir`, `outage.fs.rename`, `outage.fs.remove`);
- `outage::kernel`: `Kernel`, `FileSystem`, `Fault`, `Log`, `Entry` and `Replayer`;
- `VERSION`.

### Behaviour

A name that stays while its meaning moves is not stable, so these are frozen too:

- **The crash model.** The rules in [CRASH-MODEL.md](./CRASH-MODEL.md) for blocks, lengths (a length inside one write that grew the file included), file syncs, directory syncs and names, under each of `Names::Strict`, `Names::Ordered` and `Names::Unordered`. A state the model calls possible in 1.0 stays possible in 1.x under the same settings, and a state it calls impossible stays impossible. A new rule arrives as an option that is off until asked for.
- **The defaults.** `Model::strict()` with 512-byte blocks, stale bytes off, and a failed sync dropping what it could not write. `Budget::default()` of 64 states at a crash point and 20,000 in all. A second crash during recovery on by default, with 16 and 20,000 in process and 16 and 2,000 on the kernel backend. On the kernel backend: ext4, a 512 MiB device, 16 subsets of each run of cached writes, 3 tears a write, torn at 4,096-byte boundaries.
- **What a pass and a failure mean.** `Ok(Report)` means every state checked passed; `Report::exhaustive` and `Report::recovery_exhaustive` are `true` only when no budget cut the run short, and `Report::crash_points_skipped` counts the crash points a small total left without a check. `Error::Failed` carries the first failing state in the order of exploration, reduced.
- **A bounded run reaches the end of the workload.** A total that does not cover every planned state is handed out over the crash points, so the last ones are checked as the first are.
- **A setting that cannot be honoured is an error.** A `model`, a `budget` or a `replay` next to `kernel` stops the run with `Error::Unsupported`. Nothing is ignored in silence.
- **One run is repeatable.** The same recorded operations, model, budgets and seed give the same states in the same order, and `Failure::replay` names a state that `Outage::replay` builds again.
- **What the kernel backend runs as root.** `modprobe`, `losetup`, `blockdev`, `dmsetup`, `mkfs.ext4` or `mkfs.xfs`, `mkdir`, `mount`, `chown`, `sync` and `umount`, each through `sudo -n` when the process is not root, and nothing else. A machine that allows exactly these keeps working through 1.x.
- **Where the kernel backend lets root work.** Only on files it made itself, by name, in a work directory that belongs to the calling user and that nobody else can write to; a work directory that does not qualify is refused before any command runs.
- **The toolchain.** Rust 1.85 or later, raised only in a minor release and said in the changelog. No runtime dependencies.

### What can still grow

Settled does not mean closed. In 1.x a type can gain methods; `Report` can gain fields; `Error`, `Names`, `FileSystem`, `When` and `Action` can gain variants. All of those are `#[non_exhaustive]` so that this breaks nobody.

## What 1.0 does not freeze

- **The text of a report.** `Display` on `Report`, `Failure` and `Error` is written for a person reading a test log, and it will keep changing where it can be made clearer. Code should read the methods (`Failure::message`, `point`, `lost`, `replay`), not the text.
- **How many states a bounded run checks.** A run that hits its budget is a sample. A minor release may sample better, skip more duplicates or order states differently, so the counts in a `Report` and the state a `Replay` names can differ between minor releases. Within a patch release they do not.
- **`survey/`, `cases/`, `examples/`, `benches/` and `fuzz/`.** They are in the repository, not in the API. The survey's page is a dated record of one run and is not rerun for a release unless it says so.

## The open points

These were the calls I had not made when the beta started. Each is settled now, one way or the other. What 1.0 still waits for is in [What the beta has to show](#what-the-beta-has-to-show).

1. **Replays across versions.** Settled: a `Replay` is good within a patch release and no further. The stricter promise, that 1.x never changes which state a seed gives, would pin the exploration order for good and block the improvements a sample most needs. `tests/same_states.rs` holds a patch release to it, and the failing state's image (`Failure::image`, `Image::write_to`) is the thing to keep when a failure has to outlive an upgrade.
2. **`Report` has public fields; every other result type has methods.** Settled: it stays. The fields are plain counts and the struct is `#[non_exhaustive]`, so nothing is at risk, and changing it would touch every test that reads a count.
3. **The default for a failed sync.** Settled: it stays the Linux rule, which drops the blocks the sync could not write. CI saw Linux do so on ext4 and on XFS, it is the stricter of the two rules, and `Model::failed_sync_drops(false)` gives the other.
4. **The kernel backend's budgets.** Settled: 16 subsets, 3 tears and 2,000 second crashes stay. They were set by what finishes in a CI job on GitHub's runners, which is one kind of machine, and each of them is a setting.
5. **How much of `std::fs` the shim has to cover.** Settled for 1.0: what it covers now. Permissions and locks are not there, a simulated disk has no links and keeps no times, and nothing that does not go through `std::fs` at all is seen: memory maps, direct I/O, io_uring, async runtimes. The kernel backend is the answer for those. File locks, which many stores take on a lock file, can come as an addition in a minor release after 1.0. Until then a lock taken through `std::fs` is not modelled, and the [API reference](./API.md#outagefs) says how to keep such a call out of a crash test.
6. **`Budget::new(per_point, total)` takes two numbers of one type.** Settled: `new` stays as it is. Swapped, the two compile and give a run that stops after 64 checks. Its docs say which number comes first and what that run's report shows.
7. **`Replayer::run` takes a check that returns `Result<(), String>`; `Outage::run` takes any error that prints.** Settled: the two stay different. The low-level one is mostly given closures that only look at a state and return `Ok(())`, and with a generic error each of those would need a type written out.
8. **A sampled crash point holds at most 65,536 states.** Settled: the number stays. A sample is a list in memory, and a full one is large: about 230 MiB at a crash point with 64 unsynced writes of 4 KiB. It is reached only when `per_point` is set that high, or with `Budget::exhaustive()` at a crash point that has more states than a `usize` counts. Building the list as it is used would take that memory away without changing a state, and can come in a minor release.
9. **A thread the workload leaves running.** Settled: it is not caught. It keeps reaching the same directory, and what it writes lands in the state being checked. The docs say to join them. Catching it would mean telling a stray thread from one the check started, and I do not see how without false alarms.
10. **Getters.** Settled: none are added for 1.0. `Model` and `Budget` can be asked for everything they were given. `Kernel` answers for its mount point only, and `Fault`, `Replayer` and `Outage` for nothing. One is added when a caller asks for it.
11. **The kernel backend checked some subsets twice.** Settled in 0.9.3: those are left out. Among the subsets of a run of cached writes are the ones that keep the first writes and no others, and each of those is the device after the last of them, which is a state of its own. The counts a kernel run reports went down with that, and the numbers in the docs were measured again. One repeat stays: a flush leaves the device as the write before it left it, and the state after a flush is still checked, because every logged entry is a crash point and reports number them that way.
12. **A read-only handle can sync, and a positioned write through an append handle lands at its offset.** Settled: both stay as documented differences from `std::fs`. Windows refuses the first and Linux appends for the second. Matching either would mean the simulated disk behaving differently by host, which it does nowhere else.
13. **A work directory under a directory its group can write to is refused, also when the group is yours alone.** Settled: it stays strict. On a system that gives every user a group of their own and a umask of 002, a directory made with `mkdir` is group writable and nobody else is in the group. The kernel backend cannot tell that group from a shared one without the user database, which is not always on the machine. `chmod g-w` on the directory the error names, or a work directory somewhere else, gets past it.

## Not in 1.0

Said here so that nobody waits for them:

- **A real-file-system backend for macOS or Windows.** The kernel backend is Linux: it is built on device-mapper. On macOS and Windows the in-process backend and `dry_run` are what runs. A crate whose bug lives in its Windows or macOS write path, below `std::fs`, is not reached.
- **More than one crash during recovery.** One level is explored on both backends.
- **A device that fails one request in many, or one sector.** A fault on the kernel backend is the whole device from one moment on.
- **Thread interleavings.** Operations are recorded in the order the disk saw them.
- **Lengths between block boundaries.** A file can end inside a write at a block boundary, not in the middle of a block.

Each of these can arrive in 1.x as an addition. None needs a break.

## What the beta has to show

Before I would call it 1.0, with where each stands:

- **outage in the test suites of at least two crates that are not toys, through one release cycle of each, without a change to the API on their account.** The crates are there, the cycles were short. wal-db runs its crash tests on outage from its 1.8.0, and lsm-db from its 1.13.1. Each has had a release since, wal-db 1.8.1 and lsm-db 1.13.2, and the API did not change for either. nex-db is public too, and its CI has run outage's crash points since 0.9.1 and power-cut tests of its directory handling since 0.9.35, through 0.9.39.
- **The kernel backend on a kernel other than the one GitHub's runner ships, and on real hardware at least once.** Waiting. Neither has been done.
- **Every open point above closed, one way or the other, and written into this page.** Done.
- **No report of a false alarm left unexplained**: a state outage called possible that the file system in question cannot produce under the rule that was chosen. None is open. A long seeded search of the name rules ran to its end on the code that is outage 0.9.4 and raised no alarm: 180 million seeds for each of the strict, ordered and unordered rules, once with syncs in the middle of the workload and once without, and 90 million for the strict rule with stale bytes on.
