//! An agent's status on `/api/fleet`: the one closed state a person reads
//! first about an agent, derived from the agent's records and from whether
//! the holder of its execution still vouches for it.
//!
//! ```text
//! "status": {"kind": "working",     "since_ms": 1793957000000 | null}
//!         | {"kind": "idle",        "since_ms": ...}
//!         | {"kind": "needs_owner", "since_ms": ..., "ask": {"what": "permission"}
//!                                                    | {"what": "question", "text": "..." | null}
//!                                                    | {"what": "end_stalled"}}
//!         | {"kind": "ended",       "at_ms": ... | null,
//!                                   "end": {"how": "exited", "code": 0 | null}
//!                                        | {"how": "killed", "signal": 9}
//!                                        | {"how": "stopped"}
//!                                        | {"how": "lost"}
//!                                        | {"how": "never_started"}}
//!         | {"kind": "unreachable", "since_ms": ...}
//! ```
//!
//! - `ended`: the session's latest execution ended (the Bridge's
//!   `execution.ended`: how, and when), or it never had one. What the
//!   Bridge saw of a lost one stays on the row (`ended.evidence`), never in
//!   the status a page words.
//! - `needs_owner` `end_stalled`: its execution's end keeps failing
//!   (`execution.end_stalled`): its engine is gone or being killed, and its
//!   work stays mounted until a person settles it. No engine runs for it, so
//!   it is never `watched`.
//! - `unreachable`: the execution is open but its holder no longer
//!   vouches for it. The board reads the grant, evidence and database
//!   clock together. `since_ms` is the last record heard from it.
//! - `needs_owner`, otherwise: it waits on its owner, by a fact of its
//!   records: a permission dialog (the latest of the live execution's
//!   screen reading and the Observer's judgement of this turn shows one), a
//!   question (a `HUMAN:` line the Observer read in the reply its turn
//!   ended on, or an open call of a question tool in the active turn,
//!   [`QUESTION_TOOLS`]). The judge's opinions (`attention`,
//!   `needs_human`) are no such fact, and neither is a `For the owner:`
//!   line: the supervisor names those and moves on (serve/attention.rs,
//!   which asks by the same facts). Only this state reads "waiting for you".
//! - `working`: a turn runs (the live execution's latest turn record is its
//!   start), a tool call of the active turn is open, or a background job it
//!   started runs.
//! - `idle`: its turn ended and nothing is pending; `since_ms` is the
//!   turn's end (the execution's start before any turn).

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::authority::{
    ExecutionAuthority, ExecutionDriver, ExecutionVouch, FencingToken, FencingVerdict,
    VouchFreshness,
};

/// Tools whose open call is a question to a person: the engine waits for
/// its answer (Claude Code's `AskUserQuestion`).
const QUESTION_TOOLS: [&str; 1] = ["AskUserQuestion"];

/// The Observer's reason for a permission dialog
/// (`spawn_core::observation::WaitReason::WaitingForUserPermission`).
const PERMISSION_REASON: &str = "WAITING_FOR_USER_PERMISSION";

/// The screen reader's state of a permission dialog
/// (`spawn_core::screen::ScreenState::Permission`, as `screen.observed`
/// records it).
const PERMISSION_SCREEN: &str = "permission";

/// A dialog shown on the agent's screen, since when the reading that saw
/// it was taken (null when that reading has no time).
#[derive(Debug, Clone, Copy)]
struct Shown {
    since_ms: Option<i64>,
}

/// What an agent is doing ([module docs](self)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum AgentStatus {
    /// A turn runs, a tool call is open, or a job it started runs.
    Working {
        /// The turn's start, or the oldest open job's.
        since_ms: Option<i64>,
        /// The grant and driver responsible for this work, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        authority: Option<ExecutionAuthority>,
    },
    /// Its turn ended and nothing is pending.
    Idle {
        /// The turn's end, or the execution's start before any turn.
        since_ms: Option<i64>,
    },
    /// It waits on its owner, by a fact of its records.
    NeedsOwner {
        /// When the fact was recorded.
        since_ms: Option<i64>,
        /// What it waits on.
        ask: Ask,
    },
    /// No engine runs for it.
    Ended {
        /// When the latest execution ended; null for one that never started.
        at_ms: Option<i64>,
        /// How.
        end: End,
    },
    /// Recorded running, but its holder no longer vouches for it.
    Unreachable {
        /// The last record heard from it.
        since_ms: Option<i64>,
    },
}

