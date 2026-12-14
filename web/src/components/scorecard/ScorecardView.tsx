import { ChevronRight, Gauge, Info, OctagonAlert, Target } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { peekApi, readApi } from "../../api";
import { useStorePoll, useStoreResetCount } from "../../storePoll";
import type { FleetHealth } from "../../fleet";
import { decisionsFromApi, decisionsFromHealth } from "../../fleetDecisions";
import { relativeTime } from "../../format";
import type { Locale } from "../../i18n";
import type { Missions } from "../../missions";
import { isQuietScope, orderScopes } from "../../ordering";
import {
  DIMENSION_INFO,
  DIMENSION_KEYS,
  WINDOW_PRESETS,
  dimensionParts,
  fetchScorecard,
  formatValue,
  normalizeScorecard,
  nUnit,
  rawTitle,
  say,
  scopeLabel,
  scorecardQuery,
  showCell,
  showValue,
  trendMark,
  type DimensionKey,
  type Dimensions,
  type Scorecard,
  type ScorecardDay,
  type ScorecardScope,
  type TrendTone,
  type WindowPreset,
} from "../../scorecard";
import { hasSystemFriction } from "../../systemFriction";
import { ownerRunsTileNote, tileNote, type GateSpending } from "../../scorecardFormat";
import { SectionLabel } from "../fleet/bits";
import { Collapsible } from "../missions/parts";
import { Card, EmptyState, LiveStatus, PageHeader, cx, tr, useLocale, useNow } from "../ui";
import { ViewToggle, useStoredChoice, type ViewOption } from "../ViewToggle";
import { keptAnswer } from "../../keptAnswer.ts";
import { settlingNote } from "../../settling.ts";
import { tokenReachNote } from "../../tokenReach.ts";
import { CoreLinesSection } from "./CoreLines";
import { FleetDecisions } from "./FleetDecisions";
import { SystemFrictionPanel } from "./SystemFriction";

const POLL_MS = 60_000;
const WINDOW_OPTIONS: ReadonlyArray<ViewOption<WindowPreset>> = WINDOW_PRESETS.map((p) => ({
  id: p,
  label: p,
  icon: null,
}));
const TONE_STYLE: Record<TrendTone, string> = {
  good: "bg-ok-tint text-success ring-success/25",
  bad: "bg-fail-tint text-destructive ring-destructive/25",
  flat: "bg-muted text-muted-foreground ring-surface-border",
};

interface Loaded {
  card: Scorecard;
  at_ms: number;
}

