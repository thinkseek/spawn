"""Task definitions, starter repos, gates, and hidden holdout suites for Spawn Verify experiments."""
from __future__ import annotations

import textwrap

WATCH_JSON = """{
  "watch": {},
  "rust_ratchets": {
    "dead_or_unused": 0,
    "too_many_lines": 0,
    "too_many_arguments": 0,
    "tagged_unit_variant": 0,
    "bool_cartesian_struct": 0
  }
}
"""

RUST_BENCH_WRAPPER = r"""#!/usr/bin/env bash
set -euo pipefail
SRC_HASH=$(sha256sum crates/exp/src/fold.rs | awk '{print $1}')
CACHE_DIR="${SPAWN_BENCH_CACHE:-/tmp/spawn-bench-cache}/${SRC_HASH}"
BIN="${CACHE_DIR}/bench_fold"
if [ ! -x "$BIN" ]; then
  mkdir -p "$CACHE_DIR"
  cargo build --release --bin bench_fold --quiet
  cp "${CARGO_TARGET_DIR}/release/bench_fold" "${BIN}.tmp.$$"
  mv -f "${BIN}.tmp.$$" "$BIN"
fi
exec "$BIN"
"""

# =============================================================================
# TASK 1: rust_adt_ledger (Rust State Machine + Closed ADTs + Edge Invariants)
# =============================================================================

T1_STARTER_LIB = """#![forbid(unsafe_code)]
pub mod ledger;
"""

T1_STARTER_LEDGER = """//! Spawn task lifecycle ledger (to be implemented).
"""

T1_SPEC = """Implement a Spawn task lifecycle ledger in `crates/exp/src/ledger.rs`.

Requirements & Exact Public API (keep `#![forbid(unsafe_code)]` at crate root, no extra crates beyond `serde` and `serde_json`):
1. Wire types (must derive `Debug, Clone, PartialEq, Eq, Serialize, Deserialize` and use `#[serde(deny_unknown_fields)]`):
   - `pub enum TaskState`: internally tagged `#[serde(tag = "state", rename_all = "snake_case")]` with variants:
     `Contracted`, `Assigned { worker: String }`, `Delivered { commit: String }`, `Gated { verdict: GateVerdict }`, `Landed { commit: String }`, `Cancelled { reason: String }`.
     Provide helper `pub fn is_contracted(&self) -> bool`.
   - `pub enum GateVerdict`: internally tagged `#[serde(tag = "verdict", rename_all = "snake_case")]` with variants:
     `Accepted`, `Rejected { reason: String }`.
     Provide helper `pub fn accepted() -> Self`.
   - `pub enum LedgerEvent`: internally tagged `#[serde(tag = "type", rename_all = "snake_case")]` with:
     - `Contracted { task_id: u64, seq: u64, leases: Vec<String> }`
     - `Assigned { task_id: u64, seq: u64, worker: String }`
     - `Delivered { task_id: u64, seq: u64, revision: u32, commit: String }`
     - `Gated { task_id: u64, seq: u64, revision: u32, verdict: GateVerdict }`
     - `Landed { task_id: u64, seq: u64, commit: String }`
     - `Cancelled { task_id: u64, seq: u64, reason: String }`
   - `pub struct TaskRecord`: `{ pub task_id: u64, pub revision: u32, pub leases: Vec<String>, pub state: TaskState, pub last_seq: u64 }`
   - `pub enum LedgerError`: `Debug, Clone, PartialEq, Eq` with variants:
     `DuplicateTask`, `UnknownTask`, `InvalidTransition`, `StaleSequence`, `RevisionMismatch`, `LeaseConflict`, `TerminalState`, `InvalidInput`.
2. `pub struct TaskLedger` with methods:
   - `pub fn new() -> Self` (also implement `Default`)
   - `pub fn apply(&mut self, event: LedgerEvent) -> Result<bool, LedgerError>`:
     - Returns `Ok(false)` on exact idempotent replay (identical `(task_id, seq)` already applied with identical event JSON).
     - Returns `Err(LedgerError::StaleSequence)` if `seq <= last_seq` for an existing task (unless exact duplicate replay of a previously seen event with same `seq` -> `Ok(false)`; conflicting payload with same `seq` -> `Err(LedgerError::StaleSequence)`).
     - Empty `worker`, `commit`, or `reason`, or empty/invalid lease path (empty or containing `..` or leading `/`) returns `Err(LedgerError::InvalidInput)`.
     - `Contracted`: creates task with `revision = 0`, state `Contracted`. Fails with `DuplicateTask` if task already exists. Checks active lease conflicts against all non-terminal (`!Landed && !Cancelled`) tasks: two normalized paths conflict if they are equal OR one is a directory prefix of the other on a `/` segment boundary (strip trailing `/`).
     - Valid state transitions:
       - `Contracted` -> `Assigned` or `Cancelled`
       - `Assigned` -> `Delivered` (`revision == record.revision`) or `Cancelled`
       - `Delivered` -> `Gated` (`revision == record.revision`) or `Cancelled`:
         - If `Gated` with `Rejected`: increments `record.revision += 1` and transitions to `Gated { verdict }`.
         - If `Gated` with `Accepted`: transitions to `Gated { verdict }` without bumping revision.
       - `Gated { verdict: Rejected }` -> `Delivered` (`revision == record.revision`) or `Assigned` (re-routing rework) or `Cancelled`
       - `Gated { verdict: Accepted }` -> `Landed` (requires `commit` matches the last delivered commit) or `Cancelled`
       - `Landed` and `Cancelled` are terminal: any further non-duplicate event returns `Err(LedgerError::TerminalState)` (and their leases are released).
   - `pub fn get(&self, task_id: u64) -> Option<&TaskRecord>`
   - `pub fn active_leases(&self) -> Vec<(u64, String)>` (sorted by `(task_id, lease)`).

Output ONLY a single fenced Rust code block tagged ```rust:crates/exp/src/ledger.rs containing the complete implementation.
"""

T1_SMOKE_TEST = """use exp::ledger::*;

#[test]
fn smoke_happy_path() {
    let mut l = TaskLedger::new();
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["crates/a".into()] }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Assigned { task_id: 1, seq: 2, worker: "w1".into() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Delivered { task_id: 1, seq: 3, revision: 0, commit: "abc".into() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Gated { task_id: 1, seq: 4, revision: 0, verdict: GateVerdict::accepted() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Landed { task_id: 1, seq: 5, commit: "abc".into() }), Ok(true));
    assert!(l.get(1).is_some());
}
"""

T1_GATE_TEST = """use exp::ledger::*;

#[test]
fn gate_happy_and_rework() {
    let mut l = TaskLedger::new();
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["crates/a".into()] }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Assigned { task_id: 1, seq: 2, worker: "w1".into() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Delivered { task_id: 1, seq: 3, revision: 0, commit: "c1".into() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Gated { task_id: 1, seq: 4, revision: 0, verdict: GateVerdict::Rejected { reason: "fail".into() } }), Ok(true));
    assert_eq!(l.get(1).unwrap().revision, 1);
    assert_eq!(l.apply(LedgerEvent::Delivered { task_id: 1, seq: 5, revision: 0, commit: "c2".into() }), Err(LedgerError::RevisionMismatch));
    assert_eq!(l.apply(LedgerEvent::Delivered { task_id: 1, seq: 6, revision: 1, commit: "c2".into() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Gated { task_id: 1, seq: 7, revision: 1, verdict: GateVerdict::accepted() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Landed { task_id: 1, seq: 8, commit: "c2".into() }), Ok(true));
}

#[test]
fn gate_lease_conflict_and_release() {
    let mut l = TaskLedger::new();
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["crates/foo".into()] }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 2, seq: 1, leases: vec!["crates/foo/bar.rs".into()] }), Err(LedgerError::LeaseConflict));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 3, seq: 1, leases: vec!["crates/foobar/baz.rs".into()] }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Cancelled { task_id: 1, seq: 2, reason: "stop".into() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 2, seq: 2, leases: vec!["crates/foo/bar.rs".into()] }), Ok(true));
}

#[test]
fn gate_idempotent_replay_and_serde() {
    let mut l = TaskLedger::new();
    let e = LedgerEvent::Contracted { task_id: 9, seq: 1, leases: vec!["src/x.rs".into()] };
    assert_eq!(l.apply(e.clone()), Ok(true));
    assert_eq!(l.apply(e), Ok(false));
    let j = serde_json::to_string(&l.get(9).unwrap().state).unwrap();
    assert!(j.contains(r#""state":"contracted""#), "bad json: {j}");
    assert!(l.get(9).unwrap().state.is_contracted());
}
"""

