import { Fragment, useState } from "react";
import { Activity, AlertTriangle, ChevronDown, ChevronRight, Cpu, Layers, ShieldAlert, TrendingUp } from "lucide-react";
import { compactCount, costRoiWindow, type CostRoiSnapshot, type ModelCostTier, type RoiCaseRef, type RoiHealth, type RoiTier } from "../../cost.ts";
import { Badge, type BadgeTone } from "../ui/badge";
import { CAPS_LABEL, Card, CardHeader, FOCUS_RING, cx, useLocale } from "../ui";

const pct = (part: number, total: number) => (total > 0 ? Math.round((part * 100) / total) : 0);

function healthMeta(health: RoiHealth, t: (zh: string, en: string) => string): { tone: BadgeTone; text: string } {
  if (health.kind === "Healthy") return { tone: "success", text: t("健康", "Healthy") };
  if (health.kind === "Watch") return { tone: "warning", text: t(`关注 · ${health.alerts} 项`, `Watch · ${health.alerts}`) };
  return { tone: "danger", text: t(`告警 · ${health.alerts} 项`, `Alert · ${health.alerts}`) };
}

function roiTierMeta(tier: RoiTier, t: (zh: string, en: string) => string): { tone: BadgeTone; text: string } {
  switch (tier.kind) {
    case "High": return { tone: "success", text: t("高 ROI", "High ROI") };
    case "Medium": return { tone: "warning", text: t("中 ROI·可降本", "Mid · Optimize") };
    case "Low": return { tone: "danger", text: t("低效·待收口", "Low · Trim") };
    case "Overhead": return { tone: "neutral", text: t("维护/调研", "Overhead") };
  }
}

