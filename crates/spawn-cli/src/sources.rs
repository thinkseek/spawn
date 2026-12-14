//! Workspaces routed per mission source, D6 PG ref ledger adapters, and safe mirror border I/O.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, Mode, OFlags};
use spawn_cas::{Digest, ExtraGcRoots, GitOid, JournalEntry};
use spawn_core::id::{BranchName, CommitId, WorkspaceId};
use spawn_core::port::{BaseMerge, Branch, Commit, Hold, SetAside, WorkspaceError, WorkspaceStore};
use spawn_host::d6_workspace::D6Workspace;
use spawn_host::workspace::DynRefLedger;
use spawn_host::{
    CasMerkleStore, D6RefKind, D6StoreError, LedgerRef, LedgerSnapshot, LocalWorkspaceStore,
    RefLedger, SnapshotRecord,
};
use spawn_postgres::{PostgresStore, RefKind, SnapshotRow};

use crate::push::{Pushed, pushed_ref};

mod pinned;

const REFRESH_EVERY: Duration = Duration::from_secs(30);
const ALLOWED_PROTOCOLS: &str = "file:https:ssh";
const GIT_BORDER_TIMEOUT: Duration = Duration::from_mins(1);
const MAIN_REF: &str = "refs/heads/main";
const LOCK_RETRY: Duration = Duration::from_millis(10);
const TAKE_BACK_MARK: Duration = Duration::from_mins(2);
const NAMED_SCHEMES: &[&str] = &["https", "ssh", "http", "git", "ftp", "file"];

pub(crate) type Factory = Arc<dyn Fn(&Path) -> LocalWorkspaceStore + Send + Sync>;

pub(crate) struct MissionWorkspaces {
    default: Arc<LocalWorkspaceStore>,
    root: PathBuf,
    store: Arc<PostgresStore>,
    factory: Factory,
    mirrors: Mutex<HashMap<String, Routed>>,
    refreshed: Mutex<HashMap<PathBuf, Instant>>,
    one_shot: bool,
}

#[derive(Clone)]
struct Routed {
    store: Arc<LocalWorkspaceStore>,
    mirror: Option<(PathBuf, String)>,
}

pub(crate) trait StrErr<T> {
    fn se(self) -> Result<T, String>;
    fn ctx(self, what: impl std::fmt::Display) -> Result<T, String>;
}

