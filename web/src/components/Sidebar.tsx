import {
  Bot,
  ChevronRight,
  Command,
  FolderKanban,
  House,
  KeyRound,
  Lock,
  LogOut,
  Menu,
  MessageSquareText,
  Monitor,
  Moon,
  PanelLeftClose,
  PanelLeftOpen,
  Radar,
  Settings,
  Sun,
  WifiOff,
  Workflow,
  X,
} from "lucide-react";
import { memo, useEffect, useRef, useState, type ReactNode } from "react";

import { LOCALE_CHOICES, navLabel, tr, type Locale } from "../i18n";
import { FIVE_ENTRIES, primaryEntryOf, type NavView, type PrimaryEntryId } from "../navigation";
import { prefetchIntent, type PrefetchTarget } from "../routePrefetch";
import type { TransportHealth } from "../stream";
import { THEME_CHOICES, THEME_EVENT, THEME_KEY, useTheme, type ThemeChoice } from "../theme";
import { browserStorage, readStoredText } from "../browserStorage";
import { useStoredChoice } from "./ViewToggle";
import { sseUp } from "../linkHealth";
import { BTN_ICON, BTN_PRIMARY, FOCUS_RING_INSET, cx, useLinkHealth, useLocale } from "./ui";

const PALETTE_OPEN_EVENT = "spawn:command-palette";
const isMacPlatform = () => typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);

function PaletteButton() {
  const { t } = useLocale();
  const keys = isMacPlatform() ? "⌘K" : "Ctrl+K";
  return (
    <button
      type="button"
      onClick={(e) => window.dispatchEvent(new CustomEvent(PALETTE_OPEN_EVENT, { detail: e.currentTarget }))}
      title={t(`命令面板（${keys}）`, `Command palette (${keys})`)}
      aria-label={t("命令面板", "Command palette")}
      className={cx(BTN_ICON, FOCUS_RING_INSET)}
    >
      <Command size={13} strokeWidth={2} aria-hidden="true" />
    </button>
  );
}

export interface HumanCount {
  count: number | null;
  error: string | null;
}

interface SidebarProps {
  view: NavView;
  transport: TransportHealth;
  attention: HumanCount;
  onNavigate: (view: NavView) => void;
  onOpenMaster?: () => void;
  onOpenDevices?: () => void;
  deviceLabel?: string | null;
  readOnly?: boolean;
  demoteMasterPrimary?: boolean;
  onSignOut?: () => void;
}

const ENTRY_ICONS: Record<PrimaryEntryId, ReactNode> = {
  home: <House size={15} />,
  projects: <FolderKanban size={15} />,
  agents: <Bot size={15} />,
  observe: <Radar size={15} />,
  settings: <Settings size={15} />,
};
const THEME_ICON = { system: Monitor, light: Sun, dark: Moon } as const;
const THEME_LABELS: Record<ThemeChoice, Record<Locale, string>> = {
  system: { zh: "跟随系统", en: "system" },
  light: { zh: "浅色", en: "light" },
  dark: { zh: "深色", en: "dark" },
};
const DRAWER_FOCUSABLE =
  'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

const intentProps = (target: PrefetchTarget) => {
  const warm = () => prefetchIntent(target);
  return { onPointerEnter: warm, onPointerDown: warm, onFocus: warm };
};

const Brand = ({ compact = false }: { compact?: boolean }) => (
  <div className="flex items-center gap-2.5">
    <span className="grid size-7 shrink-0 place-items-center overflow-hidden rounded-md">
      <svg viewBox="0 0 32 32" fill="none" className="size-full" aria-hidden="true">
        <rect width="32" height="32" rx="8" fill="#161a18" />
        <rect x=".75" y=".75" width="30.5" height="30.5" rx="7.25" stroke="#2d3532" strokeWidth="1.5" />
        <rect x="7" y="8" width="4.5" height="16" rx="1.25" fill="#79d29f" />
        <path d="M14.5 11.5h10.5M14.5 16h7.5M14.5 20.5h4.5" stroke="#eaece9" strokeWidth="2.4" strokeLinecap="round" />
      </svg>
    </span>
    {!compact && (
      <span className="flex items-baseline gap-1 text-body font-semibold tracking-tight text-foreground">
        <span>ThinkSeek</span>
        <span className="font-normal text-muted-foreground">/</span>
        <span className="font-medium text-muted-foreground">Spawn</span>
      </span>
    )}
  </div>
);

