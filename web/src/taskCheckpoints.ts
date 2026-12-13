// Verifiable workspace checkpoint sync status, unsynced risk, recoverable scope,
// and non-destructive fork/rollback view model (#736).
// Pure at module load (no static React/DOM imports) so `node --test` executes it directly.

import {
  isRecord,
  readBool,
  readList,
  readNumber,
  readOptionalNumber,
  readOptionalText,
  readText,
} from "./wire.ts";

export type UnsyncedRiskLevel = "none" | "low" | "elevated" | "high" | "unrecoverable";

export type RecoverableScope =
  | {
      kind: "confirmed_checkpoint";
      turn_seq: number;
      snapshot_digest: string;
      tree_digest: string;
      has_context_bundle: boolean;
      has_transcript_tail: boolean;
      unconfirmed_edits_at_risk: boolean;
    }
  | {
      kind: "base_commit_only";
      base_commit: string | null;
      unconfirmed_edits_lost: boolean;
    }
  | { kind: "none" };

export interface TaskSyncAssessment {
  last_sync_at_ms: number | null;
  checkpoint_count: number;
  unsynced_risk: UnsyncedRiskLevel;
  unsynced_reason: string;
  sync_age_ms: number | null;
  recoverable_scope: RecoverableScope;
  confirmed_only_guarantee: boolean;
}

export interface TaskActiveRemoteJob {
  job_id: string;
  state: string;
  cell_id: string;
  node_id: string | null;
  node_name: string | null;
  node_online: boolean;
  lease_epoch: number;
  engine: string | null;
  model: string | null;
  base_commit: string | null;
}

export interface TaskCheckpointEntry {
  job_id: string;
  lease_epoch: number;
  turn_seq: number;
  node_id: string;
  node_name: string | null;
  snapshot_digest: string;
  tree_digest: string;
  context_bundle_digest: string | null;
  transcript_tail_digest: string | null;
  reason: string;
  summary: string | null;
  delta_bytes: number | null;
  recorded_at_ms: number;
  engine: string | null;
  model: string | null;
  snapshot_live: boolean;
}

export interface TaskCheckpointView {
  task_id: number;
  mission_id: number;
  task_state: string;
  active_job: TaskActiveRemoteJob | null;
  sync: TaskSyncAssessment;
  checkpoints: TaskCheckpointEntry[];
}

export type CheckpointActionKind = "fork" | "rollback" | "handoff";

export interface CheckpointActionRequest {
  action: CheckpointActionKind;
  job_id: string;
  turn_seq?: number;
  lease_epoch?: number;
  branch?: string;
}

export function normalizeUnsyncedRisk(value: unknown): UnsyncedRiskLevel {
  const raw = isRecord(value) ? readText(value.level) : readText(value);
  switch (raw) {
    case "none":
    case "low":
    case "elevated":
    case "high":
    case "unrecoverable":
      return raw;
    default:
      return "none";
  }
}

export function normalizeRecoverableScope(value: unknown): RecoverableScope {
  if (!isRecord(value)) return { kind: "none" };
  const kind = readText(value.kind);
  if (kind === "confirmed_checkpoint") {
    return {
      kind: "confirmed_checkpoint",
      turn_seq: readNumber(value.turn_seq, 0),
      snapshot_digest: readText(value.snapshot_digest),
      tree_digest: readText(value.tree_digest),
      has_context_bundle: readBool(value.has_context_bundle),
      has_transcript_tail: readBool(value.has_transcript_tail),
      unconfirmed_edits_at_risk: readBool(value.unconfirmed_edits_at_risk),
    };
  }
  if (kind === "base_commit_only") {
    return {
      kind: "base_commit_only",
      base_commit: readOptionalText(value.base_commit),
      unconfirmed_edits_lost: readBool(value.unconfirmed_edits_lost),
    };
  }
  return { kind: "none" };
}

export function normalizeTaskSync(value: unknown): TaskSyncAssessment | null {
  if (!isRecord(value)) return null;
  return {
    last_sync_at_ms: readOptionalNumber(value.last_sync_at_ms),
    checkpoint_count: readNumber(value.checkpoint_count, 0),
    unsynced_risk: normalizeUnsyncedRisk(value.unsynced_risk),
    unsynced_reason: readText(value.unsynced_reason),
    sync_age_ms: readOptionalNumber(value.sync_age_ms),
    recoverable_scope: normalizeRecoverableScope(value.recoverable_scope),
    confirmed_only_guarantee: value.confirmed_only_guarantee !== false,
  };
}

