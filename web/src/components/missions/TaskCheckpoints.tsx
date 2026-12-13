/* Verifiable workspace checkpoints, confirmed sync timestamp, unsynced risk,
 * recoverable scope, and non-destructive fork/rollback controls (#736). */

import { GitBranch, RotateCcw, ShieldAlert, ShieldCheck } from "lucide-react";
import { useEffect, useState } from "react";

import { postTaskCheckpointAction } from "../../api";
import { appStore } from "../../appStore";
import { clockTime, formatDuration } from "../../format";
import { useResource } from "../../framework/react";
import { newKey } from "../../input";
import type { LiveSignal, LiveTopic } from "../../stream";
import {
  normalizeTaskCheckpointView,
  shortDigest,
  taskCheckpointsUrl,
  unsyncedRiskLabel,
  unsyncedRiskTone,
  type CheckpointActionKind,
  type TaskCheckpointEntry,
  type TaskCheckpointView,
  type TaskSyncAssessment,
} from "../../taskCheckpoints";
import { Badge, Button } from "../aui/kit";
import { tr, useLocale } from "../ui";
import { Collapsible } from "./parts";

const ACTIVE_POLL_MS = 10_000;
const SETTLED_POLL_MS = 300_000;

function useTaskCheckpoints(taskId: number, settled: boolean) {
  const url = taskCheckpointsUrl(taskId);
  appStore.register<TaskCheckpointView>({
    url,
    normalize: normalizeTaskCheckpointView,
    topics: ["missions", "nodes"],
    intervalMs: settled ? SETTLED_POLL_MS : ACTIVE_POLL_MS,
    liveIntervalMs: settled ? SETTLED_POLL_MS : ACTIVE_POLL_MS,
  });
  const snapshot = useResource<TaskCheckpointView, LiveSignal, LiveTopic>(appStore, url);
  useEffect(() => {
    appStore.configureCadence(url, {
      intervalMs: settled ? SETTLED_POLL_MS : ACTIVE_POLL_MS,
      liveIntervalMs: settled ? SETTLED_POLL_MS : ACTIVE_POLL_MS,
    });
  }, [url, settled]);
  return { data: snapshot.data };
}

type ActionFeedback =
  | { state: "idle" }
  | { state: "sending"; key: string }
  | { state: "done"; key: string; message: string }
  | { state: "error"; key: string; message: string };

