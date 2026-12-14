//! Change watches on the files a running engine writes, so the Bridge reads
//! a transcript or an exit status when it changed instead of on every pass.
//!
//! On Linux this is inotify ([`rustix::fs::inotify`]): one non-blocking
//! descriptor, one watch per directory that holds a watched file, and a
//! drain that costs one system call, the read of the ready events. A path
//! that does not exist yet is watched through the deepest directory above it
//! that does, and the watch moves down as the directories appear: a
//! transcript is filed under `<projects>/<escaped workspace>/`, which an
//! engine creates when it starts, and an exit status under
//! `<workspace>/.spawn/`, which its runner creates when the engine exits.
//!
//! Everywhere else there is no adapter and [`InotifyWatch::new`] fails: the
//! Bridge then reads its files on every pass, exactly as it did before
//! watches, and says so once.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(target_os = "linux", test))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use spawn_core::port::{FileWatch, WatchError};

/// Bytes of change events one read takes; the queue is read until it is
/// empty. The kernel drops an event that does not fit its queue and sets
/// `IN_Q_OVERFLOW`, which is reported as a change of every key.
#[cfg(target_os = "linux")]
const EVENT_BUFFER: usize = 8192;

/// A watch on engine files through the platform's change notifications.
///
/// One descriptor serves every key, so a fleet of agents costs one watch per
/// directory it writes into, not one process per agent.
#[derive(Debug)]
pub struct InotifyWatch {
    #[cfg(target_os = "linux")]
    fd: std::os::fd::OwnedFd,
    state: Mutex<State>,
}

/// What is watched now.
#[derive(Debug, Default)]
struct State {
    /// Watch descriptor → the directory it watches and the keys served by
    /// it.
    #[cfg(target_os = "linux")]
    dirs: BTreeMap<i32, Dir>,
    /// Every `(key, path)` and the directory watched for it.
    wanted: BTreeMap<(String, String), PathBuf>,
    /// Keys with a change no [`FileWatch::drain`] took yet.
    pending: BTreeSet<String>,
    /// Keys whose watch moved down a directory since the last drain: what
    /// the change was may have followed the move, so they are due once more.
    recheck: BTreeSet<String>,
}

/// One watched directory.
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Dir {
    path: PathBuf,
    keys: BTreeSet<String>,
}

/// One change event, copied out of the descriptor's buffer.
#[cfg(target_os = "linux")]
struct Change {
    descriptor: i32,
    flags: u32,
    name: Option<String>,
}

impl InotifyWatch {
    /// A watch with its own descriptor.
    #[cfg(target_os = "linux")]
    pub fn new() -> Result<Self, WatchError> {
        use rustix::fs::inotify::{self, CreateFlags};
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
            .map_err(|error| WatchError(format!("inotify_init1: {error}")))?;
        Ok(Self {
            fd,
            state: Mutex::new(State::default()),
        })
    }

