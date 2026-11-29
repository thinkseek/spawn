//! Signs of life, fail-closed: a held lock, a pid that still runs, a
//! process using a candidate. Locks and pids are read the same way on every
//! host; the processes, the bound sockets and every lock (`/proc/locks`)
//! only where `/proc` shows them (Linux, where a `/proc` that cannot show
//! all of them keeps everything), so elsewhere (Mac24) the locks, the pids
//! and the TTL stand alone.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};

use super::verdict::{Candidate, Site, SkipReason};
use super::walk::{Footprint, Mark, read_head};

/// The cargo family by `/proc/<pid>/comm` (15 bytes at most): a build, a
/// build script, a lint, a doc build, or an editor's analyzer and its
/// proc-macro server (which maps the build directory's libraries).
const CARGO_FAMILY: [&str; 8] = [
    "cargo",
    "rustc",
    "rustdoc",
    "clippy-driver",
    "cargo-clippy",
    "build-script-bu",
    "rust-analyzer",
    "rust-analyzer-p",
];

/// Where this host's boot is named: an owner record of another boot names
/// a process that is gone.
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

/// What keeps `candidate`: the first of its marks that proves a process
/// alive, else what the processes say.
pub(super) fn hold(candidate: &Candidate, walked: &Footprint, procs: &Procs) -> Option<SkipReason> {
    walked.marks.iter().find_map(proves).or_else(|| {
        let checkout = match &candidate.site {
            Site::Worktree { checkout } => Some(checkout.as_path()),
            Site::MainCheckout | Site::Tmp | Site::Ram => None,
        };
        procs.hold(&candidate.path, checkout, &walked.ids)
    })
}

/// What a mark proves, if anything.
fn proves(mark: &Mark) -> Option<SkipReason> {
    match mark {
        Mark::CargoLock(path) => locked(path).then_some(SkipReason::ActiveCargoProcess),
        Mark::Postmaster(path) => pid_file_runs(path).then_some(SkipReason::LivePostgresPostmaster),
        Mark::Owner(path) => owner_runs(path).then_some(SkipReason::ActivePidLock),
        Mark::PidFile(path) => pid_file_runs(path).then_some(SkipReason::ActivePidLock),
        Mark::Lock(path) => locked(path).then_some(SkipReason::ActivePidLock),
    }
}

/// Whether another process holds `path`'s flock (or that cannot be told):
/// an exclusive flock tried without waiting, on the file opened without
/// following a symlink or blocking on a FIFO, and let go at once. A flock
/// is per open file: one this process holds through another open file is
/// held here too. A file that is gone holds nothing.
fn locked(path: &Path) -> bool {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => File::from(fd).try_lock().is_err(),
        Err(error) => error != Errno::NOENT,
    }
}

/// Whether a process with this pid exists: `kill(pid, 0)` finds it, or is
/// refused it (another user's). Only "no such process" says it is gone; a
/// pid of 0 or past `i32` names none.
fn exists(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return false;
    };
    !matches!(test_kill_process(pid), Err(Errno::SRCH))
}

