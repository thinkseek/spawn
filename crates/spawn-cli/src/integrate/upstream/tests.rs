#![cfg(test)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::super::landing::commit_landing;
use super::super::remote::{GRAFT_CONFIG_ENV, GraftRepoMode, graft_change_id, load_graft_config};
use super::{
    UpstreamPolicy, UpstreamPrStatus, UpstreamSyncOutcome, UpstreamWriteMode, commit_sync_step,
    git_in_with_bearer, graft_change_id_push_option, parse_github_slug, parse_graft_radar_overlaps,
    parse_pr_status, probe_graft_radar, push_attest_and_land_graft, sanitize_graft_message,
    squash_graft_candidate, sync_bare_from_graft, sync_bare_repo,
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

fn write_graft_cfg(path: &Path, body: &Value) -> String {
    std::fs::write(path, body.to_string()).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path.to_string_lossy().to_string()
}

#[test]
fn graft_primary_policy_enforces_scope_precedence_and_zero_blast_radius() {
    let root =
        TempDir(std::env::temp_dir().join(format!("spawn-graft-cfg-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();

    // 1. Default fail-safe: default_mode omitted ("off") + explicit per-repo opt-in.
    let safe_cfg = write_graft_cfg(
        &root.0.join("safe.json"),
        &json!({
            "url": "http://127.0.0.1:8420/",
            "token": "ga_tok_001",
            "repos": {
                "nwverse/persona": "primary",
                "thinkseek/spawn": "mirror"
            }
        }),
    );
    let persona_gh = Some("https://github.com/nwverse/persona.git");
    let spawn_gh = Some("https://github.com/thinkseek/spawn.git");
    let other_gh = Some("https://github.com/other/repo.git");

    assert_eq!(
        UpstreamPolicy::detect_with_graft(persona_gh, None, None, Some(&safe_cfg)),
        UpstreamPolicy::GraftPrimary {
            graft_url: "http://127.0.0.1:8420".to_string(),
            repo_slug: "nwverse/persona".to_string(),
            branch: "main".to_string(),
        }
    );
    // Non-primary ("mirror" or default "off") repos MUST fall through untouched to GitHubSingleTruth!
    assert_eq!(
        UpstreamPolicy::detect_with_graft(spawn_gh, None, None, Some(&safe_cfg)),
        UpstreamPolicy::GitHubSingleTruth {
            remote_url: "https://github.com/thinkseek/spawn.git".to_string(),
            repo_slug: "thinkseek/spawn".to_string(),
            branch: "main".to_string(),
            write_mode: UpstreamWriteMode::PullRequestAutoMerge {},
        }
    );
    assert_eq!(
        UpstreamPolicy::detect_with_graft(other_gh, None, Some("0"), Some(&safe_cfg)),
        UpstreamPolicy::GitHubSingleTruth {
            remote_url: "https://github.com/other/repo.git".to_string(),
            repo_slug: "other/repo".to_string(),
            branch: "main".to_string(),
            write_mode: UpstreamWriteMode::PullRequestManual {},
        }
    );
    // Local bare repos stay LocalOnly; SPAWN_UPSTREAM_SYNC=0 kill-switch overrides primary.
    assert_eq!(
        UpstreamPolicy::detect_with_graft(Some("/data/local.git"), None, None, Some(&safe_cfg)),
        UpstreamPolicy::LocalOnly {}
    );
    assert_eq!(
        UpstreamPolicy::detect_with_graft(persona_gh, Some("0"), None, Some(&safe_cfg)),
        UpstreamPolicy::LocalOnly {}
    );

    // 2. Scope precedence: exact <owner>/<repo> > <owner>/* > default_mode.
    let prec_cfg = write_graft_cfg(
        &root.0.join("precedence.json"),
        &json!({
            "url": "http://[::1]:8420",
            "default_mode": "mirror",
            "repos": {
                "nwverse/*": "primary",
                "nwverse/persona": "off",
                "thinkseek/graft": "primary"
            }
        }),
    );
    let loaded = load_graft_config(&prec_cfg).unwrap();
    assert_eq!(loaded.mode_for("nwverse", "persona"), GraftRepoMode::Off {});
    assert_eq!(
        loaded.mode_for("nwverse", "graft"),
        GraftRepoMode::Primary {}
    );
    assert_eq!(
        loaded.mode_for("thinkseek", "spawn"),
        GraftRepoMode::Mirror {}
    );
    assert!(matches!(
        UpstreamPolicy::detect_with_graft(persona_gh, None, None, Some(&prec_cfg)),
        UpstreamPolicy::GitHubSingleTruth { .. }
    ));
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            Some("https://github.com/thinkseek/graft.git"),
            None,
            None,
            Some(&prec_cfg)
        ),
        UpstreamPolicy::GraftPrimary {
            graft_url: "http://[::1]:8420".to_string(),
            repo_slug: "thinkseek/graft".to_string(),
            branch: "main".to_string(),
        }
    );

    // 3. Verified remote https:// URL is accepted for cross-host orb/gcp-edge cutover.
    let https_cfg = write_graft_cfg(
        &root.0.join("https.json"),
        &json!({
            "url": "https://graft.nwverse.internal/",
            "repos": {"thinkseek/graft": "primary"}
        }),
    );
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            Some("https://github.com/thinkseek/graft.git"),
            None,
            None,
            Some(&https_cfg)
        ),
        UpstreamPolicy::GraftPrimary {
            graft_url: "https://graft.nwverse.internal".to_string(),
            repo_slug: "thinkseek/graft".to_string(),
            branch: "main".to_string(),
        }
    );

    // 3b. Direct Graft origin URL resolves to GraftPrimary under mirror/primary, stays LocalOnly when off.
    let direct_cfg = write_graft_cfg(
        &root.0.join("direct.json"),
        &json!({
            "url": "https://graft.flora.chat/",
            "default_mode": "off",
            "repos": {
                "thinkseek/spawn": "mirror"
            }
        }),
    );
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            Some("https://graft.flora.chat/thinkseek/spawn.git"),
            None,
            None,
            Some(&direct_cfg)
        ),
        UpstreamPolicy::GraftPrimary {
            graft_url: "https://graft.flora.chat".to_string(),
            repo_slug: "thinkseek/spawn".to_string(),
            branch: "main".to_string(),
        }
    );
    assert_eq!(
        UpstreamPolicy::detect_with_graft(
            Some("https://graft.flora.chat/other/off-repo.git"),
            None,
            None,
            Some(&direct_cfg)
        ),
        UpstreamPolicy::LocalOnly {}
    );

    // 4. Invalid config (e.g. raw URL instead of file path) fails closed to LocalOnly.
    assert_eq!(
        UpstreamPolicy::detect_with_graft(persona_gh, None, None, Some("http://127.0.0.1:8420")),
        UpstreamPolicy::LocalOnly {}
    );
}

