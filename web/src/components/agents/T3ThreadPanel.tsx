import {
  AlertTriangle,
  ArrowDown,
  Bot,
  Check,
  ChevronDown,
  ChevronRight,
  Circle,
  ClipboardList,
  FileDiff,
  GitBranch,
  Globe,
  HelpCircle,
  ListChecks,
  Loader2,
  Paperclip,
  Search,
  ShieldAlert,
  Sparkles,
  Terminal,
  Wrench,
  X,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import type {
  T3ApprovalOption,
  T3PendingRequest,
  T3Plan,
  T3ProjectionMessage,
  T3ThreadProjection,
  T3TurnDiff,
  T3UserInputQuestion,
  T3WorkItem,
} from "../../agent-runtime/validators.ts";
import { formatDuration, relativeTime } from "../../format.ts";
import { tr, type Locale } from "../../i18n.ts";
import { Markdown } from "../missions/Markdown.tsx";
import { CopyTextButton, FOCUS_RING, JumpToLatestButton, cx } from "../ui";
import { Badge } from "../ui/badge";

type RespondFn = (payload: {
  request_id: string;
  decision?: string;
  feedback?: string;
  answers?: Record<string, string>;
}) => Promise<string | null>;

function defaultApprovals(locale: Locale): T3ApprovalOption[] {
  return [
    { decision: "accept", label: tr(locale, "允许一次", "Allow once") },
    { decision: "acceptForSession", label: tr(locale, "本会话允许", "Allow for session") },
    { decision: "decline", label: tr(locale, "拒绝", "Decline") },
  ];
}

function parseIsoMs(iso?: string): number | null {
  if (!iso) return null;
  const ms = Date.parse(iso);
  return Number.isFinite(ms) ? ms : null;
}

function useElapsedLabel(startedAt?: string, active = false): string | null {
  const startMs = parseIsoMs(startedAt);
  const [now, setNow] = useState<number | null>(null);
  useEffect(() => {
    if (!active || startMs === null) return;
    setNow(Date.now());
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [active, startMs]);
  if (!active || startMs === null || now === null) return null;
  return formatDuration(Math.max(0, now - startMs));
}

function workItemIcon(type: string) {
  switch (type) {
    case "command_execution":
      return Terminal;
    case "file_change":
      return FileDiff;
    case "file_search":
      return Search;
    case "web_search":
      return Globe;
    case "reasoning":
      return Sparkles;
    case "subagent":
      return Bot;
    case "error":
      return AlertTriangle;
    default:
      return Wrench;
  }
}

function workItemSummary(item: T3WorkItem): string {
  return item.title || item.command || item.file_path || item.tool_name || item.type;
}

function WorkItemRow({ item, locale }: { item: T3WorkItem; locale: Locale }) {
  const [expanded, setExpanded] = useState(false);
  const Icon = workItemIcon(item.type);
  const hasDetail = Boolean(item.detail || (item.command && item.title && item.command !== item.title));
  const isRunning = item.status === "running" || item.status === "in_progress";
  const isError = item.type === "error" || item.status === "error" || item.status === "failed" || (item.exit_code !== undefined && item.exit_code !== 0);
  const label = workItemSummary(item);

  return (
    <div className="min-w-0 rounded-md border border-transparent hover:border-surface-border hover:bg-surface/60">
      <button
        type="button"
        disabled={!hasDetail}
        aria-expanded={hasDetail ? expanded : undefined}
        onClick={() => hasDetail && setExpanded((v) => !v)}
        className={cx(
          "flex w-full min-w-0 items-center gap-2 px-2 py-1 text-left text-caption",
          hasDetail ? "cursor-pointer" : "cursor-default",
          FOCUS_RING,
        )}
      >
        {hasDetail ? (
          expanded ? (
            <ChevronDown size={11} className="shrink-0 text-faint-foreground" aria-hidden="true" />
          ) : (
            <ChevronRight size={11} className="shrink-0 text-faint-foreground" aria-hidden="true" />
          )
        ) : (
          <span className="inline-block w-[11px] shrink-0" aria-hidden="true" />
        )}
        <Icon
          size={12}
          aria-hidden="true"
          className={cx("shrink-0", isError ? "text-destructive" : isRunning ? "text-info" : "text-muted-foreground")}
        />
        <span className={cx("min-w-0 flex-1 truncate", isError ? "text-destructive" : "text-foreground")}>
          {label}
        </span>
        {item.type === "file_change" && (item.additions !== undefined || item.deletions !== undefined) && (
          <span className="tnum flex shrink-0 items-center gap-1 font-mono text-micro">
            {item.additions !== undefined && <span className="text-success">+{item.additions}</span>}
            {item.deletions !== undefined && <span className="text-destructive">-{item.deletions}</span>}
          </span>
        )}
        {item.exit_code !== undefined && item.exit_code !== 0 && (
          <span className="tnum shrink-0 rounded bg-fail-tint px-1 py-px font-mono text-[10px] text-destructive">
            {tr(locale, `退出 ${item.exit_code}`, `exit ${item.exit_code}`)}
          </span>
        )}
        {isRunning ? (
          <Loader2 size={11} className="shrink-0 animate-spin text-info" aria-hidden="true" />
        ) : isError ? (
          <X size={11} className="shrink-0 text-destructive" aria-hidden="true" />
        ) : (
          <Check size={11} className="shrink-0 text-success" aria-hidden="true" />
        )}
      </button>
      {expanded && hasDetail && (
        <div className="space-y-1.5 px-7 pb-2 pt-0.5">
          {item.command && item.command !== item.title && (
            <pre className="overflow-x-auto rounded border border-surface-border bg-inset px-2.5 py-1.5 font-mono text-micro text-foreground">
              <code>$ {item.command}</code>
            </pre>
          )}
          {item.detail && (
            <pre className="max-h-60 overflow-auto rounded border border-surface-border bg-inset px-2.5 py-1.5 font-mono text-micro leading-relaxed text-muted-foreground whitespace-pre-wrap break-words">
              <code>{item.detail}</code>
            </pre>
          )}
        </div>
      )}
    </div>
  );
}

function WorkLogGroup({
  items,
  active,
  liveActivity,
  startedAt,
  locale,
}: {
  items: T3WorkItem[];
  active: boolean;
  liveActivity?: string;
  startedAt?: string;
  locale: Locale;
}) {
  const [open, setOpen] = useState(false);
  const elapsed = useElapsedLabel(startedAt, active);
  const current = items[items.length - 1];
  const uniqueIcons = useMemo(() => {
    const seen = new Set<string>();
    const out: string[] = [];
    for (const item of items) {
      if (!seen.has(item.type)) {
        seen.add(item.type);
        out.push(item.type);
        if (out.length >= 3) break;
      }
    }
    return out;
  }, [items]);

  const spanDuration = useMemo(() => {
    if (active || items.length === 0) return null;
    const first = parseIsoMs(items[0]?.started_at);
    const last = parseIsoMs(items[items.length - 1]?.completed_at);
    if (first === null || last === null || last <= first) return null;
    return formatDuration(last - first);
  }, [active, items]);

  const CurrentIcon = current ? workItemIcon(current.type) : Sparkles;

  return (
    <div
      data-testid="t3-work-log"
      className="min-w-0 rounded-xl border border-surface-border bg-inset/60 text-caption"
    >
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
        className={cx(
          "flex w-full min-w-0 items-center gap-2 rounded-xl px-3 py-2 text-left transition-colors hover:bg-surface-hover/60",
          FOCUS_RING,
        )}
      >
        {open ? (
          <ChevronDown size={13} className="shrink-0 text-muted-foreground" aria-hidden="true" />
        ) : (
          <ChevronRight size={13} className="shrink-0 text-muted-foreground" aria-hidden="true" />
        )}
        {active ? (
          <>
            <Loader2 size={13} className="shrink-0 animate-spin text-info" aria-hidden="true" />
            <CurrentIcon size={13} className="shrink-0 text-muted-foreground" aria-hidden="true" />
            <span className="shimmer-text bui-shimmer-text min-w-0 flex-1 truncate font-medium text-foreground">
              {current ? workItemSummary(current) : liveActivity || tr(locale, "正在思考…", "Working…")}
            </span>
            {items.length > 0 && (
              <span className="tnum shrink-0 text-micro text-muted-foreground">
                {tr(locale, `${items.length} 步`, `${items.length} steps`)}
              </span>
            )}
            {elapsed && <span className="tnum shrink-0 font-mono text-micro text-muted-foreground">{elapsed}</span>}
          </>
        ) : (
          <>
            <span className="flex shrink-0 items-center gap-1 text-muted-foreground" aria-hidden="true">
              {uniqueIcons.map((type) => {
                const Icon = workItemIcon(type);
                return <Icon key={type} size={12} />;
              })}
            </span>
            <span className="min-w-0 flex-1 truncate font-medium text-muted-foreground">
              {tr(locale, `已完成 ${items.length} 步 · 展开过程`, `Worked · ${items.length} steps`)}
            </span>
            {spanDuration && (
              <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">{spanDuration}</span>
            )}
          </>
        )}
      </button>
      {open && items.length > 0 && (
        <div className="space-y-0.5 border-t border-surface-border px-2 py-1.5">
          {items.map((item) => (
            <WorkItemRow key={item.id} item={item} locale={locale} />
          ))}
        </div>
      )}
    </div>
  );
}

function PlanCard({ plan, locale }: { plan: T3Plan; locale: Locale }) {
  const [expanded, setExpanded] = useState(false);

  if (plan.kind === "todo_list") {
    const steps = plan.steps ?? [];
    const done = steps.filter((s) => s.status === "completed" || s.status === "done").length;
    const pct = steps.length > 0 ? Math.round((done / steps.length) * 100) : 0;
    return (
      <div
        data-testid="t3-plan-card"
        data-plan-kind="todo_list"
        className="min-w-0 rounded-xl border border-surface-border bg-surface p-3 shadow-hairline"
      >
        <div className="flex items-center gap-2">
          <ListChecks size={14} className="shrink-0 text-info" aria-hidden="true" />
          <span className="min-w-0 flex-1 truncate text-caption font-semibold text-foreground">
            {plan.title || tr(locale, "任务清单", "Checklist")}
          </span>
          <span className="tnum shrink-0 font-mono text-micro text-muted-foreground">
            {done}/{steps.length}
          </span>
        </div>
        {steps.length > 0 && (
          <div className="mt-2 h-1 w-full overflow-hidden rounded-full bg-inset" aria-hidden="true">
            <div className="h-full rounded-full bg-success transition-[width]" style={{ width: `${pct}%` }} />
          </div>
        )}
        <ul className="mt-2.5 space-y-1.5 text-caption">
          {steps.map((s, idx) => {
            const isDone = s.status === "completed" || s.status === "done";
            const isActive = s.status === "in_progress" || s.status === "running";
            return (
              <li key={s.id ?? idx} className="flex items-start gap-2">
                {isDone ? (
                  <Check size={13} className="mt-0.5 shrink-0 text-success" aria-hidden="true" />
                ) : isActive ? (
                  <Loader2 size={13} className="mt-0.5 shrink-0 animate-spin text-info" aria-hidden="true" />
                ) : (
                  <Circle size={12} className="mt-0.5 shrink-0 text-faint-foreground" aria-hidden="true" />
                )}
                <span className={cx("min-w-0 flex-1", isDone ? "text-muted-foreground line-through" : "text-foreground")}>
                  {s.text}
                </span>
              </li>
            );
          })}
        </ul>
      </div>
    );
  }

  const md = plan.markdown ?? "";
  const foldable = md.length > 900;
  return (
    <div
      data-testid="t3-plan-card"
      data-plan-kind="proposed_plan"
      className="min-w-0 rounded-xl border border-surface-border bg-surface p-3.5 shadow-hairline"
    >
      <div className="mb-2 flex items-center gap-2">
        <ClipboardList size={14} className="shrink-0 text-info" aria-hidden="true" />
        <span className="min-w-0 flex-1 truncate text-caption font-semibold text-foreground">
          {plan.title || tr(locale, "执行计划", "Proposed Plan")}
        </span>
        {plan.status && (
          <Badge tone="info" size="sm">
            {plan.status}
          </Badge>
        )}
      </div>
      <div className={cx("relative", foldable && !expanded && "max-h-64 overflow-hidden")}>
        <Markdown source={md} wide />
        {foldable && !expanded && (
          <div className="pointer-events-none absolute inset-x-0 bottom-0 h-14 bg-gradient-to-t from-surface via-surface/85 to-transparent" />
        )}
      </div>
      {foldable && (
        <button
          type="button"
          onClick={() => setExpanded((v) => !v)}
          className={cx("mt-2 text-caption font-medium text-info hover:underline", FOCUS_RING)}
        >
          {expanded ? tr(locale, "收起计划", "Collapse plan") : tr(locale, "展开完整计划", "Show full plan")}
        </button>
      )}
    </div>
  );
}

function TurnDiffSummary({ diff, locale }: { diff: T3TurnDiff; locale: Locale }) {
  const [open, setOpen] = useState(false);
  const hasFiles = Boolean(diff.files && diff.files.length > 0);
  return (
    <div
      data-testid="t3-turn-diff"
      className="min-w-0 rounded-lg border border-surface-border bg-inset/60 text-caption"
    >
      <button
        type="button"
        disabled={!hasFiles}
        aria-expanded={hasFiles ? open : undefined}
        onClick={() => hasFiles && setOpen((v) => !v)}
        className={cx(
          "flex w-full min-w-0 items-center gap-2 rounded-lg px-3 py-1.5 text-left",
          hasFiles ? "cursor-pointer hover:bg-surface-hover/60" : "cursor-default",
          FOCUS_RING,
        )}
      >
        <FileDiff size={13} className="shrink-0 text-muted-foreground" aria-hidden="true" />
        <span className="min-w-0 flex-1 truncate text-muted-foreground">
          {tr(locale, `本轮变更 ${diff.files_count} 个文件`, `${diff.files_count} files changed`)}
        </span>
        <span className="tnum flex shrink-0 items-center gap-1.5 font-mono text-micro font-medium">
          <span className="text-success">+{diff.additions}</span>
          <span className="text-destructive">-{diff.deletions}</span>
        </span>
        {hasFiles &&
          (open ? (
            <ChevronDown size={12} className="shrink-0 text-faint-foreground" aria-hidden="true" />
          ) : (
            <ChevronRight size={12} className="shrink-0 text-faint-foreground" aria-hidden="true" />
          ))}
      </button>
      {open && diff.files && (
        <ul className="divide-y divide-surface-border border-t border-surface-border px-3 py-1 font-mono text-micro">
          {diff.files.map((f) => (
            <li key={f.path} className="flex items-center gap-2 py-1">
              <span className="min-w-0 flex-1 truncate text-foreground" title={f.path}>
                {f.path}
              </span>
              {f.additions !== undefined && <span className="tnum shrink-0 text-success">+{f.additions}</span>}
              {f.deletions !== undefined && <span className="tnum shrink-0 text-destructive">-{f.deletions}</span>}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function UserMessageBubble({
  message,
  locale,
  sending = false,
}: {
  message: T3ProjectionMessage;
  locale: Locale;
  sending?: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  const isTall = message.text.length > 900 || message.text.split("\n").length > 14;
  const tsMs = parseIsoMs(message.created_at ?? message.updated_at);

  return (
    <article
      data-t3-role="user"
      data-t3-optimistic={sending ? "true" : undefined}
      className={cx("group ml-auto flex max-w-[85%] flex-col items-end sm:max-w-[80%]", sending && "opacity-80")}
    >
      <div className="w-full min-w-0 rounded-2xl border border-surface-border bg-surface px-3.5 py-2.5 shadow-hairline">
        {message.attachments && message.attachments.length > 0 && (
          <div className="mb-2 flex flex-wrap gap-1.5">
            {message.attachments.map((att, idx) => (
              <span
                key={`${att.name}-${idx}`}
                className="inline-flex max-w-full items-center gap-1 rounded-md border border-surface-border bg-inset px-2 py-0.5 text-micro text-muted-foreground"
              >
                <Paperclip size={11} className="shrink-0" aria-hidden="true" />
                <span className="truncate">{att.name}</span>
              </span>
            ))}
          </div>
        )}
        <div className={cx("relative", isTall && !expanded && "max-h-72 overflow-hidden")}>
          <Markdown source={message.text} wide />
          {isTall && !expanded && (
            <div className="pointer-events-none absolute inset-x-0 bottom-0 h-14 bg-gradient-to-t from-surface via-surface/85 to-transparent" />
          )}
        </div>
        {isTall && (
          <button
            type="button"
            onClick={() => setExpanded((v) => !v)}
            className={cx("mt-1.5 text-caption font-medium text-info hover:underline", FOCUS_RING)}
          >
            {expanded ? tr(locale, "收起", "Show less") : tr(locale, "展开全文", "Show more")}
          </button>
        )}
      </div>
      <div className="mt-1 flex items-center gap-2 px-1 text-micro text-faint-foreground">
        {sending && <span>{tr(locale, "发送中…", "Sending…")}</span>}
        {tsMs !== null && <span className="tnum">{relativeTime(tsMs, locale)}</span>}
        {!sending && (
          <span className="opacity-0 transition-opacity focus-within:opacity-100 group-hover:opacity-100">
            <CopyTextButton locale={locale} text={message.text} label={tr(locale, "复制", "Copy")} />
          </span>
        )}
      </div>
    </article>
  );
}

function AssistantMessageBlock({
  message,
  locale,
}: {
  message: T3ProjectionMessage;
  locale: Locale;
}) {
  const tsMs = parseIsoMs(message.updated_at ?? message.created_at);
  return (
    <article data-t3-role="assistant" className="min-w-0 w-full space-y-2">
      <div className="min-w-0">
        <Markdown source={message.text} wide />
        {message.streaming && (
          <span
            aria-hidden="true"
            className="ml-1 inline-block h-3.5 w-1.5 animate-pulse rounded-xs bg-info align-middle"
          />
        )}
      </div>
      <div className="flex flex-wrap items-center gap-2 text-micro text-faint-foreground">
        {message.streaming && (
          <Badge tone="info" dot live size="sm">
            {tr(locale, "输出中", "Streaming")}
          </Badge>
        )}
        <CopyTextButton locale={locale} text={message.text} label={tr(locale, "复制", "Copy")} />
        {tsMs !== null && <span className="tnum">{relativeTime(tsMs, locale)}</span>}
      </div>
    </article>
  );
}

export function T3TimelineView({
  projection,
  locale,
  optimisticMessage,
}: {
  projection: T3ThreadProjection;
  locale: Locale;
  optimisticMessage?: string | null;
}) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const [pinnedToBottom, setPinnedToBottom] = useState(true);
  const lastLen = projection.messages[projection.messages.length - 1]?.text.length ?? 0;
  const workCount = projection.work_items?.length ?? 0;
  const planCount = projection.plans?.length ?? 0;
  const diffCount = projection.turn_diffs?.length ?? 0;

  const isRunning =
    projection.status === "working" ||
    projection.status === "running" ||
    projection.messages.some((m) => m.streaming);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el || !pinnedToBottom) return;
    el.scrollTop = el.scrollHeight;
  }, [
    pinnedToBottom,
    projection.messages.length,
    lastLen,
    workCount,
    planCount,
    diffCount,
    optimisticMessage,
    projection.live_activity,
  ]);

  const handleScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    const nearBottom = el.scrollHeight - el.scrollTop - el.clientHeight <= 64;
    setPinnedToBottom((prev) => (prev === nearBottom ? prev : nearBottom));
  };

  const jumpToLatest = () => {
    setPinnedToBottom(true);
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  };

  const grouped = useMemo(() => {
    const workByRun = new Map<string, T3WorkItem[]>();
    for (const w of projection.work_items ?? []) {
      const key = w.run_id ?? "__unscoped__";
      const list = workByRun.get(key) ?? [];
      list.push(w);
      workByRun.set(key, list);
    }
    const plansByRun = new Map<string, T3Plan[]>();
    for (const pl of projection.plans ?? []) {
      const key = pl.run_id ?? "__unscoped__";
      const list = plansByRun.get(key) ?? [];
      list.push(pl);
      plansByRun.set(key, list);
    }
    const diffByRun = new Map<string, T3TurnDiff>();
    for (const d of projection.turn_diffs ?? []) {
      diffByRun.set(d.run_id, d);
    }
    const lastAssistantIdxByRun = new Map<string, number>();
    projection.messages.forEach((m, i) => {
      if (m.role === "assistant" && m.run_id) lastAssistantIdxByRun.set(m.run_id, i);
    });
    return { workByRun, plansByRun, diffByRun, lastAssistantIdxByRun };
  }, [projection.messages, projection.plans, projection.turn_diffs, projection.work_items]);

  const renderedWorkRuns = new Set<string>();
  const renderedPlanRuns = new Set<string>();
  const renderedDiffRuns = new Set<string>();

  const showOptimistic =
    Boolean(optimisticMessage?.trim()) &&
    projection.messages[projection.messages.length - 1]?.text.trim() !== optimisticMessage?.trim();

  const activeRunIds = new Set(
    projection.messages.filter((m) => m.streaming && m.run_id).map((m) => m.run_id as string),
  );

  const metaChips = [
    projection.model,
    projection.branch,
    projection.interaction_mode,
    projection.runtime_mode,
  ].filter(Boolean);

  return (
    <div className="relative h-full min-h-0 w-full">
      <div
        ref={scrollRef}
        onScroll={handleScroll}
        data-testid="t3-thread-timeline"
        className="absolute inset-0 overflow-y-auto px-3 py-4 sm:px-6"
      >
        <div className="mx-auto flex w-full max-w-3xl flex-col gap-4 pb-6">
          {projection.omitted_messages !== undefined && projection.omitted_messages > 0 && (
            <div className="mx-auto rounded-full border border-surface-border bg-inset px-3 py-1 text-micro text-muted-foreground">
              {tr(
                locale,
                `已省略较早的 ${projection.omitted_messages} 条消息`,
                `${projection.omitted_messages} earlier messages omitted`,
              )}
            </div>
          )}

          {(metaChips.length > 0 || projection.status) && (
            <div className="flex flex-wrap items-center gap-1.5 text-micro text-muted-foreground">
              {projection.model && (
                <span className="rounded-md border border-surface-border bg-inset px-2 py-0.5 font-mono text-[11px] text-foreground">
                  {projection.model}
                </span>
              )}
              {projection.branch && (
                <span className="inline-flex items-center gap-1 rounded-md border border-surface-border bg-inset px-2 py-0.5 font-mono text-[11px]">
                  <GitBranch size={11} aria-hidden="true" />
                  <span>{projection.branch}</span>
                </span>
              )}
              {projection.interaction_mode && (
                <span className="rounded-md border border-surface-border bg-inset px-2 py-0.5 text-[11px]">
                  {projection.interaction_mode}
                </span>
              )}
              {projection.runtime_mode && (
                <span className="rounded-md border border-surface-border bg-inset px-2 py-0.5 text-[11px]">
                  {projection.runtime_mode}
                </span>
              )}
              {projection.status && <span className="px-1 text-muted-foreground">{projection.status}</span>}
            </div>
          )}

          {projection.error && (
            <div className="rounded-xl border border-destructive/35 bg-fail-tint/60 px-3.5 py-2.5 text-caption text-destructive">
              {projection.error}
            </div>
          )}

          {projection.messages.length === 0 && !showOptimistic && workCount === 0 && !projection.live_activity ? (
            <p className="py-12 text-center text-caption text-muted-foreground">
              {tr(locale, "暂无对话记录，可在下方直接发送指令。", "No messages yet. Send a message below.")}
            </p>
          ) : (
            projection.messages.map((m, idx) => {
              const key = m.id ?? `${m.role}-${idx}`;
              if (m.role === "user") {
                return <UserMessageBubble key={key} message={m} locale={locale} />;
              }
              if (m.role === "system") {
                return (
                  <article
                    key={key}
                    data-t3-role="system"
                    className="rounded-xl border border-surface-border bg-inset/70 px-3.5 py-2 text-caption text-muted-foreground"
                  >
                    <Markdown source={m.text} wide />
                  </article>
                );
              }

              const runId = m.run_id;
              const runWork = runId && !renderedWorkRuns.has(runId) ? grouped.workByRun.get(runId) : undefined;
              if (runId && runWork) renderedWorkRuns.add(runId);

              const isLastForRun = runId ? grouped.lastAssistantIdxByRun.get(runId) === idx : false;
              const runPlans = isLastForRun && runId ? grouped.plansByRun.get(runId) : undefined;
              if (runId && runPlans) renderedPlanRuns.add(runId);

              const runDiff = isLastForRun && runId ? grouped.diffByRun.get(runId) : undefined;
              if (runId && runDiff) renderedDiffRuns.add(runId);

              return (
                <div key={key} className="min-w-0 space-y-2.5">
                  {runWork && runWork.length > 0 && (
                    <WorkLogGroup
                      items={runWork}
                      active={Boolean(m.streaming || (runId && activeRunIds.has(runId)))}
                      liveActivity={projection.live_activity}
                      startedAt={projection.active_run_started_at}
                      locale={locale}
                    />
                  )}
                  <AssistantMessageBlock message={m} locale={locale} />
                  {runPlans?.map((plan) => (
                    <PlanCard key={plan.id} plan={plan} locale={locale} />
                  ))}
                  {runDiff && <TurnDiffSummary diff={runDiff} locale={locale} />}
                </div>
              );
            })
          )}

          {Array.from(grouped.workByRun.entries())
            .filter(([runId]) => !renderedWorkRuns.has(runId))
            .map(([runId, items]) => (
              <WorkLogGroup
                key={`tail-work-${runId}`}
                items={items}
                active={isRunning}
                liveActivity={projection.live_activity}
                startedAt={projection.active_run_started_at}
                locale={locale}
              />
            ))}

          {Array.from(grouped.plansByRun.entries())
            .filter(([runId]) => !renderedPlanRuns.has(runId))
            .flatMap(([, plans]) => plans)
            .map((plan) => (
              <PlanCard key={`tail-plan-${plan.id}`} plan={plan} locale={locale} />
            ))}

          {Array.from(grouped.diffByRun.entries())
            .filter(([runId]) => !renderedDiffRuns.has(runId))
            .map(([, diff]) => (
              <TurnDiffSummary key={`tail-diff-${diff.run_id}`} diff={diff} locale={locale} />
            ))}

          {isRunning &&
            grouped.workByRun.size === 0 &&
            projection.live_activity && (
              <WorkLogGroup
                items={[]}
                active
                liveActivity={projection.live_activity}
                startedAt={projection.active_run_started_at}
                locale={locale}
              />
            )}

          {showOptimistic && optimisticMessage && (
            <UserMessageBubble
              message={{ role: "user", text: optimisticMessage }}
              locale={locale}
              sending
            />
          )}
        </div>
      </div>

      {!pinnedToBottom && (
        <JumpToLatestButton
          onClick={jumpToLatest}
          icon={<ArrowDown size={12} aria-hidden="true" />}
          label={tr(locale, "回到底部", "Scroll to end")}
        />
      )}
    </div>
  );
}

function QuestionBlock({
  question,
  value,
  onChange,
  locale,
}: {
  question: T3UserInputQuestion;
  value: string;
  onChange: (next: string) => void;
  locale: Locale;
}) {
  const [selectedOpts, setSelectedOpts] = useState<string[]>([]);
  const [customText, setCustomText] = useState("");

  const emitCombined = (opts: string[], custom: string) => {
    if (question.multi_select) {
      const parts = [...opts, ...(custom.trim() ? [custom.trim()] : [])];
      onChange(parts.join("\n"));
    } else if (custom.trim()) {
      onChange(custom);
    } else {
      onChange(opts[0] ?? "");
    }
  };

  const selectedSet = new Set(
    selectedOpts.length > 0 || customText
      ? selectedOpts
      : question.multi_select
        ? value.split("\n").map((s) => s.trim()).filter(Boolean)
        : value
          ? [value]
          : [],
  );

  const toggle = (v: string) => {
    if (!question.multi_select) {
      const next = selectedSet.has(v) ? [] : [v];
      setSelectedOpts(next);
      setCustomText("");
      emitCombined(next, "");
      return;
    }
    const next = selectedSet.has(v)
      ? Array.from(selectedSet).filter((item) => item !== v)
      : [...Array.from(selectedSet), v];
    setSelectedOpts(next);
    emitCombined(next, customText);
  };

  const onCustomChange = (nextText: string) => {
    setCustomText(nextText);
    if (!question.multi_select) {
      setSelectedOpts([]);
      onChange(nextText);
    } else {
      emitCombined(Array.from(selectedSet), nextText);
    }
  };

  return (
    <div className="space-y-1.5">
      <div className="text-caption font-medium text-foreground">
        {question.header ? <span className="mr-1.5 text-info">[{question.header}]</span> : null}
        <span>{question.question}</span>
      </div>
      {question.options.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {question.options.map((opt, idx) => {
            const v = opt.value || opt.label;
            const active = selectedSet.has(v);
            return (
              <button
                key={`${question.id}-${idx}`}
                type="button"
                aria-pressed={active}
                onClick={() => toggle(v)}
                title={opt.description}
                className={cx(
                  "min-h-9 rounded-lg border px-2.5 py-1.5 text-left text-caption transition-colors pointer-coarse:min-h-11",
                  active
                    ? "border-info bg-info-tint text-foreground"
                    : "border-surface-border bg-surface text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                <span className="font-medium">{opt.label}</span>
                {opt.description && <span className="ml-1.5 text-[11px] opacity-75">{opt.description}</span>}
              </button>
            );
          })}
        </div>
      )}
      {(question.allow_custom_answer || question.options.length === 0) && (
        <input
          type="text"
          value={question.multi_select ? customText : selectedOpts.length > 0 ? "" : customText || value}
          onChange={(e) => onCustomChange(e.target.value)}
          placeholder={
            question.multi_select
              ? tr(locale, "补充其他回答（可与上方选项并存）…", "Add a custom answer (combined with selections)…")
              : tr(locale, "输入自定义回答…", "Type a custom answer…")
          }
          className={cx(
            "h-9 w-full rounded-lg border border-surface-border bg-surface px-2.5 text-caption text-foreground placeholder:text-faint-foreground",
            FOCUS_RING,
          )}
        />
      )}
    </div>
  );
}

function PendingRequestCard({
  req,
  locale,
  onRespond,
}: {
  req: T3PendingRequest;
  locale: Locale;
  onRespond: RespondFn;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [feedback, setFeedback] = useState("");
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const isUserInput = req.kind === "user_input" || req.questions.length > 0;
  const options = req.options.length > 0 ? req.options : defaultApprovals(locale);

  const submit = async (payload: { decision?: string; feedback?: string; answers?: Record<string, string> }) => {
    if (busy) return;
    setBusy(true);
    setError(null);
    const err = await onRespond({ request_id: req.id, ...payload });
    setBusy(false);
    if (err) setError(err);
  };

  return (
    <div
      data-testid="t3-pending-request"
      data-request-id={req.id}
      className="rounded-xl border border-warning/40 bg-surface p-3 text-caption shadow-hairline"
    >
      <div className="mb-2 flex items-center gap-2">
        {isUserInput ? (
          <HelpCircle size={14} className="shrink-0 text-info" aria-hidden="true" />
        ) : (
          <ShieldAlert size={14} className="shrink-0 text-warning" aria-hidden="true" />
        )}
        <Badge tone={isUserInput ? "info" : "warning"} size="sm">
          {isUserInput
            ? tr(locale, "待回答", "Question")
            : tr(locale, `待审批 · ${req.kind}`, `Approval · ${req.kind}`)}
        </Badge>
        {req.reason && <span className="truncate text-[11px] text-muted-foreground">{req.reason}</span>}
      </div>
      {req.prompt && (
        <div className="mb-2.5 rounded-lg border border-surface-border bg-inset/70 px-2.5 py-2">
          <Markdown source={req.prompt} wide />
        </div>
      )}
      {isUserInput ? (
        <div className="space-y-2.5">
          {req.questions.map((q) => (
            <QuestionBlock
              key={q.id}
              question={q}
              value={answers[q.id] ?? ""}
              onChange={(val) => setAnswers((prev) => ({ ...prev, [q.id]: val }))}
              locale={locale}
            />
          ))}
          <div className="flex flex-wrap items-center gap-2 pt-1">
            <button
              type="button"
              data-testid="t3-request-submit"
              disabled={busy || Object.values(answers).every((v) => !v.trim())}
              onClick={() => void submit({ answers })}
              className={cx(
                "inline-flex min-h-9 items-center gap-1.5 rounded-lg bg-primary px-3 text-caption font-medium text-primary-foreground hover:opacity-90 disabled:opacity-40 pointer-coarse:min-h-11",
                FOCUS_RING,
              )}
            >
              <Check size={13} aria-hidden="true" />
              <span>{tr(locale, "提交回答", "Submit")}</span>
            </button>
            <button
              type="button"
              data-testid="t3-request-dismiss"
              disabled={busy}
              onClick={() => void submit({ decision: "dismiss" })}
              className={cx(
                "inline-flex min-h-9 items-center gap-1 rounded-lg border border-surface-border bg-inset px-2.5 text-caption text-muted-foreground hover:bg-surface-hover hover:text-foreground disabled:opacity-40 pointer-coarse:min-h-11",
                FOCUS_RING,
              )}
            >
              <X size={12} aria-hidden="true" />
              <span>{tr(locale, "忽略", "Dismiss")}</span>
            </button>
          </div>
        </div>
      ) : (
        <div className="space-y-2">
          <input
            type="text"
            value={feedback}
            disabled={busy}
            onChange={(e) => setFeedback(e.target.value)}
            placeholder={tr(locale, "可选补充说明…", "Optional feedback…")}
            className={cx(
              "h-8 w-full rounded-lg border border-surface-border bg-inset px-2.5 text-caption text-foreground placeholder:text-faint-foreground",
              FOCUS_RING,
            )}
          />
          <div className="flex flex-wrap gap-2">
            {options.map((opt) => {
              const isDecline = opt.decision === "decline" || opt.decision === "cancel";
              return (
                <button
                  key={opt.decision}
                  type="button"
                  data-testid={`t3-decision-${opt.decision}`}
                  disabled={busy}
                  title={opt.warning}
                  onClick={() =>
                    void submit({
                      decision: opt.decision,
                      ...(feedback.trim() ? { feedback: feedback.trim() } : {}),
                    })
                  }
                  className={cx(
                    "inline-flex min-h-9 items-center gap-1.5 rounded-lg border px-3 text-caption font-medium transition-colors disabled:opacity-40 pointer-coarse:min-h-11",
                    isDecline
                      ? "border-destructive/40 bg-fail-tint text-destructive hover:opacity-90"
                      : opt.decision === "accept"
                        ? "border-primary bg-primary text-primary-foreground hover:opacity-90"
                        : "border-surface-border bg-inset text-foreground hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  <span>{opt.label}</span>
                </button>
              );
            })}
          </div>
        </div>
      )}
      {error && <p className="mt-1.5 text-micro text-destructive">{error}</p>}
    </div>
  );
}

export function T3PendingRequestsBar({
  requests,
  locale,
  onRespond,
}: {
  requests: T3PendingRequest[];
  locale: Locale;
  onRespond: RespondFn;
}) {
  if (requests.length === 0) return null;
  return (
    <div
      data-testid="t3-pending-requests"
      className="max-h-[42dvh] shrink-0 overflow-y-auto border-t border-surface-border bg-inset/90 px-3 py-2.5 sm:max-h-72 sm:px-6"
    >
      <div className="mx-auto max-w-3xl space-y-2">
        {requests.map((req) => (
          <PendingRequestCard key={req.id} req={req} locale={locale} onRespond={onRespond} />
        ))}
      </div>
    </div>
  );
}