impl<T, E: std::fmt::Display> StrErr<T> for Result<T, E> {
    fn se(self) -> Result<T, String> {
        self.map_err(|e| e.to_string())
    }
    fn ctx(self, what: impl std::fmt::Display) -> Result<T, String> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

pub(crate) fn lock_unpoison<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unavailable(text: String) -> WorkspaceError {
    WorkspaceError::Unavailable(text)
}

fn led_err(error: impl std::fmt::Display) -> D6StoreError {
    D6StoreError::Ledger(error.to_string())
}

fn git_dir(repo: &Path, args: &[&str], bound: Option<Duration>) -> Result<String, WorkspaceError> {
    let dir = repo.to_string_lossy();
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend(["--git-dir", dir.as_ref()]);
    full.extend_from_slice(args);
    source_git(&full, bound)
}

pub(crate) fn git_in(dir: &str, args: &[&str]) -> Result<String, String> {
    git_dir(Path::new(dir), args, None).se()
}

pub(crate) fn git_has_commit(dir: &str, rev: &str) -> bool {
    git_in(dir, &["cat-file", "-e", &format!("{rev}^{{commit}}")]).is_ok()
}

pub(crate) fn git_is_ancestor(dir: &str, ancestor: &str, commit: &str) -> bool {
    git_in(dir, &["merge-base", "--is-ancestor", ancestor, commit]).is_ok()
}

pub(crate) fn git_out(
    dir: &Path,
    args: &[&str],
    ctx: &str,
) -> Result<std::process::Output, String> {
    controller_git()
        .arg("--git-dir")
        .arg(dir)
        .args(args)
        .output()
        .ctx(ctx)
}

pub(crate) fn git_bytes(dir: &Path, args: &[&str], ctx: &str) -> Result<Vec<u8>, String> {
    let out = git_out(dir, args, ctx)?;
    if !out.status.success() {
        return Err(format!(
            "{ctx}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

pub(crate) fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn is_full_hash(text: &str) -> bool {
    is_lower_hex(text, 40) || is_lower_hex(text, 64)
}

#[cfg(test)]
thread_local! {
    static TEST_GIT_BIN: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_git_bin(bin: Option<PathBuf>) {
    TEST_GIT_BIN.with(|cell| *cell.borrow_mut() = bin);
}

pub(crate) fn controller_git() -> Command {
    #[cfg(test)]
    let program = TEST_GIT_BIN
        .with(|cell| cell.borrow().clone())
        .unwrap_or_else(|| PathBuf::from("git"));
    #[cfg(not(test))]
    let program = "git";
    let mut command = spawn_host::git_command(program);
    command
        .env("GIT_ALLOW_PROTOCOL", ALLOWED_PROTOCOLS)
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .stdin(Stdio::null());
    command
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissionSource(String);

impl MissionSource {
    const MAX_LEN: usize = 4096;

    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let refused = || {
            format!(
                "a source is an absolute path or an https:// or ssh:// URL, not {}",
                described(text)
            )
        };
        if text.len() > Self::MAX_LEN {
            return Err(format!(
                "a source is at most {} bytes, not {}",
                Self::MAX_LEN,
                text.len()
            ));
        }
        if let Some(authority) = text
            .strip_prefix("https://")
            .or_else(|| text.strip_prefix("ssh://"))
            .map(|r| r.split_once('/').map_or(r, |(a, _)| a))
        {
            if !port_is_digits(authority) {
                return Err(format!(
                    "a source URL's port is digits from 1 to 65535, after the host: not {}",
                    described(text)
                ));
            }
            if let Some((userinfo, _)) = authority.rsplit_once('@')
                && (text.starts_with("https://") || userinfo.contains(':'))
            {
                return Err(format!(
                    "a source URL carries credentials (its userinfo, before the host's @): give \
                     git its credentials through a credential helper or an ssh key, not in the \
                     URL ({})",
                    described(text)
                ));
            }
        }
        let plain = |rest: &str| {
            !rest.is_empty() && !rest.chars().any(|c| c.is_whitespace() || c.is_control())
        };
        let lead =
            |rest: &str, banned: &[char]| rest.chars().next().is_some_and(|c| !banned.contains(&c));
        if text.is_empty() {
            return Err(refused());
        }
        let allowed = if text.starts_with('/') {
            !text.chars().any(char::is_control)
        } else if let Some(rest) = text
            .strip_prefix("https://")
            .or_else(|| text.strip_prefix("ssh://"))
        {
            plain(rest) && lead(rest, &['-', '/'])
        } else if let Some((user, rest)) = text.split_once('@')
            && let Some((host, path)) = rest.split_once(':')
        {
            let name = |part: &str, extra: &[char]| {
                part.chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
                    && part.chars().all(|c| {
                        c.is_ascii_alphanumeric() || c == '.' || c == '-' || extra.contains(&c)
                    })
            };
            name(user, &['_']) && name(host, &[]) && plain(path) && lead(path, &['-', ':'])
        } else {
            false
        };
        if allowed {
            Ok(Self(text.to_string()))
        } else {
            Err(refused())
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

pub(crate) fn port_is_digits(authority: &str) -> bool {
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let port = if let Some(b) = host.strip_prefix('[') {
        match b.split_once(']') {
            Some((_, "")) => return true,
            Some((_, after)) => match after.strip_prefix(':') {
                Some(p) => p,
                None => return false,
            },
            None => return false,
        }
    } else if let Some((_, p)) = host.split_once(':') {
        p
    } else {
        return true;
    };
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u32>().is_ok_and(|p| (1..=65535).contains(&p))
}

pub(crate) fn described(text: &str) -> String {
    if text.starts_with('/') && !text.contains(':') && !text.contains('@') {
        return format!("{text:?}");
    }
    let scheme = text.split_once("://").and_then(|(scheme, _)| {
        let mut chars = scheme.chars();
        (chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
        .then(|| scheme.to_ascii_lowercase())
    });
    let what = match scheme {
        Some(scheme) if NAMED_SCHEMES.contains(&scheme.as_str()) => {
            format!("a URL of scheme {scheme}://")
        }
        Some(_) => "a URL of another scheme".to_string(),
        None => "a text with no scheme".to_string(),
    };
    format!("{what} of {} bytes (not shown)", text.len())
}

pub(crate) fn git(arguments: &[&str]) -> Result<String, WorkspaceError> {
    crate::push::git_bounded(arguments, GIT_BORDER_TIMEOUT).map_err(|e| unavailable(e.to_string()))
}

pub(crate) fn source_head(source: &str) -> Result<(String, String), String> {
    let source = MissionSource::parse(source)?;
    let listing = git(&["ls-remote", "--heads", "--", source.as_str(), MAIN_REF]).se()?;
    let commit = listing
        .lines()
        .find_map(|line| {
            line.split_once('\t')
                .and_then(|(oid, name)| (name == MAIN_REF && !oid.is_empty()).then_some(oid))
        })
        .ok_or_else(|| format!("{} has no {MAIN_REF}", source.as_str()))?;
    Ok((MAIN_REF.to_string(), commit.to_string()))
}

fn source_git(arguments: &[&str], bound: Option<Duration>) -> Result<String, WorkspaceError> {
    match bound {
        Some(timeout) => crate::push::git_bounded(arguments, timeout).map_err(|error| {
            unavailable(format!(
                "git {}: {error}",
                arguments.first().copied().unwrap_or_default()
            ))
        }),
        None => git(arguments),
    }
}

#[cfg(test)]
pub(crate) fn test_git(arguments: &[&str]) -> Result<String, WorkspaceError> {
    let output = spawn_host::test_git_command()
        .args(arguments)
        .output()
        .map_err(|error| unavailable(format!("run git: {error}")))?;
    if !output.status.success() {
        return Err(unavailable(format!(
            "git {}: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub(crate) fn fnv(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn mirror_name(source: &str) -> String {
    let hash = fnv(source);
    let tail: String = source
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .rsplit(['/', ':'])
        .next()
        .unwrap_or("source")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    format!(
        "{}-{hash:016x}.git",
        if tail.is_empty() { "source" } else { &tail }
    )
}

pub(crate) fn mirror_path(root: &Path, source: Option<&str>) -> Result<PathBuf, WorkspaceError> {
    let directory = root.join(".sources");
    match source {
        None => Ok(directory.join("scratch.git")),
        Some(source) => {
            let source = MissionSource::parse(source).map_err(unavailable)?;
            Ok(directory.join(mirror_name(source.as_str())))
        }
    }
}

pub(crate) struct PostgresRefLedger {
    store: Arc<PostgresStore>,
}

impl PostgresRefLedger {
    pub(crate) const fn new(store: Arc<PostgresStore>) -> Self {
        Self { store }
    }
}

pub(crate) struct BorrowedPgRefLedger<'a>(&'a PostgresStore);

impl<'a> BorrowedPgRefLedger<'a> {
    pub(crate) const fn new(store: &'a PostgresStore) -> Self {
        Self(store)
    }
}

pub(crate) struct LazyPgRefLedger {
    store: Mutex<Option<Arc<PostgresStore>>>,
    cas: Option<Arc<CasMerkleStore>>,
}

impl LazyPgRefLedger {
    pub(crate) fn new_for_cas(cas: Arc<CasMerkleStore>) -> Self {
        Self {
            store: Mutex::new(None),
            cas: Some(cas),
        }
    }

    fn with_store<T>(
        &self,
        op: impl FnOnce(&PostgresStore) -> Result<T, D6StoreError>,
    ) -> Result<T, D6StoreError> {
        let store = {
            let mut guard = lock_unpoison(&self.store);
            if let Some(existing) = &*guard {
                Arc::clone(existing)
            } else {
                let opened = Arc::new(crate::config::open_store().map_err(D6StoreError::Ledger)?);
                if let Some(cas) = &self.cas {
                    crate::storage::ensure_store_gc_fence_bound(cas, &opened)
                        .map_err(D6StoreError::Ledger)?;
                }
                *guard = Some(Arc::clone(&opened));
                opened
            }
        };
        op(&store)
    }
}

fn to_pg_kind(kind: D6RefKind) -> RefKind {
    match kind {
        D6RefKind::Main => RefKind::Main,
        D6RefKind::Branch => RefKind::Branch,
        D6RefKind::Wip => RefKind::Wip,
        D6RefKind::Tag => RefKind::Tag,
    }
}

fn from_pg_kind(kind: RefKind) -> D6RefKind {
    match kind {
        RefKind::Main => D6RefKind::Main,
        RefKind::Branch => D6RefKind::Branch,
        RefKind::Wip => D6RefKind::Wip,
        RefKind::Tag => D6RefKind::Tag,
    }
}

fn snapshot_row_to_ledger(row: SnapshotRow) -> Result<LedgerSnapshot, D6StoreError> {
    let parents = row
        .parents
        .iter()
        .map(|p| Digest::parse(p))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(LedgerSnapshot {
        id: Digest::parse(&row.id)?,
        git_oid: GitOid::parse_hex(&row.git_oid)?,
        tree: Digest::parse(&row.tree)?,
        parents,
        project: row.project,
        created_at_ms: row.created_at_ms,
    })
}

fn digest_strings(digests: &[Digest]) -> Vec<String> {
    digests.iter().map(Digest::to_string).collect()
}

fn rows_by_digest(rows: Vec<SnapshotRow>) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
    rows.into_iter()
        .map(|row| Ok((Digest::parse(&row.id)?, snapshot_row_to_ledger(row)?)))
        .collect()
}

fn checked_seq(seq: i64) -> Result<u64, D6StoreError> {
    u64::try_from(seq).map_err(|_| D6StoreError::Ledger(format!("negative ref seq: {seq}")))
}

impl RefLedger for BorrowedPgRefLedger<'_> {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let out = self
            .0
            .record_snapshot(
                &id.to_string(),
                &git_oid.to_hex(),
                &tree.to_string(),
                &digest_strings(parents),
                project,
                created_at_ms,
            )
            .map_err(led_err)?;
        Ok(Digest::parse(&out)?)
    }

    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        let pg_rows: Vec<spawn_postgres::SnapshotRecordRow> = rows
            .iter()
            .map(|r| spawn_postgres::SnapshotRecordRow {
                id: r.id.to_string(),
                git_oid: r.git_oid.to_hex(),
                tree: r.tree.to_string(),
                parents: digest_strings(&r.parents),
                project: r.project.clone(),
                created_at_ms: r.created_at_ms,
            })
            .collect();
        self.0
            .record_snapshots(&pg_rows)
            .map_err(led_err)?
            .iter()
            .map(|id| Digest::parse(id).map_err(D6StoreError::from))
            .collect()
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot(&id.to_string())
            .map_err(led_err)?
            .map(snapshot_row_to_ledger)
            .transpose()
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot_by_oid(&git_oid.to_hex())
            .map_err(led_err)?
            .map(snapshot_row_to_ledger)
            .transpose()
    }

    fn recorded_snapshots(
        &self,
        git_oids: &[GitOid],
    ) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError> {
        let oids: Vec<String> = git_oids.iter().map(GitOid::to_hex).collect();
        self.0
            .snapshots_by_oids(&oids)
            .map_err(led_err)?
            .into_iter()
            .map(|row| {
                Ok((
                    GitOid::parse_hex(&row.git_oid)?,
                    snapshot_row_to_ledger(row)?,
                ))
            })
            .collect()
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        rows_by_digest(
            self.0
                .snapshots_by_ids(&digest_strings(ids))
                .map_err(led_err)?,
        )
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        self.0
            .snapshot_reaches(&digest_strings(roots), &target.to_string())
            .map_err(led_err)
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        self.0
            .reachable_snapshots(&digest_strings(roots))
            .map_err(led_err)?
            .into_iter()
            .map(|id| Digest::parse(&id).map_err(led_err))
            .collect()
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        rows_by_digest(
            self.0
                .reachable_snapshot_rows(&digest_strings(roots))
                .map_err(led_err)?,
        )
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let exp = expected.map(Digest::to_string);
        checked_seq(
            self.0
                .cas_ref(
                    project,
                    name,
                    to_pg_kind(kind),
                    exp.as_deref(),
                    &new_snapshot.to_string(),
                    reason,
                )
                .map_err(led_err)?,
        )
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let exp = expected_base.map(Digest::to_string);
        checked_seq(
            self.0
                .land_main_ref(
                    project,
                    name,
                    exp.as_deref(),
                    &new_snapshot.to_string(),
                    task_id,
                    reason,
                )
                .map_err(led_err)?,
        )
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.0
            .list_refs(project)
            .map_err(led_err)?
            .into_iter()
            .map(|row| {
                Ok(LedgerRef {
                    project: row.project,
                    name: row.name,
                    kind: from_pg_kind(row.kind),
                    snapshot: Digest::parse(&row.snapshot)?,
                    updated_at_ms: row.updated_at_ms,
                })
            })
            .collect()
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.0.list_d6_projects().map_err(led_err)
    }

    fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> {
        self.0
            .list_remote_checkpoint_gc_roots()
            .map_err(led_err)?
            .into_iter()
            .map(|text| Digest::parse(&text).map_err(|e| D6StoreError::InvalidInput(e.to_string())))
            .collect()
    }

    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        self.0
            .list_remote_checkpoint_gc_roots_typed()
            .map_err(led_err)
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        let retired = self
            .0
            .retire_project_refs(project, reason)
            .map_err(led_err)?;
        usize::try_from(retired)
            .map_err(|_| D6StoreError::Ledger(format!("negative retired ref count: {retired}")))
    }
}

macro_rules! delegate_pg_ref_ledger {
    ($ty:ty, |$self:ident, $op:ident| $run:expr) => {
        impl RefLedger for $ty {
            delegate_pg_ref_ledger!(@m $self, $op, $run;
                fn record_snapshot(id: &Digest, git_oid: &GitOid, tree: &Digest, parents: &[Digest], project: &str, created_at_ms: i64) -> Result<Digest, D6StoreError>;
                fn record_snapshots(rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError>;
                fn get_snapshot(id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError>;
                fn get_snapshot_by_oid(git_oid: &GitOid) -> Result<Option<LedgerSnapshot>, D6StoreError>;
                fn recorded_snapshots(git_oids: &[GitOid]) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError>;
                fn snapshots_by_ids(ids: &[Digest]) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError>;
                fn snapshot_reaches(roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError>;
                fn reachable_snapshots(roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError>;
                fn reachable_snapshot_rows(roots: &[Digest]) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError>;
                fn cas_ref(project: &str, name: &str, kind: D6RefKind, expected: Option<&Digest>, new_snapshot: &Digest, reason: &str) -> Result<u64, D6StoreError>;
                fn land_main_ref(project: &str, name: &str, expected_base: Option<&Digest>, new_snapshot: &Digest, task_id: Option<i64>, reason: &str) -> Result<u64, D6StoreError>;
                fn list_refs(project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError>;
                fn list_projects() -> Result<Vec<String>, D6StoreError>;
                fn list_extra_gc_roots() -> Result<Vec<Digest>, D6StoreError>;
                fn list_extra_gc_roots_typed() -> Result<ExtraGcRoots, D6StoreError>;
                fn retire_project_refs(project: &str, reason: &str) -> Result<usize, D6StoreError>;
            );
        }
    };
    (@m $self:ident, $op:ident, $run:expr; $(fn $name:ident($($arg:ident: $aty:ty),*) -> $ret:ty;)*) => {
        $(fn $name(&$self, $($arg: $aty),*) -> $ret {
            let $op = |pg: &PostgresStore| BorrowedPgRefLedger(pg).$name($($arg),*);
            $run
        })*
    };
}

delegate_pg_ref_ledger!(PostgresRefLedger, |self, op| op(&self.store));
delegate_pg_ref_ledger!(LazyPgRefLedger, |self, op| self.with_store(op));

fn open_cas_checked(cas_dir: &Path, pg: &PostgresStore) -> Result<CasMerkleStore, String> {
    let cas = CasMerkleStore::open(cas_dir)
        .ctx(format_args!("open D6 CAS store at {}", cas_dir.display()))?;
    crate::storage::ensure_store_gc_fence_bound(&cas, pg)?;
    Ok(cas)
}

fn locate_main_commit_repo(
    source: &str,
    oid_hex: &str,
    mirror: Option<&Path>,
    border: &spawn_host::GitBorderAdapter,
) -> Result<Option<(PathBuf, Option<MirrorHold>)>, String> {
    let has_oid = |dir: &Path| {
        border.is_importable_bare_repo(dir) && ref_commit(dir, oid_hex).as_deref() == Some(oid_hex)
    };
    if on_this_host(source) {
        let src = Path::new(source);
        if has_oid(src) {
            return Ok(Some((src.to_path_buf(), None)));
        }
        let dot_git = src.join(".git");
        if std::fs::symlink_metadata(&dot_git)
            .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            && has_oid(&dot_git)
        {
            return Ok(Some((dot_git, None)));
        }
    }
    if let Some(mirror) = mirror
        && std::fs::symlink_metadata(mirror).is_ok()
    {
        let hold = hold_safe_mirror(mirror).se()?;
        if has_oid(mirror) {
            return Ok(Some((mirror.to_path_buf(), Some(hold))));
        }
    }
    Ok(None)
}

fn bootstrap_project_main_if_absent(
    cas: &CasMerkleStore,
    ledger: &BorrowedPgRefLedger<'_>,
    project: &str,
    oid: GitOid,
    snap: &SnapshotRow,
) -> Result<(), String> {
    let has_main = || -> Result<bool, String> {
        let refs = ledger
            .list_refs(Some(project))
            .map_err(|e| format!("list D6 refs for {project}: {e}"))?;
        Ok(refs
            .iter()
            .any(|row| row.name == "main" && row.kind == D6RefKind::Main))
    };
    if has_main()? {
        return Ok(());
    }
    let snap_digest = Digest::parse(&snap.id)
        .map_err(|e| format!("parse hydrated D6 snapshot digest {}: {e}", snap.id))?;
    let _journal_lock = cas
        .lock_refs_journal()
        .map_err(|e| format!("lock D6 refs journal for {project}: {e}"))?;
    if has_main()? {
        return Ok(());
    }
    match ledger.land_main_ref(
        project,
        "main",
        None,
        &snap_digest,
        None,
        "hydrate source main",
    ) {
        Ok(seq) => cas
            .cas()
            .append_ref_journal(&JournalEntry {
                seq,
                project: project.to_string(),
                name: "main".to_string(),
                kind: D6RefKind::Main.as_str().to_string(),
                old_snapshot: None,
                new_snapshot: snap_digest,
                git_oid: oid,
                at_ms: snap.created_at_ms,
            })
            .map_err(|e| format!("append refs.journal for {project}'s main ref: {e}")),
        Err(D6StoreError::Ledger(_)) if has_main()? => Ok(()),
        Err(e) => Err(format!(
            "bootstrap D6 main ref for {project} at {}: {e}",
            oid.to_hex()
        )),
    }
}

pub(crate) fn hydrate_source_main_snapshot(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    source: &str,
    main_oid: &str,
) -> Result<Option<SnapshotRow>, String> {
    if let Some(snapshot) = store
        .get_snapshot_by_oid(main_oid)
        .map_err(|e| format!("look up the D6 snapshot of {source}'s main {main_oid}: {e}"))?
    {
        return Ok(Some(snapshot));
    }
    let Some(cas_dir) = cas_dir.filter(|dir| dir.join(spawn_cas::CAS_MARKER).is_file()) else {
        return Ok(None);
    };
    let Ok(oid) = GitOid::parse_hex(main_oid) else {
        return Ok(None);
    };
    let oid_hex = oid.to_hex();
    let ws_root = (cas_dir.file_name() == Some(OsStr::new("cas")))
        .then(|| cas_dir.parent())
        .flatten()
        .filter(|d| d.file_name() == Some(OsStr::new(".d6")))
        .and_then(|d| d.parent().filter(|p| !p.as_os_str().is_empty()))
        .map(Path::to_path_buf)
        .or_else(crate::config::workspace_root_dir);
    let mirror = ws_root
        .as_deref()
        .and_then(|root| mirror_path(root, Some(source)).ok());
    let project = mirror
        .as_ref()
        .map_or_else(|| source.to_string(), |p| p.to_string_lossy().into_owned());
    let border = spawn_host::GitBorderAdapter::new();
    let Some((import_repo, _hold)) =
        locate_main_commit_repo(source, &oid_hex, mirror.as_deref(), &border)?
    else {
        return Ok(None);
    };
    let cas = open_cas_checked(cas_dir, store)?;
    let ledger = BorrowedPgRefLedger::new(store);
    border
        .import_bare_commit(&cas, &ledger, &project, &import_repo, oid, MAIN_REF)
        .map_err(|e| format!("hydrate D6 snapshot for {source}'s main {main_oid}: {e}"))?;
    let hydrated = store.get_snapshot_by_oid(&oid_hex).map_err(|e| {
        format!("look up the hydrated D6 snapshot of {source}'s main {main_oid}: {e}")
    })?;
    if let Some(ref snap) = hydrated
        && ref_commit(&import_repo, MAIN_REF).as_deref() == Some(oid_hex.as_str())
    {
        bootstrap_project_main_if_absent(&cas, &ledger, &project, oid, snap)?;
    }
    Ok(hydrated)
}

pub(crate) fn hydrate_mirror_commit_snapshot(
    store: &PostgresStore,
    root: &Path,
    mirror: &Path,
    commit_oid: &str,
    reaching_ref: &str,
    deadline: Instant,
) -> Result<(), String> {
    if store
        .get_snapshot_by_oid(commit_oid)
        .map_err(|e| format!("look up D6 snapshot of {commit_oid}: {e}"))?
        .is_some()
    {
        return Ok(());
    }
    let cas_dir = crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root);
    if !cas_dir.join(spawn_cas::CAS_MARKER).is_file() {
        return Ok(());
    }
    let oid =
        GitOid::parse_hex(commit_oid).map_err(|e| format!("parse commit oid {commit_oid}: {e}"))?;
    let _hold = hold_safe_mirror_within(mirror, deadline).map_err(|e| e.to_string())?;
    let cas = open_cas_checked(&cas_dir, store)?;
    let ledger = BorrowedPgRefLedger::new(store);
    let project = mirror.to_string_lossy().into_owned();
    spawn_host::GitBorderAdapter::new()
        .import_bare_commit(&cas, &ledger, &project, mirror, oid, reaching_ref)
        .map_err(|e| format!("import commit {commit_oid} from {}: {e}", mirror.display()))?;
    Ok(())
}

pub(crate) fn workspace_settings_readonly(
    root: &Path,
) -> Result<crate::config::WorkspaceSettings, String> {
    let raw_backend = crate::config::env_value("SPAWN_WORKSPACE_BACKEND");
    let configured = crate::config::workspace_backend(raw_backend.as_deref())?;
    let d6 = crate::config::D6RuntimeConfig::from_env()?;
    let max_file_bytes = crate::config::workspace_max_file_bytes();
    Ok(crate::config::WorkspaceSettings::resolve(
        configured,
        root,
        &crate::config::Probes::host(),
        max_file_bytes,
    )?
    .with_d6(d6))
}

pub(crate) fn open_workspace_store_readonly(
    repo: &Path,
    root: &Path,
    pg: &Arc<PostgresStore>,
) -> Result<LocalWorkspaceStore, String> {
    workspace_settings_readonly(root)?.store_with_pg(repo, root, Arc::clone(pg))
}

fn open_d6_workspace_borrowed<'a>(
    repo: &Path,
    root: &Path,
    d6_cfg: &crate::config::D6RuntimeConfig,
    max_file_bytes: u64,
    pg: &'a PostgresStore,
) -> Result<D6Workspace<BorrowedPgRefLedger<'a>>, String> {
    let cas = Arc::new(open_cas_checked(&d6_cfg.effective_cas_dir(root), pg)?);
    let mut store = D6Workspace::new(
        repo.to_string_lossy().into_owned(),
        root,
        cas,
        Arc::new(BorrowedPgRefLedger::new(pg)),
        max_file_bytes,
    );
    if let Some(policy) = d6_cfg.l1_policy() {
        store = store.with_l1_policy(policy);
    }
    Ok(store)
}

#[cfg(test)]
pub(crate) fn read_main_copies_at(root: &Path, agent: &str) -> Option<(String, Vec<String>)> {
    use spawn_host::tree_path::TreePath;
    let bytes = std::fs::read(
        spawn_host::canonical_root(root)
            .join(".main-copies")
            .join(agent),
    )
    .ok()?;
    let mut fields = bytes.split(|&b| b == b'\0');
    if fields.next()? != b"main-copies" {
        return None;
    }
    let main = std::str::from_utf8(fields.next()?).ok()?.to_string();
    Digest::parse(&main).ok()?;
    let files = fields
        .filter(|entry| !entry.is_empty())
        .map(|entry| TreePath::from_bytes(entry).shown())
        .collect();
    Some((main, files))
}

fn rebind_d6_store(local: &LocalWorkspaceStore, pg: &Arc<PostgresStore>) -> LocalWorkspaceStore {
    let existing = local.d6_workspace();
    let ledger: DynRefLedger = Arc::new(PostgresRefLedger::new(Arc::clone(pg)));
    let mut rebuilt = D6Workspace::new(
        existing.project_name().to_string(),
        existing.root(),
        existing.store().clone(),
        Arc::new(ledger),
        existing.max_file_bytes(),
    )
    .with_extra_exclude_files(existing.extra_exclude_files().to_vec());
    if let Some(policy) = existing.l1_policy() {
        rebuilt = rebuilt.with_l1_policy(policy.clone());
    }
    LocalWorkspaceStore::from(rebuilt)
}

fn import_bare_into_d6(
    d6: &D6Workspace<DynRefLedger>,
    repo: &Path,
    reason: &str,
    label: impl std::fmt::Display,
) -> Result<(), WorkspaceError> {
    spawn_host::GitBorderAdapter::new()
        .import_bare_repo(
            d6.store(),
            d6.ledger().as_ref(),
            d6.project_name(),
            repo,
            reason,
        )
        .map(|_| ())
        .map_err(|e| unavailable(format!("{label}: {e}")))
}

fn d6_branch_head(
    d6: &D6Workspace<DynRefLedger>,
    agent: &str,
) -> Result<Option<LedgerSnapshot>, WorkspaceError> {
    d6.branch_snapshot(agent)
        .map_err(|e| unavailable(format!("read {agent} in D6: {e}")))
}

fn is_unrelated_to_main(repo: &Path, commit: &str) -> bool {
    matches!(
        crate::agent_jobs::commit_lineage(&repo.to_string_lossy(), commit, MAIN_REF),
        Ok(crate::agent_jobs::CommitLineage::Unrelated {})
    )
}

impl MissionWorkspaces {
    pub(crate) fn new(
        default: &LocalWorkspaceStore,
        root: &Path,
        store: Arc<PostgresStore>,
        factory: Factory,
    ) -> Self {
        let default = rebind_d6_store(default, &store);
        let pg = Arc::clone(&store);
        let factory: Factory = Arc::new(move |repo: &Path| rebind_d6_store(&factory(repo), &pg));
        Self {
            default: Arc::new(default),
            root: root.to_path_buf(),
            store,
            factory,
            mirrors: Mutex::new(HashMap::new()),
            refreshed: Mutex::new(HashMap::new()),
            one_shot: false,
        }
    }

    pub(crate) fn routed_store(
        &self,
        agent: &str,
    ) -> Result<Arc<LocalWorkspaceStore>, WorkspaceError> {
        self.route(agent).map(|routed| routed.store)
    }

    pub(crate) fn main_copies(&self, agent: &str) -> Option<(String, Vec<String>)> {
        self.route(agent).ok()?.store.main_copies(agent)
    }

    pub(crate) fn d6_head_clean_merge(&self, agent: &str) -> Option<(String, Vec<String>)> {
        self.routed_store(agent)
            .ok()?
            .d6_workspace()
            .head_clean_merge(agent)
    }

    pub(crate) fn d6_prior_has_work(
        &self,
        agent: &str,
        prior_commit: &str,
    ) -> Result<bool, String> {
        self.routed_store(agent)
            .se()?
            .d6_workspace()
            .prior_has_work(prior_commit)
            .se()
    }

    pub(crate) fn one_shot(
        default: &LocalWorkspaceStore,
        root: &Path,
        store: Arc<PostgresStore>,
        factory: Factory,
    ) -> Self {
        let mut one_shot = Self::new(default, root, store, factory);
        one_shot.one_shot = true;
        one_shot
    }

    fn publish_or_retry(&self, routed: &Routed, repo: &Path, source: &str, agent: &str) {
        if let Err(error) = self.publish_branch(routed, repo, source, agent) {
            eprintln!("sources: {error}");
            Self::retry_export_in_background(&self.root, routed, repo, source, agent);
        }
    }

    pub(crate) fn set_aside_when(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<SetAside, WorkspaceError> {
        let routed = self.route(branch.as_str())?;
        let set_aside = routed.store.set_aside_when(branch, start, message, ready)?;
        if let (SetAside::Created { .. }, Some((repo, source))) = (&set_aside, &routed.mirror) {
            self.publish_or_retry(&routed, repo, source, branch.as_str());
        }
        Ok(set_aside)
    }

    fn mark(&self, mirror: &Path, source: &str, agent: &str) {
        if !self.one_shot && host_directory(source) {
            crate::push::shared(source).mark(mirror, source, agent);
        }
    }

    pub(crate) fn republish(&self) -> Result<usize, String> {
        let agents = self
            .store
            .publishing_agents()
            .map_err(|e| format!("agents to publish: {e}"))?;
        let mut queued = 0;
        for (agent, source) in &agents {
            let Some(source) = source.as_deref().filter(|s| host_directory(s)) else {
                continue;
            };
            let mirror = self.root.join(".sources").join(mirror_name(source));
            if MirrorHold::safe(&mirror).is_some_and(|_hold| has_branch(&mirror, agent)) {
                crate::push::shared(source).mark(&mirror, source, agent);
                queued += 1;
            }
        }
        Ok(queued)
    }

    fn refresh_main(&self, mirror: &Path, source: &str, force: bool) {
        {
            let mut refreshed = lock_unpoison(&self.refreshed);
            let now = Instant::now();
            if !force
                && refreshed
                    .get(mirror)
                    .is_some_and(|at| now.duration_since(*at) < REFRESH_EVERY)
            {
                return;
            }
            refreshed.insert(mirror.to_path_buf(), now);
        }
        if let Err(error) = refresh(mirror, source) {
            eprintln!("sources: {error}");
        }
    }

    fn route(&self, agent: &str) -> Result<Routed, WorkspaceError> {
        let source = self
            .store
            .agent_source(agent)
            .map_err(|e| unavailable(format!("mission source of {agent}: {e}")))?;
        let Some(source) = source else {
            return Ok(Routed {
                store: self.default.clone(),
                mirror: None,
            });
        };
        let key = source.clone().unwrap_or_default();
        let mut mirrors = lock_unpoison(&self.mirrors);
        if let Some(routed) = mirrors.get(&key) {
            return Ok(routed.clone());
        }
        let repo = mirror_path(&self.root, source.as_deref())?;
        let routed = Routed {
            store: Arc::new((self.factory)(&repo)),
            mirror: source.map(|s| (repo, s)),
        };
        mirrors.insert(key, routed.clone());
        Ok(routed)
    }

    fn import_source_held(
        _hold: &MirrorHold,
        routed: &Routed,
        repo: &Path,
        source: &str,
    ) -> Result<Option<String>, WorkspaceError> {
        let d6 = routed.store.d6_workspace();
        import_bare_into_d6(
            d6,
            repo,
            "mission source",
            format_args!(
                "import the mission source {source} into D6 project {}",
                d6.project_name()
            ),
        )?;
        Ok(ref_commit(repo, MAIN_REF))
    }

    fn d6_has_main(routed: &Routed) -> bool {
        routed
            .store
            .d6_workspace()
            .main_snapshot()
            .ok()
            .flatten()
            .is_some()
    }

    fn ensure_border(
        root: &Path,
        repo: &Path,
        source: &str,
        timeout: Option<Duration>,
    ) -> Result<(), WorkspaceError> {
        if mirror_ready(repo) {
            return Ok(());
        }
        match timeout {
            Some(t) => ensure_mirror_within(root, Some(source), t)?,
            None => ensure_mirror(root, Some(source))?,
        };
        Ok(())
    }

    fn export_branch(
        routed: &Routed,
        repo: &Path,
        source: &str,
        agent: &str,
    ) -> Result<(), WorkspaceError> {
        let Some(_hold) = MirrorHold::safe(repo) else {
            return Err(unavailable(format!(
                "the mission mirror {} is not a repository of its own yet (source {source}): \
                 the export waits for the clone",
                repo.display()
            )));
        };
        let d6 = routed.store.d6_workspace();
        let Some(snap) = d6
            .branch_snapshot(agent)
            .map_err(|e| unavailable(format!("read {agent} of mission {source} in D6: {e}")))?
        else {
            return Ok(());
        };
        let git_ref = format!("refs/heads/{agent}");
        if ref_commit(repo, &git_ref).as_deref() == Some(snap.git_oid.to_hex().as_str()) {
            return Ok(());
        }
        spawn_host::GitBorderAdapter::new()
            .export_refs(
                d6.store(),
                Some(d6.ledger().as_ref()),
                repo,
                &[spawn_host::BorderRefTarget {
                    git_ref: git_ref.clone(),
                    snapshot: snap.id,
                }],
            )
            .map_err(|e| {
                unavailable(format!(
                    "export {git_ref} of mission {source} to its mirror {}: {e}",
                    repo.display()
                ))
            })?;
        Ok(())
    }

    fn publish_branch(
        &self,
        routed: &Routed,
        repo: &Path,
        source: &str,
        agent: &str,
    ) -> Result<(), WorkspaceError> {
        Self::ensure_border(&self.root, repo, source, None)?;
        Self::export_branch(routed, repo, source, agent)?;
        self.mark(repo, source, agent);
        Ok(())
    }

    fn retry_export_in_background(
        root: &Path,
        routed: &Routed,
        repo: &Path,
        source: &str,
        agent: &str,
    ) {
        let root = root.to_path_buf();
        #[cfg(test)]
        let registry_root = root.clone();
        let routed = routed.clone();
        let repo = repo.to_path_buf();
        let source = source.to_string();
        let agent = agent.to_string();
        let retry_agent = agent.clone();
        let spawned = std::thread::Builder::new()
            .name("spawn-export-retry".to_string())
            .spawn(move || {
                let agent = retry_agent;
                for attempt in 0..5u32 {
                    std::thread::sleep(Duration::from_secs(1 << attempt.min(4)));
                    let exported = Self::ensure_border(&root, &repo, &source, None)
                        .and_then(|()| Self::export_branch(&routed, &repo, &source, &agent));
                    match exported {
                        Ok(()) => {
                            if host_directory(&source) {
                                crate::push::shared(&source).mark(&repo, &source, &agent);
                            }
                            return;
                        }
                        Err(error) if attempt == 4 => {
                            eprintln!(
                                "sources: {error}; the next checkpoint of {agent} publishes it"
                            );
                        }
                        Err(_) => {}
                    }
                }
            });
        match spawned {
            Ok(handle) => {
                #[cfg(test)]
                crate::sources::test_scratch::register_retry(&registry_root, handle);
                #[cfg(not(test))]
                drop(handle);
            }
            Err(error) => eprintln!("sources: no export retry thread for {agent}: {error}"),
        }
    }

    pub(crate) fn reconcile_published(
        &self,
        agent: &str,
        workspace: Option<&WorkspaceId>,
        ready: &dyn Fn() -> Result<(), String>,
        returned: Option<&str>,
    ) -> Result<bool, WorkspaceError> {
        let routed = self.route(agent)?;
        let Some((repo, source)) = routed.mirror.clone() else {
            return match returned {
                Some(commit) => Err(unavailable(format!(
                    "{agent} has work returned from a node ({commit}) but no source to take it from"
                ))),
                None => Ok(false),
            };
        };
        let moved = self.take_published(&routed, agent, workspace, ready, returned)?;
        if let Some(commit) = returned {
            let d6 = routed.store.d6_workspace();
            let here = d6_branch_head(d6, agent)?.map(|h| h.git_oid.to_hex());
            let holds = d6.branch_reaches(agent, commit)?
                || here.as_deref().is_some_and(|here| {
                    here == commit
                        || MirrorHold::safe(&repo)
                            .is_some_and(|_hold| mirror_is_ancestor(&repo, commit, here))
                });
            if !holds
                && !MirrorHold::safe(&repo).is_some_and(|_hold| is_unrelated_to_main(&repo, commit))
            {
                return Err(unavailable(format!(
                    "{agent}'s branch here lacks its work returned from a node ({commit}): not \
                     published to {source}, or lost there"
                )));
            }
        }
        Ok(moved)
    }

    fn take_published(
        &self,
        routed: &Routed,
        agent: &str,
        workspace: Option<&WorkspaceId>,
        ready: &dyn Fn() -> Result<(), String>,
        returned: Option<&str>,
    ) -> Result<bool, WorkspaceError> {
        let Some((repo, source)) = &routed.mirror else {
            return Ok(false);
        };
        let (repo, source) = (repo.as_path(), source.as_str());
        let timeout = crate::push::REMOTE_RETURN_PROBE_TIMEOUT;
        Self::ensure_border(&self.root, repo, source, Some(timeout))?;
        let d6 = routed.store.d6_workspace();
        let hold = hold_safe_mirror_within(repo, Instant::now() + timeout)?;
        let Some(published) = fetch_published(repo, source, agent)? else {
            return Ok(false);
        };
        if let Some(head) = d6_branch_head(d6, agent)? {
            let here = head.git_oid.to_hex();
            if here == published || mirror_is_ancestor(repo, &published, &here) {
                return Ok(false);
            }
        }
        if let Some(commit) = returned
            && published != commit
            && !mirror_is_ancestor(repo, commit, &published)
            && !is_unrelated_to_main(repo, commit)
        {
            return Err(unavailable(format!(
                "{source}'s spawn/{agent} at {published} lacks {agent}'s work returned from a \
                 node ({commit}): not taken"
            )));
        }
        if d6.try_resolve_snapshot(&published)?.is_none() {
            Self::import_source_held(&hold, routed, repo, source)?;
        }
        drop(hold);
        let fast_forward = || d6.fast_forward_branch(agent, &published, workspace, ready);
        let moved = if d6_branch_head(d6, agent)?.is_some() {
            fast_forward()?
        } else {
            let branch = BranchName::new(agent).map_err(|e| unavailable(e.to_string()))?;
            match routed
                .store
                .ensure_branch(&branch, Some(published.as_str()))?
            {
                Branch::Created(_) => true,
                Branch::Existing => fast_forward()?,
            }
        };
        if moved {
            Self::export_branch(routed, repo, source, agent)?;
        }
        Ok(moved)
    }

    pub(crate) fn publish_agent(&self, agent: &str) -> Result<Option<Pushed>, WorkspaceError> {
        let routed = self.route(agent)?;
        let Some((repo, source)) = routed.mirror.clone() else {
            return Ok(None);
        };
        let exported = Self::ensure_border(&self.root, &repo, &source, None)
            .and_then(|()| Self::export_branch(&routed, &repo, &source, agent));
        if let Err(error) = exported {
            Self::retry_export_in_background(&self.root, &routed, &repo, &source, agent);
            return Err(error);
        }
        if self.one_shot {
            Ok(publish(&repo, &source, agent))
        } else {
            self.mark(&repo, &source, agent);
            Ok(None)
        }
    }
}

pub(crate) fn ensure_mirror(root: &Path, source: Option<&str>) -> Result<PathBuf, WorkspaceError> {
    match source {
        None => {
            let mirror = mirror_path(root, None)?;
            if !mirror_layout_safe(&mirror) {
                let staged = Staged::new(root, &mirror)?;
                git(&["init", "--quiet", "--bare", &staged.path.to_string_lossy()])?;
                publish_mirror(&staged, root, &mirror, None, || true)?;
            }
            Ok(mirror)
        }
        Some(source) => mission_mirror(root, source).map_err(WorkspaceError::from),
    }
}

pub(crate) fn ensure_mirror_within(
    root: &Path,
    source: Option<&str>,
    timeout: Duration,
) -> Result<PathBuf, WorkspaceError> {
    match source {
        None => ensure_mirror(root, None),
        Some(source) => {
            mission_mirror_within(root, source, Some(timeout)).map_err(WorkspaceError::from)
        }
    }
}

pub(crate) fn mission_mirror(root: &Path, source: &str) -> Result<PathBuf, MainUnread> {
    mission_mirror_within(root, source, None)
}

fn mission_mirror_within(
    root: &Path,
    source: &str,
    timeout: Option<Duration>,
) -> Result<PathBuf, MainUnread> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let mirror = mirror_path(root, Some(source)).map_err(MainUnread::Failed)?;
    let source = MissionSource::parse(source).map_err(|e| MainUnread::Failed(unavailable(e)))?;
    let source = source.as_str();
    if mirror_ready(&mirror) {
        return Ok(mirror);
    }
    let staged = Staged::new(root, &mirror).map_err(MainUnread::Failed)?;
    let target = staged.path.to_string_lossy().to_string();
    let clone = [
        "clone",
        "--quiet",
        "--bare",
        "--no-local",
        "--",
        source,
        target.as_str(),
    ];
    let cloned = match deadline {
        Some(deadline) => {
            crate::push::git_bounded(&clone, deadline.saturating_duration_since(Instant::now()))
                .map(|_| ())
                .map_err(|e| unavailable(e.to_string()))
        }
        None => git(&clone).map(|_| ()),
    };
    cloned.map_err(MainUnread::Failed)?;
    if ref_commit(&staged.path, MAIN_REF).is_none() {
        return Err(MainUnread::NoMain(source.to_string()));
    }
    if !pinned::mirror_layout_safe_at(&staged.root, staged.name.as_str()) {
        return Err(MainUnread::Failed(unavailable(format!(
            "the clone of {source} is not a repository of its own (a link in it, or borrowed \
             objects): not published"
        ))));
    }
    publish_mirror(&staged, root, &mirror, deadline, || {
        ref_commit(&mirror, MAIN_REF).is_some()
    })
    .map_err(MainUnread::Failed)?;
    Ok(mirror)
}

struct Staged {
    root: OwnedFd,
    name: String,
    path: PathBuf,
}

impl Staged {
    fn new(root: &Path, mirror: &Path) -> Result<Self, WorkspaceError> {
        let (canonical, root_fd) = pinned::open_canonical_root_dir(root, true)
            .map_err(|e| unavailable(format!("open the root {}: {e}", root.display())))?;
        if let Err(error) = pinned::open_sources_dir_at(&root_fd, false)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(sources_refused(&canonical, &error));
        }
        let mirror_name = mirror.file_name().unwrap_or_default().to_string_lossy();
        let name = fresh_name(&format!(".sources-clone-{mirror_name}"));
        let path = canonical.join(&name);
        rustix::fs::mkdirat(&root_fd, name.as_str(), Mode::from_raw_mode(0o755))
            .map_err(|e| unavailable(format!("make {}: {e}", path.display())))?;
        Ok(Self {
            root: root_fd,
            name,
            path,
        })
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = pinned::remove_entry_at(&self.root, self.name.as_str());
    }
}

fn sources_refused(canonical: &Path, error: &std::io::Error) -> WorkspaceError {
    unavailable(format!(
        "{} is not a directory of its own (a link, or a file): no mirror is made or published \
         in it ({error})",
        canonical.join(pinned::SOURCES).display()
    ))
}

fn publish_mirror(
    staged: &Staged,
    root: &Path,
    mirror: &Path,
    deadline: Option<Instant>,
    keeps: impl FnOnce() -> bool,
) -> Result<(), WorkspaceError> {
    let lock_path = mirror_lock_path(root, mirror);
    let unlocked = |e: std::io::Error| unavailable(format!("lock {}: {e}", lock_path.display()));
    let lock = spawn_host::open_lock_nofollow(&lock_path).map_err(unlocked)?;
    match deadline {
        Some(deadline) => lock_within(deadline, || lock.try_lock()),
        None => lock.lock(),
    }
    .map_err(unlocked)?;
    let sources = pinned::open_sources_dir_at(&staged.root, true)
        .map_err(|e| sources_refused(&spawn_host::canonical_root(root), &e))?;
    let name = mirror.file_name().unwrap_or_default();
    let published = publish_pinned(staged, &sources, name, keeps);
    drop(lock);
    if let Ok(Some(broken)) = &published {
        let _ = pinned::remove_entry_at(&sources, broken.as_str());
    }
    published.map(|_| ())
}

fn publish_pinned(
    staged: &Staged,
    sources: &OwnedFd,
    name: &OsStr,
    keeps: impl FnOnce() -> bool,
) -> Result<Option<String>, WorkspaceError> {
    let shown = name.to_string_lossy();
    if pinned::mirror_layout_safe_at(sources, name)
        && pinned::is_sources_of(&staged.root, sources)
        && keeps()
    {
        return Ok(None);
    }
    let broken = fresh_name(&format!(".{shown}.broken"));
    let there = rustix::fs::statat(sources, name, AtFlags::SYMLINK_NOFOLLOW).is_ok();
    if there {
        rustix::fs::renameat(sources, name, sources, broken.as_str())
            .map_err(|e| unavailable(format!("move aside the mirror .sources/{shown}: {e}")))?;
    }
    if let Err(error) = rustix::fs::renameat(&staged.root, staged.name.as_str(), sources, name) {
        let restored = if there {
            rustix::fs::renameat(sources, broken.as_str(), sources, name).map_err(|restore| {
                format!("; and putting back what was there (.sources/{broken}) failed: {restore}")
            })
        } else {
            Ok(())
        };
        return Err(unavailable(format!(
            "publish the mirror .sources/{shown}: {error}{}",
            restored.err().unwrap_or_default()
        )));
    }
    Ok(there.then_some(broken))
}

fn mirror_ready(mirror: &Path) -> bool {
    mirror_layout_safe(mirror) && ref_commit(mirror, MAIN_REF).is_some()
}

fn mirror_layout_safe(mirror: &Path) -> bool {
    let (Some(parent), Some(name)) = (mirror.parent(), mirror.file_name()) else {
        return false;
    };
    if parent.file_name().is_some_and(|dir| dir == pinned::SOURCES) {
        let Some(root) = parent.parent() else {
            return false;
        };
        let Ok((_, root_fd)) = pinned::open_canonical_root_dir(root, false) else {
            return false;
        };
        return pinned::open_sources_dir_at(&root_fd, false)
            .is_ok_and(|sources| pinned::mirror_layout_safe_at(&sources, name));
    }
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    rustix::fs::openat(
        rustix::fs::CWD,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .is_ok_and(|directory| pinned::mirror_layout_safe_at(&directory, name))
}

fn mirror_lock_path(root: &Path, mirror: &Path) -> PathBuf {
    let name = mirror.file_name().unwrap_or_default().to_string_lossy();
    spawn_host::canonical_root(root).join(format!(".sources-{name}.lock"))
}

fn mirror_lock_for(mirror: &Path) -> Option<PathBuf> {
    let directory = mirror.parent()?;
    (directory.file_name()? == ".sources")
        .then(|| {
            directory
                .parent()
                .map(|root| mirror_lock_path(root, mirror))
        })
        .flatten()
}

pub(crate) struct MirrorHold {
    _lock: Option<std::fs::File>,
}

impl MirrorHold {
    fn shared(mirror: &Path, deadline: Option<Instant>) -> std::io::Result<Self> {
        let lock = mirror_lock_for(mirror)
            .map(|path| -> std::io::Result<std::fs::File> {
                let lock = spawn_host::open_lock_nofollow(&path)?;
                match deadline {
                    Some(deadline) => lock_within(deadline, || lock.try_lock_shared())?,
                    None => lock.lock_shared()?,
                }
                Ok(lock)
            })
            .transpose()?;
        Ok(Self { _lock: lock })
    }

    fn safe(mirror: &Path) -> Option<Self> {
        hold_safe_mirror(mirror).ok()
    }
}

pub(crate) fn hold_safe_mirror(mirror: &Path) -> Result<MirrorHold, WorkspaceError> {
    hold_safe(mirror, None)
}

pub(crate) fn hold_safe_mirror_within(
    mirror: &Path,
    deadline: Instant,
) -> Result<MirrorHold, WorkspaceError> {
    hold_safe(mirror, Some(deadline))
}

fn hold_safe(mirror: &Path, deadline: Option<Instant>) -> Result<MirrorHold, WorkspaceError> {
    let hold = MirrorHold::shared(mirror, deadline)
        .map_err(|e| unavailable(format!("hold the mirror {}: {e}", mirror.display())))?;
    if !mirror_layout_safe(mirror) {
        return Err(unavailable(format!(
            "{} is not a mirror of its own (a link, in it or at its .sources, borrowed objects, \
             or no HEAD file, objects or refs of its own): nothing is read from or run on it",
            mirror.display()
        )));
    }
    Ok(hold)
}

fn lock_within(
    deadline: Instant,
    try_lock: impl Fn() -> Result<(), std::fs::TryLockError>,
) -> std::io::Result<()> {
    loop {
        match try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for the mirror's lock",
            ));
        }
        std::thread::sleep(left.min(LOCK_RETRY));
    }
}

fn fresh_name(stem: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{stem}.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

#[derive(Debug)]
pub(crate) enum MainUnread {
    NoMain(String),
    Failed(WorkspaceError),
}

impl std::fmt::Display for MainUnread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoMain(source) => write!(f, "{}", no_source_main(source)),
            Self::Failed(WorkspaceError::Unavailable(text)) => f.write_str(text),
            Self::Failed(refused) => write!(f, "{refused}"),
        }
    }
}

impl From<MainUnread> for WorkspaceError {
    fn from(unread: MainUnread) -> Self {
        match unread {
            MainUnread::NoMain(source) => no_source_main(&source),
            MainUnread::Failed(error) => error,
        }
    }
}

impl From<MainUnread> for String {
    fn from(unread: MainUnread) -> Self {
        unread.to_string()
    }
}

fn lists_main(source: &str, bound: Option<Duration>) -> Result<bool, WorkspaceError> {
    let listed = source_git(&["ls-remote", "--heads", "--", source, MAIN_REF], bound)?;
    Ok(listed.lines().any(|line| {
        line.split_once('\t')
            .is_some_and(|(_, name)| name == MAIN_REF)
    }))
}

fn no_source_main(source: &str) -> WorkspaceError {
    unavailable(format!(
        "the source {source} has no refs/heads/main: a mission's branch is its source's main, \
         never its HEAD"
    ))
}

pub(crate) fn publish(mirror: &Path, source: &str, agent: &str) -> Option<Pushed> {
    host_directory(source).then(|| crate::push::shared(source).push_now(mirror, source, agent))
}

pub(crate) fn push_recorded(
    mirror: &Path,
    source: &str,
    agent: &str,
    recorded: &str,
) -> Option<Pushed> {
    if !host_directory(source) {
        return None;
    }
    let hold = MirrorHold::safe(mirror)?;
    let head = ref_commit(mirror, &format!("refs/heads/{agent}"))?;
    (head == recorded).then(|| crate::push::push_commit_held(&hold, mirror, source, &head, agent))
}

pub(crate) fn refresh(mirror: &Path, source: &str) -> Result<(), MainUnread> {
    refresh_and(mirror, source, || Ok(()), None)
}

pub(crate) fn refresh_bounded(
    mirror: &Path,
    source: &str,
    timeout: Duration,
) -> Result<(), MainUnread> {
    refresh_and(mirror, source, || Ok(()), Some(timeout))
}

pub(crate) fn refresh_ref(
    mirror: &Path,
    source: &str,
    git_ref: &str,
) -> Result<String, WorkspaceError> {
    refresh_and(
        mirror,
        source,
        || git_dir(mirror, &["rev-parse", git_ref], None).map_err(MainUnread::Failed),
        None,
    )
    .map_err(WorkspaceError::from)
}

fn refresh_and<T>(
    mirror: &Path,
    source: &str,
    read: impl FnOnce() -> Result<T, MainUnread>,
    bound: Option<Duration>,
) -> Result<T, MainUnread> {
    let path = mirror.to_string_lossy();
    MissionSource::parse(source)
        .map_err(|e| MainUnread::Failed(unavailable(format!("not refreshing {path}: {e}"))))?;
    let _hold = MirrorHold::shared(mirror, None).map_err(|e| {
        MainUnread::Failed(unavailable(format!("not refreshing {path}: its lock: {e}")))
    })?;
    if std::fs::symlink_metadata(mirror).is_ok() && !mirror_layout_safe(mirror) {
        return Err(MainUnread::Failed(unavailable(format!(
            "not refreshing {path}: not a mirror of its own (a link, or one in it, or no HEAD file, \
             objects or refs of its own)"
        ))));
    }
    if let Err(error) = git_dir(
        mirror,
        &[
            "fetch",
            "--quiet",
            "--",
            source,
            "+refs/heads/main:refs/heads/main",
        ],
        bound,
    ) {
        if matches!(lists_main(source, bound), Ok(false)) {
            return Err(MainUnread::NoMain(source.to_string()));
        }
        return Err(MainUnread::Failed(unavailable(format!(
            "could not refresh {path} from {source}: {error}"
        ))));
    }
    read()
}

pub(crate) fn ref_commit(repo: &Path, reference: &str) -> Option<String> {
    git_dir(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{reference}^{{commit}}"),
        ],
        None,
    )
    .ok()
}

pub(crate) fn main_blob(mirror: &Path, path: &str) -> Result<Option<String>, String> {
    let _hold = hold_safe_mirror(mirror).se()?;
    let Some((_, oid)) = main_listed_blobs(mirror, path)?
        .into_iter()
        .find(|(named, _)| named == path)
    else {
        return Ok(None);
    };
    git_dir(mirror, &["cat-file", "blob", &oid], None)
        .se()
        .map(Some)
}

pub(crate) fn main_blobs(
    mirror: &Path,
    directory: &str,
    suffix: &str,
) -> Result<Vec<(String, String)>, String> {
    let _hold = hold_safe_mirror(mirror).se()?;
    let inside = format!("{}/", directory.trim_end_matches('/'));
    let mut blobs: Vec<(String, String)> = main_listed_blobs(mirror, &inside)?
        .into_iter()
        .filter(|(path, _)| path.ends_with(suffix))
        .collect();
    blobs.sort_unstable();
    blobs
        .into_iter()
        .map(|(path, oid)| {
            git_dir(mirror, &["cat-file", "blob", &oid], None)
                .se()
                .map(|t| (path, t))
        })
        .collect()
}

fn main_listed_blobs(mirror: &Path, spec: &str) -> Result<Vec<(String, String)>, String> {
    let listed = git_dir(mirror, &["ls-tree", "-z", MAIN_REF, spec], None).se()?;
    let mut blobs = Vec::new();
    for (meta, path) in listed.split('\0').filter_map(|e| e.split_once('\t')) {
        let mut fields = meta.split_whitespace();
        if fields.nth(1) != Some("blob") {
            continue;
        }
        let oid = fields.next().unwrap_or_default();
        if oid.is_empty() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "main of {} lists {path} with no object id",
                mirror.display()
            ));
        }
        blobs.push((path.to_string(), oid.to_string()));
    }
    Ok(blobs)
}

fn has_branch(repo: &Path, branch: &str) -> bool {
    ref_commit(repo, &format!("refs/heads/{branch}")).is_some()
}

fn fetch_published(
    repo: &Path,
    source: &str,
    agent: &str,
) -> Result<Option<String>, WorkspaceError> {
    let source = MissionSource::parse(source).map_err(unavailable)?;
    let branch = format!("refs/heads/spawn/{agent}");
    let path = repo.to_string_lossy().to_string();
    let timeout = crate::push::REMOTE_RETURN_PROBE_TIMEOUT;
    let wanted = format!("+{branch}:{branch}");
    if let Err(error) = crate::push::git_bounded(
        &[
            "--git-dir",
            &path,
            "fetch",
            "--quiet",
            "--no-tags",
            "--",
            source.as_str(),
            &wanted,
        ],
        timeout,
    ) {
        let unread = || {
            unavailable(format!(
                "read spawn/{agent} of {}: {error}",
                source.as_str()
            ))
        };
        if matches!(error, crate::push::Unanswered::TimedOut(_)) {
            return Err(unread());
        }
        let listed = crate::push::git_bounded(
            &[
                "--git-dir",
                &path,
                "ls-remote",
                "--heads",
                "--",
                source.as_str(),
                &branch,
            ],
            timeout,
        )
        .map_err(|listing| unavailable(format!("{}; {listing}", unread())))?;
        let named = listed
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .any(|(_, name)| name.trim_end() == branch);
        return if named { Err(unread()) } else { Ok(None) };
    }
    Ok(ref_commit(repo, &branch))
}

fn mirror_is_ancestor(repo: &Path, ancestor: &str, of: &str) -> bool {
    controller_git()
        .arg("--git-dir")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", ancestor, of])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn host_directory(source: &str) -> bool {
    let path = Path::new(source);
    !source.contains("://") && path.is_absolute() && (path.is_dir() || !path.exists())
}

static TAKE_BACK_FAILED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

pub(crate) fn source_readable(source: &str) -> bool {
    Path::new(source).is_dir()
        && git(&["ls-remote", "--heads", "--", source]).is_ok()
        && lock_unpoison(&TAKE_BACK_FAILED)
            .as_ref()
            .and_then(|marks| marks.get(source))
            .is_none_or(|at| at.elapsed() >= TAKE_BACK_MARK)
}

fn on_this_host(source: &str) -> bool {
    !source.contains("://") && Path::new(source).is_absolute()
}

fn error_text(error: &WorkspaceError) -> String {
    match error {
        WorkspaceError::Unavailable(text) => text.clone(),
        WorkspaceError::Refused { code, message } => format!("{code}: {message}"),
    }
}

pub(crate) fn restore_published(
    mirror: &Path,
    source: &str,
    agent: &str,
) -> Result<Option<String>, WorkspaceError> {
    let source = MissionSource::parse(source).map_err(unavailable)?;
    let source = source.as_str();
    let remote = pushed_ref(agent);
    let Some(_hold) = MirrorHold::safe(mirror) else {
        return Err(unavailable(format!(
            "the mirror {} is not a mirror of its own: not taken back into",
            mirror.display()
        )));
    };
    let step = |what: String| {
        move |e: WorkspaceError| unavailable(format!("{what} failed:\n{}", error_text(&e)))
    };
    let listed = git_dir(
        mirror,
        &["ls-remote", "--refs", "--", source, &remote],
        None,
    )
    .map_err(step(format!("listing {remote} in {source}")))?;
    if !listed
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(remote.as_str()))
    {
        return Ok(None);
    }
    let private = format!("refs/spawn-restore/{agent}");
    let branch = format!("refs/heads/{agent}");
    let restored = git_dir(
        mirror,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--",
            source,
            &format!("{remote}:{private}"),
        ],
        None,
    )
    .map_err(step(format!("fetching {remote} from {source}")))
    .and_then(|_| {
        ref_commit(mirror, &private).ok_or_else(|| {
            unavailable(format!(
                "{source}'s {remote} is not in {} after the fetch",
                mirror.display()
            ))
        })
    })
    .and_then(
        |head| match git_dir(mirror, &["update-ref", &branch, &head, ""], None) {
            Ok(_) => Ok(Some(head)),
            Err(_)
                if git_dir(mirror, &["rev-parse", "--verify", "--quiet", &branch], None)
                    .is_ok() =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        },
    );
    if !is_protected_task_ref(&private) {
        let _ = git_dir(mirror, &["update-ref", "-d", &private], None);
    }
    restored
}

