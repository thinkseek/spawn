import {
  type AgentHttpError,
  type AgentPhase,
  type AgentStatus,
  type AnsiColorTone,
  type DiscoveredTerminal,
  type StyledSpan,
  type TerminalLiveState,
} from "../../agentRuntime.ts";
import {
  ATTACH_RESIZE_COLS_MIN,
  clampAttachGrid,
  terminalMachine,
} from "../../terminalGeometry.ts";
import type { AttachStateKind } from "../../agentAttach.ts";
import { shortAgentId } from "../../home.ts";
import { tr, trKey, type Locale } from "../../i18n.ts";
import { utf8Bytes } from "../../validated.ts";
import { FOCUS_RING, cx } from "../ui";
import type { BadgeTone } from "../ui/badge";

export const DISCOVERY_POLL_MS = 3_000;
export const SNAPSHOT_POLL_MS = 2_000;
export const SNAPSHOT_POLL_LIVE_MS = 5_000;
export const DEFAULT_INTERACTIVE_COLS = 80;
export const DEFAULT_INTERACTIVE_ROWS = 24;
export const FIT_FONT_MIN_PX = 9.5;
export const FIT_FONT_MAX_PX = 12;
export const MONO_CHAR_ADVANCE_RATIO = 0.6;
export const INTERACTIVE_FONT_SIZE_PX = 13;
export const MOBILE_VIEWPORT_MAX_PX = 640;
export const MOBILE_INTERACTIVE_FONT_PX = 11;
export const INTERACTIVE_FONT_MIN_PX = 13;
export const INTERACTIVE_LINE_HEIGHT = 1.25;
export const MONO_FONT_STACK =
  'ui-monospace, "SFMono-Regular", "SF Mono", "JetBrains Mono", Menlo, Consolas, "DejaVu Sans Mono", "Liberation Mono", monospace';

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
  ) {
    return FIT_FONT_MAX_PX;
  }
  const ratio =
    Number.isFinite(charAdvanceRatio) && charAdvanceRatio > 0
      ? charAdvanceRatio
      : MONO_CHAR_ADVANCE_RATIO;
  const stepped = Math.floor((availableWidthPx / (cols * ratio)) * 2) / 2;
  return Math.min(FIT_FONT_MAX_PX, Math.max(FIT_FONT_MIN_PX, stepped));
}

export function measureCharAdvanceRatio(fontSize = 12): number {
  try {
    if (typeof document === "undefined" || typeof document.createElement !== "function") {
      return MONO_CHAR_ADVANCE_RATIO;
    }
    const ctx = document.createElement("canvas").getContext?.("2d");
    if (!ctx) return MONO_CHAR_ADVANCE_RATIO;
    const size = Number.isFinite(fontSize) && fontSize > 0 ? fontSize : 12;
    ctx.font = `${size}px ${MONO_FONT_STACK}`;
    const measured = ctx.measureText("0".repeat(100)).width / 100 / size;
    if (Number.isFinite(measured) && measured > 0.3 && measured < 1.2) return measured;
  } catch {
    /* canvas fallback */
  }
  return MONO_CHAR_ADVANCE_RATIO;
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
  ) {
    return 2;
  }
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

export const observePassiveKey = (event: ObserveKeyLike, hasSelection: boolean): boolean =>
  hasSelection &&
  event.altKey !== true &&
  (event.ctrlKey === true || event.metaKey === true) &&
  (event.key === "c" || event.key === "C" || event.key === "Insert");

