//! spawn-node v1's owner commands (PR S4; design §2.5, §8 Stage 1), over
//! the ledger of `spawn_node_state`:
//!
//! - `spawn node enroll-token <name> [--cell c0]`: a one-time token,
//!   printed once (`sne1.<base64url of 32 random bytes>.<base64url of the
//!   first 16 bytes of SHA-256(the primary's public key)>`); the store
//!   keeps only the SHA-256 of the whole token and an expiry 10 minutes
//!   ahead (`spawn_node_enroll_token`). The primary's public key is the
//!   gateway's (base64url, 32 bytes): `--primary-pubkey <key>`, else
//!   `--primary-pubkey-file <path>`, else `SPAWN_NODE_PRIMARY_PUBKEY`.
//! - `spawn node revoke <name>`: fences every lease it holds; the name is
//!   never enrolled again (`spawn_node_admin`).
//! - `spawn node list [--json]`: the P1 nodes as before, then the v1 ones
//!   (in JSON, appended to the same array, each with `"proto":"node-v1"`).
//! - `spawn node drain|undrain <name>`: a v1 node's through
//!   `spawn_node_admin` (an undrain also clears `degraded` and its
//!   strikes), a P1 node's as before. A name is never both (both writers
//!   check it).

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spawn_node_proto::PublicKey;
use spawn_node_proto::enroll::EnrollToken;
use spawn_postgres::{
    DEFAULT_NODE_LOST_MS, NodeAction, NodeRelease, NodeStatus, NodeV1, PostgresStore,
};

use super::rollout::{rollout_for, rollout_json, rollout_text};
use super::{USAGE, name_word, now_ms, open_store, power};

/// An enrollment token's life (the store refuses more than 10 minutes).
pub(super) const TOKEN_TTL_MS: i64 = 600_000;

/// The primary's public key when no flag names it (base64url).
pub(super) const PRIMARY_PUBKEY_ENV: &str = "SPAWN_NODE_PRIMARY_PUBKEY";

/// Read the active v1 lost threshold (`spawn_node_failover_policy.lost_ms`),
/// falling back to [`DEFAULT_NODE_LOST_MS`] (`30_000 ms`) when absent.
fn lost_after_ms(store: &PostgresStore) -> i64 {
    match store.node_failover_policy() {
        Ok(policy) => policy.lost_ms,
        Err(error) => {
            let msg = error.to_string();
            if !(msg.contains("spawn_node_failover_policy") && msg.contains("does not exist")) {
                eprintln!(
                    "spawn node list: failover policy not read (using {DEFAULT_NODE_LOST_MS}ms): {error}"
                );
            }
            DEFAULT_NODE_LOST_MS
        }
    }
}

/// 32 random bytes from the system's generator.
fn random_secret() -> Result<[u8; 32], String> {
    let mut secret = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut secret)
        .map_err(|_| "no random bytes from the system".to_string())?;
    Ok(secret)
}

/// The primary's public key from its base64url text.
fn primary_key(text: &str) -> Result<PublicKey, String> {
    PublicKey::from_b64u(text.trim()).map_err(|error| {
        format!("the primary's public key is not 32 bytes of base64url: {error:?}")
    })
}

/// A fresh token for `primary` and the SHA-256 the store keeps of it.
pub(super) fn new_token(primary: &PublicKey) -> Result<(EnrollToken, [u8; 32]), String> {
    let token = EnrollToken::new(random_secret()?, primary);
    let digest: [u8; 32] = Sha256::digest(token.as_str().as_bytes()).into();
    Ok((token, digest))
}

/// `enroll-token`'s words: the name, the cell, and where the primary's key
/// is (`Err` with the usage for anything else).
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
        let Some((value, more)) = more.split_first() else {
            return Err(format!("{flag} needs a value\n{USAGE}"));
        };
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
                "a cell is 1 to 16 lower-case letters, digits or dashes, first a letter or \
                 digit\n{USAGE}"
            ));
        }
    }
    Ok(parsed)
}

