<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>API REFERENCE</sup></sub>
</h1>
<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./README.md" title="Documentation"><b>DOCS</b></a>
        <span>&nbsp;│&nbsp;</span>
        <span>API</span>
    </sup>
</div>

<br>

Version 0.9.2, the beta. The names on this page were read again for 0.9 and are meant to stay: see [What is settled](#what-is-settled).

## Table of Contents

- [What is settled](#what-is-settled)
- [Running a crash test](#running-a-crash-test)
  - [`check`](#check)
  - [`dry_run`](#dry_run)
  - [`Outage`](#outage)
  - [`Acks`](#acks)
  - [`Budget`](#budget)
  - [`Model` and `Names`](#model-and-names)
- [Results](#results)
  - [`Report`](#report)
  - [`Error`](#error)
  - [`Failure`](#failure)
  - [`RecoveryCrash`](#recoverycrash)
  - [`Replay`](#replay)
  - [`Image`](#image)
- [`outage::fs`](#outagefs)
  - [`File`](#file)
  - [`OpenOptions`](#openoptions)
  - [`Metadata`, `FileType`, `ReadDir`, `DirEntry`](#metadata-filetype-readdir-direntry)
  - [Functions](#functions)
  - [What differs from `std::fs`](#what-differs-from-stdfs)
- [`outage::failpoint`](#outagefailpoint)
  - [`hit`](#hit)
  - [`scope` and `global_scope`](#scope-and-global_scope)
  - [`When` and `Action`](#when-and-action)
  - [Points the simulated disk reaches](#points-the-simulated-disk-reaches)
- [`outage::kernel`](#outagekernel)
  - [`Kernel` and `FileSystem`](#kernel-and-filesystem)
  - [`Fault`](#fault)
  - [`Log` and `Entry`](#log-and-entry)
  - [`Replayer`](#replayer)
- [`VERSION`](#version)

---

## What is settled

The API was first written against toy stores. For 0.3 it was read again next to two real uses, [cases/wal-db](../cases/wal-db/) on the in-process backend and [cases/store-io](../cases/store-io/) on the kernel backend, and next to the ten workloads of the [survey](./SURVEY.md). What came out of that is in the [changelog](../CHANGELOG.md). What follows is not expected to be renamed, removed or reshaped again before 1.0:

- `check`, `dry_run`, and `Outage` with its methods `model`, `budget`, `recovery`, `without_recovery_crashes`, `seed`, `replay`, `kernel` and `run`;
- the two closures: `workload(&Path, &mut Acks<A>)` and `check(&Path, &[A])`;
- `Acks`, `Budget` and `Replay`, by those names;
- `Report`, `Failure`, `RecoveryCrash`, `Image` and `Error`;
- `Model` and `Names`;
- `kernel::Kernel`, `kernel::FileSystem` and `kernel::Fault`;
- `kernel::Log`, `kernel::Entry` and `kernel::Replayer`, the pieces the kernel backend is built from, for a log recorded some other way;
- `outage::failpoint`: `hit`, `scope`, `global_scope`, `Scope`, `When` and `Action`;
- `outage::fs`, which follows `std::fs` and has no names of its own to settle.

The three names that were open:

- **`Acks`** stays. It is in the signature of every workload, so it is short; the text around it says "acknowledgement" in full. An attempt (a change that a crash may leave done or not done) goes through the same `push` as an acknowledgement. Both ports needed attempts, and in both only the check knew what an attempt allowed, so a second method would have added a name and no meaning.
- **`Budget`** stays, one type for both levels: `budget(..)` for the workload's crash states and `recovery(..)` for a second crash. On the kernel backend `recovery(..)` applies and `budget(..)` does not: the workload's states there are counted another way (`Kernel::subsets`, `Kernel::tears`).
- **`Replay`** stays, with its fields now behind methods like every other type here.

Settled does not mean closed. Methods can be added. `Report` can gain fields, and `Error`, `Names`, `FileSystem`, `When` and `Action` can gain variants: all of them are `#[non_exhaustive]`.

The last two lines of that list were open until 0.9. What settling them changed:

- **The kernel pieces.** `kernel::subsets`, the function that picks which cached writes a state keeps, is no longer public: `Kernel::subsets` and `Replayer::subsets` set its cap, and nothing outside the crate had a reason to call it. `Log::open` takes any path type, like every other function here. The `Replayer` gives the states of one crash; a second crash and a failing device need the devices `Kernel` sets up, and stay there.
- **Failpoints.** 0.9 gave them their first real job: failing a sync part-way through a workload, for the rule about what a failed sync leaves behind. Two things came out of that. Points are now quiet while the check runs: a scope armed around a run used to fire inside the check as well, on whichever crash state happened to reach the count. And the parts nothing used are gone: `Action::Panic` (a workload that panics is not a crash state here) and the `failpoint!` macro (it was `hit(name)?`).

---

## Running a crash test

### `check`

```rust
pub fn check<A, W, C, EW, EC>(workload: W, check: C) -> Result<Report, Error>
where
    W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EW: Display,
    EC: Display,
```

Runs `workload` once on a fresh simulated disk, then runs `check` on crash states of what it did, with the default rules (`Model::strict()`), the default `Budget` and seed 0.

- `workload` receives the directory to build the store in and the `Acks` to push to. Its error ends the run as `Error::Workload`.
- `check` receives the same directory as a crash left it, and the acknowledgements pushed before the crash. Returning `Err`, or panicking, fails that state. If it writes to the disk (a store's recovery usually does), those writes are cut too and the check runs again on what a second crash leaves: see [`Outage::recovery`](#outage).
- `A` is any type the test chooses for an acknowledgement.

```rust
use std::io::Write;
use outage::fs;

let report = outage::check(
    |dir, acks| {
        let mut file = fs::File::create(dir.join("value"))?;
        file.write_all(b"42")?;
        file.sync_all()?;
        fs::File::open(dir)?.sync_all()?;
        acks.push("value is 42");
        std::io::Result::Ok(())
    },
    |dir, _acked: &[&str]| match fs::read(dir.join("value")) {
        Ok(bytes) if bytes == b"42" => Ok(()),
        other => Err(format!("value is {other:?}")),
    },
)?;
assert!(report.exhaustive);
```

**Errors**: see [`Error`](#error).

### `dry_run`

```rust
pub fn dry_run<A, W, C, EW, EC>(dir: impl AsRef<Path>, workload: W, check: C) -> Result<usize, Error>
where
    W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EW: Display,
    EC: Display,
```

Runs `workload` once in the real directory `dir`, then `check` once on what it left. No crash, no simulated disk, nothing recorded. Returns how many acknowledgements were pushed.

It answers one question: do the workload and the check agree when nothing goes wrong? Use it where the crash states cannot be built: a test for the kernel backend on a machine without `dm-log-writes`, or on macOS or Windows. The same two closures go to `Outage::run` where they can.

- `dir` is created if it is missing, and is left as the workload and the check leave it.
- Code that does its file calls through `outage::fs` works here too: a path outside a simulated disk goes to the real file system.

```rust
let pushed = outage::dry_run("target/dry", workload, check)?;
```

**Errors**: `Error::Workload`, `Error::NoAcknowledgement`, `Error::CheckFailsWithoutCrash` (the check returned `Err` or panicked), and `Error::Io` when `dir` cannot be created. Never `Error::Failed`.

### `Outage`

A configured crash test. `Outage::new()` is the in-process backend with the defaults.

| Method | Effect |
|---|---|
| `new()` | In-process backend, `Model::strict()`, `Budget::default()`, crashes during recovery within `Budget::new(16, 20_000)` (`Budget::new(16, 2_000)` on the kernel backend), seed 0 |
| `model(Model)` | The crash rules of the in-process backend |
| `budget(Budget)` | How many states are checked |
| `recovery(Budget)` | How many states of a second crash, during recovery, are checked |
| `without_recovery_crashes()` | Run the check once per state and do not cut its writes |
| `seed(u64)` | The seed of the random states |
| `replay(Replay)` | Check only the one state a `Failure` named |
| `kernel(Kernel)` | Use the Linux kernel backend |
| `run(workload, check)` | Run; same closures and result as [`check`](#check) |

```rust
use outage::{Budget, Model, Outage};

let result = Outage::new()
    .model(Model::ordered().block(4096))
    .budget(Budget::new(128, 50_000))
    .seed(3)
    .run(workload, check);
```

With `kernel`, the file system decides what a crash keeps, and the backend has its own limits on `Kernel`. A `model`, a `budget` or a `replay` set next to `kernel` (to anything but the default) stops the run with `Error::Unsupported`, since a run that ignored it would look like it had not. `recovery`, `without_recovery_crashes` and `seed` apply to both backends.

**Threads.** The workload and the check must join the threads they start before they return. Every crash state is put at the directory the workload ran in, so a thread left running keeps reaching that path, and what it writes lands in whichever state is being checked. A handle from before the crash is cut off and fails every call; a path is not.

**Crashes during recovery.** When the check passes on a crash state, the operations it did there were recorded. outage cuts them like the workload's: after each of recovery's writes, length changes and name changes it builds the states a second crash could leave, and runs the check on each with the same acknowledgements. For `recovery(budget)`, `per_point` bounds the states at one crash point inside recovery and `total` bounds these checks over the run, spread evenly over the workload's crash states. One level: the recovery after the second crash is not cut again. A check that only reads has nothing to cut.

```rust
// Every state of the workload, and every second crash of each.
let result = Outage::new()
    .budget(Budget::exhaustive())
    .recovery(Budget::exhaustive())
    .run(workload, check);
```

On the kernel backend the same thing is done with a second log: each state that passes is mounted through a `log-writes` target of its own, what the check writes there once the mount has finished is logged, and those entries are cut like the workload's. The file system's journal replay at the mount is not cut. `per_point` bounds the subsets and tears at one entry and `total` the checks over the run. The details are in [CRASH-MODEL.md](./CRASH-MODEL.md#a-second-crash-on-the-kernel-backend).

A check that leaves something behind and later takes it for damage (a lock file it refuses to open twice, say) fails after a second crash. The report names the second crash, so it is easy to tell from a real loss. Make the check tolerate its own interrupted run, or call `without_recovery_crashes()`.

### `Acks`

What the workload has been told is durable, in order.

| Method | Effect |
|---|---|
| `push(ack)` | Records that the store acknowledged `ack` just now. Every crash state from here on is checked against it |
| `len()` | How many were pushed |
| `is_empty()` | Whether none was pushed |

Crash points before the first `push` are not checked. A run with no `push` at all is `Error::NoAcknowledgement`.

To let the check accept an operation that was in flight at the crash, push before it as well as after it:

```rust
acks.push(Ack::Replacing { to: 7 });
store.put(7)?;
acks.push(Ack::Replaced { to: 7 });
```

### `Budget`

| Item | Meaning |
|---|---|
| `Budget::default()` | 64 states per crash point, 20,000 checks per run |
| `Budget::new(per_point, total)` | Those two limits; zero is taken as one |
| `Budget::exhaustive()` | No limit: every state of the model at every crash point |
| `per_point()`, `total()` | The limits |

A crash point with no more than `per_point` states has all of them checked. One with more is sampled, `per_point` states and never more than 65,536. The number of states at a crash point is the product of the choices there and grows with every unsynced block, so `exhaustive()` is for small workloads.

### `Model` and `Names`

| Item | Meaning |
|---|---|
| `Model::strict()` | 512-byte blocks, `Names::Strict`. The default |
| `Model::ordered()` | 512-byte blocks, `Names::Ordered` |
| `Model::unordered()` | 512-byte blocks, `Names::Unordered` |
| `block(bytes)` | The unit that reaches the disk whole or not at all; `0` is taken as `1` |
| `stale(on)` | Whether lost bytes in a file that grew can read as what was there before, as well as zeroes. Off by default |
| `failed_sync_drops(on)` | Whether a failed sync drops the blocks it was to write, so that a later sync does not settle them. On by default |
| `block_size()`, `names()`, `stale_bytes()`, `drops_on_failed_sync()` | The settings |
| `Names::Strict` | A name change is durable when its directory is synced; a crash keeps a prefix of a directory's pending changes |
| `Names::Ordered` | Name changes are durable in order at any sync |
| `Names::Unordered` | As strict, and a crash keeps any of a directory's pending changes, in no order |

```rust
use outage::{Model, Outage};

// A store that empties a file and writes it again, on a file system that
// may show the old blocks.
let result = Outage::new()
    .model(Model::strict().stale(true))
    .run(workload, check);
```

The rules themselves are in [CRASH-MODEL.md](./CRASH-MODEL.md).

---

## Results

### `Report`

What a run that found no failure covered. Fields:

| Field | Meaning |
|---|---|
| `operations` | Recorded operations, acknowledgements included (kernel backend: log entries) |
| `acknowledgements` | Acknowledgements pushed |
| `crash_points` | Crash points walked |
| `crash_points_skipped` | Crash points no state was checked at because the total ran out. Zero unless the total is smaller than the number of crash points |
| `states_checked` | States the check ran on |
| `duplicates_skipped` | States skipped because the same disk was already checked against the same acknowledgements |
| `exhaustive` | Whether every state of the model at every crash point was checked |
| `seed` | The seed |
| `recovery_crash_points` | Crash points inside recovery after which a second crash was tried, over all states |
| `recovery_states_checked` | States of a second crash the check ran on |
| `recovery_exhaustive` | Whether every second crash of every workload state was checked. `false` when a budget cut either exploration, and when crashes during recovery are off |

`Display` prints them on one line; the recovery counts appear when there are any.

### `Error`

| Variant | Meaning | What to do |
|---|---|---|
| `Failed(Box<Failure>)` | A crash state fails the check | This is the finding; read the `Failure` |
| `Workload(String)` | The workload returned an error | Fix the workload; nothing was checked |
| `CheckFailsWithoutCrash(String)` | The check fails on the final disk with no crash | The workload and the check disagree; fix one of them |
| `NoAcknowledgement` | Nothing was pushed | Push an acknowledgement |
| `NoSuchState(Replay)` | `replay` named a state this run does not have | Use the seed, the workload, the model and the budgets of the run that failed |
| `Unsupported(&str)` | The backend is not available here | Use the in-process backend |
| `Io(io::Error)` | A step of the harness failed: a device command, a mount, an unreadable log, a directory that cannot be created | Read the message |

`Debug` prints the same text as `Display`, so `unwrap()` in a test shows the report.

### `Failure`

| Method | Returns |
|---|---|
| `message()` | What the check returned, or its panic message |
| `point()` | The crash point: the crash happens just after this recorded operation (from 0) |
| `operation()` | That operation, as the report prints it |
| `operations()` | How many operations the workload recorded in all (kernel backend: entries in its log) |
| `acknowledged()` | How many acknowledgements preceded the crash |
| `lost()` | One line per loss: a write lost or torn, a length not updated, a name change not made durable. With a second crash, what the first one took |
| `trace()` | The recorded operations up to the crash, one line each, with what became of each (the last forty of a long record) |
| `seed()` | The seed of the run |
| `rules()` | The rules the run was under, as the report prints them |
| `recovery_crash()` | The second crash, when the failure needs one: a [`RecoveryCrash`](#recoverycrash) |
| `replay()` | The state as first found, for `Outage::replay`; `None` on the kernel backend |
| `image()` | The failing disk (in-process backend); after a second crash, the disk that one left |
| `kept_at()` | Where the failing device image was kept (kernel backend); after a second crash, the image that one left |

`Display` prints the whole report, including the recorded operations up to the crash with what became of each. With a second crash it prints both crashes and recovery's operations as well.

### `RecoveryCrash`

The second crash of a failure that needs two. The first crash left a state the check accepted; a crash part-way through the recovery the check did on it left the state that fails.

| Method | Returns |
|---|---|
| `point()` | The second crash point: just after this operation of recovery (from 0). On the kernel backend, this entry of recovery's log |
| `operation()` | That operation, as the report prints it |
| `operations()` | How many operations recovery did on the first state when nothing cut it (kernel backend: entries logged) |
| `trace()` | Recovery's operations up to the second crash, one line each |
| `lost()` | One line per loss among recovery's own pending operations |

```rust
if let Err(outage::Error::Failed(failure)) = result {
    if let Some(second) = failure.recovery_crash() {
        eprintln!("recovery was cut after its operation {}", second.point());
    }
}
```

### `Replay`

One crash state of a run by number. A `Failure` gives one and prints it as the code that builds it.

| Item | Meaning |
|---|---|
| `Replay::new(point, state)` | State number `state` at crash point `point` of the workload |
| `during_recovery(point, state)` | The state a second crash leaves: recovery ran on the first state and was cut after its own operation `point`, in state number `state` there |
| `point()`, `state()` | The crash point and the state's number there |
| `recovery_crash()` | The second crash as `(point, state)`, if there is one |

`Display` prints the expression, for example `Replay::new(7, 0).during_recovery(1, 4)`.

`Outage::new().seed(s).replay(r).run(workload, check)` checks that state alone, given the same workload, the seed `s` the failure printed, and the model and budgets of the run that failed.

### `Image`

The files and directories of one crash state.

| Method | Returns |
|---|---|
| `entries()` | Every path with its bytes (`None` for a directory), in path order, `/` separated |
| `read(path)` | The bytes of one file, if the state has it |
| `write_to(dir)` | Writes the state into a real directory, to inspect it with other tools. Any path type |

---

## `outage::fs`

A stand-in for the part of `std::fs` that storage code uses. A path under a simulated disk is served by it and every change is recorded; any other path goes to the real `std::fs`.

### `File`

| Method | As `std::fs::File` |
|---|---|
| `open`, `create`, `create_new`, `options` | yes |
| `sync_all`, `sync_data` | yes; on a simulated disk a directory handle syncs that directory's names, and the two calls are the same |
| `set_len`, `metadata`, `try_clone` | yes |
| `set_modified` | yes on a real path; on a simulated disk it succeeds and nothing is recorded |
| `Read`, `Write`, `Seek` for `File` and `&File` | yes |
| `std::os::unix::fs::FileExt` (`read_at`, `write_at`, ...) | yes, on Unix |
| `std::os::windows::fs::FileExt` (`seek_read`, `seek_write`) | yes, on Windows |
| `From<std::fs::File>` | wraps a real file |

### `OpenOptions`

`new`, `read`, `write`, `append`, `truncate`, `create`, `create_new`, `open`, as in `std`, the combinations `std` refuses included (`append` with `truncate`, `truncate` or `create` without write access).

`std::os::unix::fs::OpenOptionsExt` (`mode`, `custom_flags`) and `std::os::windows::fs::OpenOptionsExt` (`access_mode`, `share_mode`, `custom_flags`, `attributes`, `security_qos_flags`) are implemented. On a real path they are passed on. A simulated disk keeps no permissions and has no flags, so there they are ignored: `O_APPEND` or `O_DIRECT` given as a custom flag does nothing.

### `Metadata`, `FileType`, `ReadDir`, `DirEntry`

This module's own types.

- `Metadata`: `len()`, `is_dir()`, `is_file()`, `is_symlink()`, `file_type()`, and `modified()`, `accessed()`, `created()`. A simulated disk keeps no times: the three answer `ErrorKind::Unsupported` there.
- `FileType`: `is_dir()`, `is_file()`, `is_symlink()`.
- `ReadDir`: an iterator of `io::Result<DirEntry>`; on a simulated disk in name order.
- `DirEntry`: `path()`, `file_name()`, `metadata()`, `file_type()`.

### Functions

`read_dir`, `metadata`, `symlink_metadata`, `exists`, `canonicalize`, `create_dir`, `create_dir_all`, `remove_file`, `remove_dir`, `remove_dir_all`, `rename`, `read`, `read_to_string`, `write`, `copy`, `hard_link`, `read_link`, each as in `std::fs` on a real path.

On a simulated disk there are no links: `symlink_metadata` is `metadata`, `canonicalize` resolves `.` and `..` and checks that the path exists, `read_link` answers `InvalidInput`, and `hard_link` answers `Unsupported`.

`rename` between a simulated disk and another file system is refused with `ErrorKind::CrossesDevices`.

### What differs from `std::fs`

- On a simulated disk a directory can be opened with `File::open` on every host, so that it can be synced.
- The simulated disk has POSIX name rules on every host.
- A simulated disk has no links and keeps no times, no permissions and no open flags.
- Permissions (`set_permissions`, `Metadata::permissions`), locks (`File::lock` and the rest) and `DirBuilder` are not here. A call to `std::fs` for them does not find a path on a simulated disk, because that path is not on the real file system. Build those calls out of the crash tests with the same cfg that swaps the module: a lock guards against a second process, and a crash test has none.
- A handle opened for reading can be synced on a simulated disk. Windows refuses that on a real file, so a store that does it there passes here.
- `write_at` and `seek_write` on a handle opened for appending write at the offset they are given. Linux appends.
- There is no way from a `File` to the `std::fs::File` or the descriptor under it (`AsFd`, `AsRawFd`, `AsHandle`): a file on a simulated disk has none.
- `Path::exists`, `Path::is_dir` and `Path::metadata` call `std::fs` directly; use `fs::exists` and `fs::metadata`.
- A handle from before a crash fails every later operation.

### Paths

A path is on a simulated disk when it starts with the directory the workload and the check were given. That directory is absolute, so a relative path is never on one and goes to the real file system, as does any path the store built some other way. On Windows the `\\?\` form of a path under that directory is taken as the same path.

A `..` is resolved by name, and one that would leave the simulated disk stays at its root. Names are compared as UTF-8; a name that is not valid UTF-8 is compared after a lossy conversion, so keep test names valid.

---

## `outage::failpoint`

Named points where a test makes the code under test fail. Independent of the simulated disk.

### `hit`

```rust
pub fn hit(name: &str) -> io::Result<()>
```

Reaches the point `name`. Returns `Ok(())` unless a test armed the point and its trigger matches this hit. With nothing armed anywhere in the process it is one atomic load.

Points fire in the workload and not in the check. While the check closure runs, on the thread that runs it, every point is quiet and no hit is counted, so a scope can be armed around `Outage::run` and mean the workload.

**Errors**: the armed `Action::Error` kind, with a message naming the point.

### `scope` and `global_scope`

| Function | Points fire on | Notes |
|---|---|---|
| `scope()` | the calling thread only | Tests running in parallel do not see each other's points |
| `global_scope()` | every thread of the process | Only one exists at a time; a second call waits for the first to be dropped, and panics on the thread that already holds it |

`Scope::arm(name, when, action)` arms a point; `Scope::hits(name)` is how many times it was reached since. Dropping the scope disarms its points.

A global scope reaches other tests that run at the same time. A test that arms one of the built-in `outage.fs.*` points globally belongs in a test binary of its own, or in one run with `--test-threads=1`. When a thread's own point and a global point have the same name, both count the hit and the thread's own decides what happens.

```rust
use outage::failpoint::{self, Action, When};

let mut scope = failpoint::scope();
scope.arm("publish.before_rename", When::Nth(2), Action::Error(std::io::ErrorKind::Other));
// ... run the code under test ...
assert!(scope.hits("publish.before_rename") >= 2);
```

### `When` and `Action`

| `When` | Fires on |
|---|---|
| `Always` | every hit |
| `Nth(n)` | hit `n` only (the first hit is 1) |
| `From(n)` | hit `n` and every later one |
| `First(n)` | the first `n` hits |

| `Action` | Effect |
|---|---|
| `Error(io::ErrorKind)` | `hit` returns that error |

Triggers count hits. There is no probability, so a run repeats exactly.

### Points the simulated disk reaches

Before applying or recording the operation: `outage.fs.create` (a new file or directory), `outage.fs.write`, `outage.fs.set_len`, `outage.fs.sync` (a file), `outage.fs.sync_dir`, `outage.fs.rename`, `outage.fs.remove`. An operation that fails this way did not happen and is not recorded, with one exception: a failed file sync is recorded as such, because what it leaves behind is a rule of the model (`Model::failed_sync_drops`).

---

## `outage::kernel`

The Linux backend, and a reader and replayer for `dm-log-writes` logs that build on every platform.

### `Kernel` and `FileSystem`

| Method | Meaning | Default |
|---|---|---|
| `Kernel::new(work, mount_point)` | Image files go in `work`; the file system is mounted at `mount_point` | |
| `file_system(FileSystem)` | `Ext4` or `Xfs` | `Ext4` |
| `size(bytes)` | The device's size | 512 MiB |
| `log_size(bytes)` | The log's size; it must hold every byte written to the device | 2 GiB |
| `subsets(cap)` | The most subsets per run of cached writes; `0` for prefix states only | 16 |
| `tears(per_write)` | Cut each write short at up to this many block boundaries inside it: the first, the middle, the last. `0` tears nothing | 3 |
| `block(bytes)` | The unit a tear respects. `512` (or `0`) tears inside a file system block | 4096 |
| `fault(Fault)` | The device fails part-way through the workload | none |
| `mount_point()` | Where the file system is mounted | |

Needs root (it runs `losetup`, `dmsetup`, `mkfs`, `mount`, `umount`, `sync`, `modprobe` directly as root or through `sudo -n`), the `dm-log-writes` module, `dm-flakey` for `Fault::writes`, and for XFS a device of at least 300 MiB.

The work directory has to be the calling user's own and closed to everyone else, because root attaches, formats and mounts files in it by name. outage makes it with mode 0700 when it is missing and refuses one that belongs to another user or that its group or others can write to, and one under a directory that belongs to a user other than root and the caller. One run at a time uses a work directory and a mount point. Runs in one process take turns by themselves, so the kernel tests of one test binary can run on the default test threads. Two processes need a work directory and a mount point each; a run that finds something mounted at the mount point stops with an error that says how to clear it. The mount point is to be a directory, or a free name, in a directory nobody else can write to; a link is refused. Both are used without a link on the way, so the path the workload and the check are given can differ from the one passed in when that one goes through a link. A failing run leaves the failing state's image in the work directory (`Failure::kept_at`): the device as the crash left it, not yet mounted by anything, so mount a copy to keep it that way. The other files there are scratch.

```rust
use outage::{Outage, kernel::{FileSystem, Kernel}};

let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage")
    .file_system(FileSystem::Xfs)
    .subsets(64);
let result = Outage::new().kernel(kernel).run(workload, check);
```

Off Linux, `run` returns `Error::Unsupported` and runs nothing. [`dry_run`](#dry_run) runs the same workload and check there with no crash.

### `Fault`

A device that stops working while the workload runs.

| Item | Meaning |
|---|---|
| `Fault::writes(pushes)` | Once the workload has pushed `pushes` acknowledgements, every write and flush fails; reads work |
| `Fault::everything(pushes)` | Once it has pushed `pushes`, every request fails |
| `.until(pushes)` | The device works again once this many have been pushed (taken as at least one more than the start) |

```rust
use outage::{Outage, kernel::{Fault, Kernel}};

// The device refuses every write from the fourth acknowledgement on.
let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").fault(Fault::writes(4));
let result = Outage::new().kernel(kernel).run(workload, check);
```

From the failure on, the workload may return an error and the run goes on: a store that stops is right. Only the states from the failure to the end are checked, each against what had been acknowledged by then. The report of a failure says that the device failed and when.

**Errors**: `Error::Io` when the workload ends before it has pushed `pushes` acknowledgements (the fault never happened, so nothing was tested); `Error::Workload` when the workload returns an error before the fault.

### `Log` and `Entry`

`Log::open(path)` (any path type) reads every entry header of a version 1 `dm-log-writes` log. `entries()` gives them in order; `sector_size()` the log's sector size; `apply(image, entry)` writes one entry to a device image (a discard as zeroes).

`Entry`: `offset()`, `len()`, `is_empty()`, `is_flush()`, `is_fua()`, `is_discard()`, `mark()`, `is_write()` (it carries bytes for the device: not a discard or a mark), and `is_cached_write()` (a write that is not FUA and not a flush, discard or mark: one the device may still have had in its cache).

**Errors**: `ErrorKind::InvalidData` for a file that is not such a log, or one whose entries run past its end.

### `Replayer`

Replays a log into crash states, with the mount step left to the caller.

| Method | Meaning |
|---|---|
| `Replayer::new(work, size)` | Images of `size` bytes built in `work` |
| `subsets(cap)`, `tears(per_write)`, `seed(seed)` | As on `Kernel` |
| `block(bytes)` | As on `Kernel`, except that the default (`0`) is the log's sector size: the replayer does not know what file system is on the device |
| `run(&log, &acks, check_image)` | Calls `check_image(image_path, acked)` for each state |

For each run of cached writes before a flush, the states that keep only some of them are every proper subset when those fit the cap; otherwise each write alone, all but each one, then seeded random subsets. A subset that keeps the first writes and no others is the device after one of those writes, which is a state already, so it is not checked twice.

The replayer gives the states of one crash. A second crash during recovery and a device that fails are `Kernel`'s: they need the devices it sets up.

Acknowledgement `n` is the mark `a<n>` in the log. An image that passes is removed; the failing one is kept and named by `Failure::kept_at`.

```rust
use outage::kernel::{Log, Replayer};

let log = Log::open("log.img")?;
let report = Replayer::new("work", 512 << 20)
    .subsets(64)
    .run(&log, &acks, |image, acked| mount_and_check(image, acked))?;
```

---

## `VERSION`

```rust
pub const VERSION: &str
```

The crate's version, from `Cargo.toml`.
