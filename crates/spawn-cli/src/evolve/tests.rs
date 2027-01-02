//! Deterministic offline tests for `spawn evolve` worktree patching.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use super::worktree::{DisposableWorktree, parse_candidate_files, sanitize_rel_path};

#[test]
fn sanitize_rel_path_blocks_traversal_absolute_and_git() {
    assert!(sanitize_rel_path("../etc/passwd").is_err());
    assert!(sanitize_rel_path("/etc/passwd").is_err());
    assert!(sanitize_rel_path(".git/config").is_err());
    assert_eq!(
        sanitize_rel_path("crates/spawn-core/src/grading.rs").unwrap(),
        PathBuf::from("crates/spawn-core/src/grading.rs")
    );
}

#[test]
fn parses_multi_file_and_single_target_candidate_blocks() {
    let multi = "Hypothesis: touch two files\n\
        FILE: src/a.rs\n```rust\nfn a() {}\n```\n\
        // FILE: src/b.rs\n```rust\nfn b() {}\n```\n";
    let files = parse_candidate_files(multi, None).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].0, PathBuf::from("src/a.rs"));
    assert_eq!(files[1].0, PathBuf::from("src/b.rs"));

    let single = "Hypothesis: edit target\n```rust\nfn x() -> i32 { 7 }\n```\n";
    let one = parse_candidate_files(single, Some("src/x.rs")).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].0, PathBuf::from("src/x.rs"));
    assert!(one[0].1.contains("fn x() -> i32 { 7 }"));
}

#[test]
fn disposable_worktree_applies_patch_and_cleans_up_on_drop() {
    let base = std::env::temp_dir().join(format!(
        "spawn-evolve-wt-test-{}-{}",
        std::process::id(),
        spawn_core::server_error::now_ms()
    ));
    let repo = base.join("repo");
    let wt_root = base.join("wts");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@spawn.local"]);
    git(&["config", "user.name", "spawn-test"]);
    fs::write(repo.join("a.txt"), "orig\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "init"]);

    let wt_path;
    {
        let wt = DisposableWorktree::create(
            &repo,
            &wt_root,
            &[(PathBuf::from("a.txt"), "mutated\n".into())],
        )
        .unwrap();
        wt_path = wt.path().to_path_buf();
        assert_eq!(
            fs::read_to_string(wt_path.join("a.txt")).unwrap(),
            "mutated\n"
        );
        assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "orig\n");
    }
    assert!(!wt_path.exists());
    let _ = fs::remove_dir_all(&base);
}
