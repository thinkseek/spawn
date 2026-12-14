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
import { useEffect, useState } from "react";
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
import { FOCUS_RING, NoticeBanner, chip, cx, tr } from "../ui";
import { Badge } from "../ui/badge";
import { queueModeLabel, utf8ByteLength } from "./agentConsoleHelpers";

export interface AgentQueueListProps {
  locale: Locale;
  isReadOnly: boolean;
  capabilities: ActionCapabilities;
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
  onRequeue: (id: number) => void;
  onDrain: () => void;
  onReorder: (id: number, direction: ReorderDirection) => void;
  onPromote: (id: number) => void;
  onCancelItem: (id: number) => void;
}

const SMALL_BTN = cx(
  "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2 text-micro text-foreground",
  "hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40 pointer-coarse:h-10",
  FOCUS_RING,
);

export function AgentQueueList(props: AgentQueueListProps) {
  const { locale, isReadOnly, capabilities, open, includeClosed, scopedQueueState, queueData } = props;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const [confirmRequeueId, setConfirmRequeueId] = useState<number | null>(null);
  useEffect(() => {
    if (confirmRequeueId === null) return;
    const timer = window.setTimeout(() => setConfirmRequeueId(null), 6_000);
    return () => window.clearTimeout(timer);
  }, [confirmRequeueId]);
  const activeConfirmId =
    confirmRequeueId !== null &&
    queueData?.items.some((i) => i.id === confirmRequeueId && (i.status === "delivering" || i.status === "failed"))
      ? confirmRequeueId
      : null;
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
          onClick={() => props.onOpenChange(!open)}
          aria-expanded={open}
          className={cx(
            "inline-flex min-h-7 items-center gap-1.5 rounded-control text-caption font-medium",
            "text-foreground hover:text-foreground/80 pointer-coarse:min-h-10",
            FOCUS_RING,
          )}
        >
          <ChevronDown
            size={13}
            aria-hidden="true"
            className={cx("text-muted-foreground transition-transform", !open && "-rotate-90")}
          />
          {t("等待队列", "Queue")}
          <Badge tone={waiting > 0 ? "info" : "neutral"} count={waiting} />
        </button>
        {!open && waiting === 0 && !failed && (
          <span className="text-micro text-faint-foreground">{t("空", "empty")}</span>
        )}
        <div className="ml-auto flex flex-wrap items-center gap-1.5">
          {open && (
            <button
              type="button"
              onClick={() => props.onIncludeClosedChange(!includeClosed)}
              aria-pressed={includeClosed}
              className={cx(chip(includeClosed), "pointer-coarse:h-10", FOCUS_RING)}
            >
              {t("含已完成", "Show finished")}
            </button>
          )}
          {!isReadOnly && waiting > 0 && (
            <button
              type="button"
              disabled={props.queueSubmitting || capabilities.terminalExited}
              onClick={props.onDrain}
              title={t("把排在最前的一条立即送达", "Deliver the first waiting item now")}
              className={cx(SMALL_BTN, "bg-inset font-medium shadow-hairline")}
            >
              <Play size={11} />
              {t("立即发送下一条", "Send next now")}
            </button>
          )}
        </div>
      </div>

      {open && (
        <div className="space-y-2 px-3.5 pb-3 text-caption">
          {failed ? (
            <NoticeBanner tone="fail">
              {"message" in scopedQueueState ? scopedQueueState.message : null}
            </NoticeBanner>
          ) : !queueData ? (
            <div className="py-3 text-center text-faint-foreground">
              {t("正在加载队列…", "Loading queue…")}
            </div>
          ) : (
            <>
              {scopedQueueState.kind === "error" && (
                <NoticeBanner tone="warn" className="text-micro">
                  {scopedQueueState.message}
                </NoticeBanner>
              )}
              {queueData.items.length === 0 ? (
                <div className="rounded-control bg-inset px-3 py-3 text-center text-muted-foreground">
                  {includeClosed
                    ? t("这个终端还没有队列记录", "No queue history for this terminal")
                    : t("没有等待中的指令", "Nothing is waiting")}
                </div>
              ) : (
                <ul className="space-y-1.5">
                  {queueData.items.map((item) => (
                    <QueueRow
                      key={item.id}
                      item={item}
                      items={queueData.items}
                      confirmRequeueId={activeConfirmId}
                      onSetConfirmRequeueId={setConfirmRequeueId}
                      {...props}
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

function QueueRow(
  props: AgentQueueListProps & {
    item: AgentQueueItem;
    items: readonly AgentQueueItem[];
    confirmRequeueId: number | null;
    onSetConfirmRequeueId: (id: number | null) => void;
  },
) {
  const { item, items, locale, isReadOnly, capabilities, queueSubmitting, editingDraftText } = props;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const editing = !isReadOnly && props.editingItemId === item.id && item.status === "queued";
  const confirmingRequeue = !isReadOnly && props.confirmRequeueId === item.id;
  const status = describeQueueStatus(item.status, locale);
  const lease = describeQueueLease(item, props.queueNowMs, locale);
  const overLimit = utf8ByteLength(editingDraftText) > MAX_QUEUE_TEXT_BYTES;
  const moves: [ReorderDirection, typeof ChevronsUp, string, string][] = [
    ["top", ChevronsUp, t("移到最前", "Move to top"), t(`置顶 #${item.id}`, `Move #${item.id} to top`)],
    ["up", ArrowUp, t("上移", "Move up"), t(`上移 #${item.id}`, `Move up #${item.id}`)],
    ["down", ArrowDown, t("下移", "Move down"), t(`下移 #${item.id}`, `Move down #${item.id}`)],
  ];

  return (
    <li className="space-y-1.5 rounded-control border border-surface-border bg-inset px-2.5 py-2">
      <div className="flex min-w-0 flex-wrap items-center gap-1.5">
        <span className="font-mono text-micro font-semibold text-foreground">#{item.id}</span>
        <Badge tone={status.tone} dot live={status.live}>
          {status.label}
        </Badge>
        {item.mode !== "auto" && (
          <Badge tone="neutral">{queueModeLabel(item.mode, locale).label}</Badge>
        )}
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
            onChange={(e) => props.onEditingDraftTextChange(e.target.value)}
            aria-label={t(`编辑队列项 #${item.id}`, `Edit queue item #${item.id}`)}
            className={cx(
              "w-full resize-y rounded-control border border-surface-border bg-surface",
              "px-2.5 py-1.5 text-label text-foreground",
              FOCUS_RING,
            )}
          />
          <div className="flex flex-wrap items-center justify-end gap-1.5">
            {overLimit && (
              <span className="mr-auto font-mono text-micro text-destructive">
                {utf8ByteLength(editingDraftText)}/{MAX_QUEUE_TEXT_BYTES} B
              </span>
            )}
            <button type="button" onClick={props.onCancelEdit} className={cx(SMALL_BTN, "text-muted-foreground")}>
              {t("放弃", "Discard")}
            </button>
            <button
              type="button"
              disabled={queueSubmitting || !editingDraftText.length || overLimit}
              onClick={() => props.onSaveEdit(item.id)}
              className={cx(SMALL_BTN, "bg-primary font-semibold text-primary-foreground hover:bg-primary hover:opacity-90")}
            >
              {t("保存", "Save")}
            </button>
          </div>
        </div>
      ) : (
        <p className="line-clamp-3 whitespace-pre-wrap break-words text-label text-foreground">
          {item.text.length > 0 ? item.text : t("（仅中断，无文本）", "(interrupt only, no text)")}
        </p>
      )}

      {item.error !== null && (
        <div className="break-words rounded bg-fail-tint px-2.5 py-1 font-mono text-micro text-destructive">
          {item.error}
        </div>
      )}

      {confirmingRequeue && (
        <NoticeBanner tone="warn" role="alert" className="text-micro">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="min-w-0 flex-1">
              {t(
                "上一次投递可能仍在进行：重新排队可能让代理收到两次同一条指令。",
                "The earlier delivery may still be running: requeuing can deliver the same instruction twice.",
              )}
            </span>
            <div className="flex shrink-0 items-center gap-1.5">
              <button
                type="button"
                onClick={() => props.onSetConfirmRequeueId(null)}
                className="rounded px-2 py-1 text-micro underline hover:opacity-80"
              >
                {t("取消", "Cancel")}
              </button>
              <button
                type="button"
                disabled={queueSubmitting}
                onClick={() => {
                  props.onSetConfirmRequeueId(null);
                  props.onRequeue(item.id);
                }}
                className={cx(SMALL_BTN, "border border-warning/50 font-semibold text-warning")}
              >
                <RotateCcw size={11} />
                {t("确认重新排队", "Confirm requeue")}
              </button>
            </div>
          </div>
        </NoticeBanner>
      )}

      {!isReadOnly &&
        !editing &&
        (item.status === "queued" || item.status === "delivering" || item.status === "failed") && (
          <div className="flex flex-wrap items-center gap-1">
            {item.status === "queued" ? (
              <>
                {moves.map(([dir, Icon, title, label]) => (
                  <button
                    key={dir}
                    type="button"
                    disabled={queueSubmitting || !computeReorderTargetBeforeId(items, item.id, dir).ok}
                    onClick={() => props.onReorder(item.id, dir)}
                    title={title}
                    aria-label={label}
                    className={cx(SMALL_BTN, "w-7 justify-center px-0")}
                  >
                    <Icon size={12} />
                  </button>
                ))}
                <button type="button" disabled={queueSubmitting} onClick={() => props.onStartEdit(item)} className={SMALL_BTN}>
                  <Pencil size={11} />
                  {t("编辑", "Edit")}
                </button>
                <button
                  type="button"
                  disabled={queueSubmitting || capabilities.terminalExited}
                  onClick={() => props.onPromote(item.id)}
                  title={t("插到最前并立即送达", "Move to the front and deliver now")}
                  className={cx(SMALL_BTN, "font-medium")}
                >
                  <Play size={11} />
                  {t("立即发送", "Send now")}
                </button>
                <button
                  type="button"
                  disabled={queueSubmitting}
                  onClick={() => props.onCancelItem(item.id)}
                  className={cx(SMALL_BTN, "ml-auto text-destructive hover:bg-fail-tint")}
                >
                  <Trash2 size={11} />
                  {t("取消", "Cancel")}
                </button>
              </>
            ) : (
              <button
                type="button"
                disabled={queueSubmitting}
                onClick={() => {
                  if (props.confirmRequeueId !== item.id) props.onSetConfirmRequeueId(item.id);
                  else {
                    props.onSetConfirmRequeueId(null);
                    props.onRequeue(item.id);
                  }
                }}
                title={
                  lease && !lease.expired
                    ? t("投递仍在进行，重新排队可能重复送达", "Delivery still running; requeuing may deliver twice")
                    : t("重新排队，再送一次", "Put it back in the queue")
                }
                className={cx(
                  SMALL_BTN,
                  "font-medium",
                  (lease?.expired || item.status === "failed") && "bg-wait-tint text-warning hover:bg-wait-tint",
                )}
              >
                <RotateCcw size={11} />
                {t("重新排队", "Requeue")}
              </button>
            )}
          </div>
        )}
    </li>
  );
}