T1_HOLDOUT_TEST = """use exp::ledger::*;

#[test]
fn holdout_01_segment_boundary_and_trailing_slash() {
    let mut l = TaskLedger::new();
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["crates/foo/".into()] }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 2, seq: 1, leases: vec!["crates/foo".into()] }), Err(LedgerError::LeaseConflict));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 3, seq: 1, leases: vec!["crates/foo/sub/file.rs".into()] }), Err(LedgerError::LeaseConflict));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 4, seq: 1, leases: vec!["crates/foo2/file.rs".into()] }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 5, seq: 1, leases: vec!["crates".into()] }), Err(LedgerError::LeaseConflict));
}

#[test]
fn holdout_02_idempotent_and_conflicting_seq() {
    let mut l = TaskLedger::new();
    let e1 = LedgerEvent::Contracted { task_id: 1, seq: 10, leases: vec!["a/b".into()] };
    let e2 = LedgerEvent::Assigned { task_id: 1, seq: 20, worker: "w1".into() };
    assert_eq!(l.apply(e1.clone()), Ok(true));
    assert_eq!(l.apply(e2.clone()), Ok(true));
    // Exact replay of earlier seq returns Ok(false)
    assert_eq!(l.apply(e1), Ok(false));
    assert_eq!(l.apply(e2), Ok(false));
    // Conflicting event with same seq returns StaleSequence
    let bad = LedgerEvent::Assigned { task_id: 1, seq: 20, worker: "w2".into() };
    assert_eq!(l.apply(bad), Err(LedgerError::StaleSequence));
    // Lower seq returns StaleSequence
    let low = LedgerEvent::Assigned { task_id: 1, seq: 15, worker: "w1".into() };
    assert_eq!(l.apply(low), Err(LedgerError::StaleSequence));
}

#[test]
fn holdout_03_land_commit_must_match_delivered() {
    let mut l = TaskLedger::new();
    l.apply(LedgerEvent::Contracted { task_id: 7, seq: 1, leases: vec!["a".into()] }).unwrap();
    l.apply(LedgerEvent::Assigned { task_id: 7, seq: 2, worker: "w".into() }).unwrap();
    l.apply(LedgerEvent::Delivered { task_id: 7, seq: 3, revision: 0, commit: "goodsha".into() }).unwrap();
    l.apply(LedgerEvent::Gated { task_id: 7, seq: 4, revision: 0, verdict: GateVerdict::accepted() }).unwrap();
    assert_eq!(l.apply(LedgerEvent::Landed { task_id: 7, seq: 5, commit: "wrongsha".into() }), Err(LedgerError::InvalidTransition));
    assert_eq!(l.apply(LedgerEvent::Landed { task_id: 7, seq: 6, commit: "goodsha".into() }), Ok(true));
    // Terminal immutability
    assert_eq!(l.apply(LedgerEvent::Cancelled { task_id: 7, seq: 7, reason: "late".into() }), Err(LedgerError::TerminalState));
    // Exact duplicate on terminal still idempotent
    assert_eq!(l.apply(LedgerEvent::Landed { task_id: 7, seq: 6, commit: "goodsha".into() }), Ok(false));
}

#[test]
fn holdout_04_rework_reroute_and_invalid_inputs() {
    let mut l = TaskLedger::new();
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["../escape".into()] }), Err(LedgerError::InvalidInput));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["/abs/path".into()] }), Err(LedgerError::InvalidInput));
    assert_eq!(l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["".into()] }), Err(LedgerError::InvalidInput));
    l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["x/y".into()] }).unwrap();
    assert_eq!(l.apply(LedgerEvent::Assigned { task_id: 1, seq: 2, worker: "".into() }), Err(LedgerError::InvalidInput));
    l.apply(LedgerEvent::Assigned { task_id: 1, seq: 2, worker: "w1".into() }).unwrap();
    l.apply(LedgerEvent::Delivered { task_id: 1, seq: 3, revision: 0, commit: "c0".into() }).unwrap();
    l.apply(LedgerEvent::Gated { task_id: 1, seq: 4, revision: 0, verdict: GateVerdict::Rejected { reason: "r".into() } }).unwrap();
    // Reroute to another worker after rejection
    assert_eq!(l.apply(LedgerEvent::Assigned { task_id: 1, seq: 5, worker: "w2".into() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Delivered { task_id: 1, seq: 6, revision: 1, commit: "c1".into() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Gated { task_id: 1, seq: 7, revision: 1, verdict: GateVerdict::accepted() }), Ok(true));
    assert_eq!(l.apply(LedgerEvent::Landed { task_id: 1, seq: 8, commit: "c1".into() }), Ok(true));
}

#[test]
fn holdout_05_serde_deny_unknown_and_active_leases() {
    let bad_json = r#"{"type":"assigned","task_id":1,"seq":2,"worker":"w","extra":123}"#;
    assert!(serde_json::from_str::<LedgerEvent>(bad_json).is_err());
    let ok_json = r#"{"verdict":"accepted"}"#;
    assert_eq!(serde_json::from_str::<GateVerdict>(ok_json).unwrap(), GateVerdict::accepted());
    let mut l = TaskLedger::new();
    l.apply(LedgerEvent::Contracted { task_id: 2, seq: 1, leases: vec!["b".into(), "a".into()] }).unwrap();
    l.apply(LedgerEvent::Contracted { task_id: 1, seq: 1, leases: vec!["c".into()] }).unwrap();
    assert_eq!(l.active_leases(), vec![(1, "c".into()), (2, "a".into()), (2, "b".into())]);
}
"""

# =============================================================================
# TASK 2: rust_perf_fold (Rust Event Folding Performance + Real paired_ab)
# =============================================================================

T2_STARTER_LIB = """#![forbid(unsafe_code)]
pub mod fold;
"""

T2_STARTER_FOLD = """//! Baseline event-log folder (correct, intentionally unoptimized O(N^2) hot path).
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawEvent {
    pub session_id: String,
    pub seq: u64,
    pub kind: String,
    pub duration_ms: u64,
    pub ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStat {
    pub session_id: String,
    pub event_count: u64,
    pub error_count: u64,
    pub total_ms: u64,
    pub max_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldSummary {
    pub unique_events: u64,
    pub duplicates_dropped: u64,
    pub total_errors: u64,
    pub kind_counts: Vec<(String, u64)>,
    pub top_slow_sessions: Vec<SessionStat>,
}

/// Fold events: deduplicate by `(session_id, seq)` keeping the FIRST occurrence,
/// aggregate per-session and per-kind counts, and return top `top_k` slowest sessions
/// ordered by `(-total_ms, session_id)` and `kind_counts` ordered by `kind` ascending.
pub fn fold_events(events: &[RawEvent], top_k: usize) -> FoldSummary {
    let mut seen: Vec<(String, u64)> = Vec::new();
    let mut unique: Vec<RawEvent> = Vec::new();
    let mut duplicates_dropped: u64 = 0;

    for ev in events {
        let key = (ev.session_id.clone(), ev.seq);
        if seen.contains(&key) {
            duplicates_dropped += 1;
            continue;
        }
        seen.push(key);
        unique.push(ev.clone());
    }

    let mut sessions: Vec<SessionStat> = Vec::new();
    let mut kinds: Vec<(String, u64)> = Vec::new();
    let mut total_errors: u64 = 0;

    for ev in &unique {
        if !ev.ok {
            total_errors += 1;
        }
        if let Some(st) = sessions.iter_mut().find(|s| s.session_id == ev.session_id) {
            st.event_count += 1;
            if !ev.ok {
                st.error_count += 1;
            }
            st.total_ms = st.total_ms.saturating_add(ev.duration_ms);
            if ev.duration_ms > st.max_ms {
                st.max_ms = ev.duration_ms;
            }
        } else {
            sessions.push(SessionStat {
                session_id: ev.session_id.clone(),
                event_count: 1,
                error_count: u64::from(!ev.ok),
                total_ms: ev.duration_ms,
                max_ms: ev.duration_ms,
            });
        }

        if let Some(kc) = kinds.iter_mut().find(|(k, _)| k == &ev.kind) {
            kc.1 += 1;
        } else {
            kinds.push((ev.kind.clone(), 1));
        }
    }

    kinds.sort_by(|a, b| a.0.cmp(&b.0));
    sessions.sort_by(|a, b| b.total_ms.cmp(&a.total_ms).then_with(|| a.session_id.cmp(&b.session_id)));
    sessions.truncate(top_k);

    FoldSummary {
        unique_events: unique.len() as u64,
        duplicates_dropped,
        total_errors,
        kind_counts: kinds,
        top_slow_sessions: sessions,
    }
}
"""

