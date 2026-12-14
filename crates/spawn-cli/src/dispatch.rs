//! Dispatcher: the control layer's deterministic policy for workers.
//!
//! The Observer says what state a worker is in; this decides what to do
//! about it, on the decision ladder of docs/fleet-architecture.md §3:
//!
//! 1. Rules over facts decide fixed cases: a lost execution is resumed once,
//!    and a session whose resume failed is escalated, never resumed again by
//!    rule (the one-resume rule, `worker::resume_lost`).
//!
//!    Every end its cause and its way back is the recovery's business
//!    (`crate::recover`, docs/fleet-architecture.md §3.1): it records each
//!    interruption with the facts it was told from and revives by one keyed
//!    command, whatever the agent, and the one-resume rule gives way where
//!    it has recorded one ([`Facts::recovered`]). What is left here is the
//!    fallback for an end it has not recorded: a lost execution of an
//!    ephemeral worker, resumed once and else escalated.
//! 2. One guarded nudge: when Jev judged that a worker stopped at an idle
//!    prompt without needing anyone (WAITING, confident, `needs_human` and
//!    `stuck` low), it gets `continue` typed in, once per episode and at most
//!    [`NUDGES_PER_HOUR`](worker::NUDGES_PER_HOUR) times per agent-hour.
//!    Jev's judgement is an input, never the chooser of the action, and the
//!    action is reversible.
//! 3. Everything else escalates: attention, a nudge that did not help (or
//!    could not be typed), a resume that failed, and completions (so work
//!    gets reviewed).
//!
//! A Stop that failed, whoever sent it, is sent again and then escalated
//! ([`stops`]): until then the worker gets no task, no nudge.
//!
//! A changed charter reaches the running supervisor ([`charter`]): when the
//! charter its native session holds (the hash its start recorded, or the
//! one a later charter input typed) is not the one this build writes, the
//! new one is typed in at its next idle prompt, once, in place of that
//! pass's digest.
//!
//! A worker waiting on a background job of its own is working, not idle
//! ([`jobs`]): the rules settle its stopped turn as WORKING, so it is not
//! nudged nor escalated, and its task is not stalled; a job open past its
//! bound (`SPAWN_STALL_JOB_SECS`) is escalated once.
//!
//! No task waits silently ([`stall`]): every open task is at one step
//! (`delivery`, `activity`, `judgement`, `landing`, `stop`, or its mission
//! `halted`), measured from the record that started it on the database's
//! clock, and a step that has not moved within its bound
//! (`SPAWN_STALL_*_SECS`) is escalated once per stall, tagged
//! `<session> stall-<task>-<step>-<n>` with `n` naming that record. That
//! layer acts on nothing; the recoveries Spawn has run on their own
//! schedules, and the item says what was tried and what is still due.
//!
//! Escalations are coalesced into one digest typed into the supervisor's
//! pane while it is idle. Without a supervisor they stay in the attention
//! queue.
//!
//! The dispatcher keeps no state. What it already did is read back from the
//! command queue: idempotency keys and their commands' outcomes mark
//! nudges, resumes and stops, and the tags a
//! delivered digest files on its command (one per escalation, never in its
//! text) mark what the supervisor was told.
//! It commands only `agent_worker_*` sessions, plus digests to the supervisor.
//!
//! Layout: this file holds the shared vocabulary (facts, orders,
//! escalations) and the step; [`worker`] is the per-worker ladder and
//! [`digest`] the supervisor digest. Task delivery (the mission layer's
//! rules) lives in [`crate::deliver`]; this module combines both into one
//! [`Plan`] ([`decide_with`]), reads it from the store ([`read_plan`], which
//! the UI's attention queue calls too: `GET /api/attention`) and submits it
//! ([`step`]).
//!
//! When the step runs. A step is a decision over records: the facts, the
//! mission rows, the control stream and the queue. It runs when the log's
//! watermark has moved since it last ran (a record it decides from may be
//! new), and otherwise only when a time one of those records names has come
//! ([`Reading::due_ms`]): a delivery's retry (`deliver::attempts`: the
//! wait after a refusal that typed nothing, or the doubling wait after a
//! failure), a stall's bound ([`stall`], measured from the record the step
//! stands on), a failed Stop's retry ([`stops`]), a background job's bound
//! ([`jobs`]), a cancelled resident's notice, a report note refused before
//! typing. Every time it returns is computed from a record — an attempt's
//! `finished_at_ms`, a stall's record, a job's start — never counted by the
//! loop, and one it cannot date is due now, never later. Nothing it decides
//! depends on how often it ran: the same records and the same clock make
//! the same orders, deliveries, escalations and digests, under the same
//! keys and tags (docs/fleet-architecture.md §3, docs/design.md §14).

mod charter;
mod context_view;
pub(crate) mod digest;
mod drift;
mod jobs;
#[cfg(test)]
mod resume_replay;
mod stall;
mod steal;
mod stops;
mod worker;

pub(crate) use digest::{OPENING as DIGEST_OPENING, heading};
#[cfg(test)]
pub(crate) use jobs::items as job_items;
pub(crate) use stall::Bounds;
pub(crate) use stops::spent as stop_spent;
pub(crate) use worker::reached_with;

use std::collections::BTreeSet;
use std::path::Path;

use serde::Deserialize;
use spawn_core::command::{CommandAction, Submission};
use spawn_core::event::ModelProfile;
use spawn_core::follow_up;
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::mission::TaskState;
use spawn_core::observation::{Ambiguity, Observation, SemanticState};
use spawn_core::time::Timestamp;
use spawn_postgres::PostgresStore;

use crate::deliver::{self, Work};
use crate::supervise::{Charter, SUPERVISOR_SESSION};

/// One command the dispatcher sent.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct Sent {
    /// The command's id.
    #[serde(default)]
    pub(crate) id: Option<i64>,
    pub(crate) key: String,
    pub(crate) created_at_ms: i64,
    #[serde(default)]
    pub(crate) finished_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    /// Why it failed, when it did.
    #[serde(default)]
    pub(crate) error: Option<String>,
}

/// A Stop or Discard sent into a session during its current execution, by
/// anyone: one that failed is pursued and escalated ([`stops`]).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct StopSent {
    pub(crate) id: i64,
    pub(crate) key: String,
    pub(crate) principal: String,
    /// `stop` or `discard`.
    pub(crate) action: String,
    pub(crate) created_at_ms: i64,
    #[serde(default)]
    pub(crate) finished_at_ms: Option<i64>,
    #[serde(default)]
    pub(crate) succeeded: Option<bool>,
    #[serde(default)]
    pub(crate) error: Option<String>,
}

/// A background job the session's live execution started and that has not
/// ended (`job.started` without its `job.ended`), as `dispatch_facts`
/// reads it. The execution's end closes it, so only a live one has any.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(crate) struct Job {
    /// The engine's task id.
    pub(crate) id: String,
    /// `bash`, `monitor` or `agent`.
    pub(crate) kind: String,
    /// The `job.started` record's id.
    pub(crate) event_id: i64,
    /// When it started (the record's time).
    pub(crate) started_at_ms: i64,
    /// How long it has run when the facts were read, on the database's
    /// clock.
    pub(crate) age_ms: i64,
}

/// A resume that started an execution which ended lost before its engine
/// became ready ([`Facts::failed_resume`]), with what the log says of it.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct FailedResume {
    /// The execution the resume started.
    pub(crate) execution_id: String,
    /// The resume command.
    #[serde(default)]
    pub(crate) command_id: Option<i64>,
    #[serde(default)]
    pub(crate) ended_at_ms: Option<i64>,
    /// The `evidence` of the execution's end: for a start abandoned at its
    /// ready wait, `its start failed: pane never became ready, last state
    /// <state>…`.
    #[serde(default)]
    pub(crate) evidence: Option<String>,
    /// The resume command's error.
    #[serde(default)]
    pub(crate) error: Option<String>,
}

impl FailedResume {
    /// What the log says of how it failed: the end's evidence, else the
    /// command's error.
    pub(crate) fn why(&self) -> &str {
        self.evidence
            .as_deref()
            .or(self.error.as_deref())
            .unwrap_or("no evidence recorded")
    }
}

/// Whether a Bridge currently vouches for a live execution's engine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum BridgeWatch {
    #[default]
    Unwatched,
    Watched,
}

fn deserialize_bridge_watch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BridgeWatch, D::Error> {
    Ok(if bool::deserialize(deserializer)? {
        BridgeWatch::Watched
    } else {
        BridgeWatch::Unwatched
    })
}

/// Whether a session has an open (pending or leased) command in flight.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DispatchCommandState {
    #[default]
    Idle,
    Open,
}

fn deserialize_dispatch_command_state<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<DispatchCommandState, D::Error> {
    Ok(if bool::deserialize(deserializer)? {
        DispatchCommandState::Open
    } else {
        DispatchCommandState::Idle
    })
}

/// Facts about one session, as `dispatch_facts` returns them: each field a
/// column of that read, so each flag is its own fact of the log.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Facts {
    pub(crate) session_id: String,
    pub(crate) agent_id: String,
    #[serde(default)]
    pub(crate) live: bool,
    #[serde(default)]
    pub(crate) execution_id: Option<String>,
    /// A Bridge vouches for the live execution's engine now (spawn-postgres
    /// `spawn_watched`, as the fleet board reads it).
    #[serde(
        default,
        rename = "watched",
        deserialize_with = "deserialize_bridge_watch"
    )]
    pub(crate) watch: BridgeWatch,
    #[serde(default)]
    pub(crate) end_cause: Option<String>,
    #[serde(default)]
    pub(crate) observation: Option<Observation>,
    #[serde(default)]
    pub(crate) observation_event_id: Option<i64>,
    #[serde(default)]
    pub(crate) observation_at_ms: Option<i64>,
    /// Session position of the latest fact about the engine: not an
    /// observation, nor a storage record (`artifact.committed`,
    /// `merge.conflicted`), which says nothing about the engine's state and
    /// may be written between turns by the integrator or the dispatcher
    /// ([`crate::main_merge`]); a judgement older than one still holds.
    #[serde(default)]
    pub(crate) evidence_seq: Option<u64>,
    /// The live execution's latest turn event in the log is a turn's end
    /// (`turn.stopped` or `turn.failed`), not a newer `message.received`.
    /// The Bridge records a turn's checkpoint before its end.
    #[serde(default)]
    pub(crate) turn_ended: bool,
    /// Session position of that latest turn event: of the turn's end once
    /// `turn_ended`. A judgement based on an earlier position was made
    /// before this turn ended: it is an earlier turn's, or of this turn
    /// while it ran.
    #[serde(default)]
    pub(crate) turn_seq: Option<u64>,
    /// The commit of the agent's latest `artifact.committed`, read with the
    /// rest of these facts: once `turn_ended`, the checkpoint of the turn
    /// that ended (or a later one).
    #[serde(default)]
    pub(crate) checkpoint: Option<String>,
    #[serde(default)]
    pub(crate) episode: Option<i64>,
    #[serde(
        default,
        rename = "open_command",
        deserialize_with = "deserialize_dispatch_command_state"
    )]
    pub(crate) command_state: DispatchCommandState,
    #[serde(default)]
    pub(crate) dispatched: Vec<Sent>,
    /// The tags of every input the dispatcher delivered into the session,
    /// however long ago: for the supervisor, the escalations its digests
    /// carried ([`Escalation::tag`]).
    #[serde(default)]
    pub(crate) told: BTreeSet<String>,
    /// Key of the latest delivery (`deliver-<task>-<revision>`, or one of
    /// its retries) the dispatcher sent into the session that reached the
    /// worker or may have, however long ago. One refused before anything was
    /// typed is not the worker's: it told the worker nothing.
    #[serde(default)]
    pub(crate) last_delivery: Option<String>,
    /// The model profile of the session's latest execution.
    #[serde(default)]
    pub(crate) model: ModelProfile,
    /// The engine of the session's latest execution (`claude`, `agy`);
    /// none when it never ran (or a record names none: Claude Code's).
    #[serde(default)]
    pub(crate) engine: Option<String>,
    /// The model label that execution's engine was launched on, for an
    /// engine besides Claude Code (agy): what a resume runs; none when it
    /// recorded none (the host's `SPAWN_AGY_MODEL` then).
    #[serde(default)]
    pub(crate) model_label: Option<String>,
    /// Executions the dispatcher's resumes started that were lost (or
    /// exited non-zero) within a minute, since the session's last execution
    /// that stayed up.
    #[serde(default)]
    pub(crate) resumed_young: u32,
    /// The latest execution one of the dispatcher's resumes started that
    /// ended lost before its engine became ready (whatever its command's
    /// outcome), since the session's last execution that stayed up: a
    /// failed resume, read from the log rather than from the key of the
    /// session's latest execution, which no resume was sent under.
    #[serde(default)]
    pub(crate) failed_resume: Option<FailedResume>,
    /// The log's id of the recovery's `execution.interrupted` record for the
    /// live execution: it revives the worker by its own rule, so the
    /// one-resume ladder below gives way (crate::recover).
    #[serde(default)]
    pub(crate) recovered: Option<i64>,
    /// Every Stop and Discard sent into the session since its live
    /// execution started (none when it is not live), oldest first.
    #[serde(default)]
    pub(crate) stops: Vec<StopSent>,
    /// For the supervisor: the records of the charter its current native
    /// session holds ([`charter::Records`]); `None` for every other session.
    #[serde(default)]
    pub(crate) charter: Option<charter::Records>,
    /// The live execution's open background jobs, oldest first.
    #[serde(default)]
    pub(crate) jobs: Vec<Job>,
    /// Most recent liveness recovery (`execution.cleared` or `spawn-liveness`
    /// input/resume success) timestamp for cooldown gating.
    #[serde(default)]
    pub(crate) last_liveness_recovery_ms: Option<i64>,
}

