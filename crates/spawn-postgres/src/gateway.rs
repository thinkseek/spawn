//! Restricted-login gateway reads (`spawn_read_*`) and `spawn_human_*` write wrappers.

use postgres::error::SqlState;
use spawn_core::command::{NamedKey, Submission};
use spawn_core::id::{CommandId, IdempotencyKey, SessionId};
use spawn_core::port::StoreError;

use crate::PostgresStore;

pub(crate) const FLEET: &str = "select coalesce(jsonb_agg(row_to_json(f) order by f.session_id), '[]'::jsonb) as fleet from ( \
       select s.session_id, s.agent_id, s.state, s.live, s.engine, s.execution_id, \
              s.started_at_ms, s.ended_at_ms, s.last_event_at_ms, s.launch, \
              st.observation ->> 'judge' as judge, \
              (st.observation ->> 'confidence')::float8 as confidence, \
              coalesce((st.observation ->> 'attention')::boolean, \
                       s.observation_seq is null and s.state = 'BLOCKED', false) as attention, \
              coalesce((st.observation ->> 'needs_human')::float8, \
                       case when s.observation_seq is null and s.state = 'BLOCKED' then 1.0::float8 end) as needs_human, \
              st.observation ->> 'ambiguity' as ambiguity, \
              tk.task \
         from spawn_read_status() s \
         left join spawn_read_state() st \
           on st.session_id = s.session_id and s.observation_seq is not null \
         left join ( \
           select distinct on (t.session_id) t.session_id, left(t.prompt, 300) as task \
             from spawn_read_tasks() t \
            where t.prompt is not null \
            order by t.session_id, t.command_id desc) tk \
           on tk.session_id = s.session_id) f";

pub(crate) const TAIL: &str = "select jsonb_build_object( \
    'session_id', $1::text, \
    'judgement', (select j.observation from spawn_read_judgements($1) j order by j.session_seq desc limit 1), \
    'events', coalesce((select jsonb_agg(e order by e.session_seq) from ( \
        select t.session_seq, t.source, t.event_name, t.detail, t.recorded_at_ms \
          from spawn_read_timeline($1) t order by t.session_seq desc limit $2) e), '[]'::jsonb), \
    'judgements', coalesce((select jsonb_agg(j order by j.session_seq) from ( \
        select k.session_seq, k.recorded_at_ms, k.observation ->> 'state' as state, \
               k.observation ->> 'judge' as judge, k.observation ->> 'confidence' as confidence, \
               coalesce((k.observation ->> 'attention')::boolean, false) as attention, \
               k.observation ->> 'attention_reason' as attention_reason \
          from spawn_read_judgements($1) k order by k.session_seq desc limit 10) j), '[]'::jsonb), \
    'commands', coalesce((select jsonb_agg(c order by c.command_id) from ( \
        select t.command_id, t.principal, t.action, left(t.prompt, 300) as text, \
               t.state, t.succeeded, t.error, t.created_at_ms \
          from spawn_read_tasks() t where t.session_id = $1 order by t.command_id desc limit 20) c), '[]'::jsonb) \
) as tail";

pub(crate) const SUBMIT: &str = "select spawn_gateway_submit($1, $2, $3, $4)";
pub(crate) const HUMAN_INPUT: &str = "select spawn_human_input($1, $2, $3)";
pub(crate) const HUMAN_KEY: &str = "select spawn_human_key($1, $2, $3)";
pub(crate) const HUMAN_TASK: &str = "select spawn_human_task($1, $2, $3, $4)";
pub(crate) const HUMAN_RESUME: &str = "select spawn_human_resume($1, $2, $3)";
pub(crate) const HUMAN_PAUSE: &str = "select spawn_human_pause($1, $2, $3)";
pub(crate) const HUMAN_MASTER: &str = "select spawn_human_master_message($1, $2, $3)";

/// Maximum byte length of an idempotency key for supervisor messages and approval actions.
pub const MAX_MASTER_KEY_BYTES: usize = 240;

const PAUSE_REASON_CHARS: usize = 500;

/// Delivery mode for a Master Control message to the supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MasterMessageMode {
    /// Queue input as a normal turn, waking the supervisor if stopped.
    Auto,
    /// Interrupt an active turn with `Escape` before typing.
    Steer,
    /// Queue input behind the active turn without interrupting it.
    Queue,
    /// Stop and restart/resume the supervisor before delivering input.
    Restart,
}

impl MasterMessageMode {
    /// All modes in display order.
    pub const ALL: [Self; 4] = [Self::Auto, Self::Steer, Self::Queue, Self::Restart];

