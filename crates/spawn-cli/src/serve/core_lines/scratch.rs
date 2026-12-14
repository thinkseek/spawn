//! Scratch nobody owns (objective 094): the top-level entries of the
//! scratch roots whose owner is gone or which nothing touched in a day.
//!
//! Each top-level entry of a root is one of:
//! - owned: its `.spawn-owner` file, `<pid> <start ticks>` (the integrator's
//!   pid file's form), names a process that still runs at that start time;
//!   or, with no marker, something in it changed in the last 24 h;
//! - gone: its marker names a process that does not run, or a pid now used
//!   by another process (other start ticks);
//! - idle: no marker, and nothing in it changed in 24 h.
//!
//! A claimed folder (objective 140, `spawn scratch claim`: its `.spawn-owner`
//! holds a claim, crate::scratch_owner) is owned while its lease runs, and
//! nobody's after ("lease ended"). Every claimed folder is listed
//! ([`Claimed`]) with its build paths' bytes, those reached through real
//! directories only, and its bytes once its lease has ended.
//!
//! So that a large root is collected within its bound (objective 155):
//! - a folder whose claim's lease runs is never walked whole: its build
//!   paths only (its bytes are `None`);
//! - an entry whose marker's process runs is never walked; an unmarked,
//!   unclaimed entry's walk stops at its first change in the last 24 h (it
//!   is its maker's: its bytes are never needed);
//! - an unmarked, unclaimed directory holding a claim whose lease runs one
//!   level below is a session folder: no entry itself, each of its children
//!   judged as an entry of its own, by the rules above, so one claim hides
//!   none of its unclaimed siblings. An unmarked directory holding only
//!   ended claims is judged as an entry, and those claims are listed;
//! - a root's walk skips an entry that is, or holds, another root (a root
//!   inside a root is walked as its own); an exclude that is the root walked
//!   is for the roots around it, and an exclude that holds a root refuses
//!   that root, said ([`refused_roots`]).
//!
//! Gone, idle and lease ended are "nobody owns". Never counted, whatever the
//! configuration says: symlinks (never followed, at any depth); an entry
//! holding any `*.jsonl` file (a transcript tree); `.transcripts`, names
//! starting `incident-`, names ending `.pending` or `-pending`;
//! `/data/recovery`, `/var/backups/spawn-sessions` and Claude Code's projects
//! directory (and anything under them, or holding them); the configured
//! excludes. Bytes are file lengths, as the storage walk counts them.
//!
//! Read only: nothing here removes, moves, renames or touches anything.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// The owner marker an entry may hold.
pub(super) const MARKER: &str = ".spawn-owner";

/// How long an unmarked entry with no change stays its maker's.
const IDLE_MS: i64 = 86_400_000;

/// Paths never counted, whatever a root takes in: the session backups'
/// recovery copies and the backups themselves (Claude Code's projects
/// directory is added at the walk, [`never_counted`]).
const NEVER: [&str; 2] = ["/data/recovery", "/var/backups/spawn-sessions"];

/// Why an entry is nobody's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    /// Its marker names a process that does not run (or a pid used again).
    Gone,
    /// No marker, and nothing in it changed in 24 h.
    Idle,
    /// Its claim's lease ended (objective 140).
    LeaseEnded,
}

impl Reason {
    pub(super) fn word(self) -> &'static str {
        match self {
            Reason::Gone => "gone",
            Reason::Idle => "idle",
            Reason::LeaseEnded => "lease ended",
        }
    }
}

/// A top-level entry nobody owns: its path, bytes and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unowned {
    pub(super) path: PathBuf,
    pub(super) bytes: u64,
    pub(super) reason: Reason,
}

/// A claimed folder (objective 140): its path, its claim, its regular
/// files' bytes (`None` while its lease runs: never walked whole, objective
/// 155) and its build paths' bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Claimed {
    pub(super) path: PathBuf,
    pub(super) claim: crate::scratch_owner::Claim,
    pub(super) bytes: Option<u64>,
    pub(super) build_bytes: u64,
}

