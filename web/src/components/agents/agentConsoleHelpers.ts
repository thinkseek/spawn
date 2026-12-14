import {
  describeAgentHealth,
  describeSessionDiscovery,
  type AgentHealth,
  type AgentQueueMode,
  type AgentStatus,
  type AnsiColorTone,
  type DiscoveredTerminal,
  type SessionDiscoveryStatus,
  type StyledSpan,
  type TerminalLiveState,
  type TuiActionOutcome,
  type TuiSnapshot,
} from "../../agentRuntime.ts";
import {
  ATTACH_RESIZE_COLS_MIN,
  clampAttachGrid,
  terminalMachine,
  type AttachStateKind,
} from "../../agentAttach.ts";
import { shortAgentId } from "../../home.ts";
import { tr, type Locale } from "../../i18n.ts";
import { cx } from "../ui";
import type { BadgeTone } from "../ui/badge";

export const DISCOVERY_POLL_MS = 3_000;
export const SNAPSHOT_POLL_MS = 2_000;
export const SNAPSHOT_POLL_LIVE_MS = 5_000;
export const MONO_FONT_STACK =
  'ui-monospace, "SFMono-Regular", "SF Mono", "JetBrains Mono", Menlo, Consolas, "DejaVu Sans Mono", "Liberation Mono", monospace';
export const EVENTS_POLL_MS = 2_000;
export const QUEUE_POLL_MS = 2_500;
export const FIT_FONT_MIN_PX = 9.5;
export const FIT_FONT_MAX_PX = 12;
export const MONO_CHAR_ADVANCE_RATIO = 0.6;
export const INTERACTIVE_FONT_SIZE_PX = 14;
export const INTERACTIVE_FONT_MIN_PX = 13;
export const INTERACTIVE_LINE_HEIGHT = 1.25;

export function fitScreenFontSize(
  availableWidthPx: number,
  cols: number,
  charAdvanceRatio = MONO_CHAR_ADVANCE_RATIO,
): number {
  if (
    !Number.isFinite(availableWidthPx) ||
    availableWidthPx <= 0 ||
    !Number.isInteger(cols) ||
    cols <= 0
  )
    return FIT_FONT_MAX_PX;
  const ratio =
    Number.isFinite(charAdvanceRatio) && charAdvanceRatio > 0
      ? charAdvanceRatio
      : MONO_CHAR_ADVANCE_RATIO;
  const stepped = Math.floor((availableWidthPx / (cols * ratio)) * 2) / 2;
  return Math.min(FIT_FONT_MAX_PX, Math.max(FIT_FONT_MIN_PX, stepped));
}

export function measureCharAdvanceRatio(): number {
  try {
    if (typeof document === "undefined" || typeof document.createElement !== "function")
      return MONO_CHAR_ADVANCE_RATIO;
    const ctx = document.createElement("canvas").getContext?.("2d");
    if (!ctx) return MONO_CHAR_ADVANCE_RATIO;
    ctx.font = `12px ${MONO_FONT_STACK}`;
    const measured = ctx.measureText("0".repeat(100)).width / 100 / 12;
    if (Number.isFinite(measured) && measured > 0.3 && measured < 1.2) return measured;
  } catch {
    /* canvas fallback */
  }
  return MONO_CHAR_ADVANCE_RATIO;
}

export function measureContentWidthPx(
  node: { clientWidth?: unknown },
  fallbackPaddingX = 28,
): number | null {
  const cw = typeof node.clientWidth === "number" ? node.clientWidth : 0;
  if (cw <= 0) return null;
  let paddingX = fallbackPaddingX;
  try {
    if (typeof getComputedStyle === "function") {
      const c = getComputedStyle(node as Element);
      const pl = Number.parseFloat(c.paddingLeft),
        pr = Number.parseFloat(c.paddingRight);
      if (Number.isFinite(pl) && Number.isFinite(pr)) paddingX = pl + pr;
    }
  } catch {
    /* fallbackPaddingX */
  }
  return Math.max(0, cw - paddingX);
}

