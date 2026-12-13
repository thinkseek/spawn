import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import type { Mission, MissionTask, TaskStage } from "../src/missions.ts";
import {
  deriveMissionTimeline,
  earlierLabel,
  groupEnd,
  headerLane,
  holdText,
  holdTitle,
  laneLifetimeText,
  laneToday,
  laneTodayText,
  titleReason,
  splitEarlier,
  filterLanes,
  hasBars,
  isLive,
  laneState,
  missionName,
  phaseAt,
  taskBar,
  taskAgent,
} from "../src/missionTimeline.ts";

const T0 = 1_780_000_000_000;
const MIN = 60_000;

/** Stages from [stage, minutes after T0, verdict?]. */
function stages(rows: Array<[string, number, string?]>): TaskStage[] {
  return rows.map(([stage, at, verdict], index) => ({
    stage,
    verdict: verdict ?? null,
    at_ms: T0 + at * MIN,
    took_ms: index === 0 ? null : (at - rows[index - 1][1]) * MIN,
  }));
}

function task(id: number, state: string, rows: Array<[string, number, string?]>, extra: Partial<MissionTask> = {}): MissionTask {
  const list = stages(rows);
  return {
    id,
    kind: "resident",
    agent_id: "agent_resident_supply",
    session_id: "session_resident_supply",
    brief: "Do the thing",
    state: state as MissionTask["state"],
    raw_state: state,
    revisions: 0,
    review_note: null,
    report: null,
    candidate: null,
    objective: null,
    metric: null,
    last_gate: null,
    activity: null,
    stages: list,
    model: "default",
    created_by: "spawn-integrate",
    created_at_ms: list[0]?.at_ms ?? T0,
    updated_at_ms: list.at(-1)?.at_ms ?? T0,
    ...extra,
  };
}

function mission(id: number, tasks: MissionTask[], extra: Partial<Mission> = {}): Mission {
  return {
    id,
    text: "Supply PA: give every provider an AI business agent",
    origin: "human",
    sources: [],
    state: "active",
    summary: null,
    gate: "/gate/scenarios",
    accept: "gate",
    budget: null,
    baseline: null,
    halted: null,
    objectives: null,
    created_at_ms: T0,
    updated_at_ms: T0,
    tasks,
    ...extra,
  };
}

const phases = (bar: ReturnType<typeof taskBar>) =>
  bar!.segments.map((s) => [s.phase, (s.start - T0) / MIN, s.end === null ? null : (s.end - T0) / MIN, s.attempt]);

test("a landed task's records become one segment per phase", () => {
  const m = mission(6, []);
  const bar = taskBar(
    task(16, "landed", [
      ["assigned", 0],
      ["delivered", 1],
      ["reported", 7],
      ["gated", 9, "accepted"],
      ["landed", 9.5],
    ]),
    m,
  );
  assert.deepEqual(phases(bar), [
    ["queued", 0, 1, 1],
    ["working", 1, 7, 1],
    ["gate", 7, 9, 1],
    ["landing", 9, 9.5, 1],
  ]);
  assert.equal(bar!.outcome, "landed");
  assert.equal(bar!.end, T0 + 9.5 * MIN);
  assert.equal(bar!.label, "T16");
  assert.deepEqual(bar!.verdicts.map((v) => [v.verdict, v.sentBack]), [["accepted", false]]);
  assert.equal(bar!.stalled, false);
});

test("with accept = review, the supervisor reviews before the gate", () => {
  const bar = taskBar(
    task(3, "landed", [
      ["assigned", 0],
      ["delivered", 1],
      ["reported", 5],
      ["reviewed", 6, "accepted"],
      ["gated", 8, "accepted"],
      ["landed", 9],
    ]),
    mission(1, [], { accept: "review" }),
  );
  assert.deepEqual(
    bar!.segments.map((s) => s.phase),
    ["queued", "working", "review", "gate", "landing"],
  );
  assert.deepEqual(bar!.verdicts.map((v) => [v.by, v.verdict]), [
    ["reviewed", "accepted"],
    ["gated", "accepted"],
  ]);
});

