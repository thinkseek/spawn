//! Landing candidate creation, D6 main advancement, hold handling, and handoff stripping.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::{
    Judge, Mission, Task, git_has_commit, git_in, git_is_ancestor, git_merge_tree, inputs,
    push_lease, record, record_id, source_head, stop_worker,
};
use crate::sources::{self, StrErr as _};

pub(super) const SUMMARY_CHARS: usize = 3000;

fn own_landings() -> &'static Mutex<HashMap<(String, String), i64>> {
    static OWN: OnceLock<Mutex<HashMap<(String, String), i64>>> = OnceLock::new();
    OWN.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn record_own_landing(source: &str, commit: &str, task_id: i64) {
    let mut guard = own_landings()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() >= 1024 {
        guard.clear();
    }
    guard.insert((source.to_string(), commit.to_ascii_lowercase()), task_id);
}

pub(super) fn clear_own_landing(source: &str, commit: &str) {
    let mut guard = own_landings()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.remove(&(source.to_string(), commit.to_ascii_lowercase()));
}

fn commit_spawn_task(repo_or_mirror: &Path, commit: &str) -> Option<i64> {
    let msg = git_in(
        &repo_or_mirror.to_string_lossy(),
        &["log", "-1", "--format=%B", commit],
    )
    .ok()?;
    crate::provenance::index::trailers(&msg).task
}

pub(super) fn own_landing_task(
    source: &str,
    repo_or_mirror: &Path,
    commit: &str,
    task_id: i64,
) -> bool {
    let recorded = own_landings()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(source.to_string(), commit.to_ascii_lowercase()))
        .copied();
    recorded == Some(task_id) || commit_spawn_task(repo_or_mirror, commit) == Some(task_id)
}

pub(super) fn is_own_landing(
    store: Option<&PostgresStore>,
    source: &str,
    repo_or_mirror: &Path,
    commit: &str,
) -> bool {
    if own_landings()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&(source.to_string(), commit.to_ascii_lowercase()))
    {
        return true;
    }
    let Some(tid) = commit_spawn_task(repo_or_mirror, commit) else {
        return false;
    };
    let Some(pg) = store else {
        return false;
    };
    let Ok(missions) = pg
        .gated_missions()
        .se()
        .and_then(super::parse_gated_missions)
    else {
        return false;
    };
    missions
        .iter()
        .any(|m| m.source.as_deref() == Some(source) && m.tasks.iter().any(|t| t.id == tid))
}
pub(super) const TITLE_CHARS: usize = 100;
pub(super) const LANDING_IDENTITY: (&str, &str) = ("spawn-integrate", "integrate@localhost");
pub(super) const UNBOUND_ACCEPTANCE: &str = "the accepted verdict is not bound to this mission's \
     D6 project (one from before the binding, #363), and D6's main advances only through a bound \
     one: judged again, nothing pushed";
pub(super) const DROPPED_CANDIDATE: &str =
    "the candidate was dropped by the history rewrite (the commit map names it dropped)";
pub(crate) const SOLVED_ON_BASE: &str = "scenario already passes on the base";

/// Audit reason written to `spawn_ref_log` when D6's `main` is re-anchored onto
/// the source's current main line after a non-fast-forward external move.
pub(super) const MAIN_RESYNC_REASON: &str = "d6:main_resync";

/// Outcome of the automatic D6-main re-sync attempted from [`d6_blocks`].
pub(super) enum MainResync {
    /// D6's main was retired from the rewritten line and bootstrapped at `to`.
    Resynced { to: String },
    /// The candidate does not descend from the source's current main: the accepted
    /// verdict predates the newest source line and must be judged again.
    NotOnSourceLine { now: String },
    /// D6's main names a commit the source mirror does not contain, so it may carry
    /// unlanded D6-local work that a reset would orphan.
    LocalOnlyCommit { now: String },
}

pub(super) fn main_moved(source: &str, main: &str) -> Result<Option<String>, String> {
    crate::gate::validate_revision("base", main)?;
    let (_, now) = source_head(source)?;
    Ok((now != main).then_some(now))
}

pub(super) fn stale_on_main_move(main: &str, now: &str, found: &str, reason: &str) -> Value {
    let said = if reason.is_empty() {
        String::new()
    } else {
        format!(" ({})", crate::text_util::one_line(reason, 300))
    };
    json!({
        "type": "task.gated", "verdict": "stale", "base": main, "main_now": now, "found": found,
        "reason": format!(
            "main moved from {} to {} while the gate ran: its {found}{said} is no verdict on \
             the new main; judged again",
            short_commit(main), short_commit(now)
        ),
    })
}

