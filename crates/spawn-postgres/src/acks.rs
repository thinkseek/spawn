//! Message acknowledgements and task-report delivery answers (`message.acted`).

use spawn_core::event::{EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, SessionId};
use spawn_core::port::{EventLog, StoreError};

use crate::PostgresStore;

/// Outcome of recording a message ack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AckRecord {
    /// Recorded as the message's first answer.
    Recorded {
        /// Message session id.
        session_id: String,
    },
    /// Message was already answered.
    Answered,
    /// Refused with reason.
    Refused(String),
}

/// Task report whose delivery command has no `message.acted` yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportAnswer {
    /// Task id.
    pub task: i64,
    /// Delivering command id.
    pub command_id: i64,
    /// Report text from `task.reported`.
    pub report: String,
}

const ACK_TARGET: &str = r"
select c.agent_id, c.session_id,
       c.action ->> 'type' = 'input'
         or (c.action ->> 'type' in ('start', 'resume') and coalesce(c.action ->> 'prompt', '') <> '') as types_text,
       c.idempotency_key like 'deliver-%'
         or exists (select 1 from spawn_events e
                     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
                       and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
                       and e.kind -> 'detail' -> 'record' ->> 'command_id' = c.id::text) as delivery,
       exists (
           select 1
             from jsonb_array_elements_text(
                      case when jsonb_typeof(c.action -> 'tags') = 'array'
                           then c.action -> 'tags' else '[]'::jsonb end) as t(tag)
             join spawn_alerts a on a.state = 'open'
              and a.fired_event_id = substring(t.tag from '^host op-alert-([0-9]+)-')::bigint
            where t.tag ~ '^host op-alert-[0-9]+-[0-9a-f]+$') as has_open_op_alert
  from spawn_commands c where c.id = $1";

const REPORT_ANSWERS: &str = r"
select (r.kind -> 'detail' -> 'record' ->> 'id')::bigint as task,
       d.command_id,
       coalesce(r.kind -> 'detail' -> 'record' ->> 'report', '') as report
  from spawn_events r
  cross join lateral (
    select (e.kind -> 'detail' -> 'record' ->> 'command_id')::bigint as command_id
      from spawn_events e
     where e.session_id = 'session_control' and e.event_name = 'control.recorded'
       and e.kind -> 'detail' -> 'record' ->> 'id' = r.kind -> 'detail' -> 'record' ->> 'id'
       and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.delivered'
       and e.session_seq < r.session_seq
       and jsonb_typeof(e.kind -> 'detail' -> 'record' -> 'command_id') = 'number'
     order by e.session_seq desc limit 1) d
  join spawn_commands c on c.id = d.command_id
 where r.session_id = 'session_control' and r.event_name = 'control.recorded'
   and r.recorded_at_ms >= $1
   and r.kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
   and exists (select 1 from spawn_events m
                where m.session_id = c.session_id and m.source = 'bridge'
                  and m.source_event_id = 'cmd_' || c.id || ':message')
   and not exists (select 1 from spawn_events a
                    where a.session_id = c.session_id and a.source = 'bridge'
                      and a.source_event_id = c.id || ':acted')
 order by r.session_seq";

impl PostgresStore {
    /// Record `agent`'s ack of message `command` (`done` or `declined`).
    pub fn record_ack(
        &self,
        agent: &str,
        command: i64,
        outcome: &str,
        why: Option<&str>,
    ) -> Result<AckRecord, StoreError> {
        let Some(row) = self.query_opt(ACK_TARGET, &[&command])? else {
            return Ok(AckRecord::Refused(format!("no message #{command}")));
        };
        let (target_agent, session): (String, String) =
            (row.get("agent_id"), row.get("session_id"));
        if target_agent != agent {
            return Ok(AckRecord::Refused(format!(
                "message #{command} went into {session}, not this pane's session"
            )));
        }
        if !row.get::<_, Option<bool>>("types_text").unwrap_or(false) {
            return Ok(AckRecord::Refused(format!(
                "command #{command} types nothing: it is no message"
            )));
        }
        if row.get::<_, Option<bool>>("delivery").unwrap_or(false) {
            return Ok(AckRecord::Refused(format!(
                "message #{command} delivers a task: the task's report answers it"
            )));
        }
        if outcome == "done"
            && row
                .get::<_, Option<bool>>("has_open_op_alert")
                .unwrap_or(false)
        {
            return Ok(AckRecord::Refused(format!(
                "message #{command} names an operational alert that is still open: resolve it so the alert clears, or ack `declined <why>`"
            )));
        }
        self.acted(&target_agent, &session, command, outcome, why)
    }

    /// Unanswered tracked task reports recorded at or after `since_ms`.
    pub fn report_answers(&self, since_ms: i64) -> Result<Vec<ReportAnswer>, StoreError> {
        self.query_map(REPORT_ANSWERS, &[&since_ms], |row| ReportAnswer {
            task: row.get("task"),
            command_id: row.get("command_id"),
            report: row.get("report"),
        })
    }

    /// Record that a task report answered its delivery `command`.
    pub fn record_report_answer(
        &self,
        command: i64,
        outcome: &str,
        why: Option<&str>,
    ) -> Result<AckRecord, StoreError> {
        let Some(row) = self.query_opt(
            "select agent_id, session_id from spawn_commands where id = $1",
            &[&command],
        )?
        else {
            return Ok(AckRecord::Refused(format!("no message #{command}")));
        };
        self.acted(
            &row.get::<_, String>("agent_id"),
            &row.get::<_, String>("session_id"),
            command,
            outcome,
            why,
        )
    }

    fn acted(
        &self,
        agent: &str,
        session: &str,
        command: i64,
        outcome: &str,
        why: Option<&str>,
    ) -> Result<AckRecord, StoreError> {
        let invalid = |e: spawn_core::id::InvalidLabel| StoreError::Corrupt(e.to_string());
        let appended = self.append(NewEvent {
            agent_id: AgentId::new(agent).map_err(invalid)?,
            session_id: SessionId::new(session).map_err(invalid)?,
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("{command}:acted")),
            kind: EventKind::MessageActed {
                command_id: CommandId(u64::try_from(command).unwrap_or_default()),
                outcome: outcome.to_string(),
                why: why.map(str::to_string),
            },
        })?;
        Ok(if appended.inserted {
            AckRecord::Recorded {
                session_id: session.to_string(),
            }
        } else {
            AckRecord::Answered
        })
    }
}
