//! What a long-lived spawn process does to itself at start.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Makes this process not dumpable (`prctl(PR_SET_DUMPABLE, 0)`), so that
/// another process of the same user can no longer read its
/// `/proc/<pid>/environ` (or `mem`, or attach to it): the kernel then treats
/// it like a process of root. The loop, the integrator and the server hold
/// the owner's database URL and tokens in their environment, and the
/// engines they start run as the same user.
///
/// A child it execs is dumpable again (the kernel resets it at `execve` for
/// an ordinary binary): an engine, a gate or git is unaffected, and its own
/// environment is what it was given.
///
/// It also stops core dumps of this process, and makes `/proc/self` owned by
/// root: read the process's uid with [`current_uid`], not from there.
///
/// # Errors
///
/// When the kernel refuses (not on Linux, it is not available).
pub fn undumpable() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
            .map_err(|error| format!("prctl(PR_SET_DUMPABLE, 0): {error}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("not dumpable is a Linux setting".to_string())
    }
}

/// Open the regular file at `path` to hold a lock on ([`std::fs::File::lock`]),
/// making it when it is missing and never truncating it, and never through
/// a symbolic link (`O_NOFOLLOW`): a link there, or anything else that is
/// not a regular file, is refused, so taking a lock never creates or
/// writes a file elsewhere.
///
/// # Errors
///
/// When the file cannot be opened or made, `path` is a link (`ELOOP`), or
/// what is there is not a regular file ([`std::io::ErrorKind::InvalidInput`]).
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

/// The real uid of this process.
#[must_use]
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// A process told apart from any later one of the same pid: its pid and its
/// start time (`/proc/<pid>/stat`'s 22nd field, clock ticks since boot).
/// Recorded where a process must be found again by another process, or after
/// a restart: a tmux pane's leader (P6), a gate's runner (gate v2 step 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessId {
    /// Numeric OS process identifier (`/proc/<pid>`).
    pub pid: u32,
    /// 0 when it was not known (the process was gone when it was recorded).
    pub start: u64,
}

impl ProcessId {
    /// `pid` as it is now, its start time read now (0 when it is gone).
    #[must_use]
    pub fn of(pid: u32) -> Self {
        Self {
            pid,
            start: start_time(pid).unwrap_or(0),
        }
    }

    /// As [`ProcessId::record`] writes it: `<pid> <start>`. `None` for
    /// anything else, or pid 0 or 1.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let mut words = text.split_whitespace();
        let pid: u32 = words.next()?.parse().ok()?;
        let start: u64 = words.next()?.parse().ok()?;
        (pid > 1 && words.next().is_none()).then_some(Self { pid, start })
    }

    /// The text [`ProcessId::parse`] reads.
    #[must_use]
    pub fn record(&self) -> String {
        format!("{} {}", self.pid, self.start)
    }

    /// Whether this very process still runs: its pid is there, with the
    /// recorded start time, and is no zombie. Never for an unknown start.
    #[must_use]
    pub fn alive(&self) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", self.pid)) else {
            return false;
        };
        self.start != 0
            && start_time_of(&stat) == Some(self.start)
            && state_of(&stat).is_some_and(|state| state != 'Z')
    }

    /// Whether what is left of the session (or process group) this process
    /// led is still its own: the kernel gives no new process a pid a
    /// session or group still uses. So: no process has the pid (its
    /// members, if any, are this one's), or the process with it is this one
    /// (same start time). A pid given anew, or a start that was not
    /// recorded while a process has the pid now, names nothing.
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

/// The process's start time, or `None` when there is no such process.
#[must_use]
pub(crate) fn start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    start_time_of(&stat)
}

/// A `/proc/<pid>/stat` line's start time: the 20th field after the
/// command's closing parenthesis (a command can hold spaces and
/// parentheses; state is the first).
#[must_use]
pub fn start_time_of(stat: &str) -> Option<u64> {
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// A `/proc/<pid>/stat` line's state (`R`, `S`, `Z`, ...).
fn state_of(stat: &str) -> Option<char> {
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .next()?
        .chars()
        .next()
}

/// Whether `path` is a directory (not a symlink) of this user that no one
/// else may enter or write: mode & 0o077 == 0.
#[allow(clippy::verbose_bit_mask)] // `& 0o077 == 0` reads as the mode it means
#[must_use]
pub fn private_to_us(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir() && meta.uid() == current_uid() && meta.mode() & 0o077 == 0)
}

/// Write `text` to `directory/name` whole or not at all (a temporary name,
/// then a rename), the file 0600 and the directory made 0700 when missing.
///
/// # Errors
///
/// What the filesystem says.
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
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}