/// What a walk found: the entries nobody owns and every claimed folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Walk {
    pub(super) unowned: Vec<Unowned>,
    pub(super) claimed: Vec<Claimed>,
}

/// How far one root's walk may go: entries visited and time spent. A walk
/// past either gives no count at all, never a partial one. The Core lines
/// file's `storage.scratch_bound` sets it (objective 155).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Bound {
    pub(super) entries: u64,
    pub(super) time: Duration,
}

impl Bound {
    /// 5 s and a million entries per root.
    pub(super) const DEFAULT: Bound = Bound {
        entries: 1_000_000,
        time: Duration::from_secs(5),
    };
}

impl Default for Bound {
    fn default() -> Self {
        Bound::DEFAULT
    }
}

/// The paths never counted: [`NEVER`] and Claude Code's projects directory
/// `projects`.
pub(super) fn never_counted(projects: &Path) -> Vec<PathBuf> {
    NEVER
        .iter()
        .map(PathBuf::from)
        .chain(std::iter::once(projects.to_path_buf()))
        .collect()
}

/// Whether a top-level name is never counted by its name: the transcript
/// archive, an incident's evidence, something pending.
fn fixed_name(name: &str) -> bool {
    name == ".transcripts"
        || name.starts_with("incident-")
        || name.ends_with(".pending")
        || name.ends_with("-pending")
}

/// Whether `entry` is, lies under, or holds one of `paths`.
fn related(entry: &Path, paths: &[PathBuf]) -> bool {
    paths
        .iter()
        .any(|path| entry.starts_with(path) || path.starts_with(entry))
}

/// Whether the claimed folder `folder`, met by the walk of one of `roots`,
/// may be swept (objective 145): none of its names below its root is one
/// the walk never counts ([`fixed_name`]; the walk checks only the top
/// level), and it is not, does not lie under and does not hold an exclude
/// or a never-counted place, each compared by its resolved path too.
pub(super) fn sweepable(
    folder: &Path,
    roots: &[PathBuf],
    excludes: &[PathBuf],
    never: &[PathBuf],
) -> bool {
    let Some(below) = roots.iter().find_map(|root| folder.strip_prefix(root).ok()) else {
        return false;
    };
    let mut places = with_resolved(excludes);
    places.extend(with_resolved(never));
    below
        .components()
        .all(|part| !fixed_name(&part.as_os_str().to_string_lossy()))
        && !related(folder, &places)
        && std::fs::canonicalize(folder).is_ok_and(|resolved| !related(&resolved, &places))
}

/// Why `root` is never read, when it is not: a symlink at the root or at
/// any parent component (cc-astra A27), so an alias can never take a walk
/// into a protected place under a name the protections do not know; or an
/// exclude of `excludes` that holds it (objective 155: never a silent
/// nothing). A root that is not there is not refused (it has nothing).
fn refused_root(root: &Path, excludes: &[PathBuf]) -> Option<String> {
    std::fs::symlink_metadata(root).ok()?;
    if let Some(why) = refused_link(root) {
        return Some(why);
    }
    with_resolved(excludes)
        .iter()
        .find(|exclude| root != exclude.as_path() && root.starts_with(exclude))
        .map(|exclude| {
            format!(
                "exclude {} hides root {}: a root under an exclude is never read",
                exclude.display(),
                root.display()
            )
        })
}

/// Why `root` is refused through a symlink ([`refused_root`]).
fn refused_link(root: &Path) -> Option<String> {
    for part in root.ancestors().filter(|part| !part.as_os_str().is_empty()) {
        if std::fs::symlink_metadata(part).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Some(format!(
                "{} is a symlink: a scratch root is never read through one",
                part.display()
            ));
        }
    }
    match std::fs::canonicalize(root) {
        Ok(resolved) if resolved == root => None,
        Ok(resolved) => Some(format!(
            "{} resolves to {}: a scratch root is named by its resolved path",
            root.display(),
            resolved.display()
        )),
        Err(error) => Some(format!("{}: {error}", root.display())),
    }
}

