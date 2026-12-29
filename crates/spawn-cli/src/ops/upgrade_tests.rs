//! Unit tests for `spawn ops upgrade`, `watchdog`, and `controller`.

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::ops::controller::{
    gc_controller, is_gen, list_controllers, sync_spawn, update_controller, verify_controller,
};
use crate::ops::upgrade::{publish_staged_release, run as run_upgrade, stage_release_download};
use crate::ops::upgrade_state::{
    OpsEnv, ProbeCfg, UpgradeRole, UpgradeState, activate_release_links, atomic_write,
    link_release_tag, now_epoch, prune_old_releases, read_upgrade_state, redact_line, remove_tree,
    sha256_file, verify_release, verify_release_dir, write_upgrade_state,
};
use crate::ops::watchdog::{WatchdogConfig, deployment_is_superseded, run_tick};
use crate::test_scratch::TestScratch;

fn write_exec(path: &Path, body: &str) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_sums_for_dir(dir: &Path) {
    let mut files = Vec::new();
    collect_rel(dir, dir, &mut files);
    files.sort();
    let mut out = String::new();
    for rel in files {
        let sha = sha256_file(&dir.join(&rel)).unwrap();
        let _ = writeln!(out, "{sha}  {rel}");
    }
    fs::write(dir.join("SHA256SUMS"), out).unwrap();
}

fn collect_rel(root: &Path, cur: &Path, out: &mut Vec<String>) {
    for e in fs::read_dir(cur).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        let m = fs::symlink_metadata(&p).unwrap();
        if m.is_dir() {
            collect_rel(root, &p, out);
        } else if m.is_file() {
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if rel != "SHA256SUMS" {
                out.push(rel);
            }
        }
    }
}

fn make_release(rsi: &Path, tag: &str, control_plane: bool) -> PathBuf {
    let rel = rsi.join("releases").join(tag);
    fs::create_dir_all(&rel).unwrap();
    write_exec(
        &rel.join("spawn"),
        &format!("#!/usr/bin/env bash\necho {tag}\n"),
    );
    if control_plane {
        write_exec(
            &rel.join("spawn-node-gateway"),
            &format!("#!/usr/bin/env bash\necho gw-{tag}\n"),
        );
        fs::create_dir_all(rel.join("web/dist")).unwrap();
        fs::write(
            rel.join("web/dist/index.html"),
            format!("<html>{tag}</html>"),
        )
        .unwrap();
    }
    write_sums_for_dir(&rel);
    rel
}

#[test]
fn upgrade_state_serde_matches_home_lifecycle_contract() {
    let raw = r#"{
      "schema_version": 1,
      "update_id": "upd-20261217T070000Z-1a2b3c4d",
      "status": "active",
      "role": "control-plane",
      "current_version": "v2",
      "previous_version": "v1",
      "started_at": "2026-12-17T07:00:00Z",
      "started_at_epoch": 1797490800,
      "updated_at": "2026-12-17T07:01:00Z",
      "updated_at_epoch": 1797490860,
      "watch_window_until": 1797492660,
      "consecutive_failures": 0,
      "rolled_back_from": "",
      "units": ["spawn-node-gateway.service", "spawn-serve.service"],
      "reason": ""
    }"#;
    let parsed: UpgradeState = serde_json::from_str(raw).unwrap();
    assert_eq!(parsed.schema_version, 1);
    assert_eq!(parsed.update_id, "upd-20261217T070000Z-1a2b3c4d");
    assert_eq!(parsed.current_version, "v2");
    assert_eq!(parsed.units.len(), 2);

    let reserialized = serde_json::to_value(&parsed).unwrap();
    assert_eq!(reserialized["status"], "active");
    assert_eq!(reserialized["watch_window_until"], 1_797_492_660);
    assert_eq!(reserialized["update_id"], "upd-20261217T070000Z-1a2b3c4d");
    assert_eq!(reserialized["updated_at_epoch"], 1_797_490_860);
    assert_eq!(reserialized["previous_version"], "v1");
    assert_eq!(reserialized["rolled_back_from"], "");
}

#[test]
fn sha256_verify_good_tampered_and_traversal() {
    let tmp = TestScratch::new("ops", "verify");
    let rsi = tmp.0.join("rsi");
    let rel = make_release(&rsi, "v1.0.0", true);
    verify_release(&rsi, "v1.0.0", UpgradeRole::ControlPlane).unwrap();

    // Tampered file fails
    fs::write(rel.join("web/dist/index.html"), "<html>tampered</html>").unwrap();
    let err = verify_release(&rsi, "v1.0.0", UpgradeRole::ControlPlane).unwrap_err();
    assert!(err.contains("mismatch"), "got: {err}");

    // Restore and add unlisted file -> refused
    fs::write(rel.join("web/dist/index.html"), "<html>v1.0.0</html>").unwrap();
    fs::write(rel.join("extra.txt"), "rogue").unwrap();
    let err = verify_release(&rsi, "v1.0.0", UpgradeRole::ControlPlane).unwrap_err();
    assert!(err.contains("unverified entry"), "got: {err}");
    fs::remove_file(rel.join("extra.txt")).unwrap();

    // Path traversal in SHA256SUMS -> refused
    let orig_sums = fs::read_to_string(rel.join("SHA256SUMS")).unwrap();
    fs::write(
        rel.join("SHA256SUMS"),
        format!("{orig_sums}{}  ../escape\n", "a".repeat(64)),
    )
    .unwrap();
    let err = verify_release(&rsi, "v1.0.0", UpgradeRole::ControlPlane).unwrap_err();
    assert!(err.contains("traversal"), "got: {err}");
}

#[test]
fn atomic_swap_and_superseded_detection() {
    let tmp = TestScratch::new("ops", "swap");
    let rsi = tmp.0.join("rsi");
    make_release(&rsi, "v1", true);
    make_release(&rsi, "v2", true);

    activate_release_links(&rsi, "v1", true).unwrap();
    assert_eq!(
        link_release_tag(&rsi.join("current")).as_deref(),
        Some("v1")
    );
    assert!(!deployment_is_superseded(
        &rsi,
        "v1",
        UpgradeRole::ControlPlane
    ));

    activate_release_links(&rsi, "v2", true).unwrap();
    assert_eq!(
        link_release_tag(&rsi.join("current")).as_deref(),
        Some("v2")
    );
    assert_eq!(
        link_release_tag(&rsi.join("previous")).as_deref(),
        Some("v1")
    );
    assert!(!deployment_is_superseded(
        &rsi,
        "v2",
        UpgradeRole::ControlPlane
    ));

    // Replacing bin/spawn with a regular file marks deployment superseded
    fs::remove_file(rsi.join("bin/spawn")).unwrap();
    write_exec(&rsi.join("bin/spawn"), "#!/bin/sh\necho external\n");
    assert!(deployment_is_superseded(
        &rsi,
        "v2",
        UpgradeRole::ControlPlane
    ));
}

fn make_mock_systemctl(path: &Path, rsi: &Path) {
    write_exec(
        path,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
rsi="{}"
cur=$(readlink "$rsi/current" || true)
cmd=""
for a in "$@"; do
  case "$a" in --user|--job-mode=*) ;; *) cmd=$a; break ;; esac
done
case "$cmd" in
  is-active) [ "$cur" = "releases/v1" ] ;;
  show)
    prop=""
    while [ "$#" -gt 0 ]; do
      if [ "$1" = "-p" ]; then prop=$2; shift 2; else shift; fi
    done
    case "$prop" in
      ActiveState) [ "$cur" = "releases/v1" ] && echo active || echo failed ;;
      SubState) [ "$cur" = "releases/v1" ] && echo running || echo failed ;;
      Result) [ "$cur" = "releases/v1" ] && echo success || echo exit-code ;;
      NRestarts) echo 0 ;;
      LoadState) echo loaded ;;
      *) echo "" ;;
    esac
    ;;
  restart|stop|daemon-reload) exit 0 ;;
esac
"#,
            rsi.display()
        ),
    );
}

