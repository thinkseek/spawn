/** Domain types, normalizers and API for the Spawn Automations panel (`#/automation`). */
import { apiError, apiHeaders, getAuthEpoch, peekApi, readApi, reportUnauthorizedStatus, sameOriginFetch } from "./api.ts";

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
      kind: "sending";
      idempotency_key: string;
      channel: string;
      recipient: string;
      draft_ref: string;
      attempted_at_ms: number;
      verify_attempts: number;
    }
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

import { readEnumOrNull, readMapped, readNumber, readObject, readOptionalNumber, readOptionalText, readStrings, readText } from "./wire.ts";
const idOrNull = (v: unknown): number | null => { const n = readOptionalNumber(v); return n !== null && Number.isInteger(n) && n > 0 ? n : null; };
const misfireOf = (v: unknown): MisfirePolicy => ({ kind: readObject(v).kind === "catch_up_once" ? "catch_up_once" : "skip" });
function readTrigger(raw: unknown): TriggerSpec | null {
  const o = readObject(raw), k = readEnumOrNull(o.kind, ["schedule", "interval", "event", "long_running"] as const);
  if (k === "schedule") return { kind: k, cron: readText(o.cron), timezone: readText(o.timezone), misfire: misfireOf(o.misfire) };
  if (k === "interval") return { kind: k, every_secs: readNumber(o.every_secs), anchor_ms: readNumber(o.anchor_ms), misfire: misfireOf(o.misfire) };
  if (k === "event") return { kind: k, source: readText(o.source), event_type: readText(o.event_type) };
  if (k === "long_running") { const l = readObject(o.limits); return { kind: k, limits: { max_rounds: readNumber(l.max_rounds), max_spend_usd_micros: readNumber(l.max_spend_usd_micros), max_wall_clock_ms: readNumber(l.max_wall_clock_ms), progress_check_every_ms: readNumber(l.progress_check_every_ms) } }; }
  return null;
}
function readState(raw: unknown): AutomationState {
  const o = readObject(raw), k = readEnumOrNull(o.kind, ["active", "paused", "completed", "stopped", "cancelled", "auth_revoked"] as const);
  if (k === "active") return { kind: k };
  if (k === "stopped") return { kind: k, stop_reason: { kind: readText(readObject(o.stop_reason).kind, "unknown") } };
  if (k === "paused" || k === "completed" || k === "cancelled" || k === "auth_revoked") return { kind: k, reason: readText(o.reason) };
  return { kind: "stopped", stop_reason: { kind: "unknown" } };
}
const readPaid = (raw: unknown): PaidUsageAuth => { const o = readObject(raw); return readEnumOrNull(o.kind, ["subscription_only", "authorized"] as const) === "authorized" ? { kind: "authorized", max_usd_micros: readNumber(o.max_usd_micros), grant_id: readText(o.grant_id), expires_at_ms: readOptionalNumber(o.expires_at_ms) } : { kind: "subscription_only" }; };
const readOutbound = (raw: unknown): OutboundAuth => { const o = readObject(raw); return readEnumOrNull(o.kind, ["draft_only", "publish_authorized"] as const) === "publish_authorized" ? { kind: "publish_authorized", channel: readText(o.channel), allowed_recipients: readStrings(o.allowed_recipients), grant_id: readText(o.grant_id), expires_at_ms: readOptionalNumber(o.expires_at_ms) } : { kind: "draft_only" }; };
const readTarget = (raw: unknown): DeliveryTarget => { const o = readObject(raw); return readEnumOrNull(o.kind, ["mission_report", "outbound_channel"] as const) === "outbound_channel" ? { kind: "outbound_channel", channel: readText(o.channel), recipient: readText(o.recipient) } : { kind: "mission_report", location: readText(o.location) }; };
function readOutboundState(raw: unknown): OutboundState {
  const o = readObject(raw), k = readEnumOrNull(o.kind, ["not_required", "draft_ready", "pending_publish", "sending", "outcome_unknown", "verified_published", "publish_blocked"] as const);
  if (k === "draft_ready") return { kind: k, draft_ref: readText(o.draft_ref), created_at_ms: readNumber(o.created_at_ms) };
  if (k === "pending_publish") return { kind: k, idempotency_key: readText(o.idempotency_key), channel: readText(o.channel), recipient: readText(o.recipient), draft_ref: readText(o.draft_ref) };
  if (k === "sending") return { kind: k, idempotency_key: readText(o.idempotency_key), channel: readText(o.channel), recipient: readText(o.recipient), draft_ref: readText(o.draft_ref), attempted_at_ms: readNumber(o.attempted_at_ms), verify_attempts: readNumber(o.verify_attempts) };
  if (k === "outcome_unknown") return { kind: k, idempotency_key: readText(o.idempotency_key), channel: readText(o.channel), recipient: readText(o.recipient), draft_ref: readText(o.draft_ref), attempted_at_ms: readNumber(o.attempted_at_ms), verify_attempts: readNumber(o.verify_attempts) };
  if (k === "verified_published") return { kind: k, idempotency_key: readText(o.idempotency_key), channel: readText(o.channel), recipient: readText(o.recipient), receipt_id: readText(o.receipt_id), verified_at_ms: readNumber(o.verified_at_ms) };
  if (k === "publish_blocked") return { kind: k, reason: readText(o.reason), draft_ref: readText(o.draft_ref) };
  return { kind: "not_required" };
}
const readAutomation = (raw: unknown): AutomationItem | null => {
  const o = readObject(raw), id = idOrNull(o.id), trigger_spec = readTrigger(o.trigger_spec);
  return id === null || trigger_spec === null ? null : { id, mission_id: readNumber(o.mission_id), project_boundary: readText(o.project_boundary), name: readText(o.name), brief: readText(o.brief), trigger_spec, timezone: readText(o.timezone), misfire_policy: misfireOf(o.misfire_policy), delivery_target: readTarget(o.delivery_target), paid_auth: readPaid(o.paid_auth), outbound_auth: readOutbound(o.outbound_auth), state: readState(o.state), generation: readNumber(o.generation), auth_epoch: readNumber(o.auth_epoch), rounds_completed: readNumber(o.rounds_completed), spent_usd_micros: readNumber(o.spent_usd_micros), next_due_ms: readOptionalNumber(o.next_due_ms) };
};
const readTimelineRun = (raw: unknown): TimelineRunItem | null => {
  const o = readObject(raw), run_id = idOrNull(o.run_id);
  return run_id === null ? null : { run_id, automation_id: readNumber(o.automation_id), automation_name: readText(o.automation_name), mission_id: readNumber(o.mission_id), task_id: readOptionalNumber(o.task_id), trigger_kind: readText(o.trigger_kind), dedup_key: readText(o.dedup_key), slot_label: readOptionalText(o.slot_label), status: readEnumOrNull(o.status, ["queued", "running", "completed", "failed", "cancelled", "blocked"] as const) ?? "blocked", cost_usd_micros: readNumber(o.cost_usd_micros), billing: readText(o.billing), deliverable_ref: readOptionalText(o.deliverable_ref), outbound_state: readOutboundState(o.outbound_state), decision_needed: readOptionalText(o.decision_needed), started_at_ms: readNumber(o.started_at_ms), finished_at_ms: readOptionalNumber(o.finished_at_ms) };
};
const readDeliverable = (raw: unknown): DeliverableLinkItem | null => { const o = readObject(raw), run_id = idOrNull(o.run_id); return run_id === null ? null : { run_id, automation_id: readNumber(o.automation_id), task_id: readOptionalNumber(o.task_id), deliverable_ref: readText(o.deliverable_ref), outbound_state: readOutboundState(o.outbound_state) }; };
const readDecision = (raw: unknown): DecisionNeededItem | null => { const o = readObject(raw), automation_id = idOrNull(o.automation_id); return automation_id === null ? null : { automation_id, run_id: idOrNull(o.run_id), category: readText(o.category), summary: readText(o.summary), at_ms: readNumber(o.at_ms) }; };
/** Normalize the `GET /api/automations` payload fail-safely. */
export function normalizeAutomationsBoard(raw: unknown): AutomationsBoard {
  const obj = readObject(raw), timeline = readMapped(obj.timeline, readTimelineRun), s = readObject(obj.summary);
  return { automations: readMapped(obj.automations, readAutomation), timeline, summary: { total_runs: readNumber(s.total_runs, timeline.length), completed_runs: readNumber(s.completed_runs), blocked_runs: readNumber(s.blocked_runs), cancelled_runs: readNumber(s.cancelled_runs), total_cost_usd_micros: readNumber(s.total_cost_usd_micros), paid_cost_usd_micros: readNumber(s.paid_cost_usd_micros), deliverables: readMapped(s.deliverables, readDeliverable), decisions_needed: readMapped(s.decisions_needed, readDecision) } };
}

