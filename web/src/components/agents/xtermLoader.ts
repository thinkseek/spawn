// Dynamic-only loader for @xterm/xterm (Issue #452 PR 2B, Track 2B).
//
// The terminal engine (~hundreds of KB) and its stylesheet are imported ONLY
// through this module, which is itself dynamically imported by
// `AgentObserveViewport.tsx` after the capability gate passes. Vite/rolldown
// therefore emits `@xterm/xterm` as the async `vendor-xterm` chunk (see
// vite.config.ts codeSplitting group) and the entry bundle never contains
// xterm. No @xterm/addon-fit is used: grid fitting scales
// `Terminal.options.fontSize` only.

import type { Terminal as XtermTerminal } from "@xterm/xterm";

export type XtermTerminalConstructor = typeof XtermTerminal;

let terminalPromise: Promise<XtermTerminalConstructor> | null = null;
let cssPromise: Promise<void> | null = null;

/** Load the xterm Terminal constructor (cached across viewport remounts).
 * A rejected import drops the cache so a later Retry can load the chunk
 * again instead of awaiting a permanently rejected promise. */
export function loadXtermTerminal(): Promise<XtermTerminalConstructor> {
  if (terminalPromise === null) {
    const promise = import("@xterm/xterm").then((module) => module.Terminal);
    terminalPromise = promise;
    promise.catch(() => {
      if (terminalPromise === promise) terminalPromise = null;
    });
  }
  return terminalPromise;
}

/** Load the upstream xterm stylesheet once (dynamic import keeps it in the
 * async chunk's CSS rather than the entry CSS). */
export function loadXtermCss(): Promise<void> {
  if (cssPromise === null) {
    const promise = import("@xterm/xterm/css/xterm.css").then(() => undefined);
    cssPromise = promise;
    promise.catch(() => {
      if (cssPromise === promise) cssPromise = null;
    });
  }
  return cssPromise;
}

/** Load engine + stylesheet together. The viewport mounts the Terminal only
 * after this resolves, so `open(host)` never runs before CSS is available. */
export async function loadXterm(): Promise<{ Terminal: XtermTerminalConstructor }> {
  const [Terminal] = await Promise.all([loadXtermTerminal(), loadXtermCss()]);
  return { Terminal };
}

/** Test/reset hook: drop cached module promises (unit tests only). */
export function resetXtermLoaderCache(): void {
  terminalPromise = null;
  cssPromise = null;
}
