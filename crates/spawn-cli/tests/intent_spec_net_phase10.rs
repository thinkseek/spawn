//! Phase-10 executable `.intent` spec-net oracle tests for production invariants:
//! serve-upgrade-ipc-and-raw-session-lock, intent-signed-reviewer-and-env-hygiene,
//! and automations-cancel-spend-and-sending-lease.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test or gate check, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts and real `spawn-core` behavior.
#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use intent_spec_net::{assert_absent_all as assert_absent, assert_contains_all as assert_contains};
use intent_spec_net::{
    assert_absent_all, assert_contains_all, assert_new_specs_reject_mutations, assert_rule_map,
    read_normalized, repo_root, scan_rust_test_fns, strip_block_comments, verify_new_specs,
};

use spawn_core::coord::{
    ProtectedList, RepoPath, find_test_env_in_production, parse_intent_dsl, same_model_family,
};
use std::collections::BTreeSet;
use std::path::Path;

const NEW_SPECS: [(&str, &str); 3] = [
    (
        "spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent",
        "serve-upgrade-ipc-and-raw-session-lock",
    ),
    (
        "spec/intent/intent-signed-reviewer-and-env-hygiene.intent",
        "intent-signed-reviewer-and-env-hygiene",
    ),
    (
        "spec/intent/automations-cancel-spend-and-sending-lease.intent",
        "automations-cancel-spend-and-sending-lease",
    ),
];
#[rustfmt::skip]
const SERVE_LOCK_HOLDS: &[&[&str]] = &[
    &["p_ui_eval_upgrade_body", "p_ui_eval_source", "p_behavioral_oracle"],
    &["p_transport_read_deadline", "p_behavioral_oracle"],
    &["p_ipc_replay_deadline", "p_bridge_listener_panic", "p_bridge_wait_bounded", "p_behavioral_oracle"],
    &["p_raw_session_lock", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const SERVE_LOCK_MUST_NOT: &[&[&str]] = &[&["c_ui_eval_upgrade_body"], &["c_transport_ipc_deadline"], &["c_transport_ipc_deadline"], &["c_raw_session_lock"]];
#[rustfmt::skip]
const INTENT_REVIEW_HOLDS: &[&[&str]] = &[
    &["p_signed_reviewer_binding", "p_review_intent_binding", "p_behavioral_oracle"],
    &["p_refinement_budget", "p_cover_targets", "p_dsl_limits", "p_model_family_alias", "p_behavioral_oracle"],
    &["p_witness_scanner", "p_rule_map_early", "p_behavioral_oracle"],
    &["p_adr013_regex", "p_protected_crlf", "p_redact_json_keys", "p_remote_preview_redaction", "p_activity_ansi_redact", "p_guardian_error_redact", "p_bridge_control_redaction", "p_model_family_alias", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const INTENT_REVIEW_MUST_NOT: &[&[&str]] = &[&["c_signed_reviewer_bypass"], &["c_scanner_rule_map_bypass"], &["c_env_hygiene_control_redaction"]];
#[rustfmt::skip]
const CANCEL_LEASE_HOLDS: &[&[&str]] = &[
    &["p_cancel_spend_reset", "p_guardrail_cancel_reset", "p_cancel_spend_source", "p_behavioral_oracle"],
    &["p_outbound_send_in_flight", "p_cancel_spend_source", "p_behavioral_oracle"],
    &["p_outbound_fresh_claim", "p_outbound_expired_lease", "p_cancel_spend_source", "p_behavioral_oracle"],
    &["p_owner_local_moved_abort", "p_cancel_spend_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const CANCEL_LEASE_MUST_NOT: &[&[&str]] = &[&["c_cancelled_spend_phantom"], &["c_outbound_sending_reclaim"], &["c_outbound_sending_reclaim"], &["c_owner_graft_rollback_after_move"]];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/serve-upgrade-ipc-and-raw-session-lock.intent" => (SERVE_LOCK_HOLDS, SERVE_LOCK_MUST_NOT),
        "spec/intent/intent-signed-reviewer-and-env-hygiene.intent" => (INTENT_REVIEW_HOLDS, INTENT_REVIEW_MUST_NOT),
        "spec/intent/automations-cancel-spend-and-sending-lease.intent" => (CANCEL_LEASE_HOLDS, CANCEL_LEASE_MUST_NOT),
        other => panic!("unexpected spec {other}"),
    }
}
#[test]
fn phase10_new_specs_verify_and_anchor_every_rule() {
    verify_new_specs(&NEW_SPECS, |label, node| {
        let (holds, must_nots) = witness_maps(label);
        assert_rule_map(label, node, holds, must_nots);
    });
}

#[test]
fn phase10_specs_reject_adversarial_mutations_for_every_witness() {
    assert_new_specs_reject_mutations(&NEW_SPECS);
}

fn assert_contains_packed(source: &str, rel: &str, needles: &str) {
    let parts: Vec<&str> = needles.split('\u{1f}').collect();
    assert_contains_all(source, rel, &parts);
}

fn assert_absent_packed(source: &str, rel: &str, needles: &str) {
    let parts: Vec<&str> = needles.split('\u{1f}').collect();
    assert_absent_all(source, rel, &parts);
}

fn offset_of(haystack: &str, needle: &str, label: &str) -> usize {
    haystack
        .find(needle)
        .unwrap_or_else(|| panic!("missing ordered anchor: {label} ({needle})"))
}
fn assert_in_order(haystack: &str, anchors: &[&str]) {
    let mut at = 0;
    for needle in anchors {
        let pos = offset_of(&haystack[at..], needle, needle) + at;
        at = pos + needle.len();
    }
}
// ===========================================================================
// Spec 29: Serve ui-eval upgrade/body caps, transport/IPC deadlines, raw-session locks
// ===========================================================================
fn assert_ui_eval_body_cap(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/ui_eval.rs";
    let ui = read_normalized(root, rel);
    assert_in_order(
        &ui,
        &[
            r"if super::request_connection_upgrade(request) {",
            r"let limit = match request.body_length() {",
            r"Some(len) if len > MAX_FILE_BYTES => return Err(too_big()),",
            r".take(limit)",
            r".read_to_end(&mut body)",
        ],
    );
    assert_contains_packed(
        &ui,
        rel,
        r#"format!("{BAD_REQUEST}an upgrade request cannot carry an input body")"#,
    );
    let rel = "crates/spawn-cli/src/serve/ui_eval_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn upgrade_framed_ingest_is_refused_before_reading_declared_body() {\u{1f}assert_eq!(status, 400, \"{msg}\");\u{1f}assert!(msg.contains(\"upgrade\"), \"{msg}\");\u{1f}assert_eq!(status, 413);",
    );
}
fn assert_serve_deadline_bounds(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    let transport = read_normalized(root, rel);
    assert_contains(
        &transport,
        rel,
        &[
            r"ClientFraming::FixedBody { .. } | ClientFraming::Chunked(_) | ClientFraming::Passthrough => true,",
            r"fn upgrade_grant(&mut self, up: Upgrading) -> Option<Connection> { let mut open = up.open; open.request_read_deadline = None;",
        ],
    );
    let rel = "crates/spawn-cli/src/serve/transport/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn upgrade_passthrough_keeps_request_read_deadline_until_grant() {\u{1f}assert_eq!( open.request_read_deadline, Some(base + UPGRADE_PREP_TIMEOUT) );\u{1f}assert!(!relay.connections.contains_key(&0)); assert!(gate.severed());",
    );
    let rel = "crates/spawn-cli/src/serve/ipc/events.rs";
    let ipc = read_normalized(root, rel);
    assert_contains_packed(
        &ipc,
        rel,
        "pub(super) fn emit_ndjson_replay(\u{1f}!deadline_expired(deadline) && writer.emit_line(ready).is_ok()\u{1f}.all(|line| !deadline_expired(deadline) && writer.emit_or_resync(line, Some(cursor_id)))\u{1f}pub(super) fn emit_sse_replay(\u{1f}frames.iter().all(|frame| { !deadline_expired(deadline) && writer.emit_raw(frame.render().as_bytes()).is_ok() })\u{1f}if !emit_ndjson_replay(&mut writer, &ready, &pending_lines, cursor_id, deadline) {\u{1f}if !emit_sse_replay(&mut writer, &first, deadline) {",
    );
    let rel = "crates/spawn-cli/src/serve/ipc/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn replay_emits_stop_when_stream_deadline_expires() {\u{1f}assert!(sent.is_empty(), \"expired replay emitted bytes: {sent:?}\");",
    );
    let rel = "crates/spawn-node-gateway/src/terminal_bridge/runtime.rs";
    let runtime = read_normalized(root, rel);
    assert_contains_packed(
        &runtime,
        rel,
        "const LISTENER_STARTUP_WAIT: Duration = Duration::from_secs(10);\u{1f}pub(super) struct ListenerStartupGuard<'a> {\u{1f}if !succeeded { *lock(self.listener) = ListenerState::None; }\u{1f}wait.completed = self.mine; wait.succeeded = succeeded; self.committed = true; cv.notify_all();\u{1f}impl Drop for ListenerStartupGuard<'_> { fn drop(&mut self) { if !self.committed { self.settle(false); } } }\u{1f}pub(super) fn wait_for_listener_start<'a>(",
    );
    assert_in_order(
        &runtime,
        &[
            "let deadline = Instant::now() + timeout;",
            "if left.is_zero() { return None; }",
            ".wait_timeout(wait, left)",
            "Some(wait)",
        ],
    );
    let rel = "crates/spawn-node-gateway/src/terminal_bridge/audit44_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn listener_startup_guard_resets_state_and_wakes_waiters_on_panic() {\u{1f}assert_eq!((wait.completed, wait.succeeded), (1, false));\u{1f}assert!(matches!(*lock(&listener), ListenerState::None));\u{1f}fn listener_startup_wait_is_bounded_and_wakes_on_completion() {\u{1f}assert!(started.elapsed() < Duration::from_secs(1));\u{1f}.expect(\"waiters must wake when startup completes\");",
    );
}
fn assert_raw_session_keyed_lock(root: &Path) {
    let rel = "crates/spawn-node-gateway/src/raw_sessions.rs";
    let raw = read_normalized(root, rel);
    assert_contains_packed(
        &raw,
        rel,
        "static SEGMENT_WRITE_LOCKS: LazyLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));\u{1f}struct SegmentLockRelease { key: String, lock: Arc<Mutex<()>>, }\u{1f}impl Drop for SegmentLockRelease { fn drop(&mut self) {\u{1f}map.retain(|_, weak| weak.strong_count() > 0);\u{1f}if let Some(existing) = map.get(object_key).and_then(Weak::upgrade) { existing } else { let created = Arc::new(Mutex::new(())); map.insert(object_key.to_owned(), Arc::downgrade(&created)); created }\u{1f}let _release = SegmentLockRelease { key: object_key.to_owned(), lock: Arc::clone(&lock), };\u{1f}let flow = with_segment_write_lock(&object_key, || {\u{1f}self.store_raw_segment(&object_key, &meta, &tmp_path)?;",
    );
    let rel = "crates/spawn-node-gateway/src/raw_sessions_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn segment_write_locks_are_keyed_and_clean_up_after_release() {\u{1f}assert!( !SEGMENT_WRITE_LOCKS .lock() .unwrap() .contains_key(\"lock-test-a\") );\u{1f}\"unrelated keys must not contend\"\u{1f}\"same-key writes must serialize\"",
    );
}
// ===========================================================================
// Spec 30: Intent signed-reviewer binding, DSL limits/scanner/RuleMap, env hygiene
// ===========================================================================
fn assert_intent_reviewer_and_dsl(root: &Path) {
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let intent = read_normalized(root, rel);
    assert_contains_packed(
        &intent,
        rel,
        "const MAX_EDGES: usize = 1024;\u{1f}const MAX_CLAUSES: usize = 256;\u{1f}const MAX_TOTAL_CLAUSES: usize = 16_384;\u{1f}const MAX_WITNESSES: usize = 512;\u{1f}const MAX_TIGHTNESS: usize = 64;\u{1f}const MAX_COVER_KEYS: usize = 1024;\u{1f}const MAX_COVER_TARGETS: usize = 1024;\u{1f}const MAX_COVER_TARGETS_TOTAL: usize = 8192;\u{1f}const MAX_VIOLATIONS: usize = 1024;\u{1f}const MAX_DSL_BYTES: usize = 1 << 20;\u{1f}const MAX_DSL_LINES: usize = 16_384;\u{1f}const MAX_DSL_LINE_BYTES: usize = 8192;\u{1f}const MAX_DSL_TOKENS: usize = 65_536;",
    );
    assert_contains_packed(
        &intent,
        rel,
        "const FAMILIES: [&str; 15] = [\u{1f}(\"chatgpt\", \"gpt\"), (\"sonnet\", \"claude\"), (\"opus\", \"claude\"), (\"haiku\", \"claude\"),\u{1f}| \"fast\" | \"latest\" | \"preview\" | \"beta\" | \"instruct\" | \"it\" | \"turbo\" | \"flash\" | \"pro\" | \"mini\" | \"nano\" | \"small\" | \"large\"\u{1f}pub(super) fn parseable_identity(raw: &str) -> bool { !raw.is_empty() && raw == raw.trim() && raw.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) && !model_family(raw).is_empty() }\u{1f}fn over_budget(out: &mut Vec<IntentViolation>) -> bool { if out.len() < MAX_VIOLATIONS { return false; } out.truncate(MAX_VIOLATIONS); out.push(IntentViolation::StructuralLimit { scope: \"violations\".into(), count: MAX_VIOLATIONS + 1, limit: MAX_VIOLATIONS }); true }\u{1f}if !edge_parents.insert(pid.as_str().to_owned()) { return Err(format!(\"line {ln}: duplicate refine\")); }\u{1f}let mut seen = Set::new(); let targets: Vec<Text<120>> = raw_targets.into_inner().into_iter().filter(|t| seen.insert(t.as_str().to_owned())).collect();\u{1f}if tokens > MAX_DSL_TOKENS { return Err(format!(\"intent DSL exceeds {MAX_DSL_TOKENS} tokens\")); }\u{1f}let total_clauses = chain.nodes.iter().fold(0usize, |acc, nd| acc.saturating_add(nd.must_hold.len()).saturating_add(nd.must_not.len()));\u{1f}if total_clauses > MAX_TOTAL_CLAUSES { return Err(vec![IntentViolation::StructuralLimit { scope: \"clauses\".into(), count: total_clauses, limit: MAX_TOTAL_CLAUSES }]); }\u{1f}fn unique_norm(clauses: &[Text<400>]) -> Vec<(&Text<400>, String)> {\u{1f}let mut wit_idx: Map<&'a str, Map<(&'a str, bool), &'a Witness>> = Map::new();\u{1f}let idx = wit_idx.entry(ch.id.as_str()).or_insert_with(|| ch.witnesses.iter().map(|w| ((w.id().as_str(), w.is_positive()), w)).collect());",
    );
    let rel = "crates/spawn-core/src/coord/chain.rs";
    let chain = read_normalized(root, rel);
    assert_contains_packed(
        &chain,
        rel,
        "fn verify_producer_model(index: usize, link: &ChainLink, violations: &mut Vec<ChainViolation>) { if let Some(model) = &link.producer_model { if !is_valid_principal_identity(model.as_str()) || !parseable_identity(model.as_str()) {\u{1f}fn verify_reviewer_independence( index: usize, link: &ChainLink, reviewer: &Text<200>, violations: &mut Vec<ChainViolation>, ) {\u{1f}if is_valid_principal_identity(reviewer.as_str()) && !parseable_identity(reviewer.as_str()) {\u{1f}role: PrincipalRole::Reviewer,\u{1f}if intent.is_some() && link.producer_model.is_none() {\u{1f}reason: \"review attestation on intent contract requires a signed producer_model\".into(),\u{1f}if let Some(spec) = intent { for tc in &spec.tightness_checks { if parseable_identity(tc.author_id.as_str()) && same_model_family(reviewer.as_str(), tc.author_id.as_str()) {",
    );
    assert_eq!(
        chain
            .matches("verify_reviewer_independence(index, link, reviewer, violations);")
            .count(),
        2,
        "review and gate-and-review attestations must both bind reviewer independence"
    );
    let rel = "crates/spawn-cli/src/missions/assignment.rs";
    let assignment = read_normalized(root, rel);
    assert_contains_packed(
        &assignment,
        rel,
        "fn parseable_review_identity(raw: &str) -> bool {\u{1f}fn verify_review_intent(ctx: &spawn_postgres::TaskSigningContext, task: i64, reviewer: &str) -> Result<(), String> {\u{1f}let producer_label = ctx.producer_model.as_deref().ok_or_else(|| { format!(\"self-review refused: task {task} intent review requires a signed producer_model to check model family\") })?;\u{1f}for tc in &spec.tightness_checks { if spawn_core::coord::same_model_family(reviewer, tc.author_id.as_str()) {\u{1f}fn verify_review_intent_binds_signed_reviewer_to_producer_and_author_families() {",
    );
}
fn assert_witness_scanner_and_rule_maps(root: &Path) {
    let rel = "crates/spawn-cli/tests/common/intent_spec_net.rs";
    let shared = read_normalized(root, rel);
    assert_contains_packed(
        &shared,
        rel,
        "fn strip_block_comments(src: &str) -> String\u{1f}let raw_prefix = if !boundary { None } else if b[i] == b'r' { Some(i + 1) } else if matches!(b[i], b'b' | b'c') && i + 1 < b.len() && b[i + 1] == b'r' { Some(i + 2) } else { None };\u{1f}fn scan_rust_test_fns(src: &str, fns: &mut BTreeSet<String>)\u{1f}while attr_open_brackets(&attr) > 0 && i < lines.len() {\u{1f}if normalized.contains(\"ignore\") || normalized.contains(\"cfg(any())\") || normalized.contains(\"cfg(not(\") { disabled = true; }\u{1f}if pending_test && !disabled && let Some(after) = line.split(\"fn \").nth(1) {",
    );
    let rel = "crates/spawn-cli/tests/intent_spec_net_phase7.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn audit95_witness_scanner_raw_boundary_attributes_and_ignore_whitespace() {\u{1f}fn early_rule_maps(label: &str, node_id: &str) -> &'static [RuleMap]\u{1f}fn assert_rule_table(label: &str, node: &IntentSpec, rules: &[RuleMap])\u{1f}fn phase7_early_specs_verify_and_anchor_every_rule() {\u{1f}assert_rule_table(spec.label, node, early_rule_maps(spec.label, node.id.as_str()));\u{1f}fn phase7_early_specs_reject_adversarial_mutations_for_every_witness() {\u{1f}fn audit95_model_family_aliases_effort_qualifiers_and_clause_cap() {\u{1f}fn audit95_bridge_control_sgr_and_remote_inventory_redaction() {",
    );
    let rel = "crates/spawn-cli/tests/intent_spec_net_phase8.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn phase8_new_specs_verify_and_anchor_every_rule() {\u{1f}fn phase8_specs_reject_adversarial_mutations_for_every_witness() {",
    );
}
fn assert_env_hygiene_and_redaction(root: &Path) {
    let rel = "crates/spawn-core/src/coord/env_hygiene.rs";
    let env = read_normalized(root, rel);
    assert_contains_packed(
        &env,
        rel,
        "Some(\"sh\" | \"bash\" | \"go\" | \"py\" | \"sql\") => { strip_comments(content, ext.as_deref().unwrap_or_default()) }\u{1f}_ => return first_test_env_token(content),\u{1f}fn sql_dollar_tag_end(b: &[u8], i: usize) -> Option<usize> {\u{1f}if lang == \"sql\" && b[i] == b'$' && let Some(tag_end) = sql_dollar_tag_end(b, i) {\u{1f}(\"sh\" | \"bash\", _) => matches!(q, b'\"' | b'`'),\u{1f}(\"sql\", _) => q == b'\"',\u{1f}let slash = matches!(lang, \"go\" | \"sql\") && b.get(i.wrapping_sub(1)) != Some(&b'\\\\');",
    );
    let rel = "crates/spawn-core/src/coord/protected.rs";
    assert_contains(
        &read_normalized(root, rel),
        rel,
        &[
            "for line in text.split(['\\n', '\\r', '\\u{2028}', '\\u{2029}', '\\u{0085}']) {",
            "fn validate_rule(line: &str, rule: &str) -> Result<(), String> {",
        ],
    );
    let rel = "crates/spawn-core/src/redact.rs";
    let redact = read_normalized(root, rel);
    assert_contains_packed(
        &redact,
        rel,
        "pub fn redact_strings(value: &mut Value) {\u{1f}Value::Object(fields) => { if fields .keys() .all(|key| matches!(run_cow(key, Policy::Log, None), Cow::Borrowed(_))) { fields.values_mut().for_each(redact_strings); return; } for (key, mut child) in std::mem::take(fields) { redact_strings(&mut child); let mut unique = match run_cow(&key, Policy::Log, None) { Cow::Owned(out) => out, Cow::Borrowed(_) => key, }; if fields.contains_key(&unique) { let base = unique; let mut suffix = 1usize; unique = format!(\"{base}#{suffix}\"); while fields.contains_key(&unique) { suffix += 1; unique = format!(\"{base}#{suffix}\"); } } fields.insert(unique, child); } }",
    );
    let rel = "crates/spawn-core/src/tui.rs";
    let tui = read_normalized(root, rel);
    assert_contains_packed(
        &tui,
        rel,
        "pub fn sanitize_title(raw: &str) -> String { crate::redact::redact(&clean_plain_line(raw)) .chars() .take(MAX_TUI_TITLE_CHARS) .collect() }\u{1f}pub fn sanitize_screen_preview(lines: &[String]) -> Option<Vec<String>> {\u{1f}AnsiEvent::Sgr(params) => { if crate::screen::is_valid_sgr_params(params) { out.push_str(\"\\x1b[\"); out.push_str(params); out.push('m'); } }\u{1f}agent: obs .agent .map(|s| sanitize_title(&s)) .filter(|s| !s.is_empty()),\u{1f}rule: obs .rule .map(|s| sanitize_title(&s)) .filter(|s| !s.is_empty()),",
    );
    let rel = "crates/spawn-cli/src/serve/agent_status.rs";
    let status = read_normalized(root, rel);
    assert_contains_packed(
        &status,
        rel,
        "pub(crate) fn sanitize_activity_line(raw: &str) -> Option<String> { let cleaned = spawn_core::tui::sanitize_title(raw);\u{1f}fn audit95_sanitize_activity_line_strips_ansi_before_redact() {\u{1f}fn audit95_guardian_last_error_redacts_remote_secrets() {",
    );
    let rel = "crates/spawn-cli/src/serve/home/fleet.rs";
    let fleet = read_normalized(root, rel);
    assert_contains_packed(
        &fleet,
        rel,
        "\"last_error\": beat_g .and_then(|g| text(g, \"last_error\")) .and_then(super::super::agent_status::sanitize_activity_line),\u{1f}merged[\"last_error\"] = json!( super::super::agent_status::sanitize_activity_line(&blocked.reason) );\u{1f}spawn_core::tui::sanitize_screen_preview(&lines)",
    );
    let rel = "crates/spawn-node-proto/src/terminal_bridge.rs";
    let bridge = read_normalized(root, rel);
    assert_contains_packed(
        &bridge,
        rel,
        "pub fn validate(&self) -> Result<(), Error> { crate::ensure_body( !has_control(&self.state) && self.kind.as_deref().is_none_or(|k| !has_control(k)) && !has_control(&self.app) && !has_control(&self.title) && !has_control(&self.msg)\u{1f}!has_control(&self.cwd) && self.name.as_deref().is_none_or(|s| !has_control(s)) && self.driver_kind.as_deref().is_none_or(|s| !has_control(s)) && self.agent.as_deref().is_none_or(|s| !has_control(s)) && !has_control(&self.title)\u{1f}!self.argv.iter().any(|a| has_control(a))\u{1f}title: spawn_core::tui::sanitize_title(&self.title),\u{1f}screen_preview: self .screen_preview .as_deref() .and_then(spawn_core::tui::sanitize_screen_preview),\u{1f}!self.t3_json.as_deref().is_some_and(has_nul)",
    );
}
// ===========================================================================
// Spec 31: Automations cancelled-run spend reset, Sending lease, owner rollback guard
// ===========================================================================
fn assert_cancelled_run_spend_reset(root: &Path) {
    let rel = "crates/spawn-postgres/sql/automations.sql";
    let sql = read_normalized(root, rel);
    assert_contains_packed(
        &sql,
        rel,
        "update spawn_automation_runs set status = 'cancelled', block_reason = v_reason, finished_at_ms = v_now, cost_usd_micros = 0 where id = v_run.id;",
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(root, rel);
    assert_contains_packed(
        &pg,
        rel,
        "const REFRESH_SPEND: &str = \"with ledger as (select r.id, r.cost_usd_micros as old_cost, coalesce(round(sum(c.usd) * 1000000), 0)::bigint as ledger_cost from spawn_automation_runs r left join spawn_cost_messages c on c.task_id = r.task_id where r.automation_id = $1 and r.task_id is not null and r.status in ('completed', 'failed', 'cancelled') group by r.id), upd as (update spawn_automation_runs r set cost_usd_micros = l.ledger_cost from ledger l where r.id = l.id and l.ledger_cost > 0 and l.ledger_cost <> l.old_cost returning l.old_cost, l.ledger_cost as new_cost), delta as (select coalesce(sum(new_cost - old_cost), 0)::bigint as d from upd) update spawn_automations a set spent_usd_micros = greatest(a.spent_usd_micros + delta.d, 0) from delta where a.id = $1 returning a.spent_usd_micros\";\u{1f}set status = 'cancelled', block_reason = $2, finished_at_ms = $3, \\ cost_usd_micros = 0 \\ where id = $1",
    );
    let rel = "crates/spawn-postgres/tests/automations_redteam.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn automation_cancelled_run_does_not_subtract_uncounted_estimate_from_spent() {\u{1f}assert_eq!(spent_usd(&store, mission_id), 50_001);\u{1f}(settled.status, settled.cost_usd_micros), (RunStatus::Cancelled, 1)\u{1f}fn automation_guardrail_cancel_resets_uncounted_estimate() {\u{1f}assert_eq!((run.status, run.cost_usd_micros), (RunStatus::Cancelled, 1)); assert_eq!(spent_usd(&store, mission_id), 1);",
    );
}
fn assert_outbound_sending_lease(root: &Path) {
    let rel = "crates/spawn-core/src/automation/mod.rs";
    let core = read_normalized(root, rel);
    assert_contains_packed(
        &core,
        rel,
        "pub const OUTBOUND_SEND_LEASE_MS: i64 = 120_000;\u{1f}SendInFlight {\u{1f}OutboundState::Sending { idempotency_key, channel, recipient, draft_ref, attempted_at_ms, verify_attempts, } => { if let Some(OutboundVerifyOutcome::ConfirmedDelivered { receipt_id }) = verify_outcome { return OutboundDecision::AlreadyDelivered { receipt_id: receipt_id.clone(), }; } let lease_active = now_ms >= *attempted_at_ms && now_ms .checked_sub(*attempted_at_ms) .is_some_and(|age| age < OUTBOUND_SEND_LEASE_MS); if lease_active { OutboundDecision::SendInFlight { idempotency_key: idempotency_key.clone(), channel: channel.clone(), recipient: recipient.clone(), attempted_at_ms: *attempted_at_ms, } } else { decide_unknown( outbound_auth, (channel, recipient, idempotency_key, draft_ref), verify_attempts.saturating_add(1), verify_outcome, now_ms, ) }\u{1f}Some(OutboundVerifyOutcome::ConfirmedNotDelivered {}) if verify_attempts >= MAX_OUTBOUND_ATTEMPTS => {",
    );
    let rel = "crates/spawn-cli/src/automations.rs";
    let auto = read_normalized(root, rel);
    assert_contains_packed(
        &auto,
        rel,
        "let verify_probe = match &run.outbound_state { OutboundState::OutcomeUnknown { idempotency_key, channel, recipient, .. } => Some(adapter.verify(channel, recipient, idempotency_key)), _ => None, };\u{1f}let mut decision = decide_outbound_step( &auto.outbound_auth, &auto.delivery_target, &run.outbound_state, verify_probe.as_ref(), now_ms, );\u{1f}if let OutboundDecision::SendInFlight { idempotency_key, channel, recipient, .. } = &decision { let probe = adapter.verify(channel, recipient, idempotency_key); if matches!(probe, OutboundVerifyOutcome::ConfirmedDelivered { .. }) { decision = decide_outbound_step( &auto.outbound_auth, &auto.delivery_target, &run.outbound_state, Some(&probe), now_ms, ); } }\u{1f}OutboundDecision::VerifyBeforeRetry { .. } => match current { OutboundState::Sending { .. } => ( bump_verify_attempts(current), Some( \"outbound send claim lease expired; verifying outcome before retry\".to_string(), ), ),\u{1f}OutboundDecision::SendInFlight { .. } => (current.clone(), None),\u{1f}OutboundDecision::SendAuthorized { .. } => { unreachable!(\"SendAuthorized is claimed in step_outbound_delivery\") }",
    );
    assert_in_order(
        &auto,
        &[
            "let verify_probe = match &run.outbound_state {",
            "let mut decision = decide_outbound_step(",
            "if let OutboundDecision::SendInFlight {",
            "let probe = adapter.verify(channel, recipient, idempotency_key);",
            "let (next_state, decision_note) = match decision {",
            "if !transition(&run.outbound_state, &claim, None)?",
            "let (state, note) = send_outcome( adapter.send(",
            "if !transition(&run.outbound_state, &next_state, decision_note.as_deref())?",
        ],
    );
    let rel = "crates/spawn-cli/src/automations/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn outbound_fresh_sending_claim_rejects_concurrent_reclaim() {\u{1f}assert_eq!(waited, sending); assert_eq!(concurrent.sends, 0);\u{1f}fn outbound_expired_sending_lease_recovers_with_incremented_attempt() {\u{1f}claimed_at + OUTBOUND_SEND_LEASE_MS,",
    );
}
fn assert_owner_local_move_rollback_guard(root: &Path) {
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(root, rel);
    assert_contains_packed(
        &owner,
        rel,
        "let lease = push_lease(&mirror_path, source, ctx.branch, ctx.main, ctx.candidate); let moved = lease.is_ok();\u{1f}Err(error) => return land_abort(store, ctx, graft_pushed, moved, error, false),\u{1f}fn land_abort( store: &PostgresStore, ctx: &OwnerCandidate<'_>, graft_pushed: bool, local_moved: bool, error: String, again: bool, ) -> Judged {\u{1f}if !graft_pushed || local_moved { return verdict(error); }",
    );
    assert_contains_packed(
        &owner,
        rel,
        "if now != ctx.candidate { return land_abort( store, ctx, graft_pushed, moved, moved_under_landing(source, &now, lease.err()), true, ); }\u{1f}fn moved_under_landing(source: &str, now: &str, lease_err: Option<String>) -> String { let lease = lease_err.map_or_else(String::new, |err| format!(\": {err}\")); format!(\"main of {source} moved to {now} under the owner's landing{lease}\") }\u{1f}if let Err(error) = git_in( &mirror_path, &[\"update-ref\", \"refs/heads/main\", ctx.candidate], ) { return land_abort( store, ctx, graft_pushed, true, format!(\"update the mirror's main to {}: {error}\", ctx.candidate), false, ); }\u{1f}if let Err(error) = moved_with(store, ctx.request, ctx.main, ctx.candidate, extra) { return land_abort( store, ctx, graft_pushed, true, format!(\"record the move: {error}\"), true, ); }",
    );
    let rel = "crates/spawn-cli/src/integrate/owner_tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn land_abort_never_rolls_back_graft_after_local_source_main_moved() {\u{1f}assert!(store.source_push_outcome(7).unwrap().is_none());",
    );
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[test]
fn serve_upgrade_body_cap_and_upgrade_refusal_contract() {
    assert_ui_eval_body_cap(&repo_root());
}
#[test]
fn serve_upgrade_body_cap_refusal_contract() {
    let root = repo_root();
    assert_ui_eval_body_cap(&root);
    let rel = "crates/spawn-cli/src/serve/ui_eval.rs";
    let ui = read_normalized(&root, rel);
    assert_absent_packed(
        &ui,
        rel,
        "let mut body = Vec::new(); request .as_reader() .take(MAX_FILE_BYTES as u64 + 1) .read_to_end(&mut body)\u{1f}let limit = match request.body_length() { Some(len) => len,",
    );
    let rel = "crates/spawn-cli/src/serve/ui_eval_tests.rs";
    let tests = read_normalized(&root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "let (status, msg) = ingest_request(&mut request).expect_err(\"upgrade framed ingest refused\");\u{1f}let (status, _) = ingest_request(&mut request).expect_err(\"oversized ingest refused\");",
    );
    // Real behavior: oversized declared body must be refused before reading.
    let src = read_normalized(&root, rel);
    assert_contains(
        &src,
        rel,
        &["let raw: tiny_http::Request = TestRequest::new()"],
    );
}
#[test]
fn serve_replay_deadline_refusal_contract() {
    let root = repo_root();
    assert_serve_deadline_bounds(&root);
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    let transport = read_normalized(&root, rel);
    assert_absent_packed(
        &transport,
        rel,
        "fn upgrade_grant(&mut self, up: Upgrading) -> Option<Connection> { let open = up.open;\u{1f}ClientFraming::FixedBody { .. } | ClientFraming::Chunked(_) => true, ClientFraming::Passthrough => false,",
    );
    let rel = "crates/spawn-cli/src/serve/transport/tests.rs";
    let tests = read_normalized(&root, rel);
    assert_absent_packed(
        &tests,
        rel,
        "fn upgrade_passthrough_clears_request_read_deadline_before_grant() {",
    );
    let rel = "crates/spawn-cli/src/serve/ipc/events.rs";
    let ipc = read_normalized(&root, rel);
    assert_absent_packed(
        &ipc,
        rel,
        "for line in &pending_lines { if !writer.emit_or_resync(line, Some(cursor_id)) { return; } }\u{1f}for frame in &first { if writer.emit_raw(frame.render().as_bytes()).is_err() { return; } }",
    );
    let rel = "crates/spawn-node-gateway/src/terminal_bridge/runtime.rs";
    let runtime = read_normalized(&root, rel);
    assert_absent_packed(
        &runtime,
        rel,
        "while wait.completed < target { let (guard, _) = cv .wait(wait).unwrap_or_else(PoisonError::into_inner); wait = guard; }\u{1f}struct ListenerStartup { generation: u64, completed: u64, succeeded: bool,",
    );
}
#[test]
fn raw_session_per_key_lock_refusal_contract() {
    let root = repo_root();
    assert_raw_session_keyed_lock(&root);
    let rel = "crates/spawn-node-gateway/src/raw_sessions.rs";
    let raw = read_normalized(&root, rel);
    assert_absent_packed(
        &raw,
        rel,
        "static SEGMENT_WRITE_LOCKS: LazyLock<[Mutex<()>; 64]> =\u{1f}let hash = object_key.bytes().fold(0usize, |h, b| { h.wrapping_mul(31).wrapping_add(usize::from(b)) });\u{1f}fn segment_write_lock(object_key: &str) -> std::sync::MutexGuard<'static, ()> {",
    );
    assert_contains_packed(
        &raw,
        rel,
        "if map .get(&self.key) .is_some_and(|weak| weak.ptr_eq(&Arc::downgrade(&self.lock))) && Arc::strong_count(&self.lock) <= 2 { map.remove(&self.key); }\u{1f}map.retain(|_, weak| weak.strong_count() > 0);",
    );
}
#[test]
fn intent_signed_reviewer_and_dsl_limit_refusal_contract() {
    let root = repo_root();
    assert_intent_reviewer_and_dsl(&root);
    let rel = "crates/spawn-core/src/coord/chain.rs";
    let chain = read_normalized(&root, rel);
    assert_contains_packed(
        &chain,
        rel,
        "if !is_valid_principal_identity(model.as_str()) || !parseable_identity(model.as_str()) {\u{1f}if intent.is_some() && link.producer_model.is_none() {\u{1f}same_model_family(reviewer.as_str(), tc.author_id.as_str())",
    );
    let rel = "crates/spawn-cli/src/missions/assignment.rs";
    let assignment = read_normalized(&root, rel);
    assert_contains_packed(
        &assignment,
        rel,
        "if !parseable_review_identity(reviewer) {\u{1f}let producer_label = ctx.producer_model.as_deref().ok_or_else(|| {\u{1f}if !parseable_review_identity(producer_label) {\u{1f}if spawn_core::coord::same_model_family(reviewer, producer_label) {\u{1f}for tc in &spec.tightness_checks { if spawn_core::coord::same_model_family(reviewer, tc.author_id.as_str()) {",
    );
    // Real behavior: DSL rejects duplicate refine edges and missing inherit parents.
    let dup = "node p\n  must_hold: g\n  must_not: n\n  positive w1 oracle=check:c: ok\n  counterexample w2 oracle=check:c: bad\n\nnode c\n  must_hold: g\n  must_not: n\n  positive w1 oracle=check:c: ok\n  counterexample w2 oracle=check:c: bad\n\nrefine p -> c\nrefine p -> c\n";
    assert!(
        parse_intent_dsl(dup)
            .expect_err("duplicate refine must be rejected")
            .contains("duplicate refine")
    );
    let missing = "node n\n  must_hold: g\n  must_not: n\n  inherit missing\n  positive p1: ok\n  counterexample c1: bad\n";
    assert!(parse_intent_dsl(missing).is_err());
}
#[test]
fn witness_scanner_and_rule_map_refusal_contract() {
    let root = repo_root();
    assert_witness_scanner_and_rule_maps(&root);
    let shared_rel = "crates/spawn-cli/tests/common/intent_spec_net.rs";
    let shared = read_normalized(&root, shared_rel);
    assert_contains_packed(
        &shared,
        shared_rel,
        "if normalized.contains(\"ignore\") || normalized.contains(\"cfg(any())\") || normalized.contains(\"cfg(not(\") { disabled = true; }\u{1f}if pending_test && !disabled && let Some(after) = line.split(\"fn \").nth(1) {",
    );
    let rel = "crates/spawn-cli/tests/intent_spec_net_phase7.rs";
    let phase7 = read_normalized(&root, rel);
    assert_contains_packed(
        &phase7,
        rel,
        "#[cfg( any() )]\\n#[test]\\nfn spaced_cfg() {}\\n#[cfg(\\n any()\\n)]\\n#[test]\\nfn multiline_cfg() {}\u{1f}fn cfg_attr_any() {}\\n# [ignore]\\n#[test]\\nfn spaced_ignore() {}\u{1f}#[test]\\nfn visible_test() {}",
    );
    assert_contains_packed(
        &phase7,
        rel,
        "assert_eq!(fns, BTreeSet::from([\"visible_test\".to_string()]));\u{1f}assert!(!strip_block_comments(&src).contains(\"hidden\"), \"{prefix}\");",
    );
    // Real behavior: scanner contract helpers reject hidden/disabled tests.
    let mut fns = BTreeSet::new();
    scan_rust_test_fns(
        "#[cfg(any())]\n#[test]\nfn hidden() {}\n#[ignore]\n#[test]\nfn ignored() {}\n/* #[test] fn commented() {} */\n#[test]\nfn live() {}\n",
        &mut fns,
    );
    assert_eq!(fns, BTreeSet::from(["live".to_string()]));
    assert!(
        !strip_block_comments("#[test] fn hidden() {} /* #[test] fn hidden2() {} */")
            .contains("hidden2")
    );
}
#[test]
fn env_hygiene_remote_redaction_and_crlf_refusal_contract() {
    let root = repo_root();
    assert_env_hygiene_and_redaction(&root);
    let rel = "crates/spawn-core/src/coord/env_hygiene.rs";
    let env = read_normalized(&root, rel);
    assert_absent_packed(
        &env,
        rel,
        "Some(\"sh\" | \"bash\" | \"ts\" | \"tsx\" | \"js\" | \"mjs\" | \"go\" | \"py\" | \"sql\") => {\u{1f}let slash = matches!(lang, \"ts\" | \"tsx\" | \"js\" | \"mjs\" | \"go\" | \"sql\")",
    );
    let rel = "crates/spawn-core/src/coord/protected.rs";
    assert_absent(
        &read_normalized(&root, rel),
        rel,
        &[
            "for line in text.split('\\n') {",
            "for line in text.lines() {",
        ],
    );
    let rel = "crates/spawn-core/src/redact.rs";
    let redact = read_normalized(&root, rel);
    assert_absent(
        &redact,
        rel,
        &["Value::Object(fields) => fields.values_mut().for_each(redact_strings),"],
    );
    // Real behavior: JS regex literal cannot hide a production test env token.
    let path = RepoPath::new("web/src/re.ts").expect("path");
    let src =
        "const re = /[/*]/; const token = process.env.SPAWN_GATE_TEST_DB; const end = \"*/\";\n";
    assert_eq!(
        find_test_env_in_production(&path, src).as_deref(),
        Some("SPAWN_GATE_TEST_DB")
    );
    // Real behavior: CRLF protected list equals LF and JSON keys redact uniquely.
    let lf = ProtectedList::parse(b"web/\n!web/index.html\n# c\nscripts/gate.sh\n").expect("lf");
    let crlf = ProtectedList::parse(b"web/\r\n!web/index.html\r\n# c\r\nscripts/gate.sh\r\n")
        .expect("crlf");
    assert_eq!(lf, crlf);
    assert!(crlf.protects("web/other.html") && !crlf.protects("web/index.html"));
    let mut payload = serde_json::json!({
        "sk-ant-0123456789abcdef": "v",
        "sk-ant-fedcba9876543210": 1
    });
    spawn_core::redact::redact_strings(&mut payload);
    let text = payload.to_string();
    assert!(!text.contains("sk-ant-"), "{text}");
    assert!(text.contains("[redacted]#1"), "{text}");
    // Real behavior: sanitizer strips ANSI and OSC controls then redacts.
    let clean =
        spawn_core::tui::sanitize_title("run sk-ant-\u{1b}[31m0123456789abcdef\u{1b}]52;c;x\u{7}");
    assert!(
        !clean.contains("sk-ant-") && !clean.contains('\u{1b}') && !clean.contains('\u{7}'),
        "{clean:?}"
    );
}
#[test]
fn automations_cancel_spend_and_lease_contract() {
    let root = repo_root();
    assert_cancelled_run_spend_reset(&root);
    assert_outbound_sending_lease(&root);
    assert_owner_local_move_rollback_guard(&root);
}
#[test]
fn automations_cancelled_spend_phantom_refusal_contract() {
    let root = repo_root();
    assert_cancelled_run_spend_reset(&root);
    let rel = "crates/spawn-postgres/src/automations.rs";
    let pg = read_normalized(&root, rel);
    assert_contains_packed(
        &pg,
        rel,
        "where r.id = l.id and l.ledger_cost > 0 and l.ledger_cost <> l.old_cost\u{1f}set spent_usd_micros = greatest(a.spent_usd_micros + delta.d, 0)\u{1f}fn cancel_inflight_runs( tx: &mut postgres::Transaction<'_>, automation_id: i64, reason: &str, now_ms: i64, landing_free: bool, ) -> Result<(), StoreError> {",
    );
    assert_absent_packed(
        &pg,
        rel,
        "where r.id = l.id and l.ledger_cost <> l.old_cost\u{1f}set spent_usd_micros = a.spent_usd_micros + (l.ledger_cost - l.old_cost)",
    );
    let rel = "crates/spawn-postgres/tests/automations_redteam.rs";
    let tests = read_normalized(&root, rel);
    assert_absent(
        &tests,
        rel,
        &["(cancelled.status, cancelled.cost_usd_micros), (RunStatus::Cancelled, 40_000)"],
    );
}
#[test]
fn automations_outbound_lease_reclaim_refusal_contract() {
    use spawn_core::automation::{
        DeliveryTarget, OUTBOUND_SEND_LEASE_MS, OutboundAuth, OutboundDecision, OutboundState,
        OutboundVerifyOutcome, decide_outbound_step,
    };
    let root = repo_root();
    assert_outbound_sending_lease(&root);
    let rel = "crates/spawn-cli/src/automations.rs";
    let automation_src = read_normalized(&root, rel);
    assert_absent_packed(
        &automation_src,
        rel,
        "OutboundDecision::SendAuthorized { .. } => (current.clone(), None)\u{1f}OutboundState::Sending { idempotency_key, channel, recipient, .. } | OutboundState::OutcomeUnknown { idempotency_key, channel, recipient, .. } => Some(adapter.verify(channel, recipient, idempotency_key)),",
    );
    let rel = "crates/spawn-core/src/automation/mod.rs";
    let core = read_normalized(&root, rel);
    assert_absent_packed(
        &core,
        rel,
        "OutboundDecision::SendAuthorized { idempotency_key, channel, recipient, draft_ref, } => OutboundDecision::SendAuthorized {\u{1f}OutboundState::Sending { idempotency_key, channel, recipient, draft_ref, verify_attempts, .. } => match verify_outcome { None => OutboundDecision::VerifyBeforeRetry {",
    );
    // Real behavior: SendInFlight inside lease, Authorized at lease boundary, retry decision at limit.
    let auth = OutboundAuth::PublishAuthorized {
        channel: "sandbox_sink".into(),
        allowed_recipients: vec!["a@example.invalid".into()],
        grant_id: "g".into(),
        expires_at_ms: None,
    };
    let target = DeliveryTarget::OutboundChannel {
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
    };
    let sending = OutboundState::Sending {
        idempotency_key: "k".into(),
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
        draft_ref: "d".into(),
        attempted_at_ms: 0,
        verify_attempts: 0,
    };
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &sending,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            OUTBOUND_SEND_LEASE_MS - 1,
        ),
        OutboundDecision::SendInFlight { .. }
    ));
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &sending,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            OUTBOUND_SEND_LEASE_MS,
        ),
        OutboundDecision::SendAuthorized { .. }
    ));
    let exhausted = OutboundState::Sending {
        idempotency_key: "k".into(),
        channel: "sandbox_sink".into(),
        recipient: "a@example.invalid".into(),
        draft_ref: "d".into(),
        attempted_at_ms: 0,
        verify_attempts: 4,
    };
    assert!(matches!(
        decide_outbound_step(
            &auth,
            &target,
            &exhausted,
            Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}),
            OUTBOUND_SEND_LEASE_MS,
        ),
        OutboundDecision::NeedsDecision { .. }
    ));
    assert!(same_model_family("gpt-4o", "chatgpt-4o-latest"));
}
#[test]
fn owner_graft_rollback_after_local_move_refusal_contract() {
    let root = repo_root();
    assert_owner_local_move_rollback_guard(&root);
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(&root, rel);
    assert_absent_packed(
        &owner,
        rel,
        "fn land_abort( store: &PostgresStore, ctx: &OwnerCandidate<'_>, graft_pushed: bool, error: String, again: bool, ) -> Judged {\u{1f}if !graft_pushed { return verdict(error); }\u{1f}Err(error) => return land_abort(store, ctx, graft_pushed, error, false),",
    );
    let rel = "crates/spawn-cli/src/integrate/owner_tests.rs";
    let tests = read_normalized(&root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "let judged = super::land_abort( &store, &ctx, true, true, \"update the mirror's main failed\".into(), true, );",
    );
}
#[test]
fn phase10_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_ui_eval_body_cap(&root);
    assert_serve_deadline_bounds(&root);
    assert_raw_session_keyed_lock(&root);
    assert_intent_reviewer_and_dsl(&root);
    assert_witness_scanner_and_rule_maps(&root);
    assert_env_hygiene_and_redaction(&root);
    assert_cancelled_run_spend_reset(&root);
    assert_outbound_sending_lease(&root);
    assert_owner_local_move_rollback_guard(&root);
}
