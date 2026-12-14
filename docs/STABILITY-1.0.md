<h1 align="center">
    <b>outage</b>
    <br>
    <sub><sup>WHAT 1.0 WOULD FREEZE</sup></sub>
</h1>

<br>

0.9 is the beta. This page is the list I would sign at 1.0, and next to it the list of what I have not decided. Nothing here is a promise yet: it is a draft to be read during the beta, and the second half is the part to argue with.

- [What 1.0 freezes](#what-10-freezes)
  - [Names and signatures](#names-and-signatures)
  - [Behaviour](#behaviour)
  - [What can still grow](#what-can-still-grow)
- [What 1.0 does not freeze](#what-10-does-not-freeze)
- [Still open](#still-open)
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

## Still open

These are the calls I have not made. Each has the answer I lean to.

1. **Replays across versions.** Above I say a `Replay` is good within a patch release. The stricter promise, that 1.x never changes which state a seed gives, would pin the exploration order for good and block the improvements a sample most needs. I lean to the weaker promise, with the failing state's image (`Failure::image`, `Image::write_to`) as the thing to keep when a failure has to outlive an upgrade.
2. **`Report` has public fields; every other result type has methods.** The fields are plain counts and the struct is `#[non_exhaustive]`, so nothing is at risk. It is still two styles in one module. Changing it touches every test that reads a count. I lean to leaving it.
3. **The default for a failed sync.** Dropping the unwritten blocks is what Linux does, and CI saw it do so on ext4 and on XFS. A system that keeps the pages dirty writes them at the next sync. The default follows Linux because that is where most of this code runs and because it is the stricter of the two. `Model::failed_sync_drops(false)` gives the other. If 1.0 should default to the lenient rule instead, this is the moment.
4. **The kernel backend's budgets.** 16 subsets, 3 tears and 2,000 second crashes were set by what finishes in a CI job on GitHub's runners. They are defaults, so they are behaviour, and they were tuned on one kind of machine.
5. **How much of `std::fs` the shim has to cover.** Permissions and locks are not there, a simulated disk has no links and keeps no times, and nothing that does not go through `std::fs` at all is seen: memory maps, direct I/O, io_uring, async runtimes. The kernel backend is the answer for those today. Whether 1.0 needs any of them in process is open; I lean to no, with one exception worth a look: file locks, which many stores take on a lock file and which could be recorded as a no-op once the minimum Rust has `File::lock`.
6. **`Budget::new(per_point, total)` takes two numbers of one type.** Swapped, it compiles and gives a run that plans 20,000 states at a crash point and stops after 64. The report shows it (few crash points reached, a bounded sample), but nothing stops it. Named setters would, at the price of a second way to build a budget. I lean to leaving `new`; its docs say which number comes first and what a run with the two swapped looks like.
7. **`Replayer::run` takes a check that returns `Result<(), String>`; `Outage::run` takes any error that prints.** The low-level one is mostly given closures that only look at a state and return `Ok(())`, and with a generic error each of those needs a type written out. I lean to leaving the two different.
8. **A sampled crash point holds at most 65,536 states.** A sample is a list in memory, so it has a limit of its own whatever `per_point` says. Whether that number is the right one is open; nobody has asked for more.
9. **A thread the workload leaves running.** It keeps reaching the same directory, and what it writes lands in the state being checked. The docs say to join them. Catching it would mean telling a stray thread from one the check started, and I do not see how without false alarms.
10. **Getters.** `Model` and `Budget` can be asked for everything they were given. `Kernel` answers for its mount point only, and `Fault`, `Replayer` and `Outage` for nothing. Nobody has needed to read a builder back. I lean to adding them only where a caller asks.
11. **The kernel backend checks some states twice.** Among the subsets of a run of cached writes are the ones that keep the first writes and no others, and each of those is also the state after the last of them. On the kernel backend a state is an image copy and a mount, so this is time. Skipping them changes the counts a run reports, and the numbers in the docs with them. I lean to doing it in a 1.x release with the numbers measured again.
12. **A read-only handle can sync, and a positioned write through an append handle lands at its offset.** Both are on the list of differences from `std::fs`. Windows refuses the first and Linux appends for the second. Matching either means the simulated disk behaving differently by host, which it does nowhere else. I lean to leaving them as documented differences.
13. **A work directory under a directory its group can write to is refused, also when the group is yours alone.** On a system that gives every user a group of their own and a umask of 002, a directory made with `mkdir` is group writable and nobody else is in the group. The kernel backend cannot tell that group from a shared one, so it refuses and names the directory. `chmod g-w` on it, or a work directory somewhere else, gets past it. I lean to leaving it strict.

## Not in 1.0

Said here so that nobody waits for them:

- **A real-file-system backend for macOS or Windows.** The kernel backend is Linux: it is built on device-mapper. On macOS and Windows the in-process backend and `dry_run` are what runs. A crate whose bug lives in its Windows or macOS write path, below `std::fs`, is not reached.
- **More than one crash during recovery.** One level is explored on both backends.
- **A device that fails one request in many, or one sector.** A fault on the kernel backend is the whole device from one moment on.
- **Thread interleavings.** Operations are recorded in the order the disk saw them.
- **Lengths between block boundaries.** A file can end inside a write at a block boundary, not in the middle of a block.

Each of these can arrive in 1.x as an addition. None needs a break.

## What the beta has to show

Before I would call it 1.0:

- outage in the test suites of at least two crates that are not toys, through one release cycle of each, without a change to the API on their account;
- the kernel backend on a kernel other than the one GitHub's runner ships, and on real hardware at least once;
- every open point above closed, one way or the other, and written into this page;
- no report of a false alarm left unexplained: a state outage called possible that the file system in question cannot produce under the rule that was chosen.