function charDisplayWidth(cp: number): number {
  if (cp < 0x20 || (cp >= 0x7f && cp < 0xa0)) return 0;
  if (
    cp >= 0x1100 &&
    (cp <= 0x115f ||
      cp === 0x2329 ||
      cp === 0x232a ||
      (cp >= 0x2e80 && cp <= 0xa4cf && cp !== 0x303f) ||
      (cp >= 0xac00 && cp <= 0xd7a3) ||
      (cp >= 0xf900 && cp <= 0xfaff) ||
      (cp >= 0xfe10 && cp <= 0xfe19) ||
      (cp >= 0xfe30 && cp <= 0xfe6f) ||
      (cp >= 0xff00 && cp <= 0xff60) ||
      (cp >= 0xffe0 && cp <= 0xffe6) ||
      (cp >= 0x1f300 && cp <= 0x1faf8) ||
      (cp >= 0x20000 && cp <= 0x3fffd))
  )
    return 2;
  return 1;
}

export function estimateTextCols(text: string): number {
  const trimmed = text.replace(/\n+$/, "");
  if (!trimmed) return 80;
  let maxCols = 40;
  for (const line of trimmed.split("\n")) {
    let cols = 0;
    for (const ch of line) {
      const cp = ch.codePointAt(0);
      if (cp !== undefined) {
        cols += charDisplayWidth(cp);
        if (cols >= 240) return 240;
      }
    }
    if (cols > maxCols) maxCols = cols;
  }
  return maxCols;
}

export interface ObserveKeyLike {
  key: string;
  ctrlKey?: boolean;
  metaKey?: boolean;
  altKey?: boolean;
}

export function observePassiveKey(event: ObserveKeyLike, hasSelection: boolean): boolean {
  return (
    hasSelection &&
    event.altKey !== true &&
    (event.ctrlKey === true || event.metaKey === true) &&
    (event.key === "c" || event.key === "C" || event.key === "Insert")
  );
}

export interface InteractiveGridInput {
  widthPx: number;
  heightPx: number;
  charAdvanceRatio?: number;
  lineHeight?: number;
  paddingX?: number;
  paddingY?: number;
  fontSize?: number;
}
export interface InteractiveGrid {
  cols: number;
  rows: number;
  fontSize: number;
  cellWidthPx: number;
  cellHeightPx: number;
}

const posOr = (v: number | undefined, fallback: number) =>
  typeof v === "number" && Number.isFinite(v) && v > 0 ? v : fallback;
const nonNegOr = (v: number | undefined) =>
  typeof v === "number" && Number.isFinite(v) ? Math.max(0, v) : 0;

export function computeInteractiveGrid(input: InteractiveGridInput): InteractiveGrid {
  const ratio = posOr(input.charAdvanceRatio, MONO_CHAR_ADVANCE_RATIO);
  const lineHeight = posOr(input.lineHeight, INTERACTIVE_LINE_HEIGHT);
  const usableW = Math.max(0, nonNegOr(input.widthPx) - nonNegOr(input.paddingX));
  const usableH = Math.max(0, nonNegOr(input.heightPx) - nonNegOr(input.paddingY));
  let fontSize =
    typeof input.fontSize === "number" &&
    Number.isFinite(input.fontSize) &&
    input.fontSize >= INTERACTIVE_FONT_MIN_PX &&
    input.fontSize <= INTERACTIVE_FONT_SIZE_PX
      ? input.fontSize
      : INTERACTIVE_FONT_SIZE_PX;
  let cols = Math.floor(usableW / (fontSize * ratio));
  let rows = Math.floor(usableH / (fontSize * lineHeight));
  if (cols < ATTACH_RESIZE_COLS_MIN && fontSize > INTERACTIVE_FONT_MIN_PX) {
    fontSize = INTERACTIVE_FONT_MIN_PX;
    cols = Math.floor(usableW / (fontSize * ratio));
    rows = Math.floor(usableH / (fontSize * lineHeight));
  }
  const clamped = clampAttachGrid(cols, rows);
  return {
    cols: clamped.cols,
    rows: clamped.rows,
    fontSize,
    cellWidthPx: fontSize * ratio,
    cellHeightPx: fontSize * lineHeight,
  };
}