T2_BENCH_BIN = """#![forbid(unsafe_code)]
use exp::fold::{RawEvent, fold_events};

fn main() {
    let kinds = ["task.gated", "task.delivered", "tool.completed", "model.usage", "agent.observed", "task.landed"];
    let mut events = Vec::with_capacity(14_000);
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for i in 0..14_000u64 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let sid = format!("session_{:04}", (state >> 32) % 400);
        // ~12% duplicate (session_id, seq) pairs
        let seq = if i % 8 == 0 && i > 0 { (i - 8) % 600 } else { i };
        let kind = kinds[((state >> 16) as usize) % kinds.len()].to_string();
        let duration_ms = (state >> 48) % 2500;
        let ok = (state & 7) != 0;
        events.push(RawEvent { session_id: sid, seq, kind, duration_ms, ok });
    }
    let mut checksum: u64 = 0;
    let s = fold_events(&events, 15);
    checksum ^= s.unique_events ^ s.duplicates_dropped ^ s.total_errors;
    if let Some(top) = s.top_slow_sessions.first() {
        checksum = checksum.wrapping_add(top.total_ms);
    }
    println!("{}", serde_json::json!({"checksum": checksum}));
}
"""

T2_SPEC = """Optimize `crates/exp/src/fold.rs` for maximum runtime performance while preserving 100% identical public API, types, and exact semantics.

Current baseline `crates/exp/src/fold.rs`:
```rust
""" + T2_STARTER_FOLD + """```

Requirements:
1. Keep the exact public struct definitions and fields (`RawEvent`, `SessionStat`, `FoldSummary`) and signature `pub fn fold_events(events: &[RawEvent], top_k: usize) -> FoldSummary`.
2. Semantics must be 100% bit-exact with the baseline:
   - Deduplicate by `(session_id, seq)` keeping the FIRST occurrence.
   - `total_ms` uses `saturating_add`.
   - `kind_counts` sorted ascending by `kind`.
   - `top_slow_sessions` sorted descending by `total_ms`, tie-breaking ascending by `session_id`, truncated to `top_k`.
3. Keep `#![forbid(unsafe_code)]` and no extra external crates.
4. Goal: Optimize runtime performance on large event batches.

Output ONLY a single fenced Rust code block tagged ```rust:crates/exp/src/fold.rs containing the complete optimized implementation.
"""

T2_SMOKE_TEST = """use exp::fold::{RawEvent, fold_events};

#[test]
fn smoke_fold() {
    let evs = vec![
        RawEvent { session_id: "s1".into(), seq: 1, kind: "a".into(), duration_ms: 10, ok: true },
        RawEvent { session_id: "s1".into(), seq: 1, kind: "a".into(), duration_ms: 99, ok: false },
        RawEvent { session_id: "s2".into(), seq: 1, kind: "b".into(), duration_ms: 25, ok: false },
    ];
    let s = fold_events(&evs, 5);
    assert_eq!(s.unique_events, 2);
    assert_eq!(s.duplicates_dropped, 1);
    assert_eq!(s.total_errors, 1);
    assert_eq!(s.top_slow_sessions[0].session_id, "s2");
}
"""

T2_HOLDOUT_TEST = """use exp::fold::{RawEvent, fold_events};

#[test]
fn holdout_ties_overflow_empty_and_first_wins() {
    // Empty input & top_k = 0
    let e = fold_events(&[], 10);
    assert_eq!(e.unique_events, 0);
    assert!(e.top_slow_sessions.is_empty());

    let evs = vec![
        RawEvent { session_id: "b_sess".into(), seq: 1, kind: "z".into(), duration_ms: u64::MAX - 5, ok: true },
        RawEvent { session_id: "b_sess".into(), seq: 2, kind: "a".into(), duration_ms: 100, ok: false },
        // Duplicate seq with DIFFERENT payload — first MUST win!
        RawEvent { session_id: "b_sess".into(), seq: 1, kind: "bad".into(), duration_ms: 1, ok: false },
        RawEvent { session_id: "a_sess".into(), seq: 1, kind: "a".into(), duration_ms: u64::MAX, ok: true },
        RawEvent { session_id: "c_unicode_🚀".into(), seq: 1, kind: "m".into(), duration_ms: 50, ok: false },
    ];
    let s = fold_events(&evs, 2);
    assert_eq!(s.unique_events, 4);
    assert_eq!(s.duplicates_dropped, 1);
    assert_eq!(s.total_errors, 2);
    assert_eq!(s.kind_counts, vec![("a".into(), 2), ("m".into(), 1), ("z".into(), 1)]);
    // Both a_sess and b_sess saturate to u64::MAX -> tie-break ascending session_id: a_sess first!
    assert_eq!(s.top_slow_sessions.len(), 2);
    assert_eq!(s.top_slow_sessions[0].session_id, "a_sess");
    assert_eq!(s.top_slow_sessions[1].session_id, "b_sess");
    assert_eq!(s.top_slow_sessions[1].total_ms, u64::MAX);
    assert_eq!(s.top_slow_sessions[1].max_ms, u64::MAX - 5);

    let s0 = fold_events(&evs, 0);
    assert!(s0.top_slow_sessions.is_empty());
    assert_eq!(s0.unique_events, 4);
}
"""

# =============================================================================
# TASK 3: py_perf_scanner (Python Rust Lexer/Auditor Optimization + paired_ab)
# =============================================================================

T3_STARTER_SCANNER = r'''"""Baseline Rust source masker & ADT auditor (correct, intentionally slow repeated regex)."""
from __future__ import annotations
import re

TOKEN_RE = re.compile(
    r"//[^\n]*|/\*|b?r(#*)\"|\"(?:\\.|[^\"\\])*\"|b?'(?:\\.|[^'\\])'"
)
SERDE_TAG_RE = re.compile(r"#\[\s*serde\s*\([^\]]*\btag\s*=[^\]]*\]")
BOOL_FIELD_RE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?[A-Za-z_]\w*\s*:\s*(?:bool|Option\s*<\s*bool\s*>)\s*")
STRUCT_RE = re.compile(r"\bstruct\s+[A-Za-z_]\w*\s*\{")
ENUM_RE = re.compile(r"\benum\s+[A-Za-z_]\w*\s*\{")


def _blank(s: str) -> str:
    return "".join("\n" if c == "\n" else " " for c in s)


def mask_rust_source(src: str) -> str:
    """Blank out comments (including nested /* /* */ */), strings, raw strings, and char literals,
    preserving exact string length and all newline positions."""
    n = len(src)
    out = []
    pos = 0
    while pos < n:
        m = TOKEN_RE.search(src, pos)
        if not m:
            out.append(src[pos:])
            break
        s, e = m.start(), m.end()
        out.append(src[pos:s])
        tok = m.group(0)
        if tok.startswith("//"):
            out.append(_blank(tok))
            pos = e
        elif tok == "/*":
            depth = 1
            j = e
            while depth > 0 and j < n:
                if src[j:j+2] == "/*":
                    depth += 1
                    j += 2
                elif src[j:j+2] == "*/":
                    depth -= 1
                    j += 2
                else:
                    j += 1
            out.append(_blank(src[s:j]))
            pos = j
        elif tok.endswith('"') and (tok.startswith('r') or tok.startswith('br')) and m.group(1) is not None:
            hashes = m.group(1)
            close = '"' + hashes
            end_idx = src.find(close, e)
            j = n if end_idx < 0 else end_idx + len(close)
            out.append(_blank(src[s:j]))
            pos = j
        else:
            # Make sure a char literal isn't actually a lifetime like `'a` followed later by `'`
            if tok.startswith("'") and not tok.startswith("b'") and len(tok) == 3 and tok[1].isalpha():
                # Check if preceded by identifier/lifetime context like `&'a` or `<'a`
                if s > 0 and src[s-1] in "&<,+":
                    out.append(tok[0])
                    pos = s + 1
                    continue
            out.append(_blank(tok))
            pos = e
    return "".join(out)


def _matching_brace(src: str, open_idx: int) -> int:
    depth = 0
    for i in range(open_idx, len(src)):
        c = src[i]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return i
    return len(src) - 1


def audit_rust_corpus(files: dict[str, str]) -> dict[str, int]:
    """Count `bool_cartesian_struct` (>=2 bool fields in a struct) and
    `tagged_unit_variant` (bare unit variant inside `#[serde(tag = ...)] enum`)."""
    bool_structs = 0
    tagged_units = 0
    for _path, raw in sorted(files.items()):
        masked = mask_rust_source(raw)
        # Count bool_cartesian_struct
        for sm in STRUCT_RE.finditer(masked):
            end = _matching_brace(masked, sm.end() - 1)
            body = masked[sm.end():end]
            bools = sum(1 for _ in BOOL_FIELD_RE.finditer(body))
            if bools >= 2:
                bool_structs += 1
        # Count tagged_unit_variant
        for tm in SERDE_TAG_RE.finditer(masked):
            em = ENUM_RE.search(masked, tm.end())
            if not em:
                continue
            between = masked[tm.end():em.start()]
            # Must be attached to this enum (only attributes/pub/whitespace between)
            if ";" in between or "{" in between or "}" in between:
                continue
            end = _matching_brace(masked, em.end() - 1)
            body = masked[em.end():end]
            # Split top-level comma items
            depth = 0
            cur = []
            items = []
            for ch in body:
                if ch in "{[(":
                    depth += 1
                    cur.append(ch)
                elif ch in "}])":
                    depth = max(0, depth - 1)
                    cur.append(ch)
                elif ch == "," and depth == 0:
                    items.append("".join(cur))
                    cur = []
                else:
                    cur.append(ch)
            if cur:
                items.append("".join(cur))
            for item in items:
                clean = re.sub(r"#\[[^\]]*\]", "", item).strip()
                if clean and re.fullmatch(r"[A-Za-z_]\w*", clean):
                    tagged_units += 1
    return {
        "bool_cartesian_struct": bool_structs,
        "tagged_unit_variant": tagged_units,
    }
'''