function OfflineNote({
  transport,
  compact = false,
}: {
  transport: TransportHealth;
  compact?: boolean;
}) {
  const { t } = useLocale();
  const { sseState } = useLinkHealth();
  if (transport.kind !== "backoff_reconnecting" || sseUp(sseState)) return null;
  const error =
    transport.reason ??
    t(`第 ${transport.attempt} 次重连`, `reconnect attempt ${transport.attempt}`);
  const label = t("无法连接服务端", "Server unreachable");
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
      <span className={compact ? "sr-only" : "truncate"}>{label}</span>
    </span>
  );
}

function compactHomeLabel(attention: HumanCount, locale: Locale): string {
  const base = navLabel("home", locale);
  if (attention.count !== null && attention.count > 0) {
    return tr(locale, `${base}（${attention.count} 项待处理）`, `${base} (${attention.count} pending)`);
  }
  return attention.count === null && attention.error
    ? `${base} (/api/home: ${attention.error})`
    : base;
}

function SideTabList(p: {
  view: NavView;
  compact?: boolean;
  attention: HumanCount;
  onNavigate: (view: NavView) => void;
}) {
  const { locale, t } = useLocale();
  const activeEntry = primaryEntryOf(p.view);
  // `#/automation` is grouped under Observe, but keeps a direct sidebar quick link
  // (and its own aria-current page marker) so the legacy #/automation hash stays
  // one click away and addressable in both desktop and mobile navigation.
  const onAutomation = p.view === "automation";
  const automationLabel = navLabel("automation", locale);
  return (
    <nav aria-label={t("主导航", "Sections")} className="px-2 pt-2.5 pb-2">
      <div className="space-y-0.5">
        {FIVE_ENTRIES.map((entry) => {
          const isHome = entry.id === "home";
          const active = activeEntry === entry.id && !onAutomation;
          const label = p.compact && isHome ? compactHomeLabel(p.attention, locale) : navLabel(entry.id, locale);
          return (
            <button
              key={entry.id}
              type="button"
              onClick={() => p.onNavigate(entry.defaultView)}
              {...intentProps(entry.defaultView)}
              aria-current={active ? "page" : undefined}
              title={p.compact ? label : undefined}
              aria-label={p.compact ? label : undefined}
              className={cx(
                "sp-touch-hit relative flex h-8 w-full items-center rounded-control text-left text-label transition-colors pointer-coarse:h-9",
                p.compact ? "justify-center px-0" : "gap-2.5 px-2.5",
                FOCUS_RING_INSET,
                active
                  ? "bg-surface-selected font-semibold text-foreground"
                  : "font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              )}
            >
              <span className={active ? "text-foreground" : "text-faint-foreground"}>
                {ENTRY_ICONS[entry.id]}
              </span>
              {p.compact && isHome && (
                <span className="pointer-events-none absolute top-0.5 right-0.5">
                  <AttentionCount {...p.attention} badgeOnly />
                </span>
              )}
              {!p.compact && <span className="min-w-0 truncate">{label}</span>}
              {!p.compact && isHome && activeEntry !== "home" && (
                <span className="ml-auto shrink-0">
                  <AttentionCount {...p.attention} />
                </span>
              )}
            </button>
          );
        })}
      </div>
      <div className="mt-1.5 border-t border-sidebar-border/50 pt-1.5">
        <button
          type="button"
          onClick={() => p.onNavigate("automation")}
          {...intentProps("automation")}
          aria-current={onAutomation ? "page" : undefined}
          title={p.compact ? automationLabel : undefined}
          aria-label={p.compact ? automationLabel : undefined}
          className={cx(
            "sp-touch-hit relative flex h-7 w-full items-center rounded-control text-left text-caption transition-colors pointer-coarse:h-8",
            p.compact ? "justify-center px-0" : "gap-2 pl-8 pr-2.5",
            FOCUS_RING_INSET,
            onAutomation
              ? "bg-surface-selected font-semibold text-foreground"
              : "font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
          )}
        >
          <span className={onAutomation ? "text-foreground" : "text-faint-foreground"}>
            <Workflow size={13} />
          </span>
          {!p.compact && <span className="min-w-0 truncate">{automationLabel}</span>}
        </button>
      </div>
    </nav>
  );
}

function DevicesButton(p: { onOpenDevices: () => void; deviceLabel: string | null; compact?: boolean }) {
  const { t } = useLocale();
  const label = p.deviceLabel
    ? t(`设备：${p.deviceLabel}`, `Device: ${p.deviceLabel}`)
    : t("设备与访问", "Devices & access");
  return (
    <button
      type="button"
      onClick={p.onOpenDevices}
      {...intentProps("devices")}
      title={label}
      aria-label={p.compact ? label : undefined}
      className={cx(
        p.compact
          ? BTN_ICON
          : "sp-touch-hit flex h-7 w-full items-center gap-1.5 rounded-control px-1.5 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-8",
        FOCUS_RING_INSET,
      )}
    >
      <KeyRound size={p.compact ? 13 : 12} strokeWidth={2} className="shrink-0" aria-hidden="true" />
      {!p.compact && (
        <>
          <span className="min-w-0 flex-1 truncate text-left">{label}</span>
          <ChevronRight size={12} className="shrink-0 opacity-60" aria-hidden="true" />
        </>
      )}
    </button>
  );
}

function SidebarFooter(p: {
  transport: TransportHealth;
  onOpenDevices?: () => void;
  deviceLabel: string | null;
  onSignOut?: () => void;
  compact?: boolean;
  className?: string;
}) {
  return (
    <div
      className={cx(
        "shrink-0 border-t border-sidebar-border text-micro text-faint-foreground",
        p.compact ? "flex flex-col items-center gap-1.5 px-2.5 py-2" : "space-y-1.5 px-3 py-2",
        p.className,
      )}
    >
      <OfflineNote transport={p.transport} compact={p.compact} />
      {p.onOpenDevices && (
        <DevicesButton onOpenDevices={p.onOpenDevices} deviceLabel={p.deviceLabel} compact={p.compact} />
      )}
      {p.compact ? (
        <>
          <PaletteButton />
          <LocaleSwitch compact />
          <ThemeSwitch compact />
          {p.onSignOut && <SignOutButton onSignOut={p.onSignOut} iconOnly />}
        </>
      ) : (
        <div className="flex flex-wrap items-center gap-1">
          <LocaleSwitch />
          <div className="ml-auto flex items-center gap-1">
            <PaletteButton />
            {p.onSignOut && <SignOutButton onSignOut={p.onSignOut} />}
            <ThemeSwitch />
          </div>
        </div>
      )}
    </div>
  );
}

function MasterAction(p: {
  readOnly: boolean;
  onOpenMaster?: () => void;
  variant: "desktop" | "compact" | "mobile";
  demotePrimary?: boolean;
}) {
  const { t } = useLocale();
  const mobile = p.variant === "mobile";
  const compact = p.variant === "compact";
  if (!p.readOnly && p.onOpenMaster) {
    const toneCls = p.demotePrimary
      ? "sp-press sp-touch-hit inline-flex shrink-0 items-center justify-center rounded-control border border-primary/35 bg-surface px-3 font-semibold text-primary hover:bg-primary/10"
      : BTN_PRIMARY;
    const btn = (
      <button
        type="button"
        onClick={p.onOpenMaster}
        {...intentProps("master")}
        title={t("发消息给主控", "Message Master")}
        aria-label={t("发消息给主控", "Message Master")}
        className={cx(
          toneCls,
          mobile
            ? "h-8 gap-1.5 px-3 text-caption pointer-coarse:h-9"
            : cx("gap-2", compact ? "size-8 px-0 pointer-coarse:size-9" : "h-9 w-full text-label pointer-coarse:h-9"),
          FOCUS_RING_INSET,
        )}
      >
        <MessageSquareText
          size={mobile ? 13 : 15}
          strokeWidth={2}
          aria-hidden="true"
        />
        {!compact && <span className={mobile ? undefined : "truncate"}>{mobile ? t("主控", "Master") : t("发消息给主控", "Message Master")}</span>}
      </button>
    );
    return mobile ? btn : <div className={cx("shrink-0 px-2 pt-2.5", compact && "flex justify-center")}>{btn}</div>;
  }
  if (!p.readOnly || compact) return null;
  const badge = (
    <span
      data-testid={mobile ? "mobile-readonly-badge" : "sidebar-readonly-badge"}
      className={cx(
        "items-center rounded-control bg-inset font-medium text-muted-foreground shadow-hairline",
        mobile ? "inline-flex h-7 shrink-0 gap-1 rounded-chip px-2 text-micro" : "flex gap-1.5 px-2.5 py-1.5 text-caption",
      )}
    >
      <Lock size={mobile ? 11 : 12} className="shrink-0 text-warning" aria-hidden="true" />
      <span className={mobile ? undefined : "truncate"}>{mobile ? t("只读", "Read-only") : t("只读访问模式", "Read-only access")}</span>
    </span>
  );
  return mobile ? badge : <div className="px-2 pt-2.5">{badge}</div>;
}

export const Sidebar = memo(function Sidebar(p: SidebarProps) {
  const { t } = useLocale();
  const [railMode, setRailMode] = useStoredChoice("spawn.sidebar.collapsed", ["expanded", "collapsed"] as const, "expanded");
  const [isDesktop, setIsDesktop] = useState(() =>
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia("(min-width: 1024px)").matches
      : true,
  );
  const [tabletCanvasExpanded, setTabletCanvasExpanded] = useState(false);

  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const mq = window.matchMedia("(min-width: 1024px)");
    const sync = () => setIsDesktop(mq.matches);
    sync();
    mq.addEventListener("change", sync);
    return () => mq.removeEventListener("change", sync);
  }, []);

  useEffect(() => {
    if (p.view !== "features") setTabletCanvasExpanded(false);
  }, [p.view]);

  // Below desktop widths (768–1023px tablet), auto-compact the sidebar on the
  // #/features mindmap canvas so the 224px rail does not squeeze the canvas.
  const autoCompactCanvas = !isDesktop && p.view === "features";
  const compact = autoCompactCanvas ? !tabletCanvasExpanded : railMode === "collapsed";
  const toggleLabel = compact ? t("展开侧栏", "Expand sidebar") : t("收起侧栏", "Collapse sidebar");
  const handleToggle = () => {
    if (autoCompactCanvas) setTabletCanvasExpanded((prev) => !prev);
    else setRailMode(compact ? "expanded" : "collapsed");
  };

  return (
    <aside
      data-sidebar-compact={compact ? "true" : "false"}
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
        {!compact && (
          <button
            type="button"
            onClick={handleToggle}
            title={toggleLabel}
            aria-label={toggleLabel}
            className={cx(BTN_ICON, "text-faint-foreground", FOCUS_RING_INSET)}
          >
            <PanelLeftClose size={14} />
          </button>
        )}
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
        {compact && (
          <div className="flex shrink-0 justify-center pt-2">
            <button
              type="button"
              onClick={handleToggle}
              title={toggleLabel}
              aria-label={toggleLabel}
              className={cx(BTN_ICON, "text-faint-foreground", FOCUS_RING_INSET)}
            >
              <PanelLeftOpen size={14} />
            </button>
          </div>
        )}
        <MasterAction
          readOnly={p.readOnly ?? false}
          onOpenMaster={p.onOpenMaster}
          variant={compact ? "compact" : "desktop"}
          demotePrimary={Boolean(p.demoteMasterPrimary || (p.attention.count && p.attention.count > 0))}
        />
        <SideTabList view={p.view} compact={compact} attention={p.attention} onNavigate={p.onNavigate} />
      </div>
      <SidebarFooter
        transport={p.transport}
        onOpenDevices={p.onOpenDevices}
        deviceLabel={p.deviceLabel ?? null}
        onSignOut={p.onSignOut}
        compact={compact}
      />
    </aside>
  );
});

