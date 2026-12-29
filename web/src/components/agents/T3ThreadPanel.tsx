import {
  AlertTriangle, ArrowDown, Bot, Check, ChevronDown, ChevronRight, Circle, ClipboardList,
  FileDiff, GitBranch, Globe, HelpCircle, ListChecks, Loader2, Paperclip, Search,
  ShieldAlert, Sparkles, Terminal, Wrench, X,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import {
  buildT3TimelineEntries, deriveT3StatusState,
  type T3MessageKind, type T3PendingRequest, type T3Plan,
  type T3ProjectionMessage, type T3RespondAnswerValue, type T3ThreadProjection,
  type T3TurnDiff, type T3UserInputQuestion, type T3WorkItem,
} from "../../agent-runtime/validators.ts";
import { formatDuration, relativeTime } from "../../format.ts";
import { tr, type Locale } from "../../i18n.ts";
import { Markdown } from "../missions/Markdown.tsx";
import { CopyTextButton, FOCUS_RING, JumpToLatestButton, ProgressBar, cx } from "../ui";
import { Badge } from "../ui/badge";
import { agentPhasePill } from "./agentConsoleHelpers";

type RespondFn = (payload: {
  request_id: string;
  decision?: string;
  feedback?: string;
  answers?: Record<string, T3RespondAnswerValue>;
}) => Promise<string | null>;

export interface QuestionAnswerDraft {
  selected: string[];
  customText: string;
}

const EMPTY_QUESTION_DRAFT: QuestionAnswerDraft = { selected: [], customText: "" };

export function toggleQuestionOption(
  draft: QuestionAnswerDraft,
  optionValue: string,
  multi: boolean,
): QuestionAnswerDraft {
  if (multi) {
    const exists = draft.selected.includes(optionValue);
    return {
      selected: exists
        ? draft.selected.filter((x) => x !== optionValue)
        : [...draft.selected, optionValue],
      customText: draft.customText,
    };
  }
  const exists = draft.selected.includes(optionValue);
  return { selected: exists ? [] : [optionValue], customText: "" };
}

export function updateQuestionCustomText(
  draft: QuestionAnswerDraft,
  nextText: string,
  multi: boolean,
): QuestionAnswerDraft {
  return multi
    ? { selected: draft.selected, customText: nextText }
    : { selected: [], customText: nextText };
}

export function serializeQuestionAnswers(
  questions: readonly T3UserInputQuestion[],
  drafts: Readonly<Record<string, QuestionAnswerDraft>>,
  supportsMultiSelectAnswers: boolean,
): Record<string, T3RespondAnswerValue> {
  const out: Record<string, T3RespondAnswerValue> = {};
  for (const q of questions) {
    const draft = Object.hasOwn(drafts, q.id) ? drafts[q.id] : undefined;
    if (!draft) continue;
    if (q.multi_select) {
      const trimmedCustom = draft.customText.trim();
      const items = trimmedCustom ? [...draft.selected, trimmedCustom] : [...draft.selected];
      if (items.length === 0) continue;
      Object.defineProperty(out, q.id, { value: supportsMultiSelectAnswers ? items : items.join("\n"), enumerable: true, configurable: true, writable: true });
    } else {
      const value = draft.customText.trim() || draft.selected[0] || "";
      if (!value) continue;
      Object.defineProperty(out, q.id, { value, enumerable: true, configurable: true, writable: true });
    }
  }
  return out;
}

const WORK_ICONS: Record<string, typeof Terminal> = {
  command_execution: Terminal, file_change: FileDiff, file_search: Search,
  web_search: Globe, reasoning: Sparkles, subagent: Bot, error: AlertTriangle,
};
const workIcon = (type: string) => (Object.hasOwn(WORK_ICONS, type) ? WORK_ICONS[type] : Wrench);
const workSummary = (item: T3WorkItem) => item.title || item.command || item.file_path || item.tool_name || item.type;
const parseIsoMs = (iso?: string): number | null => {
  const ms = iso ? Date.parse(iso) : NaN;
  return Number.isFinite(ms) ? ms : null;
};

const SURFACE_CARD = "min-w-0 rounded-xl border border-surface-border bg-surface shadow-hairline";
const INSET_CARD = "min-w-0 border border-surface-border bg-inset/60 text-caption";
const META_CHIP = "rounded-md border border-surface-border bg-inset px-2 py-0.5 text-[11px]";
const PRE_BOX = "rounded border border-surface-border bg-inset px-2.5 py-1.5 font-mono text-micro";
const FIELD_BOX = "w-full rounded-lg border border-surface-border px-2.5 text-caption text-foreground placeholder:text-faint-foreground";
const TOUCH_BTN = "inline-flex min-h-9 items-center gap-1.5 rounded-lg text-caption font-medium transition-colors disabled:opacity-40 max-sm:min-h-[44px] max-sm:min-w-[44px] pointer-coarse:min-h-[44px]";

const T3_MODE_LABELS: Record<string, [string, string]> = {
  "full-access": ["完全权限", "Full access"], "approval-required": ["需审批", "Ask"], ask: ["需审批", "Ask"],
  "read-only": ["只读", "Read-only"], default: ["默认模式", "Default"], plan: ["规划模式", "Plan"], auto: ["自动模式", "Auto"],
};
const T3_STATUS_LABELS: Record<string, [string, string]> = {
  running: ["运行中", "Working"], working: ["运行中", "Working"], starting: ["运行中", "Working"],
  preparing: ["运行中", "Working"], queued: ["运行中", "Working"], in_progress: ["运行中", "Working"],
  waiting: ["等待确认", "Needs input"], waiting_input: ["等待输入", "Needs input"],
  waiting_approval: ["等待审批", "Needs approval"], rate_limited: ["已限流", "Rate limited"],
  blocked: ["等待确认", "Needs input"],
  failed: ["执行失败", "Failed"], error: ["执行异常", "Error"],
  idle: ["待命", "Idle"], completed: ["待命", "Idle"],
  unknown: ["未知", "Unknown"],
};
const PLAN_STATUS_LABELS: Record<string, [string, string]> = {
  draft: ["草稿", "Draft"], active: ["进行中", "Active"], completed: ["已完成", "Completed"], superseded: ["已替代", "Superseded"],
};
const SYSTEM_KIND_LABELS: Record<T3MessageKind, [string, string]> = {
  delegated_completion: ["子任务回报", "Subagent report"], notification: ["后台通知", "Background notice"],
  scheduled: ["定时触发", "Scheduled"], system_trigger: ["系统事件", "System event"],
};
const mapLabel = (table: Record<string, [string, string]>, v: string | undefined, locale: Locale): string | null =>
  v ? (Object.hasOwn(table, v.toLowerCase()) ? tr(locale, table[v.toLowerCase()][0], table[v.toLowerCase()][1]) : v) : null;
export const localizeT3Mode = (mode: string | undefined, locale: Locale) => mapLabel(T3_MODE_LABELS, mode, locale);
export const localizeT3Status = (status: string | undefined, locale: Locale) => mapLabel(T3_STATUS_LABELS, status, locale);
const normalizeMatchText = (s: string): string => s.replace(/\s+/g, " ").trim();
const COPY_TOUCH = "inline-flex max-sm:[&_button]:min-h-[44px] max-sm:[&_button]:min-w-[44px] max-sm:[&_button]:justify-center";
function extractDelegatedTitle(src: string): string | null {
  const m = /delegated-task:\S+\s*\(/i.exec(src);
  if (!m) return null;
  const start = m.index + m[0].length;
  let depth = 1;
  for (let i = start; i < src.length; i += 1) {
    if (src[i] === "(") depth += 1;
    else if (src[i] === ")") {
      depth -= 1;
      if (depth === 0) return src.slice(start, i).trim() || null;
    }
  }
  const rest = src.slice(start).split(" in child thread")[0]?.trim();
  return rest || null;
}

function formatSystemSummary(message: T3ProjectionMessage, locale: Locale): string {
  const raw = (message.title || message.text.split("\n").find((l) => l.trim())?.trim() || "").trim();
  if (/^Background task completed\.?$/i.test(raw)) return tr(locale, "后台任务已完成", "Background task completed");
  if (!raw || /delegated-task:/i.test(raw) || /^Delegated task node:/i.test(raw)) {
    const src = `${message.text.split("\n")[0] ?? ""}\n${raw}`;
    const extracted = extractDelegatedTitle(src);
    if (extracted) return extracted;
    if (message.kind === "delegated_completion" || /^Delegated task node:/i.test(raw)) {
      return tr(locale, "子任务已完成回报", "Subagent task completed");
    }
  }
  return raw;
}
export type T3OptimisticMessage = string | { text: string; sentAtMs: number } | null | undefined;
const approvalTone = (d: string) =>
  d === "decline" || d === "cancel" ? "border-destructive/40 bg-fail-tint text-destructive hover:opacity-90"
    : d === "accept" ? "border-primary bg-primary text-primary-foreground hover:opacity-90"
      : "border-surface-border bg-inset text-foreground hover:bg-surface-hover";

function useElapsedLabel(startedAt?: string, active = false): string | null {
  const startMs = parseIsoMs(startedAt);
  const [now, setNow] = useState<number | null>(null);
  useEffect(() => {
    if (!active || startMs === null) return;
    setNow(Date.now());
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [active, startMs]);
  return active && startMs !== null && now !== null ? formatDuration(Math.max(0, now - startMs)) : null;
}

const Chevron = ({ open, size = 12, className = "text-faint-foreground" }: { open: boolean; size?: number; className?: string }) =>
  open ? <ChevronDown size={size} className={cx("shrink-0", className)} aria-hidden="true" />
    : <ChevronRight size={size} className={cx("shrink-0", className)} aria-hidden="true" />;

const DiffCounts = ({ add, del, className }: { add?: number; del?: number; className?: string }) => (
  <span className={cx("tnum flex shrink-0 items-center gap-1 font-mono text-micro", className)}>
    {add !== undefined && <span className="text-success">+{add}</span>}
    {del !== undefined && <span className="text-destructive">-{del}</span>}
  </span>
);

function FoldableMarkdown({ source, foldable, maxHeightClass, expandLabel, collapseLabel }: {
  source: string; foldable: boolean; maxHeightClass: string; expandLabel: string; collapseLabel: string;
}) {
  const [expanded, setExpanded] = useState(false);
  return (
    <>
      <div className={cx("relative", foldable && !expanded && `${maxHeightClass} overflow-hidden`)}>
        <Markdown source={source} wide />
        {foldable && !expanded && <div className="pointer-events-none absolute inset-x-0 bottom-0 h-14 bg-gradient-to-t from-surface via-surface/85 to-transparent" />}
      </div>
      {foldable && (
        <button type="button" onClick={() => setExpanded((v) => !v)} className={cx("mt-1.5 inline-flex items-center text-caption font-medium text-info hover:underline max-sm:min-h-[44px] max-sm:px-2", FOCUS_RING)}>
          {expanded ? collapseLabel : expandLabel}
        </button>
      )}
    </>
  );
}

function WorkItemRow({ item, locale }: { item: T3WorkItem; locale: Locale }) {
  const [expanded, setExpanded] = useState(false);
  const Icon = workIcon(item.type);
  const hasDetail = Boolean(item.detail || (item.command && item.title && item.command !== item.title));
  const isRunning = item.status === "running" || item.status === "in_progress";
  const isError = item.type === "error" || item.status === "error" || item.status === "failed" || (item.exit_code !== undefined && item.exit_code !== 0);
  return (
    <div className="min-w-0 rounded-md border border-transparent hover:border-surface-border hover:bg-surface/60">
      <button type="button" disabled={!hasDetail} aria-expanded={hasDetail ? expanded : undefined} onClick={() => hasDetail && setExpanded((v) => !v)}
        className={cx("flex w-full min-w-0 items-center gap-2 px-2 py-1 text-left text-caption max-sm:min-h-[44px]", hasDetail ? "cursor-pointer" : "cursor-default", FOCUS_RING)}>
        {hasDetail ? <Chevron open={expanded} size={11} /> : <span className="inline-block w-[11px] shrink-0" aria-hidden="true" />}
        <Icon size={12} aria-hidden="true" className={cx("shrink-0", isError ? "text-destructive" : isRunning ? "text-info" : "text-muted-foreground")} />
        <span className={cx("min-w-0 flex-1 truncate", isError ? "text-destructive" : "text-foreground")}>{workSummary(item)}</span>
        {item.type === "file_change" && (item.additions !== undefined || item.deletions !== undefined) && <DiffCounts add={item.additions} del={item.deletions} />}
        {item.exit_code !== undefined && item.exit_code !== 0 && (
          <span className="tnum shrink-0 rounded bg-fail-tint px-1 py-px font-mono text-[10px] text-destructive">{tr(locale, `退出 ${item.exit_code}`, `exit ${item.exit_code}`)}</span>
        )}
        {isRunning ? <Loader2 size={11} className="shrink-0 animate-spin text-info" aria-hidden="true" />
          : isError ? <X size={11} className="shrink-0 text-destructive" aria-hidden="true" />
            : <Check size={11} className="shrink-0 text-success" aria-hidden="true" />}
      </button>
      {expanded && hasDetail && (
        <div className="space-y-1.5 px-7 pb-2 pt-0.5">
          {item.command && item.command !== item.title && <pre className={cx(PRE_BOX, "overflow-x-auto text-foreground")}><code>$ {item.command}</code></pre>}
          {item.detail && <pre className={cx(PRE_BOX, "max-h-60 overflow-auto leading-relaxed text-muted-foreground whitespace-pre-wrap break-words")}><code>{item.detail}</code></pre>}
        </div>
      )}
    </div>
  );
}

function WorkLogGroup({ items, active, liveActivity, startedAt, locale }: {
  items: T3WorkItem[]; active: boolean; liveActivity?: string; startedAt?: string; locale: Locale;
}) {
  const [open, setOpen] = useState(false);
  const current = items[items.length - 1];
  const elapsed = useElapsedLabel(current?.started_at ?? startedAt, active);
  const uniqueTypes = useMemo(() => Array.from(new Set(items.map((i) => i.type))).slice(0, 3), [items]);
  const spanDuration = useMemo(() => {
    if (active || items.length === 0) return null;
    const first = parseIsoMs(items[0]?.started_at), last = parseIsoMs(items[items.length - 1]?.completed_at);
    return first !== null && last !== null && last > first ? formatDuration(last - first) : null;
  }, [active, items]);
  const CurrentIcon = current ? workIcon(current.type) : Sparkles;

  return (
    <div data-testid="t3-work-log" className={cx(INSET_CARD, "rounded-xl")}>
      <button type="button" aria-expanded={open} onClick={() => setOpen((v) => !v)}
        className={cx("flex w-full min-w-0 items-center gap-2 rounded-xl px-3 py-2 text-left transition-colors hover:bg-surface-hover/60 max-sm:min-h-[44px] pointer-coarse:min-h-[44px]", FOCUS_RING)}>
        <Chevron open={open} size={13} className="text-muted-foreground" />
        {active ? (
          <>
            <Loader2 size={13} className="shrink-0 animate-spin text-info" aria-hidden="true" />
            <CurrentIcon size={13} className="shrink-0 text-muted-foreground" aria-hidden="true" />
            <span className="shimmer-text bui-shimmer-text min-w-0 flex-1 truncate font-medium text-foreground">
              {current ? workSummary(current) : liveActivity || tr(locale, "正在思考…", "Working…")}
            </span>
            {items.length > 0 && <span className="tnum shrink-0 text-micro text-muted-foreground">{tr(locale, `${items.length} 步`, `${items.length} steps`)}</span>}
            {elapsed && <span className="tnum shrink-0 font-mono text-micro text-muted-foreground">{elapsed}</span>}
          </>
        ) : (
          <>
            <span className="flex shrink-0 items-center gap-1 text-muted-foreground" aria-hidden="true">
              {uniqueTypes.map((t) => { const I = workIcon(t); return <I key={t} size={12} />; })}
            </span>
            <span className="min-w-0 flex-1 truncate font-medium text-muted-foreground">
              {tr(locale, `已完成 ${items.length} 步 · 展开过程`, `Worked · ${items.length} steps`)}
            </span>
            {spanDuration && <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">{spanDuration}</span>}
          </>
        )}
      </button>
      {open && items.length > 0 && (
        <div className="space-y-0.5 border-t border-surface-border px-2 py-1.5">
          {items.map((item) => <WorkItemRow key={item.id} item={item} locale={locale} />)}
        </div>
      )}
    </div>
  );
}

function PlanCard({ plan, locale }: { plan: T3Plan; locale: Locale }) {
  if (plan.kind === "todo_list") {
    const steps = plan.steps ?? [];
    const done = steps.filter((s) => s.status === "completed" || s.status === "done").length;
    return (
      <div data-testid="t3-plan-card" data-plan-kind="todo_list" className={cx(SURFACE_CARD, "p-3")}>
        <div className="flex items-center gap-2">
          <ListChecks size={14} className="shrink-0 text-info" aria-hidden="true" />
          <span className="min-w-0 flex-1 truncate text-caption font-semibold text-foreground">{plan.title || tr(locale, "任务清单", "Checklist")}</span>
          <span className="tnum shrink-0 font-mono text-micro text-muted-foreground">{done}/{steps.length}</span>
        </div>
        {steps.length > 0 && <ProgressBar pct={Math.round((done / steps.length) * 100)} fillClass="bg-success" trackClass="mt-2 h-1 bg-inset" />}
        <ul className="mt-2.5 space-y-1.5 text-caption">
          {steps.map((s, idx) => {
            const isDone = s.status === "completed" || s.status === "done";
            const isActive = s.status === "in_progress" || s.status === "running";
            return (
              <li key={s.id ?? idx} className="flex items-start gap-2">
                {isDone ? <Check size={13} className="mt-0.5 shrink-0 text-success" aria-hidden="true" />
                  : isActive ? <Loader2 size={13} className="mt-0.5 shrink-0 animate-spin text-info" aria-hidden="true" />
                    : <Circle size={12} className="mt-0.5 shrink-0 text-faint-foreground" aria-hidden="true" />}
                <span className={cx("min-w-0 flex-1", isDone ? "text-muted-foreground line-through" : "text-foreground")}>{s.text}</span>
              </li>
            );
          })}
        </ul>
      </div>
    );
  }
  const md = plan.markdown ?? "";
  return (
    <div data-testid="t3-plan-card" data-plan-kind="proposed_plan" className={cx(SURFACE_CARD, "p-3.5")}>
      <div className="mb-2 flex items-center gap-2">
        <ClipboardList size={14} className="shrink-0 text-info" aria-hidden="true" />
        <span className="min-w-0 flex-1 truncate text-caption font-semibold text-foreground">{plan.title || tr(locale, "执行计划", "Proposed Plan")}</span>
        {plan.status && (
          <Badge tone="info" size="sm">
            {Object.hasOwn(PLAN_STATUS_LABELS, plan.status) ? tr(locale, PLAN_STATUS_LABELS[plan.status][0], PLAN_STATUS_LABELS[plan.status][1]) : plan.status}
          </Badge>
        )}
      </div>
      <FoldableMarkdown source={md} foldable={md.length > 900} maxHeightClass="max-h-64"
        expandLabel={tr(locale, "展开完整计划", "Show full plan")} collapseLabel={tr(locale, "收起计划", "Collapse plan")} />
    </div>
  );
}

function TurnDiffSummary({ diff, locale }: { diff: T3TurnDiff; locale: Locale }) {
  const [open, setOpen] = useState(false);
  const hasFiles = Boolean(diff.files && diff.files.length > 0);
  return (
    <div data-testid="t3-turn-diff" className={cx(INSET_CARD, "rounded-lg")}>
      <button type="button" disabled={!hasFiles} aria-expanded={hasFiles ? open : undefined} onClick={() => hasFiles && setOpen((v) => !v)}
        className={cx("flex w-full min-w-0 items-center gap-2 rounded-lg px-3 py-1.5 text-left max-sm:min-h-[44px] pointer-coarse:min-h-[44px]", hasFiles ? "cursor-pointer hover:bg-surface-hover/60" : "cursor-default", FOCUS_RING)}>
        <FileDiff size={13} className="shrink-0 text-muted-foreground" aria-hidden="true" />
        <span className="min-w-0 flex-1 truncate text-muted-foreground">{tr(locale, `本轮变更 ${diff.files_count} 个文件`, `${diff.files_count} files changed`)}</span>
        <DiffCounts add={diff.additions} del={diff.deletions} className="gap-1.5 font-medium" />
        {hasFiles && <Chevron open={open} />}
      </button>
      {open && diff.files && (
        <ul className="divide-y divide-surface-border border-t border-surface-border px-3 py-1 font-mono text-micro">
          {diff.files.map((f) => (
            <li key={f.path} className="flex items-center gap-2 py-1">
              <span className="min-w-0 flex-1 truncate text-foreground" title={f.path}>{f.path}</span>
              <DiffCounts add={f.additions} del={f.deletions} />
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function SystemEventRow({ message, locale }: { message: T3ProjectionMessage; locale: Locale }) {
  const [open, setOpen] = useState(false);
  const labelPair = message.kind && Object.hasOwn(SYSTEM_KIND_LABELS, message.kind) ? SYSTEM_KIND_LABELS[message.kind] : SYSTEM_KIND_LABELS.system_trigger;
  const firstLine = formatSystemSummary(message, locale);
  const rawBody = message.text.trim();
  const hasMore = rawBody.length > 0 && (rawBody !== (message.title || "").trim() || rawBody.includes("\n")) && rawBody !== firstLine;
  const tsMs = parseIsoMs(message.created_at ?? message.updated_at);
  return (
    <article data-t3-role="system" data-t3-kind={message.kind ?? "system"} className={cx(INSET_CARD, "rounded-xl")}>
      <button type="button" disabled={!hasMore} aria-expanded={hasMore ? open : undefined} onClick={() => hasMore && setOpen((v) => !v)}
        className={cx("flex w-full min-w-0 items-center gap-2 rounded-xl px-3 py-2 text-left max-sm:min-h-[44px] pointer-coarse:min-h-[44px]", hasMore ? "cursor-pointer hover:bg-surface-hover/60" : "cursor-default", FOCUS_RING)}>
        {hasMore ? <Chevron open={open} size={12} /> : <span className="inline-block w-[12px] shrink-0" aria-hidden="true" />}
        <Badge tone="neutral" size="sm" className="shrink-0">{tr(locale, labelPair[0], labelPair[1])}</Badge>
        <span className="min-w-0 flex-1 truncate text-muted-foreground">{firstLine}</span>
        {tsMs !== null && <span className="tnum shrink-0 text-micro text-faint-foreground">{relativeTime(tsMs, locale)}</span>}
      </button>
      {open && hasMore && (
        <div className="border-t border-surface-border px-3.5 py-2.5 text-caption text-muted-foreground">
          <Markdown source={message.text} wide />
        </div>
      )}
    </article>
  );
}

function UserMessageBubble({ message, locale, sending = false }: { message: T3ProjectionMessage; locale: Locale; sending?: boolean }) {
  const isTall = message.text.length > 900 || message.text.split("\n").length > 14;
  const tsMs = parseIsoMs(message.created_at ?? message.updated_at);
  return (
    <article data-t3-role="user" data-t3-optimistic={sending ? "true" : undefined}
      className={cx("group ml-auto flex max-w-[85%] flex-col items-end sm:max-w-[78%]", sending && "opacity-80")}>
      <div className="w-fit max-w-full min-w-0 rounded-2xl border border-surface-border bg-inset px-3.5 py-2.5 shadow-hairline">
        {message.attachments && message.attachments.length > 0 && (
          <div className={cx("flex flex-wrap gap-1.5", message.text && "mb-2")}>
            {message.attachments.map((att, idx) => (
              <span key={`${att.name}-${idx}`} className="inline-flex max-w-full items-center gap-1 rounded-md border border-surface-border bg-surface px-2 py-0.5 text-micro text-muted-foreground">
                <Paperclip size={11} className="shrink-0" aria-hidden="true" /><span className="truncate">{att.name}</span>
              </span>
            ))}
          </div>
        )}
        {message.text && (
          <FoldableMarkdown source={message.text} foldable={isTall} maxHeightClass="max-h-72"
            expandLabel={tr(locale, "展开全文", "Show more")} collapseLabel={tr(locale, "收起", "Show less")} />
        )}
      </div>
      <div className="mt-1 flex items-center gap-2 px-1 text-micro text-faint-foreground">
        {sending && <span>{tr(locale, "发送中…", "Sending…")}</span>}
        {tsMs !== null && <span className="tnum">{relativeTime(tsMs, locale)}</span>}
        {!sending && (
          <span className={cx(COPY_TOUCH, "opacity-0 transition-opacity focus-within:opacity-100 group-hover:opacity-100")}>
            <CopyTextButton locale={locale} text={message.text} label={tr(locale, "复制", "Copy")} />
          </span>
        )}
      </div>
    </article>
  );
}

function AssistantMessageBlock({ message, locale }: { message: T3ProjectionMessage; locale: Locale }) {
  const tsMs = parseIsoMs(message.updated_at ?? message.created_at);
  return (
    <article data-t3-role="assistant" className="min-w-0 w-full space-y-2">
      <div className="min-w-0">
        <Markdown source={message.text} wide />
        {message.streaming && <span aria-hidden="true" className="ml-1 inline-block h-3.5 w-1.5 animate-pulse rounded-xs bg-info align-middle" />}
      </div>
      <div className="flex flex-wrap items-center gap-2 text-micro text-faint-foreground">
        {message.streaming && <Badge tone="info" dot live size="sm">{tr(locale, "输出中", "Streaming")}</Badge>}
        <span className={COPY_TOUCH}><CopyTextButton locale={locale} text={message.text} label={tr(locale, "复制", "Copy")} /></span>
        {tsMs !== null && <span className="tnum">{relativeTime(tsMs, locale)}</span>}
      </div>
    </article>
  );
}

export function isOptimisticPending(
  optimistic: T3OptimisticMessage,
  messages: readonly T3ProjectionMessage[],
): string | null {
  const raw = typeof optimistic === "string" ? optimistic : optimistic?.text ?? "";
  const text = normalizeMatchText(raw);
  if (!text) return null;
  const sentAtMs = typeof optimistic === "object" && optimistic !== null ? optimistic.sentAtMs : null;
  const prefix = text.length > 200 ? text.slice(0, 200) : null;
  const matched = messages.some((m) => {
    if (m.role !== "user") return false;
    const mt = normalizeMatchText(m.text);
    return mt === text || (prefix !== null && mt.startsWith(prefix));
  });
  if (matched) return null;
  if (sentAtMs !== null) {
    const newerAssistant = messages.some((m) => {
      if (m.role !== "assistant") return false;
      const ms = parseIsoMs(m.created_at ?? m.updated_at);
      return ms !== null && ms > sentAtMs;
    });
    if (newerAssistant) return null;
  }
  return raw.trim();
}

export function T3TimelineView({ projection, locale, optimisticMessage, showMetaBar = true }: {
  projection: T3ThreadProjection; locale: Locale; optimisticMessage?: T3OptimisticMessage; showMetaBar?: boolean;
}) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const [pinnedToBottom, setPinnedToBottom] = useState(true);
  const lastLen = projection.messages[projection.messages.length - 1]?.text.length ?? 0;
  const workCount = projection.work_items?.length ?? 0;
  const t3State = useMemo(() => deriveT3StatusState(projection), [projection]);
  const isRunning = t3State.kind === "working";
  const pendingOptimistic = useMemo(
    () => isOptimisticPending(optimisticMessage, projection.messages),
    [optimisticMessage, projection.messages],
  );
  const entries = useMemo(
    () => buildT3TimelineEntries(projection, isRunning),
    [projection, isRunning],
  );

  useEffect(() => {
    const el = scrollRef.current;
    if (el && pinnedToBottom) el.scrollTop = el.scrollHeight;
  }, [pinnedToBottom, entries.length, lastLen, workCount, projection.plans?.length, projection.turn_diffs?.length, pendingOptimistic, projection.live_activity, isRunning]);

  const handleScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    const nearBottom = el.scrollHeight - el.scrollTop - el.clientHeight <= 64;
    setPinnedToBottom((prev) => (prev === nearBottom ? prev : nearBottom));
  };
  const jumpToLatest = () => { setPinnedToBottom(true); if (scrollRef.current) scrollRef.current.scrollTop = scrollRef.current.scrollHeight; };

  const workMeta = { liveActivity: projection.live_activity, startedAt: projection.active_run_started_at, locale };
  const lastEntry = entries[entries.length - 1];
  const lastIsActive =
    (lastEntry?.kind === "work_group" && lastEntry.active) ||
    (lastEntry?.kind === "message" && Boolean(lastEntry.message.streaming));
  const fallbackLiveLabel =
    projection.live_activity ||
    (t3State.subagents > 0
      ? tr(locale, `${t3State.subagents} 个子代理运行中`, `${t3State.subagents} subagents running`)
      : t3State.backgroundTasks > 0
        ? tr(locale, `等待 ${t3State.backgroundTasks} 个后台任务`, `Waiting on ${t3State.backgroundTasks} background task(s)`)
        : tr(locale, "正在思考…", "Working…"));
  const modeChips = [localizeT3Mode(projection.interaction_mode, locale), localizeT3Mode(projection.runtime_mode, locale)].filter(Boolean) as string[];
  const phasePill = projection.agent_phase ? agentPhasePill(projection.agent_phase, locale) : null;
  const statusLabel = phasePill ? phasePill.label : localizeT3Status(projection.status, locale);
  const hasMeta = showMetaBar && Boolean(projection.model || projection.branch || modeChips.length > 0 || statusLabel);

  return (
    <div className="relative h-full min-h-0 w-full bg-background">
      <div ref={scrollRef} onScroll={handleScroll} data-testid="t3-thread-timeline" className="absolute inset-0 overflow-y-auto px-3 py-4 sm:px-6">
        <div className="mx-auto flex w-full max-w-3xl flex-col gap-4 pb-6">
          {projection.omitted_messages !== undefined && projection.omitted_messages > 0 && (
            <div className="mx-auto rounded-full border border-surface-border bg-inset px-3 py-1 text-micro text-muted-foreground">
              {tr(locale, `已省略较早的 ${projection.omitted_messages} 条消息`, `${projection.omitted_messages} earlier messages omitted`)}
            </div>
          )}
          {hasMeta && (
            <div className="flex flex-wrap items-center gap-1.5 text-micro text-muted-foreground">
              {projection.model && <span className={cx(META_CHIP, "font-mono text-foreground")}>{projection.model}</span>}
              {projection.branch && <span className={cx(META_CHIP, "inline-flex items-center gap-1 font-mono")}><GitBranch size={11} aria-hidden="true" /><span>{projection.branch}</span></span>}
              {modeChips.map((m) => <span key={m} className={META_CHIP}>{m}</span>)}
              {phasePill ? (
                <Badge tone={phasePill.tone} dot live={phasePill.live} size="sm" data-agent-phase={projection.agent_phase}>
                  {phasePill.label}
                </Badge>
              ) : (
                statusLabel && <span className="px-1 text-muted-foreground">{statusLabel}</span>
              )}
            </div>
          )}
          {projection.error && <div className="rounded-xl border border-destructive/35 bg-fail-tint/60 px-3.5 py-2.5 text-caption text-destructive">{projection.error}</div>}
          {entries.length === 0 && !pendingOptimistic && !isRunning ? (
            <p className="py-12 text-center text-caption text-muted-foreground">{tr(locale, "暂无对话记录，可在下方直接发送指令。", "No messages yet. Send a message below.")}</p>
          ) : (
            entries.map((entry) => {
              if (entry.kind === "message") {
                const m = entry.message;
                if (m.role === "user") return <UserMessageBubble key={entry.key} message={m} locale={locale} />;
                if (m.role === "system") return <SystemEventRow key={entry.key} message={m} locale={locale} />;
                return <AssistantMessageBlock key={entry.key} message={m} locale={locale} />;
              }
              if (entry.kind === "work_group") {
                return <WorkLogGroup key={entry.key} items={entry.items} active={entry.active} {...workMeta} />;
              }
              if (entry.kind === "plan") {
                return <PlanCard key={entry.key} plan={entry.plan} locale={locale} />;
              }
              return <TurnDiffSummary key={entry.key} diff={entry.diff} locale={locale} />;
            })
          )}
          {pendingOptimistic && <UserMessageBubble message={{ role: "user", text: pendingOptimistic }} locale={locale} sending />}
          {isRunning && !lastIsActive && <WorkLogGroup items={[]} active {...workMeta} liveActivity={fallbackLiveLabel} />}
        </div>
      </div>
      {!pinnedToBottom && <JumpToLatestButton onClick={jumpToLatest} icon={<ArrowDown size={12} aria-hidden="true" />} label={tr(locale, "回到底部", "Scroll to end")} />}
    </div>
  );
}

function QuestionBlock({ question, draft, onChange, locale }: {
  question: T3UserInputQuestion;
  draft: QuestionAnswerDraft;
  onChange: (next: QuestionAnswerDraft) => void;
  locale: Locale;
}) {
  const multi = Boolean(question.multi_select);
  const selectedSet = new Set(draft.selected);

  return (
    <div className="space-y-1.5">
      <div className="text-caption font-medium text-foreground">
        {question.header && <span className="mr-1.5 text-info">[{question.header}]</span>}<span>{question.question}</span>
      </div>
      {question.options.length > 0 && (
        <div className="flex flex-wrap gap-1.5">
          {question.options.map((opt, idx) => {
            const v = opt.value || opt.label, active = selectedSet.has(v);
            return (
              <button key={`${question.id}-${idx}`} type="button" aria-pressed={active} onClick={() => onChange(toggleQuestionOption(draft, v, multi))} title={opt.description}
                className={cx("min-h-9 rounded-lg border px-2.5 py-1.5 text-left text-caption transition-colors pointer-coarse:min-h-11",
                  active ? "border-info bg-info-tint text-foreground" : "border-surface-border bg-surface text-muted-foreground hover:bg-surface-hover hover:text-foreground", FOCUS_RING)}>
                <span className="font-medium">{opt.label}</span>
                {opt.description && <span className="ml-1.5 text-[11px] opacity-75">{opt.description}</span>}
              </button>
            );
          })}
        </div>
      )}
      {(question.allow_custom_answer || question.options.length === 0) && (
        <input type="text" value={draft.customText} onChange={(e) => onChange(updateQuestionCustomText(draft, e.target.value, multi))}
          placeholder={multi ? tr(locale, "补充其他回答（可与上方选项并存）…", "Add a custom answer (combined with selections)…") : tr(locale, "输入自定义回答…", "Type a custom answer…")}
          className={cx(FIELD_BOX, "h-9 bg-surface", FOCUS_RING)} />
      )}
    </div>
  );
}

function PendingRequestCard({ req, locale, onRespond, supportsMultiSelectAnswers = false }: {
  req: T3PendingRequest;
  locale: Locale;
  onRespond: RespondFn;
  supportsMultiSelectAnswers?: boolean;
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [feedback, setFeedback] = useState("");
  const [drafts, setDrafts] = useState<Record<string, QuestionAnswerDraft>>({});
  const isUserInput = req.kind === "user_input" || req.questions.length > 0;
  const serializedAnswers = useMemo(
    () => serializeQuestionAnswers(req.questions, drafts, supportsMultiSelectAnswers),
    [req.questions, drafts, supportsMultiSelectAnswers],
  );
  const hasAnyAnswer = Object.keys(serializedAnswers).length > 0;

  const submit = async (payload: {
    decision?: string;
    feedback?: string;
    answers?: Record<string, T3RespondAnswerValue>;
  }) => {
    if (busy) return;
    setBusy(true); setError(null);
    const err = await onRespond({ request_id: req.id, ...payload });
    setBusy(false);
    if (err) setError(err);
  };

  return (
    <div data-testid="t3-pending-request" data-request-id={req.id} className={cx(SURFACE_CARD, "border-warning/40 p-3 text-caption")}>
      <div className="mb-2 flex items-center gap-2">
        {isUserInput ? <HelpCircle size={14} className="shrink-0 text-info" aria-hidden="true" /> : <ShieldAlert size={14} className="shrink-0 text-warning" aria-hidden="true" />}
        <Badge tone={isUserInput ? "info" : "warning"} size="sm">{isUserInput ? tr(locale, "待回答", "Question") : tr(locale, `待审批 · ${req.kind}`, `Approval · ${req.kind}`)}</Badge>
        {req.reason && <span className="truncate text-[11px] text-muted-foreground">{req.reason}</span>}
      </div>
      {req.prompt && <div className="mb-2.5 rounded-lg border border-surface-border bg-inset/70 px-2.5 py-2"><Markdown source={req.prompt} wide /></div>}
      {isUserInput ? (
        <div className="space-y-2.5">
          {req.questions.map((q) => (
            <QuestionBlock
              key={q.id}
              question={q}
              draft={Object.hasOwn(drafts, q.id) ? drafts[q.id] : EMPTY_QUESTION_DRAFT}
              onChange={(next) => setDrafts((prev) => ({ ...prev, [q.id]: next }))}
              locale={locale}
            />
          ))}
          <div className="flex flex-wrap items-center gap-2 pt-1">
            <button type="button" data-testid="t3-request-submit" disabled={busy || !hasAnyAnswer} onClick={() => void submit({ answers: serializedAnswers })}
              className={cx(TOUCH_BTN, "bg-primary px-3 text-primary-foreground hover:opacity-90", FOCUS_RING)}><Check size={13} aria-hidden="true" /><span>{tr(locale, "提交回答", "Submit")}</span></button>
            <button type="button" data-testid="t3-request-dismiss" disabled={busy} onClick={() => void submit({ decision: "dismiss" })}
              className={cx(TOUCH_BTN, "border border-surface-border bg-inset px-2.5 font-normal text-muted-foreground hover:bg-surface-hover hover:text-foreground", FOCUS_RING)}><X size={12} aria-hidden="true" /><span>{tr(locale, "忽略", "Dismiss")}</span></button>
          </div>
        </div>
      ) : req.options.length > 0 ? (
        <div className="space-y-2">
          <input type="text" value={feedback} disabled={busy} onChange={(e) => setFeedback(e.target.value)}
            placeholder={tr(locale, "可选补充说明…", "Optional feedback…")} className={cx(FIELD_BOX, "h-8 bg-inset", FOCUS_RING)} />
          <div className="flex flex-wrap gap-2">
            {req.options.map((opt) => (
              <button key={opt.decision} type="button" data-testid={`t3-decision-${opt.decision}`} disabled={busy} title={opt.warning}
                onClick={() => void submit({ decision: opt.decision, ...(feedback.trim() ? { feedback: feedback.trim() } : {}) })}
                className={cx(TOUCH_BTN, "border px-3", approvalTone(opt.decision), FOCUS_RING)}><span>{opt.label}</span></button>
            ))}
          </div>
        </div>
      ) : (
        <p data-testid="t3-approval-readonly-notice" className="text-micro text-muted-foreground">
          {tr(
            locale,
            "服务端未返回可执行的审批选项，仅只读展示；请在源端 T3 Code 会话中处理此请求。",
            "Read-only: the server did not provide actionable approval options. Handle this request in the source T3 Code session.",
          )}
        </p>
      )}
      {error && <p className="mt-1.5 text-micro text-destructive">{error}</p>}
    </div>
  );
}

export function T3PendingRequestsBar({ requests, locale, onRespond, supportsMultiSelectAnswers = false }: {
  requests: T3PendingRequest[];
  locale: Locale;
  onRespond: RespondFn;
  supportsMultiSelectAnswers?: boolean;
}) {
  if (requests.length === 0) return null;
  return (
    <div data-testid="t3-pending-requests" className="max-h-[42dvh] shrink-0 overflow-y-auto border-t border-surface-border bg-inset/90 px-3 py-2.5 sm:max-h-72 sm:px-6">
      <div className="mx-auto max-w-3xl space-y-2">
        {requests.map((req) => (
          <PendingRequestCard
            key={req.id}
            req={req}
            locale={locale}
            onRespond={onRespond}
            supportsMultiSelectAnswers={supportsMultiSelectAnswers}
          />
        ))}
      </div>
    </div>
  );
}