const firstLine = (text: string | null): string | null => {
  const line = text
    ?.split("\n")
    .map((p) => p.trim())
    .find(Boolean);
  return line ? line.replace(/^#+\s*/, "") : null;
};

const missionOption = (id: number, title: string | undefined, locale: Locale): string => {
  const name = tr(locale, `任务 #${id}`, `Mission #${id}`);
  if (!title) return name;
  return `${name} — ${title.length > 48 ? `${title.slice(0, 47)}…` : title}`;
};

export function ScorecardView({
  missions,
  health,
}: {
  missions: Missions | null;
  health: FleetHealth | null;
}) {
  useNow(10_000);
  const { locale } = useLocale();
  const [since, chooseSince] = useStoredChoice<WindowPreset>(
    "spawn.scorecard.window",
    WINDOW_PRESETS,
    "7d",
  );
  const resetCount = useStoreResetCount();
  const [missionState, setMissionState] = useState<{ epoch: number; id: number | null }>({
    epoch: resetCount,
    id: null,
  });
  const mission = missionState.epoch === resetCount ? missionState.id : null;
  const setMission = (next: number | null | ((prev: number | null) => number | null)): void =>
    setMissionState((prev) => ({
      epoch: resetCount,
      id: typeof next === "function" ? next(prev.epoch === resetCount ? prev.id : null) : next,
    }));

  const query = { mission, since };
  const scorecard = useStorePoll<Loaded>(
    `scorecard${scorecardQuery(query)}`,
    async (signal) => ({ card: await fetchScorecard(query, signal), at_ms: Date.now() }),
    POLL_MS,
    {
      initial: () => {
        const card = peekApi(`/api/scorecard${scorecardQuery(query)}`, normalizeScorecard);
        return card && { card, at_ms: card.until_ms ?? Date.now() };
      },
    },
  );
  const [lastLoadedState, setLastLoadedState] = useState<{ epoch: number; value: Loaded } | null>(
    null,
  );
  useEffect(() => {
    if (scorecard.data) setLastLoadedState({ epoch: resetCount, value: scorecard.data });
  }, [scorecard.data, resetCount]);
  const effectiveLastLoaded =
    lastLoadedState !== null && lastLoadedState.epoch === resetCount ? lastLoadedState.value : null;
  const { shown: loaded, refreshing } = keptAnswer(
    scorecard.data,
    scorecard.error,
    effectiveLastLoaded,
  );
  const data = loaded?.card ?? null;

  const fleetWindow = useStorePoll(
    `scorecard-fleet?window=${since}`,
    (signal) => readApi(`/api/scorecard/fleet?window=${since}`, signal, decisionsFromApi),
    POLL_MS,
    { initial: () => peekApi(`/api/scorecard/fleet?window=${since}`, decisionsFromApi) },
  );
  const decisions = fleetWindow.data ?? (health ? decisionsFromHealth(health) : null);

  const titles = useMemo(() => {
    const out = new Map<number, string>();
    for (const e of missions?.missions ?? [])
      if (e.id !== null) out.set(e.id, firstLine(e.text) ?? "");
    return out;
  }, [missions]);
  const scopes = useMemo(
    () =>
      data
        ? orderScopes(data.scopes, missions?.missions ?? []).filter(
            (s) => mission === null || s.mission === mission,
          )
        : [],
    [data, missions, mission],
  );

  const [seenState, setSeenState] = useState<{ epoch: number; ids: number[] }>({
    epoch: 0,
    ids: [],
  });
  useEffect(() => {
    const ids = (data?.scopes ?? [])
      .map((s) => s.mission)
      .filter((id): id is number => id !== null);
    if (ids.length === 0) return;
    setSeenState((cur) => {
      if (cur.epoch !== resetCount) return { epoch: resetCount, ids };
      const merged = new Set([...cur.ids, ...ids]);
      return merged.size === cur.ids.length ? cur : { epoch: resetCount, ids: [...merged] };
    });
  }, [data, resetCount]);
  const seen = seenState.epoch === resetCount ? seenState.ids : [];
  const choices = useMemo(() => {
    const ids = new Set<number>([...seen, ...titles.keys()]);
    if (mission !== null) ids.add(mission);
    return [...ids].sort((a, b) => a - b);
  }, [seen, titles, mission]);

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={
          <h1 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "评分卡", "Scorecard")}
          </h1>
        }
      >
        <ViewToggle
          label={tr(locale, "时间窗", "Window")}
          options={WINDOW_OPTIONS}
          value={since}
          onChange={chooseSince}
        />
        <ScopeSelect
          value={mission}
          onChange={setMission}
          choices={choices}
          titles={titles}
          className="hidden h-7 max-w-56 sm:block"
        />
        <LiveStatus
          error={scorecard.error}
          label={
            refreshing
              ? tr(locale, "更新中…", "Updating…")
              : loaded
                ? `${tr(locale, "更新于", "Updated")} ${relativeTime(loaded.at_ms, locale)}`
                : tr(locale, "连接中", "Connecting")
          }
        />
      </PageHeader>

      <div className="flex shrink-0 items-center gap-2 border-b border-surface-border px-3 py-2 sm:hidden">
        <span className="text-caption text-muted-foreground">{tr(locale, "作用域", "Scope")}</span>
        <ScopeSelect
          value={mission}
          onChange={setMission}
          choices={choices}
          titles={titles}
          className="h-7 min-w-0 flex-1"
        />
      </div>

      {!data ? (
        <div className="grid flex-1 place-items-center px-6 text-center">
          <p className="max-w-xl text-caption text-faint-foreground">
            {scorecard.error
              ? `${tr(locale, "评分卡加载失败：", "Could not load the scorecard: ")}${scorecard.error}`
              : tr(locale, "正在加载评分卡…", "Loading the scorecard…")}
          </p>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[1600px] flex-col gap-5 p-4 sm:p-6">
            {scorecard.error && (
              <div className="flex items-start gap-2 rounded-md border border-destructive/30 bg-fail-tint px-3 py-2">
                <OctagonAlert size={14} className="mt-0.5 shrink-0 text-destructive" />
                <div className="min-w-0 text-label">
                  <span className="font-medium text-destructive">
                    {tr(locale, "最近一次刷新失败", "The last refresh failed")}
                  </span>
                  <span className="text-foreground/85"> — {scorecard.error}</span>
                  <div className="text-caption text-muted-foreground">
                    {tr(locale, "显示的是", "Showing the answer from")}{" "}
                    {relativeTime(loaded?.at_ms, locale)}
                    {tr(locale, "的结果。", ".")}
                  </div>
                </div>
              </div>
            )}
            <WindowNotes card={data} />
            {scopes.length === 0 ? (
              <Card>
                <EmptyState
                  icon={<Gauge size={20} />}
                  title={tr(locale, "暂无可评分数据", "Nothing to score")}
                  hint={tr(
                    locale,
                    "此时间窗内没有舰队或任务数据。",
                    "No fleet or mission scope in this window.",
                  )}
                />
              </Card>
            ) : (
              <>
                {scopes
                  .filter((s) => !isQuietScope(s))
                  .map((scope, index) => (
                    <ScopeCard
                      key={`${scope.scope}-${scope.mission ?? "all"}-${index}`}
                      scope={scope}
                      minN={data.min_n}
                      title={scope.mission === null ? null : (titles.get(scope.mission) ?? null)}
                      sinceMs={data.since_ms}
                      ownerRunsFromMs={data.owner_runs_from_ms}
                    />
                  ))}
                <QuietScopes scopes={scopes.filter(isQuietScope)} window={since} titles={titles} />
              </>
            )}
            <FleetDecisions decisions={decisions} mission={mission} />
            {mission === null && <CoreLinesSection />}
          </div>
        </div>
      )}
    </main>
  );
}

