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
        // A lost lease, corrupt stored data, an unreachable connection or a
        // fence refusal (SQLSTATE SPF01: this term was superseded by a newer
        // leader's epoch) is not a verdict on the request file: the resident
        // request file is untouched and the successor term records it, so
        // keeping the file is the fail-safe choice.
        StoreError::Unreachable(_)
        | StoreError::Corrupt(_)
        | StoreError::LeaseLost { .. }
        | StoreError::Fenced(_) => true,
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
    //! Independent #419 acceptance suite (Final-Tester separation): every
    //! contract area of the resident `.spawn/follow-ups/` collector is
    //! exercised against an isolated SCRAM PG16 schema and temporary pane
    //! roots. These tests only append `cfg(test)` code; production logic is
    //! untouched.
    #![allow(
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        clippy::disallowed_methods
    )]

    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use postgres::{Client, NoTls};
    use serde_json::{Value, json};
    use spawn_core::command::{CommandAction, Outcome, Submission};
    use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, SessionSeq, Source};
    use spawn_core::follow_up::{MAX_DELAY_MS, MIN_DELAY_MS, Request, When};
    use spawn_core::id::{AgentId, CommandId, ExecutionId, IdempotencyKey, Principal, SessionId};
    use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
    use spawn_core::port::{CommandQueue, EventLog, StoreError};
    use spawn_core::time::Timestamp;
    use spawn_postgres::PostgresStore;
    use spawn_postgres::testing::{TestSchema, test_connect_options};

    use crate::deliver::{Mounts, Waits};
    use crate::dispatch::Facts;
    use crate::supervise::{Charter, SUPERVISOR_AGENT, SUPERVISOR_SESSION};

    use super::{
        FOLLOW_UPS, Ownership, collect, is_lead_window_22023, is_permanent_sql_verdict, log_safe,
        owning_session, retryable_store_error,
    };

    const STEP_KEY: &str = "qa441-step-sk-key";
    const STEP_SECRET: &str = "Qa441StepSecret0002";
    const STEP_RAW_NOTE: &str = "step deploy with sk-ant-api03-Qa441StepSecret0002 rotate";
    const STEP_REDACTED_NOTE: &str = "step deploy with [redacted] rotate";

    static QA_ORDINAL: AtomicU64 = AtomicU64::new(0);

    fn host_now_ms() -> i64 {
        spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
    }

    fn facts(agent: &str, session: &str, live: bool) -> Facts {
        serde_json::from_value::<Facts>(json!({
            "agent_id": agent,
            "session_id": session,
            "live": live,
        }))
        .expect("hand-built facts deserialize")
    }

    fn when_in(ms: i64) -> Value {
        json!({ "in": ms })
    }

    fn when_at(epoch_ms: i64) -> Value {
        json!({ "at": epoch_ms })
    }

    fn request_json(when: &Value, note: &str, key: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({ "when": when, "note": note, "key": key }))
            .expect("request JSON serializes")
    }

    fn line_named<'a>(lines: &'a [String], name: &str) -> &'a String {
        lines
            .iter()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("no log line names {name:?}; lines={lines:?}"))
    }

    /// A per-test temporary pane root, removed recursively on drop.
    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(case: &str) -> Self {
            static ORDINAL: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let tag = format!(
                "qa441-fu-{}-{nanos:x}-{}-{case}",
                std::process::id(),
                ORDINAL.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(tag);
            std::fs::create_dir_all(&path).expect("create temp root");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn pane(&self, agent: &str) -> PathBuf {
            self.path.join(agent).join(FOLLOW_UPS)
        }

        fn ensure_pane(&self, agent: &str) -> PathBuf {
            let pane = self.pane(agent);
            std::fs::create_dir_all(&pane).expect("create follow-ups pane");
            pane
        }

        fn write(&self, agent: &str, name: &str, bytes: &[u8]) -> PathBuf {
            let pane = self.ensure_pane(agent);
            let path = pane.join(name);
            std::fs::write(&path, bytes).expect("write request file");
            path
        }

        fn write_os(&self, agent: &str, name: &OsStr, bytes: &[u8]) -> PathBuf {
            let pane = self.ensure_pane(agent);
            let path = pane.join(name);
            std::fs::write(&path, bytes).expect("write os-named request file");
            path
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// One isolated `TestSchema` plus an owner store and a temp root for a
    /// collect-level contract test. Fields drop in declaration order, so the
    /// store connection closes before the schema guard drops the schema.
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
            let ordinal = QA_ORDINAL.fetch_add(1, Ordering::Relaxed);
            let session = format!("session_{case}_{ordinal}");
            SessionId::new(&session).expect("harness session label valid");
            Self {
                store,
                schema,
                root,
                session,
            }
        }

        fn session(&self) -> &str {
            &self.session
        }

        fn root(&self) -> &TempRoot {
            &self.root
        }

        fn admin(&self) -> Client {
            let mut client = Client::connect(self.schema.url(), NoTls).expect("qa441 admin client");
            client
                .batch_execute(&format!("set search_path to {}", self.schema.name()))
                .expect("pin qa441 schema");
            client
        }

        fn store2(&self) -> PostgresStore {
            PostgresStore::connect_in_schema_with_options(
                self.schema.url(),
                self.schema.name(),
                &test_connect_options(),
            )
            .expect("qa441 second store")
        }

        fn db_now_ms(&self) -> i64 {
            self.store.open_follow_ups().expect("read db clock").0.0
        }

        fn run_collect(&self, rows: &[Facts]) -> Vec<String> {
            let mounts = Mounts::of_host(self.root.path());
            collect(&self.store, rows, &mounts)
        }

        fn run_collect_on(&self, store: &PostgresStore, rows: &[Facts]) -> Vec<String> {
            let mounts = Mounts::of_host(self.root.path());
            collect(store, rows, &mounts)
        }

        fn fu_count_session(&self, session: &str) -> i64 {
            let mut admin = self.admin();
            admin
                .query_one(
                    "select count(*) from spawn_follow_ups where session_id = $1",
                    &[&session],
                )
                .expect("count follow-ups")
                .get(0)
        }

        fn fu_row(&self, session: &str, key: &str) -> Option<(i64, String, i64, String, String)> {
            let mut admin = self.admin();
            admin
                .query_opt(
                    "select id, session_id, due_ms, note, status from spawn_follow_ups \
                     where session_id = $1 and key = $2 order by id",
                    &[&session, &key],
                )
                .expect("query follow-up row")
                .map(|row| {
                    (
                        row.get::<_, i64>(0),
                        row.get::<_, String>(1),
                        row.get::<_, i64>(2),
                        row.get::<_, String>(3),
                        row.get::<_, String>(4),
                    )
                })
        }

        /// Kill this harness store's backend (its `application_name` is the
        /// unique schema name), simulating a transient ledger outage.
        fn kill_store_backend(&self) {
            let mut admin = self.admin();
            let pids: Vec<i32> = admin
                .query(
                    "select pid from pg_stat_activity \
                     where application_name = $1 and pid <> pg_backend_pid()",
                    &[&self.schema.name()],
                )
                .expect("find the harness store backend")
                .iter()
                .map(|row| row.get::<_, i32>(0))
                .collect();
            assert!(
                !pids.is_empty(),
                "expected the store backend tagged application_name={}",
                self.schema.name()
            );
            for pid in pids {
                admin
                    .execute("select pg_terminate_backend($1)", &[&pid])
                    .expect("terminate the store backend");
            }
        }

        /// Seed one validated ledger row through the real store API.
        fn set_validated(&self, key: &str, note: &str, when: When) -> i64 {
            let now = Timestamp(self.db_now_ms());
            let request = Request {
                when,
                note: note.to_owned(),
                key: key.to_owned(),
            }
            .validate(now, 0)
            .expect("fixture request valid");
            let session = SessionId::new(&self.session).expect("session label");
            self.store
                .follow_up_set(&session, &request)
                .expect("fixture follow-up set")
                .as_i64()
        }

        /// Insert an open row with an explicit id (cap fixtures) and resync
        /// the id sequence so store-assigned ids stay above the fixtures.
        fn seed_open_fu(&self, id: i64, key: &str, note: &str, due_offset_ms: i64) {
            let mut admin = self.admin();
            admin
                .execute(
                    "insert into spawn_follow_ups \
                        (id, session_id, key, due_ms, note, set_by, set_at_ms, status) \
                     values ($1, $2, $3, spawn_now_ms() + $4, $5, 'human', \
                             spawn_now_ms(), 'open')",
                    &[&id, &self.session.as_str(), &key, &due_offset_ms, &note],
                )
                .expect("seed open follow-up");
            admin
                .execute(
                    "select setval('spawn_follow_ups_id_seq', \
                                  (select max(id) from spawn_follow_ups))",
                    &[],
                )
                .expect("sync the follow-up id sequence");
        }
    }

    /// Full `dispatch::step` harness with the fixed supervisor seed (the same
    /// seed the #438 acceptance suite uses) plus a temp loop root for the
    /// #419 collector hook.
    struct StepH {
        store: Arc<PostgresStore>,
        schema: TestSchema,
        root: TempRoot,
        worker: String,
        exec_id: String,
    }

    impl StepH {
        fn new(case: &str) -> Self {
            let schema = TestSchema::new(case);
            let url = schema.url().to_string();
            let store = Arc::new(
                PostgresStore::connect_in_schema_with_options(
                    &url,
                    schema.name(),
                    &test_connect_options(),
                )
                .expect("qa441 step harness connect and migrate"),
            );
            let root = TempRoot::new(case);
            let worker = format!("qa441-{case}-worker");
            let exec_id = format!("exec_qa441_{case}");
            let h = Self {
                store,
                schema,
                root,
                worker,
                exec_id,
            };
            h.seed_supervisor();
            h
        }

        fn root(&self) -> &TempRoot {
            &self.root
        }

        fn admin(&self) -> Client {
            let mut client = Client::connect(self.schema.url(), NoTls).expect("qa441 step admin");
            client
                .batch_execute(&format!("set search_path to {}", self.schema.name()))
                .expect("pin the qa441 step schema");
            client
        }

        fn db_now_ms(&self) -> i64 {
            self.store
                .open_follow_ups()
                .expect("read the database clock")
                .0
                .0
        }

        /// Seed the supervisor exactly like the PG dispatch template: a
        /// succeeded Start carrying the deployed charter hash, the native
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
                        native_session_id: "native_sup_qa441".to_string(),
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

        /// Append a fresh idle (Waiting / TurnStoppedIdle) observation.
        fn idle_obs(&self, seq_id: &str) {
            let sup_session = SUPERVISOR_SESSION;
            let mut admin = self.admin();
            let latest_seq: i64 = admin
                .query_one(
                    "select coalesce(max(session_seq), 1) from spawn_events \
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

        /// Run one dispatcher step with the temp root as the loop root.
        fn pass(&self) -> (Vec<String>, Option<i64>) {
            crate::dispatch::step(
                &self.store,
                true,
                "spawn",
                Some(self.root.path()),
                &crate::disk::Monitor::new(None),
                &crate::dispatch::Bounds::default(),
                Waits::default(),
            )
            .expect("qa441 dispatch step")
        }

        fn fu_by_key(&self, key: &str) -> Option<(i64, i64, String, String)> {
            let mut admin = self.admin();
            admin
                .query_opt(
                    "select id, due_ms, note, status from spawn_follow_ups where key = $1",
                    &[&key],
                )
                .expect("query step follow-up")
                .map(|row| {
                    (
                        row.get::<_, i64>(0),
                        row.get::<_, i64>(1),
                        row.get::<_, String>(2),
                        row.get::<_, String>(3),
                    )
                })
        }

        /// Every `spawn-dispatch` digest command text carrying `tag`.
        fn digest_texts_for_tag(&self, tag: &str) -> Vec<String> {
            let sup_session = SUPERVISOR_SESSION;
            let mut admin = self.admin();
            admin
                .query(
                    "select c.action ->> 'text' as text from spawn_commands c, \
                     jsonb_array_elements_text(c.action -> 'tags') as tag \
                     where c.session_id = $1 and c.principal = 'spawn-dispatch' \
                       and jsonb_typeof(c.action -> 'tags') = 'array' and tag = $2",
                    &[&sup_session, &tag],
                )
                .expect("query digest command texts")
                .iter()
                .map(|row| row.get::<_, Option<String>>(0).unwrap_or_default())
                .collect()
        }
    }

    // ---- Area: store-error classification (keep vs settle) ----------------

    #[test]
    fn qa441_classifier_permanent_vs_retryable() {
        assert!(!retryable_store_error(&StoreError::Rejected(
            "verdict".to_owned()
        )));
        // A privilege rejection carrying the embedded SQLSTATE 42501 is a
        // role condition that may clear on a later owner pass: the file is
        // retained (issue #442 P2-6). Other Rejected verdicts stay permanent.
        assert!(retryable_store_error(&StoreError::Rejected(
            "permission denied for function spawn_follow_up_set (42501)".to_owned()
        )));
        assert!(!retryable_store_error(&StoreError::Rejected(
            "duplicate active execution (23P01)".to_owned()
        )));
        assert!(retryable_store_error(&StoreError::Unreachable(
            "down".to_owned()
        )));
        assert!(retryable_store_error(&StoreError::Corrupt(
            "bad row".to_owned()
        )));
        assert!(retryable_store_error(&StoreError::LeaseLost {
            command: CommandId(7),
            attempt: 1,
        }));
        for code in ["(22023)", "(23505)", "(23514)"] {
            let error = StoreError::Backend(format!("sql state {code} detail"));
            assert!(
                !retryable_store_error(&error),
                "{code} is a permanent verdict that settles the file"
            );
            assert!(is_permanent_sql_verdict(&format!("message {code}")));
        }
        // The lead-window 22023 with the exact window text is the
        // validation-to-commit stall case: retained for a fresh-clock retry
        // (issue #442 P2-3), while the predicate names only that message.
        let lead_stall = "follow-up due time must be within 55000..7776000000 ms \
                          ahead of the database clock (60 s minimum with a 5 s \
                          validation-to-commit grace) (22023)";
        assert!(is_lead_window_22023(lead_stall));
        assert!(retryable_store_error(&StoreError::Backend(
            lead_stall.to_owned()
        )));
        assert!(!is_lead_window_22023(
            "follow-up key must be 1..240 non-blank bytes without control \
             characters (22023)"
        ));
        assert!(!retryable_store_error(&StoreError::Backend(
            "follow-up key must be 1..240 non-blank bytes (22023)".to_owned()
        )));
        // A connection-state SQLSTATE embedded by the backend mapping is not
        // a verdict on the request: the file stays for the next pass.
        assert!(retryable_store_error(&StoreError::Backend(
            "server closed the connection (57P01)".to_owned()
        )));
        assert!(retryable_store_error(&StoreError::Backend(
            "unclassified backend failure".to_owned()
        )));
        // The code must be parenthesised as backend() embeds it; a bare code
        // in prose is not treated as a permanent verdict.
        assert!(!is_permanent_sql_verdict(
            "unique violation 23505 without parens"
        ));
    }

    // ---- Area: workspace-to-session ownership fail-closed matrix ----------

    #[test]
    fn qa441_owning_session_matrix() {
        // One row for the agent owns it even when not marked live (a
        // hand-built snapshot carries the resident's stable session).
        let single = vec![facts("agent_mx", "session_mx_single", false)];
        assert_eq!(
            owning_session("agent_mx", &single)
                .expect("single row owns")
                .as_str(),
            "session_mx_single"
        );

        // Several rows: the unique live one wins over dead history.
        let unique_live = vec![
            facts("agent_mx", "session_mx_old", false),
            facts("agent_mx", "session_mx_live", true),
        ];
        assert_eq!(
            owning_session("agent_mx", &unique_live)
                .expect("unique live owns")
                .as_str(),
            "session_mx_live"
        );

        // Zero rows name the agent.
        let other_agent = vec![facts("agent_other", "session_other", true)];
        assert_eq!(
            owning_session("agent_mx", &other_agent).unwrap_err(),
            Ownership::UnknownAgent
        );

        // Several rows, none live: fail closed.
        let all_dead = vec![
            facts("agent_mx", "session_mx_dead_1", false),
            facts("agent_mx", "session_mx_dead_2", false),
        ];
        assert_eq!(
            owning_session("agent_mx", &all_dead).unwrap_err(),
            Ownership::Inactive
        );

        // More than one live row claims the workspace: ambiguous.
        let multi_live = vec![
            facts("agent_mx", "session_mx_live_1", true),
            facts("agent_mx", "session_mx_dead", false),
            facts("agent_mx", "session_mx_live_2", true),
        ];
        assert_eq!(
            owning_session("agent_mx", &multi_live).unwrap_err(),
            Ownership::Ambiguous
        );

        // The chosen row's session id fails the session_* label contract.
        let invalid_session = vec![facts("agent_mx", "session with space", true)];
        assert_eq!(
            owning_session("agent_mx", &invalid_session).unwrap_err(),
            Ownership::InvalidSession
        );

        // Two agents' rows resolve to their own sessions (isolation).
        let both = vec![
            facts("agent_a", "session_iso_a", true),
            facts("agent_b", "session_iso_b", true),
        ];
        assert_eq!(
            owning_session("agent_a", &both).expect("agent a").as_str(),
            "session_iso_a"
        );
        assert_eq!(
            owning_session("agent_b", &both).expect("agent b").as_str(),
            "session_iso_b"
        );
    }

    // ---- Area (a): valid end-to-end with redaction in DB and logs ---------

    #[test]
    fn qa441_valid_in_request_redacts_sk_key_db_and_logs() {
        let q = Qa441::new("qa441_redact_sk");
        let agent = "agent_redact_sk";
        let raw_note = "deploy with sk-ant-api03-Qa441SecretToken0001 rotate now";
        let key = "qa441-redact-sk-key";
        let bytes = request_json(&when_in(120_000), raw_note, key);
        q.root().write(agent, "secret-sk.json", &bytes);

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);

        assert_eq!(lines.len(), 1, "one file -> one settlement line: {lines:?}");
        let line = lines.first().expect("the settlement line");
        assert!(line.contains("accepted as follow-up #"), "{line}");
        assert!(
            line.contains(&format!("for session {}", q.session())),
            "{line}"
        );
        assert!(line.contains(&format!("(key {key})")), "{line}");
        // The raw credential never reaches the log stream.
        assert!(!line.contains("Qa441SecretToken0001"));
        assert!(!line.contains("sk-ant-api03"));
        // The settled file is removed.
        assert!(!q.root().pane(agent).join("secret-sk.json").exists());

        // The ledger stores the redacted note, exactly the ADT's output.
        let (id, session, due, note, status) = q.fu_row(q.session(), key).expect("row recorded");
        assert_eq!(session, q.session());
        assert_eq!(status, "open");
        assert!(id > 0);
        let adt_note = Request {
            when: When::In(120_000),
            note: raw_note.to_owned(),
            key: key.to_owned(),
        }
        .validate(Timestamp(q.db_now_ms()), 0)
        .expect("fixture valid")
        .note()
        .as_str()
        .to_owned();
        assert_eq!(adt_note, "deploy with [redacted] rotate now");
        assert_eq!(note, adt_note);
        assert!(!note.contains("Qa441SecretToken0001"));
        assert!(
            due > q.db_now_ms() + 100_000,
            "the In(120000) due is ~2 min out"
        );
    }

    #[test]
    fn qa441_valid_at_request_redacts_password() {
        let q = Qa441::new("qa441_redact_pw");
        let agent = "agent_redact_pw";
        let raw_note = "run deploy --password=hunter2 then done";
        let key = "qa441-redact-pw-key";
        let at = q.db_now_ms() + 180_000;
        let bytes = request_json(&when_at(at), raw_note, key);
        q.root().write(agent, "secret-pw.json", &bytes);

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = lines.first().expect("the settlement line");
        assert!(line.contains("accepted as follow-up #"), "{line}");
        assert!(
            !line.contains("hunter2"),
            "raw password in log line: {line}"
        );
        assert!(!line.contains("--password=hunter2"));
        assert!(!q.root().pane(agent).join("secret-pw.json").exists());

        let (_, _, due, note, status) = q.fu_row(q.session(), key).expect("row recorded");
        assert_eq!(status, "open");
        assert_eq!(due, at, "an absolute At due is stored unchanged");
        assert_eq!(note, "run deploy --password=[redacted] then done");
        assert!(!note.contains("hunter2"));
        // Parity with the pure ADT redaction fixed point.
        let adt_note = Request {
            when: When::At(Timestamp(at)),
            note: raw_note.to_owned(),
            key: key.to_owned(),
        }
        .validate(Timestamp(q.db_now_ms()), 0)
        .expect("fixture valid")
        .note()
        .as_str()
        .to_owned();
        assert_eq!(adt_note, note);
    }

    // ---- Area (b): same-pass step visibility before read_plan wake -------

    #[test]
    fn qa441_step_collects_before_read_plan_and_digests_redacted_note() {
        let h = StepH::new("qa441_step_order");
        let agent = SUPERVISOR_AGENT;
        let at = h.db_now_ms() + 180_000;
        let bytes = request_json(&when_at(at), STEP_RAW_NOTE, STEP_KEY);
        h.root().write(agent, "step-fu.json", &bytes);

        let host_before = host_now_ms();
        let (lines1, due_ms) = h.pass();
        let host_after = host_now_ms();

        // The same pass's collector accepted the resident file under the
        // supervisor's own session and the line is log-safe.
        let accept = line_named(&lines1, "step-fu.json");
        assert!(accept.contains("accepted as follow-up #"), "{accept}");
        assert!(
            accept.contains(&format!("for session {SUPERVISOR_SESSION}")),
            "{accept}"
        );
        assert!(accept.contains(&format!("(key {STEP_KEY})")), "{accept}");
        let joined1 = lines1.join("\n");
        assert!(!joined1.contains(STEP_SECRET));
        assert!(!joined1.contains("sk-ant-api03"));
        assert!(!h.root().pane(agent).join("step-fu.json").exists());

        // The row is persisted redacted with the exact absolute due.
        let (id, due, note, status) = h.fu_by_key(STEP_KEY).expect("step follow-up row");
        assert_eq!(status, "open");
        assert_eq!(due, at);
        assert_eq!(note, STEP_REDACTED_NOTE);
        let supervisor_rows: i64 = h
            .admin()
            .query_one(
                "select count(*) from spawn_follow_ups where session_id = $1",
                &[&SUPERVISOR_SESSION],
            )
            .expect("count supervisor follow-ups")
            .get(0);
        assert_eq!(supervisor_rows, 1);

        // Ordering proof: read_plan's wake maps the row the collector
        // inserted earlier in THIS pass onto the host clock ~180 s out. If
        // collect ran after read_plan, no such wake would exist.
        let due = due_ms.expect("the future resident FU schedules the loop wake");
        let lower = host_before + 180_000 - 20_000;
        let upper = host_after + 180_000 + 20_000;
        assert!(
            due >= lower && due <= upper,
            "mapped wake {due} outside [{lower}, {upper}]"
        );

        // Move the fixture to due (test-only ledger manipulation): the next
        // step digests the redacted note into a spawn-dispatch command, so
        // the credential is proven absent from the digest/log surface too.
        h.admin()
            .execute(
                "update spawn_follow_ups set due_ms = spawn_now_ms() - 5000 where id = $1",
                &[&id],
            )
            .expect("flip the resident FU to due");
        let (lines2, _due2) = h.pass();
        let mut all_lines = lines1;
        all_lines.extend(lines2);
        let joined = all_lines.join("\n");
        assert!(
            !joined.contains(STEP_SECRET),
            "raw step token in step logs: {joined}"
        );
        assert!(!joined.contains("sk-ant-api03"));

        let tag = format!("{SUPERVISOR_SESSION} follow-up-{id}");
        let texts = h.digest_texts_for_tag(&tag);
        assert!(
            !texts.is_empty(),
            "the due resident FU is digested under {tag}"
        );
        for text in &texts {
            assert!(
                text.contains(STEP_REDACTED_NOTE),
                "digest carries the redacted note: {text}"
            );
            assert!(
                !text.contains(STEP_SECRET),
                "raw token in digest command: {text}"
            );
            assert!(
                !text.contains("sk-ant-api03"),
                "raw key prefix in digest: {text}"
            );
        }
    }

    // ---- Area (c): ownership fail-closed at collect level -----------------

    #[test]
    fn qa441_ownership_fail_closed_keeps_files() {
        let q = Qa441::new("qa441_hold");
        let agent = "agent_hold";
        q.root().write(
            agent,
            "hold-me.json",
            &request_json(
                &when_in(120_000),
                "must stay for a later pass",
                "qa441-hold-key",
            ),
        );
        // Two facts rows for the agent, neither live -> Inactive.
        let rows = vec![
            facts(agent, "session_qa441_hold_dead_1", false),
            facts(agent, "session_qa441_hold_dead_2", false),
        ];
        let lines = q.run_collect(&rows);
        assert_eq!(lines.len(), 1, "one ownership line: {lines:?}");
        let line = lines.first().expect("ownership line");
        assert!(line.contains(agent), "{line}");
        assert!(
            line.contains("no live session owns this workspace right now"),
            "{line}"
        );
        assert!(
            line.contains("1 request file(s) kept for a later pass"),
            "{line}"
        );
        assert!(!line.contains("accepted as follow-up"));
        // The file is left exactly where it was.
        assert!(q.root().pane(agent).join("hold-me.json").exists());
        assert_eq!(q.fu_count_session("session_qa441_hold_dead_1"), 0);
        assert_eq!(q.fu_count_session("session_qa441_hold_dead_2"), 0);
    }

    #[test]
    fn qa441_unique_live_row_owns_workspace() {
        let q = Qa441::new("qa441_unique_live");
        let agent = "agent_unique";
        q.root().write(
            agent,
            "unique.json",
            &request_json(
                &when_in(120_000),
                "unique live owner note",
                "qa441-unique-key",
            ),
        );
        let rows = vec![
            facts(agent, "session_qa441_unique_old", false),
            facts(agent, "session_qa441_unique_live", true),
        ];
        let lines = q.run_collect(&rows);
        let line = line_named(&lines, "unique.json");
        assert!(line.contains("accepted as follow-up #"), "{line}");
        assert!(
            line.contains("for session session_qa441_unique_live"),
            "{line}"
        );
        assert!(!line.contains("session_qa441_unique_old"));
        assert!(!q.root().pane(agent).join("unique.json").exists());
        assert_eq!(q.fu_count_session("session_qa441_unique_live"), 1);
        assert_eq!(q.fu_count_session("session_qa441_unique_old"), 0);
        assert!(
            q.fu_row("session_qa441_unique_live", "qa441-unique-key")
                .is_some()
        );
    }

    #[test]
    fn qa441_unlisted_agent_workspace_untouched() {
        let q = Qa441::new("qa441_unlisted");
        // A workspace with a waiting request exists on disk but no facts row
        // names that agent: the collector only walks agents named by rows.
        q.root().write(
            "agent_present",
            "present.json",
            &request_json(&when_in(120_000), "never scanned", "qa441-present-key"),
        );
        let rows = vec![facts("agent_other", q.session(), true)];
        let lines = q.run_collect(&rows);
        assert!(
            lines.is_empty(),
            "an unlisted agent is never walked: {lines:?}"
        );
        assert!(q.root().pane("agent_present").join("present.json").exists());
        assert_eq!(q.fu_count_session(q.session()), 0);
        assert!(q.fu_row(q.session(), "qa441-present-key").is_none());
    }

    #[test]
    fn qa441_two_agents_isolated_sessions() {
        let q = Qa441::new("qa441_two_agents");
        let agent_a = "agent_iso_a";
        let agent_b = "agent_iso_b";
        let session_a = "session_qa441_iso_a";
        let session_b = "session_qa441_iso_b";
        q.root().write(
            agent_a,
            "a-request.json",
            &request_json(&when_in(120_000), "note for agent a", "qa441-iso-key-a"),
        );
        q.root().write(
            agent_b,
            "b-request.json",
            &request_json(&when_in(120_000), "note for agent b", "qa441-iso-key-b"),
        );
        // Rows deliberately ordered b-first; agent sorting must not mix them.
        let rows = vec![
            facts(agent_b, session_b, true),
            facts(agent_a, session_a, true),
        ];
        let lines = q.run_collect(&rows);
        assert_eq!(lines.len(), 2, "{lines:?}");
        let line_a = line_named(&lines, "a-request.json");
        let line_b = line_named(&lines, "b-request.json");
        assert!(
            line_a.contains(&format!("for session {session_a}")),
            "{line_a}"
        );
        assert!(line_a.contains("qa441-iso-key-a"));
        assert!(!line_a.contains(session_b));
        assert!(
            line_b.contains(&format!("for session {session_b}")),
            "{line_b}"
        );
        assert!(line_b.contains("qa441-iso-key-b"));
        assert!(!line_b.contains(session_a));
        assert!(!q.root().pane(agent_a).join("a-request.json").exists());
        assert!(!q.root().pane(agent_b).join("b-request.json").exists());
        assert_eq!(q.fu_count_session(session_a), 1);
        assert_eq!(q.fu_count_session(session_b), 1);
        assert!(q.fu_row(session_a, "qa441-iso-key-a").is_some());
        assert!(q.fu_row(session_b, "qa441-iso-key-b").is_some());
        assert!(q.fu_row(session_a, "qa441-iso-key-b").is_none());
        assert!(q.fu_row(session_b, "qa441-iso-key-a").is_none());
    }

    // ---- Area (d): security / safe-file matrix ---------------------------

    #[test]
    fn qa441_symlink_file_outside_refused_link_removed_target_untouched() {
        let q = Qa441::new("qa441_symfile");
        let agent = "agent_symfile";
        let pane = q.root().ensure_pane(agent);
        let outside = q.root().path().join("outside-target.json");
        let target_bytes = request_json(
            &when_in(120_000),
            "the outside target must never be read or changed",
            "qa441-outside-target-key",
        );
        std::fs::write(&outside, &target_bytes).expect("write outside target");
        let link_path = pane.join("link.json");
        std::os::unix::fs::symlink(&outside, &link_path).expect("create symlink to outside file");

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        let line = line_named(&lines, "link.json");
        assert!(line.contains("is a symlink"), "{line}");
        assert!(line.contains("refused and removed"), "{line}");
        // The link itself is unlinked; its target survives byte-for-byte.
        assert!(
            link_path.symlink_metadata().is_err(),
            "the symlink entry was removed"
        );
        assert!(outside.exists(), "the outside target survives");
        assert_eq!(std::fs::read(&outside).expect("read target"), target_bytes);
        assert_eq!(q.fu_count_session(q.session()), 0);
    }

    #[test]
    fn qa441_symlinked_followups_dir_not_crossed() {
        let q = Qa441::new("qa441_symdir");
        let agent = "agent_symdir";
        let workspace = q.root().path().join(agent);
        let spawn_dir = workspace.join(".spawn");
        std::fs::create_dir_all(&spawn_dir).expect("create .spawn");
        let outside_real = q.root().path().join("outside-follow-ups-real");
        std::fs::create_dir_all(&outside_real).expect("create outside pane");
        let target_file = outside_real.join("evil.json");
        let target_bytes = request_json(
            &when_in(120_000),
            "outside pane payload",
            "qa441-outside-dir-key",
        );
        std::fs::write(&target_file, &target_bytes).expect("write outside request");
        // The pane component itself (`.spawn/follow-ups`) is a symlink to a
        // directory outside the workspace.
        let followups_link = spawn_dir.join("follow-ups");
        std::os::unix::fs::symlink(&outside_real, &followups_link)
            .expect("symlink the follow-ups directory outward");

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        let joined = lines.join("\n");
        assert!(
            joined.contains("not a directory of the workspace"),
            "symlinked pane dir is refused at list level: {lines:?}"
        );
        assert!(
            joined.contains("symlink or a file is in the way"),
            "{joined}"
        );
        // The symlinked directory was never crossed: the outside file is
        // untouched and no row was recorded.
        assert!(target_file.exists());
        assert_eq!(
            std::fs::read(&target_file).expect("outside bytes"),
            target_bytes
        );
        assert_eq!(q.fu_count_session(q.session()), 0);
        // The directory symlink itself is not a per-file settlement and
        // remains in place.
        assert!(
            followups_link
                .symlink_metadata()
                .expect("link lstat")
                .file_type()
                .is_symlink(),
            "the directory symlink survives (list-level error)"
        );
    }

    #[test]
    fn qa441_symlinked_spawn_dir_not_crossed() {
        let q = Qa441::new("qa441_symspawn");
        let agent = "agent_symspawn";
        let workspace = q.root().path().join(agent);
        std::fs::create_dir_all(&workspace).expect("create agent workspace");
        let outside_spawn = q.root().path().join("outside-spawn-real");
        let outside_followups = outside_spawn.join("follow-ups");
        std::fs::create_dir_all(&outside_followups).expect("create outside .spawn tree");
        let target_file = outside_followups.join("evil.json");
        let target_bytes = request_json(
            &when_in(120_000),
            "outside .spawn payload",
            "qa441-outside-spawn-key",
        );
        std::fs::write(&target_file, &target_bytes).expect("write outside request");
        let spawn_link = workspace.join(".spawn");
        std::os::unix::fs::symlink(&outside_spawn, &spawn_link).expect("symlink .spawn outward");

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        let joined = lines.join("\n");
        assert!(
            joined.contains("not a directory of the workspace"),
            "symlinked .spawn is refused while walking parents: {lines:?}"
        );
        assert!(
            joined.contains("symlink or a file is in the way"),
            "{joined}"
        );
        assert!(target_file.exists());
        assert_eq!(
            std::fs::read(&target_file).expect("outside bytes"),
            target_bytes
        );
        assert_eq!(q.fu_count_session(q.session()), 0);
        assert!(
            spawn_link
                .symlink_metadata()
                .expect("link lstat")
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn qa441_oversized_file_refused_unparsed_removed() {
        let q = Qa441::new("qa441_oversize");
        let agent = "agent_oversize";
        // 64 KiB + 1: the bounded read reports `more` and the bytes are never
        // parsed as JSON.
        let big = vec![b'x'; 65 * 1024];
        q.root().write(agent, "huge.json", &big);

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        let line = line_named(&lines, "huge.json");
        assert!(line.contains("larger than 65536 bytes"), "{line}");
        assert!(line.contains("refused and removed"), "{line}");
        assert!(!q.root().pane(agent).join("huge.json").exists());
        assert_eq!(q.fu_count_session(q.session()), 0);
    }

    #[test]
    fn qa441_directory_named_json_no_panic_and_survives() {
        let q = Qa441::new("qa441_dirjson");
        let agent = "agent_dirjson";
        let dir_path = q.root().pane(agent).join("dir.json");
        std::fs::create_dir_all(&dir_path).expect("create a directory named dir.json");

        let rows = vec![facts(agent, q.session(), true)];
        // Must return normally (no panic) with a refusal line that reports
        // the failed removal honestly instead of claiming it was removed
        // (issue #442 P2-1).
        let lines = q.run_collect(&rows);
        let line = line_named(&lines, "dir.json");
        assert!(line.contains("is not a regular file"), "{line}");
        assert!(
            line.contains("could not be removed"),
            "the EISDIR removal failure is reported: {line}"
        );
        assert!(line.contains("Is a directory"), "{line}");
        assert!(
            !line.contains("refused and removed"),
            "a failed unlink must not log the success clause: {line}"
        );
        assert_eq!(q.fu_count_session(q.session()), 0);
        // unlinkat on a directory fails EISDIR; the collector never
        // recursively deletes, so the directory survives for manual cleanup.
        assert!(
            dir_path.is_dir(),
            "the directory entry survives the failed removal"
        );
    }

    #[test]
    fn qa441_invalid_utf8_name_skipped_sibling_processed() {
        let q = Qa441::new("qa441_badutf8");
        let agent = "agent_badutf8";
        let bad_name = OsStr::from_bytes(b"bad-\xff-name.json");
        q.root().write_os(
            agent,
            bad_name,
            b"{\"when\":{\"in\":120000},\"note\":\"x\",\"key\":\"bad-utf8-name-key\"}",
        );
        q.root().write(
            agent,
            "good.json",
            &request_json(&when_in(120_000), "good sibling note", "qa441-utf8-good"),
        );

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        assert_eq!(lines.len(), 1, "only the UTF-8 sibling settles: {lines:?}");
        let line = lines.first().expect("good line");
        assert!(line.contains("good.json"), "{line}");
        assert!(line.contains("accepted as follow-up #"), "{line}");
        // The non-UTF-8 named entry is skipped silently and left in place.
        assert!(q.root().pane(agent).join(bad_name).exists());
        assert!(!q.root().pane(agent).join("good.json").exists());
        assert_eq!(q.fu_count_session(q.session()), 1);
        assert!(q.fu_row(q.session(), "qa441-utf8-good").is_some());
    }

    #[test]
    fn qa441_malformed_json_and_unknown_session_field_denied_removed() {
        let q = Qa441::new("qa441_badjson");
        let agent = "agent_badjson";
        q.root().write(agent, "bad-json.json", b"{this is not json");
        let unknown_field = serde_json::to_vec(&json!({
            "when": { "in": 120_000 },
            "note": "a request that names a session",
            "key": "qa441-unknown-field",
            "session_id": "session_evil",
        }))
        .expect("serialize unknown-field request");
        q.root().write(agent, "unknown-field.json", &unknown_field);

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        assert_eq!(lines.len(), 2, "{lines:?}");
        let bad = line_named(&lines, "bad-json.json");
        assert!(bad.contains("is not a follow-up request"), "{bad}");
        // P2-5: the raw serde text is replaced by category + location.
        assert!(bad.contains("JSON syntax error at line 1 column"), "{bad}");
        assert!(!bad.contains("expected value"), "{bad}");
        assert!(bad.contains("refused and removed"), "{bad}");
        let unknown = line_named(&lines, "unknown-field.json");
        assert!(unknown.contains("is not a follow-up request"), "{unknown}");
        assert!(
            unknown.contains("JSON data error at line 1 column"),
            "unknown-field denial logs classify+location: {unknown}"
        );
        // The raw serde message (which names the rejected field) and the
        // planted session value never reach the log.
        assert!(!unknown.contains("unknown field"), "{unknown}");
        assert!(!unknown.contains("session_evil"), "{unknown}");
        assert!(unknown.contains("refused and removed"), "{unknown}");
        assert!(!q.root().pane(agent).join("bad-json.json").exists());
        assert!(!q.root().pane(agent).join("unknown-field.json").exists());
        assert_eq!(q.fu_count_session(q.session()), 0);
    }

    #[test]
    fn qa441_oob_payloads_refused_removed_no_rows() {
        let q = Qa441::new("qa441_oob");
        let agent = "agent_oob";
        // (file, when, note, key, expected refusal substring)
        let cases: Vec<(String, Value, String, String, &'static str)> = vec![
            (
                "oob-soon.json".to_owned(),
                when_in(59_999),
                "oob soon note".to_owned(),
                "oob-key-soon".to_owned(),
                "too soon",
            ),
            (
                "oob-far.json".to_owned(),
                when_in(MAX_DELAY_MS + 1),
                "oob far note".to_owned(),
                "oob-key-far".to_owned(),
                "too far",
            ),
            (
                "oob-blank-key.json".to_owned(),
                when_in(120_000),
                "oob blank key note".to_owned(),
                "   ".to_owned(),
                "key must not be empty",
            ),
            (
                "oob-ctrl-key.json".to_owned(),
                when_in(120_000),
                "oob ctrl key note".to_owned(),
                "bad\u{0000}key".to_owned(),
                "control characters",
            ),
            (
                "oob-blank-note.json".to_owned(),
                when_in(120_000),
                "   ".to_owned(),
                "oob-blank-note-key".to_owned(),
                "note must not be empty",
            ),
            (
                "oob-ctrl-note.json".to_owned(),
                when_in(120_000),
                "bad\u{0001}note".to_owned(),
                "oob-ctrl-note-key".to_owned(),
                "note must not contain control",
            ),
            (
                "oob-multiline-note.json".to_owned(),
                when_in(120_000),
                "line one\nline two".to_owned(),
                "oob-multiline-key".to_owned(),
                "single line",
            ),
            (
                "oob-long-note.json".to_owned(),
                when_in(120_000),
                "a".repeat(1100),
                "oob-long-note-key".to_owned(),
                "1024-byte limit",
            ),
            (
                "oob-long-key.json".to_owned(),
                when_in(120_000),
                "oob long key note".to_owned(),
                "k".repeat(241),
                "240-byte limit",
            ),
        ];
        let mut expected: Vec<(String, &'static str)> = Vec::new();
        for (file, when, note, key, needle) in cases {
            let bytes = request_json(&when, &note, &key);
            q.root().write(agent, &file, &bytes);
            expected.push((file, needle));
        }

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        for (file, needle) in &expected {
            let line = line_named(&lines, file.as_str());
            assert!(
                line.contains(*needle),
                "line for {file} missing {needle:?}: {line}"
            );
            assert!(line.contains("refused and removed"), "{line}");
            assert!(
                !q.root().pane(agent).join(file).exists(),
                "refused payload file removed: {file}"
            );
        }
        assert_eq!(q.fu_count_session(q.session()), 0);
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("accepted as follow-up")),
            "no OOB payload is accepted: {lines:?}"
        );
    }

    #[test]
    fn qa441_real_window_boundaries_and_eight_day_control_accept() {
        // The shipped merged ADT (#428/#432) window is 60 s ..= 90 days
        // (7_776_000_000 ms); the QA brief's "7d" wording does not match the
        // merged contract, so the 8-day lead below is a faithfulness control
        // that must be ACCEPTED. The SQL lower grace is 55 s.
        let q = Qa441::new("qa441_boundaries");
        let agent = "agent_boundaries";
        let setup_now = q.db_now_ms();
        let at_max = setup_now + MAX_DELAY_MS;

        let refused: &[(&str, Value, &str, &str, &str)] = &[
            (
                "b-soon.json",
                when_in(MIN_DELAY_MS - 1),
                "boundary soon",
                "qa441-b-soon",
                "too soon",
            ),
            (
                "b-far.json",
                when_in(MAX_DELAY_MS + 1),
                "boundary far",
                "qa441-b-far",
                "too far",
            ),
        ];
        for (file, when, note, key, _needle) in refused {
            q.root().write(agent, file, &request_json(when, note, key));
        }
        let accepted: &[(&str, Value, &str, &str)] = &[
            (
                "b-min.json",
                when_in(MIN_DELAY_MS),
                "boundary min",
                "qa441-b-min",
            ),
            (
                "b-max-at.json",
                when_at(at_max),
                "boundary max absolute",
                "qa441-b-max",
            ),
            (
                "b-eight-day.json",
                when_in(691_200_000),
                "eight day control",
                "qa441-b-8d",
            ),
        ];
        for (file, when, note, key) in accepted {
            q.root().write(agent, file, &request_json(when, note, key));
        }

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);

        for (file, _when, _note, _key, needle) in refused {
            let line = line_named(&lines, file);
            assert!(line.contains(*needle), "{file}: {line}");
            assert!(line.contains("refused and removed"), "{line}");
            assert!(!q.root().pane(agent).join(file).exists());
        }
        for (file, _when, _note, key) in accepted {
            let line = line_named(&lines, file);
            assert!(line.contains("accepted as follow-up #"), "{file}: {line}");
            assert!(!q.root().pane(agent).join(file).exists());
            assert!(
                q.fu_row(q.session(), key).is_some(),
                "accepted boundary row: {key}"
            );
        }
        assert_eq!(q.fu_count_session(q.session()), 3);

        // Exact boundary instants.
        let (_, _, due_min, _, _) = q.fu_row(q.session(), "qa441-b-min").expect("min row");
        assert!(
            due_min >= setup_now + MIN_DELAY_MS - 5_000
                && due_min <= setup_now + MIN_DELAY_MS + 15_000,
            "min lead due {due_min} near setup+60000"
        );
        let (_, _, due_max, _, _) = q.fu_row(q.session(), "qa441-b-max").expect("max row");
        assert_eq!(
            due_max, at_max,
            "the exact 90-day At instant is stored unchanged"
        );
        let (_, _, due_8d, _, _) = q.fu_row(q.session(), "qa441-b-8d").expect("8d row");
        assert!(
            due_8d >= setup_now + 691_200_000 - 15_000,
            "the 8-day control lead is accepted: due {due_8d}"
        );
    }

    // ---- Area (e): ordering, dotfiles, cap, conflicts, idempotency ------

    #[test]
    fn qa441_multi_file_sorted_order_dotfile_and_ext_decoy() {
        let q = Qa441::new("qa441_order");
        let agent = "agent_order";
        q.root().write(
            agent,
            "a-first.json",
            &request_json(&when_in(120_000), "first", "qa441-order-a"),
        );
        q.root().write(
            agent,
            "m-middle.json",
            &request_json(&when_in(120_000), "middle", "qa441-order-m"),
        );
        q.root().write(
            agent,
            "z-last.json",
            &request_json(&when_in(120_000), "last", "qa441-order-z"),
        );
        q.root().write(
            agent,
            ".tmp.json",
            &request_json(&when_in(120_000), "dotfile", "qa441-order-dot"),
        );
        q.root()
            .write(agent, "notes.txt", b"plain notes, never a request");
        q.root().write(agent, "ignore.log", b"log decoy");

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        let accepted = lines
            .iter()
            .filter(|line| line.contains("accepted as follow-up #"))
            .count();
        assert_eq!(
            accepted, 3,
            "only the three .json requests settle: {lines:?}"
        );
        let position = |name: &str| {
            lines
                .iter()
                .position(|line| line.contains(name))
                .unwrap_or_else(|| panic!("missing line for {name}: {lines:?}"))
        };
        assert!(position("a-first.json") < position("m-middle.json"));
        assert!(position("m-middle.json") < position("z-last.json"));
        // Dotfiles and non-JSON extensions are ignored and untouched.
        assert!(q.root().pane(agent).join(".tmp.json").exists());
        assert!(q.root().pane(agent).join("notes.txt").exists());
        assert!(q.root().pane(agent).join("ignore.log").exists());
        assert!(q.fu_row(q.session(), "qa441-order-dot").is_none());
        assert_eq!(q.fu_count_session(q.session()), 3);
    }

    #[test]
    fn qa441_burst_33_files_sql_cap_excess_removed() {
        let q = Qa441::new("qa441_burst");
        let agent = "agent_burst";
        for i in 0..33u32 {
            let name = format!("burst-{i:02}.json");
            let bytes = request_json(
                &when_in(120_000),
                &format!("burst note {i}"),
                &format!("qa441-burst-key-{i:02}"),
            );
            q.root().write(agent, &name, &bytes);
        }

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        let accepted = lines
            .iter()
            .filter(|line| line.contains("accepted as follow-up #"))
            .count();
        assert_eq!(accepted, 32, "the SQL cap admits exactly 32: {lines:?}");
        let excess = line_named(&lines, "burst-32.json");
        assert!(
            excess.contains("(23514)"),
            "cap violation is a permanent 23514: {excess}"
        );
        assert!(excess.contains("refused and removed"), "{excess}");
        // Every file is settled (32 recorded, 1 cap refusal) and removed.
        let remaining = std::fs::read_dir(q.root().pane(agent))
            .expect("pane dir")
            .count();
        assert_eq!(remaining, 0, "all 33 files are removed after the pass");
        assert_eq!(q.fu_count_session(q.session()), 32);
    }

    #[test]
    fn qa441_prefilled_32_snapshot_cap_refuses_new_file() {
        let q = Qa441::new("qa441_prefill");
        let agent = "agent_prefill";
        for i in 0..32i64 {
            q.seed_open_fu(
                970_001 + i,
                &format!("qa441-prefill-{i}"),
                &format!("prefill note {i}"),
                120_000 + i,
            );
        }
        q.root().write(
            agent,
            "new-file.json",
            &request_json(
                &when_in(120_000),
                "the 33rd open request",
                "qa441-prefill-new",
            ),
        );

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        let line = line_named(&lines, "new-file.json");
        assert!(
            line.contains("maximum of 32 open follow-ups"),
            "the Rust snapshot cap refuses before the store: {line}"
        );
        assert!(line.contains("refused and removed"), "{line}");
        assert!(!q.root().pane(agent).join("new-file.json").exists());
        assert_eq!(q.fu_count_session(q.session()), 32);
        assert!(q.fu_row(q.session(), "qa441-prefill-new").is_none());
    }

    #[test]
    fn qa441_duplicate_key_conflicting_fields_23505_removed_original_kept() {
        let q = Qa441::new("qa441_conflict");
        let agent = "agent_conflict";
        let setup_now = q.db_now_ms();
        let original_due = setup_now + 120_000;
        let original_id = q.set_validated(
            "qa441-conflict-key",
            "original conflict note",
            When::At(Timestamp(original_due)),
        );
        q.root().write(
            agent,
            "conflict.json",
            &request_json(
                &when_in(180_000),
                "conflicting replacement note",
                "qa441-conflict-key",
            ),
        );

        let rows = vec![facts(agent, q.session(), true)];
        let lines = q.run_collect(&rows);
        let line = line_named(&lines, "conflict.json");
        assert!(line.contains("store refused"), "{line}");
        assert!(
            line.contains("(23505)"),
            "field clash is a permanent 23505: {line}"
        );
        assert!(line.contains("refused and removed"), "{line}");
        assert!(!q.root().pane(agent).join("conflict.json").exists());

        // The original row is untouched; the conflicting file is gone.
        let row = q
            .fu_row(q.session(), "qa441-conflict-key")
            .expect("original row survives");
        assert_eq!(row.0, original_id);
        assert_eq!(row.2, original_due);
        assert_eq!(row.3, "original conflict note");
        assert_eq!(row.4, "open");
        assert_eq!(q.fu_count_session(q.session()), 1);
    }

    #[test]
    fn qa441_identical_key_due_idempotent_repeat_same_id() {
        let q = Qa441::new("qa441_idem");
        let agent = "agent_idem";
        let at = q.db_now_ms() + 300_000;
        let bytes = request_json(&when_at(at), "idempotent repeat note", "qa441-idem-key");
        q.root().write(agent, "repeat-1.json", &bytes);

        let rows = vec![facts(agent, q.session(), true)];
        let lines1 = q.run_collect(&rows);
        let first = line_named(&lines1, "repeat-1.json");
        assert!(first.contains("accepted as follow-up #"), "{first}");
        let (id1, _, due1, note1, status1) =
            q.fu_row(q.session(), "qa441-idem-key").expect("row 1");
        assert_eq!(status1, "open");
        assert_eq!(due1, at);
        assert_eq!(note1, "idempotent repeat note");
        assert!(!q.root().pane(agent).join("repeat-1.json").exists());

        // Byte-identical request under a new file name in a second pass:
        // the SQL idempotency arm returns the same id and the repeat file is
        // settled/removed.
        q.root().write(agent, "repeat-2.json", &bytes);
        let lines2 = q.run_collect(&rows);
        let second = line_named(&lines2, "repeat-2.json");
        assert!(
            second.contains(&format!("accepted as follow-up #{id1}")),
            "the repeat matches the existing id {id1}: {second}"
        );
        assert!(!q.root().pane(agent).join("repeat-2.json").exists());
        let row = q
            .fu_row(q.session(), "qa441-idem-key")
            .expect("still one row");
        assert_eq!(row.0, id1, "no duplicate row");
        assert_eq!(q.fu_count_session(q.session()), 1);
    }

    #[test]
    fn qa441_transient_ledger_failure_keeps_files_then_recovery() {
        let q = Qa441::new("qa441_transient");
        let agent = "agent_transient";
        let rows = vec![facts(agent, q.session(), true)];
        q.root().write(
            agent,
            "keep-1.json",
            &request_json(&when_in(120_000), "transient note one", "qa441-transient-1"),
        );
        q.root().write(
            agent,
            "keep-2.json",
            &request_json(&when_in(120_000), "transient note two", "qa441-transient-2"),
        );

        // Kill only this harness store's backend: the pass's ledger snapshot
        // read fails and the collector must keep every file for next time.
        q.kill_store_backend();
        let lines1 = q.run_collect(&rows);
        assert_eq!(
            lines1.len(),
            1,
            "ledger failure yields one keep-line: {lines1:?}"
        );
        assert!(
            lines1
                .first()
                .expect("keep line")
                .contains("ledger read failed"),
            "{lines1:?}"
        );
        assert!(
            lines1
                .first()
                .expect("keep line")
                .contains("request files kept for the next pass"),
            "{lines1:?}"
        );
        assert!(q.root().pane(agent).join("keep-1.json").exists());
        assert!(q.root().pane(agent).join("keep-2.json").exists());
        assert_eq!(q.fu_count_session(q.session()), 0);

        // A fresh store connection (process restart simulation) recovers:
        // both files are recorded and removed in the next pass.
        let store2 = q.store2();
        let lines2 = q.run_collect_on(&store2, &rows);
        let accepted = lines2
            .iter()
            .filter(|line| line.contains("accepted as follow-up #"))
            .count();
        assert_eq!(
            accepted, 2,
            "recovery pass records both kept files: {lines2:?}"
        );
        assert!(!q.root().pane(agent).join("keep-1.json").exists());
        assert!(!q.root().pane(agent).join("keep-2.json").exists());
        assert_eq!(q.fu_count_session(q.session()), 2);
    }

    #[test]
    fn log_safe_redacts_glued_secrets_to_fixed_point_and_escapes_controls() {
        // R3/R4 P1-1b: the log renderer must scrub credential prefixes glued
        // after `_`/`-` via the R4 module-local separator scan (the shared
        // redactor stays at origin/main semantics), the fixed-point stages
        // must converge, and control chars are escape-rendered.
        let glued = "req_ghp_0123456789abcdefABCDEF0123.json";
        let safe = log_safe(glued);
        assert!(safe.contains("[redacted]"), "{safe}");
        assert!(!safe.contains("0123456789abcdefABCDEF0123"), "{safe}");
        assert_eq!(safe, "req_[redacted].json");

        let escaped = log_safe("evil\nfollow-up: forged-line");
        assert!(
            !escaped.contains('\n'),
            "raw newline must be escaped: {escaped:?}"
        );
        assert!(
            escaped.contains("evil\\nfollow-up: forged-line"),
            "newline must render as the literal escape sequence: {escaped:?}"
        );
        // The sanitized (already single-line, redacted) fragment is stable.
        assert_eq!(log_safe(&safe), safe);
    }

    #[test]
    fn r4_global_redact_keeps_shared_data_path_boundary_semantics() {
        // R4 (Codex CR R3): the glued-separator boundary hardening lives
        // ONLY in `log_safe`'s module-local scanner. `crates/spawn-core/
        // src/redact.rs` is restored to exact origin/main content, so the
        // shared `redact` output remains the data-path contract used by
        // stored-note decoding and `Request::replay_match`.
        let redact = spawn_core::redact::redact;

        // Codex R3 P1: the structured header scanner owns this line and
        // redacts the VALUE while keeping the full header name, including
        // the `-token` suffix that the R3 global boundary change used to
        // swallow (which left `opaquevalue` for the later header pass).
        assert_eq!(
            redact("X-sk-service-account-token: opaquevalue"),
            "X-sk-service-account-token: [redacted]"
        );

        // Codex R3 P2: an ordinary resident filename with `sk-` glued after
        // a dash is not a credential to the shared redactor; replay keys and
        // stored names must survive byte-for-byte (a rewritten name could
        // collide with an existing open row and surface SQL 23505).
        assert_eq!(
            redact("model-sk-learn-feature-import.json"),
            "model-sk-learn-feature-import.json"
        );

        // The mandated prose/lookalike negatives stay intact through the
        // FULL shared pipeline (every scanner, not just the prefix scan).
        for negative in [
            "risk-assessment-very-long",
            "task-follow-up-hardening-435",
            "foo-sk-learn",
            "foo-sk-learn...done",
            "XAKIAIOSFODNN7EXAMPLE",
            "AKIAIOSFODNN7EXAMPLE1",
            "pip install sk-learn",
            "non-bearer token here",
            "no-cookie: session=abc",
        ] {
            assert_eq!(
                redact(negative),
                negative,
                "negative must survive: {negative}"
            );
        }
    }

    #[test]
    fn r4_log_safe_local_glue_scan_covers_mandated_shapes_and_is_idempotent() {
        // R4 Stage 2/3 contract for the log renderer: after the shared
        // fixed-point redaction, the local separator-glue scan scrubs every
        // mandated glued shape with the exact rendered shape, and the whole
        // three-stage pipeline is idempotent on its own output.
        let cases: [(&str, &str, &[&str]); 12] = [
            (
                "req_ghp_0123456789abcdefABCDEF0123.json",
                "req_[redacted].json",
                &["0123456789abcdefABCDEF0123"],
            ),
            (
                "req-ghp_0123456789abcdefABCDEF0123.json",
                "req-[redacted].json",
                &["0123456789abcdefABCDEF0123"],
            ),
            (
                "pre_github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
                "pre_[redacted]",
                &["11ABCDEFG0123456789", "abcdefghijklmnop"],
            ),
            (
                "req_gho_0123456789abcdefABCDEF0123.json",
                "req_[redacted].json",
                &["0123456789abcdefABCDEF0123"],
            ),
            (
                "req_sk-ant-api03-AbCdEf0123456789xyz.json",
                "req_[redacted].json",
                &["AbCdEf0123456789xyz"],
            ),
            (
                "req_sk-0123456789abcdef",
                "req_[redacted]",
                &["0123456789abcdef"],
            ),
            ("req_sk-ant-...AbCd1234", "req_[redacted]", &["AbCd1234"]),
            (
                // The elided tail rule treats `.txt` as a printable tail
                // byte (a custom key tail may contain `.`), so the whole
                // `sk-ant-...<tail>.txt` span collapses to one marker and
                // the extension is consumed with the secret.
                "file_sk-ant-...Zq9xW3vT0aBcDeFgHiJk.txt",
                "file_[redacted]",
                &["Zq9xW3vT0aBcDeFgHiJk"],
            ),
            (
                "req_AKIAIOSFODNN7EXAMPLE_1.json",
                "req_[redacted]_1.json",
                &["AKIAIOSFODNN7EXAMPLE"],
            ),
            (
                "req-AKIAIOSFODNN7EXAMPLE-1.json",
                "req-[redacted]-1.json",
                &["AKIAIOSFODNN7EXAMPLE"],
            ),
            (
                "session_ghp_0123456789abcdefABCDEF0123",
                "session_[redacted]",
                &["0123456789abcdefABCDEF0123"],
            ),
            (
                "key_ghp_0123456789abcdefABCDEF0123",
                "key_[redacted]",
                &["0123456789abcdefABCDEF0123"],
            ),
        ];
        for (input, expected, secrets) in cases {
            let out = log_safe(input);
            assert_eq!(out, expected, "shape mismatch for {input}: {out:?}");
            assert!(out.contains("[redacted]"), "{input}: {out}");
            for secret in secrets {
                assert!(
                    !out.contains(*secret),
                    "secret {secret} leaked for {input}: {out}"
                );
            }
            assert_eq!(log_safe(&out), out, "not idempotent for {input}: {out:?}");
        }

        // Codex R3 P1 through the renderer: Stage 1 scrubs the header value
        // via the shared header scanner before the local name scan runs, so
        // the raw value can never reach the log line.
        let header = log_safe("X-sk-service-account-token: opaquevalue");
        assert!(!header.contains("opaquevalue"), "{header}");
        assert!(header.contains("[redacted]"), "{header}");

        // Control characters are escaped after redaction and stay single-line.
        let escaped = log_safe("evil\nfollow-up: forged-line");
        assert!(!escaped.contains('\n'), "raw newline escaped: {escaped:?}");
        assert!(
            escaped.contains("evil\\nfollow-up: forged-line"),
            "newline must render as the literal escape sequence: {escaped:?}"
        );
        // `char::escape_default` is a one-way rendering layer: it also escapes
        // the backslash it introduces, so byte-equality across a second render
        // is not the contract for control-bearing text. The mandated
        // `log_safe(&log_safe(s)) == log_safe(s)` idempotency is the
        // redaction fixed-point property and is asserted for every matrix
        // shape above (line 2594) and for the R3 glued vector in
        // `log_safe_redacts_glued_secrets_to_fixed_point_and_escapes_controls`.
        // For control-bearing input the security property is that no raw
        // control byte survives any further rendering pass.
        let re_rendered = log_safe(&escaped);
        assert!(
            !re_rendered.chars().any(char::is_control),
            "re-render must stay free of control chars: {re_rendered:?}"
        );
    }

    #[test]
    fn r3_glued_credential_fragments_in_collect_lines_are_scrubbed() {
        // R3 P1-1b end-to-end through `collect`/`report_outcome`: resident
        // file names with credential prefixes glued after `_`/`-`, plus a
        // session id and follow-up key carrying the same glued shape, must
        // reach the rendered lines only as `[redacted]` fragments, one line
        // per entry, with every entry removed after settlement.
        let q = Qa441::new("r3_glued_redact");
        let agent = "agent_r3redact";
        let ghp_secret = "0123456789abcdefABCDEF0123";
        let akia = "AKIAIOSFODNN7EXAMPLE";
        let sk_tail = "AbCdEf0123456789xyz";
        let oversized_names = [
            format!("req_ghp_{ghp_secret}.json"),
            format!("req-ghp_{ghp_secret}.json"),
            format!("req_sk-ant-api03-{sk_tail}.json"),
            format!("req_{akia}_1.json"),
        ];
        let big = vec![b'x'; 65 * 1024];
        for name in &oversized_names {
            q.root().write(agent, name, &big);
        }
        // An accepted request whose session and key labels carry glued
        // credential-shaped fragments (both are valid labels/keys; only the
        // rendered log line must treat the secret shape as a credential).
        let glued_session = format!("session_ghp_{ghp_secret}");
        let glued_key = format!("key_ghp_{ghp_secret}");
        let request = request_json(
            &when_in(600_000),
            "r3 glued identity redaction note",
            &glued_key,
        );
        q.root().write(agent, "r3-identity.json", &request);

        let rows = vec![facts(agent, &glued_session, true)];
        let lines = q.run_collect(&rows);
        println!("R3_GLUED_LINES={lines:?}");

        // Four oversized refusals + one accepted identity line.
        assert_eq!(lines.len(), 5, "one rendered line per file: {lines:?}");
        for line in &lines {
            assert!(
                !line.contains('\n'),
                "every line stays single-line: {line:?}"
            );
            assert!(!line.contains(ghp_secret), "ghp body leaked: {line:?}");
            assert!(!line.contains(sk_tail), "sk key tail leaked: {line:?}");
            assert!(!line.contains(akia), "AKIA id leaked: {line:?}");
            assert!(
                line.contains("[redacted]"),
                "each line must redact: {line:?}"
            );
        }
        let joined = lines.join("\n");
        // Exact rendered prefix shapes for the glued filename families.
        assert!(joined.contains("req_[redacted].json"), "{joined}");
        assert!(joined.contains("req-[redacted].json"), "{joined}");
        assert!(joined.contains("req_[redacted]_1.json"), "{joined}");
        // The accepted line sanitizes both identity fragments.
        let accepted = line_named(&lines, "r3-identity.json");
        assert!(
            accepted.contains("accepted as follow-up #"),
            "identity request must be accepted: {accepted}"
        );
        assert!(
            accepted.contains("for session session_[redacted]"),
            "{accepted}"
        );
        assert!(accepted.contains("(key key_[redacted])"), "{accepted}");
        assert!(!accepted.contains("session_ghp_"), "{accepted}");
        assert!(!accepted.contains("key_ghp_"), "{accepted}");

        // Every settled entry (refused oversized and accepted) is removed.
        let pane = q.root().pane(agent);
        for name in &oversized_names {
            assert!(!pane.join(name).exists(), "oversized entry removed: {name}");
        }
        assert!(
            !pane.join("r3-identity.json").exists(),
            "accepted request file removed"
        );
    }
}
