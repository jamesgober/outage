<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>CRASH MODEL</sup></sub>
</h1>
<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./README.md" title="Documentation"><b>DOCS</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./API.md" title="API Reference"><b>API</b></a>
    </sup>
</div>

<br>

A pass from outage means: no explored state of the model breaks the rule "what was acknowledged before the crash is still there and intact". This page is the model. Read it before trusting a pass or a failure.

- [What is checked](#what-is-checked)
- [In-process backend](#in-process-backend)
  - [Recorded operations](#recorded-operations)
  - [Crash points](#crash-points)
  - [Blocks](#blocks)
  - [Length](#length)
  - [Stale bytes](#stale-bytes)
  - [File sync](#file-sync)
  - [A sync that fails](#a-sync-that-fails)
  - [Names, strict rule](#names-strict-rule)
  - [Names, ordered rule](#names-ordered-rule)
  - [Names, unordered rule](#names-unordered-rule)
  - [Which states are explored](#which-states-are-explored)
  - [A second crash, during recovery](#a-second-crash-during-recovery)
  - [What a failure report is](#what-a-failure-report-is)
  - [What the in-process backend cannot model](#what-the-in-process-backend-cannot-model)
- [Kernel backend](#kernel-backend)
  - [What the log holds](#what-the-log-holds)
  - [States](#states)
  - [The block a tear respects](#the-block-a-tear-respects)
  - [A second crash on the kernel backend](#a-second-crash-on-the-kernel-backend)
  - [A device that fails](#a-device-that-fails)
  - [What the kernel backend does not cover](#what-the-kernel-backend-does-not-cover)
- [By platform](#by-platform)
- [No backend covers](#no-backend-covers)

## What is checked

The workload pushes an acknowledgement each time the store reports something durable. The check is run on a crash state with the acknowledgements pushed before the crash, and decides whether they hold. outage decides nothing about the store's format; it only produces states and counts what was acknowledged.

Two consequences:

- Crash points before the first acknowledgement are not checked. Push one as soon as the store exists.
- Before any crash state, the check is run on the final disk with every acknowledgement. If that fails, the run stops: the workload and the check disagree, and no crash state would mean anything.

The check usually reopens the store, and reopening is the store's recovery. If recovery writes to the disk, those writes are treated as a second workload and cut as well, on both backends: see [A second crash, during recovery](#a-second-crash-during-recovery) and [A second crash on the kernel backend](#a-second-crash-on-the-kernel-backend). So the check can run twice on what is almost the same disk, and it must not take what its own interrupted run left behind for damage.

A check can be more than "these records exist". Push a value before an operation as well as after it ("about to replace X by Y", "replaced") and the check can accept either outcome while the operation is in flight and exactly one afterwards.

## In-process backend

The disk is simulated in memory. It behaves the same on Linux, macOS and Windows, with POSIX name semantics on every host: renaming over an open file and removing an open file succeed.

It has a **live** state, which the running code reads back, and a **durable** state, which is certainly on the media. Every recorded operation is applied to the live state at once and stays **pending** until a sync covers it.

### Recorded operations

`write(file, offset, bytes)`, `set_len(file, length)` (opening with `truncate` is a `set_len` to 0), `create`, `mkdir`, `unlink`, `rmdir`, `rename` (replacing a file at the destination), `sync` of a file, `sync` of a directory, and each acknowledgement.

Reads are not recorded. A zero-length write and a `set_len` to the current length record nothing.

### Crash points

A crash point is a position in the recorded sequence: everything before it happened, nothing after it did. Every position from the first acknowledgement on is a crash point. A crash in the middle of one write is covered by the block rule: the write is pending at the crash point after it, and any part of it may be missing.

### Blocks

A file is a sequence of blocks of `block` bytes (512 by default, `Model::block`), aligned to file offsets. At a crash, each block independently holds what it held after some number of the pending operations that touch it: none of them, all of them, or any prefix in between.

This is what a page cache or a drive's write cache can produce: a block is written back as it stood at some moment. Without separate cases it gives:

- **a lost write**: none of its blocks advance;
- **a torn write**: some of its blocks advance and others do not, in any combination, not only "the first n";
- **reordering**: a later write's blocks reach the media and an earlier write's do not, when they are different blocks.

It excludes one thing on purpose: a later write to a block surviving without an earlier write to the same block. A model that keeps "any subset of unsynced writes" produces that state. No cache does, because a cache holds one version of a block, the newest.

A block is the unit that is written whole or not at all. Real devices have 512-byte or 4096-byte sectors; set the size the store assumes. With `block(1)` every byte is its own block and a write can tear anywhere, which no sector-atomic device does but which makes no assumption at all.

### Length

A file's length is what it was after some prefix of its pending operations, chosen independently of its blocks. So a file can have its new length and none of the new bytes (they read as zero), or all of the new bytes and its old length (they are cut off).

A write that grows the file adds lengths of its own. A file system moves a growing file's length on as the blocks of the write reach the device, so a crash can leave the file ending inside one write: longer than it was before, shorter than the write made it. The model takes the block boundaries inside the write for these lengths: after its first block, after half of its blocks, and before its last. A write within one block adds none. A store that appends several records in one write and takes the length for a whole number of records meets a file that ends in the middle of one.

These lengths are chosen independently of the blocks, like the others: the file can end inside the write with the blocks before that point on the disk, or without them.

Bytes inside the chosen length that no surviving write covers read as zero, unless the model is told otherwise:

### Stale bytes

`Model::stale(true)`. Off by default.

A file system that records a file's new length before the data is on the device can come back from a power cut with the length and whatever the device held at that place before. With this option on, each file with pending writes has one more choice at a crash: where a write was lost and the file's own bytes do not reach, the block reads as zeroes, or it reads as what was there before. Both are checked.

"What was there before" is, in this order:

- the bytes the file itself held at that offset before it was cut shorter, whether the cut is still pending or was synced long ago;
- past anything the file ever held, bytes that belong to nobody: fixed noise, never zero, the same for the same file and offset every time.

The first is the case that matters. A store that empties a file and writes it again can find its old records back in place, whole, with good checksums. Nothing but a mark of which round a record belongs to tells them from new ones.

Three things are left as they are. A lost overwrite of bytes the file still has leaves the old bytes, as always. A length set with no write is a hole and reads as zeroes. And a file never shows the bytes of another file: the noise stands for those.

### File sync

`sync_all` and `sync_data` on a file make every pending operation of that file durable: its blocks and its length. They say nothing about any other file, and under the strict rule nothing about the file's own name.

The two calls are not distinguished. They differ in real systems by timestamps and permissions, which the simulated disk does not have.

### A sync that fails

A file sync fails here when a test arms the failpoint `outage.fs.sync`. What happens to the writes it was meant to make durable is a rule of the model, `Model::failed_sync_drops`, on by default.

**On (the default).** The blocks the file had pending are from then on blocks nobody is going to write. Each of them reached the disk or did not, as at any crash. A later sync that succeeds does not settle them: it has nothing to write. So a store that syncs again after a failure, gets `Ok`, and acknowledges, has acknowledged bytes that may not be there, and outage finds that state.

A dropped block is settled the ordinary way if the program writes to it again and syncs: the block then goes to the disk whole, with what was dropped in it. The file's length is settled by the next sync that has something to write.

This is what Linux does with a failed writeback: the pages are marked clean. The kernel backend showed it on a real device in CI, on ext4 and on XFS, kernel 7.0: with the device failing, `fsync` returned an error; with the device back, the same `fsync` returned `Ok` and the block still held the old value.

**Off.** The writes stay pending and the next successful sync makes them durable, as on a system that keeps the pages dirty.

Once a failed sync has dropped blocks, a dropped block is on the disk as it stood at the failure, or it is not; the states in which it had only some of the earlier writes are checked at the crash points before the failure and not after it. Where what was dropped cut the file shorter and the file has grown again since, such a block holds one of three things: the bytes from before the cut, the zeroes the cut left, or what was written since.

A failed directory sync changes nothing: its name changes stay pending.

### Names, strict rule

The default, `Names::Strict`.

A create, unlink, rename, mkdir or rmdir is pending until the directory that holds the name is synced, by opening the directory and calling `sync_all`. For a rename between two directories that is the destination directory.

At a crash each directory keeps a prefix, in order, of its own pending name changes, independently of every other directory and of all file data.

A rename is one change. The crash state has the old arrangement or the new one, never both names for the file and never neither. A rename over an existing file leaves the old file or the new file under the name.

The names of one file are durable in order. When a name change is durable, every earlier pending change of the same file or directory is durable with it: a file created in `tmp`, renamed into `data`, with `data` synced, is in `data` and not in `tmp`, though `tmp` was never synced. A file system that writes where a file is now has written that the file exists and that it left where it was. Without that the create in `tmp` would outlive the rename that moved it, and the file would come back under its old name when `tmp` was synced. The same holds under the unordered rule.

One case follows from the rule and is easy to miss. A file is renamed out of a name into another directory, the name is given to a new file, and the first directory is synced before the second. The new file then holds the name durably while the old one has arrived nowhere, and a crash loses the old file. Sync the directory a file moved into before its old name is used again.

A file that a rename replaced leaves the name for good when the directory is synced, also when the file that replaced it has since moved to another directory. Until then the name holds the old file or nothing.

A directory that is removed was empty, and the model holds to that. When its removal is durable, what happened inside it is durable too: a file that was moved into it and removed there is gone, though the directory itself was never synced and no longer can be. A file that was moved through it into another directory is decided by that other directory, as any rename is. Until that directory is synced the file is under the name it had before it entered the removed one. A file that was durably in the directory left it before the removal, so the rename that took it out is durable with the removal, and a crash that keeps the removal keeps that rename. A directory that was in it was removed first, and that removal is kept the same way. The same holds for a directory that a rename replaced with an empty one. A file is never lost with the directory, and a sync through a handle opened before the removal changes none of this.

A directory is never inside itself. When a directory moves out of its parent and the parent is then moved into it, a crash that keeps the second rename keeps the first. A sync works the same way from the other side: when the renames become durable out of order, because the directories were synced from the bottom up, the sync that would close the ring makes durable the move that opens it.

A change that is kept for one of these reasons is kept with everything its own directory changed before it. A directory's changes reach the disk in order, and an earlier one applied later would undo it.

A file whose name did not survive does not exist in the crash state, whatever was synced through its handle. A directory whose own name did not survive takes everything in it along: a new directory is to be made durable in its parent before files are moved into it.

This is what POSIX promises and no more. Many file systems do more, so a failure under this rule may not reproduce on a given machine. It is still code that relies on something no standard promises, and syncing the directory fixes it. The kernel backend shows what one real file system does with the same workload; `tests/kernel.rs` has a case that prints exactly that for a file whose directory is never synced.

Not explored under this rule: a state where a rename between directories is decided by a sync of the source directory alone.

### Names, ordered rule

`Names::Ordered`.

All pending name changes, in every directory, form one sequence. A sync of any file or directory makes every earlier name change durable. A crash keeps a prefix of the rest.

This is how a file system behaves that journals its metadata in order and commits the journal on every sync. Use it for code that has no way to sync a directory. On Windows the standard library refuses to open a directory as a file, so code built on it cannot.

outage does not claim that NTFS, APFS or any other file system follows exactly this rule.

### Names, unordered rule

`Names::Unordered`, `Model::unordered()`.

A name change is durable when its directory is synced, as under the strict rule. What differs is the crash: a directory keeps any of its pending name changes, not a prefix. A later change can be there without an earlier one.

This is a file system that writes its directories in no order, as one without a journal may; ext2 and FAT promise none. A store that creates a new file, removes the old one and then syncs the directory once passes under the other two rules and loses both files under this one. The fix is the same as ever: sync the directory after the change that must not be lost, before the change that depends on it.

Each pending name change is a choice of its own here, so the states at a crash point double with every one. The budget bounds them as it bounds blocks.

### Which states are explored

At a crash point the choices are independent: one per touched block (how many of its pending operations it keeps), one per file whose length is pending, one per directory with pending name changes (strict), one for all name changes (ordered) or one per name change (unordered), and with stale bytes on, one per file with pending writes. The number of states is the product of the choices.

- If the product fits `Budget::per_point` (64 by default), every state at that crash point is checked. They are counted through, not listed, so `Budget::exhaustive()` costs time and not memory.
- A crash point with more states than `per_point` is sampled: `per_point` states, and never more than 65,536, because a sample is held in memory. That limit is also what `Budget::exhaustive()` gets at a crash point with more states than a `usize` counts, and the report then says the run was not exhaustive.
- Otherwise a fixed list is checked first: nothing kept; everything kept; data without names; names without data; names and lengths without bytes (and the same with stale bytes, when they are on); then, for each pending operation from the newest back, that operation alone lost, that operation alone kept, and for a write over several blocks its first, middle and last block boundary as a tear (where the write grew the file, also with the file ending at the tear), head kept and tail kept. Seeded random states fill the rest of the budget.
- `Budget::total` (20,000 by default) bounds the checks of a whole run. When it does not cover every planned state, it is handed out over the crash points by the number of states each has, so the last crash points are checked as the first are. A sampled crash point is checked from the top of the list above. One whose states were all planned, and whose share does not reach them all, gets nothing kept and everything kept first and the rest in an order the seed picks. While there is at least one check for every crash point ahead, every crash point gets one. When there is not, the seed picks the crash points that get one, and `Report::crash_points_skipped` counts the rest.
- Two states with the same files, bytes and names, checked against the same acknowledgements, are checked once.

`Budget::exhaustive()` lifts both bounds. `Report::exhaustive` is `true` only when every state at every crash point was checked.

Everything depends on the recorded sequence and the seed alone.

### A second crash, during recovery

A store that repairs itself when it is opened writes during recovery: it cuts a torn tail off, rebuilds an index, folds a journal into a data file. Those writes can be interrupted by a second power cut, and the store has to come back from that too.

When the check passes on a crash state of the workload, the operations it did on that state were recorded like the workload's. outage then starts from that crash state as the durable disk, takes the check's operations as pending in the order they happened, and applies the same rules as above: blocks, length, file sync, names. Each state this gives is a disk a second crash could leave. The check runs on it with the same acknowledgements as before, because nothing new was acknowledged in between.

- **Crash points.** After each of recovery's writes, length changes and name changes. A crash just after a sync leaves nothing that a crash at the point before it could not, so syncs are not crash points of their own.
- **A check that only reads** records nothing, has no second crash, and costs nothing more.
- **Budget.** `Outage::recovery(Budget)`: `per_point` bounds the states at one crash point inside recovery, `total` bounds these checks over the whole run. The default is 16 and 20,000. The total is spread evenly over the workload's crash states, so it is not spent on the first ones: each state gets an equal share of what is left, and when the share does not cover all of its second crashes, a seeded shuffle picks which are checked.
- **Duplicates.** A second-crash state with the same files, bytes and names as a state already checked against the same acknowledgements is not checked again. A second crash that takes everything recovery did is the first state itself.
- **One level.** The recovery that runs after the second crash is not cut again.
- **Off switch.** `Outage::without_recovery_crashes()` runs the check once per state, as version 0.1 did.

`Report::recovery_states_checked` and `Report::recovery_crash_points` count this work. `Report::recovery_exhaustive` is `true` only when every state of the workload had every one of its second crashes checked.

A failure found this way says so. It reports the first crash (which passed), the point inside recovery where the second crash came, what the second crash took of recovery's pending operations, and both sequences of operations. The second crash is reduced the same way as a first one. The first crash is reduced as far as recovery still does the same operations and the same second crash still fails.

What this does not cover: recovery that is correct for one second crash and wrong for two. The kernel backend cuts recovery too, in its own way: see [A second crash on the kernel backend](#a-second-crash-on-the-kernel-backend).

### What a failure report is

Crash points are walked in order, so the reported one is the earliest at which an explored state fails. The failing state is then reduced: what the crash took is restored piece by piece, first a file at a time and then one choice at a time, and a restoration is kept if the check still fails. The report lists the losses that are left.

That is the shortest prefix of the recorded operations and a set of losses at its end, none of which can be dropped on its own. The reduction runs the check at most 512 times; a failure that needs more keeps the losses it had not got to. It is not the smallest possible workload: outage cannot take operations out of the middle of what the store did.

`Failure::replay` names the state as it was first found. `Outage::replay` with the same seed, model and budgets runs that one state again. For a failure with a second crash it names both: `Replay::new(point, state).during_recovery(point, state)`.

### What the in-process backend cannot model

- I/O that does not go through `outage::fs`: memory-mapped files, io_uring, IOCP, direct I/O through raw descriptors or handles, and writes by another process.
- `Path::exists`, `Path::is_dir`, `Path::metadata` and the like, which call `std::fs` directly.
- Async file APIs.
- A tear inside a block.
- The bytes of another file showing in a grown one. With stale bytes on, what shows is the file's own old bytes or noise.
- Hard links, symbolic links, permissions, timestamps, file locks.
- Windows sharing rules.
- A crash during the recovery that follows a second crash. One level of crash during recovery is explored, not two.
- Thread interleavings. Operations are recorded in the order the disk saw them. A workload that writes from several threads may record a different order on another run; the states of one recorded order are repeatable.

## Kernel backend

Linux only. The workload runs on a real ext4 or XFS file system mounted on a `log-writes` device-mapper target over two loop devices. Nothing in the code under test is replaced.

### What the log holds

The `log-writes` target records, in order:

- a FUA write when it completes;
- any other write at the next flush (until then a power cut could lose it);
- every flush;
- each acknowledgement, as a mark, at once.

So the log up to a mark holds only what a power cut at that moment would keep.

What the backend sets up itself is flushed to the device before the workload starts: the file system, its mount, and the directory handed to the workload with the caller as its owner. Every state has it, also one from before the workload made anything durable.

### States

From the first acknowledgement's mark on:

- **After every entry.** The device with the log applied up to and including that entry: every write, flush, FUA write and mark.
- **Subsets of cached writes.** Writes that are not FUA are logged as a run just before the flush that makes them durable. A crash before that flush can keep any of them. For each run, the device with only some of its writes applied, in log order: every proper subset when they fit `Kernel::subsets`, otherwise each write alone, all but each one, then seeded random subsets up to the cap. A subset that keeps the first writes and no others is the device after one of those writes, which the line above has, so it is not checked a second time.
- **Tears.** A write longer than one block cut short at a block boundary, with everything before it on the device and nothing after it: at the first, the middle and the last boundary inside the write (`Kernel::tears`, default 3; `0` tears nothing). FUA writes are torn like cached ones. A boundary is a multiple of `Kernel::block` on the device.

Each state is a copy of the device image, mounted with `mount -o loop`. The file system replays its journal as it would after a power cut, and the check runs on the mount.

The reader and the replay do not need the device: `Log::open` and `Replayer::run` work on a log file from anywhere, on any platform, with a mount step of the caller's own.

### The block a tear respects

`Kernel::block` is 4096 by default, the block size of both file systems as outage makes them. A write of one block is then never torn, and a longer one is cut between blocks.

`block(512)` cuts inside a block, at the sector size of the loop device. That is the test for a store which says it survives a torn sector. It also tears the file system's own blocks, and a file system is built on the assumption that one of its blocks reaches the device whole. A state the file system refuses to mount is reported as a failure like any other, with "the file system does not mount" as the message; whether that is a fault of the store is for the reader to say, and usually it is not.

### A second crash on the kernel backend

When a state passes, it is mounted once more through a `log-writes` target of its own, and the check runs there. The mount finishes first: the file system replays its journal, that is flushed, and it is in every state that follows. What reaches the device from then on is logged: whatever the store writes when it opens (a tail cut off, an index rebuilt, a journal folded in), and anything the file system writes on its own once it is mounted. Those entries are then cut the same three ways, after each entry, with subsets of each cached run, and torn, on top of the first state. The check runs on each result with the same acknowledgements.

- **A check that only reads** writes nothing itself, and the mount is `noatime` so that reading does not write either. What is left is what the file system writes on its own after it has mounted a crashed device. In CI, XFS logged nothing there and a read-only check had no second crash; ext4 logged about four entries per state, so on ext4 even a read-only check has second-crash states, and they test the file system more than the store.
- **Budget.** `Outage::recovery(Budget)`, as on the in-process backend: `per_point` bounds the subsets and the tears at one entry of recovery, `total` bounds these checks over the run, spread evenly over the workload's states. The default here is 16 and 2,000, since every state is a device image and a mount. A state whose share is nothing is checked the plain way.
- **One level.** The recovery after the second crash is not cut again.
- **Not the journal replay.** A power cut while the file system replays its own journal is not built: the replay is whole in every second-crash state.
- **Off switch.** `Outage::without_recovery_crashes()`.

A failure found this way reports both crashes, with the entries of both logs, and keeps the image the second crash left.

### A device that fails

`Kernel::fault` makes the device fail part-way through the workload instead of losing power:

- `Fault::writes(n)`: from the moment the workload pushes its acknowledgement number `n`, every write and every flush fails and reads still work (`dm-flakey`);
- `Fault::everything(n)`: every request fails (`dm-error`);
- `.until(m)`: the device works again when acknowledgement `m` is pushed.

The failing device sits above the logged one, so a write it refuses never reaches the log. From the failure on, the workload may return an error: a store that stops is doing the right thing. The states checked are those from the failure to the end of the log, and the check asks the usual question of each: is everything that was acknowledged there? A store that reports success after its sync failed has acknowledged something the device never took, and that is what is caught.

A fault set to begin after more acknowledgements than the workload pushes is an error, not a pass.

What the kernel does between the failing write and the error the program sees is the kernel's: outage reports what happened on the kernel it ran on. Linux marks the pages of a failed writeback clean, so a sync tried again after the device is back can succeed with nothing written. One of the tests here does exactly that with `.until`: on ext4 and on XFS, on the kernel CI ran (7.0), `fsync` returned an error with the device failing, the same `fsync` returned `Ok` with the device back, and the block still held the old value. That is one kernel. The test reports what it sees and does not fail either way.

### What the kernel backend does not cover

- File systems other than the one the test ran on.
- How a physical device differs from a loop device.
- A tear inside a block, unless `block` is set below the file system's block size.
- A single bad sector, a read that fails while writes work, or an error on one request in a thousand: a fault here is the whole device, from one moment on.
- More than one crash during recovery.
- macOS and Windows. There is no real-file-system backend for APFS or NTFS; `dry_run` runs the same workload and check there with no crash.

## By platform

| | In-process backend | Kernel backend |
|---|---|---|
| Linux | yes, the abstract model above | yes: ext4 or XFS, needs root and the `dm-log-writes` module |
| macOS | yes, the abstract model above | no; `dry_run` only |
| Windows | yes, the abstract model above | no; `dry_run` only |

The in-process model is the same everywhere. What differs by platform is the code under test: a store that syncs directories on Unix and skips it on Windows is a different program on each, and should be run under the strict rule on one and the ordered rule on the other.

## No backend covers

- **A drive that lies about a flush.** A device that acknowledges a flush and then loses the data is found only by cutting real power to real hardware, many times.
- **Bit rot, misdirected writes, latent sector errors.**
- **What happens after the store has recovered.** The check sees the store as recovery left it, and as a second crash during recovery left it. Nothing runs the store further from there.