function ScopeSelect({
  value,
  onChange,
  choices,
  titles,
  className,
}: {
  value: number | null;
  onChange: (mission: number | null) => void;
  choices: number[];
  titles: Map<number, string>;
  className?: string;
}) {
  const { locale } = useLocale();
  return (
    <select
      aria-label={tr(locale, "作用域", "Scope")}
      value={value === null ? "" : String(value)}
      onChange={(e) => onChange(e.target.value === "" ? null : Number(e.target.value))}
      className={cx(
        "truncate rounded-md border border-surface-border bg-surface px-2 text-caption " +
          "font-medium text-foreground transition-colors hover:border-border-strong " +
          "focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring",
        className,
      )}
    >
      <option value="">{tr(locale, "全部作用域", "All scopes")}</option>
      {choices.map((id) => (
        <option key={id} value={String(id)}>
          {missionOption(id, titles.get(id), locale)}
        </option>
      ))}
    </select>
  );
}

function WindowNotes({ card }: { card: Scorecard }) {
  const { locale } = useLocale();
  const notes = [settlingNote(card, locale), tokenReachNote(card, locale)].filter(
    (n): n is string => n !== null,
  );
  if (notes.length === 0) return null;
  return (
    <div
      role="note"
      className="flex min-w-0 items-start gap-2 rounded-md border border-surface-border bg-surface px-3 py-2 text-caption text-muted-foreground"
    >
      <Info size={14} aria-hidden="true" className="mt-0.5 shrink-0 text-faint-foreground" />
      <div className="min-w-0 space-y-0.5 break-words">
        {notes.map((n) => (
          <p key={n}>{n}</p>
        ))}
      </div>
    </div>
  );
}

function QuietScopes({
  scopes,
  window,
  titles,
}: {
  scopes: ScorecardScope[];
  window: WindowPreset;
  titles: Map<number, string>;
}) {
  const { locale } = useLocale();
  if (scopes.length === 0) return null;
  return (
    <Card className="min-w-0">
      <ul className="divide-y divide-surface-border">
        {scopes.map((scope, index) => {
          const title = scope.mission === null ? null : titles.get(scope.mission);
          return (
            <li
              key={`${scope.mission ?? "all"}-${index}`}
              className="flex min-w-0 items-center gap-2 px-4 py-2 text-caption"
            >
              <Target size={13} aria-hidden="true" className="shrink-0 text-faint-foreground" />
              <span className="shrink-0 font-medium text-muted-foreground">
                {scopeLabel(scope, locale)} ·{" "}
                {tr(locale, `${window} 内无落地`, `no landings in ${window}`)}
              </span>
              {title && (
                <span className="min-w-0 truncate text-faint-foreground" title={title}>
                  {title}
                </span>
              )}
            </li>
          );
        })}
      </ul>
    </Card>
  );
}

