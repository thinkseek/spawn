import { Check, ChevronDown, ChevronRight, Clock, Layers, Lock, OctagonAlert, RefreshCw } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { apiHeaders } from "../../api";
import { useStorePoll } from "../../storePoll";
import {
  EPISODE_OUTCOMES,
  availableMissionIds,
  episodeStatsByPreset,
  episodeSyncPoints,
  fetchOptionalEpisodes,
  filterEpisodes,
  outcomeTone,
  type EpisodeOutcome,
  type EpisodesResponse,
  type PresetEpisodeStats,
  type TaskEpisode,
} from "../../episodes.ts";
import { fetchGrading, peekGrading } from "../../gradingApi";
import type { GradingCatalog, GradingPreset, TopDownTierGroup, TopDownTierId } from "../../grading.ts";
import { gradeTone, groupByTopDownTier, presetEngineModelLabel, presetStateTone } from "../../grading.ts";
import type { Locale } from "../../i18n.ts";
import { hashFor } from "../../navigation.ts";
import { Badge } from "../ui/badge";
import { Card, CardHeader, EmptyState, LiveStatus, PageHeader, tr, useLocale } from "../ui";
import { SystemFrictionPanel } from "../scorecard/SystemFriction";
import { hasSystemFriction } from "../../systemFriction.ts";

const POLL_MS = 10_000;
/** Episodes shown before "show all". */
const EPISODE_PREVIEW = 5;

/** Each tier's name and one-line role. Which models fill a tier is read from
 * the catalog the backend returns, never written here. */
function tierCopy(locale: Locale, id: TopDownTierId): { name: string; role: string } {
  switch (id) {
    case "t3":
      return {
        name: tr(locale, "T3 · 顶层决策", "T3 · Top decision"),
        role: tr(locale, "架构、安全、凭据、迁移，以及 L2 返工的最终兜底", "Architecture, security, credentials, migrations; final fallback for L2 rework"),
      };
    case "t2":
      return {
        name: tr(locale, "T2 · 主线执行", "T2 · Mainline"),
        role: tr(locale, "默认执行与监督；T1 未启用时承接 L1 任务", "Default execution and supervision; takes L1 work when T1 is off"),
      };
    case "t1":
      return {
        name: tr(locale, "T1 · 机械分流", "T1 · Mechanical offload"),
        role: tr(locale, "可选，仅限确定性低风险工作；首次被拒即升到 T2", "Opt-in, deterministic low-risk work only; steps up to T2 on first rejection"),
      };
    case "ungraded":
      return {
        name: tr(locale, "未评级", "Ungraded"),
        role: tr(locale, "已注册但尚无评级的预设", "Registered presets without a grade yet"),
      };
  }
}

function outcomeLabel(locale: Locale, outcome: EpisodeOutcome): string {
  switch (outcome) {
    case "landed":
      return tr(locale, "已落地", "landed");
    case "accepted":
      return tr(locale, "已通过", "accepted");
    case "rejected":
      return tr(locale, "被拒", "rejected");
    case "aborted":
      return tr(locale, "已中止", "aborted");
    case "over_budget":
      return tr(locale, "超预算", "over budget");
    case "cancelled":
      return tr(locale, "已取消", "cancelled");
    case "in_flight":
      return tr(locale, "执行中", "in flight");
  }
}

/** Read the catalog ahead of a click (routePrefetch.ts). */
export async function warmGrading(): Promise<void> {
  await fetchGrading(new AbortController().signal);
}

/**
 * Read-only grading page backed by `GET /api/grading` and `GET /api/episodes`:
 * one hierarchical view of the top-down tiers and the presets in each (with
 * their replayed track record), then the episode replay below.
 */
