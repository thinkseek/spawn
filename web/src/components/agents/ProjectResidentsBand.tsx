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
  agentId: string;
  sessionId: string;
  missionId: number | null;
  missionTitle: string | null;
  charter: string | null;
  placement: "remote" | "local";
  stateKind: "working" | "waiting" | "idle" | "down";
  stateLabel: string;
  tone: Tone;
  activeTaskId: number | null;
  resumableNodes: number;
}

export function deriveProjectResidents(
  residents: readonly Resident[] | undefined,
  missions: readonly Mission[] | undefined,
  liveResidents: readonly LiveResidentSummary[] | undefined,
  nodes: readonly NodeRow[] | null | undefined,
  locale: Locale,
): ProjectResidentCardModel[] {
  const byMissionResident = new Map<string, Mission>();
  for (const m of missions ?? []) {
    if (m.state !== "active") continue;
    const resName = m.objectives?.resident?.trim();
    if (resName && !byMissionResident.has(resName)) {
      byMissionResident.set(resName, m);
    }
  }
  const liveByName = new Map<string, LiveResidentSummary>();
  for (const lr of liveResidents ?? []) {
    liveByName.set(lr.name, lr);
  }
  const onlineNodeCount = (nodes ?? []).filter((n) => n.state === "live").length;

  const approved = (residents ?? []).filter((r) => r.state === "approved" && r.name);
  const cards: ProjectResidentCardModel[] = [];

  for (const r of approved) {
    const name = r.name!.trim();
    if (!name || name === "ops") continue;
    const bound = byMissionResident.get(name) ?? null;
    const live = liveByName.get(name) ?? null;
    const sessionId = r.session_id?.trim() || `session_resident_${name}`;
    const agentId = r.agent_id?.trim() || `agent_resident_${name}`;
    const placement: "remote" | "local" = live?.remote || onlineNodeCount > 0 ? "remote" : "local";

    let stateKind: ProjectResidentCardModel["stateKind"] = "idle";
    let stateLabel = tr(locale, "待命", "Standby");
    let tone: Tone = "idle";
    let activeTaskId: number | null = null;

    if (live?.state.kind === "working") {
      stateKind = "working";
      activeTaskId = live.state.task;
      stateLabel = tr(locale, `执行 #${live.state.task}`, `Working #${live.state.task}`);
      tone = "info";
    } else if (live?.state.kind === "waiting") {
      stateKind = "waiting";
      stateLabel = tr(
        locale,
        `协同 ${live.state.children.length} 子任务`,
        `Coordinating ${live.state.children.length}`,
      );
      tone = "ok";
    } else if (live?.state.kind === "idle") {
      stateKind = "idle";
      stateLabel = tr(locale, "常驻待命", "Resident Ready");
      tone = "ok";
    } else if (live?.state.kind === "down") {
      stateKind = "down";
      stateLabel = tr(locale, "可唤醒恢复", "Resumable");
      tone = "warn";
    }

    cards.push({
      name,
      agentId,
      sessionId,
      missionId: bound?.id ?? null,
      missionTitle: bound ? missionName(bound) : null,
      charter: r.charter?.trim() || null,
      placement,
      stateKind,
      stateLabel,
      tone,
      activeTaskId,
      resumableNodes: onlineNodeCount,
    });
  }

  return cards.sort((a, b) => {
    const am = a.missionId ?? Number.MAX_SAFE_INTEGER;
    const bm = b.missionId ?? Number.MAX_SAFE_INTEGER;
    return am - bm || a.name.localeCompare(b.name);
  });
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
    const needle = query.trim().toLowerCase();
    if (!needle) return cards;
    return cards.filter((c) =>
      [c.name, c.sessionId, c.missionTitle ?? "", c.charter ?? "", c.stateLabel]
        .join(" ")
        .toLowerCase()
        .includes(needle),
    );
  }, [cards, query]);

  if (cards.length === 0) return null;

  return (
    <section
      data-testid="swarm-project-residents"
      aria-label={t("项目常驻代理", "Project Residents")}
      className="space-y-2"
    >
      <div className="flex flex-wrap items-center justify-between gap-2 px-0.5">
        <h2 className="flex items-center gap-1.5 text-caption font-semibold text-foreground">
          <Layers size={13} aria-hidden="true" className="text-muted-foreground" />
          <span>{t("项目常驻代理", "Project Residents")}</span>
          <span className="tnum font-normal text-faint-foreground">({filtered.length})</span>
        </h2>
        <span className="text-micro text-faint-foreground">
          {t(
            "每个 Mission 专属常驻代理 · 独立连续会话，可跨算力节点完整恢复记忆与历史",
            "Per-mission dedicated resident · continuous session with cross-node portable resume",
          )}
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
              <div className="space-y-1.5">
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

                <div className="flex flex-wrap items-center gap-1.5 font-mono text-[10px] text-faint-foreground">
                  <span className="truncate" title={card.sessionId}>
                    {card.sessionId}
                  </span>
                </div>
              </div>

              <div className="flex items-center justify-between gap-2 border-t border-surface-border/60 pt-2 text-micro">
                <span className="inline-flex min-w-0 items-center gap-1 text-faint-foreground">
                  {card.placement === "remote" ? (
                    <Repeat size={11} aria-hidden="true" className="shrink-0 text-success" />
                  ) : (
                    <Cpu size={11} aria-hidden="true" className="shrink-0" />
                  )}
                  <span className="truncate">
                    {card.placement === "remote"
                      ? t(
                          `跨节点恢复 (${card.resumableNodes} 节点)`,
                          `Portable (${card.resumableNodes} nodes)`,
                        )
                      : t("本机常驻", "Local resident")}
                  </span>
                </span>
                <div className="flex shrink-0 items-center gap-2">
                  {card.missionId !== null && p.onOpenMission && (
                    <button
                      type="button"
                      onClick={() => p.onOpenMission?.(card.missionId!)}
                      className={cx(
                        "rounded text-[11px] font-medium text-muted-foreground hover:text-foreground",
                        FOCUS_RING,
                      )}
                    >
                      {t("项目", "Mission")}
                    </button>
                  )}
                  <button
                    type="button"
                    onClick={() => p.onOpenAgent(card.sessionId)}
                    className={cx(
                      "rounded text-[11px] font-medium text-info hover:underline",
                      FOCUS_RING,
                    )}
                  >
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
