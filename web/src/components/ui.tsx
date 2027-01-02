import {
  ChevronDown,
  ChevronRight,
  CircleAlert,
  Copy,
  RefreshCw,
  WifiOff,
  X,
} from "lucide-react";
import { useCallback, useEffect, useId, useRef, useState, useSyncExternalStore, type ReactNode } from "react";

import type { SessionState } from "../api";
import { copyText } from "../clipboard";
import { absoluteTitle, relativeTime, sinceText } from "../format";
import {
  getLocale,
  setLocale,
  subscribeLocale,
  syncDocumentLocale,
  tr,
  trKey,
  type Locale,
} from "../i18n";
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

export { sinceText, tr, trKey, type Locale };

const VERDICT_LABELS: Record<string, [string, string]> = {
  accepted: ["通过", "accepted"],
  rejected: ["拒绝", "rejected"],
  aborted: ["中止", "aborted"],
  conflict: ["冲突", "conflict"],
  incompatible: ["基线冲突", "incompatible"],
  stale: ["已过期", "stale"],
  no_room: ["无并发槽位", "no_room"],
  host_fault: ["主机故障", "host_fault"],
};

export const verdictLabel = (verdict: string, locale: Locale): string => {
  const pair = Object.hasOwn(VERDICT_LABELS, verdict) ? VERDICT_LABELS[verdict] : undefined;
  return pair ? tr(locale, pair[0], pair[1]) : verdict;
};

const TASK_STATE_LABELS: Record<string, [string, string]> = {
  assigned: ["已分配", "assigned"],
  delivered: ["执行中", "delivered"],
  in_progress: ["进行中", "in progress"],
  revise: ["待修订", "revise"],
  stuck: ["停滞", "stuck"],
  idle: ["空闲", "idle"],
  gating: ["门禁中", "gating"],
  reported: ["已提交", "reported"],
  accepted: ["已验收", "accepted"],
  landing: ["落地中", "landing"],
  landed: ["已落地", "landed"],
  cancelled: ["已取消", "cancelled"],
  aborted: ["已中止", "aborted"],
};

export const taskStateLabel = (state: string, locale: Locale): string => {
  const pair = Object.hasOwn(TASK_STATE_LABELS, state) ? TASK_STATE_LABELS[state] : undefined;
  return pair ? tr(locale, pair[0], pair[1]) : state;
};

export function useLocale(): {
  locale: Locale;
  setLocale: (next: Locale) => void;
  t: (zh: string, en: string) => string;
} {
  const locale = useSyncExternalStore(subscribeLocale, getLocale, getLocale);
  useEffect(() => {
    syncDocumentLocale(locale);
  }, [locale]);
  const t = useCallback((zh: string, en: string) => (locale === "zh" ? zh : en), [locale]);
  return { locale, setLocale, t };
}

export function useNow(intervalMs = 1_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), intervalMs);
    return () => window.clearInterval(timer);
  }, [intervalMs]);
  return now;
}

export function cx(...parts: Array<string | false | null | undefined>): string {
  return parts.filter(Boolean).join(" ");
}

export function Card(p: { className?: string; "data-testid"?: string; children: ReactNode }) {
  return (
    <section
      data-testid={p["data-testid"]}
      className={cx("min-w-0 rounded-card bg-surface shadow-card", p.className)}
    >
      {p.children}
    </section>
  );
}

export function CardHeader(p: {
  icon?: ReactNode;
  title: ReactNode;
  meta?: ReactNode;
  className?: string;
}) {
  return (
    <header
      className={cx(
        "flex min-h-10 shrink-0 flex-wrap items-center gap-x-3 gap-y-1.5 border-b border-surface-border px-4 py-2.5",
        p.className,
      )}
    >
      <div className="flex min-w-[min(100%,8rem)] flex-1 items-center gap-2">
        {p.icon && <span className="flex shrink-0 text-faint-foreground">{p.icon}</span>}
        <h2 className="min-w-0 break-words text-label font-semibold text-foreground">{p.title}</h2>
      </div>
      {p.meta && (
        <div className="ml-auto flex min-w-0 max-w-full flex-wrap items-center gap-x-2 gap-y-1 text-caption text-muted-foreground">
          {p.meta}
        </div>
      )}
    </header>
  );
}

