import {
  AlertTriangle,
  CheckCircle2,
  Lock,
  Send,
  ShieldAlert,
  Square,
} from "lucide-react";
import { useRef, type KeyboardEvent, type ReactNode } from "react";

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
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, cx, tr } from "../ui";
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
  onQueueDispatch: () => void;
  onInterrupt: () => void;
  /** The waiting queue, rendered at the foot of the workbench. */
  queue: ReactNode;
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
      className="min-w-0 overflow-hidden rounded-card bg-surface shadow-card"
      data-bound-guard={boundGuard}
      data-queue-key={props.queueKey}
    >
      <Banners {...props} />
      <ComposerBody {...props} />
      {props.queue}
    </section>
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
}: AgentComposerPanelProps) {
  const refreshNote = (phase: ConflictRefreshPhase) =>
    phase === "refreshing"
      ? tr(locale, "正在刷新最新屏幕…", "Refreshing the screen…")
      : phase === "refreshed"
        ? tr(locale, "已自动刷新到最新屏幕，请确认后重新发送。", "The screen was refreshed; check it and send again.")
        : tr(locale, "自动刷新失败，请点击「刷新」后重新发送。", "Refreshing failed; click Refresh, then send again.");
  return (
    <>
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
    actionSubmitting,
    queueSubmitting,
    onQueueDispatch,
    onInterrupt,
  } = props;

  const isWorking =
    !capabilities.terminalExited &&
    (activeSnapshot?.agent_status ?? selectedSummary?.agent_status) === "working";
  const bytes = utf8ByteLength(textDraft);
  const overBytes = bytes > MAX_QUEUE_TEXT_BYTES;
  const emptyDraft = textDraft.trim().length === 0;
  const showByteCount = bytes >= MAX_QUEUE_TEXT_BYTES * 0.75 || overBytes;

  const sendDisabled = queueSubmitting || isReadOnly || emptyDraft || overBytes;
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
            "代理运行中：输入消息将自动排队或适时送达；直接点「中断」发送 Ctrl+C",
            "Agent working: messages queue or deliver automatically; click Stop to send Ctrl+C",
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
    // During IME composition Enter commits the candidate; never submit and
    // never preventDefault (the IME owns the key).
    if (imeCommitInFlight) return;
    if (e.key !== "Enter") return;
    // Shift+Enter keeps the native newline. Ctrl/Cmd+Enter also sends.
    if (e.shiftKey && !(e.ctrlKey || e.metaKey)) return;
    // Plain/Ctrl+Enter is ours: suppress the textarea's newline insertion
    // FIRST, even when the send cannot run (a held key repeats or the send is
    // disabled), so a held/disabled Enter never inserts a newline or bumps
    // the draft store.
    e.preventDefault();
    if (e.repeat || sendDisabled) return;
    onQueueDispatch();
  };

  return (
    <div className="space-y-2 px-3.5 py-3">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
        <textarea
          rows={2}
          value={textDraft}
          onChange={(e) => onTextDraftChange(e.target.value)}
          onKeyDown={handleDraftKeyDown}
          onCompositionStart={handleDraftCompositionStart}
          onCompositionEnd={handleDraftCompositionEnd}
          disabled={isReadOnly}
          placeholder={placeholder}
          aria-label={tr(locale, "给代理的指令", "Message for the agent")}
          className={cx(TEXTAREA, FOCUS_RING)}
        />
        {isWorking && emptyDraft && capabilities.canMutate ? (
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
              onClick={onQueueDispatch}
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

      {showByteCount && (
        <div className="flex justify-end">
          <ByteCount text={textDraft} />
        </div>
      )}
    </div>
  );
}