/// Whether a judgement says the turn stopped at the prompt: the rules left
/// it to the judge (`TurnStoppedIdle`), or settled it as waiting on a
/// background job of its own. Either way the pane waits at its prompt.
fn stopped_at_prompt(observation: &Observation) -> bool {
    observation.ambiguity == Some(Ambiguity::TurnStoppedIdle) || observation.waits_on_own_job()
}

impl Facts {
    pub(crate) const fn has_open_command(&self) -> bool {
        matches!(self.command_state, DispatchCommandState::Open)
    }

    /// Refuses facts no row of `dispatch_facts` has, so nothing read from
    /// them is a guess (each rule is the query's own, `DISPATCH_FACTS`):
    /// - a live session has its execution (`agent_status.live` is
    ///   `execution_id is not null and ended_at_ms is null`);
    /// - stops and open jobs are read for a live session only (`s.live`);
    /// - a turn's end and its position (`turn_ended`, `turn_seq`) are one
    ///   row's two columns, so an end has its position; that row and the
    ///   recovery's interruption are joined on the session's execution, so
    ///   they need one;
    /// - `model_label` is read only for an engine that is not `claude`;
    /// - the charter is read for the supervisor, and for no other session;
    /// - the latest judgement's event id and time are one event's
    ///   (`spawn_session_state`), and a judgement has them.
    pub(crate) fn check(&self) -> Result<(), String> {
        let session = &self.session_id;
        let refuse = |why: &str| Err(format!("{session}: {why}"));
        if self.turn_ended && self.turn_seq.is_none() {
            return refuse("`turn_ended` without the `turn_seq` of its end");
        }
        if self.live && self.execution_id.is_none() {
            return refuse("live without an `execution_id`");
        }
        if !self.live && (!self.stops.is_empty() || !self.jobs.is_empty()) {
            return refuse("`stops` and `jobs` belong to a live execution");
        }
        if self.execution_id.is_none() && (self.turn_seq.is_some() || self.recovered.is_some()) {
            return refuse("`turn_seq` and `recovered` belong to an execution");
        }
        if self.model_label.is_some() && self.engine.as_deref().is_none_or(|e| e == "claude") {
            return refuse("`model_label` belongs to an engine besides claude");
        }
        if self.charter.is_some() != (session == SUPERVISOR_SESSION) {
            return refuse("`charter` is the supervisor's, and only the supervisor's");
        }
        if self.observation_event_id.is_some() != self.observation_at_ms.is_some()
            || (self.observation.is_some() && self.observation_event_id.is_none())
        {
            return refuse("a judgement's event id and time are one event's");
        }
        Ok(())
    }

    /// The command the dispatcher sent under `key`, if any.
    pub(crate) fn sent(&self, key: &str) -> Option<&Sent> {
        self.dispatched.iter().find(|sent| sent.key == key)
    }

    /// The latest judgement, unless it is older than the latest fact.
    ///
    /// A judgement older than the latest fact describes a moment that has
    /// passed (for example the ready screen just before the prompt was
    /// typed). The Observer judges again, and once the session's facts
    /// settle its latest observation covers its latest fact, whether or not
    /// the verdict changed (the coverage rule in `spawn_core::observe`): an
    /// idle worker whose last fact changed nothing still gets a current
    /// judgement, a few seconds later.
    pub(crate) fn current_observation(&self) -> Option<&Observation> {
        self.observation.as_ref().filter(|observation| {
            self.evidence_seq
                .is_none_or(|latest| observation.based_on_seq.0 >= latest)
        })
    }

    /// Live, and someone has asked for its execution to end: no task is
    /// typed into it, and its stop is pursued ([`stops`]).
    pub(crate) fn stopping(&self) -> bool {
        self.live && !self.stops.is_empty()
    }

    /// Live, with no command in flight.
    pub(crate) fn live_and_free(&self) -> bool {
        self.live && self.command_state == DispatchCommandState::Idle
    }

    /// Whether the worker sits at its prompt, judged on its latest fact,
    /// with nothing in flight: the only moment typed input is safe. The
    /// turn stopped and the pane waits at its prompt, whatever Jev made of
    /// it: a fact the rules settle. A report written by then is the
    /// worker's answer even when it asks a question (judged BLOCKED). A
    /// worker waiting on its own background job sits at its prompt too
    /// (judged WORKING): input is safe, though it is not idle.
    pub(crate) fn turn_stopped_idle(&self) -> bool {
        self.live_and_free() && self.current_observation().is_some_and(stopped_at_prompt)
    }

    /// Whether the rules judged the worker, on its latest fact, at its
    /// prompt waiting on a background job of its own: working, not idle.
    pub(crate) fn waits_on_own_job(&self) -> bool {
        self.live
            && self
                .current_observation()
                .is_some_and(Observation::waits_on_own_job)
    }

    /// Whether a report written in the worker's workspace may be collected
    /// now: the turn that wrote it has ended in the log (the transcript's
    /// end of the turn, not only a ready screen), and so its checkpoint has
    /// been taken ([`Self::checkpoint`]); the worker is live with no command
    /// open; and its latest judgement is [`Ambiguity::TurnStoppedIdle`].
    ///
    /// A judgement the Observer writes again only when its verdict changes
    /// (one with no model answer: no model judge, or the judge unavailable)
    /// need not be current: a turn's end read after the screen showed the
    /// prompt leaves the idle judgement older than the latest fact, and
    /// nobody judges again. The log's own end of the turn is newer evidence
    /// than the judgement, and is what the collection rests on; a turn that
    /// started since (`message.received`) or a verdict that changed holds it
    /// back. A model's answer (it carries a fingerprint) is written for every
    /// new situation, so a stale one waits for the model's judgement of the
    /// turn, as before.
    /// Why a report may not be collected yet, or `None` when it is due.
    ///
    /// This is the single definition of the gate: [`Self::report_due`] is its
    /// negation, so an operator diagnostic cannot drift from collection.
    pub(crate) fn report_blocker(&self) -> Option<&'static str> {
        if !self.live {
            return Some("worker not live");
        }
        if self.command_state == DispatchCommandState::Open {
            return Some("command in flight");
        }
        if !self.turn_ended {
            return Some("turn has not ended in the transcript");
        }
        let Some(latest) = self.observation.as_ref() else {
            return Some("no observation");
        };
        match self.current_observation() {
            Some(current) if stopped_at_prompt(current) => None,
            // A model's answer is written for every new situation. A stale
            // one therefore waits for its model's judgement of this turn;
            // an idle rules-only judgement may predate the transcript's end.
            None if latest.fingerprint.is_some() => Some("observation is stale and model-judged"),
            None if stopped_at_prompt(latest) => None,
            Some(_) | None => Some("latest observation is not stopped at a prompt"),
        }
    }

    pub(crate) fn report_due(&self) -> bool {
        self.report_blocker().is_none()
    }

    pub(crate) fn idle_at_prompt(&self) -> bool {
        self.live_and_free()
            && self.current_observation().is_some_and(|observation| {
                observation.ambiguity == Some(Ambiguity::TurnStoppedIdle)
                    && matches!(
                        observation.state,
                        SemanticState::Waiting | SemanticState::Completed
                    )
            })
    }
}

