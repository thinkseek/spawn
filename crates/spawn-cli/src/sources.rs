//! Workspaces for missions, not repositories.
//!
//! The Bridge asks for a workspace by branch, which is the agent id. This
//! store looks up the agent's mission and materializes the workspace from
//! that mission's source: a git repository (path or URL), mirrored once
//! into `<root>/.sources/`, or an empty scratch repository when the mission
//! names none. Agents no mission owns (the supervisor, the RSI agent, ad hoc
//! workers) use the default repository.
//!
//! A mirror follows its source: before a new agent's branch is created,
//! `main` is fetched again, so a worker starts from the source as it is now
//! (a merge that landed since is in), and before a merge of `main` at most
//! every [`REFRESH_EVERY`] (docs/storage.md, "Main at a start or resume" and
//! "Main into a workspace").
//!
//! Every checkpoint's branch is published, in the background
//! ([`crate::push`]), to the source's `spawn/<agent>` when the source is a
//! directory on this host ([`receives_branches`]); the integrator lands what
//! was published there, never a mounted workspace. Every store of a process
//! pushes through the process's one pusher per source
//! ([`crate::push::shared`]). Its queue is in memory: a process that ends
//! cleanly pushes what waits ([`Drop`] of the store the Bridge runs on), a
//! new one queues again the branch of every agent with an open task
//! ([`MissionWorkspaces::republish`]; a source that is away then is queued
//! too and retried until it is back), and the integrator pushes again a
//! branch whose recorded checkpoint the source still lacks
//! ([`push_recorded`]), so a push lost with a killed process is made after
//! the restart. A one-shot store (a merge of main, a set-aside;
//! [`MissionWorkspaces::one_shot`]) publishes what it changed itself
//! ([`publish`]) and leaves the rest of the queue alone. A branch lives on
//! this host: nothing is taken from the source but `main`.
//!
//! A source is git run as the owner, so it is checked before git sees it
//! ([`MissionSource`]: an absolute path, `https://` or `ssh://`), and every
//! git the controller runs allows only those transports
//! ([`controller_git`]), whatever the host's git or its configuration
//! would allow.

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

use crate::push::{Pushed, Pusher, pushed_ref};

mod pinned;

/// Least time between two refreshes of one mirror's `main` at turn ends.
pub(crate) const REFRESH_EVERY: Duration = Duration::from_secs(30);

/// Builds a store for one bare repository: every store of a process is
/// the one backend `SPAWN_WORKSPACE_BACKEND` chose for the root
/// ([`crate::config::WorkspaceSettings`]).
pub(crate) type Factory = Arc<dyn Fn(&Path) -> LocalWorkspaceStore + Send + Sync>;

/// Workspace store that routes every agent to its mission's source.
pub(crate) struct MissionWorkspaces {
    default: Arc<LocalWorkspaceStore>,
    root: PathBuf,
    store: Arc<PostgresStore>,
    factory: Factory,
    mirrors: Mutex<HashMap<String, Routed>>,
    /// When each mirror's `main` was last fetched.
    refreshed: Mutex<HashMap<PathBuf, Instant>>,
    /// A store for one change ([`Self::one_shot`]): it queues no push and
    /// flushes nothing when dropped; its caller publishes what it changed.
    one_shot: bool,
}

/// One agent's store and, for a mission with a source, where its mirror
/// lives and what it mirrors.
#[derive(Clone)]
struct Routed {
    store: Arc<LocalWorkspaceStore>,
    mirror: Option<(PathBuf, String)>,
}

fn unavailable(text: String) -> WorkspaceError {
    WorkspaceError::Unavailable(text)
}

/// Transports the controller's git may use: local paths, https and ssh.
/// `ext::` (a command), `fd::` and anything a later git adds are refused by
/// git itself, before any helper runs.
pub(crate) const ALLOWED_PROTOCOLS: &str = "file:https:ssh";

// Test-only override for the `git` executable every controller-side call
// spawns. A thread-local keeps the seam race-free across the parallel test
// binary (only the test thread that installs it is affected) and avoids
// mutating the process `PATH` (the binary crate forbids `unsafe_code`, and
// edition 2024 makes `std::env::set_var` unsafe). Production builds never
// read it and always run the host `git`.
#[cfg(test)]
thread_local! {
    static TEST_GIT_BIN: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Install (or clear with `None`) the test-only `git` executable override for
/// the current thread. Used by probe-vs-lock ordering tests that place a
/// logging fake git at a known path.
#[cfg(test)]
pub(crate) fn set_test_git_bin(bin: Option<std::path::PathBuf>) {
    TEST_GIT_BIN.with(|cell| *cell.borrow_mut() = bin);
}

/// `git`, as every controller-side call runs it: in the C locale
/// ([`spawn_host::git_command`]), so what it answers reads the same on a
/// host whose locale is translated; only [`ALLOWED_PROTOCOLS`], whatever
/// the installed git defaults to or the host's configuration allows
/// (`GIT_ALLOW_PROTOCOL` overrides `protocol.*.allow`); and no standard
/// input.
pub(crate) fn controller_git() -> Command {
    #[cfg(test)]
    let program = TEST_GIT_BIN
        .with(|cell| cell.borrow().clone())
        .unwrap_or_else(|| std::path::PathBuf::from("git"));
    #[cfg(not(test))]
    let program = "git";
    let mut command = spawn_host::git_command(program);
    command
        .env("GIT_ALLOW_PROTOCOL", ALLOWED_PROTOCOLS)
        .env("GIT_PROTOCOL_FROM_USER", "0")
        .stdin(Stdio::null());
    command
}

/// A mission's source as git may be given it: an absolute path, an
/// `https://` or `ssh://` URL, or ssh's `user@host:path`. Nothing that names
/// another transport (`ext::`, `fd::`, `file://`), nothing relative, nothing
/// that begins like an option; no whitespace or control character in a URL.
/// `spawn_source_allowed` in the schema is the same rule of shape, where a
/// mission is added.
///
/// Objective 171 adds two rules of Spawn's own, before the shape: an
/// `https://` or `ssh://` URL whose port is not digits from 1 to 65535 is
/// refused ([`port_is_digits`]; no git can fetch it, and a password written
/// where the port goes would otherwise be stored), and so is one carrying
/// credentials (any userinfo in an `https://` URL, a password in an
/// `ssh://` one: [`carries_credentials`]). No refusal repeats a URL-shaped
/// text: each says a fixed explanation and what the text is
/// ([`described`]); only an absolute path with no `:` and no `@` is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissionSource(String);

impl MissionSource {
    /// Longest source accepted.
    const MAX_LEN: usize = 4096;

    /// `text` as a source, or why it is not one.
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
        if let Some(authority) = authority(text) {
            if !port_is_digits(authority) {
                return Err(format!(
                    "a source URL's port is digits from 1 to 65535, after the host: not {}",
                    described(text)
                ));
            }
            if carries_credentials(text, authority) {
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

    /// The source as git is given it.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The authority of an `https://` or `ssh://` URL (exactly those letters):
/// what follows the scheme up to the first `/`, or the end. `None` for any
/// other text.
fn authority(text: &str) -> Option<&str> {
    let rest = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("ssh://"))?;
    Some(
        rest.split_once('/')
            .map_or(rest, |(authority, _)| authority),
    )
}

/// Whether an authority's port, if it names one, is digits from 1 to 65535.
/// The host follows the userinfo (up to the last `@`); a bracketed host
/// (`[2001:db8::1]`) ends at its `]`, any other at its first `:`, and the
/// port is everything after that colon: `user:<secret>:443` names the port
/// "<secret>:443", refused, and so does `user:<secret>` (a password where
/// the port goes, the host forgotten). An empty port is refused too.
pub(crate) fn port_is_digits(authority: &str) -> bool {
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let port = if let Some(bracketed) = host.strip_prefix('[') {
        match bracketed.split_once(']') {
            Some((_, "")) => return true,
            Some((_, after)) => match after.strip_prefix(':') {
                Some(port) => port,
                None => return false,
            },
            None => return false,
        }
    } else {
        match host.split_once(':') {
            Some((_, port)) => port,
            None => return true,
        }
    };
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port
            .parse::<u32>()
            .is_ok_and(|port| (1..=65535).contains(&port))
}

/// Whether an `https://` or `ssh://` URL carries credentials in its
/// `authority`: any userinfo in an https URL (`user:password@`, or a token
/// as the user), a password in an ssh one (`user:password@`). An ssh user
/// alone (`ssh://git@host/…`) is no credential.
fn carries_credentials(text: &str, authority: &str) -> bool {
    let Some((userinfo, _)) = authority.rsplit_once('@') else {
        return false;
    };
    text.starts_with("https://") || userinfo.contains(':')
}

/// The schemes a refusal names; any other reads as "another scheme".
const NAMED_SCHEMES: &[&str] = &["https", "ssh", "http", "git", "ftp", "file"];

/// What a refused source is, never what it says (cc-astra A83): an
/// absolute path with no `:` and no `@` is shown (escaped); any other text
/// is described by its scheme from [`NAMED_SCHEMES`] (in lower case),
/// "another scheme" or "no scheme", and its length, so no shape of
/// credential (a token as the user, a password where the port goes, under
/// any scheme) is ever repeated.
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

/// Unified hard bound for every controller git border that goes through
/// [`git`] (local mirror reads such as `rev-parse`/`log`/`diff`/`show`, and
/// the occasional `ls-remote`). Past it the child's whole process group —
/// git and every helper it started (a transport helper, `upload-pack`, a
/// hook) — is killed and reaped by the shared bounded runner
/// ([`crate::push::git_bounded`], #381), so a hung git or a detached helper
/// can never freeze the controller tick. Network dispatch borders use the
/// shorter [`crate::push::REMOTE_RETURN_PROBE_TIMEOUT`] / push timeouts;
/// this generous bound covers large-mirror local reads.
pub(crate) const GIT_BORDER_TIMEOUT: Duration = Duration::from_mins(1);

/// Run git and return its trimmed stdout, or the failure as an error. Every
/// call is hard-timeout bounded with process-group kill (#381), through the
/// same runner the push/fetch/clone borders use; the scrubbed
/// [`controller_git`] environment (C locale, allowed protocols, no stdin) is
/// built inside that runner.
pub(crate) fn git(arguments: &[&str]) -> Result<String, WorkspaceError> {
    crate::push::git_bounded(arguments, GIT_BORDER_TIMEOUT)
        .map_err(|error| unavailable(error.to_string()))
}

/// The source's branch (`refs/heads/main`, the one rule every path uses)
/// and its commit, as `git ls-remote` sees it. Never remote `HEAD`: its
/// default may name another branch. `ls-remote` matches its pattern against
/// every ref's tail, so `refs/heads/main` also lists
/// `refs/heads/archive/refs/heads/main`, which sorts first: only the line
/// whose ref column is exactly `refs/heads/main` is main (R4 P1-3).
pub(crate) fn source_head(source: &str) -> Result<(String, String), String> {
    const MAIN: &str = "refs/heads/main";
    let source = MissionSource::parse(source)?;
    let listing = git(&["ls-remote", "--heads", "--", source.as_str(), MAIN])
        .map_err(|error| error.to_string())?;
    let commit = listing
        .lines()
        .find_map(|line| {
            line.split_once('\t')
                .and_then(|(oid, name)| (name == MAIN && !oid.is_empty()).then_some(oid))
        })
        .ok_or_else(|| format!("{} has no {MAIN}", source.as_str()))?;
    Ok((MAIN.to_string(), commit.to_string()))
}

/// Run a source-facing git command (an `ls-remote` or `fetch` that reaches
/// the configured source) through the bounded process runner with
/// `timeout`, mapping a timeout or failure to the same [`WorkspaceError`]
/// shape as [`git`]. Local mirror commands (`update-ref`, `rev-parse`,
/// `log`) stay on the unbounded [`git`].
fn source_git_bounded(arguments: &[&str], timeout: Duration) -> Result<String, WorkspaceError> {
    crate::push::git_bounded(arguments, timeout).map_err(|error| {
        unavailable(format!(
            "git {}: {error}",
            arguments.first().copied().unwrap_or_default()
        ))
    })
}

/// Run a source-facing git command, bounded when `bound` is `Some` and
/// unbounded otherwise (the historical call path).
fn source_git(arguments: &[&str], bound: Option<Duration>) -> Result<String, WorkspaceError> {
    match bound {
        Some(timeout) => source_git_bounded(arguments, timeout),
        None => git(arguments),
    }
}

/// [`git`] as a test runs its own (a seed's `init`, `add` and `commit`, a
/// look at a ref): [`spawn_host::test_git_command`], which no setting of
/// the host's git configuration reaches, so a host that signs every commit
/// cannot hang a test. What Spawn itself runs stays on [`git`].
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

/// FNV-1a: a stable short hash for names and keys.
pub(crate) fn fnv(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Directory name of a source's mirror: readable, and unique by a hash.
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

/// The path [`ensure_mirror`] uses, without touching the filesystem. The
/// validated source's stored spelling, not a canonicalized path, keys the
/// mirror name so a read-only operator view resolves exactly the same mirror.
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

/// Adapter implementing [`spawn_host::RefLedger`] directly over a shared [`PostgresStore`].
pub(crate) struct PostgresRefLedger {
    store: Arc<PostgresStore>,
}

impl PostgresRefLedger {
    pub(crate) const fn new(store: Arc<PostgresStore>) -> Self {
        Self { store }
    }
}

/// Borrowed [`spawn_host::RefLedger`] adapter over `&PostgresStore` for short-lived
/// read/pin helpers that receive `&PostgresStore` directly.
pub(crate) struct BorrowedPgRefLedger<'a>(&'a PostgresStore);

impl<'a> BorrowedPgRefLedger<'a> {
    pub(crate) const fn new(store: &'a PostgresStore) -> Self {
        Self(store)
    }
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
        pg_record_snapshot(self.0, id, git_oid, tree, parents, project, created_at_ms)
    }

    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        pg_record_snapshots(self.0, rows)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot(&id.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .map(snapshot_row_to_ledger)
            .transpose()
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot_by_oid(&git_oid.to_hex())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .map(snapshot_row_to_ledger)
            .transpose()
    }

    fn recorded_snapshots(
        &self,
        git_oids: &[GitOid],
    ) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError> {
        pg_recorded_snapshots(self.0, git_oids)
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        pg_snapshots_by_ids(self.0, ids)
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        pg_snapshot_reaches(self.0, roots, target)
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        pg_reachable_snapshots(self.0, roots)
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        pg_reachable_snapshot_rows(self.0, roots)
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
        pg_cas_ref(self.0, project, name, kind, expected, new_snapshot, reason)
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
        pg_land_main_ref(
            self.0,
            project,
            name,
            expected_base,
            new_snapshot,
            task_id,
            reason,
        )
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        pg_list_refs(self.0, project)
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        pg_list_projects(self.0)
    }

    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        // PR#399 R3 F2a: classified snapshot/tree/blob roots from the five
        // remote-checkpoint digest columns.
        self.0
            .list_remote_checkpoint_gc_roots_typed()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        pg_retire_project_refs(self.0, project, reason)
    }
}

/// Derive the workspace root when `cas_dir` follows `<ws_root>/.d6/cas`.
fn workspace_root_for_cas(cas_dir: &Path) -> Option<PathBuf> {
    if cas_dir.file_name() != Some(OsStr::new("cas")) {
        return None;
    }
    let d6_dir = cas_dir.parent()?;
    if d6_dir.file_name() != Some(OsStr::new(".d6")) {
        return None;
    }
    d6_dir
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

/// Locate a local bare repo, local checkout `.git`, or safe mirror holding `oid_hex`.
fn locate_main_commit_repo(
    source: &str,
    oid_hex: &str,
    mirror: Option<&Path>,
    border: &spawn_host::GitBorderAdapter,
) -> Result<Option<(PathBuf, Option<MirrorHold>)>, String> {
    if on_this_host(source) {
        let src_path = Path::new(source);
        if border.is_importable_bare_repo(src_path)
            && ref_commit(src_path, oid_hex).as_deref() == Some(oid_hex)
        {
            return Ok(Some((src_path.to_path_buf(), None)));
        }
        let dot_git = src_path.join(".git");
        if std::fs::symlink_metadata(&dot_git)
            .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
            && border.is_importable_bare_repo(&dot_git)
            && ref_commit(&dot_git, oid_hex).as_deref() == Some(oid_hex)
        {
            return Ok(Some((dot_git, None)));
        }
    }
    if let Some(mirror) = mirror
        && std::fs::symlink_metadata(mirror).is_ok()
    {
        let hold = hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
        if border.is_importable_bare_repo(mirror)
            && ref_commit(mirror, oid_hex).as_deref() == Some(oid_hex)
        {
            return Ok(Some((mirror.to_path_buf(), Some(hold))));
        }
    }
    Ok(None)
}

/// Bootstrap D6 `main` for `project` when none exists yet; leave an existing `main` untouched.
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
            .map_err(|error| format!("list D6 refs for {project}: {error}"))?;
        Ok(refs
            .iter()
            .any(|row| row.name == "main" && row.kind == D6RefKind::Main))
    };
    if has_main()? {
        return Ok(());
    }
    let snap_digest = Digest::parse(&snap.id)
        .map_err(|error| format!("parse hydrated D6 snapshot digest {}: {error}", snap.id))?;
    let _journal_lock = cas
        .lock_refs_journal()
        .map_err(|error| format!("lock D6 refs journal for {project}: {error}"))?;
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
            .map_err(|error| format!("append refs.journal for {project}'s main ref: {error}")),
        Err(D6StoreError::Ledger(_)) if has_main()? => Ok(()),
        Err(error) => Err(format!(
            "bootstrap D6 main ref for {project} at {}: {error}",
            oid.to_hex()
        )),
    }
}

/// Look up `main_oid` in `spawn_snapshots`, hydrating it into CAS and PG from
/// `source`'s local repository or mirror when an initialized D6 CAS is given.
pub(crate) fn hydrate_source_main_snapshot(
    store: &PostgresStore,
    cas_dir: Option<&Path>,
    source: &str,
    main_oid: &str,
) -> Result<Option<SnapshotRow>, String> {
    if let Some(snapshot) = store.get_snapshot_by_oid(main_oid).map_err(|error| {
        format!("look up the D6 snapshot of {source}'s main {main_oid}: {error}")
    })? {
        return Ok(Some(snapshot));
    }
    let Some(cas_dir) = cas_dir.filter(|dir| dir.join(spawn_cas::CAS_MARKER).is_file()) else {
        return Ok(None);
    };
    let Ok(oid) = GitOid::parse_hex(main_oid) else {
        return Ok(None);
    };
    let oid_hex = oid.to_hex();
    let ws_root = workspace_root_for_cas(cas_dir).or_else(crate::config::workspace_root_dir);
    let mirror = ws_root
        .as_deref()
        .and_then(|root| mirror_path(root, Some(source)).ok());
    let project = mirror.as_ref().map_or_else(
        || source.to_string(),
        |path| path.to_string_lossy().into_owned(),
    );
    let border = spawn_host::GitBorderAdapter::new();
    let Some((import_repo, _hold)) =
        locate_main_commit_repo(source, &oid_hex, mirror.as_deref(), &border)?
    else {
        return Ok(None);
    };
    let cas = CasMerkleStore::open(cas_dir)
        .map_err(|error| format!("open D6 CAS store at {}: {error}", cas_dir.display()))?;
    crate::storage::ensure_store_gc_fence_bound(&cas, store)?;
    let ledger = BorrowedPgRefLedger::new(store);
    border
        .import_bare_commit(
            &cas,
            &ledger,
            &project,
            &import_repo,
            oid,
            "refs/heads/main",
        )
        .map_err(|error| format!("hydrate D6 snapshot for {source}'s main {main_oid}: {error}"))?;
    let hydrated = store.get_snapshot_by_oid(&oid_hex).map_err(|error| {
        format!("look up the hydrated D6 snapshot of {source}'s main {main_oid}: {error}")
    })?;
    if let Some(ref snap) = hydrated
        && ref_commit(&import_repo, "refs/heads/main").as_deref() == Some(oid_hex.as_str())
    {
        bootstrap_project_main_if_absent(&cas, &ledger, &project, oid, snap)?;
    }
    Ok(hydrated)
}

/// Hydrate `commit_oid` from a bare `mirror` into the D6 CAS store and PG
/// snapshot ledger under `reaching_ref` (diagnostics only), without touching
/// or bootstrapping any D6 `main` ref. No-op when `commit_oid` already has a
/// snapshot row or when `root` has no initialized D6 CAS store.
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
        .map_err(|error| format!("look up D6 snapshot of {commit_oid}: {error}"))?
        .is_some()
    {
        return Ok(());
    }
    let cas_dir = crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root);
    if !cas_dir.join(spawn_cas::CAS_MARKER).is_file() {
        return Ok(());
    }
    let oid = GitOid::parse_hex(commit_oid)
        .map_err(|error| format!("parse commit oid {commit_oid}: {error}"))?;
    let _hold = hold_safe_mirror_within(mirror, deadline).map_err(|error| error.to_string())?;
    let cas = CasMerkleStore::open(&cas_dir)
        .map_err(|error| format!("open D6 CAS store at {}: {error}", cas_dir.display()))?;
    crate::storage::ensure_store_gc_fence_bound(&cas, store)?;
    let ledger = BorrowedPgRefLedger::new(store);
    let project = mirror.to_string_lossy().into_owned();
    spawn_host::GitBorderAdapter::new()
        .import_bare_commit(&cas, &ledger, &project, mirror, oid, reaching_ref)
        .map_err(|error| {
            format!(
                "import commit {commit_oid} from {}: {error}",
                mirror.display()
            )
        })?;
    Ok(())
}

/// Resolve workspace backend settings for `root` without claiming the root on disk
/// or caching into [`WorkspaceSettings::from_env`]'s process-global `OnceLock`.
/// Validates `SPAWN_WORKSPACE_BACKEND` and refuses retired markers/directories fail-closed.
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

/// Open a D6 [`LocalWorkspaceStore`] bound to `pg` using explicit `settings`.
pub(crate) fn open_store_readonly_with_settings(
    settings: &crate::config::WorkspaceSettings,
    repo: &Path,
    root: &Path,
    pg: &Arc<PostgresStore>,
) -> Result<LocalWorkspaceStore, String> {
    settings.store_with_pg(repo, root, Arc::clone(pg))
}

/// Open a read-only backend-aware [`LocalWorkspaceStore`] resolved from environment + root marker.
pub(crate) fn open_workspace_store_readonly(
    repo: &Path,
    root: &Path,
    pg: &Arc<PostgresStore>,
) -> Result<LocalWorkspaceStore, String> {
    let settings = workspace_settings_readonly(root)?;
    open_store_readonly_with_settings(&settings, repo, root, pg)
}

/// Construct a short-lived [`D6Workspace`] bound to a borrowed `&PostgresStore` ledger.
pub(crate) fn open_d6_workspace_borrowed<'a>(
    repo: &Path,
    root: &Path,
    d6_cfg: &crate::config::D6RuntimeConfig,
    max_file_bytes: u64,
    pg: &'a PostgresStore,
) -> Result<D6Workspace<BorrowedPgRefLedger<'a>>, String> {
    let cas_dir = d6_cfg.effective_cas_dir(root);
    let cas = Arc::new(
        CasMerkleStore::open(&cas_dir)
            .map_err(|error| format!("open D6 CAS store at {}: {error}", cas_dir.display()))?,
    );
    crate::storage::ensure_store_gc_fence_bound(&cas, pg)?;
    let ledger = Arc::new(BorrowedPgRefLedger::new(pg));
    let mut store = D6Workspace::new(
        repo.to_string_lossy().into_owned(),
        root,
        cas,
        ledger,
        max_file_bytes,
    );
    if let Some(policy) = d6_cfg.l1_policy() {
        store = store.with_l1_policy(policy);
    }
    Ok(store)
}

/// Read non-marker conflict `<root>/.main-copies/<agent>` directly under `root` in tests.
#[cfg(test)]
pub(crate) fn read_main_copies_at(root: &Path, agent: &str) -> Option<(String, Vec<String>)> {
    use spawn_host::tree_path::TreePath;
    let canonical = spawn_host::canonical_root(root);
    let bytes = std::fs::read(canonical.join(".main-copies").join(agent)).ok()?;
    let mut fields = bytes.split(|&b| b == b'\0');
    if fields.next()? != b"main-copies" {
        return None;
    }
    let main_bytes = fields.next()?;
    let main = std::str::from_utf8(main_bytes).ok()?.to_string();
    if Digest::parse(&main).is_err() {
        return None;
    }
    // Trailing NUL yields one empty final slice in `.split(...)`.
    let files = fields
        .filter(|entry| !entry.is_empty())
        .map(|entry| TreePath::from_bytes(entry).shown())
        .collect();
    Some((main, files))
}

/// Lazy [`RefLedger`] wrapper used by standalone `WorkspaceSettings::store` calls before a shared
/// [`PostgresStore`] is injected (resolves via `SPAWN_DATABASE_URL` on first ledger operation).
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
            let mut guard = self
                .store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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

fn snapshot_row_to_ledger(
    row: spawn_postgres::SnapshotRow,
) -> Result<LedgerSnapshot, D6StoreError> {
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

/// [`RefLedger::recorded_snapshots`] over PostgreSQL: one query for every OID.
fn pg_recorded_snapshots(
    pg: &PostgresStore,
    git_oids: &[GitOid],
) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError> {
    let oids: Vec<String> = git_oids.iter().map(GitOid::to_hex).collect();
    pg.snapshots_by_oids(&oids)
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?
        .into_iter()
        .map(|row| {
            let oid = GitOid::parse_hex(&row.git_oid)?;
            Ok((oid, snapshot_row_to_ledger(row)?))
        })
        .collect()
}

/// [`RefLedger::snapshots_by_ids`] over PostgreSQL: one `id = ANY(...)` query.
fn pg_snapshots_by_ids(
    pg: &PostgresStore,
    ids: &[Digest],
) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
    let ids: Vec<String> = ids.iter().map(Digest::to_string).collect();
    pg.snapshots_by_ids(&ids)
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?
        .into_iter()
        .map(|row| Ok((Digest::parse(&row.id)?, snapshot_row_to_ledger(row)?)))
        .collect()
}

/// [`RefLedger::snapshot_reaches`] over PostgreSQL: one recursive CTE.
fn pg_snapshot_reaches(
    pg: &PostgresStore,
    roots: &[Digest],
    target: &Digest,
) -> Result<bool, D6StoreError> {
    let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
    pg.snapshot_reaches(&roots, &target.to_string())
        .map_err(|e| D6StoreError::Ledger(e.to_string()))
}

/// [`RefLedger::reachable_snapshots`] over PostgreSQL: one recursive CTE.
fn pg_reachable_snapshots(
    pg: &PostgresStore,
    roots: &[Digest],
) -> Result<HashSet<Digest>, D6StoreError> {
    let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
    pg.reachable_snapshots(&roots)
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?
        .into_iter()
        .map(|id| Digest::parse(&id).map_err(|e| D6StoreError::Ledger(e.to_string())))
        .collect()
}

/// [`RefLedger::reachable_snapshot_rows`] over PostgreSQL: one recursive CTE
/// joined back to the snapshot table.
fn pg_reachable_snapshot_rows(
    pg: &PostgresStore,
    roots: &[Digest],
) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
    let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
    pg.reachable_snapshot_rows(&roots)
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?
        .into_iter()
        .map(|row| Ok((Digest::parse(&row.id)?, snapshot_row_to_ledger(row)?)))
        .collect()
}

/// [`RefLedger::record_snapshots`] over PostgreSQL: one statement per 1,000
/// rows, so an import's whole history costs a few round trips, not one per
/// commit.
fn pg_record_snapshots(
    pg: &PostgresStore,
    rows: &[SnapshotRecord],
) -> Result<Vec<Digest>, D6StoreError> {
    let rows: Vec<spawn_postgres::SnapshotRecordRow> = rows
        .iter()
        .map(|row| spawn_postgres::SnapshotRecordRow {
            id: row.id.to_string(),
            git_oid: row.git_oid.to_hex(),
            tree: row.tree.to_string(),
            parents: row.parents.iter().map(Digest::to_string).collect(),
            project: row.project.clone(),
            created_at_ms: row.created_at_ms,
        })
        .collect();
    pg.record_snapshots(&rows)
        .map_err(|error| D6StoreError::Ledger(error.to_string()))?
        .iter()
        .map(|id| Digest::parse(id).map_err(D6StoreError::from))
        .collect()
}

fn pg_record_snapshot(
    pg: &PostgresStore,
    id: &Digest,
    git_oid: &GitOid,
    tree: &Digest,
    parents: &[Digest],
    project: &str,
    created_at_ms: i64,
) -> Result<Digest, D6StoreError> {
    let parent_strs: Vec<String> = parents.iter().map(Digest::to_string).collect();
    let out = pg
        .record_snapshot(
            &id.to_string(),
            &git_oid.to_hex(),
            &tree.to_string(),
            &parent_strs,
            project,
            created_at_ms,
        )
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
    Ok(Digest::parse(&out)?)
}

