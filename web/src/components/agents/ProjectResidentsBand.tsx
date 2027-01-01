import { Cpu, Layers, Repeat } from "lucide-react";
import { useMemo, useState } from "react";
import type { Home } from "../../homeModel.ts";
import type { Locale } from "../../i18n.ts";
import type { Mission, Resident } from "../../missions.ts";
import type { NodeRow } from "../../nodes.ts";
import { missionName } from "../../ordering.ts";
import { FOCUS_RING, ToneChip, type Tone, cx, tr } from "../ui";
import { SWARM_RESIDENT_PREVIEW_CAP } from "./swarmScale.ts";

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

export function humanizeResidentSession(
  sessionId: string,
  name: string,
  locale: Locale,
): string | null {
  const trimmed = sessionId.trim();
  if (!trimmed || trimmed === `session_resident_${name}`) return null;
  const stripped = trimmed
    .replace(/^session_resident_/i, "")
    .replace(/^session_/i, "")
    .replace(/[_-]+/g, " ")
    .trim();
  if (!stripped || stripped.toLowerCase() === name.trim().toLowerCase()) return null;
  return tr(locale, `专属会话 · ${stripped}`, `Session · ${stripped}`);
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
    const kind = live?.state.kind;
    const [stateLabel, tone]: [string, Tone] =
      kind === "working"
        ? [tr(locale, `执行 #${live!.state.kind === "working" ? live!.state.task : ""}`, `Working #${live!.state.kind === "working" ? live!.state.task : ""}`), "info"]
        : kind === "waiting"
          ? [tr(locale, `协同 ${live!.state.kind === "waiting" ? live!.state.children.length : 0}`, `Coordinating`), "ok"]
          : kind === "idle"
            ? [tr(locale, "常驻待命", "Ready"), "ok"]
            : kind === "down"
              ? [tr(locale, "可唤醒恢复", "Resumable"), "warn"]
              : [tr(locale, "待命", "Standby"), "idle"];
    cards.push({
      name,
      sessionId: r.session_id?.trim() || `session_resident_${name}`,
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

export function ProjectResidentsBand(p: {
  locale: Locale;
  residents?: readonly Resident[];
  missions?: readonly Mission[];
  liveResidents?: readonly LiveResidentSummary[];
  nodes: readonly NodeRow[] | null;
  query: string;
  onOpenAgent: (sessionId: string) => void;
  onOpenMission?: (missionId: number) => void;
}) {
  const t = (zh: string, en: string) => tr(p.locale, zh, en);
  const cards = useMemo(
    () => deriveProjectResidents(p.residents, p.missions, p.liveResidents, p.nodes, p.locale),
    [p.residents, p.missions, p.liveResidents, p.nodes, p.locale],
  );
  const q = p.query.trim().toLowerCase();
  const filtered = q ? cards.filter((c) => `${c.name} ${c.sessionId} ${c.missionTitle ?? ""}`.toLowerCase().includes(q)) : cards;
  const [expanded, setExpanded] = useState(false);
  if (cards.length === 0) return null;
  const visible = expanded || q.length > 0 ? filtered : filtered.slice(0, SWARM_RESIDENT_PREVIEW_CAP);
  const hiddenCount = filtered.length - visible.length;

  return (
    <section data-testid="swarm-project-residents" aria-label={t("项目常驻代理", "Project Residents")} className="space-y-2">
      <div className="flex flex-wrap items-center justify-between gap-2 px-0.5">
        <h2 className="flex items-center gap-1.5 text-caption font-semibold text-foreground">
          <Layers size={13} aria-hidden="true" className="text-muted-foreground" />
          <span>{t("项目常驻代理", "Project Residents")}</span>
          <span className="tnum font-normal text-faint-foreground">({filtered.length})</span>
        </h2>
        <span className="text-micro text-faint-foreground">
          {t("每项目专属常驻 · 连续会话可跨算力节点完整恢复", "Per-mission resident · continuous cross-node portable session")}
        </span>
      </div>
      <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-4">
        {visible.map((card) => (
          <div key={card.name} data-project-resident={card.name} data-resident-session={card.sessionId} className="flex min-w-0 flex-col justify-between gap-2 rounded-card border border-surface-border bg-surface p-3 shadow-hairline hover:border-foreground/20">
            <div className="space-y-1">
              <div className="flex items-center justify-between gap-1.5">
                <div className="flex min-w-0 items-center gap-1.5">
                  <span className="truncate text-caption font-semibold text-foreground">{card.name}</span>
                  {card.missionId !== null && <span className="shrink-0 rounded-chip bg-inset px-1.5 py-0.5 font-mono text-micro text-muted-foreground">M#{card.missionId}</span>}
                </div>
                <ToneChip tone={card.tone}>{card.stateLabel}</ToneChip>
              </div>
              {card.missionTitle && <p className="line-clamp-1 text-micro font-medium text-foreground/90" title={card.missionTitle}>{card.missionTitle}</p>}
              {(() => {
                const sessionHint =
                  humanizeResidentSession(card.sessionId, card.name, p.locale) ??
                  (!card.missionTitle
                    ? t("专属常驻会话 · 待绑定项目", "Dedicated resident session · no active mission")
                    : null);
                return sessionHint ? (
                  <p className="truncate text-micro text-faint-foreground" title={card.sessionId}>
                    {sessionHint}
                  </p>
                ) : null;
              })()}
            </div>
            <div className="flex items-center justify-between gap-2 border-t border-surface-border/60 pt-2 text-micro">
              <span className="inline-flex min-w-0 items-center gap-1 text-faint-foreground">
                {card.placement === "remote" ? <Repeat size={11} className="shrink-0 text-success" /> : <Cpu size={11} className="shrink-0" />}
                <span className="truncate">{card.placement === "remote" ? t(`跨节点恢复 (${card.resumableNodes} 节点)`, `Portable (${card.resumableNodes} nodes)`) : t("本机常驻", "Local")}</span>
              </span>
              <div className="flex shrink-0 items-center gap-2">
                {card.missionId !== null && p.onOpenMission && (
                  <button
                    type="button"
                    onClick={() => p.onOpenMission?.(card.missionId!)}
                    className={cx(
                      "rounded text-[11px] font-medium text-muted-foreground hover:text-foreground pointer-coarse:inline-flex pointer-coarse:min-h-[44px] pointer-coarse:min-w-[44px] pointer-coarse:items-center pointer-coarse:justify-center pointer-coarse:px-2",
                      FOCUS_RING,
                    )}
                  >
                    {t("项目", "Mission")}
                  </button>
                )}
                <button
                  type="button"
                  title={t(`打开常驻会话 (${card.sessionId})`, `Open resident session (${card.sessionId})`)}
                  onClick={() => p.onOpenAgent(card.sessionId)}
                  className={cx(
                    "rounded text-[11px] font-medium text-info hover:underline pointer-coarse:inline-flex pointer-coarse:min-h-[44px] pointer-coarse:min-w-[44px] pointer-coarse:items-center pointer-coarse:justify-center pointer-coarse:px-2",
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
      {(hiddenCount > 0 || (expanded && filtered.length > SWARM_RESIDENT_PREVIEW_CAP)) && (
        <div className="flex justify-center pt-0.5">
          <button type="button" data-testid="residents-expand-toggle" onClick={() => setExpanded((v) => !v)} className={cx("inline-flex h-7 items-center gap-1.5 rounded-control border border-surface-border bg-surface px-3 text-micro font-medium text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11", FOCUS_RING)}>
            {hiddenCount > 0 ? t(`展开其余 ${hiddenCount} 个项目常驻`, `Show ${hiddenCount} more project residents`) : t("收起项目常驻", "Collapse project residents")}
          </button>
        </div>
      )}
    </section>
  );
}
