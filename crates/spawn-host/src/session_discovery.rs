//! Zero-hardcoded native agent session auto-discovery & bounded tail reading.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use spawn_core::agent_events::{
    AgentEngine, DiscoveryConfidence, SessionAttachment, SessionDiscoveryMethod,
    SessionDiscoveryStatus, SessionFileFormat, SniffedSessionMeta, sniff_session_metadata,
};

use crate::herdr_witness::ProcSnapshot;
use crate::process::stat_after_comm;
use crate::terminal_support::{boot_time_seconds, clock_ticks_per_second};

const MAX_SCAN_DEPTH: usize = 8;
const MAX_SCAN_FILES: usize = 400;
const SNIFF_HEAD_BYTES: usize = 256 * 1024;
const SNIFF_HEAD_LINES: usize = 48;
/// Hard upper bound (`2 MiB`) for bounded session tail reads.
pub const MAX_SESSION_READ_BYTES: usize = 2 * 1024 * 1024;
const START_MTIME_SLACK: Duration = Duration::from_secs(5);
const POSITIVE_CACHE_TTL: Duration = Duration::from_secs(15);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_CACHE_ENTRIES: usize = 256;

/// Allowlisted non-secret path env keys inspected from target `/proc/<pid>/environ`.
const ALLOWED_ENV_DIR_KEYS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "OPENCODE_HOME",
    "GEMINI_CLI_HOME",
    "SPAWN_AGY_HOME",
    "HOME",
];
const IGNORED_PATH_PREFIXES: &[&str] = &[
    "/dev/", "/proc/", "/sys/", "/usr/", "/lib/", "/lib64/", "/etc/", "/run/",
];
const IGNORED_DIR_COMPONENTS: &[&str] =
    &[".git", "node_modules", "target", ".cargo", ".pnpm-store"];
const IGNORED_FILE_NAMES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "tsconfig.json",
    "jsconfig.json",
    "settings.json",
    "settings.local.json",
    "config.json",
    "auth.json",
    ".claude.json",
    "Cargo.toml",
    "Cargo.lock",
];

/// Rich session discovery outcome including explicit diagnostics and file metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDiscoveryOutcome {
    /// Verified session log attachment if discovered.
    pub attachment: Option<SessionAttachment>,
    /// Closed diagnostic status describing attachment or miss reason.
    pub status: SessionDiscoveryStatus,
    /// Size in bytes of the attached session file when stat succeeded.
    pub file_bytes: Option<u64>,
    /// Modification time of the attached session file in UTC milliseconds when stat succeeded.
    pub file_mtime_ms: Option<i64>,
}

#[derive(Clone)]
struct CachedDiscoveryEntry {
    engine_hint: Option<String>,
    cached_at: Instant,
    outcome: SessionDiscoveryOutcome,
}

static SESSION_CACHE: OnceLock<Mutex<BTreeMap<(u32, u64), CachedDiscoveryEntry>>> = OnceLock::new();

fn lock_cache() -> std::sync::MutexGuard<'static, BTreeMap<(u32, u64), CachedDiscoveryEntry>> {
    SESSION_CACHE
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[must_use]
pub(crate) fn discover_session_cached_in(
    snapshot: &ProcSnapshot,
    leader_pid: u32,
    engine_hint: Option<&AgentEngine>,
    explicit_roots: &[PathBuf],
    allow_negative_cache: bool,
) -> SessionDiscoveryOutcome {
    let hint_key = engine_hint.map(|e| e.as_str().to_string());
    let (_, start_ticks) = read_proc_start_time_and_ticks(leader_pid);
    if explicit_roots.is_empty()
        && let Some(ticks) = start_ticks
        && let Some(hit) =
            try_cached_discovery(leader_pid, ticks, hint_key.as_deref(), allow_negative_cache)
    {
        return hit;
    }
    let outcome =
        discover_session_in_pids(&snapshot.tree_pids(leader_pid), engine_hint, explicit_roots);
    if explicit_roots.is_empty()
        && let Some(ticks) = start_ticks
    {
        store_cached_discovery(leader_pid, ticks, hint_key, &outcome);
    }
    outcome
}

fn try_cached_discovery(
    pid: u32,
    start_ticks: u64,
    hint_key: Option<&str>,
    allow_negative_cache: bool,
) -> Option<SessionDiscoveryOutcome> {
    let mut cache = lock_cache();
    let entry = cache.get(&(pid, start_ticks))?.clone();
    if entry.engine_hint.as_deref() != hint_key {
        cache.remove(&(pid, start_ticks));
        return None;
    }
    let age = entry.cached_at.elapsed();
    if let Some(att) = entry.outcome.attachment {
        if age < POSITIVE_CACHE_TTL && regular_nonempty_meta(Path::new(&att.path)).is_some() {
            return Some(attached_outcome(att));
        }
        cache.remove(&(pid, start_ticks));
        return None;
    }
    if allow_negative_cache && age < NEGATIVE_CACHE_TTL {
        return Some(entry.outcome);
    }
    cache.remove(&(pid, start_ticks));
    None
}

