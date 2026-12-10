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
import type {
  DimensionKey,
  Dimensions,
  Scorecard,
  ScorecardDay,
  ScorecardScope,
  TrendTone,
  WindowPreset,
} from "../../scorecard";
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
} from "../../scorecard";
import { hasSystemFriction } from "../../systemFriction";
import { ownerRunsTileNote, tileNote } from "../../scorecardFormat";
import type { GateSpending } from "../../scorecardFormat";
import { SectionLabel } from "../fleet/bits";
import { Collapsible } from "../missions/parts";
import { Card, EmptyState, LiveStatus, PageHeader, cx, tr, useLocale, useNow } from "../ui";
import { ViewToggle, useStoredChoice } from "../ViewToggle";
import type { ViewOption } from "../ViewToggle";
import { keptAnswer } from "../../keptAnswer.ts";
import { settlingNote } from "../../settling.ts";
import { tokenReachNote } from "../../tokenReach.ts";
import { CoreLinesSection } from "./CoreLines";
import { FleetDecisions } from "./FleetDecisions";
import { SystemFrictionPanel } from "./SystemFriction";

const POLL_MS = 60_000;

const WINDOW_OPTIONS: ReadonlyArray<ViewOption<WindowPreset>> = WINDOW_PRESETS.map(
  (preset) => ({ id: preset, label: preset, icon: null }),
);

const TONE_STYLE: Record<TrendTone, string> = {
  good: "bg-ok-tint text-success ring-success/25",
  bad: "bg-fail-tint text-destructive ring-destructive/25",
  flat: "bg-muted text-muted-foreground ring-surface-border",
};

interface Loaded {
  card: Scorecard;
  at_ms: number;
}

// PR #506 R2 P1-6: the module-level `LAST_LOADED` Map was a delete-first
// cache that survived sign-out / auth-epoch wipes (it keyed only by query,
// never by auth epoch), so a signed-out session could paint the previous
// user's scorecard. Cross-query instant paint is now provided by the
// kernel's per-key snapshot + the component-local `lastLoaded` ref below;
// no module-scope data cache remains.

/**
 * How the fleet and each mission did over a window: nine dimensions
 * (throughput, lead time, report to live, first-pass quality, rework,
 * autonomy, reliability, cost and gate time) as one 3×3 grid per scope,
 * each against the previous window of the same length; then how the fleet
 * decides, and the core lines. The scope picked at the top applies to the
 * whole page: one mission's card, its idle hours, and a line saying the
 * fleet-wide sections are the fleet's. Strictly read-only: the only
 * requests are GET /api/scorecard and /api/scorecard/fleet (and GET
 * /api/missions, polled by App, for the missions' titles and order).
 */