test("a task without a gate ends when the supervisor accepts it", () => {
  const bar = taskBar(
    task(2, "accepted", [
      ["assigned", 0],
      ["delivered", 1],
      ["reported", 4],
      ["reviewed", 5, "accepted"],
    ]),
    mission(1, [], { gate: null, accept: null }),
  );
  assert.equal(bar!.outcome, "accepted");
  assert.equal(bar!.end, T0 + 5 * MIN);
  assert.deepEqual(bar!.segments.map((s) => s.phase), ["queued", "working", "review"]);
});

test("rejected, then conflict, then accepted: three attempts with two returns", () => {
  const reasons = ["regression: check-e2e.sh fails", "conflicts with main", "landing e8dabad"];
  const bar = taskBar(
    task(13, "landed", [
      ["assigned", 0],
      ["delivered", 1],
      ["reported", 20],
      ["gated", 25, "conflict"],
      ["delivered", 30],
      ["reported", 50],
      ["gated", 55, "rejected"],
      ["delivered", 60],
      ["reported", 80],
      ["gated", 84, "accepted"],
      ["landed", 85],
    ]),
    mission(4, []),
    reasons,
  );
  assert.equal(bar!.attempts, 3);
  assert.deepEqual(phases(bar), [
    ["queued", 0, 1, 1],
    ["working", 1, 20, 1],
    ["gate", 20, 25, 1],
    ["revise", 25, 30, 1],
    ["working", 30, 50, 2],
    ["gate", 50, 55, 2],
    ["revise", 55, 60, 2],
    ["working", 60, 80, 3],
    ["gate", 80, 84, 3],
    ["landing", 84, 85, 3],
  ]);
  assert.deepEqual(
    bar!.verdicts.map((v) => [v.verdict, v.attempt, v.sentBack, v.reason]),
    [
      ["conflict", 1, true, reasons[0]],
      ["rejected", 2, true, reasons[1]],
      ["accepted", 3, false, reasons[2]],
    ],
  );
  // Each return goes from the verdict back to the start of its attempt.
  assert.deepEqual(
    bar!.returns.map((r) => [(r.from - T0) / MIN, (r.to - T0) / MIN, r.attempt]),
    [
      [25, 1, 1],
      [55, 30, 2],
    ],
  );
});

test("sent back by the supervisor's review", () => {
  const bar = taskBar(
    task(5, "reported", [
      ["assigned", 0],
      ["delivered", 1],
      ["reported", 3],
      ["reviewed", 4, "rejected"],
      ["delivered", 6],
      ["reported", 9],
    ]),
    mission(2, [], { gate: null, accept: null }),
  );
  assert.equal(bar!.attempts, 2);
  assert.deepEqual(bar!.verdicts.map((v) => [v.by, v.verdict, v.sentBack]), [["reviewed", "rejected", true]]);
  assert.equal(bar!.returns.length, 1);
  assert.equal(bar!.outcome, "open");
  assert.deepEqual(bar!.segments.at(-1), { phase: "review", start: T0 + 9 * MIN, end: null, attempt: 2 });
});

test("stale and aborted verdicts keep the task at the gate", () => {
  const bar = taskBar(
    task(7, "landing", [
      ["assigned", 0],
      ["delivered", 1],
      ["reported", 2],
      ["gated", 3, "stale"],
      ["gated", 4, "aborted"],
      ["gated", 5, "accepted"],
    ]),
    mission(1, []),
  );
  assert.deepEqual(bar!.segments.map((s) => s.phase), ["queued", "working", "gate", "gate", "gate", "landing"]);
  assert.equal(bar!.returns.length, 0);
  assert.equal(bar!.attempts, 1);
  assert.equal(bar!.outcome, "open");
  assert.equal(bar!.end, null);
});

test("the clock and the now line run only while a task is live", () => {
  const working = task(20, "delivered", [
    ["assigned", 0],
    ["delivered", 2],
  ]);
  const now = T0 + 30 * MIN;
  const running = deriveMissionTimeline([mission(1, [working])], now);
  assert.equal(running.openCount, 1);
  assert.equal(isLive(running), true);

  // A halted mission counts its open task for the axis, but nothing moves:
  // the marker would otherwise stay where the page loaded.
  const halted = deriveMissionTimeline(
    [mission(1, [working], { halted: "3 gate rejections in a row" })],
    now,
  );
  assert.equal(halted.openCount, 1);
  assert.equal(halted.lanes[0].bars[0].stalled, true);
  assert.equal(isLive(halted), false);
});