fn store_cached_discovery(
    pid: u32,
    start_ticks: u64,
    engine_hint: Option<String>,
    outcome: &SessionDiscoveryOutcome,
) {
    if matches!(outcome.status, SessionDiscoveryStatus::NoLivePid {}) {
        return;
    }
    let mut cache = lock_cache();
    let now = Instant::now();
    if cache.len() >= MAX_CACHE_ENTRIES {
        cache.retain(|_, v| {
            let ttl = if v.outcome.attachment.is_some() {
                POSITIVE_CACHE_TTL
            } else {
                NEGATIVE_CACHE_TTL
            };
            now.saturating_duration_since(v.cached_at) < ttl
        });
    }
    if cache.len() >= MAX_CACHE_ENTRIES
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, v)| v.cached_at)
            .map(|(k, _)| *k)
    {
        cache.remove(&oldest);
    }
    cache.insert(
        (pid, start_ticks),
        CachedDiscoveryEntry {
            engine_hint,
            cached_at: now,
            outcome: outcome.clone(),
        },
    );
}

fn discover_session_in_pids(
    pids: &[u32],
    engine_hint: Option<&AgentEngine>,
    explicit_roots: &[PathBuf],
) -> SessionDiscoveryOutcome {
    if pids.is_empty() {
        return if explicit_roots.is_empty() {
            empty_outcome(SessionDiscoveryStatus::NoLivePid {})
        } else {
            discover_session_in_roots(
                explicit_roots,
                None,
                None,
                engine_hint,
                SessionDiscoveryMethod::DriverHint,
            )
            .map_or_else(
                || {
                    empty_outcome(SessionDiscoveryStatus::NoMatchingSessionFile {
                        scanned_roots: explicit_roots.len(),
                    })
                },
                attached_outcome,
            )
        };
    }
    if let Some(open_fd) = discover_via_open_fds(pids, engine_hint) {
        return attached_outcome(open_fd);
    }
    let (cwd, env_roots, min_mtime) = collect_proc_context(pids);
    for (roots, method) in [
        (
            env_roots.as_slice(),
            SessionDiscoveryMethod::ProcessEnvAndCwd,
        ),
        (explicit_roots, SessionDiscoveryMethod::DriverHint),
    ] {
        if !roots.is_empty()
            && let Some(found) =
                discover_session_in_roots(roots, cwd.as_deref(), min_mtime, engine_hint, method)
        {
            return attached_outcome(found);
        }
    }
    empty_outcome(SessionDiscoveryStatus::NoMatchingSessionFile {
        scanned_roots: 1 + env_roots.len() + explicit_roots.len(),
    })
}

/// Scan `roots` (depth <= 8, symlinks skipped) for the best matching session file
/// verified by content sniffing (`sniff_session_metadata`).
#[must_use]
pub fn discover_session_in_roots(
    roots: &[PathBuf],
    target_cwd: Option<&Path>,
    min_mtime: Option<SystemTime>,
    engine_hint: Option<&AgentEngine>,
    method: SessionDiscoveryMethod,
) -> Option<SessionAttachment> {
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for root in roots {
        if files.len() >= MAX_SCAN_FILES {
            break;
        }
        collect_candidate_files(root, 0, &mut seen, &mut files);
    }
    files.sort_by_key(|&(_, mtime)| std::cmp::Reverse(mtime));

    let norm_cwd = target_cwd.map(canonical_or_owned);
    let mut best = None;
    for (path, mtime) in files {
        if min_mtime.is_some_and(|cutoff| mtime + START_MTIME_SLACK < cutoff) {
            continue;
        }
        let Some(meta) = sniff_regular_file(&path) else {
            continue;
        };
        if !format_matches_engine(meta.format, engine_hint) {
            continue;
        }
        let Some(conf) = classify_confidence(&meta, norm_cwd.as_deref(), engine_hint) else {
            continue;
        };
        update_best(&mut best, &path, mtime, meta, method, conf);
    }
    best.map(|(_, _, att)| att)
}