pub(super) fn short_commit(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

pub(super) fn landing_candidate(
    mirror_path: &str,
    main: &str,
    branch: &str,
    message: &str,
) -> Result<Option<String>, String> {
    let _hold = sources::hold_safe_mirror(Path::new(mirror_path)).se()?;
    let tree = if git_is_ancestor(mirror_path, main, branch) {
        git_in(mirror_path, &["rev-parse", &format!("{branch}^{{tree}}")])?
    } else {
        let Some(tree) = git_merge_tree(mirror_path, main, branch)? else {
            return Ok(None);
        };
        tree
    };
    let tree = strip_handoff_from_git_tree(mirror_path, main, &tree)?;
    let message = with_change_trailers(
        message,
        &change_trailers(mirror_path, main, branch, message),
    );
    commit_landing(
        mirror_path,
        &[&tree, "-p", main, "-p", branch, "-m", &message],
    )
    .map(Some)
}

pub(super) fn change_trailers(
    mirror_path: &str,
    main: &str,
    branch: &str,
    message: &str,
) -> Vec<String> {
    let Some(task) = crate::provenance::index::trailers(message).task else {
        return Vec::new();
    };
    let Ok(source) = git_in(mirror_path, &["config", "--get", "remote.origin.url"]) else {
        return Vec::new();
    };
    if source.is_empty() {
        return Vec::new();
    }
    let Ok(subjects) = git_in(
        mirror_path,
        &["log", "--format=%s", branch, &format!("^{main}"), "--"],
    ) else {
        return Vec::new();
    };
    if subjects
        .lines()
        .any(|s| crate::provenance::index::checkpoint_execution(s).is_some())
    {
        vec![crate::provenance::source_change(&source, task)]
    } else {
        Vec::new()
    }
}

pub(crate) fn with_change_trailers(message: &str, changes: &[String]) -> String {
    if changes.is_empty() {
        return message.to_string();
    }
    let mut message = message.trim_end_matches('\n').to_string();
    message.push('\n');
    for change in changes {
        let _ = writeln!(message, "Spawn-Change: {change}");
    }
    message
}

pub(crate) fn landing_message(task: &Task, head: &str) -> String {
    let first = task
        .brief
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut subject = match task.objective {
        Some(obj) => {
            let title = cut(
                first
                    .strip_prefix(&format!("Objective {obj}:"))
                    .map_or(first, str::trim),
                TITLE_CHARS,
            );
            if title.is_empty() {
                format!("Land objective {obj}, task {}", task.id)
            } else {
                format!("{title} (objective {obj}, task {})", task.id)
            }
        }
        None if first.is_empty() => format!("Land task {}", task.id),
        None => format!("{} (task {})", cut(first, TITLE_CHARS), task.id),
    };
    if subject.to_ascii_lowercase().starts_with("spawn checkpoint") {
        subject = format!("Land {subject}");
    }
    let mut message = format!("{subject}\n\n");
    let summary = report_summary(task.report.as_deref().unwrap_or_default());
    if summary.is_empty() {
        message.push_str("The task's report is empty.");
    } else {
        for line in summary.lines() {
            if line.trim_start().to_ascii_lowercase().starts_with("spawn-") {
                message.push_str("    ");
            }
            message.push_str(line);
            message.push('\n');
        }
    }
    let message = message.trim_end();
    let mut trailers = format!("Spawn-Task: {}\n", task.id);
    if let Some(obj) = task.objective {
        let _ = writeln!(trailers, "Spawn-Objective: {obj}");
    }
    let _ = writeln!(trailers, "Spawn-Head: {head}");
    format!("{message}\n\n{trailers}")
}

pub(super) fn report_summary(report: &str) -> String {
    fn heading(line: &str) -> Option<&str> {
        let level = line.bytes().take_while(|&b| b == b'#').count();
        (1..=2)
            .contains(&level)
            .then(|| line[level..].trim().trim_end_matches(':').trim())
    }
    let mut lines = report.lines();
    let section = lines
        .any(|l| heading(l).is_some_and(|t| t.eq_ignore_ascii_case("what changed")))
        .then(|| {
            lines
                .take_while(|l| heading(l).is_none())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|s| !s.trim().is_empty());
    let text = section.as_deref().unwrap_or(report).trim();
    let summary = cut(text, SUMMARY_CHARS);
    if summary.len() < text.len() {
        format!("{summary}\n[the report continues]")
    } else {
        summary.to_string()
    }
}

pub(super) fn cut(text: &str, limit: usize) -> &str {
    text.char_indices()
        .nth(limit)
        .map_or(text, |(at, _)| text[..at].trim_end())
}

pub(super) fn merged_tree(
    code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> Result<Option<String>, String> {
    match code {
        Some(0) => Ok(Some(
            stdout.lines().next().unwrap_or_default().trim().to_string(),
        )),
        Some(1) => Ok(None),
        failure => {
            let how = failure.map_or_else(
                || "was killed by a signal".to_string(),
                |c| format!("exited {c}"),
            );
            let detail = stderr.trim();
            if detail
                .to_ascii_lowercase()
                .contains("refusing to merge unrelated histories")
            {
                return Err(format!(
                    "git merge-tree {how}: refusing to merge unrelated histories (the branch \
                     shares no common ancestor with main): {detail}"
                ));
            }
            Err(format!(
                "git merge-tree {how}, so the landing could not be merged (this is not a \
                 conflict; Spawn needs git {}.{} or later): {detail}",
                crate::config::MIN_GIT.0,
                crate::config::MIN_GIT.1,
            ))
        }
    }
}

pub(crate) fn commit_landing(mirror_path: &str, arguments: &[&str]) -> Result<String, String> {
    commit_landing_with_identity(mirror_path, LANDING_IDENTITY, None, arguments)
}

pub(super) fn commit_landing_with_identity(
    mirror_path: &str,
    (name, email): (&str, &str),
    date: Option<&str>,
    arguments: &[&str],
) -> Result<String, String> {
    let mut cmd = sources::controller_git();
    cmd.args(["--git-dir", mirror_path, "commit-tree", "--no-gpg-sign"])
        .args(arguments)
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", email);
    if let Some(date) = date {
        cmd.env("GIT_AUTHOR_DATE", date)
            .env("GIT_COMMITTER_DATE", date);
    }
    let output = cmd.output().map_err(|error| format!("run git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git commit-tree: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn place_candidate(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    candidate: &str,
) -> Result<Option<String>, String> {
    let _hold = sources::hold_safe_mirror(mirror).se()?;
    if git_has_commit(&mirror.to_string_lossy(), candidate) {
        return Ok(None);
    }
    let workspace = sources::open_workspace_store_readonly(mirror, root, store)?;
    let d6 = workspace.d6_workspace();
    let Some(snap) = d6.try_resolve_snapshot(candidate).map_err(|e| {
        format!(
            "landing candidate {candidate} of mission {}: {e}",
            d6.project_name()
        )
    })?
    else {
        return Ok(Some(d6.project_name().to_string()));
    };
    spawn_host::GitBorderAdapter::new()
        .materialize_snapshot(d6.store(), Some(d6.ledger().as_ref()), mirror, &snap.id)
        .map_err(|e| {
            format!(
                "materialize landing candidate {candidate} of mission {} in {}: {e}",
                d6.project_name(),
                mirror.display()
            )
        })?;
    Ok(None)
}

pub(super) fn materialize_candidate(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    candidate: &str,
) -> Result<(), String> {
    match place_candidate(store, root, mirror, candidate)? {
        None => Ok(()),
        Some(project) => Err(format!(
            "landing candidate {candidate} of mission {project} is in neither the source nor D6"
        )),
    }
}

fn materialize_before_ancestry(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    source: &str,
    candidate: &str,
) -> Result<(), String> {
    match materialize_candidate(store, root, mirror, candidate) {
        Ok(()) => Ok(()),
        Err(first) => {
            sources::refresh(mirror, source).map_err(|e| format!("{first}; {e}"))?;
            materialize_candidate(store, root, mirror, candidate)
                .map_err(|e| format!("{first}; after refresh: {e}"))
        }
    }
}

pub(super) fn ensure_landed_snapshot(
    d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
    mirror: &Path,
    oid: &spawn_cas::GitOid,
    reason: &str,
    what: &str,
) -> Result<spawn_host::LedgerSnapshot, String> {
    let find = || d6.ledger().get_snapshot_by_oid(oid).se();
    if let Some(snap) = find()? {
        return Ok(snap);
    }
    let hold = sources::hold_safe_mirror(mirror).se()?;
    Judge::import_bare_d6(d6, mirror, reason).ctx(format_args!(
        "import {what} into D6 project {}",
        d6.project_name()
    ))?;
    drop(hold);
    find()?.ok_or_else(|| {
        format!(
            "{what} has no snapshot row in D6 project {}",
            d6.project_name()
        )
    })
}

fn land_d6_main(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    task: &Task,
    candidate: &str,
) -> Result<(), String> {
    let workspace = sources::open_workspace_store_readonly(mirror, root, store)?;
    let d6 = workspace.d6_workspace();
    let oid = spawn_cas::GitOid::parse_hex(candidate)
        .map_err(|e| format!("landing candidate {candidate}: {e}"))?;
    let refs = d6.ledger().list_refs(Some(d6.project_name())).se()?;
    let Some(main) = refs
        .iter()
        .find(|r| r.name == "main" && r.kind == spawn_host::D6RefKind::Main)
    else {
        if project_had_d6_refs(store, d6.project_name())? {
            return Err(format!(
                "D6 project {} has prior ref history in spawn_ref_log but no live main ref; \
                 refusing to skip D6 main advancement",
                d6.project_name()
            ));
        }
        return Ok(());
    };
    let expected = main.snapshot.clone();
    let candidate_snap = ensure_landed_snapshot(
        d6,
        mirror,
        &oid,
        "landing candidate",
        &format!("the landed candidate {candidate}"),
    )?;
    if candidate_snap.id == expected
        || (!Judge::d6_is_ancestor(d6, &expected, &candidate_snap.id)?
            && Judge::d6_is_ancestor(d6, &candidate_snap.id, &expected)?)
    {
        return Ok(());
    }
    let task_base = task
        .base
        .as_deref()
        .ok_or_else(|| format!("landing task {} has no base to land", task.id))?;
    let base_oid = spawn_cas::GitOid::parse_hex(task_base)
        .map_err(|e| format!("landing base {task_base}: {e}"))?;
    ensure_landed_snapshot(
        d6,
        mirror,
        &base_oid,
        "landing base",
        &format!("the landed task {} base {task_base}", task.id),
    )?;
    let _journal_lock = d6.store().lock_refs_journal().se()?;
    let reason = if task.candidate.as_deref() == Some(candidate) {
        "d6:land"
    } else {
        "d6:upstream"
    };
    let seq = d6
        .ledger()
        .land_main_ref(
            d6.project_name(),
            "main",
            Some(&expected),
            &candidate_snap.id,
            Some(task.id),
            reason,
        )
        .se()?;
    d6.store()
        .cas()
        .append_ref_journal(&spawn_cas::JournalEntry {
            seq,
            project: d6.project_name().to_string(),
            name: "main".to_string(),
            kind: "main".to_string(),
            old_snapshot: Some(expected),
            new_snapshot: candidate_snap.id,
            git_oid: oid,
            at_ms: super::now_ms(),
        })
        .se()
}

fn verify_contracted_landing(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    task_id: i64,
    candidate: &str,
) -> Result<(), LandError> {
    if store.task_contract_held(task_id).se()?.is_none() {
        return Ok(());
    }
    let trust = crate::coord_cli::configured_trust_policy()?.ok_or_else(|| {
        format!("cannot land contracted task #{task_id}: SPAWN_TRUST_ANCHORS_FILE is not set")
    })?;
    let cas_dir = if let Ok(ws) = sources::open_workspace_store_readonly(mirror, root, store) {
        ws.d6_workspace().store().cas().root().to_path_buf()
    } else {
        let candidate_dir = crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root);
        if candidate_dir.join(spawn_cas::CAS_MARKER).is_file() {
            candidate_dir
        } else {
            crate::coord_store::cas::ContextCas::locate(None)?
        }
    };
    let (bundle, receipt) = crate::coord_cli::verify_task_chain_classified(
        store,
        Some(&cas_dir),
        task_id,
        Some(candidate),
        &trust,
    )
    .map_err(|e| match e {
        crate::coord_cli::TaskChainVerifyError::Cryptographic(m) => LandError::Cryptographic(m),
        crate::coord_cli::TaskChainVerifyError::UntrustedVerifierDigest {
            verifier,
            verifier_digest,
            gate_host,
            gate_script_sha256,
            reason,
        } => LandError::UntrustedVerifierDigest {
            verifier,
            verifier_digest,
            gate_host,
            gate_script_sha256,
            reason,
        },
        crate::coord_cli::TaskChainVerifyError::Transient(m) => LandError::Transient(m),
    })?;
    crate::coord_cli::persist_verified_chain_bundle(store, task_id, &bundle, &receipt)?;
    Ok(())
}

fn project_had_d6_refs(store: &PostgresStore, project: &str) -> Result<bool, String> {
    Ok(!store.list_ref_log_for_project(project, 1).se()?.is_empty())
}

fn recover_retired_d6_main(
    mirror: &Path,
    source: &str,
    d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
) -> Result<spawn_host::LedgerSnapshot, String> {
    let project = d6.project_name();
    let now = refresh_source_main(mirror, source)?;
    let _hold = sources::hold_safe_mirror(mirror).se()?;
    Judge::import_bare_d6(d6, mirror, MAIN_RESYNC_REASON).ctx(format_args!(
        "recover retired D6 main ref ({now}) for project {project}"
    ))?;
    d6.main_snapshot().se()?.ok_or_else(|| {
        format!(
            "D6 project {project} has prior ref history in spawn_ref_log but still has no live \
             main ref after recovery import from {source}"
        )
    })
}

fn d6_blocks(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    source: &str,
    task: &Task,
    (base, candidate): (&str, &str),
) -> Result<Option<String>, String> {
    let workspace = sources::open_workspace_store_readonly(mirror, root, store)?;
    let d6 = workspace.d6_workspace();
    let main = match d6.main_snapshot().se()? {
        Some(snap) => snap,
        None if project_had_d6_refs(store, d6.project_name())? => {
            recover_retired_d6_main(mirror, source, d6)?
        }
        None => return Ok(None),
    };
    let main = main.git_oid.to_hex();
    let mirror_path = mirror.to_string_lossy();
    let hold = sources::hold_safe_mirror(mirror).se()?;
    if main == candidate || git_is_ancestor(&mirror_path, candidate, &main) {
        return Ok(None);
    }
    if !git_is_ancestor(&mirror_path, &main, candidate) {
        let descends_base = git_is_ancestor(&mirror_path, base, candidate);
        drop(hold);
        if !(descends_base && super::train::trees_equal(mirror, &main, base)) {
            // The source's main was rewritten non-fast-forward after D6's last landing.
            // A gate accepted on the new line is the human-reviewed authorization to
            // re-anchor D6's main to that line; do it once instead of looping forever.
            match resync_d6_main(store, mirror, source, d6, &main, candidate)? {
                MainResync::Resynced { to, .. } => {
                    println!(
                        "integrate: task {}: D6 project {} main re-synced to {} onto the source's \
                         current main line so the landing can advance",
                        task.id,
                        d6.project_name(),
                        short_commit(&to)
                    );
                }
                MainResync::NotOnSourceLine { now } => {
                    return Ok(Some(format!(
                        "task {}: D6 project {}'s main {main} is on a rewritten line and the \
                         candidate {candidate} does not descend from the source's current main \
                         {now}; the accepted verdict is not on the newest source line, so it is \
                         judged again",
                        task.id,
                        d6.project_name()
                    )));
                }
                MainResync::LocalOnlyCommit { now } => {
                    return Err(format!(
                        "task {}: D6 project {}'s main {main} is an ancestor of neither the base \
                         {base} nor the candidate {candidate}, and that commit is absent from the \
                         source mirror (the source's main is now {now}): D6's main may hold \
                         unlanded local commits. Land or push that line to {source} first; then the \
                         integrator re-syncs D6's main automatically (reason {}). To force the \
                         re-sync yourself, run `spawn mission resync-d6 --id <mission-id> \
                         --root <workspace-root>` (add `--source {source}` if needed); it archives \
                         the stranded line under refs/spawn-archive and re-imports D6's main",
                        task.id,
                        d6.project_name(),
                        MAIN_RESYNC_REASON
                    ));
                }
            }
        }
    }
    let bound = store.task_landing_bound(d6.project_name(), task.id).se()?;
    Ok((!bound).then(|| UNBOUND_ACCEPTANCE.to_string()))
}

/// Re-anchor a diverged D6 `main` ref onto the source's current main line.
///
/// The Postgres ledger only allows `main` to advance along its current line
/// (`spawn_ref_land_main` requires the new snapshot to descend from the old one), so a
/// non-fast-forward rewrite cannot be expressed as an ordinary landing. The proven
/// recovery (same as the upstream diverged-sync path) is to archive the stranded line
/// in the mirror, retire the project's live refs with an audit reason, and re-import:
/// the absent `main` is bootstrapped at the mirror's current `refs/heads/main` with
/// [`MAIN_RESYNC_REASON`], and every other mirror ref is republished.
fn resync_d6_main(
    store: &PostgresStore,
    mirror: &Path,
    source: &str,
    d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
    old_main: &str,
    candidate: &str,
) -> Result<MainResync, String> {
    let mirror_path = mirror.to_string_lossy().to_string();
    let now = refresh_source_main(mirror, source)?;
    let _hold = sources::hold_safe_mirror(mirror).se()?;
    if !git_is_ancestor(&mirror_path, &now, candidate) {
        return Ok(MainResync::NotOnSourceLine { now });
    }
    if !git_has_commit(&mirror_path, old_main) {
        return Ok(MainResync::LocalOnlyCommit { now });
    }
    apply_main_resync(store, mirror, d6, old_main, &now)?;
    Ok(MainResync::Resynced { to: now })
}

/// Refresh the mirror from `source` and return its current `refs/heads/main`.
fn refresh_source_main(mirror: &Path, source: &str) -> Result<String, String> {
    sources::refresh(mirror, source)
        .map_err(|e| format!("refresh {source} before D6 main resync: {e}"))?;
    git_in(&mirror.to_string_lossy(), &["rev-parse", "refs/heads/main"])
}

/// Atomically retire live refs for `d6`'s project and bootstrap `main` at `target_oid_hex`
/// (whose snapshot must already exist in `spawn_snapshots`), then append `refs.journal`.
pub(super) fn resync_d6_main_atomic(
    store: &PostgresStore,
    d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
    target_oid_hex: &str,
    reason: &str,
) -> Result<i32, String> {
    let project = d6.project_name();
    let oid = spawn_cas::GitOid::parse_hex(target_oid_hex)
        .map_err(|e| format!("D6 resync target main {target_oid_hex}: {e}"))?;
    let snap = d6.ledger().get_snapshot_by_oid(&oid).se()?.ok_or_else(|| {
        format!(
            "rewritten source main {target_oid_hex} has no snapshot row in D6 project \
                 {project} after pre-resync import"
        )
    })?;
    let _journal_lock = d6.store().lock_refs_journal().se()?;
    let (retired_refs, seq) = store
        .resync_project_main_ref(project, &snap.id.to_string(), reason)
        .ctx(format_args!(
            "atomically retire and re-anchor D6 main ref for project {project} at {target_oid_hex}"
        ))?;
    let seq = u64::try_from(seq).map_err(|_| format!("negative spawn_ref_log seq: {seq}"))?;
    d6.store()
        .cas()
        .append_ref_journal(&spawn_cas::JournalEntry {
            seq,
            project: project.to_string(),
            name: "main".to_string(),
            kind: "main".to_string(),
            old_snapshot: None,
            new_snapshot: snap.id,
            git_oid: oid,
            at_ms: super::now_ms(),
        })
        .se()?;
    Ok(retired_refs)
}

/// Archive the stranded D6 main line, atomically re-anchor `main` at `now`, and
/// republish the remaining mirror refs with reason [`MAIN_RESYNC_REASON`].
fn apply_main_resync(
    store: &PostgresStore,
    mirror: &Path,
    d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
    old_main: &str,
    now: &str,
) -> Result<(), String> {
    let project = d6.project_name().to_string();
    let mirror_path = mirror.to_string_lossy().to_string();
    let archive = archive_diverged_main(&mirror_path, old_main)?;
    // Import the new line and all its snapshots before touching live refs.
    Judge::import_bare_d6(d6, mirror, MAIN_RESYNC_REASON).ctx(format_args!(
        "import the rewritten source main {now} into D6 project {project} for the main resync"
    ))?;
    let retired_refs = resync_d6_main_atomic(store, d6, now, MAIN_RESYNC_REASON)?;
    // Republish remaining mirror refs (branches/tags). `main` is already live at `now`,
    // so even if this follow-up import fails transiently, D6 `main` is never lost.
    Judge::import_bare_d6(d6, mirror, MAIN_RESYNC_REASON).ctx(format_args!(
        "re-import D6 refs for project {project} after the main resync"
    ))?;
    println!(
        "integrate: D6 project {project} main {} -> {} after a non-fast-forward source move \
         (reason {MAIN_RESYNC_REASON}, {retired_refs} ref(s) retired); the stranded line is \
         archived at {}",
        short_commit(old_main),
        short_commit(now),
        archive.as_deref().unwrap_or("-"),
    );
    Ok(())
}

/// Operator-facing recovery: re-anchor one source's D6 `main` onto the source's
/// current main after a non-fast-forward external move. The integrator performs the
/// same resync automatically once a gate on the new line is accepted; this verb is
/// the manual escape hatch for the refused/local-only edge.
pub(crate) fn resync_source_main(
    store: &Arc<PostgresStore>,
    root: &Path,
    source: &str,
) -> Result<Value, String> {
    let mirror = sources::ensure_mirror(root, Some(source)).se()?;
    let workspace = sources::open_workspace_store_readonly(&mirror, root, store)?;
    let d6 = workspace.d6_workspace();
    let project = d6.project_name().to_string();
    let Some(main_snap) = d6.main_snapshot().se()? else {
        if project_had_d6_refs(store, &project)? {
            let restored = recover_retired_d6_main(&mirror, source, d6)?;
            return Ok(json!({
                "resynced": true, "project": project, "source": source,
                "to": restored.git_oid.to_hex(), "reason": MAIN_RESYNC_REASON,
            }));
        }
        return Ok(json!({
            "resynced": false, "project": project, "source": source,
            "reason": "D6 has no main ref yet; the next import/hydrate bootstraps it",
        }));
    };
    let old_main = main_snap.git_oid.to_hex();
    let now = refresh_source_main(&mirror, source)?;
    if old_main == now {
        return Ok(json!({
            "resynced": false, "project": project, "source": source, "main": now,
            "reason": "D6 main already matches the source's current main",
        }));
    }
    let mirror_path = mirror.to_string_lossy().to_string();
    if git_is_ancestor(&mirror_path, &old_main, &now) {
        return Ok(json!({
            "resynced": false, "project": project, "source": source,
            "from": old_main, "to": now,
            "reason": "the move is a fast-forward; the next landing advances D6 main",
        }));
    }
    let _hold = sources::hold_safe_mirror(&mirror).se()?;
    if !git_has_commit(&mirror_path, &old_main) {
        return Err(format!(
            "D6 project {project}'s main {old_main} is absent from the source mirror \
             (source main is {now}): it may hold unlanded local commits. Land or push that \
             line to {source} first; refusing to reset it"
        ));
    }
    apply_main_resync(store, &mirror, d6, &old_main, &now)?;
    Ok(json!({
        "resynced": true, "project": project, "source": source,
        "from": old_main, "to": now, "reason": MAIN_RESYNC_REASON,
    }))
}

fn archive_diverged_main(mirror_path: &str, old_main: &str) -> Result<Option<String>, String> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let s8 = old_main.get(..8).unwrap_or(old_main);
    let archive = format!("refs/spawn-archive/d6-main-resync-{secs}-{s8}");
    git_in(mirror_path, &["update-ref", &archive, old_main])?;
    Ok(Some(archive))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Landing {
    Landed,
    Stale,
    Gone,
    Held(i64),
    PendingUpstreamPr { url: String },
}

/// Permanent chain refusal (reject out of `landing`), trust-configuration wait, or transient retryable failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LandError {
    Cryptographic(String),
    UntrustedVerifierDigest {
        verifier: String,
        verifier_digest: String,
        gate_host: Option<String>,
        gate_script_sha256: Option<String>,
        reason: String,
    },
    Transient(String),
}
impl std::fmt::Display for LandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LandError::Cryptographic(m)
            | LandError::UntrustedVerifierDigest { reason: m, .. }
            | LandError::Transient(m) => f.write_str(m),
        }
    }
}
impl From<String> for LandError {
    fn from(m: String) -> Self {
        Self::Transient(m)
    }
}
impl From<crate::sources::MainUnread> for LandError {
    fn from(e: crate::sources::MainUnread) -> Self {
        Self::Transient(String::from(e))
    }
}

