import { useState } from "react";

import { categoryLabel, etaConversionOf, formatSpeedup, type AbExperiment } from "../../abExperiments";
import { relativeTime } from "../../format";
import { cx, useLocale } from "../ui";

const W = 760, H = 186, L = 46, R = 20, T = 16, B = 24;
const IW = W - L - R, IH = H - T - B;

function nodeFill(e: AbExperiment): string {
  if (e.gate_verdict !== "accepted" || e.bench_verdict === "regressed") return "fill-destructive";
  if (e.bench_verdict === "improved" || (e.speedup !== null && e.speedup > 1.05)) return "fill-success";
  return e.source_kind === "metric_gate" ? "fill-info" : "fill-muted-foreground";
}

export function AbJourneyChart(p: {
  experiments: readonly AbExperiment[];
  selectedSeq: number | null;
  onSelect: (exp: AbExperiment) => void;
}) {
  const { locale, t } = useLocale();
  const [hovered, setHovered] = useState<number | null>(null);
  const { experiments } = p;
  if (experiments.length === 0) return null;

  const yVals = experiments.flatMap((e) => (e.anchor_ref && e.speedup ? [e.chained_e2e_speedup ?? 1, e.speedup] : [e.chained_e2e_speedup ?? 1]));
  const minY = Math.min(0.95, ...yVals) * 0.98;
  const maxY = Math.max(1.15, ...yVals) * 1.04;
  const spanY = Math.max(0.05, maxY - minY);
  const xAt = (i: number) => L + (experiments.length <= 1 ? IW / 2 : (i / (experiments.length - 1)) * IW);
  const yAt = (v: number) => T + IH - ((v - minY) / spanY) * IH;

  const pts = experiments.map((exp, i) => ({
    exp, x: xAt(i), y: yAt(exp.chained_e2e_speedup ?? 1),
    anchorY: exp.anchor_ref && exp.speedup ? yAt(exp.speedup) : null,
  }));
  const line = pts.map((pt, i) => `${i === 0 ? "M" : "L"}${pt.x.toFixed(1)},${pt.y.toFixed(1)}`).join(" ");
  const baseY = yAt(1);
  const area = `${line} L${pts[pts.length - 1].x.toFixed(1)},${baseY.toFixed(1)} L${pts[0].x.toFixed(1)},${baseY.toFixed(1)} Z`;
  const ticks = [minY, 1, (1 + maxY) / 2, maxY].filter((v, i, a) => i === 0 || Math.abs(v - a[i - 1]) > spanY * 0.14);
  const active = hovered !== null ? pts[hovered] : pts.find((pt) => pt.exp.seq === p.selectedSeq) ?? pts[pts.length - 1];
  const activeEta = active ? etaConversionOf(active.exp) : null;

  return (
    <div className="rounded-control border border-surface-border bg-page-canvas/70 px-3 py-2.5">
      <div className="mb-1.5 flex flex-wrap items-center justify-between gap-2 text-micro text-muted-foreground">
        <span className="font-medium text-foreground">
          {t("来时的路 · 累积 Amdahl E2E 收益曲线", "Journey Trail · Chained Amdahl E2E")}
        </span>
        <span className="flex flex-wrap items-center gap-3">
          <span className="inline-flex items-center gap-1"><span className="size-2 rounded-full bg-success" />{t("提升", "Improved")}</span>
          <span className="inline-flex items-center gap-1"><span className="size-2 rounded-full bg-info" />{t("指标", "Metric")}</span>
          <span className="inline-flex items-center gap-1"><span className="size-2 rounded-full bg-destructive" />{t("回退/拒绝", "Rejected")}</span>
          <span className="inline-flex items-center gap-1"><span className="inline-block size-2 rotate-45 bg-warning" />{t("裸锚实测", "Bare Anchor")}</span>
        </span>
      </div>
      <svg viewBox={`0 0 ${W} ${H}`} role="img" aria-label={t("A/B 累积收益曲线", "A/B cumulative gain curve")} className="h-[172px] w-full select-none">
        {ticks.map((v, i) => {
          const y = yAt(v);
          const isBase = Math.abs(v - 1) < 0.005;
          return (
            <g key={i}>
              <line x1={L} x2={W - R} y1={y} y2={y} className={isBase ? "stroke-muted-foreground/50" : "stroke-surface-border"} strokeDasharray={isBase ? "4 3" : undefined} strokeWidth={1} />
              <text x={L - 6} y={y + 3} textAnchor="end" className="fill-faint-foreground font-mono text-[10px]">{`×${v.toFixed(2)}`}</text>
            </g>
          );
        })}
        {pts.length > 1 && <path d={area} className="fill-success/10" />}
        {pts.length > 1 && <path d={line} fill="none" className="stroke-success" strokeWidth={2} strokeLinejoin="round" />}
        {pts.map((pt, i) => {
          const sel = pt.exp.seq === p.selectedSeq || hovered === i;
          return (
            <g key={`${pt.exp.seq}-${i}`} className="cursor-pointer" onMouseEnter={() => setHovered(i)} onMouseLeave={() => setHovered(null)} onClick={() => p.onSelect(pt.exp)}>
              {pt.anchorY !== null && (
                <>
                  <line x1={pt.x} x2={pt.x} y1={pt.y} y2={pt.anchorY} className="stroke-warning/70" strokeDasharray="2 2" strokeWidth={1.2} />
                  <polygon points={`${pt.x},${pt.anchorY - 5} ${pt.x + 5},${pt.anchorY} ${pt.x},${pt.anchorY + 5} ${pt.x - 5},${pt.anchorY}`} className="fill-warning stroke-surface" strokeWidth={1} />
                </>
              )}
              <circle cx={pt.x} cy={pt.y} r={sel ? 5.5 : 3.8} className={cx(nodeFill(pt.exp), "stroke-surface transition-all")} strokeWidth={sel ? 2 : 1.2} />
            </g>
          );
        })}
        <text x={L} y={H - 5} className="fill-faint-foreground font-mono text-[10px]">{t("起点 #1", "Start #1")}</text>
        <text x={W - R} y={H - 5} textAnchor="end" className="fill-faint-foreground font-mono text-[10px]">{t(`最新 #${experiments.length}`, `Latest #${experiments.length}`)}</text>
      </svg>
      {active && (
        <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 border-t border-surface-border pt-1.5 text-micro text-muted-foreground">
          <span className="font-mono text-foreground">{active.exp.task_id ? `#${active.exp.task_id}` : `seq ${active.exp.seq}`}</span>
          <span className="truncate font-medium text-foreground">{active.exp.stage_id ?? active.exp.title}</span>
          <span>{categoryLabel(active.exp.category, locale)}</span>
          <span className="tnum">{t("单步", "Step")} {formatSpeedup(active.exp.speedup)}</span>
          <span className="tnum font-medium text-success">{t("累积 E2E", "Chained E2E")} {formatSpeedup(active.exp.chained_e2e_speedup)}</span>
          {activeEta !== null && <span className="tnum text-warning">{`η ${(activeEta * 100).toFixed(0)}%`}</span>}
          <span className="ml-auto">{relativeTime(active.exp.at_ms, locale)}</span>
        </div>
      )}
    </div>
  );
}
