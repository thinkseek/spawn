import type { TerminalInputWriter } from "../../terminalInput.ts";
import type { Locale } from "../../i18n.ts";
import { FOCUS_RING, cx, tr } from "../ui";
import { QUICK_INPUT_KEYS, quickKeyTitle } from "./agentConsoleHelpers";

/** Shared touch/mobile quick-key bar writing raw chords into the live WS stream. */
export function QuickKeyBar({
  locale,
  live,
  controllerRef,
  className,
}: {
  locale: Locale;
  live: boolean;
  controllerRef: { current: TerminalInputWriter | null };
  className?: string;
}) {
  return (
    <div
      className={cx(
        "flex shrink-0 items-center gap-1.5 overflow-x-auto border-t border-white/10 bg-white/[0.03] px-3 py-1.5 sm:px-4",
        className,
      )}
      data-quick-key-bar=""
    >
      <span className="mr-1 hidden shrink-0 text-micro text-muted-foreground md:inline">
        {tr(locale, "点击终端即可直接输入", "Click the terminal to type directly")}
      </span>
      {QUICK_INPUT_KEYS.map((key) => {
        const title = quickKeyTitle(key.id, locale);
        return (
          <button
            key={key.id}
            type="button"
            data-quick-key={key.id}
            disabled={!live}
            title={title}
            aria-label={title}
            onClick={() => controllerRef.current?.sendInput(key.data)}
            className={cx(
              "inline-flex h-8 min-w-8 shrink-0 items-center justify-center rounded border pointer-coarse:h-10 pointer-coarse:min-w-10",
              "border-white/15 bg-black/30 px-2.5 font-mono text-micro text-foreground",
              "transition-colors hover:border-info/60 hover:text-info sm:h-7 sm:min-w-0",
              "disabled:cursor-not-allowed disabled:opacity-40",
              "disabled:hover:border-white/15 disabled:hover:text-foreground",
              FOCUS_RING,
            )}
          >
            {key.label}
          </button>
        );
      })}
    </div>
  );
}
