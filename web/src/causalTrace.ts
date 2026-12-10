// Pure causal-trace model for Wave 5 Track 5B / issue #384.
//
// A `CausalChain` is the deterministic four-stage reading of one piece of
// work that needs an owner's attention:
//
//   commit -> checkpoint -> report_revision -> failing_scenario
//
// The task builder extracts it from `GET /api/tasks/<n>/gate`
// (`RsiTaskDetail`): the candidate/base commit, the newest `task.gated`
// checkpoint verdict (with its per-gate log), the task's report revision
// and the last rejected gate's scenario + log excerpt. The alert builder
// extracts the same shape from a `needs_you` Home action whose subject is a
// server alert (`homeModel.ts` `ActionSubject` variant `alert`), pulling an
// embedded commit SHA and verdict words out of the alert text.
//
// The module is runtime-pure (only `import type`), so the extraction rules
// are unit-tested in Node and reused by the static render smoke tests.

import type { HomeActionItem } from "./homeModel.ts";
import type { RsiTaskDetail } from "./rsi.ts";

/** The four canonical chain stages, in causal order. */
export type CausalStage = "commit" | "checkpoint" | "report_revision" | "failing_scenario";

/** The four distinct dispositions the explorer badges. */
export type CausalStatus = "owner_judged" | "holding" | "main_red" | "flaky";

/** Semantic tone driving the theme-token classes in the React badge/node. */
export type CausalTone = "ok" | "warn" | "bad" | "info" | "muted";

/** Where an inspector jump link goes. */
export type CausalJumpTarget = "gate_log" | "session_trace";

export interface CausalJump {
  target: CausalJumpTarget;
  /** Gate timestamp (ms) for the in-panel gate-log scroll target. */
  gateAtMs?: number | null;
  /** Session id for the `#/sessions/<id>` trace route. */
  sessionId?: string | null;
}

export interface CausalNode {
  stage: CausalStage;
  /** Stable identity within a chain (used as React key and strip target). */
  id: string;
  /** Short primary label: short SHA, verdict word, revision `#n`, scenario. */
  title: string;
  /** One-line secondary context (reason, base SHA, alert kind). */
  meta: string | null;
  /** Full copyable value (full SHA, report text, scenario name). */
  detail: string | null;
  atMs: number | null;
  tone: CausalTone;
  /** Bounded preview excerpt (code-point capped, ellipsis when cut). */
  excerpt: string | null;
  /** Larger bounded excerpt used by the expanded inspector. */
  excerptExpanded: string | null;
  /** True when the preview excerpt was truncated. */
  excerptTruncated: boolean;
  jump: CausalJump | null;
}

export interface CausalChain {
  id: string;
  source: "task" | "alert";
  /** The task id or alert key the chain was extracted from. */
  sourceKey: string;
  status: CausalStatus;
  /** Worker session for the session-trace jump, when known. */
  sessionId: string | null;
  /** Exactly four nodes in `CAUSAL_STAGE_ORDER`. */
  nodes: readonly CausalNode[];
}

/** Preview cap for the collapsed excerpt (about 3–4 compact lines). */
export const CAUSAL_EXCERPT_PREVIEW_CHARS = 280;
/** Expanded cap: keeps a single log excerpt bounded for the DOM. */
export const CAUSAL_EXCERPT_EXPANDED_CHARS = 6_000;

export const CAUSAL_STAGE_ORDER: readonly CausalStage[] = [
  "commit",
  "checkpoint",
  "report_revision",
  "failing_scenario",
];

/** Bilingual stage words (the ADT tokens stay English in data/attributes). */
export const CAUSAL_STAGE_WORDS: Record<CausalStage, { zh: string; en: string }> = {
  commit: { zh: "提交", en: "Commit" },
  checkpoint: { zh: "检查点", en: "Checkpoint" },
  report_revision: { zh: "报告修订", en: "Report revision" },
  failing_scenario: { zh: "失败场景", en: "Failing scenario" },
};

/** Bilingual badge labels; `data-causal-status` carries the raw token. */
export const CAUSAL_STATUS_WORDS: Record<CausalStatus, { zh: string; en: string }> = {
  owner_judged: { zh: "Owner 已判定", en: "Owner judged" },
  holding: { zh: "等待处理", en: "Holding" },
  main_red: { zh: "主线红灯", en: "Main red" },
  flaky: { zh: "疑似波动", en: "Flaky" },
};

