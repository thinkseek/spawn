//! Resident one-shot follow-up requests from a DB-blind pane
//! (issue #419, epic #426), modeled on [`crate::ack`].
//!
//! A resident agent works in its own workspace with no database login. It
//! asks for a follow-up by writing one JSON request file under
//! `<workspace>/.spawn/follow-ups/`; the dispatcher's pass reads the pane
//! directory through [`spawn_host::agent_files`] and records each request
//! through the same validated ledger the owner CLI
//! ([`crate::follow_up_cli`]) uses: [`spawn_core::follow_up::Request`]
//! parsed with `deny_unknown_fields`, validated against the database clock
//! and the session's open count, then
//! [`spawn_postgres::PostgresStore::follow_up_set`].
//!
//! The file never names a session: the request shape has no `session_id`
//! field and an unknown field is rejected. The target session is derived
//! strictly from the dispatch facts that own the workspace directory named
//! after the agent ([`crate::deliver::Mounts::dir`]: the workspace under
//! the loop root first, then the D6 L1 root). With exactly one facts row
//! for the agent that row is the owner (a resident's stable session across
//! executions); with several rows the unique live one owns it; zero rows,
//! several live rows, or an invalid session id fail closed and the files
//! are left for a later pass.
//!
//! Disposition mirrors the ack contract: a file that is recorded or
//! idempotently matched, or that fails a permanent verdict (bad bytes,
//! JSON or fields, a [`spawn_core::follow_up::Refusal`], or a SQL
//! constraint/validation state such as `23505`/`23514`), is removed after
//! one redacted log line. A transient store fault
//! ([`spawn_core::port::StoreError::Unreachable`] or an unclassified
//! backend state) returns an error to the collect loop, which leaves the
//! file for the next pass. The raw note is never logged: validation
//! messages and store errors are static or redacted through
//! [`spawn_core::redact::redact`], and the note itself is only persisted.

use std::collections::BTreeMap;
use std::path::Path;

use spawn_core::follow_up::Request;
use spawn_core::id::SessionId;
use spawn_core::port::StoreError;
use spawn_core::redact::redact;
use spawn_core::time::Timestamp;
use spawn_host::agent_files;
use spawn_host::tree_path::TreePath;
use spawn_postgres::PostgresStore;

use crate::dispatch::Facts;

/// Where a resident's follow-up requests wait, relative to its workspace.
/// Like `.spawn/acks`, `.spawn/` is excluded from checkpoints and backups.
pub(crate) const FOLLOW_UPS: &str = ".spawn/follow-ups";

/// The most of one request file the loop reads. Requests are bounded by the
/// same 1024-byte note and 240-byte key limits the ADT enforces.
const REQUEST_LIMIT: u64 = 64 * 1024;

/// The closed set of reasons the workspace's owning session cannot be
/// derived uniquely. Each is a control-plane state rather than a defect in
/// a request file, so the files are kept and retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ownership {
    /// No dispatch-facts row carries the agent id.
    UnknownAgent,
    /// Rows carry the agent but none is a live pane.
    Inactive,
    /// More than one live facts row claims the same agent.
    Ambiguous,
    /// The chosen row's session id fails the `session_*` label contract.
    InvalidSession,
}

impl Ownership {
    /// The stable, log-safe explanation of the ownership failure.
    fn note(self) -> &'static str {
        match self {
            Self::UnknownAgent => "no dispatch facts row names this agent",
            Self::Inactive => "no live session owns this workspace right now",
            Self::Ambiguous => "more than one live session claims this agent's workspace",
            Self::InvalidSession => "the owning facts row has an invalid session id",
        }
    }
}

