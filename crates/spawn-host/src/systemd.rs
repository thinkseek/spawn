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

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::{UnixDatagram, UnixStream};
    use std::path::PathBuf;
    use std::time::Duration;

    use super::{Manager, Notice, Notify, readable};

    #[test]
    fn notify_socket_names_a_path_an_abstract_name_or_nothing() {
        let manager = |value: Option<&str>| Notify::new(value.map(std::ffi::OsStr::new)).manager;
        assert_eq!(manager(None), Manager::Off);
        assert_eq!(manager(Some("")), Manager::Off);
        assert_eq!(Notify::off().manager, Manager::Off);
        assert_eq!(
            manager(Some("@/org/systemd/notify")),
            Manager::Abstract(b"/org/systemd/notify".to_vec())
        );
        assert_eq!(
            manager(Some("/run/user/1000/systemd/notify")),
            Manager::Path(PathBuf::from("/run/user/1000/systemd/notify"))
        );
    }

    #[test]
    fn a_notice_reaches_the_socket_as_one_datagram_of_key_lines() {
        // Under /tmp: a socket path is at most about 100 bytes.
        let path =
            std::path::Path::new("/tmp").join(format!("spawn-notify-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let manager = UnixDatagram::bind(&path).expect("bind the manager's socket");
        manager
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let notify = Notify::new(Some(path.as_os_str()));
        let said = |notice| {
            notify.tell(notice);
            let mut buf = [0u8; 256];
            let read = manager.recv(&mut buf).expect("a datagram");
            String::from_utf8_lossy(&buf[..read]).into_owned()
        };
        assert_eq!(
            said(Notice::Ready("serving\non 8787")),
            "READY=1\nSTATUS=serving on 8787"
        );
        assert_eq!(said(Notice::Reloading), "RELOADING=1");
        assert_eq!(
            said(Notice::Stopping("draining")),
            "STOPPING=1\nSTATUS=draining"
        );
        let _ = std::fs::remove_file(&path);
        // Nobody listens any more: telling fails nobody.
        notify.tell(Notice::Reloading);
        Notify::off().tell(Notice::Reloading);
    }

    /// A reload that ends during a drain (its thread holds a clone) tells
    /// the manager nothing once `STOPPING=1` was told: the drain's status
    /// stays. A later `STOPPING=1` is still told.
    #[test]
    fn once_stopping_is_told_no_clone_tells_ready_or_reloading() {
        let path =
            std::path::Path::new("/tmp").join(format!("spawn-notify-stop-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let manager = UnixDatagram::bind(&path).expect("bind the manager's socket");
        manager.set_nonblocking(true).expect("nonblocking");
        let notify = Notify::new(Some(path.as_os_str()));
        let reloading = notify.clone();
        let next = || {
            let mut buf = [0u8; 256];
            manager
                .recv(&mut buf)
                .map(|read| String::from_utf8_lossy(&buf[..read]).into_owned())
        };
        reloading.tell(Notice::Reloading);
        assert_eq!(next().expect("before the stop"), "RELOADING=1");
        notify.tell(Notice::Stopping("draining"));
        assert_eq!(next().expect("the stop"), "STOPPING=1\nSTATUS=draining");
        reloading.tell(Notice::Ready("config.reloaded generation=1"));
        reloading.tell(Notice::Reloading);
        notify.tell(Notice::Ready("serving"));
        assert_eq!(
            next().map_err(|error| error.kind()),
            Err(std::io::ErrorKind::WouldBlock),
            "nothing after STOPPING=1"
        );
        reloading.tell(Notice::Stopping("drained"));
        assert_eq!(next().expect("a later stop"), "STOPPING=1\nSTATUS=drained");
        let _ = std::fs::remove_file(&path);
    }

    /// A manager that reads nothing fills its queue: each further notice
    /// fails at once instead of waiting (on Linux a blocking send would wait
    /// once about ten datagrams queue), so it never holds a drain.
    #[test]
    fn a_manager_that_reads_nothing_never_holds_the_unit() {
        let path =
            std::path::Path::new("/tmp").join(format!("spawn-notify-full-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _manager = UnixDatagram::bind(&path).expect("bind the manager's socket");
        let notify = Notify::new(Some(path.as_os_str()));
        let started = std::time::Instant::now();
        for _ in 0..4096 {
            notify.tell(Notice::Ready("serving"));
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "telling a full queue waited {:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn readable_waits_at_most_its_timeout_and_sees_what_arrives() {
        let (mut writer, reader) = UnixStream::pair().expect("pair");
        assert!(!readable(reader.as_fd(), Duration::from_millis(20)).expect("poll"));
        writer.write_all(b"x").expect("write");
        assert!(readable(reader.as_fd(), Duration::from_secs(5)).expect("poll"));
    }
}