fn commit_routed(
    routed: &Routed,
    workspace: &WorkspaceId,
    message: &str,
) -> Result<Commit, WorkspaceError> {
    let agent = workspace.sandbox();
    let taken: Mutex<Option<String>> = Mutex::new(None);
    let take_back = || -> Result<(), WorkspaceError> {
        let Some((repo, source)) = &routed.mirror else {
            return Ok(());
        };
        if !on_this_host(source) {
            return Ok(());
        }
        let restored = if Path::new(source).is_dir() {
            restore_published(repo, source, agent)
        } else {
            Err(unavailable("the source is not a directory now".to_string()))
        };
        {
            let mut guard = lock_unpoison(&TAKE_BACK_FAILED);
            let marks = guard.get_or_insert_with(HashMap::new);
            if restored.is_err() {
                marks.insert(source.clone(), Instant::now());
            } else {
                marks.remove(source);
            }
        }
        let head = restored.map_err(|e| {
            unavailable(format!(
                "take {agent} back from what was published: {}",
                error_text(&e)
            ))
        })?;
        if head.is_some() {
            import_bare_into_d6(
                routed.store.d6_workspace(),
                repo,
                "take-back",
                format_args!("import restored {agent} into D6"),
            )?;
        }
        *lock_unpoison(&taken) = head;
        Ok(())
    };
    #[cfg(test)]
    tests::before_store_commit(agent);
    let commit = routed
        .store
        .commit_or_take_back(workspace, message, &take_back)?;
    let Some(head) = taken
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    else {
        return Ok(commit);
    };
    let head = CommitId::new(head).map_err(|e| unavailable(e.to_string()))?;
    Ok(match commit {
        Commit::Created(commit) => Commit::Recreated {
            commit,
            parent: Some(head),
        },
        Commit::Unchanged => Commit::Recreated {
            commit: head.clone(),
            parent: Some(head),
        },
        recreated @ Commit::Recreated { .. } => recreated,
    })
}