export type InteractiveKeyAction = "copy-selection" | "passthrough";

export function interactiveKeyAction(
  event: ObserveKeyLike,
  hasSelection: boolean,
): InteractiveKeyAction {
  return observePassiveKey(event, hasSelection) ? "copy-selection" : "passthrough";
}

export const shouldUseInteractiveAttach = (roleCanMutate: boolean, observeOnly: boolean): boolean =>
  roleCanMutate && !observeOnly;

export type TerminalInputMode =
  | { kind: "interactive" }
  | { kind: "connecting" }
  | { kind: "fallback" };

export function terminalInputMode(attach: {
  closed: boolean;
  liveAddress: string | null;
  interactiveAttach: boolean;
  attachState: AttachStateKind;
}): TerminalInputMode {
  if (attach.closed || attach.liveAddress === null || !attach.interactiveAttach)
    return { kind: "fallback" };
  if (attach.attachState === "live") return { kind: "interactive" };
  return attach.attachState === "fallback" ? { kind: "fallback" } : { kind: "connecting" };
}

export const isScrolledNearBottom = (node: {
  scrollHeight: number;
  scrollTop: number;
  clientHeight: number;
}): boolean => node.scrollHeight - node.scrollTop - node.clientHeight <= 32;

export const attachModeBadgeLabel = (interactive: boolean, locale: Locale): string =>
  interactive ? tr(locale, "实时交互", "Interactive") : tr(locale, "只读观察", "Read-only");

export const QUICK_INPUT_KEYS: readonly { id: string; label: string; data: string }[] = [
  { id: "ctrl-c", label: "Ctrl+C", data: "\x03" },
  { id: "esc", label: "Esc", data: "\x1b" },
  { id: "tab", label: "Tab", data: "\t" },
  { id: "up", label: "↑", data: "\x1b[A" },
  { id: "down", label: "↓", data: "\x1b[B" },
  { id: "enter", label: "Enter", data: "\r" },
];

const QUICK_KEY_TITLES: Record<string, [string, string]> = {
  "ctrl-c": [
    "发送 Ctrl+C：无选区时中断前台进程（SIGINT）；有选区时 Ctrl+C 复制选区",
    "Send Ctrl+C: interrupts the foreground process (SIGINT) without a selection; with a selection it copies",
  ],
  esc: ["发送 Esc（退出弹窗/菜单）", "Send Esc (dismiss dialogs/menus)"],
  tab: ["发送 Tab（补全/焦点切换）", "Send Tab (completion / focus)"],
  up: ["发送 ↑（上一条历史）", "Send Up arrow (previous history)"],
  down: ["发送 ↓（下一条历史）", "Send Down arrow (next history)"],
  enter: ["发送 Enter（执行/换行）", "Send Enter (run / newline)"],
};

export function quickKeyTitle(id: string, locale: Locale): string {
  const pair = QUICK_KEY_TITLES[id];
  return pair ? tr(locale, pair[0], pair[1]) : id;
}

export type OriginFilter = "all" | "spawn_managed" | "external";

export interface AgentStatusPill {
  label: string;
  tone: BadgeTone;
  live: boolean;
  detail: string | null;
}

function agentStatusLabel(status: AgentStatus, locale: Locale): AgentStatusPill {
  if (status === "working")
    return { label: tr(locale, "运行中", "Working"), tone: "info", live: true, detail: null };
  if (status === "blocked")
    return {
      label: tr(locale, "等待输入", "Needs input"),
      tone: "warning",
      live: false,
      detail: null,
    };
  if (status === "idle")
    return { label: tr(locale, "空闲", "Idle"), tone: "success", live: false, detail: null };
  return { label: tr(locale, "未知", "Unknown"), tone: "neutral", live: false, detail: null };
}

