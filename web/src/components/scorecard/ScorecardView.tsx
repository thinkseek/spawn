import { ArrowUpRight, FlaskConical, Gauge, Info, OctagonAlert, Scale, ShieldCheck, Target } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { buildFeatureLookup, normalizeFeatureRefs } from "../../abExperiments";
import { peekApi, readApi } from "../../api";
import { formatUsd } from "../../cost";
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
  fetchDeliveryScorecard,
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
  type TrustScore,
  type WindowPreset,
} from "../../scorecard";
import { hasSystemFriction } from "../../systemFriction";
import { ownerRunsTileNote, settlingNote, tileNote, type GateSpending } from "../../scorecardFormat";
import { SectionLabel } from "../fleet/bits";
import {
  BTN_SUBTLE,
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
import { DeliveryOutcomeSection } from "./DeliveryConservation";
import { FleetDecisions } from "./FleetDecisions";
import { SystemFrictionPanel } from "./SystemFriction";

const SCORECARD_TABS = [
  { id: "delivery", zh: "交付与守恒", en: "Delivery & conservation", Icon: Scale },
  { id: "ab", zh: "A/B 演进与核心线", en: "A/B evolution & core lines", Icon: FlaskConical },
] as const;
type ScorecardTab = (typeof SCORECARD_TABS)[number]["id"];

const POLL_MS = 60_000;
const PRIMARY_DIMENSIONS: readonly DimensionKey[] = ["throughput", "first_pass", "cost"];
const SECONDARY_DIMENSIONS: readonly DimensionKey[] = [
  "lead_time",
  "report_to_live",
  "rework",
  "autonomy",
  "reliability",
  "gate_time",
];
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

const SCORECARD_WINDOW_STORAGE_KEY = "spawn.scorecard.window";

export async function warmScorecard(): Promise<void> {
  let since: WindowPreset = "7d";
  try {
    const saved = typeof localStorage !== "undefined" ? localStorage.getItem(SCORECARD_WINDOW_STORAGE_KEY) : null;
    if (saved && (WINDOW_PRESETS as readonly string[]).includes(saved)) since = saved as WindowPreset;
  } catch { /* ignore */ }
  const signal = new AbortController().signal;
  await Promise.allSettled([
    fetchScorecard({ mission: null, since }, signal),
    fetchDeliveryScorecard({ mission: null, since }, signal),
    readApi(`/api/scorecard/fleet?window=${since}`, signal, decisionsFromApi),
  ]);
}

export function ScorecardView({
  missions,
  health,
  initialMissionId = null,
  initialFeatureId = null,
  initialTab,
  onNavigateHash,
}: {
  missions: Missions | null;
  health: FleetHealth | null;
  initialMissionId?: number | null;
  initialFeatureId?: string | null;
  initialTab?: "delivery" | "ab";
  onNavigateHash?: (hash: string) => void;
}) {
  useNow(10_000);
  const { locale, t } = useLocale();
  const [since, chooseSince] = useStoredChoice<WindowPreset>(
    SCORECARD_WINDOW_STORAGE_KEY,
    WINDOW_PRESETS,
    "7d",
  );
  const resetCount = useStoreResetCount();
  const [mission, setMission] = useEpochState<number | null>(resetCount, initialMissionId);
  useEffect(() => {
    setMission(initialMissionId);
  }, [initialMissionId]);
  const [tab, setTab] = useState<ScorecardTab>(initialTab ?? (initialFeatureId ? "ab" : "delivery"));
  useEffect(() => {
    if (initialFeatureId) setTab("ab");
  }, [initialFeatureId]);
  const [lastLoaded, setLastLoaded] = useEpochState<Loaded | null>(resetCount, null);
  const [seen, setSeen] = useEpochState<number[]>(resetCount, []);
  const featureMap = useStorePoll(
    "scorecard-features",
    (signal) => readApi("/api/features", signal, normalizeFeatureRefs),
    POLL_MS,
    { enabled: tab === "ab", initial: () => peekApi("/api/features", normalizeFeatureRefs) },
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
    { enabled: tab === "delivery", initial: () => peekApi(`/api/scorecard/fleet?window=${since}`, decisionsFromApi) },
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
  const activeScopes = useMemo(() => scopes.filter((s) => !isQuietScope(s)), [scopes]);
  const quietScopes = useMemo(() => scopes.filter(isQuietScope), [scopes]);
  const heroScope = useMemo(
    () =>
      mission === null
        ? (primaryScope && !isQuietScope(primaryScope) ? primaryScope : (activeScopes[0] ?? null))
        : null,
    [mission, primaryScope, activeScopes],
  );
  const breakdownScopes = useMemo(
    () => (mission === null ? activeScopes.filter((s) => s !== heroScope) : []),
    [mission, activeScopes, heroScope],
  );
  return (
    <PageShell
      repeatsNav
      title={
        <h1 className="line-clamp-1 break-words text-title font-semibold tracking-tight text-foreground">
          {t("系统评分卡", "System Scorecard")}
        </h1>
      }
      actions={
        <div className="flex w-full min-w-0 flex-nowrap items-center gap-1.5 sm:w-auto sm:flex-wrap sm:gap-2">
          <div className="inline-flex shrink-0">
            <ViewToggle label={t("时间窗", "Window")} options={WINDOW_OPTIONS} value={since} onChange={chooseSince} />
          </div>
          <ScopeSelect value={mission} onChange={setMission} choices={choices} titles={titles} className="h-7 min-w-0 flex-1 max-w-44 sm:flex-none sm:max-w-56 pointer-coarse:h-8" />
          <div className={scorecard.error ? "shrink-0" : "hidden shrink-0 sm:inline-flex"}>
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
          </div>
        </div>
      }
    >
      <div className="mx-auto flex max-w-[1440px] flex-col gap-3.5 p-3 pb-[max(2rem,env(safe-area-inset-bottom))] sm:gap-5 sm:p-5">
        <div
          data-testid="scorecard-tabs"
          role="tablist"
          aria-label={t("评分卡分区", "Scorecard sections")}
          className="flex flex-wrap items-center gap-1 border-b border-surface-border"
        >
          {SCORECARD_TABS.map(({ id, zh, en, Icon }) => {
            const active = tab === id;
            return (
              <button
                key={id}
                type="button"
                role="tab"
                id={`scorecard-tab-${id}`}
                data-scorecard-tab={id}
                aria-selected={active}
                aria-controls={`scorecard-panel-${id}`}
                onClick={() => setTab(id)}
                className={cx(
                  "sp-touch-hit inline-flex h-9 shrink-0 items-center gap-1.5 border-b-2 px-3 text-caption font-medium transition-colors",
                  FOCUS_RING,
                  active
                    ? "border-accent-ink text-foreground"
                    : "border-transparent text-muted-foreground hover:text-foreground",
                )}
              >
                <Icon size={13} aria-hidden="true" />
                <span>{t(zh, en)}</span>
              </button>
            );
          })}
        </div>

        {tab === "delivery" ? (
          <div
            role="tabpanel"
            id="scorecard-panel-delivery"
            aria-labelledby="scorecard-tab-delivery"
            data-testid="scorecard-panel-delivery"
            className="flex min-w-0 flex-col gap-5"
          >
            <DeliveryOutcomeSection query={query} />
            {!data ? (
              <p className="max-w-xl text-caption text-faint-foreground">
                {scorecard.error
                  ? `${t("评分卡加载失败：", "Could not load the scorecard: ")}${scorecard.error}`
                  : t("正在加载评分卡…", "Loading the scorecard…")}
              </p>
            ) : (
              <>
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
                    {mission === null ? (
                      <>
                        {heroScope && (
                          <ScopeCard
                            scope={heroScope}
                            minN={data.min_n}
                            title={heroScope.mission === null ? null : (titles.get(heroScope.mission) ?? null)}
                            sinceMs={data.since_ms}
                            ownerRunsFromMs={data.owner_runs_from_ms}
                          />
                        )}
                        <MissionBreakdownCard
                          scopes={breakdownScopes}
                          titles={titles}
                          onSelectMission={setMission}
                        />
                      </>
                    ) : (
                      activeScopes.map((scope, index) => (
                        <ScopeCard
                          key={`${scope.scope}-${scope.mission ?? "all"}-${index}`}
                          scope={scope}
                          minN={data.min_n}
                          title={scope.mission === null ? null : (titles.get(scope.mission) ?? null)}
                          sinceMs={data.since_ms}
                          ownerRunsFromMs={data.owner_runs_from_ms}
                        />
                      ))
                    )}
                    <QuietScopes scopes={quietScopes} window={since} titles={titles} />
                  </>
                )}
                <FleetDecisions decisions={decisions} mission={mission} />
              </>
            )}
          </div>
        ) : (
          <div
            role="tabpanel"
            id="scorecard-panel-ab"
            aria-labelledby="scorecard-tab-ab"
            data-testid="scorecard-panel-ab"
            className="flex min-w-0 flex-col gap-5"
          >
            {primaryScope ? (
              <AbAutomationWorkbench
                scopeTitle={scopeLabel(primaryScope, locale)}
                missionId={mission}
                gains={primaryScope.abGains}
                experiments={primaryScope.abExperiments}
                featureLookup={featureLookup}
                initialFeatureId={initialFeatureId}
                onClearFeatureParam={() =>
                  onNavigateHash?.(mission === null ? "#/scorecard" : `#/scorecard?mission=${mission}`)
                }
                onNavigateHash={onNavigateHash}
              />
            ) : (
              <Card>
                <EmptyState
                  icon={<Gauge size={20} />}
                  title={t("暂无 A/B 实验作用域", "No A/B scope in this window")}
                  hint={t("此时间窗内没有舰队或任务评分数据。", "No fleet or mission scorecard scope in this window.")}
                />
              </Card>
            )}
            <CoreLinesSection defaultOpen />
          </div>
        )}
      </div>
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
  const currentLabel =
    p.value === null ? t("全部作用域", "All scopes") : missionOption(p.value, p.titles.get(p.value), locale);
  return (
    <select
      aria-label={t("作用域", "Scope")}
      title={currentLabel}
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
              className="cv-auto flex min-w-0 items-center gap-2 px-4 py-2 text-caption"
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

function MissionBreakdownCard(p: {
  scopes: ScorecardScope[];
  titles: Map<number, string>;
  onSelectMission: (mission: number | null) => void;
}) {
  const { locale, t } = useLocale();
  if (p.scopes.length === 0) return null;
  return (
    <Card className="min-w-0">
      <CardHeader
        icon={<Target size={14} />}
        title={t("按项目拆分", "Per-mission breakdown")}
        meta={
          <span className="tnum text-caption text-muted-foreground">
            {t(`${p.scopes.length} 个活跃项目`, `${p.scopes.length} active`)}
          </span>
        }
      />
      <ul className="divide-y divide-surface-border">
        {p.scopes.map((scope, index) => {
          const title = scope.mission === null ? null : (p.titles.get(scope.mission) ?? null);
          const trustVal = scope.trust.enough && scope.trust.n > 0 ? scope.trust.value : null;
          const landings = scope.dimensions.throughput.n;
          const worseCount = DIMENSION_KEYS.filter(
            (key) => trendMark(scope.dimensions[key].trend, scope.dimensions[key].better, locale)?.tone === "bad",
          ).length;
          return (
            <li
              key={`${scope.mission ?? "all"}-${index}`}
              className="cv-auto flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2 px-4 py-2.5 text-caption"
            >
              <div className="flex min-w-0 flex-1 basis-48 items-baseline gap-2">
                <span className="shrink-0 font-medium text-foreground">{scopeLabel(scope, locale)}</span>
                {title && (
                  <span className="min-w-0 truncate text-muted-foreground" title={title}>
                    {title}
                  </span>
                )}
              </div>
              <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                <span className="tnum inline-flex items-baseline gap-1 text-micro text-muted-foreground">
                  <span>{t("综合分", "Trust")}</span>
                  <span className={cx("font-mono text-caption font-semibold", trustTone(trustVal).text)}>
                    {trustVal === null ? "—" : `${(trustVal * 100).toFixed(1)}%`}
                  </span>
                </span>
                <span className="tnum text-micro text-muted-foreground">
                  {landings} {nUnit("throughput", landings, locale)}
                </span>
                {worseCount > 0 && (
                  <span className="tnum inline-flex h-5 items-center rounded-md bg-fail-tint px-1.5 text-micro font-medium text-destructive ring-1 ring-inset ring-destructive/25">
                    {t(`${worseCount} 项变差`, `${worseCount} worse`)}
                  </span>
                )}
                {scope.mission !== null && (
                  <button
                    type="button"
                    onClick={() => p.onSelectMission(scope.mission)}
                    className={cx(BTN_SUBTLE, "bg-inset text-foreground", FOCUS_RING)}
                  >
                    <span>{t("查看详情", "Inspect")}</span>
                    <ArrowUpRight size={12} aria-hidden="true" />
                  </button>
                )}
              </div>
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
  const worseSecondary = SECONDARY_DIMENSIONS.filter(
    (key) => trendMark(scope.dimensions[key].trend, scope.dimensions[key].better, locale)?.tone === "bad",
  ).length;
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
      <TrustHero trust={scope.trust} minN={minN} />
      <div data-sc-kpi-grid className="space-y-3 p-3 sm:space-y-4 sm:p-4">
        <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-3 [&>*]:min-w-0">
          {PRIMARY_DIMENSIONS.map((key) => (
            <PrimaryDimensionTile
              key={key}
              dimKey={key}
              dimensions={scope.dimensions}
              minN={minN}
              ownerNote={ownerRunsTileNote(key, p.sinceMs, p.ownerRunsFromMs, locale)}
            />
          ))}
        </div>
        <div className="min-w-0 border-t border-surface-border pt-3">
          <div className="mb-1.5 flex flex-wrap items-center justify-between gap-2 px-1 text-micro">
            <span className="font-medium text-foreground">
              {t("时效与稳定性细项", "Latency & reliability ledger")}
            </span>
            <span className={cx("tnum", worseSecondary > 0 ? "font-medium text-destructive" : "text-muted-foreground")}>
              {worseSecondary > 0
                ? t(`${worseSecondary} 项需关注`, `${worseSecondary} regressed`)
                : t("全部平稳", "All steady")}
            </span>
          </div>
          <div className="grid grid-cols-1 divide-y divide-surface-border md:grid-cols-2 md:divide-y-0 [&>*]:min-w-0">
            {SECONDARY_DIMENSIONS.map((key, idx) => (
              <SecondaryDimensionRow
                key={key}
                dimKey={key}
                dimensions={scope.dimensions}
                minN={minN}
                ownerNote={ownerRunsTileNote(key, p.sinceMs, p.ownerRunsFromMs, locale)}
                className={cx(
                  idx >= 2 && "md:border-t md:border-surface-border",
                  idx % 2 === 1 && "md:border-l md:border-surface-border",
                )}
              />
            ))}
          </div>
        </div>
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

function trustTone(v: number | null): { text: string; bar: string } {
  if (v === null) return { text: "text-muted-foreground", bar: "bg-muted-foreground/40" };
  if (v >= 0.8) return { text: "text-success", bar: "bg-success" };
  if (v >= 0.6) return { text: "text-warning", bar: "bg-warning" };
  return { text: "text-destructive", bar: "bg-destructive" };
}

function TrustHero({ trust, minN }: { trust: TrustScore; minN: number }) {
  const { locale, t } = useLocale();
  const mark = trendMark(trust.trend, "higher", locale);
  const trustValue = trust.n > 0 ? trust.value : null;
  const tone = trustTone(trustValue);
  const pct = (v: number | null) => (v === null ? "—" : `${(v * 100).toFixed(1)}%`);
  const { completion, clean_first_pass, hands_off, verification } = trust.pillars;
  const pillars = [
    { key: "completion", label: t("交付成活率", "Completion"), w: completion.weight, v: completion.value, sub: `${completion.passed}/${completion.total}` },
    { key: "clean_first_pass", label: t("无摩擦首通率", "Clean 1st-pass"), w: clean_first_pass.weight, v: clean_first_pass.value, sub: `${clean_first_pass.passed}/${clean_first_pass.total}` },
    { key: "hands_off", label: t("零打扰自治率", "Hands-off"), w: hands_off.weight, v: hands_off.value, sub: t(`${hands_off.interventions} 次介入`, `${hands_off.interventions} intv`) },
    ...(verification.total > 0
      ? [{ key: "verification", label: t("验真恢复真实率", "Verify truth"), w: verification.weight, v: verification.value, sub: `${verification.passed}/${verification.total}${verification.rolling_7d ? " (7d)" : ""}` }]
      : []),
  ];
  return (
    <section aria-label={t("信赖度", "Trustworthiness")} className="border-b border-surface-border bg-inset/30 px-4 py-3.5">
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5">
          <ShieldCheck size={16} aria-hidden="true" className={cx("shrink-0", tone.text)} />
          <span className="shrink-0 text-label font-semibold text-foreground">
            {t("系统交付综合分", "System Delivery Score")}
          </span>
          <span className="hidden text-micro text-faint-foreground sm:inline">
            {t("成活率 · 首通率 · 自治率 · 验真率", "Completion · 1st-pass · Hands-off · Verified")}
          </span>
          <a
            href="#/grading"
            className={cx("sp-touch-hit inline-flex h-6 items-center gap-0.5 text-micro text-accent-ink hover:underline pointer-coarse:h-7", FOCUS_RING)}
          >
            <span>{t("查看模型评估与路由", "Model evaluation & routing")}</span>
            <ArrowUpRight size={11} />
          </a>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          {trust.enough && trustValue !== null ? (
            <span className={cx("tnum font-mono text-title-lg font-bold", tone.text)}>{pct(trustValue)}</span>
          ) : (
            <span className="tnum rounded-chip bg-surface px-2 py-0.5 text-caption text-muted-foreground shadow-hairline">
              {t(`长窗验收样本 ${trust.n}/${minN}`, `Settled samples ${trust.n}/${minN}`)}
            </span>
          )}
          {mark && (
            <span className={cx("inline-flex h-5 items-center gap-0.5 rounded-md px-1.5 text-micro font-medium ring-1 ring-inset", TONE_STYLE[mark.tone])}>
              <span aria-hidden="true">{mark.arrow}</span>
              <span>{mark.label}</span>
            </span>
          )}
          {(trust.enough || trust.previous !== null) && (
            <span className="tnum text-micro text-faint-foreground">
              {trust.enough ? `n ${trust.n}` : ""}
              {trust.previous !== null ? `${trust.enough ? " · " : ""}${t("上期", "prev")} ${pct(trust.previous)}` : ""}
            </span>
          )}
        </div>
      </div>
      {trustValue !== null && (
        <div className="mt-2 h-1.5 w-full overflow-hidden rounded-full bg-surface-border">
          <div className={cx("h-full transition-all", tone.bar)} style={{ width: `${Math.min(100, Math.max(0, trustValue * 100))}%` }} />
        </div>
      )}
      {trust.n >= minN ? (
        <div
          className={cx(
            "mt-3 grid gap-2 [&>*]:min-w-0",
            pillars.length === 3 ? "grid-cols-1 sm:grid-cols-3" : "grid-cols-1 sm:grid-cols-2 lg:grid-cols-4",
          )}
        >
          {pillars.map((p) => (
            <div key={p.key} className="rounded-md border border-surface-border bg-surface px-2.5 py-2">
              <div className="flex items-center justify-between gap-1 text-micro text-muted-foreground">
                <span className="truncate" title={p.label}>{p.label}</span>
                <span className="tnum shrink-0 text-faint-foreground">{p.w > 0 ? `${p.w}%` : "—"}</span>
              </div>
              <div className="mt-0.5 flex items-baseline justify-between gap-2">
                <span className={cx("tnum font-mono text-body font-semibold", trustTone(p.v).text)}>{pct(p.v)}</span>
                <span className="tnum truncate text-micro text-faint-foreground" title={p.sub}>{p.sub}</span>
              </div>
            </div>
          ))}
        </div>
      ) : trust.n === 0 ? (
        <p className="mt-2 text-micro text-muted-foreground">
          {t(
            `全舰队落地记录已统计于下方指标；需满 ${minN} 笔长窗验收集齐后展开综合分项。`,
            `Fleet landings are tracked below; pillar breakdown expands once ${minN} settled samples accrue.`,
          )}
        </p>
      ) : (
        <div className="mt-2.5 flex flex-wrap gap-1.5">
          {pillars.map((p) => (
            <span
              key={p.key}
              className="tnum inline-flex items-center gap-1.5 rounded-chip border border-surface-border bg-surface px-2 py-1 text-micro text-muted-foreground"
            >
              <span>{p.label}</span>
              <span className="font-mono text-foreground">{p.sub}</span>
            </span>
          ))}
        </div>
      )}
    </section>
  );
}

function dimensionDisplay(dimKey: DimensionKey, dimensions: Dimensions, minN: number, locale: Locale) {
  const dimension = dimensions[dimKey];
  const info = DIMENSION_INFO[dimKey];
  const label = say(locale, info.label);
  const pgUsd = dimKey === "cost" ? dimensions.cost.usd_per_landing : null;
  const pgPrevUsd = dimKey === "cost" ? dimensions.cost.previous_usd_per_landing : null;
  const shown =
    pgUsd !== null && dimension.enough
      ? { text: formatUsd(pgUsd), title: `$${pgUsd.toFixed(4)} / landing`, enough: true }
      : showValue(dimKey, dimension, minN, locale);
  const unitText =
    pgUsd !== null ? tr(locale, "每次落地成本（USD）", "USD per landing") : say(locale, info.unit);
  const mark = trendMark(dimension.trend, dimension.better, locale);
  const previous = pgPrevUsd !== null ? formatUsd(pgPrevUsd) : formatValue(dimKey, dimension.previous);
  const hasPrev = pgPrevUsd !== null || dimension.previous !== null;
  const groups = dimensionParts(dimKey, dimensions, locale);
  const note = tileNote(dimKey, dimension as GateSpending, locale);
  return { dimension, label, shown, unitText, mark, previous, hasPrev, groups, note };
}

function DimensionBreakdown(p: {
  groups: ReturnType<typeof dimensionParts>;
  className?: string;
}) {
  const { t } = useLocale();
  return (
    <FoldSection title={t("构成", "Breakdown")} className={p.className}>
      <div className="space-y-1.5">
        {p.groups.map((g, i) => (
          <div key={g.title ?? `own-${i}`}>
            {g.title && <div className="text-micro text-faint-foreground">{g.title}</div>}
            {g.parts.length === 0 ? (
              <p className="text-micro text-faint-foreground">{t("无", "none")}</p>
            ) : (
              <dl className="space-y-px">
                {g.parts.map((part) => (
                  <div
                    key={part.label}
                    className={cx("flex min-w-0 flex-wrap items-baseline gap-x-2 text-caption", g.title && "pl-2")}
                  >
                    <dt className="max-w-full shrink-0 truncate text-muted-foreground" title={part.title ?? part.label}>
                      {part.label}
                    </dt>
                    <dd className="tnum ml-auto min-w-0 max-w-full truncate text-right text-foreground" title={part.title ?? part.value}>
                      {part.value}
                    </dd>
                  </div>
                ))}
              </dl>
            )}
          </div>
        ))}
      </div>
    </FoldSection>
  );
}

function PrimaryDimensionTile(p: {
  dimKey: DimensionKey;
  dimensions: Dimensions;
  minN: number;
  ownerNote: string | null;
}) {
  const { dimKey, dimensions, minN, ownerNote } = p;
  const { locale, t } = useLocale();
  const { dimension, label, shown, unitText, mark, previous, hasPrev, groups, note } = dimensionDisplay(
    dimKey,
    dimensions,
    minN,
    locale,
  );
  const isBad = mark?.tone === "bad";

  return (
    <section
      aria-label={label}
      className={cx(
        "flex min-w-0 flex-col gap-2 rounded-control p-3 sm:p-3.5",
        isBad ? "border border-destructive/35 bg-fail-tint/25" : "bg-inset/55",
      )}
    >
      <div className="flex min-w-0 items-center gap-1.5">
        <div className="min-w-0 flex-1 truncate text-caption font-medium text-muted-foreground" title={label}>
          {label}
        </div>
        {mark && (
          <span
            title={`${mark.label}${!hasPrev ? "" : ` (${t("上一窗口", "previous")} ${previous})`}`}
            className={cx(
              "inline-flex h-5 shrink-0 items-center gap-0.5 rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
              TONE_STYLE[mark.tone],
            )}
          >
            <span aria-hidden="true">{mark.arrow}</span>
            <span>{mark.label}</span>
          </span>
        )}
      </div>
      {shown.enough ? (
        <div
          className={cx("tnum truncate font-mono text-display-sm font-semibold", isBad ? "text-destructive" : "text-foreground")}
          title={shown.title || shown.text}
        >
          {shown.text}
        </div>
      ) : (
        <div className="text-caption font-medium text-muted-foreground">{shown.text}</div>
      )}
      <div className="text-pretty text-micro text-faint-foreground sm:truncate" title={unitText}>
        {unitText}
      </div>
      {note && (
        <div className="text-pretty text-micro text-muted-foreground sm:truncate" title={note}>
          {note}
        </div>
      )}
      <div className="mt-auto flex min-w-0 flex-wrap items-center gap-x-3 gap-y-0.5 text-micro text-muted-foreground">
        <span className="tnum" title={`${dimension.n} ${nUnit(dimKey, dimension.n, locale)}`}>
          n {dimension.n}
        </span>
        {hasPrev && (
          <span
            className="tnum min-w-0 truncate"
            title={`${t("上一窗口", "prev")} ${rawTitle(dimKey, dimension.previous) || previous}`}
          >
            {t("上一窗口", "prev")}{" "}
            <span className="text-foreground/85" title={rawTitle(dimKey, dimension.previous) || previous}>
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
      <DimensionBreakdown groups={groups} className="border-t border-surface-border pt-1.5" />
    </section>
  );
}

function SecondaryDimensionRow(p: {
  dimKey: DimensionKey;
  dimensions: Dimensions;
  minN: number;
  ownerNote: string | null;
  className?: string;
}) {
  const { dimKey, dimensions, minN, ownerNote, className } = p;
  const { locale, t } = useLocale();
  const { dimension, label, shown, unitText, mark, previous, hasPrev, groups, note } = dimensionDisplay(
    dimKey,
    dimensions,
    minN,
    locale,
  );
  const isBad = mark?.tone === "bad";

  return (
    <section
      aria-label={label}
      className={cx(
        "flex min-w-0 flex-col gap-1 px-3.5 py-2.5",
        isBad && "bg-fail-tint/30 shadow-[inset_3px_0_0_var(--fail-mark)]",
        className,
      )}
    >
      <div className="flex min-w-0 items-center gap-2">
        <div
          className={cx(
            "min-w-0 flex-1 truncate text-caption",
            isBad ? "font-semibold text-foreground" : "font-medium text-muted-foreground",
          )}
          title={`${label} — ${unitText}`}
        >
          {label}
        </div>
        {shown.enough ? (
          <span
            className={cx("tnum shrink-0 font-mono text-body font-semibold", isBad ? "text-destructive" : "text-foreground")}
            title={shown.title || shown.text}
          >
            {shown.text}
          </span>
        ) : (
          <span className="min-w-0 truncate text-micro text-muted-foreground" title={shown.text}>
            {shown.text}
          </span>
        )}
        {mark && (
          <span
            title={`${mark.label}${!hasPrev ? "" : ` (${t("上一窗口", "previous")} ${previous})`}`}
            className={cx(
              "inline-flex h-5 shrink-0 items-center gap-0.5 rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
              TONE_STYLE[mark.tone],
            )}
          >
            <span aria-hidden="true">{mark.arrow}</span>
            <span>{mark.label}</span>
          </span>
        )}
      </div>
      <div className={cx("flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-0.5 text-micro", isBad ? "text-muted-foreground" : "text-faint-foreground")}>
        <span className="tnum shrink-0" title={`${dimension.n} ${nUnit(dimKey, dimension.n, locale)}`}>
          n {dimension.n}
        </span>
        {hasPrev && (
          <span
            className="tnum shrink-0"
            title={`${t("上一窗口", "prev")} ${rawTitle(dimKey, dimension.previous) || previous}`}
          >
            {t("上期", "prev")} <span className="text-muted-foreground">{previous}</span>
          </span>
        )}
        <span className="min-w-0 truncate" title={note ?? unitText}>
          {note ?? unitText}
        </span>
      </div>
      {ownerNote && (
        <p className="text-micro text-warning" role="note" title={ownerNote}>
          {ownerNote}
        </p>
      )}
      <DimensionBreakdown groups={groups} className="pt-0.5" />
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
              <th scope="col" className={cx(TH_CLS, "text-right whitespace-nowrap")}>
                {t("信赖度", "Trust")}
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
              <tr key={day.day || `index-${i}`} className="cv-auto hover:bg-surface-hover/50">
                <th
                  scope="row"
                  className={cx(TD_CLS, "text-left font-mono font-normal whitespace-nowrap text-muted-foreground")}
                >
                  {day.day || "—"}
                </th>
                <td
                  title={`n ${day.trust.n}`}
                  className={cx(
                    TD_CLS,
                    "text-right font-medium whitespace-nowrap",
                    day.trust.enough ? trustTone(day.trust.value).text : "text-faint-foreground",
                  )}
                >
                  {day.trust.n > 0 && day.trust.enough && day.trust.value !== null
                    ? `${(day.trust.value * 100).toFixed(1)}%`
                    : "—"}
                </td>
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
