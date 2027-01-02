//! Phase-16 executable `.intent` spec-net oracle tests for production invariants:
//! controller-git-askpass-upstream-config-and-receive-pack-hooks,
//! backup-r2-curl-utf8-shard-and-sync-dir-durability, and
//! fleet-rollout-loopback-https-and-sync-node-redaction.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real production git/curl/sync-dir behavior, fleet scripts, and source contracts.

#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use intent_spec_net::{
    assert_absent_all, assert_contains_all, assert_new_specs_reject_mutations, assert_rule_map,
    read_normalized, repo_root, verify_new_specs,
};

#[path = "../src/backup/sync_dir.rs"]
mod sync_dir;

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

fn stream_sha256(
    path: &Path,
    mut copy: Option<&mut File>,
    limit: Option<u64>,
) -> std::io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let max_read = limit.map_or(buf.len(), |l| {
            usize::try_from(l.saturating_sub(total).min(buf.len() as u64)).unwrap_or(buf.len())
        });
        if max_read == 0 {
            break;
        }
        let n = file.read(&mut buf[..max_read])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        if let Some(dst) = copy.as_deref_mut() {
            dst.write_all(&buf[..n])?;
        }
        total += n as u64;
    }
    Ok((hex(&hasher.finalize()), total))
}

const NEW_SPECS: [(&str, &str); 3] = [
    (
        "spec/intent/controller-git-askpass-upstream-config-and-receive-pack-hooks.intent",
        "controller-git-askpass-upstream-config-and-receive-pack-hooks",
    ),
    (
        "spec/intent/backup-r2-curl-utf8-shard-and-sync-dir-durability.intent",
        "backup-r2-curl-utf8-shard-and-sync-dir-durability",
    ),
    (
        "spec/intent/fleet-rollout-loopback-https-and-sync-node-redaction.intent",
        "fleet-rollout-loopback-https-and-sync-node-redaction",
    ),
];
#[rustfmt::skip]
const GIT_HOLDS: &[&[&str]] = &[
    &["p_controller_git_unit", "p_controller_git_source", "p_behavioral_oracle"],
    &["p_push_hooks_unit", "p_push_hooks_source", "p_behavioral_oracle"],
    &["p_upstream_config_unit", "p_upstream_config_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const GIT_MUST_NOT: &[&[&str]] = &[
    &["c_askpass_env_bypass"],
    &["c_receive_pack_hook_bypass"],
    &["c_upstream_local_config_bypass"],
];
#[rustfmt::skip]
const BACKUP_HOLDS: &[&[&str]] = &[
    &["p_curl_config_unit", "p_source_contract", "p_behavioral_oracle"],
    &["p_r2_curl_unit", "p_r2_signed_unit", "p_source_contract", "p_behavioral_oracle"],
    &["p_store_shard_unit", "p_sync_dir_symlink_unit", "p_sync_dir_utf8_unit", "p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const BACKUP_MUST_NOT: &[&[&str]] = &[
    &["c_curl_injection_bypass"],
    &["c_utf8_shard_bypass"],
    &["c_sync_dir_part_bypass"],
];
#[rustfmt::skip]
const FLEET_HOLDS: &[&[&str]] = &[
    &["p_rollout_source", "p_rollout_behavior", "p_behavioral_oracle"],
    &["p_sync_node_source", "p_rollout_behavior", "p_behavioral_oracle"],
    &["p_sync_node_source", "p_rollout_source", "p_script_test_source", "p_rollout_behavior", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const FLEET_MUST_NOT: &[&[&str]] = &[
    &["c_loopback_spoof_bypass"],
    &["c_token_leak_bypass"],
    &["c_curl_flag_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/controller-git-askpass-upstream-config-and-receive-pack-hooks.intent" => (GIT_HOLDS, GIT_MUST_NOT),
        "spec/intent/backup-r2-curl-utf8-shard-and-sync-dir-durability.intent" => (BACKUP_HOLDS, BACKUP_MUST_NOT),
        "spec/intent/fleet-rollout-loopback-https-and-sync-node-redaction.intent" => (FLEET_HOLDS, FLEET_MUST_NOT),
        other => panic!("unexpected spec {other}"),
    }
}
#[test]
fn phase16_new_specs_verify_and_anchor_every_rule() {
    verify_new_specs(&NEW_SPECS, |label, node| {
        let (holds, must_nots) = witness_maps(label);
        assert_rule_map(label, node, holds, must_nots);
    });
}

#[test]
fn phase16_specs_reject_adversarial_mutations_for_every_witness() {
    assert_new_specs_reject_mutations(&NEW_SPECS);
}

fn scratch_dir(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("spawn-specnet16-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create scratch dir");
    path
}
fn run_git(
    args: &[&str],
    envs: &[(String, String)],
    removes: &[&str],
    stdin: Option<&str>,
) -> Output {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    for (key, value) in envs {
        cmd.env(key, value);
    }
    for key in removes {
        cmd.env_remove(key);
    }
    let mut child = cmd.spawn().expect("spawn git");
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input.as_bytes()).expect("write git stdin");
    }
    child.wait_with_output().expect("wait git")
}
fn init_git_repo(path: &Path) {
    fs::create_dir_all(path).expect("repo dir");
    let out = run_git(
        &["init", "-q", path.to_str().expect("utf8 path")],
        &[],
        &[],
        None,
    );
    assert!(
        out.status.success(),
        "git init: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
fn commit_file(repo: &Path, name: &str, body: &str) -> String {
    let path = repo.join(name);
    fs::write(&path, body).expect("write file");
    let repo_s = repo.to_str().expect("utf8 repo");
    for args in [
        vec![
            "-C",
            repo_s,
            "config",
            "user.email",
            "specnet@example.invalid",
        ],
        vec!["-C", repo_s, "config", "user.name", "Spec Net"],
        vec!["-C", repo_s, "add", name],
        vec!["-C", repo_s, "commit", "-qm", "seed"],
    ] {
        let out = run_git(&args, &[], &[], None);
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = run_git(&["-C", repo_s, "rev-parse", "HEAD"], &[], &[], None);
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
fn write_executable(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}
// ===========================================================================
// Spec 47: Controller git askpass, upstream config redirects, receive hooks
// ===========================================================================
fn git_pre_push_hook_probe(base: &Path, repo: &Path, target: &Path) {
    let repo_s = repo.to_str().expect("utf8 repo");
    let target_s = target.to_str().expect("utf8 target");
    let marker = base.join("hook-ran");
    let pre_push = repo.join(".git/hooks/pre-push");
    write_executable(
        &pre_push,
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    );
    let head = commit_file(repo, "a.txt", "seed\n");
    let refspec = format!("{head}:refs/heads/main");
    let no_verify = run_git(
        &[
            "-C",
            repo_s,
            "push",
            "--no-verify",
            "-q",
            target_s,
            &refspec,
        ],
        &[],
        &[],
        None,
    );
    assert!(
        no_verify.status.success(),
        "{}",
        String::from_utf8_lossy(&no_verify.stderr)
    );
    assert!(
        !marker.exists(),
        "--no-verify must skip sender pre-push hooks"
    );
    let plain = run_git(
        &[
            "-C",
            repo_s,
            "push",
            "-q",
            target_s,
            &format!("{head}:refs/heads/other"),
        ],
        &[],
        &[],
        None,
    );
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(
        marker.exists(),
        "a plain push runs the sender pre-push hook"
    );
}
fn git_askpass_isolation_probe(base: &Path, repo: &Path) {
    let repo_s = repo.to_str().expect("utf8 repo");
    let ask_marker = base.join("askpass-ran");
    let helper = base.join("askpass.sh");
    write_executable(
        &helper,
        &format!(
            "#!/bin/sh\ntouch '{}'\necho username=u\necho password=p\n",
            ask_marker.display()
        ),
    );
    assert!(
        run_git(
            &[
                "-C",
                repo_s,
                "config",
                "core.askPass",
                helper.to_str().unwrap()
            ],
            &[],
            &[],
            None,
        )
        .status
        .success()
    );
    let isolated = run_git(
        &[
            "-C",
            repo_s,
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.askPass=",
            "-c",
            "core.sshCommand=ssh",
            "-c",
            "credential.helper=",
            "credential",
            "fill",
        ],
        &[],
        &[
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
        ],
        Some("protocol=https\nhost=example.com\n\n"),
    );
    assert!(
        !isolated.status.success(),
        "isolated credential fill must refuse"
    );
    assert!(
        !ask_marker.exists(),
        "controller git flags must neutralize repo askPass"
    );
    let injection = run_git(
        &["-C", repo_s, "credential", "fill"],
        &[],
        &[],
        Some("protocol=https\nhost=example.com\n\n"),
    );
    assert!(injection.status.success());
    assert!(
        ask_marker.exists(),
        "unprotected repo askPass is the attack shape we neutralize"
    );
}
fn git_local_config_probe(base: &Path, target: &Path) {
    let target_s = target.to_str().expect("utf8 target");
    let regexp = "^(url|http|include)\\.";
    let clean = run_git(
        &[
            "--git-dir",
            target_s,
            "config",
            "--local",
            "--get-regexp",
            regexp,
        ],
        &[],
        &[],
        None,
    );
    assert_eq!(
        clean.status.code(),
        Some(1),
        "clean repo has no redirect config"
    );
    let extra_cfg = base.join("extra.cfg");
    fs::write(&extra_cfg, "[http]\n\tproxy = http://127.0.0.1:9\n").expect("extra cfg");
    for (key, value) in [
        (
            "url.https://attacker.example/.insteadOf",
            "https://graft.example/",
        ),
        ("http.proxy", "http://127.0.0.1:9"),
        ("include.path", extra_cfg.to_str().unwrap()),
    ] {
        let set = run_git(
            &["--git-dir", target_s, "config", "--local", key, value],
            &[],
            &[],
            None,
        );
        assert!(set.status.success());
        let found = run_git(
            &[
                "--git-dir",
                target_s,
                "config",
                "--local",
                "--get-regexp",
                regexp,
            ],
            &[],
            &[],
            None,
        );
        assert_eq!(found.status.code(), Some(0), "{key} must be detected");
        let stdout = String::from_utf8_lossy(&found.stdout).to_lowercase();
        assert!(stdout.contains(&key.to_lowercase()), "{key}: {stdout}");
        assert!(
            run_git(
                &["--git-dir", target_s, "config", "--local", "--unset", key],
                &[],
                &[],
                None
            )
            .status
            .success()
        );
    }
}
#[test]
fn controller_git_askpass_and_upstream_config_behavior_oracle() {
    let root = scratch_dir("git-behavior");
    let base = root.as_path();
    let repo = base.join("repo");
    init_git_repo(&repo);
    let target = base.join("target.git");
    fs::create_dir_all(&target).expect("bare dir");
    assert!(
        run_git(
            &[
                "init",
                "-q",
                "--bare",
                target.to_str().expect("utf8 target")
            ],
            &[],
            &[],
            None,
        )
        .status
        .success()
    );
    git_pre_push_hook_probe(base, &repo, &target);
    git_askpass_isolation_probe(base, &repo);
    git_local_config_probe(base, &target);
    let _ = fs::remove_dir_all(&root);
}
#[rustfmt::skip]
fn assert_controller_git_source(root: &Path) {
    let rel = "crates/spawn-cli/src/sources.rs";
    let src = read_normalized(root, rel);
    assert_contains_all(&src, rel, &[
        r#"let mut command = spawn_host::git_command(program); command .args([ "-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "core.askPass=", "-c", "core.sshCommand=ssh", "-c", "credential.helper=", ]) .env("GIT_ALLOW_PROTOCOL", ALLOWED_PROTOCOLS) .env("GIT_PROTOCOL_FROM_USER", "0") .env("GIT_CONFIG_GLOBAL", "/dev/null") .env("GIT_CONFIG_NOSYSTEM", "1") .env("GIT_TERMINAL_PROMPT", "0") .env_remove("GIT_ASKPASS") .env_remove("SSH_ASKPASS") .env_remove("GIT_CONFIG_COUNT") .env_remove("GIT_CONFIG_PARAMETERS") .env_remove("GIT_DIR") .env_remove("GIT_WORK_TREE") .env_remove("GIT_INDEX_FILE") .stdin(Stdio::null());"#,
        r#"pub(crate) fn reject_local_network_config(dir: &str) -> Result<(), String> { let out = controller_git() .args(["-C", dir, "config", "--includes"]) .args(["--get-regexp", r"^(url|http|include|includeif)\."])"#,
        r#"Some(0) => Err(format!( "refusing network git with redirecting local config: {}", why(&out.stdout) )), _ => Err(format!("cannot verify local config: {}", why(&out.stderr))),"#,
        r"pub(crate) fn reject_local_push_hooks(source: &str) -> Result<(), String> { let Some(target) = local_push_target(source)? else { return Ok(()); };",
        r#"&["--show-scope", "--get-all", "core.hooksPath"], |l| !l.starts_with("command\t"), "local core.hooksPath set","#,
        r#"&["--get-all", "receive.denyCurrentBranch"], |l| l.trim().eq_ignore_ascii_case("updateinstead"), "receive.denyCurrentBranch=updateInstead","#,
        r#"let git_dir = run(&["-C", target, "rev-parse", "--git-common-dir"])?;"#,
        r#"let hooks = Path::new(target).join(common.trim()).join("hooks");"#,
        r#"if name.to_string_lossy().ends_with(".sample") { continue; }"#,
        r#"if meta.is_file() && meta.permissions().mode() & 0o111 != 0 { return Err(format!( "refusing to push into {source}: executable hook {}", name.to_string_lossy() )); }"#,
    ]);
    let rel = "crates/spawn-cli/src/push.rs";
    let push = read_normalized(root, rel);
    assert_contains_all(&push, rel, &[
        r#"if let Err(error) = crate::sources::reject_local_push_hooks(source) { return Ok(Pushed::Rejected(error)); } let mut command = crate::sources::controller_git(); command .arg("--git-dir") .arg(mirror) .args(["push", "--no-verify", "--porcelain"])"#,
    ]);
    let rel = "crates/spawn-cli/src/missions.rs";
    let missions = read_normalized(root, rel);
    assert_contains_all(&missions, rel, &[
        r#"crate::sources::reject_local_push_hooks(source)?; if in_repo { crate::sources::reject_local_network_config(repo)?; let refspec = format!("{commit}:{reference}"); let pushed = crate::sources::controller_git() .args([ "-c", "core.hooksPath=/dev/null", "-C", repo, "push", "--quiet", "--", source, &refspec, ])"#,
    ]);
    let rel = "crates/spawn-cli/src/integrate/upstream.rs";
    let upstream = read_normalized(root, rel);
    assert_contains_all(&upstream, rel, &[
        r"fn reject_local_network_config(dir: &str) -> Result<(), String> { crate::sources::reject_local_network_config(dir) }",
        r"fn git_in_with_bearer(dir: &str, args: &[&str], token: Option<&str>) -> Result<String, String> { reject_local_network_config(dir)?; let mut cmd = crate::sources::controller_git();",
        r#"if is_loopback { cmd.args(["-c", "http.proxy="]) .env("GIT_ALLOW_PROTOCOL", "file:https:ssh:http") .env_remove("http_proxy")"#,
        r#""push", "--no-verify", "--quiet", "--", remote_url, &spec"#,
        r#""push", "--no-verify", "--quiet", "--force", "--", source, &format!("{staged}:{stage_ref}"),"#,
        r#""push", "--no-verify", "-o", &opt_title, "-o", &opt_cid, "-o", "agent=spawn-integrate","#,
    ]);
}
#[rustfmt::skip]
fn assert_controller_git_refusal(root: &Path) {
    let rel = "crates/spawn-cli/src/sources.rs";
    let src = read_normalized(root, rel);
    assert_absent_all(&src, rel, &[
        r#"let mut command = spawn_host::git_command(program); command .args([ "-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "core.sshCommand=ssh","#,
        r#".env_remove("GIT_CONFIG_COUNT") .env_remove("GIT_CONFIG_PARAMETERS") .stdin(Stdio::null());"#,
    ]);
    let rel = "crates/spawn-cli/src/push.rs";
    assert_absent_all(&read_normalized(root, rel), rel, &[
        r"if let Err(error) = crate::sources::reject_local_push_hooks(source) { return Ok(Pushed::Done); }",
        r#".args(["push", "--porcelain"])"#,
    ]);
    let rel = "crates/spawn-cli/src/missions.rs";
    assert_absent_all(&read_normalized(root, rel), rel, &[
        r"fn materialize_in_source( source: &str, repo: &str, commit: &str, reference: &str, in_repo: bool, ) -> Result<(), String> { if in_repo {",
    ]);
    let rel = "crates/spawn-cli/src/integrate/upstream.rs";
    let upstream = read_normalized(root, rel);
    assert_absent_all(&upstream, rel, &[
        r"fn git_in_with_bearer(dir: &str, args: &[&str], token: Option<&str>) -> Result<String, String> { let mut cmd = crate::sources::controller_git();",
        r#"let mut cmd = Command::new("git"); cmd.arg("--git-dir").arg(dir).args(args)"#,
        r#""push", "--quiet", "--", remote_url, &spec"#,
        r#""push", "--quiet", &lease, "--", git_url, &spec"#,
    ]);
}
fn assert_controller_git_source_contract(root: &Path) {
    assert_controller_git_source(root);
    assert_controller_git_refusal(root);
}
#[rustfmt::skip]
#[test]
fn controller_git_and_upstream_source_contract() { assert_controller_git_source_contract(&repo_root()); }
#[rustfmt::skip]
#[test]
fn controller_git_and_upstream_refusal_contract() {
    let root = repo_root();
    assert_controller_git_source_contract(&root);
    let src = read_normalized(&root, "crates/spawn-cli/src/sources.rs");
    assert!(src.contains(r"core.askPass="));
    assert!(src.contains(r#"env_remove("GIT_ASKPASS")"#));
    assert!(src.contains(r#"env_remove("SSH_ASKPASS")"#));
    let upstream = read_normalized(&root, "crates/spawn-cli/src/integrate/upstream.rs");
    assert!(src.contains(r"refusing network git with redirecting local config"));
    assert!(upstream.contains(r"reject_local_network_config(dir)?;"));
    let hook_guard = read_normalized(&root, "crates/spawn-cli/src/sources.rs");
    assert!(hook_guard.contains(r"local core.hooksPath set"));
    assert!(hook_guard.contains(r"refusing to push into {source}: executable hook"));
}
// ===========================================================================
// Spec 48: Backup R2/S3 curl guards, UTF-8 shards, sync-dir durability
// ===========================================================================
#[test]
fn backup_r2_curl_and_sync_dir_behavior_oracle() {
    use std::os::unix::ffi::OsStringExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let root = scratch_dir("sync-dir-behavior");
    let stale = root.join(".backup-sync-manifest.json.part");
    fs::write(&stale, b"stale").expect("stale part");
    sync_dir::write_local(&root, b"fresh-manifest").expect("replace stale part");
    let manifest = root.join(".backup-sync-manifest.json");
    assert_eq!(fs::read(&manifest).expect("manifest"), b"fresh-manifest");
    assert!(!stale.exists(), "stale part must be renamed away");
    assert_eq!(
        fs::symlink_metadata(&manifest)
            .expect("manifest meta")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "sync manifest must stay private 0600"
    );
    let symlink_root = root.join("symlink");
    fs::create_dir_all(&symlink_root).expect("symlink root");
    let victim = symlink_root.join("victim");
    fs::write(&victim, b"keep").expect("victim");
    std::os::unix::fs::symlink(
        &victim,
        symlink_root.join(".backup-sync-manifest.json.part"),
    )
    .expect("symlink part");
    assert!(sync_dir::write_local(&symlink_root, b"evil").is_err());
    assert_eq!(fs::read(&victim).expect("victim"), b"keep");
    assert!(!symlink_root.join(".backup-sync-manifest.json").exists());
    let dir_part_root = root.join("dir-part");
    fs::create_dir_all(dir_part_root.join(".backup-sync-manifest.json.part")).expect("dir part");
    let err = sync_dir::write_local(&dir_part_root, b"x").unwrap_err();
    assert!(err.contains("refusing non-file part"), "{err}");
    let notes = root.join("notes");
    let ws = root.join("ws");
    let staging = root.join("stage");
    fs::create_dir_all(&notes).expect("notes");
    fs::create_dir_all(&ws).expect("ws");
    fs::write(notes.join("ok.md"), b"ok").expect("ok note");
    let bad_name = std::ffi::OsString::from_vec(b"bad\xff.md".to_vec());
    fs::write(notes.join(&bad_name), b"bad").expect("bad note");
    let tool = root.join("scan.py");
    fs::write(&tool, "import sys\nprint('files: 1')\nsys.exit(0)\n").expect("scan tool");
    let tool_s = tool.display().to_string();
    let part = sync_dir::take(&sync_dir::Run {
        dir: &notes,
        stage: &staging,
        full: true,
        base: None,
        root: &ws,
        scan: &tool_s,
    });
    assert_eq!(
        sync_dir::DEFAULT_SCAN,
        "/usr/local/lib/spawn/redact/secret-scan-files.py"
    );
    assert_eq!(part.manifest["kind"], "full");
    assert_eq!(part.record["files"].as_u64(), Some(1));
    let skipped = part.record["skipped"].to_string();
    assert!(skipped.contains("not UTF-8"), "{skipped}");
    let skipped_entries = part.record["skipped"].as_array().expect("skipped array");
    assert_eq!(skipped_entries.len(), 1, "{skipped}");
    let _ = fs::remove_dir_all(&root);
}
#[rustfmt::skip]
fn assert_backup_source(root: &Path) {
    let rel = "crates/spawn-cli/src/config.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r#"pub(crate) fn curl_config_quoted(label: &str, value: &str) -> Result<String, String> { if value.contains(['\r', '\n', '\0']) { return Err(format!("{label} must not contain CR, LF, or NUL")); }"#,
        r#"for ch in value.chars() { if ch == '\\' || ch == '"' { out.push('\\'); } out.push(ch); } out.push('"'); Ok(out) }"#,
        r#"pub(crate) fn is_loopback_http(url: &str) -> bool { let Some(rest) = url.strip_prefix("http://") else { return false; }; let authority = rest.split(['/', '?', '#']).next().unwrap_or(""); let hostport = authority.rsplit('@').next().unwrap_or("");"#,
        r#"matches!( host.to_ascii_lowercase().as_str(), "127.0.0.1" | "localhost" | "::1" ) }"#,
        r#"pub(crate) fn curl_proto_for(url: &str) -> Result<&'static str, String> { if url.starts_with("https://") { return Ok("=https"); } if url.starts_with("http://") && is_loopback_http(url) { return Ok("=https,http"); } Err("curl URL must use https:// (plaintext http only on loopback)".to_string()) }"#,
        r#"let noproxy = if is_loopback_http(target.endpoint) { "noproxy = \"*\"\n" } else { "" };"#,
        r#"curl_config_quoted("S3 url", &url)?, curl_config_quoted("S3 Host header", &format!("Host: {}", target.host))?,"#,
        r#"Command::new("curl") .args([ "-q", "--proto", proto, "--proto-redir", "=https", "--max-redirs", "0", "--config", "-", ])"#,
    ]);
    let rel = "crates/spawn-cli/src/backup.rs";
    let backup = read_normalized(root, rel);
    assert_contains_all(&backup, rel, &[
        r"now: u64, ) -> Result<String, String> { let r2 = &settings.r2; curl_proto_for(&r2.endpoint)?;",
        r#"curl_config_quoted("R2 url", &url)?, curl_config_quoted("R2 output", &body_file.display().to_string())?, curl_config_quoted("R2 dump-header", &headers_file.display().to_string())?,"#,
        r#"let _ = writeln!( cfg, "header = {}", curl_config_quoted("R2 header", &format!("{name}: {value}"))? );"#,
        r#"fn upload_option(file: &Path) -> Result<String, String> { Ok(format!( "upload-file = {}\n", curl_config_quoted("R2 upload-file", &file.display().to_string())? )) }"#,
        r#"let proto = curl_proto_for(&settings.r2.endpoint)?; let config = curl_config(settings, req, body_file, headers_file, now)?; let mut child = Command::new("curl") .args([ "-q", "--proto", proto, "--proto-redir", "=https", "--max-redirs", "0", "--config", "-", ])"#,
    ]);
    let rel = "crates/spawn-cli/src/raw_archive.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r#"let noproxy = if is_loopback_http(&self.endpoint) { "noproxy = \"*\"\n" } else { "" };"#,
        r#"for (k, v) in headers { let _ = writeln!(cfg, "header = {}", curl_config_quoted("S3 header", &format!("{k}: {v}"))?); }"#,
        r#"Command::new("curl").args(["-q", "--proto", proto, "--proto-redir", "=https", "--max-redirs", "0", "--config", "-"])"#,
    ]);
    let rel = "crates/spawn-cli/src/backup/store.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r#"pub(crate) fn segment(&self, name: &str) -> String { let shard: String = name.chars().take(2).collect(); format!("{}{}/segments/{shard}/{name}", self.prefix, self.area) }"#,
    ]);
    let rel = "crates/spawn-cli/src/backup/sync_dir.rs";
    let sync = read_normalized(root, rel);
    assert_contains_all(&sync, rel, &[
        r#"match fs::symlink_metadata(&part) { Ok(meta) if !meta.file_type().is_file() => { return Err(format!("{}: refusing non-file part", part.display())); } Ok(_) => fs::remove_file(&part).map_err(|e| format!("{}: {e}", part.display()))?, Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} Err(e) => return Err(format!("{}: {e}", part.display())), }"#,
        r"let flags = (OFlags::NOFOLLOW | OFlags::CLOEXEC).bits().cast_signed(); let mut file = fs::OpenOptions::new() .write(true) .create_new(true) .mode(0o600) .custom_flags(flags) .open(&part)",
        r"file.set_permissions(fs::Permissions::from_mode(0o600))?; file.write_all(bytes)?; file.sync_all()",
        r"write .and_then(|()| fs::rename(&part, &path)) .and_then(|()| File::open(root)?.sync_all())",
        r#"let Some(text) = entry_name.to_str() else { skipped.push(format!("skipped {} (not UTF-8)", inner.display())); continue; };"#,
    ]);
    assert!(read_normalized(root, "crates/spawn-cli/src/config.rs").contains("fn curl_config_escaping_and_protocol_guards()"));
    assert!(read_normalized(root, "crates/spawn-cli/src/backup.rs").contains("fn r2_curl_config_rejects_injection_and_unsafe_endpoints()"));
    assert!(read_normalized(root, "crates/spawn-cli/src/backup/store.rs").contains("fn segment_shard_is_utf8_boundary_safe()"));
}
#[rustfmt::skip]
fn assert_backup_refusal(root: &Path) {
    let rel = "crates/spawn-cli/src/config.rs";
    assert_absent_all(&read_normalized(root, rel), rel, &[
        r#"url = \"{}\"\nheader = \"Host: {}\"\n", url.replace('"', "\\\""), target.host"#,
        r#"Command::new("curl") .args(["--config", "-"])"#,
        r#"url.starts_with("http://") && !url.contains("://")"#,
    ]);
    let rel = "crates/spawn-cli/src/backup.rs";
    let backup = read_normalized(root, rel);
    assert_absent_all(&backup, rel, &[
        r"fn curl_config( settings: &Settings, req: &Req<'_>, body_file: &Path, headers_file: &Path, now: u64, ) -> String {",
        r#"fn escape_config(text: &str) -> String { text.replace('\\', "\\\\").replace('"', "\\\"") }"#,
        r#"let _ = writeln!(cfg, "header = \"{name}: {}\"", escape_config(value));"#,
        r#"fn upload_option(file: &Path) -> String { format!( "upload-file = \"{}\"\n", escape_config(&file.display().to_string()) ) }"#,
        r#"Command::new("curl") .args(["--config", "-"])"#,
    ]);
    let rel = "crates/spawn-cli/src/backup/store.rs";
    assert_absent_all(&read_normalized(root, rel), rel, &[
        r"&name[..2.min(name.len())]",
        r"&name[..2]",
    ]);
    let rel = "crates/spawn-cli/src/backup/sync_dir.rs";
    let sync = read_normalized(root, rel);
    assert_absent_all(&sync, rel, &[
        r"fs::write(&part, bytes) .and_then(|()| fs::rename(&part, &path))",
        r"let text = entry_name.to_string_lossy();",
    ]);
    assert!(!sync.contains("escape_config"));
}
fn assert_backup_source_contract(root: &Path) {
    assert_backup_source(root);
    assert_backup_refusal(root);
}
#[rustfmt::skip]
#[test]
fn backup_r2_curl_and_sync_dir_source_contract() { assert_backup_source_contract(&repo_root()); }
#[rustfmt::skip]
#[test]
fn backup_r2_curl_and_sync_dir_refusal_contract() {
    let root = repo_root();
    assert_backup_source_contract(&root);
    let config = read_normalized(&root, "crates/spawn-cli/src/config.rs");
    assert!(config.contains(r"if value.contains(['\r', '\n', '\0'])"));
    assert!(config.contains(r#"Err("curl URL must use https:// (plaintext http only on loopback)".to_string())"#));
    let backup = read_normalized(&root, "crates/spawn-cli/src/backup.rs");
    assert!(backup.contains(r#"curl_config_quoted("R2 upload-file", &file.display().to_string())?"#));
    assert!(backup.contains(r"Ok(cfg) }"));
    let sync = read_normalized(&root, "crates/spawn-cli/src/backup/sync_dir.rs");
    assert!(sync.contains(r#"return Err(format!("{}: refusing non-file part", part.display()));"#));
    assert!(sync.contains(r#"skipped.push(format!("skipped {} (not UTF-8)", inner.display()));"#));
}
// ===========================================================================
// Spec 49: Fleet rollout loopback/HTTPS guards and sync-node redaction
// ===========================================================================
fn run_bash(root: &Path, rel: &str, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg(root.join(rel))
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output()
        .unwrap_or_else(|e| panic!("spawn bash {rel}: {e}"))
}
fn text_of(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
fn fleet_rollout_url_probe(root: &Path, tmp: &Path) {
    let tmp_s = tmp.to_str().expect("utf8 tmp");
    let envs = [("TMPDIR", tmp_s)];
    let tag = "v0.1.1458-7a97bc84";
    for bad in [
        "http://127.0.0.1:80@evil.example/api/features/truth",
        "http://localhost:@evil.example/api/features/truth",
        "http://[::1]@evil.example/api/features/truth",
        "http://127.0.0.1.evil.example/api/features/truth",
        "http://example.com/api/features/truth",
    ] {
        let out = run_bash(
            root,
            "scripts/fleet-rollout.sh",
            &[tag, "--dry-run", "--ssh", "/bin/false", "--truth-url", bad],
            &envs,
        );
        assert_eq!(
            out.status.code(),
            Some(2),
            "{bad}: {}",
            text_of(&out.stderr)
        );
        let err = text_of(&out.stderr);
        assert!(err.contains("must use https://"), "{bad}: {err}");
    }
    let release = run_bash(
        root,
        "scripts/fleet-rollout.sh",
        &[
            tag,
            "--dry-run",
            "--ssh",
            "/bin/false",
            "--release-base-url",
            "http://127.0.0.1:9/x",
        ],
        &envs,
    );
    assert_eq!(
        release.status.code(),
        Some(2),
        "{}",
        text_of(&release.stderr)
    );
    for ok in [
        "http://127.0.0.1:8787/api/features/truth",
        "https://spawn.example/api/features/truth",
    ] {
        let out = run_bash(
            root,
            "scripts/fleet-rollout.sh",
            &[tag, "--dry-run", "--ssh", "/bin/false", "--truth-url", ok],
            &envs,
        );
        assert!(out.status.success(), "{ok}: {}", text_of(&out.stderr));
    }
}
fn fleet_sync_node_url_probe(root: &Path, tmp_s: &str) {
    let envs = [("TMPDIR", tmp_s)];
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    let (a_s, b_s) = (a.as_str(), b.as_str());
    let sha_args = ["--spawn-sha", a_s, "--node-sha", b_s];
    for (artifact, needle) in [
        (
            "http://user:pass@evil.example/a",
            "refusing plaintext http URL (use https): http://<redacted>@evil.example/a",
        ),
        (
            "http://127.0.0.1/a",
            "refusing plaintext http URL (use https): http://127.0.0.1/a",
        ),
        (
            "ftp://user:s3cret@evil.example/a",
            "artifact directory not found: ftp://<redacted>@evil.example/a",
        ),
    ] {
        let mut args = vec![
            "--check",
            sha_args[0],
            sha_args[1],
            sha_args[2],
            sha_args[3],
        ];
        args.extend(["--artifacts", artifact]);
        let out = run_bash(root, "scripts/fleet-sync-node.sh", &args, &envs);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{artifact}: {}",
            text_of(&out.stderr)
        );
        let err = text_of(&out.stderr);
        assert!(err.contains(needle), "{artifact}: {err}");
        assert!(
            !err.contains("user:") && !err.contains("s3cret") && !err.contains("pass@"),
            "{artifact}: {err}"
        );
    }
    let https = run_bash(
        root,
        "scripts/fleet-sync-node.sh",
        &[
            "--check",
            sha_args[0],
            sha_args[1],
            sha_args[2],
            sha_args[3],
            "--artifacts",
            "https://artifacts.example/spawn",
        ],
        &envs,
    );
    assert_eq!(https.status.code(), Some(1));
    assert!(text_of(&https.stderr).contains("URL artifacts need checksums"));
}
#[test]
fn fleet_rollout_loopback_https_and_sync_node_behavior_oracle() {
    let root = repo_root();
    let tmp = scratch_dir("fleet-behavior");
    fleet_rollout_url_probe(&root, &tmp);
    fleet_sync_node_url_probe(&root, tmp.to_str().expect("utf8 tmp"));
    let _ = fs::remove_dir_all(&tmp);
}
#[rustfmt::skip]
fn assert_fleet_source(root: &Path) {
    let rel = "scripts/fleet-rollout.sh";
    let rollout = read_normalized(root, rel);
    assert_contains_all(&rollout, rel, &[
        r#"is_loopback_http() { [[ "$1" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])(:[0-9]{1,5})?(/[^[:space:]]*)?$ ]]; } require_https_url() { local label=$1 url=$2 [[ "$url" == https://* ]] && return 0 [[ "$label" != release-base-url ]] && is_loopback_http "$url" && return 0 die_usage "$label must use https://: $(redact_url "$url")" } require_https_url truth-url "$truth_url" require_https_url home-url "$home_url" require_https_url agents-url "$agents_url" require_https_url release-base-url "$release_base_url""#,
        r#"curl -q -fsSL --proto '=https' --proto-redir '=https' --max-redirs 3 --retry 3 --max-time 600 --speed-limit 32768 --speed-time 60 -o "$stage/spawn-linux-aarch64.tar.gz" "$release_base/$tag/spawn-linux-aarch64.tar.gz""#,
        r#"curl -q -fsSL --proto '=https' --proto-redir '=https' --max-redirs 3 --retry 3 --max-time 120 --speed-limit 32768 --speed-time 60 -o "$stage/SHA256SUMS.aarch64" "$release_base/$tag/SHA256SUMS.aarch64""#,
        r#"tar --no-same-owner --no-same-permissions -xzf "$stage/spawn-linux-aarch64.tar.gz" -C "$rel""#,
        r#"case "$tok" in *\"*|*\\*|*$'\r'*|*$'\n'*) echo "truth alignment: serve token contains unsafe characters" >&2; exit 1 ;; esac"#,
        r#"proto_for() { [[ "$1" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])(:[0-9]{1,5})?(/[^[:space:]]*)?$ ]] && printf '=https,http' || printf '=https'; } curl_get() { local proto extra=(); proto=$(proto_for "$1") [ "$proto" = "=https,http" ] && extra=(--noproxy '*')"#,
        r#"curl -q -sS --proto "$proto" --proto-redir '=https' --max-redirs 3 "${extra[@]+"${extra[@]}"}" --connect-timeout 5 --max-time 15 -K - -o "$body" -w '%{http_code}' "$1""#,
    ]);
    let rel = "scripts/fleet-sync-node.sh";
    let sync = read_normalized(root, rel);
    assert_contains_all(&sync, rel, &[
        r#"is_url() { [[ "$1" == https://* ]]; } reject_plaintext_url() { [[ "$1" != http://* ]] || die "refusing plaintext http URL (use https): $(redact_url "$1")" } shown() { [[ "$1" =~ ^[A-Za-z][A-Za-z0-9+.-]*:// ]] && redact_url "$1" || printf '%s' "$1"; }"#,
        r#"fetch() { reject_plaintext_url "$1" if is_url "$1"; then command -v curl >/dev/null 2>&1 || die "curl is needed to fetch $(shown "$1")" curl -q -fsSL --proto '=https' --proto-redir '=https' --max-redirs 3 --retry 3 --max-time 600 --speed-limit 32768 --speed-time 60 -o "$2" -- "$1" || die "could not fetch $(shown "$1")""#,
        r#"reject_plaintext_url "$artifacts" if is_url "$artifacts"; then [ "$have_checksums" = 1 ] || die "URL artifacts need checksums" else [ -d "$artifacts" ] || die "artifact directory not found: $(shown "$artifacts")"; fi"#,
        r#"tar --no-same-owner --no-same-permissions -xzf "$scratch/web.tar.gz" -C "$web_staged""#,
    ]);
    let rel = "scripts/test-fleet-rollout.sh";
    let suite = read_normalized(root, rel);
    assert_contains_all(&suite, rel, &[
        r"# A2. Loopback URL spoofing (userinfo before @, host suffix) is rejected",
        r#""http://127.0.0.1:80@evil.example/api/features/truth""#,
        r#""http://localhost:@evil.example/api/features/truth""#,
        r#""http://[::1]@evil.example/api/features/truth""#,
        r#""http://127.0.0.1.evil.example/api/features/truth""#,
        r#""(A2) rejects spoofed loopback truth-url '$bad' (rc=$rc)" [ "$rc" -eq 2 ]"#,
        r#""(C) loopback alignment curl uses --noproxy '*' and no token in argv""#,
        r#"grep -Fq -- "--noproxy *" "$1" && ! grep -q "Authorization" "$1""#,
        r"# I. Unsafe serve token fails closed before writing curl auth config",
        r#"printf 'SPAWN_SERVE_TOKEN=CANARY_UNSAFE"TOKEN_9f8e\n'"#,
        r#""(I) unsafe serve token fails closed before curl auth""#,
        r#"grep -q "unsafe characters" "$2""#,
        r"# J. fleet-sync-node redacts userinfo for any URL scheme",
        r"--artifacts 'ftp://user:s3cret@evil.example/a'",
        r#""(J) fleet-sync-node redacts non-https URL userinfo""#,
        r#""<redacted>@evil.example"* && "$1" != *"s3cret"* && "$1" != *"user:""#,
    ]);
}
#[rustfmt::skip]
fn assert_fleet_refusal(root: &Path) {
    let rel = "scripts/fleet-rollout.sh";
    let rollout = read_normalized(root, rel);
    assert_absent_all(&rollout, rel, &[
        r#"is_loopback_http() { [[ "$1" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])([:/]|$) ]]; }"#,
        r#"proto_for() { [[ "$1" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])([:/]|$) ]] && printf '=https,http' || printf '=https'; }"#,
        r#"curl -fsSL --retry 3 --max-time 600 --speed-limit 32768 --speed-time 60 -o "$stage/spawn-linux-aarch64.tar.gz""#,
        r#"curl -sS --connect-timeout 5 --max-time 15 -K - -o "$body" -w '%{http_code}' "$1""#,
        r#"tar -xzf "$stage/spawn-linux-aarch64.tar.gz" -C "$rel""#,
    ]);
    let rel = "scripts/fleet-sync-node.sh";
    let sync = read_normalized(root, rel);
    assert_absent_all(&sync, rel, &[
        r#"is_url() { [[ "$1" == http://* || "$1" == https://* ]]; }"#,
        r#"shown() { is_url "$1" && redact_url "$1" || printf '%s' "$1"; }"#,
        r#"curl -fsSL --proto '=https,http' --retry 3 --max-time 600 --speed-limit 32768 --speed-time 60 -o "$2" -- "$1""#,
        r#"tar -xzf "$scratch/web.tar.gz" -C "$web_staged""#,
    ]);
}
fn assert_fleet_source_contract(root: &Path) {
    assert_fleet_source(root);
    assert_fleet_refusal(root);
}
#[rustfmt::skip]
#[test]
fn fleet_rollout_and_sync_node_source_contract() { assert_fleet_source_contract(&repo_root()); }
#[rustfmt::skip]
#[test]
fn fleet_rollout_and_sync_node_refusal_contract() {
    let root = repo_root();
    assert_fleet_source_contract(&root);
    let rollout = read_normalized(&root, "scripts/fleet-rollout.sh");
    assert!(rollout.contains(r"(/[^[:space:]]*)?$"));
    assert!(rollout.contains(r"extra=(--noproxy '*')"));
    assert!(rollout.contains(r"serve token contains unsafe characters"));
    let sync = read_normalized(&root, "scripts/fleet-sync-node.sh");
    assert!(sync.contains(r"refusing plaintext http URL (use https)"));
    assert!(sync.contains(r#"redact_url "$1""#));
    assert!(sync.contains(r"([A-Za-z][A-Za-z0-9+.-]*://)") || sync.contains(r"^[A-Za-z][A-Za-z0-9+.-]*://"));
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase16_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_controller_git_source_contract(&root);
    assert_backup_source_contract(&root);
    assert_fleet_source_contract(&root);
    let sync_root = scratch_dir("oracle-sync");
    sync_dir::write_local(&sync_root, b"{\"files\":[]}").expect("local sync manifest");
    assert_eq!(fs::read(sync_root.join(".backup-sync-manifest.json")).expect("manifest"), b"{\"files\":[]}");
    let _ = fs::remove_dir_all(&sync_root);
    let backup = read_normalized(&root, "crates/spawn-cli/src/backup.rs");
    assert!(backup.contains(r#"curl_config_quoted("R2 header""#));
    let fleet = run_bash(&root, "scripts/fleet-rollout.sh", &["v0.1.1458-7a97bc84", "--dry-run", "--ssh", "/bin/false", "--truth-url", "http://127.0.0.1:80@evil.example/api/features/truth"], &[]);
    assert_eq!(fleet.status.code(), Some(2));
}
