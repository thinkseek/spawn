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
        self.pid > 1 && self.alive()
    }
}

#[must_use]
pub(crate) fn start_time(pid: u32) -> Option<u64> {
    start_time_of(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

pub(crate) fn stat_after_comm(stat: &str) -> Option<&str> {
    stat.get(stat.rfind(')')? + 1..)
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
    use std::io::{self, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let path = directory.join(name);
    let mut last_exists = None;
    for _ in 0..16 {
        let temporary = directory.join(format!(
            ".{name}.{}.{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let opened = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&temporary);
        match opened {
            Ok(mut file) => {
                let written = file
                    .write_all(text.as_bytes())
                    .and_then(|()| std::fs::rename(&temporary, &path));
                if written.is_err() {
                    let _ = std::fs::remove_file(&temporary);
                }
                return written;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => last_exists = Some(err),
            Err(err) => return Err(err),
        }
    }
    Err(last_exists.unwrap_or_else(|| io::Error::other("temporary name exhausted")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leads_its_session_requires_live_matching_nonzero_start() {
        assert!(
            !ProcessId {
                pid: u32::MAX,
                start: 123,
            }
            .leads_its_session()
        );
        let me = ProcessId::of(std::process::id());
        assert_ne!(me.start, 0);
        assert!(me.leads_its_session());
        assert!(!ProcessId { start: 0, ..me }.leads_its_session());
        assert!(
            !ProcessId {
                start: me.start.wrapping_add(1),
                ..me
            }
            .leads_its_session()
        );
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_id = ProcessId::of(child.id());
        assert!(child_id.leads_its_session());
        let _ = child.kill();
        let _ = child.wait();
        assert!(!child_id.leads_its_session());
        let mut zombie = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let zombie_id = ProcessId::of(zombie.id());
        for _ in 0..100 {
            if std::fs::read_to_string(format!("/proc/{}/stat", zombie_id.pid))
                .is_ok_and(|stat| state_of(&stat) == Some('Z'))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!zombie_id.leads_its_session());
        let _ = zombie.wait();
    }
}