export interface InteractiveGridInput {
  widthPx: number;
  heightPx: number;
  viewportWidthPx?: number;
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
  const widthPx = nonNegOr(input.widthPx);
  const heightPx = nonNegOr(input.heightPx);
  const usableW = Math.max(0, widthPx - nonNegOr(input.paddingX));
  const usableH = Math.max(0, heightPx - nonNegOr(input.paddingY));
  const effectiveViewportW =
    typeof input.viewportWidthPx === "number" && Number.isFinite(input.viewportWidthPx) && input.viewportWidthPx > 0
      ? input.viewportWidthPx
      : usableW;
  const isNarrow = effectiveViewportW > 0 && effectiveViewportW < MOBILE_VIEWPORT_MAX_PX;
  const defaultFont = isNarrow ? MOBILE_INTERACTIVE_FONT_PX : INTERACTIVE_FONT_SIZE_PX;
  const minFont = isNarrow ? MOBILE_INTERACTIVE_FONT_PX : INTERACTIVE_FONT_MIN_PX;
  if (widthPx <= 0 || heightPx <= 0) {
    return {
      cols: DEFAULT_INTERACTIVE_COLS,
      rows: DEFAULT_INTERACTIVE_ROWS,
      fontSize: defaultFont,
      cellWidthPx: defaultFont * ratio,
      cellHeightPx: defaultFont * lineHeight,
    };
  }
  let fontSize =
    typeof input.fontSize === "number" &&
    Number.isFinite(input.fontSize) &&
    input.fontSize >= minFont &&
    input.fontSize <= Math.max(INTERACTIVE_FONT_SIZE_PX, defaultFont)
      ? input.fontSize
      : defaultFont;
  // Reserve 2px horizontally so subpixel glyph advance never right-clips the last column.
  const fitW = Math.max(0, usableW - 2);
  let cols = Math.floor(fitW / (fontSize * ratio));
  let rows = Math.floor(usableH / (fontSize * lineHeight));
  if (cols < ATTACH_RESIZE_COLS_MIN && fontSize > minFont) {
    fontSize = minFont;
    cols = Math.floor(fitW / (fontSize * ratio));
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

export interface InteractiveReadyPlan {
  initialCols: number;
  initialRows: number;
  initialFontSize: number;
  resizeRequest: { cols: number; rows: number } | null;
}

/** Plan interactive `onReady`: match `xterm` to the server's initial snapshot grid
 *  first (temporarily scaling font if wider than the viewport) so initial ANSI
 *  positioning never collides, while requesting a resize to `fitted` when needed. */
export function planInteractiveReady(
  ready: { cols: number; rows: number },
  fitted: Pick<InteractiveGrid, "cols" | "rows" | "fontSize">,
  hostWidthPx: number,
  charAdvanceRatio = MONO_CHAR_ADVANCE_RATIO,
): InteractiveReadyPlan {
  const initialFontSize =
    ready.cols > fitted.cols
      ? fitScreenFontSize(hostWidthPx, ready.cols, charAdvanceRatio)
      : fitted.fontSize;
  const needsResize = ready.cols !== fitted.cols || ready.rows !== fitted.rows;
  return {
    initialCols: ready.cols,
    initialRows: ready.rows,
    initialFontSize,
    resizeRequest: needsResize ? { cols: fitted.cols, rows: fitted.rows } : null,
  };
}

/** Resolve the font size for an incoming interactive `onSize` event so that once
 *  the remote PTY confirms `cols <= fitted.cols` (or matches our requested cols),
 *  fontSize cleanly restores to `fitted.fontSize` instead of staying downscaled. */
export function resolveInteractiveSizeFont(
  size: { cols: number; rows: number },
  fitted: Pick<InteractiveGrid, "cols" | "rows" | "fontSize">,
  hostWidthPx: number,
  charAdvanceRatio = MONO_CHAR_ADVANCE_RATIO,
  requestedCols: number | null = null,
): number {
  if (size.cols <= fitted.cols || (requestedCols !== null && size.cols <= requestedCols)) {
    return fitted.fontSize;
  }
  return fitScreenFontSize(hostWidthPx, size.cols, charAdvanceRatio);
}

export type InteractiveKeyAction = "copy-selection" | "passthrough";

export const interactiveKeyAction = (
  event: ObserveKeyLike,
  hasSelection: boolean,
): InteractiveKeyAction => (observePassiveKey(event, hasSelection) ? "copy-selection" : "passthrough");

export const shouldUseInteractiveAttach = (roleCanMutate: boolean, observeOnly: boolean): boolean =>
  roleCanMutate && !observeOnly;

/** Auto mode defaults to observe-only unless the caller has verified an
 *  operator session (`readOnly === false`) and the terminal is interactive. */
export const resolveObserveInteractive = (readOnly: boolean, observeOnly: boolean): boolean =>
  !readOnly && !observeOnly;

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
  if (attach.closed || attach.liveAddress === null || !attach.interactiveAttach) {
    return { kind: "fallback" };
  }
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

const QUICK_KEY_SPECS: readonly {
  id: string;
  label: string;
  data: string;
  zh: string;
  en: string;
}[] = [
  {
    id: "ctrl-c",
    label: "Ctrl+C",
    data: "\x03",
    zh: "发送 Ctrl+C：无选区时中断前台进程（SIGINT）；有选区时 Ctrl+C 复制选区",
    en: "Send Ctrl+C: interrupts the foreground process (SIGINT) without a selection; with a selection it copies",
  },
  { id: "esc", label: "Esc", data: "\x1b", zh: "发送 Esc（退出弹窗/菜单）", en: "Send Esc (dismiss dialogs/menus)" },
  { id: "tab", label: "Tab", data: "\t", zh: "发送 Tab（补全/焦点切换）", en: "Send Tab (completion / focus)" },
  { id: "up", label: "↑", data: "\x1b[A", zh: "发送 ↑（上一条历史）", en: "Send Up arrow (previous history)" },
  { id: "down", label: "↓", data: "\x1b[B", zh: "发送 ↓（下一条历史）", en: "Send Down arrow (next history)" },
  { id: "enter", label: "Enter", data: "\r", zh: "发送 Enter（执行/换行）", en: "Send Enter (run / newline)" },
];

export const QUICK_INPUT_KEYS: readonly { id: string; label: string; data: string }[] =
  QUICK_KEY_SPECS.map(({ id, label, data }) => ({ id, label, data }));

export function quickKeyTitle(id: string, locale: Locale): string {
  const spec = QUICK_KEY_SPECS.find((k) => k.id === id);
  return spec ? tr(locale, spec.zh, spec.en) : id;
}

export interface AgentStatusPill {
  label: string;
  tone: BadgeTone;
  live: boolean;
  detail: string | null;
}

const AGENT_STATUS_META: Record<AgentStatus, [string, string, BadgeTone, boolean]> = {
  working: ["运行中", "Working", "info", true],
  blocked: ["等待输入", "Needs input", "warning", false],
  idle: ["空闲", "Idle", "success", false],
  unknown: ["未知", "Unknown", "neutral", false],
};

const AGENT_PHASE_META: Record<AgentPhase, [string, string, BadgeTone, boolean]> = {
  working: ["运行中", "Working", "info", true],
  waiting_input: ["等待输入", "Needs input", "warning", false],
  waiting_approval: ["等待审批", "Needs approval", "warning", false],
  rate_limited: ["已限流", "Rate limited", "warning", false],
  idle: ["空闲", "Idle", "success", false],
  error: ["执行异常", "Error", "danger", false],
  unknown: ["未知", "Unknown", "neutral", false],
};

export function agentPhasePill(phase: AgentPhase, locale: Locale): AgentStatusPill {
  const [zh, en, tone, live] = AGENT_PHASE_META[phase];
  return { label: tr(locale, zh, en), tone, live, detail: null };
}

function agentStatusLabel(status: AgentStatus, locale: Locale): AgentStatusPill {
  const [zh, en, tone, live] = AGENT_STATUS_META[status];
  return { label: tr(locale, zh, en), tone, live, detail: null };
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

export const terminalStatusPill = (
  t: Pick<DiscoveredTerminal, "state" | "agent_status"> & { agent_phase?: AgentPhase | null },
  locale: Locale,
): AgentStatusPill => {
  const pill =
    t.state.state === "exited"
      ? exitedLabel(t.state.cause, locale)
      : t.agent_phase
        ? agentPhasePill(t.agent_phase, locale)
        : agentStatusLabel(t.agent_status, locale);
  return {
    ...pill,
    detail: t.state.state === "live" && t.state.pid !== null ? `PID ${t.state.pid}` : null,
  };
};

const ANSI_CLASS: Record<AnsiColorTone, [string, string]> = {
  danger: ["text-destructive", "bg-fail-tint"],
  success: ["text-success", "bg-ok-tint"],
  warning: ["text-warning", "bg-wait-tint"],
  info: ["text-info", "bg-info-tint"],
  accent: ["text-info", "bg-info-tint"],
  purple: ["text-jev", "bg-judge-tint"],
  muted: ["text-faint-foreground", "bg-white/10"],
  bright: ["text-foreground", "bg-white/10"],
};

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
    span.fg && ANSI_CLASS[span.fg][0],
    span.bg && ANSI_CLASS[span.bg][1],
  );
}

export const utf8ByteLength = utf8Bytes;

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
    agent.current_activity ?? "",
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

export const isT3CodeTerminal = (
  agent: Pick<DiscoveredTerminal, "labels"> | null | undefined,
): boolean =>
  agent?.labels?.["spawn.carrier"] === "t3_code" ||
  agent?.labels?.["spawn.source"] === "t3_code";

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
    const isT3 = terminal.labels?.["spawn.carrier"] === "t3_code";
    return {
      label: isT3 ? "T3 Code" : tr(locale, "可交互", "Interactive"),
      tone: "success",
      hint: isT3
        ? tr(locale, "T3 Code 线程：可直接发送消息或中断运行。", "T3 Code thread: send messages or interrupt directly.")
        : tr(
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

export const DARK_TOOLBAR_HEIGHT = "h-7 pointer-coarse:h-10";
export const DARK_SEGMENTED_SHELL =
  "inline-flex h-7 items-center rounded-md border border-white/[0.12] bg-white/[0.04] p-0.5 font-mono text-[11px] pointer-coarse:h-10";
export const DARK_SEGMENTED_ITEM =
  "inline-flex h-full items-center rounded-[5px] px-2 leading-none whitespace-nowrap transition-colors";
export const DARK_SEGMENTED_ACTIVE = "bg-white/[0.14] font-medium text-foreground";
export const DARK_SEGMENTED_INACTIVE = "text-muted-foreground hover:text-foreground";
export const DARK_TOOLBAR_BUTTON =
  "inline-flex h-7 items-center gap-1.5 rounded-md border px-2 font-mono text-[11px] leading-none whitespace-nowrap transition-colors pointer-coarse:h-10";
export const DARK_BTN = cx(
  DARK_TOOLBAR_BUTTON,
  "border-white/[0.14] bg-white/[0.05] text-foreground hover:bg-white/[0.1]",
  FOCUS_RING,
);

export function terminalCarrierLabel(
  agent: DiscoveredTerminal | null | undefined,
  locale: Locale,
): string | null {
  const carrier = agent?.labels?.["spawn.carrier"];
  return !carrier
    ? null
    : carrier === "t3_code"
      ? "T3 Code"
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

const CONFLICT_COPY: [string, string] = [
  "终端状态冲突，请刷新后重试（HTTP 409）",
  "Terminal state conflict; refresh and retry (HTTP 409)",
];
const AGENT_ERR_COPY: Record<AgentHttpError["kind"], [string, string]> = {
  unauthorized: ["会话认证已失效（HTTP 401）", "Session unauthorized (HTTP 401)"],
  forbidden_readonly: [
    "当前凭据为只读权限，禁止发送操作（HTTP 403）",
    "Read-only credentials cannot send actions (HTTP 403)",
  ],
  forbidden_external: [
    "无权查看外部终端（HTTP 403）",
    "External terminals are hidden for this session (HTTP 403)",
  ],
  forbidden_origin: ["来源校验被拒绝（HTTP 403）", "Origin rejected by server (HTTP 403)"],
  not_found: ["终端不存在或已退出（HTTP 404）", "Terminal not found or exited (HTTP 404)"],
  guard_mismatch: [
    "屏幕版本已变化，已拦截误操作（HTTP 409）",
    "Screen guard changed; action blocked cleanly (HTTP 409)",
  ],
  unobservable_selection: [
    "纯文本快照不支持带选区校验的操作（HTTP 409）",
    "Plain-text screen cannot verify selection (HTTP 409)",
  ],
  idempotency_conflict: CONFLICT_COPY,
  state_conflict: CONFLICT_COPY,
  bad_request: ["请求参数无效（HTTP 400）", "Invalid request parameters (HTTP 400)"],
  unavailable: ["终端服务暂不可用（HTTP 503）", "Terminal service unavailable (HTTP 503)"],
  network: ["网络连接失败，请稍后重试", "Network request failed; retry shortly"],
};

export const classifyAgentErrorText = (error: AgentHttpError, locale: Locale): string =>
  trKey(locale, AGENT_ERR_COPY, error.kind);

const ENGINE_PRODUCT_NAMES: Record<string, string> = {
  claude: "Claude",
  "claude-code": "Claude",
  agy: "Antigravity",
  antigravity: "Antigravity",
  codex: "Codex",
  gemini: "Gemini",
};

export function formatEngineLabel(engine: string | null | undefined): string | null {
  const trimmed = engine?.trim();
  if (!trimmed) return null;
  const known = ENGINE_PRODUCT_NAMES[trimmed.toLowerCase()];
  if (known) return known;
  return trimmed.charAt(0).toUpperCase() + trimmed.slice(1);
}

export const stripTerminalMachine = (address: string, machine: string | null): string =>
  machine && (address.startsWith(`${machine}/`) || address.startsWith(`${machine}:`))
    ? address.slice(machine.length + 1)
    : address;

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
    | "agent_phase"
    | "labels"
  >,
  locale: Locale,
): TerminalSidebarRowMeta {
  const machine = terminal.machine?.trim() || terminalMachine(terminal.address);
  const shortAddress = stripTerminalMachine(terminal.address, machine);
  const rawName = terminal.name?.trim() || null;
  const rawTitle = terminal.title?.trim() || null;
  const agentLabel = terminal.agent?.trim()
    ? (formatEngineLabel(terminal.agent) ?? shortAgentId(terminal.agent.trim()))
    : null;
  const procName = terminal.argv[0]?.trim().split("/").filter(Boolean).pop()?.trim() || null;
  const distinct = (v: string | null) =>
    v && !isHostnameLike(v, machine) && v !== terminal.address ? v : null;
  const title =
    distinct(rawName) ?? agentLabel ?? distinct(rawTitle) ?? rawName ?? procName ?? (shortAddress || terminal.address);
  const seen = new Set<string>([title.toLowerCase()]);
  const meta: string[] = [];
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
  const effectiveUnknown = terminal.agent_phase
    ? terminal.agent_phase === "unknown"
    : terminal.agent_status === "unknown";
  const status =
    terminal.state.state === "live" && effectiveUnknown ? null : rawStatus;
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
