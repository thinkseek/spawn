//! Shared workspace policy constants, locking, oversized-file tracking,
//! conflict-marker detection, and trailer rules for [`crate::D6Workspace`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use spawn_core::port::WorkspaceError;

use crate::agent_files::{open_regular, read_regular};
use crate::tree_path::TreePath;

/// Engine runtime state paths excluded from every checkpoint at any depth.
pub const ENGINE_RUNTIME_FILES: [&str; 11] = [
    ".claude/scheduled_tasks.lock",
    ".claude/settings.local.json",
    ".claude/scheduled_tasks.json",
    ".claude/routines/.state/",
    ".claude/worktrees/",
    ".claude/checkpoints/",
    ".claude/mailbox/",
    ".claude/agent-registry.json",
    ".claude/agent-memory-local",
    ".claude/first-run",
    ".claude/assistant-daemon-state.json",
];

/// Workspace-relative directory where main's versions of non-marker conflicts are copied.
pub const MAIN_COPIES: &str = ".spawn/main";

/// Workspace-relative directory where displaced oversized files are moved on set-aside.
pub const SET_ASIDE_FILES: &str = ".spawn/set-aside";

/// Refusal code returned by `D6Workspace::set_aside_when` when the agent is not idle.
pub const SET_ASIDE_WAITS: &str = "SetAsideWaits";

pub(crate) const DEFAULT_MAX_FILE_MB: u64 = 100;

/// Default single-file checkpoint size cap in bytes (100 MiB).
pub const DEFAULT_MAX_FILE_BYTES: u64 = DEFAULT_MAX_FILE_MB << 20;

/// Single-file checkpoint size cap in bytes (`SPAWN_MAX_FILE_MB` when positive, else 100 MiB).
pub fn max_file_bytes(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&mb| mb > 0)
        .unwrap_or(DEFAULT_MAX_FILE_MB)
        .saturating_mul(1 << 20)
}

pub(crate) const OVERSIZED_RECORD_LIMIT: u64 = 64 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Oversized {
    pub(crate) size: u64,
    pub(crate) told: bool,
    pub(crate) digest: Option<String>,
}

/// One file over the cap that checkpoints of a branch left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OversizedFile {
    /// Workspace path.
    pub path: TreePath,
    /// Size in bytes when excluded.
    pub size: u64,
    /// `sha256:<64 hex>` digest, or `None` if unavailable/legacy.
    pub digest: Option<String>,
    /// Whether the agent was notified.
    pub told: bool,
}

pub(crate) fn oversized_file(root: &Path, branch: &str) -> PathBuf {
    root.join(".oversized").join(branch)
}

pub(crate) fn is_plain_name(name: &str) -> bool {
    if name.is_empty() || name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(part)), None) if part == OsStr::new(name)
    )
}

fn is_lower_hex_64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn parse_oversized(bytes: &[u8]) -> BTreeMap<TreePath, Oversized> {
    let bytes = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    if bytes.is_empty() {
        return BTreeMap::new();
    }
    let fields: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
    fields
        .chunks_exact(3)
        .filter_map(|entry| {
            let told = match entry[0] {
                b"told" => true,
                b"untold" => false,
                _ => return None,
            };
            let sized = std::str::from_utf8(entry[1]).ok()?;
            let (size, digest) = match sized.split_once(' ') {
                Some((s, d)) => (
                    s,
                    d.strip_prefix("sha256:")
                        .is_some_and(is_lower_hex_64)
                        .then_some(d),
                ),
                None => (sized, None),
            };
            let size = size.parse().ok()?;
            (!entry[2].is_empty()).then(|| {
                (
                    TreePath::from_bytes(entry[2]),
                    Oversized {
                        size,
                        told,
                        digest: digest.map(str::to_string),
                    },
                )
            })
        })
        .collect()
}

pub(crate) fn encode_oversized(record: &BTreeMap<TreePath, Oversized>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (file, entry) in record {
        bytes.extend_from_slice(if entry.told { b"told" } else { b"untold" });
        bytes.push(0);
        bytes.extend_from_slice(entry.size.to_string().as_bytes());
        if let Some(digest) = &entry.digest {
            bytes.push(b' ');
            bytes.extend_from_slice(digest.as_bytes());
        }
        bytes.push(0);
        bytes.extend_from_slice(file.as_bytes());
        bytes.push(0);
    }
    bytes
}

pub(crate) fn oversized_notice_message(path: &TreePath, size: u64, max_file_bytes: u64) -> String {
    format!(
        "{path} ({} MiB) is over the {} MiB cap for one file in a checkpoint \
         (SPAWN_MAX_FILE_MB), so checkpoints leave it out: it is not on your branch, \
         and it is lost when this workspace is unmounted. Make it smaller, split it, \
         or make sure it can be generated again from what is committed.",
        size.div_ceil(1 << 20),
        max_file_bytes >> 20
    )
}