/// `paths` and, beside each, its resolved path, so a protected or excluded
/// location named through a symlink still matches the real entries a walk
/// meets.
fn with_resolved(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut all = paths.to_vec();
    for path in paths {
        if let Ok(resolved) = std::fs::canonicalize(path)
            && !all.contains(&resolved)
        {
            all.push(resolved);
        }
    }
    all
}

/// What one entry's walk found.
#[derive(Debug, Default)]
struct Found {
    bytes: u64,
    newest_ms: i64,
    jsonl: bool,
    /// The walk stopped at a change after its `recent_after` (objective
    /// 155): its bytes and `jsonl` are then partial, and never used.
    recent: bool,
}

fn mtime_ms(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// The walk's budget: entries left and when it must end.
struct Budget {
    left: u64,
    until: Instant,
}

impl Budget {
    /// One more entry: false when the walk is over its bound.
    fn take(&mut self) -> bool {
        if self.left == 0 || Instant::now() >= self.until {
            return false;
        }
        self.left -= 1;
        true
    }
}

/// Walk `entry` (not following symlinks): its regular files' lengths, the
/// newest change of anything in it but symlinks (itself included), and
/// whether it holds a `*.jsonl` file. With `recent_after`, the walk stops at
/// the first change after it (`recent`). `None` when the budget runs out.
fn found(
    entry: &Path,
    metadata: &std::fs::Metadata,
    budget: &mut Budget,
    recent_after: Option<i64>,
) -> Option<Found> {
    let recent = |ms: i64| recent_after.is_some_and(|after| ms > after);
    let mut found = Found {
        newest_ms: mtime_ms(metadata),
        ..Found::default()
    };
    if recent(found.newest_ms) {
        found.recent = true;
        return Some(found);
    }
    if metadata.is_file() {
        found.bytes = metadata.len();
        found.jsonl = entry.extension().is_some_and(|ext| ext == "jsonl");
        return Some(found);
    }
    if !metadata.is_dir() {
        return Some(found);
    }
    let mut pending = vec![entry.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(children) = std::fs::read_dir(&directory) else {
            continue;
        };
        for child in children.flatten() {
            if !budget.take() {
                return None;
            }
            let path = child.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            // A symlink is never followed, nor dated: making one changes
            // the directory that holds it.
            if metadata.file_type().is_symlink() {
                continue;
            }
            found.newest_ms = found.newest_ms.max(mtime_ms(&metadata));
            if recent(found.newest_ms) {
                found.recent = true;
                return Some(found);
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() {
                found.bytes = found.bytes.saturating_add(metadata.len());
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    found.jsonl = true;
                }
            }
        }
    }
    Some(found)
}

/// The bytes of `folder`'s build paths (each counted once), only those
/// reached through real directories: a part that is a symlink, or missing,
/// gives nothing. `None` when the budget runs out.
fn build_bytes(folder: &Path, build: &[String], budget: &mut Budget) -> Option<u64> {
    let mut total = 0_u64;
    let mut seen: Vec<&str> = Vec::new();
    for path in build {
        if seen.contains(&path.as_str()) {
            continue;
        }
        seen.push(path);
        let mut at = folder.to_path_buf();
        let mut real = true;
        for part in Path::new(path).components() {
            at.push(part);
            if !std::fs::symlink_metadata(&at)
                .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
            {
                real = false;
                break;
            }
        }
        if real {
            let metadata = std::fs::symlink_metadata(&at).ok()?;
            total = total.saturating_add(found(&at, &metadata, budget, None)?.bytes);
        }
    }
    Some(total)
}

/// Whose `entry` is by its marker: `Some(true)` a process that still runs
/// at the marker's start time, `Some(false)` one gone (or a pid used
/// again), `None` without a marker that reads as `<pid> <start ticks>`.
fn marker_runs(entry: &Path, runs: &dyn Fn(u32, u64) -> bool) -> Option<bool> {
    let marker = entry.join(MARKER);
    let metadata = std::fs::symlink_metadata(&marker).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&marker).ok()?;
    let (pid, ticks) = crate::integrate::read_pid_file(&text)?;
    Some(runs(pid, ticks))
}

