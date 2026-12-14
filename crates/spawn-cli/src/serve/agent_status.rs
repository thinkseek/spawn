//! Closed agent status derived from fleet board records and execution authority vouching.

use serde::Serialize;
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
    Question { text: Option<String> },
    EndStalled {},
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
            Judged {
                permission: judgement["reason"].as_str() == Some(PERMISSION_REASON)
                    || evidence["permission_pending"].as_bool() == Some(true)
                    || evidence["screen"].as_str() == Some(PERMISSION_SCREEN),
                question: judgement["human_question"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                    .map(str::to_string),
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
    let vouch = serde_json::from_value::<ExecutionVouch>(row["vouch"].clone()).ok();
    let current_token = serde_json::from_value::<FencingToken>(row["authority"].clone()).ok();
    match (&vouch, &current_token, row["as_of_ms"].as_i64()) {
        (Some(evidence), Some(current), Some(now))
            if matches!(
                current.verdict(&evidence.authority),
                FencingVerdict::Accepted {}
            ) =>
        {
            let driver_ok = row["authority"].get("driver").is_none_or(|driver| {
                serde_json::from_value::<ExecutionDriver>(json!({"driver": driver}))
                    .is_ok_and(|claimed| claimed == evidence.driver)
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
            serde_json::from_value::<ExecutionAuthority>(row["authority"].clone()).ok(),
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

pub(super) fn attach_runtime(terminals: &mut Value, board: &Value) {
    for terminal in terminals.as_array_mut().into_iter().flatten() {
        if terminal["origin"]["kind"] != "spawn_managed" {
            continue;
        }
        let target = match (
            terminal["machine"].as_str(),
            terminal["labels"]["spawn_job_id"].as_str(),
        ) {
            (Some(node), Some(job)) => format!("{node}/{job}"),
            (Some(_), None) => terminal["address"].as_str().unwrap_or_default().to_owned(),
            (None, _) => terminal["origin"]["terminal_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };
        if !target.is_empty()
            && let Some(row) = board
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["live"] == true && r["terminal"] == target)
        {
            for key in ["execution_id", "live", "watched", "status", "authority"] {
                terminal[key] = row[key].clone();
            }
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
    fn a_watched_agent_at_its_prompt_is_idle_whatever_the_judge_thinks_of_it() {
        let row = idle_row(98 * MIN);
        assert_eq!(
            status_of(&row),
            json!({"kind": "idle", "since_ms": NOW - 98 * MIN})
        );
        assert_eq!(fields_of(&row)["watched"], true);
    }

    #[test]
    fn a_running_turn_an_open_tool_or_a_job_of_its_own_is_working() {
        assert_eq!(
            status_with(3 * MIN, |r| r["activity"]["turn_open"] = json!(true)),
            json!({"kind": "working", "since_ms": NOW - 3 * MIN})
        );
        assert_eq!(
            status_with(3 * MIN, |r| {
                r["activity"]["current_tool"] = json!("Bash");
                r["activity"]["current_tool_at_ms"] = json!(NOW - MIN);
            }),
            json!({"kind": "working", "since_ms": NOW - MIN})
        );
        assert_eq!(
            status_with(40 * MIN, |r| {
                r["activity"]["jobs"] = json!([
                    {"id": "b2", "kind": "bash", "started_at_ms": NOW - 30 * MIN},
                    {"id": "b1", "kind": "bash", "started_at_ms": NOW - 35 * MIN}
                ]);
            }),
            json!({"kind": "working", "since_ms": NOW - 35 * MIN})
        );
    }

    #[test]
    fn a_silent_running_turn_is_still_working() {
        let fields = fields_of(&row_with(16 * MIN, |r| {
            r["activity"]["turn_open"] = json!(true);
        }));
        assert_eq!(fields["status"]["kind"], "working");
        assert!(fields.get("liveness_state").is_none());
        assert!(fields.get("silence_ms").is_none());
    }

    #[test]
    fn only_a_fact_of_this_turn_makes_an_agent_need_its_owner() {
        type Case = (fn(&mut Value), Value);
        let cases: [Case; 4] = [
            (
                |r| {
                    r["activity"]["turn_open"] = json!(true);
                    r["judgement"]["state"] = json!("BLOCKED");
                    r["judgement"]["reason"] = json!(PERMISSION_REASON);
                    r["judgement"]["evidence"]["permission_pending"] = json!(true);
                },
                json!({"kind": "needs_owner", "since_ms": NOW - 4 * MIN, "ask": {"what": "permission"}}),
            ),
            (
                |r| r["judgement"]["human_question"] = json!("Deploy ffc9fe7 now?"),
                json!({"kind": "needs_owner", "since_ms": NOW - 4 * MIN,
                       "ask": {"what": "question", "text": "Deploy ffc9fe7 now?"}}),
            ),
            (
                |r| {
                    r["activity"]["turn_open"] = json!(true);
                    r["activity"]["current_tool"] = json!("AskUserQuestion");
                    r["activity"]["current_tool_at_ms"] = json!(NOW - 2 * MIN);
                },
                json!({"kind": "needs_owner", "since_ms": NOW - 2 * MIN,
                       "ask": {"what": "question", "text": null}}),
            ),
            (
                |r| r["end_stalled_at_ms"] = json!(NOW - 3 * MIN),
                json!({"kind": "needs_owner", "since_ms": NOW - 3 * MIN, "ask": {"what": "end_stalled"}}),
            ),
        ];
        for (mutate, expected) in cases {
            assert_eq!(status_with(5 * MIN, mutate), expected);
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
    fn a_running_record_no_bridge_watches_is_unreachable_never_waiting() {
        let mut row = idle_row(26 * 60 * MIN);
        let fields = fields_in(&row, NOBODY);
        assert_eq!(fields["watched"], false);
        assert_eq!(
            fields["status"],
            json!({"kind": "unreachable", "since_ms": NOW - 26 * 60 * MIN})
        );
        row["judgement"]["human_question"] = json!("Deploy?");
        assert_eq!(fields_in(&row, NOBODY)["status"]["kind"], "unreachable");
    }

    #[test]
    fn an_ended_execution_says_how_and_when() {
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
    fn a_dead_engine_never_reads_as_waiting_in_any_state() {
        let mut cases = vec![(idle_row(60 * MIN), NOBODY)];
        for cause in ["exited", "stopped", "lost"] {
            let row = ended_row(
                60 * MIN,
                NOW - 30 * MIN,
                json!({"cause": cause, "exit_code": null, "signal": null, "evidence": null}),
            );
            cases.push((row.clone(), WATCHING));
            cases.push((row, NOBODY));
        }
        for (row, watch) in cases {
            let kind = fields_in(&row, watch)["status"]["kind"]
                .as_str()
                .expect("a kind")
                .to_string();
            assert!(
                kind == "ended" || kind == "unreachable",
                "a dead engine reads {kind}: {row}"
            );
        }
    }

    #[test]
    fn a_session_without_the_board_facts_still_gets_a_closed_status() {
        let mut agents = json!([
            {"session_id": "session_s1", "execution_id": "exec_1", "live": true, "watched": true},
            {"session_id": "session_s2"}
        ]);
        with_status(&mut agents);
        assert_eq!(
            agents[0]["status"],
            json!({"kind": "idle", "since_ms": null})
        );
        assert_eq!(
            agents[1]["status"],
            json!({"kind": "ended", "at_ms": null, "end": {"how": "never_started"}})
        );
    }

    #[test]
    fn an_unreachable_agent_is_so_since_its_last_record_never_a_judgement() {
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
    }

    #[test]
    fn a_stalled_end_needs_its_owner_and_is_never_watched() {
        let fields = fields_in(
            &row_with(5 * MIN, |r| r["end_stalled_at_ms"] = json!(NOW - 3 * MIN)),
            NOBODY,
        );
        assert_eq!(
            fields["status"],
            json!({"kind": "needs_owner", "since_ms": NOW - 3 * MIN, "ask": {"what": "end_stalled"}})
        );
        assert_eq!(
            fields["watched"], false,
            "input and the live tally read this"
        );
    }

    #[test]
    fn the_latest_of_screen_and_judgement_decides_a_permission_dialog() {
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
                .expect("a kind")
                .to_string()
        };
        for (seq, screen, want, why) in [
            (41, None, "needs_owner", "no screen reading"),
            (41, Some(("ready", 45)), "working", "answered since"),
            (41, Some(("busy", 45)), "working", "busy since"),
            (41, Some(("ready", 39)), "needs_owner", "an older reading"),
            (46, Some(("ready", 45)), "needs_owner", "a newer judgement"),
        ] {
            assert_eq!(permission(seq, screen), want, "{why}");
        }

        let mut seen = row_with(5 * MIN, |r| {
            r["activity"]["turn_open"] = json!(true);
            r["activity"]["screen_state"] = json!("permission");
            r["activity"]["screen_seq"] = json!(44);
            r["activity"]["screen_at_ms"] = json!(NOW - 2 * MIN);
        });
        assert_eq!(
            status_of(&seen),
            json!({"kind": "needs_owner", "since_ms": NOW - 2 * MIN, "ask": {"what": "permission"}})
        );
        seen["activity"]["screen_seq"] = json!(30);
        assert_eq!(status_of(&seen)["kind"], "working");
    }

    #[test]
    fn synthetic_never_started_term_projection_ghosts_are_filtered() {
        let never = json!({"kind": "ended", "at_ms": null, "end": {"how": "never_started"}});
        let ghost = json!({
            "session_id": "session_term_n252_agent-e645f_2e5c874c4dfd8834",
            "agent_id": "agent_term_n252_agent-e645f_2e5c874c4dfd8834",
            "live": false, "execution_id": null, "status": never,
        });
        let session_prefix_only = json!({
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
        assert!(is_synthetic_ghost(&ghost) && is_synthetic_ghost(&session_prefix_only));
        assert!(
            !is_synthetic_ghost(&real_ended)
                && !is_synthetic_ghost(&live_prefixed)
                && !is_synthetic_ghost(&idle_row(5 * MIN))
        );

        let mut agents = json!([idle_row(5 * MIN), ghost, real_ended, session_prefix_only]);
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
}