/// Store a fresh token for `name` in `cell` (good [`TOKEN_TTL_MS`]); the
/// token, printed once by the caller, and when it expires.
pub(super) fn enroll_token(
    store: &PostgresStore,
    name: &str,
    cell: Option<&str>,
    primary: &PublicKey,
) -> Result<(EnrollToken, i64), String> {
    let (token, digest) = new_token(primary)?;
    let expires = store
        .node_enroll_token(name, cell, &digest, TOKEN_TTL_MS)
        .map_err(|error| error.to_string())?;
    Ok((token, expires))
}

/// `spawn node enroll-token <name> [--cell c0] [--primary-pubkey <key> |
/// --primary-pubkey-file <path>]`.
pub(super) fn enroll_token_command(words: &[String]) -> Result<i32, String> {
    let parsed = enroll_words(words)?;
    let text = match (parsed.key, parsed.key_file) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "--primary-pubkey and --primary-pubkey-file: one, not both\n{USAGE}"
            ));
        }
        (Some(key), None) => key.to_string(),
        (None, Some(path)) => {
            std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?
        }
        (None, None) => crate::config::env_value(PRIMARY_PUBKEY_ENV).ok_or_else(|| {
            format!(
                "the primary's public key is needed: --primary-pubkey, --primary-pubkey-file \
                 or {PRIMARY_PUBKEY_ENV}"
            )
        })?,
    };
    let primary = primary_key(&text)?;
    let (token, expires) = enroll_token(&open_store()?, parsed.name, parsed.cell, &primary)?;
    // The token, once, alone on stdout; the rest on stderr.
    println!("{}", token.as_str());
    eprintln!(
        "node {}: enrollment token for cell {}, good until {expires} (ms; 10 minutes); \
         shown once: give it to `spawn-node enroll --token-file`",
        parsed.name,
        parsed.cell.unwrap_or("c0")
    );
    Ok(0)
}

/// `spawn node revoke <name>`: what happened, in a line.
pub(super) fn revoke(store: &PostgresStore, name: &str) -> Result<String, String> {
    let changed = store
        .node_admin(name, NodeAction::Revoke)
        .map_err(|error| error.to_string())?;
    Ok(if changed {
        format!("node {name}: revoked (its leases fenced; the name is never enrolled again)")
    } else {
        format!("node {name}: revoked already")
    })
}

pub(super) fn revoke_command(words: &[String]) -> Result<i32, String> {
    let (name, more) = name_word(words)?;
    if let Some(word) = more.first() {
        return Err(format!("unexpected argument {word}\n{USAGE}"));
    }
    println!("{}", revoke(&open_store()?, name)?);
    Ok(0)
}

/// A drain or an undrain of `name` when it is a v1 node: its line; None
/// when no v1 node has that name (a P1 node's, recorded as before).
pub(super) fn drain(
    store: &PostgresStore,
    name: &str,
    drain: bool,
) -> Result<Option<String>, String> {
    if store
        .node_v1(name)
        .map_err(|error| error.to_string())?
        .is_none()
    {
        return Ok(None);
    }
    let (action, verb) = if drain {
        (NodeAction::Drain, "drained")
    } else {
        (NodeAction::Undrain, "undrained")
    };
    let changed = store
        .node_admin(name, action)
        .map_err(|error| error.to_string())?;
    Ok(Some(if changed {
        format!("node {name}: {verb} (spawn-node v1)")
    } else {
        format!("node {name}: {verb} already (spawn-node v1)")
    }))
}

/// A v1 node's state in a word or two: `pending`, `revoked`, `lost`,
/// `active`, with `drained` and `degraded` added.
fn state_of(node: &NodeV1, now: i64, lost_after_ms: i64) -> String {
    let mut state = if node.status == NodeStatus::Active && is_lost(node, now, lost_after_ms) {
        "lost".to_string()
    } else {
        node.status.as_str().to_string()
    };
    if node.drained {
        state.push_str(",drained");
    }
    if node.degraded {
        state.push_str(",degraded");
    }
    state
}