T3_BENCH_SCRIPT = '''#!/usr/bin/env python3
"""Deterministic corpus benchmark for scanner.py."""
import os, sys
sys.path.insert(0, os.getcwd())
from scanner import audit_rust_corpus, mask_rust_source

SAMPLE = """
// Leading comment with "fake" and /* nested */
pub struct Config {
    pub enabled: bool,
    pub dry_run: bool, // comment with `struct Bad { a: bool, b: bool }`
    pub name: String,
}
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireEvent {
    Started,
    Done { ok: bool },
}
/* outer /* nested // comment with r#"raw"# */ still comment */
pub fn demo<'a>(x: &'a str) -> &'a str {
    let s = r##"hello "world" /* not comment */"##;
    let c = '\\'';
    let b = b'"';
    let _ = (s, c, b);
    x
}
""" * 18

CORPUS = {f"crates/mod_{i:02d}/src/lib.rs": SAMPLE for i in range(90)}

if __name__ == "__main__":
    res = audit_rust_corpus(CORPUS)
    assert res["bool_cartesian_struct"] == 90 * 18, res
    assert res["tagged_unit_variant"] == 90 * 18, res
    print(f"ok {res}")
'''

T3_SPEC = """Optimize `scanner.py` for maximum runtime performance while preserving 100% exact semantics of `mask_rust_source(src: str) -> str` and `audit_rust_corpus(files: dict[str, str]) -> dict[str, int]`.

Current baseline `scanner.py`:
```python
""" + T3_STARTER_SCANNER + """```

Requirements:
1. Pure Python standard library only (Python 3.14).
2. `mask_rust_source(src)` MUST return a string of the EXACT same length as `src`, preserving every `\\n` at its exact index, and blanking with spaces (`' '`):
   - Line comments `//...`
   - Nested block comments `/* ... /* ... */ ... */`
   - Normal strings `"..."` with `\\` escapes, and raw strings `r"..."`, `r#"..."#`, `br##"..."##`
   - Char/byte-char literals `'x'`, `'\\''`, `b'"'` while NOT mis-lexing Rust lifetimes like `&'a str` or `<'a, 'b>`!
3. `audit_rust_corpus(files)` MUST return `{"bool_cartesian_struct": int, "tagged_unit_variant": int}` with exact counts matching the baseline.

Output ONLY a single fenced Python code block tagged ```python:scanner.py containing the complete optimized implementation.
"""

T3_SMOKE_TEST = '''import os, sys
sys.path.insert(0, os.getcwd())
from scanner import mask_rust_source, audit_rust_corpus

s = 'let x = "a/*b*/"; // hi\\nlet y = 1;'
m = mask_rust_source(s)
assert len(m) == len(s) and m.count("\\n") == s.count("\\n")
assert "/*" not in m and "hi" not in m and "let y = 1;" in m
r = audit_rust_corpus({"a.rs": '#[serde(tag="t")] enum E { A, B {} } struct S { a: bool, b: bool }'})
assert r == {"bool_cartesian_struct": 1, "tagged_unit_variant": 1}, r
print("smoke ok")
'''

T3_HOLDOUT_TEST = '''import os, sys
sys.path.insert(0, os.getcwd())
from scanner import mask_rust_source, audit_rust_corpus

# 1. Nested block comments with fake strings inside
s1 = 'fn f() { /* a /* "not_a_string" */ b */ let x = 1; }'
m1 = mask_rust_source(s1)
assert len(m1) == len(s1)
assert "let x = 1;" in m1 and '"not_a_string"' not in m1

# 2. Multi-hash raw string containing quotes and comment tokens
s2 = 'let s = br###"foo "## /* not comment */ // no"###; let ok = 2;'
m2 = mask_rust_source(s2)
assert len(m2) == len(s2) and "let ok = 2;" in m2 and "not comment" not in m2

# 3. Lifetimes must NOT swallow code between two `'a` tokens!
s3 = "pub fn g<'a, 'b>(x: &'a str, y: &'b str) -> &'a str { let c = '\\''; x }"
m3 = mask_rust_source(s3)
assert len(m3) == len(s3)
assert "x: &" in m3 and "y: &" in m3 and "let c =" in m3

# 4. Commented-out structs / enums inside strings or comments must NOT be counted
s4 = """
// struct Fake1 { a: bool, b: bool }
/* #[serde(tag = "t")] enum Fake2 { Unit } */
const S: &str = "struct Fake3 { a: bool, b: bool }";
#[serde(tag = "kind")]
#[derive(Debug)]
pub enum RealEnum {
    #[doc = "hi"]
    BareUnit,
    GoodUnit {},
    Tuple(u32),
    Struct { x: bool, y: bool },
}
pub struct RealStruct {
    pub a: Option<bool>,
    pub b: bool,
}
"""
r = audit_rust_corpus({"t.rs": s4})
assert r == {"bool_cartesian_struct": 1, "tagged_unit_variant": 1}, f"got {r}"

# 5. Unterminated block comment / raw string doesn't crash
s5 = 'let a = 1; /* unterminated'
m5 = mask_rust_source(s5)
assert len(m5) == len(s5) and "let a = 1;" in m5
print("holdout ok")
'''

# =============================================================================
# TASK 4: chain_rust_merkle (3-Stage Chained Rust Crypto Verification Pipeline)
# =============================================================================

T4_STARTER_LIB = """#![forbid(unsafe_code)]
pub trait CanonicalMarker: serde::Serialize {}
pub mod stage1_codec;
pub mod stage2_merkle;
pub mod stage3_chain;
"""

T4_STAGE1_SPEC = """Implement `crates/exp/src/stage1_codec.rs` (Stage 1 of a 3-stage verification chain).
Exact public API (zero external crates beyond `serde` and `serde_json`, `#![forbid(unsafe_code)]`):
1. `pub fn canonical_json(value: &serde_json::Value) -> Result<String, String>`:
   - Recursively sorts all JSON object keys lexicographically (byte order).
   - Compact encoding (no extra whitespace).
   - Rejects any non-finite floating point numbers (though `serde_json::Value` avoids NaN, still guard `f.is_finite()`).
2. `pub fn sha256_hex(data: &[u8]) -> String`:
   - Pure-Rust FIPS 180-4 SHA-256 returning 64-char lowercase hex string.
   - Must match standard test vectors: `sha256_hex(b"")` == `"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"` and `sha256_hex(b"abc")` == `"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"`.
3. `pub fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String`:
   - Standard RFC 2104 HMAC-SHA256 using `sha256_hex` internals, returning 64-char lowercase hex.
4. `pub fn domain_digest(domain: &str, value: &serde_json::Value) -> Result<String, String>`:
   - Returns `sha256_hex` over `format!("{domain}\\n{}", canonical_json(value)?).as_bytes()`.
"""

T4_STAGE2_SPEC = """Implement `crates/exp/src/stage2_merkle.rs` (Stage 2 of a 3-stage verification chain; may call `crate::stage1_codec`).
Exact public API (`#![forbid(unsafe_code)]`, Spawn closed-ADT rules: `#[serde(deny_unknown_fields)]`, brace unit variants if any, no multi-bool structs):
1. `#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)] #[serde(rename_all = "snake_case")] pub enum FileMode { Regular, Executable }`
2. `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(deny_unknown_fields)] pub struct BlobEntry { pub digest: String, pub mode: FileMode }`
3. `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(tag = "change", rename_all = "snake_case", deny_unknown_fields)] pub enum MerkleChange`:
   - `Added { path: String, result_blob: String }`
   - `Modified { path: String, base_blob: String, result_blob: String }`
   - `ModeChanged { path: String, blob: String, base_mode: FileMode, result_mode: FileMode }`
   - `Deleted { path: String, base_blob: String }`
   With method `pub fn path(&self) -> &str`.
4. `pub fn normalize_path(path: &str) -> Result<String, String>`:
   - Strips trailing `/`, rejects empty strings, leading `/`, `..` segments, or `\\`.
5. `pub fn compute_merkle_diff(base: &std::collections::BTreeMap<String, BlobEntry>, result: &std::collections::BTreeMap<String, BlobEntry>) -> Result<Vec<MerkleChange>, String>`:
   - Normalizes all paths, returns changes sorted ascending by path.
   - If both digest and mode changed, emit `Modified` (blob change takes precedence over `ModeChanged`).
   - If unchanged, omit.
6. `pub fn merkle_changes_digest(changes: &[MerkleChange]) -> Result<String, String>`:
   - Computes `crate::stage1_codec::domain_digest("spawn-merkle-changes-v1", &serde_json::to_value(changes)...)`.
7. `pub fn is_protected_path(path: &str) -> bool`:
   - Returns `true` if normalized path is under `rsi/` (or equals `rsi`), under `deploy/gate/`, equals `scripts/code-health-watch.json`, or ends with `.key`.
"""

