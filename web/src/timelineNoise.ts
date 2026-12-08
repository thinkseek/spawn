/**
 * Tool-call noise filter for the session stream (#618): four modes that
 * fold or hide routine steps so a long session's turning points stand out.
 *
 * Hard invariant: a running or failed step, an error, and an approval or
 * escalation step is `visible` in every mode. A search query pierces the
 * filter (matching steps show) and clearing it restores the mode's view
 * exactly, since verdicts are a pure function of (steps, mode, query).
 *
 * Pure module (no React/DOM imports) so `node --test` tests it directly.
 */

import type { StreamStep } from "./sessionStream.ts";

/** The four noise modes: a closed sum. */
export type ToolNoiseMode =
  | { readonly kind: "show_all" }
  | { readonly kind: "hide_successful" }
  | { readonly kind: "hide_all" }
  | { readonly kind: "zen" };

export type ToolNoiseModeKind = ToolNoiseMode["kind"];
export const TOOL_NOISE_MODES: readonly ToolNoiseModeKind[] = ["show_all", "hide_successful", "hide_all", "zen"];

/** One timeline item's verdict under a mode. */
export type TimelineItemVisibility =
  | { readonly kind: "visible" }
  | { readonly kind: "collapsed_summary"; readonly hiddenCount: number }
  | { readonly kind: "hidden_by_noise_mode" };

/** What a step is, for the filter: never hidden, a tool call, the agent's
 * narration (thinking, checkpoints, status), or an anchor (the person's
 * instruction, the agent's answer). */
export type NoiseClass = "protected" | "tool" | "narrative" | "anchor";

/** The step shape the filter reads. */
export type NoiseStep = Pick<StreamStep, "id" | "kind" | "status" | "title" | "summary" | "body" | "events">;

const HUMAN_GATE = /approval|escalat/i;

export function noiseClass(step: NoiseStep): NoiseClass {
  if (step.status !== "ok" || step.kind === "error") return "protected";
  if (step.events.some((event) => HUMAN_GATE.test(event.event_name))) return "protected";
  switch (step.kind) {
    case "prompt":
    case "assistant":
      return "anchor";
    case "file_edit":
    case "file_read":
    case "shell":
    case "tool":
    case "job":
      return "tool";
    default:
      return "narrative";
  }
}

/** Whether `mode` takes a step of class `cls` out of the stream. */
function hides(mode: ToolNoiseMode, cls: NoiseClass): boolean {
  switch (mode.kind) {
    case "show_all":
      return false;
    case "hide_successful":
    case "hide_all":
      return cls === "tool";
    case "zen":
      return cls === "tool" || cls === "narrative";
  }
}

/** Whether `step`'s words hold `query` (case-insensitive; blank matches none). */
export function matchesQuery(step: NoiseStep, query: string): boolean {
  const needle = query.trim().toLowerCase();
  if (needle === "") return false;
  return [step.title, step.summary, step.body].some((text) => text?.toLowerCase().includes(needle) ?? false);
}

/** Each step's verdict, in order. `hide_successful` folds each run of
 * hidden steps into a summary on its first step; `hide_all` and `zen` hide
 * them outright. Steps matching `query`, or whose id is in `revealed`, show. */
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

/** A rendered row: a step, or a folded run of steps (their ids, to reveal). */
export type NoiseRow<S extends NoiseStep> =
  | { readonly kind: "step"; readonly step: S }
  | { readonly kind: "collapsed"; readonly id: string; readonly ids: readonly string[] };

/** The rows to render for `steps` under `mode`. */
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
      const ids = steps.slice(at, at + verdict.hiddenCount).map((s) => s.id);
      rows.push({ kind: "collapsed", id: `fold:${step.id}`, ids });
    }
  });
  return rows;
}
