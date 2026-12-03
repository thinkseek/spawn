// AgentObserveViewport — the @xterm/xterm observe surface for Issue #452
// PR 2B (Track 2B, Umbrella #263), R2 hardening per the Author R2 brief.
//
// This component is the ONLY place the xterm engine is instantiated. The
// engine + its CSS are loaded dynamically through xtermLoader (so the entry
// chunk never contains xterm and Vite emits the vendor-xterm split chunk),
// and the pure attach state machine (web/src/agentAttach.ts) drives the
// WebSocket. The browser sends exactly one frame type:
//   {"type":"ack","bytes":<n>}
// flushed from the OrderedTerminalWriter's write-completion callback through
// AckCreditTracker, bound to the exact socket that received the bytes.
//
// R2 guarantees:
//   * widthMode ("fit" | "one-to-one") only mutates Terminal.options.fontSize
//     and a data-xterm-font-size hook — never the PTY/WS grid;
//   * every WebSocket session owns a ViewSession (Terminal + FIFO writer +
//     ack tracker + monotonic connId context). A later `ready` (reconnect)
//     disposes the old Terminal, clears the host and builds a fresh one at the
//     new dims (xterm 6 reset() preserves its WriteBuffer, so recreation is
//     the deterministic isolation boundary);
//   * data writes and size resizes pass through OrderedTerminalWriter in
//     wire order; stale write callbacks are no-ops by session identity and
//     the socket-bound ack context;
//   * the key handler is uniformly passive (returns false): disableStdin
//     drops any mapped input and xterm never cancels keys, so Escape /
//     arrows / Enter / navigation keep their defaults; the copy chord with a
//     selection additionally triggers a best-effort clipboard write while
//     the native copy event remains the authoritative path.

import { useEffect, useRef } from "react";
import type { Terminal as XtermTerminal } from "@xterm/xterm";

import {
  AckCreditTracker,
  AgentAttachController,
  ATTACH_MAX_ATTEMPTS,
  OrderedTerminalWriter,
  type AttachConnectionState,
  type AttachReadyMessage,
  type AttachSizeMessage,
  type AttachWebSocketLike,
} from "../../agentAttach.ts";
import { postGlobalAgentAttachTicket } from "../../agentRuntimeApi.ts";
import {
  FIT_FONT_MAX_PX,
  MONO_CHAR_ADVANCE_RATIO,
  MONO_FONT_STACK,
  fitScreenFontSize,
  observePassiveKey,
  type ObserveWidthMode,
} from "./agentConsoleHelpers";
import { loadXterm } from "./xtermLoader";
import { resolveXtermTheme } from "./xtermTheme";

export interface AgentObserveViewportProps {
  /** Route grammar address (single path segment), already validated by the
   *  controller; the panel only mounts this for a selected scope. */
  address: string;
  /** Font presentation mode. Fit scales inside 9.5–12px to the host width;
   *  one-to-one pins 12px and scrolls. Neither resizes the PTY. */
  widthMode: ObserveWidthMode;
  /** State ADT transitions from the controller (forwarded to the panel). */
  onStateChange: (state: AttachConnectionState) => void;
  /** Server closed the stream with 1000 because the PTY exited: the panel
   *  refreshes the snapshot underlay immediately. */
  onTerminalExited?: () => void;
}

/** One live xterm session bound to one controller socket generation. */
interface ViewSession {
  /** Monotonic component-local session id (diagnostics/tests). */
  readonly id: number;
  readonly term: XtermTerminal;
  readonly writer: OrderedTerminalWriter;
  readonly tracker: AckCreditTracker;
}

/**
 * The real browser capabilities the xterm boot needs. The MiniDom rendered
 * harness (web/test/agentsConsoleRendered.test.ts) lacks ResizeObserver and
 * requestAnimationFrame, so the effect returns before touching the dynamic
 * xterm graph; the classic snapshot `<pre>` remains the tested surface there.
 */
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

/** Refine the monospace cell advance ratio with a 12px canvas measure,
 * mirroring AgentScreenPanel's snapshot measurement. Falls back to the
 * 0.6em stack estimate when canvas is unavailable or the measure is absurd. */