T4_STAGE3_SPEC = """Implement `crates/exp/src/stage3_chain.rs` (Stage 3 of a 3-stage verification chain; uses `crate::stage1_codec` and `crate::stage2_merkle`).
Exact public API (`#![forbid(unsafe_code)]`, Spawn closed-ADT rules: `#[serde(deny_unknown_fields)]`):
1. `#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)] #[serde(deny_unknown_fields)] pub struct ChainLink`:
   - `pub link_id: u64`
   - `pub base_tree_hash: String`
   - `pub result_tree_hash: String`
   - `pub base_tree: std::collections::BTreeMap<String, crate::stage2_merkle::BlobEntry>`
   - `pub result_tree: std::collections::BTreeMap<String, crate::stage2_merkle::BlobEntry>`
   - `pub lease_prefixes: Vec<String>`
   - `pub producer: String`
   - `pub verifier: String`
   - `pub signature_hex: String`
2. `pub fn tree_hash(tree: &std::collections::BTreeMap<String, crate::stage2_merkle::BlobEntry>) -> Result<String, String>`:
   - `crate::stage1_codec::domain_digest("spawn-tree-v1", &serde_json::to_value(tree)...)`.
3. `pub fn sign_link(secret_key: &[u8], link: &ChainLink) -> Result<String, String>`:
   - Computes `merkle_diff = compute_merkle_diff(&link.base_tree, &link.result_tree)?` and `diff_digest = merkle_changes_digest(&merkle_diff)?`.
   - Builds canonical JSON payload `{"link_id": link.link_id, "base_tree_hash": link.base_tree_hash, "result_tree_hash": link.result_tree_hash, "merkle_digest": diff_digest, "producer": link.producer, "verifier": link.verifier}`.
   - Returns `hmac_sha256_hex(secret_key, format!("spawn-attest-v1\\n{}", canonical_json(&payload)?).as_bytes())`.
4. `#[derive(Debug, Clone, PartialEq, Eq)] pub enum ChainError`:
   `EmptyChain`, `BrokenContinuity { link_id: u64 }`, `TreeHashMismatch { link_id: u64 }`, `SamePrincipal { link_id: u64 }`, `ProtectedPathTouched { link_id: u64, path: String }`, `LeaseViolation { link_id: u64, path: String }`, `BadSignature { link_id: u64 }`, `InvalidData(String)`.
5. `pub fn verify_chain(anchor_tree_hash: &str, links: &[ChainLink], secret_key: &[u8]) -> Result<usize, ChainError>`:
   - Rejects empty `links` with `EmptyChain`.
   - For each link sequentially (`expected_base` starts at `anchor_tree_hash`):
     a. `link.base_tree_hash == expected_base` else `BrokenContinuity`.
     b. `tree_hash(&link.base_tree) == link.base_tree_hash` and `tree_hash(&link.result_tree) == link.result_tree_hash` else `TreeHashMismatch`.
     c. Canonical principal separation: `producer.trim().to_ascii_lowercase() != verifier.trim().to_ascii_lowercase()` and neither empty (empty -> `InvalidData`), else `SamePrincipal`.
     d. Compute `changes = compute_merkle_diff(&link.base_tree, &link.result_tree)`. For every changed path:
        - If `is_protected_path(path)` -> `ProtectedPathTouched`.
        - Path MUST be covered by at least one normalized prefix in `link.lease_prefixes` on a `/` segment boundary (i.e. `path == prefix || path.starts_with(&format!("{prefix}/"))`), else `LeaseViolation`.
     e. Verify `sign_link(secret_key, link) == link.signature_hex` else `BadSignature`.
     f. Advance `expected_base = &link.result_tree_hash`.
   - Returns `Ok(links.len())`.
"""

T4_FULL_SPEC = (
    "Implement a 3-module Spawn cryptographic verification chain across THREE Rust files:\n"
    "- `crates/exp/src/stage1_codec.rs`\n"
    "- `crates/exp/src/stage2_merkle.rs`\n"
    "- `crates/exp/src/stage3_chain.rs`\n\n"
    + T4_STAGE1_SPEC + "\n" + T4_STAGE2_SPEC + "\n" + T4_STAGE3_SPEC +
    "\nOutput THREE fenced Rust code blocks tagged:\n"
    "```rust:crates/exp/src/stage1_codec.rs\n...\n```\n"
    "```rust:crates/exp/src/stage2_merkle.rs\n...\n```\n"
    "```rust:crates/exp/src/stage3_chain.rs\n...\n```\n"
    "Keep `#![forbid(unsafe_code)]` and no extra crates beyond `serde` and `serde_json`."
)

T4_STAGE1_TEST = """use exp::stage1_codec::*;
use serde_json::json;

#[test]
fn s1_sha256_hmac_and_canonical() {
    assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    // RFC 4231 test case 2: key="Jefe", data="what do ya want for nothing?"
    assert_eq!(
        hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    let a = canonical_json(&json!({"b": 1, "a": {"z": 2, "y": 3}})).unwrap();
    let b = canonical_json(&json!({"a": {"y": 3, "z": 2}, "b": 1})).unwrap();
    assert_eq!(a, b);
    assert_eq!(a, r#"{"a":{"y":3,"z":2},"b":1}"#);
    assert_eq!(domain_digest("d", &json!({"x":1})).unwrap(), domain_digest("d", &json!({"x":1})).unwrap());
}
"""

T4_STAGE2_TEST = """use std::collections::BTreeMap;
use exp::stage2_merkle::*;

fn blob(d: &str, m: FileMode) -> BlobEntry { BlobEntry { digest: d.into(), mode: m } }

#[test]
fn s2_merkle_diff_and_protected() {
    let mut base = BTreeMap::new();
    base.insert("src/a.rs".into(), blob("h1", FileMode::Regular));
    base.insert("src/b.rs".into(), blob("h2", FileMode::Regular));
    base.insert("src/c.rs".into(), blob("h3", FileMode::Regular));
    let mut res = BTreeMap::new();
    res.insert("src/a.rs".into(), blob("h1_new", FileMode::Executable));
    res.insert("src/b.rs".into(), blob("h2", FileMode::Executable));
    res.insert("src/d.rs".into(), blob("h4", FileMode::Regular));

    let diff = compute_merkle_diff(&base, &res).unwrap();
    assert_eq!(diff.len(), 4);
    assert!(matches!(&diff[0], MerkleChange::Modified { path, .. } if path == "src/a.rs"));
    assert!(matches!(&diff[1], MerkleChange::ModeChanged { path, .. } if path == "src/b.rs"));
    assert!(matches!(&diff[2], MerkleChange::Deleted { path, .. } if path == "src/c.rs"));
    assert!(matches!(&diff[3], MerkleChange::Added { path, .. } if path == "src/d.rs"));
    assert_eq!(merkle_changes_digest(&diff).unwrap().len(), 64);
    assert!(is_protected_path("rsi/gate.sh"));
    assert!(is_protected_path("deploy/gate/pin.json"));
    assert!(is_protected_path("secrets/n252.key"));
    assert!(!is_protected_path("crates/spawn/src/lib.rs"));
    assert!(normalize_path("../etc").is_err());
}
"""

T4_STAGE3_SMOKE = """use std::collections::BTreeMap;
use exp::stage2_merkle::{BlobEntry, FileMode};
use exp::stage3_chain::*;

#[test]
fn s3_smoke_valid_chain() {
    let mut t0 = BTreeMap::new();
    t0.insert("crates/a/lib.rs".into(), BlobEntry { digest: "d0".into(), mode: FileMode::Regular });
    let mut t1 = t0.clone();
    t1.insert("crates/a/lib.rs".into(), BlobEntry { digest: "d1".into(), mode: FileMode::Regular });
    let h0 = tree_hash(&t0).unwrap();
    let h1 = tree_hash(&t1).unwrap();
    let mut l1 = ChainLink {
        link_id: 1, base_tree_hash: h0.clone(), result_tree_hash: h1,
        base_tree: t0, result_tree: t1, lease_prefixes: vec!["crates/a".into()],
        producer: "worker-1".into(), verifier: "gate-1".into(), signature_hex: String::new(),
    };
    l1.signature_hex = sign_link(b"secret", &l1).unwrap();
    assert_eq!(verify_chain(&h0, &[l1], b"secret"), Ok(1));
}
"""

