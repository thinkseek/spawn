import { useEffect, useState } from "react";
import { CircleDollarSign, TriangleAlert, X } from "lucide-react";

import { peekApi, readApi } from "../../api";
import { useStorePoll } from "../../storePoll";
import type { CostAnswer, CostView as Figures, Fold, Row } from "../../cost.ts";
import {
  costApiUrl,
  costRowHref,
  costView,
  coverageView,
  dashboard,
  reconciliationView,
  rowLines,
  unpricedNoteTitle,
  unpricedWord,
} from "../../cost.ts";
import { Card, CardHeader, EmptyState, FOCUS_RING, LiveStatus, PageHeader, cx, tr, useLocale } from "../ui";
import { CostCoverage } from "./CostCoverage";
import { CostDashboard } from "./CostDashboard";
import { CostReconciliation } from "./CostReconciliation";
import { SegmentedControl } from "../aui/kit";

const POLL_MS = 30_000;

/** The windows the page can show; one at a time (GitHub #64). */
const WINDOWS = ["24h", "7d"] as const;

type WindowId = (typeof WINDOWS)[number];

const costAnswer = (raw: unknown) => raw as CostAnswer;

function fetchCost(window: string, missionId: number | null, signal: AbortSignal): Promise<CostAnswer> {
  return readApi(costApiUrl(window, missionId), signal, costAnswer);
}

/** Read the view's first answer ahead of a click (routePrefetch.ts). */
export async function warmCost(): Promise<void> {
  await fetchCost("24h", null, new AbortController().signal);
}

/** The mark of a row whose figure leaves out use on a model with no
 * price: `text` says how many tokens in full ("+ 485,321,042 tokens
 * unpriced"), in its title; it shows `label` when given, compact ("+485M
 * unpriced"), else `text`. CostDashboard's model bars use it too. */
export function UnpricedMark({ text, label = text }: { text: string; label?: string }) {
  const { locale } = useLocale();
  return (
    <span
      data-cost-unpriced
      title={tr(
        locale,
        `${text}：这些 token 所用模型未在 SPAWN_MODEL_PRICES 中定价，只计数、不计费`,
        `${text}: these tokens ran on a model SPAWN_MODEL_PRICES does not price; they are counted, their cost is not`,
      )}
      className="min-w-0 break-words rounded bg-wait-tint px-1 py-px font-medium text-warning"
    >
      {label}
    </span>
  );
}

/** A row's share of the window's dollars ("14%", "<1%"); nothing when the
 * window cost nothing priced. */
function ShareMark({ share }: { share: string | null }) {
  const { locale } = useLocale();
  if (share === null) return null;
  return (
    <span
      title={tr(locale, "占本窗口美元支出的比例", "Its share of this window's dollars")}
      className="tnum w-9 shrink-0 text-right text-micro text-faint-foreground"
    >
      {share}
    </span>
  );
}

/** The three lists of the breakdown, keyed by their English title. */
const LISTS = {
  Missions: { zh: "任务" },
  Tasks: { zh: "子任务" },
  Agents: { zh: "Agent" },
} as const;