test("a mission without tasks has no bar to draw", () => {
  const taskless = deriveMissionTimeline([mission(1, [])], T0);
  assert.equal(hasBars(taskless), false);
  assert.equal(taskless.openCount, 0);

  const working = deriveMissionTimeline(
    [mission(1, [task(20, "delivered", [["assigned", 0], ["delivered", 2]])])],
    T0 + 10 * MIN,
  );
  assert.equal(hasBars(working), true);
});

test("an open task runs to now; a halted mission's open task is stalled", () => {
  const working = task(20, "delivered", [
    ["assigned", 0],
    ["delivered", 2],
  ]);
  const live = taskBar(working, mission(1, []));
  assert.equal(live!.end, null);
  assert.equal(live!.stalled, false);
  assert.deepEqual(live!.segments.at(-1), { phase: "working", start: T0 + 2 * MIN, end: null, attempt: 1 });
  const halted = taskBar(working, mission(1, [], { halted: "3 gate rejections in a row" }));
  assert.equal(halted!.stalled, true);
  assert.equal(halted!.end, null);

  const now = T0 + 30 * MIN;
  assert.equal(phaseAt(live!, T0 + 10 * MIN, now)?.phase, "working");
  assert.equal(phaseAt(live!, T0 + 40 * MIN, now), null);
});

test("cancelled tasks: by a record and by over-budget abort", () => {
  const byRecord = taskBar(
    task(8, "cancelled", [
      ["assigned", 0],
      ["delivered", 1],
      ["cancelled", 3],
    ]),
    mission(1, []),
  );
  assert.equal(byRecord!.outcome, "cancelled");
  assert.equal(byRecord!.end, T0 + 3 * MIN);
  assert.deepEqual(byRecord!.segments.map((s) => s.phase), ["queued", "working"]);

  const aborted = taskBar(
    task(9, "cancelled", [
      ["assigned", 0],
      ["delivered", 1],
      ["aborted", 46],
    ]),
    mission(1, []),
  );
  assert.equal(aborted!.outcome, "aborted");
});

test("records after the end are ignored, and clocks never run backwards", () => {
  const bar = taskBar(
    task(11, "landed", [
      ["assigned", 5],
      ["delivered", 4],
      ["landed", 6],
      ["gated", 7, "accepted"],
    ]),
    mission(1, []),
  );
  assert.deepEqual(phases(bar), [
    ["queued", 5, 5, 1],
    ["working", 5, 6, 1],
  ]);
  assert.equal(bar!.verdicts.length, 0);
});

test("a task from before the control stream is one segment by its state", () => {
  const legacy = taskBar(
    task(12, "landed", [], { created_at_ms: T0, updated_at_ms: T0 + 9 * MIN, revisions: 1 }),
    mission(1, []),
  );
  assert.equal(legacy!.outcome, "landed");
  assert.equal(legacy!.attempts, 2);
  assert.deepEqual(phases(legacy), [["working", 0, 9, 1]]);
  assert.equal(taskBar(task(13, "assigned", [], { created_at_ms: null }), mission(1, [])), null);
});

test("a legacy reported task is gated only when the gate judges it", () => {
  const reported = task(19, "reported", [], { created_at_ms: T0, updated_at_ms: T0 + MIN });
  const phaseOf = (extra: Partial<Mission>) =>
    taskBar(reported, mission(1, [], extra))!.segments.map((segment) => segment.phase);
  assert.deepEqual(phaseOf({ gate: null, accept: null }), ["review"]);
  assert.deepEqual(phaseOf({ accept: "review" }), ["review"]);
  assert.deepEqual(phaseOf({ accept: "gate" }), ["gate"]);
});