    /// No adapter on this platform: the Bridge reads its files on every
    /// pass, as it did before watches.
    #[cfg(not(target_os = "linux"))]
    pub fn new() -> Result<Self, WatchError> {
        Err(WatchError("no change watch on this platform".to_string()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(target_os = "linux")]
impl InotifyWatch {
    /// What a watch reports: a write, a creation, a replacement, a removal,
    /// and a directory appearing or going on the way to the file.
    fn flags() -> rustix::fs::inotify::WatchFlags {
        use rustix::fs::inotify::WatchFlags;
        WatchFlags::CREATE
            | WatchFlags::MODIFY
            | WatchFlags::CLOSE_WRITE
            | WatchFlags::DELETE
            | WatchFlags::MOVED_FROM
            | WatchFlags::MOVED_TO
            | WatchFlags::DELETE_SELF
            | WatchFlags::MOVE_SELF
            | WatchFlags::ATTRIB
            | WatchFlags::ONLYDIR
    }

    /// Carry `key`'s `path` to the deepest directory above it that exists:
    /// [`FileWatch::watch`] calls it, and so does the drain whenever a
    /// change may have put a deeper one in place.
    fn carry(&self, state: &mut State, key: &str, path: &str) -> Result<(), WatchError> {
        let file = Path::new(path);
        let Some(anchor) = anchor(file) else {
            return Err(WatchError(format!(
                "no directory of {path} exists to watch"
            )));
        };
        let watched = state
            .dirs
            .iter()
            .find(|(_, dir)| dir.path == anchor)
            .map(|(descriptor, _)| *descriptor);
        let descriptor = if let Some(descriptor) = watched {
            descriptor
        } else {
            let descriptor = rustix::fs::inotify::add_watch(&self.fd, &anchor, Self::flags())
                .map_err(|error| WatchError(format!("{}: {error}", anchor.display())))?;
            state.dirs.insert(
                descriptor,
                Dir {
                    path: anchor.clone(),
                    keys: BTreeSet::new(),
                },
            );
            descriptor
        };
        if let Some(dir) = state.dirs.get_mut(&descriptor) {
            dir.keys.insert(key.to_string());
        }
        let previous = state
            .wanted
            .insert((key.to_string(), path.to_string()), anchor.clone());
        if let Some(previous) = previous
            && previous != anchor
        {
            // The change that moved the watch may have landed in the
            // directory just joined: it is due once more.
            self.release(state, key, &previous);
            state.recheck.insert(key.to_string());
        }
        Ok(())
    }

    /// Stop serving `key` from `dir` when it has moved to another and no
    /// other key of the watch uses it.
    fn release(&self, state: &mut State, key: &str, dir: &Path) {
        let Some((descriptor, _)) = state.dirs.iter_mut().find(|(_, known)| known.path == dir)
        else {
            return;
        };
        let descriptor = *descriptor;
        let unused = state.dirs.get_mut(&descriptor).is_some_and(|known| {
            known.keys.remove(key);
            known.keys.is_empty()
        });
        if unused {
            let _ = rustix::fs::inotify::remove_watch(&self.fd, descriptor);
            state.dirs.remove(&descriptor);
        }
    }

    /// Take every ready event, copying what it says out of the buffer.
    fn read_changes(&self) -> Vec<Change> {
        use rustix::fs::inotify::Reader;
        let mut buffer = [std::mem::MaybeUninit::uninit(); EVENT_BUFFER];
        let mut reader = Reader::new(&self.fd, &mut buffer);
        let mut changes = Vec::new();
        loop {
            match reader.next() {
                Ok(event) => changes.push(Change {
                    descriptor: event.wd(),
                    flags: event.events().bits(),
                    name: event
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned()),
                }),
                Err(_) => return changes,
            }
        }
    }

    /// Whether `name`, an entry of `dir`, is on the way to `file`: the entry
    /// itself, or a directory the rest of the path goes through.
    fn leads_to(dir: &Path, name: &str, file: &Path) -> bool {
        file.strip_prefix(dir)
            .ok()
            .and_then(|relative| relative.components().next())
            .is_some_and(|first| first.as_os_str() == name)
    }

    fn drain_linux(&self) -> Vec<String> {
        use rustix::fs::inotify::ReadFlags;
        let mut state = self.lock();
        let recheck = std::mem::take(&mut state.recheck);
        state.pending.extend(recheck);
        let changes = self.read_changes();
        let mut moved = BTreeSet::new();
        for change in changes {
            if change.flags & ReadFlags::QUEUE_OVERFLOW.bits() != 0 {
                // Events were dropped: every key is due.
                let keys: Vec<String> = state.wanted.keys().map(|(key, _)| key.clone()).collect();
                state.pending.extend(keys);
                continue;
            }
            let Some(dir) = state.dirs.get(&change.descriptor) else {
                continue;
            };
            let anchor = dir.path.clone();
            let keys = dir.keys.clone();
            if change.flags & ReadFlags::IGNORED.bits() != 0 {
                // The directory went: every key it served is due again, and
                // the next watch carries it where it now lives.
                state.dirs.remove(&change.descriptor);
                for key in keys {
                    state.pending.insert(key.clone());
                    moved.insert(key);
                }
                continue;
            }
            for key in keys {
                let interested = state
                    .wanted
                    .iter()
                    .filter(|((owner, _), _)| *owner == key)
                    .any(|((_, path), _)| match change.name.as_deref() {
                        Some(name) => Self::leads_to(&anchor, name, Path::new(path)),
                        None => true,
                    });
                if !interested {
                    continue;
                }
                state.pending.insert(key.clone());
                // A directory may have appeared on the way to the file.
                if change.flags & ReadFlags::ISDIR.bits() != 0
                    || change.flags & ReadFlags::CREATE.bits() != 0
                    || change.flags & ReadFlags::MOVED_TO.bits() != 0
                {
                    moved.insert(key);
                }
            }
        }
        for key in moved {
            let paths: Vec<String> = state
                .wanted
                .keys()
                .filter(|(owner, _)| *owner == key)
                .map(|(_, path)| path.clone())
                .collect();
            for path in paths {
                // One that cannot be carried again keeps its watch where it
                // is: a change is reported, never a silence.
                let _ = self.carry(&mut state, &key, &path);
            }
        }
        std::mem::take(&mut state.pending).into_iter().collect()
    }
}

impl FileWatch for InotifyWatch {
    fn watch(&self, key: &str, path: &str) -> Result<(), WatchError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (key, path);
            Err(WatchError("no change watch on this platform".to_string()))
        }
        #[cfg(target_os = "linux")]
        {
            let mut state = self.lock();
            let current = state
                .wanted
                .get(&(key.to_string(), path.to_string()))
                .cloned();
            if let Some(anchor) = current
                && state.dirs.values().any(|dir| dir.path == anchor)
            {
                return Ok(());
            }
            self.carry(&mut state, key, path)
        }
    }

