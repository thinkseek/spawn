import { Check, ChevronsUpDown, Search } from "lucide-react";
import { useEffect, useId, useMemo, useRef, useState, type KeyboardEvent } from "react";

import type { OverviewSession } from "../api";
import { relativeTime } from "../format";
import { filterSessions, pickerEntries } from "../sessionPicker";
import { FOCUS_RING, StateDot, cx, useLocale } from "./ui";

export function SessionPicker(p: {
  sessions: readonly OverviewSession[];
  selectedId: string | null;
  title: string;
  nameOf: (sessionId: string) => string | null | undefined;
  onSelect: (sessionId: string) => void;
}) {
  const { sessions, selectedId, title, nameOf, onSelect } = p;
  const { locale, t } = useLocale();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const listRef = useRef<HTMLUListElement>(null);
  const listId = useId();

  const entries = useMemo(() => pickerEntries(sessions, nameOf), [sessions, nameOf]);
  const { shown, total } = useMemo(() => filterSessions(entries, query), [entries, query]);

  useEffect(() => {
    if (!open) return;
    setQuery("");
    setActive(Math.max(0, entries.findIndex((e) => e.session.session_id === selectedId)));
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const onPointer = (e: PointerEvent) => {
      if (!rootRef.current?.contains(e.target as Node)) setOpen(false);
    };
    window.addEventListener("pointerdown", onPointer);
    return () => window.removeEventListener("pointerdown", onPointer);
  }, [open]);

  useEffect(() => {
    listRef.current?.querySelector(`[data-index="${active}"]`)?.scrollIntoView({ block: "nearest" });
  }, [active, open]);

  const close = () => {
    setOpen(false);
    triggerRef.current?.focus();
  };
  const pick = (sessionId: string) => {
    onSelect(sessionId);
    close();
  };
  const onKey = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const step = e.key === "ArrowDown" ? 1 : -1;
      setActive((at) => Math.min(Math.max(at + step, 0), Math.max(shown.length - 1, 0)));
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (shown[active]) pick(shown[active].session.session_id);
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      close();
    }
  };

  return (
    <div ref={rootRef} className="relative -ml-1.5 min-w-0">
      <h1 className="min-w-0">
        <button
          ref={triggerRef}
          type="button"
          aria-haspopup="listbox"
          aria-expanded={open}
          aria-controls={open ? listId : undefined}
          onClick={() => setOpen((v) => !v)}
          title={t("切换会话", "Switch session")}
          className={cx(
            "sp-touch-hit flex h-8 max-w-full min-w-0 items-center gap-1.5 rounded-control px-1.5 text-left hover:bg-surface-hover",
            open && "bg-surface-hover",
            FOCUS_RING,
          )}
        >
          <span className="min-w-0 truncate text-body font-semibold text-foreground">{title}</span>
          <ChevronsUpDown size={14} aria-hidden="true" className="shrink-0 text-faint-foreground" />
        </button>
      </h1>

      {open && (
        <div
          className={cx(
            "absolute top-full left-0 z-30 mt-1 flex max-h-[min(32rem,70dvh)] w-[min(24rem,calc(100vw-1.5rem))]",
            "flex-col overflow-hidden rounded-card border border-border-strong bg-surface-raised shadow-[var(--floating-shadow)]",
          )}
        >
          <label className="flex shrink-0 items-center gap-2 border-b border-surface-border px-3">
            <Search size={14} aria-hidden="true" className="shrink-0 text-faint-foreground" />
            <input
              autoFocus
              value={query}
              onChange={(e) => {
                setQuery(e.target.value);
                setActive(0);
              }}
              onKeyDown={onKey}
              role="combobox"
              aria-expanded="true"
              aria-controls={listId}
              aria-activedescendant={shown[active] ? `${listId}-${active}` : undefined}
              aria-label={t("搜索会话", "Search sessions")}
              placeholder={t("按名称、Agent 或会话 ID 搜索", "Search name, agent or session id")}
              className="h-10 min-w-0 flex-1 bg-transparent text-label text-foreground placeholder:text-faint-foreground focus:outline-none"
            />
            <span className="tnum shrink-0 text-micro text-faint-foreground">{total}</span>
          </label>
          {shown.length === 0 ? (
            <p className="px-3 py-4 text-caption text-faint-foreground">
              {entries.length === 0 ? t("暂无会话", "No sessions yet") : t("没有匹配的会话", "No matching session")}
            </p>
          ) : (
            <ul ref={listRef} id={listId} role="listbox" className="min-h-0 flex-1 overflow-y-auto p-1">
              {shown.map((entry, i) => {
                const { session } = entry;
                const current = session.session_id === selectedId;
                const secondary = [
                  session.agent_id !== entry.name ? session.agent_id : null,
                  session.session_id,
                ]
                  .filter(Boolean)
                  .join(" · ");
                return (
                  <li
                    key={session.session_id}
                    id={`${listId}-${i}`}
                    data-index={i}
                    role="option"
                    aria-selected={current}
                    onPointerEnter={() => setActive(i)}
                    onClick={() => pick(session.session_id)}
                    className={cx(
                      "flex cursor-pointer items-center gap-2.5 rounded-md px-2.5 py-1.5",
                      i === active && "bg-surface-hover",
                      current && "bg-surface-selected",
                    )}
                  >
                    <StateDot state={session.state} size="sm" />
                    <span className="min-w-0 flex-1">
                      <span className={cx("block truncate text-label text-foreground", current && "font-semibold")}>
                        {entry.name}
                      </span>
                      <span className="block truncate font-mono text-micro text-faint-foreground">
                        {secondary}
                      </span>
                    </span>
                    <span className="tnum shrink-0 text-micro text-faint-foreground">
                      {relativeTime(session.recorded_at_ms, locale)}
                    </span>
                    {current ? (
                      <Check size={13} aria-hidden="true" className="shrink-0 text-foreground" />
                    ) : (
                      <span className="size-[13px] shrink-0" />
                    )}
                  </li>
                );
              })}
              {total > shown.length && (
                <li className="px-2.5 py-1.5 text-micro text-faint-foreground">
                  {t(
                    `还有 ${total - shown.length} 个，输入关键词缩小范围`,
                    `${total - shown.length} more; type to narrow`,
                  )}
                </li>
              )}
            </ul>
          )}
        </div>
      )}
    </div>
  );
}
