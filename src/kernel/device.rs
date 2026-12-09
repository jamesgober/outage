//! The privileged steps of the kernel backend: loop devices, the
//! device-mapper targets, the file system and its mounts.
//!
//! The commands are the ones store-io's "Crash replay (dm-log-writes)" and
//! "Fail-stop under device errors" CI jobs run in shell.

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use super::{
    Fails, FileSystem, Kernel,
    replay::{CHECK, CHECKED, FAULT, copy_image},
};

/// Runs a command that needs root: directly as root, through `sudo`
/// otherwise. Its standard output, trimmed.
fn root(program: &str, args: &[&str]) -> io::Result<String> {
    let direct = Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0");
    let mut command = if direct {
        Command::new(program)
    } else {
        let mut sudo = Command::new("sudo");
        let _ = sudo.arg("-n").arg(program);
        sudo
    };
    let out = command
        .args(args)
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("outage: could not run `{program}`: {e}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(io::Error::other(format!(
            "outage: `{program} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

fn text(path: &Path) -> io::Result<&str> {
    path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "outage: the path is not valid UTF-8",
        )
    })
}

/// Inserts a mark into the log of the `log-writes` device `device`.
pub(crate) fn mark(device: &str, label: &str) -> io::Result<()> {
    root("dmsetup", &["message", device, "0", "mark", label]).map(|_| ())
}

/// Replaces the table of the device `top`, without flushing what is in
/// flight and without freezing the file system on it: the change is as
/// abrupt as device-mapper allows.
fn switch(top: &str, table: &str) -> io::Result<()> {
    let _ = root("dmsetup", &["suspend", "--noflush", "--nolockfs", top])?;
    let loaded = root("dmsetup", &["load", top, "--table", table]);
    let resumed = root("dmsetup", &["resume", top]);
    loaded.and(resumed).map(|_| ())
}

/// Makes the device `top` fail from now on, and says so in the log of the
/// device `lower` under it.
pub(crate) fn fail(top: &str, lower: &str, sectors: &str, fails: Fails) -> io::Result<()> {
    let table = match fails {
        // dm-flakey that is never up: every write and flush fails, reads
        // pass through.
        Fails::Writes => format!("0 {sectors} flakey /dev/mapper/{lower} 0 0 1 1 error_writes"),
        Fails::Everything => format!("0 {sectors} error"),
    };
    switch(top, &table)?;
    mark(lower, FAULT)
}

/// Makes the device `top` work again.
pub(crate) fn heal(top: &str, lower: &str, sectors: &str) -> io::Result<()> {
    switch(top, &format!("0 {sectors} linear /dev/mapper/{lower} 0"))?;
    mark(lower, "outage-heal")
}

/// Mounts a device image as after a power cut: the file system replays its
/// journal.
pub(crate) fn mount_image(image: &Path, at: &Path, fs: FileSystem) -> io::Result<()> {
    // XFS refuses a second file system with a UUID it has seen mounted.
    let options = match fs {
        FileSystem::Xfs => "loop,nouuid",
        FileSystem::Ext4 => "loop",
    };
    root("mount", &["-o", options, text(image)?, text(at)?]).map(|_| ())
}

