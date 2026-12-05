import {
  AlertTriangle,
  CheckCircle2,
  ChevronDown,
  CornerDownLeft,
  Lock,
  OctagonX,
  Send,
  ShieldAlert,
} from "lucide-react";
import { useEffect, useRef, useState, type KeyboardEvent, type ReactNode } from "react";

import {
  defaultSendPolicyMode,
  isValidScreenGuard,
  MAX_QUEUE_TEXT_BYTES,
  type ActionCapabilities,
  type ActionSubmissionState,
  type ConflictRefreshPhase,
  type QueueMutationState,
  type SendPolicyMode,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, cx, tr } from "../ui";
import {
  COMPOSER_INTENTS,
  composerIntentLabel,
  formatActionOutcome,
  nextRadioValue,
  QUICK_CHORDS,
  utf8ByteLength,
  type ComposerIntent,
} from "./agentConsoleHelpers";

export interface AgentComposerPanelProps {
  locale: Locale;
  /** The terminal the workbench is bound to; the Keys drawer's manual
   * override resets when the operator switches terminals. */
  selectedAddress: string;
  isReadOnly: boolean;
  readOnlyMessage?: string;
  activeSnapshot: TuiSnapshot | null;
  capabilities: ActionCapabilities;
  visibleActionState: ActionSubmissionState;
  onDismissActionState: () => void;
  visibleQueueMutationState: QueueMutationState;
  onDismissQueueMutationState: () => void;
  /** The one delivery intent: three persistent queue modes plus the direct
   * guarded TUI text path. */
  intent: ComposerIntent;
  onIntentChange: (intent: ComposerIntent) => void;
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
const TEXTAREA =
  "min-h-11 w-full resize-y rounded-control border border-surface-border bg-surface px-3 py-2 text-label text-foreground placeholder:text-faint-foreground disabled:opacity-55";

/** One streamlined workbench for the selected terminal: a single message
 * draft with one intent selector (queue / steer / queue-now / direct), the
 * two-click Interrupt control, the screen-guard switch and a collapsible
 * keys-and-takeover drawer for chords and custom key sequences. */
export function AgentComposerPanel(props: AgentComposerPanelProps) {
  const { locale, isReadOnly, capabilities } = props;
  if (isReadOnly) {
    return (
      <Card className="p-3.5">
        <div className="flex items-start gap-2 text-caption text-muted-foreground">
          <Lock size={14} className="mt-0.5 shrink-0 text-info" />
          <span>
            {props.readOnlyMessage ??
              capabilities.readOnlyReason ??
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
  intent,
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

      {intent === "direct" && activeSnapshot?.fidelity.fidelity === "plain_text_only" && (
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

/** The four-way intent selector. The first three are the persistent queue
 * modes; `direct` takes the guarded TUI text path. Roving tabindex with
 * Arrow-key cycling per the WAI-ARIA radiogroup pattern. */
function IntentSelector({
  locale,
  capabilities,
  intent,
  onIntentChange,
}: Pick<AgentComposerPanelProps, "locale" | "capabilities" | "intent" | "onIntentChange">) {
  const radioRefs = useRef<Partial<Record<ComposerIntent, HTMLButtonElement | null>>>({});
  // With the terminal gone only the durable plain "queue" intent can still
  // accept a message; auto/steer/direct need the live PTY.
  const isDisabled = (value: ComposerIntent): boolean =>
    capabilities.terminalExited && value !== "queue";
  // R3 P1-2: roving tabindex normally parks on the active radio, but when the
  // active intent is itself disabled (an exited terminal still showing the
  // default auto), parking tabIndex 0 on it would make the whole group
  // unreachable by Tab. Park the tab stop on the first enabled radio instead.
  const tabStopValue: ComposerIntent = isDisabled(intent)
    ? (COMPOSER_INTENTS.find((value) => !isDisabled(value)) ?? intent)
    : intent;
  const handleKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const next = nextRadioValue(COMPOSER_INTENTS, intent, event.key, isDisabled);
    if (next === null) return;
    event.preventDefault();
    onIntentChange(next);
    radioRefs.current[next]?.focus();
  };
  return (
    <div
      role="radiogroup"
      aria-label={tr(locale, "发送方式", "How to send")}
      onKeyDown={handleKeyDown}
      className="inline-flex min-w-0 flex-wrap items-center gap-0.5 rounded-control bg-inset p-0.5"
    >
      {COMPOSER_INTENTS.map((value) => {
        const meta = composerIntentLabel(value, locale);
        const disabled = isDisabled(value);
        const active = intent === value;
        return (
          <button
            key={value}
            ref={(node) => {
              radioRefs.current[value] = node;
            }}
            type="button"
            role="radio"
            data-radio-value={value}
            aria-checked={active}
            tabIndex={value === tabStopValue ? 0 : -1}
            disabled={disabled}
            onClick={() => onIntentChange(value)}
            title={
              disabled
                ? tr(locale, "终端已退出：只能排队", "The terminal exited: queue only")
                : meta.hint
            }
            className={cx(
              "inline-flex h-8 items-center rounded-control px-3 text-caption transition-colors disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-10",
              active
                ? "bg-surface font-semibold text-foreground shadow-hairline"
                : "text-muted-foreground hover:text-foreground",
              FOCUS_RING,
            )}
          >
            {meta.label}
          </button>
        );
      })}
    </div>
  );
}

/** Ctrl+C with the two-click confirm label and cancel-on-blur/Escape. */
function InterruptButton({
  locale,
  capabilities,
  interruptConfirming,
  onCancelInterruptConfirm,
  actionSubmitting,
  onInterrupt,
}: Pick<
  AgentComposerPanelProps,
  "locale" | "capabilities" | "interruptConfirming" | "onCancelInterruptConfirm" | "actionSubmitting" | "onInterrupt"
>) {
  return (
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
      <OctagonX size={13} aria-hidden="true" />
      {interruptConfirming ? tr(locale, "确认中断", "Confirm") : tr(locale, "中断", "Interrupt")}
    </button>
  );
}

/** The explicit screen-guard switch, always available for the guarded paths:
 * it upgrades queue auto/steer dispatch to `expected_guard` and direct text
 * to `only_if_guard`. Keys and choices are always guarded regardless. On the
 * plain durable `queue` intent the switch is locked off: Rust's queue dispatch
 * rejects `expected_guard` in that mode and the queue must stay usable on
 * exited terminals and stale guards. The stored preference is kept so
 * switching back restores it; the `screenCheck` prop here is the EFFECTIVE
 * value (`intent !== "queue" && screenCheck`). */
function GuardSwitch({
  locale,
  capabilities,
  intent,
  screenCheck,
  onScreenCheckChange,
}: Pick<
  AgentComposerPanelProps,
  "locale" | "capabilities" | "intent" | "screenCheck" | "onScreenCheckChange"
>) {
  const withheld = guardWithheldMessage(capabilities);
  const queueIntent = intent === "queue";
  const queueLockedTitle = tr(
    locale,
    "排队模式走持久队列投递，不携带画面 Guard；切换到自动 / 插话 / 直发后可开启「仅画面未变时送达」",
    "Queue mode delivers through the durable queue without a screen guard; switch to Auto / Steer / Direct to enable \"Only if screen unchanged\"",
  );
  return (
    <button
      type="button"
      role="switch"
      aria-checked={screenCheck}
      disabled={queueIntent || (!screenCheck && !capabilities.guarded.allowed)}
      onClick={() => onScreenCheckChange(!screenCheck)}
      title={
        queueIntent
          ? queueLockedTitle
          : withheld !== null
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
  );
}

/** Compact collapsible drawer for guarded chord pills and custom sequences.
 * It unfolds by itself when the screen is blocked or presents choices. The
 * operator's toggle is a manual override (`manualOpen`): while no override
 * exists the drawer follows the prompt; an explicit close survives 2s polls
 * that keep the same prompt on screen. The override is cleared only on a
 * prompt-state transition (so the auto-opened drawer collapses when the
 * prompt clears) or a terminal switch. */
function KeysDrawer(props: AgentComposerPanelProps) {
  const {
    locale,
    capabilities,
    activeSnapshot,
    selectedAddress,
    chordInput,
    onChordInputChange,
    actionSubmitting,
    onSendQuickChords,
    onSendCustomChords,
  } = props;
  const promptOnScreen =
    activeSnapshot?.agent_status === "blocked" || (activeSnapshot?.choices.length ?? 0) > 0;
  const [manualOpen, setManualOpen] = useState<boolean | null>(null);
  const promptRef = useRef(promptOnScreen);
  const addressRef = useRef(selectedAddress);
  useEffect(() => {
    if (addressRef.current !== selectedAddress) {
      addressRef.current = selectedAddress;
      promptRef.current = promptOnScreen;
      setManualOpen(null);
      return;
    }
    if (promptRef.current !== promptOnScreen) {
      promptRef.current = promptOnScreen;
      setManualOpen(null);
    }
  }, [promptOnScreen, selectedAddress]);
  const open = manualOpen ?? promptOnScreen;

  const keysReason = guardWithheldMessage(capabilities);
  const keysReasonKind = capabilities.guarded.allowed
    ? null
    : capabilities.guarded.reason;
  return (
    <div className="rounded-control border border-surface-border">
      <div className="flex min-w-0 flex-wrap items-center gap-2 px-2.5 py-1.5">
        <button
          type="button"
          data-keys-drawer-toggle="true"
          onClick={() => setManualOpen(!open)}
          aria-expanded={open}
          aria-controls="agent-keys-drawer-body"
          className={cx(
            "inline-flex min-h-7 items-center gap-1.5 rounded-control text-micro font-medium text-foreground pointer-coarse:min-h-10",
            FOCUS_RING,
          )}
          title={tr(
            locale,
            "快捷方向键、数字选择与自定义按键序列；所有按键都按当前画面 Guard 校验",
            "Quick arrows, number choices and custom chord sequences; every key is checked against the screen guard",
          )}
        >
          <ChevronDown
            size={12}
            aria-hidden="true"
            className={cx("text-muted-foreground transition-transform", !open && "-rotate-90")}
          />
          {tr(locale, "终端按键 / 接管", "Keys / Take over")}
        </button>
        <span
          className={cx(
            "min-w-0 flex-1 truncate text-micro",
            keysReason ? "text-warning" : "text-faint-foreground",
          )}
        >
          {keysReason === null
            ? tr(locale, "按当前画面校验，画面变了就不发送", "Checked against this screen; not sent if it changed")
            : keysReasonKind === "plain_text_only"
              ? tr(locale, "纯文本画面：按键已停用", "Plain-text screen: keys are off")
              : keysReasonKind === "stale_after_action"
                ? tr(locale, "等待屏幕刷新后再发送按键", "Waiting for the screen to refresh")
                : keysReason}
        </span>
      </div>
      {open && (
        <div id="agent-keys-drawer-body" className="space-y-2 border-t border-surface-border px-2.5 py-2">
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
                if (e.nativeEvent.isComposing) return;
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
              <CornerDownLeft size={13} aria-hidden="true" />
              {tr(locale, "发送按键", "Send keys")}
            </button>
          </div>
        </div>
      )}
    </div>
  );
}

/** The single workbench body: intent + interrupt row, the one draft and Send,
 * the guard switch with the byte counter, and the keys drawer. */
function ComposerBody(props: AgentComposerPanelProps) {
  const {
    locale,
    capabilities,
    intent,
    onIntentChange,
    screenCheck,
    onScreenCheckChange,
    textDraft,
    onTextDraftChange,
    interruptConfirming,
    onCancelInterruptConfirm,
    actionSubmitting,
    queueSubmitting,
    activeSnapshot,
    onQueueDispatch,
    onSendText,
  } = props;

  const withheld = guardWithheldMessage(capabilities);
  const bytes = utf8ByteLength(textDraft);
  const overBytes = bytes > MAX_QUEUE_TEXT_BYTES;
  const emptyDraft = textDraft.length === 0;

  // Queue-backed intents keep the old QueueInput gating: an exited terminal
  // locks auto/steer but the durable plain queue still accepts.
  const queueExitedLocked = capabilities.terminalExited && intent !== "queue";
  // The plain durable "queue" mode never carries a screen guard (the Rust
  // queue endpoint forbids expected_guard there), so the switch is
  // effectively off for it even if the operator left the preference on.
  const effectiveScreenCheck = intent !== "queue" && screenCheck;
  const guardCheckedWithheld = effectiveScreenCheck && withheld !== null;
  const queueSendDisabled =
    queueSubmitting || queueExitedLocked || emptyDraft || overBytes || guardCheckedWithheld;
  const queueSendTitle = guardCheckedWithheld
    ? (withheld ?? undefined)
    : queueExitedLocked
      ? tr(locale, "终端已退出：只能排队", "The terminal exited: queue only")
      : overBytes
        ? tr(locale, "指令超过字节上限", "Message exceeds the byte limit")
        : undefined;

  // Direct text follows the displayed screen's policy: with the restored
  // table every styled_vt screen is guard-bound (the view pins the guard
  // captured at click time), and plain-text fidelity takes the ungated path.
  const directPolicyMode: SendPolicyMode = screenCheck
    ? "only_if_guard"
    : defaultSendPolicyMode(activeSnapshot);
  const directGuardWithheld =
    directPolicyMode === "only_if_guard" && !capabilities.guarded.allowed;
  const directSendDisabled =
    actionSubmitting ||
    emptyDraft ||
    capabilities.terminalExited ||
    activeSnapshot === null ||
    directGuardWithheld;
  const directSendTitle = directGuardWithheld ? (withheld ?? undefined) : undefined;

  const sendDisabled = intent === "direct" ? directSendDisabled : queueSendDisabled;
  const sendTitle = intent === "direct" ? directSendTitle : queueSendTitle;
  const sendSubmitting = intent === "direct" ? actionSubmitting : queueSubmitting;
  const draftDisabled =
    intent === "direct"
      ? !capabilities.canMutate || capabilities.terminalExited
      : queueExitedLocked;

  const submit = () => {
    if (intent === "direct") onSendText();
    else onQueueDispatch();
  };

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
    // Shift+Enter keeps the native newline. Ctrl/Cmd+Enter also sends (the
    // documented shortcut).
    if (e.shiftKey && !(e.ctrlKey || e.metaKey)) return;
    // Plain/Ctrl+Enter is ours: suppress the textarea's newline insertion
    // FIRST, even when the send cannot run (a held key repeats or the send is
    // disabled), so a held/disabled Enter never inserts a newline or bumps
    // the draft store.
    e.preventDefault();
    if (e.repeat || sendDisabled) return;
    submit();
  };

  return (
    <div className="space-y-2 px-3.5 py-3">
      <div className="flex flex-wrap items-center gap-2">
        <IntentSelector
          locale={locale}
          capabilities={capabilities}
          intent={intent}
          onIntentChange={onIntentChange}
        />
        <div className="ml-auto flex items-center gap-1.5">
          {interruptConfirming && (
            <span className="hidden text-micro text-destructive sm:inline">
              {tr(locale, "再点一次确认中断", "Click again to interrupt")}
            </span>
          )}
          <InterruptButton
            locale={locale}
            capabilities={capabilities}
            interruptConfirming={interruptConfirming}
            onCancelInterruptConfirm={onCancelInterruptConfirm}
            actionSubmitting={actionSubmitting}
            onInterrupt={props.onInterrupt}
          />
        </div>
      </div>

      <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
        <textarea
          rows={2}
          value={textDraft}
          onChange={(e) => onTextDraftChange(e.target.value)}
          onKeyDown={handleDraftKeyDown}
          onCompositionStart={handleDraftCompositionStart}
          onCompositionEnd={handleDraftCompositionEnd}
          disabled={draftDisabled}
          placeholder={tr(
            locale,
            "给代理的指令：Enter 发送，Shift+Enter 换行 · Ctrl/⌘+Enter 发送",
            "Message for the agent: Enter sends, Shift+Enter newline · Ctrl/⌘+Enter sends",
          )}
          aria-label={tr(locale, "给代理的指令", "Message for the agent")}
          className={cx(TEXTAREA, FOCUS_RING)}
        />
        <button
          type="button"
          data-composer-send="true"
          disabled={sendDisabled}
          onClick={submit}
          title={sendTitle}
          className={cx(PRIMARY_BUTTON, FOCUS_RING)}
        >
          <Send size={13} aria-hidden="true" />
          {sendSubmitting
            ? tr(locale, "发送中…", "Sending…")
            : tr(locale, "发送", "Send")}
        </button>
      </div>

      <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
        <GuardSwitch
          locale={locale}
          capabilities={capabilities}
          intent={intent}
          screenCheck={effectiveScreenCheck}
          onScreenCheckChange={onScreenCheckChange}
        />
        <span className="ml-auto">
          <ByteCount text={textDraft} />
        </span>
      </div>

      <KeysDrawer {...props} />
    </div>
  );
}