export function TaskCheckpoints({
  taskId,
  settled,
  initialSync,
  readOnly = false,
}: {
  taskId: number;
  settled: boolean;
  initialSync?: TaskSyncAssessment | null;
  readOnly?: boolean;
}) {
  const { locale } = useLocale();
  const { data } = useTaskCheckpoints(taskId, settled);
  const [feedback, setFeedback] = useState<ActionFeedback>({ state: "idle" });

  const sync = data?.sync ?? initialSync ?? null;
  const checkpoints = data?.checkpoints ?? [];

  if (!sync && checkpoints.length === 0) return null;
  if (
    sync &&
    sync.recoverable_scope.kind === "none" &&
    sync.checkpoint_count === 0 &&
    checkpoints.length === 0
  ) {
    return null;
  }

  const runAction = (action: CheckpointActionKind, entry: TaskCheckpointEntry) => {
    if (readOnly) return;
    const rowKey = `${action}:${entry.job_id}:${entry.turn_seq}`;
    setFeedback({ state: "sending", key: rowKey });
    void postTaskCheckpointAction(
      taskId,
      {
        action,
        job_id: entry.job_id,
        turn_seq: entry.turn_seq,
        lease_epoch: entry.lease_epoch,
      },
      newKey(),
    ).then(
      ({ status, body }) => {
        const obj = (body && typeof body === "object" ? body : null) as Record<
          string,
          unknown
        > | null;
        if (status === 200 && obj?.ok === true) {
          const branch = typeof obj.branch === "string" ? obj.branch : null;
          const verb =
            action === "fork"
              ? tr(locale, "已创建分叉分支", "Forked branch")
              : tr(locale, "已创建回退分支（原提交已保留）", "Created rollback branch (commits preserved)");
          setFeedback({
            state: "done",
            key: rowKey,
            message: branch ? `${verb}: ${branch}` : verb,
          });
          return;
        }
        const errText =
          typeof obj?.error === "string"
            ? obj.error
            : status === null
              ? tr(locale, "无法连接服务端", "Server not reachable")
              : `HTTP ${status}`;
        setFeedback({ state: "error", key: rowKey, message: errText });
      },
      () =>
        setFeedback({
          state: "error",
          key: rowKey,
          message: tr(locale, "无法连接服务端", "Server not reachable"),
        }),
    );
  };

  return (
    <section className="space-y-2 rounded-md border border-border/70 bg-muted/25 p-2.5">
      <div className="flex flex-wrap items-center gap-2">
        <span className="inline-flex items-center gap-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
          {sync && (sync.unsynced_risk === "high" || sync.unsynced_risk === "unrecoverable") ? (
            <ShieldAlert size={12} aria-hidden="true" className="text-destructive" />
          ) : (
            <ShieldCheck size={12} aria-hidden="true" className="text-success" />
          )}
          {tr(locale, "工作区检查点与同步风险", "Workspace Checkpoints & Sync Risk")}
        </span>
        {sync && (
          <Badge tone={unsyncedRiskTone(sync.unsynced_risk)}>
            {unsyncedRiskLabel(sync.unsynced_risk, locale)}
          </Badge>
        )}
      </div>

      {sync && (
        <div className="space-y-1 text-caption">
          <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-muted-foreground">
            <span>
              {tr(locale, "最近已确认同步：", "Last confirmed sync: ")}
              <strong className="tnum font-medium text-foreground">
                {sync.last_sync_at_ms !== null
                  ? clockTime(sync.last_sync_at_ms)
                  : tr(locale, "无已确认检查点", "None confirmed")}
              </strong>
              {sync.sync_age_ms !== null && (
                <span className="ml-1 text-micro text-faint-foreground">
                  ({formatDuration(sync.sync_age_ms)})
                </span>
              )}
            </span>
            <span>
              {tr(locale, "已确认点：", "Confirmed: ")}
              <strong className="tnum font-medium text-foreground">{sync.checkpoint_count}</strong>
            </span>
          </div>

          {sync.unsynced_reason && (
            <p className="text-micro text-muted-foreground">{sync.unsynced_reason}</p>
          )}

          <div className="text-micro text-foreground/85">
            {sync.recoverable_scope.kind === "confirmed_checkpoint" ? (
              <span>
                {tr(locale, "可恢复范围：", "Recoverable scope: ")}
                <span className="font-mono">
                  turn #{sync.recoverable_scope.turn_seq} · {shortDigest(sync.recoverable_scope.snapshot_digest)}
                </span>
                {sync.recoverable_scope.has_context_bundle && (
                  <span className="ml-1.5 text-faint-foreground">
                    {tr(locale, "含任务上下文", "context included")}
                  </span>
                )}
                {sync.recoverable_scope.unconfirmed_edits_at_risk && (
                  <span className="ml-1.5 text-warning">
                    {tr(
                      locale,
                      "· 仅保证已确认点，之后未确认改动有丢失风险",
                      "· only confirmed checkpoint guaranteed; later edits at risk",
                    )}
                  </span>
                )}
              </span>
            ) : sync.recoverable_scope.kind === "base_commit_only" ? (
              <span className="text-warning">
                {tr(locale, "可恢复范围：仅基线提交", "Recoverable scope: base commit only")}
                {sync.recoverable_scope.base_commit && (
                  <span className="ml-1 font-mono">
                    ({sync.recoverable_scope.base_commit.slice(0, 10)})
                  </span>
                )}
                {sync.recoverable_scope.unconfirmed_edits_lost && (
                  <span>
                    {tr(
                      locale,
                      " · 断线前未确认修改未受保护",
                      " · unconfirmed edits before disconnect are not protected",
                    )}
                  </span>
                )}
              </span>
            ) : null}
          </div>
        </div>
      )}

      {feedback.state === "done" && (
        <div className="rounded bg-success/10 px-2 py-1 text-micro text-success">
          {feedback.message}
        </div>
      )}
      {feedback.state === "error" && (
        <div className="rounded bg-destructive/10 px-2 py-1 text-micro text-destructive">
          {feedback.message}
        </div>
      )}

      {checkpoints.length > 0 && (
        <Collapsible
          label={tr(
            locale,
            `已确认检查点 (${checkpoints.length})`,
            `Confirmed checkpoints (${checkpoints.length})`,
          )}
          defaultOpen={checkpoints.length <= 3}
        >
          <ol className="space-y-1.5">
            {checkpoints.map((entry) => {
              const forkKey = `fork:${entry.job_id}:${entry.turn_seq}`;
              const rollbackKey = `rollback:${entry.job_id}:${entry.turn_seq}`;
              const busy =
                feedback.state === "sending" &&
                (feedback.key === forkKey || feedback.key === rollbackKey);
              return (
                <li
                  key={`${entry.job_id}:${entry.lease_epoch}:${entry.turn_seq}`}
                  className="rounded border border-border/60 bg-background/70 px-2 py-1.5 text-caption"
                >
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="tnum font-mono text-micro font-medium text-foreground">
                      turn #{entry.turn_seq}
                    </span>
                    <span className="font-mono text-micro text-muted-foreground" title={entry.snapshot_digest}>
                      {shortDigest(entry.snapshot_digest)}
                    </span>
                    <span className="text-micro text-faint-foreground">{entry.reason}</span>
                    {entry.model && (
                      <span className="font-mono text-micro text-faint-foreground">
                        {entry.engine ? `${entry.engine}/` : ""}
                        {entry.model}
                      </span>
                    )}
                    <span className="tnum ml-auto text-micro text-muted-foreground">
                      {clockTime(entry.recorded_at_ms)}
                    </span>
                  </div>
                  {entry.summary && (
                    <p className="mt-0.5 truncate text-micro text-muted-foreground" title={entry.summary}>
                      {entry.summary}
                    </p>
                  )}
                  {(!readOnly || !entry.snapshot_live) && (
                    <div className="mt-1.5 flex flex-wrap items-center gap-1.5">
                      {!readOnly && (
                        <>
                          <Button
                            variant="secondary"
                            size="sm"
                            disabled={busy || !entry.snapshot_live}
                            loading={feedback.state === "sending" && feedback.key === forkKey}
                            icon={<GitBranch size={11} aria-hidden="true" />}
                            onClick={() => runAction("fork", entry)}
                          >
                            {tr(locale, "从此点分叉", "Fork")}
                          </Button>
                          <Button
                            variant="secondary"
                            size="sm"
                            disabled={busy || !entry.snapshot_live}
                            loading={feedback.state === "sending" && feedback.key === rollbackKey}
                            icon={<RotateCcw size={11} aria-hidden="true" />}
                            onClick={() => runAction("rollback", entry)}
                          >
                            {tr(locale, "安全回退", "Rollback")}
                          </Button>
                        </>
                      )}
                      {!entry.snapshot_live && (
                        <span className="text-micro text-destructive">
                          {tr(locale, "快照已不可用", "Snapshot unavailable")}
                        </span>
                      )}
                    </div>
                  )}
                </li>
              );
            })}
          </ol>
        </Collapsible>
      )}
    </section>
  );
}