/// Whether a pid file names a process that exists by its first line. A
/// file that cannot be read, or whose first line is no positive pid,
/// counts as running (fail-closed); a file that is gone does not.
fn pid_file_runs(path: &Path) -> bool {
    match read_head(path) {
        Ok(text) => text
            .lines()
            .next()
            .and_then(|line| line.trim().parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .is_none_or(exists),
        Err(error) => error.kind() != ErrorKind::NotFound,
    }
}

/// Whether a gate scratch's owner record (scripts/disk.sh: `<pid> <start>
/// <boot id> <pid namespace>`) names a process that still runs: of this
/// boot where `/proc` names the boot, existing, with that start time where
/// `/proc` tells it. A record that does not read as one proves nothing:
/// the scratch goes by its age, as scripts/maintenance.sh has it.
fn owner_runs(path: &Path) -> bool {
    let Ok(text) = read_head(path) else {
        return false;
    };
    let words: Vec<&str> = text.split_whitespace().collect();
    let [pid, start, boot, _namespace] = words.as_slice() else {
        return false;
    };
    let (Ok(pid), Ok(start)) = (pid.parse::<u32>(), start.parse::<u64>()) else {
        return false;
    };
    let other_boot = fs::read_to_string(BOOT_ID).is_ok_and(|here| here.trim() != *boot);
    !other_boot && exists(pid) && started(pid).is_none_or(|now| now == start)
}

/// A process's start time (clock ticks since boot), where `/proc` tells it.
fn started(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    spawn_host::process::start_time_of(&stat)
}

/// What `/proc` shows of the processes, the Unix sockets bound and the
/// locks held, read once per run. A process whose entries cannot be read
/// (another user's, an undumpable one) is passed over, as
/// scripts/maintenance.sh does: its candidates fall back on their locks
/// (`/proc/locks` names every one), pids and TTL.
#[derive(Debug)]
pub(in crate::gc) enum Procs {
    /// No `/proc`, on a host that has none (macOS): the locks, the pids and
    /// the TTL stand alone.
    Unseen,
    /// No `/proc` on Linux, or one that does not show this process itself,
    /// the sockets bound or the locks held: nothing can be told, so every
    /// candidate stays.
    Blind,
    /// What `/proc` shows.
    Seen {
        procs: Vec<Proc>,
        /// The paths of the Unix sockets bound (`/proc/net/unix`).
        sockets: Vec<PathBuf>,
        /// The device and inode of every file locked (`/proc/locks`).
        locks: HashSet<(u64, u64)>,
    },
}

/// One process: whether it is of the cargo family, its working directory,
/// and every absolute path it uses (root, executable, open files, mapped
/// files, and for the cargo family the paths its command line names).
#[derive(Debug)]
pub(in crate::gc) struct Proc {
    cargo: bool,
    cwd: Option<PathBuf>,
    uses: Vec<PathBuf>,
}

impl Procs {
    /// The processes now.
    pub(in crate::gc) fn read() -> Self {
        Self::from_proc(Path::new("/proc"))
    }

    /// What the proc filesystem mounted at `root` shows.
    pub(in crate::gc) fn from_proc(root: &Path) -> Self {
        if fs::symlink_metadata(root).is_err() {
            return if cfg!(target_os = "linux") {
                Self::Blind
            } else {
                Self::Unseen
            };
        }
        let (Ok(entries), Ok(_), Ok(unix), Ok(locks)) = (
            fs::read_dir(root),
            fs::read_link(root.join("self/cwd")),
            fs::read_to_string(root.join("net/unix")),
            fs::read_to_string(root.join("locks")),
        ) else {
            return Self::Blind;
        };
        let procs = entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                !name.is_empty() && name.as_bytes().iter().all(u8::is_ascii_digit)
            })
            .filter_map(|entry| Proc::read(&entry.path()))
            .collect();
        Self::Seen {
            procs,
            sockets: parse_sockets(&unix),
            locks: parse_locks(&locks),
        }
    }

    /// What keeps `path` (holding the files `ids`) by the processes: a
    /// cargo-family process using a path in it, or working in `checkout`
    /// (ActiveCargoProcess); any process working in it or using a path in
    /// it, a socket bound in it, or a lock on a file in it (ActivePidLock).
    fn hold(&self, path: &Path, checkout: Option<&Path>, ids: &[(u64, u64)]) -> Option<SkipReason> {
        let (procs, sockets, locks) = match self {
            Self::Unseen => return None,
            Self::Blind => return Some(SkipReason::ActivePidLock),
            Self::Seen {
                procs,
                sockets,
                locks,
            } => (procs, sockets, locks),
        };
        let in_checkout = |cwd: &Path| checkout.is_some_and(|checkout| cwd.starts_with(checkout));
        let cargo = procs.iter().any(|proc| {
            proc.cargo
                && (proc.uses.iter().any(|used| used.starts_with(path))
                    || proc.cwd.as_deref().is_some_and(in_checkout))
        });
        if cargo {
            return Some(SkipReason::ActiveCargoProcess);
        }
        let used = procs.iter().any(|proc| {
            proc.cwd
                .iter()
                .chain(&proc.uses)
                .any(|used| used.starts_with(path))
        });
        let bound = sockets.iter().any(|socket| socket.starts_with(path));
        let locked = ids.iter().any(|id| locks.contains(id));
        (used || bound || locked).then_some(SkipReason::ActivePidLock)
    }
}

