// Cross-project Web & UI evaluation panel: five sites, zero-based anti-inflation
// ratchet. L1 is only Pass/Warn/Veto counts — never a fabricated "100".
import { AlertTriangle, Gauge } from "lucide-react";
import type { UiEvalGradeKind, UiEvalProject, UiEvalSnapshot, UiTelemetryProject, UiTelemetrySummary } from "../../grading.ts";
import { Badge } from "../ui/badge";
import { Card, CardHeader, useLocale } from "../ui";

const GRADE_TONE: Record<UiEvalGradeKind, "danger" | "warning" | "info" | "success" | "purple"> = { L0_Broken: "danger", L1_Functional: "warning", L2_Clear: "info", L3_Crafted: "success", L4_Signature: "purple" };
const GRADE_COPY: Record<UiEvalGradeKind, [string, string]> = { L0_Broken: ["L0 破损", "L0 Broken"], L1_Functional: ["L1 可用", "L1 Functional"], L2_Clear: ["L2 清晰", "L2 Clear"], L3_Crafted: ["L3 精修", "L3 Crafted"], L4_Signature: ["L4 签名级", "L4 Signature"] };
const AXES: Array<[keyof UiEvalProject["axes"], string, string]> = [["hierarchy_signal", "层级", "Hierarchy"], ["rhythm_optical", "节奏", "Rhythm"], ["feel_ergonomics", "手感", "Feel"], ["type_surface", "排版", "Type"], ["mobile_resilience", "移动", "Mobile"], ["benchmark_fit", "标杆", "Benchmark"]];
const capTone = (c: number): "danger" | "warning" | "info" | "neutral" =>
  c <= 49 ? "danger" : c <= 69 ? "warning" : c <= 74 ? "info" : "neutral";

