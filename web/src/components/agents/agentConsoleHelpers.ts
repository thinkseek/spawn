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
/** While the @xterm/xterm live observe stream is mounted and healthy the
 * snapshot underlay only needs a slow refresh (the WS carries output); the
 * faster 2s cadence remains for Snapshot mode and fallback. */
export const SNAPSHOT_POLL_LIVE_MS = 5_000;
/** Monospace stack shared by the snapshot `<pre>` measurement and the xterm
 * viewport (Issue #452 PR 2B). */
export const MONO_FONT_STACK =
  'ui-monospace, "SFMono-Regular", "SF Mono", "JetBrains Mono", Menlo, Consolas, "DejaVu Sans Mono", "Liberation Mono", monospace';
export const EVENTS_POLL_MS = 2_000;
export const QUEUE_POLL_MS = 2_500;

/** Fit-to-width terminal font band: never below a readable 9.5px, never
 * above the native 12px terminal size. Below the floor the viewport keeps
 * horizontal scrolling rather than tearing box borders. */
export const FIT_FONT_MIN_PX = 9.5;
export const FIT_FONT_MAX_PX = 12;
/** Advance width of one monospace cell as a fraction of font size; the app
 * mono stack measures close to 0.6em. The panel refines this with a canvas
 * measure when layout is available. */
export const MONO_CHAR_ADVANCE_RATIO = 0.6;

/**
 * Largest half-pixel-stepped monospace font size in
 * [`FIT_FONT_MIN_PX`, `FIT_FONT_MAX_PX`] whose `cols` cells fit
 * `availableWidthPx`. The half step is rounded DOWN: rounding to nearest can
 * step the font half a pixel wider than the measured viewport and let the
 * widest line tear into horizontal scroll on the Fit mode's own promise.
 * Invalid measurements fall back to the native max size; when even the floor
 * does not fit, the floor is returned and the caller scrolls horizontally.
 */
export function fitScreenFontSize(
  availableWidthPx: number,
  cols: number,
  charAdvanceRatio: number = MONO_CHAR_ADVANCE_RATIO,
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
  const ideal = availableWidthPx / (cols * ratio);
  const stepped = Math.floor(ideal * 2) / 2;
  return Math.min(FIT_FONT_MAX_PX, Math.max(FIT_FONT_MIN_PX, stepped));
}

/** Refine the monospace cell advance ratio with a 12px canvas measurement;
 * falls back to `MONO_CHAR_ADVANCE_RATIO` when canvas is unavailable. */
export function measureCharAdvanceRatio(): number {
  try {
    if (typeof document === "undefined" || typeof document.createElement !== "function") {
      return MONO_CHAR_ADVANCE_RATIO;
    }
    const canvas = document.createElement("canvas");
    const ctx = typeof canvas.getContext === "function" ? canvas.getContext("2d") : null;
    if (!ctx) return MONO_CHAR_ADVANCE_RATIO;
    ctx.font = `12px ${MONO_FONT_STACK}`;
    const measured = ctx.measureText("0".repeat(100)).width / 100 / 12;
    if (Number.isFinite(measured) && measured > 0.3 && measured < 1.2) {
      return measured;
    }
  } catch {
    // Canvas measurement is an enhancement; the ratio estimate suffices.
  }
  return MONO_CHAR_ADVANCE_RATIO;
}

/** Measure available horizontal content width (clientWidth minus horizontal
 * padding) of a scroll host element, returning null when unmeasured. */
export function measureContentWidthPx(
  node: { clientWidth?: unknown },
  fallbackPaddingX = 28,
): number | null {
  const clientWidth = typeof node.clientWidth === "number" ? node.clientWidth : 0;
  if (clientWidth <= 0) return null;
  let paddingX = fallbackPaddingX;
  try {
    if (typeof getComputedStyle === "function") {
      const computed = getComputedStyle(node as Element);
      const paddingLeft = Number.parseFloat(computed.paddingLeft);
      const paddingRight = Number.parseFloat(computed.paddingRight);
      if (Number.isFinite(paddingLeft) && Number.isFinite(paddingRight)) {
        paddingX = paddingLeft + paddingRight;
      }
    }
  } catch {
    // Minimal test stubs may lack Element/getComputedStyle support; use fallbackPaddingX.
  }
  return Math.max(0, clientWidth - paddingX);
}

