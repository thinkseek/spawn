//! What a long-running unit tells systemd, with no unsafe code and no
//! environment read: [`Notify`] tells the service manager how the unit is
//! (sd_notify(3): `READY=1`, `RELOADING=1`, `STOPPING=1`, `STATUS=`), never
//! waiting on it, and [`readable`] waits at most a while for a descriptor
//! to be read, so an accept loop looks at its stop flag between
//! connections instead of blocking in `accept` for good. The unit's
//! `EnvironmentFile=`, which a SIGHUP reload reads again, is
//! [`crate::env_file`]'s.
//!
//! `spawn serve` (and its `--ipc` core) and `spawn-node-gateway` share
//! them. Each reads its own environment at its boundary (`NOTIFY_SOCKET`,
//! `SPAWN_RELOAD_FILE`) and passes the value in. The listening socket
//! systemd passes a socket-activated unit (`LISTEN_FDS`) is taken by the
//! binaries themselves, beside the rest of their socket code: this crate
//! holds none.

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

/// What a unit tells its service manager ([`Notify::tell`]), shared by its
/// clones: once one has told `STOPPING=1`, none tells `READY=1` or
/// `RELOADING=1` again, so a reload that ends during a drain leaves the
/// manager the drain's status.
#[derive(Debug, Clone)]
pub struct Notify {
    manager: Manager,
    /// Whether `STOPPING=1` was told; held while a notice is sent.
    stopping: Arc<Mutex<bool>>,
}

/// Where the service manager listens for a unit's state: the socket
/// `NOTIFY_SOCKET` names (sd_notify(3)), or nowhere.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Manager {
    /// No `NOTIFY_SOCKET` (a shell, a unit without `NotifyAccess=`): nothing
    /// is told.
    Off,
    /// A socket path.
    Path(PathBuf),
    /// An abstract socket name, written `@name` (Linux only; elsewhere
    /// nothing is told).
    Abstract(Vec<u8>),
}

/// What a unit tells the manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice<'a> {
    /// Serving, at start or once a reload is done: `READY=1` with a status
    /// line.
    Ready(&'a str),
    /// Reading its configuration again: `RELOADING=1`.
    Reloading,
    /// Draining before it exits: `STOPPING=1` with a status line.
    Stopping(&'a str),
}

impl Notify {
    /// The socket `value` (`NOTIFY_SOCKET`'s value, read by the caller)
    /// names.
    pub fn new(value: Option<&OsStr>) -> Self {
        let manager = match value.filter(|value| !value.is_empty()) {
            None => Manager::Off,
            Some(value) => match value.as_bytes().strip_prefix(b"@") {
                Some(name) => Manager::Abstract(name.to_vec()),
                None => Manager::Path(PathBuf::from(value)),
            },
        };
        Self {
            manager,
            stopping: Arc::default(),
        }
    }

    /// Telling nobody (no `NOTIFY_SOCKET`).
    pub fn off() -> Self {
        Self::new(None)
    }

    /// Tell the manager `notice`, unless it is `Ready` or `Reloading` and
    /// `Stopping` was told (by this or a clone): the flag and the send are
    /// under one lock, so nothing but `STOPPING=1` follows it. It never
    /// fails the caller and never waits: the datagram is sent without
    /// blocking, so a manager that does not listen or does not keep up (no
    /// socket, a full queue, `NotifyAccess=` off) leaves the unit as it
    /// is, and nothing here may hold a drain or a reload.
    pub fn tell(&self, notice: Notice<'_>) {
        let mut stopping = self.stopping.lock().unwrap_or_else(PoisonError::into_inner);
        match notice {
            Notice::Stopping(_) => *stopping = true,
            Notice::Ready(_) | Notice::Reloading if *stopping => return,
            Notice::Ready(_) | Notice::Reloading => {}
        }
        let _ = self.manager.send(notice.message().as_bytes());
    }
}

impl Manager {
    fn send(&self, message: &[u8]) -> io::Result<()> {
        match self {
            Self::Off => Ok(()),
            Self::Path(path) => unwaiting()?.send_to(message, path).map(drop),
            Self::Abstract(name) => send_abstract(name, message),
        }
    }
}

/// An unbound datagram socket whose sends never wait (a full queue fails
/// them with `WouldBlock` instead).
fn unwaiting() -> io::Result<UnixDatagram> {
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

impl Notice<'_> {
    /// The datagram sd_notify(3) reads: `KEY=value` lines.
    fn message(self) -> String {
        match self {
            Self::Ready(status) => format!("READY=1\nSTATUS={}", one_line(status)),
            Self::Reloading => "RELOADING=1".to_string(),
            Self::Stopping(status) => format!("STOPPING=1\nSTATUS={}", one_line(status)),
        }
    }
}

/// A status as one line: a line end would start another `KEY=value`.
fn one_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

#[cfg(target_os = "linux")]
fn send_abstract(name: &[u8], message: &[u8]) -> io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    let address = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
    unwaiting()?.send_to_addr(message, &address).map(drop)
}

/// Abstract socket names are Linux's: elsewhere there is nobody to tell.
#[cfg(not(target_os = "linux"))]
fn send_abstract(_name: &[u8], _message: &[u8]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Whether `fd` can be read within `timeout` (for a listener: a connection
/// waits to be accepted). A wait a signal interrupts is "not yet", so the
/// caller looks at its flags and waits again.
pub fn readable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    let timeout =
        Timespec::try_from(timeout).map_err(|_| io::Error::other("a timeout too far away"))?;
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    match poll(&mut fds, Some(&timeout)) {
        Ok(ready) => Ok(ready > 0),
        Err(Errno::INTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}
