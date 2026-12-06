//! Sync a moved `main` into a remote revision's starting base (the
//! production gap behind the concurrent Seed benchmark runs, 2026-12-03).
//!
//! A remote `revise` task's tip is the head of its agent's
//! `refs/heads/spawn/<agent>` on the source. When the source's `main` has
//! moved since that tip, the dispatch used to publish the tip as the base
//! and only told the agent "your earlier work is on your branch": the node
//! agent started without current main, and the conflict it could not see
//! came back as a polluted branch. This module folds `main` into the base
//! at dispatch time, in an RAII-guarded ephemeral clone under
//! `<root>/.remote-agent/merge-work`, and records the outcome as
//! [`MainSync`] for the prompt:
//!
//! - [`MainSync::UpToDate`]: the tip already contains `main` (or the tip is
//!   the base without a merge); the base stays the tip.
//! - [`MainSync::MergedClean`]: the tip is behind `main` (base becomes
//!   `main`), or the diverged merge completed without conflicts; the merge
//!   commit `M` is the base and the changed files are named.
//! - [`MainSync::Conflicted`]: the diverged merge left conflicts. The
//!   controller commits the raw marker state as `M` with the
//!   [`CONFLICT_TRAILER`] trailer so the node's agent starts on exactly the
//!   marked tree and is told to resolve it.
//!
//! The resulting base commit `B` (the tip in Case A, `main` in Case B, the
//! merge commit `M` in Case C) is pinned under the immutable per-base ref
//! [`REMOTE_BASE_REF_PREFIX`]`<B>` in the mirror and published to the
//! source's same ref with a non-force bounded push. The ref name is the
//! base SHA itself, so a later dispatch with a different base writes a
//! different ref and can never overwrite an already-admitted job's base
//! ref. The agent's own branch `refs/heads/spawn/<agent>` is never touched
//! by this module: only the agent's returned work moves it, through
//! [`crate::agent_jobs::publish`]. When an agent returns the untouched
//! conflicted merge (`head == base == M`),
//! [`unresolved_conflict_return`] detects the trailer and the collector
//! records the report against `M^1` (the revision tip) instead, keeping the
//! marker-bearing merge off the agent's branch.

use std::fmt::Write;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;

use crate::push;
use crate::sources;

/// How the source's current `main` was folded into a revising remote
/// agent's base. The exact shape the work order fixes;
/// [`crate::integrate::AgentBase`] carries one and `task_prompt` renders
/// its block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MainSync {
    /// The revision tip is already on top of `main` (or no fold was
    /// needed): the base is the tip as published.
    UpToDate,
    /// `main` was folded in cleanly: `main` is the main SHA read and
    /// `files` the names that differ between the old tip and the base.
    MergedClean { main: String, files: Vec<String> },
    /// The fold conflicted: the base is a controller commit carrying the
    /// conflict markers and [`CONFLICT_TRAILER`]; `files` are the unmerged
    /// paths the agent must resolve.
    Conflicted { main: String, files: Vec<String> },
}

/// The mirror/source ref prefix holding a published revision base. The full
/// ref is `refs/spawn-remote-base/<base_sha>`: the name is the base commit
/// itself, so each admitted base gets an immutable, content-addressed ref
/// that racing dispatches can never overwrite (the source push is
/// non-force). Distinct from `refs/heads/spawn/<agent>`, which only the
/// agent's returned work advances.
pub(crate) const REMOTE_BASE_REF_PREFIX: &str = "refs/spawn-remote-base/";

/// Trailer in a conflicted merge commit's message marking that it still
/// carries unresolved conflict markers committed by the controller. The
/// collector's marker guard matches this exact line.
pub(crate) const CONFLICT_TRAILER: &str = "Spawn-Remote-Merge: conflicted";

/// Trailer recording every path unmerged in the failed fold. Its value is a
/// compact JSON string array, which preserves spaces, quotes and Unicode
/// without inventing a delimiter that valid paths could contain. Delete/
/// modify conflicts are included even when their working-tree file has no
/// ordinary conflict markers.
pub(crate) const UNMERGED_PATHS_TRAILER: &str = "Spawn-Remote-Unmerged-Paths:";

/// Wall-clock bound for one controller git merge/read in an ephemeral clone.
pub(crate) const GIT_COMMAND_TIMEOUT: Duration = Duration::from_mins(1);

/// How long to wait for EOF on git's stdout/stderr after the child has been
/// killed/reaped. A descendant that detached from its group and inherited a
/// pipe causes a fail-closed incomplete-output error instead of silently
/// returning truncated output.
const GIT_PIPE_DRAIN: Duration = Duration::from_millis(250);

/// The identity the controller's merge commits are authored with (the
/// ephemeral clone has no configured identity of its own).
const MERGE_NAME: &str = "spawn";
const MERGE_EMAIL: &str = "spawn@local";

/// File names listed in a sync prompt block before the remainder is counted.
const SYNC_FILES_LISTED: usize = 20;

/// Maximum rendered size of the sync block embedded in the revise prompt
/// (the historical fixed cap). The live `task_prompt` budget may shrink
/// this further to fit the whole prompt inside
/// [`crate::agent_jobs::MAX_PROMPT_BYTES`].
pub(crate) const SYNC_BLOCK_MAX_BYTES: usize = 1_400;

/// Process-wide sequence suffix making ephemeral merge work directories
/// unique even when two revise dispatches run in the same millisecond.
static MERGE_WORK_SEQ: AtomicU64 = AtomicU64::new(0);

/// The immutable ref pinning the base commit `base`
/// (`refs/spawn-remote-base/<base>`). `base` is a full SHA: the revision
/// tip (Case A), the source's main (Case B), or the controller merge `M`
/// (Case C).
pub(crate) fn remote_base_ref_for(base: &str) -> String {
    format!("{REMOTE_BASE_REF_PREFIX}{base}")
}

/// A commit's first 12 characters, as the integrator's messages name them.
pub(crate) fn short_sha(commit: &str) -> String {
    commit.get(..12).unwrap_or(commit).to_string()
}

/// The kind name a dispatch result records for the sync outcome.
pub(crate) fn sync_kind(sync: &MainSync) -> &'static str {
    match sync {
        MainSync::UpToDate => "up_to_date",
        MainSync::MergedClean { .. } => "merged_clean",
        MainSync::Conflicted { .. } => "conflicted",
    }
}

/// Render the main-sync paragraph within `budget` bytes. The core
/// merge/resolution instruction (kind, the source main's short SHA, the
/// marker wording and count, and the build/test/commit guidance) is the
/// fixed first part; the optional filename enumeration is then sized to the
/// bytes left after that core: the canonical capped list when it fits,
/// otherwise whole filenames with a clean `, … (+N more)` tail, then the
/// count-only `: N files` collapse. The result is always at most `budget`
/// bytes (a character-boundary cut is the last-resort guard for a budget
/// smaller than the irreducible core).
pub(crate) fn prompt_block_budgeted(sync: Option<&MainSync>, budget: usize) -> String {
    let Some(sync) = sync else {
        return String::new();
    };
    let (short, count, files, conflicted) = match sync {
        MainSync::UpToDate => return String::new(),
        MainSync::MergedClean { main, files } => (short_sha(main), files.len(), files, false),
        MainSync::Conflicted { main, files } => (short_sha(main), files.len(), files, true),
    };
    if budget == 0 {
        return String::new();
    }
    // The sentence with an empty list suffix is the irreducible core; the
    // list slot adds exactly the suffix's bytes.
    let core = render_sync_block(conflicted, &short, count, "");
    let list_budget = budget.saturating_sub(core.len());
    let list = budgeted_file_suffix(files, list_budget);
    let block = render_sync_block(conflicted, &short, count, &list);
    cut_to_bytes(&block, budget)
}

/// The exact agent-facing sentence for one sync outcome, with `list`
/// inserted at the `{list}` slot (the `: …` filename suffix, or empty).
fn render_sync_block(conflicted: bool, short: &str, count: usize, list: &str) -> String {
    if conflicted {
        format!(
            "Main sync: the source's current main ({short}) is already merged into your \
             starting HEAD, but the merge left conflict markers (<<<<<<< / ======= / \
             >>>>>>>) in {count} file(s){list}. Resolve every marked region keeping both \
             sides' intent, remove every marker, run the build and tests, and commit the \
             resolution as a new commit; never commit files that still contain markers. \
             Your earlier revision work is the merge's first parent."
        )
    } else {
        format!(
            "Main sync: the source's current main ({short}) was merged cleanly into your \
             starting revision base; the merge changed {count} file(s){list}. Your session \
             starts on that merge commit. Run the project's build and tests, and confirm the \
             merged result still holds before you report."
        )
    }
}

/// The file list as `a.rs, b.rs, and N more`, capped at
/// [`SYNC_FILES_LISTED`] names.
fn file_list(files: &[String]) -> String {
    let mut list = files
        .iter()
        .take(SYNC_FILES_LISTED)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > SYNC_FILES_LISTED {
        let _ = write!(list, ", and {} more", files.len() - SYNC_FILES_LISTED);
    }
    list
}

/// Turn a non-empty file list into the `: …` suffix a sentence uses.
fn list_suffix(list: &str) -> String {
    if list.is_empty() {
        String::new()
    } else {
        format!(": {list}")
    }
}

