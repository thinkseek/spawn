import {
  ArrowRight,
  BellOff,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Copy,
  Filter,
  Inbox,
  Play,
  RotateCcw,
} from "lucide-react";
import { useState, type ReactNode } from "react";

import { postResume } from "../../api";
import { newKey } from "../../input";
import {
  BOUNDARY_KINDS,
  boundaryMeta,
  type BoundaryKind,
  type TriageEntry,
  type TriageModel,
} from "../../triage";
import { tr } from "../../i18n";
import { Badge, Button } from "../aui/kit";
import { Drawer, FOCUS_RING_INSET, cx, sinceText, useLocale } from "../ui";

export interface TriageInboxDrawerProps {
  triage: TriageModel;
  activeBoundary: BoundaryKind | "all";
  onSelectBoundary: (next: BoundaryKind | "all") => void;
  approvalsPanel?: ReactNode;
  onOpenAgent: (sessionId: string) => void;
  onSnooze: (entryId: string) => void;
  onClearSnoozed: () => void;
  onClose: () => void;
}

type ResumeState =
  | { state: "idle" }
  | { state: "sending" }
  | { state: "done" }
  | { state: "refused"; why: string };

function InboxResumeButton({ resume }: { resume: { mission: number; halt: number } }) {
  const { locale } = useLocale();
  const [key] = useState(() => newKey());
  const [status, setStatus] = useState<ResumeState>({ state: "idle" });

  const handleResume = () => {
    setStatus({ state: "sending" });
    void postResume(resume.mission, { halt: resume.halt, key }).then(
      ({ status: code, body }) => {
        if (code === 202) {
          setStatus({ state: "done" });
          return;
        }
        const error = (body as { error?: unknown } | null)?.error;
        setStatus({
          state: "refused",
          why:
            typeof error === "string"
              ? error
              : code === null
                ? tr(locale, "无法连接服务端", "server unreachable")
                : `HTTP ${code}`,
        });
      },
      () =>
        setStatus({
          state: "refused",
          why: tr(locale, "无法连接服务端", "server unreachable"),
        }),
    );
  };

  return (
    <span className="inline-flex min-w-0 items-center gap-1.5">
      {status.state === "refused" && (
        <span className="max-w-48 truncate text-micro text-destructive" title={status.why}>
          {status.why}
        </span>
      )}
      <Button
        variant="secondary"
        size="sm"
        onClick={handleResume}
        disabled={status.state === "sending" || status.state === "done"}
        loading={status.state === "sending"}
        icon={<Play size={12} aria-hidden="true" />}
      >
        {status.state === "sending"
          ? tr(locale, "恢复中…", "Resuming")
          : status.state === "done"
            ? tr(locale, "已恢复", "Resumed")
            : tr(locale, "恢复运行", "Resume")}
      </Button>
    </span>
  );
}

function CopyCmd({ command }: { command: string }) {
  const { locale } = useLocale();
  const [copied, setCopied] = useState(false);

  return (
    <span className="inline-flex min-w-0 max-w-full items-center gap-1.5">
      <code className="min-w-0 truncate rounded-chip bg-surface px-1.5 py-0.5 font-mono text-micro text-foreground select-all shadow-hairline">
        {command}
      </code>
      <Button
        variant="ghost"
        size="sm"
        onClick={() => {
          void navigator.clipboard?.writeText(command).then(
            () => {
              setCopied(true);
              window.setTimeout(() => setCopied(false), 1_500);
            },
            () => setCopied(false),
          );
        }}
        icon={<Copy size={11} aria-hidden="true" />}
      >
        {copied ? tr(locale, "已复制", "Copied") : tr(locale, "复制", "Copy")}
      </Button>
    </span>
  );
}

