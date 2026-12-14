//! The privileged steps of the kernel backend: loop devices, the
//! device-mapper targets, the file system and its mounts.
//!
//! The commands are the ones store-io's "Crash replay (dm-log-writes)" and
//! "Fail-stop under device errors" CI jobs run in shell.

use std::{
    fs::OpenOptions,
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::Duration,
};

use super::{
    Fails, FileSystem, Kernel,
    replay::{CHECK, CHECKED, FAULT, copy_image},
};

/// Runs a command that needs root: directly as root, through `sudo`
/// otherwise. Its standard output, trimmed.
fn root(program: &str, args: &[&str]) -> io::Result<String> {
    let direct = ids().is_some_and(|(user, _)| user == 0);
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

/// The user and group this process runs as, asked of `id` once.
fn ids() -> Option<(u32, u32)> {
    static IDS: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    *IDS.get_or_init(|| {
        let ask = |flag: &str| -> Option<u32> {
            let out = Command::new("id").arg(flag).output().ok()?;
            String::from_utf8_lossy(&out.stdout).trim().parse().ok()
        };
        Some((ask("-u")?, ask("-g")?))
    })
}

/// Why somebody other than root and this user could put another directory
/// in the place of one that is in the directory `meta` describes. The
/// sticky bit (`/tmp`) counts when `sticky` says so: there only the owner
/// moves what is there.
fn open_to_others(meta: &std::fs::Metadata, sticky: bool) -> Option<&'static str> {
    if meta.uid() != 0 && ids().is_none_or(|(user, _)| meta.uid() != user) {
        return Some("which belongs to another user");
    }
    let mode = meta.mode();
    if mode & 0o022 != 0 && !(sticky && mode & 0o1000 != 0) {
        return Some("which its group or others can write to");
    }
    None
}

/// The work directory and the mount point, checked, as the paths root's
/// commands are to be given: without a link on the way.
pub(crate) fn checked(kernel: &Kernel) -> io::Result<(PathBuf, PathBuf)> {
    Ok((
        private_work(&kernel.work)?,
        private_mount_point(&kernel.mount)?,
    ))
}

/// The work directory, made if missing and checked: root is about to
/// attach, format and mount files in it by name, so it has to be a
/// directory nobody else can put a file or a link in. Returns it without
/// a link on the way.
fn private_work(work: &Path) -> io::Result<PathBuf> {
    let work = std::path::absolute(work)?;
    if !work.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&work)?;
    }
    let meta = std::fs::symlink_metadata(&work)?;
    let refuse = |why: &str| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "outage: the work directory {} {why}: the kernel backend runs root commands \
                 on files in it, so it must be a directory of this user's that nobody else \
                 can write to",
                work.display()
            ),
        ))
    };
    if !meta.is_dir() {
        return refuse("is not a directory");
    }
    if ids().is_none_or(|(user, _)| meta.uid() != user) {
        return refuse("belongs to another user");
    }
    if meta.mode() & 0o022 != 0 {
        return refuse("can be written to by its group or by others");
    }
    // A directory above it that others can write to, or that is another
    // user's, lets them put another directory in its place after this
    // check. The directories are the real ones: a link on the way is
    // followed first, so that what it points into is looked at too.
    let real = std::fs::canonicalize(&work)?;
    for above in real.ancestors().skip(1) {
        if let Some(why) = open_to_others(&std::fs::metadata(above)?, true) {
            return refuse(&format!("is under {}, {why}", above.display()));
        }
    }
    Ok(real)
}

