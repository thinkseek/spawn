// AgentObserveViewport — the @xterm/xterm terminal surface for the agent
// terminal work (Issue #452 PR 2B, Track 2B) and the native interactive
// upgrade (ttyd-style direct input).
//
// This component is the ONLY place the xterm engine is instantiated. The
// engine + its CSS are loaded dynamically through xtermLoader (so the entry
// chunk never contains xterm and Vite emits the vendor-xterm split chunk),
// and the pure attach state machine (web/src/agentAttach.ts) drives the
// WebSocket.
//
// Two modes:
//   * observe (default, and for viewer/observe_only carriers): xterm runs
//     with `disableStdin: true` and the uniformly passive key handler
//     (returns false); the browser sends only `{"type":"ack","bytes":n}`
//     flow-control frames flushed from the OrderedTerminalWriter's
//     write-completion callback through AckCreditTracker.
//   * interactive (operator + controllable terminal): xterm runs with
//     `disableStdin: false, cursorBlink: true`; `term.onData` forwards every
//     native keystroke/paste/IME/control chord through TerminalInputWriter
//     (64 KiB-safe chunks, Ctrl+C preemption) to `controller.sendInput`;
//     the custom key handler implements the smart Ctrl/Cmd+C copy-vs-interrupt
//     rule and passes all other keys through; a ResizeObserver debounce
//     recomputes the real cols×rows grid from the host size at a readable
//     13–14px font and applies `term.resize` + `controller.sendResize`, so the
//     terminal fills the viewport instead of shrinking to a fixed 80×24 block.
//
// R2 guarantees (observe path) are preserved: auto-fit only mutates font
// size/data hooks; every WebSocket session owns a ViewSession (Terminal +
// FIFO writer + ack tracker + conn context); reconnect recreates the Terminal
// at the new dims; stale write callbacks are no-ops by session identity.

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
import { peekGlobalAgents, postGlobalAgentAttachTicket } from "../../agentRuntimeApi.ts";
import { copyText } from "../../clipboard.ts";
import { getServeToken } from "../../api.ts";
import { TerminalInputWriter } from "../../terminalInput.ts";
import { createTerminalLinkProvider, type TerminalLinkRow } from "../../terminalLinks.ts";
import { classifyTokenRole } from "../../token.ts";
import { FOCUS_RING, cx, tr, useLocale } from "../ui";
import {
  FIT_FONT_MAX_PX,
  MONO_CHAR_ADVANCE_RATIO,
  MONO_FONT_STACK,
  computeInteractiveGrid,
  fitScreenFontSize,
  interactiveKeyAction,
  isObserveOnlyTerminal,
  isScrolledNearBottom,
  measureCharAdvanceRatio,
  observePassiveKey,
  type InteractiveGrid,
} from "./agentConsoleHelpers";
import { loadXterm } from "./xtermLoader";
import { resolveXtermTheme } from "./xtermTheme";

export interface AgentObserveViewportProps {
  /** Route grammar address (single path segment), already validated by the
   *  controller; the panel only mounts this for a selected scope. */
  address: string;
  /** State ADT transitions from the controller (forwarded to the panel). */
  onStateChange: (state: AttachConnectionState) => void;
  /** Server closed the stream with 1000 because the PTY exited: the panel
   *  refreshes the snapshot underlay immediately. */
  onTerminalExited?: () => void;
  /** Native interactive mode. When omitted the component auto-resolves from
   *  the current credential role and the cached terminal labels (operator +
   *  non-observe_only => interactive). Parents that know the role pass an
   *  explicit value (the standalone route receives the SessionRole). */
  interactive?: boolean;
  /** Optional ref receiving the live input writer so parent quick-key bars
   *  (Ctrl+C/Esc/Tab/Enter on mobile) share the typed-input path. */
  controllerRef?: { current: TerminalInputWriter | null };
}

/** One live xterm session bound to one controller socket generation. */
interface ViewSession {
  /** Monotonic component-local session id (diagnostics/tests). */
  readonly id: number;
  readonly term: XtermTerminal;
  readonly writer: OrderedTerminalWriter;
  readonly tracker: AckCreditTracker;
  ackTimer: number | null;
  ackCtx: AttachBinaryContext | null;
}