/// Why a worker is escalated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// The observation asks for attention.
    Attention,
    /// A nudge was sent this episode and the worker stopped again.
    NudgeFailed,
    /// The execution was lost and the resume failed.
    ResumeFailed,
    /// The worker finished; someone should review the result.
    Completed,
    /// The worker stopped at its prompt and nothing allowed a nudge: it
    /// waits for its next instruction.
    Idle,
    /// A new mission is in the inbox.
    Mission,
    /// A worker reported on its task.
    Report,
    /// A human approved a resident.
    Approved,
    /// A human wrote to a worker directly.
    Human,
    /// The command that delivered a task failed.
    DeliveryFailed,
    /// A Stop of a live execution kept failing.
    StopFailed,
    /// Free disk on this host fell under the warning threshold, and is not
    /// back yet (crate::disk).
    Disk,
    /// Free disk on this host is back above the warning threshold
    /// (crate::disk): news, see [`Why::is_news`].
    DiskRecovered,
    /// A mission's gate has had no room in TMPDIR for hours, and its run of
    /// `no_room` goes on ([`crate::disk::gate_room_escalations`]).
    GateRoom,
    /// A mission's gate failed twice in a row because the host did (the
    /// test database), not the work ([`digest::host_fault_escalations`]).
    GateHostFault,
    /// A mission's base disagreed with itself three times in a row: a
    /// scenario of the base exited 1 and then 0, before any candidate code
    /// ran ([`digest::base_disagrees_alerts`], objective 033).
    GateBaseDisagrees,
    /// Main of a source is red on a check: it failed twice on the base with
    /// the same failing tests. Matching-main task probes now judge candidates
    /// under RED_UNSOLVED diff semantics (issue #373; a fresh candidate SHA
    /// bypasses the hourly interval via the red row's `probed_candidates`
    /// ledger), and the supervisor's charter dispatches a "Make main green"
    /// repair; the digest tells the red once ([`digest::main_red_news`]).
    MainRed,
    /// Main of a source that was red on a check passes it again
    /// ([`digest::main_red_news`]).
    MainGreen,
    /// A mission's source is not a directory on this host, or not one git
    /// can read: its branches are not published to it
    /// ([`digest::source_away_news`], told once).
    SourceAway,
    /// A mission's source that was away is back, or no longer watched
    /// ([`digest::source_away_news`]).
    SourceBack,
    /// An open task's step has not moved within its bound ([`stall`]).
    Stalled,
    /// The deployed charter could not be typed into the supervisor's pane:
    /// every attempt was refused before typing, and the retries are spent
    /// ([`charter`]).
    Charter,
    /// A worker's background job has run longer than its bound ([`jobs`]).
    BackgroundJob,
    /// An owner's hold on a mission source reached its bound and the
    /// integrator ended it by record ([`digest::hold_expiries`]): landings
    /// there resumed, and an owner verdict judged against its main may be
    /// stale.
    HoldExpired,
    /// An objective ran out of attempts and its task yielded the slot to
    /// the next objective ([`digest::objective_yields`]).
    ObjectiveYielded,
    /// An objective closed solved on the base: its scenario passed at a base
    /// commit main already holds, so its task ended as a solved cancel, not
    /// a rejection ([`digest::objective_solved`]).
    ObjectiveSolved,
    /// A task that continued an overrun task went over its budget too
    /// ([`digest::over_budget_escalations`]): its objective is held until
    /// the mission is configured again.
    OverBudget,
    /// An objective mission's backlog names an order that cannot be met
    /// ([`digest::objective_order`]): a condition until the backlog changes.
    ObjectiveOrder,
    /// The integrator's drain reached its bound and stopped the gates still
    /// running, which recorded nothing ([`digest::drain_expiries`]): their
    /// tasks are judged again from nothing by the next integrator.
    DrainExpired,
    /// A worker's engine ended on the model's error and the recovery will
    /// not revive it: a request the model never accepts (`model_error`), or
    /// a transient error whose retries are spent (`model_unavailable`)
    /// ([`digest::model_finals`], told once).
    ModelFinal,
    /// A task's delivery would run on an engine, or a model label, this
    /// host cannot run (`engine_unavailable`, [`deliver`]'s
    /// `engine_unavailable`): no command is made, and the task waits. A
    /// condition while the engine stays unavailable.
    EngineUnavailable,
    /// A watched mission source's `refs/heads/main` advanced outside
    /// `spawn integrate`'s own landing path ([`digest::main_advanced_news`],
    /// told once).
    MainAdvanced,
    /// A move under an open task conflicts with it, or with a path it holds
    /// exclusively (`task.drifted` with `replan`, [`drift`]): nothing more is
    /// typed into its worker, and the supervisor writes the contract's next
    /// revision or cancels it. A condition while the drift is the task's
    /// latest under its contract.
    Drift,
    /// A scheduled one-shot follow-up ledger row (`spawn_follow_ups`,
    /// issue #418) reached its due instant on the database clock. The row
    /// itself is the once-only state: the digest tag
    /// `<session> follow-up-<id>` blocks a second tell, and after the digest
    /// command succeeds `reconcile_told_follow_ups` marks the row `told`.
    /// News, see [`Why::is_news`].
    FollowUp,
    /// An open factory operational alert routed to the supervisor first
    /// ([`digest::supervisor_operational_alerts`]): told once per newly fired
    /// alert (`fired_event_id`), never lingering in `Plan::told`.
    OperationalAlert,
}

impl Why {
    /// Whether an item of this kind is news rather than a condition: told
    /// once, it leaves nothing to resolve. A disk recovery, an approval, a
    /// human's message, a pair of host faults at the gate (the integrator
    /// judges again on its own), an expired hold (its landings resumed on
    /// their own), an objective closed solved on the base (nothing is
    /// assigned for it again) and an expired drain (its gates run again
    /// under the next integrator) are news, as is a final model record (the
    /// recovery decided; the supervisor acts on it or not), an external
    /// `main` advancement notice, and a due follow-up (its ledger row is
    /// closed `told` by reconciliation, so no persistent condition remains in
    /// [`Plan::told`]). Every other item is a
    /// condition that holds while its facts do (a worker's state, a stall,
    /// a path still low on disk, a gate still without room): told, it stays
    /// in [`Plan::told`] until its facts change.
    pub(crate) fn is_news(self) -> bool {
        matches!(
            self,
            Self::DiskRecovered
                | Self::Approved
                | Self::Human
                | Self::GateHostFault
                | Self::GateBaseDisagrees
                | Self::MainRed
                | Self::MainGreen
                | Self::SourceAway
                | Self::SourceBack
                | Self::HoldExpired
                | Self::ObjectiveSolved
                | Self::DrainExpired
                | Self::ModelFinal
                | Self::MainAdvanced
                | Self::FollowUp
                | Self::OperationalAlert
        )
    }
}

/// One escalation, identified so a digest can mark it delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Escalation {
    pub(crate) session_id: String,
    pub(crate) id: String,
    pub(crate) why: Why,
    pub(crate) line: String,
    /// When the record it rests on was written (the judgement of a
    /// worker's state, the record a stall is measured from, a disk or gate
    /// record), on the database's clock; `None` when the rows carry no
    /// time. Only for showing its age (`GET /api/attention`): never in its
    /// tag or a digest's text.
    pub(crate) since_ms: Option<i64>,
}

impl Escalation {
    /// An escalation about the session `facts` describe, as of its latest
    /// judgement.
    pub(crate) fn about(facts: &Facts, id: String, why: Why, line: String) -> Self {
        Self {
            session_id: facts.session_id.clone(),
            id,
            why,
            line,
            since_ms: facts.observation_at_ms,
        }
    }

    /// The tag a digest files for this escalation on its command (never in
    /// its text): a delivered digest carrying it means the supervisor was
    /// told.
    pub(crate) fn tag(&self) -> String {
        format!("{} {}", self.session_id, self.id)
    }
}

/// One command to submit.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Order {
    pub(crate) agent_id: String,
    pub(crate) session_id: String,
    pub(crate) key: String,
    pub(crate) action: CommandAction,
    /// The task this command delivers, if any: it is marked delivered once
    /// the command has succeeded ([`Plan::delivered`]).
    pub(crate) task: Option<i64>,
}

impl Order {
    /// A command to the session `facts` describe, delivering no task.
    pub(crate) fn to(facts: &Facts, key: String, action: CommandAction) -> Self {
        Self {
            agent_id: facts.agent_id.clone(),
            session_id: facts.session_id.clone(),
            key,
            action,
            task: None,
        }
    }
}

/// What one dispatcher step does.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Plan {
    /// Tasks whose delivery command succeeded, as (task, command): they
    /// are marked delivered.
    pub(crate) delivered: Vec<(i64, i64)>,
    /// Tasks whose first delivery is spent without typing: cancelled and
    /// assigned again ([`deliver::reissues`]).
    pub(crate) reissues: Vec<deliver::Reissue>,
    pub(crate) orders: Vec<Order>,
    /// Escalations not delivered yet, whether or not a digest goes out now.
    pub(crate) pending: Vec<Escalation>,
    /// Escalations already delivered to the supervisor (their tag is in its
    /// told set) whose condition still holds: left out of `pending`, so
    /// never sent again. News ([`Why::is_news`]) is not among them: told,
    /// it is resolved. The attention view shows these as unresolved.
    pub(crate) told: Vec<Escalation>,
}

/// Principal the dispatcher submits as.
pub(crate) const DISPATCHER: &str = "spawn-dispatch";

/// Whether the dispatcher's worker ladder applies to this agent.
fn is_worker(facts: &Facts) -> bool {
    facts.agent_id.starts_with("agent_worker_") || facts.agent_id.starts_with("agent_resident_")
}

/// The whole policy as a pure function of the facts, without missions.
#[cfg(test)]
pub(crate) fn decide(rows: &[Facts], supervised: bool, now_ms: i64, spawn: &str) -> Plan {
    decide_with(rows, &Work::default(), &[], supervised, now_ms, spawn)
}

/// The whole policy as a pure function of the facts, the mission rows and
/// the host's news (disk records): delivery orders first, then the worker
/// ladder (a worker whose stop is under way gets only its pursuit,
/// [`stops`]), then at most one digest.
#[cfg(test)]
pub(crate) fn decide_with(
    rows: &[Facts],
    work: &Work,
    host: &[Escalation],
    supervised: bool,
    now_ms: i64,
    spawn: &str,
) -> Plan {
    decide_with_deferred(
        rows,
        work,
        host,
        supervised,
        now_ms,
        spawn,
        &BTreeSet::new(),
    )
}

/// [`decide_with`] with the set of sessions holding an open future follow-up
/// (`due_at > db_now`), suppressing their idle-drain reminders until due.
pub(crate) fn decide_with_deferred(
    rows: &[Facts],
    work: &Work,
    host: &[Escalation],
    supervised: bool,
    now_ms: i64,
    spawn: &str,
    deferred_sessions: &BTreeSet<String>,
) -> Plan {
    let supervisor = rows
        .iter()
        .find(|facts| facts.session_id == SUPERVISOR_SESSION);
    let told = digest::told(supervisor);
    let mut plan = Plan {
        delivered: deliver::delivered(work, rows),
        reissues: deliver::reissues(work, rows, now_ms),
        orders: deliver::orders(work, rows, now_ms),
        ..Plan::default()
    };
    let in_flight = work.in_flight();
    for facts in rows.iter().filter(|facts| is_worker(facts)) {
        let decision = if facts.stopping() {
            // Whoever asked for the stop, and whatever the worker's task.
            stops::pursue(facts, now_ms)
        } else if work.managed(&facts.session_id) && !in_flight.contains(facts.session_id.as_str())
        {
            // A managed worker between tasks is not news: its report
            // already was, and the supervisor decides what comes next.
            continue;
        } else {
            worker::decide_worker(facts, now_ms)
        };
        match decision {
            worker::Decision::Nothing => {}
            worker::Decision::Act(order) => plan.orders.push(order),
            worker::Decision::Escalate(escalation) => plan.pending.push(escalation),
        }
    }
    plan.pending.extend(deliver::news_items(work, rows));
    plan.pending
        .extend(supervisor.and_then(charter::escalation));
    plan.pending.extend_from_slice(host);
    (plan.told, plan.pending) = std::mem::take(&mut plan.pending)
        .into_iter()
        .partition(|item| told.contains(&item.tag()));
    // Every item here holds now (each source gives only what its facts
    // still say); told news was resolved by the telling.
    plan.told.retain(|item| !item.why.is_news());
    if let Some(supervisor) = supervisor.filter(|_| supervised) {
        plan.orders
            .extend(digest::order_at(supervisor, &plan.pending, spawn, now_ms));
        // Issue #544 ("有始有终"): with every fresh escalation told (pending
        // empty) but unresolved non-news items still in `told`, or finished
        // ephemeral workers leaving resources, the default idle-drain
        // reminder re-nudges on a record-backed bounded schedule. It is a
        // separate keyed input; a charter or context input planned later in
        // `read_plan` takes the supervisor's turn and replaces it exactly as
        // it replaces a digest.
        if plan.pending.is_empty() {
            let signals = idle_drain_signals(&plan, rows, work, deferred_sessions);
            plan.orders.extend(digest::idle_drain_order_at(
                supervisor, &signals, spawn, now_ms,
            ));
        }
    }
    plan
}

/// Sessions holding an open future follow-up (`due_at > db_now`): their
/// idle-drain reminders pause until the follow-up matures.
fn deferred_follow_up_sessions(
    open: &[follow_up::OpenFollowUp],
    db_now: Timestamp,
) -> BTreeSet<String> {
    open.iter()
        .filter(|row| row.due_at() > db_now)
        .map(|row| row.session_id().as_str().to_string())
        .collect()
}

