// Project policy inheritance and authorized override model for new Chat
// sessions (issue #738). Pure TypeScript (no DOM/React), tested directly
// under `node --test`.
//
// Invariants:
// - A new chat inherits its active project's real runtime policy (`accept`,
//   `gate`, `budget`, `resident`, routable preset catalog) by default.
// - Read-only (`viewer`) sessions can inspect the inherited policy, never
//   override it and never submit.
// - Operator overrides intersect with project guardrails: a per-chat budget
//   override may tighten or stay within the project ceiling, never silently
//   exceed it.

import type { GradingCatalog } from "./grading.ts";
import { tr, type Locale } from "./i18n.ts";
import type { MasterMode } from "./master.ts";
import type { MasterContext } from "./masterContext.ts";
import type { Mission } from "./missions.ts";
import { missionName } from "./ordering.ts";
import type { SessionRole } from "./token.ts";

export type AcceptPolicy = "gate" | "review" | "default";

/** The effective policy inherited from a project (mission) and fleet catalog. */
export interface InheritedProjectPolicy {
  projectId: number | null;
  projectName: string | null;
  acceptMode: AcceptPolicy;
  gate: string | null;
  budgetMinutes: number | null;
  budgetToolCalls: number | null;
  resident: string | null;
  defaultDeliveryMode: MasterMode;
  routablePresets: readonly string[];
}

/** Optional per-chat overrides requested by an authorized operator. */
export interface ChatPolicyOverride {
  deliveryMode?: MasterMode;
  budgetMinutes?: number | null;
  presetId?: string | null;
}

export type OverrideValidationError =
  | { kind: "read_only" }
  | { kind: "budget_exceeds_project"; requested: number; ceiling: number }
  | { kind: "invalid_budget" }
  | { kind: "unknown_preset"; presetId: string };

export interface EffectiveChatPolicy {
  inherited: InheritedProjectPolicy;
  canOverride: boolean;
  canSubmit: boolean;
  deliveryMode: MasterMode;
  budgetMinutes: number | null;
  presetId: string | null;
  overriddenFields: readonly ("deliveryMode" | "budgetMinutes" | "presetId")[];
  error: OverrideValidationError | null;
}

/** Extract the real runtime policy of `mission` (or global default when null). */
export function deriveProjectPolicy(
  mission: Mission | null,
  catalog: GradingCatalog | null = null,
): InheritedProjectPolicy {
  const acceptMode: AcceptPolicy =
    mission?.accept === "gate"
      ? "gate"
      : mission?.accept === "review"
        ? "review"
        : "default";
  const routablePresets = (catalog?.presets ?? [])
    .filter((preset) => preset.routing_grade !== null && preset.preset_id.trim() !== "")
    .map((preset) => preset.preset_id);
  return {
    projectId: mission?.id ?? null,
    projectName: mission ? missionName(mission) : null,
    acceptMode,
    gate: mission?.gate ?? null,
    budgetMinutes: mission?.budget?.minutes ?? null,
    budgetToolCalls: mission?.budget?.tool_calls ?? null,
    resident: mission?.objectives?.resident ?? null,
    defaultDeliveryMode: "auto",
    routablePresets,
  };
}

/** Resolve the effective policy for a new chat, enforcing read-only and
 * project budget ceilings. */
