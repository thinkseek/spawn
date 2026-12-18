#![cfg(test)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::json;
use sha2::{Digest as _, Sha256};

use super::{
    UpstreamPolicy, UpstreamPrStatus, UpstreamSyncOutcome, UpstreamWriteMode, parse_github_slug,
    parse_pr_status, push_attest_and_land_graft, read_secret_file, sync_bare_from_graft,
    sync_bare_repo,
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

struct GraftChildGuard(std::process::Child);

impl Drop for GraftChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn graft_primary_policy_detection_validates_loopback_and_slug() {
    let gh = Some("https://github.com/nwverse/persona.git");
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            gh,
            None,
            None,
            (Some("graft"), Some("http://127.0.0.1:8420/"), None),
        ),
        UpstreamPolicy::GraftPrimary {
            graft_url: "http://127.0.0.1:8420".to_string(),
            repo_slug: "nwverse/persona".to_string(),
            branch: "main".to_string(),
        }
    );
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            Some("/data/local.git"),
            None,
            None,
            (
                Some("graft"),
                Some("http://[::1]:8420"),
                Some("nwverse/custom")
            ),
        ),
        UpstreamPolicy::GraftPrimary {
            graft_url: "http://[::1]:8420".to_string(),
            repo_slug: "nwverse/custom".to_string(),
            branch: "main".to_string(),
        }
    );
    // Non-loopback URL, sync=0 opt-out, or missing slug fall back to LocalOnly.
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            gh,
            None,
            None,
            (Some("graft"), Some("http://10.0.0.5:8420"), None),
        ),
        UpstreamPolicy::LocalOnly {}
    );
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            gh,
            Some("0"),
            None,
            (Some("graft"), Some("http://127.0.0.1:8420"), None),
        ),
        UpstreamPolicy::LocalOnly {}
    );
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            Some("/data/local.git"),
            None,
            None,
            (Some("graft"), Some("http://127.0.0.1:8420"), Some("../bad")),
        ),
        UpstreamPolicy::LocalOnly {}
    );
}

#[test]
fn graft_token_file_enforces_strict_permissions_and_rejects_control_bytes() {
    let root =
        TempDir(std::env::temp_dir().join(format!("spawn-graft-tok-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();
    let tok_path = root.0.join("graft.token");
    std::fs::write(&tok_path, "ga_valid_secret_token_012345\n").unwrap();
    std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        read_secret_file(&tok_path, "SPAWN_GRAFT_TOKEN_FILE")
            .unwrap()
            .as_str(),
        "ga_valid_secret_token_012345"
    );
    std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_secret_file(&tok_path, "SPAWN_GRAFT_TOKEN_FILE").is_err());

    std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&tok_path, "bad\r\nHeader: spoof").unwrap();
    assert!(read_secret_file(&tok_path, "SPAWN_GRAFT_TOKEN_FILE").is_err());
}

