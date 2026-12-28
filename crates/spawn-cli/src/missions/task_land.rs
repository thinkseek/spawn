//! Task review (commits/diff) and landing onto main, including squash and D6 review repos.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use spawn_core::shell::shell_quote;
use spawn_postgres::PostgresStore;

use crate::open_store;
use crate::sources::StrErr as _;
use crate::sources::{d6_project_candidates, load_d6_project_refs};

use super::{is_commit, print, rev_parse_commit_at};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LandMode {
    FfOnly,
    Squash,
}

impl LandMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::FfOnly => "ff-only",
            Self::Squash => "squash",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TaskCommitsArgs {
    pub(super) task_id: i64,
    pub(super) json: bool,
    pub(super) root: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TaskDiffArgs {
    pub(super) task_id: i64,
    pub(super) stat: bool,
    pub(super) root: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TaskLandArgs {
    pub(super) task_id: i64,
    pub(super) mode: LandMode,
    pub(super) dry_run: bool,
    pub(super) json: bool,
    pub(super) root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReviewCommit {
    pub(super) sha: String,
    pub(super) short_sha: String,
    pub(super) author_name: String,
    pub(super) author_email: String,
    pub(super) authored_at: String,
    pub(super) subject: String,
    pub(super) is_checkpoint: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TaskRepo {
    LocalGit { git_dir: PathBuf, bare: bool },
    D6Ledger { project: String },
}

impl TaskRepo {
    pub(super) fn local_git_dir(&self) -> Option<&Path> {
        match self {
            Self::LocalGit { git_dir, .. } => Some(git_dir.as_path()),
            Self::D6Ledger { .. } => None,
        }
    }

    pub(super) fn describe(&self) -> String {
        match self {
            Self::LocalGit { git_dir, .. } => format!("local repository {}", git_dir.display()),
            Self::D6Ledger { project } => format!("D6 ledger project {project:?}"),
        }
    }
}

pub(super) struct TaskRepoContext {
    pub(super) task_id: i64,
    pub(super) mission_id: i64,
    pub(super) agent_id: String,
    pub(super) brief: String,
    pub(super) candidate: Option<String>,
    pub(super) repo: TaskRepo,
    pub(super) root: Option<PathBuf>,
    pub(super) source: Option<String>,
}

impl TaskRepoContext {
    pub(super) fn is_landable(&self) -> bool {
        let allowed_source = self
            .source
            .as_deref()
            .is_none_or(|p| p.starts_with('/') && !p.contains("://"));
        match &self.repo {
            TaskRepo::LocalGit { bare, .. } => *bare && allowed_source,
            TaskRepo::D6Ledger { .. } => allowed_source,
        }
    }
}

pub(crate) struct TempDirGuard {
    pub(crate) path: PathBuf,
}

impl TempDirGuard {
    pub(crate) fn create(prefix: &str) -> Result<Self, String> {
        use ring::rand::{SecureRandom as _, SystemRandom};
        let rng = SystemRandom::new();
        let mut name = |_attempt: usize| -> Result<String, String> {
            let mut bytes = [0u8; 8];
            rng.fill(&mut bytes)
                .map_err(|_| "system randomness unavailable".to_string())?;
            Ok(format!(
                "{prefix}-{}-{:016x}",
                std::process::id(),
                u64::from_be_bytes(bytes)
            ))
        };
        Self::create_in(&std::env::temp_dir(), prefix, &mut name)
    }

    fn create_in(
        base: &Path,
        prefix: &str,
        name: &mut impl FnMut(usize) -> Result<String, String>,
    ) -> Result<Self, String> {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        for attempt in 0..32 {
            let path = base.join(name(attempt)?);
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("temp dir {}: {e}", path.display())),
            }
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|e| format!("temp dir {}: {e}", path.display()))?;
            if !meta.file_type().is_dir() || meta.uid() != rustix::process::geteuid().as_raw() {
                let _ = std::fs::remove_dir(&path);
                return Err(format!("{} is not private to this user", path.display()));
            }
            return Ok(Self { path });
        }
        Err(format!(
            "no fresh temp dir for {prefix} in {}",
            base.display()
        ))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(super) fn parse_positive_task_id(raw: &str, flag_hint: &str) -> Result<i64, String> {
    raw.parse::<i64>()
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| format!("{flag_hint} must be a positive number, not {raw}"))
}

pub(super) fn parse_task_review_common(
    rest: &[String],
    synopsis: &str,
    allowed_switches: &[&str],
) -> Result<(i64, Option<String>, BTreeSet<String>), String> {
    let (mut positional_id, mut flag_id, mut root, mut switches) =
        (None, None, None, BTreeSet::new());
    let mut iter = rest.iter();
    while let Some(word) = iter.next() {
        match word.as_str() {
            flag @ ("--id" | "--root") => {
                let Some(value) = iter.next() else {
                    return Err(format!("{flag} needs a value\n{synopsis}"));
                };
                if value.starts_with("--") {
                    return Err(format!("{flag} needs a value, found {value}\n{synopsis}"));
                }
                if flag == "--id" {
                    flag_id = Some(parse_positive_task_id(value, "--id")?);
                } else {
                    root = Some(value.clone());
                }
            }
            word if word.starts_with("--") => {
                let name = &word[2..];
                if allowed_switches.contains(&name) {
                    switches.insert(name.to_string());
                } else {
                    return Err(format!("unknown flag {word}\n{synopsis}"));
                }
            }
            word if word.starts_with('-') => {
                return Err(format!("unknown flag {word}\n{synopsis}"));
            }
            positional => {
                if positional_id.is_some() {
                    return Err(format!(
                        "unexpected positional argument {positional}\n{synopsis}"
                    ));
                }
                positional_id = Some(parse_positive_task_id(positional, "<id>")?);
            }
        }
    }
    let task_id = match (positional_id, flag_id) {
        (Some(_), Some(_)) => {
            return Err(format!("give <id> once (positional or --id)\n{synopsis}"));
        }
        (Some(v), None) | (None, Some(v)) => v,
        (None, None) => return Err(format!("task <id> is required\n{synopsis}")),
    };
    Ok((task_id, root, switches))
}

pub(super) fn parse_task_commits_args(rest: &[String]) -> Result<TaskCommitsArgs, String> {
    let (task_id, root, switches) =
        parse_task_review_common(rest, "usage: spawn task commits <id> [--json]", &["json"])?;
    Ok(TaskCommitsArgs {
        task_id,
        json: switches.contains("json"),
        root,
    })
}

pub(super) fn parse_task_diff_args(rest: &[String]) -> Result<TaskDiffArgs, String> {
    let (task_id, root, switches) =
        parse_task_review_common(rest, "usage: spawn task diff <id> [--stat]", &["stat"])?;
    Ok(TaskDiffArgs {
        task_id,
        stat: switches.contains("stat"),
        root,
    })
}

pub(super) fn parse_task_land_args(rest: &[String]) -> Result<TaskLandArgs, String> {
    let synopsis = "usage: spawn task land <id> [--ff-only | --squash] [--dry-run] [--json]";
    let (task_id, root, switches) =
        parse_task_review_common(rest, synopsis, &["ff-only", "squash", "dry-run", "json"])?;
    let (ff_only, squash) = (switches.contains("ff-only"), switches.contains("squash"));
    if ff_only && squash {
        return Err(format!(
            "use either --ff-only or --squash, not both\n{synopsis}"
        ));
    }
    Ok(TaskLandArgs {
        task_id,
        mode: if squash {
            LandMode::Squash
        } else {
            LandMode::FfOnly
        },
        dry_run: switches.contains("dry-run"),
        json: switches.contains("json"),
        root,
    })
}

pub(super) fn run_git_cmd(
    dir_flag: &str,
    dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    context: &str,
    in_dir_err: bool,
) -> Result<String, String> {
    let mut cmd = crate::sources::controller_git();
    cmd.arg(dir_flag).arg(dir).args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output = cmd.output().ctx(format_args!("run git {context}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(if in_dir_err {
            format!("git {context} in {}: {}", dir.display(), stderr.trim())
        } else {
            format!("git {context}: {}", stderr.trim())
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn run_git_raw(git_dir: &Path, args: &[&str], context: &str) -> Result<String, String> {
    run_git_cmd("--git-dir", git_dir, args, &[], context, true)
}

pub(super) fn run_work_git(
    work_dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    context: &str,
) -> Result<String, String> {
    Ok(run_git_cmd("-C", work_dir, args, envs, context, false)?
        .trim()
        .to_string())
}

pub(super) fn verify_bare_repo(path: &Path) -> Result<bool, String> {
    Ok(run_git_raw(
        path,
        &["rev-parse", "--is-bare-repository"],
        "rev-parse --is-bare-repository",
    )?
    .trim()
        == "true")
}

pub(super) fn try_d6_ledger(
    store: &PostgresStore,
    candidates: &[String],
) -> Result<Option<TaskRepo>, String> {
    Ok(load_d6_project_refs(store, candidates)?.map(|(project, _)| TaskRepo::D6Ledger { project }))
}

pub(super) fn load_task_repo(
    store: &PostgresStore,
    task_id: i64,
    root_override: Option<&str>,
) -> Result<TaskRepoContext, String> {
    let task = store
        .objective_task(task_id)
        .se()?
        .ok_or_else(|| format!("task #{task_id} not found"))?;
    let mission_id = task["mission_id"]
        .as_i64()
        .ok_or_else(|| format!("task #{task_id} has no mission_id"))?;
    let mission = store
        .mission_by_id(mission_id)
        .se()?
        .ok_or_else(|| format!("mission #{mission_id} for task #{task_id} not found"))?;
    let source = mission["sources"]
        .as_array()
        .and_then(|s| s.first())
        .and_then(Value::as_str);
    let resolved_root = root_override
        .map(PathBuf::from)
        .or_else(|| crate::config::env_value("SPAWN_WORKSPACE_ROOT").map(PathBuf::from));
    let repo = match source {
        Some(path) if path.starts_with('/') && !path.contains("://") => {
            let probe = Path::new(path);
            let local = if probe.exists() {
                let git_dir = if probe.join("HEAD").is_file() && probe.join("objects").is_dir() {
                    probe.to_path_buf()
                } else if probe.join(".git").exists() {
                    probe.join(".git")
                } else {
                    probe.to_path_buf()
                };
                verify_bare_repo(&git_dir).map(|bare| TaskRepo::LocalGit { git_dir, bare })
            } else {
                Err(format!(
                    "mission repository {} does not exist",
                    probe.display()
                ))
            };
            match local {
                Ok(repo) => repo,
                Err(local_err) => {
                    let candidates =
                        d6_project_candidates(Some(path), Some(probe), resolved_root.as_deref());
                    try_d6_ledger(store, &candidates)?.ok_or(local_err)?
                }
            }
        }
        other_source => {
            if let Some(root_path) = resolved_root.as_deref() {
                let mirror = crate::sources::mirror_path(root_path, other_source).se()?;
                if mirror.exists() {
                    TaskRepo::LocalGit {
                        bare: verify_bare_repo(&mirror)?,
                        git_dir: mirror,
                    }
                } else {
                    let candidates =
                        d6_project_candidates(other_source, Some(&mirror), Some(root_path));
                    try_d6_ledger(store, &candidates)?.ok_or_else(|| {
                        format!(
                            "mission bare repository {} does not exist",
                            mirror.display()
                        )
                    })?
                }
            } else {
                let candidates = d6_project_candidates(other_source, None, None);
                if !candidates.is_empty()
                    && let Some(repo) = try_d6_ledger(store, &candidates)?
                {
                    repo
                } else {
                    return Err(format!(
                        "mission #{mission_id} has no local source directory; pass --root <dir> or set SPAWN_WORKSPACE_ROOT"
                    ));
                }
            }
        }
    };
    Ok(TaskRepoContext {
        task_id,
        mission_id,
        agent_id: task["agent_id"].as_str().unwrap_or_default().to_string(),
        brief: task["brief"].as_str().unwrap_or_default().to_string(),
        candidate: task["candidate"].as_str().map(str::to_string),
        repo,
        root: resolved_root,
        source: source.map(str::to_string),
    })
}

#[derive(Debug, Clone)]
pub(super) struct ResolvedTaskRefs {
    pub(super) base_sha: String,
    pub(super) resolved_ref: String,
    pub(super) head_sha: String,
    pub(super) d6_project: Option<String>,
    pub(super) base_snapshot: Option<spawn_cas::Digest>,
    pub(super) head_snapshot: Option<spawn_cas::Digest>,
}

pub(super) fn resolve_snapshot_target(
    store: &PostgresStore,
    row: &spawn_postgres::RefRow,
) -> Result<(String, spawn_cas::Digest), String> {
    let snapshot = store
        .get_snapshot(&row.snapshot)
        .map_err(|e| format!("read D6 snapshot {}: {e}", row.snapshot))?
        .ok_or_else(|| {
            format!(
                "D6 ref '{}' points to missing snapshot {}",
                row.name, row.snapshot
            )
        })?;
    if !is_commit(&snapshot.git_oid) {
        return Err(format!(
            "D6 snapshot {} has invalid git_oid {:?}",
            snapshot.id, snapshot.git_oid
        ));
    }
    let digest = spawn_cas::Digest::parse(&row.snapshot)
        .map_err(|e| format!("invalid D6 snapshot digest {}: {e}", row.snapshot))?;
    Ok((snapshot.git_oid, digest))
}

pub(super) fn resolve_main_from_d6_ledger(
    store: &PostgresStore,
    project: &str,
    rows: &[spawn_postgres::RefRow],
) -> Result<(String, spawn_cas::Digest), String> {
    let main_row = rows
        .iter()
        .find(|row| {
            matches!(row.kind, spawn_postgres::RefKind::Main)
                || row.name == "main"
                || row.name == "refs/heads/main"
        })
        .ok_or_else(|| format!("main ref not found in D6 ledger for project {project}"))?;
    resolve_snapshot_target(store, main_row)
}

pub(super) fn resolve_preserved_ref_from_d6_ledger(
    store: &PostgresStore,
    rows: &[spawn_postgres::RefRow],
    task_id: i64,
    agent_id: &str,
) -> Result<Option<(String, String, spawn_cas::Digest)>, String> {
    let find_alias = |aliases: &[&str]| {
        aliases.iter().find_map(|alias| {
            rows.iter()
                .find(|r| !matches!(r.kind, spawn_postgres::RefKind::Wip) && r.name == *alias)
        })
    };
    for display_ref in spawn_host::workspace_rules::candidate_task_refs(task_id, agent_id) {
        let row = if let Some(branch_name) =
            display_ref.strip_prefix(spawn_host::workspace_rules::SPAWN_BRANCH_REF_PREFIX)
        {
            let short_branch = format!("spawn/{branch_name}");
            find_alias(&[display_ref.as_str(), short_branch.as_str(), branch_name])
        } else {
            let short_ref = display_ref.strip_prefix("refs/").unwrap_or(&display_ref);
            find_alias(&[display_ref.as_str(), short_ref])
        };
        if let Some(row) = row {
            let (git_oid, digest) = resolve_snapshot_target(store, row)?;
            return Ok(Some((display_ref, git_oid, digest)));
        }
    }
    Ok(None)
}

pub(super) fn lookup_snapshot_digest_by_oid(
    store: &PostgresStore,
    git_oid: &str,
) -> Result<Option<spawn_cas::Digest>, String> {
    let Some(row) = store
        .get_snapshot_by_oid(git_oid)
        .map_err(|e| format!("lookup D6 snapshot for commit {git_oid}: {e}"))?
    else {
        return Ok(None);
    };
    spawn_cas::Digest::parse(&row.id)
        .map(Some)
        .map_err(|e| format!("invalid D6 snapshot digest {}: {e}", row.id))
}

pub(super) fn require_snapshot_digest(
    store: &PostgresStore,
    cached: Option<&spawn_cas::Digest>,
    sha: &str,
    missing_msg: impl FnOnce() -> String,
) -> Result<spawn_cas::Digest, String> {
    match cached {
        Some(d) => Ok(d.clone()),
        None => lookup_snapshot_digest_by_oid(store, sha)?.ok_or_else(missing_msg),
    }
}

pub(super) fn resolve_task_refs(
    store: &PostgresStore,
    ctx: &TaskRepoContext,
) -> Result<ResolvedTaskRefs, String> {
    let d6_refs = match &ctx.repo {
        TaskRepo::D6Ledger { project } => {
            let rows = store
                .list_refs(Some(project))
                .map_err(|e| format!("list D6 refs for {project}: {e}"))?;
            (!rows.is_empty()).then(|| (project.clone(), rows))
        }
        TaskRepo::LocalGit { git_dir, .. } => {
            let candidates =
                d6_project_candidates(ctx.source.as_deref(), Some(git_dir), ctx.root.as_deref());
            load_d6_project_refs(store, &candidates)?
        }
    };
    let local_git_dir = ctx.repo.local_git_dir();
    if d6_refs.is_none() && local_git_dir.is_none() {
        return Err(format!(
            "no D6 ledger refs or local repository found for task #{}",
            ctx.task_id
        ));
    }
    let d6_project = d6_refs
        .as_ref()
        .map(|(p, _)| p.clone())
        .or_else(|| match &ctx.repo {
            TaskRepo::D6Ledger { project } => Some(project.clone()),
            TaskRepo::LocalGit { .. } => None,
        });
    let resolve_main_local = |dir: &Path| {
        rev_parse_commit(dir, "refs/heads/main")?.ok_or_else(|| {
            format!(
                "refs/heads/main not found in mission repository {}",
                dir.display()
            )
        })
    };
    let (base_sha, base_snapshot) = match (&d6_refs, local_git_dir) {
        (Some((project, rows)), None) => {
            let (oid, d) = resolve_main_from_d6_ledger(store, project, rows)?;
            (oid, Some(d))
        }
        (Some((project, rows)), Some(dir)) => {
            match resolve_main_from_d6_ledger(store, project, rows) {
                Ok((oid, d)) => (oid, Some(d)),
                Err(_) => (resolve_main_local(dir)?, None),
            }
        }
        (None, Some(dir)) => (resolve_main_local(dir)?, None),
        (None, None) => unreachable!(),
    };
    let (resolved_ref, head_sha, head_snapshot) = if let Some((_, rows)) = &d6_refs
        && let Some((r, oid, d)) =
            resolve_preserved_ref_from_d6_ledger(store, rows, ctx.task_id, &ctx.agent_id)?
    {
        (r, oid, Some(d))
    } else if let Some(dir) = local_git_dir {
        let (r, oid) = resolve_preserved_ref(dir, ctx.task_id, &ctx.agent_id)?;
        (r, oid, None)
    } else {
        let checked =
            spawn_host::workspace_rules::candidate_task_refs(ctx.task_id, &ctx.agent_id).join(", ");
        return Err(format!(
            "no preserved commits found in D6 ledger for task #{} (checked: {checked})",
            ctx.task_id
        ));
    };
    Ok(ResolvedTaskRefs {
        base_sha,
        resolved_ref,
        head_sha,
        d6_project,
        base_snapshot,
        head_snapshot,
    })
}

pub(super) fn resolve_d6_cas_dir(
    ctx: &TaskRepoContext,
    cas_dir_override: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(dir) = cas_dir_override {
        return Ok(dir.to_path_buf());
    }
    let cfg = crate::config::D6RuntimeConfig::from_env()?;
    if let Some(root) = ctx.root.as_deref() {
        return Ok(cfg.effective_cas_dir(root));
    }
    cfg.cas_dir.ok_or_else(|| {
        format!(
            "cannot export D6 commits for task #{}: pass --root <dir> or set SPAWN_WORKSPACE_ROOT / SPAWN_D6_CAS_DIR",
            ctx.task_id
        )
    })
}

pub(super) fn open_d6_cas(
    ctx: &TaskRepoContext,
    cas_dir_override: Option<&Path>,
    verb: &str,
) -> Result<(PathBuf, spawn_host::CasMerkleStore), String> {
    let cas_dir = resolve_d6_cas_dir(ctx, cas_dir_override)?;
    if !cas_dir.is_dir() || !cas_dir.join(spawn_cas::CAS_MARKER).is_file() {
        return Err(format!(
            "D6 CAS store missing or uninitialized at {} while {verb} task #{}",
            cas_dir.display(),
            ctx.task_id
        ));
    }
    let cas = spawn_host::CasMerkleStore::open(&cas_dir)
        .map_err(|e| format!("open D6 CAS store at {}: {e}", cas_dir.display()))?;
    Ok((cas_dir, cas))
}

pub(super) fn materialize_review_repo(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    resolved: &ResolvedTaskRefs,
    cas_dir_override: Option<&Path>,
) -> Result<(Option<TempDirGuard>, PathBuf), String> {
    if let Some(git_dir) = ctx.repo.local_git_dir()
        && rev_parse_commit(git_dir, &resolved.base_sha)?.as_deref() == Some(&resolved.base_sha)
        && rev_parse_commit(git_dir, &resolved.head_sha)?.as_deref() == Some(&resolved.head_sha)
    {
        return Ok((None, git_dir.to_path_buf()));
    }
    let base_snap = require_snapshot_digest(
        store,
        resolved.base_snapshot.as_ref(),
        &resolved.base_sha,
        || {
            format!(
                "D6 base commit {} for task #{} has no snapshot record for border export",
                resolved.base_sha, ctx.task_id
            )
        },
    )?;
    let head_snap = require_snapshot_digest(
        store,
        resolved.head_snapshot.as_ref(),
        &resolved.head_sha,
        || {
            format!(
                "D6 task commit {} for task #{} has no snapshot record for border export",
                resolved.head_sha, ctx.task_id
            )
        },
    )?;
    let (_, cas) = open_d6_cas(ctx, cas_dir_override, "materializing")?;
    let ledger = crate::sources::PostgresRefLedger::new(Arc::clone(store));
    let guard = TempDirGuard::create("spawn-task-d6")?;
    let bare_dir = guard.path.join("repo.git");
    let mut targets = vec![spawn_host::BorderRefTarget {
        git_ref: "refs/heads/main".to_string(),
        snapshot: base_snap,
    }];
    if resolved.resolved_ref != "refs/heads/main" {
        targets.push(spawn_host::BorderRefTarget {
            git_ref: resolved.resolved_ref.clone(),
            snapshot: head_snap,
        });
    }
    spawn_host::GitBorderAdapter::new()
        .export_refs(&cas, Some(&ledger), &bare_dir, &targets)
        .map_err(|e| {
            format!(
                "export D6 commits for task #{} via Git border adapter: {e}",
                ctx.task_id
            )
        })?;
    Ok((Some(guard), bare_dir))
}

pub(super) fn rev_parse_commit(git_dir: &Path, rev: &str) -> Result<Option<String>, String> {
    rev_parse_commit_at(&["--git-dir", &git_dir.to_string_lossy()], rev)
}

pub(super) fn resolve_preserved_ref(
    git_dir: &Path,
    task_id: i64,
    agent_id: &str,
) -> Result<(String, String), String> {
    let candidates = spawn_host::workspace_rules::candidate_task_refs(task_id, agent_id);
    for reference in &candidates {
        if let Some(sha) = rev_parse_commit(git_dir, reference)? {
            return Ok((reference.clone(), sha));
        }
    }
    Err(format!(
        "no preserved ref found for task #{task_id} in {} (checked: {})",
        git_dir.display(),
        candidates.join(", ")
    ))
}

pub(super) fn is_checkpoint_subject(subject: &str) -> bool {
    let trimmed = subject.trim();
    crate::provenance::index::checkpoint_execution(trimmed).is_some()
        || trimmed.eq_ignore_ascii_case("spawn checkpoint")
        || trimmed
            .to_ascii_lowercase()
            .starts_with("spawn checkpoint ")
}

pub(super) fn list_commits_ahead(
    git_dir: &Path,
    base_sha: &str,
    head_sha: &str,
) -> Result<Vec<ReviewCommit>, String> {
    let range = format!("{base_sha}..{head_sha}");
    let raw = run_git_raw(
        git_dir,
        &[
            "log",
            "-z",
            "--format=%H%x1f%h%x1f%an%x1f%ae%x1f%aI%x1f%s",
            &range,
            "--",
        ],
        "log",
    )?;
    let mut commits = Vec::new();
    for entry in raw.split('\0') {
        let trimmed = entry.trim_matches(|ch| ch == '\n' || ch == '\r');
        if trimmed.is_empty() {
            continue;
        }
        let mut f = trimmed.splitn(6, '\x1f');
        let next =
            |iter: &mut std::str::SplitN<'_, char>| iter.next().unwrap_or_default().to_string();
        let sha = next(&mut f);
        let short_sha = next(&mut f);
        let author_name = next(&mut f);
        let author_email = next(&mut f);
        let authored_at = next(&mut f);
        let subject = next(&mut f);
        let is_checkpoint = is_checkpoint_subject(&subject);
        commits.push(ReviewCommit {
            sha,
            short_sha,
            author_name,
            author_email,
            authored_at,
            subject,
            is_checkpoint,
        });
    }
    Ok(commits)
}

pub(super) fn commit_counts(commits: &[ReviewCommit]) -> (usize, usize, usize) {
    let total = commits.len();
    let checkpoints = commits.iter().filter(|c| c.is_checkpoint).count();
    (total, total.saturating_sub(checkpoints), checkpoints)
}

pub(super) fn short_sha_prefix(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

pub(super) fn is_ancestor(
    git_dir: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, String> {
    let status = crate::sources::controller_git()
        .arg("--git-dir")
        .arg(git_dir)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .map_err(|e| format!("run git merge-base: {e}"))?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        other => Err(format!("git merge-base exited unexpectedly ({other:?})")),
    }
}

pub(super) fn load_review_repo(
    task_id: i64,
    root: Option<&str>,
) -> Result<
    (
        TaskRepoContext,
        ResolvedTaskRefs,
        Option<TempDirGuard>,
        PathBuf,
    ),
    String,
> {
    let store = Arc::new(open_store()?);
    let ctx = load_task_repo(&store, task_id, root)?;
    let resolved = resolve_task_refs(&store, &ctx)?;
    let (guard, review_dir) = materialize_review_repo(&store, &ctx, &resolved, None)?;
    Ok((ctx, resolved, guard, review_dir))
}

pub(super) fn task_commits_cmd(rest: &[String]) -> Result<i32, String> {
    let args = parse_task_commits_args(rest)?;
    let (ctx, resolved, _guard, review_dir) = load_review_repo(args.task_id, args.root.as_deref())?;
    let commits = list_commits_ahead(&review_dir, &resolved.base_sha, &resolved.head_sha)?;
    let (total, authors, checkpoints) = commit_counts(&commits);
    if args.json {
        let rows: Vec<Value> = commits
            .iter()
            .map(|c| {
                json!({
                    "sha": c.sha,
                    "short_sha": c.short_sha,
                    "kind": if c.is_checkpoint { "checkpoint" } else { "author" },
                    "is_checkpoint": c.is_checkpoint,
                    "author_name": c.author_name,
                    "author_email": c.author_email,
                    "authored_at": c.authored_at,
                    "subject": c.subject,
                })
            })
            .collect();
        print(&json!({
            "schema_version": 1,
            "task_id": ctx.task_id,
            "mission_id": ctx.mission_id,
            "agent_id": if ctx.agent_id.is_empty() { Value::Null } else { json!(ctx.agent_id) },
            "resolved_ref": resolved.resolved_ref,
            "base_ref": "refs/heads/main",
            "base_sha": resolved.base_sha,
            "head_sha": resolved.head_sha,
            "commit_count": total,
            "author_commit_count": authors,
            "checkpoint_commit_count": checkpoints,
            "commits": rows,
        }));
    } else {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "TASK #{}  ref={}  base={}..{}  commits: {total} ({authors} author, {checkpoints} checkpoint)",
            ctx.task_id,
            resolved.resolved_ref,
            short_sha_prefix(&resolved.base_sha),
            short_sha_prefix(&resolved.head_sha)
        );
        if commits.is_empty() {
            out.push_str("  (no commits ahead of refs/heads/main)\n");
        } else {
            let _ = writeln!(
                out,
                "  {:<12} {:<11} {:<22} SUBJECT",
                "SHA", "KIND", "AUTHOR"
            );
            for c in &commits {
                let kind = if c.is_checkpoint {
                    "checkpoint"
                } else {
                    "author"
                };
                let _ = writeln!(
                    out,
                    "  {:<12} {:<11} {:<22} {}",
                    short_sha_prefix(&c.sha),
                    kind,
                    c.author_name,
                    c.subject
                );
            }
        }
        print!("{out}");
    }
    Ok(0)
}

pub(super) fn task_diff_cmd(rest: &[String]) -> Result<i32, String> {
    let args = parse_task_diff_args(rest)?;
    let (_, resolved, _guard, review_dir) = load_review_repo(args.task_id, args.root.as_deref())?;
    let range = format!("{}...{}", resolved.base_sha, resolved.head_sha);
    let mut git_args = vec!["diff", "--no-ext-diff"];
    if args.stat {
        git_args.push("--stat");
    }
    git_args.extend([range.as_str(), "--"]);
    print!("{}", run_git_raw(&review_dir, &git_args, "diff")?);
    Ok(0)
}

pub(super) fn build_clean_squash_message(
    task_id: i64,
    brief: &str,
    head_sha: &str,
    commits: &[ReviewCommit],
) -> String {
    let author_commits: Vec<&ReviewCommit> = commits
        .iter()
        .filter(|c| !c.is_checkpoint && !c.subject.trim().is_empty())
        .collect();
    let brief_title = brief
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !is_checkpoint_subject(l));
    let subject = if author_commits.len() == 1 {
        author_commits[0].subject.trim().to_string()
    } else if let Some(title) = brief_title {
        format!("{title} (task #{task_id})")
    } else if let Some(first) = author_commits.first() {
        first.subject.trim().to_string()
    } else {
        format!("Land task #{task_id}")
    };
    let mut msg = format!("{subject}\n\n");
    if author_commits.len() > 1 {
        for c in &author_commits {
            let _ = writeln!(msg, "- {} {}", short_sha_prefix(&c.sha), c.subject.trim());
        }
        msg.push('\n');
    }
    let _ = write!(msg, "Spawn-Task: {task_id}\nSpawn-Head: {head_sha}");
    msg
}

pub(super) fn prepare_squash_worktree(
    repo_git_dir: &Path,
    base_sha: &str,
    head_sha: &str,
    task_id: i64,
) -> Result<(TempDirGuard, PathBuf, String), String> {
    let guard = TempDirGuard::create("spawn-task-land")?;
    let work = guard.path.join("work");
    let init = crate::sources::controller_git()
        .args(["init", "--quiet"])
        .arg(&work)
        .output()
        .map_err(|e| format!("run git init: {e}"))?;
    if !init.status.success() {
        return Err(format!(
            "git init: {}",
            String::from_utf8_lossy(&init.stderr).trim()
        ));
    }
    let canonical_objects = std::fs::canonicalize(repo_git_dir.join("objects"))
        .map_err(|e| format!("canonicalize repo objects: {e}"))?;
    std::fs::write(
        work.join(".git/objects/info/alternates"),
        format!("{}\n", canonical_objects.display()),
    )
    .map_err(|e| format!("write git alternates: {e}"))?;
    run_work_git(
        &work,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "checkout",
            "--quiet",
            "-B",
            "land",
            base_sha,
        ],
        &[],
        "checkout base commit",
    )?;
    let identity = [
        ("GIT_AUTHOR_NAME", "spawn"),
        ("GIT_AUTHOR_EMAIL", "spawn@localhost"),
        ("GIT_COMMITTER_NAME", "spawn"),
        ("GIT_COMMITTER_EMAIL", "spawn@localhost"),
    ];
    if let Err(merge_err) = run_work_git(
        &work,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "merge",
            "--squash",
            "--no-commit",
            head_sha,
        ],
        &identity,
        "merge --squash",
    ) {
        let conflicts = run_work_git(
            &work,
            &["diff", "--name-only", "--diff-filter=U"],
            &[],
            "list conflicts",
        )
        .unwrap_or_default();
        let detail = if conflicts.trim().is_empty() {
            merge_err
        } else {
            format!(
                "conflicting files: {}",
                conflicts.lines().collect::<Vec<_>>().join(", ")
            )
        };
        return Err(format!(
            "cannot squash-land task #{task_id}: merge conflict against refs/heads/main ({detail})"
        ));
    }
    let tree_oid = run_work_git(&work, &["write-tree"], &[], "write-tree")?;
    let base_tree = run_git_raw(
        repo_git_dir,
        &["rev-parse", &format!("{base_sha}^{{tree}}")],
        "rev-parse base tree",
    )?;
    if tree_oid == base_tree.trim() {
        return Err(format!(
            "nothing to squash for task #{task_id}: merged tree matches refs/heads/main"
        ));
    }
    Ok((guard, work, tree_oid))
}

pub(super) fn commit_squash_and_update_main(
    ctx: &TaskRepoContext,
    git_dir: &Path,
    base_sha: &str,
    head_sha: &str,
    commits: &[ReviewCommit],
    work: &Path,
    tree_oid: &str,
) -> Result<String, String> {
    let message = build_clean_squash_message(ctx.task_id, &ctx.brief, head_sha, commits);
    let mut unique: Vec<(&str, &str)> = commits
        .iter()
        .filter(|c| !c.is_checkpoint && !c.author_name.is_empty() && !c.author_email.is_empty())
        .map(|c| (c.author_name.as_str(), c.author_email.as_str()))
        .collect();
    unique.sort_unstable();
    unique.dedup();
    let (author_name, author_email) = if unique.len() == 1 {
        unique[0]
    } else {
        ("spawn", "spawn@localhost")
    };
    let new_commit = run_work_git(
        work,
        &[
            "commit-tree",
            "--no-gpg-sign",
            tree_oid,
            "-p",
            base_sha,
            "-m",
            &message,
        ],
        &[
            ("GIT_AUTHOR_NAME", author_name),
            ("GIT_AUTHOR_EMAIL", author_email),
            ("GIT_COMMITTER_NAME", "spawn"),
            ("GIT_COMMITTER_EMAIL", "spawn@localhost"),
        ],
        "commit-tree",
    )?;
    run_work_git(
        work,
        &["update-ref", "refs/heads/squash-land", &new_commit],
        &[],
        "update temp ref",
    )?;
    let work_str = work.to_string_lossy().to_string();
    run_git_raw(
        git_dir,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            &work_str,
            "refs/heads/squash-land",
        ],
        "fetch squash commit into mission repo",
    )?;
    run_git_raw(
        git_dir,
        &["update-ref", "refs/heads/main", &new_commit, base_sha],
        "update-ref refs/heads/main",
    )?;
    Ok(new_commit)
}

pub(super) enum LandTarget<'a> {
    LocalGit(&'a Path),
    D6Ledger {
        project: String,
        base_snapshot: spawn_cas::Digest,
        head_snapshot: spawn_cas::Digest,
    },
}

pub(super) fn bound_land_target<'a>(
    store: &PostgresStore,
    ctx: &'a TaskRepoContext,
    resolved: &ResolvedTaskRefs,
) -> Result<LandTarget<'a>, String> {
    let target = if resolved.base_snapshot.is_some()
        || resolved.head_snapshot.is_some()
        || resolved.d6_project.is_some()
        || ctx.repo.local_git_dir().is_none()
    {
        let project = resolved.d6_project.clone().ok_or_else(|| {
            format!(
                "cannot land task #{} on {}: no D6 ledger project found",
                ctx.task_id,
                ctx.repo.describe()
            )
        })?;
        let base_snapshot = require_snapshot_digest(
            store,
            resolved.base_snapshot.as_ref(),
            &resolved.base_sha,
            || {
                format!(
                    "cannot land task #{}: base commit {} has no D6 snapshot",
                    ctx.task_id, resolved.base_sha
                )
            },
        )?;
        let head_snapshot = require_snapshot_digest(
            store,
            resolved.head_snapshot.as_ref(),
            &resolved.head_sha,
            || {
                format!(
                    "cannot land task #{}: head commit {} has no D6 snapshot",
                    ctx.task_id, resolved.head_sha
                )
            },
        )?;
        LandTarget::D6Ledger {
            project,
            base_snapshot,
            head_snapshot,
        }
    } else {
        let git_dir = ctx.repo.local_git_dir().ok_or_else(|| {
            format!(
                "cannot land task #{}: {} has no local repository",
                ctx.task_id,
                ctx.repo.describe()
            )
        })?;
        LandTarget::LocalGit(git_dir)
    };
    let LandTarget::D6Ledger { project, .. } = &target else {
        return Ok(target);
    };
    if store.task_landing_bound(project, ctx.task_id).se()? {
        return Ok(target);
    }
    let push = ctx.source.as_deref().map_or_else(String::new, |source| {
        format!(
            "\n  spawn mission push --source {} --commit {} --wait 60   (land the reviewed head as \
             the owner, from a checkout holding it)",
            shell_quote(source),
            resolved.head_sha
        )
    });
    Err(format!(
        "cannot land task #{} in D6 ledger: no accepted gate verdict binds it to project {project} \
         (no accepted gate candidate), and D6's main advances only through one. Next:\n  \
         spawn mission configure --id {} --gate <scenarios dir>   (gate the mission: the \
         integrator judges and lands its tasks){push}",
        ctx.task_id, ctx.mission_id
    ))
}