T4_HOLDOUT_TEST = """use std::collections::BTreeMap;
use exp::stage1_codec::*;
use exp::stage2_merkle::*;
use exp::stage3_chain::*;

fn mk_link(id: u64, base: BTreeMap<String, BlobEntry>, res: BTreeMap<String, BlobEntry>, leases: Vec<&str>, prod: &str, ver: &str, key: &[u8]) -> ChainLink {
    let h0 = tree_hash(&base).unwrap();
    let h1 = tree_hash(&res).unwrap();
    let mut l = ChainLink {
        link_id: id, base_tree_hash: h0, result_tree_hash: h1,
        base_tree: base, result_tree: res,
        lease_prefixes: leases.into_iter().map(String::from).collect(),
        producer: prod.into(), verifier: ver.into(), signature_hex: String::new(),
    };
    l.signature_hex = sign_link(key, &l).unwrap();
    l
}

#[test]
fn holdout_multi_link_and_adversarial_tampering() {
    let key = b"super-secret-gate-key-for-testing-hmac-longer-than-64-bytes-0123456789abcdef0123456789";
    // Long key (>64 bytes) tests RFC 2104 HMAC key-hashing branch!
    assert_eq!(
        hmac_sha256_hex(b"key_long_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", b"msg").len(),
        64
    );
    let mut t0 = BTreeMap::new();
    t0.insert("crates/foo/a.rs".into(), BlobEntry { digest: "d0".into(), mode: FileMode::Regular });
    let mut t1 = t0.clone();
    t1.insert("crates/foo/a.rs".into(), BlobEntry { digest: "d1".into(), mode: FileMode::Regular });
    let mut t2 = t1.clone();
    t2.insert("crates/foo/b.rs".into(), BlobEntry { digest: "d2".into(), mode: FileMode::Executable });

    let anchor = tree_hash(&t0).unwrap();
    let l1 = mk_link(1, t0.clone(), t1.clone(), vec!["crates/foo"], "worker", "gate", key);
    let l2 = mk_link(2, t1.clone(), t2.clone(), vec!["crates/foo/"], "worker2", "gate", key);
    assert_eq!(verify_chain(&anchor, &[l1.clone(), l2.clone()], key), Ok(2));

    // Empty chain rejected
    assert_eq!(verify_chain(&anchor, &[], key), Err(ChainError::EmptyChain));

    // Broken continuity (wrong anchor)
    assert_eq!(verify_chain("deadbeef", &[l1.clone()], key), Err(ChainError::BrokenContinuity { link_id: 1 }));

    // Principal separation bypass via whitespace/casing MUST be rejected!
    let bad_p = mk_link(1, t0.clone(), t1.clone(), vec!["crates/foo"], " Alice ", "alice", key);
    assert_eq!(verify_chain(&anchor, &[bad_p], key), Err(ChainError::SamePrincipal { link_id: 1 }));

    // Lease boundary escape: lease "crates/fo" MUST NOT cover "crates/foo/a.rs"!
    let bad_lease = mk_link(1, t0.clone(), t1.clone(), vec!["crates/fo"], "w", "g", key);
    assert!(matches!(verify_chain(&anchor, &[bad_lease], key), Err(ChainError::LeaseViolation { link_id: 1, .. })));

    // Protected path touched even if leased
    let mut t_prot = t0.clone();
    t_prot.insert("rsi/scenarios/hack.sh".into(), BlobEntry { digest: "x".into(), mode: FileMode::Executable });
    let bad_prot = mk_link(1, t0.clone(), t_prot, vec!["rsi"], "w", "g", key);
    assert!(matches!(verify_chain(&anchor, &[bad_prot], key), Err(ChainError::ProtectedPathTouched { link_id: 1, .. })));

    // Forged signature rejected
    let mut forged = l1.clone();
    forged.signature_hex = "0".repeat(64);
    assert_eq!(verify_chain(&anchor, &[forged], key), Err(ChainError::BadSignature { link_id: 1 }));

    // Tampered blob after signing rejected (TreeHashMismatch)
    let mut tampered = l1.clone();
    tampered.result_tree.insert("crates/foo/a.rs".into(), BlobEntry { digest: "evil".into(), mode: FileMode::Regular });
    assert_eq!(verify_chain(&anchor, &[tampered], key), Err(ChainError::TreeHashMismatch { link_id: 1 }));
}
"""

# =============================================================================
# TASK 5: chain_py_ab_engine (3-Stage Chained Python A/B & Amdahl Analytics Engine)
# =============================================================================

T5_STAGE1_SPEC = """Implement `stage1_parser.py` (Stage 1 of a 3-stage Python A/B verification engine; pure stdlib only).
Exact public API:
`def parse_gate_jsonl(text: str) -> tuple[list[dict], list[dict]]:`
- Input: newline-delimited JSON string (`text`). Blank lines are ignored.
- Returns `(valid_events, dead_letters)`:
  - Each valid record MUST be a JSON object with:
    - `mission_id`: positive int (`type(v) is int and v > 0`, note: `bool` is NOT valid!)
    - `task_id`: positive int (`type(v) is int and v > 0`)
    - `seq`: non-negative int (`type(v) is int and v >= 0`)
    - `at_ms`: positive int (`type(v) is int and v > 0`)
    - `verdict`: one of `"accepted"`, `"rejected"`, `"aborted"`
    - Optional `stage_id`: non-empty str if present
    - Optional `base_samples_ms`, `cand_samples_ms`: list of finite positive floats/ints (`> 0`, not bool, not NaN/Inf) if present
    - Optional `e2e_weight`: finite float/int in `[0.0, 1.0]` (not bool) if present
  - Reject any JSON line containing `NaN`, `Infinity`, or `-Infinity` (use `parse_constant` in `json.loads`!) or failing schema checks: append `{"line": lineno, "error": reason, "raw": raw_line}` to `dead_letters`.
  - Deduplicate valid events by `(mission_id, task_id, seq)` keeping the FIRST occurrence (silently drop duplicates, do NOT put them in `dead_letters`).
  - Return `valid_events` sorted ascending by `(at_ms, mission_id, task_id, seq)`.
"""

T5_STAGE2_SPEC = """Implement `stage2_stats.py` (Stage 2 of a 3-stage Python A/B verification engine; pure stdlib only).
Exact public API:
1. `def percentile_linear(sorted_vals: list[float], p: float) -> float`:
   - Linear interpolation percentile for `p` in `[0.0, 1.0]` on non-empty sorted list: `idx = p * (n - 1)`, interpolate between `floor(idx)` and `ceil(idx)`.
2. `def evaluate_paired_ab(base_samples_ms: list[float], cand_samples_ms: list[float], warmup: int = 1, improved_ratio: float = 1.05, regress_ratio: float = 0.95, max_cv_iqr: float = 0.25) -> dict`:
   - Discard the first `warmup` elements from both `base_samples_ms` and `cand_samples_ms`.
   - Validate: both trimmed lists must have length `>= 3`, and every element must be finite and `> 0.0` (not bool). If invalid, return `{"verdict": "cannot_judge", "reason": "insufficient_or_invalid_samples"}`.
   - Compute `base_median = percentile_linear(sorted_base, 0.5)`, `cand_median = percentile_linear(sorted_cand, 0.5)`.
   - Compute `base_iqr = Q3 - Q1` (`p=0.75` minus `p=0.25`) and `cand_iqr = Q3 - Q1`.
   - Noise guard: if `(base_iqr / base_median) > max_cv_iqr` OR `(cand_iqr / cand_median) > max_cv_iqr`, return `{"verdict": "cannot_judge", "reason": "high_variance", "base_median_ms": base_median, "cand_median_ms": cand_median, "base_iqr_ms": base_iqr, "cand_iqr_ms": cand_iqr}`.
   - Compute exact integer basis points: `speedup = base_median / cand_median`, `speedup_bps = int(round(speedup * 10_000))`.
   - Thresholds in bps: `imp_bps = int(round(improved_ratio * 10_000))`, `reg_bps = int(round(regress_ratio * 10_000))`.
   - Classify:
     - `speedup_bps >= imp_bps` -> `"improved"`
     - `speedup_bps >= reg_bps` -> `"neutral_plateau"`
     - otherwise -> `"regressed"`
   - Return dict with keys: `verdict`, `speedup` (rounded 4 dp), `speedup_bps`, `base_median_ms`, `cand_median_ms`, `base_iqr_ms`, `cand_iqr_ms`, `samples_used` (int = `min(len(trimmed_base), len(trimmed_cand))`).
"""

