// Verifiable workspace checkpoint sync status, unsynced risk, recoverable scope (#736).
import {
  isRecord,
  readBool,
  readEnum,
  readOptionalText,
  readText,
  wBool,
  wMapList,
  wNum,
  wObj,
  wOptObj,
  wStr,
} from "./wire.ts";

const RISK_LEVELS = ["none", "low", "elevated", "high", "unrecoverable"] as const;
export type UnsyncedRiskLevel = (typeof RISK_LEVELS)[number];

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
  | { kind: "base_commit_only"; base_commit: string | null; unconfirmed_edits_lost: boolean }
  | { kind: "none" };

export type CheckpointActionKind = "fork" | "rollback" | "handoff";
export interface CheckpointActionRequest {
  action: CheckpointActionKind;
  job_id: string;
  turn_seq?: number;
  lease_epoch?: number;
  branch?: string;
}

export const normalizeUnsyncedRisk = (value: unknown): UnsyncedRiskLevel =>
  readEnum(isRecord(value) ? value.level : value, RISK_LEVELS, "none");

const readConfirmedScope = wObj({
  turn_seq: "n",
  snapshot_digest: "s",
  tree_digest: "s",
  has_context_bundle: "b",
  has_transcript_tail: "b",
  unconfirmed_edits_at_risk: "b",
});

export function normalizeRecoverableScope(value: unknown): RecoverableScope {
  if (!isRecord(value)) return { kind: "none" };
  const kind = readText(value.kind);
  if (kind === "confirmed_checkpoint") {
    return { kind: "confirmed_checkpoint", ...readConfirmedScope(value) };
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

export const normalizeTaskSync = wOptObj({
  last_sync_at_ms: "n?",
  checkpoint_count: "n",
  unsynced_risk: normalizeUnsyncedRisk,
  unsynced_reason: "s",
  sync_age_ms: "n?",
  recoverable_scope: normalizeRecoverableScope,
  confirmed_only_guarantee: wBool(true),
});
export type TaskSyncAssessment = NonNullable<ReturnType<typeof normalizeTaskSync>>;

const readActiveJob = wObj({
  job_id: "s",
  state: wStr("unknown"),
  cell_id: wStr("c0"),
  node_id: "s?",
  node_name: "s?",
  node_online: "b",
  lease_epoch: "n",
  engine: "s?",
  model: "s?",
  base_commit: "s?",
});
const normalizeActiveJob = (v: unknown) =>
  isRecord(v) && readOptionalText(v.job_id) ? readActiveJob(v) : null;

const readCheckpointEntry = wObj({
  job_id: "s",
  lease_epoch: wNum(1),
  turn_seq: wNum(1),
  node_id: "s",
  node_name: "s?",
  snapshot_digest: "s",
  tree_digest: "s",
  context_bundle_digest: "s?",
  transcript_tail_digest: "s?",
  reason: wStr("turn_end"),
  summary: "s?",
  delta_bytes: "n?",
  recorded_at_ms: "n",
  engine: "s?",
  model: "s?",
  snapshot_live: wBool(true),
});
const normalizeCheckpointEntry = (v: unknown) =>
  isRecord(v) &&
  readOptionalText(v.job_id) &&
  readOptionalText(v.snapshot_digest) &&
  readOptionalText(v.tree_digest)
    ? readCheckpointEntry(v)
    : null;
export type TaskCheckpointEntry = NonNullable<ReturnType<typeof normalizeCheckpointEntry>>;

const DEFAULT_SYNC: TaskSyncAssessment = {
  last_sync_at_ms: null,
  checkpoint_count: 0,
  unsynced_risk: "none",
  unsynced_reason: "",
  sync_age_ms: null,
  recoverable_scope: { kind: "none" },
  confirmed_only_guarantee: true,
};

export const normalizeTaskCheckpointView = wObj({
  task_id: "n",
  mission_id: "n",
  task_state: wStr("unknown"),
  active_job: normalizeActiveJob,
  sync: (v) => normalizeTaskSync(v) ?? DEFAULT_SYNC,
  checkpoints: wMapList(normalizeCheckpointEntry),
});
export type TaskCheckpointView = ReturnType<typeof normalizeTaskCheckpointView>;

export const taskCheckpointsUrl = (taskId: number | string): string =>
  `/api/tasks/${encodeURIComponent(String(taskId))}/checkpoints`;

export const shortDigest = (digest: string): string =>
  (digest.startsWith("sha256:") ? digest.slice(7) : digest).slice(0, 10);

const RISK_META: Record<UnsyncedRiskLevel, ["neutral" | "info" | "warning" | "danger", string, string]> = {
  none: ["neutral", "已保护", "Protected"],
  low: ["info", "低未同步风险", "Low unsynced risk"],
  elevated: ["warning", "存在未确认改动", "Unconfirmed edits pending"],
  high: ["danger", "高未同步风险", "High unsynced risk"],
  unrecoverable: ["danger", "仅基线提交可恢复", "Base commit only"],
};

export const unsyncedRiskTone = (risk: UnsyncedRiskLevel) => RISK_META[risk][0];
export const unsyncedRiskLabel = (risk: UnsyncedRiskLevel, locale: "zh" | "en"): string =>
  RISK_META[risk][locale === "zh" ? 1 : 2];
