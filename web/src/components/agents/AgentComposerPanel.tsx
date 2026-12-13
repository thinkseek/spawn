import {
  AlertTriangle,
  CheckCircle2,
  CloudOff,
  Lock,
  RotateCcw,
  Send,
  ShieldAlert,
  Square,
  Trash2,
  X,
} from "lucide-react";
import {
  useEffect,
  useLayoutEffect,
  useState,
  useRef,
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
import { usePasteToFocusComposer } from "../../hooks/usePasteToFocusComposer.ts";
import type { Locale } from "../../i18n.ts";
import { Card, CopyTextButton, FOCUS_RING, blockedDeliveryLabel, cx, tr } from "../ui";
import {
  formatActionOutcome,
  utf8ByteLength,
} from "./agentConsoleHelpers";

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
  /** The idempotency key the next dispatch leaves with. Never typed: the
   * view makes it; it rides along as a data attribute only. */
  queueKey: string;
  /** Replace the held key with a fresh one, after the server refused it. */
  onRegenerateQueueKey: () => void;
  textDraft: string;
  onTextDraftChange: (text: string) => void;
  actionSubmitting: boolean;
  queueSubmitting: boolean;
  /** Large pastes folded into chips; they leave after the typed text. */
  folds: readonly FoldedPaste[];
  onFoldsChange: (folds: FoldedPaste[]) => void;
  /** The session a stashed draft is noted against (display only). */
  stashScope: string | null;
  /** Storage key isolating Prompt Stash by identity and project. */
  stashStorageKey?: string;
  /** True when browser storage is blocked or full (draft kept in memory only). */
  storageUnavailable?: boolean;
  onStorageUnavailable?: () => void;
  /** Explicitly submitted messages waiting for reconnect/retry or blocked for text recovery. */
  pendingSubmissions?: readonly PendingAgentEntry[];
  onRetryPending?: () => void;
  onRecoverPending?: (entry: PendingAgentEntry) => void;
  onDiscardPending?: (key: string) => void;
  onQueueDispatch: (route: FollowUpRoute) => void;
  /** Alt+Up on an empty draft: edit the newest waiting queue item. */
  onRecallQueued: () => void;
  onInterrupt: () => void;
  /** The waiting queue, rendered at the foot of the workbench. */
  queue: ReactNode;
  /** The live interactive terminal is the input (or is connecting): keep
   * the outcome banners and the queue, drop the draft box and its buttons. */
  terminalFirst: boolean;
}

const PRIMARY_BUTTON =
  "inline-flex h-10 shrink-0 items-center justify-center gap-1.5 rounded-control bg-primary px-4 text-caption font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11 sm:min-w-[5.25rem]";
const STOP_PRIMARY_BUTTON =
  "inline-flex h-10 shrink-0 items-center justify-center gap-1.5 rounded-control border border-destructive/40 bg-fail-tint px-4 text-caption font-semibold text-destructive shadow-hairline transition-colors hover:bg-destructive/15 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11 sm:min-w-[5.25rem]";
const STOP_COMPACT_BUTTON =
  "inline-flex h-10 w-10 shrink-0 items-center justify-center rounded-control border border-destructive/40 bg-fail-tint text-destructive shadow-hairline transition-colors hover:bg-destructive/15 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11 pointer-coarse:w-11";
const TEXTAREA =
  "min-h-10 w-full resize-y rounded-control border border-surface-border bg-surface px-3 py-2 text-label leading-5 text-foreground placeholder:text-faint-foreground disabled:opacity-55 sm:min-w-0 sm:flex-1";

/** One streamlined workbench for the selected terminal: state-aware message
 * composer that auto-routes delivery mode (`auto` while live, `queue` when
 * exited) and unifies the single-click Interrupt/Stop action into the
 * primary button state when the agent is working. */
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
          <PendingSubmissionsStrip
            locale={locale}
            entries={pending}
            onDiscard={props.onDiscardPending}
          />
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
        // No draft box above it: the queue strip opens the card, unruled.
        props.terminalFirst && "[&>:first-child]:border-t-0",
      )}
      data-bound-guard={boundGuard}
      data-queue-key={props.queueKey}
    >
      <Banners {...props} />
      {props.terminalFirst ? null : <ComposerBody {...props} />}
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

const STASH_ROW =
  "flex items-center gap-2 rounded-control px-2 py-1 text-caption hover:bg-surface-hover";

