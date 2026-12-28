//! Real-binary offline tests for `spawn context preflight`: workspace impact slicing,
//! ADR-013 checks, and lease/protected/registry invariants.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::Scratch;
use serde_json::{Value, json};
use spawn_core::coord::Sha256;

struct ScratchDir(Scratch);
impl ScratchDir {
    fn new(tag: &str) -> Self {
        Self(Scratch::new("preflight", tag))
    }
    fn write(&self, rel: &str, bytes: &[u8]) -> PathBuf {
        let p = self.0.join(rel);
        if let Some(par) = p.parent() {
            std::fs::create_dir_all(par).unwrap();
        }
        std::fs::write(&p, bytes).unwrap();
        p
    }
}

fn run_ctx(sub: &str, args: &[&str], stdin: Option<&[u8]>, extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spawn"));
    cmd.env_clear()
        .envs(extra_env.iter().copied())
        .args(["context", sub])
        .args(args);
    if let Some(b) = stdin {
        let mut ch = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        ch.stdin.take().unwrap().write_all(b).unwrap();
        ch.wait_with_output().unwrap()
    } else {
        cmd.output().unwrap()
    }
}

fn preflight(args: &[&str], stdin: Option<&[u8]>, env: &[(&str, &str)]) -> (i32, Value) {
    let out = run_ctx("preflight", args, stdin, env);
    (
        out.status.code().unwrap(),
        serde_json::from_slice(&out.stdout).expect("json"),
    )
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect()
}

fn has_code(v: &Value, code: &str) -> bool {
    v["violations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["code"] == code)
}

#[test]
fn preflight_workspace_impact_contracts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let (c1, b1) = preflight(
        &[
            "--touched",
            "crates/spawn-cli/src/coord_cli/preflight.rs",
            "--repo-root",
            &root,
        ],
        None,
        &[],
    );
    assert_eq!(
        (
            c1,
            &b1["ok"],
            strs(&b1["workspace_impact"]["impacted_crates"])
        ),
        (0, &json!(true), vec!["spawn-cli"])
    );
    assert!(
        b1["elapsed_ms"].as_u64().unwrap() < 5_000,
        "offline preflight must stay far below the heavy-gate budget even under load: {} ms",
        b1["elapsed_ms"]
    );
    let un1 = strs(&b1["workspace_impact"]["unaffected_crates"]);
    for c in [
        "spawn-core",
        "spawn-postgres",
        "spawn-host",
        "spawn-cas",
        "spawn-kdf",
    ] {
        assert!(un1.contains(&c));
    }

    let (c2, b2) = preflight(
        &[
            "--touched",
            "crates/spawn-core/src/coord/chain.rs",
            "--repo-root",
            &root,
        ],
        None,
        &[],
    );
    assert_eq!(
        (c2, strs(&b2["workspace_impact"]["direct_crates"])),
        (0, vec!["spawn-core"])
    );
    let ds = strs(&b2["workspace_impact"]["downstream_crates"]);
    let un2 = strs(&b2["workspace_impact"]["unaffected_crates"]);
    assert!(
        ds.contains(&"spawn-cli")
            && ds.contains(&"spawn-postgres")
            && un2.contains(&"spawn-cas")
            && un2.contains(&"spawn-kdf")
    );
}

#[test]
fn preflight_adr013_lease_protected_registry_and_broken_config_matrix() {
    let sc = ScratchDir::new("matrix");
    let rs = sc.0.to_str().unwrap();

    sc.write(
        "src/bad.rs",
        b"pub fn leak() -> Option<String> { std::env::var(\"SPAWN_FAKE_TEST_OVERRIDE\").ok() }\n",
    );
    let (c, b) = preflight(&["--touched", "src/bad.rs", "--repo-root", rs], None, &[]);
    assert_eq!((c, has_code(&b, "test_env_in_production")), (1, true));

    let c_lease = sc.write("c-lease.json", serde_json::to_string(&json!({"goal": "g", "leases": [{"path": {"file": "src/allowed.rs"}, "mode": "exclusive"}]})).unwrap().as_bytes());
    let flag_prot = sc.write("flag-prot.txt", b"scripts/\n");
    sc.write("scripts/gate.sh", b"#!/bin/sh\n");
    sc.write("src/other.rs", b"pub fn ok() {}\n");
    let (c, b) = preflight(
        &[
            "--contract",
            c_lease.to_str().unwrap(),
            "--protected",
            flag_prot.to_str().unwrap(),
            "--touched",
            "scripts/gate.sh,src/other.rs",
            "--repo-root",
            rs,
        ],
        None,
        &[],
    );
    assert_eq!(
        (
            c,
            has_code(&b, "touched_outside_scope"),
            has_code(&b, "protected_path_touched")
        ),
        (1, true, true)
    );

    sc.write("c-prot.txt", b"scripts/\n");
    let c_both = sc.write("c-both.json", serde_json::to_string(&json!({"goal": "g", "protected": "c-prot.txt", "leases": [{"path": {"dir": "scripts"}, "mode": "exclusive"}], "invariants": [{"type": "protected_paths_untouched", "list": Sha256::of(b"scripts/\n").to_string()}]})).unwrap().as_bytes());
    let v_prot = sc.write("vendor-prot.txt", b"vendor/\n");
    let (c, b) = preflight(
        &[
            "--contract",
            c_both.to_str().unwrap(),
            "--protected",
            v_prot.to_str().unwrap(),
            "--touched",
            "scripts/gate.sh",
            "--repo-root",
            rs,
        ],
        None,
        &[],
    );
    assert_eq!((c, has_code(&b, "protected_path_touched")), (1, true));

    let c_miss = sc.write("c-miss.json", serde_json::to_string(&json!({"goal": "g", "leases": [{"path": {"file": "src/other.rs"}, "mode": "exclusive"}], "invariants": [{"type": "protected_paths_untouched", "list": Sha256::of(b"unregistered").to_string()}]})).unwrap().as_bytes());
    let (c, b) = preflight(
        &[
            "--contract",
            c_miss.to_str().unwrap(),
            "--protected",
            v_prot.to_str().unwrap(),
            "--touched",
            "src/other.rs",
            "--repo-root",
            rs,
        ],
        None,
        &[],
    );
    assert_eq!((c, has_code(&b, "missing_protected_list")), (1, true));

    let c_reg = sc.write("c-reg.json", serde_json::to_string(&json!({"goal": "g", "leases": [{"path": {"file": "src/other.rs"}, "mode": "exclusive"}], "invariants": [{"type": "registry_covers_files"}]})).unwrap().as_bytes());
    let (c, b) = preflight(
        &[
            "--contract",
            c_reg.to_str().unwrap(),
            "--touched",
            "src/other.rs",
            "--repo-root",
            rs,
        ],
        None,
        &[],
    );
    assert_eq!((c, has_code(&b, "missing_feature_registry")), (1, true));

    let (c, b) = preflight(
        &["--touched", "src/other.rs", "--repo-root", rs],
        None,
        &[("SPAWN_CONFIG", "/nonexistent/broken.toml")],
    );
    assert_eq!((c, &b["ok"]), (0, &json!(true)));
}
