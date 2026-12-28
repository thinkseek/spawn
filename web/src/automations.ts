/** Domain types, normalizers and API for the Spawn Automations panel (`#/automation`). */
import { apiError, apiHeaders, peekApi, readApi, reportUnauthorizedStatus, sameOriginFetch } from "./api.ts";

export type MisfirePolicy = { kind: "skip" } | { kind: "catch_up_once" };

export type TriggerSpec =
  | { kind: "schedule"; cron: string; timezone: string; misfire: MisfirePolicy }
  | { kind: "interval"; every_secs: number; anchor_ms: number; misfire: MisfirePolicy }
  | { kind: "event"; source: string; event_type: string }
  | {
      kind: "long_running";
      limits: {
        max_rounds: number;
        max_spend_usd_micros: number;
        max_wall_clock_ms: number;
        progress_check_every_ms: number;
      };
    };

export type PaidUsageAuth =
  | { kind: "subscription_only" }
  | { kind: "authorized"; max_usd_micros: number; grant_id: string; expires_at_ms: number | null };

export type OutboundAuth =
  | { kind: "draft_only" }
  | {
      kind: "publish_authorized";
      channel: string;
      allowed_recipients: string[];
      grant_id: string;
      expires_at_ms: number | null;
    };

export type DeliveryTarget =
  | { kind: "mission_report"; location: string }
  | { kind: "outbound_channel"; channel: string; recipient: string };

export type AutomationState =
  | { kind: "active" }
  | { kind: "paused"; reason: string }
  | { kind: "completed"; reason: string }
  | { kind: "stopped"; stop_reason: { kind: string } }
  | { kind: "cancelled"; reason: string }
  | { kind: "auth_revoked"; reason: string };

export type OutboundState =
  | { kind: "not_required" }
  | { kind: "draft_ready"; draft_ref: string; created_at_ms: number }
  | { kind: "pending_publish"; idempotency_key: string; channel: string; recipient: string; draft_ref: string }
  | {
      kind: "outcome_unknown";
      idempotency_key: string;
      channel: string;
      recipient: string;
      draft_ref: string;
      attempted_at_ms: number;
      verify_attempts: number;
    }
  | {
      kind: "verified_published";
      idempotency_key: string;
      channel: string;
      recipient: string;
      receipt_id: string;
      verified_at_ms: number;
    }
  | { kind: "publish_blocked"; reason: string; draft_ref: string };

export interface AutomationItem {
  id: number;
  mission_id: number;
  project_boundary: string;
  name: string;
  brief: string;
  trigger_spec: TriggerSpec;
  timezone: string;
  misfire_policy: MisfirePolicy;
  delivery_target: DeliveryTarget;
  paid_auth: PaidUsageAuth;
  outbound_auth: OutboundAuth;
  state: AutomationState;
  generation: number;
  auth_epoch: number;
  rounds_completed: number;
  spent_usd_micros: number;
  next_due_ms: number | null;
}

export interface TimelineRunItem {
  run_id: number;
  automation_id: number;
  automation_name: string;
  mission_id: number;
  task_id: number | null;
  trigger_kind: string;
  dedup_key: string;
  slot_label: string | null;
  status: "queued" | "running" | "completed" | "failed" | "cancelled" | "blocked";
  cost_usd_micros: number;
  billing: string;
  deliverable_ref: string | null;
  outbound_state: OutboundState;
  decision_needed: string | null;
  started_at_ms: number;
  finished_at_ms: number | null;
}

export interface DeliverableLinkItem {
  run_id: number;
  automation_id: number;
  task_id: number | null;
  deliverable_ref: string;
  outbound_state: OutboundState;
}

export interface DecisionNeededItem {
  automation_id: number;
  run_id: number | null;
  category: string;
  summary: string;
  at_ms: number;
}

export interface OvernightSummary {
  total_runs: number;
  completed_runs: number;
  blocked_runs: number;
  cancelled_runs: number;
  total_cost_usd_micros: number;
  paid_cost_usd_micros: number;
  deliverables: DeliverableLinkItem[];
  decisions_needed: DecisionNeededItem[];
}

