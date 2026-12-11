import {
  ChevronDown,
  ChevronRight,
  CircleDollarSign,
  Boxes,
  Cpu,
  Gauge,
  House,
  KeyRound,
  Layers,
  LogOut,
  Menu,
  MessageSquareText,
  Monitor,
  Moon,
  Orbit,
  PanelLeftClose,
  PanelLeftOpen,
  Rows3,
  SquareTerminal,
  Sun,
  Target,
  WifiOff,
  X,
} from "lucide-react";
import { memo, useEffect, useRef, useState } from "react";
import type { ReactNode } from "react";

import { LOCALE_CHOICES, navLabel, tr, type Locale } from "../i18n";
import {
  DIAGNOSTIC_VIEWS,
  PRIMARY_VIEWS,
  SECONDARY_VIEWS,
  shouldExpandDiagnostics,
  type NavView,
} from "../navigation";
import { prefetchIntent, type PrefetchTarget } from "../routePrefetch";
import type { TransportHealth } from "../stream";
import type { ThemeChoice } from "../theme";
import { THEME_CHOICES, THEME_EVENT, THEME_KEY, useTheme } from "../theme";
import { browserStorage, readStoredText } from "../browserStorage";
import { PaletteButton } from "./CommandPalette";
import { useStoredChoice } from "./ViewToggle";
import { sseUp } from "../linkHealth";
import { FOCUS_RING_INSET, cx, useLinkHealth, useLocale } from "./ui";

export interface HumanCount {
  count: number | null;
  /** Why /api/home could not be read, when it could not. */
  error: string | null;
}

interface SidebarProps {
  view: NavView;
  /** The live stream's health (stream.ts): the only judge of whether the
   * server is out of reach. One board's failed read is that board's to say
   * (issue #622), never the sidebar's. */
  transport: TransportHealth;
  /** What requires human decision on Home (never raw alert noise). */
  attention: HumanCount;
  onNavigate: (view: NavView) => void;
  onOpenMaster?: () => void;
  onOpenDevices?: () => void;
  deviceLabel?: string | null;
  onSignOut?: () => void;
}

function Brand({ compact = false }: { compact?: boolean }) {
  return (
    <div className="flex items-center gap-2.5">
      <span className="grid size-7 shrink-0 place-items-center rounded-md border border-border-strong bg-surface text-foreground">
        <Orbit size={15} strokeWidth={2} />
      </span>
      {!compact && (
        <span className="text-body font-semibold tracking-tight text-foreground">
          Spawn
        </span>
      )}
    </div>
  );
}

function navIcon(id: NavView): ReactNode {
  switch (id) {
    case "fleet":
      return <House size={15} />;
    case "missions":
      return <Target size={15} />;
    case "agents":
      return <SquareTerminal size={15} />;
    case "features":
      return <Boxes size={15} />;
    case "cost":
      return <CircleDollarSign size={15} />;
    case "hardware":
      return <Cpu size={15} />;
    case "scorecard":
      return <Gauge size={15} />;
    case "grading":
      return <Layers size={15} />;
    case "sessions":
      return <Rows3 size={15} />;
    case "show":
      return null;
  }
}

function NavSectionLabel({ label }: { label: string }) {
  return (
    <div className="px-2.5 pt-3 pb-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
      {label}
    </div>
  );
}

/** Only an outage is worth a line: the live stream is down and backing off,
 * past the disconnect grace (linkHealth.ts). */
function OfflineNote({ transport, compact = false }: { transport: TransportHealth; compact?: boolean }) {
  const { locale } = useLocale();
  const { sseState } = useLinkHealth();
  if (transport.kind !== "backoff_reconnecting" || sseUp(sseState)) return null;
  const error =
    transport.reason ?? tr(locale, `第 ${transport.attempt} 次重连`, `reconnect attempt ${transport.attempt}`);
  const label = tr(locale, "无法连接服务端", "Server unreachable");
  return (
    <span
      role="status"
      title={`${label}: ${error}`}
      className={cx(
        "inline-flex min-w-0 items-center gap-1.5 text-micro font-medium text-destructive",
        compact && "justify-center",
      )}
    >
      <WifiOff size={12} className="shrink-0" aria-hidden="true" />
      {compact ? <span className="sr-only">{label}</span> : <span className="truncate">{label}</span>}
    </span>
  );
}