#[test]
fn watchdog_threshold_triggers_native_rollback() {
    let tmp = TestScratch::new("ops", "watchdog");
    let rsi = tmp.0.join("rsi");
    make_release(&rsi, "v1", false);
    make_release(&rsi, "v2", false);
    activate_release_links(&rsi, "v1", true).unwrap();
    activate_release_links(&rsi, "v2", true).unwrap();
    let mock_ctl = tmp.0.join("mock-systemctl");
    make_mock_systemctl(&mock_ctl, &rsi);

    let now = now_epoch();
    let init = UpgradeState {
        schema_version: 1,
        update_id: "upd-test-1".into(),
        status: "active".into(),
        role: "worker-node".into(),
        current_version: "v2".into(),
        previous_version: "v1".into(),
        started_at: "2026-12-17T07:00:00Z".into(),
        started_at_epoch: now,
        updated_at: "2026-12-17T07:00:00Z".into(),
        updated_at_epoch: now,
        watch_window_until: now + 600,
        consecutive_failures: 0,
        rolled_back_from: String::new(),
        units: vec!["spawn-loop.service".into()],
        reason: String::new(),
    };
    write_upgrade_state(&rsi, &init).unwrap();

    let cfg = WatchdogConfig {
        env: OpsEnv {
            rsi_dir: rsi.clone(),
            unit_dir: tmp.0.join("units"),
            systemctl: vec![mock_ctl.to_string_lossy().into_owned()],
            probe: ProbeCfg {
                serve_url: "off".into(),
                serve_expect_codes: "200".into(),
                gateway_url: "off".into(),
                gateway_expect_codes: "200".into(),
                truth_url: String::new(),
                serve_token_file: None,
                verify_feature_contract: false,
                timeout_secs: 2,
                retries: 1,
                interval_secs: 0,
                curl_cmd: vec!["true".into()],
                health_cmd: None,
            },
        },
        failure_threshold: 3,
        always_watch: false,
        role_override: None,
        units_override: None,
    };

    // Tick 1 & 2 increment consecutive_failures without rolling back
    assert_eq!(run_tick(&cfg).unwrap(), 0);
    let s1 = read_upgrade_state(&rsi).unwrap().unwrap();
    assert_eq!(s1.status, "active");
    assert_eq!(s1.consecutive_failures, 1);
    assert_eq!(
        link_release_tag(&rsi.join("current")).as_deref(),
        Some("v2")
    );

    assert_eq!(run_tick(&cfg).unwrap(), 0);
    let s2 = read_upgrade_state(&rsi).unwrap().unwrap();
    assert_eq!(s2.status, "active");
    assert_eq!(s2.consecutive_failures, 2);

    // Tick 3 hits threshold -> rolls back current -> v1 and sets status=rolled_back
    assert_eq!(run_tick(&cfg).unwrap(), 0);
    let s3 = read_upgrade_state(&rsi).unwrap().unwrap();
    assert_eq!(s3.status, "rolled_back");
    assert_eq!(s3.current_version, "v1");
    assert_eq!(s3.rolled_back_from, "v2");
    assert_eq!(
        link_release_tag(&rsi.join("current")).as_deref(),
        Some("v1")
    );

    let audit = fs::read_to_string(rsi.join("upgrade-audit.jsonl")).unwrap();
    let events: Vec<String> = audit
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["event"]
                .as_str()
                .unwrap()
                .into()
        })
        .collect();
    assert_eq!(events, vec!["probe_failed", "probe_failed", "rolled_back"]);
}

#[test]
fn prune_releases_keeps_current_previous_and_newest_three() {
    let tmp = TestScratch::new("ops", "prune");
    let rsi = tmp.0.join("rsi");
    for tag in ["v1", "v2", "v3", "v4", "v5", "v6"] {
        make_release(&rsi, tag, false);
        fs::create_dir_all(rsi.join("web-extracted").join(tag)).unwrap();
    }
    // Pin v1 as current and v2 as previous; newest 3 by reverse name tie-break are v6, v5, v4
    // so v3 should be pruned from both releases/ and web-extracted/.
    activate_release_links(&rsi, "v2", true).unwrap();
    activate_release_links(&rsi, "v1", true).unwrap();
    let pruned = prune_old_releases(&rsi, &[]).unwrap();
    assert_eq!(pruned, vec!["v3"]);
    assert!(!rsi.join("releases/v3").exists());
    assert!(!rsi.join("web-extracted/v3").exists());
    for keep in ["v1", "v2", "v4", "v5", "v6"] {
        assert!(rsi.join("releases").join(keep).is_dir(), "must keep {keep}");
    }
}

#[test]
fn download_release_verifies_sha256_for_x86_and_aarch64() {
    let tmp = TestScratch::new("ops", "download");
    let rsi = tmp.0.join("rsi");
    let server = tmp.0.join("server/v9.0.0");
    fs::create_dir_all(&server).unwrap();

    // Build x86_64 assets
    write_exec(&server.join("spawn"), "#!/bin/sh\necho x86\n");
    write_sums_for_dir(&server);

    // Build aarch64 tarball + SHA256SUMS.aarch64
    let arm_stage = tmp.0.join("arm-stage");
    fs::create_dir_all(&arm_stage).unwrap();
    write_exec(&arm_stage.join("spawn"), "#!/bin/sh\necho arm64\n");
    write_sums_for_dir(&arm_stage);
    assert!(
        Command::new("tar")
            .args(["-czf"])
            .arg(server.join("spawn-linux-aarch64.tar.gz"))
            .args(["-C"])
            .arg(&arm_stage)
            .arg(".")
            .status()
            .unwrap()
            .success()
    );
    let tar_sha = sha256_file(&server.join("spawn-linux-aarch64.tar.gz")).unwrap();
    fs::write(
        server.join("SHA256SUMS.aarch64"),
        format!("{tar_sha}  spawn-linux-aarch64.tar.gz\n"),
    )
    .unwrap();

    // Mock curl copying from local server dir
    let mock_curl = tmp.0.join("mock-curl");
    write_exec(
        &mock_curl,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
out="" url=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out=$2; shift 2 ;;
    --retry|--max-time|--speed-limit|--speed-time) shift 2 ;;
    -*) shift ;;
    *) url=$1; shift ;;
  esac
done
rel=${{url#https://mock.local/releases/}}
cp "{}/$rel" "$out"
"#,
            tmp.0.join("server").display()
        ),
    );
    let curl = vec![mock_curl.to_string_lossy().into_owned()];

    // x86_64 download + verify
    let stage = stage_release_download(
        &rsi,
        "v9.0.0",
        "https://mock.local/releases",
        &curl,
        "x86_64",
    )
    .unwrap();
    verify_release_dir(&stage, UpgradeRole::WorkerNode).unwrap();
    publish_staged_release(&rsi, "v9.0.0", &stage).unwrap();
    verify_release(&rsi, "v9.0.0", UpgradeRole::WorkerNode).unwrap();

    // aarch64 download + verify
    let rsi_arm = tmp.0.join("rsi-arm");
    let stage = stage_release_download(
        &rsi_arm,
        "v9.0.0",
        "https://mock.local/releases",
        &curl,
        "aarch64",
    )
    .unwrap();
    verify_release_dir(&stage, UpgradeRole::WorkerNode).unwrap();
    publish_staged_release(&rsi_arm, "v9.0.0", &stage).unwrap();
    verify_release(&rsi_arm, "v9.0.0", UpgradeRole::WorkerNode).unwrap();

    // Tamper tarball -> download fails closed
    fs::write(server.join("spawn-linux-aarch64.tar.gz"), b"tampered").unwrap();
    let err = stage_release_download(
        &rsi_arm,
        "v9.0.0",
        "https://mock.local/releases",
        &curl,
        "aarch64",
    )
    .unwrap_err();
    assert!(err.contains("mismatch"), "got: {err}");
}

