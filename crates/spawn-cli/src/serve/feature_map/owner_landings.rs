//! Gated owner landings per repo file: what a capability that names no
//! objective has landed ([`owner_file_landings_of`]), attributed from main's
//! first-parent log and cached per source.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

/// One gated owner landing as a repo file saw it: the applied `source.moved`
/// (its `event` and `at_ms`) that answered a gated `spawn mission push`
/// (`request`, with the owner's `reason`), and the `commit` inside that
/// landing's `from..to` window that last touched the file. It is code on
/// the source that passed the gate, never a verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GatedFileLanding {
    pub(super) event: i64,
    pub(super) at_ms: i64,
    pub(super) commit: String,
    pub(super) request: Option<i64>,
    pub(super) reason: Option<String>,
}

/// One applied gated owner landing: main moved `from` -> `to`. `landing`'s
/// commit is `to` until a file inside the window names its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GatedLandingWindow {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) landing: GatedFileLanding,
}

/// One first-parent commit of the source's main and the repo-relative
/// paths it touched (against its first parent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FirstParentCommit {
    pub(super) commit: String,
    pub(super) paths: Vec<String>,
}

/// The owner landing requests read per source (`source_pushes`' limit).
pub(super) const MAX_OWNER_PUSHES_READ: i64 = 500;
/// The first-parent commits of main one git log reads.
const MAX_FIRST_PARENT_COMMITS: usize = 500;
/// The most commits one landing window attributes. A window whose `from` is
/// not reached within it (a rewritten or foreign `from`) attributes its
/// `to` commit only, so old ancestors that never went through that landing
/// are never credited to it.
const MAX_COMMITS_PER_LANDING_WINDOW: usize = 128;
/// The sources whose attribution is kept between reads: `/api/features` is
/// polled every few seconds, and an unchanged landing log costs no git run.
const MAX_GATED_FILE_LANDING_CACHE_ENTRIES: usize = 16;

/// The attribution of one source at its newest applied gated landing.
type GatedFileLandingCacheEntry = ((String, i64), BTreeMap<String, GatedFileLanding>);

/// The per-source attribution cache, keyed by `(source path, newest applied
/// gated landing's event id)`: a new landing changes the key, so a stale
/// entry is never read; the oldest entry goes first past the bound.
static GATED_FILE_LANDING_CACHE: OnceLock<Mutex<Vec<GatedFileLandingCacheEntry>>> = OnceLock::new();

/// Each mission's newest gated owner landing per repo file, for the missions
/// whose mapping names files and whose first source is a local repository
/// on this host. `source_pushes` reads one source's owner landing requests
/// (the store's `source_pushes`), once per source. A source that cannot be
/// read gives no landings: the map stays useful, and those capabilities
/// stay where their objectives put them.
pub(super) fn owner_file_landings_of(
    missions: &[Value],
    source_pushes: impl Fn(&str) -> Option<Value>,
) -> BTreeMap<i64, BTreeMap<String, GatedFileLanding>> {
    let mut by_source: BTreeMap<String, BTreeMap<String, GatedFileLanding>> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for mission in missions {
        let Some(id) = mission["id"].as_i64() else {
            continue;
        };
        if mission["features_file"].as_str().is_none() {
            continue;
        }
        let Some(source) = mission["sources"]
            .as_array()
            .and_then(|sources| sources.first())
            .and_then(Value::as_str)
            .filter(|source| source.starts_with('/') && Path::new(source).exists())
        else {
            continue;
        };
        if !by_source.contains_key(source) {
            let windows = source_pushes(source)
                .map(|pushes| applied_gated_windows(&pushes))
                .unwrap_or_default();
            by_source.insert(source.to_string(), source_file_landings(source, &windows));
        }
        if let Some(landings) = by_source
            .get(source)
            .filter(|landings| !landings.is_empty())
        {
            out.insert(id, landings.clone());
        }
    }
    out
}

/// The applied, gated owner landings of one source's `source_pushes`
/// answer, newest first: each `source.moved` outcome with its `from`, `to`,
/// event, time, request and reason. Pending, refused and ungated pushes are
/// not gated landings.
pub(super) fn applied_gated_windows(pushes: &Value) -> Vec<GatedLandingWindow> {
    let mut windows: Vec<GatedLandingWindow> = pushes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|push| push["state"] == "applied" && push["gated"] == true)
        .filter_map(|push| {
            let outcome = &push["outcome"];
            if outcome["type"] != "source.moved" {
                return None;
            }
            let to = outcome["to"].as_str().filter(|to| !to.is_empty())?;
            let from = outcome["from"].as_str().unwrap_or_default();
            Some(GatedLandingWindow {
                from: from.to_string(),
                to: to.to_string(),
                landing: GatedFileLanding {
                    event: outcome["event_id"].as_i64()?,
                    at_ms: outcome["at_ms"].as_i64()?,
                    commit: to.to_string(),
                    request: push["request"]
                        .as_i64()
                        .or_else(|| outcome["request"].as_i64()),
                    reason: push["reason"]
                        .as_str()
                        .map(str::trim)
                        .filter(|reason| !reason.is_empty())
                        .map(str::to_string),
                },
            })
        })
        .collect();
    windows.sort_by_key(|window| std::cmp::Reverse((window.landing.at_ms, window.landing.event)));
    windows
}

