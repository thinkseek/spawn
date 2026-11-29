import {
  ArrowDown,
  ArrowUp,
  ChevronsUp,
  Eye,
  ListOrdered,
  Pencil,
  Play,
  RotateCcw,
  Trash2,
  X,
} from "lucide-react";

import {
  computeReorderTargetBeforeId,
  describeQueueLease,
  describeQueueMode,
  describeQueueStatus,
  MAX_QUEUE_TEXT_BYTES,
  type ActionCapabilities,
  type AgentQueueItem,
  type AgentQueueList,
  type AgentQueueLoadState,
  type QueueGuardOption,
  type ReorderDirection,
} from "../../agentRuntime.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, chip, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import { utf8ByteLength } from "./agentConsoleHelpers";

export interface InspectedQueueItemState {
  address: string;
  loading: boolean;
  item: AgentQueueItem | null;
  error: string | null;
}

export interface AgentQueueInspectorCardProps {
  locale: Locale;
  selectedAddress: string;
  isReadOnly: boolean;
  capabilities: ActionCapabilities;
  queueGuardOption: QueueGuardOption;
  queueIncludeClosed: boolean;
  onQueueIncludeClosedChange: (includeClosed: boolean) => void;
  drainConfirmForce: boolean;
  onDrainConfirmForceChange: (force: boolean) => void;
  queueSubmitting: boolean;
  scopedQueueState: AgentQueueLoadState;
  queueData: AgentQueueList | null;
  queueNowMs: number;
  editingItemId: number | null;
  editingDraftText: string;
  onStartEdit: (item: AgentQueueItem) => void;
  onEditingDraftTextChange: (text: string) => void;
  onCancelEdit: () => void;
  onSaveEdit: (id: number) => void;
  requeueConfirmItemId: number | null;
  onCancelRequeueConfirm: () => void;
  onRequeue: (id: number) => void;
  inspectedItem: InspectedQueueItemState | null;
  onInspect: (id: number) => void;
  onCloseInspect: () => void;
  onDrain: () => void;
  onReorder: (id: number, direction: ReorderDirection) => void;
  onPromote: (id: number) => void;
  onCancelItem: (id: number) => void;
}

