// AgentObserveViewport — the @xterm/xterm observe surface for Issue #452
// PR 2B (Track 2B, Umbrella #263).
//
// This component is the ONLY place the xterm engine is instantiated. The
// engine + its CSS are loaded dynamically through xtermLoader (so the entry
// chunk never contains xterm and Vite emits the vendor-xterm split chunk),
// and the pure attach state machine (web/src/agentAttach.ts) drives the
// WebSocket. The browser sends exactly one frame type:
//   {"type":"ack","bytes":<n>}
// flushed from xterm's write completion callback through AckCreditTracker.
// There is no stdin/key/resize path here — takeover is PR 2C; the existing
// HTTP composer / Direct Keyboard / TuiChoice flows live in the panel and
// keep working unchanged.

import { useEffect, useRef } from "react";
import type { Terminal as XtermTerminal } from "@xterm/xterm";

import {
  AckCreditTracker,
  AgentAttachController,
  ATTACH_MAX_ATTEMPTS,
  type AttachConnectionState,
  type AttachReadyMessage,
  type AttachSizeMessage,
  type AttachWebSocketLike,
} from "../../agentAttach.ts";
import { postGlobalAgentAttachTicket } from "../../agentRuntimeApi.ts";
import {
  MONO_CHAR_ADVANCE_RATIO,
  MONO_FONT_STACK,
  fitScreenFontSize,
} from "./agentConsoleHelpers";
import { loadXterm } from "./xtermLoader";
import { resolveXtermTheme } from "./xtermTheme";

export interface AgentObserveViewportProps {
  /** Route grammar address (single path segment), already validated by the
   *  controller; the panel only mounts this for a selected address. */
  address: string;
  /** State ADT transitions from the controller (forwarded to the panel). */
  onStateChange: (state: AttachConnectionState) => void;
  /** Server closed the stream with 1000 because the PTY exited: the panel
   *  refreshes the snapshot underlay immediately. */
  onTerminalExited?: () => void;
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
    get binaryType(): string {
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
  onStateChange,
  onTerminalExited,
}: AgentObserveViewportProps) {
  const hostRef = useRef<HTMLDivElement | null>(null);
  // Latest server grid (ready/size); the font-fit only ever mutates
  // Terminal.options.fontSize — never the PTY/grid dimensions.
  const colsRef = useRef<number>(INITIAL_COLS);
  const rowsRef = useRef<number>(INITIAL_ROWS);
  const charRatioRef = useRef<number>(MONO_CHAR_ADVANCE_RATIO);
  // Keep the boot effect's dependency list stable ([address]); callbacks are
  // read through refs so panel re-renders never restart the session.
  const onStateChangeRef = useRef(onStateChange);
  const onTerminalExitedRef = useRef(onTerminalExited);
  onStateChangeRef.current = onStateChange;
  onTerminalExitedRef.current = onTerminalExited;

  useEffect(() => {
    const host = hostRef.current;
    if (!host || !observeCapable()) return;

    let disposed = false;
    let terminal: XtermTerminal | null = null;
    let controller: AgentAttachController | null = null;
    let resizeObserver: ResizeObserver | null = null;
    const tracker = new AckCreditTracker();
    // Bumped on every ready (one per WebSocket session). Write callbacks from
    // a superseded session are ignored for ack accounting.
    let sessionEpoch = 0;

    const emitState = (state: AttachConnectionState): void => {
      if (!disposed) onStateChangeRef.current?.(state);
    };

    // Test/E2E observability hook: the recent buffer text as plain string,
    // plus the current grid. Real users never see these attributes.
    const publishBufferHook = (): void => {
      if (!terminal) return;
      try {
        const buffer = terminal.buffer.active;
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

    const applyFontFit = (): void => {
      if (!terminal) return;
      const width = typeof host.clientWidth === "number" ? host.clientWidth : 0;
      const next = fitScreenFontSize(width, colsRef.current, charRatioRef.current);
      if (terminal.options.fontSize !== next) {
        terminal.options.fontSize = next;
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

    void (async () => {
      try {
        const { Terminal: TerminalCtor } = await loadXterm();
        if (disposed) return;

        charRatioRef.current = measureCharAdvanceRatio();
        const theme = resolveXtermTheme(host);
        terminal = new TerminalCtor({
          cols: INITIAL_COLS,
          rows: INITIAL_ROWS,
          disableStdin: true,
          cursorBlink: false,
          convertEol: false,
          scrollback: 5000,
          fontFamily: MONO_FONT_STACK,
          fontSize: 12,
          lineHeight: 1.25,
          theme,
        });
        host.dataset.xtermCols = String(INITIAL_COLS);
        host.dataset.xtermRows = String(INITIAL_ROWS);
        // Open BEFORE the controller starts so the first ready frame can
        // reset/resize a live terminal.
        terminal.open(host);
        applyFontFit();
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
            if (disposed || !terminal) return;
            sessionEpoch += 1;
            tracker.reset();
            colsRef.current = message.cols;
            rowsRef.current = message.rows;
            terminal.reset();
            terminal.resize(message.cols, message.rows);
            host.dataset.xtermCols = String(message.cols);
            host.dataset.xtermRows = String(message.rows);
            host.dataset.xtermLive = "1";
            applyFontFit();
            publishBufferHook();
          },
          onSize: (message: AttachSizeMessage) => {
            if (disposed || !terminal) return;
            colsRef.current = message.cols;
            rowsRef.current = message.rows;
            terminal.resize(message.cols, message.rows);
            host.dataset.xtermCols = String(message.cols);
            host.dataset.xtermRows = String(message.rows);
            applyFontFit();
            publishBufferHook();
          },
          onBinary: (bytes: ArrayBuffer) => {
            if (disposed || !terminal) return;
            const epoch = sessionEpoch;
            const byteCount = bytes.byteLength;
            tracker.receive(byteCount);
            terminal.write(new Uint8Array(bytes), () => {
              if (disposed || epoch !== sessionEpoch || !controller) return;
              tracker.writeCompleted(byteCount);
              const frame = tracker.collectAck();
              if (frame) controller.sendAck(frame.bytes);
              publishBufferHook();
            });
          },
          onTerminalExited: () => {
            if (!disposed) onTerminalExitedRef.current?.();
          },
        });

        controller.start(address);

        resizeObserver = new ResizeObserver(() => {
          applyFontFit();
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
      resizeObserver?.disconnect();
      // Stop first: its canceled emission is suppressed by `disposed`.
      controller?.stop();
      controller = null;
      if (terminal) {
        try {
          terminal.dispose();
        } catch {
          // xterm dispose during an async teardown race; React removes host.
        }
        terminal = null;
      }
    };
  }, [address]);

  return <div ref={hostRef} className="agent-observe-host" data-xterm-host="" />;
}
