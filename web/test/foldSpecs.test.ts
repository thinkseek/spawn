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

test("generated SessionLifecycle reducer enforces guards and type checks", () => {
  assert.equal(isSessionLifecycleEvent(null), false);
  assert.equal(isSessionLifecycleEvent({ kind: "unknown_kind" }), false);
  assert.equal(
    isSessionLifecycleEvent({ kind: "turn_started", session_id: "s1", turn: 1, at_ms: 10 }),
    true,
  );

  let view = defaultSessionView();
  assert.equal(view.phase, "idle");

  // turn_completed while idle is ignored.
  view = applySessionLifecycleEvent(view, {
    kind: "turn_completed",
    session_id: "s1",
    turn: 1,
    at_ms: 50,
  });
  assert.equal(view.phase, "idle");
  assert.equal(view.updated_at_ms, 0);

  view = applySessionLifecycleEvent(view, {
    kind: "turn_started",
    session_id: "s1",
    turn: 2,
    at_ms: 100,
  });
  assert.equal(view.phase, "working");
  assert.equal(view.active_turn, 2);

  view = applySessionLifecycleEvent(view, {
    kind: "stop_requested",
    session_id: "s1",
    command_id: "cmd-1",
    at_ms: 200,
  });
  assert.equal(view.phase, "stopping");
  assert.equal(view.last_stop_command_id, "cmd-1");

  view = applySessionLifecycleEvent(view, {
    kind: "stop_confirmed",
    session_id: "s1",
    command_id: "cmd-1",
    outcome: "failed",
    at_ms: 250,
  });
  assert.equal(view.phase, "stopping");

  view = applySessionLifecycleEvent(view, {
    kind: "stop_confirmed",
    session_id: "s1",
    command_id: "cmd-1",
    outcome: "succeeded",
    at_ms: 300,
  });
  assert.equal(view.phase, "stopped");
  assert.equal(view.last_stop_outcome, "succeeded");
  assert.equal(view.updated_at_ms, 300);
});

test("generated TaskLanding reducer enforces accepted verdict before landing", () => {
  assert.equal(
    isTaskLandingEvent({ kind: "task_landed", task_id: 1, revision: 1, main_commit: "abc", at_ms: 1 }),
    true,
  );

  let view = defaultLandingView();
  assert.equal(view.landed, false);
  assert.equal(view.last_verdict, "pending");

  view = applyTaskLandingEvent(view, {
    kind: "checkpoint_recorded",
    task_id: 9,
    checkpoint_seq: 4,
    at_ms: 100,
  });
  assert.equal(view.latest_checkpoint_seq, 4);

  view = applyTaskLandingEvent(view, {
    kind: "task_gated",
    task_id: 9,
    revision: 1,
    checkpoint_seq: 4,
    verdict: "rejected",
    at_ms: 150,
  });
  view = applyTaskLandingEvent(view, {
    kind: "task_landed",
    task_id: 9,
    revision: 1,
    main_commit: "bad000",
    at_ms: 160,
  });
  assert.equal(view.landed, false);

  view = applyTaskLandingEvent(view, {
    kind: "task_gated",
    task_id: 9,
    revision: 2,
    checkpoint_seq: 4,
    verdict: "accepted",
    at_ms: 200,
  });
  view = applyTaskLandingEvent(view, {
    kind: "task_landed",
    task_id: 9,
    revision: 2,
    main_commit: "abc999",
    at_ms: 250,
  });
  assert.equal(view.landed, true);
  assert.equal(view.main_commit, "abc999");

  // Once landed, second task_landed cannot overwrite main_commit.
  view = applyTaskLandingEvent(view, {
    kind: "task_landed",
    task_id: 9,
    revision: 3,
    main_commit: "zzz000",
    at_ms: 300,
  });
  assert.equal(view.main_commit, "abc999");
});
