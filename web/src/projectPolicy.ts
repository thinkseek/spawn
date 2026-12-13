// Project policy inheritance and honest new-chat dispatch model (issue #738).
// Pure TypeScript (no DOM/React), tested directly under `node --test`.
//
// Invariants:
// - A new chat inherits its active project's real runtime policy (`accept`,
//   `gate`, `budget`, `resident`, routable preset catalog) read-only.
// - Read-only (`viewer`) sessions can inspect the inherited policy, never submit.
// - Outgoing `POST /api/master/message` requests carry ONLY parameters the
//   backend `MasterBody` genuinely enforces (`text`, `mode`, `key`, `context`),
//   never fake plain-text `[policy-override: ...]` prefixes.

import type { GradingCatalog } from "./grading.ts";
import { tr, type Locale } from "./i18n.ts";
import type { MasterMode } from "./master.ts";
import type { MasterContext } from "./masterContext.ts";
import type { Mission } from "./missions.ts";
import { missionName } from "./ordering.ts";
import type { SessionRole } from "./token.ts";

export type AcceptPolicy = "gate" | "review" | "default";

/** The effective read-only policy inherited from a project (mission) and fleet catalog. */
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

/** Whether `role` may dispatch a new chat through `POST /api/master/message`. */
export function canDispatchNewChat(role: SessionRole): boolean {
  return role.kind === "operator";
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

/** Compose the outgoing Master message payload backed strictly by real
 * `POST /api/master/message` fields (`text`, `mode`, `context`). */
export function composeNewChatDispatch(
  prompt: string,
  inherited: InheritedProjectPolicy,
  deliveryMode: MasterMode = inherited.defaultDeliveryMode,
): { text: string; mode: MasterMode; context?: MasterContext } {
  const text = prompt.trim();
  const context: MasterContext | undefined =
    inherited.projectId !== null
      ? {
          kind: "mission",
          id: inherited.projectId,
          title: inherited.projectName ?? undefined,
        }
      : undefined;
  return { text, mode: deliveryMode, context };
}