/// The mount point, checked: root makes it if it is missing, mounts a file
/// system on it and hands it to this user. It has to be a directory, or a
/// free name, where nobody else can put a link first. Returns it as the
/// kernel's table of mounts will show it.
fn private_mount_point(at: &Path) -> io::Result<PathBuf> {
    let at = std::path::absolute(at)?;
    let refuse = |why: &str| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "outage: the mount point {} {why}: root mounts a file system there, so it \
                 must be a directory, or a free name, in a directory nobody else can write to",
                at.display()
            ),
        ))
    };
    let own = match std::fs::symlink_metadata(&at) {
        Ok(meta) if !meta.is_dir() => return refuse("is not a directory"),
        // A directory of root's or of this user's is theirs to keep, also
        // in a directory with the sticky bit.
        Ok(meta) => meta.uid() == 0 || ids().is_some_and(|(user, _)| meta.uid() == user),
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    // The nearest directory that exists, without a link on the way, and
    // below it the names `mkdir -p` is still to make.
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    let mut real = None;
    for there in at.ancestors() {
        if let Ok(path) = std::fs::canonicalize(there) {
            real = Some(path);
            break;
        }
        if let Some(name) = there.file_name() {
            missing.push(name);
        }
    }
    let Some(mut real) = real else {
        return refuse("is under no directory that exists");
    };
    // Every directory above the mount point. In the nearest one the sticky
    // bit only keeps a directory that is there and is root's or this
    // user's: a free name in `/tmp` is anybody's.
    let exists = missing.is_empty();
    let above = if exists {
        real.parent()
    } else {
        Some(real.as_path())
    };
    let mut nearest = true;
    for dir in above.into_iter().flat_map(Path::ancestors) {
        let sticky = !nearest || (exists && own);
        if let Some(why) = open_to_others(&std::fs::metadata(dir)?, sticky) {
            let how = if nearest { "is in" } else { "is under" };
            return refuse(&format!("{how} {}, {why}", dir.display()));
        }
        nearest = false;
    }
    for name in missing.into_iter().rev() {
        real.push(name);
    }
    Ok(real)
}

/// A path as `/proc/self/mounts` writes it, read back: a space, a tab, a
/// newline and a backslash are written as a backslash and three octal
/// digits.
fn unescaped(field: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(byte) = bytes.get(i).copied() {
        let octal = bytes.get(i + 1..i + 4).and_then(|digits| {
            let text = std::str::from_utf8(digits).ok()?;
            u8::from_str_radix(text, 8).ok()
        });
        match octal {
            Some(escaped) if byte == b'\\' => {
                out.push(escaped);
                i += 4;
            }
            _ => {
                out.push(byte);
                i += 1;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// A new, empty file of `len` bytes at `path`, replacing what was there.
/// Never through a link: what was there is removed by name, and the file
/// is made only if the name is free.
fn fresh_image(path: &Path, len: u64) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .set_len(len)
}

/// Refuses a mount point something is mounted at already: a run that is
/// still going, or one that was killed before it could unmount.
fn free_mount_point(at: &Path) -> io::Result<()> {
    // As the kernel names it: without links on the way.
    let at = std::path::absolute(at)?;
    let at = std::fs::canonicalize(&at).unwrap_or(at);
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    let taken = mounts
        .lines()
        .filter_map(|line| line.split(' ').nth(1))
        .any(|point| unescaped(point) == at);
    if taken {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "outage: something is mounted at {}: another run is using it, or one was \
                 killed before it unmounted (`umount` it, then `dmsetup ls` and `losetup -a` \
                 show what else it left)",
                at.display()
            ),
        ));
    }
    Ok(())
}

