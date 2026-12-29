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
  flaky: { zh: "结果不稳定", en: "Flaky" },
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
  return verdict && Object.hasOwn(VERDICT_TONE, verdict.trim().toLowerCase()) ? VERDICT_TONE[verdict.trim().toLowerCase()] : "muted";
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

  return "holding";
}

const makeNode = (
  stage: CausalStage,
  id: string,
  title: string,
  opts: Partial<Omit<CausalNode, "stage" | "id" | "title">> & { excerptFrom?: string | null } = {},
): CausalNode => ({
  stage,
  id,
  title,
  meta: opts.meta ?? null,
  detail: opts.detail ?? null,
  atMs: opts.atMs ?? null,
  tone: opts.tone ?? "muted",
  ...excerptPair(opts.excerptFrom),
  jump: opts.jump ?? null,
});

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
  const revision = Number.isFinite(task.revisions) ? task.revisions : 0;
  const scenarioLogText = failureGate?.log?.trim()
    ? failureGate.log
    : allGates.length === 0
      ? (task.gate_log ?? null)
      : null;

  return {
    id: `task:${task.id}`,
    status: classifyCausalStatus({
      taskState: task.state,
      gateVerdicts: gates.map((g) => g.verdict),
      ownerJudged: task.state === "landed",
    }),
    sessionId: task.session_id,
    nodes: [
      makeNode("commit", `commit:${commitValue ?? "none"}`, shortSha(commitValue) ?? "—", {
        meta:
          task.base && task.candidate && task.base !== task.candidate
            ? `base ${shortSha(task.base, 12) ?? task.base}`
            : (task.kind ?? null),
        detail: commitValue,
        atMs: task.created_at_ms || null,
        tone: commitValue ? "ok" : "muted",
      }),
      makeNode(
        "checkpoint",
        `checkpoint:${newest ? `${newest.at_ms}-${newest.verdict}` : "none"}`,
        newest ? newest.verdict : "—",
        {
          meta: newest?.reason ?? newest?.metric ?? null,
          detail: newest ? `${newest.verdict}${newest.reason ? `: ${newest.reason}` : ""}` : null,
          atMs: newest?.at_ms ?? null,
          tone: newest ? verdictTone(newest.verdict) : "muted",
          excerptFrom: newest?.log ?? null,
          jump: newest?.log?.trim() ? { target: "gate_log", gateAtMs: newest.at_ms } : null,
        },
      ),
      makeNode("report_revision", `report_revision:rev-${revision}`, `#${revision}`, {
        detail: task.report,
        atMs: task.updated_at_ms || null,
        tone: task.report ? "ok" : "muted",
        excerptFrom: task.report,
      }),
      makeNode(
        "failing_scenario",
        `failing_scenario:${task.scenario ?? "none"}-${failureGate?.at_ms ?? task.updated_at_ms ?? 0}`,
        task.scenario || failureGate?.reason || "—",
        {
          meta:
            failureGate?.reason && task.scenario
              ? failureGate.reason
              : (failureGate?.metric ?? null),
          detail: task.scenario,
          atMs: failureGate?.at_ms ?? task.delivered_at_ms ?? task.updated_at_ms ?? null,
          tone: lastRejection ? "bad" : failureGate ? verdictTone(failureGate.verdict) : "muted",
          excerptFrom: scenarioLogText,
          jump: scenarioLogText?.trim()
            ? { target: "gate_log", gateAtMs: failureGate?.at_ms ?? null }
            : task.session_id
              ? { target: "session_trace", sessionId: task.session_id }
              : null,
        },
      ),
    ],
  };
}