/** The semantic tone each status badge uses (theme tokens in the component). */
export const CAUSAL_STATUS_TONE: Record<CausalStatus, CausalTone> = {
  owner_judged: "ok",
  holding: "warn",
  main_red: "bad",
  flaky: "info",
};

/** The gate verdict vocabulary the Rust gate/objectives code emits
 * (`task.gated` records): accepted, rejected and the non-accept outcomes. */
const VERDICT_TONE: Record<string, CausalTone> = {
  accepted: "ok",
  passed: "ok",
  success: "ok",
  ok: "ok",
  rejected: "bad",
  failed: "bad",
  error: "bad",
  aborted: "muted",
  cancelled: "muted",
  canceled: "muted",
  conflict: "warn",
  incompatible: "warn",
  stale: "warn",
  no_room: "warn",
  blocked: "warn",
  holding: "warn",
  host_fault: "info",
  timeout: "info",
};

/** Map a raw gate verdict word to a semantic node tone. Unknown verdicts
 * render muted rather than pretending to be a known state. */
export function verdictTone(verdict: string | null | undefined): CausalTone {
  if (!verdict) return "muted";
  return VERDICT_TONE[verdict.trim().toLowerCase()] ?? "muted";
}

/** Shorten a commit SHA for a strip/button label. Full 40-hex and 7–40 hex
 * values collapse to `len` hex chars; other compact identifiers pass through
 * (truncated only when unusually long). Null/empty stays null so the UI can
 * render its em-dash placeholder. */
export function shortSha(value: string | null | undefined, len = 7): string | null {
  if (value == null) return null;
  const trimmed = value.trim();
  if (trimmed === "") return null;
  const keep = Number.isFinite(len) && len >= 1 ? Math.floor(len) : 7;
  if (/^[0-9a-f]{7,40}$/i.test(trimmed)) return trimmed.slice(0, keep).toLowerCase();
  if (trimmed.length <= keep + 2) return trimmed;
  return `${trimmed.slice(0, keep)}…`;
}

export interface BoundedExcerpt {
  readonly text: string;
  readonly truncated: boolean;
}

/** Code-point-aware bounded excerpt with CRLF normalized. The returned text
 * already carries a trailing ellipsis when cut. */
export function boundExcerpt(
  text: string | null | undefined,
  maxChars: number = CAUSAL_EXCERPT_PREVIEW_CHARS,
): BoundedExcerpt {
  if (text == null) return { text: "", truncated: false };
  const normalized = text.replace(/\r\n?/g, "\n");
  const cap = Number.isFinite(maxChars) && maxChars >= 1 ? Math.floor(maxChars) : CAUSAL_EXCERPT_PREVIEW_CHARS;
  const chars = Array.from(normalized);
  if (chars.length <= cap) return { text: normalized, truncated: false };
  return { text: `${chars.slice(0, cap).join("")}…`, truncated: true };
}

function excerptPair(text: string | null | undefined): {
  excerpt: string | null;
  excerptExpanded: string | null;
  excerptTruncated: boolean;
} {
  if (text == null || text === "") {
    return { excerpt: null, excerptExpanded: null, excerptTruncated: false };
  }
  const preview = boundExcerpt(text, CAUSAL_EXCERPT_PREVIEW_CHARS);
  const expanded = boundExcerpt(text, CAUSAL_EXCERPT_EXPANDED_CHARS);
  return {
    excerpt: preview.text,
    excerptExpanded: expanded.text,
    // The expand control is offered whenever the preview cut; the expanded
    // copy may itself be capped but remains scrollable in the inspector.
    excerptTruncated: preview.truncated,
  };
}

/** Facts the status classifier reads; every field is optional so the same
 * rule serves task chains and thin alert chains. */
export interface CausalStatusFacts {
  /** An explicit owner judgment is already recorded (review/judge). */
  ownerJudged?: boolean;
  /** Task state (`landed`/`cancelled`/`accepted`/…). */
  taskState?: string | null;
  /** Gate verdict words in oldest-first order. */
  gateVerdicts?: readonly string[];
  /** Server alert kind (`disk_low`, `mission_halted`, `scenario_red`, …). */
  alertKind?: string | null;
}

