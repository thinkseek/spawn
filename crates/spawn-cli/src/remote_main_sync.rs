//! Fold a moved `main` into a remote revision's base in an RAII ephemeral clone
//! and pin the resulting base under `refs/spawn-remote-base/<base_sha>`.

use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;

use crate::{push, sources};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MainSync {
    UpToDate,
    MergedClean { main: String, files: Vec<String> },
    Conflicted { main: String, files: Vec<String> },
}

pub(crate) const REMOTE_BASE_REF_PREFIX: &str = "refs/spawn-remote-base/";
pub(crate) const CONFLICT_TRAILER: &str = "Spawn-Remote-Merge: conflicted";
pub(crate) const UNMERGED_PATHS_TRAILER: &str = "Spawn-Remote-Unmerged-Paths:";
pub(crate) const GIT_COMMAND_TIMEOUT: Duration = Duration::from_mins(1);
pub(crate) const SYNC_BLOCK_MAX_BYTES: usize = 1_400;
pub(crate) const MIN_CONFLICT_MARKER_RUN: usize = 3;

const GIT_PIPE_DRAIN: Duration = Duration::from_millis(250);
const MERGE_NAME: &str = "spawn";
const MERGE_EMAIL: &str = "spawn@local";
const SYNC_FILES_LISTED: usize = 20;

static MERGE_WORK_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn remote_base_ref_for(base: &str) -> String {
    format!("{REMOTE_BASE_REF_PREFIX}{base}")
}

pub(crate) fn short_sha(commit: &str) -> String {
    commit.get(..12).unwrap_or(commit).to_string()
}

pub(crate) fn sync_kind(sync: &MainSync) -> &'static str {
    match sync {
        MainSync::UpToDate => "up_to_date",
        MainSync::MergedClean { .. } => "merged_clean",
        MainSync::Conflicted { .. } => "conflicted",
    }
}

pub(crate) fn prompt_block_budgeted(sync: Option<&MainSync>, budget: usize) -> String {
    let (short, count, files, conflicted) = match sync {
        Some(MainSync::MergedClean { main, files }) => (short_sha(main), files.len(), files, false),
        Some(MainSync::Conflicted { main, files }) => (short_sha(main), files.len(), files, true),
        None | Some(MainSync::UpToDate) => return String::new(),
    };
    if budget == 0 {
        return String::new();
    }
    let core = render_sync_block(conflicted, &short, count, "");
    let list = budgeted_file_suffix(files, budget.saturating_sub(core.len()));
    cut_to_bytes(&render_sync_block(conflicted, &short, count, &list), budget)
}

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

fn budgeted_file_suffix(files: &[String], budget: usize) -> String {
    if files.is_empty() || budget == 0 {
        return String::new();
    }
    let mut list = files
        .iter()
        .take(SYNC_FILES_LISTED)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > SYNC_FILES_LISTED {
        let _ = write!(list, ", and {} more", files.len() - SYNC_FILES_LISTED);
    }
    let canonical = format!(": {list}");
    if canonical.len() <= budget {
        return canonical;
    }
    let (mut names, mut best) = (String::new(), String::new());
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
        collapsed
    } else {
        String::new()
    }
}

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

fn mirror_git(mirror: &str, args: &[&str]) -> Result<String, String> {
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend(["--git-dir", mirror]);
    full.extend_from_slice(args);
    sources::git(&full).map_err(|e| e.to_string())
}

pub(crate) fn diff_name_only(mirror: &str, from: &str, to: &str) -> Result<Vec<String>, String> {
    Ok(name_lines(&mirror_git(
        mirror,
        &["diff", "--name-only", from, to],
    )?))
}

pub(crate) fn unresolved_conflict_return(
    mirror: &str,
    base: &str,
    head: &str,
) -> Result<bool, String> {
    Ok(base == head
        && mirror_git(mirror, &["log", "-1", "--format=%B", base])?.contains(CONFLICT_TRAILER))
}

pub(crate) fn first_parent(mirror: &str, commit: &str) -> Result<String, String> {
    mirror_git(mirror, &["rev-parse", &format!("{commit}^1")])
}

fn with_original_report(note: String, original: &str) -> String {
    if original.trim().is_empty() {
        note
    } else {
        format!("{note}\n\n--- the remote agent's original report ---\n{original}")
    }
}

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
    with_original_report(note, original)
}