/// What an agent that needs its owner waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub(crate) enum Ask {
    /// A permission dialog is open.
    Permission {},
    /// It asked a question: its words when the Observer kept them (a
    /// `HUMAN:` line), null for a question tool's open call.
    Question {
        /// The question.
        text: Option<String>,
    },
    /// Its execution's end kept failing: its work stays mounted until a
    /// person settles it.
    EndStalled {},
}

/// How an agent's latest execution ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "how", rename_all = "snake_case")]
pub(crate) enum End {
    /// The engine exited by itself, with this status when one was read.
    Exited {
        /// Its exit status.
        code: Option<i64>,
    },
    /// A signal killed the engine.
    Killed {
        /// The signal.
        signal: i64,
    },
    /// A stop command ended it.
    Stopped {},
    /// The Bridge found no runner of its own running it, and no exit status.
    Lost {},
    /// The session has no execution.
    NeverStarted {},
}

/// The facts of one fleet board row the status is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Facts {
    execution: Execution,
    authority: Option<ExecutionAuthority>,
    freshness: VouchFreshness,
    /// The running execution's `execution.end_stalled`.
    end_stalled_at: Option<i64>,
    turn: Turn,
    /// The active turn's open tool call, by name, and when it started.
    tool: Option<(String, Option<i64>)>,
    /// The background jobs it started that still run.
    jobs: Jobs,
    /// The latest judgement's facts.
    judged: Option<Judged>,
    /// The live execution's latest screen reading.
    screen: Option<Screen>,
    /// The last record heard from the session (never a judgement).
    last_event_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Execution {
    None,
    Running { started_at: Option<i64> },
    Ended { at: Option<i64>, end: End },
}

/// The background jobs the live execution started that still run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Jobs {
    None,
    /// At least one runs; the oldest's start, when its record has one.
    Open {
        oldest_at: Option<i64>,
    },
}

/// The live execution's latest turn record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// Its start (`message.received`).
    Open { at: Option<i64>, seq: Option<i64> },
    /// Its end (`turn.stopped`, `turn.failed`), or no turn yet (`seq` null).
    Ended { at: Option<i64>, seq: Option<i64> },
}

impl Turn {
    fn seq(self) -> Option<i64> {
        match self {
            Self::Open { seq, .. } | Self::Ended { seq, .. } => seq,
        }
    }