pub(super) fn finish_landing(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    source: &str,
    task: &Task,
    (base, candidate): (&str, &str),
    (chain_verified, record_provenance): (bool, bool),
) -> Result<Landing, LandError> {
    if !chain_verified {
        verify_contracted_landing(store, root, mirror, task.id, candidate)?;
    }
    land_d6_main(store, root, mirror, task, candidate).map_err(|e| {
        format!(
            "task {}: D6 main was not advanced to {candidate}: {e}",
            task.id
        )
    })?;
    let event = record_id(
        store,
        &json!({"type": "task.landed", "id": task.id, "from": base, "to": candidate}),
    )?;
    if record_provenance {
        println!("integrate: task {} landed {candidate} on {source}", task.id);
    }
    for line in crate::drift::main_moved(store, source, (base, candidate), event, Some(task.id)) {
        println!("integrate: {line}");
    }
    if record_provenance {
        crate::provenance::record_land_logged(store, mirror, source, task.id, candidate);
    }
    clear_own_landing(source, candidate);
    Ok(Landing::Landed)
}

pub(super) fn land(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    source: &str,
    task: &Task,
) -> Result<Landing, LandError> {
    let Some(_lock) = store.landing_hold(task.id).se()? else {
        println!(
            "integrate: task {} is no longer landing (its mission was dropped)",
            task.id
        );
        return Ok(Landing::Gone);
    };
    let (Some(base), Some(candidate)) = (task.base.as_deref(), task.candidate.as_deref()) else {
        let mut stale = json!({
            "type": "task.gated", "id": task.id, "verdict": "stale", "revision": task.revisions,
            "inputs": inputs::known(task.base.as_deref(), task.candidate.as_deref()),
        });
        if task.base.is_some() && store.commit_map_size().se()? > 0 {
            stale["reason"] = json!(DROPPED_CANDIDATE);
        }
        return record(store, &stale)
            .map(|()| Landing::Stale)
            .map_err(LandError::from);
    };
    if let Some(hold) = store.active_hold(source).se()? {
        return land_held(store, root, mirror, source, task, (base, candidate), hold);
    }
    materialize_before_ancestry(store, root, mirror, source, candidate)?;
    if let Some(reason) = foreign(mirror, source, base, candidate)? {
        println!("integrate: task {}: {reason}; judging again", task.id);
        return judged_again(store, task, (base, candidate), Some(&reason))
            .map_err(LandError::from);
    }
    let policy = super::upstream::UpstreamPolicy::detect(source);
    if matches!(
        policy,
        super::upstream::UpstreamPolicy::GitHubSingleTruth { .. }
            | super::upstream::UpstreamPolicy::GraftPrimary { .. }
    ) {
        if let Some(reason) = d6_blocks(store, root, mirror, source, task, (base, candidate))? {
            println!("integrate: task {}: {reason}; judging again", task.id);
            return judged_again(store, task, (base, candidate), Some(&reason))
                .map_err(LandError::from);
        }
        verify_contracted_landing(store, root, mirror, task.id, candidate)?;
        return super::upstream::land_upstream(
            (store, root, mirror, source),
            task,
            (base, candidate),
            &policy,
        )
        .map_err(LandError::from);
    }
    let mirror_path = mirror.to_string_lossy();
    let (branch, before) = source_head(source)?;
    let (pushed, chain_verified) = if before == base {
        if let Some(reason) = d6_blocks(store, root, mirror, source, task, (base, candidate))? {
            println!("integrate: task {}: {reason}; judging again", task.id);
            return judged_again(store, task, (base, candidate), Some(&reason))
                .map_err(LandError::from);
        }
        verify_contracted_landing(store, root, mirror, task.id, candidate)?;
        let _hold = sources::hold_safe_mirror(mirror).se()?;
        let ok = push_lease(&mirror_path, source, &branch, base, candidate).is_ok();
        if ok {
            record_own_landing(source, candidate, task.id);
        }
        (ok, true)
    } else {
        (false, false)
    };
    let (_, now) = source_head(source)?;
    if !pushed && now != candidate {
        sources::refresh(mirror, source)?;
        let under = {
            let _hold = sources::hold_safe_mirror(mirror).se()?;
            git_is_ancestor(&mirror_path, candidate, &now)
        };
        if !under {
            println!(
                "integrate: task {}: {branch} moved to {now}; judging again",
                task.id
            );
            return judged_again(store, task, (base, candidate), None).map_err(LandError::from);
        }
        println!(
            "integrate: task {}: {candidate} is already under {branch} ({now})",
            task.id
        );
    } else if let Ok(_hold) = sources::hold_safe_mirror(mirror) {
        let _ = git_in(&mirror_path, &["update-ref", "refs/heads/main", candidate]);
    }
    finish_landing(
        store,
        root,
        mirror,
        source,
        task,
        (base, candidate),
        (chain_verified, true),
    )
}