export const fetchAutomations = (signal: AbortSignal): Promise<AutomationsBoard> =>
  readApi("/api/automations", signal, normalizeAutomationsBoard);
export const peekAutomations = (): AutomationsBoard | null =>
  peekApi("/api/automations", normalizeAutomationsBoard);

export async function postAutomationAct(
  payload: Record<string, unknown>,
  idempotencyKey: string,
  signal?: AbortSignal,
): Promise<unknown> {
  const ep = getAuthEpoch();
  const response = await sameOriginFetch("/api/automations/act", {
    method: "POST",
    signal,
    headers: { ...apiHeaders(), "Content-Type": "application/json", "Idempotency-Key": idempotencyKey },
    body: JSON.stringify(payload),
  });
  if (!response.ok) {
    if (!signal?.aborted && getAuthEpoch() === ep) reportUnauthorizedStatus(response.status);
    throw apiError(response.status, await response.text(), "write");
  }
  return response.json();
}

export const approveAutomationPublish = (
  runId: number,
  idempotencyKey = `ui-auto-approve-publish-${runId}-${Date.now()}`,
  signal?: AbortSignal,
): Promise<unknown> => postAutomationAct(approvePublishPayload(runId), idempotencyKey, signal);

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

const MISFIRE_POLICY_ZH: Record<string, string> = {
  skip: "漏跑跳过",
  catch_up_once: "补跑一次",
  queue: "排队",
  allow: "并行允许",
};
const misfirePolicyText = (kind: string, zh: boolean): string =>
  zh ? (Object.hasOwn(MISFIRE_POLICY_ZH, kind) ? MISFIRE_POLICY_ZH[kind] : kind) : kind;

export function describeTrigger(spec: TriggerSpec, locale: "zh" | "en" = "en"): string {
  const zh = locale === "zh";
  switch (spec.kind) {
    case "schedule":
      return zh
        ? `定时 "${spec.cron}"（${spec.timezone}，${misfirePolicyText(spec.misfire.kind, true)}）`
        : `cron "${spec.cron}" (${spec.timezone}, ${spec.misfire.kind})`;
    case "interval":
      return zh
        ? `每 ${spec.every_secs}s（${misfirePolicyText(spec.misfire.kind, true)}）`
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
