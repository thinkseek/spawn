// Read model & display helpers for task recovery, failover audit trail, and billing reconciliation (#735).
import type { Locale } from "./i18n.ts";
import { tr } from "./i18n.ts";
import { clockTime } from "./format.ts";
import { isRecord, readOptionalNumber, readOptionalText } from "./wire.ts";

export type HumanDecisionReason =
  | { kind: "retries_exhausted" }
  | { kind: "reauth_required"; pool_id: string }
  | { kind: "verify_side_effect" }
  | { kind: "reconcile_billing" }
  | { kind: "human_takeover" };

export type HandlerKind =
  | { kind: "worker"; node?: string | null; engine?: string | null; model?: string | null }
  | { kind: "auto_retry"; next_retry_at_ms: number; attempt: number; max_attempts: number }
  | { kind: "supervisor" }
  | { kind: "human"; reason: HumanDecisionReason };

export type AttemptOutcomeKind =
  | "rate_limited"
  | "quota_exhausted"
  | "auth_failure"
  | "node_disconnect"
  | "exit_no_commits"
  | "unknown_side_effect"
  | "failover_dispatched"
  | "scheduled_retry_woken"
  | "succeeded"
  | "escalated"
  | "stopped";

export interface RecoveryAttemptRecord {
  attempt: number;
  job_id: string;
  at_ms: number;
  engine: string | null;
  model: string | null;
  preset_id: string | null;
  quota_pool: string | null;
  outcome: { kind: AttemptOutcomeKind };
  reason: string;
  fallback_to_preset: string | null;
  fallback_to_pool: string | null;
  next_retry_at_ms: number | null;
}

export type RecoveryPhase =
  | { kind: "clear" }
  | {
      kind: "scheduled_retry";
      attempt: number;
      max_attempts: number;
      next_retry_at_ms: number;
      wake_seq: number;
      reason: string;
    }
  | { kind: "escalated"; attempts: number; max_attempts: number; reason: string }
  | { kind: "reauth_required"; pool_id: string; reason: string }
  | { kind: "needs_verification"; job_id: string; reason: string }
  | {
      kind: "stopped_by_control";
      stop_reason: { kind: "cancelled" | "paused" | "human_takeover" };
      by: string;
    };

export interface TaskChargeRecord {
  task_id: number;
  execution_id: string;
  message_id: string;
  model: string;
  usd: string;
  at_ms: number;
}

export interface BillingReconciliationAlert {
  task_id: number;
  bill_count: number;
  total_usd: string;
  reason: string;
  preserved_bills: TaskChargeRecord[];
}

export interface TaskRecoveryView {
  handler: HandlerKind;
  phase: RecoveryPhase;
  attempts: RecoveryAttemptRecord[];
  billing_reconciliation: BillingReconciliationAlert | null;
  updated_at_ms: number | null;
}

function normalizeHumanReason(raw: unknown): HumanDecisionReason {
  if (!isRecord(raw)) return { kind: "retries_exhausted" };
  if (raw.kind === "reauth_required")
    return { kind: "reauth_required", pool_id: readOptionalText(raw.pool_id) ?? "unknown" };
  if (
    raw.kind === "verify_side_effect" ||
    raw.kind === "reconcile_billing" ||
    raw.kind === "human_takeover"
  )
    return { kind: raw.kind };
  return { kind: "retries_exhausted" };
}

export function normalizeHandlerKind(raw: unknown): HandlerKind | null {
  if (!isRecord(raw)) return null;
  if (raw.kind === "worker") {
    return {
      kind: "worker",
      node: readOptionalText(raw.node),
      engine: readOptionalText(raw.engine),
      model: readOptionalText(raw.model),
    };
  }
  if (raw.kind === "auto_retry") {
    const next = readOptionalNumber(raw.next_retry_at_ms);
    return next === null
      ? null
      : {
          kind: "auto_retry",
          next_retry_at_ms: next,
          attempt: readOptionalNumber(raw.attempt) ?? 1,
          max_attempts: readOptionalNumber(raw.max_attempts) ?? 3,
        };
  }
  if (raw.kind === "supervisor") return { kind: "supervisor" };
  if (raw.kind === "human") return { kind: "human", reason: normalizeHumanReason(raw.reason) };
  return null;
}