export function AgentQueueInspectorCard({
  locale,
  selectedAddress,
  isReadOnly,
  capabilities,
  queueGuardOption,
  queueIncludeClosed,
  onQueueIncludeClosedChange,
  drainConfirmForce,
  onDrainConfirmForceChange,
  queueSubmitting,
  scopedQueueState,
  queueData,
  queueNowMs,
  editingItemId,
  editingDraftText,
  onStartEdit,
  onEditingDraftTextChange,
  onCancelEdit,
  onSaveEdit,
  requeueConfirmItemId,
  onCancelRequeueConfirm,
  onRequeue,
  inspectedItem,
  onInspect,
  onCloseInspect,
  onDrain,
  onReorder,
  onPromote,
  onCancelItem,
}: AgentQueueInspectorCardProps) {
  // "Expected Guard" is chosen and there is no guard to send (PlainTextOnly,
  // a guard from before an answered action): what would deliver under that
  // guard is disabled and says why, never sent unguarded in its place.
  const withheldGuardMessage =
    queueGuardOption === "expected_guard" && !capabilities.guarded.allowed
      ? capabilities.guarded.message
      : null;
  const drainWithheldMessage = drainConfirmForce ? null : withheldGuardMessage;
  return (
    <Card>
      <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5">
        <div className="flex flex-wrap items-center gap-2">
          <ListOrdered size={14} className="text-muted-foreground" />
          <span className="text-caption font-semibold text-foreground">
            {tr(locale, "持久消息队列检查器", "Persistent Queue Inspector")}
          </span>
          {queueData && (
            <>
              <Badge tone={queueData.queued_count > 0 ? "info" : "neutral"}>
                {tr(
                  locale,
                  `待投递 ${queueData.queued_count}`,
                  `queued ${queueData.queued_count}`,
                )}
              </Badge>
              <Badge tone="neutral">
                {tr(locale, `共 ${queueData.count}`, `total ${queueData.count}`)}
              </Badge>
            </>
          )}
        </div>

        <div className="flex flex-wrap items-center gap-1.5">
          <button
            type="button"
            onClick={() => onQueueIncludeClosedChange(false)}
            className={cx(chip(!queueIncludeClosed), FOCUS_RING)}
          >
            {tr(locale, "仅未完结", "Open")}
          </button>
          <button
            type="button"
            onClick={() => onQueueIncludeClosedChange(true)}
            className={cx(chip(queueIncludeClosed), FOCUS_RING)}
          >
            {tr(locale, "全部历史", "All")}
          </button>

          {!isReadOnly && (
            <>
              <label className="inline-flex cursor-pointer items-center gap-1 rounded-control bg-inset px-2 py-1 text-micro text-muted-foreground">
                <input
                  type="checkbox"
                  checked={drainConfirmForce}
                  onChange={(e) => onDrainConfirmForceChange(e.target.checked)}
                  disabled={queueSubmitting || capabilities.terminalExited}
                  className="accent-primary"
                />
                <span>force</span>
              </label>
              <button
                type="button"
                disabled={
                  queueSubmitting ||
                  capabilities.terminalExited ||
                  !queueData ||
                  queueData.queued_count === 0 ||
                  drainWithheldMessage !== null
                }
                onClick={onDrain}
                title={
                  drainWithheldMessage ??
                  tr(
                        locale,
                    "排空队头第一条待投递任务（POST /queue/drain）",
                    "Attempt draining head queued item (POST /queue/drain)",
                  )
                }
                className={cx(
                  "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2.5 text-micro font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45",
                  FOCUS_RING,
                )}
              >
                <Play size={11} />
                {tr(locale, "排空队头", "Drain Head")}
              </button>
            </>
          )}
        </div>
      </div>

      <div className="space-y-2 border-t border-surface-border px-4 py-3 text-caption">
        {scopedQueueState.kind === "forbidden_external" ||
        scopedQueueState.kind === "unauthorized" ||
        scopedQueueState.kind === "not_found" ? (
          <div className="rounded-control bg-fail-tint px-3 py-2.5 text-destructive">
            {scopedQueueState.message}
          </div>
        ) : scopedQueueState.kind === "error" && !queueData ? (
          <div className="rounded-control bg-fail-tint px-3 py-2.5 text-destructive">
            {scopedQueueState.message}
          </div>
        ) : !queueData ? (
          <div className="py-4 text-center text-faint-foreground">
            {tr(locale, "正在加载持久队列…", "Loading persistent queue…")}
          </div>
        ) : (
          <>
            {scopedQueueState.kind === "error" && (
              <div className="rounded-control bg-wait-tint px-3 py-2 text-micro text-warning">
                {scopedQueueState.message}
              </div>
            )}

            {queueData.items.length === 0 ? (
              <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
                {queueIncludeClosed
                  ? tr(locale, "该终端暂无队列记录", "No queue items found for this terminal")
                  : tr(
                      locale,
                      "当前无排队或投递中的任务（可切换「全部历史」查看已结束项）",
                      "No open queued or delivering items (switch to All to inspect history)",
                    )}
              </div>
            ) : (
              <ul className="space-y-2">
                {queueData.items.map((item) => {
                  const modeMeta = describeQueueMode(item.mode, locale);
                  const statusMeta = describeQueueStatus(item.status, locale);
                  const leaseView = describeQueueLease(item, queueNowMs, locale);
                  const isEditing =
                    !isReadOnly &&
                    editingItemId === item.id &&
                    item.status === "queued";
                  const canMoveTop = computeReorderTargetBeforeId(
                    queueData.items,
                    item.id,
                    "top",
                  ).ok;
                  const canMoveUp = computeReorderTargetBeforeId(
                    queueData.items,
                    item.id,
                    "up",
                  ).ok;
                  const canMoveDown = computeReorderTargetBeforeId(
                    queueData.items,
                    item.id,
                    "down",
                  ).ok;
                  const isInspecting =
                    inspectedItem?.address === selectedAddress &&
                    inspectedItem.item?.id === item.id;

                  return (
                    <li
                      key={item.id}
                      className="space-y-2 rounded-control border border-surface-border bg-inset px-3 py-2.5"
                    >
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div className="flex flex-wrap items-center gap-1.5">
                          <span className="font-mono text-micro font-semibold text-foreground">
                            #{item.id}
                          </span>
                          <Badge
                            tone={statusMeta.tone}
                            dot
                            live={statusMeta.live}
                          >
                            {statusMeta.label}
                          </Badge>
                          <Badge tone={modeMeta.tone}>{modeMeta.label}</Badge>
                          <span className="font-mono text-micro text-faint-foreground">
                            pos={item.position} · rev={item.revision}
                          </span>
                          {leaseView && (
                            <Badge
                              tone={leaseView.expired ? "danger" : "warning"}
                            >
                              {leaseView.label}
                            </Badge>
                          )}
                        </div>

                        <div className="flex flex-wrap items-center gap-1">
                          <span
                            className="max-w-44 truncate rounded bg-surface px-1.5 py-0.5 font-mono text-micro text-faint-foreground"
                            title={item.idempotency_key}
                          >
                            {item.idempotency_key}
                          </span>
                          <span className="font-mono text-micro text-faint-foreground">
                            {relativeTime(item.updated_at_ms)}
                          </span>
                        </div>
                      </div>

                      {isEditing ? (
                        <div className="space-y-1.5">
                          <textarea
                            rows={2}
                            value={editingDraftText}
                            onChange={(e) =>
                              onEditingDraftTextChange(e.target.value)
                            }
                            aria-label={tr(
                              locale,
                              `编辑队列项 #${item.id}`,
                              `Edit queue item #${item.id}`,
                            )}
                            className={cx(
                              "w-full resize-y rounded-control border border-surface-border bg-surface px-2.5 py-1.5 text-label text-foreground",
                              FOCUS_RING,
                            )}
                          />
                          <div className="flex flex-wrap items-center justify-between gap-2">
                            <span
                              className={cx(
                                "font-mono text-micro",
                                utf8ByteLength(editingDraftText) >
                                  MAX_QUEUE_TEXT_BYTES
                                  ? "text-destructive"
                                  : "text-faint-foreground",
                              )}
                            >
                              {utf8ByteLength(editingDraftText)}/
                              {MAX_QUEUE_TEXT_BYTES} B
                            </span>
                            <div className="flex items-center gap-1.5">
                              <button
                                type="button"
                                onClick={onCancelEdit}
                                className={cx(
                                  "inline-flex h-7 items-center rounded-control bg-surface px-2.5 text-micro text-muted-foreground hover:bg-surface-hover",
                                  FOCUS_RING,
                                )}
                              >
                                {tr(locale, "放弃", "Cancel")}
                              </button>
                              <button
                                type="button"
                                disabled={
                                  queueSubmitting ||
                                  editingDraftText.length === 0 ||
                                  utf8ByteLength(editingDraftText) >
                                    MAX_QUEUE_TEXT_BYTES
                                }
                                onClick={() => onSaveEdit(item.id)}
                                className={cx(
                                  "inline-flex h-7 items-center rounded-control bg-primary px-2.5 text-micro font-semibold text-primary-foreground hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45",
                                  FOCUS_RING,
                                )}
                              >
                                {tr(locale, "保存", "Save")}
                              </button>
                            </div>
                          </div>
                        </div>
                      ) : (
                        <pre className="max-h-28 overflow-auto whitespace-pre-wrap break-words rounded bg-surface px-2.5 py-1.5 font-mono text-micro text-foreground">
                          {item.text.length > 0
                            ? item.text
                            : tr(
                                locale,
                                "(空文本中断信号)",
                                "(empty interrupt payload)",
                              )}
                        </pre>
                      )}

                      {item.error !== null && (
                        <div className="break-words rounded bg-fail-tint px-2.5 py-1 font-mono text-micro text-destructive">
                          {item.error}
                        </div>
                      )}

                      {!isReadOnly && requeueConfirmItemId === item.id && (
                        <div
                          role="alert"
                          className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-warning/40 bg-wait-tint px-2.5 py-2 text-micro text-warning"
                        >
                          <span className="min-w-0 flex-1">
                            {tr(
                              locale,
                              "注意（at-least-once 至少一次投递）：若先前的投递租约仍在后台执行，重新入队可能导致代理重复收到同一消息。",
                              "Warning (at-least-once delivery): requeuing an in-flight/failed item may duplicate delivery if the prior lease still ran.",
                            )}
                          </span>
                          <div className="flex shrink-0 items-center gap-1.5">
                            <button
                              type="button"
                              onClick={onCancelRequeueConfirm}
                              className="rounded px-2 py-1 text-micro underline hover:opacity-80"
                            >
                              {tr(locale, "取消", "Cancel")}
                            </button>
                            <button
                              type="button"
                              disabled={queueSubmitting}
                              onClick={() => onRequeue(item.id)}
                              className={cx(
                                "inline-flex h-7 items-center gap-1 rounded-control border border-warning/50 bg-surface px-2.5 text-micro font-semibold text-warning hover:bg-surface-hover disabled:opacity-45",
                                FOCUS_RING,
                              )}
                            >
                              <RotateCcw size={11} />
                              {tr(locale, "确认重入队", "Confirm Requeue")}
                            </button>
                          </div>
                        </div>
                      )}

                      <div className="flex flex-wrap items-center justify-between gap-1.5 pt-0.5">
                        <button
                          type="button"
                          onClick={() => onInspect(item.id)}
                          className={cx(
                            "inline-flex h-7 items-center gap-1 rounded-control px-2 text-micro text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                            isInspecting
                              ? "bg-surface-selected font-medium text-foreground"
                              : "bg-surface",
                            FOCUS_RING,
                          )}
                        >
                          <Eye size={11} />
                          {isInspecting
                            ? tr(locale, "收起详情", "Hide Detail")
                            : tr(locale, "详情", "Inspect")}
                        </button>

                        {!isReadOnly && (
                          <div className="flex flex-wrap items-center gap-1">
                            {item.status === "queued" && (
                              <>
                                <button
                                  type="button"
                                  disabled={queueSubmitting || !canMoveTop}
                                  onClick={() => onReorder(item.id, "top")}
                                  title={tr(locale, "移动到队首", "Move to top")}
                                  className={cx(
                                    "inline-flex h-7 items-center gap-0.5 rounded-control bg-surface px-2 text-micro text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40",
                                    FOCUS_RING,
                                  )}
                                >
                                  <ChevronsUp size={11} />
                                  {tr(locale, "队首", "Top")}
                                </button>
                                <button
                                  type="button"
                                  disabled={queueSubmitting || !canMoveUp}
                                  onClick={() => onReorder(item.id, "up")}
                                  title={tr(locale, "上移一位", "Move up")}
                                  aria-label={tr(
                                    locale,
                                    `上移 #${item.id}`,
                                    `Move up #${item.id}`,
                                  )}
                                  className={cx(
                                    "inline-flex h-7 w-7 items-center justify-center rounded-control bg-surface text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40",
                                    FOCUS_RING,
                                  )}
                                >
                                  <ArrowUp size={11} />
                                </button>
                                <button
                                  type="button"
                                  disabled={queueSubmitting || !canMoveDown}
                                  onClick={() => onReorder(item.id, "down")}
                                  title={tr(locale, "下移一位", "Move down")}
                                  aria-label={tr(
                                    locale,
                                    `下移 #${item.id}`,
                                    `Move down #${item.id}`,
                                  )}
                                  className={cx(
                                    "inline-flex h-7 w-7 items-center justify-center rounded-control bg-surface text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40",
                                    FOCUS_RING,
                                  )}
                                >
                                  <ArrowDown size={11} />
                                </button>
                                <button
                                  type="button"
                                  disabled={queueSubmitting}
                                  onClick={() => onStartEdit(item)}
                                  className={cx(
                                    "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2 text-micro text-foreground hover:bg-surface-hover disabled:opacity-40",
                                    FOCUS_RING,
                                  )}
                                >
                                  <Pencil size={11} />
                                  {tr(locale, "编辑", "Edit")}
                                </button>
                                <button
                                  type="button"
                                  disabled={
                                    queueSubmitting ||
                                    capabilities.terminalExited ||
                                    withheldGuardMessage !== null
                                  }
                                  onClick={() => onPromote(item.id)}
                                  title={
                                    withheldGuardMessage ??
                                    tr(
                                      locale,
                                      "插队置顶并立即尝试直发 (POST /promote)",
                                      "Promote to front & dispatch now (POST /promote)",
                                    )
                                  }
                                  className={cx(
                                    "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2 text-micro font-medium text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40",
                                    FOCUS_RING,
                                  )}
                                >
                                  <Play size={11} />
                                  {tr(locale, "插队直发", "Promote")}
                                </button>
                                <button
                                  type="button"
                                  disabled={queueSubmitting}
                                  onClick={() => onCancelItem(item.id)}
                                  title={tr(
                                    locale,
                                    "取消并作废该排队项 (DELETE)",
                                    "Cancel queued item (DELETE)",
                                  )}
                                  className={cx(
                                    "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2 text-micro text-destructive hover:bg-fail-tint disabled:opacity-40",
                                    FOCUS_RING,
                                  )}
                                >
                                  <Trash2 size={11} />
                                  {tr(locale, "取消", "Cancel")}
                                </button>
                              </>
                            )}

                            {(item.status === "delivering" ||
                              item.status === "failed") && (
                              <button
                                type="button"
                                disabled={queueSubmitting}
                                onClick={() => onRequeue(item.id)}
                                title={
                                  leaseView && !leaseView.expired
                                    ? tr(
                                        locale,
                                        "当前租约尚未到期，重入队存在重复投递风险",
                                        "Lease is still active; requeuing may duplicate delivery",
                                      )
                                    : tr(
                                        locale,
                                        "重新入队以供再次投递 (POST /requeue)",
                                        "Requeue for retry (POST /requeue)",
                                      )
                                }
                                className={cx(
                                  "inline-flex h-7 items-center gap-1 rounded-control px-2 text-micro font-medium disabled:opacity-40",
                                  leaseView?.expired || item.status === "failed"
                                    ? "bg-wait-tint text-warning hover:opacity-90"
                                    : "bg-surface text-foreground hover:bg-surface-hover",
                                  FOCUS_RING,
                                )}
                              >
                                <RotateCcw size={11} />
                                {tr(locale, "重入队", "Requeue")}
                              </button>
                            )}
                          </div>
                        )}
                      </div>

                      {isInspecting && inspectedItem && (
                        <div className="space-y-1 rounded border border-surface-border bg-surface p-2.5 font-mono text-micro text-muted-foreground">
                          <div className="flex items-center justify-between gap-2 text-foreground">
                            <span className="font-semibold">
                              GET /api/agents/{selectedAddress}/queue/{item.id}
                            </span>
                            <button
                              type="button"
                              onClick={onCloseInspect}
                              aria-label={tr(locale, "关闭详情", "Close detail")}
                              className="rounded p-0.5 hover:bg-surface-hover"
                            >
                              <X size={12} />
                            </button>
                          </div>
                          <div className="grid grid-cols-1 gap-x-4 gap-y-0.5 sm:grid-cols-2">
                            <div>agent_id: {inspectedItem.item?.agent_id}</div>
                            <div>
                              session_id: {inspectedItem.item?.session_id}
                            </div>
                            <div>principal: {inspectedItem.item?.principal}</div>
                            <div>
                              managed_session:{" "}
                              {inspectedItem.item?.managed_session_id ?? "—"}
                            </div>
                            <div>
                              lease_ms: {inspectedItem.item?.lease_ms}ms
                            </div>
                            <div>
                              claimed_at_ms:{" "}
                              {inspectedItem.item?.claimed_at_ms ?? "—"}
                            </div>
                            <div>
                              created_at_ms: {inspectedItem.item?.created_at_ms}
                            </div>
                            <div>
                              delivered_at_ms:{" "}
                              {inspectedItem.item?.delivered_at_ms ?? "—"}
                            </div>
                          </div>
                        </div>
                      )}
                    </li>
                  );
                })}
              </ul>
            )}

            {inspectedItem &&
              inspectedItem.address === selectedAddress &&
              (inspectedItem.loading || inspectedItem.error) && (
                <div
                  className={cx(
                    "rounded-control px-3 py-2 text-micro",
                    inspectedItem.error
                      ? "bg-fail-tint text-destructive"
                      : "bg-inset text-muted-foreground",
                  )}
                >
                  {inspectedItem.error ??
                    tr(locale, "正在加载队列项详情…", "Loading item detail…")}
                </div>
              )}
          </>
        )}
      </div>
    </Card>
  );
}
