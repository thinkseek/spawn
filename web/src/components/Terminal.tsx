import { ArrowDown, SquareTerminal } from "lucide-react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { KeyboardEvent, MouseEvent, ReactNode } from "react";

import { useElementWidth } from "../hooks/useCommon";
import { armHint, clickArms, keyHint, panelKey, type KeyName } from "../keys";
import {
  DARK_TOOLBAR_HEIGHT,
  FIT_FONT_MAX_PX,
  MONO_CHAR_ADVANCE_RATIO,
  estimateTextCols,
  fitScreenFontSize,
  measureCharAdvanceRatio,
} from "./agents/agentConsoleHelpers";
import { JumpToLatestButton, cx, useLocale } from "./ui";

function lineClass(line: string): string {
  if (/^you: /.test(line)) return "text-foreground font-semibold";
  if (/^tool: /.test(line)) return "text-info";
  if (/^\s*(Error|error)[:\s]/.test(line)) return "text-destructive";
  if (
    /\(ctrl\+o to expand\)\s*$/.test(line) ||
    /^… \+\d+ lines/.test(line) ||
    /esc to interrupt|shift\+tab to cycle/.test(line)
  ) {
    return "text-faint-foreground";
  }
  return "";
}

function TerminalLines({ text, fontSizePx = FIT_FONT_MAX_PX }: { text: string; fontSizePx?: number }) {
  return (
    <pre
      className="w-max min-w-full whitespace-pre pr-3 font-[inherit] sm:pr-4"
      style={{ fontSize: `${fontSizePx}px`, lineHeight: 1.45 }}
    >
      {text
        .replace(/\n+$/, "")
        .split("\n")
        .map((line, index) => (
          <div key={index} className={lineClass(line)}>
            {line || " "}
          </div>
        ))}
    </pre>
  );
}

