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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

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
    let (merge_commit, sync) = if merged.success {
        let files = name_lines(&git_in(work_dir, &["diff", "--name-only", tip])?);
        commit_merge(work_dir, &clean_message(main))?;
        let merge_commit = git_in(work_dir, &["rev-parse", "HEAD"])?;
        (
            merge_commit.clone(),
            MainSync::MergedClean {
                main: main.to_string(),
                files,
            },
        )
    } else {
        let files = name_lines(&git_in(
            work_dir,
            &["diff", "--name-only", "--diff-filter=U"],
        )?);
        if files.is_empty() {
            return Err(format!(
                "spawn: merge main ({}) into {agent}'s revision tip failed without unmerged \
                 paths: {}",
                short_sha(main),
                merged.stderr
            ));
        }
        // Stage the conflicted tree exactly as it is (markers and all) and
        // commit it so the node agent starts on the marked state.
        git_in(work_dir, &["add", "-A"])?;
        commit_merge(work_dir, &conflicted_message(main))?;
        let merge_commit = git_in(work_dir, &["rev-parse", "HEAD"])?;
        (
            merge_commit.clone(),
            MainSync::Conflicted {
                main: main.to_string(),
                files,
            },
        )
    };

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

/// The conflicted-merge commit message, carrying the guard trailer.
fn conflicted_message(main: &str) -> String {
    format!(
        "spawn: merge main ({}) with conflicts to resolve\n\n{CONFLICT_TRAILER}",
        short_sha(main)
    )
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
/// the failure as a string.
fn git_in(work: &Path, arguments: &[&str]) -> Result<String, String> {
    let output = sources::controller_git()
        .current_dir(work)
        .args(arguments)
        .output()
        .map_err(|error| {
            format!(
                "run git {}: {error}",
                arguments.first().copied().unwrap_or("")
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "git {} in {} failed: {}",
            arguments.first().copied().unwrap_or(""),
            work.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// A git run whose exit status the caller branches on (the merge).
struct GitResult {
    success: bool,
    stderr: String,
}

/// Run a controller git command in `work`, capturing rather than raising
/// on a non-zero exit.
fn run_git(work: &Path, arguments: &[&str]) -> GitResult {
    match sources::controller_git()
        .current_dir(work)
        .args(arguments)
        .output()
    {
        Ok(output) => GitResult {
            success: output.status.success(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        },
        Err(error) => GitResult {
            success: false,
            stderr: format!(
                "run git {}: {error}",
                arguments.first().copied().unwrap_or("")
            ),
        },
    }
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
    /// and `git clone --no-checkout --shared <mirror> <dir>` with
    /// terminal prompts disabled.
    fn create(root: &Path, mirror: &Path) -> Result<Self, String> {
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
        let output = sources::controller_git()
            .args([
                "clone",
                "--no-checkout",
                "--shared",
                "--",
                mirror_path,
                dir_path,
            ])
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .map_err(|error| format!("run git clone: {error}"))?;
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
}