export function GradingView({ initialMissionId = null }: { initialMissionId?: number | null } = {}) {
  const { locale } = useLocale();
  const grading = useStorePoll<GradingCatalog>("grading", fetchGrading, POLL_MS, { initial: peekGrading });
  const episodes = useOptionalEpisodesState();
  const data = grading.data;
  const routableCount = data?.presets.filter((preset) => preset.routing_grade !== null).length ?? 0;

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={<h1 className="truncate text-body font-semibold text-foreground">{tr(locale, "评级", "Agent grading")}</h1>}
      >
        <LiveStatus
          error={grading.error}
          label={
            data
              ? tr(
                  locale,
                  `${data.presets.length} 个预设 · ${routableCount} 个可路由`,
                  `${data.presets.length} preset${data.presets.length === 1 ? "" : "s"} · ${routableCount} routable`,
                )
              : tr(locale, "连接中", "Connecting")
          }
        />
      </PageHeader>

      {!data ? (
        <div className="grid flex-1 place-items-center">
          <p className="text-caption text-faint-foreground">
            {grading.error
              ? tr(locale, `无法连接评级接口：${grading.error}`, `Could not reach the grading API: ${grading.error}`)
              : tr(locale, "正在加载评级目录…", "Loading grading catalog…")}
          </p>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[1400px] flex-col gap-5 p-4 sm:p-6">
            {/* The system's own book (objective 680): what the system cost,
                kept out of every preset's grade and calibration window. */}
            {hasSystemFriction(data.systemFriction) && (
              <Card>
                <div className="px-4 py-3">
                  <SystemFrictionPanel friction={data.systemFriction} />
                </div>
              </Card>
            )}
            <TierHierarchy catalog={data} episodes={episodes.data} />
            <EpisodesTimelineSection data={episodes.data} error={episodes.error} initialMissionId={initialMissionId} />
          </div>
        </div>
      )}
    </main>
  );
}

/** The three-tier model told once: each tier as a header with its presets
 * nested beneath, every preset carrying its replayed track record. */
function TierHierarchy({ catalog, episodes }: { catalog: GradingCatalog; episodes: EpisodesResponse | null }) {
  const { locale } = useLocale();
  const groups = groupByTopDownTier(catalog.presets);
  const stats = episodes ? episodeStatsByPreset(episodes.episodes) : null;

  return (
    <Card>
      <CardHeader
        icon={<Layers size={14} />}
        title={<span>{tr(locale, "分级与预设", "Tiers & presets")}</span>}
        meta={
          <span className="min-w-0 text-caption text-muted-foreground">
            {tr(locale, "任务按难度路由到对应层级，返工时逐级上升", "Tasks route by difficulty; rework steps up a tier")}
          </span>
        }
      />

      {catalog.presets.length === 0 ? (
        <EmptyState
          icon={<Layers size={20} />}
          title={tr(locale, "评级目录为空", "Grading catalog is empty")}
          hint={
            <span>
              {tr(locale, "用以下命令初始化：", "Seed the stack with ")}
              <code className="font-mono select-all">spawn grade init-topdown</code>
              {tr(locale, "（加 ", " (add ")}
              <code className="font-mono select-all">--with-l1</code>
              {tr(locale, " 启用机械分流）", " for mechanical offload)")}
            </span>
          }
        />
      ) : (
        <div className="divide-y divide-surface-border">
          {groups.map((group) => (
            <TierBlock key={group.id} group={group} stats={stats} />
          ))}
        </div>
      )}

      {catalog.profiles.length > 0 && (
        <div className="flex min-w-0 flex-wrap items-center gap-1.5 border-t border-surface-border px-4 py-2 text-micro text-faint-foreground">
          <span>{tr(locale, "执行配置", "Execution profiles")}</span>
          {catalog.profiles.map((profile) => (
            <Badge key={profile} tone="neutral">
              <span className="font-mono">{profile}</span>
            </Badge>
          ))}
        </div>
      )}
    </Card>
  );
}