    /// Wire name (`auto`, `steer`, `queue`, `restart`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Steer => "steer",
            Self::Queue => "queue",
            Self::Restart => "restart",
        }
    }

    /// Parse a mode by wire name.
    pub fn from_name(name: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.name() == name)
            .ok_or_else(|| {
                let names: Vec<&str> = Self::ALL.iter().map(|mode| mode.name()).collect();
                format!("mode {name:?} is not one of {}", names.join(", "))
            })
    }
}

/// Outcome of [`PostgresStore::human_master_message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HumanMaster {
    /// Submitted (or idempotently replayed).
    Submitted(serde_json::Value),
    /// Idempotency key already used for another request (SQLSTATE `23505`).
    KeyUsed(String),
    /// Input/mode refused (SQLSTATE `22023`).
    Refused(String),
}

/// Outcome of [`PostgresStore::human_resume`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HumanResume {
    /// Recorded `mission.resumed` event id.
    Resumed(i64),
    /// Mission does not exist.
    NoMission(String),
    /// Mission not halted on that halt or key reused.
    Refused(String),
}

/// Outcome of [`PostgresStore::human_pause`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HumanPause {
    /// Recorded `mission.paused` event id.
    Paused(i64),
    /// Mission does not exist.
    NoMission(String),
    /// Mission closed/already paused or reason refused.
    Refused(String),
}

/// Outcome of [`PostgresStore::human_task`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HumanTask {
    /// Recorded `{task, session_id, agent_id}` of the moved task.
    Moved(serde_json::Value),
    /// Move refused.
    Refused(MoveRefusal),
}

/// Reason [`PostgresStore::human_task`] was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveRefusal {
    /// Session holds no movable delivered task (SQLSTATE `55000`).
    NotMovable,
    /// Idempotency key used for another move (SQLSTATE `23505`).
    KeyUsed,
}

impl MoveRefusal {
    /// Wire refusal code.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::NotMovable => "not_movable",
            Self::KeyUsed => "key_used",
        }
    }

    /// Plain-language explanation.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::NotMovable => {
                "It cannot be restarted or reassigned now: it holds no task in progress, or its task or mission changed."
            }
            Self::KeyUsed => {
                "This request was already used for another restart or reassign; send it again."
            }
        }
    }
}

/// Outcome of [`PostgresStore::submit_human_input`] or [`PostgresStore::submit_human_key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HumanWrite {
    /// Accepted (or idempotently replayed) command id.
    Submitted(CommandId),
    /// No agent has used the session.
    NoAgent,
    /// Session runs no active execution (SQLSTATE `55000`).
    NotRunning(String),
    /// Idempotency key used by another request (SQLSTATE `23505`).
    KeyUsed(String),
}

/// Outcome of [`PostgresStore::submit_human_key`].
pub type HumanKey = HumanWrite;
/// Outcome of [`PostgresStore::submit_human_input`].
pub type HumanInput = HumanWrite;

fn pause_reason(reason: &str) -> String {
    let masked = spawn_core::redact::redact(reason);
    if reason.chars().count() > PAUSE_REASON_CHARS {
        return masked;
    }
    match masked.char_indices().nth(PAUSE_REASON_CHARS) {
        Some((at, _)) => masked[..at].to_string(),
        None => masked,
    }
}

fn db_err_parts(error: &postgres::Error) -> Option<(&SqlState, String)> {
    error
        .as_db_error()
        .map(|db| (db.code(), db.message().to_string()))
}

fn human_write(answer: Result<postgres::Row, postgres::Error>) -> Result<HumanWrite, StoreError> {
    match answer {
        Ok(row) => Ok(row
            .get::<_, Option<i64>>(0)
            .map_or(HumanWrite::NoAgent, |id| {
                HumanWrite::Submitted(CommandId(id.unsigned_abs()))
            })),
        Err(error) => match db_err_parts(&error) {
            Some((code, msg)) if *code == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE => {
                Ok(HumanWrite::NotRunning(msg))
            }
            Some((code, msg)) if *code == SqlState::UNIQUE_VIOLATION => {
                Ok(HumanWrite::KeyUsed(msg))
            }
            _ => Err(crate::backend(&error)),
        },
    }
}

impl PostgresStore {
    pg_methods! {
        /// Fleet status as a JSON array via grant-filtered `spawn_read_*` functions.
        pub fn fleet_json(&self) -> Result<serde_json::Value, StoreError> { query_json(FLEET) }
        /// Session judgement, timeline, judgements, and commands via grant-filtered readers.
        pub fn tail_json(&self, session: &SessionId, events: i64) -> Result<serde_json::Value, StoreError> {
            query_json(TAIL, &session.as_str(), &events)
        }
    }

    /// Submit a command through `spawn_gateway_submit`.
    pub fn submit_via_gateway(&self, submission: &Submission) -> Result<CommandId, StoreError> {
        let action = serde_json::to_value(&submission.action)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        let id: i64 = self.query_scalar(
            SUBMIT,
            &[
                &submission.agent_id.as_str(),
                &submission.session_id.as_str(),
                &submission.idempotency_key.as_str(),
                &action,
            ],
        )?;
        Ok(CommandId(id.unsigned_abs()))
    }

