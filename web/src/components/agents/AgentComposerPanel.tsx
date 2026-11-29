import {
  AlertTriangle,
  CheckCircle2,
  ChevronDown,
  CornerDownLeft,
  Keyboard,
  ListOrdered,
  Lock,
  OctagonX,
  Send,
  ShieldAlert,
} from "lucide-react";
import { useState, type ReactNode } from "react";

import {
  isValidScreenGuard,
  MAX_QUEUE_TEXT_BYTES,
  type ActionCapabilities,
  type ActionSubmissionState,
  type AgentQueueMode,
  type ConflictRefreshPhase,
  type QueueMutationState,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, cx, tr } from "../ui";
import {
  formatActionOutcome,
  QUEUE_MODES,
  QUICK_CHORDS,
  queueModeLabel,
  utf8ByteLength,
  type WorkbenchMode,
} from "./agentConsoleHelpers";

export interface AgentComposerPanelProps {
  locale: Locale;
  isReadOnly: boolean;
  activeSnapshot: TuiSnapshot | null;
  capabilities: ActionCapabilities;
  visibleActionState: ActionSubmissionState;
  onDismissActionState: () => void;
  visibleQueueMutationState: QueueMutationState;
  onDismissQueueMutationState: () => void;
  mode: WorkbenchMode;
  onModeChange: (mode: WorkbenchMode) => void;
  queueMode: AgentQueueMode;
  onQueueModeChange: (mode: AgentQueueMode) => void;
  /** Deliver only while the screen is still the one on show. */
  screenCheck: boolean;
  onScreenCheckChange: (on: boolean) => void;
  /** The idempotency key the next dispatch leaves with. Never typed: the
   * view makes it; it rides along as a data attribute only. */
  queueKey: string;
  /** Replace the held key with a fresh one, after the server refused it. */
  onRegenerateQueueKey: () => void;
  textDraft: string;
  onTextDraftChange: (text: string) => void;
  chordInput: string;
  onChordInputChange: (val: string) => void;
  interruptConfirming: boolean;
  onCancelInterruptConfirm: () => void;
  actionSubmitting: boolean;
  queueSubmitting: boolean;
  onQueueDispatch: () => void;
  onSendText: () => void;
  onSendQuickChords: (keys: string[]) => void;
  onSendCustomChords: () => void;
  onInterrupt: () => void;
  /** The waiting queue, rendered at the foot of the workbench. */
  queue: ReactNode;
}

const PRIMARY_BUTTON =
  "inline-flex h-10 shrink-0 items-center justify-center gap-1.5 rounded-control bg-primary px-4 text-caption font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11";
const SEGMENT =
  "inline-flex h-8 items-center gap-1.5 rounded-control px-3 text-caption transition-colors disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-10";
const TEXTAREA =
  "min-h-11 w-full resize-y rounded-control border border-surface-border bg-surface px-3 py-2 text-label text-foreground placeholder:text-faint-foreground disabled:opacity-55";

/** One input workbench for the selected terminal: queue a message or send it
 * straight to the terminal, interrupt it, and see what is waiting. */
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
      <WorkbenchHeader {...props} />
      <Banners {...props} />
      {props.mode === "queue" ? <QueueInput {...props} /> : <DirectInput {...props} />}
      {props.queue}
    </section>
  );
}

