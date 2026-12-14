import type { HomeActionItem } from "./homeModel.ts";
import type { RsiTaskDetail } from "./rsi.ts";

export type CausalStage = "commit" | "checkpoint" | "report_revision" | "failing_scenario";
export type CausalStatus = "owner_judged" | "holding" | "main_red" | "flaky";
export type CausalTone = "ok" | "warn" | "bad" | "info" | "muted";
export type CausalJumpTarget = "gate_log" | "session_trace";

export interface CausalJump {
  target: CausalJumpTarget;
  gateAtMs?: number | null;
  sessionId?: string | null;
}

export interface CausalNode {
  stage: CausalStage;
  id: string;
  title: string;
  meta: string | null;
  detail: string | null;
  atMs: number | null;
  tone: CausalTone;
  excerpt: string | null;
  excerptExpanded: string | null;
  excerptTruncated: boolean;
  jump: CausalJump | null;
}

export interface CausalChain {
  id: string;
  source: "task" | "alert";
  sourceKey: string;
  status: CausalStatus;
  sessionId: string | null;
  nodes: readonly CausalNode[];
}

export const CAUSAL_EXCERPT_PREVIEW_CHARS = 280;
export const CAUSAL_EXCERPT_EXPANDED_CHARS = 6_000;
export const CAUSAL_STAGE_ORDER: readonly CausalStage[] = [
  "commit",
  "checkpoint",
  "report_revision",
  "failing_scenario",
];

export const CAUSAL_STAGE_WORDS: Record<CausalStage, { zh: string; en: string }> = {
  commit: { zh: "提交", en: "Commit" },
  checkpoint: { zh: "检查点", en: "Checkpoint" },
  report_revision: { zh: "报告修订", en: "Report revision" },
  failing_scenario: { zh: "失败场景", en: "Failing scenario" },
};

export const CAUSAL_STATUS_WORDS: Record<CausalStatus, { zh: string; en: string }> = {
  owner_judged: { zh: "Owner 已判定", en: "Owner judged" },
  holding: { zh: "等待处理", en: "Holding" },
  main_red: { zh: "主线红灯", en: "Main red" },
  flaky: { zh: "疑似波动", en: "Flaky" },
};

export const CAUSAL_STATUS_TONE: Record<CausalStatus, CausalTone> = {
  owner_judged: "ok",
  holding: "warn",
  main_red: "bad",
  flaky: "info",
};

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

export function verdictTone(verdict: string | null | undefined): CausalTone {
  return verdict ? (VERDICT_TONE[verdict.trim().toLowerCase()] ?? "muted") : "muted";
}

export function shortSha(value: string | null | undefined, len = 7): string | null {
  if (value == null) return null;
  const trimmed = value.trim();
  if (!trimmed) return null;
  const keep = Number.isFinite(len) && len >= 1 ? Math.floor(len) : 7;
  if (/^[0-9a-f]{7,40}$/i.test(trimmed)) return trimmed.slice(0, keep).toLowerCase();
  return trimmed.length <= keep + 2 ? trimmed : `${trimmed.slice(0, keep)}…`;
}

export interface BoundedExcerpt {
  readonly text: string;
  readonly truncated: boolean;
}

export function boundExcerpt(
  text: string | null | undefined,
  maxChars: number = CAUSAL_EXCERPT_PREVIEW_CHARS,
): BoundedExcerpt {
  if (text == null) return { text: "", truncated: false };
  const normalized = text.replace(/\r\n?/g, "\n");
  const cap =
    Number.isFinite(maxChars) && maxChars >= 1
      ? Math.floor(maxChars)
      : CAUSAL_EXCERPT_PREVIEW_CHARS;
  const chars = Array.from(normalized);
  return chars.length <= cap
    ? { text: normalized, truncated: false }
    : { text: `${chars.slice(0, cap).join("")}…`, truncated: true };
}

function excerptPair(
  text: string | null | undefined,
): Pick<CausalNode, "excerpt" | "excerptExpanded" | "excerptTruncated"> {
  if (!text) return { excerpt: null, excerptExpanded: null, excerptTruncated: false };
  const preview = boundExcerpt(text, CAUSAL_EXCERPT_PREVIEW_CHARS);
  return {
    excerpt: preview.text,
    excerptExpanded: boundExcerpt(text, CAUSAL_EXCERPT_EXPANDED_CHARS).text,
    excerptTruncated: preview.truncated,
  };
}

export interface CausalStatusFacts {
  ownerJudged?: boolean;
  taskState?: string | null;
  gateVerdicts?: readonly string[];
  alertKind?: string | null;
}

const HOLDING_VERDICTS = new Set([
  "conflict",
  "incompatible",
  "stale",
  "no_room",
  "blocked",
  "holding",
]);
const TRANSIENT_VERDICTS = new Set(["host_fault", "aborted", "cancelled", "canceled", "timeout"]);
const HOLDING_ALERT_KINDS = new Set([
  "mission_halted",
  "mission_state",
  "task_state",
  "source_away",
  "owner_request_waiting",
  "gate_base_disagrees",
  "task_parked",
  "task_revise_stalled",
  "task_gate_wait_stalled",
  "host_fault_streak",
  "remote_agent_dead_letter",
  "remote_agent_unreported",
  "remote_queue_admission_blocked",
  "rewrite_refused",
]);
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