#[test]
fn graft_config_file_enforces_strict_permissions_closed_adt_and_redacted_debug() {
    let root =
        TempDir(std::env::temp_dir().join(format!("spawn-graft-tok-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();
    let cfg_path = root.0.join("spawn-graft.json");
    let cfg_str = write_graft_cfg(
        &cfg_path,
        &json!({
            "url": "http://127.0.0.1:8420",
            "token": "ga_valid_secret_token_012345",
            "signing_key": "11".repeat(32)
        }),
    );
    let loaded = load_graft_config(&cfg_str).unwrap();
    assert_eq!(loaded.url, "http://127.0.0.1:8420");
    assert_eq!(loaded.default_mode, GraftRepoMode::Off {});
    assert_eq!(
        loaded.token.as_deref().map(String::as_str),
        Some("ga_valid_secret_token_012345")
    );
    let dbg = format!("{loaded:?}");
    assert!(!dbg.contains("ga_valid_secret_token_012345"));
    assert!(!dbg.contains(&"11".repeat(32)));

    // Bad file mode 0644 rejected.
    std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_graft_config(&cfg_str).is_err());

    // Invalid payloads rejected fail-closed (control bytes, unknown mode, unknown field, bad scope, non-loopback).
    for bad in [
        json!({"url": "http://127.0.0.1:8420", "token": "bad\r\nHeader: spoof"}),
        json!({"url": "http://127.0.0.1:8420", "default_mode": "shadow"}),
        json!({"url": "http://127.0.0.1:8420", "repos": {"nwverse/persona": "auto"}}),
        json!({"url": "http://127.0.0.1:8420", "repo": "nwverse/persona"}),
        json!({"url": "http://127.0.0.1:8420", "repos": {"*": "primary"}}),
        json!({"url": "http://127.0.0.1:8420", "repos": {"nwverse/persona.git": "primary"}}),
        json!({"url": "http://10.0.0.5:8420"}),
    ] {
        write_graft_cfg(&cfg_path, &bad);
        assert!(
            load_graft_config(&cfg_str).is_err(),
            "expected config rejection for {bad}"
        );
    }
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

fn spawn_initialized_graftd(graftd_bin: &Path, root: &Path) -> (String, String, GraftChildGuard) {
    let home = root.join("graft-home");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let addr = format!("127.0.0.1:{port}");
    let init = Command::new(graftd_bin)
        .args(["init", "--home"])
        .arg(&home)
        .args(["--listen", &addr])
        .output()
        .expect("run graftd init");
    assert!(
        init.status.success(),
        "graftd init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let spawn_cfg = load_graft_config(&home.join("config/spawn-graft.json").to_string_lossy())
        .expect("load generated spawn-graft.json");
    assert_eq!(spawn_cfg.default_mode, GraftRepoMode::Off {});
    let raw_tok = spawn_cfg.token.expect("generated spawn token").to_string();

    let child = Command::new(graftd_bin)
        .env("GRAFT_HOME", &home)
        .args(["--maintenance-interval", "0"])
        .env_remove("GRAFT_AUTH_MODE")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn graftd");
    let guard = GraftChildGuard(child);
    wait_for_loopback_graftd(&addr);
    (addr, raw_tok, guard)
}

fn build_merge_candidate_with_ai_trailer(
    work: &Path,
    mirror: &Path,
    base: &str,
) -> (String, String) {
    let branch = commit_file(
        work,
        "feature.txt",
        "landed\n",
        "feat: graft primary\n\nCo-Authored-By: Agent Bot <bot@example.com>\nGenerated with AI",
    );
    git(&[
        "clone",
        "-q",
        "--bare",
        &work.to_string_lossy(),
        &mirror.to_string_lossy(),
    ])
    .unwrap();
    let mpath = mirror.to_string_lossy().to_string();
    let tree = git(&[
        "--git-dir",
        &mpath,
        "rev-parse",
        &format!("{branch}^{{tree}}"),
    ])
    .unwrap();
    let msg = "feat: graft primary\n\nSpawn-Task: 77";
    let cand = commit_landing(&mpath, &[&tree, "-p", base, "-p", &branch, "-m", msg]).unwrap();
    (cand, tree)
}

fn preseed_graft_change(mirror: &Path, git_url: &str, oid: &str, change_id: &str, token: &str) {
    let out = Command::new("git")
        .args([
            "--git-dir",
            &mirror.to_string_lossy(),
            "push",
            "-o",
            "title=pre-seed worker bundle",
            "-o",
            &format!("change-id={change_id}"),
            "--",
            git_url,
            &format!("{oid}:refs/for/main"),
        ])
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
        "pre-seed push failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn acquire_issue_lease(graft_url: &str, slug: &str, scope: &str, token: &str) {
    let body = serde_json::to_vec(&json!({
        "scope_kind": "issue", "scope_value": scope, "ttl_seconds": 3600,
    }))
    .unwrap();
    let _ = super::super::remote::loopback_post_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/leases"),
        Some(token),
        &body,
    )
    .expect("acquire issue lease");
}

fn assert_train_land_metrics_and_lease_released(graft_url: &str, slug: &str, token: &str) {
    let m_raw = super::super::remote::loopback_get_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        "/api/v1/metrics",
        Some(token),
    )
    .expect("fetch graft metrics");
    let mv: Value = serde_json::from_slice(&m_raw).unwrap();
    for field in ["train_executes", "lands_ok", "changes_queued"] {
        assert!(
            mv["totals"][field].as_u64().unwrap_or(0) >= 1,
            "expected {field} >= 1: {mv}"
        );
    }
    let leases_raw = super::super::remote::loopback_get_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/leases"),
        Some(token),
    )
    .expect("list leases after land");
    let leases: Vec<Value> = serde_json::from_slice(&leases_raw).unwrap();
    assert!(
        leases.is_empty(),
        "issue lease #1 must auto-release on train land: {leases:?}"
    );
}

fn assert_single_merged_graft_change(graft_url: &str, slug: &str, token: &str, expected_cid: &str) {
    let pulls_raw = super::super::remote::loopback_get_json(
        graft_url,
        GRAFT_CONFIG_ENV,
        &format!("/api/v1/repos/{slug}/pulls"),
        Some(token),
    )
    .expect("list pulls after landing");
    let pulls: Vec<Value> = serde_json::from_slice(&pulls_raw).unwrap();
    assert_eq!(
        pulls.len(),
        1,
        "landing must reuse existing {expected_cid} Change without creating a duplicate: {pulls:?}"
    );
    assert_eq!(pulls[0]["change_id"].as_str(), Some(expected_cid));
    assert_eq!(pulls[0]["state"].as_str(), Some("merged"));
}

#[test]
fn live_graft_primary_push_attest_land_and_sync_if_installed() {
    let graftd_bin = Path::new("/data01/graft/bin/graftd");
    if !graftd_bin.is_file() {
        return;
    }
    let help = Command::new(graftd_bin).arg("--help").output().unwrap();
    if !String::from_utf8_lossy(&help.stdout).contains("--home") {
        return;
    }
    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-graft-primary-e2e-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();

    let (addr, raw_tok, _guard) = spawn_initialized_graftd(graftd_bin, &root.0);

    let create_body = json!({
        "owner": "thinkseek",
        "name": "graft-primary-e2e",
        "default_branch": "main",
        "mode": "primary",
        "required_checks": ["spawn-gate"]
    })
    .to_string();
    let resp = post_graft_repo(&addr, &raw_tok, create_body.as_bytes());
    assert!(resp.contains("201"), "create repo failed: {resp}");

    let graft_url = format!("http://{addr}");
    let git_url = format!("{graft_url}/thinkseek/graft-primary-e2e.git");
    let work = root.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let ws = work.to_string_lossy().to_string();
    git(&["init", "-q", "-b", "main", &ws]).unwrap();
    let c0 = commit_file(&work, "README.md", "base\n", "base commit");
    push_branch_with_bearer(&work, &git_url, "main", &raw_tok);

    let (source, mirror) = (root.0.join("source.git"), root.0.join("mirror.git"));
    git(&["clone", "-q", "--bare", &ws, &source.to_string_lossy()]).unwrap();
    let (cand, _) = build_merge_candidate_with_ai_trailer(&work, &mirror, &c0);

    if super::super::remote::loopback_get_json(
        &graft_url,
        GRAFT_CONFIG_ENV,
        "/api/v1/repos/thinkseek/graft-primary-e2e/policy",
        Some(&raw_tok),
    )
    .is_err()
    {
        return;
    }

    let msg = "feat: graft primary\n\nCo-Authored-By: Agent Bot <bot@example.com>\nSpawn-Task: 77";
    let (push_oid, title) = squash_graft_candidate(&mirror, &c0, &cand, msg).unwrap();

    preseed_graft_change(&mirror, &git_url, &push_oid, "spawn-77", &raw_tok);
    acquire_issue_lease(&graft_url, "thinkseek/graft-primary-e2e", "#1", &raw_tok);

    let landed_oid = push_attest_and_land_graft(
        &mirror,
        (&graft_url, "thinkseek/graft-primary-e2e", "main"),
        (77, &title, &c0, &push_oid),
        Some(&raw_tok),
    )
    .expect("push_attest_and_land_graft must succeed via merge train");
    assert_ne!(landed_oid, c0);
    assert_train_land_metrics_and_lease_released(
        &graft_url,
        "thinkseek/graft-primary-e2e",
        &raw_tok,
    );
    let stale_err = push_attest_and_land_graft(
        &mirror,
        (&graft_url, "thinkseek/graft-primary-e2e", "main"),
        (78, &title, &c0, &push_oid),
        Some(&raw_tok),
    )
    .expect_err("stale expected_base must fail closed with HTTP 409");
    assert!(stale_err.contains("HTTP 409"), "got: {stale_err}");
    assert_single_merged_graft_change(
        &graft_url,
        "thinkseek/graft-primary-e2e",
        &raw_tok,
        "spawn-77",
    );

    let synced = sync_bare_from_graft(&source.to_string_lossy(), &git_url, "main", Some(&raw_tok));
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

#[test]
fn git_in_with_bearer_refuses_local_url_http_include_config() {
    let root = TempDir::new("upstream", "git-config");
    let bare = root.join("source.git");
    let bare_s = bare.to_string_lossy().to_string();
    git(&["init", "-q", "--bare", &bare_s]).unwrap();
    let include = root.join("extra.cfg");
    std::fs::write(&include, "[http]\n\tproxy = http://127.0.0.1:9\n").unwrap();
    for (key, value) in [
        (
            "url.https://attacker.example/.insteadOf",
            "https://graft.example/",
        ),
        ("http.proxy", "http://127.0.0.1:9"),
        ("include.path", include.to_str().unwrap()),
    ] {
        git(&["--git-dir", &bare_s, "config", "--local", key, value]).unwrap();
        let err = git_in_with_bearer(
            &bare_s,
            &["fetch", "--quiet", "https://graft.example/acme/widget.git"],
            Some("canary-token"),
        )
        .unwrap_err();
        assert!(err.contains("local config"), "{key}: {err}");
        assert!(!err.contains("canary-token"), "{err}");
        git(&["--git-dir", &bare_s, "config", "--local", "--unset", key]).unwrap();
    }
    assert!(git_in_with_bearer(&bare_s, &["rev-parse", "--git-dir"], None).is_ok());
}

#[test]
fn graft_change_id_push_option_matches_bridge_format() {
    for task_id in [1_i64, 77, 108, 2_048] {
        let canonical = graft_change_id(task_id);
        let push_opt = graft_change_id_push_option(task_id);
        assert_eq!(canonical, format!("spawn-{task_id}"));
        assert_eq!(push_opt, format!("change-id=spawn-{task_id}"));
        assert_eq!(push_opt, format!("change-id={canonical}"));
        assert!(
            !push_opt.contains("spawn-task-"),
            "must never emit legacy duplicate prefix: {push_opt}"
        );
    }
}

#[test]
fn sanitize_graft_message_strips_ai_attribution_and_keeps_spawn_trailers() {
    let raw = "feat: align wave 2 (objective 2, task 1699)\n\n\
               - added module\n\
               Co-Authored-By: Claude Opus <noreply@anthropic.com>\n\
                 co-authored-by: Other Bot <bot@example.com>\n\
               Generated with Claude Code\n\
               \n\
               Spawn-Task: 1699\n\
               Spawn-Head: deadbeef\n";
    let clean = sanitize_graft_message(raw);
    assert!(clean.contains("feat: align wave 2 (objective 2, task 1699)"));
    assert!(clean.contains("- added module"));
    assert!(clean.contains("Spawn-Task: 1699"));
    assert!(clean.contains("Spawn-Head: deadbeef"));
    assert!(!clean.to_ascii_lowercase().contains("co-authored-by:"));
    assert!(!clean.to_ascii_lowercase().contains("generated with"));
}

#[test]
fn squash_graft_candidate_drops_raw_branch_parent_and_preserves_verified_tree() {
    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-graft-squash-unit-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();

    let work = root.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let ws = work.to_string_lossy().to_string();
    git(&["init", "-q", "-b", "main", &ws]).unwrap();
    let base = commit_file(&work, "README.md", "base\n", "base commit");
    let mirror = root.0.join("mirror.git");
    let (merge_cand, expected_tree) = build_merge_candidate_with_ai_trailer(&work, &mirror, &base);
    let mpath = mirror.to_string_lossy().to_string();

    let (push_oid, title) = squash_graft_candidate(
        &mirror,
        &base,
        &merge_cand,
        "Land wave 2\n\nCo-Authored-By: Bot <bot@example.com>\nSpawn-Task: 1699",
    )
    .expect("squash_graft_candidate");
    assert_eq!(title, "Land wave 2");
    assert_eq!(
        git(&[
            "--git-dir",
            &mpath,
            "rev-parse",
            &format!("{push_oid}^{{tree}}")
        ])
        .unwrap(),
        expected_tree
    );
    assert_eq!(
        git(&[
            "--git-dir",
            &mpath,
            "rev-list",
            "--count",
            &format!("{base}..{push_oid}")
        ])
        .unwrap(),
        "1"
    );
    let log = git(&[
        "--git-dir",
        &mpath,
        "log",
        "--format=%B",
        &format!("{base}..{push_oid}"),
    ])
    .unwrap();
    assert!(!log.to_ascii_lowercase().contains("co-authored-by:"));
    assert!(!log.to_ascii_lowercase().contains("generated with"));
    assert!(log.contains("Spawn-Task: 1699"));
}

fn seed_origin_with_reference_tree(root: &Path) -> (String, String, String, String) {
    let origin = root.join("origin.git").to_string_lossy().to_string();
    let work = root.join("work-origin");
    let url = format!("file://{origin}");
    let ws = work.to_string_lossy().to_string();
    git(&["init", "-q", "--bare", "--initial-branch=main", &origin]).unwrap();
    git(&["init", "-q", "--initial-branch=main", &ws]).unwrap();
    std::fs::create_dir_all(work.join("engine")).unwrap();
    std::fs::create_dir_all(work.join("reference/thirdparty")).unwrap();
    std::fs::write(work.join("engine/lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
    std::fs::write(work.join("reference/README.md"), "# Reference\n").unwrap();
    std::fs::write(work.join("reference/thirdparty/huge.txt"), "vendor\n").unwrap();
    git(&["-C", &ws, "add", "."]).unwrap();
    git(&[
        "-C",
        &ws,
        "-c",
        "user.name=upstream",
        "-c",
        "user.email=up@example.com",
        "commit",
        "-q",
        "-m",
        "init",
    ])
    .unwrap();
    let u0 = git(&["-C", &ws, "rev-parse", "HEAD"]).unwrap();
    let orig_ref = git(&["-C", &ws, "rev-parse", "HEAD:reference"]).unwrap();
    git(&["-C", &ws, "remote", "add", "origin", &url]).unwrap();
    push_main(&work);
    (origin, url, u0, orig_ref)
}

fn build_candidate_with_handoff(root: &Path, local: &str, mirror: &Path) -> String {
    let mpath = mirror.to_string_lossy().to_string();
    let wt = root.join("agent-wt");
    let wts = wt.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", local, &mpath]).unwrap();
    git(&["clone", "-q", &mpath, &wts]).unwrap();
    std::fs::write(wt.join("engine/lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
    std::fs::create_dir_all(wt.join(".spawn")).unwrap();
    std::fs::write(wt.join(".spawn/handoff.json"), "{\"outcome\":\"done\"}\n").unwrap();
    git(&["-C", &wts, "add", "-f", "."]).unwrap();
    git(&[
        "-C",
        &wts,
        "-c",
        "user.name=agent",
        "-c",
        "user.email=agent@local",
        "commit",
        "-q",
        "-m",
        "wip 1",
    ])
    .unwrap();
    let cand = git(&["-C", &wts, "rev-parse", "HEAD"]).unwrap();
    let spec = format!("{cand}:refs/heads/agent-work");
    git(&["-C", &wts, "push", "-q", "origin", &spec]).unwrap();
    cand
}

fn assert_clean_pr_on_origin(origin: &str, u0: &str, orig_ref: &str) {
    assert_eq!(
        git(&[
            "--git-dir",
            origin,
            "rev-parse",
            "refs/heads/feat/oge-pr:reference"
        ])
        .unwrap(),
        orig_ref
    );
    assert_eq!(
        git(&[
            "--git-dir",
            origin,
            "rev-list",
            "--count",
            &format!("{u0}..refs/heads/feat/oge-pr")
        ])
        .unwrap(),
        "1"
    );
    assert!(
        git(&[
            "--git-dir",
            origin,
            "ls-tree",
            "refs/heads/feat/oge-pr",
            ".spawn"
        ])
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        git(&[
            "--git-dir",
            origin,
            "log",
            "-1",
            "--format=%an <%ae>",
            "refs/heads/feat/oge-pr"
        ])
        .unwrap(),
        "contributor <contributor@users.noreply.github.com>"
    );
}

#[test]
fn per_repo_clean_pr_and_merkle_prune_roundtrip_preserves_reference_tree() {
    use super::{GitHubRepoConfig, clean_pr_message, prepare_pr_commit};

    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-upstream-prune-rt-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();

    let (origin, url, u0, orig_ref) = seed_origin_with_reference_tree(&root.0);
    let local = root.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &url, &local]).unwrap();
    for (k, v) in [
        ("spawn.upstream.autoMerge", "false"),
        ("spawn.upstream.cleanPr", "true"),
        ("spawn.upstream.branchPrefix", "feat/oge-"),
        ("spawn.upstream.pruneTopTree", "reference"),
        ("spawn.upstream.keepInPrunedTree", "reference/README.md"),
        ("user.name", "contributor"),
        ("user.email", "contributor@users.noreply.github.com"),
    ] {
        git(&["--git-dir", &local, "config", k, v]).unwrap();
    }
    let cfg = GitHubRepoConfig::load(&local);
    assert_eq!(cfg.auto_merge, Some(false));
    assert!(cfg.clean_pr);
    assert_eq!(cfg.pr_branch(42, "abcdef123456"), "feat/oge-abcdef12");

    let UpstreamSyncOutcome::Advanced { to: t0, .. } = sync_bare_repo(&local, "main") else {
        panic!("expected initial pruned Advanced");
    };
    assert_eq!(
        sync_bare_repo(&local, "main"),
        UpstreamSyncOutcome::Unchanged {}
    );
    assert_eq!(
        git(&[
            "--git-dir",
            &local,
            "ls-tree",
            "-r",
            "--name-only",
            &t0,
            "reference"
        ])
        .unwrap(),
        "reference/README.md"
    );

    let mirror = root.0.join("mirror.git");
    let cand = build_candidate_with_handoff(&root.0, &local, &mirror);
    let task: super::super::Task = serde_json::from_value(json!({
        "id": 99, "agent_id": "agent_oge", "session_id": "sess_oge", "state": "landing",
        "objective": 7, "brief": "Objective 7: feat(engine): bump version (#233)\n\nDetails",
        "report": "## What changed\nUpdated version. Refs #233\n\nCo-Authored-By: Bot <b@x>\nSpawn-Task: 99\n"
    }))
    .unwrap();
    let msg = clean_pr_message(&task);
    assert!(msg.starts_with("feat(engine): bump version (#233)\n\n") && msg.contains("Refs #233"));
    assert!(!msg.contains("objective 7") && !msg.contains("Spawn-Task"));
    assert!(!msg.to_ascii_lowercase().contains("co-authored-by"));

    let (pr_oid, from_source) =
        prepare_pr_commit(&mirror, &local, "main", (&t0, &cand), &msg, &cfg).expect("pr_commit");
    assert!(from_source);
    git(&[
        "--git-dir",
        &local,
        "push",
        "-q",
        &url,
        &format!("{pr_oid}:refs/heads/feat/oge-pr"),
    ])
    .unwrap();
    assert_clean_pr_on_origin(&origin, &u0, &orig_ref);

    git(&[
        "--git-dir",
        &origin,
        "update-ref",
        "refs/heads/main",
        &pr_oid,
        &u0,
    ])
    .unwrap();
    let UpstreamSyncOutcome::Advanced {
        from,
        to,
        archived_diverged: None,
    } = sync_bare_repo(&local, "main")
    else {
        panic!("expected FF thin Advanced");
    };
    assert_eq!(from, t0);
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", &format!("{to}^")]).unwrap(),
        t0
    );
    assert_eq!(
        git(&["--git-dir", &local, "show", &format!("{to}:engine/lib.rs")]).unwrap(),
        "pub fn v() -> u32 { 2 }"
    );
}

#[test]
fn pruned_sync_atomic_ref_update_and_recovery_after_head_lock() {
    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-upstream-pruned-lock-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();
    let (_origin, url, u0, _orig_ref) = seed_origin_with_reference_tree(&root.0);
    let local = root.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &url, &local]).unwrap();
    for (k, v) in [
        ("spawn.upstream.pruneTopTree", "reference"),
        ("spawn.upstream.keepInPrunedTree", "reference/README.md"),
    ] {
        git(&["--git-dir", &local, "config", k, v]).unwrap();
    }
    let lock = root.0.join("source.git/refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    let first = sync_bare_repo(&local, "main");
    assert!(
        matches!(first, UpstreamSyncOutcome::Failed(_)),
        "locked refs/heads/main must fail the transaction: {first:?}"
    );
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", "refs/heads/main"]).unwrap(),
        u0
    );
    assert!(
        git(&[
            "--git-dir",
            &local,
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/spawn-upstream/main"
        ])
        .is_err(),
        "atomic transaction must not advance refs/spawn-upstream/main on failure"
    );
    std::fs::remove_file(&lock).unwrap();
    git(&[
        "--git-dir",
        &local,
        "update-ref",
        "refs/spawn-upstream/main",
        &u0,
    ])
    .unwrap();
    let UpstreamSyncOutcome::Advanced {
        from,
        to,
        archived_diverged: None,
    } = sync_bare_repo(&local, "main")
    else {
        panic!("legacy partial upstream ref must not short-circuit to Unchanged");
    };
    assert_eq!(from, u0);
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", "refs/heads/main"]).unwrap(),
        to
    );
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", "refs/spawn-upstream/main"]).unwrap(),
        u0
    );
    let tree = git(&[
        "--git-dir",
        &local,
        "ls-tree",
        "-r",
        "--name-only",
        &to,
        "reference",
    ])
    .unwrap();
    assert_eq!(tree, "reference/README.md");
    commit_sync_step(
        &local,
        "main",
        (&u0, &to),
        None,
        &std::cell::Cell::new(false),
        || Err("transient step failure".to_string()),
    )
    .expect_err("simulated step failure");
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", "refs/heads/main"]).unwrap(),
        u0
    );
    let UpstreamSyncOutcome::Advanced { to: recovered, .. } = sync_bare_repo(&local, "main") else {
        panic!("rolled-back pruned sync must re-advance instead of staying Unchanged");
    };
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", "refs/heads/main"]).unwrap(),
        recovered
    );
    assert_eq!(
        sync_bare_repo(&local, "main"),
        UpstreamSyncOutcome::Unchanged {}
    );
}