pub(super) fn judged_again(
    store: &PostgresStore,
    task: &Task,
    (base, candidate): (&str, &str),
    reason: Option<&str>,
) -> Result<Landing, String> {
    let mut stale = json!({
        "type": "task.gated", "id": task.id, "verdict": "stale", "revision": task.revisions,
        "inputs": inputs::known(Some(base), Some(candidate)),
    });
    if let Some(reason) = reason {
        stale["reason"] = json!(reason);
    }
    record(store, &stale).map(|()| Landing::Stale)
}

pub(super) fn foreign(
    mirror: &Path,
    source: &str,
    base: &str,
    candidate: &str,
) -> Result<Option<String>, String> {
    let mirror_path = mirror.to_string_lossy();
    let hold_mirror = || sources::hold_safe_mirror(mirror).se();
    let mut held = hold_mirror()?;
    if !git_has_commit(&mirror_path, base) || !git_has_commit(&mirror_path, candidate) {
        drop(held);
        sources::refresh(mirror, source)?;
        held = hold_mirror()?;
        if !git_has_commit(&mirror_path, base) {
            return Ok(Some(format!(
                "the base {base} is an unknown commit (in neither the commit map nor the source)"
            )));
        }
        if !git_has_commit(&mirror_path, candidate) {
            return Ok(None);
        }
    }
    let descends = git_is_ancestor(&mirror_path, base, candidate);
    drop(held);
    Ok((!descends)
        .then(|| format!("the candidate {candidate} does not descend from its base {base}")))
}

