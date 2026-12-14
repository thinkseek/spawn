import {
  Check,
  ChevronDown,
  ChevronRight,
  Clock,
  Layers,
  Lock,
  OctagonAlert,
  RefreshCw,
} from "lucide-react";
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
import {
  ROUTING_POLICIES,
  formatBpsPercent,
  formatMicroUsd,
  gradeTone,
  groupByTopDownTier,
  presetEngineModelLabel,
  presetStateTone,
  type GradingCatalog,
  type GradingPreset,
  type ResourceRoutingCatalog,
  type RoutingPolicyId,
  type SkillGrade,
  type TopDownTierGroup,
  type TopDownTierId,
} from "../../grading.ts";
import type { Locale } from "../../i18n.ts";
import { hashFor } from "../../navigation.ts";
import { Badge } from "../ui/badge";
import { Card, CardHeader, EmptyState, LiveStatus, PageHeader, tr, useLocale } from "../ui";
import { SystemFrictionPanel } from "../scorecard/SystemFriction";
import { hasSystemFriction } from "../../systemFriction.ts";

const POLL_MS = 10_000;
const EPISODE_PREVIEW = 5;

const TIER_COPY: Record<
  TopDownTierId,
  { zhName: string; enName: string; zhRole: string; enRole: string }
> = {
  t3: {
    zhName: "T3 · 顶层决策",
    enName: "T3 · Top decision",
    zhRole: "架构、安全、凭据、迁移，以及 L2 返工的最终兜底",
    enRole: "Architecture, security, credentials, migrations; final fallback for L2 rework",
  },
  t2: {
    zhName: "T2 · 主线执行",
    enName: "T2 · Mainline",
    zhRole: "默认执行与监督；T1 未启用时承接 L1 任务",
    enRole: "Default execution and supervision; takes L1 work when T1 is off",
  },
  t1: {
    zhName: "T1 · 机械分流",
    enName: "T1 · Mechanical offload",
    zhRole: "可选，仅限确定性低风险工作；首次被拒即升到 T2",
    enRole: "Opt-in, deterministic low-risk work only; steps up to T2 on first rejection",
  },
  ungraded: {
    zhName: "未评级",
    enName: "Ungraded",
    zhRole: "已注册但尚无评级的预设",
    enRole: "Registered presets without a grade yet",
  },
};
const OUTCOME_LABELS: Record<EpisodeOutcome, [string, string]> = {
  landed: ["已落地", "landed"],
  accepted: ["已通过", "accepted"],
  rejected: ["被拒", "rejected"],
  aborted: ["已中止", "aborted"],
  over_budget: ["超预算", "over budget"],
  cancelled: ["已取消", "cancelled"],
  in_flight: ["执行中", "in flight"],
};
const PRESET_STATE_LABELS: Record<GradingPreset["state"], [string, string]> = {
  active: ["启用", "active"],
  demoted: ["降级", "demoted"],
  disabled: ["停用", "disabled"],
  unexamined: ["未考核", "unexamined"],
  unknown: ["未知", "unknown"],
};
const POLICY_LABELS: Record<RoutingPolicyId, [string, string]> = {
  auto: ["自动", "Auto"],
  "subscription-first": ["订阅优先", "Subscription-first"],
  "quality-first": ["质量优先", "Quality-first"],
  "speed-first": ["速度优先", "Speed-first"],
};
const BILLING_LABELS = {
  subscription: ["订阅额度", "Subscription"],
  pay_per_use: ["按量付费", "Pay-per-use"],
  paid_overflow: ["付费溢出", "Paid overflow"],
} as const;
const QUOTA_LABELS = {
  fresh: ["额度新鲜", "Quota fresh"],
  unknown: ["额度未知/过期", "Quota unknown"],
  exhausted: ["额度耗尽", "Quota exhausted"],
} as const;

const labelOf = <K extends string>(
  locale: Locale,
  table: Record<K, readonly [string, string]>,
  key: K,
) => tr(locale, table[key][0], table[key][1]);
const formatQuantiles = (
  q: { p50_secs: number; p90_secs: number; p95_secs: number } | null,
): string => (q ? `p50 ${q.p50_secs}s · p90 ${q.p90_secs}s · p95 ${q.p95_secs}s` : "—");

