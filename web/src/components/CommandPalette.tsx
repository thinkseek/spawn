import { Command } from "lucide-react";
import { useEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";

import { desktopAlertsOptedIn, toggleDesktopAlerts } from "../attentionAlerts";
import { browserStorage, writeStoredText } from "../browserStorage";
import {
  filterPaletteItems, isPaletteShortcut, nextActiveIndex, type PaletteCategory, type PaletteItem,
} from "../commandPalette";
import { useOrderWhileOpen } from "../hooks/useCommon";
import { navLabel } from "../i18n";
import { ALL_NAV_VIEWS, hashFor } from "../navigation";
import { THEME_EVENT, THEME_KEY } from "../theme";
import { BTN_ICON, FOCUS_RING, FOCUS_RING_INSET, cx, tr, useLocale, type Locale } from "./ui";
import { Badge } from "./ui/badge";

const OPEN_EVENT = "spawn:command-palette";
const isMac = () => /Mac|iPhone|iPad/.test(navigator.platform);

export function PaletteButton() {
  const { t } = useLocale();
  const keys = isMac() ? "⌘K" : "Ctrl+K";
  return (
    <button
      type="button"
      onClick={(e) => window.dispatchEvent(new CustomEvent(OPEN_EVENT, { detail: e.currentTarget }))}
      title={t(`命令面板（${keys}）`, `Command palette (${keys})`)}
      aria-label={t("命令面板", "Command palette")}
      className={cx(BTN_ICON, FOCUS_RING_INSET)}
    >
      <Command size={13} strokeWidth={2} aria-hidden="true" />
    </button>
  );
}

export interface PaletteData {
  agents: readonly { session_id: string; agent_id: string }[];
  names: ReadonlyMap<string, string>;
  terminals: () => { agents: readonly { address: string; name: string | null; title: string }[] } | null;
  missions: readonly { id: number | null; mission_name: string | null; state: string | null }[];
  nodes: readonly { name: string; state: string }[];
  onOpenMaster?: () => void;
  onOpenDevices: () => void;
}

const CATEGORY_LABELS: Record<PaletteCategory, [string, string]> = {
  view: ["视图", "View"],
  agent: ["智能体", "Agent"],
  mission: ["任务", "Mission"],
  node: ["节点", "Node"],
  action: ["操作", "Action"],
};

function toggleTheme(): void {
  const next = document.documentElement.dataset.theme === "dark" ? "light" : "dark";
  writeStoredText(browserStorage(), THEME_KEY, next);
  window.dispatchEvent(new Event(THEME_EVENT));
}

function paletteItems(data: PaletteData, locale: Locale, setLocale: (next: Locale) => void): PaletteItem[] {
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const mk = (
    category: PaletteCategory,
    id: string,
    title: string,
    run: string | (() => void),
    subtitle?: string | null,
  ): PaletteItem => ({
    id: `${category}:${id}`,
    category,
    title,
    subtitle: subtitle ?? undefined,
    keywords: [id, category],
    onSelect: typeof run === "string" ? () => window.location.assign(run) : run,
  });
  return [
    ...ALL_NAV_VIEWS.map((view) => mk("view", view, navLabel(view, locale), hashFor({ view, detail: null }))),
    ...(data.onOpenMaster ? [mk("action", "master", t("向主控发消息", "Open Master drawer"), data.onOpenMaster)] : []),
    mk("action", "devices", t("设备与访问", "Open Devices & access"), data.onOpenDevices),
    mk("action", "locale", t("切换为 English", "切换为中文 (toggle locale)"), () => setLocale(locale === "zh" ? "en" : "zh")),
    mk("action", "theme", t("切换深浅主题", "Toggle theme"), toggleTheme),
    mk(
      "action",
      "alerts",
      desktopAlertsOptedIn() ? t("关闭桌面提醒", "Turn off desktop alerts") : t("开启桌面提醒", "Turn on desktop alerts"),
      () => void toggleDesktopAlerts(),
    ),
    ...data.agents.map(({ session_id: id, agent_id }) =>
      mk("agent", id, data.names.get(id) ?? agent_id, hashFor({ view: "fleet", detail: id }), agent_id),
    ),
    ...(data.terminals()?.agents ?? []).map(({ address, name, title }) =>
      mk("agent", address, name ?? title, hashFor({ view: "agents", detail: address }), address),
    ),
    ...data.missions.flatMap(({ id, mission_name, state }) =>
      id === null ? [] : [mk("mission", `M${id}`, mission_name ?? `M${id}`, `#/missions?mission=${id}`, state)],
    ),
    ...data.nodes.map(({ name, state }) => mk("node", name, name, hashFor({ view: "hardware", detail: name }), state)),
  ];
}

export function CommandPalette({ data }: { data: PaletteData }) {
  const { locale, setLocale, t } = useLocale();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const previousFocus = useRef<HTMLElement | null>(null);
  const closePalette = (restore: boolean) => {
    if (restore && previousFocus.current?.isConnected) previousFocus.current.focus();
    previousFocus.current = null;
    setOpen(false);
  };

  useEffect(() => {
    const openPalette = (invoker = document.activeElement as HTMLElement | null) => {
      previousFocus.current = invoker;
      setQuery("");
      setActive(0);
      setOpen(true);
    };
    const onKey = (e: KeyboardEvent) => {
      if (!isPaletteShortcut(e, (e.target as Element | null)?.closest?.(".xterm") != null, isMac()))
        return;
      e.preventDefault();
      if (open) closePalette(true);
      else openPalette();
    };
    const onOpen = (e: Event) => openPalette((e as CustomEvent<HTMLElement | null>).detail ?? undefined);
    window.addEventListener("keydown", onKey);
    if (!open) window.addEventListener(OPEN_EVENT, onOpen);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener(OPEN_EVENT, onOpen);
    };
  }, [open]);

  const shown = useOrderWhileOpen(
    open ? filterPaletteItems(paletteItems(data, locale, setLocale), query) : [],
    (item) => item.id,
    open,
    query,
  );
  if (!open) return null;

  const choose = (item: PaletteItem | undefined) => {
    closePalette(false);
    item?.onSelect();
  };
  const onKeyDown = (e: ReactKeyboardEvent) => {
    if (!["ArrowDown", "ArrowUp", "Enter", "Escape"].includes(e.key) || e.nativeEvent.isComposing) return;
    e.preventDefault();
    if (e.key === "Escape") closePalette(true);
    else if (e.key === "Enter") choose(shown[active]);
    else setActive((cur) => nextActiveIndex(cur, e.key === "ArrowDown" ? 1 : -1, shown.length));
  };

  return (
    <div className="fixed inset-0 z-50 flex items-start justify-center px-3 pt-[12vh]">
      <div
        aria-hidden="true"
        onClick={() => closePalette(true)}
        className="animate-fade-in absolute inset-0 bg-black/55"
      />
      <div
        role="dialog"
        aria-modal="true"
        aria-label={t("命令面板", "Command palette")}
        data-command-palette
        onKeyDown={onKeyDown}
        className="relative flex max-h-[70vh] w-full max-w-lg flex-col overflow-hidden rounded-card border border-border bg-surface shadow-card"
      >
        <input
          autoFocus
          value={query}
          onChange={(e) => {
            setQuery(e.target.value);
            setActive(0);
          }}
          placeholder={t("跳转到视图、智能体、任务、节点或操作…", "Jump to a view, agent, mission, node or action…")}
          aria-label={t("搜索命令", "Search commands")}
          aria-controls="command-palette-list"
          aria-activedescendant={shown[active] ? `palette-${shown[active].id}` : undefined}
          className={cx("h-11 shrink-0 border-b border-border bg-transparent px-4 text-body text-foreground", FOCUS_RING)}
        />
        <ul id="command-palette-list" role="listbox" className="min-h-0 flex-1 overflow-y-auto p-1.5">
          {shown.map((item, i) => (
            <li
              key={item.id}
              id={`palette-${item.id}`}
              role="option"
              aria-selected={i === active}
              onMouseMove={() => setActive(i)}
              onClick={() => choose(item)}
              className={cx(
                "flex cursor-pointer items-center gap-2.5 rounded-control px-2.5 py-2",
                i === active ? "bg-surface-selected" : "hover:bg-surface-hover",
              )}
            >
              <Badge tone={item.category === "action" ? "info" : "neutral"}>{t(...CATEGORY_LABELS[item.category])}</Badge>
              <span className="min-w-0 flex-1 truncate text-label text-foreground">{item.title}</span>
              {item.subtitle && <span className="max-w-[40%] truncate text-caption text-faint-foreground">{item.subtitle}</span>}
            </li>
          ))}
        </ul>
      </div>
    </div>
  );
}
