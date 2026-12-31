import { Activity, ChevronRight } from "lucide-react";
import { useState } from "react";

import { peekApi, readApi } from "../../api";
import { useStorePoll } from "../../storePoll";
import type { CoreFigure, CoreLinesAnswer, CoreMark } from "../../coreLines.ts";
import { coreLinesView, trendView, unitWords } from "../../coreLines.ts";
import { LoadingLines } from "../aui/HomeCard";
import { KpiChart } from "../aui/kit";
import { CAPS_LABEL, FOCUS_RING_INSET, cx, useLocale, useNow } from "../ui";

export const CORE_LINES_POLL_MS = 60_000;

const TONE: Record<CoreMark["tone"], string> = {
  plain: "text-foreground",
  warning: "text-warning",
  muted: "text-faint-foreground",
};

const coreLinesAnswer = (raw: unknown) => raw as CoreLinesAnswer;

export const fetchCoreLines = (signal: AbortSignal): Promise<CoreLinesAnswer> =>
  readApi("/api/core-lines", signal, coreLinesAnswer);

const TREND_W = 56;
const TREND_H = 16;

function Trend({ figure }: { figure: CoreFigure | undefined }) {
  const { locale, t } = useLocale();
  const { points, change } = trendView(figure, locale);
  if (points.length < 2) {
    return (
      <span
        className="shrink-0 text-micro text-faint-foreground"
        title={t("暂无趋势：采样天数不足 2 天", "no trend yet: fewer than two days sampled")}
      >
        –
      </span>
    );
  }
  const low = Math.min(...points);
  const high = Math.max(...points);
  const span = high - low;
  const pad = 2;
  const x = (i: number) => pad + (i * (TREND_W - 2 * pad)) / (points.length - 1);
  const y = (v: number) =>
    span === 0 ? TREND_H / 2 : pad + ((high - v) * (TREND_H - 2 * pad)) / span;
  const path = points
    .map((v, i) => `${i === 0 ? "M" : "L"}${x(i).toFixed(1)},${y(v).toFixed(1)}`)
    .join(" ");
  const title = t(`7 天：${change ?? "无明显变化"}`, `7 days: ${change ?? "no change to say"}`);
  return (
    <svg
      className="shrink-0 text-muted-foreground"
      width={TREND_W}
      height={TREND_H}
      viewBox={`0 0 ${TREND_W} ${TREND_H}`}
      role="img"
      aria-label={title}
    >
      <title>{title}</title>
      <path
        d={path}
        fill="none"
        stroke="currentColor"
        strokeWidth={1.5}
        strokeLinejoin="round"
        strokeLinecap="round"
      />
      <circle cx={x(points.length - 1)} cy={y(points[points.length - 1])} r={1.75} fill="currentColor" />
    </svg>
  );
}

function GuardrailGrid(p: { marks: CoreMark[]; figures?: CoreFigure[]; ariaLabel?: string }) {
  if (p.marks.length === 0) return null;
  return (
    <ul className="grid grid-cols-1 gap-2 sm:grid-cols-2" aria-label={p.ariaLabel}>
      {p.marks.map((mark, at) => (
        <li
          key={mark.name}
          className={cx(
            "min-w-0 rounded-md border px-3 py-2",
            mark.tone === "warning" ? "border-warning/40 bg-wait-tint" : "border-surface-border",
          )}
          title={`${mark.name}: ${mark.value} (${mark.range})`}
        >
          <div className="truncate text-micro text-muted-foreground">{mark.name}</div>
          <div className="flex min-w-0 items-center justify-between gap-2">
            <div className={cx("tnum truncate text-caption font-medium", TONE[mark.tone])}>{mark.value}</div>
            <Trend figure={p.figures?.[at]} />
          </div>
          <div className="truncate text-micro text-faint-foreground">{mark.range}</div>
        </li>
      ))}
    </ul>
  );
}

function MetricList(p: {
  label: string;
  heading?: boolean;
  items: ReadonlyArray<{ key: string; name: string; text: string; tone?: CoreMark["tone"]; title?: string }>;
}) {
  if (p.items.length === 0) return null;
  return (
    <ul className="space-y-1" aria-label={p.label}>
      {p.heading && <li className="text-micro font-medium text-faint-foreground">{p.label}</li>}
      {p.items.map((item) => (
        <li key={item.key} className="flex min-w-0 items-baseline gap-2 text-caption" title={item.title || undefined}>
          <span className="min-w-0 truncate text-muted-foreground">{item.name}</span>
          <span className={cx("tnum ml-auto shrink-0", TONE[item.tone ?? "plain"])}>{item.text}</span>
        </li>
      ))}
    </ul>
  );
}