/// Read `<root>/.oversized/<branch>` without following symlinks; empty on missing/invalid input.
pub fn oversized_record(root: &Path, branch: &str) -> Vec<OversizedFile> {
    if !is_plain_name(branch) {
        return Vec::new();
    }
    let mut rel = b".oversized/".to_vec();
    rel.extend_from_slice(branch.as_bytes());
    let Ok(Some((bytes, _, false))) =
        read_regular(root, &TreePath::from_bytes(rel), OVERSIZED_RECORD_LIMIT)
    else {
        return Vec::new();
    };
    parse_oversized(&bytes)
        .into_iter()
        .map(|(path, e)| OversizedFile {
            path,
            size: e.size,
            digest: e.digest,
            told: e.told,
        })
        .collect()
}

pub(crate) fn oversized_digest(
    directory: &Path,
    path: &TreePath,
    size: u64,
    earlier: Option<&Oversized>,
    written: Option<SystemTime>,
) -> Option<String> {
    let opened = open_regular(directory, path).ok()??;
    if opened.metadata.len() != size {
        return None;
    }
    if let (Some(earlier), Some(written), Ok(modified)) =
        (earlier, written, opened.metadata.modified())
        && earlier.size == size
        && earlier.digest.is_some()
        && modified < written
    {
        return earlier.digest.clone();
    }
    let mut file = opened.file;
    let digest = spawn_cas::sha256_reader(&mut file).ok()?;
    Some(format!("sha256:{}", digest.hex()))
}

pub(crate) const LARGE_FILE_TRAILER: &str = "Spawn-Large";

/// Whether `message` ends with a `Spawn-Large: <64-hex>` trailer paragraph.
pub fn names_files_outside_git(message: &str) -> bool {
    let Some(paragraph) = message.trim_end().rsplit("\n\n").next() else {
        return false;
    };
    paragraph.lines().any(|line| {
        line.strip_prefix(LARGE_FILE_TRAILER)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(str::trim)
            .is_some_and(is_lower_hex_64)
    })
}

pub(crate) fn set_aside_kept_message(branch: &str) -> String {
    format!("spawn: the workspace of {branch} as it was, kept before its work is set aside")
}

pub(crate) fn lock_file(lock_path: &Path) -> Result<std::fs::File, WorkspaceError> {
    use std::os::unix::fs::OpenOptionsExt as _;

    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            WorkspaceError::Unavailable(format!("create {}: {e}", parent.display()))
        })?;
    }
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(lock_path)
        .map_err(|e| WorkspaceError::Unavailable(format!("create {}: {e}", lock_path.display())))?;
    lock.lock()
        .map_err(|e| WorkspaceError::Unavailable(format!("lock {}: {e}", lock_path.display())))?;
    Ok(lock)
}

pub(crate) const CONFLICT_MARKER_SIZE: usize = 7;

/// Whether `bytes` contain a complete git conflict-marker block of default size (>= 7).
pub fn has_conflict_block(bytes: &[u8]) -> bool {
    has_conflict_block_sized(bytes, CONFLICT_MARKER_SIZE)
}

/// Whether `bytes` contain a complete conflict-marker block with marker width `>= shortest`.
pub fn has_conflict_block_sized(bytes: &[u8], shortest: usize) -> bool {
    let shortest = shortest.max(1);
    let mut stages: BTreeMap<usize, u8> = BTreeMap::new();
    for line in bytes.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(&first) = line.first() else {
            continue;
        };
        let run = line.iter().take_while(|&&b| b == first).count();
        if run < shortest {
            continue;
        }
        let labelled = matches!(line.get(run), None | Some(b' '));
        let stage = stages.entry(run).or_insert(0);
        match (first, *stage) {
            (b'<', 0) if labelled => *stage = 1,
            (b'=', 1) if run == line.len() => *stage = 2,
            (b'>', 2) if labelled => return true,
            _ => {}
        }
    }
    false
}

pub(crate) const WORKER_HEAD_REF_PREFIX: &str = "refs/spawn/workers/";

/// Ref prefix where Spawn pins task-scoped worker `HEAD` commits by stage.
pub const TASK_HEAD_REF_PREFIX: &str = "refs/spawn/tasks/";

/// Ref prefix for worker-scoped branch refs under `refs/heads/`.
pub const SPAWN_BRANCH_REF_PREFIX: &str = "refs/heads/spawn/";

/// Ref prefix where stale workspace checkpoints are preserved.
pub const STALE_REF_PREFIX: &str = "refs/spawn-stale/";

/// Reference pinning the latest worker-authored `HEAD` for `branch`.
#[must_use]
pub fn worker_head_ref(branch: &str) -> String {
    format!("{WORKER_HEAD_REF_PREFIX}{branch}/head")
}

/// Reference pinning a task's worker-authored `HEAD` at `stage`.
#[must_use]
pub fn task_head_ref(task_id: i64, stage: &str) -> String {
    format!("{TASK_HEAD_REF_PREFIX}{task_id}/{stage}")
}

#[must_use]
pub(crate) fn spawn_branch_ref(branch: &str) -> String {
    format!("{SPAWN_BRANCH_REF_PREFIX}{branch}")
}

/// Candidate full ref names checked in priority order for a task's preserved commits.
#[must_use]
pub fn candidate_task_refs(task_id: i64, agent_id: &str) -> Vec<String> {
    let mut refs = vec![task_head_ref(task_id, "head")];
    if !agent_id.is_empty() {
        refs.push(worker_head_ref(agent_id));
        refs.push(spawn_branch_ref(agent_id));
    }
    refs
}
