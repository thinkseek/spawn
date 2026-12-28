import { useEffect, useRef, useState } from "react";
import type { Terminal as XtermTerminal } from "@xterm/xterm";
import {
  AckCreditTracker,
  AgentAttachController,
  ATTACH_MAX_ATTEMPTS,
  OrderedTerminalWriter,
  type AttachBinaryContext,
  type AttachConnectionState,
  type AttachReadyMessage,
  type AttachSizeMessage,
  type AttachWebSocketLike,
} from "../../agentAttach.ts";
import { postGlobalAgentAttachTicket } from "../../agentRuntimeApi.ts";
import { peekGlobalAgents } from "../../globalAgents.ts";
import { copyText } from "../../clipboard.ts";
import { useLatestRef } from "../../hooks/useCommon.ts";
import { isHoverOnlyMouseReport, TerminalInputWriter } from "../../terminalInput.ts";
import { createTerminalLinkProvider, type TerminalLinkRow } from "../../terminalLinks.ts";
import { FOCUS_RING, cx, useLocale } from "../ui";
import {
  DEFAULT_INTERACTIVE_COLS,
  DEFAULT_INTERACTIVE_ROWS,
  FIT_FONT_MAX_PX,
  INTERACTIVE_FONT_MIN_PX,
  INTERACTIVE_FONT_SIZE_PX,
  INTERACTIVE_LINE_HEIGHT,
  MOBILE_INTERACTIVE_FONT_PX,
  MOBILE_VIEWPORT_MAX_PX,
  MONO_CHAR_ADVANCE_RATIO,
  MONO_FONT_STACK,
  computeInteractiveGrid,
  fitScreenFontSize,
  interactiveKeyAction,
  isObserveOnlyTerminal,
  isScrolledNearBottom,
  measureCharAdvanceRatio,
  observePassiveKey,
  planInteractiveReady,
  resolveInteractiveSizeFont,
  resolveObserveInteractive,
  type InteractiveGrid,
} from "./agentConsoleHelpers";
import {
  computeTerminalFitGrid,
  probePinnedTerminal,
  type TerminalFitWindow,
} from "./terminalFit";
import { resolveXtermTheme } from "./xtermTheme";

function cachedLoader<T>(load: () => Promise<T>): () => Promise<T> {
  let pending: Promise<T> | null = null;
  return () => {
    if (pending === null) {
      const p = load();
      pending = p;
      p.catch(() => {
        if (pending === p) pending = null;
      });
    }
    return pending;
  };
}

const loadXtermTerminal = cachedLoader(() => import("@xterm/xterm").then((m) => m.Terminal));
const loadXtermCss = cachedLoader(() => import("@xterm/xterm/css/xterm.css").then(() => undefined));

export async function loadXterm(): Promise<{ Terminal: typeof XtermTerminal }> {
  const [Terminal] = await Promise.all([loadXtermTerminal(), loadXtermCss()]);
  return { Terminal };
}

export interface AgentObserveViewportProps {
  address: string;
  onStateChange: (state: AttachConnectionState) => void;
  onTerminalExited?: () => void;
  interactive?: boolean;
  readOnly?: boolean;
  controllerRef?: { current: TerminalInputWriter | null };
  /** The polled snapshot's pane size for `address`, while one is held. An
   *  interactive terminal that a multiplexer keeps smaller than this viewport
   *  (a window pinned by a smaller client) is fitted into the panel at it. */
  paneSize?: { cols: number; rows: number } | null;
}

interface ViewSession {
  readonly id: number;
  readonly term: XtermTerminal;
  readonly writer: OrderedTerminalWriter;
  readonly tracker: AckCreditTracker;
  ackTimer: number | null;
  ackCtx: AttachBinaryContext | null;
}

type FollowState = "bottom" | "away" | "new";