function WorkbenchHeader({
  locale,
  capabilities,
  mode,
  onModeChange,
  interruptConfirming,
  onCancelInterruptConfirm,
  actionSubmitting,
  onInterrupt,
}: AgentComposerPanelProps) {
  const directUnavailable = capabilities.terminalExited;
  return (
    <div className="flex flex-wrap items-center justify-between gap-2 border-b border-surface-border px-3.5 py-2">
      <div
        className="inline-flex items-center gap-0.5 rounded-control bg-inset p-0.5"
        role="tablist"
        aria-label={tr(locale, "发送方式", "How to send")}
      >
        <button
          type="button"
          role="tab"
          aria-selected={mode === "queue"}
          onClick={() => onModeChange("queue")}
          className={cx(
            SEGMENT,
            mode === "queue"
              ? "bg-surface font-semibold text-foreground shadow-hairline"
              : "text-muted-foreground hover:text-foreground",
            FOCUS_RING,
          )}
        >
          <ListOrdered size={12} />
          {tr(locale, "排队发送", "Queue")}
        </button>
        <button
          type="button"
          role="tab"
          aria-selected={mode === "direct"}
          disabled={directUnavailable}
          onClick={() => onModeChange("direct")}
          title={
            directUnavailable
              ? tr(locale, "终端已退出：只能排队", "The terminal exited: queue only")
              : tr(locale, "把文本和按键直接发给终端", "Send text and keys straight to the terminal")
          }
          className={cx(
            SEGMENT,
            mode === "direct"
              ? "bg-surface font-semibold text-foreground shadow-hairline"
              : "text-muted-foreground hover:text-foreground",
            FOCUS_RING,
          )}
        >
          <Keyboard size={12} />
          {tr(locale, "直接发送", "Direct")}
        </button>
      </div>

      <div className="flex items-center gap-1.5">
        {interruptConfirming && (
          <span className="hidden text-micro text-destructive sm:inline">
            {tr(locale, "再点一次确认中断", "Click again to interrupt")}
          </span>
        )}
        <button
          type="button"
          disabled={actionSubmitting || !capabilities.canMutate || capabilities.terminalExited}
          onClick={onInterrupt}
          onBlur={onCancelInterruptConfirm}
          onKeyDown={(e) => {
            if (e.key === "Escape") onCancelInterruptConfirm();
          }}
          aria-pressed={interruptConfirming}
          className={cx(
            "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-control px-3 text-caption font-semibold shadow-hairline transition-colors disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-10",
            interruptConfirming
              ? "bg-fail-tint text-destructive ring-1 ring-destructive/50"
              : "bg-inset text-destructive hover:bg-fail-tint",
            FOCUS_RING,
          )}
          title={tr(
            locale,
            "向终端发送 Ctrl+C；需再点一次确认",
            "Send Ctrl+C to the terminal; click again to confirm",
          )}
        >
          <OctagonX size={13} />
          {interruptConfirming ? tr(locale, "确认中断", "Confirm") : tr(locale, "中断", "Interrupt")}
        </button>
      </div>
    </div>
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
  mode,
  visibleActionState: action,
  onDismissActionState,
  visibleQueueMutationState: queue,
  onDismissQueueMutationState,
  onRegenerateQueueKey,
  activeSnapshot,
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

      {mode === "direct" && activeSnapshot?.fidelity.fidelity === "plain_text_only" && (
        <div role="status" className={cx(BANNER, "bg-wait-tint text-warning")}>
          <AlertTriangle size={14} className="mt-0.5 shrink-0" />
          <p>
            {tr(
              locale,
              "纯文本画面看不到选中项：需要画面校验的按键已停用，文本仍可发送。",
              "A plain-text screen cannot show the selection: checked keys are off; text can still be sent.",
            )}
          </p>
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

/** Why nothing guarded can be sent now, or null while it can. */
function guardWithheldMessage(capabilities: ActionCapabilities): string | null {
  return capabilities.guarded.allowed ? null : capabilities.guarded.message;
}

function ByteCount({ text }: { text: string }) {
  const bytes = utf8ByteLength(text);
  if (bytes < MAX_QUEUE_TEXT_BYTES * 0.8) return null;
  return (
    <span className={cx("tnum font-mono text-micro", bytes > MAX_QUEUE_TEXT_BYTES ? "text-destructive" : "text-faint-foreground")}>
      {bytes}/{MAX_QUEUE_TEXT_BYTES} B
    </span>
  );
}

function QueueInput({
  locale,
  capabilities,
  queueMode,
  onQueueModeChange,
  screenCheck,
  onScreenCheckChange,
  textDraft,
  onTextDraftChange,
  queueSubmitting,
  onQueueDispatch,
}: AgentComposerPanelProps) {
  const exitedLocked = capabilities.terminalExited && queueMode !== "queue";
  const withheld = guardWithheldMessage(capabilities);
  const guardWithheld = screenCheck && withheld !== null;
  return (
    <div className="space-y-2 px-3.5 py-3">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
        <textarea
          rows={2}
          value={textDraft}
          onChange={(e) => onTextDraftChange(e.target.value)}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && !queueSubmitting) {
              e.preventDefault();
              onQueueDispatch();
            }
          }}
          disabled={exitedLocked}
          placeholder={
            queueMode === "interrupt"
              ? tr(locale, "中断后要发送的指令（可留空）· Ctrl/⌘+Enter", "Message after the interrupt (optional) · Ctrl/⌘+Enter")
              : tr(locale, "给代理的指令 · Ctrl/⌘+Enter 发送", "Message for the agent · Ctrl/⌘+Enter to send")
          }
          aria-label={tr(locale, "队列指令文本", "Queue message")}
          className={cx(TEXTAREA, FOCUS_RING)}
        />
        <button
          type="button"
          disabled={
            queueSubmitting ||
            exitedLocked ||
            (queueMode !== "interrupt" && textDraft.length === 0) ||
            utf8ByteLength(textDraft) > MAX_QUEUE_TEXT_BYTES ||
            guardWithheld
          }
          onClick={onQueueDispatch}
          title={guardWithheld ? (withheld ?? undefined) : undefined}
          className={cx(PRIMARY_BUTTON, FOCUS_RING)}
        >
          <Send size={13} />
          {queueSubmitting ? tr(locale, "发送中…", "Sending…") : tr(locale, "发送", "Send")}
        </button>
      </div>

      <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
        <div
          className="inline-flex flex-wrap items-center gap-1"
          role="radiogroup"
          aria-label={tr(locale, "送达方式", "Delivery")}
        >
          {QUEUE_MODES.map((mode) => {
            const meta = queueModeLabel(mode, locale);
            const disabled = capabilities.terminalExited && mode !== "queue";
            const active = queueMode === mode;
            return (
              <button
                key={mode}
                type="button"
                role="radio"
                aria-checked={active}
                disabled={disabled}
                onClick={() => onQueueModeChange(mode)}
                title={
                  disabled
                    ? tr(locale, "终端已退出：只能排队", "The terminal exited: queue only")
                    : meta.hint
                }
                className={cx(
                  "inline-flex h-7 items-center rounded-full px-2.5 text-micro transition-colors disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-10",
                  active
                    ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                    : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                {meta.label}
              </button>
            );
          })}
        </div>
        {queueMode !== "queue" && (
          <button
            type="button"
            role="switch"
            aria-checked={screenCheck}
            disabled={!screenCheck && !capabilities.guarded.allowed}
            onClick={() => onScreenCheckChange(!screenCheck)}
            title={
              withheld !== null
                ? withheld
                : tr(
                    locale,
                    "开启后，只有屏幕仍是当前这一版时才送达；变了就不送并提示",
                    "When on, delivery happens only while the screen is still this one; otherwise nothing is sent",
                  )
            }
            className={cx(
              "inline-flex h-7 items-center gap-1.5 rounded-full px-2 text-micro text-muted-foreground transition-colors hover:text-foreground disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-10",
              FOCUS_RING,
            )}
          >
            <span
              aria-hidden="true"
              className={cx(
                "relative inline-block h-3.5 w-6 rounded-full transition-colors",
                screenCheck ? "bg-primary" : "bg-surface-border",
              )}
            >
              <span
                className={cx(
                  "absolute top-0.5 h-2.5 w-2.5 rounded-full bg-white shadow transition-[left]",
                  screenCheck ? "left-3" : "left-0.5",
                )}
              />
            </span>
            {tr(locale, "仅画面未变时送达", "Only if screen unchanged")}
          </button>
        )}
        <span className="ml-auto">
          <ByteCount text={textDraft} />
        </span>
      </div>
    </div>
  );
}

function DirectInput({
  locale,
  capabilities,
  activeSnapshot,
  textDraft,
  onTextDraftChange,
  chordInput,
  onChordInputChange,
  actionSubmitting,
  onSendText,
  onSendQuickChords,
  onSendCustomChords,
}: AgentComposerPanelProps) {
  const [keysOpen, setKeysOpen] = useState(true);
  // Text on a styled screen is sent only while the screen is unchanged; on a
  // plain-text screen it is sent while the agent is not blocked.
  const textNeedsGuard = activeSnapshot?.fidelity.fidelity === "styled_vt";
  const keysReason = guardWithheldMessage(capabilities);
  const keysReasonKind = capabilities.guarded.allowed ? null : capabilities.guarded.reason;
  const textWithheld = textNeedsGuard && keysReason !== null;
  return (
    <div className="space-y-2 px-3.5 py-3">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
        <textarea
          rows={2}
          value={textDraft}
          onChange={(e) => onTextDraftChange(e.target.value)}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && !actionSubmitting) {
              e.preventDefault();
              onSendText();
            }
          }}
          disabled={!capabilities.canMutate || capabilities.terminalExited}
          placeholder={tr(locale, "输入后回车提交给终端 · Ctrl/⌘+Enter 发送", "Typed into the terminal and submitted · Ctrl/⌘+Enter")}
          aria-label={tr(locale, "发送给终端的文本", "Text for the terminal")}
          className={cx(TEXTAREA, FOCUS_RING)}
        />
        <button
          type="button"
          disabled={
            actionSubmitting || textDraft.length === 0 || capabilities.terminalExited || !activeSnapshot || textWithheld
          }
          onClick={onSendText}
          title={textWithheld ? (keysReason ?? undefined) : undefined}
          className={cx(PRIMARY_BUTTON, FOCUS_RING)}
        >
          <Send size={13} />
          {tr(locale, "发送文本", "Send text")}
        </button>
      </div>

      <div className="rounded-control border border-surface-border">
        <div className="flex min-w-0 flex-wrap items-center gap-2 px-2.5 py-1.5">
          <button
            type="button"
            onClick={() => setKeysOpen((v) => !v)}
            aria-expanded={keysOpen}
            className={cx(
              "inline-flex min-h-7 items-center gap-1.5 rounded-control text-micro font-medium text-foreground pointer-coarse:min-h-10",
              FOCUS_RING,
            )}
          >
            <ChevronDown
              size={12}
              aria-hidden="true"
              className={cx("text-muted-foreground transition-transform", !keysOpen && "-rotate-90")}
            />
            {tr(locale, "快捷键", "Keys")}
          </button>
          <span className={cx("min-w-0 flex-1 truncate text-micro", keysReason ? "text-warning" : "text-faint-foreground")}>
            {keysReason === null
              ? tr(locale, "按当前画面校验，画面变了就不发送", "Checked against this screen; not sent if it changed")
              : keysReasonKind === "plain_text_only"
                ? tr(locale, "纯文本画面：按键已停用", "Plain-text screen: keys are off")
                : keysReasonKind === "stale_after_action"
                  ? tr(locale, "等待屏幕刷新后再发送按键", "Waiting for the screen to refresh")
                  : keysReason}
          </span>
        </div>
        {keysOpen && (
          <div className="space-y-2 border-t border-surface-border px-2.5 py-2">
            <div className="flex flex-wrap items-center gap-1">
              {QUICK_CHORDS.map((chord) => (
                <button
                  key={chord}
                  type="button"
                  disabled={actionSubmitting || !capabilities.guarded.allowed}
                  onClick={() => onSendQuickChords([chord])}
                  title={keysReason ?? undefined}
                  className={cx(
                    "inline-flex h-7 min-w-8 items-center justify-center rounded-control border border-surface-border bg-inset px-2 font-mono text-micro font-medium text-foreground transition-colors hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-10",
                    FOCUS_RING,
                  )}
                >
                  {chord}
                </button>
              ))}
            </div>
            <div className="flex min-w-0 items-center gap-1.5">
              <input
                type="text"
                value={chordInput}
                onChange={(e) => onChordInputChange(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !actionSubmitting) {
                    e.preventDefault();
                    onSendCustomChords();
                  }
                }}
                disabled={!capabilities.guarded.allowed || actionSubmitting}
                placeholder={tr(locale, "如 down enter 或 ctrl+c", "e.g. down enter or ctrl+c")}
                aria-label={tr(locale, "自定义按键序列", "Custom key sequence")}
                className={cx(
                  "h-8 min-w-0 flex-1 rounded-control border border-surface-border bg-surface px-2.5 font-mono text-caption text-foreground placeholder:text-faint-foreground disabled:opacity-50 pointer-coarse:h-10",
                  FOCUS_RING,
                )}
              />
              <button
                type="button"
                disabled={actionSubmitting || !capabilities.guarded.allowed || chordInput.trim().length === 0}
                onClick={onSendCustomChords}
                className={cx(
                  "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-control bg-inset px-3 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-10",
                  FOCUS_RING,
                )}
              >
                <CornerDownLeft size={13} />
                {tr(locale, "发送按键", "Send keys")}
              </button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
