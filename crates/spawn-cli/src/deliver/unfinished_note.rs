//! A report that is still a draft is not taken: its worker is told once
//! per content, and a note refused before typing goes again.

use std::collections::BTreeMap;

use spawn_core::command::CommandAction;
use spawn_postgres::PostgresStore;

use super::REPORT;
use super::prompts::one_line;
use super::rows::TaskRow;
use super::unfinished;
use super::waits::{NOT_READY_FREE, Waits, not_ready_streak_diagnostic};
use crate::dispatch::{Facts, Sent};

/// Idempotency-key prefix of the note that tells a worker its handoff was
/// not taken ([`super::handoffs`]): `handoff-refused-<task>-<revision>-<digest>`.
pub(super) const REFUSED_KEY: &str = "handoff-refused-";

/// Whether `key` is a note's key: a report found unfinished, or a handoff
/// not taken.
fn is_note_key(key: &str) -> bool {
    key.starts_with(UNFINISHED_KEY) || key.starts_with(REFUSED_KEY)
}

/// The report and handoff notes among the commands the dispatcher sent into
/// one session, by the note's own key, each with its attempts oldest first
/// ([`note_retry`]).
pub(super) fn notes(sent: &[crate::dispatch::Sent]) -> BTreeMap<&str, Vec<&crate::dispatch::Sent>> {
    let mut notes: BTreeMap<&str, Vec<&crate::dispatch::Sent>> = BTreeMap::new();
    for command in sent {
        let key = match command.key.rsplit_once("-retry-") {
            Some((base, number))
                if !number.is_empty()
                    && number.bytes().all(|byte| byte.is_ascii_digit())
                    && is_note_key(base) =>
            {
                base
            }
            _ if is_note_key(&command.key) => command.key.as_str(),
            _ => continue,
        };
        notes.entry(key).or_default().push(command);
    }
    notes
}

/// Idempotency-key prefix of the note that tells a worker its report is not
/// finished: `report-unfinished-<task>-<revision>-<digest>`, one per content
/// of the file and revision of the task ([`refuse_unfinished`]).
const UNFINISHED_KEY: &str = "report-unfinished-";

/// The most markers a note names; the rest are counted.
const NOTE_MARKERS: usize = 10;

/// The key of the note about `task`'s report whose content has `digest`.
fn unfinished_key(task: &TaskRow, digest: &str) -> String {
    format!("{UNFINISHED_KEY}{}-{}-{digest}", task.id, task.revisions)
}

/// What a worker whose report is a draft is told: the markers and their
/// lines, and to write the report once, at the end. It opens with a header
/// no one can read as a new task or as the answer to a question.
fn unfinished_note(task: i64, markers: &[unfinished::Marker]) -> String {
    let mut named: Vec<String> = markers
        .iter()
        .take(NOTE_MARKERS)
        .map(unfinished::Marker::describe)
        .collect();
    if markers.len() > NOTE_MARKERS {
        named.push(format!("and {} more", markers.len() - NOTE_MARKERS));
    }
    format!(
        "[Your report on task #{task} was not taken — this is not a new task]\n\
Your report is not finished: {}; write `{REPORT}` once, when everything is done (draft anywhere \
else, such as `.spawn/draft.md`). Spawn did not take it as task #{task}'s report: the task stays \
with you.",
        named.join("; ")
    )
}

