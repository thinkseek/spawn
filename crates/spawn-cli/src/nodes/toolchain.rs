//! `spawn node toolchain set|off|status` — control-plane gate toolchain auto-push management.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_postgres::{
    NodeGateToolchain, NodeGateToolchainAsset, NodeGateToolchainReason, NodeV1, PostgresStore,
};

use super::USAGE;
use crate::open_store;

const MAX_TOOLCHAIN_SIZE: u64 = 4 << 30;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ToolchainArgs {
    Set { manifest: String },
    Off,
    Status { json: bool },
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    repo: String,
    tag: String,
    version: String,
    assets: BTreeMap<String, ManifestAsset>,
}

#[derive(Debug, Deserialize)]
struct ManifestAsset {
    filename: String,
    sha256: String,
    size: u64,
}

fn is_token(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_lower_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.bytes().any(|b| b <= b' ' || b == 0x7f)
}

fn canonical_platform(key: &str) -> Result<&'static str, String> {
    match key {
        "linux-x86_64" | "linux-amd64" | "linux/amd64" => Ok("linux/amd64"),
        "linux-aarch64" | "linux-arm64" | "linux/arm64" => Ok("linux/arm64"),
        "darwin-arm64" | "darwin-aarch64" | "darwin/arm64" => Ok("darwin/arm64"),
        _ => Err(format!("unsupported toolchain manifest platform {key:?}")),
    }
}

pub(super) fn parse_toolchain_args(words: &[String]) -> Result<ToolchainArgs, String> {
    let (sub, rest) = words.split_first().ok_or_else(|| USAGE.to_string())?;
    match sub.as_str() {
        "set" => {
            let mut manifest = None;
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                if flag == "--manifest" {
                    let val = it
                        .next()
                        .ok_or_else(|| format!("--manifest needs a value\n{USAGE}"))?;
                    if manifest.replace(val.clone()).is_some() {
                        return Err(format!("--manifest given twice\n{USAGE}"));
                    }
                } else {
                    return Err(format!("unexpected argument {flag}\n{USAGE}"));
                }
            }
            let manifest = manifest.ok_or_else(|| format!("--manifest is required\n{USAGE}"))?;
            Ok(ToolchainArgs::Set { manifest })
        }
        "off" => {
            if let Some(extra) = rest.first() {
                return Err(format!("unexpected argument {extra}\n{USAGE}"));
            }
            Ok(ToolchainArgs::Off)
        }
        "status" => match rest {
            [] => Ok(ToolchainArgs::Status { json: false }),
            [flag] if flag == "--json" => Ok(ToolchainArgs::Status { json: true }),
            _ => Err(USAGE.to_string()),
        },
        _ => Err(USAGE.to_string()),
    }
}

pub(super) fn parse_manifest(
    text: &str,
) -> Result<(String, BTreeMap<String, NodeGateToolchainAsset>), String> {
    let m: ManifestFile =
        serde_json::from_str(text).map_err(|e| format!("parse toolchain manifest: {e}"))?;
    let mut parts = m.repo.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("manifest repo {:?} must be `owner/repo`", m.repo));
    };
    if !is_token(owner) || !is_token(repo) {
        return Err(format!("manifest repo {:?} has invalid characters", m.repo));
    }
    if !super::valid_tag(&m.tag) {
        return Err(format!("manifest tag {:?} is invalid", m.tag));
    }
    if !super::valid_tag(&m.version) {
        return Err(format!("manifest version {:?} is invalid", m.version));
    }
    if m.assets.is_empty() || m.assets.len() > 16 {
        return Err(format!(
            "manifest assets must have 1..=16 entries (got {})",
            m.assets.len()
        ));
    }
    let mut out = BTreeMap::new();
    for (raw_plat, asset) in &m.assets {
        let plat = canonical_platform(raw_plat)?;
        if !is_safe_filename(&asset.filename) {
            return Err(format!(
                "manifest asset {raw_plat} has invalid filename {:?}",
                asset.filename
            ));
        }
        if !is_lower_hex64(&asset.sha256) {
            return Err(format!(
                "manifest asset {raw_plat} sha256 must be 64 lowercase hex"
            ));
        }
        if !(1..=MAX_TOOLCHAIN_SIZE).contains(&asset.size) {
            return Err(format!(
                "manifest asset {raw_plat} size {} must be in 1..={MAX_TOOLCHAIN_SIZE}",
                asset.size
            ));
        }
        let url = format!(
            "https://github.com/{}/releases/download/{}/{}",
            m.repo, m.tag, asset.filename
        );
        if url.len() > 512 {
            return Err(format!("manifest asset {raw_plat} URL exceeds 512 bytes"));
        }
        if out
            .insert(
                plat.to_string(),
                NodeGateToolchainAsset {
                    url,
                    sha256: asset.sha256.clone(),
                    size: asset.size,
                },
            )
            .is_some()
        {
            return Err(format!("manifest defines duplicate platform {plat}"));
        }
    }
    Ok((m.version, out))
}

