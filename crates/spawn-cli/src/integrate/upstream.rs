//! GitHub `origin/main` Single Source of Truth (SSOT) read/write loop.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;
use zeroize::Zeroizing;

use super::landing::{
    LANDING_IDENTITY, Landing, TITLE_CHARS, commit_landing, commit_landing_with_identity, cut,
    finish_landing, is_own_landing, judged_again, landing_message, own_landing_task,
    record_own_landing, report_summary, short_commit, strip_handoff_from_git_tree,
};
use super::remote::{
    GRAFT_CONFIG_ENV, GraftRepoMode, graft_change_id, load_graft_config, loopback_get_json,
    loopback_post_json, parse_graft_repo_slug, validate_repo_slug,
};
use super::{
    Judge, MissionState, Task, bound, git_in, git_is_ancestor, inputs, parse_gated_missions,
    source_head,
};
use crate::sources::{self, StrErr as _};

const DEFAULT_SYNC_SECS: u64 = 60;
const PR_JSON_FIELDS: &str = "url,state,mergeCommit,statusCheckRollup";
type PrCache = Mutex<HashMap<(i64, String), (String, Instant)>>;
pub(super) type LandCtx<'a> = (&'a Arc<PostgresStore>, &'a Path, &'a Path, &'a str);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UpstreamPolicy {
    LocalOnly {},
    GitHubSingleTruth {
        remote_url: String,
        repo_slug: String,
        branch: String,
        write_mode: UpstreamWriteMode,
    },
    GraftPrimary {
        graft_url: String,
        repo_slug: String,
        branch: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UpstreamWriteMode {
    PullRequestAutoMerge {},
    PullRequestManual {},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UpstreamSyncOutcome {
    Unchanged {},
    Advanced {
        from: String,
        to: String,
        archived_diverged: Option<String>,
    },
    SkippedBusy {},
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum UpstreamPrStatus {
    Open { url: String },
    Merged { sha: String, url: String },
    ChecksFailed { url: String, summary: String },
    Closed { url: String },
}

#[derive(Default)]
pub(super) struct UpstreamState {
    last_sync: HashMap<String, Instant>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct GitHubRepoConfig {
    pub(super) auto_merge: Option<bool>,
    pub(super) clean_pr: bool,
    pub(super) branch_prefix: Option<String>,
    pub(super) prune_top_tree: Option<String>,
    pub(super) keep_in_pruned_tree: Option<String>,
    pub(super) author_name: Option<String>,
    pub(super) author_email: Option<String>,
}

impl GitHubRepoConfig {
    pub(super) fn load(source: &str) -> Self {
        let get = |key: &str| {
            git_in(source, &["config", "--get", key])
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let auto_merge = get("spawn.upstream.autoMerge").and_then(|v| parse_git_bool(&v));
        let clean_pr = get("spawn.upstream.cleanPr")
            .and_then(|v| parse_git_bool(&v))
            .unwrap_or(false);
        let branch_prefix = get("spawn.upstream.branchPrefix").filter(|p| valid_branch_prefix(p));
        let prune_top_tree = get("spawn.upstream.pruneTopTree").filter(|p| valid_top_dir(p));
        let keep_in_pruned_tree = prune_top_tree.as_deref().and_then(|dir| {
            get("spawn.upstream.keepInPrunedTree").filter(|k| valid_keep_path(dir, k))
        });
        Self {
            auto_merge,
            clean_pr,
            branch_prefix,
            prune_top_tree,
            keep_in_pruned_tree,
            author_name: get("user.name"),
            author_email: get("user.email"),
        }
    }

    pub(super) fn pr_branch(&self, task_id: i64, cand: &str) -> String {
        let short = &cand[..cand.len().min(8)];
        match self.branch_prefix.as_deref() {
            Some(prefix) => format!("{prefix}{short}"),
            None => format!("spawn/task-{task_id}-{short}"),
        }
    }

    fn identity(&self) -> (&str, &str) {
        match (self.author_name.as_deref(), self.author_email.as_deref()) {
            (Some(n), Some(e)) => (n, e),
            _ => LANDING_IDENTITY,
        }
    }
}

fn parse_git_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn valid_top_dir(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.bytes().any(|b| b.is_ascii_control())
}

fn valid_keep_path(top_dir: &str, rel: &str) -> bool {
    rel.strip_prefix(top_dir)
        .and_then(|r| r.strip_prefix('/'))
        .is_some_and(valid_top_dir)
}

fn valid_branch_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && !prefix.starts_with('/')
        && !prefix.contains("..")
        && !prefix.contains("//")
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
}

impl UpstreamPolicy {
    pub(super) fn detect(source: &str) -> Self {
        let sync = crate::config::env_value("SPAWN_UPSTREAM_SYNC");
        let repo_cfg = GitHubRepoConfig::load(source);
        let auto = match repo_cfg.auto_merge {
            Some(true) => Some("1".to_string()),
            Some(false) => Some("0".to_string()),
            None => crate::config::env_value("SPAWN_UPSTREAM_AUTO_MERGE"),
        };
        let graft = crate::config::env_value(GRAFT_CONFIG_ENV);
        let url = git_in(source, &["config", "--get", "remote.origin.url"]).ok();
        Self::detect_with_graft(
            url.as_deref(),
            sync.as_deref(),
            auto.as_deref(),
            graft.as_deref(),
        )
    }

    #[cfg(test)]
    pub(super) fn detect_from(
        origin: Option<&str>,
        sync: Option<&str>,
        auto: Option<&str>,
    ) -> Self {
        Self::detect_with_graft(origin, sync, auto, None)
    }

    pub(super) fn detect_with_graft(
        origin: Option<&str>,
        sync: Option<&str>,
        auto: Option<&str>,
        graft: Option<&str>,
    ) -> Self {
        if sync.map(str::trim) == Some("0") {
            return Self::LocalOnly {};
        }
        if let Some(cfg_path) = graft.map(str::trim).filter(|g| !g.is_empty()) {
            let cfg = match load_graft_config(cfg_path) {
                Ok(c) => c,
                Err(why) => {
                    eprintln!(
                        "integrate: WARNING invalid {GRAFT_CONFIG_ENV} ({cfg_path:?}): {why} — falling back to LocalOnly"
                    );
                    return Self::LocalOnly {};
                }
            };
            if let Some(raw_origin) = origin
                && let Ok((owner, repo)) = parse_graft_repo_slug(raw_origin)
            {
                let mode = cfg.mode_for(&owner, &repo);
                let direct_graft_origin = origin_points_to_graft(raw_origin, &cfg.url);
                if matches!(mode, GraftRepoMode::Primary {})
                    || (direct_graft_origin && !matches!(mode, GraftRepoMode::Off {}))
                {
                    return Self::GraftPrimary {
                        graft_url: cfg.url,
                        repo_slug: format!("{owner}/{repo}"),
                        branch: "main".into(),
                    };
                }
            }
        }
        let Some(url) = origin.map(str::trim).filter(|u| !u.is_empty()) else {
            return Self::LocalOnly {};
        };
        let Some(repo_slug) = parse_github_slug(url) else {
            return Self::LocalOnly {};
        };
        let write_mode = match auto.map(str::trim) {
            Some("0") => UpstreamWriteMode::PullRequestManual {},
            _ => UpstreamWriteMode::PullRequestAutoMerge {},
        };
        Self::GitHubSingleTruth {
            remote_url: url.into(),
            repo_slug,
            branch: "main".into(),
            write_mode,
        }
    }
}

fn origin_points_to_graft(origin: &str, graft_url: &str) -> bool {
    let base = graft_url.trim().trim_end_matches('/');
    !base.is_empty()
        && origin
            .trim()
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub(super) fn parse_github_slug(url: &str) -> Option<String> {
    let u = url.trim().trim_end_matches('/');
    let rest = u
        .strip_prefix("https://github.com/")
        .or_else(|| u.strip_prefix("git@github.com:"))?;
    validate_repo_slug(rest)
        .ok()
        .map(|(o, r)| format!("{o}/{r}"))
}

fn sync_interval() -> Duration {
    let env = crate::config::env_value("SPAWN_UPSTREAM_SYNC_INTERVAL_SECS");
    let secs = env.and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0);
    Duration::from_secs(secs.unwrap_or(DEFAULT_SYNC_SECS))
}

fn pr_cache() -> &'static PrCache {
    static CACHE: OnceLock<PrCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn set_pr_cache(key: (i64, String), url: Option<&str>) {
    let Ok(mut g) = pr_cache().lock() else { return };
    if let Some(u) = url {
        g.insert(key, (u.into(), Instant::now()));
    } else {
        g.remove(&key);
    }
}

pub(super) fn sync_upstream_sources(
    store: &Arc<PostgresStore>,
    root: &Path,
    busy: &HashSet<String>,
    state: &mut UpstreamState,
) {
    let Ok(missions) = store.gated_missions().se().and_then(parse_gated_missions) else {
        return;
    };
    let mut by_src: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for m in &missions {
        if matches!(m.state, MissionState::Open | MissionState::Active)
            && let Some(src) = m.source.as_deref()
        {
            by_src.entry(src.into()).or_default().push(m.gate.clone());
        }
    }
    let interval = sync_interval();
    for (src, gates) in by_src {
        let policy = UpstreamPolicy::detect(&src);
        let branch = match &policy {
            UpstreamPolicy::GitHubSingleTruth { branch, .. }
            | UpstreamPolicy::GraftPrimary { branch, .. } => branch.clone(),
            UpstreamPolicy::LocalOnly {} => continue,
        };
        let last = state.last_sync.get(&src);
        if last.is_some_and(|t| t.elapsed() < interval) {
            continue;
        }
        let out = if busy.contains(&src) || matches!(store.active_hold(&src), Ok(Some(_))) {
            UpstreamSyncOutcome::SkippedBusy {}
        } else {
            state.last_sync.insert(src.clone(), Instant::now());
            sync_one(store, root, &src, &branch, &policy, &gates)
        };
        if let UpstreamSyncOutcome::Failed(e) = out {
            eprintln!("integrate: upstream sync {src}: {e}");
        }
    }
}

fn sync_one(
    store: &Arc<PostgresStore>,
    root: &Path,
    src: &str,
    br: &str,
    policy: &UpstreamPolicy,
    gates: &[String],
) -> UpstreamSyncOutcome {
    let prev_upstream = git_in(
        src,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/spawn-upstream/{br}"),
        ],
    )
    .ok();
    let main_reanchored = std::cell::Cell::new(false);
    let out = match policy {
        UpstreamPolicy::GraftPrimary {
            graft_url,
            repo_slug,
            ..
        } => {
            let tok = match load_graft_token() {
                Ok(t) => t,
                Err(e) => return UpstreamSyncOutcome::Failed(e),
            };
            let git_url = format!("{graft_url}/{repo_slug}.git");
            sync_bare_from_graft(src, &git_url, br, tok.as_deref().map(String::as_str))
        }
        UpstreamPolicy::GitHubSingleTruth { .. } => sync_bare_repo(src, br),
        UpstreamPolicy::LocalOnly {} => return UpstreamSyncOutcome::Unchanged {},
    };
    let UpstreamSyncOutcome::Advanced {
        ref from,
        ref to,
        ref archived_diverged,
    } = out
    else {
        return out;
    };
    let step = || -> Result<(), String> {
        let mirror = sources::ensure_mirror(root, Some(src)).se()?;
        sources::refresh(&mirror, src).se()?;
        if archived_diverged.is_some() {
            // Import the new upstream line's snapshots first, then atomically retire &
            // re-anchor `main` at `to` in one PG transaction so a follow-up import failure
            // never leaves `spawn_refs.main` absent.
            import_d6(store, root, &mirror, "upstream sync")?;
            let ws = sources::open_workspace_store_readonly(&mirror, root, store)?;
            let d6 = ws.d6_workspace();
            let resync =
                super::landing::resync_d6_main_atomic(store, d6, to, "upstream sync diverged");
            if resync.is_err()
                && d6
                    .main_snapshot()
                    .ok()
                    .flatten()
                    .is_some_and(|snap| snap.git_oid.to_hex() == *to)
            {
                main_reanchored.set(true);
            }
            resync?;
            main_reanchored.set(true);
        }
        import_d6(store, root, &mirror, "upstream sync")?;
        let (sf, st) = (short_commit(from), short_commit(to));
        let note = archived_diverged
            .as_deref()
            .map_or(String::new(), |r| format!(" (archived {r})"));
        if is_own_landing(Some(store), src, &mirror, to) {
            println!(
                "integrate: upstream {src} {sf} -> {st}{note} (own landing; skipping source.moved)"
            );
            return Ok(());
        }
        let rec = json!({"type": "source.moved", "source": src, "from": from, "to": to, "by": "upstream"});
        let ev = store.integrator_record(&rec).se()?;
        println!("integrate: upstream {src} {sf} -> {st}{note}");
        for line in crate::drift::main_moved(store, src, (from, to), ev, None) {
            println!("integrate: {line}");
        }
        Ok(())
    };
    if let Err(e) = commit_sync_step(
        src,
        br,
        (from, to),
        prev_upstream.as_deref(),
        &main_reanchored,
        step,
    ) {
        return UpstreamSyncOutcome::Failed(e);
    }
    refresh_controllers(src, to, gates);
    out
}

fn commit_sync_step(
    src: &str,
    br: &str,
    (from, to): (&str, &str),
    prev_upstream: Option<&str>,
    main_reanchored: &std::cell::Cell<bool>,
    step: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if let Err(e) = step() {
        if main_reanchored.get() {
            eprintln!("integrate: keeping source head {br} at {to} after D6 main re-anchored: {e}");
            return Err(format!(
                "{e} (D6 main re-anchored at {}; keeping source head without split rollback)",
                short_commit(to)
            ));
        }
        let head = format!("refs/heads/{br}");
        if let Err(rb) = git_in(src, &["update-ref", &head, from, to]) {
            eprintln!("integrate: rollback {head} {to} -> {from} failed: {rb}");
        }
        let uref = format!("refs/spawn-upstream/{br}");
        let current = git_in(src, &["rev-parse", "--verify", "--quiet", &uref]).ok();
        if current.as_deref() != prev_upstream {
            let restored = match (prev_upstream, current.as_deref()) {
                (Some(prev), Some(cur)) => git_in(src, &["update-ref", &uref, prev, cur]),
                (None, Some(cur)) => git_in(src, &["update-ref", "-d", &uref, cur]),
                _ => Ok(String::new()),
            };
            if let Err(rb) = restored {
                eprintln!(
                    "integrate: rollback {uref} to {} failed: {rb}",
                    prev_upstream.unwrap_or("<absent>")
                );
            }
        }
        return Err(e);
    }
    Ok(())
}

pub(super) fn sync_bare_repo(source: &str, branch: &str) -> UpstreamSyncOutcome {
    let cfg = GitHubRepoConfig::load(source);
    if let Some(prune_dir) = cfg.prune_top_tree.as_deref() {
        return sync_bare_pruned(source, branch, prune_dir, &cfg);
    }
    sync_bare_from_target(source, "origin", "refs/remotes/origin", branch, None)
}

fn git_mktree_missing(dir: &str, input: &str) -> Result<String, String> {
    let mut child = crate::sources::controller_git()
        .arg("--git-dir")
        .arg(dir)
        .args(["mktree", "--missing"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn git mktree: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .map_err(|e| format!("write git mktree stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait git mktree: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git mktree --missing failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn rewrite_top_tree_entry(
    dir: &str,
    base_tree_rev: &str,
    entry_name: &str,
    replacement_line: Option<&str>,
) -> Result<String, String> {
    let listing = git_in(dir, &["ls-tree", base_tree_rev])?;
    let mut out = String::new();
    let mut replaced = false;
    for line in listing.lines() {
        let Some((_, name)) = line.split_once('\t') else {
            continue;
        };
        if name == entry_name {
            replaced = true;
            if let Some(rep) = replacement_line {
                out.push_str(rep.trim_end_matches('\n'));
                out.push('\n');
            }
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !replaced && let Some(rep) = replacement_line {
        out.push_str(rep.trim_end_matches('\n'));
        out.push('\n');
    }
    git_mktree_missing(dir, &out)
}

fn hydrate_thin_commit_blobs(source: &str, commit: &str) -> Result<(), String> {
    let status = crate::sources::controller_git()
        .arg("--git-dir")
        .arg(source)
        .args(["archive", "--format=tar", commit])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("run git archive: {e}"))?;
    if !status.status.success() {
        return Err(format!(
            "hydrate thin blobs (git archive): {}",
            String::from_utf8_lossy(&status.stderr).trim()
        ));
    }
    Ok(())
}

fn sync_bare_pruned(
    source: &str,
    branch: &str,
    prune_dir: &str,
    cfg: &GitHubRepoConfig,
) -> UpstreamSyncOutcome {
    let run = || -> Result<UpstreamSyncOutcome, String> {
        let head = format!("refs/heads/{branch}");
        let rref = format!("refs/remotes/origin/{branch}");
        let uref = format!("refs/spawn-upstream/{branch}");
        let local = git_in(source, &["rev-parse", "--verify", "--quiet", &head])?;
        let old_upstream = git_in(source, &["rev-parse", "--verify", "--quiet", &uref]).ok();
        let spec = format!("+{head}:{rref}");
        reject_local_network_config(source)?;
        git_in(source, &["fetch", "--prune", "origin", &spec])?;
        let remote_oid = git_in(source, &["rev-parse", "--verify", "--quiet", &rref])?;
        let replacement = match cfg.keep_in_pruned_tree.as_deref() {
            Some(keep) => {
                let keep_file = keep.rsplit_once('/').map_or(keep, |(_, f)| f);
                if let Ok(blob_oid) = git_in(
                    source,
                    &["rev-parse", "--verify", &format!("{remote_oid}:{keep}")],
                ) {
                    let sub_tree = git_mktree_missing(
                        source,
                        &format!("100644 blob {blob_oid}\t{keep_file}\n"),
                    )?;
                    Some(format!("040000 tree {sub_tree}\t{prune_dir}"))
                } else {
                    None
                }
            }
            None => None,
        };
        let thin_tree =
            rewrite_top_tree_entry(source, &remote_oid, prune_dir, replacement.as_deref())?;
        let head_tree = git_in(
            source,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{head}^{{tree}}"),
            ],
        )
        .ok();
        if old_upstream.as_deref() == Some(remote_oid.as_str())
            && head_tree.as_deref() == Some(thin_tree.as_str())
        {
            return Ok(UpstreamSyncOutcome::Unchanged {});
        }
        let ff_upstream = old_upstream
            .as_deref()
            .is_some_and(|old| git_is_ancestor(source, old, &remote_oid));
        let msg = format!("Sync upstream {branch} ({})", short_commit(&remote_oid));
        let (thin_commit, archived_diverged) = if ff_upstream {
            let c = commit_landing_with_identity(
                source,
                cfg.identity(),
                None,
                &[&thin_tree, "-p", &local, "-m", &msg],
            )?;
            (c, None)
        } else {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let s8 = &local[..local.len().min(8)];
            let arch = format!("refs/spawn-archive/diverged-{secs}-{s8}");
            git_in(source, &["update-ref", &arch, &local])?;
            let c = commit_landing_with_identity(
                source,
                cfg.identity(),
                None,
                &[&thin_tree, "-m", &msg],
            )?;
            (c, Some(arch))
        };
        hydrate_thin_commit_blobs(source, &thin_commit)?;
        update_refs_transaction(
            source,
            &[
                (&head, &thin_commit, Some(local.as_str())),
                (&uref, &remote_oid, old_upstream.as_deref()),
            ],
        )?;
        Ok(UpstreamSyncOutcome::Advanced {
            from: local,
            to: thin_commit,
            archived_diverged,
        })
    };
    run().unwrap_or_else(UpstreamSyncOutcome::Failed)
}

fn update_refs_transaction(
    source: &str,
    updates: &[(&str, &str, Option<&str>)],
) -> Result<(), String> {
    let mut input = String::from("start\n");
    for (name, new, old) in updates {
        match old {
            Some(old) => {
                let _ = writeln!(input, "update {name} {new} {old}");
            }
            None => {
                let _ = writeln!(input, "update {name} {new}");
            }
        }
    }
    input.push_str("commit\n");
    let mut child = crate::sources::controller_git()
        .arg("--git-dir")
        .arg(source)
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn git update-ref: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(input.as_bytes())
            .map_err(|e| format!("write git update-ref stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait git update-ref: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git update-ref transaction failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

pub(super) fn sync_bare_from_graft(
    source: &str,
    graft_git_url: &str,
    branch: &str,
    token: Option<&str>,
) -> UpstreamSyncOutcome {
    sync_bare_from_target(source, graft_git_url, "refs/remotes/graft", branch, token)
}

fn sync_bare_from_target(
    source: &str,
    remote: &str,
    ref_prefix: &str,
    branch: &str,
    token: Option<&str>,
) -> UpstreamSyncOutcome {
    let run = || -> Result<UpstreamSyncOutcome, String> {
        let head = format!("refs/heads/{branch}");
        let rref = format!("{ref_prefix}/{branch}");
        let local = git_in(source, &["rev-parse", "--verify", "--quiet", &head])?;
        let spec = format!("+{head}:{rref}");
        if ref_prefix == "refs/remotes/graft" {
            git_in_with_bearer(source, &["fetch", "--quiet", remote, &spec], token)?;
        } else {
            reject_local_network_config(source)?;
            git_in(source, &["fetch", "--prune", remote, &spec])?;
        }
        let remote_oid = git_in(source, &["rev-parse", "--verify", "--quiet", &rref])?;
        if remote_oid == local {
            return Ok(UpstreamSyncOutcome::Unchanged {});
        }
        let archived_diverged = if git_is_ancestor(source, &local, &remote_oid) {
            None
        } else {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let s8 = &local[..local.len().min(8)];
            let arch = format!("refs/spawn-archive/diverged-{secs}-{s8}");
            git_in(source, &["update-ref", &arch, &local])?;
            Some(arch)
        };
        git_in(source, &["update-ref", &head, &remote_oid, &local])?;
        Ok(UpstreamSyncOutcome::Advanced {
            from: local,
            to: remote_oid,
            archived_diverged,
        })
    };
    run().unwrap_or_else(UpstreamSyncOutcome::Failed)
}

fn import_d6(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    why: &str,
) -> Result<(), String> {
    let ws = sources::open_workspace_store_readonly(mirror, root, store)?;
    let _hold = sources::hold_safe_mirror(mirror).se()?;
    Judge::import_bare_d6(ws.d6_workspace(), mirror, why)
        .map(|_| ())
        .se()
}

fn resolve_controller_targets(
    live_override: Option<&str>,
    fallback_live: &Path,
    gates: &[String],
) -> (PathBuf, BTreeSet<String>) {
    let live = live_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| fallback_live.to_path_buf(), PathBuf::from);
    let dir = live.join("controllers");
    let mut names = BTreeSet::new();
    for g in gates {
        if let Ok(rel) = Path::new(g).strip_prefix(&dir)
            && let Some(n) = rel.components().next().and_then(|c| c.as_os_str().to_str())
            && !n.is_empty()
            && n.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            names.insert(n.to_string());
        }
    }
    (live, names)
}

fn default_live_dir() -> PathBuf {
    if let Some(dir) = crate::config::env_value("SPAWN_RSI_DIR") {
        return PathBuf::from(dir);
    }
    crate::config::env_value("HOME").map_or_else(
        || PathBuf::from(".local/share/spawn-rsi"),
        |h| PathBuf::from(h).join(".local/share/spawn-rsi"),
    )
}

fn refresh_controllers(source: &str, commit: &str, gates: &[String]) {
    let live_env = crate::config::env_value("SPAWN_LIVE");
    let fallback = default_live_dir();
    let (live, names) = resolve_controller_targets(live_env.as_deref(), &fallback, gates);
    if names.is_empty() {
        return;
    }
    let dir = live.join("controllers");
    for name in &names {
        let own = dir.join(name).join("deploy/controller.sh");
        let script = if own.is_file() {
            own
        } else {
            dir.join("spawn/deploy/controller.sh")
        };
        if !script.is_file() {
            continue;
        }
        let mut cmd = Command::new("bash");
        cmd.arg(&script)
            .args(["update", name.as_str(), source, commit])
            .env("SPAWN_LIVE", &live);
        if crate::config::env_value("SPAWN_BIN").is_none()
            && let Ok(exe) = std::env::current_exe()
        {
            cmd.env("SPAWN_BIN", std::fs::canonicalize(&exe).unwrap_or(exe));
        }
        let sc = short_commit(commit);
        match cmd.output() {
            Ok(o) if o.status.success() => println!("integrate: controller {name} -> {sc}"),
            Ok(o) => eprintln!(
                "integrate: controller {name}: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => eprintln!("integrate: controller {name}: {e}"),
        }
    }
}

pub(super) fn land_upstream(
    ctx: LandCtx<'_>,
    task: &Task,
    (base, cand): (&str, &str),
    policy: &UpstreamPolicy,
) -> Result<Landing, String> {
    let (store, root, mirror, source) = ctx;
    if let UpstreamPolicy::GraftPrimary {
        graft_url,
        repo_slug,
        branch,
    } = policy
    {
        return land_graft_primary(ctx, task, (base, cand), (graft_url, repo_slug, branch));
    }
    let UpstreamPolicy::GitHubSingleTruth {
        remote_url,
        repo_slug,
        branch,
        write_mode,
    } = policy
    else {
        return Err("land_upstream requires GitHubSingleTruth or GraftPrimary".into());
    };
    let repo_cfg = GitHubRepoConfig::load(source);
    let head = repo_cfg.pr_branch(task.id, cand);
    let key = (task.id, cand.to_string());
    if let Ok(g) = pr_cache().lock()
        && let Some((u, at)) = g.get(&key)
        && at.elapsed() < sync_interval()
    {
        return Ok(Landing::PendingUpstreamPr { url: u.clone() });
    }
    let args = ["--head", &head, "--state", "all", "--json", PR_JSON_FIELDS];
    let raw = gh_pr(repo_slug, "list", &args)?;
    match parse_pr_status(&raw)? {
        None => open_pr(
            ctx,
            task,
            (base, cand, &head),
            (remote_url, repo_slug, branch, *write_mode),
            &repo_cfg,
        ),
        Some(UpstreamPrStatus::Open { url }) => {
            set_pr_cache(key, Some(&url));
            Ok(Landing::PendingUpstreamPr { url })
        }
        Some(UpstreamPrStatus::Merged { sha, url }) => {
            set_pr_cache(key, None);
            record_own_landing(source, &sha, task.id);
            if let UpstreamSyncOutcome::Failed(e) = sync_bare_repo(source, branch) {
                return Err(format!("sync merged PR {url} into {source}: {e}"));
            }
            sources::refresh(mirror, source).se()?;
            let (_, landed_tip) = source_head(source)?;
            record_own_landing(source, &landed_tip, task.id);
            import_d6(store, root, mirror, "upstream pr merged")?;
            let short = short_commit(&sha);
            println!("integrate: task {} PR {url} merged as {short}", task.id);
            let done = (true, true);
            finish_landing(store, root, mirror, source, task, (base, &landed_tip), done)
                .map_err(|error| error.to_string())
        }
        Some(UpstreamPrStatus::ChecksFailed { url, summary }) => {
            set_pr_cache(key, None);
            let why = format!("upstream PR {url} checks failed: {summary}");
            reject_landing(store, task, (base, cand), Some(&url), &why)
        }
        Some(UpstreamPrStatus::Closed { url }) => {
            set_pr_cache(key, None);
            let why = format!("upstream PR {url} was closed without merging");
            reject_landing(store, task, (base, cand), Some(&url), &why)
        }
    }
}

pub(super) fn clean_pr_message(task: &Task) -> String {
    let first = task
        .brief
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let raw_subject = match task.objective {
        Some(obj) => first
            .strip_prefix(&format!("Objective {obj}:"))
            .map_or(first, str::trim),
        None => first,
    };
    let subject = cut(raw_subject, TITLE_CHARS);
    let title = if subject.is_empty() {
        "Update".to_string()
    } else {
        subject.to_string()
    };
    let summary = sanitize_pr_body(&report_summary(task.report.as_deref().unwrap_or_default()));
    if summary.is_empty() {
        title
    } else {
        format!("{title}\n\n{summary}")
    }
}

fn sanitize_pr_body(raw: &str) -> String {
    let base = sanitize_graft_message(raw);
    let mut kept = Vec::new();
    for line in base.lines() {
        let lower = line.trim_start().to_ascii_lowercase();
        let is_spawn_trailer = lower.starts_with("spawn-task:")
            || lower.starts_with("spawn-objective:")
            || lower.starts_with("spawn-head:")
            || lower.starts_with("spawn-change:");
        if !is_spawn_trailer {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    kept.join("\n")
}

pub(super) fn prepare_pr_commit(
    mirror: &Path,
    source: &str,
    branch: &str,
    (base, cand): (&str, &str),
    message: &str,
    cfg: &GitHubRepoConfig,
) -> Result<(String, bool), String> {
    if !cfg.clean_pr && cfg.prune_top_tree.is_none() {
        return Ok((cand.to_string(), false));
    }
    let mpath = mirror.to_string_lossy();
    let cand_tree = git_in(&mpath, &["rev-parse", &format!("{cand}^{{tree}}")])?;
    let clean_tree = strip_handoff_from_git_tree(&mpath, base, &cand_tree)?;
    let msg = sanitize_pr_body(message);
    let body = if msg.is_empty() {
        "Update"
    } else {
        msg.as_str()
    };
    let ts = git_in(&mpath, &["show", "-s", "--format=%ct", cand])?;
    let date = format!("{ts} +0000");
    let Some(prune_dir) = cfg.prune_top_tree.as_deref() else {
        let oid = commit_landing_with_identity(
            &mpath,
            cfg.identity(),
            Some(&date),
            &[&clean_tree, "-p", base, "-m", body],
        )?;
        return Ok((oid, false));
    };
    let uref = format!("refs/spawn-upstream/{branch}");
    let upstream_main = git_in(source, &["rev-parse", "--verify", "--quiet", &uref])?;
    let staged = commit_landing_with_identity(
        &mpath,
        cfg.identity(),
        Some(&date),
        &[&clean_tree, "-p", base, "-m", body],
    )?;
    let stage_ref = "refs/spawn-staging/pr";
    crate::sources::reject_local_push_hooks(source)?;
    git_in(
        &mpath,
        &[
            "push",
            "--no-verify",
            "--quiet",
            "--force",
            "--",
            source,
            &format!("{staged}:{stage_ref}"),
        ],
    )?;
    let orig_entry = git_in(source, &["ls-tree", &upstream_main, "--", prune_dir])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let reattached = rewrite_top_tree_entry(source, &clean_tree, prune_dir, orig_entry.as_deref());
    let _ = git_in(source, &["update-ref", "-d", stage_ref]);
    let pr_oid = commit_landing_with_identity(
        source,
        cfg.identity(),
        Some(&date),
        &[&reattached?, "-p", &upstream_main, "-m", body],
    )?;
    Ok((pr_oid, true))
}

fn open_pr(
    (store, _, mirror, source): LandCtx<'_>,
    task: &Task,
    (base, cand, head): (&str, &str, &str),
    (remote_url, slug, branch, mode): (&str, &str, &str, UpstreamWriteMode),
    cfg: &GitHubRepoConfig,
) -> Result<Landing, String> {
    let (src_br, before) = source_head(source)?;
    if before != base {
        let tid = task.id;
        println!("integrate: task {tid}: {src_br} moved to {before}; judging again");
        return judged_again(store, task, (base, cand), None);
    }
    let msg = if cfg.clean_pr {
        clean_pr_message(task)
    } else {
        landing_message(task, cand)
    };
    let hold = sources::hold_safe_mirror(mirror).se()?;
    let (push_oid, push_from_source) =
        prepare_pr_commit(mirror, source, branch, (base, cand), &msg, cfg)?;
    let spec = format!("{push_oid}:refs/heads/{head}");
    let mpath = mirror.to_string_lossy();
    let push_dir = if push_from_source {
        source
    } else {
        mpath.as_ref()
    };
    reject_local_network_config(push_dir)?;
    git_in(
        push_dir,
        &["push", "--no-verify", "--quiet", "--", remote_url, &spec],
    )?;
    drop(hold);
    let (title, body) = msg.split_once("\n\n").unwrap_or((msg.as_str(), ""));
    let args = [
        "--base", branch, "--head", head, "--title", title, "--body", body,
    ];
    let out = gh_pr(slug, "create", &args)?;
    let url = out
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| format!("gh pr create empty output for task {}", task.id))?
        .to_string();
    if matches!(mode, UpstreamWriteMode::PullRequestAutoMerge {}) {
        let margs = [&*url, "--auto", "--squash", "--delete-branch"];
        if let Err(e) = gh_pr(slug, "merge", &margs) {
            eprintln!("integrate: task {}: gh pr merge --auto {url}: {e}", task.id);
        }
    }
    let rec = json!({"type": "task.pr_opened", "id": task.id, "url": url, "branch": head, "candidate": cand});
    store.integrator_record(&bound(&rec)).se()?;
    set_pr_cache((task.id, cand.into()), Some(&url));
    println!("integrate: task {} opened PR {url} ({head})", task.id);
    Ok(Landing::PendingUpstreamPr { url })
}

fn reject_landing_record(
    task_id: i64,
    revisions: i32,
    (base, cand): (&str, &str),
    pr_url: Option<&str>,
    reason: &str,
) -> Value {
    let mut rec = json!({
        "type": "task.gated", "id": task_id, "verdict": "rejected", "revision": revisions,
        "inputs": inputs::known(Some(base), Some(cand)), "reason": reason, "note": reason,
    });
    if let Some(url) = pr_url {
        rec["pr_url"] = json!(url);
    }
    rec
}

fn reject_landing(
    store: &PostgresStore,
    task: &Task,
    (base, cand): (&str, &str),
    pr_url: Option<&str>,
    reason: &str,
) -> Result<Landing, String> {
    println!("integrate: task {}: {reason}", task.id);
    let rec = reject_landing_record(task.id, task.revisions, (base, cand), pr_url, reason);
    store.integrator_record(&bound(&rec)).se()?;
    Ok(Landing::Gone)
}

fn gh_pr(slug: &str, sub: &str, extra: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("gh");
    cmd.args(["pr", sub, "-R", slug]).args(extra);
    let out = cmd.output().map_err(|e| format!("run gh: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("gh pr {sub}: {}", err.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub(super) fn parse_pr_status(json_text: &str) -> Result<Option<UpstreamPrStatus>, String> {
    let list: Vec<Value> =
        serde_json::from_str(json_text).map_err(|e| format!("gh pr JSON: {e}"))?;
    let by = |w: &str| {
        list.iter().find(|p| {
            p["state"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(w))
        })
    };
    let Some(pr) = by("MERGED").or_else(|| by("OPEN")).or_else(|| list.first()) else {
        return Ok(None);
    };
    let url = pr["url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("PR missing url")?
        .to_string();
    let st = pr["state"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_uppercase();
    match st.as_str() {
        "MERGED" => {
            let oid = pr["mergeCommit"]["oid"].as_str().filter(|s| !s.is_empty());
            let sha = oid
                .ok_or_else(|| format!("merged PR {url} missing mergeCommit.oid"))?
                .into();
            Ok(Some(UpstreamPrStatus::Merged { sha, url }))
        }
        "CLOSED" => Ok(Some(UpstreamPrStatus::Closed { url })),
        "OPEN" => {
            let mut failed = Vec::new();
            for c in pr["statusCheckRollup"].as_array().into_iter().flatten() {
                let conc = c["conclusion"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                let cst = c["state"].as_str().unwrap_or_default().to_ascii_uppercase();
                let bad = match (conc.as_str(), cst.as_str()) {
                    (
                        "FAILURE" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED"
                        | "STARTUP_FAILURE",
                        _,
                    ) => conc,
                    (_, "FAILURE" | "ERROR") => cst,
                    _ => continue,
                };
                let name = c["name"]
                    .as_str()
                    .or_else(|| c["context"].as_str())
                    .unwrap_or("check");
                failed.push(format!("{name}={bad}"));
            }
            if failed.is_empty() {
                Ok(Some(UpstreamPrStatus::Open { url }))
            } else {
                Ok(Some(UpstreamPrStatus::ChecksFailed {
                    url,
                    summary: failed.join(", "),
                }))
            }
        }
        other => Err(format!("unexpected PR state {other:?} for {url}")),
    }
}

#[cfg(test)]
mod tests;

fn load_graft_token() -> Result<Option<Zeroizing<String>>, String> {
    let Some(raw) = crate::config::env_value(GRAFT_CONFIG_ENV)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    Ok(load_graft_config(&raw)?.token)
}

fn reject_local_network_config(dir: &str) -> Result<(), String> {
    crate::sources::reject_local_network_config(dir)
}

fn git_in_with_bearer(dir: &str, args: &[&str], token: Option<&str>) -> Result<String, String> {
    reject_local_network_config(dir)?;
    let mut cmd = crate::sources::controller_git();
    cmd.arg("--git-dir").arg(dir);
    let is_loopback = args.iter().any(|a| a.starts_with("http://"))
        && args
            .iter()
            .filter(|a| a.starts_with("http://"))
            .all(|a| crate::config::is_loopback_http(a));
    if is_loopback {
        cmd.args(["-c", "http.proxy="])
            .env("GIT_ALLOW_PROTOCOL", "file:https:ssh:http")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY");
    }
    cmd.args(args);
    if let Some(tok) = token {
        cmd.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "http.extraHeader")
            .env("GIT_CONFIG_VALUE_0", format!("Authorization: Bearer {tok}"));
    }
    let out = cmd.output().map_err(|e| format!("run git: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "git {:?} failed: {}",
            args.first().unwrap_or(&""),
            err.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub(super) fn graft_change_id_push_option(task_id: i64) -> String {
    format!("change-id={}", graft_change_id(task_id))
}

fn push_graft_lease(
    dir: &str,
    source: &str,
    branch: &str,
    expected_main: &str,
    new_oid: &str,
) -> Result<bool, String> {
    let UpstreamPolicy::GraftPrimary {
        graft_url,
        repo_slug,
        branch: default_branch,
    } = UpstreamPolicy::detect(source)
    else {
        return Ok(false);
    };
    let token = load_graft_token()?;
    let short_br = branch
        .strip_prefix("refs/heads/")
        .filter(|s| !s.is_empty())
        .unwrap_or(&default_branch);
    let git_url = format!("{graft_url}/{repo_slug}.git");
    push_lease_to(
        dir,
        &git_url,
        short_br,
        expected_main,
        new_oid,
        token.as_deref().map(String::as_str),
    )?;
    Ok(true)
}

pub(super) fn push_lease_to(
    dir: &str,
    git_url: &str,
    short_br: &str,
    expected_main: &str,
    new_oid: &str,
    token: Option<&str>,
) -> Result<(), String> {
    let lease = format!("--force-with-lease=refs/heads/{short_br}:{expected_main}");
    let spec = format!("{new_oid}:refs/heads/{short_br}");
    git_in_with_bearer(
        dir,
        &[
            "push",
            "--no-verify",
            "--quiet",
            &lease,
            "--",
            git_url,
            &spec,
        ],
        token,
    )?;
    Ok(())
}

pub(super) fn push_owner_to_graft(
    dir: &str,
    source: &str,
    branch: &str,
    expected_main: &str,
    new_oid: &str,
) -> Result<bool, String> {
    push_graft_lease(dir, source, branch, expected_main, new_oid)
}

pub(super) fn rollback_owner_to_graft(
    source: &str,
    branch: &str,
    expected_main: &str,
    new_oid: &str,
) -> Result<bool, String> {
    push_graft_lease(source, source, branch, expected_main, new_oid)
}

fn find_graft_change_number(
    graft_url: &str,
    slug: &str,
    expected_cid: &str,
    cand: &str,
    token: Option<&str>,
) -> Result<i64, String> {
    for path in [
        format!("/api/v1/repos/{slug}/pulls?state=queued&limit=50&compact=1"),
        format!("/api/v1/repos/{slug}/pulls?limit=50&compact=1"),
    ] {
        let pulls_raw = loopback_get_json(graft_url, GRAFT_CONFIG_ENV, &path, token)?;
        let pulls: Vec<Value> =
            serde_json::from_slice(&pulls_raw).map_err(|e| format!("graft pulls JSON: {e}"))?;
        if let Some(num) = pulls
            .iter()
            .filter(|c| c["change_id"].as_str() == Some(expected_cid))
            .filter_map(|c| c["number"].as_i64())
            .max()
        {
            return Ok(num);
        }
        if let Some(num) = pulls
            .iter()
            .filter(|c| c["head_oid"].as_str() == Some(cand))
            .filter_map(|c| c["number"].as_i64())
            .max()
        {
            return Ok(num);
        }
    }
    Err(format!(
        "graft change not found for change_id {expected_cid} / head {cand}"
    ))
}

fn post_graft_attestation(
    graft_url: &str,
    slug: &str,
    (task_id, head_oid, base_oid, policy_hash): (i64, &str, &str, &str),
    token: Option<&str>,
) -> Result<(), String> {
    let att_body = serde_json::to_vec(&json!({
        "check_id": "spawn-gate",
        "head_oid": head_oid,
        "base_oid": base_oid,
        "policy_hash": policy_hash,
        "verdict": "pass",
        "summary": format!("verified by spawn integrate (task #{task_id})"),
    }))
    .map_err(|e| format!("encode attestation: {e}"))?;
    loopback_post_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/attestations"),
        token,
        &att_body,
    )?;
    Ok(())
}

pub(super) fn parse_graft_radar_overlaps(
    report: &Value,
    change_num: i64,
) -> Vec<(i64, bool, usize)> {
    let mut out = Vec::new();
    for p in report["pair_overlaps"].as_array().into_iter().flatten() {
        let a = p["change_a"].as_i64().unwrap_or(0);
        let b = p["change_b"].as_i64().unwrap_or(0);
        if a != change_num && b != change_num {
            continue;
        }
        let other = if a == change_num { b } else { a };
        let mc = p["merge_conflict"].as_bool().unwrap_or(false);
        let paths = p["shared_paths"].as_array().map_or(0, Vec::len);
        out.push((other, mc, paths));
    }
    out
}

pub(super) fn probe_graft_radar(
    graft_url: &str,
    slug: &str,
    change_num: i64,
    token: Option<&str>,
) -> Result<Vec<(i64, bool, usize)>, String> {
    let raw = loopback_get_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/radar"),
        token,
    )
    .inspect_err(|e| {
        eprintln!(
            "integrate: graft radar {slug} #{change_num}: probe failed: {}",
            spawn_core::redact::redact(e)
        );
    })?;
    let v: Value = serde_json::from_slice(&raw).map_err(|e| {
        let msg = format!("graft radar JSON: {e}");
        eprintln!("integrate: graft radar {slug} #{change_num}: {msg}");
        msg
    })?;
    let hits = parse_graft_radar_overlaps(&v, change_num);
    if hits.is_empty() {
        println!("integrate: graft radar {slug} #{change_num}: 0 overlaps");
    } else {
        for &(other, mc, paths) in &hits {
            println!(
                "integrate: graft radar {slug} #{change_num} overlaps #{other} (merge_conflict={mc}, shared_paths={paths})"
            );
        }
    }
    Ok(hits)
}

fn try_land_via_graft_train(
    graft_url: &str,
    slug: &str,
    (task_id, change_num, base_oid, policy_hash, cand_tree_oid): (i64, i64, &str, &str, &str),
    token: Option<&str>,
) -> Result<Option<String>, String> {
    let mat_raw = match loopback_post_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/train/materialize"),
        token,
        b"{}",
    ) {
        Ok(raw) => raw,
        Err(e) => {
            eprintln!(
                "integrate: graft train {slug} #{change_num}: materialize failed, falling back to direct land: {}",
                spawn_core::redact::redact(&e)
            );
            return Ok(None);
        }
    };
    let mat = match serde_json::from_slice::<Value>(&mat_raw) {
        Ok(v) => v,
        Err(e) => {
            eprintln!(
                "integrate: graft train {slug} #{change_num}: materialize JSON error, falling back to direct land: {e}"
            );
            return Ok(None);
        }
    };
    let Some(entry) = mat["entries"].as_array().into_iter().flatten().find(|e| {
        e["change_number"].as_i64() == Some(change_num)
            && e["status"].as_str() == Some("clean")
            && e["position"].as_i64() == Some(1)
            && e["cumulative_tree_oid"].as_str() == Some(cand_tree_oid)
    }) else {
        println!(
            "integrate: graft train {slug} #{change_num}: not eligible for pos-1 clean slot, falling back to direct land"
        );
        return Ok(None);
    };
    let Some(spec_oid) = entry["speculative_commit_oid"]
        .as_str()
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    post_graft_attestation(
        graft_url,
        slug,
        (task_id, spec_oid, base_oid, policy_hash),
        token,
    )?;
    let exec_raw = loopback_post_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/train/execute"),
        token,
        b"{}",
    )?;
    let report: Value =
        serde_json::from_slice(&exec_raw).map_err(|e| format!("graft train execute JSON: {e}"))?;
    let contains = |key: &str| {
        report[key]
            .as_array()
            .is_some_and(|a| a.iter().any(|x| x.as_i64() == Some(change_num)))
    };
    if contains("landed_numbers") {
        let oid = report["new_base_oid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(spec_oid);
        println!("integrate: graft train {slug} #{change_num}: landed via train as {oid}");
        return Ok(Some(oid.to_string()));
    }
    if contains("evicted_numbers") {
        return Err(format!(
            "HTTP 409: change #{change_num} evicted by graft merge train"
        ));
    }
    Ok(None)
}

pub(super) fn push_attest_and_land_graft(
    mirror: &Path,
    (graft_url, slug, branch): (&str, &str, &str),
    (task_id, title, expected_base, cand): (i64, &str, &str, &str),
    token: Option<&str>,
) -> Result<String, String> {
    let policy_raw = loopback_get_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/policy"),
        token,
    )?;
    let policy_v: Value =
        serde_json::from_slice(&policy_raw).map_err(|e| format!("graft policy JSON: {e}"))?;
    let base_oid = policy_v["base_oid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("graft policy missing base_oid")?;
    if base_oid != expected_base {
        return Err(format!(
            "HTTP 409: graft policy base_oid {base_oid} != verified base {expected_base}"
        ));
    }
    let policy_hash = policy_v["policy"]["policy_hash"].as_str().unwrap_or("");

    let git_url = format!("{graft_url}/{slug}.git");
    let spec = format!("{cand}:refs/for/{branch}");
    let opt_title = format!("title={title}");
    let expected_cid = graft_change_id(task_id);
    let opt_cid = graft_change_id_push_option(task_id);
    let mpath = mirror.to_string_lossy();
    let cand_tree_oid = git_in(&mpath, &["rev-parse", &format!("{cand}^{{tree}}")])?;
    git_in_with_bearer(
        &mpath,
        &[
            "push",
            "--no-verify",
            "-o",
            &opt_title,
            "-o",
            &opt_cid,
            "-o",
            "agent=spawn-integrate",
            "--",
            &git_url,
            &spec,
        ],
        token,
    )?;

    let change_num = find_graft_change_number(graft_url, slug, &expected_cid, cand, token)?;
    let _ = probe_graft_radar(graft_url, slug, change_num, token);
    post_graft_attestation(
        graft_url,
        slug,
        (task_id, cand, base_oid, policy_hash),
        token,
    )?;

    if let Some(train_oid) = try_land_via_graft_train(
        graft_url,
        slug,
        (task_id, change_num, base_oid, policy_hash, &cand_tree_oid),
        token,
    )? {
        return Ok(train_oid);
    }

    let land_raw = loopback_post_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/changes/{change_num}/land"),
        token,
        b"{}",
    )?;
    let landed: Value =
        serde_json::from_slice(&land_raw).map_err(|e| format!("graft land JSON: {e}"))?;
    landed["merged_commit_oid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("graft land response missing merged_commit_oid: {landed}"))
}

pub(super) fn sanitize_graft_message(message: &str) -> String {
    let mut kept = Vec::new();
    for line in message.lines() {
        let lower = line.trim_start().to_ascii_lowercase();
        let is_coauthor = lower
            .strip_prefix("co-authored-by:")
            .is_some_and(|rest| !rest.trim().is_empty());
        let is_generated = lower.strip_prefix("generated with").is_some_and(|after| {
            after
                .bytes()
                .next()
                .is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
        });
        if !is_coauthor && !is_generated {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    kept.join("\n")
}

pub(super) fn squash_graft_candidate(
    mirror: &Path,
    base: &str,
    cand: &str,
    message: &str,
) -> Result<(String, String), String> {
    let mpath = mirror.to_string_lossy();
    let tree = git_in(&mpath, &["rev-parse", &format!("{cand}^{{tree}}")])?;
    let clean = sanitize_graft_message(message);
    let body = if clean.is_empty() {
        "Land spawn change"
    } else {
        clean.as_str()
    };
    let title = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("spawn change")
        .to_string();
    let oid = commit_landing(&mpath, &[&tree, "-p", base, "-m", body])?;
    Ok((oid, title))
}

fn land_graft_primary(
    (store, root, mirror, source): LandCtx<'_>,
    task: &Task,
    (base, cand): (&str, &str),
    (graft_url, repo_slug, branch): (&str, &str, &str),
) -> Result<Landing, String> {
    let (src_br, before) = source_head(source)?;
    let effective_base = if before == base {
        base
    } else if super::train::trees_equal(mirror, &before, base) {
        before.as_str()
    } else {
        let already_ours = own_landing_task(source, mirror, &before, task.id) || {
            let _ = sources::refresh(mirror, source);
            own_landing_task(source, mirror, &before, task.id)
        };
        if already_ours {
            sources::refresh(mirror, source).se()?;
            import_d6(store, root, mirror, "graft primary landed")?;
            let short = short_commit(&before);
            println!(
                "integrate: task {} completing own graft landing {repo_slug}@{branch} as {short}",
                task.id
            );
            return finish_landing(
                store,
                root,
                mirror,
                source,
                task,
                (base, &before),
                (true, true),
            )
            .map_err(|error| error.to_string());
        }
        let tid = task.id;
        println!("integrate: task {tid}: {src_br} moved to {before}; judging again");
        return judged_again(store, task, (base, cand), None);
    };
    let token = load_graft_token()?;
    let msg = landing_message(task, cand);
    let hold = sources::hold_safe_mirror(mirror).se()?;
    let (push_oid, title) = squash_graft_candidate(mirror, effective_base, cand, &msg)?;
    let landed = push_attest_and_land_graft(
        mirror,
        (graft_url, repo_slug, branch),
        (task.id, &title, effective_base, &push_oid),
        token.as_deref().map(String::as_str),
    );
    drop(hold);
    let sha = match landed {
        Ok(oid) => {
            record_own_landing(source, &oid, task.id);
            oid
        }
        Err(why) if why.contains("HTTP 409") || why.contains("HTTP 412") => {
            println!(
                "integrate: task {}: graft base/policy moved ({why}); judging again",
                task.id
            );
            return judged_again(store, task, (base, cand), Some(&why));
        }
        Err(why) if why.contains("[graft] REJECT (") || why.contains("HTTP 400") => {
            let reason = format!("graft rejected landing: {why}");
            return reject_landing(store, task, (base, cand), None, &reason);
        }
        Err(why) => return Err(why),
    };
    let git_url = format!("{graft_url}/{repo_slug}.git");
    if let UpstreamSyncOutcome::Failed(e) = sync_bare_from_graft(
        source,
        &git_url,
        branch,
        token.as_deref().map(String::as_str),
    ) {
        return Err(format!("sync graft landed {sha} into {source}: {e}"));
    }
    sources::refresh(mirror, source).se()?;
    import_d6(store, root, mirror, "graft primary landed")?;
    let short = short_commit(&sha);
    println!(
        "integrate: task {} landed on graft {repo_slug}@{branch} as {short}",
        task.id
    );
    finish_landing(
        store,
        root,
        mirror,
        source,
        task,
        (effective_base, &sha),
        (true, true),
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod reject_landing_tests {
    use super::reject_landing_record;

    #[test]
    fn reject_landing_record_sets_note_for_review_note_projection() {
        let reason = "graft rejected landing: [graft] REJECT (privacy_violation / github-pat)";
        let rec = reject_landing_record(
            1792,
            7,
            (
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            ),
            None,
            reason,
        );
        assert_eq!(rec["type"], "task.gated");
        assert_eq!(rec["verdict"], "rejected");
        assert_eq!(rec["reason"], reason);
        assert_eq!(rec["note"], reason);
        assert!(rec.get("pr_url").is_none());
    }

    #[test]
    fn resolve_controller_targets_falls_back_when_spawn_live_unset() {
        let fallback = std::path::Path::new("/home/ckl/.local/share/spawn-rsi");
        let gates = vec![
            "/home/ckl/.local/share/spawn-rsi/controllers/spawn/rsi/scenarios".to_string(),
            "/home/ckl/.local/share/spawn-rsi/controllers/oge-games/rsi/scenarios".to_string(),
            "/tmp/other/controllers/ignored/rsi/scenarios".to_string(),
        ];
        let (live, names) = super::resolve_controller_targets(None, fallback, &gates);
        assert_eq!(live, fallback);
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            vec!["oge-games".to_string(), "spawn".to_string()]
        );
    }
}
