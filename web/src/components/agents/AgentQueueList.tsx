import {
  ArrowDown,
  ArrowUp,
  ChevronDown,
  ChevronsUp,
  Pencil,
  Play,
  RotateCcw,
  Trash2,
} from "lucide-react";

import {
  computeReorderTargetBeforeId,
  describeQueueLease,
  describeQueueStatus,
  MAX_QUEUE_TEXT_BYTES,
  type ActionCapabilities,
  type AgentQueueItem,
  type AgentQueueList as AgentQueueListData,
  type AgentQueueLoadState,
  type ReorderDirection,
} from "../../agentRuntime.ts";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n.ts";
import { FOCUS_RING, chip, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import { queueModeLabel, utf8ByteLength } from "./agentConsoleHelpers";

export interface AgentQueueListProps {
  locale: Locale;
  isReadOnly: boolean;
  capabilities: ActionCapabilities;
  /** Deliveries from the queue (send next, promote) carry the screen check. */
  screenCheck: boolean;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  includeClosed: boolean;
  onIncludeClosedChange: (includeClosed: boolean) => void;
  queueSubmitting: boolean;
  scopedQueueState: AgentQueueLoadState;
  queueData: AgentQueueListData | null;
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
  onDrain: () => void;
  onReorder: (id: number, direction: ReorderDirection) => void;
  onPromote: (id: number) => void;
  onCancelItem: (id: number) => void;
}

const SMALL_BUTTON =
  "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2 text-micro text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40 pointer-coarse:h-10";

/** The terminal's persistent queue, inside the workbench: folded away while
 * nothing waits, open with every waiting item and its controls otherwise. */
export function AgentQueueList({
  locale,
  isReadOnly,
  capabilities,
  screenCheck,
  open,
  onOpenChange,
  includeClosed,
  onIncludeClosedChange,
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
  onDrain,
  onReorder,
  onPromote,
  onCancelItem,
}: AgentQueueListProps) {
  // The screen check is on and there is no guard to send (a plain-text
  // screen, a guard from before an answered action): what would deliver
  // under it is disabled and says why, never sent unchecked in its place.
  const withheldGuardMessage =
    screenCheck && !capabilities.guarded.allowed ? capabilities.guarded.message : null;
  const waiting = queueData?.queued_count ?? 0;
  const failed =
    scopedQueueState.kind === "forbidden_external" ||
    scopedQueueState.kind === "unauthorized" ||
    scopedQueueState.kind === "not_found" ||
    (scopedQueueState.kind === "error" && !queueData);

  return (
    <div className="border-t border-surface-border">
      <div className="flex min-w-0 flex-wrap items-center gap-2 px-3.5 py-2">
        <button
          type="button"
          onClick={() => onOpenChange(!open)}
          aria-expanded={open}
          className={cx(
            "inline-flex min-h-7 items-center gap-1.5 rounded-control text-caption font-medium text-foreground hover:text-foreground/80 pointer-coarse:min-h-10",
            FOCUS_RING,
          )}
        >
          <ChevronDown
            size={13}
            aria-hidden="true"
            className={cx("text-muted-foreground transition-transform", !open && "-rotate-90")}
          />
          {tr(locale, "等待队列", "Queue")}
          <Badge tone={waiting > 0 ? "info" : "neutral"} count={waiting} />
        </button>
        {!open && waiting === 0 && !failed && (
          <span className="text-micro text-faint-foreground">
            {tr(locale, "空", "empty")}
          </span>
        )}
        <div className="ml-auto flex flex-wrap items-center gap-1.5">
          {open && (
            <button
              type="button"
              onClick={() => onIncludeClosedChange(!includeClosed)}
              aria-pressed={includeClosed}
              className={cx(chip(includeClosed), "pointer-coarse:h-10", FOCUS_RING)}
            >
              {tr(locale, "含已完成", "Show finished")}
            </button>
          )}
          {!isReadOnly && waiting > 0 && (
            <button
              type="button"
              disabled={
                queueSubmitting || capabilities.terminalExited || withheldGuardMessage !== null
              }
              onClick={onDrain}
              title={
                withheldGuardMessage ??
                tr(locale, "把排在最前的一条立即送达", "Deliver the first waiting item now")
              }
              className={cx(SMALL_BUTTON, "bg-inset font-medium shadow-hairline", FOCUS_RING)}
            >
              <Play size={11} />
              {tr(locale, "立即发送下一条", "Send next now")}
            </button>
          )}
        </div>
      </div>

      {open && (
        <div className="space-y-2 px-3.5 pb-3 text-caption">
          {failed ? (
            <div className="rounded-control bg-fail-tint px-3 py-2.5 text-destructive">
              {"message" in scopedQueueState ? scopedQueueState.message : null}
            </div>
          ) : !queueData ? (
            <div className="py-3 text-center text-faint-foreground">
              {tr(locale, "正在加载队列…", "Loading queue…")}
            </div>
          ) : (
            <>
              {scopedQueueState.kind === "error" && (
                <div className="rounded-control bg-wait-tint px-3 py-2 text-micro text-warning">
                  {scopedQueueState.message}
                </div>
              )}
              {queueData.items.length === 0 ? (
                <div className="rounded-control bg-inset px-3 py-3 text-center text-muted-foreground">
                  {includeClosed
                    ? tr(locale, "这个终端还没有队列记录", "No queue history for this terminal")
                    : tr(locale, "没有等待中的指令", "Nothing is waiting")}
                </div>
              ) : (
                <ul className="space-y-1.5">
                  {queueData.items.map((item) => (
                    <QueueRow
                      key={item.id}
                      item={item}
                      items={queueData.items}
                      locale={locale}
                      isReadOnly={isReadOnly}
                      capabilities={capabilities}
                      withheldGuardMessage={withheldGuardMessage}
                      queueSubmitting={queueSubmitting}
                      queueNowMs={queueNowMs}
                      editing={!isReadOnly && editingItemId === item.id && item.status === "queued"}
                      editingDraftText={editingDraftText}
                      onStartEdit={onStartEdit}
                      onEditingDraftTextChange={onEditingDraftTextChange}
                      onCancelEdit={onCancelEdit}
                      onSaveEdit={onSaveEdit}
                      confirmingRequeue={!isReadOnly && requeueConfirmItemId === item.id}
                      onCancelRequeueConfirm={onCancelRequeueConfirm}
                      onRequeue={onRequeue}
                      onReorder={onReorder}
                      onPromote={onPromote}
                      onCancelItem={onCancelItem}
                    />
                  ))}
                </ul>
              )}
            </>
          )}
        </div>
      )}
    </div>
  );
}

function QueueRow({
  item,
  items,
  locale,
  isReadOnly,
  capabilities,
  withheldGuardMessage,
  queueSubmitting,
  queueNowMs,
  editing,
  editingDraftText,
  onStartEdit,
  onEditingDraftTextChange,
  onCancelEdit,
  onSaveEdit,
  confirmingRequeue,
  onCancelRequeueConfirm,
  onRequeue,
  onReorder,
  onPromote,
  onCancelItem,
}: {
  item: AgentQueueItem;
  items: readonly AgentQueueItem[];
  locale: Locale;
  isReadOnly: boolean;
  capabilities: ActionCapabilities;
  withheldGuardMessage: string | null;
  queueSubmitting: boolean;
  queueNowMs: number;
  editing: boolean;
  editingDraftText: string;
  onStartEdit: (item: AgentQueueItem) => void;
  onEditingDraftTextChange: (text: string) => void;
  onCancelEdit: () => void;
  onSaveEdit: (id: number) => void;
  confirmingRequeue: boolean;
  onCancelRequeueConfirm: () => void;
  onRequeue: (id: number) => void;
  onReorder: (id: number, direction: ReorderDirection) => void;
  onPromote: (id: number) => void;
  onCancelItem: (id: number) => void;
}) {
  const status = describeQueueStatus(item.status, locale);
  const lease = describeQueueLease(item, queueNowMs, locale);
  const can = (direction: ReorderDirection) =>
    computeReorderTargetBeforeId(items, item.id, direction).ok;
  const overLimit = utf8ByteLength(editingDraftText) > MAX_QUEUE_TEXT_BYTES;

  return (
    <li className="space-y-1.5 rounded-control border border-surface-border bg-inset px-2.5 py-2">
      <div className="flex min-w-0 flex-wrap items-center gap-1.5">
        <span className="font-mono text-micro font-semibold text-foreground">#{item.id}</span>
        <Badge tone={status.tone} dot live={status.live}>
          {status.label}
        </Badge>
        {item.mode !== "auto" && <Badge tone="neutral">{queueModeLabel(item.mode, locale).label}</Badge>}
        {lease && <Badge tone={lease.expired ? "danger" : "warning"}>{lease.label}</Badge>}
        <span className="ml-auto shrink-0 font-mono text-micro text-faint-foreground">
          {relativeTime(item.updated_at_ms, locale)}
        </span>
      </div>

      {editing ? (
        <div className="space-y-1.5">
          <textarea
            rows={2}
            value={editingDraftText}
            onChange={(e) => onEditingDraftTextChange(e.target.value)}
            aria-label={tr(locale, `编辑队列项 #${item.id}`, `Edit queue item #${item.id}`)}
            className={cx(
              "w-full resize-y rounded-control border border-surface-border bg-surface px-2.5 py-1.5 text-label text-foreground",
              FOCUS_RING,
            )}
          />
          <div className="flex flex-wrap items-center justify-end gap-1.5">
            {overLimit && (
              <span className="mr-auto font-mono text-micro text-destructive">
                {utf8ByteLength(editingDraftText)}/{MAX_QUEUE_TEXT_BYTES} B
              </span>
            )}
            <button type="button" onClick={onCancelEdit} className={cx(SMALL_BUTTON, "text-muted-foreground", FOCUS_RING)}>
              {tr(locale, "放弃", "Discard")}
            </button>
            <button
              type="button"
              disabled={queueSubmitting || editingDraftText.length === 0 || overLimit}
              onClick={() => onSaveEdit(item.id)}
              className={cx(SMALL_BUTTON, "bg-primary font-semibold text-primary-foreground hover:bg-primary hover:opacity-90", FOCUS_RING)}
            >
              {tr(locale, "保存", "Save")}
            </button>
          </div>
        </div>
      ) : (
        <p className="line-clamp-3 whitespace-pre-wrap break-words text-label text-foreground">
          {item.text.length > 0 ? item.text : tr(locale, "（仅中断，无文本）", "(interrupt only, no text)")}
        </p>
      )}

      {item.error !== null && (
        <div className="break-words rounded bg-fail-tint px-2.5 py-1 font-mono text-micro text-destructive">
          {item.error}
        </div>
      )}

      {confirmingRequeue && (
        <div
          role="alert"
          className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-warning/40 bg-wait-tint px-2.5 py-2 text-micro text-warning"
        >
          <span className="min-w-0 flex-1">
            {tr(
              locale,
              "上一次投递可能仍在进行：重新排队可能让代理收到两次同一条指令。",
              "The earlier delivery may still be running: requeuing can deliver the same instruction twice.",
            )}
          </span>
          <div className="flex shrink-0 items-center gap-1.5">
            <button type="button" onClick={onCancelRequeueConfirm} className="rounded px-2 py-1 text-micro underline hover:opacity-80">
              {tr(locale, "取消", "Cancel")}
            </button>
            <button
              type="button"
              disabled={queueSubmitting}
              onClick={() => onRequeue(item.id)}
              className={cx(SMALL_BUTTON, "border border-warning/50 font-semibold text-warning", FOCUS_RING)}
            >
              <RotateCcw size={11} />
              {tr(locale, "确认重新排队", "Confirm requeue")}
            </button>
          </div>
        </div>
      )}

      {!isReadOnly && !editing && (item.status === "queued" || item.status === "delivering" || item.status === "failed") && (
        <div className="flex flex-wrap items-center gap-1">
          {item.status === "queued" ? (
            <>
              <button
                type="button"
                disabled={queueSubmitting || !can("top")}
                onClick={() => onReorder(item.id, "top")}
                title={tr(locale, "移到最前", "Move to top")}
                aria-label={tr(locale, `置顶 #${item.id}`, `Move #${item.id} to top`)}
                className={cx(SMALL_BUTTON, "w-7 justify-center px-0", FOCUS_RING)}
              >
                <ChevronsUp size={12} />
              </button>
              <button
                type="button"
                disabled={queueSubmitting || !can("up")}
                onClick={() => onReorder(item.id, "up")}
                title={tr(locale, "上移", "Move up")}
                aria-label={tr(locale, `上移 #${item.id}`, `Move up #${item.id}`)}
                className={cx(SMALL_BUTTON, "w-7 justify-center px-0", FOCUS_RING)}
              >
                <ArrowUp size={12} />
              </button>
              <button
                type="button"
                disabled={queueSubmitting || !can("down")}
                onClick={() => onReorder(item.id, "down")}
                title={tr(locale, "下移", "Move down")}
                aria-label={tr(locale, `下移 #${item.id}`, `Move down #${item.id}`)}
                className={cx(SMALL_BUTTON, "w-7 justify-center px-0", FOCUS_RING)}
              >
                <ArrowDown size={12} />
              </button>
              <button
                type="button"
                disabled={queueSubmitting}
                onClick={() => onStartEdit(item)}
                className={cx(SMALL_BUTTON, FOCUS_RING)}
              >
                <Pencil size={11} />
                {tr(locale, "编辑", "Edit")}
              </button>
              <button
                type="button"
                disabled={queueSubmitting || capabilities.terminalExited || withheldGuardMessage !== null}
                onClick={() => onPromote(item.id)}
                title={withheldGuardMessage ?? tr(locale, "插到最前并立即送达", "Move to the front and deliver now")}
                className={cx(SMALL_BUTTON, "font-medium", FOCUS_RING)}
              >
                <Play size={11} />
                {tr(locale, "插队直发", "Send now")}
              </button>
              <button
                type="button"
                disabled={queueSubmitting}
                onClick={() => onCancelItem(item.id)}
                className={cx(SMALL_BUTTON, "ml-auto text-destructive hover:bg-fail-tint", FOCUS_RING)}
              >
                <Trash2 size={11} />
                {tr(locale, "取消", "Cancel")}
              </button>
            </>
          ) : (
            <button
              type="button"
              disabled={queueSubmitting}
              onClick={() => onRequeue(item.id)}
              title={
                lease && !lease.expired
                  ? tr(locale, "投递仍在进行，重新排队可能重复送达", "Delivery still running; requeuing may deliver twice")
                  : tr(locale, "重新排队，再送一次", "Put it back in the queue")
              }
              className={cx(
                SMALL_BUTTON,
                "font-medium",
                (lease?.expired || item.status === "failed") && "bg-wait-tint text-warning hover:bg-wait-tint",
                FOCUS_RING,
              )}
            >
              <RotateCcw size={11} />
              {tr(locale, "重新排队", "Requeue")}
            </button>
          )}
        </div>
      )}
    </li>
  );
}