export function PageHeader(p: {
  title: ReactNode;
  repeatsNav?: boolean;
  leading?: ReactNode;
  children?: ReactNode;
}) {
  const emptyMobile = Boolean(p.repeatsNav) && !p.leading && !p.children;
  return (
    <header
      className={cx(
        "min-h-10 shrink-0 flex-wrap items-center gap-x-3 gap-y-1.5 border-b border-surface-border bg-page-canvas px-3 py-1.5 sm:px-5",
        emptyMobile ? "hidden md:flex" : "flex",
      )}
    >
      <div className={cx("min-w-0 items-center gap-2.5", p.repeatsNav ? "sr-only md:not-sr-only md:flex" : "flex")}>
        {typeof p.title === "string" ? (
          <h1 className="line-clamp-1 break-words text-title font-semibold tracking-tight text-foreground [text-wrap:initial]">{p.title}</h1>
        ) : (
          p.title
        )}
      </div>
      {p.leading}
      <div
        className={cx(
          "flex min-w-0 max-w-full flex-wrap items-center gap-2",
          p.leading ? "lg:ml-auto" : p.repeatsNav ? "flex-1 justify-start md:flex-initial md:ml-auto md:justify-end" : "ml-auto",
        )}
      >
        {p.children}
      </div>
    </header>
  );
}

const STATUS_BADGE =
  "inline-flex h-6 items-center gap-1.5 rounded-md px-2 text-caption font-medium ring-1 ring-inset pointer-coarse:h-7";

const STATUS_RING: Record<"ok" | "warn" | "fail", string> = {
  ok: "bg-ok-tint text-success ring-success/25",
  warn: "bg-wait-tint text-warning ring-warning/25",
  fail: "bg-fail-tint text-destructive ring-destructive/25",
};

export function LiveStatus(p: {
  error: string | null;
  label: ReactNode;
  freshness?: "fresh" | "aging" | "frozen";
}) {
  const { error, label, freshness = "fresh" } = p;
  const { locale } = useLocale();
  const { sseState } = useLinkHealth();
  if (error) {
    const safeError = sanitizeLinkError(error) ?? "transport error";
    const failure = pollFailure(error, sseState);
    if (failure === "read") {
      return (
        <span role="status" title={safeError} className={cx(STATUS_BADGE, STATUS_RING.warn)}>
          <CircleAlert size={12} aria-hidden="true" />
          {tr(locale, `读取失败（${safeError}）`, `Read failed (${safeError})`)}
        </span>
      );
    }
    return (
      <span title={safeError} className={cx(STATUS_BADGE, STATUS_RING.fail)}>
        <WifiOff size={12} />
        {failure === "auth"
          ? tr(locale, "需要令牌", "Token needed")
          : tr(locale, "连接断开", "Disconnected")}
      </span>
    );
  }
  if (freshness === "frozen" || freshness === "aging") {
    const frozen = freshness === "frozen";
    return (
      <span
        title={
          frozen
            ? tr(
                locale,
                "控制面快照已冻结，请勿仅凭旧快照重派或判断进展",
                "Control-plane snapshot is frozen; avoid dispatching from stale state",
              )
            : tr(locale, "快照超过 3 分钟未刷新", "Snapshot has not refreshed in over 3 minutes")
        }
        className={cx(STATUS_BADGE, frozen ? STATUS_RING.fail : STATUS_RING.warn)}
      >
        <span
          aria-hidden="true"
          className={cx("inline-flex size-2 rounded-full", frozen ? "bg-destructive" : "bg-warning")}
        />
        <span className="tnum">{label}</span>
      </span>
    );
  }
  return (
    <span
      aria-label={!label ? tr(locale, "实时连接正常", "Live connection healthy") : undefined}
      className="inline-flex h-6 items-center gap-1.5 text-caption text-muted-foreground"
    >
      <span className="relative flex size-2" aria-hidden="true">
        <span className="absolute inline-flex size-full animate-spawn-pulse rounded-full bg-success/50" />
        <span className="relative inline-flex size-2 rounded-full bg-success" />
      </span>
      {label && <span className="tnum">{label}</span>}
    </span>
  );
}

export function useLinkHealth(): LinkHealthSnapshot {
  return useSyncExternalStore(subscribeLinkHealth, getLinkHealth, getLinkHealth);
}

