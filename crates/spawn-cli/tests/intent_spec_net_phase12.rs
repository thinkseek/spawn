//! Phase-12 executable `.intent` spec-net oracle tests for production invariants:
//! serve-web-device-auth-upgrade-deadline-and-resize-clamp,
//! model-family-owner-automation-and-web-guard-invariants, and
//! web-storepoll-stable-clocks-and-slim-decoders.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real source contracts and real `spawn-core` behavior.
#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use intent_spec_net::{
    assert_absent_all, assert_contains_all, assert_new_specs_reject_mutations, assert_rule_map,
    read_normalized, repo_root, verify_new_specs,
};

use spawn_core::automation::{
    DeliveryTarget, OutboundAuth, OutboundDecision, OutboundState, OutboundVerifyOutcome,
    decide_outbound_step,
};
use spawn_core::coord::same_model_family;
use std::path::Path;

const NEW_SPECS: [(&str, &str); 3] = [
    (
        "spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent",
        "serve-web-device-auth-upgrade-deadline-and-resize-clamp",
    ),
    (
        "spec/intent/model-family-owner-automation-and-web-guard-invariants.intent",
        "model-family-owner-automation-and-web-guard-invariants",
    ),
    (
        "spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent",
        "web-storepoll-stable-clocks-and-slim-decoders",
    ),
];
#[rustfmt::skip]
const DEVICE_AUTH_HOLDS: &[&[&str]] = &[
    &["p_device_auth_can_mutate", "p_source_contract", "p_behavioral_oracle"],
    &["p_upgrade_prep_deadline", "p_upgrade_response_clears", "p_source_contract", "p_behavioral_oracle"],
    &["p_resize_clamp_unit", "p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const DEVICE_AUTH_MUST_NOT: &[&[&str]] = &[
    &["c_device_auth_gate_bypass"],
    &["c_upgrade_deadline_regression"],
    &["c_resize_unclamped"],
];
#[rustfmt::skip]
const MODEL_OWNER_WEB_HOLDS: &[&[&str]] = &[
    &["p_model_family_delimiters", "p_source_contract", "p_behavioral_oracle"],
    &["p_sending_confirmed_first", "p_owner_landing_message", "p_automation_sending_guard", "p_guardrail_ledger_spend", "p_source_contract", "p_behavioral_oracle"],
    &["p_source_contract", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const MODEL_OWNER_WEB_MUST_NOT: &[&[&str]] = &[
    &["c_model_family_delimiter_bypass"],
    &["c_owner_automation_spend_lease_bypass"],
    &["c_web_guard_leak"],
];
#[rustfmt::skip]
const STOREPOLL_HOLDS: &[&[&str]] = &[
    &["p_storepoll_stability", "p_behavioral_oracle"],
    &["p_isolated_clocks", "p_behavioral_oracle"],
    &["p_slim_decoders", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const STOREPOLL_MUST_NOT: &[&[&str]] = &[
    &["c_storepoll_churn"],
    &["c_clock_parent_rerender"],
    &["c_decoder_dead_code"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/serve-web-device-auth-upgrade-deadline-and-resize-clamp.intent" => (DEVICE_AUTH_HOLDS, DEVICE_AUTH_MUST_NOT),
        "spec/intent/model-family-owner-automation-and-web-guard-invariants.intent" => (MODEL_OWNER_WEB_HOLDS, MODEL_OWNER_WEB_MUST_NOT),
        "spec/intent/web-storepoll-stable-clocks-and-slim-decoders.intent" => (STOREPOLL_HOLDS, STOREPOLL_MUST_NOT),
        other => panic!("unexpected spec {other}"),
    }
}
#[test]
fn phase12_new_specs_verify_and_anchor_every_rule() {
    verify_new_specs(&NEW_SPECS, |label, node| {
        let (holds, must_nots) = witness_maps(label);
        assert_rule_map(label, node, holds, must_nots);
    });
}

#[test]
fn phase12_specs_reject_adversarial_mutations_for_every_witness() {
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

#[rustfmt::skip]
fn assert_device_auth_can_mutate(root: &Path) {
    let rel = "web/src/components/DeviceAuthModal.tsx";
    let modal = read_normalized(root, rel);
    assert_contains_packed(
        &modal,
        rel,
        "const canMutate = Boolean(session?.can_mutate) && !readOnly;\u{1f}const bindAbortRef = useRef<AbortController | null>(null);\u{1f}const handleBindCurrentBrowser = async () => { if (bindingBrowser || !canMutate) return; bindAbortRef.current?.abort(); const controller = new AbortController(); bindAbortRef.current = controller; const isCurrent = () => mountedRef.current && !controller.signal.aborted;\u{1f}bindCurrentDeviceCookie( { label: bindLabel.trim() || defaultLabel, role: \"operator\", mint_new: false, }, controller.signal, );\u{1f}if (!isCurrent() || bind.kind === \"stale\") return;\u{1f}if (isCurrent() && authSame(epochBefore, syncBefore)) {\u{1f}if (bindAbortRef.current === controller) bindAbortRef.current = null;\u{1f}const handleRevoke = async (device: DeviceTokenRecord) => { if (revokingId || signOutBusy || !canMutate) return;\u{1f}{canMutate && session && !session.cookie_bound && session.principal !== \"local_owner\" && (",
    );
    assert_absent_packed(&modal, rel, "session && session.can_mutate && !session.cookie_bound");
}
#[rustfmt::skip]
fn assert_upgrade_prep_deadline(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    let transport = read_normalized(root, rel);
    assert_contains_packed(
        &transport,
        rel,
        "const UPGRADE_PREP_TIMEOUT: Duration = Duration::from_secs(18);\u{1f}const RESPONSE_PROBE_MAX: usize = 256;\u{1f}response_probe: Option<Vec<u8>>,\u{1f}fn update_request_read_deadline(&mut self, now: Instant) { if !self.awaiting_request_bytes() || self.response_probe.is_none() {\u{1f}fn observe_upgrade_response(&mut self, bytes: &[u8]) { if !matches!(self.framing, ClientFraming::Passthrough) { return; }\u{1f}let room = RESPONSE_PROBE_MAX.saturating_sub(probe.len());\u{1f}if let Some(nl) = probe.iter().position(|b| *b == b'\\n') {\u{1f}let status = line .strip_prefix(b\"HTTP/1.\") .and_then(|rest| rest.get(2..5))\u{1f}if status.is_some_and(|code| (200..1000).contains(&code)) { self.request_read_deadline = None; return; }\u{1f}self.observe_upgrade_response(&scratch[..read]);\u{1f}if head_done && matches!(self.framing, ClientFraming::Passthrough) { self.request_read_deadline = Some(now.checked_add(UPGRADE_PREP_TIMEOUT).unwrap_or(now)); }\u{1f}response_probe: Some(Vec::new()),",
    );
    let rel = "crates/spawn-cli/src/serve/transport/tests.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn upgrade_passthrough_keeps_request_read_deadline_until_grant() {\u{1f}assert_eq!( open.request_read_deadline, Some(base + UPGRADE_PREP_TIMEOUT) );\u{1f}fn upgrade_prep_deadline_survives_bridge_budget_then_expires() {\u{1f}fn non_101_upgrade_response_clears_prep_deadline() {\u{1f}assert_eq!(open.request_read_deadline, None);\u{1f}fn relayed(deadline: StreamDeadline, queued: &[u8]) -> (Open, TcpStream, TcpStream) {\u{1f}response_probe: Some(Vec::new()),",
    );
}
#[rustfmt::skip]
fn assert_resize_clamp(root: &Path) {
    let rel = "crates/spawn-cli/src/serve/attach.rs";
    let attach = read_normalized(root, rel);
    assert_contains_packed(
        &attach,
        rel,
        "const MIN_RESIZE_COLS: u16 = 2;\u{1f}const MAX_RESIZE_COLS: u16 = 500;\u{1f}const MIN_RESIZE_ROWS: u16 = 2;\u{1f}const MAX_RESIZE_ROWS: u16 = 200;\u{1f}fn clamp_resize_dims(cols: u16, rows: u16) -> (u16, u16) { ( cols.clamp(MIN_RESIZE_COLS, MAX_RESIZE_COLS), rows.clamp(MIN_RESIZE_ROWS, MAX_RESIZE_ROWS), ) }\u{1f}fn send_ready(&mut self) -> bool { let (cols, rows) = clamp_resize_dims(self.grid.cols, self.grid.rows); self.grid.cols = cols; self.grid.rows = rows;\u{1f}Ok(Some(HerdrAttachFrame::Resize { cols, rows })) => { let (cols, rows) = clamp_resize_dims(cols, rows);\u{1f}fn resize_dims_clamp_to_client_bounds() { assert_eq!(clamp_resize_dims(65535, 65535), (500, 200)); assert_eq!(clamp_resize_dims(0, 0), (2, 2)); }",
    );
    let rel = "web/src/terminalGeometry.ts";
    let geometry = read_normalized(root, rel);
    assert_contains_packed(
        &geometry,
        rel,
        "export const ATTACH_RESIZE_COLS_MIN = 2;\u{1f}export const ATTACH_RESIZE_COLS_MAX = 500;\u{1f}export const ATTACH_RESIZE_ROWS_MIN = 2;\u{1f}export const ATTACH_RESIZE_ROWS_MAX = 200;\u{1f}export const clampAttachGrid = (cols: number, rows: number): { cols: number; rows: number } => ({ cols: Math.min(ATTACH_RESIZE_COLS_MAX, Math.max(ATTACH_RESIZE_COLS_MIN, Math.round(cols))), rows: Math.min(ATTACH_RESIZE_ROWS_MAX, Math.max(ATTACH_RESIZE_ROWS_MIN, Math.round(rows))), });",
    );
    let rel = "web/src/agentAttach.ts";
    let agent = read_normalized(root, rel);
    assert_contains_packed(
        &agent,
        rel,
        "const grid = clampAttachGrid(raw.cols, raw.rows); return { type: \"ready\", mode: raw.mode, address: raw.address, ...grid };\u{1f}const grid = clampAttachGrid(raw.cols, raw.rows); return { type: \"size\", ...grid };",
    );
}
// ===========================================================================
// Spec 36: Model-family delimiters, owner/automation spend+lease, web guards
// ===========================================================================
#[rustfmt::skip]
fn assert_model_family_delimiters(root: &Path) {
    let rel = "crates/spawn-core/src/coord/intent.rs";
    let intent = read_normalized(root, rel);
    assert_contains_packed(
        &intent,
        rel,
        "part.split(|ch: char| !ch.is_ascii_alphanumeric()) .filter(|tok| !tok.is_empty())",
    );
    let rel = "crates/spawn-core/src/coord/tests/intent.rs";
    let tests = read_normalized(root, rel);
    assert_contains_packed(
        &tests,
        rel,
        "fn model_family_blocks_delimited_and_nested_self_review_bypasses() {\u{1f}(\"claude-opus-4\", \"claude@opus-4\"),\u{1f}(\"claude-opus-4\", \"claude+sonnet-4\"),\u{1f}(\"gpt-5\", \"gpt=5\"),",
    );
}
#[rustfmt::skip]
fn assert_owner_and_automation_invariants(root: &Path) {
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    let owner = read_normalized(root, rel);
    assert_contains_packed(
        &owner,
        rel,
        "fn moved_under_landing(source: &str, now: &str, lease_err: Option<String>) -> String { let lease = lease_err.map_or_else(String::new, |err| format!(\": {err}\")); format!(\"main of {source} moved to {now} under the owner's landing{lease}\") }\u{1f}moved, moved_under_landing(source, &now, lease.err()), true,",
    );
    let rel = "crates/spawn-cli/src/integrate/owner_tests.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "fn moved_under_landing_names_the_lease_error_only_when_the_lease_failed() {\u{1f}\"main of /s moved to c1 under the owner's landing\"\u{1f}\"main of /s moved to c1 under the owner's landing: stale lease\"",
    );
    let rel = "crates/spawn-core/src/automation/mod.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "if let Some(OutboundVerifyOutcome::ConfirmedDelivered { receipt_id }) = verify_outcome { return OutboundDecision::AlreadyDelivered { receipt_id: receipt_id.clone(), }; } let lease_active = now_ms >= *attempted_at_ms && now_ms .checked_sub(*attempted_at_ms) .is_some_and(|age| age < OUTBOUND_SEND_LEASE_MS); if lease_active { OutboundDecision::SendInFlight",
    );
    let rel = "crates/spawn-core/src/automation/schedule_tests.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "fn sending_lease_treats_negative_clock_skew_as_expired_and_checks_confirmed_delivery_first() {\u{1f}OutboundDecision::AlreadyDelivered { receipt_id: \"rcpt-1\".into() }",
    );
    let rel = "crates/spawn-cli/src/automations.rs";
    let automations = read_normalized(root, rel);
    assert_contains_packed(
        &automations,
        rel,
        "if let OutboundDecision::SendInFlight { idempotency_key, channel, recipient, .. } = &decision { let probe = adapter.verify(channel, recipient, idempotency_key); if matches!(probe, OutboundVerifyOutcome::ConfirmedDelivered { .. }) {\u{1f}OutboundDecision::VerifyBeforeRetry { .. } => match current { OutboundState::Sending { .. } => ( bump_verify_attempts(current), Some( \"outbound send claim lease expired; verifying outcome before retry\".to_string(), ), ),",
    );
    let rel = "crates/spawn-cli/src/automations/tests.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "fn outbound_fresh_sending_claim_rejects_concurrent_reclaim() {\u{1f}.human_automation(\"pause\", &json!({ \"id\": auto.id, \"reason\": \"hold\" }))\u{1f}assert_eq!(concurrent.sends, 0);",
    );
    let rel = "crates/spawn-postgres/src/automations.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "cancel_inflight_runs(&mut tx, automation_id, &safe_reason, now_ms, landing_free)?; refresh_automation_spend(&mut tx, automation_id)?;",
    );
    let rel = "crates/spawn-postgres/sql/automations.sql";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "-- Fold partial ledger debits from cancelled runs into run cost and shown spend. with ledger as (\u{1f}set cost_usd_micros = l.ledger_cost from ledger l where r.id = l.id and l.ledger_cost > 0 and l.ledger_cost <> l.old_cost\u{1f}update spawn_automations a set spent_usd_micros = greatest(a.spent_usd_micros + delta.d, 0) from delta where a.id = v_id;",
    );
    let rel = "crates/spawn-postgres/tests/automations_redteam.rs";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "fn automation_guardrail_stop_folds_partial_ledger_cost_into_spent() {\u{1f}assert_eq!(spent_usd(&store, mission_id), 256);",
    );
}
#[rustfmt::skip]
fn assert_web_guards(root: &Path) {
    let rel = "web/src/automations.ts";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "\"pending_publish\", \"sending\", \"outcome_unknown\"\u{1f}if (k === \"sending\") return { kind: k, idempotency_key: readText(o.idempotency_key), channel: readText(o.channel), recipient: readText(o.recipient), draft_ref: readText(o.draft_ref), attempted_at_ms: readNumber(o.attempted_at_ms), verify_attempts: readNumber(o.verify_attempts) };",
    );
    let rel = "web/src/components/automations/AutomationsView.tsx";
    assert_contains_packed(&read_normalized(root, rel), rel, "sending: [\"发送中\", \"sending\"],");
    let rel = "web/src/components/missions/DeliverableShowcase.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "useEffect(() => { setItems([]); const params = new URLSearchParams\u{1f}useEffect(() => { if (active && !media.some((item) => item.sha256 === active.sha256)) setActive(null); }, [active, media]);",
    );
    let rel = "web/src/components/missions/TaskPanel.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "setVerifyState({ kind: \"idle\" }); setReviseOpen(false); setReviseReason(\"\");",
    );
    let rel = "web/src/framework/store.ts";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "victim ??= this.missingSnapshots.keys().next().value; if (victim !== undefined) this.missingSnapshots.delete(victim);",
    );
    let rel = "web/src/stream.ts";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "if (this.authEpochValue() !== epoch) { controller.abort(); this.cursor = null;\u{1f}const abandon = () => { void reader.cancel().catch(() => undefined); controller.abort(); };\u{1f}if (stale()) { abandon(); return QUIET_FAILURE; }",
    );
}
// ===========================================================================
// Spec 37: Web useStorePoll stability, isolated 1Hz clocks, slim decoders
// ===========================================================================
#[rustfmt::skip]
fn assert_storepoll_stability(root: &Path) {
    let rel = "web/src/storePoll.ts";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "const specKey = `${intervalMs}\\u0000${sseIntervalMs}\\u0000${liveTopicsKey}`;\u{1f}specKey: string;\u{1f}const subscribe = useCallback( (onChange: () => void) => appStore.subscribe(onChange, storeKey), [storeKey], );\u{1f}activeHolderRef.current = { storeKey, specKey, holder };\u{1f}if (active && active.storeKey === storeKey) active.holder.load = load; }, [storeKey, load]);\u{1f}if (!active || active.storeKey !== storeKey || active.specKey === specKey) return; active.specKey = specKey;\u{1f}return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);",
    );
}
#[rustfmt::skip]
fn assert_isolated_clocks(root: &Path) {
    let rel = "web/src/components/hardware/NodeFleetSection.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "export function SeenAgo({ ms, locale }: { ms: number | null; locale: Locale }) { useNow(1_000); return ms === null || !Number.isFinite(ms) || ms <= 0 ? tr(locale, \"从未上报\", \"never seen\") : relativeTime(ms, locale); }\u{1f}{t(\"上报\", \"seen\")} <SeenAgo ms={node.last_seen_ms} locale={locale} />",
    );
    let rel = "web/src/components/hardware/HardwareView.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "function LiveHostPressureBanner(p: { nodes: readonly HardwareNode[]; locale: Locale; canMutate: boolean; }) { const now = useNow(1_000); return <HostPressureBanner nodes={p.nodes} now={now} locale={p.locale} canMutate={p.canMutate} />; }\u{1f}<LiveHostPressureBanner nodes={data.nodes} locale={locale} canMutate={!readOnly} />\u{1f}{t(\"心跳\", \"seen\")} <SeenAgo ms={node.last_seen_ms} locale={locale} />",
    );
    let rel = "web/src/components/home/Home.tsx";
    assert_contains_packed(
        &read_normalized(root, rel),
        rel,
        "function SinceAge({ ms, locale }: { ms: number; locale: Locale }) { useNow(1_000); return sinceText(ms, locale); }\u{1f}const HandlerBadge = ({ disp }: { disp: { label: string; tone: \"ok\" | \"info\" | \"wait\" | \"fail\" } }) => ( <span className={cx(\"inline-flex shrink-0 items-center rounded px-1.5 py-0.5 text-micro font-medium ring-1 ring-inset\", recoveryToneClass(disp.tone))}> {disp.label} </span> );\u{1f}const AutoRetryHandlerBadge = ({ handler, locale }: { handler: Extract<HandlerKind, { kind: \"auto_retry\" }>; locale: Locale }) => ( <HandlerBadge disp={handlerDisplay(handler, locale, useNow(1_000))} /> );\u{1f}<AutoRetryHandlerBadge handler={task.handler} locale={locale} />\u{1f}<HandlerBadge disp={handlerDisplay(task.handler, locale, 0)} />\u{1f}<SinceAge ms={oldestMs} locale={locale} />\u{1f}<SinceAge ms={task.since_ms} locale={locale} />",
    );
}
#[rustfmt::skip]
fn assert_slim_decoders(root: &Path) {
    let rel = "web/src/framework/decoders.ts";
    let decoders = read_normalized(root, rel);
    assert_contains_packed(
        &decoders,
        rel,
        "export const MAX_DECODE_DEPTH = 128;\u{1f}export const decode = <T>(decoder: Decoder<T>, raw: unknown): T => decoder(raw, rootContext());\u{1f}export function tryDecode<T>(decoder: Decoder<T>, raw: unknown): DecodeResult<T> {\u{1f}export const decodeOrNull =\u{1f}export const decodeFiniteNumber: Decoder<number> = (raw, ctx) => typeof raw === \"number\" && Number.isFinite(raw) ? raw : fail(ctx, `expected finite number, got ${typeName(raw)}`);\u{1f}export const decodeRecord: Decoder<Record<string, unknown>> = (raw, ctx) => {\u{1f}if (ctx.depth >= MAX_DECODE_DEPTH) fail(ctx, `nesting exceeds depth ${MAX_DECODE_DEPTH}`);",
    );
    assert_absent_packed(
        &decoders,
        rel,
        "describeValue\u{1f}decodeOrDefault\u{1f}wireStringIssue\u{1f}decodeString\u{1f}decodeWireString\u{1f}decodeSafeInt\u{1f}decodeBoolean\u{1f}decodeNull\u{1f}decodeArray\u{1f}decodeNullable\u{1f}decodeOptional\u{1f}decodeLiteral\u{1f}decodeShape\u{1f}decodeTaggedUnion\u{1f}childContext\u{1f}TaggedVariant",
    );
}
// ===========================================================================
// Witness contract oracles
// ===========================================================================
#[rustfmt::skip]
#[test]
fn device_auth_can_mutate_and_bind_abort_contract() {
    assert_device_auth_can_mutate(&repo_root());
}
#[rustfmt::skip]
#[test]
fn device_auth_upgrade_deadline_and_resize_clamp_source_contract() {
    let root = repo_root();
    assert_device_auth_can_mutate(&root);
    assert_upgrade_prep_deadline(&root);
    assert_resize_clamp(&root);
}
#[rustfmt::skip]
#[test]
fn device_auth_upgrade_deadline_and_resize_clamp_refusal_contract() {
    let root = repo_root();
    assert_device_auth_can_mutate(&root);
    assert_upgrade_prep_deadline(&root);
    assert_resize_clamp(&root);
    let rel = "web/src/components/DeviceAuthModal.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "session && session.can_mutate && !session.cookie_bound");
    let rel = "crates/spawn-cli/src/serve/transport.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "if !self.awaiting_request_bytes() { self.request_read_deadline = None; } else if self.request_read_deadline.is_none() { self.request_read_deadline = Some(now.checked_add(self.request_read_timeout).unwrap_or(now)); }");
    let rel = "crates/spawn-cli/src/serve/attach.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "fn send_ready(&mut self) -> bool { self.grid.ready_sent = true;");
    let rel = "web/src/agentAttach.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "return { type: \"ready\", mode: raw.mode, address: raw.address, cols: raw.cols, rows: raw.rows };\u{1f}return { type: \"size\", cols: raw.cols, rows: raw.rows };");
}
#[rustfmt::skip]
#[test]
fn model_family_owner_automation_and_web_guard_source_contract() {
    let root = repo_root();
    assert_model_family_delimiters(&root);
    assert_owner_and_automation_invariants(&root);
    assert_web_guards(&root);
    for (a, b) in [("claude-opus-4", "claude@opus-4"), ("claude-opus-4", "claude+sonnet-4"), ("gpt-5", "gpt=5")] {
        assert!(same_model_family(a, b), "{a} vs {b} must share a family");
    }
    assert!(same_model_family("claude-sonnet-4", "claude/gemini-3-pro"));
    assert!(!same_model_family("claude-sonnet-4", "google/gemini-3-pro"));
    let auth = OutboundAuth::PublishAuthorized { channel: "sandbox_sink".into(), allowed_recipients: vec!["a@example.invalid".into()], grant_id: "g".into(), expires_at_ms: None };
    let target = DeliveryTarget::OutboundChannel { channel: "sandbox_sink".into(), recipient: "a@example.invalid".into() };
    let sending = OutboundState::Sending { idempotency_key: "k".into(), channel: "sandbox_sink".into(), recipient: "a@example.invalid".into(), draft_ref: "d".into(), attempted_at_ms: 1_000, verify_attempts: 0 };
    let confirmed = OutboundVerifyOutcome::ConfirmedDelivered { receipt_id: "rcpt-1".into() };
    assert_eq!(decide_outbound_step(&auth, &target, &sending, Some(&confirmed), 1_000), OutboundDecision::AlreadyDelivered { receipt_id: "rcpt-1".into() });
    assert!(matches!(decide_outbound_step(&auth, &target, &sending, None, 999), OutboundDecision::VerifyBeforeRetry { .. }));
    assert!(matches!(decide_outbound_step(&auth, &target, &sending, Some(&OutboundVerifyOutcome::ConfirmedNotDelivered {}), 999), OutboundDecision::SendAuthorized { .. }));
    assert!(matches!(decide_outbound_step(&auth, &target, &sending, None, 1_001), OutboundDecision::SendInFlight { .. }));
}
#[rustfmt::skip]
#[test]
fn model_family_owner_automation_and_web_guard_refusal_contract() {
    let root = repo_root();
    assert_model_family_delimiters(&root);
    assert_owner_and_automation_invariants(&root);
    assert_web_guards(&root);
    let rel = "crates/spawn-core/src/coord/intent.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "part.split(|ch: char| matches!(ch, '-' | '_' | '.' | ':' | '/') || ch.is_whitespace())");
    let rel = "crates/spawn-cli/src/integrate/owner.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "format!( \"main of {source} moved to {now} under the owner's landing: {}\", lease.err().unwrap_or_default() )");
    let rel = "crates/spawn-core/src/automation/mod.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "if now_ms.saturating_sub(*attempted_at_ms) < OUTBOUND_SEND_LEASE_MS {");
    let rel = "crates/spawn-cli/src/automations.rs";
    assert_absent_packed(&read_normalized(&root, rel), rel, "if now_ms.saturating_sub(*attempted_at_ms) < OUTBOUND_SEND_LEASE_MS {");
    let rel = "web/src/automations.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "[\"not_required\", \"draft_ready\", \"pending_publish\", \"outcome_unknown\", \"verified_published\", \"publish_blocked\"]");
    let rel = "web/src/components/missions/DeliverableShowcase.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "useEffect(() => { const params = new URLSearchParams({ limit: taskId ? \"16\" : \"24\" });");
    let rel = "web/src/components/missions/TaskPanel.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "setVerifyState({ kind: \"idle\" }); }, [taskIdentity]);");
    let rel = "web/src/framework/store.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "for (const key of this.missingSnapshots.keys()) { if (this.listeners.has(key)) continue; this.missingSnapshots.delete(key); break; }");
    let rel = "web/src/stream.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "if (stale()) return QUIET_FAILURE;");
}
#[rustfmt::skip]
#[test]
fn web_storepoll_stability_source_contract() {
    assert_storepoll_stability(&repo_root());
}
#[rustfmt::skip]
#[test]
fn web_isolated_clocks_source_contract() {
    assert_isolated_clocks(&repo_root());
}
#[rustfmt::skip]
#[test]
fn web_slim_decoders_source_contract() {
    assert_slim_decoders(&repo_root());
}
#[rustfmt::skip]
#[test]
fn web_storepoll_clock_decoder_refusal_contract() {
    let root = repo_root();
    assert_storepoll_stability(&root);
    assert_isolated_clocks(&root);
    assert_slim_decoders(&root);
    let rel = "web/src/storePoll.ts";
    assert_absent_packed(&read_normalized(&root, rel), rel, "}, [storeKey, load, intervalMs, sseIntervalMs, liveTopicsKey, enabled]);\u{1f}return useSyncExternalStore( (onChange) => appStore.subscribe(onChange, storeKey), getSnapshot, getSnapshot, );");
    let rel = "web/src/components/hardware/HardwareView.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "{t(\"上报\", \"seen\")} {agoText(node.last_seen_ms, locale)}\u{1f}{t(\"心跳\", \"seen\")} {agoText(node.last_seen_ms, locale)}\u{1f}<HostPressureBanner nodes={data.nodes} now={now} locale={locale} canMutate={!readOnly} />");
    let rel = "web/src/components/home/Home.tsx";
    assert_absent_packed(&read_normalized(&root, rel), rel, "const disp = task.handler ? handlerDisplay(task.handler, locale, now) : null;\u{1f}{oldestMs !== null && ` ${sinceText(oldestMs, locale)}`}\u{1f}{task.since_ms !== null && ` ${sinceText(task.since_ms, locale)}`}");
}
#[rustfmt::skip]
#[test]
fn phase12_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_device_auth_can_mutate(&root);
    assert_upgrade_prep_deadline(&root);
    assert_resize_clamp(&root);
    assert_model_family_delimiters(&root);
    assert_owner_and_automation_invariants(&root);
    assert_web_guards(&root);
    assert_storepoll_stability(&root);
    assert_isolated_clocks(&root);
    assert_slim_decoders(&root);
}