/// A `: …` file-list suffix guaranteed to fit `budget` bytes (including the
/// leading `": "`): the canonical capped enumeration first; then as many
/// whole filenames as fit with a `, … (+N more)` tail; then the count-only
/// `: N files` collapse; empty when even the collapse does not fit (the
/// core sentence already carries the file count).
fn budgeted_file_suffix(files: &[String], budget: usize) -> String {
    if files.is_empty() || budget == 0 {
        return String::new();
    }
    let canonical = list_suffix(&file_list(files));
    if canonical.len() <= budget {
        return canonical;
    }
    // Greedy whole-name enumeration with a remaining-count tail. Once a
    // candidate overflows, adding another whole name (", " plus the name)
    // grows the enumerated part by more than the tail's count can shrink,
    // so the last fitting prefix is the fullest one.
    let mut names = String::new();
    let mut best = String::new();
    for (index, name) in files.iter().enumerate() {
        if !names.is_empty() {
            names.push_str(", ");
        }
        names.push_str(name);
        let remaining = files.len() - index - 1;
        let candidate = if remaining > 0 {
            format!(": {names}, … (+{remaining} more)")
        } else {
            format!(": {names}")
        };
        if candidate.len() <= budget {
            best = candidate;
        } else {
            break;
        }
    }
    if !best.is_empty() {
        return best;
    }
    let collapsed = format!(": {} files", files.len());
    if collapsed.len() <= budget {
        return collapsed;
    }
    String::new()
}

/// Cut `text` to at most `max` bytes on a character boundary.
fn cut_to_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    text[..end].to_string()
}

/// The names differing between `from` and `to` in the bare `mirror`
/// (`git diff --name-only`).
pub(crate) fn diff_name_only(mirror: &str, from: &str, to: &str) -> Result<Vec<String>, String> {
    let stdout = sources::git(&["--git-dir", mirror, "diff", "--name-only", from, to])
        .map_err(|error| error.to_string())?;
    Ok(name_lines(&stdout))
}

/// Whether `head` is exactly the controller-published conflicted merge
/// `base` whose message carries [`CONFLICT_TRAILER`]: the agent made no
/// resolution commit and returned the starting merge itself. A different
/// head (a resolution commit, or any other return) is `false`.
pub(crate) fn unresolved_conflict_return(
    mirror: &str,
    base: &str,
    head: &str,
) -> Result<bool, String> {
    if base != head {
        return Ok(false);
    }
    let message = sources::git(&["--git-dir", mirror, "log", "-1", "--format=%B", base])
        .map_err(|error| error.to_string())?;
    Ok(message.contains(CONFLICT_TRAILER))
}

/// The first parent of `commit` in `mirror` (`<commit>^1`): for a
/// controller merge of the revision tip with main, the revision tip the
/// merge was built on.
pub(crate) fn first_parent(mirror: &str, commit: &str) -> Result<String, String> {
    sources::git(&["--git-dir", mirror, "rev-parse", &format!("{commit}^1")])
        .map_err(|error| error.to_string())
}

/// The report text recorded against the safe revision tip when an agent
/// returned the untouched conflicted merge base. The original report is
/// kept below a clear controller note.
pub(crate) fn guarded_return_report(
    agent: &str,
    original: &str,
    conflict_base: &str,
    safe_head: &str,
) -> String {
    let note = format!(
        "[spawn] The remote agent returned the conflicted merge base {base_short} unchanged: \
         main was merged into the revision tip with unresolved conflict markers and the agent \
         made no resolution commit. The marker-bearing merge {conflict_base} is kept in the \
         mirror and on the source at {base_ref}, but it is not pushed to the agent's branch \
         `refs/heads/spawn/{agent}`; this report is recorded against the revision tip \
         {tip_short} (the merge's first parent), which is where the branch stays. The task is \
         sent back with the conflicting files and marker blocks to resolve.",
        base_short = short_sha(conflict_base),
        tip_short = short_sha(safe_head),
        base_ref = remote_base_ref_for(conflict_base),
    );
    if original.trim().is_empty() {
        note
    } else {
        format!("{note}\n\n--- the remote agent's original report ---\n{original}")
    }
}

/// Minimum marker run length the hardened detector accepts. Git's default
/// `conflict-marker-size` is 7, but a `.gitattributes`
/// `conflict-marker-size` (or `merge.conflictMarkerSize`) can shorten the
/// markers below 7 (to 3 in the field, and smaller on some builds); a guard
/// that only looks for the seven-character `<<<<<<<` then misses a real
/// unresolved region. Three is the shortest run that cannot be an ordinary
/// punctuation line in the files this guard scans.
pub(crate) const MIN_CONFLICT_MARKER_RUN: usize = 3;

/// Whether `line` begins with a conflict-marker run of `ch` of at least
/// [`MIN_CONFLICT_MARKER_RUN`] identical characters. Git draws a marker as
/// exactly `conflict-marker-size` copies of `<`/`>` (the `=` separator is a
/// bare run); the opening/closing lines may carry the side label after a
/// space (`<<<<<<< HEAD`, `>>>>>>> main`), so only the prefix and the byte
/// after the run (end of line or whitespace) are constrained.
fn conflict_marker_prefix(line: &[u8], ch: u8) -> bool {
    let mut run = 0;
    while run < line.len() && line[run] == ch {
        run += 1;
    }
    run >= MIN_CONFLICT_MARKER_RUN && (run == line.len() || line[run].is_ascii_whitespace())
}

/// Whether `bytes` (a conflicted file's content at a returned commit) still
/// contains an unresolved conflict-marker region of ANY configured size:
/// an opening `<` prefix and a closing `>` prefix of at least
/// [`MIN_CONFLICT_MARKER_RUN`]. The `=` separator is not required for the
/// verdict so a region read mid-file still counts; the open+close pair is
/// the conflict signal and the prefix rule avoids treating ordinary lines
/// that merely contain `<<<`/`>>>` or a lone `===` underline (common in
/// Markdown/RST) as a conflict. Pure and deterministic, so the
/// `conflict-marker-size < 7` hardening has unit coverage without a git
/// repository.
pub(crate) fn contains_conflict_markers(bytes: &[u8]) -> bool {
    let mut opening = false;
    let mut closing = false;
    for raw_line in bytes.split(|&byte| byte == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if conflict_marker_prefix(line, b'<') {
            opening = true;
        }
        if conflict_marker_prefix(line, b'>') {
            closing = true;
        }
        if opening && closing {
            return true;
        }
    }
    false
}

/// Residual conflict state a remote agent's returned resolution may still
/// carry when it made a commit on the controller's conflicted base instead
/// of returning the base unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReturnedConflictResidue {
    /// The conflicted paths named in the base's structured trailer still
    /// contain conflict markers at the returned head (any marker size,
    /// including a custom `conflict-marker-size < 7`). The names are the
    /// display forms used in reports/prompts.
    ResidualMarkers {
        /// Files still carrying markers.
        files: Vec<String>,
    },
}

