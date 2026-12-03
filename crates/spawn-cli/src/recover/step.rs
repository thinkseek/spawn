//! The step: record what happened to every agent the rule keeps, then
//! take the way back.

use std::collections::BTreeMap;
use std::path::Path as FsPath;

use serde_json::Value;
use spawn_core::id::SessionId;
use spawn_core::port::TerminalHost;
use spawn_postgres::PostgresStore;

use super::config::Config;
use super::one::One;
use super::rows::{Candidate, FactsRow};
use super::state::Recovery;
use crate::deliver::Work;
use crate::{disk, supervise};

/// What one recovery pass reads the world with: the database, the mission
/// rows, the terminal host, the loop's disk watch (under its floor no new
/// execution starts), the workspace root (the filesystem a free-space
/// reading is taken on), the settings, the loop's clock and the engine's
/// program.
pub(crate) struct World<'a> {
    pub(crate) store: &'a PostgresStore,
    pub(crate) work: &'a Work,
    pub(crate) terminals: &'a dyn TerminalHost,
    pub(crate) monitor: &'a disk::Monitor,
    pub(crate) root: Option<&'a FsPath>,
    pub(crate) config: &'a Config,
    pub(crate) now_ms: i64,
    pub(crate) spawn: &'a str,
}

/// One recovery pass: record what happened to every agent the rule keeps,
/// and take each due way back ([`World`]).
///
/// A pass that reaches the database also ends the outage the failed passes
/// before it made: its executions that ran through the window are recorded
/// with `database_unavailable` and cleared at once (the pass that reads this
/// *is* the observation), and one that ended inside it is resumed.
pub(crate) fn step(state: &mut Recovery, world: &World<'_>) -> Result<Vec<String>, String> {
    let World {
        store,
        work,
        terminals,
        monitor,
        root,
        config,
        now_ms,
        spawn,
    } = *world;
    let mut lines = Vec::new();
    state.open_waits = false;
    state.pending_due = None;
    state.record_start(store, now_ms)?;
    let outage = state.clearing(now_ms);
    let sessions: Vec<Candidate> = serde_json::from_value(
        store
            .recovery_sessions()
            .map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("recovery sessions: {error}"))?;
    // A resident placed remotely has no terminal here to recover: its
    // continuity is the dispatch's (`crate::supervise::Placement`).
    let residents: BTreeMap<String, String> = store
        .residents_to_keep()
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|resident| !resident.remote)
        .map(|resident| (resident.session_id, resident.charter))
        .collect();
    let retired: Vec<String> = store
        .retired_residents()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|(_, session)| session)
        .collect();
    let rows = sessions.into_iter().filter_map(
        |Candidate {
             session_id,
             agent_id,
         }| {
            if !kept(&agent_id, &session_id, work, &residents) {
                return None;
            }
            let fetched = SessionId::new(&session_id)
                .map_err(|error| error.to_string())
                .and_then(|id| store.recovery_facts(&id).map_err(|error| error.to_string()));
            Some((session_id, fetched))
        },
    );
    visit_pass_rows(rows, &mut lines, |row| {
        let Some(execution) = row.execution.as_ref() else {
            return Ok(Vec::new());
        };
        let records = row.records.clone();
        let mut one = One {
            state,
            store,
            work,
            terminals,
            monitor,
            root,
            config,
            now_ms,
            spawn,
            row: &row,
            execution,
            records,
            residents: &residents,
            retired: &retired,
            lines: Vec::new(),
        };
        one.run(outage.as_ref())?;
        Ok(one.lines)
    })?;
    // The database answered every session this pass read: the outage is
    // over, its records written.
    if outage.is_some() {
        state.outage = None;
    }
    Ok(lines)
}

fn redact_delimited_after(
    text: &str,
    marker: &str,
    open: char,
    close: char,
    replacement: &str,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(marker) {
        let prefix_end = pos + marker.len();
        out.push_str(&rest[..prefix_end]);
        let after = &rest[prefix_end..];
        if let Some(after_open) = after.strip_prefix(open) {
            let mut escaped = false;
            let mut end_idx = None;
            for (idx, ch) in after_open.char_indices() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if open == '"' && ch == '\\' {
                    escaped = true;
                    continue;
                }
                if ch == close {
                    end_idx = Some(idx + ch.len_utf8());
                    break;
                }
            }
            if let Some(end) = end_idx {
                out.push_str(replacement);
                rest = &after_open[end..];
                continue;
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Strip literal unexpected field/variant/string values echoed by serde before
/// logging malformed `RECOVERY_FACTS` rows.
fn sanitize_parse_error(raw: &str) -> String {
    let mut cleaned = redact_delimited_after(raw, "unknown variant ", '`', '`', "`<redacted>`");
    cleaned = redact_delimited_after(
        &cleaned,
        "unexpected recovery record type ",
        '`',
        '`',
        "`<redacted>`",
    );
    cleaned = redact_delimited_after(&cleaned, "unknown field ", '`', '`', "`<redacted>`");
    cleaned = redact_delimited_after(&cleaned, "string ", '"', '"', "\"<redacted>\"");
    crate::deliver::one_line(&cleaned, 200)
}

fn parse_session_facts(session: &str, facts: Value) -> Result<FactsRow, String> {
    serde_json::from_value(facts).map_err(|error| {
        format!(
            "recover: skipping {session}: malformed recovery facts ({})",
            sanitize_parse_error(&error.to_string())
        )
    })
}

/// Stream kept session rows through recovery while isolating malformed `FactsRow`
/// payloads to their own session; transport/store errors still fail the pass.
pub(super) fn visit_pass_rows<I>(
    rows: I,
    lines: &mut Vec<String>,
    mut on_row: impl FnMut(FactsRow) -> Result<Vec<String>, String>,
) -> Result<(), String>
where
    I: IntoIterator<Item = (String, Result<Value, String>)>,
{
    for (session, facts_result) in rows {
        let facts = facts_result?;
        let row = match parse_session_facts(&session, facts) {
            Ok(row) => row,
            Err(skip_line) => {
                lines.push(skip_line);
                continue;
            }
        };
        let more = on_row(row)?;
        lines.extend(more);
    }
    Ok(())
}

/// Whether the rule keeps this agent: the supervisor always, a resident
/// always, an ephemeral worker while it holds a task delivered here. An
/// idle worker with no open task is not revived: nothing waits on it, nor
/// one whose task went to a node (AR-5C): its session here runs none of
/// it.
pub(super) fn kept(
    agent: &str,
    session: &str,
    work: &Work,
    residents: &BTreeMap<String, String>,
) -> bool {
    if session == supervise::SUPERVISOR_SESSION {
        return true;
    }
    if residents.contains_key(session) {
        return true;
    }
    agent.starts_with("agent_worker_")
        && (work.tasks.iter().any(|task| {
            task.session_id == session
                && task.state == spawn_core::mission::TaskState::Delivered
                && task.remote_job.is_none()
        }) || reassigned_away(session, work))
}

/// Whether `session` is an ephemeral worker whose task was reassigned
/// (`spawn task reassign`): the recovery records its end (`reassigned`, by
/// the reassign's Stop) and never revives it, whatever earlier record it
/// has: its task went to a fresh worker. A task last delivered to a node
/// (AR-5C) never ran here, so its session here is not ended for it.
pub(super) fn reassigned_away(session: &str, work: &Work) -> bool {
    work.tasks.iter().any(|task| {
        task.session_id == session
            && task.kind == "ephemeral"
            && task.reassigned_as.is_some()
            && task.remote_job.is_none()
    })
}
