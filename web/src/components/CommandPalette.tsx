// The global command palette (Cmd/Ctrl+K): jump to any view, agent, terminal,
// mission or node, or run a quick action, over the app's in-memory reads.
import { Command } from "lucide-react";
import { useEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";

import { desktopAlertsOptedIn, toggleDesktopAlerts } from "../attentionAlerts";
import { browserStorage, writeStoredText } from "../browserStorage";
import { filterPaletteItems, isPaletteShortcut, nextActiveIndex, type PaletteCategory, type PaletteItem } from "../commandPalette";
import { useOrderWhileOpen } from "../hooks/useOrderWhileOpen";
import { navLabel } from "../i18n";
import { NAV_ENTRIES, hashFor } from "../navigation";
import { THEME_EVENT, THEME_KEY } from "../theme";
import { FOCUS_RING, FOCUS_RING_INSET, cx, tr, useLocale, type Locale } from "./ui";
import { Badge } from "./ui/badge";

const OPEN_EVENT = "spawn:command-palette";
const isMac = () => /Mac|iPhone|iPad/.test(navigator.platform);

/** The Sidebar's ⌘K / Ctrl+K trigger. */
export function PaletteButton() {
  const { locale } = useLocale();
  const keys = isMac() ? "⌘K" : "Ctrl+K";
  return (
    <button
      type="button"
      onClick={(e) => window.dispatchEvent(new CustomEvent(OPEN_EVENT, { detail: e.currentTarget }))}
      title={tr(locale, `命令面板（${keys}）`, `Command palette (${keys})`)}
      aria-label={tr(locale, "命令面板", "Command palette")}
      className={cx(
        "grid size-7 place-items-center rounded-control text-muted-foreground hover:bg-surface-hover hover:text-foreground",
        FOCUS_RING_INSET,
      )}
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
  onOpenMaster: () => void;
  onOpenDevices: () => void;
}

const CATEGORY_ZH = { view: "视图", agent: "智能体", mission: "任务", node: "节点", action: "操作" } as const;
const CATEGORY_EN = { view: "View", agent: "Agent", mission: "Mission", node: "Node", action: "Action" } as const;

/** category, id, title, the hash it opens or what it does, subtitle. */
type Entry = [PaletteCategory, string, string, string | (() => void), (string | null)?];

const toItem = ([category, id, title, run, subtitle]: Entry): PaletteItem => ({
  id: `${category}:${id}`,
  category,
  title,
  subtitle: subtitle ?? undefined,
  keywords: [id, category],
  onSelect: typeof run === "string" ? () => window.location.assign(run) : run,
});

function toggleTheme(): void {
  writeStoredText(browserStorage(), THEME_KEY, document.documentElement.dataset.theme === "dark" ? "light" : "dark");
  window.dispatchEvent(new Event(THEME_EVENT));
}

function paletteEntries(data: PaletteData, locale: Locale, setLocale: (next: Locale) => void): Entry[] {
  const views = [...NAV_ENTRIES.map((entry) => entry.id), "sessions" as const];
  return [
    ...views.map((view): Entry => ["view", view, navLabel(view, locale), hashFor({ view, detail: null })]),
    ["action", "master", tr(locale, "向主控发消息", "Open Master drawer"), data.onOpenMaster],
    ["action", "devices", tr(locale, "设备与访问", "Open Devices & access"), data.onOpenDevices],
    ["action", "locale", tr(locale, "切换为 English", "切换为中文 (toggle locale)"), () => setLocale(locale === "zh" ? "en" : "zh")],
    ["action", "theme", tr(locale, "切换深浅主题", "Toggle theme"), toggleTheme],
    desktopAlertsOptedIn()
      ? ["action", "alerts", tr(locale, "关闭桌面提醒", "Turn off desktop alerts"), () => void toggleDesktopAlerts()]
      : ["action", "alerts", tr(locale, "开启桌面提醒", "Turn on desktop alerts"), () => void toggleDesktopAlerts()],
    ...data.agents.map(({ session_id: id, agent_id }): Entry => {
      return ["agent", id, data.names.get(id) ?? agent_id, hashFor({ view: "fleet", detail: id }), agent_id];
    }),
    ...(data.terminals()?.agents ?? []).map(({ address, name, title }): Entry => {
      return ["agent", address, name ?? title, hashFor({ view: "agents", detail: address }), address];
    }),
    ...data.missions.flatMap(({ id, mission_name, state }): Entry[] => {
      return id === null ? [] : [["mission", `M${id}`, mission_name ?? `M${id}`, `#/missions?mission=${id}`, state]];
    }),
    ...data.nodes.map(({ name, state }): Entry => ["node", name, name, hashFor({ view: "hardware", detail: name }), state]),
  ];
}

const paletteItemKey = (item: PaletteItem) => item.id;

export function CommandPalette({ data }: { data: PaletteData }) {
  const { locale, setLocale } = useLocale();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  // The invoker, captured before opening (once the input autofocuses, activeElement is the palette);
  // focus returns to it when the palette is dismissed, but not after a choice.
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
      if (!isPaletteShortcut(e, (e.target as Element | null)?.closest?.(".xterm") != null, isMac())) return;
      e.preventDefault();
      return open ? closePalette(true) : openPalette();
    };
    const onOpen = (e: Event) => openPalette((e as CustomEvent<HTMLElement | null>).detail ?? undefined);
    window.addEventListener("keydown", onKey);
    if (!open) window.addEventListener(OPEN_EVENT, onOpen);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener(OPEN_EVENT, onOpen);
    };
  }, [open]);

  // A live poll can reorder the agents and missions under the cursor; while
  // open, rows already shown keep their place and new ones append. A new
  // query ranks afresh.
  const shown = useOrderWhileOpen(
    open ? filterPaletteItems(paletteEntries(data, locale, setLocale).map(toItem), query) : [],
    paletteItemKey,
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
    else setActive((curr) => nextActiveIndex(curr, e.key === "ArrowDown" ? 1 : -1, shown.length));
  };

  return (
    <div className="fixed inset-0 z-50 flex items-start justify-center px-3 pt-[12vh]">
      <div aria-hidden="true" onClick={() => closePalette(true)} className="animate-fade-in absolute inset-0 bg-black/55" />
      <div
        role="dialog"
        aria-modal="true"
        aria-label={tr(locale, "命令面板", "Command palette")}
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
          placeholder={tr(locale, "跳转到视图、智能体、任务、节点或操作…", "Jump to a view, agent, mission, node or action…")}
          aria-label={tr(locale, "搜索命令", "Search commands")}
          aria-controls="command-palette-list"
          aria-activedescendant={shown[active] ? `palette-${shown[active].id}` : undefined}
          className={cx("h-11 shrink-0 border-b border-border bg-transparent px-4 text-body text-foreground", FOCUS_RING)}
        />
        <ul id="command-palette-list" role="listbox" className="min-h-0 flex-1 overflow-y-auto p-1.5">
          {shown.map((item, index) => (
            <li
              key={item.id}
              id={`palette-${item.id}`}
              role="option"
              aria-selected={index === active}
              onMouseMove={() => setActive(index)}
              onClick={() => choose(item)}
              className={cx(
                "flex cursor-pointer items-center gap-2.5 rounded-control px-2.5 py-2",
                index === active ? "bg-surface-selected" : "hover:bg-surface-hover",
              )}
            >
              <Badge tone={item.category === "action" ? "info" : "neutral"}>
                {tr(locale, CATEGORY_ZH[item.category], CATEGORY_EN[item.category])}
              </Badge>
              <span className="min-w-0 flex-1 truncate text-label text-foreground">{item.title}</span>
              {item.subtitle && <span className="max-w-[40%] truncate text-caption text-faint-foreground">{item.subtitle}</span>}
            </li>
          ))}
        </ul>
      </div>
    </div>
  );
}
