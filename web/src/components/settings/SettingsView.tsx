import { KeyRound, Lock, ShieldCheck, SlidersHorizontal } from "lucide-react";

import type { AuthSessionInfo } from "../../api";
import type { Missions } from "../../missions";
import { handleHashLinkClick, withRouteContext } from "../../navigation";
import { PushSection } from "./PushSection";
import { missionName } from "../../ordering";
import { acceptPolicyLabel, deriveProjectPolicy } from "../../projectPolicy";
import type { PollResult } from "../../storePoll";
import { BTN_SUBTLE, Card, CardHeader, EmptyState, FOCUS_RING, LiveStatus, PageShell, cx, useLocale } from "../ui";

export function SettingsView(p: {
  missions: PollResult<Missions>;
  authSession: AuthSessionInfo | null;
  readOnly: boolean;
  onOpenDevices: () => void;
  onNavigateHash: (hash: string) => void;
}) {
  const { missions, authSession, readOnly, onOpenDevices, onNavigateHash } = p;
  const { locale, t } = useLocale();
  const missionList = missions.data?.missions ?? [];

  return (
    <PageShell
      repeatsNav={false}
      title={
        <h1 className="line-clamp-1 break-words text-label font-semibold tracking-tight text-foreground sm:text-title">
          {t("设置 · 策略与访问", "Settings · Policies & access")}
        </h1>
      }
      actions={
        <LiveStatus
          error={missions.error}
          label={readOnly ? t("只读访问", "Read-only") : t("可操控权限", "Operator access")}
        />
      }
      bodyClassName="p-4 sm:p-5"
    >
      <div className="mx-auto flex max-w-[1440px] flex-col gap-5">
        <Card>
          <CardHeader
            icon={<ShieldCheck size={14} />}
            title={t("访问权限与设备", "Access role & devices")}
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
                    ? t("只读访客（Viewer）", "Read-only viewer")
                    : t("可操控成员（Operator）", "Operator")}
                </span>
                {authSession?.principal && (
                  <span className="font-mono text-micro text-faint-foreground">
                    {authSession.principal}
                  </span>
                )}
              </div>
              <p className="text-muted-foreground">
                {readOnly
                  ? t(
                      "当前会话仅可查看项目、进度、费用与证据，所有提交与变更操作已自动隐藏。",
                      "Read-only session: inspect projects, progress, spend and evidence; all mutating actions are hidden.",
                    )
                  : t(
                      "可在项目策略下发起任务、选择投递方式、暂停或恢复任务线。",
                      "Authorized to create tasks, choose delivery mode, and pause or resume task lines.",
                    )}
              </p>
            </div>
            <button
              type="button"
              onClick={onOpenDevices}
              className={cx(BTN_SUBTLE, "h-8 gap-1.5 bg-inset px-3 text-foreground pointer-coarse:min-h-11", FOCUS_RING)}
            >
              <KeyRound size={13} aria-hidden="true" />
              {t("设备与访问", "Devices & access")}
            </button>
          </div>
        </Card>

        <PushSection readOnly={readOnly} />

        <Card>
          <CardHeader
            icon={<SlidersHorizontal size={14} />}
            title={t("项目默认策略", "Project default policies")}
            meta={
              <span className="tnum text-caption text-faint-foreground">
                {t(
                  `${missionList.length} 个项目`,
                  `${missionList.length} project${missionList.length === 1 ? "" : "s"}`,
                )}
              </span>
            }
          />
          {missionList.length === 0 ? (
            <div className="p-5">
              <EmptyState
                icon={<SlidersHorizontal size={18} />}
                title={t("暂无项目策略", "No project policies yet")}
                hint={t(
                  "创建首个项目任务后，可在此核对验收门禁、预算上限与默认常驻策略。",
                  "Once a project exists, its gate, budget ceiling and resident defaults appear here.",
                )}
              />
            </div>
          ) : (
            <ul className="divide-y divide-surface-border">
              {missionList.map((mission) => {
                const policy = deriveProjectPolicy(mission);
                const label = missionName(mission);
                const projectHash =
                  mission.id !== null
                    ? withRouteContext("#/missions", {
                        missionId: mission.id,
                        from: "#/settings/policies",
                      })
                    : "#/missions";
                return (
                  <li
                    key={mission.id ?? label}
                    className="flex flex-wrap items-center gap-x-3 gap-y-1.5 px-4 py-3 text-caption"
                  >
                    <div className="min-w-0 flex-1 basis-52">
                      <a
                        href={projectHash}
                        onClick={(e) => handleHashLinkClick(e, projectHash, onNavigateHash)}
                        className={cx(
                          "inline-flex items-center rounded-chip text-label font-semibold text-foreground hover:underline pointer-coarse:min-h-11 pointer-coarse:py-2",
                          FOCUS_RING,
                        )}
                      >
                        {label}
                      </a>
                      <p className="mt-0.5 text-micro text-muted-foreground">
                        {t("验收", "Accept")}: {acceptPolicyLabel(policy.acceptMode, locale)} ·{" "}
                        {t("预算", "Budget")}:{" "}
                        {policy.budgetMinutes !== null
                          ? t(`${policy.budgetMinutes} 分钟`, `${policy.budgetMinutes} min`)
                          : t("全局默认", "Global default")}
                        {policy.resident && ` · ${t("常驻", "Resident")}: ${policy.resident}`}
                      </p>
                    </div>
                    {policy.gate && (
                      <span title={policy.gate} className="max-w-xs truncate rounded-chip bg-inset px-2 py-0.5 font-mono text-micro text-muted-foreground">
                        {policy.gate}
                      </span>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </Card>
      </div>
    </PageShell>
  );
}
