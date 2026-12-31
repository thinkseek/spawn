import { ArrowLeft } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";

import type { Mission } from "../missions";
import { handleHashLinkClick, withRouteContext, type RouteContext } from "../navigation";
import { missionName } from "../ordering";
import { FOCUS_RING, cx, useLocale } from "./ui";

export interface SubnavTab {
  id: string;
  label: string;
  shortLabel?: string;
  href: string;
  active: boolean;
  badge?: number | null;
  onSelect: () => void;
}

export function WorkspaceSubnav(p: { label: string; tabs: readonly SubnavTab[]; trailing?: ReactNode }) {
  const navRef = useRef<HTMLElement | null>(null);
  const activeRef = useRef<HTMLAnchorElement | null>(null);
  const activeId = p.tabs.find((t) => t.active)?.id ?? null;
  const [fade, setFade] = useState({ left: false, right: false });

  const syncFade = useCallback(() => {
    const nav = navRef.current;
    if (!nav) return;
    const left = nav.scrollLeft > 2;
    const right = nav.scrollWidth - nav.clientWidth - nav.scrollLeft > 2;
    setFade((cur) => (cur.left === left && cur.right === right ? cur : { left, right }));
  }, []);

  const tabSig = p.tabs.map((tab) => `${tab.id}:${tab.label}:${tab.badge ?? ""}`).join("|");

  useEffect(() => {
    const nav = navRef.current;
    if (!nav) return;
    const syncScroll = () => {
      const active = activeRef.current;
      if (active && nav.scrollWidth > nav.clientWidth) {
        const nr = nav.getBoundingClientRect();
        const er = active.getBoundingClientRect();
        if (er.right > nr.right) nav.scrollLeft += Math.ceil(er.right - nr.right);
        else if (er.left < nr.left) nav.scrollLeft -= Math.ceil(nr.left - er.left);
      }
      syncFade();
    };
    syncScroll();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(syncScroll);
    ro.observe(nav);
    for (const child of Array.from(nav.children)) ro.observe(child);
    return () => ro.disconnect();
  }, [p.label, activeId, tabSig, syncFade]);

  const fadeMask =
    fade.left || fade.right
      ? `linear-gradient(to right, ${fade.left ? "transparent, #000 20px" : "#000 0px"}, #000 ${fade.right ? "calc(100% - 28px), transparent" : "100%"})`
      : undefined;

  return (
    <div className="flex shrink-0 flex-nowrap items-center gap-2 border-b border-surface-border bg-surface px-3 py-1.5 sm:flex-wrap sm:px-5 sm:py-2">
      <nav
        ref={navRef}
        aria-label={p.label}
        onScroll={syncFade}
        data-fade-left={fade.left || undefined}
        data-fade-right={fade.right || undefined}
        style={fadeMask ? { WebkitMaskImage: fadeMask, maskImage: fadeMask } : undefined}
        className="flex min-w-0 flex-1 flex-nowrap items-center gap-0.5 overflow-x-auto sm:flex-none sm:gap-1 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
      >
        {p.tabs.map((tab) => (
          <a
            key={tab.id}
            ref={tab.active ? activeRef : undefined}
            href={tab.href}
            title={tab.label}
            aria-current={tab.active ? "page" : undefined}
            onClick={(e) => handleHashLinkClick(e, tab.href, () => tab.onSelect())}
            className={cx(
              "sp-press inline-flex h-8 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-control px-2 text-caption font-medium sm:px-2.5 pointer-coarse:h-11 pointer-coarse:min-w-11 pointer-coarse:justify-center",
              tab.active
                ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            {tab.shortLabel ? (
              <>
                <span className="sm:hidden">{tab.shortLabel}</span>
                <span className="hidden sm:inline">{tab.label}</span>
              </>
            ) : (
              <span>{tab.label}</span>
            )}
            {tab.badge != null && tab.badge > 0 && (
              <span className="tnum inline-flex h-4 min-w-4 items-center justify-center rounded-chip bg-wait-tint px-1 text-micro font-semibold text-warning">
                {tab.badge > 99 ? "99+" : tab.badge}
              </span>
            )}
          </a>
        ))}
      </nav>
      {p.trailing && (
        <div className="ml-auto flex shrink-0 items-center gap-1.5">{p.trailing}</div>
      )}
    </div>
  );
}

export function ProjectContextBar(p: {
  context: RouteContext;
  missions: readonly Mission[];
  onNavigateHash: (hash: string) => void;
}) {
  const { context, missions, onNavigateHash } = p;
  const { t } = useLocale();
  if (context.missionId === null && context.from === null) return null;
  const mission =
    context.missionId !== null ? (missions.find((e) => e.id === context.missionId) ?? null) : null;
  const projectLabel = mission
    ? missionName(mission)
    : context.missionId !== null
      ? t(`项目 #${context.missionId}`, `Project #${context.missionId}`)
      : null;
  const backHash =
    context.from ??
    (context.missionId !== null
      ? withRouteContext("#/missions", { missionId: context.missionId, taskId: context.taskId })
      : "#/missions");

  return (
    <div
      data-testid="project-context-bar"
      className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-inset px-4 py-1.5 text-caption sm:px-5"
    >
      <a
        href={backHash}
        onClick={(e) => handleHashLinkClick(e, backHash, onNavigateHash)}
        className={cx(
          "inline-flex items-center gap-1 rounded-chip px-1.5 py-0.5 font-medium text-foreground hover:bg-surface-hover pointer-coarse:min-h-11",
          FOCUS_RING,
        )}
      >
        <ArrowLeft size={13} aria-hidden="true" />
        <span>
          {projectLabel
            ? t(`返回项目：${projectLabel}`, `Back to project: ${projectLabel}`)
            : t("返回上一页", "Back")}
        </span>
      </a>
      {context.taskId !== null && (
        <span className="tnum rounded-chip bg-surface px-2 py-0.5 text-micro text-muted-foreground shadow-hairline">
          {t("关联任务", "Linked task")}
        </span>
      )}
    </div>
  );
}