/// Read up to the last `max_bytes` (capped at [`MAX_SESSION_READ_BYTES`]) complete UTF-8
/// lines from a regular session file without following symlinks.
pub fn read_session_tail_lines(path: &Path, max_bytes: usize) -> Result<Vec<String>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                format!(
                    "refusing non-regular or symlink session file {}: {err}",
                    path.display()
                )
            } else {
                format!("open session file {}: {err}", path.display())
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|err| format!("stat session file {}: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "refusing non-regular or symlink session file {}",
            path.display()
        ));
    }
    let cap = max_bytes.clamp(1, MAX_SESSION_READ_BYTES) as u64;
    let len = meta.len();
    let truncated = len > cap;
    if truncated {
        file.seek(SeekFrom::Start(len - cap))
            .map_err(|err| format!("seek session file {}: {err}", path.display()))?;
    }
    let mut buf = Vec::with_capacity(usize::try_from(len.min(cap)).unwrap_or(65_536));
    file.take(cap)
        .read_to_end(&mut buf)
        .map_err(|err| format!("read session file {}: {err}", path.display()))?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        let Some(pos) = text.find('\n') else {
            return Ok(Vec::new());
        };
        text.drain(..=pos);
    }
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

fn discover_via_open_fds(
    pids: &[u32],
    engine_hint: Option<&AgentEngine>,
) -> Option<SessionAttachment> {
    let mut seen_paths = BTreeSet::new();
    let mut best = None;
    for &pid in pids {
        let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(raw_target) = fs::read_link(entry.path()) else {
                continue;
            };
            let target = prefer_agy_full_sibling(&raw_target);
            if !seen_paths.insert(target.clone()) || !is_candidate_session_path(&target) {
                continue;
            }
            let Some(file_meta) = regular_nonempty_meta(&target) else {
                continue;
            };
            let Some(meta) = sniff_regular_file(&target) else {
                continue;
            };
            if !format_matches_engine(meta.format, engine_hint) {
                continue;
            }
            let mtime = file_meta.modified().unwrap_or(UNIX_EPOCH);
            update_best(
                &mut best,
                &target,
                mtime,
                meta,
                SessionDiscoveryMethod::ProcessOpenFd,
                DiscoveryConfidence::ExactFd,
            );
        }
    }
    best.map(|(_, _, att)| att)
}

fn update_best(
    best: &mut Option<(u8, SystemTime, SessionAttachment)>,
    path: &Path,
    mtime: SystemTime,
    meta: SniffedSessionMeta,
    method: SessionDiscoveryMethod,
    conf: DiscoveryConfidence,
) {
    let score = candidate_rank(meta.format, conf, path);
    if best
        .as_ref()
        .is_none_or(|(bs, bt, _)| (score, mtime) > (*bs, *bt))
    {
        *best = Some((score, mtime, attachment_from_meta(path, meta, method, conf)));
    }
}

fn regular_nonempty_meta(path: &Path) -> Option<fs::Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    (!meta.file_type().is_symlink() && meta.is_file() && meta.len() > 0).then_some(meta)
}

fn read_proc_start_time_and_ticks(pid: u32) -> (Option<SystemTime>, Option<u64>) {
    let ticks = fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            stat_after_comm(&s)?
                .split_whitespace()
                .nth(19)?
                .parse::<u64>()
                .ok()
        });
    if let (Some(ticks), Some(btime)) = (
        ticks,
        boot_time_seconds().and_then(|b| u64::try_from(b).ok()),
    ) {
        let hz = clock_ticks_per_second().max(1);
        let secs = btime.saturating_add(ticks / hz);
        let nanos =
            u32::try_from((u128::from(ticks % hz) * 1_000_000_000) / u128::from(hz)).unwrap_or(0);
        return (Some(UNIX_EPOCH + Duration::new(secs, nanos)), Some(ticks));
    }
    let dir_mtime = fs::symlink_metadata(format!("/proc/{pid}"))
        .ok()
        .and_then(|m| m.modified().ok());
    (dir_mtime, ticks)
}

fn collect_proc_context(pids: &[u32]) -> (Option<PathBuf>, Vec<PathBuf>, Option<SystemTime>) {
    let mut cwd = None;
    let mut env_dirs = BTreeMap::new();
    let mut earliest_start: Option<SystemTime> = None;
    for &pid in pids {
        if cwd.is_none()
            && let Ok(link) = fs::read_link(format!("/proc/{pid}/cwd"))
            && link.is_absolute()
        {
            cwd = Some(link);
        }
        if let Ok(bytes) = fs::read(format!("/proc/{pid}/environ")) {
            for pair in bytes.split(|&b| b == 0) {
                if let Ok(text) = std::str::from_utf8(pair)
                    && let Some((key, val)) = text.split_once('=')
                    && ALLOWED_ENV_DIR_KEYS.contains(&key)
                {
                    let path = Path::new(val.trim());
                    if !val.trim().is_empty() && path.is_absolute() {
                        env_dirs
                            .entry(key.to_string())
                            .or_insert_with(|| path.to_path_buf());
                    }
                }
            }
        }
        if let (Some(created), _) = read_proc_start_time_and_ticks(pid) {
            earliest_start = Some(earliest_start.map_or(created, |prev| prev.min(created)));
        }
    }
    (cwd, expand_env_candidate_roots(&env_dirs), earliest_start)
}