export interface AutomationsBoard {
  automations: AutomationItem[];
  timeline: TimelineRunItem[];
  summary: OvernightSummary;
}

import { readList, readNumber, readObject } from "./wire.ts";

/** Normalize the `GET /api/automations` payload fail-safely. */
export function normalizeAutomationsBoard(raw: unknown): AutomationsBoard {
  const obj = readObject(raw);
  const automations = readList(obj.automations) as AutomationItem[];
  const timeline = readList(obj.timeline) as TimelineRunItem[];
  const s = readObject(obj.summary);
  return {
    automations,
    timeline,
    summary: {
      total_runs: readNumber(s.total_runs, timeline.length),
      completed_runs: readNumber(s.completed_runs),
      blocked_runs: readNumber(s.blocked_runs),
      cancelled_runs: readNumber(s.cancelled_runs),
      total_cost_usd_micros: readNumber(s.total_cost_usd_micros),
      paid_cost_usd_micros: readNumber(s.paid_cost_usd_micros),
      deliverables: readList(s.deliverables) as DeliverableLinkItem[],
      decisions_needed: readList(s.decisions_needed) as DecisionNeededItem[],
    },
  };
}

export const fetchAutomations = (signal: AbortSignal): Promise<AutomationsBoard> =>
  readApi("/api/automations", signal, normalizeAutomationsBoard);
export const peekAutomations = (): AutomationsBoard | null =>
  peekApi("/api/automations", normalizeAutomationsBoard);

export async function postAutomationAct(
  payload: Record<string, unknown>,
  idempotencyKey: string,
): Promise<unknown> {
  const response = await sameOriginFetch("/api/automations/act", {
    method: "POST",
    headers: { ...apiHeaders(), "Content-Type": "application/json", "Idempotency-Key": idempotencyKey },
    body: JSON.stringify(payload),
  });
  if (!response.ok) {
    reportUnauthorizedStatus(response.status);
    throw apiError(response.status, await response.text(), "write");
  }
  return response.json();
}

export const approveAutomationPublish = (
  runId: number,
  idempotencyKey = `ui-auto-approve-publish-${runId}-${Date.now()}`,
): Promise<unknown> => postAutomationAct(approvePublishPayload(runId), idempotencyKey);

export const formatUsdMicros = (micros: number): string =>
  `$${((Number.isFinite(micros) ? micros : 0) / 1_000_000).toFixed(4)}`;

export function isDraftAwaitingPublishDecision(
  item: DecisionNeededItem,
): item is DecisionNeededItem & { run_id: number } {
  return (
    item.category === "draft_awaiting_publish" &&
    typeof item.run_id === "number" &&
    Number.isInteger(item.run_id) &&
    item.run_id > 0
  );
}

export const approvePublishPayload = (runId: number): { op: "approve_publish"; run_id: number } => ({
  op: "approve_publish",
  run_id: runId,
});

export function describeTrigger(spec: TriggerSpec, locale: "zh" | "en" = "en"): string {
  const zh = locale === "zh";
  switch (spec.kind) {
    case "schedule":
      return zh
        ? `定时 "${spec.cron}"（${spec.timezone}，${spec.misfire.kind}）`
        : `cron "${spec.cron}" (${spec.timezone}, ${spec.misfire.kind})`;
    case "interval":
      return zh
        ? `每 ${spec.every_secs}s（${spec.misfire.kind}）`
        : `every ${spec.every_secs}s (${spec.misfire.kind})`;
    case "event":
      return zh
        ? `事件 ${spec.source}/${spec.event_type}`
        : `event ${spec.source}/${spec.event_type}`;
    case "long_running":
      return zh
        ? `长程上限 ${spec.limits.max_rounds} 轮 / ${formatUsdMicros(spec.limits.max_spend_usd_micros)}`
        : `long-run max ${spec.limits.max_rounds} rounds / ${formatUsdMicros(spec.limits.max_spend_usd_micros)}`;
  }
}