const HOLDING_VERDICTS = new Set(["conflict", "incompatible", "stale", "no_room", "blocked", "holding"]);
const TRANSIENT_VERDICTS = new Set(["host_fault", "aborted", "cancelled", "canceled", "timeout"]);
const HOLDING_ALERT_KINDS = new Set([
  "mission_halted",
  "mission_state",
  "task_state",
  "source_away",
  "owner_request_waiting",
  "gate_base_disagrees",
  "task_parked",
  // watchdog-1204: a live task pinned in revision or waiting on its gate is
  // an owner-actionable hold, not a transient infrastructure blip.
  "task_revise_stalled",
  "task_gate_wait_stalled",
  // red-main blind-spot closure: a mission's trailing run of host_fault
  // verdicts past the threshold is a sustained factory stall awaiting the
  // owner (the `/host/` regex would otherwise read it as a flaky blip).
  "host_fault_streak",
  "remote_agent_dead_letter",
  "remote_agent_unreported",
  "remote_queue_admission_blocked",
  "rewrite_refused",
]);
/** Alert kinds whose free text summarizes actual gate verdicts. */
const GATE_VERDICT_ALERT_KINDS = new Set([
  "scenario_red",
  "source_main_red",
  "gate_base_disagrees",
  "validator_defect",
]);
const TRANSIENT_ALERT_KINDS = new Set([
  "disk_low",
  "load_high",
  "memory_low",
  "tmpfs_high",
  "database_size",
  "postgres_crash",
  "backup_budget",
  "backup_stale",
  "drill_failed",
  "controller_behind",
  "integrator_down",
  "judge_down",
  "model_auth",
  "admission_wait",
  "task_stalled",
  "agent_stuck",
  "message_not_taken",
  "mission_idle",
  "cost_budget",
]);
const RED_ALERT_KINDS = new Set([
  "scenario_red",
  "source_main_red",
  "command_failed",
  "deploy_failed",
  "validator_defect",
  "task_undelivered",
]);

/** Classify the causal disposition from deterministic facts.
 *
 * Precedence: an explicit owner judgment or a landed task resolves the chain
 * (`owner_judged`); a hard `rejected` with no transient/retry pattern is
 * `main_red`; repeated/transient failures or a rejection followed by an
 * accepted round are `flaky`; gate conflict families and halt/hold alerts are
 * `holding`; infrastructure alerts without a gate rejection are `flaky`.
 * Anything unrecognized defaults to `holding` (a needs-owner state), never
 * to a false green. */
export function classifyCausalStatus(facts: CausalStatusFacts): CausalStatus {
  if (facts.ownerJudged === true) return "owner_judged";
  const state = (facts.taskState ?? "").trim().toLowerCase();
  if (state === "landed") return "owner_judged";

  const verdicts = (facts.gateVerdicts ?? []).map((v) => v.trim().toLowerCase());
  const rejectionIndexes: number[] = [];
  let firstRejection = -1;
  let lastAccepted = -1;
  let transient = false;
  verdicts.forEach((verdict, index) => {
    if (verdict === "rejected") {
      rejectionIndexes.push(index);
      if (firstRejection === -1) firstRejection = index;
    }
    if (verdict === "accepted" || verdict === "passed") lastAccepted = index;
    if (TRANSIENT_VERDICTS.has(verdict)) transient = true;
  });
  const lastVerdict = verdicts[verdicts.length - 1] ?? null;
  const retryAccepted = firstRejection !== -1 && lastAccepted > firstRejection;

  if (rejectionIndexes.length > 0 || lastVerdict === "rejected") {
    if (transient || rejectionIndexes.length >= 2 || retryAccepted) return "flaky";
    return "main_red";
  }
  if (lastVerdict && HOLDING_VERDICTS.has(lastVerdict)) return "holding";
  if (transient) return "flaky";

  const kind = (facts.alertKind ?? "").trim().toLowerCase();
  if (kind) {
    if (RED_ALERT_KINDS.has(kind)) return "main_red";
    if (HOLDING_ALERT_KINDS.has(kind)) return "holding";
    if (TRANSIENT_ALERT_KINDS.has(kind)) return "flaky";
    // Unknown alert kinds that name a failure read as a hard red; anything
    // else stays in the holding queue for the owner.
    if (/fail|red|reject|defect|crash|error|fatal/.test(kind)) return "main_red";
    if (/halt|hold|wait|park|away|stall|stuck|idle/.test(kind)) return "holding";
    if (/disk|memory|tmpfs|backup|host|node|down|behind|timeout|budget|auth/.test(kind)) return "flaky";
  }

  if (state === "cancelled" || state === "canceled") return "holding";
  if (/hold|pause|block|wait|park/.test(state)) return "holding";
  return "holding";
}