fn pg_cas_ref(
    pg: &PostgresStore,
    project: &str,
    name: &str,
    kind: D6RefKind,
    expected: Option<&Digest>,
    new_snapshot: &Digest,
    reason: &str,
) -> Result<u64, D6StoreError> {
    let exp_str = expected.map(Digest::to_string);
    let new_str = new_snapshot.to_string();
    let seq = pg
        .cas_ref(
            project,
            name,
            to_pg_kind(kind),
            exp_str.as_deref(),
            &new_str,
            reason,
        )
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
    u64::try_from(seq).map_err(|_| D6StoreError::Ledger(format!("negative ref seq: {seq}")))
}

fn pg_land_main_ref(
    pg: &PostgresStore,
    project: &str,
    name: &str,
    expected_base: Option<&Digest>,
    new_snapshot: &Digest,
    task_id: Option<i64>,
    reason: &str,
) -> Result<u64, D6StoreError> {
    let exp_str = expected_base.map(Digest::to_string);
    let new_str = new_snapshot.to_string();
    let seq = pg
        .land_main_ref(project, name, exp_str.as_deref(), &new_str, task_id, reason)
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
    u64::try_from(seq).map_err(|_| D6StoreError::Ledger(format!("negative ref seq: {seq}")))
}

fn pg_list_refs(pg: &PostgresStore, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
    let rows = pg
        .list_refs(project)
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
    rows.into_iter()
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

fn pg_list_projects(pg: &PostgresStore) -> Result<Vec<String>, D6StoreError> {
    pg.list_d6_projects()
        .map_err(|error| D6StoreError::Ledger(error.to_string()))
}

fn pg_retire_project_refs(
    pg: &PostgresStore,
    project: &str,
    reason: &str,
) -> Result<usize, D6StoreError> {
    let retired = pg
        .retire_project_refs(project, reason)
        .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
    usize::try_from(retired)
        .map_err(|_| D6StoreError::Ledger(format!("negative retired ref count: {retired}")))
}

impl RefLedger for PostgresRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        pg_record_snapshot(
            &self.store,
            id,
            git_oid,
            tree,
            parents,
            project,
            created_at_ms,
        )
    }

    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        pg_record_snapshots(&self.store, rows)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.store
            .get_snapshot(&id.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .map(snapshot_row_to_ledger)
            .transpose()
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.store
            .get_snapshot_by_oid(&git_oid.to_hex())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .map(snapshot_row_to_ledger)
            .transpose()
    }

    fn recorded_snapshots(
        &self,
        git_oids: &[GitOid],
    ) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError> {
        pg_recorded_snapshots(&self.store, git_oids)
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        pg_snapshots_by_ids(&self.store, ids)
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        pg_snapshot_reaches(&self.store, roots, target)
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        pg_reachable_snapshots(&self.store, roots)
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        pg_reachable_snapshot_rows(&self.store, roots)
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
        pg_cas_ref(
            &self.store,
            project,
            name,
            kind,
            expected,
            new_snapshot,
            reason,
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
        pg_land_main_ref(
            &self.store,
            project,
            name,
            expected_base,
            new_snapshot,
            task_id,
            reason,
        )
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        pg_list_refs(&self.store, project)
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        pg_list_projects(&self.store)
    }

    fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> {
        // PR#399 R2 P1 #2: remote checkpoint digest columns are GC roots in
        // addition to the `remote-ckpt/<job>` wip refs written by the
        // checkpoint transaction.
        let strings = self
            .store
            .list_remote_checkpoint_gc_roots()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        strings
            .into_iter()
            .map(|text| Digest::parse(&text).map_err(|e| D6StoreError::InvalidInput(e.to_string())))
            .collect()
    }

    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        // PR#399 R3 F2a: the PG method classifies columns 0/2 as snapshots,
        // column 1 as trees and columns 3/4 as standalone blobs.
        self.store
            .list_remote_checkpoint_gc_roots_typed()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        pg_retire_project_refs(&self.store, project, reason)
    }
}

impl RefLedger for LazyPgRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        self.with_store(|pg| {
            pg_record_snapshot(pg, id, git_oid, tree, parents, project, created_at_ms)
        })
    }

    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        self.with_store(|pg| pg_record_snapshots(pg, rows))
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.with_store(|pg| {
            pg.get_snapshot(&id.to_string())
                .map_err(|e| D6StoreError::Ledger(e.to_string()))?
                .map(snapshot_row_to_ledger)
                .transpose()
        })
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.with_store(|pg| {
            pg.get_snapshot_by_oid(&git_oid.to_hex())
                .map_err(|e| D6StoreError::Ledger(e.to_string()))?
                .map(snapshot_row_to_ledger)
                .transpose()
        })
    }

    fn recorded_snapshots(
        &self,
        git_oids: &[GitOid],
    ) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError> {
        self.with_store(|pg| pg_recorded_snapshots(pg, git_oids))
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        self.with_store(|pg| pg_snapshots_by_ids(pg, ids))
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        self.with_store(|pg| pg_snapshot_reaches(pg, roots, target))
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        self.with_store(|pg| pg_reachable_snapshots(pg, roots))
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        self.with_store(|pg| pg_reachable_snapshot_rows(pg, roots))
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
        self.with_store(|pg| pg_cas_ref(pg, project, name, kind, expected, new_snapshot, reason))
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
        self.with_store(|pg| {
            pg_land_main_ref(
                pg,
                project,
                name,
                expected_base,
                new_snapshot,
                task_id,
                reason,
            )
        })
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.with_store(|pg| pg_list_refs(pg, project))
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.with_store(pg_list_projects)
    }

    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        self.with_store(|pg| {
            pg.list_remote_checkpoint_gc_roots_typed()
                .map_err(|e| D6StoreError::Ledger(e.to_string()))
        })
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        self.with_store(|pg| pg_retire_project_refs(pg, project, reason))
    }
}

fn rebuild_d6_workspace_with_ledger(
    existing: &D6Workspace<DynRefLedger>,
    ledger: DynRefLedger,
) -> D6Workspace<DynRefLedger> {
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
    rebuilt
}

fn rebind_d6_store(local: &LocalWorkspaceStore, pg: &Arc<PostgresStore>) -> LocalWorkspaceStore {
    let ledger: DynRefLedger = Arc::new(PostgresRefLedger::new(Arc::clone(pg)));
    LocalWorkspaceStore::from(rebuild_d6_workspace_with_ledger(
        local.d6_workspace(),
        ledger,
    ))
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
        let routed = self.route(agent).ok()?;
        routed.store.main_copies(agent)
    }

    /// Inspect `agent`'s head snapshot as a clean merge of `main` in D6.
    pub(crate) fn d6_head_clean_merge(&self, agent: &str) -> Option<(String, Vec<String>)> {
        self.routed_store(agent)
            .ok()?
            .d6_workspace()
            .head_clean_merge(agent)
    }

    /// Whether `prior_commit` introduces any tree changes relative to its merge base with `main`
    /// in the D6 backend routed for `agent`.
    pub(crate) fn d6_prior_has_work(
        &self,
        agent: &str,
        prior_commit: &str,
    ) -> Result<bool, String> {
        let routed = self.routed_store(agent).map_err(|e| e.to_string())?;
        routed
            .d6_workspace()
            .prior_has_work(prior_commit)
            .map_err(|e| e.to_string())
    }

    /// A store for one change inside a process that goes on (a merge of
    /// main, a set-aside): it queues no push of its own, so nothing is
    /// published before its caller recorded the change; the caller then
    /// publishes it ([`publish`], through the process's pusher for the
    /// source), and dropping the store pushes nothing.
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

    /// [`WorkspaceStore::set_aside`] through the routed store, only while
    /// `ready` says the agent is idle, asked under the branch's lock
    /// ([`LocalWorkspaceStore::set_aside_when`], the same rule in every
    /// backend).
    pub(crate) fn set_aside_when(
        &self,
        branch: &BranchName,
        start: Option<&str>,
        message: &str,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<SetAside, WorkspaceError> {
        let routed = self.route(branch.as_str())?;
        let set_aside = routed.store.set_aside_when(branch, start, message, ready)?;
        // The set-aside is recorded; its publication is not part of the
        // answer. A source that is absent now is a "retry later" (its
        // pusher is told by `host_directory`, never given a silent None),
        // and one that cannot be cloned is retried from the D6 head.
        if let (SetAside::Created { .. }, Some((repo, source))) = (&set_aside, &routed.mirror)
            && let Err(error) = self.publish_branch(&routed, repo, source, branch.as_str())
        {
            eprintln!("sources: {error}");
            Self::retry_export_in_background(&self.root, &routed, repo, source, branch.as_str());
        }
        Ok(set_aside)
    }

    /// Queue a push of an agent's branch, to a source that receives them
    /// (a one-shot store's caller publishes instead).
    fn mark(&self, mirror: &Path, source: &str, agent: &str) {
        if !self.one_shot && host_directory(source) {
            crate::push::shared(source).mark(mirror, source, agent);
        }
    }

    /// Publish again every branch of an agent with an open task: the
    /// pusher's queue lives in this process's memory, so a push that was
    /// queued or backing off when the last process died is otherwise never
    /// made, and the integrator judges the task `stale` on every pass. Run
    /// once, when the Bridge is built; returns how many were queued.
    pub(crate) fn republish(&self) -> Result<usize, String> {
        let agents = self
            .store
            .publishing_agents()
            .map_err(|error| format!("agents to publish: {error}"))?;
        Ok(republish(&self.root, &agents, crate::push::shared))
    }

    /// Fetch a mirror's `main` from its source, unless that happened less
    /// than [`REFRESH_EVERY`] ago and `force` is false.
    fn refresh_main(&self, mirror: &Path, source: &str, force: bool) {
        {
            let mut refreshed = self
                .refreshed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        // A workspace still starts from the last copy of main.
        if let Err(error) = refresh(mirror, source) {
            eprintln!("sources: {error}");
        }
    }

    /// The store for one agent's workspace.
    fn route(&self, agent: &str) -> Result<Routed, WorkspaceError> {
        let source = self
            .store
            .agent_source(agent)
            .map_err(|error| unavailable(format!("mission source of {agent}: {error}")))?;
        let Some(source) = source else {
            return Ok(Routed {
                store: self.default.clone(),
                mirror: None,
            });
        };
        let key = source.clone().unwrap_or_default();
        let mut mirrors = self
            .mirrors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(routed) = mirrors.get(&key) {
            return Ok(routed.clone());
        }
        // The mirror is the project's Git border, but it is lazy: routing
        // only names its path. `ensure_branch` clones/refreshes it when D6
        // needs history it does not have, so a merge or a fork D6 can serve
        // never depends on the source being reachable. A mission without a
        // source works in a scratch project and never touches `.sources`.
        let (repo, mirror) = match &source {
            Some(source) => {
                let repo = mirror_path(&self.root, Some(source))?;
                (repo.clone(), Some((repo, source.clone())))
            }
            None => (mirror_path(&self.root, None)?, None),
        };
        let routed = Routed {
            store: Arc::new((self.factory)(&repo)),
            mirror,
        };
        mirrors.insert(key, routed.clone());
        Ok(routed)
    }

    /// Record in D6 the mission mirror's commits this root lacks, and return
    /// the source's `main` commit as the mirror holds it now.
    ///
    /// On a fresh root this imports the source's whole history (the log
    /// skipped only commits the ledger records *and* this root's CAS has);
    /// it bootstraps D6 `main` from the source's when the project has none.
    /// An existing D6 `main` is the gate's ref and is never moved here: a
    /// worker forks from the source's main commit itself.
    fn import_source(
        routed: &Routed,
        repo: &Path,
        source: &str,
    ) -> Result<Option<String>, WorkspaceError> {
        // Read only while it is a mirror of its own, held so no
        // publication swaps it meanwhile ([`MirrorHold::safe`]).
        let Some(hold) = MirrorHold::safe(repo) else {
            return Err(unavailable(format!(
                "the mission mirror {} is not a mirror of its own: not imported",
                repo.display()
            )));
        };
        Self::import_source_held(&hold, routed, repo, source)
    }

    /// [`Self::import_source`] from a mirror its caller holds (`_hold`).
    fn import_source_held(
        _hold: &MirrorHold,
        routed: &Routed,
        repo: &Path,
        source: &str,
    ) -> Result<Option<String>, WorkspaceError> {
        let d6 = routed.store.d6_workspace();
        spawn_host::GitBorderAdapter::new()
            .import_bare_repo(
                d6.store(),
                d6.ledger().as_ref(),
                d6.project_name(),
                repo,
                "mission source",
            )
            .map_err(|error| {
                unavailable(format!(
                    "import the mission source {source} into D6 project {}: {error}",
                    d6.project_name()
                ))
            })?;
        Ok(ref_commit(repo, "refs/heads/main"))
    }

    /// Bootstrap a mirror-less store from the bare Git repository its D6
    /// project names.
    ///
    /// The CLI's default store is built with `project = --repo` /
    /// `SPAWN_GIT_REPO` (the operator's seed repository), but unlike a
    /// mission source it has no mirror clone and no [`MissionWorkspaces::import_source`]
    /// step. Without this hydration the D6 base is the empty seed tree and
    /// the first agent branch mounts an empty workspace: the j05 `bb030`
    /// scenario failed at `assert_file "$SPAWN_WORKSPACE_ROOT/agent_ws/README.md"`
    /// while every tick counter and the command state looked green.
    ///
    /// This is the same idempotent border import the mission path uses: it
    /// hydrates CAS and the ledger and lands D6 `main` from the repository's
    /// `refs/heads/main` only when the project has no main yet (the caller
    /// gates on [`MissionWorkspaces::d6_has_main`]). A project that is not
    /// a readable bare repository (a pure-D6 scratch project such as
    /// `.sources/scratch.git`) is left on the empty-base behaviour.
    fn bootstrap_named_project_repo(store: &LocalWorkspaceStore) -> Result<(), WorkspaceError> {
        let d6 = store.d6_workspace();
        let project = d6.project_name();
        let repo = Path::new(project);
        let border = spawn_host::GitBorderAdapter::new();
        if !border.is_importable_bare_repo(repo) {
            return Ok(());
        }
        border
            .import_bare_repo(
                d6.store(),
                d6.ledger().as_ref(),
                project,
                repo,
                "default repository",
            )
            .map_err(|error| {
                unavailable(format!(
                    "import the default repository {} into D6 project {project}: {error}",
                    repo.display()
                ))
            })?;
        Ok(())
    }

    /// Whether the routed project already has a D6 `main` to start from.
    fn d6_has_main(routed: &Routed) -> bool {
        routed
            .store
            .d6_workspace()
            .main_snapshot()
            .ok()
            .flatten()
            .is_some()
    }

    /// Make sure the mission mirror exists before anything writes into it:
    /// routing only names its path ([`Self::route`]), so the border is
    /// cloned here, when an export first needs it. A source that cannot be
    /// reached fails this, and the caller says so and retries later; it
    /// never turns into an empty bare repository git would accept writes
    /// into. A directory there that is no mirror (no `refs/heads/main`) is
    /// not taken for one ([`mirror_ready`]): it is cloned over.
    fn ensure_border(root: &Path, repo: &Path, source: &str) -> Result<(), WorkspaceError> {
        if mirror_ready(repo) {
            return Ok(());
        }
        ensure_mirror(root, Some(source))?;
        Ok(())
    }

    /// [`Self::ensure_border`], a missing mirror's clone bounded by
    /// `timeout` ([`ensure_mirror_within`]).
    fn ensure_border_within(
        root: &Path,
        repo: &Path,
        source: &str,
        timeout: Duration,
    ) -> Result<(), WorkspaceError> {
        if mirror_ready(repo) {
            return Ok(());
        }
        ensure_mirror_within(root, Some(source), timeout)?;
        Ok(())
    }

    /// Write `agent`'s D6 checkpoint into the mission mirror as
    /// `refs/heads/<agent>`, where the pusher reads it.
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
        let Some(snap) = d6.branch_snapshot(agent).map_err(|error| {
            unavailable(format!("read {agent} of mission {source} in D6: {error}"))
        })?
        else {
            return Ok(());
        };
        let git_ref = format!("refs/heads/{agent}");
        let head = snap.git_oid.to_hex();
        if ref_commit(repo, &git_ref).as_deref() == Some(head.as_str()) {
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
            .map_err(|error| {
                unavailable(format!(
                    "export {git_ref} of mission {source} to its mirror {}: {error}",
                    repo.display()
                ))
            })?;
        Ok(())
    }

    /// Export `agent`'s D6 checkpoint and queue its push: the source sees
    /// it as `spawn/<agent>`.
    fn publish_branch(
        &self,
        routed: &Routed,
        repo: &Path,
        source: &str,
        agent: &str,
    ) -> Result<(), WorkspaceError> {
        Self::ensure_border(&self.root, repo, source)?;
        Self::export_branch(routed, repo, source, agent)?;
        self.mark(repo, source, agent);
        Ok(())
    }

    /// Export `agent`'s D6 head again, a few times, after a checkpoint's
    /// export failed: the commit is already durable, and the mirror must
    /// catch up from the D6 head rather than from a stale copy. A few
    /// attempts cover a transient ref lock; after them the next checkpoint
    /// (which exports its own head) is the retry. A mirror a failed clone
    /// never made is cloned on the first attempt that reaches its source.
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
                    std::thread::sleep(std::time::Duration::from_secs(1 << attempt.min(4)));
                    let exported = Self::ensure_border(&root, &repo, &source)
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
                // In tests the handle is registered so a scratch guard can
                // join this actor before removing the root it recreates. In
                // production the handle is dropped and the retry stays
                // detached exactly as before.
                #[cfg(test)]
                crate::sources::test_scratch::register_retry(&registry_root, handle);
                #[cfg(not(test))]
                drop(handle);
            }
            Err(error) => {
                eprintln!("sources: no export retry thread for {agent}: {error}");
            }
        }
    }

    /// Bring `agent`'s branch here up to the source's `spawn/<agent>` when
    /// that holds work collected elsewhere (AR-5C: a node's return, pushed
    /// there by the collection) the branch here lacks, before local work is
    /// admitted onto it: a checkpoint made on the older head would fork it,
    /// and its push be refused as a rewrite. The source's branch is read
    /// into the mirror at `refs/heads/spawn/<agent>` (as a clone holds it)
    /// within [`crate::push::REMOTE_RETURN_PROBE_TIMEOUT`]; when the branch
    /// here already holds it (at it or past it, read in the mirror), or the
    /// source has none, nothing changes. Otherwise the commit is imported
    /// into D6 and the branch fast-forwarded to it, the mounted `workspace`
    /// with it ([`spawn_host::D6Workspace::fast_forward_branch`]: refused
    /// while `ready` refuses, or while the workspace holds changes no
    /// checkpoint took; an error when the branch here has diverged), or,
    /// for an agent with no branch here yet, the branch made at it; then
    /// exported to the mirror. Whether the branch moved.
    ///
    /// `returned`, the commit of the agent's newest work returned from a
    /// node and recorded here
    /// (`PostgresStore::agent_remote_return_head`), must be held by the
    /// branch here afterwards (at it or past it, in D6 or in the mirror):
    /// an error when it is not (the return went to another source, or the
    /// source lost it), or when the agent has no source to take it from,
    /// so local work is never admitted onto a branch without it.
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
                    "{agent} has work returned from a node ({commit}) but no source to take it \
                     from"
                ))),
                None => Ok(false),
            };
        };
        let moved = self.take_published(&routed, agent, workspace, ready, returned)?;
        if let Some(commit) = returned {
            let d6 = routed.store.d6_workspace();
            let here = d6
                .branch_snapshot(agent)
                .map_err(|error| unavailable(format!("read {agent} in D6: {error}")))?
                .map(|head| head.git_oid.to_hex());
            let holds = d6.branch_reaches(agent, commit)?
                || here.as_deref().is_some_and(|here| {
                    here == commit
                        || MirrorHold::safe(&repo)
                            .is_some_and(|_hold| mirror_is_ancestor(&repo, commit, here))
                });
            let unrelated_history = !holds
                && MirrorHold::safe(&repo).is_some_and(|_hold| {
                    matches!(
                        crate::agent_jobs::commit_lineage(
                            &repo.to_string_lossy(),
                            commit,
                            "refs/heads/main"
                        ),
                        Ok(crate::agent_jobs::CommitLineage::Unrelated {})
                    )
                });
            if !holds && !unrelated_history {
                return Err(unavailable(format!(
                    "{agent}'s branch here lacks its work returned from a node ({commit}): not \
                     published to {source}, or lost there"
                )));
            }
        }
        Ok(moved)
    }

    /// [`Self::reconcile_published`]'s move: `agent`'s branch here brought
    /// up to the source's `spawn/<agent>` through the mission mirror. A
    /// source branch that does not hold the agent's recorded return
    /// (`returned`: it was removed and made again without it) is refused
    /// before anything here moves: neither D6 nor the mounted workspace is
    /// taken to it.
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
        Self::ensure_border_within(&self.root, repo, source, timeout)?;
        let d6 = routed.store.d6_workspace();
        // Read, and imported from, under one hold of the mirror, while it
        // is a mirror of its own: no publication swaps it between the
        // fetch and the import. The hold ends before the branch moves and
        // its export takes a hold of its own. Its lock is waited for within
        // the read's bound ([`hold_safe_mirror_within`]): a publication
        // holding it longer leaves the reconciliation to a later pass.
        let hold = hold_safe_mirror_within(repo, Instant::now() + timeout)?;
        let Some(published) = fetch_published(repo, source, agent)? else {
            return Ok(false);
        };
        let head = d6
            .branch_snapshot(agent)
            .map_err(|error| unavailable(format!("read {agent} in D6: {error}")))?;
        if let Some(head) = &head {
            let here = head.git_oid.to_hex();
            if here == published || mirror_is_ancestor(repo, &published, &here) {
                return Ok(false);
            }
        }
        if let Some(commit) = returned
            && published != commit
            && !mirror_is_ancestor(repo, commit, &published)
            && !matches!(
                crate::agent_jobs::commit_lineage(
                    &repo.to_string_lossy(),
                    commit,
                    "refs/heads/main"
                ),
                Ok(crate::agent_jobs::CommitLineage::Unrelated {})
            )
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
        // The import may have made the branch here, from the mirror's own
        // (older) copy of it: it is read again, and a branch there is
        // brought up to the source's like any (none moves if it is level).
        let fast_forward = || d6.fast_forward_branch(agent, &published, workspace, ready);
        let there = d6
            .branch_snapshot(agent)
            .map_err(|error| unavailable(format!("read {agent} in D6: {error}")))?;
        let moved = if there.is_some() {
            fast_forward()?
        } else {
            let branch = BranchName::new(agent).map_err(|error| unavailable(error.to_string()))?;
            match routed
                .store
                .ensure_branch(&branch, Some(published.as_str()))?
            {
                Branch::Created(_) => true,
                // Made meanwhile, wherever: taken up like any branch here.
                Branch::Existing => fast_forward()?,
            }
        };
        if moved {
            Self::export_branch(routed, repo, source, agent)?;
        }
        Ok(moved)
    }

    /// Publish a one-shot change ([`Self::one_shot`]) now: its caller
    /// recorded the change, and a one-shot store queues no push of its own.
    pub(crate) fn publish_agent(&self, agent: &str) -> Result<Option<Pushed>, WorkspaceError> {
        let routed = self.route(agent)?;
        let Some((repo, source)) = routed.mirror.clone() else {
            return Ok(None);
        };
        let exported = Self::ensure_border(&self.root, &repo, &source)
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

/// The mirror of a mission's source under `<root>/.sources/`, cloned on
/// first use; an empty scratch repository when the mission has none.
pub(crate) fn ensure_mirror(root: &Path, source: Option<&str>) -> Result<PathBuf, WorkspaceError> {
    let Some(source) = source else {
        return scratch_mirror(root);
    };
    mission_mirror(root, source).map_err(WorkspaceError::from)
}

/// The scratch repository of a root whose mission has no source
/// (`<root>/.sources/scratch.git`), an empty bare repository made on first
/// use as a mission's mirror is: in a staging directory beside `.sources`
/// ([`Staged`]), published into it under the mirror's lock
/// ([`publish_mirror`]). One there laid out as a repository of its own is
/// kept; a `.sources` that is a link or a file is refused.
fn scratch_mirror(root: &Path) -> Result<PathBuf, WorkspaceError> {
    let mirror = mirror_path(root, None)?;
    if mirror_layout_safe(&mirror) {
        return Ok(mirror);
    }
    let staged = Staged::new(root, &mirror)?;
    git(&["init", "--quiet", "--bare", &staged.path.to_string_lossy()])?;
    publish_mirror(&staged, root, &mirror, None, || true)?;
    Ok(mirror)
}

/// [`ensure_mirror`] whose clone of a missing mirror is bounded by `timeout`
/// ([`mission_mirror_within`]): what a collection and a reconciliation of
/// work returned from a node (AR-5C) use, so a source that does not answer
/// never stalls them; a mirror already there is used as it is.
pub(crate) fn ensure_mirror_within(
    root: &Path,
    source: Option<&str>,
    timeout: Duration,
) -> Result<PathBuf, WorkspaceError> {
    let Some(source) = source else {
        return ensure_mirror(root, None);
    };
    mission_mirror_within(root, source, Some(timeout)).map_err(WorkspaceError::from)
}

/// [`ensure_mirror`] of a mission's `source`, telling a source that answered
/// without `refs/heads/main` ([`MainUnread::NoMain`]) from any other
/// failure: a fork refuses the first by name whatever D6 holds, and may
/// start from D6's main only on the second (P2-4).
pub(crate) fn mission_mirror(root: &Path, source: &str) -> Result<PathBuf, MainUnread> {
    mission_mirror_within(root, source, None)
}

/// [`mission_mirror`], bounded by `timeout` when one is given: the clone
/// ([`crate::push::git_bounded`]: past it git and everything it started
/// are killed and reaped, and the clone fails as any clone does) and the
/// wait for the mirror's lock to publish it ([`lock_exclusive_within`])
/// share that one bound.
///
/// A mirror is used once it is a repository holding `refs/heads/main`.
/// Otherwise the source is cloned into a staging directory of this call's
/// own under the root, beside `.sources` and never in it ([`Staged`]),
/// checked there, and renamed into place ([`publish_mirror`]): a reader
/// never sees a partial mirror, two callers cloning the same missing
/// mirror at once never remove or write into each other's work (the one
/// whose rename loses uses the winner's mirror), and git never writes
/// through a `.sources` replaced meanwhile. A `.sources` that is a link or
/// a file is refused before anything is cloned. A clone that fails, or a
/// source without `refs/heads/main`, removes only its own staging
/// directory.
fn mission_mirror_within(
    root: &Path,
    source: &str,
    timeout: Option<Duration>,
) -> Result<PathBuf, MainUnread> {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let mirror = mirror_path(root, Some(source)).map_err(MainUnread::Failed)?;
    // A source is handed to git only once it is one ([`MissionSource`]):
    // a source stored before the check is refused here, not run.
    let source =
        MissionSource::parse(source).map_err(|error| MainUnread::Failed(unavailable(error)))?;
    let source = source.as_str();
    if mirror_ready(&mirror) {
        return Ok(mirror);
    }
    let staged = Staged::new(root, &mirror).map_err(MainUnread::Failed)?;
    let target = staged.path.to_string_lossy().to_string();
    // A clone of its own (`--no-local`): a source on this host is read as
    // any other, so the mirror never borrows its objects (no
    // `objects/info/alternates` copied, no hard links into it).
    let clone = [
        "clone",
        "--quiet",
        "--bare",
        "--no-local",
        "--",
        source,
        target.as_str(),
    ];
    let cloned = if let Some(deadline) = deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        crate::push::git_bounded(&clone, left)
            .map(|_| ())
            .map_err(|unanswered| unavailable(unanswered.to_string()))
    } else {
        git(&clone).map(|_| ())
    };
    cloned.map_err(MainUnread::Failed)?;
    // The mission's branch is its source's `refs/heads/main`, in the clone
    // as on the source (D6). A source that has none is refused here, and
    // nothing falls back to its `HEAD`, which is only whichever branch
    // someone last checked out. The refused clone is never published, so
    // every later read clones and refuses again rather than writing into a
    // repository that lacks the mission's branch.
    if ref_commit(&staged.path, "refs/heads/main").is_none() {
        return Err(MainUnread::NoMain(source.to_string()));
    }
    // Nothing is published that is not laid out as a mirror of its own: a
    // mirror never ready would be cloned over, again and again.
    if !pinned::mirror_layout_safe_at(&staged.root, staged.name.as_str()) {
        return Err(MainUnread::Failed(unavailable(format!(
            "the clone of {source} is not a repository of its own (a link in it, or borrowed \
             objects): not published"
        ))));
    }
    publish_mirror(&staged, root, &mirror, deadline, || {
        ref_commit(&mirror, "refs/heads/main").is_some()
    })
    .map_err(MainUnread::Failed)?;
    Ok(mirror)
}

/// A staging directory of this call's own directly under a root (as its
/// links resolve, held open: [`pinned::open_canonical_root_dir`]), never
/// in its `.sources` (`.sources-clone-<mirror's name>.<pid>.<n>`), which a
/// clone or an init fills before [`publish_mirror`] renames it into
/// place. Whatever is left of it when dropped is removed through the
/// root's descriptor ([`pinned::remove_entry_at`]).
struct Staged {
    /// The root, held open.
    root: OwnedFd,
    /// The staging directory's name in the root.
    name: String,
    /// Its path, for git.
    path: PathBuf,
}