#[test]
fn controller_update_verify_list_gc_and_sync_spawn() {
    let tmp = TestScratch::new("ops", "ctrl");
    let work = tmp.0.join("work");
    let bare = tmp.0.join("live/missions/spawn.git");
    let live = tmp.0.join("live");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(bare.parent().unwrap()).unwrap();

    let run_git = |cwd: &Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run_git(&work, &["init", "-q", "-b", "main"]);
    run_git(&work, &["config", "user.name", "Test"]);
    run_git(&work, &["config", "user.email", "test@example.com"]);
    fs::create_dir_all(work.join("web")).unwrap();
    fs::write(work.join("README.md"), "v1\n").unwrap();
    fs::write(work.join("web/index.html"), "v1\n").unwrap();
    symlink("README.md", work.join("README.link")).unwrap();
    run_git(&work, &["add", "-A"]);
    run_git(&work, &["commit", "-q", "-m", "c1"]);
    let c1 = run_git(&work, &["rev-parse", "HEAD"]);

    fs::write(work.join("README.md"), "v2\n").unwrap();
    run_git(&work, &["add", "-A"]);
    run_git(&work, &["commit", "-q", "-m", "c2"]);
    let c2 = run_git(&work, &["rev-parse", "HEAD"]);

    fs::write(work.join("README.md"), "v3\n").unwrap();
    run_git(&work, &["add", "-A"]);
    run_git(&work, &["commit", "-q", "-m", "c3"]);
    let c3 = run_git(&work, &["rev-parse", "HEAD"]);

    run_git(
        &tmp.0,
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );

    // 1. Update to c1
    let g1 = update_controller(&live, "spawn", &bare, &c1).unwrap();
    assert_eq!(
        fs::read_to_string(g1.join(".controller")).unwrap().trim(),
        c1
    );
    // Root and regular files read-only; symlink preserved without chmod failure
    assert_eq!(
        fs::symlink_metadata(&g1).unwrap().permissions().mode() & 0o222,
        0
    );
    assert!(
        fs::symlink_metadata(g1.join("README.link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let v1 = verify_controller(&live, "spawn").unwrap();
    assert!(v1.contains(&c1), "verify output: {v1}");

    // Seed web/node_modules and bin/spawn-gate on c1 (making c1 writable briefly) to test carry-over
    fs::set_permissions(&g1, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(g1.join("web"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(g1.join("web/node_modules/pkg")).unwrap();
    fs::write(g1.join("web/node_modules/pkg/index.js"), "ok").unwrap();
    write_exec(&g1.join("bin/spawn-gate"), "#!/bin/sh\necho gate\n");
    fs::set_permissions(&g1, fs::Permissions::from_mode(0o555)).unwrap();

    // 2. Update to c2 -> carries over web/node_modules and bin/spawn-gate, swaps prev=c1
    let g2 = update_controller(&live, "spawn", &bare, &c2).unwrap();
    assert!(g2.join("web/node_modules/pkg/index.js").is_file());
    assert!(g2.join("bin/spawn-gate").is_file());
    assert_eq!(
        fs::read_link(live.join("controllers/spawn.prev")).unwrap(),
        PathBuf::from(g1.file_name().unwrap())
    );
    let v2 = verify_controller(&live, "spawn").unwrap();
    assert!(v2.contains("gate-sha256="), "verify output: {v2}");

    // 3. sync_spawn advances from c2 -> c3 (main), and gc prunes c1
    sync_spawn(&live).unwrap();
    let v3 = verify_controller(&live, "spawn").unwrap();
    assert!(
        v3.contains(&c3),
        "sync_spawn must move to main {c3}, got: {v3}"
    );
    let rows = list_controllers(&live, "spawn").unwrap();
    assert_eq!(
        rows.len(),
        2,
        "c1 should be pruned, leaving c2 (prev) + c3 (current): {rows:?}"
    );
    let _ = gc_controller(&live, "spawn").unwrap();
    // Clean up read-only dirs so ScratchDir drops cleanly
    let _ = remove_tree(&live);
}

#[test]
fn upgrade_control_plane_auto_rollback_and_db_blind_guard() {
    let tmp = TestScratch::new("ops", "upgrade_flow");
    let rsi = tmp.0.join("rsi");
    let units = tmp.0.join("units");
    fs::create_dir_all(&units).unwrap();
    make_release(&rsi, "v1", true);
    make_release(&rsi, "v2", true);
    activate_release_links(&rsi, "v1", true).unwrap();

    let mock_ctl = tmp.0.join("mock-systemctl");
    let mock_curl = tmp.0.join("mock-curl");
    make_mock_systemctl(&mock_ctl, &rsi);
    write_exec(&mock_curl, "#!/usr/bin/env bash\nprintf 200\n");

    let s = |v: &str| v.to_string();
    let base = vec![
        s("--rsi-dir"),
        rsi.to_string_lossy().into_owned(),
        s("--unit-dir"),
        units.to_string_lossy().into_owned(),
        s("--systemctl"),
        mock_ctl.to_string_lossy().into_owned(),
        s("--curl"),
        mock_curl.to_string_lossy().into_owned(),
        s("--probe-retries"),
        s("1"),
        s("--probe-interval"),
        s("0"),
        s("--skip-backup"),
    ];

    // 1. --db-blind without --skip-init-db refuses control-plane (exit 1)
    let mut args = base.clone();
    args.extend([
        s("--role"),
        s("control-plane"),
        s("--version"),
        s("v2"),
        s("--db-blind"),
    ]);
    assert_eq!(run_upgrade(&args), 1);

    // 2. --dry-run verifies v2 without flipping current
    let mut args = base.clone();
    args.extend([
        s("--role"),
        s("control-plane"),
        s("--version"),
        s("v2"),
        s("--skip-init-db"),
        s("--dry-run"),
    ]);
    assert_eq!(run_upgrade(&args), 0);
    assert_eq!(
        link_release_tag(&rsi.join("current")).as_deref(),
        Some("v1")
    );

    // 3. Forward upgrade to v2 fails mock health probe (only v1 is active) -> auto-rollback to v1 (exit 3)
    let mut args = base.clone();
    args.extend([
        s("--role"),
        s("control-plane"),
        s("--version"),
        s("v2"),
        s("--skip-init-db"),
    ]);
    assert_eq!(run_upgrade(&args), 3);
    assert_eq!(
        link_release_tag(&rsi.join("current")).as_deref(),
        Some("v1")
    );
    let st = read_upgrade_state(&rsi).unwrap().unwrap();
    assert_eq!(st.status, "rolled_back");
    assert_eq!(st.current_version, "v1");
    assert_eq!(st.rolled_back_from, "v2");

    // 4. --download + --rollback rejected as usage error (exit 2)
    let mut args = base;
    args.extend([
        s("--role"),
        s("control-plane"),
        s("--download"),
        s("--rollback"),
    ]);
    assert_eq!(run_upgrade(&args), 2);
}

#[test]
fn controller_refuses_missing_gate_binary_when_pinned_and_rescues_from_prev() {
    let tmp = TestScratch::new("ops", "controller_gate_pin");
    let work = tmp.0.join("work");
    let bare = tmp.0.join("missions/spawn.git");
    let live = tmp.0.join("live");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    let run = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run(&work, &["init", "-b", "main"]);
    fs::create_dir_all(work.join("deploy/gate")).unwrap();
    fs::write(work.join("deploy/gate/pin-manifest.json"), "{}").unwrap();
    run(&work, &["add", "."]);
    run(&work, &["commit", "-m", "c1"]);
    let c1 = run(&work, &["rev-parse", "HEAD"]);
    fs::write(work.join("CHANGELOG"), "c2\n").unwrap();
    run(&work, &["add", "."]);
    run(&work, &["commit", "-m", "c2"]);
    let c2 = run(&work, &["rev-parse", "HEAD"]);
    run(
        &tmp.0,
        &[
            "clone",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );

    // 1. Publishing a pinned controller with 0 gate binaries must fail closed.
    let err = update_controller(&live, "spawn", &bare, &c1).unwrap_err();
    assert!(
        err.contains("without an executable bin/spawn-gate*"),
        "expected fail-closed gate binary error, got: {err}"
    );

    // 2. If spawn.prev carries bin/spawn-gate-linux-x86_64, update_controller rescues it and passes verify.
    let prev_dir = live.join("controllers/spawn-prev");
    write_exec(
        &prev_dir.join("bin/spawn-gate-linux-x86_64"),
        "#!/bin/sh\necho ok\n",
    );
    symlink("spawn-prev", live.join("controllers/spawn.prev")).unwrap();
    let out_dir = update_controller(&live, "spawn", &bare, &c2).unwrap();
    assert!(out_dir.join("bin/spawn-gate-linux-x86_64").is_file());
    let verified = verify_controller(&live, "spawn").unwrap();
    assert!(verified.contains(&c2), "verify output: {verified}");
    let _ = remove_tree(&live);
}

const LOCK_A: &str = "lockfileVersion: '9.0'\nimporters:\n  .: {}\n# A\n";
const LOCK_B: &str = "lockfileVersion: '9.0'\nimporters:\n  .: {}\n# B\n";
const LOCK_C: &str = "lockfileVersion: '9.0'\nimporters:\n  .: {}\n# C\n";

struct WebDepsFixture {
    tmp: TestScratch,
    bare: PathBuf,
    live: PathBuf,
    marker: PathBuf,
    commits: [String; 4],
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn make_web_deps_fixture(case: &str) -> WebDepsFixture {
    let tmp = TestScratch::new("ops", case);
    let work = tmp.0.join("work");
    let bare = tmp.0.join("live/missions/spawn.git");
    let live = tmp.0.join("live");
    let marker = tmp.0.join("installer-ran");
    fs::create_dir_all(work.join("web")).unwrap();
    fs::create_dir_all(work.join("scripts")).unwrap();
    fs::create_dir_all(bare.parent().unwrap()).unwrap();
    fs::write(work.join("web/package.json"), r#"{"name":"web"}"#).unwrap();
    fs::write(work.join("web/pnpm-workspace.yaml"), "packages: []\n").unwrap();
    fs::write(work.join("web/pnpm-lock.yaml"), LOCK_A).unwrap();
    write_exec(
        &work.join("scripts/web-install.sh"),
        &format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$*\" >> '{}'\n\
             [ \"$2\" = \"--offline\" ] && [ \"$3\" = \"--strict=web\" ] || exit 2\n\
             if grep -q '# C' \"$1/pnpm-lock.yaml\"; then\n\
               echo 'ERR_PNPM_NO_OFFLINE_TARBALL: missing package' >&2\n\
               echo \"web-install: pnpm install failed in $1\" >&2\n\
               exit 1\n\
             fi\n\
             mkdir -p \"$1/node_modules/.pnpm\" \"$1/node_modules/fresh\"\n\
             cp \"$1/pnpm-lock.yaml\" \"$1/node_modules/.pnpm/lock.yaml\"\n\
             echo 'fresh' > \"$1/node_modules/fresh/index.js\"\n",
            marker.display()
        ),
    );
    git_in(&work, &["init", "-q", "-b", "main"]);
    let commit = |msg: &str| {
        git_in(&work, &["add", "-A"]);
        git_in(&work, &["commit", "-q", "-m", msg]);
        git_in(&work, &["rev-parse", "HEAD"])
    };
    let c1 = commit("c1");
    fs::write(work.join("README.md"), "c2\n").unwrap();
    let c2 = commit("c2");
    fs::write(work.join("web/pnpm-lock.yaml"), LOCK_B).unwrap();
    let c3 = commit("c3");
    fs::write(work.join("web/pnpm-lock.yaml"), LOCK_C).unwrap();
    let c4 = commit("c4");
    git_in(
        &tmp.0,
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    WebDepsFixture {
        tmp,
        bare,
        live,
        marker,
        commits: [c1, c2, c3, c4],
    }
}

#[test]
fn controller_web_node_modules_lock_inheritance_install_and_fail_closed() {
    let f = make_web_deps_fixture("controller_web_deps");
    let [c1, c2, c3, c4] = &f.commits;
    let seed_nm = f.tmp.0.join("seed-nm");
    fs::create_dir_all(seed_nm.join(".pnpm")).unwrap();
    fs::create_dir_all(seed_nm.join("seeded")).unwrap();
    fs::write(seed_nm.join(".pnpm/lock.yaml"), LOCK_A).unwrap();
    fs::write(seed_nm.join("seeded/index.js"), "seed").unwrap();
    let g1 = super::controller::update_with(
        &f.live,
        "spawn",
        &f.bare,
        c1,
        Some(seed_nm.clone()),
        std::collections::BTreeMap::new(),
    )
    .unwrap();
    assert!(g1.join("web/node_modules/seeded/index.js").is_file());
    assert!(!f.marker.exists());

    // Matching lock inherits without running installer; mismatched explicit nm is rejected.
    let g2 = update_controller(&f.live, "spawn", &f.bare, c2).unwrap();
    assert!(g2.join("web/node_modules/seeded/index.js").is_file());
    assert!(!f.marker.exists());
    assert!(verify_controller(&f.live, "spawn").unwrap().contains(c2));
    let mismatch = super::controller::update_with(
        &f.live,
        "spawn",
        &f.bare,
        c3,
        Some(seed_nm),
        std::collections::BTreeMap::new(),
    )
    .unwrap_err();
    assert!(mismatch.contains("web/node_modules") && mismatch.contains("web/pnpm-lock.yaml"));

    // Changed lock installs offline via hardened scripts/web-install.sh.
    let g3 = update_controller(&f.live, "spawn", &f.bare, c3).unwrap();
    assert!(!g3.join("web/node_modules/seeded").exists());
    assert!(g3.join("web/node_modules/fresh/index.js").is_file());
    assert_eq!(
        fs::read_to_string(g3.join("web/node_modules/.pnpm/lock.yaml")).unwrap(),
        LOCK_B
    );
    assert!(
        fs::read_to_string(&f.marker)
            .unwrap()
            .contains("/web --offline --strict=web")
    );

    // Failed install refuses to publish, leaves active symlink on c3, and cleans temp dirs.
    let err = update_controller(&f.live, "spawn", &f.bare, c4).unwrap_err();
    assert!(err.contains("web/node_modules") && err.contains("ERR_PNPM_NO_OFFLINE_TARBALL"));
    assert!(verify_controller(&f.live, "spawn").unwrap().contains(c3));
    assert!(!f.live.join(format!("controllers/spawn-{c4}")).exists());
    assert!(
        fs::read_dir(f.live.join("controllers"))
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains(".tmp."))
    );
    let _ = remove_tree(&f.live);
}

#[test]
fn controller_web_node_modules_stale_prev_and_symlink_recovery() {
    let f = make_web_deps_fixture("controller_web_recovery");
    let c3 = &f.commits[2];
    git_in(&f.bare, &["update-ref", "refs/heads/main", c3]);

    // Module-less existing spawn-<c3> directory is never reused; fresh suffixed generation is built.
    let stale = f.live.join(format!("controllers/spawn-{c3}"));
    fs::create_dir_all(stale.join("web")).unwrap();
    fs::write(stale.join(".controller"), format!("{c3}\n")).unwrap();
    fs::write(stale.join("web/pnpm-lock.yaml"), LOCK_B).unwrap();
    fs::set_permissions(stale.join("web"), fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&stale, fs::Permissions::from_mode(0o555)).unwrap();
    let healed = update_controller(&f.live, "spawn", &f.bare, c3).unwrap();
    assert_ne!(healed, stale);
    assert!(healed.join("web/node_modules/fresh/index.js").is_file());
    assert!(is_gen(
        "spawn",
        healed.file_name().unwrap().to_str().unwrap()
    ));

    // Current module-less + prev matching lock rescues from prev without running installer.
    let _ = fs::remove_file(&f.marker);
    let empty_cur = f.live.join("controllers/spawn-empty");
    fs::create_dir_all(empty_cur.join("web")).unwrap();
    fs::write(empty_cur.join(".controller"), format!("{c3}\n")).unwrap();
    let _ = fs::remove_file(f.live.join("controllers/spawn.prev"));
    let _ = fs::remove_file(f.live.join("controllers/spawn"));
    symlink(
        healed.file_name().unwrap(),
        f.live.join("controllers/spawn.prev"),
    )
    .unwrap();
    symlink("spawn-empty", f.live.join("controllers/spawn")).unwrap();
    sync_spawn(&f.live).unwrap();
    assert!(!f.marker.exists());
    assert!(
        f.live
            .join("controllers/spawn/web/node_modules/fresh/index.js")
            .is_file()
    );

    // Symlinked web/node_modules on current fails verify and is not trusted by sync_spawn.
    let _ = fs::remove_file(&f.marker);
    let _ = remove_tree(&f.live.join("controllers"));
    let fake_nm = f.tmp.0.join("fake-nm");
    fs::create_dir_all(fake_nm.join(".pnpm")).unwrap();
    fs::write(fake_nm.join(".pnpm/lock.yaml"), LOCK_B).unwrap();
    let sym_cur = f.live.join("controllers/spawn-sym");
    fs::create_dir_all(sym_cur.join("web")).unwrap();
    fs::write(sym_cur.join("web/pnpm-lock.yaml"), LOCK_B).unwrap();
    symlink(&fake_nm, sym_cur.join("web/node_modules")).unwrap();
    fs::write(sym_cur.join(".controller"), format!("{c3}\n")).unwrap();
    symlink("spawn-sym", f.live.join("controllers/spawn")).unwrap();
    assert!(
        verify_controller(&f.live, "spawn")
            .unwrap_err()
            .contains("web/node_modules")
    );
    sync_spawn(&f.live).unwrap();
    assert!(f.marker.exists());
    assert!(
        !fs::symlink_metadata(f.live.join("controllers/spawn/web/node_modules"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let _ = remove_tree(&f.live);
}

fn write_arch_fixture(server_dir: &Path, build_dir: impl FnOnce(&Path)) {
    fs::create_dir_all(server_dir).unwrap();
    if std::env::consts::ARCH == "aarch64" {
        let stage = server_dir.join(".arm-stage");
        fs::create_dir_all(&stage).unwrap();
        build_dir(&stage);
        write_sums_for_dir(&stage);
        assert!(
            Command::new("tar")
                .args(["-czf"])
                .arg(server_dir.join("spawn-linux-aarch64.tar.gz"))
                .args(["-C"])
                .arg(&stage)
                .arg(".")
                .status()
                .unwrap()
                .success()
        );
        let tar_sha = sha256_file(&server_dir.join("spawn-linux-aarch64.tar.gz")).unwrap();
        fs::write(
            server_dir.join("SHA256SUMS.aarch64"),
            format!("{tar_sha}  spawn-linux-aarch64.tar.gz\n"),
        )
        .unwrap();
        let _ = remove_tree(&stage);
    } else {
        build_dir(server_dir);
        write_sums_for_dir(server_dir);
    }
}

#[test]
fn dry_run_and_incomplete_download_never_clobber_active_release() {
    let tmp = TestScratch::new("ops", "dry_run_active");
    let rsi = tmp.0.join("rsi");
    let units = tmp.0.join("units");
    fs::create_dir_all(&units).unwrap();
    make_release(&rsi, "v1", false);
    activate_release_links(&rsi, "v1", true).unwrap();
    let orig_spawn = fs::read(rsi.join("releases/v1/spawn")).unwrap();

    let server_root = tmp.0.join("server");
    let valid_dir = server_root.join("valid/v1");
    write_arch_fixture(&valid_dir, |d| {
        write_exec(&d.join("spawn"), "#!/usr/bin/env bash\necho NEW-VALID\n");
    });
    let bad_dir = server_root.join("bad/v1");
    write_arch_fixture(&bad_dir, |d| {
        // Valid SHA256SUMS, but missing the required 'spawn' executable.
        fs::write(d.join("README.txt"), "incomplete\n").unwrap();
    });

    let mock_ctl = tmp.0.join("mock-systemctl");
    make_mock_systemctl(&mock_ctl, &rsi);
    let make_curl = |name: &str, root: &Path| {
        let p = tmp.0.join(name);
        write_exec(
            &p,
            &format!(
                r#"#!/usr/bin/env bash
set -euo pipefail
out="" url=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out=$2; shift 2 ;;
    --retry|--max-time|--speed-limit|--speed-time) shift 2 ;;
    -*) shift ;;
    *) url=$1; shift ;;
  esac
done
rel=${{url#https://mock.local/releases/}}
cp "{}/$rel" "$out"
"#,
                root.display()
            ),
        );
        p
    };
    let curl_valid = make_curl("curl-valid", &server_root.join("valid"));
    let curl_bad = make_curl("curl-bad", &server_root.join("bad"));

    let run_dry = |curl: &Path| {
        let s = |v: &str| v.to_string();
        run_upgrade(&[
            s("--rsi-dir"),
            rsi.to_string_lossy().into_owned(),
            s("--unit-dir"),
            units.to_string_lossy().into_owned(),
            s("--systemctl"),
            mock_ctl.to_string_lossy().into_owned(),
            s("--curl"),
            curl.to_string_lossy().into_owned(),
            s("--release-base-url"),
            s("https://mock.local/releases"),
            s("--role"),
            s("worker-node"),
            s("--version"),
            s("v1"),
            s("--download"),
            s("--dry-run"),
            s("--skip-backup"),
        ])
    };

    assert_eq!(run_dry(&curl_valid), 0);
    assert_eq!(fs::read(rsi.join("releases/v1/spawn")).unwrap(), orig_spawn);
    assert_eq!(fs::read(rsi.join("bin/spawn")).unwrap(), orig_spawn);

    assert_eq!(run_dry(&curl_bad), 1);
    assert_eq!(fs::read(rsi.join("releases/v1/spawn")).unwrap(), orig_spawn);
    assert_eq!(fs::read(rsi.join("bin/spawn")).unwrap(), orig_spawn);
}

#[test]
fn first_upgrade_snapshots_legacy_layout_and_restores_on_init_db_failure() {
    let tmp = TestScratch::new("ops", "legacy_snapshot");
    let rsi = tmp.0.join("rsi");
    let units = tmp.0.join("units");
    fs::create_dir_all(&units).unwrap();

    // Legacy layout: regular bin/spawn and real web/ tree, no current/previous symlinks.
    let legacy_spawn = b"#!/usr/bin/env bash\necho legacy-v0\n";
    write_exec(
        &rsi.join("bin/spawn"),
        std::str::from_utf8(legacy_spawn).unwrap(),
    );
    fs::create_dir_all(rsi.join("web/assets")).unwrap();
    fs::write(rsi.join("web/index.html"), "<html>legacy</html>").unwrap();
    fs::write(rsi.join("web/assets/app.js"), "console.log('legacy');").unwrap();

    // Target release v2 fails init-db so upgrade must roll back to the legacy snapshot.
    let v2 = rsi.join("releases/v2");
    fs::create_dir_all(v2.join("web/dist")).unwrap();
    write_exec(
        &v2.join("spawn"),
        "#!/usr/bin/env bash\nif [ \"${1:-}\" = \"init-db\" ]; then exit 1; fi\necho v2\n",
    );
    write_exec(
        &v2.join("spawn-node-gateway"),
        "#!/usr/bin/env bash\necho gw-v2\n",
    );
    fs::write(v2.join("web/dist/index.html"), "<html>v2</html>").unwrap();
    write_sums_for_dir(&v2);

    let mock_ctl = tmp.0.join("mock-systemctl");
    let mock_curl = tmp.0.join("mock-curl");
    write_exec(
        &mock_ctl,
        r#"#!/usr/bin/env bash
cmd=""
for a in "$@"; do
  case "$a" in --user|--job-mode=*) ;; *) cmd=$a; break ;; esac
done
case "$cmd" in
  is-active) exit 0 ;;
  show)
    prop=""
    while [ "$#" -gt 0 ]; do
      if [ "$1" = "-p" ]; then prop=$2; shift 2; else shift; fi
    done
    case "$prop" in
      ActiveState) echo active ;;
      SubState) echo running ;;
      Result) echo success ;;
      NRestarts) echo 0 ;;
      LoadState) echo loaded ;;
      *) echo "" ;;
    esac
    ;;
  restart|stop|daemon-reload) exit 0 ;;
esac
"#,
    );
    write_exec(&mock_curl, "#!/usr/bin/env bash\nprintf 200\n");

    let s = |v: &str| v.to_string();
    let code = run_upgrade(&[
        s("--rsi-dir"),
        rsi.to_string_lossy().into_owned(),
        s("--unit-dir"),
        units.to_string_lossy().into_owned(),
        s("--systemctl"),
        mock_ctl.to_string_lossy().into_owned(),
        s("--curl"),
        mock_curl.to_string_lossy().into_owned(),
        s("--probe-retries"),
        s("1"),
        s("--probe-interval"),
        s("0"),
        s("--skip-backup"),
        s("--role"),
        s("control-plane"),
        s("--version"),
        s("v2"),
    ]);
    assert_eq!(code, 3);
    let prev = link_release_tag(&rsi.join("previous")).expect("previous symlink");
    let cur = link_release_tag(&rsi.join("current")).expect("current symlink");
    assert!(prev.starts_with("pre-upgrade-"), "prev={prev}");
    assert_eq!(cur, prev);
    assert_eq!(fs::read(rsi.join("bin/spawn")).unwrap(), legacy_spawn);
    assert_eq!(
        fs::read_to_string(rsi.join("web/index.html")).unwrap(),
        "<html>legacy</html>"
    );
    assert_eq!(
        fs::read_to_string(rsi.join("web/assets/app.js")).unwrap(),
        "console.log('legacy');"
    );
}

