import { ArrowRight, CircleDollarSign, Cpu, Gauge, KeyRound, Layers, Lock, ShieldCheck, SlidersHorizontal } from "lucide-react";

import type { AuthSessionInfo } from "../../api";
import { presetEngineModelLabel, type GradingCatalog } from "../../grading";
import { fetchGrading, peekGrading } from "../../gradingApi";
import type { Missions } from "../../missions";
import { handleHashLinkClick, withRouteContext, type SettingsTab } from "../../navigation";
import { missionName } from "../../ordering";
import { acceptPolicyLabel, deriveProjectPolicy } from "../../projectPolicy";
import { useStorePoll, type PollResult } from "../../storePoll";
import { Card, CardHeader, EmptyState, FOCUS_RING, LiveStatus, PageHeader, cx, tr, useLocale } from "../ui";

/** Settings entry (`#/settings`, `#/settings/subscriptions`, `#/settings/policies`):
 * unifies Subscriptions (wired to live provider/preset catalog until #732's
 * binding backend merges), Project Policies & Access (backed by real missions
 * and auth/device state), and direct navigation to Cost, Hardware, Grading,
 * and Scorecard. */
export function SettingsView({
  tab,
  missions,
  authSession,
  readOnly,
  onOpenDevices,
  onNavigateHash,
}: {
  tab: SettingsTab;
  missions: PollResult<Missions>;
  authSession: AuthSessionInfo | null;
  readOnly: boolean;
  onOpenDevices: () => void;
  onNavigateHash: (hash: string) => void;
}) {
  const { locale } = useLocale();
  // Reuse the shared `"grading"` poll key (same as GradingView: zero duplicate polling).
  const grading = useStorePoll<GradingCatalog>("grading", fetchGrading, 15_000, {
    initial: peekGrading,
    enabled: tab === "subscriptions",
  });

  const presets = grading.data?.presets ?? [];
  const routableCount = presets.filter((preset) => preset.routing_grade !== null).length;
  const missionList = missions.data?.missions ?? [];

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        repeatsNav
        title={
          <h1 className="truncate text-body font-semibold text-foreground">
            {tab === "subscriptions"
              ? tr(locale, "设置 · 订阅与模型渠道", "Settings · Subscriptions & channels")
              : tr(locale, "设置 · 策略与访问", "Settings · Policies & access")}
          </h1>
        }
      >
        <LiveStatus
          error={tab === "subscriptions" ? grading.error : missions.error}
          label={
            readOnly
              ? tr(locale, "只读访问", "Read-only")
              : tr(locale, "可操控权限", "Operator access")
          }
        />
      </PageHeader>

      <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-6">
        <div className="mx-auto flex max-w-[1280px] flex-col gap-5">
          {tab === "subscriptions" ? (
            <>
              <Card>
                <CardHeader
                  icon={<KeyRound size={14} />}
                  title={tr(locale, "已接入模型渠道与预设", "Connected model channels & presets")}
                  meta={
                    grading.data && (
                      <span className="tnum text-caption text-faint-foreground">
                        {tr(locale, `${routableCount}/${presets.length} 个可路由`, `${routableCount}/${presets.length} routable`)}
                      </span>
                    )
                  }
                />
                {grading.error && !grading.data ? (
                  <div className="space-y-2 px-4 py-4 text-caption">
                    <p className="text-destructive">
                      {tr(locale, `无法读取模型与渠道目录：${grading.error}`, `Could not load channel catalog: ${grading.error}`)}
                    </p>
                    <a href="#/fleet" onClick={(event) => handleHashLinkClick(event, "#/fleet", onNavigateHash)} className={cx("inline-flex items-center gap-1 rounded-chip text-info hover:underline", FOCUS_RING)}>
                      {tr(locale, "前往首页检查连接", "Check connection on Home")}
                      <ArrowRight size={12} aria-hidden="true" />
                    </a>
                  </div>
                ) : !grading.data ? (
                  <p className="px-4 py-4 text-caption text-faint-foreground">
                    {tr(locale, "正在读取渠道目录…", "Loading model channel catalog…")}
                  </p>
                ) : presets.length === 0 ? (
                  <div className="p-5">
                    <EmptyState
                      icon={<KeyRound size={18} />}
                      title={tr(locale, "暂无已注册的模型预设", "No model presets registered yet")}
                      hint={tr(locale, "在控制面配置模型与订阅后，可在此查看状态与可路由等级。", "Configure models and subscriptions on the control plane to inspect routing status here.")}
                    />
                  </div>
                ) : (
                  <ul className="divide-y divide-surface-border">
                    {presets.map((preset) => (
                      <li key={preset.preset_id} className="flex flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2.5 text-caption">
                        <span className="font-medium text-foreground">{preset.preset_id}</span>
                        <span className="font-mono text-micro text-muted-foreground">
                          {presetEngineModelLabel(preset)}
                        </span>
                        <span
                          className={cx(
                            "ml-auto rounded-chip px-2 py-0.5 text-micro font-medium",
                            preset.routing_grade !== null
                              ? "bg-ok-tint text-success"
                              : "bg-muted text-muted-foreground",
                          )}
                        >
                          {preset.routing_grade !== null
                            ? tr(locale, `可路由 · ${preset.routing_grade.toUpperCase()}`, `Routable · ${preset.routing_grade.toUpperCase()}`)
                            : tr(locale, "未路由", "Not routable")}
                        </span>
                      </li>
                    ))}
                  </ul>
                )}
                <div className="flex flex-wrap items-center gap-3 border-t border-surface-border px-4 py-2.5 text-caption text-muted-foreground">
                  <span className="min-w-0 flex-1">
                    {tr(
                      locale,
                      "Web 订阅接入、验证与共享额度池管理将在订阅中心后端合入后直接在此页提供。",
                      "Web subscription onboarding, verification and shared quota pool controls appear here once the subscription center backend lands.",
                    )}
                  </span>
                  <a
                    href="#/grading"
                    onClick={(event) => handleHashLinkClick(event, "#/grading", onNavigateHash)}
                    className={cx("inline-flex shrink-0 items-center gap-1 rounded-chip font-medium text-foreground hover:underline", FOCUS_RING)}
                  >
                    {tr(locale, "查看完整评级与回放", "Open full Grading")}
                    <ArrowRight size={12} aria-hidden="true" />
                  </a>
                </div>
              </Card>
            </>
          ) : (
            <>
              <Card>
                <CardHeader
                  icon={<ShieldCheck size={14} />}
                  title={tr(locale, "访问权限与设备", "Access role & devices")}
                />
                <div className="flex flex-wrap items-center justify-between gap-3 px-4 py-3 text-caption">
                  <div className="space-y-0.5">
                    <div className="flex items-center gap-2">
                      {readOnly ? (
                        <Lock size={14} className="text-warning" aria-hidden="true" />
                      ) : (
                        <ShieldCheck size={14} className="text-success" aria-hidden="true" />
                      )}
                      <span className="text-label font-semibold text-foreground">
                        {readOnly
                          ? tr(locale, "只读访客（Viewer）", "Read-only viewer")
                          : tr(locale, "可操控成员（Operator）", "Operator")}
                      </span>
                      {authSession?.principal && (
                        <span className="font-mono text-micro text-faint-foreground">{authSession.principal}</span>
                      )}
                    </div>
                    <p className="text-muted-foreground">
                      {readOnly
                        ? tr(
                            locale,
                            "当前会话仅可查看项目、进度、费用与证据，所有提交与变更操作已自动隐藏。",
                            "Read-only session: inspect projects, progress, spend and evidence; all mutating actions are hidden.",
                          )
                        : tr(
                            locale,
                            "可在项目策略上限内发起任务、调整单次对话策略、暂停或恢复任务线。",
                            "Authorized to create tasks, override per-chat policy within project ceilings, and pause or resume task lines.",
                          )}
                    </p>
                  </div>
                  <button
                    type="button"
                    onClick={onOpenDevices}
                    className={cx(
                      "inline-flex h-8 shrink-0 items-center gap-1.5 rounded-control bg-inset px-3 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover pointer-coarse:h-10",
                      FOCUS_RING,
                    )}
                  >
                    <KeyRound size={13} aria-hidden="true" />
                    {tr(locale, "设备与访问", "Devices & access")}
                  </button>
                </div>
              </Card>

              <Card>
                <CardHeader
                  icon={<SlidersHorizontal size={14} />}
                  title={tr(locale, "项目默认策略", "Project default policies")}
                  meta={
                    <span className="tnum text-caption text-faint-foreground">
                      {tr(locale, `${missionList.length} 个项目`, `${missionList.length} project${missionList.length === 1 ? "" : "s"}`)}
                    </span>
                  }
                />
                {missionList.length === 0 ? (
                  <div className="p-5">
                    <EmptyState
                      icon={<SlidersHorizontal size={18} />}
                      title={tr(locale, "暂无项目策略", "No project policies yet")}
                      hint={tr(locale, "创建首个项目任务后，可在此核对验收门禁、预算上限与默认常驻策略。", "Once a project exists, its gate, budget ceiling and resident defaults appear here.")}
                    />
                  </div>
                ) : (
                  <ul className="divide-y divide-surface-border">
                    {missionList.map((mission) => {
                      const policy = deriveProjectPolicy(mission);
                      const label = missionName(mission);
                      const projectHash =
                        mission.id !== null
                          ? withRouteContext("#/missions", { missionId: mission.id, from: "#/settings/policies" })
                          : "#/missions";
                      return (
                        <li key={mission.id ?? label} className="flex flex-wrap items-center gap-x-3 gap-y-1.5 px-4 py-3 text-caption">
                          <div className="min-w-0 flex-1 basis-52">
                            <a
                              href={projectHash}
                              onClick={(event) => handleHashLinkClick(event, projectHash, onNavigateHash)}
                              className={cx("rounded-chip text-label font-semibold text-foreground hover:underline", FOCUS_RING)}
                            >
                              {label}
                            </a>
                            <p className="mt-0.5 text-micro text-muted-foreground">
                              {tr(locale, "验收", "Accept")}: {acceptPolicyLabel(policy.acceptMode, locale)}
                              {" · "}
                              {tr(locale, "预算", "Budget")}:{" "}
                              {policy.budgetMinutes !== null
                                ? tr(locale, `${policy.budgetMinutes} 分钟`, `${policy.budgetMinutes} min`)
                                : tr(locale, "全局默认", "Global default")}
                              {policy.resident && ` · ${tr(locale, "常驻", "Resident")}: ${policy.resident}`}
                            </p>
                          </div>
                          {policy.gate && (
                            <span className="max-w-xs truncate rounded-chip bg-inset px-2 py-0.5 font-mono text-micro text-muted-foreground">
                              {policy.gate}
                            </span>
                          )}
                        </li>
                      );
                    })}
                  </ul>
                )}
              </Card>
            </>
          )}

          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 lg:grid-cols-4">
            {[
              {
                href: "#/cost",
                icon: <CircleDollarSign size={14} />,
                title: tr(locale, "费用", "Cost"),
                hint: tr(locale, "模型支出、预算进度与明细", "Model spend, budgets and breakdown"),
              },
              {
                href: "#/hardware",
                icon: <Cpu size={14} />,
                title: tr(locale, "硬件监控", "Hardware"),
                hint: tr(locale, "节点规格、CPU/内存与算力池", "Node specs, CPU/Memory and capacity"),
              },
              {
                href: "#/grading",
                icon: <Layers size={14} />,
                title: tr(locale, "评级", "Grading"),
                hint: tr(locale, "难度分层与预设路由回放", "Difficulty tiers and routing replay"),
              },
              {
                href: "#/scorecard",
                icon: <Gauge size={14} />,
                title: tr(locale, "评分卡", "Scorecard"),
                hint: tr(locale, "工程质量趋势与自治指标", "Engineering trends and autonomy metrics"),
              },
            ].map((item) => (
              <a
                key={item.href}
                href={item.href}
                onClick={(event) => handleHashLinkClick(event, item.href, onNavigateHash)}
                className={cx(
                  "flex flex-col gap-1 rounded-card border border-surface-border bg-surface p-3.5 shadow-card transition-colors hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <div className="flex items-center gap-1.5 text-label font-semibold text-foreground">
                  <span className="text-muted-foreground">{item.icon}</span>
                  <span>{item.title}</span>
                  <ArrowRight size={12} className="ml-auto text-faint-foreground" aria-hidden="true" />
                </div>
                <p className="text-micro text-muted-foreground">{item.hint}</p>
              </a>
            ))}
          </div>
        </div>
      </div>
    </main>
  );
}