fn is_lost(node: &NodeV1, now: i64, lost_after_ms: i64) -> bool {
    node.status == NodeStatus::Active
        && node
            .last_beat_ms
            .is_none_or(|beat| now.saturating_sub(beat) > lost_after_ms)
}

/// A v1 node as `spawn node list --json` gives it. `release` is the active
/// fleet release ledger row (or `None` after `spawn node release off`); the
/// `rollout` object is the single Issue #350 status derivation shared with
/// `/api/nodes` and `/api/hardware`.
pub(super) fn json_of(
    node: &NodeV1,
    now: i64,
    lost_after_ms: i64,
    release: Option<&NodeRelease>,
) -> Value {
    let rollout = rollout_for(node, release);
    json!({
        "name": node.name,
        "proto": "node-v1",
        "node_id": node.node_id,
        "cell_id": node.cell_id,
        "status": node.status,
        "state": state_of(node, now, lost_after_ms),
        "drained": node.drained,
        "degraded": node.degraded,
        "lost": is_lost(node, now, lost_after_ms),
        "host_fault_strikes": node.host_fault_strikes,
        "last_beat_ms": node.last_beat_ms,
        "spec_sha256": node.spec_sha256,
        "warm_bases": node.warm_bases,
        "power": node.power,
        "build_sha": node.build_sha,
        "node_version": node.node_version,
        "upgrade": node.upgrade,
        "rollout": rollout_json(rollout.as_ref()),
    })
}

/// A v1 node's build in a word: `<node_version>@<first 12 of build_sha>`,
/// either half alone when the other is unknown, none when both are.
fn build_summary(node: &NodeV1) -> Option<String> {
    let sha = node
        .build_sha
        .as_deref()
        .map(|sha| sha.chars().take(12).collect::<String>());
    match (node.node_version.as_deref(), sha) {
        (Some(version), Some(sha)) => Some(format!("{version}@{sha}")),
        (Some(version), None) => Some(version.to_string()),
        (None, Some(sha)) => Some(format!("@{sha}")),
        (None, None) => None,
    }
}

fn power_summary(power: &Value, low_battery_drain: bool) -> Option<String> {
    let map = power.as_object()?;
    let on_ac = map.get("on_ac").and_then(Value::as_bool)?;
    let mut words = vec![if on_ac { "AC" } else { "battery" }.to_string()];
    if let Some(pct) = map.get("battery_pct").and_then(Value::as_u64) {
        words.push(format!("{pct}%"));
    }
    if map.get("charging").and_then(Value::as_bool) == Some(true) {
        words.push("charging".to_string());
    } else if !on_ac {
        words.push("discharging".to_string());
    }
    if let Some(mins) = map.get("remaining_mins").and_then(Value::as_u64) {
        words.push(format!("{}h{:02}m", mins / 60, mins % 60));
    }
    if low_battery_drain {
        words.push("LOW-BATTERY DRAIN".to_string());
    }
    Some(words.join(" "))
}