function nodeId(stage: CausalStage, discriminator: string): string {
  return `${stage}:${discriminator}`;
}

/** Build the four-node chain for one task gate detail. Gates are oldest-first
 * from the normalizer; the strip always shows the canonical four stages.
 *
 * R2 P1-4 candidate scoping: a task can carry gates from an earlier candidate
 * round (A rejected) followed by gates for the current candidate (B). The
 * chain attributes every stage to the CURRENT attempt only. When
 * `task.candidate` is non-blank and at least one inline gate names a
 * candidate, `attemptGates` is the filter of gates whose candidate equals
 * it; if that filter is empty (the current candidate has no inline gate),
 * older gates and the stale top-level `task.gate_log` are both excluded and
 * the chain renders pending ("—"/muted). In the legacy candidate-less shape
 * (or no candidate on the task) all gates and the top-level log keep the
 * original behavior. */
export function chainFromTaskDetail(task: RsiTaskDetail): CausalChain {
  const allGates = task.gates ?? [];
  const currentCandidate = task.candidate?.trim() || null;
  const candidateScoped =
    currentCandidate !== null &&
    allGates.some((gate) => (gate.candidate ?? "").trim() !== "");
  let attemptGates: typeof allGates;
  if (candidateScoped) {
    attemptGates = allGates.filter(
      (gate) => (gate.candidate ?? "").trim() === currentCandidate,
    );
  } else {
    attemptGates = allGates;
  }
  // R3 P1-3: the top-level `task.gate_log` is a coalesced column
  // (`coalesce(p_record ->> 'log', gate_log)`) that retains the PREVIOUS
  // candidate's log across logless rows. It is only trustworthy when the
  // task has NO per-gate rows at all (the legacy fold). As soon as any
  // `gates[]` row exists, every scenario/checkpoint excerpt must come from
  // that row's own inline `log`; falling back to the coalesced top-level
  // string let a logless accepted Candidate B inherit Candidate A's red
  // failure text and gate_log jump target.
  const topLevelLogAllowed = allGates.length === 0;

  const gates = attemptGates;
  const newest = gates.length > 0 ? gates[gates.length - 1] : null;
  let lastRejection: (typeof gates)[number] | null = null;
  for (const gate of gates) {
    if (gate.verdict.trim().toLowerCase() === "rejected") lastRejection = gate;
  }
  const failureGate = lastRejection ?? newest;

  const commitValue = task.candidate ?? task.base ?? null;
  const commitNode: CausalNode = {
    stage: "commit",
    id: nodeId("commit", commitValue ?? "none"),
    title: shortSha(commitValue) ?? "—",
    meta:
      task.base && task.candidate && task.base !== task.candidate
        ? `base ${shortSha(task.base, 12) ?? task.base}`
        : task.kind ?? null,
    detail: commitValue,
    atMs: task.created_at_ms || null,
    tone: commitValue ? "ok" : "muted",
    excerpt: null,
    excerptExpanded: null,
    excerptTruncated: false,
    jump: null,
  };

  const checkpointExcerpt = excerptPair(newest?.log ?? null);
  const checkpointNode: CausalNode = {
    stage: "checkpoint",
    id: nodeId("checkpoint", newest ? `${newest.at_ms}-${newest.verdict}` : "none"),
    title: newest ? newest.verdict : "—",
    meta: newest?.reason ?? newest?.metric ?? null,
    detail: newest ? `${newest.verdict}${newest.reason ? `: ${newest.reason}` : ""}` : null,
    atMs: newest?.at_ms ?? null,
    tone: newest ? verdictTone(newest.verdict) : "muted",
    ...checkpointExcerpt,
    jump: newest?.log?.trim()
      ? { target: "gate_log", gateAtMs: newest.at_ms }
      : null,
  };

  const reportExcerpt = excerptPair(task.report);
  const revision = Number.isFinite(task.revisions) ? task.revisions : 0;
  const reportNode: CausalNode = {
    stage: "report_revision",
    id: nodeId("report_revision", `rev-${revision}`),
    title: `#${revision}`,
    meta: task.report ? null : null,
    detail: task.report,
    atMs: task.updated_at_ms || null,
    tone: task.report ? "ok" : "muted",
    ...reportExcerpt,
    jump: null,
  };

  // Scenario evidence follows the R3 P1-3 log-provenance rule above: the
  // failure gate's own inline log wins when non-blank. The coalesced
  // top-level task.gate_log is eligible ONLY when the task has no per-gate
  // rows at all (`allGates.length === 0`, the legacy fold); as soon as any
  // gates[] row exists it is never used here — even when the scoped failure
  // gate has no inline log — because the column can retain a previous
  // candidate's red failure text across logless rows.
  const inlineFailureLog = failureGate?.log?.trim() ? failureGate.log : null;
  const scenarioLogText: string | null = inlineFailureLog
    ? inlineFailureLog
    : topLevelLogAllowed
      ? (task.gate_log ?? null)
      : null;
  const scenarioExcerpt = excerptPair(scenarioLogText);
  const scenarioNode: CausalNode = {
    stage: "failing_scenario",
    id: nodeId(
      "failing_scenario",
      `${task.scenario ?? "none"}-${failureGate?.at_ms ?? task.updated_at_ms ?? 0}`,
    ),
    title: task.scenario || failureGate?.reason || "—",
    meta: failureGate?.reason && task.scenario ? failureGate.reason : failureGate?.metric ?? null,
    detail: task.scenario,
    atMs: failureGate?.at_ms ?? task.delivered_at_ms ?? task.updated_at_ms ?? null,
    tone: lastRejection ? "bad" : failureGate ? verdictTone(failureGate.verdict) : "muted",
    ...scenarioExcerpt,
    jump: scenarioLogText?.trim()
      ? { target: "gate_log", gateAtMs: failureGate?.at_ms ?? null }
      : task.session_id
        ? { target: "session_trace", sessionId: task.session_id }
        : null,
  };

  return {
    id: `task:${task.id}`,
    source: "task",
    sourceKey: `task-${task.id}`,
    status: classifyCausalStatus({
      taskState: task.state,
      gateVerdicts: gates.map((gate) => gate.verdict),
      ownerJudged: task.state === "landed",
    }),
    sessionId: task.session_id,
    nodes: [commitNode, checkpointNode, reportNode, scenarioNode],
  };
}