    /// Press `key` in `session` as `spawn_human` (`spawn_human_key`).
    pub fn submit_human_key(
        &self,
        session: &SessionId,
        key: &IdempotencyKey,
        name: NamedKey,
    ) -> Result<HumanKey, StoreError> {
        human_write(
            self.lock()
                .query_one(HUMAN_KEY, &[&session.as_str(), &key.as_str(), &name.name()]),
        )
    }

    /// Type `text` into `session` as `spawn_human` (`spawn_human_input`).
    pub fn submit_human_input(
        &self,
        session: &SessionId,
        key: &IdempotencyKey,
        text: &str,
    ) -> Result<HumanInput, StoreError> {
        human_write(
            self.lock()
                .query_one(HUMAN_INPUT, &[&session.as_str(), &key.as_str(), &text]),
        )
    }

    /// Resume a halted `mission` as `spawn_human` (`spawn_human_resume`).
    pub fn human_resume(
        &self,
        mission: i64,
        halt: i64,
        key: &IdempotencyKey,
    ) -> Result<HumanResume, StoreError> {
        match self
            .lock()
            .query_one(HUMAN_RESUME, &[&mission, &halt, &key.as_str()])
        {
            Ok(row) => Ok(HumanResume::Resumed(row.get(0))),
            Err(error) => match db_err_parts(&error) {
                Some((code, msg)) if *code == SqlState::NO_DATA_FOUND => {
                    Ok(HumanResume::NoMission(msg))
                }
                Some((code, msg))
                    if *code == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE
                        || *code == SqlState::UNIQUE_VIOLATION =>
                {
                    Ok(HumanResume::Refused(msg))
                }
                _ => Err(crate::backend(&error)),
            },
        }
    }

    /// Pause `mission` as `spawn_human` (`spawn_human_pause`).
    pub fn human_pause(
        &self,
        mission: i64,
        reason: Option<&str>,
        key: Option<&str>,
    ) -> Result<HumanPause, StoreError> {
        let masked = reason.map(pause_reason);
        match self
            .lock()
            .query_one(HUMAN_PAUSE, &[&mission, &masked, &key])
        {
            Ok(row) => Ok(HumanPause::Paused(row.get(0))),
            Err(error) => match db_err_parts(&error) {
                Some((code, msg)) if *code == SqlState::NO_DATA_FOUND => {
                    Ok(HumanPause::NoMission(msg))
                }
                Some((code, msg))
                    if *code == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE
                        || *code == SqlState::INVALID_PARAMETER_VALUE =>
                {
                    Ok(HumanPause::Refused(msg))
                }
                _ => Err(crate::backend(&error)),
            },
        }
    }

    /// Restart or reassign the delivered task of `session` as `spawn_human` (`spawn_human_task`).
    pub fn human_task(
        &self,
        session: &SessionId,
        action: &str,
        reason: Option<&str>,
        key: &IdempotencyKey,
    ) -> Result<HumanTask, StoreError> {
        let masked = crate::control_mask::masked_reason(
            reason,
            crate::control_mask::RESTART_REASON_BYTES,
            false,
        );
        match self.lock().query_one(
            HUMAN_TASK,
            &[&session.as_str(), &action, &masked, &key.as_str()],
        ) {
            Ok(row) => Ok(HumanTask::Moved(row.get(0))),
            Err(error) => match db_err_parts(&error) {
                Some((code, _)) if *code == SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE => {
                    Ok(HumanTask::Refused(MoveRefusal::NotMovable))
                }
                Some((code, _)) if *code == SqlState::UNIQUE_VIOLATION => {
                    Ok(HumanTask::Refused(MoveRefusal::KeyUsed))
                }
                _ => Err(crate::backend(&error)),
            },
        }
    }

    /// Send `text` to the supervisor from Master Control (`spawn_human_master_message`).
    pub fn human_master_message(
        &self,
        key: &IdempotencyKey,
        text: &str,
        mode: MasterMessageMode,
    ) -> Result<HumanMaster, StoreError> {
        match self
            .lock()
            .query_one(HUMAN_MASTER, &[&key.as_str(), &text, &mode.name()])
        {
            Ok(row) => Ok(HumanMaster::Submitted(row.get(0))),
            Err(error) => match db_err_parts(&error) {
                Some((code, msg)) if *code == SqlState::INVALID_PARAMETER_VALUE => {
                    Ok(HumanMaster::Refused(msg))
                }
                Some((code, msg)) if *code == SqlState::UNIQUE_VIOLATION => {
                    Ok(HumanMaster::KeyUsed(msg))
                }
                _ => Err(crate::backend(&error)),
            },
        }
    }
}