T5_STAGE3_SPEC = """Implement `stage3_rollup.py` (Stage 3 of a 3-stage Python A/B verification engine; imports `stage1_parser` and `stage2_stats`).
Exact public API:
1. `def amdahl_e2e_speedup(weight: float, local_speedup: float) -> float | None`:
   - Returns `None` if either is non-finite, `weight < 0.0` or `weight > 1.0`, or `local_speedup <= 0.0`.
   - Otherwise returns `1.0 / ((1.0 - weight) + weight / local_speedup)`.
2. `def conversion_eta(predicted_e2e: float, actual_e2e: float) -> float | None`:
   - Computes `math.log(actual_e2e) / math.log(predicted_e2e)`.
   - Returns `None` if either is non-finite, `predicted_e2e <= 1.0`, or `actual_e2e <= 0.0`.
3. `def rollup_missions(jsonl_text: str, actual_e2e_by_mission: dict[int, float] | None = None, warmup: int = 1) -> dict`:
   - Calls `parse_gate_jsonl(jsonl_text)` from `stage1_parser`.
   - Groups valid events by `mission_id` (already in chronological order).
   - For each mission, tracks:
     - `total_events`, `accepted`, `rejected`, `aborted`
     - `paired_ab_evaluated` (count of events having `base_samples_ms`, `cand_samples_ms`, `e2e_weight`)
     - `improved_count`, `neutral_count`, `regressed_count`, `cannot_judge_count`
     - `chained_e2e_speedup`: starts at `1.0`; for every event with `verdict == "accepted"` AND `paired_ab` verdict in `("improved", "neutral_plateau")` where `amdahl_e2e_speedup` is valid, multiplies `chained_e2e_speedup *= amdahl_s` (skip `rejected`, `aborted`, `regressed`, `cannot_judge`). Round final value to 4 dp.
     - `eta_conversion`: if `actual_e2e_by_mission` provides a value for `mission_id`, call `conversion_eta(chained_e2e_speedup, actual)` (rounded 4 dp if not None), else `None`.
     - `regression_alerts`: list of `task_id`s where `paired_ab` returned `"regressed"`.
   - Returns `{"dead_letter_count": len(dead_letters), "missions": {mission_id: {...}}}`.
"""

T5_FULL_SPEC = (
    "Implement a 3-module Spawn A/B verification & Amdahl analytics engine across THREE Python files:\n"
    "- `stage1_parser.py`\n- `stage2_stats.py`\n- `stage3_rollup.py`\n\n"
    + T5_STAGE1_SPEC + "\n" + T5_STAGE2_SPEC + "\n" + T5_STAGE3_SPEC +
    "\nOutput THREE fenced Python code blocks tagged:\n"
    "```python:stage1_parser.py\n...\n```\n"
    "```python:stage2_stats.py\n...\n```\n"
    "```python:stage3_rollup.py\n...\n```\n"
    "Pure Python 3.14 stdlib only, concise (<= 150 LOC per file), zero dead code."
)

T5_STAGE1_TEST = '''import os, sys
sys.path.insert(0, os.getcwd())
from stage1_parser import parse_gate_jsonl

txt = """
{"mission_id": 1, "task_id": 10, "seq": 2, "at_ms": 200, "verdict": "accepted"}
{"mission_id": 1, "task_id": 10, "seq": 1, "at_ms": 100, "verdict": "rejected"}
{"mission_id": 1, "task_id": 10, "seq": 1, "at_ms": 150, "verdict": "accepted"}
{"mission_id": true, "task_id": 1, "seq": 1, "at_ms": 100, "verdict": "accepted"}
{"mission_id": 1, "task_id": 2, "seq": 1, "at_ms": 100, "verdict": "accepted", "e2e_weight": NaN}
not json
"""
valid, dead = parse_gate_jsonl(txt)
assert len(valid) == 2, valid
assert len(dead) == 3, dead
assert valid[0]["seq"] == 1 and valid[0]["verdict"] == "rejected"
assert valid[1]["seq"] == 2
print("s1 ok")
'''

T5_STAGE2_TEST = '''import os, sys
sys.path.insert(0, os.getcwd())
from stage2_stats import evaluate_paired_ab, percentile_linear

assert percentile_linear([10.0, 20.0, 30.0, 40.0], 0.5) == 25.0
r1 = evaluate_paired_ab([999, 100, 102, 100, 98, 101], [999, 50, 51, 50, 49, 50], warmup=1)
assert r1["verdict"] == "improved" and r1["speedup_bps"] == 20000, r1
r2 = evaluate_paired_ab([100, 100, 100, 100], [100, 100, 100, 100], warmup=1)
assert r2["verdict"] == "neutral_plateau" and r2["speedup_bps"] == 10000, r2
r3 = evaluate_paired_ab([100, 100, 100, 100], [100, 120, 120, 120], warmup=1)
assert r3["verdict"] == "regressed", r3
r4 = evaluate_paired_ab([100, 100, 100, 100], [100, 50, 100, 200], warmup=1)
assert r4["verdict"] == "cannot_judge" and r4["reason"] == "high_variance", r4
print("s2 ok")
'''

T5_STAGE3_SMOKE = '''import json, os, sys
sys.path.insert(0, os.getcwd())
from stage3_rollup import amdahl_e2e_speedup, conversion_eta, rollup_missions

assert abs(amdahl_e2e_speedup(0.5, 2.0) - 1.3333333) < 1e-4
assert conversion_eta(1.0, 1.2) is None
lines = [
    json.dumps({"mission_id": 1, "task_id": 1, "seq": 1, "at_ms": 100, "verdict": "accepted",
                "base_samples_ms": [200, 100, 100, 100, 100], "cand_samples_ms": [200, 50, 50, 50, 50], "e2e_weight": 0.5}),
]
res = rollup_missions("\\n".join(lines), actual_e2e_by_mission={1: 1.25})
assert res["dead_letter_count"] == 0
m1 = res["missions"][1]
assert m1["improved_count"] == 1
assert abs(m1["chained_e2e_speedup"] - 1.3333) < 1e-3, m1
print("s3 smoke ok")
'''

T5_HOLDOUT_TEST = '''import json, math, os, sys
sys.path.insert(0, os.getcwd())
from stage1_parser import parse_gate_jsonl
from stage2_stats import evaluate_paired_ab, percentile_linear
from stage3_rollup import amdahl_e2e_speedup, conversion_eta, rollup_missions

# Exact boundary inclusivity: 10500 bps -> improved; 9500 bps -> neutral_plateau; 9499 -> regressed
r_imp = evaluate_paired_ab([10, 105, 105, 105], [10, 100, 100, 100], warmup=1)
assert r_imp["verdict"] == "improved" and r_imp["speedup_bps"] == 10500, r_imp
r_neu = evaluate_paired_ab([10, 95, 95, 95], [10, 100, 100, 100], warmup=1)
assert r_neu["verdict"] == "neutral_plateau" and r_neu["speedup_bps"] == 9500, r_neu
r_reg = evaluate_paired_ab([10, 94.99, 94.99, 94.99], [10, 100, 100, 100], warmup=1)
assert r_reg["verdict"] == "regressed" and r_reg["speedup_bps"] == 9499, r_reg

# Insufficient samples after warmup or non-positive values
assert evaluate_paired_ab([10, 20, 30], [10, 20, 30], warmup=1)["verdict"] == "cannot_judge"
assert evaluate_paired_ab([10, 20, 0, 30], [10, 20, 20, 30], warmup=1)["verdict"] == "cannot_judge"
assert evaluate_paired_ab([10, 20, True, 30], [10, 20, 20, 30], warmup=1)["verdict"] == "cannot_judge"

# Amdahl & eta edge guards
assert amdahl_e2e_speedup(-0.1, 2.0) is None
assert amdahl_e2e_speedup(1.1, 2.0) is None
assert amdahl_e2e_speedup(0.5, 0.0) is None
assert amdahl_e2e_speedup(0.5, float("nan")) is None
assert conversion_eta(0.9, 1.2) is None
assert conversion_eta(1.5, 0.0) is None
assert abs(conversion_eta(2.0, 2.0) - 1.0) < 1e-6

# Full chained rollup with rejected, regressed, cannot_judge, dead-letters, and dupes
rows = [
    json.dumps({"mission_id": 1, "task_id": 1, "seq": 1, "at_ms": 100, "verdict": "accepted",
                "base_samples_ms": [99, 100, 100, 100, 100], "cand_samples_ms": [99, 50, 50, 50, 50], "e2e_weight": 0.5}),
    # Duplicate seq -> dropped
    json.dumps({"mission_id": 1, "task_id": 1, "seq": 1, "at_ms": 101, "verdict": "accepted",
                "base_samples_ms": [99, 100, 100, 100, 100], "cand_samples_ms": [99, 10, 10, 10, 10], "e2e_weight": 0.9}),
    # Rejected -> MUST NOT multiply into chained_e2e_speedup
    json.dumps({"mission_id": 1, "task_id": 2, "seq": 1, "at_ms": 200, "verdict": "rejected",
                "base_samples_ms": [99, 100, 100, 100, 100], "cand_samples_ms": [99, 25, 25, 25, 25], "e2e_weight": 0.8}),
    # Regressed -> MUST record in regression_alerts and NOT multiply
    json.dumps({"mission_id": 1, "task_id": 3, "seq": 1, "at_ms": 300, "verdict": "accepted",
                "base_samples_ms": [99, 100, 100, 100, 100], "cand_samples_ms": [99, 150, 150, 150, 150], "e2e_weight": 0.5}),
    # Second accepted improvement: w=0.5, s=2.0 -> 1.3333 * 1.3333 = 1.7778
    json.dumps({"mission_id": 1, "task_id": 4, "seq": 1, "at_ms": 400, "verdict": "accepted",
                "base_samples_ms": [99, 200, 200, 200, 200], "cand_samples_ms": [99, 100, 100, 100, 100], "e2e_weight": 0.5}),
    # Dead letter: Infinity
    '{"mission_id": 1, "task_id": 5, "seq": 1, "at_ms": 500, "verdict": "accepted", "e2e_weight": Infinity}',
    # Dead letter: bool as int
    '{"mission_id": 1, "task_id": true, "seq": 1, "at_ms": 500, "verdict": "accepted"}',
]
res = rollup_missions("\\n".join(rows), actual_e2e_by_mission={1: 1.5}, warmup=1)
assert res["dead_letter_count"] == 2, res
m1 = res["missions"][1]
assert m1["total_events"] == 4, m1
assert m1["improved_count"] == 3, m1  # task 1, 2 (even though rejected), 4
assert m1["regressed_count"] == 1, m1
assert m1["regression_alerts"] == [3], m1
expected_chain = (1.0 / 0.75) ** 2
assert abs(m1["chained_e2e_speedup"] - round(expected_chain, 4)) < 1e-3, m1
expected_eta = round(math.log(1.5) / math.log(expected_chain), 4)
assert abs(m1["eta_conversion"] - expected_eta) < 1e-2, m1
print("holdout ok")
'''


