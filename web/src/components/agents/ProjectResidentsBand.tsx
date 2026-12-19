import { Cpu, Layers, Repeat } from "lucide-react";
import { useMemo } from "react";
import type { Home } from "../../homeModel.ts";
import type { Locale } from "../../i18n.ts";
import type { Mission, Resident } from "../../missions.ts";
import type { NodeRow } from "../../nodes.ts";
import { missionName } from "../../ordering.ts";
import { FOCUS_RING, ToneChip, type Tone, cx, tr } from "../ui";

export type LiveResidentSummary = Home["always_on"]["residents"][number];

export interface ProjectResidentCardModel {
  name: string;
  sessionId: string;
  missionId: number | null;
  missionTitle: string | null;
  placement: "remote" | "local";
  stateLabel: string;
  tone: Tone;
  resumableNodes: number;
}

export function deriveProjectResidents(
  residents: readonly Resident[] | undefined,
  missions: readonly Mission[] | undefined,
  liveResidents: readonly LiveResidentSummary[] | undefined,
  nodes: readonly NodeRow[] | null | undefined,
  locale: Locale,
): ProjectResidentCardModel[] {
  const byRes = new Map<string, Mission>();
  for (const m of missions ?? []) {
    const r = m.state === "active" ? m.objectives?.resident?.trim() : undefined;
    if (r && !byRes.has(r)) byRes.set(r, m);
  }
  const liveByName = new Map((liveResidents ?? []).map((lr) => [lr.name, lr]));
  const onlineNodes = (nodes ?? []).filter((n) => n.state === "live").length;
  const cards: ProjectResidentCardModel[] = [];

  for (const r of residents ?? []) {
    const name = r.state === "approved" ? r.name?.trim() : "";
    if (!name || name === "ops") continue;
    const bound = byRes.get(name) ?? null;
    const live = liveByName.get(name) ?? null;
    const sessionId = r.session_id?.trim() || `session_resident_${name}`;
    let stateLabel = tr(locale, "待命", "Standby");
    let tone: Tone = "idle";
    if (live?.state.kind === "working") {
      stateLabel = tr(locale, `执行 #${live.state.task}`, `Working #${live.state.task}`);
      tone = "info";
    } else if (live?.state.kind === "waiting") {
      stateLabel = tr(locale, `协同 ${live.state.children.length}`, `Coordinating ${live.state.children.length}`);
      tone = "ok";
    } else if (live?.state.kind === "idle") {
      stateLabel = tr(locale, "常驻待命", "Ready");
      tone = "ok";
    } else if (live?.state.kind === "down") {
      stateLabel = tr(locale, "可唤醒恢复", "Resumable");
      tone = "warn";
    }
    cards.push({
      name,
      sessionId,
      missionId: bound?.id ?? null,
      missionTitle: bound ? missionName(bound) : null,
      placement: live?.remote || onlineNodes > 0 ? "remote" : "local",
      stateLabel,
      tone,
      resumableNodes: onlineNodes,
    });
  }
  return cards.sort((a, b) => (a.missionId ?? 9e9) - (b.missionId ?? 9e9) || a.name.localeCompare(b.name));
}

export interface ProjectResidentsBandProps {
  locale: Locale;
  residents?: readonly Resident[];
  missions?: readonly Mission[];
  liveResidents?: readonly LiveResidentSummary[];
  nodes: readonly NodeRow[] | null;
  query: string;
  onOpenAgent: (sessionId: string) => void;
  onOpenMission?: (missionId: number) => void;
}

export function ProjectResidentsBand(p: ProjectResidentsBandProps) {
  const { locale, query } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const cards = useMemo(
    () => deriveProjectResidents(p.residents, p.missions, p.liveResidents, p.nodes, locale),
    [p.residents, p.missions, p.liveResidents, p.nodes, locale],
  );
  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return q ? cards.filter((c) => `${c.name} ${c.sessionId} ${c.missionTitle ?? ""}`.toLowerCase().includes(q)) : cards;
  }, [cards, query]);
  if (cards.length === 0) return null;

  return (
    <section data-testid="swarm-project-residents" aria-label={t("项目常驻代理", "Project Residents")} className="space-y-2">
      <div className="flex flex-wrap items-center justify-between gap-2 px-0.5">
        <h2 className="flex items-center gap-1.5 text-caption font-semibold text-foreground">
          <Layers size={13} aria-hidden="true" className="text-muted-foreground" />
          <span>{t("项目常驻代理", "Project Residents")}</span>
          <span className="tnum font-normal text-faint-foreground">({filtered.length})</span>
        </h2>
        <span className="text-micro text-faint-foreground">
          {t("每 Mission 专属常驻 · 连续会话可跨算力节点完整恢复", "Per-mission resident · continuous cross-node portable session")}
        </span>
      </div>
      {filtered.length === 0 ? (
        <div className="rounded-card border border-dashed border-surface-border bg-surface/40 px-4 py-3 text-caption text-muted-foreground">
          {t("当前筛选下暂无匹配的项目常驻代理", "No project residents match this filter")}
        </div>
      ) : (
        <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-4">
          {filtered.map((card) => (
            <div
              key={card.name}
              data-project-resident={card.name}
              data-resident-session={card.sessionId}
              className="flex min-w-0 flex-col justify-between gap-2 rounded-card border border-surface-border bg-surface p-3 shadow-hairline transition-colors hover:border-foreground/20"
            >
              <div className="space-y-1">
                <div className="flex items-center justify-between gap-1.5">
                  <div className="flex min-w-0 items-center gap-1.5">
                    <span className="truncate text-caption font-semibold text-foreground">{card.name}</span>
                    {card.missionId !== null && (
                      <span className="shrink-0 rounded bg-surface-subtle px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                        M#{card.missionId}
                      </span>
                    )}
                  </div>
                  <ToneChip tone={card.tone}>{card.stateLabel}</ToneChip>
                </div>
                {card.missionTitle && (
                  <p className="line-clamp-1 text-micro font-medium text-foreground/90" title={card.missionTitle}>
                    {card.missionTitle}
                  </p>
                )}
                <p className="truncate font-mono text-[10px] text-faint-foreground" title={card.sessionId}>
                  {card.sessionId}
                </p>
              </div>
              <div className="flex items-center justify-between gap-2 border-t border-surface-border/60 pt-2 text-micro">
                <span className="inline-flex min-w-0 items-center gap-1 text-faint-foreground">
                  {card.placement === "remote" ? <Repeat size={11} className="shrink-0 text-success" /> : <Cpu size={11} className="shrink-0" />}
                  <span className="truncate">
                    {card.placement === "remote"
                      ? t(`跨节点恢复 (${card.resumableNodes} 节点)`, `Portable (${card.resumableNodes} nodes)`)
                      : t("本机常驻", "Local")}
                  </span>
                </span>
                <div className="flex shrink-0 items-center gap-2">
                  {card.missionId !== null && p.onOpenMission && (
                    <button type="button" onClick={() => p.onOpenMission?.(card.missionId!)} className={cx("rounded text-[11px] font-medium text-muted-foreground hover:text-foreground", FOCUS_RING)}>
                      {t("项目", "Mission")}
                    </button>
                  )}
                  <button type="button" onClick={() => p.onOpenAgent(card.sessionId)} className={cx("rounded text-[11px] font-medium text-info hover:underline", FOCUS_RING)}>
                    {t("会话 ↗", "Session ↗")}
                  </button>
                </div>
              </div>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}
