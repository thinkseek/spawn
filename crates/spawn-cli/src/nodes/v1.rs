//! spawn-node v1 owner commands (`enroll-token`, `revoke`, `list`, `drain`/`undrain`).

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spawn_node_proto::PublicKey;
use spawn_node_proto::enroll::EnrollToken;
use spawn_postgres::{
    DEFAULT_NODE_LOST_MS, NodeAction, NodeRelease, NodeStatus, NodeV1, PostgresStore,
};

use super::rollout::{rollout_for, rollout_json, rollout_text};
use super::{USAGE, format_power, name_word, now_ms, open_store, power};

pub(super) const TOKEN_TTL_MS: i64 = 600_000;
pub(super) const PRIMARY_PUBKEY_ENV: &str = "SPAWN_NODE_PRIMARY_PUBKEY";

fn lost_after_ms(store: &PostgresStore) -> i64 {
    match store.node_failover_policy() {
        Ok(p) => p.lost_ms,
        Err(e) => {
            let msg = e.to_string();
            if !(msg.contains("spawn_node_failover_policy") && msg.contains("does not exist")) {
                eprintln!(
                    "spawn node list: failover policy not read (using {DEFAULT_NODE_LOST_MS}ms): {e}"
                );
            }
            DEFAULT_NODE_LOST_MS
        }
    }
}

pub(super) fn new_token(primary: &PublicKey) -> Result<(EnrollToken, [u8; 32]), String> {
    let mut secret = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut secret)
        .map_err(|_| "no random bytes from the system".to_string())?;
    let token = EnrollToken::new(secret, primary);
    let digest: [u8; 32] = Sha256::digest(token.as_str().as_bytes()).into();
    Ok((token, digest))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct EnrollWords<'a> {
    pub(super) name: &'a str,
    pub(super) cell: Option<&'a str>,
    pub(super) key: Option<&'a str>,
    pub(super) key_file: Option<&'a str>,
}

pub(super) fn enroll_words(words: &[String]) -> Result<EnrollWords<'_>, String> {
    let (name, mut rest) = name_word(words)?;
    let mut parsed = EnrollWords {
        name,
        cell: None,
        key: None,
        key_file: None,
    };
    while let Some((flag, more)) = rest.split_first() {
        let (value, more) = more
            .split_first()
            .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
        let slot = match flag.as_str() {
            "--cell" => &mut parsed.cell,
            "--primary-pubkey" => &mut parsed.key,
            "--primary-pubkey-file" => &mut parsed.key_file,
            _ => return Err(format!("unexpected argument {flag}\n{USAGE}")),
        };
        if slot.replace(value.as_str()).is_some() {
            return Err(format!("{flag} given twice\n{USAGE}"));
        }
        rest = more;
    }
    if let Some(cell) = parsed.cell {
        let mut chars = cell.chars();
        let ok = chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && cell.len() <= 16
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !ok {
            return Err(format!(
                "a cell is 1 to 16 lower-case letters, digits or dashes, first a letter or digit\n{USAGE}"
            ));
        }
    }
    Ok(parsed)
}

pub(super) fn enroll_token(
    store: &PostgresStore,
    name: &str,
    cell: Option<&str>,
    primary: &PublicKey,
) -> Result<(EnrollToken, i64), String> {
    let (token, digest) = new_token(primary)?;
    let expires = store
        .node_enroll_token(name, cell, &digest, TOKEN_TTL_MS)
        .map_err(|e| e.to_string())?;
    Ok((token, expires))
}

fn primary_key(text: &str) -> Result<PublicKey, String> {
    PublicKey::from_b64u(text.trim())
        .map_err(|e| format!("the primary's public key is not 32 bytes of base64url: {e:?}"))
}