fn expand_env_candidate_roots(env_dirs: &BTreeMap<String, PathBuf>) -> Vec<PathBuf> {
    const MAPPINGS: &[(&str, &str)] = &[
        ("CODEX_HOME", "sessions"),
        ("CLAUDE_CONFIG_DIR", "projects"),
        ("SPAWN_AGY_HOME", ""),
        ("OPENCODE_HOME", ""),
        ("GEMINI_CLI_HOME", ""),
        ("XDG_DATA_HOME", "opencode"),
        ("HOME", ".codex/sessions"),
        ("HOME", ".claude/projects"),
        ("HOME", ".gemini/antigravity-cli"),
        ("HOME", ".t3/userdata/providers/antigravity"),
        ("HOME", ".local/share/opencode"),
    ];
    let mut roots = Vec::new();
    for &(key, sub) in MAPPINGS {
        if let Some(dir) = env_dirs.get(key) {
            let path = if sub.is_empty() {
                dir.clone()
            } else {
                dir.join(sub)
            };
            if path.is_dir() && !roots.contains(&path) {
                roots.push(path);
            }
        }
    }
    roots
}

fn collect_candidate_files(
    dir: &Path,
    depth: usize,
    seen: &mut BTreeSet<PathBuf>,
    out: &mut Vec<(PathBuf, SystemTime)>,
) {
    if depth > MAX_SCAN_DEPTH || out.len() >= MAX_SCAN_FILES {
        return;
    }
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if meta.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !IGNORED_DIR_COMPONENTS.contains(&name) {
                subdirs.push((mtime, path));
            }
        } else if meta.is_file()
            && meta.len() > 0
            && is_candidate_session_path(&path)
            && seen.insert(path.clone())
        {
            out.push((path, mtime));
        }
    }
    subdirs.sort_by_key(|&(mtime, _)| std::cmp::Reverse(mtime));
    for (_, sub) in subdirs {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        collect_candidate_files(&sub, depth + 1, seen, out);
    }
}

fn prefer_agy_full_sibling(path: &Path) -> PathBuf {
    if path.file_name().and_then(|s| s.to_str()) == Some("transcript.jsonl") {
        let full = path.with_file_name("transcript_full.jsonl");
        if regular_nonempty_meta(&full).is_some() {
            return full;
        }
    }
    path.to_path_buf()
}

fn is_candidate_session_path(path: &Path) -> bool {
    if !path.is_absolute() {
        return false;
    }
    let text = path.to_string_lossy();
    if IGNORED_PATH_PREFIXES.iter().any(|p| text.starts_with(p))
        || path.components().any(|c| {
            matches!(c, std::path::Component::Normal(os)
                if os.to_str().is_some_and(|n| IGNORED_DIR_COMPONENTS.contains(&n)))
        })
    {
        return false;
    }
    let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    !IGNORED_FILE_NAMES.contains(&file_name)
        && path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl") || e.eq_ignore_ascii_case("json"))
}

fn sniff_regular_file(path: &Path) -> Option<SniffedSessionMeta> {
    let _ = regular_nonempty_meta(path)?;
    let mut reader = BufReader::new(File::open(path).ok()?.take((SNIFF_HEAD_BYTES * 2) as u64));
    let mut owned_lines = Vec::new();
    let mut bytes_read = 0usize;
    while owned_lines.len() < SNIFF_HEAD_LINES && bytes_read < SNIFF_HEAD_BYTES {
        let mut line = String::new();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        bytes_read += n;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            owned_lines.push(trimmed.to_string());
        }
    }
    let refs: Vec<&str> = owned_lines.iter().map(String::as_str).collect();
    sniff_session_metadata(&refs)
}

