import { useEffect, useRef, useState } from "react";

import { categoryLabel, etaConversionOf, formatSpeedup, hasMeasuredSpeedup, verdictLabel, type AbExperiment } from "../../abExperiments";
import { relativeTime } from "../../format";
import { FOCUS_RING, cx, useLocale } from "../ui";

const H = 172, L = 44, R = 16, T = 14, B = 24;

function nodeFill(e: AbExperiment): string {
  if (e.gate_verdict !== "accepted" || e.bench_verdict === "regressed") return "fill-destructive";
  if (e.bench_verdict === "improved" || (e.speedup !== null && e.speedup > 1.05)) return "fill-success";
  return e.source_kind === "metric_gate" ? "fill-info" : "fill-muted-foreground";
}

function useContainerWidth(fallback = 640): [React.RefObject<HTMLDivElement | null>, number] {
  const ref = useRef<HTMLDivElement | null>(null);
  const [width, setWidth] = useState(fallback);
  useEffect(() => {
    const el = ref.current;
    if (!el || typeof ResizeObserver === "undefined") return;
    const measure = () => {
      const w = Math.round(el.getBoundingClientRect().width);
      if (w >= 200) setWidth(w);
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);
  return [ref, width];
}

function GateOutcomeStrip(p: {
  experiments: readonly AbExperiment[];
  selectedSeq: number | null;
  onSelect: (exp: AbExperiment) => void;
}) {
  const { locale, t } = useLocale();
  const [hovered, setHovered] = useState<number | null>(null);
  const buckets = new Map<string, { day: string; accepted: number; rejected: number; latest: AbExperiment }>();
  for (const exp of p.experiments) {
    const day = exp.at_ms > 0 ? new Date(exp.at_ms).toISOString().slice(5, 10) : "#";
    let slot = buckets.get(day);
    if (!slot) {
      slot = { day, accepted: 0, rejected: 0, latest: exp };
      buckets.set(day, slot);
    }
    if (exp.gate_verdict === "accepted") slot.accepted += 1;
    else slot.rejected += 1;
    slot.latest = exp;
  }
  const list = [...buckets.values()];
  const maxTotal = Math.max(1, ...list.map((b) => b.accepted + b.rejected));
  const accepted = p.experiments.filter((e) => e.gate_verdict === "accepted").length;
  const passRate = Math.round((accepted / p.experiments.length) * 100);
  const active =
    (hovered !== null ? list[hovered]?.latest : null) ??
    p.experiments.find((e) => e.seq === p.selectedSeq) ??
    p.experiments[p.experiments.length - 1];

  return (
    <div className="min-w-0 rounded-control border border-surface-border bg-page-canvas/70 px-3 py-2.5">
      <div className="mb-2 flex min-w-0 flex-wrap items-center justify-between gap-2 text-micro text-muted-foreground">
        <span className="font-medium text-foreground">
          {t("门禁通过 / 拒绝走势", "Gate Pass / Reject Trail")}
          <span className="ml-2 font-normal text-faint-foreground">
            {t(`通过率 ${passRate}% · 暂无配对 A/B 性能基准`, `${passRate}% pass · no paired A/B perf samples yet`)}
          </span>
        </span>
        <span className="flex items-center gap-3">
          <span className="inline-flex items-center gap-1"><span className="size-2 rounded-full bg-success" />{t("通过", "Accepted")}</span>
          <span className="inline-flex items-center gap-1"><span className="size-2 rounded-full bg-destructive" />{t("拒绝", "Rejected")}</span>
        </span>
      </div>
      <div data-allow-x-scroll="true" className="flex h-20 items-end gap-1.5 overflow-x-auto" role="group" aria-label={t("按天门禁通过拒绝分布", "Daily gate accepted vs rejected bars")}>
        {list.map((b, i) => {
          const total = b.accepted + b.rejected;
          const totalPct = Math.max(12, Math.round((total / maxTotal) * 100));
          const accPct = total > 0 ? Math.round((b.accepted / total) * 100) : 0;
          return (
            <button
              key={b.day}
              type="button"
              onMouseEnter={() => setHovered(i)}
              onMouseLeave={() => setHovered(null)}
              onClick={() => p.onSelect(b.latest)}
              title={`${b.day}: ${t(`通过 ${b.accepted} · 拒绝 ${b.rejected}`, `${b.accepted} accepted · ${b.rejected} rejected`)}`}
              className={cx("group flex h-full min-w-0 flex-1 flex-col items-center justify-end gap-1 rounded-sm pointer-coarse:min-w-11", FOCUS_RING)}
            >
              <div className="flex w-full max-w-10 flex-col justify-end overflow-hidden rounded-t-sm bg-inset" style={{ height: `${totalPct}%` }}>
                {b.rejected > 0 && <div className="w-full bg-destructive/80" style={{ height: `${100 - accPct}%` }} />}
                {b.accepted > 0 && <div className="w-full bg-success/80" style={{ height: `${accPct}%` }} />}
              </div>
              <span className="tnum truncate text-[10px] text-faint-foreground group-hover:text-foreground" title={b.day}>{b.day}</span>
            </button>
          );
        })}
      </div>
      {active && (
        <div className="mt-2 flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1 border-t border-surface-border pt-1.5 text-micro text-muted-foreground">
          <span className="shrink-0 font-mono text-foreground">{active.task_id ? `#${active.task_id}` : `seq ${active.seq}`}</span>
          <span className="min-w-0 flex-1 truncate font-medium text-foreground" title={active.title || active.stage_id || undefined}>{active.stage_id ?? active.title}</span>
          <span className="shrink-0">{categoryLabel(active.category, locale)}</span>
          <span className="shrink-0">{verdictLabel(active.bench_verdict ?? active.gate_verdict, locale)}</span>
          <span className="tnum shrink-0">{relativeTime(active.at_ms, locale)}</span>
        </div>
      )}
    </div>
  );
}

export function AbJourneyChart(p: {
  experiments: readonly AbExperiment[];
  selectedSeq: number | null;
  onSelect: (exp: AbExperiment) => void;
}) {
  const { locale, t } = useLocale();
  const [hovered, setHovered] = useState<number | null>(null);
  const [wrapRef, measuredW] = useContainerWidth(640);
  const { experiments } = p;
  if (experiments.length === 0) return null;

  const measured = experiments.filter(hasMeasuredSpeedup);
  if (measured.length === 0) {
    return <GateOutcomeStrip experiments={experiments} selectedSeq={p.selectedSeq} onSelect={p.onSelect} />;
  }

  const W = Math.max(280, measuredW);
  const IW = W - L - R, IH = H - T - B;
  const yVals = measured.flatMap((e) => {
    const out: number[] = [];
    if (e.chained_e2e_speedup !== null) out.push(e.chained_e2e_speedup);
    else if (e.speedup !== null) out.push(e.speedup);
    if (e.anchor_ref && e.speedup !== null) out.push(e.speedup);
    return out;
  });
  const minY = Math.min(0.95, ...yVals) * 0.98;
  const maxY = Math.max(1.15, ...yVals) * 1.04;
  const spanY = Math.max(0.05, maxY - minY);
  const xAt = (i: number) => L + (measured.length <= 1 ? IW / 2 : (i / (measured.length - 1)) * IW);
  const yAt = (v: number) => T + IH - ((v - minY) / spanY) * IH;

  const pts = measured.map((exp, i) => {
    const val = exp.chained_e2e_speedup ?? exp.speedup ?? 1;
    return {
      exp, x: xAt(i), y: yAt(val),
      anchorY: exp.anchor_ref && exp.speedup !== null ? yAt(exp.speedup) : null,
    };
  });
  const line = pts.map((pt, i) => `${i === 0 ? "M" : "L"}${pt.x.toFixed(1)},${pt.y.toFixed(1)}`).join(" ");
  const baseY = yAt(1);
  const area = `${line} L${pts[pts.length - 1].x.toFixed(1)},${baseY.toFixed(1)} L${pts[0].x.toFixed(1)},${baseY.toFixed(1)} Z`;
  const ticks = [minY, 1, (1 + maxY) / 2, maxY].filter((v, i, a) => i === 0 || Math.abs(v - a[i - 1]) > spanY * 0.14);
  const active = hovered !== null ? pts[hovered] : pts.find((pt) => pt.exp.seq === p.selectedSeq) ?? pts[pts.length - 1];
  const activeEta = active ? etaConversionOf(active.exp) : null;

  return (
    <div ref={wrapRef} className="min-w-0 rounded-control border border-surface-border bg-page-canvas/70 px-3 py-2.5">
      <div className="mb-1.5 flex min-w-0 flex-wrap items-center justify-between gap-2 text-micro text-muted-foreground">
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
      <svg width={W} height={H} viewBox={`0 0 ${W} ${H}`} role="img" aria-label={t("A/B 累积收益曲线", "A/B cumulative gain curve")} className="block max-w-full select-none">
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
        <text x={W - R} y={H - 5} textAnchor="end" className="fill-faint-foreground font-mono text-[10px]">{t(`最新 #${measured.length}`, `Latest #${measured.length}`)}</text>
      </svg>
      {active && (
        <div className="mt-1 flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 border-t border-surface-border pt-1.5 text-micro text-muted-foreground">
          <span className="shrink-0 font-mono text-foreground">{active.exp.task_id ? `#${active.exp.task_id}` : `seq ${active.exp.seq}`}</span>
          <span
            className="min-w-0 flex-1 truncate font-medium text-foreground"
            title={
              active.exp.stage_id && active.exp.title && active.exp.stage_id !== active.exp.title
                ? `${active.exp.stage_id} — ${active.exp.title}`
                : (active.exp.stage_id ?? active.exp.title) || undefined
            }
          >
            {active.exp.stage_id ?? active.exp.title}
          </span>
          <span className="shrink-0">{categoryLabel(active.exp.category, locale)}</span>
          <span className="tnum shrink-0">{t("单步", "Step")} {formatSpeedup(active.exp.speedup)}</span>
          <span className="tnum shrink-0 font-medium text-success">{t("累积 E2E", "Chained E2E")} {formatSpeedup(active.exp.chained_e2e_speedup)}</span>
          {activeEta !== null && <span className="tnum shrink-0 text-warning">{`η ${(activeEta * 100).toFixed(0)}%`}</span>}
          <span className="tnum ml-auto shrink-0">{relativeTime(active.exp.at_ms, locale)}</span>
        </div>
      )}
    </div>
  );
}