pub(super) fn set_from_manifest(
    store: &PostgresStore,
    manifest_path: &Path,
) -> Result<NodeGateToolchain, String> {
    let text = fs::read_to_string(manifest_path)
        .map_err(|e| format!("read {}: {e}", manifest_path.display()))?;
    let (version, assets) = parse_manifest(&text)?;
    store
        .set_node_gate_toolchain(&version, &assets)
        .map_err(|e| e.to_string())
}

fn gate_nodes(nodes: &[NodeV1]) -> Vec<&NodeV1> {
    nodes
        .iter()
        .filter(|n| n.is_gate_capable() || n.gate_toolchain.is_some())
        .collect()
}

pub(super) fn status_json(target: Option<&NodeGateToolchain>, nodes: &[NodeV1]) -> Value {
    let rows: Vec<Value> = gate_nodes(nodes)
        .into_iter()
        .map(|n| {
            let tc = n.gate_toolchain.as_ref();
            let backoff =
                target.and_then(|t| n.node_id.as_deref().and_then(|id| t.backoff.get(id)));
            json!({
                "name": n.name,
                "status": n.status,
                "version": tc.and_then(|b| b.version.as_deref()),
                "state": tc.map(|b| b.state.as_wire()),
                "seq": tc.and_then(|b| b.seq),
                "sha256": tc.and_then(|b| b.sha256.as_deref()),
                "probe_sha256": tc.and_then(|b| b.probe_sha256.as_deref()),
                "attempts": tc.map_or(0, |b| b.attempts),
                "reason": tc.and_then(|b| b.reason.map(NodeGateToolchainReason::as_wire)),
                "unready": n.unready_reasons,
                "backoff": backoff,
            })
        })
        .collect();
    json!({ "target": target, "nodes": rows })
}

pub(super) fn status_lines(target: Option<&NodeGateToolchain>, nodes: &[NodeV1]) -> Vec<String> {
    let mut out = Vec::new();
    match target {
        Some(t) => {
            let plats: Vec<&str> = t.assets.keys().map(String::as_str).collect();
            out.push(format!(
                "gate toolchain target: version={} seq={} platforms={}",
                t.version,
                t.seq,
                plats.join(",")
            ));
        }
        None => out.push("gate toolchain target: off".to_string()),
    }
    let gnodes = gate_nodes(nodes);
    if gnodes.is_empty() {
        out.push("no gate-capable v1 nodes enrolled".to_string());
        return out;
    }
    let row = |c: [&str; 7]| {
        format!(
            "{:<16} {:<10} {:<16} {:>8} {:<16} {:<14} {}",
            c[0], c[1], c[2], c[3], c[4], c[5], c[6]
        )
    };
    out.push(row([
        "NAME", "STATE", "VERSION", "ATTEMPTS", "REASON", "PROBE", "UNREADY",
    ]));
    for n in gnodes {
        let tc = n.gate_toolchain.as_ref();
        let state = tc.map_or("unknown", |b| b.state.as_wire());
        let version = tc.and_then(|b| b.version.as_deref()).unwrap_or("-");
        let attempts = tc.map_or(0, |b| b.attempts).to_string();
        let reason = tc
            .and_then(|b| b.reason.map(NodeGateToolchainReason::as_wire))
            .unwrap_or("-");
        let probe: String = tc
            .and_then(|b| b.probe_sha256.as_deref())
            .map_or_else(|| "-".into(), |s| s.chars().take(12).collect());
        let unready = if n.unready_reasons.is_empty() {
            "-".to_string()
        } else {
            n.unready_reasons.join(",")
        };
        out.push(row([
            &n.name, state, version, &attempts, reason, &probe, &unready,
        ]));
    }
    out
}

