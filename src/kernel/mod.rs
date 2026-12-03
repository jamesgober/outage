//! The kernel backend: a real file system on a `dm-log-writes` device.
//!
//! Linux only, and it needs root (through `sudo`, or by running as root),
//! the `dm-log-writes` kernel module, `losetup`, `dmsetup` and the `mkfs`
//! tool of the chosen file system.
//!
//! The workload runs on a real mount with whatever I/O the code under test
//! uses: buffered, direct, `io_uring`, memory maps. Nothing in it is
//! replaced. The `log-writes` target records what reaches the block device,
//! in order: a FUA write when it completes, any other write at the next
//! flush (until then a power cut could lose it), every flush, and each
//! acknowledgement as a mark. The device is then rebuilt as a power cut
//! would have left it and mounted, so the file system replays its journal
//! as it would after one, and the check runs on that mount.
//!
//! # States checked
//!
//! From the first acknowledgement on:
//!
//! - the device after every logged entry (every write, flush, FUA write and
//!   mark);
//! - for each run of writes still in the device's cache before a flush, the
//!   device with only some of them, applied in log order ([`subsets`]);
//! - optionally, each cached write cut short at a sector boundary
//!   ([`Kernel::tears`]).
//!
//! # What it does not cover
//!
//! - A drive that acknowledges a flush and loses the data anyway. Only a
//!   real power cut on real hardware finds that.
//! - File systems other than the one the test ran on, and how a physical
//!   device differs from a loop device.
//!
//! The reader and the replay ([`Log`], [`Replayer`]) build on every
//! platform and have no privileged step: a log recorded elsewhere can be
//! replayed with a mount step of the caller's own.

mod log;
mod replay;

#[cfg(target_os = "linux")]
mod device;

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

pub use log::{Entry, Log};
pub use replay::{Replayer, subsets};

use crate::run::{Acks, Error, Report};

/// The file system the logged device is formatted with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileSystem {
    /// ext4, 4096-byte blocks.
    Ext4,
    /// XFS. The device must be at least 300 MiB (a `mkfs.xfs` rule).
    Xfs,
}

/// The kernel backend, configured. Pass it to
/// [`Outage::kernel`](crate::Outage::kernel).
///
/// ```
/// use outage::kernel::{FileSystem, Kernel};
///
/// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage")
///     .file_system(FileSystem::Xfs)
///     .size(512 << 20)
///     .subsets(64);
/// assert_eq!(kernel.mount_point(), std::path::Path::new("/mnt/outage"));
/// ```
#[derive(Debug, Clone)]
// Off Linux the backend refuses to run, and reads none of this.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Kernel {
    pub(crate) work: PathBuf,
    pub(crate) mount: PathBuf,
    pub(crate) fs: FileSystem,
    pub(crate) size: u64,
    pub(crate) log_size: u64,
    pub(crate) subsets: usize,
    pub(crate) tears: usize,
    pub(crate) name: String,
}

impl Kernel {
    /// A 512 MiB ext4 device with a 2 GiB log. Its image files are made in
    /// the directory `work`, which needs that much free space (the files are
    /// sparse); the file system is mounted at `mount_point`, which is
    /// created if missing. Both the workload and the check are given
    /// `mount_point`.
    #[must_use]
    pub fn new(work: impl Into<PathBuf>, mount_point: impl Into<PathBuf>) -> Self {
        Self {
            work: work.into(),
            mount: mount_point.into(),
            fs: FileSystem::Ext4,
            size: 512 << 20,
            log_size: 2 << 30,
            subsets: 16,
            tears: 0,
            name: format!("outage-{}", std::process::id()),
        }
    }

    /// Sets the file system.
    #[must_use]
    pub fn file_system(mut self, fs: FileSystem) -> Self {
        self.fs = fs;
        self
    }

    /// Sets the device's size in bytes.
    #[must_use]
    pub fn size(mut self, bytes: u64) -> Self {
        self.size = bytes;
        self
    }