/// The record-backed drain reasons the idle-drain reminder speaks about:
/// the plan's unresolved told items, plus finished ephemeral workers whose
/// tasks are all terminal but whose sessions and opened resources may linger
/// (the worker ladder skips a session the mission layer still manages, so
/// those residue cases produce no escalation of their own). Sessions holding
/// an open future follow-up are deferred until that follow-up becomes due;
/// deferring [`SUPERVISOR_SESSION`] suppresses all idle-drain signals.
fn idle_drain_signals(
    plan: &Plan,
    rows: &[Facts],
    work: &Work,
    deferred_sessions: &BTreeSet<String>,
) -> Vec<digest::DrainSignal> {
    if deferred_sessions.contains(SUPERVISOR_SESSION) {
        return Vec::new();
    }
    let mut signals: Vec<digest::DrainSignal> = plan
        .told
        .iter()
        .filter(|item| !deferred_sessions.contains(item.session_id.as_str()))
        .map(|item| digest::DrainSignal::ToldItem {
            since_ms: item.since_ms,
        })
        .collect();
    let told_sessions: BTreeSet<&str> = plan
        .told
        .iter()
        .map(|item| item.session_id.as_str())
        .collect();
    for facts in rows {
        if deferred_sessions.contains(facts.session_id.as_str())
            || told_sessions.contains(facts.session_id.as_str())
            || !dangling_ephemeral(facts, work)
        {
            continue;
        }
        signals.push(digest::DrainSignal::DanglingWorker {
            session_id: facts.session_id.clone(),
            since_ms: facts.observation_at_ms,
        });
    }
    signals
}

/// Next idle-drain reminder wake instant to merge into `Reading::due_ms`.
/// `None` when the pass is unsupervised, no supervisor row exists, or the
/// reminder is suppressed (disabled, supervisor busy, drain backlog empty,
/// or deferred by an open future follow-up).
fn idle_drain_wake_ms(
    plan: &Plan,
    rows: &[Facts],
    work: &Work,
    deferred_sessions: &BTreeSet<String>,
    supervised: bool,
    spawn: &str,
    now_ms: i64,
) -> Option<i64> {
    if !supervised {
        return None;
    }
    let supervisor = rows
        .iter()
        .find(|facts| facts.session_id == SUPERVISOR_SESSION)?;
    let signals = idle_drain_signals(plan, rows, work, deferred_sessions);
    digest::idle_drain_wake_at(supervisor, &signals, spawn, now_ms)
}

/// Whether an ephemeral worker is finished with its mission tasks but may
/// still hold un-reclaimed sub-resources: it is an `agent_worker_*` session
/// (residents own their lifecycle through the roster), has no command in
/// flight and no stop under way, every task the delivery read for its
/// session is terminal (`accepted`/`landed`/`cancelled`) with none open, and
/// its own turn has ended at a completed/idle prompt or its execution is
/// gone. A session with no delivery row (aged out of the 24 h read) is left
/// to the ladder's `done-<episode>` told item, which is already a
/// [`digest::DrainSignal::ToldItem`].
fn dangling_ephemeral(facts: &Facts, work: &Work) -> bool {
    if !facts.agent_id.starts_with("agent_worker_")
        || facts.command_state == DispatchCommandState::Open
        || facts.stopping()
    {
        return false;
    }
    let tasks: Vec<&crate::deliver::TaskRow> = work
        .tasks
        .iter()
        .filter(|task| task.session_id == facts.session_id)
        .collect();
    if tasks.is_empty()
        || tasks.iter().any(|task| {
            !matches!(
                task.state,
                TaskState::Accepted | TaskState::Landed | TaskState::Cancelled
            )
        })
    {
        return false;
    }
    facts.current_observation().is_some_and(|observation| {
        observation.state == SemanticState::Completed
            || (observation.ambiguity == Some(Ambiguity::TurnStoppedIdle)
                && matches!(observation.state, SemanticState::Waiting))
    }) || !facts.live
}

/// The rows of `dispatch_facts`, each checked ([`Facts::check`]): a row
/// the query never yields fails the pass rather than being read on a guess.
fn parse_facts(raw: serde_json::Value) -> Result<Vec<Facts>, String> {
    let rows: Vec<Facts> =
        serde_json::from_value(raw).map_err(|error| format!("dispatch facts: {error}"))?;
    for row in &rows {
        row.check()
            .map_err(|error| format!("dispatch facts: {error}"))?;
    }
    Ok(rows)
}

/// Facts and mission rows, read once, delivering with `waits`.
pub(crate) fn load(
    store: &PostgresStore,
    waits: deliver::Waits,
) -> Result<(Vec<Facts>, Work), String> {
    load_with_work(store, waits, None)
}

/// [`load`], reusing an already-loaded [`Work`] from the immediately
/// preceding step when no mutations occurred in between.
pub(crate) fn load_with_work(
    store: &PostgresStore,
    waits: deliver::Waits,
    prefetched_work: Option<Work>,
) -> Result<(Vec<Facts>, Work), String> {
    let rows = parse_facts(store.dispatch_facts().map_err(|error| error.to_string())?)?;
    let mut work = match prefetched_work {
        Some(work) => work,
        None => Work::load(store)?,
    };
    work.waits = waits;
    // What the capability probe found (`spawn loop` probes at its start and
    // hourly): before it, a task on an engine besides Claude Code waits.
    work.engines = crate::serve::capabilities::current_engines();
    Ok((rows, work))
}

/// Like [`load`], but returns `Ok(None)` when a restricted database login
/// (such as `spawn_supervisor`) lacks privilege on the dispatcher relations.
pub(crate) fn load_if_permitted(
    store: &PostgresStore,
    waits: deliver::Waits,
) -> Result<Option<(Vec<Facts>, Work)>, String> {
    let raw = match store.dispatch_facts() {
        Ok(raw) => raw,
        Err(spawn_core::port::StoreError::Rejected(_)) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let rows = parse_facts(raw)?;
    let Some(mut work) = Work::load_if_permitted(store)? else {
        return Ok(None);
    };
    work.waits = waits;
    work.engines = crate::serve::capabilities::current_engines();
    Ok(Some((rows, work)))
}

/// Extract one array field from the batched `dispatch_records` payload,
/// failing the pass if a field is absent or not an array.
fn record_list<'a>(
    bundle: &'a serde_json::Value,
    key: &str,
) -> Result<&'a [serde_json::Value], String> {
    bundle
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("dispatch records: missing array `{key}`"))
}

fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

/// Submit one order as the dispatcher: whether it was. An order that
/// delivers a task does not move it: the task is marked delivered once the
/// command succeeded. Its command is submitted only while the task still
/// waits for a delivery, under the lock a delivery to a node takes
/// (`PostgresStore::task_delivery_submit`, AR-5C): a delivery planned
/// before the task went to a node is not sent. Any other order is
/// submitted under the locks of the missions whose open tasks its session
/// holds (`PostgresStore::session_local_submit`): while the session holds a
/// task delivered to a node, only a stop or a discard reaches it. A task's
/// delivery is fenced on `expected_remote_gen`, the generation of the
/// agent's work returned from a node [`reconcile_before`] read
/// ([`PostgresStore::task_delivery_submit_fenced`]): a return recorded
/// since sends it to a later pass.
fn submit(
    store: &PostgresStore,
    principal: &Principal,
    order: Order,
    expected_remote_gen: Option<i64>,
) -> Result<bool, String> {
    let task = deliver::delivered_task(&order.key);
    let submission = Submission {
        agent_id: AgentId::new(order.agent_id).map_err(|error| error.to_string())?,
        session_id: SessionId::new(order.session_id).map_err(|error| error.to_string())?,
        idempotency_key: IdempotencyKey::new(order.key).map_err(|error| error.to_string())?,
        action: order.action,
    };
    let Some(task) = task else {
        let submitted = store
            .session_local_submit(principal, &submission)
            .map_err(|error| error.to_string())?;
        return Ok(submitted.is_some());
    };
    let submitted = store
        .task_delivery_submit_fenced(task, principal, &submission, expected_remote_gen)
        .map_err(|error| error.to_string())?;
    Ok(submitted.is_some())
}

/// One pass's plan, read from the store before anything is submitted.
pub(crate) struct Reading {
    /// The facts the plan was made from.
    pub(crate) rows: Vec<Facts>,
    /// The mission rows the plan was made from.
    pub(crate) work: Work,
    pub(crate) plan: Plan,
    /// Log lines: what could not be read (a stall read that failed).
    pub(crate) lines: Vec<String>,
    /// When the dispatcher's next step is due even if no record is written
    /// meanwhile: the earliest retry, stall bound, Stop retry or job bound
    /// the records this pass read name (`None`: no clock is waited for).
    /// On this host's clock, and after this pass: a time already reached is
    /// the step's to act on now, not a wait.
    pub(crate) due_ms: Option<i64>,
    /// The drifts of open tasks under their latest contracts ([`drift`]):
    /// their replans are among the plan's escalations, and the step merges
    /// or notes the rest.
    pub(crate) drifts: Vec<spawn_postgres::PendingDrift>,
}

/// The plan for this moment, reading only: the host's news (the disk items
/// `disk` gives for the moment's clock, the gate-room, gate host-fault and
/// base-disagreement records, the owner's holds that expired, the stalls past
/// their `bounds`,
/// [`stall`], and the background
/// jobs past theirs, [`jobs`]) added to the facts and mission rows
/// `loaded` ([`load`]), then [`decide_with`], then the input that gives the
/// supervisor the `deployed` charter if it holds another ([`charter::give`];
/// `None`: no input, as for a reader that submits nothing). [`step`]
/// submits what it returns; `GET /api/attention` (crate::serve) shows it.
/// The tags of the backlog order items this process logged
/// ([`read_plan`]): each is said once.
static ORDER_LOGGED: std::sync::Mutex<BTreeSet<String>> = std::sync::Mutex::new(BTreeSet::new());

/// The digest items the host's and the integrator's records name, each read
/// once a pass ([`read_plan`]): the gate's room, host faults and base
/// disagreements, red and green mains, sources away, overruns, objective
/// yields, closes and orders, expired holds and drains, the recovery's
/// final model records, and main's external moves (the main-movement alert
/// rows only, [`digest::MAIN_NOTICE_KINDS`]).
fn record_items(
    store: &PostgresStore,
) -> Result<(Vec<Escalation>, Result<stall::Stalls, String>), String> {
    let (bundle, notices, operational, stalls) = if let Ok([bundle, notices, operational, stalls]) =
        store.dispatch_alert_inputs(
            &digest::MAIN_NOTICE_KINDS,
            &digest::SUPERVISOR_FIRST_ALERT_KINDS,
        ) {
        (
            bundle,
            serde_json::from_value(notices).map_err(|e| format!("alert rows: {e}"))?,
            serde_json::from_value(operational)
                .map_err(|e| format!("open operational alert rows: {e}"))?,
            Ok(stalls),
        )
    } else {
        // Preserve the separate permissions and nonfatal stall failure of
        // restricted logins, even if just one relation was denied.
        let bundle = store
            .dispatch_records()
            .map_err(|e| format!("dispatch records: {e}"))?;
        let notices = match store.alert_rows_of(&digest::MAIN_NOTICE_KINDS) {
            Ok(rows) => rows,
            Err(spawn_core::port::StoreError::Rejected(_)) => Vec::new(),
            Err(error) => return Err(format!("alert rows: {error}")),
        };
        let operational = match store.open_alert_rows_of(&digest::SUPERVISOR_FIRST_ALERT_KINDS) {
            Ok(rows) => rows,
            Err(spawn_core::port::StoreError::Rejected(_)) => Vec::new(),
            Err(error) => return Err(format!("open operational alert rows: {error}")),
        };
        (bundle, notices, operational, store.stall_facts())
    };
    let mut host = Vec::new();
    host.extend(crate::disk::gate_room_escalations(record_list(
        &bundle,
        "gate_room_escalations",
    )?));
    host.extend(digest::host_fault_escalations(record_list(
        &bundle,
        "gate_host_fault_escalations",
    )?));
    host.extend(digest::base_disagrees_alerts(record_list(
        &bundle,
        "gate_base_disagrees_alerts",
    )?));
    host.extend(digest::main_red_news(record_list(
        &bundle,
        "main_red_news",
    )?));
    host.extend(digest::source_away_news(record_list(
        &bundle,
        "source_away_news",
    )?));
    host.extend(digest::over_budget_escalations(record_list(
        &bundle,
        "over_budget_escalations",
    )?));
    host.extend(digest::objective_yields(record_list(
        &bundle,
        "objective_yields",
    )?));
    host.extend(digest::objective_solved(record_list(
        &bundle,
        "objective_solved_news",
    )?));
    host.extend(digest::objective_order(record_list(
        &bundle,
        "objective_backlogs",
    )?));
    host.extend(digest::hold_expiries(record_list(
        &bundle,
        "hold_expiries",
    )?));
    host.extend(digest::drain_expiries(record_list(
        &bundle,
        "drain_expiries",
    )?));
    host.extend(digest::model_finals(record_list(&bundle, "model_finals")?));
    host.extend(digest::main_advanced_news(&notices));
    host.extend(digest::supervisor_operational_alerts(&operational, &host));
    let stalls = stalls.map_err(|e| e.to_string()).and_then(|value| {
        serde_json::from_value(value).map_err(|error| format!("stall facts: {error}"))
    });
    Ok((host, stalls))
}