const INITIAL_COLS = DEFAULT_INTERACTIVE_COLS;
const INITIAL_ROWS = DEFAULT_INTERACTIVE_ROWS;
const BUFFER_HOOK_LINES = 60;
const BUFFER_HOOK_MAX_CHARS = 4000;
const BUFFER_HOOK_THROTTLE_MS = 150;
const ACK_COALESCE_BYTES = 8 * 1024;
const ACK_COALESCE_MS = 60;
const GRID_RESIZE_DEBOUNCE_MS = 80;
const FIT_PROBE_DELAY_MS = 700;

function readRenderedCellRatios(
  term: XtermTerminal,
  fontSize: number,
): { charRatio: number; lineHeightRatio: number } | null {
  try {
    const core = (
      term as unknown as {
        _core?: {
          _renderService?: {
            dimensions?: { css?: { cell?: { width?: number; height?: number } } };
          };
        };
      }
    )._core;
    const cell = core?._renderService?.dimensions?.css?.cell;
    const cellW = cell?.width;
    const cellH = cell?.height;
    if (
      typeof cellW === "number" &&
      typeof cellH === "number" &&
      Number.isFinite(cellW) &&
      Number.isFinite(cellH) &&
      cellW > 0 &&
      cellH > 0 &&
      fontSize > 0
    ) {
      const charRatio = cellW / fontSize;
      const lineHeightRatio = cellH / fontSize;
      if (charRatio > 0.3 && charRatio < 1.2 && lineHeightRatio >= 1.0 && lineHeightRatio < 2.5) {
        return { charRatio, lineHeightRatio };
      }
    }
  } catch {
    /* ignore xterm internal access errors */
  }
  return null;
}

function readLinkRow(term: XtermTerminal, y: number): TerminalLinkRow | undefined {
  const line = term.buffer.active.getLine(y);
  if (!line) return undefined;
  const cells: string[] = [];
  for (let x = 0; x < line.length; x += 1) {
    const cell = line.getCell(x);
    cells.push(cell?.getWidth() === 0 ? "" : cell?.getChars() || " ");
  }
  return { cells, isWrapped: line.isWrapped };
}

const observeCapable = (): boolean =>
  typeof window !== "undefined" &&
  typeof document !== "undefined" &&
  typeof document.createElement === "function" &&
  typeof WebSocket !== "undefined" &&
  typeof ResizeObserver !== "undefined" &&
  typeof requestAnimationFrame === "function";

function resolveAutoInteractive(address: string, readOnly: boolean): boolean {
  try {
    return resolveObserveInteractive(
      readOnly,
      isObserveOnlyTerminal(peekGlobalAgents()?.agents.find((a) => a.address === address) ?? null),
    );
  } catch {
    return false;
  }
}

function createBrowserAttachSocket(url: string, protocols: readonly string[]): AttachWebSocketLike {
  const socket = new WebSocket(url, [...protocols]);
  const adapter: AttachWebSocketLike = {
    get protocol() { return socket.protocol; },
    get readyState() { return socket.readyState; },
    get binaryType() { return socket.binaryType; },
    set binaryType(v: string | undefined) { if (v !== undefined) socket.binaryType = v as BinaryType; },
    send: (d) => socket.send(d),
    close: (code, reason) => (code === undefined ? socket.close() : socket.close(code, reason)),
    onopen: null,
    onmessage: null,
    onclose: null,
    onerror: null,
  };
  socket.onopen = () => adapter.onopen?.();
  socket.onmessage = (e: MessageEvent) => adapter.onmessage?.({ data: e.data });
  socket.onclose = (e: CloseEvent) => adapter.onclose?.({ code: e.code, reason: e.reason });
  socket.onerror = () => adapter.onerror?.();
  return adapter;
}

const clearTimer = (t: number | null) => {
  if (t !== null) window.clearTimeout(t);
  return null;
};

const safeCall = (fn: () => void) => {
  try {
    fn();
  } catch {
    /* noop */
  }
};