function SideTabList({
  view,
  locale,
  compact = false,
  attention,
  onNavigate,
  diagnosticsOpen,
  onToggleDiagnostics,
}: {
  view: NavView;
  locale: Locale;
  compact?: boolean;
  attention: HumanCount;
  onNavigate: (view: NavView) => void;
  diagnosticsOpen: boolean;
  onToggleDiagnostics: () => void;
}) {
  const item = (id: NavView) => (
    <NavItem
      key={id}
      active={view === id}
      onClick={() => onNavigate(id)}
      onPrefetch={() => prefetchIntent(id)}
      icon={navIcon(id)}
      label={compact && id === "fleet" ? compactHomeLabel(attention, locale) : navLabel(id, locale)}
      compact={compact}
      trailing={!compact && id === "fleet" ? <AttentionCount {...attention} /> : undefined}
      compactBadge={compact && id === "fleet" ? <AttentionCount {...attention} badgeOnly /> : undefined}
    />
  );
  const divider = <div aria-hidden="true" className="my-2 border-t border-sidebar-border/80" />;

  return (
    <nav aria-label={tr(locale, "主导航", "Sections")} className="px-2 pt-2 pb-2">
      {!compact && <NavSectionLabel label={tr(locale, "核心", "Core")} />}
      <div className="space-y-px">{PRIMARY_VIEWS.map(item)}</div>

      {compact ? divider : <NavSectionLabel label={tr(locale, "资源与费用", "Resources & Spend")} />}
      <div className="space-y-px">{SECONDARY_VIEWS.map(item)}</div>

      {divider}
      <button
        type="button"
        onClick={onToggleDiagnostics}
        aria-expanded={diagnosticsOpen}
        title={compact ? tr(locale, "诊断", "Diagnostics") : undefined}
        aria-label={compact ? tr(locale, "诊断", "Diagnostics") : undefined}
        className={cx(
          compact
            ? "flex h-9 w-full items-center justify-center rounded-control text-faint-foreground hover:bg-surface-hover hover:text-foreground"
            : "flex w-full items-center gap-1.5 rounded-control px-2.5 py-1.5 text-left text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground hover:bg-surface-hover hover:text-foreground",
          FOCUS_RING_INSET,
        )}
      >
        {diagnosticsOpen ? (
          <ChevronDown size={compact ? 14 : 12} className="shrink-0" aria-hidden="true" />
        ) : (
          <ChevronRight size={compact ? 14 : 12} className="shrink-0" aria-hidden="true" />
        )}
        {!compact && <span className="truncate">{tr(locale, "诊断", "Diagnostics")}</span>}
      </button>
      {diagnosticsOpen && <div className="mt-1 space-y-px">{DIAGNOSTIC_VIEWS.map(item)}</div>}

      {divider}
      <div className="space-y-px">{item("sessions")}</div>
    </nav>
  );
}

function compactHomeLabel(attention: HumanCount, locale: Locale): string {
  const base = navLabel("fleet", locale);
  if (attention.count !== null && attention.count > 0) {
    return tr(locale, `${base}（${attention.count} 项待处理）`, `${base} (${attention.count} pending)`);
  }
  if (attention.count === null && attention.error) return `${base} (/api/home: ${attention.error})`;
  return base;
}

function useDiagnosticsToggle(view: NavView) {
  const [diagnosticsStored, setDiagnosticsStored] = useStoredChoice(
    "spawn.sidebar.diagnostics",
    ["open", "closed"] as const,
    "closed",
  );
  const [override, setOverride] = useState<{ view: NavView; state: "open" | "closed" } | null>(null);
  const manualOverride = override?.view === view ? override.state : null;
  const diagnosticsOpen = shouldExpandDiagnostics(diagnosticsStored, view, manualOverride);
  const toggleDiagnostics = () => {
    const next = diagnosticsOpen ? "closed" : "open";
    setDiagnosticsStored(next);
    setOverride({ view, state: next });
  };
  return { diagnosticsOpen, toggleDiagnostics };
}

