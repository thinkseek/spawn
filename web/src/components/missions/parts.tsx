import { ArrowUpRight } from "lucide-react";

import type { TaskGradingView } from "../../missions";
import { DetailFact } from "../timeaxis/TimeAxis";
import { cx, useLocale } from "../ui";
import { Badge } from "../ui/badge";

export function AgentLink(p: { sessionId: string | null; agentId: string | null }) {
  const label = p.agentId ?? p.sessionId;
  if (!label) return null;
  if (!p.sessionId) {
    return <span className="truncate font-mono text-caption text-muted-foreground">{label}</span>;
  }
  return (
    <a
      href={`#/fleet/${encodeURIComponent(p.sessionId)}`}
      title={`Open ${p.sessionId} in the fleet view`}
      className="inline-flex min-w-0 items-center gap-0.5 truncate font-mono text-caption text-info hover:underline"
    >
      {label}
      <ArrowUpRight size={12} className="shrink-0" />
    </a>
  );
}

export function TaskGradingDetails({ grading }: { grading: TaskGradingView }) {
  const { t } = useLocale();
  const initialDifficulty = grading.difficultyLabel ?? grading.routedDifficultyLabel;
  return (
    <>
      {(initialDifficulty || grading.routedDifficultyLabel) && (
        <DetailFact label={t("难度", "Difficulty")}>
          <span className="inline-flex flex-wrap items-center gap-1.5">
            {initialDifficulty && <Badge tone={grading.initialDifficultyTone}>{initialDifficulty}</Badge>}
            {grading.steppedUp && grading.routedDifficultyLabel ? (
              <>
                <span className="text-faint-foreground">→</span>
                <Badge tone="warning">{grading.routedDifficultyLabel}</Badge>
                <span className="text-caption text-warning">{t("已升级", "stepped up")}</span>
              </>
            ) : (
              grading.routedDifficultyLabel && (
                <span className="text-caption text-muted-foreground">
                  {t("路由", "routed")} {grading.routedDifficultyLabel}
                </span>
              )
            )}
          </span>
        </DetailFact>
      )}
      {grading.tierRole && (
        <DetailFact label={t("层级角色", "Tier role")}>
          <span className="font-mono text-caption">{grading.tierRole}</span>
        </DetailFact>
      )}
      {(grading.presetId || grading.engineModelLabel || grading.executionProfile || grading.presetLabel) && (
        <DetailFact label={grading.presetId ? t("预设", "Preset") : t("模型", "Model")}>
          {grading.presetId && <span className="font-mono text-caption">{grading.presetId}</span>}
          {grading.executionProfile && (
            <span className={cx("text-caption text-muted-foreground", grading.presetId && "ml-1.5")}>
              ({grading.executionProfile})
            </span>
          )}
          {grading.engineModelLabel && (
            <span
              className={cx(
                "font-mono text-caption text-foreground",
                (grading.presetId || grading.executionProfile) && "ml-1.5",
              )}
            >
              {grading.engineModelLabel}
            </span>
          )}
          {grading.modelDrift && (
            <Badge
              tone="warning"
              className="ml-1.5"
              title={t("启动模型与实际服务模型不同", "launch model differs from the served model")}
            >
              {t("模型漂移", "model drift")}
            </Badge>
          )}
          {grading.presetLabel && (
            <span className="ml-1.5 text-caption text-faint-foreground">
              {t("预设标签", "preset label")} <span className="font-mono">{grading.presetLabel}</span>
            </span>
          )}
        </DetailFact>
      )}
      {grading.presetTrajectory && (
        <DetailFact label={t("改路由", "Reroute")}>
          <Badge tone="warning" title={grading.presetTitle}>
            <span className="font-mono">{grading.presetTrajectory}</span>
          </Badge>
        </DetailFact>
      )}
      <DetailFact label={t("质量退回", "Quality rejections")}>
        <span className="inline-flex flex-wrap items-center gap-1.5">
          {grading.qualityRejections > 0 ? (
            <Badge tone="warning" title={grading.reworkTitle}>
              {grading.qualityRejections}
            </Badge>
          ) : (
            <span className="font-mono text-caption text-muted-foreground">0</span>
          )}
          {grading.reworkNote && (
            <span
              className={cx(
                "text-caption",
                grading.steppedUp || grading.rerouted ? "text-warning" : "text-muted-foreground",
              )}
            >
              {grading.reworkNote}
            </span>
          )}
        </span>
      </DetailFact>
    </>
  );
}