/// One root's walk in progress (objective 155): what it leaves out, its
/// budget, and what it found so far. A session folder's children go through
/// the same rules ([`Judging::judge`]) as the root's entries.
struct Judging<'a> {
    root: &'a Path,
    /// The other roots, each with its resolved path: an entry that is, or
    /// holds, one is that root's, never this one's.
    others: Vec<PathBuf>,
    /// The excludes, each with its resolved path, but the root itself (an
    /// exclude that is a root is for the roots around it).
    excludes: Vec<PathBuf>,
    never: Vec<PathBuf>,
    now_ms: i64,
    runs: &'a dyn Fn(u32, u64) -> bool,
    bound: Bound,
    budget: Budget,
    walk: Walk,
}

impl Judging<'_> {
    /// Why the walk stops: past its bound.
    fn over(&self) -> String {
        format!(
            "the walk of {} ran over its bound ({} entries, {} ms)",
            self.root.display(),
            self.bound.entries,
            self.bound.time.as_millis()
        )
    }

    /// Whether the entry `path` (named `name`) is never counted: a fixed
    /// name, a never-counted place, an exclude, or another root (it is, or
    /// holds, one).
    fn left_out(&self, path: &Path, name: &str) -> bool {
        fixed_name(name)
            || related(path, &self.never)
            || related(path, &self.excludes)
            || self.others.iter().any(|other| other.starts_with(path))
    }

    /// Judges every entry of `directory`: the root's (`top`; a directory
    /// that cannot be read is an error) or a session folder's (one that
    /// cannot be read has none).
    fn entries_of(&mut self, directory: &Path, top: bool) -> Result<(), String> {
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if top => return Err(format!("{}: {error}", directory.display())),
            Err(_) => return Ok(()),
        };
        for entry in entries.flatten() {
            if !self.budget.take() {
                return Err(self.over());
            }
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink()
                || self.left_out(&path, &entry.file_name().to_string_lossy())
            {
                continue;
            }
            self.judge(path, &metadata, top)?;
        }
        Ok(())
    }

    /// One entry: claimed (owned while its lease runs, its build paths
    /// only; lease ended after, walked whole), its marker's process running
    /// (never walked), gone, or unmarked (fresh, its walk stopped at its
    /// first recent change; idle). A top-level unmarked directory holding a
    /// running claim one level below is a session folder: its children are
    /// judged instead, and it is none.
    fn judge(
        &mut self,
        path: PathBuf,
        metadata: &std::fs::Metadata,
        top: bool,
    ) -> Result<(), String> {
        if metadata.is_dir()
            && let Some(claim) = crate::scratch_owner::claim_in(&path)
        {
            return self.claimed(path, metadata, claim);
        }
        let reason = match marker_runs(&path, self.runs) {
            Some(true) => return Ok(()),
            Some(false) => Reason::Gone,
            None => Reason::Idle,
        };
        let unmarked = metadata.is_dir() && std::fs::symlink_metadata(path.join(MARKER)).is_err();
        if top && unmarked && self.session_folder(&path)? {
            return self.entries_of(&path, false);
        }
        let recent_after = (reason == Reason::Idle).then(|| self.now_ms.saturating_sub(IDLE_MS));
        let Some(found) = found(&path, metadata, &mut self.budget, recent_after) else {
            return Err(self.over());
        };
        if top && unmarked {
            self.claimed_below(&path)?;
        }
        if found.recent || found.jsonl {
            return Ok(());
        }
        self.walk.unowned.push(Unowned {
            path,
            bytes: found.bytes,
            reason,
        });
        Ok(())
    }

    /// A claimed folder: while its lease runs, its build paths only (its
    /// bytes `None`); after, walked whole and nobody's ("lease ended"),
    /// unless it holds a transcript.
    fn claimed(
        &mut self,
        path: PathBuf,
        metadata: &std::fs::Metadata,
        claim: crate::scratch_owner::Claim,
    ) -> Result<(), String> {
        let bytes = if claim.lease_until_ms > self.now_ms {
            None
        } else {
            let Some(found) = found(&path, metadata, &mut self.budget, None) else {
                return Err(self.over());
            };
            if found.jsonl {
                return Ok(());
            }
            self.walk.unowned.push(Unowned {
                path: path.clone(),
                bytes: found.bytes,
                reason: Reason::LeaseEnded,
            });
            Some(found.bytes)
        };
        let Some(build_bytes) = build_bytes(&path, &claim.build, &mut self.budget) else {
            return Err(self.over());
        };
        self.walk.claimed.push(Claimed {
            path,
            claim,
            bytes,
            build_bytes,
        });
        Ok(())
    }

    /// The child directories of `entry` that hold a claim, each with it.
    fn claims_below(
        &mut self,
        entry: &Path,
    ) -> Result<Vec<(PathBuf, std::fs::Metadata, crate::scratch_owner::Claim)>, String> {
        let mut below = Vec::new();
        let Ok(children) = std::fs::read_dir(entry) else {
            return Ok(below);
        };
        for child in children.flatten() {
            if !self.budget.take() {
                return Err(self.over());
            }
            let path = child.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                continue;
            }
            if let Some(claim) = crate::scratch_owner::claim_in(&path) {
                below.push((path, metadata, claim));
            }
        }
        Ok(below)
    }

    /// Whether the unmarked directory `entry` is a session folder: a child
    /// of it holds a claim whose lease runs. Only the claim files one level
    /// down are read; nothing is walked.
    fn session_folder(&mut self, entry: &Path) -> Result<bool, String> {
        let now_ms = self.now_ms;
        Ok(self
            .claims_below(entry)?
            .iter()
            .any(|(_, _, claim)| claim.lease_until_ms > now_ms))
    }

    /// The claimed folders one level below the unmarked directory `entry`,
    /// listed (their leases have ended: a running one makes `entry` a
    /// session folder). Their bytes are not `entry`'s count's own: the
    /// listing is beside it.
    fn claimed_below(&mut self, entry: &Path) -> Result<(), String> {
        for (path, metadata, claim) in self.claims_below(entry)? {
            let bytes = if claim.lease_until_ms > self.now_ms {
                None
            } else {
                let Some(found) = found(&path, &metadata, &mut self.budget, None) else {
                    return Err(self.over());
                };
                Some(found.bytes)
            };
            let Some(build_bytes) = build_bytes(&path, &claim.build, &mut self.budget) else {
                return Err(self.over());
            };
            self.walk.claimed.push(Claimed {
                path,
                claim,
                bytes,
                build_bytes,
            });
        }
        Ok(())
    }
}