/// Not taking `task`'s report, which `markers` show is still a draft: the
/// file stays and the task stays delivered. The first time this content
/// (`report`, by its digest) is seen for the task's revision, its worker is
/// told (one note, keyed by the digest, [`unfinished_key`]) and the check is
/// recorded with the markers and the note (`task.report_unfinished`). The
/// note goes first: a record that fails is written by a later pass, whose
/// note is the same command. The same content again changes nothing, but a
/// note refused before anything was typed goes again ([`note_retry`]).
/// Returns the log line, when something was done.
pub(super) fn refuse_unfinished(
    store: &PostgresStore,
    task: &TaskRow,
    facts: &Facts,
    report: &str,
    markers: &[unfinished::Marker],
    waits: &Waits,
    now_ms: i64,
) -> Result<Option<String>, String> {
    let error = |error: spawn_core::port::StoreError| error.to_string();
    let digest = format!("{:016x}", crate::sources::fnv(report));
    let key = unfinished_key(task, &digest);
    if store
        .report_unfinished_recorded(task.id, &digest)
        .map_err(error)?
    {
        let Some(retry) = note_retry(&key, facts, waits, now_ms) else {
            return Ok(None);
        };
        send_note(store, task, &retry, unfinished_note(task.id, markers))?;
        let note_retry_prefix = format!("{key}-retry-");
        let note_attempts: Vec<&Sent> = facts
            .dispatched
            .iter()
            .filter(|sent| sent.key == key || sent.key.starts_with(&note_retry_prefix))
            .collect();
        let mut line = format!(
            "deliver: task #{}'s report is still unfinished; its note goes again ({retry})",
            task.id
        );
        if let Some(diag) = not_ready_streak_diagnostic(&task.session_id, &note_attempts) {
            line.push_str("; ");
            line.push_str(&diag);
        }
        return Ok(Some(line));
    }
    let command = send_note(store, task, &key, unfinished_note(task.id, markers))?;
    let records = markers.iter().map(unfinished::Marker::record).collect();
    store
        .task_report_unfinished(
            task.id,
            &digest,
            &serde_json::Value::Array(records),
            &key,
            command,
        )
        .map_err(error)?;
    let named: Vec<String> = markers.iter().map(unfinished::Marker::describe).collect();
    Ok(Some(format!(
        "deliver: task #{} report not taken, unfinished ({}); its worker told ({key})",
        task.id,
        one_line(&named.join("; "), 300)
    )))
}

/// The key of the next attempt of the note `key` when its last attempt was
/// refused before anything was typed (the pane not ready: the screen settles
/// at the prompt after the turn's end reached the log) and
/// [`NOT_READY_RETRY_MS`](super::waits::NOT_READY_RETRY_MS) has passed since: `<key>-retry-<n>`, at most
/// [`NOT_READY_FREE`] times. None when the note reached the worker or may
/// have, is in flight, or its tries are spent.
pub(super) fn note_retry(key: &str, facts: &Facts, waits: &Waits, now_ms: i64) -> Option<String> {
    let retry = format!("{key}-retry-");
    let attempts: Vec<&Sent> = facts
        .dispatched
        .iter()
        .filter(|sent| sent.key == key || sent.key.starts_with(&retry))
        .collect();
    let last = attempts.last()?;
    if crate::dispatch::reached_with(last.succeeded, last.error.as_deref())
        || attempts.len() > NOT_READY_FREE
    {
        return None;
    }
    let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
    (now_ms >= finished.saturating_add(waits.not_ready_wait_ms(attempts.len())))
        .then(|| format!("{retry}{}", attempts.len()))
}

/// Submit the note `text` to `task`'s worker under `key`, as the dispatcher:
/// the command's id. A key already used gives the command it named.
pub(super) fn send_note(
    store: &PostgresStore,
    task: &TaskRow,
    key: &str,
    text: String,
) -> Result<i64, String> {
    use spawn_core::command::Submission;
    use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
    use spawn_core::port::CommandQueue;
    let invalid = |error: spawn_core::id::InvalidLabel| error.to_string();
    let submission = Submission {
        agent_id: AgentId::new(task.agent_id.clone()).map_err(invalid)?,
        session_id: SessionId::new(task.session_id.clone()).map_err(invalid)?,
        idempotency_key: IdempotencyKey::new(key.to_string()).map_err(invalid)?,
        action: CommandAction::Input {
            text,
            tags: Vec::new(),
        },
    };
    let principal = Principal::new(crate::dispatch::DISPATCHER).map_err(invalid)?;
    let id = store
        .submit(&principal, &submission)
        .map_err(|error| error.to_string())?;
    i64::try_from(id.0).map_err(|error| error.to_string())
}