function exitedLabel(
  cause: Extract<TerminalLiveState, { state: "exited" }>["cause"],
  locale: Locale,
): AgentStatusPill {
  if (cause.kind === "code") {
    return {
      label: tr(locale, `已退出 (${cause.code})`, `Exited (${cause.code})`),
      tone: cause.code === 0 ? "neutral" : "danger",
      live: false,
      detail: tr(locale, `退出码 ${cause.code}`, `exit code ${cause.code}`),
    };
  }
  if (cause.kind === "signal") {
    return {
      label: tr(locale, `已终止 (${cause.signal})`, `Killed (${cause.signal})`),
      tone: "danger",
      live: false,
      detail: tr(locale, `信号 ${cause.signal}`, `signal ${cause.signal}`),
    };
  }
  return {
    label: tr(locale, "已失联", "Lost"),
    tone: "neutral",
    live: false,
    detail: cause.reason ?? null,
  };
}

export function primaryAgentStatus(params: {
  live: TerminalLiveState;
  agentStatus: AgentStatus;
  health: AgentHealth | null;
  discovery: SessionDiscoveryStatus | null;
  locale: Locale;
}): AgentStatusPill {
  const { live, agentStatus, health, discovery, locale } = params;
  const details: string[] = [];
  if (live.state === "live" && live.pid !== null) details.push(`PID ${live.pid}`);
  let pill: AgentStatusPill;
  if (live.state === "exited") pill = exitedLabel(live.cause, locale);
  else if (health !== null && health.health !== "healthy" && health.health !== "busy") {
    const meta = describeAgentHealth(health, locale);
    pill = { label: meta.label, tone: meta.tone, live: meta.live, detail: meta.detail };
  } else {
    pill = agentStatusLabel(
      agentStatus === "unknown" && health?.health === "busy" ? "working" : agentStatus,
      locale,
    );
  }
  if (pill.detail) details.unshift(pill.detail);
  if (discovery !== null) details.push(describeSessionDiscovery(discovery, locale).label);
  return { ...pill, detail: details.length ? details.join(" · ") : null };
}

export const terminalStatusPill = (
  t: Pick<DiscoveredTerminal, "state" | "agent_status">,
  locale: Locale,
): AgentStatusPill =>
  primaryAgentStatus({
    live: t.state,
    agentStatus: t.agent_status,
    health: null,
    discovery: null,
    locale,
  });

const QUEUE_MODE_LABELS: Record<AgentQueueMode, [string, string, string, string]> = {
  auto: ["自动", "Auto", "空闲时立即送达，忙碌时排队", "Deliver now when idle, otherwise queue"],
  steer: ["插话", "Steer", "忙碌时打断当前回合并立即送达", "Interrupt a busy turn and deliver now"],
  queue: [
    "排队",
    "Queue",
    "不打扰当前回合，追加到队尾",
    "Append to the queue without disturbing the turn",
  ],
  interrupt: [
    "中断后发送",
    "Interrupt + send",
    "先中断，再发送（可留空，仅中断）",
    "Interrupt, then send (leave empty to only interrupt)",
  ],
};

export function queueModeLabel(
  mode: AgentQueueMode,
  locale: Locale,
): { label: string; hint: string } {
  const [zl, el, zh, eh] = QUEUE_MODE_LABELS[mode];
  return { label: tr(locale, zl, el), hint: tr(locale, zh, eh) };
}

const FG_CLASS: Record<AnsiColorTone, string> = {
  danger: "text-destructive",
  success: "text-success",
  warning: "text-warning",
  info: "text-info",
  accent: "text-info",
  purple: "text-jev",
  muted: "text-faint-foreground",
  bright: "text-foreground",
};
const BG_CLASS: Record<AnsiColorTone, string> = {
  danger: "bg-fail-tint",
  success: "bg-ok-tint",
  warning: "bg-wait-tint",
  info: "bg-info-tint",
  accent: "bg-info-tint",
  purple: "bg-judge-tint",
  muted: "bg-white/10",
  bright: "bg-white/10",
};

export function spanClassName(span: StyledSpan): string {
  if (span.inverse)
    return cx(
      "rounded-[2px] bg-white px-0.5 font-semibold text-black",
      span.underline && "underline",
    );
  return cx(
    span.bold && "font-semibold",
    span.dim && "opacity-70",
    span.underline && "underline",
    span.fg && FG_CLASS[span.fg],
    span.bg && BG_CLASS[span.bg],
  );
}