pub(super) fn open_d6_workspace_for_land(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    project: &str,
    cas_dir_override: Option<&Path>,
) -> Result<
    (
        Arc<spawn_host::CasMerkleStore>,
        spawn_host::d6_workspace::D6Workspace<crate::sources::PostgresRefLedger>,
    ),
    String,
> {
    let (cas_dir, cas) = open_d6_cas(ctx, cas_dir_override, "landing")?;
    let cas = Arc::new(cas);
    let ledger = Arc::new(crate::sources::PostgresRefLedger::new(Arc::clone(store)));
    let ws_root = ctx
        .root
        .as_deref()
        .unwrap_or_else(|| cas_dir.parent().unwrap_or(cas_dir.as_path()));
    let d6 = spawn_host::d6_workspace::D6Workspace::new(
        project,
        ws_root,
        Arc::clone(&cas),
        ledger,
        crate::config::workspace_max_file_bytes(),
    );
    Ok((cas, d6))
}

pub(super) fn land_d6_squash(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    project: &str,
    base_snapshot: &spawn_cas::Digest,
    tree_oid: &str,
    cas_dir_override: Option<&Path>,
) -> Result<String, String> {
    let (cas, d6) = open_d6_workspace_for_land(store, ctx, project, cas_dir_override)?;
    let cand_oid = ctx.candidate.as_deref().ok_or_else(|| {
        format!(
            "cannot land task #{} in D6 ledger (--squash): task has no accepted gate candidate snapshot matching base {base_snapshot} and squashed tree {tree_oid}",
            ctx.task_id
        )
    })?;
    let cand_digest = lookup_snapshot_digest_by_oid(store, cand_oid)?.ok_or_else(|| {
        format!(
            "cannot land task #{} in D6 ledger (--squash): candidate commit {cand_oid} has no D6 snapshot",
            ctx.task_id
        )
    })?;
    let cand_snap = cas
        .cas()
        .read_merkle_snapshot(&cand_digest)
        .map_err(|e| format!("read D6 candidate snapshot {cand_digest}: {e}"))?;
    let cand_tree_oid = cas
        .project_tree_oid(&cand_snap.tree)
        .map_err(|e| format!("project candidate tree {cand_digest}: {e}"))?;
    let based_on_base = cand_snap.parents.first() == Some(base_snapshot)
        || d6.is_ancestor(base_snapshot, &cand_digest).map_err(|e| {
            format!(
                "cannot land task #{} in D6 ledger (--squash): check candidate ancestry: {e}",
                ctx.task_id
            )
        })?;
    if !based_on_base {
        return Err(format!(
            "cannot land task #{} in D6 ledger (--squash): candidate {cand_oid} parents {:?} do not descend from expected base snapshot {base_snapshot}",
            ctx.task_id, cand_snap.parents
        ));
    }
    if cand_tree_oid.to_hex() != tree_oid {
        return Err(format!(
            "cannot land task #{} in D6 ledger (--squash): candidate {cand_oid} tree {} does not match expected squashed tree {tree_oid}",
            ctx.task_id,
            cand_tree_oid.to_hex()
        ));
    }
    d6.land_main_snapshot(
        Some(base_snapshot),
        &cand_digest,
        Some(ctx.task_id),
        &format!("task #{} land (squash)", ctx.task_id),
    )
    .map_err(|e| format!("cannot land task #{} in D6 ledger: {e}", ctx.task_id))?;
    Ok(cand_oid.to_string())
}