/// The entries of `root` nobody owns at `now_ms`, with every claimed folder
/// it met: those `excludes` and `never` name left out (each compared on its
/// resolved path too; an exclude that is `root` itself is for the roots
/// around it), and any entry that is, or holds, another of `roots`; `runs`
/// saying whether a marker's process still runs ([`Judging`]). `Err` (why)
/// when the walk goes past `bound` (no partial count) or the root cannot be
/// read.
fn walk_in(
    root: &Path,
    roots: &[PathBuf],
    excludes: &[PathBuf],
    never: &[PathBuf],
    now_ms: i64,
    runs: &dyn Fn(u32, u64) -> bool,
    bound: Bound,
) -> Result<Walk, String> {
    let mut judging = Judging {
        root,
        others: with_resolved(roots)
            .into_iter()
            .filter(|other| other != root)
            .collect(),
        excludes: with_resolved(excludes)
            .into_iter()
            .filter(|exclude| exclude != root)
            .collect(),
        never: with_resolved(never),
        now_ms,
        runs,
        bound,
        budget: Budget {
            left: bound.entries,
            until: Instant::now() + bound.time,
        },
        walk: Walk::default(),
    };
    judging.entries_of(root, true)?;
    Ok(judging.walk)
}

/// The roots of `roots` that are refused ([`refused_root`]: a symlink at or
/// above them, or an exclude of `excludes` that holds them), each with why,
/// in order: the answer names them, and the figure is not collected while
/// any is (a count without them is not the whole).
pub(super) fn refused_roots(roots: &[PathBuf], excludes: &[PathBuf]) -> Vec<(PathBuf, String)> {
    roots
        .iter()
        .filter_map(|root| refused_root(root, excludes).map(|why| (root.clone(), why)))
        .collect()
}

