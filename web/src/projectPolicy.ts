import type { GradingCatalog } from "./grading.ts";
import { tr, type Locale } from "./i18n.ts";
import type { MasterMode } from "./master.ts";
import type { MasterContext } from "./masterContext.ts";
import type { Mission } from "./missions.ts";
import { missionName } from "./ordering.ts";
import type { SessionRole } from "./token.ts";

export type AcceptPolicy = "gate" | "review" | "default";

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

export function canDispatchNewChat(role: SessionRole): boolean {
  return role.kind === "operator";
}

export function deriveProjectPolicy(
  mission: Mission | null,
  catalog: GradingCatalog | null = null,
): InheritedProjectPolicy {
  const acceptMode: AcceptPolicy =
    mission?.accept === "gate" ? "gate" : mission?.accept === "review" ? "review" : "default";
  return {
    projectId: mission?.id ?? null,
    projectName: mission ? missionName(mission) : null,
    acceptMode,
    gate: mission?.gate ?? null,
    budgetMinutes: mission?.budget?.minutes ?? null,
    budgetToolCalls: mission?.budget?.tool_calls ?? null,
    resident: mission?.objectives?.resident ?? null,
    defaultDeliveryMode: "auto",
    routablePresets: (catalog?.presets ?? [])
      .filter((p) => p.routing_grade !== null && p.preset_id.trim() !== "")
      .map((p) => p.preset_id),
  };
}

export function acceptPolicyLabel(mode: AcceptPolicy, locale: Locale): string {
  if (mode === "gate") return tr(locale, "自动门禁验收", "Automated gate");
  if (mode === "review") return tr(locale, "评审后门禁", "Review, then gate");
  return tr(locale, "项目默认", "Project default");
}

export function composeNewChatDispatch(
  prompt: string,
  inherited: InheritedProjectPolicy,
  deliveryMode: MasterMode = inherited.defaultDeliveryMode,
): { text: string; mode: MasterMode; context?: MasterContext } {
  const context: MasterContext | undefined =
    inherited.projectId !== null
      ? { kind: "mission", id: inherited.projectId, title: inherited.projectName ?? undefined }
      : undefined;
  return { text: prompt.trim(), mode: deliveryMode, context };
}