test("a conflict verdict's review note shows as its reason", () => {
  const bar = taskBar(
    task(
      21,
      "revise",
      [["assigned", 0], ["delivered", 1], ["reported", 10], ["gated", 12, "conflict"]],
      { review_note: "carries conflict markers in fenced.txt" },
    ),
    mission(4, []),
  );
  const mark = bar!.verdicts.at(-1)!;
  assert.equal(mark.verdict, "conflict");
  assert.equal(mark.sentBack, true);
  assert.equal(mark.reason, "carries conflict markers in fenced.txt");
});

test("the review note belongs to the latest send-back only", () => {
  const bar = taskBar(
    task(
      22,
      "landed",
      [
        ["assigned", 0],
        ["delivered", 1],
        ["reported", 5],
        ["gated", 6, "conflict"],
        ["delivered", 7],
        ["reported", 12],
        ["gated", 13, "rejected"],
        ["delivered", 14],
        ["reported", 20],
        ["gated", 21, "accepted"],
        ["landed", 22],
      ],
      { review_note: "the gate rejected this work: check-e2e fails" },
    ),
    mission(4, []),
  );
  // The earlier conflict and the acceptance do not take the latest note.
  assert.deepEqual(
    bar!.verdicts.map((verdict) => verdict.reason),
    [null, "the gate rejected this work: check-e2e fails", null],
  );
});

test("a cancellation's note is not a send-back's reason", () => {
  const bar = taskBar(
    task(
      23,
      "cancelled",
      [
        ["assigned", 0],
        ["delivered", 1],
        ["reported", 5],
        ["gated", 6, "rejected"],
        ["cancelled", 9],
      ],
      { review_note: "the worker exceeded its budget" },
    ),
    mission(4, []),
  );
  assert.equal(bar!.verdicts.at(-1)!.reason, null);
});

test("lanes: in the missions' order (open, idle, closed), counts, state, and the halted mission", () => {
  const supply = mission(6, [
    task(16, "landed", [["assigned", 0], ["delivered", 1], ["reported", 5], ["gated", 6, "accepted"], ["landed", 7]]),
    task(17, "landed", [["assigned", 10], ["delivered", 11], ["reported", 15], ["gated", 16, "rejected"], ["delivered", 17], ["reported", 19], ["gated", 20, "accepted"], ["landed", 21]]),
  ]);
  const rsi = mission(4, [
    task(13, "revise", [["assigned", 30], ["delivered", 31], ["reported", 40], ["gated", 41, "rejected"]]),
  ], { text: "RSI", halted: "3 gate rejections in a row" });
  const old = mission(1, [
    task(2, "cancelled", [["assigned", -100], ["cancelled", -90]]),
  ], { state: "done", text: "An older mission that ran long ago and has a much longer description than fits" });
  const now = T0 + 50 * MIN;
  const timeline = deriveMissionTimeline([old, supply, rsi], now);
  assert.deepEqual(timeline.lanes.map((l) => [l.name, l.state]), [
    ["RSI", "halted"],
    ["Supply PA", "active"],
    ["An older mission that ran long ago and has a…", "done"],
  ]);
  assert.deepEqual(timeline.lanes[1].counts, { total: 2, landed: 2, open: 0, sentBack: 1, cancelled: 0 });
  assert.deepEqual(timeline.lanes[0].counts, { total: 1, landed: 0, open: 1, sentBack: 1, cancelled: 0 });
  assert.equal(timeline.lanes[0].halted, "3 gate rejections in a row");
  assert.equal(timeline.lanes[0].bars[0].stalled, true);
  assert.equal(timeline.openCount, 1);
  assert.equal(timeline.start, T0 - 100 * MIN);
  assert.equal(timeline.end, now);
});

test("filters: by mission keeps the lane; by state drops lanes left empty", () => {
  const a = mission(6, [
    task(16, "landed", [["assigned", 0], ["landed", 7]]),
    task(17, "delivered", [["assigned", 8], ["delivered", 9]]),
  ]);
  const b = mission(4, [], { text: "Empty" });
  const { lanes } = deriveMissionTimeline([a, b], T0 + 20 * MIN);
  assert.deepEqual(filterLanes(lanes, null, "all").map((l) => l.bars.length), [2, 0]);
  assert.deepEqual(filterLanes(lanes, 4, "all").map((l) => l.name), ["Empty"]);
  const open = filterLanes(lanes, null, "open");
  assert.deepEqual(open.map((l) => l.bars.map((bar) => bar.label)), [["T17"]]);
  assert.deepEqual(filterLanes(lanes, null, "cancelled"), []);
});