/// Removes a file when it goes out of scope: a scratch image must not
/// outlive the step that made it, whichever way the step ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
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
        FileSystem::Xfs => "loop,nosuid,nodev,nouuid",
        FileSystem::Ext4 => "loop,nosuid,nodev",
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

    /// Unmounts and removes everything, in order. Every step is tried
    /// whatever became of the one before it; the first error is returned.
    /// A step that fails because something still holds the device is left
    /// to finish on its own when that lets go, so that a run that went
    /// wrong does not leave a mount and two loop devices behind for good.
    fn teardown(&mut self) -> io::Result<()> {
        let mut first: Option<io::Error> = None;
        if self.mounted {
            if let Err(e) = unmount(&self.mount) {
                let _ = first.get_or_insert(e);
                // Still busy: detach it, to be unmounted when its last
                // user is gone.
                let _ = text(&self.mount).and_then(|at| root("umount", &["-l", at]));
            }
            self.mounted = false;
        }
        if let Some(top) = self.top.take() {
            if let Err(e) = remove(&top) {
                let _ = first.get_or_insert(e);
            }
        }
        if self.mapped {
            // Removing the target writes what it still holds to the log.
            if let Err(e) = remove(&self.name) {
                let _ = first.get_or_insert(e);
            }
            self.mapped = false;
        }
        while let Some(device) = self.loops.pop() {
            // Detaching a loop device that is still open is deferred by
            // the kernel itself.
            if let Err(e) = root("losetup", &["-d", &device]) {
                let _ = first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }
}

/// Removes a device-mapper device, waiting a little while it is busy. One
/// that stays busy is set to go when it is closed, and the error returned.
fn remove(name: &str) -> io::Result<()> {
    match root("dmsetup", &["remove", "--retry", name]) {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = root("dmsetup", &["remove", "--deferred", name]);
            Err(e)
        }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // Reached with something still set up only when a step failed or the
        // workload panicked: release what can be released. The first error
        // is the one already being reported.
        let _ = self.teardown();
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
        // Both paths were checked before the kernel's settings got here.
        let work = &kernel.work;
        free_mount_point(&kernel.mount)?;
        let data_image = work.join("outage-data.img");
        let log_image = work.join("outage-log.img");
        fresh_image(&data_image, kernel.size)?;
        fresh_image(&log_image, kernel.log_size)?;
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
        let _ = root("mount", &["-o", "nosuid,nodev", &device, &at])?;
        mapped.mounted = true;
        let (user, group) =
            ids().ok_or_else(|| io::Error::other("outage: `id` did not say who this is"))?;
        let _ = root("chown", &[&format!("{user}:{group}"), &at])?;
        // The mount and the directory's owner are this backend's doing, not
        // the workload's, so they are on the device before the workload
        // starts. Without this, a state cut before the file system's first
        // commit is the file system as mkfs left it, its root directory
        // root's: a directory the workload was never given.
        let _ = root("sync", &["-f", &at])?;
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
    let work = std::path::absolute(&kernel.work)?;
    let copy = work.join("outage-recovery.img");
    let log_image = work.join("outage-recovery-log.img");
    // The copy is scratch: it goes however this ends. The log stays for
    // the caller to read when the check passed.
    let _scratch = Scratch(copy.clone());
    copy_image(image, &copy)?;
    fresh_image(&log_image, kernel.log_size)?;
    let name = format!("{}-r", kernel.name);
    let mut mapped = Mapped::new(&name, &copy, &log_image, &kernel.mount)?;
    let at = text(&kernel.mount)?;
    // noatime: a check that only reads must log nothing.
    let options = match kernel.fs {
        FileSystem::Xfs => "noatime,nosuid,nodev,nouuid",
        FileSystem::Ext4 => "noatime,nosuid,nodev",
    };
    if let Err(e) = root("mount", &["-o", options, &mapped.device(), at]) {
        mapped.teardown()?;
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
    Ok(checked.map(|()| log_image))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("outage-device-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Whatever the umask: the checks below look at who can write here.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    #[test]
    fn test_private_work_makes_a_missing_directory_closed_to_others() {
        let dir = scratch("made");
        let work = private_work(&dir.join("a").join("work")).unwrap();
        let mode = std::fs::metadata(&work).unwrap().mode();
        assert_eq!(mode & 0o777, 0o700);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_private_work_takes_a_directory_only_its_owner_can_write_to() {
        let dir = scratch("owned");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(private_work(&dir).unwrap(), dir);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_private_work_refuses_a_directory_others_can_write_to() {
        let dir = scratch("open");
        for mode in [0o777, 0o775, 0o757] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            let refused = private_work(&dir).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "{mode:o}");
            assert!(refused.to_string().contains("written to by"), "{refused}");
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_private_work_refuses_what_is_not_a_directory() {
        let dir = scratch("file");
        std::fs::write(dir.join("work"), b"").unwrap();
        let refused = private_work(&dir.join("work")).unwrap_err();
        assert!(
            refused.to_string().contains("is not a directory"),
            "{refused}"
        );
        // A link to a directory is not taken for the directory either.
        std::os::unix::fs::symlink(&dir, dir.join("link")).unwrap();
        let refused = private_work(&dir.join("link")).unwrap_err();
        assert!(
            refused.to_string().contains("is not a directory"),
            "{refused}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_fresh_image_replaces_a_link_and_leaves_what_it_pointed_at() {
        let dir = scratch("link");
        let target = dir.join("someone-elses-file");
        std::fs::write(&target, b"keep me").unwrap();
        let image = dir.join("outage-data.img");
        std::os::unix::fs::symlink(&target, &image).unwrap();
        fresh_image(&image, 4096).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
        let meta = std::fs::symlink_metadata(&image).unwrap();
        assert!(meta.is_file() && meta.len() == 4096);
        // And again over its own file from the run before.
        fresh_image(&image, 8192).unwrap();
        assert_eq!(std::fs::metadata(&image).unwrap().len(), 8192);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_a_mount_point_is_a_directory_or_a_free_name_nobody_else_can_reach() {
        let dir = scratch("point");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A free name, and a directory that is there.
        assert_eq!(
            private_mount_point(&dir.join("free")).unwrap(),
            dir.join("free")
        );
        std::fs::create_dir(dir.join("there")).unwrap();
        let there = std::fs::canonicalize(dir.join("there")).unwrap();
        assert_eq!(private_mount_point(&dir.join("there")).unwrap(), there);
        // A free name two levels down: the nearest directory decides.
        private_mount_point(&dir.join("a").join("b")).unwrap();
        // A link, also one to a directory, and a file.
        std::os::unix::fs::symlink(dir.join("there"), dir.join("link")).unwrap();
        std::fs::write(dir.join("file"), b"").unwrap();
        for name in ["link", "file"] {
            let refused = private_mount_point(&dir.join(name)).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
            assert!(
                refused.to_string().contains("is not a directory"),
                "{refused}"
            );
        }
        // In a directory others can write to: a free name is refused.
        for mode in [0o777, 0o775, 0o1777] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            let refused = private_mount_point(&dir.join("free")).unwrap_err();
            assert!(
                refused.to_string().contains("can write to"),
                "{mode:o}: {refused}"
            );
        }
        // With the sticky bit, this user's own directory there is taken;
        // without it, it is not.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        private_mount_point(&dir.join("there")).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(private_mount_point(&dir.join("there")).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_private_work_refuses_a_directory_under_one_others_can_write_to() {
        let dir = scratch("under");
        let work = dir.join("work");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let refused = private_work(&work).unwrap_err();
        assert!(refused.to_string().contains("is under"), "{refused}");
        // The sticky bit keeps what is there its owner's.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(private_work(&work).unwrap(), work);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_every_directory_above_a_mount_point_is_looked_at() {
        let dir = scratch("above");
        let mid = dir.join("mid");
        std::fs::create_dir(&mid).unwrap();
        std::fs::set_permissions(&mid, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_mount_point(&mid.join("free")).unwrap();
        // The directory two levels up is open to others: they can put
        // another directory in the place of the one in between.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let refused = private_mount_point(&mid.join("free")).unwrap_err();
        assert!(refused.to_string().contains("is under"), "{refused}");
        // With the sticky bit the one in between stays this user's.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o1777)).unwrap();
        private_mount_point(&mid.join("free")).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_a_link_on_the_way_is_followed_before_the_directories_are_looked_at() {
        let dir = scratch("through");
        let open = dir.join("open");
        let real = open.join("real");
        std::fs::create_dir_all(&real).unwrap();
        for d in [&open, &real] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(&real, dir.join("link")).unwrap();
        // The paths that come back are the real ones.
        let work = private_work(&dir.join("link").join("work")).unwrap();
        assert_eq!(work, std::fs::canonicalize(&real).unwrap().join("work"));
        let mount = private_mount_point(&dir.join("link").join("mount")).unwrap();
        assert_eq!(mount, std::fs::canonicalize(&real).unwrap().join("mount"));
        // By name the link is in a closed directory. What it points into
        // is under one that is open to others.
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let refused = private_work(&dir.join("link").join("work")).unwrap_err();
        assert!(refused.to_string().contains("is under"), "{refused}");
        let refused = private_mount_point(&dir.join("link").join("mount")).unwrap_err();
        assert!(refused.to_string().contains("is under"), "{refused}");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_a_path_from_the_table_of_mounts_is_read_back() {
        assert_eq!(unescaped("/mnt/outage"), Path::new("/mnt/outage"));
        assert_eq!(unescaped("/mnt/my\\040disk"), Path::new("/mnt/my disk"));
        assert_eq!(unescaped("/a\\134b\\011c"), Path::new("/a\\b\tc"));
        // A backslash that starts no escape is itself.
        assert_eq!(unescaped("/a\\b\\04"), Path::new("/a\\b\\04"));
    }

    #[test]
    fn test_a_mount_point_in_use_is_refused() {
        // Through a link too: the table has the place, not the link.
        let dir = scratch("mount-link");
        std::os::unix::fs::symlink("/proc", dir.join("link")).unwrap();
        let taken = free_mount_point(&dir.join("link")).unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::AlreadyExists);
        std::fs::remove_dir_all(dir).unwrap();
        let taken = free_mount_point(Path::new("/proc")).unwrap_err();
        assert_eq!(taken.kind(), io::ErrorKind::AlreadyExists);
        let dir = scratch("mount");
        free_mount_point(&dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_scratch_is_removed_when_it_goes_out_of_scope() {
        let dir = scratch("scratch");
        let path = dir.join("outage-recovery.img");
        {
            let _scratch = Scratch(path.clone());
            std::fs::write(&path, b"x").unwrap();
        }
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