pub(crate) fn fetch_pushed_into(
    mirror: &Path,
    source: &str,
    agent: &str,
    tracking: &str,
) -> Result<Option<String>, WorkspaceError> {
    fetch_pushed_into_with(mirror, source, agent, tracking, None)
}

pub(crate) fn fetch_pushed_into_bounded(
    mirror: &Path,
    source: &str,
    agent: &str,
    tracking: &str,
    timeout: Duration,
) -> Result<Option<String>, WorkspaceError> {
    fetch_pushed_into_with(mirror, source, agent, tracking, Some(timeout))
}

fn fetch_pushed_into_with(
    mirror: &Path,
    source: &str,
    agent: &str,
    tracking: &str,
    bound: Option<Duration>,
) -> Result<Option<String>, WorkspaceError> {
    let source = MissionSource::parse(source).map_err(unavailable)?;
    let source = source.as_str();
    let remote = pushed_ref(agent);
    let Some(_hold) = MirrorHold::safe(mirror) else {
        return Err(unavailable(format!(
            "the mirror {} is not a mirror of its own: not fetched into",
            mirror.display()
        )));
    };
    let listed = git_dir(
        mirror,
        &["ls-remote", "--refs", "--", source, &remote],
        bound,
    )?;
    if !listed
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(remote.as_str()))
    {
        if !is_protected_task_ref(tracking)
            && !tracking.starts_with("refs/spawn/workers/")
            && ref_commit(mirror, tracking).is_some()
        {
            let _ = git_dir(mirror, &["update-ref", "-d", tracking], None);
        }
        return Ok(None);
    }
    git_dir(
        mirror,
        &[
            "fetch",
            "--quiet",
            "--",
            source,
            &format!("+{remote}:{tracking}"),
        ],
        bound,
    )?;
    Ok(ref_commit(mirror, tracking))
}