test("a filtered row's header still tells the mission's whole day (rev-f F1)", () => {
  const a = mission(6, [
    task(16, "landed", [["assigned", 0], ["landed", 7]]),
    task(17, "delivered", [["assigned", 8], ["delivered", 9]]),
  ]);
  const now = T0 + 20 * MIN;
  const { lanes } = deriveMissionTimeline([a], now);
  for (const state of ["open", "landed"] as const) {
    const [shown] = filterLanes(lanes, null, state);
    assert.equal(shown.bars.length, 1, `the ${state} filter leaves one bar on the row`);
    const day = laneToday(headerLane(lanes, shown), now);
    assert.deepEqual([day.inFlight, day.landed], [1, 1], `under the ${state} filter`);
  }
});

test("a title clips a reason only past 2,000 characters", () => {
  assert.equal(titleReason("short"), "short");
  assert.equal(titleReason("x".repeat(2000)), "x".repeat(2000));
  assert.equal(titleReason("x".repeat(5000)), `${"x".repeat(1999)}…`);
});

test("names and states", () => {
  assert.equal(missionName({ id: 6, text: "Supply PA: give every provider…" }), "Supply PA");
  assert.equal(missionName({ id: 4, text: "Make the gate faster. Then more." }), "Make the gate faster");
  assert.equal(missionName({ id: 9, text: null }), "Mission 9");
  assert.equal(laneState({ state: "dropped", halted: null }), "closed");
  assert.equal(laneState({ state: "done", halted: "x" }), "halted");
});

test("a paused mission's lane is paused, halted or not; a closed one is not (objective 099)", () => {
  const paused = { at_ms: T0, event_id: 41, reason: "owner hold" };
  assert.equal(laneState({ state: "active", halted: null, paused }), "paused");
  assert.equal(laneState({ state: "open", halted: null, paused }), "paused");
  assert.equal(laneState({ state: "active", halted: "three rejections", paused }), "paused");
  assert.equal(laneState({ state: "active", halted: null, paused: null }), "active");
  assert.equal(laneState({ state: "active", halted: null }), "active", "an older server's mission");
  assert.equal(laneState({ state: "done", halted: null, paused }), "done");
  const timeline = deriveMissionTimeline([mission(6, [], { paused }), mission(4, [])], T0);
  assert.deepEqual(
    timeline.lanes.map((lane) => [lane.mission.id, lane.state]).sort(),
    [
      [4, "active"],
      [6, "paused"],
    ],
  );
});

/** A bar for the split: only its key and end matter. */
const ended = (key: string, end: number | null) => ({ key, end }) as unknown as import("../src/missionTimeline.ts").TaskBar;
const group = (key: string, end: number | null, attempts: Array<number | null> = []) => ({
  key,
  item: ended(key, end),
  earlier: attempts.map((at, index) => ({ item: ended(`${key}-${index}`, at) })),
});

test("a group ends with its last bar, and is open while any bar is", () => {
  assert.equal(groupEnd(group("a", T0 + 5 * MIN)), T0 + 5 * MIN);
  assert.equal(groupEnd(group("a", T0 + 5 * MIN, [T0 + 9 * MIN])), T0 + 9 * MIN, "an attempt that ended later");
  assert.equal(groupEnd(group("a", null, [T0])), null);
  assert.equal(groupEnd(group("a", T0, [null])), null);
});

test("groups that ended before the window's edge fold away; open, late and kept ones stay", () => {
  const cut = T0 + 60 * MIN;
  const groups = [
    group("old", T0 + 10 * MIN),
    group("open", null),
    group("late", T0 + 90 * MIN),
    group("edge", cut, []),
    group("retried", T0 + 20 * MIN, [T0 + 70 * MIN]),
    group("older", T0 + 30 * MIN),
    group("selected", T0 + 5 * MIN),
  ];
  const split = splitEarlier(groups, cut, (entry) => entry.key === "selected");
  assert.deepEqual(split.current.map((entry) => entry.key), ["open", "late", "edge", "retried", "selected"]);
  assert.deepEqual(split.earlier.map((entry) => entry.key), ["old", "older"], "in their order");
  assert.equal(split.last, T0 + 30 * MIN);
  const none = splitEarlier(groups, null, () => false);
  assert.equal(none.earlier.length, 0, "a window that reaches back to the first task folds nothing");
  assert.equal(none.last, null);
});

