//! Phase-19 executable `.intent` spec-net oracle tests for production invariants:
//! web-prototype-key-guard-and-own-dictionary-invariants,
//! feature-observe-bounded-parallel-probes-and-order-preservation, and
//! model-relay-pool-single-pass-json-and-circuit-breaker.
//!
//! Verifies all 64 workspace `.intent` specifications through the real
//! `spawn-core` DSL compiler/verifier, asserts every witness anchors a real
//! test oracle, enforces real `#[test]` oracles for the three new specs,
//! rejects adversarial mutations of them, and exercises their invariants against
//! real Web prototype-key guards, bounded parallel feature probes, and the
//! newline-safe model-relay pool, JSON parsing, and circuit breaker behavior.

#[path = "common/intent_spec_net.rs"]
mod intent_spec_net;

use intent_spec_net::{
    assert_absent_all, assert_contains_all, assert_new_specs_reject_mutations, assert_rule_map,
    read_normalized, repo_root, verify_new_specs,
};

use std::path::Path;
use std::process::Command;

const NEW_SPECS: [(&str, &str); 3] = [
    (
        "spec/intent/web-prototype-key-guard-and-own-dictionary-invariants.intent",
        "web-prototype-key-guard-and-own-dictionary-invariants",
    ),
    (
        "spec/intent/feature-observe-bounded-parallel-probes-and-order-preservation.intent",
        "feature-observe-bounded-parallel-probes-and-order-preservation",
    ),
    (
        "spec/intent/model-relay-pool-single-pass-json-and-circuit-breaker.intent",
        "model-relay-pool-single-pass-json-and-circuit-breaker",
    ),
];
#[rustfmt::skip]
const WEB_HOLDS: &[&[&str]] = &[
    &["p_web_guard_source", "p_web_guard_behavior", "p_behavioral_oracle"],
    &["p_web_guard_source", "p_web_guard_behavior", "p_behavioral_oracle"],
    &["p_web_tests", "p_web_guard_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const WEB_MUST_NOT: &[&[&str]] = &[
    &["c_lookup_bypass"],
    &["c_index_proto_bypass"],
    &["c_lookup_bypass", "c_index_proto_bypass"],
];
#[rustfmt::skip]
const PROBE_HOLDS: &[&[&str]] = &[
    &["p_parallel_source", "p_parallel_unit", "p_behavioral_oracle"],
    &["p_parallel_source", "p_parallel_unit", "p_behavioral_oracle"],
    &["p_parallel_unit", "p_parallel_source", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const PROBE_MUST_NOT: &[&[&str]] = &[
    &["c_parallel_unbounded"],
    &["c_parallel_disorder"],
    &["c_parallel_unbounded", "c_parallel_disorder"],
];
#[rustfmt::skip]
const RELAY_HOLDS: &[&[&str]] = &[
    &["p_relay_pool_source", "p_relay_pool_behavior", "p_relay_behavior", "p_behavioral_oracle"],
    &["p_relay_pool_source", "p_relay_pool_behavior", "p_relay_behavior", "p_behavioral_oracle"],
    &["p_relay_pool_source", "p_relay_pool_behavior", "p_relay_behavior", "p_behavioral_oracle"],
];
#[rustfmt::skip]
const RELAY_MUST_NOT: &[&[&str]] = &[
    &["c_relay_pool_bypass"],
    &["c_relay_parse_bypass"],
    &["c_relay_breaker_bypass"],
];
#[rustfmt::skip]
fn witness_maps(label: &str) -> (&'static [&'static [&'static str]], &'static [&'static [&'static str]]) {
    match label {
        "spec/intent/web-prototype-key-guard-and-own-dictionary-invariants.intent" => (WEB_HOLDS, WEB_MUST_NOT),
        "spec/intent/feature-observe-bounded-parallel-probes-and-order-preservation.intent" => (PROBE_HOLDS, PROBE_MUST_NOT),
        "spec/intent/model-relay-pool-single-pass-json-and-circuit-breaker.intent" => (RELAY_HOLDS, RELAY_MUST_NOT),
        other => panic!("unexpected spec {other}"),
    }
}
#[test]
fn phase19_new_specs_verify_and_anchor_every_rule() {
    verify_new_specs(&NEW_SPECS, |label, node| {
        let (holds, must_nots) = witness_maps(label);
        assert_rule_map(label, node, holds, must_nots);
    });
}

#[test]
fn phase19_specs_reject_adversarial_mutations_for_every_witness() {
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

#[rustfmt::skip]
fn run_node(root: &Path, script: &str, label: &str) {
    let output = Command::new("node").args(["--input-type=module", "--eval", script]).current_dir(root).output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("{label}: spawn node: {error}"),
    };
    assert!(output.status.success(), "{label}: node failed: status={:?}\nstdout:\n{}\nstderr:\n{}", output.status, String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}
#[rustfmt::skip]
fn run_python(root: &Path, script: &str, label: &str) {
    let output = Command::new("python3").args(["-I", "-c", script]).current_dir(root).output();
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => panic!("{label}: spawn python3: {error}"),
    };
    assert!(output.status.success(), "{label}: python failed: status={:?}\nstdout:\n{}\nstderr:\n{}", output.status, String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}
// ===========================================================================
// Spec 56: Web prototype-key dictionary guards and own-property indexes
// ===========================================================================
const WEB_GUARD_BEHAVIOR_SCRIPT: &str = r#"
import assert from "node:assert/strict";
import path from "node:path";
import { pathToFileURL } from "node:url";
const imp = async (p) => import(pathToFileURL(path.resolve(p)).href);
const [ED, CMD, AP, HO, I18, FC, MT, CO, SC, AU, CT, FE, FD, SP] = await Promise.all([
  imp("web/src/features-graph/edges.ts"), imp("web/src/commands.ts"), imp("web/src/agentPage.ts"),
  imp("web/src/home.ts"), imp("web/src/i18n.ts"), imp("web/src/featureCoverage.ts"),
  imp("web/src/missionTimeline.ts"), imp("web/src/cost.ts"), imp("web/src/scorecard.ts"),
  imp("web/src/automations.ts"), imp("web/src/causalTrace.ts"), imp("web/src/features.ts"),
  imp("web/src/fleetDecisions.ts"), imp("web/src/features-graph/spine.ts"),
]);
const keys = ["constructor", "toString", "__proto__", "valueOf"];
for (const key of keys) {
  assert.equal(CMD.principalWords(key, "zh"), key);
  assert.equal(CMD.commandSummary("key", key), key);
  assert.equal(AP.judgementLine({ judge: "rules", state: key, reason: null, rules_state: null, attention: false }, (r) => r, "zh"), `规则: ${key.toLowerCase()}`);
  assert.equal(AP.judgementLine({ judge: "rules", state: "working", reason: key, rules_state: null, attention: false }, (r) => r, "en"), `Rules: working · ${key}`);
  assert.equal(HO.taskLabelText(key, "zh"), key);
  assert.equal(HO.localizeEscalationLabel(key, "zh"), key);
  assert.equal(HO.escalationTitle(key, "zh"), key);
  assert.equal(I18.navLabel(key, "en"), key);
  assert.equal(I18.trKey("en", { a: ["甲", "A"] }, key), key);
  assert.equal(FE.sourceLabel({ kind: key, ref: `${key}:x`, native: true, url: null }), `${key} x`);
  assert.equal(FD.windowWords(key), key);
  assert.equal(SC.partLabel(key, "zh"), key.replace(/_/g, " "));
  assert.equal(CT.verdictTone(key), "muted");
  assert.equal(MT.verdictColor(key), "var(--muted-foreground)");
  assert.equal(ED.getSharedCoOwners({ fileToFeatures: {} }, key, "x").length, 0);
  assert.ok(SP.spineWorkSignalText({ kind: "active_owner", taskId: 1, agentId: "a", sessionId: null, taskState: key, activeTaskCount: 1 }, "zh").includes(key));
  assert.equal(SP.mindMapNodeTitle({ nodeKind: "cluster", title: "C", feature: null, clusterState: key }, "zh"), "C");
  const trigger = AU.describeTrigger({ kind: "schedule", cron: "* * * * *", timezone: "UTC", misfire: { kind: key } }, "zh");
  assert.ok(trigger.includes(key) && !trigger.includes("function"), trigger);
}
const idx = ED.buildFileIndex([
  { id: "a", files: ["__proto__", "shared.ts"], relations: [{ kind: "depends_on", target: "b", label: null }] },
  { id: "b", files: ["__proto__"], relations: [] },
]);
assert.deepEqual(idx.fileToFeatures["__proto__"].map((f) => f.id), ["a", "b"]);
assert.ok(Object.hasOwn(idx.fileToFeatures, "__proto__"));
assert.equal(ED.getSharedCoOwners(idx, "__proto__", "a").length, 1);
const rel = ED.buildRelationIndex([
  { id: "a", files: [], relations: [{ kind: "__proto__", target: "b", label: null }] },
  { id: "b", files: [], relations: [] },
]);
assert.equal(rel.outgoing["a"].length, 1);
const report = { bidirectional_index: { file_to_features: { "a.ts": ["cap-a"] }, feature_to_files: { "cap-a": ["a.ts"] } }, counts: { covered: 1, unassociated_wild: 0, in_scope: 1, explicit_exclusions: 1, total_seen: 2, stale_references: 0 }, unassociated_files: [], stale_references: [], excluded_files: [{ path: "constructor" }] };
for (const key of keys) { assert.deepEqual(FC.fileAssociatedFeatures(report, key), []); assert.deepEqual(FC.featureAssociatedFiles(report, key), []); }
assert.equal(FC.accountingIdentitiesHold(report), true);
const staged = MT.taskBar({ id: 1, state: "running", created_at_ms: 0, updated_at_ms: 2, revisions: 0, stages: [{ stage: "constructor", at_ms: 1, verdict: null }], review_note: null, last_gate: null }, { gate: { kind: "open" }, accept: "gate", halted: false });
assert.equal(staged?.outcome, "open");
const legacy = MT.taskBar({ id: 2, state: "constructor", created_at_ms: 0, updated_at_ms: 5, revisions: 0, stages: [], review_note: null, last_gate: null }, { gate: null, accept: "gate", halted: false });
assert.equal(legacy?.segments[0].phase, "working");
const folded = CO.fold([0, 2], "constructor", 1, "zh");
assert.ok(folded && folded.text.includes("constructor") && !folded.text.includes("function"));
const decisions = FD.decisionsFromApi({ interventions: { by_kind: JSON.parse('{"__proto__":1,"constructor":2}') } });
assert.equal(Object.hasOwn(decisions.interventionsByKind, "__proto__"), true);
assert.equal(decisions.interventionsByKind["constructor"], 2);
"#;
#[rustfmt::skip]
fn assert_web_prototype_guard_source(root: &Path) {
    assert_anchors(root, &[
        ("web/src/fleet.ts", &[r"ambiguity && Object.hasOwn(ALLOWED_BY_AMBIGUITY, ambiguity) ? ALLOWED_BY_AMBIGUITY[ambiguity] : null;", r"const known = Object.hasOwn(AMBIGUITY_COPY, ambiguity) ? AMBIGUITY_COPY[ambiguity][0] : undefined;", r"reason ? (Object.hasOwn(REASON_TEXT, reason) ? REASON_TEXT[reason] : humanize(reason)) : null;", r"? (Object.hasOwn(FLEET_STATE_ZH, state) ? FLEET_STATE_ZH[state] : state)"]),
        ("web/src/commands.ts", &[r#"const table = locale === "zh" ? PRINCIPAL_LABEL_ZH : PRINCIPAL_LABEL; return Object.hasOwn(table, principal) ? table[principal] : principal;"#, r#"return action === "key" ? (text ? (Object.hasOwn(KEY_LABEL, text) ? KEY_LABEL[text] : text) : null) : commandGist(text);"#]),
        ("web/src/agentPage.ts", &[r#"locale === "zh" ? (Object.hasOwn(STATE_ZH, state.toUpperCase()) ? STATE_ZH[state.toUpperCase()] : state.toLowerCase()) : state.toLowerCase();"#, r"const reason = j.reason ? (Object.hasOwn(SHORT_REASON, j.reason) ? SHORT_REASON[j.reason] : reasonWords(j.reason)) : null;"]),
        ("web/src/home.ts", &[r"const hit = Object.hasOwn(LABEL_SEGMENT_ZH, trimmed.toLowerCase()) ? LABEL_SEGMENT_ZH[trimmed.toLowerCase()] : undefined;", r"? (Object.hasOwn(ESCALATION_WHY_ZH, why.trim().toLowerCase()) ? ESCALATION_WHY_ZH[why.trim().toLowerCase()] : why)", r"const pair = unread ? UNREAD_TITLE : (Object.hasOwn(ALERT_TITLES, alert.kind) ? ALERT_TITLES[alert.kind] : undefined);", r#"locale === "zh" ? (Object.hasOwn(TASK_LABEL_ZH, label) ? TASK_LABEL_ZH[label] : label) : label;"#]),
        ("web/src/i18n.ts", &[r": string => (Object.hasOwn(table, key) ? tr(locale, table[key][0], table[key][1]) : key);", r"const entry = Object.hasOwn(NAV_LABELS, id) ? NAV_LABELS[id] : undefined;"]),
        ("web/src/features.ts", &[r"return Object.hasOwn(map, source.kind) ? map[source.kind] : `${source.kind} ${bare}`;"]),
        ("web/src/fleetDecisions.ts", &[r"export const windowWords = (window: string): string => (Object.hasOwn(WINDOW_WORDS, window) ? WINDOW_WORDS[window] : window);", r"Object.defineProperty(byKind, kind, { value: num(n), enumerable: true, configurable: true, writable: true });"]),
        ("web/src/featureCoverage.ts", &[r"(ex) => !wildSet.has(ex.path) && !Object.hasOwn(report.bidirectional_index.file_to_features, ex.path),", r"Object.hasOwn(r.bidirectional_index.file_to_features, path) ? r.bidirectional_index.file_to_features[path] : [];", r"Object.hasOwn(r.bidirectional_index.feature_to_files, featureId) ? r.bidirectional_index.feature_to_files[featureId] : [];", r"Object.hasOwn(by_code, code)"]),
        ("web/src/features-graph/edges.ts", &[r"function ownList<T>(map: Record<string, T[]>, key: string): T[] { if (!Object.hasOwn(map, key)) Object.defineProperty(map, key, { value: [], enumerable: true, configurable: true, writable: true }); return map[key]; }", r"ownList(fileToFeatures, file).push(f);", r"Object.defineProperty(sharedFiles, file, { value: fileToFeatures[file], enumerable: true, configurable: true, writable: true });", r"const owners = Object.hasOwn(index.fileToFeatures, filePath) ? index.fileToFeatures[filePath] : undefined;", r"Object.defineProperty(outgoing, f.id, { value: [], enumerable: true, configurable: true, writable: true }); ownList(incoming, f.id);", r"if (Object.hasOwn(countsByKind, r.kind)) countsByKind[r.kind] += 1;"]),
        ("web/src/features-graph/spine.ts", &[r"for (const r of (Object.hasOwn(relIdx.outgoing, featureId) ? relIdx.outgoing[featureId] : [])) {", r"for (const r of (Object.hasOwn(relIdx.incoming, featureId) ? relIdx.incoming[featureId] : [])) {", r"const lbl = (Object.hasOwn(BLOCKER_KIND, signal.blockerKind) ? BLOCKER_KIND[signal.blockerKind] : undefined)?.[zh ? 0 : 1] ?? signal.blockerKind;", r#"? `推进中 · ${signal.agentId ?? "负责人"}${task(signal.taskId, "任务 #")}（${Object.hasOwn(TASK_STATE_ZH, signal.taskState) ? TASK_STATE_ZH[signal.taskState] : signal.taskState}）`"#, r"? (Object.hasOwn(STATE_ZH_LABEL, node.clusterState) ? STATE_ZH_LABEL[node.clusterState] : node.title) : (Object.hasOwn(STATE_INFO, node.clusterState) ? STATE_INFO[node.clusterState].label : node.title);"]),
        ("web/src/missionTimeline.ts", &[r"if (Object.hasOwn(TERMINAL, record.stage)) {", r#"(Object.hasOwn(LEGACY_PHASE, task.state ?? "") ? LEGACY_PHASE[task.state ?? ""] : undefined) ??"#, r#"verdict && Object.hasOwn(VERDICT_COLORS, verdict) ? VERDICT_COLORS[verdict] : "var(--muted-foreground)";"#]),
        ("web/src/cost.ts", &[r"`另 ${COUNT.format(rest.length)} 个${Object.hasOwn(NOUN_ZH, noun) ? NOUN_ZH[noun] : noun} · ${formatUsd(sum)}`", r#"(Object.hasOwn(REC_STATUS, s) ? REC_STATUS[s] : ["未对账", "Unreconciled"])[locale === "zh" ? 0 : 1];"#]),
        ("web/src/scorecard.ts", &[r#"locale === "zh" ? (Object.hasOwn(PART_ZH, key) ? PART_ZH[key] : key.replace(/_/g, " ")) : key.replace(/_/g, " ");"#]),
        ("web/src/automations.ts", &[r"zh ? (Object.hasOwn(MISFIRE_POLICY_ZH, kind) ? MISFIRE_POLICY_ZH[kind] : kind) : kind;"]),
        ("web/src/causalTrace.ts", &[r#"return verdict && Object.hasOwn(VERDICT_TONE, verdict.trim().toLowerCase()) ? VERDICT_TONE[verdict.trim().toLowerCase()] : "muted";"#]),
        ("web/src/components/ui.tsx", &[r"const pair = Object.hasOwn(VERDICT_LABELS, verdict) ? VERDICT_LABELS[verdict] : undefined;", r"const pair = Object.hasOwn(TASK_STATE_LABELS, state) ? TASK_STATE_LABELS[state] : undefined;"]),
        ("web/src/components/agents/T3ThreadPanel.tsx", &[r"const draft = Object.hasOwn(drafts, q.id) ? drafts[q.id] : undefined;", r#"Object.defineProperty(out, q.id, { value: supportsMultiSelectAnswers ? items : items.join("\n"), enumerable: true, configurable: true, writable: true });"#, r"const workIcon = (type: string) => (Object.hasOwn(WORK_ICONS, type) ? WORK_ICONS[type] : Wrench);", r"v ? (Object.hasOwn(table, v.toLowerCase()) ? tr(locale, table[v.toLowerCase()][0], table[v.toLowerCase()][1]) : v) : null;", r"const labelPair = message.kind && Object.hasOwn(SYSTEM_KIND_LABELS, message.kind) ? SYSTEM_KIND_LABELS[message.kind] : SYSTEM_KIND_LABELS.system_trigger;", r"draft={Object.hasOwn(drafts, q.id) ? drafts[q.id] : EMPTY_QUESTION_DRAFT}"]),
        ("web/src/components/scorecard/FleetDecisions.tsx", &[r#"label={`${t("决策阶梯", "Decision ladder")} · ${t(Object.hasOwn(WINDOW_ZH, l.window) ? WINDOW_ZH[l.window] : l.window, l.window)}`}"#, r"{Object.hasOwn(KIND_LABELS, k) ? t(...KIND_LABELS[k]) : k}", r#"{t("判定", "Judgements")} · {t(Object.hasOwn(WINDOW_ZH, j.window) ? WINDOW_ZH[j.window] : j.window, j.window)}"#, r#"label={`${t("各任务空闲小时", "Idle hours by mission")} · ${t(Object.hasOwn(WINDOW_ZH, w) ? WINDOW_ZH[w] : w, w)}`}"#]),
    ]);
}
#[rustfmt::skip]
fn assert_web_prototype_guard_tests(root: &Path) {
    assert_anchors(root, &[
        ("web/test/costScore.test.ts", &[r#"test("cost, scorecard and fleet decisions ignore Object.prototype keys", () => {"#, r#"const decisions = FD.decisionsFromApi({ interventions: { by_kind: JSON.parse('{"__proto__":1,"constructor":2}') } });"#, r"assert.equal(decisions.interventionsByKind?.__proto__, 1); assert.equal(decisions.interventionsByKind?.constructor, 2);"]),
        ("web/test/featureCoverage.test.ts", &[r#"test("coverage indexes ignore Object.prototype keys", () => {"#, r"assert.deepEqual(fileAssociatedFeatures(report, key), []); assert.deepEqual(featureAssociatedFiles(report, key), []);", r"assert.equal(accountingIdentitiesHold(report), true);"]),
        ("web/test/featuresCore.test.ts", &[r#"for (const key of ["constructor", "toString", "__proto__", "valueOf"]) assert.equal(F.sourceLabel({ kind: key, ref: `${key}:x`, native: true, url: null } as never), `${key} x`);"#]),
        ("web/test/featuresGraph.test.ts", &[r#"test("graph indexes and spine labels ignore Object.prototype keys", () => {"#, r"assert.deepEqual(idx.fileToFeatures[key].map((f) => f.id), [key, `${key}-b`]); assert.deepEqual(getSharedCoOwners(idx, key, key).map((f) => f.id), [`${key}-b`]);", r#"assert.equal(mindMapNodeTitle({ nodeKind: "cluster", title: "C", feature: null, clusterState: key } as never, "zh"), "C");"#]),
        ("web/test/fleetNodes.test.ts", &[r#"test("fleet, commands and agent page ignore Object.prototype keys", async () => {"#, r#"assert.equal(FL.allowedStates(key), null); assert.equal(FL.ambiguityQuestion(key), null); assert.equal(typeof FL.reasonText(key), "string"); assert.equal(FL.stateLabelUpper(key as never, "zh"), key);"#, r#"assert.equal(CMD.principalWords(key, "zh"), key); assert.equal(CMD.commandSummary("key", key), key); assert.equal(FD.windowWords(key), key);"#]),
        ("web/test/home.test.ts", &[r#"assert.equal(localizeEscalationLabel(key, "zh"), key); assert.equal(escalationTitle(key, "zh"), key); assert.equal(navLabel(key, "en"), key);"#, r#"assert.equal(alertTitle({ kind: key, subject: "s" }, null, "en"), `${key.replaceAll("_", " ")} · s`); assert.equal(trKey("en", { a: ["甲", "A"] } as Record<string, readonly [string, string]>, key), key);"#]),
        ("web/test/missions.test.ts", &[r#"test("timeline, automation and causal lookups ignore Object.prototype keys", async () => {"#, r#"assert.equal(TL.verdictColor(key), "var(--muted-foreground)"); assert.equal(CT.verdictTone(key), "muted");"#, r#"const trigger = AUTO.describeTrigger({ kind: "schedule", cron: "* * * * *", timezone: "UTC", misfire: { kind: key } } as never, "zh"); assert.ok(trigger.includes(key) && !trigger.includes("function"));"#]),
        ("web/test/webRenderSmoke.test.ts", &[r#"test("T3 panel, fleet decisions and UI labels ignore Object.prototype keys", async () => {"#, r#"assert.deepEqual(serializeQuestionAnswers([question] as never, {}, false), {}); const answers = serializeQuestionAnswers([question] as never, { [key]: { selected: [], customText: "yes" } }, false);"#, r#"assert.equal(Object.hasOwn(answers, key) && answers[key] === "yes", true);"#, r#"assert.equal(html.includes("function"), false);"#]),
    ]);
}
#[rustfmt::skip]
fn assert_web_prototype_guard_absent(root: &Path) {
    assert_absences(root, &[
        ("web/src/home.ts", &[r"const hit = LABEL_SEGMENT_ZH[trimmed.toLowerCase()];", r"ESCALATION_WHY_ZH[why.trim().toLowerCase()] ?? why"]),
        ("web/src/commands.ts", &[r#"return (locale === "zh" ? PRINCIPAL_LABEL_ZH : PRINCIPAL_LABEL)[principal] ?? principal;"#]),
        ("web/src/agentPage.ts", &[r"const reason = j.reason ? (SHORT_REASON[j.reason] ?? reasonWords(j.reason)) : null;"]),
        ("web/src/featureCoverage.ts", &[r"!(ex.path in report.bidirectional_index.file_to_features)", r"code in by_code"]),
        ("web/src/features-graph/edges.ts", &[r"(fileToFeatures[file] ??= []).push(f);", r"(incoming[r.target] ??= []).push({"]),
        ("web/src/features-graph/spine.ts", &[r"const lbl = BLOCKER_KIND[signal.blockerKind]?.[zh ? 0 : 1] ?? signal.blockerKind;"]),
        ("web/src/cost.ts", &[r#"(REC_STATUS[s] ?? ["未对账", "Unreconciled"])"#]),
        ("web/src/missionTimeline.ts", &[r"if (record.stage in TERMINAL)", r#"LEGACY_PHASE[task.state ?? ""] ??"#]),
        ("web/src/features.ts", &[r"return map[source.kind] ?? `${source.kind} ${bare}`;"]),
        ("web/src/fleetDecisions.ts", &[r"byKind[kind] = num(n);"]),
        ("web/src/fleet.ts", &[r"ambiguity && ALLOWED_BY_AMBIGUITY[ambiguity] ?"]),
        ("web/src/components/ui.tsx", &[r"const pair = VERDICT_LABELS[verdict];", r"const pair = TASK_STATE_LABELS[state];"]),
        ("web/src/components/agents/T3ThreadPanel.tsx", &[r"const draft = drafts[q.id];", r"out[q.id] = value;"]),
        ("web/src/components/scorecard/FleetDecisions.tsx", &[r"WINDOW_ZH[l.window] ?? l.window", r"KIND_LABELS[k] ? t(...KIND_LABELS[k]) : k"]),
        ("web/src/i18n.ts", &[r"tr(locale, table[key][0], table[key][1]);"]),
    ]);
}
#[rustfmt::skip]
#[test]
fn web_prototype_key_guard_source_contract() { assert_web_prototype_guard_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn web_prototype_key_guard_regression_tests_source_contract() { assert_web_prototype_guard_tests(&repo_root()); }
#[rustfmt::skip]
#[test]
fn web_prototype_key_guard_behavior_oracle() { run_node(&repo_root(), WEB_GUARD_BEHAVIOR_SCRIPT, "web prototype-key guard behavior"); }
#[rustfmt::skip]
#[test]
fn web_prototype_key_guard_refusal_contract() {
    let root = repo_root();
    assert_web_prototype_guard_source(&root);
    assert_web_prototype_guard_absent(&root);
}
// ===========================================================================
// Spec 57: feature_observe bounded parallel probes and order preservation
// ===========================================================================
#[rustfmt::skip]
fn assert_feature_observe_source(root: &Path) {
    let rel = "crates/spawn-cli/src/feature_observe.rs";
    assert_contains_all(&read_normalized(root, rel), rel, &[
        r"const MAX_PARALLEL_PROBES: usize = 8;",
        r"fn evaluate_probes_bounded<T, F>( items: &[T], max_workers: usize, eval: F, ) -> Result<Vec<ProbeOutcome>, String> where T: Sync, F: Fn(&T) -> ProbeOutcome + Sync,",
        r"if items.is_empty() { return Ok(Vec::new()); }",
        r"let worker_count = items.len().min(max_workers.max(1));",
        r"if worker_count == 1 { return Ok(items.iter().map(eval).collect()); }",
        r"let next = AtomicUsize::new(0);",
        r"let mut slots: Vec<Option<ProbeOutcome>> = (0..items.len()).map(|_| None).collect();",
        r"let results: Result<Vec<Vec<(usize, ProbeOutcome)>>, String> = std::thread::scope(|scope| {",
        r"scope.spawn(|| {",
        r"let idx = next.fetch_add(1, Ordering::Relaxed);",
        r"done.push((idx, eval(&items[idx])));",
        r#"workers .into_iter() .map(|w| w.join().map_err(|_| "probe worker panicked".to_string())) .collect()"#,
        r"for (idx, outcome) in batch { slots[idx] = Some(outcome); }",
        r#"slots .into_iter() .map(|s| s.expect("every probe evaluated")) .collect()"#,
        r"let targets: Vec<_> = reg .features .iter() .filter_map(|feat| feat.effect_probe().map(|probe| (feat, probe))) .collect();",
        r"let outcomes = evaluate_probes_bounded(&targets, MAX_PARALLEL_PROBES, |(_, probe)| { evaluate_effect_probe(probe, host, &run_http_probe, &run_service_probe) })?;",
        r"for ((feat, _), outcome) in targets.into_iter().zip(outcomes)",
        r"fn bounded_parallel_probes_preserve_order_and_bound_concurrency()",
        r#"assert!( max_seen > 1 && max_seen <= MAX_PARALLEL_PROBES, "peak={max_seen}" );"#,
    ]);
}
#[rustfmt::skip]
fn assert_feature_observe_absent(root: &Path) {
    let rel = "crates/spawn-cli/src/feature_observe.rs";
    assert_absent_all(&read_normalized(root, rel), rel, &[
        r"for feat in &reg.features { let Some(probe) = feat.effect_probe() else { continue; }; let outcome = evaluate_effect_probe(probe, host, &run_http_probe, &run_service_probe);",
        r"MAX_PARALLEL_PROBES: usize = 16;",
        r"for (idx, outcome) in batch { slots.push((idx, outcome)); }",
    ]);
}
#[rustfmt::skip]
#[test]
fn feature_observe_bounded_parallel_source_contract() { assert_feature_observe_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn feature_observe_bounded_parallel_refusal_contract() {
    let root = repo_root();
    assert_feature_observe_source(&root);
    assert_feature_observe_absent(&root);
}
// ===========================================================================
// Spec 58: model-relay connection pool, single-pass JSON, circuit breaker
// ===========================================================================
const RELAY_BEHAVIOR_SCRIPT: &str = r#"
import importlib.util, json, pathlib, time
spec = importlib.util.spec_from_file_location("model_relay", pathlib.Path("scripts/model-relay.py"))
relay = importlib.util.module_from_spec(spec)
spec.loader.exec_module(relay)
assert relay.parse_target("http://127.0.0.1:8080/v1/messages?x=1") == (("http", "127.0.0.1", 8080), "/v1/messages?x=1")
assert relay.parse_target("https://example.com") == (("https", "example.com", 443), "/")
try:
    relay.parse_target("ftp://example.com/x")
    raise AssertionError("ftp must fail")
except ValueError:
    pass
assert relay.parse_request_json(b"") is None
assert relay.parse_request_json(b"[1,2]") is None
assert relay.parse_request_json(b"not json") is None
parsed = relay.parse_request_json(b'{"model":"claude-opus-5-5","messages":[{"role":"assistant","content":"hi"}]}')
assert parsed["model"] == "claude-opus-5-5"
out = relay.as_model_parsed(parsed, "deepseek-v4-pro")
assert parsed["model"] == "claude-opus-5-5"
assert json.loads(out)["model"] == "deepseek-v4-pro"
assert json.loads(relay.replace_model_parsed(parsed, b'{"model":"x"}', "fb")).get("model") == "fb"
assert relay.replace_model_parsed(None, b"raw", "fb") == b"raw"
class Sock:
    def __init__(self): self.timeout = None
    def settimeout(self, t): self.timeout = t
class Conn:
    def __init__(self): self.sock = Sock(); self.timeout = None; self.closed = False
    def close(self): self.closed = True; self.sock = None
pool = relay.ConnectionPool(max_idle=2, idle_ttl=0.05)
key = ("http", "127.0.0.1", 9)
cs = [Conn(), Conn(), Conn()]
for c in cs: pool.release(key, c)
assert len(pool._idle[key]) == 2 and cs[0].closed and not cs[1].closed and not cs[2].closed
time.sleep(0.08)
conn, reused = pool._acquire(key, 5)
assert reused is False and pool._idle == {}
conn.close()
pool.release(key, Conn())
pool.close_all()
assert pool._idle == {}
now = [100.0]
cb = relay.CircuitBreaker(threshold=2, cooldown=60.0, clock=lambda: now[0])
k = ("upstream", "http://primary")
assert cb.allow(k) == (True, False) and cb.state(k) == "closed"
assert cb.record_failure(k) is False
cb.record_success(k)
assert cb.record_failure(k) is False and cb.record_failure(k) is True
assert cb.state(k) == "open" and cb.allow(k) == (False, False)
now[0] += 60.0
assert cb.allow(k) == (True, True) and cb.state(k) == "half_open"
assert cb.allow(k) == (False, False)
cb.release_probe(k)
assert cb.state(k) == "open" and cb.allow(k) == (False, False)
now[0] += 60.0
assert cb.allow(k) == (True, True)
assert cb.record_failure(k, is_probe=True) is True and cb.state(k) == "open"
now[0] += 60.0
assert cb.allow(k) == (True, True)
cb.record_success(k)
assert cb.state(k) == "closed" and cb.allow(k) == (True, False)
cb.release_probe(k)
assert cb.state(k) == "closed"
"#;
#[rustfmt::skip]
fn assert_model_relay_source(root: &Path) {
    assert_anchors(root, &[
        ("scripts/model-relay.py", &[
            r"POOL_MAX_IDLE = 16 POOL_IDLE_TTL = 60.0",
            r"CB_TRIP_STATUSES = {429, 502, 529} CB_FAILURE_THRESHOLD = 2 CB_COOLDOWN_SECS = 60.0",
            r#"def parse_target(url): parts = urllib.parse.urlsplit(url) scheme = parts.scheme.lower() if scheme not in ("http", "https"): raise ValueError(f"unsupported upstream scheme: {scheme!r}")"#,
            r"class PooledResponse:",
            r"def _finish_check(self): r = self.response if (r.chunked and r.isclosed()) or (not r.chunked and r.length in (None, 0)): self._complete = True else: self._broken = True",
            r"if self._complete and not self._broken and not r.will_close:",
            r"self._pool.release(self._key, self._conn)",
            r"class ConnectionPool:",
            r"def release(self, key, conn):",
            r"while len(kept) > self.max_idle: evicted.append(kept.pop(0)[0])",
            r"if reused and attempt == 0: continue",
            r"def parse_request_json(body): if not body: return None",
            r"def as_model_parsed(parsed, model): request = dict(parsed)",
            r"def replace_model_parsed(parsed, orig_body, model):",
            r"parsed = parse_request_json(orig_body)",
            r"fb_body = replace_model_parsed(parsed, orig_body, target_model) if fb_model else orig_body",
            r"class CircuitBreaker:",
            r#"if state == "open" and now - opened_at >= self.cooldown: self._entries[key] = ("half_open", failures, opened_at) return True, True"#,
            r#"if is_probe or state == "half_open": self._entries[key] = ("open", self.threshold, now) return True"#,
            r"def release_probe(self, key):",
            r"def handler(settings, pool=None, breaker=None):",
            r"allowed, is_probe = breaker.allow(cb_key) if can_failover else (True, False)",
            r"if can_failover and status < 500: breaker.record_success(cb_key)",
            r"finally: if is_probe: breaker.release_probe(cb_key)",
        ]),
        ("scripts/model-relay-test.py", &[
            r"def test_keepalive_reuse_discard_on_error_and_pool_bounds(self):",
            r"def test_single_pass_json_parse(self):",
            r"def test_circuit_breaker_transitions_and_failover(self):",
            r"pool = relay.ConnectionPool(max_idle=2, idle_ttl=0.05)",
            r"self.assertEqual(calls, 1)",
            r"cb.release_probe(k)",
        ]),
    ]);
}
#[rustfmt::skip]
fn assert_model_relay_absent(root: &Path) {
    let rel = "scripts/model-relay.py";
    assert_absent_all(&read_normalized(root, rel), rel, &[
        r"routed_model(body)",
        r#"json.loads(body).get("model""#,
        r"urllib.request",
        r"class NoRedirect",
        r"def opener():",
        r#"if route == "deepseek" and is_stream: cut = self._pass_deepseek_stream(request, allow_failover=can_failover)"#,
    ]);
}
#[rustfmt::skip]
#[test]
fn model_relay_pool_json_and_breaker_source_contract() { assert_model_relay_source(&repo_root()); }
#[rustfmt::skip]
#[test]
fn model_relay_pool_json_and_breaker_behavior_oracle() { run_python(&repo_root(), RELAY_BEHAVIOR_SCRIPT, "model relay behavior"); }
#[rustfmt::skip]
#[test]
fn model_relay_pool_json_and_breaker_refusal_contract() {
    let root = repo_root();
    assert_model_relay_source(&root);
    assert_model_relay_absent(&root);
}
// ===========================================================================
// Witness contract oracle
// ===========================================================================
#[rustfmt::skip]
#[test]
fn phase19_intent_spec_net_contract_oracle() {
    let root = repo_root();
    assert_web_prototype_guard_source(&root);
    assert_web_prototype_guard_tests(&root);
    assert_web_prototype_guard_absent(&root);
    assert_feature_observe_source(&root);
    assert_feature_observe_absent(&root);
    assert_model_relay_source(&root);
    assert_model_relay_absent(&root);
    run_node(&root, WEB_GUARD_BEHAVIOR_SCRIPT, "web prototype-key guard behavior");
    run_python(&root, RELAY_BEHAVIOR_SCRIPT, "model relay behavior");
}