function modelTierMeta(tier: ModelCostTier, multX10: number, t: (zh: string, en: string) => string): { tone: BadgeTone; text: string } {
  switch (tier.kind) {
    case "Free": return { tone: "success", text: t("免费 $0", "Free") };
    case "CheapPlan": return { tone: "success", text: t(`低倍 ${(multX10 / 10).toFixed(1)}×`, `Cheap ${(multX10 / 10).toFixed(1)}×`) };
    case "ScarceQuota": return { tone: "warning", text: t("5h 稀缺", "5h scarce") };
    case "HighMult": return { tone: "danger", text: t(`高倍 ${(multX10 / 10).toFixed(1)}×`, `High ${(multX10 / 10).toFixed(1)}×`) };
    case "Retired": return { tone: "neutral", text: t("已停用/限额", "Retired") };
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
            <span className="rounded bg-surface px-1.5 py-px text-foreground">{c.role_tag}</span>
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

export function CostRoiPanel({ snapshot, windowId, fleetTokens = 0, fleetNodes = 0 }: { snapshot: CostRoiSnapshot | null; windowId: string; fleetTokens?: number; fleetNodes?: number }) {
  const { locale, t } = useLocale();
  const [openDir, setOpenDir] = useState<string | null>(null);
  const [openModel, setOpenModel] = useState<string | null>(null);
  const [showAllArch, setShowAllArch] = useState(false);
  const [anomalyTab, setAnomalyTab] = useState<AnomalyFilter>("all");
  const win = costRoiWindow(snapshot, windowId);
  if (!snapshot || !win) {
    const note = t("尚无常驻分析快照 · n252 定时分析推送后自动呈现（零 LLM 消耗，不补造数字）", "No standing ROI snapshot yet · populates automatically on the next analyzer push (zero LLM cost)");
    return (
      <section data-testid="cost-roi-empty" className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1 rounded-card border border-surface-border bg-surface px-3.5 py-2.5 shadow-hairline">
        <Activity size={14} className="shrink-0 text-faint-foreground" aria-hidden="true" />
        <span className="text-caption font-semibold text-foreground">{t("常驻 Token ROI 深度分析", "Standing Token ROI Analysis")}</span>
        <span className="order-last w-full text-caption text-muted-foreground sm:order-none sm:w-auto sm:min-w-0 sm:flex-1 sm:truncate" title={note}>{note}</span>
        <Badge tone="neutral" className="ml-auto sm:ml-0">{t("等待首次推送", "Awaiting push")}</Badge>
      </section>
    );
  }
  const hm = healthMeta(win.health, t);
  const when = snapshot.generated_at_ms ? new Date(snapshot.generated_at_ms).toLocaleString(locale === "zh" ? "zh-CN" : "en-US", { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }) : "—";
  const freePct = pct(win.free_cheap_tokens, win.matched_tokens);
  const scarcePct = 100 - freePct;
  const gpt = win.gpt62;
  const gptArkShare = pct(gpt.total_ark_weighted, win.ark_weighted_tokens);
  const maxArch = Math.max(1, ...win.archetypes.map((a) => a.free_cheap_tokens + a.scarce_tokens));
  const shownArch = showAllArch ? win.archetypes : win.archetypes.slice(0, 8);
  const trend = snapshot.daily_trend ?? [];
  const maxDayTok = Math.max(1, ...trend.map((d) => d.matched_tokens));
  const covPct = fleetTokens > 0 ? Math.min(100, pct(win.matched_tokens, fleetTokens)) : null;
  const misuseCases = gpt.cases.filter((c) => c.role_tag === "常规误用");
  const anomalyCount = win.marathons.length + win.tool_bloat.length + misuseCases.length;

  return (
    <div data-testid="cost-roi-panel" className="flex flex-col gap-4">
      <Card className="min-w-0">
        <CardHeader
          icon={<Activity size={14} />}
          title={t(`常驻 ROI 诊断（${windowId === "24h" ? "近 24 小时" : "近 7 天"}）`, `Standing ROI Diagnostics (${windowId})`)}
          meta={
            <span className="tnum flex flex-wrap items-center gap-2 text-caption text-muted-foreground">
              <Badge tone={hm.tone} className="shrink-0">{hm.text}</Badge>
              {covPct !== null && <span className="rounded bg-inset px-1.5 py-0.5 text-micro">{t(`深度归因覆盖全网 ${covPct}%（${fleetNodes} 节点）`, `Deep scope ${covPct}% of ${fleetNodes} nodes`)}</span>}
              <span>{snapshot.analyzer_version} · {when}</span>
            </span>
          }
        />
        <div className="space-y-3 p-4">
          <p className="text-body font-medium text-foreground">{win.summary}</p>
          <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
            {[
              { k: t("归集总量与产出", "Matched & output"), v: `${compactCount(win.matched_tokens)} · ${win.total_merged_prs} PR`, sub: t(`${win.threads_analyzed} 线程 · 归集率 ${win.match_rate_pct}%`, `${win.threads_analyzed} threads · ${win.match_rate_pct}% matched`), tone: "text-foreground" },
              { k: t("低倍 / 免费占比", "Free / 0.6× share"), v: `${freePct}%`, sub: t(`稀缺高倍 ${scarcePct}%（${compactCount(win.scarce_tokens)}）`, `scarce ${scarcePct}% (${compactCount(win.scarce_tokens)})`), tone: freePct >= 75 ? "text-success" : "text-warning" },
              { k: t("GPT-6.2 套餐份额", "GPT-6.2 Ark quota"), v: `${gptArkShare}%`, sub: t(`原始仅 ${compactCount(gpt.total_raw_tokens)} · 常规误用 ${gpt.routine_misuse_pct}%`, `raw ${compactCount(gpt.total_raw_tokens)} · misuse ${gpt.routine_misuse_pct}%`), tone: gpt.routine_misuse_pct >= 25 ? "text-destructive" : "text-foreground" },
              { k: t("可整改异常案例", "Actionable hotspots"), v: String(anomalyCount), sub: t(`${win.marathons.length} 超长上下文 · ${win.tool_bloat.length} 刷屏 · ${misuseCases.length} 误用`, `${win.marathons.length} marathons · ${win.tool_bloat.length} bloat · ${misuseCases.length} misuse`), tone: anomalyCount > 0 ? "text-warning" : "text-success" },
            ].map((tile) => (
              <div key={tile.k} className="min-w-0 rounded-control border border-surface-border bg-inset/40 p-3">
                <div className="truncate text-micro text-muted-foreground">{tile.k}</div>
                <div className={cx("tnum mt-1 font-mono text-title font-semibold", tile.tone)}>{tile.v}</div>
                <div className="tnum mt-0.5 truncate text-micro text-faint-foreground" title={tile.sub}>{tile.sub}</div>
              </div>
            ))}
          </div>
          {win.actions.length > 0 && (
            <div className="rounded-control border border-surface-border bg-inset/30 px-3.5 py-2.5">
              <div className={cx("mb-1.5", CAPS_LABEL)}>{t("优先收口建议", "Top Recommended Actions")}</div>
              <ol className="list-decimal space-y-1 pl-4 text-caption text-foreground">
                {win.actions.map((act, idx) => <li key={idx} className="break-words">{act}</li>)}
              </ol>
            </div>
          )}
        </div>
      </Card>

      {trend.length > 1 && (
        <Card className="min-w-0">
          <CardHeader
            icon={<TrendingUp size={14} />}
            title={t(`近 ${trend.length} 日消耗与路由健康趋势`, `${trend.length}-Day Spend & Routing Trend`)}
            meta={<span className="flex items-center gap-3 text-micro text-muted-foreground"><span className="inline-flex items-center gap-1"><span className="inline-block size-2 rounded-full bg-success" />{t("低倍/免费", "Free/0.6×")}</span><span className="inline-flex items-center gap-1"><span className="inline-block size-2 rounded-full bg-destructive" />{t("稀缺/高倍", "Scarce")}</span></span>}
          />
          <div className="grid grid-cols-2 gap-2 p-4 sm:grid-cols-4 lg:grid-cols-7">
            {trend.slice(-7).map((pt) => {
              const hPct = Math.max(8, Math.round((pt.matched_tokens * 100) / maxDayTok));
              const fH = Math.round((hPct * pt.free_pct) / 100);
              const sH = Math.max(0, hPct - fH);
              return (
                <div key={pt.day} className="flex min-w-0 flex-col justify-between gap-1.5 rounded-control border border-surface-border bg-inset/30 p-2.5" title={`${pt.day}: ${compactCount(pt.matched_tokens)} · 低倍 ${pt.free_pct}% · GPT-6.2 ${compactCount(pt.gpt62_raw_tokens)} · PR ${pt.merged_prs}`}>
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
                    <span className={pt.free_pct >= 70 ? "text-success" : "text-warning"}>{t(`低倍 ${pt.free_pct}%`, `${pt.free_pct}% free`)}</span>
                    <span>{pt.merged_prs} PR</span>
                  </div>
                  {pt.gpt62_raw_tokens > 0 && <div className="tnum truncate font-mono text-micro text-destructive">6.2: {compactCount(pt.gpt62_raw_tokens)}</div>}
                </div>
              );
            })}
          </div>
        </Card>
      )}

      <Card className="min-w-0">
        <CardHeader
          icon={<Cpu size={14} />}
          title={t("模型与渠道消耗全景（点击展开真实 Case）", "Model & Channel Usage Breakdown (Click Row for Cases)")}
          meta={<span className="tnum text-micro text-muted-foreground">{t(`GPT-6.2 三分法：轻量复核 ${gpt.micro_review_pct}% · 真硬骨头 ${gpt.hard_p0_pct}% · 常规误用 ${gpt.routine_misuse_pct}%`, `GPT-6.2: review ${gpt.micro_review_pct}% · P0 ${gpt.hard_p0_pct}% · misuse ${gpt.routine_misuse_pct}%`)}</span>}
        />
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left text-caption">
            <thead>
              <tr className="border-b border-surface-border text-micro text-faint-foreground">
                <th className="px-4 py-2 font-medium">{t("模型与渠道", "Model & Channel")}</th>
                <th className="px-3 py-2 font-medium">{t("计费档位", "Tier")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("原始用量 (占比)", "Raw (Share)")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("Ark 套餐占比", "Ark Quota")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("线程 / 调用", "Threads")}</th>
                <th className="px-4 py-2 font-medium">{t("主要用在哪些方向", "Primary Directions")}</th>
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
                      <td className="px-3 py-2"><Badge tone={mt.tone} className="shrink-0">{mt.text}</Badge></td>
                      <td className="tnum px-3 py-2 text-right font-mono text-foreground">{compactCount(m.total_tokens)} <span className="text-faint-foreground">({m.share_pct}%)</span></td>
                      <td className={cx("tnum px-3 py-2 text-right font-mono", m.ark_share_pct >= 40 ? "font-semibold text-destructive" : "text-muted-foreground")}>{m.ark_weighted_tokens > 0 ? `${m.ark_share_pct}%` : "—"}</td>
                      <td className="tnum px-3 py-2 text-right font-mono text-muted-foreground">{m.threads} / {m.calls}</td>
                      <td className="max-w-[320px] truncate px-4 py-2 text-muted-foreground" title={m.top_directions}>{m.top_directions}</td>
                    </tr>
                    {open && (
                      <tr className="bg-inset/20"><td colSpan={6} className="px-4 py-2.5"><CaseList cases={m.top_cases} emptyText={t("无样本", "No cases")} /></td></tr>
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
          icon={<Layers size={14} />}
          title={t("业务方向 ROI 总表（投入 × 产出 × 模型 · 点击展开 Top 真实 Case）", "Business Directions ROI (Spend × PR Output × Models · Click for Cases)")}
          meta={<span className="tnum text-micro text-faint-foreground">{snapshot.sources.join(" · ")}</span>}
        />
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left text-caption">
            <thead>
              <tr className="border-b border-surface-border text-micro text-faint-foreground">
                <th className="px-4 py-2 font-medium">{t("业务方向", "Direction")}</th>
                <th className="px-3 py-2 font-medium">{t("ROI 分级", "ROI Tier")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("消耗总量 & 低倍比", "Tokens & Free%")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("同期产出 / 单位耗量", "PRs & Tok/PR")}</th>
                <th className="px-4 py-2 font-medium">{t("主力模型构成", "Model Mix")}</th>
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
                          <span className="tnum font-mono text-micro font-normal text-faint-foreground">({d.threads} 线程)</span>
                        </span>
                      </td>
                      <td className="px-3 py-2"><Badge tone={rt.tone} className="shrink-0">{rt.text}</Badge></td>
                      <td className="tnum px-3 py-2 text-right font-mono">
                        <div className="text-foreground">{compactCount(d.total_tokens)} <span className={fp >= 70 ? "text-success" : fp < 45 ? "text-destructive" : "text-warning"}>({fp}%)</span></div>
                        <div className="ml-auto mt-1 flex h-1.5 w-24 overflow-hidden rounded-full bg-inset">
                          {fp > 0 && <span className="h-full bg-success" style={{ width: `${fp}%` }} />}
                          {fp < 100 && <span className="h-full bg-destructive" style={{ width: `${100 - fp}%` }} />}
                        </div>
                      </td>
                      <td className="tnum px-3 py-2 text-right font-mono text-foreground">{d.merged_prs > 0 ? `${d.merged_prs} PR · ${compactCount(d.tokens_per_pr)}/PR` : <span className="text-faint-foreground">—</span>}</td>
                      <td className="max-w-[280px] truncate px-4 py-2 text-muted-foreground" title={d.model_mix}>{d.model_mix}</td>
                    </tr>
                    {open && (
                      <tr className="bg-inset/20"><td colSpan={5} className="px-4 py-2.5"><CaseList cases={d.top_cases} emptyText={t("无样本", "No cases")} /></td></tr>
                    )}
                  </Fragment>
                );
              })}
            </tbody>
          </table>
        </div>
      </Card>

      <div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
        <Card className="min-w-0">
          <CardHeader
            icon={<Layers size={14} />}
            title={t("L3 行为原型分布", "L3 Behavioral Archetypes")}
            meta={<span className="flex items-center gap-2 text-micro text-muted-foreground"><span className="inline-flex items-center gap-1"><span className="inline-block size-2 rounded-full bg-success" />{t("低倍/免费", "Free")}</span><span className="inline-flex items-center gap-1"><span className="inline-block size-2 rounded-full bg-destructive" />{t("稀缺", "Scarce")}</span></span>}
          />
          <div className="space-y-2 p-4 text-caption">
            <ul className="space-y-2">
              {shownArch.map((a) => {
                const tot = a.free_cheap_tokens + a.scarce_tokens;
                const fW = (a.free_cheap_tokens * 100) / maxArch;
                const sW = (a.scarce_tokens * 100) / maxArch;
                return (
                  <li key={a.code} className="space-y-1" title={a.top_case ? `${a.code} ${a.label} · 代表案例：${a.top_case}` : a.label}>
                    <div className="flex min-w-0 items-baseline justify-between gap-2">
                      <span className="min-w-0 truncate text-foreground"><span className="font-mono text-muted-foreground">{a.code}</span> {a.label}</span>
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
            {win.archetypes.length > 8 && (
              <button type="button" onClick={() => setShowAllArch((v) => !v)} className={cx("text-micro font-medium text-accent-ink hover:underline", FOCUS_RING)}>
                {showAllArch ? t("收起长尾原型", "Show fewer") : t(`展开其余 ${win.archetypes.length - 8} 类原型`, `Show ${win.archetypes.length - 8} more`)}
              </button>
            )}
          </div>
        </Card>

        <Card className="min-w-0">
          <CardHeader icon={<ShieldAlert size={14} />} title={t("同仓模型实跑效率对照（零混仓）", "Same-Repo Model Efficiency Benchmark")} />
          <div className="overflow-x-auto p-4">
            {win.model_bench.length === 0 ? <p className="text-caption text-faint-foreground">{t("本窗口同仓样本不足（每组需 ≥3 线程）。", "Not enough same-repo samples (need ≥3 threads/group).")}</p> : (
              <table className="w-full border-collapse text-left text-micro">
                <thead>
                  <tr className="border-b border-surface-border text-faint-foreground">
                    <th className="py-1.5 pr-2 font-medium">{t("仓库 · 类型", "Repo · Kind")}</th>
                    <th className="py-1.5 pr-2 font-medium">{t("模型", "Model")}</th>
                    <th className="py-1.5 pr-2 text-right font-medium">{t("样本", "n")}</th>
                    <th className="py-1.5 pr-2 text-right font-medium">{t("中位耗量", "Med Tok")}</th>
                    <th className="py-1.5 pr-2 text-right font-medium">{t("中位步数", "Steps")}</th>
                    <th className="py-1.5 text-right font-medium">{t("成功率", "Pass")}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border/40 font-mono tnum">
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

      <Card className="min-w-0">
        <CardHeader
          icon={<AlertTriangle size={14} />}
          title={t("L4 异常案例工作台（真案例可核查）", "L4 Anomaly Case Workbench")}
          meta={
            <div className="flex flex-wrap gap-1" role="group" aria-label={t("筛选异常类型", "Filter anomalies")}>
              {([
                ["all", t(`全部 (${anomalyCount})`, `All (${anomalyCount})`)],
                ["marathon", t(`超长上下文 (${win.marathons.length})`, `Marathons (${win.marathons.length})`)],
                ["bloat", t(`工具刷屏 (${win.tool_bloat.length})`, `Tool bloat (${win.tool_bloat.length})`)],
                ["gpt62", t(`GPT-6.2 误用 (${misuseCases.length})`, `GPT-6.2 misuse (${misuseCases.length})`)],
              ] as const).map(([id, lbl]) => (
                <button key={id} type="button" onClick={() => setAnomalyTab(id)} className={cx("tnum rounded-chip border px-2 py-0.5 text-micro transition-colors", FOCUS_RING, anomalyTab === id ? "border-foreground/30 bg-inset font-medium text-foreground" : "border-surface-border text-muted-foreground hover:bg-surface-hover")}>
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
                <span>· {t(`窗口内人工 ${m.human_msgs} / 自动唤醒 ${m.wake_msgs}`, `human ${m.human_msgs} / auto-wake ${m.wake_msgs}`)}</span>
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
                <span className="flex min-w-0 items-center gap-2"><Badge tone="danger" className="shrink-0">{t("GPT-6.2 误用", "GPT-6.2 Misuse")}</Badge><span className="min-w-0 truncate font-medium text-foreground" title={c.title}>{c.title}</span></span>
                <span className="tnum shrink-0 font-mono text-micro text-destructive">{compactCount(c.tokens)} 原始</span>
              </div>
              <div className="tnum text-micro text-faint-foreground">{c.detail} · {c.calls} 步 · 常规编码应切至 Ark DS Flash 0.6×</div>
            </li>
          ))}
          {anomalyCount === 0 && <li className="py-2 text-faint-foreground">{t("本窗口暂无异常热点案例。", "No anomaly hotspots in this window.")}</li>}
        </ul>
      </Card>
    </div>
  );
}
