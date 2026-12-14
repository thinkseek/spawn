//! `GET /api/context/digest`: compact fleet summary and bounded Markdown digest.

use std::collections::BTreeMap;

use serde_json::{Value, json};

pub(super) const DIGEST_TEXT_MAX: usize = 4000;
const MISSIONS_MAX: usize = 8;
const APPROVALS_MAX: usize = 10;
const NOTES_MAX: usize = 6;
const REASON_CHARS: usize = 240;
const NOTE_CHARS: usize = 240;

fn clip(text: &str, chars: usize) -> String {
    let masked = spawn_core::redact::redact(text.trim());
    let mut out: String = masked.chars().take(chars).collect();
    if masked.chars().count() > chars {
        out.push('…');
    }
    out
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

#[derive(Debug, Default)]
pub(super) struct Parts {
    pub(super) sessions: Vec<Value>,
    pub(super) live: usize,
    pub(super) nodes: Value,
    pub(super) board: Value,
    pub(super) gates: Value,
    pub(super) approvals: Vec<Value>,
    pub(super) for_owner: Value,
    pub(super) coord_view_inputs: Option<Value>,
    pub(super) warnings: Vec<String>,
}

fn last_failure(mission: &Value, gates: &Value) -> Value {
    mission["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|task| {
            let id = task["id"].as_i64()?;
            let gate = &gates[id.to_string()];
            let verdict = gate["verdict"].as_str()?;
            (verdict != "accepted").then(|| {
                json!({
                    "task": id, "verdict": verdict,
                    "reason": gate["reason"].as_str().map(|reason| clip(reason, REASON_CHARS)),
                    "at_ms": gate["at_ms"],
                })
            })
        })
        .max_by_key(|failure| failure["at_ms"].as_i64().unwrap_or(0))
        .unwrap_or(Value::Null)
}

fn compose_missions(board: &Value, gates: &Value) -> Vec<Value> {
    board["missions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|mission| matches!(mission["state"].as_str(), Some("open" | "active")))
        .take(MISSIONS_MAX)
        .map(|mission| {
            let open_tasks = mission["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|task| {
                    !matches!(
                        task["state"].as_str(),
                        Some("accepted" | "landed" | "cancelled")
                    )
                })
                .count();
            json!({
                "id": mission["id"],
                "title": clip(first_line(mission["text"].as_str().unwrap_or("")), 120),
                "state": mission["state"],
                "halted": mission["halt"]["reason"].as_str().map(|reason| clip(reason, REASON_CHARS)),
                "open_tasks": open_tasks,
                "last_gate_failure": last_failure(mission, gates),
            })
        })
        .collect()
}

fn compose_dag(raw_inputs: Option<&Value>) -> Value {
    raw_inputs
        .and_then(|raw| serde_json::from_value::<crate::coord_view::ViewInputs>(raw.clone()).ok())
        .and_then(|inputs| crate::coord_view::dag_summary(&inputs))
        .and_then(|projection| serde_json::to_value(projection).ok())
        .unwrap_or(Value::Null)
}

pub(super) fn compose(parts: &Parts, now: i64) -> Value {
    let mut states: BTreeMap<String, usize> = BTreeMap::new();
    for session in &parts.sessions {
        let state = session["observation"]["state"]
            .as_str()
            .unwrap_or("UNJUDGED")
            .to_string();
        *states.entry(state).or_default() += 1;
    }
    let fleet = json!({"sessions": parts.sessions.len(), "live": parts.live, "states": states});
    let nodes: Vec<Value> = parts
        .nodes
        .as_array()
        .into_iter()
        .flatten()
        .map(|node| {
            json!({
                "name": node["name"], "state": node["state"],
                "load1": node["heartbeat"]["load1"],
                "mem_available": node["heartbeat"]["mem_available"],
                "power": node["power"],
                "low_battery_drain": node["low_battery_drain"],
                "effective_drained": node["effective_drained"],
                "schedulable": node["schedulable"],
            })
        })
        .collect();
    let missions = compose_missions(&parts.board, &parts.gates);
    let approvals: Vec<Value> = parts
        .approvals
        .iter()
        .take(APPROVALS_MAX)
        .map(|item| {
            json!({
                "id": item["id"], "kind": item["kind"], "session_id": item["session_id"],
                "label": clip(item["label"].as_str().unwrap_or(""), 160),
            })
        })
        .collect();
    let for_owner: Vec<Value> = parts
        .for_owner
        .as_array()
        .into_iter()
        .flatten()
        .filter(|note| note["settled"] != true)
        .take(NOTES_MAX)
        .map(|note| {
            json!({"text": clip(note["text"].as_str().unwrap_or(""), NOTE_CHARS), "at_ms": note["at_ms"]})
        })
        .collect();
    let dag = compose_dag(parts.coord_view_inputs.as_ref());
    let text = digest_text(
        &fleet,
        &nodes,
        &missions,
        &approvals,
        &for_owner,
        &dag,
        parts.approvals.len(),
    );
    json!({
        "generated_at_ms": now, "fleet": fleet, "nodes": nodes, "missions": missions,
        "approvals": approvals, "for_owner": for_owner, "dag": dag,
        "digest_text": text, "warnings": parts.warnings,
    })
}

