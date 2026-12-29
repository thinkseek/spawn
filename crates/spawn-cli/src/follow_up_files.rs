//! Resident one-shot follow-up requests collected from `<workspace>/.spawn/follow-ups/`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use spawn_core::follow_up::{OpenFollowUp, Request};
use spawn_core::id::SessionId;
use spawn_core::port::StoreError;
use spawn_core::redact::{REDACTED, elided_sk_key_len, redact};
use spawn_host::agent_files;
use spawn_host::tree_path::TreePath;
use spawn_postgres::PostgresStore;

use crate::deliver::Mounts;
use crate::dispatch::Facts;

pub(crate) const FOLLOW_UPS: &str = ".spawn/follow-ups";
const REQUEST_LIMIT: u64 = 64 * 1024;
const MAX_FILES_PER_AGENT: usize = 64;
const MAX_BYTES_PER_AGENT: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ownership {
    UnknownAgent,
    Inactive,
    Ambiguous,
    InvalidSession,
}

impl Ownership {
    fn note(self) -> &'static str {
        match self {
            Self::UnknownAgent => "no dispatch facts row names this agent",
            Self::Inactive => "no live session owns this workspace right now",
            Self::Ambiguous => "more than one live session claims this agent's workspace",
            Self::InvalidSession => "the owning facts row has an invalid session id",
        }
    }
}

struct PendingPane<'a> {
    agent: &'a str,
    workspace: PathBuf,
    names: Vec<Vec<u8>>,
}

enum FileOutcome {
    Accepted(String),
    Refused(String),
    Retained(String),
    Gone(String),
}