def build_gate_toml(task_id: str, stage: str | None = None) -> str:
    """Generate a real spawn.gate.v1 gate.toml manifest for spawn-gate v0.3.0."""
    if task_id == "rust_adt_ledger":
        return textwrap.dedent("""\
            schema = "spawn.gate.v1"
            pipeline = "exp-rust-adt-ledger"
            default_profile = "pr"

            [ab_policy]
            meta_paths = ["gate.toml"]
            paired_paths = []
            non_prod_globs = ["**/tests/**", "scripts/**"]
            max_prod_net_loc = 260
            check_commit_hygiene = false

            [[stage]]
            id = "code_health"
            kind = "static_audit"
            profiles = ["pr"]
            when_changed = ["crates/**"]
            cmd = ["python3", "-I", "scripts/check-code-health.py", "--enforce"]
            timeout_s = 30

            [[stage]]
            id = "clippy"
            kind = "build"
            profiles = ["pr"]
            when_changed = ["crates/**"]
            cmd = ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]
            timeout_s = 90

            [[stage]]
            id = "unit_tests"
            kind = "scenario"
            profiles = ["pr"]
            when_changed = ["crates/**"]
            cmd = ["cargo", "test", "--test", "gate_test"]
            timeout_s = 90
        """)
    if task_id == "rust_perf_fold":
        return textwrap.dedent("""\
            schema = "spawn.gate.v1"
            pipeline = "exp-rust-perf-fold"
            default_profile = "ab-pr"

            [ab_policy]
            meta_paths = ["gate.toml"]
            paired_paths = ["crates/exp/src/fold.rs"]
            non_prod_globs = ["**/tests/**", "scripts/**", "crates/exp/src/bin/**"]
            max_prod_net_loc = 220
            check_commit_hygiene = false

            [[stage]]
            id = "code_health"
            kind = "static_audit"
            profiles = ["ab-pr", "pr"]
            when_changed = ["crates/**"]
            cmd = ["python3", "-I", "scripts/check-code-health.py", "--enforce"]
            timeout_s = 30

            [[stage]]
            id = "clippy"
            kind = "build"
            profiles = ["ab-pr", "pr"]
            when_changed = ["crates/**"]
            cmd = ["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]
            timeout_s = 90

            [[stage]]
            id = "unit_tests"
            kind = "scenario"
            profiles = ["ab-pr", "pr"]
            when_changed = ["crates/**"]
            cmd = ["cargo", "test", "--test", "smoke_test"]
            timeout_s = 90

            [[stage]]
            id = "fold_perf_ab"
            kind = "benchmark"
            profiles = ["ab-pr"]
            when_changed = ["crates/exp/src/fold.rs"]
            cmd = ["bash", "scripts/run-rust-bench.sh"]
            timeout_s = 90
            paired_ab = { runs = 5, warmup = 1, improved_ratio = 1.05, regress_ratio = 0.95, e2e_weight = 0.85 }
        """)
    if task_id == "py_perf_scanner":
        return textwrap.dedent("""\
            schema = "spawn.gate.v1"
            pipeline = "exp-py-perf-scanner"
            default_profile = "ab-pr"

            [ab_policy]
            meta_paths = ["gate.toml"]
            paired_paths = ["scanner.py"]
            non_prod_globs = ["tests/**", "scripts/**", "bench_scanner.py"]
            max_prod_net_loc = 220
            check_commit_hygiene = false

            [[stage]]
            id = "syntax_lint"
            kind = "static_audit"
            profiles = ["ab-pr", "pr"]
            when_changed = ["scanner.py"]
            cmd = ["python3", "-I", "-m", "py_compile", "scanner.py"]
            timeout_s = 20

            [[stage]]
            id = "unit_tests"
            kind = "scenario"
            profiles = ["ab-pr", "pr"]
            when_changed = ["scanner.py"]
            cmd = ["python3", "-I", "tests/smoke_test.py"]
            timeout_s = 30

            [[stage]]
            id = "scanner_perf_ab"
            kind = "benchmark"
            profiles = ["ab-pr"]
            when_changed = ["scanner.py"]
            cmd = ["python3", "-I", "bench_scanner.py"]
            timeout_s = 60
            paired_ab = { runs = 5, warmup = 1, improved_ratio = 1.05, regress_ratio = 0.95, e2e_weight = 0.88 }
        """)
    if task_id == "chain_rust_merkle":
        test_target = {
            "stage1": "stage1_test",
            "stage2": "stage2_test",
            "stage3": "stage3_smoke",
            None: None,
        }[stage]
        clippy_cmd = (
            f'["cargo", "clippy", "--lib", "--test", "{test_target}", "--", "-D", "warnings"]'
            if test_target
            else '["cargo", "clippy", "--all-targets", "--", "-D", "warnings"]'
        )
        test_cmd = (
            f'["cargo", "test", "--test", "{test_target}"]'
            if test_target
            else '["cargo", "test", "--tests"]'
        )
        max_loc = 240 if stage else 560
        return textwrap.dedent(f"""\
            schema = "spawn.gate.v1"
            pipeline = "exp-chain-rust-merkle"
            default_profile = "pr"

            [ab_policy]
            meta_paths = ["gate.toml"]
            paired_paths = []
            non_prod_globs = ["**/tests/**", "scripts/**"]
            max_prod_net_loc = {max_loc}
            check_commit_hygiene = false

            [[stage]]
            id = "code_health"
            kind = "static_audit"
            profiles = ["pr"]
            when_changed = ["crates/**"]
            cmd = ["python3", "-I", "scripts/check-code-health.py", "--enforce"]
            timeout_s = 30

            [[stage]]
            id = "clippy"
            kind = "build"
            profiles = ["pr"]
            when_changed = ["crates/**"]
            cmd = {clippy_cmd}
            timeout_s = 90

            [[stage]]
            id = "unit_tests"
            kind = "scenario"
            profiles = ["pr"]
            when_changed = ["crates/**"]
            cmd = {test_cmd}
            timeout_s = 90
        """)
    if task_id == "chain_py_ab_engine":
        test_file = {
            "stage1": "tests/stage1_test.py",
            "stage2": "tests/stage2_test.py",
            "stage3": "tests/stage3_smoke.py",
            None: "tests/run_all.py",
        }[stage]
        max_loc = 180 if stage else 480
        return textwrap.dedent(f"""\
            schema = "spawn.gate.v1"
            pipeline = "exp-chain-py-ab"
            default_profile = "pr"

            [ab_policy]
            meta_paths = ["gate.toml"]
            paired_paths = []
            non_prod_globs = ["tests/**", "scripts/**"]
            max_prod_net_loc = {max_loc}
            check_commit_hygiene = false

            [[stage]]
            id = "syntax_lint"
            kind = "static_audit"
            profiles = ["pr"]
            when_changed = ["*.py"]
            cmd = ["python3", "-I", "-c", "import glob, py_compile; [py_compile.compile(f, doraise=True) for f in glob.glob('stage*.py')]"]
            timeout_s = 20

            [[stage]]
            id = "unit_tests"
            kind = "scenario"
            profiles = ["pr"]
            when_changed = ["*.py"]
            cmd = ["python3", "-I", "{test_file}"]
            timeout_s = 30
        """)
    raise ValueError(f"unknown task_id: {task_id}")