fn wait_for_loopback_graftd(addr: &str) {
    for _ in 0..40 {
        if TcpStream::connect(addr).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("graftd failed to listen on {addr}");
}

fn post_graft_repo(addr: &str, token: &str, body: &[u8]) -> String {
    let req = format!(
        "POST /api/v1/repos HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    resp
}

fn write_strict_graft_token_file(dir: &Path, raw_tok: &str) -> std::path::PathBuf {
    let tok_sha: String =
        Sha256::digest(raw_tok.as_bytes())
            .iter()
            .fold(String::new(), |mut s, b| {
                use std::fmt::Write as _;
                let _ = write!(s, "{b:02x}");
                s
            });
    let tokens_path = dir.join("tokens.json");
    std::fs::write(
        &tokens_path,
        json!([{
            "id": "tok-maint",
            "token_sha256": tok_sha,
            "principal": {"kind": "agent", "login": "spawn-integrator", "role": "admin"},
            "role": "admin",
            "repos": [],
            "status": "active",
            "created_at": "2026-01-01T00:00:00Z"
        }])
        .to_string(),
    )
    .unwrap();
    tokens_path
}

fn push_branch_with_bearer(work: &Path, git_url: &str, branch: &str, token: &str) {
    let out = Command::new("git")
        .args(["-C", &work.to_string_lossy(), "push", "-q", git_url, branch])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("Authorization: Bearer {token}"),
        )
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "push {branch} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn spawn_strict_graftd(
    graftd_bin: &Path,
    root: &Path,
    tokens_path: &Path,
) -> (String, GraftChildGuard) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let addr = format!("127.0.0.1:{port}");
    let child = Command::new(graftd_bin)
        .args(["--role", "all-in-one", "--listen", &addr, "--data-dir"])
        .arg(root.join("graft-data"))
        .args(["--auth-mode", "strict", "--tokens-file"])
        .arg(tokens_path)
        .args(["--maintenance-interval", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn graftd");
    let guard = GraftChildGuard(child);
    wait_for_loopback_graftd(&addr);
    (addr, guard)
}

#[test]
fn live_graft_primary_push_attest_land_and_sync_if_installed() {
    let graftd_bin = Path::new("/data01/graft/bin/graftd");
    if !graftd_bin.is_file() {
        return;
    }
    let help = Command::new(graftd_bin).arg("--help").output().unwrap();
    if !String::from_utf8_lossy(&help.stdout).contains("--auth-mode") {
        return;
    }
    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-graft-primary-e2e-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();

    let raw_tok = "spawn-graft-primary-e2e-token-0001";
    let tokens_path = write_strict_graft_token_file(&root.0, raw_tok);
    let (addr, _guard) = spawn_strict_graftd(graftd_bin, &root.0, &tokens_path);

    let create_body = json!({
        "owner": "nwverse",
        "name": "graft-primary-e2e",
        "default_branch": "main",
        "mode": "primary",
        "required_checks": ["spawn-gate"]
    })
    .to_string();
    let resp = post_graft_repo(&addr, raw_tok, create_body.as_bytes());
    assert!(resp.contains("201"), "create repo failed: {resp}");

    let graft_url = format!("http://{addr}");
    let git_url = format!("{graft_url}/nwverse/graft-primary-e2e.git");
    let work = root.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let ws = work.to_string_lossy().to_string();
    git(&["init", "-q", "-b", "main", &ws]).unwrap();
    let c0 = commit_file(&work, "README.md", "base\n", "base commit");
    push_branch_with_bearer(&work, &git_url, "main", raw_tok);

    let (source, mirror) = (root.0.join("source.git"), root.0.join("mirror.git"));
    git(&["clone", "-q", "--bare", &ws, &source.to_string_lossy()]).unwrap();
    let cand = commit_file(&work, "feature.txt", "landed\n", "feat: graft primary");
    git(&["clone", "-q", "--bare", &ws, &mirror.to_string_lossy()]).unwrap();

    if super::super::remote::loopback_get_json(
        &graft_url,
        "SPAWN_GRAFT_URL",
        "/api/v1/repos/nwverse/graft-primary-e2e/policy",
        Some(raw_tok),
    )
    .is_err()
    {
        return;
    }

    let landed_oid = push_attest_and_land_graft(
        &mirror,
        (&graft_url, "nwverse/graft-primary-e2e", "main"),
        (77, "feat: graft primary", &cand),
        Some(raw_tok),
    )
    .expect("push_attest_and_land_graft must succeed");
    assert_ne!(landed_oid, c0);

    let synced = sync_bare_from_graft(&source.to_string_lossy(), &git_url, "main", Some(raw_tok));
    assert_eq!(
        synced,
        UpstreamSyncOutcome::Advanced {
            from: c0,
            to: landed_oid.clone(),
            archived_diverged: None,
        }
    );
    assert_eq!(
        git(&[
            "--git-dir",
            &source.to_string_lossy(),
            "rev-parse",
            "refs/heads/main"
        ])
        .unwrap(),
        landed_oid
    );
}
