import { ArrowDown, SquareTerminal } from "lucide-react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { KeyboardEvent, MouseEvent, ReactNode } from "react";

import { armHint, clickArms, keyHint, panelKey } from "../keys";
import type { KeyName } from "../keys";
import type { Locale } from "../i18n";
import {
  DARK_SEGMENTED_ACTIVE,
  DARK_SEGMENTED_INACTIVE,
  DARK_SEGMENTED_ITEM,
  DARK_SEGMENTED_SHELL,
  DARK_TOOLBAR_HEIGHT,
  FIT_FONT_MAX_PX,
  MONO_CHAR_ADVANCE_RATIO,
  WIDTH_MODES,
  estimateTextCols,
  fitScreenFontSize,
  measureCharAdvanceRatio,
  measureContentWidthPx,
  nextRadioValue,
  type ObserveWidthMode,
} from "./agents/agentConsoleHelpers";
import { FOCUS_RING, cx, tr, useLocale } from "./ui";

/** Shared presentation-width segmented toggle (`适应 / 1:1`). */
export function WidthModeToggle({
  value,
  onChange,
  locale,
}: {
  value: ObserveWidthMode;
  onChange: (next: ObserveWidthMode) => void;
  locale: Locale;
}) {
  const buttonRefs = useRef<Record<ObserveWidthMode, HTMLButtonElement | null>>({
    fit: null,
    "one-to-one": null,
  });

  const handleKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const next = nextRadioValue(WIDTH_MODES, value, event.key);
    if (next === null) return;
    event.preventDefault();
    onChange(next);
    buttonRefs.current[next]?.focus();
  };

  return (
    <div
      role="radiogroup"
      aria-label={tr(locale, "屏幕宽度模式", "Screen width mode")}
      onKeyDown={handleKeyDown}
      className={DARK_SEGMENTED_SHELL}
    >
      <button
        ref={(node) => {
          buttonRefs.current.fit = node;
        }}
        type="button"
        role="radio"
        data-radio-value="fit"
        aria-checked={value === "fit"}
        tabIndex={value === "fit" ? 0 : -1}
        onClick={() => onChange("fit")}
        title={tr(
          locale,
          "适应宽度：在 9.5–12px 间自动选择字号，让最宽的一行完整显示；仍放不下时可横向滚动",
          "Fit width: choose a font size between 9.5–12px so the widest line stays intact; scroll horizontally if it still does not fit",
        )}
        className={cx(
          DARK_SEGMENTED_ITEM,
          "px-1.5 sm:px-2",
          value === "fit" ? DARK_SEGMENTED_ACTIVE : DARK_SEGMENTED_INACTIVE,
          FOCUS_RING,
        )}
      >
        {tr(locale, "适应", "Fit")}
      </button>
      <button
        ref={(node) => {
          buttonRefs.current["one-to-one"] = node;
        }}
        type="button"
        role="radio"
        data-radio-value="one-to-one"
        aria-checked={value === "one-to-one"}
        tabIndex={value === "one-to-one" ? 0 : -1}
        onClick={() => onChange("one-to-one")}
        title={tr(
          locale,
          "1:1：固定 12px 原始字号，按终端列数横向滚动查看",
          "1:1: fixed 12px native size; scroll horizontally across the terminal columns",
        )}
        className={cx(
          DARK_SEGMENTED_ITEM,
          "px-1.5 sm:px-2",
          value === "one-to-one" ? DARK_SEGMENTED_ACTIVE : DARK_SEGMENTED_INACTIVE,
          FOCUS_RING,
        )}
      >
        1:1
      </button>
    </div>
  );
}

/** Light emphasis for Claude Code's screen-reader transcript. */
function lineClass(line: string): string {
  if (/^you: /.test(line)) return "text-foreground font-semibold";
  if (/^tool: /.test(line)) return "text-info";
  if (/^\s*(Error|error)[:\s]/.test(line)) return "text-destructive";
  if (/\(ctrl\+o to expand\)\s*$/.test(line) || /^… \+\d+ lines/.test(line)) {
    return "text-faint-foreground";
  }
  if (/esc to interrupt|shift\+tab to cycle/.test(line)) {
    return "text-faint-foreground";
  }
  return "";
}

function TerminalLines({
  text,
  fontSizePx = FIT_FONT_MAX_PX,
}: {
  text: string;
  fontSizePx?: number;
}) {
  const lines = text.replace(/\n+$/, "").split("\n");
  return (
    // Keep terminal columns intact: box-drawing borders must never wrap/tear.
    // The scroll container owns overflow; long lines scroll horizontally.
    <pre
      className="w-max min-w-full whitespace-pre pr-3 font-[inherit] sm:pr-4"
      style={{ fontSize: `${fontSizePx}px`, lineHeight: 1.45 }}
    >
      {lines.map((line, index) => (
        // Lines repeat, so the index is part of the key.
        <div key={index} className={lineClass(line)}>
          {line || " "}
        </div>
      ))}
    </pre>
  );
}