/// Unmounts, retrying while the kernel is still letting go of the file
/// system (io_uring releases registered files from a work queue).
pub(crate) fn unmount(at: &Path) -> io::Result<()> {
    let mut last = None;
    for _ in 0..100 {
        match root("umount", &[text(at)?]) {
            Ok(_) => return Ok(()),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(last.unwrap_or_else(|| io::Error::other("outage: could not unmount")))
}

/// A `log-writes` target over two loop devices, and what was set up on top
/// of it. Dropping it releases whatever is still set up.
#[derive(Debug)]
struct Mapped {
    name: String,
    /// A second device stacked on the first, whose table can be switched.
    top: Option<String>,
    mount: PathBuf,
    loops: Vec<String>,
    mapped: bool,
    mounted: bool,
    sectors: String,
}

impl Mapped {
    /// Maps `data_image` as the device `name`, with its writes logged to
    /// `log_image`.
    fn new(name: &str, data_image: &Path, log_image: &Path, mount: &Path) -> io::Result<Self> {
        let mut mapped = Self {
            name: name.to_owned(),
            top: None,
            mount: mount.to_path_buf(),
            loops: Vec::new(),
            mapped: false,
            mounted: false,
            sectors: String::new(),
        };
        let data = root("losetup", &["--show", "-f", text(data_image)?])?;
        mapped.loops.push(data.clone());
        let log = root("losetup", &["--show", "-f", text(log_image)?])?;
        mapped.loops.push(log.clone());
        mapped.sectors = root("blockdev", &["--getsz", &data])?;
        let table = format!("0 {} log-writes {data} {log}", mapped.sectors);
        let _ = root("dmsetup", &["create", name, "--table", &table])?;
        mapped.mapped = true;
        Ok(mapped)
    }

    /// Stacks a pass-through device on the logged one. A fault replaces its
    /// table, so a write the device refuses never reaches the log.
    fn stack(&mut self) -> io::Result<()> {
        let top = format!("{}-top", self.name);
        let table = format!("0 {} linear /dev/mapper/{} 0", self.sectors, self.name);
        let _ = root("dmsetup", &["create", &top, "--table", &table])?;
        self.top = Some(top);
        Ok(())
    }

    /// The device the file system goes on.
    fn device(&self) -> String {
        format!("/dev/mapper/{}", self.top.as_deref().unwrap_or(&self.name))
    }

    fn teardown(&mut self) -> io::Result<()> {
        if self.mounted {
            unmount(&self.mount)?;
            self.mounted = false;
        }
        if let Some(top) = self.top.take() {
            let _ = root("dmsetup", &["remove", &top])?;
        }
        if self.mapped {
            // Removing the target writes what it still holds to the log.
            let _ = root("dmsetup", &["remove", &self.name])?;
            self.mapped = false;
        }
        while let Some(device) = self.loops.pop() {
            let _ = root("losetup", &["-d", &device])?;
        }
        Ok(())
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // Reached with something still set up only when a step failed or the
        // workload panicked: release what can be released. The first error
        // is the one already being reported.
        if self.teardown().is_err() {
            self.loops.clear();
        }
    }
}

/// The device the workload runs on: a fresh file system, mounted.
#[derive(Debug)]
pub(crate) struct Device {
    mapped: Mapped,
    log_image: PathBuf,
}

impl Device {
    pub(crate) fn create(kernel: &Kernel) -> io::Result<Self> {
        std::fs::create_dir_all(&kernel.work)?;
        let data_image = kernel.work.join("outage-data.img");
        let log_image = kernel.work.join("outage-log.img");
        File::create(&data_image)?.set_len(kernel.size)?;
        File::create(&log_image)?.set_len(kernel.log_size)?;
        let _ = root("modprobe", &["dm-log-writes"]).map_err(|e| {
            io::Error::other(format!(
                "{e} (the kernel backend needs the dm-log-writes module; on Ubuntu it is in \
                 linux-modules-extra)"
            ))
        })?;
        let mut mapped = Mapped::new(&kernel.name, &data_image, &log_image, &kernel.mount)?;
        if let Some(fault) = &kernel.fault {
            if fault.fails == Fails::Writes {
                let _ = root("modprobe", &["dm-flakey"]).map_err(|e| {
                    io::Error::other(format!(
                        "{e} (a device that fails its writes needs the dm-flakey module)"
                    ))
                })?;
            }
            mapped.stack()?;
        }
        let device = mapped.device();
        // No discard of the whole device at mkfs (a huge first log entry),
        // and nothing left for a kernel thread to initialise later: its
        // writes would land in the log among the workload's.
        let _ = match kernel.fs {
            FileSystem::Ext4 => root(
                "mkfs.ext4",
                &[
                    "-q",
                    "-b",
                    "4096",
                    "-E",
                    "nodiscard,lazy_itable_init=0,lazy_journal_init=0",
                    &device,
                ],
            )?,
            FileSystem::Xfs => root("mkfs.xfs", &["-q", "-K", &device])?,
        };
        let at = text(&kernel.mount)?.to_owned();
        let _ = root("mkdir", &["-p", &at])?;
        let _ = root("mount", &[&device, &at])?;
        mapped.mounted = true;
        let owner = format!(
            "{}:{}",
            String::from_utf8_lossy(&Command::new("id").arg("-u").output()?.stdout).trim(),
            String::from_utf8_lossy(&Command::new("id").arg("-g").output()?.stdout).trim()
        );
        let _ = root("chown", &[&owner, &at])?;
        Ok(Self { mapped, log_image })
    }

    /// The name of the device whose table a fault replaces, and the
    /// device's size in sectors.
    pub(crate) fn top(&self) -> Option<(String, String)> {
        self.mapped
            .top
            .clone()
            .map(|top| (top, self.mapped.sectors.clone()))
    }

    /// Unmounts and removes the device. The path of the finished log.
    pub(crate) fn finish(mut self) -> io::Result<PathBuf> {
        self.mapped.teardown()?;
        Ok(self.log_image.clone())
    }
}

/// Runs `check` on a copy of the crash state `image`, mounted through a
/// `log-writes` target of its own, so that what the check writes is logged.
///
/// The log has the mark [`CHECK`] where the check starts and [`CHECKED`]
/// where it has returned; the file system is synced before each, so the
/// entries between the two are the check's own writes, each run of cached
/// ones ending in a flush. `Ok(Ok(log))` when the check passed,
/// `Ok(Err(message))` when it rejected the state or the state does not
/// mount.
pub(crate) fn logged_check(
    kernel: &Kernel,
    image: &Path,
    check: impl FnOnce() -> Result<(), String>,
) -> io::Result<Result<PathBuf, String>> {
    let copy = kernel.work.join("outage-recovery.img");
    let log_image = kernel.work.join("outage-recovery-log.img");
    copy_image(image, &copy)?;
    File::create(&log_image)?.set_len(kernel.log_size)?;
    let name = format!("{}-r", kernel.name);
    let mut mapped = Mapped::new(&name, &copy, &log_image, &kernel.mount)?;
    let at = text(&kernel.mount)?;
    // noatime: a check that only reads must log nothing.
    let options = match kernel.fs {
        FileSystem::Xfs => "noatime,nouuid",
        FileSystem::Ext4 => "noatime",
    };
    if let Err(e) = root("mount", &["-o", options, &mapped.device(), at]) {
        mapped.teardown()?;
        std::fs::remove_file(&copy)?;
        return Ok(Err(format!("the file system does not mount: {e}")));
    }
    mapped.mounted = true;
    let _ = root("sync", &["-f", at])?;
    mark(&name, CHECK)?;
    let checked = check();
    if checked.is_ok() {
        let _ = root("sync", &["-f", at])?;
        mark(&name, CHECKED)?;
    }
    mapped.teardown()?;
    std::fs::remove_file(&copy)?;
    Ok(checked.map(|()| log_image))
}
