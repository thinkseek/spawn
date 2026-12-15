// Persistent queue helpers and view-model formatters.
import { tr, type Locale } from "../i18n.ts";
import { formatDurationCompact, type ObservabilityBadgeTone } from "./format.ts";
import type {
  AgentQueueItem,
  AgentQueueMode,
  AgentQueueStatus,
  TuiSnapshot,
} from "./types.ts";
import { generateQueueIdempotencyKey } from "./validators.ts";

export interface HeldQueueKey {
  origin: "auto" | "manual";
  key: string;
}

export const freshQueueKey = (): HeldQueueKey => ({
  origin: "auto",
  key: generateQueueIdempotencyKey(),
});

const QUEUE_MODE_META: Record<AgentQueueMode, [string, string, ObservabilityBadgeTone]> = {
  auto: [
    "终端空闲且队列为空时立即发送，否则持久入队",
    "Deliver now if idle and queue empty; otherwise enqueue persistently",
    "info",
  ],
  steer: [
    "如代理忙碌则先中断再立即插队发送",
    "Interrupt active turn if busy and deliver immediately",
    "purple",
  ],
  queue: [
    "不打扰当前回合，持久化追加到队尾",
    "Append persistently to tail without disturbing current turn",
    "neutral",
  ],
  interrupt: [
    "发送终端中断信号（可选附带后续指令文本）",
    "Send terminal interrupt (optional follow-up text)",
    "warning",
  ],
};

export function describeQueueMode(
  mode: AgentQueueMode,
  locale: Locale,
): { label: string; hint: string; tone: ObservabilityBadgeTone } {
  const [zh, en, tone] = QUEUE_MODE_META[mode];
  return { label: mode, hint: tr(locale, zh, en), tone };
}

const QUEUE_STATUS_META: Record<AgentQueueStatus, [string, string, ObservabilityBadgeTone, boolean]> = {
  queued: ["排队中", "queued", "info", false],
  delivering: ["投递中", "delivering", "warning", true],
  delivered: ["已送达", "delivered", "success", false],
  cancelled: ["已取消", "cancelled", "neutral", false],
  failed: ["失败", "failed", "danger", false],
};

export function describeQueueStatus(
  status: AgentQueueStatus,
  locale: Locale,
): { label: string; tone: ObservabilityBadgeTone; live: boolean } {
  const [zh, en, tone, live] = QUEUE_STATUS_META[status];
  return { label: tr(locale, zh, en), tone, live };
}

export interface QueueLeaseView {
  claimedAtMs: number;
  leaseMs: number;
  expiresAtMs: number;
  elapsedMs: number;
  remainingMs: number;
  expired: boolean;
  label: string;
}

export function describeQueueLease(
  item: AgentQueueItem,
  nowMs: number,
  locale: Locale,
): QueueLeaseView | null {
  if (item.status !== "delivering" || item.claimed_at_ms === null) return null;
  const leaseMs = Math.max(1_000, item.lease_ms);
  const elapsedMs = Math.max(0, nowMs - item.claimed_at_ms);
  const expiresAtMs = item.claimed_at_ms + leaseMs;
  const remainingMs = Math.max(0, expiresAtMs - nowMs);
  const expired = remainingMs === 0;
  return {
    claimedAtMs: item.claimed_at_ms,
    leaseMs,
    expiresAtMs,
    elapsedMs,
    remainingMs,
    expired,
    label: expired
      ? tr(
          locale,
          `租约已超时 (${formatDurationCompact(elapsedMs)})`,
          `Lease expired (${formatDurationCompact(elapsedMs)})`,
        )
      : tr(
          locale,
          `租约生效中 · 剩余 ${formatDurationCompact(remainingMs)}`,
          `Lease active · ${formatDurationCompact(remainingMs)} left`,
        ),
  };
}

export type SendPolicyMode =
  | "only_if_guard"
  | "only_if_guard_idle"
  | "only_if_guard_working"
  | "when_unblocked"
  | "force_even_if_blocked"
  | "only_if_idle"
  | "only_if_working";

export const defaultSendPolicyMode = (snapshot: TuiSnapshot | null): SendPolicyMode =>
  snapshot !== null && snapshot.fidelity.fidelity === "styled_vt"
    ? "only_if_guard"
    : "when_unblocked";