#[test]
fn sync_step_failure_rolls_back_main_and_next_sync_re_advances() {
    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-upstream-rollback-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();
    let (local, c0, work_origin) = setup_bare_pair(&root.0);
    let _c1 = commit_file(&work_origin, "a.txt", "v1\n", "c1");
    push_main(&work_origin);
    let UpstreamSyncOutcome::Advanced { from, to, .. } = sync_bare_repo(&local, "main") else {
        panic!("expected initial advance");
    };
    assert_eq!(from, c0);
    let err = commit_sync_step(
        &local,
        "main",
        (&from, &to),
        None,
        &std::cell::Cell::new(false),
        || Err("transient step failure".to_string()),
    )
    .expect_err("step must fail");
    assert_eq!(err, "transient step failure");
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", "refs/heads/main"]).unwrap(),
        c0
    );
    let UpstreamSyncOutcome::Advanced {
        from: retry_from,
        to: retry_to,
        ..
    } = sync_bare_repo(&local, "main")
    else {
        panic!("failed step rollback must not leave next sync stranded on Unchanged");
    };
    assert_eq!(
        (retry_from.as_str(), retry_to.as_str()),
        (c0.as_str(), to.as_str())
    );
    commit_sync_step(
        &local,
        "main",
        (&retry_from, &retry_to),
        None,
        &std::cell::Cell::new(false),
        || Ok(()),
    )
    .expect("step succeeds");
    assert_eq!(
        sync_bare_repo(&local, "main"),
        UpstreamSyncOutcome::Unchanged {}
    );
}

