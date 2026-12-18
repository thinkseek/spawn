//! GitHub `origin/main` Single Source of Truth (SSOT) read/write loop.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;
use zeroize::Zeroizing;

use super::landing::{Landing, finish_landing, judged_again, landing_message, short_commit};
use super::remote::{loopback_get_json, loopback_post_json, parse_loopback_http_url};
use super::{
    Judge, MissionState, Task, bound, git_in, git_is_ancestor, inputs, parse_gated_missions,
    source_head,
};
use crate::sources::{self, StrErr as _};

const DEFAULT_SYNC_SECS: u64 = 30;
const PR_JSON_FIELDS: &str = "url,state,mergeCommit,statusCheckRollup";
const UPSTREAM_MODE_ENV: &str = "SPAWN_UPSTREAM_MODE";
const GRAFT_URL_ENV: &str = "SPAWN_GRAFT_URL";
const GRAFT_REPO_ENV: &str = "SPAWN_GRAFT_REPO";
const GRAFT_TOKEN_FILE_ENV: &str = "SPAWN_GRAFT_TOKEN_FILE";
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

impl UpstreamPolicy {
    pub(super) fn detect(source: &str) -> Self {
        let sync = crate::config::env_value("SPAWN_UPSTREAM_SYNC");
        let auto = crate::config::env_value("SPAWN_UPSTREAM_AUTO_MERGE");
        let mode = crate::config::env_value(UPSTREAM_MODE_ENV);
        let graft_url = crate::config::env_value(GRAFT_URL_ENV);
        let graft_repo = crate::config::env_value(GRAFT_REPO_ENV);
        let url = git_in(source, &["config", "--get", "remote.origin.url"]).ok();
        Self::detect_with_graft(
            url.as_deref(),
            sync.as_deref(),
            auto.as_deref(),
            (mode.as_deref(), graft_url.as_deref(), graft_repo.as_deref()),
        )
    }

    #[cfg(test)]
    pub(super) fn detect_from(
        origin: Option<&str>,
        sync: Option<&str>,
        auto: Option<&str>,
    ) -> Self {
        Self::detect_with_graft(origin, sync, auto, (None, None, None))
    }

