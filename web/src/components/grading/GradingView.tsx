import { Check, Clock, Layers, Lock, OctagonAlert, RefreshCw } from "lucide-react";
import { useEffect, useRef, useState } from "react";

import { apiHeaders, getAuthEpoch } from "../../api";
import { useAuthReset, useVisiblePoll } from "../../hooks/useCommon";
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
  type TaskEpisode,
} from "../../episodes.ts";
import {
  ROUTING_POLICIES,
  fetchGrading,
  peekGrading,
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
  type TopDownTierId,
} from "../../grading.ts";
import {
  gradingHashForTab,
  gradingTabFromHash,
  hashFor,
  type GradingTab,
} from "../../navigation.ts";
import { EVALUATOR_GRADE_META } from "../../evaluatorSummary.ts";
import { Badge } from "../ui/badge";
import {
  Card,
  CardHeader,
  EmptyState,
  FilterChips,
  FoldSection,
  LiveStatus,
  NoticeBanner,
  PageShell,
  SelectFilter,
  ShowMoreButton,
  trKey,
  useLocale,
} from "../ui";
import { SystemFrictionPanel } from "../scorecard/SystemFriction";
import { hasSystemFriction } from "../../systemFriction.ts";
import { EvaluatorOverview, EvaluatorStatusHeader } from "./EvaluatorOverview";
import { SegmentedControl } from "../ui/segmented-control";
import { UiEvalPanel } from "./UiEvalPanel";

const POLL_MS = 10_000;
const EPISODE_PREVIEW = 5;