export async function warmGrading(): Promise<void> {
  await fetchGrading(new AbortController().signal);
}

export function GradingView({
  initialMissionId = null,
}: { initialMissionId?: number | null } = {}) {
  const { locale } = useLocale();
  const grading = useStorePoll<GradingCatalog>("grading", fetchGrading, POLL_MS, {
    initial: peekGrading,
  });
  const episodes = useOptionalEpisodesState();
  const data = grading.data;
  const routableCount = data?.presets.filter((p) => p.routing_grade !== null).length ?? 0;

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={
          <h1 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "评级", "Agent grading")}
          </h1>
        }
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
              ? tr(
                  locale,
                  `无法连接评级接口：${grading.error}`,
                  `Could not reach the grading API: ${grading.error}`,
                )
              : tr(locale, "正在加载评级目录…", "Loading grading catalog…")}
          </p>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[1400px] flex-col gap-5 p-4 sm:p-6">
            {hasSystemFriction(data.systemFriction) && (
              <Card>
                <div className="px-4 py-3">
                  <SystemFrictionPanel friction={data.systemFriction} />
                </div>
              </Card>
            )}
            {data.resourceRouting && <ResourceRoutingSection routing={data.resourceRouting} />}
            <TierHierarchy catalog={data} episodes={episodes.data} />
            <EpisodesTimelineSection
              data={episodes.data}
              error={episodes.error}
              initialMissionId={initialMissionId}
            />
          </div>
        </div>
      )}
    </main>
  );
}

function TierHierarchy({
  catalog,
  episodes,
}: {
  catalog: GradingCatalog;
  episodes: EpisodesResponse | null;
}) {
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
            {tr(
              locale,
              "任务按难度路由到对应层级，返工时逐级上升",
              "Tasks route by difficulty; rework steps up a tier",
            )}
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
          {groups.map((g) => (
            <TierBlock key={g.id} group={g} stats={stats} />
          ))}
        </div>
      )}
      {catalog.profiles.length > 0 && (
        <div className="flex min-w-0 flex-wrap items-center gap-1.5 border-t border-surface-border px-4 py-2 text-micro text-faint-foreground">
          <span>{tr(locale, "执行配置", "Execution profiles")}</span>
          {catalog.profiles.map((p) => (
            <Badge key={p} tone="neutral">
              <span className="font-mono">{p}</span>
            </Badge>
          ))}
        </div>
      )}
    </Card>
  );
}

