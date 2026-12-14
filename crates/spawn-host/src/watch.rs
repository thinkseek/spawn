//! Linux inotify-backed [`FileWatch`] on engine transcript and status files.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
#[cfg(any(target_os = "linux", test))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use spawn_core::port::{FileWatch, WatchError};

#[cfg(target_os = "linux")]
const EVENT_BUFFER: usize = 8192;

/// Single-descriptor platform file-change watch serving all engine keys.
#[derive(Debug)]
pub struct InotifyWatch {
    #[cfg(target_os = "linux")]
    fd: std::os::fd::OwnedFd,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    #[cfg(target_os = "linux")]
    dirs: BTreeMap<i32, Dir>,
    wanted: BTreeMap<(String, String), PathBuf>,
    pending: BTreeSet<String>,
    recheck: BTreeSet<String>,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct Dir {
    path: PathBuf,
    keys: BTreeSet<String>,
}

#[cfg(target_os = "linux")]
struct Change {
    descriptor: i32,
    flags: u32,
    name: Option<String>,
}

impl InotifyWatch {
    /// Create a watch backed by its own inotify descriptor (Linux only).
    #[cfg(target_os = "linux")]
    pub fn new() -> Result<Self, WatchError> {
        use rustix::fs::inotify::{self, CreateFlags};
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
            .map_err(|e| WatchError(format!("inotify_init1: {e}")))?;
        Ok(Self {
            fd,
            state: Mutex::new(State::default()),
        })
    }

    /// Unavailable on non-Linux platforms; callers fall back to polling.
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
    fn flags() -> rustix::fs::inotify::WatchFlags {
        use rustix::fs::inotify::WatchFlags as F;
        F::CREATE
            | F::MODIFY
            | F::CLOSE_WRITE
            | F::DELETE
            | F::MOVED_FROM
            | F::MOVED_TO
            | F::DELETE_SELF
            | F::MOVE_SELF
            | F::ATTRIB
            | F::ONLYDIR
    }

    fn carry(&self, state: &mut State, key: &str, path: &str) -> Result<(), WatchError> {
        let anchor = anchor(Path::new(path))
            .ok_or_else(|| WatchError(format!("no directory of {path} exists to watch")))?;
        let wd = if let Some((&wd, _)) = state.dirs.iter().find(|(_, d)| d.path == anchor) {
            wd
        } else {
            let wd = rustix::fs::inotify::add_watch(&self.fd, &anchor, Self::flags())
                .map_err(|e| WatchError(format!("{}: {e}", anchor.display())))?;
            state.dirs.insert(
                wd,
                Dir {
                    path: anchor.clone(),
                    keys: BTreeSet::new(),
                },
            );
            wd
        };
        if let Some(dir) = state.dirs.get_mut(&wd) {
            dir.keys.insert(key.to_string());
        }
        let prev = state
            .wanted
            .insert((key.to_string(), path.to_string()), anchor.clone());
        if prev.as_ref().is_some_and(|p| *p != anchor) {
            self.release(state, key, prev.as_deref().unwrap_or(Path::new("")));
            state.recheck.insert(key.to_string());
        }
        Ok(())
    }

    fn release(&self, state: &mut State, key: &str, dir: &Path) {
        let Some((&wd, _)) = state.dirs.iter().find(|(_, d)| d.path == dir) else {
            return;
        };
        let unused = state.dirs.get_mut(&wd).is_some_and(|d| {
            d.keys.remove(key);
            d.keys.is_empty()
        });
        if unused {
            let _ = rustix::fs::inotify::remove_watch(&self.fd, wd);
            state.dirs.remove(&wd);
        }
    }

    fn read_changes(&self) -> Vec<Change> {
        let mut buffer = [std::mem::MaybeUninit::uninit(); EVENT_BUFFER];
        let mut reader = rustix::fs::inotify::Reader::new(&self.fd, &mut buffer);
        let mut changes = Vec::new();
        while let Ok(event) = reader.next() {
            changes.push(Change {
                descriptor: event.wd(),
                flags: event.events().bits(),
                name: event.file_name().map(|n| n.to_string_lossy().into_owned()),
            });
        }
        changes
    }

    fn leads_to(dir: &Path, name: &str, file: &Path) -> bool {
        file.strip_prefix(dir)
            .ok()
            .and_then(|rel| rel.components().next())
            .is_some_and(|first| first.as_os_str() == name)
    }

    fn drain_linux(&self) -> Vec<String> {
        use rustix::fs::inotify::ReadFlags as R;
        let mut state = self.lock();
        let recheck = std::mem::take(&mut state.recheck);
        state.pending.extend(recheck);
        let mut moved = BTreeSet::new();
        for change in self.read_changes() {
            if change.flags & R::QUEUE_OVERFLOW.bits() != 0 {
                let keys: Vec<String> = state.wanted.keys().map(|(k, _)| k.clone()).collect();
                state.pending.extend(keys);
                continue;
            }
            let Some(dir) = state.dirs.get(&change.descriptor) else {
                continue;
            };
            let (anchor, keys) = (dir.path.clone(), dir.keys.clone());
            if change.flags & R::IGNORED.bits() != 0 {
                state.dirs.remove(&change.descriptor);
                for key in keys {
                    state.pending.insert(key.clone());
                    moved.insert(key);
                }
                continue;
            }
            let dir_changed =
                change.flags & (R::ISDIR.bits() | R::CREATE.bits() | R::MOVED_TO.bits()) != 0;
            for key in keys {
                let interested =
                    state
                        .wanted
                        .keys()
                        .filter(|(owner, _)| *owner == key)
                        .any(|(_, path)| {
                            change
                                .name
                                .as_deref()
                                .is_none_or(|name| Self::leads_to(&anchor, name, Path::new(path)))
                        });
                if interested {
                    state.pending.insert(key.clone());
                    if dir_changed {
                        moved.insert(key);
                    }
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
            if let Some(anchor) = state.wanted.get(&(key.to_string(), path.to_string()))
                && state.dirs.values().any(|dir| dir.path == *anchor)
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
            let removed = state.wanted.remove(&(key.to_string(), path));
            #[cfg(target_os = "linux")]
            if let Some(anchor) = removed {
                self.release(&mut state, key, &anchor);
            }
            #[cfg(not(target_os = "linux"))]
            let _ = removed;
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
                Err(e) => Err(WatchError(format!("inotify poll: {e}"))),
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn anchor(file: &Path) -> Option<PathBuf> {
    let mut candidate = if file.is_dir() {
        file.to_path_buf()
    } else {
        file.parent()?.to_path_buf()
    };
    while !candidate.is_dir() {
        if !candidate.pop() {
            return None;
        }
    }
    Some(candidate)
}
