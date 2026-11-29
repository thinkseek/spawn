import {
  ArrowLeft,
  ArrowRight,
  ArrowUpRight,
  ChevronRight,
  GitBranch,
  Network,
  OctagonAlert,
  RotateCcw,
} from "lucide-react";
import { useMemo } from "react";

import type { Feature, FeatureLocale, FeatureMission } from "../../features";
import {
  STATE_INFO,
  featureSummary,
  featureTitle,
  objectiveName,
  stateLabel,
} from "../../features";
import type {
  ActiveSpineModel,
  ActiveSpineNode,
  SpineDependencyNode,
  SpineWorkSignal,
} from "../../featuresGraph";
import { spineLinkText, spineWorkSignalText } from "../../featuresGraph";
import { Card, FOCUS_RING, cx, tr, useLocale } from "../ui";

export interface ActiveSpineViewProps {
  mission: FeatureMission;
  model: ActiveSpineModel;
  selectedNodeId: string | null;
  onSelectFeature: (featureId: string) => void;
  onResetFocus: () => void;
  onOpenSession: (sessionId: string) => void;
  onInspectInMindMap: (featureId: string) => void;
}

function modeMeta(
  kind: ActiveSpineModel["kind"],
  locale: FeatureLocale,
): { label: string; badgeClass: string; subtitle: string } {
  switch (kind) {
    case "empty":
      return {
        label: tr(locale, "暂无能力", "Empty"),
        badgeClass: "bg-muted text-muted-foreground",
        subtitle: tr(locale, "该任务尚未定义任何能力。", "No capabilities defined in this mission."),
      };
    case "focused":
      return {
        label: tr(locale, "聚焦视图", "Focused"),
        badgeClass: "bg-info-tint text-info",
        subtitle: tr(
          locale,
          "围绕你选中的能力，展示它需要的前置与它解锁的下游。",
          "Centered on the capability you picked: what it needs and what it unlocks.",
        ),
      };
    case "active_work":
      return {
        label: tr(locale, "活跃主心骨", "Active spine"),
        badgeClass: "bg-info-tint text-info",
        subtitle: tr(
          locale,
          "尚未上线、正在推进的核心能力，按紧急度与影响面排序。",
          "Capabilities not live yet and in flight, ordered by urgency and fan-out.",
        ),
      };
    case "all_live":
      return {
        label: tr(locale, "全部已上线", "All live"),
        badgeClass: "bg-ok-tint text-success",
        subtitle: tr(
          locale,
          "本任务的能力已全部上线；点击任意卡片追踪它的依赖。",
          "Every capability is live; click any card to trace its dependencies.",
        ),
      };
  }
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

function roleLabel(role: ActiveSpineNode["role"], locale: FeatureLocale): string {
  switch (role) {
    case "focused":
      return tr(locale, "聚焦", "focused");
    case "in_flight":
      return tr(locale, "推进中", "in flight");
    case "live_reference":
      return tr(locale, "已上线", "live");
    case "non_live":
      return tr(locale, "待推进", "planned");
  }
}

/** Tri-column Active-Spine workspace: Upstream prerequisites (left) ->
 * Highlighted Active Spine (center) -> Downstream unlocked (right). */
export function ActiveSpineView({
  mission,
  model,
  selectedNodeId,
  onSelectFeature,
  onResetFocus,
  onOpenSession,
  onInspectInMindMap,
}: ActiveSpineViewProps) {
  const { locale } = useLocale();
  const meta = modeMeta(model.kind, locale);
  const featuresById = useMemo(
    () => new Map(mission.features.map((feature) => [feature.id, feature])),
    [mission.features],
  );

  return (
    <div className="flex flex-col gap-3 xl:min-h-0 xl:min-w-0 xl:flex-1">
      <Card className="shrink-0 border border-surface-border px-3.5 py-2.5">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
          <div className="flex min-w-0 flex-1 basis-full flex-wrap items-center gap-x-2 gap-y-1 sm:basis-[320px]">
            <GitBranch size={14} className="shrink-0 text-info" />
            <span
              className={cx(
                "shrink-0 rounded-chip px-2 py-px text-caption font-semibold",
                meta.badgeClass,
              )}
            >
              {meta.label}
            </span>
            <p className="min-w-0 flex-1 basis-[240px] text-caption text-muted-foreground">
              {meta.subtitle}
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-2 text-micro">
            <span className="tnum rounded-chip bg-muted px-2 py-px text-muted-foreground">
              {tr(
                locale,
                `上游 ${model.summary.upstreamCount} · 主心骨 ${model.summary.spineCount} · 下游 ${model.summary.downstreamCount}`,
                `${model.summary.upstreamCount} upstream · ${model.summary.spineCount} spine · ${model.summary.downstreamCount} downstream`,
              )}
            </span>
            {model.summary.cycleGuardedEdges > 0 && (
              <span
                title={tr(
                  locale,
                  "遍历时剪除了循环回边，可达依赖保持完整",
                  "Graph traversal pruned cyclic back-edges while preserving reachable dependencies",
                )}
                className="tnum inline-flex items-center gap-1 rounded-chip bg-wait-tint px-2 py-px text-warning"
              >
                <OctagonAlert size={11} />
                {tr(
                  locale,
                  `已拦截 ${model.summary.cycleGuardedEdges} 条循环`,
                  `${model.summary.cycleGuardedEdges} cycle guarded`,
                )}
              </span>
            )}
            {model.kind === "focused" && (
              <button
                type="button"
                onClick={onResetFocus}
                className={cx(
                  "inline-flex items-center gap-1 rounded-chip bg-info-tint px-2 py-0.5 text-caption font-medium text-info hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <RotateCcw size={11} />
                {tr(locale, "返回全局主心骨", "Back to the global spine")}
              </button>
            )}
          </div>
        </div>
        <ReadingGuide locale={locale} />
      </Card>

      <div className="grid grid-cols-1 gap-3 xl:min-h-0 xl:flex-1 xl:grid-cols-3 xl:grid-rows-[minmax(0,1fr)]">
        {/* Left Column: Upstream */}
        <ColumnShell
          ariaLabel={tr(locale, "上游前置依赖", "Upstream prerequisites")}
          icon={<ArrowLeft size={14} className="text-info" />}
          step="①"
          title={tr(locale, "上游前置依赖", "Upstream prerequisites")}
          count={model.upstream.length}
          meta={tr(
            locale,
            `直接 ${model.summary.directUpstreamCount}`,
            `${model.summary.directUpstreamCount} direct`,
          )}
          emptyMessage={tr(
            locale,
            "主心骨没有需要先具备的前置能力。",
            "The spine has no upstream prerequisites.",
          )}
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

        {/* Center Column: Active Spine */}
        <ColumnShell
          ariaLabel={tr(locale, "核心主心骨", "Active spine")}
          icon={<GitBranch size={14} className="text-info" />}
          step="②"
          title={tr(locale, "核心主心骨", "Active spine")}
          count={model.spine.length}
          meta={tr(
            locale,
            `已上线 ${model.summary.liveCount}/${model.summary.totalFeatures}`,
            `${model.summary.liveCount}/${model.summary.totalFeatures} live`,
          )}
          emptyMessage={tr(
            locale,
            "当前任务没有正在推进的主心骨能力。",
            "No active spine capabilities in this mission.",
          )}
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
              onInspectInMindMap={onInspectInMindMap}
            />
          ))}
        </ColumnShell>

        {/* Right Column: Downstream Unlocked */}
        <ColumnShell
          ariaLabel={tr(locale, "解锁的下游能力", "Downstream unlocks")}
          icon={<ArrowRight size={14} className="text-success" />}
          step="③"
          title={tr(locale, "解锁的下游能力", "Downstream unlocks")}
          count={model.downstream.length}
          meta={tr(
            locale,
            `直接 ${model.summary.directDownstreamCount}`,
            `${model.summary.directDownstreamCount} direct`,
          )}
          emptyMessage={tr(
            locale,
            "暂时没有下游能力在等待主心骨完成。",
            "No downstream capabilities depend on or await the spine.",
          )}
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

/** The three columns read left to right as one sentence. */
function ReadingGuide({ locale }: { locale: FeatureLocale }) {
  const steps = [
    {
      n: "①",
      title: tr(locale, "上游前置", "Upstream"),
      hint: tr(locale, "需先具备的基础", "what must exist first"),
      tone: "text-info",
    },
    {
      n: "②",
      title: tr(locale, "当前主心骨", "Active spine"),
      hint: tr(locale, "正在推进 / 聚焦的核心", "the core in flight or in focus"),
      tone: "text-foreground",
    },
    {
      n: "③",
      title: tr(locale, "下游解锁", "Downstream"),
      hint: tr(locale, "完成后打通的能力", "what it unlocks when done"),
      tone: "text-success",
    },
  ];
  return (
    <ol
      aria-label={tr(locale, "阅读顺序", "How to read")}
      data-spine-reading-guide="true"
      className="mt-2 flex flex-col gap-1 border-t border-surface-border pt-2 text-caption sm:flex-row sm:flex-wrap sm:items-center sm:gap-x-1.5"
    >
      {steps.map((step, index) => (
        <li key={step.n} className="flex min-w-0 items-center gap-1.5">
          {index > 0 && (
            <ChevronRight
              size={13}
              aria-hidden="true"
              className="hidden shrink-0 text-faint-foreground sm:block"
            />
          )}
          <span className={cx("font-semibold", step.tone)}>
            {step.n} {step.title}
          </span>
          <span className="text-muted-foreground">
            {tr(locale, `（${step.hint}）`, `(${step.hint})`)}
          </span>
        </li>
      ))}
    </ol>
  );
}

function ColumnShell({
  ariaLabel,
  icon,
  step,
  title,
  count,
  meta,
  emptyMessage,
  highlighted,
  children,
}: {
  ariaLabel: string;
  icon: React.ReactNode;
  step: string;
  title: string;
  count: number;
  meta: string;
  emptyMessage: string;
  highlighted: boolean;
  children: React.ReactNode;
}) {
  return (
    <section
      aria-label={ariaLabel}
      className={cx(
        "flex min-h-[240px] min-w-0 flex-col rounded-card bg-surface shadow-card xl:min-h-0 xl:overflow-hidden",
        highlighted ? "border-2 border-info/40" : "border border-surface-border",
      )}
    >
      <header
        className={cx(
          "flex shrink-0 items-center gap-2 border-b border-surface-border px-3.5 py-2.5",
          highlighted ? "bg-surface-selected" : "bg-surface",
        )}
      >
        {icon}
        <h2 className="min-w-0 truncate text-label font-semibold text-foreground">
          <span className="mr-1 text-muted-foreground">{step}</span>
          {title}
        </h2>
        <span className="tnum ml-auto shrink-0 text-micro text-muted-foreground">{meta}</span>
        <span
          className={cx(
            "tnum shrink-0 rounded-chip px-1.5 py-px text-micro font-medium",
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
  const info = STATE_INFO[feature.state];
  return (
    <span
      className={cx(
        "inline-flex shrink-0 items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium ring-1 ring-inset",
        info.badge,
      )}
    >
      <span className={cx("size-1.5 rounded-full", info.dot)} />
      {stateLabel(feature.state, locale)}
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
        title={title === feature.title ? feature.id : `${feature.title}\n${feature.id}`}
      >
        {title}
      </h3>
      {summary && (
        <p className="line-clamp-2 w-full text-caption text-muted-foreground">{summary}</p>
      )}
      <p
        className="truncate font-mono text-[10px] leading-tight text-faint-foreground"
        title={feature.id}
      >
        {feature.id}
      </p>
    </div>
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
      {tr(locale, "会话", "session")} <ArrowUpRight size={10} />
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
  onInspectInMindMap,
}: {
  missionId: number;
  item: ActiveSpineNode;
  locale: FeatureLocale;
  selected: boolean;
  onSelect: () => void;
  onOpenSession: (sessionId: string) => void;
  onInspectInMindMap: (featureId: string) => void;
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
          <span className="rounded-chip bg-info-tint px-1.5 py-px text-micro font-medium text-info">
            {roleLabel(item.role, locale)}
          </span>
          {feature.objectives.length > 0 && (
            <span className="tnum font-mono text-micro text-faint-foreground">
              {objectiveName(missionId, feature.objectives[0])}
            </span>
          )}
          <span
            className="tnum ml-auto text-micro text-faint-foreground"
            title={tr(
              locale,
              `直接上游 ${item.directUpstreamCount} 项 · 直接下游 ${item.directDownstreamCount} 项`,
              `${item.directUpstreamCount} direct upstream · ${item.directDownstreamCount} direct downstream`,
            )}
          >
            ← {item.directUpstreamCount} · {item.directDownstreamCount} →
          </span>
        </div>
        <CardTitle feature={feature} locale={locale} weight="font-semibold" />
      </button>

      <div className="flex flex-wrap items-center gap-1.5">
        <span
          className={cx(
            "max-w-full truncate rounded-chip px-1.5 py-px text-micro",
            signalTone(item.workSignal),
          )}
        >
          {spineWorkSignalText(item.workSignal, locale)}
        </span>
        <div className="ml-auto flex shrink-0 items-center gap-1.5">
          {item.sessionId && (
            <SessionButton sessionId={item.sessionId} locale={locale} onOpenSession={onOpenSession} />
          )}
          <button
            type="button"
            onClick={() => onInspectInMindMap(feature.id)}
            className={cx(
              "inline-flex items-center gap-0.5 rounded-chip px-1.5 py-px text-micro text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <Network size={10} /> {tr(locale, "导图查看", "map")}
          </button>
        </div>
      </div>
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
          <span
            className={cx(
              "tnum rounded-chip px-1.5 py-px text-micro",
              item.proximity === "direct"
                ? "bg-surface-selected font-medium text-foreground"
                : "bg-muted text-muted-foreground",
            )}
          >
            {item.proximity === "direct"
              ? tr(locale, "直接依赖", "direct")
              : tr(locale, `间接 ${item.depth} 跳`, `${item.depth} hops away`)}
          </span>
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

      <div className="flex flex-wrap items-center gap-1.5">
        <span
          className={cx(
            "max-w-full truncate rounded-chip px-1.5 py-px text-micro",
            signalTone(item.workSignal),
          )}
        >
          {spineWorkSignalText(item.workSignal, locale)}
        </span>
        {item.sessionId && (
          <span className="ml-auto">
            <SessionButton sessionId={item.sessionId} locale={locale} onOpenSession={onOpenSession} />
          </span>
        )}
      </div>
    </article>
  );
}
