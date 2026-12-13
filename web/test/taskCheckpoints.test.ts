import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

import { normalizeMissions } from "../src/missions.ts";
import {
  normalizeTaskCheckpointView,
  normalizeTaskSync,
  shortDigest,
  unsyncedRiskLabel,
  unsyncedRiskTone,
} from "../src/taskCheckpoints.ts";

test("normalizeTaskSync handles confirmed checkpoints and pre-confirm disconnect honestly", () => {
  const preConfirm = normalizeTaskSync({
    last_sync_at_ms: null,
    checkpoint_count: 0,
    unsynced_risk: { level: "unrecoverable" },
    unsynced_reason: "Node disconnected before any checkpoint was confirmed.",
    sync_age_ms: null,
    recoverable_scope: {
      kind: "base_commit_only",
      base_commit: "abcdef1234567890abcdef1234567890abcdef12",
      unconfirmed_edits_lost: true,
    },
    confirmed_only_guarantee: true,
  });
  assert.ok(preConfirm);
  assert.equal(preConfirm.last_sync_at_ms, null);
  assert.equal(preConfirm.unsynced_risk, "unrecoverable");
  assert.equal(unsyncedRiskTone(preConfirm.unsynced_risk), "danger");
  assert.equal(preConfirm.recoverable_scope.kind, "base_commit_only");
  assert.equal(preConfirm.recoverable_scope.unconfirmed_edits_lost, true);

  const postConfirm = normalizeTaskSync({
    last_sync_at_ms: 1_700_000_060_000,
    checkpoint_count: 2,
    unsynced_risk: { level: "high" },
    unsynced_reason: "Edits after turn 2 are unconfirmed.",
    sync_age_ms: 600_000,
    recoverable_scope: {
      kind: "confirmed_checkpoint",
      turn_seq: 2,
      snapshot_digest: "sha256:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      tree_digest: "sha256:abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890",
      has_context_bundle: true,
      has_transcript_tail: false,
      unconfirmed_edits_at_risk: true,
    },
    confirmed_only_guarantee: true,
  });
  assert.ok(postConfirm);
  assert.equal(postConfirm.last_sync_at_ms, 1_700_000_060_000);
  assert.equal(postConfirm.checkpoint_count, 2);
  assert.equal(postConfirm.unsynced_risk, "high");
  assert.equal(unsyncedRiskLabel("high", "en"), "High unsynced risk");
  assert.equal(unsyncedRiskLabel("high", "zh"), "高未同步风险");
  assert.equal(shortDigest("sha256:1234567890abcdef"), "1234567890");
});

test("normalizeTaskCheckpointView and normalizeMissionBoard preserve sync and checkpoints", () => {
  const view = normalizeTaskCheckpointView({
    task_id: 736,
    mission_id: 42,
    task_state: "delivered",
    active_job: {
      job_id: "agent-conf-001",
      state: "leased",
      cell_id: "c0",
      node_id: "node-a",
      node_name: "n252",
      node_online: true,
      lease_epoch: 2,
      engine: "codex",
      model: "gpt-5.4",
      base_commit: "a".repeat(40),
    },
    sync: {
      last_sync_at_ms: 1_700_000_060_000,
      checkpoint_count: 1,
      unsynced_risk: { level: "low" },
      unsynced_reason: "Confirmed turn 1 protected.",
      sync_age_ms: 15_000,
      recoverable_scope: {
        kind: "confirmed_checkpoint",
        turn_seq: 1,
        snapshot_digest: `sha256:${"1".repeat(64)}`,
        tree_digest: `sha256:${"2".repeat(64)}`,
        has_context_bundle: true,
        has_transcript_tail: false,
        unconfirmed_edits_at_risk: true,
      },
      confirmed_only_guarantee: true,
    },
    checkpoints: [
      {
        job_id: "agent-conf-001",
        lease_epoch: 2,
        turn_seq: 1,
        node_id: "node-a",
        node_name: "n252",
        snapshot_digest: `sha256:${"1".repeat(64)}`,
        tree_digest: `sha256:${"2".repeat(64)}`,
        reason: "turn_end",
        summary: "Saved tracked diffs",
        recorded_at_ms: 1_700_000_060_000,
        engine: "codex",
        model: "gpt-5.4",
        snapshot_live: true,
      },
    ],
  });

  assert.equal(view.task_id, 736);
  assert.equal(view.checkpoints.length, 1);
  assert.equal(view.checkpoints[0].turn_seq, 1);
  assert.equal(view.active_job?.model, "gpt-5.4");

  const board = normalizeMissions({
    missions: [
      {
        id: 42,
        name: "m-736",
        goal: "checkpoints",
        state: "open",
        tasks: [
          {
            id: 736,
            state: "delivered",
            sync: {
              last_sync_at_ms: 1_700_000_060_000,
              checkpoint_count: 1,
              unsynced_risk: { level: "elevated" },
              unsynced_reason: "Unconfirmed edits pending",
              recoverable_scope: {
                kind: "confirmed_checkpoint",
                turn_seq: 1,
                snapshot_digest: `sha256:${"1".repeat(64)}`,
                tree_digest: `sha256:${"2".repeat(64)}`,
                has_context_bundle: false,
                has_transcript_tail: false,
                unconfirmed_edits_at_risk: true,
              },
              confirmed_only_guarantee: true,
            },
          },
        ],
      },
    ],
  });
  assert.equal(board.missions[0].tasks[0].sync?.unsynced_risk, "elevated");
  assert.equal(board.missions[0].tasks[0].sync?.checkpoint_count, 1);
});

test("TaskPanel passes readOnly down to TaskCheckpoints and hides fork/rollback controls for viewers", () => {
  const panelSrc = readFileSync(new URL("../src/components/missions/TaskPanel.tsx", import.meta.url), "utf8");
  const checkpointsSrc = readFileSync(new URL("../src/components/missions/TaskCheckpoints.tsx", import.meta.url), "utf8");
  assert.match(panelSrc, /<TaskCheckpoints\b[^>]*readOnly=\{readOnly\}/);
  assert.ok(checkpointsSrc.includes("if (readOnly) return;"), "TaskCheckpoints blocks runAction when readOnly");
  assert.ok(checkpointsSrc.includes("{!readOnly && ("), "TaskCheckpoints hides Fork/Rollback buttons when readOnly");
});