/** Scrollback follow state behind the jump-to-bottom pill. */
type FollowState = "bottom" | "away" | "new";

/** One buffer row as cells for the link finder (wide chars keep columns). */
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

/** The real browser capabilities the xterm boot needs. */
function observeCapable(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof document !== "undefined" &&
    typeof document.createElement === "function" &&
    typeof WebSocket !== "undefined" &&
    typeof ResizeObserver !== "undefined" &&
    typeof requestAnimationFrame === "function"
  );
}

/** Resolve the auto interactive default for callers that do not pass an
 * explicit prop (the #/agents panel and fleet detail). The server repeats
 * the role/label checks at ticket mint and answers 403/409 with a fallback
 * state if this client-side guess is wrong. */
function resolveAutoInteractive(address: string): boolean {
  try {
    const role = classifyTokenRole(getServeToken());
    if (role.kind === "viewer") return false;
    const cached = peekGlobalAgents();
    const terminal = cached?.agents.find((agent) => agent.address === address) ?? null;
    return !isObserveOnlyTerminal(terminal);
  } catch {
    return true;
  }
}

/**
 * Adapt the global browser WebSocket to the injectable AttachWebSocketLike
 * port. Handler slots live on the adapter so the controller's detach
 * (`ws.onmessage = null`) actually silences the underlying socket, and the
 * binaryType assignment is forwarded so binary frames arrive as ArrayBuffer.
 */
function createBrowserAttachSocket(
  url: string,
  protocols: readonly string[],
): AttachWebSocketLike {
  const socket = new WebSocket(url, [...protocols]);
  const adapter: AttachWebSocketLike = {
    get protocol(): string {
      return socket.protocol;
    },
    get readyState(): number {
      return socket.readyState;
    },
    get binaryType(): string | undefined {
      return socket.binaryType;
    },
    set binaryType(value: string | undefined) {
      if (value !== undefined) socket.binaryType = value as BinaryType;
    },
    send: (data: string) => {
      socket.send(data);
    },
    close: (code?: number, reason?: string) => {
      if (code === undefined) socket.close();
      else socket.close(code, reason);
    },
    onopen: null,
    onmessage: null,
    onclose: null,
    onerror: null,
  };
  socket.onopen = () => {
    adapter.onopen?.();
  };
  socket.onmessage = (event: MessageEvent) => {
    adapter.onmessage?.({ data: event.data });
  };
  socket.onclose = (event: CloseEvent) => {
    adapter.onclose?.({ code: event.code, reason: event.reason });
  };
  socket.onerror = () => {
    adapter.onerror?.();
  };
  return adapter;
}

const INITIAL_COLS = 80;
const INITIAL_ROWS = 24;
const BUFFER_HOOK_LINES = 60;
const BUFFER_HOOK_MAX_CHARS = 4000;
const BUFFER_HOOK_THROTTLE_MS = 150;
/** Coalesce small xterm ack frames so slow/high-RTT links avoid per-chunk WS uplink traffic. */
const ACK_COALESCE_BYTES = 8 * 1024;
const ACK_COALESCE_MS = 60;
/** Debounce for the interactive full-viewport grid recompute. */
const GRID_RESIZE_DEBOUNCE_MS = 80;
/** Fallback font size for a reconnecting interactive session before the next
 * ResizeObserver pass measures the host (kept inside the 13–14px band). */
const INTERACTIVE_FONT_FALLBACK = 14;