pub(super) fn enroll_token_command(words: &[String]) -> Result<i32, String> {
    let parsed = enroll_words(words)?;
    let text = match (parsed.key, parsed.key_file) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "--primary-pubkey and --primary-pubkey-file: one, not both\n{USAGE}"
            ));
        }
        (Some(k), None) => k.to_string(),
        (None, Some(p)) => std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?,
        (None, None) => crate::config::env_value(PRIMARY_PUBKEY_ENV).ok_or_else(|| {
            format!(
                "the primary's public key is needed: --primary-pubkey, --primary-pubkey-file or {PRIMARY_PUBKEY_ENV}"
            )
        })?,
    };
    let primary = primary_key(&text)?;
    let (token, expires) = enroll_token(&open_store()?, parsed.name, parsed.cell, &primary)?;
    println!("{}", token.as_str());
    eprintln!(
        "node {}: enrollment token for cell {}, good until {expires} (ms; 10 minutes); shown once: give it to `spawn-node enroll --token-file`",
        parsed.name,
        parsed.cell.unwrap_or("c0")
    );
    Ok(0)
}

pub(super) fn revoke(store: &PostgresStore, name: &str) -> Result<String, String> {
    let changed = store
        .node_admin(name, NodeAction::Revoke)
        .map_err(|e| e.to_string())?;
    Ok(if changed {
        format!("node {name}: revoked (its leases fenced; the name is never enrolled again)")
    } else {
        format!("node {name}: revoked already")
    })
}

pub(super) fn revoke_command(words: &[String]) -> Result<i32, String> {
    let (name, more) = name_word(words)?;
    if let Some(w) = more.first() {
        return Err(format!("unexpected argument {w}\n{USAGE}"));
    }
    println!("{}", revoke(&open_store()?, name)?);
    Ok(0)
}

pub(super) fn drain(
    store: &PostgresStore,
    name: &str,
    drain: bool,
) -> Result<Option<String>, String> {
    if store.node_v1(name).map_err(|e| e.to_string())?.is_none() {
        return Ok(None);
    }
    let (action, verb) = if drain {
        (NodeAction::Drain, "drained")
    } else {
        (NodeAction::Undrain, "undrained")
    };
    let changed = store.node_admin(name, action).map_err(|e| e.to_string())?;
    Ok(Some(if changed {
        format!("node {name}: {verb} (spawn-node v1)")
    } else {
        format!("node {name}: {verb} already (spawn-node v1)")
    }))
}

fn is_lost(node: &NodeV1, now: i64, lost_after_ms: i64) -> bool {
    node.status == NodeStatus::Active
        && node
            .last_beat_ms
            .is_none_or(|b| now.saturating_sub(b) > lost_after_ms)
}

fn state_of(node: &NodeV1, now: i64, lost_after_ms: i64) -> String {
    let mut s = if node.status == NodeStatus::Active && is_lost(node, now, lost_after_ms) {
        "lost".to_string()
    } else {
        node.status.as_str().to_string()
    };
    if node.drained {
        s.push_str(",drained");
    }
    if node.degraded {
        s.push_str(",degraded");
    }
    s
}

pub(super) fn json_of(
    node: &NodeV1,
    now: i64,
    lost_after_ms: i64,
    release: Option<&NodeRelease>,
) -> Value {
    let rollout = rollout_for(node, release);
    let spec = node.spec.as_ref();
    json!({
        "name": node.name, "proto": "node-v1", "node_id": node.node_id, "cell_id": node.cell_id,
        "status": node.status, "state": state_of(node, now, lost_after_ms),
        "drained": node.drained, "degraded": node.degraded, "lost": is_lost(node, now, lost_after_ms),
        "host_fault_strikes": node.host_fault_strikes, "last_beat_ms": node.last_beat_ms,
        "spec_sha256": node.spec_sha256, "warm_bases": node.warm_bases, "power": node.power,
        "build_sha": node.build_sha, "node_version": node.node_version,
        "labels": spec.and_then(|s| s.get("labels")).cloned().unwrap_or_else(|| json!([])),
        "capacities_total": spec.and_then(|s| s.get("capacities_total")).cloned().unwrap_or_else(|| json!({})),
        "engine_models": spec.and_then(|s| s.get("engine_models")).cloned().unwrap_or_else(|| json!({})),
        "upgrade": node.upgrade, "rollout": rollout_json(rollout.as_ref()),
    })
}