function TierBlock({ group, stats }: { group: TopDownTierGroup; stats: Map<string, PresetEpisodeStats> | null }) {
  const { locale } = useLocale();
  const copy = tierCopy(locale, group.id);
  const active = group.presets.filter((preset) => preset.state === "active").length;

  return (
    <section className="min-w-0">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 bg-inset/40 px-4 py-2.5">
        {group.grade && <Badge tone={gradeTone(group.grade)}>{group.grade}</Badge>}
        <h3 className="text-label font-semibold text-foreground">{copy.name}</h3>
        <span className="min-w-0 flex-1 basis-48 text-caption text-muted-foreground">{copy.role}</span>
        <span className="tnum text-micro text-faint-foreground">
          {tr(locale, `${active}/${group.presets.length} 启用`, `${active}/${group.presets.length} active`)}
        </span>
      </div>

      {group.presets.length === 0 ? (
        <p className="px-4 py-2.5 text-caption text-faint-foreground">
          {group.id === "t1" ? (
            <>
              {tr(locale, "未启用。选择已定价的模型，运行 ", "Off. Choose a priced model and run ")}
              <code className="font-mono select-all">spawn grade init-topdown --with-l1 --l1-model &lt;model&gt;</code>
              {tr(locale, "。启用前 L1 任务由 T2 承接。", ". Until then L1 tasks run on T2.")}
            </>
          ) : (
            tr(locale, "此层级暂无预设。", "No presets in this tier.")
          )}
        </p>
      ) : (
        <ul className="divide-y divide-surface-border">
          {group.presets.map((preset) => (
            <PresetRow key={preset.preset_id} preset={preset} stats={stats?.get(preset.preset_id) ?? null} statsLoaded={stats !== null} />
          ))}
        </ul>
      )}
    </section>
  );
}

function PresetRow({
  preset,
  stats,
  statsLoaded,
}: {
  preset: GradingPreset;
  stats: PresetEpisodeStats | null;
  statsLoaded: boolean;
}) {
  const { locale } = useLocale();
  const grades = [
    preset.calibrated_grade && tr(locale, `校准 ${preset.calibrated_grade}`, `calibrated ${preset.calibrated_grade}`),
    preset.onboarded_grade && tr(locale, `入职 ${preset.onboarded_grade}`, `onboarded ${preset.onboarded_grade}`),
  ].filter(Boolean);

  return (
    <li className="flex min-w-0 flex-col gap-2 px-4 py-3.5 md:flex-row md:items-center md:gap-6">
      <div className="min-w-0 flex-1 space-y-1.5">
        <div className="flex min-w-0 flex-wrap items-center gap-1.5">
          <span className="min-w-0 truncate font-mono text-label font-semibold text-foreground">{preset.preset_id}</span>
          <Badge tone={presetStateTone(preset.state)}>{presetStateLabel(locale, preset.state)}</Badge>
          {preset.routing_grade === null && <Badge tone="neutral">{tr(locale, "不参与路由", "not routed")}</Badge>}
          {preset.locked_grade && (
            <Badge
              tone="info"
              icon={<Lock size={11} />}
              title={tr(locale, `评级锁定在 ${preset.locked_grade}，校准不会改动`, `Grade locked at ${preset.locked_grade}; calibration leaves it alone`)}
            >
              {tr(locale, `锁定 ${preset.locked_grade}`, `locked ${preset.locked_grade}`)}
            </Badge>
          )}
          {preset.reprobe_due && (
            <Badge
              tone="warning"
              icon={<RefreshCw size={11} />}
              title={tr(locale, "启用 SPAWN_GRADING_REPROBE_SECS 时将重新探测", "Due a re-probe when SPAWN_GRADING_REPROBE_SECS is enabled")}
            >
              {tr(locale, "待重测", "re-probe due")}
            </Badge>
          )}
        </div>
        <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 text-caption text-muted-foreground">
          <span className="min-w-0 truncate font-mono text-foreground/90">
            {presetEngineModelLabel(preset)}
          </span>
          <span aria-hidden="true">·</span>
          <span className="font-mono">{preset.profile}</span>
          {preset.label_only && <span className="text-faint-foreground">{tr(locale, "仅标签", "label-only")}</span>}
          <span aria-hidden="true">·</span>
          <span className="tnum">{tr(locale, `成本档 ${preset.cost_rank}`, `cost rank ${preset.cost_rank}`)}</span>
          {grades.length > 0 && (
            <>
              <span aria-hidden="true">·</span>
              <span className="font-mono">{grades.join(" · ")}</span>
            </>
          )}
        </div>
      </div>

      <PresetStats stats={stats} loaded={statsLoaded} />
    </li>
  );
}

function presetStateLabel(locale: Locale, state: GradingPreset["state"]): string {
  switch (state) {
    case "active":
      return tr(locale, "启用", "active");
    case "demoted":
      return tr(locale, "降级", "demoted");
    case "disabled":
      return tr(locale, "停用", "disabled");
    case "unexamined":
      return tr(locale, "未考核", "unexamined");
    case "unknown":
      return tr(locale, "未知", "unknown");
  }
}