fn write_stateful_mock_systemctl(mock_ctl: &Path, ctl_state: &Path, log_file: &Path) {
    write_exec(
        mock_ctl,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
sd="{}"
lf="{}"
args=()
for a in "$@"; do
  case "$a" in --user|--job-mode=*) ;; *) args+=("$a") ;; esac
done
cmd="${{args[0]}}"
unit="${{args[${{#args[@]}}-1]:-}}"
case "$cmd" in
  is-active) [ "$(cat "$sd/$unit.state" 2>/dev/null || echo inactive)" = "active" ] ;;
  stop)
    echo "stop $unit" >> "$lf"
    echo inactive > "$sd/$unit.state"
    if [ "$unit" = "spawn-integrate.service" ]; then
      echo inactive > "$sd/spawn-loop.service.state"
    fi
    ;;
  restart) echo "restart $unit" >> "$lf"; echo active > "$sd/$unit.state" ;;
  show)
    prop=""
    while [ "$#" -gt 0 ]; do
      if [ "$1" = "-p" ]; then prop=$2; shift 2; else shift; fi
    done
    st="$(cat "$sd/$unit.state" 2>/dev/null || echo inactive)"
    case "$prop" in
      ActiveState) echo "$st" ;;
      SubState) [ "$st" = "active" ] && echo running || echo dead ;;
      Result) echo success ;;
      NRestarts) echo 0 ;;
      LoadState) echo loaded ;;
      *) echo "" ;;
    esac
    ;;
  daemon-reload) exit 0 ;;