/// Read and record the follow-up requests waiting in each agent's
/// `.spawn/follow-ups/` under `root` (the agents of `rows`), in
/// deterministic name order. Settled files are removed; one the store could
/// not take transiently stays for the next pass. Returns log lines.
pub(crate) fn collect(store: &PostgresStore, rows: &[Facts], root: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let mut agents: Vec<&str> = rows.iter().map(|facts| facts.agent_id.as_str()).collect();
    agents.sort_unstable();
    agents.dedup();
    if agents.is_empty() {
        return lines;
    }
    // One database clock and one open-ledger snapshot for the whole pass:
    // every request validates against the same `now` and open count. The
    // pass's own inserts are not folded into these counts; the SQL cap is
    // the backstop for a burst past 32 and its `23514` is a permanent
    // refusal for the excess file.
    let (db_now, open) = match store.open_follow_ups() {
        Ok(ledger) => ledger,
        Err(error) => {
            lines.push(format!(
                "follow-up: ledger read failed ({}); request files kept for the next pass",
                redact(&error.to_string())
            ));
            return lines;
        }
    };
    let mut open_count: BTreeMap<&str, usize> = BTreeMap::new();
    for row in &open {
        *open_count.entry(row.session_id().as_str()).or_insert(0) += 1;
    }
    // The same workspace resolution the delivery layer uses: `root/<agent>`
    // first, then the D6 L1 mount.
    let mounts = crate::deliver::Mounts::of_host(root);
    let pane_dir = TreePath::from(FOLLOW_UPS);
    for agent in agents {
        let Some(workspace) = mounts.dir(agent) else {
            continue;
        };
        let mut names = match agent_files::list(&workspace, &pane_dir) {
            Ok(names) => names,
            Err(error) => {
                lines.push(format!("follow-up: {agent}: {error}"));
                continue;
            }
        };
        // Only regular request names: dotfiles (including temporary writes)
        // and anything not ending `.json` are left untouched.
        names.retain(|name| !name.starts_with(b".") && name.ends_with(b".json"));
        names.sort();
        if names.is_empty() {
            continue;
        }
        let session = match owning_session(agent, rows) {
            Ok(session) => session,
            Err(reason) => {
                lines.push(format!(
                    "follow-up: {agent}: {}; {} request file(s) kept for a later pass",
                    reason.note(),
                    names.len()
                ));
                continue;
            }
        };
        let count = open_count.get(session.as_str()).copied().unwrap_or(0);
        for name in names {
            let Ok(name) = String::from_utf8(name) else {
                // A non-UTF-8 name cannot be addressed as a `TreePath`;
                // leave it exactly as ack does.
                continue;
            };
            let path = TreePath::from(format!("{FOLLOW_UPS}/{name}").as_str());
            match one(store, agent, &workspace, &path, db_now, count, &session) {
                Ok(line) => {
                    lines.push(line);
                    // The line is the settlement; removal is best-effort and
                    // never blocks the pass (a leftover is re-read and the
                    // idempotent ledger match settles it again).
                    let _ = agent_files::remove(&workspace, &path);
                }
                Err(error) => lines.push(format!("follow-up: {agent}: {name}: {error}")),
            }
        }
    }
    lines
}

/// Derive the session a request in `agent`'s workspace belongs to from the
/// dispatch facts. The workspace is named after the agent, never after a
/// session the file claims.
///
/// With one facts row for the agent it is the owner (a resident keeps one
/// stable session across executions, and hand-built snapshots carry the
/// single row); with several rows the unique live one is the current pane.
/// Zero rows, no live row among several, or several live rows fail closed.
fn owning_session(agent: &str, rows: &[Facts]) -> Result<SessionId, Ownership> {
    let mine: Vec<&Facts> = rows
        .iter()
        .filter(|facts| facts.agent_id == agent)
        .collect();
    if mine.is_empty() {
        return Err(Ownership::UnknownAgent);
    }
    let live: Vec<&Facts> = mine.iter().copied().filter(|facts| facts.live).collect();
    let chosen = match live.len() {
        1 => live[0],
        0 if mine.len() == 1 => mine[0],
        0 => return Err(Ownership::Inactive),
        _ => return Err(Ownership::Ambiguous),
    };
    SessionId::new(chosen.session_id.clone()).map_err(|_| Ownership::InvalidSession)
}