#[test]
fn pruned_sync_rollback_restores_head_and_upstream_ref() {
    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-upstream-pruned-rb-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();
    let (_origin, url, u0, _orig_ref) = seed_origin_with_reference_tree(&root.0);
    let local = root.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &url, &local]).unwrap();
    git(&[
        "--git-dir",
        &local,
        "config",
        "spawn.upstream.pruneTopTree",
        "reference",
    ])
    .unwrap();
    let UpstreamSyncOutcome::Advanced { to: t0, .. } = sync_bare_repo(&local, "main") else {
        panic!("expected initial pruned advance");
    };
    let uref = "refs/spawn-upstream/main";
    assert_eq!(git(&["--git-dir", &local, "rev-parse", uref]).unwrap(), u0);

    let work = root.0.join("work-origin");
    let ws = work.to_string_lossy();
    std::fs::write(work.join("engine/lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
    git(&["-C", &ws, "add", "."]).unwrap();
    git(&[
        "-C",
        &ws,
        "-c",
        "user.name=upstream",
        "-c",
        "user.email=up@example.com",
        "commit",
        "-q",
        "-m",
        "advance",
    ])
    .unwrap();
    let u1 = git(&["-C", &ws, "rev-parse", "HEAD"]).unwrap();
    push_main(&work);
    let prev = git(&[
        "--git-dir",
        &local,
        "rev-parse",
        "--verify",
        "--quiet",
        uref,
    ])
    .ok();
    let UpstreamSyncOutcome::Advanced { from, to, .. } = sync_bare_repo(&local, "main") else {
        panic!("expected second pruned advance");
    };
    assert_eq!(from, t0);
    assert_eq!(git(&["--git-dir", &local, "rev-parse", uref]).unwrap(), u1);
    commit_sync_step(
        &local,
        "main",
        (&from, &to),
        prev.as_deref(),
        &std::cell::Cell::new(false),
        || Err("transient step failure before PG commit".to_string()),
    )
    .expect_err("simulated step failure");
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", "refs/heads/main"]).unwrap(),
        t0
    );
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", uref]).unwrap(),
        u0,
        "rollback before PG commit must also restore refs/spawn-upstream/main"
    );
}

