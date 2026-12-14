//! Process hardening, identity (`pid` + start time), and private-file helpers.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Mark this process non-dumpable (`PR_SET_DUMPABLE = 0`) so same-user siblings cannot read `/proc/<pid>/environ`.
///
/// # Errors
/// Returns an error if the kernel refuses or on non-Linux platforms.
pub fn undumpable() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
            .map_err(|e| format!("prctl(PR_SET_DUMPABLE, 0): {e}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("not dumpable is a Linux setting".to_string())
    }
}

/// Open or create regular file `path` with `O_NOFOLLOW | O_CLOEXEC` (never truncating, rejecting symlinks/non-regular files).
///
/// # Errors
/// Returns I/O errors (`ELOOP` on symlink, `InvalidInput` on non-regular file).
pub fn open_lock_nofollow(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    Ok(file)
}

/// Real UID of the current process.
#[must_use]
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Process identity pairing `pid` with its `/proc/<pid>/stat` start time (clock ticks since boot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessId {
    /// Numeric OS process identifier (`/proc/<pid>`).
    pub pid: u32,
    /// Start ticks since boot, or `0` if unavailable when recorded.
    pub start: u64,
}

impl ProcessId {
    /// Snapshot `pid` with its current start time (`0` when gone).
    #[must_use]
    pub fn of(pid: u32) -> Self {
        Self {
            pid,
            start: start_time(pid).unwrap_or(0),
        }
    }

    /// Parse `<pid> <start>` as written by [`ProcessId::record`]; rejects pid 0 or 1.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut words = text.split_whitespace();
        let pid: u32 = words.next()?.parse().ok()?;
        let start: u64 = words.next()?.parse().ok()?;
        (pid > 1 && words.next().is_none()).then_some(Self { pid, start })
    }

    /// Format as `<pid> <start>`.
    #[must_use]
    pub fn record(&self) -> String {
        format!("{} {}", self.pid, self.start)
    }

    /// Whether this exact non-zombie process still exists with matching start time.
    #[must_use]
    pub fn alive(&self) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", self.pid)) else {
            return false;
        };
        self.start != 0
            && start_time_of(&stat) == Some(self.start)
            && state_of(&stat).is_some_and(|s| s != 'Z')
    }

    #[must_use]
    pub(crate) fn leads_its_session(&self) -> bool {
        if self.pid <= 1 {
            return false;
        }
        match start_time(self.pid) {
            None => true,
            Some(now) => self.start != 0 && now == self.start,
        }
    }
}

#[must_use]
pub(crate) fn start_time(pid: u32) -> Option<u64> {
    start_time_of(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn stat_after_comm(stat: &str) -> Option<&str> {
    Some(&stat[stat.rfind(')')? + 1..])
}

/// Extract start time (20th field after `comm`) from a `/proc/<pid>/stat` line.
#[must_use]
pub fn start_time_of(stat: &str) -> Option<u64> {
    stat_after_comm(stat)?
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

fn state_of(stat: &str) -> Option<char> {
    stat_after_comm(stat)?
        .split_whitespace()
        .next()?
        .chars()
        .next()
}

/// Whether `path` is a non-symlink directory owned by this user with `mode & 0o077 == 0`.
#[allow(clippy::verbose_bit_mask)]
#[must_use]
pub fn private_to_us(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.is_dir() && m.uid() == current_uid() && m.mode() & 0o077 == 0)
}

pub(crate) fn write_private(
    directory: &std::path::Path,
    name: &str,
    text: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let path = directory.join(name);
    let temporary = directory.join(format!(".{name}.{}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}
