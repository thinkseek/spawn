//! `spawn features verify`: fail-closed pass rules, real runs, registry selection,
//! verifier digest, external/in-tree gates, nightly staging, and `--only` merge.

use std::path::{Path, PathBuf};

use serde_json::json;
use spawn_core::coord::{BaselineAttestationStatement, BaselineCheckResult, Sha256, Text};
use spawn_core::id::CommitId;
use spawn_node_proto::SigningKey;

use crate::missions::TempDirGuard;

use super::{
    cmd_verify, judge, merge, resolve_gate, resolve_web_node_modules, run, scenario_env, select,
    verifier_digest, web_deps_lock_sha,
};

fn scratch(tag: &str) -> TempDirGuard {
    TempDirGuard::create(&format!("spawn-fv-{tag}")).unwrap()
}

fn registry() -> Vec<u8> {
    serde_json::to_vec(&json!({"features": [
        {"id": "cap-a", "verification": {"check": {"kind": "check", "name": "x"}}},
        {"id": "cap-n", "verification": {"check": {"kind": "check", "name": "n"}}},
        {"id": "cap-b", "verification": {"check": {"kind": "test", "command": "true && true"}}},
        {"id": "cap-r", "verification": {"check": {"kind": "review"}}},
        {"id": "cap-none"},
    ]}))
    .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = spawn_host::test_git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn init_repo(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    for (rel, text) in files {
        write(&repo, rel, text);
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    repo
}

fn verify_args(repo: &Path, commit: &str, extra: &[&str]) -> Vec<String> {
    let mut a = vec![
        "--commit",
        commit,
        "--repo",
        repo.to_str().unwrap(),
        "--dry-run",
    ];
    a.extend_from_slice(extra);
    a.into_iter().map(str::to_string).collect()
}

fn gate_digest(scenarios: &Path, gate: &Path) -> Sha256 {
    let scenarios = spawn_cas::scenarios_sha256(scenarios).unwrap();
    let gate = crate::feature_landings::sha256_file_hex(gate).unwrap();
    let mut preimage = b"spawn-gate-verifier-v1".to_vec();
    for hex in [&scenarios, &gate] {
        preimage.extend_from_slice(
            format!("sha256:{hex}")
                .parse::<Sha256>()
                .unwrap()
                .as_bytes(),
        );
    }
    Sha256::of(&preimage)
}

fn result(id: &str, passed: bool) -> BaselineCheckResult {
    BaselineCheckResult {
        id: id.into(),
        check_digest: Sha256::of(id.as_bytes()),
        exit: i32::from(!passed),
        passed,
        tests: 1,
        output_digest: Sha256::of(b"out"),
    }
}

fn statement_at(
    results: Vec<BaselineCheckResult>,
    issued_at_ms: Option<i64>,
) -> BaselineAttestationStatement {
    BaselineAttestationStatement {
        commit: CommitId::new("ab".repeat(20)).unwrap(),
        registry_digest: Sha256::of(b"registry"),
        verifier_digest: Sha256::of(b"verifier"),
        signer: Text::new("orb-gate").unwrap(),
        issued_at_ms,
        results,
    }
}

fn stored(key: &SigningKey, st: &BaselineAttestationStatement) -> serde_json::Value {
    let bytes = st.encode().unwrap();
    json!({ "statement": String::from_utf8(bytes.clone()).unwrap(), "signature": key.sign_b64u(&bytes) })
}

#[test]
fn judge_run_env_and_selection_contract() {
    let cargo = "cargo test -p a && cargo test -p b";
    let ok = "test result: ok. 3 passed; 0 failed\ntest result: ok. 4 passed; 0 failed\n";
    let node = "node --test web/test/a.test.ts";
    for (kind, cmd, exit, out, want) in [
        ("test", cargo, 0, ok, (true, 7)),
        (
            "test",
            cargo,
            0,
            "test result: ok. 0 passed; 0 failed; 0 ignored\n",
            (false, 0),
        ),
        ("test", cargo, 0, "no output", (false, 0)),
        ("test", cargo, 101, ok, (false, 7)),
        (
            "test",
            node,
            0,
            "# tests 2\n# pass 2\n# fail 0\n",
            (true, 2),
        ),
        ("test", node, 0, "# tests 0\n# pass 0\n", (false, 0)),
        (
            "test",
            node,
            0,
            "ℹ tests 41\nℹ pass 41\nℹ fail 0\n",
            (true, 41),
        ),
        ("test", node, 0, "ℹ tests 0\nℹ pass 0\n", (false, 0)),
        ("scenario", "check-web", 0, "built\n", (true, 0)),
        (
            "scenario",
            "check-schema-upgrade",
            0,
            "check-schema-upgrade: no base tree: nothing to check\n",
            (false, 0),
        ),
        (
            "scenario",
            "check-test-gate",
            0,
            "the gate and its tests are the base's: not run\n",
            (false, 0),
        ),
        (
            "scenario",
            "check-test-gate",
            0,
            "note: no non-UTF-8 locale: the non-UTF-8 revision case is not run\n",
            (true, 0),
        ),
        (
            "test",
            "python3 scripts/check-docs.py",
            0,
            "ok\n",
            (true, 0),
        ),
    ] {
        assert_eq!(judge(kind, cmd, exit, out), want, "{cmd} exit={exit}");
    }
    for exit in [2, 6, 124, -1] {
        assert_eq!(judge("check", "clippy", exit, "ok\n"), (false, 0));
    }

    let dir = scratch("run");
    let argv = |s: &str| vec!["-c".into(), s.into()];
    for code in [2, 6] {
        let (exit, out) = run(&dir.path, &argv(&format!("echo hi; exit {code}")), None).unwrap();
        assert_eq!(
            (exit, out.as_slice(), judge("test", "sh", exit, "hi").0),
            (code, b"hi\n".as_slice(), false)
        );
    }
    let probe = argv("echo out; echo err >&2; echo \"base=${SPAWN_BASELINE_TREE-unset}\"");
    let (exit, out) = run(&dir.path, &probe, None).unwrap();
    assert_eq!(
        (exit, String::from_utf8_lossy(&out).as_ref()),
        (0, "out\nerr\nbase=unset\n")
    );
    assert!(
        String::from_utf8_lossy(&run(&dir.path, &probe, Some(Path::new("/b"))).unwrap().1)
            .ends_with("base=/b\n")
    );
}

#[test]
fn scenario_env_and_selection_contract() {
    use std::ffi::OsStr;
    // Scenario env drops leaked vars and defaults SPAWN_BIN.
    let envs = |bin: Option<&str>| {
        let mut cmd = std::process::Command::new("true");
        scenario_env(&mut cmd, bin.map(str::to_string));
        cmd.get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(OsStr::to_os_string)))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let exe = std::env::current_exe().unwrap();
    let real = std::fs::canonicalize(&exe).unwrap_or(exe).into_os_string();
    for bin in [None, Some(""), Some(" \t")] {
        let set = envs(bin);
        for k in [
            "SPAWN_BASELINE_TREE",
            "SPAWN_SERVE_LOCAL_OPEN",
            "SPAWN_SERVE_OPEN_NETWORKS",
        ] {
            assert_eq!(set.get(OsStr::new(k)), Some(&None));
        }
        assert_eq!(set.get(OsStr::new("SPAWN_BIN")), Some(&Some(real.clone())));
    }
    assert_eq!(
        envs(Some("/opt/spawn/bin/spawn")).get(OsStr::new("SPAWN_BIN")),
        None
    );

    // Selection takes runnable checks and refuses non-runnable/missing IDs.
    let all = select(&registry(), &[]).unwrap();
    assert_eq!(
        all.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(),
        ["cap-a", "cap-n", "cap-b"]
    );
    assert_eq!(
        (
            all[2].1,
            select(&registry(), &["cap-b".into()]).unwrap().len()
        ),
        ("test", 1)
    );
    for bad in ["cap-r", "cap-none", "cap-missing"] {
        assert!(select(&registry(), &[bad.into()]).is_err());
    }
}

#[test]
fn verifier_digest_dry_run_external_gate_and_nightly_contract() {
    // 1. In-tree dry-run, controller needs, verifier digest, vacuous failure.
    let d1 = scratch("repo");
    let reg_s = String::from_utf8(registry()).unwrap();
    let needy = "# needs: controller:web/node_modules/\nctl=$(cd \"$(dirname \"$0\")/../..\" && pwd)\n[ \"$ctl\" != \"$(pwd)\" ] && [ -f \"$ctl/web/node_modules/m\" ]\n";
    let repo = init_repo(
        &d1.path,
        &[
            ("docs/feature-map/registry.json", &reg_s),
            ("rsi/scenarios/check-x.sh", "echo checked\n"),
            ("rsi/scenarios/check-n.sh", needy),
            ("scripts/rsi/gate.sh", "#!/bin/sh\n"),
            ("web/package.json", "{}\n"),
        ],
    );
    write(
        &repo,
        "web/node_modules/m",
        "untracked, the controller's only\n",
    );
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let sc = repo.join("rsi/scenarios");
    assert_eq!(
        verifier_digest(&repo, &sc).unwrap(),
        gate_digest(&sc, &repo.join("scripts/rsi/gate.sh"))
    );
    assert_eq!(cmd_verify(&verify_args(&repo, &head, &[])).unwrap(), 0);
    assert!(cmd_verify(&verify_args(&repo, &head, &["--only", "cap-r"])).is_err());
    write(&repo, "rsi/scenarios/check-x.sh", "echo 'not run'\n");
    git(&repo, &["commit", "-qam", "vacuous"]);
    assert_eq!(cmd_verify(&verify_args(&repo, "HEAD", &[])).unwrap(), 1);

    // 2. External --gate binds controller digest & sets SPAWN_BASELINE_TREE to commit^; resolve_gate precedence.
    let d2 = scratch("external");
    let reg_x = json!({"features": [{"id": "cap-x", "verification": {"check": {"kind": "check", "name": "x"}}}]}).to_string();
    let repo2 = init_repo(
        &d2.path,
        &[
            ("docs/feature-map/registry.json", &reg_x),
            ("rsi/scenarios/check-x.sh", "exit 1\n"),
            ("scripts/rsi/gate.sh", "#!/bin/sh\n"),
            ("version", "one\n"),
        ],
    );
    write(&repo2, "version", "two\n");
    git(&repo2, &["commit", "-qam", "two"]);
    let ctl = d2.path.join("ctl");
    write(
        &ctl,
        "rsi/scenarios/check-x.sh",
        "[ \"$(cat \"$SPAWN_BASELINE_TREE/version\")\" = one ] && [ \"$(cat version)\" = two ]\n",
    );
    write(
        &ctl,
        "scripts/rsi/gate.sh",
        "#!/bin/sh\n# the controller's gate\n",
    );
    let ext_sc = ctl.join("rsi/scenarios");
    assert_eq!(
        verifier_digest(&repo2, &ext_sc).unwrap(),
        gate_digest(&ext_sc, &ctl.join("scripts/rsi/gate.sh"))
    );
    let gate_s = ext_sc.to_str().unwrap();
    assert_eq!(
        cmd_verify(&verify_args(&repo2, "HEAD", &["--gate", gate_s])).unwrap(),
        0
    );
    assert_eq!(cmd_verify(&verify_args(&repo2, "HEAD", &[])).unwrap(), 1);
    assert!(
        cmd_verify(&verify_args(
            &repo2,
            "HEAD",
            &["--gate", d2.path.join("missing").to_str().unwrap()]
        ))
        .is_err()
    );
    let mission = || Some(ext_sc.clone());
    assert_eq!(resolve_gate(None, &repo2, mission).unwrap(), None);
    assert_eq!(
        resolve_gate(Some(gate_s.into()), &repo2, mission).unwrap(),
        Some(std::fs::canonicalize(&ext_sc).unwrap())
    );
    let bare = d2.path.join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    assert_eq!(resolve_gate(None, &bare, mission).unwrap(), Some(ext_sc));
}

#[test]
fn in_tree_skip_and_nightly_staging_contract() {
    // 3. In-tree scripts never get SPAWN_BASELINE_TREE; nightly scenarios using ../.. stage at
    // scenarios root while those using ../../.. run in place under rsi/scenarios/nightly/.
    let d3 = scratch("in-tree-base");
    let reg_opt = json!({"features": [
        {"id": "cap-opt", "verification": {"check": {"kind": "check", "name": "opt"}}},
        {"id": "cap-nightly", "verification": {"check": {"kind": "scenario", "name": "nightly/demo"}}},
        {"id": "cap-nightly-deep", "verification": {"check": {"kind": "scenario", "name": "nightly/deep"}}},
    ]}).to_string();
    let repo3 = init_repo(
        &d3.path,
        &[
            ("docs/feature-map/registry.json", &reg_opt),
            (
                "rsi/scenarios/check-opt.sh",
                "if [ -n \"${SPAWN_BASELINE_TREE-}\" ]; then echo 'check-opt: not run'; else echo ran; fi\n",
            ),
            (
                "rsi/scenarios/nightly/demo.sh",
                "ctl=$(cd \"$(dirname \"$0\")/../..\" && pwd)\n[ -f \"$ctl/docs/feature-map/registry.json\" ]\necho nightly-ok\n",
            ),
            (
                "rsi/scenarios/nightly/deep.sh",
                "ctl=$(cd \"$(dirname \"$0\")/../../..\" && pwd)\n[ \"$(basename \"$(dirname \"$0\")\")\" = nightly ] && [ -f \"$ctl/docs/feature-map/registry.json\" ]\necho nightly-deep-ok\n",
            ),
            ("scripts/rsi/gate.sh", "#!/bin/sh\n"),
            ("version", "one\n"),
        ],
    );
    write(&repo3, "version", "two\n");
    git(&repo3, &["commit", "-qam", "two"]);
    assert_eq!(
        cmd_verify(&verify_args(&repo3, "HEAD", &["--only", "cap-opt"])).unwrap(),
        0
    );
    assert_eq!(
        cmd_verify(&verify_args(&repo3, "HEAD", &["--only", "cap-nightly"])).unwrap(),
        0
    );
    assert_eq!(
        cmd_verify(&verify_args(
            &repo3,
            "HEAD",
            &["--only", "cap-nightly-deep"]
        ))
        .unwrap(),
        0
    );
}

#[test]
fn only_runs_merge_into_a_verified_stored_attestation_and_refuse_tampering() {
    let key = SigningKey::from_seed(&[7; 32]).unwrap();
    let pubkey = key.public_key().0;
    let old = statement_at(
        vec![result("cap-a", true), result("cap-c", false)],
        Some(1_000_000),
    );
    let old_row = stored(&key, &old);
    let fresh = statement_at(
        vec![result("cap-b", true), result("cap-c", true)],
        Some(2_000_000),
    );

    let merged = merge(&old_row, fresh.clone(), &pubkey).unwrap();
    assert_eq!(
        merged
            .results
            .iter()
            .map(|r| (r.id.as_str(), r.passed))
            .collect::<Vec<_>>(),
        [("cap-a", true), ("cap-b", true), ("cap-c", true)]
    );
    assert!(merged.issued_at_ms == Some(1_000_000) && merged.encode().is_ok());

    let refreshed = merge(
        &old_row,
        statement_at(
            vec![result("cap-a", true), result("cap-c", true)],
            Some(3_000_000),
        ),
        &pubkey,
    )
    .unwrap();
    assert_eq!(refreshed.issued_at_ms, Some(3_000_000));

    let legacy_row = stored(&key, &statement_at(vec![result("cap-a", true)], None));
    assert_eq!(
        merge(&legacy_row, fresh.clone(), &pubkey)
            .unwrap()
            .issued_at_ms,
        None
    );
    assert_eq!(
        merge(&serde_json::Value::Null, fresh.clone(), &pubkey).unwrap(),
        fresh
    );

    let mut tampered = old_row.clone();
    tampered["statement"] = json!(
        old_row["statement"]
            .as_str()
            .unwrap()
            .replace("\"passed\":false", "\"passed\":true")
    );
    let other_row = stored(&SigningKey::from_seed(&[8; 32]).unwrap(), &old);
    let mut moved = old.clone();
    moved.registry_digest = Sha256::of(b"another registry");
    let mut resigned = old;
    resigned.signer = Text::new("someone-else").unwrap();
    for bad in [
        tampered,
        other_row,
        stored(&key, &moved),
        stored(&key, &resigned),
    ] {
        assert!(merge(&bad, fresh.clone(), &pubkey).is_err());
    }
}

#[test]
fn web_node_modules_resolution_precedence_and_lock_match() {
    let dir = scratch("web-nm");
    let root = &dir.path;
    let abs = root.join("repo");
    let tree = root.join("tree");
    std::fs::create_dir_all(&abs).unwrap();
    std::fs::create_dir_all(&tree).unwrap();
    assert_eq!(resolve_web_node_modules(&abs, None, &tree, None, &[]), None);

    write(&tree, "web/package.json", "{\"name\":\"w\"}\n");
    write(&tree, "web/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    let sha_no_ws = web_deps_lock_sha(&tree).unwrap();
    write(&tree, "web/pnpm-workspace.yaml", "packages: []\n");
    let sha_with_ws = web_deps_lock_sha(&tree).unwrap();
    assert_ne!(sha_no_ws, sha_with_ws);

    // 1. Lockfile-keyed cache requires .complete + matching .pnpm/lock.yaml.
    let cache = root.join("cache");
    let slot = cache.join("web-deps").join(&sha_with_ws);
    write(&slot, "node_modules/.pnpm/lock.yaml", "wrong\n");
    let caches = std::slice::from_ref(&cache);
    assert_eq!(
        resolve_web_node_modules(&abs, None, &tree, None, caches),
        None
    );
    write(
        &slot,
        "node_modules/.pnpm/lock.yaml",
        "lockfileVersion: '9.0'\n",
    );
    assert_eq!(
        resolve_web_node_modules(&abs, None, &tree, None, caches),
        None
    );
    write(&slot, ".complete", "");
    let cached_nm = std::fs::canonicalize(slot.join("node_modules")).unwrap();
    assert_eq!(
        resolve_web_node_modules(&abs, None, &tree, None, caches),
        Some(cached_nm.clone())
    );

    // 2. SPAWN_WEB_NODE_MODULES overrides cache only when .pnpm/lock.yaml matches.
    let env_bad = root.join("env-bad-nm");
    write(&env_bad, ".pnpm/lock.yaml", "mismatch\n");
    assert_eq!(
        resolve_web_node_modules(&abs, None, &tree, env_bad.to_str(), caches),
        Some(cached_nm)
    );
    let env_good = root.join("env-good-nm");
    write(&env_good, ".pnpm/lock.yaml", "lockfileVersion: '9.0'\n");
    assert_eq!(
        resolve_web_node_modules(&abs, None, &tree, env_good.to_str(), caches),
        Some(std::fs::canonicalize(&env_good).unwrap())
    );

    // 3. External --gate controller web/node_modules overrides env and cache.
    let ctl_sc = root.join("ctl/rsi/scenarios");
    let ctl_nm = root.join("ctl/web/node_modules");
    std::fs::create_dir_all(&ctl_sc).unwrap();
    std::fs::create_dir_all(&ctl_nm).unwrap();
    assert_eq!(
        resolve_web_node_modules(&abs, Some(&ctl_sc), &tree, env_good.to_str(), caches),
        Some(ctl_nm)
    );

    // 4. Repo web/node_modules takes highest precedence.
    let repo_nm = abs.join("web/node_modules");
    std::fs::create_dir_all(&repo_nm).unwrap();
    assert_eq!(
        resolve_web_node_modules(&abs, Some(&ctl_sc), &tree, env_good.to_str(), caches),
        Some(repo_nm)
    );
}

#[test]
fn external_gate_supplies_web_node_modules_for_cmd_verify() {
    let dir = scratch("web-nm-ext");
    let root = &dir.path;
    let reg = json!({
        "features": [{
            "id": "cap-web-test",
            "verification": {"check": {"kind": "test", "command": "test -f web/node_modules/m && echo '# pass 1'"}}
        }]
    })
    .to_string();
    let repo = init_repo(
        &root.join("e2e"),
        &[
            ("docs/feature-map/registry.json", &reg),
            ("web/package.json", "{}\n"),
        ],
    );
    let ext_ctl = root.join("ext-ctl");
    write(&ext_ctl, "rsi/scenarios/check-noop.sh", "echo ok\n");
    write(&ext_ctl, "scripts/rsi/gate.sh", "#!/bin/sh\n");
    write(&ext_ctl, "web/node_modules/m", "ok\n");
    let ext_sc = ext_ctl.join("rsi/scenarios");
    assert_eq!(
        cmd_verify(&verify_args(
            &repo,
            "HEAD",
            &["--gate", ext_sc.to_str().unwrap(), "--only", "cap-web-test"]
        ))
        .unwrap(),
        0
    );
}