pub(super) fn verify_contracted_task_land(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    cas_dir_override: Option<&Path>,
    head_sha: &str,
) -> Result<(), String> {
    if store.task_contract_held(ctx.task_id).se()?.is_none() {
        return Ok(());
    }
    let trust = crate::coord_cli::configured_trust_policy()?.ok_or_else(|| {
        format!(
            "cannot land contracted task #{}: SPAWN_TRUST_ANCHORS_FILE is not set",
            ctx.task_id
        )
    })?;
    let cas_dir = resolve_d6_cas_dir(ctx, cas_dir_override)
        .or_else(|_| crate::coord_store::cas::ContextCas::locate(None))?;
    let expected = ctx.candidate.as_deref().unwrap_or(head_sha);
    let (bundle, receipt) = crate::coord_cli::verify_task_chain(
        store,
        Some(&cas_dir),
        ctx.task_id,
        Some(expected),
        &trust,
    )?;
    crate::coord_cli::persist_verified_chain_bundle(store, ctx.task_id, &bundle, &receipt)
}

fn d6_ff_candidate(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    resolved: &ResolvedTaskRefs,
    cas_dir_override: Option<&Path>,
) -> Result<Option<(String, spawn_cas::Digest)>, String> {
    let (Some(cand_oid), Some(project), Some(base_snapshot)) = (
        ctx.candidate.as_deref(),
        resolved.d6_project.as_deref(),
        resolved.base_snapshot.as_ref(),
    ) else {
        return Ok(None);
    };
    let (cas, d6) = open_d6_workspace_for_land(store, ctx, project, cas_dir_override)?;
    let digest = lookup_snapshot_digest_by_oid(store, cand_oid)?.ok_or_else(|| {
        format!(
            "cannot land task #{} in D6 ledger: candidate commit {cand_oid} has no D6 snapshot",
            ctx.task_id
        )
    })?;
    let snap = cas
        .cas()
        .read_merkle_snapshot(&digest)
        .map_err(|e| format!("read D6 candidate snapshot {digest}: {e}"))?;
    let ff_ok = snap.parents.contains(base_snapshot)
        || d6.is_ancestor(base_snapshot, &digest).map_err(|e| {
            format!(
                "cannot land task #{} in D6 ledger: check candidate ancestry: {e}",
                ctx.task_id
            )
        })?;
    if !ff_ok {
        return Err(format!(
            "cannot fast-forward refs/heads/main ({}) to candidate {cand_oid}: candidate does not descend from current main; use --squash",
            short_sha_prefix(&resolved.base_sha)
        ));
    }
    Ok(Some((cand_oid.to_string(), digest)))
}

