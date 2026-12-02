//! Build-time injection of the spawn build SHA into `spawn-core`.
//!
//! The serving binaries attribute every captured server error to the build
//! that produced them ([`spawn_core::server_error::build_sha`]). The SHA is
//! resolved with this precedence:
//!
//! 1. `SPAWN_BUILD_SHA` in the build environment (the deploy and sandbox
//!    scripts pass the exact release commit through);
//! 2. `git rev-parse --short=12 HEAD` when the crate is built inside a Git
//!    checkout (ordinary developer and CI builds);
//! 3. an empty string, in which case records simply carry no build SHA.
//!
//! The value is emitted as `cargo:rustc-env=SPAWN_BUILD_SHA=…`, which the
//! crate reads through `option_env!`. A runtime `SPAWN_BUILD_SHA`
//! environment variable still overrides the compiled value at capture time.
//!
//! This script uses only `std` so it adds no build-dependency surface and
//! stays inside the dependency guard's rules.

// Build scripts compile and run before spawn-core itself exists, so they
// cannot route the build-time `SPAWN_BUILD_SHA` read through the runtime
// config boundary in spawn-cli/spawn-node-gateway. Reading the one build
// stamp variable here is the explicit R2 P1#7 contract; runtime code still
// reads environment only at its config boundary (see
// `server_error::build_sha` and its targeted allow).
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// Environment variable carrying the build SHA, shared with the deploy
/// scripts and with [`spawn_core::server_error::build_sha`].
const BUILD_SHA_ENV: &str = "SPAWN_BUILD_SHA";

fn main() {
    println!("cargo:rerun-if-env-changed={BUILD_SHA_ENV}");
    println!("cargo:rerun-if-changed=build.rs");

    let sha = env_trimmed(BUILD_SHA_ENV)
        .or_else(git_short_sha)
        .unwrap_or_default();
    println!("cargo:rustc-env={BUILD_SHA_ENV}={sha}");

    // Rebuild when the checked-out HEAD moves (commit/checkout/pull). The
    // git-dir HEAD ref file is the authoritative thing that changes.
    if let Some(head_path) = git_head_ref_path() {
        println!("cargo:rerun-if-changed={}", head_path.display());
        // P2 (R3): in an ordinary branch checkout HEAD is a symbolic ref
        // (`ref: refs/heads/<branch>`). A commit on the current branch
        // updates the branch's ref file (in the common git dir for linked
        // worktrees), NOT the HEAD file itself, so watching only HEAD would
        // leave SPAWN_BUILD_SHA stale across ordinary branch commits. Watch
        // the resolved ref file as well. Detached HEAD (raw SHA) has no
        // symbolic ref and needs no extra watch.
        if let Some(ref_name) = head_symbolic_ref(&head_path)
            && let Some(ref_path) = git_ref_path(&ref_name)
        {
            println!("cargo:rerun-if-changed={}", ref_path.display());
        }
    }
}

/// Read the symbolic ref name from a Git `HEAD` file (`ref: refs/...`).
/// A detached HEAD containing a raw SHA returns `None`.
fn head_symbolic_ref(head_path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(head_path).ok()?;
    let rest = content.trim().strip_prefix("ref:")?.trim();
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// Read and trim an environment variable, treating a blank value as absent.
fn env_trimmed(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The repository root containing `crates/spawn-core` (this crate's manifest
/// lives at `<root>/crates/spawn-core/Cargo.toml`).
fn repo_root() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    Some(manifest_dir.parent()?.parent()?.to_path_buf())
}

/// Ask Git for the short (12-character) HEAD SHA of the enclosing checkout.
fn git_short_sha() -> Option<String> {
    let root = repo_root()?;
    let output = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(&root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!sha.is_empty()).then_some(sha)
}

/// Resolve the path of the Git `HEAD` ref file so Cargo can watch it. In a
/// linked worktree `git rev-parse --git-path HEAD` may print an absolute
/// path into the common worktree metadata; a relative path is resolved
/// against the repository root.
fn git_head_ref_path() -> Option<PathBuf> {
    let root = repo_root()?;
    let output = Command::new("git")
        .args(["rev-parse", "--git-path", "HEAD"])
        .current_dir(&root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let printed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if printed.is_empty() {
        return None;
    }
    let path = PathBuf::from(printed);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(root.join(path))
    }
}

/// Resolve the on-disk path of a ref name (for example
/// `refs/heads/main`) via Git. Going through `rev-parse --git-path` keeps
/// linked worktrees and non-default git directories correct: branch refs
/// live in the common git dir while HEAD lives in the worktree gitdir.
fn git_ref_path(ref_name: &str) -> Option<PathBuf> {
    let root = repo_root()?;
    let output = Command::new("git")
        .args(["rev-parse", "--git-path", ref_name])
        .current_dir(&root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let printed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if printed.is_empty() {
        return None;
    }
    let path = PathBuf::from(printed);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(root.join(path))
    }
}