function TriageCard({
  entry,
  onOpenAgent,
  onSnooze,
  onCloseDrawer,
}: {
  entry: TriageEntry;
  onOpenAgent: (sessionId: string) => void;
  onSnooze: (entryId: string) => void;
  onCloseDrawer: () => void;
}) {
  const { locale } = useLocale();
  const [expanded, setExpanded] = useState(false);
  const meta = boundaryMeta(entry.boundary, locale);
  const hasMore = Boolean(entry.full || entry.extraDetails.length > 0);

  return (
    <li className="min-w-0 rounded-control bg-inset px-3.5 py-2.5 shadow-hairline">
      <div className="flex min-w-0 flex-wrap items-center gap-1.5 text-caption">
        <Badge tone={meta.tone}>{meta.label}</Badge>
        {entry.tier === "interrupt" && (
          <Badge tone="danger">{tr(locale, "硬阻断", "Blocker")}</Badge>
        )}
        {entry.coalescedCount > 1 && (
          <Badge tone="neutral">
            {tr(locale, `已合并 ${entry.coalescedCount} 条`, `${entry.coalescedCount} merged`)}
          </Badge>
        )}
        <span className="min-w-0 flex-1 truncate text-label font-medium text-foreground">
          {entry.title}
        </span>
        {entry.since_ms !== null && (
          <span className="tnum shrink-0 text-micro text-faint-foreground">
            {sinceText(entry.since_ms)}
          </span>
        )}
      </div>

      {entry.detail && (
        <p className={cx("mt-1.5 text-caption text-muted-foreground", !expanded && "line-clamp-2")}>
          {entry.detail}
        </p>
      )}

      {expanded && (entry.full || entry.extraDetails.length > 0) && (
        <div className="mt-2 space-y-1.5 rounded-control bg-surface p-2.5 text-micro text-muted-foreground shadow-hairline">
          {entry.full && <p className="whitespace-pre-wrap break-words">{entry.full}</p>}
          {entry.extraDetails.length > 0 && (
            <ul className="space-y-1 border-t border-surface-border pt-1.5">
              {entry.extraDetails.map((extra) => (
                <li key={extra} className="truncate">
                  • {extra}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      <div className="mt-2 flex flex-wrap items-center gap-1.5">
        {entry.resume && <InboxResumeButton resume={entry.resume} />}
        {entry.command && <CopyCmd command={entry.command} />}
        {entry.session && (
          <Button
            variant="secondary"
            size="sm"
            onClick={() => {
              onOpenAgent(entry.session!);
              onCloseDrawer();
            }}
            iconRight={<ArrowRight size={11} aria-hidden="true" />}
          >
            {tr(locale, "查看会话", "Inspect")}
          </Button>
        )}
        {hasMore && (
          <button
            type="button"
            onClick={() => setExpanded((v) => !v)}
            className={cx(
              "inline-flex h-7 items-center gap-0.5 rounded-control px-2 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING_INSET,
            )}
          >
            {expanded ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
            {expanded ? tr(locale, "收起明细", "Less") : tr(locale, "详情", "Details")}
          </button>
        )}
        {entry.canSnooze && (
          <button
            type="button"
            onClick={() => onSnooze(entry.id)}
            title={tr(locale, "暂缓 30 分钟后再提醒", "Snooze this notice for 30 min")}
            className={cx(
              "ml-auto inline-flex h-7 items-center gap-1 rounded-control px-2 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING_INSET,
            )}
          >
            <BellOff size={11} aria-hidden="true" />
            {tr(locale, "暂缓 30m", "Snooze 30m")}
          </button>
        )}
      </div>
    </li>
  );
}

/**
 * Dedicated, compact Push Notification & Boundary Triage drawer keeping
 * low-noise signals out of the main Pull Overview canvas while surfacing every
 * genuine human boundary cleanly in one place.
 */
export function TriageInboxDrawer({
  triage,
  activeBoundary,
  onSelectBoundary,
  approvalsPanel,
  onOpenAgent,
  onSnooze,
  onClearSnoozed,
  onClose,
}: TriageInboxDrawerProps) {
  const { locale } = useLocale();

  const nonApprovalItems = triage.items.filter(
    (item) =>
      item.source !== "approval" &&
      (activeBoundary === "all" || item.boundary === activeBoundary),
  );
  const filteredTotal =
    activeBoundary === "all" ? triage.totalCount : triage.byBoundary[activeBoundary];
  const filteredNoiseTotal = triage.absorbedCount + triage.coalescedCount;

  return (
    <Drawer
      onClose={onClose}
      width="max-w-lg"
      header={
        <div className="flex min-w-0 items-center gap-2.5">
          <span className="grid size-7 shrink-0 place-items-center rounded-control bg-inset text-foreground shadow-hairline">
            <Inbox size={15} />
          </span>
          <div className="min-w-0">
            <div className="flex items-center gap-2">
              <h2 className="truncate text-body font-semibold text-foreground">
                {tr(locale, "分诊通知箱 · 客观边界拦截", "Triage Inbox · Boundaries")}
              </h2>
              <Badge tone={triage.interruptCount > 0 ? "danger" : "neutral"} count={triage.totalCount} />
            </div>
          </div>
        </div>
      }
    >
      <div className="flex min-h-0 flex-1 flex-col">
        {/* Boundary filter bar */}
        <div className="shrink-0 border-b border-surface-border px-4 py-2.5">
          <div className="flex flex-wrap items-center gap-1.5">
            <Filter size={12} className="mr-0.5 text-faint-foreground" aria-hidden="true" />
            <button
              type="button"
              onClick={() => onSelectBoundary("all")}
              className={cx(
                "rounded-chip px-2 py-0.5 text-caption font-medium transition-colors",
                activeBoundary === "all"
                  ? "bg-surface-selected text-foreground shadow-hairline"
                  : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                FOCUS_RING_INSET,
              )}
            >
              {tr(locale, `全部 (${triage.totalCount})`, `All (${triage.totalCount})`)}
            </button>
            {BOUNDARY_KINDS.map((kind) => {
              const count = triage.byBoundary[kind];
              const meta = boundaryMeta(kind, locale);
              const selected = activeBoundary === kind;
              if (count === 0 && !selected) return null;
              return (
                <button
                  key={kind}
                  type="button"
                  onClick={() => onSelectBoundary(kind)}
                  className={cx(
                    "rounded-chip px-2 py-0.5 text-caption font-medium transition-colors",
                    selected
                      ? "bg-surface-selected text-foreground shadow-hairline"
                      : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                    FOCUS_RING_INSET,
                  )}
                >
                  {meta.label} ({count})
                </button>
              );
            })}
          </div>
        </div>

        {/* Scrollable triage body */}
        <div className="min-h-0 flex-1 space-y-4 overflow-y-auto overscroll-contain p-4">
          {approvalsPanel}

          {nonApprovalItems.length > 0 && (
            <section className="space-y-2" aria-label={tr(locale, "边界通知", "Boundary notices")}>
              <h3 className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
                {tr(locale, `待核查边界 (${nonApprovalItems.length})`, `Boundary items (${nonApprovalItems.length})`)}
              </h3>
              <ul className="space-y-2">
                {nonApprovalItems.map((entry) => (
                  <TriageCard
                    key={entry.id}
                    entry={entry}
                    onOpenAgent={onOpenAgent}
                    onSnooze={onSnooze}
                    onCloseDrawer={onClose}
                  />
                ))}
              </ul>
            </section>
          )}

          {filteredTotal === 0 && (
            <div className="rounded-card bg-surface px-4 py-8 text-center shadow-card">
              <CheckCircle2 size={22} className="mx-auto text-success" aria-hidden="true" />
              <p className="mt-2.5 text-label font-medium text-foreground">
                {tr(locale, "当前无须人工介入的边界", "No human boundaries waiting")}
              </p>
              <p className="mt-1 text-caption text-muted-foreground">
                {tr(
                  locale,
                  "所有任务按节拍自动推进；高频抖动与非行动信号已被静默过滤。",
                  "Autonomous runs are advancing on cadence; low-value signals stay quietly absorbed.",
                )}
              </p>
            </div>
          )}
        </div>

        {/* Transparent noise filtering + snooze restore footer */}
        {(filteredNoiseTotal > 0 || triage.snoozedCount > 0) && (
          <div className="flex shrink-0 flex-wrap items-center justify-between gap-2 border-t border-surface-border px-4 py-2.5 text-micro text-muted-foreground">
            <span>
              {filteredNoiseTotal > 0
                ? tr(
                    locale,
                    `已自动降噪 / 合并 ${filteredNoiseTotal} 条非必要通知`,
                    `Filtered / merged ${filteredNoiseTotal} low-signal notices`,
                  )
                : tr(locale, "通知过滤策略已开启", "Noise filtering active")}
            </span>
            {triage.snoozedCount > 0 && (
              <button
                type="button"
                onClick={onClearSnoozed}
                className={cx(
                  "inline-flex items-center gap-1 rounded-control px-2 py-1 font-medium text-foreground hover:bg-surface-hover",
                  FOCUS_RING_INSET,
                )}
              >
                <RotateCcw size={11} aria-hidden="true" />
                {tr(locale, `恢复 ${triage.snoozedCount} 条暂缓项`, `Restore ${triage.snoozedCount} snoozed`)}
              </button>
            )}
          </div>
        )}
      </div>
    </Drawer>
  );
}