export function classifyCausalStatus(facts: CausalStatusFacts): CausalStatus {
  if (facts.ownerJudged === true) return "owner_judged";
  const state = (facts.taskState ?? "").trim().toLowerCase();
  if (state === "landed") return "owner_judged";

  const verdicts = (facts.gateVerdicts ?? []).map((v) => v.trim().toLowerCase());
  const rejectionIndexes: number[] = [];
  let firstRejection = -1;
  let lastAccepted = -1;
  let transient = false;
  verdicts.forEach((v, i) => {
    if (v === "rejected") {
      rejectionIndexes.push(i);
      if (firstRejection === -1) firstRejection = i;
    }
    if (v === "accepted" || v === "passed") lastAccepted = i;
    if (TRANSIENT_VERDICTS.has(v)) transient = true;
  });
  const lastVerdict = verdicts[verdicts.length - 1] ?? null;
  if (rejectionIndexes.length > 0 || lastVerdict === "rejected") {
    return transient ||
      rejectionIndexes.length >= 2 ||
      (firstRejection !== -1 && lastAccepted > firstRejection)
      ? "flaky"
      : "main_red";
  }
  if (lastVerdict && HOLDING_VERDICTS.has(lastVerdict)) return "holding";
  if (transient) return "flaky";

  const kind = (facts.alertKind ?? "").trim().toLowerCase();
  if (kind) {
    if (RED_ALERT_KINDS.has(kind)) return "main_red";
    if (HOLDING_ALERT_KINDS.has(kind)) return "holding";
    if (TRANSIENT_ALERT_KINDS.has(kind)) return "flaky";
    if (/fail|red|reject|defect|crash|error|fatal/.test(kind)) return "main_red";
    if (/halt|hold|wait|park|away|stall|stuck|idle/.test(kind)) return "holding";
    if (/disk|memory|tmpfs|backup|host|node|down|behind|timeout|budget|auth/.test(kind))
      return "flaky";
  }
  return "holding";
}

const EMPTY_EXCERPT = { excerpt: null, excerptExpanded: null, excerptTruncated: false } as const;

export function chainFromTaskDetail(task: RsiTaskDetail): CausalChain {
  const allGates = task.gates ?? [];
  const currentCandidate = task.candidate?.trim() || null;
  const candidateScoped =
    currentCandidate !== null && allGates.some((g) => (g.candidate ?? "").trim() !== "");
  const gates = candidateScoped
    ? allGates.filter((g) => (g.candidate ?? "").trim() === currentCandidate)
    : allGates;
  const newest = gates[gates.length - 1] ?? null;
  let lastRejection: (typeof gates)[number] | null = null;
  for (const g of gates) if (g.verdict.trim().toLowerCase() === "rejected") lastRejection = g;
  const failureGate = lastRejection ?? newest;

  const commitValue = task.candidate ?? task.base ?? null;
  const commitNode: CausalNode = {
    stage: "commit",
    id: `commit:${commitValue ?? "none"}`,
    title: shortSha(commitValue) ?? "—",
    meta:
      task.base && task.candidate && task.base !== task.candidate
        ? `base ${shortSha(task.base, 12) ?? task.base}`
        : (task.kind ?? null),
    detail: commitValue,
    atMs: task.created_at_ms || null,
    tone: commitValue ? "ok" : "muted",
    ...EMPTY_EXCERPT,
    jump: null,
  };

  const checkpointNode: CausalNode = {
    stage: "checkpoint",
    id: `checkpoint:${newest ? `${newest.at_ms}-${newest.verdict}` : "none"}`,
    title: newest ? newest.verdict : "—",
    meta: newest?.reason ?? newest?.metric ?? null,
    detail: newest ? `${newest.verdict}${newest.reason ? `: ${newest.reason}` : ""}` : null,
    atMs: newest?.at_ms ?? null,
    tone: newest ? verdictTone(newest.verdict) : "muted",
    ...excerptPair(newest?.log ?? null),
    jump: newest?.log?.trim() ? { target: "gate_log", gateAtMs: newest.at_ms } : null,
  };

  const revision = Number.isFinite(task.revisions) ? task.revisions : 0;
  const reportNode: CausalNode = {
    stage: "report_revision",
    id: `report_revision:rev-${revision}`,
    title: `#${revision}`,
    meta: null,
    detail: task.report,
    atMs: task.updated_at_ms || null,
    tone: task.report ? "ok" : "muted",
    ...excerptPair(task.report),
    jump: null,
  };

  const scenarioLogText = failureGate?.log?.trim()
    ? failureGate.log
    : allGates.length === 0
      ? (task.gate_log ?? null)
      : null;
  const scenarioNode: CausalNode = {
    stage: "failing_scenario",
    id: `failing_scenario:${task.scenario ?? "none"}-${failureGate?.at_ms ?? task.updated_at_ms ?? 0}`,
    title: task.scenario || failureGate?.reason || "—",
    meta: failureGate?.reason && task.scenario ? failureGate.reason : (failureGate?.metric ?? null),
    detail: task.scenario,
    atMs: failureGate?.at_ms ?? task.delivered_at_ms ?? task.updated_at_ms ?? null,
    tone: lastRejection ? "bad" : failureGate ? verdictTone(failureGate.verdict) : "muted",
    ...excerptPair(scenarioLogText),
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
      gateVerdicts: gates.map((g) => g.verdict),
      ownerJudged: task.state === "landed",
    }),
    sessionId: task.session_id,
    nodes: [commitNode, checkpointNode, reportNode, scenarioNode],
  };
}