fn land_ff_only(
    store: &Arc<PostgresStore>,
    ctx: &TaskRepoContext,
    resolved: &ResolvedTaskRefs,
    args: &TaskLandArgs,
    (review_dir, cas_dir_override): (&Path, Option<&Path>),
) -> Result<Option<String>, String> {
    let (base_sha, resolved_ref, head_sha) = (
        resolved.base_sha.as_str(),
        resolved.resolved_ref.as_str(),
        resolved.head_sha.as_str(),
    );
    let d6_candidate = d6_ff_candidate(store, ctx, resolved, cas_dir_override)?;
    if d6_candidate.is_none() && !is_ancestor(review_dir, base_sha, head_sha)? {
        return Err(format!(
            "cannot fast-forward refs/heads/main ({}) to {resolved_ref} ({}): branch has diverged; use --squash",
            short_sha_prefix(base_sha),
            short_sha_prefix(head_sha)
        ));
    }
    let target = bound_land_target(store, ctx, resolved)?;
    if args.dry_run {
        return Ok(Some(
            d6_candidate
                .as_ref()
                .map_or_else(|| head_sha.to_string(), |(sha, _)| sha.clone()),
        ));
    }
    let landed = match target {
        LandTarget::LocalGit(git_dir) => {
            run_git_raw(
                git_dir,
                &["update-ref", "refs/heads/main", head_sha, base_sha],
                "update-ref refs/heads/main",
            )?;
            head_sha.to_string()
        }
        LandTarget::D6Ledger {
            project,
            base_snapshot,
            head_snapshot,
        } => {
            let (_, d6) = open_d6_workspace_for_land(store, ctx, &project, cas_dir_override)?;
            let (target_sha, target_snapshot) = match &d6_candidate {
                Some((sha, digest)) => (sha.clone(), digest.clone()),
                None => (head_sha.to_string(), head_snapshot),
            };
            d6.land_main_snapshot(
                Some(&base_snapshot),
                &target_snapshot,
                Some(ctx.task_id),
                &format!("task #{} land (ff-only)", ctx.task_id),
            )
            .map_err(|e| format!("cannot land task #{} in D6 ledger: {e}", ctx.task_id))?;
            target_sha
        }
    };
    Ok(Some(landed))
}

