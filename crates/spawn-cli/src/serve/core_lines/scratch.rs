//! Read-only walk of scratch roots to identify unowned and claimed folders.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub(super) const MARKER: &str = ".spawn-owner";
const IDLE_MS: i64 = 86_400_000;
const NEVER: [&str; 2] = ["/data/recovery", "/var/backups/spawn-sessions"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    Gone,
    Idle,
    LeaseEnded,
}

impl Reason {
    pub(super) fn word(self) -> &'static str {
        match self {
            Self::Gone => "gone",
            Self::Idle => "idle",
            Self::LeaseEnded => "lease ended",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unowned {
    pub(super) path: PathBuf,
    pub(super) bytes: u64,
    pub(super) reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Claimed {
    pub(super) path: PathBuf,
    pub(super) claim: crate::scratch_owner::Claim,
    pub(super) bytes: Option<u64>,
    pub(super) build_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Walk {
    pub(super) unowned: Vec<Unowned>,
    pub(super) claimed: Vec<Claimed>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Bound {
    pub(super) entries: u64,
    pub(super) time: Duration,
}

impl Bound {
    pub(super) const DEFAULT: Self = Self {
        entries: 1_000_000,
        time: Duration::from_secs(5),
    };
}

impl Default for Bound {
    fn default() -> Self {
        Self::DEFAULT
    }
}

pub(super) fn never_counted(projects: &Path) -> Vec<PathBuf> {
    NEVER
        .iter()
        .map(PathBuf::from)
        .chain(std::iter::once(projects.to_path_buf()))
        .collect()
}

fn fixed_name(name: &str) -> bool {
    name == ".transcripts"
        || name.starts_with("incident-")
        || name.ends_with(".pending")
        || name.ends_with("-pending")
}

fn related(entry: &Path, paths: &[PathBuf]) -> bool {
    paths
        .iter()
        .any(|path| entry.starts_with(path) || path.starts_with(entry))
}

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

fn refused_link(root: &Path) -> Option<String> {
    for part in root.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        if std::fs::symlink_metadata(part).is_ok_and(|m| m.file_type().is_symlink()) {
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

#[derive(Debug, Default)]
struct Found {
    bytes: u64,
    newest_ms: i64,
    jsonl: bool,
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

struct Budget {
    left: u64,
    until: Instant,
}

impl Budget {
    fn take(&mut self) -> bool {
        if self.left == 0 || Instant::now() >= self.until {
            return false;
        }
        self.left -= 1;
        true
    }
}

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
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            found.newest_ms = found.newest_ms.max(mtime_ms(&meta));
            if recent(found.newest_ms) {
                found.recent = true;
                return Some(found);
            }
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file() {
                found.bytes = found.bytes.saturating_add(meta.len());
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    found.jsonl = true;
                }
            }
        }
    }
    Some(found)
}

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
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                real = false;
                break;
            }
        }
        if real {
            let meta = std::fs::symlink_metadata(&at).ok()?;
            total = total.saturating_add(found(&at, &meta, budget, None)?.bytes);
        }
    }
    Some(total)
}

fn marker_runs(entry: &Path, runs: &dyn Fn(u32, u64) -> bool) -> Option<bool> {
    let marker = entry.join(MARKER);
    if !std::fs::symlink_metadata(&marker).ok()?.is_file() {
        return None;
    }
    let (pid, ticks) = crate::integrate::read_pid_file(&std::fs::read_to_string(&marker).ok()?)?;
    Some(runs(pid, ticks))
}

struct Judging<'a> {
    root: &'a Path,
    others: Vec<PathBuf>,
    excludes: Vec<PathBuf>,
    never: Vec<PathBuf>,
    now_ms: i64,
    runs: &'a dyn Fn(u32, u64) -> bool,
    bound: Bound,
    budget: Budget,
    walk: Walk,
}

impl Judging<'_> {
    fn over(&self) -> String {
        format!(
            "the walk of {} ran over its bound ({} entries, {} ms)",
            self.root.display(),
            self.bound.entries,
            self.bound.time.as_millis()
        )
    }

    fn left_out(&self, path: &Path, name: &str) -> bool {
        fixed_name(name)
            || related(path, &self.never)
            || related(path, &self.excludes)
            || self.others.iter().any(|other| other.starts_with(path))
    }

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
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink()
                || self.left_out(&path, &entry.file_name().to_string_lossy())
            {
                continue;
            }
            self.judge(path, &meta, top)?;
        }
        Ok(())
    }

    fn judge(
        &mut self,
        path: PathBuf,
        metadata: &std::fs::Metadata,
        top: bool,
    ) -> Result<(), String> {
        if metadata.is_dir()
            && let Some(claim) = crate::scratch_owner::claim_in(&path)
        {
            return self.record_claimed(path, metadata, claim, true);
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
            for (cpath, cmeta, claim) in self.claims_below(&path)? {
                self.record_claimed(cpath, &cmeta, claim, false)?;
            }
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

    fn record_claimed(
        &mut self,
        path: PathBuf,
        metadata: &std::fs::Metadata,
        claim: crate::scratch_owner::Claim,
        push_unowned: bool,
    ) -> Result<(), String> {
        let bytes = if claim.lease_until_ms > self.now_ms {
            None
        } else {
            let Some(found) = found(&path, metadata, &mut self.budget, None) else {
                return Err(self.over());
            };
            if push_unowned {
                if found.jsonl {
                    return Ok(());
                }
                self.walk.unowned.push(Unowned {
                    path: path.clone(),
                    bytes: found.bytes,
                    reason: Reason::LeaseEnded,
                });
            }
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
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            if let Some(claim) = crate::scratch_owner::claim_in(&path) {
                below.push((path, meta, claim));
            }
        }
        Ok(below)
    }

    fn session_folder(&mut self, entry: &Path) -> Result<bool, String> {
        let now_ms = self.now_ms;
        Ok(self
            .claims_below(entry)?
            .iter()
            .any(|(_, _, claim)| claim.lease_until_ms > now_ms))
    }
}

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
            .filter(|p| p != root)
            .collect(),
        excludes: with_resolved(excludes)
            .into_iter()
            .filter(|p| p != root)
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

pub(super) fn refused_roots(roots: &[PathBuf], excludes: &[PathBuf]) -> Vec<(PathBuf, String)> {
    roots
        .iter()
        .filter_map(|root| refused_root(root, excludes).map(|why| (root.clone(), why)))
        .collect()
}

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
    all.sort_by(|l, r| r.bytes.cmp(&l.bytes).then_with(|| l.path.cmp(&r.path)));
    claimed.sort_by(|l: &Claimed, r: &Claimed| {
        l.claim
            .agent
            .cmp(&r.claim.agent)
            .then_with(|| l.claim.created_ms.cmp(&r.claim.created_ms))
            .then_with(|| l.path.cmp(&r.path))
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