export function ScorecardView({
  missions,
  health,
}: {
  missions: Missions | null;
  /** /api/fleet's health (App polls it): the judgements and the ladder. */
  health: FleetHealth | null;
}) {
  useNow(10_000);
  const { locale } = useLocale();
  const [since, chooseSince] = useStoredChoice<WindowPreset>(
    "spawn.scorecard.window",
    WINDOW_PRESETS,
    "7d",
  );
  // PR #506 R4 R3-3: the store reset epoch is read BEFORE the picked-mission
  // state so the mission is derived synchronously for the current epoch. The
  // previous implementation cleared `mission` in a passive useEffect keyed on
  // resetCount: the FIRST post-reset commit still rendered mission=42 (both
  // selectors carried 42 and the poll key stayed `mission=42`, firing one
  // extra mission=42 request before the effect ran). The epoch-tagged state
  // makes the derived `mission` null on the very first new-epoch render; the
  // setter re-tags every new pick with the current epoch.
  const resetCount = useStoreResetCount();
  const [missionState, setMissionState] = useState<{ epoch: number; id: number | null }>({
    epoch: resetCount,
    id: null,
  });
  const mission = missionState.epoch === resetCount ? missionState.id : null;
  const setMission = (
    next: number | null | ((prev: number | null) => number | null),
  ): void =>
    setMissionState((prev) => {
      const current = prev.epoch === resetCount ? prev.id : null;
      const id = typeof next === "function" ? next(current) : next;
      return { epoch: resetCount, id };
    });
  const query = { mission, since };
  const scorecardKey = `scorecard${scorecardQuery(query)}`;
  const scorecard = useStorePoll<Loaded>(
    scorecardKey,
    async (signal) => ({ card: await fetchScorecard(query, signal), at_ms: Date.now() }),
    POLL_MS,
    {
      initial: () => {
        const card = peekApi(`/api/scorecard${scorecardQuery(query)}`, normalizeScorecard);
        return card && { card, at_ms: card.until_ms ?? Date.now() };
      },
    },
  );
  // PR #506 R3 R2-5: the store reset epoch invalidates every component-local
  // cache that could repaint the previous auth/reset epoch's card or mission
  // choices. The epoch advances on every appStore.resetData (auth epoch /
  // sign-out / credential update) and is subscribed via useStoreResetCount.
  // The newest card is captured in a COMMIT effect into epoch-tagged state
  // (never a render-phase ref write); a card tagged with a prior epoch is
  // not passed to keptAnswer, so the old card vanishes on the reset render.
  const [lastLoadedState, setLastLoadedState] = useState<{
    epoch: number;
    value: Loaded;
  } | null>(null);
  useEffect(() => {
    if (scorecard.data) {
      setLastLoadedState({ epoch: resetCount, value: scorecard.data });
    }
  }, [scorecard.data, resetCount]);
  const effectiveLastLoaded =
    lastLoadedState !== null && lastLoadedState.epoch === resetCount
      ? lastLoadedState.value
      : null;
  // Keep the last card on screen while a new window or scope loads WITHIN
  // the same epoch: a click on the window toggle must not blank the table
  // and re-render it. A failed read of the new window or scope shows that
  // it failed, never the previous selection's card (keptAnswer). Across a
  // reset epoch the kept card is dropped immediately.
  const { shown: loaded, refreshing } = keptAnswer(
    scorecard.data,
    scorecard.error,
    effectiveLastLoaded,
  );
  const data = loaded?.card ?? null;
  // "How the fleet decides" over the page's window, from the experience
  // views; home's health (the last hour and 24 h) until it answers.
  const fleetWindow = useStorePoll(
    `scorecard-fleet?window=${since}`,
    (signal) => readApi(`/api/scorecard/fleet?window=${since}`, signal, decisionsFromApi),
    POLL_MS,
    { initial: () => peekApi(`/api/scorecard/fleet?window=${since}`, decisionsFromApi) },
  );
  const decisions = fleetWindow.data ?? (health ? decisionsFromHealth(health) : null);

  const titles = useMemo(() => {
    const out = new Map<number, string>();
    for (const entry of missions?.missions ?? []) {
      if (entry.id !== null) out.set(entry.id, firstLine(entry.text) ?? "");
    }
    return out;
  }, [missions]);
  // The picked scope applies to every section: with one mission picked,
  // only its own card (the server may answer the fleet's beside it).
  const scopes = useMemo(
    () =>
      data
        ? orderScopes(data.scopes, missions?.missions ?? []).filter(
            (scope) => mission === null || scope.mission === mission,
          )
        : [],
    [data, missions, mission],
  );

  // Every mission the scorecard has answered for stays a choice, so picking
  // one does not hide the others. PR #506 R3 R2-5: the seen ids are tagged
  // with the reset epoch they were merged in. After a resetData the prior
  // epoch's ids (e.g. mission 42 from the previous user) are gated to [] on
  // the very next render and can never merge back into the new epoch's
  // choices; the new card's ids seed the fresh epoch.
  const [seenState, setSeenState] = useState<{ epoch: number; ids: number[] }>({
    epoch: 0,
    ids: [],
  });
  useEffect(() => {
    const ids = (data?.scopes ?? [])
      .map((scope) => scope.mission)
      .filter((id): id is number => id !== null);
    if (ids.length === 0) return;
    setSeenState((current) => {
      if (current.epoch !== resetCount) {
        return { epoch: resetCount, ids };
      }
      const merged = new Set([...current.ids, ...ids]);
      return merged.size === current.ids.length
        ? current
        : { epoch: resetCount, ids: [...merged] };
    });
  }, [data, resetCount]);
  const seen = seenState.epoch === resetCount ? seenState.ids : [];

  // The picked scope is epoch-cleared synchronously via the epoch-tagged
  // missionState above (R4 R3-3): no passive reset effect may leave the
  // first post-reset commit pinned to the previous epoch's mission id.

  const choices = useMemo(() => {
    const ids = new Set<number>([...seen, ...titles.keys()]);
    if (mission !== null) ids.add(mission);
    return [...ids].sort((left, right) => left - right);
  }, [seen, titles, mission]);

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        repeatsNav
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

      {/* The scope filter, below the header on a phone. */}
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
          <div className="mx-auto flex max-w-[1600px] flex-col gap-3 p-3 sm:p-4">
            {scorecard.error && (
              <div className="flex items-start gap-2 rounded-md border border-destructive/30 bg-fail-tint px-3 py-2">
                <OctagonAlert size={14} className="mt-0.5 shrink-0 text-destructive" />
                <div className="min-w-0 text-label">
                  <span className="font-medium text-destructive">
                    {tr(locale, "最近一次刷新失败", "The last refresh failed")}
                  </span>
                  <span className="text-foreground/85"> — {scorecard.error}</span>
                  <div className="text-caption text-muted-foreground">
                    {tr(locale, "显示的是", "Showing the answer from")} {relativeTime(loaded?.at_ms, locale)}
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
                  hint={tr(locale, "此时间窗内没有舰队或任务数据。", "No fleet or mission scope in this window.")}
                />
              </Card>
            ) : (
              <>
                {scopes
                  .filter((scope) => !isQuietScope(scope))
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
                <QuietScopes
                  scopes={scopes.filter(isQuietScope)}
                  window={since}
                  titles={titles}
                />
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

/** All scopes, or one mission (`mission=N`). */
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
      onChange={(event) => {
        const next = event.target.value;
        onChange(next === "" ? null : Number(next));
      }}
      className={cx(
        "truncate rounded-md border border-surface-border bg-surface px-2 text-caption font-medium text-foreground transition-colors hover:border-border-strong focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring",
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

function missionOption(id: number, title: string | undefined, locale: Locale): string {
  const name = tr(locale, `任务 #${id}`, `Mission #${id}`);
  if (!title) return name;
  const short = title.length > 48 ? `${title.slice(0, 47)}…` : title;
  return `${name} — ${short}`;
}

/** The first non-empty line of a mission's text, without a heading mark. */
function firstLine(text: string | null): string | null {
  if (!text) return null;
  const line = text
    .split("\n")
    .map((part) => part.trim())
    .find((part) => part !== "");
  return line ? line.replace(/^#+\s*/, "") : null;
}

// ---------------------------------------------------------------------------
// Window notes

/** What the page must say of its window, when anything: the cost may still
 * grow while the archive settles, and the tokens may begin after the
 * window's start. Nothing otherwise: the window itself is the toggle's. */
function WindowNotes({ card }: { card: Scorecard }) {
  const { locale } = useLocale();
  const notes = [settlingNote(card, locale), tokenReachNote(card, locale)].filter((note): note is string => note !== null);
  if (notes.length === 0) return null;
  return (
    <div role="note" className="flex min-w-0 items-start gap-2 rounded-md border border-surface-border bg-surface px-3 py-2 text-caption text-muted-foreground">
      <Info size={14} aria-hidden="true" className="mt-0.5 shrink-0 text-faint-foreground" />
      <div className="min-w-0 space-y-0.5 break-words">
        {notes.map((note) => (
          <p key={note}>{note}</p>
        ))}
      </div>
    </div>
  );
}

/** Missions with no landing in the window: one line each, not a grid of
 * "not enough data". */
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
                {scopeLabel(scope, locale)} · {tr(locale, `${window} 内无落地`, `no landings in ${window}`)}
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

// ---------------------------------------------------------------------------
// Scopes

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
        <h2 className="text-label font-medium text-foreground">{scopeLabel(scope, locale)}</h2>
        {title && (
          <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground" title={title}>
            {title}
          </span>
        )}
        <span className="tnum ml-auto text-caption text-muted-foreground">
          {landings} {nUnit("throughput", landings, locale)}
        </span>
      </header>

      {/* Nine dimensions, one 3×3 grid (two across on a phone). */}
      <div data-sc-kpi-grid className="grid grid-cols-2 gap-2 p-3 sm:gap-3 sm:p-4 lg:grid-cols-3 [&>*]:min-w-0">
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

      {/* The system's own book (objective 680), beside the grid and never
          mixed into it: a friction that cost time without costing the
          agent its first pass shows here alone. */}
      {hasSystemFriction(scope.systemFriction) && (
        <div className="border-t border-surface-border px-4 py-3">
          <SystemFrictionPanel friction={scope.systemFriction} />
        </div>
      )}

      <div className="border-t border-surface-border px-4 py-3">
        {scope.days.length === 0 ? (
          <SectionLabel>{tr(locale, "按天 · 此时间窗无数据", "Per day · no days in this window")}</SectionLabel>
        ) : (
          <Collapsible label={`${tr(locale, "按天（UTC）", "Per day (UTC)")} · ${scope.days.length}`}>
            <DaysTable days={scope.days} minN={minN} />
          </Collapsible>
        )}
      </div>
    </Card>
  );
}

/** One dimension: its value, its trend against the previous window, n and
 * the previous value; what it is made of folded under it. */
function DimensionTile({
  dimKey,
  dimensions,
  minN,
  ownerNote,
}: {
  dimKey: DimensionKey;
  dimensions: Dimensions;
  minN: number;
  /** Gate time's owner-runs note (objective 076), beside the owner's runs. */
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
  // Gate time says how much of it decided nothing (objective 067); report
  // to live says its median in hours and how many are live (objective 081).
  const note = tileNote(dimKey, dimension as GateSpending, locale);

  return (
    <section
      aria-label={label}
      className="flex min-w-0 flex-col gap-1.5 rounded-md border border-surface-border bg-page-canvas/40 p-2.5 sm:p-3"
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
        <div className="tnum truncate text-title-sm font-semibold text-foreground" title={shown.title || undefined}>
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

      <div className="mt-auto flex min-w-0 flex-wrap items-center gap-x-3 gap-y-0.5 text-micro text-muted-foreground">
        <span className="tnum" title={`${dimension.n} ${nUnit(dimKey, dimension.n, locale)}`}>
          n {dimension.n}
        </span>
        {/* No previous window, no "previous —" (design §2.8). */}
        {dimension.previous !== null && (
          <span className="tnum min-w-0 truncate">
            {tr(locale, "上一窗口", "prev")}{" "}
            <span className="text-foreground" title={rawTitle(dimKey, dimension.previous) || undefined}>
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
          <ChevronRight size={11} aria-hidden="true" className="transition-transform group-open:rotate-90" />
          {tr(locale, "构成", "Breakdown")}
        </summary>
        <div className="mt-1 space-y-1.5">
          {groups.map((group, index) => (
            <div key={group.title ?? `own-${index}`}>
              {group.title && <div className="text-micro text-faint-foreground">{group.title}</div>}
              {group.parts.length === 0 ? (
                <p className="text-micro text-faint-foreground">{tr(locale, "无", "none")}</p>
              ) : (
                <dl className="space-y-px">
                  {group.parts.map((part) => (
                    <div
                      key={part.label}
                      className={cx(
                        // A long value ("3,123,319,774 tokens · 16,882,810 per
                        // landing") wraps under its label, which keeps its
                        // width: the model's name is the row's point (§2.8).
                        "flex min-w-0 flex-wrap items-baseline gap-x-2 text-caption",
                        group.title && "pl-2",
                      )}
                    >
                      <dt className="max-w-full shrink-0 truncate text-muted-foreground" title={part.title ?? part.label}>
                        {part.label}
                      </dt>
                      <dd className="tnum ml-auto min-w-0 max-w-full truncate text-right text-foreground" title={part.title}>
                        {part.value}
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

// ---------------------------------------------------------------------------
// Per day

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
            {days.map((day, index) => (
              <tr key={day.day || `index-${index}`} className="hover:bg-surface-hover/50">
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
                      {!cell.enough && <span className="sr-only"> {tr(locale, "数据不足", "not enough data")}</span>}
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