export function LiveBadge({
  live,
  known = true,
  pulse,
  label,
}: {
  live: boolean;
  known?: boolean;
  pulse?: boolean;
  label?: ReactNode;
}) {
  const { locale } = useLocale();
  const shouldPulse = pulse ?? live;
  return (
    <span
      className={cx(
        "inline-flex shrink-0 items-center gap-1.5 rounded-md px-2 font-mono text-[11px] leading-none font-medium whitespace-nowrap ring-1 ring-inset",
        DARK_TOOLBAR_HEIGHT,
        live
          ? "bg-ok-tint text-success ring-success/25"
          : "bg-white/[0.04] text-muted-foreground ring-white/[0.12]",
      )}
    >
      <span
        aria-hidden="true"
        className={cx(
          "inline-block size-1.5 rounded-full",
          live
            ? cx("bg-success", shouldPulse && "animate-spawn-pulse")
            : "bg-muted-foreground",
        )}
      />
      {label ?? (known ? (live ? tr(locale, "在线", "Live") : tr(locale, "已结束", "Ended")) : "…")}
    </span>
  );
}

interface TerminalPanelProps {
  title?: ReactNode;
  /** Beside the title: a switch between views of one screen. */
  tabs?: ReactNode;
  /** With `tabs`: the body is their tabpanel (its id, and the selected tab's id). */
  panel?: { id: string; labelledBy: string };
  /** Short identifier shown beside the title, e.g. the Herdr terminal name. */
  tag?: string | null;
  /** Optional controls placed beside the width-mode toggle in the header. */
  controls?: ReactNode;
  /** Right side of the header: freshness, live badge. */
  status?: ReactNode;
  text: string;
  /** Shown instead of the body while `text` is empty. */
  placeholder: string;
  className?: string;
  /** Presentation width mode ("fit" scales 9.5–12px to viewport; "one-to-one" pins 12px). */
  widthMode?: ObserveWidthMode;
  onWidthModeChange?: (mode: ObserveWidthMode) => void;
  /** Optional terminal column count hint when known from discovery/snapshot metadata. */
  colsHint?: number | null;
  /** Optional overlay (such as `.agent-observe-layer`) rendered inside the terminal body. */
  liveLayer?: ReactNode;
  /** Optional card footer below the terminal body (e.g. the mobile quick-key bar). */
  footer?: ReactNode;
  /** Named keys for the agent `to` (backlog P1, P11): once a click (or
   * Enter) has armed the focused body, Esc, the arrows, Enter, Y and N go to
   * `onKey`; the panel is outlined and says so, and `feedback` (the last
   * key's fate) shows under it. Focus alone arms nothing, and blur disarms.
   * Never from a text box, with a modifier, or on auto-repeat (keys.ts). */
  keys?: { to: string; onKey: (name: KeyName) => void; feedback?: ReactNode };
}

/** What `clickArms` reads of a click on the panel. */
function clickOf(event: MouseEvent<HTMLDivElement>) {
  const element = event.currentTarget;
  const box = element.getBoundingClientRect();
  // The client area: inside the border, without the scrollbars.
  const x = event.clientX - box.left - element.clientLeft;
  const y = event.clientY - box.top - element.clientTop;
  return {
    button: event.button,
    modified: event.ctrlKey || event.altKey || event.metaKey || event.shiftKey,
    selected: !(window.getSelection()?.isCollapsed ?? true),
    inside: x >= 0 && y >= 0 && x < element.clientWidth && y < element.clientHeight,
  };
}

/**
 * A live terminal: dark, mono, comfortable leading, and it follows the
 * bottom unless the reader scrolls up, in which case a "Follow output"
 * button brings it back.
 */
