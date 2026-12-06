import type { AgentAttachController } from "../../agentAttach.ts";
import type { Locale } from "../../i18n.ts";
import { FOCUS_RING, cx, tr } from "../ui";
import { QUICK_INPUT_KEYS, quickKeyTitle } from "./agentConsoleHelpers";

/**
 * Compact touch/mobile quick-key bar for a native interactive live stream.
 * Every button writes the raw chord bytes through the controller's WS
 * `input` frame — the same path as physical xterm keystrokes — and never
 * routes through the guarded HTTP action composer, so it works in real time
 * without switching to Snapshot mode.
 *
 * Shared by the standalone full-screen terminal (`#/terminal/<addr>`) and the
 * Fleet/Home `AgentDetail` embedded panel so both surfaces offer the same
 * six chords (Esc, Tab, Ctrl+C, ↑, ↓, Enter) with one implementation.
 */
export function QuickKeyBar({
  locale,
  live,
  controllerRef,
}: {
  locale: Locale;
  live: boolean;
  controllerRef: { current: AgentAttachController | null };
}) {
  return (
    <div
      className="flex shrink-0 items-center gap-1.5 overflow-x-auto border-t border-white/10 bg-white/[0.03] px-3 py-1.5 sm:px-4"
      data-quick-key-bar=""
    >
      <span className="mr-1 hidden shrink-0 text-micro text-muted-foreground md:inline">
        {tr(locale, "点击终端即可直接输入", "Click the terminal to type directly")}
      </span>
      {QUICK_INPUT_KEYS.map((key) => (
        <button
          key={key.id}
          type="button"
          data-quick-key={key.id}
          disabled={!live}
          title={quickKeyTitle(key.id, locale)}
          aria-label={quickKeyTitle(key.id, locale)}
          onClick={() => controllerRef.current?.sendInput(key.data)}
          className={cx(
            "inline-flex h-8 min-w-8 shrink-0 items-center justify-center rounded border border-white/15 bg-black/30 px-2.5 font-mono text-micro text-foreground transition-colors hover:border-info/60 hover:text-info sm:h-7 sm:min-w-0",
            FOCUS_RING,
            "disabled:cursor-not-allowed disabled:opacity-40 disabled:hover:border-white/15 disabled:hover:text-foreground",
          )}
        >
          {key.label}
        </button>
      ))}
      <span className="ml-auto hidden shrink-0 items-center gap-1.5 font-mono text-micro text-success sm:inline-flex">
        <span className="inline-block h-1.5 w-1.5 rounded-full bg-success" aria-hidden="true" />
        {tr(locale, "原生交互", "Native interactive")}
      </span>
    </div>
  );
}
