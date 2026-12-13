import { CircleAlert, Copy, RefreshCw, WifiOff, X } from "lucide-react";
import { useEffect, useState, useSyncExternalStore } from "react";
import type { ReactNode } from "react";

import { copyText } from "../clipboard";

import { absoluteTitle, relativeTime, sinceText } from "../format";
import {
  deriveLinkTone,
  getLinkHealth,
  linkStatusLabel,
  pollFailure,
  sanitizeLinkError,
  subscribeLinkHealth,
  type LinkHealthSnapshot,
} from "../linkHealth";
import { Skeleton } from "./ui/skeleton";
import {
  getLocale,
  setLocale,
  subscribeLocale,
  syncDocumentLocale,
  tr,
  type Locale,
} from "../i18n";

export { tr, type Locale };

/** Subscribe to the bilingual UI locale (`"zh"` | `"en"`) and sync `<html lang>`. */
export function useLocale(): { locale: Locale; setLocale: (next: Locale) => void } {
  const locale = useSyncExternalStore(subscribeLocale, getLocale, getLocale);
  useEffect(() => {
    syncDocumentLocale(locale);
  }, [locale]);
  return { locale, setLocale };
}

/** Wall clock that re-renders its caller every `intervalMs`. */
export function useNow(intervalMs = 1_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), intervalMs);
    return () => window.clearInterval(timer);
  }, [intervalMs]);
  return now;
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
        "flex min-h-10 shrink-0 flex-wrap items-center gap-x-3 gap-y-1.5 border-b border-surface-border px-4 py-2.5",
        className,
      )}
    >
      <div className="flex min-w-0 flex-1 items-center gap-2">
        {icon && (
          <span className="flex shrink-0 text-faint-foreground">{icon}</span>
        )}
        <h2 className="min-w-0 break-words text-label font-semibold text-foreground">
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

