//! Moving main: whether main moved under a judging, the landing's
//! candidate, message and merged tree, the landing commit, landing a
//! task's work and a held landing, and reading main for a landing. Moved
//! here from integrate.rs unchanged (S3 of the split). integrate.rs
//! re-exports what it and its test modules use, so every name resolves
//! inside `integrate` as it did.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::{Mission, Task, git, inputs, record, record_id, source_head, stop_worker};
use crate::sources;

/// The main of `source` now, when it is no longer `main` (the base a gate
/// judged): one `ls-remote`, as the landing reads it ([`source_head`]).
/// `None` when main is still `main`. The read's error when it fails: then
/// the verdict is recorded as it was found, as before this check, with the
/// error as its `main_read` (main was never checked). A source that cannot
/// be read leaves no task unrecorded, and is no reason to judge again.
pub(super) fn main_moved(source: &str, main: &str) -> Result<Option<String>, String> {
    crate::gate::validate_revision("base", main)?;
    let (_, now) = source_head(source)?;
    Ok((now != main).then_some(now))
}

/// The `stale` record of a gate whose base `main` is no longer main (`now`):
/// what it `found` (the verdict it would have been) and that verdict's
/// reason, never counted. Supply PA's mission 6 (2026-11-09): a gate started
/// on ab21a25, main moved to 513a34e at 09:00:35, and at 09:20:54 its host
/// fault was capped as the third abort in a row and halted the mission.
pub(super) fn stale_on_main_move(main: &str, now: &str, found: &str, reason: &str) -> Value {
    let said = if reason.is_empty() {
        String::new()
    } else {
        format!(" ({})", crate::text_util::one_line(reason, 300))
    };
    json!({"type": "task.gated", "verdict": "stale", "base": main, "main_now": now,
    "found": found,
    "reason": format!(
        "main moved from {} to {} while the gate ran: its {found}{said} is no verdict on \
         the new main; judged again",
        short_commit(main),
        short_commit(now)
    )})
}