impl Staged {
    /// A fresh staging directory for `mirror` under `root` (made when
    /// missing). A `.sources` there that is no directory of its own (a
    /// link, wherever it leads, or a file) is refused first: nothing is
    /// cloned for a place a link holds.
    fn new(root: &Path, mirror: &Path) -> Result<Self, WorkspaceError> {
        let (canonical, root_fd) = pinned::open_canonical_root_dir(root, true)
            .map_err(|error| unavailable(format!("open the root {}: {error}", root.display())))?;
        if let Err(error) = pinned::open_sources_dir_at(&root_fd, false)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(sources_refused(&canonical, &error));
        }
        let mirror_name = mirror.file_name().unwrap_or_default().to_string_lossy();
        let name = fresh_name(&format!(".sources-clone-{mirror_name}"));
        let path = canonical.join(&name);
        rustix::fs::mkdirat(&root_fd, name.as_str(), Mode::from_raw_mode(0o755))
            .map_err(|error| unavailable(format!("make {}: {error}", path.display())))?;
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

/// Why the `.sources` of the root `canonical` was not taken: it is a link
/// or a file, or it could not be read (`error`).
fn sources_refused(canonical: &Path, error: &std::io::Error) -> WorkspaceError {
    unavailable(format!(
        "{} is not a directory of its own (a link, or a file): no mirror is made or published \
         in it ({error})",
        canonical.join(pinned::SOURCES).display()
    ))
}

/// Publish the checked `staged` directory as `mirror`, under an exclusive
/// hold of `mirror`'s own lock ([`mirror_lock_path`], opened never through
/// a link, [`spawn_host::open_lock_nofollow`]), waited for until
/// `deadline` when one is given ([`lock_exclusive_within`]), so no two
/// callers publish, or swap out, that mirror at once, and none does while
/// a reader holds it ([`MirrorHold`]); another source's mirror is never
/// waited on. The clone itself ran before, unlocked. Under the lock the
/// root's `.sources` is made when missing and opened, never through a link
/// ([`pinned::open_sources_dir_at`]), and every move after acts through
/// that descriptor ([`publish_pinned`]): a `.sources` that is a link is
/// refused, and one replaced meanwhile is never written through. What was
/// moved aside is removed once the lock is released, through it too.
fn publish_mirror(
    staged: &Staged,
    root: &Path,
    mirror: &Path,
    deadline: Option<Instant>,
    keeps: impl FnOnce() -> bool,
) -> Result<(), WorkspaceError> {
    let lock_path = mirror_lock_path(root, mirror);
    let unlocked =
        |error: std::io::Error| unavailable(format!("lock {}: {error}", lock_path.display()));
    let lock = spawn_host::open_lock_nofollow(&lock_path).map_err(unlocked)?;
    let locked = match deadline {
        Some(deadline) => lock_exclusive_within(&lock, deadline),
        None => lock.lock(),
    };
    locked.map_err(unlocked)?;
    let sources = pinned::open_sources_dir_at(&staged.root, true)
        .map_err(|error| sources_refused(&spawn_host::canonical_root(root), &error))?;
    let name = mirror.file_name().unwrap_or_default();
    let published = publish_pinned(staged, &sources, name, keeps);
    drop(lock);
    if let Ok(Some(broken)) = &published {
        let _ = pinned::remove_entry_at(&sources, broken.as_str());
    }
    published.map(|_| ())
}

/// [`publish_mirror`]'s moves, through descriptors alone: the root's
/// (`staged.root`) and its `.sources`' (`sources`, opened once). A mirror
/// `name` there laid out as one of its own
/// ([`pinned::mirror_layout_safe_at`]), in the `.sources` the root still
/// names ([`pinned::is_sources_of`]), and holding what `keeps` asks of it,
/// is kept (`staged` is removed when dropped). Anything else there (no
/// `refs/heads/main`: a directory a crash or an earlier version left, or a
/// link) is moved aside, never followed, and the staged directory renamed
/// in: the name it was moved aside to, for its removal. A rename that
/// fails puts back what was there.
fn publish_pinned(
    staged: &Staged,
    sources: &OwnedFd,
    name: &std::ffi::OsStr,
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
        rustix::fs::renameat(sources, name, sources, broken.as_str()).map_err(|error| {
            unavailable(format!("move aside the mirror .sources/{shown}: {error}"))
        })?;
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

/// Whether `mirror` is a repository holding `refs/heads/main`, as a mirror
/// published by [`mission_mirror_within`] is: laid out as one
/// ([`mirror_layout_safe`]), and the branch.
fn mirror_ready(mirror: &Path) -> bool {
    mirror_layout_safe(mirror) && ref_commit(mirror, "refs/heads/main").is_some()
}

/// Whether `mirror` is laid out as a bare repository of its own, read
/// through descriptors and never through a link
/// ([`pinned::mirror_layout_safe_at`]): a directory holding a `HEAD` file
/// and `objects` and `refs` directories, no `objects/info/alternates`
/// (objects borrowed from elsewhere), and no link anywhere in it. A mirror
/// in a root's `.sources` is read through that root (as its links resolve)
/// and its `.sources` opened never through a link
/// ([`pinned::open_sources_dir_at`]), so a `.sources` that is a link
/// refuses every mirror under it; a repository anywhere else, through the
/// directory it is in. Git run on a mirror laid out so reads and writes
/// only it, never a repository elsewhere a link leads to (no mirror of
/// this root's).
fn mirror_layout_safe(mirror: &Path) -> bool {
    let (Some(parent), Some(name)) = (mirror.parent(), mirror.file_name()) else {
        return false;
    };
    if parent
        .file_name()
        .is_some_and(|directory| directory == pinned::SOURCES)
    {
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

/// The lock of the mirror `mirror` under `root`'s `.sources`:
/// `<root>/.sources-<mirror's name>.lock`, one per mirror, beside the
/// directory (never in it, so a clone over the mirror keeps it), in the
/// root as its links resolve ([`spawn_host::canonical_root`]): every
/// spelling of one root (through a link to it, or with `..` in it) names
/// the one lock.
fn mirror_lock_path(root: &Path, mirror: &Path) -> PathBuf {
    let name = mirror.file_name().unwrap_or_default().to_string_lossy();
    spawn_host::canonical_root(root).join(format!(".sources-{name}.lock"))
}

/// [`mirror_lock_path`] of `mirror` when it is in a root's `.sources`;
/// `None` for a repository anywhere else (no mirror this root publishes).
pub(crate) fn mirror_lock_for(mirror: &Path) -> Option<PathBuf> {
    let directory = mirror.parent()?;
    if directory.file_name()? != ".sources" {
        return None;
    }
    Some(mirror_lock_path(directory.parent()?, mirror))
}

/// A shared hold of a mirror's lock ([`mirror_lock_for`]): while it is
/// held, no publication swaps the mirror out ([`publish_mirror`]), so what
/// is checked of it is what git then reads and writes. One hold covers
/// every read and write its holder makes: nothing taking a hold of its own
/// (a push, a refresh, a publication) runs while one is held, and a helper
/// run under one is given it (`_held`, `&MirrorHold`).
pub(crate) struct MirrorHold {
    /// The lock file, held shared; none for a repository outside a root's
    /// `.sources`.
    _lock: Option<std::fs::File>,
}

impl MirrorHold {
    /// Hold `mirror`'s lock shared, waiting for it until `deadline` when
    /// one is given ([`lock_shared_within`]), as long as it takes otherwise.
    fn shared(mirror: &Path, deadline: Option<Instant>) -> std::io::Result<Self> {
        let lock = mirror_lock_for(mirror)
            .map(|path| -> std::io::Result<std::fs::File> {
                let lock = spawn_host::open_lock_nofollow(&path)?;
                match deadline {
                    Some(deadline) => lock_shared_within(&lock, deadline)?,
                    None => lock.lock_shared()?,
                }
                Ok(lock)
            })
            .transpose()?;
        Ok(Self { _lock: lock })
    }

    /// [`hold_safe_mirror`], `None` for its error.
    fn safe(mirror: &Path) -> Option<Self> {
        hold_safe_mirror(mirror).ok()
    }
}

/// A hold of `mirror` ([`MirrorHold`]) once it is laid out as a mirror of
/// its own under the hold ([`mirror_layout_safe`]): its lock held shared
/// when it is in a root's `.sources` ([`mirror_lock_for`]), and only the
/// check for a bare repository anywhere else. An error when the lock
/// cannot be taken (never waived) or the mirror is not one of its own:
/// nothing is to be read from or run on it.
pub(crate) fn hold_safe_mirror(mirror: &Path) -> Result<MirrorHold, WorkspaceError> {
    hold_safe(mirror, None)
}

/// [`hold_safe_mirror`], its lock waited for until `deadline` at most
/// ([`lock_shared_within`]): a publication holding it past then is an
/// error, which the caller tries again later, never a wait past its bound.
pub(crate) fn hold_safe_mirror_within(
    mirror: &Path,
    deadline: Instant,
) -> Result<MirrorHold, WorkspaceError> {
    hold_safe(mirror, Some(deadline))
}

/// [`hold_safe_mirror`], bounded by `deadline` when one is given.
fn hold_safe(mirror: &Path, deadline: Option<Instant>) -> Result<MirrorHold, WorkspaceError> {
    let hold = MirrorHold::shared(mirror, deadline)
        .map_err(|error| unavailable(format!("hold the mirror {}: {error}", mirror.display())))?;
    if !mirror_layout_safe(mirror) {
        return Err(unavailable(format!(
            "{} is not a mirror of its own (a link, in it or at its .sources, borrowed objects, \
             or no HEAD file, objects or refs of its own): nothing is read from or run on it",
            mirror.display()
        )));
    }
    Ok(hold)
}

/// How long a lock wait bounded by a deadline ([`lock_shared_within`],
/// [`lock_exclusive_within`]) sleeps between two tries.
const LOCK_RETRY: Duration = Duration::from_millis(10);

/// Lock `file` shared, tried again until `deadline`
/// ([`std::fs::File::try_lock_shared`]): [`std::io::ErrorKind::TimedOut`]
/// once it passes with the lock still held exclusively elsewhere.
fn lock_shared_within(file: &std::fs::File, deadline: Instant) -> std::io::Result<()> {
    lock_within(deadline, || file.try_lock_shared())
}

/// Lock `file` exclusively, tried again until `deadline`
/// ([`std::fs::File::try_lock`]): [`std::io::ErrorKind::TimedOut`] once it
/// passes with the lock still held elsewhere.
fn lock_exclusive_within(file: &std::fs::File, deadline: Instant) -> std::io::Result<()> {
    lock_within(deadline, || file.try_lock())
}

/// `try_lock` until it takes the lock, sleeping [`LOCK_RETRY`] (at most
/// what is left) between tries, or until `deadline` passes.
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

/// A fresh name of this call's own: `stem`, the process's id and a count
/// (`<stem>.<pid>.<n>`).
fn fresh_name(stem: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{stem}.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// Why a mission's mirror could not follow its source's `refs/heads/main`
/// ([`mission_mirror`], [`refresh`]).
#[derive(Debug)]
pub(crate) enum MainUnread {
    /// The source answered, and has no `refs/heads/main` (the source, as
    /// named): a refusal by name ([`no_source_main`]), never a reason to
    /// start from the mirror's last copy of main or from D6's.
    NoMain(String),
    /// Anything else (an unreachable source, a broken mirror), in the
    /// failing call's words: the mirror's `main` is then only the last copy.
    Failed(WorkspaceError),
}

impl std::fmt::Display for MainUnread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoMain(source) => write!(f, "{}", no_source_main(source)),
            // The call's own words, as a failed refresh always said them.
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

/// Whether `source` lists `refs/heads/main` itself, or an error when it
/// cannot be read. `ls-remote` matches a pattern against every ref's tail,
/// so `refs/heads/main` also lists `refs/heads/archive/refs/heads/main`:
/// only a line whose ref column is exactly `refs/heads/main` is main
/// (P2-4).
fn lists_main(source: &str, bound: Option<Duration>) -> Result<bool, WorkspaceError> {
    let listed = source_git(
        &["ls-remote", "--heads", "--", source, "refs/heads/main"],
        bound,
    )?;
    Ok(listed.lines().any(|line| {
        line.split_once('\t')
            .is_some_and(|(_, name)| name == "refs/heads/main")
    }))
}

/// The refusal of a source that has no `refs/heads/main` (D6): a mission's
/// branch is its source's main, never its `HEAD`.
fn no_source_main(source: &str) -> WorkspaceError {
    unavailable(format!(
        "the source {source} has no refs/heads/main: a mission's branch is its source's main, \
         never its HEAD"
    ))
}

/// Queue a push of each `(agent, source)` branch that this host's mirror
/// of a source receiving branches holds, on `pusher_of(source)`. A branch
/// the source already has is pushed as a no-op; one it lacks, or has
/// behind, is published. A source that is not there now ([`host_directory`])
/// is queued too: this runs once, so a source left out here would stay
/// without its branches until the next restart, and the pusher retries a
/// failed push, at most every five minutes, until the source is back.
/// Returns how many were queued.
fn republish(
    root: &Path,
    agents: &[(String, Option<String>)],
    pusher_of: impl Fn(&str) -> Arc<Pusher>,
) -> usize {
    let mut queued = 0;
    for (agent, source) in agents {
        let Some(source) = source.as_deref().filter(|source| host_directory(source)) else {
            continue;
        };
        let mirror = root.join(".sources").join(mirror_name(source));
        if MirrorHold::safe(&mirror).is_some_and(|_hold| has_branch(&mirror, agent)) {
            pusher_of(source).mark(&mirror, source, agent);
            queued += 1;
        }
    }
    queued
}

/// Push `agent`'s branch from `mirror` to `source` now, through the
/// process's pusher for `source` ([`Pusher::push_now`]): what a one-shot
/// store changed (a set-aside, a merge of main) is published before its
/// caller goes on. A source that is a local path but not there now still
/// counts ([`host_directory`]): its push fails at once and the pusher
/// queues it, retrying until the source is back. `None`: `source` is not a
/// local target that ever receives branches (a remote URL).
pub(crate) fn publish(mirror: &Path, source: &str, agent: &str) -> Option<Pushed> {
    publish_with(&crate::push::shared(source), mirror, source, agent)
}

/// [`publish`] on `pusher`.
pub(crate) fn publish_with(
    pusher: &Pusher,
    mirror: &Path,
    source: &str,
    agent: &str,
) -> Option<Pushed> {
    host_directory(source).then(|| pusher.push_now(mirror, source, agent))
}

/// Push `agent`'s branch from this host's mirror again when its head is
/// `recorded`, the agent's latest recorded checkpoint, which the source
/// lacks: a push queued in a process that died before it was made (a merge
/// of main's, whose record is in the log) would otherwise leave the
/// integrator judging the task `stale` on every pass, forever (issue #8). A
/// head past the record is not pushed: its own record is due, and its push
/// with it. `None`: nothing was pushed (another head, no branch, a source
/// that receives none, a mirror that is not one of its own).
///
/// The head is read, and `recorded` itself pushed (never the branch's
/// name, which may move meanwhile), without force, under one hold of the
/// mirror ([`MirrorHold::safe`], [`crate::push::push_commit_held`]).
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
    if head != recorded {
        return None;
    }
    Some(crate::push::push_commit_held(
        &hold, mirror, source, &head, agent,
    ))
}

/// Bring a mirror's `main` up to its source's `refs/heads/main`. The source
/// branch is explicit everywhere (fork, merge, landing, refresh): remote
/// `HEAD` is a default that may name another branch, and following it put a
/// topic branch where main was. A source that cannot be reached leaves the
/// mirror as it was, and says so: the mirror's `main` is then only the last
/// copy, not the source's main. A workspace may start from it; the
/// integrator may not judge or halt by it. A source that answered without
/// `refs/heads/main` is [`MainUnread::NoMain`], told apart here, once: a
/// second probe could find the source gone and lose it (P2-4). Something
/// at `mirror` that is not laid out as a mirror of its own (a link, or one
/// inside it, or borrowed objects: [`mirror_layout_safe`]) is refused
/// before git runs, so nothing is fetched into a repository a link leads
/// to. The check and the fetch run under a shared hold of the mirror's
/// lock ([`MirrorHold`]), so no publication swaps it between them; a lock
/// that cannot be taken fails the refresh before git runs.
pub(crate) fn refresh(mirror: &Path, source: &str) -> Result<(), MainUnread> {
    refresh_and(mirror, source, |_| Ok(()), None)
}

/// [`refresh`] with every source-facing git call bounded by `timeout`
/// (the controller's dispatch path): a hung or unreachable source must not
/// freeze `Integrator::pass` or starve the redispatch backoff.
pub(crate) fn refresh_bounded(
    mirror: &Path,
    source: &str,
    timeout: Duration,
) -> Result<(), MainUnread> {
    refresh_and(mirror, source, |_| Ok(()), Some(timeout))
}

/// [`refresh`], then the commit `git_ref` names in the mirror, read under
/// the same hold of it as the fetch: no publication swaps the mirror
/// between the fetch and the read, so the commit is the one fetched (a
/// mission's main, which may halt it). A refresh that failed reads
/// nothing.
pub(crate) fn refresh_ref(
    mirror: &Path,
    source: &str,
    git_ref: &str,
) -> Result<String, WorkspaceError> {
    refresh_and(
        mirror,
        source,
        |path| git(&["--git-dir", path, "rev-parse", git_ref]).map_err(MainUnread::Failed),
        None,
    )
    .map_err(WorkspaceError::from)
}

/// [`refresh`], then `read` (given the mirror's path) under the same hold.
/// `bound` bounds the source fetch and the no-main probe; local reads in
/// `read` stay unbounded.
fn refresh_and<T>(
    mirror: &Path,
    source: &str,
    read: impl FnOnce(&str) -> Result<T, MainUnread>,
    bound: Option<Duration>,
) -> Result<T, MainUnread> {
    let path = mirror.to_string_lossy();
    MissionSource::parse(source).map_err(|error| {
        MainUnread::Failed(unavailable(format!("not refreshing {path}: {error}")))
    })?;
    let _hold = MirrorHold::shared(mirror, None).map_err(|error| {
        MainUnread::Failed(unavailable(format!(
            "not refreshing {path}: its lock: {error}"
        )))
    })?;
    if std::fs::symlink_metadata(mirror).is_ok() && !mirror_layout_safe(mirror) {
        return Err(MainUnread::Failed(unavailable(format!(
            "not refreshing {path}: not a mirror of its own (a link, or one in it, or no HEAD file, \
             objects or refs of its own)"
        ))));
    }
    if let Err(error) = source_git(
        &[
            "--git-dir",
            &path,
            "fetch",
            "--quiet",
            "--",
            source,
            "+refs/heads/main:refs/heads/main",
        ],
        bound,
    ) {
        // A source that has no `refs/heads/main` is refused by name, as at
        // the clone; anything else (an unreachable source, a broken mirror)
        // keeps git's own words.
        if matches!(lists_main(source, bound), Ok(false)) {
            return Err(MainUnread::NoMain(source.to_string()));
        }
        return Err(MainUnread::Failed(unavailable(format!(
            "could not refresh {path} from {source}: {error}"
        ))));
    }
    read(&path)
}

/// The commit a ref of a bare repository points at, if it exists.
pub(crate) fn ref_commit(repo: &Path, reference: &str) -> Option<String> {
    git(&[
        "--git-dir",
        &repo.to_string_lossy(),
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{reference}^{{commit}}"),
    ])
    .ok()
}

/// The text of `path` at `main` of the bare repository `mirror`, read
/// through the controller's git (never a checkout on this host): `None`
/// when main holds no file there. `path` is relative to the repository's
/// root, as a mission's mirror-backed backlog and registry name theirs.
/// The mirror is held and checked first ([`hold_safe_mirror`]: laid out as
/// a mirror of its own, no link, no borrowed objects), and the blob read is
/// the one object the single listing of main named, never main looked up
/// again.
pub(crate) fn main_blob(mirror: &Path, path: &str) -> Result<Option<String>, String> {
    let _hold = hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
    let repo = mirror.to_string_lossy();
    let Some((_, oid)) = main_listed_blobs(&repo, path)?
        .into_iter()
        .find(|(named, _)| named == path)
    else {
        return Ok(None);
    };
    blob_text(&repo, &oid).map(Some)
}

/// Every file directly in `directory` at `main` of the bare repository
/// `mirror` whose name ends with `suffix`, as `(path, text)` by path, read
/// through the controller's git, under one hold of the checked mirror
/// ([`main_blob`]), each blob by the object id main's one listing named. A
/// directory main does not hold has none.
pub(crate) fn main_blobs(
    mirror: &Path,
    directory: &str,
    suffix: &str,
) -> Result<Vec<(String, String)>, String> {
    let _hold = hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
    let repo = mirror.to_string_lossy();
    let inside = format!("{}/", directory.trim_end_matches('/'));
    let mut blobs: Vec<(String, String)> = main_listed_blobs(&repo, &inside)?
        .into_iter()
        .filter(|(path, _)| path.ends_with(suffix))
        .collect();
    blobs.sort_unstable();
    blobs
        .into_iter()
        .map(|(path, oid)| blob_text(&repo, &oid).map(|text| (path, text)))
        .collect()
}

/// The blobs `git ls-tree -z` lists at main for `spec` in `repo`, as
/// `(path, object id)`: trees and submodules are left out, and an entry
/// whose object id is not hexadecimal is refused.
fn main_listed_blobs(repo: &str, spec: &str) -> Result<Vec<(String, String)>, String> {
    let listed = git(&["--git-dir", repo, "ls-tree", "-z", MAIN_REF, spec])
        .map_err(|error| error.to_string())?;
    let mut blobs = Vec::new();
    for (meta, path) in listed
        .split('\0')
        .filter_map(|entry| entry.split_once('\t'))
    {
        let mut fields = meta.split_whitespace();
        if fields.nth(1) != Some("blob") {
            continue;
        }
        let oid = fields.next().unwrap_or_default();
        if oid.is_empty() || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!("main of {repo} lists {path} with no object id"));
        }
        blobs.push((path.to_string(), oid.to_string()));
    }
    Ok(blobs)
}

/// The text of blob `oid` of `repo`.
fn blob_text(repo: &str, oid: &str) -> Result<String, String> {
    git(&["--git-dir", repo, "cat-file", "blob", oid]).map_err(|error| error.to_string())
}

/// The branch a mirror-backed read takes its files from.
const MAIN_REF: &str = "refs/heads/main";

/// Whether a bare repository already has a branch.
fn has_branch(repo: &Path, branch: &str) -> bool {
    ref_commit(repo, &format!("refs/heads/{branch}")).is_some()
}

/// Whether agents' branches are published to `source` (`spawn/<agent>`,
/// for the integrator to land): only a directory on this host. A remote may
/// be public, and every agent commit would leave the host.
pub(crate) fn receives_branches(source: &str) -> bool {
    let path = Path::new(source);
    !source.contains("://") && path.is_absolute() && path.is_dir()
}

/// The commit the source's `spawn/<agent>` names, read into the mirror
/// `repo` at `refs/heads/spawn/<agent>` (where a clone of the source holds
/// it) within [`crate::push::REMOTE_RETURN_PROBE_TIMEOUT`] per read (a
/// fetch that timed out is not followed by an `ls-remote`; both read
/// through the mirror): `None` when the source has no such branch (none of
/// its refs is exactly it); an error when it could not be read.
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
    let fetched = crate::push::git_bounded(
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
    );
    if let Err(error) = fetched {
        let unread = || {
            unavailable(format!(
                "read spawn/{agent} of {}: {error}",
                source.as_str()
            ))
        };
        // A source that did not answer the fetch is not asked again.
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
            .filter_map(|line| line.split_once('\t'))
            .any(|(_, name)| name.trim_end() == branch);
        return if named { Err(unread()) } else { Ok(None) };
    }
    Ok(ref_commit(repo, &branch))
}

/// Whether `ancestor` is an ancestor of `of` (or it) in the mirror `repo`:
/// `false` when git says no or cannot tell (a commit the mirror lacks).
fn mirror_is_ancestor(repo: &Path, ancestor: &str, of: &str) -> bool {
    controller_git()
        .arg("--git-dir")
        .arg(repo)
        .args(["merge-base", "--is-ancestor", ancestor, of])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether `source` is the kind that receives branches, there now or not:
/// a path on this host that is a directory or, for now, nothing (a volume
/// not mounted, a directory being moved). Its branches are still owed: a
/// push queued for it fails and is retried with the pusher's growing pause
/// until the source is back ([`crate::push`]).
fn host_directory(source: &str) -> bool {
    let path = Path::new(source);
    !source.contains("://") && path.is_absolute() && (path.is_dir() || !path.exists())
}

/// How long a take-back that failed to read its source marks the source
/// unreadable for `source_away` ([`source_readable`]): a failing take-back
/// is tried every pass, so the mark stays while it fails.
const TAKE_BACK_MARK: Duration = Duration::from_mins(2);

/// When a take-back from what was published last failed, by source
/// (objective 205 R5): what `source_away` reads beside `ls-remote`, which
/// lists a ref the source cannot send. Cleared by a take-back that gets
/// through or reads nothing published.
static TAKE_BACK_FAILED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

fn take_back_failed(source: &str, failed: bool) {
    let mut marks = TAKE_BACK_FAILED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let marks = marks.get_or_insert_with(HashMap::new);
    if failed {
        marks.insert(source.to_string(), Instant::now());
    } else {
        marks.remove(source);
    }
}

/// Whether a take-back from `source` failed in the last [`TAKE_BACK_MARK`].
fn take_back_failing(source: &str) -> bool {
    TAKE_BACK_FAILED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|marks| marks.get(source))
        .is_some_and(|at| at.elapsed() < TAKE_BACK_MARK)
}

/// Whether a mission source on this host is there for its agents' branches
/// (`source_away`, objective 205 R5): a directory, one git can read (`git
/// ls-remote --heads`), and no take-back from it failed in the last
/// [`TAKE_BACK_MARK`]. An empty directory, a plain one, or a source whose
/// published ref cannot be fetched is away: a branch gone from its mirror
/// cannot be taken back from it, and its checkpoint waits.
pub(crate) fn source_readable(source: &str) -> bool {
    Path::new(source).is_dir()
        && git(&["ls-remote", "--heads", "--", source]).is_ok()
        && !take_back_failing(source)
}

/// Whether `source` is a path on this host, there now or not: the kind
/// whose mirror's branches are published to it.
fn on_this_host(source: &str) -> bool {
    !source.contains("://") && Path::new(source).is_absolute()
}

/// The text of a workspace error, without its kind.
fn error_text(error: &WorkspaceError) -> String {
    match error {
        WorkspaceError::Unavailable(text) => text.clone(),
        WorkspaceError::Refused { code, message } => format!("{code}: {message}"),
    }
}

/// Take `agent`'s branch, gone from `mirror`, back from what this host
/// published to `source` (objective 205): the source's `spawn/<agent>`,
/// listed with `ls-remote`, fetched into a private ref
/// (`refs/spawn-restore/<agent>`, removed after) and made the branch only
/// while the branch is still absent (`update-ref` with the empty old value),
/// so an existing branch is never moved. `Some`: the head taken back.
/// `None`: the source was read and holds nothing published, or the branch
/// is there now (made meanwhile, or a ref that names no commit: the store's
/// own rule refuses it). A source that cannot be read (`ls-remote` fails,
/// the fetch fails, the ref is missing after it) is an error: publishing a
/// branch that does not descend from what was pushed is worse than a
/// delayed checkpoint (R5).
pub(crate) fn restore_published(
    mirror: &Path,
    source: &str,
    agent: &str,
) -> Result<Option<String>, WorkspaceError> {
    let source = MissionSource::parse(source).map_err(unavailable)?;
    let source = source.as_str();
    let remote = pushed_ref(agent);
    let path = mirror.to_string_lossy().to_string();
    // Taken back into only while it is a mirror of its own, held so no
    // publication swaps it meanwhile ([`MirrorHold::safe`]).
    let Some(_hold) = MirrorHold::safe(mirror) else {
        return Err(unavailable(format!(
            "the mirror {} is not a mirror of its own: not taken back into",
            mirror.display()
        )));
    };
    // A fixed first line for each step, git's own lines after it: git's
    // processes write their errors in no set order, and a failing commit is
    // logged by its first line (`spawn_core::bridge::failure_key`).
    let step = |what: String| {
        move |error: WorkspaceError| unavailable(format!("{what} failed:\n{}", error_text(&error)))
    };
    let listed = git(&[
        "--git-dir",
        &path,
        "ls-remote",
        "--refs",
        "--",
        source,
        &remote,
    ])
    .map_err(step(format!("listing {remote} in {source}")))?;
    if !listed
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(remote.as_str()))
    {
        return Ok(None);
    }
    let private = format!("refs/spawn-restore/{agent}");
    let branch = format!("refs/heads/{agent}");
    let restored = git(&[
        "--git-dir",
        &path,
        "fetch",
        "--quiet",
        "--no-tags",
        "--",
        source,
        &format!("{remote}:{private}"),
    ])
    .map_err(step(format!("fetching {remote} from {source}")))
    .and_then(|_| {
        ref_commit(mirror, &private).ok_or_else(|| {
            unavailable(format!(
                "{source}'s {remote} is not in {path} after the fetch"
            ))
        })
    })
    .and_then(
        |head| match git(&["--git-dir", &path, "update-ref", &branch, &head, ""]) {
            Ok(_) => Ok(Some(head)),
            Err(error) => {
                let there = git(&[
                    "--git-dir",
                    &path,
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &branch,
                ]);
                if there.is_ok() { Ok(None) } else { Err(error) }
            }
        },
    );
    if !is_protected_task_ref(&private) {
        let _ = git(&["--git-dir", &path, "update-ref", "-d", &private]);
    }
    restored
}