impl Proc {
    /// The process `/proc/<pid>` (`dir`) shows, unless it is gone.
    fn read(dir: &Path) -> Option<Self> {
        let comm = fs::read_to_string(dir.join("comm")).ok()?;
        let cargo = CARGO_FAMILY.contains(&comm.trim_end());
        let mut uses: Vec<PathBuf> = ["root", "exe"]
            .iter()
            .filter_map(|link| fs::read_link(dir.join(link)).ok())
            .collect();
        if let Ok(fds) = fs::read_dir(dir.join("fd")) {
            uses.extend(fds.flatten().filter_map(|fd| fs::read_link(fd.path()).ok()));
        }
        if let Ok(maps) = fs::read_to_string(dir.join("maps")) {
            uses.extend(
                maps.lines()
                    .filter_map(|line| Some(PathBuf::from(&line[line.find('/')?..]))),
            );
        }
        if cargo {
            uses.extend(named_paths(dir));
        }
        // Drops `socket:[…]`, `pipe:[…]`, `anon_inode:…`, and `/` as a
        // root (no candidate is `/`, nor holds it).
        uses.retain(|used| used.is_absolute() && used.parent().is_some());
        Some(Self {
            cargo,
            cwd: fs::read_link(dir.join("cwd")).ok(),
            uses,
        })
    }
}

/// The absolute paths a command line names: each argument, or what follows
/// its last `=` (`--out-dir=/x`, `-Ldependency=/x`).
fn named_paths(dir: &Path) -> Vec<PathBuf> {
    let Ok(raw) = fs::read(dir.join("cmdline")) else {
        return Vec::new();
    };
    raw.split(|byte| *byte == 0)
        .filter_map(|argument| argument.rsplit(|byte| *byte == b'=').next())
        .filter(|value| value.starts_with(b"/"))
        .map(|value| PathBuf::from(OsStr::from_bytes(value)))
        .collect()
}

/// The paths of the Unix sockets bound in this network namespace, from
/// `/proc/net/unix`: whatever follows its seventh column where that is a
/// path (not abstract), spaces and all.
pub(in crate::gc) fn parse_sockets(table: &str) -> Vec<PathBuf> {
    let socket = |line: &str| {
        let mut rest = line;
        for _ in 0..7 {
            rest = rest.trim_start().split_once(char::is_whitespace)?.1;
        }
        Some(PathBuf::from(rest.trim_start()))
    };
    table
        .lines()
        .skip(1)
        .filter_map(socket)
        .filter(|path| path.is_absolute())
        .collect()
}

/// The device (as `st_dev` encodes it) and inode of every file
/// `/proc/locks` lists locked or waited on: POSIX record locks, OFD locks,
/// flocks and leases alike. Its `MAJOR:MINOR:INODE` field gives them, the
/// device numbers in hex.
pub(in crate::gc) fn parse_locks(text: &str) -> HashSet<(u64, u64)> {
    let id = |field: &str| {
        let mut parts = field.split(':');
        let (major, minor, inode) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let major = u64::from_str_radix(major, 16).ok()?;
        let minor = u64::from_str_radix(minor, 16).ok()?;
        let device = (minor & 0xff)
            | ((major & 0xfff) << 8)
            | ((minor & !0xff) << 12)
            | ((major & !0xfff) << 32);
        Some((device, inode.parse::<u64>().ok()?))
    };
    text.lines()
        .filter_map(|line| line.split_whitespace().find_map(id))
        .collect()
}