pub(super) fn execute_task_land(
    store: &Arc<PostgresStore>,
    args: &TaskLandArgs,
    cas_dir_override: Option<&Path>,
) -> Result<(), String> {
    let ctx = load_task_repo(store, args.task_id, args.root.as_deref())?;
    if !ctx.is_landable() {
        return Err(format!(
            "cannot land task #{}: {} must be a local bare repository",
            ctx.task_id,
            ctx.repo.describe()
        ));
    }
    let resolved = resolve_task_refs(store, &ctx)?;
    let (_guard, review_dir) = materialize_review_repo(store, &ctx, &resolved, cas_dir_override)?;
    let (base_sha, resolved_ref, head_sha) = (
        resolved.base_sha.as_str(),
        resolved.resolved_ref.as_str(),
        resolved.head_sha.as_str(),
    );
    if head_sha == base_sha || is_ancestor(&review_dir, head_sha, base_sha)? {
        return Err(format!(
            "nothing to land for task #{}: {resolved_ref} ({}) is already in refs/heads/main ({})",
            ctx.task_id,
            short_sha_prefix(head_sha),
            short_sha_prefix(base_sha)
        ));
    }
    let commits = list_commits_ahead(&review_dir, base_sha, head_sha)?;
    verify_contracted_task_land(store, &ctx, cas_dir_override, head_sha)?;
    let new_main_sha: Option<String> = match args.mode {
        LandMode::FfOnly => land_ff_only(
            store,
            &ctx,
            &resolved,
            args,
            (&review_dir, cas_dir_override),
        )?,
        LandMode::Squash => {
            let target = bound_land_target(store, &ctx, &resolved)?;
            let (_squash_guard, work, tree_oid) =
                prepare_squash_worktree(&review_dir, base_sha, head_sha, ctx.task_id)?;
            if args.dry_run {
                None
            } else {
                match target {
                    LandTarget::LocalGit(git_dir) => Some(commit_squash_and_update_main(
                        &ctx, git_dir, base_sha, head_sha, &commits, &work, &tree_oid,
                    )?),
                    LandTarget::D6Ledger {
                        project,
                        base_snapshot,
                        ..
                    } => Some(land_d6_squash(
                        store,
                        &ctx,
                        &project,
                        &base_snapshot,
                        &tree_oid,
                        cas_dir_override,
                    )?),
                }
            }
        }
    };
    print_task_land_result(&ctx, &resolved, new_main_sha.as_deref(), args, &commits);
    Ok(())
}