fn land_held(
    store: &Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    source: &str,
    task: &Task,
    (base, candidate): (&str, &str),
    hold: i64,
) -> Result<Landing, LandError> {
    let (branch, now) = source_head(source)?;
    let _ = sources::refresh(mirror, source);
    if now != candidate {
        let _ = place_candidate(store, root, mirror, candidate)?;
    }
    let under_main = now == candidate || {
        let _hold = sources::hold_safe_mirror(mirror).se()?;
        git_is_ancestor(&mirror.to_string_lossy(), candidate, &now)
    };
    if under_main {
        println!(
            "integrate: task {}: {candidate} is already under {branch} ({now}), from before \
             hold {hold}",
            task.id
        );
        return finish_landing(
            store,
            root,
            mirror,
            source,
            task,
            (base, candidate),
            (false, false),
        );
    }
    if store.task_held(task.id, hold, source).se()?.is_some() {
        println!(
            "integrate: task {} waits behind the owner's hold {hold} on {source}: nothing lands \
             there until a record ends it",
            task.id
        );
    }
    Ok(Landing::Held(hold))
}

pub(super) enum Reading {
    Judge(String),
    Nothing,
    Halted,
}

pub(super) fn read_main(
    store: &PostgresStore,
    mission: &Mission,
    source: &str,
    mirror: &Path,
    pending: &std::collections::HashMap<String, i64>,
) -> Result<Reading, String> {
    let main = match sources::refresh_ref(mirror, source, "refs/heads/main") {
        Ok(main) => main,
        Err(error) => {
            eprintln!("integrate: mission {}: {error}", mission.id);
            return Ok(Reading::Nothing);
        }
    };
    let Some(baseline) = mission.baseline.as_deref().filter(|b| *b != main) else {
        return Ok(Reading::Judge(main));
    };
    if let Some(request) = pending.get(source) {
        println!(
            "integrate: mission {}: the source's main is {main}, its baseline {baseline}; no \
             halt while the owner's landing (request {request}) is pending",
            mission.id
        );
        return Ok(Reading::Nothing);
    }
    if let Some(hold) = mission.hold {
        println!(
            "integrate: mission {}: the source's main is {main}, its baseline {baseline}; no \
             halt while the owner holds the source (hold {hold})",
            mission.id
        );
        return Ok(Reading::Nothing);
    }
    let mirror_str = mirror.to_string_lossy();
    if git_is_ancestor(&mirror_str, baseline, &main) {
        if is_own_landing(Some(store), source, mirror, &main) {
            println!(
                "integrate: mission {}: source main {} is an own landing awaiting task.landed; \
                 skipping source.moved",
                mission.id,
                short_commit(&main)
            );
            return Ok(Reading::Nothing);
        }
        let ev = record_id(
            store,
            &json!({
                "type": "source.moved", "source": source, "from": baseline, "to": main,
                "by": "upstream",
            }),
        )?;
        println!(
            "integrate: mission {}: synced fast-forward main {} -> {} without halt",
            mission.id,
            short_commit(baseline),
            short_commit(&main)
        );
        for line in crate::drift::main_moved(store, source, (baseline, &main), ev, None) {
            println!("integrate: {line}");
        }
        return Ok(Reading::Judge(main));
    }
    let reason = format!("the source's main is {main}, but the last landing left {baseline}");
    record(
        store,
        &json!({
            "type": "mission.halted", "id": mission.id, "reason": reason,
            "cause": "main_moved", "source": source, "from": baseline, "to": main,
        }),
    )?;
    println!("integrate: mission {} HALTED: {reason}", mission.id);
    Ok(Reading::Halted)
}