export function resolveEffectiveChatPolicy(
  inherited: InheritedProjectPolicy,
  override: ChatPolicyOverride,
  role: SessionRole,
): EffectiveChatPolicy {
  const isOperator = role.kind === "operator";
  const requestedDelivery = override.deliveryMode ?? inherited.defaultDeliveryMode;
  const requestedBudget =
    override.budgetMinutes !== undefined ? override.budgetMinutes : inherited.budgetMinutes;
  const requestedPreset = override.presetId ?? null;

  const hasAnyOverride =
    requestedDelivery !== inherited.defaultDeliveryMode ||
    requestedBudget !== inherited.budgetMinutes ||
    requestedPreset !== null;

  if (!isOperator) {
    return {
      inherited,
      canOverride: false,
      canSubmit: false,
      deliveryMode: inherited.defaultDeliveryMode,
      budgetMinutes: inherited.budgetMinutes,
      presetId: null,
      overriddenFields: [],
      error: hasAnyOverride ? { kind: "read_only" } : null,
    };
  }

  let error: OverrideValidationError | null = null;
  if (requestedBudget !== null) {
    if (!Number.isInteger(requestedBudget) || requestedBudget <= 0) {
      error = { kind: "invalid_budget" };
    } else if (
      inherited.budgetMinutes !== null &&
      requestedBudget > inherited.budgetMinutes
    ) {
      error = {
        kind: "budget_exceeds_project",
        requested: requestedBudget,
        ceiling: inherited.budgetMinutes,
      };
    }
  }
  if (
    error === null &&
    requestedPreset !== null &&
    inherited.routablePresets.length > 0 &&
    !inherited.routablePresets.includes(requestedPreset)
  ) {
    error = { kind: "unknown_preset", presetId: requestedPreset };
  }

  const overriddenFields: ("deliveryMode" | "budgetMinutes" | "presetId")[] = [];
  if (requestedDelivery !== inherited.defaultDeliveryMode) overriddenFields.push("deliveryMode");
  if (requestedBudget !== inherited.budgetMinutes) overriddenFields.push("budgetMinutes");
  if (requestedPreset !== null) overriddenFields.push("presetId");

  return {
    inherited,
    canOverride: true,
    canSubmit: error === null,
    deliveryMode: requestedDelivery,
    budgetMinutes: requestedBudget,
    presetId: requestedPreset,
    overriddenFields,
    error,
  };
}

/** Localized explanation for an override validation failure. */
export function policyErrorText(error: OverrideValidationError, locale: Locale): string {
  switch (error.kind) {
    case "read_only":
      return tr(locale, "当前为只读权限，无法修改策略或发起对话。", "Read-only access: cannot override policy or start a chat.");
    case "invalid_budget":
      return tr(locale, "时长上限必须为正整数（分钟）。", "Budget limit must be a positive whole number of minutes.");
    case "budget_exceeds_project":
      return tr(
        locale,
        `单次上限（${error.requested} 分钟）不能超过项目上限（${error.ceiling} 分钟）。`,
        `Per-chat limit (${error.requested} min) cannot exceed the project ceiling (${error.ceiling} min).`,
      );
    case "unknown_preset":
      return tr(
        locale,
        `预设 ${error.presetId} 不在当前可路由目录中。`,
        `Preset ${error.presetId} is not in the routable catalog.`,
      );
  }
}

/** Localized summary label for a project's acceptance mode. */
export function acceptPolicyLabel(mode: AcceptPolicy, locale: Locale): string {
  switch (mode) {
    case "gate":
      return tr(locale, "自动门禁验收", "Automated gate");
    case "review":
      return tr(locale, "评审后门禁", "Review, then gate");
    case "default":
      return tr(locale, "项目默认", "Project default");
  }
}

/** Compose the outgoing Master message text and context anchor for a new chat
 * with its effective (inherited + authorized override) policy. */
export function composeNewChatDispatch(
  prompt: string,
  effective: EffectiveChatPolicy,
): { text: string; mode: MasterMode; context?: MasterContext } {
  const trimmed = prompt.trim();
  const overrides: string[] = [];
  if (effective.overriddenFields.includes("presetId") && effective.presetId) {
    overrides.push(`preset=${effective.presetId}`);
  }
  if (effective.overriddenFields.includes("budgetMinutes") && effective.budgetMinutes !== null) {
    overrides.push(`budget_min=${effective.budgetMinutes}`);
  }
  const text =
    overrides.length > 0 ? `[policy-override: ${overrides.join(", ")}]\n${trimmed}` : trimmed;
  const context: MasterContext | undefined =
    effective.inherited.projectId !== null
      ? {
          kind: "mission",
          id: effective.inherited.projectId,
          title: effective.inherited.projectName ?? undefined,
        }
      : undefined;
  return { text, mode: effective.deliveryMode, context };
}