function CoreLinesBody(p: { answer: CoreLinesAnswer | null; error: string | null; now: number }) {
  const { locale, t } = useLocale();
  const view = p.answer ? coreLinesView(p.answer, p.now, locale) : null;
  return (
    <div className="flex flex-col gap-4">
      {!view ? (
        p.error ? (
          <p className="text-caption text-faint-foreground" role="status">
            {t(`核心指标读取失败：${p.error}`, `Could not read the core lines: ${p.error}`)}
          </p>
        ) : (
          <LoadingLines label={t("正在加载核心指标", "Loading the core lines")} />
        )
      ) : (
        <>
          {view.notice && <p className="break-words text-caption text-warning" role="status">{view.notice}</p>}
          {view.pending.length > 0 && (
            <div className="space-y-0.5 text-caption text-faint-foreground">
              {view.pending.map((line) => (
                <p key={line} className="break-words">{line}</p>
              ))}
            </div>
          )}
          <ul className="divide-y divide-surface-border">
            {view.rows.map((row, index) => {
              const line = p.answer?.lines?.[index];
              const kind = line?.line;
              return (
                <li
                  key={row.line}
                  className={cx(
                    "min-w-0 py-4 first:pt-0 last:pb-0",
                    row.north_star.tone === "warning" && "border-l-2 border-l-warning pl-3",
                  )}
                >
                  <div className={cx("mb-3", CAPS_LABEL)}>{row.line}</div>
                  <div className="grid min-w-0 grid-cols-1 gap-4 lg:grid-cols-[minmax(0,460px)_minmax(0,1fr)]">
                    <KpiChart
                      title={row.north_star.name}
                      value={row.north_star.value}
                      labels={(line?.north_star?.trend ?? []).map((pt) => pt.day.slice(5))}
                      tooltipLabels={(line?.north_star?.trend ?? []).map((pt) => pt.day)}
                      series={[
                        {
                          label: row.north_star.name,
                          color: "var(--aui-primary)",
                          values: (line?.north_star?.trend ?? []).map((pt) => pt.value),
                        },
                      ]}
                      format={(v) => unitWords(line?.north_star?.unit ?? "count", v, locale)}
                      footer={
                        row.north_star.target === undefined
                          ? row.north_star.range
                          : `${row.north_star.range} · ${row.north_star.target}`
                      }
                      emptyText={t("暂无趋势：采样天数不足 2 天", "no trend yet: fewer than two days sampled")}
                    />
                    <div className="min-w-0 space-y-3">
                      {(kind === "sustainability" || kind === "recoverability") && (
                        <MetricList
                          label={t("恢复演练", "Restore drills")}
                          items={view.drills.map((d, i) => ({
                            key: `${i}:${d.name}`,
                            name: d.name,
                            text: d.text,
                            tone: d.tone,
                            title: d.detail,
                          }))}
                        />
                      )}
                      {kind === "performance" && (
                        <MetricList
                          label={t("按项目统计提交到上线耗时", "Report to live by mission")}
                          heading
                          items={view.byMission.map((m, i) => ({
                            key: `${i}:${m.name}`,
                            name: m.name,
                            text: m.text,
                            tone: m.tone,
                          }))}
                        />
                      )}
                      {kind === "storage" && (
                        <>
                          <MetricList
                            label={t("按归属统计临时区", "Scratch by owner")}
                            heading
                            items={view.scratch.map((f, i) => ({
                              key: `${i}:${f.detail}`,
                              name: f.name,
                              text: f.text,
                              tone: f.tone,
                              title: f.detail,
                            }))}
                          />
                          <MetricList
                            label={t("已落地目标残留临时区", "Scratch of landed objectives")}
                            heading
                            items={view.landedScratch.map((o, i) => ({
                              key: `${i}:${o.name}`,
                              name: o.name,
                              text: o.text,
                            }))}
                          />
                        </>
                      )}
                      <GuardrailGrid marks={row.guardrails} figures={line?.guardrails} />
                      <GuardrailGrid
                        marks={row.readings}
                        figures={line?.readings}
                        ariaLabel={t("观测读数", "Readings")}
                      />
                    </div>
                  </div>
                </li>
              );
            })}
          </ul>
        </>
      )}
    </div>
  );
}

function CoreLinesLive() {
  const now = useNow(60_000);
  const lines = useStorePoll("core-lines", fetchCoreLines, CORE_LINES_POLL_MS, {
    live: ["core_lines"],
    keepInterval: true,
    initial: () => peekApi("/api/core-lines", coreLinesAnswer),
  });
  return <CoreLinesBody answer={lines.data} error={lines.data ? null : lines.error} now={now} />;
}

export function CoreLinesSection({ defaultOpen = false }: { defaultOpen?: boolean }) {
  const { t } = useLocale();
  const [open, setOpen] = useState(defaultOpen);
  return (
    <details
      open={open}
      className="group min-w-0 rounded-card bg-surface shadow-card"
      onToggle={(e) => {
        if (e.currentTarget.open !== open) setOpen(e.currentTarget.open);
      }}
    >
      <summary
        className={cx(
          "flex cursor-pointer list-none items-center gap-2 rounded-card px-4 py-3 text-label font-semibold text-foreground select-none hover:bg-surface-hover [&::-webkit-details-marker]:hidden",
          FOCUS_RING_INSET,
        )}
      >
        <ChevronRight
          size={13}
          aria-hidden="true"
          className="text-faint-foreground transition-transform group-open:rotate-90"
        />
        <Activity size={14} aria-hidden="true" className="text-muted-foreground" />
        {t("核心指标线", "Core lines")}
      </summary>
      {open && (
        <div className="border-t border-surface-border px-4 py-4">
          <CoreLinesLive />
        </div>
      )}
    </details>
  );
}
