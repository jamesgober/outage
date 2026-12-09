<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>ARCHITECTURE</sup></sub>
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

How the crate is put together and what happens during one run. The rules a crash follows are in the [crash model](./CRASH-MODEL.md); this page is about the code.

- [The parts](#the-parts)
- [One run, in process](#one-run-in-process)
- [One run, on the kernel backend](#one-run-on-the-kernel-backend)
- [What is kept in memory](#what-is-kept-in-memory)
- [What decides the order of states](#what-decides-the-order-of-states)
- [Design choices](#design-choices)

## The parts

| Module | What it holds |
|---|---|
| `fs` | The front: types and functions with the signatures of `std::fs`. Each call looks its path up. A path under a mounted simulated disk goes to that disk; any other goes to `std::fs`. |
| `disk` | The simulated disk a workload or a check runs on: a tree of directories and files, the table of mounted disks, and the record of every operation in the order it happened. |
| `model` | What is durable and what is still pending part-way through a record, the independent choices a crash has there, and the disk each combination of choices leaves. |
| `explore` | Which of those combinations are checked at one crash point: all of them when they fit the budget, otherwise a fixed list and seeded random ones. |
| `run` | The driver: runs the workload, walks the record, builds and checks states, cuts recovery, reduces a failure, and builds the `Report` or the `Failure`. |
| `failpoint` | Named points that can be armed to return an error. The simulated disk reaches seven of its own; a store can add more. |
| `kernel` | The Linux backend: `device` sets up and tears down the devices, `log` reads a `dm-log-writes` log, `replay` plans and builds the states of that log. |

There are no dependencies and no `unsafe`. The kernel backend starts the system's own tools as child processes.

## One run, in process

1. **Mount.** A simulated disk is mounted at a fresh directory name under the system's temporary directory. Nothing is created there on the real file system; the name only has to be one no real file lives under.
2. **Record.** The workload runs once with that directory. Every `outage::fs` call that changes the disk is applied to the live tree and appended to the record, and so is every acknowledgement the workload pushes. The disk is unmounted, which cuts off every handle the workload kept.
3. **Check with no crash.** The check runs on the final disk with every acknowledgement. If it fails here the test is wrong, and the run stops with `Error::CheckFailsWithoutCrash`.
4. **Walk the record.** From the first acknowledgement on, each recorded operation is a crash point. The model is moved forward one operation at a time: a file sync or a directory sync makes pending operations durable, anything else becomes pending.
5. **Choices.** At a crash point the model lists its choices: one per touched block, one per file whose length is pending, one or more for the pending names, one per file for stale bytes when they are on. A state is one value for each choice.
6. **Plan.** When the number of states fits the budget for one crash point, all of them are checked, counted through by number without being stored. Otherwise a fixed list comes first and seeded random states fill the rest.
7. **Build and check.** A state is built as a tree that shares every unchanged piece of every file with the durable tree. Its 128-bit digest, together with the number of acknowledgements, says whether the same disk was checked before; a duplicate is skipped. Otherwise the tree is mounted at the directory the workload ran in and the check runs on it.
8. **Second crash.** When the check passed and wrote something, what it wrote was recorded. Steps 4 to 7 are applied to that record with the state as the durable disk, within the recovery budget.
9. **Failure.** The first state the check rejects is reduced: losses are restored in groups, the check is run again, and a loss stays in the report only if restoring it changes the outcome. The `Failure` carries the reduced state, the trace and the number that finds the state again.

## One run, on the kernel backend

1. **Devices.** Two sparse image files are made in the work directory and attached as loop devices. A `log-writes` target is created over them. When a fault is asked for, a `linear` target sits on top of it and is switched to `flakey` or `error` at the acknowledgement the fault names. The file system is made on the top device and mounted.
2. **Record.** The workload runs once in the mounted directory. Each acknowledgement puts a mark in the log, so the log says which entries came before which acknowledgement.
3. **Read the log.** The file system is unmounted, the devices are removed, and the log file is parsed.
4. **States.** A state is the device as some part of the log leaves it: after each entry, with only some of the writes that were still cached before a flush, and with a write torn at a block boundary. Each is built by copying the image and applying entries to the copy.
5. **Check.** The copy is attached, mounted (the file system replays its own journal), and the check runs on it.
6. **Second crash.** A state that passed is mounted again through a `log-writes` target of its own. What the check writes there after the mount has finished is logged, and that log is cut like the first.

Runs in one process take turns, because the devices are named for the process.

## What is kept in memory

- **The live disk and the durable disk.** File contents are held in 64 KiB pieces behind reference counts, each with its digest, and the pieces in groups of 64 with a digest for the group. A state that changes one block of a large file copies one piece and one group's list and shares the rest, and hashing it costs that piece and that group.
- **The record.** Every write's bytes are in the record once.
- **The states already checked.** One 128-bit digest and a count per state.
- **A sample.** When a crash point is sampled, the sampled states are a list, at most 65,536 of them.

The live disk, the durable disk and every state share the pieces they have in common, and the record holds each write's bytes once more. So a run needs about twice what the workload writes: a workload that wrote 256 MiB peaked at 521 MiB.

## What decides the order of states

Only the record, the model, the budgets and the seed. Each crash point draws its random states from the seed and its own index, and each second crash from the seed and the place it happened, so a state has a number that finds it again (`Replay`). Nothing depends on time, on addresses or on the order of a hash map.

Two things outside the crate can still change a record from run to run: a workload that orders its own operations by a hash map, and a thread the workload leaves running. The first gives a different but valid record; the second is a mistake in the test (see [Threads](./API.md#outage)).

## Design choices

- **A stand-in for `std::fs`, not an interposer.** The store swaps one import under a `cfg`. Nothing is patched at link time or load time, so the same test runs on Linux, macOS and Windows, and a store that does its I/O some other way is simply not seen. For those there is the kernel backend.
- **A model, stated, instead of one file system's behaviour.** The in-process rules are the ones POSIX allows and real file systems use, written down in one document. A pass means no explored state of that model breaks the check. It does not mean a particular kernel cannot do something else, which is what the kernel backend is for.
- **Bounded by default.** The number of states grows with every unsynced block. A run has a budget, says when it was a sample, and spreads a short budget over the whole workload instead of spending it at the start.
- **A failure has to be readable.** A failing state is reduced before it is shown, and the report lists what the crash took in the store's own terms: the write, the length, the name.