function charDisplayWidth(codePoint: number): number {
  if (codePoint < 0x20 || (codePoint >= 0x7f && codePoint < 0xa0)) {
    return 0;
  }
  if (
    codePoint >= 0x1100 &&
    (codePoint <= 0x115f ||
      codePoint === 0x2329 ||
      codePoint === 0x232a ||
      (codePoint >= 0x2e80 && codePoint <= 0xa4cf && codePoint !== 0x303f) ||
      (codePoint >= 0xac00 && codePoint <= 0xd7a3) ||
      (codePoint >= 0xf900 && codePoint <= 0xfaff) ||
      (codePoint >= 0xfe10 && codePoint <= 0xfe19) ||
      (codePoint >= 0xfe30 && codePoint <= 0xfe6f) ||
      (codePoint >= 0xff00 && codePoint <= 0xff60) ||
      (codePoint >= 0xffe0 && codePoint <= 0xffe6) ||
      (codePoint >= 0x1f300 && codePoint <= 0x1faf8) ||
      (codePoint >= 0x20000 && codePoint <= 0x3fffd))
  ) {
    return 2;
  }
  return 1;
}

function lineDisplayCols(line: string): number {
  let cols = 0;
  for (const ch of line) {
    const cp = ch.codePointAt(0);
    if (cp !== undefined) {
      cols += charDisplayWidth(cp);
      if (cols >= 240) return 240;
    }
  }
  return cols;
}

/** Estimate display-column width of plain terminal text for Fit scaling
 * (counting fullwidth/CJK glyphs as 2 columns, clamped in `[40, 240]`;
 * empty text defaults to 80 columns). */
export function estimateTextCols(text: string): number {
  const trimmed = text.replace(/\n+$/, "");
  if (trimmed === "") return 80;
  let maxCols = 40;
  for (const line of trimmed.split("\n")) {
    const cols = lineDisplayCols(line);
    if (cols > maxCols) {
      maxCols = cols;
      if (maxCols >= 240) return 240;
    }
  }
  return maxCols;
}

/** Minimal keyboard event shape consumed by {@link observePassiveKey}. */
export interface ObserveKeyLike {
  key: string;
  ctrlKey?: boolean;
  metaKey?: boolean;
  altKey?: boolean;
}

/**
 * Classify a keydown on the strictly passive observe surface (R2 P1-2).
 *
 * The xterm viewport runs with `disableStdin: true` and its custom key
 * handler returns `false` for EVERY event, so xterm never maps a key to
 * stdin and never runs its `cancel(event, true)` preventDefault path. This
 * predicate names the one chord the surface actively preserves: a copy
 * shortcut (Ctrl/Cmd+C or Ctrl+Insert) while a text selection exists. The
 * component uses it for a best-effort `copyText` (clipboard.ts); the
 * authoritative copy is the browser's native copy event, which xterm's own
 * copy listener exports from the selection.
 *
 * Escape, arrows, Enter, Tab, PageUp/Down and Home/End never match: they
 * keep their browser/xterm defaults (focus movement, scroll) and are never
 * trapped. Alt-modified chords are excluded (Alt is a menu/navigation
 * modifier and must not be swallowed as copy).
 */
export function observePassiveKey(event: ObserveKeyLike, hasSelection: boolean): boolean {
  if (!hasSelection || event.altKey === true) return false;
  const copyChord =
    (event.ctrlKey === true || event.metaKey === true) &&
    (event.key === "c" || event.key === "C" || event.key === "Insert");
  return copyChord;
}

/** Readable monospace font band for the ttyd-style full-grid interactive
 * surface: 14px on roomy viewports, stepping down to 13px on narrow ones. */
export const INTERACTIVE_FONT_SIZE_PX = 14;
export const INTERACTIVE_FONT_MIN_PX = 13;
export const INTERACTIVE_LINE_HEIGHT = 1.25;

export interface InteractiveGridInput {
  /** Host content box width in CSS pixels. */
  widthPx: number;
  /** Host content box height in CSS pixels. */
  heightPx: number;
  /** Measured monospace cell advance as a fraction of font size. */
  charAdvanceRatio?: number;
  /** xterm line-height multiplier (must match the Terminal option). */
  lineHeight?: number;
  /** Reserved horizontal/vertical padding inside the host (px). */
  paddingX?: number;
  paddingY?: number;
  /** Override the starting font size (tests). */
  fontSize?: number;
}