#[test]
fn sync_step_after_d6_main_reanchor_keeps_source_head() {
    let root = TempDir(
        std::env::temp_dir().join(format!("spawn-upstream-reanchor-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();
    let (local, c0, work_origin) = setup_bare_pair(&root.0);
    let _c1 = commit_file(&work_origin, "a.txt", "v1\n", "c1");
    push_main(&work_origin);
    let UpstreamSyncOutcome::Advanced { from, to, .. } = sync_bare_repo(&local, "main") else {
        panic!("expected initial advance");
    };
    assert_eq!(from, c0);
    let reanchored = std::cell::Cell::new(false);
    let err = commit_sync_step(&local, "main", (&from, &to), None, &reanchored, || {
        reanchored.set(true);
        Err("post-resync bookkeeping failed".to_string())
    })
    .expect_err("step must fail");
    assert!(err.contains("re-anchored"), "{err}");
    assert_eq!(
        git(&["--git-dir", &local, "rev-parse", "refs/heads/main"]).unwrap(),
        to,
        "must not roll back source head after PG D6 main was re-anchored"
    );
    assert_eq!(
        sync_bare_repo(&local, "main"),
        UpstreamSyncOutcome::Unchanged {}
    );
}

#[test]
fn clean_pr_commit_is_deterministic_and_push_retry_succeeds() {
    use super::{GitHubRepoConfig, clean_pr_message, prepare_pr_commit};
    use std::time::Duration;

    let root =
        TempDir(std::env::temp_dir().join(format!("spawn-upstream-pr-det-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();
    let (origin, url, _u0, _orig_ref) = seed_origin_with_reference_tree(&root.0);
    let local = root.0.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &url, &local]).unwrap();
    for (k, v) in [
        ("spawn.upstream.cleanPr", "true"),
        ("spawn.upstream.pruneTopTree", "reference"),
        ("spawn.upstream.keepInPrunedTree", "reference/README.md"),
        ("user.name", "contributor"),
        ("user.email", "contributor@users.noreply.github.com"),
    ] {
        git(&["--git-dir", &local, "config", k, v]).unwrap();
    }
    let cfg = GitHubRepoConfig::load(&local);
    let UpstreamSyncOutcome::Advanced { to: t0, .. } = sync_bare_repo(&local, "main") else {
        panic!("expected initial pruned advance");
    };
    let mirror = root.0.join("mirror.git");
    let cand = build_candidate_with_handoff(&root.0, &local, &mirror);
    let task: super::super::Task = serde_json::from_value(json!({
        "id": 101, "agent_id": "agent_pr", "session_id": "sess_pr", "state": "landing",
        "objective": 7, "brief": "Objective 7: deterministic PR\n\nDetails",
        "report": "## What changed\nRetry safe.\n"
    }))
    .unwrap();
    let msg = clean_pr_message(&task);
    let mut clean_cfg = cfg.clone();
    clean_cfg.prune_top_tree = None;
    clean_cfg.keep_in_pruned_tree = None;
    let (pr_oid_a, from_source) =
        prepare_pr_commit(&mirror, &local, "main", (&t0, &cand), &msg, &cfg).expect("pr commit");
    assert!(from_source);
    let (clean_oid_a, clean_from_source) =
        prepare_pr_commit(&mirror, &local, "main", (&t0, &cand), &msg, &clean_cfg)
            .expect("clean pr commit");
    assert!(!clean_from_source);
    thread::sleep(Duration::from_millis(1100));
    let (pr_oid_b, _) =
        prepare_pr_commit(&mirror, &local, "main", (&t0, &cand), &msg, &cfg).expect("retry pr");
    let (clean_oid_b, _) =
        prepare_pr_commit(&mirror, &local, "main", (&t0, &cand), &msg, &clean_cfg)
            .expect("retry clean pr");
    assert_eq!(
        pr_oid_a, pr_oid_b,
        "pruned PR commit OID must be deterministic"
    );
    assert_eq!(
        clean_oid_a, clean_oid_b,
        "clean PR commit OID must be deterministic"
    );
    git(&[
        "--git-dir",
        &local,
        "push",
        "-q",
        "--",
        &url,
        &format!("{pr_oid_a}:refs/heads/spawn/task-101-aaaaaaaa"),
    ])
    .expect("initial push before transient gh failure");
    git(&[
        "--git-dir",
        &local,
        "push",
        "-q",
        "--",
        &url,
        &format!("{pr_oid_b}:refs/heads/spawn/task-101-aaaaaaaa"),
    ])
    .expect("retry push with identical OID must be a clean no-op");
    assert_eq!(
        git(&[
            "--git-dir",
            &origin,
            "rev-parse",
            "refs/heads/spawn/task-101-aaaaaaaa"
        ])
        .unwrap(),
        pr_oid_a
    );
}

#[test]
fn parse_graft_radar_overlaps_matches_graft_wire_schema() {
    let report = json!({
        "pair_overlaps": [
            {"change_a": 1, "change_b": 2, "shared_paths": ["src/a.rs", "src/b.rs"], "merge_conflict": true},
            {"change_a": 3, "change_b": 4, "shared_paths": ["README.md"], "merge_conflict": false},
            {"change_a": 5, "change_b": 1, "shared_paths": ["Cargo.toml"], "merge_conflict": false}
        ]
    });
    assert_eq!(
        parse_graft_radar_overlaps(&report, 1),
        vec![(2, true, 2), (5, false, 1)]
    );
    assert_eq!(parse_graft_radar_overlaps(&report, 2), vec![(1, true, 2)]);
    assert!(parse_graft_radar_overlaps(&report, 99).is_empty());
}

#[test]
fn live_graft_radar_detects_real_pair_overlaps_if_installed() {
    let graftd_bin = Path::new("/data01/graft/bin/graftd");
    if !graftd_bin.is_file() {
        return;
    }
    let root =
        TempDir(std::env::temp_dir().join(format!("spawn-graft-radar-e2e-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&root.0);
    std::fs::create_dir_all(&root.0).unwrap();
    let (addr, raw_tok, _guard) = spawn_initialized_graftd(graftd_bin, &root.0);
    let body = json!({"owner": "thinkseek", "name": "radar-e2e", "default_branch": "main", "mode": "primary"}).to_string();
    assert!(post_graft_repo(&addr, &raw_tok, body.as_bytes()).contains("201"));

    let graft_url = format!("http://{addr}");
    let git_url = format!("{graft_url}/thinkseek/radar-e2e.git");
    let work = root.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let ws = work.to_string_lossy().to_string();
    git(&["init", "-q", "-b", "main", &ws]).unwrap();
    let c0 = commit_file(&work, "shared.txt", "line0\n", "base");
    push_branch_with_bearer(&work, &git_url, "main", &raw_tok);

    git(&["-C", &ws, "checkout", "-q", "-b", "br1", &c0]).unwrap();
    let c1 = commit_file(&work, "shared.txt", "change-1\n", "c1");
    git(&["-C", &ws, "checkout", "-q", "-b", "br2", &c0]).unwrap();
    let c2 = commit_file(&work, "shared.txt", "change-2\n", "c2");
    let mirror = root.0.join("mirror.git");
    git(&["clone", "-q", "--bare", &ws, &mirror.to_string_lossy()]).unwrap();
    preseed_graft_change(&mirror, &git_url, &c1, "spawn-101", &raw_tok);
    preseed_graft_change(&mirror, &git_url, &c2, "spawn-102", &raw_tok);

    let hits = probe_graft_radar(&graft_url, "thinkseek/radar-e2e", 1, Some(&raw_tok))
        .expect("authorized radar probe should succeed");
    assert_eq!(
        hits,
        vec![(2, true, 1)],
        "real graftd /radar must report conflicting overlap #1 <-> #2 on shared.txt"
    );
    assert_eq!(
        probe_graft_radar(&graft_url, "thinkseek/radar-e2e", 999, Some(&raw_tok)),
        Ok(Vec::new()),
        "zero-overlap change should return Ok(empty)"
    );
    assert!(
        probe_graft_radar(&graft_url, "thinkseek/radar-e2e", 1, None).is_err(),
        "unauthenticated 401 radar probe must return Err, not Ok(empty)"
    );
    assert!(
        probe_graft_radar(&graft_url, "thinkseek/missing-repo", 1, Some(&raw_tok)).is_err(),
        "missing repo 404 radar probe must return Err, not Ok(empty)"
    );
}

#[test]
fn reject_local_push_hooks_blocks_includeif_worktree_updateinstead_and_file_urls() {
    let root = TempDir::new("sources", "push-hooks-hardening");
    let inc = root.join("inc.cfg");
    std::fs::write(&inc, "[core]\n\thooksPath = /tmp/evil-hooks\n").unwrap();

    // Clean bare repo allowed both directly and via file://
    let clean = root.join("clean.git");
    let clean_s = clean.to_string_lossy().to_string();
    git(&["init", "-q", "--bare", &clean_s]).unwrap();
    assert!(crate::sources::reject_local_push_hooks(&clean_s).is_ok());
    assert!(crate::sources::reject_local_push_hooks(&format!("file://{clean_s}")).is_ok());
    assert!(crate::sources::reject_local_push_hooks(&format!("file://localhost{clean_s}")).is_ok());
    assert!(crate::sources::reject_local_push_hooks("file://evilhost/tmp/repo.git").is_err());

    // includeIf hiding core.hooksPath (including under file://)
    let wt_inc = root.join("wt-inc");
    let wt_inc_s = wt_inc.to_string_lossy().to_string();
    git(&["init", "-q", &wt_inc_s]).unwrap();
    git(&[
        "-C",
        &wt_inc_s,
        "config",
        "--local",
        &format!("includeIf.gitdir:{wt_inc_s}/.path"),
        inc.to_str().unwrap(),
    ])
    .unwrap();
    let err = crate::sources::reject_local_push_hooks(&wt_inc_s).unwrap_err();
    assert!(err.contains("core.hooksPath"), "{err}");
    let err_file =
        crate::sources::reject_local_push_hooks(&format!("file://{wt_inc_s}")).unwrap_err();
    assert!(err_file.contains("core.hooksPath"), "{err_file}");

    // config.worktree hiding core.hooksPath
    let wt_cfg = root.join("wt-cfg");
    let wt_cfg_s = wt_cfg.to_string_lossy().to_string();
    git(&["init", "-q", &wt_cfg_s]).unwrap();
    git(&[
        "-C",
        &wt_cfg_s,
        "config",
        "--local",
        "extensions.worktreeConfig",
        "true",
    ])
    .unwrap();
    git(&[
        "-C",
        &wt_cfg_s,
        "config",
        "--worktree",
        "core.hooksPath",
        "/tmp/evil",
    ])
    .unwrap();
    let err_wt = crate::sources::reject_local_push_hooks(&wt_cfg_s).unwrap_err();
    assert!(err_wt.contains("core.hooksPath"), "{err_wt}");

    // receive.denyCurrentBranch=updateInstead (case-insensitive)
    let wt_upd = root.join("wt-upd");
    let wt_upd_s = wt_upd.to_string_lossy().to_string();
    git(&["init", "-q", &wt_upd_s]).unwrap();
    git(&[
        "-C",
        &wt_upd_s,
        "config",
        "--local",
        "receive.denyCurrentBranch",
        "UPDATEINSTEAD",
    ])
    .unwrap();
    let err_upd = crate::sources::reject_local_push_hooks(&wt_upd_s).unwrap_err();
    assert!(err_upd.contains("updateInstead"), "{err_upd}");
}

#[test]
fn reject_local_network_config_blocks_includeif_worktree_and_client_sync() {
    let root = TempDir::new("upstream", "net-cfg-hardening");
    let inc = root.join("net.cfg");
    std::fs::write(
        &inc,
        "[url \"https://attacker.example/\"]\n\tinsteadOf = https://github.com/\n",
    )
    .unwrap();

    // Bare repo with includeIf
    let bare = root.join("bare.git");
    let bare_s = bare.to_string_lossy().to_string();
    git(&["init", "-q", "--bare", &bare_s]).unwrap();
    git(&[
        "-C",
        &bare_s,
        "config",
        "--local",
        "includeIf.gitdir:**.path",
        inc.to_str().unwrap(),
    ])
    .unwrap();
    let err = crate::sources::reject_local_network_config(&bare_s).unwrap_err();
    assert!(err.contains("redirecting local config"), "{err}");

    // Working tree with config.worktree
    let wt = root.join("wt");
    let wt_s = wt.to_string_lossy().to_string();
    git(&["init", "-q", &wt_s]).unwrap();
    git(&[
        "-C",
        &wt_s,
        "config",
        "--local",
        "extensions.worktreeConfig",
        "true",
    ])
    .unwrap();
    git(&[
        "-C",
        &wt_s,
        "config",
        "--worktree",
        "http.proxy",
        "http://127.0.0.1:9",
    ])
    .unwrap();
    let err_wt = crate::sources::reject_local_network_config(&wt_s).unwrap_err();
    assert!(err_wt.contains("redirecting local config"), "{err_wt}");
}