pub(crate) fn is_protected_task_ref(ref_name: &str) -> bool {
    ref_name.starts_with("refs/spawn/tasks/")
}

impl WorkspaceStore for MissionWorkspaces {
    fn project(&self) -> &'static str {
        "missions"
    }

    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<Branch, WorkspaceError> {
        let routed = self.route(branch.as_str())?;
        let Some((repo, source)) = routed.mirror.clone() else {
            if !Self::d6_has_main(&routed) {
                let d6 = routed.store.d6_workspace();
                let repo = Path::new(d6.project_name());
                if spawn_host::GitBorderAdapter::new().is_importable_bare_repo(repo) {
                    import_bare_into_d6(
                        d6,
                        repo,
                        "default repository",
                        format_args!(
                            "import the default repository {} into D6 project {}",
                            repo.display(),
                            d6.project_name()
                        ),
                    )?;
                }
            }
            return routed.store.ensure_branch(branch, from);
        };
        let existing =
            MirrorHold::safe(&repo).is_some_and(|_hold| has_branch(&repo, branch.as_str()));
        let source_main = if existing {
            None
        } else {
            match mission_mirror(&self.root, &source) {
                Ok(repo) => {
                    match refresh(&repo, &source) {
                        Ok(()) => {}
                        Err(unread @ MainUnread::NoMain(_)) => return Err(unread.into()),
                        Err(unread) => eprintln!("sources: {unread}"),
                    }
                    let Some(hold) = MirrorHold::safe(&repo) else {
                        return Err(unavailable(format!(
                            "the mission mirror {} is not a mirror of its own: not imported",
                            repo.display()
                        )));
                    };
                    Self::import_source_held(&hold, &routed, &repo, &source)?
                }
                Err(MainUnread::Failed(error)) if Self::d6_has_main(&routed) => {
                    eprintln!("sources: {error}; starting from D6's main");
                    None
                }
                Err(unread) => return Err(unread.into()),
            }
        };
        let made = routed
            .store
            .ensure_branch(branch, from.or(source_main.as_deref()))?;
        self.publish_or_retry(&routed, &repo, &source, branch.as_str());
        Ok(made)
    }

    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        self.mount_when(branch, &|| Ok(()))
    }

    fn mount_when(
        &self,
        branch: &BranchName,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        self.route(branch.as_str())?.store.mount_when(branch, ready)
    }

    fn canonical(&self, workspace: &WorkspaceId) -> WorkspaceId {
        self.default.canonical(workspace)
    }

    fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError> {
        let routed = self.route(workspace.sandbox())?;
        let commit = commit_routed(&routed, workspace, message)?;
        if let Some((repo, source)) = &routed.mirror {
            self.publish_or_retry(&routed, repo, source, workspace.sandbox());
        }
        Ok(commit)
    }

    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        self.unmount_when(workspace, &|| Ok(()))
    }

    fn unmount_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<(), WorkspaceError> {
        let routed = self.route(workspace.sandbox())?;
        routed.store.unmount_when(workspace, ready)?;
        if let Some((repo, source)) = &routed.mirror
            && on_this_host(source)
            && Path::new(source).is_dir()
        {
            let worker_ref = spawn_host::workspace_rules::worker_head_ref(workspace.sandbox());
            let held = MirrorHold::safe(repo).map(|_hold| {
                (
                    ref_commit(repo, &worker_ref).is_some(),
                    has_branch(repo, workspace.sandbox()),
                )
            });
            if held.is_some_and(|(worker, _)| worker) {
                match crate::push::push_ref(repo, source, &worker_ref, &worker_ref) {
                    Pushed::Done => {}
                    Pushed::Rejected(why) | Pushed::RemoteRejected(why) | Pushed::Failed(why) => {
                        eprintln!("sources: push {worker_ref}: {why}");
                    }
                }
            }
            match held.map(|(_, branch)| branch) {
                Some(true) => self.publish_or_retry(&routed, repo, source, workspace.sandbox()),
                None if std::fs::symlink_metadata(repo).is_ok() => {
                    eprintln!(
                        "sources: the mission mirror {} is not a mirror of its own: not read",
                        repo.display()
                    );
                    Self::retry_export_in_background(
                        &self.root,
                        &routed,
                        repo,
                        source,
                        workspace.sandbox(),
                    );
                }
                Some(false) | None => {}
            }
        }
        Ok(())
    }

    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.route(workspace.sandbox()).map_or_else(
            |_| self.default.is_mounted(workspace),
            |routed| routed.store.is_mounted(workspace),
        )
    }

    fn merge_base(&self, workspace: &WorkspaceId) -> Result<BaseMerge, WorkspaceError> {
        self.merge_base_when(workspace, &|| Ok(()))
    }

    fn merge_base_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<BaseMerge, WorkspaceError> {
        let routed = self.route(workspace.sandbox())?;
        if let Some((repo, source)) = &routed.mirror {
            self.refresh_main(repo, source, false);
        }
        let merged = routed.store.merge_base_when(workspace, ready)?;
        if let (BaseMerge::Merged { .. }, Some((repo, source))) = (&merged, &routed.mirror) {
            self.publish_or_retry(&routed, repo, source, workspace.sandbox());
        }
        Ok(merged)
    }

    fn hold(&self, workspace: &WorkspaceId) -> Option<Hold> {
        self.route(workspace.sandbox()).ok()?.store.hold(workspace)
    }

    fn branch_head(&self, branch: &BranchName) -> Result<Option<CommitId>, WorkspaceError> {
        self.route(branch.as_str())?.store.branch_head(branch)
    }

    fn set_aside(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
    ) -> Result<SetAside, WorkspaceError> {
        self.set_aside_when(branch, start, message, &|| Ok(()))
    }

    fn notices(&self, workspace: &WorkspaceId) -> Vec<String> {
        self.route(workspace.sandbox())
            .map(|routed| routed.store.notices(workspace))
            .unwrap_or_default()
    }

    fn notices_told(&self, workspace: &WorkspaceId, notices: &[String]) {
        if let Ok(routed) = self.route(workspace.sandbox()) {
            routed.store.notices_told(workspace, notices);
        }
    }

    fn merge_main_clean(&self, branch: &BranchName) -> Result<BaseMerge, WorkspaceError> {
        let routed = self.route(branch.as_str())?;
        if let Some((repo, source)) = &routed.mirror {
            self.refresh_main(repo, source, false);
        }
        let merged = routed.store.merge_main_clean(branch)?;
        if let (BaseMerge::Merged { .. }, Some((repo, source))) = (&merged, &routed.mirror) {
            self.publish_or_retry(&routed, repo, source, branch.as_str());
        }
        Ok(merged)
    }
}