export function PageHeader({
  title,
  repeatsNav = false,
  leading,
  children,
}: {
  title: ReactNode;
  /** The title only repeats the page's nav label: below `md` the mobile
   * header already says it, so it is not said twice. */
  repeatsNav?: boolean;
  /** Primary controls anchored on the leading side so late-arriving
   * trailing status pills cannot shift them horizontally. */
  leading?: ReactNode;
  children?: ReactNode;
}) {
  return (
    <header className="flex min-h-12 shrink-0 flex-wrap items-center gap-x-4 gap-y-2 border-b border-surface-border bg-page-canvas px-4 py-2 sm:px-5">
      <div className={cx("min-w-0 items-center gap-2.5", repeatsNav ? "hidden md:flex" : "flex")}>{title}</div>
      {leading}
      <div className={cx("flex min-w-0 flex-wrap items-center gap-2", leading ? "md:ml-auto" : "ml-auto")}>
        {children}
      </div>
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
  const { sseState } = useLinkHealth();
  if (error) {
    const safeError = sanitizeLinkError(error) ?? "transport error";
    const failure = pollFailure(error, sseState);
    if (failure === "read") {
      // The live stream is up: this board's read alone failed (issue #622).
      return (
        <span
          role="status"
          title={safeError}
          className="inline-flex h-6 items-center gap-1.5 rounded-md bg-wait-tint px-2 text-caption font-medium text-warning ring-1 ring-warning/25 ring-inset"
        >
          <CircleAlert size={12} aria-hidden="true" />
          {tr(locale, `读取失败（${safeError}）`, `Read failed (${safeError})`)}
        </span>
      );
    }
    return (
      <span
        title={safeError}
        className="inline-flex h-6 items-center gap-1.5 rounded-md bg-fail-tint px-2 text-caption font-medium text-destructive ring-1 ring-destructive/25 ring-inset"
      >
        <WifiOff size={12} />
        {failure === "auth" ? tr(locale, "需要令牌", "Token needed") : tr(locale, "连接断开", "Disconnected")}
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

/** Subscribe to live SSE/HTTP transport telemetry from `linkHealth.ts`. */
export function useLinkHealth(): LinkHealthSnapshot {
  return useSyncExternalStore(subscribeLinkHealth, getLinkHealth, getLinkHealth);
}

/** Compact transport telemetry pill: shows SSE state, HTTP latency, in-flight
 * sync indicator, and rich diagnostics on hover. */
export function LinkHealthBadge({
  compact = false,
  className,
}: {
  compact?: boolean;
  className?: string;
}) {
  const { locale } = useLocale();
  const health = useLinkHealth();
  const tone = deriveLinkTone(health);
  const label = linkStatusLabel(health, locale);

  const safeSseError = sanitizeLinkError(health.sseError);
  const safeLastError = sanitizeLinkError(health.lastError);

  const tooltipLines: string[] = [
    tr(
      locale,
      `实时通道：${health.sseState}${safeSseError ? ` (${safeSseError})` : ""}`,
      `Live SSE: ${health.sseState}${safeSseError ? ` (${safeSseError})` : ""}`,
    ),
  ];
  if (health.lastRttMs !== null || health.avgRttMs !== null) {
    tooltipLines.push(
      tr(
        locale,
        `接口耗时：最近 ${health.lastRttMs ?? "—"}ms / 平均 ${health.avgRttMs ?? "—"}ms`,
        `API RTT: last ${health.lastRttMs ?? "—"}ms / avg ${health.avgRttMs ?? "—"}ms`,
      ),
    );
  }
  if (health.inFlight > 0) {
    tooltipLines.push(
      tr(locale, `并发请求中：${health.inFlight}`, `In-flight requests: ${health.inFlight}`),
    );
  }
  if (safeLastError) {
    tooltipLines.push(tr(locale, `最近错误：${safeLastError}`, `Last error: ${safeLastError}`));
  }

  const toneClass =
    tone === "offline"
      ? "bg-fail-tint text-destructive ring-destructive/25"
      : tone === "reconnecting" || tone === "slow"
        ? "bg-wait-tint text-warning ring-warning/25"
        : "bg-ok-tint text-success ring-success/25";

  const dotClass =
    tone === "offline"
      ? "bg-destructive"
      : tone === "reconnecting" || tone === "slow"
        ? "bg-warning"
        : "bg-success";

  return (
    <span
      data-testid="link-health-badge"
      data-link-tone={tone}
      title={tooltipLines.join("\n")}
      className={cx(
        "tnum inline-flex h-6 shrink-0 items-center gap-1.5 rounded-md px-2 text-caption font-medium ring-1 ring-inset",
        toneClass,
        className,
      )}
    >
      {tone === "offline" ? (
        <WifiOff size={12} aria-hidden="true" />
      ) : (
        <span className="relative flex size-2" aria-hidden="true">
          {tone === "live" && (
            <span className="absolute inline-flex size-full animate-spawn-pulse rounded-full bg-success/50" />
          )}
          <span className={cx("relative inline-flex size-2 rounded-full", dotClass)} />
        </span>
      )}
      <span>{label}</span>
      {!compact && health.inFlight > 0 && (
        <RefreshCw size={11} aria-hidden="true" className="animate-spin opacity-75" />
      )}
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

/** The height of a drawer's control row (actions, `esc`, Close). A header
 * with more than one row puts its first row in this class, so the title
 * row and the controls share one line. */
export const DRAWER_ROW = "flex min-h-8 items-center pointer-coarse:min-h-11";

/** How many drawer frames stand in for a drawer whose chunk is loading:
 * the drawer that replaces one does not slide in a second time. */
let drawerFramesShowing = 0;

/** Right-hand slide-over with a backdrop; Escape closes it. `actions` sit
 * in the control row, on the title row's line, before `esc` and Close. */
export function Drawer({
  onClose,
  header,
  actions,
  children,
  width = "max-w-4xl",
}: {
  onClose: () => void;
  header: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
  width?: string;
}) {
  // Rendered while its loading frame still shows: the frame already slid in.
  const [slideIn] = useState(() => drawerFramesShowing === 0);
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
          slideIn && "animate-drawer-in",
          "relative flex h-full w-full flex-col border-l border-border-strong bg-page-canvas shadow-[var(--floating-shadow)]",
          width,
        )}
      >
        {/* Only the title wrapper clips. The header bar itself must not, or it
            would cut off the Close button's focus ring. */}
        <header className="flex min-h-14 shrink-0 items-start gap-2.5 border-b border-surface-border px-4 pt-[max(0.75rem,env(safe-area-inset-top))] pb-3 sm:gap-3 sm:px-5">
          <div className={cx(DRAWER_ROW, "min-w-0 flex-1 gap-2 overflow-hidden sm:gap-2.5")}>
            {header}
          </div>
          <div className={cx(DRAWER_ROW, "shrink-0 gap-2")}>
            {actions}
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
          </div>
        </header>
        {children}
      </aside>
    </div>
  );
}

/** A drawer's frame while its chunk loads: the backdrop, the panel, its
 * title and Close show on the click's frame, the body as placeholders. */
export function DrawerFrame({
  title,
  width,
  onClose,
}: {
  title: ReactNode;
  width?: string;
  onClose: () => void;
}) {
  useEffect(() => {
    drawerFramesShowing += 1;
    return () => {
      drawerFramesShowing -= 1;
    };
  }, []);
  return (
    <Drawer
      onClose={onClose}
      width={width}
      header={<h2 className="truncate text-body font-semibold text-foreground">{title}</h2>}
    >
      <div aria-busy="true" className="min-h-0 flex-1 space-y-4 overflow-hidden p-4 sm:p-5">
        <Skeleton height={88} radius={12} />
        <Skeleton height={140} radius={12} />
        <Skeleton height={64} radius={12} />
      </div>
    </Drawer>
  );
}

/** A view's page while its chunk loads: a header bar and card-shaped
 * placeholders where the view will be, so a click changes the page at once. */
export function PageFrame({ title }: { title: ReactNode }) {
  return (
    <div aria-busy="true" className="flex min-h-0 flex-1 flex-col bg-page-canvas">
      <PageHeader title={<h1 className="text-title-sm font-semibold text-foreground">{title}</h1>} repeatsNav />
      <div className="grid min-h-0 flex-1 content-start gap-3 overflow-hidden p-3 sm:grid-cols-2 sm:p-4 xl:grid-cols-3">
        <Skeleton height={112} radius={12} />
        <Skeleton height={112} radius={12} />
        <Skeleton height={112} radius={12} className="hidden xl:block" />
        <Skeleton height={260} radius={12} className="sm:col-span-2 xl:col-span-3" />
      </div>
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

/** A relative time ("12m ago") that carries the absolute local time, and
 * UTC, in its tooltip. */
export function Ago({
  ms,
  className,
  format,
}: {
  ms: number | null | undefined;
  className?: string;
  format?: (ms: number | null | undefined) => string;
}) {
  const { locale } = useLocale();
  const valid = ms != null && Number.isFinite(ms) && ms > 0;
  return (
    <time
      dateTime={valid ? new Date(ms).toISOString() : undefined}
      title={absoluteTitle(ms, locale)}
      className={cx("tnum whitespace-nowrap", className)}
    >
      {format ? format(ms) : relativeTime(ms, locale)}
    </time>
  );
}

export { sinceText };

/** A path that truncates at its start, so the trailing filename stays in
 * view: the box runs right-to-left to put the ellipsis on the left, and the
 * `<bdi>` keeps the path itself reading left-to-right. */
export function StartTruncatedPath({ path, className }: { path: string; className?: string }) {
  return (
    <span dir="rtl" className={cx("block min-w-0 truncate text-left", className)} title={path}>
      <bdi>{path}</bdi>
    </span>
  );
}

/** An objective's ADT contract: its summary, the types it introduces and the
 * invariants the work must preserve. Nothing renders without a contract. */
export function AdtContractCard({
  contract,
}: {
  contract: { summary: string; types: string[]; invariants: string[] } | null;
}) {
  const { locale } = useLocale();
  if (!contract) return null;
  return (
    <section className="mt-1 flex flex-col gap-2 rounded-card border border-surface-border bg-page-canvas p-3">
      <div className="text-micro font-medium text-faint-foreground">
        {tr(locale, "ADT 关键细节", "ADT contract")}
      </div>
      <p className="whitespace-pre-wrap break-words text-caption text-foreground">{contract.summary}</p>
      {contract.types.length > 0 && (
        <div className="flex flex-col gap-1">
          <div className="text-micro text-faint-foreground">{tr(locale, "类型", "Types")}</div>
          <ul className="flex flex-wrap gap-1">
            {contract.types.map((item, index) => (
              <li
                key={`${index}:${item}`}
                className="rounded-chip bg-surface px-1.5 py-px font-mono text-micro text-muted-foreground"
              >
                {item}
              </li>
            ))}
          </ul>
        </div>
      )}
      {contract.invariants.length > 0 && (
        <div className="flex flex-col gap-1">
          <div className="text-micro text-faint-foreground">{tr(locale, "不变量", "Invariants")}</div>
          <ul className="list-disc space-y-1 pl-4 text-caption text-muted-foreground">
            {contract.invariants.map((item, index) => (
              <li key={`${index}:${item}`}>{item}</li>
            ))}
          </ul>
        </div>
      )}
    </section>
  );
}

export function CopyTextButton({
  locale,
  text,
  label,
  dataAttr,
}: {
  locale: Locale;
  text: string;
  label?: string;
  dataAttr?: string;
}) {
  const [copied, setCopied] = useState<"idle" | "ok" | "fail">("idle");
  const handleCopy = async () => {
    const ok = await copyText(text);
    setCopied(ok ? "ok" : "fail");
  };
  return (
    <button
      type="button"
      {...(dataAttr ? { [dataAttr]: "" } : {})}
      onClick={() => void handleCopy()}
      className={cx(
        "inline-flex shrink-0 items-center gap-1 rounded-control border border-surface-border bg-surface px-2 py-0.5 text-micro font-medium text-foreground hover:bg-surface-hover",
        FOCUS_RING,
      )}
    >
      <Copy size={11} aria-hidden="true" />
      {copied === "ok"
        ? tr(locale, "已复制", "Copied")
        : copied === "fail"
          ? tr(locale, "复制失败", "Copy failed")
          : (label ?? tr(locale, "复制原文", "Copy"))}
    </button>
  );
}

export function blockedDeliveryLabel(
  locale: Locale,
  kind: "auth_changed" | "target_changed" | "blocked_auth" | "blocked_target" | "refused",
): string {
  if (kind === "auth_changed" || kind === "blocked_auth") {
    return tr(locale, "授权已变，已阻止发送", "Authorization changed — blocked");
  }
  if (kind === "target_changed" || kind === "blocked_target") {
    return tr(locale, "目标已变，已阻止发送", "Target changed — blocked");
  }
  return tr(locale, "未送达，可找回原文", "Not sent — recover text");
}