/** A preset's replayed track record in one line: episodes, landing rate over
 * closed episodes, in flight, rework. */
function PresetStats({ stats, loaded }: { stats: PresetEpisodeStats | null; loaded: boolean }) {
  const { locale } = useLocale();
  if (!loaded) return null;
  if (!stats) {
    return <span className="shrink-0 text-micro text-faint-foreground">{tr(locale, "暂无回放", "No episodes yet")}</span>;
  }
  const rate = stats.closed > 0 ? `${Math.round((stats.landed / stats.closed) * 100)}%` : "—";
  return (
    <dl className="grid shrink-0 grid-cols-4 gap-4 text-right md:w-80">
      <PresetStat label={tr(locale, "回放", "Episodes")} value={String(stats.total)} />
      <PresetStat label={tr(locale, "落地率", "Landed")} value={rate} />
      <PresetStat label={tr(locale, "执行中", "In flight")} value={String(stats.inFlight)} />
      <PresetStat label={tr(locale, "返工", "Rework")} value={String(stats.rework)} warn={stats.rework > 0} />
    </dl>
  );
}

function PresetStat({ label, value, warn = false }: { label: string; value: string; warn?: boolean }) {
  return (
    <div className="min-w-0">
      <dt className="truncate text-micro text-faint-foreground">{label}</dt>
      <dd className={warn ? "tnum text-body font-semibold text-warning" : "tnum text-body font-semibold text-foreground"}>{value}</dd>
    </div>
  );
}

function useOptionalEpisodesState() {
  const [data, setData] = useState<EpisodesResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const etagRef = useRef<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    let activeController: AbortController | null = null;

    const load = async () => {
      activeController?.abort();
      const controller = new AbortController();
      activeController = controller;
      const result = await fetchOptionalEpisodes({
        signal: controller.signal,
        headers: apiHeaders(),
        etag: etagRef.current,
      });
      if (cancelled || controller.signal.aborted) return;
      if (result.ok) {
        etagRef.current = result.etag;
        setError(null);
        if (!result.notModified) {
          setData(result.data);
        }
      } else {
        setError(result.error);
      }
    };

    void load();
    const timer = setInterval(() => {
      void load();
    }, POLL_MS);

    return () => {
      cancelled = true;
      activeController?.abort();
      clearInterval(timer);
    };
  }, []);

  return { data, error };
}

