import { AlertTriangle, CheckCircle2, Lock, ShieldAlert, X } from "lucide-react";
import {
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type ClipboardEvent,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import {
  isValidScreenGuard,
  MAX_QUEUE_TEXT_BYTES,
  type ActionCapabilities,
  type ActionSubmissionState,
  type ConflictRefreshPhase,
  type DiscoveredTerminal,
  type QueueMutationState,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import {
  INITIAL_PRIMARY_TRACK,
  PROMPT_STASH_STORAGE_KEY,
  classifyPaste,
  draftBlocks,
  formatBytes,
  parseStash,
  pushStash,
  releaseSendGuard,
  removeStash,
  resolveComposerKey,
  sendClickGuarded,
  serializeBlocks,
  splitBlocks,
  trackPrimaryAction,
  type FollowUpRoute,
  type FoldedPaste,
  type PendingAgentEntry,
  type PromptStashEntry,
} from "../../composerErgonomics.ts";
import { preferredDraftStorage, readStoredText, writeStoredJson } from "../../browserStorage";
import { usePasteToFocusComposer } from "../../hooks/useCommon.ts";
import type { Locale } from "../../i18n.ts";
import {
  Card,
  FOCUS_RING,
  TONE_CHIP,
  blockedDeliveryLabel,
  cx,
  tr,
  type Tone,
} from "../ui";
import { formatActionOutcome, utf8ByteLength } from "./agentConsoleHelpers";
import {
  OutboxItemRow,
  SendOrStopControl,
  StorageUnavailableWarning,
} from "./terminalPrimitives";

export interface AgentComposerPanelProps {
  locale: Locale;
  isReadOnly: boolean;
  selectedSummary: DiscoveredTerminal | null;
  activeSnapshot: TuiSnapshot | null;
  capabilities: ActionCapabilities;
  visibleActionState: ActionSubmissionState;
  onDismissActionState: () => void;
  visibleQueueMutationState: QueueMutationState;
  onDismissQueueMutationState: () => void;
  queueKey: string;
  onRegenerateQueueKey: () => void;
  textDraft: string;
  onTextDraftChange: (text: string) => void;
  actionSubmitting: boolean;
  queueSubmitting: boolean;
  folds: readonly FoldedPaste[];
  onFoldsChange: (folds: FoldedPaste[]) => void;
  stashScope: string | null;
  stashStorageKey?: string;
  storageUnavailable?: boolean;
  onStorageUnavailable?: () => void;
  pendingSubmissions?: readonly PendingAgentEntry[];
  onRetryPending?: () => void;
  onRecoverPending?: (entry: PendingAgentEntry) => void;
  onDiscardPending?: (key: string) => void;
  onQueueDispatch: (route: FollowUpRoute) => void;
  onRecallQueued: () => void;
  onInterrupt: () => void;
  queue: ReactNode;
  terminalFirst: boolean;
}

const TEXTAREA = cx(
  "min-h-10 w-full resize-y rounded-control border border-surface-border bg-surface px-3 py-2",
  "text-label leading-5 text-foreground placeholder:text-faint-foreground disabled:opacity-55",
  "sm:min-w-0 sm:flex-1",
);
const newId = () => `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;

export function AgentComposerPanel(props: AgentComposerPanelProps) {
  const { locale, isReadOnly, capabilities } = props;
  const pending = props.pendingSubmissions ?? [];
  if (isReadOnly) {
    return (
      <Card className="p-3.5">
        <div className="flex items-start gap-2 text-caption text-muted-foreground">
          <Lock size={14} className="mt-0.5 shrink-0 text-info" />
          <span>
            {capabilities.readOnlyReason ??
              tr(
                locale,
                "只读会话：发送、中断与队列操作均不可用。",
                "Read-only session: sending, interrupting and queue changes are unavailable.",
              )}
          </span>
        </div>
        {pending.length > 0 && (
          <PendingSubmissionsStrip locale={locale} entries={pending} onDiscard={props.onDiscardPending} />
        )}
        {props.queue}
      </Card>
    );
  }
  const boundGuard =
    capabilities.guarded.allowed && isValidScreenGuard(capabilities.guarded.guard)
      ? capabilities.guarded.guard
      : undefined;
  return (
    <section
      aria-label={tr(locale, "发送指令", "Send to the agent")}
      className={cx(
        "min-w-0 overflow-hidden rounded-card bg-surface shadow-card",
        props.terminalFirst && "[&>:first-child]:border-t-0",
      )}
      data-bound-guard={boundGuard}
      data-queue-key={props.queueKey}
    >
      <Banners {...props} />
      {!props.terminalFirst && <ComposerBody {...props} />}
      {pending.length > 0 && (
        <PendingSubmissionsStrip
          locale={locale}
          entries={pending}
          onRetry={props.onRetryPending}
          onRecover={props.onRecoverPending}
          onDiscard={props.onDiscardPending}
        />
      )}
      {props.queue}
    </section>
  );
}

function usePromptStash(
  storageKey: string,
  onUnavailable?: () => void,
): [PromptStashEntry[], (next: PromptStashEntry[]) => void] {
  const [stash, setStash] = useState(() =>
    parseStash(readStoredText(preferredDraftStorage(), storageKey)),
  );
  useEffect(() => {
    setStash(parseStash(readStoredText(preferredDraftStorage(), storageKey)));
  }, [storageKey]);
  return [
    stash,
    (next) => {
      setStash(next);
      if (!writeStoredJson(preferredDraftStorage(), storageKey, next)) onUnavailable?.();
    },
  ];
}

function PendingSubmissionsStrip(p: {
  locale: Locale;
  entries: readonly PendingAgentEntry[];
  onRetry?: () => void;
  onRecover?: (e: PendingAgentEntry) => void;
  onDiscard?: (key: string) => void;
}) {
  const { locale, entries, onRetry, onRecover, onDiscard } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  return (
    <ul
      data-pending-outbox=""
      aria-label={t("待发送消息", "Pending submitted messages")}
      className="mx-3.5 mb-2.5 space-y-1.5 text-caption"
    >
      {entries.map((entry) => {
        const blocked = entry.state.kind !== "pending";
        return (
          <OutboxItemRow
            key={entry.key}
            locale={locale}
            kind={blocked ? "blocked" : "pending"}
            entryKey={entry.key}
            dataState={entry.state.kind}
            copyDataAttr="data-pending-copy"
            statusLabel={
              blocked
                ? blockedDeliveryLabel(locale, entry.state.kind)
                : t("离线待发送", "Offline, will retry")
            }
            text={entry.text}
            detail={
              blocked
                ? entry.state.reason
                : entry.lastError
                  ? t(`已尝试 ${entry.attempts} 次`, `tried ${entry.attempts}×`)
                  : null
            }
            primaryAction={
              !blocked && onRetry
                ? { label: t("立即重试", "Retry"), onClick: onRetry, dataAttr: "data-pending-retry" }
                : undefined
            }
            onRecover={onRecover ? () => onRecover(entry) : undefined}
            recoverLabel={t("找回原文", "Recover text")}
            onDiscard={onDiscard ? () => onDiscard(entry.key) : undefined}
          />
        );
      })}
    </ul>
  );
}

type BannerItem = {
  key: string;
  tone: Tone;
  role?: "alert" | "status";
  title?: string;
  icon?: ReactNode;
  dismiss?: () => void;
  dismissLabel?: string;
  className?: string;
  body: ReactNode;
};

function Banners(props: AgentComposerPanelProps) {
  const { locale, capabilities, visibleActionState: action, visibleQueueMutationState: queue } = props;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const fullDraftText = serializeBlocks(draftBlocks(props.textDraft, props.folds));
  const warnIcon = <AlertTriangle size={14} className="mt-0.5 shrink-0" />;
  const okIcon = <CheckCircle2 size={14} className="shrink-0" />;
  const refreshNote = (phase: ConflictRefreshPhase) =>
    phase === "refreshing"
      ? t("正在刷新最新屏幕…", "Refreshing the screen…")
      : phase === "refreshed"
        ? t("已自动刷新到最新屏幕，请确认后重新发送。", "The screen was refreshed; check it and send again.")
        : t("自动刷新失败，请点击「刷新」后重新发送。", "Refreshing failed; click Refresh, then send again.");

  const items: BannerItem[] = [];
  const conflictBanner = (
    key: string,
    title: string,
    headline: string,
    phase: ConflictRefreshPhase,
    dismiss: () => void,
  ) =>
    items.push({
      key,
      tone: "warn",
      title,
      icon: warnIcon,
      dismiss,
      dismissLabel: t("知道了", "OK"),
      body: (
        <>
          <div className="font-semibold">{headline}</div>
          <p>{refreshNote(phase)}</p>
        </>
      ),
    });

  if (!capabilities.guarded.allowed && capabilities.guarded.reason === "stale_after_action") {
    items.push({ key: "stale", tone: "warn", icon: warnIcon, body: <p>{capabilities.guarded.message}</p> });
  }
  if (action.kind === "conflict_guard_mismatch") {
    conflictBanner(
      "act-conflict",
      action.message,
      t("屏幕已变化，未发送（不会自动重试）", "The screen changed — nothing was sent (no auto-retry)"),
      action.refreshPhase,
      props.onDismissActionState,
    );
  } else if (
    action.kind === "blocked_unobservable_selection" ||
    action.kind === "failed" ||
    action.kind === "forbidden_readonly"
  ) {
    items.push({
      key: "act-err",
      tone: action.kind === "blocked_unobservable_selection" ? "warn" : "fail",
      icon: action.kind === "forbidden_readonly" ? <ShieldAlert size={14} className="mt-0.5 shrink-0" /> : undefined,
      body: <p className="break-words">{action.message}</p>,
    });
  } else if (action.kind === "succeeded") {
    items.push({
      key: "act-ok",
      tone: "ok",
      role: "status",
      icon: okIcon,
      className: "items-center",
      body: <span>{formatActionOutcome(action.outcome, locale)}</span>,
    });
  }
  if (queue.kind === "conflict_idempotency") {
    items.push({
      key: "q-idemp",
      tone: "warn",
      title: queue.message,
      icon: warnIcon,
      dismiss: props.onDismissQueueMutationState,
      className: "flex-wrap",
      body: (
        <div className="flex flex-wrap items-center gap-2">
          <p className="min-w-0 flex-1">
            {t(
              "这条指令的投递编号已被另一条占用，未发送，也不会自动重试。",
              "This message's delivery ID is already taken by another one: nothing was sent, and nothing is retried.",
            )}
          </p>
          <button
            type="button"
            onClick={() => {
              props.onRegenerateQueueKey();
              props.onDismissQueueMutationState();
            }}
            className={cx(
              "shrink-0 rounded-control border border-warning/40 bg-surface px-2.5 py-1 text-micro",
              "font-medium text-foreground hover:bg-surface-hover",
              FOCUS_RING,
            )}
          >
            {t("换个编号", "Use a new ID")}
          </button>
        </div>
      ),
    });
  } else if (queue.kind === "conflict_guard_mismatch") {
    conflictBanner(
      "q-conflict",
      queue.message,
      t("屏幕已变化，未送达（不会自动重试）", "The screen changed — not delivered (no auto-retry)"),
      "refreshed",
      props.onDismissQueueMutationState,
    );
  } else if (
    queue.kind === "conflict_state" ||
    queue.kind === "forbidden_readonly" ||
    queue.kind === "unauthorized" ||
    queue.kind === "failed"
  ) {
    items.push({
      key: "q-err",
      tone: queue.kind === "conflict_state" ? "warn" : "fail",
      dismiss: props.onDismissQueueMutationState,
      body: <span className="break-words">{queue.message}</span>,
    });
  } else if (queue.kind === "succeeded") {
    items.push({
      key: "q-ok",
      tone: "ok",
      role: "status",
      icon: okIcon,
      dismiss: props.onDismissQueueMutationState,
      className: "items-center",
      body: <span className="block truncate">{queue.message}</span>,
    });
  }
  return (
    <>
      {props.storageUnavailable && (
        <StorageUnavailableWarning
          locale={locale}
          dataAttr="data-draft-storage-warning"
          copyDataAttr="data-draft-copy"
          copyText={fullDraftText}
          className="mx-3.5 mt-2.5 px-3 py-2"
          message={t(
            "浏览器不允许本地存储或存储空间不足，草稿未持久化（刷新可能丢失）。",
            "Browser storage is blocked or full: draft is not persisted and may be lost on reload.",
          )}
        />
      )}
      {items.map((b) => (
        <div
          key={b.key}
          role={b.role ?? "alert"}
          title={b.title}
          className={cx(
            "mx-3.5 mt-2.5 flex items-start gap-2 rounded-control px-3 py-2 text-caption",
            TONE_CHIP[b.tone],
            b.className,
          )}
        >
          {b.icon}
          <div className="min-w-0 flex-1">{b.body}</div>
          {b.dismiss && (
            <button
              type="button"
              onClick={b.dismiss}
              className="shrink-0 rounded px-1.5 py-0.5 text-micro font-medium underline hover:opacity-80"
            >
              {b.dismissLabel ?? t("关闭", "Dismiss")}
            </button>
          )}
        </div>
      ))}
    </>
  );
}

function ComposerBody(props: AgentComposerPanelProps) {
  const { locale, isReadOnly, capabilities, textDraft, folds } = props;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const isWorking =
    !capabilities.terminalExited &&
    (props.activeSnapshot?.agent_status ?? props.selectedSummary?.agent_status) === "working";
  const outgoing = serializeBlocks(draftBlocks(textDraft, folds));
  const bytes = utf8ByteLength(outgoing);
  const overBytes = bytes > MAX_QUEUE_TEXT_BYTES;
  const emptyDraft = outgoing.trim().length === 0;
  const [stash, saveStash] = usePromptStash(
    props.stashStorageKey ?? PROMPT_STASH_STORAGE_KEY,
    props.onStorageUnavailable,
  );
  const [stashOpen, setStashOpen] = useState(false);
  const [expandedFold, setExpandedFold] = useState<string | null>(null);
  const forceInlineAtRef = useRef(-Infinity);
  const draftRef = useRef<HTMLTextAreaElement>(null);
  usePasteToFocusComposer(draftRef, !isReadOnly);
  const showByteCount = bytes >= MAX_QUEUE_TEXT_BYTES * 0.75 || overBytes;
  const sendDisabled = props.queueSubmitting || isReadOnly || emptyDraft || overBytes;
  const showStop = isWorking && emptyDraft && capabilities.canMutate;
  const primaryTrack = useRef(INITIAL_PRIMARY_TRACK);

  useLayoutEffect(() => {
    primaryTrack.current = releaseSendGuard(primaryTrack.current);
  }, [outgoing]);
  useLayoutEffect(() => {
    primaryTrack.current = trackPrimaryAction(
      primaryTrack.current,
      showStop ? "stop" : "send",
      isWorking,
      performance.now(),
    );
  }, [showStop, isWorking]);

  const placeholder = isReadOnly
    ? t("只读会话：不能发送指令", "Read-only session: cannot send commands")
    : capabilities.terminalExited
      ? t(
          "终端已退出：发送的消息将先排队，恢复后自动送达（Enter 发送，Shift+Enter 换行）",
          "Terminal exited: message will queue until resumed (Enter sends, Shift+Enter newline)",
        )
      : isWorking
        ? t(
            "代理运行中：Enter 排队适时送达，Ctrl/⌘+Enter 立即插话；直接点「中断」发送 Ctrl+C",
            "Agent working: Enter queues, Ctrl/⌘+Enter steers now; click Stop to send Ctrl+C",
          )
        : t(
            "给代理发消息：Enter 立即发送，Shift+Enter 换行 · Ctrl/⌘+Enter 发送",
            "Message agent: Enter sends now, Shift+Enter newline · Ctrl/⌘+Enter sends",
          );

  const composingRef = useRef(false);
  const compositionEndedAtRef = useRef(0);
  const restoreStash = (entry: PromptStashEntry) => {
    const { text, folds: restored } = splitBlocks(entry.blocks);
    props.onTextDraftChange(text);
    props.onFoldsChange(restored);
    saveStash(removeStash(stash, entry.id));
    setStashOpen(false);
  };

  const handleDraftKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    const native = e.nativeEvent;
    const composing =
      composingRef.current ||
      native.isComposing === true ||
      e.key === "Process" ||
      e.keyCode === 229 ||
      native.keyCode === 229 ||
      performance.now() - compositionEndedAtRef.current < 50;
    const intent = resolveComposerKey(
      {
        key: e.key,
        ctrlKey: e.ctrlKey,
        metaKey: e.metaKey,
        shiftKey: e.shiftKey,
        altKey: e.altKey,
        repeat: e.repeat,
        composing,
      },
      { busy: isWorking, draftEmpty: emptyDraft },
    );
    if (intent.kind === "none") return;
    if (intent.kind === "force_inline_paste") {
      forceInlineAtRef.current = performance.now();
      return;
    }
    e.preventDefault();
    if (intent.kind === "send") {
      if (!sendDisabled) props.onQueueDispatch(intent.route);
    } else if (intent.kind === "recall_queued") {
      props.onRecallQueued();
    } else if (intent.kind === "stash_push") {
      saveStash(
        pushStash(stash, {
          id: newId(),
          sessionScope: props.stashScope,
          blocks: draftBlocks(textDraft, folds),
          createdAtMs: Date.now(),
        }),
      );
      props.onTextDraftChange("");
      props.onFoldsChange([]);
    } else if (intent.kind === "stash_restore") {
      if (stash.length === 1) restoreStash(stash[0]);
      else setStashOpen(stash.length > 1);
    }
  };

  const handleDraftPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const forceInline = performance.now() - forceInlineAtRef.current < 1000;
    forceInlineAtRef.current = -Infinity;
    const decision = classifyPaste(e.clipboardData.getData("text/plain"), forceInline, newId());
    if (decision.kind === "inline") return;
    e.preventDefault();
    props.onFoldsChange([...folds, decision.block]);
  };

  return (
    <div className="space-y-2 px-3.5 py-3">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
        <textarea
          ref={draftRef}
          rows={2}
          value={textDraft}
          onChange={(e) => props.onTextDraftChange(e.target.value)}
          onKeyDown={handleDraftKeyDown}
          onCompositionStart={() => {
            composingRef.current = true;
          }}
          onCompositionEnd={() => {
            composingRef.current = false;
            compositionEndedAtRef.current = performance.now();
          }}
          onPaste={handleDraftPaste}
          disabled={isReadOnly}
          placeholder={placeholder}
          aria-label={t("给代理的指令", "Message for the agent")}
          className={cx(TEXTAREA, FOCUS_RING)}
        />
        <SendOrStopControl
          locale={locale}
          showPrimaryStop={showStop}
          showCompactStop={isWorking && !emptyDraft && capabilities.canMutate}
          stopBusy={props.actionSubmitting}
          onStop={props.onInterrupt}
          sendBusy={props.queueSubmitting}
          sendDisabled={sendDisabled}
          sendDataAttr
          sendTitle={overBytes ? t("指令超过字节上限", "Message exceeds the byte limit") : undefined}
          onSend={() => {
            if (!sendClickGuarded(primaryTrack.current, performance.now())) {
              props.onQueueDispatch({ kind: "default_auto" });
            }
          }}
        />
      </div>

      {folds.length > 0 && (
        <ul className="flex flex-wrap gap-1.5" aria-label={t("折叠的粘贴", "Folded pastes")}>
          {folds.map((fold) => (
            <li
              key={fold.id}
              data-folded-paste={fold.id}
              className="max-w-full rounded-control bg-surface-hover text-caption shadow-hairline"
            >
              <div className="flex items-center gap-1 pl-2">
                <button
                  type="button"
                  aria-expanded={expandedFold === fold.id}
                  onClick={() => setExpandedFold((c) => (c === fold.id ? null : fold.id))}
                  className={cx("min-w-0 truncate py-1 font-mono text-micro", FOCUS_RING)}
                >
                  {fold.label}
                </button>
                <button
                  type="button"
                  data-folded-paste-remove=""
                  aria-label={t("移除这段粘贴", "Remove this paste")}
                  onClick={() => props.onFoldsChange(folds.filter((f) => f.id !== fold.id))}
                  className={cx("rounded p-1 text-muted-foreground hover:text-foreground", FOCUS_RING)}
                >
                  <X size={12} aria-hidden="true" />
                </button>
              </div>
              {expandedFold === fold.id && (
                <pre className="max-h-40 overflow-auto whitespace-pre-wrap break-all border-t border-surface-border px-2 py-1 font-mono text-micro text-muted-foreground">
                  {fold.previewHead}
                  {fold.previewHead.length < fold.fullText.length ? "…" : ""}
                </pre>
              )}
            </li>
          ))}
        </ul>
      )}

      {stashOpen && stash.length > 0 && (
        <div
          role="dialog"
          aria-label={t("暂存的草稿", "Stashed drafts")}
          data-prompt-stash=""
          onKeyDown={(e) => {
            if (e.key === "Escape") setStashOpen(false);
          }}
          className="max-h-60 overflow-y-auto rounded-control border border-surface-border bg-surface p-1 shadow-card"
        >
          {stash.map((entry) => (
            <div
              key={entry.id}
              className="flex items-center gap-2 rounded-control px-2 py-1 text-caption hover:bg-surface-hover"
            >
              <button
                type="button"
                onClick={() => restoreStash(entry)}
                className={cx("min-w-0 flex-1 truncate text-left", FOCUS_RING)}
              >
                {serializeBlocks(entry.blocks).split("\n", 1)[0] || "…"}
              </button>
              <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">
                {formatBytes(utf8ByteLength(serializeBlocks(entry.blocks)))}
              </span>
              <button
                type="button"
                aria-label={t("删除这条暂存", "Delete this stashed draft")}
                onClick={() => saveStash(removeStash(stash, entry.id))}
                className={cx("shrink-0 rounded p-1 text-muted-foreground hover:text-foreground", FOCUS_RING)}
              >
                <X size={12} aria-hidden="true" />
              </button>
            </div>
          ))}
        </div>
      )}

      {(showByteCount || stash.length > 0) && (
        <div className="flex items-center justify-end gap-3">
          {stash.length > 0 && (
            <button
              type="button"
              data-prompt-stash-toggle=""
              aria-expanded={stashOpen}
              onClick={() => setStashOpen((v) => !v)}
              title={t("Ctrl/⌘+S 暂存或取回草稿", "Ctrl/⌘+S stashes or restores a draft")}
              className={cx("text-micro text-muted-foreground underline hover:text-foreground", FOCUS_RING)}
            >
              {t(`暂存 ${stash.length}`, `Stash ${stash.length}`)}
            </button>
          )}
          {showByteCount && (
            <span
              data-byte-count=""
              className={cx("tnum font-mono text-micro", overBytes ? "text-destructive" : "text-faint-foreground")}
            >
              {bytes}/{MAX_QUEUE_TEXT_BYTES} B
            </span>
          )}
        </div>
      )}
    </div>
  );
}