export interface InteractiveGrid {
  /** Clamped protocol columns (2..=500). */
  cols: number;
  /** Clamped protocol rows (2..=200). */
  rows: number;
  /** Font size actually used for the xterm grid. */
  fontSize: number;
  /** Measured cell width in px at the chosen font. */
  cellWidthPx: number;
  /** Measured row height in px at the chosen font/line-height. */
  cellHeightPx: number;
}

/**
 * Compute the real `cols × rows` grid that fills the terminal host at a
 * readable 13–14px monospace size (ttyd-style), instead of scaling a fixed
 * 80×24 grid into a small letterboxed block. The result is clamped to the
 * protocol resize bounds shared with the Rust session parser.
 */
export function computeInteractiveGrid(input: InteractiveGridInput): InteractiveGrid {
  const ratio =
    typeof input.charAdvanceRatio === "number" &&
    Number.isFinite(input.charAdvanceRatio) &&
    input.charAdvanceRatio > 0
      ? input.charAdvanceRatio
      : MONO_CHAR_ADVANCE_RATIO;
  const lineHeight =
    typeof input.lineHeight === "number" && Number.isFinite(input.lineHeight) && input.lineHeight > 0
      ? input.lineHeight
      : INTERACTIVE_LINE_HEIGHT;
  const paddingX = typeof input.paddingX === "number" && Number.isFinite(input.paddingX) ? Math.max(0, input.paddingX) : 0;
  const paddingY = typeof input.paddingY === "number" && Number.isFinite(input.paddingY) ? Math.max(0, input.paddingY) : 0;
  const width = typeof input.widthPx === "number" && Number.isFinite(input.widthPx) ? Math.max(0, input.widthPx) : 0;
  const height = typeof input.heightPx === "number" && Number.isFinite(input.heightPx) ? Math.max(0, input.heightPx) : 0;

  let fontSize =
    typeof input.fontSize === "number" &&
    Number.isFinite(input.fontSize) &&
    input.fontSize >= INTERACTIVE_FONT_MIN_PX &&
    input.fontSize <= INTERACTIVE_FONT_SIZE_PX
      ? input.fontSize
      : INTERACTIVE_FONT_SIZE_PX;

  const usableWidth = Math.max(0, width - paddingX);
  const usableHeight = Math.max(0, height - paddingY);
  const cellWidth = (size: number) => size * ratio;
  const cellHeight = (size: number) => size * lineHeight;

  let cols = Math.floor(usableWidth / cellWidth(fontSize));
  let rows = Math.floor(usableHeight / cellHeight(fontSize));
  // On a very narrow host the 14px grid would collapse below the protocol
  // minimum; step the font down one half/full step to 13px and recompute.
  if (cols < ATTACH_RESIZE_COLS_MIN && fontSize > INTERACTIVE_FONT_MIN_PX) {
    fontSize = INTERACTIVE_FONT_MIN_PX;
    cols = Math.floor(usableWidth / cellWidth(fontSize));
    rows = Math.floor(usableHeight / cellHeight(fontSize));
  }
  const clamped = clampAttachGrid(cols, rows);
  return {
    cols: clamped.cols,
    rows: clamped.rows,
    fontSize,
    cellWidthPx: cellWidth(fontSize),
    cellHeightPx: cellHeight(fontSize),
  };
}

/**
 * Decide the custom key-handler action for the NATIVE interactive xterm.
 *
 * * With a selection, Ctrl/Cmd+C (or Ctrl+Insert) is a copy chord: the
 *   component writes the selection to the clipboard and returns `false` so
 *   xterm never maps it to `\x03` (the running process is not interrupted).
 * * Without a selection, Ctrl+C is a normal key: the handler returns `true`
 *   and xterm emits the native `\x03` through `onData` → WS input → PTY
 *   SIGINT. Every other key (arrows, Tab, Esc, Enter, paste chords, IME) is
 *   likewise passed through natively.
 */
export type InteractiveKeyAction = "copy-selection" | "passthrough";

