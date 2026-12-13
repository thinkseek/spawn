// Pure read model & display helpers for task automatic recovery, failover
// audit trail, handler ownership, and upstream double-charge reconciliation
// (issue #735). Zero DOM imports so `node --test` runs it directly.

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
  switch (raw.kind) {
    case "reauth_required":
      return { kind: "reauth_required", pool_id: readOptionalText(raw.pool_id) ?? "unknown" };
    case "verify_side_effect":
      return { kind: "verify_side_effect" };
    case "reconcile_billing":
      return { kind: "reconcile_billing" };
    case "human_takeover":
      return { kind: "human_takeover" };
    default:
      return { kind: "retries_exhausted" };
  }
}

export function normalizeHandlerKind(raw: unknown): HandlerKind | null {
  if (!isRecord(raw)) return null;
  switch (raw.kind) {
    case "worker":
      return {
        kind: "worker",
        node: readOptionalText(raw.node),
        engine: readOptionalText(raw.engine),
        model: readOptionalText(raw.model),
      };
    case "auto_retry": {
      const next = readOptionalNumber(raw.next_retry_at_ms);
      if (next === null) return null;
      return {
        kind: "auto_retry",
        next_retry_at_ms: next,
        attempt: readOptionalNumber(raw.attempt) ?? 1,
        max_attempts: readOptionalNumber(raw.max_attempts) ?? 3,
      };
    }
    case "supervisor":
      return { kind: "supervisor" };
    case "human":
      return { kind: "human", reason: normalizeHumanReason(raw.reason) };
    default:
      return null;
  }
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

export function handlerDisplay(
  handler: HandlerKind,
  locale: Locale,
  now: number,
): { label: string; tone: "ok" | "info" | "wait" | "fail" } {
  switch (handler.kind) {
    case "worker": {
      const who = [handler.node, handler.engine, handler.model].filter(Boolean).join(" · ");
      return {
        label: who
          ? tr(locale, `执行者 · ${who}`, `Worker · ${who}`)
          : tr(locale, "执行者处理中", "Worker running"),
        tone: "info",
      };
    }
    case "auto_retry": {
      const dueIn = Math.max(0, Math.round((handler.next_retry_at_ms - now) / 1000));
      const at = clockTime(handler.next_retry_at_ms);
      const retryMeta = `${handler.attempt}/${handler.max_attempts}`;
      return {
        label: tr(
          locale,
          `自动续办 (${retryMeta}) · ${at} 重试 (${dueIn}s)`,
          `Auto-retry (${retryMeta}) · next ${at} (${dueIn}s)`,
        ),
        tone: "info",
      };
    }
    case "supervisor":
      return {
        label: tr(locale, "主管跟进中", "Supervisor handling"),
        tone: "info",
      };
    case "human":
      switch (handler.reason.kind) {
        case "retries_exhausted":
          return {
            label: tr(locale, "需你处理 · 自动重试已达上限", "Needs you · retries exhausted"),
            tone: "fail",
          };
        case "reauth_required":
          return {
            label: tr(
              locale,
              `需重新认证 · ${handler.reason.pool_id}`,
              `Re-auth required · ${handler.reason.pool_id}`,
            ),
            tone: "fail",
          };
        case "verify_side_effect":
          return {
            label: tr(locale, "需你核对 · 副作用状态不明", "Needs verification · unknown side effects"),
            tone: "fail",
          };
        case "reconcile_billing":
          return {
            label: tr(locale, "需核对账单 · 存在多笔扣费", "Billing check · multiple charges"),
            tone: "wait",
          };
        case "human_takeover":
          return {
            label: tr(locale, "已人工接管（自动重派已停止）", "Human takeover (auto-retry stopped)"),
            tone: "wait",
          };
      }
  }
}

export function recoveryToneClass(tone: "ok" | "info" | "wait" | "fail"): string {
  switch (tone) {
    case "ok":
      return "bg-ok-tint text-success ring-success/25";
    case "fail":
      return "bg-fail-tint text-destructive ring-destructive/25";
    case "wait":
      return "bg-wait-tint text-warning ring-warning/25";
    case "info":
      return "bg-info-tint text-info ring-info/25";
  }
}

export function attemptOutcomeLabel(outcome: AttemptOutcomeKind, locale: Locale): string {
  switch (outcome) {
    case "rate_limited":
      return tr(locale, "限流 429", "429 rate-limited");
    case "quota_exhausted":
      return tr(locale, "额度耗尽", "quota exhausted");
    case "auth_failure":
      return tr(locale, "认证失效", "auth failure");
    case "node_disconnect":
      return tr(locale, "节点断线", "node disconnected");
    case "exit_no_commits":
      return tr(locale, "异常退出（无提交）", "exited (no commits)");
    case "unknown_side_effect":
      return tr(locale, "副作用不明（待核对）", "unknown side effect");
    case "failover_dispatched":
      return tr(locale, "已切换备用候选", "failover dispatched");
    case "scheduled_retry_woken":
      return tr(locale, "按时唤醒重试", "scheduled wake");
    case "succeeded":
      return tr(locale, "交付成功", "succeeded");
    case "escalated":
      return tr(locale, "达到上限已升级", "escalated at cap");
    case "stopped":
      return tr(locale, "已停止自动重派", "auto-retry stopped");
  }
}