/// Every root's entries nobody owns, largest first (then by path): `Err`
/// when a root's walk goes past its bound. A root that cannot be read has
/// none, and so has a refused one ([`refused_root`]): its error is reported
/// and it counts nothing.
#[cfg(test)]
pub(super) fn unowned(
    roots: &[PathBuf],
    excludes: &[PathBuf],
    never: &[PathBuf],
    now_ms: i64,
    runs: &dyn Fn(u32, u64) -> bool,
    bound: Bound,
) -> Result<Vec<Unowned>, String> {
    walk(roots, excludes, never, now_ms, runs, bound).map(|walk| walk.unowned)
}

/// [`unowned`]'s walk of every root, with every claimed folder it met, by
/// agent then oldest first (then by path).
pub(super) fn walk(
    roots: &[PathBuf],
    excludes: &[PathBuf],
    never: &[PathBuf],
    now_ms: i64,
    runs: &dyn Fn(u32, u64) -> bool,
    bound: Bound,
) -> Result<Walk, String> {
    let mut all = Vec::new();
    let mut claimed = Vec::new();
    for root in roots {
        if let Some(why) = refused_root(root, excludes) {
            eprintln!(
                "core-lines: scratch root {}: {why}; counted as nothing",
                root.display()
            );
            continue;
        }
        match walk_in(root, roots, excludes, never, now_ms, runs, bound) {
            Ok(found) => {
                all.extend(found.unowned);
                claimed.extend(found.claimed);
            }
            Err(why) if std::fs::symlink_metadata(root).is_err() => {
                eprintln!("core-lines: scratch root {}: {why}", root.display());
            }
            Err(why) => return Err(why),
        }
    }
    all.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.path.cmp(&right.path))
    });
    claimed.sort_by(|left: &Claimed, right: &Claimed| {
        left.claim
            .agent
            .cmp(&right.claim.agent)
            .then_with(|| left.claim.created_ms.cmp(&right.claim.created_ms))
            .then_with(|| left.path.cmp(&right.path))
    });
    Ok(Walk {
        unowned: all,
        claimed,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{Bound, MARKER, never_counted, refused_roots, unowned};

    #[test]
    fn unowned_scratch_walk_respects_marker_excludes_and_refused_roots() {
        let root = std::fs::canonicalize(crate::storage::tests::scratch("cl-scratch")).unwrap();
        let dead = root.join("spawn-dead-1");
        std::fs::create_dir_all(&dead).unwrap();
        std::fs::write(dead.join(MARKER), r#"{"pid":999999,"started_at_ticks":1}"#).unwrap();
        std::fs::write(dead.join("payload.bin"), vec![0u8; 1024]).unwrap();

        let found = unowned(
            std::slice::from_ref(&root),
            &[],
            &never_counted(&root.join("projects")),
            i64::MAX / 2,
            &|_, _| false,
            Bound::default(),
        )
        .unwrap();
        assert!(!found.is_empty());
        assert!(
            !refused_roots(std::slice::from_ref(&dead), std::slice::from_ref(&root)).is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
