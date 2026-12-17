#![cfg(test)]

use std::path::Path;

use super::{
    UpstreamPolicy, UpstreamPrStatus, UpstreamSyncOutcome, UpstreamWriteMode, parse_github_slug,
    parse_pr_status, sync_bare_repo,
};
use crate::sources::test_git as git;
use crate::test_scratch::TestScratch as TempDir;

#[test]
fn slug_parser_accepts_https_and_ssh_and_rejects_local_or_other_hosts() {
    assert_eq!(
        parse_github_slug("https://github.com/thinkseek/spawn.git"),
        Some("thinkseek/spawn".to_string())
    );
    assert_eq!(
        parse_github_slug("https://github.com/thinkseek/spawn"),
        Some("thinkseek/spawn".to_string())
    );
    assert_eq!(
        parse_github_slug("https://github.com/thinkseek/spawn/"),
        Some("thinkseek/spawn".to_string())
    );
    assert_eq!(
        parse_github_slug("git@github.com:thinkseek/spawn.git"),
        Some("thinkseek/spawn".to_string())
    );
    assert_eq!(
        parse_github_slug("git@github.com:thinkseek/spawn-node"),
        Some("thinkseek/spawn-node".to_string())
    );

    for rejected in [
        "",
        "/tmp/local/repo.git",
        "file:///tmp/local/repo.git",
        "https://gitlab.com/thinkseek/spawn.git",
        "git@gitlab.com:thinkseek/spawn.git",
        "https://github.com/thinkseek",
        "https://github.com/thinkseek/spawn/extra",
        "https://github.com/../spawn",
        "https://github.com/thinkseek/.git",
    ] {
        assert_eq!(
            parse_github_slug(rejected),
            None,
            "expected {rejected:?} to be rejected"
        );
    }
}

#[test]
fn policy_detection_honors_env_opt_outs_and_write_mode() {
    let url = Some("https://github.com/thinkseek/spawn.git");
    assert_eq!(
        UpstreamPolicy::detect_from(url, None, None),
        UpstreamPolicy::GitHubSingleTruth {
            remote_url: "https://github.com/thinkseek/spawn.git".to_string(),
            repo_slug: "thinkseek/spawn".to_string(),
            branch: "main".to_string(),
            write_mode: UpstreamWriteMode::PullRequestAutoMerge {},
        }
    );
    assert_eq!(
        UpstreamPolicy::detect_from(url, Some("1"), Some("0")),
        UpstreamPolicy::GitHubSingleTruth {
            remote_url: "https://github.com/thinkseek/spawn.git".to_string(),
            repo_slug: "thinkseek/spawn".to_string(),
            branch: "main".to_string(),
            write_mode: UpstreamWriteMode::PullRequestManual {},
        }
    );
    assert_eq!(
        UpstreamPolicy::detect_from(url, Some("0"), None),
        UpstreamPolicy::LocalOnly {}
    );
    assert_eq!(
        UpstreamPolicy::detect_from(Some("/data/missions/spawn.git"), None, None),
        UpstreamPolicy::LocalOnly {}
    );
    assert_eq!(
        UpstreamPolicy::detect_from(None, None, None),
        UpstreamPolicy::LocalOnly {}
    );
}

#[test]
fn pr_status_parser_classifies_empty_merged_open_failed_and_closed() {
    assert_eq!(parse_pr_status("[]").unwrap(), None);

    let merged = r#"[{
        "url": "https://github.com/thinkseek/spawn/pull/901",
        "state": "MERGED",
        "mergeCommit": {"oid": "1111111111111111111111111111111111111111"},
        "statusCheckRollup": [{"name": "lint", "conclusion": "SUCCESS"}]
    }]"#;
    assert_eq!(
        parse_pr_status(merged).unwrap(),
        Some(UpstreamPrStatus::Merged {
            sha: "1111111111111111111111111111111111111111".to_string(),
            url: "https://github.com/thinkseek/spawn/pull/901".to_string(),
        })
    );

    let open_pending = r#"[{
        "url": "https://github.com/thinkseek/spawn/pull/902",
        "state": "OPEN",
        "mergeCommit": null,
        "statusCheckRollup": [
            {"name": "lint", "status": "IN_PROGRESS", "conclusion": null},
            {"context": "ci/build", "state": "PENDING"}
        ]
    }]"#;
    assert_eq!(
        parse_pr_status(open_pending).unwrap(),
        Some(UpstreamPrStatus::Open {
            url: "https://github.com/thinkseek/spawn/pull/902".to_string(),
        })
    );

    let open_failed = r#"[{
        "url": "https://github.com/thinkseek/spawn/pull/903",
        "state": "OPEN",
        "mergeCommit": null,
        "statusCheckRollup": [
            {"name": "lint", "conclusion": "SUCCESS"},
            {"name": "ab-pr-gate", "conclusion": "FAILURE"},
            {"context": "ci/e2e", "state": "ERROR"}
        ]
    }]"#;
    assert_eq!(
        parse_pr_status(open_failed).unwrap(),
        Some(UpstreamPrStatus::ChecksFailed {
            url: "https://github.com/thinkseek/spawn/pull/903".to_string(),
            summary: "ab-pr-gate=FAILURE, ci/e2e=ERROR".to_string(),
        })
    );

    let closed = r#"[{
        "url": "https://github.com/thinkseek/spawn/pull/904",
        "state": "CLOSED",
        "mergeCommit": null,
        "statusCheckRollup": []
    }]"#;
    assert_eq!(
        parse_pr_status(closed).unwrap(),
        Some(UpstreamPrStatus::Closed {
            url: "https://github.com/thinkseek/spawn/pull/904".to_string(),
        })
    );
}

