//! Isolated disposable git worktree execution for repo-level multi-file evolutionary patches.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static WT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Validate that a candidate-supplied relative path stays strictly inside the worktree root.
pub(super) fn sanitize_rel_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim().trim_matches('`').trim_matches('"');
    if trimmed.is_empty() {
        return Err("empty file path".into());
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err(format!("absolute path rejected: {trimmed}"));
    }
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("path traversal rejected: {trimmed}"));
            }
        }
    }
    if clean.as_os_str().is_empty() || clean.starts_with(".git") {
        return Err(format!("protected path rejected: {trimmed}"));
    }
    Ok(clean)
}

/// Parse either multi-file `FILE: <relpath>` fenced blocks or a single candidate file for `default_target`.
pub(super) fn parse_candidate_files(
    raw: &str,
    default_target: Option<&str>,
) -> Result<Vec<(PathBuf, String)>, String> {
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    let mut pending_path: Option<PathBuf> = None;
    let mut inside = false;
    let mut buf = String::new();
    for line in raw.lines() {
        let t = line.trim();
        if !inside {
            if let Some(p) = t
                .strip_prefix("FILE:")
                .or_else(|| t.strip_prefix("// FILE:"))
                .or_else(|| t.strip_prefix("# FILE:"))
            {
                pending_path = Some(sanitize_rel_path(p)?);
                continue;
            }
            if t.starts_with("```") {
                inside = true;
                buf.clear();
            }
        } else if t.starts_with("```") {
            inside = false;
            if let Some(path) = pending_path.take() {
                out.push((path, std::mem::take(&mut buf)));
            }
        } else {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    if !out.is_empty() {
        return Ok(out);
    }
    let target =
        default_target.ok_or("workspace mode requires --target or `FILE: <path>` blocks")?;
    let path = sanitize_rel_path(target)?;
    let code = spawn_core::evolve::extract_fenced_code(raw);
    Ok(vec![(path, code)])
}

/// RAII handle for a detached disposable git worktree removed cleanly without `rm -rf`.
pub(super) struct DisposableWorktree {
    repo: PathBuf,
    path: PathBuf,
}

impl DisposableWorktree {
    /// Create a detached worktree of `repo` at `HEAD` inside `root` and apply `files`.
    pub(super) fn create(
        repo: &Path,
        root: &Path,
        files: &[(PathBuf, String)],
    ) -> Result<Self, String> {
        fs::create_dir_all(root).map_err(|e| format!("mkdir {}: {e}", root.display()))?;
        let seq = WT_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = root.join(format!(
            "spawn-evolve-wt-{}-{}-{seq}",
            std::process::id(),
            spawn_core::server_error::now_ms()
        ));
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "add", "--detach"])
            .arg(&path)
            .arg("HEAD")
            .output()
            .map_err(|e| format!("git worktree add: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git worktree add failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let guard = Self {
            repo: repo.to_path_buf(),
            path,
        };
        for (rel, content) in files {
            let dst = guard.path.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            fs::write(&dst, content).map_err(|e| format!("write {}: {e}", dst.display()))?;
        }
        Ok(guard)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DisposableWorktree {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output();
        let _ = fs::remove_dir_all(&self.path);
    }
}
