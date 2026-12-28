//! Fleet nodes (`spawn node ...`): v1 enrollment/revocation/releases and unified list/drain/undrain.

use serde_json::{Value, json};

use crate::open_store;
use crate::verify::now_ms;

pub(crate) mod availability;
pub(crate) mod power;
mod release;
pub(crate) mod rollout;
mod toolchain;
mod v1;

pub(crate) const USAGE: &str = "usage: spawn node list [--json]\n       spawn node drain|undrain|remove <name>   (owner only)\n       spawn node enroll-token <name> [--cell <cell>] [--primary-pubkey <base64url> | --primary-pubkey-file <path>]   (owner only; spawn-node v1)\n       spawn node revoke <name>   (owner only; spawn-node v1)\n       spawn node release <tag> [--dir <path>] [--build-sha <sha>]   (owner only; stage a fleet release)\n       spawn node release off   (owner only; disarm the active release)\n       spawn node toolchain set --manifest <path>   (owner only; arm gate toolchain auto-push)\n       spawn node toolchain off   (owner only; disarm gate toolchain auto-push)\n       spawn node toolchain status [--json]   (show armed gate toolchain & per-node state)";

pub(crate) const RETIRED_VERBS: [&str; 6] =
    ["add", "probe", "serve", "register", "coord", "connect"];

pub(crate) fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.len() <= 63
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub(crate) fn valid_tag(tag: &str) -> bool {
    let body = tag.strip_prefix('v').unwrap_or(tag);
    let mut cs = body.chars();
    let ok = |ch: char| ch.is_ascii_alphanumeric() || "._-".contains(ch);
    (1..=64).contains(&body.len())
        && cs.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
        && cs.all(ok)
}

#[allow(clippy::cast_precision_loss)]
fn gib(bytes: Option<u64>) -> String {
    bytes.map_or_else(
        || "-".to_string(),
        |b| format!("{:.1}G", b as f64 / 1_073_741_824.0),
    )
}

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

fn format_power(power: &Value, low_battery_drain: bool, require_on_ac: bool) -> Option<String> {
    let map = power.as_object()?;
    let on_ac = match map.get("on_ac").and_then(Value::as_bool) {
        Some(v) => v,
        None if require_on_ac => return None,
        None => false,
    };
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

fn lines(nodes: &Value, now: i64) -> Vec<String> {
    let nodes = nodes.as_array().map_or(&[][..], Vec::as_slice);
    if nodes.is_empty() {
        return vec![
            "no node joined (spawn node enroll-token <name> enrolls a spawn-node v1 node)"
                .to_string(),
        ];
    }
    let row = |c: [&str; 8]| {
        format!(
            "{:<16} {:<8} {:<14} {:<8} {:>5} {:>8} {:>8} {}",
            c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]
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
        let mut sampled = beat["at_ms"].as_i64().map_or_else(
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
        let hops: Vec<&str> = node["via"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !hops.is_empty() {
            sampled.push_str("  via ");
            sampled.push_str(&hops.join("->"));
        }
        if let Some(p) = format_power(&node["power"], node["low_battery_drain"] == true, false) {
            sampled.push_str("  ");
            sampled.push_str(&p);
        }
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

fn name_word(words: &[String]) -> Result<(&str, &[String]), String> {
    let (name, rest) = words.split_first().ok_or_else(|| USAGE.to_string())?;
    if !valid_name(name) {
        return Err(format!(
            "a node's name is 1 to 63 letters, digits, dots, dashes or underscores, first a letter or digit\n{USAGE}"
        ));
    }
    Ok((name, rest))
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let (verb, words) = rest.split_first().ok_or_else(|| USAGE.to_string())?;
    match verb.as_str() {
        r if RETIRED_VERBS.contains(&r) => Err(format!(
            "spawn node {verb} has been retired in favor of Go `spawn-node` (use `spawn node enroll-token` to enroll a v1 node)\n{USAGE}"
        )),
        "enroll-token" => v1::enroll_token_command(words),
        "revoke" => v1::revoke_command(words),
        "list" => v1::list_command(words),
        "release" => release::release_command(words),
        "toolchain" => toolchain::toolchain_command(words),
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
                .map_err(|e| e.to_string())?;
            println!("node {name}: {kind} (event {event})");
            Ok(0)
        }
        _ => Err(USAGE.to_string()),
    }
}

#[cfg(test)]
mod tests;