fn is_safe_session_token(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 96
        && !raw.starts_with('.')
        && !raw.starts_with('-')
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn extract_session_id_from_path(path: &Path, format: SessionFileFormat) -> Option<String> {
    match format {
        SessionFileFormat::AgyFullJsonl => {
            let comps: Vec<&str> = path
                .components()
                .filter_map(|c| match c {
                    std::path::Component::Normal(s) => s.to_str(),
                    _ => None,
                })
                .collect();
            comps.windows(3).find_map(|w| {
                (w[0] == "brain" && w[2] == ".system_generated" && is_safe_session_token(w[1]))
                    .then(|| w[1].to_string())
            })
        }
        SessionFileFormat::ClaudeJsonl => {
            let stem = path.file_stem()?.to_str()?;
            is_safe_session_token(stem).then(|| stem.to_string())
        }
        SessionFileFormat::CodexRolloutJsonl => {
            let (file_name, stem) = (path.file_name()?.to_str()?, path.file_stem()?.to_str()?);
            let cand = stem
                .strip_prefix("rollout-")
                .filter(|a| a.len() > 20 && a.as_bytes()[10] == b'T' && a.as_bytes()[19] == b'-')
                .map_or(stem, |a| &a[20..]);
            (is_safe_session_token(cand)
                && spawn_core::driver_codex::is_codex_rollout_filename(file_name, cand))
            .then(|| cand.to_string())
        }
        SessionFileFormat::OpenCodeJsonl | SessionFileFormat::GenericJsonl => None,
    }
}

fn attached_outcome(att: SessionAttachment) -> SessionDiscoveryOutcome {
    let (file_bytes, file_mtime_ms) = match fs::symlink_metadata(&att.path) {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => (
            Some(m.len()),
            m.modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_millis()).ok()),
        ),
        _ => (None, None),
    };
    let status = SessionDiscoveryStatus::Attached {
        method: att.method,
        confidence: att.confidence,
    };
    SessionDiscoveryOutcome {
        attachment: Some(att),
        status,
        file_bytes,
        file_mtime_ms,
    }
}

const fn empty_outcome(status: SessionDiscoveryStatus) -> SessionDiscoveryOutcome {
    SessionDiscoveryOutcome {
        attachment: None,
        status,
        file_bytes: None,
        file_mtime_ms: None,
    }
}

fn format_matches_engine(format: SessionFileFormat, engine: Option<&AgentEngine>) -> bool {
    matches!(
        (engine, format),
        (None | Some(AgentEngine::Generic { .. }), _)
            | (_, SessionFileFormat::GenericJsonl)
            | (Some(AgentEngine::Claude {}), SessionFileFormat::ClaudeJsonl)
            | (
                Some(AgentEngine::Codex {}),
                SessionFileFormat::CodexRolloutJsonl
            )
            | (
                Some(AgentEngine::Agy {} | AgentEngine::Gemini {}),
                SessionFileFormat::AgyFullJsonl
            )
            | (
                Some(AgentEngine::OpenCode {}),
                SessionFileFormat::OpenCodeJsonl
            )
    )
}

fn classify_confidence(
    meta: &SniffedSessionMeta,
    norm_cwd: Option<&Path>,
    engine_hint: Option<&AgentEngine>,
) -> Option<DiscoveryConfidence> {
    if let (Some(want_cwd), Some(got_cwd)) = (norm_cwd, meta.cwd.as_deref()) {
        return (canonical_or_owned(Path::new(got_cwd)) == want_cwd)
            .then_some(DiscoveryConfidence::MatchedMetadata);
    }
    ((engine_hint.is_some() && meta.format != SessionFileFormat::GenericJsonl)
        || meta.native_session_id.is_some())
    .then_some(DiscoveryConfidence::HeuristicRecent)
}

fn candidate_rank(format: SessionFileFormat, confidence: DiscoveryConfidence, path: &Path) -> u8 {
    let conf = match confidence {
        DiscoveryConfidence::ExactFd => 60,
        DiscoveryConfidence::MatchedMetadata => 40,
        DiscoveryConfidence::HeuristicRecent => 20,
    };
    let fmt = if format == SessionFileFormat::GenericJsonl {
        2
    } else {
        10
    };
    let full =
        u8::from(path.file_name().and_then(|s| s.to_str()) == Some("transcript_full.jsonl")) * 5;
    conf + fmt + full
}

fn attachment_from_meta(
    path: &Path,
    meta: SniffedSessionMeta,
    method: SessionDiscoveryMethod,
    confidence: DiscoveryConfidence,
) -> SessionAttachment {
    let canonical = canonical_or_owned(path);
    let native_session_id = meta
        .native_session_id
        .or_else(|| extract_session_id_from_path(&canonical, meta.format));
    SessionAttachment {
        path: canonical.display().to_string(),
        format: meta.format,
        method,
        confidence,
        native_session_id,
        cwd: meta.cwd,
    }
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