pub(super) fn print_task_land_result(
    ctx: &TaskRepoContext,
    resolved: &ResolvedTaskRefs,
    new_main_sha: Option<&str>,
    args: &TaskLandArgs,
    commits: &[ReviewCommit],
) {
    let (base_sha, resolved_ref, head_sha) = (
        resolved.base_sha.as_str(),
        resolved.resolved_ref.as_str(),
        resolved.head_sha.as_str(),
    );
    if args.json {
        let (total, authors, checkpoints) = commit_counts(commits);
        print(&json!({
            "schema_version": 1,
            "task_id": ctx.task_id,
            "mission_id": ctx.mission_id,
            "resolved_ref": resolved_ref,
            "base_ref": "refs/heads/main",
            "base_sha": base_sha,
            "head_sha": head_sha,
            "new_main_sha": new_main_sha,
            "mode": args.mode.as_str(),
            "dry_run": args.dry_run,
            "landed": !args.dry_run,
            "can_land": true,
            "commit_count": total,
            "author_commit_count": authors,
            "checkpoint_commit_count": checkpoints,
        }));
    } else if args.dry_run {
        println!(
            "task #{} dry-run OK (mode={} base={} head={} ref={resolved_ref})",
            ctx.task_id,
            args.mode.as_str(),
            short_sha_prefix(base_sha),
            short_sha_prefix(head_sha)
        );
    } else {
        println!(
            "task #{} landed onto refs/heads/main at {} (mode={} ref={resolved_ref})",
            ctx.task_id,
            short_sha_prefix(new_main_sha.unwrap_or(head_sha)),
            args.mode.as_str()
        );
    }
}

pub(super) fn task_land_cmd(rest: &[String]) -> Result<i32, String> {
    let args = parse_task_land_args(rest)?;
    let store = Arc::new(open_store()?);
    execute_task_land(&store, &args, None)?;
    Ok(0)
}

#[cfg(test)]
#[path = "task_land_tests.rs"]
mod tests;
