//! Freshness-gated extraction of Jev `BLOCKED` judgements for node guardians.

use std::collections::BTreeMap;

use serde_json::Value;

use super::{int, text};

const GUARDIAN_JEV_STALE_MS: i64 = 5 * 60_000;

pub(super) struct GuardianJevBlocked {
    pub(super) reason: String,
    judged_at_ms: Option<i64>,
}

impl GuardianJevBlocked {
    pub(super) fn is_fresh(&self, beat_ms: Option<i64>) -> bool {
        match (self.judged_at_ms, beat_ms) {
            (Some(j), Some(b)) => b.saturating_sub(j) <= GUARDIAN_JEV_STALE_MS,
            (None, Some(_)) => false,
            (_, None) => true,
        }
    }
}

pub(super) fn is_excluded_guardian_lifecycle(beat_g: Option<&Value>) -> bool {
    beat_g.is_some_and(|g| {
        g["enabled"] == false
            || matches!(
                text(g, "state"),
                Some(
                    "working"
                        | "degraded"
                        | "restarting"
                        | "offline"
                        | "standby"
                        | "disabled"
                        | "stopped"
                )
            )
    })
}

pub(super) fn lookup_guardian_jev_blocked<'a>(
    node_name: &str,
    beat_g: Option<&Value>,
    merged_state: Option<&str>,
    reported_session: Option<&str>,
    reported_agent: Option<&str>,
    updated_at_ms: Option<i64>,
    jev_blocked: &'a BTreeMap<String, GuardianJevBlocked>,
) -> Option<&'a GuardianJevBlocked> {
    if is_excluded_guardian_lifecycle(beat_g)
        || matches!(
            merged_state,
            Some(
                "working"
                    | "degraded"
                    | "restarting"
                    | "offline"
                    | "standby"
                    | "disabled"
                    | "stopped"
            )
        )
    {
        return None;
    }
    let canonical_session = format!("session_guardian_{node_name}");
    let canonical_agent = format!("agent_guardian_{node_name}");
    let mismatch = |val: Option<&str>, canon: &str| {
        val.map(str::trim)
            .is_some_and(|s| !s.is_empty() && s != canon)
    };
    if mismatch(
        beat_g.and_then(|g| text(g, "session_id")),
        &canonical_session,
    ) || mismatch(beat_g.and_then(|g| text(g, "agent_id")), &canonical_agent)
        || mismatch(reported_session, &canonical_session)
        || mismatch(reported_agent, &canonical_agent)
    {
        return None;
    }
    jev_blocked
        .get(&canonical_session)
        .or_else(|| jev_blocked.get(&canonical_agent))
        .filter(|b| b.is_fresh(updated_at_ms))
}

pub(super) fn guardian_jev_blocked_map(agents: &Value) -> BTreeMap<String, GuardianJevBlocked> {
    let mut map = BTreeMap::new();
    for row in agents.as_array().into_iter().flatten() {
        let sid = text(row, "session_id").unwrap_or("");
        let aid = text(row, "agent_id").unwrap_or("");
        let s_node = sid
            .strip_prefix("session_guardian_")
            .filter(|n| !n.is_empty());
        let a_node = aid
            .strip_prefix("agent_guardian_")
            .filter(|n| !n.is_empty());
        let Some(row_node) = (match (s_node, a_node) {
            (Some(sn), Some(an)) if sn == an => Some(sn),
            (Some(sn), None) if aid.is_empty() => Some(sn),
            (None, Some(an)) if sid.is_empty() => Some(an),
            _ => None,
        }) else {
            continue;
        };
        if text(row, "node").is_some_and(|n| !n.is_empty() && n != row_node) {
            continue;
        }
        let blocked = (text(&row["status"], "kind") == Some("needs_owner")
            && text(&row["status"]["ask"], "what") == Some("blocked"))
            || text(&row["judgement"], "state") == Some("BLOCKED");
        if !blocked {
            continue;
        }
        let reason = text(&row["status"]["ask"], "reason")
            .or_else(|| text(&row["status"]["ask"], "text"))
            .or_else(|| {
                text(&row["judgement"], "attention_reason")
                    .filter(|s| !matches!(*s, "blocked" | "needs_human"))
            })
            .and_then(crate::serve::agent_status::sanitize_activity_line)
            .unwrap_or_else(|| {
                if text(&row["judgement"], "ambiguity") == Some("engine_error") {
                    "API or engine error — needs attention".to_string()
                } else {
                    "Blocked — needs attention".to_string()
                }
            });
        let judged_at_ms = int(row, "judged_at_ms");
        map.insert(
            format!("session_guardian_{row_node}"),
            GuardianJevBlocked {
                reason: reason.clone(),
                judged_at_ms,
            },
        );
        map.insert(
            format!("agent_guardian_{row_node}"),
            GuardianJevBlocked {
                reason,
                judged_at_ms,
            },
        );
    }
    map
}

pub(super) fn guardian_pane_node(pane: &spawn_core::tui::DiscoveredTerminal) -> Option<String> {
    pane.machine
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            pane.address
                .split_once('/')
                .map(|(n, _)| n)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            pane.labels
                .get("spawn_node")
                .map(String::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string)
}

pub(super) fn is_guardian_row(row: &Value) -> bool {
    text(row, "role") == Some("node_guardian")
        || text(row, "session_id").is_some_and(|s| s.starts_with("session_guardian_"))
        || text(row, "agent_id").is_some_and(|a| a.starts_with("agent_guardian_"))
}

pub(super) fn guardian_row_node(row: &Value) -> Option<&str> {
    text(row, "node")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            text(row, "session_id").and_then(|s| {
                s.strip_prefix("session_guardian_")
                    .filter(|n| !n.is_empty())
            })
        })
        .or_else(|| {
            text(row, "agent_id")
                .and_then(|a| a.strip_prefix("agent_guardian_").filter(|n| !n.is_empty()))
        })
}