/// What `routed`'s store does for [`MissionWorkspaces::commit`], with no
/// database: the commit, asked under the branch's lock to take a gone
/// branch back from what this host published (R6: whether the branch is
/// there is read under the lock, never before it). For a mission's mirror
/// whose source is a path on this host, the take-back first checks the
/// source is a directory, then [`restore_published`]; an error of either is
/// the commit's ("take <agent> back from what was published: ..."), the
/// branch is not made, the checkpoint stays due, and the source reads as
/// away ([`source_readable`]). The store's result is then read as a
/// take-back's ([`taken_back`]).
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
        take_back_failed(source, restored.is_err());
        let head = restored.map_err(|error| {
            unavailable(format!(
                "take {agent} back from what was published: {}",
                error_text(&error)
            ))
        })?;
        if head.is_some() {
            let d6 = routed.store.d6_workspace();
            spawn_host::GitBorderAdapter::new()
                .import_bare_repo(
                    d6.store(),
                    d6.ledger().as_ref(),
                    d6.project_name(),
                    repo,
                    "take-back",
                )
                .map_err(|error| {
                    unavailable(format!("import restored {agent} into D6: {error}"))
                })?;
        }
        *taken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = head;
        Ok(())
    };
    #[cfg(test)]
    tests::before_store_commit(agent);
    let commit = routed
        .store
        .commit_or_take_back(workspace, message, &take_back)?;
    let taken = taken
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    taken_back(commit, taken)
}