function EpisodesTimelineSection({
  data,
  error,
  initialMissionId = null,
}: {
  data: EpisodesResponse | null;
  error: string | null;
  initialMissionId?: number | null;
}) {
  const { locale } = useLocale();
  const [missionFilter, setMissionFilter] = useState<string>(() =>
    initialMissionId !== null ? String(initialMissionId) : "all",
  );
  useEffect(() => {
    if (initialMissionId !== null) setMissionFilter(String(initialMissionId));
  }, [initialMissionId]);
  const [outcomeFilter, setOutcomeFilter] = useState<EpisodeOutcome | "all">("all");
  const [reworkOnly, setReworkOnly] = useState(false);
  const [diagOpen, setDiagOpen] = useState(false);
  const [showAll, setShowAll] = useState(false);

  const episodes = data?.episodes ?? [];
  const missionIds = availableMissionIds(episodes);
  const parsedMission = missionFilter === "all" ? null : Number(missionFilter);
  const filtered = filterEpisodes(episodes, {
    missionId: parsedMission !== null && Number.isFinite(parsedMission) ? parsedMission : null,
    outcome: outcomeFilter,
    reworkOnly,
  })
    .slice()
    .sort((a, b) => b.assigned_seq - a.assigned_seq);
  const shown = showAll ? filtered : filtered.slice(0, EPISODE_PREVIEW);
  const hidden = filtered.length - shown.length;

  return (
    <Card>
      <CardHeader
        icon={<Clock size={14} />}
        title={<span>{tr(locale, "任务执行回放", "Episode Replay")}</span>}
        meta={
          data ? (
            <span className="tnum inline-flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
              <span>
                {filtered.length}/{data.summary.total}{" "}
                {tr(locale, "条回放", data.summary.total === 1 ? "episode" : "episodes")}
              </span>
            </span>
          ) : (
            <span>{tr(locale, "只读回放", "Read-only replay")}</span>
          )
        }
      />

      {error && !data && (
        <p className="border-b border-surface-border px-4 py-2.5 text-caption text-faint-foreground">
          {tr(
            locale,
            `任务回放暂不可用（${error}），不影响评级目录展示。`,
            `Episode replay feed unavailable (${error}); grading catalog remains unaffected.`,
          )}
        </p>
      )}

      {data && (
        <div className="space-y-3 p-4">
          <div className="flex min-w-0 flex-wrap items-center justify-between gap-2 border-b border-surface-border pb-3">
            <div className="flex min-w-0 flex-wrap items-center gap-1.5 text-caption">
              <Badge tone="success">
                {tr(locale, `已落地 ${data.summary.landed}`, `landed ${data.summary.landed}`)}
              </Badge>
              <Badge tone="success">
                {tr(locale, `已通过 ${data.summary.accepted}`, `accepted ${data.summary.accepted}`)}
              </Badge>
              <Badge tone="info">
                {tr(locale, `执行中 ${data.summary.in_flight}`, `in flight ${data.summary.in_flight}`)}
              </Badge>
              {data.summary.total_rework > 0 && (
                <Badge tone="warning">
                  {tr(locale, `返工 ${data.summary.total_rework}`, `rework ${data.summary.total_rework}`)}
                </Badge>
              )}
              {data.summary.total_reroutes > 0 && (
                <Badge tone="neutral">
                  {tr(locale, `重路由 ${data.summary.total_reroutes}`, `reroutes ${data.summary.total_reroutes}`)}
                </Badge>
              )}
            </div>

            <div className="flex min-w-0 flex-wrap items-center gap-2 text-caption">
              <label className="flex items-center gap-1.5 text-muted-foreground">
                <span>{tr(locale, "任务", "Mission")}</span>
                <select
                  aria-label={tr(locale, "按任务筛选回放", "Filter episodes by mission")}
                  value={missionFilter}
                  onChange={(e) => setMissionFilter(e.target.value)}
                  className="rounded border border-surface-border bg-surface px-2 py-1 text-caption text-foreground"
                >
                  <option value="all">{tr(locale, "全部", "All")}</option>
                  {missionIds.map((mid) => (
                    <option key={mid} value={String(mid)}>
                      M#{mid}
                    </option>
                  ))}
                </select>
              </label>

              <label className="flex items-center gap-1.5 text-muted-foreground">
                <span>{tr(locale, "结果", "Outcome")}</span>
                <select
                  aria-label={tr(locale, "按结果筛选回放", "Filter episodes by outcome")}
                  value={outcomeFilter}
                  onChange={(e) => setOutcomeFilter(e.target.value as EpisodeOutcome | "all")}
                  className="rounded border border-surface-border bg-surface px-2 py-1 text-caption text-foreground"
                >
                  <option value="all">{tr(locale, "全部", "All")}</option>
                  {EPISODE_OUTCOMES.map((out) => (
                    <option key={out} value={out}>
                      {outcomeLabel(locale, out)}
                    </option>
                  ))}
                </select>
              </label>

              <label className="inline-flex cursor-pointer items-center gap-1.5 rounded border border-surface-border bg-surface px-2 py-1 text-caption text-foreground">
                <input type="checkbox" checked={reworkOnly} onChange={(e) => setReworkOnly(e.target.checked)} />
                <span>{tr(locale, "仅看返工", "Rework only")}</span>
              </label>
            </div>
          </div>

          <div className="min-w-0">
            <button
              type="button"
              aria-expanded={diagOpen}
              onClick={() => setDiagOpen((open) => !open)}
              className="inline-flex min-w-0 max-w-full flex-wrap items-center gap-x-2 gap-y-1 text-left text-micro text-faint-foreground transition-colors hover:text-muted-foreground"
            >
              {diagOpen ? <ChevronDown size={12} className="shrink-0" /> : <ChevronRight size={12} className="shrink-0" />}
              <span className="font-medium text-muted-foreground">{tr(locale, "回放一致性诊断", "Replay diagnostics")}</span>
              <span aria-hidden="true">·</span>
              <span className="tnum">
                {data.parity_ok
                  ? tr(locale, "SQL 一致", "SQL parity OK")
                  : tr(locale, `${data.drift_count} 项历史差异`, `parity drift (${data.drift_count})`)}
              </span>
              {data.warnings > 0 && (
                <>
                  <span aria-hidden="true">·</span>
                  <span className="tnum">
                    {tr(
                      locale,
                      `${data.warnings} 条兼容跳过`,
                      `${data.warnings} compat skip${data.warnings === 1 ? "" : "s"}`,
                    )}
                  </span>
                </>
              )}
            </button>

            {diagOpen && (
              <div className="mt-2 space-y-1 rounded-control bg-inset px-3 py-2 text-micro text-muted-foreground">
                <div className="flex flex-wrap items-center gap-1.5">
                  <span className="font-medium text-foreground">
                    {data.parity_ok
                      ? tr(locale, "事件回放与 SQL 状态一致", "Event replay matches SQL projection")
                      : tr(
                          locale,
                          `事件流回放与 SQL 任务表存在 ${data.drift_count} 项历史记录差异`,
                          `${data.drift_count} historical row difference(s) between event replay and SQL mission_tasks`,
                        )}
                  </span>
                </div>
                <p className="break-words text-faint-foreground">
                  {tr(
                    locale,
                    "这是控制面事件回放器与 SQL 表之间的内部一致性自检指标，用于研发排查历史任务投影差异，不会影响当前任务的实际执行与交付。",
                    "Internal self-check comparing control-stream replay against SQL projections for historical schema parity; does not affect active task execution.",
                  )}
                </p>
                <p className="tnum text-faint-foreground">
                  {tr(
                    locale,
                    `评审同步点 ${data.summary.review_sync_points} · 闸门裁决 ${data.summary.gate_verdicts}`,
                    `review sync points ${data.summary.review_sync_points} · gate verdicts ${data.summary.gate_verdicts}`,
                  )}
                </p>
                {data.warnings > 0 && (
                  <p className="inline-flex items-center gap-1.5 text-warning">
                    <OctagonAlert size={11} className="shrink-0" />
                    <span>
                      {tr(
                        locale,
                        `跳过了 ${data.warnings} 条旧版格式的兼容性事件。`,
                        `Skipped ${data.warnings} legacy-format compatibility event${data.warnings === 1 ? "" : "s"} during replay.`,
                      )}
                    </span>
                  </p>
                )}
              </div>
            )}
          </div>

          {filtered.length === 0 ? (
            <p className="py-2 text-caption text-faint-foreground">
              {tr(locale, "当前筛选条件下没有匹配的任务回放。", "No replayed episodes match the selected filter.")}
            </p>
          ) : (
            <>
              <ul className="divide-y divide-surface-border">
                {shown.map((ep) => (
                  <EpisodeRow key={ep.task_id} episode={ep} />
                ))}
              </ul>
              {filtered.length > EPISODE_PREVIEW && (
                <button
                  type="button"
                  aria-expanded={showAll}
                  onClick={() => setShowAll((open) => !open)}
                  className="inline-flex items-center gap-1 text-caption font-medium text-muted-foreground transition-colors hover:text-foreground"
                >
                  {showAll ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                  {showAll
                    ? tr(locale, "收起", "Show fewer")
                    : tr(locale, `显示全部 ${filtered.length} 条（另有 ${hidden} 条）`, `Show all ${filtered.length} (${hidden} more)`)}
                </button>
              )}
            </>
          )}
        </div>
      )}
    </Card>
  );
}

function EpisodeRow({ episode }: { episode: TaskEpisode }) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  const syncPoints = episodeSyncPoints(episode);
  const rerouted =
    episode.first_preset_id !== null && episode.preset_id !== null && episode.first_preset_id !== episode.preset_id;

  return (
    <li className="min-w-0 space-y-1.5 py-3 first:pt-0 last:pb-0">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <span className="font-mono text-label font-semibold text-foreground">T{episode.task_id}</span>
        <a
          href={hashFor({ view: "missions", detail: null })}
          className="font-mono text-micro text-muted-foreground underline-offset-2 hover:text-foreground hover:underline"
          title={tr(locale, `打开任务 #${episode.mission_id}`, `Open mission #${episode.mission_id}`)}
        >
          M#{episode.mission_id}
        </a>
        <Badge tone={outcomeTone(episode.outcome)}>{outcomeLabel(locale, episode.outcome)}</Badge>
        {episode.state !== episode.outcome && <Badge tone="neutral">{episode.state}</Badge>}
        <Badge tone={gradeTone(episode.difficulty)}>{episode.difficulty}</Badge>
        {episode.preset_id && (
          <span className="min-w-0 max-w-full truncate font-mono text-micro text-muted-foreground">
            {rerouted ? `${episode.first_preset_id} → ${episode.preset_id}` : episode.preset_id}
          </span>
        )}
        <span className="ml-auto flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-micro text-faint-foreground">
          {episode.rework > 0 && <span className="text-warning">{tr(locale, `返工 ${episode.rework}`, `rework ${episode.rework}`)}</span>}
          {episode.quality_rejections > 0 && <span>{tr(locale, `被拒 ${episode.quality_rejections}`, `rej ${episode.quality_rejections}`)}</span>}
          {episode.reroutes > 0 && <span>{tr(locale, `重路由 ${episode.reroutes}`, `reroute ${episode.reroutes}`)}</span>}
          <a
            href={hashFor({ view: "sessions", detail: episode.session_id })}
            className="min-w-0 max-w-[12rem] truncate underline-offset-2 hover:text-foreground hover:underline"
            title={tr(locale, `打开会话 ${episode.session_id}`, `Open session ${episode.session_id}`)}
          >
            {episode.session_id}
          </a>
        </span>
      </div>

      {episode.brief && <p className="line-clamp-1 break-words text-caption text-muted-foreground">{episode.brief}</p>}

      {syncPoints.length > 0 && (
        <div className="min-w-0">
          <button
            type="button"
            aria-expanded={open}
            onClick={() => setOpen((value) => !value)}
            className="inline-flex items-center gap-1 text-micro text-faint-foreground transition-colors hover:text-muted-foreground"
          >
            {open ? <ChevronDown size={11} /> : <ChevronRight size={11} />}
            {tr(locale, `评审与闸门 ${syncPoints.length}`, `Review & gate ${syncPoints.length}`)}
          </button>
          {open && (
            <ul
              aria-label={tr(locale, `任务 ${episode.task_id} 的同步点`, `Sync points for task ${episode.task_id}`)}
              className="mt-1 space-y-1 border-l-2 border-surface-border pl-3"
            >
              {syncPoints.map((item) => {
                if (item.kind === "review") {
                  const sp = item.sync;
                  return (
                    <li
                      key={`review-${sp.event_seq}`}
                      className="flex min-w-0 flex-wrap items-center gap-2 text-micro text-muted-foreground"
                    >
                      <Badge tone={sp.accepted ? "success" : "warning"} icon={sp.accepted ? <Check size={10} /> : undefined}>
                        {sp.accepted ? tr(locale, "评审通过", "review accepted") : tr(locale, "评审要求修改", "review: revise")}
                      </Badge>
                      <span className="font-mono text-faint-foreground">rev {sp.revision}</span>
                      {sp.note && <span className="min-w-0 break-words text-foreground/85">{sp.note}</span>}
                    </li>
                  );
                }
                const gv = item.sync;
                const gateTone =
                  gv.verdict === "accepted"
                    ? "success"
                    : gv.verdict === "rejected" || gv.verdict === "aborted"
                      ? "danger"
                      : "warning";
                return (
                  <li
                    key={`gate-${gv.event_seq}`}
                    className="flex min-w-0 flex-wrap items-center gap-2 text-micro text-muted-foreground"
                  >
                    <Badge tone={gateTone}>{tr(locale, `闸门 ${gv.verdict}`, `gate ${gv.verdict}`)}</Badge>
                    <span className="font-mono text-faint-foreground">
                      rev {gv.revision}
                      {gv.class ? ` · ${gv.class}` : ""}
                    </span>
                    {gv.note && <span className="min-w-0 break-words text-foreground/85">{gv.note}</span>}
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      )}
    </li>
  );
}