    pub(super) fn detect_with_graft(
        origin: Option<&str>,
        sync: Option<&str>,
        auto: Option<&str>,
        (mode, graft_url, graft_repo): (Option<&str>, Option<&str>, Option<&str>),
    ) -> Self {
        if sync.map(str::trim) == Some("0") {
            return Self::LocalOnly {};
        }
        if mode.is_some_and(|m| m.trim().eq_ignore_ascii_case("graft")) {
            let Some(raw_url) = graft_url.map(str::trim).filter(|u| !u.is_empty()) else {
                return Self::LocalOnly {};
            };
            if parse_loopback_http_url(raw_url, GRAFT_URL_ENV).is_err() {
                return Self::LocalOnly {};
            }
            let slug = graft_repo
                .map(str::trim)
                .and_then(parse_repo_slug_exact)
                .or_else(|| origin.and_then(parse_github_slug))
                .or_else(|| origin.and_then(parse_http_repo_slug));
            if let Some(repo_slug) = slug {
                return Self::GraftPrimary {
                    graft_url: raw_url.trim_end_matches('/').to_string(),
                    repo_slug,
                    branch: "main".into(),
                };
            }
            return Self::LocalOnly {};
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

fn valid_slug_part(p: &str) -> bool {
    !p.is_empty()
        && !matches!(p, "." | "..")
        && !p.contains("..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn parse_repo_slug_exact(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('/');
    let (owner, repo_raw) = trimmed.split_once('/')?;
    if repo_raw.contains('/') {
        return None;
    }
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
    (valid_slug_part(owner) && valid_slug_part(repo)).then(|| format!("{owner}/{repo}"))
}

fn parse_http_repo_slug(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))?;
    let (_, path) = rest.split_once('/')?;
    parse_repo_slug_exact(path)
}

pub(super) fn parse_github_slug(url: &str) -> Option<String> {
    let u = url.trim().trim_end_matches('/');
    let rest = u
        .strip_prefix("https://github.com/")
        .or_else(|| u.strip_prefix("git@github.com:"))?;
    parse_repo_slug_exact(rest)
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
    sync_bare_from_target(source, "origin", "refs/remotes/origin", branch, None)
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

fn load_graft_token() -> Result<Option<Zeroizing<String>>, String> {
    let Some(path) = crate::config::env_value(GRAFT_TOKEN_FILE_ENV)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    read_secret_file(Path::new(&path), GRAFT_TOKEN_FILE_ENV).map(Some)
}

fn read_secret_file(path: &Path, env_name: &str) -> Result<Zeroizing<String>, String> {
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed();
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|e| format!("{env_name} open {}: {e}", path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("{env_name} stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file()
        || meta.len() == 0
        || meta.len() > 4096
        || !matches!(meta.mode() & 0o7777, 0o400 | 0o600)
    {
        return Err(format!("{env_name} must be a non-empty 0400/0600 file"));
    }
    let mut raw = Zeroizing::new(String::new());
    f.take(4097)
        .read_to_string(&mut raw)
        .map_err(|e| format!("{env_name} read: {e}"))?;
    let trimmed = Zeroizing::new(raw.trim().to_string());
    if trimmed.is_empty() || trimmed.contains(['\r', '\n', '\0']) {
        return Err(format!("{env_name} contains invalid or empty token"));
    }
    Ok(trimmed)
}

fn git_in_with_bearer(dir: &str, args: &[&str], token: Option<&str>) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY");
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

pub(super) fn push_attest_and_land_graft(
    mirror: &Path,
    (graft_url, slug, branch): (&str, &str, &str),
    (task_id, title, cand): (i64, &str, &str),
    token: Option<&str>,
) -> Result<String, String> {
    let git_url = format!("{graft_url}/{slug}.git");
    let spec = format!("{cand}:refs/for/{branch}");
    let opt_title = format!("title={title}");
    let opt_cid = format!("change-id=spawn-task-{task_id}");
    let mpath = mirror.to_string_lossy();
    git_in_with_bearer(
        &mpath,
        &[
            "push", "-o", &opt_title, "-o", &opt_cid, "--", &git_url, &spec,
        ],
        token,
    )?;

    let policy_raw = loopback_get_json(
        graft_url,
        GRAFT_URL_ENV,
        &format!("/api/v1/repos/{slug}/policy"),
        token,
    )?;
    let policy_v: Value =
        serde_json::from_slice(&policy_raw).map_err(|e| format!("graft policy JSON: {e}"))?;
    let base_oid = policy_v["base_oid"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("graft policy missing base_oid")?;
    let policy_hash = policy_v["policy"]["policy_hash"].as_str().unwrap_or("");

    let pulls_raw = loopback_get_json(
        graft_url,
        GRAFT_URL_ENV,
        &format!("/api/v1/repos/{slug}/pulls"),
        token,
    )?;
    let pulls: Vec<Value> =
        serde_json::from_slice(&pulls_raw).map_err(|e| format!("graft pulls JSON: {e}"))?;
    let change_num = pulls
        .iter()
        .filter(|c| c["head_oid"].as_str() == Some(cand))
        .filter_map(|c| c["number"].as_i64())
        .max()
        .ok_or_else(|| format!("graft change not found for head {cand}"))?;

    let att_body = serde_json::to_vec(&json!({
        "check_id": "spawn-gate",
        "head_oid": cand,
        "base_oid": base_oid,
        "policy_hash": policy_hash,
        "verdict": "pass",
        "summary": format!("verified by spawn integrate (task #{task_id})"),
    }))
    .map_err(|e| format!("encode attestation: {e}"))?;
    loopback_post_json(
        graft_url,
        GRAFT_URL_ENV,
        &format!("/api/v1/repos/{slug}/attestations"),
        token,
        &att_body,
    )?;

    let land_raw = loopback_post_json(
        graft_url,
        GRAFT_URL_ENV,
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

fn land_graft_primary(
    (store, root, mirror, source): LandCtx<'_>,
    task: &Task,
    (base, cand): (&str, &str),
    (graft_url, repo_slug, branch): (&str, &str, &str),
) -> Result<Landing, String> {
    let (src_br, before) = source_head(source)?;
    if before != base {
        let tid = task.id;
        println!("integrate: task {tid}: {src_br} moved to {before}; judging again");
        return judged_again(store, task, (base, cand), None);
    }
    let token = load_graft_token()?;
    let msg = landing_message(task, cand);
    let title = msg.lines().next().unwrap_or("spawn change").trim();
    let hold = sources::hold_safe_mirror(mirror).se()?;
    let landed = push_attest_and_land_graft(
        mirror,
        (graft_url, repo_slug, branch),
        (task.id, title, cand),
        token.as_deref().map(String::as_str),
    );
    drop(hold);
    let sha = match landed {
        Ok(oid) => oid,
        Err(why) if why.contains("HTTP 409") => {
            println!(
                "integrate: task {}: graft base moved ({why}); judging again",
                task.id
            );
            return judged_again(store, task, (base, cand), Some(&why));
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
        (base, &sha),
        (true, true),
    )
}