/// Inspect the agent's returned head `head` against the controller
/// conflicted merge `base` in `mirror`. Returns `Ok(None)` when `base` is
/// not a controller conflicted merge (no [`CONFLICT_TRAILER`]) or the
/// returned resolution is clean; otherwise the residual marker files. A git
/// read failure propagates as an error so the collector retries the pass
/// rather than judging an unreadable return clean (#483).
pub(crate) fn returned_conflict_residue(
    mirror: &str,
    base: &str,
    head: &str,
) -> Result<Option<ReturnedConflictResidue>, String> {
    let message = sources::git(&["--git-dir", mirror, "log", "-1", "--format=%B", base])
        .map_err(|error| error.to_string())?;
    if !message.contains(CONFLICT_TRAILER) {
        return Ok(None);
    }
    let raw_paths = conflict_unmerged_path_bytes(&message);
    let mut marked = Vec::new();
    for raw in &raw_paths {
        // Marker bytes are ASCII; only UTF-8 paths can be named through the
        // `head:<path>` spec of the UTF-8 git wrapper. A non-UTF-8 path is
        // still covered by the untouched-base trailer guard (head == base)
        // and by the lossless trailer itself.
        let Ok(path) = std::str::from_utf8(raw) else {
            continue;
        };
        let spec = format!("{head}:{path}");
        match sources::git(&["--git-dir", mirror, "show", &spec]) {
            Ok(text) => {
                if contains_conflict_markers(text.as_bytes()) {
                    marked.push(display_git_path(raw));
                }
            }
            // The agent deleted the path as its resolution (a delete/modify
            // conflict resolved toward the deleting side): the blob is gone
            // at `head`, which is a valid resolution, not residue.
            Err(error) if error.to_string().contains("does not exist") => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    if marked.is_empty() {
        Ok(None)
    } else {
        Ok(Some(ReturnedConflictResidue::ResidualMarkers {
            files: marked,
        }))
    }
}

/// The report note recorded against the safe revision tip when an agent's
/// distinct resolution commit still carries conflict markers. The polluted
/// head is never published to `refs/heads/spawn/<agent>`; the note sends the
/// task back with the still-marked files.
pub(crate) fn residual_conflict_report(
    agent: &str,
    original: &str,
    conflict_base: &str,
    safe_head: &str,
    files: &[String],
) -> String {
    let file_list = files.join(", ");
    let note = format!(
        "[spawn] The remote agent's resolution of the conflicted main sync base {base_short} \
         still carries unresolved conflict markers in {file_list} (the marker scan accepts \
         any configured marker size, including a custom conflict-marker-size below 7). The \
         returned head was not pushed to the agent branch `refs/heads/spawn/{agent}`; that \
         branch stays at the revision tip {tip_short} (the conflict merge's first parent). \
         The task is sent back with these files to resolve: remove every marker region, keep \
         both sides' intent, run the build and tests, and commit the resolution as a new \
         commit.",
        base_short = short_sha(conflict_base),
        tip_short = short_sha(safe_head),
    );
    if original.trim().is_empty() {
        note
    } else {
        format!("{note}\n\n--- the remote agent's original report ---\n{original}")
    }
}

/// Fold the source's current `main` (already read as `main` in `mirror`)
/// into a revising agent's tip `tip`, and publish the resulting base.
/// Returns `(base_commit, sync)`; the caller holds the mirror's safe hold
/// for the whole call and owns the baseline bundle of the returned base.
pub(crate) fn prepare_revision_base(
    root: &Path,
    mirror: &Path,
    source: &str,
    agent: &str,
    tip: &str,
    main: &str,
) -> Result<(String, MainSync), String> {
    let mirror_path = mirror.to_string_lossy().to_string();
    // Case A: the tip already contains main — the tip is the base as today.
    if crate::agent_jobs::is_ancestor(&mirror_path, main, tip)? {
        pin_immutable_base_ref(&mirror_path, source, tip)?;
        return Ok((tip.to_string(), MainSync::UpToDate));
    }
    // Case B: the tip is an ancestor of main — main is the new base and the
    // tip's work is already contained in it.
    if crate::agent_jobs::is_ancestor(&mirror_path, tip, main)? {
        let files = diff_name_only(&mirror_path, tip, main)?;
        pin_immutable_base_ref(&mirror_path, source, main)?;
        return Ok((
            main.to_string(),
            MainSync::MergedClean {
                main: main.to_string(),
                files,
            },
        ));
    }
    // Case C: diverged — build the merge in an RAII ephemeral clone.
    merge_diverged(root, mirror, source, agent, tip, main)
}

/// Pin an already-present base commit `base` under the immutable
/// [`REMOTE_BASE_REF_PREFIX`]`<base>` ref in the mirror (a local
/// `update-ref`) and publish that exact ref to `source` without force,
/// bounded by the push timeout. The ref name is content-addressed, so a
/// racing dispatch with another base writes another ref; a repeat pin of
/// the same base is an up-to-date push. `refs/heads/spawn/<agent>` is
/// never touched.
fn pin_immutable_base_ref(mirror_path: &str, source: &str, base: &str) -> Result<(), String> {
    let base_ref = remote_base_ref_for(base);
    sources::git(&["--git-dir", mirror_path, "update-ref", &base_ref, base])
        .map_err(|error| format!("pin the immutable base ref {base_ref} in the mirror: {error}"))?;
    push_base_ref(mirror_path, source, base, &base_ref)?;
    Ok(())
}

/// Bounded, non-force push of `base` to the source's `base_ref` (which
/// must be the SHA-named immutable ref).
fn push_base_ref(
    mirror_path: &str,
    source: &str,
    base: &str,
    base_ref: &str,
) -> Result<(), String> {
    push::git_bounded(
        &[
            "--git-dir",
            mirror_path,
            "push",
            "--quiet",
            "--",
            source,
            &format!("{base}:{base_ref}"),
        ],
        push::REMOTE_RETURN_PUSH_TIMEOUT,
    )
    .map_err(|error| {
        format!("push the immutable base ref {base_ref} ({base}) to {source}: {error}")
    })?;
    Ok(())
}

/// Case C: the diverged merge in the ephemeral clone, then publish `M` at
/// the dedicated mirror/source ref and verify its ancestry.
fn merge_diverged(
    root: &Path,
    mirror: &Path,
    source: &str,
    agent: &str,
    tip: &str,
    main: &str,
) -> Result<(String, MainSync), String> {
    let work = EphemeralMerge::create(root, mirror)?;
    let work_dir = work.path();
    git_in(work_dir, &["checkout", "--detach", tip])?;
    let merged = run_git(work_dir, &["merge", "--no-ff", "--no-commit", main]);
    let (merge_commit, sync) = finish_diverged_merge(work_dir, agent, tip, main, merged)?;

    let mirror_path = mirror.to_string_lossy().to_string();
    let base_ref = remote_base_ref_for(&merge_commit);
    let work_path = work_dir
        .to_str()
        .ok_or_else(|| "the ephemeral merge path is not UTF-8".to_string())?;
    // Fetch M and its objects into the mirror at the immutable SHA-named
    // ref. The source here is the local ephemeral clone, but the call is
    // bounded like every source read so a stuck git cannot freeze the pass.
    push::git_bounded(
        &[
            "--git-dir",
            &mirror_path,
            "fetch",
            "--quiet",
            "--no-tags",
            work_path,
            &format!("+HEAD:{base_ref}"),
        ],
        push::REMOTE_RETURN_PROBE_TIMEOUT,
    )
    .map_err(|error| format!("fetch the revision merge {merge_commit} into the mirror: {error}"))?;
    // The merge must have both sides as ancestors (it was built that way;
    // this verifies the fetched object graph before anything is published).
    // A discarded boolean would publish a base the graph does not support,
    // so each check is an explicit error.
    if !crate::agent_jobs::is_ancestor(&mirror_path, tip, &merge_commit)? {
        return Err(format!(
            "the published merge {merge_commit} does not descend from the revision tip {tip}"
        ));
    }
    if !crate::agent_jobs::is_ancestor(&mirror_path, main, &merge_commit)? {
        return Err(format!(
            "the published merge {merge_commit} does not descend from main {main}"
        ));
    }
    // Non-force publish of the immutable per-base ref to the source. The
    // ref name is M itself, so it can only ever name this merge; never
    // refs/heads/spawn/<agent>, which the agent's returns move.
    push_base_ref(&mirror_path, source, &merge_commit, &base_ref)?;
    Ok((merge_commit, sync))
}

/// The clean-merge commit message (exact work-order wording).
fn clean_message(main: &str) -> String {
    format!(
        "spawn: merge main ({}) into remote revision base",
        short_sha(main)
    )
}

/// The conflicted-merge commit message, carrying the guard trailer and the
/// structured unmerged-path metadata (UTF-8 strings verbatim, non-UTF-8 paths
/// lossless base64 objects).
fn conflicted_message(main: &str, files: &[Vec<u8>]) -> String {
    let paths = encode_unmerged_paths(files);
    format!(
        "spawn: merge main ({}) with conflicts to resolve\n\n{CONFLICT_TRAILER}\n\
         {UNMERGED_PATHS_TRAILER} {paths}",
        short_sha(main)
    )
}

fn encode_unmerged_paths(files: &[Vec<u8>]) -> String {
    let values = files
        .iter()
        .map(|bytes| match std::str::from_utf8(bytes) {
            Ok(utf8) => serde_json::Value::String(utf8.to_string()),
            Err(_) => serde_json::json!({
                "b64": base64::engine::general_purpose::STANDARD.encode(bytes)
            }),
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_string())
}

/// Lossless raw byte paths persisted by [`conflicted_message`]. UTF-8 paths
/// are encoded as JSON strings; non-UTF-8 paths use `{"b64": "..."}`.
#[allow(dead_code)] // Phase 3A's resolution guard consumes the lossless raw path bytes.
pub(crate) fn conflict_unmerged_path_bytes(message: &str) -> Vec<Vec<u8>> {
    let Some(raw) = message
        .lines()
        .find_map(|line| line.strip_prefix(UNMERGED_PATHS_TRAILER))
    else {
        return Vec::new();
    };
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(raw.trim()) else {
        return Vec::new();
    };
    let mut paths = Vec::with_capacity(items.len());
    for item in items {
        match item {
            serde_json::Value::String(text) => paths.push(text.into_bytes()),
            serde_json::Value::Object(map) if map.len() == 1 => {
                let Some(encoded) = map.get("b64").and_then(serde_json::Value::as_str) else {
                    return Vec::new();
                };
                let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
                    return Vec::new();
                };
                paths.push(decoded);
            }
            _ => return Vec::new(),
        }
    }
    paths
}

/// Read the structured unmerged paths persisted by [`conflicted_message`].
/// Valid UTF-8 paths are returned verbatim; non-UTF-8 bytes stay distinct via
/// `\xHH` escapes.
#[allow(dead_code)] // Phase 3A's resolution guard consumes this parser.
pub(crate) fn conflict_unmerged_paths(message: &str) -> Vec<String> {
    conflict_unmerged_path_bytes(message)
        .into_iter()
        .map(|bytes| display_git_path(&bytes))
        .collect()
}

/// Commit the staged merge in `work` with the controller identity and no
/// hooks (`--no-verify`). GPG signing is disabled on the command line so a
/// host with `commit.gpgsign=true` (or a signing helper that prompts or
/// hangs) cannot block the controller's merge commit.
fn commit_merge(work: &Path, message: &str) -> Result<(), String> {
    git_in(
        work,
        &[
            "-c",
            &format!("user.name={MERGE_NAME}"),
            "-c",
            &format!("user.email={MERGE_EMAIL}"),
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-verify",
            "-m",
            message,
        ],
    )?;
    Ok(())
}

/// Run a controller git read in `work` and return its trimmed stdout, or
/// the failure as a string. The call shares [`run_command_within`]'s wall
/// clock bound so a stuck merge helper cannot freeze the controller tick.
/// Classify a completed (or fail-closed) diverged `git merge` result before
/// any conflict staging or commit runs. Runner errors (timeouts, signal kills,
/// fatal exits, or incomplete pipe drains) propagate before touching the index.
fn finish_diverged_merge(
    work_dir: &Path,
    agent: &str,
    tip: &str,
    main: &str,
    merged: Result<GitResult, String>,
) -> Result<(String, MainSync), String> {
    let merged = merged?;
    if merged.success {
        let files = name_lines(&git_in(work_dir, &["diff", "--name-only", tip])?);
        commit_merge(work_dir, &clean_message(main))?;
        let merge_commit = git_in(work_dir, &["rev-parse", "HEAD"])?;
        return Ok((
            merge_commit,
            MainSync::MergedClean {
                main: main.to_string(),
                files,
            },
        ));
    }
    if merged.exit_code != Some(1) {
        return Err(git_result_error(
            work_dir,
            &["merge", "--no-ff", "--no-commit", main],
            &merged,
        ));
    }
    let unmerged = run_git(work_dir, &["ls-files", "-u", "-z"])?;
    if !unmerged.success {
        return Err(git_result_error(
            work_dir,
            &["ls-files", "-u", "-z"],
            &unmerged,
        ));
    }
    let raw_files = unmerged_index_paths(&unmerged.stdout);
    if raw_files.is_empty() {
        return Err(format!(
            "spawn: merge main ({}) into {agent}'s revision tip failed without unmerged paths: \
             {}",
            short_sha(main),
            merged.stderr
        ));
    }
    let files = raw_files
        .iter()
        .map(|bytes| display_git_path(bytes))
        .collect::<Vec<_>>();
    // Stage the conflicted tree exactly as it is (markers and all) and commit
    // it so the node agent starts on the marked state. `git add -A` also
    // resolves a modify/delete working tree in favor of the modified file, so
    // the trailer is the durable record that this path was unmerged before
    // that resolution.
    git_in(work_dir, &["add", "-A"])?;
    commit_merge(work_dir, &conflicted_message(main, &raw_files))?;
    let merge_commit = git_in(work_dir, &["rev-parse", "HEAD"])?;
    Ok((
        merge_commit,
        MainSync::Conflicted {
            main: main.to_string(),
            files,
        },
    ))
}

fn git_in(work: &Path, arguments: &[&str]) -> Result<String, String> {
    let result = run_git(work, arguments)?;
    if !result.success {
        return Err(git_result_error(work, arguments, &result));
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_string())
}

/// Format a non-zero or failed [`GitResult`] in the same shape as the old
/// unbounded [`git_in`] path.
fn git_result_error(work: &Path, arguments: &[&str], result: &GitResult) -> String {
    format!(
        "git {} in {} failed: {}",
        arguments.first().copied().unwrap_or(""),
        work.display(),
        result.stderr.trim()
    )
}

/// A git run whose exit status the caller branches on (the merge), preserving
/// raw stdout bytes for NUL-delimited unmerged index entries.
struct GitResult {
    success: bool,
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

/// Run a controller git command in `work`, propagating runner failures (timeout,
/// spawn/wait failure, incomplete pipe drain) cleanly under
/// [`GIT_COMMAND_TIMEOUT`].
fn run_git(work: &Path, arguments: &[&str]) -> Result<GitResult, String> {
    run_git_within(work, arguments, GIT_COMMAND_TIMEOUT)
}

/// [`run_git`] with an explicit timeout (also used by the timeout test).
fn run_git_within(work: &Path, arguments: &[&str], timeout: Duration) -> Result<GitResult, String> {
    let mut command = sources::controller_git();
    command.current_dir(work).args(arguments);
    let verb = arguments.first().copied().unwrap_or("");
    let output =
        run_command_within(command, timeout).map_err(|error| format!("run git {verb}: {error}"))?;
    Ok(GitResult {
        success: output.status.success(),
        exit_code: output.status.code(),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

/// Which pipe a reader sent.
#[derive(Clone, Copy)]
enum PipeStream {
    Stdout,
    Stderr,
}

type PipeOutcome = (PipeStream, Result<Vec<u8>, String>);

/// Run `command` in its own process group with stdout/stderr drained on
/// dedicated reader threads until `timeout`. Every process in the group is
/// killed and the child is reaped before returning; an incomplete pipe drain
/// after normal exit fails closed instead of returning truncated output.
#[cfg(unix)]
fn run_command_within(mut command: Command, timeout: Duration) -> Result<Output, String> {
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
    use std::os::unix::process::CommandExt as _;

    if timeout.is_zero() {
        return Err("timed out after 0 ms".to_string());
    }
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.spawn().map_err(|error| format!("spawn: {error}"))?;
    let group = Pid::from_child(&child);
    let pipes = spawn_pipe_readers(&mut child);
    let deadline = Instant::now() + timeout;
    let watch = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    let wait_error = loop {
        match waitid(WaitId::Pid(group), watch) {
            Ok(Some(_)) => break None,
            Ok(None) if Instant::now() >= deadline => {
                break Some(format!("timed out after {} ms", timeout.as_millis()));
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => break Some(format!("wait: {error}")),
        }
    };
    let _ = kill_process_group(group, Signal::KILL);
    let _ = child.kill();
    let status = child.wait();
    if let Some(error) = wait_error {
        let _ = drain_pipes(&pipes, GIT_PIPE_DRAIN);
        return Err(error);
    }
    let status = status.map_err(|error| format!("wait: {error}"))?;
    let (stdout, stderr) = drain_pipes(&pipes, GIT_PIPE_DRAIN)?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Non-Unix fallback keeping bounded wait and fail-closed pipe draining.
#[cfg(not(unix))]
fn run_command_within(mut command: Command, timeout: Duration) -> Result<Output, String> {
    if timeout.is_zero() {
        return Err("timed out after 0 ms".to_string());
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| format!("spawn: {error}"))?;
    let pipes = spawn_pipe_readers(&mut child);
    let deadline = Instant::now() + timeout;
    let status = match wait_for_child(&mut child, deadline, timeout) {
        Ok(status) => status,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = drain_pipes(&pipes, GIT_PIPE_DRAIN);
            return Err(error);
        }
    };
    let (stdout, stderr) = drain_pipes(&pipes, GIT_PIPE_DRAIN)?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(not(unix))]
fn wait_for_child(
    child: &mut std::process::Child,
    deadline: Instant,
    timeout: Duration,
) -> Result<std::process::ExitStatus, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(error) => return Err(format!("wait: {error}")),
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("timed out after {} ms", timeout.as_millis()));
        }
        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

/// Start one reader thread per child pipe and return their completion channel.
fn spawn_pipe_readers(child: &mut std::process::Child) -> Receiver<PipeOutcome> {
    let (sender, receiver) = mpsc::channel();
    read_pipe(child.stdout.take(), PipeStream::Stdout, sender.clone());
    read_pipe(child.stderr.take(), PipeStream::Stderr, sender);
    receiver
}

/// Read one pipe to EOF off the controller thread so a full pipe cannot
/// deadlock the child, reporting any read error fail-closed.
fn read_pipe<R: Read + Send + 'static>(
    pipe: Option<R>,
    stream: PipeStream,
    sender: mpsc::Sender<PipeOutcome>,
) {
    thread::spawn(move || {
        let outcome = match pipe {
            Some(mut pipe) => {
                let mut bytes = Vec::new();
                pipe.read_to_end(&mut bytes)
                    .map(|_| bytes)
                    .map_err(|error| error.to_string())
            }
            None => Ok(Vec::new()),
        };
        let _ = sender.send((stream, outcome));
    });
}

/// Collect both pipe results, failing closed if either stream errors or fails
/// to reach EOF within `drain`.
fn drain_pipes(
    pipes: &Receiver<PipeOutcome>,
    drain: Duration,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let deadline = Instant::now() + drain;
    let (mut stdout, mut stderr) = (None, None);
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match pipes.recv_timeout(left) {
            Ok((PipeStream::Stdout, Ok(bytes))) => stdout = Some(bytes),
            Ok((PipeStream::Stderr, Ok(bytes))) => stderr = Some(bytes),
            Ok((PipeStream::Stdout, Err(error))) => {
                return Err(format!("incomplete command output: read stdout: {error}"));
            }
            Ok((PipeStream::Stderr, Err(error))) => {
                return Err(format!("incomplete command output: read stderr: {error}"));
            }
            Err(_) => {
                return Err(
                    "incomplete command output: child pipe did not reach EOF before drain timeout"
                        .to_string(),
                );
            }
        }
    }
    match (stdout, stderr) {
        (Some(stdout), Some(stderr)) => Ok((stdout, stderr)),
        _ => Err("incomplete command output: missing stream result".to_string()),
    }
}

/// Parse unmerged stage 1/2/3 entries directly from `git ls-files -u -z`
/// without losing non-UTF-8 bytes or confusing rename records with conflicts.
fn unmerged_index_paths(stdout: &[u8]) -> Vec<Vec<u8>> {
    let mut paths = Vec::new();
    for record in stdout.split(|&byte| byte == b'\0') {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.iter().position(|&byte| byte == b'\t') else {
            continue;
        };
        let header = &record[..tab];
        let path = &record[tab + 1..];
        if path.is_empty() {
            continue;
        }
        let stage = header.rsplit(|&byte| byte == b' ').next();
        if matches!(stage, Some(b"1" | b"2" | b"3")) {
            paths.push(path.to_vec());
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Render raw git path bytes injectively for prompt/human display. Valid
/// UTF-8 paths not starting with `"` render verbatim; all other paths are
/// quoted with `\\`, `\"`, and `\xHH` escapes so no raw-byte path can collide
/// with a literal UTF-8 filename.
fn display_git_path(bytes: &[u8]) -> String {
    if let Ok(utf8) = std::str::from_utf8(bytes)
        && !utf8.starts_with('"')
    {
        return utf8.to_string();
    }
    let mut rendered = String::with_capacity(bytes.len() + 2);
    rendered.push('"');
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ch {
                '\\' => rendered.push_str("\\\\"),
                '"' => rendered.push_str("\\\""),
                other => rendered.push(other),
            }
        }
        for &byte in chunk.invalid() {
            let _ = write!(rendered, "\\x{byte:02x}");
        }
    }
    rendered.push('"');
    rendered
}

/// Split a `git diff --name-only` stdout into trimmed non-empty paths.
fn name_lines(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// An ephemeral clone of the source mirror used to build one revision
/// merge. Its directory is removed on drop (RAII; no recursive shell
/// removal).
struct EphemeralMerge {
    dir: PathBuf,
}

impl EphemeralMerge {
    /// Create `<root>/.remote-agent/merge-work/merge-<pid>-<nanos>-<seq>`
    /// and bounded `git clone --no-checkout --shared <mirror> <dir>` with
    /// terminal prompts disabled.
    fn create(root: &Path, mirror: &Path) -> Result<Self, String> {
        Self::create_within(root, mirror, GIT_COMMAND_TIMEOUT)
    }

    fn create_within(root: &Path, mirror: &Path, timeout: Duration) -> Result<Self, String> {
        let parent = root.join(".remote-agent").join("merge-work");
        fs::create_dir_all(&parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
        let seq = MERGE_WORK_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let dir = parent.join(format!("merge-{}-{nanos}-{seq}", std::process::id()));
        let mirror_path = mirror
            .to_str()
            .ok_or_else(|| "the mirror path is not UTF-8".to_string())?;
        let dir_path = dir
            .to_str()
            .ok_or_else(|| "the ephemeral merge path is not UTF-8".to_string())?;
        let mut command = sources::controller_git();
        command
            .args([
                "clone",
                "--no-checkout",
                "--shared",
                "--",
                mirror_path,
                dir_path,
            ])
            .env("GIT_TERMINAL_PROMPT", "0");
        let output = match run_command_within(command, timeout) {
            Ok(output) => output,
            Err(error) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(format!("run git clone: {error}"));
            }
        };
        if !output.status.success() {
            let _ = fs::remove_dir_all(&dir);
            return Err(format!(
                "git clone --shared {} {} failed: {}",
                mirror.display(),
                dir.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(Self { dir })
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for EphemeralMerge {
    fn drop(&mut self) {
        // The work clone is scratch: remove its tree recursively via the
        // standard library, never a shell `rm -rf`.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporary directory removed recursively on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "spawn-rms-{tag}-{}-{nanos}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Run the scrubbed test git with `-C dir`; return trimmed stdout.
    fn tgit(dir: &Path, args: &[&str]) -> String {
        let dir_arg = dir.to_str().expect("utf-8 dir");
        let mut full = vec!["-C", dir_arg];
        full.extend_from_slice(args);
        crate::sources::test_git(&full)
            .unwrap_or_else(|error| panic!("git {args:?} in {}: {error}", dir.display()))
    }

    /// Run the scrubbed test git, reporting whether it exited zero.
    fn tgit_ok(dir: &Path, args: &[&str]) -> bool {
        let dir_arg = dir.to_str().expect("utf-8 dir");
        let mut full = vec!["-C", dir_arg];
        full.extend_from_slice(args);
        crate::sources::test_git(&full).is_ok()
    }

    fn commit_file(dir: &Path, name: &str, content: &str, message: &str) -> String {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent dir");
        }
        fs::write(&path, content).expect("write file");
        tgit(dir, &["add", "--", name]);
        tgit(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--no-gpg-sign",
                "-qm",
                message,
            ],
        );
        tgit(dir, &["rev-parse", "HEAD"])
    }

    /// Seed a source repo on `main` with one base commit and clone a bare
    /// mirror of it; return `(seed, mirror, main_sha)`.
    fn seed_and_mirror(scratch: &Scratch) -> (PathBuf, PathBuf, String) {
        let seed = scratch.path().join("seed");
        fs::create_dir_all(&seed).expect("seed dir");
        tgit(&seed, &["init", "-b", "main"]);
        let main = commit_file(&seed, "base.txt", "base line\n", "main first");
        let mirror = scratch.path().join("mirror.git");
        tgit(
            scratch.path(),
            &[
                "clone",
                "--bare",
                "--",
                seed.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        (seed, mirror, main)
    }

    /// Build a true divergence from the seed's current main: an agent tip
    /// on `refs/heads/spawn/<agent>` adding `agent_file`, then main advances
    /// with `main_file`. Return `(tip, new_main)`.
    fn diverge(
        seed: &Path,
        agent: &str,
        agent_file: (&str, &str),
        main_file: (&str, &str),
    ) -> (String, String) {
        tgit(seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        let tip = commit_file(seed, agent_file.0, agent_file.1, "agent revision work");
        tgit(seed, &["checkout", "main"]);
        let new_main = commit_file(seed, main_file.0, main_file.1, "main moved on");
        (tip, new_main)
    }

    /// Fetch the diverged main and agent branch from the seed into the
    /// mirror at the refs the sync reads.
    fn fetch_divergence(mirror: &Path, seed: &Path, agent: &str) {
        tgit(
            mirror,
            &[
                "fetch",
                "--quiet",
                "--",
                seed.to_str().unwrap(),
                "+refs/heads/main:refs/heads/main",
                &format!("+refs/heads/spawn/{agent}:refs/spawn-integrate/{agent}"),
            ],
        );
    }

    fn merge_work_leftovers(scratch: &Scratch) -> usize {
        let parent = scratch.path().join(".remote-agent").join("merge-work");
        match fs::read_dir(&parent) {
            Ok(entries) => entries.filter_map(std::result::Result::ok).count(),
            Err(_) => 0,
        }
    }

    #[test]
    fn prompt_block_is_empty_without_a_sync_or_when_up_to_date() {
        assert_eq!(prompt_block_budgeted(None, SYNC_BLOCK_MAX_BYTES), "");
        assert_eq!(
            prompt_block_budgeted(Some(&MainSync::UpToDate), SYNC_BLOCK_MAX_BYTES),
            ""
        );
    }

    #[test]
    fn prompt_block_lists_files_and_caps_the_list() {
        let clean = MainSync::MergedClean {
            main: "0123456789abcdef0123456789abcdef01234567".to_string(),
            files: (0..100).map(|i| format!("src/module_{i}.rs")).collect(),
        };
        let block = prompt_block_budgeted(Some(&clean), SYNC_BLOCK_MAX_BYTES);
        assert!(block.contains("main (0123456789ab)"), "{block}");
        assert!(block.contains("and 80 more"), "{block}");
        assert!(
            block.len() <= SYNC_BLOCK_MAX_BYTES,
            "block was {} bytes",
            block.len()
        );

        let conflicted = MainSync::Conflicted {
            main: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            files: vec!["a.rs".to_string()],
        };
        let block = prompt_block_budgeted(Some(&conflicted), SYNC_BLOCK_MAX_BYTES);
        assert!(block.contains("conflict markers"), "{block}");
        assert!(block.contains("a.rs"), "{block}");
        // The internal guard trailer is not part of the agent-facing text.
        assert!(!block.contains(CONFLICT_TRAILER), "{block}");
        assert!(block.len() <= SYNC_BLOCK_MAX_BYTES);
    }

    #[test]
    fn cut_to_bytes_cuts_on_a_char_boundary() {
        let text = "é".repeat(10_000);
        let cut = cut_to_bytes(&text, 100);
        assert!(cut.len() <= 100);
        assert!(cut.is_char_boundary(cut.len()));
        assert_eq!(cut, "é".repeat(50));
        assert_eq!(cut_to_bytes("abc", 10), "abc");
    }

    #[test]
    fn unmerged_index_paths_parses_stages_and_preserves_raw_bytes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"100644 1111111111111111111111111111111111111111 1\tboth.txt\0");
        raw.extend_from_slice(b"100644 2222222222222222222222222222222222222222 2\tboth.txt\0");
        raw.extend_from_slice(
            b"100644 3333333333333333333333333333333333333333 3\tdir/line\nbreak.txt\0",
        );
        raw.extend_from_slice(b"100644 4444444444444444444444444444444444444444 2\tbad-\x80.txt\0");
        raw.extend_from_slice(b"100644 5555555555555555555555555555555555555555 3\tbad-\x81.txt\0");
        raw.extend_from_slice(
            b"100644 6666666666666666666666666666666666666666 0\tstaged-clean.txt\0",
        );

        let paths = unmerged_index_paths(&raw);
        assert_eq!(
            paths,
            vec![
                b"bad-\x80.txt".to_vec(),
                b"bad-\x81.txt".to_vec(),
                b"both.txt".to_vec(),
                b"dir/line\nbreak.txt".to_vec(),
            ]
        );
    }

    #[test]
    fn conflict_message_round_trips_structured_paths() {
        let files = vec![
            b"same.txt".to_vec(),
            b"dir/delete me.txt".to_vec(),
            b"dir/line\n\"quoted\".txt".to_vec(),
            b"bad-\x80.txt".to_vec(),
            b"bad-\x81.txt".to_vec(),
        ];
        let message = conflicted_message("0123456789abcdef", &files);
        assert!(message.contains(CONFLICT_TRAILER), "{message}");
        assert!(message.contains(UNMERGED_PATHS_TRAILER), "{message}");
        assert_eq!(conflict_unmerged_path_bytes(&message), files);
        let displayed = conflict_unmerged_paths(&message);
        assert_eq!(
            displayed,
            vec![
                "same.txt",
                "dir/delete me.txt",
                "dir/line\n\"quoted\".txt",
                "\"bad-\\x80.txt\"",
                "\"bad-\\x81.txt\"",
            ]
        );
        assert!(conflict_unmerged_path_bytes("older conflict message").is_empty());
        assert!(conflict_unmerged_paths("older conflict message").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_drains_output_and_kills_a_slow_child() {
        let mut quick = Command::new("sh");
        quick.args(["-c", "printf stdout-text; printf stderr-text >&2"]);
        let output = run_command_within(quick, Duration::from_secs(2)).expect("successful command");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "stdout-text");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "stderr-text");

        let mut slow = Command::new("sleep");
        slow.arg("30");
        let started = Instant::now();
        let error = run_command_within(slow, Duration::from_millis(30))
            .expect_err("sleep exceeds the inner timeout");
        assert!(error.contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_kills_process_group_descendants_on_timeout() {
        let scratch = Scratch::new("pgroup-kill");
        let marker = scratch.path().join("descendant-ran");
        let script = format!("(sleep 0.15 && : > \"{}\") & wait", marker.display());
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]);
        let err = run_command_within(cmd, Duration::from_millis(30)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        thread::sleep(Duration::from_millis(250));
        assert!(
            !marker.exists(),
            "descendant survived timeout and created marker"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_errors_when_detached_helper_holds_pipe_open() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "(setsid sleep 1 </dev/null 2>/dev/null) & sleep 0.05; printf partial",
        ]);
        let err = run_command_within(cmd, Duration::from_secs(2))
            .expect_err("detached writer keeping stdout open past drain must fail closed");
        assert!(err.contains("incomplete"), "{err}");
    }

    #[test]
    fn ephemeral_clone_is_bounded_and_cleans_up_on_timeout() {
        let scratch = Scratch::new("clone-timeout");
        let (_, mirror, _) = seed_and_mirror(&scratch);
        let err = EphemeralMerge::create_within(scratch.path(), &mirror, Duration::ZERO)
            .err()
            .expect("zero timeout must fail bounded clone");
        assert!(err.contains("timed out"), "{err}");
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }

    #[test]
    fn budgeted_block_keeps_the_core_and_never_exceeds_its_budget() {
        let huge = MainSync::Conflicted {
            main: "abcdef0123456789abcdef0123456789abcdef01".to_string(),
            files: (0..5_000).map(|i| format!("src/module_{i}.rs")).collect(),
        };
        // At the fixed cap the historical rendering is unchanged in shape:
        // the canonical 20-name list with the remainder counted.
        let full = prompt_block_budgeted(Some(&huge), SYNC_BLOCK_MAX_BYTES);
        assert!(full.len() <= SYNC_BLOCK_MAX_BYTES, "{}", full.len());
        assert!(full.contains("Resolve every marked region"), "{full}");
        assert!(full.contains("and 4980 more"), "{full}");

        // A tight budget still carries the whole core instruction and a
        // bounded, char-clean list tail.
        for budget in [0usize, 1, 40, 120, 300, 460, 617, 1_400] {
            let block = prompt_block_budgeted(Some(&huge), budget);
            assert!(
                block.len() <= budget,
                "budget {budget}: {} bytes",
                block.len()
            );
            assert!(block.is_char_boundary(block.len()), "budget {budget}");
            if budget >= 424 {
                assert!(
                    block.contains("Resolve every marked region keeping both sides' intent"),
                    "budget {budget} lost the core: {block}"
                );
                assert!(block.contains("5000 file(s)"), "budget {budget}: {block}");
            }
        }
        // At a budget just above the conflict core the list collapses to the
        // count form or a clean `… (+N more)` tail, never a mid-name cut.
        let tight = prompt_block_budgeted(Some(&huge), 460);
        assert!(tight.contains("Resolve every marked region"), "{tight}");
        assert!(
            tight.contains("… (+") || tight.contains(": 5000 files"),
            "expected a clean list reduction: {tight}"
        );

        let clean_huge = MainSync::MergedClean {
            main: "0123456789abcdef0123456789abcdef01234567".to_string(),
            files: (0..10_000).map(|i| format!("f{i}.rs")).collect(),
        };
        let block = prompt_block_budgeted(Some(&clean_huge), 320);
        assert!(block.len() <= 320, "{}", block.len());
        assert!(block.contains("merged cleanly"), "{block}");
        assert!(block.contains("10000 file(s)"), "{block}");
        assert!(block.is_char_boundary(block.len()));
    }

    #[test]
    fn case_a_tip_already_contains_main_is_up_to_date() {
        let scratch = Scratch::new("case-a");
        let (seed, mirror, main) = seed_and_mirror(&scratch);
        let (base, sync) = prepare_revision_base(
            scratch.path(),
            &mirror,
            &seed.to_string_lossy(),
            "agent-a",
            &main,
            &main,
        )
        .expect("case A");
        assert_eq!(base, main);
        assert_eq!(sync, MainSync::UpToDate);
        // Case A returns before creating the ephemeral workspace.
        assert!(!scratch.path().join(".remote-agent").exists());
        // The tip (== main here) is pinned under its immutable SHA ref in
        // both mirror and source.
        let base_ref = remote_base_ref_for(&main);
        assert_eq!(tgit(&mirror, &["rev-parse", &base_ref]), main);
        assert_eq!(tgit(&seed, &["rev-parse", &base_ref]), main);
    }

    #[test]
    fn case_b_tip_behind_main_becomes_main_with_changed_files() {
        let scratch = Scratch::new("case-b");
        let (seed, mirror, old_main) = seed_and_mirror(&scratch);
        // Advance main in the seed with a new commit on the same branch.
        let new_main = commit_file(
            &seed,
            "main.txt",
            "main line 1\nmain line 2\n",
            "main second",
        );
        tgit(
            &mirror,
            &[
                "fetch",
                "--quiet",
                "--",
                seed.to_str().unwrap(),
                "+refs/heads/main:refs/heads/main",
            ],
        );
        let (base, sync) = prepare_revision_base(
            scratch.path(),
            &mirror,
            &seed.to_string_lossy(),
            "agent-b",
            &old_main,
            &new_main,
        )
        .expect("case B");
        assert_eq!(base, new_main);
        match sync {
            MainSync::MergedClean { main, files } => {
                assert_eq!(main, new_main);
                assert!(files.contains(&"main.txt".to_string()), "{files:?}");
            }
            other => panic!("expected MergedClean, got {other:?}"),
        }
        // Case B creates no ephemeral merge.
        assert!(!scratch.path().join(".remote-agent").exists());
        // The folded main commit B is pinned under its immutable SHA ref
        // in both mirror and source.
        let base_ref = remote_base_ref_for(&new_main);
        assert_eq!(tgit(&mirror, &["rev-parse", &base_ref]), new_main);
        assert_eq!(tgit(&seed, &["rev-parse", &base_ref]), new_main);
    }

    #[test]
    fn case_c_clean_diverged_merge_is_published_to_the_base_ref() {
        let scratch = Scratch::new("case-c-clean");
        let (seed, mirror, _main) = seed_and_mirror(&scratch);
        let agent = "agent-c";
        let (tip, new_main) = diverge(
            &seed,
            agent,
            ("work.txt", "agent work\n"),
            ("main2.txt", "more main\n"),
        );
        fetch_divergence(&mirror, &seed, agent);
        let source = seed.to_string_lossy().to_string();
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &new_main)
                .expect("case C clean");
        match sync {
            MainSync::MergedClean { main: m, files } => {
                assert_eq!(m, new_main);
                assert!(
                    files.contains(&"main2.txt".to_string())
                        || files.contains(&"work.txt".to_string()),
                    "{files:?}"
                );
            }
            other => panic!("expected MergedClean, got {other:?}"),
        }
        // The mirror holds the immutable SHA-named base ref at M with
        // both parents.
        let base_ref = remote_base_ref_for(&base);
        let ref_sha = tgit(&mirror, &["rev-parse", &base_ref]);
        assert_eq!(ref_sha, base);
        assert!(crate::agent_jobs::is_ancestor(&mirror.to_string_lossy(), &tip, &base).unwrap());
        assert!(
            crate::agent_jobs::is_ancestor(&mirror.to_string_lossy(), &new_main, &base).unwrap()
        );
        // The source received the non-force-pushed immutable base ref.
        let source_ref = tgit(&seed, &["rev-parse", &base_ref]);
        assert_eq!(source_ref, base);
        // The agent's branch on the source stays at the tip: the sync never
        // moves refs/heads/spawn/<agent>.
        let agent_branch = tgit(&seed, &["rev-parse", &format!("refs/heads/spawn/{agent}")]);
        assert_eq!(agent_branch, tip);
        // The ephemeral clone was removed by its Drop.
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }

    #[test]
    fn case_c_conflicted_merge_carries_trailer_and_guard_detects_it() {
        let scratch = Scratch::new("case-c-conflict");
        let (seed, mirror, _main) = seed_and_mirror(&scratch);
        let agent = "agent-x";
        // Build a common commit adding same.txt on the agent branch, then
        // diverge both sides rewriting that same line from the common text.
        tgit(&seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        let common = commit_file(&seed, "same.txt", "base line\n", "common same");
        let tip = commit_file(&seed, "same.txt", "agent side\n", "agent changes same");
        tgit(&seed, &["checkout", "main"]);
        // Bring same.txt (the common commit's version) onto main and commit.
        tgit(&seed, &["checkout", &common, "--", "same.txt"]);
        tgit(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "main adds same",
            ],
        );
        let new_main = commit_file(&seed, "same.txt", "main side\n", "main changes same");
        fetch_divergence(&mirror, &seed, agent);
        let source = seed.to_string_lossy().to_string();
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &new_main)
                .expect("case C conflict is a recorded outcome, not an error");
        match sync {
            MainSync::Conflicted { main: m, files } => {
                assert_eq!(m, new_main);
                assert_eq!(files, vec!["same.txt".to_string()], "{files:?}");
            }
            other => panic!("expected Conflicted, got {other:?}"),
        }
        // The merge message carries the trailer and the committed tree has
        // markers. Reads go through the scrubbed test git like the rest of
        // the harness (the controller git is only for production paths).
        let message = tgit(&mirror, &["log", "-1", "--format=%B", &base]);
        assert!(message.contains(CONFLICT_TRAILER), "{message}");
        let blob = tgit(&mirror, &["show", &format!("{base}:same.txt")]);
        assert!(blob.contains("<<<<<<<"), "markers committed: {blob}");
        // The guard recognises the untouched return and resolves to M^1 = tip.
        assert!(unresolved_conflict_return(&mirror.to_string_lossy(), &base, &base).unwrap());
        assert!(!unresolved_conflict_return(&mirror.to_string_lossy(), &base, &tip).unwrap());
        let safe = first_parent(&mirror.to_string_lossy(), &base).unwrap();
        assert_eq!(safe, tip);
        let note = guarded_return_report(agent, "my report", &base, &safe);
        assert!(note.contains("my report"));
        assert!(note.contains("recorded against the revision tip"));
        // The source's agent branch stays at the tip, never at M.
        let agent_branch = tgit(&seed, &["rev-parse", &format!("refs/heads/spawn/{agent}")]);
        assert_eq!(agent_branch, tip);
        // The conflict merge M is pinned under its immutable SHA ref in
        // both mirror and source.
        let base_ref = remote_base_ref_for(&base);
        assert_eq!(tgit(&mirror, &["rev-parse", &base_ref]), base);
        let source_base = tgit(&seed, &["rev-parse", &base_ref]);
        assert_eq!(source_base, base);
        assert_eq!(merge_work_leftovers(&scratch), 0);
        // A missing ref check is a failed git, not a panic.
        assert!(!tgit_ok(
            &seed,
            &["rev-parse", "--verify", "--quiet", "refs/heads/nope"]
        ));
    }

    #[test]
    fn delete_modify_conflict_persists_the_path_without_markers() {
        let scratch = Scratch::new("case-c-delete-modify");
        let (seed, mirror, _main) = seed_and_mirror(&scratch);
        let agent = "agent-dm";
        let path = "deleted-by-main.txt";
        // The file must exist at the merge base: main can only delete a path
        // that both sides inherited. Adding it only on the agent branch would
        // be add/add or an agent-only change, not delete/modify.
        commit_file(&seed, path, "common base\n", "common file");

        tgit(&seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        let tip = commit_file(&seed, path, "agent modified this file\n", "agent modifies");
        tgit(&seed, &["checkout", "main"]);
        tgit(&seed, &["rm", "-q", "--", path]);
        tgit(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "main deletes the file",
            ],
        );
        let new_main = tgit(&seed, &["rev-parse", "HEAD"]);
        fetch_divergence(&mirror, &seed, agent);

        let source = seed.to_string_lossy().to_string();
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &new_main)
                .expect("delete/modify conflict is a recorded outcome");
        match sync {
            MainSync::Conflicted { files, .. } => {
                assert_eq!(files, vec![path.to_string()], "{files:?}");
            }
            other => panic!("expected Conflicted, got {other:?}"),
        }

        let message = tgit(&mirror, &["log", "-1", "--format=%B", &base]);
        assert!(message.contains(CONFLICT_TRAILER), "{message}");
        assert!(message.contains(UNMERGED_PATHS_TRAILER), "{message}");
        assert_eq!(
            conflict_unmerged_paths(&message),
            vec![path.to_string()],
            "the durable trailer must survive `git add -A`: {message}"
        );
        assert!(unresolved_conflict_return(&mirror.to_string_lossy(), &base, &base).unwrap());
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }

    #[test]
    fn clean_rename_from_uu_prefixed_path_is_not_persisted_as_conflict() {
        let scratch = Scratch::new("clean-rename-uu");
        let (seed, mirror, _main) = seed_and_mirror(&scratch);
        let agent = "agent-uu";
        commit_file(
            &seed,
            "UU phantom.txt",
            "rename source\n",
            "add uu-named file",
        );
        commit_file(&seed, "same.txt", "base line\n", "add same");

        tgit(&seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        let tip = commit_file(&seed, "same.txt", "agent side\n", "agent edits same");

        tgit(&seed, &["checkout", "main"]);
        tgit(&seed, &["mv", "UU phantom.txt", "renamed.txt"]);
        let _ = commit_file(
            &seed,
            "same.txt",
            "main side\n",
            "main edits same and renames",
        );
        let new_main = tgit(&seed, &["rev-parse", "HEAD"]);
        fetch_divergence(&mirror, &seed, agent);

        let source = seed.to_string_lossy().to_string();
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &new_main)
                .expect("conflict recorded");
        match sync {
            MainSync::Conflicted { files, .. } => {
                assert_eq!(files, vec!["same.txt".to_string()], "{files:?}");
            }
            other => panic!("expected Conflicted, got {other:?}"),
        }
        let message = tgit(&mirror, &["log", "-1", "--format=%B", &base]);
        assert_eq!(
            conflict_unmerged_path_bytes(&message),
            vec![b"same.txt".to_vec()]
        );
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_conflicting_paths_remain_distinct_through_trailer() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let scratch = Scratch::new("non-utf8-conflict");
        let (seed, mirror, _main) = seed_and_mirror(&scratch);
        let agent = "agent-raw";
        let path_a = b"bad-\x80.txt";
        let path_b = b"bad-\x81.txt";
        let os_a = OsStr::from_bytes(path_a);
        let os_b = OsStr::from_bytes(path_b);
        let run_raw = |args: &[&OsStr]| {
            let out = crate::sources::controller_git();
            let mut cmd = std::process::Command::new(out.get_program());
            for (k, v) in out.get_envs() {
                if let Some(v) = v {
                    cmd.env(k, v);
                } else {
                    cmd.env_remove(k);
                }
            }
            cmd.current_dir(&seed).args(args);
            let status = cmd.status().unwrap();
            assert!(status.success(), "git failed: {args:?}");
        };
        let commit_raw = |msg: &str| {
            tgit(
                &seed,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "--no-gpg-sign",
                    "-qm",
                    msg,
                ],
            )
        };

        fs::write(seed.join(Path::new(os_a)), b"base a\n").unwrap();
        fs::write(seed.join(Path::new(os_b)), b"base b\n").unwrap();
        run_raw(&[OsStr::new("add"), OsStr::new("--"), os_a, os_b]);
        commit_raw("common non-utf8 files");

        tgit(&seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        fs::write(seed.join(Path::new(os_a)), b"agent a\n").unwrap();
        fs::write(seed.join(Path::new(os_b)), b"agent b\n").unwrap();
        run_raw(&[OsStr::new("add"), OsStr::new("--"), os_a, os_b]);
        commit_raw("agent non-utf8 changes");
        let tip = tgit(&seed, &["rev-parse", "HEAD"]);

        tgit(&seed, &["checkout", "main"]);
        fs::write(seed.join(Path::new(os_a)), b"main a\n").unwrap();
        fs::write(seed.join(Path::new(os_b)), b"main b\n").unwrap();
        run_raw(&[OsStr::new("add"), OsStr::new("--"), os_a, os_b]);
        commit_raw("main non-utf8 changes");
        let new_main = tgit(&seed, &["rev-parse", "HEAD"]);
        fetch_divergence(&mirror, &seed, agent);

        let source = seed.to_string_lossy().to_string();
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &new_main)
                .expect("non-utf8 conflict recorded");
        match sync {
            MainSync::Conflicted { files, .. } => {
                assert_eq!(
                    files,
                    vec![
                        "\"bad-\\x80.txt\"".to_string(),
                        "\"bad-\\x81.txt\"".to_string(),
                    ],
                    "{files:?}"
                );
            }
            other => panic!("expected Conflicted, got {other:?}"),
        }
        let message = tgit(&mirror, &["log", "-1", "--format=%B", &base]);
        assert_eq!(
            conflict_unmerged_path_bytes(&message),
            vec![path_a.to_vec(), path_b.to_vec()]
        );
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }

    #[test]
    fn display_git_path_is_injective_for_literal_escapes_and_raw_bytes() {
        let variants = [
            b"bad-\x80.txt".as_slice(),
            b"bad-\\x80.txt".as_slice(),
            b"\"bad-\\x80.txt\"".as_slice(),
            b"bad-\x81.txt".as_slice(),
        ];
        let rendered = variants
            .iter()
            .map(|raw| display_git_path(raw))
            .collect::<Vec<_>>();
        let mut unique = rendered.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), variants.len(), "{rendered:?}");
        assert_eq!(display_git_path(b"same.txt"), "same.txt");
        assert_eq!(
            display_git_path(b"dir/line\n\"quoted\".txt"),
            "dir/line\n\"quoted\".txt"
        );
    }

    #[test]
    fn runner_error_on_merge_never_stages_or_commits_populated_unmerged_index() {
        let scratch = Scratch::new("runner-err-no-commit");
        let (seed, mirror, _main) = seed_and_mirror(&scratch);
        let agent = "agent-err";
        tgit(&seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        commit_file(&seed, "same.txt", "base\n", "common");
        let tip = commit_file(&seed, "same.txt", "agent\n", "agent edits");
        tgit(&seed, &["checkout", "main"]);
        commit_file(&seed, "same.txt", "base\n", "common main");
        tgit(
            &seed,
            &["reset", "--hard", &tgit(&seed, &["rev-parse", "HEAD~1"])],
        );
        commit_file(&seed, "same.txt", "main base\n", "main same");
        let new_main = commit_file(&seed, "same.txt", "main side\n", "main side");
        fetch_divergence(&mirror, &seed, agent);

        let work = EphemeralMerge::create(scratch.path(), &mirror).unwrap();
        let work_dir = work.path();
        git_in(work_dir, &["checkout", "--detach", &tip]).unwrap();
        let real_conflict = run_git(work_dir, &["merge", "--no-ff", "--no-commit", &new_main])
            .expect("conflict exits cleanly with status 1");
        assert!(!real_conflict.success);
        assert_eq!(real_conflict.exit_code, Some(1));
        assert!(
            !unmerged_index_paths(&run_git(work_dir, &["ls-files", "-u", "-z"]).unwrap().stdout)
                .is_empty()
        );

        let runner_err = finish_diverged_merge(
            work_dir,
            agent,
            &tip,
            &new_main,
            Err("run git merge: incomplete command output: pipe timeout".to_string()),
        )
        .unwrap_err();
        assert!(runner_err.contains("incomplete"), "{runner_err}");

        let signal_err = finish_diverged_merge(
            work_dir,
            agent,
            &tip,
            &new_main,
            Ok(GitResult {
                success: false,
                exit_code: None,
                stdout: Vec::new(),
                stderr: "killed by signal".to_string(),
            }),
        )
        .unwrap_err();
        assert!(signal_err.contains("killed by signal"), "{signal_err}");

        let fatal_err = finish_diverged_merge(
            work_dir,
            agent,
            &tip,
            &new_main,
            Ok(GitResult {
                success: false,
                exit_code: Some(128),
                stdout: Vec::new(),
                stderr: "fatal merge failure".to_string(),
            }),
        )
        .unwrap_err();
        assert!(fatal_err.contains("fatal merge failure"), "{fatal_err}");

        // HEAD stayed at `tip` and the unmerged index was never staged or committed.
        assert_eq!(git_in(work_dir, &["rev-parse", "HEAD"]).unwrap(), tip);
        let still_unmerged =
            unmerged_index_paths(&run_git(work_dir, &["ls-files", "-u", "-z"]).unwrap().stdout);
        assert_eq!(still_unmerged, vec![b"same.txt".to_vec()]);
    }

    #[test]
    fn conflict_marker_detector_accepts_any_marker_size_and_rejects_plain_lines() {
        // The historical seven-character markers.
        let default_size = b"<<<<<<< ours\nline one\n=======\nline two\n>>>>>>> theirs\n";
        assert!(contains_conflict_markers(default_size));
        // A custom conflict-marker-size below 7 (the #483 hardening): size 3.
        let short = b"<<<\nagent side\n===\nmain side\n>>>\n";
        assert!(contains_conflict_markers(short));
        // CRLF and a marker region read without the separator still counts
        // as long as both open and close runs are present.
        let crlf = b"<<<<\r\nx\r\n>>>>\r\n";
        assert!(contains_conflict_markers(crlf));
        // A lone separator underline (Markdown/RST) is not a conflict.
        assert!(!contains_conflict_markers(b"Title\n=====\n\nSome text\n"));
        // A line that merely contains marker characters with other text or
        // spaces is not a marker run.
        assert!(!contains_conflict_markers(b"a <<< b and >>> c\n"));
        // An opening run with no closing run is not a complete region.
        assert!(!contains_conflict_markers(b"<<<<<<<\nonly one side\n"));
        // Runs shorter than the floor (size 1/2) are not treated as markers.
        assert!(!contains_conflict_markers(b"<\n=\n>\n"));
    }

    #[test]
    fn residual_conflict_report_names_files_and_safe_tip() {
        let note = residual_conflict_report(
            "agent-z",
            "my report",
            "0123456789abcdef0123456789abcdef0123456789",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &["same.txt".to_string(), "dir/other.rs".to_string()],
        );
        assert!(note.contains("same.txt"), "{note}");
        assert!(note.contains("dir/other.rs"), "{note}");
        assert!(note.contains("conflict markers"), "{note}");
        assert!(note.contains("refs/heads/spawn/agent-z"), "{note}");
        assert!(note.contains("0123456789ab"), "{note}"); // base short
        assert!(note.contains("aaaaaaaaaaaa"), "{note}"); // safe tip short
        assert!(note.contains("my report"), "{note}"); // original report kept
        // An empty original report yields only the controller note.
        let bare = residual_conflict_report(
            "agent-z",
            "",
            "0123456789abcdef0123456789abcdef0123456789",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &["same.txt".to_string()],
        );
        assert!(!bare.contains("original report"), "{bare}");
    }

    /// Build the same true divergence as the conflict test but pin
    /// `conflict-marker-size=3` via `.gitattributes` in the common commit,
    /// so the controller's conflicted merge carries three-character markers
    /// the old seven-character substring check missed. The resolution guard
    /// must detect the residue at the conflicted head and clear on the safe
    /// first parent / a clean resolution.
    #[allow(clippy::too_many_lines)] // one multi-phase real-git end-to-end scenario
    #[test]
    fn short_marker_size_from_gitattributes_is_caught_by_the_resolution_guard() {
        let scratch = Scratch::new("short-marker-size");
        let (seed, mirror, _main) = seed_and_mirror(&scratch);
        let agent = "agent-short";
        let path = "same.txt";
        // Build the same true divergence as the conflict test, but put a
        // `conflict-marker-size=3` attribute on the common commit (on the
        // agent branch, which the ephemeral merge checks out as `tip`).
        tgit(&seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        fs::write(
            seed.join(".gitattributes"),
            format!("{path} conflict-marker-size=3\n"),
        )
        .expect("write gitattributes");
        tgit(&seed, &["add", "--", ".gitattributes"]);
        // `commit_file` stages `path` and commits the whole index, so the
        // common commit carries both `.gitattributes` and the base file.
        let common = commit_file(&seed, path, "base line\n", "common same");
        let tip = commit_file(&seed, path, "agent side\n", "agent changes same");
        tgit(&seed, &["checkout", "main"]);
        tgit(&seed, &["checkout", &common, "--", path]);
        tgit(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "main adds same",
            ],
        );
        let new_main = commit_file(&seed, path, "main side\n", "main changes same");
        fetch_divergence(&mirror, &seed, agent);
        let source = seed.to_string_lossy().to_string();
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &new_main)
                .expect("short-marker conflict is a recorded outcome");
        match sync {
            MainSync::Conflicted { files, .. } => {
                assert_eq!(files, vec![path.to_string()], "{files:?}");
            }
            other => panic!("expected Conflicted, got {other:?}"),
        }
        // The committed conflict tree really uses the short markers.
        let blob = tgit(&mirror, &["show", &format!("{base}:{path}")]);
        assert!(blob.contains("<<<"), "short opening marker: {blob}");
        assert!(blob.contains(">>>"), "short closing marker: {blob}");
        assert!(
            !blob.contains("<<<<<<<"),
            "must not use the 7-char marker: {blob}"
        );

        let mirror_path = mirror.to_string_lossy().to_string();
        // The guard sees the residue at the conflicted base head.
        let residue = returned_conflict_residue(&mirror_path, &base, &base)
            .expect("guard read")
            .expect("short markers are residue");
        match residue {
            ReturnedConflictResidue::ResidualMarkers { files } => {
                assert_eq!(files, vec![path.to_string()], "{files:?}");
            }
        }
        // The safe first parent (the agent's clean tip) has no markers.
        let safe = first_parent(&mirror_path, &base).expect("first parent");
        assert_eq!(safe, tip);
        assert!(
            returned_conflict_residue(&mirror_path, &base, &safe)
                .expect("guard read")
                .is_none(),
            "the clean revision tip is not residue"
        );

        // A distinct resolution commit that merely adds an empty commit on
        // top of M keeps the short markers and must be caught at its head.
        tgit(
            &seed,
            &[
                "fetch",
                "--quiet",
                "--",
                &source,
                &format!("+{base}:refs/spawn-remote-base/{base}"),
            ],
        );
        tgit(&seed, &["checkout", "--detach", &base]);
        tgit(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--no-gpg-sign",
                "--allow-empty",
                "-qm",
                "agent empty resolution that leaves markers",
            ],
        );
        let still_marked = tgit(&seed, &["rev-parse", "HEAD"]);
        tgit(
            &mirror,
            &[
                "fetch",
                "--quiet",
                "--",
                &source,
                &format!("+{still_marked}:refs/heads/test-still-marked"),
            ],
        );
        let residue =
            returned_conflict_residue(&mirror_path, &base, "refs/heads/test-still-marked")
                .expect("guard read")
                .expect("a distinct still-marked resolution is residue");
        assert!(matches!(
            residue,
            ReturnedConflictResidue::ResidualMarkers { ref files } if files == &vec![path.to_string()]
        ));

        // A real resolution that removes the markers is clean.
        tgit(&seed, &["checkout", "--detach", &still_marked]);
        fs::write(seed.join(path), "resolved keeping both intents\n").expect("write resolution");
        tgit(&seed, &["add", "--", path]);
        tgit(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "agent resolves short markers",
            ],
        );
        let resolved = tgit(&seed, &["rev-parse", "HEAD"]);
        tgit(
            &mirror,
            &[
                "fetch",
                "--quiet",
                "--",
                &source,
                &format!("+{resolved}:refs/heads/test-resolved"),
            ],
        );
        assert!(
            returned_conflict_residue(&mirror_path, &base, "refs/heads/test-resolved")
                .expect("guard read")
                .is_none(),
            "a marker-free resolution is clean"
        );
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }
}