/** A pointer over, a press on, or focus on what opens `target` warms it:
 * its chunk and its first read (routePrefetch.ts), so the click paints at
 * once. */
function intentProps(target: PrefetchTarget) {
  const warm = () => prefetchIntent(target);
  return { onPointerEnter: warm, onPointerDown: warm, onFocus: warm };
}

function DevicesButton({
  onOpenDevices,
  deviceLabel,
  compact = false,
}: {
  onOpenDevices: () => void;
  deviceLabel: string | null;
  compact?: boolean;
}) {
  const { locale } = useLocale();
  const label = deviceLabel
    ? tr(locale, `设备：${deviceLabel}`, `Device: ${deviceLabel}`)
    : tr(locale, "设备与访问", "Devices & access");
  return (
    <button
      type="button"
      onClick={onOpenDevices}
      {...intentProps("devices")}
      title={label}
      aria-label={compact ? label : undefined}
      className={cx(
        compact
          ? "grid size-7 place-items-center rounded-control text-muted-foreground hover:bg-surface-hover hover:text-foreground"
          : "flex h-7 w-full items-center gap-1.5 rounded-control px-1.5 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-9",
        FOCUS_RING_INSET,
      )}
    >
      <KeyRound size={compact ? 13 : 12} strokeWidth={2} className="shrink-0" aria-hidden="true" />
      {!compact && (
        <>
          <span className="min-w-0 flex-1 truncate text-left">{label}</span>
          <ChevronRight size={12} className="shrink-0 opacity-60" aria-hidden="true" />
        </>
      )}
    </button>
  );
}

export const Sidebar = memo(function Sidebar({
  view,
  transport,
  attention,
  onNavigate,
  onOpenMaster,
  onOpenDevices,
  deviceLabel = null,
  onSignOut,
}: SidebarProps) {
  const { locale } = useLocale();
  const [railMode, setRailMode] = useStoredChoice(
    "spawn.sidebar.collapsed",
    ["expanded", "collapsed"] as const,
    "expanded",
  );
  const compact = railMode === "collapsed";
  const { diagnosticsOpen, toggleDiagnostics } = useDiagnosticsToggle(view);

  return (
    <aside
      className={cx(
        "hidden shrink-0 flex-col border-r border-sidebar-border bg-sidebar transition-[width] duration-150 md:flex",
        compact ? "w-14" : "w-56 lg:w-60",
      )}
    >
      <div
        className={cx(
          "flex h-12 shrink-0 items-center border-b border-sidebar-border/60",
          compact ? "justify-center px-2" : "justify-between px-3.5",
        )}
      >
        <Brand compact={compact} />
        <button
          type="button"
          onClick={() => setRailMode(compact ? "expanded" : "collapsed")}
          title={compact ? tr(locale, "展开侧栏", "Expand sidebar") : tr(locale, "收起侧栏", "Collapse sidebar")}
          aria-label={compact ? tr(locale, "展开侧栏", "Expand sidebar") : tr(locale, "收起侧栏", "Collapse sidebar")}
          className={cx(
            "grid size-7 shrink-0 place-items-center rounded-control text-faint-foreground hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING_INSET,
          )}
        >
          {compact ? <PanelLeftOpen size={14} /> : <PanelLeftClose size={14} />}
        </button>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
        {onOpenMaster && (
          <div className={cx("shrink-0 px-2 pt-2.5", compact && "flex justify-center")}>
            <button
              type="button"
              onClick={onOpenMaster}
              {...intentProps("master")}
              title={tr(locale, "发消息给主控", "Message Master")}
              aria-label={tr(locale, "发消息给主控", "Message Master")}
              className={cx(
                "inline-flex items-center justify-center gap-2 rounded-control bg-primary font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 pointer-coarse:min-h-10",
                compact ? "size-9" : "h-9 w-full px-3 text-label",
                FOCUS_RING_INSET,
              )}
            >
              <MessageSquareText size={15} strokeWidth={2} aria-hidden="true" />
              {!compact && <span className="truncate">{tr(locale, "发消息给主控", "Message Master")}</span>}
            </button>
          </div>
        )}
        <SideTabList
          view={view}
          locale={locale}
          compact={compact}
          attention={attention}
          onNavigate={onNavigate}
          diagnosticsOpen={diagnosticsOpen}
          onToggleDiagnostics={toggleDiagnostics}
        />
      </div>

      <div
        className={cx(
          "shrink-0 border-t border-sidebar-border py-2 text-micro text-faint-foreground",
          compact ? "flex flex-col items-center gap-1.5 px-2.5" : "space-y-1.5 px-3",
        )}
      >
        {compact ? (
          <>
            <OfflineNote transport={transport} compact />
            {onOpenDevices && <DevicesButton onOpenDevices={onOpenDevices} deviceLabel={deviceLabel} compact />}
            <PaletteButton />
            <LocaleSwitch compact />
            <ThemeSwitch compact />
            {onSignOut && <SignOutButton onSignOut={onSignOut} compact iconOnly />}
          </>
        ) : (
          <>
            <OfflineNote transport={transport} />
            {onOpenDevices && <DevicesButton onOpenDevices={onOpenDevices} deviceLabel={deviceLabel} />}
            <div className="flex items-center gap-1.5">
              <LocaleSwitch />
              <div className="ml-auto flex items-center gap-1.5">
                <PaletteButton />
                {onSignOut && <SignOutButton onSignOut={onSignOut} compact />}
                <ThemeSwitch />
              </div>
            </div>
          </>
        )}
      </div>
    </aside>
  );
});

