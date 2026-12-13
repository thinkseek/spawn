//! `spawn features verify`: the fail-closed pass rules, real runs, the
//! registry selection, the gate's verifier digest, and the safe `--only`
//! merge of a stored attestation.

use std::path::Path;

use serde_json::json;
use spawn_core::coord::{BaselineAttestationStatement, BaselineCheckResult, Sha256, Text};
use spawn_core::id::CommitId;
use spawn_node_proto::SigningKey;

use crate::missions::TempDirGuard;

use super::{cmd_verify, judge, merge, resolve_gate, run, scenario_env, select, verifier_digest};

fn scratch(tag: &str) -> TempDirGuard {
    TempDirGuard::create(&format!("spawn-fv-{tag}")).unwrap()
}

#[test]
fn cargo_and_node_runs_need_a_positive_test_count() {
    let cargo = "cargo test -p a && cargo test -p b";
    let ok = "test result: ok. 3 passed; 0 failed\ntest result: ok. 4 passed; 0 failed\n";
    assert_eq!(judge("test", cargo, 0, ok), (true, 7));
    let zero = "test result: ok. 0 passed; 0 failed; 0 ignored\n";
    assert_eq!(judge("test", cargo, 0, zero), (false, 0));
    assert_eq!(judge("test", cargo, 0, "no output"), (false, 0));
    let node = "node --test web/test/a.test.ts";
    assert_eq!(
        judge("test", node, 0, "# tests 2\n# pass 2\n# fail 0\n"),
        (true, 2)
    );
    assert_eq!(judge("test", node, 0, "# tests 0\n# pass 0\n"), (false, 0));
    assert_eq!(
        judge("test", node, 0, "ℹ tests 41\nℹ pass 41\nℹ fail 0\n"),
        (true, 41)
    );
    assert_eq!(judge("test", node, 0, "ℹ tests 0\nℹ pass 0\n"), (false, 0));
    assert_eq!(judge("test", cargo, 101, ok), (false, 7));
}

#[test]
fn scripts_must_exit_zero_without_a_vacuous_skip() {
    assert_eq!(judge("scenario", "check-web", 0, "built\n"), (true, 0));
    let skipped = "check-schema-upgrade: no base tree: nothing to check\n";
    assert_eq!(
        judge("scenario", "check-schema-upgrade", 0, skipped),
        (false, 0)
    );
    let not_run = "the gate and its tests are the base's: not run\n";
    assert_eq!(judge("scenario", "check-test-gate", 0, not_run), (false, 0));
    let partial = "note: no non-UTF-8 locale: the non-UTF-8 revision case is not run\n";
    assert_eq!(judge("scenario", "check-test-gate", 0, partial), (true, 0));
    assert_eq!(
        judge("test", "python3 scripts/check-docs.py", 0, "ok\n"),
        (true, 0)
    );
    for exit in [2, 6, 124, -1] {
        assert_eq!(
            judge("check", "clippy", exit, "ok\n"),
            (false, 0),
            "exit {exit}"
        );
    }
}

#[test]
fn real_runs_report_exit_codes_and_never_inherit_a_baseline_tree() {
    let dir = scratch("run");
    let argv = |script: &str| vec!["-c".to_string(), script.to_string()];
    for code in [2, 6] {
        let (exit, output) = run(&dir.path, &argv(&format!("echo hi; exit {code}")), None).unwrap();
        assert_eq!((exit, output.as_slice()), (code, b"hi\n".as_slice()));
        assert!(!judge("test", "sh", exit, "hi").0);
    }
    let probe = argv("echo out; echo err >&2; echo \"base=${SPAWN_BASELINE_TREE-unset}\"");
    let (exit, output) = run(&dir.path, &probe, None).unwrap();
    assert_eq!(exit, 0);
    assert_eq!(String::from_utf8_lossy(&output), "out\nerr\nbase=unset\n");
    let (_, output) = run(&dir.path, &probe, Some(Path::new("/b"))).unwrap();
    assert!(String::from_utf8_lossy(&output).ends_with("base=/b\n"));
}

