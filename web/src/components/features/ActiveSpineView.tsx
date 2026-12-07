import { ArrowLeft, ArrowRight, ArrowUpRight, Crosshair, GitBranch, RotateCcw, ShieldAlert, ShieldCheck } from "lucide-react";
import { useMemo } from "react";

import type { Feature, FeatureLocale, FeatureMission } from "../../features";
import { TRUTH_INFO, featureSummary, featureTitle, featureTruthDetail, featureTruthLabel, objectiveName } from "../../features";
import type { ActiveSpineModel, ActiveSpineNode, SpineDependencyNode, SpineWorkSignal } from "../../featuresGraph";
import { spineLinkText, spineWorkSignalText } from "../../featuresGraph";
import { Card, FOCUS_RING, cx, tr, useLocale } from "../ui";

export interface ActiveSpineViewProps {
  mission: FeatureMission;
  model: ActiveSpineModel;
  selectedNodeId: string | null;
  onSelectFeature: (featureId: string) => void;
  onResetFocus: () => void;
  onOpenSession: (sessionId: string) => void;
}

function signalTone(signal: SpineWorkSignal): string {
  switch (signal.kind) {
    case "blocked":
      return "bg-fail-tint text-destructive";
    case "active_owner":
    case "active_tasks":
      return "bg-info-tint text-info";
    case "unowned":
      return "bg-wait-tint text-warning";
    case "recent_owner":
    case "idle":
      return "bg-muted text-muted-foreground";
  }
}

/** Three columns read left to right: what the work in flight needs first,
 * the work itself (or the capability picked), and what it unlocks. */
export function ActiveSpineView({
  mission,
  model,
  selectedNodeId,
  onSelectFeature,
  onResetFocus,
  onOpenSession,
}: ActiveSpineViewProps) {
  const { locale } = useLocale();
  const featuresById = useMemo(
    () => new Map(mission.features.map((feature) => [feature.id, feature])),
    [mission.features],
  );
  const focused = model.kind === "focused" ? (model.spine[0]?.feature ?? null) : null;

  return (
    <div className="flex flex-col gap-3 xl:min-h-0 xl:min-w-0 xl:flex-1">
      {focused && (
        <Card className="shrink-0 px-3 py-1.5">
          <div data-spine-focus-bar="true" className="flex min-w-0 items-center gap-2">
          <Crosshair size={13} aria-hidden="true" className="shrink-0 text-info" />
          <p className="min-w-0 flex-1 truncate text-caption text-foreground">
            <span className="text-muted-foreground">{tr(locale, "已聚焦：", "Focused: ")}</span>
            <span className="font-medium">{featureTitle(focused, locale)}</span>
          </p>
          <button
            type="button"
            onClick={onResetFocus}
            className={cx(
              "inline-flex shrink-0 items-center gap-1 rounded-chip bg-info-tint px-2 py-0.5 text-caption font-medium text-info hover:bg-surface-hover",
              FOCUS_RING,
            )}
          >
            <RotateCcw size={11} aria-hidden="true" />
            {tr(locale, "重置聚焦", "Reset focus")}
          </button>
          </div>
        </Card>
      )}

      <div className="grid grid-cols-1 gap-3 xl:min-h-0 xl:flex-1 xl:grid-cols-3 xl:grid-rows-[minmax(0,1fr)]">
        <ColumnShell
          icon={<ArrowLeft size={14} className="text-info" />}
          title={tr(locale, "前置依赖", "Prerequisites")}
          hint={tr(locale, "需先具备的能力", "What must exist first")}
          count={model.upstream.length}
          emptyMessage={tr(locale, "没有前置依赖。", "No prerequisites.")}
          highlighted={false}
        >
          {model.upstream.map((item) => (
            <DependencyCard
              key={item.feature.id}
              missionId={mission.id}
              item={item}
              featuresById={featuresById}
              locale={locale}
              selected={selectedNodeId === item.feature.id}
              onSelect={() => onSelectFeature(item.feature.id)}
              onOpenSession={onOpenSession}
            />
          ))}
        </ColumnShell>

        <ColumnShell
          icon={<GitBranch size={14} className="text-info" />}
          title={focused ? tr(locale, "聚焦", "Focus") : tr(locale, "当前推进", "Active")}
          hint={
            focused
              ? tr(locale, "你选中的能力", "The capability you picked")
              : tr(locale, "尚未上线、正在推进的能力", "Not live yet and in flight")
          }
          count={model.spine.length}
          emptyMessage={
            model.kind === "empty"
              ? tr(locale, "该任务还没有定义能力。", "This mission defines no capabilities yet.")
              : tr(locale, "没有正在推进的能力。", "Nothing in flight.")
          }
          highlighted
        >
          {model.spine.map((item) => (
            <SpineCard
              key={item.feature.id}
              missionId={mission.id}
              item={item}
              locale={locale}
              selected={selectedNodeId === item.feature.id}
              onSelect={() => onSelectFeature(item.feature.id)}
              onOpenSession={onOpenSession}
            />
          ))}
        </ColumnShell>

        <ColumnShell
          icon={<ArrowRight size={14} className="text-success" />}
          title={tr(locale, "解锁后继", "Unlocks")}
          hint={tr(locale, "完成后可推进的能力", "What it unlocks when done")}
          count={model.downstream.length}
          emptyMessage={tr(locale, "没有等待它的后继能力。", "Nothing waits on it.")}
          highlighted={false}
        >
          {model.downstream.map((item) => (
            <DependencyCard
              key={item.feature.id}
              missionId={mission.id}
              item={item}
              featuresById={featuresById}
              locale={locale}
              selected={selectedNodeId === item.feature.id}
              onSelect={() => onSelectFeature(item.feature.id)}
              onOpenSession={onOpenSession}
            />
          ))}
        </ColumnShell>
      </div>
    </div>
  );
}