function NavItem({
  active,
  onClick,
  onPrefetch,
  icon,
  label,
  compact = false,
  trailing,
  compactBadge,
}: {
  active: boolean;
  onClick: () => void;
  onPrefetch?: () => void;
  icon: ReactNode;
  label: string;
  compact?: boolean;
  trailing?: ReactNode;
  compactBadge?: ReactNode;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      onPointerEnter={onPrefetch}
      onPointerDown={onPrefetch}
      onFocus={onPrefetch}
      aria-current={active ? "page" : undefined}
      title={compact ? label : undefined}
      aria-label={compact ? label : undefined}
      className={cx(
        "relative flex h-8 w-full items-center rounded-control text-left text-label transition-colors pointer-coarse:h-11",
        compact ? "justify-center px-0" : "gap-2.5 px-2.5",
        FOCUS_RING_INSET,
        active
          ? "bg-surface-selected font-semibold text-foreground"
          : "font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
      )}
    >
      <span className={active ? "text-foreground" : "text-faint-foreground"}>
        {icon}
      </span>
      {compact && compactBadge && (
        <span className="pointer-events-none absolute top-0.5 right-0.5">{compactBadge}</span>
      )}
      {!compact && <span className="min-w-0 truncate">{label}</span>}
      {!compact && trailing && <span className="ml-auto shrink-0">{trailing}</span>}
    </button>
  );
}

/** Genuine actionable human item badge on Home (never noisy alert counts). */
function AttentionCount({
  count,
  error,
  badgeOnly = false,
}: HumanCount & { badgeOnly?: boolean }) {
  const { locale } = useLocale();
  if (count === null) {
    if (!error) return null;
    return (
      <span
        title={`/api/home: ${error}`}
        className={cx(
          "tnum font-medium text-faint-foreground",
          badgeOnly
            ? "inline-flex h-3.5 min-w-3.5 items-center justify-center rounded-full bg-muted px-1 text-[10px] leading-none ring-1 ring-sidebar"
            : "rounded bg-muted px-1.5 py-px text-micro",
        )}
      >
        ?
      </span>
    );
  }
  if (count <= 0) return null;
  return (
    <span
      data-testid="home-act-count"
      title={tr(
        locale,
        `${count} 项待处理`,
        `${count} pending action${count === 1 ? "" : "s"}`,
      )}
      className={cx(
        "tnum font-medium text-warning",
        badgeOnly
          ? "inline-flex h-3.5 min-w-3.5 items-center justify-center rounded-full bg-wait-tint px-1 text-[10px] leading-none font-semibold ring-1 ring-sidebar"
          : "rounded bg-wait-tint px-1.5 py-px text-micro",
      )}
    >
      {badgeOnly && count > 99 ? "99+" : count}
    </span>
  );
}

