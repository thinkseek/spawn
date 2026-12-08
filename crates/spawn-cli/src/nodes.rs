//! The nodes (multi-host; docs/fleet-architecture.md §1.2): the machines
//! Spawn may use. Remote work runs on Go `spawn-node` v1 nodes ([`v1`]):
//! each enrolls with a one-time token, connects outbound-only over signed
//! HTTPS to `spawn-node-gateway`, and its own heartbeats keep its liveness
//! in `spawn_node_state`. The primary never reaches into a node.
//!
//! `spawn node ...` ([`command`]): `enroll-token` and `revoke` for v1
//! nodes, and `list`, `drain`, `undrain` over both the v1 nodes and the
//! P1 nodes the store still holds from before (`node.joined` records),
//! `remove` for a P1 one. The P1 SSH track (`spawn node add --ssh`,
//! `spawn node probe` and the loop's SSH heartbeat worker) was retired in
//! ADR-008 Purge-2B; the Issue #85/#87 TCP/UDP/coordinator mesh (`serve`,
//! `register`, `coord`, `connect`) in Issue #113 Phase 2d. Every retired
//! verb is refused with the way to v1.

use serde_json::{Value, json};

use crate::open_store;
use crate::verify::now_ms;

pub(crate) mod availability;
pub(crate) mod power;
mod release;
pub(crate) mod rollout;
mod v1;

pub(crate) const USAGE: &str = "usage: spawn node list [--json]\n       spawn node drain|undrain|remove <name>   (owner only)\n       spawn node enroll-token <name> [--cell <cell>] [--primary-pubkey <base64url> | --primary-pubkey-file <path>]   (owner only; spawn-node v1)\n       spawn node revoke <name>   (owner only; spawn-node v1)\n       spawn node release <tag> [--dir <path>] [--build-sha <sha>]   (owner only; stage a fleet release)\n       spawn node release off   (owner only; disarm the active release)";

/// The `spawn node` verbs retired, each refused with the way to v1: the
/// P1 SSH track's (ADR-008 Purge-2B) and the sync mesh's (Phase 2d).
pub(crate) const RETIRED_VERBS: [&str; 6] =
    ["add", "probe", "serve", "register", "coord", "connect"];

/// Whether `name` is a node's name: 1 to 63 letters, digits, dots, dashes or
/// underscores, first a letter or digit (`spawn_node_record` holds the same).
pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.len() <= 63
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Bytes as GiB with one decimal, `-` unread.
#[allow(clippy::cast_precision_loss)]
fn gib(bytes: Option<u64>) -> String {
    bytes.map_or_else(
        || "-".to_string(),
        |bytes| format!("{:.1}G", bytes as f64 / 1_073_741_824.0),
    )
}

/// How a node is reached, as `spawn node list` says it: `ssh` (an ssh
/// node, direct), else `<transport>/<mode>` (`tcp/direct`, `udp/relay`,
/// `ssh/relay`, `tcp/hole_punch`); an old join's, ssh and direct.
fn reach(node: &Value) -> String {
    let transport = node["transport"].as_str().unwrap_or("ssh");
    let hops = node["via"].as_array().map_or(0, Vec::len);
    let mode = node["mode"]
        .as_str()
        .unwrap_or(if hops > 0 { "relay" } else { "direct" });
    if transport == "ssh" && mode == "direct" {
        transport.to_string()
    } else {
        format!("{transport}/{mode}")
    }
}