fn commit_file(work: &Path, name: &str, body: &str, msg: &str) -> String {
    let dir = work.to_string_lossy().to_string();
    std::fs::write(work.join(name), body).expect("write file");
    git(&["-C", &dir, "add", "."]).expect("git add");
    git(&[
        "-C",
        &dir,
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@localhost",
        "commit",
        "-q",
        "-m",
        msg,
    ])
    .expect("git commit");
    git(&["-C", &dir, "rev-parse", "HEAD"]).expect("rev-parse HEAD")
}

fn push_main(dir: &Path) {
    git(&["-C", &dir.to_string_lossy(), "push", "-q", "origin", "main"]).expect("push main");
}

fn setup_bare_pair(root: &Path) -> (String, String, std::path::PathBuf) {
    let origin = root.join("origin.git").to_string_lossy().to_string();
    let local = root.join("source.git").to_string_lossy().to_string();
    let work = root.join("work-origin");
    let url = format!("file://{origin}");
    git(&["init", "-q", "--bare", "--initial-branch=main", &origin]).expect("init origin");
    git(&[
        "init",
        "-q",
        "--initial-branch=main",
        &work.to_string_lossy(),
    ])
    .expect("init work");
    let c0 = commit_file(&work, "a.txt", "v0\n", "c0");
    git(&[
        "-C",
        &work.to_string_lossy(),
        "remote",
        "add",
        "origin",
        &url,
    ])
    .expect("add remote");
    push_main(&work);
    git(&["clone", "-q", "--bare", &url, &local]).expect("clone local bare");
    (local, c0, work)
}

#[test]
fn bare_repo_roundtrip_fast_forward_idempotent_and_diverged_archive() {
    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-upstream-roundtrip-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).expect("mkdir scratch");
    let (local_s, c0, work_origin) = setup_bare_pair(&root.0);

    // Real file:// remote detects as LocalOnly (keeps local-path tests isolated).
    assert_eq!(
        UpstreamPolicy::detect(&local_s),
        UpstreamPolicy::LocalOnly {}
    );

    // 1. Idempotent unchanged when origin == local.
    assert_eq!(
        sync_bare_repo(&local_s, "main"),
        UpstreamSyncOutcome::Unchanged {}
    );

    // 2. Fast-forward when origin advances c0 -> c1, then idempotent unchanged.
    let c1 = commit_file(&work_origin, "a.txt", "v1\n", "c1");
    push_main(&work_origin);
    assert_eq!(
        sync_bare_repo(&local_s, "main"),
        UpstreamSyncOutcome::Advanced {
            from: c0,
            to: c1.clone(),
            archived_diverged: None
        }
    );
    assert_eq!(
        git(&["--git-dir", &local_s, "rev-parse", "refs/heads/main"]).unwrap(),
        c1
    );
    assert_eq!(
        sync_bare_repo(&local_s, "main"),
        UpstreamSyncOutcome::Unchanged {}
    );

    // 3. Diverged local vs origin -> archives local under refs/spawn-archive/diverged-* and resets main.
    let work_local = root.0.join("work-local");
    git(&["clone", "-q", &local_s, &work_local.to_string_lossy()]).expect("clone work-local");
    let c_local = commit_file(&work_local, "local.txt", "diverged\n", "local-only");
    push_main(&work_local);
    let c_remote = commit_file(&work_origin, "remote.txt", "truth\n", "remote-truth");
    push_main(&work_origin);

    match sync_bare_repo(&local_s, "main") {
        UpstreamSyncOutcome::Advanced {
            from,
            to,
            archived_diverged: Some(archive_ref),
        } => {
            assert_eq!((from, to), (c_local.clone(), c_remote.clone()));
            assert!(
                archive_ref.starts_with("refs/spawn-archive/diverged-")
                    && archive_ref.ends_with(&format!("-{}", &c_local[..8])),
                "unexpected archive ref name: {archive_ref}"
            );
            assert_eq!(
                git(&["--git-dir", &local_s, "rev-parse", &archive_ref]).unwrap(),
                c_local
            );
            assert_eq!(
                git(&["--git-dir", &local_s, "rev-parse", "refs/heads/main"]).unwrap(),
                c_remote
            );
        }
        other => panic!("expected diverged Advanced outcome, got {other:?}"),
    }
}