pub(super) fn toolchain_command(words: &[String]) -> Result<i32, String> {
    match parse_toolchain_args(words)? {
        ToolchainArgs::Set { manifest } => {
            let store = open_store()?;
            let armed = set_from_manifest(&store, Path::new(&manifest))?;
            let plats: Vec<&str> = armed.assets.keys().map(String::as_str).collect();
            println!(
                "gate toolchain armed: version={} seq={} platforms={}",
                armed.version,
                armed.seq,
                plats.join(",")
            );
            Ok(0)
        }
        ToolchainArgs::Off => {
            let store = open_store()?;
            match store
                .clear_node_gate_toolchain()
                .map_err(|e| e.to_string())?
            {
                Some(seq) => println!("gate toolchain disarmed (was seq {seq})"),
                None => println!("gate toolchain already disarmed"),
            }
            Ok(0)
        }
        ToolchainArgs::Status { json: as_json } => {
            let store = open_store()?;
            let target = store.get_node_gate_toolchain().map_err(|e| e.to_string())?;
            let nodes = store.nodes_v1().map_err(|e| e.to_string())?;
            if as_json {
                let out = status_json(target.as_ref(), &nodes);
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            } else {
                for line in status_lines(target.as_ref(), &nodes) {
                    println!("{line}");
                }
            }
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;
    use spawn_postgres::{
        NodeGateToolchainBeat, NodeGateToolchainReason, NodeGateToolchainState, NodeStatus,
    };

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn toolchain_cli_args_manifest_parsing_and_status_rendering() {
        assert_eq!(
            parse_toolchain_args(&words("set --manifest deploy/gate/toolchain-manifest.json"))
                .unwrap(),
            ToolchainArgs::Set {
                manifest: "deploy/gate/toolchain-manifest.json".into()
            }
        );
        assert_eq!(
            parse_toolchain_args(&words("off")).unwrap(),
            ToolchainArgs::Off
        );
        assert_eq!(
            parse_toolchain_args(&words("status")).unwrap(),
            ToolchainArgs::Status { json: false }
        );
        assert_eq!(
            parse_toolchain_args(&words("status --json")).unwrap(),
            ToolchainArgs::Status { json: true }
        );
        for bad in [
            "",
            "set",
            "set --manifest",
            "off extra",
            "status --bad",
            "nope",
        ] {
            assert!(parse_toolchain_args(&words(bad)).is_err(), "{bad}");
        }

        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/gate/toolchain-manifest.json");
        let raw = fs::read_to_string(&manifest_path).unwrap();
        let (ver, assets) = parse_manifest(&raw).unwrap();
        assert_eq!(ver, "v1-20261216");
        let amd64 = &assets["linux/amd64"];
        assert_eq!(
            amd64.url,
            "https://github.com/thinkseek/spawn-gate/releases/download/toolchain-v1/spawn-gate-toolchain-v1-20261216-linux-x86_64.tar.gz"
        );
        assert_eq!(amd64.sha256.len(), 64);
        assert!(amd64.size > 0);

        for bad in [
            r#"{"repo":"bad","tag":"t","version":"v1","assets":{"linux-x86_64":{"filename":"a.tgz","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":1}}}"#,
            r#"{"repo":"a/b","tag":"t","version":"v1","assets":{"linux-x86_64":{"filename":"../a.tgz","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":1}}}"#,
            r#"{"repo":"a/b","tag":"t","version":"v1","assets":{"linux-x86_64":{"filename":"a.tgz","sha256":"short","size":1}}}"#,
            r#"{"repo":"a/b","tag":"t","version":"v1","assets":{"linux-x86_64":{"filename":"a.tgz","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":0}}}"#,
            r#"{"repo":"a/b","tag":"t","version":"v1","assets":{"freebsd-x86_64":{"filename":"a.tgz","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","size":1}}}"#,
        ] {
            assert!(parse_manifest(bad).is_err(), "{bad}");
        }
        for bad_tag in [".", "..", "v..", "-v1"] {
            let doc = format!(
                r#"{{"repo":"a/b","tag":"{bad_tag}","version":"v1","assets":{{"linux-x86_64":{{"filename":"a.tgz","sha256":"{}","size":1}}}}}}"#,
                "a".repeat(64)
            );
            assert!(parse_manifest(&doc).is_err(), "tag {bad_tag:?}");
            let doc = format!(
                r#"{{"repo":"a/b","tag":"t","version":"{bad_tag}","assets":{{"linux-x86_64":{{"filename":"a.tgz","sha256":"{}","size":1}}}}}}"#,
                "a".repeat(64)
            );
            assert!(parse_manifest(&doc).is_err(), "version {bad_tag:?}");
        }

        let target = NodeGateToolchain {
            seq: 2,
            version: ver.clone(),
            assets,
            backoff: BTreeMap::new(),
            updated_at_ms: 100,
        };
        let mut n = NodeV1 {
            name: "n252".into(),
            status: NodeStatus::Active,
            spec: Some(json!({"capacities_total": {"gate_sandbox": 4}})),
            unready_reasons: vec!["gate_toolchain_unhealthy".into()],
            gate_toolchain: Some(NodeGateToolchainBeat {
                version: Some(ver),
                sha256: None,
                state: NodeGateToolchainState::Failed,
                seq: Some(2),
                probe_sha256: Some("b".repeat(64)),
                reason: Some(NodeGateToolchainReason::ProbeFailed),
                attempts: 3,
            }),
            ..NodeV1::default()
        };
        let lines = status_lines(Some(&target), std::slice::from_ref(&n));
        assert!(lines[0].contains("version=v1-20261216 seq=2 platforms=linux/amd64"));
        assert!(
            lines[2].contains("n252")
                && lines[2].contains("failed")
                && lines[2].contains("probe_failed")
        );
        let j = status_json(Some(&target), std::slice::from_ref(&n));
        assert_eq!(
            (&j["target"]["seq"], &j["nodes"][0]["attempts"]),
            (&json!(2), &json!(3))
        );
        n.spec = None;
        n.gate_toolchain = None;
        assert!(status_lines(None, &[n])[1].contains("no gate-capable"));
    }

    #[test]
    fn toolchain_set_status_off_postgres_e2e() {
        let schema = spawn_postgres::testing::TestSchema::new("node_tc_cli");
        let store = schema.store();
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/gate/toolchain-manifest.json");
        let armed = set_from_manifest(&store, &manifest_path).unwrap();
        assert_eq!((armed.seq, armed.version.as_str()), (1, "v1-20261216"));
        assert_eq!(store.get_node_gate_toolchain().unwrap().unwrap().seq, 1);
        assert_eq!(store.clear_node_gate_toolchain().unwrap(), Some(1));
        assert!(store.get_node_gate_toolchain().unwrap().is_none());
    }
}
