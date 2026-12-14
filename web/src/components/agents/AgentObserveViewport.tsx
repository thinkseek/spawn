// @xterm/xterm live observe & interactive terminal surface (lazy-loaded vendor-xterm chunk).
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
  address: string;
  onStateChange: (state: AttachConnectionState) => void;
  onTerminalExited?: () => void;
  interactive?: boolean;
  controllerRef?: { current: TerminalInputWriter | null };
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

function resolveAutoInteractive(address: string): boolean {
  try {
    if (classifyTokenRole(getServeToken()).kind === "viewer") return false;
    return !isObserveOnlyTerminal(
      peekGlobalAgents()?.agents.find((a) => a.address === address) ?? null,
    );
  } catch {
    return true;
  }
}

function createBrowserAttachSocket(url: string, protocols: readonly string[]): AttachWebSocketLike {
  const socket = new WebSocket(url, [...protocols]);
  const adapter: AttachWebSocketLike = {
    get protocol() {
      return socket.protocol;
    },
    get readyState() {
      return socket.readyState;
    },
    get binaryType() {
      return socket.binaryType;
    },
    set binaryType(v: string | undefined) {
      if (v !== undefined) socket.binaryType = v as BinaryType;
    },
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

const INITIAL_COLS = 80;
const INITIAL_ROWS = 24;
const BUFFER_HOOK_LINES = 60;
const BUFFER_HOOK_MAX_CHARS = 4000;
const BUFFER_HOOK_THROTTLE_MS = 150;
const ACK_COALESCE_BYTES = 8 * 1024;
const ACK_COALESCE_MS = 60;
const GRID_RESIZE_DEBOUNCE_MS = 80;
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
  const colsRef = useRef(INITIAL_COLS);
  const rowsRef = useRef(INITIAL_ROWS);
  const charRatioRef = useRef(MONO_CHAR_ADVANCE_RATIO);
  const onStateChangeRef = useRef(onStateChange);
  const onTerminalExitedRef = useRef(onTerminalExited);
  onStateChangeRef.current = onStateChange;
  onTerminalExitedRef.current = onTerminalExited;
  const interactive = interactiveProp ?? resolveAutoInteractive(address);

  useEffect(() => {
    const host = hostRef.current;
    if (!host) return;
    let disposed = false,
      sessionSeq = 0,
      readyCount = 0,
      hostPinned = true;
    let controller: AgentAttachController | null = null;
    let resizeObserver: ResizeObserver | null = null;
    let bufferHookTimer: number | null = null,
      gridDebounceTimer: number | null = null;
    let activeSession: ViewSession | null = null;
    let sessionInteractive = interactive;
    let appliedGrid: InteractiveGrid | null = null;
    let followState: FollowState = "bottom";
    const inputWriter = new TerminalInputWriter((chunk) => controller?.sendInput(chunk) ?? false);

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

    const clearTimer = (t: number | null) => {
      if (t !== null) window.clearTimeout(t);
      return null;
    };
    const clearAckTimer = (s: ViewSession) => {
      s.ackTimer = clearTimer(s.ackTimer);
    };
    const flushSessionAck = (s: ViewSession) => {
      clearAckTimer(s);
      if (disposed || activeSession !== s || !s.ackCtx?.isActive()) return;
      const frame = s.tracker.collectAck();
      if (frame) s.ackCtx.ack(frame.bytes);
    };
    const teardownSession = (s: ViewSession) => {
      bufferHookTimer = clearTimer(bufferHookTimer);
      clearAckTimer(s);
      s.ackCtx = null;
      inputWriter.abort();
      try {
        s.writer.dispose();
      } catch {
        /* noop */
      }
      try {
        s.term.dispose();
      } catch {
        /* noop */
      }
    };

    const emitState = (state: AttachConnectionState) => {
      if (disposed) return;
      host.dataset.xtermLive = state.kind === "live" ? "1" : "0";
      if (state.kind !== "live") setFollowState("bottom");
      onStateChangeRef.current?.(state);
    };

    const applyObserveFont = () => {
      const s = activeSession;
      if (!s) return;
      const next = fitScreenFontSize(
        typeof host.clientWidth === "number" ? host.clientWidth : 0,
        colsRef.current,
        charRatioRef.current,
      );
      if (s.term.options.fontSize !== next) s.term.options.fontSize = next;
      host.dataset.xtermFontSize = String(next);
    };

    const applyInteractiveGrid = () => {
      const s = activeSession;
      if (!s) return;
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
      if (s.term.options.fontSize !== grid.fontSize) s.term.options.fontSize = grid.fontSize;
      if (s.term.cols !== grid.cols || s.term.rows !== grid.rows)
        s.term.resize(grid.cols, grid.rows);
      if (!unchanged) controller?.sendResize(grid.cols, grid.rows);
    };

    const applyCurrentFont = () => {
      if (sessionInteractive) applyInteractiveGrid();
      else applyObserveFont();
    };

    const publishBufferHook = (s: ViewSession | null = activeSession) => {
      bufferHookTimer = clearTimer(bufferHookTimer);
      if (!s) return;
      try {
        const buf = s.term.buffer.active,
          lines: string[] = [];
        for (let i = Math.max(0, buf.length - BUFFER_HOOK_LINES); i < buf.length; i += 1) {
          const l = buf.getLine(i);
          if (l) lines.push(l.translateToString(true));
        }
        host.dataset.xtermBuffer = lines.join("\n").slice(0, BUFFER_HOOK_MAX_CHARS);
      } catch {
        /* diagnostic only */
      }
    };

    const scheduleBufferHook = (s: ViewSession) => {
      if (disposed || activeSession !== s || bufferHookTimer !== null) return;
      bufferHookTimer = window.setTimeout(() => {
        bufferHookTimer = null;
        if (!disposed && activeSession === s) publishBufferHook(s);
      }, BUFFER_HOOK_THROTTLE_MS);
    };

    emitState({
      kind: "connecting",
      reason: "connecting",
      canRetry: false,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    });
    if (!observeCapable())
      return () => {
        disposed = true;
      };

    const focusActiveTerm = () => {
      try {
        activeSession?.term.focus();
      } catch {
        /* noop */
      }
    };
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
        charRatioRef.current = measureCharAdvanceRatio();
        const theme = resolveXtermTheme(host);
        const bootGrid = interactive
          ? computeInteractiveGrid({
              widthPx: host.clientWidth,
              heightPx: host.clientHeight,
              charAdvanceRatio: charRatioRef.current,
            })
          : null;

        const createSession = (
          cols: number,
          rows: number,
          opts: { interactive: boolean; fontSize: number },
        ): ViewSession => {
          const id = ++sessionSeq;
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
            if (readyCount > 0 ? sessionInteractive : opts.interactive) {
              if (interactiveKeyAction(event, term.hasSelection()) === "copy-selection") {
                const sel = term.getSelection();
                if (sel) void copyText(sel);
                return false;
              }
              return true;
            }
            if (observePassiveKey(event, term.hasSelection())) {
              const sel = term.getSelection();
              if (sel) void copyText(sel);
            }
            return false;
          });
          if (opts.interactive)
            term.onData((data) => {
              if (!disposed) inputWriter.sendInput(data);
            });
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
          term.onScroll(() => syncFollow(session, false));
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
              appliedGrid = null;
              gridDebounceTimer = clearTimer(gridDebounceTimer);
            }
            colsRef.current = msg.cols;
            rowsRef.current = msg.rows;
            host.dataset.xtermCols = String(msg.cols);
            host.dataset.xtermRows = String(msg.rows);
            if (readyCount === 1) {
              const s = activeSession;
              if (!s) return;
              if (interactive && !confirmedInteractive) {
                teardownSession(s);
                host.replaceChildren();
                activeSession = createSession(msg.cols, msg.rows, {
                  interactive: false,
                  fontSize: FIT_FONT_MAX_PX,
                });
              } else {
                s.term.reset();
                s.writer.enqueueSize(msg.cols, msg.rows, (c, r) => resizeKeepingBottom(s, c, r));
              }
            } else {
              if (activeSession) teardownSession(activeSession);
              host.replaceChildren();
              const fresh = confirmedInteractive
                ? createSession(appliedGrid?.cols ?? msg.cols, appliedGrid?.rows ?? msg.rows, {
                    interactive: true,
                    fontSize: appliedGrid?.fontSize ?? INTERACTIVE_FONT_FALLBACK,
                  })
                : createSession(msg.cols, msg.rows, {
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
          onSize: (msg: AttachSizeMessage) => {
            if (disposed || !activeSession) return;
            colsRef.current = msg.cols;
            rowsRef.current = msg.rows;
            host.dataset.xtermCols = String(msg.cols);
            host.dataset.xtermRows = String(msg.rows);
            const s = activeSession;
            s.writer.enqueueSize(msg.cols, msg.rows, (c, r) => resizeKeepingBottom(s, c, r));
            applyCurrentFont();
            pinHostToBottom();
            publishBufferHook();
          },
          onBinary: (bytes: ArrayBuffer, ctx) => {
            if (disposed || !activeSession) return;
            const s = activeSession,
              byteCount = bytes.byteLength;
            s.tracker.receive(byteCount);
            s.writer.enqueueData(
              new Uint8Array(bytes),
              (data, cb) => s.term.write(data, cb),
              () => {
                if (disposed || activeSession !== s) return;
                if (s.ackCtx && s.ackCtx !== ctx && s.ackCtx.isActive()) {
                  clearAckTimer(s);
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
                scheduleBufferHook(s);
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
            ? {
                mode: "interactive",
                cols: bootGrid?.cols ?? INITIAL_COLS,
                rows: bootGrid?.rows ?? INITIAL_ROWS,
              }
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
            if (!disposed && sessionInteractive) applyInteractiveGrid();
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
      host.removeEventListener("click", focusActiveTerm);
      host.removeEventListener("scroll", trackHostScroll);
      resizeObserver?.disconnect();
      inputWriter.dispose();
      controller?.stop();
      if (controllerSink.current === inputWriter) controllerSink.current = null;
      controller = null;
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
            "pointer-events-auto absolute bottom-3 right-5 z-10 inline-flex items-center gap-1.5 " +
              "rounded-full border border-white/15 bg-black/75 px-3 py-1 text-micro text-foreground " +
              "shadow-lg transition-colors hover:border-info/60 hover:text-info",
            FOCUS_RING,
          )}
        >
          {follow === "new" && (
            <span className="size-1.5 rounded-full bg-info" aria-hidden="true" />
          )}
          {follow === "new"
            ? tr(locale, "↓ 有新输出", "↓ New output")
            : tr(locale, "↓ 回到底部", "↓ Jump to bottom")}
        </button>
      )}
    </>
  );
}
