// SSR contract for the objective-120 HomeView: pure models in, kit markup
// out, with every kept text word for word and no bad placeholder values.
import assert from "node:assert/strict";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";

import type { CoreLinesAnswer } from "../src/coreLines.ts";
import { coreLinesView } from "../src/coreLines.ts";
import type { MissionsToday, NeedItem } from "../src/home.ts";
import { needsSummary } from "../src/home.ts";
import type { InterventionsAnswer } from "../src/interventions.ts";
import { figureState, interventionsView } from "../src/interventions.ts";

const { HomeView } = await import("../src/components/home/HomeView.tsx");
type HomeData = import("../src/components/home/HomeView.tsx").HomeData;

const now = Date.UTC(2026, 10, 13, 12, 0, 0);
const H = 3_600_000;

const needs: NeedItem[] = [
  {
    key: "need-halt",
    tone: "act",
    title: "Mission #4 halted",
    detail: "made-up halt reason, gate refused",
    since_ms: now - 10 * 60_000,
    command: "spawn mission resume 4 --halt 91",
    resume: { mission: 4, halt: 91 },
    session: null,
    judge: null,
  },
  {
    key: "need-alert",
    tone: "know",
    title: "Made-up alert disk-low",
    detail: "made-up alert detail line",
    since_ms: now - H,
    command: null,
    session: "session_madeup",
    judge: "spawn alert judge disk-low false|stale|duplicate",
  },
];

const missions: MissionsToday = {
  rows: [
    {
      id: 4,
      name: "Made-up mission",
      halted: null,
      paused: false,
      inFlight: [
        {
          task_id: 301,
          title: "made-up task title",
          state: "running",
          since_ms: now - 60_000,
          conflicts: 0,
          earlierConflicts: 0,
          conflictText: null,
        },
      ],
      landedToday: 2,
      lastRejection: {
        task_id: 299,
        verdict: "rejected",
        reason: "made-up rejection reason",
        at_ms: now - 2 * H,
      },
    },
  ],
  quiet: [{ id: 6, name: "Quiet made-up mission", idle_ms: 3 * H }],
  closed: 3,
};

const item = (at: number, kind: string, line: string) => ({
  kind,
  at_ms: at,
  principal: "owner",
  agent: "worker-alpha",
  session: "s1",
  line,
  commands: [11, 12],
  attempts: 1,
  outcome: "taken",
});

const answer = (window: string, total: number, hours: number): InterventionsAnswer => ({
  window,
  since_ms: now - (window === "24h" ? 24 : 168) * H,
  until_ms: now,
  agent_hours: hours,
  total,
  by_kind: { command: total },
  retries: 1,
  per_agent_hour: total / hours,
  items: Array.from({ length: total }, (_, n) =>
    item(now - (n + 1) * H, "command", `made-up intervention ${n + 1}`),
  ),
});

const trend = Array.from({ length: 7 }, (_, n) => ({
  day: `11-${String(7 + n).padStart(2, "0")}`,
  value: 1100 + 30 * n,
}));

const core: CoreLinesAnswer = {
  lines: [
    {
      line: "performance",
      north_star: {
        key: "perf.latency",
        name: "Made-up latency",
        unit: "ms",
        value: 1234,
        range: { max: 2000 },
        state: "in",
        trend,
      },
      guardrails: [
        { key: "perf.guard", name: "Made-up guard", unit: "count", value: 3, range: { max: 5 }, state: "in", trend: [] },
      ],
    },
    {
      line: "sustainability",
      north_star: {
        key: "rec.age",
        name: "Made-up restore age",
        unit: "days",
        value: null,
        range: { max: 2 },
        state: "not_collected",
        measuring_since_ms: now - 3 * 24 * H,
      },
      guardrails: [
        {
          key: "rec.guard",
          name: "Uncollected made-up guard",
          unit: "count",
          value: null,
          range: null,
          state: "not_collected",
        },
      ],
    },
  ],
  ranges_file: null,
  ranges_error: null,
  ignored_ranges: [],
  drills: [
    { name: "made-up drill A", source: "unit drill-a", passed_at_ms: null, last: null },
    { name: "made-up drill B", source: null, passed_at_ms: null },
  ],
};

const day = figureState(answer("24h", 2, 8), null);
const week = figureState(answer("7d", 5, 40), null);