const asAgentStatus = (raw: string): AgentStatus =>
  raw === "idle" || raw === "working" || raw === "blocked" ? raw : "unknown";

export function formatActionOutcome(outcome: TuiActionOutcome, locale: Locale): string {
  const turnOf = (t: number) => tr(locale, `第 ${t} 轮`, `turn ${t}`);
  const statusOf = (s: string | null) =>
    s === null ? [] : [agentStatusLabel(asAgentStatus(s), locale).label];
  if (outcome.outcome_kind === "text_sent") {
    return [
      tr(locale, "已发送文本", "Text sent"),
      turnOf(outcome.turn),
      ...statusOf(outcome.status),
      ...(outcome.started === true ? [tr(locale, "新回合已开始", "new turn started")] : []),
    ].join(" · ");
  }
  if (outcome.outcome_kind === "keys_sent")
    return [
      tr(locale, "已发送按键", "Keys sent"),
      turnOf(outcome.turn),
      ...statusOf(outcome.status),
    ].join(" · ");
  return outcome.outcome_kind === "interrupted"
    ? tr(locale, "已中断", "Interrupted")
    : tr(locale, "终端已稳定", "Terminal settled");
}

const utf8Encoder = new TextEncoder();
export const utf8ByteLength = (text: string): number => utf8Encoder.encode(text).byteLength;

export function matchesSearch(agent: DiscoveredTerminal, query: string): boolean {
  const needle = query.trim().toLowerCase();
  if (!needle) return true;
  return [
    agent.address,
    agent.name ?? "",
    agent.title,
    agent.machine ?? "",
    agent.agent ?? "",
    agent.cwd,
    agent.telemetry?.active_command ?? "",
    agent.session?.native_session_id ?? "",
    agent.labels?.["spawn.carrier"] ?? "",
    agent.origin.kind === "spawn_managed" ? agent.origin.owner_session : "external",
  ]
    .join(" ")
    .toLowerCase()
    .includes(needle);
}

export const isObserveOnlyTerminal = (
  agent: Pick<DiscoveredTerminal, "labels"> | null | undefined,
): boolean => agent?.labels?.["spawn.control"] === "observe_only";

export function preferredDefaultTerminal(
  terminals: readonly DiscoveredTerminal[],
): DiscoveredTerminal | null {
  return (
    terminals.find((t) => !isObserveOnlyTerminal(t) && t.state.state === "live") ??
    terminals.find((t) => t.state.state === "live") ??
    terminals.find((t) => !isObserveOnlyTerminal(t)) ??
    terminals[0] ??
    null
  );
}

export function terminalControlBadge(
  terminal: Pick<DiscoveredTerminal, "state" | "labels">,
  locale: Locale,
): { label: string; hint: string; tone: "success" | "neutral" | "warning" } {
  if (isObserveOnlyTerminal(terminal)) {
    return {
      label: tr(locale, "仅观察", "Observe only"),
      tone: "neutral",
      hint: tr(
        locale,
        "只读观察载体（如 proc-* 进程）：不能向它输入；可交互的 Herdr 终端标为「可交互」。",
        "Observe-only carrier (e.g. a proc-* process): input is not possible; live Herdr terminals are badged Interactive.",
      ),
    };
  }
  if (terminal.state.state === "live") {
    return {
      label: tr(locale, "可交互", "Interactive"),
      tone: "success",
      hint: tr(
        locale,
        "实时 Herdr 终端：打开后可直接键盘输入。",
        "Live Herdr terminal: open it to type directly.",
      ),
    };
  }
  return {
    label: tr(locale, "已退出", "Exited"),
    tone: "neutral",
    hint: tr(locale, "该终端进程已退出。", "This terminal process has exited."),
  };
}

export const DARK_TOOLBAR_HEIGHT = "h-7 pointer-coarse:h-8";
export const DARK_SEGMENTED_SHELL =
  "inline-flex h-7 items-center rounded-md border border-white/[0.12] bg-white/[0.04] p-0.5 font-mono text-[11px] pointer-coarse:h-8";
