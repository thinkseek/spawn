//! Phase-20 executable `.intent` spec-net oracle tests for production invariants:
//! serve-attach-tokenless-owner-uid-guard,
//! serve-answers-canonical-query-key-and-slot-cap, and
//! handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real attach owner-UID guard source contracts, the production answers cache
//! module, the production handoff checkpoint selector, and the terminal cache
//! byte-budget source contract.

#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use intent_spec_net::{
    assert_absent_all, assert_contains_all, assert_new_specs_reject_mutations, assert_rule_map,
    read_normalized, repo_root, verify_new_specs,
};

use std::path::Path;

use serde_json::json;

const NEW_SPECS: [(&str, &str); 3] = [
    (
        "spec/intent/serve-attach-tokenless-owner-uid-guard.intent",
        "serve-attach-tokenless-owner-uid-guard",
    ),
    (
        "spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent",
        "serve-answers-canonical-query-key-and-slot-cap",
    ),
    (
        "spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent",
        "handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget",
    ),
];
#[rustfmt::skip]
const ATTACH_HOLDS: &[&[&str]] = &[
    &["p_attach_guard_source", "p_guard_behavior", "p_ticket_matrix", "p_behavioral_oracle"],
    &["p_attach_guard_source", "p_uid_matrix", "p_guard_behavior", "p_behavioral_oracle"],
    &["p_ticket_matrix", "p_uid_matrix", "p_guard_behavior", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const ATTACH_MUST_NOT: &[&[&str]] = &[
    &["c_tokenless_bypass"],
    &["c_uid_exemption_bypass"],
    &["c_tokenless_bypass", "c_uid_exemption_bypass"],
];
#[rustfmt::skip]
const ANSWERS_HOLDS: &[&[&str]] = &[
    &["p_answers_source", "p_answers_behavior", "p_answers_helpers_unit", "p_behavioral_oracle"],
    &["p_answers_source", "p_answers_behavior", "p_answers_unit", "p_behavioral_oracle"],
    &["p_answers_unit", "p_answers_helpers_unit", "p_answers_behavior", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const ANSWERS_MUST_NOT: &[&[&str]] = &[
    &["c_raw_key_bypass"],
    &["c_slot_cap_bypass"],
    &["c_raw_key_bypass", "c_slot_cap_bypass"],
];
#[rustfmt::skip]
const HANDOFF_HOLDS: &[&[&str]] = &[
    &["p_handoff_source", "p_handoff_behavior", "p_handoff_unit", "p_behavioral_oracle"],
    &["p_cache_source", "p_cache_unit", "p_behavioral_oracle"],
    &["p_cache_source", "p_cache_invalidation_unit", "p_cache_loader_unit", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const HANDOFF_MUST_NOT: &[&[&str]] = &[
    &["c_handoff_dup_bypass"],
    &["c_cache_budget_bypass"],
    &["c_cache_budget_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/serve-attach-tokenless-owner-uid-guard.intent" => (ATTACH_HOLDS, ATTACH_MUST_NOT),
        "spec/intent/serve-answers-canonical-query-key-and-slot-cap.intent" => (ANSWERS_HOLDS, ANSWERS_MUST_NOT),
        "spec/intent/handoff-checkpoint-exact-candidate-and-live-terminal-cache-budget.intent" => (HANDOFF_HOLDS, HANDOFF_MUST_NOT),
        other => panic!("unexpected spec {other}"),
    }
}
#[test]
fn phase20_new_specs_verify_and_anchor_every_rule() {
    verify_new_specs(&NEW_SPECS, |label, node| {
        let (holds, must_nots) = witness_maps(label);
        assert_rule_map(label, node, holds, must_nots);
    });
}

#[test]
fn phase20_specs_reject_adversarial_mutations_for_every_witness() {
    assert_new_specs_reject_mutations(&NEW_SPECS);
}

fn assert_anchors(root: &Path, anchors: &[(&str, &[&str])]) {
    for (rel, needles) in anchors {
        assert_contains_all(&read_normalized(root, rel), rel, needles);
    }
}

fn assert_absences(root: &Path, anchors: &[(&str, &[&str])]) {
    for (rel, needles) in anchors {
        assert_absent_all(&read_normalized(root, rel), rel, needles);
    }
}

mod lock {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

mod gzip {
    pub(crate) const MIN_COMPRESS_BYTES: usize = 512;

    pub(crate) fn accepts_gzip(_accept_encoding: Option<&str>) -> bool {
        false
    }

    pub(crate) fn compress_if_smaller(_input: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

const BUSY: &str = "busy:";

fn reader_target() -> u64 {
    17
}

fn give_back_reader() {}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn header<'a>(request: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.as_str())
}

fn static_header(name: &'static str, value: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(name, value).expect("static header")
}

fn no_referrer() -> tiny_http::Header {
    static_header("Referrer-Policy", "no-referrer")
}

fn successor_link() -> Option<tiny_http::Header> {
    None
}

#[path = "../src/serve/input_cache.rs"]
mod input_cache;

#[path = "../src/serve/answers.rs"]
mod answers;

#[path = "../src/remote_agent/handoff.rs"]
mod handoff;

fn touch_production_roots() {
    use std::time::Duration;
    let _ = &answers::respond;
    let _ = answers::file_etag(b"x");
    let _ = &answers::stamp;
    let _ = answers::AnswerStamp::from_raw([0; 5]);
    let _ = &answers::ANSWERS;
    let _ = &handoff::select_recoverable_checkpoint;
    let _ = &handoff::build_and_validate_handoff;
    let _ = &handoff::attach_checkpoint_and_handoff;
    assert_eq!(
        input_cache::Freshness::of(Duration::ZERO),
        input_cache::Freshness::Now
    );
    let cache = input_cache::TtlCache::new(Duration::from_secs(5), 64, |v: &usize, _| *v);
    assert_eq!(
        *cache
            .get(input_cache::Freshness::Shared, || Ok(1usize))
            .expect("get"),
        1
    );
    assert_eq!(
        *cache
            .get_for_target(9, input_cache::Freshness::Shared, || Ok(2usize))
            .expect("target"),
        2
    );
}

fn exercise_key(path: &str, query: &str) -> String {
    answers::key(path, query)
}

fn exercise_slot_cap(keys: usize) -> usize {
    use std::time::Duration;
    let cache = answers::Answers::default();
    for i in 0..keys {
        let key = format!("/api/cost?mission={i}");
        let ans = cache.get(&key, Duration::from_secs(1), || {
            answers::Answer::new(200, format!("{{\"i\":{i}}}"), None)
        });
        assert_eq!(ans.status, 200);
    }
    cache.len()
}

// ===========================================================================
// Spec 59: Attach tokenless loopback interactive owner-UID guard
// ===========================================================================
#[rustfmt::skip]
fn assert_attach_owner_uid_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/serve.rs", &[
            r#"pub(super) fn owners_client(peer: Option<SocketAddr>, port: Option<u16>) -> bool { let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"] .iter() .filter_map(|path| std::fs::read_to_string(path).ok()) .collect(); let uid = peer .zip(port) .and_then(|(p, port)| peer_uid(p, port, &tables)); local_exemption(true, peer, uid, owner_uid()) }"#,
            r"fn peer_uid(peer: SocketAddr, port: u16, tables: &[String]) -> Option<u32> { let peer = plain(peer); tables .iter() .flat_map(|t| proc_sockets(t)) .find(|s| s.local == peer && s.remote.port() == port) .map(|s| s.uid) }",
            r#"fn owner_uid() -> Option<u32> { Path::new("/proc/self") .exists() .then(spawn_host::current_uid) }"#,
            r"fn local_exemption( enabled: bool, peer: Option<SocketAddr>, peer_uid: Option<u32>, owner: Option<u32>, ) -> bool { enabled && peer.is_some_and(|p| plain(p).ip().is_loopback()) && owner.is_some() && peer_uid == owner }",
        ]),
        ("crates/spawn-cli/src/serve/attach.rs", &[
            r#"if ticket_mode.is_interactive() { if !principal.can_mutate() { return Err(( 403, "forbidden: read-only credentials cannot open an interactive terminal".to_string(), )); } if matches!(principal, super::auth_token::AuthPrincipal::LocalOwner) && shared.token.is_none() && !super::owners_client(shared.peer(request), shared.port) { return Err(( 403, "forbidden: with no SPAWN_SERVE_TOKEN set, only the owner's own client on this machine opens an interactive terminal".to_string(), )); } ensure_interactive_target(shared, &address_text, visibility)?; } open_attach("#,
            r##"let r403_uid = run_ticket_auth_case(None, None, None, br#"{"mode":"interactive"}"#, false); assert!(r403_uid.starts_with("HTTP/1.1 403"), "{r403_uid}");"##,
            r"port: known_port.then_some(port),",
        ]),
        ("crates/spawn-cli/src/serve/tests/auth_and_writes.rs", &[
            r#"assert!(!local_exemption(false, Some(address("127.0.0.1:1")), Some(1000), Some(1000))); assert!(local_exemption(true, Some(address("127.0.0.1:1")), Some(1000), Some(1000))); assert!(!local_exemption(true, Some(address("127.0.0.1:1")), Some(1001), Some(1000))); assert!(owner_uid().is_some());"#,
            r#"assert_eq!(peer_uid(address("127.0.0.1:54321"), 9999, &tables), None);"#,
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_attach_owner_uid_behavior(root: &Path) {
    let attach = read_normalized(root, "crates/spawn-cli/src/serve/attach.rs");
    let body = attach.split("fn mint_ticket_body(").nth(1).expect("mint_ticket_body");
    let p_readonly = body.find("if !principal.can_mutate()").expect("read-only guard");
    let p_owner = body.find("matches!(principal, super::auth_token::AuthPrincipal::LocalOwner)").expect("local owner guard");
    let p_client = body.find("!super::owners_client(shared.peer(request), shared.port)").expect("owners_client guard");
    let p_deny = body.find("only the owner's own client on this machine opens an interactive terminal").expect("403 text");
    let p_target = body.find("ensure_interactive_target(shared, &address_text, visibility)?").expect("target guard");
    let p_open = body.find("open_attach(").expect("open attach");
    assert!(p_readonly < p_owner && p_owner < p_client && p_client < p_deny && p_deny < p_target && p_target < p_open, "attach guard order: {p_readonly} {p_owner} {p_client} {p_deny} {p_target} {p_open}");
    let serve = read_normalized(root, "crates/spawn-cli/src/serve.rs");
    let owners = serve.split("pub(super) fn owners_client(").nth(1).expect("owners_client");
    let p_tcp = owners.find("\"/proc/net/tcp\"").expect("proc tcp");
    let p_tcp6 = owners.find("\"/proc/net/tcp6\"").expect("proc tcp6");
    let p_uid = owners.find("peer_uid(p, port, &tables)").expect("peer uid");
    let p_exempt = owners.find("local_exemption(true, peer, uid, owner_uid())").expect("local exemption");
    assert!(p_tcp < p_tcp6 && p_tcp6 < p_uid && p_uid < p_exempt, "owners_client order");
    let exempt = serve.split("fn local_exemption(").nth(1).expect("local_exemption");
    let p_enabled = exempt.find("enabled").expect("enabled");
    let p_loop = exempt.find("plain(p).ip().is_loopback()").expect("loopback");
    let p_owner = exempt.find("owner.is_some()").expect("owner");
    let p_eq = exempt.find("peer_uid == owner").expect("uid equality");
    assert!(p_enabled < p_loop && p_loop < p_owner && p_owner < p_eq, "local_exemption order");
    assert!(attach.contains(r##"run_ticket_auth_case(None, None, None, br#"{"mode":"interactive"}"#, false)"##));
    assert!(attach.contains(r#"assert!(r403_uid.starts_with("HTTP/1.1 403"), "{r403_uid}");"#));
}
#[rustfmt::skip]
fn assert_attach_owner_uid_absent(root: &Path) {
    assert_absences(root, &[
        ("crates/spawn-cli/src/serve/attach.rs", &[
            r#"if ticket_mode.is_interactive() { if !principal.can_mutate() { return Err(( 403, "forbidden: read-only credentials cannot open an interactive terminal".to_string(), )); } ensure_interactive_target(shared, &address_text, visibility)?;"#,
        ]),
        ("crates/spawn-cli/src/serve.rs", &[
            r"pub(super) fn owners_client(peer: Option<SocketAddr>, port: Option<u16>) -> bool { peer.is_some_and(|p| plain(p).ip().is_loopback()) }",
            r"enabled && peer.is_some_and(|p| plain(p).ip().is_loopback()) && peer_uid == owner",
        ]),
    ]);
}
#[rustfmt::skip]
#[test]
fn serve_attach_owner_uid_source_contract() { assert_attach_owner_uid_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn serve_attach_owner_uid_behavior_oracle() { assert_attach_owner_uid_behavior(&repo_root()); }
#[rustfmt::skip]
#[test]
fn serve_attach_owner_uid_refusal_contract() {
    let root = repo_root();
    assert_attach_owner_uid_source(&root);
    assert_attach_owner_uid_behavior(&root);
    assert_attach_owner_uid_absent(&root);
    assert!(read_normalized(&root, "crates/spawn-cli/src/serve/attach.rs").contains("only the owner's own client on this machine opens an interactive terminal"));
    assert!(read_normalized(&root, "crates/spawn-cli/src/serve.rs").contains("owner.is_some() && peer_uid == owner"));
}
// ===========================================================================
// Spec 60: Serve answers canonical query keys and hard MAX_SLOTS cap
// ===========================================================================
#[rustfmt::skip]
fn assert_answers_canonical_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/serve/answers.rs", &[
            r"const MAX_SLOTS: usize = 256;",
            r#"fn allowed_query_params(path: &str) -> &'static [&'static str] { match path { "/api/missions" => &["summary"], "/api/objectives/pane" => &["mission"], "/api/features" => &["limit", "mission"], "/api/scorecard" => &["mission", "since", "until"], "/api/scorecard/fleet" | "/api/interventions" => &["until", "window"], "/api/alerts" => &["active", "since", "window"], "/api/cost" => &[ "allocation", "mission", "task", "watermark_event_id", "watermark_ms", "window", ], p if p == "/api/graft/monitor" || p.starts_with("/api/graft/monitor/") => &["window"], _ => &[], } }"#,
            r#"pub(super) fn key(path: &str, query: &str) -> String { let allowed = allowed_query_params(path); if allowed.is_empty() || query.is_empty() { return path.to_string(); } let mut pairs: Vec<_> = query .split('&') .filter_map(|p| { p.split_once('=') .filter(|(k, _)| allowed.contains(k)) .map(|(k, _)| (k, p)) }) .collect(); if pairs.is_empty() { return path.to_string(); } pairs.sort_by_key(|(k, _)| *k); format!( "{path}?{}", pairs .into_iter() .map(|(_, p)| p) .collect::<Vec<_>>() .join("&") ) }"#,
            r"if slots.len() >= MAX_SLOTS { let mut idle: Vec<_> = slots .iter() .filter_map(|(k, s)| { let st = (s.pins.load(Ordering::Acquire) == 0) .then(|| s.state.try_lock().ok())??; (st.flight.is_none() && st.active_loads == 0) .then(|| (st.kept.as_ref().map(|c| c.validated_at), k.clone())) }) .collect(); idle.sort_by_key(|(at, _)| *at); for (_, k) in idle.into_iter().take(slots.len() - MAX_SLOTS + 1) { slots.remove(&k); } } if slots.len() >= MAX_SLOTS { Arc::new(SlotEntry::default()) } else { Arc::clone(slots.entry(key.to_string()).or_default()) }",
            r"if slots.len() >= SWEEP_PAST {",
            r#"assert_eq!( key("/api/features", "&&mission=2&token=x&noise=9&limit=5&"), "/api/features?limit=5&mission=2" );"#,
            r#"assert_eq!( key("/api/missions", "token=x&summary=1"), "/api/missions?summary=1" );"#,
        ]),
        ("crates/spawn-cli/src/serve/tests/mod.rs", &[
            r"fn answers_cache_canonicalizes_keys_and_enforces_hard_slot_cap() {",
            r#"assert_eq!( key("/api/cost", "window=7d&bogus=9&mission=3&token=secret"), "/api/cost?mission=3&window=7d" );"#,
            r#"assert!( cache.len() <= 256, "answers cache slots must stay bounded by hard cap independent of SHARE_FOR, got {}", cache.len() );"#,
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_answers_canonical_behavior() {
    assert_eq!(exercise_key("/api/home", "noise=1&a=2"), "/api/home");
    assert_eq!(exercise_key("/api/cost", "window=7d&bogus=9&mission=3&token=secret"), "/api/cost?mission=3&window=7d");
    assert_eq!(exercise_key("/api/cost", "mission=3&window=7d"), exercise_key("/api/cost", "window=7d&mission=3&ignored=yes"));
    assert_eq!(exercise_key("/api/graft/monitor/dir", "x=1&window=1h"), "/api/graft/monitor/dir?window=1h");
    assert_eq!(exercise_key("/api/fleet", "limit=5&mission=2"), "/api/fleet");
    assert_eq!(exercise_key("/api/features", "&&mission=2&token=x&noise=9&limit=5&"), "/api/features?limit=5&mission=2");
    assert_eq!(exercise_key("/api/alerts", "window=1h&active=1&token=x"), "/api/alerts?active=1&window=1h");
    assert!(!exercise_key("/api/cost", "window=7d&token=secret").contains("token"));
    assert_eq!(exercise_slot_cap(400), 256);
    assert_eq!(exercise_slot_cap(600), 256);
}
#[rustfmt::skip]
#[test]
fn serve_answers_canonical_key_source_contract() { assert_answers_canonical_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn serve_answers_canonical_key_behavior_oracle() { assert_answers_canonical_behavior(); }
#[rustfmt::skip]
#[test]
fn serve_answers_canonical_key_refusal_contract() {
    let root = repo_root();
    assert_answers_canonical_source(&root);
    assert_answers_canonical_behavior();
    assert_absences(&root, &[
        ("crates/spawn-cli/src/serve/answers.rs", &[
            r#"let mut out: Option<String> = None; for pair in query.split('&') { if pair.is_empty() || pair.starts_with("token=") || pair == "token" { continue; }"#,
            r"if slots.len() > SWEEP_PAST {",
            "pub(super) fn key(path: &str, query: &str) -> String { query.to_string() }",
        ]),
    ]);
    assert_eq!(exercise_key("/api/home", "token=a&mission=1"), "/api/home");
    let key = exercise_key("/api/scorecard", "until=9&since=1&mission=2");
    assert_eq!(key, "/api/scorecard?mission=2&since=1&until=9");
    assert!(exercise_slot_cap(600) <= 256);
}
// ===========================================================================
// Spec 61: Handoff exact checkpoint candidate and live terminal cache budget
// ===========================================================================
#[rustfmt::skip]
fn assert_handoff_exact_candidate_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/remote_agent/handoff.rs", &[
            r"pub(super) fn row_to_candidate(row: &RemoteCheckpointRow) -> CheckpointCandidate { CheckpointCandidate { turn_seq: u64::try_from(row.turn_seq).ok(), lease_epoch: u64::try_from(row.lease_epoch).ok(), snapshot_digest: row.snapshot_digest.clone(), tree_digest: row.tree_digest.clone(), context_bundle_digest: row.context_bundle_digest.clone(), transcript_tail_digest: row.transcript_tail_digest.clone(), recorded_at_ms: row.recorded_at_ms, } }",
            r"pub(super) fn select_checkpoint_from_cas( rows: Vec<RemoteCheckpointRow>, cas: &Store, old_job_id: &str, ) -> Result<SelectedCheckpoint, String> { let candidates: Vec<_> = rows.iter().map(row_to_candidate).collect();",
            r#"let row = rows .into_iter() .find(|r| row_to_candidate(r) == chosen) .ok_or("selected checkpoint vanished from candidate list")?;"#,
            r"select_checkpoint_from_cas(rows, &cas, old_job_id).map(Some)",
        ]),
        ("crates/spawn-cli/src/remote_agent/handoff_tests.rs", &[
            r"fn select_checkpoint_from_cas_picks_exact_verified_row_among_duplicate_turn_and_snapshot() {",
            r#"let selected = super::select_checkpoint_from_cas(vec![damaged, valid], &cas, "job-dup") .expect("fallback to verified row");"#,
            r#"assert_eq!(selected.row.lease_epoch, 1); assert_eq!(selected.row.recorded_at_ms, 100); assert_eq!(selected.row.tree_digest, tree.to_string()); assert_eq!(selected.row.summary.as_deref(), Some("verified original"));"#,
        ]),
    ]);
}
#[rustfmt::skip]
fn make_checkpoint_row(value: serde_json::Value) -> spawn_postgres::RemoteCheckpointRow {
    serde_json::from_value(value).expect("RemoteCheckpointRow")
}
#[rustfmt::skip]
#[test]
fn handoff_checkpoint_exact_candidate_behavior_oracle() {
    let dir = std::env::temp_dir().join(format!("spawn-phase20-handoff-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())));
    let _ = std::fs::remove_dir_all(&dir);
    let cas = spawn_cas::Store::open(dir.join("cas")).expect("cas");
    let tree = cas.put_tree(&spawn_cas::Tree::default()).expect("tree");
    let snap_bytes = spawn_cas::Snapshot { tree: tree.clone(), parents: Vec::new(), commit_body: b"checkpoint\n".to_vec() }.encode().expect("encode");
    let snap = cas.put_bytes(spawn_cas::NS_DATA, &snap_bytes).expect("snapshot");
    let bad_ctx = cas.put_bytes(spawn_cas::NS_DATA, br#"{"not":"a manifest"}"#).expect("bad ctx");
    let damaged = make_checkpoint_row(json!({
        "job_id": "job-dup", "lease_epoch": 2, "turn_seq": 4, "node_id": "n2",
        "snapshot_digest": snap.to_string(), "tree_digest": tree.to_string(),
        "context_bundle_digest": bad_ctx.to_string(), "summary": "damaged duplicate",
        "source_event_id": "e2", "idempotency_key": "k2", "reason": "manual", "recorded_at_ms": 200,
    }));
    let valid = make_checkpoint_row(json!({
        "job_id": "job-dup", "lease_epoch": 1, "turn_seq": 4, "node_id": "n1",
        "snapshot_digest": snap.to_string(), "tree_digest": tree.to_string(),
        "summary": "verified original", "source_event_id": "e1", "idempotency_key": "k1",
        "reason": "manual", "recorded_at_ms": 100,
    }));
    let selected = handoff::select_checkpoint_from_cas(vec![damaged, valid], &cas, "job-dup").expect("fallback to verified row");
    let exact = handoff::row_to_candidate(&selected.row);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(selected.fallback_used);
    assert_eq!(selected.skipped_damaged.len(), 1);
    assert_eq!(selected.row.lease_epoch, 1);
    assert_eq!(selected.row.recorded_at_ms, 100);
    assert_eq!(selected.row.tree_digest, tree.to_string());
    assert_eq!(selected.row.summary.as_deref(), Some("verified original"));
    assert_eq!(exact, spawn_host::CheckpointCandidate { turn_seq: Some(4), lease_epoch: Some(1), snapshot_digest: snap.to_string(), tree_digest: tree.to_string(), context_bundle_digest: None, transcript_tail_digest: None, recorded_at_ms: 100 });
}
#[rustfmt::skip]
#[test]
fn handoff_checkpoint_exact_candidate_source_contract() { assert_handoff_exact_candidate_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn handoff_checkpoint_exact_candidate_refusal_contract() {
    let root = repo_root();
    assert_handoff_exact_candidate_source(&root);
    assert_absences(&root, &[
        ("crates/spawn-cli/src/remote_agent/handoff.rs", &[
            r"r.snapshot_digest == chosen.snapshot_digest && u64::try_from(r.turn_seq).ok() == chosen.turn_seq",
            r"let row = rows .into_iter() .find(|r| { r.snapshot_digest == chosen.snapshot_digest",
        ]),
    ]);
    let handoff_src = read_normalized(&root, "crates/spawn-cli/src/remote_agent/handoff.rs");
    let row_to = handoff_src.split("pub(super) fn row_to_candidate(").nth(1).expect("row_to_candidate");
    let literal = row_to.split("-> CheckpointCandidate { CheckpointCandidate {").nth(1).expect("struct literal");
    let literal = literal.split("} }").next().expect("literal end");
    for field in ["turn_seq", "lease_epoch", "snapshot_digest", "tree_digest", "context_bundle_digest", "transcript_tail_digest", "recorded_at_ms"] {
        assert!(literal.contains(field), "row_to_candidate must map {field}");
    }
    assert!(handoff_src.contains("row_to_candidate(r) == chosen"));
}
#[rustfmt::skip]
fn assert_live_terminal_cache_source(root: &Path) {
    assert_anchors(root, &[
        ("crates/spawn-cli/src/serve.rs", &[
            r"const LIVE_MANAGED_TERMINALS_TTL: Duration = Duration::from_secs(3);",
            r"fn discovered_terminals_bytes(items: &[spawn_core::tui::DiscoveredTerminal], cap: usize) -> usize { use spawn_core::tui::{DiscoveredTerminal, TerminalOrigin}; if items.len() > 4096 { return cap.saturating_add(1); }",
            r"let opt = |s: &Option<String>| s.as_deref().map_or(0, str::len); let vec_b = |xs: &[String]| xs.iter().map(|s| s.len() + 24).sum::<usize>();",
            r"let origin = match &term.origin { TerminalOrigin::SpawnManaged { owner_session, terminal_name, workspace, } => owner_session.len() + terminal_name.len() + opt(workspace), TerminalOrigin::External {} => 0, };",
            r"let labels: usize = term .labels .iter() .map(|(k, v)| k.len() + v.len() + 48) .sum(); let strs = term.address.len() + term.cwd.len() + term.title.len() + origin + labels; let opts = opt(&term.driver_kind) + opt(&term.machine) + opt(&term.name); let meta = opt(&term.agent) + opt(&term.current_activity); let dyn_b = vec_b(&term.argv) + term.screen_preview.as_deref().map_or(0, vec_b);",
            r"let next = total .saturating_add(std::mem::size_of::<DiscoveredTerminal>() + strs + opts + meta) .saturating_add(dyn_b); (next <= cap).then_some(next) }) .unwrap_or_else(|| cap.saturating_add(1)) }",
            r"static LIVE_MANAGED_TERMINALS: TtlCache<Vec<spawn_core::tui::DiscoveredTerminal>> = TtlCache::new( LIVE_MANAGED_TERMINALS_TTL, input_cache::KEPT_BYTES_MAX, |v, cap| discovered_terminals_bytes(v, cap), );",
            r"let out = bridge.ensure_guardian(&name); LIVE_MANAGED_TERMINALS.invalidate_all(); let out = out?;",
            r#"if action == "restart" { LIVE_MANAGED_TERMINALS.invalidate_all(); }"#,
            r"fn live_managed_terminals_for_fleet( freshness: Freshness, gateway_bridge: Option<&attach::GatewayBridgeClient>, ) -> Result<Arc<Vec<spawn_core::tui::DiscoveredTerminal>>, String> {",
            r#"let remote = bridge .list_terminals(false, DiscoveryScope::SpawnManagedOnly) .map_err(|(status, why)| { format!("gateway terminal bridge list failed ({status}): {why}") })?;"#,
            r"drop(store); let live_terminals = live_managed_terminals_for_fleet(freshness, gateway_bridge)?;",
        ]),
        ("crates/spawn-cli/src/serve/tests/mod.rs", &[
            r"fn discovered_terminals_bytes_bounds_entries_and_byte_budget() {",
            r#"assert!( super::discovered_terminals_bytes(&[make(cap)], cap) > cap, "oversized screen_preview must exceed byte cap instead of counting as 1" );"#,
            r#"let many: Vec<_> = (0..4097).map(|_| make(0)).collect(); assert!( super::discovered_terminals_bytes(&many, usize::MAX / 2) > usize::MAX / 2, "entry count above 4096 must be rejected" );"#,
            r"fn guardian_ensure_error_still_invalidates_live_managed_terminals_cache() {",
            r"fn live_managed_terminals_propagates_bridge_errors_without_caching() {",
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_live_terminal_cache_behavior(root: &Path) {
    let serve = read_normalized(root, "crates/spawn-cli/src/serve.rs");
    let bytes_fn = serve.split("fn discovered_terminals_bytes(").nth(1).expect("discovered_terminals_bytes");
    let p_count = bytes_fn.find("if items.len() > 4096").expect("entry cap");
    let p_size = bytes_fn.find("std::mem::size_of::<DiscoveredTerminal>()").expect("struct size");
    let p_preview = bytes_fn.find("term.screen_preview.as_deref().map_or(0, vec_b)").expect("preview bytes");
    let p_cap = bytes_fn.find("(next <= cap).then_some(next)").expect("cap check");
    let p_overflow = bytes_fn.find("unwrap_or_else(|| cap.saturating_add(1))").expect("overflow signal");
    assert!(p_count < p_preview && p_preview < p_size && p_size < p_cap && p_cap < p_overflow, "discovered_terminals_bytes order: {p_count} {p_preview} {p_size} {p_cap} {p_overflow}");
    assert!(bytes_fn.contains("total .saturating_add(") && bytes_fn.contains(".saturating_add(dyn_b)"), "saturating arithmetic");
    let static_fn = serve.split("static LIVE_MANAGED_TERMINALS").nth(1).expect("LIVE_MANAGED_TERMINALS");
    assert!(static_fn.contains("input_cache::KEPT_BYTES_MAX"));
    assert!(static_fn.contains("|v, cap| discovered_terminals_bytes(v, cap)"));
    let invalidations = serve.matches("LIVE_MANAGED_TERMINALS.invalidate_all();").count();
    assert!(invalidations >= 6, "expected terminal invalidations around mutations, got {invalidations}");
    let guardian = serve.split("fn node_guardian_ensure(").nth(1).expect("node_guardian_ensure");
    let p_ensure = guardian.find("bridge.ensure_guardian(&name)").expect("ensure call");
    let p_invalidate = guardian.find("LIVE_MANAGED_TERMINALS.invalidate_all();").expect("invalidate");
    let p_question = guardian.find("let out = out?;").expect("propagate error after invalidation");
    assert!(p_ensure < p_invalidate && p_invalidate < p_question, "guardian ensure must invalidate before propagating error");
    let cache_tests = read_normalized(root, "crates/spawn-cli/src/serve/tests/mod.rs");
    assert!(cache_tests.contains(r#"assert_eq!( hits.load(Ordering::SeqCst), 2, "guardian ensure error must invalidate the terminal cache" );"#));
    assert!(cache_tests.contains(r#"assert!(err.contains("bridge unavailable"), "{err}");"#));
}
#[rustfmt::skip]
#[test]
fn live_terminal_cache_byte_budget_source_contract() { assert_live_terminal_cache_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn live_terminal_cache_byte_budget_refusal_contract() {
    let root = repo_root();
    assert_live_terminal_cache_source(&root);
    assert_live_terminal_cache_behavior(&root);
    assert_absences(&root, &[
        ("crates/spawn-cli/src/serve.rs", &[
            r"TtlCache::new(LIVE_MANAGED_TERMINALS_TTL, 4096, |v, _| v.len())",
            r"let live_terminals = live_managed_terminals_for_fleet(freshness, gateway_bridge);",
            r"let out = bridge.ensure_guardian(&name)?; LIVE_MANAGED_TERMINALS.invalidate_all();",
        ]),
    ]);
    assert!(read_normalized(&root, "crates/spawn-cli/src/serve.rs").contains(r#"let remote = bridge .list_terminals(false, DiscoveryScope::SpawnManagedOnly) .map_err(|(status, why)| { format!("gateway terminal bridge list failed ({status}): {why}") })?;"#));
}
// ===========================================================================
// Witness contract oracle
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase20_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_attach_owner_uid_source(&root);
    assert_attach_owner_uid_behavior(&root);
    assert_attach_owner_uid_absent(&root);
    assert_answers_canonical_source(&root);
    assert_answers_canonical_behavior();
    assert_handoff_exact_candidate_source(&root);
    assert_live_terminal_cache_source(&root);
    assert_live_terminal_cache_behavior(&root);
    assert_eq!(exercise_key("/api/cost", "window=7d&mission=3&token=x"), "/api/cost?mission=3&window=7d");
    assert_eq!(exercise_slot_cap(400), 256);
    assert!(read_normalized(&root, "crates/spawn-cli/src/serve/attach.rs").contains("only the owner's own client on this machine opens an interactive terminal"));
    assert!(read_normalized(&root, "crates/spawn-cli/src/remote_agent/handoff.rs").matches("row_to_candidate").count() >= 2);
    touch_production_roots();
}
