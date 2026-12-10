<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>SECURITY</sup></sub>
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

outage is a test tool. It runs the code you give it, on your machine or your CI, and one of its two backends asks for root. This page says what it trusts, what it does with that root, and where the limits are.

- [Reporting](#reporting)
- [What is trusted](#what-is-trusted)
- [The in-process backend](#the-in-process-backend)
- [The kernel backend](#the-kernel-backend)
  - [What runs as root](#what-runs-as-root)
  - [The work directory](#the-work-directory)
  - [What a run leaves behind](#what-a-run-leaves-behind)
  - [The log reader](#the-log-reader)
- [What a report shows](#what-a-report-shows)
- [Not a dependency of a release build](#not-a-dependency-of-a-release-build)

## Reporting

Report a vulnerability privately through GitHub's security advisories for `jamesgober/outage`, or by email to me@jamesgober.com. Please include what you ran and on what system.

## What is trusted

The workload and the check are your own code, and outage runs them with the rights of the test process. Nothing here is a sandbox: a workload that deletes files outside the directory it was given deletes them.

The one input outage parses that it did not make itself is a `dm-log-writes` log file handed to `kernel::Log::open`. That reader is treated as facing a hostile file (see [the log reader](#the-log-reader)).

## The in-process backend

It needs no privilege and touches no real file. The simulated disk is mounted at a directory name under the system's temporary directory, and nothing is created there. A path that is not under that name goes to the real `std::fs` unchanged.

Resource use is bounded where a test could run away by accident:

- a simulated file is limited to 4 GiB, by `set_len` and by a write;
- a sampled crash point holds at most 65,536 states in memory;
- a run has a budget, 20,000 checks by default.

`Budget::exhaustive()` removes the budget on purpose. It counts through the states without storing them, so what it costs is time.

The code has no `unsafe` (`#![forbid(unsafe_code)]`) and no dependencies.

## The kernel backend

### What runs as root

These commands, directly when the process is root and through `sudo -n` when it is not, and nothing else:

`modprobe`, `losetup`, `blockdev`, `dmsetup`, `mkfs.ext4` or `mkfs.xfs`, `mkdir`, `mount`, `chown`, `sync`, `umount`.

Each is started with its arguments as separate strings. No shell is involved, so nothing in a path or a name is read as a command. Paths are made absolute first, so none can be read as an option, and a path that is not valid UTF-8 is refused. Device names are `outage-<pid>` with fixed suffixes; the marks put in the log are fixed strings and `a<n>` for acknowledgement `n`.

`sudo -n` never asks for a password: on a machine that does not allow these commands without one, the run stops with the command's error.

### The work directory

Root attaches, formats and mounts image files in the work directory by name. A directory that another user can write to would let that user put a link where an image is about to be made and have root act on the link's target. So:

- the work directory is made with mode 0700 when it is missing;
- one that exists has to be a directory (not a link to one), owned by the calling user, and not writable by its group or by others, or the run stops before any command;
- each image file is removed by name and made again with "create new", which does not follow a link.

Do not point the work directory at `/tmp` itself or at any directory shared with other users. A directory of your own inside it is fine: `/tmp` has the sticky bit, so nobody else can move it. Under a directory others can write to that has no sticky bit, the work directory is refused. So is one under a directory that belongs to a user other than root and you. Every directory above it is looked at, up to the root, and a link on the way is followed first, so the directories looked at are the real ones.

The mount point is checked too. Root makes it if it is missing, mounts on it and hands it to the calling user, so it has to be a directory, or a free name, where nobody else could have put a link: a link or a file is refused, and so is a name in a directory its group or others can write to. The directories above it are looked at as the work directory's are. Your own directory in `/tmp` is taken; a name that is not there yet is not. `/mnt/outage` is the usual choice. A run that finds something mounted there stops, with an error that says how to clear it.

Every file system the backend mounts is mounted `nosuid,nodev`. The images come from the run's own log, so this guards against nothing known; it costs nothing.

### What a run leaves behind

When a run ends, by passing, failing or an error, the file system is unmounted and the device-mapper and loop devices are removed. The cleanup tries every step even when an earlier one fails, falls back to a lazy unmount and a deferred removal for a device that is still busy, and reports the first error.

A process that is killed cannot clean up. What it leaves is a mount at the mount point, device-mapper devices named `outage-<pid>...` (`dmsetup ls`) and two loop devices (`losetup -a`). The next run at the same mount point refuses to start and says so.

A failing run keeps the failing state's image in the work directory and names it in `Failure::kept_at`. That image is a copy of the device the store wrote to, so it holds whatever the workload stored. It is the only image that stays; the base it was built from is removed. The other files there are scratch and are written over by the next run.

A state that cannot be unmounted stops the run with an error that says where it is still mounted. Nothing is written to the mounted file after that, and no image is kept.

### The log reader

`kernel::Log::open` checks the magic number and the version, takes a sector size only if it is a power of two between 512 bytes and 1 MiB, bounds the number of entries and each entry's data by the length of the file, and uses checked arithmetic for every offset. `Log::apply` and the replay refuse an entry that reaches past the end of the device image, so a damaged log cannot make an image grow.

The reader and the replay over it are a fuzz target (`fuzz/fuzz_targets/log.rs`): any bytes may be refused, none may panic, and no state's image may differ in size from the device.

## What a report shows

A `Failure` prints file names, offsets, lengths and the check's own message. It does not print file contents. `Failure::image()` gives the failing disk to code that asks for it, and `Image::write_to` writes it to a directory you name.

## Not a dependency of a release build

The crate under test depends on outage behind `cfg(outage)`, a flag only the crash tests set (or under `[dev-dependencies]`, when it only uses the kernel backend). Without the flag the crate compiles the `std::fs` calls it always did and outage is not in its dependency graph, so a release build does not contain it.