const TIER_COPY: Record<TopDownTierId, [string, string, string, string]> = {
  t3: [
    "T3 · 顶层决策",
    "T3 · Top decision",
    "架构、安全、凭据、迁移，以及 L2 返工的最终兜底",
    "Architecture, security, credentials, migrations; final fallback for L2 rework",
  ],
  t2: [
    "T2 · 主线执行",
    "T2 · Mainline",
    "默认执行与监督；T1 未启用时承接 L1 任务",
    "Default execution and supervision; takes L1 work when T1 is off",
  ],
  t1: [
    "T1 · 机械分流",
    "T1 · Mechanical offload",
    "可选，仅限确定性低风险工作；首次被拒即升到 T2",
    "Opt-in, deterministic low-risk work only; steps up to T2 on first rejection",
  ],
  ungraded: [
    "未评级",
    "Ungraded",
    "已注册但尚无评级的预设",
    "Registered presets without a grade yet",
  ],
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
  auto: ["自动 · EffectFirstRouter", "Auto · EffectFirstRouter"],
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

const formatQuantiles = (
  q: { p50_secs: number; p90_secs: number; p95_secs: number } | null,
): string => (q ? `p50 ${q.p50_secs}s · p90 ${q.p90_secs}s · p95 ${q.p95_secs}s` : "—");

export async function warmGrading(): Promise<void> {
  await fetchGrading(new AbortController().signal);
}

export function GradingView({
  initialMissionId = null,
  initialTaskId = null,
  onNavigateHash,
}: {
  initialMissionId?: number | null;
  initialTaskId?: number | null;
  onNavigateHash?: (hash: string) => void;
} = {}) {
  const { t } = useLocale();
  const grading = useStorePoll<GradingCatalog>("grading", fetchGrading, POLL_MS, {
    initial: peekGrading,
  });
  const [tab, setTab] = useState<GradingTab>(() =>
    typeof window !== "undefined" ? gradingTabFromHash(window.location.hash) : "rsi",
  );
  useEffect(() => {
    if (typeof window === "undefined") return;
    const sync = () => setTab(gradingTabFromHash(window.location.hash));
    window.addEventListener("hashchange", sync);
    return () => window.removeEventListener("hashchange", sync);
  }, []);

  const switchTab = (next: GradingTab) => {
    setTab(next);
    const target = gradingHashForTab(
      next,
      typeof window !== "undefined" ? window.location.hash : "",
    );
    if (onNavigateHash) onNavigateHash(target);
    else if (typeof window !== "undefined") window.location.hash = target;
  };

  const [epData, setEpData] = useState<EpisodesResponse | null>(null);
  const [epError, setEpError] = useState<string | null>(null);
  const etagRef = useRef<string | null>(null);
  useAuthReset(() => {
    etagRef.current = null;
    setEpData(null);
    setEpError(null);
  });
  useVisiblePoll(
    true,
    POLL_MS,
    async (signal) => {
      const ep = getAuthEpoch();
      const res = await fetchOptionalEpisodes({ signal, headers: apiHeaders(), etag: etagRef.current });
      if (signal.aborted || getAuthEpoch() !== ep) return;
      if (res.ok) {
        etagRef.current = res.etag;
        setEpError(null);
        if (!res.notModified) setEpData(res.data);
      } else {
        setEpError(res.error);
      }
    },
    [],
  );

  const data = grading.data;
  const routableCount = data?.presets.filter((p) => p.routing_grade !== null).length ?? 0;
  const sc = data?.evaluation?.system_score;
  const scMeta = sc ? EVALUATOR_GRADE_META[sc.grade] : null;

  return (
    <PageShell
      title={
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <h1 className="line-clamp-1 break-words text-title font-semibold tracking-tight text-foreground [text-wrap:initial]">
            {t("模型评估与路由", "Model × Harness Evaluator & Router")}
          </h1>
          {sc && scMeta && (
            <Badge
              tone={scMeta.tone}
              data-testid="grading-overall-score-badge"
              title={t("系统评估综合分（辅助参考指标）", "Overall evaluator score (secondary signal)")}
            >
              {t(`综合 ${sc.overall_score}/100`, `Overall ${sc.overall_score}/100`)}
            </Badge>
          )}
        </div>
      }
      actions={
        <LiveStatus
          error={grading.error}
          label={
            data
              ? t(
                  `${data.presets.length} 个预设 · ${routableCount} 个可路由`,
                  `${data.presets.length} preset${data.presets.length === 1 ? "" : "s"} · ${routableCount} routable`,
                )
              : t("连接中", "Connecting")
          }
        />
      }
      bodyClassName={!data ? "grid place-items-center" : undefined}
    >
      {!data ? (
        <p className="text-caption text-faint-foreground">
          {grading.error
            ? t(`无法连接评级接口：${grading.error}`, `Could not reach the grading API: ${grading.error}`)
            : t("正在加载评级目录…", "Loading grading catalog…")}
        </p>
      ) : (
        <div className="mx-auto flex max-w-[1440px] flex-col gap-4 p-4 sm:p-5">
          <EvaluatorStatusHeader catalog={data} />

          <SegmentedControl<GradingTab>
            kind="tabs"
            size="sm"
            aria-label={t("评估视图标签", "Evaluator section tab")}
            value={tab}
            onChange={(next) => switchTab(next)}
            options={[
              { value: "rsi", label: t("RSI 闭环", "RSI Loop"), controls: "grading-panel-rsi" },
              { value: "models", label: t("模型与路由", "Models & Routing"), controls: "grading-panel-models" },
              { value: "replay", label: t("任务回放", "Task Replay"), controls: "grading-panel-replay" },
            ]}
          />

          {tab === "rsi" ? (
            <div role="tabpanel" id="grading-panel-rsi" aria-label={t("RSI 闭环", "RSI Loop")} className="flex flex-col gap-4">
              <EvaluatorOverview catalog={data} tab="rsi" />
              {hasSystemFriction(data.systemFriction) && (
                <Card>
                  <div className="px-4 py-3">
                    <SystemFrictionPanel friction={data.systemFriction} />
                  </div>
                </Card>
              )}
              <UiEvalPanel snapshot={data.uiEval} telemetry={data.uiTelemetry} />
            </div>
          ) : tab === "models" ? (
            <div role="tabpanel" id="grading-panel-models" aria-label={t("模型与路由", "Models & Routing")} className="flex flex-col gap-4">
              <EvaluatorOverview catalog={data} tab="models" />
              {data.resourceRouting && <ResourceRoutingSection routing={data.resourceRouting} />}
              <TiersPresetsCard data={data} epData={epData} />
            </div>
          ) : (
            <div role="tabpanel" id="grading-panel-replay" aria-label={t("任务回放", "Task Replay")} className="flex flex-col gap-4">
              <EpisodesTimelineSection
                data={epData}
                error={epError}
                initialMissionId={initialMissionId}
                initialTaskId={initialTaskId}
              />
              <EvaluatorOverview catalog={data} tab="replay" />
            </div>
          )}
        </div>
      )}
    </PageShell>
  );
}

function TiersPresetsCard({ data, epData }: { data: GradingCatalog; epData: EpisodesResponse | null }) {
  const { locale, t } = useLocale();
  const groups = groupByTopDownTier(data.presets);
  const stats = epData ? episodeStatsByPreset(epData.episodes) : null;
  const boardByPreset = new Map(
    (data.evaluation?.model_harness_leaderboard ?? []).map((r) => [r.preset_id, r]),
  );
  return (
    <>
      <Card>
        <CardHeader
          icon={<Layers size={14} />}
          title={<span>{t("分级与预设", "Tiers & presets")}</span>}
          meta={
            <span className="min-w-0 text-caption text-muted-foreground">
              {t(
                "任务按难度路由到对应层级，返工时逐级上升",
                "Tasks route by difficulty; rework steps up a tier",
              )}
            </span>
          }
        />
        {data.presets.length === 0 ? (
          <EmptyState
            icon={<Layers size={20} />}
            title={t("评级目录为空", "Grading catalog is empty")}
            hint={
              <span>
                {t("用以下命令初始化：", "Seed the stack with ")}
                <code className="font-mono select-all">spawn grade init-topdown</code>
                {t("（加 ", " (add ")}
                <code className="font-mono select-all">--with-l1</code>
                {t(" 启用机械分流）", " for mechanical offload)")}
              </span>
            }
          />
        ) : (
          <div className="divide-y divide-surface-border">
            {groups.map((g) => {
              const [zhName, enName, zhRole, enRole] = TIER_COPY[g.id];
              const active = g.presets.filter((p) => p.state === "active").length;
              return (
                <section key={g.id} className="min-w-0">
                  <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 bg-inset/40 px-4 py-2.5">
                    {g.grade && <Badge tone={gradeTone(g.grade)}>{g.grade.toUpperCase()}</Badge>}
                    <h3 className="text-label font-semibold text-foreground">{t(zhName, enName)}</h3>
                    <span className="min-w-0 flex-1 basis-48 text-caption text-muted-foreground">
                      {t(zhRole, enRole)}
                    </span>
                    <span className="tnum text-micro text-faint-foreground">
                      {t(`${active}/${g.presets.length} 启用`, `${active}/${g.presets.length} active`)}
                    </span>
                  </div>
                  {g.presets.length === 0 ? (
                    <div className="flex flex-col items-start gap-1.5 px-4 py-2.5 text-caption text-faint-foreground">
                      {g.id === "t1" ? (
                        <>
                          <span>{t("未启用（L1 任务当前由 T2 承接）。选择已定价模型后运行：", "Off (L1 tasks run on T2). Choose a priced model and run:")}</span>
                          <code data-allow-x-scroll="true" className="block max-w-full overflow-x-auto whitespace-nowrap rounded-control border border-surface-border bg-inset px-2 py-0.5 font-mono text-micro text-foreground select-all">
                            spawn grade init-topdown --with-l1 --l1-model &lt;model&gt;
                          </code>
                        </>
                      ) : (
                        <span>{t("此层级暂无预设。", "No presets in this tier.")}</span>
                      )}
                    </div>
                  ) : (
                    <ul className="divide-y divide-surface-border">
                      {g.presets.map((p) => {
                        const ps = stats?.get(p.preset_id) ?? null;
                        const lb = boardByPreset.get(p.preset_id) ?? null;
                        const grades = [
                          p.calibrated_grade && t(`校准 ${p.calibrated_grade.toUpperCase()}`, `calibrated ${p.calibrated_grade.toUpperCase()}`),
                          p.onboarded_grade && t(`入职 ${p.onboarded_grade.toUpperCase()}`, `onboarded ${p.onboarded_grade.toUpperCase()}`),
                        ].filter(Boolean);
                        const statItems = lb
                          ? [
                              { label: t("实证样本", "Samples"), value: p.state === "active" && lb.judged_samples < 5 ? `${lb.judged_samples}/5` : String(lb.judged_samples), warn: p.state === "active" && lb.judged_samples < 5 },
                              { label: t("净通过率", "CleanPass"), value: formatBpsPercent(lb.clean_pass_bps), warn: lb.clean_pass_bps !== null && lb.clean_pass_bps < 7_500 },
                              { label: "p50 / p80", value: lb.p80_exec_secs !== null ? `${lb.median_exec_secs ?? "—"}s/${lb.p80_exec_secs}s` : "—", warn: false },
                              { label: t("执行中", "In flight"), value: String(ps?.inFlight ?? 0), warn: false },
                            ]
                          : ps
                            ? [
                                { label: t("回放", "Episodes"), value: String(ps.total), warn: false },
                                { label: t("落地率", "Landed"), value: ps.closed > 0 ? `${Math.round((ps.landed / ps.closed) * 100)}%` : "—", warn: false },
                                { label: t("执行中", "In flight"), value: String(ps.inFlight), warn: false },
                                { label: t("返工", "Rework"), value: String(ps.rework), warn: ps.rework > 0 },
                              ]
                            : null;
                        return (
                          <li
                            key={p.preset_id}
                            className="flex min-w-0 flex-col gap-2 px-4 py-3.5 md:flex-row md:items-center md:gap-6"
                          >
                            <div className="min-w-0 flex-1 space-y-1.5">
                              <div className="flex min-w-0 flex-wrap items-center gap-1.5">
                                <span className="min-w-0 truncate font-mono text-label font-semibold text-foreground">
                                  {p.preset_id}
                                </span>
                                <Badge tone={presetStateTone(p.state)}>
                                  {trKey(locale, PRESET_STATE_LABELS, p.state)}
                                </Badge>
                                {p.routing_grade === null && (
                                  <Badge tone="neutral">{t("不参与路由", "not routed")}</Badge>
                                )}
                                {p.locked_grade && (
                                  <Badge
                                    tone="info"
                                    icon={<Lock size={11} />}
                                    title={t(
                                      `评级锁定在 ${p.locked_grade.toUpperCase()}，校准不会改动`,
                                      `Grade locked at ${p.locked_grade.toUpperCase()}; calibration leaves it alone`,
                                    )}
                                  >
                                    {t(`锁定 ${p.locked_grade.toUpperCase()}`, `locked ${p.locked_grade.toUpperCase()}`)}
                                  </Badge>
                                )}
                                {lb?.canary_due && (
                                  <Badge
                                    tone="success"
                                    title={t(
                                      "异步 L1/L2 Canary 已就绪，将收集实证样本",
                                      "Async L1/L2 canary ready to collect empirical samples",
                                    )}
                                  >
                                    {t("Canary 就绪", "canary due")}
                                  </Badge>
                                )}
                                {p.reprobe_due && (
                                  <Badge
                                    tone="warning"
                                    icon={<RefreshCw size={11} />}
                                    title={t(
                                      "未锁定预设的 PV5 重新校准已到期",
                                      "PV5 recalibration due on unlocked preset",
                                    )}
                                  >
                                    {t("PV5 重测", "PV5 re-probe")}
                                  </Badge>
                                )}
                              </div>
                              <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 text-caption text-muted-foreground">
                                <span
                                  className="min-w-0 truncate font-mono text-foreground/90"
                                  title={presetEngineModelLabel(p)}
                                >
                                  {presetEngineModelLabel(p)}
                                </span>
                                <span aria-hidden="true">·</span>
                                <span className="font-mono">{p.profile}</span>
                                {p.label_only && (
                                  <span className="text-faint-foreground">{t("仅标签", "label-only")}</span>
                                )}
                                <span aria-hidden="true">·</span>
                                <span className="tnum">{t(`成本档 ${p.cost_rank}`, `cost rank ${p.cost_rank}`)}</span>
                                {grades.length > 0 && (
                                  <>
                                    <span aria-hidden="true">·</span>
                                    <span className="font-mono">{grades.join(" · ")}</span>
                                  </>
                                )}
                              </div>
                            </div>
                            {(lb !== null || stats !== null) &&
                              (statItems ? (
                                <dl className="grid shrink-0 grid-cols-2 gap-x-4 gap-y-2 text-left sm:grid-cols-[minmax(0,0.9fr)_minmax(0,1fr)_minmax(6.75rem,1.45fr)_minmax(0,0.85fr)] md:w-[25rem] md:text-right">
                                  {statItems.map((s) => (
                                    <div key={s.label} className="min-w-0">
                                      <dt className="truncate text-micro text-faint-foreground">{s.label}</dt>
                                      <dd
                                        className={
                                          s.warn
                                            ? "tnum whitespace-nowrap text-body font-semibold text-warning"
                                            : "tnum whitespace-nowrap text-body font-semibold text-foreground"
                                        }
                                      >
                                        {s.value}
                                      </dd>
                                    </div>
                                  ))}
                                </dl>
                              ) : (
                                <span className="shrink-0 text-micro text-faint-foreground">
                                  {t("暂无回放", "No episodes yet")}
                                </span>
                              ))}
                          </li>
                        );
                      })}
                    </ul>
                  )}
                </section>
              );
            })}
          </div>
        )}
        {data.profiles.length > 0 && (
          <div className="flex min-w-0 flex-wrap items-center gap-1.5 border-t border-surface-border px-4 py-2 text-micro text-faint-foreground">
            <span>{t("执行配置", "Execution profiles")}</span>
            {data.profiles.map((p) => (
              <Badge key={p} tone="neutral">
                <span className="font-mono">{p}</span>
              </Badge>
            ))}
          </div>
        )}
      </Card>
    </>
  );
}

function EpisodesTimelineSection(p: {
  data: EpisodesResponse | null;
  error: string | null;
  initialMissionId?: number | null;
  initialTaskId?: number | null;
}) {
  const { data, error, initialMissionId = null, initialTaskId = null } = p;
  const { locale, t } = useLocale();
  const [missionFilter, setMissionFilter] = useState<string>(() =>
    initialMissionId !== null ? String(initialMissionId) : "all",
  );
  useEffect(() => {
    if (initialMissionId !== null) setMissionFilter(String(initialMissionId));
  }, [initialMissionId]);
  const [outcomeFilter, setOutcomeFilter] = useState<EpisodeOutcome | "all">("all");
  const [reworkOnly, setReworkOnly] = useState(false);
  const [showAll, setShowAll] = useState(false);
  const targetRef = useRef<HTMLLIElement | null>(null);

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
  const targetIdx =
    initialTaskId !== null ? filtered.findIndex((ep) => ep.task_id === initialTaskId) : -1;
  const baseShown = showAll ? filtered : filtered.slice(0, EPISODE_PREVIEW);
  const shown =
    targetIdx >= baseShown.length
      ? [filtered[targetIdx], ...baseShown]
      : baseShown;
  const hidden = Math.max(0, filtered.length - shown.length);

  useEffect(() => {
    if (initialTaskId !== null && targetRef.current) {
      targetRef.current.scrollIntoView({ block: "nearest" });
    }
  }, [initialTaskId, data]);

  return (
    <Card>
      <CardHeader
        icon={<Clock size={14} />}
        title={<span>{t("任务执行回放", "Episode Replay")}</span>}
        meta={
          data ? (
            <span className="tnum">
              {data.episodes.length < data.summary.total
                ? t(`已加载最新 ${data.episodes.length}/${data.summary.total} 条（当前筛选 ${filtered.length}）`, `loaded latest ${data.episodes.length}/${data.summary.total} (${filtered.length} shown)`)
                : `${filtered.length}/${data.summary.total} ${t("条回放", data.summary.total === 1 ? "episode" : "episodes")}`}
            </span>
          ) : (
            <span>{t("只读回放", "Read-only replay")}</span>
          )
        }
      />

      {error && !data && (
        <p className="max-w-[65ch] border-b border-surface-border px-4 py-2.5 text-caption text-faint-foreground">
          {t(
            `任务回放暂不可用（${error}），不影响评级目录展示。`,
            `Episode replay feed unavailable (${error}); grading catalog remains unaffected.`,
          )}
        </p>
      )}

      {data && (
        <div className="space-y-3 p-4">
          <div className="flex min-w-0 flex-wrap items-center justify-between gap-2 border-b border-surface-border pb-3">
            <div className="flex min-w-0 flex-wrap items-center gap-1.5 text-caption">
              <Badge tone="success">{t(`已落地 ${data.summary.landed}`, `landed ${data.summary.landed}`)}</Badge>
              <Badge tone="success">{t(`已通过 ${data.summary.accepted}`, `accepted ${data.summary.accepted}`)}</Badge>
              <Badge tone="info">{t(`执行中 ${data.summary.in_flight}`, `in flight ${data.summary.in_flight}`)}</Badge>
              {data.summary.total_rework > 0 && (
                <Badge tone="warning">{t(`返工 ${data.summary.total_rework}`, `rework ${data.summary.total_rework}`)}</Badge>
              )}
              {data.summary.total_reroutes > 0 && (
                <Badge tone="neutral">{t(`重路由 ${data.summary.total_reroutes}`, `reroutes ${data.summary.total_reroutes}`)}</Badge>
              )}
            </div>

            <div className="flex min-w-0 flex-wrap items-center gap-2 text-caption">
              <SelectFilter
                label={t("任务", "Mission")}
                ariaLabel={t("按任务筛选回放", "Filter episodes by mission")}
                value={missionFilter}
                onChange={setMissionFilter}
                options={[
                  { value: "all", label: t("全部", "All") },
                  ...missionIds.map((mid) => ({ value: String(mid), label: `M#${mid}` })),
                ]}
              />
              <SelectFilter
                label={t("结果", "Outcome")}
                ariaLabel={t("按结果筛选回放", "Filter episodes by outcome")}
                value={outcomeFilter}
                onChange={(v) => setOutcomeFilter(v as EpisodeOutcome | "all")}
                options={[
                  { value: "all", label: t("全部", "All") },
                  ...EPISODE_OUTCOMES.map((out) => ({ value: out, label: trKey(locale, OUTCOME_LABELS, out) })),
                ]}
              />
              <label className="inline-flex cursor-pointer items-center gap-1.5 rounded border border-surface-border bg-surface px-2.5 py-1 text-caption text-foreground pointer-coarse:min-h-10">
                <input type="checkbox" checked={reworkOnly} onChange={(e) => setReworkOnly(e.target.checked)} />
                <span>{t("仅看返工", "Rework only")}</span>
              </label>
            </div>
          </div>

          <FoldSection
            title={
              <span className="inline-flex flex-wrap items-center gap-x-2">
                <span>{t("回放一致性诊断", "Replay diagnostics")}</span>
                <span aria-hidden="true">·</span>
                <span className="tnum font-normal text-faint-foreground">
                  {data.parity_ok
                    ? t("SQL 一致", "SQL parity OK")
                    : t(`${data.drift_count} 项历史差异`, `parity drift (${data.drift_count})`)}
                  {data.warnings > 0 &&
                    ` · ${t(`${data.warnings} 条兼容跳过`, `${data.warnings} compat skip${data.warnings === 1 ? "" : "s"}`)}`}
                </span>
              </span>
            }
          >
            <div className="space-y-1 rounded-control bg-inset px-3 py-2 text-micro text-muted-foreground">
              <span className="block font-medium text-foreground">
                {data.parity_ok
                  ? t("事件回放与 SQL 状态一致", "Event replay matches SQL projection")
                  : t(
                      `事件流回放与 SQL 任务表存在 ${data.drift_count} 项历史记录差异`,
                      `${data.drift_count} historical row difference(s) between event replay and SQL mission_tasks`,
                    )}
              </span>
              <p className="max-w-[65ch] break-words text-faint-foreground">
                {t(
                  "这是控制面事件回放器与 SQL 表之间的内部一致性自检指标，用于研发排查历史任务投影差异，不会影响当前任务的实际执行与交付。",
                  "Internal self-check comparing control-stream replay against SQL projections for historical schema parity; does not affect active task execution.",
                )}
              </p>
              <p className="tnum text-faint-foreground">
                {t(
                  `评审同步点 ${data.summary.review_sync_points} · 闸门裁决 ${data.summary.gate_verdicts}`,
                  `review sync points ${data.summary.review_sync_points} · gate verdicts ${data.summary.gate_verdicts}`,
                )}
              </p>
              {data.warnings > 0 && (
                <p className="inline-flex items-center gap-1.5 text-warning">
                  <OctagonAlert size={11} className="shrink-0" />
                  <span>
                    {t(
                      `跳过了 ${data.warnings} 条旧版格式的兼容性事件。`,
                      `Skipped ${data.warnings} legacy-format compatibility event${data.warnings === 1 ? "" : "s"} during replay.`,
                    )}
                  </span>
                </p>
              )}
            </div>
          </FoldSection>

          {filtered.length === 0 ? (
            <p className="py-2 text-caption text-faint-foreground">
              {t("当前筛选条件下没有匹配的任务回放。", "No replayed episodes match the selected filter.")}
            </p>
          ) : (
            <>
              <ul className="divide-y divide-surface-border">
                {shown.map((ep) => (
                  <EpisodeRow
                    key={ep.task_id}
                    episode={ep}
                    highlighted={initialTaskId !== null && ep.task_id === initialTaskId}
                    rowRef={initialTaskId !== null && ep.task_id === initialTaskId ? targetRef : undefined}
                  />
                ))}
              </ul>
              {filtered.length > EPISODE_PREVIEW && (
                <ShowMoreButton
                  locale={locale}
                  expanded={showAll}
                  total={filtered.length}
                  hidden={hidden}
                  onToggle={() => setShowAll((o) => !o)}
                />
              )}
            </>
          )}
        </div>
      )}
    </Card>
  );
}

function EpisodeRow({
  episode,
  highlighted = false,
  rowRef,
}: {
  episode: TaskEpisode;
  highlighted?: boolean;
  rowRef?: React.Ref<HTMLLIElement>;
}) {
  const { locale, t } = useLocale();
  const syncPoints = episodeSyncPoints(episode);
  const rerouted =
    episode.first_preset_id !== null &&
    episode.preset_id !== null &&
    episode.first_preset_id !== episode.preset_id;

  return (
    <li
      ref={rowRef}
      className={
        highlighted
          ? "min-w-0 space-y-1.5 rounded-control bg-info-tint/30 px-2.5 py-3 ring-1 ring-info/40"
          : "min-w-0 space-y-1.5 py-3 first:pt-0 last:pb-0"
      }
    >
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
        <span className="font-mono text-label font-semibold text-foreground">T{episode.task_id}</span>
        <a
          href={`#/missions?mission=${episode.mission_id}`}
          className="font-mono text-micro text-muted-foreground underline-offset-2 hover:text-foreground hover:underline"
          title={t(`打开任务 #${episode.mission_id}`, `Open mission #${episode.mission_id}`)}
        >
          M#{episode.mission_id}
        </a>
        <Badge tone={outcomeTone(episode.outcome)}>{trKey(locale, OUTCOME_LABELS, episode.outcome)}</Badge>
        {episode.state !== episode.outcome && <Badge tone="neutral">{episode.state}</Badge>}
        <Badge tone={gradeTone(episode.difficulty)}>{episode.difficulty.toUpperCase()}</Badge>
        {episode.preset_id && (
          <span className="min-w-0 max-w-full truncate font-mono text-micro text-muted-foreground">
            {rerouted ? `${episode.first_preset_id} → ${episode.preset_id}` : episode.preset_id}
          </span>
        )}
        <span className="ml-auto flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-micro text-faint-foreground">
          {episode.rework > 0 && (
            <span className="text-warning">{t(`返工 ${episode.rework}`, `rework ${episode.rework}`)}</span>
          )}
          {episode.quality_rejections > 0 && (
            <span>{t(`被拒 ${episode.quality_rejections}`, `rej ${episode.quality_rejections}`)}</span>
          )}
          {episode.reroutes > 0 && (
            <span>{t(`重路由 ${episode.reroutes}`, `reroute ${episode.reroutes}`)}</span>
          )}
          <a
            href={hashFor({ view: "sessions", detail: episode.session_id })}
            className="min-w-0 max-w-[12rem] truncate underline-offset-2 hover:text-foreground hover:underline"
            title={t(`打开会话 ${episode.session_id}`, `Open session ${episode.session_id}`)}
          >
            {episode.session_id === "session_supervisor"
              ? t("主控会话", "Master")
              : episode.session_id.startsWith("session_worker_")
                ? `${t("工作会话", "Worker")} · ${episode.session_id.slice("session_worker_".length)}`
                : episode.session_id}
          </a>
        </span>
      </div>
      {episode.brief && (
        <p className="line-clamp-1 max-w-[65ch] break-words text-caption text-muted-foreground" title={episode.brief}>{episode.brief}</p>
      )}
      {syncPoints.length > 0 && (
        <FoldSection title={t("评审与闸门", "Review & gate")} count={syncPoints.length}>
          <ul
            aria-label={t(`任务 ${episode.task_id} 的同步点`, `Sync points for task ${episode.task_id}`)}
            className="space-y-1 border-l-2 border-surface-border pl-3"
          >
            {syncPoints.map((item) => {
              const rev = item.kind === "review";
              const sp = item.sync;
              const tone = rev
                ? item.sync.accepted ? "success" : "warning"
                : item.sync.verdict === "accepted"
                  ? "success"
                  : item.sync.verdict === "rejected" || item.sync.verdict === "aborted"
                    ? "danger"
                    : "warning";
              return (
                <li key={`${item.kind}-${sp.event_seq}`} className="flex min-w-0 flex-wrap items-center gap-2 text-micro text-muted-foreground">
                  <Badge tone={tone} icon={rev && item.sync.accepted ? <Check size={10} /> : undefined}>
                    {rev
                      ? item.sync.accepted
                        ? t("评审通过", "review accepted")
                        : t("评审要求修改", "review: revise")
                      : t(`闸门 ${item.sync.verdict}`, `gate ${item.sync.verdict}`)}
                  </Badge>
                  <span className="font-mono text-faint-foreground">
                    rev {sp.revision}
                    {!rev && item.sync.class ? ` · ${item.sync.class}` : ""}
                  </span>
                  {sp.note && <span className="min-w-0 break-words text-foreground/85">{sp.note}</span>}
                </li>
              );
            })}
          </ul>
        </FoldSection>
      )}
    </li>
  );
}

function ResourceRoutingSection({ routing }: { routing: ResourceRoutingCatalog }) {
  const { locale, t } = useLocale();
  const [policy, setPolicy] = useState<RoutingPolicyId>("auto");
  const [difficulty, setDifficulty] = useState<SkillGrade>("l2");

  const decision = routing.decisions[difficulty]?.[policy] ?? null;
  const replay = routing.replay[policy] ?? null;
  const selected = decision?.selected ?? null;
  const quotaText =
    selected && selected.quota_status !== "not_applicable"
      ? trKey(locale, QUOTA_LABELS, selected.quota_status)
      : null;
  const selectedMetrics = selected
    ? [
        [
          t("净通过率 (CleanPass)", "CleanPass est."),
          formatBpsPercent(selected.estimate.clean_pass_bps || selected.estimate.first_pass_bps),
        ],
        [
          t("预计交付耗时", "Est. delivery"),
          `${selected.estimate.time.total_expected_secs}s`,
        ],
        [
          t("全局效果损失 (越低越优)", "Effect loss (lower=better)"),
          String(selected.estimate.cost.effect_loss),
        ],
        [t("新增现金支出", "Incremental cash"), formatMicroUsd(selected.estimate.cost.incremental_cash_micro_usd)],
      ] as const
    : [];

  const cf = replay?.counterfactual_estimates ?? null;
  const replayCards = replay && cf
    ? [
        {
          title: t("原路由实测", "Baseline (observed)"),
          badge: t("实测", "Observed"),
          tone: "neutral" as const,
          warn: false,
          lines: [
            `${t("首过率", "First-pass")}: ${formatBpsPercent(replay.baseline_observed.first_pass_bps)}`,
            formatQuantiles(replay.baseline_observed.delivery_time_quantiles),
            `${t("增量费用", "Incremental cash")}: ${formatMicroUsd(
              replay.baseline_observed.total_incremental_cash_micro_usd,
            )}`,
          ],
        },
        {
          title: t("一致决策实测", "Matched (observed)"),
          badge: t("实测", "Observed"),
          tone: "success" as const,
          warn: false,
          lines: [
            `${t("样本", "Matched")}: ${replay.coverage.same_choice_records} · ${formatBpsPercent(
              replay.router_matched_observed.first_pass_bps,
            )}`,
            formatQuantiles(replay.router_matched_observed.delivery_time_quantiles),
            `${t("增量费用", "Incremental cash")}: ${formatMicroUsd(
              replay.router_matched_observed.total_incremental_cash_micro_usd,
            )}`,
          ],
        },
        {
          title: t("切换任务反事实估计", "Switched (counterfactual)"),
          badge:
            cf.prior_backed_switched_count > 0 && cf.empirical_switched_first_pass_bps === null
              ? t("未标定先验", "Uncalibrated prior")
              : t("反事实估计", "Counterfactual"),
          tone: "warning" as const,
          warn: true,
          lines: [
            cf.prior_backed_switched_count > 0
              ? `${t("切换", "Switched")}: ${cf.switched_count} (${formatBpsPercent(
                  cf.counterfactual_share_bps,
                )}) · ${
                  cf.empirical_switched_first_pass_bps !== null
                    ? `${t("实证", "Empirical")} ${formatBpsPercent(cf.empirical_switched_first_pass_bps)}`
                    : t("无实证样本", "no empirical samples")
                } (${t("先验", "prior")} ${cf.prior_backed_switched_count}/${cf.switched_count}: ${formatBpsPercent(
                  cf.estimated_switched_first_pass_bps,
                )})`
              : `${t("切换", "Switched")}: ${cf.switched_count} (${formatBpsPercent(
                  cf.counterfactual_share_bps,
                )}) · ${formatBpsPercent(cf.estimated_switched_first_pass_bps)}`,
            formatQuantiles(cf.estimated_switched_delivery_quantiles),
            `${t("估现金/机会", "Est. cash / opp")}: ${formatMicroUsd(
              cf.estimated_switched_incremental_cash_micro_usd,
            )} / ${formatMicroUsd(cf.estimated_switched_opportunity_micro_usd)}`,
          ],
        },
      ]
    : [];

  return (
    <Card>
      <CardHeader
        icon={<Layers size={14} />}
        title={<span>{t("执行资源选择与解释", "Resource routing & explanation")}</span>}
        meta={
          decision ? (
            <Badge tone={decision.evidence_mode === "empirical_peer_evidence" ? "success" : "info"}>
              {decision.evidence_mode === "empirical_peer_evidence"
                ? t("同类实证排序", "Peer evidence")
                : t("冷启动回退可信评级", "Cold-start trusted grading")}
            </Badge>
          ) : null
        }
      />

      <div className="space-y-4 p-4">
        <div className="flex min-w-0 flex-wrap items-center justify-between gap-2 border-b border-surface-border pb-3">
          <FilterChips
            label={t("路由策略", "Routing policy")}
            value={policy}
            onChange={setPolicy}
            options={ROUTING_POLICIES.map((id) => ({ id, label: trKey(locale, POLICY_LABELS, id) }))}
          />
          <FilterChips
            label={t("任务难度", "Task difficulty")}
            value={difficulty}
            onChange={setDifficulty}
            itemClassName="font-mono uppercase"
            options={(["l1", "l2", "l3"] as const).map((g) => ({ id: g, label: g.toUpperCase() }))}
          />
        </div>

        {decision && (
          <div className="space-y-3">
            {selected ? (
              <div className="space-y-2 rounded-lg border border-surface-border bg-inset/50 p-3">
                <div className="flex flex-wrap items-center gap-1.5">
                  <Badge tone="success">{t("已选资源", "Selected")}</Badge>
                  <span className="font-mono text-label font-semibold text-foreground">{selected.preset_id}</span>
                  <span className="font-mono text-caption text-muted-foreground">
                    {selected.engine}/{selected.model_label}
                  </span>
                  <Badge tone="neutral">{selected.node_name}</Badge>
                  <Badge tone={gradeTone(selected.routing_grade)}>{selected.routing_grade.toUpperCase()}</Badge>
                  <Badge tone={selected.billing_mode === "subscription" ? "info" : "neutral"}>
                    {trKey(locale, BILLING_LABELS, selected.billing_mode)}
                  </Badge>
                  {quotaText && (
                    <Badge tone={selected.quota_status === "fresh" ? "success" : "warning"}>{quotaText}</Badge>
                  )}
                </div>

                <dl className="grid grid-cols-2 gap-3 text-caption sm:grid-cols-4">
                  {selectedMetrics.map(([label, val]) => (
                    <div key={label}>
                      <dt className="text-micro text-faint-foreground">{label}</dt>
                      <dd className="tnum font-semibold text-foreground">{val}</dd>
                    </div>
                  ))}
                </dl>

                {selected.reasons.length > 0 && (
                  <ul className="space-y-0.5 border-t border-surface-border pt-2 text-caption text-muted-foreground">
                    {selected.reasons.map((r, i) => (
                      <li key={i} className="break-words">• {r}</li>
                    ))}
                  </ul>
                )}
              </div>
            ) : (
              <NoticeBanner tone="warn" icon={<OctagonAlert size={15} />}>
                <p className="font-semibold text-foreground">{t("无可用候选资源", "No eligible candidate")}</p>
                {decision.zero_candidate_reason && (
                  <p className="max-w-[65ch] text-muted-foreground">{decision.zero_candidate_reason}</p>
                )}
              </NoticeBanner>
            )}

            {decision.alternatives.length > 0 && (
              <div className="space-y-1.5">
                <h4 className="text-micro font-semibold text-faint-foreground">
                  {t(
                    `备选与未采用原因（${decision.alternatives.length}）`,
                    `Alternatives & why not chosen (${decision.alternatives.length})`,
                  )}
                </h4>
                <ul className="divide-y divide-surface-border rounded-md border border-surface-border">
                  {decision.alternatives.map((alt) => (
                    <li key={alt.candidate_id} className="flex flex-col gap-1 px-3 py-2 text-caption sm:flex-row sm:flex-wrap sm:items-center sm:justify-between sm:gap-2">
                      <span className="min-w-0 break-words font-mono text-foreground">{alt.candidate_id}</span>
                      <span className="min-w-0 break-words text-muted-foreground sm:min-w-[14rem] sm:flex-1">{alt.not_chosen_reason}</span>
                      <span className="tnum shrink-0 text-micro text-faint-foreground">
                        {formatBpsPercent(alt.estimate.first_pass_bps)} · {alt.estimate.time.total_expected_secs}s ·{" "}
                        {formatMicroUsd(alt.estimate.cost.incremental_cash_micro_usd)}
                      </span>
                    </li>
                  ))}
                </ul>
              </div>
            )}

            {decision.rejected.length > 0 && (
              <FoldSection
                title={t("硬过滤排除的候选", "Hard-filtered candidates")}
                count={decision.rejected.length}
              >
                <ul className="divide-y divide-surface-border rounded-md border border-surface-border">
                  {decision.rejected.map((rej) => (
                    <li key={rej.candidate_id} className="flex flex-wrap items-center gap-2 px-3 py-1.5 text-micro">
                      <span className="font-mono text-foreground">{rej.candidate_id}</span>
                      <span className="min-w-0 break-words text-muted-foreground">{rej.summary}</span>
                    </li>
                  ))}
                </ul>
              </FoldSection>
            )}
          </div>
        )}

        {replay && replay.coverage.total_records > 0 && (
          <div className="space-y-2 border-t border-surface-border pt-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <h4 className="text-micro font-semibold text-faint-foreground">
                {t("脱敏历史回放对比", "Sanitized historical replay comparison")}
              </h4>
              <span className="tnum text-micro text-faint-foreground">
                {(() => {
                  const cov = replay.coverage;
                  const pct = formatBpsPercent(cov.coverage_bps);
                  return t(
                    `覆盖 ${cov.evaluable_records}/${cov.total_records}（${pct}）· 排除基建故障 ${cov.infra_fault_excluded}`,
                    `Coverage ${cov.evaluable_records}/${cov.total_records} (${pct}) · Infra excluded ${cov.infra_fault_excluded}`,
                  );
                })()}
              </span>
            </div>
            <div className="grid grid-cols-1 gap-2 md:grid-cols-3 [&>*]:min-w-0">
              {replayCards.map((card) => (
                <div
                  key={card.title}
                  className={
                    card.warn
                      ? "rounded-md border border-warning/40 bg-warning/5 p-2.5 text-caption"
                      : "rounded-md border border-surface-border p-2.5 text-caption"
                  }
                >
                  <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-1">
                    <span className="min-w-0 break-words font-semibold text-foreground">{card.title}</span>
                    <span className="shrink-0">
                      <Badge tone={card.tone}>{card.badge}</Badge>
                    </span>
                  </div>
                  {card.lines.map((line, i) => (
                    <p key={i} className={i === 0 ? "tnum mt-1 break-words text-micro text-muted-foreground" : "tnum break-words text-micro text-muted-foreground"}>
                      {line}
                    </p>
                  ))}
                </div>
              ))}
            </div>
          </div>
        )}
      </div>
    </Card>
  );
}