function SiteCard({ p, rum }: { p: UiEvalProject; rum?: UiTelemetryProject }) {
  const { locale, t } = useLocale();
  const v = p.l1_verdict;
  return (
    <article data-ui-eval-project={p.project} className="flex min-w-0 flex-col gap-2 rounded-control bg-inset/50 p-3">
      <div className="flex min-w-0 items-start justify-between gap-2">
        <div className="min-w-0">
          <h4 className="truncate text-label font-semibold text-foreground" title={`${p.project}${p.evaluated_commit ? ` · ${p.evaluated_commit.slice(0, 12)}` : ""}`}>{p.project}</h4>
          {p.target_url && (/^https?:\/\//i.test(p.target_url)
            ? <a href={p.target_url} target="_blank" rel="noreferrer" className="block truncate text-micro text-accent-ink hover:underline" title={p.target_url}>{p.target_url.replace(/^https?:\/\//, "")}</a>
            : <span className="block truncate text-micro text-muted-foreground" title={p.target_url}>{p.target_url}</span>)}
        </div>
        <Badge tone={GRADE_TONE[p.grade]}>{t(...GRADE_COPY[p.grade])}</Badge>
      </div>
      <div className="flex flex-wrap items-center gap-1.5">
        <span className="tnum font-mono text-2xl font-semibold text-foreground">{p.score}<span className="text-micro font-normal text-faint-foreground">/100</span></span>
        <Badge tone={capTone(p.ceiling_cap)} title={p.ceiling_reason}>{t(`封顶 ≤${p.ceiling_cap}`, `cap ≤${p.ceiling_cap}`)}</Badge>
        <span className="tnum text-micro text-faint-foreground">{t(`${p.views_checked} 视口`, `${p.views_checked} views`)}</span>
        <Badge tone="success">PASS {p.l1_counts.pass}</Badge><Badge tone="warning">WARN {p.l1_counts.warn}</Badge><Badge tone="danger">VETO {p.l1_counts.veto}</Badge>
        {v.kind === "Warn" && <span className="text-micro text-warning">{t(`${v.count} 项缺陷`, `${v.count} findings`)}</span>}
        {v.kind === "Veto" && <span className="inline-flex min-w-0 items-center gap-1 text-micro text-destructive" title={`${v.redline} · ${v.view}`}><AlertTriangle size={11} aria-hidden="true" /><span className="truncate">{t("一票否决", "Veto")}: {v.redline || v.view}</span></span>}
      </div>
      {rum && rum.samples > 0 && (
        <div className="tnum flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-micro text-muted-foreground">
          <span className={rum.l3_telemetry_pass ? "font-semibold text-success" : "font-semibold text-warning"}>
            {rum.l3_telemetry_pass ? "L3 RUM" : "L3 WARN"}
          </span>
          {rum.p75_lcp_ms !== null && <span>LCP {rum.p75_lcp_ms}ms</span>}
          {rum.p75_cls !== null && <span>CLS {rum.p75_cls.toFixed(3)}</span>}
          {rum.p75_font_ms !== null && <span>Font {rum.p75_font_ms}ms</span>}
          <span>n={rum.samples}</span>
        </div>
      )}
      {p.ceiling_reason && <p className="truncate text-micro text-muted-foreground" title={p.ceiling_reason}>{p.ceiling_reason}</p>}
      <div className="grid grid-cols-6 gap-1" aria-label={t("六轴零基评分（0–5）", "Six zero-based axes (0–5)")}>
        {AXES.map(([key, zh, en]) => (
          <div key={key} className="flex flex-col items-center gap-0.5" title={`${locale === "zh" ? zh : en} ${p.axes[key]}/5`}>
            <span className="h-1 w-full overflow-hidden rounded-full bg-surface"><span className="block h-full rounded-full bg-accent" style={{ width: `${(p.axes[key] / 5) * 100}%` }} /></span><span className="tnum text-micro text-faint-foreground">{p.axes[key]}</span>
          </div>
        ))}
      </div>
      <p className="flex items-start gap-1 text-caption text-muted-foreground" title={p.top_bottleneck}><Gauge size={12} className="mt-0.5 shrink-0 text-warning" aria-hidden="true" /><span className="min-w-0 truncate">{p.top_bottleneck || t("未记录首要瓶颈", "No bottleneck recorded")}</span></p>
      {p.next_upgrade && <p className="truncate text-micro text-faint-foreground" title={p.next_upgrade}>{p.next_upgrade}</p>}
    </article>
  );
}

export function UiEvalPanel({ snapshot, telemetry }: { snapshot: UiEvalSnapshot | null; telemetry?: UiTelemetrySummary | null }) {
  const { locale, t } = useLocale();
  const empty = !snapshot || snapshot.projects.length === 0;
  const when = (ms: number) => ms ? new Date(ms).toLocaleString(locale === "zh" ? "zh-CN" : "en-US", { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" }) : "—";
  if (empty) {
    const emptyNote = t(
      "尚无评估快照 · 完成首次 5 站巡检后自动呈现（零基反通胀，不补造分数）",
      "No evaluation snapshot yet · populates automatically after the first 5-site audit (zero-based, never padded)",
    );
    return (
      <section
        data-testid="ui-eval-panel"
        aria-label={t("跨项目 Web & UI 评估", "Cross-project Web & UI evaluation")}
        className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1 rounded-card border border-surface-border bg-surface px-3.5 py-2 shadow-hairline"
      >
        <Gauge size={14} className="shrink-0 text-faint-foreground" aria-hidden="true" />
        <span className="text-caption font-semibold text-foreground">
          {t("跨项目 Web & UI 评估", "Cross-project Web & UI evaluation")}
        </span>
        <span className="order-last w-full text-caption text-muted-foreground sm:order-none sm:w-auto sm:min-w-0 sm:flex-1 sm:truncate" title={emptyNote}>
          {emptyNote}
        </span>
        <Badge tone="neutral" className="ml-auto sm:ml-0">{t("暂无报告", "No report")}</Badge>
      </section>
    );
  }
  const metaText = `${snapshot.evaluator_version} · ${when(snapshot.generated_at_ms)}`;
  return (
    <Card data-testid="ui-eval-panel">
      <CardHeader icon={<Gauge size={14} />} title={t("跨项目 Web & UI 评估（5 站 · 零基反通胀）", "Cross-project Web & UI evaluation (5 sites · zero-based anti-inflation)")} meta={<span className="tnum min-w-0 truncate text-caption text-muted-foreground" title={metaText}>{metaText}</span>} />
      <div className="p-3">
        <div className="grid grid-cols-1 gap-2 md:grid-cols-2 xl:grid-cols-3">{snapshot.projects.map((p) => <SiteCard key={p.project} p={p} rum={telemetry?.projects[p.project]} />)}</div>
      </div>
    </Card>
  );
}
