import assert from "node:assert/strict";
import { test } from "node:test";

import {
  applySessionLifecycleEvent,
  defaultSessionView,
  isSessionLifecycleEvent,
} from "../src/generated/folds/session_lifecycle.ts";
import {
  applyTaskLandingEvent,
  defaultLandingView,
  isTaskLandingEvent,
} from "../src/generated/folds/task_landing.ts";

const sessionFixtures = {
  turnStarted: {
    kind: "turn_started",
    session_id: "s1",
    turn: 1,
    at_ms: 100,
  },
  turnCompleted: {
    kind: "turn_completed",
    session_id: "s1",
    turn: 1,
    at_ms: 200,
  },
  stopRequested: {
    kind: "stop_requested",
    session_id: "s1",
    command_id: "cmd-1",
    at_ms: 300,
  },
  stopConfirmedFailed: {
    kind: "stop_confirmed",
    session_id: "s1",
    command_id: "cmd-1",
    outcome: "failed",
    at_ms: 400,
  },
  stopConfirmedSucceeded: {
    kind: "stop_confirmed",
    session_id: "s1",
    command_id: "cmd-1",
    outcome: "succeeded",
    at_ms: 500,
  },
} as const;

const landingFixtures = {
  checkpoint: {
    kind: "checkpoint_recorded",
    task_id: 7,
    checkpoint_seq: 3,
    at_ms: 100,
  },
  gatedRejected: {
    kind: "task_gated",
    task_id: 7,
    revision: 1,
    checkpoint_seq: 3,
    verdict: "rejected",
    at_ms: 200,
  },
  gatedAccepted: {
    kind: "task_gated",
    task_id: 7,
    revision: 2,
    checkpoint_seq: 3,
    verdict: "accepted",
    at_ms: 300,
  },
  landed: {
    kind: "task_landed",
    task_id: 7,
    revision: 2,
    main_commit: "def456",
    at_ms: 400,
  },
  landedAgain: {
    kind: "task_landed",
    task_id: 7,
    revision: 3,
    main_commit: "hij789",
    at_ms: 500,
  },
} as const;

test("session_lifecycle validator accepts every well-formed variant", () => {
  for (const event of Object.values(sessionFixtures)) {
    assert.equal(isSessionLifecycleEvent(event), true, `accepted ${event.kind}`);
  }
});

test("session_lifecycle validator rejects non-objects and unknown kinds", () => {
  assert.equal(isSessionLifecycleEvent(null), false);
  assert.equal(isSessionLifecycleEvent(undefined), false);
  assert.equal(isSessionLifecycleEvent("turn_started"), false);
  assert.equal(isSessionLifecycleEvent(42), false);
  assert.equal(isSessionLifecycleEvent({}), false);
  assert.equal(isSessionLifecycleEvent({ kind: "bogus" }), false);
  assert.equal(isSessionLifecycleEvent({ kind: null }), false);
});

test("session_lifecycle validator enforces field types and enum sets", () => {
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, turn: "1" }),
    false,
    "turn must be a number",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, turn: 1.5 }),
    false,
    "turn must be an integer",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, at_ms: Number.NaN }),
    false,
    "NaN is not an integer",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, session_id: 7 }),
    false,
    "session_id must be a string",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, session_id: undefined }),
    false,
    "required field cannot be undefined",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.stopConfirmedSucceeded, outcome: "ok" }),
    false,
    "outcome must be a declared variant",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.stopRequested, command_id: 9 }),
    false,
    "command_id must be a string",
  );
});

test("session_lifecycle reducer mirrors the Rust/SQL fold sequence", () => {
  let view = defaultSessionView();
  assert.deepEqual(view, {
    phase: "idle",
    active_turn: 0,
    last_stop_command_id: null,
    last_stop_outcome: null,
    updated_at_ms: 0,
  });

  // TurnCompleted while Idle is ignored (same-state guard).
  const before = view;
  view = applySessionLifecycleEvent(view, sessionFixtures.turnCompleted);
  assert.equal(view, before, "guarded event returns the same state reference");
  assert.equal(view.phase, "idle");
  assert.equal(view.updated_at_ms, 0);

  view = applySessionLifecycleEvent(view, sessionFixtures.turnStarted);
  assert.equal(view.phase, "working");
  assert.equal(view.active_turn, 1);
  assert.equal(view.updated_at_ms, 100);

  view = applySessionLifecycleEvent(view, sessionFixtures.turnCompleted);
  assert.equal(view.phase, "idle");
  assert.equal(view.active_turn, 1, "active_turn is not reset by completion");
  assert.equal(view.updated_at_ms, 200);

  view = applySessionLifecycleEvent(view, sessionFixtures.stopRequested);
  assert.equal(view.phase, "stopping");
  assert.equal(view.last_stop_command_id, "cmd-1");
  assert.equal(view.last_stop_outcome, null);
  assert.equal(view.updated_at_ms, 300);

  // A failed confirmation stays in Stopping.
  view = applySessionLifecycleEvent(view, sessionFixtures.stopConfirmedFailed);
  assert.equal(view.phase, "stopping");
  assert.equal(view.last_stop_outcome, null);
  assert.equal(view.updated_at_ms, 300, "guarded assignment must not advance timestamp");

  // A succeeded confirmation enters Stopped and records the outcome.
  view = applySessionLifecycleEvent(view, sessionFixtures.stopConfirmedSucceeded);
  assert.equal(view.phase, "stopped");
  assert.equal(view.last_stop_command_id, "cmd-1");
  assert.equal(view.last_stop_outcome, "succeeded");
  assert.equal(view.updated_at_ms, 500);
});