const DRAWER_FOCUSABLE_SELECTOR =
  'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

/** Below `md`: a one-line header (drawer, page title, Master) and a
 * slide-over drawer holding the navigation and the page's preferences. */
export const MobileNav = memo(function MobileNav({
  view,
  transport,
  attention,
  onNavigate,
  onOpenMaster,
  onOpenDevices,
  deviceLabel = null,
  onSignOut,
}: SidebarProps) {
  const { locale } = useLocale();
  const [drawerOpen, setDrawerOpen] = useState(false);
  const { diagnosticsOpen, toggleDiagnostics } = useDiagnosticsToggle(view);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const drawerRef = useRef<HTMLElement>(null);
  const closeBtnRef = useRef<HTMLButtonElement>(null);
  const wasOpenRef = useRef(false);

  useEffect(() => {
    if (!drawerOpen) {
      if (wasOpenRef.current) {
        wasOpenRef.current = false;
        triggerRef.current?.focus();
      }
      return;
    }
    wasOpenRef.current = true;
    const target = closeBtnRef.current ?? drawerRef.current;
    target?.focus();

    const onKey = (event: globalThis.KeyboardEvent) => {
      if (event.key === "Escape") {
        setDrawerOpen(false);
        return;
      }
      if (event.key !== "Tab" || !drawerRef.current) return;
      const focusables = Array.from(
        drawerRef.current.querySelectorAll<HTMLElement>(DRAWER_FOCUSABLE_SELECTOR),
      ).filter((el) => el.offsetParent !== null || el === document.activeElement);
      if (focusables.length === 0) {
        event.preventDefault();
        drawerRef.current.focus();
        return;
      }
      const first = focusables[0];
      const last = focusables[focusables.length - 1];
      const active = document.activeElement as HTMLElement | null;
      if (!active || !drawerRef.current.contains(active)) {
        event.preventDefault();
        (event.shiftKey ? last : first).focus();
      } else if (event.shiftKey && active === first) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && active === last) {
        event.preventDefault();
        first.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [drawerOpen]);

  const navigate = (next: NavView) => {
    onNavigate(next);
    setDrawerOpen(false);
  };

  return (
    <>
      <header className="flex h-12 shrink-0 items-center gap-2 border-b border-sidebar-border bg-sidebar px-3 md:hidden">
        <button
          ref={triggerRef}
          type="button"
          onClick={() => setDrawerOpen(true)}
          aria-expanded={drawerOpen}
          aria-label={tr(locale, "打开侧边导航", "Open side navigation")}
          className={cx(
            "relative inline-flex size-9 shrink-0 items-center justify-center rounded-control text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:size-10",
            FOCUS_RING_INSET,
          )}
        >
          <Menu size={18} />
          <span className="pointer-events-none absolute top-0.5 right-0.5">
            <AttentionCount {...attention} badgeOnly />
          </span>
        </button>
        <span className="min-w-0 flex-1 truncate text-body font-semibold text-foreground">
          {navLabel(view, locale)}
        </span>
        <OfflineNote transport={transport} compact />
        {onOpenMaster && (
          <button
            type="button"
            onClick={onOpenMaster}
            {...intentProps("master")}
            title={tr(locale, "发消息给主控", "Message Master")}
            aria-label={tr(locale, "发消息给主控", "Message Master")}
            className={cx(
              "inline-flex h-8 shrink-0 items-center gap-1 rounded-control bg-primary px-2.5 text-caption font-semibold text-primary-foreground shadow-btn hover:opacity-90 pointer-coarse:h-9",
              FOCUS_RING_INSET,
            )}
          >
            <MessageSquareText size={13} aria-hidden="true" />
            <span>{tr(locale, "主控", "Master")}</span>
          </button>
        )}
      </header>

      {drawerOpen && (
        <div className="fixed inset-0 z-50 flex md:hidden">
          <div
            aria-hidden="true"
            onClick={() => setDrawerOpen(false)}
            className="animate-fade-in absolute inset-0 bg-black/55 backdrop-blur-[2px]"
          />
          <aside
            ref={drawerRef}
            tabIndex={-1}
            role="dialog"
            aria-modal="true"
            aria-label={tr(locale, "侧边导航栏", "Side navigation")}
            className="relative flex h-full w-72 max-w-[85vw] flex-col border-r border-sidebar-border bg-sidebar shadow-[var(--floating-shadow)] focus:outline-none"
          >
            <div className="flex h-12 shrink-0 items-center justify-between border-b border-sidebar-border px-3.5">
              <Brand />
              <button
                ref={closeBtnRef}
                type="button"
                onClick={() => setDrawerOpen(false)}
                aria-label={tr(locale, "关闭侧边导航", "Close navigation")}
                className={cx(
                  "grid size-8 place-items-center rounded-control text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                  FOCUS_RING_INSET,
                )}
              >
                <X size={16} />
              </button>
            </div>

            <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
              <SideTabList
                view={view}
                locale={locale}
                attention={attention}
                onNavigate={navigate}
                diagnosticsOpen={diagnosticsOpen}
                onToggleDiagnostics={toggleDiagnostics}
              />
            </div>

            <div className="shrink-0 space-y-2 border-t border-sidebar-border px-3 py-2.5">
              <OfflineNote transport={transport} />
              {onOpenDevices && (
                <DevicesButton
                  onOpenDevices={() => {
                    setDrawerOpen(false);
                    onOpenDevices();
                  }}
                  deviceLabel={deviceLabel}
                />
              )}
              <div className="flex items-center gap-1.5">
                <LocaleSwitch />
                <div className="ml-auto flex items-center gap-1.5">
                  <PaletteButton />
                  {onSignOut && <SignOutButton onSignOut={onSignOut} compact />}
                  <ThemeSwitch />
                </div>
              </div>
            </div>
          </aside>
        </div>
      )}
    </>
  );
});

/** 1-click Chinese / English switcher using contrast-checked surface tokens. */
export function LocaleSwitch({ compact = false }: { compact?: boolean }) {
  const { locale, setLocale } = useLocale();
  return (
    <span
      role="radiogroup"
      aria-label={tr(locale, "界面语言", "Language")}
      className={cx(
        "inline-flex shrink-0 items-center gap-px rounded-md bg-inset p-px ring-1 ring-surface-border",
        compact && "text-micro",
      )}
    >
      {LOCALE_CHOICES.map((option) => (
        <button
          key={option}
          type="button"
          role="radio"
          aria-checked={locale === option}
          onClick={() => setLocale(option)}
          title={option === "zh" ? "切换为中文" : "Switch to English"}
          className={cx(
            "inline-flex h-5 items-center justify-center rounded-[5px] px-1.5 text-micro font-medium transition-colors",
            FOCUS_RING_INSET,
            locale === option
              ? "bg-surface text-foreground shadow-hairline"
              : "text-muted-foreground hover:text-foreground",
          )}
        >
          {option === "zh" ? "中" : "EN"}
        </button>
      ))}
    </span>
  );
}

/** Two-step sign-out control so accidental taps next to ThemeSwitch never clear the stored token. */
function SignOutButton({
  onSignOut,
  compact = false,
  iconOnly = false,
}: {
  onSignOut: () => void;
  compact?: boolean;
  iconOnly?: boolean;
}) {
  const { locale } = useLocale();
  const [confirming, setConfirming] = useState(false);

  useEffect(() => {
    if (!confirming) return;
    const timer = window.setTimeout(() => setConfirming(false), 4_000);
    return () => window.clearTimeout(timer);
  }, [confirming]);

  return (
    <button
      type="button"
      onClick={() => {
        if (!confirming) {
          setConfirming(true);
          return;
        }
        setConfirming(false);
        onSignOut();
      }}
      onBlur={() => setConfirming(false)}
      onKeyDown={(event) => {
        if (event.key === "Escape") setConfirming(false);
      }}
      title={
        confirming
          ? tr(locale, "再次点击确认清除 Token 并退出", "Click again to clear token and sign out")
          : tr(locale, "退出登录 / 更换 Token", "Sign out / switch token")
      }
      aria-label={
        confirming ? tr(locale, "确认退出登录", "Confirm sign out") : tr(locale, "退出登录", "Sign out")
      }
      className={cx(
        "inline-flex shrink-0 items-center gap-1 rounded-control text-caption font-medium transition-colors",
        iconOnly ? "size-7 justify-center px-0" : compact ? "h-7 px-2 pointer-coarse:h-10" : "h-9 px-2 pointer-coarse:h-11",
        confirming
          ? "bg-fail-tint text-destructive"
          : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
        FOCUS_RING_INSET,
      )}
    >
      <LogOut size={iconOnly || compact ? 12 : 14} strokeWidth={2} aria-hidden="true" />
      {!iconOnly && <span>{confirming ? tr(locale, "确认", "Confirm") : tr(locale, "退出", "Exit")}</span>}
    </button>
  );
}

const THEME_ICON = { system: Monitor, light: Sun, dark: Moon } as const;
const THEME_LABELS: Record<ThemeChoice, Record<Locale, string>> = {
  system: { zh: "跟随系统", en: "system" },
  light: { zh: "浅色", en: "light" },
  dark: { zh: "深色", en: "dark" },
};

/** The page's theme: the system's, light or dark (src/theme.ts). */
export function ThemeSwitch({ compact = false }: { compact?: boolean }) {
  const { locale } = useLocale();
  const [choice, choose] = useStoredChoice<ThemeChoice>(THEME_KEY, THEME_CHOICES, "system");
  useTheme(choice);

  useEffect(() => {
    // A storage read error reads as nothing stored: no sync across sibling mounts.
    const sync = () => {
      const stored = readStoredText(browserStorage(), THEME_KEY);
      if (THEME_CHOICES.includes(stored as ThemeChoice) && stored !== choice) {
        choose(stored as ThemeChoice);
      }
    };
    window.addEventListener(THEME_EVENT, sync);
    return () => window.removeEventListener(THEME_EVENT, sync);
  }, [choice, choose]);

  const selectTheme = (option: ThemeChoice) => {
    choose(option);
    if (typeof window !== "undefined") window.dispatchEvent(new Event(THEME_EVENT));
  };

  if (compact) {
    const idx = THEME_CHOICES.indexOf(choice);
    const nextOption = THEME_CHOICES[(idx + 1) % THEME_CHOICES.length];
    const Icon = THEME_ICON[choice];
    const currentLabel = THEME_LABELS[choice][locale];
    const nextLabel = THEME_LABELS[nextOption][locale];
    return (
      <button
        type="button"
        onClick={() => selectTheme(nextOption)}
        title={tr(locale, `主题：${currentLabel}（点击切换为${nextLabel}）`, `Theme: ${currentLabel} (switch to ${nextLabel})`)}
        aria-label={tr(locale, `切换主题（当前：${currentLabel}）`, `Switch theme (current: ${currentLabel})`)}
        className={cx(
          "grid size-7 place-items-center rounded-control text-muted-foreground hover:bg-surface-hover hover:text-foreground",
          FOCUS_RING_INSET,
        )}
      >
        <Icon size={13} strokeWidth={2} />
      </button>
    );
  }

  return (
    <span
      role="radiogroup"
      aria-label={tr(locale, "主题模式", "Theme")}
      className="flex items-center gap-px rounded-md p-px ring-1 ring-surface-border"
    >
      {THEME_CHOICES.map((option) => {
        const Icon = THEME_ICON[option];
        const optionLabel = THEME_LABELS[option][locale];
        const tip = tr(locale, `主题：${optionLabel}`, `Theme: ${optionLabel}`);
        return (
          <button
            key={option}
            type="button"
            role="radio"
            aria-checked={choice === option}
            title={tip}
            aria-label={tip}
            onClick={() => selectTheme(option)}
            className={cx(
              "grid size-5 place-items-center rounded-[5px]",
              FOCUS_RING_INSET,
              choice === option
                ? "bg-surface-selected text-foreground"
                : "text-faint-foreground hover:text-muted-foreground",
            )}
          >
            <Icon size={12} strokeWidth={2} />
          </button>
        );
      })}
    </span>
  );
}
