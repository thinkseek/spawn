//! Closed agent status derived from fleet board records and execution authority vouching.

use serde::{Deserialize as _, Serialize};
use serde_json::{Value, json};
use spawn_core::authority::{
    ExecutionAuthority, ExecutionDriver, ExecutionVouch, FencingToken, FencingVerdict,
    VouchFreshness,
};

const QUESTION_TOOLS: [&str; 1] = ["AskUserQuestion"];
const PERMISSION_REASON: &str = "WAITING_FOR_USER_PERMISSION";
const PERMISSION_SCREEN: &str = "permission";

#[derive(Debug, Clone, Copy)]
struct Shown {
    since_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum AgentStatus {
    Working {
        since_ms: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        authority: Option<ExecutionAuthority>,
    },
    Idle {
        since_ms: Option<i64>,
    },
    NeedsOwner {
        since_ms: Option<i64>,
        ask: Ask,
    },
    Ended {
        at_ms: Option<i64>,
        end: End,
    },
    Unreachable {
        since_ms: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub(crate) enum Ask {
    Permission {},
    Question {
        text: Option<String>,
    },
    EndStalled {},
    Blocked {
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "how", rename_all = "snake_case")]
pub(crate) enum End {
    Exited { code: Option<i64> },
    Killed { signal: i64 },
    Stopped {},
    Lost {},
    NeverStarted {},
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Facts {
    execution: Execution,
    authority: Option<ExecutionAuthority>,
    freshness: VouchFreshness,
    end_stalled_at: Option<i64>,
    turn: Turn,
    tool: Option<(String, Option<i64>)>,
    jobs: Jobs,
    judged: Option<Judged>,
    screen: Option<Screen>,
    last_event_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Execution {
    None,
    Running { started_at: Option<i64> },
    Ended { at: Option<i64>, end: End },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Jobs {
    None,
    Open { oldest_at: Option<i64> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Open { at: Option<i64>, seq: Option<i64> },
    Ended { at: Option<i64>, seq: Option<i64> },
}

impl Turn {
    fn seq(self) -> Option<i64> {
        match self {
            Self::Open { seq, .. } | Self::Ended { seq, .. } => seq,
        }
    }

    fn holds(self, seq: Option<i64>) -> bool {
        match (seq, self.seq()) {
            (Some(seq), Some(turn)) => seq >= turn,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Judged {
    permission: bool,
    question: Option<String>,
    blocked_reason: Option<String>,
    based_on_seq: Option<i64>,
    at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Screen {
    permission: bool,
    seq: Option<i64>,
    at: Option<i64>,
}

impl Facts {
    fn of(row: &Value) -> Self {
        let (activity, ended) = (&row["activity"], &row["ended"]);
        let execution = if row["execution_id"].is_null() {
            Execution::None
        } else if row["live"].as_bool() == Some(true) {
            Execution::Running {
                started_at: row["started_at_ms"].as_i64(),
            }
        } else {
            let end = match ended["cause"].as_str() {
                Some("stopped") => End::Stopped {},
                Some("lost") => End::Lost {},
                _ => ended["signal"].as_i64().map_or_else(
                    || End::Exited {
                        code: ended["exit_code"].as_i64(),
                    },
                    |signal| End::Killed { signal },
                ),
            };
            Execution::Ended {
                at: row["ended_at_ms"].as_i64(),
                end,
            }
        };
        let (at, seq) = (
            activity["turn_at_ms"].as_i64(),
            activity["turn_seq"].as_i64(),
        );
        let turn = if activity["turn_open"].as_bool() == Some(true) {
            Turn::Open { at, seq }
        } else {
            Turn::Ended { at, seq }
        };
        let tool = activity["current_tool"]
            .as_str()
            .map(|n| (n.to_string(), activity["current_tool_at_ms"].as_i64()));
        let jobs = match activity["jobs"].as_array() {
            Some(jobs) if !jobs.is_empty() => Jobs::Open {
                oldest_at: jobs
                    .iter()
                    .filter_map(|j| j["started_at_ms"].as_i64())
                    .min(),
            },
            _ => Jobs::None,
        };
        let judgement = &row["judgement"];
        let judged = judgement.is_object().then(|| {
            let evidence = &judgement["evidence"];
            let state_blocked = judgement["state"].as_str() == Some("BLOCKED");
            let engine_error_attn = judgement["ambiguity"].as_str() == Some("engine_error")
                && judgement["attention"].as_bool() == Some(true);
            let blocked_reason = (state_blocked || engine_error_attn).then(|| {
                if judgement["ambiguity"].as_str() == Some("engine_error") {
                    "API or engine error — needs attention".to_string()
                } else {
                    judgement["attention_reason"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty() && *s != "blocked")
                        .and_then(sanitize_activity_line)
                        .unwrap_or_else(|| "Blocked — needs attention".to_string())
                }
            });
            Judged {
                permission: judgement["reason"].as_str() == Some(PERMISSION_REASON)
                    || evidence["permission_pending"].as_bool() == Some(true)
                    || evidence["screen"].as_str() == Some(PERMISSION_SCREEN),
                question: judgement["human_question"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                    .map(str::to_string),
                blocked_reason,
                based_on_seq: judgement["based_on_seq"].as_i64(),
                at: row["judged_at_ms"].as_i64(),
            }
        });
        let screen = activity["screen_state"].as_str().map(|state| Screen {
            permission: state == PERMISSION_SCREEN,
            seq: activity["screen_seq"].as_i64(),
            at: activity["screen_at_ms"].as_i64(),
        });
        let (freshness, authority) = eval_vouch(row);
        Self {
            execution,
            freshness,
            authority,
            end_stalled_at: row["end_stalled_at_ms"].as_i64(),
            turn,
            tool,
            jobs,
            judged,
            screen,
            last_event_at: last_event_at(row),
        }
    }

    fn permission(&self) -> Option<Shown> {
        let judged = self
            .judged
            .as_ref()
            .filter(|j| self.turn.holds(j.based_on_seq));
        let screen = self.screen.as_ref().filter(|s| self.turn.holds(s.seq));
        match (screen, judged) {
            (Some(s), Some(j)) if s.seq > j.based_on_seq => {
                s.permission.then_some(Shown { since_ms: s.at })
            }
            (_, Some(j)) => j.permission.then_some(Shown { since_ms: j.at }),
            (Some(s), None) => s.permission.then_some(Shown { since_ms: s.at }),
            (None, None) => None,
        }
    }

    fn screen_overrides_judged(&self, judged: &Judged) -> bool {
        self.screen
            .as_ref()
            .is_some_and(|s| self.turn.holds(s.seq) && s.seq > judged.based_on_seq)
    }

    fn status(&self) -> AgentStatus {
        let started_at = match &self.execution {
            Execution::None => {
                return AgentStatus::Ended {
                    at_ms: None,
                    end: End::NeverStarted {},
                };
            }
            Execution::Ended { at, end } => {
                return AgentStatus::Ended {
                    at_ms: *at,
                    end: end.clone(),
                };
            }
            Execution::Running { started_at } => *started_at,
        };
        if let Some(at) = self.end_stalled_at {
            return AgentStatus::NeedsOwner {
                since_ms: Some(at),
                ask: Ask::EndStalled {},
            };
        }
        if matches!(self.freshness, VouchFreshness::Expired {}) {
            return AgentStatus::Unreachable {
                since_ms: self.last_event_at,
            };
        }
        if let Some((_, at)) = self
            .tool
            .as_ref()
            .filter(|(n, _)| QUESTION_TOOLS.contains(&n.as_str()))
        {
            return AgentStatus::NeedsOwner {
                since_ms: *at,
                ask: Ask::Question { text: None },
            };
        }
        if let Some(Shown { since_ms }) = self.permission() {
            return AgentStatus::NeedsOwner {
                since_ms,
                ask: Ask::Permission {},
            };
        }
        if let (Some(judged), Turn::Ended { .. }) = (&self.judged, self.turn)
            && self.turn.holds(judged.based_on_seq)
            && let Some(text) = &judged.question
        {
            return AgentStatus::NeedsOwner {
                since_ms: judged.at,
                ask: Ask::Question {
                    text: Some(text.clone()),
                },
            };
        }
        if let Some(judged) = &self.judged
            && self.turn.holds(judged.based_on_seq)
            && !self.screen_overrides_judged(judged)
            && let Some(reason) = &judged.blocked_reason
        {
            return AgentStatus::NeedsOwner {
                since_ms: judged.at,
                ask: Ask::Blocked {
                    reason: Some(reason.clone()),
                },
            };
        }
        let working = |since_ms| AgentStatus::Working {
            since_ms,
            authority: self.authority.clone(),
        };
        match self.turn {
            Turn::Open { at, .. } => working(at),
            Turn::Ended { at, .. } => {
                if let Some((_, tool_at)) = &self.tool {
                    working(*tool_at)
                } else if let Jobs::Open { oldest_at } = self.jobs {
                    working(oldest_at)
                } else {
                    AgentStatus::Idle {
                        since_ms: at.or(started_at),
                    }
                }
            }
        }
    }
}

fn eval_vouch(row: &Value) -> (VouchFreshness, Option<ExecutionAuthority>) {
    let vouch = ExecutionVouch::deserialize(&row["vouch"]).ok();
    let current_token = FencingToken::deserialize(&row["authority"]).ok();
    match (&vouch, &current_token, row["as_of_ms"].as_i64()) {
        (Some(evidence), Some(current), Some(now))
            if matches!(
                current.verdict(&evidence.authority),
                FencingVerdict::Accepted {}
            ) =>
        {
            let driver_ok = row["authority"].get("driver").is_none_or(|driver| {
                matches!(
                    (driver.as_str(), evidence.driver),
                    (Some("herdr_local"), ExecutionDriver::HerdrLocal {})
                        | (Some("remote_sandbox"), ExecutionDriver::RemoteSandbox {})
                )
            });
            if driver_ok {
                (
                    evidence.freshness(now),
                    Some(evidence.execution_authority()),
                )
            } else {
                (VouchFreshness::Expired {}, None)
            }
        }
        _ if row.get("vouch").is_none() && row["watched"] == true => (
            VouchFreshness::Fresh {},
            ExecutionAuthority::deserialize(&row["authority"]).ok(),
        ),
        _ => (VouchFreshness::Expired {}, None),
    }
}

fn last_event_at(row: &Value) -> Option<i64> {
    let activity = &row["activity"];
    activity["last_event_at_ms"]
        .as_i64()
        .or_else(|| activity["turn_at_ms"].as_i64())
        .or_else(|| row["started_at_ms"].as_i64())
}

pub(crate) fn with_status(agents: &mut Value) {
    for row in agents.as_array_mut().into_iter().flatten() {
        apply_status(row);
    }
}

pub(super) fn apply_status(row: &mut Value) {
    let facts = Facts::of(row);
    if let Some(fields) = row.as_object_mut() {
        fields.insert("status".to_string(), json!(facts.status()));
        if fields.contains_key("vouch") {
            fields.insert(
                "watched".into(),
                json!(matches!(facts.freshness, VouchFreshness::Fresh {})),
            );
        }
    }
}

const MAX_ACTIVITY_CHARS: usize = 120;

pub(crate) fn sanitize_activity_line(raw: &str) -> Option<String> {
    let cleaned = spawn_core::tui::sanitize_title(raw);
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(MAX_ACTIVITY_CHARS).collect();
    if chars.next().is_some() {
        let mut trimmed: String = head.chars().take(MAX_ACTIVITY_CHARS - 1).collect();
        trimmed.push('…');
        Some(trimmed)
    } else {
        Some(head)
    }
}

pub(crate) fn board_activity_line(row: &Value) -> Option<String> {
    if row.pointer("/status/kind").and_then(Value::as_str) == Some("needs_owner") {
        return match row.pointer("/status/ask/what").and_then(Value::as_str) {
            Some("permission") => Some("Waiting for permission".to_string()),
            Some("end_stalled") => Some("End stalled — needs owner".to_string()),
            Some("blocked") => row
                .pointer("/status/ask/reason")
                .and_then(Value::as_str)
                .and_then(sanitize_activity_line)
                .or_else(|| Some("Blocked — needs attention".to_string())),
            Some("question") => row
                .pointer("/status/ask/text")
                .and_then(Value::as_str)
                .and_then(sanitize_activity_line)
                .or_else(|| Some("Waiting for answer".to_string())),
            _ => None,
        };
    }
    let tool = row
        .pointer("/activity/current_tool")
        .and_then(Value::as_str)
        .and_then(sanitize_activity_line);
    let summary = row
        .pointer("/activity/current_tool_summary")
        .and_then(Value::as_str)
        .and_then(sanitize_activity_line);
    match (tool, summary) {
        (Some(t), Some(s)) if s.starts_with(&t) => return Some(s),
        (Some(t), Some(s)) => return sanitize_activity_line(&format!("{t} · {s}")),
        (None, Some(s)) => return Some(s),
        (Some(t), None) => return Some(t),
        (None, None) => {}
    }
    for candidate in [
        row["task_title"].as_str(),
        row.pointer("/remote/task_title").and_then(Value::as_str),
        row.pointer("/activity/last_event_name")
            .and_then(Value::as_str),
        row["label"].as_str(),
    ] {
        if let Some(line) = candidate.and_then(sanitize_activity_line) {
            return Some(line);
        }
    }
    None
}

fn board_agent_status(row: &Value) -> Option<&'static str> {
    match row.pointer("/status/kind").and_then(Value::as_str)? {
        "working" => Some("working"),
        "needs_owner" => Some("blocked"),
        "idle" | "queued" => Some("idle"),
        _ => None,
    }
}

fn board_agent_phase(row: &Value) -> Option<&'static str> {
    match row.pointer("/status/kind").and_then(Value::as_str)? {
        "working" => Some("working"),
        "needs_owner" => {
            if row.pointer("/status/ask/what").and_then(Value::as_str) == Some("permission") {
                Some("waiting_approval")
            } else if row.pointer("/judgement/ambiguity").and_then(Value::as_str)
                == Some("engine_error")
                || row
                    .pointer("/status/ask/reason")
                    .and_then(Value::as_str)
                    .is_some_and(|r| r.contains("API or engine error"))
            {
                Some("error")
            } else {
                Some("waiting_input")
            }
        }
        "idle" | "queued" => Some("idle"),
        _ => None,
    }
}

fn row_matches_machine(row: &Value, machine: Option<&str>) -> bool {
    let Some(m) = machine else {
        return true;
    };
    if row["node"].as_str().is_some_and(|n| n != m) {
        return false;
    }
    if row["terminal"]
        .as_str()
        .and_then(|t| t.split_once('/').map(|(n, _)| n))
        .is_some_and(|n| n != m)
    {
        return false;
    }
    true
}

fn match_board_row<'a>(terminal: &Value, rows: &'a [Value]) -> Option<&'a Value> {
    let machine = terminal["machine"].as_str().filter(|s| !s.is_empty());
    if let (Some(node), Some(job)) = (machine, terminal["labels"]["spawn_job_id"].as_str()) {
        let target = format!("{node}/{job}");
        let exec = format!("exec_{job}");
        return rows.iter().find(|r| {
            r["live"] == true
                && (r["terminal"] == target
                    || (r.pointer("/remote/node").and_then(Value::as_str) == Some(node)
                        && (r.pointer("/remote/job_id").and_then(Value::as_str) == Some(job)
                            || r["execution_id"].as_str() == Some(exec.as_str()))))
        });
    }
    let addr = terminal["address"].as_str().unwrap_or_default();
    let term_name = terminal["origin"]["terminal_name"]
        .as_str()
        .unwrap_or_default();
    let owner_session = terminal["origin"]["owner_session"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            terminal["labels"]["spawn_session_id"]
                .as_str()
                .filter(|s| !s.is_empty())
        });
    let agent_id = terminal["labels"]["spawn_agent_id"]
        .as_str()
        .filter(|s| !s.is_empty());

    let live_same_node = || {
        rows.iter()
            .filter(|r| r["live"] == true && row_matches_machine(r, machine))
    };
    live_same_node()
        .find(|r| {
            (!addr.is_empty() && r["terminal"] == addr)
                || (!term_name.is_empty() && r["terminal"] == term_name)
        })
        .or_else(|| {
            owner_session
                .and_then(|s| live_same_node().find(|r| r["session_id"].as_str() == Some(s)))
        })
        .or_else(|| {
            agent_id.and_then(|a| live_same_node().find(|r| r["agent_id"].as_str() == Some(a)))
        })
}

pub(super) fn attach_runtime(terminals: &mut Value, board: &Value) {
    let Some(rows) = board.as_array() else {
        return;
    };
    for terminal in terminals.as_array_mut().into_iter().flatten() {
        if terminal["origin"]["kind"] != "spawn_managed" {
            continue;
        }
        let Some(row) = match_board_row(terminal, rows) else {
            continue;
        };
        for key in ["execution_id", "live", "watched", "status", "authority"] {
            terminal[key] = row[key].clone();
        }
        let derived = board_agent_status(row);
        if (derived == Some("blocked")
            || terminal
                .get("agent_status")
                .and_then(Value::as_str)
                .is_none_or(|s| s == "unknown" || s.trim().is_empty()))
            && let Some(derived) = derived
        {
            terminal["agent_status"] = json!(derived);
            if let Some(phase) = board_agent_phase(row) {
                terminal["agent_phase"] = json!(phase);
            }
        }
        let empty_activity = terminal
            .get("current_activity")
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty());
        if (derived == Some("blocked") || empty_activity)
            && let Some(activity) = board_activity_line(row)
        {
            terminal["current_activity"] = json!(activity);
        }
    }
}

pub(crate) fn is_synthetic_ghost(row: &Value) -> bool {
    let synthetic = row["agent_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("agent_term_"))
        || row["session_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("session_term_"));
    synthetic
        && row.pointer("/status/kind").and_then(Value::as_str) == Some("ended")
        && row.pointer("/status/end/how").and_then(Value::as_str) == Some("never_started")
}

pub(crate) fn filter_synthetic_ghosts(agents: &mut Value) {
    if let Some(rows) = agents.as_array_mut() {
        rows.retain(|row| !is_synthetic_ghost(row));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_796_050_000_000;
    const MIN: i64 = 60_000;
    const WATCHING: bool = true;
    const NOBODY: bool = false;

    fn idle_row(ago: i64) -> Value {
        json!({
            "session_id": "session_supervisor", "execution_id": "exec_5118",
            "live": true, "watched": true, "started_at_ms": NOW - 2 * ago,
            "ended_at_ms": null, "ended": null, "end_stalled_at_ms": null,
            "state": "WAITING", "judged_at_ms": NOW - ago + MIN,
            "judgement": {
                "judge": "jev", "state": "WAITING", "reason": "WAITING_FOR_USER_INPUT",
                "attention": true, "attention_reason": "needs_human", "needs_human": 0.66,
                "based_on_seq": 40, "evidence": {"permission_pending": false, "screen": null}
            },
            "activity": {
                "current_tool": null, "current_tool_at_ms": null, "jobs": [],
                "last_event_at_ms": NOW - ago, "turn_open": false,
                "turn_at_ms": NOW - ago, "turn_seq": 40
            }
        })
    }

    fn fields_in(row: &Value, watched: bool) -> Value {
        let mut row = row.clone();
        row["watched"] = json!(watched);
        let mut agents = json!([row]);
        with_status(&mut agents);
        agents[0].clone()
    }

    fn fields_of(row: &Value) -> Value {
        fields_in(row, WATCHING)
    }

    fn status_of(row: &Value) -> Value {
        fields_of(row)["status"].clone()
    }

    fn row_with(ago: i64, f: impl FnOnce(&mut Value)) -> Value {
        let mut row = idle_row(ago);
        f(&mut row);
        row
    }

    fn status_with(ago: i64, f: impl FnOnce(&mut Value)) -> Value {
        status_of(&row_with(ago, f))
    }

    fn vouched_row(
        terminal: &str,
        (node, boot, epoch, driver): (&str, &str, i64, &str),
        activity: Value,
        (vouched_at, expires_at): (i64, i64),
    ) -> (Value, Value) {
        let token = json!({"node_id": node, "boot_id": boot, "lease_epoch": epoch});
        let auth =
            json!({"node_id": node, "boot_id": boot, "lease_epoch": epoch, "driver": driver});
        let row = row_with(MIN, |r| {
            r["terminal"] = json!(terminal);
            r["activity"] = activity;
            r["as_of_ms"] = json!(NOW);
            r["authority"] = auth.clone();
            r["vouch"] = json!({
                "driver": driver, "authority": token,
                "vouched_at_ms": vouched_at, "expires_at_ms": expires_at
            });
        });
        (row, auth)
    }

    fn ended_row(ago: i64, ended_at: i64, ended: Value) -> Value {
        row_with(ago, |r| {
            r["live"] = json!(false);
            r["ended_at_ms"] = json!(ended_at);
            r["ended"] = ended;
        })
    }

    #[test]
    fn one_grant_drives_the_board_and_only_its_managed_terminal() {
        let (row, full_authority) = vouched_row(
            "n252/job-1",
            ("n252", "b", 7, "remote_sandbox"),
            json!({"turn_open": true, "turn_at_ms": NOW}),
            (NOW, NOW + 1),
        );
        let current = fields_in(&row, NOBODY);
        assert_eq!(current["watched"], true);
        assert_eq!(
            current["status"],
            json!({"kind": "working", "since_ms": NOW, "authority": full_authority})
        );

        let mut terminals = json!([
            {"machine": "n252", "origin": {"kind": "spawn_managed"}, "labels": {"spawn_job_id": "job-1"}},
            {"machine": "n199", "origin": {"kind": "spawn_managed"}, "labels": {"spawn_job_id": "job-1"}},
            {"machine": "n252", "origin": {"kind": "external"}, "address": "n252/job-1"}
        ]);
        attach_runtime(&mut terminals, &json!([current]));
        assert_eq!(terminals[0]["status"], current["status"]);
        assert_eq!(terminals[0]["authority"], full_authority);
        assert!(terminals[1]["status"].is_null());
        assert!(terminals[2]["status"].is_null());

        let invalidations: [fn(&mut Value); 4] = [
            |r| r["as_of_ms"] = json!(NOW + 1),
            |r| r["vouch"]["authority"]["lease_epoch"] = json!(6),
            |r| r["vouch"]["authority"]["boot_id"] = json!("stale-boot"),
            |r| r["vouch"]["driver"] = json!("herdr_local"),
        ];
        for mutate in invalidations {
            let mut copy = row.clone();
            mutate(&mut copy);
            assert_eq!(status_of(&copy)["kind"], "unreachable");
        }
    }

    #[test]
    fn cross_driver_transition_projects_unified_working_authority_and_unreachable_expiry() {
        let (local, local_auth) = vouched_row(
            "spawn-exec_local_1",
            ("orb", "100", 10, "herdr_local"),
            json!({"turn_open": true, "turn_at_ms": NOW - 2 * MIN}),
            (NOW - 5_000, NOW + 115_000),
        );
        let local_out = fields_in(&local, NOBODY);
        assert_eq!(local_out["watched"], true);
        assert_eq!(
            local_out["status"],
            json!({"kind": "working", "since_ms": NOW - 2 * MIN, "authority": local_auth})
        );
        let mut local_terms = json!([
            {"machine": null, "origin": {"kind": "spawn_managed", "terminal_name": "spawn-exec_local_1"}, "labels": {}}
        ]);
        attach_runtime(&mut local_terms, &json!([local_out]));
        assert_eq!(local_terms[0]["authority"], local_auth);
        assert_eq!(local_terms[0]["status"]["kind"], "working");

        let mut ended = local.clone();
        ended["live"] = json!(false);
        ended["ended_at_ms"] = json!(NOW - MIN);
        ended["ended"] =
            json!({"cause": "stopped", "exit_code": null, "signal": null, "evidence": null});
        assert_eq!(status_of(&ended)["kind"], "ended");

        let (mut remote, remote_auth) = vouched_row(
            "n252/agent-n252-1",
            ("n252", "boot2", 2, "remote_sandbox"),
            json!({"turn_open": true, "turn_at_ms": NOW - 10_000, "last_event_at_ms": NOW - 5_000}),
            (NOW - 5_000, NOW + 25_000),
        );
        remote["execution_id"] = json!("exec_agent-n252-1");
        let remote_out = fields_in(&remote, NOBODY);
        assert_eq!(remote_out["watched"], true);
        assert_eq!(
            remote_out["status"],
            json!({"kind": "working", "since_ms": NOW - 10_000, "authority": remote_auth})
        );

        remote["vouch"]["expires_at_ms"] = json!(0);
        let expired_out = fields_in(&remote, WATCHING);
        assert_eq!(expired_out["watched"], false);
        assert_eq!(
            expired_out["status"],
            json!({"kind": "unreachable", "since_ms": NOW - 5_000})
        );
    }

    #[test]
    fn watched_idle_working_and_needs_owner_matrix() {
        type Case = (i64, fn(&mut Value), Value);
        let idle = idle_row(98 * MIN);
        assert_eq!(
            status_of(&idle),
            json!({"kind": "idle", "since_ms": NOW - 98 * MIN})
        );
        assert_eq!(fields_of(&idle)["watched"], true);

        let silent = fields_of(&row_with(16 * MIN, |r| {
            r["activity"]["turn_open"] = json!(true);
        }));
        assert_eq!(silent["status"]["kind"], "working");
        assert!(silent.get("liveness_state").is_none() && silent.get("silence_ms").is_none());

        let cases: [Case; 7] = [
            (
                3 * MIN,
                |r| r["activity"]["turn_open"] = json!(true),
                json!({"kind": "working", "since_ms": NOW - 3 * MIN}),
            ),
            (
                3 * MIN,
                |r| {
                    r["activity"]["current_tool"] = json!("Bash");
                    r["activity"]["current_tool_at_ms"] = json!(NOW - MIN);
                },
                json!({"kind": "working", "since_ms": NOW - MIN}),
            ),
            (
                40 * MIN,
                |r| {
                    r["activity"]["jobs"] = json!([
                        {"id": "b2", "kind": "bash", "started_at_ms": NOW - 30 * MIN},
                        {"id": "b1", "kind": "bash", "started_at_ms": NOW - 35 * MIN}
                    ]);
                },
                json!({"kind": "working", "since_ms": NOW - 35 * MIN}),
            ),
            (
                5 * MIN,
                |r| {
                    r["activity"]["turn_open"] = json!(true);
                    r["judgement"]["state"] = json!("BLOCKED");
                    r["judgement"]["reason"] = json!(PERMISSION_REASON);
                    r["judgement"]["evidence"]["permission_pending"] = json!(true);
                },
                json!({"kind": "needs_owner", "since_ms": NOW - 4 * MIN, "ask": {"what": "permission"}}),
            ),
            (
                5 * MIN,
                |r| r["judgement"]["human_question"] = json!("Deploy ffc9fe7 now?"),
                json!({"kind": "needs_owner", "since_ms": NOW - 4 * MIN,
                       "ask": {"what": "question", "text": "Deploy ffc9fe7 now?"}}),
            ),
            (
                5 * MIN,
                |r| {
                    r["activity"]["turn_open"] = json!(true);
                    r["activity"]["current_tool"] = json!("AskUserQuestion");
                    r["activity"]["current_tool_at_ms"] = json!(NOW - 2 * MIN);
                },
                json!({"kind": "needs_owner", "since_ms": NOW - 2 * MIN,
                       "ask": {"what": "question", "text": null}}),
            ),
            (
                5 * MIN,
                |r| r["end_stalled_at_ms"] = json!(NOW - 3 * MIN),
                json!({"kind": "needs_owner", "since_ms": NOW - 3 * MIN, "ask": {"what": "end_stalled"}}),
            ),
        ];
        for (ago, mutate, expected) in cases {
            assert_eq!(status_with(ago, mutate), expected);
        }
        assert_eq!(
            status_with(5 * MIN, |r| {
                r["judgement"]["human_question"] = json!("Deploy ffc9fe7 now?");
                r["judgement"]["based_on_seq"] = json!(30);
            })["kind"],
            "idle"
        );
    }

    #[test]
    fn jev_blocked_and_screen_override_matrix() {
        assert_eq!(
            status_with(5 * MIN, |r| {
                r["judgement"]["state"] = json!("BLOCKED");
                r["judgement"]["attention_reason"] = json!("blocked");
            }),
            json!({"kind": "needs_owner", "since_ms": NOW - 4 * MIN,
                   "ask": {"what": "blocked", "reason": "Blocked — needs attention"}})
        );
        assert_eq!(
            status_with(5 * MIN, |r| {
                r["judgement"]["ambiguity"] = json!("engine_error");
                r["judgement"]["attention"] = json!(true);
                r["judgement"]["attention_reason"] = json!("needs_human");
            }),
            json!({"kind": "needs_owner", "since_ms": NOW - 4 * MIN,
                   "ask": {"what": "blocked", "reason": "API or engine error — needs attention"}})
        );
        assert_eq!(
            status_with(5 * MIN, |r| {
                r["judgement"]["state"] = json!("BLOCKED");
                r["judgement"]["based_on_seq"] = json!(30);
            })["kind"],
            "idle"
        );
        // Newer ready screen clears stale BLOCKED permission judgement.
        assert_eq!(
            status_with(5 * MIN, |r| {
                r["judgement"]["state"] = json!("BLOCKED");
                r["judgement"]["reason"] = json!(PERMISSION_REASON);
                r["judgement"]["based_on_seq"] = json!(41);
                r["activity"]["screen_state"] = json!("ready");
                r["activity"]["screen_seq"] = json!(42);
            })["kind"],
            "idle"
        );
    }

    #[test]
    fn permission_screen_seq_override_matrix() {
        let permission = |judged_seq: i64, screen: Option<(&str, i64)>| {
            status_with(5 * MIN, |r| {
                r["activity"]["turn_open"] = json!(true);
                r["judgement"]["reason"] = json!(PERMISSION_REASON);
                r["judgement"]["evidence"]["permission_pending"] = json!(true);
                r["judgement"]["based_on_seq"] = json!(judged_seq);
                if let Some((state, seq)) = screen {
                    r["activity"]["screen_state"] = json!(state);
                    r["activity"]["screen_seq"] = json!(seq);
                    r["activity"]["screen_at_ms"] = json!(NOW - MIN);
                }
            })["kind"]
                .as_str()
                .expect("kind")
                .to_string()
        };
        for (seq, screen, want) in [
            (41, None, "needs_owner"),
            (41, Some(("ready", 45)), "working"),
            (41, Some(("busy", 45)), "working"),
            (41, Some(("ready", 39)), "needs_owner"),
            (46, Some(("ready", 45)), "needs_owner"),
        ] {
            assert_eq!(permission(seq, screen), want);
        }
        let mut seen = row_with(5 * MIN, |r| {
            r["activity"]["turn_open"] = json!(true);
            r["activity"]["screen_state"] = json!("permission");
            r["activity"]["screen_seq"] = json!(44);
            r["activity"]["screen_at_ms"] = json!(NOW - 2 * MIN);
        });
        assert_eq!(
            status_of(&seen),
            json!({
                "kind": "needs_owner",
                "since_ms": NOW - 2 * MIN,
                "ask": {"what": "permission"}
            })
        );
        seen["activity"]["screen_seq"] = json!(30);
        assert_eq!(status_of(&seen)["kind"], "working");
    }

    #[test]
    fn unreachable_ended_stalled_end_and_ghost_filtering_matrix() {
        let mut unwatched = idle_row(26 * 60 * MIN);
        let fields = fields_in(&unwatched, NOBODY);
        assert_eq!(fields["watched"], false);
        assert_eq!(
            fields["status"],
            json!({"kind": "unreachable", "since_ms": NOW - 26 * 60 * MIN})
        );
        unwatched["judgement"]["human_question"] = json!("Deploy?");
        assert_eq!(
            fields_in(&unwatched, NOBODY)["status"]["kind"],
            "unreachable"
        );

        let mut bare = row_with(5 * MIN, |r| {
            r["activity"]["last_event_at_ms"] = json!(null);
            r["activity"]["turn_at_ms"] = json!(null);
            r["state_since_ms"] = json!(NOW - MIN);
        });
        assert_eq!(
            fields_in(&bare, NOBODY)["status"],
            json!({"kind": "unreachable", "since_ms": NOW - 10 * MIN})
        );
        bare["activity"]["last_event_at_ms"] = json!(NOW - 2 * MIN);
        assert_eq!(
            fields_in(&bare, NOBODY)["status"]["since_ms"],
            NOW - 2 * MIN
        );

        let stalled = fields_in(
            &row_with(5 * MIN, |r| r["end_stalled_at_ms"] = json!(NOW - 3 * MIN)),
            NOBODY,
        );
        assert_eq!(
            (&stalled["watched"], &stalled["status"]),
            (
                &json!(false),
                &json!({
                    "kind": "needs_owner",
                    "since_ms": NOW - 3 * MIN,
                    "ask": {"what": "end_stalled"}
                }),
            )
        );

        for (ended, want) in [
            (
                json!({"cause": "exited", "exit_code": 0, "signal": null, "evidence": null}),
                json!({"how": "exited", "code": 0}),
            ),
            (
                json!({"cause": "exited", "exit_code": null, "signal": 9, "evidence": null}),
                json!({"how": "killed", "signal": 9}),
            ),
            (
                json!({"cause": "stopped", "exit_code": null, "signal": null, "evidence": null}),
                json!({"how": "stopped"}),
            ),
            (
                json!({"cause": "lost", "exit_code": null, "signal": null,
                       "evidence": "its terminal spawn-exec_1 is gone; its runner wrote no exit status"}),
                json!({"how": "lost"}),
            ),
        ] {
            assert_eq!(
                status_of(&ended_row(5 * MIN, NOW - MIN, ended)),
                json!({"kind": "ended", "at_ms": NOW - MIN, "end": want})
            );
        }
        assert_eq!(
            status_with(5 * MIN, |r| {
                r["execution_id"] = json!(null);
                r["live"] = json!(false);
            }),
            json!({"kind": "ended", "at_ms": null, "end": {"how": "never_started"}})
        );
    }

    #[test]
    fn dead_rows_minimal_and_ghost_filtering_matrix() {
        let mut dead = vec![(idle_row(60 * MIN), NOBODY)];
        for cause in ["exited", "stopped", "lost"] {
            let row = ended_row(
                60 * MIN,
                NOW - 30 * MIN,
                json!({"cause": cause, "exit_code": null, "signal": null, "evidence": null}),
            );
            dead.push((row.clone(), WATCHING));
            dead.push((row, NOBODY));
        }
        for (row, watch) in dead {
            let kind = fields_in(&row, watch)["status"]["kind"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(kind == "ended" || kind == "unreachable", "{kind}");
        }

        let mut minimal = json!([
            {"session_id": "session_s1", "execution_id": "exec_1", "live": true, "watched": true},
            {"session_id": "session_s2"}
        ]);
        with_status(&mut minimal);
        assert_eq!(
            minimal[0]["status"],
            json!({"kind": "idle", "since_ms": null})
        );
        assert_eq!(
            minimal[1]["status"],
            json!({"kind": "ended", "at_ms": null, "end": {"how": "never_started"}})
        );

        let never = json!({"kind": "ended", "at_ms": null, "end": {"how": "never_started"}});
        let ghost = json!({
            "session_id": "session_term_n252_agent-e645f_2e5c874c4dfd8834",
            "agent_id": "agent_term_n252_agent-e645f_2e5c874c4dfd8834",
            "live": false, "execution_id": null, "status": never,
        });
        let prefix_only = json!({
            "session_id": "session_term_t1_0123456789abcdef",
            "agent_id": "agent_real", "status": never,
        });
        let real_ended = json!({
            "session_id": "session_term_n252_agent_0123456789abcdef",
            "agent_id": "agent_term_n252_agent_0123456789abcdef",
            "status": {"kind": "ended", "at_ms": NOW - MIN, "end": {"how": "exited", "code": 0}},
        });
        let live_prefixed = json!({
            "session_id": "session_term_x", "agent_id": "agent_term_x",
            "status": {"kind": "idle", "since_ms": NOW},
        });
        assert!(is_synthetic_ghost(&ghost) && is_synthetic_ghost(&prefix_only));
        assert!(
            !is_synthetic_ghost(&real_ended)
                && !is_synthetic_ghost(&live_prefixed)
                && !is_synthetic_ghost(&idle_row(5 * MIN))
        );
        let mut agents = json!([idle_row(5 * MIN), ghost, real_ended, prefix_only]);
        filter_synthetic_ghosts(&mut agents);
        let ids: Vec<&str> = agents
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "session_supervisor",
                "session_term_n252_agent_0123456789abcdef"
            ]
        );
    }

    #[test]
    fn attach_runtime_populates_agent_status_and_current_activity_for_managed_terminals() {
        let mut board = json!([
            row_with(2 * MIN, |r| {
                r["session_id"] = json!("session_supervisor");
                r["agent_id"] = json!("agent_supervisor");
                r["terminal"] = json!("orb/t31");
                r["task_title"] = json!("Coordinate Swarm release");
                r["activity"]["turn_open"] = json!(true);
                r["activity"]["current_tool"] = json!("Bash");
                r["activity"]["current_tool_summary"] = json!("cargo test -p spawn-cli");
            }),
            row_with(3 * MIN, |r| {
                r["session_id"] = json!("session_resident_ops");
                r["agent_id"] = json!("agent_resident_ops");
                r["terminal"] = json!("t3v");
                r["activity"]["turn_open"] = json!(false);
                r["activity"]["last_event_name"] = json!("turn.completed");
            }),
            row_with(MIN, |r| {
                r["session_id"] = json!("session_guardian_n252");
                r["agent_id"] = json!("agent_guardian_n252");
                r["terminal"] = json!("n252/guardian-n252");
                r["activity"]["turn_open"] = json!(true);
                r["judgement"]["reason"] = json!(PERMISSION_REASON);
                r["judgement"]["evidence"]["permission_pending"] = json!(true);
            }),
        ]);
        with_status(&mut board);

        let mut terminals = json!([
            {
                "address": "orb/t31", "machine": "orb",
                "origin": {"kind": "spawn_managed", "owner_session": "session_supervisor", "terminal_name": "t31"},
                "labels": {}, "agent_status": "unknown"
            },
            {
                "address": "orb/t3v", "machine": "orb",
                "origin": {"kind": "spawn_managed", "owner_session": "session_resident_ops", "terminal_name": "spawn-exec_ops"},
                "labels": {}, "agent_status": "unknown", "current_activity": ""
            },
            {
                "address": "n252/guardian-n252", "machine": "n252",
                "origin": {"kind": "spawn_managed", "owner_session": "session_guardian_n252", "terminal_name": "guardian-n252"},
                "labels": {"spawn_role": "node_guardian"}, "agent_status": "unknown"
            },
            {
                "address": "orb/keep-existing", "machine": "orb",
                "origin": {"kind": "spawn_managed", "owner_session": "session_supervisor", "terminal_name": "keep"},
                "labels": {}, "agent_status": "idle", "current_activity": "Custom node activity"
            },
            {
                "address": "n252/agent-blocked", "machine": "n252",
                "origin": {"kind": "spawn_managed", "owner_session": "session_guardian_n252", "terminal_name": "agent-blocked"},
                "labels": {}, "agent_status": "working", "current_activity": "Objective 1"
            },
        ]);
        attach_runtime(&mut terminals, &board);

        assert_eq!(terminals[0]["agent_status"], "working");
        assert_eq!(
            terminals[0]["current_activity"],
            "Bash · cargo test -p spawn-cli"
        );
        assert_eq!(terminals[1]["agent_status"], "idle");
        assert_eq!(terminals[1]["current_activity"], "turn.completed");
        assert_eq!(terminals[2]["agent_status"], "blocked");
        assert_eq!(terminals[2]["current_activity"], "Waiting for permission");
        // Non-unknown agent_status & non-empty current_activity are preserved.
        assert_eq!(terminals[3]["agent_status"], "idle");
        assert_eq!(terminals[3]["current_activity"], "Custom node activity");
        // Structured `needs_owner` always overrides stale `working` status & activity.
        assert_eq!(terminals[4]["agent_status"], "blocked");
        assert_eq!(terminals[4]["current_activity"], "Waiting for permission");
    }

    #[test]
    fn attach_runtime_syncs_agent_phase_on_override_and_preserves_on_explicit_non_blocked() {
        let mut board = json!([
            row_with(MIN, |r| {
                r["session_id"] = json!("session_err");
                r["terminal"] = json!("desktop/t6");
                r["judgement"]["ambiguity"] = json!("engine_error");
                r["judgement"]["attention"] = json!(true);
                r["judgement"]["attention_reason"] = json!("needs_human");
            }),
            row_with(MIN, |r| {
                r["session_id"] = json!("session_perm");
                r["terminal"] = json!("desktop/t7");
                r["activity"]["turn_open"] = json!(true);
                r["judgement"]["reason"] = json!(PERMISSION_REASON);
                r["judgement"]["evidence"]["permission_pending"] = json!(true);
            }),
            row_with(MIN, |r| {
                r["session_id"] = json!("session_ask");
                r["terminal"] = json!("desktop/t8");
                r["judgement"]["human_question"] = json!("Proceed?");
            }),
            row_with(MIN, |r| {
                r["session_id"] = json!("session_work");
                r["terminal"] = json!("desktop/t9");
                r["activity"]["turn_open"] = json!(true);
            }),
        ]);
        with_status(&mut board);

        let mut terminals = json!([
            {
                "address": "desktop/t6", "machine": "desktop",
                "origin": {"kind": "spawn_managed", "owner_session": "session_err", "terminal_name": "t6"},
                "labels": {}, "agent_status": "idle", "agent_phase": "idle"
            },
            {
                "address": "desktop/t7", "machine": "desktop",
                "origin": {"kind": "spawn_managed", "owner_session": "session_perm", "terminal_name": "t7"},
                "labels": {}, "agent_status": "idle", "agent_phase": "idle"
            },
            {
                "address": "desktop/t8", "machine": "desktop",
                "origin": {"kind": "spawn_managed", "owner_session": "session_ask", "terminal_name": "t8"},
                "labels": {}, "agent_status": "idle", "agent_phase": "idle"
            },
            {
                "address": "desktop/t9", "machine": "desktop",
                "origin": {"kind": "spawn_managed", "owner_session": "session_work", "terminal_name": "t9"},
                "labels": {}, "agent_status": "idle", "agent_phase": "rate_limited"
            },
            {
                "address": "desktop/t10", "machine": "desktop",
                "origin": {"kind": "spawn_managed", "owner_session": "session_work", "terminal_name": "t10"},
                "labels": {}, "agent_status": "", "agent_phase": "idle"
            },
        ]);
        attach_runtime(&mut terminals, &board);

        assert_eq!(terminals[0]["agent_status"], "blocked");
        assert_eq!(terminals[0]["agent_phase"], "error");
        assert_eq!(terminals[1]["agent_status"], "blocked");
        assert_eq!(terminals[1]["agent_phase"], "waiting_approval");
        assert_eq!(terminals[2]["agent_status"], "blocked");
        assert_eq!(terminals[2]["agent_phase"], "waiting_input");
        // Non-blocked with explicit agent_status preserves fine-grained agent_phase.
        assert_eq!(terminals[3]["agent_status"], "idle");
        assert_eq!(terminals[3]["agent_phase"], "rate_limited");
        // Empty agent_status is overridden along with agent_phase.
        assert_eq!(terminals[4]["agent_status"], "working");
        assert_eq!(terminals[4]["agent_phase"], "working");
    }

    #[test]
    fn audit95_sanitize_activity_line_strips_ansi_before_redact() {
        assert_eq!(
            sanitize_activity_line("run sk-ant-\u{1b}[31m0123456789abcdef"),
            Some("run [redacted]".to_string())
        );
    }

    #[test]
    fn audit95_guardian_last_error_redacts_remote_secrets() {
        let mut nodes = json!([{
            "name": "n252", "state": "active", "lost": false, "last_beat_ms": 1000,
            "guardian": {
                "enabled": true, "state": "degraded",
                "last_error": "boom sk-ant-0123456789abcdef\u{1b}[31m"
            }
        }]);
        let mut agents = json!([]);
        super::super::home::project_node_guardians(&mut nodes, &mut agents, &[]);
        let err = nodes[0]["guardian"]["last_error"]
            .as_str()
            .expect("last_error");
        assert!(!err.contains("sk-ant-") && !err.contains('\u{1b}'), "{err}");
    }
}
