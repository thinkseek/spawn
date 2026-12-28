//! Shared OS-level terminal host support: environment scrubbing, private
//! launch files, process-tree cleanup, and workspace/transcript file I/O.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use spawn_core::id::{TerminalName, WorkspaceId};
use spawn_core::port::{LIST_DIRS_LIMIT, Launch, READ_LIMIT, TerminalError, TerminalServer};

use crate::process::ProcessId;

/// Environment inputs for terminal hosts ([`crate::HerdrCoreHost`],
/// [`crate::HerdrPool`]), injected at startup from the host configuration boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalHostEnv {
    /// User home directory (`$HOME`), used for XDG defaults and straggler-sweep safety.
    pub home: Option<PathBuf>,
    /// `$XDG_STATE_HOME` override for `herdr-core` state directories.
    pub xdg_state_home: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME` override for `herdr-core` config directories.
    pub xdg_config_home: Option<PathBuf>,
    /// `$XDG_RUNTIME_DIR` override for sockets and terminal state records.
    pub xdg_runtime_dir: Option<PathBuf>,
    /// Fixed base under which `herdr-core` places its socket tree (`<base>/hcr`),
    /// state (`<base>/hcs`), and config (`<base>/hcc`) to stay under `sun_path` limits.
    pub runtime_base: Option<PathBuf>,
    /// Parent environment variable keys matching controller scrub rules to strip from
    /// spawned terminal daemon child processes.
    pub scrubbed_env_keys: Vec<OsString>,
}

impl TerminalHostEnv {
    /// Filter `keys` down to those matching the private `scrub` rules so
    /// spawned terminal daemons never inherit controller secrets, `SPAWN_*`,
    /// `HERDR_*`, or `HC_*`.
    #[must_use]
    pub fn collect_scrubbed_keys(keys: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
        let mut out: Vec<OsString> = keys.into_iter().filter(|name| scrub(name)).collect();
        out.sort();
        out.dedup();
        out
    }
}

const SCRUBBED: [&str; 2] = ["PGPASSWORD", "TYPESAFE_API_KEY"];
const STATIC_HERDR_SCRUBBED: [&str; 6] = [
    "PGPASSWORD",
    "TYPESAFE_API_KEY",
    "HERDR_SOCKET_PATH",
    "HERDR_SESSION",
    "HC_SOCKET",
    "HC_SESSION",
];

pub(crate) const HANGUP_WAIT: Duration = Duration::from_secs(5);
pub(crate) const KILL_WAIT: Duration = Duration::from_secs(2);
const GONE_POLL: Duration = Duration::from_millis(20);
pub(crate) const LAUNCH: &str = "launch";

pub(crate) fn remove_scrubbed_env(command: &mut Command, host_env: &TerminalHostEnv) {
    for key in STATIC_HERDR_SCRUBBED {
        command.env_remove(key);
    }
    for key in &host_env.scrubbed_env_keys {
        command.env_remove(key);
    }
}

pub(crate) fn scrub(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| {
        n.starts_with("SPAWN_")
            || n.starts_with("HERDR_")
            || n.starts_with("HC_")
            || SCRUBBED.contains(&n)
    })
}

pub(crate) fn valid_session(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "default"
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

pub(crate) fn launch_script(launch: &Launch) -> Result<String, TerminalError> {
    let mut words = Vec::with_capacity(1 + launch.arguments.len());
    words.push(launch.program.clone());
    words.extend(launch.arguments.iter().cloned());
    Ok(format!(
        "printf '\\033[H\\033[2J\\033[3J'\nset -a\n{}set +a\nrm -f -- \"$0\"\nexec {}\n",
        environment_text(&launch.environment)?,
        spawn_core::shell::shell_join(&words),
    ))
}

pub(crate) fn no_listener(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

pub(crate) fn private(path: &Path) -> Result<(), TerminalError> {
    if crate::process::private_to_us(path) {
        Ok(())
    } else {
        Err(TerminalError(format!(
            "{} is not a directory only this user may enter",
            path.display()
        )))
    }
}

pub(crate) fn proc_stat_after_comm(stat: &str) -> Option<&str> {
    stat.get(stat.rfind(')')? + 1..)
}

#[cfg(target_os = "linux")]
pub(crate) fn boot_time_seconds() -> Option<i64> {
    static BOOT_TIME_SECS: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    if let Some(&boot) = BOOT_TIME_SECS.get() {
        return Some(boot);
    }
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let boot: i64 = stat
        .lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    let _ = BOOT_TIME_SECS.set(boot);
    Some(boot)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn boot_time_seconds() -> Option<i64> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn clock_ticks_per_second() -> u64 {
    static HZ: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *HZ.get_or_init(|| rustix::param::clock_ticks_per_second().max(1))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn clock_ticks_per_second() -> u64 {
    100
}

#[cfg(target_os = "linux")]
pub(crate) fn peer_server(stream: &std::os::unix::net::UnixStream) -> Option<TerminalServer> {
    let peer = rustix::net::sockopt::socket_peercred(stream).ok()?;
    if peer.uid.as_raw() != crate::process::current_uid() {
        return None;
    }
    let pid = u32::try_from(peer.pid.as_raw_nonzero().get()).ok()?;
    let ticks = crate::process::start_time(pid)?;
    let boot = boot_time_seconds()?;
    let after = i64::try_from(ticks.saturating_mul(1000) / clock_ticks_per_second()).ok()?;
    Some(TerminalServer {
        pid,
        started_at_ms: boot.checked_mul(1000)?.checked_add(after)?,
    })
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn peer_server(_stream: &std::os::unix::net::UnixStream) -> Option<TerminalServer> {
    None
}

pub(crate) fn signal_sessions(leaders: &[ProcessId], signal: rustix::process::Signal) {
    let uid = crate::process::current_uid();
    for member in session_members(leaders) {
        signal_session_member(member, uid, signal);
    }
}

fn proc_owned_by(pid: u32, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(format!("/proc/{pid}")).is_ok_and(|meta| meta.uid() == uid)
}

#[cfg(target_os = "linux")]
fn signal_session_member(member: ProcessId, uid: u32, signal: rustix::process::Signal) {
    let Some(raw) = rustix::process::Pid::from_raw(member.pid.cast_signed()) else {
        return;
    };
    let Ok(pidfd) = rustix::process::pidfd_open(raw, rustix::process::PidfdFlags::empty()) else {
        return;
    };
    if proc_owned_by(member.pid, uid)
        && crate::process::start_time(member.pid) == Some(member.start)
    {
        let _ = rustix::process::pidfd_send_signal(&pidfd, signal);
    }
}

#[cfg(not(target_os = "linux"))]
fn signal_session_member(member: ProcessId, uid: u32, signal: rustix::process::Signal) {
    if let Some(pid) = rustix::process::Pid::from_raw(member.pid.cast_signed())
        && proc_owned_by(member.pid, uid)
        && crate::process::start_time(member.pid) == Some(member.start)
    {
        let _ = rustix::process::kill_process(pid, signal);
    }
}

pub(crate) fn wait_sessions_gone(
    terminal: &TerminalName,
    leaders: &[ProcessId],
    waits: (Duration, Duration),
    closed_by: &str,
) -> Result<(), TerminalError> {
    let (hangup, kill) = waits;
    if until_gone(leaders, hangup).is_empty() {
        return Ok(());
    }
    signal_sessions(leaders, rustix::process::Signal::KILL);
    let left = until_gone(leaders, kill);
    if left.is_empty() {
        return Ok(());
    }
    Err(TerminalError(format!(
        "{} process(es) of {terminal}'s runner outlived {closed_by} and SIGKILL: {left:?}",
        left.len()
    )))
}

pub(crate) fn end_stragglers(
    directory: &str,
    waits: (Duration, Duration),
    home_dir: Option<&Path>,
) -> Result<(), TerminalError> {
    let directory = Path::new(directory);
    if !sweepable(directory, home_dir) {
        return Ok(());
    }
    for (signal, wait) in [
        (rustix::process::Signal::TERM, waits.0),
        (rustix::process::Signal::KILL, waits.1),
    ] {
        let found = stragglers_beneath(directory);
        if found.is_empty() {
            return Ok(());
        }
        for &pid in &found {
            signal_beneath(pid, directory, signal);
        }
        let deadline = Instant::now() + wait;
        while !stragglers_beneath(directory).is_empty() && Instant::now() < deadline {
            std::thread::sleep(GONE_POLL);
        }
    }
    let left = stragglers_beneath(directory);
    if left.is_empty() {
        return Ok(());
    }
    Err(TerminalError(format!(
        "{} process(es) left beneath {} outlived SIGTERM and SIGKILL: {left:?}",
        left.len(),
        directory.display()
    )))
}

fn sweepable(directory: &Path, home_dir: Option<&Path>) -> bool {
    use std::path::Component;
    if !directory.is_absolute()
        || directory
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
            < 3
        || directory
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    [
        std::env::current_dir().ok(),
        home_dir.map(Path::to_path_buf),
        crate::home::Home::of_account().path,
        Some(std::env::temp_dir()),
    ]
    .into_iter()
    .flatten()
    .all(|shared| !shared.starts_with(directory))
}

fn scan_proc_pids(mut pred: impl FnMut(u32) -> bool) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found: Vec<u32> = entries
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| pred(pid))
        .collect();
    found.sort_unstable();
    found
}

fn read_proc_state_session(pid: u32) -> Option<(char, u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = proc_stat_after_comm(&stat)?.split_whitespace().collect();
    Some((
        fields.first()?.chars().next()?,
        fields.get(3)?.parse().ok()?,
        fields.get(19)?.parse().ok()?,
    ))
}

fn stragglers_beneath(directory: &Path) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let uid = crate::process::current_uid();
    let own = std::process::id();
    scan_proc_pids(|pid| {
        pid != own
            && std::fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == uid)
            && read_proc_state_session(pid).is_some_and(|(state, _, _)| state != 'Z')
            && cwd_beneath(pid, directory)
    })
}

fn cwd_beneath(pid: u32, directory: &Path) -> bool {
    std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd.starts_with(directory))
}

#[cfg(target_os = "linux")]
fn signal_beneath(pid: u32, directory: &Path, signal: rustix::process::Signal) {
    // Open pidfd first, then re-verify cwd so a reused PID is never signalled.
    let Some(raw) = rustix::process::Pid::from_raw(pid.cast_signed()) else {
        return;
    };
    let Ok(pidfd) = rustix::process::pidfd_open(raw, rustix::process::PidfdFlags::empty()) else {
        return;
    };
    if cwd_beneath(pid, directory) {
        let _ = rustix::process::pidfd_send_signal(&pidfd, signal);
    }
}

#[cfg(not(target_os = "linux"))]
fn signal_beneath(_pid: u32, _directory: &Path, _signal: rustix::process::Signal) {}

fn until_gone(leaders: &[ProcessId], limit: Duration) -> Vec<ProcessId> {
    let deadline = Instant::now() + limit;
    loop {
        let left = session_members(leaders);
        if left.is_empty() || Instant::now() >= deadline {
            return left;
        }
        std::thread::sleep(GONE_POLL);
    }
}

fn session_members(leaders: &[ProcessId]) -> Vec<ProcessId> {
    if leaders.is_empty() {
        return Vec::new();
    }
    let uid = crate::process::current_uid();
    let mut found = Vec::new();
    scan_proc_pids(|pid| {
        let Some((state, sess, start)) = read_proc_state_session(pid) else {
            return false;
        };
        let keep = state != 'Z'
            && proc_owned_by(pid, uid)
            && leaders
                .iter()
                .any(|leader| leader.pid == sess && leader.start != 0 && start >= leader.start);
        if keep {
            found.push(ProcessId { pid, start });
        }
        keep
    });
    found
}

pub(crate) fn environment_text(environment: &[(String, String)]) -> Result<String, TerminalError> {
    let mut text = String::new();
    for (key, value) in environment {
        let ok = key
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !ok {
            return Err(TerminalError(format!(
                "{key} is not an environment variable name"
            )));
        }
        text.push_str(key);
        text.push('=');
        text.push_str(&spawn_core::shell::shell_quote(value));
        text.push('\n');
    }
    Ok(text)
}

pub(crate) fn write_private(
    directory: &Path,
    terminal: &TerminalName,
    kind: &str,
    extension: &str,
    what: &str,
    text: &str,
) -> Result<PathBuf, TerminalError> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path = directory.join(format!(
        "spawn-{kind}-{}-{}-{nanos}.{extension}",
        terminal.as_str(),
        std::process::id()
    ));
    let failed = |err: std::io::Error| TerminalError(format!("write {what} of {terminal}: {err}"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(failed)?;
    if let Err(err) = file.write_all(text.as_bytes()) {
        let _ = std::fs::remove_file(&path);
        return Err(failed(err));
    }
    Ok(path)
}

enum OpenedTarget {
    File { file: std::fs::File, shown: String },
    Missing,
}

fn open_file_for_read(
    beneath: Option<&crate::beneath::Beneath>,
    workspace: &WorkspaceId,
    path: &str,
) -> Result<OpenedTarget, TerminalError> {
    if let Some(beneath) = beneath
        && let Some(relative) = beneath.relative(Path::new(path))
    {
        return Ok(match beneath.open_read(relative).map_err(TerminalError)? {
            Some(file) => OpenedTarget::File {
                file,
                shown: beneath.root().join(relative).display().to_string(),
            },
            None => OpenedTarget::Missing,
        });
    }
    let top = workspace.path().trim_end_matches('/');
    if let Some(relative) = path.strip_prefix(top).and_then(|r| r.strip_prefix('/'))
        && !top.is_empty()
    {
        let shown = format!("{top}/{relative}");
        let opened = crate::agent_files::open_regular(
            Path::new(top),
            &crate::tree_path::TreePath::from(relative),
        )
        .map_err(|err| TerminalError(format!("open {shown}: {err}")))?;
        return Ok(match opened {
            Some(crate::agent_files::Opened { file, .. }) => OpenedTarget::File { file, shown },
            None => OpenedTarget::Missing,
        });
    }
    let open_regular_local = |candidate: &Path| -> Result<Option<OpenedTarget>, TerminalError> {
        let shown = candidate.display().to_string();
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(candidate)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(TerminalError(format!("open {shown}: {err}"))),
        };
        if !file
            .metadata()
            .map_err(|err| TerminalError(format!("stat {shown}: {err}")))?
            .is_file()
        {
            return Err(TerminalError(format!("{shown} is not a regular file")));
        }
        Ok(Some(OpenedTarget::File { file, shown }))
    };
    if let Some(opened) = open_regular_local(Path::new(path))? {
        return Ok(opened);
    }
    if let Some(resolved) = resolve_nested_engine_transcript(Path::new(path))
        && let Some(opened) = open_regular_local(&resolved)?
    {
        return Ok(opened);
    }
    Ok(OpenedTarget::Missing)
}

fn resolve_nested_engine_transcript(path: &Path) -> Option<PathBuf> {
    let file_name = path.file_name()?.to_str()?;
    let native = file_name.strip_suffix(".jsonl")?;
    let parent = path.parent()?;
    if parent.file_name().and_then(|n| n.to_str()) == Some("sessions") {
        return find_matching_regular(parent, 4, &|name| {
            spawn_core::driver_codex::is_codex_rollout_filename(name, native)
        });
    }
    if parent.file_name().and_then(|n| n.to_str()) == Some("chats")
        && let Some(tmp_dir) = parent.parent()
        && tmp_dir.file_name().and_then(|n| n.to_str()) == Some("tmp")
    {
        return find_matching_regular(tmp_dir, 3, &|name| {
            spawn_core::driver_gemini::is_gemini_chat_filename(name, native)
        });
    }
    None
}

fn find_matching_regular(
    dir: &Path,
    depth_left: usize,
    predicate: &dyn Fn(&str) -> bool,
) -> Option<PathBuf> {
    if depth_left == 0 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let p = entry.path();
        if ft.is_file() {
            if let Some(name) = entry.file_name().to_str()
                && predicate(name)
            {
                return Some(p);
            }
        } else if ft.is_dir()
            && let Some(found) = find_matching_regular(&p, depth_left - 1, predicate)
        {
            return Some(found);
        }
    }
    None
}

pub(crate) fn read_from_files(
    beneath: Option<&crate::beneath::Beneath>,
    workspace: &WorkspaceId,
    path: &str,
    offset: u64,
) -> Result<Option<Vec<u8>>, TerminalError> {
    use std::io::{Read, Seek, SeekFrom};
    let OpenedTarget::File { mut file, shown } = open_file_for_read(beneath, workspace, path)?
    else {
        return Ok(None);
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let cap = usize::try_from(len.saturating_sub(offset).min(READ_LIMIT as u64)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.seek(SeekFrom::Start(offset))
        .and_then(|_| (&mut file).take(READ_LIMIT as u64).read_to_end(&mut bytes))
        .map_err(|err| TerminalError(format!("read {shown}: {err}")))?;
    Ok(Some(bytes))
}

pub(crate) fn file_length_files(
    beneath: Option<&crate::beneath::Beneath>,
    workspace: &WorkspaceId,
    path: &str,
) -> Result<Option<u64>, TerminalError> {
    let OpenedTarget::File { file, shown } = open_file_for_read(beneath, workspace, path)? else {
        return Ok(None);
    };
    let len = file
        .metadata()
        .map_err(|err| TerminalError(format!("stat {shown}: {err}")))?
        .len();
    Ok(Some(len))
}

pub(crate) fn write_new_file(
    beneath: Option<&crate::beneath::Beneath>,
    path: &str,
    bytes: &[u8],
) -> Result<bool, TerminalError> {
    if let Some(beneath) = beneath
        && let Some(relative) = beneath.relative(Path::new(path))
    {
        return beneath.write_new(relative, bytes).map_err(TerminalError);
    }
    write_local(path, bytes)
}

pub(crate) fn replace_grown_file(
    beneath: Option<&crate::beneath::Beneath>,
    path: &str,
    bytes: &[u8],
    current: &[u8],
) -> Result<bool, TerminalError> {
    if let Some(beneath) = beneath
        && let Some(relative) = beneath.relative(Path::new(path))
    {
        return beneath
            .replace_grown(relative, bytes, current)
            .map_err(TerminalError);
    }
    replace_local(path, bytes, current)
}

fn write_durable_temp(
    parent: &Path,
    name: &std::ffi::OsStr,
    tag: &str,
    perms: Option<&std::fs::Permissions>,
    bytes: &[u8],
) -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut last_exists = None;
    for _ in 0..16 {
        let temp = parent.join(format!(
            ".{}.spawn-{tag}-{}-{}",
            name.to_string_lossy(),
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        if let Some(p) = perms {
            opts.mode(p.mode() & 0o7777);
        }
        match opts.open(&temp) {
            Ok(mut file) => {
                let res = (|| {
                    file.write_all(bytes)?;
                    if let Some(p) = perms {
                        file.set_permissions(p.clone())?;
                    }
                    file.sync_all()
                })();
                if let Err(err) = res {
                    let _ = std::fs::remove_file(&temp);
                    return Err(err);
                }
                return Ok(temp);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_exists = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_exists.unwrap_or_else(|| std::io::Error::other("temporary name exhausted")))
}

fn replace_local(path: &str, bytes: &[u8], current: &[u8]) -> Result<bool, TerminalError> {
    let failed = |what: &str, err: std::io::Error| TerminalError(format!("{what} {path}: {err}"));
    if bytes.len() < current.len() {
        return Err(TerminalError(format!(
            "replacing {path} would shorten it: {} bytes for {}",
            bytes.len(),
            current.len()
        )));
    }
    let target = Path::new(path);
    let metadata = match target.symlink_metadata() {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(failed("inspect", err)),
    };
    if !metadata.is_file() {
        return Err(TerminalError(format!("{path} is not a regular file")));
    }
    if std::fs::read(target).map_err(|err| failed("read", err))? != current {
        return Ok(false);
    }
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(TerminalError(format!("{path} names no file")));
    };
    let temp = write_durable_temp(
        parent,
        name,
        "replace",
        Some(&metadata.permissions()),
        bytes,
    )
    .map_err(|err| failed("replace", err))?;
    match std::fs::rename(&temp, target).and_then(|()| std::fs::File::open(parent)?.sync_all()) {
        Ok(()) => Ok(true),
        Err(err) => {
            let _ = std::fs::remove_file(&temp);
            Err(failed("replace", err))
        }
    }
}

fn write_local(path: &str, bytes: &[u8]) -> Result<bool, TerminalError> {
    let target = Path::new(path);
    if target.symlink_metadata().is_ok() {
        return Ok(false);
    }
    let failed = |what: &str, err: std::io::Error| TerminalError(format!("{what} {path}: {err}"));
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(TerminalError(format!("{path} names no file")));
    };
    std::fs::create_dir_all(parent).map_err(|err| failed("create the directory of", err))?;
    let temp = write_durable_temp(parent, name, "write", None, bytes)
        .map_err(|err| failed("write", err))?;
    let linked = std::fs::hard_link(&temp, target);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(failed("write", err)),
    }
}

pub(crate) fn list_dirs_files(
    beneath: Option<&crate::beneath::Beneath>,
    dir: &str,
) -> Result<Vec<String>, TerminalError> {
    list_dirs_files_up_to(beneath, dir, LIST_DIRS_LIMIT)
}

pub(crate) fn list_dirs_files_up_to(
    beneath: Option<&crate::beneath::Beneath>,
    dir: &str,
    limit: usize,
) -> Result<Vec<String>, TerminalError> {
    use rustix::fs::{Mode, OFlags};
    if let Some(beneath) = beneath
        && let Some(relative) = beneath.relative(Path::new(dir))
    {
        let Some(opened) = beneath.open_dir(relative).map_err(TerminalError)? else {
            return Ok(Vec::new());
        };
        return newest_dirs(opened.descriptor(), dir, limit);
    }
    let fd = match rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(Vec::new()),
        Err(errno) => return Err(TerminalError(format!("open {dir}: {errno}"))),
    };
    newest_dirs(&fd, dir, limit)
}

fn newest_dirs(
    fd: &std::os::fd::OwnedFd,
    shown: &str,
    limit: usize,
) -> Result<Vec<String>, TerminalError> {
    use rustix::fs::{AtFlags, FileType};
    let mut entries = rustix::fs::Dir::read_from(fd)
        .map_err(|errno| TerminalError(format!("list {shown}: {errno}")))?;
    let mut found: Vec<((i64, i64), String)> = Vec::new();
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(|errno| TerminalError(format!("list {shown}: {errno}")))?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            continue;
        }
        let Ok(stat) = rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            continue;
        }
        #[allow(clippy::useless_conversion)]
        let modified = (
            i64::from(stat.st_mtime),
            i64::try_from(stat.st_mtime_nsec).unwrap_or(0),
        );
        found.push((modified, name.to_string()));
    }
    found.sort_by(|(a, a_name), (b, b_name)| b.cmp(a).then_with(|| a_name.cmp(b_name)));
    found.truncate(limit);
    Ok(found.into_iter().map(|(_, name)| name).collect())
}

macro_rules! fwd_methods {
    ($self:ident, $target:expr => $(fn $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(
            fn $name(&$self, $($arg: $ty),*) -> $ret {
                $target.$name($($arg),*)
            }
        )*
    };
}

macro_rules! delegate_terminal_host_terminal_ops {
    (|$self:ident, $term:ident| $target:expr) => {
        fn start(&$self, launch: &spawn_core::port::Launch) -> Result<(), TerminalError> {
            let $term = &launch.terminal;
            $target.start(launch)
        }
        crate::terminal_support::fwd_methods!($self, $target =>
            fn stage_text($term: &TerminalName, w: &WorkspaceId, t: &str) -> Result<(), TerminalError>;
            fn submit_staged($term: &TerminalName, w: &WorkspaceId) -> Result<(), TerminalError>;
            fn submit_text($term: &TerminalName, w: &WorkspaceId, t: &str) -> Result<(), TerminalError>;
            fn send_keys($term: &TerminalName, w: &WorkspaceId, k: &[&str]) -> Result<(), TerminalError>;
            fn capture_snapshot($term: &TerminalName, w: &WorkspaceId) -> Result<Option<spawn_core::tui::TuiSnapshot>, TerminalError>;
            fn send_key_chords($term: &TerminalName, w: &WorkspaceId, k: &spawn_core::tui::KeyChordSequence, g: Option<spawn_core::port::KeyGuard>) -> Result<(), spawn_core::port::KeySendError>;
            fn is_alive($term: &TerminalName, w: &WorkspaceId) -> Result<bool, TerminalError>;
            fn runner($term: &TerminalName, w: &WorkspaceId) -> Result<spawn_core::port::Runner, TerminalError>;
            fn capture_tail($term: &TerminalName, w: &WorkspaceId, l: usize) -> Result<String, TerminalError>;
            fn terminate($term: &TerminalName, w: &WorkspaceId) -> Result<(), TerminalError>;
            fn agent($term: &TerminalName, w: &WorkspaceId) -> Result<Option<spawn_core::port::AgentReading>, TerminalError>;
        );
    };
}

macro_rules! delegate_terminal_host_file_ops {
    (|$self:ident| $target:expr) => {
        crate::terminal_support::fwd_methods!($self, $target =>
            fn read_from(w: &WorkspaceId, p: &str, o: u64) -> Result<Option<Vec<u8>>, TerminalError>;
            fn file_length(w: &WorkspaceId, p: &str) -> Result<Option<u64>, TerminalError>;
            fn list_dirs(w: &WorkspaceId, d: &str) -> Result<Vec<String>, TerminalError>;
            fn list_dirs_up_to(w: &WorkspaceId, d: &str, l: usize) -> Result<Vec<String>, TerminalError>;
            fn write_new(w: &WorkspaceId, p: &str, b: &[u8]) -> Result<bool, TerminalError>;
            fn replace_grown(w: &WorkspaceId, p: &str, b: &[u8], c: &[u8]) -> Result<bool, TerminalError>;
        );
    };
}

pub(crate) use {
    delegate_terminal_host_file_ops, delegate_terminal_host_terminal_ops, fwd_methods,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_nested_codex_and_gemini_transcripts() {
        let base = std::env::temp_dir().join(format!("spawn-nested-tr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let codex_dir = base.join("codex/sessions/2026/12/22");
        let gemini_dir = base.join("gemini/tmp/projhash/chats");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::create_dir_all(&gemini_dir).unwrap();

        let codex_file = codex_dir.join("rollout-2026-12-22T01-02-03-abc12345.jsonl");
        let gemini_file = gemini_dir.join("session-2026-12-22-deadbeef.jsonl");
        std::fs::write(&codex_file, b"codex-raw\n").unwrap();
        std::fs::write(&gemini_file, b"gemini-raw\n").unwrap();

        let ws = WorkspaceId::new("local:/nonexistent-ws").unwrap();
        let codex_flat = base.join("codex/sessions/abc12345.jsonl");
        let got_codex = read_from_files(None, &ws, codex_flat.to_str().unwrap(), 0)
            .unwrap()
            .unwrap();
        assert_eq!(got_codex, b"codex-raw\n");
        assert_eq!(
            file_length_files(None, &ws, codex_flat.to_str().unwrap()).unwrap(),
            Some(10)
        );

        let gemini_flat = base.join("gemini/tmp/chats/deadbeef9999.jsonl");
        let got_gemini = read_from_files(None, &ws, gemini_flat.to_str().unwrap(), 0)
            .unwrap()
            .unwrap();
        assert_eq!(got_gemini, b"gemini-raw\n");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn session_members_verify_uid_and_leader_start() {
        let me = std::process::id();
        let stat = std::fs::read_to_string(format!("/proc/{me}/stat")).unwrap();
        let session: u32 = proc_stat_after_comm(&stat)
            .unwrap()
            .split_whitespace()
            .nth(3)
            .unwrap()
            .parse()
            .unwrap();
        assert!(!proc_owned_by(
            me,
            crate::process::current_uid().wrapping_add(1)
        ));
        assert!(proc_owned_by(me, crate::process::current_uid()));
        let zero = ProcessId {
            pid: session,
            start: 0,
        };
        assert!(session_members(&[zero]).is_empty());
        let future = ProcessId {
            pid: session,
            start: u64::MAX,
        };
        assert!(session_members(&[future]).is_empty());
        let current = ProcessId {
            pid: session,
            start: 1,
        };
        let members = session_members(&[current]);
        assert!(members.iter().any(|member| member.pid == me));
        assert!(members.iter().all(|member| member.start >= 1));
    }
}