export function interactiveKeyAction(
  event: ObserveKeyLike,
  hasSelection: boolean,
): InteractiveKeyAction {
  if (hasSelection && event.altKey !== true) {
    const copyChord =
      (event.ctrlKey === true || event.metaKey === true) &&
      (event.key === "c" || event.key === "C" || event.key === "Insert");
    if (copyChord) return "copy-selection";
  }
  return "passthrough";
}

/**
 * Whether a terminal should open in native interactive mode for the current
 * operator: write-capable role AND a carrier that is not explicitly
 * observe-only (`spawn.control === "observe_only"`, e.g. bare proc-* hosts).
 * The server repeats both checks at ticket mint and session open.
 */
export function shouldUseInteractiveAttach(
  roleCanMutate: boolean,
  observeOnly: boolean,
): boolean {
  return roleCanMutate && !observeOnly;
}

/** Where the operator types to an agent: straight into its live
 * interactive terminal, nowhere yet while that terminal connects, or the
 * reply box when there is no terminal to type in (none, observe-only,
 * failed, exited, or the agent closed). */
export type TerminalInputMode = { kind: "interactive" } | { kind: "connecting" } | { kind: "fallback" };

export function terminalInputMode(attach: {
  closed: boolean;
  liveAddress: string | null;
  interactiveAttach: boolean;
  attachState: AttachStateKind;
}): TerminalInputMode {
  if (attach.closed || attach.liveAddress === null || !attach.interactiveAttach) return { kind: "fallback" };
  switch (attach.attachState) {
    case "live":
      return { kind: "interactive" };
    case "idle":
    case "connecting":
    case "reconnecting":
      return { kind: "connecting" };
    case "fallback":
      return { kind: "fallback" };
  }
}

/** Within this many px of the bottom a terminal scroller counts as pinned
 * there: new output or a resize keeps the bottom rows (the agent's prompt)
 * in view. Scrolled further up, the operator is reading back; leave it. */
const PINNED_BOTTOM_SLACK_PX = 32;

export function isScrolledNearBottom(node: {
  scrollHeight: number;
  scrollTop: number;
  clientHeight: number;
}): boolean {
  return node.scrollHeight - node.scrollTop - node.clientHeight <= PINNED_BOTTOM_SLACK_PX;
}

/** Human-readable badge label for the live interaction mode. */
export function attachModeBadgeLabel(
  interactive: boolean,
  locale: Locale,
): string {
  return interactive
    ? tr(locale, "实时交互", "Interactive")
    : tr(locale, "只读观察", "Read-only");
}

/** Quick-key bar chords for touch/mobile: each maps to the raw bytes sent
 * through the interactive WS `input` frame (never the guarded HTTP action
 * path, so they work exactly like physical keys). Labels are language-neutral
 * key caps; the view supplies bilingual tooltips via {@link quickKeyTitle}.
 * The six caps cover the mobile essentials for a live shell: interrupt,
 * dismiss/escape, completion, history navigation and submit. */
export const QUICK_INPUT_KEYS: readonly {
  id: string;
  label: string;
  data: string;
}[] = [
  { id: "ctrl-c", label: "Ctrl+C", data: "\x03" },
  { id: "esc", label: "Esc", data: "\x1b" },
  { id: "tab", label: "Tab", data: "\t" },
  { id: "up", label: "↑", data: "\x1b[A" },
  { id: "down", label: "↓", data: "\x1b[B" },
  { id: "enter", label: "Enter", data: "\r" },
];

/** Bilingual tooltip for one mobile quick-key chord. Shared by the standalone
 * full-screen terminal and the Fleet/Home AgentDetail embedded panel so the
 * two surfaces never drift in wording or chord semantics. */
export function quickKeyTitle(id: string, locale: Locale): string {
  switch (id) {
    case "ctrl-c":
      return tr(
        locale,
        "发送 Ctrl+C：无选区时中断前台进程（SIGINT）；有选区时 Ctrl+C 复制选区",
        "Send Ctrl+C: interrupts the foreground process (SIGINT) without a selection; with a selection it copies",
      );
    case "esc":
      return tr(locale, "发送 Esc（退出弹窗/菜单）", "Send Esc (dismiss dialogs/menus)");
    case "tab":
      return tr(locale, "发送 Tab（补全/焦点切换）", "Send Tab (completion / focus)");
    case "up":
      return tr(locale, "发送 ↑（上一条历史）", "Send Up arrow (previous history)");
    case "down":
      return tr(locale, "发送 ↓（下一条历史）", "Send Down arrow (next history)");
    case "enter":
      return tr(locale, "发送 Enter（执行/换行）", "Send Enter (run / newline)");
    default:
      return id;
  }
}

