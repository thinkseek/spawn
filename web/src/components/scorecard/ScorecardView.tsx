import { Gauge, Info, OctagonAlert, Target } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { buildFeatureLookup, normalizeFeatureRefs } from "../../abExperiments";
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
import { ownerRunsTileNote, settlingNote, tileNote, type GateSpending } from "../../scorecardFormat";
import { SectionLabel } from "../fleet/bits";
import {
  Card,
  CardHeader,
  EmptyState,
  FOCUS_RING,
  FoldSection,
  LiveStatus,
  NoticeBanner,
  PageShell,
  TD_CLS,
  TH_CLS,
  cx,
  tr,
  useLocale,
  useNow,
} from "../ui";
import { ViewToggle, useStoredChoice, type ViewOption } from "../ViewToggle";
import { keptAnswer } from "../../keptAnswer.ts";
import { tokenReachNote } from "../../tokenReach.ts";
import { AbAutomationWorkbench } from "./AbAutomationWorkbench";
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
  return title ? `${name} — ${title.length > 48 ? `${title.slice(0, 47)}…` : title}` : name;
};

function useEpochState<T>(epoch: number, initial: T): [T, (next: T | ((prev: T) => T)) => void] {
  const [state, setState] = useState<{ epoch: number; value: T }>({ epoch, value: initial });
  const value = state.epoch === epoch ? state.value : initial;
  const setValue = (next: T | ((prev: T) => T)) =>
    setState((prev) => {
      const cur = prev.epoch === epoch ? prev.value : initial;
      const val = typeof next === "function" ? (next as (p: T) => T)(cur) : next;
      return prev.epoch === epoch && Object.is(cur, val) ? prev : { epoch, value: val };
    });
  return [value, setValue];
}