export function AgentObserveViewport({
  address,
  onStateChange,
  onTerminalExited,
  interactive: interactiveProp,
  readOnly = true,
  controllerRef,
  paneSize = null,
}: AgentObserveViewportProps) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const internalControllerRef = useRef<TerminalInputWriter | null>(null);
  const controllerSink = controllerRef ?? internalControllerRef;
  const paneSizeRef = useRef(paneSize);
  // The mounted viewport re-checks the fit whenever a poll reports the pane.
  const fitProbeRef = useRef<() => void>(() => {});
  const { t } = useLocale();
  const [follow, setFollow] = useState<FollowState>("bottom");
  const jumpToBottomRef = useRef<() => void>(() => {});
  const colsRef = useRef(INITIAL_COLS);
  const rowsRef = useRef(INITIAL_ROWS);
  const charRatioRef = useRef(MONO_CHAR_ADVANCE_RATIO);
  const onStateChangeRef = useLatestRef(onStateChange);
  const onTerminalExitedRef = useLatestRef(onTerminalExited);
  const interactive = interactiveProp ?? resolveAutoInteractive(address, readOnly);
  paneSizeRef.current = paneSize;
  const paneCols = paneSize?.cols,
    paneRows = paneSize?.rows;
  useEffect(() => {
    fitProbeRef.current();
  }, [paneCols, paneRows]);

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    let disposed = false;
    let sessionSeq = 0;
    let readyCount = 0;
    let hostPinned = true;
    let controller: AgentAttachController | null = null;
    let resizeObserver: ResizeObserver | null = null;
    let bufferHookTimer: number | null = null;
    let gridDebounceTimer: number | null = null;
    let activeSession: ViewSession | null = null;
    let sessionInteractive = interactive;
    let appliedGrid: InteractiveGrid | null = null;
    let pendingResizeCols: number | null = null;
    // The window a multiplexer keeps smaller than the viewport, once the live
    // buffer shows it; while set, the grid is that window and the font scales.
    let pinnedFit: TerminalFitWindow | null = null;
    // A fit that shrank the terminal was wrong for this terminal (its window
    // holds more than the polled pane); do not try again while it is mounted.
    let fitBlocked = false,
      fitProbeTimer: number | null = null;
    let followState: FollowState = "bottom";
    const inputWriter = new TerminalInputWriter((chunk) => controller?.sendInput(chunk) ?? false);

    const setDims = (cols: number, rows: number, fontSize?: number) => {
      colsRef.current = cols;
      rowsRef.current = rows;
      host.dataset.xtermCols = String(cols);
      host.dataset.xtermRows = String(rows);
      if (fontSize !== undefined) host.dataset.xtermFontSize = String(fontSize);
    };
    const viewportWidth = () =>
      typeof window !== "undefined" && Number.isFinite(window.innerWidth) && window.innerWidth > 0
        ? window.innerWidth
        : host.clientWidth;
    const interactiveMinFont = () =>
      viewportWidth() < MOBILE_VIEWPORT_MAX_PX ? MOBILE_INTERACTIVE_FONT_PX : INTERACTIVE_FONT_MIN_PX;
    const measureGrid = () => {
      const vw = viewportWidth();
      const targetFont = vw < MOBILE_VIEWPORT_MAX_PX ? MOBILE_INTERACTIVE_FONT_PX : INTERACTIVE_FONT_SIZE_PX;
      const rendered =
        activeSession && activeSession.term.options.fontSize === targetFont
          ? readRenderedCellRatios(activeSession.term, targetFont)
          : null;
      const ratio = rendered?.charRatio ?? measureCharAdvanceRatio(targetFont);
      // Before xterm renders, account for its integer cell-height rounding so initial
      // ?rows= matches the viewport cleanly without scrolling past row 0.
      const estLineHeight = Math.max(
        INTERACTIVE_LINE_HEIGHT,
        (Math.ceil(targetFont * INTERACTIVE_LINE_HEIGHT) + 2) / targetFont,
      );
      const lineHeight = rendered?.lineHeightRatio ?? estLineHeight;
      charRatioRef.current = ratio;
      return computeInteractiveGrid({
        widthPx: host.clientWidth,
        heightPx: host.clientHeight,
        viewportWidthPx: vw,
        charAdvanceRatio: ratio,
        lineHeight,
      });
    };

    const setFollowState = (next: FollowState) => {
      if (!disposed && next !== followState) {
        followState = next;
        setFollow(next);
      }
    };
    const syncFollow = (session: ViewSession | null, grew: boolean) => {
      if (!session || activeSession !== session) return;
      const { viewportY, baseY } = session.term.buffer.active;
      setFollowState(
        viewportY >= baseY && hostPinned
          ? "bottom"
          : grew || followState === "new"
            ? "new"
            : "away",
      );
    };
    jumpToBottomRef.current = () => {
      activeSession?.term.scrollToBottom();
      host.scrollTop = host.scrollHeight;
      hostPinned = true;
      setFollowState("bottom");
      activeSession?.term.focus();
    };

    const flushSessionAck = (s: ViewSession) => {
      s.ackTimer = clearTimer(s.ackTimer);
      if (disposed || activeSession !== s || !s.ackCtx?.isActive()) return;
      const frame = s.tracker.collectAck();
      if (frame) s.ackCtx.ack(frame.bytes);
    };
    const teardownSession = (s: ViewSession) => {
      bufferHookTimer = clearTimer(bufferHookTimer);
      s.ackTimer = clearTimer(s.ackTimer);
      s.ackCtx = null;
      safeCall(() => s.writer.dispose());
      safeCall(() => s.term.dispose());
    };
    const emitState = (state: AttachConnectionState) => {
      if (disposed) return;
      host.dataset.xtermLive = state.kind === "live" ? "1" : "0";
      if (state.kind === "live" && state.mode === "interactive") inputWriter.flush();
      if (state.kind !== "live") setFollowState("bottom");
      onStateChangeRef.current?.(state);
    };

    // The interactive grid: the full viewport, or the pinned window while one
    // is fitted. Called on boot, on ResizeObserver debounce and when a fit
    // starts or ends.
    const applyInteractiveGrid = (
      s: ViewSession | null = activeSession,
      notify = true,
      forceNotify = false,
    ) => {
      if (!s) return;
      const grid: InteractiveGrid = pinnedFit
        ? computeTerminalFitGrid({
            cols: pinnedFit.cols,
            rows: pinnedFit.rows,
            widthPx: host.clientWidth,
            heightPx: host.clientHeight,
            charAdvanceRatio: charRatioRef.current,
            lineHeight: INTERACTIVE_LINE_HEIGHT,
            minFontSize: interactiveMinFont(),
          })
        : measureGrid();
      const unchanged =
        appliedGrid !== null &&
        appliedGrid.cols === grid.cols &&
        appliedGrid.rows === grid.rows &&
        appliedGrid.fontSize === grid.fontSize;
      appliedGrid = grid;
      setDims(grid.cols, grid.rows, grid.fontSize);
      host.dataset.xtermFit = pinnedFit ? "pinned" : "full";
      if (s.term.options.fontSize !== grid.fontSize) s.term.options.fontSize = grid.fontSize;
      if (s.term.cols !== grid.cols || s.term.rows !== grid.rows) s.term.resize(grid.cols, grid.rows);
      if (notify && (forceNotify || !unchanged)) controller?.sendResize(grid.cols, grid.rows);
    };

    const applyCurrentFont = () => {
      const s = activeSession;
      if (!s) return;
      if (sessionInteractive) {
        applyInteractiveGrid(s, true);
        return;
      }
      const next = fitScreenFontSize(
        typeof host.clientWidth === "number" ? host.clientWidth : 0,
        colsRef.current,
        charRatioRef.current,
      );
      if (s.term.options.fontSize !== next) s.term.options.fontSize = next;
      host.dataset.xtermFontSize = String(next);
    };

    // The live terminal's latest screen, cell by cell; blank cells are " ".
    const readTermCell = (s: ViewSession) => (x: number, y: number): string => {
      const buf = s.term.buffer.active,
        line = buf.getLine(buf.baseY + y);
      if (!line) return "";
      const cell = line.getCell(x);
      return !cell || cell.getWidth() === 0 ? "" : cell.getChars() || " ";
    };
    // Wait for the stream to redraw the terminal at a new grid before looking
    // for a window pinned smaller than it.
    const scheduleFitProbe = (delayMs: number = FIT_PROBE_DELAY_MS) => {
      fitProbeTimer = clearTimer(fitProbeTimer);
      fitProbeTimer = window.setTimeout(() => {
        fitProbeTimer = null;
        evaluateTerminalFit();
      }, delayMs);
    };
    // Fit the terminal into the panel when a multiplexer keeps its window at
    // the polled pane's size, smaller than the grid the viewport asked for.
    // The live buffer must show the window: only its border and fill around
    // the pane rectangle, never another pane's text.
    const evaluateTerminalFit = () => {
      if (disposed) return;
      const s = activeSession,
        pane = paneSizeRef.current;
      if (!s || !sessionInteractive || !pane || fitBlocked) return;
      if (pinnedFit) {
        if (pane.cols === pinnedFit.cols && pane.rows === pinnedFit.paneRows) return;
        // The window no longer has the fitted size. If it got smaller, the
        // fitted client shrank it: the window holds more than the pane.
        if (pane.cols < pinnedFit.cols || pane.rows < pinnedFit.paneRows) fitBlocked = true;
        pinnedFit = null;
        applyInteractiveGrid();
        scheduleFitProbe();
        return;
      }
      pinnedFit = probePinnedTerminal({
        cols: s.term.cols,
        rows: s.term.rows,
        paneCols: pane.cols,
        paneRows: pane.rows,
        readCell: readTermCell(s),
      });
      if (pinnedFit) applyInteractiveGrid();
    };
    fitProbeRef.current = evaluateTerminalFit;
    const publishBufferHook = (s: ViewSession | null = activeSession) => {
      bufferHookTimer = clearTimer(bufferHookTimer);
      if (!s) return;
      safeCall(() => {
        const buf = s.term.buffer.active;
        const lines: string[] = [];
        for (let i = Math.max(0, buf.length - BUFFER_HOOK_LINES); i < buf.length; i += 1) {
          const l = buf.getLine(i);
          if (l) lines.push(l.translateToString(true));
        }
        host.dataset.xtermBuffer = lines.join("\n").slice(0, BUFFER_HOOK_MAX_CHARS);
      });
    };

    emitState({
      kind: "connecting",
      reason: "connecting",
      canRetry: false,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    });
    if (!observeCapable()) {
      return () => {
        disposed = true;
      };
    }

    const focusActiveTerm = () => safeCall(() => activeSession?.term.focus());
    const trackHostScroll = () => {
      hostPinned = isScrolledNearBottom(host);
      syncFollow(activeSession, false);
    };
    const pinHostToBottom = () => {
      if (hostPinned) host.scrollTop = host.scrollHeight;
    };
    const resizeKeepingBottom = (s: ViewSession, cols: number, rows: number) => {
      if (activeSession !== s || disposed) return;
      const following = s.term.buffer.active.viewportY >= s.term.buffer.active.baseY;
      s.term.resize(cols, rows);
      if (following) s.term.scrollToBottom();
      pinHostToBottom();
    };
    host.addEventListener("click", focusActiveTerm);
    host.addEventListener("scroll", trackHostScroll);

    void (async () => {
      try {
        const { Terminal: TerminalCtor } = await loadXterm();
        if (disposed) return;
        // Wait one layout frame if the host hasn't received its measured box yet,
        // so the WS attach URL carries fitted initial `?cols=&rows=` on mobile/desktop.
        if (host.clientWidth === 0 || host.clientHeight === 0) {
          await new Promise<void>((resolve) => window.requestAnimationFrame(() => resolve()));
          if (disposed) return;
        }
        const initialFontHint =
          viewportWidth() < MOBILE_VIEWPORT_MAX_PX
            ? MOBILE_INTERACTIVE_FONT_PX
            : INTERACTIVE_FONT_SIZE_PX;
        charRatioRef.current = measureCharAdvanceRatio(initialFontHint);
        const theme = resolveXtermTheme(host);
        const bootGrid = interactive ? measureGrid() : null;

        const createSession = (
          cols: number,
          rows: number,
          opts: { interactive: boolean; fontSize: number },
        ): ViewSession => {
          const term = new TerminalCtor({
            cols,
            rows,
            disableStdin: !opts.interactive,
            cursorBlink: opts.interactive,
            convertEol: false,
            scrollback: 5000,
            fontFamily: MONO_FONT_STACK,
            fontSize: opts.fontSize,
            lineHeight: 1.25,
            theme,
          });
          term.attachCustomKeyEventHandler((event: KeyboardEvent) => {
            const isInt = readyCount > 0 ? sessionInteractive : opts.interactive;
            const copySel = isInt
              ? interactiveKeyAction(event, term.hasSelection()) === "copy-selection"
              : observePassiveKey(event, term.hasSelection());
            if (copySel) {
              const sel = term.getSelection();
              if (sel) void copyText(sel);
              return false;
            }
            return isInt;
          });
          if (opts.interactive) {
            term.onData((data) => {
              if (!disposed && !isHoverOnlyMouseReport(data)) inputWriter.sendInput(data);
            });
          }
          term.registerLinkProvider(createTerminalLinkProvider((y) => readLinkRow(term, y)));
          term.open(host);
          const session: ViewSession = {
            id: ++sessionSeq,
            term,
            writer: new OrderedTerminalWriter(),
            tracker: new AckCreditTracker(),
            ackTimer: null,
            ackCtx: null,
          };
          term.onScroll(() => syncFollow(session, false));
          return session;
        };

        const initCols = bootGrid?.cols ?? INITIAL_COLS;
        const initRows = bootGrid?.rows ?? INITIAL_ROWS;
        const initFont = bootGrid?.fontSize ?? FIT_FONT_MAX_PX;
        if (bootGrid) appliedGrid = bootGrid;
        activeSession = createSession(initCols, initRows, {
          interactive: Boolean(bootGrid),
          fontSize: initFont,
        });
        setDims(initCols, initRows, initFont);
        host.dataset.interactive = bootGrid ? "true" : "false";
        if (!bootGrid) applyCurrentFont();
        publishBufferHook();

        const syncLayout = () => {
          applyCurrentFont();
          pinHostToBottom();
          publishBufferHook();
        };

        controller = new AgentAttachController({
          location: { protocol: window.location.protocol, host: window.location.host },
          mintTicket: (addr, signal, mode) => postGlobalAgentAttachTicket(addr, signal, mode),
          createWebSocket: createBrowserAttachSocket,
          setTimer: (fn, delayMs) => window.setTimeout(fn, delayMs),
          clearTimer: (h) => window.clearTimeout(h),
          isDocumentHidden: () => document.hidden,
          onVisibilityChange: (handler) => {
            document.addEventListener("visibilitychange", handler);
            return () => document.removeEventListener("visibilitychange", handler);
          },
          onState: emitState,
          onReady: (msg: AttachReadyMessage) => {
            if (disposed) return;
            readyCount += 1;
            const confirmedInteractive = msg.mode === "interactive";
            sessionInteractive = confirmedInteractive;
            host.dataset.interactive = confirmedInteractive ? "true" : "false";
            if (!confirmedInteractive) {
              inputWriter.abort();
              appliedGrid = null;
              pinnedFit = null;
              pendingResizeCols = null;
              gridDebounceTimer = clearTimer(gridDebounceTimer);
              fitProbeTimer = clearTimer(fitProbeTimer);
              setDims(msg.cols, msg.rows);
              if (readyCount === 1 && activeSession && !interactive) {
                const s = activeSession;
                s.term.reset();
                s.writer.enqueueSize(msg.cols, msg.rows, (c, r) => resizeKeepingBottom(s, c, r));
              } else {
                if (activeSession) teardownSession(activeSession);
                host.replaceChildren();
                activeSession = createSession(msg.cols, msg.rows, {
                  interactive: false,
                  fontSize: FIT_FONT_MAX_PX,
                });
              }
              host.dataset.xtermLive = "1";
              syncLayout();
              return;
            }
            // Interactive ready: initialize xterm at msg.cols×msg.rows first so the
            // server's initial snapshot (rendered at msg.cols×msg.rows) writes cleanly
            // without ANSI cursor-move collisions, temporarily scaling font if wider
            // than the viewport, while sending a resize to reflow remote PTYs to fitted.
            pinnedFit = null;
            const fitted = measureGrid();
            const plan = planInteractiveReady(msg, fitted, host.clientWidth, charRatioRef.current);
            pendingResizeCols = plan.resizeRequest ? plan.resizeRequest.cols : null;
            appliedGrid = {
              ...fitted,
              cols: plan.initialCols,
              rows: plan.initialRows,
              fontSize: plan.initialFontSize,
            };
            if (readyCount === 1 && activeSession) {
              const s = activeSession;
              s.term.reset();
              if (s.term.options.fontSize !== plan.initialFontSize) {
                s.term.options.fontSize = plan.initialFontSize;
              }
              s.writer.enqueueSize(plan.initialCols, plan.initialRows, (c, r) =>
                resizeKeepingBottom(s, c, r),
              );
            } else {
              if (activeSession) teardownSession(activeSession);
              host.replaceChildren();
              activeSession = createSession(plan.initialCols, plan.initialRows, {
                interactive: true,
                fontSize: plan.initialFontSize,
              });
            }
            setDims(plan.initialCols, plan.initialRows, plan.initialFontSize);
            host.dataset.xtermFit = "full";
            host.dataset.xtermLive = "1";
            if (plan.resizeRequest) {
              controller?.sendResize(plan.resizeRequest.cols, plan.resizeRequest.rows);
            }
            pinHostToBottom();
            publishBufferHook();
            scheduleFitProbe();
          },
          onSize: (msg: AttachSizeMessage) => {
            if (disposed || !activeSession) return;
            const s = activeSession;
            if (!sessionInteractive) {
              setDims(msg.cols, msg.rows);
              s.writer.enqueueSize(msg.cols, msg.rows, (c, r) => resizeKeepingBottom(s, c, r));
              syncLayout();
              return;
            }
            const fitted = pinnedFit
              ? computeTerminalFitGrid({
                  cols: pinnedFit.cols,
                  rows: pinnedFit.rows,
                  widthPx: host.clientWidth,
                  heightPx: host.clientHeight,
                  charAdvanceRatio: charRatioRef.current,
                  lineHeight: INTERACTIVE_LINE_HEIGHT,
                  minFontSize: interactiveMinFont(),
                })
              : measureGrid();
            const nextFont = resolveInteractiveSizeFont(
              msg,
              fitted,
              host.clientWidth,
              charRatioRef.current,
              pendingResizeCols,
            );
            if (pendingResizeCols !== null && msg.cols <= pendingResizeCols) {
              pendingResizeCols = null;
            }
            appliedGrid = {
              ...fitted,
              cols: msg.cols,
              rows: msg.rows,
              fontSize: nextFont,
            };
            setDims(msg.cols, msg.rows, nextFont);
            s.writer.enqueueSize(msg.cols, msg.rows, (c, r) => {
              if (activeSession !== s || disposed) return;
              if (s.term.options.fontSize !== nextFont) s.term.options.fontSize = nextFont;
              resizeKeepingBottom(s, c, r);
            });
            pinHostToBottom();
            publishBufferHook();
          },
          onBinary: (bytes: ArrayBuffer, ctx) => {
            if (disposed || !activeSession) return;
            const s = activeSession;
            const byteCount = bytes.byteLength;
            s.tracker.receive(byteCount);
            s.writer.enqueueData(
              new Uint8Array(bytes),
              (data, cb) => s.term.write(data, cb),
              () => {
                if (disposed || activeSession !== s) return;
                if (s.ackCtx && s.ackCtx !== ctx && s.ackCtx.isActive()) {
                  s.ackTimer = clearTimer(s.ackTimer);
                  const prev = s.tracker.collectAck();
                  if (prev) s.ackCtx.ack(prev.bytes);
                }
                s.ackCtx = ctx;
                s.tracker.writeCompleted(byteCount);
                if (s.tracker.coalescedBytes >= ACK_COALESCE_BYTES) flushSessionAck(s);
                else if (s.ackTimer === null && ctx.isActive()) {
                  s.ackTimer = window.setTimeout(() => {
                    s.ackTimer = null;
                    flushSessionAck(s);
                  }, ACK_COALESCE_MS);
                }
                if (bufferHookTimer === null) {
                  bufferHookTimer = window.setTimeout(() => {
                    bufferHookTimer = null;
                    if (!disposed && activeSession === s) publishBufferHook(s);
                  }, BUFFER_HOOK_THROTTLE_MS);
                }
                syncFollow(s, true);
              },
            );
          },
          onTerminalExited: () => {
            if (!disposed) onTerminalExitedRef.current?.();
          },
        });

        controllerSink.current = inputWriter;
        controller.start(
          address,
          interactive
            ? { mode: "interactive", cols: initCols, rows: initRows }
            : undefined,
        );

        resizeObserver = new ResizeObserver(() => {
          if (disposed) return;
          if (!sessionInteractive) {
            applyCurrentFont();
            return;
          }
          gridDebounceTimer = clearTimer(gridDebounceTimer);
          gridDebounceTimer = window.setTimeout(() => {
            gridDebounceTimer = null;
            // The panel changed: offer the terminal the full viewport once
            // more (a fitted window may no longer be pinned), then look again.
            pinnedFit = null;
            pendingResizeCols = null;
            if (!disposed && sessionInteractive) applyInteractiveGrid();
            scheduleFitProbe();
          }, GRID_RESIZE_DEBOUNCE_MS);
        });
        resizeObserver.observe(host);
      } catch (error) {
        if (!disposed) {
          emitState({
            kind: "fallback",
            reason: "network_error",
            canRetry: true,
            attempt: 0,
            maxAttempts: ATTACH_MAX_ATTEMPTS,
            detail: error instanceof Error ? error.message : String(error),
          });
        }
      }
    })();

    return () => {
      disposed = true;
      bufferHookTimer = clearTimer(bufferHookTimer);
      gridDebounceTimer = clearTimer(gridDebounceTimer);
      fitProbeTimer = clearTimer(fitProbeTimer);
      host.removeEventListener("click", focusActiveTerm);
      host.removeEventListener("scroll", trackHostScroll);
      resizeObserver?.disconnect();
      inputWriter.dispose();
      controller?.stop();
      if (controllerSink.current === inputWriter) controllerSink.current = null;
      if (activeSession) {
        teardownSession(activeSession);
        activeSession = null;
      }
    };
  }, [address, interactive]);

  return (
    <>
      <div ref={hostRef} className="agent-observe-host" data-xterm-host="" />
      {follow !== "bottom" && (
        <button
          type="button"
          data-terminal-jump={follow}
          onClick={() => jumpToBottomRef.current()}
          className={cx(
            "pointer-events-auto absolute right-5 bottom-3 z-10 inline-flex items-center gap-1.5",
            "rounded-full border border-white/15 bg-black/75 px-3 py-1 text-micro text-foreground",
            "shadow-lg transition-colors hover:border-info/60 hover:text-info",
            FOCUS_RING,
          )}
        >
          {follow === "new" && (
            <span className="size-1.5 rounded-full bg-info" aria-hidden="true" />
          )}
          {follow === "new" ? t("↓ 有新输出", "↓ New output") : t("↓ 回到底部", "↓ Jump to bottom")}
        </button>
      )}
    </>
  );
}
