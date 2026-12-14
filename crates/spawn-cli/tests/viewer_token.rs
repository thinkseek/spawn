//! Subprocess CLI contracts for `spawn serve viewer-token`: deterministic `sv1`
//! emission, `--ttl` upper-bound rejection, credential-file permissions, help,
//! and zero leakage of `SPAWN_SERVE_TOKEN`.

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

const MASTER: &str = "cli-master-secret-do-not-leak-9f8e7d";

fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .output()
        .expect("spawn")
}

fn assert_clean_stderr(stderr: &str) {
    assert!(!stderr.contains(MASTER), "master secret leaked");
    for line in stderr.lines().filter(|l| !l.trim().is_empty()) {
        assert!(
            cfg!(not(target_os = "linux"))
                && line.starts_with("spawn: not dumpable is a Linux setting;"),
            "unexpected stderr: {line:?}"
        );
    }
}

#[test]
fn viewer_token_cli_emits_tokens_enforces_cred_mode_rejects_bad_flags_and_prints_help() {
    for args in [
        &["serve", "viewer-token"][..],
        &["serve", "viewer-token", "--ttl", "30m"],
    ] {
        let out = run(args, &[("SPAWN_SERVE_TOKEN", MASTER)]);
        let (so, se) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert_eq!(out.status.code(), Some(0), "{se}");
        assert_clean_stderr(&se);
        let p: Vec<_> = so.trim().split('.').collect();
        assert!(
            p.len() == 3
                && p[0] == "sv1"
                && p[1].parse::<u64>().is_ok_and(|e| e > 0)
                && !p[2].is_empty()
                && !so.contains(MASTER),
            "bad token: {so:?}"
        );
    }

    let dir = std::env::temp_dir().join(format!("spawn-viewer-cred-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cred = dir.join("spawn-serve.token");
    std::fs::write(&cred, format!("{MASTER}\n")).unwrap();
    std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ds = dir.to_str().unwrap();
    let ok = run(
        &["serve", "viewer-token", "--ttl", "24h"],
        &[("CREDENTIALS_DIRECTORY", ds)],
    );
    let (so, se) = (
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr),
    );
    assert!(ok.status.code() == Some(0) && so.trim().starts_with("sv1.") && !so.contains(MASTER));
    assert_clean_stderr(&se);

    std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o644)).unwrap();
    let bad_mode = run(&["serve", "viewer-token"], &[("CREDENTIALS_DIRECTORY", ds)]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        bad_mode.status.code() == Some(78)
            && bad_mode.stdout.is_empty()
            && !String::from_utf8_lossy(&bad_mode.stderr).contains(MASTER)
    );
}

#[test]
fn viewer_token_cli_rejects_bad_flags_and_prints_help() {
    let m_env = [("SPAWN_SERVE_TOKEN", MASTER)];
    for (args, env, secret) in [
        (
            &["serve", "viewer-token", "--ttl", "25h"][..],
            &m_env[..],
            MASTER,
        ),
        (
            &["serve", "viewer-token", "--ttl", "24h1s"],
            &m_env[..],
            MASTER,
        ),
        (
            &["serve", "viewer-token", "--ttl", "0s"],
            &m_env[..],
            MASTER,
        ),
        (
            &["serve", "viewer-token", "--ttl", "bogus"],
            &m_env[..],
            MASTER,
        ),
        (
            &["serve", "viewer-token", "--unknown", "1"],
            &m_env[..],
            MASTER,
        ),
        (&["serve", "viewer-token"], &[][..], MASTER),
        (
            &["serve", "viewer-token"],
            &[("SPAWN_SERVE_TOKEN", "bad secret with space")][..],
            "bad secret with space",
        ),
    ] {
        let out = run(args, env);
        assert!(
            out.status.code() != Some(0)
                && out.stdout.is_empty()
                && !String::from_utf8_lossy(&out.stderr).contains(secret),
            "{args:?}"
        );
    }

    for args in [
        &["serve", "--help"][..],
        &["serve", "viewer-token", "--help"],
    ] {
        let out = run(args, &[]);
        let (so, se) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            out.status.code() == Some(0)
                && so.contains("spawn serve viewer-token [--ttl <duration>]"),
            "{so}"
        );
        assert_clean_stderr(&se);
    }
}
