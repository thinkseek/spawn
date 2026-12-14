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
        BridgeWatch, DispatchCommandState, Escalation, Facts, FailedResume, Order,
        SUPERVISOR_SESSION, Sent, Why, decide, decide_with, decide_with_deferred,
        deferred_follow_up_sessions, idle_drain_wake_ms,
    };
    use crate::deliver::Work;
    use spawn_core::command::CommandAction;
    use spawn_core::event::{ModelProfile, SessionSeq};
    use spawn_core::follow_up;
    use spawn_core::id::SessionId;
    use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
    use spawn_core::time::Timestamp;
    use std::collections::BTreeSet;

    const NOW: i64 = 10_000_000;

    fn judged(state: SemanticState, confidence: f64) -> Observation {
        let mut observation = Observation::basic(
            state,
            None,
            SessionSeq(9),
            Confidence::new(confidence).expect("valid"),
            "jev",
        );
        observation.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        observation.needs_human = Some(0.05);
        observation.stuck = Some(0.1);
        observation
    }

    fn worker(observation: Observation) -> Facts {
        Facts {
            session_id: "session_worker_a".to_string(),
            agent_id: "agent_worker_a".to_string(),
            live: true,
            execution_id: Some("exec_5".to_string()),
            watch: BridgeWatch::Watched,
            end_cause: None,
            observation: Some(observation),
            observation_event_id: Some(100),
            observation_at_ms: Some(NOW - 1_000),
            evidence_seq: Some(9),
            episode: Some(7),
            stops: Vec::new(),
            command_state: DispatchCommandState::Idle,
            dispatched: Vec::new(),
            told: std::collections::BTreeSet::new(),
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

    /// The whole pass for the live sequence of task 25 (a resident's
    /// delivery refused by a pane still busy at its turn's end, then the
    /// idle worker judged BLOCKED): the plan holds the retry that delivers
    /// task 25, and the worker is not escalated as blocked or idle meanwhile,
    /// since it is between tasks the mission layer manages.
    #[test]
    fn a_refused_delivery_is_retried_by_the_whole_pass_to_a_blocked_idle_worker() {
        let mut resident = worker(judged(SemanticState::Blocked, 0.9));
        resident.session_id = "session_resident_core".to_string();
        resident.agent_id = "agent_resident_core".to_string();
        let sent = |id: i64, key: &str, finished: i64, error: Option<&str>| Sent {
            id: Some(id),
            key: key.to_string(),
            created_at_ms: finished - 1,
            finished_at_ms: Some(finished),
            succeeded: Some(error.is_none()),
            error: error.map(str::to_string),
        };
        resident.dispatched = vec![
            sent(30, "deliver-24-0", NOW - 600_000, None),
            sent(
                31,
                "deliver-25-0",
                NOW - 10_000,
                Some("pane state Busy does not accept input"),
            ),
        ];
        resident.last_delivery = Some("deliver-24-0".to_string());
        let row = |id: i64, state: &str| {
            serde_json::json!({
                "id": id, "mission_id": 1, "kind": "resident",
                "agent_id": "agent_resident_core", "session_id": "session_resident_core",
                "brief": format!("brief {id}"), "state": state, "revisions": 0,
                "mission_text": "m", "resident": "core", "charter": "c",
            })
        };
        let work = Work {
            tasks: serde_json::from_value(serde_json::json!([
                row(24, "accepted"),
                row(25, "assigned")
            ]))
            .expect("task rows"),
            ..Work::default()
        };
        let plan = decide_with(&[resident], &work, &[], false, NOW, "spawn");
        assert!(plan.delivered.is_empty());
        assert_eq!(plan.orders.len(), 1, "{:?}", plan.orders);
        assert_eq!(plan.orders[0].key, "deliver-25-0-retry-1");
        assert_eq!(plan.orders[0].task, Some(25));
        assert!(matches!(plan.orders[0].action, CommandAction::Input { .. }));
        assert!(plan.pending.is_empty(), "{:?}", plan.pending);
    }

    /// Nothing a step decides depends on how often it ran: given the same
    /// records and the same clock, a pass over them makes the same plan — the
    /// same orders under the same idempotency keys — whether the step ran on
    /// every pass or only on the one that saw them first. A re-submission of
    /// the same key writes nothing (`spawn_submit`'s `on conflict do
    /// nothing`), so the two schedules order the same work.
    #[test]
    fn the_same_facts_make_the_same_plan_however_often_the_step_ran() {
        let mut resident = worker(judged(SemanticState::Waiting, 0.9));
        resident.session_id = "session_resident_core".to_string();
        resident.agent_id = "agent_resident_core".to_string();
        resident.dispatched = vec![Sent {
            id: Some(31),
            key: "deliver-25-0".to_string(),
            created_at_ms: NOW - 10_001,
            finished_at_ms: Some(NOW - 10_000),
            succeeded: Some(false),
            error: Some("pane state Busy does not accept input".to_string()),
        }];
        let work = Work {
            tasks: serde_json::from_value(serde_json::json!([{
                "id": 25, "mission_id": 1, "kind": "resident",
                "agent_id": "agent_resident_core", "session_id": "session_resident_core",
                "brief": "brief 25", "state": "assigned", "revisions": 0,
                "mission_text": "m", "resident": "core", "charter": "c",
            }]))
            .expect("task rows"),
            ..Work::default()
        };
        // The record is 10 s old: its not-ready wait (5 s) is over, so this
        // pass retries it. Run the step again on the same records and the
        // same clock: the same key, the same plan.
        let first = decide_with(&[resident.clone()], &work, &[], false, NOW, "spawn");
        let second = decide_with(&[resident], &work, &[], false, NOW, "spawn");
        assert_eq!(first, second, "the same records make the same plan");
        assert_eq!(first.orders.len(), 1, "{:?}", first.orders);
        assert_eq!(first.orders[0].key, "deliver-25-0-retry-1");
    }

    /// The digest `order` reached the supervisor: the tags it filed are
    /// told, as the dispatcher's facts read them back.
    fn delivered(supervisor: &mut Facts, order: &super::Order) {
        let CommandAction::Input { tags, .. } = &order.action else {
            panic!("a digest is typed input");
        };
        supervisor.told.extend(tags.iter().cloned());
    }

    #[test]
    fn a_blocked_worker_at_its_prompt_has_its_report_collected_but_gets_no_new_work() {
        let blocked = worker(judged(SemanticState::Blocked, 0.9));
        assert!(blocked.turn_stopped_idle(), "its report is collected");
        assert!(!blocked.idle_at_prompt(), "but nothing new is delivered");
        let mut running = judged(SemanticState::Working, 0.9);
        running.ambiguity = None;
        assert!(
            !worker(running).turn_stopped_idle(),
            "a running turn is not idle"
        );
    }

    fn idle_supervisor() -> Facts {
        let mut observation = judged(SemanticState::Waiting, 0.9);
        observation.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        Facts {
            session_id: "session_supervisor".to_string(),
            agent_id: "agent_supervisor".to_string(),
            live: true,
            execution_id: Some("exec_2".to_string()),
            watch: BridgeWatch::Watched,
            end_cause: None,
            observation: Some(observation),
            observation_event_id: Some(50),
            observation_at_ms: Some(NOW - 5_000),
            evidence_seq: Some(9),
            episode: Some(1),
            stops: Vec::new(),
            command_state: DispatchCommandState::Idle,
            dispatched: Vec::new(),
            told: std::collections::BTreeSet::new(),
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

    fn nudge_sent(finished_at_ms: i64) -> Sent {
        Sent {
            id: None,
            key: "dispatch-nudge-session_worker_a-7".to_string(),
            created_at_ms: finished_at_ms - 500,
            finished_at_ms: Some(finished_at_ms),
            succeeded: Some(true),
            error: None,
        }
    }

    #[test]
    fn a_confident_idle_worker_gets_one_continue() {
        let plan = decide(
            &[worker(judged(SemanticState::Waiting, 0.9))],
            false,
            NOW,
            "spawn",
        );
        assert_eq!(plan.orders.len(), 1);
        assert_eq!(plan.orders[0].key, "dispatch-nudge-session_worker_a-7");
        assert_eq!(
            plan.orders[0].action,
            CommandAction::Input {
                text: "continue".to_string(),
                tags: Vec::new(),
            }
        );
        assert!(plan.pending.is_empty());
    }

    /// AR-5C: a worker whose task went to a node does none of it here, so
    /// its session here is between tasks: not nudged, not escalated. The
    /// same worker doing the task here is nudged.
    #[test]
    fn a_worker_whose_task_went_to_a_node_is_not_nudged_here() {
        let tasks = |remote_job: Option<&str>| Work {
            tasks: serde_json::from_value(serde_json::json!([{
                "id": 31, "mission_id": 1, "kind": "ephemeral",
                "agent_id": "agent_worker_a", "session_id": "session_worker_a",
                "brief": "brief 31", "state": "delivered", "revisions": 0,
                "mission_text": "m", "remote_job": remote_job,
            }]))
            .expect("task rows"),
            ..Work::default()
        };
        let idle = worker(judged(SemanticState::Waiting, 0.9));
        let here = decide_with(
            std::slice::from_ref(&idle),
            &tasks(None),
            &[],
            false,
            NOW,
            "spawn",
        );
        assert!(
            here.orders
                .iter()
                .any(|order| order.key == "dispatch-nudge-session_worker_a-7"),
            "{:?}",
            here.orders
        );
        let remote = tasks(Some("agent-0123456789ab-k3x9q2ma"));
        assert!(remote.in_flight().is_empty());
        let there = decide_with(
            std::slice::from_ref(&idle),
            &remote,
            &[],
            false,
            NOW,
            "spawn",
        );
        assert!(
            !there
                .orders
                .iter()
                .any(|order| order.session_id == "session_worker_a"),
            "{:?}",
            there.orders
        );
        assert!(there.pending.is_empty(), "{:?}", there.pending);
    }

    #[test]
    fn a_judgement_older_than_the_latest_fact_is_not_acted_on() {
        // Live case: the ready screen before the prompt was judged idle, and
        // the prompt had already arrived when the dispatcher looked.
        let mut stale = worker(judged(SemanticState::Waiting, 0.9));
        stale.evidence_seq = Some(10);
        let plan = decide(&[stale], false, NOW, "spawn");
        assert_eq!(plan, super::Plan::default());
    }

    #[test]
    fn an_unsure_or_human_needing_worker_is_not_nudged() {
        let unsure = worker(judged(SemanticState::Waiting, 0.6));
        assert!(decide(&[unsure], false, NOW, "spawn").orders.is_empty());
        let mut asking = judged(SemanticState::Waiting, 0.9);
        asking.needs_human = Some(0.4);
        assert!(
            decide(&[worker(asking)], false, NOW, "spawn")
                .orders
                .is_empty()
        );
        let mut rules = judged(SemanticState::Waiting, 1.0);
        rules.judge = "rules".to_string();
        assert!(
            decide(&[worker(rules)], false, NOW, "spawn")
                .orders
                .is_empty()
        );
    }

    #[test]
    fn a_nudge_that_did_not_help_escalates_instead_of_repeating() {
        let mut facts = worker(judged(SemanticState::Waiting, 0.9));
        facts.dispatched.push(nudge_sent(NOW - 5_000));
        let plan = decide(&[facts], false, NOW, "spawn");
        assert!(plan.orders.is_empty(), "no second nudge in one episode");
        assert_eq!(plan.pending.len(), 1);
        assert_eq!(plan.pending[0].why, Why::NudgeFailed);
    }

    #[test]
    fn the_judgement_from_before_the_nudge_landed_waits() {
        let mut facts = worker(judged(SemanticState::Waiting, 0.9));
        facts.dispatched.push(nudge_sent(NOW));
        let plan = decide(&[facts], false, NOW, "spawn");
        assert!(plan.orders.is_empty());
        assert!(plan.pending.is_empty());
    }

    #[test]
    fn a_blocked_worker_reaches_an_idle_supervisor_once() {
        let mut blocked = judged(SemanticState::Blocked, 0.8);
        blocked.needs_human = Some(0.9);
        blocked.attention = true;
        let rows = [worker(blocked), idle_supervisor()];
        let plan = decide(&rows, true, NOW, "spawn");
        assert_eq!(plan.orders.len(), 1);
        let digest = &plan.orders[0];
        assert_eq!(digest.session_id, "session_supervisor");
        let CommandAction::Input { text, tags } = &digest.action else {
            panic!("a digest is typed input");
        };
        assert_eq!(tags, &["session_worker_a 100"]);
        assert!(text.contains("needs_human 90%"));

        // Once delivered, the same escalation is not sent again; while it
        // holds, the plan keeps it as told (the attention view shows it).
        let mut supervisor = idle_supervisor();
        delivered(&mut supervisor, digest);
        let rows = [rows[0].clone(), supervisor];
        let plan = decide(&rows, true, NOW, "spawn");
        assert!(plan.orders.is_empty());
        assert!(plan.pending.is_empty());
        let told: Vec<String> = plan.told.iter().map(Escalation::tag).collect();
        assert_eq!(told, ["session_worker_a 100"]);
        assert_eq!(
            plan.told[0].since_ms,
            Some(NOW - 1_000),
            "as of its judgement"
        );
    }

    #[test]
    fn a_disk_record_reaches_an_idle_supervisor_once() {
        let host = [Escalation {
            session_id: "host".to_string(),
            id: "disk-7".to_string(),
            why: Why::Disk,
            line: "tmpdir /tmp has 5.0 GiB free".to_string(),
            since_ms: None,
        }];
        let rows = [idle_supervisor()];
        let plan = decide_with(&rows, &Work::default(), &host, true, NOW, "spawn");
        let CommandAction::Input { text, .. } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert!(text.contains("- host — disk space on this host: tmpdir /tmp has 5.0 GiB free\n"));
        let mut supervisor = idle_supervisor();
        delivered(&mut supervisor, &plan.orders[0]);
        let plan = decide_with(&[supervisor], &Work::default(), &host, true, NOW, "spawn");
        assert!(
            plan.orders.is_empty() && plan.pending.is_empty(),
            "told once"
        );
        assert_eq!(
            plan.told, host,
            "told, and the path is still low: unresolved"
        );
    }

    /// The live page of 2026-11-06 20:30: two disk recoveries told 8 h
    /// earlier were listed as told and unresolved. A recovery is news: told
    /// once, then resolved, while a low path stays unresolved until its
    /// recovery replaces it (crate::disk::escalations).
    #[test]
    fn a_told_recovery_is_resolved_and_a_told_low_path_is_not() {
        let record = |id: i64, path: &str, state: &str, free: u64| {
            serde_json::json!({"type": "host.disk", "label": "tmpdir", "path": path,
                               "state": state, "free_bytes": free << 30, "warn_bytes": 20_u64 << 30,
                               "floor_bytes": 2_u64 << 30, "event_id": id,
                               "at_ms": NOW - 8 * 3_600_000})
        };
        let host = crate::disk::escalations(
            &[
                record(7, "/data/tmp", "recovered", 43),
                record(8, "/ws", "low", 5),
            ],
            NOW,
        );
        let rows = [idle_supervisor()];
        let plan = decide_with(&rows, &Work::default(), &host, true, NOW, "spawn");
        let pending: Vec<String> = plan.pending.iter().map(Escalation::tag).collect();
        assert_eq!(
            pending,
            ["host disk-7", "host disk-8"],
            "both news until told"
        );
        let CommandAction::Input { text, .. } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert!(
            text.contains(
                "- host — disk space back on this host: tmpdir /data/tmp has 43.0 GiB free again\n"
            ),
            "{text}"
        );
        let mut supervisor = idle_supervisor();
        delivered(&mut supervisor, &plan.orders[0]);
        let plan = decide_with(&[supervisor], &Work::default(), &host, true, NOW, "spawn");
        assert!(plan.pending.is_empty(), "told once: no fresh digest");
        let told: Vec<String> = plan.told.iter().map(Escalation::tag).collect();
        assert_eq!(told, ["host disk-8"], "the recovery is not unresolved");
        // Issue #544: the still-low disk condition is an old unresolved told
        // item, so the default idle-drain reminder is due on bucket 0 (the
        // record is 8 h old, past the 300 s base).
        let [reminder] = plan.orders.as_slice() else {
            panic!("one idle-drain reminder: {:?}", plan.orders);
        };
        assert_eq!(reminder.key, "dispatch-idle-reminder-50-0");
        let CommandAction::Input { text, tags } = &reminder.action else {
            panic!("the reminder is typed input");
        };
        assert!(tags.is_empty());
        assert!(text.contains("idle-drain reminder"), "{text}");
        assert!(
            text.contains("host") || text.contains("unresolved item"),
            "{text}"
        );
    }

    /// News of every kind is resolved by being told: a told approval, human
    /// message or pair of host faults is never kept as unresolved, even if
    /// its source still gives it.
    #[test]
    fn told_news_is_never_unresolved() {
        let item = |why: Why, id: &str| Escalation {
            session_id: "host".to_string(),
            id: id.to_string(),
            why,
            line: String::new(),
            since_ms: None,
        };
        let host = [
            item(Why::Approved, "approved-core"),
            item(Why::Human, "human-4"),
            item(Why::GateHostFault, "gate-host-fault-9"),
            item(Why::GateRoom, "gate-room-12"),
        ];
        let mut supervisor = idle_supervisor();
        supervisor.told = host.iter().map(Escalation::tag).collect();
        let plan = decide_with(&[supervisor], &Work::default(), &host, true, NOW, "spawn");
        assert!(plan.pending.is_empty());
        let told: Vec<String> = plan.told.iter().map(Escalation::tag).collect();
        assert_eq!(told, ["host gate-room-12"], "only the condition holds");
    }

    /// Issue #544: an unresolved non-news item the supervisor was already
    /// told, sitting past `SPAWN_IDLE_REMINDER_SECS` (the test process has
    /// the variable unset, so the 300 s default applies), produces the
    /// deterministic bucket-0 idle-drain reminder through the whole
    /// `decide_with` policy; a fresh item inside the base wait produces none.
    #[test]
    fn an_old_told_condition_at_an_idle_supervisor_gets_the_idle_drain_reminder() {
        let backlog = |since_ms: Option<i64>| {
            [Escalation {
                session_id: "host".to_string(),
                id: "disk-drain-5".to_string(),
                why: Why::Disk,
                line: "workspace disk still low".to_string(),
                since_ms,
            }]
        };
        let mut supervisor = idle_supervisor();
        supervisor.told.insert("host disk-drain-5".to_string());

        // The record is 10 min old: past the 300 s base -> bucket 0 Due.
        let old = decide_with(
            std::slice::from_ref(&supervisor),
            &Work::default(),
            &backlog(Some(NOW - 600_000)),
            true,
            NOW,
            "spawn",
        );
        assert!(old.pending.is_empty(), "the item is already told");
        assert_eq!(old.told.len(), 1, "the condition still holds");
        let [reminder] = old.orders.as_slice() else {
            panic!("exactly the idle-drain reminder: {:?}", old.orders);
        };
        assert_eq!(reminder.key, "dispatch-idle-reminder-50-0");
        assert_eq!(reminder.session_id, "session_supervisor");
        let CommandAction::Input { text, tags } = &reminder.action else {
            panic!("the reminder is typed input");
        };
        assert!(tags.is_empty());
        assert!(text.starts_with("Spawn dispatcher:"), "{text}");
        assert!(text.contains("idle-drain reminder"), "{text}");
        assert!(
            text.contains("worktrees") && text.contains("PostgreSQL"),
            "{text}"
        );

        // A record only 1 s old is inside the base wait: no reminder yet.
        let fresh = decide_with(
            std::slice::from_ref(&supervisor),
            &Work::default(),
            &backlog(Some(NOW - 1_000)),
            true,
            NOW,
            "spawn",
        );
        assert!(
            fresh.orders.is_empty(),
            "the base delay has not elapsed: {:?}",
            fresh.orders
        );
    }

    /// The reminder is gated on the supervisor actually being idle and on the
    /// dispatcher being supervised: a command in flight (busy) or an
    /// unsupervised reader plans no reminder.
    #[test]
    fn the_idle_drain_reminder_waits_for_an_idle_supervised_supervisor() {
        let backlog = [Escalation {
            session_id: "host".to_string(),
            id: "disk-drain-6".to_string(),
            why: Why::Disk,
            line: "still low".to_string(),
            since_ms: Some(NOW - 600_000),
        }];
        let mut busy = idle_supervisor();
        busy.told.insert("host disk-drain-6".to_string());
        busy.command_state = DispatchCommandState::Open;
        let plan = decide_with(
            std::slice::from_ref(&busy),
            &Work::default(),
            &backlog,
            true,
            NOW,
            "spawn",
        );
        assert!(plan.orders.is_empty(), "a busy supervisor gets no reminder");

        let mut idle = idle_supervisor();
        idle.told.insert("host disk-drain-6".to_string());
        let unsupervised = decide_with(
            std::slice::from_ref(&idle),
            &Work::default(),
            &backlog,
            false,
            NOW,
            "spawn",
        );
        assert!(
            unsupervised.orders.is_empty(),
            "an unsupervised pass sends nothing to the supervisor"
        );
    }

    /// Closed-loop resolution: once the underlying record stops producing
    /// the condition (the disk cleared / item terminal), the next plan has
    /// an empty `told` and no reminder, even though the supervisor's told
    /// set still names the old tag in its command history.
    #[test]
    fn the_idle_drain_reminder_clears_when_the_backlog_reaches_terminal_state() {
        let mut supervisor = idle_supervisor();
        supervisor.told.insert("host disk-drain-7".to_string());
        let unresolved = [Escalation {
            session_id: "host".to_string(),
            id: "disk-drain-7".to_string(),
            why: Why::Disk,
            line: "still low".to_string(),
            since_ms: Some(NOW - 600_000),
        }];
        let before = decide_with(
            std::slice::from_ref(&supervisor),
            &Work::default(),
            &unresolved,
            true,
            NOW,
            "spawn",
        );
        assert_eq!(before.orders.len(), 1, "the old condition reminds");

        // The record reached its terminal/cleared state: no host item now.
        let after = decide_with(
            std::slice::from_ref(&supervisor),
            &Work::default(),
            &[],
            true,
            NOW,
            "spawn",
        );
        assert!(after.pending.is_empty() && after.told.is_empty());
        assert!(
            after.orders.is_empty(),
            "resolved backlog silences the reminder"
        );
    }

    /// A finished ephemeral worker whose tasks are all terminal but whose
    /// session lingers at a completed prompt is a dangling drain signal even
    /// though the mission-layer managed skip gives it no escalation: the
    /// reminder names the one worker and carries the reclaim guidance.
    #[test]
    fn a_finished_ephemeral_worker_with_terminal_tasks_is_a_dangling_drain_signal() {
        let mut done = worker(judged(SemanticState::Completed, 0.9));
        done.observation_at_ms = Some(NOW - 600_000);
        let task = serde_json::json!({
            "id": 71, "mission_id": 1, "kind": "ephemeral",
            "agent_id": "agent_worker_a", "session_id": "session_worker_a",
            "brief": "one-off fix", "state": "accepted", "revisions": 1,
            "mission_text": "m",
        });
        let work = Work {
            tasks: serde_json::from_value(serde_json::json!([task])).expect("task row"),
            ..Work::default()
        };
        let rows = [done, idle_supervisor()];
        let plan = decide_with(&rows, &work, &[], true, NOW, "spawn");
        // The existing one-shot delivery rule stops the live finished worker.
        assert!(
            plan.orders.iter().any(|order| {
                order.session_id == "session_worker_a" && order.key == "retire-task-71"
            }),
            "the finished ephemeral worker is retired once: {:?}",
            plan.orders
        );
        // Exactly one supervisor order: the idle-drain reminder for residue.
        let supervisor_orders: Vec<&Order> = plan
            .orders
            .iter()
            .filter(|order| order.session_id == "session_supervisor")
            .collect();
        let [reminder] = supervisor_orders.as_slice() else {
            panic!("one supervisor reminder: {supervisor_orders:?}");
        };
        assert_eq!(reminder.key, "dispatch-idle-reminder-50-0");
        let CommandAction::Input { text, .. } = &reminder.action else {
            panic!("typed reminder");
        };
        assert!(text.contains("1 finished ephemeral worker(s)"), "{text}");
        assert!(
            text.contains("worktrees") && text.contains("PostgreSQL"),
            "{text}"
        );
    }

    /// The worker-side guidance the reminder relays names every resource
    /// kind the issue requires and the durable follow-up duty.
    #[test]
    fn the_worker_idle_drain_guidance_names_every_opened_resource_kind() {
        let guidance = super::worker::IDLE_DRAIN_GUIDANCE;
        for word in [
            "worktrees",
            "branches",
            "PostgreSQL",
            "subagents",
            "follow-up",
            "rm -rf",
        ] {
            assert!(
                guidance.contains(word),
                "worker guidance names {word}: {guidance}"
            );
        }
    }

    #[test]
    fn supervisor_future_follow_up_suppresses_idle_drain_until_due() {
        let backlog = [Escalation {
            session_id: "host".to_string(),
            id: "disk-drain-sup".to_string(),
            why: Why::Disk,
            line: "workspace disk still low".to_string(),
            since_ms: Some(NOW - 600_000),
        }];
        let mut supervisor = idle_supervisor();
        supervisor.told.insert("host disk-drain-sup".to_string());
        let rows = [supervisor];
        let deferred = BTreeSet::from([SUPERVISOR_SESSION.to_string()]);

        let suppressed = decide_with_deferred(
            &rows,
            &Work::default(),
            &backlog,
            true,
            NOW,
            "spawn",
            &deferred,
        );
        assert!(suppressed.orders.is_empty(), "{:?}", suppressed.orders);
        assert_eq!(
            idle_drain_wake_ms(
                &suppressed,
                &rows,
                &Work::default(),
                &deferred,
                true,
                "spawn",
                NOW
            ),
            None
        );

        let due = decide_with_deferred(
            &rows,
            &Work::default(),
            &backlog,
            true,
            NOW,
            "spawn",
            &BTreeSet::new(),
        );
        assert_eq!(due.orders.len(), 1, "{:?}", due.orders);
        assert!(
            idle_drain_wake_ms(
                &due,
                &rows,
                &Work::default(),
                &BTreeSet::new(),
                true,
                "spawn",
                NOW
            )
            .is_some()
        );
    }

    #[test]
    fn worker_future_follow_up_suppresses_only_that_workers_idle_drain_signals() {
        let mut supervisor = idle_supervisor();
        supervisor
            .told
            .insert("session_worker_b stall-1-activity-1".to_string());
        let mut done_a = worker(judged(SemanticState::Completed, 0.9));
        done_a.observation_at_ms = Some(NOW - 600_000);
        let task_a = serde_json::json!({
            "id": 71, "mission_id": 1, "kind": "ephemeral",
            "agent_id": "agent_worker_a", "session_id": "session_worker_a",
            "brief": "one-off fix", "state": "accepted", "revisions": 1,
            "mission_text": "m",
        });
        let work = Work {
            tasks: serde_json::from_value(serde_json::json!([task_a])).expect("task row"),
            ..Work::default()
        };
        let worker_b_told = [Escalation {
            session_id: "session_worker_b".to_string(),
            id: "stall-1-activity-1".to_string(),
            why: Why::Stalled,
            line: "worker b stalled".to_string(),
            since_ms: Some(NOW - 600_000),
        }];
        let rows = [done_a, supervisor];

        // Deferring both workers suppresses both DanglingWorker(a) and ToldItem(b).
        let both_deferred = BTreeSet::from([
            "session_worker_a".to_string(),
            "session_worker_b".to_string(),
        ]);
        let suppressed = decide_with_deferred(
            &rows,
            &work,
            &worker_b_told,
            true,
            NOW,
            "spawn",
            &both_deferred,
        );
        assert!(
            !suppressed
                .orders
                .iter()
                .any(|order| order.session_id == SUPERVISOR_SESSION),
            "{:?}",
            suppressed.orders
        );
        assert_eq!(
            idle_drain_wake_ms(
                &suppressed,
                &rows,
                &work,
                &both_deferred,
                true,
                "spawn",
                NOW
            ),
            None
        );

        // Deferring only worker_a suppresses DanglingWorker(a) while worker_b's
        // ToldItem still triggers the reminder.
        let only_a_deferred = BTreeSet::from(["session_worker_a".to_string()]);
        let only_b_fires = decide_with_deferred(
            &rows,
            &work,
            &worker_b_told,
            true,
            NOW,
            "spawn",
            &only_a_deferred,
        );
        let reminder = only_b_fires
            .orders
            .iter()
            .find(|order| order.session_id == SUPERVISOR_SESSION)
            .expect("worker_b told item still reminds");
        let CommandAction::Input { text, .. } = &reminder.action else {
            panic!("typed reminder");
        };
        assert!(!text.contains("finished ephemeral worker"), "{text}");
        assert!(
            idle_drain_wake_ms(
                &only_b_fires,
                &rows,
                &work,
                &only_a_deferred,
                true,
                "spawn",
                NOW
            )
            .is_some()
        );

        // Once worker_a's follow-up matures (no longer in deferred), its
        // DanglingWorker signal returns.
        let resumed = decide_with_deferred(&rows, &work, &[], true, NOW, "spawn", &BTreeSet::new());
        let resumed_reminder = resumed
            .orders
            .iter()
            .find(|order| order.session_id == SUPERVISOR_SESSION)
            .expect("dangling worker_a resumes");
        let CommandAction::Input { text, .. } = &resumed_reminder.action else {
            panic!("typed reminder");
        };
        assert!(text.contains("1 finished ephemeral worker(s)"), "{text}");
    }

    #[test]
    fn deferred_follow_up_sessions_tracks_only_strictly_future_rows() {
        let open = vec![
            follow_up::OpenFollowUp::new(
                follow_up::FollowUpId::new(1).expect("id"),
                SessionId::new("session_due_now").expect("sid"),
                "k1".to_string(),
                Timestamp(1_000),
                follow_up::FollowUpNote::new("due now").expect("note"),
            ),
            follow_up::OpenFollowUp::new(
                follow_up::FollowUpId::new(2).expect("id"),
                SessionId::new("session_past").expect("sid"),
                "k2".to_string(),
                Timestamp(900),
                follow_up::FollowUpNote::new("past").expect("note"),
            ),
            follow_up::OpenFollowUp::new(
                follow_up::FollowUpId::new(3).expect("id"),
                SessionId::new("session_future").expect("sid"),
                "k3".to_string(),
                Timestamp(1_001),
                follow_up::FollowUpNote::new("future").expect("note"),
            ),
        ];
        assert_eq!(
            deferred_follow_up_sessions(&open, Timestamp(1_000)),
            BTreeSet::from(["session_future".to_string()])
        );
    }

    /// The live sequence of 2026-11-06: 100 human notes to one worker could
    /// not be delivered, each its own line, and they filled 16 digests in a
    /// row while a report waited behind them. One session's items of one
    /// kind are one line, every tag filed.
    #[test]
    fn repeated_items_about_one_session_are_one_digest_line() {
        let human = |n: usize| Escalation {
            session_id: "session_worker_b".to_string(),
            id: format!("human-{n}"),
            why: Why::Human,
            line: format!("note {n} could not be delivered"),
            since_ms: None,
        };
        let mut host: Vec<Escalation> = (1..=20).map(human).collect();
        host.push(Escalation {
            session_id: "session_worker_c".to_string(),
            id: "report-9-0".to_string(),
            why: Why::Report,
            line: "task #9 reported".to_string(),
            since_ms: None,
        });
        // Items about the host are each about something else.
        for place in ["workspace", "tmpdir"] {
            host.push(Escalation {
                session_id: "host".to_string(),
                id: format!("disk-{place}"),
                why: Why::Disk,
                line: format!("{place} is low"),
                since_ms: None,
            });
        }
        let plan = decide_with(
            &[idle_supervisor()],
            &Work::default(),
            &host,
            true,
            NOW,
            "spawn",
        );
        let [digest] = plan.orders.as_slice() else {
            panic!("one digest: {:?}", plan.orders);
        };
        let CommandAction::Input { text, tags } = &digest.action else {
            panic!("a typed digest");
        };
        assert!(text.starts_with("Spawn dispatcher: 4 updates"), "{text}");
        assert!(
            text.contains("workspace is low") && text.contains("tmpdir is low"),
            "{text}"
        );
        assert!(
            text.contains("human message (20 of them, the latest): note 20 could not"),
            "{text}"
        );
        assert!(
            text.contains("task #9 reported"),
            "the report is not starved"
        );
        assert_eq!(tags.len(), 23, "every item it stands for is told");
    }

    /// The live sequence of 2026-11-06: the supervisor ended its turn on a
    /// question for the human, Jev judged it BLOCKED at its prompt, and no
    /// digest reached it for four hours while a worker sat idle.
    #[test]
    fn a_supervisor_that_asked_the_human_a_question_still_gets_digests() {
        let mut blocked = judged(SemanticState::Blocked, 0.8);
        blocked.attention = true;
        let mut asking = idle_supervisor();
        let mut question = judged(SemanticState::Blocked, 0.96);
        question.attention = true;
        question.needs_human = Some(0.87);
        asking.observation = Some(question);
        let plan = decide(
            &[worker(blocked.clone()), asking.clone()],
            true,
            NOW,
            "spawn",
        );
        assert_eq!(plan.orders.len(), 1, "the digest goes to the supervisor");
        assert_eq!(plan.orders[0].session_id, "session_supervisor");

        let mut working = asking;
        working.observation = Some(judged(SemanticState::Blocked, 0.96));
        working.observation.as_mut().expect("set").ambiguity = None;
        let plan = decide(&[worker(blocked), working], true, NOW, "spawn");
        assert!(
            plan.orders.is_empty(),
            "BLOCKED away from its prompt (a dialog, a running turn) is not idle"
        );
    }

    /// Objective 20: the second host fault in a row reaches an idle
    /// supervisor once, as an item of `host` tagged
    /// `host gate-host-fault-<event id>`, naming the task, the mission, the
    /// count, the evidence and when the task is judged again.
    /// The gate's own host faults (evidence `gate`) say what the gate
    /// found: the scenario, where it failed and its runs, and point at the
    /// host's load and the scenario's harness, not the test database.
    #[test]
    fn a_gates_own_host_fault_names_its_scenario_and_where() {
        let records = [
            serde_json::json!({"type": "task.gated", "verdict": "host_fault", "id": 9,
                "event_id": 41, "mission": 6, "host_faults": 2, "escalate": true,
                "evidence": "gate", "fact": {"scenario": "012.sh", "on": "base",
                    "runs": "1, then 0", "reason": "012.sh exited 1, then 0 on the base"},
                "backoff_ms": 600_000, "due_ms": 1_793_930_000_000_i64}),
            serde_json::json!({"type": "task.gated", "verdict": "host_fault", "id": 10,
                "event_id": 52, "mission": 4, "host_faults": 2, "escalate": true,
                "evidence": "gate", "fact": {"scenario": "check-e2e.sh",
                    "on": "candidate and base",
                    "runs": "1, then 1 on the candidate; 1 on the base"},
                "backoff_ms": 600_000, "due_ms": 1_793_930_000_500_i64}),
        ];
        let host = super::digest::host_fault_escalations(&records);
        assert!(
            host[0].line.contains(
                "the gate found 012.sh exiting 1, then 0 on the base before any candidate \
                 code ran"
            ) && host[0].line.contains("that scenario's harness")
                && !host[0].line.contains("test database's host"),
            "{}",
            host[0].line
        );
        assert!(
            host[1].line.contains(
                "the gate found check-e2e.sh failing on the candidate and on the base (1, then \
                 1 on the candidate; 1 on the base)"
            ),
            "{}",
            host[1].line
        );
        assert!(host.iter().all(|item| !item.line.contains('\n')));
    }

    /// A sandbox that never started its command (evidence
    /// `sandbox_never_started`) says so with bwrap's words and points at
    /// bubblewrap on the host, not the scenario's harness.
    #[test]
    fn a_sandbox_that_never_started_is_said_with_bwraps_words() {
        let records = [
            serde_json::json!({"type": "task.gated", "verdict": "host_fault",
            "id": 11, "event_id": 60, "mission": 6, "host_faults": 2, "escalate": true,
            "evidence": "sandbox_never_started", "fact": {"scenario": "sh build",
                "on": "sandbox", "runs": "never started",
                "reason": "sandbox: sh build in /w/baseline never started (bwrap exited 1: \
                           bwrap: Can't mount tmpfs on /run/x: No such file or directory)"},
            "backoff_ms": 600_000, "due_ms": 1_793_930_000_000_i64}),
        ];
        let host = super::digest::host_fault_escalations(&records);
        assert!(
            host[0]
                .line
                .contains("the gate's sandbox never started sh build (sandbox: sh build in")
                && host[0].line.contains("Can't mount tmpfs on /run/x")
                && host[0].line.contains("that bubblewrap starts on this host")
                && !host[0].line.contains("that scenario's harness"),
            "{}",
            host[0].line
        );
    }

    /// The gate's own test server that did not start (evidence
    /// `test_server_never_started`) says so with the server's words and
    /// points at the server on the host, not at bubblewrap or a scenario.
    #[test]
    fn a_test_server_that_never_started_is_said_with_the_servers_words() {
        let records = [
            serde_json::json!({"type": "task.gated", "verdict": "host_fault",
            "id": 12, "event_id": 61, "mission": 6, "host_faults": 2, "escalate": true,
            "evidence": "test_server_never_started", "fact": {"scenario": "test server",
                "on": "test server", "runs": "never started", "tree": "candidate",
                "reason": "the candidate phase's fresh test server did not start: FATAL:  \
                           could not create shared memory segment: a host fault, not a \
                           verdict on the candidate"},
            "backoff_ms": 600_000, "due_ms": 1_793_930_000_000_i64}),
        ];
        let host = super::digest::host_fault_escalations(&records);
        assert!(
            host[0]
                .line
                .contains("the gate's own test server never started (the candidate phase's")
                && host[0]
                    .line
                    .contains("could not create shared memory segment")
                && host[0]
                    .line
                    .contains("that the gate's test server starts on this host")
                && !host[0].line.contains("bubblewrap")
                && !host[0].line.contains("that scenario's harness"),
            "{}",
            host[0].line
        );
    }

    #[test]
    fn two_host_faults_in_a_row_reach_an_idle_supervisor_once() {
        let crash = "2026-11-06 01:46:58.017 UTC [1] LOG:  server process (PID 4242) was \
                     terminated by signal 11: Segmentation fault";
        let records = [
            serde_json::json!({"type": "task.gated", "verdict": "host_fault", "id": 9,
                "event_id": 41, "mission": 3, "host_faults": 2, "escalate": true,
                "evidence": "server_log", "crash": [crash, "2026-11-06 01:46:58.018 UTC [1] \
                LOG:  terminating any other active server processes"],
                "failures": [{"test": "merges::tests::a", "message": "db error: ERROR: x",
                              "class": "database"}],
                "backoff_ms": 600_000, "due_ms": 1_793_930_000_000_i64}),
            serde_json::json!({"type": "task.gated", "verdict": "host_fault", "id": 10,
                "event_id": 52, "mission": 4, "host_faults": 2, "escalate": true,
                "evidence": "failures",
                "failures": [{"test": "api::tests::claims_in_order",
                              "message": "error connecting to server: Connection refused",
                              "class": "connection"},
                             {"test": "control::tests::the_fold", "message": "SqlState(E57P02)",
                              "class": "connection"}],
                "backoff_ms": 600_000, "due_ms": 1_793_930_000_500_i64}),
        ];
        let host = super::digest::host_fault_escalations(&records);
        let tags: Vec<String> = host.iter().map(Escalation::tag).collect();
        assert_eq!(tags, ["host gate-host-fault-41", "host gate-host-fault-52"]);
        assert!(host.iter().all(|item| item.why == Why::GateHostFault));
        assert!(
            host[0].line.starts_with(
                "task #9 of mission 3: 2 gate failures in a row were the \
                                      host's, not the work's: the test database's log shows a \
                                      crash during the gate: "
            ) && host[0].line.contains(crash)
                && host[0]
                    .line
                    .contains("terminating any other active server processes")
                && host[0].line.contains("judged again at 2026-11-06T")
                && host[0].line.contains("nothing halts"),
            "{}",
            host[0].line
        );
        assert!(
            host[1].line.contains(
                "every check-tests.sh failure (2) was a connection error to the test database, \
                 first api::tests::claims_in_order: error connecting to server: Connection \
                 refused"
            ),
            "{}",
            host[1].line
        );
        assert!(host.iter().all(|item| !item.line.contains('\n')));
        assert!(
            super::digest::host_fault_escalations(&[serde_json::json!({"id": 9})]).is_empty(),
            "a record without its event is no item"
        );

        let rows = [idle_supervisor()];
        let plan = decide_with(&rows, &Work::default(), &host[..1], true, NOW, "spawn");
        let CommandAction::Input { text, tags } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert_eq!(tags, &["host gate-host-fault-41"]);
        let line = text
            .lines()
            .find(|line| line.contains("task #9"))
            .expect("the item's line");
        assert!(
            line.starts_with("- host — host faults at the gate (the host's, not the work's): ")
                && line.contains("was terminated by signal 11"),
            "{line}"
        );
        let mut supervisor = idle_supervisor();
        delivered(&mut supervisor, &plan.orders[0]);
        let plan = decide_with(
            &[supervisor],
            &Work::default(),
            &host[..1],
            true,
            NOW,
            "spawn",
        );
        assert!(
            plan.orders.is_empty() && plan.pending.is_empty(),
            "told once"
        );
    }

    /// A record whose evidence is `cannot_judge` names the objective and
    /// quotes the scenario's own cause from the record (`cause`), never
    /// another scenario's: 029's systemd user manager was once said of
    /// Supply PA's 073, which needed a PostgreSQL server, and a supervisor
    /// built task 208 on it. A record without a cause says the gate gave
    /// none. Never that the test database failed or that the load should be
    /// checked. The second in a row still escalates.
    #[test]
    fn a_cannot_judge_host_fault_quotes_the_scenario_s_own_cause() {
        let line_of = |record: serde_json::Value| {
            let host = super::digest::host_fault_escalations(&[record]);
            assert_eq!(host.len(), 1);
            assert_eq!(host[0].why, Why::GateHostFault);
            host[0].line.clone()
        };
        let cause_073 = "073: cannot judge: SPAWN_TEST_DATABASE_URL names no PostgreSQL server, \
                         and the race needs two connections";
        let line = line_of(
            serde_json::json!({"type": "task.gated", "verdict": "host_fault",
            "id": 205, "event_id": 62, "mission": 9, "host_faults": 2, "escalate": true,
            "evidence": "cannot_judge", "scenario": "073.sh", "cause": cause_073,
            "backoff_ms": 600_000, "due_ms": 1_793_930_000_000_i64}),
        );
        assert!(
            line.contains(&format!(
                "this host cannot judge the objective here (073.sh says: {cause_073})"
            )),
            "{line}"
        );
        assert!(!line.contains("systemd"), "never 029's cause: {line}");
        assert!(!line.contains("mission 7"), "never 029's remedy: {line}");
        assert!(
            line.contains("Give the gate what the scenario says it lacks"),
            "{line}"
        );

        let record = serde_json::json!({"type": "task.gated", "verdict": "host_fault", "id": 11,
            "event_id": 61, "mission": 7, "host_faults": 2, "escalate": true,
            "evidence": "cannot_judge", "scenario": "029.sh",
            "backoff_ms": 600_000, "due_ms": 1_793_930_000_000_i64});
        let host = super::digest::host_fault_escalations(&[record]);
        assert_eq!(host[0].tag(), "host gate-host-fault-61");
        let line = &host[0].line;
        assert!(
            line.contains(
                "this host cannot judge the objective here (029.sh; the gate's log gives no cause)"
            ),
            "a record without a cause names none: {line}"
        );
        assert!(!line.contains("systemd"), "{line}");
        assert!(
            line.contains("nothing is counted and nothing halts"),
            "{line}"
        );
        assert!(!line.contains("test database"), "{line}");
        assert!(!line.contains("load"), "{line}");
        assert!(!line.contains('\n'), "{line}");
    }

    /// An objective solved on the base (integrator `solved_on_base`) is news:
    /// the digest names the mission, the objective and the task it ended, and
    /// says it ended solved rather than rejected, reading every fact from the
    /// record's own fields. One item per close, each its own line.
    #[test]
    fn an_objective_solved_on_the_base_is_news_naming_mission_objective_and_task() {
        let record = serde_json::json!({"type": "objective.solved", "id": 4, "objective": 34,
            "task": 201,
            "scenario": "/home/o/.local/share/spawn-rsi/controllers/spawn/rsi/scenarios/034.sh",
            "base": "f05915f5a98fa3cf6e3db78ce9a1a5ee14801f84",
            "event_id": 109_278, "at_ms": 1_793_934_704_000_i64});
        let items = super::digest::objective_solved(&[record]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].tag(), "missions objective-solved-109278");
        assert_eq!(items[0].why, Why::ObjectiveSolved);
        let line = &items[0].line;
        for part in [
            "mission #4",
            "objective 34",
            "task #201",
            "ended solved, not rejected",
            "034.sh",
            "at f05915f,",
            "closed",
        ] {
            assert!(line.contains(part), "{part:?} in {line}");
        }
        assert!(
            !line.contains("controllers/spawn"),
            "the full path stays out: {line}"
        );
        assert!(!line.contains('\n'), "{line}");
        assert!(
            Why::ObjectiveSolved.is_news(),
            "told once, nothing left to resolve"
        );
    }

    /// Objective 33: three bases in a row that disagreed with themselves
    /// reach an idle supervisor once, as an item of `host` tagged
    /// `host gate-base-disagrees-<event id>`, naming the task, the mission,
    /// the count, the scenario, both exits, the gate's setup time and when
    /// the task is judged again. A record without `alert` is no item, and a
    /// base disagreement is never an escalation.
    #[test]
    fn three_disagreeing_bases_reach_an_idle_supervisor_once() {
        let record = serde_json::json!({
            "type": "task.gated", "verdict": "host_fault", "id": 1, "event_id": 87,
            "mission": 1, "host_faults": 3, "base_disagrees": 3, "alert": true,
            "escalate": false, "evidence": "base_disagrees", "scenario": "011.sh",
            "exits": [1, 0], "setup_s": 244, "backoff_ms": 16_000,
            "due_ms": 1_793_930_000_000_i64,
        });
        let host = super::digest::base_disagrees_alerts(std::slice::from_ref(&record));
        assert_eq!(host.len(), 1);
        assert_eq!(host[0].why, Why::GateBaseDisagrees);
        assert_eq!(host[0].tag(), "host gate-base-disagrees-87");
        assert_eq!(host[0].session_id, "host");
        assert!(Why::GateBaseDisagrees.is_news());
        assert_eq!(host[0].since_ms, None, "the record names no time here");
        for said in [
            "task #1",
            "mission 1",
            "3 in a row",
            "011.sh",
            "exited 1, then 0",
            "setup 244 s",
            "judged again at 2026-11-06T",
            "nothing is counted and nothing halts",
        ] {
            assert!(host[0].line.contains(said), "{said}: {}", host[0].line);
        }
        assert!(!host[0].line.contains('\n'));
        // The setup time is left out when the gate printed none.
        let mut bare = record.clone();
        bare.as_object_mut().expect("object").remove("setup_s");
        let host = super::digest::base_disagrees_alerts(&[bare]);
        assert!(!host[0].line.contains("setup"), "{}", host[0].line);

        let rows = [idle_supervisor()];
        let plan = decide_with(&rows, &Work::default(), &host[..1], true, NOW, "spawn");
        assert_eq!(plan.orders.len(), 1, "the digest goes to the supervisor");
        let CommandAction::Input { text, tags } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert_eq!(tags, &["host gate-base-disagrees-87"]);
        let line = text
            .lines()
            .find(|line| line.contains("task #1"))
            .expect("the item's line");
        assert!(
            line.starts_with(
                "- host — the base disagreed with itself at the gate (the host's): task #1"
            ) && line.contains("011.sh exited 1, then 0"),
            "{line}"
        );
        let mut supervisor = idle_supervisor();
        delivered(&mut supervisor, &plan.orders[0]);
        let plan = decide_with(
            &[supervisor],
            &Work::default(),
            &host[..1],
            true,
            NOW,
            "spawn",
        );
        assert!(
            plan.orders.is_empty() && plan.pending.is_empty(),
            "told once"
        );

        // A base disagreement that does not make the run 3 is no item, and
        // the store's escalation query never gives one: its `escalate` is
        // false.
        let quiet = serde_json::json!({
            "type": "task.gated", "verdict": "host_fault", "id": 1, "event_id": 86,
            "mission": 1, "host_faults": 2, "base_disagrees": 2, "alert": false,
            "escalate": false, "evidence": "base_disagrees", "scenario": "011.sh",
            "exits": [1, 0], "backoff_ms": 8_000,
        });
        assert!(super::digest::base_disagrees_alerts(&[quiet]).is_empty());
        assert!(
            super::digest::host_fault_escalations(&[record]).is_empty(),
            "a base disagreement is no host-fault escalation"
        );
        assert!(
            super::digest::base_disagrees_alerts(&[serde_json::json!({"id": 1})]).is_empty(),
            "a record without its event is no item"
        );
    }

    /// A backlog whose order no task can meet reaches the supervisor as
    /// one `missions` item per mission and content of the problems: the
    /// same problems keep their tag (told once), changed ones get a new
    /// one, a fixed backlog none; the pass's log says it until it is told.
    #[test]
    fn a_backlog_order_no_task_can_meet_is_told_once_per_content() {
        let dir = std::env::temp_dir().join(format!("spawn-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("backlog");
        let write = |id: u32, after: &[u32]| {
            std::fs::write(
                dir.join(format!("{id:03}.json")),
                serde_json::json!({"id": id, "prompt": "p", "after": after}).to_string(),
            )
            .expect("write");
        };
        write(28, &[30]);
        write(30, &[28]);
        let rows = [serde_json::json!({"mission": 4, "backlog": dir.to_string_lossy()})];
        let items = super::digest::objective_order(&rows);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].why, Why::ObjectiveOrder);
        assert!(
            items[0].tag().starts_with("missions objective-order-4-")
                && items[0]
                    .line
                    .starts_with("mission 4's backlog names an order no task can meet")
                && items[0]
                    .line
                    .contains("objectives 28, 30 come after each other"),
            "{:?}",
            items[0]
        );
        assert_eq!(
            super::digest::objective_order(&rows)[0].tag(),
            items[0].tag()
        );
        write(30, &[28, 99]);
        let changed = super::digest::objective_order(&rows);
        assert_ne!(changed[0].tag(), items[0].tag(), "new content, told again");
        write(30, &[]);
        assert!(super::digest::objective_order(&rows).is_empty(), "fixed");
        assert!(!Why::ObjectiveOrder.is_news(), "a condition while it holds");
        write(30, &[28]);
        let rows_plan = [idle_supervisor()];
        let plan = decide_with(&rows_plan, &Work::default(), &items, true, NOW, "spawn");
        let CommandAction::Input { text, tags } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert_eq!(tags, &[items[0].tag()]);
        assert!(
            text.contains("- missions — a backlog names an order no task can meet: mission 4"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An objective that ran out of attempts and yielded its slot reaches
    /// an idle supervisor once, as an item of `missions` tagged
    /// `missions objective-yielded-<event id>`, its line naming the mission
    /// and the record's reason; two yields keep a line each.
    /// An expired drain is one item of session `host`, tagged
    /// `host integrator-drain-expired-<event id>`, news (told once), its
    /// line naming each stopped task as `task #<id>` and the bound; a
    /// record without its event id is no item.
    #[test]
    fn an_expired_drain_reaches_the_supervisor_once_naming_its_tasks() {
        let records = [
            serde_json::json!({
                "event_id": 4410, "at_ms": 1_794_063_948_000_i64,
                "type": "integrator.drain_expired", "gates": [212, 215], "bound_s": 7200,
            }),
            serde_json::json!({
                "event_id": 4420, "type": "integrator.drain_expired", "gates": [],
                "bound_s": 3,
            }),
        ];
        let items = super::digest::drain_expiries(&records);
        assert_eq!(items.len(), 2);
        let item = &items[0];
        assert_eq!(item.tag(), "host integrator-drain-expired-4410");
        assert_eq!(item.why, Why::DrainExpired);
        assert!(Why::DrainExpired.is_news());
        assert_eq!(item.since_ms, Some(1_794_063_948_000));
        assert!(
            item.line.contains("task #212") && item.line.contains("task #215"),
            "{}",
            item.line
        );
        assert!(item.line.contains("7200 s"), "{}", item.line);
        assert!(
            items[1].line.contains("no gate was running"),
            "{}",
            items[1].line
        );
        assert!(
            super::digest::drain_expiries(&[serde_json::json!({"gates": [1]})]).is_empty(),
            "no event id, no item"
        );
    }

    /// A second overrun of an objective's chain is one digest item, tagging
    /// the overrun's record, naming both tasks, and holding the objective.
    #[test]
    fn a_second_overrun_reaches_the_supervisor_once_naming_both_tasks() {
        let records = [serde_json::json!({
            "event_id": 903, "at_ms": 1_794_063_948_000_i64, "id": 87, "continues": 84,
            "chain": true, "mission": 4, "objective": 17,
            "branch": "spawn/agent_worker_objective_87",
            "commit": "d44c6011aa22bb33cc44dd55ee66ff7700112233",
            "diff": " big.txt | 120 ++++++\n 1 file changed, 120 insertions(+)",
            "tool_calls": 151, "budget": {"tool_calls": 150},
            "reason": "the task made more than 150 tool calls",
        })];
        let items = super::digest::over_budget_escalations(&records);
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.tag(), "host over-budget-903");
        assert_eq!(item.why, Why::OverBudget);
        assert_eq!(item.since_ms, Some(1_794_063_948_000));
        assert!(
            item.line.contains("#87") && item.line.contains("#84"),
            "both tasks: {}",
            item.line
        );
        assert!(
            item.line.contains("spawn/agent_worker_objective_87")
                && item
                    .line
                    .contains("d44c6011aa22bb33cc44dd55ee66ff7700112233")
                && item.line.contains("big.txt"),
            "the branch and its work: {}",
            item.line
        );
        assert!(
            item.line.contains("151 tool calls")
                && item.line.contains("{\"tool_calls\":150}")
                && item.line.contains("spawn mission configure"),
            "the budget and what can be done: {}",
            item.line
        );
        assert!(
            super::digest::over_budget_escalations(&[serde_json::json!({"id": 5})]).is_empty(),
            "a record without its event is no item"
        );
    }

    #[test]
    fn a_yielded_objective_reaches_an_idle_supervisor_once() {
        let reason = "objective 19 had 3 failed attempts since its last turn (conflict, \
                      conflict, rejected); task #127 yields its slot to the next objective, its \
                      work set aside";
        let records = [
            serde_json::json!({"event_id": 901, "at_ms": 1_794_063_946_000_i64, "id": 127,
                "mission": 4, "objective": 19, "failures": 3, "limit": 3, "reason": reason}),
            serde_json::json!({"event_id": 902, "at_ms": 1_794_063_947_000_i64, "id": 106,
                "mission": 4, "objective": 21, "failures": 3, "limit": 3}),
        ];
        let items = super::digest::objective_yields(&records);
        let tags: Vec<String> = items.iter().map(Escalation::tag).collect();
        assert_eq!(
            tags,
            [
                "missions objective-yielded-901",
                "missions objective-yielded-902"
            ]
        );
        assert!(items.iter().all(|item| item.why == Why::ObjectiveYielded));
        assert_eq!(items[0].since_ms, Some(1_794_063_946_000));
        assert!(
            items[0]
                .line
                .starts_with("mission 4: objective 19 had 3 failed attempts")
                && items[0].line.contains("task #127 yields its slot")
                && items[0].line.contains("nothing halts"),
            "{}",
            items[0].line
        );
        assert!(
            items[1].line.contains("task #106 yielded its slot"),
            "{}",
            items[1].line
        );
        assert!(
            super::digest::objective_yields(&[serde_json::json!({"id": 5})]).is_empty(),
            "a record without its event is no item"
        );

        let rows = [idle_supervisor()];
        let plan = decide_with(&rows, &Work::default(), &items, true, NOW, "spawn");
        let CommandAction::Input { text, tags } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert_eq!(
            tags,
            &[
                "missions objective-yielded-901",
                "missions objective-yielded-902"
            ]
        );
        assert!(
            text.lines().any(|line| line.starts_with(
                "- missions — an objective ran out of attempts and yielded its slot: mission 4"
            ) && line.contains("task #127")),
            "{text}"
        );
        assert!(
            text.lines().any(|line| line.contains("task #106")),
            "each yield keeps its own line: {text}"
        );
    }

    /// Objective 34: an owner's hold that reached its bound and was ended by
    /// the integrator's `source.hold_expired` reaches an idle supervisor
    /// once, as an item of `missions` tagged
    /// `missions source-hold-expired-<event id>`, under its own heading, its
    /// line naming the source, the hold (event id, reason, when taken, its
    /// bound), when it expired, each waiting task with its mission, and that
    /// landings resumed. Two expiries keep a line each.
    #[test]
    fn an_expired_hold_reaches_an_idle_supervisor_once_with_its_waiting_tasks() {
        let records = [
            serde_json::json!({"event_id": 88, "at_ms": 1_793_930_021_000_i64,
                "source": "/srv/missions/spawn.git", "hold": 71,
                "expires_ms": 1_793_930_020_000_i64, "reason": "owner gate ffc9fe7\nsecond line",
                "held_at_ms": 1_793_919_220_000_i64, "bound_s": 10_800,
                "main": "a3543c2e0f1b2c3d4e5f60718293a4b5c6d7e8f9",
                "waiting": [{"task": 85, "mission": 4}, {"task": 91, "mission": 6}]}),
            serde_json::json!({"event_id": 95, "at_ms": 1_793_930_030_000_i64,
                "source": "/srv/missions/supply-pa.git", "hold": 90,
                "expires_ms": 1_793_930_029_000_i64, "held_at_ms": 1_793_930_009_000_i64,
                "bound_s": 20, "main": "b3543c2e0f1b2c3d4e5f60718293a4b5c6d7e8f9",
                "waiting": []}),
        ];
        let items = super::digest::hold_expiries(&records);
        let tags: Vec<String> = items.iter().map(Escalation::tag).collect();
        assert_eq!(
            tags,
            [
                "missions source-hold-expired-88",
                "missions source-hold-expired-95"
            ]
        );
        assert!(items.iter().all(|item| item.why == Why::HoldExpired));
        assert_eq!(items[0].since_ms, Some(1_793_930_021_000));
        let line = &items[0].line;
        for part in [
            "the owner's hold 71 (\"owner gate ffc9fe7 second line\") on source \
             /srv/missions/spawn.git",
            "taken 2026-11-0",
            "a bound of 10800 s",
            "expired at 2026-11-0",
            "ended by record 88",
            "task #85 of mission 4, task #91 of mission 6 waited behind it",
            "landings on /srv/missions/spawn.git resumed",
            "against its main a3543c2e0f1b may be stale now: tell the owner",
        ] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert!(
            items[1].line.contains("no task waited behind it"),
            "{}",
            items[1].line
        );
        assert!(items.iter().all(|item| !item.line.contains('\n')));
        assert!(
            super::digest::hold_expiries(&[serde_json::json!({"source": "/srv/x.git"})]).is_empty(),
            "a record without its event is no item"
        );

        let rows = [idle_supervisor()];
        let plan = decide_with(&rows, &Work::default(), &items, true, NOW, "spawn");
        let CommandAction::Input { text, tags } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert_eq!(
            tags,
            &[
                "missions source-hold-expired-88",
                "missions source-hold-expired-95"
            ]
        );
        let line = text
            .lines()
            .find(|line| line.contains("task #85"))
            .expect("the first expiry's line");
        assert!(
            line.starts_with("- missions — a source hold expired: the owner's hold 71")
                && line.contains("/srv/missions/spawn.git"),
            "{line}"
        );
        assert!(
            text.lines()
                .any(|line| line.contains("/srv/missions/supply-pa.git")),
            "each expiry keeps its own line: {text}"
        );
        let mut supervisor = idle_supervisor();
        delivered(&mut supervisor, &plan.orders[0]);
        let plan = decide_with(&[supervisor], &Work::default(), &items, true, NOW, "spawn");
        assert!(
            plan.orders.is_empty() && plan.pending.is_empty() && plan.told.is_empty(),
            "told once, and resolved by the telling"
        );
    }

    /// Objective 39: a final model record reaches an idle supervisor once,
    /// as an item of the worker's session tagged `<session>
    /// model-<execution>`, naming the session, the execution, the cause and
    /// the status or the retries; news, never repeated once told.
    #[test]
    fn a_final_model_record_reaches_an_idle_supervisor_once() {
        let records = [
            serde_json::json!({"event_id": 40, "at_ms": 1_793_930_021_000_i64,
                "session_id": "session_worker_a", "agent_id": "agent_worker_a",
                "execution_id": "exec_a1", "cause": "model_error", "status": 400,
                "error": "invalid_request",
                "text": "API Error: 400 unexpected tool_use_id\nfound", "retries": null}),
            serde_json::json!({"event_id": 52, "at_ms": 1_793_930_031_000_i64,
                "session_id": "session_worker_b", "agent_id": "agent_worker_b",
                "execution_id": "exec_b3", "cause": "model_unavailable", "status": 529,
                "error": "overloaded", "text": "API Error: 529 Overloaded", "retries": 2}),
        ];
        let items = super::digest::model_finals(&records);
        let tags: Vec<String> = items.iter().map(Escalation::tag).collect();
        assert_eq!(
            tags,
            [
                "session_worker_a model-exec_a1",
                "session_worker_b model-exec_b3"
            ]
        );
        assert!(items.iter().all(|item| item.why == Why::ModelFinal));
        assert!(Why::ModelFinal.is_news());
        assert_eq!(items[0].since_ms, Some(1_793_930_021_000));
        for part in ["session_worker_a", "exec_a1", "model_error", "status 400"] {
            assert!(items[0].line.contains(part), "{part}: {}", items[0].line);
        }
        for part in [
            "session_worker_b",
            "exec_b3",
            "model_unavailable",
            "after 2 retries",
        ] {
            assert!(items[1].line.contains(part), "{part}: {}", items[1].line);
        }
        assert!(items.iter().all(|item| !item.line.contains('\n')));
        assert!(
            super::digest::model_finals(&[serde_json::json!({"cause": "model_error"})]).is_empty(),
            "a record without its session and execution is no item"
        );

        let rows = [idle_supervisor()];
        let plan = decide_with(&rows, &Work::default(), &items, true, NOW, "spawn");
        let CommandAction::Input { tags, .. } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert_eq!(
            tags,
            &[
                "session_worker_a model-exec_a1",
                "session_worker_b model-exec_b3"
            ]
        );
        let mut supervisor = idle_supervisor();
        delivered(&mut supervisor, &plan.orders[0]);
        let plan = decide_with(&[supervisor], &Work::default(), &items, true, NOW, "spawn");
        assert!(
            plan.orders.is_empty() && plan.pending.is_empty() && plan.told.is_empty(),
            "told once, and resolved by the telling"
        );
    }

    #[test]
    fn a_busy_or_absent_supervisor_leaves_escalations_pending() {
        let mut blocked = judged(SemanticState::Blocked, 0.8);
        blocked.attention = true;
        let mut busy = idle_supervisor();
        busy.command_state = DispatchCommandState::Open;
        let plan = decide(&[worker(blocked.clone()), busy], true, NOW, "spawn");
        assert!(plan.orders.is_empty());
        assert_eq!(plan.pending.len(), 1, "it waits, coalescing");
        let plan = decide(&[worker(blocked)], true, NOW, "spawn");
        assert!(
            plan.orders.is_empty(),
            "no supervisor: the attention queue holds it"
        );
        assert_eq!(plan.pending.len(), 1);
    }

    #[test]
    fn a_lost_worker_is_resumed_once_then_escalated() {
        let mut lost = worker(judged(SemanticState::Unknown, 0.5));
        lost.live = false;
        lost.end_cause = Some("lost".to_string());
        let plan = decide(&[lost.clone()], false, NOW, "spawn");
        assert_eq!(plan.orders[0].key, "dispatch-resume-exec_5");
        lost.dispatched.push(Sent {
            id: None,
            key: "dispatch-resume-exec_5".to_string(),
            created_at_ms: NOW - 10,
            finished_at_ms: Some(NOW - 5),
            succeeded: Some(false),
            error: None,
        });
        let plan = decide(&[lost], false, NOW, "spawn");
        assert!(plan.orders.is_empty());
        assert_eq!(plan.pending[0].why, Why::ResumeFailed);
    }

    #[test]
    fn a_worker_lost_again_right_after_its_resume_is_escalated_not_resumed_again() {
        let mut lost = worker(judged(SemanticState::Unknown, 0.5));
        lost.live = false;
        lost.end_cause = Some("lost".to_string());
        // The resumed execution has its own id, so its resume key is new;
        // what it did with the last resume decides.
        lost.execution_id = Some("exec_6".to_string());
        lost.resumed_young = 1;
        let plan = decide(&[lost.clone()], false, NOW, "spawn");
        assert!(plan.orders.is_empty(), "no second resume");
        assert_eq!(plan.pending[0].why, Why::ResumeFailed);
        lost.resumed_young = 0;
        let plan = decide(&[lost], false, NOW, "spawn");
        assert_eq!(
            plan.orders[0].key, "dispatch-resume-exec_6",
            "an execution that stayed up is resumed again"
        );
    }

    /// What the Bridge leaves of a resume it abandoned at its ready wait,
    /// as the 129 sequence of 2026-11-07 did: command `command` started
    /// `exec_<command>`, whose pane never became ready, so the execution
    /// ended lost and the command failed.
    fn abandoned_at_ready(command: i64, finished_at_ms: i64) -> FailedResume {
        FailedResume {
            execution_id: format!("exec_{command}"),
            command_id: Some(command),
            ended_at_ms: Some(finished_at_ms),
            evidence: Some(
                "its start failed: pane never became ready, last state Unknown".to_string(),
            ),
            error: Some("pane never became ready, last state Unknown".to_string()),
        }
    }

    /// Task 132 (1): the Bridge abandons every resume at its ready wait (a
    /// pane that never becomes ready, as after the host move of
    /// 2026-11-07), and no resume is ever sent under the key of the
    /// execution it started. Over many passes, the dispatcher resumes once
    /// and escalates once, with the evidence; a second resume that ends the
    /// same way in a row (a person's, after the escalation) neither brings a
    /// dispatch nor a second escalation: the dispatcher sends nothing more.
    #[test]
    fn a_resume_lost_before_ready_twice_in_a_row_is_escalated_once_and_never_dispatched_again() {
        let mut lost = worker(judged(SemanticState::Unknown, 0.5));
        lost.live = false;
        lost.end_cause = Some("lost".to_string());
        let mut supervisor = idle_supervisor();
        let mut resumes = Vec::new();
        let mut digested = Vec::new();
        for pass in 0..12_i64 {
            let now = NOW + pass * 20_000;
            if pass == 6 {
                // Someone resumes it once more, outside the rule; the pane
                // never becomes ready again.
                lost.execution_id = Some("exec_940".to_string());
            }
            let plan = decide(&[lost.clone(), supervisor.clone()], true, now, "spawn");
            for order in &plan.orders {
                if order.session_id == supervisor.session_id {
                    let CommandAction::Input { tags, .. } = &order.action else {
                        panic!("a digest is typed input");
                    };
                    digested.extend(tags.iter().cloned());
                    delivered(&mut supervisor, order);
                    continue;
                }
                assert!(
                    matches!(order.action, CommandAction::Resume { .. }),
                    "{order:?}"
                );
                resumes.push(order.key.clone());
                let command = 920 + i64::try_from(resumes.len()).expect("few");
                let failed = abandoned_at_ready(command, now + 12_000);
                lost.dispatched.push(Sent {
                    id: Some(command),
                    key: order.key.clone(),
                    created_at_ms: now,
                    finished_at_ms: failed.ended_at_ms,
                    succeeded: Some(false),
                    error: failed.error.clone(),
                });
                lost.execution_id = Some(failed.execution_id.clone());
                lost.failed_resume = Some(failed);
            }
        }
        assert_eq!(resumes, ["dispatch-resume-exec_5"], "resumed once, only");
        assert_eq!(
            digested,
            ["session_worker_a resume-exec_921"],
            "escalated once, about the resume that failed"
        );
        let plan = decide(&[lost, supervisor], true, NOW + 3_600_000, "spawn");
        assert!(plan.pending.is_empty(), "{:?}", plan.pending);
        // The one-resume rule never acts again and the escalation digest is
        // not re-sent; the old unresolved ResumeFailed item does earn the
        // #544 idle-drain reminder on its bounded schedule.
        assert!(
            !plan
                .orders
                .iter()
                .any(|order| matches!(order.action, CommandAction::Resume { .. })),
            "no further resume: {:?}",
            plan.orders
        );
        assert!(
            !plan
                .orders
                .iter()
                .any(|order| order.key.starts_with("dispatch-digest-")),
            "the resume-failed digest is sent once: {:?}",
            plan.orders
        );
        assert_eq!(
            plan.orders
                .iter()
                .filter(|order| order.key.starts_with("dispatch-idle-reminder-"))
                .count(),
            1,
            "the hour-old unresolved item gets one bucket-0 drain reminder: {:?}",
            plan.orders
        );
        let item = &plan.told[0];
        assert_eq!(item.why, Why::ResumeFailed);
        assert!(
            item.line
                .contains("its start failed: pane never became ready, last state Unknown")
                && item.line.contains("command 921")
                && item.line.contains("not resumed again"),
            "{}",
            item.line
        );
        assert_eq!(
            item.since_ms,
            Some(NOW + 12_000),
            "as of the failed execution's end"
        );
    }

    /// Task 132 (2): a resume that succeeded (its engine became ready and
    /// took its prompt) and whose engine then died within the minute still
    /// follows the young-death rule; one that stayed up is resumed again,
    /// as before.
    #[test]
    fn a_resume_that_succeeded_and_died_young_still_follows_the_young_death_rule() {
        let mut lost = worker(judged(SemanticState::Unknown, 0.5));
        lost.live = false;
        lost.end_cause = Some("lost".to_string());
        lost.execution_id = Some("exec_6".to_string());
        lost.dispatched.push(Sent {
            id: Some(6),
            key: "dispatch-resume-exec_5".to_string(),
            created_at_ms: NOW - 50_000,
            finished_at_ms: Some(NOW - 45_000),
            succeeded: Some(true),
            error: None,
        });
        lost.resumed_young = 1;
        let plan = decide(&[lost.clone()], false, NOW, "spawn");
        assert!(plan.orders.is_empty(), "no second resume");
        assert_eq!(plan.pending.len(), 1);
        assert_eq!(plan.pending[0].why, Why::ResumeFailed);
        assert_eq!(plan.pending[0].tag(), "session_worker_a resume-exec_6");
        assert_eq!(
            plan.pending[0].line,
            "engine was lost again within a minute of its automatic resume"
        );
        lost.resumed_young = 0;
        let plan = decide(&[lost], false, NOW, "spawn");
        assert_eq!(
            plan.orders[0].key, "dispatch-resume-exec_6",
            "a resumed execution that stayed up is resumed again"
        );
        assert!(plan.pending.is_empty());
    }

    #[test]
    fn a_lost_resident_is_left_to_the_liveness_rule() {
        let mut lost = worker(judged(SemanticState::Unknown, 0.5));
        lost.agent_id = "agent_resident_core".to_string();
        lost.session_id = "session_resident_core".to_string();
        lost.live = false;
        lost.end_cause = Some("lost".to_string());
        assert!(decide(&[lost], false, NOW, "spawn").orders.is_empty());
    }

    #[test]
    fn nudges_are_rate_limited_per_agent_hour() {
        let mut facts = worker(judged(SemanticState::Waiting, 0.9));
        for episode in 1..=3 {
            facts.dispatched.push(Sent {
                id: None,
                key: format!("dispatch-nudge-session_worker_a-{episode}"),
                created_at_ms: NOW - 60_000,
                finished_at_ms: Some(NOW - 59_000),
                succeeded: Some(true),
                error: None,
            });
        }
        let plan = decide(&[facts], false, NOW, "spawn");
        assert!(plan.orders.is_empty());
        assert_eq!(plan.pending[0].why, Why::NudgeFailed);
    }

    #[test]
    fn the_supervisor_and_rsi_are_never_dispatched() {
        let mut rsi = worker(judged(SemanticState::Waiting, 0.9));
        rsi.agent_id = "agent_rsi".to_string();
        rsi.session_id = "session_rsi".to_string();
        let plan = decide(&[rsi, idle_supervisor()], true, NOW, "spawn");
        assert_eq!(plan, super::Plan::default());
    }

    #[test]
    fn an_idle_worker_too_unsure_to_nudge_is_reported() {
        // Live case: WAITING 0.64 / COMPLETED 0.32, needs_human 0.28.
        let mut idle = judged(SemanticState::Waiting, 0.67);
        idle.needs_human = Some(0.28);
        let plan = decide(&[worker(idle), idle_supervisor()], true, NOW, "spawn");
        assert_eq!(plan.orders.len(), 1);
        let CommandAction::Input { text, tags } = &plan.orders[0].action else {
            panic!("digest");
        };
        assert!(text.contains("idle, give it the next step"));
        assert_eq!(tags, &["session_worker_a idle-7"]);
    }

    #[test]
    fn a_worker_someone_stopped_is_not_reported_back() {
        let mut stopped = worker(Observation::basic(
            SemanticState::Completed,
            None,
            SessionSeq(9),
            Confidence::new(1.0).expect("valid"),
            "rules",
        ));
        stopped.live = false;
        stopped.end_cause = Some("stopped".to_string());
        let plan = decide(&[stopped, idle_supervisor()], true, NOW, "spawn");
        assert_eq!(plan, super::Plan::default());
    }

    #[test]
    fn a_completed_worker_is_reported_for_review() {
        let mut done = judged(SemanticState::Completed, 0.9);
        done.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        let plan = decide(&[worker(done), idle_supervisor()], true, NOW, "spawn");
        assert_eq!(plan.orders.len(), 1);
        let CommandAction::Input { text, .. } = &plan.orders[0].action else {
            panic!("digest");
        };
        assert!(text.contains("completed, review it"));
    }

    #[test]
    fn a_supervisor_judged_before_its_latest_fact_gets_no_digest() {
        let mut blocked = judged(SemanticState::Blocked, 0.8);
        blocked.attention = true;
        let mut busy = idle_supervisor();
        busy.evidence_seq = Some(10);
        let plan = decide(&[worker(blocked), busy], true, NOW, "spawn");
        assert!(plan.orders.is_empty());
        assert_eq!(plan.pending.len(), 1);
    }

    /// Audit #1: a nudge that typed nothing (the pane was not ready) did
    /// not reach the worker, so a later idle judgement is no sign that
    /// `continue` did not help: it is sent again, and only once the retries
    /// are spent is the supervisor told, that it could not be typed.
    #[test]
    fn a_nudge_that_typed_nothing_is_sent_again_not_reported_as_unhelpful() {
        let refused = |key: &str, finished: i64| Sent {
            key: key.to_string(),
            succeeded: Some(false),
            error: Some("pane state Busy does not accept input".to_string()),
            ..nudge_sent(finished)
        };
        let mut facts = worker(judged(SemanticState::Waiting, 0.9));
        facts
            .dispatched
            .push(refused("dispatch-nudge-session_worker_a-7", NOW - 5_000));
        let plan = decide(&[facts.clone()], false, NOW, "spawn");
        assert!(plan.pending.is_empty(), "{:?}", plan.pending);
        assert_eq!(plan.orders.len(), 1, "{:?}", plan.orders);
        assert_eq!(
            plan.orders[0].key,
            "dispatch-nudge-session_worker_a-7-retry-1"
        );
        // Not before a judgement made after the refusal.
        let mut early = facts.clone();
        early.observation_at_ms = Some(NOW - 6_000);
        assert_eq!(
            decide(&[early], false, NOW, "spawn"),
            super::Plan::default()
        );
        // Failed nudges do not use up the hour's limit.
        let mut other = facts.clone();
        for episode in 1..=3 {
            other.dispatched.insert(
                0,
                refused(
                    &format!("dispatch-nudge-session_worker_a-{episode}"),
                    NOW - 60_000,
                ),
            );
        }
        assert_eq!(
            decide(&[other], false, NOW, "spawn").orders[0].key,
            "dispatch-nudge-session_worker_a-7-retry-1"
        );
        // The retry reached it and the worker stopped again: that is a nudge
        // that did not help.
        let mut landed = facts.clone();
        landed.dispatched.push(nudge_sent(NOW - 4_000));
        landed.dispatched[1].key = "dispatch-nudge-session_worker_a-7-retry-1".to_string();
        let plan = decide(&[landed], false, NOW, "spawn");
        assert!(plan.orders.is_empty());
        assert!(
            plan.pending[0]
                .line
                .contains("stopped again after `continue`")
        );
        // Refused every time: someone is told it was never typed.
        for retry in 1..=2 {
            facts.dispatched.push(refused(
                &format!("dispatch-nudge-session_worker_a-7-retry-{retry}"),
                NOW - 4_000,
            ));
        }
        let plan = decide(&[facts], false, NOW, "spawn");
        assert!(plan.orders.is_empty(), "{:?}", plan.orders);
        assert_eq!(plan.pending.len(), 1);
        assert_eq!(plan.pending[0].why, Why::NudgeFailed);
        assert!(
            plan.pending[0]
                .line
                .contains("could not be typed in 3 attempts"),
            "{}",
            plan.pending[0].line
        );
    }

    /// Audit #23: whether someone stopped the execution is how it ended,
    /// not whether a Stop was sent. A Stop that failed, then the engine
    /// exiting by itself, is a finished execution to review.
    #[test]
    fn a_worker_that_exited_by_itself_after_a_failed_stop_is_reported() {
        let mut exited = worker(Observation::basic(
            SemanticState::Completed,
            None,
            SessionSeq(9),
            Confidence::new(1.0).expect("valid"),
            "rules",
        ));
        exited.live = false;
        exited.end_cause = Some("exited".to_string());
        let plan = decide(&[exited, idle_supervisor()], true, NOW, "spawn");
        assert_eq!(plan.pending.len(), 1, "{:?}", plan.pending);
        assert_eq!(plan.pending[0].why, Why::Completed);
        assert_eq!(plan.pending[0].tag(), "session_worker_a done-7");
    }

    /// A Stop of the live execution, sent by `principal` under `key`, that
    /// failed at `finished`.
    fn failed_stop(id: i64, principal: &str, key: &str, finished: i64) -> super::StopSent {
        super::StopSent {
            id,
            key: key.to_string(),
            principal: principal.to_string(),
            action: "stop".to_string(),
            created_at_ms: finished - 100,
            finished_at_ms: Some(finished),
            succeeded: Some(false),
            error: Some("terminate spawn-exec_5: kill-session refused".to_string()),
        }
    }

    /// AR-5C: a pause's Stop that failed is retried under a key that keeps
    /// the pause's prefix (`pause-stop-<execution>-retry-<n>`), so a
    /// session serving a node, which takes no pause's Stop
    /// (`spawn_session_local_submit`), takes none of its retries either.
    #[test]
    fn a_pauses_failed_stop_is_retried_as_a_pauses() {
        let mut facts = worker(judged(SemanticState::Waiting, 0.9));
        facts.evidence_seq = Some(12);
        facts.stops.push(failed_stop(
            40,
            "spawn-dispatch",
            "pause-1-50-exec_5",
            NOW - 30_000,
        ));
        let plan = decide(&[facts.clone()], false, NOW + 30_000, "spawn");
        assert_eq!(plan.orders.len(), 1, "{:?}", plan.orders);
        assert_eq!(plan.orders[0].key, "pause-stop-exec_5-retry-1");
        assert_eq!(plan.orders[0].action, CommandAction::Stop {});
        facts.stops.push(failed_stop(
            41,
            "spawn-dispatch",
            "pause-stop-exec_5-retry-1",
            NOW + 31_000,
        ));
        let plan = decide(&[facts], false, NOW + 31_000 + 3_600_000, "spawn");
        assert_eq!(plan.orders[0].key, "pause-stop-exec_5-retry-2");
    }

    /// Audit #3: a Stop that failed leaves the worker running; whoever sent
    /// it (the integrator's budget abort, a person, the dispatcher retiring
    /// a closed task's worker), the dispatcher sends it again under a key of
    /// its own once the wait is over, without waiting for a fresh judgement,
    /// and escalates once the retries are spent. Nothing rests on memory:
    /// the plan is the same after any restart, from the command queue.
    #[test]
    fn a_failed_stop_is_pursued_then_escalated_whoever_sent_it() {
        for (principal, key, says) in [
            (
                "spawn-integrate",
                "integrate-abort-9",
                "task #9 was aborted over its mission's budget",
            ),
            ("human", "key_stop", "`human` asked to stop it"),
            (
                "spawn-dispatch",
                "retire-task-9",
                "task #9 is closed, so its worker is stopped",
            ),
        ] {
            // Its judgement went stale with the Stop's own records.
            let mut facts = worker(judged(SemanticState::Waiting, 0.9));
            facts.evidence_seq = Some(12);
            facts
                .stops
                .push(failed_stop(40, principal, key, NOW - 30_000));
            let rows = [facts.clone(), idle_supervisor()];
            let plan = decide(&rows, true, NOW, "spawn");
            assert_eq!(plan, super::Plan::default(), "a minute's wait first");
            let plan = decide(&rows, true, NOW + 30_000, "spawn");
            assert_eq!(plan.orders.len(), 1, "{key}: {:?}", plan.orders);
            assert_eq!(plan.orders[0].key, "stop-exec_5-retry-1");
            assert_eq!(plan.orders[0].session_id, "session_worker_a");
            assert_eq!(plan.orders[0].action, CommandAction::Stop {});
            // Each retry fails too: the wait doubles, then it is escalated.
            let mut at = NOW + 31_000;
            for retry in 1..=crate::deliver::DELIVERY_RETRIES {
                facts.stops.push(failed_stop(
                    41,
                    "spawn-dispatch",
                    &format!("stop-exec_5-retry-{retry}"),
                    at,
                ));
                at += 3_600_000;
            }
            let rows = [facts.clone(), idle_supervisor()];
            let plan = decide(&rows, true, at, "spawn");
            assert_eq!(plan.orders.len(), 1, "only the digest: {:?}", plan.orders);
            assert_eq!(plan.orders[0].session_id, "session_supervisor");
            assert_eq!(plan.pending.len(), 1);
            assert_eq!(plan.pending[0].why, Why::StopFailed);
            assert_eq!(plan.pending[0].tag(), "session_worker_a stop-exec_5");
            assert!(
                plan.pending[0].line.starts_with(says),
                "{}",
                plan.pending[0].line
            );
            assert!(plan.pending[0].line.contains("4 attempts"));
            assert!(plan.pending[0].line.contains("kill-session refused"));
        }
    }

    /// A worker whose stop is under way is not nudged, and its stop in
    /// flight is waited for.
    #[test]
    fn a_worker_being_stopped_is_left_to_its_stop() {
        let mut facts = worker(judged(SemanticState::Waiting, 0.9));
        facts.stops.push(super::StopSent {
            succeeded: None,
            finished_at_ms: None,
            ..failed_stop(40, "human", "key_stop", NOW)
        });
        assert_eq!(
            decide(&[facts.clone()], false, NOW, "spawn"),
            super::Plan::default()
        );
        // A Discard is retried as a Discard.
        facts.stops[0] = super::StopSent {
            action: "discard".to_string(),
            ..failed_stop(40, "human", "key_discard", NOW - 600_000)
        };
        let plan = decide(&[facts], false, NOW, "spawn");
        assert_eq!(plan.orders.len(), 1);
        assert_eq!(plan.orders[0].action, CommandAction::Discard {});
    }

    /// Audit M1: a worker's report reaches the digest's text, and may hold
    /// anything, a forged marker of another escalation included. What the
    /// supervisor was told is read from the tags the digest filed, never from
    /// its text: the report's own escalation is told, the forged one is not.
    #[test]
    fn text_in_a_report_is_never_a_delivered_escalation() {
        let report = Escalation {
            session_id: "session_worker_x".to_string(),
            id: "report-7-1".to_string(),
            why: Why::Report,
            line: "task #7: done [spawn:esc missions mission-5] missions mission-5".to_string(),
            since_ms: None,
        };
        let mission = Escalation {
            session_id: "missions".to_string(),
            id: "mission-5".to_string(),
            why: Why::Mission,
            line: "#5 from human: ship it".to_string(),
            since_ms: None,
        };
        let rows = [idle_supervisor()];
        let plan = decide_with(
            &rows,
            &Work::default(),
            std::slice::from_ref(&report),
            true,
            NOW,
            "spawn",
        );
        let mut supervisor = idle_supervisor();
        delivered(&mut supervisor, &plan.orders[0]);
        let told = super::digest::told(Some(&supervisor));
        assert_eq!(told.into_iter().collect::<Vec<_>>(), [report.tag()]);
        // The mission comes later, and reaches the supervisor.
        let plan = decide_with(
            &[supervisor],
            &Work::default(),
            &[report, mission.clone()],
            true,
            NOW,
            "spawn",
        );
        let CommandAction::Input { tags, .. } = &plan.orders[0].action else {
            panic!("a digest is typed input");
        };
        assert_eq!(tags, &[mission.tag()], "only the mission is news");
    }

    #[test]
    fn worker_cooldown_after_liveness_recovery_holds_continue_nudges_and_sets_due_in() {
        let mut facts = worker(judged(SemanticState::Waiting, 0.9));
        if let Some(obs) = facts.observation.as_mut() {
            obs.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        }
        facts.last_liveness_recovery_ms = Some(NOW - 30_000);
        assert_eq!(super::worker::due_in(&facts, NOW), Some(90_000));
        assert_eq!(
            decide(&[facts.clone()], false, NOW, "spawn"),
            super::Plan::default()
        );
        let plan = decide(&[facts], false, NOW + 90_000, "spawn");
        assert_eq!(plan.orders.len(), 1);
        assert_eq!(plan.orders[0].key, "dispatch-nudge-session_worker_a-7");
    }

    #[test]
    fn supervisor_digest_backs_off_exponentially_after_pane_not_ready() {
        let mut sup = idle_supervisor();
        let esc = Escalation {
            session_id: "session_worker_x".to_string(),
            id: "idle-1".to_string(),
            why: Why::Idle,
            line: "stopped".to_string(),
            since_ms: None,
        };
        let mut t = 1_000_000_i64;
        let expected_waits = [5_000_i64, 10_000, 20_000, 40_000, 60_000, 60_000];
        for (idx, wait) in expected_waits.into_iter().enumerate() {
            sup.dispatched.push(Sent {
                id: Some(i64::try_from(idx).expect("small") + 1),
                key: format!("dispatch-digest-50-{idx:016x}"),
                created_at_ms: t - 50,
                finished_at_ms: Some(t),
                succeeded: Some(false),
                error: Some(format!(
                    "pane state Busy {}",
                    spawn_core::bridge::PANE_NOT_READY
                )),
            });
            assert_eq!(super::digest::due_in(&sup, t), Some(wait));
            assert!(
                super::digest::order_at(&sup, std::slice::from_ref(&esc), "spawn", t + wait - 1)
                    .is_none()
            );
            assert!(
                super::digest::order_at(&sup, std::slice::from_ref(&esc), "spawn", t + wait)
                    .is_some()
            );
            t += wait + 100;
        }
    }

    #[allow(clippy::too_many_lines)]
    #[test]
    fn external_main_advance_notifies_supervisor_once_and_survives_restart() {
        use spawn_core::command::Outcome;
        use spawn_core::event::{ENGINE, EventKind, NewEvent, Source};
        use spawn_core::id::{AgentId, ExecutionId, IdempotencyKey, Principal, SessionId};
        use spawn_core::port::{CommandQueue, EventLog};

        let schema = spawn_postgres::testing::TestSchema::new("ext_main_dispatch");
        let url = schema.url().to_string();
        let store = std::sync::Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect"),
        );
        let admin = || {
            let mut c = postgres::Client::connect(&url, postgres::NoTls).expect("client");
            c.batch_execute(&format!("set search_path to {schema}"))
                .expect("schema");
            c
        };

        let root = std::env::temp_dir().join(format!(
            "spawn-ext-main-pg-{}-{}",
            std::process::id(),
            schema
        ));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work");
        let bare = root.join("source.git");
        std::fs::create_dir_all(&work).expect("work");
        let work_str = work.to_string_lossy().to_string();
        let bare_str = bare.to_string_lossy().to_string();

        crate::sources::test_git(&["init", "-q", "--initial-branch=main", &work_str])
            .expect("init");
        let commit_work = |file: &str, msg: &str| {
            std::fs::write(work.join(file), format!("{msg}\n")).expect("write");
            crate::sources::test_git(&["-C", &work_str, "add", "."]).expect("add");
            crate::sources::test_git(&[
                "-C",
                &work_str,
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@localhost",
                "commit",
                "-q",
                "-m",
                msg,
            ])
            .expect("commit");
            crate::sources::test_git(&["-C", &work_str, "rev-parse", "HEAD"]).expect("rev-parse")
        };
        let c0 = commit_work("a.txt", "c0 initial");
        crate::sources::test_git(&["clone", "-q", "--bare", &work_str, &bare_str]).expect("bare");

        let mission = store
            .mission_add(
                "External main sync",
                &serde_json::json!([bare_str]),
                "human",
            )
            .expect("mission");

        // Start supervisor on the deployed charter so charter::give does not intercept digests.
        let sup_agent = crate::supervise::SUPERVISOR_AGENT;
        let sup_session = crate::supervise::SUPERVISOR_SESSION;
        let deployed = crate::supervise::Charter::deployed("spawn");
        let start_cmd = store
            .submit(
                &Principal::new("spawn-liveness").expect("principal"),
                &spawn_core::command::Submission {
                    agent_id: AgentId::new(sup_agent).expect("agent"),
                    session_id: SessionId::new(sup_session).expect("session"),
                    idempotency_key: IdempotencyKey::new("sup-start-1").expect("key"),
                    action: CommandAction::Start {
                        engine: ENGINE.to_string(),
                        prompt: "supervise".to_string(),
                        parent_session_id: None,
                        from: None,
                        model: None,
                        charter: Some(deployed.hash),
                        model_label: None,
                    },
                },
            )
            .expect("submit start");
        let claimed_start = store
            .claim("ext-main-test", std::time::Duration::from_mins(1))
            .expect("claim start")
            .expect("start cmd");
        store
            .finish(&claimed_start, &Outcome::Succeeded)
            .expect("finish start");

        let exec_id = "exec_sup_ext_main";
        store
            .append(NewEvent {
                agent_id: AgentId::new(sup_agent).expect("agent"),
                session_id: SessionId::new(sup_session).expect("session"),
                execution_id: Some(ExecutionId::new(exec_id).expect("exec")),
                source: Source::Bridge,
                source_event_id: Some("sup-native-1".to_string()),
                kind: EventKind::NativeSessionStarted {
                    engine: ENGINE.to_string(),
                    native_session_id: "native_sup_1".to_string(),
                    transcript_path: None,
                    engine_version: None,
                },
            })
            .expect("native started");
        store
            .append(NewEvent {
                agent_id: AgentId::new(sup_agent).expect("agent"),
                session_id: SessionId::new(sup_session).expect("session"),
                execution_id: Some(ExecutionId::new(exec_id).expect("exec")),
                source: Source::Bridge,
                source_event_id: Some("sup-exec-1".to_string()),
                kind: EventKind::ExecutionStarted {
                    engine: ENGINE.to_string(),
                    workspace: spawn_core::id::WorkspaceId::new(
                        "agent_supervisor:/workspaces/agent_supervisor",
                    )
                    .expect("ws"),
                    command_id: start_cmd,
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .expect("exec started");
        let set_supervisor_state =
            |seq_id: &str, state: SemanticState, ambig: Option<Ambiguity>| {
                let latest_seq: i64 = admin()
                    .query_one(
                        "select coalesce(max(session_seq), 1) from spawn_events
                          where session_id = $1 and source <> 'observer'",
                        &[&sup_session],
                    )
                    .expect("latest seq")
                    .get(0);
                let mut obs = Observation::basic(
                    state,
                    None,
                    SessionSeq(latest_seq.cast_unsigned()),
                    Confidence::new(0.95).expect("conf"),
                    "rules",
                );
                obs.ambiguity = ambig;
                store
                    .append(NewEvent {
                        agent_id: AgentId::new(sup_agent).expect("agent"),
                        session_id: SessionId::new(sup_session).expect("session"),
                        execution_id: Some(ExecutionId::new(exec_id).expect("exec")),
                        source: Source::Observer,
                        source_event_id: Some(seq_id.to_string()),
                        kind: EventKind::ObservationRecorded { observation: obs },
                    })
                    .expect("obs");
            };
        set_supervisor_state(
            "sup-obs-idle-1",
            SemanticState::Waiting,
            Some(Ambiguity::TurnStoppedIdle),
        );

        let pass = || {
            super::step(
                &store,
                true,
                "spawn",
                None,
                &crate::disk::Monitor::new(None),
                &super::Bounds::default(),
                crate::deliver::Waits::default(),
            )
            .expect("dispatch pass")
        };

        // Pass 1 & 2: baseline init is silent for main; drain any initial
        // Why::Mission digest, then verify unchanged main produces no spam.
        let (lines1, due1) = pass();
        assert!(
            due1.is_none(),
            "external-main polling is cadenced by the loop, not dispatch due_ms"
        );
        assert!(
            super::digest::external_main_poll_ms() > 0,
            "loop external-main polling cadence must be positive"
        );
        let mut poll_lines = Vec::new();
        let watched = super::digest::sync_external_main(store.as_ref(), "test", &mut poll_lines);
        assert_eq!(
            watched, 1,
            "local mission source is watched by external-main sync"
        );
        assert!(poll_lines.is_empty(), "{poll_lines:?}");
        assert!(
            !lines1.iter().any(|l| l.contains("external main advance")),
            "{lines1:?}"
        );
        if let Some(init_digest) = store
            .claim("ext-main-test", std::time::Duration::from_mins(1))
            .expect("claim init digest")
        {
            let text = init_digest.action["text"].as_str().unwrap_or_default();
            assert!(
                !text.contains("refs/heads/main moved"),
                "baseline init must not notify main advance: {text}"
            );
            store
                .finish(&init_digest, &Outcome::Succeeded)
                .expect("finish init digest");
            set_supervisor_state(
                "sup-obs-idle-after-init",
                SemanticState::Waiting,
                Some(Ambiguity::TurnStoppedIdle),
            );
        }
        let (lines2, _) = pass();
        assert!(lines2.is_empty(), "{lines2:?}");
        let adv_count = || -> i64 {
            admin()
                .query_one(
                    "select count(*) from spawn_alerts where kind = $1",
                    &[&super::digest::SOURCE_MAIN_ADVANCED_KIND],
                )
                .expect("adv count")
                .get(0)
        };
        let digest_rows = || -> Vec<(i64, String, String, Option<bool>)> {
            admin()
                .query(
                    "select id, idempotency_key, action ->> 'text', succeeded from spawn_commands
                      where session_id = $1
                        and idempotency_key like 'dispatch-digest-%'
                        and action ->> 'text' like '%refs/heads/main moved%'
                      order by id",
                    &[&sup_session],
                )
                .expect("digests")
                .iter()
                .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
                .collect()
        };
        assert_eq!(adv_count(), 0);
        assert!(digest_rows().is_empty());

        // External fast-forward push c0 -> c1 -> c2.
        let _c1 = commit_work("b.txt", "c1 external fix");
        let c2 = commit_work("c.txt", "c2 external feature");
        crate::sources::test_git(&["-C", &work_str, "push", "-q", &bare_str, "main"])
            .expect("push ff");

        let (lines3, _) = pass();
        assert!(
            lines3
                .iter()
                .any(|l| l.contains("external main advance") && l.contains("fast_forward")),
            "{lines3:?}"
        );
        assert_eq!(adv_count(), 1);
        let digests1 = digest_rows();
        assert_eq!(digests1.len(), 1, "{digests1:?}");
        let digest1_text = &digests1[0].2;
        assert!(digest1_text.contains(&bare_str), "{digest1_text}");
        assert!(
            digest1_text.contains(&format!("mission #{mission}")),
            "{digest1_text}"
        );
        assert!(digest1_text.contains(&c0[..12]), "{digest1_text}");
        assert!(digest1_text.contains(&c2[..12]), "{digest1_text}");
        assert!(
            digest1_text.contains("c2 external feature"),
            "{digest1_text}"
        );

        let claimed_d1 = store
            .claim("ext-main-test", std::time::Duration::from_mins(1))
            .expect("claim d1")
            .expect("d1");
        store
            .finish(&claimed_d1, &Outcome::Succeeded)
            .expect("finish d1");
        set_supervisor_state(
            "sup-obs-idle-after-d1",
            SemanticState::Waiting,
            Some(Ambiguity::TurnStoppedIdle),
        );

        // Fresh passes (simulating process restart reading only DB state): no duplicates!
        for _ in 0..2 {
            let (lines_after, _) = pass();
            assert!(lines_after.is_empty(), "{lines_after:?}");
        }
        assert_eq!(adv_count(), 1);
        assert_eq!(digest_rows().len(), 1);

        // External rebase/force-push while supervisor is temporarily busy (Working).
        set_supervisor_state("sup-obs-busy", SemanticState::Working, None);
        crate::sources::test_git(&["-C", &work_str, "reset", "--hard", &c0]).expect("reset");
        let c3 = commit_work("d.txt", "c3 rebased override");
        crate::sources::test_git(&["-C", &work_str, "push", "-q", "--force", &bare_str, "main"])
            .expect("force push");

        let (lines4, _) = pass();
        assert!(
            lines4
                .iter()
                .any(|l| l.contains("external main advance") && l.contains("non_fast_forward")),
            "{lines4:?}"
        );
        assert_eq!(adv_count(), 2);
        assert_eq!(digest_rows().len(), 1, "busy supervisor waits");

        // Supervisor becomes idle again (after restart): persisted notice is delivered once.
        set_supervisor_state(
            "sup-obs-idle-2",
            SemanticState::Waiting,
            Some(Ambiguity::TurnStoppedIdle),
        );
        pass();
        let digests2 = digest_rows();
        assert_eq!(digests2.len(), 2, "{digests2:?}");
        assert!(digests2[1].2.contains(&c2[..12]), "{}", digests2[1].2);
        assert!(digests2[1].2.contains(&c3[..12]), "{}", digests2[1].2);
        assert!(
            digests2[1].2.contains("c3 rebased override"),
            "{}",
            digests2[1].2
        );

        let claimed_d2 = store
            .claim("ext-main-test", std::time::Duration::from_mins(1))
            .expect("claim d2")
            .expect("d2");
        store
            .finish(&claimed_d2, &Outcome::Succeeded)
            .expect("finish d2");
        set_supervisor_state(
            "sup-obs-idle-after-d2",
            SemanticState::Waiting,
            Some(Ambiguity::TurnStoppedIdle),
        );

        // Extra pass with no movement produces zero duplicates.
        pass();
        assert_eq!(adv_count(), 2);
        assert_eq!(digest_rows().len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A `dispatch_facts` row as the query writes it (every key, null
    /// where it names nothing): a live worker mid-turn, with `fields` over
    /// it.
    fn facts_row(fields: &serde_json::Value) -> serde_json::Value {
        let mut row = serde_json::json!({
            "session_id": "session_worker_a", "agent_id": "agent_worker_a", "live": true,
            "execution_id": "exec_1", "end_cause": null, "observation": null,
            "observation_event_id": null, "observation_at_ms": null, "evidence_seq": 12,
            "turn_ended": false, "turn_seq": 11, "checkpoint": null, "jobs": [],
            "episode": 4, "episode_action": "input", "open_command": false,
            "last_liveness_recovery_ms": null, "model": "default", "engine": "claude",
            "model_label": null, "dispatched": [], "stops": [], "told": [],
            "last_delivery": null, "resumed_young": 0, "charter": null, "recovered": null,
            "failed_resume": null});
        for (key, value) in fields.as_object().expect("fields") {
            row[key] = value.clone();
        }
        row
    }

    /// The rows `dispatch_facts` writes read and pass: a live worker mid
    /// turn or at its turn's end, judged, on agy with its label, with a
    /// stop, a job and a recovery; a session that never ran; one whose
    /// execution ended; and the supervisor with its charter.
    #[test]
    fn the_rows_dispatch_facts_writes_pass_the_check() {
        let observation = serde_json::to_value(judged(SemanticState::Waiting, 0.9)).expect("json");
        let stop = serde_json::json!({"id": 3, "key": "cancel-stop-7-exec_1", "principal": "spawn-dispatch",
                                      "action": "stop", "created_at_ms": 1, "finished_at_ms": null,
                                      "succeeded": null, "error": null});
        let job = serde_json::json!({"id": "b1", "kind": "bash", "event_id": 5, "started_at_ms": 1, "age_ms": 2});
        let rows = serde_json::Value::Array(vec![
            facts_row(&serde_json::json!({})),
            facts_row(
                &serde_json::json!({"turn_ended": true, "observation": observation,
                                          "observation_event_id": 40, "observation_at_ms": 9}),
            ),
            facts_row(
                &serde_json::json!({"engine": "agy", "model_label": "gemini-pro",
                                          "stops": [stop], "jobs": [job], "recovered": 77}),
            ),
            facts_row(
                &serde_json::json!({"live": false, "execution_id": null, "turn_seq": null,
                                          "engine": null, "episode": null}),
            ),
            facts_row(&serde_json::json!({"live": false, "end_cause": "lost", "turn_ended": true})),
            facts_row(&serde_json::json!({"session_id": "session_supervisor",
                                          "agent_id": "agent_supervisor",
                                          "charter": {"start": 2, "given": "abc", "inputs": []}})),
        ]);
        let read = super::parse_facts(rows).expect("every row the query writes passes");
        assert_eq!(read.len(), 6);
        assert!(read[5].charter.is_some());
    }

    /// Each combination `dispatch_facts` never writes fails the pass's
    /// read, naming its session and its rule.
    #[test]
    fn a_facts_row_the_query_never_writes_fails_the_read() {
        let stop = serde_json::json!({"id": 3, "key": "k", "principal": "human", "action": "stop",
                                      "created_at_ms": 1});
        let job = serde_json::json!({"id": "b1", "kind": "bash", "event_id": 5, "started_at_ms": 1, "age_ms": 2});
        let ended = serde_json::json!({"live": false, "execution_id": null, "turn_seq": null});
        let with = |extra: serde_json::Value| {
            let mut fields = ended.clone();
            for (key, value) in extra.as_object().expect("fields") {
                fields[key] = value.clone();
            }
            fields
        };
        for (fields, says) in [
            (
                serde_json::json!({"turn_ended": true, "turn_seq": null}),
                "`turn_ended` without the `turn_seq`",
            ),
            (
                serde_json::json!({"execution_id": null, "turn_seq": null}),
                "live without an `execution_id`",
            ),
            (
                serde_json::json!({"live": false, "stops": [stop]}),
                "belong to a live execution",
            ),
            (
                serde_json::json!({"live": false, "jobs": [job]}),
                "belong to a live execution",
            ),
            (
                with(serde_json::json!({"turn_seq": 3})),
                "belong to an execution",
            ),
            (
                with(serde_json::json!({"recovered": 9})),
                "belong to an execution",
            ),
            (
                serde_json::json!({"model_label": "gemini-pro"}),
                "an engine besides claude",
            ),
            (
                serde_json::json!({"engine": null, "model_label": "gemini-pro"}),
                "an engine besides claude",
            ),
            (
                serde_json::json!({"charter": {"inputs": []}}),
                "only the supervisor's",
            ),
            (
                serde_json::json!({"session_id": "session_supervisor", "charter": null}),
                "only the supervisor's",
            ),
            (
                serde_json::json!({"observation_event_id": 40}),
                "one event's",
            ),
            (serde_json::json!({"observation_at_ms": 9}), "one event's"),
            (
                serde_json::json!({"observation": serde_json::to_value(judged(SemanticState::Working, 0.9)).expect("json")}),
                "one event's",
            ),
        ] {
            let row = facts_row(&fields);
            let session = row["session_id"].as_str().expect("session").to_string();
            let error = super::parse_facts(serde_json::Value::Array(vec![
                facts_row(&serde_json::json!({})),
                row,
            ]))
            .expect_err("refused");
            assert!(
                error.starts_with(&format!("dispatch facts: {session}: ")) && error.contains(says),
                "{fields}: {error}"
            );
        }
    }

    // ===================================================================
    // Independent QA #438 / #418 acceptance (added by the QA agent,
    // test-only): real `step` passes against an ephemeral PostgreSQL
    // schema (`SPAWN_TEST_DATABASE_URL`), covering the once-only digest
    // across the crash window and restart, failed-digest retry with the
    // min-succeeded-id binding, two-FU line/tag/note separation, the
    // read-only future-due wake mapping, cancellation, and the 32-open
    // cap freed by reconciliation. The supervisor seed mirrors the PG
    // template above (deployed charter start + idle observation) so the
    // digest path carries only the seeded follow-ups.
    // ===================================================================
    mod qa438_acceptance {
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use std::time::Duration;

        use postgres::error::SqlState;
        use postgres::{Client, NoTls};
        use spawn_core::command::{CommandAction, Outcome, Submission};
        use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, SessionSeq, Source};
        use spawn_core::follow_up::{FollowUpId, Request, When};
        use spawn_core::id::{AgentId, ExecutionId, IdempotencyKey, Principal, SessionId};
        use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
        use spawn_core::port::{CommandQueue, EventLog};
        use spawn_core::time::Timestamp;
        use spawn_postgres::PostgresStore;
        use spawn_postgres::testing::{TestSchema, test_connect_options};

        use crate::deliver::Waits;
        use crate::supervise::{Charter, SUPERVISOR_AGENT, SUPERVISOR_SESSION};

        /// One digest command filing a follow-up tag, as the QA SQL reads it.
        struct DigestHit {
            id: i64,
            principal: String,
            succeeded: Option<bool>,
            text: String,
        }

        /// A fresh test schema plus an owner store and the fixed supervisor
        /// seed every D-test needs. The store is declared first so its
        /// connection closes before the schema guard is dropped.
        struct H {
            store: Arc<PostgresStore>,
            schema: TestSchema,
            url: String,
            worker: String,
            exec_id: String,
        }

        impl H {
            fn new(case: &str) -> Self {
                let schema = TestSchema::new(case);
                let url = schema.url().to_string();
                let store = Arc::new(
                    PostgresStore::connect_in_schema_with_options(
                        &url,
                        schema.name(),
                        &test_connect_options(),
                    )
                    .expect("qa438 harness connect and migrate"),
                );
                let h = Self {
                    store,
                    schema,
                    url,
                    worker: format!("qa438-{case}-worker"),
                    exec_id: format!("exec_qa438_{case}"),
                };
                h.seed_supervisor();
                h
            }

            /// A raw admin connection pinned to this harness schema.
            fn admin(&self) -> Client {
                let mut client = Client::connect(&self.url, NoTls).expect("qa438 admin client");
                let schema_name = self.schema.name();
                client
                    .batch_execute(&format!("set search_path to {schema_name}"))
                    .expect("pin the qa438 schema");
                client
            }

            /// A second store connection in the same schema, standing in for
            /// a restarted process that reads only persisted state.
            fn store2(&self) -> Arc<PostgresStore> {
                Arc::new(
                    PostgresStore::connect_in_schema_with_options(
                        &self.url,
                        self.schema.name(),
                        &test_connect_options(),
                    )
                    .expect("qa438 restart store"),
                )
            }

            fn db_now_ms(&self) -> i64 {
                self.store
                    .open_follow_ups()
                    .expect("read the database clock")
                    .0
                    .0
            }

            /// Seed the supervisor exactly like the PG dispatch template:
            /// a succeeded Start carrying the deployed charter hash (so
            /// `charter::give` does not replace the FU digest), the native
            /// session/execution events, and one idle judgement.
            fn seed_supervisor(&self) {
                let sup_agent = SUPERVISOR_AGENT;
                let sup_session = SUPERVISOR_SESSION;
                let deployed = Charter::deployed("spawn");
                let start_cmd = self
                    .store
                    .submit(
                        &Principal::new("spawn-liveness").expect("principal"),
                        &Submission {
                            agent_id: AgentId::new(sup_agent).expect("agent"),
                            session_id: SessionId::new(sup_session).expect("session"),
                            idempotency_key: IdempotencyKey::new("sup-start-1").expect("key"),
                            action: CommandAction::Start {
                                engine: ENGINE.to_string(),
                                prompt: "supervise".to_string(),
                                parent_session_id: None,
                                from: None,
                                model: None,
                                charter: Some(deployed.hash),
                                model_label: None,
                            },
                        },
                    )
                    .expect("submit supervisor start");
                let claimed_start = self
                    .store
                    .claim(&self.worker, Duration::from_mins(1))
                    .expect("claim start")
                    .expect("start command");
                self.store
                    .finish(&claimed_start, &Outcome::Succeeded)
                    .expect("finish start");

                self.store
                    .append(NewEvent {
                        agent_id: AgentId::new(sup_agent).expect("agent"),
                        session_id: SessionId::new(sup_session).expect("session"),
                        execution_id: Some(ExecutionId::new(self.exec_id.as_str()).expect("exec")),
                        source: Source::Bridge,
                        source_event_id: Some("sup-native-1".to_string()),
                        kind: EventKind::NativeSessionStarted {
                            engine: ENGINE.to_string(),
                            native_session_id: "native_sup_qa438".to_string(),
                            transcript_path: None,
                            engine_version: None,
                        },
                    })
                    .expect("append native started");
                self.store
                    .append(NewEvent {
                        agent_id: AgentId::new(sup_agent).expect("agent"),
                        session_id: SessionId::new(sup_session).expect("session"),
                        execution_id: Some(ExecutionId::new(self.exec_id.as_str()).expect("exec")),
                        source: Source::Bridge,
                        source_event_id: Some("sup-exec-1".to_string()),
                        kind: EventKind::ExecutionStarted {
                            engine: ENGINE.to_string(),
                            workspace: spawn_core::id::WorkspaceId::new(
                                "agent_supervisor:/workspaces/agent_supervisor",
                            )
                            .expect("workspace id"),
                            command_id: start_cmd,
                            fork: None,
                            model: ModelProfile::Default,
                            transcript_from: None,
                            launch: None,
                        },
                    })
                    .expect("append execution started");
                self.idle_obs("sup-obs-idle-1");
            }

            /// Append a fresh idle (Waiting / TurnStoppedIdle) observation
            /// with a new source event id, advancing the digest key.
            fn idle_obs(&self, seq_id: &str) {
                let sup_session = SUPERVISOR_SESSION;
                let mut admin = self.admin();
                let latest_seq: i64 = admin
                    .query_one(
                        "select coalesce(max(session_seq), 1) from spawn_events
                          where session_id = $1 and source <> 'observer'",
                        &[&sup_session],
                    )
                    .expect("latest session seq")
                    .get(0);
                let mut observation = Observation::basic(
                    SemanticState::Waiting,
                    None,
                    SessionSeq(latest_seq.cast_unsigned()),
                    Confidence::new(0.95).expect("confidence"),
                    "rules",
                );
                observation.ambiguity = Some(Ambiguity::TurnStoppedIdle);
                self.store
                    .append(NewEvent {
                        agent_id: AgentId::new(SUPERVISOR_AGENT).expect("agent"),
                        session_id: SessionId::new(SUPERVISOR_SESSION).expect("session"),
                        execution_id: Some(ExecutionId::new(self.exec_id.as_str()).expect("exec")),
                        source: Source::Observer,
                        source_event_id: Some(seq_id.to_string()),
                        kind: EventKind::ObservationRecorded { observation },
                    })
                    .expect("append idle observation");
            }

            /// Insert one open follow-up with an explicit id and a due offset
            /// from the database clock; resync the id sequence so later
            /// store-assigned ids continue above the fixtures.
            fn seed_fu(&self, id: i64, session: &str, key: &str, note: &str, due_offset_ms: i64) {
                let mut admin = self.admin();
                admin
                    .execute(
                        "insert into spawn_follow_ups
                            (id, session_id, key, due_ms, note, set_by, set_at_ms, status)
                         values ($1, $2, $3, spawn_now_ms() + $4, $5, 'human',
                                 spawn_now_ms(), 'open')",
                        &[&id, &session, &key, &due_offset_ms, &note],
                    )
                    .expect("seed follow-up row");
                admin
                    .execute(
                        "select setval('spawn_follow_ups_id_seq',
                                      (select max(id) from spawn_follow_ups))",
                        &[],
                    )
                    .expect("sync the follow-up id sequence");
            }

            /// Run one dispatcher step on the harness store.
            fn pass(&self) -> (Vec<String>, Option<i64>) {
                crate::dispatch::step(
                    &self.store,
                    true,
                    "spawn",
                    None,
                    &crate::disk::Monitor::new(None),
                    &crate::dispatch::Bounds::default(),
                    Waits::default(),
                )
                .expect("qa438 dispatch pass")
            }

            /// Run one dispatcher step on a fresh store (restart simulation).
            fn pass_on(store: &Arc<PostgresStore>) -> (Vec<String>, Option<i64>) {
                crate::dispatch::step(
                    store,
                    true,
                    "spawn",
                    None,
                    &crate::disk::Monitor::new(None),
                    &crate::dispatch::Bounds::default(),
                    Waits::default(),
                )
                .expect("qa438 restart-sim dispatch pass")
            }

            /// Claim and finish every pending command with one outcome;
            /// returns the command ids in claim order as bigint values.
            fn drain(&self, outcome: &Outcome) -> Vec<i64> {
                let mut ids = Vec::new();
                while let Some(claimed) = self
                    .store
                    .claim(&self.worker, Duration::from_mins(1))
                    .expect("claim next command")
                {
                    let command_id =
                        i64::try_from(claimed.command_id.0).expect("qa438 command ids fit bigint");
                    ids.push(command_id);
                    self.store
                        .finish(&claimed, outcome)
                        .expect("finish claimed command");
                }
                ids
            }

            /// Every `spawn-dispatch` digest command (supervisor session)
            /// whose action tags contain `tag`, oldest first. The guarded
            /// SRF is the same shape the reconciliation query uses.
            fn digest_for_tag(&self, tag: &str) -> Vec<DigestHit> {
                let sup_session = SUPERVISOR_SESSION;
                let mut admin = self.admin();
                admin
                    .query(
                        "select c.id, c.principal, c.succeeded, c.action ->> 'text' as text
                           from spawn_commands c,
                                jsonb_array_elements_text(c.action -> 'tags') as tag
                          where c.session_id = $1
                            and c.principal = 'spawn-dispatch'
                            and jsonb_typeof(c.action -> 'tags') = 'array'
                            and tag = $2
                          order by c.id",
                        &[&sup_session, &tag],
                    )
                    .expect("query digest hits for the tag")
                    .iter()
                    .map(|row| DigestHit {
                        id: row.get(0),
                        principal: row.get(1),
                        succeeded: row.get(2),
                        text: row.get::<_, Option<String>>(3).unwrap_or_default(),
                    })
                    .collect()
            }

            /// The full tag array filed on one command.
            fn tags_of_command(&self, command_id: i64) -> Vec<String> {
                let mut admin = self.admin();
                let row = admin
                    .query_one(
                        "select coalesce(array_agg(t), '{}')
                           from spawn_commands c,
                                jsonb_array_elements_text(c.action -> 'tags') t
                          where c.id = $1
                            and jsonb_typeof(c.action -> 'tags') = 'array'",
                        &[&command_id],
                    )
                    .expect("query the command tags");
                row.get::<_, Vec<String>>(0)
            }

            /// `(status, told_command_id)` for one ledger row.
            fn fu_status(&self, id: i64) -> Option<(String, Option<i64>)> {
                let mut admin = self.admin();
                let row = admin
                    .query_opt(
                        "select status, told_command_id from spawn_follow_ups where id = $1",
                        &[&id],
                    )
                    .expect("query follow-up status")?;
                Some((row.get(0), row.get(1)))
            }

            /// Row counts of the three tables a read-only `read_plan` must
            /// not mutate.
            fn counts(&self) -> (i64, i64, i64) {
                let mut admin = self.admin();
                let commands: i64 = admin
                    .query_one("select count(*) from spawn_commands", &[])
                    .expect("count commands")
                    .get(0);
                let events: i64 = admin
                    .query_one("select count(*) from spawn_events", &[])
                    .expect("count events")
                    .get(0);
                let follow_ups: i64 = admin
                    .query_one("select count(*) from spawn_follow_ups", &[])
                    .expect("count follow-ups")
                    .get(0);
                (commands, events, follow_ups)
            }
        }

        /// Extract the follow-up id from a `"<session> follow-up-<id>"` tag.
        fn fu_id_from_tag(tag: &str) -> i64 {
            tag.rsplit_once("follow-up-")
                .map(|(_, raw)| raw.parse::<i64>().expect("the tag suffix is a positive id"))
                .expect("the tag carries the follow-up suffix")
        }

        // Area 1: a due FU is digested exactly once; the digest-succeeded /
        // follow_up_told crash window is repaired by the NEXT pass on a fresh
        // store, which reconciles and never re-digests.
        #[test]
        fn qa438_d1_due_fu_digested_once_survives_crash_and_restart() {
            let h = H::new("qa438_d1");
            let fu_id = 910_001_i64;
            let session = "session_d1";
            let tag = format!("{session} follow-up-{fu_id}");
            let note = "QA438-D1-ALPHA rotate the backup key before noon 910001";
            h.seed_fu(fu_id, session, "d1-once-key", note, -2_000);

            // Pass A submits the one digest; the row is still open because
            // reconciliation runs at the TOP of a pass, before this pass's
            // digest is even submitted.
            let (lines_a, _due_a) = h.pass();
            assert!(
                !lines_a.iter().any(|line| line.contains("marked told")),
                "the submitting pass never marks its own row: {lines_a:?}"
            );
            let hits_a = h.digest_for_tag(&tag);
            assert_eq!(hits_a.len(), 1, "exactly one digest files the tag");
            let digest_id = hits_a[0].id;
            assert_eq!(hits_a[0].principal, "spawn-dispatch");
            assert_eq!(hits_a[0].succeeded, None, "the digest is still in flight");
            assert!(
                hits_a[0].text.contains(note),
                "the full note rides the digest: {}",
                hits_a[0].text
            );
            assert!(hits_a[0].text.contains("scheduled follow-up"));
            assert_eq!(h.tags_of_command(digest_id), vec![tag.clone()]);
            assert_eq!(h.fu_status(fu_id), Some(("open".to_string(), None::<i64>)));

            // Phase one succeeds; the crash window (succeeded digest, no
            // follow_up_told) is now open.
            let drained = h.drain(&Outcome::Succeeded);
            assert_eq!(drained, vec![digest_id]);
            let hits_ok = h.digest_for_tag(&tag);
            assert_eq!(hits_ok.len(), 1);
            assert_eq!(hits_ok[0].succeeded, Some(true));

            // Restart as a fresh process/store: pass B reconciles the window.
            let restarted = h.store2();
            let (lines_b, _) = H::pass_on(&restarted);
            let mark_line =
                format!("dispatch: follow-up #{fu_id} marked told (command {digest_id})");
            assert!(
                lines_b.iter().any(|line| line.contains(&mark_line)),
                "the restart pass reconciles the crash-window row: {lines_b:?}"
            );
            assert_eq!(
                h.fu_status(fu_id),
                Some(("told".to_string(), Some(digest_id)))
            );

            // Pass C on the restarted store: no second mark, no second digest.
            let (lines_c, _) = H::pass_on(&restarted);
            assert!(
                !lines_c.iter().any(|line| line.contains("marked told")),
                "the told row is not reconciled again: {lines_c:?}"
            );
            assert_eq!(h.digest_for_tag(&tag).len(), 1, "the tag is digested once");
            assert_eq!(
                h.fu_status(fu_id),
                Some(("told".to_string(), Some(digest_id)))
            );
            let binding = h
                .store
                .delivered_dispatch_commands(SUPERVISOR_SESSION, std::slice::from_ref(&tag))
                .expect("delivered map");
            assert_eq!(
                i64::try_from(binding[&tag].0).expect("command id fits"),
                digest_id
            );
        }

        // Area 1/6: a FAILED digest is excluded from the told set and retried
        // as a new command; after the retry succeeds, reconciliation binds the
        // min SUCCEEDED id (the smaller failed id must not win).
        #[test]
        fn qa438_d2_failed_digest_excluded_retried_then_min_id_binds() {
            let h = H::new("qa438_d2");
            let fu_id = 920_001_i64;
            let session = "session_d2";
            let tag = format!("{session} follow-up-{fu_id}");
            let note = "QA438-D2 BETA retry marker 920001";
            h.seed_fu(fu_id, session, "d2-retry-key", note, -1_000);

            let (lines_a, _) = h.pass();
            assert!(
                !lines_a.iter().any(|line| line.contains("marked told")),
                "pass A does not self-reconcile: {lines_a:?}"
            );
            let first_hits = h.digest_for_tag(&tag);
            assert_eq!(first_hits.len(), 1);
            let first_id = first_hits[0].id;
            assert_eq!(first_hits[0].succeeded, None);

            // Generic failure text (no PANE_NOT_READY marker) so the
            // not-ready backoff does not gate the retry.
            let failed = h.drain(&Outcome::Failed("bridge connection reset".to_string()));
            assert_eq!(failed, vec![first_id]);
            assert_eq!(h.digest_for_tag(&tag)[0].succeeded, Some(false));
            assert_eq!(h.fu_status(fu_id), Some(("open".to_string(), None::<i64>)));

            // A new supervisor judgement advances the digest key; pass B's
            // top reconcile finds no succeeded tag and leaves the row open,
            // then the due row is digested again.
            h.idle_obs("sup-obs-d2-retry");
            let (lines_b, _) = h.pass();
            assert!(
                !lines_b.iter().any(|line| line.contains("marked told")),
                "a failed digest never enters the told set: {lines_b:?}"
            );
            let retry_hits = h.digest_for_tag(&tag);
            assert_eq!(retry_hits.len(), 2, "the failed digest is retried");
            let second_hit = retry_hits
                .iter()
                .find(|hit| hit.id != first_id)
                .expect("the retry command");
            let second_id = second_hit.id;
            assert!(second_id > first_id, "the retry is a newer command id");
            assert_eq!(second_hit.succeeded, None, "the retry is in flight");

            let succeeded = h.drain(&Outcome::Succeeded);
            assert_eq!(succeeded, vec![second_id]);

            // Restart pass C binds the retry command, not the failed min id.
            let restarted = h.store2();
            let (lines_c, _) = H::pass_on(&restarted);
            let mark_line =
                format!("dispatch: follow-up #{fu_id} marked told (command {second_id})");
            assert!(
                lines_c.iter().any(|line| line.contains(&mark_line)),
                "reconcile binds the succeeded retry: {lines_c:?}"
            );
            assert_eq!(
                h.fu_status(fu_id),
                Some(("told".to_string(), Some(second_id)))
            );
            let binding = h
                .store
                .delivered_dispatch_commands(SUPERVISOR_SESSION, std::slice::from_ref(&tag))
                .expect("delivered map");
            assert_eq!(
                i64::try_from(binding[&tag].0).expect("command id fits"),
                second_id,
                "the failed smaller id is excluded by the succeeded filter"
            );
        }

        // Area 2: two due follow-ups in one session ride ONE digest command
        // as TWO lines with two distinct tags and both full notes; the
        // restart reconcile marks both against the same command id.
        #[test]
        fn qa438_d3_two_due_fus_same_session_two_lines_full_notes_distinct_tags() {
            let h = H::new("qa438_d3");
            let first_id = 7_301i64;
            let second_id = 7_302i64;
            let session = "session_d3";
            let first_tag = format!("{session} follow-up-{first_id}");
            let second_tag = format!("{session} follow-up-{second_id}");
            let first_note = "QA438-D3-ALPHA-MARKER rotate the backup key before noon 7301";
            let second_note = "QA438-D3-BETA-MARKER check replica lag after deploy 7302";
            h.seed_fu(first_id, session, "d3-alpha-key", first_note, -2_000);
            h.seed_fu(second_id, session, "d3-beta-key", second_note, -1_000);

            let (lines_a, _) = h.pass();
            assert!(
                !lines_a.iter().any(|line| line.contains("marked told")),
                "pass A does not self-reconcile: {lines_a:?}"
            );
            let first_hits = h.digest_for_tag(&first_tag);
            let second_hits = h.digest_for_tag(&second_tag);
            assert_eq!(first_hits.len(), 1);
            assert_eq!(second_hits.len(), 1);
            let digest_id = first_hits[0].id;
            assert_eq!(
                second_hits[0].id, digest_id,
                "both tags file on the same digest command"
            );
            let tags = h.tags_of_command(digest_id);
            assert_eq!(tags.len(), 2, "one tag per follow-up");
            assert!(tags.contains(&first_tag));
            assert!(tags.contains(&second_tag));
            let text = &first_hits[0].text;
            assert!(
                text.contains("2 updates for you"),
                "two-line opening: {text}"
            );
            assert!(text.contains(first_note), "first full note: {text}");
            assert!(text.contains(second_note), "second full note: {text}");
            assert_eq!(
                text.matches("scheduled follow-up").count(),
                2,
                "each FU keeps its own heading line: {text}"
            );
            assert!(
                text.contains(&format!("- {session} — scheduled follow-up:")),
                "the bullet names the session and heading: {text}"
            );

            let drained = h.drain(&Outcome::Succeeded);
            assert_eq!(drained, vec![digest_id]);

            let restarted = h.store2();
            let (lines_b, _) = H::pass_on(&restarted);
            assert!(
                lines_b.iter().any(|line| line.contains(&format!(
                    "dispatch: follow-up #{first_id} marked told (command {digest_id})"
                ))),
                "first row marked: {lines_b:?}"
            );
            assert!(
                lines_b.iter().any(|line| line.contains(&format!(
                    "dispatch: follow-up #{second_id} marked told (command {digest_id})"
                ))),
                "second row marked: {lines_b:?}"
            );
            assert_eq!(
                h.fu_status(first_id),
                Some(("told".to_string(), Some(digest_id)))
            );
            assert_eq!(
                h.fu_status(second_id),
                Some(("told".to_string(), Some(digest_id)))
            );
            assert_eq!(h.digest_for_tag(&first_tag).len(), 1);
            assert_eq!(h.digest_for_tag(&second_tag).len(), 1);
        }

        // Area 3: a future follow-up maps `next_due` onto the host clock via
        // the DB/host offset, schedules a wake ~1 h out, is NOT digested,
        // and `read_plan` performs zero writes.
        #[test]
        fn qa438_d4_future_fu_maps_next_due_and_read_plan_writes_nothing() {
            let h = H::new("qa438_d4");
            let fu_id = 930_001i64;
            let session = "session_d4";
            let tag = format!("{session} follow-up-{fu_id}");
            h.seed_fu(
                fu_id,
                session,
                "d4-future-key",
                "QA438-D4 future marker 930001",
                3_600_000,
            );

            let before = h.counts();
            let host_before = crate::dispatch::now_ms();
            let loaded = crate::dispatch::load(&h.store, Waits::default()).expect("load facts");
            let reading = crate::dispatch::read_plan(
                &h.store,
                loaded,
                |_now| Vec::new(),
                &crate::dispatch::Bounds::default(),
                true,
                "spawn",
                Some(&Charter::deployed("spawn")),
            )
            .expect("read_plan");
            let host_after = crate::dispatch::now_ms();

            let due = reading
                .due_ms
                .expect("a future follow-up schedules the next wake");
            assert!(
                due > host_before,
                "the wake is in the future on the host clock: {due}"
            );
            // The fixture is exactly 3_600_000 ms out on the DB clock; the
            // mapping subtracts the DB-vs-host offset, so the host wake lands
            // within a generous 10 s transit window of host_now + 1 h.
            assert!(
                due >= host_before + 3_600_000 - 10_000 && due <= host_after + 3_600_000 + 10_000,
                "mapped due {due} is not near host_now + 3_600_000 \
                 (window [{lb}, {ub}])",
                lb = host_before + 3_600_000 - 10_000,
                ub = host_after + 3_600_000 + 10_000,
            );
            let order_tags: Vec<String> = reading
                .plan
                .orders
                .iter()
                .flat_map(|order| match &order.action {
                    CommandAction::Input { tags, .. } => tags.clone(),
                    _ => Vec::new(),
                })
                .collect();
            assert!(
                !order_tags.contains(&tag),
                "a future FU is not digested now"
            );
            assert!(
                !reading.plan.pending.iter().any(|item| item.tag() == tag),
                "a future FU is not a pending digest item"
            );
            assert_eq!(h.counts(), before, "read_plan is read-only");
        }

        // Area 4: a cancelled follow-up is never digested past its due time;
        // the store cancel is idempotent and the open scan excludes it.
        #[test]
        fn qa438_d5_cancelled_fu_is_never_digested_and_cancel_is_idempotent() {
            let h = H::new("qa438_d5");
            let fu_id = 940_001i64;
            let session = "session_d5";
            let tag = format!("{session} follow-up-{fu_id}");
            h.seed_fu(
                fu_id,
                session,
                "d5-cancel-key",
                "QA438-D5 cancelled marker 940001",
                -5_000,
            );

            let id = FollowUpId::new(fu_id).expect("positive follow-up id");
            h.store
                .follow_up_cancel(id)
                .expect("the first cancel closes the row");
            h.store
                .follow_up_cancel(id)
                .expect("a repeated cancel is an idempotent no-op");
            assert_eq!(
                h.fu_status(fu_id),
                Some(("cancelled".to_string(), None::<i64>))
            );

            let (lines, _) = h.pass();
            assert!(
                h.digest_for_tag(&tag).is_empty(),
                "a cancelled FU is never digested"
            );
            assert!(
                !lines.iter().any(|line| line.contains("marked told")),
                "no reconciliation line for a cancelled row: {lines:?}"
            );
            let (_, open_rows) = h.store.open_follow_ups().expect("open scan");
            assert!(
                open_rows.iter().all(|row| row.id() != id),
                "the cancelled row is absent from the open scan"
            );
        }

        // Area 5: the 32-open cap blocks the 33rd with SQLSTATE 23514; four
        // digest batches of eight (DIGEST_ITEMS) drain Succeeded and the
        // following passes reconcile all 32 rows, freeing the cap so the
        // canonical Rust set accepts the 33rd row at sequence id 960033.
        // Reconcile timing is exactly the code's contract: the mark runs at
        // the TOP of a pass after `load`, before `read_plan`; the digest is
        // submitted at the step's end and claimed/finished between passes.
        #[test]
        #[allow(clippy::too_many_lines)]
        fn qa438_d6_thirty_two_open_block_thirty_third_then_reconcile_frees_cap() {
            let h = H::new("qa438_d6");
            let session = "session_cap438";
            let mut all_tags = Vec::with_capacity(32);
            for index in 1..=32i64 {
                let fu_id = 960_000 + index;
                let key = format!("cap-key-{index:02}");
                let note = format!("QA438-D6 cap row {index} marker 960{index:03}");
                // More negative offsets for larger ids give a deterministic
                // due order; the batch membership is asserted from the tags
                // rather than assumed.
                h.seed_fu(fu_id, session, &key, &note, -(60_000 + index * 1_000));
                all_tags.push(format!("{session} follow-up-{fu_id}"));
            }

            // A fresh key (the 32 seeded keys are occupied) hits the cap
            // check, which runs before the sequence nextval.
            let mut admin = h.admin();
            let now_ms = h.db_now_ms();
            let cap_error = admin
                .execute(
                    "select spawn_follow_up_set($1, $2, $3, $4)",
                    &[
                        &session,
                        &"cap-key-33-probe",
                        &(now_ms + 120_000),
                        &"cap 33 probe",
                    ],
                )
                .expect_err("the 33rd open row is refused by the cap");
            assert_eq!(
                cap_error.as_db_error().map(postgres::error::DbError::code),
                Some(&SqlState::CHECK_VIOLATION),
                "the 33rd open follow-up must raise 23514: {cap_error}"
            );

            // Four cycles: pass submits one 8-tag digest; drain succeeds; the
            // next pass's top reconcile marks the previous batch and submits
            // the next. A fifth pass reconciles the fourth batch.
            let mut bound: BTreeMap<i64, i64> = BTreeMap::new();
            let mut marked_total = 0usize;
            for batch in 0..4u32 {
                let (lines, _) = h.pass();
                marked_total += lines
                    .iter()
                    .filter(|line| line.contains("marked told"))
                    .count();
                let digest_ids = h.drain(&Outcome::Succeeded);
                assert_eq!(digest_ids.len(), 1, "each pass submits exactly one digest");
                let batch_cmd = digest_ids[0];
                let tags = h.tags_of_command(batch_cmd);
                assert!(tags.len() <= 8, "DIGEST_ITEMS ceiling of 8: {tags:?}");
                for tag in tags {
                    assert!(
                        all_tags.contains(&tag),
                        "batch tag belongs to the 32: {tag}"
                    );
                    let fu_id = fu_id_from_tag(&tag);
                    assert!(
                        bound.insert(fu_id, batch_cmd).is_none(),
                        "each follow-up is batched exactly once"
                    );
                }
                // The digest is the supervisor's turn of work: claiming and
                // finishing it appends command events that advance the
                // evidence sequence, so the seeded judgement becomes stale
                // and the idle gate closes. Simulate the Observer's next
                // idle judgement (the real loop records one when the
                // supervisor's turn stops at the prompt), which both
                // reopens the gate and advances the digest key.
                h.idle_obs(&format!("sup-obs-d6-batch-{batch}"));
            }
            let (final_lines, _) = h.pass();
            marked_total += final_lines
                .iter()
                .filter(|line| line.contains("marked told"))
                .count();
            assert_eq!(marked_total, 32, "one mark line per reconciled row");
            assert_eq!(bound.len(), 32, "all 32 tags filed across four digests");

            // Every row is told and bound to the min succeeded command the
            // delivered map returns (each tag occurs in exactly one digest).
            let delivered = h
                .store
                .delivered_dispatch_commands(SUPERVISOR_SESSION, &all_tags)
                .expect("delivered map for all cap tags");
            for tag in &all_tags {
                let fu_id = fu_id_from_tag(tag);
                let (status, told_command) = h.fu_status(fu_id).expect("seeded row exists");
                assert_eq!(status, "told", "row {fu_id} is told after reconciliation");
                let delivered_cmd =
                    i64::try_from(delivered[tag].0).expect("delivered command id fits bigint");
                assert_eq!(
                    told_command,
                    Some(delivered_cmd),
                    "row {fu_id} binds the min command"
                );
                assert_eq!(
                    told_command,
                    bound.get(&fu_id).copied(),
                    "binding matches the digest"
                );
            }

            // The cap is freed: the canonical Rust ADT + store set accepts a
            // fresh 33rd row and the synced sequence assigns 960033 (the
            // failed probe consumed no sequence value).
            let (db_now, open_rows) = h.store.open_follow_ups().expect("open scan");
            let cap_open = open_rows
                .iter()
                .filter(|row| row.session_id().as_str() == session)
                .count();
            assert_eq!(cap_open, 0, "no open cap-session rows remain");
            let request = Request {
                when: When::At(Timestamp(db_now.0 + 120_000)),
                note: "QA438-D6 cap 33 after reconcile".to_string(),
                key: "cap-key-after-reconcile".to_string(),
            }
            .validate(db_now, cap_open)
            .expect("the post-reconcile request validates with zero open rows");
            let new_id = h
                .store
                .follow_up_set(&SessionId::new(session).expect("cap session id"), &request)
                .expect("the freed cap accepts the 33rd row");
            assert_eq!(
                new_id.as_i64(),
                960_033,
                "the sequence continues above the fixtures"
            );
            let (_, open_after) = h.store.open_follow_ups().expect("open scan after set");
            assert_eq!(
                open_after
                    .iter()
                    .filter(|row| row.session_id().as_str() == session)
                    .count(),
                1,
                "exactly the new row is open in the cap session"
            );
        }
    }
}