fn conflict_marker_prefix(line: &[u8], ch: u8) -> bool {
    let run = line.iter().take_while(|&&b| b == ch).count();
    run >= MIN_CONFLICT_MARKER_RUN && (run == line.len() || line[run].is_ascii_whitespace())
}

pub(crate) fn contains_conflict_markers(bytes: &[u8]) -> bool {
    let (mut opening, mut closing) = (false, false);
    for raw_line in bytes.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        opening |= conflict_marker_prefix(line, b'<');
        closing |= conflict_marker_prefix(line, b'>');
        if opening && closing {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReturnedConflictResidue {
    ResidualMarkers { files: Vec<String> },
}

pub(crate) fn returned_conflict_residue(
    mirror: &str,
    base: &str,
    head: &str,
) -> Result<Option<ReturnedConflictResidue>, String> {
    let message = mirror_git(mirror, &["log", "-1", "--format=%B", base])?;
    if !message.contains(CONFLICT_TRAILER) {
        return Ok(None);
    }
    let mut marked = Vec::new();
    for raw in &conflict_unmerged_path_bytes(&message) {
        let Ok(path) = std::str::from_utf8(raw) else {
            continue;
        };
        match mirror_git(mirror, &["show", &format!("{head}:{path}")]) {
            Ok(text) if contains_conflict_markers(text.as_bytes()) => {
                marked.push(display_git_path(raw));
            }
            Ok(_) => {}
            Err(e) if e.contains("does not exist") => {}
            Err(e) => return Err(e),
        }
    }
    Ok((!marked.is_empty()).then_some(ReturnedConflictResidue::ResidualMarkers { files: marked }))
}

pub(crate) fn residual_conflict_report(
    agent: &str,
    original: &str,
    conflict_base: &str,
    safe_head: &str,
    files: &[String],
) -> String {
    let note = format!(
        "[spawn] The remote agent's resolution of the conflicted main sync base {base_short} \
         still carries unresolved conflict markers in {file_list} (the marker scan accepts \
         any configured marker size, including a custom conflict-marker-size below 7). The \
         returned head was not pushed to the agent branch `refs/heads/spawn/{agent}`; that \
         branch stays at the revision tip {tip_short} (the conflict merge's first parent). \
         The task is sent back with these files to resolve: remove every marker region, keep \
         both sides' intent, run the build and tests, and commit the resolution as a new \
         commit.",
        file_list = files.join(", "),
        base_short = short_sha(conflict_base),
        tip_short = short_sha(safe_head),
    );
    with_original_report(note, original)
}

pub(crate) fn prepare_revision_base(
    root: &Path,
    mirror: &Path,
    source: &str,
    agent: &str,
    tip: &str,
    main: &str,
) -> Result<(String, MainSync), String> {
    let mirror_path = mirror.to_string_lossy().to_string();
    if crate::agent_jobs::is_ancestor(&mirror_path, main, tip)? {
        pin_immutable_base_ref(&mirror_path, source, tip)?;
        return Ok((tip.to_string(), MainSync::UpToDate));
    }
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
    merge_diverged(root, mirror, source, agent, tip, main)
}

fn pin_immutable_base_ref(mirror_path: &str, source: &str, base: &str) -> Result<(), String> {
    let base_ref = remote_base_ref_for(base);
    mirror_git(mirror_path, &["update-ref", &base_ref, base])
        .map_err(|e| format!("pin the immutable base ref {base_ref} in the mirror: {e}"))?;
    push_base_ref(mirror_path, source, base, &base_ref)
}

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
    .map_err(|e| format!("push the immutable base ref {base_ref} ({base}) to {source}: {e}"))?;
    Ok(())
}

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
    .map_err(|e| format!("fetch the revision merge {merge_commit} into the mirror: {e}"))?;
    for (ancestor, label) in [(tip, "the revision tip"), (main, "main")] {
        if !crate::agent_jobs::is_ancestor(&mirror_path, ancestor, &merge_commit)? {
            return Err(format!(
                "the published merge {merge_commit} does not descend from {label} {ancestor}"
            ));
        }
    }
    push_base_ref(&mirror_path, source, &merge_commit, &base_ref)?;
    Ok((merge_commit, sync))
}

