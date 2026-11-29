import { ChevronRight, WifiOff, X } from "lucide-react";
import { useEffect, useSyncExternalStore } from "react";
import type { ReactNode } from "react";

import { absoluteTitle, relativeTime } from "../format";
import {
  getLocale,
  setLocale,
  subscribeLocale,
  syncDocumentLocale,
  tr,
  type Locale,
} from "../i18n";
import { splitId } from "../ordering";

export { tr, type Locale };

/** Subscribe to the bilingual UI locale (`"zh"` | `"en"`) and sync `<html lang>`. */
export function useLocale(): { locale: Locale; setLocale: (next: Locale) => void } {
  const locale = useSyncExternalStore(subscribeLocale, getLocale, getLocale);
  useEffect(() => {
    syncDocumentLocale(locale);
  }, [locale]);
  return { locale, setLocale };
}

/** Join class names, skipping falsy ones. */
export function cx(...parts: Array<string | false | null | undefined>): string {
  return parts.filter(Boolean).join(" ");
}

export function Card({
  className,
  children,
}: {
  className?: string;
  children: ReactNode;
}) {
  return (
    <section
      className={cx(
        "min-w-0 rounded-card bg-surface shadow-card",
        className,
      )}
    >
      {children}
    </section>
  );
}

export function CardHeader({
  icon,
  title,
  meta,
  className,
}: {
  icon?: ReactNode;
  title: ReactNode;
  meta?: ReactNode;
  className?: string;
}) {
  return (
    <header
      className={cx(
        "flex min-h-10 shrink-0 flex-wrap items-center gap-x-3 gap-y-1.5 border-b border-surface-border px-4 py-2",
        className,
      )}
    >
      <div className="flex min-w-0 flex-1 items-center gap-2">
        {icon && (
          <span className="flex shrink-0 text-faint-foreground">{icon}</span>
        )}
        <h2 className="min-w-0 break-words text-label font-medium text-foreground">
          {title}
        </h2>
      </div>
      {meta && (
        <div className="ml-auto flex min-w-0 max-w-full flex-wrap items-center gap-x-2 gap-y-1 text-caption text-muted-foreground">
          {meta}
        </div>
      )}
    </header>
  );
}