export type OriginFilter = "all" | "spawn_managed" | "external";

/** The one status pill an agent gets: what an operator needs to know first. */
export interface AgentStatusPill {
  label: string;
  tone: BadgeTone;
  live: boolean;
  /** Everything folded into the pill, for its title. */
  detail: string | null;
}

function agentStatusLabel(status: AgentStatus, locale: Locale): AgentStatusPill {
  switch (status) {
    case "working":
      return { label: tr(locale, "运行中", "Working"), tone: "info", live: true, detail: null };
    case "blocked":
      return { label: tr(locale, "等待输入", "Needs input"), tone: "warning", live: false, detail: null };
    case "idle":
      return { label: tr(locale, "空闲", "Idle"), tone: "success", live: false, detail: null };
    case "unknown":
      return { label: tr(locale, "未知", "Unknown"), tone: "neutral", live: false, detail: null };
  }
}

function exitedLabel(
  cause: Extract<TerminalLiveState, { state: "exited" }>["cause"],
  locale: Locale,
): AgentStatusPill {
  switch (cause.kind) {
    case "code":
      return {
        label: tr(locale, `已退出 (${cause.code})`, `Exited (${cause.code})`),
        tone: cause.code === 0 ? "neutral" : "danger",
        live: false,
        detail: tr(locale, `退出码 ${cause.code}`, `exit code ${cause.code}`),
      };
    case "signal":
      return {
        label: tr(locale, `已终止 (${cause.signal})`, `Killed (${cause.signal})`),
        tone: "danger",
        live: false,
        detail: tr(locale, `信号 ${cause.signal}`, `signal ${cause.signal}`),
      };
    case "lost":
      return {
        label: tr(locale, "已失联", "Lost"),
        tone: "neutral",
        live: false,
        detail: cause.reason ?? null,
      };
  }
}

/** One status for a terminal, folded from what used to be four pills: its
 * process (live or exited), the observed health, the screen's agent status
 * and the session discovery. An exited process wins; then a health that
 * needs attention; then what the screen says the agent is doing. */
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
  if (live.state === "exited") {
    pill = exitedLabel(live.cause, locale);
  } else if (health !== null && health.health !== "healthy" && health.health !== "busy") {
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
  return { ...pill, detail: details.length > 0 ? details.join(" · ") : null };
}

/** The sidebar's status for a terminal: its process, then its agent status. */
export function terminalStatusPill(
  terminal: Pick<DiscoveredTerminal, "state" | "agent_status">,
  locale: Locale,
): AgentStatusPill {
  return primaryAgentStatus({
    live: terminal.state,
    agentStatus: terminal.agent_status,
    health: null,
    discovery: null,
    locale,
  });
}

