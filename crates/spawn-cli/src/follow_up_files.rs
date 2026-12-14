//! Resident one-shot follow-up requests from a DB-blind pane
//! (issue #419, epic #426; P2 hardening #435/#440/#442), modeled on
//! [`crate::ack`].
//!
//! A resident agent works in its own workspace with no database login. It
//! asks for a follow-up by writing one JSON request file under
//! `<workspace>/.spawn/follow-ups/`; the dispatcher's pass scans the pane
//! directory through [`spawn_host::agent_files`] and records each request
//! through the same validated ledger the owner CLI
//! ([`crate::follow_up_cli`]) uses: [`spawn_core::follow_up::Request`]
//! parsed with `deny_unknown_fields`, validated against a fresh database
//! clock and the session's open count, then
//! [`spawn_postgres::PostgresStore::follow_up_set`].
//!
//! ## Scan first, ledger only when there is work
//!
//! The pass first lists every named agent's pane and keeps only candidate
//! request names (non-dot `*.json`). When no candidate exists the collector
//! returns no lines and issues no ledger query at all, so an idle
//! dispatcher pass pays nothing here (issue #440). Only when at least one
//! candidate is found does it read the open-ledger snapshot that fixes the
//! per-session counts for the pass's Rust cap check and feeds the exact
//! replay rescue; each file then samples a fresh database clock
//! immediately before its own validation, shrinking the gap between the Rust
//! lead check and the SQL function's clock sampled under the advisory lock
//! (issue #442 P2-3).
//!
//! Validation goes through
//! [`Request::validate_with_open_replay`], the same rescue the owner CLI
//! uses: when ordinary validation stops at the cap or the lead window, an
//! exact four-field match against the pass's open snapshot (same session,
//! verbatim key, unbounded `At` due, redacted note) reaches the SQL
//! idempotency SELECT and returns the existing id. A resident `{"at"}` file
//! left behind after a successful commit (for example because its unlink
//! failed) is therefore settled and removed on a later pass even after its
//! fixed due has aged past the 60 s window or the session is at 32 open
//! rows; every non-matching request stays fail-closed (R2 P2-1).
//!
//! The file never names a session: the request shape has no `session_id`
//! field and an unknown field is rejected. The target session is derived
//! strictly from the dispatch facts that own the workspace directory named
//! after the agent ([`crate::deliver::Mounts::dir`]: the workspace under
//! the loop root first, then the D6 L1 root — the same
//! [`crate::deliver::Mounts`] the enclosing `dispatch::step` already built).
//! With exactly one facts row for the agent that row is the owner (a
//! resident's stable session across executions); with several rows the
//! unique live one owns it; zero rows, several live rows, or an invalid
//! session id fail closed and the files are left for a later pass.
//!
//! ## Disposition: settle-and-remove versus keep-for-a-later-pass
//!
//! Every entry ends in one closed [`FileOutcome`]:
//!
//! * [`FileOutcome::Accepted`] — recorded or idempotently matched; the
//!   regular request file is unlinked and the line names the new/existing id.
//! * [`FileOutcome::Refused`] — a permanent verdict the entry can never
//!   satisfy (an oversize or non-regular/unsafe entry, a JSON data/syntax
//!   error, a key/note/time [`spawn_core::follow_up::Refusal`], or a SQL
//!   `23505`/`23514`/shape `22023`). The entry is removed after the verdict;
//!   if the unlink itself fails (for example a directory named `dir.json`,
//!   where `unlinkat` returns `EISDIR`), the log says so honestly and the
//!   entry is left in place for manual cleanup instead of claiming
//!   "refused and removed" (issue #442 P2-1).
//! * [`FileOutcome::Retained`] — a condition that may clear on the next
//!   pass: a truncated JSON document (`serde_json::Error::is_eof`, often a
//!   file observed mid-write), an
//!   [`spawn_host::agent_files::AgentFileError::Failed`] host IO failure, a
//!   `StoreError::Rejected` carrying SQLSTATE `42501` (a role/privilege
//!   condition), the lead-window `22023` raised after a
//!   validation-to-commit stall longer than the 5 s grace, or any
//!   unreachable/unclassified store fault. The entry is never removed.
//! * [`FileOutcome::Gone`] — the entry vanished between scan and read.
//!
//! Removal is always attempted through the same descriptor-walking safe
//! layer and its result is appended to the one log line, so a line never
//! claims a removal that did not happen.
//!
//! ## Log safety
//!
//! Parse failures are logged as `JSON <category> error at line L column C`
//! (`serde_json::Error::classify` plus the serde location), never as the raw
//! serde message, which can echo request field values (issue #442 P2-5).
//! Every dynamic fragment — agent and file names, refusal and store error
//! text, the session id in the accepted line — passes through [`log_safe`],
//! which runs the credential redactor ([`spawn_core::redact::redact`]) and
//! single-line-escapes control characters, so a crafted name or message
//! cannot break the log line or smuggle a secret into it. Outcome detail
//! strings that describe a path-independent condition (oversized entry,
//! vanished entry) are static: the sanitized file name already sits in the
//! line prefix, and the raw [`TreePath`] / resident-controlled name is never
//! interpolated into a detail (R2 P1-1). The raw note is never logged:
//! validation messages and store errors are static or redacted, and the note
//! itself is only persisted.
//!
//! ## Writer convention and retry semantics (issue #442 P2-8)
//!
//! A resident should publish a request atomically: write the JSON to a
//! dot-temp name in the same pane directory (a name starting with `.`,
//! which the scanner ignores), fsync it, then `rename` it to the final
//! non-dot `*.json` name. A file appearing at the final name is then a
//! complete document; a non-atomic writer that leaves a partial final file
//! is retained on the EOF classification and retried on a later pass.
//!
//! `{"at": <epoch-ms>}` requests carry an absolute due and are therefore
//! stable across retries: a repeated identical file matches the SQL
//! idempotency identity `(session, key, due_ms, note)` and settles to the
//! same row. `{"in": <delay-ms>}` is relative to each pass's clock, so a
//! file that survives a pass and is re-read later resolves a different due;
//! if a row with the same `(session, key)` already exists with another due,
//! the SQL definer raises `23505` (a field clash, not an idempotent match).
//! That verdict is permanent for the file: the conflicting leftover is
//! removed and the ledger still holds exactly the one original row.
//!
//! ## Where the pane lives relative to checkpoints and backups
//!
//! The pane is `<workspace>/.spawn/follow-ups/`. The workspace checkpoint
//! Merkle walk excludes the root-level `.spawn` build-output directory by
//! name ([`spawn_host::cas_merkle::BUILD_OUTPUT`], which lists `"target"`
//! and `".spawn"`), so request files are not part of D6 workspace
//! checkpoints unless explicitly tracked. `spawn backup` backs up the
//! database/control state (`pg_dump`) and git bundles rather than walking
//! agent workspaces, so these pane files are not backup content either.
//! Both exclusions are properties of those specific mechanisms, not a
//! blanket guarantee for every tool that reads the workspace.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use spawn_core::follow_up::{OpenFollowUp, Request};
use spawn_core::id::SessionId;
use spawn_core::port::StoreError;
use spawn_core::redact::{REDACTED, redact};
use spawn_host::agent_files;
use spawn_host::tree_path::TreePath;
use spawn_postgres::PostgresStore;