    fn unwatch(&self, key: &str) {
        let mut state = self.lock();
        let paths: Vec<String> = state
            .wanted
            .keys()
            .filter(|(owner, _)| owner == key)
            .map(|(_, path)| path.clone())
            .collect();
        for path in paths {
            // Nothing is ever watched where there is no adapter.
            #[cfg(not(target_os = "linux"))]
            state.wanted.remove(&(key.to_string(), path));
            #[cfg(target_os = "linux")]
            if let Some(anchor) = state.wanted.remove(&(key.to_string(), path)) {
                self.release(&mut state, key, &anchor);
            }
        }
        state.pending.remove(key);
        state.recheck.remove(key);
    }

    fn drain(&self) -> Vec<String> {
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
        #[cfg(target_os = "linux")]
        {
            self.drain_linux()
        }
    }

    fn wait(&self, timeout: std::time::Duration) -> Result<Option<bool>, WatchError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = timeout;
            Ok(None)
        }
        #[cfg(target_os = "linux")]
        {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};

            let timeout = Timespec {
                tv_sec: i64::try_from(timeout.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: i64::from(timeout.subsec_nanos()),
            };
            let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => Ok(Some(false)),
                Ok(_) if fds[0].revents().contains(PollFlags::IN) => Ok(Some(true)),
                Ok(_) => Err(WatchError("inotify poll: descriptor error".to_string())),
                Err(error) => Err(WatchError(format!("inotify poll: {error}"))),
            }
        }
    }
}

/// The deepest directory above `file` that exists, itself included when it
/// is one.
#[cfg(any(target_os = "linux", test))]
fn anchor(file: &Path) -> Option<PathBuf> {
    let mut candidate = if file.is_dir() {
        file.to_path_buf()
    } else {
        file.parent()?.to_path_buf()
    };
    loop {
        if candidate.is_dir() {
            return Some(candidate);
        }
        if !candidate.pop() {
            return None;
        }
    }
}