type PrefetchedFollowUps = (i64, Timestamp, Vec<follow_up::OpenFollowUp>);

/// One function for both, so the queue a person reads is the dispatcher's
/// own.
pub(crate) fn read_plan(
    store: &PostgresStore,
    loaded: (Vec<Facts>, Work),
    disk: impl FnOnce(i64) -> Vec<Escalation>,
    bounds: &Bounds,
    supervised: bool,
    spawn: &str,
    deployed: Option<&Charter>,
) -> Result<Reading, String> {
    read_plan_with_follow_ups(
        store, loaded, disk, bounds, supervised, spawn, deployed, None,
    )
}

#[expect(clippy::too_many_arguments)]
fn read_plan_with_follow_ups(
    store: &PostgresStore,
    loaded: (Vec<Facts>, Work),
    disk: impl FnOnce(i64) -> Vec<Escalation>,
    bounds: &Bounds,
    supervised: bool,
    spawn: &str,
    deployed: Option<&Charter>,
    prefetched_follow_ups: Option<PrefetchedFollowUps>,
) -> Result<Reading, String> {
    let (rows, work) = loaded;
    let mut lines = Vec::new();
    let now = now_ms();
    let mut host = disk(now);
    let (records, stalls) = record_items(store)?;
    host.extend(records);
    let mut due = collect_plan_timers(&work, &rows, supervised, now);
    let mut soon = |at: i64| {
        if at > now {
            due = Some(due.map_or(at, |known: i64| known.min(at)));
        }
    };
    // A stall read that failed costs this pass its stall items, never its
    // deliveries: the next pass measures the same stalls again.
    match stalls {
        Ok(stalls) => {
            host.extend(stall::items(&rows, &work, &stalls, bounds));
            // Stalls and jobs are measured on the database's clock, which
            // `stalls.now_ms` names; the loop waits on its own. Only the
            // interval between them is read from the database's.
            let on_host = |at: i64| now.saturating_add(at.saturating_sub(stalls.now_ms));
            if let Some(at) = stall::next_due(&rows, &work, &stalls, bounds) {
                soon(on_host(at));
            }
            if let Some(at) = jobs::next_due(&rows, bounds.job) {
                soon(on_host(at));
            }
        }
        Err(error) => lines.push(format!("dispatch: stalls: {error}")),
    }
    host.extend(jobs::items(&rows, bounds.job));
    // A drift read that failed costs this pass its drift items, never its
    // deliveries (a restricted login cannot read the control log).
    let drifts = match store.pending_drifts() {
        Ok(drifts) => drifts,
        Err(spawn_core::port::StoreError::Rejected(_)) => Vec::new(),
        Err(error) => {
            lines.push(format!("dispatch: drifts: {error}"));
            Vec::new()
        }
    };
    host.extend(drift::escalations(&drifts));
    // Wake-on-record follow-ups (#418): one read yields due items, future wake,
    // and sessions with open future follow-ups whose idle-drain pauses until due.
    let deferred_sessions = read_follow_ups(
        store,
        &mut host,
        &mut lines,
        &mut soon,
        prefetched_follow_ups,
    );
    let mut plan = decide_with_deferred(
        &rows,
        &work,
        &host,
        supervised,
        now,
        spawn,
        &deferred_sessions,
    );
    // An order no task can meet is said in the log once per tag, the
    // first pass that has it untold.
    if let Ok(mut logged) = ORDER_LOGGED.lock() {
        lines.extend(
            plan.pending
                .iter()
                .filter(|item| item.why == Why::ObjectiveOrder && logged.insert(item.tag()))
                .map(|item| format!("dispatch: {}", item.line)),
        );
    }
    // Issue #544: merge the idle-drain reminder's record-named wake into `due`.
    if let Some(at) = idle_drain_wake_ms(
        &plan,
        &rows,
        &work,
        &deferred_sessions,
        supervised,
        spawn,
        now,
    ) {
        soon(at);
    }
    if let Some(deployed) = deployed.filter(|_| supervised) {
        charter::give(&mut plan, &rows, deployed);
        // A compacted supervisor is re-grounded at its next idle prompt,
        // unless the charter takes that turn ([`context_view`]).
        lines.extend(context_view::give(&mut plan, &rows, || {
            crate::coord_view::CoordinatorView::read(store)
        }));
    }
    Ok(Reading {
        rows,
        work,
        plan,
        lines,
        due_ms: due,
        drifts,
    })
}

/// Earliest future wake time named by deliveries, stops, worker limits and
/// the supervisor digest cooldown.
fn collect_plan_timers(work: &Work, rows: &[Facts], supervised: bool, now: i64) -> Option<i64> {
    let mut due: Option<i64> = None;
    let mut soon = |at: i64| {
        if at > now {
            due = Some(due.map_or(at, |known: i64| known.min(at)));
        }
    };
    if let Some(at) = deliver::next_due(work, rows, now) {
        soon(at);
    }
    for facts in rows.iter().filter(|facts| is_worker(facts)) {
        if let Some(at) = stops::next_due(facts) {
            soon(at);
        }
        if let Some(left) = worker::due_in(facts, now) {
            soon(now.saturating_add(left));
        }
    }
    if supervised
        && let Some(supervisor) = rows
            .iter()
            .find(|facts| facts.session_id == SUPERVISOR_SESSION)
        && let Some(left) = digest::due_in(supervisor, now)
    {
        soon(now.saturating_add(left));
    }
    due
}

/// Read open follow-ups once (or reuse `prefetched`), appending due items to
/// `host`, merging the next future wake into `soon`, and returning sessions
/// deferred until due.
fn read_follow_ups(
    store: &PostgresStore,
    host: &mut Vec<Escalation>,
    lines: &mut Vec<String>,
    soon: &mut impl FnMut(i64),
    prefetched: Option<PrefetchedFollowUps>,
) -> BTreeSet<String> {
    let fetched = if let Some(cached) = prefetched {
        Ok(cached)
    } else {
        // Sample the host clock immediately before the ledger read so the
        // host<->database offset brackets the `spawn_now_ms()` sampled inside
        // `open_follow_ups`.
        let host_now = now_ms();
        store
            .open_follow_ups()
            .map(|(db_now, open)| (host_now, db_now, open))
    };
    match fetched {
        Ok((follow_up_host_now, db_now, open)) => {
            for row in follow_up::due(&open, db_now) {
                host.push(Escalation {
                    session_id: row.session_id().as_str().to_string(),
                    id: row.id().escalation_id(),
                    why: Why::FollowUp,
                    line: row.note().as_str().to_string(),
                    since_ms: Some(row.due_at().0),
                });
            }
            if let Some(at) = follow_up::next_due(&open, db_now) {
                let on_follow_up_host = |at: Timestamp| {
                    follow_up_host_now.saturating_add(at.0.saturating_sub(db_now.0))
                };
                soon(on_follow_up_host(at));
            }
            deferred_follow_up_sessions(&open, db_now)
        }
        Err(spawn_core::port::StoreError::Rejected(_)) => BTreeSet::new(),
        Err(error) => {
            lines.push(format!("dispatch: follow-ups: {error}"));
            BTreeSet::new()
        }
    }
}

/// Work stealing (objective 239), before the pass plans its deliveries:
/// unless `SPAWN_WORK_STEALING` is 0, each idle pool member takes one queued
/// task of a busy one ([`steal`]), each move or refusal said in `lines`;
/// after a move, and only a move, the pass reads its facts and work again
/// (a refused try changed nothing).
fn steal_first(
    store: &PostgresStore,
    waits: deliver::Waits,
    read: (Vec<Facts>, Work),
    lines: &mut Vec<String>,
) -> Result<(Vec<Facts>, Work), String> {
    if steal::enabled(crate::config::env_value(steal::ENV).as_deref())
        && steal::run(store, &read.1, lines)
    {
        return load(store, waits);
    }
    Ok(read)
}

fn cancel_stale_continue_nudges(
    store: &PostgresStore,
    work: &Work,
    rows: &[Facts],
    now: i64,
    lines: &mut Vec<String>,
) -> bool {
    let mut targets = Vec::new();
    for facts in rows
        .iter()
        .filter(|f| f.command_state == DispatchCommandState::Open && is_worker(f))
    {
        let cooldown = facts
            .last_liveness_recovery_ms
            .is_some_and(|at| now.saturating_sub(at) < worker::RECOVERY_COOLDOWN_MS);
        let left_delivered = work
            .tasks
            .iter()
            .filter(|t| t.session_id == facts.session_id)
            .max_by_key(|t| t.id)
            .is_some_and(|t| t.state != spawn_core::mission::TaskState::Delivered);
        let reason = if cooldown {
            "suppressed during liveness recovery cooldown"
        } else if left_delivered {
            "task left delivered state"
        } else {
            continue;
        };
        targets.push((facts.session_id.as_str(), reason));
    }
    if targets.is_empty() {
        return false;
    }
    let sessions: Vec<_> = targets.iter().map(|(id, _)| *id).collect();
    let mut grouped = store.dispatch_continues(&sessions).ok();
    let mut cancelled_any = false;
    for (session, reason) in targets {
        let ids = match &mut grouped {
            Some(rows) => rows.remove(session).unwrap_or_default(),
            None => match store.open_continue_commands(session) {
                Ok(ids) => ids,
                Err(err) => {
                    lines.push(format!("dispatch: open continues on {session}: {err}"));
                    continue;
                }
            },
        };
        for id in ids {
            match store.cancel_open_command(id, reason) {
                Ok(true) => {
                    cancelled_any = true;
                    lines.push(format!(
                        "dispatch: cancelled continue #{id} on {session}: {reason}"
                    ));
                }
                Ok(false) => {}
                Err(err) => lines.push(format!("dispatch: cancel continue #{id}: {err}")),
            }
        }
    }
    cancelled_any
}

