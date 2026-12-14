//! Non-blocking `sd_notify(3)` helper ([`Notify`]) and timed descriptor readiness ([`readable`]).

use std::ffi::OsStr;
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

/// Non-blocking `sd_notify(3)` sender shared across clones; latches `STOPPING=1`.
#[derive(Debug, Clone)]
pub struct Notify {
    manager: Manager,
    stopping: Arc<Mutex<bool>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Manager {
    Off,
    Path(PathBuf),
    Abstract(Vec<u8>),
}

/// Service-manager state notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice<'a> {
    /// `READY=1` with status line.
    Ready(&'a str),
    /// `RELOADING=1`.
    Reloading,
    /// `STOPPING=1` with status line.
    Stopping(&'a str),
}

impl Notify {
    /// Build from `NOTIFY_SOCKET` value (path or `@abstract`).
    pub fn new(value: Option<&OsStr>) -> Self {
        let manager = match value.filter(|v| !v.is_empty()) {
            None => Manager::Off,
            Some(v) => match v.as_bytes().strip_prefix(b"@") {
                Some(name) => Manager::Abstract(name.to_vec()),
                None => Manager::Path(PathBuf::from(v)),
            },
        };
        Self {
            manager,
            stopping: Arc::default(),
        }
    }

    /// Disabled notifier (no `NOTIFY_SOCKET`).
    pub fn off() -> Self {
        Self::new(None)
    }

    /// Send `notice` non-blockingly; suppresses `Ready`/`Reloading` once `Stopping` was sent.
    pub fn tell(&self, notice: Notice<'_>) {
        let mut stopping = self.stopping.lock().unwrap_or_else(PoisonError::into_inner);
        match notice {
            Notice::Stopping(_) => *stopping = true,
            Notice::Ready(_) | Notice::Reloading if *stopping => return,
            Notice::Ready(_) | Notice::Reloading => {}
        }
        let msg = match notice {
            Notice::Ready(s) => format!("READY=1\nSTATUS={}", s.replace(['\n', '\r'], " ")),
            Notice::Reloading => "RELOADING=1".to_string(),
            Notice::Stopping(s) => format!("STOPPING=1\nSTATUS={}", s.replace(['\n', '\r'], " ")),
        };
        let _ = match &self.manager {
            Manager::Off => Ok(()),
            Manager::Path(p) => unwaiting().and_then(|s| s.send_to(msg.as_bytes(), p).map(drop)),
            Manager::Abstract(n) => send_abstract(n, msg.as_bytes()),
        };
    }
}

fn unwaiting() -> io::Result<UnixDatagram> {
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

#[cfg(target_os = "linux")]
fn send_abstract(name: &[u8], message: &[u8]) -> io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
    unwaiting()?.send_to_addr(message, &addr).map(drop)
}

#[cfg(not(target_os = "linux"))]
fn send_abstract(_name: &[u8], _message: &[u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Wait up to `timeout` for `fd` to become readable (`EINTR` returns `Ok(false)`).
pub fn readable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    let timeout =
        Timespec::try_from(timeout).map_err(|_| io::Error::other("a timeout too far away"))?;
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    match poll(&mut fds, Some(&timeout)) {
        Ok(ready) => Ok(ready > 0),
        Err(Errno::INTR) => Ok(false),
        Err(e) => Err(e.into()),
    }
}
