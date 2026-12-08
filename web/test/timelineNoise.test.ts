import assert from "node:assert/strict";
import { test } from "node:test";

import type { StreamStep } from "../src/sessionStream.ts";
import {
  TOOL_NOISE_MODES,
  matchesQuery,
  noiseClass,
  noiseRows,
  noiseVerdicts,
  type NoiseClass,
  type ToolNoiseMode,
  type ToolNoiseModeKind,
} from "../src/timelineNoise.ts";

let next = 0;
function step(partial: Partial<StreamStep> & Pick<StreamStep, "kind">, eventName = "tool.used"): StreamStep {
  next += 1;
  return {
    id: `s${next}`,
    index: next,
    title: partial.kind,
    summary: null,
    body: null,
    startMs: next,
    endMs: next,
    durationMs: null,
    status: "ok",
    outcome: null,
    slow: false,
    repeatedCount: 1,
    repeatPattern: null,
    events: [
      { event_id: next, session_seq: next, recorded_at_ms: next, source: "claude", execution_id: "e", event_name: eventName, detail: {} },
    ],
    ...partial,
  };
}

const mode = (kind: ToolNoiseModeKind): ToolNoiseMode => ({ kind });

/** One representative of each class, plus every protected shape. */
const BY_CLASS: Record<NoiseClass, StreamStep[]> = {
  protected: [
    step({ kind: "shell", status: "failed" }),
    step({ kind: "tool", status: "running" }),
    step({ kind: "error", status: "failed" }),
    step({ kind: "system" }, "approval.requested"),
    step({ kind: "system" }, "human.escalated"),
    step({ kind: "thinking", status: "running" }),
  ],
  tool: [step({ kind: "shell" }), step({ kind: "file_edit" }), step({ kind: "file_read" }), step({ kind: "tool" }), step({ kind: "job" })],
  narrative: [step({ kind: "thinking" }), step({ kind: "checkpoint" }), step({ kind: "system" }, "execution.started")],
  anchor: [step({ kind: "prompt" }), step({ kind: "assistant" })],
};

/** Expected: is the class shown (true) under each mode? */
const MATRIX: Record<ToolNoiseModeKind, Record<NoiseClass, boolean>> = {
  show_all: { protected: true, tool: true, narrative: true, anchor: true },
  hide_successful: { protected: true, tool: false, narrative: true, anchor: true },
  hide_all: { protected: true, tool: false, narrative: true, anchor: true },
  zen: { protected: true, tool: false, narrative: false, anchor: true },
};

test("noiseClass classifies every representative", () => {
  for (const [cls, steps] of Object.entries(BY_CLASS)) {
    for (const s of steps) assert.equal(noiseClass(s), cls, `${s.kind}/${s.status}/${s.events[0]?.event_name}`);
  }
});

test("4 × 4 mode × class matrix", () => {
  assert.deepEqual([...TOOL_NOISE_MODES], ["show_all", "hide_successful", "hide_all", "zen"]);
  for (const kind of TOOL_NOISE_MODES) {
    for (const [cls, steps] of Object.entries(BY_CLASS) as [NoiseClass, StreamStep[]][]) {
      for (const s of steps) {
        const [verdict] = noiseVerdicts([s], mode(kind));
        const shown = verdict?.kind === "visible";
        assert.equal(shown, MATRIX[kind][cls], `${kind} × ${cls} (${s.kind}/${s.status})`);
      }
    }
  }
});

test("failed, running, approval and escalation steps are visible in every mode, Zen included", () => {
  const all = Object.values(BY_CLASS).flat();
  for (const kind of TOOL_NOISE_MODES) {
    const verdicts = noiseVerdicts(all, mode(kind));
    all.forEach((s, at) => {
      if (noiseClass(s) === "protected") assert.deepEqual(verdicts[at], { kind: "visible" }, `${kind} ${s.id}`);
    });
  }
});

test("hide_successful folds each run of successful tool steps into one summary", () => {
  const steps = [
    step({ kind: "prompt" }),
    step({ kind: "file_read" }),
    step({ kind: "shell" }),
    step({ kind: "file_edit" }),
    step({ kind: "shell", status: "failed" }),
    step({ kind: "tool" }),
    step({ kind: "assistant" }),
  ];
  assert.deepEqual(
    noiseVerdicts(steps, mode("hide_successful")).map((v) => (v.kind === "collapsed_summary" ? `c${v.hiddenCount}` : v.kind)),
    ["visible", "c3", "hidden_by_noise_mode", "hidden_by_noise_mode", "visible", "c1", "visible"],
  );
  // hide_all and zen hide the same runs without a summary row.
  for (const kind of ["hide_all", "zen"] as const) {
    assert.ok(noiseVerdicts(steps, mode(kind)).every((v) => v.kind !== "collapsed_summary"));
  }
  const rows = noiseRows(steps, mode("hide_successful"));
  assert.deepEqual(
    rows.map((row) => (row.kind === "step" ? row.step.id : row.ids.join("+"))),
    [steps[0]!.id, `${steps[1]!.id}+${steps[2]!.id}+${steps[3]!.id}`, steps[4]!.id, steps[5]!.id, steps[6]!.id],
  );
  // Revealing a fold's ids shows its steps again.
  const revealed = new Set((rows[1] as { ids: string[] }).ids);
  assert.equal(noiseRows(steps, mode("hide_successful"), "", revealed).filter((r) => r.kind === "step").length, 6);
});

test("a running tool step shows, then folds once it succeeds", () => {
  const running = step({ kind: "shell", status: "running" });
  assert.deepEqual(noiseVerdicts([running], mode("hide_successful")), [{ kind: "visible" }]);
  const done = { ...running, status: "ok" as const };
  assert.deepEqual(noiseVerdicts([done], mode("hide_successful")), [{ kind: "collapsed_summary", hiddenCount: 1 }]);
  const failed = { ...running, status: "failed" as const };
  assert.deepEqual(noiseVerdicts([failed], mode("hide_successful")), [{ kind: "visible" }]);
});

test("a search query pierces every mode and clearing it restores the exact view", () => {
  const steps = [
    step({ kind: "shell", summary: "cargo test -p spawn-cli" }),
    step({ kind: "thinking", body: "Consider the NEEDLE here" }),
    step({ kind: "file_read", title: "Read" }),
    step({ kind: "prompt" }),
  ];
  for (const kind of TOOL_NOISE_MODES) {
    const before = noiseVerdicts(steps, mode(kind));
    const searched = noiseVerdicts(steps, mode(kind), "needle");
    assert.deepEqual(searched[1], { kind: "visible" }, kind);
    const searched2 = noiseVerdicts(steps, mode(kind), "CARGO TEST");
    assert.deepEqual(searched2[0], { kind: "visible" }, kind);
    assert.deepEqual(noiseVerdicts(steps, mode(kind), ""), before, `${kind} restored`);
    assert.deepEqual(noiseVerdicts(steps, mode(kind), "   "), before, `${kind} blank query`);
  }
  assert.equal(matchesQuery(steps[2]!, ""), false);
  assert.equal(matchesQuery(steps[2]!, "rea"), true);
});

test("empty input yields no rows", () => {
  for (const kind of TOOL_NOISE_MODES) {
    assert.deepEqual(noiseVerdicts([], mode(kind)), []);
    assert.deepEqual(noiseRows([], mode(kind)), []);
  }
});