const EMBEDDED_SHA_RE = /\b(?<![0-9a-f])(?<sha>[0-9a-f]{40}|[0-9a-f]{7,12})(?![0-9a-f])/gi;
const VERDICT_WORD_RE =
  /\b(accepted|rejected|incompatible|conflict|no_room|host_fault|stale|aborted|timeout)\b/gi;
const SCENARIO_RE = /scenario(?:\s+id)?\s*[=:]\s*["']?([A-Za-z0-9_./-]{2,80})/i;

export function extractEmbeddedSha(text: string | null | undefined): string | null {
  if (!text) return null;
  let best: string | null = null;
  for (const m of text.matchAll(EMBEDDED_SHA_RE)) {
    const candidate = m.groups?.sha ?? m[0];
    if (!/[a-f]/i.test(candidate)) continue;
    if (candidate.length === 40) return candidate.toLowerCase();
    if (!best) best = candidate.toLowerCase();
  }
  return best;
}

export function extractVerdictWords(text: string | null | undefined): string[] {
  if (!text) return [];
  const seen = new Set<string>();
  for (const m of text.matchAll(VERDICT_WORD_RE)) seen.add(m[1].toLowerCase());
  return [...seen];
}

export function extractScenarioName(text: string | null | undefined): string | null {
  return text ? (SCENARIO_RE.exec(text)?.[1] ?? null) : null;
}

export function chainFromAlertAction(item: HomeActionItem): CausalChain | null {
  if (item.subject.kind !== "alert") return null;
  const alert = item.subject;
  const evidence = `${alert.subject}\n${alert.text}`;
  const sha = extractEmbeddedSha(evidence);
  const alertKind = alert.alert_kind.trim().toLowerCase();
  const verdicts =
    GATE_VERDICT_ALERT_KINDS.has(alertKind) ||
    (!HOLDING_ALERT_KINDS.has(alertKind) && /\bgate\s+verdict\b/i.test(evidence))
      ? extractVerdictWords(evidence)
      : [];
  const scenario = extractScenarioName(evidence);
  const status = classifyCausalStatus({
    ownerJudged: typeof alert.verdict === "string" && alert.verdict.trim() !== "",
    alertKind: alert.alert_kind,
    gateVerdicts: verdicts,
  });
  const lastVerdict = verdicts[verdicts.length - 1] ?? null;

  return {
    id: `alert:${alert.alert_key}`,
    source: "alert",
    sourceKey: alert.alert_key,
    status,
    sessionId: item.session_id,
    nodes: [
      {
        stage: "commit",
        id: `commit:${sha ?? `alert-${alert.alert_key}`}`,
        title: shortSha(sha) ?? "—",
        meta: sha ? null : alert.alert_kind,
        detail: sha,
        atMs: item.since_ms,
        tone: sha ? "ok" : "muted",
        ...EMPTY_EXCERPT,
        jump: null,
      },
      {
        stage: "checkpoint",
        id: `checkpoint:${lastVerdict ?? alert.alert_kind}`,
        title: lastVerdict ?? "—",
        meta: lastVerdict ? alert.alert_kind : null,
        detail: lastVerdict ? `${lastVerdict} (${alert.alert_kind})` : null,
        atMs: item.since_ms,
        tone: lastVerdict ? verdictTone(lastVerdict) : "muted",
        ...EMPTY_EXCERPT,
        jump: null,
      },
      {
        stage: "report_revision",
        id: "report_revision:alert-only",
        title: "—",
        meta: null,
        detail: null,
        atMs: null,
        tone: "muted",
        ...EMPTY_EXCERPT,
        jump: null,
      },
      {
        stage: "failing_scenario",
        id: `failing_scenario:${scenario ?? alert.alert_key}`,
        title: scenario ?? (alert.subject || "—"),
        meta: alert.alert_kind,
        detail: scenario ?? alert.text,
        atMs: item.since_ms,
        tone: CAUSAL_STATUS_TONE[status] === "ok" ? "bad" : CAUSAL_STATUS_TONE[status],
        ...excerptPair(alert.text),
        jump: item.session_id ? { target: "session_trace", sessionId: item.session_id } : null,
      },
    ],
  };
}