/// The v1 nodes' table (nothing when there is none).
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
    let row = |cells: [&str; 6]| {
        format!(
            "{:<16} {:<22} {:<6} {:>7} {:<14} {}",
            cells[0], cells[1], cells[2], cells[3], cells[4], cells[5]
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
        if let Some(node_power) = &node.power
            && let Some(summary) =
                power_summary(node_power, power::low_battery(node_power, threshold))
        {
            beat.push_str("  ");
            beat.push_str(&summary);
        }
        if let Some(build) = build_summary(node) {
            beat.push_str("  ");
            beat.push_str(&build);
        }
        // Issue #350: the rollout verdict is the last BEAT cell segment so
        // the exact contract wording (`current`, `upgrading to X`,
        // `rolled back from X: <reason>`, `behind`) is greppable in the
        // table and mirrored by the web UI.
        if let Some(rollout) = rollout_for(node, release) {
            beat.push_str("  ");
            beat.push_str(&rollout_text(&rollout));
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
    let originals: Vec<String> = v1
        .iter()
        .map(|node| state_of(node, now, lost_after_ms))
        .collect();
    let mut array = Value::Array(
        v1.iter()
            .zip(&originals)
            .map(|(node, original_state)| {
                let mut obj = json_of(node, now, lost_after_ms, release);
                let mapped = if node.drained {
                    "drained"
                } else if node.status == NodeStatus::Active
                    && !is_lost(node, now, lost_after_ms)
                    && !node.degraded
                {
                    "live"
                } else {
                    original_state.as_str()
                };
                if let Some(fields) = obj.as_object_mut() {
                    fields.insert("state".to_string(), Value::String(mapped.to_string()));
                }
                obj
            })
            .collect(),
    );
    power::with_soft_drain(&mut array, threshold);
    let mut items = match array {
        Value::Array(items) => items,
        _ => Vec::new(),
    };
    for (entry, original_state) in items.iter_mut().zip(originals) {
        if let Some(fields) = entry.as_object_mut() {
            fields.insert("state".to_string(), Value::String(original_state));
        }
    }
    items
}

/// The P1 nodes' JSON array with the v1 nodes appended (soft-drained using
/// `SPAWN_NODE_LOW_BATTERY_PCT`).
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

/// Read the active fleet release ledger row for the rollout views. A missing
/// table/schema (older deployments) or a read error degrades to `None` with a
/// warning, exactly like the v1 nodes' own tolerance.
fn active_release(store: &PostgresStore) -> Option<NodeRelease> {
    match store.node_release() {
        Ok(release) => release,
        Err(error) => {
            eprintln!("spawn node list: active node release not read: {error}");
            None
        }
    }
}

/// `spawn node list [--json]`: the P1 nodes as before, then the v1 ones.
pub(super) fn list_command(words: &[String]) -> Result<i32, String> {
    let json = match words {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => return Err(USAGE.to_string()),
    };
    let store = open_store()?;
    let threshold = power::low_battery_from_env();
    let mut nodes = store.nodes().map_err(|error| error.to_string())?;
    power::with_soft_drain(&mut nodes, threshold);
    // A store whose schema has no v1 table yet lists its P1 nodes alone.
    let v1 = store.nodes_v1().unwrap_or_else(|error| {
        eprintln!("spawn node list: the spawn-node v1 nodes not read: {error}");
        Vec::new()
    });
    let lost_ms = if v1.is_empty() {
        DEFAULT_NODE_LOST_MS
    } else {
        lost_after_ms(&store)
    };
    let release = active_release(&store);
    let now = now_ms();
    if json {
        let nodes = if v1.is_empty() {
            nodes
        } else {
            merged_json_with_policy(nodes, &v1, now, threshold, lost_ms, release.as_ref())
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&nodes).unwrap_or_default()
        );
    } else {
        let p1_lines = super::lines(&nodes, now);
        let p1_empty = nodes.as_array().is_none_or(Vec::is_empty);
        if !p1_empty || v1.is_empty() {
            for line in p1_lines {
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
            drained: false,
            degraded: false,
            lost_recorded: false,
            host_fault_strikes: 0,
            boot_id: None,
            beat_seq: 0,
            last_beat_ms: Some(1_000_000),
            spec_sha256: None,
            spec: None,
            warm_bases: Vec::new(),
            power: None,
            build_sha: None,
            node_version: None,
            load1_milli: None,
            mem_available_mb: None,
            mem_total_bytes: None,
            mem_avail_bytes: None,
            tmpfs_free_mb: None,
            tmpfs_total_mb: None,
            capacities: None,
            spec_matched: true,
            beat_state: Some("idle".into()),
            unready_reasons: Vec::new(),
            root_disk_misuse: false,
            scratch_free_mb: None,
            scratch_total_mb: None,
            ephemeral_ram_budget_bytes: None,
            disks: Vec::new(),
            upgrade: None,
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
    fn v1_ledger_enroll_drain_revoke_and_failover_policy_e2e() {
        let schema = spawn_postgres::testing::TestSchema::new("nodes_v1_cli");
        let store = PostgresStore::connect_in_schema_with_options(
            schema.url(),
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("pg");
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
        let store = PostgresStore::connect_in_schema_with_options(
            schema.url(),
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("pg");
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