fn resolve_task_repo(
    store: &PostgresStore,
    default_repo: Option<&Path>,
    root: &Path,
    agent_id: &str,
) -> Result<Option<(PathBuf, Option<String>)>, String> {
    match store
        .agent_source(agent_id)
        .map_err(|e| format!("mission source of {agent_id}: {e}"))?
    {
        Some(source) => Ok(Some((
            mirror_path(root, source.as_deref()).map_err(|e| e.to_string())?,
            source,
        ))),
        None => Ok(default_repo.map(|repo| (repo.to_path_buf(), None))),
    }
}

pub(crate) fn task_worker_head_pinned(
    store: &PostgresStore,
    default_repo: Option<&Path>,
    root: &Path,
    agent_id: &str,
    task_id: i64,
    stage: &str,
) -> bool {
    if workspace_settings_readonly(root).is_err() {
        return false;
    }
    let Ok(Some((repo, _))) = resolve_task_repo(store, default_repo, root, agent_id) else {
        return false;
    };
    let task_ref = spawn_host::workspace_rules::task_head_ref(task_id, stage);
    store
        .list_refs(Some(repo.to_string_lossy().as_ref()))
        .is_ok_and(|refs| refs.into_iter().any(|r| r.name == task_ref))
}

pub(crate) fn agent_branch_head_with_settings(
    store: &PostgresStore,
    settings: &crate::config::WorkspaceSettings,
    root: &Path,
    agent: &str,
) -> Option<String> {
    let Ok(Some(Some(source))) = store.agent_source(agent) else {
        return None;
    };
    let branch = BranchName::new(agent).ok()?;
    if !settings.d6.effective_cas_dir(root).exists() {
        return None;
    }
    let mirror = mirror_path(root, Some(&source)).ok()?;
    open_d6_workspace_borrowed(&mirror, root, &settings.d6, settings.max_file_bytes, store)
        .ok()?
        .branch_head(&branch)
        .ok()
        .flatten()
        .map(|commit| commit.as_str().to_string())
}

pub(crate) fn persist_task_worker_commits(
    store: &PostgresStore,
    default_repo: Option<&Path>,
    root: &Path,
    agent_id: &str,
    task_id: i64,
    stage: &str,
) -> Result<Option<String>, String> {
    let settings = workspace_settings_readonly(root)?;
    let Some((repo, _)) = resolve_task_repo(store, default_repo, root, agent_id)? else {
        return Ok(None);
    };
    let task_ref = spawn_host::workspace_rules::task_head_ref(task_id, stage);
    let d6 = open_d6_workspace_borrowed(&repo, root, &settings.d6, settings.max_file_bytes, store)?;
    d6.pin_worker_head(agent_id, None, &[&task_ref])
        .map(|commit| commit.map(|id| id.as_str().to_string()))
        .map_err(|e| format!("pin {task_ref}: {e}"))
}

impl Drop for MissionWorkspaces {
    fn drop(&mut self) {
        if !self.one_shot {
            crate::push::flush_shared();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{
        MissionSource, ensure_mirror, mirror_name, mirror_path, port_is_digits, restore_published,
        test_git as git,
    };

    use crate::push::{Pushed, push_branch};

    use spawn_core::id::BranchName;

    use spawn_core::port::{Commit, WorkspaceError, WorkspaceStore};

    use std::path::Path;

    /// A test's step between the routed commit's start and the store's
    /// lock, given the agent.
    type Step = Box<dyn FnOnce(&str)>;

    thread_local! {
        /// What [`before_store_commit`] runs on this thread, once.
        static BEFORE_STORE: std::cell::RefCell<Option<Step>> =
            const { std::cell::RefCell::new(None) };
    }

    /// The pause [`super::commit_routed`] makes right before the store
    /// (R6): a test deletes the branch there, as another writer could
    /// between a pass's first look and the store's lock.
    pub(super) fn before_store_commit(agent: &str) {
        if let Some(step) = BEFORE_STORE.with(|step| step.borrow_mut().take()) {
            step(agent);
        }
    }

    /// One bare-Git mirror checkpoint of `agent`: commits a new file and updates `refs/heads/<agent>`.
    fn checkpoint(mirror: &Path, agent: &str, file: &str) -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mirror_s = mirror.to_string_lossy().to_string();
        let work = mirror
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("ckpt-{agent}-{n}"));
        let _ = std::fs::remove_dir_all(&work);
        let work_s = work.to_string_lossy().to_string();
        let branch_ref = format!("refs/heads/{agent}");
        let exists = git(&[
            "--git-dir",
            &mirror_s,
            "rev-parse",
            "--verify",
            "--quiet",
            &branch_ref,
        ])
        .is_ok();
        let checkout_ref = if exists {
            format!("refs/remotes/origin/{agent}")
        } else {
            "refs/remotes/origin/main".to_string()
        };
        git(&["clone", "-q", &mirror_s, &work_s]).expect("clone mirror");
        git(&["-C", &work_s, "checkout", "-q", "-B", agent, &checkout_ref]).expect("checkout");
        std::fs::write(work.join(file), file).expect("write");
        git(&["-C", &work_s, "add", "-A"]).expect("add");
        git(&[
            "-C",
            &work_s,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "work",
        ])
        .expect("commit");
        let oid = git(&["-C", &work_s, "rev-parse", "HEAD"]).expect("oid");
        git(&[
            "-C",
            &work_s,
            "push",
            "-q",
            &mirror_s,
            &format!("HEAD:{branch_ref}"),
        ])
        .expect("push to mirror");
        let _ = std::fs::remove_dir_all(&work);
        oid
    }