esac
"#,
            ctl_state.display(),
            log_file.display()
        ),
    );
}

#[test]
fn rollback_restarts_upgrade_stopped_integrate_but_keeps_operator_stopped_unit_down() {
    let tmp = TestScratch::new("ops", "rb_integrate");
    let rsi = tmp.0.join("rsi");
    let units = tmp.0.join("units");
    let ctl_state = tmp.0.join("ctl-state");
    fs::create_dir_all(&units).unwrap();
    fs::create_dir_all(&ctl_state).unwrap();

    make_release(&rsi, "v1", true);
    let v2 = rsi.join("releases/v2");
    fs::create_dir_all(v2.join("web/dist")).unwrap();
    write_exec(
        &v2.join("spawn"),
        "#!/usr/bin/env bash\nif [ \"${1:-}\" = \"init-db\" ]; then exit 1; fi\necho v2\n",
    );
    write_exec(
        &v2.join("spawn-node-gateway"),
        "#!/usr/bin/env bash\necho gw-v2\n",
    );
    fs::write(v2.join("web/dist/index.html"), "<html>v2</html>").unwrap();
    write_sums_for_dir(&v2);
    activate_release_links(&rsi, "v1", true).unwrap();

    for u in [
        "spawn-serve.service",
        "spawn-integrate.service",
        "spawn-loop.service",
    ] {
        fs::write(ctl_state.join(format!("{u}.state")), "active\n").unwrap();
    }
    let log_file = ctl_state.join("actions.log");
    let mock_ctl = tmp.0.join("mock-systemctl");
    write_stateful_mock_systemctl(&mock_ctl, &ctl_state, &log_file);
    let mock_curl = tmp.0.join("mock-curl");
    write_exec(&mock_curl, "#!/usr/bin/env bash\nprintf 200\n");

    let s = |v: &str| v.to_string();
    let code = run_upgrade(&[
        s("--rsi-dir"),
        rsi.to_string_lossy().into_owned(),
        s("--unit-dir"),
        units.to_string_lossy().into_owned(),
        s("--systemctl"),
        mock_ctl.to_string_lossy().into_owned(),
        s("--curl"),
        mock_curl.to_string_lossy().into_owned(),
        s("--probe-retries"),
        s("1"),
        s("--probe-interval"),
        s("0"),
        s("--skip-backup"),
        s("--role"),
        s("unified"),
        s("--units"),
        s("spawn-serve.service,spawn-integrate.service,spawn-loop.service"),
        s("--version"),
        s("v2"),
    ]);
    assert_eq!(code, 3);
    assert_eq!(
        fs::read_to_string(ctl_state.join("spawn-integrate.service.state"))
            .unwrap()
            .trim(),
        "active"
    );
    assert_eq!(
        fs::read_to_string(ctl_state.join("spawn-serve.service.state"))
            .unwrap()
            .trim(),
        "active"
    );
    assert_eq!(
        fs::read_to_string(ctl_state.join("spawn-loop.service.state"))
            .unwrap()
            .trim(),
        "inactive"
    );
    let actions = fs::read_to_string(&log_file).unwrap();
    assert!(
        actions.contains("restart spawn-integrate.service"),
        "{actions}"
    );
    assert!(!actions.contains("restart spawn-loop.service"), "{actions}");
}