function ScopeCard({
  scope,
  minN,
  title,
  sinceMs,
  ownerRunsFromMs,
}: {
  scope: ScorecardScope;
  minN: number;
  title: string | null;
  sinceMs: number | null;
  ownerRunsFromMs: number | null | undefined;
}) {
  const { locale } = useLocale();
  const landings = scope.dimensions.throughput.n;
  return (
    <Card className="min-w-0">
      <header className="flex min-w-0 flex-wrap items-center gap-2 border-b border-surface-border px-4 py-2.5">
        <span className="flex shrink-0 text-faint-foreground">
          {scope.scope === "fleet" ? <Gauge size={14} /> : <Target size={14} />}
        </span>
        <h2 className="text-label font-semibold text-foreground">{scopeLabel(scope, locale)}</h2>
        {title && (
          <span
            className="min-w-0 flex-1 truncate text-caption text-muted-foreground"
            title={title}
          >
            {title}
          </span>
        )}
        <span className="tnum ml-auto text-caption text-muted-foreground">
          {landings} {nUnit("throughput", landings, locale)}
        </span>
      </header>
      <div
        data-sc-kpi-grid
        className="grid grid-cols-2 gap-3 p-4 sm:gap-4 lg:grid-cols-3 [&>*]:min-w-0"
      >
        {DIMENSION_KEYS.map((key) => (
          <DimensionTile
            key={key}
            dimKey={key}
            dimensions={scope.dimensions}
            minN={minN}
            ownerNote={ownerRunsTileNote(key, sinceMs, ownerRunsFromMs, locale)}
          />
        ))}
      </div>
      {hasSystemFriction(scope.systemFriction) && (
        <div className="border-t border-surface-border px-4 py-3">
          <SystemFrictionPanel friction={scope.systemFriction} />
        </div>
      )}
      <div className="border-t border-surface-border px-4 py-3">
        {scope.days.length === 0 ? (
          <SectionLabel>
            {tr(locale, "按天 · 此时间窗无数据", "Per day · no days in this window")}
          </SectionLabel>
        ) : (
          <Collapsible
            label={`${tr(locale, "按天（UTC）", "Per day (UTC)")} · ${scope.days.length}`}
          >
            <DaysTable days={scope.days} minN={minN} />
          </Collapsible>
        )}
      </div>
    </Card>
  );
}

function DimensionTile({
  dimKey,
  dimensions,
  minN,
  ownerNote,
}: {
  dimKey: DimensionKey;
  dimensions: Dimensions;
  minN: number;
  ownerNote: string | null;
}) {
  const { locale } = useLocale();
  const dimension = dimensions[dimKey];
  const info = DIMENSION_INFO[dimKey];
  const label = say(locale, info.label);
  const shown = showValue(dimKey, dimension, minN, locale);
  const mark = trendMark(dimension.trend, dimension.better, locale);
  const previous = formatValue(dimKey, dimension.previous);
  const groups = dimensionParts(dimKey, dimensions);
  const note = tileNote(dimKey, dimension as GateSpending, locale);

  return (
    <section
      aria-label={label}
      className="flex min-w-0 flex-col gap-2 rounded-md border border-surface-border bg-page-canvas/40 p-3 sm:p-4"
    >
      <div className="flex min-w-0 items-center gap-1.5">
        <div className="min-w-0 flex-1 truncate text-caption text-muted-foreground" title={label}>
          {label}
        </div>
        {mark && (
          <span
            title={`${mark.label}${dimension.previous === null ? "" : ` (${tr(locale, "上一窗口", "previous")} ${previous})`}`}
            className={cx(
              "inline-flex h-5 shrink-0 items-center gap-0.5 rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
              TONE_STYLE[mark.tone],
            )}
          >
            <span aria-hidden="true">{mark.arrow}</span>
            <span className="hidden sm:inline">{mark.label}</span>
            <span className="sr-only sm:hidden">{mark.label}</span>
          </span>
        )}
      </div>
      {shown.enough ? (
        <div
          className="tnum truncate text-title-lg font-semibold text-foreground"
          title={shown.title || undefined}
        >
          {shown.text}
        </div>
      ) : (
        <div className="text-caption font-medium text-muted-foreground">{shown.text}</div>
      )}
      <div className="truncate text-micro text-faint-foreground" title={say(locale, info.unit)}>
        {say(locale, info.unit)}
      </div>
      {note && (
        <div className="truncate text-micro text-muted-foreground" title={note}>
          {note}
        </div>
      )}
      <div className="mt-auto flex min-w-0 flex-wrap items-center gap-x-3 gap-y-0.5 text-micro text-faint-foreground">
        <span className="tnum" title={`${dimension.n} ${nUnit(dimKey, dimension.n, locale)}`}>
          n {dimension.n}
        </span>
        {dimension.previous !== null && (
          <span className="tnum min-w-0 truncate">
            {tr(locale, "上一窗口", "prev")}{" "}
            <span
              className="text-muted-foreground"
              title={rawTitle(dimKey, dimension.previous) || undefined}
            >
              {previous}
            </span>
          </span>
        )}
      </div>
      {ownerNote && (
        <p className="text-micro text-warning" role="note" title={ownerNote}>
          {ownerNote}
        </p>
      )}
      <details className="group min-w-0 border-t border-surface-border pt-1.5">
        <summary className="flex cursor-pointer list-none items-center gap-1 text-micro text-faint-foreground select-none hover:text-muted-foreground [&::-webkit-details-marker]:hidden">
          <ChevronRight
            size={11}
            aria-hidden="true"
            className="transition-transform group-open:rotate-90"
          />
          {tr(locale, "构成", "Breakdown")}
        </summary>
        <div className="mt-1 space-y-1.5">
          {groups.map((g, i) => (
            <div key={g.title ?? `own-${i}`}>
              {g.title && <div className="text-micro text-faint-foreground">{g.title}</div>}
              {g.parts.length === 0 ? (
                <p className="text-micro text-faint-foreground">{tr(locale, "无", "none")}</p>
              ) : (
                <dl className="space-y-px">
                  {g.parts.map((p) => (
                    <div
                      key={p.label}
                      className={cx(
                        "flex min-w-0 flex-wrap items-baseline gap-x-2 text-caption",
                        g.title && "pl-2",
                      )}
                    >
                      <dt
                        className="max-w-full shrink-0 truncate text-muted-foreground"
                        title={p.title ?? p.label}
                      >
                        {p.label}
                      </dt>
                      <dd
                        className="tnum ml-auto min-w-0 max-w-full truncate text-right text-foreground"
                        title={p.title}
                      >
                        {p.value}
                      </dd>
                    </div>
                  ))}
                </dl>
              )}
            </div>
          ))}
        </div>
      </details>
    </section>
  );
}