test("the folded row names the count and the window's edge, with the weekday on another day", () => {
  const now = new Date(2026, 10, 10, 15, 30).getTime();
  assert.equal(earlierLabel(1, new Date(2026, 10, 10, 9, 5).getTime(), now), "1 task ended before 09:05");
  assert.equal(earlierLabel(25, new Date(2026, 10, 9, 18, 0).getTime(), now), "25 tasks ended before Mon 18:00");
});

/** A bar for the header: its label, outcome, end and verdicts. */
const dayBar = (label: string, outcome: string, end: number | null, verdicts: Array<{ at: number; verdict: string; sentBack: boolean; reason?: string }> = []) =>
  ({
    label,
    outcome,
    end,
    verdicts: verdicts.map((verdict) => ({ by: "gated", attempt: 1, reason: null, ...verdict })),
  }) as unknown as import("../src/missionTimeline.ts").TaskBar;

test("a mission's header says its day: in flight, landed today, the last send-back of the day with its reason", () => {
  const now = T0 + 48 * 60 * MIN;
  const lane = {
    bars: [
      dayBar("T1", "open", null),
      dayBar("T2", "open", null, [{ at: now - 120 * MIN, verdict: "rejected", sentBack: true, reason: "051.sh fails on the candidate" }]),
      dayBar("T3", "landed", now - 60 * MIN, [{ at: now - 90 * MIN, verdict: "accepted", sentBack: false }]),
      dayBar("T4", "accepted", now - 23 * 60 * MIN),
      dayBar("T5", "landed", now - 25 * 60 * MIN, [{ at: now - 26 * 60 * MIN, verdict: "conflict", sentBack: true }]),
      dayBar("T6", "cancelled", now - 10 * MIN),
    ],
  };
  const today = laneToday(lane, now);
  assert.deepEqual([today.inFlight, today.landed], [2, 2], "T5 landed yesterday");
  assert.equal(today.lastBack?.task, "T2", "T5's conflict is yesterday's");
  assert.equal(laneTodayText(today, now), "2 in flight · 2 landed in 24 h · last rejected 2 h ago (T2): 051.sh fails on the candidate");
  assert.equal(laneTodayText(laneToday({ bars: [dayBar("T5", "landed", now - 25 * 60 * MIN)] }, now), now), "", "a quiet day says nothing (no \"nothing landed\" filler)");
  const long = laneToday({ bars: [dayBar("T7", "open", null, [{ at: now - 5 * MIN, verdict: "incompatible", sentBack: true, reason: `${"x".repeat(150)}\nthe log` }])] }, now);
  assert.equal(laneTodayText(long, now), `1 in flight · last incompatible 5 min ago (T7): ${"x".repeat(99)}…`, "a long reason: its first line, clipped");
  const old = laneToday({ bars: [dayBar("T5", "landed", now - 25 * 60 * MIN, [{ at: now - 26 * 60 * MIN, verdict: "conflict", sentBack: true }])] }, now);
  assert.equal(old.lastBack, null, "a send-back from yesterday is not today's");
  const two = laneToday({ bars: [
    dayBar("T8", "open", null, [{ at: now - 3 * 60 * MIN, verdict: "rejected", sentBack: true, reason: "older" }]),
    dayBar("T9", "open", null, [{ at: now - 30 * MIN, verdict: "conflict", sentBack: true, reason: "newer" }]),
  ] }, now);
  assert.equal(two.lastBack?.task, "T9", "the latest send-back, wherever its bar sits");
  const lines = laneToday({ bars: [dayBar("T10", "open", null, [{ at: now - MIN, verdict: "rejected", sentBack: true, reason: "  short line \nsecond line" }])] }, now);
  assert.equal(laneTodayText(lines, now), "1 in flight · last rejected 1 min ago (T10): short line", "only the reason's first line");
});