fn apply_delivered_and_reissues(
    store: &PostgresStore,
    delivered: Vec<(i64, i64)>,
    reissues: Vec<deliver::Reissue>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    for (task, command) in delivered {
        store
            .task_delivered(task, command)
            .map_err(|error| error.to_string())?;
        lines.push(format!(
            "dispatch: task #{task} delivered (command {command})"
        ));
    }
    for reissue in reissues {
        // A refusal (the task moved on since the facts were read) costs this
        // pass nothing else: the next pass reads the task as it is.
        let attempts =
            serde_json::to_value(&reissue.attempts).map_err(|error| error.to_string())?;
        lines.push(match store.task_reissue(reissue.task, &attempts) {
            Ok(new) => format!(
                "dispatch: task #{} re-issued as task #{new}: its delivery never reached its \
                 worker ({} attempts, nothing typed)",
                reissue.task,
                reissue.attempts.len()
            ),
            Err(error) => format!("dispatch: re-issue of task #{}: {error}", reissue.task),
        });
    }
    Ok(())
}

/// Close follow-up ledger rows whose once-only digest has already been
/// delivered. The supervisor facts' `told` set is the all-time set of tags
/// on succeeded `spawn-dispatch` digest commands, so a tag present there
/// means the supervisor was told; the min command id that filed the tag is
/// bound to the row by [`PostgresStore::follow_up_told`].
///
/// This is the second phase of a crash-safe two-phase tell: the digest
/// command succeeding is phase one (its tag blocks any duplicate digest via
/// [`digest::told`]); this mark is phase two and frees the per-session
/// 32-open cap. A crash between the phases is repaired on the next pass, and
/// a failed digest command (`succeeded = false`) never enters the told set
/// and is retried. Every failure here is a logged warning: reconciliation
/// never returns an error and never aborts the pass.
///
/// Returns the `(host_now, db_now, open)` snapshot when `open_follow_ups()`
/// was read and no row was marked `told`, so `read_plan` can reuse it without
/// a second `open_follow_ups()` round trip.
fn reconcile_told_follow_ups(
    store: &PostgresStore,
    rows: &[Facts],
    lines: &mut Vec<String>,
) -> Option<PrefetchedFollowUps> {
    let supervisor = rows
        .iter()
        .find(|facts| facts.session_id == SUPERVISOR_SESSION)?;
    let told_tags = digest::told(Some(supervisor));
    if told_tags.is_empty() {
        return None;
    }
    // The told set also carries objective-order, stale-nudge and other tags.
    // Only a `follow-up-<digits>` tag can reconcile a ledger row, so skip the
    // open-ledger read entirely when none matches that shape: an idle
    // supervisor with unrelated tells costs no follow-up query (issue #440).
    if !told_tags.iter().any(|tag| is_follow_up_told_tag(tag)) {
        return None;
    }
    let host_now = now_ms();
    let (db_now, open) = match store.open_follow_ups() {
        Ok(fetched) => fetched,
        Err(spawn_core::port::StoreError::Rejected(_)) => return None,
        Err(error) => {
            lines.push(format!("dispatch: follow-ups: {error}"));
            return None;
        }
    };
    let mut matched: Vec<(String, follow_up::FollowUpId)> = Vec::new();
    for row in &open {
        let tag = format!("{} {}", row.session_id().as_str(), row.id().escalation_id());
        if told_tags.contains(&tag) {
            matched.push((tag, row.id()));
        }
    }
    if matched.is_empty() {
        return Some((host_now, db_now, open));
    }
    let tags: Vec<String> = matched.iter().map(|(tag, _)| tag.clone()).collect();
    let commands = match store.delivered_dispatch_commands(SUPERVISOR_SESSION, &tags) {
        Ok(commands) => commands,
        Err(error) => {
            lines.push(format!("dispatch: follow-up delivered commands: {error}"));
            return Some((host_now, db_now, open));
        }
    };
    let mut reconciled_any = false;
    for (tag, id) in matched {
        let Some(command_id) = commands.get(&tag).copied() else {
            // The told set and this map read the same succeeded-command
            // aggregate; a missing min id is a read inconsistency, and the
            // next pass reconciles again.
            continue;
        };
        match store.follow_up_told(id, command_id) {
            Ok(()) => {
                reconciled_any = true;
                lines.push(format!(
                    "dispatch: follow-up #{} marked told (command {})",
                    id.as_i64(),
                    command_id.0
                ));
            }
            Err(error) => lines.push(format!(
                "dispatch: follow-up #{} told mark: {error}",
                id.as_i64()
            )),
        }
    }
    (!reconciled_any).then_some((host_now, db_now, open))
}

