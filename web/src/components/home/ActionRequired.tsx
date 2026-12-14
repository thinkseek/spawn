import {
  ArrowRight,
  ChevronDown,
  ChevronUp,
  CircleAlert,
  CircleCheck,
  Flag,
  Info,
  SendHorizontal,
  ShieldQuestion,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";

import { postApprovalAct, postResume } from "../../api";
import {
  actVerdict,
  kindText,
  probeWritable,
  textActBody,
  type ApprovalKind,
} from "../../approvals";
import { chainFromAlertAction } from "../../causalTrace.ts";
import { useDelayedStatus } from "../../delayedStatus";
import {
  actionDestination,
  subjectWords,
  type ChoiceOption,
  type HomeActionItem,
  type HomeAgentSummary,
} from "../../homeModel";
import { newKey } from "../../input";
import { requestReplyFocus } from "../../replyFocus";
import { useShiftGuard } from "../../shiftGuard";
import { PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { HomeCard } from "../aui/HomeCard";
import { Button } from "../aui/kit";
import { CausalStatusBadge } from "../causal/CausalChain";
import { CopyCommand, ResumeButton } from "../missions/MissionActions";
import { FOCUS_RING, cx, sinceText, tr, useLocale, useNow } from "../ui";
import { TriageFolds, TriageRowActions, UndoToast, useAttentionTriage } from "./AttentionTriage";
import { TriageArmBar, TriageKeyHint, TriagePreview, useTriage } from "./TriagePanel";

type Probe = { state: "checking" } | { state: "yes" } | { state: "no"; reason: string };
type Outcome =
  | { state: "sending" }
  | { state: "done"; text: string }
  | { state: "failed"; error: string };

const HIDE_MS = 12_000;
const APPROVAL_KINDS: readonly ApprovalKind[] = [
  "choice",
  "permission",
  "yes_no",
  "confirm",
  "attention",
  "mission_halted",
];

function useProbes(targets: readonly string[]): Map<string, Probe> {
  const [probes, setProbes] = useState<Map<string, Probe>>(() => new Map());
  const probesRef = useRef(probes);
  probesRef.current = probes;
  const targetKey = useMemo(() => [...new Set(targets)].sort().join("\n"), [targets]);
  const asked = useRef(new Set<string>());
  const answered = useRef(new Set<string>());
  useEffect(() => {
    const list = targetKey === "" ? [] : targetKey.split("\n");
    const controller = new AbortController();
    const timers: number[] = [];
    const ask = async (t: string) => {
      setProbes((m) => new Map(m).set(t, { state: "checking" }));
      try {
        const mission = /^mission:(\d+)$/.exec(t);
        const ans = mission
          ? await postResume(Number(mission[1]), { probe: true }, controller.signal)
          : await postApprovalAct(t, { probe: true }, controller.signal);
        const verdict = probeWritable(ans.status, ans.body);
        answered.current.add(t);
        setProbes((m) =>
          new Map(m).set(
            t,
            verdict.writable ? { state: "yes" } : { state: "no", reason: verdict.reason ?? "" },
          ),
        );
        if (!verdict.writable) timers.push(window.setTimeout(() => void ask(t), 30_000));
      } catch {
        // aborted
      }
    };
    for (const t of list) {
      if (asked.current.has(t)) continue;
      asked.current.add(t);
      void ask(t);
    }
    return () => {
      controller.abort();
      for (const id of timers) window.clearTimeout(id);
      for (const t of list) {
        if (!answered.current.has(t) || probesRef.current.get(t)?.state !== "yes") {
          asked.current.delete(t);
          answered.current.delete(t);
        }
      }
    };
  }, [targetKey]);
  return probes;
}

function Detail({ detail, full }: { detail: string | null; full: string | null }) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  if (!detail) return null;
  return (
    <p
      className={cx(
        "mt-1 text-caption text-muted-foreground",
        !open && "flex min-w-0 items-baseline",
      )}
    >
      <span className={cx(!open && "min-w-0 truncate")}>{open && full ? full : detail}</span>
      {full && (
        <button
          type="button"
          onClick={() => setOpen((v) => !v)}
          aria-expanded={open}
          className={cx(
            "ml-1.5 shrink-0 rounded-chip text-faint-foreground hover:text-foreground hover:underline",
            FOCUS_RING,
          )}
        >
          {open ? tr(locale, "收起", "less") : tr(locale, "展开", "more")}
        </button>
      )}
    </p>
  );
}

function QuickReply({
  to,
  probe,
  busy,
  onSend,
}: {
  to: string | null;
  probe: Probe;
  busy: boolean;
  onSend: (text: string) => Promise<boolean>;
}) {
  const { locale } = useLocale();
  const [text, setText] = useState("");
  const checking = useDelayedStatus("probe", probe.state === "checking" ? probe : null);
  if (probe.state === "checking" && checking === null) return null;
  if (checking !== null) {
    return (
      <p className="text-caption text-faint-foreground">
        {tr(locale, "正在确认这里能否回复它…", "Checking whether it can be answered from here…")}
      </p>
    );
  }
  if (probe.state === "no") {
    return (
      <p className="text-caption text-muted-foreground">
        {probe.reason
          ? tr(
              locale,
              `这里不能回复它：${probe.reason}`,
              `It cannot be answered from here: ${probe.reason}`,
            )
          : tr(locale, "这里不能回复它", "It cannot be answered from here")}
      </p>
    );
  }
  const send = async () => {
    if (text.trim() === "" || busy) return;
    if (await onSend(text)) setText("");
  };
  return (
    <form
      data-quick-reply="true"
      className="flex w-full min-w-0 items-center gap-1.5"
      onSubmit={(e) => {
        e.preventDefault();
        void send();
      }}
    >
      <input
        type="text"
        value={text}
        onChange={(e) => setText(e.target.value)}
        disabled={busy}
        aria-label={tr(locale, `回复 ${to ?? ""}`, `Reply to ${to ?? ""}`)}
        placeholder={tr(locale, "在这里直接回复它…", "Reply to it here…")}
        className={cx(
          "h-8 min-w-0 flex-1 rounded-control bg-surface px-2.5 text-caption text-foreground shadow-hairline placeholder:text-faint-foreground disabled:opacity-60 pointer-coarse:h-10",
          FOCUS_RING,
        )}
      />
      <button
        type="submit"
        disabled={busy || text.trim() === ""}
        className={cx(
          "inline-flex h-8 shrink-0 items-center gap-1 rounded-control bg-primary px-2.5 " +
            "text-caption font-semibold text-primary-foreground shadow-btn transition-opacity " +
            "hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50 pointer-coarse:h-10",
          FOCUS_RING,
        )}
      >
        <SendHorizontal size={12} aria-hidden="true" />
        {tr(locale, "发送", "Send")}
      </button>
    </form>
  );
}

function OutcomeLine({ outcome }: { outcome: Outcome | undefined }) {
  const { locale } = useLocale();
  if (!outcome) return null;
  return (
    <p
      role="status"
      className={cx(
        "mt-1.5 flex items-center gap-1.5 text-caption",
        outcome.state === "failed" ? "text-destructive" : "text-muted-foreground",
      )}
    >
      {outcome.state === "sending" ? (
        <PixelGridLoader tone="accent" size="xs" />
      ) : outcome.state === "done" ? (
        <CircleCheck size={12} className="text-success" />
      ) : (
        <CircleAlert size={12} />
      )}
      {outcome.state === "sending" ? (
        <ShimmerLabel>{tr(locale, "发送中…", "Sending…")}</ShimmerLabel>
      ) : outcome.state === "done" ? (
        outcome.text
      ) : (
        outcome.error
      )}
    </p>
  );
}

function target(item: HomeActionItem): string | null {
  switch (item.capability.kind) {
    case "choices":
    case "inline_text":
      return item.capability.session_id;
    case "resume_mission":
      return `mission:${item.capability.mission}`;
    case "read_only":
    case "info_only":
      return null;
  }
}

export function ActionRequired({
  items,
  agents = [],
  actCount,
  error,
  readOnly = false,
  onOpenAgent,
}: {
  items: readonly HomeActionItem[];
  agents?: readonly HomeAgentSummary[];
  actCount: number;
  error: string | null;
  readOnly?: boolean;
  onOpenAgent: (session: string) => void;
}) {
  const { locale } = useLocale();
  const now = useNow(60_000);
  const [answered, setAnswered] = useState<Map<string, number>>(() => new Map());
  const [clock, setClock] = useState(() => Date.now());
  const [outcomes, setOutcomes] = useState<Map<string, Outcome>>(() => new Map());
  const [knowOpen, setKnowOpen] = useState(false);
  const [knowExpanded, setKnowExpanded] = useState<ReadonlySet<string>>(() => new Set());
  const keys = useRef(new Map<string, string>());
  const attention = useAttentionTriage(items, agents);
  const queue = attention.sections.active;
  const shown = useMemo(
    () =>
      queue.filter((i) => {
        const at = answered.get(i.key);
        return at === undefined || clock - at >= HIDE_MS;
      }),
    [queue, answered, clock],
  );
  const sent = useMemo(
    () =>
      queue.filter((i) => {
        const at = answered.get(i.key);
        return at !== undefined && clock - at < HIDE_MS;
      }),
    [queue, answered, clock],
  );

  useEffect(() => {
    if (answered.size === 0) return;
    const next = Math.min(...[...answered.values()].map((at) => at + HIDE_MS));
    if (next <= clock) return;
    const timer = window.setTimeout(() => setClock(Date.now()), next - Date.now() + 50);
    return () => window.clearTimeout(timer);
  }, [answered, clock]);

  const targets = useMemo(
    () =>
      shown.flatMap((i) =>
        i.tone === "act" ? [target(i)].filter((t): t is string => t !== null) : [],
      ),
    [shown],
  );
  const probes = useProbes(targets);

  useEffect(() => {
    const listed = new Set(items.map((i) => i.key));
    setAnswered((m) => new Map([...m].filter(([k]) => listed.has(k))));
  }, [items]);

  const acts = shown.filter((i) => i.tone === "act");
  const knows = shown.filter((i) => i.tone === "know");
  const triage = useTriage(acts);
  useShiftGuard(triage.listRef, [...acts, ...sent].map((i) => i.key).join("\n"));
  const dragOrder = [...acts, ...(knowOpen ? knows : [])].map((i) => i.key);
  attention.setDragKeys(dragOrder);
  const { working, snoozed, settled } = attention.sections;
  if (
    !error &&
    shown.length === 0 &&
    sent.length === 0 &&
    working.length + snoozed.length + settled.length === 0 &&
    !attention.token &&
    !attention.error
  )
    return null;

  const setOutcome = (key: string, outcome: Outcome) =>
    setOutcomes((m) => new Map(m).set(key, outcome));
  const done = (key: string, text: string) => {
    setOutcome(key, { state: "done", text });
    const at = Date.now();
    setAnswered((m) => new Map(m).set(key, at));
    setClock(at);
  };

  const toggleRow = (item: HomeActionItem, actIndex?: number) => {
    if (actIndex !== undefined) {
      triage.setActive(actIndex);
      triage.toggle(item.key);
      return;
    }
    setKnowExpanded((cur) => {
      const next = new Set(cur);
      if (next.has(item.key)) next.delete(item.key);
      else next.add(item.key);
      return next;
    });
  };

  const sendAct = async (
    itemKey: string,
    session: string,
    slot: string,
    body: Record<string, unknown>,
    okText: string,
    staleMsg?: string,
  ) => {
    setOutcome(itemKey, { state: "sending" });
    let res = await postApprovalAct(session, body);
    if (res.status === null) {
      await new Promise((r) => window.setTimeout(r, 1_000));
      res = await postApprovalAct(session, body);
    }
    const verdict = actVerdict(res.status, res.body);
    if (verdict.ok) {
      keys.current.delete(slot);
      done(itemKey, okText);
      return true;
    }
    if (!verdict.retry) keys.current.delete(slot);
    setOutcome(itemKey, {
      state: "failed",
      error: verdict.stale && staleMsg ? staleMsg : verdict.error,
    });
    return false;
  };

  const answer = async (
    item: HomeActionItem,
    sessionId: string,
    approvalId: string,
    choice: ChoiceOption,
  ) => {
    const words = subjectWords(item, locale, now);
    if (choice.danger && !window.confirm(`${choice.label}?\n\n${words.detail ?? words.title}`))
      return;
    if (choice.action === "keys" && choice.keys.length === 0) return;
    const slot = `${item.key}\n${choice.id}`;
    const key = keys.current.get(slot) ?? newKey();
    keys.current.set(slot, key);
    const body: Record<string, unknown> = {
      action: choice.action,
      approval_id: approvalId,
      choice_id: choice.id,
      key,
    };
    if (choice.action === "keys") body.keys = choice.keys;
    await sendAct(
      item.key,
      sessionId,
      slot,
      body,
      tr(locale, `已发送：${choice.label}`, `Sent: ${choice.label}`),
      tr(locale, "提示已变化，列表会自动刷新", "The prompt changed; the list will refresh"),
    );
  };

  const reply = async (itemKey: string, session: string, text: string): Promise<boolean> => {
    const slot = `${itemKey}\ntext\n${text}`;
    const key = keys.current.get(slot) ?? newKey();
    keys.current.set(slot, key);
    const body = textActBody(session, text, key);
    if (!body) return false;
    return sendAct(
      itemKey,
      session,
      slot,
      body,
      tr(locale, "已发送，等待 Agent 读到", "Sent; waiting for the agent to read it"),
    );
  };

  const row = (item: HomeActionItem, actIndex?: number) => {
    const words = subjectWords(item, locale, now);
    const at = target(item);
    const probe: Probe = at
      ? (probes.get(at) ?? { state: "checking" })
      : { state: "no", reason: "" };
    const answeredAt = answered.get(item.key);
    const outcome: Outcome | undefined =
      answeredAt !== undefined && clock - answeredAt >= HIDE_MS
        ? {
            state: "done",
            text: tr(locale, "已发送，等待 Agent 响应", "Sent, waiting for the agent"),
          }
        : outcomes.get(item.key);
    const busy = outcome?.state === "sending";
    const { capability, subject } = item;
    const prompt = subject.kind === "prompt" ? subject : null;
    const triageActive = actIndex !== undefined && actIndex === triage.activeIndex;
    const triageExpanded = triage.state.expanded.has(item.key);
    const expanded = actIndex !== undefined ? triageExpanded : knowExpanded.has(item.key);
    const destination = actionDestination(item);
    const triageArmedVerdict =
      triage.state.armed?.itemKey === item.key ? triage.state.armed.verdict : null;
    const alertChain = subject.kind === "alert" ? chainFromAlertAction(item) : null;
    const icon =
      capability.kind === "choices" ? (
        <ShieldQuestion size={13} className="mt-0.5 shrink-0 text-warning" aria-hidden="true" />
      ) : item.tone === "act" ? (
        <Flag
          size={13}
          className="mt-0.5 shrink-0 text-destructive"
          aria-label={tr(locale, "待处理", "To act on")}
        />
      ) : (
        <Info
          size={13}
          className="mt-0.5 shrink-0 text-faint-foreground"
          aria-label={tr(locale, "仅知悉", "To know")}
        />
      );

    return (
      <li
        key={item.key}
        data-action-key={item.key}
        data-drag-selected={attention.range.has(item.key) ? "true" : undefined}
        onPointerEnter={() => attention.enter(dragOrder.indexOf(item.key))}
        data-triage-active={actIndex !== undefined ? (triageActive ? "true" : "false") : undefined}
        data-row-expanded={expanded ? "true" : "false"}
        onClick={() => toggleRow(item, actIndex)}
        className={cx(
          "flex min-w-0 cursor-pointer flex-wrap items-start gap-x-3 gap-y-2 rounded-md py-3 first:pt-0 last:pb-0",
          triageActive && "relative z-10 bg-surface-hover/60 ring-2 ring-ring/70",
          attention.range.has(item.key) && "bg-info-tint",
          attention.dragging && "select-none",
        )}
      >
        {icon}
        <div className="min-w-0 flex-1">
          <div className="flex min-w-0 flex-wrap items-baseline gap-x-2">
            <span className="min-w-0 truncate text-label font-medium text-foreground">
              {words.title}
            </span>
            {prompt && APPROVAL_KINDS.includes(prompt.approval_kind as ApprovalKind) && (
              <span className="shrink-0 text-micro text-faint-foreground">
                {kindText(prompt.approval_kind as ApprovalKind, locale)}
              </span>
            )}
            {alertChain && <CausalStatusBadge status={alertChain.status} className="self-center" />}
            <span className="ml-auto flex shrink-0 items-center gap-1.5">
              {item.since_ms !== null && (
                <span className="tnum text-caption text-faint-foreground">
                  {sinceText(item.since_ms, locale)}
                </span>
              )}
              <button
                type="button"
                onClick={(e) => {
                  e.stopPropagation();
                  toggleRow(item, actIndex);
                }}
                aria-expanded={expanded}
                aria-label={
                  expanded
                    ? tr(
                        locale,
                        `收起 ${words.title} 的详情`,
                        `Collapse details for ${words.title}`,
                      )
                    : tr(locale, `展开 ${words.title} 的详情`, `Expand details for ${words.title}`)
                }
                data-row-expand={item.key}
                className={cx(
                  "inline-flex h-6 items-center gap-0.5 rounded-chip px-1.5 text-micro font-medium text-faint-foreground transition-colors hover:bg-surface-hover hover:text-foreground",
                  FOCUS_RING,
                )}
              >
                {expanded ? (
                  <ChevronUp size={13} aria-hidden="true" />
                ) : (
                  <ChevronDown size={13} aria-hidden="true" />
                )}
                {expanded ? tr(locale, "收起", "Hide") : tr(locale, "详情", "Details")}
              </button>
            </span>
          </div>
          <Detail detail={words.detail} full={words.full} />
          {prompt?.excerpt && (
            <pre className="mt-1.5 max-h-32 overflow-auto whitespace-pre-wrap break-words rounded-control bg-inset px-2.5 py-2 font-mono text-micro text-muted-foreground shadow-hairline">
              {prompt.excerpt}
            </pre>
          )}
          <div
            className="mt-2 flex min-w-0 flex-wrap items-center gap-1.5"
            onClick={(e) => e.stopPropagation()}
          >
            {!readOnly &&
              capability.kind === "choices" &&
              capability.options.map((choice) => (
                <button
                  key={choice.id}
                  type="button"
                  disabled={probe.state !== "yes" || busy}
                  onClick={() =>
                    void answer(item, capability.session_id, capability.approval_id, choice)
                  }
                  className={cx(
                    "inline-flex h-7 items-center rounded-control px-2.5 text-caption font-medium " +
                      "transition-[color,background-color,box-shadow] focus-visible:outline-2 " +
                      "focus-visible:outline-offset-1 focus-visible:outline-ring disabled:cursor-not-allowed " +
                      "disabled:opacity-50",
                    choice.danger || choice.action === "deny"
                      ? "bg-fail-tint text-destructive shadow-hairline ring-1 ring-destructive/30 ring-inset hover:bg-surface-hover"
                      : "bg-surface text-foreground shadow-btn hover:bg-surface-hover",
                  )}
                >
                  {choice.label}
                </button>
              ))}
            {capability.kind === "inline_text" && item.tone === "act" && (
              <QuickReply
                to={words.title}
                probe={
                  readOnly && probe.state === "yes"
                    ? {
                        state: "no",
                        reason: tr(
                          locale,
                          "只读访问无法提交回复",
                          "read-only access cannot send replies",
                        ),
                      }
                    : probe
                }
                busy={busy}
                onSend={(text) => reply(item.key, capability.session_id, text)}
              />
            )}
            {!readOnly && capability.kind === "resume_mission" && (
              <ResumeButton
                key={`${capability.mission}:${capability.halt}`}
                resume={{ mission: capability.mission, halt: capability.halt }}
              />
            )}
            {capability.kind === "read_only" && <CopyCommand command={capability.command} />}
            {capability.kind === "inline_text" && capability.command && (
              <CopyCommand command={capability.command} />
            )}
            {item.session_id && (
              <Button
                variant="secondary"
                size="sm"
                onClick={() => {
                  if (capability.kind === "inline_text") requestReplyFocus(item.session_id!);
                  onOpenAgent(item.session_id!);
                }}
                iconRight={<ArrowRight size={12} aria-hidden="true" />}
              >
                {capability.kind === "inline_text"
                  ? tr(locale, "打开 Agent", "Open agent")
                  : tr(locale, "查看", "Open")}
              </Button>
            )}
            {destination?.kind === "hash" && (
              <a
                href={destination.href}
                data-action-destination={item.key}
                title={locale === "zh" ? destination.zh : destination.en}
                className={cx(
                  "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2.5 text-caption font-medium text-foreground shadow-btn transition-colors hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                {locale === "zh" ? destination.zh : destination.en}
                <ArrowRight size={12} aria-hidden="true" />
              </a>
            )}
            {destination?.kind === "agent" && !item.session_id && (
              <Button
                variant="secondary"
                size="sm"
                onClick={() => onOpenAgent(destination.sessionId)}
                iconRight={<ArrowRight size={12} aria-hidden="true" />}
              >
                {locale === "zh" ? destination.zh : destination.en}
              </Button>
            )}
            {!readOnly && (
              <TriageRowActions
                triage={attention}
                index={dragOrder.indexOf(item.key)}
                itemKey={item.key}
              />
            )}
            {actIndex !== undefined && (
              <button
                type="button"
                onClick={() => triage.toggle(item.key)}
                aria-expanded={triageExpanded}
                data-triage-toggle={item.key}
                className={cx(
                  "inline-flex h-7 items-center gap-1 rounded-control px-2.5 text-caption font-medium " +
                    "transition-colors focus-visible:outline-2 focus-visible:outline-offset-1 " +
                    "focus-visible:outline-ring",
                  triageExpanded
                    ? "bg-info-tint text-info ring-1 ring-inset ring-info/30"
                    : "bg-surface text-foreground shadow-btn hover:bg-surface-hover",
                )}
              >
                {triageExpanded
                  ? tr(locale, "收起因果预览", "Hide causal preview")
                  : tr(locale, "因果 / 证据", "Causal / evidence")}
              </button>
            )}
          </div>
          {expanded && <TriagePreview item={item} />}
          {actIndex !== undefined && triageArmedVerdict && (
            <TriageArmBar item={item} verdict={triageArmedVerdict} onCancel={triage.disarm} />
          )}
          {capability.kind === "choices" && probe.state === "no" && probe.reason && (
            <p className="mt-1.5 text-caption text-muted-foreground">
              {tr(locale, `此处只读：${probe.reason}`, `Read-only here: ${probe.reason}`)}
            </p>
          )}
          <OutcomeLine outcome={outcome} />
        </div>
      </li>
    );
  };

  const summary = [
    actCount > 0 ? tr(locale, `${actCount} 项待处理`, `${actCount} to act on`) : null,
    knows.length > 0 ? tr(locale, `${knows.length} 项仅知悉`, `${knows.length} to know`) : null,
  ]
    .filter(Boolean)
    .join(" · ");

  return (
    <HomeCard
      id="action-required"
      icon={<CircleAlert size={14} className={actCount ? "text-destructive" : undefined} />}
      title={tr(locale, "待你处理", "Action Required")}
      meta={<span className="tnum text-caption text-muted-foreground">{summary}</span>}
    >
      {error && (
        <p role="status" className="mb-2 text-caption text-destructive">
          {tr(locale, `待处理列表未更新：${error}`, `Not updated: ${error}`)}
        </p>
      )}
      {(acts.length > 0 || sent.length > 0) && (
        <ul ref={triage.listRef} data-triage-list="acts" className="divide-y divide-surface-border">
          {acts.map((item, i) => row(item, i))}
          {sent.map((item) => (
            <li
              key={`sent:${item.key}`}
              data-action-sent="true"
              className="flex min-w-0 items-start gap-3 py-2.5 first:pt-0 last:pb-0"
            >
              <CircleCheck size={13} className="mt-0.5 shrink-0 text-success" aria-hidden="true" />
              <div className="min-w-0 flex-1">
                <span className="block min-w-0 truncate text-label font-medium text-foreground">
                  {subjectWords(item, locale, now).title}
                </span>
                <OutcomeLine outcome={outcomes.get(item.key)} />
              </div>
            </li>
          ))}
        </ul>
      )}
      {acts.length > 0 && <TriageKeyHint className="mt-2" />}
      {knows.length > 0 && (
        <div className={cx(acts.length > 0 && "mt-2 border-t border-surface-border pt-2")}>
          <button
            type="button"
            onClick={() => setKnowOpen((v) => !v)}
            aria-expanded={knowOpen}
            className={cx(
              "rounded-chip text-caption text-faint-foreground hover:text-foreground hover:underline",
              FOCUS_RING,
            )}
          >
            {knowOpen
              ? tr(locale, "收起仅知悉项", "Hide to-know items")
              : tr(
                  locale,
                  `${knows.length} 项已交给主控，仅知悉`,
                  `${knows.length} handed to the supervisor, to know`,
                )}
          </button>
          {knowOpen && (
            <ul className="mt-2 divide-y divide-surface-border">
              {knows.map((item) => row(item))}
            </ul>
          )}
        </div>
      )}
      <TriageFolds triage={attention} title={(item) => subjectWords(item, locale, now).title} />
      <UndoToast triage={attention} />
    </HomeCard>
  );
}
