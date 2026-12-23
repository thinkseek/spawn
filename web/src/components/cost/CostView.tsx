import { useEffect, useState } from "react";
import { CircleDollarSign, TriangleAlert, X } from "lucide-react";

import { useStorePoll } from "../../storePoll";
import {
  costRowHref, costView, coverageView, dashboard, fetchCost, formatUsd, peekCost, reconciliationView, rowLines,
  unpricedNoteTitle, unpricedShort, unpricedWord, type CostView as Figures, type Fold, type Row,
} from "../../cost.ts";
import {
  CAPS_LABEL, Card, CardHeader, FOCUS_RING, LiveStatus, NoticeBanner, PageShell, cx, useLocale,
} from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";
import { CostCoverage } from "./CostCoverage";
import { CostDashboard } from "./CostDashboard";
import { CostReconciliation } from "./CostReconciliation";
import { SegmentedControl } from "../aui/kit";

const POLL_MS = 30_000;
const WINDOWS = ["24h", "7d"] as const;
type WindowId = (typeof WINDOWS)[number];

export async function warmCost(): Promise<void> {
  await fetchCost("24h", null, new AbortController().signal);
}

export function UnpricedMark({ text, label = text }: { text: string; label?: string }) {
  const { t } = useLocale();
  return (
    <span
      data-cost-unpriced
      title={t(
        `${text}：这些 token 所用模型未在 SPAWN_MODEL_PRICES 中定价，只计数、不计费`,
        `${text}: these tokens ran on a model SPAWN_MODEL_PRICES does not price; they are counted, their cost is not`,
      )}
      className="min-w-0 break-words rounded bg-wait-tint px-1 py-px font-medium text-warning"
    >
      {label}
    </span>
  );
}

export function CostRowHeader(p: {
  keyText: string;
  label: string | null;
  usd: string;
  share: string | null;
  locale: "zh" | "en";
  shareTitle?: string;
}) {
  return (
    <div className="flex min-w-0 items-baseline gap-2">
      <span
        className={cx("font-mono text-muted-foreground", p.label ? "shrink-0" : "min-w-0 truncate")}
        title={p.keyText}
      >
        {p.keyText}
      </span>
      {p.label && (
        <span className="min-w-0 flex-1 truncate text-foreground" title={p.label}>
          {p.label}
        </span>
      )}
      <span
        className={cx(
          "tnum ml-auto shrink-0 whitespace-nowrap",
          p.usd === "unpriced" ? "text-warning" : "text-foreground",
        )}
      >
        {p.usd === "unpriced" ? unpricedWord(p.locale) : p.usd}
      </span>
      {p.share !== null && (
        <span title={p.shareTitle} className="tnum w-9 shrink-0 text-right text-micro text-faint-foreground">
          {p.share}
        </span>
      )}
    </div>
  );
}

const LISTS = { Missions: "任务", Tasks: "子任务", Agents: "Agent" } as const;