/** Small caption above a value. */
export function Eyebrow({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return (
    <div className={cx("text-caption text-muted-foreground", className)}>
      {children}
    </div>
  );
}

export function PageHeader({
  title,
  children,
}: {
  title: ReactNode;
  children?: ReactNode;
}) {
  return (
    <header className="flex min-h-12 shrink-0 flex-wrap items-center gap-x-3 gap-y-1.5 border-b border-surface-border bg-page-canvas px-4 py-2 sm:px-5">
      <div className="flex min-w-0 items-center gap-2.5">{title}</div>
      <div className="ml-auto flex min-w-0 flex-wrap items-center gap-2">{children}</div>
    </header>
  );
}

/** Connection status of a poll: a calm pulsing dot when live/fresh, static
 * amber/red when aging or frozen, red badge on poll error. */
export function LiveStatus({
  error,
  label,
  freshness = "fresh",
}: {
  error: string | null;
  label: ReactNode;
  freshness?: "fresh" | "aging" | "frozen";
}) {
  const { locale } = useLocale();
  if (error) {
    return (
      <span
        title={error}
        className="inline-flex h-6 items-center gap-1.5 rounded-md bg-fail-tint px-2 text-caption font-medium text-destructive ring-1 ring-destructive/25 ring-inset"
      >
        <WifiOff size={12} />
        {error.startsWith("HTTP 401")
          ? tr(locale, "需要令牌", "Token needed")
          : tr(locale, "连接断开", "Disconnected")}
      </span>
    );
  }
  if (freshness === "frozen") {
    return (
      <span
        title={tr(
          locale,
          "控制面快照已冻结，请勿仅凭旧快照重派或判断进展",
          "Control-plane snapshot is frozen; avoid dispatching from stale state",
        )}
        className="inline-flex h-6 items-center gap-1.5 rounded-md bg-fail-tint px-2 text-caption font-medium text-destructive ring-1 ring-destructive/25 ring-inset"
      >
        <span aria-hidden="true" className="inline-flex size-2 rounded-full bg-destructive" />
        <span className="tnum">{label}</span>
      </span>
    );
  }
  if (freshness === "aging") {
    return (
      <span
        title={tr(locale, "快照超过 3 分钟未刷新", "Snapshot has not refreshed in over 3 minutes")}
        className="inline-flex h-6 items-center gap-1.5 rounded-md bg-wait-tint px-2 text-caption font-medium text-warning ring-1 ring-warning/25 ring-inset"
      >
        <span aria-hidden="true" className="inline-flex size-2 rounded-full bg-warning" />
        <span className="tnum">{label}</span>
      </span>
    );
  }
  return (
    <span className="inline-flex h-6 items-center gap-1.5 text-caption text-muted-foreground">
      <span className="relative flex size-2">
        <span className="absolute inline-flex size-full animate-spawn-pulse rounded-full bg-success/50" />
        <span className="relative inline-flex size-2 rounded-full bg-success" />
      </span>
      <span className="tnum">{label}</span>
    </span>
  );
}

export function Button({
  children,
  onClick,
  title,
  className,
}: {
  children: ReactNode;
  onClick: () => void;
  title?: string;
  className?: string;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      title={title}
      className={cx(
        "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control bg-surface px-2.5 text-caption font-medium text-muted-foreground shadow-hairline transition-[color,box-shadow,background-color] hover:bg-surface-hover hover:text-foreground hover:shadow-raised focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring",
        className,
      )}
    >
      {children}
    </button>
  );
}

export function EmptyState({
  icon,
  title,
  hint,
  className,
}: {
  icon?: ReactNode;
  title: string;
  hint?: ReactNode;
  className?: string;
}) {
  return (
    <div
      className={cx(
        "flex flex-col items-center justify-center gap-1.5 px-6 py-8 text-center",
        className,
      )}
    >
      {icon && <span className="mb-1 text-faint-foreground">{icon}</span>}
      <p className="text-label font-medium text-muted-foreground">{title}</p>
      {hint && (
        <p className="max-w-sm text-caption text-faint-foreground">{hint}</p>
      )}
    </div>
  );
}

/** Right-hand slide-over with a backdrop; Escape closes it. */
export function Drawer({
  onClose,
  header,
  children,
  width = "max-w-4xl",
}: {
  onClose: () => void;
  header: ReactNode;
  children: ReactNode;
  width?: string;
}) {
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  return (
    <div className="fixed inset-0 z-40 flex justify-end">
      <div
        aria-hidden="true"
        onClick={onClose}
        className="animate-fade-in absolute inset-0 bg-black/55 backdrop-blur-[2px]"
      />
      <aside
        role="dialog"
        aria-modal="true"
        className={cx(
          "animate-drawer-in relative flex h-full w-full flex-col border-l border-border-strong bg-page-canvas shadow-[var(--floating-shadow)]",
          width,
        )}
      >
        {/* Only the title wrapper clips. The header bar itself must not, or it
            would cut off the Close button's focus ring. */}
        <header className="flex min-h-14 shrink-0 items-center gap-2.5 border-b border-surface-border px-4 pt-[max(0.5rem,env(safe-area-inset-top))] pb-2 sm:gap-3 sm:px-5">
          <div className="flex min-w-0 flex-1 items-center gap-2 overflow-hidden sm:gap-2.5">
            {header}
          </div>
          <kbd className="hidden shrink-0 rounded border border-surface-border px-1.5 py-0.5 font-mono text-micro text-faint-foreground lg:inline pointer-coarse:hidden">
            esc
          </kbd>
          <button
            type="button"
            onClick={onClose}
            aria-label="Close"
            className={cx(
              "grid size-8 shrink-0 place-items-center rounded-md text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:size-11",
              FOCUS_RING,
            )}
          >
            <X size={16} />
          </button>
        </header>
        {children}
      </aside>
    </div>
  );
}

export function Tabs<T extends string>({
  tabs,
  active,
  onChange,
}: {
  tabs: Array<{ id: T; label: ReactNode; count?: ReactNode }>;
  active: T;
  onChange: (id: T) => void;
}) {
  return (
    <div
      role="tablist"
      className="flex shrink-0 items-center gap-1 border-b border-surface-border px-3 sm:px-4"
    >
      {tabs.map((tab) => {
        const selected = tab.id === active;
        return (
          <button
            key={tab.id}
            type="button"
            role="tab"
            aria-selected={selected}
            onClick={() => onChange(tab.id)}
            className={cx(
              "relative -mb-px inline-flex h-10 items-center gap-1.5 border-b-2 px-2.5 text-label font-medium transition-colors",
              selected
                ? "border-foreground text-foreground"
                : "border-transparent text-muted-foreground hover:text-foreground",
            )}
          >
            {tab.label}
            {tab.count != null && (
              <span className="tnum rounded bg-muted px-1.5 py-px text-micro text-muted-foreground">
                {tab.count}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}

/** A filter chip: a pill with a hairline, the chosen one on the neutral
 * selected fill. One style for every row of filters (missions, the
 * scorecard's window, the RSI mission, the Show's speed): content is the
 * colour on the page, the chips are not. */
export function chip(on: boolean): string {
  return cx(
    "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-full px-3 text-caption shadow-hairline transition-[color,background-color,box-shadow]",
    on
      ? "bg-surface-selected font-medium text-foreground"
      : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
  );
}

/** The focus ring every interactive element shows on keyboard focus.
 * `outline-solid`, never `outline-none` beside it: in Tailwind 4,
 * `outline-none` sets the style variable `outline-2` reads to none. */
export const FOCUS_RING =
  "focus-visible:outline-2 focus-visible:outline-solid focus-visible:outline-offset-1 focus-visible:outline-ring";

/** The same ring drawn inside, for full-width rows a scroll box would clip. */
export const FOCUS_RING_INSET =
  "focus-visible:outline-2 focus-visible:outline-solid focus-visible:-outline-offset-2 focus-visible:outline-ring";

/**
 * A long id truncated in the middle: the head loses its end to an
 * ellipsis, the distinguishing suffix stays (`agent_worker_…_96`). The
 * whole id is the tooltip.
 */
export function MiddleId({
  id,
  className,
  title = true,
}: {
  id: string;
  className?: string;
  title?: boolean;
}) {
  const { head, tail } = splitId(id);
  return (
    <span
      className={cx("inline-flex min-w-0 max-w-full", className)}
      title={title ? id : undefined}
    >
      <span className="min-w-0 truncate">{head}</span>
      {tail && <span className="shrink-0">{tail}</span>}
    </span>
  );
}

/** What a row names first: the server's semantic label (one line that says
 * what the agent, task or item is doing, crates/spawn-cli/src/serve/labels.rs),
 * with the raw id under it, small and monospace, selectable whole: ids are
 * the keys of the CLI and of SQL. Without a label (an older server) the id
 * alone, as before. */
export function LabeledId({
  label,
  id,
  className,
  clamp = 2,
}: {
  label: string | null;
  id: string;
  className?: string;
  /** Lines the label may wrap to before it is cut. */
  clamp?: 1 | 2;
}) {
  if (!label) return <MiddleId id={id} className={className} />;
  return (
    <span className="flex min-w-0 max-w-full flex-col">
      <span
        className={cx("min-w-0", clamp === 2 ? "line-clamp-2 break-words" : "truncate", className)}
        title={label}
      >
        {label}
      </span>
      <MiddleId id={id} className="select-all font-mono text-micro font-normal text-faint-foreground" />
    </span>
  );
}

/** A relative time ("12m ago") that carries the absolute local time, and
 * UTC, in its tooltip. */
export function Ago({
  ms,
  className,
  format = relativeTime,
}: {
  ms: number | null | undefined;
  className?: string;
  format?: (ms: number | null | undefined) => string;
}) {
  const valid = ms != null && Number.isFinite(ms) && ms > 0;
  return (
    <time
      dateTime={valid ? new Date(ms).toISOString() : undefined}
      title={absoluteTitle(ms)}
      className={cx("tnum whitespace-nowrap", className)}
    >
      {format(ms)}
    </time>
  );
}

/** "12m" from "12m ago": a duration up to now. */
export function sinceText(ms: number | null | undefined): string {
  return relativeTime(ms).replace(" ago", "");
}

/**
 * The header of a group in a list: its label and count, and, when it
 * folds, a button with aria-expanded.
 */
export function GroupHeader({
  label,
  count,
  expanded,
  onToggle,
  trailing,
  className,
}: {
  label: ReactNode;
  count: number;
  /** Undefined for a group that does not fold. */
  expanded?: boolean;
  onToggle?: () => void;
  trailing?: ReactNode;
  className?: string;
}) {
  const body = (
    <>
      {onToggle && (
        <ChevronRight
          size={12}
          aria-hidden="true"
          className={cx(
            "shrink-0 transition-transform duration-150 motion-reduce:transition-none",
            expanded && "rotate-90",
          )}
        />
      )}
      <span>{label}</span>
      <span className="tnum font-normal tracking-normal text-muted-foreground">{count}</span>
    </>
  );
  return (
    <div
      className={cx(
        "flex items-center gap-2 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground",
        className,
      )}
    >
      {onToggle ? (
        <button
          type="button"
          aria-expanded={expanded}
          onClick={onToggle}
          className={cx(
            "-mx-1 inline-flex items-center gap-1.5 rounded px-1 py-0.5 uppercase hover:text-foreground",
            FOCUS_RING,
          )}
        >
          {body}
        </button>
      ) : (
        <span className="inline-flex items-center gap-1.5">{body}</span>
      )}
      {trailing && <span className="ml-auto normal-case tracking-normal">{trailing}</span>}
    </div>
  );
}
