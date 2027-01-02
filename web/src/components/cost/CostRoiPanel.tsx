import { Fragment, useState } from "react";
import { Activity, AlertTriangle, ArrowUpRight, ChevronDown, ChevronRight, Cpu, Layers, ShieldAlert, Target, TrendingUp } from "lucide-react";
import {
  compactCount,
  costRoiWindow,
  formatUsd,
  type CostAnswer,
  type CostRoiSnapshot,
  type ModelCostTier,
  type RoiCaseRef,
  type RoiHealth,
  type RoiTier,
} from "../../cost.ts";
import { Badge, type BadgeTone } from "../ui/badge";
import { CAPS_LABEL, Card, CardHeader, FOCUS_RING, FoldSection, cx, useLocale } from "../ui";

const pct = (part: number, total: number) => (total > 0 ? Math.round((part * 100) / total) : 0);

function healthMeta(health: RoiHealth, t: (zh: string, en: string) => string): { tone: BadgeTone; text: string } {
  if (health.kind === "Healthy") return { tone: "success", text: t("效率健康", "Healthy") };
  if (health.kind === "Watch") return { tone: "warning", text: t(`可优化 · ${health.alerts} 项`, `Watch · ${health.alerts}`) };
  return { tone: "danger", text: t(`需收口 · ${health.alerts} 项`, `Needs trim · ${health.alerts}`) };
}

function roiTierMeta(tier: RoiTier, t: (zh: string, en: string) => string): { tone: BadgeTone; text: string } {
  switch (tier.kind) {
    case "High": return { tone: "success", text: t("高性价比", "High ROI") };
    case "Medium": return { tone: "warning", text: t("可优化", "Optimizable") };
    case "Low": return { tone: "danger", text: t("耗量偏高", "High spend") };
    case "Overhead": return { tone: "neutral", text: t("保障 / 审计", "Ops / Audit") };
  }
}

function modelTierMeta(tier: ModelCostTier, multX10: number, t: (zh: string, en: string) => string): { tone: BadgeTone; text: string } {
  switch (tier.kind) {
    case "Free": return { tone: "success", text: t("免费 $0", "Free") };
    case "CheapPlan": return { tone: "success", text: t(`低倍 ${(multX10 / 10).toFixed(1)}×`, `Low ${(multX10 / 10).toFixed(1)}×`) };
    case "ScarceQuota": return { tone: "warning", text: t("5h 订阅额", "5h quota") };
    case "HighMult": return { tone: "danger", text: t(`高倍 ${(multX10 / 10).toFixed(1)}×`, `High ${(multX10 / 10).toFixed(1)}×`) };
    case "Retired": return { tone: "neutral", text: t("历史 / 限额", "Legacy") };
  }
}

function CaseList({ cases, emptyText }: { cases: RoiCaseRef[]; emptyText: string }) {
  if (!cases.length) return <p className="text-micro text-faint-foreground">{emptyText}</p>;
  return (
    <ul className="space-y-1.5">
      {cases.map((c, i) => (
        <li key={i} className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-0.5 rounded bg-inset/60 px-2.5 py-1.5 text-micro">
          <span className="min-w-0 flex-1 truncate font-medium text-foreground" title={c.title}>{c.title}</span>
          <span className="tnum flex shrink-0 flex-wrap items-center gap-2 font-mono text-muted-foreground">
            <span>{c.model}</span>
            <strong className="text-foreground">{compactCount(c.tokens)}</strong>
            <span>{c.calls} 步</span>
            {c.detail && <span className="hidden text-faint-foreground sm:inline">· {c.detail}</span>}
          </span>
        </li>
      ))}
    </ul>
  );
}

type AnomalyFilter = "all" | "marathon" | "bloat" | "gpt62";