/// A commit's first 12 characters, as the integrator's messages name them.
pub(super) fn short_commit(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The commit that lands `branch` (the agent's pushed head, in the mirror)
/// on `main`, with `message` ([`landing_message`]), or `None` when the two
/// conflict. Always one new merge commit: first parent `main` (the base the
/// gate judges against), second parent `branch`, so main's first-parent line
/// is one commit per landing and every checkpoint stays reachable through
/// the second parents. Its tree is the branch's when main is in it, and the
/// merge of both by main's merge rules otherwise. Never the branch head
/// itself, so a head that names a large-file manifest lands without it.
/// Only objects are written, never a ref: the agent's `refs/heads/<agent>`
/// stays the Bridge's, and `spawn/<agent>` catches up with a landing through
/// the Bridge's next merge of main, which its pusher pushes like any
/// checkpoint. Everything is read and written under one hold of the mirror
/// while it is a mirror of its own ([`sources::hold_safe_mirror`]): a
/// mirror that is not one (a link at its path, or in it, or borrowed
/// objects) is an error before git runs, and nothing is written through it.
pub(super) fn landing_candidate(
    mirror_path: &str,
    main: &str,
    branch: &str,
    message: &str,
) -> Result<Option<String>, String> {
    let hold =
        sources::hold_safe_mirror(Path::new(mirror_path)).map_err(|error| error.to_string())?;
    let main_is_in = git(&[
        "--git-dir",
        mirror_path,
        "merge-base",
        "--is-ancestor",
        main,
        branch,
    ])
    .is_ok();
    let tree = if main_is_in {
        git(&[
            "--git-dir",
            mirror_path,
            "rev-parse",
            &format!("{branch}^{{tree}}"),
        ])?
    } else {
        // Main moved since the worker started: land the merge of both, by
        // main's merge rules (a bare repository reads no in-tree
        // .gitattributes otherwise), as main is merged into agents' branches.
        let output = sources::controller_git()
            .args([
                "--git-dir",
                mirror_path,
                &format!("--attr-source={main}"),
                "merge-tree",
                "--write-tree",
                main,
                branch,
            ])
            .output()
            .map_err(|error| format!("run git merge-tree: {error}"))?;
        let Some(tree) = merged_tree(
            output.status.code(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )?
        else {
            return Ok(None);
        };
        tree
    };
    let message = with_change_trailers(
        message,
        &change_trailers(mirror_path, main, branch, message),
    );
    commit_landing_held(
        &hold,
        mirror_path,
        &[&tree, "-p", main, "-p", branch, "-m", &message],
    )
    .map(Some)
}

/// The `Spawn-Change` trailer lines of the landing of `branch` on `main`
/// whose message is `message` (decision D1): one `change_id` per source
/// Change the landing includes. A landing includes its task's `edit`
/// Change when its branch brings in at least one `spawn checkpoint`
/// commit: the indexer records each such checkpoint under the landing's
/// `Spawn-Task` (docs/provenance.md). The domain is `git:<source>`, the
/// source as the mission names it, which the mirror was cloned from
/// (`remote.origin.url`, as [`sources::ensure_mirror`] gave it to git):
/// [`landing_message`] is given no source, so the lines are added here,
/// where the message becomes the commit. None for a message without a
/// `Spawn-Task`, a mirror with no origin, or a git that fails: a trailer is
/// never a reason not to land.
pub(super) fn change_trailers(
    mirror_path: &str,
    main: &str,
    branch: &str,
    message: &str,
) -> Vec<String> {
    let Some(task) = crate::provenance::index::trailers(message).task else {
        return Vec::new();
    };
    let Ok(source) = git(&[
        "--git-dir",
        mirror_path,
        "config",
        "--get",
        "remote.origin.url",
    ]) else {
        return Vec::new();
    };
    if source.is_empty() {
        return Vec::new();
    }
    let Ok(subjects) = git(&[
        "--git-dir",
        mirror_path,
        "log",
        "--format=%s",
        branch,
        &format!("^{main}"),
        "--",
    ]) else {
        return Vec::new();
    };
    if subjects
        .lines()
        .any(|subject| crate::provenance::index::checkpoint_execution(subject).is_some())
    {
        vec![crate::provenance::source_change(&source, task)]
    } else {
        Vec::new()
    }
}

/// `message` (a [`landing_message`], its trailers last) with one
/// `Spawn-Change: <change_id>` line for each of `changes` after its last
/// trailer, so the last trailer line is a `Spawn-Change` (D1).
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

/// Characters of a report's summary a landing's message holds at most.
pub(super) const SUMMARY_CHARS: usize = 3000;

/// Characters of a brief's first line a landing's first line holds at most.
pub(super) const TITLE_CHARS: usize = 100;

/// The message of `task`'s landing of `head`: what landed, from the record
/// alone (never a workspace). The first line holds the objective's title
/// (the brief's first line, `Objective <id>: <title>`) and names the
/// objective and the task, or, for a task without an objective, the brief's
/// first non-empty line and the task. After a blank line, the report's
/// `## What changed` section (the whole report when it has none), bounded,
/// with every line that could read as a `Spawn-` trailer indented. Last, the
/// integrator's own trailers. The `Spawn-Change` lines, which need the
/// source, follow them as the last trailer lines: [`landing_candidate`]
/// adds them ([`change_trailers`], [`with_change_trailers`]).
pub(crate) fn landing_message(task: &Task, head: &str) -> String {
    let first = task
        .brief
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut subject = match task.objective {
        Some(objective) => {
            let title = first
                .strip_prefix(&format!("Objective {objective}:"))
                .map_or(first, str::trim);
            let title = cut(title, TITLE_CHARS);
            if title.is_empty() {
                format!("Land objective {objective}, task {}", task.id)
            } else {
                format!("{title} (objective {objective}, task {})", task.id)
            }
        }
        None if first.is_empty() => format!("Land task {}", task.id),
        None => format!("{} (task {})", cut(first, TITLE_CHARS), task.id),
    };
    if subject.to_ascii_lowercase().starts_with("spawn checkpoint") {
        subject = format!("Land {subject}");
    }
    let mut message = subject;
    message.push_str("\n\n");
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
    let message = message.trim_end().to_string();
    let mut trailers = format!("Spawn-Task: {}\n", task.id);
    if let Some(objective) = task.objective {
        let _ = writeln!(trailers, "Spawn-Objective: {objective}");
    }
    let _ = writeln!(trailers, "Spawn-Head: {head}");
    format!("{message}\n\n{trailers}")
}

/// What a landing's message quotes of `report`: its `## What changed`
/// section, or the whole report when it has none (or an empty one),
/// trimmed and cut to [`SUMMARY_CHARS`].
fn report_summary(report: &str) -> String {
    fn heading(line: &str) -> Option<&str> {
        let level = line.bytes().take_while(|&byte| byte == b'#').count();
        (1..=2)
            .contains(&level)
            .then(|| line[level..].trim().trim_end_matches(':').trim())
    }
    let mut lines = report.lines();
    let mut section = None;
    if lines.any(|line| heading(line).is_some_and(|text| text.eq_ignore_ascii_case("what changed")))
    {
        let body: Vec<&str> = lines.take_while(|line| heading(line).is_none()).collect();
        let body = body.join("\n");
        if !body.trim().is_empty() {
            section = Some(body);
        }
    }
    let text = section.as_deref().unwrap_or(report).trim();
    let summary = cut(text, SUMMARY_CHARS);
    if summary.len() < text.len() {
        format!("{summary}\n[the report continues]")
    } else {
        summary.to_string()
    }
}

/// `text` cut to at most `limit` characters, on a character boundary.
pub(super) fn cut(text: &str, limit: usize) -> &str {
    text.char_indices()
        .nth(limit)
        .map_or(text, |(at, _)| text[..at].trim_end())
}

/// What `git merge-tree --write-tree` said, from its exit code (`None`: no
/// code, killed by a signal) and output: `Ok(Some(tree))` for a clean merge,
/// `Ok(None)` for a conflict (exit 1, the only code git gives one), and any
/// other failure an error with git's own message. A git that cannot run the
/// merge (an unknown option, a crash) says nothing about the work: it must
/// reach the operator, never send the worker after conflicts that do not
/// exist.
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
                |code| format!("exited {code}"),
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

/// Name and email of the author and committer of every landing commit.
pub(super) const LANDING_IDENTITY: (&str, &str) = ("spawn-integrate", "integrate@localhost");

/// [`commit_landing`] in a mirror its caller holds (`_hold`,
/// [`sources::hold_safe_mirror`]): the landing's merge ([`landing_candidate`]).
fn commit_landing_held(
    _hold: &sources::MirrorHold,
    mirror_path: &str,
    arguments: &[&str],
) -> Result<String, String> {
    commit_landing(mirror_path, arguments)
}

/// `git commit-tree <arguments>` in the repository `mirror_path`, authored
/// and committed as [`LANDING_IDENTITY`] and unsigned: a landing never
/// depends on the host's git configuration (no identity in `~/.gitconfig`,
/// another one there or in the environment, `commit.gpgSign`). The identity
/// goes in the environment, which git takes over any configuration. It
/// takes no hold: a mirror's landing is written under its caller's
/// ([`commit_landing_held`]); the owner's merge is written in the owner's
/// source itself (`owner_merge`), which is no mirror of this root's and may
/// borrow its objects.
pub(super) fn commit_landing(mirror_path: &str, arguments: &[&str]) -> Result<String, String> {
    let (name, email) = LANDING_IDENTITY;
    let output = sources::controller_git()
        .args(["--git-dir", mirror_path, "commit-tree", "--no-gpg-sign"])
        .args(arguments)
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", email)
        .output()
        .map_err(|error| format!("run git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git commit-tree: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// What [`place_candidate`] found.
enum CandidatePlace {
    /// The mirror holds the commit (or D6 did, and the border put it there).
    Present,
    /// Neither the mirror nor D6 knows the commit; the mission that looked.
    Absent { project: String },
}

/// Put the landing candidate's objects into the mirror, saying whether it
/// is there at all. A candidate the git side made ([`landing_candidate`])
/// is there already; a D6-native one (`Judge::d6_landing_candidate`) is
/// recorded in the ledger and CAS only, and is materialized by the border.
/// A row D6 recorded whose `spawn-commit-v2` object is gone fails here,
/// naming the project, the mission's reference, the Git OID and the
/// missing digest (`D6Workspace::try_resolve_snapshot`): it is never
/// substituted by a canonical id it does not have.
fn place_candidate(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    candidate: &str,
) -> Result<CandidatePlace, String> {
    // Read and written under one hold of the mirror while it is a mirror
    // of its own ([`sources::hold_safe_mirror`]): nothing is materialized
    // through a link at its path.
    let _hold = sources::hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
    let mirror_path = mirror.to_string_lossy().to_string();
    if git(&[
        "--git-dir",
        &mirror_path,
        "cat-file",
        "-e",
        &format!("{candidate}^{{commit}}"),
    ])
    .is_ok()
    {
        return Ok(CandidatePlace::Present);
    }
    let workspace = sources::open_workspace_store_readonly(mirror, root, store)?;
    let d6 = workspace.d6_workspace();
    let Some(snap) = d6.try_resolve_snapshot(candidate).map_err(|error| {
        format!(
            "landing candidate {candidate} of mission {}: {error}",
            d6.project_name()
        )
    })?
    else {
        return Ok(CandidatePlace::Absent {
            project: d6.project_name().to_string(),
        });
    };
    spawn_host::GitBorderAdapter::new()
        .materialize_snapshot(d6.store(), Some(d6.ledger().as_ref()), mirror, &snap.id)
        .map_err(|error| {
            format!(
                "materialize landing candidate {candidate} of mission {} in {}: {error}",
                d6.project_name(),
                mirror.display()
            )
        })?;
    Ok(CandidatePlace::Present)
}

/// Put the landing candidate's objects into the mirror before the push
/// reads it, where the candidate must exist on one side or the other.
pub(super) fn materialize_candidate(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    candidate: &str,
) -> Result<(), String> {
    match place_candidate(store, root, mirror, candidate)? {
        CandidatePlace::Present => Ok(()),
        CandidatePlace::Absent { project } => Err(format!(
            "landing candidate {candidate} of mission {project} is in neither the source nor D6"
        )),
    }
}

/// Put the landing candidate into the mirror for the ancestry check: a
/// D6-native candidate is materialized from CAS; a candidate only the
/// source has is fetched once and then materialized. Failing loudly when
/// neither can, instead of treating the missing commit as "unknown" and
/// skipping the check.
fn materialize_before_ancestry(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    source: &str,
    candidate: &str,
) -> Result<(), String> {
    match materialize_candidate(store, root, mirror, candidate) {
        Ok(()) => Ok(()),
        Err(first) => {
            sources::refresh(mirror, source).map_err(|error| format!("{first}; {error}"))?;
            materialize_candidate(store, root, mirror, candidate)
                .map_err(|error| format!("{first}; after refresh: {error}"))
        }
    }
}

/// Advance the mission's D6 `main` to a landed candidate (the gate's ref,
/// moved through the accepted landing path). Idempotent: a main already at
/// the candidate, or already containing it, is left alone; a task id on a
/// mission whose candidate is not the project's fails the SQL authorization.
/// A failure here keeps the task `landing`: it is never recorded landed
/// while D6's main is behind the source's, and the next pass retries.
fn advance_d6_main(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    task: &Task,
    candidate: &str,
) -> Result<(), String> {
    land_d6_main(store, root, mirror, task, candidate).map_err(|error| {
        format!(
            "task {}: D6 main was not advanced to {candidate}: {error}",
            task.id
        )
    })
}

/// The snapshot at `oid` in this D6 project's ledger, importing `mirror`
/// when the row is absent: the gate may have judged a source main D6 had not
/// imported yet, and the landing pushed, so the mirror holds the candidate
/// as main and the base as its ancestor. An import never moves an existing
/// D6 main. `what` names the absent row in the error when an import leaves
/// it absent; a row that exists is never imported over. The import reads
/// the mirror under a hold of it while it is a mirror of its own
/// ([`sources::hold_safe_mirror`]): nothing is imported into D6 from a
/// repository a link at its path leads to.
pub(super) fn ensure_landed_snapshot(
    d6: &spawn_host::D6Workspace<spawn_host::DynRefLedger>,
    mirror: &Path,
    oid: &spawn_cas::GitOid,
    reason: &str,
    what: &str,
) -> Result<spawn_host::LedgerSnapshot, String> {
    let find = || {
        d6.ledger()
            .get_snapshot_by_oid(oid)
            .map_err(|error| error.to_string())
    };
    if let Some(snap) = find()? {
        return Ok(snap);
    }
    let hold = sources::hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
    spawn_host::GitBorderAdapter::new()
        .import_bare_repo(
            d6.store(),
            d6.ledger().as_ref(),
            d6.project_name(),
            mirror,
            reason,
        )
        .map_err(|error| {
            format!(
                "import {what} into D6 project {}: {error}",
                d6.project_name()
            )
        })?;
    drop(hold);
    find()?.ok_or_else(|| {
        format!(
            "{what} has no snapshot row in D6 project {}",
            d6.project_name()
        )
    })
}

fn land_d6_main(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    task: &Task,
    candidate: &str,
) -> Result<(), String> {
    let workspace = sources::open_workspace_store_readonly(mirror, root, store)?;
    let d6 = workspace.d6_workspace();
    let oid = spawn_cas::GitOid::parse_hex(candidate)
        .map_err(|error| format!("landing candidate {candidate}: {error}"))?;
    let refs = d6
        .ledger()
        .list_refs(Some(d6.project_name()))
        .map_err(|error| error.to_string())?;
    let Some(main) = refs
        .iter()
        .find(|row| row.name == "main" && row.kind == spawn_host::D6RefKind::Main)
    else {
        // A git-only project: the candidate is not a D6 snapshot, and the
        // project owns no D6 main to advance.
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
    if main_holds(d6.ledger().as_ref(), &candidate_snap.id, &expected)? {
        return Ok(());
    }
    let task_base = task
        .base
        .as_deref()
        .ok_or_else(|| format!("landing task {} has no base to land", task.id))?;
    let base_oid = spawn_cas::GitOid::parse_hex(task_base)
        .map_err(|error| format!("landing base {task_base}: {error}"))?;
    ensure_landed_snapshot(
        d6,
        mirror,
        &base_oid,
        "landing base",
        &format!("the landed task {} base {task_base}", task.id),
    )?;
    let _journal_lock = d6
        .store()
        .lock_refs_journal()
        .map_err(|error| error.to_string())?;
    let seq = d6
        .ledger()
        .land_main_ref(
            d6.project_name(),
            "main",
            Some(&expected),
            &candidate_snap.id,
            Some(task.id),
            "d6:land",
        )
        .map_err(|error| error.to_string())?;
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
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Whether D6 `main` already holds `candidate`: it is main, or one of main's
/// recorded ancestors. An accepted landing's candidate descends from main
/// (its base, or a main behind it), and the walk back from the candidate
/// finds main within the task's own commits: then main cannot hold it, and
/// the walk back from main, which reads the whole history one ledger row at
/// a time (2026-12-01: ~5,600 reads, about 17 minutes over the remote
/// database, at every landing), is never made.
fn main_holds(
    ledger: &dyn spawn_host::RefLedger,
    candidate: &spawn_cas::Digest,
    main: &spawn_cas::Digest,
) -> Result<bool, String> {
    if candidate == main {
        return Ok(true);
    }
    if d6_reaches(ledger, main, candidate)? {
        return Ok(false);
    }
    d6_reaches(ledger, candidate, main)
}

/// Whether `target` is `tip` or one of its recorded ancestors (ledger rows
/// only: a missing row is not a path).
fn d6_reaches(
    ledger: &dyn spawn_host::RefLedger,
    target: &spawn_cas::Digest,
    tip: &spawn_cas::Digest,
) -> Result<bool, String> {
    use std::collections::{HashSet, VecDeque};
    if target == tip {
        return Ok(true);
    }
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    seen.insert(tip.clone());
    queue.push_back(tip.clone());
    while let Some(id) = queue.pop_front() {
        if &id == target {
            return Ok(true);
        }
        if let Some(row) = ledger
            .get_snapshot(&id)
            .map_err(|error| error.to_string())?
        {
            for parent in row.parents {
                if seen.insert(parent.clone()) {
                    queue.push_back(parent);
                }
            }
        }
    }
    Ok(false)
}

/// Refuses to move `refs/heads/main` for any contracted task whose full chain
/// fails cryptographic verification (`spawn_core::coord::verify_chain`) or
/// lacks a configured `SPAWN_TRUST_ANCHORS_FILE`. Uncontracted tasks pass through.
fn verify_contracted_landing(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    task_id: i64,
    candidate: &str,
) -> Result<(), String> {
    if store
        .task_contract_held(task_id)
        .map_err(|error| error.to_string())?
        .is_none()
    {
        return Ok(());
    }
    let trust = crate::coord_cli::configured_trust_policy()?.ok_or_else(|| {
        format!("cannot land contracted task #{task_id}: SPAWN_TRUST_ANCHORS_FILE is not set")
    })?;
    let cas_dir = resolve_landing_cas_dir(store, root, mirror)?;
    let (bundle, receipt) = crate::coord_cli::verify_task_chain(
        store,
        Some(&cas_dir),
        task_id,
        Some(candidate),
        &trust,
    )?;
    crate::coord_cli::persist_verified_chain_bundle(store, task_id, &bundle, &receipt)?;
    Ok(())
}

fn resolve_landing_cas_dir(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
) -> Result<std::path::PathBuf, String> {
    if let Ok(workspace) = sources::open_workspace_store_readonly(mirror, root, store) {
        return Ok(workspace.d6_workspace().store().cas().root().to_path_buf());
    }
    let cfg = crate::config::D6RuntimeConfig::from_env()?;
    let candidate = cfg.effective_cas_dir(root);
    if candidate.join(spawn_cas::CAS_MARKER).is_file() {
        return Ok(candidate);
    }
    crate::coord_store::cas::ContextCas::locate(None)
}

/// Why the landing of `task` must not push `candidate` onto main at `base`
/// this pass, read from the mission's D6 `main` before git's main moves
/// (#363). `Err` when D6's main is off the candidate's line (the source was
/// re-anchored on a rewritten history, and D6 still names the old tip): no
/// advance from it can reach the candidate, so nothing is pushed, and the
/// task stays `landing`, the error naming the project, D6's main and the
/// base, until D6's main is put back on the source's line. Any failure to
/// read D6 is an error too: nothing is pushed on a guess. `Some` (the
/// `stale` reason) when D6's main must move and the task's acceptance is not
/// bound to this project ([`UNBOUND_ACCEPTANCE`]): the advance would be
/// refused after the push, so the task is judged again instead. `None` when
/// the project has no D6 main (git only), when D6's main holds the candidate
/// already, or when the candidate descends from it under a bound acceptance.
fn d6_blocks(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    task: &Task,
    (base, candidate): (&str, &str),
) -> Result<Option<String>, String> {
    let workspace = sources::open_workspace_store_readonly(mirror, root, store)?;
    let d6 = workspace.d6_workspace();
    let Some(main) = d6.main_snapshot().map_err(|error| error.to_string())? else {
        return Ok(None);
    };
    let main = main.git_oid.to_hex();
    let mirror_path = mirror.to_string_lossy();
    // In the mirror, which holds the candidate and all its history here: a
    // D6 main it lacks is no ancestor of the candidate. Read only while it
    // is a mirror of its own, held ([`sources::hold_safe_mirror`]).
    let _hold = sources::hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
    let is_ancestor = |older: &str, newer: &str| {
        git(&[
            "--git-dir",
            &mirror_path,
            "merge-base",
            "--is-ancestor",
            older,
            newer,
        ])
        .is_ok()
    };
    if main == candidate || is_ancestor(candidate, main.as_str()) {
        return Ok(None);
    }
    if !is_ancestor(main.as_str(), candidate) {
        return Err(format!(
            "task {}: D6 project {}'s main {main} is an ancestor of neither the source's base \
             {base} nor the candidate {candidate}: the source's main left D6's main's line, so \
             no landing can advance D6's main; nothing was pushed",
            task.id,
            d6.project_name()
        ));
    }
    let bound = store
        .task_landing_bound(d6.project_name(), task.id)
        .map_err(|error| error.to_string())?;
    Ok((!bound).then(|| UNBOUND_ACCEPTANCE.to_string()))
}

/// Why an acceptance is judged again before its push ([`d6_blocks`]): its
/// verdict is not bound to the mission's D6 project (one recorded before
/// the binding, #363, or naming another project), and D6's main advances
/// only through a bound one.
pub(super) const UNBOUND_ACCEPTANCE: &str = "the accepted verdict is not bound to this mission's \
     D6 project (one from before the binding, #363), and D6's main advances only through a bound \
     one: judged again, nothing pushed";

/// What [`land`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Landing {
    /// Recorded `task.landed`: the push moved main, or the candidate was
    /// already under it.
    Landed,
    /// Main moved past the task's base without it (or it had none), or the
    /// candidate must not be pushed ([`foreign`], [`d6_blocks`]): gated
    /// `stale`, judged again.
    Stale,
    /// No longer landing (its mission was dropped).
    Gone,
    /// Its source is held (the hold's event id): nothing was pushed, and the
    /// task waits behind the hold, `task.held` recorded once per hold.
    Held(i64),
}

/// Move the source's default branch from the task's base to its candidate,
/// only if it is still at the base, and record the landing. A branch that
/// moved meanwhile sends the task back to be judged again, unless the
/// candidate is already in its history: a push of an earlier pass that was
/// never recorded (the integrator stopped in between), with main moved on
/// top of it since. That landing happened, and is recorded so.
///
/// The owner's hold on the source is read from the store under the landing
/// lock, before any push, never from memory: on a held source nothing is
/// pushed. A candidate already under main landed before the hold and is
/// recorded `task.landed`; any other records `task.held` (once per task and
/// hold) and stays `landing`. So a hold never splits a push from its record.
///
/// Nothing is pushed that D6's main could not follow ([`d6_blocks`]), so the
/// D6 advance after a push is never refused by its project or its line.
pub(super) fn land(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    source: &str,
    task: &Task,
) -> Result<Landing, String> {
    let (Some(base), Some(candidate)) = (task.base.as_deref(), task.candidate.as_deref()) else {
        let mut stale = json!({"type": "task.gated", "id": task.id, "verdict": "stale",
                               "revision": task.revisions,
                               "inputs": inputs::known(task.base.as_deref(), task.candidate.as_deref())});
        // A candidate the commit map names dropped is read as none
        // (objective 173): said so, never pushed.
        if task.base.is_some() && store.commit_map_size().map_err(|error| error.to_string())? > 0 {
            stale["reason"] = json!(DROPPED_CANDIDATE);
        }
        return record(store, &stale).map(|()| Landing::Stale);
    };
    // Held until the landing is recorded: dropping the mission waits for it,
    // and so does an owner's hold (an owner's landing takes the lock on a
    // connection of its own).
    let Some(_lock) = store
        .landing_hold(task.id)
        .map_err(|error| error.to_string())?
    else {
        println!(
            "integrate: task {} is no longer landing (its mission was dropped)",
            task.id
        );
        return Ok(Landing::Gone);
    };
    // The owner's hold, read now, under the lock: no push on a held source.
    if let Some(hold) = store
        .active_hold(source)
        .map_err(|error| error.to_string())?
    {
        return land_held(store, root, mirror, source, task, (base, candidate), hold);
    }
    // The ancestry check reads both commits: put a candidate that only D6
    // has into the mirror first (a cache miss must not read as "unknown"
    // and skip the check), fetching a candidate only the source has.
    materialize_before_ancestry(store, root, mirror, source, candidate)?;
    // A candidate off its base's line is never pushed (objective 173): after
    // a history rewrite the base reads as its new commit, and a candidate
    // merged on the old history would bring it back onto main.
    if let Some(reason) = foreign(mirror, source, base, candidate)? {
        println!("integrate: task {}: {reason}; judging again", task.id);
        return judged_again(store, task, (base, candidate), Some(reason.as_str()));
    }
    let mirror_path = mirror.to_string_lossy().to_string();
    let (branch, before) = source_head(source)?;
    let (pushed, chain_verified) = if before == base {
        if let Some(reason) = d6_blocks(store, root, mirror, task, (base, candidate))? {
            println!("integrate: task {}: {reason}; judging again", task.id);
            return judged_again(store, task, (base, candidate), Some(reason.as_str()));
        }
        verify_contracted_landing(store, root, mirror, task.id, candidate)?;
        (
            push_candidate_lease(mirror, source, &branch, base, candidate)?,
            true,
        )
    } else {
        (false, false)
    };
    let (_, now) = source_head(source)?;
    if !pushed && now != candidate {
        sources::refresh(mirror, source)?;
        if !candidate_is_ancestor(mirror, candidate, &now)? {
            println!(
                "integrate: task {}: {branch} moved to {now}; judging again",
                task.id
            );
            return judged_again(store, task, (base, candidate), None);
        }
        println!(
            "integrate: task {}: {candidate} is already under {branch} ({now})",
            task.id
        );
    } else if let Ok(_hold) = sources::hold_safe_mirror(mirror) {
        let _ = git(&[
            "--git-dir",
            &mirror_path,
            "update-ref",
            "refs/heads/main",
            candidate,
        ]);
    }
    if !chain_verified {
        verify_contracted_landing(store, root, mirror, task.id, candidate)?;
    }
    advance_d6_main(store, root, mirror, task, candidate)?;
    let event = record_id(
        store,
        &json!({"type": "task.landed", "id": task.id, "from": base, "to": candidate}),
    )?;
    println!("integrate: task {} landed {candidate} on {source}", task.id);
    drift_after(store, source, task, (base, candidate), event);
    crate::provenance::record_land_logged(store, mirror, source, task.id, candidate);
    Ok(Landing::Landed)
}

fn push_candidate_lease(
    mirror: &Path,
    source: &str,
    branch: &str,
    base: &str,
    candidate: &str,
) -> Result<bool, String> {
    let mirror_path = mirror.to_string_lossy();
    let _hold = sources::hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
    Ok(git(&[
        "--git-dir",
        &mirror_path,
        "push",
        "--quiet",
        &format!("--force-with-lease={branch}:{base}"),
        "--",
        source,
        &format!("{candidate}:{branch}"),
    ])
    .is_ok())
}

fn candidate_is_ancestor(mirror: &Path, candidate: &str, tip: &str) -> Result<bool, String> {
    let mirror_path = mirror.to_string_lossy();
    let _hold = sources::hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
    Ok(git(&[
        "--git-dir",
        &mirror_path,
        "merge-base",
        "--is-ancestor",
        candidate,
        tip,
    ])
    .is_ok())
}

/// Record `task` judged again (`stale`) on its `(base, candidate)`, with the
/// `reason` when one is known: nothing was pushed by this pass.
fn judged_again(
    store: &PostgresStore,
    task: &Task,
    (base, candidate): (&str, &str),
    reason: Option<&str>,
) -> Result<Landing, String> {
    let mut stale = json!({"type": "task.gated", "id": task.id, "verdict": "stale",
                           "revision": task.revisions,
                           "inputs": inputs::known(Some(base), Some(candidate))});
    if let Some(reason) = reason {
        stale["reason"] = json!(reason);
    }
    record(store, &stale).map(|()| Landing::Stale)
}

/// What the landing of `task` (main `from` -> `to`, recorded as `event`)
/// means for the other open contracted tasks on `source` ([`crate::drift`]),
/// judged while the caller still holds the landing hold, so the `to` a
/// drift names is the recorded landing's. It never fails or delays the
/// landing: what goes wrong is said.
fn drift_after(store: &PostgresStore, source: &str, task: &Task, moved: (&str, &str), event: i64) {
    for line in crate::drift::main_moved(store, source, moved, event, Some(task.id)) {
        println!("integrate: {line}");
    }
}

/// Why a stale landing's candidate is none: the history rewrite dropped it
/// (objective 173).
pub(super) const DROPPED_CANDIDATE: &str =
    "the candidate was dropped by the history rewrite (the commit map names it dropped)";

/// Why `candidate` must not be pushed onto main at `base`, if it must not
/// (objective 173): a landing's candidate is a merge whose first parent is
/// its base, so it descends from it, unless the base is read through the
/// commit map of a history rewrite and the candidate was merged on the old
/// history. A base or candidate the mirror does not hold is fetched once; a
/// base still unknown is named so, and a candidate still unknown says
/// nothing here (its push fails as before). A fetch that fails decides
/// nothing (an error).
pub(super) fn foreign(
    mirror: &Path,
    source: &str,
    base: &str,
    candidate: &str,
) -> Result<Option<String>, String> {
    let mirror_path = mirror.to_string_lossy();
    let known = |commit: &str| {
        git(&[
            "--git-dir",
            &mirror_path,
            "cat-file",
            "-e",
            &format!("{commit}^{{commit}}"),
        ])
        .is_ok()
    };
    // Read only while the mirror is one of its own, held
    // ([`sources::hold_safe_mirror`]); the fetch takes a hold of its own,
    // so this one ends before it, and is taken again after.
    let hold_mirror = || sources::hold_safe_mirror(mirror).map_err(|error| error.to_string());
    let mut held = hold_mirror()?;
    if !known(base) || !known(candidate) {
        drop(held);
        sources::refresh(mirror, source)?;
        held = hold_mirror()?;
        if !known(base) {
            return Ok(Some(format!(
                "the base {base} is an unknown commit (in neither the commit map nor the source)"
            )));
        }
        if !known(candidate) {
            return Ok(None);
        }
    }
    let descends = git(&[
        "--git-dir",
        &mirror_path,
        "merge-base",
        "--is-ancestor",
        base,
        candidate,
    ])
    .is_ok();
    drop(held);
    Ok((!descends)
        .then(|| format!("the candidate {candidate} does not descend from its base {base}")))
}

/// [`land`] on a source the owner holds (`hold`, read under the landing
/// lock the caller holds): nothing is pushed. A candidate already in the
/// source's main landed before the hold, and is recorded `task.landed`; any
/// other waits behind the hold, `task.held` recorded once per task and hold.
/// A fetch that fails shows nothing under main: the task waits.
fn land_held(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    mirror: &Path,
    source: &str,
    task: &Task,
    (base, candidate): (&str, &str),
    hold: i64,
) -> Result<Landing, String> {
    let (branch, now) = source_head(source)?;
    // The mirror follows the source first, even when main is the candidate:
    // a push whose process stopped before it moved the mirror leaves the
    // mirror's main behind, and the D6 advance imports the candidate from
    // the mirror (P1-3). A fetch that fails leaves the mirror as it was;
    // the advance then says what it lacks, and the next pass retries.
    let _ = sources::refresh(mirror, source);
    // A recovery pass may find the candidate only in D6 (its mirror refs
    // gone, the source not moved): put it in the mirror before the
    // ancestry check, or the check reads a cache miss as "not under main".
    // A candidate only the source's worker branch has (a push the mirror
    // has not fetched) is not a failure here: it is not under main, and
    // waits behind the hold like any other. A row D6 recorded whose object
    // is gone still fails, naming it.
    if now != candidate {
        let _ = place_candidate(store, root, mirror, candidate)?;
    }
    // Read under a hold of the mirror of its own, after the fetch and the
    // placement, which each held it.
    let under_main = now == candidate || {
        let _hold = sources::hold_safe_mirror(mirror).map_err(|error| error.to_string())?;
        git(&[
            "--git-dir",
            &mirror.to_string_lossy(),
            "merge-base",
            "--is-ancestor",
            candidate,
            &now,
        ])
        .is_ok()
    };
    if under_main {
        println!(
            "integrate: task {}: {candidate} is already under {branch} ({now}), from before \
             hold {hold}",
            task.id
        );
        verify_contracted_landing(store, root, mirror, task.id, candidate)?;
        advance_d6_main(store, root, mirror, task, candidate)?;
        let event = record_id(
            store,
            &json!({"type": "task.landed", "id": task.id, "from": base, "to": candidate}),
        )?;
        drift_after(store, source, task, (base, candidate), event);
        return Ok(Landing::Landed);
    }
    if store
        .task_held(task.id, hold, source)
        .map_err(|error| error.to_string())?
        .is_some()
    {
        println!(
            "integrate: task {} waits behind the owner's hold {hold} on {source}: nothing lands \
             there until a record ends it",
            task.id
        );
    }
    Ok(Landing::Held(hold))
}

/// What a mission's step reads of its source's main.
pub(super) enum Reading {
    /// Main, from a fetch that succeeded, where the last landing left it (or
    /// the mission has no baseline yet): the mission may be judged against it.
    Judge(String),
    /// No reading this pass: the fetch failed, or main is not at the
    /// baseline while an owner's landing on the source is pending.
    Nothing,
    /// Main moved with no record that explains it: the mission was halted.
    Halted,
}

/// Fetch `source`'s main into `mirror` and check it against `mission`'s
/// baseline. A fetch that failed leaves the mirror's last copy of main,
/// which is no reading of the source's main: no halt, no verdict by it. A
/// main not at the baseline halts the mission, unless an owner's landing on
/// the source is pending (`pending`): it may have moved main before its record
/// (an integrator stopped in between), so main says nothing until it is
/// applied or refused, and nothing is judged against it.
pub(super) fn read_main(
    store: &PostgresStore,
    mission: &Mission,
    source: &str,
    mirror: &Path,
    pending: &std::collections::HashMap<String, i64>,
) -> Result<Reading, String> {
    // Read under the fetch's own hold of the mirror ([`sources::refresh_ref`]):
    // no publication swaps it between the fetch and this read of main.
    let main = match sources::refresh_ref(mirror, source, "refs/heads/main") {
        Ok(main) => main,
        Err(error) => {
            eprintln!("integrate: mission {}: {error}", mission.id);
            return Ok(Reading::Nothing);
        }
    };
    let Some(baseline) = mission
        .baseline
        .as_deref()
        .filter(|baseline| *baseline != main)
    else {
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
    // The owner holds the source: the hold says the owner is moving its
    // main, so a main away from the baseline is what the hold is for, not
    // something no record explains. Nothing is judged against it until the
    // hold ends (and `spawn mission moved` takes the new main as the
    // baseline).
    if let Some(hold) = mission.hold {
        println!(
            "integrate: mission {}: the source's main is {main}, its baseline {baseline}; no \
             halt while the owner holds the source (hold {hold})",
            mission.id
        );
        return Ok(Reading::Nothing);
    }
    halt_moved(store, mission, source, baseline, &main)?;
    Ok(Reading::Halted)
}

/// Halt `mission` because its source's main moved with no record that
/// explains it: the record names the source and both commits, so `spawn
/// mission moved` can tell this halt from any other and clear it when the
/// owner records the move (`spawn_source_moved`).
fn halt_moved(
    store: &PostgresStore,
    mission: &Mission,
    source: &str,
    from: &str,
    to: &str,
) -> Result<(), String> {
    let reason = format!("the source's main is {to}, but the last landing left {from}");
    record(
        store,
        &json!({"type": "mission.halted", "id": mission.id, "reason": reason,
                "cause": "main_moved", "source": source, "from": from, "to": to}),
    )?;
    println!("integrate: mission {} HALTED: {reason}", mission.id);
    Ok(())
}

/// The gate's verdict when the objective's scenario passes at the base
/// commit (`scripts/rsi/gate.sh`'s base check, before any candidate build).
pub(crate) const SOLVED_ON_BASE: &str = "scenario already passes on the base";

/// Record that `mission`'s objective is solved on the base and end `task`
/// with it: the gate found its scenario passing at `base`, so no work of
/// the task could change anything (mission 4's task 182, objective 34, whose
/// owner batch had landed the behaviour first). The objective is a landing
/// for the assignment rule (`OBJECTIVE_LANDINGS` reads the record), and the
/// task is cancelled on that record — no rejection, no failed attempt, no
/// halt (`spawn_integrator_record` accepts this cancel and no other without
/// a yield).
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
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let solved = store
        .integrator_record(&json!({"type": "objective.solved", "id": mission.id,
                                   "objective": objective, "task": task.id,
                                   "scenario": scenario, "base": base, "log": log}))
        .map_err(|error| error.to_string())?;
    // The Stop first, as for a yield: if the cancel then fails, the next
    // pass finds the task again and records both again.
    stop_worker(store, task, "integrate-solved")?;
    let reason = format!(
        "objective {objective} is solved on the base: {scenario} passes at {base}, so task \
         #{} ends without a rejection",
        task.id
    );
    store
        .integrator_record(
            &json!({"type": "task.cancelled", "id": task.id, "solved": solved,
                                   "reason": reason}),
        )
        .map_err(|error| error.to_string())?;
    println!("integrate: mission {}: {reason}", mission.id);
    Ok(())
}

/// Why a mission on `source` can never land, if it cannot: agents' branches
/// reach only a directory on this host (the pusher's one destination since
/// the cross-host cut), so a gate on a URL would wait for a push nobody
/// makes, `stale` on every pass. `spawn_mission_configure` refuses such a
/// gate; one configured before that is halted, so a human sees it. A local
/// path that is missing now is not this: its fetch fails, and the pass
/// skips the mission.
pub(super) fn unlandable(source: &str) -> Option<String> {
    (!source.starts_with('/')).then(|| {
        format!(
            "its source {source} is remote: agents' branches reach only a directory on this \
             host, so its work never lands"
        )
    })
}

/// Another mission's task landing on `mission`'s source, if one is:
/// `(mission, task)`. Its push may have moved main before its record. A task
/// waiting behind the active hold on the source is not one
/// ([`Mission::in_flight`]).
pub(super) fn landing_elsewhere(missions: &[Mission], mission: &Mission) -> Option<(i64, i64)> {
    missions
        .iter()
        .filter(|other| other.id != mission.id && other.source == mission.source)
        .find_map(|other| other.in_flight().map(|task| (other.id, task.id)))
}

#[cfg(test)]
mod tests {
    use super::{change_trailers, foreign, main_holds, with_change_trailers};
    use crate::sources::test_git as git;
    use spawn_cas::{Digest, GitOid};
    use spawn_host::{
        D6RefKind, D6StoreError, InMemoryRefLedger, LedgerRef, LedgerSnapshot, RefLedger,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Decision D1: a landing whose branch brings in a checkpoint ends with
    /// one `Spawn-Change` line, its task's `edit` Change in the domain of
    /// the source the mirror was cloned from, after the integrator's other
    /// trailers, which still read as before. A branch with no checkpoint, a
    /// message with no `Spawn-Task` or a mirror with no origin adds none.
    #[test]
    fn a_landing_ends_with_the_spawn_change_of_its_tasks_checkpoints() {
        let base =
            std::env::temp_dir().join(format!("spawn-change-trailer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let seed = base.join("seed");
        std::fs::create_dir_all(&seed).expect("seed");
        let seed_path = seed.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
        std::fs::write(seed.join("file"), "m0\n").expect("write");
        super::super::tests::commit_in(&seed_path, "m0");
        let main = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("main");
        std::fs::write(seed.join("file"), "w\n").expect("write");
        super::super::tests::commit_in(&seed_path, "work");
        let plain = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("plain");
        std::fs::write(seed.join("file"), "c\n").expect("write");
        super::super::tests::commit_in(&seed_path, "spawn checkpoint exec_1");
        let checkpoint = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("checkpoint");
        let source = base.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed_path, &source]).expect("source");
        let mirror = base.join("mirror.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", "--", &source, &mirror]).expect("mirror");

        let message =
            "Title (task 7)\n\nThe task's report is empty.\n\nSpawn-Task: 7\nSpawn-Head: h\n";
        let changes = change_trailers(&mirror, &main, &checkpoint, message);
        assert_eq!(changes, vec![crate::provenance::source_change(&source, 7)]);
        let full = with_change_trailers(message, &changes);
        assert_eq!(
            full,
            format!(
                "Title (task 7)\n\nThe task's report is empty.\n\nSpawn-Task: 7\nSpawn-Head: \
                 h\nSpawn-Change: {}\n",
                changes[0]
            )
        );
        assert_eq!(crate::provenance::index::trailers(&full).task, Some(7));
        assert_eq!(crate::provenance::spawn_changes(&full), changes);
        assert_eq!(with_change_trailers(message, &[]), message);

        assert!(
            change_trailers(&mirror, &main, &plain, message).is_empty(),
            "no checkpoint"
        );
        assert!(
            change_trailers(&mirror, &main, &checkpoint, "Title\n\nno trailers\n").is_empty(),
            "no Spawn-Task"
        );
        let unnamed = format!("{seed_path}/.git");
        assert!(
            change_trailers(&unnamed, &main, &checkpoint, message).is_empty(),
            "no origin"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Objective 173: a landing's candidate descends from its base (a merge
    /// whose first parent is the base); one off the base's line, as a
    /// candidate merged on the history before a rewrite is off its base's
    /// new commit, is named why, and so is a base neither the mirror nor the
    /// source holds.
    #[test]
    fn a_landing_candidate_that_does_not_descend_from_its_base_is_named_why() {
        let base = std::env::temp_dir().join(format!("spawn-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let seed = base.join("seed");
        std::fs::create_dir_all(&seed).expect("seed");
        let seed_path = seed.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
        std::fs::write(seed.join("file"), "m0\n").expect("write");
        super::super::tests::commit_in(&seed_path, "m0");
        let m0 = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("m0");
        std::fs::write(seed.join("file"), "m1\n").expect("write");
        super::super::tests::commit_in(&seed_path, "m1");
        let m1 = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("m1");
        let source = base.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed_path, &source]).expect("source");
        let mirror = base.join("mirror.git");
        let mirror_path = mirror.to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &source, &mirror_path]).expect("mirror");
        // The candidate: a merge on m0 in the mirror, off m1's line.
        let tree = git(&[
            "--git-dir",
            &mirror_path,
            "rev-parse",
            &format!("{m0}^{{tree}}"),
        ])
        .expect("tree");
        let off = git(&[
            "--git-dir",
            &mirror_path,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit-tree",
            &tree,
            "-p",
            &m0,
            "-m",
            "merged on m0",
        ])
        .expect("candidate");

        assert_eq!(
            foreign(&mirror, &source, &m0, &m1),
            Ok(None),
            "m1 descends from m0"
        );
        assert_eq!(foreign(&mirror, &source, &m0, &off), Ok(None));
        assert_eq!(
            foreign(&mirror, &source, &m1, &off),
            Ok(Some(format!(
                "the candidate {off} does not descend from its base {m1}"
            )))
        );
        let unknown = "f".repeat(40);
        assert_eq!(
            foreign(&mirror, &source, &unknown, &off),
            Ok(Some(format!(
                "the base {unknown} is an unknown commit (in neither the commit map nor the \
                 source)"
            )))
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// [`InMemoryRefLedger`] counting the snapshot reads a walk makes.
    struct CountingReads {
        inner: InMemoryRefLedger,
        reads: AtomicUsize,
    }

    impl RefLedger for CountingReads {
        fn record_snapshot(
            &self,
            id: &Digest,
            git_oid: &GitOid,
            tree: &Digest,
            parents: &[Digest],
            project: &str,
            created_at_ms: i64,
        ) -> Result<Digest, D6StoreError> {
            self.inner
                .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
        }

        fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.inner.get_snapshot(id)
        }

        fn get_snapshot_by_oid(
            &self,
            git_oid: &GitOid,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.inner.get_snapshot_by_oid(git_oid)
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
            self.inner
                .cas_ref(project, name, kind, expected, new_snapshot, reason)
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
            self.inner
                .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
        }

        fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
            self.inner.list_refs(project)
        }
    }

    fn snap(n: u64) -> Digest {
        Digest::parse(&format!("sha256:{n:064x}")).expect("digest")
    }

    /// A landing asks whether D6 main already holds its candidate. A
    /// candidate a few commits ahead of main is answered by walking back
    /// from the candidate, never by reading main's whole history row by row
    /// (2026-12-01: ~5,600 reads over the remote database at every landing);
    /// a candidate main holds, main itself and a candidate off a side branch
    /// keep their answers.
    #[test]
    fn a_candidate_ahead_of_main_is_answered_without_reading_mains_history() {
        let ledger = CountingReads {
            inner: InMemoryRefLedger::new(),
            reads: AtomicUsize::new(0),
        };
        let tree = snap(u64::MAX);
        for n in 1..=2_000_u64 {
            let parents = if n == 1 {
                Vec::new()
            } else {
                vec![snap(n - 1)]
            };
            let oid = GitOid::parse_hex(&format!("{n:040x}")).expect("oid");
            ledger
                .record_snapshot(&snap(n), &oid, &tree, &parents, "p", 0)
                .expect("record");
        }
        let side_oid = GitOid::parse_hex(&format!("{:040x}", 9_999_u64)).expect("oid");
        ledger
            .record_snapshot(&snap(9_999), &side_oid, &tree, &[snap(100)], "p", 0)
            .expect("record side");
        let main = snap(1_990);

        ledger.reads.store(0, Ordering::Relaxed);
        assert!(!main_holds(&ledger, &snap(1_995), &main).expect("ahead"));
        let reads = ledger.reads.load(Ordering::Relaxed);
        assert!(reads <= 10, "a candidate 5 commits ahead read {reads} rows");

        assert!(main_holds(&ledger, &snap(1_000), &main).expect("held"));
        assert!(main_holds(&ledger, &main, &main).expect("main itself"));
        assert!(!main_holds(&ledger, &snap(9_999), &main).expect("side branch"));
    }

    #[allow(clippy::too_many_lines)]
    #[test]
    fn contracted_land_enforces_verify_chain_before_advancing_main() {
        use std::collections::BTreeSet;
        use std::sync::Arc;

        use spawn_core::coord::{
            Acceptance, AttestationKind, AttestationStatement, BaseRef, Canonical, ContextRef,
            FileLockLease, HandoffPacket, Invariant, LeaseMode, LeasePath, MerkleFileChange,
            NonEmpty, Outcome, RepoPath, ResultMerge, Sha256, TaskContract, Text, TrustPolicy,
            attestation_statement_bytes, merkle_changes_digest,
        };
        use spawn_core::id::CommitId;
        use spawn_core::mission::TaskState;
        use spawn_postgres::PostgresStore;

        struct LandingGuard(std::path::PathBuf);
        impl Drop for LandingGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let schema = spawn_postgres::testing::TestSchema::new("landing_verify_chain");
        let store = Arc::new(
            PostgresStore::connect_in_schema_with_options(
                schema.url(),
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );

        let base_dir =
            std::env::temp_dir().join(format!("spawn-landing-verify-chain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).expect("base_dir");
        let _guard = LandingGuard(base_dir.clone());

        let seed = base_dir.join("seed");
        std::fs::create_dir_all(&seed).expect("seed");
        let seed_str = seed.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed_str]).expect("init");
        std::fs::write(seed.join("clippy.toml"), "msrv = \"1.95\"\n").expect("clippy");
        std::fs::write(seed.join("rustfmt.toml"), "edition = \"2024\"\n").expect("rustfmt");
        std::fs::write(seed.join("Cargo.lock"), "# lock\n").expect("lock");
        std::fs::write(seed.join("outside.rs"), "pub fn init() {}\n").expect("outside");
        super::super::tests::commit_in(&seed_str, "base");
        let base_sha = git(&["-C", &seed_str, "rev-parse", "HEAD"]).expect("base sha");

        let source_dir = base_dir.join("source.git");
        let source = source_dir.to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed_str, &source]).expect("bare source");

        let root = base_dir.join("root");
        std::fs::create_dir_all(root.join(".d6/cas")).expect("cas dir");
        spawn_cas::Store::open(root.join(".d6/cas")).expect("open cas");
        let mirror = root.join("mirror.git");
        let mirror_str = mirror.to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", "--", &source, &mirror_str]).expect("mirror");

        let ws = crate::sources::open_workspace_store_readonly(&mirror, &root, &store)
            .expect("workspace");
        let d6 = ws.d6_workspace();
        spawn_host::GitBorderAdapter::new()
            .import_bare_repo(
                d6.store(),
                d6.ledger().as_ref(),
                d6.project_name(),
                &mirror,
                "seed",
            )
            .expect("import base");
        let d6_project = d6.project_name().to_string();

        let mission = store
            .mission_add(
                "contracted-landing-gate",
                &serde_json::json!([source]),
                "human",
            )
            .expect("mission_add");
        let scenarios = base_dir.join("scenarios");
        std::fs::create_dir_all(&scenarios).expect("scenarios");
        store
            .mission_configure(
                mission,
                Some(&scenarios.to_string_lossy()),
                "gate",
                None,
                None,
            )
            .expect("configure");

        let gate_seed = [41u8; 32];
        let verifier = "gate-landing-test";
        let verifier_digest = Sha256::of(b"gate-script-v1");
        let mut trust = TrustPolicy::default();
        trust.insert_gate_key(
            verifier,
            crate::coord_cli::test_ed25519_public_key(&gate_seed),
        );
        trust.insert_gate_verifier_digest(verifier, verifier_digest);

        let cas =
            crate::coord_store::cas::ContextCas::open(&root.join(".d6/cas")).expect("ctx cas");
        let cas_merkle = d6.store();

        let prepare_task =
            |agent: &str, leased_file: &str, edited_file: &str, content: &str, tamper_sig: bool| {
                let work = base_dir.join(format!("work-{agent}"));
                let work_str = work.to_string_lossy().to_string();
                git(&["clone", "-q", &source, &work_str]).expect("clone");
                std::fs::write(work.join(edited_file), content).expect("write");
                super::super::tests::commit_in(&work_str, &format!("edit {edited_file}"));
                let cand_sha = git(&["-C", &work_str, "rev-parse", "HEAD"]).expect("cand sha");
                git(&[
                    "-C",
                    &work_str,
                    "push",
                    "-q",
                    "origin",
                    &format!("HEAD:refs/heads/spawn/{agent}"),
                ])
                .expect("push branch");
                git(&[
                    "--git-dir",
                    &mirror_str,
                    "fetch",
                    "-q",
                    &source,
                    &format!("refs/heads/spawn/{agent}:refs/heads/spawn/{agent}"),
                ])
                .expect("fetch to mirror");
                spawn_host::GitBorderAdapter::new()
                    .import_bare_repo(
                        d6.store(),
                        d6.ledger().as_ref(),
                        &d6_project,
                        &mirror,
                        "candidate",
                    )
                    .expect("import candidate");

                let base_snap = store
                    .get_snapshot_by_oid(&base_sha)
                    .expect("q")
                    .expect("base snap");
                let cand_snap = store
                    .get_snapshot_by_oid(&cand_sha)
                    .expect("q")
                    .expect("cand snap");
                let base_snap_sha: Sha256 = base_snap.id.parse().expect("base sha256");
                let cand_snap_sha: Sha256 = cand_snap.id.parse().expect("cand sha256");

                let leased_path = RepoPath::new(leased_file).expect("leased path");
                let brief = format!("task for {agent}");
                let assignment =
                    spawn_postgres::Assignment::new(mission, "ephemeral", agent, &brief, "default");
                let contracted = store
                    .task_assign_contracted(&assignment, |task_id| {
                        Ok(TaskContract {
                            task: task_id,
                            revision: 1,
                            mission,
                            source: Text::new(&source).expect("source"),
                            base: BaseRef {
                                commit: CommitId::new(&base_sha).expect("base commit"),
                                snapshot: base_snap_sha,
                            },
                            goal: Text::new(format!("Update {leased_file} ({agent})"))
                                .expect("goal"),
                            non_goals: Vec::new(),
                            leases: BTreeSet::from([FileLockLease {
                                path: LeasePath::File(leased_path.clone()),
                                mode: LeaseMode::Exclusive,
                            }]),
                            invariants: BTreeSet::from([Invariant::LeasesRespected {}]),
                            acceptance: NonEmpty::new(vec![Acceptance::Check {
                                name: Text::new("clippy").expect("check"),
                            }])
                            .expect("acceptance"),
                            context: ContextRef {
                                bundle: cas.put_bytes(b"bundle").expect("put bundle"),
                                through_event: 1,
                            },
                            split_from: None,
                        })
                    })
                    .expect("assign contracted");
                let task_id = contracted.task;
                let contract_digest = contracted.contract.digest().expect("contract digest");
                store.task_delivered(task_id, 1).expect("delivered");

                let handoff = HandoffPacket {
                    task: task_id,
                    contract: contract_digest,
                    commit: CommitId::new(&cand_sha).expect("cand commit"),
                    outcome: Outcome::Done {},
                    summary: Text::new("sealed edit").expect("summary"),
                    facts: Vec::new(),
                    artifacts: Vec::new(),
                    touched: BTreeSet::from([RepoPath::new(edited_file).expect("touched path")]),
                    open: Vec::new(),
                };
                let handoff_digest = handoff.digest().expect("handoff digest");
                assert!(store.task_reported_handoff(&handoff).expect("handoff"));
                let producer = store
                    .task_chain_evidences(&[task_id])
                    .expect("chain ev")
                    .into_iter()
                    .next()
                    .flatten()
                    .expect("evidence")
                    .producer;

                let merkle: Vec<MerkleFileChange> =
                    crate::coord_store::keys::compute_d6_merkle_changes(
                        cas_merkle,
                        &base_snap.tree,
                        &cand_snap.tree,
                    )
                    .expect("merkle");
                let pre_sig = serde_json::json!({
                    "type": "task.gated",
                    "id": task_id,
                    "verdict": "accepted",
                    "revision": 0,
                    "base": base_sha,
                    "candidate": cand_sha,
                    "handoff_commit": cand_sha,
                    "handoff_digest": handoff_digest.to_string(),
                    "project": d6_project,
                    "verifier": verifier,
                    "verifier_digest": verifier_digest.to_string(),
                    "log": "ok",
                });
                let ev_digest = spawn_postgres::evidence_record_digest("task.gated", &pre_sig)
                    .expect("ev digest");
                let sig = if tamper_sig {
                    "S".repeat(86)
                } else {
                    let stmt = AttestationStatement {
                        contract: contract_digest,
                        handoff: handoff_digest,
                        producer: Text::new(&producer).expect("producer"),
                        result: BaseRef {
                            commit: CommitId::new(&cand_sha).expect("cand commit"),
                            snapshot: cand_snap_sha,
                        },
                        result_merge: ResultMerge::Direct {},
                        acceptance: contracted.contract.acceptance.clone(),
                        merkle_changes_digest: merkle_changes_digest(&merkle),
                        signer: Text::new(verifier).expect("signer"),
                        kind: AttestationKind::Gate {
                            verifier_digest,
                            evidence_digest: ev_digest,
                        },
                    };
                    crate::coord_cli::test_ed25519_sign_b64u(
                        &gate_seed,
                        &attestation_statement_bytes(&stmt).expect("stmt bytes"),
                    )
                };
                let mut gated = pre_sig;
                gated["attestation_signature"] = serde_json::json!(sig);
                store.integrator_record(&gated).expect("gate accepted");

                let task = super::Task {
                    id: task_id,
                    agent_id: producer,
                    session_id: format!("session-{task_id}"),
                    state: TaskState::Landing,
                    base: Some(base_sha.clone()),
                    candidate: Some(cand_sha.clone()),
                    scenario: None,
                    delivered_at_ms: Some(1),
                    objective: None,
                    revisions: 0,
                    brief: format!("task {agent}"),
                    report: Some("sealed edit".to_string()),
                    updated_at_ms: 2,
                    held_by: None,
                    continues: None,
                    gate_load_sensitive_pushed: None,
                    gate_load_sensitive_scenarios: None,
                    gate_parked_pushed: None,
                    unsealed: false,
                };
                (cand_sha, task)
            };

        // 1. Tampered signature: land() refuses BEFORE moving source refs/heads/main.
        let (_, bad_sig_task) = prepare_task(
            "w-badsig",
            "rustfmt.toml",
            "rustfmt.toml",
            "edition = \"2024\"\n# sig\n",
            true,
        );
        let bad_sig_err = crate::coord_cli::with_test_trust_policy(&trust, || {
            super::land(&store, &root, &mirror, &source, &bad_sig_task)
        })
        .expect_err("tampered signature must refuse landing");
        assert!(
            bad_sig_err.contains("invalid_attestation_signature"),
            "{bad_sig_err}"
        );
        assert_eq!(
            git(&["--git-dir", &source, "rev-parse", "refs/heads/main"]).expect("main"),
            base_sha
        );

        // 2. Out-of-lease tamper: land() refuses BEFORE moving source refs/heads/main.
        let (_, oob_task) = prepare_task(
            "w-oob",
            "Cargo.lock",
            "outside.rs",
            "pub fn tampered() {}\n",
            false,
        );
        let oob_err = crate::coord_cli::with_test_trust_policy(&trust, || {
            super::land(&store, &root, &mirror, &source, &oob_task)
        })
        .expect_err("out-of-lease tamper must refuse landing");
        assert!(oob_err.contains("touched_outside_scope"), "{oob_err}");
        assert!(
            !oob_err.contains("invalid_attestation_signature"),
            "{oob_err}"
        );
        assert_eq!(
            git(&["--git-dir", &source, "rev-parse", "refs/heads/main"]).expect("main"),
            base_sha
        );

        // 3. Happy path with valid Ed25519 signature + in-lease change advances main.
        let (good_cand, good_task) = prepare_task(
            "w-ok",
            "clippy.toml",
            "clippy.toml",
            "msrv = \"1.95\"\n# valid\n",
            false,
        );
        let landed = crate::coord_cli::with_test_trust_policy(&trust, || {
            super::land(&store, &root, &mirror, &source, &good_task)
        })
        .expect("verified contracted landing should succeed");
        assert_eq!(landed, super::Landing::Landed);
        assert_eq!(
            git(&["--git-dir", &source, "rev-parse", "refs/heads/main"]).expect("main"),
            good_cand
        );
        assert!(
            store
                .get_chain_bundle(good_task.id)
                .expect("query persisted chain bundle")
                .is_some(),
            "contracted landing must persist verified ChainBundle in coord_chain_bundles"
        );
    }
}