pub(super) fn solved_on_base(
    store: &PostgresStore,
    mission: &Mission,
    task: &Task,
    scenario: Option<&Path>,
    base: &str,
    log: &str,
) -> Result<(), String> {
    let objective = task
        .objective
        .ok_or("an objective task without its objective")?;
    let scenario = scenario
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let solved = store
        .integrator_record(&json!({
            "type": "objective.solved", "id": mission.id, "objective": objective,
            "task": task.id, "scenario": scenario, "base": base, "log": log,
        }))
        .se()?;
    stop_worker(store, task, "integrate-solved")?;
    let reason = format!(
        "objective {objective} is solved on the base: {scenario} passes at {base}, so task \
         #{} ends without a rejection",
        task.id
    );
    store
        .integrator_record(&json!({
            "type": "task.cancelled", "id": task.id, "solved": solved, "reason": reason,
        }))
        .se()?;
    println!("integrate: mission {}: {reason}", mission.id);
    Ok(())
}

pub(super) fn reject_or_solve_empty(
    root: &Path,
    sink: &super::VerdictSink<'_>,
    scenario: Option<&Path>,
    log: &str,
) -> Result<(), String> {
    let req = sink.req;
    if scenario.is_some()
        && req
            .task
            .objective
            .is_some_and(|obj| !crate::objectives::recurring(Some(root), req.mission, obj))
    {
        solved_on_base(req.store, req.mission, req.task, scenario, req.main, log)
    } else {
        sink.rejected("the work changes nothing on main", "")
    }
}