test("the lifetime totals and a held source read as words", () => {
  assert.equal(laneLifetimeText({ total: 97, landed: 85, open: 3, sentBack: 14, cancelled: 9 }), "97 tasks in all · 85 landed · 3 open · 14 sent back · 9 cancelled");
  assert.equal(laneLifetimeText({ total: 1, landed: 0, open: 1, sentBack: 0, cancelled: 0 }), "1 task in all · 1 open");
  const now = T0;
  assert.equal(holdText({ expires_ms: now + 145 * MIN, waiting: [221] }, now), "source held · expires in 2 h · 1 task waiting");
  assert.equal(holdText({ expires_ms: now - MIN, waiting: [] }, now), "source held · expired");
  assert.equal(holdText({ expires_ms: null, waiting: [1, 2] }, now), "source held · 2 tasks waiting");
});

test("a held source's title keeps what the card showed: reason, who took it and when, its main", () => {
  const now = T0;
  const hold = { expires_ms: now + 145 * MIN, waiting: [221, 222], reason: "release freeze", by: "human", held_at_ms: now - 60 * MIN, main: "0123456789abcdef0123" };
  assert.equal(holdTitle(hold, now), "source held · expires in 2 h · 2 tasks waiting\nrelease freeze\ntaken by human 1 h ago at main 0123456789ab\nwaiting: T221, T222");
  assert.equal(holdTitle({ ...hold, reason: null, by: null, held_at_ms: null, main: null, waiting: [] }, now), "source held · expires in 2 h");
  assert.equal(holdTitle({ ...hold, reason: null, held_at_ms: null, main: null, waiting: [] }, now), "source held · expires in 2 h\ntaken by human", "who took it, when that is all it knows");
});

test("LaneLabel: its header truncates instead of colliding, and a running lane is a dot, not a third 进行中", () => {
  const src = readFileSync(new URL("../src/components/missions/MissionTimeline.tsx", import.meta.url), "utf8");
  const label = src.slice(src.indexOf("function LaneLabel("), src.indexOf("\nfunction ", src.indexOf("function LaneLabel(") + 1));
  assert.match(label, /"pointer-events-auto flex min-w-0 max-w-full items-center gap-2 overflow-hidden /);
  assert.match(label, /"min-w-\[4rem\] max-w-\[24rem\] truncate [^"]*">\s*\{lane\.name\}/);
  assert.match(label, /"flex shrink-0 items-center gap-1\.5 whitespace-nowrap /, "the state word never shrinks under its neighbours");
  assert.match(label, /"tnum hidden min-w-0 flex-1 truncate /, "the day line takes the rest and truncates");
  assert.doesNotMatch(label, /min-w-0 shrink items-center/, "no shrinking box around shrink-0 text");
  assert.match(
    label,
    /lane\.state === "active" && !lane\.halted \? \(\s*<span\s+role="img"\s+aria-label=\{stateWord\}\s+title=\{stateWord\}\s+className=\{cx\("size-1\.5 shrink-0 rounded-full", state\.dot\)\}/,
    "active: the dot alone, named for screen readers",
  );
  assert.match(src, /` · \$\{timeline\.openCount\} 在途`/, "the summary counts in-flight tasks as 在途");
  assert.doesNotMatch(src, /openCount\} 进行中/);

  const bar = readFileSync(new URL("../src/components/missions/MissionsView.tsx", import.meta.url), "utf8");
  assert.match(bar, /active: \{ dot: "bg-success", zh: "运行中", en: "running" \}/);
  assert.match(bar, /\{tone \? tr\(locale, tone\.zh, tone\.en\) : state\}/, "no raw English state word in Chinese");
});

test("task ownership comes from the assignment, never the mission default", () => {
  assert.equal(taskAgent({ kind: "resident", agent_id: "agent_resident_math" }, "zh"), "常驻 math");
  assert.equal(taskAgent({ kind: "ephemeral", agent_id: "agent_worker_12" }, "en"), "Temporary 12");
  assert.equal(taskAgent({ kind: "resident", agent_id: null }, "zh"), "执行者未知");
  assert.equal(taskAgent({ kind: null, agent_id: "agent_worker_12" }, "en"), "agent_worker_12");
});
