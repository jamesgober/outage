<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>PLATFORM NOTES</sup></sub>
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

What runs where, what each platform needs, and what was tested on it.

- [At a glance](#at-a-glance)
- [Linux](#linux)
  - [What the kernel backend needs](#what-the-kernel-backend-needs)
  - [Containers and WSL](#containers-and-wsl)
- [macOS](#macos)
- [Windows](#windows)
- [The same test on every platform](#the-same-test-on-every-platform)
- [What CI runs](#what-ci-runs)

## At a glance

| | In-process backend | Kernel backend | `dry_run` |
|---|---|---|---|
| Linux | yes | yes: ext4 or XFS, with root and `dm-log-writes` | yes |
| macOS | yes | no | yes |
| Windows | yes | no | yes |

The in-process backend is the same code and the same model on all three. It needs no privilege, no FUSE and no kernel module, and it writes nothing to the real disk.

## Linux

### What the kernel backend needs

- **Root**, or `sudo` that runs these without a password: `modprobe`, `losetup`, `blockdev`, `dmsetup`, `mkfs.ext4` or `mkfs.xfs`, `mkdir`, `mount`, `chown`, `sync`, `umount`. The [security page](./SECURITY.md#the-kernel-backend) says what each run does with them.
- **The `dm-log-writes` module.** Not every kernel is built with it. On Ubuntu it is in the `linux-modules-extra` package for the running kernel.
- **The `dm-flakey` module**, only for a run with a `Fault`.
- **`e2fsprogs` or `xfsprogs`** for the file system asked for.
- **A work directory of your own**: owned by you and writable by nobody else. One that does not exist is made that way.
- **Room for the device**: two sparse image files of the device's size, and one sparse copy per state while it is checked.

A run that is missing a module stops with the command's own error and a line that says which module it needs.

XFS refuses to mount a device torn inside one of its 4,096-byte metadata blocks, which no drive with 4,096-byte sectors can do to it. `Kernel::block` is 4,096 by default for that reason; set it to 512 for ext4 on a drive with 512-byte sectors.

### Containers and WSL

The kernel backend needs to load a kernel module and create device-mapper devices. An unprivileged container cannot, and neither can most CI containers; a virtual machine can, which is what GitHub's hosted runners are. The WSL 2 kernel did not have `dm-log-writes` when I tried it.

Where the module is missing, `outage::dry_run` runs the same workload and check once in a real directory with no crash, so the test still compiles and its two halves are still shown to agree.

## macOS

In-process backend and `dry_run`. There is no backend that cuts power under APFS: nothing here says what APFS itself does at a crash. A store that passes under the in-process model on macOS has passed the model, as on any other platform.

`F_FULLFSYNC` is not modelled separately. On the simulated disk `sync_all` and `sync_data` both make a file's pending operations durable, which is the promise a store relies on; whether the real call keeps that promise on a given drive is outside any backend here.

## Windows

In-process backend and `dry_run`. There is no backend that cuts power under NTFS or ReFS.

- **Directories.** The standard library cannot open a directory as a file on Windows, so a store built on it has no way to sync one. On the simulated disk `File::open` on a directory works on every host, so a store that does sync directories on Unix can be tested from a Windows machine. A store that skips the directory sync on Windows should be run under `Model::ordered()` there: it is a different program on that platform.
- **Names.** The simulated disk has POSIX name rules on every host: names differ by case, a file that is open can be removed or replaced, and a rename over an existing file replaces it. Code that depends on Windows sharing rules is not tested by it.
- **Paths.** A path is on the simulated disk when it starts with the directory the workload was given. The `\\?\` form of such a path is taken as the same path. A path on another drive, a UNC path and a relative path go to the real file system.
- **`OpenOptionsExt`.** `access_mode`, `share_mode`, `custom_flags`, `attributes` and `security_qos_flags` are there so that code compiles unchanged. They apply to real files and are ignored on a simulated disk.

## The same test on every platform

A test written against the in-process backend runs unchanged on all three, and a failure found on one replays on the others: the states depend on the recorded operations, the model and the seed, not on the host.

What does change by host is the code under test, when it has `cfg(unix)` and `cfg(windows)` branches. Run the crash tests on each platform the store ships on, with the name rule that matches what the store does there.

A test written against the kernel backend compiles everywhere. Off Linux `Outage::run` returns `Error::Unsupported` for it, and `dry_run` is the way to run its workload and check.

## What CI runs

| Job | Where |
|---|---|
| Unit, integration and documentation tests | Linux, macOS and Windows, each on stable Rust and on 1.85 |
| The in-process tests under Miri | Linux |
| The kernel backend end to end, with torn writes, a second crash and a failing device | Linux, ext4 and XFS, on GitHub's Ubuntu runner |
| The wal-db case | Linux, macOS and Windows; its third finding on Linux and macOS |
| The store-io case with no power cut | Linux, macOS and Windows |
| The store-io case on the kernel backend | Linux, ext4 and XFS |
| The store-io case on a device that fails | Linux, ext4 and XFS |
| The log reader's fuzz target, two minutes | Linux |
| The planted-bug soak, one minute | Linux |

Other Unix systems are not tested. The in-process backend uses nothing but the standard library and should build there; the kernel backend is Linux only.