/// The store's commit after a take-back that made the branch at `taken`
/// (R3): a new commit is [`Commit::Recreated`] on the published head;
/// nothing new is `Recreated` at the published head itself (commit and
/// parent the same). No take-back: the store's result as it is.
fn taken_back(commit: Commit, taken: Option<String>) -> Result<Commit, WorkspaceError> {
    let Some(head) = taken else {
        return Ok(commit);
    };
    let head = CommitId::new(head).map_err(|error| unavailable(error.to_string()))?;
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

/// The source's `spawn/<agent>` (what this host's pusher published), fetched
/// into the mirror as `tracking` for the integrator, or `None` when the
/// source has none (a `tracking` left from an earlier fetch is then
/// removed). An unreachable source is an error.
pub(crate) fn fetch_pushed_into(
    mirror: &Path,
    source: &str,
    agent: &str,
    tracking: &str,
) -> Result<Option<String>, WorkspaceError> {
    fetch_pushed_into_with(mirror, source, agent, tracking, None)
}

/// [`fetch_pushed_into`] with the source `ls-remote` and fetch bounded by
/// `timeout` (the controller dispatch path), so a hung source cannot freeze
/// the dispatch pass.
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
    let path = mirror.to_string_lossy().to_string();
    // Fetched into only while it is a mirror of its own, held so no
    // publication swaps it meanwhile ([`MirrorHold::safe`]).
    let Some(_hold) = MirrorHold::safe(mirror) else {
        return Err(unavailable(format!(
            "the mirror {} is not a mirror of its own: not fetched into",
            mirror.display()
        )));
    };
    let listed = source_git(
        &[
            "--git-dir",
            &path,
            "ls-remote",
            "--refs",
            "--",
            source,
            &remote,
        ],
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
            let _ = git(&["--git-dir", &path, "update-ref", "-d", tracking]);
        }
        return Ok(None);
    }
    source_git(
        &[
            "--git-dir",
            &path,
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

/// Whether `ref_name` is a protected per-task durable ref (`refs/spawn/tasks/<id>/*`).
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
            // Mirror-less routes are the default store built over
            // `SPAWN_GIT_REPO` (and a source-less mission's scratch store).
            // The default repository is the D6 project itself and has no
            // mirror import of its own: hydrate it once, when this project
            // has no D6 main, so the branch forks the repository's real base
            // tree rather than the empty seed (j05 bb030).
            if !Self::d6_has_main(&routed) {
                Self::bootstrap_named_project_repo(&routed.store)?;
            }
            return routed.store.ensure_branch(branch, from);
        };
        // A branch the mirror already has is an existing D6 branch too:
        // nothing about it changes here, and its checkpoint pushes are the
        // ones that matter (a lost push is re-published just below, and
        // re-queued at a restart: `republish`). Only a branch born now needs
        // the source's history imported, so the all-ref import no longer
        // runs on every mount and start of every existing worker.
        // Read only while the mirror is one of its own, held so no
        // publication swaps it meanwhile ([`MirrorHold::safe`]): a link, or
        // a broken mirror, is no word on the branch, and the fork below
        // clones it over ([`mission_mirror`]). The hold ends before that.
        let existing =
            MirrorHold::safe(&repo).is_some_and(|_hold| has_branch(&repo, branch.as_str()));
        // D6 knows a source's history only once it is imported: the mirror
        // is the border, and a new branch starts from the main the source
        // has now, even when D6's gate-owned `main` is behind it. The
        // mirror is cloned/refreshed only here, for a branch born now; an
        // unreachable source never fails a fork D6 can serve, and the
        // failure is said because the source's newest commits were not
        // available to it.
        let source_main = if existing {
            None
        } else {
            // A source that answered without `refs/heads/main` is refused by
            // name, at the clone and at the refresh alike, whatever D6 holds
            // (P2-4): neither the mirror's last main nor D6's is the
            // source's, and a fork from either would hide that the source
            // lost its branch. Any other failure keeps D5's "retry later":
            // an unreachable source never fails a fork D6 can serve.
            match mission_mirror(&self.root, &source) {
                Ok(repo) => {
                    match refresh(&repo, &source) {
                        Ok(()) => {}
                        Err(unread @ MainUnread::NoMain(_)) => return Err(unread.into()),
                        Err(unread) => eprintln!("sources: {unread}"),
                    }
                    // A history this root cannot import (a published
                    // checkpoint whose CAS envelope the root lacks) fails
                    // the fork here, by name: D6 must never answer a branch
                    // whose mount would then fail (P1-2).
                    Self::import_source(&routed, &repo, &source)?
                }
                Err(MainUnread::Failed(error)) if Self::d6_has_main(&routed) => {
                    eprintln!("sources: {error}; starting from D6's main");
                    None
                }
                Err(unread) => return Err(unread.into()),
            }
        };
        let from = from.or(source_main.as_deref());
        let made = routed.store.ensure_branch(branch, from)?;
        // A new branch publishes its fork point; an existing one is pushed
        // again (a lost push is also re-queued at a restart: `republish`).
        // Publication never fails the branch: it is durable in D6, and a
        // missing source is retried from the D6 head.
        if let Err(error) = self.publish_branch(&routed, &repo, &source, branch.as_str()) {
            eprintln!("sources: {error}");
            Self::retry_export_in_background(&self.root, &routed, &repo, &source, branch.as_str());
        }
        Ok(made)
    }

    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        self.mount_when(branch, &|| Ok(()))
    }

    /// The routed store's mount.
    fn mount_when(
        &self,
        branch: &BranchName,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        let routed = self.route(branch.as_str())?;
        let workspace = routed.store.mount_when(branch, ready)?;
        Ok(workspace)
    }

    /// Every mission's store keeps its workspaces under the one root, so
    /// the default store names any of them; nothing is routed.
    fn canonical(&self, workspace: &WorkspaceId) -> WorkspaceId {
        self.default.canonical(workspace)
    }

    /// The routed store's commit ([`commit_routed`]: a branch gone from a
    /// mission's mirror is taken back from what this host published first).
    /// A new commit is published, and so is a branch made again (objective
    /// 205): on main or with no parent, a source that still holds an older
    /// `spawn/<agent>` refuses its push as a rewrite, which the pusher
    /// reports and never forces.
    fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError> {
        let routed = self.route(workspace.sandbox())?;
        let commit = commit_routed(&routed, workspace, message)?;
        // The D6 checkpoint is durable now: the commit stands even when
        // its export to the mirror (a locked ref, a full disk) fails. The
        // failure is said and retried from the D6 head in the background;
        // every later checkpoint exports its own head anyway.
        if let Some((repo, source)) = &routed.mirror
            && let Err(error) = self.publish_branch(&routed, repo, source, workspace.sandbox())
        {
            eprintln!("sources: {error}");
            Self::retry_export_in_background(
                &self.root,
                &routed,
                repo,
                source,
                workspace.sandbox(),
            );
        }
        Ok(commit)
    }

    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        self.unmount_when(workspace, &|| Ok(()))
    }

    /// The routed store's unmount.
    fn unmount_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<(), WorkspaceError> {
        let routed = self.route(workspace.sandbox())?;
        routed.store.unmount_when(workspace, ready)?;
        if let Some((repo, source)) = &routed.mirror
            && receives_branches(source)
        {
            // The mirror is read only while it is one of its own, held so
            // no publication swaps it meanwhile ([`MirrorHold::safe`]); a
            // link or a broken mirror is never pushed from, and the export
            // retry clones it over. The hold ends with the reads: the push
            // ([`crate::push::push_ref`]) and the publication each take a
            // hold of their own.
            let worker_ref = spawn_host::workspace_rules::worker_head_ref(workspace.sandbox());
            let held = MirrorHold::safe(repo).map(|_hold| {
                let worker = ref_commit(repo, &worker_ref).is_some();
                (worker, has_branch(repo, workspace.sandbox()))
            });
            if held.is_some_and(|(worker, _)| worker) {
                match crate::push::push_ref(repo, source, &worker_ref, &worker_ref) {
                    Pushed::Done => {}
                    Pushed::Rejected(why) | Pushed::RemoteRejected(why) | Pushed::Failed(why) => {
                        eprintln!("sources: push {worker_ref}: {why}");
                    }
                }
            }
            // The unmount stands whatever the publication does: the D6
            // head is durable, and an export that cannot land (a locked
            // mirror ref, an unreachable source, a mirror to clone over)
            // is said and retried from that head rather than failing the
            // unmount.
            let published = match held.map(|(_, branch)| branch) {
                Some(true) => self.publish_branch(&routed, repo, source, workspace.sandbox()),
                Some(false) => Ok(()),
                // A mirror never cloned has nothing to publish from, as
                // before; anything else there is cloned over by the retry.
                None => {
                    if std::fs::symlink_metadata(repo).is_ok() {
                        Err(unavailable(format!(
                            "the mission mirror {} is not a mirror of its own: not read",
                            repo.display()
                        )))
                    } else {
                        Ok(())
                    }
                }
            };
            if let Err(error) = published {
                eprintln!("sources: {error}");
                Self::retry_export_in_background(
                    &self.root,
                    &routed,
                    repo,
                    source,
                    workspace.sandbox(),
                );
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

    /// Main is fetched first, then the routed store asks `ready` under the
    /// branch's lock: the slow fetch is never between the question and the
    /// merge.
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
        if let (BaseMerge::Merged { .. }, Some((repo, source))) = (&merged, &routed.mirror)
            && let Err(error) = self.publish_branch(&routed, repo, source, workspace.sandbox())
        {
            eprintln!("sources: {error}");
            Self::retry_export_in_background(
                &self.root,
                &routed,
                repo,
                source,
                workspace.sandbox(),
            );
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
        // The merge is durable in D6: publication never fails it. An
        // unreachable source or a missing mirror is said and retried from
        // the D6 head.
        if let (BaseMerge::Merged { .. }, Some((repo, source))) = (&merged, &routed.mirror)
            && let Err(error) = self.publish_branch(&routed, repo, source, branch.as_str())
        {
            eprintln!("sources: {error}");
            Self::retry_export_in_background(&self.root, &routed, repo, source, branch.as_str());
        }
        Ok(merged)
    }
}

/// Resolves the D6 project path key (and optional mission source) that backs `agent_id`.
fn resolve_task_repo(
    store: &PostgresStore,
    default_repo: Option<&Path>,
    root: &Path,
    agent_id: &str,
) -> Result<Option<(PathBuf, Option<String>)>, String> {
    match store
        .agent_source(agent_id)
        .map_err(|error| format!("mission source of {agent_id}: {error}"))?
    {
        Some(source) => {
            let repo = mirror_path(root, source.as_deref()).map_err(|error| error.to_string())?;
            Ok(Some((repo, source)))
        }
        None => Ok(default_repo.map(|repo| (repo.to_path_buf(), None))),
    }
}

fn d6_pin_worker_head<L: RefLedger + Send + Sync>(
    d6: &D6Workspace<L>,
    agent_id: &str,
    target_refs: &[&str],
) -> Result<Option<String>, String> {
    d6.pin_worker_head(agent_id, None, target_refs)
        .map(|commit| commit.map(|id| id.as_str().to_string()))
        .map_err(|error| error.to_string())
}

pub(crate) fn task_worker_head_pinned_with_settings(
    store: &PostgresStore,
    _settings: &crate::config::WorkspaceSettings,
    default_repo: Option<&Path>,
    root: &Path,
    agent_id: &str,
    task_id: i64,
    stage: &str,
) -> bool {
    let Ok(Some((repo, _))) = resolve_task_repo(store, default_repo, root, agent_id) else {
        return false;
    };
    let task_ref = spawn_host::workspace_rules::task_head_ref(task_id, stage);
    let project = repo.to_string_lossy();
    store
        .list_refs(Some(project.as_ref()))
        .is_ok_and(|refs| refs.into_iter().any(|r| r.name == task_ref))
}

/// Returns whether `refs/spawn/tasks/<task_id>/<stage>` is already pinned in the
/// store backing `agent_id`.
pub(crate) fn task_worker_head_pinned(
    store: &PostgresStore,
    default_repo: Option<&Path>,
    root: &Path,
    agent_id: &str,
    task_id: i64,
    stage: &str,
) -> bool {
    let Ok(settings) = workspace_settings_readonly(root) else {
        return false;
    };
    task_worker_head_pinned_with_settings(
        store,
        &settings,
        default_repo,
        root,
        agent_id,
        task_id,
        stage,
    )
}

pub(crate) fn persist_task_worker_commits_with_settings(
    store: &PostgresStore,
    settings: &crate::config::WorkspaceSettings,
    default_repo: Option<&Path>,
    root: &Path,
    agent_id: &str,
    task_id: i64,
    stage: &str,
) -> Result<Option<String>, String> {
    let Some((repo, _source)) = resolve_task_repo(store, default_repo, root, agent_id)? else {
        return Ok(None);
    };
    let task_ref = spawn_host::workspace_rules::task_head_ref(task_id, stage);
    let d6 = open_d6_workspace_borrowed(&repo, root, &settings.d6, settings.max_file_bytes, store)?;
    d6_pin_worker_head(&d6, agent_id, &[&task_ref])
        .map_err(|error| format!("pin {task_ref}: {error}"))
}

/// Current head commit of `agent`'s branch in the D6 backend.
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
    let cas_dir = settings.d6.effective_cas_dir(root);
    if !cas_dir.exists() {
        return None;
    }
    let mirror = mirror_path(root, Some(&source)).ok()?;
    let d6 =
        open_d6_workspace_borrowed(&mirror, root, &settings.d6, settings.max_file_bytes, store)
            .ok()?;
    d6.branch_head(&branch)
        .ok()
        .flatten()
        .map(|commit| commit.as_str().to_string())
}

/// Persists worker-authored commits for `task_id` (`stage`: `"head"` or
/// `"accepted"`) into the agent's workspace backend (and mission source if configured).
pub(crate) fn persist_task_worker_commits(
    store: &PostgresStore,
    default_repo: Option<&Path>,
    root: &Path,
    agent_id: &str,
    task_id: i64,
    stage: &str,
) -> Result<Option<String>, String> {
    let settings = workspace_settings_readonly(root)?;
    persist_task_worker_commits_with_settings(
        store,
        &settings,
        default_repo,
        root,
        agent_id,
        task_id,
        stage,
    )
}

impl Drop for MissionWorkspaces {
    /// A process that ends (`spawn tick`, `spawn loop` after SIGTERM) pushes
    /// what is still waiting, its one-shot stores' failed pushes included.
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
        MissionSource, Routed, commit_routed, ensure_mirror, fetch_pushed_into, mirror_name,
        mirror_path, port_is_digits, receives_branches, restore_published, source_readable,
        test_git as git,
    };
    use crate::push::{Pushed, Pusher, push_branch};
    use spawn_core::id::{BranchName, CommitId};
    use spawn_core::port::{Commit, WorkspaceError, WorkspaceStore};
    use std::ffi::OsStr;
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

    #[test]
    fn what_this_host_publishes_is_what_the_integrator_fetches() {
        let base = std::env::temp_dir().join(format!("spawn-sources-push-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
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
        let landing = "refs/spawn-integrate/agent_x";

        // Nothing published yet: the integrator finds nothing.
        assert_eq!(
            fetch_pushed_into(&mirror, &source, "agent_x", landing).expect("asked"),
            None
        );

        // Each checkpoint, once pushed, is the candidate.
        let first = checkpoint(&mirror, "agent_x", "one.txt");
        assert_eq!(push_branch(&mirror, &source, "agent_x"), Pushed::Done);
        assert_eq!(
            fetch_pushed_into(&mirror, &source, "agent_x", landing).expect("fetched"),
            Some(first)
        );
        let second = checkpoint(&mirror, "agent_x", "two.txt");
        assert_eq!(push_branch(&mirror, &source, "agent_x"), Pushed::Done);
        assert_eq!(
            fetch_pushed_into(&mirror, &source, "agent_x", landing).expect("fetched"),
            Some(second.clone())
        );
        // The branch the Bridge owns is never moved by the fetch.
        assert_eq!(
            git(&[
                "--git-dir",
                &mirror.to_string_lossy(),
                "rev-parse",
                "refs/heads/agent_x"
            ])
            .expect("branch"),
            second
        );

        // A source that is gone: the push failed (retried), the fetch an
        // error, not "nothing published".
        let gone = base.join("gone.git").to_string_lossy().to_string();
        assert!(matches!(
            push_branch(&mirror, &gone, "agent_x"),
            Pushed::Failed(_)
        ));
        assert!(fetch_pushed_into(&mirror, &gone, "agent_x", landing).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A checkpoint whose push was queued in a process that was killed
    /// (a deploy's SIGTERM, before the pusher ran) is published by the next
    /// process: the integrator would otherwise judge it `stale` forever
    /// (causality audit #4).
    #[test]
    fn a_push_lost_with_a_killed_process_is_made_after_the_restart() {
        let base =
            std::env::temp_dir().join(format!("spawn-sources-republish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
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
        let landing = "refs/spawn-integrate/agent_x";

        // The killed process committed and queued a push it never made.
        let head = checkpoint(&mirror, "agent_x", "one.txt");
        assert_eq!(
            fetch_pushed_into(&mirror, &source, "agent_x", landing).expect("asked"),
            None
        );

        // The next process: its pusher starts empty.
        let pusher = std::sync::Arc::new(Pusher::new());
        let agents = [
            ("agent_x".to_string(), Some(source.clone())),
            ("agent_none".to_string(), Some(source.clone())),
            ("agent_scratch".to_string(), None),
        ];
        assert_eq!(
            super::republish(&root, &agents, |_| std::sync::Arc::clone(&pusher)),
            1
        );
        assert_eq!(pusher.flush(), 0);
        assert_eq!(
            fetch_pushed_into(&mirror, &source, "agent_x", landing).expect("fetched"),
            Some(head)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// GitHub #16 item 6: a source that is away when the process starts (an
    /// unmounted volume) is still owed its branches. They are queued, the
    /// pusher's failed pushes wait their pause, and the push is made once
    /// the source is back, with no restart.
    #[test]
    fn a_source_away_at_the_restart_is_published_when_it_is_back() {
        let base = std::env::temp_dir().join(format!("spawn-sources-away-{}", std::process::id()));
        let (source, mirror) = published_source(&base);
        let root = base.join("host");
        let landing = "refs/spawn-integrate/agent_x";
        // A checkpoint the killed process never pushed, and the source gone.
        let head = checkpoint(&mirror, "agent_x", "two.txt");
        let away = format!("{source}.away");
        std::fs::rename(&source, &away).expect("the source goes away");
        assert!(!receives_branches(&source), "not there now");

        // The next process: every push it makes is told to the test.
        let (told, results) = std::sync::mpsc::channel();
        let told = std::sync::Mutex::new(told);
        let pusher = std::sync::Arc::new(Pusher::with(
            Box::new(move |mirror, source, branch| {
                let pushed = crate::push::push_branch(mirror, source, branch);
                let _ = told
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .send(pushed.clone());
                pushed
            }),
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(20),
        ));
        let agents = [("agent_x".to_string(), Some(source.clone()))];
        assert_eq!(
            super::republish(&root, &agents, |_| std::sync::Arc::clone(&pusher)),
            1,
            "queued though the source is away"
        );
        let limit = std::time::Duration::from_mins(1);
        assert!(
            matches!(results.recv_timeout(limit), Ok(Pushed::Failed(_))),
            "the push fails while the source is away"
        );
        assert!(pusher.waiting(&mirror, "agent_x"), "and waits its retry");

        std::fs::rename(&away, &source).expect("the source is back");
        assert!(
            pusher.settled(&mirror, "agent_x", limit),
            "retried until done"
        );
        assert_eq!(
            fetch_pushed_into(&mirror, &source, "agent_x", landing).expect("fetched"),
            Some(head)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// What is queued at a restart: a path on this host, there or not, and
    /// nothing else.
    #[test]
    fn a_restart_queues_only_a_host_path_that_is_a_directory_or_missing() {
        let base = std::env::temp_dir().join(format!("spawn-sources-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("directory");
        let file = base.join("source.bundle");
        std::fs::write(&file, "not a directory").expect("write");
        assert!(super::host_directory(&base.to_string_lossy()));
        assert!(super::host_directory(
            &base.join("unmounted.git").to_string_lossy()
        ));
        assert!(
            !super::host_directory(&file.to_string_lossy()),
            "a file never receives branches"
        );
        assert!(!super::host_directory("https://github.com/acme/widget.git"));
        assert!(!super::host_directory("git@github.com:acme/widget.git"));
        assert!(!super::host_directory(
            "ssh://git@github.com/acme/widget.git"
        ));
        assert!(!super::host_directory("file:///srv/widget.git"));
        assert!(!super::host_directory("relative/dir"));
        let _ = std::fs::remove_dir_all(&base);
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

    /// `agent_x` of `mirror` moved back to `main`, under the head the
    /// source holds, and checkpointed again: a rewritten branch.
    fn rewrite(mirror: &Path) {
        let path = mirror.to_string_lossy().to_string();
        let main = git(&["--git-dir", &path, "rev-parse", "refs/heads/main"]).expect("main");
        git(&[
            "--git-dir",
            &path,
            "update-ref",
            "refs/heads/agent_x",
            &main,
        ])
        .expect("rewrite");
        checkpoint(mirror, "agent_x", "three.txt");
    }

    /// Issue #8: a push that loses the source's ref lock to another push
    /// (git says `[remote rejected]`) is a failure, retried until it lands;
    /// only git's own refusal of a rewritten branch (`[rejected]`) is not
    /// retried. Such a push used to count as refused, and was never made.
    ///
    /// The retry is waited for until it is settled, not until it leaves the
    /// queue: a retry the background thread is making has left the queue
    /// and not landed yet, and the fetch that followed it used to find the
    /// old head (about one run in five, in any locale).
    #[test]
    fn a_push_that_loses_the_ref_lock_is_retried_and_a_rewritten_branch_is_refused() {
        let base = std::env::temp_dir().join(format!("spawn-sources-lock-{}", std::process::id()));
        let (source, mirror) = published_source(&base);
        let landing = "refs/spawn-integrate/agent_x";
        let head = checkpoint(&mirror, "agent_x", "two.txt");

        // Another push holds the ref's lock.
        let lock = Path::new(&source).join("refs/heads/spawn/agent_x.lock");
        std::fs::write(&lock, "").expect("lock");
        let pusher = Pusher::with(
            Box::new(push_branch),
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(50),
        );
        assert!(
            matches!(
                pusher.push_now(&mirror, &source, "agent_x"),
                Pushed::RemoteRejected(_)
            ),
            "a lost lock is no refusal"
        );
        // While the lock is held no retry can land: the branch is owed its
        // push, queued or being retried, however slow this host is.
        assert!(pusher.waiting(&mirror, "agent_x"), "it waits for its retry");
        std::fs::remove_file(&lock).expect("the other push ends");
        assert!(
            pusher.settled(&mirror, "agent_x", std::time::Duration::from_mins(2)),
            "the retry ends"
        );
        assert_eq!(
            fetch_pushed_into(&mirror, &source, "agent_x", landing).expect("fetched"),
            Some(head),
            "the retry landed it"
        );

        // A branch rewritten under its published head is refused, not
        // retried and not overwritten.
        rewrite(&mirror);
        assert!(matches!(
            push_branch(&mirror, &source, "agent_x"),
            Pushed::Rejected(why) if why.contains("[rejected]")
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn only_a_directory_on_this_host_receives_branches() {
        let here = std::env::temp_dir();
        assert!(
            receives_branches(&here.to_string_lossy()),
            "a directory on this host"
        );
        assert!(!receives_branches("https://github.com/acme/widget.git"));
        assert!(!receives_branches("git@github.com:acme/widget.git"));
        assert!(!receives_branches("ssh://git@github.com/acme/widget.git"));
        assert!(!receives_branches("/no/such/directory.git"));
        assert!(!receives_branches("file:///srv/widget.git"));
        assert!(!receives_branches("relative/dir"));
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

    /// The controller's git runs only file, https and ssh, even on a host
    /// whose git configuration allows `ext::`: GIT_ALLOW_PROTOCOL wins.
    #[test]
    fn the_controllers_git_runs_no_transport_command_whatever_the_host_allows() {
        let base = std::env::temp_dir().join(format!("spawn-git-protocols-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let marker = base.join("ran");
        let allowing = |mut command: std::process::Command| {
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "protocol.ext.allow")
                .env("GIT_CONFIG_VALUE_0", "always")
                .args([
                    "ls-remote",
                    &format!("ext::sh -c touch% {}", marker.display()),
                ])
                .output()
                .expect("git runs")
        };
        // A git without the controller's rule: the configuration given on
        // the command (`GIT_CONFIG_*`, as a host's would be) lets it run.
        let _ = allowing(spawn_host::test_git_command());
        assert!(marker.exists(), "the host's configuration would run it");
        std::fs::remove_file(&marker).expect("reset");
        let refused = allowing(super::controller_git());
        assert!(!refused.status.success());
        assert!(
            !marker.exists(),
            "the controller's git ran a transport command"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Every git the controller runs is built by `controller_git`, on
    /// `spawn_host::git_command`, so it runs in the C locale; every git a
    /// test runs for itself by `test_git` (`spawn_host::test_git_command`),
    /// which no setting of the host's git configuration reaches. No file of
    /// the CLI, its tests included, starts git itself, and no test runs its
    /// own git through the controller's `git`.
    #[test]
    fn every_controller_git_is_built_in_one_place() {
        fn sources(directory: &Path, found: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(directory).expect("a source directory") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    sources(&path, found);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    found.push(path);
                }
            }
        }
        /// Whether `code` names the controller's `git`: by a path (`::`
        /// then `git`, the needle is spelled apart so this file does not
        /// name it), or alone in a `use` list (`test_git as git` is the
        /// test's).
        fn names_git(code: &str) -> bool {
            let needle = concat!(":", ":git");
            let path = code.match_indices(needle).any(|(at, _)| {
                let rest = &code[at + needle.len()..];
                !rest.starts_with(|next: char| next.is_alphanumeric() || next == '_')
            });
            let listed = code.match_indices("use ").any(|(at, _)| {
                let line = code[..at].rfind('\n').map_or(0, |newline| newline + 1);
                code[line..at].trim().is_empty()
                    && code[at..]
                        .split(';')
                        .next()
                        .and_then(|statement| statement.split_once('{'))
                        .is_some_and(|(_, items)| {
                            items
                                .split([',', '{', '}'])
                                .any(|item| item.trim() == "git")
                        })
            });
            path || listed
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut files = Vec::new();
        sources(&root.join("src"), &mut files);
        sources(&root.join("tests"), &mut files);
        assert!(
            files.iter().any(|file| file.ends_with("src/sources.rs")),
            "{files:?}"
        );
        for file in &files {
            let text = std::fs::read_to_string(file).expect("read a source");
            assert!(
                !text.contains("Command::new(\"git\")"),
                "{} starts git without controller_git or test_git",
                file.display()
            );
            let tests = if file.starts_with(root.join("tests")) || file.ends_with("tests.rs") {
                text.as_str()
            } else {
                text.split_once("#[cfg(test)]\nmod ")
                    .map_or("", |(_, tests)| tests)
            };
            assert!(
                !names_git(tests),
                "{} runs a test's own git through the controller's git, not test_git",
                file.display()
            );
        }
        assert!(names_git(concat!("let git = crate::sources:", ":git;")));
        assert!(names_git("    use crate::sources::{ensure_mirror, git};"));
        assert!(!names_git(
            "    use crate::sources::{ensure_mirror, test_git as git};"
        ));
        assert!(!names_git("let git = crate::sources::test_git;"));
        let own = include_str!("sources.rs");
        let code = own.split("#[cfg(test)]\nmod ").next().unwrap_or(own);
        assert_eq!(code.matches("spawn_host::git_command(program)").count(), 1);
        let command = super::controller_git();
        let envs: Vec<_> = command.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("LC_ALL"), Some(OsStr::new("C")))));
        assert!(envs.contains(&(OsStr::new("LANGUAGE"), None)));
    }

    /// Marks a line of [`decisions_in_this_locale`]'s output.
    const DECISION: &str = "spawn-decision: ";

    /// Marks the line of [`decisions_in_this_locale`]'s output that shows
    /// git's own answer, outside Spawn.
    const PLAIN: &str = "plain-git: ";

    /// What Spawn makes of git in this process's locale, one line each, the
    /// run's scratch directory written `<base>`: a push that lost the ref
    /// lock, a push of a rewritten branch, a fetch from a source that is
    /// gone. Then, outside Spawn, what a plain git says about a missing
    /// repository. Run by
    /// [`a_translated_locale_changes_nothing_spawn_reads_from_git`] in one
    /// process per locale; alone it only prints.
    #[test]
    #[ignore = "run by a_translated_locale_changes_nothing_spawn_reads_from_git"]
    fn decisions_in_this_locale() {
        let base =
            std::env::temp_dir().join(format!("spawn-sources-locale-{}", std::process::id()));
        let shown = base.to_string_lossy().to_string();
        let say = |mark: &str, decision: String| {
            println!("{mark}{}", decision.replace(&shown, "<base>"));
        };
        let (source, mirror) = published_source(&base);
        checkpoint(&mirror, "agent_x", "two.txt");

        // Another push holds the ref's lock: the receiving side refuses it, retried.
        let lock = Path::new(&source).join("refs/heads/spawn/agent_x.lock");
        std::fs::write(&lock, "").expect("lock");
        let pushed = push_branch(&mirror, &source, "agent_x");
        assert!(
            matches!(&pushed, Pushed::RemoteRejected(why) if why.contains("[remote rejected]")),
            "{pushed:?}"
        );
        say(DECISION, format!("{pushed:?}"));
        std::fs::remove_file(&lock).expect("the other push ends");

        // A rewritten branch: refused.
        rewrite(&mirror);
        let pushed = push_branch(&mirror, &source, "agent_x");
        assert!(
            matches!(&pushed, Pushed::Rejected(why) if why.contains("[rejected]")),
            "{pushed:?}"
        );
        say(DECISION, format!("{pushed:?}"));

        // A source that is gone: an error, not "nothing published".
        let gone = base.join("gone.git").to_string_lossy().to_string();
        let fetched = fetch_pushed_into(&mirror, &gone, "agent_x", "refs/spawn-integrate/x");
        assert!(fetched.is_err(), "{fetched:?}");
        say(DECISION, format!("{fetched:?}"));

        // git's own answer in this process's locale: a test's git, given
        // back the locale `test_git_command` takes away.
        let mut own = spawn_host::test_git_command();
        for name in ["LC_ALL", "LANGUAGE"] {
            match std::env::var_os(name) {
                Some(value) => own.env(name, value),
                None => own.env_remove(name),
            };
        }
        let plain = own
            .args(["--git-dir", &gone, "rev-parse", "HEAD"])
            .output()
            .expect("git runs");
        say(
            PLAIN,
            String::from_utf8_lossy(&plain.stderr)
                .trim()
                .replace('\n', " "),
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Every git the controller runs is in the C locale
    /// ([`super::controller_git`]), so a host whose locale is translated
    /// changes nothing Spawn reads from git: the same pushes and fetch, made
    /// in a process whose whole environment is Chinese (`LC_ALL`, `LANG`,
    /// `LC_MESSAGES`, `LANGUAGE`), come to the same decisions, the texts
    /// they quote included, as in C. Before, the texts were git's Chinese.
    /// On a host without zh_CN (`locale -a`) or git's Chinese messages,
    /// nothing is translated and the comparison holds anyway.
    #[test]
    fn a_translated_locale_changes_nothing_spawn_reads_from_git() {
        let program = std::env::current_exe().expect("the test binary");
        let run = |locale: &str, language: Option<&str>| {
            let mut command = std::process::Command::new(&program);
            command
                .args([
                    "--exact",
                    "sources::tests::decisions_in_this_locale",
                    "--ignored",
                    "--nocapture",
                ])
                .env("LC_ALL", locale)
                .env("LANG", locale)
                .env("LC_MESSAGES", locale);
            match language {
                Some(language) => command.env("LANGUAGE", language),
                None => command.env_remove("LANGUAGE"),
            };
            let output = command.output().expect("run the test binary");
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{locale}: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let marked = |mark: &str| -> Vec<String> {
                stdout
                    .lines()
                    .filter_map(|line| line.strip_prefix(mark))
                    .map(str::to_string)
                    .collect()
            };
            (marked(DECISION), marked(PLAIN))
        };
        let (english, plain_english) = run("C", None);
        assert_eq!(english.len(), 3, "{english:?}");
        let (translated, plain_translated) = run("zh_CN.UTF-8", Some("zh_CN:zh"));
        if plain_translated == plain_english {
            eprintln!("this host does not translate git ({plain_translated:?}): nothing to prove");
        }
        assert_eq!(
            translated, english,
            "git's answer here: {plain_translated:?}"
        );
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

    #[test]
    fn mirror_path_is_pure_and_is_exactly_what_ensure_mirror_uses() {
        let base = std::env::temp_dir().join(format!("spawn-mirror-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let seed = base.join("seed repo");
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
        let root = base.join("root with ' quote");
        let remote = "https://git.example.org/acme/widget.git";
        let local_path = mirror_path(&root, Some(&seed_path)).expect("local path");
        let remote_path = mirror_path(&root, Some(remote)).expect("remote path");
        let scratch_path = mirror_path(&root, None).expect("scratch path");
        assert!(!root.exists(), "the pure lookup created nothing");
        assert_eq!(
            local_path,
            root.join(".sources").join(mirror_name(&seed_path))
        );
        assert_eq!(remote_path, root.join(".sources").join(mirror_name(remote)));
        assert_eq!(scratch_path, root.join(".sources/scratch.git"));

        // Existing mirrors make ensure_mirror a pure path lookup too: no
        // fetch or clone of the remote URL is needed for this equality test.
        for (source, expected) in [(seed_path.as_str(), local_path), (remote, remote_path)] {
            std::fs::create_dir_all(expected.parent().expect("mirror parent")).expect("parent");
            git(&[
                "clone",
                "-q",
                "--bare",
                &seed_path,
                &expected.to_string_lossy(),
            ])
            .expect("preexisting mirror");
            assert_eq!(
                ensure_mirror(&root, Some(source)).expect("ensure"),
                expected
            );
        }
        assert_eq!(ensure_mirror(&root, None).expect("scratch"), scratch_path);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn workspace_root_for_cas_derives_root_only_for_d6_cas_suffix() {
        use super::workspace_root_for_cas;
        use std::path::PathBuf;

        assert_eq!(
            workspace_root_for_cas(Path::new("/home/ckl/.local/share/spawn-rsi/ws/.d6/cas")),
            Some(PathBuf::from("/home/ckl/.local/share/spawn-rsi/ws"))
        );
        assert_eq!(
            workspace_root_for_cas(Path::new("/home/ckl/.local/share/spawn-rsi/ws/.d6/cas/")),
            Some(PathBuf::from("/home/ckl/.local/share/spawn-rsi/ws"))
        );
        assert_eq!(
            workspace_root_for_cas(Path::new("/var/lib/spawn/custom/cas")),
            None
        );
        assert_eq!(
            workspace_root_for_cas(Path::new("/.d6/cas")),
            Some(PathBuf::from("/"))
        );
        assert_eq!(workspace_root_for_cas(Path::new(".d6/cas")), None);
    }

    #[derive(Default)]
    struct TestDeletableLedger {
        inner: spawn_host::InMemoryRefLedger,
        dropped: std::sync::Mutex<std::collections::HashSet<String>>,
    }

    impl TestDeletableLedger {
        fn drop_ref(&self, name: &str) {
            self.dropped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(name.to_string());
        }
    }

    impl spawn_host::RefLedger for TestDeletableLedger {
        fn record_snapshot(
            &self,
            id: &spawn_cas::Digest,
            git_oid: &spawn_cas::GitOid,
            tree: &spawn_cas::Digest,
            parents: &[spawn_cas::Digest],
            project: &str,
            created_at_ms: i64,
        ) -> Result<spawn_cas::Digest, spawn_host::D6StoreError> {
            self.inner
                .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
        }

        fn get_snapshot(
            &self,
            id: &spawn_cas::Digest,
        ) -> Result<Option<spawn_host::LedgerSnapshot>, spawn_host::D6StoreError> {
            self.inner.get_snapshot(id)
        }

        fn get_snapshot_by_oid(
            &self,
            git_oid: &spawn_cas::GitOid,
        ) -> Result<Option<spawn_host::LedgerSnapshot>, spawn_host::D6StoreError> {
            self.inner.get_snapshot_by_oid(git_oid)
        }

        fn cas_ref(
            &self,
            project: &str,
            name: &str,
            kind: spawn_host::D6RefKind,
            expected: Option<&spawn_cas::Digest>,
            new_snapshot: &spawn_cas::Digest,
            reason: &str,
        ) -> Result<u64, spawn_host::D6StoreError> {
            let was_dropped = self
                .dropped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(name);
            let inner_expected = if was_dropped && expected.is_none() {
                self.inner
                    .list_refs(Some(project))?
                    .into_iter()
                    .find(|r| r.name == name)
                    .map(|r| r.snapshot)
            } else {
                expected.cloned()
            };
            self.inner.cas_ref(
                project,
                name,
                kind,
                inner_expected.as_ref(),
                new_snapshot,
                reason,
            )
        }

        fn land_main_ref(
            &self,
            project: &str,
            name: &str,
            expected_base: Option<&spawn_cas::Digest>,
            new_snapshot: &spawn_cas::Digest,
            task_id: Option<i64>,
            reason: &str,
        ) -> Result<u64, spawn_host::D6StoreError> {
            self.inner
                .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
        }

        fn list_refs(
            &self,
            project: Option<&str>,
        ) -> Result<Vec<spawn_host::LedgerRef>, spawn_host::D6StoreError> {
            let dropped = self
                .dropped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            Ok(self
                .inner
                .list_refs(project)?
                .into_iter()
                .filter(|r| !dropped.contains(&r.name))
                .collect())
        }
    }

    /// `agent_x`'s D6 store imported from `mirror`, routed as a mission's agent on
    /// `source` is.
    fn routed_x(
        mirror: &Path,
        root: &Path,
        source: &str,
    ) -> (Routed, std::sync::Arc<TestDeletableLedger>) {
        let cas = std::sync::Arc::new(
            spawn_host::CasMerkleStore::open(root.join(".d6/cas")).expect("open cas"),
        );
        let ledger = std::sync::Arc::new(TestDeletableLedger::default());
        let project = mirror.to_string_lossy().into_owned();
        spawn_host::GitBorderAdapter::new()
            .import_bare_repo(&cas, ledger.as_ref(), &project, mirror, "seed routed_x")
            .expect("import bare repo");
        let opts = spawn_host::workspace::D6StoreOptions::new(
            cas,
            ledger.clone(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        );
        let routed = Routed {
            store: std::sync::Arc::new(super::LocalWorkspaceStore::d6(project, root, opts)),
            mirror: Some((mirror.to_path_buf(), source.to_string())),
        };
        (routed, ledger)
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

    /// The agent id the store assigned to `task`.
    fn agent_of_task(store: &spawn_postgres::PostgresStore, task: i64) -> String {
        let board = store.mission_board(50).expect("board");
        board["missions"]
            .as_array()
            .expect("missions")
            .iter()
            .flat_map(|mission| mission["tasks"].as_array().expect("tasks"))
            .find(|row| row["id"] == task)
            .and_then(|row| row["agent_id"].as_str())
            .expect("the task's agent")
            .to_string()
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

    /// Objective 205 R5: a published ref the source lists but cannot send
    /// (an id it has no object for) fails the commit, which says it could
    /// not take the branch back, makes no branch, and reads the source as
    /// away until a take-back gets through, on what was published.
    #[test]
    fn a_published_ref_the_source_cannot_send_is_an_error_and_reads_as_away() {
        let base =
            std::env::temp_dir().join(format!("spawn-sources-unsent-{}", std::process::id()));
        let (source, mirror) = published_source(&base);
        let pushed = rev(&mirror, "refs/heads/agent_x").expect("the published head");
        let (routed, ledger) = routed_x(&mirror, &base.join("host"), &source);
        let d6 = routed.store.d6_workspace();
        let branch = BranchName::new("agent_x").expect("valid branch");
        let workspace = d6.mount(&branch).expect("mount");
        std::fs::write(Path::new(workspace.path()).join("two.txt"), "two").expect("write");
        assert!(source_readable(&source));

        let published = Path::new(&source).join("refs/heads/spawn/agent_x");
        delete_ref(Path::new(&source), "refs/heads/spawn/agent_x");
        std::fs::create_dir_all(published.parent().expect("a parent")).expect("refs");
        std::fs::write(&published, format!("{}\n", "1".repeat(40))).expect("a broken ref");
        delete_ref(&mirror, "refs/heads/agent_x");
        ledger.drop_ref("agent_x");
        let failed = commit_routed(&routed, &workspace, "two");
        assert!(
            matches!(&failed, Err(WorkspaceError::Unavailable(text))
                     if text.starts_with("take agent_x back from what was published: ")),
            "{failed:?}"
        );
        assert_eq!(
            d6.branch_head(&branch).expect("head check"),
            None,
            "no branch made"
        );
        assert!(!source_readable(&source), "away while the take-back fails");

        std::fs::write(&published, format!("{pushed}\n")).expect("mend the ref");
        let made = commit_routed(&routed, &workspace, "two").expect("taken back");
        let Commit::Recreated { commit, parent } = made else {
            panic!("taken back: {made:?}");
        };
        assert_eq!(parent.as_ref().map(CommitId::as_str), Some(pushed.as_str()));
        let snap = d6.resolve_snapshot(commit.as_str()).expect("resolve");
        let parent_snap = d6
            .ledger()
            .get_snapshot(snap.parents.first().expect("parent"))
            .expect("get")
            .expect("present");
        assert_eq!(parent_snap.git_oid.to_hex(), pushed);
        assert!(source_readable(&source), "there again");
        d6.unmount(&workspace).expect("unmount");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Objective 205 R5: a source is there for `source_away` only when git
    /// can read it: a bare repository is, a plain directory and a missing
    /// path are away.
    #[test]
    fn a_source_is_there_only_when_git_can_read_it() {
        let base =
            std::env::temp_dir().join(format!("spawn-sources-readable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repository = base.join("bare.git");
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).expect("plain");
        git(&["init", "-q", "--bare", &repository.to_string_lossy()]).expect("bare");
        assert!(source_readable(&repository.to_string_lossy()));
        assert!(!source_readable(&plain.to_string_lossy()));
        assert!(!source_readable(&base.join("missing").to_string_lossy()));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Objective 205 R6: a branch deleted between a pass's start and the
    /// store's lock is still taken back from what was published (the store
    /// reads whether it is there under its lock), never made again on main
    /// beside it.
    #[test]
    fn a_branch_deleted_on_the_way_to_the_store_is_still_taken_back() {
        let base =
            std::env::temp_dir().join(format!("spawn-sources-on-the-way-{}", std::process::id()));
        let (source, mirror) = published_source(&base);
        let pushed = rev(&mirror, "refs/heads/agent_x").expect("the published head");
        let (routed, ledger) = routed_x(&mirror, &base.join("host"), &source);
        let d6 = routed.store.d6_workspace();
        let branch = BranchName::new("agent_x").expect("valid branch");
        let workspace = d6.mount(&branch).expect("mount");
        std::fs::write(Path::new(workspace.path()).join("two.txt"), "two").expect("write");
        let deleted = mirror.clone();
        let ledger_for_hook = ledger.clone();
        BEFORE_STORE.with(|step| {
            *step.borrow_mut() = Some(Box::new(move |agent: &str| {
                delete_ref(&deleted, &format!("refs/heads/{agent}"));
                ledger_for_hook.drop_ref(agent);
            }));
        });
        let made = commit_routed(&routed, &workspace, "two").expect("taken back");
        let Commit::Recreated { commit, parent } = made else {
            panic!("taken back: {made:?}");
        };
        assert_eq!(parent.as_ref().map(CommitId::as_str), Some(pushed.as_str()));
        let snap = d6.resolve_snapshot(commit.as_str()).expect("resolve");
        let parent_snap = d6
            .ledger()
            .get_snapshot(snap.parents.first().expect("parent"))
            .expect("get")
            .expect("present");
        assert_eq!(parent_snap.git_oid.to_hex(), pushed);
        assert_eq!(
            d6.branch_head(&branch)
                .expect("head")
                .map(|c| c.as_str().to_string()),
            Some(commit.as_str().to_string())
        );
        d6.unmount(&workspace).expect("unmount");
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

    /// D6 (one source-branch rule): the source branch is always
    /// `refs/heads/main`, never the source's remote `HEAD`. A source whose
    /// default branch is a topic branch must still give workers `main`, on
    /// the first clone and on every refresh.
    #[test]
    fn the_source_branch_is_refs_heads_main_never_the_sources_head() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-default-head-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = backend_repo(&base);
        let repo_path = repo.to_string_lossy().to_string();
        let seed = base.join("seed");
        let seed_path = seed.to_string_lossy().to_string();
        git(&["-C", &seed_path, "checkout", "-q", "-b", "topic"]).expect("topic branch");
        std::fs::write(seed.join("TOPIC.md"), "topic\n").expect("write topic");
        git(&["-C", &seed_path, "add", "-A"]).expect("add");
        git(&["-C", &seed_path, "commit", "-qm", "topic work"]).expect("commit");
        git(&["-C", &seed_path, "push", "-q", &repo_path, "topic"]).expect("push topic");
        git(&[
            "--git-dir",
            &repo_path,
            "symbolic-ref",
            "HEAD",
            "refs/heads/topic",
        ])
        .expect("the source's default branch is topic");
        let main_before = rev(&repo, "refs/heads/main").expect("source main");
        let topic = rev(&repo, "refs/heads/topic").expect("source topic");
        assert_ne!(main_before, topic);

        let root = base.join("root");
        let mirror = ensure_mirror(&root, Some(&repo_path)).expect("clone the source");
        assert_eq!(
            rev(&mirror, "refs/heads/main").as_deref(),
            Some(main_before.as_str()),
            "the mirror's main is the source's refs/heads/main, not HEAD"
        );
        assert_eq!(
            rev(&mirror, "refs/heads/topic").as_deref(),
            Some(topic.as_str())
        );

        // The source's main moves while its HEAD stays on topic.
        git(&["-C", &seed_path, "checkout", "-q", "main"]).expect("seed main");
        std::fs::write(seed.join("AFTER.md"), "after\n").expect("write");
        git(&["-C", &seed_path, "add", "-A"]).expect("add");
        git(&["-C", &seed_path, "commit", "-qm", "main moves"]).expect("commit");
        git(&["-C", &seed_path, "push", "-q", &repo_path, "main"]).expect("push main");
        let main_after = rev(&repo, "refs/heads/main").expect("new source main");
        assert_ne!(main_after, main_before);
        super::refresh(&mirror, &repo_path).expect("refresh follows main");
        assert_eq!(
            rev(&mirror, "refs/heads/main").as_deref(),
            Some(main_after.as_str()),
            "refresh fetches +refs/heads/main:refs/heads/main, never +HEAD"
        );
        assert_eq!(
            rev(&mirror, "refs/heads/topic").as_deref(),
            Some(topic.as_str()),
            "a refresh leaves the topic branch alone"
        );
        let _ = std::fs::remove_dir_all(&base);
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

    /// P2-4: `ls-remote` matches a pattern against every ref's tail, so a
    /// source whose main was archived as `refs/heads/archive/refs/heads/main`
    /// still lists a line for `refs/heads/main`. Main is that ref exactly:
    /// the source has none, and the refresh says so, by name.
    #[test]
    fn a_main_archived_under_another_name_is_no_main() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-archived-main-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = backend_repo(&base);
        let source = repo.to_string_lossy().to_string();
        let mirror = ensure_mirror(&base.join("root"), Some(&source)).expect("clone the source");
        git(&[
            "--git-dir",
            &source,
            "branch",
            "-m",
            "main",
            "archive/refs/heads/main",
        ])
        .expect("archive main");
        let listed =
            git(&["ls-remote", "--heads", "--", &source, "refs/heads/main"]).expect("ls-remote");
        assert!(
            listed.contains("refs/heads/archive/refs/heads/main"),
            "the pattern matches the archived ref's tail: {listed}"
        );
        let error = super::refresh(&mirror, &source).expect_err("no main, by name");
        assert!(
            matches!(&error, super::MainUnread::NoMain(named) if *named == source),
            "{error}"
        );
        assert!(
            error.to_string().contains("has no refs/heads/main"),
            "{error}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// P2-4: a source that lost its main is refused by name when its mirror
    /// must be cloned again, though D6 still has a main: the clone's
    /// confirmed "no main" is never taken for an outage D6's main may stand
    /// in for, and no branch is published.
    #[test]
    fn a_recloned_mirror_without_main_refuses_the_fork_though_d6_has_main() {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("recloned_no_main");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect and migrate"),
        );
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-reclone-no-main-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let source = backend_repo(&base).to_string_lossy().to_string();
        let mission = store
            .mission_add(
                "a mission whose source loses its main",
                &serde_json::json!([source.clone()]),
                "human",
            )
            .expect("mission_add");
        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve d6");
        let workspaces = settings.one_shot(&base.join("no-mission.git"), &root, store.clone());
        let branch_of = |worker: &str| {
            let task = store
                .task_assign(mission, "ephemeral", worker, "work", "default")
                .expect("task_assign");
            BranchName::new(agent_of_task(&store, task).as_str()).expect("branch")
        };
        let first = branch_of("first_agent");
        workspaces
            .ensure_branch(&first, None)
            .expect("the first fork imports main into D6");
        let routed = workspaces.route(first.as_str()).expect("routed");
        let d6 = routed.store.d6_workspace();
        assert!(d6.main_snapshot().expect("main").is_some(), "D6 has a main");

        // The mirror is gone (a clean-up), and the source loses its main.
        std::fs::remove_dir_all(mirror_path(&root, Some(source.as_str())).expect("mirror path"))
            .expect("remove the mirror");
        git(&[
            "--git-dir",
            &source,
            "branch",
            "-m",
            "main",
            "archive/refs/heads/main",
        ])
        .expect("archive main");
        let second = branch_of("second_agent");
        let message = workspaces
            .ensure_branch(&second, None)
            .expect_err("refused by name, not served from D6's main")
            .to_string();
        assert!(message.contains(&source), "{message}");
        assert!(message.contains("has no refs/heads/main"), "{message}");
        assert!(
            d6.branch_snapshot(second.as_str()).expect("read").is_none(),
            "no branch was published"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// D4: a locked worker ref in the mirror fails the export only. The D6
    /// commit stands, and opening the same agent again (an import from the
    /// mirror, which is behind) never rewinds the D6 branch to it.
    #[test]
    #[allow(clippy::too_many_lines)] // the commit, the lock, the second open
    fn a_locked_mirror_ref_never_rewinds_the_d6_branch() {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("locked_mirror_ref");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect and migrate"),
        );
        let base =
            crate::sources::test_scratch::ScratchBase::wrap(std::env::temp_dir().join(format!(
                "spawn-sources-locked-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            )));
        let _ = std::fs::remove_dir_all(&base);
        let repo = backend_repo(&base);
        let source = repo.to_string_lossy().to_string();
        let mission = store
            .mission_add(
                "a mission whose mirror ref stays locked",
                &serde_json::json!([source.clone()]),
                "human",
            )
            .expect("mission_add");
        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve d6");
        let workspaces = settings.one_shot(&base.join("no-mission.git"), &root, store.clone());
        let mirror = mirror_path(&root, Some(source.as_str())).expect("mirror path");
        let task = store
            .task_assign(mission, "ephemeral", "lock_agent", "work", "default")
            .expect("task_assign");
        let agent = store
            .mission_by_id(mission)
            .expect("mission detail")
            .expect("mission exists")["tasks"]
            .as_array()
            .expect("tasks array")
            .iter()
            .find(|row| row["id"].as_i64() == Some(task))
            .and_then(|row| row["agent_id"].as_str())
            .expect("the task's agent")
            .to_string();
        let branch = BranchName::new(agent.as_str()).expect("branch");
        workspaces
            .ensure_branch(&branch, None)
            .expect("branch from main");
        let routed = workspaces.route(&agent).expect("routed");
        let d6 = routed.store.d6_workspace();
        let workspace = workspaces.mount(&branch).expect("mount");
        let view = std::path::PathBuf::from(workspace.path());
        std::fs::write(view.join("one.txt"), "one\n").expect("write");
        assert!(matches!(
            workspaces.commit(&workspace, "one").expect("commit"),
            Commit::Created(_)
        ));
        let first = d6
            .branch_head(&branch)
            .expect("head")
            .map(|commit| commit.as_str().to_string())
            .expect("first commit");
        assert_eq!(
            rev(&mirror, &format!("refs/heads/{agent}")).as_deref(),
            Some(first.as_str()),
            "the first checkpoint reached the mirror"
        );

        // The mirror's worker ref is locked: the export cannot land there.
        let lock = mirror.join("refs/heads").join(format!("{agent}.lock"));
        std::fs::write(&lock, "").expect("lock the mirror's worker ref");
        std::fs::write(view.join("two.txt"), "two\n").expect("write");
        let made = workspaces
            .commit(&workspace, "two")
            .expect("the durable commit stands though the export failed");
        assert!(matches!(made, Commit::Created(_)), "{made:?}");
        let second = d6
            .branch_head(&branch)
            .expect("head")
            .map(|commit| commit.as_str().to_string())
            .expect("second commit");
        assert_ne!(second, first);
        assert_eq!(
            rev(&mirror, &format!("refs/heads/{agent}")).as_deref(),
            Some(first.as_str()),
            "the mirror could not take the second checkpoint"
        );

        // A second worker opens the same agent: importing the mirror (which
        // still holds the first commit) must not move D6's branch back.
        spawn_host::GitBorderAdapter::new()
            .import_bare_repo(
                d6.store(),
                d6.ledger().as_ref(),
                d6.project_name(),
                &mirror,
                "second worker opens",
            )
            .expect("import the mirror");
        assert_eq!(
            d6.branch_head(&branch)
                .expect("head")
                .map(|commit| commit.as_str().to_string())
                .as_deref(),
            Some(second.as_str()),
            "the D6 worker ref is the truth, not the mirror copy"
        );
        workspaces.unmount(&workspace).expect("unmount");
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

    /// The commit of a mission's agent runs through the routed store's
    /// commit-or-take-back: a branch gone from the ledger is recreated under its lock.
    #[test]
    fn a_gone_branch_is_made_again_by_every_engine_through_the_routed_commit() {
        let base = std::env::temp_dir().join(format!("spawn-sources-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = backend_repo(&base);
        let root = base.join("d6");
        let cas = std::sync::Arc::new(
            spawn_host::CasMerkleStore::open(root.join(".d6/cas")).expect("cas"),
        );
        let ledger = std::sync::Arc::new(TestDeletableLedger::default());
        spawn_host::GitBorderAdapter::new()
            .import_bare_repo(
                &cas,
                ledger.as_ref(),
                &repo.to_string_lossy(),
                &repo,
                "seed gone",
            )
            .expect("import main");
        let opts = spawn_host::workspace::D6StoreOptions::new(
            cas,
            ledger.clone(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        );
        let routed = Routed {
            store: std::sync::Arc::new(super::LocalWorkspaceStore::d6(
                repo.to_string_lossy().into_owned(),
                &root,
                opts,
            )),
            // A source elsewhere: nothing to take back from this host.
            mirror: Some((repo.clone(), "https://example.invalid/r.git".to_string())),
        };
        let branch = BranchName::new("agent_gone").expect("branch");
        routed.store.ensure_branch(&branch, None).expect("branch");
        let workspace = routed.store.mount(&branch).expect("mount");
        let view = std::path::PathBuf::from(workspace.path());
        std::fs::write(view.join("new.txt"), "new\n").expect("write");
        ledger.drop_ref("agent_gone");
        let commit = commit_routed(&routed, &workspace, "work").expect("commit");
        assert!(matches!(commit, Commit::Recreated { .. }), "{commit:?}");
        routed.store.unmount(&workspace).expect("unmount");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #355 (a): a mission whose source is a Git repository starts a
    /// worker from the source's `main` as the mirror holds it then, also for
    /// a second worker after the source moved on, while D6's gate-owned
    /// `main` stays where the first import put it. (b): every checkpoint is
    /// exported to the mirror and published to the source as `spawn/<agent>`.
    #[test]
    #[allow(clippy::too_many_lines)] // one mission's whole border, step by step
    fn a_git_sourced_mission_forks_the_sources_main_and_publishes_checkpoints() {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("git_source_border");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect and migrate"),
        );
        let base =
            std::env::temp_dir().join(format!("spawn-sources-git-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = backend_repo(&base);
        let source = repo.to_string_lossy().to_string();
        let origin = rev(&repo, "refs/heads/main").expect("the source's main");
        let mission = store
            .mission_add(
                "a mission with a git source",
                &serde_json::json!([source.clone()]),
                "human",
            )
            .expect("mission_add");
        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve d6");
        let workspaces = settings.one_shot(&base.join("no-mission.git"), &root, store.clone());
        let mirror = mirror_path(&root, Some(source.as_str())).expect("mirror path");

        let first = store
            .task_assign(
                mission,
                "ephemeral",
                "git_source",
                "start from the source main",
                "default",
            )
            .expect("task_assign");
        let agent = format!("agent_worker_git_source_{first}");
        let branch = BranchName::new(agent.as_str()).expect("branch");
        workspaces
            .ensure_branch(&branch, None)
            .expect("a git source's branch");
        let routed = workspaces.route(&agent).expect("routed");
        let d6 = routed.store.d6_workspace();
        assert_eq!(
            d6.branch_head(&branch)
                .expect("head")
                .map(|commit| commit.as_str().to_string()),
            Some(origin.clone()),
            "the worker forks the source's main commit"
        );
        assert_eq!(
            d6.main_snapshot()
                .expect("main")
                .expect("main seeded")
                .git_oid
                .to_hex(),
            origin,
            "D6 main is the source's main"
        );
        let workspace = workspaces.mount(&branch).expect("mount");
        let view = std::path::PathBuf::from(workspace.path());
        assert_eq!(
            std::fs::read_to_string(view.join("README.md")).expect("the source's tree"),
            "base\n",
            "the worker starts from the source's main, not an empty one"
        );
        std::fs::write(view.join("two.txt"), "two\n").expect("write");

        let made = workspaces.commit(&workspace, "two").expect("commit");
        assert!(matches!(made, Commit::Created(_)), "{made:?}");
        let head = d6
            .branch_head(&branch)
            .expect("head")
            .map(|commit| commit.as_str().to_string())
            .expect("the branch's head");
        let mirror_path = mirror.to_string_lossy().to_string();
        assert_eq!(
            rev(&mirror, &format!("refs/heads/{agent}")),
            Some(head.clone()),
            "the checkpoint is exported to the mirror"
        );
        assert_eq!(
            git(&[
                "--git-dir",
                &mirror_path,
                "cat-file",
                "-p",
                &format!("{head}:two.txt"),
            ])
            .expect("the checkpoint's tree"),
            "two",
        );
        assert_eq!(
            workspaces.publish_agent(&agent).expect("publish"),
            Some(Pushed::Done),
        );
        assert_eq!(
            rev(&repo, &format!("refs/heads/spawn/{agent}")),
            Some(head),
            "the source has the checkpoint as spawn/<agent>"
        );
        assert_eq!(
            rev(&repo, "refs/heads/main"),
            Some(origin.clone()),
            "the checkpoint never moves the source's main"
        );
        workspaces.unmount(&workspace).expect("unmount");

        // The source moves on: a second worker starts from the new main,
        // though D6's gate-owned main is the commit imported first.
        let work = base.join("source-work");
        let work_path = work.to_string_lossy().to_string();
        git(&["clone", "-q", &source, &work_path]).expect("clone the source");
        std::fs::write(work.join("NEWER.md"), "newer\n").expect("write");
        git(&["-C", &work_path, "add", "-A"]).expect("add");
        git(&["-C", &work_path, "commit", "-qm", "source moves on"]).expect("commit");
        git(&["-C", &work_path, "push", "-q", "origin", "HEAD:main"]).expect("push");
        let newer = rev(&repo, "refs/heads/main").expect("the newer main");
        let second = store
            .task_assign(
                mission,
                "ephemeral",
                "git_source",
                "the source moved on",
                "default",
            )
            .expect("task_assign");
        let next = format!("agent_worker_git_source_{second}");
        let next_branch = BranchName::new(next.as_str()).expect("branch");
        workspaces
            .ensure_branch(&next_branch, None)
            .expect("the newer branch");
        assert_eq!(
            d6.branch_head(&next_branch)
                .expect("head")
                .map(|commit| commit.as_str().to_string()),
            Some(newer),
            "the second worker forks the source's main now"
        );
        let second_view = workspaces.mount(&next_branch).expect("mount");
        assert_eq!(
            std::fs::read_to_string(Path::new(second_view.path()).join("NEWER.md"))
                .expect("the newer main's tree"),
            "newer\n",
        );
        workspaces.unmount(&second_view).expect("unmount");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A published checkpoint this root's CAS cannot materialize fails the
    /// fork by name (P1-2): moving the old root aside and reopening the same
    /// path gives the ledger its v2 rows but the new CAS none of their
    /// objects. The import's `MissingSnapshotObject` must reach the fork,
    /// naming the mission's source, the published ref, its Git OID and the
    /// missing digest, instead of returning a branch whose mount would then
    /// fail on the absent object.
    #[test]
    #[allow(clippy::too_many_lines)] // one root's loss, step by step
    fn an_unmountable_published_checkpoint_fails_the_fork_by_name() {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("d6_unmountable_fork");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect and migrate"),
        );
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-unmountable-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = backend_repo(&base);
        let source = repo.to_string_lossy().to_string();
        let mission = store
            .mission_add(
                "a mission whose checkpoint this root loses",
                &serde_json::json!([source.clone()]),
                "human",
            )
            .expect("mission_add");
        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve d6");
        let workspaces = settings.one_shot(&base.join("no-mission.git"), &root, store.clone());
        let first = store
            .task_assign(
                mission,
                "ephemeral",
                "git_source",
                "publish a checkpoint",
                "default",
            )
            .expect("task_assign");
        let agent = agent_of_task(&store, first);
        let branch = BranchName::new(agent.as_str()).expect("branch");
        workspaces
            .ensure_branch(&branch, None)
            .expect("the first branch");
        let workspace = workspaces.mount(&branch).expect("mount");
        std::fs::write(
            Path::new(workspace.path()).join("checkpoint.txt"),
            "checkpoint\n",
        )
        .expect("write");
        let Commit::Created(head) = workspaces.commit(&workspace, "checkpoint").expect("commit")
        else {
            panic!("a checkpoint is a new commit");
        };
        workspaces.unmount(&workspace).expect("unmount");
        let published = format!("refs/heads/spawn/{agent}");
        assert_eq!(
            workspaces.publish_agent(&agent).expect("publish"),
            Some(Pushed::Done),
            "the checkpoint is on the source"
        );
        assert_eq!(rev(&repo, &published).as_deref(), Some(head.as_str()));
        let routed = workspaces.route(&agent).expect("routed");
        let digest = routed
            .store
            .d6_workspace()
            .branch_snapshot(branch.as_str())
            .expect("branch snapshot")
            .expect("the checkpoint's snapshot")
            .id
            .to_string();
        drop(workspaces);

        // The old root goes aside; the same path opens with a fresh CAS over
        // the same ledger: the rows are there, the objects are not.
        let old = base.join("d6-root-old");
        std::fs::rename(&root, &old).expect("the old root goes aside");
        let reopened = settings.one_shot(&base.join("no-mission.git"), &root, store.clone());
        let second = store
            .task_assign(
                mission,
                "ephemeral",
                "git_source",
                "fork after the loss",
                "default",
            )
            .expect("task_assign");
        let next = agent_of_task(&store, second);
        let next_branch = BranchName::new(next.as_str()).expect("branch");
        let error = reopened
            .ensure_branch(&next_branch, None)
            .expect_err("a checkpoint this root cannot mount fails the fork");
        let said = error.to_string();
        assert!(said.contains(&source), "names the mission's source: {said}");
        assert!(said.contains(&published), "names the published ref: {said}");
        assert!(
            said.contains(head.as_str()),
            "names the checkpoint's Git OID: {said}"
        );
        assert!(said.contains(&digest), "names the missing digest: {said}");
        let routed = reopened.route(&next).expect("routed");
        assert!(
            routed
                .store
                .d6_workspace()
                .branch_snapshot(next_branch.as_str())
                .expect("branch snapshot")
                .is_none(),
            "no branch was made for a history this root cannot mount"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// P1-2 (the scratch project): a session without a source works in
    /// `<root>/.sources/scratch.git`, which has no mission source to rebuild
    /// from. Moving the old root aside and reopening the same path must fail
    /// the branch by name, naming that project, the ref, the Git OID and the
    /// missing digest — never `Ok(Existing)`: its mount could only ENOENT.
    #[test]
    #[allow(clippy::too_many_lines)] // one root's loss, step by step
    fn a_scratch_projects_unmountable_checkpoint_fails_by_name() {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("d6_scratch_unmountable");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect and migrate"),
        );
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-scratch-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let mission = store
            .mission_add(
                "a mission without a source",
                &serde_json::json!([]),
                "human",
            )
            .expect("mission_add");
        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve d6");
        let scratch = super::mirror_path(&root, None).expect("scratch path");
        let scratch_name = scratch.to_string_lossy().to_string();
        let workspaces = settings.one_shot(&scratch, &root, store.clone());
        let first = store
            .task_assign(
                mission,
                "ephemeral",
                "d6_scratch",
                "publish a checkpoint",
                "default",
            )
            .expect("task_assign");
        let agent = agent_of_task(&store, first);
        let branch = BranchName::new(agent.as_str()).expect("branch");
        workspaces
            .ensure_branch(&branch, None)
            .expect("the first branch");
        let workspace = workspaces.mount(&branch).expect("mount");
        std::fs::write(
            Path::new(workspace.path()).join("checkpoint.txt"),
            "checkpoint\n",
        )
        .expect("write");
        let Commit::Created(head) = workspaces.commit(&workspace, "checkpoint").expect("commit")
        else {
            panic!("a checkpoint is a new commit");
        };
        workspaces.unmount(&workspace).expect("unmount");
        let routed = workspaces.route(&agent).expect("routed");
        assert_eq!(
            routed.store.d6_workspace().project_name(),
            scratch_name,
            "a session without a source works in the scratch project"
        );
        let digest = routed
            .store
            .d6_workspace()
            .branch_snapshot(branch.as_str())
            .expect("branch snapshot")
            .expect("the checkpoint's snapshot")
            .id
            .to_string();
        drop(workspaces);

        // The old root goes aside; the same path opens with a fresh CAS over
        // the same ledger: the scratch project's rows are there, the objects
        // are not.
        let old = base.join("d6-root-old");
        std::fs::rename(&root, &old).expect("the old root goes aside");
        let reopened = settings.one_shot(&scratch, &root, store.clone());
        let error = reopened
            .ensure_branch(&branch, None)
            .expect_err("a scratch checkpoint this root cannot mount fails by name");
        let said = error.to_string();
        assert!(
            said.contains(&scratch_name),
            "names the scratch project: {said}"
        );
        assert!(
            said.contains(&format!("refs/heads/{agent}")),
            "names the branch's ref: {said}"
        );
        assert!(
            said.contains(head.as_str()),
            "names the checkpoint's Git OID: {said}"
        );
        assert!(said.contains(&digest), "names the missing digest: {said}");
        let routed = reopened.route(&agent).expect("routed");
        assert!(
            routed
                .store
                .d6_workspace()
                .branch_snapshot(branch.as_str())
                .expect("branch snapshot")
                .is_some(),
            "the ledger kept the branch; only its object is gone"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A source that is reachable and lost `refs/heads/main` after the mirror
    /// was warmed refuses the next fork by name (P2-4): the mirror's main is
    /// then only the last copy, never the source's. A source that is absent
    /// is not this (D5): the fork starts from the cached main and retries the
    /// source later.
    #[test]
    #[allow(clippy::too_many_lines)] // both sides of the refusal, step by step
    fn a_reachable_source_that_lost_main_refuses_the_next_fork() {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("d6_lost_main");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect and migrate"),
        );
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-lost-main-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = backend_repo(&base);
        let source = repo.to_string_lossy().to_string();
        let origin = rev(&repo, "refs/heads/main").expect("the source's main");
        let mission = store
            .mission_add(
                "a mission whose source loses main",
                &serde_json::json!([source.clone()]),
                "human",
            )
            .expect("mission_add");
        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve d6");
        let workspaces = settings.one_shot(&base.join("no-mission.git"), &root, store.clone());
        let first = store
            .task_assign(
                mission,
                "ephemeral",
                "git_source",
                "warm the mirror",
                "default",
            )
            .expect("task_assign");
        let first_agent = agent_of_task(&store, first);
        workspaces
            .ensure_branch(
                &BranchName::new(first_agent.as_str()).expect("branch"),
                None,
            )
            .expect("the first fork warms the mirror");
        // The source loses main: the next fork is refused by name, not
        // started from the mirror's last copy.
        git(&["--git-dir", &source, "update-ref", "-d", "refs/heads/main"])
            .expect("the source loses main");
        let second = store
            .task_assign(
                mission,
                "ephemeral",
                "git_source",
                "fork from a source without main",
                "default",
            )
            .expect("task_assign");
        let second_agent = agent_of_task(&store, second);
        let second_branch = BranchName::new(second_agent.as_str()).expect("branch");
        let error = workspaces
            .ensure_branch(&second_branch, None)
            .expect_err("a source without main refuses the fork");
        let said = error.to_string();
        assert!(said.contains(&source), "names the source: {said}");
        assert!(
            said.contains("refs/heads/main"),
            "names the lost ref: {said}"
        );
        let routed = workspaces.route(&second_agent).expect("routed");
        let d6 = routed.store.d6_workspace();
        assert!(
            d6.branch_snapshot(second_branch.as_str())
                .expect("branch snapshot")
                .is_none(),
            "no branch starts from a source that lost its main"
        );

        // The source away is not the refusal: D6 serves the cached main and
        // the source is retried later.
        let away = format!("{source}.away");
        std::fs::rename(&source, &away).expect("the source goes away");
        let third = store
            .task_assign(
                mission,
                "ephemeral",
                "git_source",
                "fork from the cached main",
                "default",
            )
            .expect("task_assign");
        let third_agent = agent_of_task(&store, third);
        let third_branch = BranchName::new(third_agent.as_str()).expect("branch");
        workspaces
            .ensure_branch(&third_branch, None)
            .expect("a fork from the cached main");
        assert_eq!(
            d6.branch_head(&third_branch)
                .expect("head")
                .map(|commit| commit.as_str().to_string()),
            Some(origin),
            "the fork starts from the mirror's last main"
        );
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

    /// A missing mirror's clone, bounded (`ensure_mirror_within`, what a
    /// collection and a reconciliation use), ends within its bound against
    /// a source that does not answer (here one whose
    /// `objects/info/alternates` is a FIFO no one writes: a local clone
    /// blocks reading it, as plain git shows), git killed with it, and
    /// leaves neither a partial mirror nor an emptied `.sources`; once the
    /// source answers, the same clone makes the mirror.
    #[test]
    fn a_bounded_mirror_clone_of_a_silent_source_leaves_nothing() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-silent-clone-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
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
        let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
        let source = base.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed, &source]);
        let alternates = Path::new(&source).join("objects/info/alternates");
        std::fs::create_dir_all(alternates.parent().expect("info")).expect("info");
        let made = std::process::Command::new("mkfifo")
            .arg(&alternates)
            .status()
            .expect("mkfifo");
        assert!(made.success(), "a FIFO no one writes");
        let root = base.join("root");

        let began = std::time::Instant::now();
        let cloned =
            super::ensure_mirror_within(&root, Some(&source), std::time::Duration::from_secs(1));
        let took = began.elapsed();
        assert!(
            matches!(&cloned, Err(error) if error.to_string().contains("timed out")),
            "{cloned:?}"
        );
        assert!(
            took < std::time::Duration::from_secs(10),
            "ended in its bound: {took:?}"
        );
        assert!(
            !root.join(".sources").exists(),
            "no partial mirror, no emptied .sources"
        );

        std::fs::remove_file(&alternates).expect("the source answers again");
        let mirror =
            super::ensure_mirror_within(&root, Some(&source), std::time::Duration::from_secs(30))
                .expect("cloned");
        assert_eq!(super::ref_commit(&mirror, "refs/heads/main"), Some(head));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Callers cloning the same missing mirror at once (AR-5C: a
    /// collection beside a reconciliation) each clone into a staging
    /// directory of their own and publish it by a rename: every one gets
    /// the whole mirror, with the source's main, and no staging directory
    /// is left behind.
    #[test]
    fn callers_cloning_one_missing_mirror_at_once_all_get_it_whole() {
        const CALLERS: usize = 6;
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-racing-clone-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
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
        let root = base.join("root");

        let barrier = std::sync::Barrier::new(CALLERS);
        let (barrier, at, from) = (&barrier, root.as_path(), source.as_str());
        let mirrors: Vec<_> = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..CALLERS)
                .map(|_| {
                    scope.spawn(move || {
                        barrier.wait();
                        super::ensure_mirror_within(
                            at,
                            Some(from),
                            std::time::Duration::from_secs(30),
                        )
                    })
                })
                .collect();
            callers
                .into_iter()
                .map(|caller| caller.join().expect("a caller"))
                .collect()
        });
        for mirror in mirrors {
            let mirror = mirror.expect("every caller gets the mirror");
            assert_eq!(
                super::ref_commit(&mirror, "refs/heads/main"),
                Some(head.clone())
            );
        }
        let names: Vec<String> = std::fs::read_dir(root.join(".sources"))
            .expect(".sources")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names.len(), 1, "the mirror alone: {names:?}");
        assert!(
            names.iter().all(|name| !name.contains(".clone.")),
            "{names:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A directory where the mirror goes that is no mirror (a `HEAD` and
    /// junk, no `refs/heads/main`: a crash's or an earlier version's) is
    /// never taken for one: a clone replaces it whole, through
    /// `ensure_mirror_within` and through the border a reconciliation
    /// makes sure of, and nothing is left beside the mirror.
    #[test]
    fn a_broken_mirror_without_main_is_replaced_whole() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-broken-mirror-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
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
        let root = base.join("root");
        let mirror = super::mirror_path(&root, Some(&source)).expect("the mirror's path");
        let break_mirror = || {
            let _ = std::fs::remove_dir_all(&mirror);
            std::fs::create_dir_all(&mirror).expect("a broken mirror");
            std::fs::write(mirror.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
            std::fs::write(mirror.join("junk"), "junk\n").expect("junk");
            assert!(!super::mirror_ready(&mirror));
        };
        let whole = |how: &str| {
            assert_eq!(
                super::ref_commit(&mirror, "refs/heads/main"),
                Some(head.clone()),
                "{how}"
            );
            assert!(!mirror.join("junk").exists(), "{how}: replaced whole");
            let names: Vec<String> = std::fs::read_dir(root.join(".sources"))
                .expect(".sources")
                .map(|entry| {
                    entry
                        .expect("an entry")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            assert_eq!(names.len(), 1, "{how}: the mirror alone: {names:?}");
        };
        let timeout = std::time::Duration::from_secs(30);

        break_mirror();
        let recovered =
            super::ensure_mirror_within(&root, Some(&source), timeout).expect("recovered");
        assert_eq!(recovered, mirror);
        whole("ensure_mirror_within");

        break_mirror();
        super::MissionWorkspaces::ensure_border_within(&root, &mirror, &source, timeout)
            .expect("recovered");
        whole("ensure_border_within");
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

    /// Callers finding one broken mirror at once (a `HEAD` and junk, no
    /// `refs/heads/main`) each clone, and publish under the lock: one moves
    /// the broken one aside and its clone in, the rest find the mirror
    /// whole and drop theirs. Every one gets it, and nothing (no clone, no
    /// broken one) is left beside it.
    #[test]
    fn callers_finding_one_broken_mirror_at_once_all_get_it_whole() {
        const CALLERS: usize = 6;
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-racing-broken-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let (source, head) = seeded_source(&base);
        let root = base.join("root");
        let mirror = super::mirror_path(&root, Some(&source)).expect("the mirror's path");
        std::fs::create_dir_all(&mirror).expect("a broken mirror");
        std::fs::write(mirror.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        std::fs::write(mirror.join("junk"), "junk\n").expect("junk");
        assert!(!super::mirror_ready(&mirror));

        let barrier = std::sync::Barrier::new(CALLERS);
        let (barrier, at, from) = (&barrier, root.as_path(), source.as_str());
        let mirrors: Vec<_> = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..CALLERS)
                .map(|_| {
                    scope.spawn(move || {
                        barrier.wait();
                        super::ensure_mirror_within(
                            at,
                            Some(from),
                            std::time::Duration::from_secs(30),
                        )
                    })
                })
                .collect();
            callers
                .into_iter()
                .map(|caller| caller.join().expect("a caller"))
                .collect()
        });
        for got in mirrors {
            assert_eq!(got.expect("every caller gets the mirror"), mirror);
        }
        assert_eq!(super::ref_commit(&mirror, "refs/heads/main"), Some(head));
        assert!(!mirror.join("junk").exists(), "replaced whole");
        let names = sources_names(&root);
        assert_eq!(names.len(), 1, "the mirror alone: {names:?}");
        assert!(
            names
                .iter()
                .all(|name| !name.contains(".clone.") && !name.contains(".broken.")),
            "{names:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A commit of a new file `name` on the `main` of the seed
    /// [`seeded_source`] made under `base`: its id.
    fn seed_commit(base: &Path, name: &str) -> String {
        let git = |arguments: &[&str]| super::test_git(arguments).expect("git");
        let seed = base.join("seed").to_string_lossy().to_string();
        std::fs::write(base.join("seed").join(name), format!("{name}\n")).expect("write");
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
            name,
        ]);
        git(&["-C", &seed, "rev-parse", "HEAD"])
    }

    /// A mirror whose `refs` or `objects` is a link to another
    /// repository's, inside a directory of its own with a `HEAD` file of its
    /// own, is no mirror: never ready, and a refresh is refused before git
    /// runs though the source's main moved on, so nothing (no ref, no
    /// object) is written into the repository the link leads to. The border
    /// is cloned over it, and that repository is left as it was.
    #[test]
    fn a_mirror_with_a_link_inside_is_never_used_or_fetched_through() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-link-inside-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let (source, _) = seeded_source(&base);
        let elsewhere = base.join("elsewhere.git");
        let path = elsewhere.to_string_lossy().to_string();
        super::test_git(&["clone", "-q", "--bare", &source, &path]).expect("clone");
        let before = super::ref_commit(&elsewhere, "refs/heads/main");
        assert!(before.is_some(), "a repository with a main");
        let seed = base.join("seed").to_string_lossy().to_string();
        let root = base.join("root");
        let timeout = std::time::Duration::from_secs(30);
        for inside in ["refs", "objects"] {
            let mirror =
                super::ensure_mirror_within(&root, Some(&source), timeout).expect("a mirror");
            assert!(
                super::mirror_ready(&mirror),
                "{inside}: a clone is a mirror"
            );
            let moved = seed_commit(&base, &format!("{inside}.txt"));
            super::test_git(&["-C", &seed, "push", "-q", &source, "main"]).expect("push");
            std::fs::remove_dir_all(mirror.join(inside)).expect("remove");
            std::os::unix::fs::symlink(elsewhere.join(inside), mirror.join(inside))
                .expect("a link inside");
            assert!(!super::mirror_ready(&mirror), "{inside}");

            let refused = super::refresh(&mirror, &source);
            assert!(
                matches!(&refused, Err(super::MainUnread::Failed(error))
                    if error.to_string().contains("not a mirror of its own")),
                "{inside}: {refused:?}"
            );
            let untouched = || {
                assert_eq!(super::ref_commit(&elsewhere, "refs/heads/main"), before);
                assert!(
                    super::test_git(&["--git-dir", &path, "cat-file", "-e", &moved]).is_err(),
                    "{inside}: no object fetched into it"
                );
            };
            untouched();
            super::MissionWorkspaces::ensure_border(&root, &mirror, &source).expect("cloned over");
            assert!(super::mirror_ready(&mirror), "{inside}: a mirror again");
            assert_eq!(
                super::ref_commit(&mirror, "refs/heads/main"),
                Some(moved.clone())
            );
            untouched();
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Each mirror has a lock of its own ([`super::mirror_lock_path`]):
    /// one held, even exclusively (its publication under way), never holds
    /// up another source's mirror, cloned and published meanwhile.
    #[test]
    fn a_mirror_held_never_holds_up_another_sources_mirror() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-per-mirror-lock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        for side in ["a", "b"] {
            std::fs::create_dir_all(base.join(side)).expect("base");
        }
        let (first, _) = seeded_source(&base.join("a"));
        let (second, _) = seeded_source(&base.join("b"));
        let root = base.join("root");
        std::fs::create_dir_all(&root).expect("root");
        let held = super::mirror_path(&root, Some(&first)).expect("the first mirror's path");
        let other = super::mirror_path(&root, Some(&second)).expect("the second mirror's path");
        let lock_path = super::mirror_lock_path(&root, &held);
        assert_ne!(lock_path, super::mirror_lock_path(&root, &other));
        let lock = spawn_host::open_lock_nofollow(&lock_path).expect("the first mirror's lock");
        lock.lock().expect("held");

        let (sent, received) = std::sync::mpsc::channel();
        let (at, from) = (root.clone(), second.clone());
        std::thread::spawn(move || {
            let cloned =
                super::ensure_mirror_within(&at, Some(&from), std::time::Duration::from_secs(30));
            let _ = sent.send(cloned);
        });
        let cloned = received
            .recv_timeout(std::time::Duration::from_secs(90))
            .expect("never held up by the first mirror's lock");
        assert_eq!(cloned.expect("published"), other);
        assert!(super::mirror_ready(&other));
        drop(lock);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A source on this host that borrows its objects from another
    /// repository (`objects/info/alternates`) is cloned into a mirror of
    /// its own (`--no-local`): nothing borrowed, ready, and refreshed.
    #[test]
    fn a_source_borrowing_objects_makes_a_mirror_of_its_own() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-borrowing-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let (lender, head) = seeded_source(&base);
        let source = base.join("borrowing.git").to_string_lossy().to_string();
        super::test_git(&["clone", "-q", "--bare", "--shared", &lender, &source])
            .expect("a borrowing clone");
        assert!(Path::new(&source).join("objects/info/alternates").is_file());

        let root = base.join("root");
        let mirror =
            super::ensure_mirror_within(&root, Some(&source), std::time::Duration::from_secs(30))
                .expect("cloned");
        assert!(
            std::fs::symlink_metadata(mirror.join("objects/info/alternates")).is_err(),
            "nothing borrowed"
        );
        assert!(super::mirror_ready(&mirror));
        super::refresh(&mirror, &source).expect("refreshed");
        assert_eq!(super::ref_commit(&mirror, "refs/heads/main"), Some(head));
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

    /// A branch missing here while the mirror holds an older copy of it
    /// (`refs/heads/<agent>` at C1) and the source's `spawn/<agent>` is
    /// past it (C2): taking the published work imports the mirror, which
    /// makes the branch at C1, and still brings it to C2 (never left at
    /// the older copy); the mirror follows.
    #[test]
    fn a_branch_an_import_makes_at_an_older_copy_still_takes_the_published_work() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-import-older-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let mission = mission_on_source(&base, "mw_import_older");
        let agent = mission.agent.as_str();
        let seed = base.join("seed").to_string_lossy().to_string();
        let push = |commit: &str, reference: &str| {
            super::test_git(&[
                "-C",
                &seed,
                "push",
                "-q",
                &mission.source,
                &format!("{commit}:{reference}"),
            ])
            .expect("push");
        };
        let c1 = seed_commit(&base, "c1.txt");
        push(&c1, &format!("refs/heads/{agent}"));
        let c2 = seed_commit(&base, "c2.txt");
        push(&c2, &format!("refs/heads/spawn/{agent}"));

        assert!(
            mission
                .workspaces
                .reconcile_published(agent, None, &|| Ok(()), None)
                .expect("taken"),
            "moved"
        );
        let branch = BranchName::new(agent).expect("branch");
        let head = mission
            .workspaces
            .branch_head(&branch)
            .expect("read")
            .expect("a head");
        assert_eq!(head.as_str(), c2, "the published work, not the older copy");
        let mirror = super::mirror_path(&mission.root, Some(&mission.source)).expect("mirror");
        assert_eq!(
            super::ref_commit(&mirror, &format!("refs/heads/{agent}")),
            Some(c2),
            "the mirror follows"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A link where the mirror goes, to a repository elsewhere, is never
    /// fetched through though the source's main moved on: a refresh is
    /// refused before git runs, and a merge of main (which refreshes first)
    /// leaves that repository's main as it was.
    #[test]
    fn a_linked_mirror_is_never_refreshed_through() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-linked-refresh-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let mission = mission_on_source(&base, "mw_linked_refresh");
        let elsewhere = base.join("elsewhere.git");
        let path = elsewhere.to_string_lossy().to_string();
        super::test_git(&["clone", "-q", "--bare", &mission.source, &path]).expect("clone");
        let before = super::ref_commit(&elsewhere, "refs/heads/main");
        assert!(before.is_some(), "a repository with a main");
        let seed = base.join("seed").to_string_lossy().to_string();
        let moved = seed_commit(&base, "later.txt");
        super::test_git(&["-C", &seed, "push", "-q", &mission.source, "main"]).expect("push");
        assert_eq!(
            super::ref_commit(Path::new(&mission.source), "refs/heads/main"),
            Some(moved)
        );
        let mirror = super::mirror_path(&mission.root, Some(&mission.source)).expect("mirror");
        std::fs::create_dir_all(mirror.parent().expect("the mirror's parent")).expect(".sources");
        std::os::unix::fs::symlink(&elsewhere, &mirror).expect("a linked mirror");

        let refused = super::refresh(&mirror, &mission.source);
        assert!(
            matches!(&refused, Err(super::MainUnread::Failed(error))
                if error.to_string().contains("not a mirror of its own")),
            "{refused:?}"
        );
        assert_eq!(super::ref_commit(&elsewhere, "refs/heads/main"), before);
        let branch = BranchName::new(&mission.agent).expect("branch");
        let _ = mission.workspaces.merge_main_clean(&branch);
        assert_eq!(
            super::ref_commit(&elsewhere, "refs/heads/main"),
            before,
            "nothing fetched through the link"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The pushers push from a mirror of its own alone
    /// ([`super::hold_safe_mirror`]): through a link where the mirror goes
    /// (to the very mirror), or from a mirror borrowing its objects,
    /// `push_ref`, `push_branch` and `push_recorded` push nothing, refused
    /// before git runs, and the source is left as it was. From the mirror
    /// itself, `push_recorded` pushes the head it read as the record, that
    /// very commit, and nothing once the head moved past it.
    #[test]
    fn a_recorded_head_is_pushed_as_read_and_never_from_a_linked_mirror() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-held-pushes-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let git = |arguments: &[&str]| super::test_git(arguments).expect("git");
        let (source, head) = seeded_source(&base);
        let root = base.join("root");
        let mirror = super::ensure_mirror(&root, Some(&source)).expect("the mirror");
        let path = mirror.to_string_lossy().to_string();
        let agent = "agent_held";
        let branch = format!("refs/heads/{agent}");
        let worker_ref = spawn_host::workspace_rules::worker_head_ref(agent);
        git(&["--git-dir", &path, "update-ref", &branch, &head]);
        git(&["--git-dir", &path, "update-ref", &worker_ref, &head]);
        let published = crate::push::pushed_ref(agent);
        let on_source = |reference: &str| super::ref_commit(Path::new(&source), reference);
        let refused = |what: &str| {
            let pushed = crate::push::push_ref(&mirror, &source, &worker_ref, &worker_ref);
            assert!(
                matches!(&pushed, Pushed::Failed(why) if why.contains("not a mirror of its own")),
                "{what}: {pushed:?}"
            );
            let pushed = push_branch(&mirror, &source, agent);
            assert!(matches!(&pushed, Pushed::Failed(_)), "{what}: {pushed:?}");
            assert_eq!(
                super::push_recorded(&mirror, &source, agent, &head),
                None,
                "{what}"
            );
            assert_eq!(on_source(&worker_ref), None, "{what}: nothing pushed");
            assert_eq!(on_source(&published), None, "{what}: nothing pushed");
        };

        let aside = base.join("aside.git");
        std::fs::rename(&mirror, &aside).expect("the mirror aside");
        std::os::unix::fs::symlink(&aside, &mirror).expect("a linked mirror");
        refused("a linked mirror");
        std::fs::remove_file(&mirror).expect("the link goes");
        std::fs::rename(&aside, &mirror).expect("the mirror back");

        let alternates = mirror.join("objects/info/alternates");
        std::fs::create_dir_all(mirror.join("objects/info")).expect("objects/info");
        let lender = Path::new(&source).join("objects");
        std::fs::write(&alternates, format!("{}\n", lender.display())).expect("alternates");
        refused("a mirror borrowing objects");
        std::fs::remove_file(&alternates).expect("nothing borrowed");

        assert_eq!(
            super::push_recorded(&mirror, &source, agent, &head),
            Some(Pushed::Done)
        );
        assert_eq!(
            on_source(&published),
            Some(head.clone()),
            "the recorded head"
        );
        let next = git(&[
            "--git-dir",
            &path,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit-tree",
            &format!("{head}^{{tree}}"),
            "-p",
            &head,
            "-m",
            "next",
        ]);
        git(&["--git-dir", &path, "update-ref", &branch, &next]);
        assert_eq!(
            super::push_recorded(&mirror, &source, agent, &head),
            None,
            "the head moved past the record"
        );
        assert_eq!(on_source(&published), Some(head), "left as it was");
        assert_eq!(
            super::push_recorded(&mirror, &source, agent, &next),
            Some(Pushed::Done)
        );
        assert_eq!(on_source(&published), Some(next));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A root's `.sources` that is a link, even to a directory holding a
    /// whole mirror where this root's goes, is no place of this root's: the
    /// mirror there is not laid out as its own nor ready, a hold of it, a
    /// refresh and a push through it are refused, and no mirror is cloned,
    /// made or published through it, so the directory it leads to keeps
    /// exactly what it held. A lone bare repository outside any `.sources`
    /// is held by its layout alone, and one root reached through a link
    /// names the one lock of each mirror.
    #[test]
    fn a_linked_sources_directory_is_never_read_or_written_through() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-linked-sources-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let git = |arguments: &[&str]| super::test_git(arguments).expect("git");
        let (source, head) = seeded_source(&base);
        let root = base.join("root");
        std::fs::create_dir_all(&root).expect("root");
        let mirror = super::mirror_path(&root, Some(&source)).expect("the mirror's path");
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        let theirs = outside.join(mirror.file_name().expect("the mirror's name"));
        let path = theirs.to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", "--no-local", &source, &path]);
        let worker_ref = spawn_host::workspace_rules::worker_head_ref("agent_out");
        git(&["--git-dir", &path, "update-ref", &worker_ref, &head]);
        std::fs::write(outside.join("marker"), "outside\n").expect("marker");
        assert!(super::mirror_ready(&theirs), "a whole mirror there");
        assert!(super::hold_safe_mirror(&theirs).is_ok(), "held alone");
        let names = |directory: &Path| {
            let mut listed: Vec<_> = std::fs::read_dir(directory)
                .expect("read")
                .map(|entry| entry.expect("an entry").file_name())
                .collect();
            listed.sort();
            listed
        };
        let before = names(&outside);
        std::os::unix::fs::symlink(&outside, root.join(".sources")).expect("a linked .sources");

        assert!(!super::mirror_layout_safe(&mirror));
        assert!(!super::mirror_ready(&mirror));
        assert!(super::hold_safe_mirror(&mirror).is_err());
        let refreshed = super::refresh(&mirror, &source);
        assert!(
            matches!(&refreshed, Err(super::MainUnread::Failed(error))
                if error.to_string().contains("not a mirror of its own")),
            "{refreshed:?}"
        );
        let pushed = crate::push::push_ref(&mirror, &source, &worker_ref, &worker_ref);
        assert!(matches!(&pushed, Pushed::Failed(_)), "{pushed:?}");
        assert_eq!(
            super::ref_commit(Path::new(&source), &worker_ref),
            None,
            "nothing pushed"
        );
        let timeout = std::time::Duration::from_secs(30);
        let made = super::ensure_mirror(&root, Some(&source));
        assert!(made.is_err(), "{made:?}");
        let made = super::ensure_mirror_within(&root, Some(&source), timeout);
        assert!(made.is_err(), "{made:?}");
        let made = super::mission_mirror(&root, &source);
        assert!(made.is_err(), "{made:?}");
        let made = super::ensure_mirror(&root, None);
        assert!(made.is_err(), "{made:?}");
        assert_eq!(names(&outside), before, "nothing written through the link");
        assert_eq!(
            std::fs::read_to_string(outside.join("marker")).expect("kept"),
            "outside\n"
        );
        assert_eq!(super::ref_commit(&theirs, "refs/heads/main"), Some(head));
        assert!(
            std::fs::symlink_metadata(root.join(".sources"))
                .expect(".sources")
                .file_type()
                .is_symlink(),
            "left as it was"
        );

        let alias = base.join("alias");
        std::os::unix::fs::symlink(&root, &alias).expect("a link to the root");
        let through = super::mirror_path(&alias, Some(&source)).expect("the mirror's path");
        let lock = super::mirror_lock_path(&root, &mirror);
        assert_eq!(super::mirror_lock_path(&alias, &through), lock);
        assert_eq!(super::mirror_lock_for(&through), Some(lock));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A bounded push (AR-5C's collection) from a mirror whose lock a
    /// publication holds waits for it within the push's bound, then fails
    /// as a push that can be tried again ([`Pushed::Failed`], git never
    /// run, nothing pushed), not past the bound; a bounded hold of the
    /// mirror does the same. Once the lock is free, the push lands.
    #[test]
    fn a_bounded_push_from_a_mirror_held_by_a_publication_fails_within_its_bound() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-bounded-lock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let (source, head) = seeded_source(&base);
        let root = base.join("root");
        let mirror = super::ensure_mirror(&root, Some(&source)).expect("the mirror");
        let agent = "agent_bounded";
        let published = crate::push::pushed_ref(agent);
        let lock = spawn_host::open_lock_nofollow(&super::mirror_lock_path(&root, &mirror))
            .expect("the mirror's lock");
        lock.lock().expect("held, as a publication holds it");

        let began = std::time::Instant::now();
        let pushed = crate::push::push_commit_bounded(
            &mirror,
            &source,
            &head,
            agent,
            std::time::Duration::from_secs(1),
        );
        let took = began.elapsed();
        assert!(
            matches!(&pushed, Ok(Pushed::Failed(why)) if why.contains("timed out")),
            "{pushed:?}"
        );
        assert!(
            took < std::time::Duration::from_secs(5),
            "ended within its bound: {took:?}"
        );
        assert_eq!(
            super::ref_commit(Path::new(&source), &published),
            None,
            "nothing pushed"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        assert!(super::hold_safe_mirror_within(&mirror, deadline).is_err());

        drop(lock);
        let pushed = crate::push::push_commit_bounded(
            &mirror,
            &source,
            &head,
            agent,
            std::time::Duration::from_secs(30),
        );
        assert_eq!(pushed, Ok(Pushed::Done));
        assert_eq!(
            super::ref_commit(Path::new(&source), &published),
            Some(head)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A root's `.sources`, once opened ([`super::pinned`]), is acted in
    /// through its descriptor alone: replaced by a link to a directory
    /// holding the same names, a removal through it removes in the pinned
    /// directory, and a staged mirror published through it lands there,
    /// never behind the link. A publication that opens `.sources` afresh
    /// refuses the link, and so does the scratch mirror; nothing is written
    /// behind it, and no staging directory is left in the root.
    #[test]
    fn a_sources_replaced_by_a_link_after_it_was_pinned_is_never_written_through() {
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-pinned-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let (source, head) = seeded_source(&base);
        let root = base.join("root");
        let mirror = super::mirror_path(&root, Some(&source)).expect("the mirror's path");
        let name = mirror
            .file_name()
            .expect("the mirror's name")
            .to_os_string();
        let (_, root_fd) = super::pinned::open_canonical_root_dir(&root, true).expect("the root");
        let sources = super::pinned::open_sources_dir_at(&root_fd, true).expect(".sources");
        std::fs::create_dir_all(root.join(".sources/victim/deep")).expect("an entry");
        std::fs::write(root.join(".sources/victim/deep/file"), "mine\n").expect("its file");
        let staged = super::Staged::new(&root, &mirror).expect("staged");
        super::test_git(&[
            "clone",
            "-q",
            "--bare",
            "--no-local",
            &source,
            &staged.path.to_string_lossy(),
        ])
        .expect("the clone");
        let refused = super::Staged::new(&root, &mirror).expect("staged again");
        std::fs::write(refused.path.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");

        let outside = base.join("outside");
        std::fs::create_dir_all(outside.join("victim/deep")).expect("outside");
        std::fs::write(outside.join("victim/deep/keep"), "keep\n").expect("keep");
        let pinned_at = root.join("pinned-sources");
        std::fs::rename(root.join(".sources"), &pinned_at).expect(".sources moved");
        std::os::unix::fs::symlink(&outside, root.join(".sources")).expect("a linked .sources");

        super::pinned::remove_entry_at(&sources, "victim").expect("removed");
        assert!(
            !pinned_at.join("victim").exists(),
            "removed where it was pinned"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("victim/deep/keep")).expect("kept"),
            "keep\n"
        );
        let published = super::publish_pinned(&staged, &sources, &name, || true);
        assert!(matches!(published, Ok(None)), "{published:?}");
        assert_eq!(
            super::ref_commit(&pinned_at.join(&name), "refs/heads/main"),
            Some(head),
            "published where it was pinned"
        );
        assert!(!outside.join(&name).exists(), "nothing behind the link");

        let again = super::publish_mirror(&refused, &root, &mirror, None, || true);
        assert!(again.is_err(), "{again:?}");
        let scratch = super::ensure_mirror(&root, None);
        assert!(scratch.is_err(), "{scratch:?}");
        drop((staged, refused));
        let mut behind: Vec<_> = std::fs::read_dir(&outside)
            .expect("outside")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        behind.sort();
        assert_eq!(
            behind,
            vec![std::ffi::OsString::from("victim")],
            "nothing written behind the link"
        );
        let left: Vec<_> = std::fs::read_dir(&root)
            .expect("the root")
            .map(|entry| entry.expect("an entry").file_name())
            .filter(|entry| entry.to_string_lossy().starts_with(".sources-clone-"))
            .collect();
        assert!(left.is_empty(), "no staging left: {left:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A branch here behind the work collected from a node onto the
    /// source's `spawn/<agent>` (AR-5C) takes it before local work is
    /// admitted (`reconcile_published`): not while the worker is busy, nor
    /// while its mounted workspace holds changes no checkpoint took; then
    /// the branch and the mounted workspace move to the collected head, the
    /// mirror with them, and the next local checkpoint descends from it and
    /// is pushed to the source as a fast-forward. Once level, nothing moves.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_branch_here_takes_the_work_collected_onto_its_source_branch() {
        use crate::config::{Probes, WorkspaceBackend, WorkspaceSettings};

        let schema = spawn_postgres::testing::TestSchema::new("mw_reconcile");
        let store = std::sync::Arc::new(schema.store());
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-reconcile-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let git = |arguments: &[&str]| super::test_git(arguments).expect("git");
        let commit_all = |directory: &str, message: &str| {
            git(&["-C", directory, "add", "-A"]);
            git(&[
                "-C",
                directory,
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--no-gpg-sign",
                "-qm",
                message,
            ]);
        };
        let seed = base.join("seed").to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed]);
        std::fs::write(base.join("seed/README.md"), "base\n").expect("write");
        commit_all(&seed, "base");
        let source = base.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed, &source]);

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
            .mission_add("reconcile", &serde_json::json!([source]), "human")
            .expect("mission_add");
        let task = store
            .task_assign(
                mission,
                "ephemeral",
                "agent_mw_reconcile",
                "local work",
                "default",
            )
            .expect("task_assign");
        // The worker the assignment minted (`agent_worker_..._1`), whose
        // first task binds its workspace to the mission's source.
        let facts = store
            .task_remote_facts(task)
            .expect("read")
            .expect("the task");
        let agent_id = facts["agent_id"].as_str().expect("an agent").to_string();
        let agent = agent_id.as_str();
        let factory = settings.factory(&root);
        let workspaces = super::MissionWorkspaces::new(
            &factory(&base.join("default.git")),
            &root,
            store.clone(),
            factory,
        );
        let pusher = crate::push::shared(&source);
        let branch = BranchName::new(agent).expect("branch");
        let head = || {
            workspaces
                .branch_head(&branch)
                .expect("read")
                .expect("a head")
                .as_str()
                .to_string()
        };
        let spawn_ref = format!("refs/heads/spawn/{agent}");
        let on_source = || git(&["--git-dir", &source, "rev-parse", &spawn_ref]);

        // The branch here, mounted, at a checkpoint of its own (C1), pushed.
        workspaces
            .ensure_branch(&branch, None)
            .expect("ensure_branch");
        let ws = workspaces.mount_when(&branch, &|| Ok(())).expect("mount");
        let view = Path::new(ws.path()).to_path_buf();
        std::fs::write(view.join("local.txt"), "C1\n").expect("write");
        assert!(matches!(
            workspaces.commit(&ws, "C1").expect("commit"),
            Commit::Created(_)
        ));
        let c1 = head();
        assert_eq!(pusher.flush(), 0, "C1 pushed");
        assert_eq!(on_source(), c1);

        // A node's work on it (C2), collected onto the source's branch.
        let node = base.join("node").to_string_lossy().to_string();
        git(&["clone", "-q", &source, &node]);
        git(&["-C", &node, "checkout", "-q", "-B", "work", &c1]);
        std::fs::write(Path::new(&node).join("remote.txt"), "C2\n").expect("write");
        commit_all(&node, "C2");
        let c2 = git(&["-C", &node, "rev-parse", "HEAD"]);
        git(&[
            "-C",
            &node,
            "push",
            "-q",
            "origin",
            &format!("HEAD:{spawn_ref}"),
        ]);

        let waits = workspaces.reconcile_published(
            agent,
            Some(&ws),
            &|| Err("a turn runs".to_string()),
            None,
        );
        assert!(
            matches!(&waits, Err(WorkspaceError::Refused { code, .. })
                if code == spawn_core::port::MERGE_WAITS),
            "{waits:?}"
        );
        std::fs::write(view.join("loose.txt"), "loose\n").expect("write");
        let unsaved = workspaces.reconcile_published(agent, Some(&ws), &|| Ok(()), None);
        assert!(
            matches!(&unsaved, Err(error) if error.to_string().contains("no checkpoint took")),
            "{unsaved:?}"
        );
        std::fs::remove_file(view.join("loose.txt")).expect("remove");
        assert_eq!(head(), c1, "nothing moved while refused");
        // A return recorded for the agent (B) that the source's branch,
        // made again at C2 (a descendant of C1 without B), does not hold:
        // never taken, D6 and the mounted workspace left at C1.
        let lost = "0123456789abcdef0123456789abcdef01234567";
        let unrelated = workspaces.reconcile_published(agent, Some(&ws), &|| Ok(()), Some(lost));
        assert!(
            matches!(&unrelated, Err(error) if error.to_string().contains("not taken")),
            "{unrelated:?}"
        );
        assert_eq!(head(), c1, "D6 stays at C1");
        assert!(
            !view.join("remote.txt").exists(),
            "the workspace stays at C1"
        );

        assert!(
            workspaces
                .reconcile_published(agent, Some(&ws), &|| Ok(()), None)
                .expect("reconciled"),
            "moved"
        );
        assert_eq!(head(), c2);
        assert_eq!(
            std::fs::read_to_string(view.join("remote.txt")).expect("the node's file"),
            "C2\n"
        );
        let repo = super::mirror_path(&root, Some(&source)).expect("mirror");
        assert_eq!(
            super::ref_commit(&repo, &format!("refs/heads/{agent}")),
            Some(c2.clone()),
            "the mirror follows"
        );
        assert!(
            !workspaces
                .reconcile_published(agent, Some(&ws), &|| Ok(()), None)
                .expect("level"),
            "once level, nothing moves"
        );
        assert!(
            !workspaces
                .reconcile_published(agent, Some(&ws), &|| Ok(()), Some(&c2))
                .expect("the return is held"),
            "the branch holds the agent's returned work"
        );
        // A return recorded for the agent that its source never had (one
        // published to another repository): local work waits.
        let foreign = "0123456789abcdef0123456789abcdef01234567";
        let lacks = workspaces.reconcile_published(agent, Some(&ws), &|| Ok(()), Some(foreign));
        assert!(
            matches!(&lacks, Err(error) if error.to_string().contains("lacks its work returned")),
            "{lacks:?}"
        );
        assert_eq!(head(), c2, "nothing moved while refused");

        // The next local checkpoint descends from C2 and lands as a
        // fast-forward of the source's branch.
        std::fs::write(view.join("next.txt"), "C3\n").expect("write");
        assert!(matches!(
            workspaces.commit(&ws, "C3").expect("commit"),
            Commit::Created(_)
        ));
        let c3 = head();
        assert_eq!(pusher.flush(), 0, "C3 pushed");
        assert_eq!(on_source(), c3);
        assert_eq!(
            git(&["--git-dir", &source, "rev-parse", &format!("{c3}^")]),
            c2,
            "C3 descends from the collected work"
        );
        // A pre-clean-slate orphan commit recorded as `returned` (held in the
        // mirror, sharing no common ancestor with main) is ignored by both
        // `take_published` and `reconcile_published` instead of blocking.
        git(&["-C", &node, "fetch", "-q", "origin", &spawn_ref]);
        git(&["-C", &node, "checkout", "-q", "-B", "work", "FETCH_HEAD"]);
        std::fs::write(Path::new(&node).join("remote2.txt"), "C4\n").expect("write");
        commit_all(&node, "C4");
        let c4 = git(&["-C", &node, "rev-parse", "HEAD"]);
        git(&[
            "-C",
            &node,
            "push",
            "-q",
            "origin",
            &format!("HEAD:{spawn_ref}"),
        ]);
        git(&["-C", &node, "checkout", "-q", "--orphan", "pre-clean-slate"]);
        git(&["-C", &node, "rm", "-rf", "--quiet", "."]);
        std::fs::write(Path::new(&node).join("old.txt"), "orphan\n").expect("write");
        commit_all(&node, "orphan");
        let orphan = git(&["-C", &node, "rev-parse", "HEAD"]);
        git(&[
            "-C",
            &node,
            "push",
            "-q",
            repo.to_str().expect("mirror utf-8"),
            &format!("HEAD:refs/spawn/orphan-{agent}"),
        ]);
        assert!(
            workspaces
                .reconcile_published(agent, Some(&ws), &|| Ok(()), Some(&orphan))
                .expect("orphan returned commit must be ignored"),
            "moved to C4 despite unrelated pre-clean-slate returned commit"
        );
        assert_eq!(head(), c4);
        workspaces.unmount_when(&ws, &|| Ok(())).expect("unmount");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn protected_task_ref_matches_task_namespace() {
        assert!(super::is_protected_task_ref(
            &spawn_host::workspace_rules::task_head_ref(42, "head")
        ));
        assert!(!super::is_protected_task_ref(
            &spawn_host::workspace_rules::worker_head_ref("w-active")
        ));
        assert!(!super::is_protected_task_ref("refs/heads/spawn/w-active"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn d6_persist_and_check_task_worker_commits_without_git_mirror() {
        use crate::config::{D6RuntimeConfig, Probes, WorkspaceBackend, WorkspaceSettings};

        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("d6_pin_worker");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-d6-pin-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");

        let root = base.join("d6-root");
        let settings = WorkspaceSettings::resolve(
            WorkspaceBackend::D6,
            &root,
            &Probes::host(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        )
        .expect("resolve")
        .with_d6(D6RuntimeConfig::default());
        settings.claim(&root).expect("claim d6");

        // A mission without a source: D6-native, with no Git mirror at all.
        let mission = store
            .mission_add("d6 pin mission", &serde_json::json!([]), "human")
            .expect("mission_add");
        let task_id = store
            .task_assign(mission, "ephemeral", "agent_d6_pin", "pin work", "default")
            .expect("task_assign");
        let mut pg_client = postgres::Client::connect(&url, postgres::NoTls).expect("pg");
        pg_client
            .batch_execute(&format!("set search_path to {schema}"))
            .expect("schema");
        let agent_id: String = pg_client
            .query_one(
                "select agent_id from mission_tasks where id = $1",
                &[&task_id],
            )
            .expect("task row")
            .get(0);

        let default_proj = base.join("nonexistent-default.git");
        let factory = settings.factory(&root);
        let workspaces =
            super::MissionWorkspaces::new(&factory(&default_proj), &root, store.clone(), factory);
        let branch = BranchName::new(&agent_id).expect("branch");
        workspaces
            .ensure_branch(&branch, None)
            .expect("ensure_branch");
        let ws = workspaces.mount(&branch).expect("mount");
        std::fs::write(Path::new(ws.path()).join("work.txt"), "worker work\n").expect("write");
        let Commit::Created(head_commit) = workspaces.commit(&ws, "worker commit").expect("commit")
        else {
            panic!("expected Commit::Created");
        };
        workspaces.unmount(&ws).expect("unmount");
        let head_hex = head_commit.as_str().to_string();

        assert!(
            !super::task_worker_head_pinned_with_settings(
                &store,
                &settings,
                Some(&default_proj),
                &root,
                &agent_id,
                task_id,
                "head",
            ),
            "must not be pinned before persist"
        );
        assert!(
            !root.join(".sources").exists(),
            "d6 task_worker_head_pinned must not clone bare git mirrors"
        );

        let pinned_head = super::persist_task_worker_commits_with_settings(
            &store,
            &settings,
            Some(&default_proj),
            &root,
            &agent_id,
            task_id,
            "head",
        )
        .expect("persist head")
        .expect("pinned head");
        assert_eq!(pinned_head, head_hex);
        assert!(super::task_worker_head_pinned_with_settings(
            &store,
            &settings,
            Some(&default_proj),
            &root,
            &agent_id,
            task_id,
            "head",
        ));

        let pinned_accepted = super::persist_task_worker_commits_with_settings(
            &store,
            &settings,
            Some(&default_proj),
            &root,
            &agent_id,
            task_id,
            "accepted",
        )
        .expect("persist accepted")
        .expect("pinned accepted");
        assert_eq!(pinned_accepted, head_hex);
        assert!(super::task_worker_head_pinned_with_settings(
            &store,
            &settings,
            Some(&default_proj),
            &root,
            &agent_id,
            task_id,
            "accepted",
        ));

        let repo_key = super::mirror_path(&root, None)
            .expect("mirror_path")
            .to_string_lossy()
            .into_owned();
        let refs = store.list_refs(Some(&repo_key)).expect("list_refs");
        for expected_ref in [
            spawn_host::workspace_rules::worker_head_ref(&agent_id),
            spawn_host::workspace_rules::task_head_ref(task_id, "head"),
            spawn_host::workspace_rules::task_head_ref(task_id, "accepted"),
        ] {
            assert!(
                refs.iter().any(|r| r.name == expected_ref),
                "missing D6 ledger ref {expected_ref} in {refs:?}"
            );
        }
        assert!(
            !root.join(".sources").exists(),
            "native D6 pin must never create bare git mirrors under .sources"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    fn publish_test_ref(
        cas: &spawn_host::CasMerkleStore,
        ledger: &dyn spawn_host::RefLedger,
        project: &str,
        ref_name: &str,
        kind: spawn_host::D6RefKind,
        entry: (&[u8], &[u8]),
        at_ms: i64,
    ) -> spawn_cas::Digest {
        let (file_name, content) = entry;
        let (blob, size) = cas.put_bytes_blob(content).expect("blob");
        let tree = cas
            .put_tree_cached(
                &spawn_cas::Tree::from_entries(vec![spawn_cas::TreeEntry::file(
                    file_name.to_vec(),
                    &blob,
                    size,
                )])
                .expect("tree"),
            )
            .expect("put tree");
        let body = spawn_host::format_commit_body(
            "t <t@t> 1000 +0000",
            "t <t@t> 1000 +0000",
            &format!("{project}:{ref_name}\n"),
        );
        cas.publish_snapshot(
            ledger,
            &spawn_host::PublishRequest {
                project,
                ref_name,
                kind,
                expected_ref: None,
                tree: &tree,
                parents: &[],
                commit_body: &body,
                created_at_ms: at_ms,
                reason: "test:publish",
                landing_task_id: None,
            },
        )
        .expect("publish")
        .snapshot
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn pg_ref_ledger_adapters_retire_project_refs_audit_and_preserve_snapshots_and_other_projects()
    {
        use spawn_host::{CasMerkleStore, D6RefKind, RefLedger};
        use spawn_postgres::SnapshotState;

        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("d6_retire_adapters");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let base = std::env::temp_dir().join(format!(
            "spawn-sources-retire-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let cas = CasMerkleStore::open(base.join("cas")).expect("cas");

        let pg_ledger = super::PostgresRefLedger::new(std::sync::Arc::clone(&store));
        let lazy_ledger = super::LazyPgRefLedger {
            store: std::sync::Mutex::new(Some(std::sync::Arc::clone(&store))),
            cas: None,
        };
        let borrowed_ledger = super::BorrowedPgRefLedger::new(&store);

        let mut retired_snaps = Vec::new();
        for (idx, (project, ledger_ref)) in [
            ("proj-pg", &pg_ledger as &dyn RefLedger),
            ("proj-lazy", &lazy_ledger as &dyn RefLedger),
            ("proj-borrowed", &borrowed_ledger as &dyn RefLedger),
        ]
        .into_iter()
        .enumerate()
        {
            let offset = i64::try_from(idx).expect("idx") * 10_000;
            let s_main = publish_test_ref(
                &cas,
                ledger_ref,
                project,
                "main",
                D6RefKind::Main,
                (b"README.md", format!("main:{project}\n").as_bytes()),
                1_000_000 + offset,
            );
            let s_branch = publish_test_ref(
                &cas,
                ledger_ref,
                project,
                "feat/work",
                D6RefKind::Branch,
                (b"WORK.md", format!("branch:{project}\n").as_bytes()),
                1_001_000 + offset,
            );
            retired_snaps.push(s_main);
            retired_snaps.push(s_branch);
        }

        let other_main = publish_test_ref(
            &cas,
            &pg_ledger,
            "proj-other",
            "main",
            D6RefKind::Main,
            (b"OTHER.md", b"keep-main\n"),
            2_000_000,
        );
        let other_branch = publish_test_ref(
            &cas,
            &pg_ledger,
            "proj-other",
            "topic/keep",
            D6RefKind::Branch,
            (b"TOPIC.md", b"keep-branch\n"),
            2_001_000,
        );

        assert!(pg_ledger.retire_project_refs("   ", "blank").is_err());

        let seq_before = store.latest_ref_log_seq().expect("seq before");
        assert_eq!(
            (&pg_ledger as &dyn RefLedger)
                .retire_project_refs("proj-pg", "test:pg-retire")
                .expect("retire pg"),
            2
        );
        assert_eq!(
            (&lazy_ledger as &dyn RefLedger)
                .retire_project_refs("proj-lazy", "test:lazy-retire")
                .expect("retire lazy"),
            2
        );
        assert_eq!(
            (&borrowed_ledger as &dyn RefLedger)
                .retire_project_refs("proj-borrowed", "test:borrowed-retire")
                .expect("retire borrowed"),
            2
        );

        for project in ["proj-pg", "proj-lazy", "proj-borrowed"] {
            assert!(
                store.list_refs(Some(project)).expect("list").is_empty(),
                "{project} must have zero active spawn_refs after retire"
            );
            assert_eq!(
                pg_ledger
                    .retire_project_refs(project, "repeat")
                    .expect("repeat retire"),
                0,
                "repeating retire for {project} must be a 0-row no-op"
            );
        }

        let kept_refs = store.list_refs(Some("proj-other")).expect("other refs");
        assert_eq!(kept_refs.len(), 2);
        assert!(
            kept_refs
                .iter()
                .any(|r| r.name == "main" && r.snapshot == other_main.to_string())
        );
        assert!(
            kept_refs
                .iter()
                .any(|r| r.name == "topic/keep" && r.snapshot == other_branch.to_string())
        );

        for snap in &retired_snaps {
            let row = store
                .get_snapshot(&snap.to_string())
                .expect("get_snapshot")
                .expect("retired snapshot row must stay intact");
            assert_eq!(row.state, SnapshotState::Live);
        }

        let log_rows = store
            .list_ref_log_after(i64::try_from(seq_before).expect("seq fits i64"))
            .expect("list_ref_log_after");
        assert_eq!(log_rows.len(), 6);
        for (project, reason) in [
            ("proj-pg", "test:pg-retire"),
            ("proj-lazy", "test:lazy-retire"),
            ("proj-borrowed", "test:borrowed-retire"),
        ] {
            let matches: Vec<_> = log_rows
                .iter()
                .filter(|row| row.project == project && row.reason == reason)
                .collect();
            assert_eq!(matches.len(), 2, "missing audit rows for {project}");
            for row in matches {
                assert_eq!(row.old_snapshot.as_deref(), Some(row.new_snapshot.as_str()));
            }
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `count` distinct snapshot rows, each parented by the one before so the
    /// batched write's `jsonb` -> `text[]` conversion is exercised.
    fn batch_snapshot_rows(count: usize, tag: &str) -> Vec<spawn_host::SnapshotRecord> {
        let mut rows: Vec<spawn_host::SnapshotRecord> = Vec::with_capacity(count);
        for index in 0..count {
            let id = spawn_cas::sha256_of(format!("{tag}-snapshot-{index}").as_bytes());
            let git_oid_hex: String = id.to_string().chars().skip(7).take(40).collect();
            let parents = rows
                .last()
                .map(|previous| vec![previous.id.clone()])
                .unwrap_or_default();
            rows.push(spawn_host::SnapshotRecord {
                id,
                git_oid: spawn_cas::GitOid::parse_hex(&git_oid_hex).expect("git oid"),
                tree: spawn_cas::sha256_of(format!("{tag}-tree-{index}").as_bytes()),
                parents,
                project: format!("{tag}-project"),
                created_at_ms: 1_000_000 + i64::try_from(index).expect("index"),
            });
        }
        rows
    }

    /// The batched write over PostgreSQL: 2,500 rows cross three 1,000-row
    /// chunks, the ids come back in input order, recording again returns the
    /// same ids, and conflicting content is refused with the single call's
    /// `23505`.
    #[test]
    fn pg_batched_snapshot_recording_keeps_order_is_idempotent_and_refuses_conflicts() {
        use spawn_host::RefLedger;

        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("d6_batched_records");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let ledger = super::PostgresRefLedger::new(std::sync::Arc::clone(&store));
        let rows = batch_snapshot_rows(2_500, "batch");
        let expected: Vec<spawn_cas::Digest> = rows.iter().map(|row| row.id.clone()).collect();

        let ids = ledger.record_snapshots(&rows).expect("record 2,500 rows");
        assert_eq!(ids, expected, "ids come back in input order");

        let again = ledger.record_snapshots(&rows).expect("re-record");
        assert_eq!(again, expected, "re-recording returns the same ids");

        let recorded = ledger
            .recorded_snapshots(&rows.iter().map(|row| row.git_oid).collect::<Vec<_>>())
            .expect("read back");
        assert_eq!(recorded.len(), rows.len(), "every row is recorded");
        for row in &rows {
            assert_eq!(
                recorded[&row.git_oid].parents, row.parents,
                "the parents survive the jsonb round trip"
            );
        }

        let conflict = spawn_host::SnapshotRecord {
            id: spawn_cas::sha256_of(b"batch-conflict"),
            git_oid: rows[10].git_oid,
            tree: spawn_cas::sha256_of(b"batch-conflict-tree"),
            parents: Vec::new(),
            project: "batch-project".to_string(),
            created_at_ms: 1_000_010,
        };
        let single = ledger
            .record_snapshot(
                &conflict.id,
                &conflict.git_oid,
                &conflict.tree,
                &conflict.parents,
                &conflict.project,
                conflict.created_at_ms,
            )
            .expect_err("the single call refuses conflicting content");
        assert!(
            single.to_string().contains("23505"),
            "the single call refuses with 23505: {single}"
        );
        let batched = ledger
            .record_snapshots(&[conflict])
            .expect_err("the batched call refuses conflicting content");
        assert!(
            batched.to_string().contains("23505"),
            "the batched call refuses with 23505: {batched}"
        );
    }

    /// The lazy and borrowed adapters forward the batched write too, so an
    /// import through either records a whole history in one call.
    #[test]
    fn pg_lazy_and_borrowed_ledgers_forward_the_batched_write() {
        use spawn_host::RefLedger;

        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("d6_batched_forward");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let lazy_ledger = super::LazyPgRefLedger {
            store: std::sync::Mutex::new(Some(std::sync::Arc::clone(&store))),
            cas: None,
        };
        let borrowed_ledger = super::BorrowedPgRefLedger::new(&store);
        for (tag, ledger) in [
            ("lazy", &lazy_ledger as &dyn RefLedger),
            ("borrowed", &borrowed_ledger as &dyn RefLedger),
        ] {
            let rows = batch_snapshot_rows(5, tag);
            let expected: Vec<spawn_cas::Digest> = rows.iter().map(|row| row.id.clone()).collect();
            assert_eq!(
                ledger.record_snapshots(&rows).expect("batched write"),
                expected,
                "{tag} records the rows in input order"
            );
        }
    }

    /// A batch whose row is answered under another id (its Git commit
    /// recorded already, as by a concurrent writer) while a later row names
    /// that row as its parent is refused whole: the child would record a
    /// parent digest that is no row. The unrelated rows before it, a whole
    /// 1,000-row chunk run earlier in the same transaction, are rolled back
    /// with it.
    #[test]
    fn pg_batched_snapshot_recording_refuses_a_child_of_a_remapped_row_and_records_nothing() {
        use spawn_host::RefLedger;

        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("d6_batched_remap");
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let ledger = super::PostgresRefLedger::new(std::sync::Arc::clone(&store));
        let oid_of = |digest: &spawn_cas::Digest| {
            let hex: String = digest.to_string().chars().skip(7).take(40).collect();
            spawn_cas::GitOid::parse_hex(&hex).expect("git oid")
        };

        let canonical_id = spawn_cas::sha256_of(b"remap-canonical");
        let ancestor_oid = oid_of(&canonical_id);
        let tree = spawn_cas::sha256_of(b"remap-tree");
        let canonical = ledger
            .record_snapshot(
                &canonical_id,
                &ancestor_oid,
                &tree,
                &[],
                "remap-project",
                1_000_000,
            )
            .expect("the writer's row");
        assert_eq!(canonical, canonical_id);

        let mut rows = batch_snapshot_rows(1_000, "remap-x");
        let rebuilt = spawn_host::SnapshotRecord {
            id: spawn_cas::sha256_of(b"remap-rebuilt"),
            git_oid: ancestor_oid,
            tree,
            parents: Vec::new(),
            project: "remap-project".to_string(),
            created_at_ms: 1_000_001,
        };
        let child_id = spawn_cas::sha256_of(b"remap-child");
        let child = spawn_host::SnapshotRecord {
            id: child_id.clone(),
            git_oid: oid_of(&child_id),
            tree: spawn_cas::sha256_of(b"remap-child-tree"),
            parents: vec![rebuilt.id.clone()],
            project: "remap-project".to_string(),
            created_at_ms: 1_000_002,
        };
        rows.push(rebuilt.clone());
        rows.push(child.clone());

        let error = ledger
            .record_snapshots(&rows)
            .expect_err("the child of a remapped row is refused");
        assert!(
            matches!(error, spawn_host::D6StoreError::Ledger(_)),
            "a ledger refusal, which an import retries on a fresh lookup: {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(&rebuilt.id.to_string()), "{message}");
        assert!(message.contains(&canonical_id.to_string()), "{message}");

        for (what, oid) in [
            ("the first unrelated row", rows[0].git_oid),
            ("the last unrelated row", rows[999].git_oid),
            ("the child", child.git_oid),
        ] {
            assert_eq!(
                ledger.get_snapshot_by_oid(&oid).expect("read back"),
                None,
                "{what} is rolled back"
            );
        }
        assert_eq!(
            ledger
                .get_snapshot(&rebuilt.id)
                .expect("read back")
                .map(|row| row.id),
            None,
            "the rebuilt digest is no row"
        );
        assert_eq!(
            ledger
                .get_snapshot_by_oid(&ancestor_oid)
                .expect("read back")
                .map(|row| row.id),
            Some(canonical_id),
            "the writer's row stands"
        );
    }

    #[test]
    fn workspace_settings_readonly_accepts_d6_and_fails_closed_on_retired_roots() {
        use super::workspace_settings_readonly;

        let scratch = std::env::temp_dir().join(format!(
            "spawn-project-storage-signals-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        let git_root = scratch.join("git-root");
        let d6_root = scratch.join("d6-root");
        for dir in [&git_root, &d6_root] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        std::fs::write(
            git_root.join(spawn_host::workspace::BACKEND_MARKER),
            "git\n",
        )
        .expect("write git marker");
        spawn_host::claim_root(&d6_root, spawn_host::WorkspaceBackend::D6).expect("claim d6");

        let settings = workspace_settings_readonly(&d6_root).expect("d6 settings");
        assert_eq!(settings.active, spawn_host::WorkspaceBackend::D6);
        assert!(
            workspace_settings_readonly(&git_root).is_err(),
            "retired git marker must fail closed"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    struct TempDirGuard(std::path::PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn copy_cas_dir_with_journal(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).expect("mkdir dst");
        for entry in std::fs::read_dir(src).expect("read src") {
            let entry = entry.expect("dir entry");
            let name = entry.file_name();
            if name == ".gc-fence" || name == ".lock" || name == ".refs-journal.lock" {
                continue;
            }
            let from = entry.path();
            let to = dst.join(&name);
            let ft = entry.file_type().expect("file type");
            if ft.is_dir() {
                copy_cas_dir_with_journal(&from, &to);
            } else if ft.is_file() {
                std::fs::copy(&from, &to).expect("copy cas entry");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let mode = std::fs::metadata(&from).expect("meta").permissions().mode() & 0o777;
                    std::fs::set_permissions(&to, std::fs::Permissions::from_mode(mode))
                        .expect("chmod copy");
                }
            }
        }
    }

    fn open_bound_cas_and_pg(
        schema_name: &str,
        cas_dir: &Path,
    ) -> (
        spawn_postgres::testing::TestSchema,
        std::sync::Arc<spawn_postgres::PostgresStore>,
        std::sync::Arc<spawn_host::CasMerkleStore>,
        spawn_cas::GcFenceBinding,
    ) {
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new(schema_name);
        let pg = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let cas = std::sync::Arc::new(spawn_host::CasMerkleStore::open(cas_dir).expect("open cas"));
        let ident = pg.database_identity().expect("db ident");
        let binding = spawn_cas::GcFenceBinding {
            db_system_id: ident.db_system_id,
            db_oid: ident.db_oid,
            schema_name: ident.schema_name,
        };
        spawn_host::bind_store_gc_fence(&cas, &binding).expect("bind gc fence");
        (schema, pg, cas, binding)
    }

    fn replay_cli_journal_into_fresh_pg(
        cas_dir: &Path,
        restored_dir: &Path,
    ) -> Vec<spawn_host::LedgerRef> {
        copy_cas_dir_with_journal(cas_dir, restored_dir);
        let (_schema, pg, restored_cas, binding) =
            open_bound_cas_and_pg("d6_cli_pin_journal_restore", restored_dir);
        let ledger = super::PostgresRefLedger::new(std::sync::Arc::clone(&pg));
        let report =
            spawn_host::reconcile_refs_journal(&restored_cas, &ledger, 0, "test_cli_pin_reconcile")
                .expect("reconcile_refs_journal recovers pinned refs");
        assert!(report.entries_replayed >= 4);
        let restored_seq = pg.latest_ref_log_seq().expect("restored seq");
        let fence = spawn_host::check_gc_fence(&restored_cas, &binding, restored_seq)
            .expect("restored gc fence aligned");
        assert_eq!(fence.pg_latest_ref_seq, fence.journal_latest_seq);
        spawn_host::RefLedger::list_refs(&ledger, None).expect("list restored refs")
    }

    #[test]
    fn d6_pin_worker_head_journals_worker_and_target_refs_and_survives_replay() {
        use spawn_core::port::WorkspaceStore as _;

        let base = TempDirGuard(std::env::temp_dir().join(format!(
            "spawn-sources-d6-pin-journal-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&base.0).expect("mkdir base");
        let cas_dir = base.0.join("cas");
        let (_schema, store, cas, binding) = open_bound_cas_and_pg("d6_cli_pin_journal", &cas_dir);
        let ledger =
            std::sync::Arc::new(super::PostgresRefLedger::new(std::sync::Arc::clone(&store)));
        let project = "proj-cli-pin-journal";
        let _main0 = publish_test_ref(
            &cas,
            ledger.as_ref(),
            project,
            "main",
            spawn_host::D6RefKind::Main,
            (b"README.md", b"base\n"),
            1_700_000_000_000,
        );
        let d6 = spawn_host::D6Workspace::new(
            project,
            base.0.join("work"),
            std::sync::Arc::clone(&cas),
            ledger,
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        );
        let branch = BranchName::new("agent_pin").expect("branch");
        d6.ensure_branch(&branch, None).expect("ensure_branch");
        let ws = d6.mount(&branch).expect("mount");
        std::fs::write(
            Path::new(ws.path()).join("feature.rs"),
            "pub fn v() -> i32 { 7 }\n",
        )
        .expect("write");
        let Commit::Created(head_commit) = d6.checkpoint(&ws, "worker commit").expect("ckpt")
        else {
            panic!("expected Commit::Created");
        };
        d6.unmount(&ws).expect("unmount");
        let head_snap = d6
            .branch_snapshot(branch.as_str())
            .expect("branch_snapshot")
            .expect("present");

        for bad_agent in ["", "-bad", "a..b", "a@{b"] {
            let err = super::d6_pin_worker_head(&d6, bad_agent, &[]).unwrap_err();
            assert!(err.contains("invalid branch name"), "{bad_agent}: {err}");
        }
        let bad_target =
            super::d6_pin_worker_head(&d6, branch.as_str(), &["refs/heads/main"]).unwrap_err();
        assert!(bad_target.contains("refs/spawn/"), "{bad_target}");

        let head_ref = spawn_host::workspace_rules::task_head_ref(88, "head");
        let extra_ref = spawn_host::workspace_rules::task_head_ref(88, "extra");
        let accepted_ref = spawn_host::workspace_rules::task_head_ref(88, "accepted");
        let worker_ref = spawn_host::workspace_rules::worker_head_ref(branch.as_str());
        assert_eq!(
            super::d6_pin_worker_head(&d6, branch.as_str(), &[&head_ref, &extra_ref])
                .expect("pin head+extra")
                .as_deref(),
            Some(head_commit.as_str())
        );
        assert_eq!(
            super::d6_pin_worker_head(&d6, branch.as_str(), &[&accepted_ref])
                .expect("pin accepted")
                .as_deref(),
            Some(head_commit.as_str())
        );

        let entries = cas.cas().read_ref_journal().expect("read refs.journal");
        assert!(entries.windows(2).all(|w| w[1].seq > w[0].seq));
        let suffix = cas
            .cas()
            .reconcile_entries_after(1)
            .expect("reconcile_entries_after(1) valid");
        assert!(suffix.len() >= 5);
        let pg_seq = store.latest_ref_log_seq().expect("pg seq");
        let fence = spawn_host::check_gc_fence(&cas, &binding, pg_seq).expect("gc fence aligned");
        assert_eq!(fence.pg_latest_ref_seq, fence.journal_latest_seq);

        let restored = replay_cli_journal_into_fresh_pg(&cas_dir, &base.0.join("cas-restored"));
        for expected in [&worker_ref, &head_ref, &extra_ref, &accepted_ref] {
            assert!(
                entries.iter().any(|e| &e.name == expected),
                "missing journal entry for {expected}"
            );
            assert!(
                restored.iter().any(|r| {
                    r.project == project && &r.name == expected && r.snapshot == head_snap.id
                }),
                "missing restored ref {expected} in {restored:?}"
            );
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

    #[test]
    fn rebind_d6_store_preserves_single_shared_max_file_bytes_on_d6() {
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("rebind_d6_cap");
        let pg = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let base = TempDirGuard(std::env::temp_dir().join(format!(
            "spawn-rebind-d6-cap-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&base.0).expect("mkdir");
        let repo = backend_repo(&base.0);
        let root = base.0.join("ws-root");
        let cas = std::sync::Arc::new(
            spawn_host::CasMerkleStore::open(root.join(".d6/cas")).expect("cas"),
        );
        let initial_ledger: super::DynRefLedger =
            std::sync::Arc::new(spawn_host::InMemoryRefLedger::default());
        let cap: u64 = 3 << 20;
        let tmpfs_dir = base.0.join("l1-tmpfs");
        let opts = spawn_host::workspace::D6StoreOptions::new(cas, initial_ledger, cap)
            .with_l1_policy(spawn_host::d6_workspace::L1TmpfsPolicy::new(&tmpfs_dir, 64));
        let local =
            super::LocalWorkspaceStore::d6(repo.to_string_lossy().into_owned(), &root, opts);
        assert_eq!(local.max_file_bytes(), cap);
        let before = local.d6_workspace();
        assert_eq!(before.max_file_bytes(), cap);
        assert_eq!(before.l1_policy().map(|p| p.tmpfs_budget_mb), Some(64));

        let rebound = super::rebind_d6_store(&local, &pg);
        assert_eq!(rebound.max_file_bytes(), cap);
        let after = rebound.d6_workspace();
        assert_eq!(after.max_file_bytes(), cap);
        let policy = after.l1_policy().expect("l1_policy preserved");
        assert_eq!(policy.tmpfs_budget_mb, 64);
    }

    /// Regression for the j05 operator journey's `bb030` part
    /// (`rsi/scenarios/check-j05-operator.sh`): a CLI `start` for an agent
    /// with no mission source routes to the default store built with
    /// `project = SPAWN_GIT_REPO`, a bare seed repository. The branch fork
    /// must hydrate D6 `main` from that repository before creating the agent
    /// branch, so the mounted workspace is the seed tree (`README.md` with
    /// content `base`, no `.git`). Before the fix the default route seeded
    /// an empty D6 main and the scenario failed at
    /// `assert_file "$SPAWN_WORKSPACE_ROOT/agent_ws/README.md"` even though
    /// `tick` reported `commands=1, sessions=1` and the command finished.
    #[test]
    fn default_route_imports_spawn_git_repo_before_forking_agent_workspace() {
        let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect(
            "SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip",
        );
        let schema = spawn_postgres::testing::TestSchema::new("j05_bb030_default_repo");
        let pg = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let base = TempDirGuard(std::env::temp_dir().join(format!(
            "spawn-j05-bb030-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        std::fs::create_dir_all(&base.0).expect("base dir");
        // The exact world check-j05-operator.sh builds: a bare repository
        // whose main has one commit adding README.md with content "base".
        let (source_repo, head_oid) = seeded_source(&base.0);
        let root = base.0.join("ws");
        std::fs::create_dir_all(&root).expect("workspace root");

        // WorkspaceSettings::store_with_pg builds the default store with the
        // SPAWN_GIT_REPO path as its D6 project and the PG ref ledger.
        let cas = std::sync::Arc::new(
            spawn_host::CasMerkleStore::open(root.join(".d6/cas")).expect("open CAS"),
        );
        let ledger: super::DynRefLedger =
            std::sync::Arc::new(super::PostgresRefLedger::new(std::sync::Arc::clone(&pg)));
        let opts = spawn_host::workspace::D6StoreOptions::new(
            cas,
            ledger,
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        );
        let default_store = super::LocalWorkspaceStore::d6(source_repo.clone(), &root, opts);
        let factory: super::Factory = std::sync::Arc::new(|_repo| {
            panic!("the agent has no mission source; the default store must serve it");
        });
        let workspaces = super::MissionWorkspaces::new(&default_store, &root, pg, factory);

        let branch = BranchName::new("agent_ws").expect("branch name");
        let made = workspaces
            .ensure_branch(&branch, None)
            .expect("ensure_branch forks from the imported main");
        assert!(
            matches!(made, spawn_core::port::Branch::Created(_)),
            "a fresh agent branch is created, got {made:?}"
        );

        let workspace = workspaces
            .mount(&branch)
            .expect("mount the agent workspace");
        let dir = std::path::PathBuf::from(workspace.path());
        let readme = dir.join("README.md");
        assert!(
            readme.is_file(),
            "the seed README must be materialized under {}; workspace entries: {:?}",
            readme.display(),
            std::fs::read_dir(&dir)
                .map(|entries| {
                    entries
                        .filter_map(std::result::Result::ok)
                        .map(|entry| entry.file_name())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        );
        assert_eq!(
            std::fs::read_to_string(&readme).expect("read README.md"),
            "base\n",
            "the workspace holds the seed repository's base content"
        );
        assert!(
            !dir.join(".git").exists(),
            "the D6 workspace is a plain materialized tree without .git"
        );

        // The bootstrapped D6 main tracks the seed repository's main commit.
        let main_snapshot = default_store
            .d6_workspace()
            .main_snapshot()
            .expect("read main snapshot")
            .expect("the imported main exists");
        assert_eq!(
            main_snapshot.git_oid.to_hex(),
            head_oid,
            "D6 main is the SPAWN_GIT_REPO main commit {head_oid}"
        );
    }

    /// Phase 3: a mirror-backed read (a backlog, a registry) reads only a
    /// mirror of its own: one borrowing its objects (`objects/info/alternates`)
    /// or whose `objects` is a link is refused before git reads it, and a
    /// sound one reads each blob main lists.
    #[test]
    fn main_reads_refuse_a_mirror_that_is_not_one_of_its_own() {
        let dir = std::env::temp_dir().join(format!(
            "spawn-main-blob-layout-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("acme");
        std::fs::create_dir_all(work.join("backlog/core")).expect("the backlog");
        std::fs::write(work.join("backlog/core/001.json"), "{\"id\": 1}").expect("one");
        std::fs::write(work.join("backlog/core/notes.txt"), "notes").expect("notes");
        std::fs::write(work.join("map.json"), "{\"features\": []}").expect("map");
        let path = work.display().to_string();
        super::test_git(&["init", "-q", "-b", "main", &path]).expect("init");
        super::test_git(&["-C", &path, "add", "-A"]).expect("add");
        super::test_git(&["-C", &path, "commit", "-q", "-m", "seed"]).expect("commit");
        let clone = |name: &str, extra: &[&str]| {
            let mirror = dir.join(name);
            let target = mirror.display().to_string();
            let mut words = vec!["clone", "-q", "--bare"];
            words.extend_from_slice(extra);
            words.extend([path.as_str(), target.as_str()]);
            super::test_git(&words).expect("a mirror");
            mirror
        };
        let sound = clone("sound.git", &[]);
        assert_eq!(
            super::main_blob(&sound, "map.json"),
            Ok(Some("{\"features\": []}".to_string()))
        );
        assert_eq!(super::main_blob(&sound, "gone.json"), Ok(None));
        assert_eq!(super::main_blob(&sound, "backlog/core"), Ok(None), "a tree");
        assert_eq!(
            super::main_blobs(&sound, "backlog/core", ".json"),
            Ok(vec![(
                "backlog/core/001.json".to_string(),
                "{\"id\": 1}".to_string()
            )])
        );
        assert_eq!(
            super::main_blobs(&sound, "backlog/web", ".json"),
            Ok(Vec::new())
        );
        let borrowed = clone("borrowed.git", &["--shared"]);
        assert!(borrowed.join("objects/info/alternates").exists());
        assert!(super::main_blob(&borrowed, "map.json").is_err());
        assert!(super::main_blobs(&borrowed, "backlog/core", ".json").is_err());
        let linked = clone("linked.git", &[]);
        let moved = dir.join("objects-elsewhere");
        std::fs::rename(linked.join("objects"), &moved).expect("move the objects");
        std::os::unix::fs::symlink(&moved, linked.join("objects")).expect("link them back");
        assert!(super::main_blob(&linked, "map.json").is_err());
        assert!(super::main_blobs(&linked, "backlog/core", ".json").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_lineage_and_branch_relation_distinguish_orphan_same_and_absent_commits() {
        use crate::agent_jobs::{BranchRelation, CommitLineage};

        let dir = std::env::temp_dir().join(format!(
            "spawn-sources-lineage-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("work");
        let bare = dir.join("bare.git");
        std::fs::create_dir_all(&work).expect("work");
        let g = |args: &[&str]| super::test_git(args).expect("git");
        let w = work.to_string_lossy().to_string();
        let b = bare.to_string_lossy().to_string();
        let commit_file = |file: &str, body: &str, msg: &str| {
            std::fs::write(work.join(file), body).expect("write");
            g(&["-C", &w, "add", "-A"]);
            g(&[
                "-C",
                &w,
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--no-gpg-sign",
                "-qm",
                msg,
            ]);
            g(&["-C", &w, "rev-parse", "HEAD"])
        };
        g(&["init", "-q", "--initial-branch=main", &w]);
        let main_sha = commit_file("f.txt", "main\n", "main");
        let same_sha = commit_file("f2.txt", "same\n", "same");
        g(&["-C", &w, "checkout", "-q", "--orphan", "pre-clean-slate"]);
        g(&["-C", &w, "rm", "-rf", "--quiet", "."]);
        let orphan_sha = commit_file("orphan.txt", "orphan\n", "orphan");
        g(&["init", "-q", "--bare", &b]);
        for (sha, r) in [
            (&main_sha, "refs/heads/main"),
            (&same_sha, "refs/heads/spawn/same"),
            (&orphan_sha, "refs/heads/spawn/orphan"),
        ] {
            g(&["-C", &w, "push", "-q", &b, &format!("{sha}:{r}")]);
        }

        assert_eq!(
            crate::agent_jobs::commit_lineage(&b, &orphan_sha, "refs/heads/main"),
            Ok(CommitLineage::Unrelated {})
        );
        assert_eq!(
            crate::agent_jobs::commit_lineage(&b, &same_sha, "refs/heads/main"),
            Ok(CommitLineage::Shared {})
        );
        let absent = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            crate::agent_jobs::commit_lineage(&b, absent, "refs/heads/main"),
            Ok(CommitLineage::Absent {})
        );
        assert_eq!(
            crate::agent_jobs::classify_branch_tip(&b, Some(&orphan_sha), &main_sha),
            Ok(BranchRelation::UnrelatedOrphan {
                tip: orphan_sha.clone()
            })
        );
        assert_eq!(
            crate::agent_jobs::classify_branch_tip(&b, Some(&same_sha), &main_sha),
            Ok(BranchRelation::ContainsTarget {
                tip: same_sha.clone()
            })
        );
        assert_eq!(
            crate::agent_jobs::classify_branch_tip(&b, Some(&main_sha), &same_sha),
            Ok(BranchRelation::FastForwardable {
                tip: main_sha.clone()
            })
        );
        assert_eq!(
            crate::agent_jobs::classify_branch_tip(&b, Some(absent), &main_sha),
            Ok(BranchRelation::SameHistoryDiverged {
                tip: absent.to_string()
            })
        );
        assert_eq!(
            crate::agent_jobs::classify_branch_tip(&b, None, &main_sha),
            Ok(BranchRelation::Missing {})
        );
        let _ = std::fs::remove_dir_all(&dir);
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