use crate::deliver::Mounts;
use crate::dispatch::Facts;

/// Where a resident's follow-up requests wait, relative to its workspace.
///
/// The `.spawn` component is the same root-level build-output directory the
/// checkpoint walk excludes via [`spawn_host::cas_merkle::BUILD_OUTPUT`];
/// see the module docs for the transitive checkpoint/backup wording.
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

/// One agent pane that held at least one candidate `*.json` entry during
/// the scan phase. `names` stays in deterministic name order.
struct PendingPane<'a> {
    agent: &'a str,
    workspace: PathBuf,
    names: Vec<Vec<u8>>,
}

/// The closed disposition of one scanned request entry after the collector
/// has read and (possibly) recorded it. The collect loop owns the removal
/// and appends the honest removal result to the line.
enum FileOutcome {
    /// The request was recorded or idempotently matched; the entry is a
    /// regular file and is unlinked after the verdict line. The payload is
    /// the accepted message without the `follow-up: agent: name:` prefix.
    Accepted(String),
    /// A permanent verdict the entry can never satisfy; the entry is
    /// removed when the safe layer can unlink it. The payload is the
    /// refusal reason without the line prefix.
    Refused(String),
    /// A condition that may clear on a later pass; the entry is left in
    /// place and the payload explains why.
    Retained(String),
    /// The entry disappeared between the scan and the read; informational
    /// only, nothing to remove.
    Gone(String),
}