function TierBlock({
  group,
  stats,
}: {
  group: TopDownTierGroup;
  stats: Map<string, PresetEpisodeStats> | null;
}) {
  const { locale } = useLocale();
  const copy = TIER_COPY[group.id];
  const active = group.presets.filter((p) => p.state === "active").length;
  return (
    <section className="min-w-0">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 bg-inset/40 px-4 py-2.5">
        {group.grade && <Badge tone={gradeTone(group.grade)}>{group.grade}</Badge>}
        <h3 className="text-label font-semibold text-foreground">
          {tr(locale, copy.zhName, copy.enName)}
        </h3>
        <span className="min-w-0 flex-1 basis-48 text-caption text-muted-foreground">
          {tr(locale, copy.zhRole, copy.enRole)}
        </span>
        <span className="tnum text-micro text-faint-foreground">
          {tr(
            locale,
            `${active}/${group.presets.length} 启用`,
            `${active}/${group.presets.length} active`,
          )}
        </span>
      </div>
      {group.presets.length === 0 ? (
        <p className="px-4 py-2.5 text-caption text-faint-foreground">
          {group.id === "t1" ? (
            <>
              {tr(locale, "未启用。选择已定价的模型，运行 ", "Off. Choose a priced model and run ")}
              <code className="font-mono select-all">
                spawn grade init-topdown --with-l1 --l1-model &lt;model&gt;
              </code>
              {tr(locale, "。启用前 L1 任务由 T2 承接。", ". Until then L1 tasks run on T2.")}
            </>
          ) : (
            tr(locale, "此层级暂无预设。", "No presets in this tier.")
          )}
        </p>
      ) : (
        <ul className="divide-y divide-surface-border">
          {group.presets.map((p) => (
            <PresetRow
              key={p.preset_id}
              preset={p}
              stats={stats?.get(p.preset_id) ?? null}
              statsLoaded={stats !== null}
            />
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
    preset.calibrated_grade &&
      tr(locale, `校准 ${preset.calibrated_grade}`, `calibrated ${preset.calibrated_grade}`),
    preset.onboarded_grade &&
      tr(locale, `入职 ${preset.onboarded_grade}`, `onboarded ${preset.onboarded_grade}`),
  ].filter(Boolean);
  const statItems = stats
    ? [
        { label: tr(locale, "回放", "Episodes"), value: String(stats.total), warn: false },
        {
          label: tr(locale, "落地率", "Landed"),
          value: stats.closed > 0 ? `${Math.round((stats.landed / stats.closed) * 100)}%` : "—",
          warn: false,
        },
        { label: tr(locale, "执行中", "In flight"), value: String(stats.inFlight), warn: false },
        {
          label: tr(locale, "返工", "Rework"),
          value: String(stats.rework),
          warn: stats.rework > 0,
        },
      ]
    : null;

  return (
    <li className="flex min-w-0 flex-col gap-2 px-4 py-3.5 md:flex-row md:items-center md:gap-6">
      <div className="min-w-0 flex-1 space-y-1.5">
        <div className="flex min-w-0 flex-wrap items-center gap-1.5">
          <span className="min-w-0 truncate font-mono text-label font-semibold text-foreground">
            {preset.preset_id}
          </span>
          <Badge tone={presetStateTone(preset.state)}>
            {labelOf(locale, PRESET_STATE_LABELS, preset.state)}
          </Badge>
          {preset.routing_grade === null && (
            <Badge tone="neutral">{tr(locale, "不参与路由", "not routed")}</Badge>
          )}
          {preset.locked_grade && (
            <Badge
              tone="info"
              icon={<Lock size={11} />}
              title={tr(
                locale,
                `评级锁定在 ${preset.locked_grade}，校准不会改动`,
                `Grade locked at ${preset.locked_grade}; calibration leaves it alone`,
              )}
            >
              {tr(locale, `锁定 ${preset.locked_grade}`, `locked ${preset.locked_grade}`)}
            </Badge>
          )}
          {preset.reprobe_due && (
            <Badge
              tone="warning"
              icon={<RefreshCw size={11} />}
              title={tr(
                locale,
                "启用 SPAWN_GRADING_REPROBE_SECS 时将重新探测",
                "Due a re-probe when SPAWN_GRADING_REPROBE_SECS is enabled",
              )}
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
          {preset.label_only && (
            <span className="text-faint-foreground">{tr(locale, "仅标签", "label-only")}</span>
          )}
          <span aria-hidden="true">·</span>
          <span className="tnum">
            {tr(locale, `成本档 ${preset.cost_rank}`, `cost rank ${preset.cost_rank}`)}
          </span>
          {grades.length > 0 && (
            <>
              <span aria-hidden="true">·</span>
              <span className="font-mono">{grades.join(" · ")}</span>
            </>
          )}
        </div>
      </div>

      {statsLoaded &&
        (statItems ? (
          <dl className="grid shrink-0 grid-cols-4 gap-4 text-right md:w-80">
            {statItems.map((s) => (
              <div key={s.label} className="min-w-0">
                <dt className="truncate text-micro text-faint-foreground">{s.label}</dt>
                <dd
                  className={
                    s.warn
                      ? "tnum text-body font-semibold text-warning"
                      : "tnum text-body font-semibold text-foreground"
                  }
                >
                  {s.value}
                </dd>
              </div>
            ))}
          </dl>
        ) : (
          <span className="shrink-0 text-micro text-faint-foreground">
            {tr(locale, "暂无回放", "No episodes yet")}
          </span>
        ))}
    </li>
  );
}

function useOptionalEpisodesState() {
  const [data, setData] = useState<EpisodesResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const etagRef = useRef<string | null>(null);
  useEffect(() => {
    let cancelled = false;
    let active: AbortController | null = null;
    const load = async () => {
      active?.abort();
      const ctrl = new AbortController();
      active = ctrl;
      const res = await fetchOptionalEpisodes({
        signal: ctrl.signal,
        headers: apiHeaders(),
        etag: etagRef.current,
      });
      if (cancelled || ctrl.signal.aborted) return;
      if (res.ok) {
        etagRef.current = res.etag;
        setError(null);
        if (!res.notModified) setData(res.data);
      } else setError(res.error);
    };
    void load();
    const timer = setInterval(() => void load(), POLL_MS);
    return () => {
      cancelled = true;
      active?.abort();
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
                {tr(
                  locale,
                  `执行中 ${data.summary.in_flight}`,
                  `in flight ${data.summary.in_flight}`,
                )}
              </Badge>
              {data.summary.total_rework > 0 && (
                <Badge tone="warning">
                  {tr(
                    locale,
                    `返工 ${data.summary.total_rework}`,
                    `rework ${data.summary.total_rework}`,
                  )}
                </Badge>
              )}
              {data.summary.total_reroutes > 0 && (
                <Badge tone="neutral">
                  {tr(
                    locale,
                    `重路由 ${data.summary.total_reroutes}`,
                    `reroutes ${data.summary.total_reroutes}`,
                  )}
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
                      {labelOf(locale, OUTCOME_LABELS, out)}
                    </option>
                  ))}
                </select>
              </label>
              <label className="inline-flex cursor-pointer items-center gap-1.5 rounded border border-surface-border bg-surface px-2 py-1 text-caption text-foreground">
                <input
                  type="checkbox"
                  checked={reworkOnly}
                  onChange={(e) => setReworkOnly(e.target.checked)}
                />
                <span>{tr(locale, "仅看返工", "Rework only")}</span>
              </label>
            </div>
          </div>

          <div className="min-w-0">
            <button
              type="button"
              aria-expanded={diagOpen}
              onClick={() => setDiagOpen((o) => !o)}
              className="inline-flex min-w-0 max-w-full flex-wrap items-center gap-x-2 gap-y-1 text-left text-micro text-faint-foreground transition-colors hover:text-muted-foreground"
            >
              {diagOpen ? (
                <ChevronDown size={12} className="shrink-0" />
              ) : (
                <ChevronRight size={12} className="shrink-0" />
              )}
              <span className="font-medium text-muted-foreground">
                {tr(locale, "回放一致性诊断", "Replay diagnostics")}
              </span>
              <span aria-hidden="true">·</span>
              <span className="tnum">
                {data.parity_ok
                  ? tr(locale, "SQL 一致", "SQL parity OK")
                  : tr(
                      locale,
                      `${data.drift_count} 项历史差异`,
                      `parity drift (${data.drift_count})`,
                    )}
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
                <span className="block font-medium text-foreground">
                  {data.parity_ok
                    ? tr(locale, "事件回放与 SQL 状态一致", "Event replay matches SQL projection")
                    : tr(
                        locale,
                        `事件流回放与 SQL 任务表存在 ${data.drift_count} 项历史记录差异`,
                        `${data.drift_count} historical row difference(s) between event replay and SQL mission_tasks`,
                      )}
                </span>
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
              {tr(
                locale,
                "当前筛选条件下没有匹配的任务回放。",
                "No replayed episodes match the selected filter.",
              )}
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
                  onClick={() => setShowAll((o) => !o)}
                  className="inline-flex items-center gap-1 text-caption font-medium text-muted-foreground transition-colors hover:text-foreground"
                >
                  {showAll ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                  {showAll
                    ? tr(locale, "收起", "Show fewer")
                    : tr(
                        locale,
                        `显示全部 ${filtered.length} 条（另有 ${hidden} 条）`,
                        `Show all ${filtered.length} (${hidden} more)`,
                      )}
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
    episode.first_preset_id !== null &&
    episode.preset_id !== null &&
    episode.first_preset_id !== episode.preset_id;

  return (
    <li className="min-w-0 space-y-1.5 py-3 first:pt-0 last:pb-0">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <span className="font-mono text-label font-semibold text-foreground">
          T{episode.task_id}
        </span>
        <a
          href={`#/missions?mission=${episode.mission_id}`}
          className="font-mono text-micro text-muted-foreground underline-offset-2 hover:text-foreground hover:underline"
          title={tr(
            locale,
            `打开任务 #${episode.mission_id}`,
            `Open mission #${episode.mission_id}`,
          )}
        >
          M#{episode.mission_id}
        </a>
        <Badge tone={outcomeTone(episode.outcome)}>
          {labelOf(locale, OUTCOME_LABELS, episode.outcome)}
        </Badge>
        {episode.state !== episode.outcome && <Badge tone="neutral">{episode.state}</Badge>}
        <Badge tone={gradeTone(episode.difficulty)}>{episode.difficulty}</Badge>
        {episode.preset_id && (
          <span className="min-w-0 max-w-full truncate font-mono text-micro text-muted-foreground">
            {rerouted ? `${episode.first_preset_id} → ${episode.preset_id}` : episode.preset_id}
          </span>
        )}
        <span className="ml-auto flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-micro text-faint-foreground">
          {episode.rework > 0 && (
            <span className="text-warning">
              {tr(locale, `返工 ${episode.rework}`, `rework ${episode.rework}`)}
            </span>
          )}
          {episode.quality_rejections > 0 && (
            <span>
              {tr(
                locale,
                `被拒 ${episode.quality_rejections}`,
                `rej ${episode.quality_rejections}`,
              )}
            </span>
          )}
          {episode.reroutes > 0 && (
            <span>{tr(locale, `重路由 ${episode.reroutes}`, `reroute ${episode.reroutes}`)}</span>
          )}
          <a
            href={hashFor({ view: "sessions", detail: episode.session_id })}
            className="min-w-0 max-w-[12rem] truncate underline-offset-2 hover:text-foreground hover:underline"
            title={tr(
              locale,
              `打开会话 ${episode.session_id}`,
              `Open session ${episode.session_id}`,
            )}
          >
            {episode.session_id}
          </a>
        </span>
      </div>
      {episode.brief && (
        <p className="line-clamp-1 break-words text-caption text-muted-foreground">
          {episode.brief}
        </p>
      )}
      {syncPoints.length > 0 && (
        <div className="min-w-0">
          <button
            type="button"
            aria-expanded={open}
            onClick={() => setOpen((v) => !v)}
            className="inline-flex items-center gap-1 text-micro text-faint-foreground transition-colors hover:text-muted-foreground"
          >
            {open ? <ChevronDown size={11} /> : <ChevronRight size={11} />}
            {tr(locale, `评审与闸门 ${syncPoints.length}`, `Review & gate ${syncPoints.length}`)}
          </button>
          {open && (
            <ul
              aria-label={tr(
                locale,
                `任务 ${episode.task_id} 的同步点`,
                `Sync points for task ${episode.task_id}`,
              )}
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
                      <Badge
                        tone={sp.accepted ? "success" : "warning"}
                        icon={sp.accepted ? <Check size={10} /> : undefined}
                      >
                        {sp.accepted
                          ? tr(locale, "评审通过", "review accepted")
                          : tr(locale, "评审要求修改", "review: revise")}
                      </Badge>
                      <span className="font-mono text-faint-foreground">rev {sp.revision}</span>
                      {sp.note && (
                        <span className="min-w-0 break-words text-foreground/85">{sp.note}</span>
                      )}
                    </li>
                  );
                }
                const gv = item.sync;
                const tone =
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
                    <Badge tone={tone}>
                      {tr(locale, `闸门 ${gv.verdict}`, `gate ${gv.verdict}`)}
                    </Badge>
                    <span className="font-mono text-faint-foreground">
                      rev {gv.revision}
                      {gv.class ? ` · ${gv.class}` : ""}
                    </span>
                    {gv.note && (
                      <span className="min-w-0 break-words text-foreground/85">{gv.note}</span>
                    )}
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

function ResourceRoutingSection({ routing }: { routing: ResourceRoutingCatalog }) {
  const { locale } = useLocale();
  const [policy, setPolicy] = useState<RoutingPolicyId>("auto");
  const [difficulty, setDifficulty] = useState<SkillGrade>("l2");
  const [showRejected, setShowRejected] = useState(false);

  const decision = routing.decisions[difficulty]?.[policy] ?? null;
  const replay = routing.replay[policy] ?? null;
  const selected = decision?.selected ?? null;
  const quotaText =
    selected && selected.quota_status !== "not_applicable"
      ? labelOf(locale, QUOTA_LABELS, selected.quota_status)
      : null;

  return (
    <Card>
      <CardHeader
        icon={<Layers size={14} />}
        title={<span>{tr(locale, "执行资源选择与解释", "Resource routing & explanation")}</span>}
        meta={
          decision ? (
            <Badge tone={decision.evidence_mode === "empirical_peer_evidence" ? "success" : "info"}>
              {decision.evidence_mode === "empirical_peer_evidence"
                ? tr(locale, "同类实证排序", "Peer evidence")
                : tr(locale, "冷启动回退可信评级", "Cold-start trusted grading")}
            </Badge>
          ) : null
        }
      />

      <div className="space-y-4 p-4">
        <div className="flex min-w-0 flex-wrap items-center justify-between gap-2 border-b border-surface-border pb-3">
          <div
            className="flex flex-wrap items-center gap-1.5"
            role="group"
            aria-label={tr(locale, "路由策略", "Routing policy")}
          >
            {ROUTING_POLICIES.map((id) => (
              <button
                key={id}
                type="button"
                aria-pressed={policy === id}
                onClick={() => setPolicy(id)}
                className={
                  policy === id
                    ? "rounded-md border border-accent bg-accent/15 px-2.5 py-1 text-caption font-semibold text-foreground"
                    : "rounded-md border border-surface-border bg-inset px-2.5 py-1 text-caption text-muted-foreground hover:text-foreground"
                }
              >
                {labelOf(locale, POLICY_LABELS, id)}
              </button>
            ))}
          </div>
          <div
            className="flex items-center gap-1"
            role="group"
            aria-label={tr(locale, "任务难度", "Task difficulty")}
          >
            {(["l1", "l2", "l3"] as const).map((g) => (
              <button
                key={g}
                type="button"
                aria-pressed={difficulty === g}
                onClick={() => setDifficulty(g)}
                className={
                  difficulty === g
                    ? "rounded-md border border-accent bg-accent/15 px-2 py-1 font-mono text-micro font-semibold text-foreground uppercase"
                    : "rounded-md border border-surface-border bg-inset px-2 py-1 font-mono text-micro text-muted-foreground uppercase hover:text-foreground"
                }
              >
                {g}
              </button>
            ))}
          </div>
        </div>

        {decision && (
          <div className="space-y-3">
            {selected ? (
              <div className="space-y-2 rounded-lg border border-surface-border bg-inset/50 p-3">
                <div className="flex flex-wrap items-center gap-1.5">
                  <Badge tone="success">{tr(locale, "已选资源", "Selected")}</Badge>
                  <span className="font-mono text-label font-semibold text-foreground">
                    {selected.preset_id}
                  </span>
                  <span className="font-mono text-caption text-muted-foreground">
                    {selected.engine}/{selected.model_label}
                  </span>
                  <Badge tone="neutral">{selected.node_name}</Badge>
                  <Badge tone={gradeTone(selected.routing_grade)}>{selected.routing_grade}</Badge>
                  <Badge tone={selected.billing_mode === "subscription" ? "info" : "neutral"}>
                    {labelOf(locale, BILLING_LABELS, selected.billing_mode)}
                  </Badge>
                  {quotaText && (
                    <Badge tone={selected.quota_status === "fresh" ? "success" : "warning"}>
                      {quotaText}
                    </Badge>
                  )}
                </div>

                <dl className="grid grid-cols-2 gap-3 text-caption sm:grid-cols-4">
                  <div>
                    <dt className="text-micro text-faint-foreground">
                      {tr(locale, "首过率估计", "First-pass est.")}
                    </dt>
                    <dd className="tnum font-semibold text-foreground">
                      {formatBpsPercent(selected.estimate.first_pass_bps)}
                    </dd>
                  </div>
                  <div>
                    <dt className="text-micro text-faint-foreground">
                      {tr(locale, "预计交付时间", "Est. delivery")}
                    </dt>
                    <dd className="tnum font-semibold text-foreground">
                      {selected.estimate.time.total_expected_secs}s
                      <span className="ml-1 text-micro font-normal text-faint-foreground">
                        (q{selected.estimate.time.queue_secs}+e{selected.estimate.time.exec_secs}+rw
                        {selected.estimate.time.expected_rework_secs})
                      </span>
                    </dd>
                  </div>
                  <div>
                    <dt className="text-micro text-faint-foreground">
                      {tr(locale, "新增现金支出", "Incremental cash")}
                    </dt>
                    <dd className="tnum font-semibold text-foreground">
                      {formatMicroUsd(selected.estimate.cost.incremental_cash_micro_usd)}
                    </dd>
                  </div>
                  <div>
                    <dt className="text-micro text-faint-foreground">
                      {tr(locale, "订阅机会成本", "Sub. opportunity")}
                    </dt>
                    <dd className="tnum font-semibold text-foreground">
                      {formatMicroUsd(selected.estimate.cost.subscription_opportunity_micro_usd)}
                    </dd>
                  </div>
                </dl>

                {selected.reasons.length > 0 && (
                  <ul className="space-y-0.5 border-t border-surface-border pt-2 text-caption text-muted-foreground">
                    {selected.reasons.map((r, i) => (
                      <li key={i} className="break-words">
                        • {r}
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            ) : (
              <div className="flex items-start gap-2 rounded-lg border border-warning/40 bg-warning/10 p-3 text-caption text-foreground">
                <OctagonAlert size={15} className="mt-0.5 shrink-0 text-warning" />
                <div>
                  <p className="font-semibold">
                    {tr(locale, "无可用候选资源", "No eligible candidate")}
                  </p>
                  {decision.zero_candidate_reason && (
                    <p className="text-muted-foreground">{decision.zero_candidate_reason}</p>
                  )}
                </div>
              </div>
            )}

            {decision.alternatives.length > 0 && (
              <div className="space-y-1.5">
                <h4 className="text-micro font-semibold text-faint-foreground">
                  {tr(
                    locale,
                    `备选与未采用原因（${decision.alternatives.length}）`,
                    `Alternatives & why not chosen (${decision.alternatives.length})`,
                  )}
                </h4>
                <ul className="divide-y divide-surface-border rounded-md border border-surface-border">
                  {decision.alternatives.map((alt) => (
                    <li
                      key={alt.candidate_id}
                      className="flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-caption"
                    >
                      <span className="font-mono text-foreground">{alt.candidate_id}</span>
                      <span className="min-w-0 flex-1 text-muted-foreground">
                        {alt.not_chosen_reason}
                      </span>
                      <span className="tnum text-micro text-faint-foreground">
                        {formatBpsPercent(alt.estimate.first_pass_bps)} ·{" "}
                        {alt.estimate.time.total_expected_secs}s ·{" "}
                        {formatMicroUsd(alt.estimate.cost.incremental_cash_micro_usd)}
                      </span>
                    </li>
                  ))}
                </ul>
              </div>
            )}

            {decision.rejected.length > 0 && (
              <div>
                <button
                  type="button"
                  aria-expanded={showRejected}
                  onClick={() => setShowRejected((o) => !o)}
                  className="inline-flex items-center gap-1 text-micro text-faint-foreground hover:text-foreground"
                >
                  {showRejected ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                  <span>
                    {tr(
                      locale,
                      `硬过滤排除的候选（${decision.rejected.length}）`,
                      `Hard-filtered candidates (${decision.rejected.length})`,
                    )}
                  </span>
                </button>
                {showRejected && (
                  <ul className="mt-1.5 divide-y divide-surface-border rounded-md border border-surface-border">
                    {decision.rejected.map((rej) => (
                      <li
                        key={rej.candidate_id}
                        className="flex flex-wrap items-center gap-2 px-3 py-1.5 text-micro"
                      >
                        <span className="font-mono text-foreground">{rej.candidate_id}</span>
                        <span className="text-muted-foreground">{rej.summary}</span>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            )}
          </div>
        )}

        {replay && replay.coverage.total_records > 0 && (
          <div className="space-y-2 border-t border-surface-border pt-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h4 className="text-micro font-semibold text-faint-foreground">
                {tr(locale, "脱敏历史回放对比", "Sanitized historical replay comparison")}
              </h4>
              <span className="tnum text-micro text-faint-foreground">
                {tr(
                  locale,
                  `覆盖 ${replay.coverage.evaluable_records}/${replay.coverage.total_records}（${formatBpsPercent(replay.coverage.coverage_bps)}）· 排除基建故障 ${replay.coverage.infra_fault_excluded}`,
                  `Coverage ${replay.coverage.evaluable_records}/${replay.coverage.total_records} (${formatBpsPercent(replay.coverage.coverage_bps)}) · Infra excluded ${replay.coverage.infra_fault_excluded}`,
                )}
              </span>
            </div>
            <div className="grid gap-2 md:grid-cols-3">
              {[
                {
                  title: tr(locale, "原路由实测", "Baseline (observed)"),
                  badge: tr(locale, "实测", "Observed"),
                  tone: "neutral" as const,
                  warn: false,
                  line1: `${tr(locale, "首过率", "First-pass")}: ${formatBpsPercent(replay.baseline_observed.first_pass_bps)}`,
                  line2: formatQuantiles(replay.baseline_observed.delivery_time_quantiles),
                  line3: `${tr(locale, "增量费用", "Incremental cash")}: ${formatMicroUsd(replay.baseline_observed.total_incremental_cash_micro_usd)}`,
                },
                {
                  title: tr(locale, "一致决策实测", "Matched (observed)"),
                  badge: tr(locale, "实测", "Observed"),
                  tone: "success" as const,
                  warn: false,
                  line1: `${tr(locale, "样本", "Matched")}: ${replay.coverage.same_choice_records} · ${formatBpsPercent(replay.router_matched_observed.first_pass_bps)}`,
                  line2: formatQuantiles(replay.router_matched_observed.delivery_time_quantiles),
                  line3: `${tr(locale, "增量费用", "Incremental cash")}: ${formatMicroUsd(replay.router_matched_observed.total_incremental_cash_micro_usd)}`,
                },
                {
                  title: tr(locale, "切换任务反事实估计", "Switched (counterfactual)"),
                  badge: tr(locale, "反事实估计", "Counterfactual"),
                  tone: "warning" as const,
                  warn: true,
                  line1: `${tr(locale, "切换", "Switched")}: ${replay.counterfactual_estimates.switched_count} (${formatBpsPercent(replay.counterfactual_estimates.counterfactual_share_bps)}) · ${formatBpsPercent(replay.counterfactual_estimates.estimated_switched_first_pass_bps)}`,
                  line2: formatQuantiles(
                    replay.counterfactual_estimates.estimated_switched_delivery_quantiles,
                  ),
                  line3: `${tr(locale, "估现金/机会", "Est. cash / opp")}: ${formatMicroUsd(replay.counterfactual_estimates.estimated_switched_incremental_cash_micro_usd)} / ${formatMicroUsd(replay.counterfactual_estimates.estimated_switched_opportunity_micro_usd)}`,
                },
              ].map((card) => (
                <div
                  key={card.title}
                  className={
                    card.warn
                      ? "rounded-md border border-warning/40 bg-warning/5 p-2.5 text-caption"
                      : "rounded-md border border-surface-border p-2.5 text-caption"
                  }
                >
                  <div className="flex items-center justify-between">
                    <span className="font-semibold text-foreground">{card.title}</span>
                    <Badge tone={card.tone}>{card.badge}</Badge>
                  </div>
                  <p className="tnum mt-1 text-micro text-muted-foreground">{card.line1}</p>
                  <p className="tnum text-micro text-muted-foreground">{card.line2}</p>
                  <p className="tnum text-micro text-muted-foreground">{card.line3}</p>
                </div>
              ))}
            </div>
          </div>
        )}
      </div>
    </Card>
  );
}