function Rows(p: { title: keyof typeof LISTS; rows: Row[]; more?: Fold | null }) {
  const { title, rows, more = null } = p;
  const { locale, t } = useLocale();
  return (
    <div className="min-w-0">
      <div className={cx("px-4 pt-3 pb-1", CAPS_LABEL)}>{t(LISTS[title], title)}</div>
      {rows.length === 0 ? (
        <p className="px-4 pb-2 text-caption text-faint-foreground">
          {t("本窗口无记录。", "None in this window.")}
        </p>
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
                  <CostRowHeader
                    keyText={first.key}
                    label={first.label}
                    usd={first.usd}
                    share={first.share}
                    locale={locale}
                    shareTitle={t("占本窗口美元支出的比例", "Its share of this window's dollars")}
                  />
                  {second.length > 0 && (
                    <div className="mt-0.5 flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 text-micro">
                      {second.map((text, index) =>
                        index === 0 && row.unpriced_text ? (
                          <UnpricedMark key={text} text={text} label={row.unpriced_short ?? text} />
                        ) : (
                          <span
                            key={text}
                            title={t(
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
              title={t(
                "前十名之外的其余条目，合并为一行",
                "The rest of this window's rows, past the ten costliest, folded into one line",
              )}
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

function Notice({ figures }: { figures: Figures }) {
  if (!figures.unpriced_note && !figures.since) return null;
  return (
    <div data-cost-notice role="note">
      <NoticeBanner tone="warn" icon={<TriangleAlert size={14} aria-hidden="true" />}>
        <div className="space-y-0.5 break-words">
          {figures.unpriced_note && (
            <p title={unpricedNoteTitle(figures)}>
              {figures.unpriced_note_compact ?? figures.unpriced_note}
            </p>
          )}
          {figures.since && <p>{figures.since}</p>}
        </div>
      </NoticeBanner>
    </div>
  );
}

export function CostView(p: { initialMissionId?: number | null; onNavigateHash?: (hash: string) => void } = {}) {
  const { initialMissionId = null, onNavigateHash } = p;
  const { locale, t } = useLocale();
  const [picked, setPicked] = useState<WindowId>("24h");
  const [missionId, setMissionId] = useState<number | null>(initialMissionId);
  useEffect(() => {
    setMissionId(initialMissionId);
  }, [initialMissionId]);
  const pollKey = missionId !== null ? `cost-${picked}-m${missionId}` : `cost-${picked}`;
  const poll = useStorePoll(pollKey, (signal) => fetchCost(picked, missionId, signal), POLL_MS, {
    initial: () => peekCost(picked, missionId),
  });
  const clearMissionFilter = () => {
    setMissionId(null);
    if (onNavigateHash) onNavigateHash("#/cost");
    else if (typeof window !== "undefined") window.location.hash = "#/cost";
  };
  const windowOptions = WINDOWS.map((id) => ({
    value: id,
    label: id === "24h" ? t("近 24 小时", "Last 24 h") : t("近 7 天", "Last 7 days"),
  }));
  const label = windowOptions.find((w) => w.value === picked)?.label ?? picked;
  const data =
    poll.data && poll.data.window === picked && (poll.data.mission ?? null) === missionId
      ? poll.data
      : null;
  const figures = data ? costView(data, locale) : null;
  const recon = data ? reconciliationView(data, locale) : null;
  const activeMissionName =
    missionId !== null ? (data?.missions.find((e) => e.mission === missionId)?.name ?? null) : null;

  return (
    <PageShell
      repeatsNav
      title={<h1 className="text-body font-semibold text-foreground">{t("费用统计", "Cost")}</h1>}
      actions={
        <>
          {missionId !== null && (
            <span
              data-testid="cost-mission-filter"
              className="inline-flex h-7 items-center gap-1.5 rounded-chip bg-info-tint px-2.5 text-caption font-medium text-info"
            >
              <span className="max-w-48 truncate">
                {activeMissionName
                  ? t(
                      `项目 #${missionId} · ${activeMissionName}`,
                      `Project #${missionId} · ${activeMissionName}`,
                    )
                  : t(`项目 #${missionId}`, `Project #${missionId}`)}
              </span>
              <button
                type="button"
                data-testid="cost-clear-mission"
                onClick={clearMissionFilter}
                aria-label={t("清除项目筛选", "Clear project filter")}
                className={cx(
                  "inline-flex size-4 items-center justify-center rounded-full hover:bg-info/15 pointer-coarse:-mr-1 pointer-coarse:size-9",
                  FOCUS_RING,
                )}
              >
                <X size={11} aria-hidden="true" />
              </button>
            </span>
          )}
          <SegmentedControl
            size="sm"
            aria-label={t("费用时间窗", "Cost window")}
            value={picked}
            onChange={(value) => setPicked(value)}
            options={windowOptions}
          />
          <LiveStatus error={poll.error} label={t("已同步", "Live")} />
        </>
      }
      bodyClassName="p-4 sm:p-5"
    >
      {data && figures ? (
        <div className="mx-auto flex max-w-[1440px] flex-col gap-4">
          <Notice figures={figures} />
          <CostDashboard view={dashboard(data, locale)} />
          <CostCoverage view={coverageView(data, locale)} />
          {recon && <CostReconciliation view={recon} />}
          <Card className="min-w-0">
            <CardHeader
              icon={<CircleDollarSign size={14} />}
              title={`${t("支出明细", "Breakdown")} · ${label}`}
              meta={
                <span className="text-caption text-faint-foreground">
                  {t("点击行查看详情", "Click a row to open it")}
                </span>
              }
            />
            <div className="grid grid-cols-1 lg:grid-cols-3 [&>*]:min-w-0">
              <Rows title="Missions" rows={figures.missions} />
              <Rows title="Tasks" rows={figures.tasks} more={figures.tasks_more} />
              <Rows title="Agents" rows={figures.agents} more={figures.agents_more} />
            </div>
          </Card>
          {data.sessions && data.sessions.rows.length > 0 && (
            <Card className="min-w-0" data-testid="cost-local-sessions">
              <CardHeader
                icon={<CircleDollarSign size={14} />}
                title={`${t("本机外部会话", "Local sessions")} · ${formatUsd(data.sessions.total.usd)}`}
                meta={
                  data.sessions.total.unpriced_tokens > 0 ? (
                    <UnpricedMark
                      text={unpricedShort(data.sessions.total.unpriced_tokens, locale) ?? ""}
                    />
                  ) : (
                    <span className="text-caption text-faint-foreground">
                      {t("Claude / T3 / Codex / AGY 本机会话", "Local Claude / T3 / Codex / AGY")}
                    </span>
                  )
                }
              />
              <ul className="divide-y divide-border/50 pb-1">
                {data.sessions.rows.slice(0, 10).map((row) => (
                  <li key={row.project} className="px-4 py-1.5 text-caption">
                    <CostRowHeader
                      keyText={row.project}
                      label={null}
                      usd={formatUsd(row.usd)}
                      share={null}
                      locale={locale}
                    />
                  </li>
                ))}
              </ul>
            </Card>
          )}
        </div>
      ) : (
        <Loading
          label={t("正在加载费用统计…", "Loading cost overview…")}
          className="mx-auto flex max-w-[1440px] flex-col gap-4"
        >
          <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
            {[0, 1, 2, 3].map((i) => (
              <Skeleton key={i} width="100%" height={84} radius={10} />
            ))}
          </div>
          <Skeleton width="100%" height={180} radius={12} />
          <Skeleton width="100%" height={200} radius={12} />
        </Loading>
      )}
    </PageShell>
  );
}