function Rows({ title, rows, more = null }: { title: keyof typeof LISTS; rows: Row[]; more?: Fold | null }) {
  const { locale } = useLocale();
  const list = LISTS[title];
  return (
    <div className="min-w-0">
      <div className="px-4 pt-3 pb-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
        {tr(locale, list.zh, title)}
      </div>
      {rows.length === 0 ? (
        <p className="px-4 pb-2 text-caption text-faint-foreground">{tr(locale, "本窗口无记录。", "None in this window.")}</p>
      ) : (
        <ul className="pb-2">
          {rows.map((row) => {
            const { first, second } = rowLines(row);
            return (
              <li key={first.key} className="min-w-0 text-caption">
                <a
                  href={costRowHref(title, row)}
                  data-cost-row-link
                  className="block min-w-0 px-4 py-1 transition-colors hover:bg-surface-hover focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
                >
                  {/* First line: the amount and share never shrink or leave
                      the column; the label truncates before anything else
                      gives way (objective 079). */}
                  <div className="flex min-w-0 items-baseline gap-2">
                    <span
                      className={cx(
                        "font-mono text-muted-foreground",
                        first.label ? "shrink-0" : "min-w-0 truncate",
                      )}
                      title={first.key}
                    >
                      {first.key}
                    </span>
                    {first.label && (
                      <span className="min-w-0 flex-1 truncate text-foreground" title={first.label}>
                        {first.label}
                      </span>
                    )}
                    <span
                      className={cx(
                        "tnum ml-auto shrink-0 whitespace-nowrap",
                        first.usd === "unpriced" ? "text-warning" : "text-foreground",
                      )}
                    >
                      {first.usd === "unpriced" ? unpricedWord(locale) : first.usd}
                    </span>
                    <ShareMark share={first.share} />
                  </div>
                  {/* Second line: the unpriced mark's text and the per-landing
                      text, in full, wrapping if it must. */}
                  {second.length > 0 && (
                    <div className="mt-0.5 flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 text-micro">
                      {second.map((text, index) =>
                        // rowLines puts the unpriced mark's text first.
                        index === 0 && row.unpriced_text ? (
                          <UnpricedMark key={text} text={text} label={row.unpriced_short ?? text} />
                        ) : (
                          <span
                            key={text}
                            title={tr(
                              locale,
                              "该任务已定价美元 ÷ 其在窗口内落地或被验收的子任务数",
                              "This mission's priced dollars over its tasks that landed or were accepted in the window",
                            )}
                            className="tnum min-w-0 break-words text-faint-foreground"
                          >
                            {text}
                          </span>
                        ),
                      )}
                    </div>
                  )}
                </a>
              </li>
            );
          })}
          {more && (
            <li
              data-cost-fold
              title={tr(locale, "前十名之外的其余条目，合并为一行", "The rest of this window's rows, past the ten costliest, folded into one line")}
              className="tnum px-4 py-1 text-caption text-muted-foreground"
            >
              {more.text}
            </li>
          )}
        </ul>
      )}
    </div>
  );
}

/** The page's one note, above everything: how many tokens no price counts
 * (compact, the exact count and how to price them in its title), and since
 * when the record counts when the window starts before it. */
function Notice({ figures }: { figures: Figures }) {
  if (!figures.unpriced_note && !figures.since) return null;
  return (
    <div
      data-cost-notice
      role="note"
      className="flex min-w-0 items-start gap-2 rounded-card border border-warning/30 bg-wait-tint px-3 py-2 text-caption text-warning"
    >
      <TriangleAlert size={14} aria-hidden="true" className="mt-0.5 shrink-0" />
      <div className="min-w-0 space-y-0.5 break-words">
        {figures.unpriced_note && (
          <p title={unpricedNoteTitle(figures)}>{figures.unpriced_note_compact ?? figures.unpriced_note}</p>
        )}
        {figures.since && <p>{figures.since}</p>}
      </div>
    </div>
  );
}

/** The breakdown: each mission (with its own dollars per landing), the ten
 * costliest tasks and agents, the rest of each folded into one line. */
function Breakdown({ label, figures }: { label: string; figures: Figures }) {
  const { locale } = useLocale();
  return (
    <Card className="min-w-0">
      <CardHeader
        icon={<CircleDollarSign size={14} />}
        title={`${tr(locale, "支出明细", "Breakdown")} · ${label}`}
        meta={<span className="text-caption text-faint-foreground">{tr(locale, "点击行查看详情", "Click a row to open it")}</span>}
      />
      <div className="grid grid-cols-1 lg:grid-cols-3 [&>*]:min-w-0">
        <Rows title="Missions" rows={figures.missions} />
        <Rows title="Tasks" rows={figures.tasks} more={figures.tasks_more} />
        <Rows title="Agents" rows={figures.agents} more={figures.agents_more} />
      </div>
    </Card>
  );
}

