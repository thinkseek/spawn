import { Activity, AlertTriangle, Cpu, Layers, ShieldAlert } from "lucide-react";
import { compactCount, costRoiWindow, type CostRoiSnapshot, type RoiHealth } from "../../cost.ts";
import { Badge, type BadgeTone } from "../ui/badge";
import { CAPS_LABEL, Card, CardHeader, cx, useLocale } from "../ui";

const pct = (part: number, total: number) => (total > 0 ? Math.round((part * 100) / total) : 0);

function healthMeta(health: RoiHealth, t: (zh: string, en: string) => string): { tone: BadgeTone; text: string } {
  if (health.kind === "Healthy") return { tone: "success", text: t("健康", "Healthy") };
  if (health.kind === "Watch") return { tone: "warning", text: t(`关注 · ${health.alerts} 项`, `Watch · ${health.alerts}`) };
  return { tone: "danger", text: t(`告警 · ${health.alerts} 项`, `Alert · ${health.alerts}`) };
}

export function CostRoiPanel({ snapshot, windowId }: { snapshot: CostRoiSnapshot | null; windowId: string }) {
  const { locale, t } = useLocale();
  const win = costRoiWindow(snapshot, windowId);
  if (!snapshot || !win) {
    const note = t(
      "尚无常驻分析快照 · n252 定时分析推送后自动呈现（零 LLM 消耗，不补造数字）",
      "No standing ROI snapshot yet · populates automatically on the next analyzer push (zero LLM cost)",
    );
    return (
      <section data-testid="cost-roi-empty" className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1 rounded-card border border-surface-border bg-surface px-3.5 py-2.5 shadow-hairline">
        <Activity size={14} className="shrink-0 text-faint-foreground" aria-hidden="true" />
        <span className="text-caption font-semibold text-foreground">{t("常驻 Token ROI 深度分析", "Standing Token ROI Analysis")}</span>
        <span className="order-last w-full text-caption text-muted-foreground sm:order-none sm:w-auto sm:min-w-0 sm:flex-1 sm:truncate" title={note}>{note}</span>
        <Badge tone="neutral" className="ml-auto sm:ml-0">{t("等待首次推送", "Awaiting push")}</Badge>
      </section>
    );
  }
  const hm = healthMeta(snapshot.health, t);
  const when = snapshot.generated_at_ms ? new Date(snapshot.generated_at_ms).toLocaleString(locale === "zh" ? "zh-CN" : "en-US", { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }) : "—";
  const freePct = pct(win.free_cheap_tokens, win.matched_tokens);
  const scarcePct = pct(win.scarce_tokens, win.matched_tokens);
  const maxArch = Math.max(1, ...win.archetypes.map((a) => a.free_cheap_tokens + a.scarce_tokens));
  const gpt = win.gpt62;
  const alertsTotal = win.marathons.length + win.tool_bloat.length;
  return (
    <div data-testid="cost-roi-panel" className="flex flex-col gap-4">
      <Card className="min-w-0">
        <CardHeader
          icon={<Activity size={14} />}
          title={t(`常驻 ROI 诊断（${windowId === "24h" ? "近 24 小时" : "近 7 天"}）`, `Standing ROI Diagnostics (${windowId})`)}
          meta={<span className="tnum flex flex-wrap items-center gap-2 text-caption text-muted-foreground"><Badge tone={hm.tone} className="shrink-0">{hm.text}</Badge><span>{snapshot.analyzer_version} · {when}</span></span>}
        />
        <div className="space-y-3 p-4">
          <p className="text-caption text-foreground">{snapshot.summary}</p>
          <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
            {[
              { k: t("归集总量", "Matched tokens"), v: compactCount(win.matched_tokens), sub: t(`${win.threads_analyzed} 线程 · 归集率 ${win.match_rate_pct}%`, `${win.threads_analyzed} threads · ${win.match_rate_pct}% matched`), tone: "text-foreground" },
              { k: t("低倍 / 免费占比", "Free / 0.6× share"), v: `${freePct}%`, sub: t(`稀缺高倍 ${scarcePct}% (${compactCount(win.scarce_tokens)})`, `scarce ${scarcePct}% (${compactCount(win.scarce_tokens)})`), tone: freePct >= 75 ? "text-success" : "text-warning" },
              { k: t("GPT-6.2 加权份额", "GPT-6.2 ArkW share"), v: `${compactCount(gpt.total_ark_weighted)} ArkW`, sub: t(`常规误用 ${gpt.routine_misuse_pct}% · 原始 ${compactCount(gpt.total_raw_tokens)}`, `misuse ${gpt.routine_misuse_pct}% · raw ${compactCount(gpt.total_raw_tokens)}`), tone: gpt.routine_misuse_pct >= 25 ? "text-danger" : "text-foreground" },
              { k: t("微膨胀热点", "Micro-bloat alerts"), v: String(alertsTotal), sub: t(`${win.marathons.length} 超长上下文 · ${win.tool_bloat.length} 刷屏/空转`, `${win.marathons.length} marathons · ${win.tool_bloat.length} tool bloat`), tone: alertsTotal > 0 ? "text-warning" : "text-success" },
            ].map((tile) => (
              <div key={tile.k} className="min-w-0 rounded-control border border-surface-border bg-inset/40 p-3">
                <div className="truncate text-micro text-muted-foreground">{tile.k}</div>
                <div className={cx("tnum mt-1 font-mono text-title font-semibold", tile.tone)}>{tile.v}</div>
                <div className="tnum mt-0.5 truncate text-micro text-faint-foreground" title={tile.sub}>{tile.sub}</div>
              </div>
            ))}
          </div>
        </div>
      </Card>

      <div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
        <Card className="min-w-0">
          <CardHeader icon={<Layers size={14} />} title={t("L3 行为原型分布（低倍/免费 vs 稀缺高倍）", "L3 Behavioral Archetypes (Free/0.6× vs Scarce)")} />
          <ul className="space-y-2 p-4 text-caption">
            {win.archetypes.map((a) => {
              const tot = a.free_cheap_tokens + a.scarce_tokens;
              const fW = (a.free_cheap_tokens * 100) / maxArch;
              const sW = (a.scarce_tokens * 100) / maxArch;
              return (
                <li key={a.code} className="space-y-1">
                  <div className="flex min-w-0 items-baseline justify-between gap-2">
                    <span className="min-w-0 truncate text-foreground" title={`${a.code} · ${a.label}`}><span className="font-mono text-muted-foreground">{a.code}</span> {a.label}</span>
                    <span className="tnum shrink-0 font-mono text-micro text-muted-foreground">{compactCount(tot)} · {a.threads}t{a.ark_weighted_tokens > 0 ? ` · ${compactCount(a.ark_weighted_tokens)}W` : ""}</span>
                  </div>
                  <div className="flex h-2 w-full overflow-hidden rounded-full bg-inset">
                    {fW > 0 && <span className="h-full bg-success" style={{ width: `${Math.max(1, fW)}%` }} />}
                    {sW > 0 && <span className="h-full bg-destructive" style={{ width: `${Math.max(1, sW)}%` }} />}
                  </div>
                </li>
              );
            })}
          </ul>
        </Card>

        <Card className="min-w-0">
          <CardHeader icon={<ShieldAlert size={14} />} title={t("GPT-6.2 三分法与可执行收口动作", "GPT-6.2 3-Way Split & Actionable Guards")} />
          <div className="space-y-3 p-4">
            <div className="space-y-1.5">
              <div className="tnum flex flex-wrap justify-between gap-2 text-micro text-muted-foreground">
                <span>{t(`轻量复核 ${gpt.micro_review_pct}%`, `Micro-review ${gpt.micro_review_pct}%`)}</span>
                <span>{t(`真硬骨头 ${gpt.hard_p0_pct}%`, `Hard P0 ${gpt.hard_p0_pct}%`)}</span>
                <span className="text-danger">{t(`常规误用 ${gpt.routine_misuse_pct}%`, `Routine misuse ${gpt.routine_misuse_pct}%`)}</span>
              </div>
              <div className="flex h-2.5 w-full overflow-hidden rounded-full bg-inset">
                {gpt.micro_review_pct > 0 && <span className="h-full bg-success" style={{ width: `${gpt.micro_review_pct}%` }} />}
                {gpt.hard_p0_pct > 0 && <span className="h-full bg-warning" style={{ width: `${gpt.hard_p0_pct}%` }} />}
                {gpt.routine_misuse_pct > 0 && <span className="h-full bg-destructive" style={{ width: `${gpt.routine_misuse_pct}%` }} />}
              </div>
            </div>
            <div className={CAPS_LABEL}>{t("自动诊断建议", "Recommended Guards")}</div>
            <ol className="list-decimal space-y-1.5 pl-4 text-caption text-muted-foreground">
              {win.actions.map((act, idx) => <li key={idx} className="break-words text-foreground">{act}</li>)}
            </ol>
          </div>
        </Card>
      </div>

      <Card className="min-w-0">
        <CardHeader icon={<Layers size={14} />} title={t("业务方向明细", "Business Directions Breakdown")} meta={<span className="tnum text-micro text-faint-foreground">{snapshot.sources.join(" · ")}</span>} />
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left text-caption">
            <thead>
              <tr className="border-b border-surface-border text-micro text-faint-foreground">
                <th className="px-4 py-2 font-medium">{t("方向", "Direction")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("线程", "Threads")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("总额", "Tokens")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("低倍占比", "Free/0.6×")}</th>
                <th className="px-3 py-2 text-right font-medium">{t("Ark 加权", "ArkW")}</th>
                <th className="px-4 py-2 font-medium">{t("主要动作与诊断", "Top Case & Note")}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border/50">
              {win.directions.map((d) => {
                const fp = pct(d.free_cheap_tokens, d.total_tokens);
                return (
                  <tr key={d.id} className="hover:bg-surface-hover">
                    <td className="px-4 py-2 font-medium text-foreground">{d.label}</td>
                    <td className="tnum px-3 py-2 text-right font-mono text-muted-foreground">{d.threads}</td>
                    <td className="tnum px-3 py-2 text-right font-mono text-foreground">{compactCount(d.total_tokens)}</td>
                    <td className={cx("tnum px-3 py-2 text-right font-mono", fp >= 80 ? "text-success" : fp < 50 ? "text-danger" : "text-warning")}>{fp}%</td>
                    <td className="tnum px-3 py-2 text-right font-mono text-muted-foreground">{d.ark_weighted_tokens > 0 ? compactCount(d.ark_weighted_tokens) : "—"}</td>
                    <td className="max-w-[360px] truncate px-4 py-2 text-muted-foreground" title={`${d.top_case}${d.note ? ` · ${d.note}` : ""}`}>{d.top_case}{d.note ? ` · ${d.note}` : ""}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </Card>

      <div className="grid grid-cols-1 gap-4 xl:grid-cols-2">
        <Card className="min-w-0">
          <CardHeader icon={<AlertTriangle size={14} />} title={t("L4 超长上下文告警（≥200k 滚雪球）", "L4 Marathon Context Alerts (≥200k)")} />
          <ul className="divide-y divide-border/50 px-4 py-2 text-caption">
            {win.marathons.length === 0 ? <li className="py-2 text-faint-foreground">{t("本窗口无 ≥200k 超长滚雪球会话。", "No ≥200k marathon sessions in this window.")}</li> : win.marathons.map((m, i) => (
              <li key={i} className="flex flex-col gap-0.5 py-2">
                <div className="flex min-w-0 items-baseline justify-between gap-2">
                  <span className="min-w-0 truncate font-medium text-foreground" title={m.title}>{m.title}</span>
                  <span className="tnum shrink-0 font-mono text-micro text-danger">{compactCount(m.total_tokens)} · {m.avg_ctx_k}k</span>
                </div>
                <div className="tnum flex flex-wrap gap-x-2 text-micro text-faint-foreground">
                  <span>{m.node}</span><span>{m.calls} calls</span><span>≥200k: {m.pct_over_200k}%</span>
                  <span>{t(`人工 ${m.human_msgs} / 唤醒 ${m.wake_msgs}`, `human ${m.human_msgs} / wake ${m.wake_msgs}`)}</span>
                </div>
              </li>
            ))}
          </ul>
        </Card>

        <Card className="min-w-0">
          <CardHeader icon={<Cpu size={14} />} title={t("L4 工具刷屏热点 & 同仓模型效率", "L4 Tool-Bloat Hotspots & Same-Repo Benchmarks")} />
          <div className="space-y-3 p-4 text-caption">
            {win.tool_bloat.length > 0 && (
              <ul className="divide-y divide-border/50">
                {win.tool_bloat.map((b, i) => (
                  <li key={i} className="flex flex-col gap-0.5 py-1.5">
                    <div className="flex min-w-0 items-baseline justify-between gap-2">
                      <span className="min-w-0 truncate text-foreground" title={b.title}>{b.title}</span>
                      <span className="tnum shrink-0 font-mono text-micro text-warning">{compactCount(b.total_tokens)}</span>
                    </div>
                    <div className="tnum text-micro text-faint-foreground">{b.calls} calls · {b.read_cmds} shell-read · {b.dup_cmds} dup · {b.stdout_kb} KB · {b.pattern}</div>
                  </li>
                ))}
              </ul>
            )}
            {win.model_bench.length > 0 && (
              <div className="overflow-x-auto">
                <table className="w-full border-collapse text-left text-micro">
                  <thead><tr className="border-b border-surface-border text-faint-foreground"><th className="py-1 pr-2 font-medium">{t("仓/类", "Repo")}</th><th className="py-1 pr-2 font-medium">{t("模型", "Model")}</th><th className="py-1 pr-2 text-right font-medium">n</th><th className="py-1 pr-2 text-right font-medium">{t("中位", "Med")}</th><th className="py-1 text-right font-medium">ArkW</th></tr></thead>
                  <tbody className="divide-y divide-border/40 font-mono tnum">
                    {win.model_bench.map((b, i) => (
                      <tr key={i}><td className="py-1 pr-2 text-foreground">{b.repo}·{b.task_kind}</td><td className="py-1 pr-2 text-muted-foreground">{b.model}</td><td className="py-1 pr-2 text-right text-muted-foreground">{b.samples}</td><td className="py-1 pr-2 text-right text-foreground">{compactCount(b.median_tokens)}</td><td className="py-1 text-right text-muted-foreground">{compactCount(b.median_ark_weighted)}</td></tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        </Card>
      </div>
    </div>
  );
}