pub(super) fn unlandable(source: &str) -> Option<String> {
    (!source.starts_with('/')).then(|| {
        format!(
            "its source {source} is remote: agents' branches reach only a directory on this \
             host, so its work never lands"
        )
    })
}

pub(super) fn landing_elsewhere(missions: &[Mission], mission: &Mission) -> Option<(i64, i64)> {
    missions
        .iter()
        .filter(|other| other.id != mission.id && other.source == mission.source)
        .find_map(|other| other.in_flight().map(|task| (other.id, task.id)))
}

static STRIP_INDEX_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempIndexDir(PathBuf);

impl Drop for TempIndexDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_temp_index_dir() -> Result<TempIndexDir, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let seq = STRIP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "spawn-strip-handoff-{}-{nanos:x}-{seq}",
        std::process::id()
    ));
    super::retained::create_dir_0700(&path)?;
    let guard = TempIndexDir(path);
    super::retained::create_dir_0700(&guard.0.join("wt"))?;
    Ok(guard)
}

fn run_git_with_index(
    mirror_path: &str,
    index_file: &Path,
    args: &[&str],
) -> Result<String, String> {
    let cmd = args.first().copied().unwrap_or_default();
    let output = sources::controller_git()
        .args(["--git-dir", mirror_path])
        .args(args)
        .env("GIT_INDEX_FILE", index_file)
        .output()
        .map_err(|e| format!("run git {cmd}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {cmd}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn parse_ls_tree_entry(line: &str) -> Result<(&str, &str, &str), String> {
    let (meta, _) = line
        .split_once('\t')
        .ok_or_else(|| format!("unexpected git ls-tree output {line:?}"))?;
    let mut parts = meta.split_whitespace();
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(mode), Some(kind), Some(oid), None) => Ok((mode, kind, oid)),
        _ => Err(format!("malformed git ls-tree metadata {meta:?}")),
    }
}