/// `source`'s newest gated landing per repo file, from the cache when its
/// newest landing is unchanged, else from one first-parent git log of main
/// read from the newest landing's `to`.
pub(super) fn source_file_landings(
    source: &str,
    windows: &[GatedLandingWindow],
) -> BTreeMap<String, GatedFileLanding> {
    let Some(newest) = windows.first() else {
        return BTreeMap::new();
    };
    let key = (source.to_string(), newest.landing.event);
    if let Some(landings) = cached_file_landings(&key) {
        return landings;
    }
    // A log that cannot be read attributes nothing and is not kept: the
    // next poll runs git again, so a transient failure heals by itself
    // instead of hiding every owner landing until the next one.
    let Ok(log) = first_parent_log(source, &newest.to) else {
        return BTreeMap::new();
    };
    let landings = attribute_gated_file_landings(&log, windows);
    let cache = GATED_FILE_LANDING_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut entries) = cache.lock() {
        entries.retain(|(seen, _)| seen.0 != key.0);
        if entries.len() >= MAX_GATED_FILE_LANDING_CACHE_ENTRIES {
            entries.remove(0);
        }
        entries.push((key, landings.clone()));
    }
    landings
}

/// The attribution kept for `key` (source path, newest applied gated
/// landing's event id), if a read of that log succeeded.
pub(super) fn cached_file_landings(
    key: &(String, i64),
) -> Option<BTreeMap<String, GatedFileLanding>> {
    let entries = GATED_FILE_LANDING_CACHE.get()?.lock().ok()?;
    entries
        .iter()
        .find(|(seen, _)| seen == key)
        .map(|(_, landings)| landings.clone())
}

/// `git log --first-parent --name-only` of `head` in `source`, at most
/// [`MAX_FIRST_PARENT_COMMITS`] commits, newest first: a landing's merge
/// commit lists what it brought onto main (its diff against the first
/// parent).
pub(super) fn first_parent_log(source: &str, head: &str) -> Result<Vec<FirstParentCommit>, String> {
    let output = crate::sources::controller_git()
        .args([
            "-c",
            "core.quotePath=false",
            "-C",
            source,
            "log",
            "--first-parent",
            "--diff-merges=first-parent",
            "--name-only",
            "--format=COMMIT %H",
            "-n",
            &MAX_FIRST_PARENT_COMMITS.to_string(),
            head,
            "--",
        ])
        .output()
        .map_err(|error| format!("git: {error}"))?;
    if !output.status.success() {
        return Err(format!("git log {head} in {source} failed"));
    }
    Ok(parse_first_parent_log(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// The commits of `git log --name-only --format='COMMIT %H'` output, in its
/// order, each with the paths listed under it.
pub(super) fn parse_first_parent_log(text: &str) -> Vec<FirstParentCommit> {
    let mut commits: Vec<FirstParentCommit> = Vec::new();
    for line in text.lines() {
        if let Some(commit) = line.strip_prefix("COMMIT ") {
            commits.push(FirstParentCommit {
                commit: commit.trim().to_string(),
                paths: Vec::new(),
            });
        } else if let Some(current) = commits.last_mut() {
            let path = line.trim();
            if !path.is_empty() {
                current.paths.push(path.to_string());
            }
        }
    }
    commits
}

/// The newest gated landing of each path touched by a commit inside an
/// applied landing's `(from..to]` window, walking main's first-parent
/// chain down from `to` until `from`. A window whose `to` is not in the log
/// attributes nothing; one whose `from` is not reached within
/// [`MAX_COMMITS_PER_LANDING_WINDOW`] commits attributes its `to` only.
pub(super) fn attribute_gated_file_landings(
    log: &[FirstParentCommit],
    windows: &[GatedLandingWindow],
) -> BTreeMap<String, GatedFileLanding> {
    let at: BTreeMap<&str, usize> = log
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.commit.as_str(), index))
        .collect();
    let mut newest: BTreeMap<String, GatedFileLanding> = BTreeMap::new();
    for window in windows {
        let Some(&start) = at.get(window.to.as_str()) else {
            continue;
        };
        let walked: Vec<&FirstParentCommit> = log[start..]
            .iter()
            .take(MAX_COMMITS_PER_LANDING_WINDOW)
            .take_while(|entry| entry.commit != window.from)
            .collect();
        let reached_from = log[start..]
            .iter()
            .take(MAX_COMMITS_PER_LANDING_WINDOW + 1)
            .any(|entry| entry.commit == window.from);
        let inside: &[&FirstParentCommit] = if reached_from {
            &walked
        } else {
            &walked[..walked.len().min(1)]
        };
        // Newest commit first: the first commit inside the window to touch
        // a path is the one this landing credits it to.
        for entry in inside {
            for path in &entry.paths {
                let landing = GatedFileLanding {
                    commit: entry.commit.clone(),
                    ..window.landing.clone()
                };
                let newer = newest
                    .get(path)
                    .is_none_or(|seen| (landing.at_ms, landing.event) > (seen.at_ms, seen.event));
                if newer {
                    newest.insert(path.clone(), landing);
                }
            }
        }
    }
    newest
}

/// Documentation only: a doc tree, Markdown or plain text. A capability
/// whose files are all documentation has nothing a landing could ship.
pub(super) fn is_documentation_only_path(path: &str) -> bool {
    path.starts_with("docs/")
        || Path::new(path)
            .extension()
            .is_some_and(|extension| extension == "md" || extension == "txt")
}