export function TerminalPanel({
  title = "Terminal",
  tabs,
  panel,
  tag,
  controls,
  status,
  text,
  placeholder,
  className,
  widthMode,
  onWidthModeChange,
  colsHint = null,
  liveLayer,
  footer,
  keys,
}: TerminalPanelProps) {
  const { locale } = useLocale();
  const scroller = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);
  const [following, setFollowing] = useState(true);
  const [focused, setFocused] = useState(false);
  const [armed, setArmed] = useState(false);
  const [internalWidthMode, setInternalWidthMode] = useState<ObserveWidthMode>("fit");
  const effectiveWidthMode = widthMode ?? internalWidthMode;
  const handleWidthModeChange = onWidthModeChange ?? setInternalWidthMode;
  const [contentWidthPx, setContentWidthPx] = useState<number | null>(null);
  const charAdvanceRatioRef = useRef<number>(MONO_CHAR_ADVANCE_RATIO);

  useEffect(() => {
    const node = scroller.current;
    if (!node) return;
    const measure = () => {
      const nextWidth = measureContentWidthPx(node, 24);
      if (nextWidth !== null) setContentWidthPx(nextWidth);
      charAdvanceRatioRef.current = measureCharAdvanceRatio();
    };
    measure();
    if (typeof ResizeObserver !== "undefined") {
      const observer = new ResizeObserver(measure);
      observer.observe(node);
      return () => observer.disconnect();
    }
    if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
      window.addEventListener("resize", measure);
      return () => window.removeEventListener("resize", measure);
    }
    return undefined;
  }, []);

  const displayCols =
    typeof colsHint === "number" && Number.isInteger(colsHint) && colsHint > 0
      ? colsHint
      : estimateTextCols(text);
  const fontSizePx =
    effectiveWidthMode === "fit" && contentWidthPx !== null
      ? fitScreenFontSize(contentWidthPx, displayCols, charAdvanceRatioRef.current)
      : FIT_FONT_MAX_PX;

  // The keys taken away (the agent stopped, the page may no longer write),
  // or going to another agent: disarm, so neither their return nor the new
  // agent finds the panel armed by a click meant for the old one.
  const keysTo = keys?.to;
  useEffect(() => {
    setArmed(false);
  }, [keysTo]);
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (!keys) return;
    const effect = panelKey({
      key: event.key,
      ctrlKey: event.ctrlKey,
      altKey: event.altKey,
      metaKey: event.metaKey,
      repeat: event.repeat,
      isComposing: event.nativeEvent.isComposing,
      onPanel: event.target === event.currentTarget,
      armed,
    });
    // Not armed, Esc and the arrows are the page's: the drawer closes, the
    // panel scrolls.
    if (!effect) return;
    // Armed, the arrows would scroll the panel, Enter could submit a form,
    // and Esc would close the drawer around it (its listener is on window):
    // the key is the agent's. Enter that arms is not sent.
    event.preventDefault();
    event.stopPropagation();
    if ("arm" in effect) setArmed(true);
    else keys.onKey(effect.send);
  };

  useLayoutEffect(() => {
    const element = scroller.current;
    if (element && pinned.current) element.scrollTop = element.scrollHeight;
  }, [text]);

  return (
    // A terminal is dark in both themes, so it carries the dark theme: its
    // title, tag, status and buttons take the dark tokens (contrast.mjs
    // checks those), not the light page's dark ink on a dark ground.
    <section
      data-theme="dark"
      className={cx(
        "relative flex min-h-0 flex-col overflow-hidden rounded-lg border border-surface-border bg-terminal",
        className,
      )}
    >
      <header className="flex shrink-0 flex-wrap items-center justify-between gap-x-2.5 gap-y-2 border-b border-white/[0.08] bg-white/[0.02] px-3 py-2 text-[11px] sm:px-3.5">
        <div className="flex min-w-0 flex-wrap items-center gap-1.5 sm:gap-2">
          <h2
            className={cx(
              "inline-flex shrink-0 items-center gap-1.5 text-xs font-medium text-foreground",
              DARK_TOOLBAR_HEIGHT,
            )}
          >
            <SquareTerminal size={14} aria-hidden="true" className="shrink-0 text-faint-foreground" />
            {title}
          </h2>
          {tabs}
          {tag && (
            <span
              className={cx(
                "hidden max-w-44 items-center truncate rounded-md border border-white/[0.08] bg-white/[0.04] px-2 font-mono text-[11px] leading-none text-muted-foreground sm:inline-flex",
                DARK_TOOLBAR_HEIGHT,
              )}
              title={tag}
            >
              {tag}
            </span>
          )}
          {status}
        </div>
        <div className="flex min-w-0 max-w-full flex-wrap items-center gap-1.5 sm:gap-2">
          {controls}
          <WidthModeToggle
            value={effectiveWidthMode}
            onChange={handleWidthModeChange}
            locale={locale}
          />
        </div>
      </header>

      <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden">
        <div
          ref={scroller}
          id={panel?.id}
          role={panel ? "tabpanel" : undefined}
          aria-labelledby={panel?.labelledBy}
          tabIndex={panel || keys ? 0 : undefined}
          aria-keyshortcuts={keys ? "Escape ArrowUp ArrowDown ArrowLeft ArrowRight Enter Y N" : undefined}
          aria-description={keys ? (armed ? keyHint(keys.to, locale) : armHint(keys.to, locale)) : undefined}
          onKeyDown={keys ? onKeyDown : undefined}
          onFocus={keys ? (event) => event.target === event.currentTarget && setFocused(true) : undefined}
          // A deliberate click into the screen arms it (keys.ts clickArms): a
          // plain primary click inside the text, not on the scrollbar, that
          // selected nothing. A drag that selects text to copy does not, so
          // the Esc after it still closes the drawer.
          onClick={keys ? (event) => clickArms(clickOf(event)) && setArmed(true) : undefined}
          // Focus leaving the panel, a click outside it included, disarms.
          onBlur={
            keys
              ? (event) => {
                  if (event.currentTarget.contains(event.relatedTarget as Node | null)) return;
                  setFocused(false);
                  setArmed(false);
                }
              : undefined
          }
          onScroll={(event) => {
            const element = event.currentTarget;
            const atBottom =
              element.scrollHeight - element.scrollTop - element.clientHeight <
              24;
            pinned.current = atBottom;
            if (atBottom !== following) setFollowing(atBottom);
          }}
          data-keys={keys ? (armed ? "armed" : "off") : undefined}
          className={cx(
            "min-h-0 flex-1 overflow-auto px-3 py-3 font-mono text-[12px] leading-5 text-terminal-foreground sm:px-4",
            // Focused but not armed: a dim dashed outline (it reads, it sends
            // nothing). Armed: a solid outline in the info tone, beside the
            // "Keys on" line naming the agent the keys go to. Armed implies
            // focus (blur disarms), so both sets are `focus:` and replace the
            // browser's own ring.
            keys &&
              (armed
                ? "focus:outline-2 focus:-outline-offset-2 focus:outline-solid focus:outline-info"
                : "focus:outline-1 focus:-outline-offset-2 focus:outline-dashed focus:outline-white/30"),
          )}
        >
          {text ? (
            <TerminalLines text={text} fontSizePx={fontSizePx} />
          ) : (
            <div className="grid h-full place-items-center text-caption text-faint-foreground">
              {placeholder}
            </div>
          )}
        </div>
        {liveLayer}
        {!following && text && !liveLayer && (
          <button
            type="button"
            onClick={() => {
              const element = scroller.current;
              if (!element) return;
              pinned.current = true;
              setFollowing(true);
              element.scrollTo({ top: element.scrollHeight, behavior: "smooth" });
            }}
            className="absolute right-4 bottom-3 inline-flex h-7 items-center gap-1.5 rounded-md border border-border-strong bg-surface-raised px-2.5 text-caption font-medium text-foreground shadow-[var(--floating-shadow)] transition-colors hover:bg-surface-selected"
          >
            <ArrowDown size={12} />
            {tr(locale, "跟随输出", "Follow output")}
          </button>
        )}
      </div>

      {keys && (focused || keys.feedback) ? (
        <div
          aria-live="polite"
          className="flex h-7 shrink-0 items-center gap-3 border-t border-white/[0.06] bg-white/[0.02] px-4 text-caption"
        >
          {focused && armed ? (
            <span className="flex min-w-0 items-center gap-2">
              <span className="shrink-0 rounded bg-info/15 px-1.5 py-px text-micro font-medium text-info ring-1 ring-inset ring-info/30">
                {tr(locale, "按键已开启", "Keys on")}
              </span>
              <span className="truncate text-foreground">{keyHint(keys.to, locale)}</span>
            </span>
          ) : focused ? (
            <span className="truncate text-muted-foreground">{armHint(keys.to, locale)}</span>
          ) : null}
          {keys.feedback ? <span className="ml-auto shrink-0 truncate">{keys.feedback}</span> : null}
        </div>
      ) : null}
      {footer}
    </section>
  );
}

/** A static terminal excerpt, e.g. the screen tail a judge saw. */
export function TerminalBlock({
  text,
  maxHeight = "16rem",
  className,
  tail = false,
}: {
  text: string;
  maxHeight?: string;
  className?: string;
  /** Open scrolled to the bottom, for screen tails. */
  tail?: boolean;
}) {
  const scroller = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const element = scroller.current;
    if (tail && element) element.scrollTop = element.scrollHeight;
  }, [tail, text]);
  return (
    <div
      ref={scroller}
      data-theme="dark"
      className={cx(
        "overflow-auto rounded-md border border-surface-border bg-terminal px-3 py-2.5 font-mono text-[12px] leading-5 text-terminal-foreground",
        className,
      )}
      style={{ maxHeight }}
    >
      <TerminalLines text={text} />
    </div>
  );
}