fn build_summary(node: &NodeV1) -> Option<String> {
    let sha = node
        .build_sha
        .as_deref()
        .map(|s| s.chars().take(12).collect::<String>());
    match (node.node_version.as_deref(), sha) {
        (Some(v), Some(s)) => Some(format!("{v}@{s}")),
        (Some(v), None) => Some(v.to_string()),
        (None, Some(s)) => Some(format!("@{s}")),
        (None, None) => None,
    }
}

#[cfg(test)]
pub(super) fn lines(nodes: &[NodeV1], now: i64) -> Vec<String> {
    lines_with_policy(
        nodes,
        now,
        power::low_battery_from_env(),
        DEFAULT_NODE_LOST_MS,
        None,
    )
}

#[cfg(test)]
fn lines_with_threshold(nodes: &[NodeV1], now: i64, threshold: u8) -> Vec<String> {
    lines_with_policy(nodes, now, threshold, DEFAULT_NODE_LOST_MS, None)
}

fn lines_with_policy(
    nodes: &[NodeV1],
    now: i64,
    threshold: u8,
    lost_after_ms: i64,
    release: Option<&NodeRelease>,
) -> Vec<String> {
    if nodes.is_empty() {
        return Vec::new();
    }
    let row = |c: [&str; 6]| {
        format!(
            "{:<16} {:<22} {:<6} {:>7} {:<14} {}",
            c[0], c[1], c[2], c[3], c[4], c[5]
        )
    };
    let mut out = vec![
        String::new(),
        "spawn-node v1:".to_string(),
        row(["NAME", "STATE", "CELL", "STRIKES", "NODE", "BEAT"]),
    ];
    for node in nodes {
        let mut beat = node.last_beat_ms.map_or_else(
            || "never".to_string(),
            |at| format!("{} s ago", now.saturating_sub(at) / 1000),
        );
        for extra in [
            node.power
                .as_ref()
                .and_then(|p| format_power(p, power::low_battery(p, threshold), true)),
            build_summary(node),
            rollout_for(node, release).map(|r| rollout_text(&r)),
        ]
        .into_iter()
        .flatten()
        {
            beat.push_str("  ");
            beat.push_str(&extra);
        }
        let id: String = node
            .node_id
            .as_deref()
            .unwrap_or("-")
            .chars()
            .take(12)
            .collect();
        out.push(row([
            &node.name,
            &state_of(node, now, lost_after_ms),
            &node.cell_id,
            &node.host_fault_strikes.to_string(),
            &id,
            &beat,
        ]));
    }
    out
}

fn v1_json_with_soft_drain(
    v1: &[NodeV1],
    now: i64,
    threshold: u8,
    lost_after_ms: i64,
    release: Option<&NodeRelease>,
) -> Vec<Value> {
    let originals: Vec<String> = v1.iter().map(|n| state_of(n, now, lost_after_ms)).collect();
    let mut array = Value::Array(
        v1.iter()
            .zip(&originals)
            .map(|(n, orig)| {
                let mut obj = json_of(n, now, lost_after_ms, release);
                let mapped = if n.drained {
                    "drained"
                } else if n.status == NodeStatus::Active
                    && !is_lost(n, now, lost_after_ms)
                    && !n.degraded
                {
                    "live"
                } else {
                    orig.as_str()
                };
                if let Some(f) = obj.as_object_mut() {
                    f.insert("state".to_string(), Value::String(mapped.to_string()));
                }
                obj
            })
            .collect(),
    );
    power::with_soft_drain(&mut array, threshold);
    let Value::Array(mut items) = array else {
        return Vec::new();
    };
    for (entry, orig) in items.iter_mut().zip(originals) {
        if let Some(f) = entry.as_object_mut() {
            f.insert("state".to_string(), Value::String(orig));
        }
    }
    items
}

#[cfg(test)]
pub(super) fn merged_json(p1: Value, v1: &[NodeV1], now: i64) -> Value {
    merged_json_with_policy(
        p1,
        v1,
        now,
        power::low_battery_from_env(),
        DEFAULT_NODE_LOST_MS,
        None,
    )
}