function DaysTable({ days, minN }: { days: ScorecardDay[]; minN: number }) {
  const { locale } = useLocale();
  return (
    <div className="-mx-3 -my-2">
      <div className="overflow-x-auto">
        <table className="tnum w-full min-w-[760px] border-collapse text-caption">
          <thead>
            <tr className="border-b border-surface-border text-micro text-faint-foreground">
              <th scope="col" className="px-3 py-1.5 text-left font-medium">
                {tr(locale, "日期", "Day")}
              </th>
              {DIMENSION_KEYS.map((key) => (
                <th
                  key={key}
                  scope="col"
                  title={`${say(locale, DIMENSION_INFO[key].label)}: ${say(locale, DIMENSION_INFO[key].unit)}`}
                  className="px-3 py-1.5 text-right font-medium whitespace-nowrap"
                >
                  {say(locale, DIMENSION_INFO[key].label)}
                </th>
              ))}
            </tr>
          </thead>
          <tbody className="divide-y divide-surface-border">
            {days.map((day, i) => (
              <tr key={day.day || `index-${i}`} className="hover:bg-surface-hover/50">
                <th
                  scope="row"
                  className="px-3 py-1.5 text-left font-mono font-normal whitespace-nowrap text-muted-foreground"
                >
                  {day.day || "—"}
                </th>
                {DIMENSION_KEYS.map((key) => {
                  const cell = showCell(key, day.dimensions[key], minN, locale);
                  return (
                    <td
                      key={key}
                      title={cell.title}
                      className={cx(
                        "px-3 py-1.5 text-right whitespace-nowrap",
                        cell.enough ? "text-foreground" : "text-faint-foreground",
                      )}
                    >
                      {cell.text}
                      {!cell.enough && (
                        <span className="sr-only">
                          {" "}
                          {tr(locale, "数据不足", "not enough data")}
                        </span>
                      )}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="border-t border-surface-border px-3 py-1.5 text-micro text-faint-foreground">
        {tr(
          locale,
          `— 表示当天数据不足（少于 ${minN}）；悬停单元格查看原始值与 n。`,
          `— not enough data that day (fewer than ${minN}); hover a cell for its raw value and n.`,
        )}
      </p>
    </div>
  );
}
