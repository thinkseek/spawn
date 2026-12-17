//! GitHub `origin/main` Single Source of Truth (SSOT) read/write loop.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::landing::{Landing, finish_landing, judged_again, landing_message, short_commit};
use super::{
    Judge, MissionState, Task, bound, git_in, git_is_ancestor, inputs, parse_gated_missions,
    source_head,
};
use crate::sources::{self, StrErr as _};

const DEFAULT_SYNC_SECS: u64 = 30;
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

impl UpstreamPolicy {
    pub(super) fn detect(source: &str) -> Self {
        let sync = crate::config::env_value("SPAWN_UPSTREAM_SYNC");
        let auto = crate::config::env_value("SPAWN_UPSTREAM_AUTO_MERGE");
        let url = git_in(source, &["config", "--get", "remote.origin.url"]).ok();
        Self::detect_from(url.as_deref(), sync.as_deref(), auto.as_deref())
    }

    pub(super) fn detect_from(
        origin: Option<&str>,
        sync: Option<&str>,
        auto: Option<&str>,
    ) -> Self {
        let Some(url) = origin.map(str::trim).filter(|u| !u.is_empty()) else {
            return Self::LocalOnly {};
        };
        if sync.map(str::trim) == Some("0") {
            return Self::LocalOnly {};
        }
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

pub(super) fn parse_github_slug(url: &str) -> Option<String> {
    let u = url.trim().trim_end_matches('/');
    let rest = u
        .strip_prefix("https://github.com/")
        .or_else(|| u.strip_prefix("git@github.com:"))?;
    let (owner, raw) = rest.split_once('/')?;
    if raw.contains('/') {
        return None;
    }
    let repo = raw.strip_suffix(".git").unwrap_or(raw);
    let ok = |p: &str| {
        !p.is_empty()
            && !matches!(p, "." | "..")
            && !p.contains("..")
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    (ok(owner) && ok(repo)).then(|| format!("{owner}/{repo}"))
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
        let UpstreamPolicy::GitHubSingleTruth { branch, .. } = UpstreamPolicy::detect(&src) else {
            continue;
        };
        let last = state.last_sync.get(&src);
        if last.is_some_and(|t| t.elapsed() < interval) {
            continue;
        }
        let out = if busy.contains(&src) || matches!(store.active_hold(&src), Ok(Some(_))) {
            UpstreamSyncOutcome::SkippedBusy {}
        } else {
            state.last_sync.insert(src.clone(), Instant::now());
            sync_one(store, root, &src, &branch, &gates)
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
    gates: &[String],
) -> UpstreamSyncOutcome {
    let out = sync_bare_repo(src, br);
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
        import_d6(store, root, &mirror, "upstream sync")?;
        let rec = json!({"type": "source.moved", "source": src, "from": from, "to": to, "by": "upstream"});
        let ev = store.integrator_record(&rec).se()?;
        let (sf, st) = (short_commit(from), short_commit(to));
        let note = archived_diverged
            .as_deref()
            .map_or(String::new(), |r| format!(" (archived {r})"));
        println!("integrate: upstream {src} {sf} -> {st}{note}");
        for line in crate::drift::main_moved(store, src, (from, to), ev, None) {
            println!("integrate: {line}");
        }
        Ok(())
    };
    if let Err(e) = step() {
        return UpstreamSyncOutcome::Failed(e);
    }
    refresh_controllers(src, to, gates);
    out
}

pub(super) fn sync_bare_repo(source: &str, branch: &str) -> UpstreamSyncOutcome {
    let run = || -> Result<UpstreamSyncOutcome, String> {
        let head = format!("refs/heads/{branch}");
        let rref = format!("refs/remotes/origin/{branch}");
        let local = git_in(source, &["rev-parse", "--verify", "--quiet", &head])?;
        let spec = format!("+{head}:{rref}");
        git_in(source, &["fetch", "--prune", "origin", &spec])?;
        let remote = git_in(source, &["rev-parse", "--verify", "--quiet", &rref])?;
        if remote == local {
            return Ok(UpstreamSyncOutcome::Unchanged {});
        }
        let archived_diverged = if git_is_ancestor(source, &local, &remote) {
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
        git_in(source, &["update-ref", &head, &remote, &local])?;
        Ok(UpstreamSyncOutcome::Advanced {
            from: local,
            to: remote,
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

fn refresh_controllers(source: &str, commit: &str, gates: &[String]) {
    let Some(live) = crate::config::env_value("SPAWN_LIVE").filter(|s| !s.trim().is_empty()) else {
        return;
    };
    let dir = Path::new(&live).join("controllers");
    let mut names = BTreeSet::new();
    for g in gates {
        if let Ok(rel) = Path::new(g).strip_prefix(&dir)
            && let Some(n) = rel.components().next().and_then(|c| c.as_os_str().to_str())
            && !n.is_empty()
            && n.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            names.insert(n);
        }
    }
    for name in names {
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
            .args(["update", name, source, commit])
            .env("SPAWN_LIVE", &live);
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
    let UpstreamPolicy::GitHubSingleTruth {
        remote_url,
        repo_slug,
        branch,
        write_mode,
    } = policy
    else {
        return Err("land_upstream requires GitHubSingleTruth".into());
    };
    let head = format!("spawn/task-{}-{}", task.id, &cand[..cand.len().min(8)]);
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
        ),
        Some(UpstreamPrStatus::Open { url }) => {
            set_pr_cache(key, Some(&url));
            Ok(Landing::PendingUpstreamPr { url })
        }
        Some(UpstreamPrStatus::Merged { sha, url }) => {
            set_pr_cache(key, None);
            if let UpstreamSyncOutcome::Failed(e) = sync_bare_repo(source, branch) {
                return Err(format!("sync merged PR {url} into {source}: {e}"));
            }
            sources::refresh(mirror, source).se()?;
            import_d6(store, root, mirror, "upstream pr merged")?;
            let short = short_commit(&sha);
            println!("integrate: task {} PR {url} merged as {short}", task.id);
            let done = (true, true);
            finish_landing(store, root, mirror, source, task, (base, &sha), done)
        }
        Some(UpstreamPrStatus::ChecksFailed { url, summary }) => {
            set_pr_cache(key, None);
            let why = format!("upstream PR {url} checks failed: {summary}");
            reject_pr(store, task, (base, cand), &url, &why)
        }
        Some(UpstreamPrStatus::Closed { url }) => {
            set_pr_cache(key, None);
            let why = format!("upstream PR {url} was closed without merging");
            reject_pr(store, task, (base, cand), &url, &why)
        }
    }
}

fn open_pr(
    (store, _, mirror, source): LandCtx<'_>,
    task: &Task,
    (base, cand, head): (&str, &str, &str),
    (remote_url, slug, branch, mode): (&str, &str, &str, UpstreamWriteMode),
) -> Result<Landing, String> {
    let (src_br, before) = source_head(source)?;
    if before != base {
        let tid = task.id;
        println!("integrate: task {tid}: {src_br} moved to {before}; judging again");
        return judged_again(store, task, (base, cand), None);
    }
    let hold = sources::hold_safe_mirror(mirror).se()?;
    let spec = format!("{cand}:refs/heads/{head}");
    let mpath = mirror.to_string_lossy();
    git_in(&mpath, &["push", "--quiet", "--", remote_url, &spec])?;
    drop(hold);
    let msg = landing_message(task, cand);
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

fn reject_pr(
    store: &PostgresStore,
    task: &Task,
    (base, cand): (&str, &str),
    url: &str,
    reason: &str,
) -> Result<Landing, String> {
    println!("integrate: task {}: {reason}", task.id);
    let rec = json!({
        "type": "task.gated", "id": task.id, "verdict": "rejected", "revision": task.revisions,
        "inputs": inputs::known(Some(base), Some(cand)), "reason": reason, "pr_url": url,
    });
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