function ColumnShell({
  icon,
  title,
  hint,
  count,
  emptyMessage,
  highlighted,
  children,
}: {
  icon: React.ReactNode;
  title: string;
  hint: string;
  count: number;
  emptyMessage: string;
  highlighted: boolean;
  children: React.ReactNode;
}) {
  return (
    <section
      aria-label={title}
      className={cx(
        "flex min-h-[240px] min-w-0 flex-col rounded-card bg-surface shadow-card xl:min-h-0 xl:overflow-hidden",
        highlighted ? "border-2 border-info/40" : "border border-surface-border",
      )}
    >
      <header
        title={hint}
        className={cx(
          "flex shrink-0 items-center gap-2 border-b border-surface-border px-3.5 py-2.5",
          highlighted ? "bg-surface-selected" : "bg-surface",
        )}
      >
        {icon}
        <h2 className="min-w-0 truncate text-label font-semibold text-foreground">{title}</h2>
        <span
          className={cx(
            "tnum ml-auto shrink-0 rounded-chip px-1.5 py-px text-micro font-medium",
            highlighted ? "bg-info-tint text-info" : "bg-muted text-muted-foreground",
          )}
        >
          {count}
        </span>
      </header>
      <div className="flex flex-col gap-2 p-2.5 xl:min-h-0 xl:flex-1 xl:overflow-y-auto">
        {count === 0 ? (
          <p className="rounded-control border border-dashed border-surface-border px-3 py-5 text-center text-caption text-faint-foreground">
            {emptyMessage}
          </p>
        ) : (
          children
        )}
      </div>
    </section>
  );
}

function StateBadge({ feature, locale }: { feature: Feature; locale: FeatureLocale }) {
  const truth = feature.single_truth;
  const info = TRUTH_INFO[truth.kind];
  return (
    <span
      data-single-truth={truth.kind}
      title={featureTruthDetail(truth, locale)}
      className={cx(
        "inline-flex shrink-0 items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium ring-1 ring-inset",
        info.badge,
      )}
    >
      {truth.kind === "unverified_live_drift" ? (
        <ShieldAlert size={10} aria-hidden="true" />
      ) : truth.kind === "verified" || truth.kind === "live" ? (
        <ShieldCheck size={10} aria-hidden="true" />
      ) : (
        <span className={cx("size-1.5 rounded-full", info.dot)} />
      )}
      {featureTruthLabel(truth.kind, locale)}
    </span>
  );
}

function CardTitle({
  feature,
  locale,
  weight,
}: {
  feature: Feature;
  locale: FeatureLocale;
  weight: "font-semibold" | "font-medium";
}) {
  const title = featureTitle(feature, locale);
  const summary = featureSummary(feature, locale);
  return (
    <div className="flex w-full min-w-0 flex-col gap-0.5">
      <h3
        className={cx("text-body leading-snug text-foreground", weight)}
        title={title === feature.title ? undefined : feature.title}
      >
        {title}
      </h3>
      {summary && (
        <p className="line-clamp-2 w-full text-caption text-muted-foreground">{summary}</p>
      )}
    </div>
  );
}

/** What is happening on a card's capability; nothing when it is idle. */
function WorkSignal({ signal, locale }: { signal: SpineWorkSignal; locale: FeatureLocale }) {
  if (signal.kind === "idle") return null;
  return (
    <span className={cx("max-w-full truncate rounded-chip px-1.5 py-px text-micro", signalTone(signal))}>
      {spineWorkSignalText(signal, locale)}
    </span>
  );
}