function measureCharAdvanceRatio(): number {
  try {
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

export function AgentObserveViewport({
  address,
  widthMode,
  onStateChange,
  onTerminalExited,
}: AgentObserveViewportProps) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  // Latest server grid (ready/size); the font-fit only ever mutates
  // Terminal.options.fontSize — never the PTY/grid dimensions.
  const colsRef = useRef<number>(INITIAL_COLS);
  const rowsRef = useRef<number>(INITIAL_ROWS);
  const charRatioRef = useRef<number>(MONO_CHAR_ADVANCE_RATIO);
  // Width mode is read inside the boot effect's closures without restarting
  // the WebSocket when the radio changes.
  const widthModeRef = useRef<ObserveWidthMode>(widthMode);
  widthModeRef.current = widthMode;
  // Assigned by the boot effect; the width-mode effect invokes it so a radio
  // change re-applies the font to the ACTIVE session only.
  const applyFontRef = useRef<() => void>(() => {});
  // Keep the boot effect's dependency list stable ([address]); callbacks are
  // read through refs so panel re-renders never restart the session.
  const onStateChangeRef = useRef(onStateChange);
  const onTerminalExitedRef = useRef(onTerminalExited);
  onStateChangeRef.current = onStateChange;
  onTerminalExitedRef.current = onTerminalExited;

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;

    let disposed = false;
    let controller: AgentAttachController | null = null;
    let resizeObserver: ResizeObserver | null = null;
    let activeSession: ViewSession | null = null;
    let sessionSeq = 0;
    let readyCount = 0;

    // R3 P1: data-xterm-live is driven STRICTLY by the current controller
    // state through this single funnel. It is "1" only on the `live`
    // emission (ready/size); every connecting/reconnecting/fallback/idle
    // transition drops it to "0" in the same synchronous call that forwards
    // the ADT to the panel. The CSS [data-xterm-live="0"] rule then hides
    // the frozen xterm host and removes its hit-testing, so the polled
    // snapshot <pre> stays visible/uncovered/interactive through recovery.
    // The ready edge also sets "1" explicitly below as the edge belt-and-
    // braces (the controller emits `live` immediately before onReady).
    const emitState = (state: AttachConnectionState): void => {
      if (disposed) return;
      host.dataset.xtermLive = state.kind === "live" ? "1" : "0";
      onStateChangeRef.current?.(state);
    };

    // Dispose one session's FIFO and xterm engine. Defined at effect scope so
    // the React cleanup (which runs after the async boot) can tear down the
    // active session even though createSession lives inside the boot IIFE.
    const teardownSession = (session: ViewSession): void => {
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

    // Apply the width-mode font to the active xterm session and publish the
    // resolved size for E2E/QA geometry assertions. 1:1 pins 12px; fit uses
    // the host's real client width and the measured cell ratio with the
    // half-step clamp inside [9.5, 12].
    const applyCurrentFont = (): void => {
      const session = activeSession;
      if (!session) return;
      const mode = widthModeRef.current;
      const next =
        mode === "one-to-one"
          ? FIT_FONT_MAX_PX
          : fitScreenFontSize(
              typeof host.clientWidth === "number" ? host.clientWidth : 0,
              colsRef.current,
              charRatioRef.current,
            );
      if (session.term.options.fontSize !== next) {
        session.term.options.fontSize = next;
      }
      host.dataset.xtermFontSize = String(next);
    };
    applyFontRef.current = applyCurrentFont;

    // Test/E2E observability hook: the recent buffer text as plain string,
    // plus the current grid. Real users never see these attributes.
    const publishBufferHook = (session: ViewSession | null = activeSession): void => {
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
        // interrupt the observe stream.
      }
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
        applyFontRef.current = () => {};
      };
    }

    void (async () => {
      try {
        const { Terminal: TerminalCtor } = await loadXterm();
        if (disposed) return;

        charRatioRef.current = measureCharAdvanceRatio();
        const theme = resolveXtermTheme(host);

        // Build one isolated xterm session. The custom key handler is
        // uniformly passive (return false): xterm skips its key mapping and
        // its cancel/preventDefault path, so no key is trapped and the
        // native copy event still reaches xterm's selection-copy listener.
        const createSession = (cols: number, rows: number): ViewSession => {
          const id = (sessionSeq += 1);
          const term = new TerminalCtor({
            cols,
            rows,
            disableStdin: true,
            cursorBlink: false,
            convertEol: false,
            scrollback: 5000,
            fontFamily: MONO_FONT_STACK,
            fontSize: FIT_FONT_MAX_PX,
            lineHeight: 1.25,
            theme,
          });
          term.attachCustomKeyEventHandler((event: KeyboardEvent) => {
            if (observePassiveKey(event, term.hasSelection())) {
              const selected = term.getSelection();
              if (selected && typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
                // Best-effort mirror; the native copy event is authoritative.
                navigator.clipboard.writeText(selected).catch(() => undefined);
              }
            }
            return false;
          });
          term.open(host);
          return { id, term, writer: new OrderedTerminalWriter(), tracker: new AckCreditTracker() };
        };

        // Boot session at the mandated 80x24; the first ready resets and
        // resizes it through the FIFO (R1 behavior).
        activeSession = createSession(INITIAL_COLS, INITIAL_ROWS);
        host.dataset.xtermCols = String(INITIAL_COLS);
        host.dataset.xtermRows = String(INITIAL_ROWS);
        host.dataset.xtermFontSize = String(FIT_FONT_MAX_PX);
        applyCurrentFont();
        publishBufferHook();

        controller = new AgentAttachController({
          location: {
            protocol: window.location.protocol,
            host: window.location.host,
          },
          mintTicket: (addr, signal) => postGlobalAgentAttachTicket(addr, signal),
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
            colsRef.current = message.cols;
            rowsRef.current = message.rows;
            host.dataset.xtermCols = String(message.cols);
            host.dataset.xtermRows = String(message.rows);

            if (readyCount === 1) {
              const session = activeSession;
              if (!session) return;
              // Clear boot artifacts, then apply the real grid AFTER any
              // queued output via the FIFO (ready is the first frame).
              session.term.reset();
              session.writer.enqueueSize(message.cols, message.rows, (c, r) => {
                if (activeSession === session && !disposed) session.term.resize(c, r);
              });
            } else {
              // Reconnect ready: isolate WriteBuffer/credit state with a
              // FRESH Terminal at the new dims. Dispose the old session and
              // empty the host so no stale xterm DOM/WriteBuffer survives.
              const old = activeSession;
              if (old) teardownSession(old);
              host.replaceChildren();
              const fresh = createSession(message.cols, message.rows);
              activeSession = fresh;
            }
            host.dataset.xtermLive = "1";
            applyCurrentFont();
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
            session.writer.enqueueSize(message.cols, message.rows, (c, r) => {
              if (activeSession === session && !disposed) session.term.resize(c, r);
            });
            applyCurrentFont();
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
                session.tracker.writeCompleted(byteCount);
                const frame = session.tracker.collectAck();
                if (frame && ctx.isActive()) {
                  ctx.ack(frame.bytes);
                }
                publishBufferHook(session);
              },
            );
          },
          onTerminalExited: () => {
            if (!disposed) onTerminalExitedRef.current?.();
          },
        });

        controller.start(address);

        resizeObserver = new ResizeObserver(() => {
          applyCurrentFont();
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
      applyFontRef.current = () => {};
      resizeObserver?.disconnect();
      // Stop first: its canceled emission is suppressed by `disposed`.
      controller?.stop();
      controller = null;
      if (activeSession) {
        teardownSession(activeSession);
        activeSession = null;
      }
    };
  }, [address]);

  // Re-apply font when the width-mode radio changes. The boot effect owns
  // the session; this effect only invokes its latest font closure.
  useEffect(() => {
    applyFontRef.current();
  }, [widthMode]);

  return <div ref={hostRef} className="agent-observe-host" data-xterm-host="" />;
}