export function normalizeTaskRecovery(raw: unknown): TaskRecoveryView | null {
  if (!isRecord(raw)) return null;
  const handler = normalizeHandlerKind(raw.handler);
  if (!handler || !isRecord(raw.phase) || typeof raw.phase.kind !== "string") return null;
  const attempts = Array.isArray(raw.attempts)
    ? raw.attempts.filter(
        (a): a is RecoveryAttemptRecord =>
          isRecord(a) && isRecord(a.outcome) && typeof a.outcome.kind === "string",
      )
    : [];
  const billing =
    isRecord(raw.billing_reconciliation) &&
    typeof raw.billing_reconciliation.bill_count === "number" &&
    typeof raw.billing_reconciliation.total_usd === "string" &&
    Array.isArray(raw.billing_reconciliation.preserved_bills)
      ? (raw.billing_reconciliation as unknown as BillingReconciliationAlert)
      : null;
  return {
    handler,
    phase: raw.phase as unknown as RecoveryPhase,
    attempts,
    billing_reconciliation: billing,
    updated_at_ms: readOptionalNumber(raw.updated_at_ms),
  };
}

const HUMAN_REASON_DISPLAY: Record<
  Exclude<HumanDecisionReason["kind"], "reauth_required">,
  readonly [zh: string, en: string, tone: "wait" | "fail"]
> = {
  retries_exhausted: ["需你处理 · 自动重试已达上限", "Needs you · retries exhausted", "fail"],
  verify_side_effect: ["需你核对 · 副作用状态不明", "Needs verification · unknown side effects", "fail"],
  reconcile_billing: ["需核对账单 · 存在多笔扣费", "Billing check · multiple charges", "wait"],
  human_takeover: ["已人工接管（自动重派已停止）", "Human takeover (auto-retry stopped)", "wait"],
};

export function handlerDisplay(
  handler: HandlerKind,
  locale: Locale,
  now: number,
): { label: string; tone: "ok" | "info" | "wait" | "fail" } {
  if (handler.kind === "worker") {
    const who = [handler.node, handler.engine, handler.model].filter(Boolean).join(" · ");
    return {
      label: who
        ? tr(locale, `执行者 · ${who}`, `Worker · ${who}`)
        : tr(locale, "执行者处理中", "Worker running"),
      tone: "info",
    };
  }
  if (handler.kind === "auto_retry") {
    const dueIn = Math.max(0, Math.round((handler.next_retry_at_ms - now) / 1000));
    const at = clockTime(handler.next_retry_at_ms);
    const meta = `${handler.attempt}/${handler.max_attempts}`;
    return {
      label: tr(
        locale,
        `自动续办 (${meta}) · ${at} 重试 (${dueIn}s)`,
        `Auto-retry (${meta}) · next ${at} (${dueIn}s)`,
      ),
      tone: "info",
    };
  }
  if (handler.kind === "supervisor")
    return { label: tr(locale, "主管跟进中", "Supervisor handling"), tone: "info" };
  if (handler.reason.kind === "reauth_required") {
    return {
      label: tr(
        locale,
        `需重新认证 · ${handler.reason.pool_id}`,
        `Re-auth required · ${handler.reason.pool_id}`,
      ),
      tone: "fail",
    };
  }
  const [zh, en, tone] = HUMAN_REASON_DISPLAY[handler.reason.kind];
  return { label: tr(locale, zh, en), tone };
}

const RECOVERY_TONE_CLASS = {
  ok: "bg-ok-tint text-success ring-success/25",
  fail: "bg-fail-tint text-destructive ring-destructive/25",
  wait: "bg-wait-tint text-warning ring-warning/25",
  info: "bg-info-tint text-info ring-info/25",
} as const;

export const recoveryToneClass = (tone: keyof typeof RECOVERY_TONE_CLASS): string =>
  RECOVERY_TONE_CLASS[tone];

const OUTCOME_LABELS: Record<AttemptOutcomeKind, readonly [zh: string, en: string]> = {
  rate_limited: ["限流 429", "429 rate-limited"],
  quota_exhausted: ["额度耗尽", "quota exhausted"],
  auth_failure: ["认证失效", "auth failure"],
  node_disconnect: ["节点断线", "node disconnected"],
  exit_no_commits: ["异常退出（无提交）", "exited (no commits)"],
  unknown_side_effect: ["副作用不明（待核对）", "unknown side effect"],
  failover_dispatched: ["已切换备用候选", "failover dispatched"],
  scheduled_retry_woken: ["按时唤醒重试", "scheduled wake"],
  succeeded: ["交付成功", "succeeded"],
  escalated: ["达到上限已升级", "escalated at cap"],
  stopped: ["已停止自动重派", "auto-retry stopped"],
};

export const attemptOutcomeLabel = (outcome: AttemptOutcomeKind, locale: Locale): string =>
  tr(locale, OUTCOME_LABELS[outcome][0], OUTCOME_LABELS[outcome][1]);