export function ScorecardView({
  missions,
  health,
  initialMissionId = null,
  initialFeatureId = null,
  onNavigateHash,
}: {
  missions: Missions | null;
  health: FleetHealth | null;
  initialMissionId?: number | null;
  initialFeatureId?: string | null;
  onNavigateHash?: (hash: string) => void;
}) {
  useNow(10_000);
  const { locale, t } = useLocale();
  const [since, chooseSince] = useStoredChoice<WindowPreset>(
    "spawn.scorecard.window",
    WINDOW_PRESETS,
    "7d",
  );
  const resetCount = useStoreResetCount();
  const [mission, setMission] = useEpochState<number | null>(resetCount, initialMissionId);
  useEffect(() => {
    setMission(initialMissionId);
  }, [initialMissionId]);
  const [lastLoaded, setLastLoaded] = useEpochState<Loaded | null>(resetCount, null);
  const [seen, setSeen] = useEpochState<number[]>(resetCount, []);
  const featureMap = useStorePoll(
    "scorecard-features",
    (signal) => readApi("/api/features", signal, normalizeFeatureRefs),
    POLL_MS,
    { initial: () => peekApi("/api/features", normalizeFeatureRefs) },
  );
  const featureLookup = useMemo(() => buildFeatureLookup(featureMap.data ?? []), [featureMap.data]);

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
  useEffect(() => {
    if (scorecard.data) setLastLoaded(scorecard.data);
  }, [scorecard.data, resetCount]);
  const { shown: loaded, refreshing } = keptAnswer(scorecard.data, scorecard.error, lastLoaded);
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

  useEffect(() => {
    const ids = (data?.scopes ?? [])
      .map((s) => s.mission)
      .filter((id): id is number => id !== null);
    if (ids.length === 0) return;
    setSeen((cur) => {
      const merged = new Set([...cur, ...ids]);
      return merged.size === cur.length ? cur : [...merged];
    });
  }, [data, resetCount]);

  const choices = useMemo(() => {
    const ids = new Set<number>([...seen, ...titles.keys()]);
    if (mission !== null) ids.add(mission);
    return [...ids].sort((a, b) => a - b);
  }, [seen, titles, mission]);
  const primaryScope = useMemo(
    () =>
      scopes.find((s) => (mission === null ? s.scope === "fleet" : s.mission === mission)) ??
      scopes[0] ??
      null,
    [scopes, mission],
  );
  const missionChoices = useMemo(
    () =>
      choices.map((id) => ({
        id,
        label: titles.get(id) ? `#${id} ${titles.get(id)!.slice(0, 18)}` : `#${id}`,
      })),
    [choices, titles],
  );

  return (
    <PageShell
      repeatsNav={false}
      title={
        <h1 className="truncate text-body font-semibold text-foreground">
          {t("评分卡", "Scorecard")}
        </h1>
      }
      actions={
        <>
          <ViewToggle label={t("时间窗", "Window")} options={WINDOW_OPTIONS} value={since} onChange={chooseSince} />
          <ScopeSelect value={mission} onChange={setMission} choices={choices} titles={titles} className="hidden h-7 max-w-56 sm:block" />
          <LiveStatus
            error={scorecard.error}
            label={
              refreshing
                ? t("更新中…", "Updating…")
                : loaded
                  ? `${t("更新于", "Updated")} ${relativeTime(loaded.at_ms, locale)}`
                  : t("连接中", "Connecting")
            }
          />
        </>
      }
      bodyClassName="flex flex-col overflow-hidden"
    >
      <div className="flex shrink-0 items-center gap-2 border-b border-surface-border px-3 py-2 sm:hidden">
        <span className="text-caption text-muted-foreground">{t("作用域", "Scope")}</span>
        <ScopeSelect value={mission} onChange={setMission} choices={choices} titles={titles} className="h-9 min-w-0 flex-1 pointer-coarse:h-10" />
      </div>

      {!data ? (
        <div className="grid flex-1 place-items-center px-6 text-center">
          <p className="max-w-xl text-caption text-faint-foreground">
            {scorecard.error
              ? `${t("评分卡加载失败：", "Could not load the scorecard: ")}${scorecard.error}`
              : t("正在加载评分卡…", "Loading the scorecard…")}
          </p>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[1600px] flex-col gap-5 p-4 sm:p-6">
            {scorecard.error && (
              <NoticeBanner tone="fail" icon={<OctagonAlert size={14} className="text-destructive" />}>
                <div className="text-label">
                  <span className="font-medium text-destructive">
                    {t("最近一次刷新失败", "The last refresh failed")}
                  </span>
                  <span className="text-foreground/85"> — {scorecard.error}</span>
                  <div className="text-caption text-muted-foreground">
                    {t("显示的是", "Showing the answer from")} {relativeTime(loaded?.at_ms, locale)}
                    {t("的结果。", ".")}
                  </div>
                </div>
              </NoticeBanner>
            )}
            <WindowNotes card={data} />
            {primaryScope && (
              <AbAutomationWorkbench
                scopeTitle={scopeLabel(primaryScope, locale)}
                missionId={mission}
                missionChoices={missionChoices}
                onSelectMission={setMission}
                gains={primaryScope.abGains}
                experiments={primaryScope.abExperiments}
                featureLookup={featureLookup}
                initialFeatureId={initialFeatureId}
                onClearFeatureParam={() =>
                  onNavigateHash?.(mission === null ? "#/scorecard" : `#/scorecard?mission=${mission}`)
                }
                onNavigateHash={onNavigateHash}
              />
            )}
            {scopes.length === 0 ? (
              <Card>
                <EmptyState
                  icon={<Gauge size={20} />}
                  title={t("暂无可评分数据", "Nothing to score")}
                  hint={t("此时间窗内没有舰队或任务数据。", "No fleet or mission scope in this window.")}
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
    </PageShell>
  );
}

function ScopeSelect(p: {
  value: number | null;
  onChange: (mission: number | null) => void;
  choices: number[];
  titles: Map<number, string>;
  className?: string;
}) {
  const { locale, t } = useLocale();
  return (
    <select
      aria-label={t("作用域", "Scope")}
      value={p.value === null ? "" : String(p.value)}
      onChange={(e) => p.onChange(e.target.value === "" ? null : Number(e.target.value))}
      className={cx(
        "truncate rounded-md border border-surface-border bg-surface px-2 text-caption font-medium text-foreground transition-colors hover:border-border-strong",
        FOCUS_RING,
        p.className,
      )}
    >
      <option value="">{t("全部作用域", "All scopes")}</option>
      {p.choices.map((id) => (
        <option key={id} value={String(id)}>
          {missionOption(id, p.titles.get(id), locale)}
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
    <NoticeBanner
      tone="idle"
      role="note"
      icon={<Info size={14} aria-hidden="true" className="text-faint-foreground" />}
      className="bg-surface text-muted-foreground"
    >
      <div className="space-y-0.5 break-words">
        {notes.map((n) => (
          <p key={n}>{n}</p>
        ))}
      </div>
    </NoticeBanner>
  );
}

function QuietScopes(p: { scopes: ScorecardScope[]; window: WindowPreset; titles: Map<number, string> }) {
  const { locale, t } = useLocale();
  if (p.scopes.length === 0) return null;
  return (
    <Card className="min-w-0">
      <ul className="divide-y divide-surface-border">
        {p.scopes.map((scope, index) => {
          const title = scope.mission === null ? null : p.titles.get(scope.mission);
          return (
            <li
              key={`${scope.mission ?? "all"}-${index}`}
              className="flex min-w-0 items-center gap-2 px-4 py-2 text-caption"
            >
              <Target size={13} aria-hidden="true" className="shrink-0 text-faint-foreground" />
              <span className="shrink-0 font-medium text-muted-foreground">
                {scopeLabel(scope, locale)} · {t(`${p.window} 内无落地`, `no landings in ${p.window}`)}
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

function ScopeCard(p: {
  scope: ScorecardScope;
  minN: number;
  title: string | null;
  sinceMs: number | null;
  ownerRunsFromMs: number | null | undefined;
}) {
  const { scope, minN, title } = p;
  const { locale, t } = useLocale();
  const landings = scope.dimensions.throughput.n;
  return (
    <Card className="min-w-0">
      <CardHeader
        icon={scope.scope === "fleet" ? <Gauge size={14} /> : <Target size={14} />}
        title={scopeLabel(scope, locale)}
        meta={
          <>
            {title && (
              <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground" title={title}>
                {title}
              </span>
            )}
            <span className="tnum ml-auto text-caption text-muted-foreground">
              {landings} {nUnit("throughput", landings, locale)}
            </span>
          </>
        }
      />
      <div data-sc-kpi-grid className="grid grid-cols-2 gap-3 p-4 sm:gap-4 lg:grid-cols-3 [&>*]:min-w-0">
        {DIMENSION_KEYS.map((key) => (
          <DimensionTile
            key={key}
            dimKey={key}
            dimensions={scope.dimensions}
            minN={minN}
            ownerNote={ownerRunsTileNote(key, p.sinceMs, p.ownerRunsFromMs, locale)}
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
          <SectionLabel>{t("按天 · 此时间窗无数据", "Per day · no days in this window")}</SectionLabel>
        ) : (
          <FoldSection boxed title={`${t("按天（UTC）", "Per day (UTC)")} · ${scope.days.length}`}>
            <DaysTable days={scope.days} minN={minN} />
          </FoldSection>
        )}
      </div>
    </Card>
  );
}

function DimensionTile(p: {
  dimKey: DimensionKey;
  dimensions: Dimensions;
  minN: number;
  ownerNote: string | null;
}) {
  const { dimKey, dimensions, minN, ownerNote } = p;
  const { locale, t } = useLocale();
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
            title={`${mark.label}${dimension.previous === null ? "" : ` (${t("上一窗口", "previous")} ${previous})`}`}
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
            {t("上一窗口", "prev")}{" "}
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
      <FoldSection title={t("构成", "Breakdown")} className="border-t border-surface-border pt-1.5">
        <div className="space-y-1.5">
          {groups.map((g, i) => (
            <div key={g.title ?? `own-${i}`}>
              {g.title && <div className="text-micro text-faint-foreground">{g.title}</div>}
              {g.parts.length === 0 ? (
                <p className="text-micro text-faint-foreground">{t("无", "none")}</p>
              ) : (
                <dl className="space-y-px">
                  {g.parts.map((p) => (
                    <div
                      key={p.label}
                      className={cx("flex min-w-0 flex-wrap items-baseline gap-x-2 text-caption", g.title && "pl-2")}
                    >
                      <dt className="max-w-full shrink-0 truncate text-muted-foreground" title={p.title ?? p.label}>
                        {p.label}
                      </dt>
                      <dd className="tnum ml-auto min-w-0 max-w-full truncate text-right text-foreground" title={p.title}>
                        {p.value}
                      </dd>
                    </div>
                  ))}
                </dl>
              )}
            </div>
          ))}
        </div>
      </FoldSection>
    </section>
  );
}

function DaysTable({ days, minN }: { days: ScorecardDay[]; minN: number }) {
  const { locale, t } = useLocale();
  return (
    <div className="-mx-3 -my-2">
      <div className="overflow-x-auto">
        <table className="tnum w-full min-w-[760px] border-collapse text-caption">
          <thead>
            <tr className="border-b border-surface-border">
              <th scope="col" className={cx(TH_CLS, "text-left")}>
                {t("日期", "Day")}
              </th>
              {DIMENSION_KEYS.map((key) => (
                <th
                  key={key}
                  scope="col"
                  title={`${say(locale, DIMENSION_INFO[key].label)}: ${say(locale, DIMENSION_INFO[key].unit)}`}
                  className={cx(TH_CLS, "text-right whitespace-nowrap")}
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
                  className={cx(TD_CLS, "text-left font-mono font-normal whitespace-nowrap text-muted-foreground")}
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
                        TD_CLS,
                        "text-right whitespace-nowrap",
                        cell.enough ? "text-foreground" : "text-faint-foreground",
                      )}
                    >
                      {cell.text}
                      {!cell.enough && (
                        <span className="sr-only"> {t("数据不足", "not enough data")}</span>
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
        {t(
          `— 表示当天数据不足（少于 ${minN}）；悬停单元格查看原始值与 n。`,
          `— not enough data that day (fewer than ${minN}); hover a cell for its raw value and n.`,
        )}
      </p>
    </div>
  );
}