/** The queue delivery modes, in plain words. */
export function queueModeLabel(
  mode: AgentQueueMode,
  locale: Locale,
): { label: string; hint: string } {
  switch (mode) {
    case "auto":
      return {
        label: tr(locale, "自动", "Auto"),
        hint: tr(locale, "空闲时立即送达，忙碌时排队", "Deliver now when idle, otherwise queue"),
      };
    case "steer":
      return {
        label: tr(locale, "插话", "Steer"),
        hint: tr(locale, "忙碌时打断当前回合并立即送达", "Interrupt a busy turn and deliver now"),
      };
    case "queue":
      return {
        label: tr(locale, "排队", "Queue"),
        hint: tr(locale, "不打扰当前回合，追加到队尾", "Append to the queue without disturbing the turn"),
      };
    case "interrupt":
      return {
        label: tr(locale, "中断后发送", "Interrupt + send"),
        hint: tr(locale, "先中断，再发送（可留空，仅中断）", "Interrupt, then send (leave empty to only interrupt)"),
      };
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

/** What the terminal answered to an action, in plain words. */
export function formatActionOutcome(outcome: TuiActionOutcome, locale: Locale): string {
  const turnOf = (turn: number) => tr(locale, `第 ${turn} 轮`, `turn ${turn}`);
  const statusOf = (status: string | null) =>
    status === null ? [] : [agentStatusLabel(asAgentStatus(status), locale).label];
  switch (outcome.outcome_kind) {
    case "text_sent":
      return [
        tr(locale, "已发送文本", "Text sent"),
        turnOf(outcome.turn),
        ...statusOf(outcome.status),
        ...(outcome.started === true ? [tr(locale, "新回合已开始", "new turn started")] : []),
      ].join(" · ");
    case "keys_sent":
      return [tr(locale, "已发送按键", "Keys sent"), turnOf(outcome.turn), ...statusOf(outcome.status)].join(" · ");
    case "interrupted":
      return tr(locale, "已中断", "Interrupted");
    case "waited":
      return tr(locale, "终端已稳定", "Terminal settled");
  }
}

function asAgentStatus(raw: string): AgentStatus {
  return raw === "idle" || raw === "working" || raw === "blocked" ? raw : "unknown";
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
    agent.labels?.["spawn.carrier"] ?? "",
    agent.origin.kind === "spawn_managed"
      ? agent.origin.owner_session
      : "external",
  ]
    .join(" ")
    .toLowerCase();
  return hay.includes(needle);
}

/**
 * True only when a carrier has no controllable input channel (`spawn.control === "observe_only"`,
 * e.g. bare host processes); interactive terminal carriers stay controllable.
 */
export function isObserveOnlyTerminal(
  agent: Pick<DiscoveredTerminal, "labels"> | null | undefined,
): boolean {
  return agent?.labels?.["spawn.control"] === "observe_only";
}

/**
 * The terminal to open by default when the URL names no detail: the first
 * controllable LIVE carrier (a Herdr spawn terminal the operator can type
 * into), then any live carrier (including an observe-only `proc-*` screen),
 * then a controllable exited carrier, then the first discovered terminal.
 * Picking a `proc-*` observe-only row first made `#/agents` open a pane the
 * user could not type into even though the live `spawn-*` agent terminal
 * was right there.
 */
export function preferredDefaultTerminal(
  terminals: readonly DiscoveredTerminal[],
): DiscoveredTerminal | null {
  const controllableLive = terminals.find(
    (terminal) => !isObserveOnlyTerminal(terminal) && terminal.state.state === "live",
  );
  if (controllableLive) return controllableLive;
  const anyLive = terminals.find((terminal) => terminal.state.state === "live");
  if (anyLive) return anyLive;
  const controllableExited = terminals.find((terminal) => !isObserveOnlyTerminal(terminal));
  return controllableExited ?? terminals[0] ?? null;
}

/** A short badge word for a carrier's interactivity, bilingual, with a
 * tooltip explaining why an observe-only row cannot be typed into. */
export function terminalControlBadge(
  terminal: Pick<DiscoveredTerminal, "state" | "labels">,
  locale: Locale,
): { label: string; hint: string; tone: "success" | "neutral" | "warning" } {
  if (isObserveOnlyTerminal(terminal)) {
    return {
      label: tr(locale, "仅观察", "Observe only"),
      hint: tr(
        locale,
        "只读观察载体（如 proc-* 进程）：不能向它输入；可交互的 Herdr 终端标为「可交互」。",
        "Observe-only carrier (e.g. a proc-* process): input is not possible; live Herdr terminals are badged Interactive.",
      ),
      tone: "neutral",
    };
  }
  if (terminal.state.state === "live") {
    return {
      label: tr(locale, "可交互", "Interactive"),
      hint: tr(
        locale,
        "实时 Herdr 终端：打开后可直接键盘输入。",
        "Live Herdr terminal: open it to type directly.",
      ),
      tone: "success",
    };
  }
  return {
    label: tr(locale, "已退出", "Exited"),
    hint: tr(locale, "该终端进程已退出。", "This terminal process has exited."),
    tone: "neutral",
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

/** Short carrier badge label for non-Herdr observe carriers, else `null`. */
export function terminalCarrierLabel(
  agent: DiscoveredTerminal | null | undefined,
  locale: Locale,
): string | null {
  const carrier = agent?.labels?.["spawn.carrier"];
  if (!carrier) return null;
  if (carrier === "process") return tr(locale, "进程", "process");
  return tr(locale, "外部终端", "external-pty");
}

export interface TerminalSidebarRowMeta {
  /** Primary display title for the sidebar terminal row. */
  title: string;
  /** Compact, deduplicated secondary metadata segments (`machine`, `agent`, `cwd`, or fallback address). */
  meta: string[];
  /** Machine host parsed from `terminal.machine` or `terminal.address`, if any. */
  machine: string | null;
  /** Address without any leading `<machine>/` or `<machine>:` prefix. */
  shortAddress: string;
  /** Known status pill; suppressed (`null`) for live terminals whose agent status is `unknown`. */
  status: AgentStatusPill | null;
  /** Full address, grid geometry, control hint, and PID/discovery detail for hover tooltip. */
  tooltip: string;
}

/** Strip a leading `<machine>/` or `<machine>:` prefix from a terminal address. */
export function stripTerminalMachine(address: string, machine: string | null): string {
  if (!machine) return address;
  if (address.startsWith(`${machine}/`) || address.startsWith(`${machine}:`)) {
    return address.slice(machine.length + 1);
  }
  return address;
}

function isHostnameLike(value: string, machine: string | null): boolean {
  if (!machine) return false;
  const lower = value.toLowerCase();
  const host = machine.toLowerCase();
  return lower === host || lower.startsWith(`${host}-`);
}

function argvBasename(argv: readonly string[]): string | null {
  const head = argv[0]?.trim();
  if (!head) return null;
  const base = head.split("/").filter(Boolean).pop()?.trim();
  return base || null;
}

/**
 * Derive clean, non-redundant display fields for one terminal row in
 * `AgentDiscoverySidebar`. Avoids putting machine prefixes or hostname-like
 * strings (e.g. `n199-016-196`) in the primary title when an agent or process
 * name is available, deduplicates repeated agent/name tokens, and omits the
 * noisy `unknown` pill on live external terminals.
 */
export function terminalSidebarRow(
  terminal: Pick<
    DiscoveredTerminal,
    "address" | "machine" | "name" | "title" | "argv" | "agent" | "cwd" | "cols" | "rows" | "turn" | "state" | "agent_status" | "labels"
  >,
  locale: Locale,
): TerminalSidebarRowMeta {
  const machine = terminal.machine?.trim() || terminalMachine(terminal.address);
  const shortAddress = stripTerminalMachine(terminal.address, machine);
  const rawName = terminal.name?.trim() || null;
  const rawTitle = terminal.title?.trim() || null;
  const rawAgent = terminal.agent?.trim() || null;
  const agentLabel = rawAgent ? shortAgentId(rawAgent) : null;
  const procName = argvBasename(terminal.argv);

  const title =
    (rawName && !isHostnameLike(rawName, machine) && rawName !== terminal.address ? rawName : null) ??
    (agentLabel || null) ??
    (rawTitle && !isHostnameLike(rawTitle, machine) && rawTitle !== terminal.address ? rawTitle : null) ??
    rawName ??
    procName ??
    (shortAddress || terminal.address);

  const seen = new Set<string>([title.toLowerCase()]);
  const meta: string[] = [];
  const pushMeta = (raw: string | null | undefined) => {
    const value = raw?.trim();
    if (!value) return;
    const key = value.toLowerCase();
    if (seen.has(key)) return;
    seen.add(key);
    meta.push(value);
  };

  pushMeta(machine);
  const beforeDetails = meta.length;
  pushMeta(agentLabel);
  pushMeta(terminal.cwd);
  if (meta.length === beforeDetails) {
    pushMeta(shortAddress);
  }

  const rawStatus = terminalStatusPill(terminal, locale);
  const status =
    terminal.state.state === "live" && terminal.agent_status === "unknown"
      ? null
      : rawStatus;
  const control = terminalControlBadge(terminal, locale);
  const tooltip = [
    terminal.address,
    `${terminal.cols}×${terminal.rows} · T${terminal.turn}`,
    control.hint,
    rawStatus.detail,
  ]
    .filter((part): part is string => Boolean(part))
    .join(" · ");

  return {
    title,
    meta,
    machine,
    shortAddress,
    status,
    tooltip,
  };
}

/** True when a captured terminal snapshot contains only empty/whitespace lines. */
export function isSnapshotVisuallyBlank(snapshot: TuiSnapshot | null): boolean {
  return snapshot !== null && snapshot.plain_lines.every((line) => line.trim().length === 0);
}