export function LinkHealthBadge(p: { compact?: boolean; className?: string }) {
  const { compact = false, className } = p;
  const { locale } = useLocale();
  const health = useLinkHealth();
  const tone = deriveLinkTone(health);
  const safeSseError = sanitizeLinkError(health.sseError);
  const safeLastError = sanitizeLinkError(health.lastError);

  const tooltipLines = [
    tr(
      locale,
      `实时通道：${health.sseState}${safeSseError ? ` (${safeSseError})` : ""}`,
      `Live SSE: ${health.sseState}${safeSseError ? ` (${safeSseError})` : ""}`,
    ),
    (health.lastRttMs !== null || health.avgRttMs !== null) &&
      tr(
        locale,
        `接口耗时：最近 ${health.lastRttMs ?? "—"}ms / 平均 ${health.avgRttMs ?? "—"}ms`,
        `API RTT: last ${health.lastRttMs ?? "—"}ms / avg ${health.avgRttMs ?? "—"}ms`,
      ),
    health.inFlight > 0 &&
      tr(locale, `并发请求中：${health.inFlight}`, `In-flight requests: ${health.inFlight}`),
    safeLastError && tr(locale, `最近错误：${safeLastError}`, `Last error: ${safeLastError}`),
  ].filter(Boolean);

  const ringKey = tone === "offline" ? "fail" : tone === "live" ? "ok" : "warn";
  const dotClass =
    ringKey === "fail" ? "bg-destructive" : ringKey === "warn" ? "bg-warning" : "bg-success";

  return (
    <span
      data-testid="link-health-badge"
      data-link-tone={tone}
      title={tooltipLines.join("\n")}
      className={cx("tnum shrink-0", STATUS_BADGE, STATUS_RING[ringKey], className)}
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
      <span>{linkStatusLabel(health, locale)}</span>
      {!compact && health.inFlight > 0 && (
        <RefreshCw size={11} aria-hidden="true" className="animate-spin opacity-75" />
      )}
    </span>
  );
}

export function Button(
  p: {
    children: ReactNode;
    onClick: () => void;
    title?: string;
    className?: string;
  } & Record<`data-${string}`, string | undefined>,
) {
  const { children, onClick, title, className, ...rest } = p;
  return (
    <button
      type="button"
      onClick={onClick}
      title={title}
      {...rest}
      className={cx(
        "sp-touch-hit inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control bg-surface px-2.5 pointer-coarse:h-8",
        "text-caption font-medium text-muted-foreground shadow-hairline",
        "transition-[color,box-shadow,background-color] hover:bg-surface-hover",
        "hover:text-foreground hover:shadow-raised focus-visible:outline-2",
        "focus-visible:outline-offset-1 focus-visible:outline-ring",
        className,
      )}
    >
      {children}
    </button>
  );
}

export function EmptyState(p: {
  icon?: ReactNode;
  title: string;
  hint?: ReactNode;
  className?: string;
}) {
  return (
    <div className={cx("flex flex-col items-center justify-center gap-1.5 px-6 py-8 text-center", p.className)}>
      {p.icon && <span className="mb-1 text-faint-foreground">{p.icon}</span>}
      <p className="text-label font-medium text-muted-foreground">{p.title}</p>
      {p.hint && <p className="max-w-sm text-caption text-faint-foreground">{p.hint}</p>}
    </div>
  );
}

export const DRAWER_ROW = "flex min-h-8 items-center pointer-coarse:min-h-9";
let drawerFramesShowing = 0;