export function CostRoiPanel({
  snapshot,
  windowId,
  costData = null,
  fleetTokens = 0,
  fleetNodes = 0,
  onOpenOverview,
  onSelectMission,
}: {
  snapshot: CostRoiSnapshot | null;
  windowId: string;
  costData?: CostAnswer | null;
  fleetTokens?: number;
  fleetNodes?: number;
  onOpenOverview?: () => void;
  onSelectMission?: (missionId: number) => void;
}) {
  const { locale, t } = useLocale();
  const [openDir, setOpenDir] = useState<string | null>(null);
  const [openModel, setOpenModel] = useState<string | null>(null);
  const [anomalyTab, setAnomalyTab] = useState<AnomalyFilter>("all");
  const win = costRoiWindow(snapshot, windowId);
  if (!snapshot || !win) {
    const note = t(
      "尚无研发线程 ROI 快照 · 定时分析推送后自动呈现（零 LLM 消耗）",
      "No thread ROI snapshot yet · populates automatically on the next analyzer push (zero LLM cost)",
    );
    return (
      <section data-testid="cost-roi-empty" className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1 rounded-card border border-surface-border bg-surface px-3.5 py-2.5 shadow-hairline">
        <Activity size={14} className="shrink-0 text-faint-foreground" aria-hidden="true" />
        <span className="text-caption font-semibold text-foreground">{t("投入产出与效率分析", "Spend Efficiency & ROI")}</span>
        <span className="order-last w-full text-caption text-muted-foreground sm:order-none sm:w-auto sm:min-w-0 sm:flex-1 sm:truncate" title={note}>{note}</span>
        <Badge tone="neutral" className="ml-auto sm:ml-0">{t("等待推送", "Awaiting push")}</Badge>
      </section>
    );
  }

  const hm = healthMeta(win.health, t);
  const winLabel = windowId === "24h" ? t("近 24 小时", "Last 24h") : t("近 7 天", "Last 7d");
  const when = snapshot.generated_at_ms
    ? new Date(snapshot.generated_at_ms).toLocaleString(locale === "zh" ? "zh-CN" : "en-US", {
        month: "short",
        day: "numeric",
        hour: "2-digit",
        minute: "2-digit",
      })
    : "—";
  const freePct = pct(win.free_cheap_tokens, win.matched_tokens);
  const scarcePct = Math.max(0, 100 - freePct);
  const gpt = win.gpt62;
  const gptArkShare = pct(gpt.total_ark_weighted, win.ark_weighted_tokens);
  const misuseCases = gpt.cases.filter((c) => c.role_tag === "常规误用");
  const anomalyCount = win.marathons.length + win.tool_bloat.length + misuseCases.length;
  const hasArkQuota = win.models.some((m) => m.ark_weighted_tokens > 0);
  const topScarceModel = win.models.find((m) => m.tier.kind === "HighMult" || m.tier.kind === "ScarceQuota") ?? win.models[0] ?? null;
  const tokPerPr = win.total_merged_prs > 0 ? Math.round(win.matched_tokens / win.total_merged_prs) : null;
  const covPct = fleetTokens > 0 ? Math.min(100, pct(win.matched_tokens, fleetTokens)) : null;
  const trend = snapshot.daily_trend ?? [];
  const maxDayTok = Math.max(1, ...trend.map((d) => d.matched_tokens));
  const maxArch = Math.max(1, ...win.archetypes.map((a) => a.free_cheap_tokens + a.scarce_tokens));

  // Spawn ledger facts (from the same /api/cost response) to bridge Ledger <-> Thread ROI directly.
  const spawnLanded = costData?.landed ?? 0;
  const spawnUsd = costData?.total.usd ?? null;
  const spawnPerLanding = costData?.usd_per_landing ?? null;
  const ownerCash = costData?.billing_tiers?.owner_cash_estimated_usd ?? null;
  const activeMissions = (costData?.missions ?? []).filter((m) => m.usd > 0 || (m.landed ?? 0) > 0).slice(0, 6);

  const leverTile =
    gpt.total_raw_tokens > 0
      ? {
          k: t("GPT-6.2 占套餐", "GPT-6.2 plan share"),
          v: `${gptArkShare}%`,
          sub: t(`原始 ${compactCount(gpt.total_raw_tokens)} · 误用 ${gpt.routine_misuse_pct}%`, `raw ${compactCount(gpt.total_raw_tokens)} · misuse ${gpt.routine_misuse_pct}%`),
          tone: gpt.routine_misuse_pct >= 25 ? "text-destructive" : "text-foreground",
        }
      : topScarceModel
        ? {
            k: t("头号消耗模型", "Top token consumer"),
            v: `${topScarceModel.share_pct}%`,
            sub: `${topScarceModel.model.split(" (")[0]} · ${compactCount(topScarceModel.total_tokens)}`,
            tone: topScarceModel.tier.kind === "Free" || topScarceModel.tier.kind === "CheapPlan" ? "text-success" : "text-foreground",
          }
        : {
            k: t("高倍模型消耗", "High-mult spend"),
            v: "0%",
            sub: t("本窗口无高倍消耗", "No high-mult spend"),
            tone: "text-success",
          };

  return (
    <div data-testid="cost-roi-panel" className="flex flex-col gap-4">
      <Card className="min-w-0">
        <CardHeader
          icon={<Activity size={14} />}
          title={t(`投入产出诊断（${winLabel}）`, `Spend Efficiency & ROI (${winLabel})`)}
          meta={
            <span className="tnum flex flex-wrap items-center gap-2 text-caption text-muted-foreground">
              <Badge tone={hm.tone} className="shrink-0">{hm.text}</Badge>
              <span>{t(`更新于 ${when}`, `Updated ${when}`)}</span>
            </span>
          }
        />
        <div className="space-y-3.5 p-4">
          {(() => {
            const clauses = win.summary.split(/[；;]\s*/).filter(Boolean);
            return clauses.length > 1 ? (
              <div className="flex max-w-prose flex-col gap-1">
                <p className="text-body font-medium text-pretty text-foreground">{clauses[0]}</p>
                <p className="text-caption text-pretty text-muted-foreground">{clauses.slice(1).join(" · ")}</p>
              </div>
            ) : (
              <p className="max-w-prose text-body font-medium text-pretty text-foreground">{win.summary}</p>
            );
          })()}

          {/* Two-layer scope bridge: reconciles Cost Overview (fleet ledger) with Thread ROI (n252 PR delivery). */}
          <div className="grid grid-cols-1 gap-2.5 md:grid-cols-2">
            <div className="flex min-w-0 items-center justify-between gap-3 rounded-control border border-surface-border bg-inset/35 px-3.5 py-2.5">
              <div className="min-w-0">
                <div className={CAPS_LABEL}>{t("① 账本总览口径（全舰队任务花费）", "1. Fleet Ledger (Overview tab)")}</div>
                <div className="tnum mt-1 text-caption text-foreground">
                  {spawnUsd !== null ? (
                    <>
                      <strong>{formatUsd(spawnUsd)}</strong>
                      {ownerCash !== null && (
                        <span className="text-muted-foreground"> · {t(`现金估算 ${formatUsd(ownerCash)}`, `cash ${formatUsd(ownerCash)}`)}</span>
                      )}
                      <span className="text-muted-foreground">
                        {" · "}
                        {spawnLanded > 0
                          ? t(`落地 ${spawnLanded} 次（均 ${formatUsd(spawnPerLanding)}/次）`, `${spawnLanded} landed (${formatUsd(spawnPerLanding)}/ea)`)
                          : t("本窗无自动落地", "0 landed in window")}
                      </span>
                    </>
                  ) : (
                    <span className="text-muted-foreground">{t(`${fleetNodes} 节点上报 ${compactCount(fleetTokens)} tok`, `${fleetNodes} nodes · ${compactCount(fleetTokens)} tok`)}</span>
                  )}
                </div>
              </div>
              {onOpenOverview && (
                <button
                  type="button"
                  onClick={onOpenOverview}
                  className={cx("sp-touch-hit inline-flex h-6 shrink-0 items-center gap-1 rounded-control px-1.5 text-micro font-medium text-accent-ink hover:underline pointer-coarse:h-7", FOCUS_RING)}
                >
                  <span>{t("看分账", "Ledger")}</span>
                  <ArrowUpRight size={12} aria-hidden="true" />
                </button>
              )}
            </div>
            <div className="flex min-w-0 items-center justify-between gap-3 rounded-control border border-surface-border bg-inset/35 px-3.5 py-2.5">
              <div className="min-w-0">
                <div className={CAPS_LABEL}>{t("② 研发线程口径（本机 T3 线程 → Git 交付）", "2. Dev Threads (T3 sessions → Git PRs)")}</div>
                <div className="tnum mt-1 text-caption text-foreground">
                  <strong>{compactCount(win.matched_tokens)} tok</strong>
                  <span className="text-muted-foreground">
                    {" · "}
                    {t(`${win.threads_analyzed} 线程 → ${win.total_merged_prs} PR/提交`, `${win.threads_analyzed} threads → ${win.total_merged_prs} PRs`)}
                    {covPct !== null ? t(` · 覆盖全网 ${covPct}%`, ` · ${covPct}% of fleet`) : ""}
                  </span>
                </div>
              </div>
            </div>
          </div>

          <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
            {[
              {
                k: t("单位交付成本", "Cost per delivery"),
                v: spawnPerLanding !== null ? `${formatUsd(spawnPerLanding)}/落地` : tokPerPr !== null ? `${compactCount(tokPerPr)}/PR` : "—",
                sub:
                  tokPerPr !== null
                    ? t(`研发均耗 ${compactCount(tokPerPr)} tok/PR（${win.total_merged_prs} 次交付）`, `dev avg ${compactCount(tokPerPr)} tok/PR (${win.total_merged_prs} PRs)`)
                    : t(`${win.threads_analyzed} 个活跃研发线程`, `${win.threads_analyzed} active dev threads`),
                tone: "text-foreground",
              },
              {
                k: t("免费 / 低倍算力占比", "Free & low-cost share"),
                v: `${freePct}%`,
                sub: t(`稀缺订阅/高倍占 ${scarcePct}%（${compactCount(win.scarce_tokens)}）`, `scarce/high ${scarcePct}% (${compactCount(win.scarce_tokens)})`),
                tone: freePct >= 75 ? "text-success" : freePct >= 45 ? "text-warning" : "text-destructive",
              },
              leverTile,
              {
                k: t("可收口浪费热点", "Actionable waste"),
                v: anomalyCount === 0 ? t("0项", "0") : t(`${anomalyCount}项`, `${anomalyCount}`),
                sub:
                  anomalyCount === 0
                    ? t("无超长上下文或工具刷屏", "No marathons or tool bloat")
                    : t(`${win.marathons.length} 超长上下文 · ${win.tool_bloat.length} 刷屏 · ${misuseCases.length} 误用`, `${win.marathons.length} marathons · ${win.tool_bloat.length} bloat · ${misuseCases.length} misuse`),
                tone: anomalyCount > 0 ? "text-warning" : "text-success",
              },
            ].map((tile) => (
              <div key={tile.k} className="min-w-0 rounded-control border border-surface-border bg-inset/40 p-3">
                <div className="truncate text-micro text-muted-foreground">{tile.k}</div>
                <div className={cx("tnum mt-1 truncate font-mono text-title font-semibold", tile.tone)} title={tile.v}>{tile.v}</div>
                <div className="tnum mt-0.5 text-micro leading-snug text-faint-foreground" title={tile.sub}>{tile.sub}</div>
              </div>
            ))}
          </div>

          {win.actions.length > 0 && (
            <div className="rounded-control border border-surface-border bg-inset/30 px-3.5 py-2.5">
              <div className={cx("mb-1.5", CAPS_LABEL)}>{t("最值得立刻做的优化", "Top actions to cut waste")}</div>
              <ol className="list-decimal space-y-1 pl-4 text-caption text-foreground">
                {win.actions.map((act, idx) => <li key={idx} className="break-words">{act}</li>)}
              </ol>
            </div>
          )}
        </div>
      </Card>

      {/* Spawn Mission ROI bridge (directly wired to /api/cost missions!) */}
      {activeMissions.length > 0 && (
        <Card className="min-w-0" data-testid="cost-roi-missions">
          <CardHeader
            icon={<Target size={14} />}
            title={t("Spawn 活跃项目投入产出", "Spawn Active Projects ROI")}
            meta={<span className="tnum text-micro text-faint-foreground">{t(`按 ${winLabel} 支出排序`, `Sorted by ${winLabel} spend`)}</span>}
          />
          <div className="grid grid-cols-1 gap-2.5 p-4 sm:grid-cols-2 lg:grid-cols-3">
            {activeMissions.map((m) => (
              <div key={m.mission} className="flex min-w-0 flex-col justify-between gap-2 rounded-control border border-surface-border bg-inset/30 p-3">
                <div className="flex min-w-0 items-baseline justify-between gap-2">
                  <span className="min-w-0 truncate text-caption font-medium text-foreground" title={m.name ?? `#${m.mission}`}>
                    <span className="font-mono text-muted-foreground">#{m.mission}</span> {m.name ?? t(`项目 #${m.mission}`, `Mission #${m.mission}`)}
                  </span>
                  <strong className="tnum shrink-0 font-mono text-caption text-foreground">{formatUsd(m.usd)}</strong>
                </div>
                <div className="tnum flex flex-wrap items-center justify-between gap-2 text-micro text-muted-foreground">
                  <span>
                    {(m.landed ?? 0) > 0
                      ? t(`落地 ${m.landed} 次 · ${formatUsd(m.usd_per_landing ?? null)}/次`, `${m.landed} landed · ${formatUsd(m.usd_per_landing ?? null)}/ea`)
                      : t("本窗暂无落地", "0 landed in window")}
                  </span>
                  <span className="flex items-center gap-2.5">
                    {onSelectMission && (
                      <button
                        type="button"
                        onClick={() => onSelectMission(m.mission)}
                        className={cx("sp-touch-hit inline-flex h-6 items-center rounded-control px-1 font-medium text-accent-ink hover:underline pointer-coarse:h-7", FOCUS_RING)}
                      >
                        {t("账本明细", "Ledger")}
                      </button>
                    )}
                    <a href={`#/missions?mission=${m.mission}`} className={cx("sp-touch-hit inline-flex h-6 items-center rounded-control px-1 text-muted-foreground hover:text-foreground hover:underline pointer-coarse:h-7", FOCUS_RING)}>
                      {t("项目页", "Project")}
                    </a>
                  </span>
                </div>
              </div>
            ))}
          </div>
        </Card>
      )}

      <Card className="min-w-0">
        <CardHeader
          icon={<Layers size={14} />}
          title={t("业务方向投入与产出", "Workstream Spend vs PRs")}
          meta={<span className="tnum text-micro text-faint-foreground">{t(`${win.directions.length} 个方向 · 共 ${win.total_merged_prs} PR/提交`, `${win.directions.length} workstreams · ${win.total_merged_prs} PRs`)}</span>}
        />
        <ul className="divide-y divide-border/50 md:hidden">
          {win.directions.map((d) => {
            const fp = pct(d.free_cheap_tokens, d.total_tokens);
            const rt = roiTierMeta(d.roi_tier, t);
            const open = openDir === d.id;
            return (
              <li key={d.id} className="min-w-0">
                <button
                  type="button"
                  aria-expanded={open}
                  onClick={() => setOpenDir(open ? null : d.id)}
                  className={cx("flex w-full min-w-0 flex-col gap-1.5 px-4 py-3 text-left transition-colors hover:bg-surface-hover", FOCUS_RING)}
                >
                  <div className="flex min-w-0 items-center justify-between gap-2">
                    <span className="flex min-w-0 items-center gap-1.5 text-caption font-medium text-foreground">
                      {open ? <ChevronDown size={13} className="shrink-0 text-muted-foreground" /> : <ChevronRight size={13} className="shrink-0 text-muted-foreground" />}
                      <span className="min-w-0 truncate" title={d.label}>{d.label}</span>
                      <span className="tnum shrink-0 font-mono text-micro font-normal text-faint-foreground">({d.threads})</span>
                    </span>
                    <Badge tone={rt.tone} className="shrink-0">{rt.text}</Badge>
                  </div>
                  <div className="tnum flex flex-wrap items-center justify-between gap-x-3 gap-y-1 font-mono text-micro">
                    <span className="flex items-center gap-2 text-foreground">
                      <span>{compactCount(d.total_tokens)} <span className={fp >= 70 ? "text-success" : fp < 45 ? "text-destructive" : "text-warning"}>({fp}%)</span></span>
                      <span className="flex h-2 w-16 overflow-hidden rounded-full bg-inset ring-1 ring-inset ring-surface-border/40">
                        {fp > 0 && <span className="h-full bg-success" style={{ width: `${fp}%` }} />}
                        {fp < 100 && <span className="h-full bg-destructive" style={{ width: `${100 - fp}%` }} />}
                      </span>
                    </span>
                    <span className="text-foreground">
                      {d.merged_prs > 0 ? `${d.merged_prs} PR · ${compactCount(d.tokens_per_pr)}/PR` : <span className="text-faint-foreground">{t("间接产出", "Indirect")}</span>}
                    </span>
                  </div>
                  {d.model_mix && <div className="min-w-0 truncate text-micro text-muted-foreground" title={d.model_mix}>{d.model_mix}</div>}
                </button>
                {open && <div className="bg-inset/20 px-4 py-2.5"><CaseList cases={d.top_cases} emptyText={t("无样本", "No threads")} /></div>}
              </li>
            );
          })}
        </ul>
        <div className="hidden overflow-x-auto md:block">
          <table className="w-full border-collapse text-left text-caption">
            <thead>
              <tr className="border-b border-surface-border text-micro text-faint-foreground">
                <th className="px-4 py-2 font-medium">{t("业务方向", "Workstream")}</th>
                <th className="whitespace-nowrap px-3 py-2 font-medium">{t("评价", "Status")}</th>
                <th className="whitespace-nowrap px-3 py-2 text-right font-medium">{t("消耗 & 低成本占比", "Tokens & Free%")}</th>
                <th className="whitespace-nowrap px-3 py-2 text-right font-medium">{t("合并产出 / 均耗", "PRs & Tok/PR")}</th>
                <th className="px-4 py-2 font-medium">{t("主力模型", "Primary Models")}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border/50">
              {win.directions.map((d) => {
                const fp = pct(d.free_cheap_tokens, d.total_tokens);
                const rt = roiTierMeta(d.roi_tier, t);
                const open = openDir === d.id;
                return (
                  <Fragment key={d.id}>
                    <tr className="cursor-pointer hover:bg-surface-hover" onClick={() => setOpenDir(open ? null : d.id)}>
                      <td className="px-4 py-2 font-medium text-foreground">
                        <span className="inline-flex items-center gap-1.5">
                          {open ? <ChevronDown size={13} className="shrink-0 text-muted-foreground" /> : <ChevronRight size={13} className="shrink-0 text-muted-foreground" />}
                          <span>{d.label}</span>
                          <span className="tnum font-mono text-micro font-normal text-faint-foreground">({d.threads})</span>
                        </span>
                      </td>
                      <td className="whitespace-nowrap px-3 py-2"><Badge tone={rt.tone} className="shrink-0">{rt.text}</Badge></td>
                      <td className="tnum whitespace-nowrap px-3 py-2 text-right font-mono">
                        <div className="text-foreground">{compactCount(d.total_tokens)} <span className={fp >= 70 ? "text-success" : fp < 45 ? "text-destructive" : "text-warning"}>({fp}%)</span></div>
                        <div className="ml-auto mt-1 flex h-2 w-28 overflow-hidden rounded-full bg-inset ring-1 ring-inset ring-surface-border/40">
                          {fp > 0 && <span className="h-full bg-success" style={{ width: `${fp}%` }} />}
                          {fp < 100 && <span className="h-full bg-destructive" style={{ width: `${100 - fp}%` }} />}
                        </div>
                      </td>
                      <td className="tnum whitespace-nowrap px-3 py-2 text-right font-mono text-foreground">
                        {d.merged_prs > 0 ? `${d.merged_prs} PR · ${compactCount(d.tokens_per_pr)}/PR` : <span className="text-faint-foreground">{t("间接产出", "Indirect")}</span>}
                      </td>
                      <td className="max-w-[280px] truncate px-4 py-2 text-muted-foreground" title={d.model_mix}>{d.model_mix}</td>
                    </tr>
                    {open && (
                      <tr className="bg-inset/20"><td colSpan={5} className="px-4 py-2.5"><CaseList cases={d.top_cases} emptyText={t("无样本", "No threads")} /></td></tr>
                    )}
                  </Fragment>
                );
              })}
            </tbody>
          </table>
        </div>
      </Card>

      <Card className="min-w-0">
        <CardHeader
          icon={<Cpu size={14} />}
          title={t("模型分流与通道占比", "Model Routing & Channel Mix")}
          meta={
            gpt.total_raw_tokens > 0 ? (
              <span className="tnum text-micro text-muted-foreground">
                {t(`GPT-6.2 用途：复核 ${gpt.micro_review_pct}% · 硬骨头 ${gpt.hard_p0_pct}% · 误用 ${gpt.routine_misuse_pct}%`, `GPT-6.2: review ${gpt.micro_review_pct}% · P0 ${gpt.hard_p0_pct}% · misuse ${gpt.routine_misuse_pct}%`)}
              </span>
            ) : undefined
          }
        />
        <ul className="divide-y divide-border/50 md:hidden">
          {win.models.map((m) => {
            const mt = modelTierMeta(m.tier, m.multiplier_x10, t);
            const open = openModel === m.model;
            return (
              <li key={m.model} className="min-w-0">
                <button
                  type="button"
                  aria-expanded={open}
                  onClick={() => setOpenModel(open ? null : m.model)}
                  className={cx("flex w-full min-w-0 flex-col gap-1.5 px-4 py-3 text-left transition-colors hover:bg-surface-hover", FOCUS_RING)}
                >
                  <div className="flex min-w-0 items-center justify-between gap-2">
                    <span className="flex min-w-0 items-center gap-1.5 text-caption font-medium text-foreground">
                      {open ? <ChevronDown size={13} className="shrink-0 text-muted-foreground" /> : <ChevronRight size={13} className="shrink-0 text-muted-foreground" />}
                      <span className="min-w-0 truncate" title={m.model}>{m.model}</span>
                    </span>
                    <Badge tone={mt.tone} className="shrink-0">{mt.text}</Badge>
                  </div>
                  <div className="tnum flex flex-wrap items-center justify-between gap-x-3 gap-y-1 text-micro">
                    <span className="text-faint-foreground">{m.channel} · <span className="font-mono">{m.threads} / {m.calls}</span></span>
                    <span className="flex items-center gap-2 font-mono text-foreground">
                      <span>{compactCount(m.total_tokens)} <span className="text-faint-foreground">({m.share_pct}%)</span></span>
                      {hasArkQuota && m.ark_weighted_tokens > 0 && (
                        <span className={m.ark_share_pct >= 40 ? "font-semibold text-destructive" : "text-muted-foreground"}>Ark {m.ark_share_pct}%</span>
                      )}
                    </span>
                  </div>
                  {m.top_directions && <div className="min-w-0 truncate text-micro text-muted-foreground" title={m.top_directions}>{m.top_directions}</div>}
                </button>
                {open && <div className="bg-inset/20 px-4 py-2.5"><CaseList cases={m.top_cases} emptyText={t("无样本", "No threads")} /></div>}
              </li>
            );
          })}
        </ul>
        <div className="hidden overflow-x-auto md:block">
          <table className="w-full border-collapse text-left text-caption">
            <thead>
              <tr className="border-b border-surface-border text-micro text-faint-foreground">
                <th className="px-4 py-2 font-medium">{t("模型与通道", "Model & Channel")}</th>
                <th className="whitespace-nowrap px-3 py-2 font-medium">{t("成本档位", "Tier")}</th>
                <th className="whitespace-nowrap px-3 py-2 text-right font-medium">{t("用量 (占比)", "Tokens (Share)")}</th>
                {hasArkQuota && <th className="whitespace-nowrap px-3 py-2 text-right font-medium">{t("Ark 套餐占比", "Ark Quota")}</th>}
                <th className="whitespace-nowrap px-3 py-2 text-right font-medium">{t("线程 / 调用", "Threads")}</th>
                <th className="px-4 py-2 font-medium">{t("主要用在哪些方向", "Primary Workstreams")}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border/50">
              {win.models.map((m) => {
                const mt = modelTierMeta(m.tier, m.multiplier_x10, t);
                const open = openModel === m.model;
                return (
                  <Fragment key={m.model}>
                    <tr className="cursor-pointer hover:bg-surface-hover" onClick={() => setOpenModel(open ? null : m.model)}>
                      <td className="px-4 py-2 font-medium text-foreground">
                        <span className="inline-flex items-center gap-1.5">
                          {open ? <ChevronDown size={13} className="shrink-0 text-muted-foreground" /> : <ChevronRight size={13} className="shrink-0 text-muted-foreground" />}
                          <span>{m.model}</span>
                          <span className="text-micro font-normal text-faint-foreground">· {m.channel}</span>
                        </span>
                      </td>
                      <td className="whitespace-nowrap px-3 py-2"><Badge tone={mt.tone} className="shrink-0">{mt.text}</Badge></td>
                      <td className="tnum whitespace-nowrap px-3 py-2 text-right font-mono text-foreground">{compactCount(m.total_tokens)} <span className="text-faint-foreground">({m.share_pct}%)</span></td>
                      {hasArkQuota && (
                        <td className={cx("tnum whitespace-nowrap px-3 py-2 text-right font-mono", m.ark_share_pct >= 40 ? "font-semibold text-destructive" : "text-muted-foreground")}>
                          {m.ark_weighted_tokens > 0 ? `${m.ark_share_pct}%` : "—"}
                        </td>
                      )}
                      <td className="tnum whitespace-nowrap px-3 py-2 text-right font-mono text-muted-foreground">{m.threads} / {m.calls}</td>
                      <td className="max-w-[320px] truncate px-4 py-2 text-muted-foreground" title={m.top_directions}>{m.top_directions}</td>
                    </tr>
                    {open && (
                      <tr className="bg-inset/20"><td colSpan={hasArkQuota ? 6 : 5} className="px-4 py-2.5"><CaseList cases={m.top_cases} emptyText={t("无样本", "No threads")} /></td></tr>
                    )}
                  </Fragment>
                );
              })}
            </tbody>
          </table>
        </div>
      </Card>

      <Card className="min-w-0">
        <CardHeader
          icon={<AlertTriangle size={14} />}
          title={t("可整改浪费热点", "Actionable Waste Hotspots")}
          meta={
            <div className="flex flex-wrap gap-1.5" role="group" aria-label={t("筛选异常类型", "Filter hotspots")}>
              {([
                ["all", t(`全部 (${anomalyCount})`, `All (${anomalyCount})`)],
                ["marathon", t(`超长上下文 (${win.marathons.length})`, `Marathons (${win.marathons.length})`)],
                ["bloat", t(`工具刷屏 (${win.tool_bloat.length})`, `Tool bloat (${win.tool_bloat.length})`)],
                ["gpt62", t(`高倍误用 (${misuseCases.length})`, `Misuse (${misuseCases.length})`)],
              ] as const).map(([id, lbl]) => (
                <button key={id} type="button" onClick={() => setAnomalyTab(id)} className={cx("sp-touch-hit tnum inline-flex h-6 items-center rounded-chip border px-2 text-micro transition-colors pointer-coarse:h-7 pointer-coarse:px-2.5", FOCUS_RING, anomalyTab === id ? "border-foreground/30 bg-inset font-medium text-foreground" : "border-surface-border text-muted-foreground hover:bg-surface-hover")}>
                  {lbl}
                </button>
              ))}
            </div>
          }
        />
        <ul className="divide-y divide-border/50 px-4 py-2 text-caption">
          {(anomalyTab === "all" || anomalyTab === "marathon") && win.marathons.map((m, i) => (
            <li key={`m-${i}`} className="flex flex-col gap-0.5 py-2">
              <div className="flex min-w-0 items-baseline justify-between gap-2">
                <span className="flex min-w-0 items-center gap-2"><Badge tone="danger" className="shrink-0">{t("超长上下文", "Marathon")}</Badge><span className="min-w-0 truncate font-medium text-foreground" title={m.title}>{m.title}</span></span>
                <span className="tnum shrink-0 font-mono text-micro text-destructive">{compactCount(m.total_tokens)} · 均 {m.avg_ctx_k}k</span>
              </div>
              <div className="tnum flex flex-wrap gap-x-2 text-micro text-faint-foreground">
                <span>{m.direction}</span><span>· {m.model}</span><span>· {m.calls} 次调用</span><span>· ≥200k 占 {m.pct_over_200k}%</span>
                <span>· {t(`人工 ${m.human_msgs} / 自动唤醒 ${m.wake_msgs}`, `human ${m.human_msgs} / auto-wake ${m.wake_msgs}`)}</span>
              </div>
            </li>
          ))}
          {(anomalyTab === "all" || anomalyTab === "bloat") && win.tool_bloat.map((b, i) => (
            <li key={`b-${i}`} className="flex flex-col gap-0.5 py-2">
              <div className="flex min-w-0 items-baseline justify-between gap-2">
                <span className="flex min-w-0 items-center gap-2"><Badge tone="warning" className="shrink-0">{b.pattern}</Badge><span className="min-w-0 truncate font-medium text-foreground" title={b.title}>{b.title}</span></span>
                <span className="tnum shrink-0 font-mono text-micro text-warning">{compactCount(b.total_tokens)}</span>
              </div>
              <div className="tnum flex flex-wrap gap-x-2 text-micro text-faint-foreground">
                <span>{b.direction}</span><span>· {b.model}</span><span>· {b.calls} 步</span><span>· {b.read_cmds} 次 shell 读码</span><span>· {b.dup_cmds} 次重复命令</span><span>· {b.stdout_kb} KB 回灌输出</span>
              </div>
            </li>
          ))}
          {(anomalyTab === "all" || anomalyTab === "gpt62") && misuseCases.map((c, i) => (
            <li key={`g-${i}`} className="flex flex-col gap-0.5 py-2">
              <div className="flex min-w-0 items-baseline justify-between gap-2">
                <span className="flex min-w-0 items-center gap-2"><Badge tone="danger" className="shrink-0">{t("高倍误用", "High-mult Misuse")}</Badge><span className="min-w-0 truncate font-medium text-foreground" title={c.title}>{c.title}</span></span>
                <span className="tnum shrink-0 font-mono text-micro text-destructive">{compactCount(c.tokens)} 原始</span>
              </div>
              <div className="tnum text-micro text-faint-foreground">{c.detail} · {c.calls} 步 · {t("常规编码建议切至免费直连或 Ark DS Flash 0.6×", "Prefer free direct or Ark DS Flash 0.6× for routine coding")}</div>
            </li>
          ))}
          {anomalyCount === 0 && <li className="py-2 text-faint-foreground">{t("本窗口暂无异常浪费热点。", "No waste hotspots in this window.")}</li>}
        </ul>
      </Card>

      <FoldSection
        title={t(
          `进阶拆解（近 ${Math.min(7, trend.length)} 日趋势 · 工作类型分布 · 同仓模型实跑对照）`,
          `Deep breakdown (${Math.min(7, trend.length)}d trend · work types · same-repo benchmark)`,
        )}
        className="px-1"
      >
        <div className="flex flex-col gap-4 pt-2">
          {trend.length > 1 && (
            <Card className="min-w-0">
              <CardHeader
                icon={<TrendingUp size={14} />}
                title={t(`近 ${Math.min(7, trend.length)} 日消耗与低成本占比趋势`, `${Math.min(7, trend.length)}-Day Spend & Free-Share Trend`)}
                meta={<span className="flex items-center gap-3 text-micro text-muted-foreground"><span className="inline-flex items-center gap-1"><span className="inline-block size-2 rounded-full bg-success" />{t("免费/低倍", "Free/Low")}</span><span className="inline-flex items-center gap-1"><span className="inline-block size-2 rounded-full bg-destructive" />{t("稀缺/高倍", "Scarce")}</span></span>}
              />
              <div className="grid grid-cols-2 gap-2 p-4 sm:grid-cols-4 lg:grid-cols-7">
                {trend.slice(-7).map((pt) => {
                  const hPct = Math.max(8, Math.round((pt.matched_tokens * 100) / maxDayTok));
                  const fH = Math.round((hPct * pt.free_pct) / 100);
                  const sH = Math.max(0, hPct - fH);
                  return (
                    <div key={pt.day} className="flex min-w-0 flex-col justify-between gap-1.5 rounded-control border border-surface-border bg-inset/30 p-2.5" title={`${pt.day}: ${compactCount(pt.matched_tokens)} · 免费/低倍 ${pt.free_pct}% · PR ${pt.merged_prs}`}>
                      <div className="tnum flex items-baseline justify-between font-mono text-micro">
                        <span className="text-muted-foreground">{pt.day.slice(5)}</span>
                        <strong className="text-foreground">{compactCount(pt.matched_tokens)}</strong>
                      </div>
                      <div className="flex h-14 items-end gap-1 rounded bg-inset/60 p-1">
                        <div className="flex h-full w-full flex-col justify-end overflow-hidden rounded-sm">
                          {sH > 0 && <span className="w-full bg-destructive" style={{ height: `${sH}%` }} />}
                          {fH > 0 && <span className="w-full bg-success" style={{ height: `${fH}%` }} />}
                        </div>
                      </div>
                      <div className="tnum flex flex-wrap justify-between gap-1 font-mono text-micro text-faint-foreground">
                        <span className={pt.free_pct >= 70 ? "text-success" : "text-warning"}>{pt.free_pct}%</span>
                        <span>{pt.merged_prs} PR</span>
                      </div>
                    </div>
                  );
                })}
              </div>
            </Card>
          )}

          <div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
            <Card className="min-w-0">
              <CardHeader icon={<Layers size={14} />} title={t("按工作类型分布", "Spend by Work Type")} />
              <div className="space-y-2 p-4 text-caption">
                <ul className="space-y-2">
                  {win.archetypes.slice(0, 8).map((a) => {
                    const tot = a.free_cheap_tokens + a.scarce_tokens;
                    const fW = (a.free_cheap_tokens * 100) / maxArch;
                    const sW = (a.scarce_tokens * 100) / maxArch;
                    return (
                      <li key={a.code} className="space-y-1" title={a.top_case ? `${a.label} · 代表会话：${a.top_case}` : a.label}>
                        <div className="flex min-w-0 items-baseline justify-between gap-2">
                          <span className="min-w-0 truncate text-foreground">{a.label}</span>
                          <span className="tnum shrink-0 font-mono text-micro text-muted-foreground">{compactCount(tot)} · {a.threads} 线程</span>
                        </div>
                        <div className="flex h-2 w-full overflow-hidden rounded-full bg-inset">
                          {fW > 0 && <span className="h-full bg-success" style={{ width: `${Math.max(1, fW)}%` }} />}
                          {sW > 0 && <span className="h-full bg-destructive" style={{ width: `${Math.max(1, sW)}%` }} />}
                        </div>
                      </li>
                    );
                  })}
                </ul>
              </div>
            </Card>

            <Card className="min-w-0">
              <CardHeader icon={<ShieldAlert size={14} />} title={t("同仓模型实跑效率对照", "Same-Repo Model Efficiency")} />
              <div className="overflow-x-auto p-4">
                {win.model_bench.length === 0 ? (
                  <p className="text-caption text-faint-foreground">{t("本窗口同仓样本不足（每组需 ≥3 线程）。", "Not enough same-repo samples (need ≥3 threads/group).")}</p>
                ) : (
                  <table className="w-full border-collapse text-left text-micro">
                    <thead>
                      <tr className="border-b border-surface-border whitespace-nowrap text-faint-foreground">
                        <th className="py-1.5 pr-2 font-medium">{t("仓库 · 类型", "Repo · Kind")}</th>
                        <th className="py-1.5 pr-2 font-medium">{t("模型", "Model")}</th>
                        <th className="py-1.5 pr-2 text-right font-medium">{t("样本", "n")}</th>
                        <th className="py-1.5 pr-2 text-right font-medium">{t("中位耗量", "Med Tok")}</th>
                        <th className="py-1.5 pr-2 text-right font-medium">{t("中位步数", "Steps")}</th>
                        <th className="py-1.5 text-right font-medium">{t("成功率", "Pass")}</th>
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-border/40 whitespace-nowrap font-mono tnum">
                      {win.model_bench.map((b, i) => (
                        <tr key={i} className="hover:bg-surface-hover">
                          <td className="py-1.5 pr-2 text-foreground">{b.repo} · {b.task_kind === "coding" ? t("编码", "code") : t("评审", "rev")}</td>
                          <td className="py-1.5 pr-2 text-muted-foreground">{b.model}</td>
                          <td className="py-1.5 pr-2 text-right text-muted-foreground">{b.samples}</td>
                          <td className="py-1.5 pr-2 text-right text-foreground">{compactCount(b.median_tokens)}</td>
                          <td className="py-1.5 pr-2 text-right text-muted-foreground">{b.median_calls}</td>
                          <td className={cx("py-1.5 text-right", b.pass_pct >= 95 ? "text-success" : "text-warning")}>{b.pass_pct}%</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )}
              </div>
            </Card>
          </div>
        </div>
      </FoldSection>
    </div>
  );
}
