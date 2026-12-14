import type { StreamStep } from "./sessionStream.ts";

export type ToolNoiseMode =
  | { readonly kind: "show_all" }
  | { readonly kind: "hide_successful" }
  | { readonly kind: "hide_all" }
  | { readonly kind: "zen" };

export type ToolNoiseModeKind = ToolNoiseMode["kind"];
export const TOOL_NOISE_MODES: readonly ToolNoiseModeKind[] = ["show_all", "hide_successful", "hide_all", "zen"];

export type TimelineItemVisibility =
  | { readonly kind: "visible" }
  | { readonly kind: "collapsed_summary"; readonly hiddenCount: number }
  | { readonly kind: "hidden_by_noise_mode" };

export type NoiseClass = "protected" | "tool" | "narrative" | "anchor";
export type NoiseStep = Pick<StreamStep, "id" | "kind" | "status" | "title" | "summary" | "body" | "events">;

const HUMAN_GATE = /approval|escalat/i;
const TOOL_KINDS = new Set(["file_edit", "file_read", "shell", "tool", "job"]);

export function noiseClass(step: NoiseStep): NoiseClass {
  if (step.status !== "ok" || step.kind === "error") return "protected";
  if (step.events.some((event) => HUMAN_GATE.test(event.event_name))) return "protected";
  if (step.kind === "prompt" || step.kind === "assistant") return "anchor";
  return TOOL_KINDS.has(step.kind) ? "tool" : "narrative";
}

function hides(mode: ToolNoiseMode, cls: NoiseClass): boolean {
  if (mode.kind === "show_all") return false;
  return cls === "tool" || (mode.kind === "zen" && cls === "narrative");
}

export function matchesQuery(step: NoiseStep, query: string): boolean {
  const needle = query.trim().toLowerCase();
  if (needle === "") return false;
  return [step.title, step.summary, step.body].some((text) => text?.toLowerCase().includes(needle) ?? false);
}

export function noiseVerdicts(
  steps: readonly NoiseStep[],
  mode: ToolNoiseMode,
  query = "",
  revealed: ReadonlySet<string> = new Set(),
): TimelineItemVisibility[] {
  const hidden = steps.map(
    (step) => hides(mode, noiseClass(step)) && !revealed.has(step.id) && !matchesQuery(step, query),
  );
  const out: TimelineItemVisibility[] = [];
  for (let at = 0; at < steps.length; at += 1) {
    if (!hidden[at]) {
      out.push({ kind: "visible" });
    } else if (mode.kind === "hide_successful" && (at === 0 || !hidden[at - 1])) {
      let end = at;
      while (end < steps.length && hidden[end]) end += 1;
      out.push({ kind: "collapsed_summary", hiddenCount: end - at });
    } else {
      out.push({ kind: "hidden_by_noise_mode" });
    }
  }
  return out;
}

export type NoiseRow<S extends NoiseStep> =
  | { readonly kind: "step"; readonly step: S }
  | { readonly kind: "collapsed"; readonly id: string; readonly ids: readonly string[] };

export function noiseRows<S extends NoiseStep>(
  steps: readonly S[],
  mode: ToolNoiseMode,
  query = "",
  revealed: ReadonlySet<string> = new Set(),
): NoiseRow<S>[] {
  const verdicts = noiseVerdicts(steps, mode, query, revealed);
  const rows: NoiseRow<S>[] = [];
  verdicts.forEach((verdict, at) => {
    const step = steps[at] as S;
    if (verdict.kind === "visible") rows.push({ kind: "step", step });
    if (verdict.kind === "collapsed_summary") {
      rows.push({ kind: "collapsed", id: `fold:${step.id}`, ids: steps.slice(at, at + verdict.hiddenCount).map((s) => s.id) });
    }
  });
  return rows;
}