/// Whether a supervisor told-tag names a follow-up row: the exact
/// `follow-up-<digits>` suffix produced by
/// [`spawn_core::follow_up::FollowUpId::escalation_id`], preceded by the
/// `"<session_id> "` tag prefix. The last marker is split so a session label
/// containing the same words cannot confuse the check; an empty or
/// non-digit id (`follow-up-`, `follow-up-abc`) is rejected.
fn is_follow_up_told_tag(tag: &str) -> bool {
    tag.rsplit_once(" follow-up-")
        .is_some_and(|(_, id)| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Run one dispatcher step against the store: collect reports from idle
/// workers under `root` (a draft is not taken: its worker is told instead,
/// [`deliver::collect_reports`]), then submit the plan ([`read_plan`]), with the
/// stalls past their `bounds` among its escalations ([`stall`]), without
/// its new executions while the disk is under its floor ([`crate::disk`]),
/// delivering with `waits` ([`deliver::Waits`]). Returns log lines, and when
/// the next step is due ([`Reading::due_ms`]).
#[cfg(test)]
pub(crate) fn step(
    store: &std::sync::Arc<PostgresStore>,
    supervised: bool,
    spawn: &str,
    root: Option<&Path>,
    disk: &crate::disk::Monitor,
    bounds: &Bounds,
    waits: deliver::Waits,
) -> Result<(Vec<String>, Option<i64>), String> {
    step_with_options(
        store, supervised, spawn, root, disk, bounds, waits, None, true,
    )
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn step_with_options(
    store: &std::sync::Arc<PostgresStore>,
    supervised: bool,
    spawn: &str,
    root: Option<&Path>,
    disk: &crate::disk::Monitor,
    bounds: &Bounds,
    waits: deliver::Waits,
    prefetched_work: Option<Work>,
    run_main_sync: bool,
) -> Result<(Vec<String>, Option<i64>), String> {
    let (mut rows, mut work) = load_with_work(store, waits, prefetched_work)?;
    // Where each worker's workspace is mounted: under the root, or in L1.
    let mounts = root.map(deliver::Mounts::of_host);
    let mut lines = mounts.as_ref().map_or_else(Vec::new, |mounts| {
        deliver::collect_reports(store, &work, &rows, mounts, now_ms())
    });
    if !lines.is_empty() {
        // Collecting a report changed a task's state.
        (rows, work) = load(store, waits)?;
    }
    // Work stealing (objective 239), before deliveries are planned.
    (rows, work) = steal_first(store, waits, (rows, work), &mut lines)?;
    // The context files of the contracted task each worker holds, for a
    // workspace a start or a resume mounted since the last pass (a task's
    // own order writes them right before it is sent: `run_orders`).
    if let Some(mounts) = &mounts {
        lines.extend(deliver::materialize_contexts(
            Some(store.as_ref()),
            &work,
            mounts,
        ));
    }
    // The agents' answers to their messages and the reports' answers to
    // their deliveries: changing no task and nothing this pass decides.
    lines.extend(crate::ack::answers(store, &rows, root, now_ms()));
    if cancel_stale_continue_nudges(store, &work, &rows, now_ms(), &mut lines) {
        (rows, work) = load(store, waits)?;
    }
    // The external-main poll's own 15 s cadence must NOT pin this step's
    // wake: on an idle fleet with watched sources that due used to fire the
    // whole ~33-query planning pass every poll (production `loop: slow pass
    // … dispatch 6403 ms` every 20 s against a 194 ms-RTT PG). The loop runs
    // the same sync as a cheap cadenced lap of its own (commands/loops.rs)
    // and passes `run_main_sync = false` here so it never runs twice per pass.
    if run_main_sync {
        digest::sync_external_main(store, "dispatch", &mut lines);
    }
    // Each contracted task's new checkpoint extends its leases, or drifts
    // the task that holds them exclusively ([`crate::drift::checkpoints`]).
    // Skip `drift_targets` when `work.tasks` (a strict superset of
    // `spawn_coord_task_open`) holds no contracted task.
    if root.is_some() && work.tasks.iter().any(|task| task.contract.is_some()) {
        let judged = crate::drift::checkpoints(store);
        lines.extend(judged.lines);
        if judged.extended {
            (rows, work) = load(store, waits)?;
            if let Some(mounts) = &mounts {
                lines.extend(deliver::materialize_contexts(
                    Some(store.as_ref()),
                    &work,
                    mounts,
                ));
            }
        }
    }
    // Reconcile follow-ups whose digest already succeeded before read_plan
    // reads the open ledger: closed rows are gone before the due items and
    // the next wake are computed, and the open cap is freed.
    let mut prefetched_follow_ups = reconcile_told_follow_ups(store, &rows, &mut lines);
    // Resident-written requests from `<workspace>/.spawn/follow-ups/`
    // (#419): collected after the reconciliation and before read_plan so a
    // row inserted this pass is read by the same pass's due sweep. The
    // collector reuses this pass's workspace mounts (root first, then the
    // D6 L1 root) and derives the session from the facts owning each
    // workspace; it settles or retries each file itself.
    if let Some(mounts) = &mounts {
        let collected = crate::follow_up_files::collect(store, &rows, mounts);
        if !collected.is_empty() {
            prefetched_follow_ups = None;
        }
        lines.extend(collected);
    }
    let Reading {
        rows,
        work,
        mut plan,
        lines: read,
        due_ms,
        drifts,
    } = read_plan_with_follow_ups(
        store,
        (rows, work),
        |now| disk.escalations(now),
        bounds,
        supervised,
        spawn,
        Some(&Charter::deployed(spawn)),
        prefetched_follow_ups,
    )?;
    lines.extend(read);
    if disk.below_floor() {
        let held = crate::disk::hold_new_executions(&mut plan.orders);
        if held > 0 {
            lines.push(format!(
                "dispatch: held {held} new execution(s): free disk is under SPAWN_DISK_FLOOR_GB"
            ));
        }
    }
    apply_delivered_and_reissues(store, plan.delivered, plan.reissues, &mut lines)?;
    let principal = Principal::new(DISPATCHER).map_err(|error| error.to_string())?;
    persist_accepted_worker_commits(store, root, &work, &mut lines);
    run_orders(
        store,
        &principal,
        mounts.as_ref(),
        &work,
        plan.orders,
        &mut lines,
    )?;
    // Drifts: a rebase merged and a refresh noted at the worker's idle
    // prompt; a replan is already among the digest's items ([`drift`]).
    drift::react(store, root, &rows, &drifts, &principal, &mut lines);
    // A `recovered` disk record stops being a digest item after its day
    // without a record of its own: that moment is a time this step waits for.
    let at = now_ms();
    let due_ms = match disk.due_in(at) {
        Some(left) if left > 0 => Some(due_ms.map_or(at.saturating_add(left), |due| {
            due.min(at.saturating_add(left))
        })),
        _ => due_ms,
    };
    // NB: the external-main poll cadence is deliberately NOT merged into
    // `due_ms` (see the sync_external_main call above): it is a cheap loop
    // lap with its own timer, and letting it wake this planner made the idle
    // dispatch pass run its full serial read set every poll.
    Ok((lines, due_ms))
}

fn run_orders(
    store: &std::sync::Arc<PostgresStore>,
    principal: &Principal,
    mounts: Option<&deliver::Mounts>,
    work: &Work,
    orders: Vec<Order>,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let root = mounts.map(deliver::Mounts::root);
    for mut order in orders {
        // Where the steps below start appending to the order's text.
        let own_text = deliver::text_len(&order.action);
        // A cancelled task's work is set aside before its resident is told
        // ([`crate::set_aside`]); a set-aside that fails holds the notice,
        // and so the resident's next task, until a later pass.
        if let Some(task) = deliver::notice_task(&order.key) {
            match set_aside_before(store, root, work, task, &mut order) {
                Ok(line) => lines.extend(line),
                Err(error) => {
                    lines.push(format!("deliver: {error}"));
                    continue;
                }
            }
        }
        // A re-assigned objective's ephemeral task starts from the work
        // its predecessor left, with main merged in ([`fork_before`]); a
        // fork that fails holds the Start until a later pass, so the task
        // never starts from main over work it should continue.
        if let Some(root) = root {
            match fork_before(store, root, &mut order) {
                Ok(line) => lines.extend(line),
                Err(error) => {
                    lines.push(format!("deliver: {error}; tried again next pass"));
                    continue;
                }
            }
        }
        // A task delivered here to an agent that ran work on a node first
        // takes that work into its branch here ([`reconcile_before`]); one
        // that cannot yet waits for a later pass.
        let mut expected_remote_gen = None;
        if let Some(root) = root {
            match reconcile_before(store, root, &order) {
                Ok((line, expected)) => {
                    lines.extend(line);
                    expected_remote_gen = expected;
                }
                Err(held) => {
                    lines.push(held);
                    continue;
                }
            }
        }
        // A task typed into a live worker starts from the source's main:
        // merged into its idle workspace first, and the brief says what the
        // merge did ([`crate::main_merge`]). A worker found busy at the
        // merge gets nothing this pass: the delivery is tried again on the
        // next, by the same rules.
        if let Some(root) = root {
            match merge_main_before(store, root, &mut order) {
                Ok(line) => lines.extend(line),
                Err(held) => {
                    lines.push(held);
                    continue;
                }
            }
        }
        if !prepare_context(store, work, mounts, &mut order, own_text, lines) {
            continue;
        }
        let line = format!("dispatch: {} -> {}", order.key, order.session_id);
        let delivers = deliver::delivered_task(&order.key).is_some();
        let admitted = match crate::admission::admit_local_order(store, work, &order) {
            Ok(admitted) => admitted,
            Err(blocked) => {
                lines.push(format!("{line}: {blocked}"));
                continue;
            }
        };
        // Before the command exists, so the worker's report for it comes
        // after the mark (the mark decides which report is new).
        if let Some(mounts) = mounts
            && let Err(error) = deliver::mark_delivery(mounts, &order)
        {
            lines.push(format!("deliver: {error}"));
        }
        let key_for_receipt = order.key.clone();
        let submitted = if let Some(adm) = &admitted {
            match crate::admission::execute_outbound_guarded(store, adm, |_| {
                let sent = submit(store, principal, order, expected_remote_gen)?;
                Ok(crate::admission::OutboundOutcome::fence_completed(
                    sent,
                    sent,
                    &key_for_receipt,
                ))
            }) {
                Ok(sent) => sent,
                Err(blocked) => {
                    lines.push(format!("{line}: {blocked}"));
                    continue;
                }
            }
        } else {
            submit(store, principal, order, expected_remote_gen)?
        };
        if submitted {
            lines.push(line);
        } else if delivers {
            lines.push(format!(
                "{line}: not sent, the task no longer waits for a delivery here"
            ));
        } else {
            lines.push(format!(
                "{line}: not sent, the session holds a task delivered to a node"
            ));
        }
    }
    Ok(())
}

/// A contracted task's context written where its worker's workspace is
/// mounted (`mounts`), right before `order`'s text goes, and its text kept
/// within the stub's bound with what the steps before added from byte
/// `own_text` on (`deliver::prepare`). Whether the order goes: a context
/// that cannot be written, or a typed task whose worker is mounted
/// nowhere, holds it until a later pass, said in `lines`.
fn prepare_context(
    store: &PostgresStore,
    work: &Work,
    mounts: Option<&deliver::Mounts>,
    order: &mut Order,
    own_text: usize,
    lines: &mut Vec<String>,
) -> bool {
    let mount = mounts.map_or(deliver::Mount::Unknown, |mounts| {
        mounts.mount(&order.agent_id)
    });
    let context = || {
        mounts.map_or_else(
            || Err("no workspace root".to_string()),
            |mounts| deliver::context_store(mounts.root()),
        )
    };
    match deliver::prepare(
        Some(store),
        work,
        order.task,
        &mut order.action,
        own_text,
        &mount,
        context,
    ) {
        Ok(line) => {
            lines.extend(line);
            true
        }
        Err(error) => {
            lines.push(format!(
                "deliver: {} waits: its task's context is not written ({error}); tried again \
                 next pass",
                order.key
            ));
            false
        }
    }
}

type PinnedTaskKey = (Option<std::path::PathBuf>, std::path::PathBuf, i64);
type PinnedTaskCache = std::sync::Mutex<std::collections::HashSet<PinnedTaskKey>>;

fn pinned_accepted_tasks_cache() -> &'static PinnedTaskCache {
    static CACHE: std::sync::OnceLock<PinnedTaskCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

fn mark_pinned_accepted_task(cache: &PinnedTaskCache, key: PinnedTaskKey) {
    let mut guard = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.len() >= 4096 {
        guard.clear();
    }
    guard.insert(key);
}

fn persist_accepted_worker_commits(
    store: &PostgresStore,
    root: Option<&Path>,
    work: &Work,
    lines: &mut Vec<String>,
) {
    let Some(root) = root else {
        return;
    };
    let default_repo = crate::config::env_value("SPAWN_GIT_REPO").map(std::path::PathBuf::from);
    let cache = pinned_accepted_tasks_cache();
    for task in work
        .tasks
        .iter()
        .filter(|task| task.state == spawn_core::mission::TaskState::Accepted)
    {
        let key = (default_repo.clone(), root.to_path_buf(), task.id);
        if cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&key)
        {
            continue;
        }
        if crate::sources::task_worker_head_pinned(
            store,
            default_repo.as_deref(),
            root,
            &task.agent_id,
            task.id,
            "accepted",
        ) {
            mark_pinned_accepted_task(cache, key);
            continue;
        }
        match crate::sources::persist_task_worker_commits(
            store,
            default_repo.as_deref(),
            root,
            &task.agent_id,
            task.id,
            "accepted",
        ) {
            Ok(Some(sha)) => {
                mark_pinned_accepted_task(cache, key);
                lines.push(format!(
                    "dispatch: task #{} preserved accepted worker HEAD {sha}",
                    task.id
                ));
            }
            Ok(None) => {}
            Err(error) => lines.push(format!(
                "dispatch: task #{} worker HEAD preserve: {error}",
                task.id
            )),
        }
    }
}

/// Set aside the work of the cancelled task `task` before `order`, its
/// notice, is sent, and add to the notice where the work went, whether the
/// notice resumes the resident or is typed into it. Without a workspace
/// root there is no branch here to set aside: the notice goes as it is.
/// Returns a log line when the set-aside did something.
///
/// A notice typed into a resident whose engine runs (GitHub #76) goes only
/// while the resident is idle, asked again on the facts read now
/// ([`crate::main_merge::ready_to_merge`], what a merge of main before a
/// typed delivery waits for), under the branch's lock before its work is
/// set aside ([`crate::set_aside::set_aside_when`]). A resident found busy
/// keeps its workspace as it is and gets nothing this pass: the error holds
/// the notice for a later one, so a notice a busy pane would refuse is
/// never recorded, which would count as told.
pub(crate) fn set_aside_before(
    store: &std::sync::Arc<PostgresStore>,
    root: Option<&Path>,
    work: &Work,
    task: i64,
    order: &mut Order,
) -> Result<Option<String>, String> {
    let Some(cancelled) = work.cancelled.iter().find(|cancelled| cancelled.id == task) else {
        return Err(format!(
            "task #{task}'s cancel notice: the task is not a cancelled delivery"
        ));
    };
    let typed = matches!(order.action, CommandAction::Input { .. });
    let session = order.session_id.clone();
    let ready = || {
        if typed {
            crate::main_merge::ready_to_merge(store, &session)
        } else {
            Ok(())
        }
    };
    let Some(root) = root else {
        ready().map_err(|why| crate::set_aside::waits(task, &why))?;
        return Ok(None);
    };
    let done = crate::set_aside::set_aside_when(store, root, cancelled, &ready)?;
    let note = crate::set_aside::note(task, &done);
    if let CommandAction::Resume {
        prompt: Some(text), ..
    }
    | CommandAction::Input { text, .. } = &mut order.action
        && !note.is_empty()
    {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    Ok(match done {
        crate::set_aside::Done::SetAside { commit, kept } if cancelled.set_aside.is_none() => {
            Some(format!(
                "deliver: task #{task} cancelled: its work set aside in {kept}, the branch at {commit}"
            ))
        }
        _ => None,
    })
}

/// How long the dispatcher holds a Start whose fork keeps failing, from
/// its first failure's record, before it starts the task without the fork:
/// `SPAWN_FORK_GIVE_UP_SECS`, a whole number of seconds from 1 up (300,
/// under the delivery stall's 600); anything else is the default.
pub(crate) fn fork_give_up_ms(text: Option<&str>) -> i64 {
    const DEFAULT: i64 = 300;
    text.and_then(|text| text.trim().parse::<i64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT)
        .saturating_mul(1_000)
}

/// Fork the branch of the ephemeral objective task `order` starts from
/// the work its objective's earlier task left without landing, with main
/// merged in ([`crate::main_merge::fork_from_prior`]), and add to the
/// Start's prompt what it starts from and what the merge did. Nothing for
/// any other order, or a task with no such predecessor, or whose
/// predecessor's checkpoint holds no change of its own (its branch forks
/// from main at the Start, as before). Returns a log line when it forked.
///
/// A fork that fails holds the Start, so the task does not start from
/// main over work it should continue; its first failure is recorded
/// (`task.fork_failed`, once per task), and once that record is
/// [`fork_give_up_ms`] old the Start goes without the fork, its prompt
/// saying so ([`crate::main_merge::fork_failed_note`]): a fork that can
/// never succeed does not hold the task's slot for ever (rev-e on a114a9e).
pub(crate) fn fork_before(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    order: &mut Order,
) -> Result<Option<String>, String> {
    let give_up = fork_give_up_ms(crate::config::env_value("SPAWN_FORK_GIVE_UP_SECS").as_deref());
    fork_before_within(store, root, order, give_up)
}

/// [`fork_before`], giving up on a failing fork `give_up_ms` after its
/// first failure.
pub(crate) fn fork_before_within(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    order: &mut Order,
    give_up_ms: i64,
) -> Result<Option<String>, String> {
    use crate::main_merge::Fork;
    use std::fmt::Write as _;
    let CommandAction::Start { prompt, from, .. } = &mut order.action else {
        return Ok(None);
    };
    let Some(task) = order.task else {
        return Ok(None);
    };
    let prior: Option<crate::main_merge::PriorWork> = serde_json::from_value(
        store
            .objective_fork(task)
            .map_err(|error| format!("task #{task}'s earlier work: {error}"))?,
    )
    .map_err(|error| format!("task #{task}'s earlier work: {error}"))?;
    let Some(prior) = prior else {
        return Ok(None);
    };
    match crate::main_merge::fork_from_prior(
        store,
        root,
        &order.agent_id,
        &order.session_id,
        &prior,
    ) {
        Ok(Fork::Forked(merge)) => {
            prompt.push_str("\n\n");
            prompt.push_str(&crate::main_merge::fork_note(&prior, &merge));
            Ok(Some(format!(
                "deliver: task #{task} starts from task #{}'s work {}: main {merge:?}",
                prior.task, prior.commit
            )))
        }
        Ok(Fork::NoWork) => {
            prompt.push_str("\n\n");
            let _ = write!(
                prompt,
                "Task #{}'s last checkpoint (commit {}) holds nothing the source's main lacks: \
                 its work is already in main, and your workspace starts from main.",
                prior.task, prior.commit
            );
            Ok(Some(format!(
                "deliver: task #{task}: task #{}'s checkpoint {} holds nothing main lacks; it \
                 starts from main",
                prior.task, prior.commit
            )))
        }
        // A reassigned task of a mission without a source: its branch is
        // made by the Bridge, at the old worker's last checkpoint.
        Ok(Fork::NoSource) if prior.reassign => {
            *from = Some(prior.commit.clone());
            prompt.push_str("\n\n");
            prompt.push_str(&crate::main_merge::reassign_note(&prior));
            Ok(Some(format!(
                "deliver: task #{task} starts from task #{}'s last checkpoint {}",
                prior.task, prior.commit
            )))
        }
        Ok(Fork::NoSource) => Ok(None),
        // From before a history rewrite (objective 177): refused once on
        // the record, and the task starts from main.
        Ok(Fork::Refused(reason)) => {
            crate::rewrite_guard::refused(store, "fork", task, &prior.commit, &reason)?;
            prompt.push_str("\n\n");
            let _ = write!(
                prompt,
                "Task #{}'s last checkpoint (commit {}) is not continued: {reason}. Your \
                 workspace starts from main.",
                prior.task, prior.commit
            );
            Ok(Some(format!(
                "deliver: task #{task}: task #{}'s checkpoint {} is refused ({reason}); it \
                 starts from main",
                prior.task, prior.commit
            )))
        }
        Err(error) => {
            let age = store
                .task_fork_failed(task, prior.task, &prior.commit, &error)
                .map_err(|failure| format!("{error}; and its record: {failure}"))?;
            match age {
                Some(age) if age >= give_up_ms => {
                    let head = crate::main_merge::branch_head(store, root, &order.agent_id);
                    prompt.push_str("\n\n");
                    prompt.push_str(&crate::main_merge::fork_failed_note(
                        &prior,
                        &error,
                        head.as_deref(),
                    ));
                    Ok(Some(format!(
                        "deliver: task #{task} starts without task #{}'s work after its fork \
                         failed for {} s: {error}",
                        prior.task,
                        age / 1_000
                    )))
                }
                _ => Err(format!(
                    "task #{task}'s Start waits: its fork from task #{}'s work failed: {error}",
                    prior.task
                )),
            }
        }
    }
}

/// What a task's delivery here (a start, a resume or a typed task) was
/// planned against: the line the reconciliation logged, if any, and the
/// generation of the agent's work returned from a node it read first
/// ([`reconcile_before`]), which the delivery's submit is fenced on.
type Reconciled = (Option<String>, Option<i64>);

/// Before a task is delivered here (a start, a resume or a typed task) to
/// an agent that ran work on a node (AR-5C), its branch here, and its
/// mounted workspace, take the work collected onto the source's
/// `spawn/<agent>` ([`crate::main_merge::reconcile_remote_work`]): a local
/// checkpoint on the older head would fork the collected work. The
/// generation of the agent's returned work
/// ([`PostgresStore::agent_remote_return_head`]: its generation and the
/// commit it names) is read first, and the submit is fenced on it
/// ([`submit`]): a return recorded after this read sends the delivery to a
/// later pass, which brings the branch up first. The branch must hold that
/// commit once reconciled, or the delivery waits (fail closed).
/// An agent that never had work on a node is not reconciled. An error (the
/// log line) when the delivery waits for a later pass.
fn reconcile_before(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    order: &Order,
) -> Result<Reconciled, String> {
    let Some(task) = deliver::delivered_task(&order.key) else {
        return Ok((None, None));
    };
    let agent = order.agent_id.as_str();
    let held = |why: &str| format!("deliver: task #{task} waits: {why}; tried again next pass");
    let returned = store
        .agent_remote_return_head(agent)
        .map_err(|error| held(&format!("{agent}'s work returned from a node: {error}")))?;
    let observed = returned.as_ref().map_or(0, |(generation, _)| *generation);
    let ran = returned.is_some()
        || store
            .agent_ran_remote_work(agent)
            .map_err(|error| held(&format!("whether {agent} ran work on a node: {error}")))?;
    if !ran {
        return Ok((None, Some(observed)));
    }
    let commit = returned.as_ref().map(|(_, commit)| commit.as_str());
    match crate::main_merge::reconcile_remote_work(store, root, agent, &order.session_id, commit) {
        Ok(true) => Ok((
            Some(format!(
                "deliver: task #{task}: {agent}'s branch here takes its work collected from a node"
            )),
            Some(observed),
        )),
        Ok(false) => Ok((None, Some(observed))),
        Err(error) => Err(held(&error)),
    }
}

/// Merge main into the workspace of the live worker `order` types a task
/// into, and add what the merge did to the typed text. A start or resume
/// mounts its workspace later; the Bridge merges main then, when it merges
/// cleanly. Returns a log line when the merge did something, and an error
/// (the log line) when the order must not be sent this pass: the worker was
/// not idle when the merge looked again ([`crate::main_merge::Merge::Busy`]).
pub(crate) fn merge_main_before(
    store: &std::sync::Arc<PostgresStore>,
    root: &Path,
    order: &mut Order,
) -> Result<Option<String>, String> {
    let CommandAction::Input { text, .. } = &mut order.action else {
        return Ok(None);
    };
    let Some(task) = order.task else {
        return Ok(None);
    };
    let merge = crate::main_merge::merge_main(store, root, &order.agent_id, &order.session_id);
    if let crate::main_merge::Merge::Busy(why) = &merge {
        return Err(format!(
            "deliver: task #{task} waits: main is not merged into its workspace while {why}; \
             tried again next pass"
        ));
    }
    // What earlier merges changed and no typed delivery told yet, from
    // their records: this attempt's merge may find main already in.
    let untold = store
        .untold_merges(&order.session_id)
        .map_err(|error| eprintln!("deliver: untold merges of {}: {error}", order.session_id))
        .unwrap_or_default();
    if let Some(note) = crate::main_merge::delivery_note(&merge, &untold) {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    Ok(match merge {
        crate::main_merge::Merge::Current | crate::main_merge::Merge::NotMounted => None,
        other => Some(format!(
            "deliver: task #{task}: main into its workspace: {other:?}"
        )),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{
        BridgeWatch, DispatchCommandState, Facts, Sent, decide, decide_with, decide_with_deferred,
        deferred_follow_up_sessions, idle_drain_wake_ms, job_items, step,
    };
    use crate::deliver::{PausedMission, Work};
    use spawn_core::command::CommandAction;
    use spawn_core::event::{ModelProfile, SessionSeq};
    use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
    use spawn_core::time::Timestamp;
    use std::collections::BTreeSet;

    const NOW: i64 = 10_000_000;

    fn judged(state: SemanticState, confidence: f64) -> Observation {
        let mut obs = Observation::basic(
            state,
            None,
            SessionSeq(9),
            Confidence::new(confidence).unwrap(),
            "jev",
        );
        obs.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        obs.needs_human = Some(0.05);
        obs.stuck = Some(0.1);
        obs
    }

    fn worker(obs: Observation) -> Facts {
        Facts {
            session_id: "session_worker_a".into(),
            agent_id: "agent_worker_a".into(),
            live: true,
            execution_id: Some("exec_5".into()),
            watch: BridgeWatch::Watched,
            end_cause: None,
            observation: Some(obs),
            observation_event_id: Some(100),
            observation_at_ms: Some(NOW - 1_000),
            evidence_seq: Some(9),
            episode: Some(7),
            stops: Vec::new(),
            command_state: DispatchCommandState::Idle,
            dispatched: Vec::new(),
            told: BTreeSet::new(),
            last_delivery: None,
            model: ModelProfile::Default,
            resumed_young: 0,
            failed_resume: None,
            turn_ended: true,
            turn_seq: None,
            checkpoint: None,
            charter: None,
            jobs: Vec::new(),
            recovered: None,
            engine: None,
            model_label: None,
            last_liveness_recovery_ms: None,
        }
    }

    #[test]
    fn dispatch_delivery_retry_idempotence_and_worker_state_contract() {
        let mut res = worker(judged(SemanticState::Blocked, 0.9));
        res.session_id = "session_resident_core".into();
        res.agent_id = "agent_resident_core".into();
        res.dispatched = vec![
            Sent {
                id: Some(30),
                key: "deliver-24-0".into(),
                created_at_ms: NOW - 600_001,
                finished_at_ms: Some(NOW - 600_000),
                succeeded: Some(true),
                error: None,
            },
            Sent {
                id: Some(31),
                key: "deliver-25-0".into(),
                created_at_ms: NOW - 10_001,
                finished_at_ms: Some(NOW - 10_000),
                succeeded: Some(false),
                error: Some("pane state Busy does not accept input".into()),
            },
        ];
        res.last_delivery = Some("deliver-24-0".into());
        let mk_row = |id: i64, st: &str| {
            serde_json::json!({
                "id": id, "mission_id": 1, "kind": "resident", "agent_id": "agent_resident_core",
                "session_id": "session_resident_core", "brief": format!("b {id}"), "state": st,
                "revisions": 0, "mission_text": "m", "resident": "core", "charter": "c",
            })
        };
        let work = Work {
            tasks: serde_json::from_value(serde_json::json!([
                mk_row(24, "accepted"),
                mk_row(25, "assigned")
            ]))
            .unwrap(),
            pauses: Vec::<PausedMission>::new(),
            ..Work::default()
        };
        let p1 = decide_with(&[res.clone()], &work, &[], false, NOW, "spawn");
        let p2 = decide_with(&[res], &work, &[], false, NOW, "spawn");
        assert_eq!(p1, p2);
        assert_eq!(
            (
                p1.orders.len(),
                p1.orders[0].key.as_str(),
                p1.orders[0].task
            ),
            (1, "deliver-25-0-retry-1", Some(25))
        );
        assert!(matches!(p1.orders[0].action, CommandAction::Input { .. }));
        assert!(p1.pending.is_empty());

        let blocked = worker(judged(SemanticState::Blocked, 0.9));
        assert!(blocked.turn_stopped_idle() && !blocked.idle_at_prompt());
        let mut running = judged(SemanticState::Working, 0.9);
        running.ambiguity = None;
        assert!(!worker(running).turn_stopped_idle());

        let empty = decide(std::slice::from_ref(&blocked), false, NOW, "spawn");
        assert!(empty.orders.is_empty());
        assert!(deferred_follow_up_sessions(&[], Timestamp(NOW)).is_empty());
        let def_plan = decide_with_deferred(
            std::slice::from_ref(&blocked),
            &Work::default(),
            &[],
            false,
            NOW,
            "spawn",
            &BTreeSet::new(),
        );
        assert!(job_items(&[blocked], 60_000).is_empty());
        let _ = idle_drain_wake_ms(
            &def_plan,
            &[],
            &Work::default(),
            &BTreeSet::new(),
            false,
            "spawn",
            NOW,
        );
    }

    #[test]
    fn dispatch_step_batched_sql_runs_cleanly_against_postgres() {
        let schema = spawn_postgres::testing::TestSchema::new("dispatch_step_s2a");
        let store = std::sync::Arc::new(schema.store());
        let disk = crate::disk::Monitor::new(None);
        let (bounds, _) = super::Bounds::from_env();
        let (waits, _) = crate::deliver::Waits::from_env();
        let (lines, _due) = step(&store, false, "spawn", None, &disk, &bounds, waits).unwrap();
        assert!(lines.is_empty());
    }
}