function newId(): string {
  return `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

/** The Prompt Stash, persisted in browser storage scoped by identity & project. */
function usePromptStash(
  storageKey: string,
  onStorageUnavailable?: () => void,
): [PromptStashEntry[], (next: PromptStashEntry[]) => void] {
  const [stash, setStash] = useState(() =>
    parseStash(readStoredText(preferredDraftStorage(), storageKey)),
  );
  useEffect(() => {
    setStash(parseStash(readStoredText(preferredDraftStorage(), storageKey)));
  }, [storageKey]);
  const save = (next: PromptStashEntry[]) => {
    setStash(next);
    const ok = writeStoredJson(preferredDraftStorage(), storageKey, next);
    if (!ok) onStorageUnavailable?.();
  };
  return [stash, save];
}

function PendingSubmissionsStrip({
  locale,
  entries,
  onRetry,
  onRecover,
  onDiscard,
}: {
  locale: Locale;
  entries: readonly PendingAgentEntry[];
  onRetry?: () => void;
  onRecover?: (entry: PendingAgentEntry) => void;
  onDiscard?: (key: string) => void;
}) {
  return (
    <ul
      data-pending-outbox=""
      aria-label={tr(locale, "待发送消息", "Pending submitted messages")}
      className="mx-3.5 mb-2.5 space-y-1.5 text-caption"
    >
      {entries.map((entry) => {
        const blocked = entry.state.kind !== "pending";
        const statusLabel =
          entry.state.kind === "pending"
            ? tr(locale, "离线待发送", "Offline, will retry")
            : blockedDeliveryLabel(locale, entry.state.kind);
        const detail =
          entry.state.kind === "pending"
            ? entry.lastError
              ? tr(locale, `已尝试 ${entry.attempts} 次`, `tried ${entry.attempts}×`)
              : null
            : entry.state.reason;
        return (
          <li
            key={entry.key}
            data-pending-entry={entry.key}
            data-pending-state={entry.state.kind}
            className={cx(
              "flex flex-wrap items-center gap-2 rounded-control px-2.5 py-1.5 shadow-hairline",
              blocked ? "bg-fail-tint text-destructive" : "bg-wait-tint text-warning",
            )}
          >
            {blocked ? (
              <ShieldAlert size={13} className="shrink-0" aria-hidden="true" />
            ) : (
              <CloudOff size={13} className="shrink-0" aria-hidden="true" />
            )}
            <span className="shrink-0 font-semibold">{statusLabel}</span>
            <span className="min-w-0 flex-1 truncate text-foreground" title={entry.text}>
              {entry.text.replace(/\s+/g, " ")}
            </span>
            {detail && (
              <span className="basis-full text-micro text-muted-foreground sm:basis-auto" title={detail}>
                {detail}
              </span>
            )}
            <span className="ml-auto flex shrink-0 items-center gap-1">
              {entry.state.kind === "pending" && onRetry && (
                <button
                  type="button"
                  data-pending-retry={entry.key}
                  onClick={onRetry}
                  className={cx(
                    "inline-flex items-center gap-1 rounded-control bg-surface px-2 py-0.5 text-micro font-medium text-foreground shadow-hairline hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  {tr(locale, "立即重试", "Retry")}
                </button>
              )}
              {onRecover && (
                <button
                  type="button"
                  data-pending-recover={entry.key}
                  onClick={() => onRecover(entry)}
                  className={cx(
                    "inline-flex items-center gap-1 rounded-control bg-surface px-2 py-0.5 text-micro font-medium text-foreground shadow-hairline hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  <RotateCcw size={11} aria-hidden="true" />
                  {tr(locale, "找回原文", "Recover text")}
                </button>
              )}
              <CopyTextButton
                locale={locale}
                text={entry.text}
                label={tr(locale, "复制", "Copy")}
                dataAttr="data-pending-copy"
              />
              {onDiscard && (
                <button
                  type="button"
                  data-pending-discard={entry.key}
                  onClick={() => onDiscard(entry.key)}
                  aria-label={tr(locale, "丢弃", "Discard")}
                  className={cx(
                    "inline-flex items-center gap-0.5 rounded-control px-1.5 py-0.5 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                    FOCUS_RING,
                  )}
                >
                  <Trash2 size={11} aria-hidden="true" />
                  {tr(locale, "丢弃", "Discard")}
                </button>
              )}
            </span>
          </li>
        );
      })}
    </ul>
  );
}

function ByteCount({ text }: { text: string }) {
  const bytes = utf8ByteLength(text);
  const overBytes = bytes > MAX_QUEUE_TEXT_BYTES;
  if (bytes < MAX_QUEUE_TEXT_BYTES * 0.75 && !overBytes) return null;
  return (
    <span
      data-byte-count=""
      className={cx("tnum font-mono text-micro", overBytes ? "text-destructive" : "text-faint-foreground")}
    >
      {bytes}/{MAX_QUEUE_TEXT_BYTES} B
    </span>
  );
}

function Dismiss({ locale, onClick, label }: { locale: Locale; onClick: () => void; label?: string }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="shrink-0 rounded px-1.5 py-0.5 text-micro font-medium underline hover:opacity-80"
    >
      {label ?? tr(locale, "关闭", "Dismiss")}
    </button>
  );
}

const BANNER = "mx-3.5 mt-2.5 flex items-start gap-2 rounded-control px-3 py-2 text-caption";

/** What the last action or queue request came to, and why something is not
 * sent right now. Each in plain words; the raw server text stays in a title. */
function Banners({
  locale,
  capabilities,
  visibleActionState: action,
  onDismissActionState,
  visibleQueueMutationState: queue,
  onDismissQueueMutationState,
  onRegenerateQueueKey,
  storageUnavailable,
  textDraft,
  folds,
}: AgentComposerPanelProps) {
  const fullDraftText = serializeBlocks(draftBlocks(textDraft, folds));
  const refreshNote = (phase: ConflictRefreshPhase) =>
    phase === "refreshing"
      ? tr(locale, "正在刷新最新屏幕…", "Refreshing the screen…")
      : phase === "refreshed"
        ? tr(locale, "已自动刷新到最新屏幕，请确认后重新发送。", "The screen was refreshed; check it and send again.")
        : tr(locale, "自动刷新失败，请点击「刷新」后重新发送。", "Refreshing failed; click Refresh, then send again.");
  return (
    <>
      {storageUnavailable && (
        <div
          role="alert"
          data-draft-storage-warning=""
          className={cx(BANNER, "flex-wrap items-center bg-wait-tint text-warning")}
        >
          <AlertTriangle size={14} className="mt-0.5 shrink-0" />
          <p className="min-w-0 flex-1">
            {tr(
              locale,
              "浏览器不允许本地存储或存储空间不足，草稿未持久化（刷新可能丢失）。",
              "Browser storage is blocked or full: draft is not persisted and may be lost on reload.",
            )}
          </p>
          {fullDraftText.trim().length > 0 && (
            <CopyTextButton
              locale={locale}
              text={fullDraftText}
              label={tr(locale, "复制草稿", "Copy draft")}
              dataAttr="data-draft-copy"
            />
          )}
        </div>
      )}
      {/* On show exactly while the guard is stale: the first snapshot fetched
          after the action takes it away, no dismissal needed. */}
      {!capabilities.guarded.allowed && capabilities.guarded.reason === "stale_after_action" && (
        <div role="alert" className={cx(BANNER, "bg-wait-tint text-warning")}>
          <AlertTriangle size={14} className="mt-0.5 shrink-0" />
          <p>{capabilities.guarded.message}</p>
        </div>
      )}

      {action.kind === "conflict_guard_mismatch" && (
        <div role="alert" className={cx(BANNER, "bg-wait-tint text-warning")} title={action.message}>
          <AlertTriangle size={14} className="mt-0.5 shrink-0" />
          <div className="min-w-0 flex-1">
            <div className="font-semibold">
              {tr(locale, "屏幕已变化，未发送（不会自动重试）", "The screen changed — nothing was sent (no auto-retry)")}
            </div>
            <p>{refreshNote(action.refreshPhase)}</p>
          </div>
          <Dismiss locale={locale} onClick={onDismissActionState} label={tr(locale, "知道了", "OK")} />
        </div>
      )}

      {(action.kind === "blocked_unobservable_selection" || action.kind === "failed") && (
        <div
          role="alert"
          className={cx(
            BANNER,
            action.kind === "failed" ? "bg-fail-tint text-destructive" : "bg-wait-tint text-warning",
          )}
        >
          <p className="min-w-0 flex-1 break-words">{action.message}</p>
        </div>
      )}

      {action.kind === "forbidden_readonly" && (
        <div role="alert" className={cx(BANNER, "bg-fail-tint text-destructive")}>
          <ShieldAlert size={14} className="mt-0.5 shrink-0" />
          <p>{action.message}</p>
        </div>
      )}

      {action.kind === "succeeded" && (
        <div role="status" className={cx(BANNER, "items-center bg-ok-tint text-success")}>
          <CheckCircle2 size={14} className="shrink-0" />
          <span>{formatActionOutcome(action.outcome, locale)}</span>
        </div>
      )}

      {queue.kind === "conflict_idempotency" && (
        <div role="alert" className={cx(BANNER, "flex-wrap bg-wait-tint text-warning")} title={queue.message}>
          <AlertTriangle size={14} className="mt-0.5 shrink-0" />
          <p className="min-w-0 flex-1">
            {tr(
              locale,
              "这条指令的投递编号已被另一条占用，未发送，也不会自动重试。",
              "This message's delivery ID is already taken by another one: nothing was sent, and nothing is retried.",
            )}
          </p>
          <button
            type="button"
            onClick={() => {
              onRegenerateQueueKey();
              onDismissQueueMutationState();
            }}
            className={cx(
              "shrink-0 rounded-control border border-warning/40 bg-surface px-2.5 py-1 text-micro font-medium text-foreground hover:bg-surface-hover",
              FOCUS_RING,
            )}
          >
            {tr(locale, "换个编号", "Use a new ID")}
          </button>
          <Dismiss locale={locale} onClick={onDismissQueueMutationState} />
        </div>
      )}

      {queue.kind === "conflict_guard_mismatch" && (
        <div role="alert" className={cx(BANNER, "bg-wait-tint text-warning")} title={queue.message}>
          <AlertTriangle size={14} className="mt-0.5 shrink-0" />
          <div className="min-w-0 flex-1">
            <div className="font-semibold">
              {tr(locale, "屏幕已变化，未送达（不会自动重试）", "The screen changed — not delivered (no auto-retry)")}
            </div>
            <p>{refreshNote("refreshed")}</p>
          </div>
          <Dismiss locale={locale} onClick={onDismissQueueMutationState} label={tr(locale, "知道了", "OK")} />
        </div>
      )}

      {(queue.kind === "conflict_state" ||
        queue.kind === "forbidden_readonly" ||
        queue.kind === "unauthorized" ||
        queue.kind === "failed") && (
        <div
          role="alert"
          className={cx(
            BANNER,
            "justify-between",
            queue.kind === "conflict_state" ? "bg-wait-tint text-warning" : "bg-fail-tint text-destructive",
          )}
        >
          <span className="min-w-0 break-words">{queue.message}</span>
          <Dismiss locale={locale} onClick={onDismissQueueMutationState} />
        </div>
      )}

      {queue.kind === "succeeded" && (
        <div role="status" className={cx(BANNER, "items-center justify-between bg-ok-tint text-success")}>
          <span className="flex min-w-0 items-center gap-2">
            <CheckCircle2 size={14} className="shrink-0" />
            <span className="truncate">{queue.message}</span>
          </span>
          <Dismiss locale={locale} onClick={onDismissQueueMutationState} />
        </div>
      )}
    </>
  );
}

/** Unified composer body: state-aware draft + Send/Stop action button + conditional byte counter. */
function ComposerBody(props: AgentComposerPanelProps) {
  const {
    locale,
    isReadOnly,
    selectedSummary,
    activeSnapshot,
    capabilities,
    textDraft,
    onTextDraftChange,
    folds,
    onFoldsChange,
    stashScope,
    actionSubmitting,
    queueSubmitting,
    onQueueDispatch,
    onRecallQueued,
    onInterrupt,
  } = props;

  const isWorking =
    !capabilities.terminalExited &&
    (activeSnapshot?.agent_status ?? selectedSummary?.agent_status) === "working";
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

  const sendDisabled = queueSubmitting || isReadOnly || emptyDraft || overBytes;
  // The primary button flips Stop → Send when an interrupt lands; Send
  // ignores clicks for a moment after, so a double-tap on Stop never sends.
  const showStop = isWorking && emptyDraft && capabilities.canMutate;
  const primaryTrack = useRef(INITIAL_PRIMARY_TRACK);
  useLayoutEffect(() => {
    primaryTrack.current = releaseSendGuard(primaryTrack.current);
  }, [outgoing]);
  useLayoutEffect(() => {
    const role = showStop ? "stop" : "send";
    primaryTrack.current = trackPrimaryAction(primaryTrack.current, role, isWorking, performance.now());
  }, [showStop, isWorking]);
  const sendTitle = overBytes
    ? tr(locale, "指令超过字节上限", "Message exceeds the byte limit")
    : undefined;

  const placeholder = isReadOnly
    ? tr(locale, "只读会话：不能发送指令", "Read-only session: cannot send commands")
    : capabilities.terminalExited
      ? tr(
          locale,
          "终端已退出：发送的消息将先排队，恢复后自动送达（Enter 发送，Shift+Enter 换行）",
          "Terminal exited: message will queue until resumed (Enter sends, Shift+Enter newline)",
        )
      : isWorking
        ? tr(
            locale,
            "代理运行中：Enter 排队适时送达，Ctrl/⌘+Enter 立即插话；直接点「中断」发送 Ctrl+C",
            "Agent working: Enter queues, Ctrl/⌘+Enter steers now; click Stop to send Ctrl+C",
          )
        : tr(
            locale,
            "给代理发消息：Enter 立即发送，Shift+Enter 换行 · Ctrl/⌘+Enter 发送",
            "Message agent: Enter sends now, Shift+Enter newline · Ctrl/⌘+Enter sends",
          );

  // IME composition tracking for the draft textarea. `compositionend` is
  // followed by a short window in which the confirming Enter can still arrive
  // as a plain keydown on some platforms; that Enter commits the candidate
  // and must neither send nor be swallowed.
  const composingRef = useRef(false);
  const compositionEndedAtRef = useRef(0);
  const handleDraftCompositionStart = () => {
    composingRef.current = true;
  };
  const handleDraftCompositionEnd = () => {
    composingRef.current = false;
    compositionEndedAtRef.current = performance.now();
  };

  const handleDraftKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    const native = e.nativeEvent;
    const imeCommitInFlight =
      composingRef.current ||
      native.isComposing === true ||
      e.key === "Process" ||
      e.keyCode === 229 ||
      native.keyCode === 229 ||
      performance.now() - compositionEndedAtRef.current < 50;
    // During IME composition Enter commits the candidate; no shortcut fires
    // and nothing is prevented (the IME owns the key).
    const intent = resolveComposerKey(
      {
        key: e.key,
        ctrlKey: e.ctrlKey,
        metaKey: e.metaKey,
        shiftKey: e.shiftKey,
        altKey: e.altKey,
        repeat: e.repeat,
        composing: imeCommitInFlight,
      },
      { busy: isWorking, draftEmpty: emptyDraft },
    );
    switch (intent.kind) {
      case "none":
        return;
      case "force_inline_paste":
        // The browser pastes; the paste that follows stays inline.
        forceInlineAtRef.current = performance.now();
        return;
    }
    // The key is ours: suppress the textarea's own handling FIRST, even when
    // the action cannot run (a held key, a disabled send), so it never
    // inserts a newline or opens the browser's save dialog.
    e.preventDefault();
    switch (intent.kind) {
      case "swallow":
        return;
      case "send":
        if (!sendDisabled) onQueueDispatch(intent.route);
        return;
      case "recall_queued":
        onRecallQueued();
        return;
      case "stash_push":
        saveStash(
          pushStash(stash, {
            id: newId(),
            sessionScope: stashScope,
            blocks: draftBlocks(textDraft, folds),
            createdAtMs: Date.now(),
          }),
        );
        onTextDraftChange("");
        onFoldsChange([]);
        return;
      case "stash_restore":
        if (stash.length === 1) restoreStash(stash[0]);
        else setStashOpen(stash.length > 1);
        return;
    }
  };

  const restoreStash = (entry: PromptStashEntry) => {
    const { text, folds: restored } = splitBlocks(entry.blocks);
    onTextDraftChange(text);
    onFoldsChange(restored);
    saveStash(removeStash(stash, entry.id));
    setStashOpen(false);
  };

  const handleDraftPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    const forceInline = performance.now() - forceInlineAtRef.current < 1000;
    forceInlineAtRef.current = -Infinity;
    const decision = classifyPaste(e.clipboardData.getData("text/plain"), forceInline, newId());
    if (decision.kind === "inline") return;
    e.preventDefault();
    onFoldsChange([...folds, decision.block]);
  };

  return (
    <div className="space-y-2 px-3.5 py-3">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
        <textarea
          ref={draftRef}
          rows={2}
          value={textDraft}
          onChange={(e) => onTextDraftChange(e.target.value)}
          onKeyDown={handleDraftKeyDown}
          onCompositionStart={handleDraftCompositionStart}
          onCompositionEnd={handleDraftCompositionEnd}
          onPaste={handleDraftPaste}
          disabled={isReadOnly}
          placeholder={placeholder}
          aria-label={tr(locale, "给代理的指令", "Message for the agent")}
          className={cx(TEXTAREA, FOCUS_RING)}
        />
        {showStop ? (
          <button
            type="button"
            data-composer-stop="true"
            disabled={actionSubmitting}
            onClick={onInterrupt}
            title={tr(locale, "向终端发送 Ctrl+C 中断当前执行", "Send Ctrl+C to interrupt current execution")}
            className={cx(STOP_PRIMARY_BUTTON, FOCUS_RING)}
          >
            <Square size={13} aria-hidden="true" className="fill-current" />
            {actionSubmitting
              ? tr(locale, "中断中…", "Stopping…")
              : tr(locale, "中断", "Stop")}
          </button>
        ) : (
          <div className="flex shrink-0 items-center gap-1.5">
            <button
              type="button"
              data-composer-send="true"
              disabled={sendDisabled}
              onClick={() => {
                if (!sendClickGuarded(primaryTrack.current, performance.now())) {
                  onQueueDispatch({ kind: "default_auto" });
                }
              }}
              title={sendTitle}
              className={cx(PRIMARY_BUTTON, FOCUS_RING)}
            >
              <Send size={13} aria-hidden="true" />
              {queueSubmitting
                ? tr(locale, "发送中…", "Sending…")
                : tr(locale, "发送", "Send")}
            </button>
            {isWorking && !emptyDraft && capabilities.canMutate && (
              <button
                type="button"
                data-composer-stop="true"
                disabled={actionSubmitting}
                onClick={onInterrupt}
                aria-label={tr(locale, "中断当前执行", "Stop current execution")}
                title={tr(locale, "向终端发送 Ctrl+C 中断当前执行", "Send Ctrl+C to interrupt current execution")}
                className={cx(STOP_COMPACT_BUTTON, FOCUS_RING)}
              >
                <Square size={13} aria-hidden="true" className="fill-current" />
              </button>
            )}
          </div>
        )}
      </div>

      {folds.length > 0 && (
        <ul className="flex flex-wrap gap-1.5" aria-label={tr(locale, "折叠的粘贴", "Folded pastes")}>
          {folds.map((fold) => (
            <li key={fold.id} data-folded-paste={fold.id} className="max-w-full rounded-control bg-surface-hover text-caption shadow-hairline">
              <div className="flex items-center gap-1 pl-2">
                <button
                  type="button"
                  aria-expanded={expandedFold === fold.id}
                  onClick={() => setExpandedFold((curr) => (curr === fold.id ? null : fold.id))}
                  className={cx("min-w-0 truncate py-1 font-mono text-micro", FOCUS_RING)}
                >
                  {fold.label}
                </button>
                <button
                  type="button"
                  data-folded-paste-remove=""
                  aria-label={tr(locale, "移除这段粘贴", "Remove this paste")}
                  onClick={() => onFoldsChange(folds.filter((f) => f.id !== fold.id))}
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
          aria-label={tr(locale, "暂存的草稿", "Stashed drafts")}
          data-prompt-stash=""
          onKeyDown={(e) => {
            if (e.key === "Escape") setStashOpen(false);
          }}
          className="max-h-60 overflow-y-auto rounded-control border border-surface-border bg-surface p-1 shadow-card"
        >
          {stash.map((entry) => (
            <div key={entry.id} className={STASH_ROW}>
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
                aria-label={tr(locale, "删除这条暂存", "Delete this stashed draft")}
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
              title={tr(locale, "Ctrl/⌘+S 暂存或取回草稿", "Ctrl/⌘+S stashes or restores a draft")}
              className={cx("text-micro text-muted-foreground underline hover:text-foreground", FOCUS_RING)}
            >
              {tr(locale, `暂存 ${stash.length}`, `Stash ${stash.length}`)}
            </button>
          )}
          {showByteCount && <ByteCount text={outgoing} />}
        </div>
      )}
    </div>
  );
}