test("session_lifecycle stop_confirmed success does not require a prior request", () => {
  // The fold guard is event-only (`outcome == Succeeded`), matching the spec.
  const view = applySessionLifecycleEvent(
    defaultSessionView(),
    sessionFixtures.stopConfirmedSucceeded,
  );
  assert.equal(view.phase, "stopped");
  assert.equal(view.last_stop_outcome, "succeeded");
});

test("task_landing validator accepts every well-formed variant", () => {
  for (const event of Object.values(landingFixtures)) {
    assert.equal(isTaskLandingEvent(event), true, `accepted ${event.kind}`);
  }
});

test("task_landing validator rejects malformed payloads", () => {
  assert.equal(isTaskLandingEvent(null), false);
  assert.equal(isTaskLandingEvent({ kind: "task_landed" }), false);
  assert.equal(
    isTaskLandingEvent({ ...landingFixtures.gatedAccepted, verdict: "maybe" }),
    false,
    "verdict must be pending/accepted/rejected",
  );
  assert.equal(
    isTaskLandingEvent({ ...landingFixtures.checkpoint, checkpoint_seq: "3" }),
    false,
    "checkpoint_seq must be an integer",
  );
  assert.equal(
    isTaskLandingEvent({ ...landingFixtures.landed, main_commit: null }),
    false,
    "main_commit must be a string",
  );
  assert.equal(
    isTaskLandingEvent({ ...landingFixtures.landed, task_id: 1.2 }),
    false,
    "task_id must be an integer",
  );
  assert.equal(isTaskLandingEvent({ kind: "task_gated", ...landingFixtures.gatedAccepted, verdict: 1 }), false);
});

test("task_landing reducer requires accepted verdict and lands exactly once", () => {
  let view = defaultLandingView();
  assert.deepEqual(view, {
    landed: false,
    latest_checkpoint_seq: 0,
    gated_revision: 0,
    main_commit: null,
    last_verdict: "pending",
    updated_at_ms: 0,
  });

  view = applyTaskLandingEvent(view, landingFixtures.checkpoint);
  assert.equal(view.latest_checkpoint_seq, 3);
  assert.equal(view.updated_at_ms, 100);

  // Rejected gating blocks the landing even when TaskLanded arrives.
  view = applyTaskLandingEvent(view, landingFixtures.gatedRejected);
  assert.equal(view.gated_revision, 1);
  assert.equal(view.last_verdict, "rejected");
  view = applyTaskLandingEvent(view, landingFixtures.landed);
  assert.equal(view.landed, false);
  assert.equal(view.main_commit, null);
  assert.equal(view.updated_at_ms, 200, "blocked landing must not update timestamp");

  // Accepted gating enables the guarded landing.
  view = applyTaskLandingEvent(view, landingFixtures.gatedAccepted);
  assert.equal(view.gated_revision, 2);
  assert.equal(view.last_verdict, "accepted");
  view = applyTaskLandingEvent(view, landingFixtures.landed);
  assert.equal(view.landed, true);
  assert.equal(view.main_commit, "def456");
  assert.equal(view.updated_at_ms, 400);

  // A second TaskLanded cannot overwrite the commit or timestamp: the
  // `landed === false` guard fails and the state is returned unchanged.
  const landedOnce = view;
  view = applyTaskLandingEvent(view, landingFixtures.landedAgain);
  assert.deepEqual(view, landedOnce);
  assert.equal(view.main_commit, "def456");
  assert.equal(view.updated_at_ms, 400);
});

test("task_landing checkpoint and gating updates are independent", () => {
  let view = defaultLandingView();
  view = applyTaskLandingEvent(view, landingFixtures.gatedAccepted);
  assert.equal(view.last_verdict, "accepted");
  assert.equal(view.latest_checkpoint_seq, 0, "gating does not touch checkpoint seq");
  view = applyTaskLandingEvent(view, landingFixtures.checkpoint);
  assert.equal(view.latest_checkpoint_seq, 3);
  assert.equal(view.last_verdict, "accepted", "checkpoint does not touch verdict");
});

test("all generated fold validators enforce the shared safe-integer domain", () => {
  // The DSL parser/checker and the Rust safe_int module share the same
  // [-2^53+1, 2^53-1] domain; every generated TS validator mirrors it with
  // Number.isSafeInteger so wire payloads cannot smuggle i64-wide values.
  const tooLarge = Number.MAX_SAFE_INTEGER + 1; // 2^53
  const tooSmall = Number.MIN_SAFE_INTEGER - 1; // -2^53

  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, turn: Number.MAX_SAFE_INTEGER }),
    true,
    "session turn upper boundary accepted",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, turn: tooLarge }),
    false,
    "session turn 2^53 rejected",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, turn: tooSmall }),
    false,
    "session turn -2^53 rejected",
  );
  assert.equal(
    isSessionLifecycleEvent({ ...sessionFixtures.turnStarted, at_ms: 9223372036854775808 }),
    false,
    "session at_ms i64::MAX+1 rejected",
  );

  assert.equal(
    isTaskLandingEvent({ ...landingFixtures.landed, task_id: Number.MAX_SAFE_INTEGER }),
    true,
    "landing task_id upper boundary accepted",
  );
  assert.equal(
    isTaskLandingEvent({ ...landingFixtures.landed, task_id: tooLarge }),
    false,
    "landing task_id 2^53 rejected",
  );
  assert.equal(
    isTaskLandingEvent({ ...landingFixtures.checkpoint, checkpoint_seq: tooSmall }),
    false,
    "landing checkpoint_seq -2^53 rejected",
  );
  assert.equal(
    isTaskLandingEvent({ ...landingFixtures.gatedAccepted, at_ms: 9223372036854775808 }),
    false,
    "landing at_ms i64::MAX+1 rejected",
  );
});