function normalizeActiveJob(value: unknown): TaskActiveRemoteJob | null {
  if (!isRecord(value)) return null;
  const job_id = readOptionalText(value.job_id);
  if (!job_id) return null;
  return {
    job_id,
    state: readText(value.state, "unknown"),
    cell_id: readText(value.cell_id, "c0"),
    node_id: readOptionalText(value.node_id),
    node_name: readOptionalText(value.node_name),
    node_online: readBool(value.node_online),
    lease_epoch: readNumber(value.lease_epoch, 0),
    engine: readOptionalText(value.engine),
    model: readOptionalText(value.model),
    base_commit: readOptionalText(value.base_commit),
  };
}

function normalizeCheckpointEntry(value: unknown): TaskCheckpointEntry | null {
  if (!isRecord(value)) return null;
  const job_id = readOptionalText(value.job_id);
  const snapshot_digest = readOptionalText(value.snapshot_digest);
  const tree_digest = readOptionalText(value.tree_digest);
  if (!job_id || !snapshot_digest || !tree_digest) return null;
  return {
    job_id,
    lease_epoch: readNumber(value.lease_epoch, 1),
    turn_seq: readNumber(value.turn_seq, 1),
    node_id: readText(value.node_id),
    node_name: readOptionalText(value.node_name),
    snapshot_digest,
    tree_digest,
    context_bundle_digest: readOptionalText(value.context_bundle_digest),
    transcript_tail_digest: readOptionalText(value.transcript_tail_digest),
    reason: readText(value.reason, "turn_end"),
    summary: readOptionalText(value.summary),
    delta_bytes: readOptionalNumber(value.delta_bytes),
    recorded_at_ms: readNumber(value.recorded_at_ms, 0),
    engine: readOptionalText(value.engine),
    model: readOptionalText(value.model),
    snapshot_live: value.snapshot_live !== false,
  };
}

export function normalizeTaskCheckpointView(value: unknown): TaskCheckpointView {
  const obj = isRecord(value) ? value : {};
  const sync = normalizeTaskSync(obj.sync) ?? {
    last_sync_at_ms: null,
    checkpoint_count: 0,
    unsynced_risk: "none",
    unsynced_reason: "",
    sync_age_ms: null,
    recoverable_scope: { kind: "none" },
    confirmed_only_guarantee: true,
  };
  return {
    task_id: readNumber(obj.task_id, 0),
    mission_id: readNumber(obj.mission_id, 0),
    task_state: readText(obj.task_state, "unknown"),
    active_job: normalizeActiveJob(obj.active_job),
    sync,
    checkpoints: readList(obj.checkpoints)
      .map(normalizeCheckpointEntry)
      .filter((entry): entry is TaskCheckpointEntry => entry !== null),
  };
}

export function taskCheckpointsUrl(taskId: number | string): string {
  return `/api/tasks/${encodeURIComponent(String(taskId))}/checkpoints`;
}

export function shortDigest(digest: string): string {
  const hex = digest.startsWith("sha256:") ? digest.slice(7) : digest;
  return hex.slice(0, 10);
}

export function unsyncedRiskTone(
  risk: UnsyncedRiskLevel,
): "neutral" | "info" | "warning" | "danger" {
  switch (risk) {
    case "none":
      return "neutral";
    case "low":
      return "info";
    case "elevated":
      return "warning";
    case "high":
    case "unrecoverable":
      return "danger";
  }
}

export function unsyncedRiskLabel(risk: UnsyncedRiskLevel, locale: "zh" | "en"): string {
  switch (risk) {
    case "none":
      return locale === "zh" ? "已保护" : "Protected";
    case "low":
      return locale === "zh" ? "低未同步风险" : "Low unsynced risk";
    case "elevated":
      return locale === "zh" ? "存在未确认改动" : "Unconfirmed edits pending";
    case "high":
      return locale === "zh" ? "高未同步风险" : "High unsynced risk";
    case "unrecoverable":
      return locale === "zh" ? "仅基线提交可恢复" : "Base commit only";
  }
}