fn remove_git_index_path(
    mirror_path: &str,
    empty_wt: &Path,
    index_file: &Path,
    tree: &str,
    entry_line: &str,
    path: &str,
) -> Result<(), String> {
    let wt = empty_wt.to_string_lossy();
    let mut args = vec![
        "--work-tree",
        wt.as_ref(),
        "update-index",
        "--force-remove",
        "--",
    ];
    let nested;
    if entry_line.trim_start().starts_with("040000 ") {
        nested = git_in(
            mirror_path,
            &["ls-tree", "-r", "-z", "--name-only", tree, "--", path],
        )?;
        let names: Vec<&str> = nested.split('\0').filter(|s| !s.is_empty()).collect();
        if names.is_empty() {
            return Ok(());
        }
        args.extend(names);
    } else {
        args.push(path);
    }
    run_git_with_index(mirror_path, index_file, &args).map(|_| ())
}

pub(super) fn strip_handoff_from_git_tree(
    mirror_path: &str,
    main: &str,
    tree: &str,
) -> Result<String, String> {
    let handoff = spawn_core::coord::handoff::HANDOFF_PATH;
    let tree_entry = git_in(mirror_path, &["ls-tree", tree, "--", handoff])?;
    let main_entry = git_in(mirror_path, &["ls-tree", main, "--", handoff])?;
    let (tree_trimmed, main_trimmed) = (tree_entry.trim(), main_entry.trim());
    if tree_trimmed == main_trimmed {
        return Ok(tree.to_string());
    }
    let temp_dir = create_temp_index_dir()?;
    let (empty_wt, index_file) = (temp_dir.0.join("wt"), temp_dir.0.join("index"));
    run_git_with_index(mirror_path, &index_file, &["read-tree", tree])?;
    if main_trimmed.is_empty() {
        remove_git_index_path(
            mirror_path,
            &empty_wt,
            &index_file,
            tree,
            tree_trimmed,
            handoff,
        )?;
    } else {
        let (mode, kind, oid) = parse_ls_tree_entry(main_trimmed)?;
        if !tree_trimmed.is_empty() && (kind == "tree" || tree_trimmed.starts_with("040000 ")) {
            remove_git_index_path(
                mirror_path,
                &empty_wt,
                &index_file,
                tree,
                tree_trimmed,
                handoff,
            )?;
        }
        if kind == "tree" {
            run_git_with_index(
                mirror_path,
                &index_file,
                &["read-tree", &format!("--prefix={handoff}/"), oid],
            )?;
        } else {
            run_git_with_index(
                mirror_path,
                &index_file,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("{mode},{oid},{handoff}"),
                ],
            )?;
        }
    }
    run_git_with_index(mirror_path, &index_file, &["write-tree"])
}

fn read_spawn_dir(
    store: &spawn_host::CasMerkleStore,
    root: &spawn_cas::Tree,
) -> Result<Option<spawn_cas::Tree>, String> {
    let Some(entry) = root
        .entries
        .iter()
        .find(|e| e.name == b".spawn" && e.kind == spawn_cas::TreeEntryKind::Dir)
    else {
        return Ok(None);
    };
    store
        .read_tree_cached(&spawn_cas::Digest::from_raw_sha256(entry.id))
        .map(Some)
        .map_err(|e| format!("read D6 .spawn tree: {e}"))
}

pub(super) fn strip_handoff_from_d6_tree(
    store: &spawn_host::CasMerkleStore,
    main_tree: &spawn_cas::Digest,
    candidate_tree: &spawn_cas::Digest,
) -> Result<spawn_cas::Digest, String> {
    if main_tree == candidate_tree {
        return Ok(candidate_tree.clone());
    }
    let main_root = store
        .read_tree_cached(main_tree)
        .map_err(|e| format!("read D6 main tree: {e}"))?;
    let mut cand_root = store
        .read_tree_cached(candidate_tree)
        .map_err(|e| format!("read D6 candidate tree: {e}"))?;
    let find_handoff = |tree: &Option<spawn_cas::Tree>| {
        tree.as_ref().and_then(|t| {
            t.entries
                .iter()
                .find(|e| e.name == b"handoff.json")
                .cloned()
        })
    };
    let main_spawn = read_spawn_dir(store, &main_root)?;
    let cand_spawn = read_spawn_dir(store, &cand_root)?;
    let main_handoff = find_handoff(&main_spawn);
    if main_handoff == find_handoff(&cand_spawn) {
        return Ok(candidate_tree.clone());
    }
    let mut spawn_entries = cand_spawn.map_or_else(Vec::new, |t| t.entries);
    spawn_entries.retain(|e| e.name != b"handoff.json");
    if let Some(entry) = main_handoff {
        spawn_entries.push(entry);
    }
    cand_root.entries.retain(|e| e.name != b".spawn");
    if !spawn_entries.is_empty() {
        let new_spawn = spawn_cas::Tree::from_entries(spawn_entries)
            .map_err(|e| format!("build D6 .spawn tree: {e}"))?;
        let new_spawn_digest = store
            .put_tree_cached(&new_spawn)
            .map_err(|e| format!("write D6 .spawn tree: {e}"))?;
        cand_root.entries.push(spawn_cas::TreeEntry::dir(
            b".spawn".to_vec(),
            &new_spawn_digest,
        ));
    }
    let new_root = spawn_cas::Tree::from_entries(cand_root.entries)
        .map_err(|e| format!("build D6 landing root tree: {e}"))?;
    store
        .put_tree_cached(&new_root)
        .map_err(|e| format!("write D6 landing root tree: {e}"))
}

#[cfg(test)]
#[path = "landing_tests.rs"]
mod tests;