export function Drawer(p: {
  onClose: () => void;
  header: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
  width?: string;
}) {
  const { t } = useLocale();
  const headingId = useId();
  const dialogRef = useRef<HTMLElement>(null);
  const [slideIn] = useState(() => drawerFramesShowing === 0);
  const onCloseRef = useRef(p.onClose);
  onCloseRef.current = p.onClose;
  useEffect(() => {
    const prev = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const node = dialogRef.current;
    const focusables = () =>
      Array.from(
        node?.querySelectorAll<HTMLElement>(
          'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
        ) ?? [],
      ).filter((el) => el.offsetParent !== null);
    if (node && !node.contains(document.activeElement)) {
      (focusables()[0] ?? node).focus({ preventScroll: true });
    }
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        onCloseRef.current();
        return;
      }
      if (e.key !== "Tab") return;
      const list = focusables();
      if (list.length === 0) return;
      const first = list[0];
      const last = list[list.length - 1];
      if (e.shiftKey && (document.activeElement === first || document.activeElement === node)) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      prev?.focus?.({ preventScroll: true });
    };
  }, []);

  return (
    <div className="fixed inset-0 z-40 flex justify-end">
      <div
        aria-hidden="true"
        onClick={p.onClose}
        className="animate-fade-in sp-backdrop absolute inset-0 bg-black/55"
      />
      <aside
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={headingId}
        tabIndex={-1}
        className={cx(
          slideIn && "animate-drawer-in",
          "relative flex h-full w-full flex-col border-l border-border-strong bg-page-canvas shadow-[var(--floating-shadow)] focus:outline-none",
          p.width ?? "max-w-4xl",
        )}
      >
        <header className="flex min-h-14 shrink-0 items-start gap-2.5 border-b border-surface-border px-4 pt-[max(0.75rem,env(safe-area-inset-top))] pb-3 sm:gap-3 sm:px-5">
          <div id={headingId} className={cx(DRAWER_ROW, "min-w-0 flex-1 gap-2 overflow-hidden sm:gap-2.5")}>
            {p.header}
          </div>
          <div className={cx(DRAWER_ROW, "shrink-0 gap-2")}>
            {p.actions}
            <kbd className="hidden shrink-0 rounded border border-surface-border px-1.5 py-0.5 font-mono text-micro text-faint-foreground lg:inline pointer-coarse:hidden">
              esc
            </kbd>
            <button
              type="button"
              data-drawer-close="true"
              onClick={p.onClose}
              aria-label={t("关闭", "Close")}
              className={cx(
                "sp-touch-hit grid size-8 shrink-0 place-items-center rounded-md text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:size-9",
                FOCUS_RING,
              )}
            >
              <X size={16} />
            </button>
          </div>
        </header>
        {p.children}
      </aside>
    </div>
  );
}

export function DrawerFrame(p: { title: ReactNode; width?: string; onClose: () => void }) {
  useEffect(() => {
    drawerFramesShowing += 1;
    return () => {
      drawerFramesShowing -= 1;
    };
  }, []);
  return (
    <Drawer
      onClose={p.onClose}
      width={p.width}
      header={<h2 className="truncate text-body font-semibold text-foreground">{p.title}</h2>}
    >
      <div aria-busy="true" className="min-h-0 flex-1 space-y-4 overflow-hidden p-4 sm:p-5">
        <Skeleton height={88} radius={12} />
        <Skeleton height={140} radius={12} />
        <Skeleton height={64} radius={12} />
      </div>
    </Drawer>
  );
}

export function PageFrame({ title }: { title: ReactNode }) {
  return (
    <div aria-busy="true" className="flex min-h-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={<h1 className="text-title-sm font-semibold text-foreground">{title}</h1>}
        repeatsNav
      />
      <div className="grid min-h-0 flex-1 content-start gap-3 overflow-hidden p-3 sm:grid-cols-2 sm:p-4 xl:grid-cols-3">
        <Skeleton height={112} radius={12} />
        <Skeleton height={112} radius={12} />
        <div className="hidden xl:block">
          <Skeleton height={112} radius={12} />
        </div>
        <Skeleton height={260} radius={12} className="sm:col-span-2 xl:col-span-3" />
      </div>
    </div>
  );
}

export function chip(on: boolean): string {
  return cx(
    "sp-touch-hit inline-flex h-7 shrink-0 items-center gap-1.5 rounded-full px-3 text-caption shadow-hairline transition-[color,background-color,box-shadow] pointer-coarse:h-8",
    on
      ? "bg-surface-selected font-medium text-foreground"
      : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
  );
}

export const FOCUS_RING =
  "focus-visible:outline-2 focus-visible:outline-solid focus-visible:outline-offset-1 focus-visible:outline-ring";
export const FOCUS_RING_INSET =
  "focus-visible:outline-2 focus-visible:outline-solid focus-visible:-outline-offset-2 focus-visible:outline-ring";

export function Ago(p: {
  ms: number | null | undefined;
  className?: string;
  format?: (ms: number | null | undefined) => string;
}) {
  const { locale } = useLocale();
  const valid = p.ms != null && Number.isFinite(p.ms) && p.ms > 0;
  return (
    <time
      dateTime={valid ? new Date(p.ms as number).toISOString() : undefined}
      title={absoluteTitle(p.ms, locale)}
      className={cx("tnum whitespace-nowrap", p.className)}
    >
      {p.format ? p.format(p.ms) : relativeTime(p.ms, locale)}
    </time>
  );
}

