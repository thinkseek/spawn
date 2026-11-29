import type {
  AgentQueueMode,
  AgentStatus,
  AnsiColorTone,
  DiscoveredTerminal,
  SendPolicyMode,
  SnapshotFidelity,
  StyledSpan,
  TerminalLiveState,
  TuiActionOutcome,
} from "../../agentRuntime.ts";
import { cx } from "../ui";
import type { BadgeTone } from "../ui/badge";

export const DISCOVERY_POLL_MS = 3_000;
export const SNAPSHOT_POLL_MS = 2_000;
/** How long a Direct Keyboard notice stays before it fades by itself. */
export const DIRECT_KEY_NOTICE_MS = 8_000;
export const EVENTS_POLL_MS = 2_000;
export const QUEUE_POLL_MS = 2_500;

export const QUEUE_MODES: readonly AgentQueueMode[] = [
  "auto",
  "steer",
  "queue",
  "interrupt",
];

export const QUICK_CHORDS = [
  "up",
  "down",
  "left",
  "right",
  "enter",
  "esc",
  "tab",
  "shift+tab",
  "y",
  "n",
  "1",
  "2",
  "3",
  "4",
] as const;

export const SEND_POLICY_OPTIONS: ReadonlyArray<{
  mode: SendPolicyMode;
  label: string;
  hint: string;
}> = [
  {
    mode: "only_if_guard",
    label: "仅画面未变 (only_if)",
    hint: "附带当前 ScreenGuard，若屏幕变化返回 409 冲突",
  },
  {
    mode: "only_if_guard_idle",
    label: "画面未变 + Idle",
    hint: "同时校验 ScreenGuard 与 agent_status == idle",
  },
  {
    mode: "only_if_guard_working",
    label: "画面未变 + Working",
    hint: "同时校验 ScreenGuard 与 agent_status == working",
  },
  {
    mode: "when_unblocked",
    label: "非阻塞时发送",
    hint: "agent_status != blocked 时投递（PlainTextOnly 可用）",
  },
  {
    mode: "only_if_idle",
    label: "仅 Idle 时发送",
    hint: "要求 agent_status == idle（不校验选区 guard）",
  },
  {
    mode: "only_if_working",
    label: "仅 Working 时发送",
    hint: "要求 agent_status == working（不校验选区 guard）",
  },
  {
    mode: "force_even_if_blocked",
    label: "强制发送 (force)",
    hint: "即使处于 blocked 状态仍强制注入并回车",
  },
];

export type OriginFilter = "all" | "spawn_managed" | "external";
export type ComposerTab = "queue" | "direct";

export function agentStatusBadge(status: AgentStatus): {
  label: string;
  tone: BadgeTone;
} {
  switch (status) {
    case "working":
      return { label: "working", tone: "info" };
    case "blocked":
      return { label: "blocked", tone: "warning" };
    case "idle":
      return { label: "idle", tone: "success" };
    case "unknown":
      return { label: "unknown", tone: "neutral" };
  }
}

export function liveStateLabel(liveState: TerminalLiveState): {
  label: string;
  tone: BadgeTone;
  detail: string;
} {
  if (liveState.state === "live") {
    return {
      label: liveState.pid !== null ? `Live · PID ${liveState.pid}` : "Live",
      tone: "success",
      detail: liveState.pid !== null ? `pid=${liveState.pid}` : "running",
    };
  }
  const cause = liveState.cause;
  if (cause.kind === "code") {
    return {
      label: `Exited (${cause.code})`,
      tone: "danger",
      detail: `exit code ${cause.code}`,
    };
  }
  if (cause.kind === "signal") {
    return {
      label: `Signal ${cause.signal}`,
      tone: "danger",
      detail: `signal ${cause.signal}`,
    };
  }
  return {
    label: cause.reason ? `Lost (${cause.reason})` : "Exited",
    tone: "neutral",
    detail: cause.reason ?? "exited",
  };
}

export function readModeText(
  fidelity: Extract<SnapshotFidelity, { fidelity: "plain_text_only" }>,
): string {
  switch (fidelity.read_mode.mode) {
    case "screen":
      return "screen";
    case "history":
      return "history";
    case "stitched":
      return "stitched";
    case "other":
      return `other:${fidelity.read_mode.detail}`;
  }
}

function spanToneClass(tone: AnsiColorTone | null, isBg: boolean): string {
  if (!tone) return "";
  if (isBg) {
    switch (tone) {
      case "danger":
        return "bg-fail-tint";
      case "success":
        return "bg-ok-tint";
      case "warning":
        return "bg-wait-tint";
      case "info":
      case "accent":
        return "bg-info-tint";
      case "purple":
        return "bg-judge-tint";
      case "muted":
      case "bright":
        return "bg-white/10";
    }
  }
  switch (tone) {
    case "danger":
      return "text-destructive";
    case "success":
      return "text-success";
    case "warning":
      return "text-warning";
    case "info":
    case "accent":
      return "text-info";
    case "purple":
      return "text-jev";
    case "muted":
      return "text-faint-foreground";
    case "bright":
      return "text-foreground";
  }
}

export function spanClassName(span: StyledSpan): string {
  if (span.inverse) {
    return cx(
      "rounded-[2px] bg-white px-0.5 font-semibold text-black",
      span.underline && "underline",
    );
  }
  return cx(
    span.bold && "font-semibold",
    span.dim && "opacity-70",
    span.underline && "underline",
    spanToneClass(span.fg, false),
    spanToneClass(span.bg, true),
  );
}

export function formatActionOutcome(outcome: TuiActionOutcome): string {
  switch (outcome.outcome_kind) {
    case "text_sent":
      return `已发送文本：turn=${outcome.turn}${outcome.status ? ` · status=${outcome.status}` : ""}${outcome.started === true ? " · 新回合已启动" : ""}`;
    case "keys_sent":
      return `已发送按键序列：turn=${outcome.turn}${outcome.status ? ` · status=${outcome.status}` : ""}`;
    case "interrupted":
      return `已发送中断（${outcome.key_sent ?? "default"}）：outcome=${outcome.outcome.outcome === "other" ? outcome.outcome.raw : outcome.outcome.outcome}`;
    case "waited": {
      const reason =
        outcome.reason.kind === "other"
          ? outcome.reason.raw
          : outcome.reason.kind;
      return `等待结束（${outcome.terminal}）：reason=${reason} · turn=${outcome.turn}`;
    }
  }
}

export function describePolicy(mode: SendPolicyMode): string {
  return SEND_POLICY_OPTIONS.find((opt) => opt.mode === mode)?.hint ?? "";
}

const utf8Encoder = new TextEncoder();

export function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text).byteLength;
}

export function matchesSearch(
  agent: DiscoveredTerminal,
  query: string,
): boolean {
  const needle = query.trim().toLowerCase();
  if (!needle) return true;
  const hay = [
    agent.address,
    agent.name ?? "",
    agent.title,
    agent.machine ?? "",
    agent.agent ?? "",
    agent.cwd,
    agent.telemetry?.active_command ?? "",
    agent.session?.native_session_id ?? "",
    agent.origin.kind === "spawn_managed"
      ? agent.origin.owner_session
      : "external",
  ]
    .join(" ")
    .toLowerCase();
  return hay.includes(needle);
}