/// Read and record the follow-up requests waiting in each agent's
/// `.spawn/follow-ups/` under the already-built `mounts` (the same mounts
/// `dispatch::step` uses: loop root first, then the D6 L1 root), in
/// deterministic name order. Panes are scanned first; when no `*.json`
/// candidate exists the function returns no lines and reads no ledger.
/// Settled files are removed with the removal result reported on the line;
/// one the store or the file host could not take definitively stays for the
/// next pass. Returns log lines.
pub(crate) fn collect(store: &PostgresStore, rows: &[Facts], mounts: &Mounts) -> Vec<String> {
    let mut lines = Vec::new();
    let mut agents: Vec<&str> = rows.iter().map(|facts| facts.agent_id.as_str()).collect();
    agents.sort_unstable();
    agents.dedup();
    if agents.is_empty() {
        return lines;
    }
    let pane_dir = TreePath::from(FOLLOW_UPS);

    // Phase 1 — scan every named agent's pane through the safe file layer
    // and collect the candidate entries. This is pure filesystem work and
    // happens before any database read, so an idle pass (no request files
    // anywhere) costs zero SQL statements.
    let mut pending: Vec<PendingPane<'_>> = Vec::new();
    for agent in agents {
        // The agent id is dispatch-facts data and is resident-influenced in
        // principle; sanitize it for every log line while the raw `agent`
        // stays the lookup key for `Mounts` and ownership.
        let safe_agent = log_safe(agent);
        let Some(workspace) = mounts.dir(agent) else {
            continue;
        };
        let mut names = match agent_files::list(&workspace, &pane_dir) {
            Ok(names) => names,
            Err(error) => {
                lines.push(format!(
                    "follow-up: {safe_agent}: {}",
                    log_safe(&error.to_string())
                ));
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
        pending.push(PendingPane {
            agent,
            workspace,
            names,
        });
    }
    if pending.is_empty() {
        return lines;
    }

    // Phase 2 — one open-ledger snapshot for the whole pass's per-session
    // Rust cap counts. The pass's own inserts are not folded into these
    // counts; the SQL cap is the backstop for a burst past 32 and its
    // `23514` is a permanent refusal for the excess file. A snapshot read
    // failure keeps every candidate for the next pass, exactly as before.
    let (_snapshot_now, open) = match store.open_follow_ups() {
        Ok(ledger) => ledger,
        Err(error) => {
            lines.push(format!(
                "follow-up: ledger read failed ({}); request files kept for the next pass",
                log_safe(&error.to_string())
            ));
            return lines;
        }
    };
    let mut open_count: BTreeMap<&str, usize> = BTreeMap::new();
    for row in &open {
        *open_count.entry(row.session_id().as_str()).or_insert(0) += 1;
    }

    // Phase 3 — resolve ownership per pane, then settle each entry.
    for pane in pending {
        let agent = pane.agent;
        let safe_agent = log_safe(agent);
        let session = match owning_session(agent, rows) {
            Ok(session) => session,
            Err(reason) => {
                lines.push(format!(
                    "follow-up: {safe_agent}: {}; {} request file(s) kept for a later pass",
                    reason.note(),
                    pane.names.len()
                ));
                continue;
            }
        };
        let count = open_count.get(session.as_str()).copied().unwrap_or(0);
        for name_bytes in pane.names {
            let Ok(name) = String::from_utf8(name_bytes) else {
                // A non-UTF-8 name cannot be addressed as a `TreePath`;
                // leave it exactly as ack does.
                continue;
            };
            let safe_name = log_safe(&name);
            let path = TreePath::from(format!("{FOLLOW_UPS}/{name}").as_str());
            let outcome = settle_one(store, &pane.workspace, &path, count, &session, &open);
            lines.push(report_outcome(
                &pane.workspace,
                &path,
                &safe_agent,
                &safe_name,
                outcome,
            ));
        }
    }
    lines
}

/// Render one settlement outcome as its log line and perform the removal
/// the disposition calls for. `Accepted`/`Refused` entries are unlinked;
/// a removal failure is folded into the line honestly (the entry stays for
/// a later pass or manual cleanup). `Retained`/`Gone` are reported only.
fn report_outcome(
    workspace: &Path,
    path: &TreePath,
    agent: &str,
    safe_name: &str,
    outcome: FileOutcome,
) -> String {
    match outcome {
        FileOutcome::Accepted(detail) => {
            let mut line = format!("follow-up: {agent}: {safe_name}: {detail}");
            if let Err(error) = agent_files::remove(workspace, path) {
                let _ = write!(
                    &mut line,
                    "; accepted but the file could not be removed: {}; left in place for a later idempotent pass",
                    log_safe(&error.to_string())
                );
            }
            line
        }
        FileOutcome::Refused(detail) => {
            let mut line = format!("follow-up: {agent}: {safe_name}: {detail}");
            match agent_files::remove(workspace, path) {
                Ok(()) => line.push_str("; refused and removed"),
                Err(error) => {
                    let _ = write!(
                        &mut line,
                        "; refused but the entry could not be removed: {}; left in place for manual cleanup",
                        log_safe(&error.to_string())
                    );
                }
            }
            line
        }
        FileOutcome::Retained(detail) | FileOutcome::Gone(detail) => {
            format!("follow-up: {agent}: {safe_name}: {detail}")
        }
    }
}

/// Sanitize one dynamic fragment for a single log line.
///
/// The pipeline is deliberately three stages (R4, Codex CR R3):
///
/// 1. Run the shared `spawn_core::redact::redact` to a fixed point (at most
///    four passes, stopping as soon as a pass changes nothing) on the raw
///    text. The global redactor owns the structured shapes — credential
///    headers (including an `X-…-token` name), bearer tokens, assignments
///    and JSON keys — and its boundary semantics are shared with the data
///    path (`FollowUpNote` decoding and `Request::replay_match`), so they
///    must not be tightened for log rendering.
/// 2. Apply the module-local [`scrub_separator_prefixed_keys`], which closes
///    the glued-separator class (`req_ghp_…`, `req-ghp_…`,
///    `req_AKIA…_1`, `session_ghp_…`) with stricter `_`/`-` boundaries.
///    Keeping this scan local to the log renderer means ordinary names such
///    as `model-sk-learn-feature-import.json` and header names such as
///    `X-sk-service-account-token` keep exactly the global redactor's
///    behavior everywhere else.
/// 3. Run the shared redactor once more over the local scrub result, then
///    render every character with `char::escape_default` so control bytes
///    (including a raw newline in a resident-controlled file name) become
///    literal escape sequences and the fragment can never forge another
///    log line. Redaction happens on raw text; escaping only makes the
///    result single-line.
fn log_safe(text: &str) -> String {
    let mut scrubbed = text.to_owned();
    for _ in 0..4 {
        let next = redact(&scrubbed);
        if next == scrubbed {
            break;
        }
        scrubbed = next;
    }
    let scrubbed = scrub_separator_prefixed_keys(&scrubbed);
    let scrubbed = redact(&scrubbed);
    scrubbed.chars().flat_map(char::escape_default).collect()
}

/// Scan `text` for prefixed credentials glued to surrounding text through a
/// `_` or `-` separator and replace each match with [`REDACTED`].
///
/// This is the log-rendering-only counterpart of the shared redactor's
/// `prefixed_keys` scan with a stricter boundary: at the prefix start (and
/// at an AKIA key's trailing edge) `_` and `-` count as separators, so a
/// resident-controlled name like `req_ghp_<token>.json` or
/// `req_AKIA…EXAMPLE_1.json` is still scrubbed. Inside a matched token the
/// body still uses [`separator_key_body_byte`] (which treats `_`/`-` as
/// word bytes), so a token that itself contains separators
/// (`sk-ant-api03-…`, `github_pat_…_…`) is consumed in full.
///
/// The caller runs the shared redactor first, so structured credential
/// values are already gone before this name-oriented scan runs.
fn scrub_separator_prefixed_keys(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut at = 0usize;
    while at < bytes.len() {
        let boundary = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let length = if boundary {
            separator_prefixed_match_len(&bytes[at..])
        } else {
            None
        };
        if let Some(length) = length {
            // Every match starts at an ASCII prefix byte and ends after an
            // ASCII run, so `at..at + length` are char boundaries of `text`.
            out.push_str(&text[cursor..at]);
            out.push_str(REDACTED);
            cursor = at + length;
            at = cursor;
        } else {
            at += 1;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

/// Length of a separator-glued prefixed credential beginning at `bytes[0]`,
/// or `None` when no credential shape matches. The leading/trailing boundary
/// is the caller's responsibility (it applies the strict alphanumeric rule).
fn separator_prefixed_match_len(bytes: &[u8]) -> Option<usize> {
    const PREFIXES: [(&str, usize); 7] = [
        ("github_pat_", 20),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("sk-", 16),
    ];
    let prefix_length = PREFIXES.iter().find_map(|(prefix, least)| {
        let rest = bytes.strip_prefix(prefix.as_bytes())?;
        let body = rest
            .iter()
            .take_while(|byte| separator_key_body_byte(**byte))
            .count();
        (body >= *least).then_some(prefix.len() + body)
    });
    // An AWS access key id: `AKIA` plus 16 upper-case letters or digits,
    // with a strict alphanumeric trailing boundary so `AKIA…EXAMPLE_1`
    // ends the key while `AKIA…EXAMPLE1` (one more alphanumeric) is not a
    // key.
    let aws_length = bytes
        .get(..20)
        .is_some_and(|key| {
            key.starts_with(b"AKIA")
                && key[4..]
                    .iter()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
                && bytes
                    .get(20)
                    .is_none_or(|next| !next.is_ascii_alphanumeric())
        })
        .then_some(20);
    // Same priority as the shared scanner: elided `sk-` form first, then a
    // full prefix body, then an AWS key id.
    elided_separator_sk_key_len(bytes)
        .or(prefix_length)
        .or(aws_length)
}

/// Word byte for a credential-token BODY scan: ASCII alphanumeric plus `_`
/// and `-`. This deliberately matches the shared redactor's `word_byte` so
/// separator-bearing token bodies are consumed whole; the strict separator
/// rule applies only at match boundaries.
fn separator_key_body_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Length of an elided `sk-` key at the start of `bytes` for the local glue
/// scan: `sk-`, then nothing or token bytes ending in `-` (`ant-`,
/// `proj-`), `...` or `…`, then at least 4 tail bytes
/// (`sk-ant-...AbCd1234`). The head must end in `-`, so a word such as
/// `sk-learn...done` stays intact. Semantics mirror the shared redactor's
/// private `elided_sk_key_len`.
fn elided_separator_sk_key_len(bytes: &[u8]) -> Option<usize> {
    let rest = bytes.strip_prefix(b"sk-")?;
    let head = rest
        .iter()
        .take_while(|byte| separator_key_body_byte(**byte))
        .count();
    if head != 0 && rest[head - 1] != b'-' {
        return None;
    }
    let after = &rest[head..];
    let dots = if after.starts_with(b"...") {
        3
    } else if after.starts_with("\u{2026}".as_bytes()) {
        "\u{2026}".len()
    } else {
        return None;
    };
    let tail = after[dots..]
        .iter()
        .take_while(|byte| elided_separator_tail_byte(**byte))
        .count();
    (tail >= 4).then_some(3 + head + dots + tail)
}

/// A byte of an elided key's tail: printable, non-space ASCII that does not
/// close or enclose what holds the key (a quote, `,`, `;`, a closing
/// bracket, `>`). Mirrors the shared redactor's `elided_tail_byte`.
fn elided_separator_tail_byte(byte: u8) -> bool {
    byte.is_ascii_graphic() && !b"'\"`,;)]}>".contains(&byte)
}

/// Render a serde JSON parse failure without its raw message: the closed
/// category (`io`/`syntax`/`data`/`eof`) plus the 1-based location. The raw
/// serde text can echo a rejected field's value (for example the
/// `session_id` an unknown-field request carried), so it never reaches the
/// log (issue #442 P2-5).
fn json_error_detail(error: &serde_json::Error) -> String {
    let category = match error.classify() {
        serde_json::error::Category::Io => "io",
        serde_json::error::Category::Syntax => "syntax",
        serde_json::error::Category::Data => "data",
        serde_json::error::Category::Eof => "eof",
    };
    format!(
        "JSON {category} error at line {} column {}",
        error.line(),
        error.column()
    )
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

/// Read, validate and record one request entry, returning its closed
/// [`FileOutcome`]. The caller performs the removal the outcome implies and
/// appends the honest removal result to the line.
///
/// `open_count` is the pass snapshot's per-session count and `open` is the
/// same snapshot's rows, used by [`Request::validate_with_open_replay`] so a
/// leftover exact replay (an aged `At` file or a cap-bound retry) reaches
/// SQL idempotency exactly as the owner CLI does (R2 P2-1). The validation
/// clock is sampled fresh here so a file processed late in a long pass is
/// not checked against a stale instant (issue #442 P2-3).
fn settle_one(
    store: &PostgresStore,
    workspace: &Path,
    path: &TreePath,
    open_count: usize,
    session: &SessionId,
    open: &[OpenFollowUp],
) -> FileOutcome {
    let bytes = match agent_files::read_regular(workspace, path, REQUEST_LIMIT) {
        Ok(Some((bytes, _, false))) => bytes,
        // The bounded read reports `more` when the file exceeds the limit;
        // the truncated bytes are never parsed as a request. Permanent: the
        // writer must shrink the request. The detail is static: the
        // sanitized file name is already the line prefix, and interpolating
        // the raw `TreePath` here would let a crafted name inject log lines
        // (R2 P1-1).
        Ok(Some((_, _, true))) => {
            return FileOutcome::Refused(format!(
                "request entry is larger than {REQUEST_LIMIT} bytes"
            ));
        }
        // The entry vanished between the scan and the read; static detail
        // for the same log-injection reason (R2 P1-1).
        Ok(None) => {
            return FileOutcome::Gone("the request entry vanished before it was read".to_owned());
        }
        // A symlink, a non-regular entry (including a directory named
        // `dir.json`) or an unsafe path is a permanent property of this
        // path: the safe read refused it and the collect loop removes the
        // entry itself (never its target). A host `Failed` IO error is not a
        // verdict on the entry, so it is retained for a later pass (P2-2).
        Err(
            error @ (agent_files::AgentFileError::NotRegular(_)
            | agent_files::AgentFileError::Unsafe(_)),
        ) => {
            return FileOutcome::Refused(log_safe(&error.to_string()));
        }
        Err(error) => {
            return FileOutcome::Retained(format!(
                "could not read the request file: {}; kept for a later pass",
                log_safe(&error.to_string())
            ));
        }
    };
    // `deny_unknown_fields` makes a `session_id` or any extra field a
    // parse error; invalid UTF-8 and malformed JSON land here too. The log
    // carries only the category and location (P2-5), never the raw serde
    // message that could echo a rejected value.
    let request = match serde_json::from_slice::<Request>(&bytes) {
        Ok(request) => request,
        Err(error) => {
            let detail = json_error_detail(&error);
            if error.is_eof() {
                // A truncated document is what a non-atomic writer leaves at
                // the final name mid-write; the next pass re-reads the
                // completed file. Retain rather than destroy (P2-4).
                return FileOutcome::Retained(format!(
                    "is not a complete follow-up request ({detail}); the file may still be written; kept for a later pass"
                ));
            }
            return FileOutcome::Refused(format!("is not a follow-up request ({detail})"));
        }
    };
    let now = match store.follow_up_now_ms() {
        Ok(now) => now,
        Err(error) => {
            return FileOutcome::Retained(format!(
                "database clock read failed: {}; kept for a later pass",
                log_safe(&error.to_string())
            ));
        }
    };
    let validated = match request.validate_with_open_replay(now, open_count, session, open) {
        Ok(validated) => validated,
        Err(refusal) => {
            return FileOutcome::Refused(log_safe(&refusal.to_string()));
        }
    };
    let id = match store.follow_up_set(session, &validated) {
        Ok(id) => id,
        Err(error) => {
            if retryable_store_error(&error) {
                return FileOutcome::Retained(format!(
                    "store could not record the request: {}; kept for a later pass",
                    log_safe(&error.to_string())
                ));
            }
            return FileOutcome::Refused(format!(
                "store refused: {}",
                log_safe(&error.to_string())
            ));
        }
    };
    // The SQL function returns the existing id on an idempotent key match,
    // so this line covers both a fresh record and a repeated file (including
    // the snapshot replay rescue). Every dynamic fragment is sanitized.
    FileOutcome::Accepted(format!(
        "accepted as follow-up #{} for session {} (key {})",
        id.as_i64(),
        log_safe(session.as_str()),
        log_safe(validated.key().as_str())
    ))
}

/// Whether a store failure should leave the request file for another pass.
///
/// A definitive verdict on this request — a non-privilege
/// [`StoreError::Rejected`], or a SQLSTATE the `spawn_follow_up_set`
/// definer raises for a permanent validation/constraint failure — settles
/// the file as a refusal and the caller removes it. Two timing/role cases
/// are deliberately retryable:
///
/// * `StoreError::Rejected` carrying `(42501)` is an insufficient-privilege
///   role condition (the restricted login lacks EXECUTE or table rights);
///   a later pass as the owner can record the file (P2-6). Other
///   `Rejected` verdicts (hand-built messages, `23P01` exclusion) stay
///   permanent, preserving the classifier's closed contract.
/// * the lead-window `22023` whose message names the `55000..7776000000`
///   window is the validation-to-commit stall case: the Rust check used a
///   clock sampled just before the SQL function's lock-held clock, and a
///   stall over the 5 s grace turns an exact `{"in":60000}` into this
///   state. Re-reading the file with a fresh clock next pass accepts it
///   (P2-3). Every other `22023` (shape/session/key/note) is permanent.
///
/// Every other failure (the database unreachable, a deadlock or
/// serialization state, a lease or corruption fault, or an unclassified
/// backend state) is not a verdict on the file's contents: keeping the file
/// never loses a resident's request.
fn retryable_store_error(error: &StoreError) -> bool {
    match error {
        StoreError::Rejected(message) => message.contains("(42501)"),
        // A lost lease or corrupt stored data is not a verdict on the
        // request file either; keeping it is the fail-safe choice.
        StoreError::Unreachable(_) | StoreError::Corrupt(_) | StoreError::LeaseLost { .. } => true,
        StoreError::Backend(message) => {
            if is_lead_window_22023(message) {
                true
            } else {
                !is_permanent_sql_verdict(message)
            }
        }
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

/// Whether a `(22023)` backend message is specifically the lead-window
/// rejection (`follow-up due time must be within 55000..7776000000 ms
/// ahead of the database clock ...`), i.e. the transit-stall case that must
/// retain the file rather than settle it (issue #442 P2-3).
fn is_lead_window_22023(message: &str) -> bool {
    message.contains("(22023)") && message.contains("55000..7776000000")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use postgres::{Client, NoTls};
    use serde_json::{Value, json};
    use spawn_core::command::{CommandAction, Outcome, Submission};
    use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, SessionSeq, Source};
    use spawn_core::follow_up::{MAX_DELAY_MS, MIN_DELAY_MS};
    use spawn_core::id::{AgentId, ExecutionId, IdempotencyKey, Principal, SessionId};
    use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
    use spawn_core::port::{CommandQueue, EventLog, StoreError};
    use spawn_postgres::PostgresStore;
    use spawn_postgres::testing::{TestSchema, test_connect_options};

    use crate::deliver::{Mounts, Waits};
    use crate::dispatch::Facts;
    use crate::supervise::{Charter, SUPERVISOR_AGENT, SUPERVISOR_SESSION};

    use super::{
        FOLLOW_UPS, Ownership, collect, is_lead_window_22023, is_permanent_sql_verdict, log_safe,
        owning_session, retryable_store_error,
    };

    static QA_ORDINAL: AtomicU64 = AtomicU64::new(0);

    fn facts(agent: &str, session: &str, live: bool) -> Facts {
        serde_json::from_value(json!({"agent_id": agent, "session_id": session, "live": live}))
            .unwrap()
    }

    fn req_bytes(when: &Value, note: &str, key: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({"when": when, "note": note, "key": key})).unwrap()
    }

    fn line_named<'a>(lines: &'a [String], name: &str) -> &'a String {
        lines
            .iter()
            .find(|l| l.contains(name))
            .unwrap_or_else(|| panic!("missing {name}: {lines:?}"))
    }

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(case: &str) -> Self {
            let n = QA_ORDINAL.fetch_add(1, Ordering::Relaxed);
            let ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let p = std::env::temp_dir()
                .join(format!("qa441-fu-{}-{ns:x}-{n}-{case}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn pane(&self, agent: &str) -> PathBuf {
            self.0.join(agent).join(FOLLOW_UPS)
        }

        fn write(&self, agent: &str, name: &str, bytes: &[u8]) {
            let pane = self.pane(agent);
            std::fs::create_dir_all(&pane).unwrap();
            std::fs::write(pane.join(name), bytes).unwrap();
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Qa441 {
        store: PostgresStore,
        schema: TestSchema,
        root: TempRoot,
        session: String,
    }

    impl Qa441 {
        fn new(case: &str) -> Self {
            let schema = TestSchema::new(case);
            let store = schema.store();
            let root = TempRoot::new(case);
            let n = QA_ORDINAL.fetch_add(1, Ordering::Relaxed);
            let session = format!("session_{case}_{n}");
            Self {
                store,
                schema,
                root,
                session,
            }
        }

        fn admin(&self) -> Client {
            let mut c = Client::connect(self.schema.url(), NoTls).unwrap();
            c.batch_execute(&format!("set search_path to {}", self.schema.name()))
                .unwrap();
            c
        }

        fn db_now_ms(&self) -> i64 {
            self.store.open_follow_ups().unwrap().0.0
        }

        fn collect(&self, rows: &[Facts]) -> Vec<String> {
            collect(&self.store, rows, &Mounts::of_host(&self.root.0))
        }

        fn count(&self, session: &str) -> i64 {
            self.admin()
                .query_one(
                    "select count(*) from spawn_follow_ups where session_id = $1",
                    &[&session],
                )
                .unwrap()
                .get(0)
        }

        fn row(&self, session: &str, key: &str) -> Option<(i64, i64, String, String)> {
            self.admin()
                .query_opt(
                    "select id, due_ms, note, status from spawn_follow_ups where session_id = $1 and key = $2",
                    &[&session, &key],
                )
                .unwrap()
                .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        }
    }

    #[test]
    fn classifier_ownership_and_log_safe_redaction_matrix() {
        // Error classification.
        assert!(!retryable_store_error(&StoreError::Rejected("v".into())));
        assert!(retryable_store_error(&StoreError::Rejected(
            "permission denied (42501)".into()
        )));
        assert!(retryable_store_error(&StoreError::Unreachable(
            "down".into()
        )));
        for code in ["(22023)", "(23505)", "(23514)"] {
            assert!(!retryable_store_error(&StoreError::Backend(format!(
                "err {code}"
            ))));
            assert!(is_permanent_sql_verdict(&format!("err {code}")));
        }
        let stall = "follow-up due time must be within 55000..7776000000 ms ahead of the database clock (60 s minimum with a 5 s validation-to-commit grace) (22023)";
        assert!(
            is_lead_window_22023(stall)
                && retryable_store_error(&StoreError::Backend(stall.into()))
        );
        assert!(retryable_store_error(&StoreError::Backend(
            "closed (57P01)".into()
        )));

        // Ownership matrix.
        assert_eq!(
            owning_session("a", &[facts("a", "session_1", false)])
                .unwrap()
                .as_str(),
            "session_1"
        );
        assert_eq!(
            owning_session(
                "a",
                &[
                    facts("a", "session_old", false),
                    facts("a", "session_live", true)
                ]
            )
            .unwrap()
            .as_str(),
            "session_live"
        );
        assert_eq!(
            owning_session("a", &[facts("b", "session_b", true)]).unwrap_err(),
            Ownership::UnknownAgent
        );
        assert_eq!(
            owning_session(
                "a",
                &[
                    facts("a", "session_1", false),
                    facts("a", "session_2", false)
                ]
            )
            .unwrap_err(),
            Ownership::Inactive
        );
        assert_eq!(
            owning_session(
                "a",
                &[facts("a", "session_1", true), facts("a", "session_2", true)]
            )
            .unwrap_err(),
            Ownership::Ambiguous
        );
        assert_eq!(
            owning_session("a", &[facts("a", "bad space", true)]).unwrap_err(),
            Ownership::InvalidSession
        );

        // Redaction: shared data-path vs module-local glued separator scan + control escaping.
        assert_eq!(
            spawn_core::redact::redact("X-sk-service-account-token: opaquevalue"),
            "X-sk-service-account-token: [redacted]"
        );
        assert_eq!(
            spawn_core::redact::redact("model-sk-learn-feature-import.json"),
            "model-sk-learn-feature-import.json"
        );
        for (inp, exp) in [
            (
                "req_ghp_0123456789abcdefABCDEF0123.json",
                "req_[redacted].json",
            ),
            (
                "req-ghp_0123456789abcdefABCDEF0123.json",
                "req-[redacted].json",
            ),
            (
                "req_sk-ant-api03-AbCdEf0123456789xyz.json",
                "req_[redacted].json",
            ),
            ("req_AKIAIOSFODNN7EXAMPLE_1.json", "req_[redacted]_1.json"),
            (
                "session_ghp_0123456789abcdefABCDEF0123",
                "session_[redacted]",
            ),
        ] {
            let out = log_safe(inp);
            assert_eq!(out, exp);
            assert_eq!(log_safe(&out), out);
        }
        assert!(log_safe("evil\nforged").contains("evil\\nforged"));
    }

    #[test]
    fn collect_security_symlinks_oob_boundaries_and_redaction_matrix() {
        let q = Qa441::new("fu_sec");
        let agent = "agent_sec";
        let now = q.db_now_ms();
        for (name, when, note, key) in [
            (
                "a-sk.json",
                json!({"in": MIN_DELAY_MS}),
                "use sk-ant-api03-Qa441SecretToken0001 ok",
                "k-sk",
            ),
            (
                "b-at.json",
                json!({"at": now + MAX_DELAY_MS}),
                "run --password=hunter2 now",
                "k-at",
            ),
            ("c-8d.json", json!({"in": 691_200_000}), "eight day", "k-8d"),
            (".dot.json", json!({"in": 120_000}), "dot", "k-dot"),
            (
                "h-soon.json",
                json!({"in": MIN_DELAY_MS - 1}),
                "n",
                "k-soon",
            ),
            ("i-far.json", json!({"in": MAX_DELAY_MS + 1}), "n", "k-far"),
            ("j-multiline.json", json!({"in": 120_000}), "a\nb", "k-ml"),
        ] {
            q.root.write(agent, name, &req_bytes(&when, note, key));
        }
        q.root.write(agent, "notes.txt", b"ignored");

        let outside = q.root.0.join("outside.json");
        std::fs::write(&outside, b"untouched").unwrap();
        std::os::unix::fs::symlink(&outside, q.root.pane(agent).join("d-link.json")).unwrap();
        q.root.write(
            agent,
            "req_ghp_0123456789abcdefABCDEF0123.json",
            &vec![b'x'; 65 * 1024],
        );
        std::fs::create_dir_all(q.root.pane(agent).join("e-dir.json")).unwrap();
        let bad_utf8 = OsStr::from_bytes(b"bad-\xff.json");
        std::fs::write(q.root.pane(agent).join(bad_utf8), b"{}").unwrap();
        q.root.write(agent, "f-bad.json", b"{not json");
        q.root.write(
            agent,
            "g-unk.json",
            &serde_json::to_vec(
                &json!({"when":{"in":120_000},"note":"n","key":"k","session_id":"session_evil"}),
            )
            .unwrap(),
        );

        let sym_out = q.root.0.join("sym-out");
        std::fs::create_dir_all(sym_out.join("follow-ups")).unwrap();
        std::fs::write(sym_out.join("follow-ups/evil.json"), b"stay").unwrap();
        std::fs::create_dir_all(q.root.0.join("agent_sym")).unwrap();
        std::os::unix::fs::symlink(&sym_out, q.root.0.join("agent_sym/.spawn")).unwrap();

        let rows = vec![
            facts(agent, &q.session, true),
            facts("agent_sym", "session_sym_1", true),
        ];
        let lines = q.collect(&rows);
        let joined = lines.join("\n");
        for secret in [
            "Qa441SecretToken0001",
            "hunter2",
            "0123456789abcdefABCDEF0123",
            "session_evil",
        ] {
            assert!(
                !joined.contains(secret),
                "secret leaked: {secret} in {joined}"
            );
        }
        assert_eq!(q.count(&q.session), 3);
        assert_eq!(q.row(&q.session, "k-sk").unwrap().2, "use [redacted] ok");
        assert_eq!(
            q.row(&q.session, "k-at").unwrap().2,
            "run --password=[redacted] now"
        );
        assert!(outside.exists() && q.root.pane(agent).join("e-dir.json").is_dir());
        assert!(
            q.root.pane(agent).join(".dot.json").exists()
                && q.root.pane(agent).join(bad_utf8).exists()
        );
        assert!(line_named(&lines, "d-link.json").contains("is a symlink"));
        assert!(line_named(&lines, "e-dir.json").contains("could not be removed"));
        assert!(joined.contains("not a directory of the workspace"));
    }

    #[test]
    fn collect_caps_conflicts_idempotency_ownership_and_transient_recovery_matrix() {
        let q = Qa441::new("fu_caps");
        q.root.write(
            "agent_hold",
            "hold.json",
            &req_bytes(&json!({"in": 120_000}), "hold", "k-hold"),
        );
        let hold_lines = q.collect(&[
            facts("agent_hold", "session_d1", false),
            facts("agent_hold", "session_d2", false),
        ]);
        assert!(
            hold_lines[0].contains("kept for a later pass")
                && q.root.pane("agent_hold").join("hold.json").exists()
        );

        let agent = "agent_idem";
        let at = q.db_now_ms() + 300_000;
        let bytes = req_bytes(&json!({"at": at}), "idem note", "k-idem");
        q.root.write(agent, "r1.json", &bytes);
        let rows = vec![facts(agent, &q.session, true)];
        let _ = q.collect(&rows);
        let id1 = q.row(&q.session, "k-idem").unwrap().0;
        q.root.write(agent, "r2.json", &bytes);
        assert!(line_named(&q.collect(&rows), "r2.json").contains(&format!("follow-up #{id1}")));
        q.root.write(
            agent,
            "clash.json",
            &req_bytes(&json!({"in": 180_000}), "other", "k-idem"),
        );
        assert!(line_named(&q.collect(&rows), "clash.json").contains("(23505)"));
        assert_eq!(q.row(&q.session, "k-idem").unwrap().2, "idem note");

        for i in 0..32u32 {
            q.root.write(
                agent,
                &format!("b-{i:02}.json"),
                &req_bytes(&json!({"in": 120_000}), "b", &format!("kb-{i:02}")),
            );
        }
        let burst = q.collect(&rows);
        assert_eq!(q.count(&q.session), 32);
        assert!(line_named(&burst, "b-31.json").contains("(23514)"));
        q.root.write(
            agent,
            "over.json",
            &req_bytes(&json!({"in": 120_000}), "over", "k-over"),
        );
        assert!(
            line_named(&q.collect(&rows), "over.json").contains("maximum of 32 open follow-ups")
        );

        let qt = Qa441::new("fu_trans");
        qt.root.write(
            "agent_t",
            "keep.json",
            &req_bytes(&json!({"in": 120_000}), "recover", "k-rec"),
        );
        let mut admin = qt.admin();
        let pids: Vec<i32> = admin
            .query("select pid from pg_stat_activity where application_name = $1 and pid <> pg_backend_pid()", &[&qt.schema.name()])
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        for pid in pids {
            admin
                .execute("select pg_terminate_backend($1)", &[&pid])
                .unwrap();
        }
        let tr_rows = vec![facts("agent_t", &qt.session, true)];
        let fail_lines = qt.collect(&tr_rows);
        assert!(
            fail_lines[0].contains("ledger read failed")
                && qt.root.pane("agent_t").join("keep.json").exists()
        );
        let store2 = PostgresStore::connect_in_schema_with_options(
            qt.schema.url(),
            qt.schema.name(),
            &test_connect_options(),
        )
        .unwrap();
        let ok_lines = collect(&store2, &tr_rows, &Mounts::of_host(&qt.root.0));
        assert!(line_named(&ok_lines, "keep.json").contains("accepted as follow-up #"));
        assert_eq!(qt.count(&qt.session), 1);
    }

    fn seed_waiting_supervisor(store: &PostgresStore) {
        let deployed = Charter::deployed("spawn");
        let start_cmd = store
            .submit(
                &Principal::new("spawn-liveness").unwrap(),
                &Submission {
                    agent_id: AgentId::new(SUPERVISOR_AGENT).unwrap(),
                    session_id: SessionId::new(SUPERVISOR_SESSION).unwrap(),
                    idempotency_key: IdempotencyKey::new("sup-start-1").unwrap(),
                    action: CommandAction::Start {
                        engine: ENGINE.into(),
                        prompt: "supervise".into(),
                        parent_session_id: None,
                        from: None,
                        model: None,
                        charter: Some(deployed.hash),
                        model_label: None,
                    },
                },
            )
            .unwrap();
        let claimed = store
            .claim("qa441-w", Duration::from_mins(1))
            .unwrap()
            .unwrap();
        store.finish(&claimed, &Outcome::Succeeded).unwrap();
        let exec = Some(ExecutionId::new("exec_qa441_step").unwrap());
        store
            .append(NewEvent {
                agent_id: AgentId::new(SUPERVISOR_AGENT).unwrap(),
                session_id: SessionId::new(SUPERVISOR_SESSION).unwrap(),
                execution_id: exec.clone(),
                source: Source::Bridge,
                source_event_id: Some("sup-native-1".into()),
                kind: EventKind::NativeSessionStarted {
                    engine: ENGINE.into(),
                    native_session_id: "native_sup_qa441".into(),
                    transcript_path: None,
                    engine_version: None,
                },
            })
            .unwrap();
        store
            .append(NewEvent {
                agent_id: AgentId::new(SUPERVISOR_AGENT).unwrap(),
                session_id: SessionId::new(SUPERVISOR_SESSION).unwrap(),
                execution_id: exec.clone(),
                source: Source::Bridge,
                source_event_id: Some("sup-exec-1".into()),
                kind: EventKind::ExecutionStarted {
                    engine: ENGINE.into(),
                    workspace: spawn_core::id::WorkspaceId::new(
                        "agent_supervisor:/workspaces/agent_supervisor",
                    )
                    .unwrap(),
                    command_id: start_cmd,
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .unwrap();
        let mut obs = Observation::basic(
            SemanticState::Waiting,
            None,
            SessionSeq(4),
            Confidence::new(0.95).unwrap(),
            "rules",
        );
        obs.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        store
            .append(NewEvent {
                agent_id: AgentId::new(SUPERVISOR_AGENT).unwrap(),
                session_id: SessionId::new(SUPERVISOR_SESSION).unwrap(),
                execution_id: exec,
                source: Source::Observer,
                source_event_id: Some("sup-obs-1".into()),
                kind: EventKind::ObservationRecorded { observation: obs },
            })
            .unwrap();
    }

    #[test]
    fn step_collects_before_read_plan_and_digests_redacted_note() {
        let schema = TestSchema::new("qa441_step_order");
        let store = Arc::new(schema.store());
        let root = TempRoot::new("step");
        seed_waiting_supervisor(&store);

        let at = store.open_follow_ups().unwrap().0.0 + 180_000;
        root.write(
            SUPERVISOR_AGENT,
            "step-fu.json",
            &req_bytes(
                &json!({"at": at}),
                "step sk-ant-api03-Qa441StepSecret0002 rotate",
                "step-k",
            ),
        );
        let (lines1, due_ms) = crate::dispatch::step(
            &store,
            true,
            "spawn",
            Some(&root.0),
            &crate::disk::Monitor::new(None),
            &crate::dispatch::Bounds::default(),
            Waits::default(),
        )
        .unwrap();
        assert!(due_ms.is_some() && !lines1.join("\n").contains("Qa441StepSecret0002"));

        let mut admin = Client::connect(schema.url(), NoTls).unwrap();
        admin
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .unwrap();
        let id: i64 = admin
            .query_one("select id from spawn_follow_ups where key = 'step-k'", &[])
            .unwrap()
            .get(0);
        admin
            .execute(
                "update spawn_follow_ups set due_ms = spawn_now_ms() - 5000 where id = $1",
                &[&id],
            )
            .unwrap();
        let (lines2, _) = crate::dispatch::step(
            &store,
            true,
            "spawn",
            Some(&root.0),
            &crate::disk::Monitor::new(None),
            &crate::dispatch::Bounds::default(),
            Waits::default(),
        )
        .unwrap();
        assert!(!lines2.join("\n").contains("Qa441StepSecret0002"));
        let tag = format!("{SUPERVISOR_SESSION} follow-up-{id}");
        let text: String = admin
            .query_one(
                "select c.action ->> 'text' from spawn_commands c, jsonb_array_elements_text(c.action -> 'tags') as t \
                 where c.session_id = $1 and c.principal = 'spawn-dispatch' and t = $2 limit 1",
                &[&SUPERVISOR_SESSION, &tag],
            )
            .unwrap()
            .get(0);
        assert!(text.contains("step [redacted] rotate") && !text.contains("Qa441StepSecret0002"));
    }
}
