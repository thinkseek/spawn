import {
  AlertTriangle,
  CheckCircle2,
  Clock,
  CornerDownLeft,
  ListOrdered,
  Lock,
  OctagonX,
  RefreshCw,
  Send,
  ShieldAlert,
} from "lucide-react";

import {
  describeQueueMode,
  isGuardedPolicyMode,
  isValidScreenGuard,
  MAX_QUEUE_KEY_BYTES,
  MAX_QUEUE_TEXT_BYTES,
  validateQueueKey,
  type ActionCapabilities,
  type ActionSubmissionState,
  type AgentQueueMode,
  type QueueGuardOption,
  type QueueMutationState,
  type SendPolicyMode,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import type { Locale } from "../../i18n.ts";
import { Card, FOCUS_RING, chip, cx, tr } from "../ui";
import {
  describePolicy,
  formatActionOutcome,
  QUEUE_MODES,
  QUICK_CHORDS,
  SEND_POLICY_OPTIONS,
  utf8ByteLength,
  type ComposerTab,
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
  composerTab: ComposerTab;
  onComposerTabChange: (tab: ComposerTab) => void;
  queueMode: AgentQueueMode;
  onQueueModeChange: (mode: AgentQueueMode) => void;
  queueGuardOption: QueueGuardOption;
  onQueueGuardOptionChange: (opt: QueueGuardOption) => void;
  idempotencyKey: string;
  /** The operator typed a key: it is theirs, and leaves as typed. */
  onIdempotencyKeyChange: (key: string) => void;
  /** Replace the key held with a fresh one of the view's own. */
  onRegenerateIdempotencyKey: () => void;
  textDraft: string;
  onTextDraftChange: (text: string) => void;
  policyMode: SendPolicyMode;
  onPolicyModeChange: (mode: SendPolicyMode) => void;
  waitAfterSendMs: string;
  onWaitAfterSendMsChange: (ms: string) => void;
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
  onWaitSettled: () => void;
  onInterrupt: () => void;
}

export function AgentComposerPanel({
  locale,
  isReadOnly,
  activeSnapshot,
  capabilities,
  visibleActionState,
  onDismissActionState,
  visibleQueueMutationState,
  onDismissQueueMutationState,
  composerTab,
  onComposerTabChange,
  queueMode,
  onQueueModeChange,
  queueGuardOption,
  onQueueGuardOptionChange,
  idempotencyKey,
  onIdempotencyKeyChange,
  onRegenerateIdempotencyKey,
  textDraft,
  onTextDraftChange,
  policyMode,
  onPolicyModeChange,
  waitAfterSendMs,
  onWaitAfterSendMsChange,
  chordInput,
  onChordInputChange,
  interruptConfirming,
  onCancelInterruptConfirm,
  actionSubmitting,
  queueSubmitting,
  onQueueDispatch,
  onSendText,
  onSendQuickChords,
  onSendCustomChords,
  onWaitSettled,
  onInterrupt,
}: AgentComposerPanelProps) {
  return (
    <>
      {/* Fail-Closed Banners: PlainTextOnly / Conflict / 403 / Result */}
      {!isReadOnly &&
        activeSnapshot &&
        activeSnapshot.fidelity.fidelity === "plain_text_only" && (
          <div
            role="status"
            className="flex items-start gap-2.5 rounded-card border border-warning/30 bg-wait-tint px-3.5 py-2.5 text-caption text-warning"
          >
            <AlertTriangle size={15} className="mt-0.5 shrink-0" />
            <div className="space-y-0.5">
              <div className="font-semibold">
                PlainTextOnly 降级模式：已禁用依赖选区校验的 guarded 动作
              </div>
              <p>
                {capabilities.guarded.allowed
                  ? ""
                  : capabilities.guarded.message}
              </p>
            </div>
          </div>
        )}

      {/* On show exactly while the guard is stale: the first snapshot fetched
          after the action takes it away, no dismissal needed. */}
      {!isReadOnly &&
        !capabilities.guarded.allowed &&
        capabilities.guarded.reason === "stale_after_action" && (
          <div
            role="alert"
            className="flex items-start gap-2.5 rounded-card border border-warning/30 bg-wait-tint px-3.5 py-2.5 text-caption text-warning"
          >
            <AlertTriangle size={15} className="mt-0.5 shrink-0" />
            <p>{capabilities.guarded.message}</p>
          </div>
        )}

      {visibleActionState.kind === "conflict_guard_mismatch" && (
        <div
          role="alert"
          className="flex items-start gap-2.5 rounded-card border border-warning/40 bg-wait-tint px-3.5 py-3 text-caption text-warning"
        >
          <AlertTriangle size={16} className="mt-0.5 shrink-0" />
          <div className="min-w-0 flex-1 space-y-1">
            <div className="font-semibold">
              ScreenGuard 冲突（HTTP 409 guard_mismatch）— 已停止自动提交
            </div>
            <p className="break-words">{visibleActionState.message}</p>
            <div className="flex flex-wrap gap-3 font-mono text-micro">
              <span>期望旧 Guard: {visibleActionState.staleGuard ?? "—"}</span>
              <span>
                {visibleActionState.refreshPhase === "refreshing"
                  ? "正在自动刷新最新快照…"
                  : visibleActionState.refreshPhase === "refreshed"
                    ? `已自动刷新最新 Guard: ${visibleActionState.freshGuard ?? "—"}（请确认屏幕后手动重发）`
                    : "快照自动刷新失败，请点击右上角「刷新」后重发"}
              </span>
            </div>
          </div>
          <button
            type="button"
            onClick={onDismissActionState}
            className="shrink-0 rounded px-2 py-1 text-micro font-medium underline hover:opacity-80"
          >
            已知悉
          </button>
        </div>
      )}

      {visibleActionState.kind === "blocked_unobservable_selection" && (
        <div
          role="alert"
          className="rounded-card bg-wait-tint px-3.5 py-2.5 text-caption text-warning"
        >
          {visibleActionState.message}
        </div>
      )}

      {visibleActionState.kind === "forbidden_readonly" && (
        <div
          role="alert"
          className="flex items-start gap-2 rounded-card bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
        >
          <ShieldAlert size={15} className="mt-0.5 shrink-0" />
          <div>{visibleActionState.message}</div>
        </div>
      )}

      {visibleActionState.kind === "failed" && (
        <div
          role="alert"
          className="rounded-card bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
        >
          {visibleActionState.message}
        </div>
      )}

      {visibleActionState.kind === "succeeded" && (
        <div
          role="status"
          className="flex items-center gap-2 rounded-card bg-ok-tint px-3.5 py-2.5 text-caption text-success"
        >
          <CheckCircle2 size={15} className="shrink-0" />
          <span>{formatActionOutcome(visibleActionState.outcome)}</span>
        </div>
      )}

      {/* AR-4C Queue Mutation Banners (409 conflicts, 403, errors, success) */}
      {visibleQueueMutationState.kind === "conflict_idempotency" && (
        <div
          role="alert"
          className="flex flex-wrap items-start gap-2.5 rounded-card border border-warning/40 bg-wait-tint px-3.5 py-3 text-caption text-warning"
        >
          <AlertTriangle size={16} className="mt-0.5 shrink-0" />
          <div className="min-w-0 flex-1 space-y-1">
            <div className="font-semibold">
              {tr(
                locale,
                "幂等键冲突（HTTP 409 idempotency_conflict）",
                "Idempotency key conflict (HTTP 409)",
              )}
            </div>
            <p className="break-words">{visibleQueueMutationState.message}</p>
            <p className="font-mono text-micro">key={idempotencyKey}</p>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            <button
              type="button"
              onClick={() => {
                onRegenerateIdempotencyKey();
                onDismissQueueMutationState();
              }}
              className={cx(
                "rounded-control border border-warning/40 bg-surface px-2.5 py-1 text-micro font-medium text-foreground hover:bg-surface-hover",
                FOCUS_RING,
              )}
            >
              {tr(locale, "生成新 Key", "New key")}
            </button>
            <button
              type="button"
              onClick={onDismissQueueMutationState}
              className="rounded px-2 py-1 text-micro font-medium underline hover:opacity-80"
            >
              {tr(locale, "关闭", "Dismiss")}
            </button>
          </div>
        </div>
      )}

      {visibleQueueMutationState.kind === "conflict_guard_mismatch" && (
        <div
          role="alert"
          className="flex flex-wrap items-start gap-2.5 rounded-card border border-warning/40 bg-wait-tint px-3.5 py-3 text-caption text-warning"
        >
          <AlertTriangle size={16} className="mt-0.5 shrink-0" />
          <div className="min-w-0 flex-1 space-y-1">
            <div className="font-semibold">
              {tr(
                locale,
                "队列投递 ScreenGuard / 保真度冲突（HTTP 409）— 已停止自动提交",
                "Queue delivery ScreenGuard / fidelity conflict (HTTP 409) — stopped",
              )}
            </div>
            <p className="break-words">{visibleQueueMutationState.message}</p>
            <div className="flex flex-wrap gap-3 font-mono text-micro">
              <span>
                {tr(locale, "期望 Guard", "Expected")}:{" "}
                {visibleQueueMutationState.expectedGuard ?? "—"}
              </span>
              <span>
                {tr(locale, "服务端 Guard", "Server")}:{" "}
                {visibleQueueMutationState.actualGuard ?? "—"}
              </span>
              <span>
                {tr(locale, "最新快照 Guard", "Latest snapshot")}:{" "}
                {activeSnapshot?.guard ?? "—"}
              </span>
            </div>
          </div>
          <button
            type="button"
            onClick={onDismissQueueMutationState}
            className="shrink-0 rounded px-2 py-1 text-micro font-medium underline hover:opacity-80"
          >
            {tr(locale, "已知悉", "Dismiss")}
          </button>
        </div>
      )}

      {visibleQueueMutationState.kind === "conflict_state" && (
        <div
          role="alert"
          className="flex items-start justify-between gap-2 rounded-card border border-warning/40 bg-wait-tint px-3.5 py-2.5 text-caption text-warning"
        >
          <span className="break-words">
            {visibleQueueMutationState.message}
          </span>
          <button
            type="button"
            onClick={onDismissQueueMutationState}
            className="shrink-0 text-micro underline hover:opacity-80"
          >
            {tr(locale, "关闭", "Dismiss")}
          </button>
        </div>
      )}

      {(visibleQueueMutationState.kind === "forbidden_readonly" ||
        visibleQueueMutationState.kind === "unauthorized" ||
        visibleQueueMutationState.kind === "failed") && (
        <div
          role="alert"
          className="flex items-start justify-between gap-2 rounded-card bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
        >
          <span className="break-words">
            {visibleQueueMutationState.message}
          </span>
          <button
            type="button"
            onClick={onDismissQueueMutationState}
            className="shrink-0 text-micro underline hover:opacity-80"
          >
            {tr(locale, "关闭", "Dismiss")}
          </button>
        </div>
      )}

      {visibleQueueMutationState.kind === "succeeded" && (
        <div
          role="status"
          className="flex items-center justify-between gap-2 rounded-card bg-ok-tint px-3.5 py-2.5 text-caption text-success"
        >
          <div className="flex min-w-0 items-center gap-2">
            <CheckCircle2 size={15} className="shrink-0" />
            <span className="truncate">
              {visibleQueueMutationState.message}
            </span>
          </div>
          <button
            type="button"
            onClick={onDismissQueueMutationState}
            className="shrink-0 text-micro underline hover:opacity-80"
          >
            {tr(locale, "关闭", "Dismiss")}
          </button>
        </div>
      )}

      {/* RBAC-Gated Control Panel */}
      {isReadOnly ? (
        <Card className="p-3.5">
          <div className="flex items-center gap-2 text-caption text-muted-foreground">
            <Lock size={14} className="shrink-0 text-info" />
            <span>
              {capabilities.readOnlyReason ??
                tr(
                  locale,
                  "只读权限受限：变更操作控件（队列派发 / 编辑 / 重排 / 置顶 / 重入队 / 排空 / SendText / SendKeys / Interrupt / Ledger Sync）已隐藏并禁用。",
                  "Read-only access: mutation controls (Queue dispatch/edit/reorder/promote/requeue/drain, Direct TUI actions, and Ledger Sync) are hidden and disabled.",
                )}
            </span>
          </div>
        </Card>
      ) : (
        <Card className="space-y-3 p-3.5">
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-surface-border pb-2.5">
            <div
              className="flex flex-wrap items-center gap-1.5"
              role="tablist"
              aria-label={tr(locale, "指令投递方式", "Dispatch Composer Mode")}
            >
              <button
                type="button"
                role="tab"
                aria-selected={composerTab === "queue"}
                onClick={() => onComposerTabChange("queue")}
                className={cx(chip(composerTab === "queue"), FOCUS_RING)}
              >
                <ListOrdered size={12} />
                {tr(locale, "持久队列派发 (AR-4C)", "Persistent Queue (AR-4C)")}
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={composerTab === "direct"}
                onClick={() => onComposerTabChange("direct")}
                className={cx(chip(composerTab === "direct"), FOCUS_RING)}
              >
                <Send size={12} />
                {tr(locale, "直连 TUI 控制", "Direct TUI")}
              </button>
            </div>
            <span className="font-mono text-micro text-faint-foreground">
              {composerTab === "queue"
                ? "POST /api/agents/<addr>/queue"
                : "POST /api/agents/<addr>/action"}
            </span>
          </div>

          {composerTab === "queue" ? (
            <div className="space-y-2.5">
              {/* Delivery Mode Pills */}
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="text-caption font-medium text-foreground">
                  {tr(locale, "投递模式 (mode)", "Delivery Mode")}
                </span>
                <span className="text-micro text-faint-foreground">
                  {describeQueueMode(queueMode, locale).hint}
                </span>
              </div>

              <div
                className="flex flex-wrap gap-1.5"
                role="radiogroup"
                aria-label={tr(locale, "队列投递模式", "Queue Delivery Mode")}
              >
                {QUEUE_MODES.map((mode) => {
                  const meta = describeQueueMode(mode, locale);
                  const active = queueMode === mode;
                  const exitedDisabled =
                    capabilities.terminalExited && mode !== "queue";
                  return (
                    <button
                      key={mode}
                      type="button"
                      role="radio"
                      aria-checked={active}
                      disabled={exitedDisabled}
                      onClick={() => onQueueModeChange(mode)}
                      title={
                        exitedDisabled
                          ? tr(
                              locale,
                              "终端已退出，仅允许 queue 模式持久化追加",
                              "Terminal exited: only persistent 'queue' mode is allowed",
                            )
                          : meta.hint
                      }
                      className={cx(
                        "inline-flex h-8 items-center gap-1.5 rounded-control px-2.5 text-caption transition-colors pointer-coarse:h-11",
                        FOCUS_RING,
                        exitedDisabled
                          ? "cursor-not-allowed bg-inset text-faint-foreground opacity-55"
                          : active
                            ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                            : "bg-inset text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                      )}
                    >
                      <span className="font-mono">{meta.label}</span>
                    </button>
                  );
                })}
              </div>

              {/* Delivery Guard & Idempotency Key */}
              <div className="flex flex-wrap items-center justify-between gap-2 pt-0.5">
                <div
                  className="flex flex-wrap items-center gap-1.5"
                  role="radiogroup"
                  aria-label={tr(
                    locale,
                    "屏幕守卫选项",
                    "Delivery Guard Option",
                  )}
                >
                  {(
                    [
                      {
                        opt: "none",
                        label: tr(locale, "无 Guard", "No guard"),
                      },
                      {
                        opt: "expected_guard",
                        label: tr(locale, "绑定 ScreenGuard", "Expected Guard"),
                      },
                      {
                        opt: "force",
                        label: tr(
                          locale,
                          "强制 (force=true)",
                          "Force (force=true)",
                        ),
                      },
                    ] as const
                  ).map(({ opt, label }) => {
                    const disabled =
                      queueMode === "queue" ||
                      (opt === "expected_guard" &&
                        !capabilities.guarded.allowed);
                    const active = queueGuardOption === opt;
                    return (
                      <button
                        key={opt}
                        type="button"
                        role="radio"
                        aria-checked={active}
                        disabled={disabled}
                        onClick={() => onQueueGuardOptionChange(opt)}
                        title={
                          queueMode === "queue"
                            ? tr(
                                locale,
                                "queue 模式不校验 ScreenGuard 或 force",
                                "queue mode does not accept expected_guard or force",
                              )
                            : opt === "expected_guard" &&
                                !capabilities.guarded.allowed
                              ? capabilities.guarded.message
                              : undefined
                        }
                        className={cx(
                          "inline-flex h-7 items-center rounded-control px-2 text-micro transition-colors pointer-coarse:h-10",
                          FOCUS_RING,
                          disabled
                            ? "cursor-not-allowed bg-inset text-faint-foreground opacity-50"
                            : active
                              ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                              : "bg-inset text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                        )}
                      >
                        {label}
                      </button>
                    );
                  })}
                </div>

                <div className="flex flex-wrap items-center gap-1.5">
                  <label
                    htmlFor="ar4c-idempotency-key"
                    className="text-micro text-faint-foreground"
                  >
                    key:
                  </label>
                  <input
                    id="ar4c-idempotency-key"
                    type="text"
                    value={idempotencyKey}
                    onChange={(e) => onIdempotencyKeyChange(e.target.value)}
                    placeholder="idempotency key (optional/auto)"
                    className={cx(
                      "h-7 w-48 rounded-control border border-surface-border bg-surface px-2 font-mono text-micro text-foreground placeholder:text-faint-foreground pointer-coarse:h-10",
                      FOCUS_RING,
                    )}
                  />
                  <button
                    type="button"
                    onClick={onRegenerateIdempotencyKey}
                    title={tr(
                      locale,
                      "重新生成幂等 Key",
                      "Generate fresh idempotency key",
                    )}
                    className={cx(
                      "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2 text-micro text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-10",
                      FOCUS_RING,
                    )}
                  >
                    <RefreshCw size={11} />
                    {tr(locale, "换 Key", "New")}
                  </button>
                  <span className="tnum font-mono text-micro text-faint-foreground">
                    {utf8ByteLength(idempotencyKey)}/{MAX_QUEUE_KEY_BYTES}B
                  </span>
                </div>
              </div>

              {!validateQueueKey(idempotencyKey).ok && (
                <p className="text-micro text-warning">
                  {(() => {
                    const check = validateQueueKey(idempotencyKey);
                    return check.ok ? null : check.message;
                  })()}
                </p>
              )}

              <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
                <div className="min-w-0 flex-1 space-y-1">
                  <textarea
                    rows={2}
                    value={textDraft}
                    onChange={(e) => onTextDraftChange(e.target.value)}
                    onKeyDown={(e) => {
                      if (
                        (e.metaKey || e.ctrlKey) &&
                        e.key === "Enter" &&
                        !queueSubmitting
                      ) {
                        e.preventDefault();
                        onQueueDispatch();
                      }
                    }}
                    disabled={
                      capabilities.terminalExited && queueMode !== "queue"
                    }
                    placeholder={
                      queueMode === "interrupt"
                        ? tr(
                            locale,
                            "可选：输入中断后紧接发送的指令文本（留空则仅发送中断，Ctrl/Cmd + Enter 提交）…",
                            "Optional follow-up instruction after interrupt (leave empty for pure interrupt, Ctrl/Cmd + Enter)…",
                          )
                        : tr(
                            locale,
                            "输入要通过持久队列派发的指令文本（Ctrl/Cmd + Enter 提交，上限 8192B）…",
                            "Instruction text to dispatch via persistent queue (Ctrl/Cmd + Enter, max 8192B)…",
                          )
                    }
                    aria-label={tr(
                      locale,
                      "队列指令文本",
                      "Queue Instruction Text",
                    )}
                    className={cx(
                      "min-h-11 w-full resize-y rounded-control border border-surface-border bg-surface px-3 py-2 text-label text-foreground placeholder:text-faint-foreground",
                      FOCUS_RING,
                    )}
                  />
                  <div className="flex items-center justify-between font-mono text-micro text-faint-foreground">
                    <span>
                      {queueMode === "interrupt"
                        ? tr(
                            locale,
                            "interrupt 支持空文本",
                            "interrupt allows empty text",
                          )
                        : tr(locale, "非空文本", "non-empty text required")}
                    </span>
                    <span
                      className={cx(
                        "tnum",
                        utf8ByteLength(textDraft) > MAX_QUEUE_TEXT_BYTES &&
                          "text-destructive",
                      )}
                    >
                      {utf8ByteLength(textDraft)}/{MAX_QUEUE_TEXT_BYTES} B
                    </span>
                  </div>
                </div>

                <button
                  type="button"
                  disabled={
                    queueSubmitting ||
                    (capabilities.terminalExited && queueMode !== "queue") ||
                    (queueMode !== "interrupt" && textDraft.length === 0) ||
                    utf8ByteLength(textDraft) > MAX_QUEUE_TEXT_BYTES ||
                    !validateQueueKey(idempotencyKey).ok ||
                    (queueGuardOption === "expected_guard" &&
                      !capabilities.guarded.allowed)
                  }
                  onClick={onQueueDispatch}
                  title={
                    queueGuardOption === "expected_guard" &&
                    !capabilities.guarded.allowed
                      ? capabilities.guarded.message
                      : undefined
                  }
                  className={cx(
                    "inline-flex h-10 shrink-0 items-center gap-1.5 rounded-control bg-primary px-3.5 text-caption font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                    FOCUS_RING,
                  )}
                >
                  <Send size={13} />
                  {queueSubmitting
                    ? tr(locale, "提交中…", "Sending…")
                    : tr(locale, "派发入队", "Dispatch")}
                </button>
              </div>
            </div>
          ) : (
            <>
              {/* SendText with SendPolicy selector */}
              <div className="space-y-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="text-caption font-medium text-foreground">
                    发送文本与策略（TuiAction::SendText）
                  </span>
                  <span className="text-micro text-faint-foreground">
                    {describePolicy(policyMode)}
                  </span>
                </div>

                <div
                  className="flex flex-wrap gap-1.5"
                  role="radiogroup"
                  aria-label="发送策略"
                >
                  {SEND_POLICY_OPTIONS.map((opt) => {
                    const needsStyled = isGuardedPolicyMode(opt.mode);
                    const optionDisabled =
                      needsStyled && !capabilities.guarded.allowed;
                    const active = policyMode === opt.mode;
                    return (
                      <button
                        key={opt.mode}
                        type="button"
                        role="radio"
                        aria-checked={active}
                        disabled={optionDisabled}
                        onClick={() => onPolicyModeChange(opt.mode)}
                        title={
                          optionDisabled && !capabilities.guarded.allowed
                            ? capabilities.guarded.message
                            : opt.hint
                        }
                        className={cx(
                          "inline-flex h-8 items-center rounded-control px-2.5 text-caption transition-colors pointer-coarse:h-11",
                          FOCUS_RING,
                          optionDisabled
                            ? "cursor-not-allowed bg-inset text-faint-foreground opacity-55"
                            : active
                              ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                              : "bg-inset text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                        )}
                      >
                        {opt.label}
                      </button>
                    );
                  })}
                </div>

                {isGuardedPolicyMode(policyMode) &&
                  !capabilities.guarded.allowed &&
                  capabilities.guarded.reason !== "stale_after_action" && (
                    <p className="text-micro text-warning">
                      当前所选 guarded 策略在 PlainTextOnly 或非存活终端下禁止发送，请切换非 guarded 策略（如「非阻塞时发送」）。
                    </p>
                  )}

                <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
                  <textarea
                    rows={2}
                    value={textDraft}
                    onChange={(e) => onTextDraftChange(e.target.value)}
                    onKeyDown={(e) => {
                      if (
                        (e.metaKey || e.ctrlKey) &&
                        e.key === "Enter" &&
                        !actionSubmitting
                      ) {
                        e.preventDefault();
                        onSendText();
                      }
                    }}
                    disabled={
                      !capabilities.canMutate || capabilities.terminalExited
                    }
                    placeholder="输入要注入终端并回车提交的文本（Ctrl/Cmd + Enter 发送）…"
                    aria-label="发送给终端的文本"
                    className={cx(
                      "min-h-11 min-w-0 flex-1 resize-y rounded-control border border-surface-border bg-surface px-3 py-2 text-label text-foreground placeholder:text-faint-foreground",
                      FOCUS_RING,
                    )}
                  />
                  <div className="flex shrink-0 items-center gap-2">
                    <input
                      type="number"
                      min={1}
                      max={120000}
                      value={waitAfterSendMs}
                      onChange={(e) => onWaitAfterSendMsChange(e.target.value)}
                      placeholder="等待 ms (可选)"
                      aria-label="发送后等待稳定超时毫秒数（可选）"
                      className={cx(
                        "h-10 w-32 rounded-control border border-surface-border bg-surface px-2.5 font-mono text-caption text-foreground placeholder:text-faint-foreground pointer-coarse:h-11",
                        FOCUS_RING,
                      )}
                    />
                    <button
                      type="button"
                      disabled={
                        actionSubmitting ||
                        textDraft.length === 0 ||
                        capabilities.terminalExited ||
                        !activeSnapshot ||
                        (isGuardedPolicyMode(policyMode) &&
                          !capabilities.guarded.allowed)
                      }
                      onClick={onSendText}
                      className={cx(
                        "inline-flex h-10 shrink-0 items-center gap-1.5 rounded-control bg-primary px-3.5 text-caption font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                        FOCUS_RING,
                      )}
                    >
                      <Send size={13} />
                      发送文本
                    </button>
                  </div>
                </div>
              </div>

              {/* Guarded SendKeys + Interrupt + WaitSettled */}
              <div className="space-y-2 border-t border-surface-border pt-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="text-caption font-medium text-foreground">
                    守卫按键与流程控制（SendKeys / Interrupt / WaitSettled）
                  </span>
                  {capabilities.guarded.allowed ? (
                    <span className="font-mono text-micro text-success">
                      {isValidScreenGuard(capabilities.guarded.guard)
                        ? `expected_guard=${capabilities.guarded.guard}`
                        : "guarded"}
                    </span>
                  ) : (
                    <span className="text-micro text-warning">
                      {capabilities.guarded.reason === "plain_text_only"
                        ? "PlainTextOnly 已禁止 guarded SendKeys"
                        : capabilities.guarded.reason === "stale_after_action"
                          ? "Guard 属于上一个动作之前的屏幕，等待快照刷新"
                          : capabilities.guarded.message}
                    </span>
                  )}
                </div>

                <div className="flex flex-wrap items-center gap-1.5">
                  {QUICK_CHORDS.map((chord) => (
                    <button
                      key={chord}
                      type="button"
                      disabled={
                        actionSubmitting || !capabilities.guarded.allowed
                      }
                      onClick={() => onSendQuickChords([chord])}
                      title={
                        capabilities.guarded.allowed
                          ? undefined
                          : capabilities.guarded.message
                      }
                      className={cx(
                        "inline-flex h-8 min-w-9 items-center justify-center rounded-control border border-surface-border bg-inset px-2 font-mono text-caption font-medium text-foreground transition-colors hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                        FOCUS_RING,
                      )}
                    >
                      {chord}
                    </button>
                  ))}
                </div>

                <div className="flex flex-wrap items-center gap-2">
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
                    placeholder="按键序列（空格分隔，如 down enter 或 ctrl+c）"
                    aria-label="自定义 guarded 按键序列"
                    className={cx(
                      "h-9 min-w-48 flex-1 rounded-control border border-surface-border bg-surface px-2.5 font-mono text-caption text-foreground placeholder:text-faint-foreground disabled:opacity-50 pointer-coarse:h-11",
                      FOCUS_RING,
                    )}
                  />
                  <button
                    type="button"
                    disabled={
                      actionSubmitting ||
                      !capabilities.guarded.allowed ||
                      chordInput.trim().length === 0
                    }
                    onClick={onSendCustomChords}
                    className={cx(
                      "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-control bg-inset px-3 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                      FOCUS_RING,
                    )}
                  >
                    <CornerDownLeft size={13} />
                    发送按键
                  </button>

                  <button
                    type="button"
                    disabled={
                      actionSubmitting ||
                      !capabilities.canMutate ||
                      capabilities.terminalExited
                    }
                    onClick={onWaitSettled}
                    className={cx(
                      "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-control bg-inset px-3 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                      FOCUS_RING,
                    )}
                    title="发送 WaitSettled (timeout=5000ms)"
                  >
                    <Clock size={13} />
                    等待稳定
                  </button>

                  <button
                    type="button"
                    disabled={
                      actionSubmitting ||
                      !capabilities.canMutate ||
                      capabilities.terminalExited
                    }
                    onClick={onInterrupt}
                    onBlur={onCancelInterruptConfirm}
                    onKeyDown={(e) => {
                      if (e.key === "Escape") onCancelInterruptConfirm();
                    }}
                    className={cx(
                      "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-control px-3 text-caption font-semibold shadow-hairline transition-colors disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                      FOCUS_RING,
                      interruptConfirming
                        ? "bg-fail-tint text-destructive"
                        : "bg-inset text-destructive hover:bg-fail-tint",
                    )}
                    title="发送 Interrupt (timeout=5000ms)；二次点击确认"
                  >
                    <OctagonX size={13} />
                    {interruptConfirming ? "确认中断" : "中断"}
                  </button>
                </div>
              </div>
            </>
          )}
        </Card>
      )}
    </>
  );
}