/** A 7–40 hex token that contains at least one a–f letter (so 13-digit
 * millisecond timestamps are not mistaken for SHAs). Prefers a full 40. */
const EMBEDDED_SHA_RE = /\b(?<![0-9a-f])(?<sha>[0-9a-f]{40}|[0-9a-f]{7,12})(?![0-9a-f])/gi;

export function extractEmbeddedSha(text: string | null | undefined): string | null {
  if (!text) return null;
  let best: string | null = null;
  for (const match of text.matchAll(EMBEDDED_SHA_RE)) {
    const candidate = match.groups?.sha ?? match[0];
    if (!/[a-f]/i.test(candidate)) continue; // all digits: a timestamp/id
    if (candidate.length === 40) return candidate.toLowerCase();
    if (!best) best = candidate.toLowerCase();
  }
  return best;
}

/** Whole-word verdict mentions in alert text, in appearance order. */
const VERDICT_WORD_RE = /\b(accepted|rejected|incompatible|conflict|no_room|host_fault|stale|aborted|timeout)\b/gi;

export function extractVerdictWords(text: string | null | undefined): string[] {
  if (!text) return [];
  const seen = new Set<string>();
  const ordered: string[] = [];
  for (const match of text.matchAll(VERDICT_WORD_RE)) {
    const word = match[1].toLowerCase();
    if (!seen.has(word)) {
      seen.add(word);
      ordered.push(word);
    }
  }
  return ordered;
}