export function StartTruncatedPath({ path, className }: { path: string; className?: string }) {
  return (
    <span dir="rtl" className={cx("block min-w-0 truncate text-left", className)} title={path}>
      <bdi>{path}</bdi>
    </span>
  );
}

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
      <p className="whitespace-pre-wrap break-words text-caption text-foreground">
        {contract.summary}
      </p>
      {contract.types.length > 0 && (
        <div className="flex flex-col gap-1">
          <div className="text-micro text-faint-foreground">{tr(locale, "类型", "Types")}</div>
          <ul className="flex flex-wrap gap-1">
            {contract.types.map((item, i) => (
              <li
                key={`${i}:${item}`}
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
          <div className="text-micro text-faint-foreground">
            {tr(locale, "不变量", "Invariants")}
          </div>
          <ul className="list-disc space-y-1 pl-4 text-caption text-muted-foreground">
            {contract.invariants.map((item, i) => (
              <li key={`${i}:${item}`}>{item}</li>
            ))}
          </ul>
        </div>
      )}
    </section>
  );
}

export function CopyTextButton(p: {
  locale: Locale;
  text: string;
  label?: string;
  dataAttr?: string;
}) {
  const [copied, setCopied] = useState<"idle" | "ok" | "fail">("idle");
  return (
    <button
      type="button"
      {...(p.dataAttr ? { [p.dataAttr]: "" } : {})}
      onClick={() => void copyText(p.text).then((ok) => setCopied(ok ? "ok" : "fail"))}
      className={cx(
        "sp-touch-hit inline-flex h-6 shrink-0 items-center gap-1 rounded-control border border-surface-border bg-surface px-2 text-micro font-medium text-foreground hover:bg-surface-hover pointer-coarse:h-7 pointer-coarse:px-2.5",
        FOCUS_RING,
      )}
    >
      <Copy size={11} aria-hidden="true" />
      {copied === "ok"
        ? tr(p.locale, "已复制", "Copied")
        : copied === "fail"
          ? tr(p.locale, "复制失败", "Copy failed")
          : (p.label ?? tr(p.locale, "复制原文", "Copy"))}
    </button>
  );
}

export function blockedDeliveryLabel(
  locale: Locale,
  kind: "auth_changed" | "target_changed" | "blocked_auth" | "blocked_target" | "refused",
): string {
  if (kind === "auth_changed" || kind === "blocked_auth")
    return tr(locale, "授权已变，已阻止发送", "Authorization changed — blocked");
  if (kind === "target_changed" || kind === "blocked_target")
    return tr(locale, "目标已变，已阻止发送", "Target changed — blocked");
  return tr(locale, "未送达，可找回原文", "Not sent — recover text");
}

export type Tone = "ok" | "info" | "warn" | "fail" | "idle";

export const TONE_CHIP: Record<Tone, string> = {
  ok: "bg-ok-tint text-success",
  info: "bg-info-tint text-info",
  warn: "bg-wait-tint text-warning",
  fail: "bg-fail-tint text-destructive",
  idle: "bg-muted text-muted-foreground",
};

export const TONE_DOT: Record<Tone, string> = {
  ok: "bg-ok-mark",
  info: "bg-info",
  warn: "bg-wait-mark",
  fail: "bg-fail-mark",
  idle: "bg-idle-mark",
};

const TONE_BANNER: Record<Tone, string> = {
  ok: "border-success/30 bg-ok-tint text-success",
  info: "border-info/30 bg-info-tint text-info",
  warn: "border-warning/30 bg-wait-tint text-warning",
  fail: "border-destructive/30 bg-fail-tint text-destructive",
  idle: "border-surface-border bg-inset text-muted-foreground",
};

export const BTN_INLINE = cx(
  "sp-press sp-touch-hit inline-flex h-6 shrink-0 items-center gap-1 rounded-control bg-surface px-2 pointer-coarse:h-7 pointer-coarse:px-2.5",
  "text-micro font-medium text-muted-foreground shadow-hairline",
  "hover:bg-surface-hover hover:text-foreground",
);
export const BTN_SUBTLE = cx(
  "sp-press sp-touch-hit inline-flex h-7 shrink-0 items-center gap-1 rounded-control bg-surface px-2.5 pointer-coarse:h-8",
  "text-caption font-medium text-muted-foreground shadow-hairline",
  "hover:bg-surface-hover hover:text-foreground",
);
export const BTN_PRIMARY = cx(
  "sp-press sp-touch-hit inline-flex h-8 shrink-0 items-center justify-center gap-1.5 rounded-control bg-primary px-3 pointer-coarse:h-9",
  "text-caption font-semibold text-primary-foreground shadow-btn",
  "hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45",
);
export const BTN_ICON = cx(
  "sp-press sp-touch-hit grid size-7 shrink-0 place-items-center rounded-control text-muted-foreground pointer-coarse:size-8",
  "hover:bg-surface-hover hover:text-foreground",
);
export const BTN_DANGER = cx(
  "sp-touch-hit inline-flex h-7 shrink-0 items-center gap-1 rounded-control bg-fail-tint px-2.5 pointer-coarse:h-8",
  "text-caption font-medium text-destructive transition-opacity hover:opacity-90",
  "disabled:opacity-50",
);
export const FIELD_INPUT = cx(
  "min-w-0 rounded-control bg-surface px-2.5 text-label text-foreground",
  "shadow-inset-field ring-1 ring-inset ring-line placeholder:text-faint-foreground",
  "focus:ring-ring focus:outline-none",
);
export const LINK_MUTED = "rounded-chip text-faint-foreground hover:text-foreground hover:underline";
export const CAPS_LABEL =
  "text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground";
export const INSET_BOX = "rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5";
export const CHIP_MUTED =
  "inline-flex items-center gap-1 rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground";
export const TH_CLS =
  "px-3 py-2 text-left text-micro font-medium uppercase tracking-[0.06em] text-faint-foreground";
export const TD_CLS = "px-3 py-2 text-caption text-foreground";

export const CloseBtn = (p: {
  onClick: () => void;
  label: string;
  title?: string;
  size?: number;
  className?: string;
}) => (
  <button
    type="button"
    onClick={p.onClick}
    aria-label={p.label}
    title={p.title ?? p.label}
    className={cx(BTN_ICON, FOCUS_RING, p.className)}
  >
    <X size={p.size ?? 15} />
  </button>
);

export const ToneChip = (p: { tone: Tone; children: ReactNode; title?: string; className?: string }) => (
  <span
    title={p.title}
    className={cx(
      "inline-flex shrink-0 items-center gap-1 whitespace-nowrap rounded-chip px-1.5 py-px text-micro font-medium",
      TONE_CHIP[p.tone],
      p.className,
    )}
  >
    {p.children}
  </span>
);

export const NoticeBanner = (p: {
  tone?: Tone;
  align?: "center" | "start";
  icon?: ReactNode;
  children: ReactNode;
  className?: string;
  role?: "alert" | "status" | "note";
}) => {
  const align = p.align ?? "center";
  return (
    <div
      role={p.role}
      className={cx(
        "flex gap-2 rounded-control border px-3 py-2 text-caption",
        align === "start" ? "items-start" : "items-center",
        TONE_BANNER[p.tone ?? "fail"],
        p.className,
      )}
    >
      {p.icon && (
        <span
          className={cx(
            "inline-flex shrink-0 items-center justify-center",
            align === "start" && "h-[1.25em]",
          )}
        >
          {p.icon}
        </span>
      )}
      <div className="min-w-0 flex-1">{p.children}</div>
    </div>
  );
};

export const PageShell = (p: {
  title: ReactNode;
  repeatsNav?: boolean;
  hideHeader?: boolean;
  leading?: ReactNode;
  actions?: ReactNode;
  children: ReactNode;
  scroll?: "auto" | "none";
  bodyClassName?: string;
}) => {
  const scrollWithHeaderMobile =
    p.scroll !== "none" && !p.hideHeader && !/\boverflow-hidden\b/.test(p.bodyClassName ?? "");
  return (
    <main
      className={cx(
        "flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas",
        scrollWithHeaderMobile && "max-md:overflow-y-auto",
      )}
    >
      {p.hideHeader ? (
        <div className="sr-only">
          {typeof p.title === "string" ? <h1>{p.title}</h1> : p.title}
        </div>
      ) : (
        <PageHeader title={p.title} repeatsNav={p.repeatsNav ?? true} leading={p.leading}>
          {p.actions}
        </PageHeader>
      )}
      <div
        className={cx(
          "flex-1",
          scrollWithHeaderMobile
            ? "md:min-h-0 md:overflow-y-auto"
            : cx("min-h-0", p.scroll === "none" ? "overflow-hidden" : "overflow-y-auto"),
          p.bodyClassName,
        )}
      >
        {p.children}
      </div>
    </main>
  );
};

export const Field = (p: { label: string; value: ReactNode; mono?: boolean; className?: string }) => (
  <div className={cx("min-w-0", p.className)}>
    <dt className="text-micro font-medium text-faint-foreground">{p.label}</dt>
    <dd className={cx("mt-0.5 break-words text-caption text-foreground", p.mono && "font-mono text-micro")}>
      {p.value}
    </dd>
  </div>
);

export const FoldSection = (p: {
  title: ReactNode;
  count?: number;
  icon?: ReactNode;
  trailing?: ReactNode;
  defaultOpen?: boolean;
  boxed?: boolean;
  onToggle?: (open: boolean) => void;
  children: ReactNode;
  className?: string;
}) => (
  <details
    open={p.defaultOpen}
    onToggle={p.onToggle ? (e) => p.onToggle?.(e.currentTarget.open) : undefined}
    className={cx("group min-w-0", p.className)}
  >
    <summary
      className={cx(
        "flex cursor-pointer list-none items-center gap-1.5 select-none [&::-webkit-details-marker]:hidden",
        p.boxed ? cx(CAPS_LABEL, "gap-1 hover:text-muted-foreground") : "text-micro font-medium text-muted-foreground hover:text-foreground",
        FOCUS_RING,
      )}
    >
      <ChevronRight size={12} className="shrink-0 transition-transform group-open:rotate-90" />
      {p.icon}
      <span className="min-w-0 truncate">{p.title}</span>
      {p.count !== undefined && <span className="tnum text-faint-foreground">({p.count})</span>}
      {p.trailing && <span className="ml-auto">{p.trailing}</span>}
    </summary>
    <div className={p.boxed ? "mt-1.5 rounded-md border border-surface-border bg-page-canvas/60 px-3 py-2" : "mt-2"}>
      {p.children}
    </div>
  </details>
);

export const ShowMoreButton = (p: {
  locale: Locale;
  expanded: boolean;
  total: number;
  hidden: number;
  onToggle: () => void;
  className?: string;
}) => (
  <button
    type="button"
    aria-expanded={p.expanded}
    onClick={p.onToggle}
    className={cx(
      "sp-touch-hit inline-flex min-h-7 items-center gap-1 text-caption font-medium text-muted-foreground pointer-coarse:min-h-8",
      "transition-colors hover:text-foreground",
      FOCUS_RING,
      p.className,
    )}
  >
    {p.expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
    {p.expanded
      ? tr(p.locale, "收起", "Show fewer")
      : tr(p.locale, `显示全部 ${p.total} 条（另有 ${p.hidden} 条）`, `Show all ${p.total} (${p.hidden} more)`)}
  </button>
);

export const StatTile = (p: {
  icon?: ReactNode;
  label: ReactNode;
  value: ReactNode;
  unit?: ReactNode;
  sub?: ReactNode;
  className?: string;
}) => (
  <Card className={cx("flex min-w-0 flex-col gap-1.5 px-4 py-3", p.className)}>
    <div className="flex min-w-0 items-center gap-1.5 text-micro font-medium uppercase tracking-[0.06em] text-faint-foreground">
      {p.icon && <span className="shrink-0">{p.icon}</span>}
      <span className="truncate">{p.label}</span>
    </div>
    <div className="flex min-w-0 items-baseline gap-1.5">
      <span className="tnum truncate text-[1.4rem] font-semibold leading-tight text-foreground">
        {p.value}
      </span>
      {p.unit && <span className="tnum shrink-0 text-caption text-muted-foreground">{p.unit}</span>}
    </div>
    {p.sub && <div className="flex min-w-0 flex-col gap-1 text-caption text-muted-foreground">{p.sub}</div>}
  </Card>
);

export function FilterChips<T extends string | number | null>(p: {
  label: string;
  value: T;
  onChange: (next: T) => void;
  options: ReadonlyArray<{ id: T; label: ReactNode; title?: string }>;
  className?: string;
  itemClassName?: string;
}) {
  return (
    <div role="radiogroup" aria-label={p.label} className={cx("flex min-w-0 flex-wrap items-center gap-1.5", p.className)}>
      {p.options.map((o) => (
        <button
          key={String(o.id)}
          type="button"
          role="radio"
          aria-checked={p.value === o.id}
          title={o.title}
          onClick={() => p.onChange(o.id)}
          className={cx(chip(p.value === o.id), p.itemClassName, FOCUS_RING)}
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}

export const SelectFilter = (p: {
  label: string;
  ariaLabel?: string;
  value: string;
  onChange: (value: string) => void;
  options: ReadonlyArray<{ value: string; label: string }>;
  className?: string;
}) => (
  <label className={cx("flex items-center gap-1.5 text-caption text-muted-foreground", p.className)}>
    <span>{p.label}</span>
    <select
      aria-label={p.ariaLabel ?? p.label}
      value={p.value}
      onChange={(e) => p.onChange(e.target.value)}
      className={cx(
        "min-h-8 rounded border border-surface-border bg-surface px-2 py-1 text-caption text-foreground pointer-coarse:min-h-9",
        FOCUS_RING,
      )}
    >
      {p.options.map((opt) => (
        <option key={opt.value} value={opt.value}>
          {opt.label}
        </option>
      ))}
    </select>
  </label>
);

export const JumpToLatestButton = (p: { onClick: () => void; icon?: ReactNode; label: string }) => (
  <button
    type="button"
    onClick={p.onClick}
    className={cx(
      "absolute bottom-4 left-1/2 inline-flex h-7 -translate-x-1/2 items-center gap-1.5",
      "rounded-md border border-border-strong bg-surface-raised px-2.5 text-caption",
      "font-medium text-foreground shadow-[var(--floating-shadow)] hover:bg-surface-selected",
    )}
  >
    {p.icon}
    {p.label}
  </button>
);

export const ProgressBar = (p: {
  pct: number | null;
  fillClass: string;
  trackClass?: string;
  peak?: number | null;
}) => (
  <div
    className={cx("relative w-full overflow-hidden rounded-full", p.trackClass ?? "h-1 bg-surface")}
    aria-hidden="true"
  >
    <div
      className={cx("h-full rounded-full transition-[width] duration-300", p.fillClass)}
      style={{ width: `${Math.max(0, Math.min(100, p.pct ?? 0))}%` }}
    />
    {p.peak != null && (
      <div
        className="absolute inset-y-0 w-0.5 rounded-full bg-foreground/45"
        style={{ left: `calc(${Math.max(0, Math.min(100, p.peak))}% - 1px)` }}
      />
    )}
  </div>
);

const STATE_TONE: Record<
  SessionState,
  { dot: string; badge: string; pulse?: boolean; zh: string; en: string }
> = {
  working: { dot: "bg-success", badge: STATUS_RING.ok, pulse: true, zh: "运行中", en: "Working" },
  waiting: { dot: "bg-info", badge: "bg-info-tint text-info ring-info/25", zh: "等待中", en: "Waiting" },
  blocked: { dot: "bg-warning", badge: STATUS_RING.warn, zh: "受阻", en: "Blocked" },
  completed: { dot: "bg-muted-foreground", badge: "bg-muted text-muted-foreground ring-surface-border", zh: "已完成", en: "Completed" },
  unknown: { dot: "bg-faint-foreground", badge: "bg-muted text-faint-foreground ring-surface-border", zh: "未知", en: "Unknown" },
};

export function StateDot(p: { state: SessionState; size?: "sm" | "md"; pulse?: boolean }) {
  const tone = STATE_TONE[p.state];
  return (
    <span
      aria-hidden="true"
      className={cx(
        "inline-block shrink-0 rounded-full",
        p.size === "sm" ? "size-1.5" : "size-2",
        tone.dot,
        (p.pulse ?? tone.pulse) && "animate-spawn-pulse",
      )}
    />
  );
}

export function StateBadge(p: { state: SessionState; size?: "sm" | "md"; pulse?: boolean }) {
  const { locale } = useLocale();
  const tone = STATE_TONE[p.state];
  return (
    <span
      className={cx(
        "inline-flex shrink-0 items-center rounded-md font-medium ring-1 ring-inset",
        p.size === "md" ? "h-7 gap-2 px-2.5 text-label" : "h-5 gap-1.5 px-1.5 text-caption",
        tone.badge,
      )}
    >
      <StateDot state={p.state} size={p.size === "md" ? "md" : "sm"} pulse={p.pulse} />
      {tr(locale, tone.zh, tone.en)}
    </span>
  );
}