export const DARK_SEGMENTED_ITEM =
  "inline-flex h-full items-center rounded-[5px] px-2 leading-none whitespace-nowrap transition-colors";
export const DARK_SEGMENTED_ACTIVE = "bg-white/[0.14] font-medium text-foreground";
export const DARK_SEGMENTED_INACTIVE = "text-muted-foreground hover:text-foreground";
export const DARK_TOOLBAR_BUTTON =
  "inline-flex h-7 items-center gap-1.5 rounded-md border px-2 font-mono text-[11px] leading-none whitespace-nowrap transition-colors pointer-coarse:h-8";

export function terminalCarrierLabel(
  agent: DiscoveredTerminal | null | undefined,
  locale: Locale,
): string | null {
  const carrier = agent?.labels?.["spawn.carrier"];
  return !carrier
    ? null
    : carrier === "process"
      ? tr(locale, "进程", "process")
      : tr(locale, "外部终端", "external-pty");
}

export interface TerminalSidebarRowMeta {
  title: string;
  meta: string[];
  machine: string | null;
  shortAddress: string;
  status: AgentStatusPill | null;
  tooltip: string;
}

export function stripTerminalMachine(address: string, machine: string | null): string {
  return machine && (address.startsWith(`${machine}/`) || address.startsWith(`${machine}:`))
    ? address.slice(machine.length + 1)
    : address;
}

const isHostnameLike = (v: string, machine: string | null): boolean =>
  Boolean(
    machine &&
      (v.toLowerCase() === machine.toLowerCase() ||
        v.toLowerCase().startsWith(`${machine.toLowerCase()}-`)),
  );

export function terminalSidebarRow(
  terminal: Pick<
    DiscoveredTerminal,
    | "address"
    | "machine"
    | "name"
    | "title"
    | "argv"
    | "agent"
    | "cwd"
    | "cols"
    | "rows"
    | "turn"
    | "state"
    | "agent_status"
    | "labels"
  >,
  locale: Locale,
): TerminalSidebarRowMeta {
  const machine = terminal.machine?.trim() || terminalMachine(terminal.address);
  const shortAddress = stripTerminalMachine(terminal.address, machine);
  const rawName = terminal.name?.trim() || null,
    rawTitle = terminal.title?.trim() || null;
  const agentLabel = terminal.agent?.trim() ? shortAgentId(terminal.agent.trim()) : null;
  const procName = terminal.argv[0]?.trim().split("/").filter(Boolean).pop()?.trim() || null;
  const title =
    (rawName && !isHostnameLike(rawName, machine) && rawName !== terminal.address
      ? rawName
      : null) ??
    agentLabel ??
    (rawTitle && !isHostnameLike(rawTitle, machine) && rawTitle !== terminal.address
      ? rawTitle
      : null) ??
    rawName ??
    procName ??
    (shortAddress || terminal.address);
  const seen = new Set<string>([title.toLowerCase()]),
    meta: string[] = [];
  const push = (raw: string | null | undefined) => {
    const v = raw?.trim();
    if (!v || seen.has(v.toLowerCase())) return;
    seen.add(v.toLowerCase());
    meta.push(v);
  };
  push(machine);
  const before = meta.length;
  push(agentLabel);
  push(terminal.cwd);
  if (meta.length === before) push(shortAddress);
  const rawStatus = terminalStatusPill(terminal, locale);
  const status =
    terminal.state.state === "live" && terminal.agent_status === "unknown" ? null : rawStatus;
  const tooltip = [
    terminal.address,
    `${terminal.cols}×${terminal.rows} · T${terminal.turn}`,
    terminalControlBadge(terminal, locale).hint,
    rawStatus.detail,
  ]
    .filter((p): p is string => Boolean(p))
    .join(" · ");
  return { title, meta, machine, shortAddress, status, tooltip };
}

export const isSnapshotVisuallyBlank = (snapshot: TuiSnapshot | null): boolean =>
  snapshot !== null && snapshot.plain_lines.every((l) => l.trim().length === 0);