export function LiveBadge(p: { live: boolean; known?: boolean; pulse?: boolean; label?: ReactNode }) {
  const { live, known = true, label } = p;
  const { t } = useLocale();
  const shouldPulse = p.pulse ?? live;
  return (
    <span
      className={cx(
        "inline-flex shrink-0 items-center gap-1.5 rounded-md px-2 font-mono text-[11px]",
        "leading-none font-medium whitespace-nowrap ring-1 ring-inset",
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
      {label ?? (known ? (live ? t("在线", "Live") : t("已结束", "Ended")) : "…")}
    </span>
  );
}

interface TerminalPanelProps {
  title?: ReactNode;
  tabs?: ReactNode;
  panel?: { id: string; labelledBy: string };
  tag?: string | null;
  controls?: ReactNode;
  status?: ReactNode;
  text: string;
  placeholder: string;
  className?: string;
  colsHint?: number | null;
  liveLayer?: ReactNode;
  footer?: ReactNode;
  keys?: { to: string; onKey: (name: KeyName) => void; feedback?: ReactNode };
}

function clickOf(event: MouseEvent<HTMLDivElement>) {
  const el = event.currentTarget;
  const box = el.getBoundingClientRect();
  const x = event.clientX - box.left - el.clientLeft;
  const y = event.clientY - box.top - el.clientTop;
  return {
    button: event.button,
    modified: event.ctrlKey || event.altKey || event.metaKey || event.shiftKey,
    selected: !(window.getSelection()?.isCollapsed ?? true),
    inside: x >= 0 && y >= 0 && x < el.clientWidth && y < el.clientHeight,
  };
}

export function TerminalPanel(p: TerminalPanelProps) {
  const {
    title = "Terminal", tabs, panel, tag, controls, status, text, placeholder,
    className, colsHint = null, liveLayer, footer, keys,
  } = p;
  const { locale, t } = useLocale();
  const scroller = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);
  const [following, setFollowing] = useState(true);
  const [focused, setFocused] = useState(false);
  const [armed, setArmed] = useState(false);
  const charAdvanceRatioRef = useRef(MONO_CHAR_ADVANCE_RATIO);
  const contentWidthPx = useElementWidth(scroller, 24, () => {
    charAdvanceRatioRef.current = measureCharAdvanceRatio();
  });

  const displayCols =
    typeof colsHint === "number" && Number.isInteger(colsHint) && colsHint > 0
      ? colsHint
      : estimateTextCols(text);
  const fontSizePx =
    contentWidthPx > 0
      ? fitScreenFontSize(contentWidthPx, displayCols, charAdvanceRatioRef.current)
      : FIT_FONT_MAX_PX;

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
    if (!effect) return;
    event.preventDefault();
    event.stopPropagation();
    if ("arm" in effect) setArmed(true);
    else keys.onKey(effect.send);
  };

  useLayoutEffect(() => {
    const el = scroller.current;
    if (el && pinned.current) el.scrollTop = el.scrollHeight;
  }, [text]);

  return (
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
                "hidden max-w-44 items-center truncate rounded-md border border-white/[0.08]",
                "bg-white/[0.04] px-2 font-mono text-[11px] leading-none text-muted-foreground sm:inline-flex",
                DARK_TOOLBAR_HEIGHT,
              )}
              title={tag}
            >
              {tag}
            </span>
          )}
          {status}
        </div>
        {controls && (
          <div className="flex min-w-0 max-w-full flex-wrap items-center gap-1.5 sm:gap-2">
            {controls}
          </div>
        )}
      </header>

      <div className="relative flex min-h-0 flex-1 flex-col overflow-hidden">
        <div
          ref={scroller}
          id={panel?.id}
          role={panel ? "tabpanel" : undefined}
          aria-labelledby={panel?.labelledBy}
          tabIndex={panel || keys ? 0 : undefined}
          aria-keyshortcuts={
            keys ? "Escape ArrowUp ArrowDown ArrowLeft ArrowRight Enter Y N" : undefined
          }
          aria-description={
            keys ? (armed ? keyHint(keys.to, locale) : armHint(keys.to, locale)) : undefined
          }
          onKeyDown={keys ? onKeyDown : undefined}
          onFocus={keys ? (e) => e.target === e.currentTarget && setFocused(true) : undefined}
          onClick={keys ? (e) => clickArms(clickOf(e)) && setArmed(true) : undefined}
          onBlur={
            keys
              ? (e) => {
                  if (e.currentTarget.contains(e.relatedTarget as Node | null)) return;
                  setFocused(false);
                  setArmed(false);
                }
              : undefined
          }
          onScroll={(e) => {
            const el = e.currentTarget;
            const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
            pinned.current = atBottom;
            if (atBottom !== following) setFollowing(atBottom);
          }}
          data-keys={keys ? (armed ? "armed" : "off") : undefined}
          className={cx(
            "min-h-0 flex-1 overflow-auto px-3 py-3 font-mono text-[12px] leading-5",
            "text-terminal-foreground sm:px-4",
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
          <JumpToLatestButton
            icon={<ArrowDown size={12} />}
            label={t("跟随输出", "Follow output")}
            onClick={() => {
              const el = scroller.current;
              if (!el) return;
              pinned.current = true;
              setFollowing(true);
              el.scrollTo({ top: el.scrollHeight, behavior: "smooth" });
            }}
          />
        )}
      </div>

      {keys && (focused || keys.feedback) && (
        <div
          aria-live="polite"
          className="flex h-7 shrink-0 items-center gap-3 border-t border-white/[0.06] bg-white/[0.02] px-4 text-caption"
        >
          {focused && armed ? (
            <span className="flex min-w-0 items-center gap-2">
              <span className="shrink-0 rounded bg-info/15 px-1.5 py-px text-micro font-medium text-info ring-1 ring-inset ring-info/30">
                {t("按键已开启", "Keys on")}
              </span>
              <span className="truncate text-foreground">{keyHint(keys.to, locale)}</span>
            </span>
          ) : focused ? (
            <span className="truncate text-muted-foreground">{armHint(keys.to, locale)}</span>
          ) : null}
          {keys.feedback && <span className="ml-auto shrink-0 truncate">{keys.feedback}</span>}
        </div>
      )}
      {footer}
    </section>
  );
}