fn conflicted_message(main: &str, files: &[Vec<u8>]) -> String {
    let values: Vec<_> = files
        .iter()
        .map(|bytes| match std::str::from_utf8(bytes) {
            Ok(utf8) => serde_json::Value::String(utf8.to_string()),
            Err(_) => serde_json::json!({
                "b64": base64::engine::general_purpose::STANDARD.encode(bytes)
            }),
        })
        .collect();
    let paths = serde_json::to_string(&values).unwrap_or_else(|_| "[]".into());
    format!(
        "spawn: merge main ({}) with conflicts to resolve\n\n{CONFLICT_TRAILER}\n\
         {UNMERGED_PATHS_TRAILER} {paths}",
        short_sha(main)
    )
}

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
        let msg = format!(
            "spawn: merge main ({}) into remote revision base",
            short_sha(main)
        );
        commit_merge(work_dir, &msg)?;
        return Ok((
            git_in(work_dir, &["rev-parse", "HEAD"])?,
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
            "spawn: merge main ({}) into {agent}'s revision tip failed without unmerged paths: {}",
            short_sha(main),
            merged.stderr
        ));
    }
    let files = raw_files.iter().map(|b| display_git_path(b)).collect();
    git_in(work_dir, &["add", "-A"])?;
    commit_merge(work_dir, &conflicted_message(main, &raw_files))?;
    Ok((
        git_in(work_dir, &["rev-parse", "HEAD"])?,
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

fn git_result_error(work: &Path, arguments: &[&str], result: &GitResult) -> String {
    format!(
        "git {} in {} failed: {}",
        arguments.first().copied().unwrap_or(""),
        work.display(),
        result.stderr.trim()
    )
}

struct GitResult {
    success: bool,
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

fn run_command_within(command: Command, timeout: Duration) -> Result<Output, String> {
    push::output_within(command, timeout, GIT_PIPE_DRAIN, true).map_err(|u| match u {
        push::Unfinished::TimedOut(why) | push::Unfinished::NotRun(why) => why,
    })
}

fn run_git(work: &Path, arguments: &[&str]) -> Result<GitResult, String> {
    let mut command = sources::controller_git();
    command.current_dir(work).args(arguments);
    let verb = arguments.first().copied().unwrap_or("");
    let output = run_command_within(command, GIT_COMMAND_TIMEOUT)
        .map_err(|e| format!("run git {verb}: {e}"))?;
    Ok(GitResult {
        success: output.status.success(),
        exit_code: output.status.code(),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    })
}

fn unmerged_index_paths(stdout: &[u8]) -> Vec<Vec<u8>> {
    let mut paths: Vec<Vec<u8>> = stdout
        .split(|&b| b == b'\0')
        .filter_map(|record| {
            let tab = record.iter().position(|&b| b == b'\t')?;
            let path = &record[tab + 1..];
            let stage = record[..tab].rsplit(|&b| b == b' ').next();
            (!path.is_empty() && matches!(stage, Some(b"1" | b"2" | b"3"))).then(|| path.to_vec())
        })
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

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

fn name_lines(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

struct EphemeralMerge {
    dir: PathBuf,
}

impl EphemeralMerge {
    fn create(root: &Path, mirror: &Path) -> Result<Self, String> {
        Self::create_within(root, mirror, GIT_COMMAND_TIMEOUT)
    }

    fn create_within(root: &Path, mirror: &Path, timeout: Duration) -> Result<Self, String> {
        let parent = root.join(".remote-agent").join("merge-work");
        fs::create_dir_all(&parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        let seq = MERGE_WORK_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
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
        let output = run_command_within(command, timeout).map_err(|e| {
            let _ = fs::remove_dir_all(&dir);
            format!("run git clone: {e}")
        })?;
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
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn conflict_unmerged_paths(message: &str) -> Vec<String> {
        conflict_unmerged_path_bytes(message)
            .into_iter()
            .map(|b| display_git_path(&b))
            .collect()
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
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

    fn tgit(dir: &Path, args: &[&str]) -> String {
        let mut full = vec!["-C", dir.to_str().expect("utf-8 dir")];
        full.extend_from_slice(args);
        sources::test_git(&full)
            .unwrap_or_else(|e| panic!("git {args:?} in {}: {e}", dir.display()))
    }

    fn tgit_ok(dir: &Path, args: &[&str]) -> bool {
        let mut full = vec!["-C", dir.to_str().expect("utf-8 dir")];
        full.extend_from_slice(args);
        sources::test_git(&full).is_ok()
    }

    fn tcommit(dir: &Path, extra: &[&str], msg: &str) -> String {
        let mut args = vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--no-gpg-sign",
        ];
        args.extend_from_slice(extra);
        args.extend(["-qm", msg]);
        tgit(dir, &args);
        tgit(dir, &["rev-parse", "HEAD"])
    }

    fn commit_file(dir: &Path, name: &str, content: &str, msg: &str) -> String {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent dir");
        }
        fs::write(&path, content).expect("write file");
        tgit(dir, &["add", "--", name]);
        tcommit(dir, &[], msg)
    }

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

    fn setup_same_file_conflict(
        seed: &Path,
        mirror: &Path,
        agent: &str,
        path: &str,
        gitattributes: Option<&str>,
    ) -> (String, String) {
        tgit(seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        if let Some(attrs) = gitattributes {
            fs::write(seed.join(".gitattributes"), attrs).expect("write gitattributes");
            tgit(seed, &["add", "--", ".gitattributes"]);
        }
        let common = commit_file(seed, path, "base line\n", "common same");
        let tip = commit_file(seed, path, "agent side\n", "agent changes same");
        tgit(seed, &["checkout", "main"]);
        tgit(seed, &["checkout", &common, "--", path]);
        tcommit(seed, &[], "main adds same");
        let new_main = commit_file(seed, path, "main side\n", "main changes same");
        fetch_divergence(mirror, seed, agent);
        (tip, new_main)
    }

    fn merge_work_leftovers(scratch: &Scratch) -> usize {
        fs::read_dir(scratch.path().join(".remote-agent").join("merge-work"))
            .map_or(0, |entries| entries.filter_map(Result::ok).count())
    }

    #[test]
    fn prompt_block_budget_and_truncation_contract() {
        assert_eq!(prompt_block_budgeted(None, SYNC_BLOCK_MAX_BYTES), "");
        assert_eq!(
            prompt_block_budgeted(Some(&MainSync::UpToDate), SYNC_BLOCK_MAX_BYTES),
            ""
        );
        assert_eq!(cut_to_bytes(&"é".repeat(10_000), 100), "é".repeat(50));
        assert_eq!(cut_to_bytes("abc", 10), "abc");

        let clean = MainSync::MergedClean {
            main: "0123456789abcdef0123456789abcdef01234567".into(),
            files: (0..100).map(|i| format!("src/module_{i}.rs")).collect(),
        };
        let block = prompt_block_budgeted(Some(&clean), SYNC_BLOCK_MAX_BYTES);
        assert!(block.contains("main (0123456789ab)") && block.contains("and 80 more"));
        assert!(block.len() <= SYNC_BLOCK_MAX_BYTES);

        let conflicted = MainSync::Conflicted {
            main: "abcdef0123456789abcdef0123456789abcdef01".into(),
            files: vec!["a.rs".into()],
        };
        let block = prompt_block_budgeted(Some(&conflicted), SYNC_BLOCK_MAX_BYTES);
        assert!(block.contains("conflict markers") && block.contains("a.rs"));
        assert!(!block.contains(CONFLICT_TRAILER) && block.len() <= SYNC_BLOCK_MAX_BYTES);

        let huge = MainSync::Conflicted {
            main: "abcdef0123456789abcdef0123456789abcdef01".into(),
            files: (0..5_000).map(|i| format!("src/module_{i}.rs")).collect(),
        };
        let full = prompt_block_budgeted(Some(&huge), SYNC_BLOCK_MAX_BYTES);
        assert!(full.len() <= SYNC_BLOCK_MAX_BYTES && full.contains("and 4980 more"));
        for budget in [0usize, 1, 40, 120, 300, 460, 617, 1_400] {
            let b = prompt_block_budgeted(Some(&huge), budget);
            assert!(b.len() <= budget && b.is_char_boundary(b.len()));
            if budget >= 424 {
                assert!(b.contains("Resolve every marked region keeping both sides' intent"));
                assert!(b.contains("5000 file(s)"));
            }
        }
        let tight = prompt_block_budgeted(Some(&huge), 460);
        assert!(
            tight.contains("… (+") || tight.contains(": 5000 files"),
            "{tight}"
        );

        let clean_huge = MainSync::MergedClean {
            main: "0123456789abcdef0123456789abcdef01234567".into(),
            files: (0..10_000).map(|i| format!("f{i}.rs")).collect(),
        };
        let block = prompt_block_budgeted(Some(&clean_huge), 320);
        assert!(
            block.len() <= 320
                && block.contains("merged cleanly")
                && block.contains("10000 file(s)")
        );
    }

    #[test]
    fn unmerged_paths_encoding_markers_and_reports_contract() {
        let mut raw = Vec::new();
        for rec in [
            b"100644 1111111111111111111111111111111111111111 1\tboth.txt\0".as_slice(),
            b"100644 2222222222222222222222222222222222222222 2\tboth.txt\0",
            b"100644 3333333333333333333333333333333333333333 3\tdir/line\nbreak.txt\0",
            b"100644 4444444444444444444444444444444444444444 2\tbad-\x80.txt\0",
            b"100644 5555555555555555555555555555555555555555 3\tbad-\x81.txt\0",
            b"100644 6666666666666666666666666666666666666666 0\tstaged-clean.txt\0",
        ] {
            raw.extend_from_slice(rec);
        }
        assert_eq!(
            unmerged_index_paths(&raw),
            vec![
                b"bad-\x80.txt".to_vec(),
                b"bad-\x81.txt".to_vec(),
                b"both.txt".to_vec(),
                b"dir/line\nbreak.txt".to_vec(),
            ]
        );

        let files = vec![
            b"same.txt".to_vec(),
            b"dir/delete me.txt".to_vec(),
            b"dir/line\n\"quoted\".txt".to_vec(),
            b"bad-\x80.txt".to_vec(),
            b"bad-\x81.txt".to_vec(),
        ];
        let message = conflicted_message("0123456789abcdef", &files);
        assert!(message.contains(CONFLICT_TRAILER) && message.contains(UNMERGED_PATHS_TRAILER));
        assert_eq!(conflict_unmerged_path_bytes(&message), files);
        assert_eq!(
            conflict_unmerged_paths(&message),
            vec![
                "same.txt",
                "dir/delete me.txt",
                "dir/line\n\"quoted\".txt",
                "\"bad-\\x80.txt\"",
                "\"bad-\\x81.txt\""
            ]
        );
        assert!(conflict_unmerged_path_bytes("older conflict message").is_empty());

        let variants = [
            b"bad-\x80.txt".as_slice(),
            b"bad-\\x80.txt".as_slice(),
            b"\"bad-\\x80.txt\"".as_slice(),
            b"bad-\x81.txt".as_slice(),
        ];
        let mut unique: Vec<_> = variants.iter().map(|r| display_git_path(r)).collect();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), variants.len());
        assert_eq!(display_git_path(b"same.txt"), "same.txt");

        for (bytes, want) in [
            (
                b"<<<<<<< ours\nline one\n=======\nline two\n>>>>>>> theirs\n".as_slice(),
                true,
            ),
            (b"<<<\nagent side\n===\nmain side\n>>>\n".as_slice(), true),
            (b"<<<<\r\nx\r\n>>>>\r\n".as_slice(), true),
            (b"Title\n=====\n\nSome text\n".as_slice(), false),
            (b"a <<< b and >>> c\n".as_slice(), false),
            (b"<<<<<<<\nonly one side\n".as_slice(), false),
            (b"<\n=\n>\n".as_slice(), false),
        ] {
            assert_eq!(contains_conflict_markers(bytes), want);
        }

        let note = residual_conflict_report(
            "agent-z",
            "my report",
            "0123456789abcdef0123456789abcdef0123456789",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &["same.txt".into(), "dir/other.rs".into()],
        );
        for needle in [
            "same.txt",
            "dir/other.rs",
            "conflict markers",
            "refs/heads/spawn/agent-z",
            "0123456789ab",
            "aaaaaaaaaaaa",
            "my report",
        ] {
            assert!(note.contains(needle), "missing {needle}: {note}");
        }
        let bare = residual_conflict_report(
            "agent-z",
            "",
            "0123456789abcdef0123456789abcdef0123456789",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &["same.txt".into()],
        );
        assert!(!bare.contains("original report"));
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_process_group_and_pipe_drain_contract() {
        let mut quick = Command::new("sh");
        quick.args(["-c", "printf stdout-text; printf stderr-text >&2"]);
        let output = run_command_within(quick, Duration::from_secs(2)).expect("ok");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "stdout-text");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "stderr-text");

        let mut slow = Command::new("sleep");
        slow.arg("30");
        let started = Instant::now();
        assert!(
            run_command_within(slow, Duration::from_millis(30))
                .unwrap_err()
                .contains("timed out")
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        let scratch = Scratch::new("pgroup-kill");
        let marker = scratch.path().join("descendant-ran");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            &format!("(sleep 0.15 && : > \"{}\") & wait", marker.display()),
        ]);
        assert!(
            run_command_within(cmd, Duration::from_millis(30))
                .unwrap_err()
                .contains("timed out")
        );
        std::thread::sleep(Duration::from_millis(250));
        assert!(!marker.exists(), "descendant survived timeout");

        let mut detached = Command::new("sh");
        detached.args([
            "-c",
            "(setsid sleep 1 </dev/null 2>/dev/null) & sleep 0.05; printf partial",
        ]);
        assert!(
            run_command_within(detached, Duration::from_secs(2))
                .unwrap_err()
                .contains("incomplete")
        );
    }

    #[test]
    fn prepare_revision_base_cases_a_b_c_clean_and_clone_timeout() {
        let scratch = Scratch::new("cases-abc");
        let (seed, mirror, main) = seed_and_mirror(&scratch);
        let source = seed.to_string_lossy().to_string();

        assert!(
            EphemeralMerge::create_within(scratch.path(), &mirror, Duration::ZERO)
                .err()
                .expect("timeout")
                .contains("timed out")
        );
        assert_eq!(merge_work_leftovers(&scratch), 0);

        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, "agent-a", &main, &main)
                .expect("case A");
        assert_eq!((base.as_str(), sync), (main.as_str(), MainSync::UpToDate));
        let base_ref = remote_base_ref_for(&main);
        assert_eq!(tgit(&mirror, &["rev-parse", &base_ref]), main);
        assert_eq!(tgit(&seed, &["rev-parse", &base_ref]), main);

        let new_main = commit_file(&seed, "main.txt", "main line 1\n", "main second");
        tgit(
            &mirror,
            &[
                "fetch",
                "--quiet",
                "--",
                &source,
                "+refs/heads/main:refs/heads/main",
            ],
        );
        let (base, sync) = prepare_revision_base(
            scratch.path(),
            &mirror,
            &source,
            "agent-b",
            &main,
            &new_main,
        )
        .expect("case B");
        assert_eq!(base, new_main);
        assert!(
            matches!(sync, MainSync::MergedClean { ref main, ref files } if main == &new_main && files.contains(&"main.txt".to_string()))
        );
        assert_eq!(
            tgit(&seed, &["rev-parse", &remote_base_ref_for(&new_main)]),
            new_main
        );

        let agent = "agent-c";
        tgit(&seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        let tip = commit_file(&seed, "work.txt", "agent work\n", "agent revision work");
        tgit(&seed, &["checkout", "main"]);
        let div_main = commit_file(&seed, "main2.txt", "more main\n", "main moved on");
        fetch_divergence(&mirror, &seed, agent);
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &div_main)
                .expect("case C clean");
        assert!(
            matches!(sync, MainSync::MergedClean { ref main, ref files } if main == &div_main && (files.contains(&"main2.txt".to_string()) || files.contains(&"work.txt".to_string())))
        );
        let base_ref = remote_base_ref_for(&base);
        assert_eq!(tgit(&mirror, &["rev-parse", &base_ref]), base);
        assert_eq!(tgit(&seed, &["rev-parse", &base_ref]), base);
        let mp = mirror.to_string_lossy();
        assert!(crate::agent_jobs::is_ancestor(&mp, &tip, &base).unwrap());
        assert!(crate::agent_jobs::is_ancestor(&mp, &div_main, &base).unwrap());
        assert_eq!(
            tgit(&seed, &["rev-parse", &format!("refs/heads/spawn/{agent}")]),
            tip
        );
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }

    #[test]
    fn case_c_conflicted_delete_modify_rename_and_runner_errors() {
        let scratch = Scratch::new("case-c-conflict");
        let (seed, mirror, _) = seed_and_mirror(&scratch);
        let agent = "agent-x";
        let (tip, new_main) = setup_same_file_conflict(&seed, &mirror, agent, "same.txt", None);
        let (source, mp) = (
            seed.to_string_lossy().to_string(),
            mirror.to_string_lossy().to_string(),
        );
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &new_main)
                .expect("case C conflict");
        assert!(
            matches!(sync, MainSync::Conflicted { ref main, ref files } if main == &new_main && files == &vec!["same.txt".to_string()])
        );
        assert!(tgit(&mirror, &["log", "-1", "--format=%B", &base]).contains(CONFLICT_TRAILER));
        assert!(tgit(&mirror, &["show", &format!("{base}:same.txt")]).contains("<<<<<<<"));
        assert!(unresolved_conflict_return(&mp, &base, &base).unwrap());
        assert!(!unresolved_conflict_return(&mp, &base, &tip).unwrap());
        let safe = first_parent(&mp, &base).unwrap();
        assert_eq!(safe, tip);
        let note = guarded_return_report(agent, "my report", &base, &safe);
        assert!(note.contains("my report") && note.contains("recorded against the revision tip"));
        assert_eq!(
            tgit(&seed, &["rev-parse", &format!("refs/heads/spawn/{agent}")]),
            tip
        );
        assert_eq!(
            tgit(&seed, &["rev-parse", &remote_base_ref_for(&base)]),
            base
        );
        assert!(!tgit_ok(
            &seed,
            &["rev-parse", "--verify", "--quiet", "refs/heads/nope"]
        ));
        assert_eq!(merge_work_leftovers(&scratch), 0);

        let work = EphemeralMerge::create(scratch.path(), &mirror).unwrap();
        git_in(work.path(), &["checkout", "--detach", &tip]).unwrap();
        let rc = run_git(work.path(), &["merge", "--no-ff", "--no-commit", &new_main]).unwrap();
        assert!(!rc.success && rc.exit_code == Some(1));
        let fail = |code, msg: &str| {
            Ok(GitResult {
                success: false,
                exit_code: code,
                stdout: Vec::new(),
                stderr: msg.into(),
            })
        };
        for (res, needle) in [
            (
                Err("run git merge: incomplete command output: pipe timeout".into()),
                "incomplete",
            ),
            (fail(None, "killed by signal"), "killed by signal"),
            (
                fail(Some(128), "fatal merge failure"),
                "fatal merge failure",
            ),
        ] {
            let err = finish_diverged_merge(work.path(), agent, &tip, &new_main, res).unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
        assert_eq!(git_in(work.path(), &["rev-parse", "HEAD"]).unwrap(), tip);
        let idx = run_git(work.path(), &["ls-files", "-u", "-z"])
            .unwrap()
            .stdout;
        assert_eq!(unmerged_index_paths(&idx), vec![b"same.txt".to_vec()]);
    }

    #[test]
    fn case_c_delete_modify_and_clean_uu_rename_contract() {
        let dm = Scratch::new("case-c-dm");
        let (seed, mirror, _) = seed_and_mirror(&dm);
        commit_file(&seed, "deleted-by-main.txt", "common base\n", "common file");
        tgit(&seed, &["checkout", "-b", "spawn/agent-dm"]);
        let tip = commit_file(
            &seed,
            "deleted-by-main.txt",
            "agent modified\n",
            "agent mod",
        );
        tgit(&seed, &["checkout", "main"]);
        tgit(&seed, &["rm", "-q", "--", "deleted-by-main.txt"]);
        let main = tcommit(&seed, &[], "main deletes");
        fetch_divergence(&mirror, &seed, "agent-dm");
        let (base, sync) = prepare_revision_base(
            dm.path(),
            &mirror,
            &seed.to_string_lossy(),
            "agent-dm",
            &tip,
            &main,
        )
        .expect("delete/modify");
        assert!(
            matches!(sync, MainSync::Conflicted { ref files, .. } if files == &vec!["deleted-by-main.txt".to_string()])
        );
        let msg = tgit(&mirror, &["log", "-1", "--format=%B", &base]);
        assert_eq!(conflict_unmerged_paths(&msg), vec!["deleted-by-main.txt"]);
        assert!(unresolved_conflict_return(&mirror.to_string_lossy(), &base, &base).unwrap());

        let uu = Scratch::new("clean-rename-uu");
        let (seed, mirror, _) = seed_and_mirror(&uu);
        commit_file(&seed, "UU phantom.txt", "rename source\n", "add uu");
        commit_file(&seed, "same.txt", "base line\n", "add same");
        tgit(&seed, &["checkout", "-b", "spawn/agent-uu"]);
        let tip = commit_file(&seed, "same.txt", "agent side\n", "agent edits");
        tgit(&seed, &["checkout", "main"]);
        tgit(&seed, &["mv", "UU phantom.txt", "renamed.txt"]);
        let main = commit_file(&seed, "same.txt", "main side\n", "main edits and renames");
        fetch_divergence(&mirror, &seed, "agent-uu");
        let (base, sync) = prepare_revision_base(
            uu.path(),
            &mirror,
            &seed.to_string_lossy(),
            "agent-uu",
            &tip,
            &main,
        )
        .expect("uu conflict");
        assert!(
            matches!(sync, MainSync::Conflicted { ref files, .. } if files == &vec!["same.txt".to_string()])
        );
        let msg = tgit(&mirror, &["log", "-1", "--format=%B", &base]);
        assert_eq!(
            conflict_unmerged_path_bytes(&msg),
            vec![b"same.txt".to_vec()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_conflicting_paths_remain_distinct_through_trailer() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let scratch = Scratch::new("non-utf8-conflict");
        let (seed, mirror, _) = seed_and_mirror(&scratch);
        let (agent, path_a, path_b) = ("agent-raw", b"bad-\x80.txt", b"bad-\x81.txt");
        let (os_a, os_b) = (OsStr::from_bytes(path_a), OsStr::from_bytes(path_b));
        let write_and_commit = |a: &[u8], b: &[u8], msg: &str| {
            fs::write(seed.join(Path::new(os_a)), a).unwrap();
            fs::write(seed.join(Path::new(os_b)), b).unwrap();
            let mut cmd = sources::controller_git();
            cmd.current_dir(&seed)
                .args([OsStr::new("add"), OsStr::new("--"), os_a, os_b]);
            assert!(cmd.status().unwrap().success());
            tcommit(&seed, &[], msg)
        };
        write_and_commit(b"base a\n", b"base b\n", "common non-utf8");
        tgit(&seed, &["checkout", "-b", &format!("spawn/{agent}")]);
        let tip = write_and_commit(b"agent a\n", b"agent b\n", "agent non-utf8");
        tgit(&seed, &["checkout", "main"]);
        let new_main = write_and_commit(b"main a\n", b"main b\n", "main non-utf8");
        fetch_divergence(&mirror, &seed, agent);

        let (base, sync) = prepare_revision_base(
            scratch.path(),
            &mirror,
            &seed.to_string_lossy(),
            agent,
            &tip,
            &new_main,
        )
        .expect("non-utf8 conflict");
        assert!(
            matches!(sync, MainSync::Conflicted { ref files, .. } if files == &vec!["\"bad-\\x80.txt\"".to_string(), "\"bad-\\x81.txt\"".to_string()])
        );
        let message = tgit(&mirror, &["log", "-1", "--format=%B", &base]);
        assert_eq!(
            conflict_unmerged_path_bytes(&message),
            vec![path_a.to_vec(), path_b.to_vec()]
        );
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }

    #[test]
    fn short_marker_size_from_gitattributes_is_caught_by_the_resolution_guard() {
        let scratch = Scratch::new("short-marker-size");
        let (seed, mirror, _) = seed_and_mirror(&scratch);
        let (agent, path) = ("agent-short", "same.txt");
        let (tip, new_main) = setup_same_file_conflict(
            &seed,
            &mirror,
            agent,
            path,
            Some(&format!("{path} conflict-marker-size=3\n")),
        );
        let (source, mp) = (
            seed.to_string_lossy().to_string(),
            mirror.to_string_lossy().to_string(),
        );
        let (base, sync) =
            prepare_revision_base(scratch.path(), &mirror, &source, agent, &tip, &new_main)
                .expect("short-marker conflict");
        assert!(
            matches!(sync, MainSync::Conflicted { ref files, .. } if files == &vec![path.to_string()])
        );

        let blob = tgit(&mirror, &["show", &format!("{base}:{path}")]);
        assert!(blob.contains("<<<") && blob.contains(">>>") && !blob.contains("<<<<<<<"));
        let want_res = Some(ReturnedConflictResidue::ResidualMarkers {
            files: vec![path.into()],
        });
        assert_eq!(
            returned_conflict_residue(&mp, &base, &base).unwrap(),
            want_res
        );
        let safe = first_parent(&mp, &base).unwrap();
        assert_eq!(safe, tip);
        assert!(
            returned_conflict_residue(&mp, &base, &safe)
                .unwrap()
                .is_none()
        );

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
        let still_marked = tcommit(
            &seed,
            &["--allow-empty"],
            "empty resolution leaving markers",
        );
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
        assert_eq!(
            returned_conflict_residue(&mp, &base, "refs/heads/test-still-marked").unwrap(),
            want_res
        );

        tgit(&seed, &["checkout", "--detach", &still_marked]);
        let resolved = commit_file(
            &seed,
            path,
            "resolved keeping both intents\n",
            "resolves markers",
        );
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
            returned_conflict_residue(&mp, &base, "refs/heads/test-resolved")
                .unwrap()
                .is_none()
        );
        assert_eq!(merge_work_leftovers(&scratch), 0);
    }
}