#[test]
fn legacy_snapshot_rollback_dry_run_and_mixed_web_dir_watchdog_agree() {
    let tmp = TestScratch::new("ops", "legacy_mixed_web");
    let rsi = tmp.0.join("rsi");
    let units = tmp.0.join("units");
    fs::create_dir_all(&units).unwrap();

    // Legacy snapshot with web/index.html only (no web/dist/ or web.tar.gz).
    let legacy = rsi.join("releases/legacy");
    fs::create_dir_all(legacy.join("web")).unwrap();
    write_exec(&legacy.join("spawn"), "#!/usr/bin/env bash\necho leg\n");
    write_exec(
        &legacy.join("spawn-node-gateway"),
        "#!/usr/bin/env bash\necho gw\n",
    );
    fs::write(legacy.join("web/index.html"), "<html>legacy</html>").unwrap();
    write_sums_for_dir(&legacy);
    make_release(&rsi, "v2", true);
    activate_release_links(&rsi, "legacy", true).unwrap();
    activate_release_links(&rsi, "v2", true).unwrap();

    let s = |v: &str| v.to_string();
    let code = run_upgrade(&[
        s("--rsi-dir"),
        rsi.to_string_lossy().into_owned(),
        s("--unit-dir"),
        units.to_string_lossy().into_owned(),
        s("--role"),
        s("control-plane"),
        s("--rollback"),
        s("--dry-run"),
    ]);
    assert_eq!(code, 0);

    // Mixed web/index.html + web/dist must agree between activation and watchdog.
    let mixed = rsi.join("releases/mixed");
    fs::create_dir_all(mixed.join("web/dist")).unwrap();
    write_exec(&mixed.join("spawn"), "#!/usr/bin/env bash\necho mix\n");
    write_exec(
        &mixed.join("spawn-node-gateway"),
        "#!/usr/bin/env bash\necho gw-mix\n",
    );
    fs::write(mixed.join("web/index.html"), "<html>root</html>").unwrap();
    fs::write(mixed.join("web/dist/index.html"), "<html>dist</html>").unwrap();
    write_sums_for_dir(&mixed);
    activate_release_links(&rsi, "mixed", true).unwrap();
    assert!(!deployment_is_superseded(
        &rsi,
        "mixed",
        UpgradeRole::ControlPlane
    ));
}