/// A node's hops as `spawn node list` says them, `via a->b`, or nothing.
fn hops_text(node: &Value) -> Option<String> {
    let hops: Vec<&str> = node["via"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    (!hops.is_empty()).then(|| format!("via {}", hops.join("->")))
}

/// A node's power as `spawn node list` says it (`battery 57% discharging
/// 3h12m`, `AC 100%`, `AC`), with `LOW-BATTERY DRAIN` when the soft drain
/// holds it ([`power::with_soft_drain`]); nothing without a power.
fn power_text(node: &Value) -> Option<String> {
    let power = node["power"].as_object()?;
    let on_ac = power.get("on_ac").and_then(Value::as_bool).unwrap_or(false);
    let mut words = vec![if on_ac { "AC" } else { "battery" }.to_string()];
    if let Some(pct) = power.get("battery_pct").and_then(Value::as_u64) {
        words.push(format!("{pct}%"));
    }
    if power.get("charging").and_then(Value::as_bool) == Some(true) {
        words.push("charging".to_string());
    } else if !on_ac {
        words.push("discharging".to_string());
    }
    if let Some(mins) = power.get("remaining_mins").and_then(Value::as_u64) {
        words.push(format!("{}h{:02}m", mins / 60, mins % 60));
    }
    if node["low_battery_drain"] == true {
        words.push("LOW-BATTERY DRAIN".to_string());
    }
    Some(words.join(" "))
}

/// One line per node for `spawn node list`, from the store's list.
fn lines(nodes: &Value, now: i64) -> Vec<String> {
    let nodes = nodes.as_array().map_or(&[][..], Vec::as_slice);
    if nodes.is_empty() {
        return vec![
            "no node joined (spawn node enroll-token <name> enrolls a spawn-node v1 node)"
                .to_string(),
        ];
    }
    let row = |cells: [&str; 8]| {
        format!(
            "{:<16} {:<8} {:<14} {:<8} {:>5} {:>8} {:>8} {}",
            cells[0], cells[1], cells[2], cells[3], cells[4], cells[5], cells[6], cells[7]
        )
    };
    let mut out = vec![row([
        "NAME",
        "STATE",
        "TRANSPORT",
        "ARCH",
        "CORES",
        "MEMORY",
        "DISK",
        "SAMPLED",
    ])];
    for node in nodes {
        let beat = &node["heartbeat"];
        let sampled = beat["at_ms"].as_i64().map_or_else(
            || "never".to_string(),
            |at| {
                format!(
                    "{} s ago (load {}, {} available)",
                    now.saturating_sub(at) / 1000,
                    beat["load1"],
                    gib(beat["mem_available"].as_u64())
                )
            },
        );
        let sampled = match hops_text(node) {
            Some(hops) => format!("{sampled}  {hops}"),
            None => sampled,
        };
        let sampled = match power_text(node) {
            Some(power) => format!("{sampled}  {power}"),
            None => sampled,
        };
        out.push(row([
            node["name"].as_str().unwrap_or("?"),
            node["state"].as_str().unwrap_or("?"),
            &reach(node),
            node["arch"].as_str().unwrap_or("?"),
            &node["cores"].to_string(),
            &gib(node["mem_total"].as_u64()),
            &gib(beat["disk_free"].as_u64().or(node["disk_free"].as_u64())),
            &sampled,
        ]));
    }
    out
}

/// The node's name, the first word after the verb, and the words after it.
fn name_word(words: &[String]) -> Result<(&str, &[String]), String> {
    let Some((name, rest)) = words.split_first() else {
        return Err(USAGE.to_string());
    };
    if !valid_name(name) {
        return Err(format!(
            "a node's name is 1 to 63 letters, digits, dots, dashes or underscores, \
             first a letter or digit\n{USAGE}"
        ));
    }
    Ok((name, rest))
}

/// `spawn node ...`.
pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let Some((verb, words)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match verb.as_str() {
        retired if RETIRED_VERBS.contains(&retired) => Err(format!(
            "spawn node {verb} has been retired in favor of Go `spawn-node` (use `spawn node enroll-token` to enroll a v1 node)\n{USAGE}"
        )),
        // spawn-node v1 (nodes/v1.rs): its own two verbs, and `list`,
        // `drain` and `undrain` over both kinds of node.
        "enroll-token" => v1::enroll_token_command(words),
        "revoke" => v1::revoke_command(words),
        "list" => v1::list_command(words),
        "release" => release::release_command(words),
        "drain" | "undrain" | "remove" => {
            let (name, more) = name_word(words)?;
            if let Some(word) = more.first() {
                return Err(format!("unexpected argument {word}\n{USAGE}"));
            }
            let store = open_store()?;
            if verb != "remove"
                && let Some(line) = v1::drain(&store, name, verb == "drain")?
            {
                println!("{line}");
                return Ok(0);
            }
            let kind = format!("node.{verb}{}", if verb == "remove" { "d" } else { "ed" });
            let event = store
                .node_record(&json!({"type": kind, "name": name}))
                .map_err(|error| error.to_string())?;
            println!("node {name}: {kind} (event {event})");
            Ok(0)
        }
        _ => Err(USAGE.to_string()),
    }
}

#[cfg(test)]
mod tests;