function SessionButton({
  sessionId,
  locale,
  onOpenSession,
}: {
  sessionId: string;
  locale: FeatureLocale;
  onOpenSession: (sessionId: string) => void;
}) {
  return (
    <button
      type="button"
      onClick={() => onOpenSession(sessionId)}
      className={cx(
        "inline-flex shrink-0 items-center gap-0.5 rounded-chip bg-surface-selected px-1.5 py-px text-micro text-info hover:underline",
        FOCUS_RING,
      )}
    >
      {tr(locale, "会话", "Session")} <ArrowUpRight size={10} aria-hidden="true" />
    </button>
  );
}

function SpineCard({
  missionId,
  item,
  locale,
  selected,
  onSelect,
  onOpenSession,
}: {
  missionId: number;
  item: ActiveSpineNode;
  locale: FeatureLocale;
  selected: boolean;
  onSelect: () => void;
  onOpenSession: (sessionId: string) => void;
}) {
  const { feature } = item;
  return (
    <article
      className={cx(
        "flex w-full flex-col gap-2 rounded-control border p-3 transition-colors",
        selected ? "border-info bg-surface-selected" : "border-surface-border bg-surface",
      )}
    >
      <button
        type="button"
        onClick={onSelect}
        aria-pressed={selected}
        className={cx(
          "flex w-full flex-col gap-1.5 rounded-control text-left transition-colors hover:bg-surface-hover",
          FOCUS_RING,
        )}
      >
        <div className="flex w-full flex-wrap items-center gap-1.5">
          <StateBadge feature={feature} locale={locale} />
          {feature.objectives.length > 0 && (
            <span className="tnum ml-auto font-mono text-micro text-faint-foreground">
              {objectiveName(missionId, feature.objectives[0])}
            </span>
          )}
        </div>
        <CardTitle feature={feature} locale={locale} weight="font-semibold" />
      </button>
      {(item.workSignal.kind !== "idle" || item.sessionId) && (
        <div className="flex flex-wrap items-center gap-1.5">
          <WorkSignal signal={item.workSignal} locale={locale} />
          {item.sessionId && (
            <span className="ml-auto">
              <SessionButton sessionId={item.sessionId} locale={locale} onOpenSession={onOpenSession} />
            </span>
          )}
        </div>
      )}
    </article>
  );
}

function DependencyCard({
  missionId,
  item,
  featuresById,
  locale,
  selected,
  onSelect,
  onOpenSession,
}: {
  missionId: number;
  item: SpineDependencyNode;
  featuresById: ReadonlyMap<string, Feature>;
  locale: FeatureLocale;
  selected: boolean;
  onSelect: () => void;
  onOpenSession: (sessionId: string) => void;
}) {
  const { feature } = item;
  return (
    <article
      className={cx(
        "flex w-full flex-col gap-2 rounded-control border p-2.5 transition-colors",
        selected ? "border-info bg-surface-selected" : "border-surface-border bg-surface",
      )}
    >
      <button
        type="button"
        onClick={onSelect}
        aria-pressed={selected}
        className={cx(
          "flex w-full flex-col gap-1.5 rounded-control text-left transition-colors hover:bg-surface-hover",
          FOCUS_RING,
        )}
      >
        <div className="flex w-full flex-wrap items-center gap-1.5">
          <StateBadge feature={feature} locale={locale} />
          {item.proximity !== "direct" && item.depth >= 2 && (
            <span className="tnum rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground">
              {tr(locale, `间接 ${item.depth} 跳`, `${item.depth} hops`)}
            </span>
          )}
          {feature.objectives.length > 0 && (
            <span className="tnum ml-auto font-mono text-micro text-faint-foreground">
              {objectiveName(missionId, feature.objectives[0])}
            </span>
          )}
        </div>

        <CardTitle feature={feature} locale={locale} weight="font-medium" />

        {item.links.length > 0 && (
          <div className="flex w-full min-w-0 flex-wrap gap-1">
            {item.links.slice(0, 3).map((link) => {
              const words = spineLinkText(link, featuresById, locale);
              return (
                <span
                  key={`${link.viaFeatureId}:${link.edgeKind}`}
                  title={words.title}
                  data-spine-link="true"
                  className="max-w-full truncate rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground"
                >
                  <span className="font-medium text-foreground">{words.relation}</span>
                  {" · "}
                  {words.target}
                </span>
              );
            })}
          </div>
        )}
      </button>

      {(item.workSignal.kind !== "idle" || item.sessionId) && (
        <div className="flex flex-wrap items-center gap-1.5">
          <WorkSignal signal={item.workSignal} locale={locale} />
          {item.sessionId && (
            <span className="ml-auto">
              <SessionButton sessionId={item.sessionId} locale={locale} onOpenSession={onOpenSession} />
            </span>
          )}
        </div>
      )}
    </article>
  );
}