    /// A source with one commit on `main` under a new `base`, and this
    /// host's mirror of it (under `<base>/host`), with `agent_x` checkpointed
    /// once and published: `(source, mirror)`.
    fn published_source(base: &Path) -> (String, std::path::PathBuf) {
        let _ = std::fs::remove_dir_all(base);
        let seed = base.join("seed");
        std::fs::create_dir_all(&seed).expect("seed directory");
        let seed_path = seed.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
        std::fs::write(seed.join("README.md"), "base\n").expect("write");
        git(&["-C", &seed_path, "add", "-A"]).expect("add");
        git(&[
            "-C",
            &seed_path,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "base",
        ])
        .expect("commit");
        let source = base.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed_path, &source]).expect("bare source");
        let root = base.join("host");
        let mirror = ensure_mirror(&root, Some(&source)).expect("mirror");
        checkpoint(&mirror, "agent_x", "one.txt");
        assert_eq!(push_branch(&mirror, &source, "agent_x"), Pushed::Done);
        (source, mirror)
    }

    #[test]
    fn a_source_that_names_a_transport_command_is_refused_by_spawn() {
        let base = std::env::temp_dir().join(format!("spawn-h5-repro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let marker = base.join("ran");
        let source = format!("ext::sh -c touch% {}", marker.display());
        let refused = ensure_mirror(&base, Some(&source)).expect_err("not a source");
        let text = refused.to_string();
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&base);
        // `git clone: …` is git's refusal (its text is localized); Spawn's
        // own refusal names the source before any git runs.
        assert!(
            !text.contains("git clone:"),
            "only git's own default stood between the source and a command: {text}"
        );
    }

    #[test]
    fn a_source_is_an_absolute_path_or_an_https_or_ssh_url() {
        for good in [
            "/srv/widget.git",
            "/home/me/my repo",
            "https://github.com/acme/widget.git",
            "ssh://git@github.com/acme/widget.git",
            "git@github.com:acme/widget.git",
            "deploy_bot@git.example.org:team/x.git",
        ] {
            assert_eq!(
                MissionSource::parse(good).map(|source| source.as_str().to_string()),
                Ok(good.to_string()),
                "{good}"
            );
        }
        for bad in [
            "",
            "ext::sh -c touch% /tmp/x",
            "fd::3",
            "file:///srv/widget.git",
            "http://github.com/acme/widget.git",
            "git://github.com/acme/widget.git",
            "widget",
            "../widget",
            "-uhelp",
            "--upload-pack=touch /tmp/x",
            "https://-oProxyCommand=x/repo",
            "https:///etc/passwd",
            "https://host/a b",
            "https://host/a\nb",
            "ssh://host/\u{0}",
            "-u@host:path",
            "git@-host:path",
            "git@host:-path",
            "git@host::path",
            "ext@host:path with space",
            "/srv/a\u{7}b",
        ] {
            assert!(MissionSource::parse(bad).is_err(), "{bad:?}");
        }
        assert!(MissionSource::parse(&format!("/{}", "a".repeat(5000))).is_err());
    }

    /// Objective 171: a URL carrying credentials is refused by name,
    /// without repeating them; an ssh user alone, an @ in a path and an
    /// scp-style source are no credential.
    #[test]
    fn a_source_url_carrying_credentials_is_refused_by_name() {
        let token = "ghp_171madeup0123456789abcdefghijklmnopq";
        for (bad, secret) in [
            (
                format!("https://user:{token}@git.example.org/acme/r.git"),
                token,
            ),
            (format!("https://{token}@git.example.org/acme/r.git"), token),
            (
                "https://deploy:hunter171@github.com:443/acme/r.git".to_string(),
                "hunter171",
            ),
            (
                "ssh://git:hunter171@git.example.org/acme/r.git".to_string(),
                "hunter171",
            ),
        ] {
            let error = MissionSource::parse(&bad).expect_err(&bad);
            assert!(error.contains("carries credentials"), "{error}");
            assert!(error.contains("credential helper"), "{error}");
            assert!(!error.contains(secret), "{error}");
        }
        for good in [
            "ssh://git@github.com/acme/widget.git",
            "ssh://git@github.com:2222/acme/widget.git",
            "https://git.example.org/acme/r@2.git",
            "https://git.example.org:8443/acme/r.git",
            "https://[2001:db8::1]:443/acme/r.git",
            "https://[2001:db8::1]/acme/r.git",
            "git@github.com:acme/widget.git",
        ] {
            assert_eq!(
                MissionSource::parse(good).map(|source| source.as_str().to_string()),
                Ok(good.to_string()),
                "{good}"
            );
        }
    }

    /// cc-astra A76, A83 and rev-g's F1 to F3: no refusal repeats a
    /// credential, whatever its form and whichever rule refuses it; a port
    /// that is not digits from 1 to 65535 is refused; only a plain absolute
    /// path is shown.
    #[test]
    fn no_refusal_repeats_a_credential_in_any_form() {
        let opaque = "Zq81mPW04xLrT7vKjHc2NdYb";
        let digits = "8675309123456";
        let long = "a".repeat(4200);
        let cases = [
            format!("https://{opaque}@git.example.org/acme/r.git"),
            format!("https://deploy:{digits}@git.example.org/acme/r.git"),
            format!("https://u:{opaque}@git.example.org/{long}"),
            format!("ftp://u:{opaque}@git.example.org/acme/r.git"),
            format!("u:{digits}@git.example.org"),
            format!("u:{opaque}@git.example.org/x://y"),
            format!("https://u:abc/{opaque}@git.example.org/r b.git"),
            format!("ftp://u:abc/{opaque}@git.example.org/r.git"),
            format!("https://u:abc/{opaque}@git.example.org/r.git"),
            format!("https://user:{opaque}/r.git"),
            format!("ssh://git@git.example.org:{opaque}/r"),
            format!("https://user:{digits}/r.git"),
            format!("oauth2:{opaque}"),
            opaque.to_string(),
            format!("http://oauth2:{opaque}/r.git"),
            format!("HTTPS://user:{opaque}/r.git"),
            format!("SSH://git@git.example.org:{opaque}/r"),
            format!("git://git.example.org:{opaque}/r"),
            format!("https://u/{opaque}@git.example.org/r b.git"),
            format!("https://user:{opaque}:443/r b.git"),
            format!("https://user:{opaque}:443/r.git"),
            format!("ssh://git@git.example.org:{digits}:22/r"),
            format!("/srv/u:{opaque}@git.example.org\u{1}"),
            format!("/srv/{opaque}@git.example.org\u{1}"),
            format!("ssh://deploy:{digits}@git.example.org/acme/r.git"),
            format!("https://[2001:db8::1]:{opaque}/acme/r.git"),
        ];
        for bad in &cases {
            let error = MissionSource::parse(bad).expect_err(bad);
            assert!(
                !error.contains(opaque) && !error.contains(digits),
                "{bad:?}: {error}"
            );
        }
        let overlength = MissionSource::parse(&cases[2]).expect_err("overlength");
        assert_eq!(
            overlength,
            format!("a source is at most 4096 bytes, not {}", cases[2].len())
        );
        let port = MissionSource::parse(&cases[9]).expect_err("port");
        assert!(port.contains("port"), "{port}");
        assert!(port.contains("scheme https://"), "{port}");
        assert!(
            MissionSource::parse(&cases[13])
                .expect_err("pasted")
                .contains("no scheme")
        );
        // A plain absolute path is shown; ports 1 to 65535 in digits are
        // taken, any other refused.
        let plain = MissionSource::parse("/srv/a\u{7}b").expect_err("control");
        assert!(plain.contains(r#""/srv/a\u{7}b""#), "{plain}");
        for port in ["1", "22", "65535"] {
            let good = format!("https://git.example.org:{port}/r.git");
            assert!(MissionSource::parse(&good).is_ok(), "{good}");
        }
        for port in ["0", "65536", "abc", "", "00000022", "+22"] {
            let bad = format!("https://git.example.org:{port}/r.git");
            assert!(MissionSource::parse(&bad).is_err(), "{bad}");
            assert!(
                !port_is_digits(&format!("git.example.org:{port}")),
                "{port}"
            );
        }
        assert!(!port_is_digits("[2001:db8::1]:x"));
        assert!(!port_is_digits("[2001:db8::1"));
        assert!(port_is_digits("git@[2001:db8::1]:22"));
    }

    #[test]
    fn mirrors_are_named_by_source_and_unique() {
        let a = mirror_name("https://github.com/acme/widget.git");
        let b = mirror_name("/home/me/widget");
        assert!(a.starts_with("widget-") && a.to_lowercase().ends_with(".git"));
        assert!(b.starts_with("widget-"));
        assert_ne!(a, b);
        assert!(mirror_name("git@host:team/x y.git").starts_with("xy-"));
    }

    fn rev(mirror: &Path, reference: &str) -> Option<String> {
        git(&[
            "--git-dir",
            &mirror.to_string_lossy(),
            "rev-parse",
            "--verify",
            "--quiet",
            reference,
        ])
        .ok()
    }

    fn delete_ref(repo: &Path, reference: &str) {
        git(&[
            "--git-dir",
            &repo.to_string_lossy(),
            "update-ref",
            "-d",
            reference,
        ])
        .expect("delete the ref");
    }

    /// Objective 205: a branch gone from a mission's mirror is taken back
    /// from what this host published. Nothing published: `None`. Published:
    /// the pushed head, made the branch, and no private ref left. A branch
    /// that is there is never moved. A source that cannot be read (R5: gone)
    /// is an error, and leaves no branch.
    #[test]
    fn a_branch_gone_from_the_mirror_is_taken_back_from_what_was_published() {
        let base =
            std::env::temp_dir().join(format!("spawn-sources-take-back-{}", std::process::id()));
        let (source, mirror) = published_source(&base);
        let pushed = rev(&mirror, "refs/heads/agent_x").expect("the published head");
        let private = "refs/spawn-restore/agent_x";

        assert_eq!(
            restore_published(&mirror, &source, "agent_y").expect("read"),
            None,
            "nothing published"
        );
        delete_ref(&mirror, "refs/heads/agent_x");
        assert_eq!(
            restore_published(&mirror, &source, "agent_x").expect("taken back"),
            Some(pushed.clone())
        );
        assert_eq!(rev(&mirror, "refs/heads/agent_x"), Some(pushed.clone()));
        assert_eq!(rev(&mirror, private), None, "no private ref left");

        // There: never moved.
        let main = rev(&mirror, "refs/heads/main").expect("main");
        git(&[
            "--git-dir",
            &mirror.to_string_lossy(),
            "update-ref",
            "refs/heads/agent_x",
            &main,
        ])
        .expect("move");
        assert_eq!(
            restore_published(&mirror, &source, "agent_x").expect("read"),
            None
        );
        assert_eq!(rev(&mirror, "refs/heads/agent_x"), Some(main));
        assert_eq!(rev(&mirror, private), None);

        // The source gone: an error, and no branch.
        delete_ref(&mirror, "refs/heads/agent_x");
        let away = format!("{source}.away");
        std::fs::rename(&source, &away).expect("move the source away");
        assert!(restore_published(&mirror, &source, "agent_x").is_err());
        assert_eq!(rev(&mirror, "refs/heads/agent_x"), None);
        std::fs::rename(&away, &source).expect("move it back");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A bare repository whose `main` holds a README and a source file.
    fn backend_repo(base: &Path) -> std::path::PathBuf {
        let seed = base.join("seed");
        std::fs::create_dir_all(seed.join("src")).expect("seed directory");
        let seed_path = seed.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
        std::fs::write(seed.join("README.md"), "base\n").expect("write");
        std::fs::write(seed.join("src/lib.rs"), "fn lib() {}\n").expect("write");
        git(&["-C", &seed_path, "add", "-A"]).expect("add");
        git(&["-C", &seed_path, "commit", "-qm", "base"]).expect("commit");
        let repo = base.join("default.git");
        git(&["clone", "-q", "--bare", &seed_path, &repo.to_string_lossy()]).expect("bare");
        repo
    }

    /// D6: a source that has no `refs/heads/main` is refused at the clone
    /// and at the refresh, by name; nothing follows its `HEAD`.
    #[test]
    fn a_source_without_main_is_refused_never_followed_at_head() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-no-main-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let seed = base.join("trunk-only");
        std::fs::create_dir_all(&seed).expect("seed directory");
        let seed_path = seed.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=trunk", &seed_path]).expect("init");
        std::fs::write(seed.join("TRUNK_ONLY_MARKER.txt"), "z\n").expect("write");
        git(&["-C", &seed_path, "add", "-A"]).expect("add");
        git(&[
            "-C",
            &seed_path,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "trunk only",
        ])
        .expect("commit");

        let root = base.join("root");
        let error =
            ensure_mirror(&root, Some(&seed_path)).expect_err("a source with no main is refused");
        let message = error.to_string();
        assert!(message.contains(&seed_path), "{message}");
        assert!(message.contains("refs/heads/main"), "{message}");
        let mirror = mirror_path(&root, Some(&seed_path)).expect("mirror path");
        assert!(
            !mirror.exists(),
            "the refused clone leaves no mirror behind: {}",
            mirror.display()
        );

        // A source read again by a refresh is refused the same way.
        let error = super::refresh(&mirror, &seed_path).expect_err("refresh refuses too");
        assert!(
            matches!(&error, super::MainUnread::NoMain(source) if *source == seed_path),
            "{error}"
        );
        let message = error.to_string();
        assert!(message.contains(&seed_path), "{message}");
        assert!(message.contains("refs/heads/main"), "{message}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The Git backend through [`MissionWorkspaces`], for an agent no mission
    /// owns (routed to the default store): mount, cancelled mount, hold,
    /// checkpoint, set-aside (waiting, then made, then the same answer again)
    /// and unmount. (Native D6 lifecycle is covered by
    /// `mission_workspaces_d6_native_lifecycle_with_l1_tmpfs_and_zero_git`.)
    #[test]
    #[allow(clippy::too_many_lines)] // one backend's whole run, step by step
    fn every_engine_runs_alike_through_the_mission_store() {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};
        use spawn_core::port::{MOUNT_CANCELLED, SetAside, UNMOUNT_IN_USE};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("backends");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect and migrate"),
        );
        let base =
            std::env::temp_dir().join(format!("spawn-sources-backends-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = backend_repo(&base);
        let configured = WorkspaceBackend::D6;
        let root = base.join("d6");
        let settings = WorkspaceSettings::resolve(
            configured,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve d6");
        let name = settings.active.name();
        let cas_dir = settings.d6.effective_cas_dir(&root);
        let cas = std::sync::Arc::new(spawn_host::CasMerkleStore::open(&cas_dir).expect("cas"));
        let seed_ledger = super::PostgresRefLedger::new(std::sync::Arc::clone(&store));
        spawn_host::GitBorderAdapter::new()
            .import_bare_repo(
                &cas,
                &seed_ledger,
                &repo.to_string_lossy(),
                &repo,
                "seed backend test",
            )
            .expect("import bare repo into d6");
        let workspaces = settings.one_shot(&repo, &root, store.clone());
        let agent = format!("agent_backend_{name}");
        let branch = BranchName::new(agent.as_str()).expect("branch");
        workspaces.ensure_branch(&branch, None).expect("branch");
        let cancelled = workspaces.mount_when(&branch, &|| Err("not now".to_string()));
        assert!(
            matches!(&cancelled, Err(WorkspaceError::Refused { code, .. }) if code == MOUNT_CANCELLED),
            "{name}: {cancelled:?}"
        );
        let workspace = workspaces.mount_when(&branch, &|| Ok(())).expect("mount");
        assert!(workspaces.is_mounted(&workspace), "{name}");
        assert!(workspaces.hold(&workspace).is_some(), "{name}");
        let routed = workspaces.route(&agent).expect("routed");
        assert_eq!(routed.store.backend_name(), name);
        assert!(routed.mirror.is_none(), "no mission: the default store");
        let view = std::path::PathBuf::from(workspace.path());
        std::fs::write(view.join("README.md"), "changed\n").expect("write");
        std::fs::create_dir_all(view.join("target/.transcripts")).expect("target");
        std::fs::write(view.join("target/.transcripts/t.jsonl"), "{}\n").expect("write");
        assert!(matches!(
            workspaces.commit(&workspace, "work").expect("commit"),
            Commit::Created(_)
        ));
        std::fs::write(view.join("loose.txt"), "loose\n").expect("write");

        let waits = workspaces.set_aside_when(&branch, None, "spawn: set aside #1", &|| {
            Err("a turn runs".to_string())
        });
        assert!(
            matches!(&waits, Err(WorkspaceError::Refused { code, .. }) if code == spawn_host::SET_ASIDE_WAITS),
            "{name}: {waits:?}"
        );
        assert!(view.join("loose.txt").is_file(), "{name}: nothing changed");
        let made = workspaces
            .set_aside_when(&branch, None, "spawn: set aside #1", &|| Ok(()))
            .expect("set aside");
        let SetAside::Created { commit, files, .. } = &made else {
            panic!("{name}: {made:?}");
        };
        assert_eq!(files, &["README.md", "loose.txt"], "{name}");
        let d6 = routed.store.d6_workspace();
        let main_snap = d6.main_snapshot().expect("main").expect("main exists");
        let aside_snap = d6.resolve_snapshot(commit.as_str()).expect("aside snap");
        assert_eq!(aside_snap.tree, main_snap.tree, "{name}");
        assert_eq!(
            std::fs::read_to_string(view.join("README.md")).expect("read"),
            "base\n",
            "{name}"
        );
        assert!(!view.join("loose.txt").exists(), "{name}");
        // The transcript under the build output is never touched.
        assert!(view.join("target/.transcripts/t.jsonl").is_file(), "{name}");
        assert_eq!(
            workspaces
                .set_aside_when(&branch, None, "spawn: set aside #1", &|| Ok(()))
                .expect("again"),
            made,
            "{name}"
        );
        assert_eq!(
            workspaces.commit(&workspace, "idle").expect("commit"),
            Commit::Unchanged,
            "{name}"
        );
        let busy = workspaces.unmount_when(&workspace, &|| {
            Err(WorkspaceError::Refused {
                code: UNMOUNT_IN_USE.to_string(),
                message: "in use".to_string(),
            })
        });
        assert!(busy.is_err() && workspaces.is_mounted(&workspace), "{name}");
        std::fs::remove_dir_all(view.join("target")).expect("clean");
        workspaces
            .unmount_when(&workspace, &|| Ok(()))
            .expect("unmount");
        assert!(!workspaces.is_mounted(&workspace), "{name}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mission_workspaces_d6_native_lifecycle_with_l1_tmpfs_and_zero_git() {
        use crate::config::{D6RuntimeConfig, Probes, WorkspaceBackend, WorkspaceSettings};

        let schema = spawn_postgres::testing::TestSchema::new("mw_d6_native");
        let store = std::sync::Arc::new(schema.store());
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-d6-native-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let tmpfs_dir = std::path::PathBuf::from(format!(
            "/dev/shm/spawn-d6-step7-mw-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&tmpfs_dir);
        std::fs::create_dir_all(&base).expect("base");

        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve")
        .with_d6(D6RuntimeConfig {
            cas_dir: None,
            tmpfs_root: Some(tmpfs_dir.clone()),
            tmpfs_budget_mb: Some(128),
        });
        settings.claim(&root).expect("claim d6");

        let mission = store
            .mission_add(
                "d6 native mission",
                &serde_json::json!(["https://example.invalid/d6/proj.git"]),
                "human",
            )
            .expect("mission_add");
        let _ = store
            .task_assign(mission, "ephemeral", "agent_mw_d6", "d6 work", "default")
            .expect("task_assign");

        let default_proj = base.join("nonexistent-default.git");
        let factory = settings.factory(&root);
        let workspaces =
            super::MissionWorkspaces::new(&factory(&default_proj), &root, store.clone(), factory);
        let branch = BranchName::new("agent_mw_d6").expect("branch");
        workspaces
            .ensure_branch(&branch, None)
            .expect("ensure_branch");
        let ws = workspaces.mount_when(&branch, &|| Ok(())).expect("mount");
        assert!(workspaces.is_mounted(&ws));
        assert!(
            Path::new(ws.path()).starts_with(spawn_host::canonical_root(&tmpfs_dir)),
            "expected L1 tmpfs mount under {}, got {}",
            tmpfs_dir.display(),
            ws.path()
        );
        assert!(workspaces.hold(&ws).is_some());

        std::fs::write(
            Path::new(ws.path()).join("lib.rs"),
            "pub fn ok() -> bool { true }\n",
        )
        .expect("write");
        assert!(matches!(
            workspaces.commit(&ws, "d6 native commit").expect("commit"),
            Commit::Created(_)
        ));
        assert_eq!(
            workspaces.commit(&ws, "noop").expect("noop"),
            Commit::Unchanged
        );
        let routed = workspaces.route(branch.as_str()).expect("routed");
        assert_eq!(routed.store.backend_name(), "d6");
        assert!(routed.store.d6_workspace().l1_policy().is_some());
        assert!(routed.store.d6_l1_reserved_bytes() > 0);
        assert!(
            !root.join(".sources").exists(),
            "native D6 route must never clone git mirrors under .sources"
        );
        workspaces.unmount_when(&ws, &|| Ok(())).expect("unmount");
        assert!(!workspaces.is_mounted(&ws));
        assert!(!store.list_refs(None).expect("list_refs").is_empty());

        let _ = std::fs::remove_dir_all(&tmpfs_dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A bare source repository under `base` whose `refs/heads/main` holds
    /// one commit: the source and that commit.
    fn seeded_source(base: &Path) -> (String, String) {
        let git = |arguments: &[&str]| super::test_git(arguments).expect("git");
        let seed = base.join("seed").to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed]);
        std::fs::write(base.join("seed/README.md"), "base\n").expect("write");
        git(&["-C", &seed, "add", "-A"]);
        git(&[
            "-C",
            &seed,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "base",
        ]);
        let source = base.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed, &source]);
        let head = git(&["--git-dir", &source, "rev-parse", "refs/heads/main"]);
        (source, head)
    }

    /// The names in `root`'s `.sources`.
    fn sources_names(root: &Path) -> Vec<String> {
        std::fs::read_dir(root.join(".sources"))
            .expect(".sources")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// A link where the mirror goes, even to a whole repository holding
    /// `refs/heads/main`, is no mirror of this root's: a clone replaces the
    /// link, and the repository it pointed at is left as it was. A link
    /// where the publishing lock goes is never opened through: the mirror
    /// is refused, and the file it points at keeps its bytes.
    #[test]
    fn links_where_the_mirror_or_its_lock_goes_are_never_followed() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-linked-mirror-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let (source, head) = seeded_source(&base);
        let elsewhere = base.join("elsewhere.git").to_string_lossy().to_string();
        super::test_git(&["clone", "-q", "--bare", &source, &elsewhere]).expect("clone");
        std::fs::write(Path::new(&elsewhere).join("marker"), "elsewhere\n").expect("marker");
        let root = base.join("root");
        let mirror = super::mirror_path(&root, Some(&source)).expect("the mirror's path");
        let timeout = std::time::Duration::from_secs(30);

        std::fs::create_dir_all(root.join(".sources")).expect(".sources");
        std::os::unix::fs::symlink(&elsewhere, &mirror).expect("a linked mirror");
        assert!(!super::mirror_ready(&mirror));
        let replaced =
            super::ensure_mirror_within(&root, Some(&source), timeout).expect("replaced");
        assert_eq!(replaced, mirror);
        let meta = std::fs::symlink_metadata(&mirror).expect("the mirror");
        assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{meta:?}");
        assert_eq!(
            super::ref_commit(&mirror, "refs/heads/main"),
            Some(head.clone())
        );
        assert!(!mirror.join("marker").exists());
        assert_eq!(
            std::fs::read_to_string(Path::new(&elsewhere).join("marker")).expect("kept"),
            "elsewhere\n"
        );
        assert_eq!(
            super::ref_commit(Path::new(&elsewhere), "refs/heads/main"),
            Some(head)
        );
        assert_eq!(sources_names(&root).len(), 1, "{:?}", sources_names(&root));

        std::fs::remove_dir_all(root.join(".sources")).expect("remove .sources");
        let kept = base.join("kept.txt");
        std::fs::write(&kept, "keep\n").expect("kept");
        let lock = super::mirror_lock_path(&root, &mirror);
        std::fs::remove_file(&lock).expect("the lock file");
        std::os::unix::fs::symlink(&kept, &lock).expect("a linked lock");
        let refused = super::ensure_mirror_within(&root, Some(&source), timeout);
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(std::fs::read_to_string(&kept).expect("kept"), "keep\n");
        assert!(std::fs::symlink_metadata(&mirror).is_err(), "no mirror");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A mirror that is a link to another repository holding the agent's
    /// branch, worker ref and main at a commit of its own is never taken at
    /// its word: a fork does not
    /// read the branch there as existing (the mirror is cloned over, and
    /// the branch starts from the source's main), and an unmount pushes
    /// nothing from it to the source.
    #[test]
    fn a_linked_mirror_is_never_read_at_a_fork_or_pushed_from_at_an_unmount() {
        let base =
            crate::sources::test_scratch::ScratchBase::wrap(std::env::temp_dir().join(format!(
                "spawn-sources-linked-mirror-reads-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            )));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let mission = mission_on_source(&base, "mw_linked_mirror_reads");
        let agent = mission.agent.as_str();
        let main = super::ref_commit(Path::new(&mission.source), "refs/heads/main")
            .expect("the source's main");
        let worker_ref = spawn_host::workspace_rules::worker_head_ref(agent);
        let elsewhere = base.join("elsewhere.git");
        let path = elsewhere.to_string_lossy().to_string();
        super::test_git(&["clone", "-q", "--bare", &mission.source, &path]).expect("clone");
        let theirs = super::test_git(&[
            "--git-dir",
            &path,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit-tree",
            &format!("{main}^{{tree}}"),
            "-p",
            &main,
            "-m",
            "elsewhere",
        ])
        .expect("a commit elsewhere");
        for reference in [
            "refs/heads/main".to_string(),
            format!("refs/heads/{agent}"),
            worker_ref.clone(),
        ] {
            super::test_git(&["--git-dir", &path, "update-ref", &reference, &theirs])
                .expect("a ref elsewhere");
        }
        let mirror = super::mirror_path(&mission.root, Some(&mission.source)).expect("mirror");
        let link = || {
            std::fs::create_dir_all(mirror.parent().expect("the mirror's parent"))
                .expect(".sources");
            std::os::unix::fs::symlink(&elsewhere, &mirror).expect("a linked mirror");
        };

        link();
        let branch = BranchName::new(agent).expect("branch");
        mission
            .workspaces
            .ensure_branch(&branch, None)
            .expect("forked");
        assert!(super::mirror_ready(&mirror), "cloned over the link");
        let head = mission
            .workspaces
            .branch_head(&branch)
            .expect("read")
            .expect("a head");
        assert_eq!(head.as_str(), main, "from the source's main");

        let ws = mission
            .workspaces
            .mount_when(&branch, &|| Ok(()))
            .expect("mount");
        std::fs::remove_dir_all(&mirror).expect("the mirror goes");
        link();
        mission.workspaces.unmount(&ws).expect("unmounted");
        assert_eq!(
            super::ref_commit(Path::new(&mission.source), &worker_ref),
            None,
            "nothing pushed from the linked repository"
        );
        assert_eq!(super::ref_commit(&elsewhere, &worker_ref), Some(theirs));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A mission on a [`seeded_source`] under `base`, and the agent whose
    /// first task binds its workspace to it, under a D6 root claimed there.
    struct OnSource {
        workspaces: super::MissionWorkspaces,
        root: std::path::PathBuf,
        source: String,
        agent: String,
        /// Dropped last, after the store the workspaces hold.
        _schema: spawn_postgres::testing::TestSchema,
    }

    /// [`OnSource`] for the test `label` names.
    fn mission_on_source(base: &Path, label: &str) -> OnSource {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};

        let schema = spawn_postgres::testing::TestSchema::new(label);
        let store = std::sync::Arc::new(schema.store());
        let (source, _) = seeded_source(base);
        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve");
        settings.claim(&root).expect("claim d6");
        let mission = store
            .mission_add(label, &serde_json::json!([source]), "human")
            .expect("mission_add");
        let task = store
            .task_assign(mission, "ephemeral", "agent_on_source", "work", "default")
            .expect("task_assign");
        let facts = store
            .task_remote_facts(task)
            .expect("read")
            .expect("the task");
        let agent = facts["agent_id"].as_str().expect("an agent").to_string();
        let factory = settings.factory(&root);
        let workspaces = super::MissionWorkspaces::new(
            &factory(&base.join("default.git")),
            &root,
            store,
            factory,
        );
        OnSource {
            workspaces,
            root,
            source,
            agent,
            _schema: schema,
        }
    }

    struct TempDirGuard(std::path::PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn verify_max_file_cap_on_branch(
        workspaces: &super::MissionWorkspaces,
        backend: &str,
        branch_name: &str,
        small_file: &str,
        big_file: &str,
    ) {
        let branch = BranchName::new(branch_name).expect("branch");
        workspaces
            .ensure_branch(&branch, None)
            .expect("ensure_branch");
        let routed = workspaces.route(branch.as_str()).expect("routed");
        assert_eq!(routed.store.max_file_bytes(), 1 << 20, "{backend}");

        let ws = workspaces.mount(&branch).expect("mount");
        let ws_dir = std::path::PathBuf::from(ws.path());
        std::fs::write(ws_dir.join(small_file), "ok\n").expect("write small");
        std::fs::write(ws_dir.join(big_file), vec![b'B'; 2 << 20]).expect("write big");
        let Commit::Created(_) = workspaces.commit(&ws, "cap check").expect("commit") else {
            panic!("{backend}: expected Commit::Created");
        };

        let notices = workspaces.notices(&ws);
        assert_eq!(notices.len(), 1, "{backend}: {notices:?}");
        assert!(
            notices[0].starts_with(&format!("{big_file} (2 MiB) is over the 1 MiB cap")),
            "{backend}: {notices:?}"
        );

        let primary_records =
            spawn_host::workspace_rules::oversized_record(routed.store.root(), branch.as_str());
        assert_eq!(primary_records.len(), 1, "{backend}: {primary_records:?}");
        assert_eq!(primary_records[0].path.as_str(), Some(big_file));
        assert_eq!(primary_records[0].size, 2 << 20);

        let d6 = routed.store.d6_workspace();
        let snap = d6
            .branch_snapshot(branch.as_str())
            .expect("branch_snapshot")
            .expect("snapshot present");
        let flat = d6.store().flatten_tree(&snap.tree).expect("flatten_tree");
        assert!(
            flat.contains_key(small_file.as_bytes()),
            "{backend}: missing {small_file}"
        );
        assert!(
            !flat.contains_key(big_file.as_bytes()),
            "{backend}: committed oversized {big_file}"
        );

        workspaces.unmount(&ws).expect("unmount");
    }

    #[test]
    fn workspace_max_file_mb_enforced_through_from_env_and_mission_workspaces_across_backends() {
        const CHILD_ENV: &str = "SPAWN_TEST_MAX_FILE_CAP_BACKEND";
        const CAP_TEST: &str = "sources::tests::workspace_max_file_mb_enforced_through_from_env_and_mission_workspaces_across_backends";

        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );

        let Ok(backend) = std::env::var(CHILD_ENV) else {
            let exe = std::env::current_exe().expect("current_exe");
            let backend = "d6";
            let mut cmd = std::process::Command::new(&exe);
            cmd.args(["--exact", CAP_TEST, "--nocapture"])
                .env(CHILD_ENV, backend)
                .env("SPAWN_WORKSPACE_BACKEND", backend)
                .env("SPAWN_MAX_FILE_MB", "1")
                .env_remove("SPAWN_D6_CAS_DIR")
                .env_remove("SPAWN_D6_TMPFS_ROOT")
                .env_remove("SPAWN_D6_TMPFS_BUDGET_MB");
            let out = cmd.output().expect("spawn child cap check");
            assert!(
                out.status.success(),
                "backend={backend} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };

        let schema = spawn_postgres::testing::TestSchema::new("mw_max_file_cap");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let base = TempDirGuard(std::env::temp_dir().join(format!(
            "spawn-sources-cap-{backend}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&base.0).expect("mkdir base");
        let repo = backend_repo(&base.0);
        let root = base.0.join("ws-root");

        let settings = crate::config::WorkspaceSettings::from_env(&root).expect("from_env");
        assert_eq!(settings.max_file_bytes, 1 << 20, "{backend}");
        assert_eq!(settings.active.name(), backend);

        let factory = settings.factory(&root);
        let workspaces =
            super::MissionWorkspaces::new(&factory(&repo), &root, store.clone(), factory);
        verify_max_file_cap_on_branch(
            &workspaces,
            &backend,
            "agent_cap_check",
            "small.txt",
            "big.bin",
        );

        let one_shot = settings.one_shot(&repo, &root, store);
        verify_max_file_cap_on_branch(
            &one_shot,
            "d6-one-shot",
            "agent_cap_oneshot",
            "small2.txt",
            "big2.bin",
        );
    }
}

/// Test-only registry and RAII guards for detached `spawn-export-retry`
/// actors.
///
/// `MissionWorkspaces::retry_export_in_background` spawns detached retry
/// threads whose first action after their backoff re-enters mirror setup and
/// can recreate a scratch root *after* the owning test removed its base
/// directory; the thread's `JoinHandle` is otherwise dropped and the actor is
/// never drained. Tests wrap their base in [`ScratchBase`] (or, for the
/// shared `world()`/`world_git_push()` fixtures, receive the wrapped base as
/// the first tuple element); when the owning scope ends the guard joins every
/// registered actor whose root is a component-wise descendant of the base and
/// then removes the tree through `spawn_host::scratch::remove_tree`, so a
/// real removal errno surfaces instead of being discarded.
#[cfg(test)]
pub(crate) mod test_scratch {
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};
    use std::thread::JoinHandle;

    /// One registered detached retry actor: its scratch root and join handle.
    type RetryActor = (PathBuf, JoinHandle<()>);

    static RETRY_ACTORS: OnceLock<Mutex<Vec<RetryActor>>> = OnceLock::new();

    /// Register a detached export-retry actor rooted at `root`.
    pub(crate) fn register_retry(root: &Path, handle: JoinHandle<()>) {
        let actors = RETRY_ACTORS.get_or_init(|| Mutex::new(Vec::new()));
        let mut actors = actors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        actors.push((root.to_path_buf(), handle));
    }

    /// Join and drop every registered retry actor whose root lies under
    /// `base`. Matching is component-wise (`Path::starts_with`), so
    /// `spawn-merge-prior-fork-<pid>` never drains actors of the sibling
    /// `spawn-merge-prior-fork-conflict-<pid>` base.
    fn join_retry_under(base: &Path) {
        let Some(actors) = RETRY_ACTORS.get() else {
            return;
        };
        let mine = {
            let mut actors = actors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut mine = Vec::new();
            let mut kept = Vec::with_capacity(actors.len());
            for (root, handle) in std::mem::take(&mut *actors) {
                if root.starts_with(base) {
                    mine.push(handle);
                } else {
                    kept.push((root, handle));
                }
            }
            *actors = kept;
            mine
        };
        for handle in mine {
            // Each actor performs bounded git/FS work and at most five
            // bounded backoff sleeps; joining makes teardown deterministic.
            let _ = handle.join();
        }
    }

    /// Quiesce retry actors rooted under `base`, then remove the tree. A
    /// path already gone is `Ok`; any other removal error is returned so the
    /// caller can surface the actual errno.
    pub(crate) fn remove(base: &Path) -> std::io::Result<()> {
        join_retry_under(base);
        spawn_host::scratch::remove_tree(base)
    }

    /// A test scratch base whose scope-end cleanup drains detached retry
    /// actors and removes the tree. It derefs to [`Path`]/[`PathBuf`] usage,
    /// so existing `base.join(..)`, `&base` and `remove_dir_all(&base)` call
    /// sites keep compiling unchanged; the guard itself is the cleanup.
    pub(crate) struct ScratchBase(PathBuf);

    impl ScratchBase {
        pub(crate) fn wrap(base: PathBuf) -> Self {
            ScratchBase(base)
        }
    }

    impl std::ops::Deref for ScratchBase {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for ScratchBase {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchBase {
        fn drop(&mut self) {
            if let Err(error) = remove(&self.0) {
                // Never panic out of a Drop while another panic is unwinding
                // (that would abort the test binary); report the errno and let
                // the gate's maxdepth-1 TMPDIR scan fail the run with names.
                if std::thread::panicking() {
                    eprintln!(
                        "test_scratch: removal of {} failed during unwinding: {error}",
                        self.0.display()
                    );
                } else {
                    panic!(
                        "test_scratch: failed to remove scratch {}: {error}",
                        self.0.display()
                    );
                }
            }
        }
    }
}