fn push_node_lines(nodes: &[Value], lines: &mut Vec<String>) {
    if nodes.is_empty() {
        return;
    }
    lines.push("### Nodes".to_string());
    for node in nodes {
        let mut words = vec![format!(
            "- {} {}",
            node["name"].as_str().unwrap_or("?"),
            node["state"].as_str().unwrap_or("?")
        )];
        if let Some(load) = node["load1"].as_f64() {
            words.push(format!("load {load:.2}"));
        }
        if let Some(power) = node["power"].as_object() {
            let on_ac = power.get("on_ac").and_then(Value::as_bool) == Some(true);
            let pct = power
                .get("battery_pct")
                .and_then(Value::as_u64)
                .map_or_else(String::new, |pct| format!(" {pct}%"));
            words.push(format!("{}{pct}", if on_ac { "AC" } else { "battery" }));
        }
        if node["low_battery_drain"] == true {
            words.push("LOW-BATTERY soft-drain".to_string());
        } else if node["effective_drained"] == true {
            words.push("drained".to_string());
        }
        lines.push(words.join(", "));
    }
}

fn push_mission_lines(missions: &[Value], lines: &mut Vec<String>) {
    if missions.is_empty() {
        return;
    }
    lines.push("### Missions".to_string());
    for mission in missions {
        let mut line = format!(
            "- #{} {} ({}, {} open tasks)",
            mission["id"],
            mission["title"].as_str().unwrap_or(""),
            mission["state"].as_str().unwrap_or("?"),
            mission["open_tasks"]
        );
        if let Some(halted) = mission["halted"].as_str() {
            line = format!("{line} HALTED: {halted}");
        }
        lines.push(line);
        let failure = &mission["last_gate_failure"];
        if failure.is_object() {
            lines.push(format!(
                "  - last gate failure: task {} {}{}",
                failure["task"],
                failure["verdict"].as_str().unwrap_or("?"),
                failure["reason"]
                    .as_str()
                    .map_or_else(String::new, |reason| format!(": {reason}"))
            ));
        }
    }
}

fn digest_text(
    fleet: &Value,
    nodes: &[Value],
    missions: &[Value],
    approvals: &[Value],
    for_owner: &[Value],
    dag: &Value,
    approvals_total: usize,
) -> String {
    let mut lines = vec!["## Spawn digest".to_string()];
    let states: Vec<String> = fleet["states"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(state, count)| format!("{state} {count}"))
        .collect();
    lines.push(format!(
        "- Fleet: {} sessions, {} live{}",
        fleet["sessions"],
        fleet["live"],
        if states.is_empty() {
            String::new()
        } else {
            format!(" ({})", states.join(", "))
        }
    ));
    push_node_lines(nodes, &mut lines);
    push_mission_lines(missions, &mut lines);
    lines.push(format!("### Pending approvals ({approvals_total})"));
    for item in approvals {
        lines.push(format!(
            "- [{}] {}: {}",
            item["kind"].as_str().unwrap_or("?"),
            item["session_id"].as_str().unwrap_or("mission"),
            item["label"].as_str().unwrap_or("")
        ));
    }
    if !for_owner.is_empty() {
        lines.push("### For the owner".to_string());
        for note in for_owner {
            lines.push(format!("- {}", note["text"].as_str().unwrap_or("")));
        }
    }
    if dag.is_object() {
        let conflicts = dag["lease_conflicts"].as_array().map_or(0, Vec::len);
        lines.push("### Coordination DAG".to_string());
        lines.push(format!(
            "- {} node(s), {} wave(s) (max width {}), critical path {}, {} lease conflict(s)",
            dag["node_count"],
            dag["wave_count"],
            dag["max_wave_width"],
            dag["critical_path_len"],
            conflicts
        ));
    }
    let cut_note = "- (cut short: see /api/context/digest)";
    let mut out = String::new();
    for line in lines {
        let line = line.replace(['\r', '\n'], " ");
        if out.len() + line.len() + 1 + cut_note.len() + 1 > DIGEST_TEXT_MAX {
            out.push_str(cut_note);
            out.push('\n');
            return out;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

fn warn_or<T, E: std::fmt::Display>(
    res: Result<T, E>,
    label: &str,
    warnings: &mut Vec<String>,
) -> Option<T> {
    res.map_err(|e| warnings.push(format!("digest: {label}: {e}")))
        .ok()
}

pub(super) fn digest() -> Result<Value, String> {
    let mut parts = Parts::default();
    let mut warnings = Vec::new();
    // Read `/api/overview` before opening our own store lease so a 1-slot read pool does not deadlock.
    if let Some(overview) = warn_or(super::overview(), "the sessions", &mut warnings) {
        parts.sessions = overview["sessions"].as_array().cloned().unwrap_or_default();
    }
    let store = super::open_store()?;
    if let Some(health) = warn_or(store.fleet_health(), "the fleet", &mut warnings) {
        parts.live = health["live"]
            .as_u64()
            .and_then(|live| usize::try_from(live).ok())
            .unwrap_or(0);
    }
    if let Some(mut nodes) = warn_or(store.nodes(), "the nodes", &mut warnings) {
        crate::nodes::power::with_soft_drain(
            &mut nodes,
            crate::nodes::power::low_battery_from_env(),
        );
        parts.nodes = nodes;
    }
    if let Some(board) = warn_or(store.mission_board(20), "the missions", &mut warnings) {
        parts.board = board;
    }
    if let Some(gates) = warn_or(store.last_gates(), "the gates", &mut warnings) {
        parts.gates = gates;
    }
    parts.coord_view_inputs = warn_or(
        store.coordinator_view_inputs(),
        "the coordination dag",
        &mut warnings,
    );
    drop(store);
    if let Some(read) = warn_or(
        super::approvals::approvals(),
        "the approvals",
        &mut warnings,
    ) {
        parts.approvals = read["items"].as_array().cloned().unwrap_or_default();
    }
    if let Some(view) = warn_or(
        super::attention::attention(super::Freshness::Now),
        "for the owner",
        &mut warnings,
    ) {
        parts.for_owner = view["supervisor"]["for_owner"].clone();
    }
    parts.warnings = warnings;
    Ok(compose(&parts, super::now_ms()))
}

#[cfg(test)]
mod tests;