    /// Whether a fact at session position `seq` is of this turn: at or
    /// after its latest record (any fact, before a turn began).
    fn holds(self, seq: Option<i64>) -> bool {
        match (seq, self.seq()) {
            (Some(seq), Some(turn)) => seq >= turn,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

/// What the status reads of the latest judgement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Judged {
    /// It saw a permission dialog.
    permission: bool,
    /// The `HUMAN:` question it read in the reply.
    question: Option<String>,
    /// The latest fact it rests on.
    based_on_seq: Option<i64>,
    /// When it was recorded.
    at: Option<i64>,
}

/// The live execution's latest screen reading (`screen.observed`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Screen {
    /// It shows a permission dialog.
    permission: bool,
    seq: Option<i64>,
    at: Option<i64>,
}

impl Facts {
    /// Read one row of the fleet board.
    fn of(row: &Value) -> Self {
        let activity = &row["activity"];
        let ended = &row["ended"];
        let execution = if row["execution_id"].is_null() {
            Execution::None
        } else if row["live"].as_bool() == Some(true) {
            Execution::Running {
                started_at: row["started_at_ms"].as_i64(),
            }
        } else {
            let at = row["ended_at_ms"].as_i64();
            let end = match ended["cause"].as_str() {
                Some("stopped") => End::Stopped {},
                Some("lost") => End::Lost {},
                _ => match ended["signal"].as_i64() {
                    Some(signal) => End::Killed { signal },
                    None => End::Exited {
                        code: ended["exit_code"].as_i64(),
                    },
                },
            };
            Execution::Ended { at, end }
        };
        let turn_at = activity["turn_at_ms"].as_i64();
        let turn_seq = activity["turn_seq"].as_i64();
        let turn = if activity["turn_open"].as_bool() == Some(true) {
            Turn::Open {
                at: turn_at,
                seq: turn_seq,
            }
        } else {
            Turn::Ended {
                at: turn_at,
                seq: turn_seq,
            }
        };
        let tool = activity["current_tool"]
            .as_str()
            .map(|name| (name.to_string(), activity["current_tool_at_ms"].as_i64()));
        let jobs = match activity["jobs"].as_array() {
            Some(jobs) if !jobs.is_empty() => Jobs::Open {
                oldest_at: jobs
                    .iter()
                    .filter_map(|job| job["started_at_ms"].as_i64())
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
                    .filter(|text| !text.trim().is_empty())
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

    /// Whether a permission dialog shows now, by the latest of this turn's
    /// screen reading and judgement, and since when that one saw it: a newer
    /// reading of a prompt or a running turn clears a judgement's dialog,
    /// and a newer judgement decides over an older reading.
    fn permission(&self) -> Option<Shown> {
        let judged = self
            .judged
            .as_ref()
            .filter(|judged| self.turn.holds(judged.based_on_seq));
        let screen = self
            .screen
            .as_ref()
            .filter(|screen| self.turn.holds(screen.seq));
        match (screen, judged) {
            (Some(screen), Some(judged)) if screen.seq > judged.based_on_seq => {
                screen.permission.then_some(Shown {
                    since_ms: screen.at,
                })
            }
            (_, Some(judged)) => judged.permission.then_some(Shown {
                since_ms: judged.at,
            }),
            (Some(screen), None) => screen.permission.then_some(Shown {
                since_ms: screen.at,
            }),
            (None, None) => None,
        }
    }

    /// The status these facts make ([module docs](self)).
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
            .filter(|(name, _)| QUESTION_TOOLS.contains(&name.as_str()))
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
        // A question counts only from a judgement of this turn, once it
        // ended: one of an earlier turn (or an earlier execution) was
        // answered or dropped since.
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

/// Evaluate a row's grant evidence against its current authority and read clock.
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
        // Older board snapshots only carried the evaluated verdict.
        _ if row.get("vouch").is_none() && row["watched"] == true => (
            VouchFreshness::Fresh {},
            serde_json::from_value::<ExecutionAuthority>(row["authority"].clone()).ok(),
        ),
        _ => (VouchFreshness::Expired {}, None),
    }
}

/// When the session was last heard from: its latest record that is no
/// judgement, else its turn's or its execution's start; never a
/// judgement's time.
fn last_event_at(row: &Value) -> Option<i64> {
    let activity = &row["activity"];
    activity["last_event_at_ms"]
        .as_i64()
        .or_else(|| activity["turn_at_ms"].as_i64())
        .or_else(|| row["started_at_ms"].as_i64())
}

/// Give each row of the fleet board (`agents`, each with its `watched`)
/// its `status`.
pub(crate) fn with_status(agents: &mut Value) {
    let Some(rows) = agents.as_array_mut() else {
        return;
    };
    for row in rows {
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

/// A remote address names the actual holder and terminal. A local
/// Herdr address is opaque, so use its managed execution label instead.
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
                .find(|row| row["live"] == true && row["terminal"] == target)
        {
            for key in ["execution_id", "live", "watched", "status", "authority"] {
                terminal[key] = row[key].clone();
            }
        }
    }
}

/// Defensive compatibility for external or older fixture rows. SQL already
/// excludes audit-only sessions. A real prefixed execution always survives.
pub(crate) fn is_synthetic_ghost(row: &Value) -> bool {
    let synthetic = row
        .get("agent_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id.starts_with("agent_term_"))
        || row
            .get("session_id")
            .and_then(Value::as_str)
            .is_some_and(|id| id.starts_with("session_term_"));
    if !synthetic {
        return false;
    }
    let status = row.get("status");
    status
        .and_then(|status| status.get("kind"))
        .and_then(Value::as_str)
        == Some("ended")
        && status
            .and_then(|status| status.get("end"))
            .and_then(|end| end.get("how"))
            .and_then(Value::as_str)
            == Some("never_started")
}

/// Remove synthetic never-started projection ghosts from a fleet board array
/// in place. Call after [`with_status`], which derives each row's `status`.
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

    /// A Bridge vouches for its engine: the factory loop of 2026-11-30.
    const WATCHING: bool = true;

    /// No Bridge vouches for it: the loop is down, cut off, restarting, or
    /// ending its engine.
    const NOBODY: bool = false;

    /// A live session whose turn ended at its prompt `ago` ms ago (seq 40),
    /// judged WAITING on that turn: the supervisor of 2026-11-30.
    fn idle_row(ago: i64) -> Value {
        json!({
            "session_id": "session_supervisor",
            "execution_id": "exec_5118",
            "live": true,
            "watched": true,
            "started_at_ms": NOW - 2 * ago,
            "ended_at_ms": null,
            "ended": null,
            "end_stalled_at_ms": null,
            "state": "WAITING",
            "judged_at_ms": NOW - ago + MIN,
            "judgement": {
                "judge": "jev",
                "state": "WAITING",
                "reason": "WAITING_FOR_USER_INPUT",
                "attention": true,
                "attention_reason": "needs_human",
                "needs_human": 0.66,
                "based_on_seq": 40,
                "evidence": {"permission_pending": false, "screen": null}
            },
            "activity": {
                "current_tool": null,
                "current_tool_at_ms": null,
                "jobs": [],
                "last_event_at_ms": NOW - ago,
                "turn_open": false,
                "turn_at_ms": NOW - ago,
                "turn_seq": 40
            }
        })
    }

    /// `row` with the fields [`with_status`] gives it, `watched` or not.
    fn fields_in(row: &Value, watched: bool) -> Value {
        let mut row = row.clone();
        row["watched"] = json!(watched);
        let mut agents = json!([row]);
        with_status(&mut agents);
        agents[0].clone()
    }

    /// `row` with its fields, a Bridge vouching for it.
    fn fields_of(row: &Value) -> Value {
        fields_in(row, WATCHING)
    }

    fn status_of(row: &Value) -> Value {
        fields_of(row)["status"].clone()
    }

    #[test]
    fn one_grant_drives_the_board_and_only_its_managed_terminal() {
        let token = json!({"node_id":"n252", "boot_id":"b", "lease_epoch":7});
        let full_authority =
            json!({"node_id":"n252", "boot_id":"b", "lease_epoch":7, "driver":"remote_sandbox"});
        let mut row = idle_row(MIN);
        row["terminal"] = json!("n252/job-1");
        row["activity"] = json!({"turn_open":true, "turn_at_ms":NOW});
        row["as_of_ms"] = json!(NOW);
        row["authority"] = full_authority.clone();
        row["vouch"] = json!({"driver":"remote_sandbox", "authority":token,
            "vouched_at_ms":NOW, "expires_at_ms":NOW + 1});
        let current = fields_in(&row, NOBODY);
        assert_eq!(current["watched"], true);
        assert_eq!(
            current["status"],
            json!({"kind":"working", "since_ms":NOW, "authority":full_authority})
        );

        let mut terminals = json!([
            {"machine":"n252","origin":{"kind":"spawn_managed"},"labels":{"spawn_job_id":"job-1"}},
            {"machine":"n199","origin":{"kind":"spawn_managed"},"labels":{"spawn_job_id":"job-1"}},
            {"machine":"n252","origin":{"kind":"external"},"address":"n252/job-1"}
        ]);
        attach_runtime(&mut terminals, &json!([current]));
        assert_eq!(terminals[0]["status"], current["status"]);
        assert_eq!(terminals[0]["authority"], full_authority);
        assert!(terminals[1]["status"].is_null());
        assert!(terminals[2]["status"].is_null());
        row["as_of_ms"] = json!(NOW + 1);
        assert_eq!(status_of(&row)["kind"], "unreachable");
        row["as_of_ms"] = json!(NOW);
        row["vouch"]["authority"]["lease_epoch"] = json!(6);
        assert_eq!(status_of(&row)["kind"], "unreachable");
        row["vouch"]["authority"]["lease_epoch"] = json!(7);
        row["vouch"]["authority"]["boot_id"] = json!("stale-boot");
        assert_eq!(status_of(&row)["kind"], "unreachable");
        row["vouch"]["authority"]["boot_id"] = json!("b");
        row["vouch"]["driver"] = json!("herdr_local");
        assert_eq!(status_of(&row)["kind"], "unreachable");
    }

    #[test]
    fn cross_driver_transition_projects_unified_working_authority_and_unreachable_expiry() {
        let local_auth = json!({
            "node_id": "orb", "boot_id": "100", "lease_epoch": 10, "driver": "herdr_local"
        });
        let mut local = idle_row(MIN);
        local["terminal"] = json!("spawn-exec_local_1");
        local["activity"] = json!({"turn_open": true, "turn_at_ms": NOW - 2 * MIN});
        local["as_of_ms"] = json!(NOW);
        local["authority"] = local_auth.clone();
        local["vouch"] = json!({
            "driver": "herdr_local",
            "authority": {"node_id": "orb", "boot_id": "100", "lease_epoch": 10},
            "vouched_at_ms": NOW - 5_000,
            "expires_at_ms": NOW + 115_000
        });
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

        // Local ends, then remote sandbox leases the same resident on n252.
        let mut ended = local.clone();
        ended["live"] = json!(false);
        ended["ended_at_ms"] = json!(NOW - MIN);
        ended["ended"] =
            json!({"cause": "stopped", "exit_code": null, "signal": null, "evidence": null});
        assert_eq!(status_of(&ended)["kind"], "ended");

        let remote_auth = json!({
            "node_id": "n252", "boot_id": "boot2", "lease_epoch": 2, "driver": "remote_sandbox"
        });
        let mut remote = idle_row(MIN);
        remote["execution_id"] = json!("exec_agent-n252-1");
        remote["terminal"] = json!("n252/agent-n252-1");
        remote["activity"] =
            json!({"turn_open": true, "turn_at_ms": NOW - 10_000, "last_event_at_ms": NOW - 5_000});
        remote["as_of_ms"] = json!(NOW);
        remote["authority"] = remote_auth.clone();
        remote["vouch"] = json!({
            "driver": "remote_sandbox",
            "authority": {"node_id": "n252", "boot_id": "boot2", "lease_epoch": 2},
            "vouched_at_ms": NOW - 5_000,
            "expires_at_ms": NOW + 25_000
        });
        let remote_out = fields_in(&remote, NOBODY);
        assert_eq!(remote_out["watched"], true);
        assert_eq!(
            remote_out["status"],
            json!({"kind": "working", "since_ms": NOW - 10_000, "authority": remote_auth})
        );

        // Lost / expired remote vouch turns unreachable immediately.
        let mut expired = remote.clone();
        expired["vouch"]["expires_at_ms"] = json!(0);
        let expired_out = fields_in(&expired, WATCHING);
        assert_eq!(expired_out["watched"], false);
        assert_eq!(
            expired_out["status"],
            json!({"kind": "unreachable", "since_ms": NOW - 5_000})
        );
    }

    #[test]
    fn a_watched_agent_at_its_prompt_is_idle_whatever_the_judge_thinks_of_it() {
        // The judge said WAITING with attention (needs_human 0.66): an
        // opinion. Its turn ended and nothing is pending: idle, never
        // "waiting for you".
        let row = idle_row(98 * MIN);
        assert_eq!(
            status_of(&row),
            json!({"kind": "idle", "since_ms": NOW - 98 * MIN})
        );
        let fields = fields_of(&row);
        assert_eq!(fields["watched"], true);
    }

    #[test]
    fn a_running_turn_an_open_tool_or_a_job_of_its_own_is_working() {
        let mut turn = idle_row(3 * MIN);
        turn["activity"]["turn_open"] = json!(true);
        assert_eq!(
            status_of(&turn),
            json!({"kind": "working", "since_ms": NOW - 3 * MIN})
        );

        let mut tool = idle_row(3 * MIN);
        tool["activity"]["current_tool"] = json!("Bash");
        tool["activity"]["current_tool_at_ms"] = json!(NOW - MIN);
        assert_eq!(
            status_of(&tool),
            json!({"kind": "working", "since_ms": NOW - MIN})
        );

        // At its prompt with a background job of its own running: working on
        // it, never stalled however long it stays silent.
        let mut job = idle_row(40 * MIN);
        job["activity"]["jobs"] = json!([
            {"id": "b2", "kind": "bash", "started_at_ms": NOW - 30 * MIN},
            {"id": "b1", "kind": "bash", "started_at_ms": NOW - 35 * MIN}
        ]);
        assert_eq!(
            status_of(&job),
            json!({"kind": "working", "since_ms": NOW - 35 * MIN})
        );
    }

    #[test]
    fn a_silent_running_turn_is_still_working() {
        // No grade of silence of its own (PR #352 round 3): a turn that
        // runs is working however long it has been quiet.
        let mut stalled = idle_row(16 * MIN);
        stalled["activity"]["turn_open"] = json!(true);
        let fields = fields_of(&stalled);
        assert_eq!(fields["status"]["kind"], "working");
        assert!(fields.get("liveness_state").is_none());
        assert!(fields.get("silence_ms").is_none());
    }

    #[test]
    fn only_a_fact_of_this_turn_makes_an_agent_need_its_owner() {
        // A permission dialog the Observer saw on this turn.
        let mut permission = idle_row(5 * MIN);
        permission["activity"]["turn_open"] = json!(true);
        permission["judgement"]["state"] = json!("BLOCKED");
        permission["judgement"]["reason"] = json!(PERMISSION_REASON);
        permission["judgement"]["evidence"]["permission_pending"] = json!(true);
        assert_eq!(
            status_of(&permission),
            json!({"kind": "needs_owner", "since_ms": NOW - 4 * MIN, "ask": {"what": "permission"}})
        );

        // A `HUMAN:` question in the reply its turn ended on.
        let mut question = idle_row(5 * MIN);
        question["judgement"]["human_question"] = json!("Deploy ffc9fe7 now?");
        assert_eq!(
            status_of(&question),
            json!({"kind": "needs_owner", "since_ms": NOW - 4 * MIN,
                   "ask": {"what": "question", "text": "Deploy ffc9fe7 now?"}})
        );

        // An open question tool.
        let mut tool = idle_row(5 * MIN);
        tool["activity"]["turn_open"] = json!(true);
        tool["activity"]["current_tool"] = json!("AskUserQuestion");
        tool["activity"]["current_tool_at_ms"] = json!(NOW - 2 * MIN);
        assert_eq!(
            status_of(&tool),
            json!({"kind": "needs_owner", "since_ms": NOW - 2 * MIN,
                   "ask": {"what": "question", "text": null}})
        );

        // An end that keeps failing.
        let mut stalled = idle_row(5 * MIN);
        stalled["end_stalled_at_ms"] = json!(NOW - 3 * MIN);
        assert_eq!(
            status_of(&stalled),
            json!({"kind": "needs_owner", "since_ms": NOW - 3 * MIN, "ask": {"what": "end_stalled"}})
        );

        // The same question judged on an earlier turn (seq 30 < the turn's
        // 40) was answered since: idle.
        let mut old = idle_row(5 * MIN);
        old["judgement"]["human_question"] = json!("Deploy ffc9fe7 now?");
        old["judgement"]["based_on_seq"] = json!(30);
        assert_eq!(status_of(&old)["kind"], "idle");
    }

    #[test]
    fn a_running_record_no_bridge_watches_is_unreachable_never_waiting() {
        // The loop that runs its engine is gone (stopped, frozen, or its
        // host lost): the record still says running, the judgement still
        // says WAITING with attention. Nothing can tell or reach it.
        let mut row = idle_row(26 * 60 * MIN);
        let fields = fields_in(&row, NOBODY);
        assert_eq!(fields["watched"], false);
        assert_eq!(
            fields["status"],
            json!({"kind": "unreachable", "since_ms": NOW - 26 * 60 * MIN})
        );
        // Even with a question on record: no Bridge, no owner's turn.
        row["judgement"]["human_question"] = json!("Deploy?");
        assert_eq!(fields_in(&row, NOBODY)["status"]["kind"], "unreachable");
    }

    #[test]
    fn an_ended_execution_says_how_and_when() {
        let ended = |ended: Value| {
            let mut row = idle_row(5 * MIN);
            row["live"] = json!(false);
            row["ended_at_ms"] = json!(NOW - MIN);
            row["ended"] = ended;
            row
        };
        assert_eq!(
            status_of(&ended(
                json!({"cause": "exited", "exit_code": 0, "signal": null, "evidence": null})
            )),
            json!({"kind": "ended", "at_ms": NOW - MIN, "end": {"how": "exited", "code": 0}})
        );
        assert_eq!(
            status_of(&ended(
                json!({"cause": "exited", "exit_code": null, "signal": 9, "evidence": null})
            )),
            json!({"kind": "ended", "at_ms": NOW - MIN, "end": {"how": "killed", "signal": 9}})
        );
        assert_eq!(
            status_of(&ended(
                json!({"cause": "stopped", "exit_code": null, "signal": null, "evidence": null})
            )),
            json!({"kind": "ended", "at_ms": NOW - MIN, "end": {"how": "stopped"}})
        );
        // What the Bridge saw of a lost engine is a host's words: it stays
        // on the row, never in the status.
        let lost = ended(json!({"cause": "lost", "exit_code": null, "signal": null,
                                "evidence": "its terminal spawn-exec_1 is gone; its runner wrote no exit status"}));
        assert_eq!(
            status_of(&lost),
            json!({"kind": "ended", "at_ms": NOW - MIN, "end": {"how": "lost"}})
        );

        let mut never = idle_row(5 * MIN);
        never["execution_id"] = json!(null);
        never["live"] = json!(false);
        assert_eq!(
            status_of(&never),
            json!({"kind": "ended", "at_ms": null, "end": {"how": "never_started"}})
        );
    }

    #[test]
    fn a_dead_engine_never_reads_as_waiting_in_any_state() {
        // Every way an engine is gone, each with the judgement that made the
        // page say "等待输入": none is idle or needs its owner.
        let mut cases = vec![(idle_row(60 * MIN), NOBODY)];
        for cause in ["exited", "stopped", "lost"] {
            let mut row = idle_row(60 * MIN);
            row["live"] = json!(false);
            row["ended_at_ms"] = json!(NOW - 30 * MIN);
            row["ended"] =
                json!({"cause": cause, "exit_code": null, "signal": null, "evidence": null});
            cases.push((row.clone(), WATCHING));
            cases.push((row, NOBODY));
        }
        for (row, watch) in cases {
            let fields = fields_in(&row, watch);
            let kind = fields["status"]["kind"]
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
        // Rows with no activity or judgement at all (a just-made session).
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
        // No record time: the turn's, then the execution's start; never a
        // judgement's time (`state_since_ms`, `judged_at_ms`).
        let mut bare = idle_row(5 * MIN);
        bare["activity"]["last_event_at_ms"] = json!(null);
        bare["activity"]["turn_at_ms"] = json!(null);
        bare["state_since_ms"] = json!(NOW - MIN);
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

    /// PR #352 review round 2: an end that keeps failing (its engine gone or
    /// being killed) needs its owner, and no engine runs for it: no Bridge
    /// vouches for an execution it is ending.
    #[test]
    fn a_stalled_end_needs_its_owner_and_is_never_watched() {
        let mut stalled = idle_row(5 * MIN);
        stalled["end_stalled_at_ms"] = json!(NOW - 3 * MIN);
        let fields = fields_in(&stalled, NOBODY);
        assert_eq!(
            fields["status"],
            json!({"kind": "needs_owner", "since_ms": NOW - 3 * MIN, "ask": {"what": "end_stalled"}})
        );
        assert_eq!(
            fields["watched"], false,
            "input and the live tally read this"
        );
    }

    /// PR #352 review round 2: a permission judgement of this turn (seq 41)
    /// and a newer screen reading at the prompt (seq 45): the dialog was
    /// answered, the reading decides. A newer reading of the dialog asks,
    /// judged or not, and a newer judgement decides over an older reading.
    #[test]
    fn the_latest_of_screen_and_judgement_decides_a_permission_dialog() {
        let permission = |judged_seq: i64, screen: Option<(&str, i64)>| {
            let mut row = idle_row(5 * MIN);
            row["activity"]["turn_open"] = json!(true);
            row["judgement"]["reason"] = json!(PERMISSION_REASON);
            row["judgement"]["evidence"]["permission_pending"] = json!(true);
            row["judgement"]["based_on_seq"] = json!(judged_seq);
            if let Some((state, seq)) = screen {
                row["activity"]["screen_state"] = json!(state);
                row["activity"]["screen_seq"] = json!(seq);
                row["activity"]["screen_at_ms"] = json!(NOW - MIN);
            }
            status_of(&row)["kind"]
                .as_str()
                .expect("a kind")
                .to_string()
        };
        assert_eq!(permission(41, None), "needs_owner");
        assert_eq!(
            permission(41, Some(("ready", 45))),
            "working",
            "answered since"
        );
        assert_eq!(permission(41, Some(("busy", 45))), "working");
        assert_eq!(
            permission(41, Some(("ready", 39))),
            "needs_owner",
            "an older reading"
        );
        assert_eq!(
            permission(46, Some(("ready", 45))),
            "needs_owner",
            "a newer judgement"
        );
        // A reading of the dialog with no judgement of it: the screen says so.
        let mut seen = idle_row(5 * MIN);
        seen["activity"]["turn_open"] = json!(true);
        seen["activity"]["screen_state"] = json!("permission");
        seen["activity"]["screen_seq"] = json!(44);
        seen["activity"]["screen_at_ms"] = json!(NOW - 2 * MIN);
        assert_eq!(
            status_of(&seen),
            json!({"kind": "needs_owner", "since_ms": NOW - 2 * MIN, "ask": {"what": "permission"}})
        );
        // A reading of an earlier turn (before seq 40) says nothing of this one.
        seen["activity"]["screen_seq"] = json!(30);
        assert_eq!(status_of(&seen)["kind"], "working");
    }

    #[test]
    fn synthetic_never_started_term_projection_ghosts_are_filtered() {
        let ghost = json!({
            "session_id": "session_term_n252_agent-e645f_2e5c874c4dfd8834",
            "agent_id": "agent_term_n252_agent-e645f_2e5c874c4dfd8834",
            "live": false,
            "execution_id": null,
            "status": {"kind": "ended", "at_ms": null, "end": {"how": "never_started"}},
        });
        assert!(is_synthetic_ghost(&ghost));
        // Either id prefix alone marks the projection.
        let session_prefix_only = json!({
            "session_id": "session_term_t1_0123456789abcdef",
            "agent_id": "agent_real",
            "status": {"kind": "ended", "at_ms": null, "end": {"how": "never_started"}},
        });
        assert!(is_synthetic_ghost(&session_prefix_only));
        // A prefixed row with a real execution that exited is kept.
        let real_ended = json!({
            "session_id": "session_term_n252_agent_0123456789abcdef",
            "agent_id": "agent_term_n252_agent_0123456789abcdef",
            "status": {"kind": "ended", "at_ms": NOW - MIN, "end": {"how": "exited", "code": 0}},
        });
        assert!(!is_synthetic_ghost(&real_ended));
        // A live prefixed projection with a running status is kept.
        let live_prefixed = json!({
            "session_id": "session_term_x",
            "agent_id": "agent_term_x",
            "status": {"kind": "idle", "since_ms": NOW},
        });
        assert!(!is_synthetic_ghost(&live_prefixed));
        // Ordinary ledger agents are never touched.
        let normal = idle_row(5 * MIN);
        assert!(!is_synthetic_ghost(&normal));

        let mut agents = json!([idle_row(5 * MIN), ghost, real_ended, session_prefix_only,]);
        filter_synthetic_ghosts(&mut agents);
        let ids: Vec<&str> = agents
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec![
                "session_supervisor",
                "session_term_n252_agent_0123456789abcdef"
            ]
        );
    }
}