    /// Sets the log's size in bytes. It must hold every byte the workload
    /// writes to the device, plus one sector per logged entry.
    #[must_use]
    pub fn log_size(mut self, bytes: u64) -> Self {
        self.log_size = bytes;
        self
    }

    /// Sets the most subsets checked for one run of cached writes (default
    /// 16; `0` checks prefix states only).
    #[must_use]
    pub fn subsets(mut self, cap: usize) -> Self {
        self.subsets = cap;
        self
    }

    /// Also cuts each cached write short at up to `per_write` sector
    /// boundaries (default 0: none).
    #[must_use]
    pub fn tears(mut self, per_write: usize) -> Self {
        self.tears = per_write;
        self
    }

    /// Where the file system is mounted.
    #[must_use]
    pub fn mount_point(&self) -> &Path {
        &self.mount
    }
}

/// Inserts acknowledgement `number`'s mark into the device's log.
#[cfg(target_os = "linux")]
pub(crate) fn mark(device: &str, number: usize) -> io::Result<()> {
    device::mark(device, number)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn mark(_device: &str, _number: usize) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "outage: the kernel backend runs on Linux only",
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn run<A, W, C, EW, EC>(
    kernel: &Kernel,
    seed: u64,
    workload: W,
    check: C,
) -> Result<Report, Error>
where
    W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EW: fmt::Display,
    EC: fmt::Display,
{
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use crate::run::Marker;

    let device = device::Device::create(kernel)?;
    let mut acks = Acks::new(Marker::Device(kernel.name.clone()));
    let done = workload(&kernel.mount, &mut acks);
    let log_path = device.finish()?;
    done.map_err(|e| Error::Workload(e.to_string()))?;
    let acks = acks.finish()?;
    if acks.is_empty() {
        return Err(Error::NoAcknowledgement);
    }
    let log = Log::open(&log_path)?;
    Replayer::new(&kernel.work, kernel.size)
        .subsets(kernel.subsets)
        .tears(kernel.tears)
        .seed(seed)
        .run(&log, &acks, |image, acked| {
            device::mount_image(image, &kernel.mount, kernel.fs)
                .map_err(|e| format!("the file system does not mount: {e}"))?;
            let outcome = catch_unwind(AssertUnwindSafe(|| check(&kernel.mount, acked)));
            let unmounted = device::unmount(&kernel.mount);
            let checked = match outcome {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("the check panicked".to_owned()),
            };
            checked.and(unmounted.map_err(|e| format!("could not unmount the state: {e}")))
        })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn run<A, W, C, EW, EC>(
    _kernel: &Kernel,
    _seed: u64,
    _workload: W,
    _check: C,
) -> Result<Report, Error>
where
    W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EW: fmt::Display,
    EC: fmt::Display,
{
    Err(Error::Unsupported(
        "the kernel backend needs Linux with dm-log-writes; use the in-process backend here",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kernel_builder_keeps_what_it_is_given() {
        let k = Kernel::new("w", "m")
            .file_system(FileSystem::Xfs)
            .size(1)
            .log_size(2)
            .subsets(3)
            .tears(4);
        assert_eq!(
            (k.fs, k.size, k.log_size, k.subsets, k.tears),
            (FileSystem::Xfs, 1, 2, 3, 4)
        );
        assert_eq!(k.mount_point(), Path::new("m"));
        assert!(k.name.starts_with("outage-"));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn test_kernel_backend_off_linux_is_unsupported_and_runs_nothing() {
        let ran = std::cell::Cell::new(false);
        let result = crate::Outage::new().kernel(Kernel::new("w", "m")).run(
            |_, _: &mut Acks<()>| {
                ran.set(true);
                Ok::<(), String>(())
            },
            |_, _| Ok::<(), String>(()),
        );
        assert!(matches!(result, Err(Error::Unsupported(_))));
        assert!(!ran.get());
        assert!(mark("x", 0).is_err());
    }
}