#[test]
fn upgrade_refuses_directory_previous_before_stopping_worker() {
    let tmp = TestScratch::new("ops", "prev_dir_guard");
    let rsi = tmp.0.join("rsi");
    let units = tmp.0.join("units");
    let ctl_state = tmp.0.join("ctl-state");
    fs::create_dir_all(&units).unwrap();
    fs::create_dir_all(&ctl_state).unwrap();
    make_release(&rsi, "v1", true);
    make_release(&rsi, "v2", true);
    activate_release_links(&rsi, "v1", true).unwrap();
    fs::create_dir_all(rsi.join("previous")).unwrap();
    fs::write(ctl_state.join("spawn-serve.service.state"), "active\n").unwrap();
    fs::write(ctl_state.join("spawn-integrate.service.state"), "active\n").unwrap();
    let log_file = ctl_state.join("actions.log");
    let mock_ctl = tmp.0.join("mock-systemctl");
    write_stateful_mock_systemctl(&mock_ctl, &ctl_state, &log_file);
    let mock_curl = tmp.0.join("mock-curl");
    write_exec(&mock_curl, "#!/usr/bin/env bash\nprintf 200\n");

    let s = |v: &str| v.to_string();
    let code = run_upgrade(&[
        s("--rsi-dir"),
        rsi.to_string_lossy().into_owned(),
        s("--unit-dir"),
        units.to_string_lossy().into_owned(),
        s("--systemctl"),
        mock_ctl.to_string_lossy().into_owned(),
        s("--curl"),
        mock_curl.to_string_lossy().into_owned(),
        s("--probe-retries"),
        s("1"),
        s("--probe-interval"),
        s("0"),
        s("--skip-backup"),
        s("--role"),
        s("unified"),
        s("--units"),
        s("spawn-serve.service,spawn-integrate.service"),
        s("--version"),
        s("v2"),
    ]);
    assert_eq!(code, 1);
    assert_eq!(
        fs::read_to_string(ctl_state.join("spawn-integrate.service.state"))
            .unwrap()
            .trim(),
        "active"
    );
    let actions = fs::read_to_string(&log_file).unwrap_or_default();
    assert!(
        !actions.contains("stop spawn-integrate.service"),
        "{actions}"
    );
}

#[test]
fn partial_activation_failure_rolls_back_links_before_restarting_drained_worker() {
    let tmp = TestScratch::new("ops", "partial_act_rb");
    let rsi = tmp.0.join("rsi");
    let units = tmp.0.join("units");
    let ctl_state = tmp.0.join("ctl-state");
    fs::create_dir_all(&units).unwrap();
    fs::create_dir_all(&ctl_state).unwrap();

    make_release(&rsi, "v1", true);
    let v2 = make_release(&rsi, "v2", true);
    write_exec(&v2.join("spawn-extra"), "#!/usr/bin/env bash\necho extra\n");
    write_sums_for_dir(&v2);
    activate_release_links(&rsi, "v1", true).unwrap();
    // Inject bin/spawn-extra directory during stop so precheck passes and
    // activation flips `current -> releases/v2` before failing on bin/spawn-extra.
    fs::write(ctl_state.join("spawn-serve.service.state"), "active\n").unwrap();
    fs::write(ctl_state.join("spawn-integrate.service.state"), "active\n").unwrap();

    let log_file = ctl_state.join("actions.log");
    let mock_ctl = tmp.0.join("mock-systemctl");
    write_exec(
        &mock_ctl,
        &format!(
            r#"#!/usr/bin/env bash
set -euo pipefail
sd="{}"
lf="{}"
rsi="{}"
args=()
for a in "$@"; do
  case "$a" in --user|--job-mode=*) ;; *) args+=("$a") ;; esac
done
cmd="${{args[0]}}"
unit="${{args[${{#args[@]}}-1]:-}}"
case "$cmd" in
  is-active) [ "$(cat "$sd/$unit.state" 2>/dev/null || echo inactive)" = "active" ] ;;
  stop) mkdir -p "$rsi/bin/spawn-extra"; echo "stop $unit" >> "$lf"; echo inactive > "$sd/$unit.state" ;;
  restart) echo "restart $unit $(readlink "$rsi/current" || echo none)" >> "$lf"; echo active > "$sd/$unit.state" ;;
  show)
    prop=""; while [ "$#" -gt 0 ]; do if [ "$1" = "-p" ]; then prop=$2; shift 2; else shift; fi; done
    st="$(cat "$sd/$unit.state" 2>/dev/null || echo inactive)"
    case "$prop" in ActiveState) echo "$st";; SubState) [ "$st" = "active" ] && echo running || echo dead;; Result) echo success;; NRestarts) echo 0;; LoadState) echo loaded;; *) echo "";; esac ;;
  daemon-reload) exit 0 ;;
esac
"#,
            ctl_state.display(),
            log_file.display(),
            rsi.display()
        ),
    );
    let mock_curl = tmp.0.join("mock-curl");
    write_exec(&mock_curl, "#!/usr/bin/env bash\nprintf 200\n");

    let s = |v: &str| v.to_string();
    let code = run_upgrade(&[
        s("--rsi-dir"),
        rsi.to_string_lossy().into_owned(),
        s("--unit-dir"),
        units.to_string_lossy().into_owned(),
        s("--systemctl"),
        mock_ctl.to_string_lossy().into_owned(),
        s("--curl"),
        mock_curl.to_string_lossy().into_owned(),
        s("--probe-retries"),
        s("1"),
        s("--probe-interval"),
        s("0"),
        s("--skip-backup"),
        s("--role"),
        s("unified"),
        s("--units"),
        s("spawn-serve.service,spawn-integrate.service"),
        s("--version"),
        s("v2"),
    ]);
    assert_eq!(code, 3);
    assert_eq!(
        link_release_tag(&rsi.join("current")).as_deref(),
        Some("v1")
    );
    assert_eq!(
        fs::read_to_string(ctl_state.join("spawn-integrate.service.state"))
            .unwrap()
            .trim(),
        "active"
    );
    let actions = fs::read_to_string(&log_file).unwrap();
    assert!(
        actions.contains("restart spawn-integrate.service releases/v1"),
        "{actions}"
    );
    assert!(!actions.contains("releases/v2"), "{actions}");
}

#[test]
fn legacy_control_plane_rollback_succeeds_with_feature_contract_enabled() {
    let tmp = TestScratch::new("ops", "legacy_fc_rb");
    let rsi = tmp.0.join("rsi");
    let units = tmp.0.join("units");
    fs::create_dir_all(&units).unwrap();
    let tok = tmp.0.join("serve.token");
    fs::write(&tok, "fake-test-tok\n").unwrap();

    let legacy_spawn = b"#!/usr/bin/env bash\necho legacy-v0\n";
    write_exec(
        &rsi.join("bin/spawn"),
        std::str::from_utf8(legacy_spawn).unwrap(),
    );
    fs::create_dir_all(rsi.join("web")).unwrap();
    fs::write(rsi.join("web/index.html"), "<html>legacy</html>").unwrap();

    let v2 = rsi.join("releases/v2");
    fs::create_dir_all(v2.join("web/dist")).unwrap();
    write_exec(
        &v2.join("spawn"),
        "#!/usr/bin/env bash\nif [ \"${1:-}\" = \"init-db\" ]; then exit 1; fi\necho v2\n",
    );
    write_exec(
        &v2.join("spawn-node-gateway"),
        "#!/usr/bin/env bash\necho gw-v2\n",
    );
    fs::write(v2.join("web/dist/index.html"), "<html>v2</html>").unwrap();
    write_sums_for_dir(&v2);

    let mock_ctl = tmp.0.join("mock-systemctl");
    let mock_curl = tmp.0.join("mock-curl");
    write_exec(
        &mock_ctl,
        r#"#!/usr/bin/env bash
cmd=""
for a in "$@"; do
  case "$a" in --user|--job-mode=*) ;; *) cmd=$a; break ;; esac
