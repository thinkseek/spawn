import { GitBranch, RotateCcw, ShieldAlert, ShieldCheck } from "lucide-react";
import { useEffect, useRef, useState } from "react";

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
import { readObject } from "../../wire";
import { Badge, Button } from "../aui/kit";
import { CAPS_LABEL, FoldSection, NoticeBanner, useLocale } from "../ui";

const ACTIVE_POLL_MS = 10_000;
const SETTLED_POLL_MS = 300_000;

type ActionFeedback =
  | { state: "idle" }
  | { state: "sending"; key: string }
  | { state: "done" | "error"; key: string; message: string };

export function TaskCheckpoints(p: {
  taskId: number;
  settled: boolean;
  initialSync?: TaskSyncAssessment | null;
  readOnly?: boolean;
}) {
  const { taskId, settled, readOnly = false } = p;
  const { locale, t } = useLocale();
  const url = taskCheckpointsUrl(taskId);
  const pollMs = settled ? SETTLED_POLL_MS : ACTIVE_POLL_MS;
  useEffect(() => {
    appStore.register<TaskCheckpointView>({
      url,
      normalize: normalizeTaskCheckpointView,
      topics: ["missions", "nodes"],
      intervalMs: pollMs,
      liveIntervalMs: pollMs,
    });
    appStore.configureCadence(url, { intervalMs: pollMs, liveIntervalMs: pollMs });
  }, [url, pollMs]);
  const { data } = useResource<TaskCheckpointView, LiveSignal, LiveTopic>(appStore, url);

  const [feedback, setFeedback] = useState<ActionFeedback>({ state: "idle" });
  const taskIdRef = useRef(taskId);
  taskIdRef.current = taskId;
  const actionEpochRef = useRef(0);
  useEffect(() => () => { actionEpochRef.current += 1; }, []);
  const feedbackTaskRef = useRef(taskId);
  useEffect(() => {
    if (feedbackTaskRef.current === taskId) return;
    feedbackTaskRef.current = taskId;
    actionEpochRef.current += 1;
    setFeedback({ state: "idle" });
  }, [taskId]);
  const sync = data?.sync ?? p.initialSync ?? null;
  const checkpoints = data?.checkpoints ?? [];
  if (
    (!sync && checkpoints.length === 0) ||
    (sync && sync.recoverable_scope.kind === "none" && sync.checkpoint_count === 0 && checkpoints.length === 0)
  ) {
    return null;
  }

  const runAction = (action: CheckpointActionKind, entry: TaskCheckpointEntry) => {
    if (readOnly) return;
    const epoch = ++actionEpochRef.current;
    const current = () => actionEpochRef.current === epoch && taskIdRef.current === taskId;
    const rowKey = `${action}:${entry.job_id}:${entry.turn_seq}`;
    const unreachable = t("无法连接服务端", "Server not reachable");
    setFeedback({ state: "sending", key: rowKey });
    void postTaskCheckpointAction(
      taskId,
      { action, job_id: entry.job_id, turn_seq: entry.turn_seq, lease_epoch: entry.lease_epoch },
      newKey(),
    ).then(
      ({ status, body }) => {
        if (!current()) return;
        const obj = readObject(body);
        if (status === 200 && obj.ok === true) {
          const branch = typeof obj.branch === "string" ? obj.branch : null;
          const verb =
            action === "fork"
              ? t("已创建分叉分支", "Forked branch")
              : t("已创建回退分支（原提交已保留）", "Created rollback branch (commits preserved)");
          setFeedback({ state: "done", key: rowKey, message: branch ? `${verb}: ${branch}` : verb });
          return;
        }
        setFeedback({
          state: "error",
          key: rowKey,
          message:
            typeof obj.error === "string" ? obj.error : status === null ? unreachable : `HTTP ${status}`,
        });
      },
      () => { if (current()) setFeedback({ state: "error", key: rowKey, message: unreachable }); },
    );
  };

  return (
    <section className="space-y-2 rounded-md border border-surface-border bg-inset/50 p-2.5">
      <div className="flex flex-wrap items-center gap-2">
        <span className={`inline-flex items-center gap-1 ${CAPS_LABEL}`}>
          {sync && (sync.unsynced_risk === "high" || sync.unsynced_risk === "unrecoverable") ? (
            <ShieldAlert size={12} aria-hidden="true" className="text-destructive" />
          ) : (
            <ShieldCheck size={12} aria-hidden="true" className="text-success" />
          )}
          {t("工作区检查点与同步风险", "Workspace Checkpoints & Sync Risk")}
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
              {t("最近已确认同步：", "Last confirmed sync: ")}
              <strong className="tnum font-medium text-foreground">
                {sync.last_sync_at_ms !== null ? clockTime(sync.last_sync_at_ms) : t("无已确认检查点", "None confirmed")}
              </strong>
              {sync.sync_age_ms !== null && (
                <span className="ml-1 text-micro text-faint-foreground">
                  ({formatDuration(sync.sync_age_ms)})
                </span>
              )}
            </span>
            <span>
              {t("已确认点：", "Confirmed: ")}
              <strong className="tnum font-medium text-foreground">{sync.checkpoint_count}</strong>
            </span>
          </div>
          {sync.unsynced_reason && <p className="text-micro text-muted-foreground">{sync.unsynced_reason}</p>}
          <div className="text-micro text-foreground/85">
            {sync.recoverable_scope.kind === "confirmed_checkpoint" ? (
              <span>
                {t("可恢复范围：", "Recoverable scope: ")}
                <span className="font-mono">
                  {t(`第 ${sync.recoverable_scope.turn_seq} 轮`, `turn #${sync.recoverable_scope.turn_seq}`)} · {shortDigest(sync.recoverable_scope.snapshot_digest)}
                </span>
                {sync.recoverable_scope.has_context_bundle && (
                  <span className="ml-1.5 text-faint-foreground">{t("含任务上下文", "context included")}</span>
                )}
                {sync.recoverable_scope.unconfirmed_edits_at_risk && (
                  <span className="ml-1.5 text-warning">
                    {t(
                      "· 仅保证已确认点，之后未确认改动有丢失风险",
                      "· only confirmed checkpoint guaranteed; later edits at risk",
                    )}
                  </span>
                )}
              </span>
            ) : sync.recoverable_scope.kind === "base_commit_only" ? (
              <span className="text-warning">
                {t("可恢复范围：仅基线提交", "Recoverable scope: base commit only")}
                {sync.recoverable_scope.base_commit && (
                  <span className="ml-1 font-mono">({sync.recoverable_scope.base_commit.slice(0, 10)})</span>
                )}
                {sync.recoverable_scope.unconfirmed_edits_lost && (
                  <span>
                    {t(" · 断线前未确认修改未受保护", " · unconfirmed edits before disconnect are not protected")}
                  </span>
                )}
              </span>
            ) : null}
          </div>
        </div>
      )}

      {(feedback.state === "done" || feedback.state === "error") && (
        <NoticeBanner tone={feedback.state === "done" ? "ok" : "fail"} className="border-0 px-2 py-1 text-micro">
          {feedback.message}
        </NoticeBanner>
      )}

      {checkpoints.length > 0 && (
        <FoldSection
          boxed
          title={t(`已确认检查点 (${checkpoints.length})`, `Confirmed checkpoints (${checkpoints.length})`)}
          defaultOpen={checkpoints.length <= 3}
        >
          <ol className="space-y-1.5">
            {checkpoints.map((entry) => {
              const forkKey = `fork:${entry.job_id}:${entry.turn_seq}`;
              const rollbackKey = `rollback:${entry.job_id}:${entry.turn_seq}`;
              const busy =
                feedback.state === "sending" && (feedback.key === forkKey || feedback.key === rollbackKey);
              return (
                <li
                  key={`${entry.job_id}:${entry.lease_epoch}:${entry.turn_seq}`}
                  className="rounded border border-surface-border bg-surface/80 px-2 py-1.5 text-caption"
                >
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="tnum font-mono text-micro font-medium text-foreground">
                      {t(`第 ${entry.turn_seq} 轮`, `turn #${entry.turn_seq}`)}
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
                      {!readOnly &&
                        (
                          [
                            ["fork", forkKey, <GitBranch size={11} aria-hidden="true" />, t("从此点分叉", "Fork")],
                            ["rollback", rollbackKey, <RotateCcw size={11} aria-hidden="true" />, t("安全回退", "Rollback")],
                          ] as const
                        ).map(([kind, rowKey, icon, label]) => (
                          <Button
                            key={kind}
                            variant="secondary"
                            size="sm"
                            disabled={busy || !entry.snapshot_live}
                            loading={feedback.state === "sending" && feedback.key === rowKey}
                            icon={icon}
                            onClick={() => runAction(kind, entry)}
                          >
                            {label}
                          </Button>
                        ))}
                      {!entry.snapshot_live && (
                        <span className="text-micro text-destructive">
                          {t("快照已不可用", "Snapshot unavailable")}
                        </span>
                      )}
                    </div>
                  )}
                </li>
              );
            })}
          </ol>
        </FoldSection>
      )}
    </section>
  );
}