#[cfg(test)]
pub(super) fn merged_json_with_threshold(
    p1: Value,
    v1: &[NodeV1],
    now: i64,
    threshold: u8,
) -> Value {
    merged_json_with_policy(p1, v1, now, threshold, DEFAULT_NODE_LOST_MS, None)
}

pub(super) fn merged_json_with_policy(
    p1: Value,
    v1: &[NodeV1],
    now: i64,
    threshold: u8,
    lost_after_ms: i64,
    release: Option<&NodeRelease>,
) -> Value {
    let mut all = match p1 {
        Value::Array(nodes) => nodes,
        Value::Null => Vec::new(),
        other => vec![other],
    };
    all.extend(v1_json_with_soft_drain(
        v1,
        now,
        threshold,
        lost_after_ms,
        release,
    ));
    Value::Array(all)
}

pub(super) fn list_command(words: &[String]) -> Result<i32, String> {
    let as_json = match words {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => return Err(USAGE.to_string()),
    };
    let store = open_store()?;
    let threshold = power::low_battery_from_env();
    let mut nodes = store.nodes().map_err(|e| e.to_string())?;
    power::with_soft_drain(&mut nodes, threshold);
    let v1 = store.nodes_v1().unwrap_or_else(|e| {
        eprintln!("spawn node list: the spawn-node v1 nodes not read: {e}");
        Vec::new()
    });
    let lost_ms = if v1.is_empty() {
        DEFAULT_NODE_LOST_MS
    } else {
        lost_after_ms(&store)
    };
    let release = store.node_release().unwrap_or_else(|e| {
        eprintln!("spawn node list: active node release not read: {e}");
        None
    });
    let now = now_ms();
    if as_json {
        let out = if v1.is_empty() {
            nodes
        } else {
            merged_json_with_policy(nodes, &v1, now, threshold, lost_ms, release.as_ref())
        };
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else {
        let p1_empty = nodes.as_array().is_none_or(Vec::is_empty);
        if !p1_empty || v1.is_empty() {
            for line in super::lines(&nodes, now) {
                println!("{line}");
            }
        }
        for line in lines_with_policy(&v1, now, threshold, lost_ms, release.as_ref()) {
            println!("{line}");
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;

    const PRIMARY: &str = "Kay64UG8yvCyLhqU000LxzYeUm0L_hLIl5S8kyKWbdc";
    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn node(name: &str) -> NodeV1 {
        NodeV1 {
            name: name.into(),
            node_id: Some(
                "56475aa75463474c0285df5dbf2bcab73da651358839e9b77481b2eab107708c".into(),
            ),
            cell_id: "c0".into(),
            status: NodeStatus::Active,
            last_beat_ms: Some(1_000_000),
            beat_check: spawn_postgres::NodeBeatCheck {
                spec_matched: true,
                root_disk_misuse: false,
            },
            beat_state: Some("idle".into()),
            ..NodeV1::default()
        }
    }

    #[test]
    fn v1_token_rendering_power_and_rollout_projection_matrix() {
        // 1. Token format, pin, digest, uniqueness + enroll_words parser.
        let pk = primary_key(PRIMARY).unwrap();
        let (tok, dig) = new_token(&pk).unwrap();
        let parts: Vec<_> = tok.as_str().split('.').collect();
        assert_eq!(
            (parts[0], parts[1].len(), parts[2]),
            ("sne1", 43, "JPbtasv-EAnAMNfKVnwzyg")
        );
        assert!(
            tok.pins(&pk) && EnrollToken::parse(tok.as_str()).unwrap().as_str() == tok.as_str()
        );
        assert_eq!(
            dig,
            <[u8; 32]>::from(Sha256::digest(tok.as_str().as_bytes()))
        );
        assert_ne!(new_token(&pk).unwrap().0.as_str(), tok.as_str());
        assert!(primary_key("bad").is_err());

        let gw = words("n252 --cell c1 --primary-pubkey k");
        assert_eq!(
            enroll_words(&gw).unwrap(),
            EnrollWords {
                name: "n252",
                cell: Some("c1"),
                key: Some("k"),
                key_file: None
            }
        );
        for bad in [
            "",
            "-bad",
            "n252 --cell",
            "n252 --cell C0",
            "n252 --cell c0 --cell c1",
            "n252 --what x",
        ] {
            assert!(enroll_words(&words(bad)).is_err());
        }

        // 2. Build SHA/version rendering, P1+v1 table/JSON merge, state_of.
        let now = 1_020_000;
        let (mut n1, mut n2, mut n3, mut n4) = (node("n1"), node("n2"), node("n3"), node("n4"));
        (n1.build_sha, n1.node_version) = (
            Some("e3f8ca5a66214f0a47f80878c2ceb97a76301dbb".into()),
            Some("0.1.0".into()),
        );
        (
            n2.node_version,
            n2.drained,
            n2.degraded,
            n2.host_fault_strikes,
        ) = (Some("0.1.0".into()), true, true, 3);
        (n3.build_sha, n3.last_beat_ms) = (Some("abc1234".into()), Some(100));
        (n4.status, n4.node_id, n4.last_beat_ms) = (NodeStatus::Pending, None, None);
        let v1 = vec![n1, n2, n3, n4];
        assert_eq!(
            (
                state_of(&v1[0], now, DEFAULT_NODE_LOST_MS),
                state_of(&v1[1], now, DEFAULT_NODE_LOST_MS),
                state_of(&v1[2], now, DEFAULT_NODE_LOST_MS),
                state_of(&v1[3], now, DEFAULT_NODE_LOST_MS)
            ),
            (
                "active".into(),
                "active,drained,degraded".into(),
                "lost".into(),
                "pending".into()
            )
        );
        let tbl = lines(&v1, now);
        assert!(
            tbl[3].ends_with("20 s ago  0.1.0@e3f8ca5a6621")
                && tbl[4].ends_with("20 s ago  0.1.0")
                && tbl[6].contains("never")
                && lines(&[], now).is_empty()
        );
        let p1 = json!([{"name": "old", "state": "up"}]);
        let merged = merged_json(p1.clone(), &v1, now);
        assert_eq!(
            (
                merged.as_array().unwrap().len(),
                &merged[0],
                &merged[1]["proto"],
                &merged[2]["host_fault_strikes"],
                &merged[3]["lost"],
                &merged[4]["node_id"]
            ),
            (
                5,
                &p1[0],
                &json!("node-v1"),
                &json!(3),
                &json!(true),
                &Value::Null
            )
        );
        assert_eq!(merged_json(Value::Null, &[], now), json!([]));
    }

    #[test]
    fn v1_power_and_rollout_projection_contract() {
        use spawn_postgres::{NodeUpgrade, NodeUpgradeReason, NodeUpgradeState};

        let now = 1_020_000;
        let mut lb = node("nbatt");
        lb.power =
            Some(json!({"on_ac":false,"battery_pct":15,"charging":false,"remaining_mins":30}));
        let mut ac = node("nac");
        ac.power = Some(json!({"on_ac":true,"battery_pct":10,"charging":true,"remaining_mins":45}));
        let mut deg = node("ndeg");
        deg.degraded = true;
        let pw = merged_json_with_threshold(json!([]), &[lb.clone(), ac, deg], now, 20);
        assert_eq!(
            (
                &pw[0]["low_battery_drain"],
                &pw[0]["effective_drained"],
                &pw[0]["schedulable"],
                &pw[1]["schedulable"],
                &pw[2]["schedulable"]
            ),
            (
                &json!(true),
                &json!(true),
                &json!(false),
                &json!(true),
                &json!(false)
            )
        );
        assert_eq!(
            merged_json_with_threshold(json!([]), &[lb.clone()], now, 0)[0]["schedulable"],
            true
        );
        assert!(
            lines_with_threshold(&[lb], now, 20)[3]
                .contains("battery 15% discharging 0h30m LOW-BATTERY DRAIN")
        );

        let (target, old) = (
            "0123456789abcdef0123456789abcdef01234567",
            "fedcba9876543210fedcba9876543210fedcba98",
        );
        let rel = NodeRelease {
            seq: 3,
            tag: "v0.8.0".into(),
            build_sha: target.into(),
            assets: std::collections::BTreeMap::from([(
                "linux/amd64".into(),
                format!("sha256:{}", "a".repeat(64)),
            )]),
            updated_at_ms: 1,
        };
        let (mut cur, mut beh, mut up, mut rb) = (node("cur"), node("beh"), node("up"), node("rb"));
        cur.build_sha = Some(target[..12].into());
        beh.build_sha = Some(old.into());
        (up.build_sha, up.upgrade) = (
            Some(old.into()),
            Some(NodeUpgrade {
                seq: 3,
                state: NodeUpgradeState::Upgrading,
                build_sha: target.into(),
                reason: None,
            }),
        );
        (rb.build_sha, rb.upgrade) = (
            Some(old.into()),
            Some(NodeUpgrade {
                seq: 3,
                state: NodeUpgradeState::RolledBack,
                build_sha: target.into(),
                reason: Some(NodeUpgradeReason::NoBeat),
            }),
        );
        let rv = [cur, beh, up, rb];
        let rt = lines_with_policy(&rv, now, 0, DEFAULT_NODE_LOST_MS, Some(&rel));
        assert!(
            rt[3].ends_with("current")
                && rt[4].ends_with("behind")
                && rt[5].ends_with("upgrading to v0.8.0")
                && rt[6].ends_with("rolled back from v0.8.0: no beat within 120 s")
        );
        let rj = merged_json_with_policy(json!([]), &rv, now, 0, DEFAULT_NODE_LOST_MS, Some(&rel));
        assert_eq!(
            (
                &rj[0]["rollout"]["state"],
                &rj[1]["rollout"]["state"],
                &rj[2]["rollout"]["state"],
                &rj[3]["rollout"]["reason"]
            ),
            (
                &json!("current"),
                &json!("behind"),
                &json!("upgrading"),
                &json!("no_beat")
            )
        );
        assert!(
            merged_json_with_policy(json!([]), &rv, now, 0, DEFAULT_NODE_LOST_MS, None)
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["rollout"].is_null())
        );
    }

    #[test]
    fn v1_json_of_projects_spec_labels_capacities_and_engine_models() {
        let now = 1_020_000;
        let mut n = node("spec-node");
        n.spec = Some(json!({
            "labels": ["sandbox:namespace", "arch:x86_64"],
            "capacities_total": {"gate_sandbox": 4},
            "engine_models": {"agy": ["ark/kimi-k3.2-flash"]},
        }));
        let full = json_of(&n, now, DEFAULT_NODE_LOST_MS, None);
        assert_eq!(full["labels"], json!(["sandbox:namespace", "arch:x86_64"]));
        assert_eq!(full["capacities_total"], json!({"gate_sandbox": 4}));
        assert_eq!(
            full["engine_models"],
            json!({"agy": ["ark/kimi-k3.2-flash"]})
        );

        n.spec = None;
        let bare = json_of(&n, now, DEFAULT_NODE_LOST_MS, None);
        assert_eq!(
            (
                &bare["labels"],
                &bare["capacities_total"],
                &bare["engine_models"]
            ),
            (&json!([]), &json!({}), &json!({}))
        );
        n.spec = Some(json!({"labels": ["gpu"]}));
        let partial = json_of(&n, now, DEFAULT_NODE_LOST_MS, None);
        assert_eq!(
            (
                &partial["labels"],
                &partial["capacities_total"],
                &partial["engine_models"]
            ),
            (&json!(["gpu"]), &json!({}), &json!({}))
        );
    }

    #[test]
    fn v1_ledger_enroll_drain_revoke_and_failover_policy_e2e() {
        let schema = spawn_postgres::testing::TestSchema::new("nodes_v1_cli");
        let store = schema.store();
        let pk = primary_key(PRIMARY).unwrap();

        let (tok, exp) = enroll_token(&store, "n252", Some("c0"), &pk).unwrap();
        assert!(
            tok.as_str().starts_with("sne1.")
                && exp > now_ms() - 60_000
                && exp <= now_ms() + TOKEN_TTL_MS + 60_000
        );
        assert_eq!(
            store.node_v1("n252").unwrap().unwrap().status,
            NodeStatus::Pending
        );
        enroll_token(&store, "n252", None, &pk).unwrap();
        store.node_record(&json!({"type":"node.joined","name":"p1node","ssh":"p1node","arch":"x86_64","os":"GNU/Linux","kernel":"6.1","cores":4,"cpu_max":null,"mem_total":1_048_576,"mem_max":null,"disk_free":51_200,"gpu":null,"note":null,"exit_country":null})).unwrap();
        assert!(enroll_token(&store, "p1node", None, &pk).is_err());

        assert_eq!(
            drain(&store, "n252", true).unwrap().as_deref(),
            Some("node n252: drained (spawn-node v1)")
        );
        assert_eq!(
            drain(&store, "n252", true).unwrap().as_deref(),
            Some("node n252: drained already (spawn-node v1)")
        );
        assert_eq!(
            drain(&store, "n252", false).unwrap().as_deref(),
            Some("node n252: undrained (spawn-node v1)")
        );
        assert_eq!(
            (
                drain(&store, "p1node", true).unwrap(),
                drain(&store, "nobody", false).unwrap()
            ),
            (None, None)
        );
        let merged = merged_json(store.nodes().unwrap(), &store.nodes_v1().unwrap(), now_ms());
        let names: Vec<_> = merged
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["name"].as_str())
            .collect();
        assert!(names.contains(&"p1node") && names.contains(&"n252"));

        assert!(
            revoke(&store, "n252")
                .unwrap()
                .contains("revoked (its leases")
        );
        assert_eq!(
            revoke(&store, "n252").unwrap(),
            "node n252: revoked already"
        );
        assert!(
            enroll_token(&store, "n252", None, &pk).is_err() && revoke(&store, "nobody").is_err()
        );
    }

    #[test]
    fn v1_failover_policy_reader_e2e() {
        let schema = spawn_postgres::testing::TestSchema::new("nodes_v1_failover");
        let store = schema.store();
        let sep = if schema.url().contains('?') { '&' } else { '?' };
        let rurl = spawn_postgres::role_url_with_passfile(
            &format!("{}{sep}options=-csearch_path%3D{schema}", schema.url()),
            "spawn_reader",
            None,
        )
        .unwrap();
        let reader = PostgresStore::connect_with_options(
            &rurl,
            &spawn_postgres::testing::test_connect_options(),
        )
        .unwrap();
        let sample = [node("n1")];
        assert_eq!(lost_after_ms(&reader), 30_000);
        assert_eq!(
            (
                &merged_json_with_policy(
                    json!([]),
                    &sample,
                    1_020_000,
                    0,
                    lost_after_ms(&reader),
                    None
                )[0]["lost"],
                &merged_json_with_policy(
                    json!([]),
                    &sample,
                    1_035_000,
                    0,
                    lost_after_ms(&reader),
                    None
                )[0]["lost"]
            ),
            (&json!(false), &json!(true))
        );
        store
            .set_node_failover_policy(15_000, 30_000, 30_000)
            .unwrap();
        assert_eq!(
            (
                lost_after_ms(&reader),
                &merged_json_with_policy(
                    json!([]),
                    &sample,
                    1_020_000,
                    0,
                    lost_after_ms(&reader),
                    None
                )[0]["lost"]
            ),
            (15_000, &json!(true))
        );
        store
            .set_node_failover_policy(120_000, 30_000, 30_000)
            .unwrap();
        assert_eq!(
            (
                lost_after_ms(&reader),
                &merged_json_with_policy(
                    json!([]),
                    &sample,
                    1_050_000,
                    0,
                    lost_after_ms(&reader),
                    None
                )[0]["lost"]
            ),
            (120_000, &json!(false))
        );
    }
}