const base = {
  now,
  back: null,
  talk: createElement("span", null, "made-up talk box"),
  onOpenAgent: () => {},
  onShowMissions: () => {},
  digest: {
    since_ms: now - 24 * H,
    away: false,
    landed: 2,
    sentBack: 1,
    alerts: 1,
    entries: [],
    bands: [],
  },
};

const full: HomeData = {
  ...base,
  needs,
  missions,
  agents: {
    working: [
      {
        session_id: "s1",
        name: "worker-alpha",
        task: "T301",
        doing: "editing a made-up file",
        since_ms: now - 30_000,
      },
    ],
    idle: [{ session_id: "s2", name: "worker-beta", since_ms: now - 15 * 60_000 }],
  },
  notes: {
    shown: [{ text: "made-up supervisor note", at_ms: now - 60_000, taskStates: "T301 running" }],
    more: 0,
    earlier: 0,
    settled: 0,
  },
  allNotes: [
    {
      text: "made-up supervisor note",
      at_ms: now - 60_000,
      settled: false,
      tasks: "T301 running",
      current: true,
    },
  ],
  interventions: { day, week },
  coreLines: { answer: core, error: null },
};

const empty: HomeData = {
  ...base,
  needs: [],
  missions: { rows: [], quiet: [], closed: 0 },
  agents: { working: [], idle: [] },
  notes: { shown: [], more: 0, earlier: 0, settled: 0 },
  allNotes: [],
  interventions: {
    day: figureState(null, "made-up failure 500"),
    week: figureState(null, "made-up failure 500"),
  },
  coreLines: { answer: null, error: null },
};

const words = (st: ReturnType<typeof figureState>) => (st.kind === "view" ? [st.view.figure, st.view.count] : []);

test("needsSummary and figureState word the Home models", () => {
  assert.equal(needsSummary([]), "Nothing needs you");
  assert.equal(needsSummary(needs), "1 to act on · 1 to know");
  assert.equal(day.kind, "view");
  assert.equal(week.kind, "view");
  assert.equal(interventionsView(answer("24h", 2, 8)).count, "2 interventions");
  assert.deepEqual(figureState(null, "  made-up failure 500 "), {
    kind: "failed",
    reason: "made-up failure 500",
  });
  assert.deepEqual(figureState(null, null), { kind: "loading" });
  assert.equal(figureState(answer("24h", 2, 8), "stale").kind, "view");
});

test("HomeView renders the full model with exact texts and KPI chart labels", () => {
  const view = coreLinesView(core, now);
  const expected = [
    ...needs.flatMap((n) => [n.title, n.detail ?? "", n.command ?? "", n.judge ?? ""]),
    "Should not have been raised?",
    needsSummary(needs),
    "Made-up mission",
    "made-up task title",
    "Idle: #6 Quiet made-up mission",
    "3 closed",
    "worker-alpha",
    "worker-beta",
    "made-up supervisor note",
    ...words(day),
    ...words(week),
    ...view.rows.flatMap((r) => [
      r.north_star.name,
      r.north_star.value,
      r.north_star.range,
      ...r.guardrails.map((g) => g.value),
    ]),
    ...view.drills.map((d) => d.text),
  ].filter((text) => text !== "");

  const html = renderToStaticMarkup(createElement(HomeView, full));
  const text = html.replace(/<[^>]*>/g, " ").replace(/\s+/g, " ");
  for (const want of expected) {
    assert.ok(text.includes(want.replace(/\s+/g, " ")), `rendered text lacks [${want}]`);
  }
  for (const row of view.rows) {
    assert.ok(
      html.includes(`aria-label="${row.north_star.name} chart`),
      `missing chart label for ${row.north_star.name}`,
    );
  }
  for (const bad of ["undefined", "NaN", "[object Object]"]) {
    assert.ok(!text.includes(bad), `render says [${bad}]`);
  }
});

test("HomeView renders the empty and failed states", () => {
  const html = renderToStaticMarkup(createElement(HomeView, empty));
  const text = html.replace(/<[^>]*>/g, " ").replace(/\s+/g, " ");
  for (const want of [
    "Nothing needs you.",
    "No active missions with tasks right now.",
    "Could not read the interventions: made-up failure 500",
  ]) {
    assert.ok(text.includes(want), `rendered text lacks [${want}]`);
  }
  for (const bad of ["undefined", "NaN", "[object Object]"]) {
    assert.ok(!text.includes(bad), `render says [${bad}]`);
  }
});