pub(crate) fn collect(store: &PostgresStore, rows: &[Facts], mounts: &Mounts) -> Vec<String> {
    let mut lines = Vec::new();
    let mut agents: Vec<&str> = rows.iter().map(|f| f.agent_id.as_str()).collect();
    agents.sort_unstable();
    agents.dedup();
    if agents.is_empty() {
        return lines;
    }
    let pane_dir = TreePath::from(FOLLOW_UPS);
    let mut pending: Vec<PendingPane<'_>> = Vec::new();
    for agent in agents {
        let Some(workspace) = mounts.dir(agent) else {
            continue;
        };
        let mut names = match agent_files::list(&workspace, &pane_dir) {
            Ok(n) => n,
            Err(e) => {
                lines.push(format!(
                    "follow-up: {}: {}",
                    log_safe(agent),
                    log_safe(&e.to_string())
                ));
                continue;
            }
        };
        names.retain(|n| !n.starts_with(b".") && n.ends_with(b".json"));
        names.sort();
        if names.len() > MAX_FILES_PER_AGENT {
            lines.push(format!(
                "follow-up: {}: {} request file(s) over the per-agent limit of {MAX_FILES_PER_AGENT}; the rest stay for a later pass",
                log_safe(agent),
                names.len() - MAX_FILES_PER_AGENT
            ));
            names.truncate(MAX_FILES_PER_AGENT);
        }
        if !names.is_empty() {
            pending.push(PendingPane {
                agent,
                workspace,
                names,
            });
        }
    }
    if pending.is_empty() {
        return lines;
    }
    let (_, open) = match store.open_follow_ups() {
        Ok(l) => l,
        Err(e) => {
            lines.push(format!(
                "follow-up: ledger read failed ({}); request files kept for the next pass",
                log_safe(&e.to_string())
            ));
            return lines;
        }
    };
    let mut open_count: BTreeMap<&str, usize> = BTreeMap::new();
    for row in &open {
        *open_count.entry(row.session_id().as_str()).or_insert(0) += 1;
    }
    for pane in pending {
        let safe_agent = log_safe(pane.agent);
        let session = match owning_session(pane.agent, rows) {
            Ok(s) => s,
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
        let mut budget = MAX_BYTES_PER_AGENT;
        for name_bytes in pane.names {
            let Ok(name) = String::from_utf8(name_bytes) else {
                continue;
            };
            let path = TreePath::from(format!("{FOLLOW_UPS}/{name}").as_str());
            let outcome = settle_one(
                store,
                &pane.workspace,
                &path,
                count,
                &session,
                &open,
                &mut budget,
            );
            lines.push(report_outcome(
                &pane.workspace,
                &path,
                &safe_agent,
                &log_safe(&name),
                outcome,
            ));
        }
    }
    lines
}

fn report_outcome(
    workspace: &Path,
    path: &TreePath,
    agent: &str,
    safe_name: &str,
    outcome: FileOutcome,
) -> String {
    let prefix = format!("follow-up: {agent}: {safe_name}:");
    match outcome {
        FileOutcome::Accepted(detail) => {
            let mut line = format!("{prefix} {detail}");
            if let Err(e) = agent_files::remove(workspace, path) {
                let _ = write!(
                    &mut line,
                    "; accepted but the file could not be removed: {}; left in place for a later idempotent pass",
                    log_safe(&e.to_string())
                );
            }
            line
        }
        FileOutcome::Refused(detail) => {
            let mut line = format!("{prefix} {detail}");
            match agent_files::remove(workspace, path) {
                Ok(()) => line.push_str("; refused and removed"),
                Err(e) => {
                    let _ = write!(
                        &mut line,
                        "; refused but the entry could not be removed: {}; left in place for manual cleanup",
                        log_safe(&e.to_string())
                    );
                }
            }
            line
        }
        FileOutcome::Retained(detail) | FileOutcome::Gone(detail) => format!("{prefix} {detail}"),
    }
}

fn log_safe(text: &str) -> String {
    let mut s = text.to_owned();
    for _ in 0..4 {
        let next = redact(&s);
        if next == s {
            break;
        }
        s = next;
    }
    redact(&scrub_separator_prefixed_keys(&s))
        .chars()
        .flat_map(char::escape_default)
        .collect()
}

fn scrub_separator_prefixed_keys(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut cursor, mut at) = (String::with_capacity(text.len()), 0, 0);
    while at < bytes.len() {
        let boundary = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        if boundary && let Some(len) = separator_prefixed_match_len(&bytes[at..]) {
            out.push_str(&text[cursor..at]);
            out.push_str(REDACTED);
            cursor = at + len;
            at = cursor;
        } else {
            at += 1;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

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
    let prefix_len = PREFIXES.iter().find_map(|&(p, least)| {
        let body = bytes
            .strip_prefix(p.as_bytes())?
            .iter()
            .take_while(|b| body_byte(**b))
            .count();
        (body >= least).then_some(p.len() + body)
    });
    let aws_len = bytes
        .get(..20)
        .is_some_and(|k| {
            k.starts_with(b"AKIA")
                && k[4..]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && bytes.get(20).is_none_or(|n| !n.is_ascii_alphanumeric())
        })
        .then_some(20);
    elided_sk_key_len(bytes).or(prefix_len).or(aws_len)
}

fn body_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn json_error_detail(error: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let cat = match error.classify() {
        Category::Io => "io",
        Category::Syntax => "syntax",
        Category::Data => "data",
        Category::Eof => "eof",
    };
    format!(
        "JSON {cat} error at line {} column {}",
        error.line(),
        error.column()
    )
}

fn owning_session(agent: &str, rows: &[Facts]) -> Result<SessionId, Ownership> {
    let mine: Vec<&Facts> = rows.iter().filter(|f| f.agent_id == agent).collect();
    if mine.is_empty() {
        return Err(Ownership::UnknownAgent);
    }
    let live: Vec<&Facts> = mine.iter().copied().filter(|f| f.live).collect();
    let chosen = match live.len() {
        1 => live[0],
        0 if mine.len() == 1 => mine[0],
        0 => return Err(Ownership::Inactive),
        _ => return Err(Ownership::Ambiguous),
    };
    SessionId::new(chosen.session_id.clone()).map_err(|_| Ownership::InvalidSession)
}

fn settle_one(
    store: &PostgresStore,
    workspace: &Path,
    path: &TreePath,
    open_count: usize,
    session: &SessionId,
    open: &[OpenFollowUp],
    budget: &mut u64,
) -> FileOutcome {
    if *budget == 0 {
        return FileOutcome::Retained(format!(
            "the agent's request files exceed {MAX_BYTES_PER_AGENT} bytes; kept for a later pass"
        ));
    }
    let bytes = match agent_files::read_regular(workspace, path, REQUEST_LIMIT.min(*budget)) {
        Ok(Some((bytes, meta, more))) => {
            let len = meta.len();
            if len > REQUEST_LIMIT {
                return FileOutcome::Refused(format!(
                    "request entry is larger than {REQUEST_LIMIT} bytes"
                ));
            }
            if more || len > *budget {
                *budget = 0;
                return FileOutcome::Retained(format!(
                    "the agent's request files exceed {MAX_BYTES_PER_AGENT} bytes; kept for a later pass"
                ));
            }
            *budget -= len;
            bytes
        }
        Ok(None) => {
            return FileOutcome::Gone("the request entry vanished before it was read".to_owned());
        }
        Err(
            e @ (agent_files::AgentFileError::NotRegular(_)
            | agent_files::AgentFileError::Unsafe(_)),
        ) => {
            return FileOutcome::Refused(log_safe(&e.to_string()));
        }
        Err(e) => {
            return FileOutcome::Retained(format!(
                "could not read the request file: {}; kept for a later pass",
                log_safe(&e.to_string())
            ));
        }
    };
    let request = match serde_json::from_slice::<Request>(&bytes) {
        Ok(r) => r,
        Err(e) => {
            let d = json_error_detail(&e);
            return if e.is_eof() {
                FileOutcome::Retained(format!(
                    "is not a complete follow-up request ({d}); the file may still be written; kept for a later pass"
                ))
            } else {
                FileOutcome::Refused(format!("is not a follow-up request ({d})"))
            };
        }
    };
    let now = match store.follow_up_now_ms() {
        Ok(n) => n,
        Err(e) => {
            return FileOutcome::Retained(format!(
                "database clock read failed: {}; kept for a later pass",
                log_safe(&e.to_string())
            ));
        }
    };
    let validated = match request.validate_with_open_replay(now, open_count, session, open) {
        Ok(v) => v,
        Err(r) => return FileOutcome::Refused(log_safe(&r.to_string())),
    };
    let id = match store.follow_up_set(session, &validated) {
        Ok(id) => id,
        Err(e) if retryable_store_error(&e) => {
            return FileOutcome::Retained(format!(
                "store could not record the request: {}; kept for a later pass",
                log_safe(&e.to_string())
            ));
        }
        Err(e) => {
            return FileOutcome::Refused(format!("store refused: {}", log_safe(&e.to_string())));
        }
    };
    FileOutcome::Accepted(format!(
        "accepted as follow-up #{} for session {} (key {})",
        id.as_i64(),
        log_safe(session.as_str()),
        log_safe(validated.key().as_str())
    ))
}

fn retryable_store_error(error: &StoreError) -> bool {
    match error {
        StoreError::Rejected(msg) => msg.contains("(42501)"),
        StoreError::Unreachable(_)
        | StoreError::Corrupt(_)
        | StoreError::LeaseLost { .. }
        | StoreError::BackendRetry { .. } => true,
        StoreError::Backend(msg) => is_lead_window_22023(msg) || !is_permanent_sql_verdict(msg),
    }
}

fn is_permanent_sql_verdict(message: &str) -> bool {
    ["(22023)", "(23505)", "(23514)"]
        .iter()
        .any(|c| message.contains(c))
}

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
    use std::time::Duration;

    use postgres::{Client, NoTls};
    use serde_json::{Value, json};
    use spawn_core::command::{CommandAction, Outcome, Submission};
    use spawn_core::event::{ENGINE, EventKind, ModelProfile, NewEvent, SessionSeq, Source};
    use spawn_core::follow_up::{MAX_DELAY_MS, MIN_DELAY_MS};
    use spawn_core::id::{AgentId, ExecutionId, IdempotencyKey, Principal, SessionId};
    use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
    use spawn_core::port::{CommandQueue, EventLog, StoreError};
    use spawn_postgres::PostgresStore;
    use spawn_postgres::testing::TestSchema;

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

    struct TempRoot(crate::test_scratch::TestScratch);

    impl TempRoot {
        fn new(case: &str) -> Self {
            Self(crate::test_scratch::TestScratch::new("qa441-fu", case))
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
        let store2 = qt.schema.store();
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

#[cfg(test)]
#[path = "follow_up_files_tests.rs"]
mod hardening_tests;