/**
 * What the fleet's model calls cost over the last 24 hours or 7 days (one
 * window at a time, picked at the top), in US dollars. First, once, the
 * note on tokens no price counts (and since when the record counts); then
 * the dashboard (GitHub #64, [`CostDashboard`]): four tiles, the spend by
 * hour or day, each mission's daily budget as a gauge and the top five
 * models; then the one breakdown: each mission (with its own dollars per
 * landing), the ten costliest tasks and agents, the rest folded into one
 * line ("3 more tasks · $1.80"), each row with its share of the window and
 * a link to its mission or agent. A figure of only unpriced use reads
 * "unpriced", never $0.00. Strictly read-only.
 */
export function CostView({
  initialMissionId = null,
  onNavigateHash,
}: {
  initialMissionId?: number | null;
  onNavigateHash?: (hash: string) => void;
} = {}) {
  const { locale } = useLocale();
  const [picked, setPicked] = useState<WindowId>("24h");
  const [missionId, setMissionId] = useState<number | null>(initialMissionId);
  useEffect(() => {
    setMissionId(initialMissionId);
  }, [initialMissionId]);
  const url = costApiUrl(picked, missionId);
  const pollKey = missionId !== null ? `cost-${picked}-m${missionId}` : `cost-${picked}`;
  const poll = useStorePoll(pollKey, (signal) => fetchCost(picked, missionId, signal), POLL_MS, {
    initial: () => peekApi(url, costAnswer),
  });
  const clearMissionFilter = () => {
    setMissionId(null);
    if (onNavigateHash) {
      onNavigateHash("#/cost");
    } else if (typeof window !== "undefined") {
      window.location.hash = "#/cost";
    }
  };
  const windowOptions = WINDOWS.map((id) => ({
    value: id,
    label: id === "24h" ? tr(locale, "近 24 小时", "Last 24 h") : tr(locale, "近 7 天", "Last 7 days"),
  }));
  const label = windowOptions.find((window) => window.value === picked)?.label ?? picked;
  // A poll of the window or mission picked before keeps its data until the new
  // one answers: show it only when it matches both the picked window and mission.
  const data =
    poll.data &&
    poll.data.window === picked &&
    (poll.data.mission ?? null) === missionId
      ? poll.data
      : null;
  const figures = data ? costView(data, locale) : null;
  const recon = data ? reconciliationView(data, locale) : null;
  const activeMissionName =
    missionId !== null
      ? (data?.missions.find((entry) => entry.mission === missionId)?.name ?? null)
      : null;
  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={<h1 className="text-body font-semibold text-foreground">{tr(locale, "费用统计", "Cost")}</h1>}
      >
        {missionId !== null && (
          <span
            data-testid="cost-mission-filter"
            className="inline-flex h-7 items-center gap-1.5 rounded-chip bg-info-tint px-2.5 text-caption font-medium text-info"
          >
            <span className="max-w-48 truncate">
              {activeMissionName
                ? tr(locale, `项目 #${missionId} · ${activeMissionName}`, `Project #${missionId} · ${activeMissionName}`)
                : tr(locale, `项目 #${missionId}`, `Project #${missionId}`)}
            </span>
            <button
              type="button"
              data-testid="cost-clear-mission"
              onClick={clearMissionFilter}
              aria-label={tr(locale, "清除项目筛选", "Clear project filter")}
              className={cx(
                "inline-flex size-4 items-center justify-center rounded-full hover:bg-info/15",
                FOCUS_RING,
              )}
            >
              <X size={11} aria-hidden="true" />
            </button>
          </span>
        )}
        <SegmentedControl
          size="sm"
          aria-label={tr(locale, "费用时间窗", "Cost window")}
          value={picked}
          onChange={(value) => setPicked(value)}
          options={windowOptions}
        />
        <LiveStatus error={poll.error} label="" />
      </PageHeader>
      <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-5">
        {data && figures ? (
          <div className="flex flex-col gap-4">
            <Notice figures={figures} />
            <CostDashboard view={dashboard(data, locale)} />
            <CostCoverage view={coverageView(data, locale)} />
            {recon && <CostReconciliation view={recon} />}
            <Breakdown label={label} figures={figures} />
          </div>
        ) : (
          <EmptyState title={tr(locale, "正在加载…", "Loading…")} />
        )}
      </div>
    </main>
  );
}