export function AgentObserveViewport({
  address,
  onStateChange,
  onTerminalExited,
  interactive: interactiveProp,
  controllerRef,
}: AgentObserveViewportProps) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  const internalControllerRef = useRef<TerminalInputWriter | null>(null);
  const controllerSink = controllerRef ?? internalControllerRef;
  const { locale } = useLocale();
  const [follow, setFollow] = useState<FollowState>("bottom");
  const jumpToBottomRef = useRef<() => void>(() => {});
  // Latest server grid (ready/size); the observe font-fit only ever mutates
  // Terminal.options.fontSize — never the PTY/WS grid in observe mode.
  const colsRef = useRef<number>(INITIAL_COLS);
  const rowsRef = useRef<number>(INITIAL_ROWS);
  const charRatioRef = useRef<number>(MONO_CHAR_ADVANCE_RATIO);
  // Keep the boot effect's dependency list stable ([address, interactive]);
  // callbacks are read through refs so panel re-renders never restart a session.
  const onStateChangeRef = useRef(onStateChange);
  const onTerminalExitedRef = useRef(onTerminalExited);
  onStateChangeRef.current = onStateChange;
  onTerminalExitedRef.current = onTerminalExited;

  const interactive = interactiveProp ?? resolveAutoInteractive(address);

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;

    let disposed = false;
    let controller: AgentAttachController | null = null;
    let resizeObserver: ResizeObserver | null = null;
    let bufferHookTimer: number | null = null;
    let gridDebounceTimer: number | null = null;
    let activeSession: ViewSession | null = null;
    let sessionSeq = 0;
    let readyCount = 0;
    // Confirmed by the server's `ready.mode`; starts at the optimistic boot
    // guess and flips cleanly if the server downgrades to `"observe"`.
    let sessionInteractive = interactive;
    // The interactive grid currently applied to the active xterm + controller.
    let appliedGrid: InteractiveGrid | null = null;
    const inputWriter = new TerminalInputWriter((chunk) => controller?.sendInput(chunk) ?? false);
    let followState: FollowState = "bottom";
    const setFollowState = (next: FollowState): void => {
      if (disposed || next === followState) return;
      followState = next;
      setFollow(next);
    };
    // Two scroll channels: xterm's scrollback and the host's overflow of a
    // grid taller than the pane. "At bottom" requires both.
    let hostPinned = true;
    // `grew`: a PTY chunk just landed (lights "new output" while scrolled up).
    const syncFollowFromViewport = (session: ViewSession | null, grew: boolean): void => {
      if (!session || activeSession !== session) return;
      const { viewportY, baseY } = session.term.buffer.active;
      const atBottom = viewportY >= baseY && hostPinned;
      setFollowState(atBottom ? "bottom" : grew || followState === "new" ? "new" : "away");
    };
    jumpToBottomRef.current = () => {
      activeSession?.term.scrollToBottom();
      host.scrollTop = host.scrollHeight;
      hostPinned = true;
      setFollowState("bottom");
      activeSession?.term.focus();
    };

    const clearBufferHookTimer = (): void => {
      if (bufferHookTimer !== null) {
        window.clearTimeout(bufferHookTimer);
        bufferHookTimer = null;
      }
    };
    const clearGridDebounce = (): void => {
      if (gridDebounceTimer !== null) {
        window.clearTimeout(gridDebounceTimer);
        gridDebounceTimer = null;
      }
    };

    // R3 P1: data-xterm-live is driven STRICTLY by the current controller
    // state through this single funnel. It is "1" only on the `live`
    // emission (ready/size); every connecting/reconnecting/fallback/idle
    // transition drops it to "0" in the same synchronous call that forwards
    // the ADT to the panel. The CSS [data-xterm-live="0"] rule then hides
    // the frozen xterm host and removes its hit-testing, so the polled
    // snapshot <pre> stays visible/uncovered/interactive through recovery.
    const emitState = (state: AttachConnectionState): void => {
      if (disposed) return;
      host.dataset.xtermLive = state.kind === "live" ? "1" : "0";
      if (state.kind !== "live") setFollowState("bottom");
      onStateChangeRef.current?.(state);
    };

    // Dispose one session's FIFO and xterm engine. Defined at effect scope so
    // the React cleanup (which runs after the async boot) can tear down the
    // active session even though createSession lives inside the boot IIFE.
    const clearAckTimer = (session: ViewSession): void => {
      if (session.ackTimer !== null) {
        window.clearTimeout(session.ackTimer);
        session.ackTimer = null;
      }
    };
    const flushSessionAck = (session: ViewSession): void => {
      clearAckTimer(session);
      if (disposed || activeSession !== session) return;
      const ctx = session.ackCtx;
      if (!ctx || !ctx.isActive()) return;
      const frame = session.tracker.collectAck();
      if (frame) ctx.ack(frame.bytes);
    };
    const teardownSession = (session: ViewSession): void => {
      clearBufferHookTimer();
      clearAckTimer(session);
      session.ackCtx = null;
      // Drop queued input; an interrupted bracketed paste is closed now or
      // before the next input on the reconnected socket.
      inputWriter.abort();
      try {
        session.writer.dispose();
      } catch {
        // Queue teardown is best-effort.
      }
      try {
        session.term.dispose();
      } catch {
        // xterm dispose during an async teardown race; React removes host.
      }
    };

    // Apply the OBSERVE fit font to the active xterm session and publish the
    // resolved size for geometry assertions. Fit uses the host's real client
    // width and the measured cell ratio with the half-step clamp inside
    // [9.5, 12]; horizontal overflow stays automatic on the host.
    const applyObserveFont = (): void => {
      const session = activeSession;
      if (!session) return;
      const next = fitScreenFontSize(
        typeof host.clientWidth === "number" ? host.clientWidth : 0,
        colsRef.current,
        charRatioRef.current,
      );
      if (session.term.options.fontSize !== next) {
        session.term.options.fontSize = next;
      }
      host.dataset.xtermFontSize = String(next);
    };

    // Recompute and apply the INTERACTIVE full-viewport grid. Called on boot
    // and on ResizeObserver debounce.
    const applyInteractiveGrid = (): void => {
      const session = activeSession;
      if (!session) return;
      const grid = computeInteractiveGrid({
        widthPx: host.clientWidth,
        heightPx: host.clientHeight,
        charAdvanceRatio: charRatioRef.current,
      });
      const unchanged =
        appliedGrid !== null &&
        appliedGrid.cols === grid.cols &&
        appliedGrid.rows === grid.rows &&
        appliedGrid.fontSize === grid.fontSize;
      appliedGrid = grid;
      colsRef.current = grid.cols;
      rowsRef.current = grid.rows;
      host.dataset.xtermCols = String(grid.cols);
      host.dataset.xtermRows = String(grid.rows);
      host.dataset.xtermFontSize = String(grid.fontSize);
      if (session.term.options.fontSize !== grid.fontSize) {
        session.term.options.fontSize = grid.fontSize;
      }
      if (session.term.cols !== grid.cols || session.term.rows !== grid.rows) {
        session.term.resize(grid.cols, grid.rows);
      }
      // Only push a resize to the PTY when the grid actually changed; the
      // controller also guards its own live/interactive state.
      if (!unchanged) {
        controller?.sendResize(grid.cols, grid.rows);
      }
    };

    const applyCurrentFont = (): void => {
      if (sessionInteractive) applyInteractiveGrid();
      else applyObserveFont();
    };

    // Test/E2E observability hook: the recent buffer text as plain string,
    // plus the current grid. Real users never see these attributes.
    const publishBufferHook = (session: ViewSession | null = activeSession): void => {
      clearBufferHookTimer();
      if (!session) return;
      try {
        const buffer = session.term.buffer.active;
        const lineCount = buffer.length;
        const start = Math.max(0, lineCount - BUFFER_HOOK_LINES);
        const lines: string[] = [];
        for (let i = start; i < lineCount; i += 1) {
          const line = buffer.getLine(i);
          if (line) lines.push(line.translateToString(true));
        }
        host.dataset.xtermBuffer = lines.join("\n").slice(0, BUFFER_HOOK_MAX_CHARS);
      } catch {
        // The buffer hook is diagnostic only; a parse/read failure must not
        // interrupt the stream.
      }
    };

    const scheduleBufferHook = (session: ViewSession): void => {
      if (disposed || activeSession !== session || bufferHookTimer !== null) return;
      bufferHookTimer = window.setTimeout(() => {
        bufferHookTimer = null;
        if (!disposed && activeSession === session) {
          publishBufferHook(session);
        }
      }, BUFFER_HOOK_THROTTLE_MS);
    };

    // Announce the boot phase immediately (the dynamic chunk may still load).
    emitState({
      kind: "connecting",
      reason: "connecting",
      canRetry: false,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    });

    if (!observeCapable()) {
      // MiniDom rendered harness: no xterm graph; the snapshot pre is tested.
      return () => {
        disposed = true;
      };
    }

    // Clicking the terminal focuses xterm's hidden textarea so the next key
    // stroke lands in the PTY (interactive) or at least the selection layer.
    const focusActiveTerm = (): void => {
      try {
        activeSession?.term.focus();
      } catch {
        // Terminal disposed mid-click; ignore.
      }
    };
    host.addEventListener("click", focusActiveTerm);

    // The agent's prompt sits on the bottom rows. A ready/size resize (applied
    // after the queued writes) and an observe-font refit land the view back
    // on them, unless the operator scrolled up — in xterm's scrollback or in
    // the host's overflow of a grid taller than the pane.
    const trackHostScroll = (): void => {
      hostPinned = isScrolledNearBottom(host);
      syncFollowFromViewport(activeSession, false);
    };
    host.addEventListener("scroll", trackHostScroll);
    const pinHostToBottom = (): void => {
      if (hostPinned) host.scrollTop = host.scrollHeight;
    };
    const resizeKeepingBottom = (session: ViewSession, cols: number, rows: number): void => {
      if (activeSession !== session || disposed) return;
      const buffer = session.term.buffer.active;
      const following = buffer.viewportY >= buffer.baseY;
      session.term.resize(cols, rows);
      if (following) session.term.scrollToBottom();
      pinHostToBottom();
    };

    void (async () => {
      try {
        const { Terminal: TerminalCtor } = await loadXterm();
        if (disposed) return;

        charRatioRef.current = measureCharAdvanceRatio();
        const theme = resolveXtermTheme(host);

        // Boot grid: interactive fills the host at 13–14px; observe boots at
        // the mandated 80x24 / 12px and lets the first ready reset+resize.
        const bootGrid: InteractiveGrid | null = interactive
          ? computeInteractiveGrid({
              widthPx: host.clientWidth,
              heightPx: host.clientHeight,
              charAdvanceRatio: charRatioRef.current,
            })
          : null;

        // Build one isolated xterm session. The key handler is mode-aware:
        // observe stays uniformly passive (return false); interactive uses
        // the smart copy-vs-interrupt rule and passes all other keys through
        // to xterm's native onData mapping.
        const createSession = (
          cols: number,
          rows: number,
          opts: { interactive: boolean; fontSize: number },
        ): ViewSession => {
          const id = (sessionSeq += 1);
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
            const isInteractiveNow = readyCount > 0 ? sessionInteractive : opts.interactive;
            if (isInteractiveNow) {
              const action = interactiveKeyAction(event, term.hasSelection());
              if (action === "copy-selection") {
                const selected = term.getSelection();
                if (selected) {
                  // Best-effort mirror; the native copy event remains the
                  // authoritative path and xterm's selection copy listener
                  // exports the selection.
                  void copyText(selected);
                }
                // Suppress xterm's key mapping so Ctrl+C with a selection
                // never sends \x03 to the foreground process.
                return false;
              }
              // Passthrough: xterm maps Ctrl+C (no selection) to \x03 and
              // fires onData; arrows/Tab/Esc/Enter/paste/IME all flow natively.
              return true;
            }
            if (observePassiveKey(event, term.hasSelection())) {
              const selected = term.getSelection();
              if (selected) void copyText(selected);
            }
            return false;
          });
          if (opts.interactive) {
            // Native typed input → chunked writer → controller WS input frame.
            // The controller self-gates on the confirmed interactive mode and open socket.
            term.onData((data) => {
              if (!disposed) inputWriter.sendInput(data);
            });
          }
          // Disposed together with the Terminal.
          term.registerLinkProvider(createTerminalLinkProvider((y) => readLinkRow(term, y)));
          term.open(host);
          const session: ViewSession = {
            id,
            term,
            writer: new OrderedTerminalWriter(),
            tracker: new AckCreditTracker(),
            ackTimer: null,
            ackCtx: null,
          };
          term.onScroll(() => syncFollowFromViewport(session, false));
          return session;
        };

        if (bootGrid) {
          appliedGrid = bootGrid;
          colsRef.current = bootGrid.cols;
          rowsRef.current = bootGrid.rows;
          activeSession = createSession(bootGrid.cols, bootGrid.rows, {
            interactive: true,
            fontSize: bootGrid.fontSize,
          });
          host.dataset.xtermCols = String(bootGrid.cols);
          host.dataset.xtermRows = String(bootGrid.rows);
          host.dataset.xtermFontSize = String(bootGrid.fontSize);
          host.dataset.interactive = "true";
        } else {
          activeSession = createSession(INITIAL_COLS, INITIAL_ROWS, {
            interactive: false,
            fontSize: FIT_FONT_MAX_PX,
          });
          host.dataset.xtermCols = String(INITIAL_COLS);
          host.dataset.xtermRows = String(INITIAL_ROWS);
          host.dataset.xtermFontSize = String(FIT_FONT_MAX_PX);
          host.dataset.interactive = "false";
          applyObserveFont();
        }
        publishBufferHook();

        controller = new AgentAttachController({
          location: {
            protocol: window.location.protocol,
            host: window.location.host,
          },
          mintTicket: (addr, signal, mode) => postGlobalAgentAttachTicket(addr, signal, mode),
          createWebSocket: createBrowserAttachSocket,
          setTimer: (fn, delayMs) => window.setTimeout(fn, delayMs),
          clearTimer: (handle) => window.clearTimeout(handle),
          isDocumentHidden: () => document.hidden,
          onVisibilityChange: (handler) => {
            document.addEventListener("visibilitychange", handler);
            return () => document.removeEventListener("visibilitychange", handler);
          },
          onState: emitState,
          onReady: (message: AttachReadyMessage) => {
            if (disposed) return;
            readyCount += 1;
            const confirmedInteractive = message.mode === "interactive";
            sessionInteractive = confirmedInteractive;
            host.dataset.interactive = confirmedInteractive ? "true" : "false";
            if (!confirmedInteractive) {
              appliedGrid = null;
              clearGridDebounce();
            }
            colsRef.current = message.cols;
            rowsRef.current = message.rows;
            host.dataset.xtermCols = String(message.cols);
            host.dataset.xtermRows = String(message.rows);

            if (readyCount === 1) {
              const session = activeSession;
              if (!session) return;
              if (interactive && !confirmedInteractive) {
                // Server downgraded the optimistic interactive boot to observe:
                // replace the boot session with a clean passive observe terminal
                // at the server's authoritative cols×rows.
                teardownSession(session);
                host.replaceChildren();
                activeSession = createSession(message.cols, message.rows, {
                  interactive: false,
                  fontSize: FIT_FONT_MAX_PX,
                });
              } else {
                // Clear boot artifacts, then apply the real grid AFTER any
                // queued output via the FIFO (ready is the first frame).
                session.term.reset();
                session.writer.enqueueSize(message.cols, message.rows, (c, r) =>
                  resizeKeepingBottom(session, c, r),
                );
              }
            } else {
              // Reconnect ready: isolate WriteBuffer/credit state with a
              // FRESH Terminal at the new dims. Dispose the old session and
              // empty the host so no stale xterm DOM/WriteBuffer survives.
              const old = activeSession;
              if (old) teardownSession(old);
              host.replaceChildren();
              const fresh = confirmedInteractive
                ? createSession(appliedGrid?.cols ?? message.cols, appliedGrid?.rows ?? message.rows, {
                    interactive: true,
                    fontSize: appliedGrid?.fontSize ?? INTERACTIVE_FONT_FALLBACK,
                  })
                : createSession(message.cols, message.rows, {
                    interactive: false,
                    fontSize: FIT_FONT_MAX_PX,
                  });
              activeSession = fresh;
              if (confirmedInteractive) {
                appliedGrid = computeInteractiveGrid({
                  widthPx: host.clientWidth,
                  heightPx: host.clientHeight,
                  charAdvanceRatio: charRatioRef.current,
                });
                host.dataset.xtermCols = String(appliedGrid.cols);
                host.dataset.xtermRows = String(appliedGrid.rows);
                host.dataset.xtermFontSize = String(appliedGrid.fontSize);
                fresh.term.options.fontSize = appliedGrid.fontSize;
                fresh.term.resize(appliedGrid.cols, appliedGrid.rows);
              }
            }
            host.dataset.xtermLive = "1";
            applyCurrentFont();
            pinHostToBottom();
            publishBufferHook();
          },
          onSize: (message: AttachSizeMessage) => {
            if (disposed) return;
            colsRef.current = message.cols;
            rowsRef.current = message.rows;
            host.dataset.xtermCols = String(message.cols);
            host.dataset.xtermRows = String(message.rows);
            const session = activeSession;
            if (!session) return;
            // Wire order: the size frame follows the output bytes the server
            // already sent; the FIFO applies the resize after those writes.
            session.writer.enqueueSize(message.cols, message.rows, (c, r) =>
              resizeKeepingBottom(session, c, r),
            );
            applyCurrentFont();
            pinHostToBottom();
            publishBufferHook();
          },
          onBinary: (bytes: ArrayBuffer, ctx) => {
            if (disposed) return;
            const session = activeSession;
            if (!session) return;
            const byteCount = bytes.byteLength;
            session.tracker.receive(byteCount);
            session.writer.enqueueData(
              new Uint8Array(bytes),
              (data, cb) => {
                session.term.write(data, cb);
              },
              () => {
                // Stale write callback (session replaced or viewport gone):
                // never touch the new tracker and never ack a newer socket.
                if (disposed || activeSession !== session) return;
                if (session.ackCtx && session.ackCtx !== ctx && session.ackCtx.isActive()) {
                  clearAckTimer(session);
                  const prev = session.tracker.collectAck();
                  if (prev) session.ackCtx.ack(prev.bytes);
                }
                session.ackCtx = ctx;
                session.tracker.writeCompleted(byteCount);
                if (session.tracker.coalescedBytes >= ACK_COALESCE_BYTES) {
                  flushSessionAck(session);
                } else if (session.ackTimer === null && ctx.isActive()) {
                  session.ackTimer = window.setTimeout(() => {
                    session.ackTimer = null;
                    flushSessionAck(session);
                  }, ACK_COALESCE_MS);
                }
                scheduleBufferHook(session);
                syncFollowFromViewport(session, true);
              },
            );
          },
          onTerminalExited: () => {
            if (!disposed) onTerminalExitedRef.current?.();
          },
        });

        controllerSink.current = inputWriter;
        controller.start(address, interactive
          ? { mode: "interactive", cols: bootGrid?.cols ?? INITIAL_COLS, rows: bootGrid?.rows ?? INITIAL_ROWS }
          : undefined);

        resizeObserver = new ResizeObserver(() => {
          if (disposed) return;
          if (!sessionInteractive) {
            applyCurrentFont();
            return;
          }
          // Debounce the full-grid recompute (~80ms) so drag-resizes do not
          // spam term.resize/WS resize frames; the last observation wins.
          clearGridDebounce();
          gridDebounceTimer = window.setTimeout(() => {
            gridDebounceTimer = null;
            if (disposed || !sessionInteractive) return;
            applyInteractiveGrid();
          }, GRID_RESIZE_DEBOUNCE_MS);
        });
        resizeObserver.observe(host);
      } catch (error) {
        if (disposed) return;
        emitState({
          kind: "fallback",
          reason: "network_error",
          canRetry: true,
          attempt: 0,
          maxAttempts: ATTACH_MAX_ATTEMPTS,
          detail: error instanceof Error ? error.message : String(error),
        });
      }
    })();

    return () => {
      disposed = true;
      clearBufferHookTimer();
      clearGridDebounce();
      host.removeEventListener("click", focusActiveTerm);
      host.removeEventListener("scroll", trackHostScroll);
      resizeObserver?.disconnect();
      inputWriter.dispose();
      // Stop first: its canceled emission is suppressed by `disposed`.
      controller?.stop();
      if (controllerSink.current === inputWriter) {
        controllerSink.current = null;
      }
      controller = null;
      if (activeSession) {
        teardownSession(activeSession);
        activeSession = null;
      }
    };
  }, [address, interactive]);

  // The pill is a sibling (the host's children are xterm-owned) anchored to
  // the absolutely positioned observe layer.
  return (
    <>
      <div ref={hostRef} className="agent-observe-host" data-xterm-host="" />
      {follow !== "bottom" && (
        <button
          type="button"
          data-terminal-jump={follow}
          onClick={() => jumpToBottomRef.current()}
          className={cx(
            "pointer-events-auto absolute bottom-3 right-5 z-10 inline-flex items-center gap-1.5 rounded-full border border-white/15 bg-black/75 px-3 py-1 text-micro text-foreground shadow-lg transition-colors hover:border-info/60 hover:text-info",
            FOCUS_RING,
          )}
        >
          {follow === "new" && <span className="size-1.5 rounded-full bg-info" aria-hidden="true" />}
          {follow === "new" ? tr(locale, "↓ 有新输出", "↓ New output") : tr(locale, "↓ 回到底部", "↓ Jump to bottom")}
        </button>
      )}
    </>
  );
}