const SCENARIO_RE = /scenario(?:\s+id)?\s*[=:]\s*["']?([A-Za-z0-9_./-]{2,80})/i;

export function extractScenarioName(text: string | null | undefined): string | null {
  if (!text) return null;
  const match = SCENARIO_RE.exec(text);
  return match ? match[1] : null;
}

/** Build a chain from a `needs_you` alert action item. Returns null for
 * non-alert subjects (the caller renders those with their existing detail). */
export function chainFromAlertAction(item: HomeActionItem): CausalChain | null {
  if (item.subject.kind !== "alert") return null;
  const alert = item.subject;
  const evidence = `${alert.subject}\n${alert.text}`;
  const sha = extractEmbeddedSha(evidence);
  const alertKind = alert.alert_kind.trim().toLowerCase();
  // Only scan free text for gate verdict words when the alert is a gate alert
  // (or an explicit "gate verdict" non-holding alert): free text like
  // "rejected: its handoff was not sealed" in remote_agent_unreported must not
  // fabricate a gate checkpoint or misclassify the alert as `main_red`.
  const verdicts =
    GATE_VERDICT_ALERT_KINDS.has(alertKind) ||
    (!HOLDING_ALERT_KINDS.has(alertKind) && /\bgate\s+verdict\b/i.test(evidence))
      ? extractVerdictWords(evidence)
      : [];
  const scenario = extractScenarioName(evidence);
  // R2 P1-5: an alert the owner already judged carries the verdict on the
  // subject. That explicit fact takes precedence over red/flaky words in
  // the evidence text so the chain resolves to "Owner judged".
  const ownerJudged = typeof alert.verdict === "string" && alert.verdict.trim() !== "";
  const status = classifyCausalStatus({
    ownerJudged,
    alertKind: alert.alert_kind,
    gateVerdicts: verdicts,
  });

  const commitNode: CausalNode = {
    stage: "commit",
    id: nodeId("commit", sha ?? `alert-${alert.alert_key}`),
    title: shortSha(sha) ?? "—",
    meta: sha ? null : alert.alert_kind,
    detail: sha,
    atMs: item.since_ms,
    tone: sha ? "ok" : "muted",
    excerpt: null,
    excerptExpanded: null,
    excerptTruncated: false,
    jump: null,
  };

  const lastVerdict = verdicts[verdicts.length - 1] ?? null;
  const checkpointNode: CausalNode = {
    stage: "checkpoint",
    id: nodeId("checkpoint", lastVerdict ?? alert.alert_kind),
    title: lastVerdict ?? "—",
    meta: lastVerdict ? alert.alert_kind : null,
    detail: lastVerdict ? `${lastVerdict} (${alert.alert_kind})` : null,
    atMs: item.since_ms,
    tone: lastVerdict ? verdictTone(lastVerdict) : "muted",
    excerpt: null,
    excerptExpanded: null,
    excerptTruncated: false,
    jump: null,
  };

  const reportNode: CausalNode = {
    stage: "report_revision",
    id: nodeId("report_revision", "alert-only"),
    title: "—",
    meta: null,
    detail: null,
    atMs: null,
    tone: "muted",
    excerpt: null,
    excerptExpanded: null,
    excerptTruncated: false,
    jump: null,
  };

  const excerpt = excerptPair(alert.text);
  const scenarioNode: CausalNode = {
    stage: "failing_scenario",
    id: nodeId("failing_scenario", scenario ?? alert.alert_key),
    title: scenario ?? (alert.subject || "—"),
    meta: alert.alert_kind,
    detail: scenario ?? alert.text,
    atMs: item.since_ms,
    tone: CAUSAL_STATUS_TONE[status] === "ok" ? "bad" : CAUSAL_STATUS_TONE[status],
    ...excerpt,
    jump: item.session_id
      ? { target: "session_trace", sessionId: item.session_id }
      : null,
  };

  return {
    id: `alert:${alert.alert_key}`,
    source: "alert",
    sourceKey: alert.alert_key,
    status,
    sessionId: item.session_id,
    nodes: [commitNode, checkpointNode, reportNode, scenarioNode],
  };
}