function AttentionCount({ count, error, badgeOnly = false }: HumanCount & { badgeOnly?: boolean }) {
  const { t } = useLocale();
  const isError = count === null;
  if (isError ? !error : count <= 0) return null;
  return (
    <span
      data-testid={isError ? undefined : "home-act-count"}
      title={
        isError
          ? `/api/home: ${error}`
          : t(`${count} 项待处理`, `${count} pending action${count === 1 ? "" : "s"}`)
      }
      className={cx(
        "tnum font-medium",
        isError ? "text-faint-foreground" : "text-warning",
        badgeOnly
          ? cx(
              "inline-flex h-3.5 min-w-3.5 items-center justify-center rounded-full px-1",
              "text-[10px] leading-none ring-1 ring-sidebar",
              isError ? "bg-muted" : "bg-wait-tint font-semibold",
            )
          : cx("rounded px-1.5 py-px text-micro", isError ? "bg-muted" : "bg-wait-tint"),
      )}
    >
      {isError ? "?" : badgeOnly && count > 99 ? "99+" : count}
    </span>
  );
}

export const MobileNav = memo(function MobileNav(p: SidebarProps) {
  const { locale, t } = useLocale();
  const [drawerOpen, setDrawerOpen] = useState(false);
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
    (closeBtnRef.current ?? drawerRef.current)?.focus();
    const onKey = (e: globalThis.KeyboardEvent) => {
      if (e.key === "Escape") return setDrawerOpen(false);
      if (e.key !== "Tab" || !drawerRef.current) return;
      const focusables = Array.from(
        drawerRef.current.querySelectorAll<HTMLElement>(DRAWER_FOCUSABLE),
      ).filter((el) => el.offsetParent !== null || el === document.activeElement);
      const [first, last] = [focusables[0], focusables[focusables.length - 1]];
      const active = document.activeElement as HTMLElement | null;
      const target = !first
        ? drawerRef.current
        : !active || !drawerRef.current.contains(active)
          ? e.shiftKey ? last : first
          : e.shiftKey && active === first ? last : !e.shiftKey && active === last ? first : null;
      if (target) {
        e.preventDefault();
        target.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [drawerOpen]);

  return (
    <>
      <header className="flex min-h-12 shrink-0 items-center gap-2 border-b border-sidebar-border bg-sidebar px-3 pt-[env(safe-area-inset-top,0px)] md:hidden">
        <button
          ref={triggerRef}
          type="button"
          onClick={() => setDrawerOpen(true)}
          aria-expanded={drawerOpen}
          aria-label={t("打开侧边导航", "Open side navigation")}
          className={cx(
            "sp-touch-hit relative inline-flex size-8 shrink-0 items-center justify-center rounded-control",
            "text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:size-9",
            FOCUS_RING_INSET,
          )}
        >
          <Menu size={18} />
          <span className="pointer-events-none absolute top-0.5 right-0.5">
            <AttentionCount {...p.attention} badgeOnly />
          </span>
        </button>
        <span className="min-w-0 flex-1 truncate text-body font-semibold text-foreground">
          {p.view === "automation"
            ? navLabel("automation", locale)
            : navLabel(primaryEntryOf(p.view) ?? p.view, locale)}
        </span>
        <OfflineNote transport={p.transport} compact />
        <MasterAction
          readOnly={p.readOnly ?? false}
          onOpenMaster={p.onOpenMaster}
          variant="mobile"
          demotePrimary={Boolean(p.demoteMasterPrimary || (p.attention.count && p.attention.count > 0))}
        />
      </header>

      {drawerOpen && (
        <div className="fixed inset-0 z-50 flex md:hidden">
          <div
            aria-hidden="true"
            onClick={() => setDrawerOpen(false)}
            className="animate-fade-in sp-backdrop absolute inset-0 bg-black/55"
          />
          <aside
            ref={drawerRef}
            tabIndex={-1}
            role="dialog"
            aria-modal="true"
            aria-label={t("侧边导航栏", "Side navigation")}
            className="relative flex h-full w-72 max-w-[85vw] flex-col border-r border-sidebar-border bg-sidebar pt-[env(safe-area-inset-top,0px)] pb-[env(safe-area-inset-bottom,0px)] shadow-[var(--floating-shadow)] focus:outline-none"
          >
            <div className="flex h-12 shrink-0 items-center justify-between border-b border-sidebar-border px-3.5">
              <Brand />
              <button
                ref={closeBtnRef}
                type="button"
                onClick={() => setDrawerOpen(false)}
                aria-label={t("关闭侧边导航", "Close navigation")}
                className={cx(BTN_ICON, "size-8", FOCUS_RING_INSET)}
              >
                <X size={16} />
              </button>
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
              <SideTabList
                view={p.view}
                attention={p.attention}
                onNavigate={(next) => {
                  p.onNavigate(next);
                  setDrawerOpen(false);
                }}
              />
            </div>
            <SidebarFooter
              transport={p.transport}
              onOpenDevices={
                p.onOpenDevices
                  ? () => {
                      setDrawerOpen(false);
                      p.onOpenDevices?.();
                    }
                  : undefined
              }
              deviceLabel={p.deviceLabel ?? null}
              onSignOut={p.onSignOut}
              className="space-y-2 py-2.5"
            />
          </aside>
        </div>
      )}
    </>
  );
});

export function LocaleSwitch({ compact = false }: { compact?: boolean }) {
  const { locale, setLocale, t } = useLocale();
  return (
    <span
      role="radiogroup"
      aria-label={t("界面语言", "Language")}
      className={cx(
        "inline-flex shrink-0 items-center gap-px rounded-md bg-inset p-px ring-1 ring-surface-border",
        compact && "text-micro",
      )}
    >
      {LOCALE_CHOICES.map((opt) => (
        <button
          key={opt}
          type="button"
          role="radio"
          aria-checked={locale === opt}
          onClick={() => setLocale(opt)}
          title={opt === "zh" ? "切换为中文" : "Switch to English"}
          className={cx(
            "sp-touch-hit inline-flex h-5 items-center justify-center rounded-[5px] px-1.5 text-micro font-medium transition-colors pointer-coarse:h-7 pointer-coarse:px-2",
            FOCUS_RING_INSET,
            locale === opt
              ? "bg-surface text-foreground shadow-hairline"
              : "text-muted-foreground hover:text-foreground",
          )}
        >
          {opt === "zh" ? "中" : "EN"}
        </button>
      ))}
    </span>
  );
}

function SignOutButton({
  onSignOut,
  iconOnly = false,
}: {
  onSignOut: () => void;
  iconOnly?: boolean;
}) {
  const { t } = useLocale();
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
      onKeyDown={(e) => {
        if (e.key === "Escape") setConfirming(false);
      }}
      title={
        confirming
          ? t("再次点击确认清除 Token 并退出", "Click again to clear token and sign out")
          : t("退出登录 / 更换 Token", "Sign out / switch token")
      }
      aria-label={confirming ? t("确认退出登录", "Confirm sign out") : t("退出登录", "Sign out")}
      className={cx(
        "sp-touch-hit inline-flex shrink-0 items-center gap-1 rounded-control text-caption font-medium transition-colors",
        iconOnly ? "size-7 justify-center px-0 pointer-coarse:size-8" : "h-7 px-2 pointer-coarse:h-8",
        confirming
          ? "bg-fail-tint text-destructive"
          : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
        FOCUS_RING_INSET,
      )}
    >
      <LogOut size={12} strokeWidth={2} aria-hidden="true" />
      {!iconOnly && <span>{confirming ? t("确认", "Confirm") : t("退出", "Exit")}</span>}
    </button>
  );
}

