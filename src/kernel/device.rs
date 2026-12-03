//! The privileged steps of the kernel backend: loop devices, the
//! `log-writes` target, the file system and its mounts.
//!
//! The commands are the ones store-io's "Crash replay (dm-log-writes)" CI
//! job runs in shell.

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use super::{FileSystem, Kernel};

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

pub(crate) fn mark(device: &str, number: usize) -> io::Result<()> {
    root(
        "dmsetup",
        &["message", device, "0", "mark", &format!("a{number}")],
    )
    .map(|_| ())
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

/// A mounted file system on a `log-writes` target over two loop devices.
#[derive(Debug)]
pub(crate) struct Device {
    name: String,
    mount: PathBuf,
    log_image: PathBuf,
    loops: Vec<String>,
    mapped: bool,
    mounted: bool,
}

impl Device {
    pub(crate) fn create(kernel: &Kernel) -> io::Result<Self> {
        std::fs::create_dir_all(&kernel.work)?;
        let data_image = kernel.work.join("outage-data.img");
        let log_image = kernel.work.join("outage-log.img");
        File::create(&data_image)?.set_len(kernel.size)?;
        File::create(&log_image)?.set_len(kernel.log_size)?;
        let mut device = Self {
            name: kernel.name.clone(),
            mount: kernel.mount.clone(),
            log_image: log_image.clone(),
            loops: Vec::new(),
            mapped: false,
            mounted: false,
        };
        let _ = root("modprobe", &["dm-log-writes"]).map_err(|e| {
            io::Error::other(format!(
                "{e} (the kernel backend needs the dm-log-writes module; on Ubuntu it is in \
                 linux-modules-extra)"
            ))
        })?;
        let data = root("losetup", &["--show", "-f", text(&data_image)?])?;
        device.loops.push(data.clone());
        let log = root("losetup", &["--show", "-f", text(&log_image)?])?;
        device.loops.push(log.clone());
        let sectors = root("blockdev", &["--getsz", &data])?;
        let table = format!("0 {sectors} log-writes {data} {log}");
        let _ = root("dmsetup", &["create", &device.name, "--table", &table])?;
        device.mapped = true;
        let mapper = format!("/dev/mapper/{}", device.name);
        // No discard of the whole device at mkfs (a huge first log entry).
        let _ = match kernel.fs {
            FileSystem::Ext4 => root(
                "mkfs.ext4",
                &["-q", "-b", "4096", "-E", "nodiscard", &mapper],
            )?,
            FileSystem::Xfs => root("mkfs.xfs", &["-q", "-K", &mapper])?,
        };
        let at = text(&device.mount)?.to_owned();
        let _ = root("mkdir", &["-p", &at])?;
        let _ = root("mount", &[&mapper, &at])?;
        device.mounted = true;
        let owner = format!(
            "{}:{}",
            String::from_utf8_lossy(&Command::new("id").arg("-u").output()?.stdout).trim(),
            String::from_utf8_lossy(&Command::new("id").arg("-g").output()?.stdout).trim()
        );
        let _ = root("chown", &[&owner, &at])?;
        Ok(device)
    }

    /// Unmounts and removes the device. The path of the finished log.
    pub(crate) fn finish(mut self) -> io::Result<PathBuf> {
        self.teardown()?;
        Ok(self.log_image.clone())
    }

    fn teardown(&mut self) -> io::Result<()> {
        if self.mounted {
            unmount(&self.mount)?;
            self.mounted = false;
        }
        if self.mapped {
            let _ = root("dmsetup", &["remove", &self.name])?;
            self.mapped = false;
        }
        while let Some(device) = self.loops.pop() {
            let _ = root("losetup", &["-d", &device])?;
        }
        Ok(())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Reached with something still set up only when a step failed or the
        // workload panicked: release what can be released. The first error
        // is the one already being reported.
        if self.teardown().is_err() {
            self.loops.clear();
        }
    }
}