/// Read, validate and record one request file.
///
/// `Ok(line)` settles the file — recorded or idempotently matched, or a
/// permanent refusal the file can never satisfy — so the caller removes
/// it. `Err(error)` is a store fault that may clear on the next pass, so
/// the caller leaves the file and logs the redacted error.
fn one(
    store: &PostgresStore,
    agent: &str,
    workspace: &Path,
    path: &TreePath,
    now: Timestamp,
    open_count: usize,
    session: &SessionId,
) -> Result<String, String> {
    let bytes = match agent_files::read_regular(workspace, path, REQUEST_LIMIT) {
        Ok(Some((bytes, _, false))) => bytes,
        // The bounded read reports `more` when the file exceeds the limit;
        // the truncated bytes are never parsed as a request.
        Ok(Some((_, _, true))) => {
            return Ok(format!(
                "follow-up: {agent}: {path} is larger than {REQUEST_LIMIT} bytes; refused and removed"
            ));
        }
        Ok(None) => return Ok(format!("follow-up: {agent}: {path} is gone")),
        // A symlink, a non-regular entry or an IO failure at open is a
        // permanent property of this path: the safe read refused it and the
        // collect loop removes the link itself (never its target).
        Err(error) => {
            return Ok(format!(
                "follow-up: {agent}: {path}: {error}; refused and removed"
            ));
        }
    };
    // `deny_unknown_fields` makes a `session_id` or any extra field a
    // parse error; invalid UTF-8 and malformed JSON land here too.
    let request = match serde_json::from_slice::<Request>(&bytes) {
        Ok(request) => request,
        Err(error) => {
            return Ok(format!(
                "follow-up: {agent}: {path} is not a follow-up request ({}); refused and removed",
                redact(&error.to_string())
            ));
        }
    };
    let validated = match request.validate(now, open_count) {
        Ok(validated) => validated,
        Err(refusal) => {
            return Ok(format!(
                "follow-up: {agent}: {path}: {}; refused and removed",
                redact(&refusal.to_string())
            ));
        }
    };
    let id = match store.follow_up_set(session, &validated) {
        Ok(id) => id,
        Err(error) => {
            if retryable_store_error(&error) {
                return Err(redact(&error.to_string()));
            }
            return Ok(format!(
                "follow-up: {agent}: {path}: store refused: {}; refused and removed",
                redact(&error.to_string())
            ));
        }
    };
    // The SQL function returns the existing id on an idempotent key match,
    // so this line covers both a fresh record and a repeated file.
    Ok(format!(
        "follow-up: {agent}: {path}: accepted as follow-up #{} for session {} (key {})",
        id.as_i64(),
        session.as_str(),
        validated.key().as_str(),
    ))
}

/// Whether a store failure should leave the request file for another pass.
///
/// A definitive verdict on this request — the port's
/// [`StoreError::Rejected`], or a SQLSTATE the `spawn_follow_up_set`
/// definer raises for a permanent validation/constraint failure — settles
/// the file as a refusal and the caller removes it. Every other failure
/// (the database unreachable, a deadlock or serialization state, a lease
/// or corruption fault, or an unclassified backend state) is not a verdict
/// on the file's contents: keeping the file never loses a resident's
/// request.
fn retryable_store_error(error: &StoreError) -> bool {
    match error {
        StoreError::Rejected(_) => false,
        // A lost lease or corrupt stored data is not a verdict on the
        // request file either; keeping it is the fail-safe choice.
        StoreError::Unreachable(_) | StoreError::Corrupt(_) | StoreError::LeaseLost { .. } => true,
        StoreError::Backend(message) => !is_permanent_sql_verdict(message),
    }
}

/// The SQLSTATEs that are permanent verdicts on a request, embedded by
/// `spawn-postgres`'s `backend()` as `"<message> (<code>) <detail>"`:
/// `22023` invalid parameter value (the function's own shape/time
/// validation), `23505` unique violation (an idempotency-key or identity
/// clash), and `23514` check violation (the per-session open cap).
fn is_permanent_sql_verdict(message: &str) -> bool {
    const PERMANENT_STATES: &[&str] = &["(22023)", "(23505)", "(23514)"];
    PERMANENT_STATES.iter().any(|code| message.contains(code))
}