export function ThemeSwitch({ compact = false }: { compact?: boolean }) {
  const { locale, t } = useLocale();
  const [choice, choose] = useStoredChoice<ThemeChoice>(THEME_KEY, THEME_CHOICES, "system");
  useTheme(choice);

  useEffect(() => {
    const sync = () => {
      const stored = readStoredText(browserStorage(), THEME_KEY);
      if (THEME_CHOICES.includes(stored as ThemeChoice) && stored !== choice) {
        choose(stored as ThemeChoice);
      }
    };
    window.addEventListener(THEME_EVENT, sync);
    return () => window.removeEventListener(THEME_EVENT, sync);
  }, [choice, choose]);

  const selectTheme = (opt: ThemeChoice) => {
    choose(opt);
    if (typeof window !== "undefined") window.dispatchEvent(new Event(THEME_EVENT));
  };

  if (compact) {
    const next = THEME_CHOICES[(THEME_CHOICES.indexOf(choice) + 1) % THEME_CHOICES.length];
    const Icon = THEME_ICON[choice];
    const cur = THEME_LABELS[choice][locale];
    return (
      <button
        type="button"
        onClick={() => selectTheme(next)}
        title={t(
          `主题：${cur}（点击切换为${THEME_LABELS[next][locale]}）`,
          `Theme: ${cur} (switch to ${THEME_LABELS[next][locale]})`,
        )}
        aria-label={t(`切换主题（当前：${cur}）`, `Switch theme (current: ${cur})`)}
        className={cx(BTN_ICON, FOCUS_RING_INSET)}
      >
        <Icon size={13} strokeWidth={2} />
      </button>
    );
  }

  return (
    <span
      role="radiogroup"
      aria-label={t("主题模式", "Theme")}
      className="flex items-center gap-px rounded-md p-px ring-1 ring-surface-border"
    >
      {THEME_CHOICES.map((opt) => {
        const Icon = THEME_ICON[opt];
        const tip = t(`主题：${THEME_LABELS[opt][locale]}`, `Theme: ${THEME_LABELS[opt][locale]}`);
        return (
          <button
            key={opt}
            type="button"
            role="radio"
            aria-checked={choice === opt}
            title={tip}
            aria-label={tip}
            onClick={() => selectTheme(opt)}
            className={cx(
              "sp-touch-hit grid size-5 place-items-center rounded-[5px] pointer-coarse:size-7",
              FOCUS_RING_INSET,
              choice === opt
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