#[test]
fn scenarios_drop_host_serve_networks_and_default_spawn_bin_to_this_binary() {
    use std::ffi::OsStr;
    let envs = |spawn_bin: Option<&str>| {
        let mut command = std::process::Command::new("true");
        scenario_env(&mut command, spawn_bin.map(str::to_string));
        let envs: Vec<_> = command.get_envs().collect();
        envs.iter()
            .map(|(k, v)| (k.to_os_string(), v.map(OsStr::to_os_string)))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let exe = std::env::current_exe().unwrap();
    let real = std::fs::canonicalize(&exe).unwrap_or(exe).into_os_string();
    for spawn_bin in [None, Some(""), Some(" \t")] {
        let set = envs(spawn_bin);
        for leaked in [
            "SPAWN_BASELINE_TREE",
            "SPAWN_SERVE_LOCAL_OPEN",
            "SPAWN_SERVE_OPEN_NETWORKS",
        ] {
            assert_eq!(set.get(OsStr::new(leaked)), Some(&None), "{leaked}");
        }
        assert_eq!(set.get(OsStr::new("SPAWN_BIN")), Some(&Some(real.clone())));
    }
    // A host `SPAWN_BIN` is inherited untouched.
    assert_eq!(
        envs(Some("/opt/spawn/bin/spawn")).get(OsStr::new("SPAWN_BIN")),
        None
    );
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

#[test]
fn selection_takes_runnable_checks_and_refuses_unknown_only_ids() {
    let all = select(&registry(), &[]).unwrap();
    let ids: Vec<&str> = all.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(ids, ["cap-a", "cap-n", "cap-b"]);
    assert_eq!(all[2].1, "test");
    let only = select(&registry(), &["cap-b".to_string()]).unwrap();
    assert_eq!(only.len(), 1);
    for bad in ["cap-r", "cap-none", "cap-missing"] {
        assert!(select(&registry(), &[bad.to_string()]).is_err(), "{bad}");
    }
}

/// The test's own git: [`spawn_host::test_git_command`], which no setting
/// of the host's git configuration reaches (a host that signs every commit
/// cannot hang it) and which supplies the committer identity.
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

#[test]
fn the_verifier_digest_is_the_gates_and_dry_runs_judge_an_exported_commit() {
    let dir = scratch("repo");
    let repo = dir.path.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(
        &repo,
        "docs/feature-map/registry.json",
        &String::from_utf8(registry()).unwrap(),
    );
    write(&repo, "rsi/scenarios/check-x.sh", "echo checked\n");
    let needy = "# needs: controller:web/node_modules/\nctl=$(cd \"$(dirname \"$0\")/../..\" && pwd)\n\
                 [ \"$ctl\" != \"$(pwd)\" ] && [ -f \"$ctl/web/node_modules/m\" ]\n";
    write(&repo, "rsi/scenarios/check-n.sh", needy);
    write(&repo, "scripts/rsi/gate.sh", "#!/bin/sh\n");
    write(&repo, "web/package.json", "{}\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    write(
        &repo,
        "web/node_modules/m",
        "untracked, the controller's only\n",
    );
    let head = git(&repo, &["rev-parse", "HEAD"]);

    let scenarios = repo.join("rsi/scenarios");
    let expected = gate_digest(&scenarios, &repo.join("scripts/rsi/gate.sh"));
    assert_eq!(verifier_digest(&repo, &scenarios).unwrap(), expected);

    let args = |extra: &[&str]| -> Vec<String> {
        let mut args = vec![
            "--commit",
            &head,
            "--repo",
            repo.to_str().unwrap(),
            "--dry-run",
        ];
        args.extend_from_slice(extra);
        args.into_iter().map(str::to_string).collect()
    };
    assert_eq!(cmd_verify(&args(&[])).unwrap(), 0);
    assert!(cmd_verify(&args(&["--only", "cap-r"])).is_err());
    write(&repo, "rsi/scenarios/check-x.sh", "echo 'not run'\n");
    git(&repo, &["commit", "-qam", "vacuous"]);
    let vacuous: Vec<String> = [
        "--commit",
        "HEAD",
        "--repo",
        repo.to_str().unwrap(),
        "--dry-run",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(cmd_verify(&vacuous).unwrap(), 1, "a vacuous script fails");
}

/// `sha256("spawn-gate-verifier-v1" || tree_sha256_v1(scenarios) || sha256(gate))`.
fn gate_digest(scenarios: &Path, gate: &Path) -> Sha256 {
    let scenarios = spawn_cas::scenarios_sha256(scenarios).unwrap();
    let gate = crate::feature_landings::sha256_file_hex(gate).unwrap();
    let mut preimage = b"spawn-gate-verifier-v1".to_vec();
    for hex in [&scenarios, &gate] {
        let digest = format!("sha256:{hex}").parse::<Sha256>().unwrap();
        preimage.extend_from_slice(digest.as_bytes());
    }
    Sha256::of(&preimage)
}

/// An external controller's `--gate <ctl>/rsi/scenarios`: its digest binds the
/// controller's own gate script, its scripts run in place on the commit, and a
/// script reading `SPAWN_BASELINE_TREE` sees `commit^`.
#[test]
fn an_external_gate_runs_its_own_scenarios_against_the_parent_tree() {
    let dir = scratch("external");
    let (repo, ctl) = (dir.path.join("repo"), dir.path.join("ctl"));
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    let reg = json!({"features": [
        {"id": "cap-x", "verification": {"check": {"kind": "check", "name": "x"}}},
    ]});
    write(&repo, "docs/feature-map/registry.json", &reg.to_string());
    write(&repo, "rsi/scenarios/check-x.sh", "exit 1\n");
    write(&repo, "scripts/rsi/gate.sh", "#!/bin/sh\n");
    write(&repo, "version", "one\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    write(&repo, "version", "two\n");
    git(&repo, &["commit", "-qam", "two"]);
    let probe =
        "[ \"$(cat \"$SPAWN_BASELINE_TREE/version\")\" = one ] && [ \"$(cat version)\" = two ]\n";
    write(&ctl, "rsi/scenarios/check-x.sh", probe);
    write(
        &ctl,
        "scripts/rsi/gate.sh",
        "#!/bin/sh\n# the controller's gate\n",
    );

    let scenarios = ctl.join("rsi/scenarios");
    let expected = gate_digest(&scenarios, &ctl.join("scripts/rsi/gate.sh"));
    assert_eq!(verifier_digest(&repo, &scenarios).unwrap(), expected);
    let args = |extra: &[&str]| -> Vec<String> {
        let mut args = vec![
            "--commit",
            "HEAD",
            "--repo",
            repo.to_str().unwrap(),
            "--dry-run",
        ];
        args.extend_from_slice(extra);
        args.into_iter().map(str::to_string).collect()
    };
    let gate = scenarios.to_str().unwrap();
    assert_eq!(cmd_verify(&args(&["--gate", gate])).unwrap(), 0);
    assert_eq!(
        cmd_verify(&args(&[])).unwrap(),
        1,
        "the in-tree script fails"
    );
    let missing = dir.path.join("missing");
    assert!(cmd_verify(&args(&["--gate", missing.to_str().unwrap()])).is_err());

    // The mission's gate never overrides a commit's own `rsi/scenarios`; it
    // only stands in for a tree without one, and `--gate` always wins.
    let mission = || Some(scenarios.clone());
    assert_eq!(resolve_gate(None, &repo, mission).unwrap(), None);
    let explicit = resolve_gate(Some(gate.to_string()), &repo, mission).unwrap();
    assert_eq!(explicit, Some(std::fs::canonicalize(&scenarios).unwrap()));
    let bare = dir.path.join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    assert_eq!(
        resolve_gate(None, &bare, mission).unwrap(),
        Some(scenarios.clone())
    );
}

#[test]
fn in_tree_skip_optimization_scripts_do_not_receive_a_baseline_tree() {
    let dir = scratch("in-tree-base");
    let repo = dir.path.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    let reg = json!({"features": [
        {"id": "cap-opt", "verification": {"check": {"kind": "check", "name": "opt"}}},
    ]});
    write(&repo, "docs/feature-map/registry.json", &reg.to_string());
    let probe = "if [ -n \"${SPAWN_BASELINE_TREE-}\" ]; then echo 'check-opt: not run'; \
                 else echo ran; fi\n";
    write(&repo, "rsi/scenarios/check-opt.sh", probe);
    write(&repo, "scripts/rsi/gate.sh", "#!/bin/sh\n");
    write(&repo, "version", "one\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "one"]);
    write(&repo, "version", "two\n");
    git(&repo, &["commit", "-qam", "two"]);
    let args = [
        "--commit",
        "HEAD",
        "--repo",
        repo.to_str().unwrap(),
        "--dry-run",
    ];
    let args: Vec<String> = args.into_iter().map(str::to_string).collect();
    assert_eq!(cmd_verify(&args).unwrap(), 0, "in-tree scripts run in full");
}

fn result(id: &str, passed: bool) -> BaselineCheckResult {
    BaselineCheckResult {
        id: id.to_string(),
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

fn row(statement: &str, signature: &str) -> serde_json::Value {
    json!({ "statement": statement, "signature": signature })
}

fn stored(key: &SigningKey, statement: &BaselineAttestationStatement) -> (String, String) {
    let bytes = statement.encode().unwrap();
    let signature = key.sign_b64u(&bytes);
    (String::from_utf8(bytes).unwrap(), signature)
}

#[test]
fn only_runs_merge_into_a_verified_stored_attestation_and_refuse_tampering() {
    let key = SigningKey::from_seed(&[7; 32]).unwrap();
    let pubkey = key.public_key().0;
    let old = statement_at(
        vec![result("cap-a", true), result("cap-c", false)],
        Some(1_000_000),
    );
    let (text, sig) = stored(&key, &old);
    let fresh = statement_at(
        vec![result("cap-b", true), result("cap-c", true)],
        Some(2_000_000),
    );

    let merged = merge(&row(&text, &sig), fresh.clone(), &pubkey).unwrap();
    let ids: Vec<(&str, bool)> = merged
        .results
        .iter()
        .map(|r| (r.id.as_str(), r.passed))
        .collect();
    assert_eq!(ids, [("cap-a", true), ("cap-b", true), ("cap-c", true)]);
    assert_eq!(
        merged.issued_at_ms,
        Some(1_000_000),
        "partial --only merge must not silently refresh timestamp of carried-over cap-a"
    );
    assert!(merged.encode().is_ok());
    let full_refresh = statement_at(
        vec![result("cap-a", true), result("cap-c", true)],
        Some(3_000_000),
    );
    let refreshed = merge(&row(&text, &sig), full_refresh, &pubkey).unwrap();
    assert_eq!(
        refreshed.issued_at_ms,
        Some(3_000_000),
        "re-running all stored checks advances issued_at_ms"
    );
    let legacy = statement_at(vec![result("cap-a", true)], None);
    let (legacy_text, legacy_sig) = stored(&key, &legacy);
    let merged_legacy = merge(&row(&legacy_text, &legacy_sig), fresh.clone(), &pubkey).unwrap();
    assert_eq!(
        merged_legacy.issued_at_ms, None,
        "carrying over a legacy untimestamped result never fabricates issued_at_ms"
    );
    assert_eq!(
        merge(&serde_json::Value::Null, fresh.clone(), &pubkey).unwrap(),
        fresh
    );

    let tampered = text.replace("\"passed\":false", "\"passed\":true");
    assert!(merge(&row(&tampered, &sig), fresh.clone(), &pubkey).is_err());
    let other = SigningKey::from_seed(&[8; 32]).unwrap();
    let (other_text, other_sig) = stored(&other, &old);
    assert!(merge(&row(&other_text, &other_sig), fresh.clone(), &pubkey).is_err());
    let mut moved = old.clone();
    moved.registry_digest = Sha256::of(b"another registry");
    let (moved_text, moved_sig) = stored(&key, &moved);
    assert!(merge(&row(&moved_text, &moved_sig), fresh.clone(), &pubkey).is_err());
    let mut resigned = old;
    resigned.signer = Text::new("someone-else").unwrap();
    let (re_text, re_sig) = stored(&key, &resigned);
    assert!(merge(&row(&re_text, &re_sig), fresh, &pubkey).is_err());
}

#[test]
fn nightly_scenarios_stage_at_scenarios_root_so_controller_resolves() {
    let dir = scratch("nightly");
    let repo = dir.path.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    let reg = json!({"features": [
        {"id": "cap-nightly", "verification": {"check": {"kind": "scenario", "name": "nightly/demo"}}},
    ]})
    .to_string();
    write(&repo, "docs/feature-map/registry.json", &reg);
    write(
        &repo,
        "rsi/scenarios/nightly/demo.sh",
        "ctl=$(cd \"$(dirname \"$0\")/../..\" && pwd)\n\
         [ -f \"$ctl/docs/feature-map/registry.json\" ]\n\
         echo nightly-ok\n",
    );
    write(&repo, "scripts/rsi/gate.sh", "#!/bin/sh\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let args: Vec<String> = [
        "--commit",
        "HEAD",
        "--repo",
        repo.to_str().unwrap(),
        "--dry-run",
        "--only",
        "cap-nightly",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(cmd_verify(&args).unwrap(), 0);
}