done
case "$cmd" in
  is-active) exit 0 ;;
  show)
    prop=""
    while [ "$#" -gt 0 ]; do
      if [ "$1" = "-p" ]; then prop=$2; shift 2; else shift; fi
    done
    case "$prop" in
      ActiveState) echo active ;;
      SubState) echo running ;;
      Result) echo success ;;
      NRestarts) echo 0 ;;
      LoadState) echo loaded ;;
      *) echo "" ;;
    esac
    ;;
  restart|stop|daemon-reload) exit 0 ;;
esac
"#,
    );
    write_exec(&mock_curl, "#!/usr/bin/env bash\nprintf 200\n");

    let s = |v: &str| v.to_string();
    let code = run_upgrade(&[
        s("--rsi-dir"),
        rsi.to_string_lossy().into_owned(),
        s("--unit-dir"),
        units.to_string_lossy().into_owned(),
        s("--serve-token-file"),
        tok.to_string_lossy().into_owned(),
        s("--systemctl"),
        mock_ctl.to_string_lossy().into_owned(),
        s("--curl"),
        mock_curl.to_string_lossy().into_owned(),
        s("--probe-retries"),
        s("1"),
        s("--probe-interval"),
        s("0"),
        s("--skip-backup"),
        s("--role"),
        s("control-plane"),
        s("--version"),
        s("v2"),
    ]);
    assert_eq!(code, 3);
    assert_eq!(fs::read(rsi.join("bin/spawn")).unwrap(), legacy_spawn);
    assert_eq!(
        fs::read_to_string(rsi.join("web/index.html")).unwrap(),
        "<html>legacy</html>"
    );

    // Non-legacy release without feature-landings.json still fails strict FC probe.
    make_release(&rsi, "v1", true);
    activate_release_links(&rsi, "v1", false).unwrap();
    let mut env = OpsEnv::from_env();
    env.rsi_dir = rsi;
    env.systemctl = vec![mock_ctl.to_string_lossy().into_owned()];
    env.probe.serve_token_file = Some(tok);
    env.probe.curl_cmd = vec![mock_curl.to_string_lossy().into_owned()];
    let err = crate::ops::systemd::probe_health(
        &env,
        UpgradeRole::ControlPlane,
        &[s("spawn-serve.service")],
        1,
        0,
        "v1",
    )
    .unwrap_err();
    assert!(err.contains("fc: no .head v1"), "{err}");
}

#[test]
fn same_version_retry_without_previous_refuses_bin_dir_before_drain_and_recovers_on_failure() {
    let tmp = TestScratch::new("ops", "same_ver_retry");
    let (rsi, units, ctl_state) = (tmp.0.join("rsi"), tmp.0.join("units"), tmp.0.join("ctl"));
    fs::create_dir_all(&units).unwrap();
    fs::create_dir_all(&ctl_state).unwrap();
    let v2 = rsi.join("releases/v2");
    fs::create_dir_all(v2.join("web/dist")).unwrap();
    write_exec(
        &v2.join("spawn"),
        "#!/usr/bin/env bash\nif [ \"${1:-}\" = \"init-db\" ]; then exit 1; fi\necho v2\n",
    );
    write_exec(
        &v2.join("spawn-node-gateway"),
        "#!/usr/bin/env bash\necho gw-v2\n",
    );
    write_exec(&v2.join("spawn-extra"), "#!/usr/bin/env bash\necho extra\n");
    fs::write(v2.join("web/dist/index.html"), "<html>v2</html>").unwrap();
    write_sums_for_dir(&v2);
    activate_release_links(&rsi, "v2", false).unwrap();
    assert!(!rsi.join("previous").exists());
    let (log_file, mock_ctl, mock_curl) = (
        ctl_state.join("actions.log"),
        tmp.0.join("mock-ctl"),
        tmp.0.join("mock-curl"),
    );
    write_stateful_mock_systemctl(&mock_ctl, &ctl_state, &log_file);
    write_exec(&mock_curl, "#!/usr/bin/env bash\nprintf 200\n");
    let run_v2 = || {
        let s = |v: &str| v.to_string();
        run_upgrade(&[
            s("--rsi-dir"),
            rsi.to_string_lossy().into_owned(),
            s("--unit-dir"),
            units.to_string_lossy().into_owned(),
            s("--systemctl"),
            mock_ctl.to_string_lossy().into_owned(),
            s("--curl"),
            mock_curl.to_string_lossy().into_owned(),
            s("--probe-retries"),
            s("1"),
            s("--probe-interval"),
            s("0"),
            s("--skip-backup"),
            s("--role"),
            s("unified"),
            s("--units"),
            s("spawn-serve.service,spawn-integrate.service"),
            s("--version"),
            s("v2"),
        ])
    };
    fs::write(ctl_state.join("spawn-serve.service.state"), "active\n").unwrap();
    fs::write(ctl_state.join("spawn-integrate.service.state"), "active\n").unwrap();
    let _ = fs::remove_file(rsi.join("bin/spawn-extra"));
    fs::create_dir_all(rsi.join("bin/spawn-extra")).unwrap();
    assert_eq!(run_v2(), 1);
    assert_eq!(
        fs::read_to_string(ctl_state.join("spawn-integrate.service.state"))
            .unwrap()
            .trim(),
        "active"
    );
    assert!(
        !fs::read_to_string(&log_file)
            .unwrap_or_default()
            .contains("stop spawn-integrate.service")
    );
    fs::remove_dir(rsi.join("bin/spawn-extra")).unwrap();
    assert_eq!(run_v2(), 3);
    assert_eq!(
        link_release_tag(&rsi.join("current")).as_deref(),
        Some("v2")
    );
    assert_eq!(
        fs::read_to_string(ctl_state.join("spawn-integrate.service.state"))
            .unwrap()
            .trim(),
        "active"
    );
    assert!(
        fs::read_to_string(&log_file)
            .unwrap()
            .contains("restart spawn-integrate.service")
    );
}

#[test]
fn audit60_redact_line_handles_unicode_prefix_without_panic() {
    assert_eq!(redact_line("éhttp://example.com"), "é<url>");
    assert_eq!(redact_line("ok éhttps://u:p@host/x tail"), "ok é<url> tail");
}

#[test]
fn audit60_atomic_write_is_nofollow_atomic_and_synced() {
    let sc = TestScratch::new("ops", "audit60-atomic");
    let dest = sc.path().join("state.json");
    atomic_write(&dest, "one").unwrap();
    assert_eq!(fs::read_to_string(&dest).unwrap(), "one");
    assert_eq!(
        fs::symlink_metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o644
    );
    let victim = sc.path().join("victim");
    fs::write(&victim, "keep").unwrap();
    let link = sc.path().join("link.json");
    symlink(&victim, &link).unwrap();
    atomic_write(&link, "two").unwrap();
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    assert!(
        !fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&link).unwrap(), "two");
}

#[test]
fn audit60_is_gen_rejects_utf8_boundary_without_panic() {
    let hex = "0123456789abcdef0123456789abcdef01234567";
    let mut rest = "a".repeat(39);
    rest.push('é');
    rest.push_str(&"z".repeat(8));
    assert!(!is_gen("spawn", &format!("spawn-{rest}")));
    assert!(is_gen("spawn", &format!("spawn-{hex}-{rest}")));
}

#[test]
fn audit60_bearer_token_rejects_curl_config_escapes() {
    use crate::ops::credential_health::bearer_token;
    assert_eq!(
        bearer_token(Some("  Token_ABC-123\n")),
        Some("Token_ABC-123")
    );
    for bad in [
        "",
        "bad\\tok",
        "bad\"tok",
        "line\nbreak",
        "snowman\u{2603}",
        "nul\0x",
    ] {
        assert!(
            bearer_token(Some(bad)).is_none(),
            "expected rejection: {bad:?}"
        );
    }
}
