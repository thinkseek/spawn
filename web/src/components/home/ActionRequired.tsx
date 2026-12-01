import { useEffect, useMemo, useRef, useState } from "react";
import { ArrowRight, CircleAlert, CircleCheck, Flag, Info, SendHorizontal, ShieldQuestion } from "lucide-react";

import { postApprovalAct, postResume } from "../../api";
import type { PollResult } from "../../api";
import type { Approval, ApprovalOption, Approvals } from "../../approvals";
import {
  actBody,
  actVerdict,
  actionCount,
  attentionText,
  kindText,
  mergeActions,
  probeWritable,
  resumeVerdict,
  textActBody,
} from "../../approvals";
import { requestReplyFocus } from "../../replyFocus";
import { relativeTime } from "../../format";
import type { NeedItem } from "../../home";
import { newKey } from "../../input";
import { HomeCard } from "../aui/HomeCard";
import { Button } from "../aui/kit";
import { PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { CopyCommand, ResumeButton } from "../missions/MissionActions";
import { FOCUS_RING, cx, sinceText, tr, useLocale } from "../ui";

type Probe = { state: "checking" } | { state: "yes" } | { state: "no"; reason: string };

/** Whether this page may answer each session's prompts (and each halted
 * mission's resume): `{"probe": true}` once per target, as the input box
 * asks, before any button is enabled. A target that says no is asked
 * again after 30 s. */
function useProbes(targets: readonly string[]): Map<string, Probe> {
  const [probes, setProbes] = useState<Map<string, Probe>>(() => new Map());
  const probesRef = useRef(probes);
  probesRef.current = probes;
  // The set of targets as one string: a new reading of the same queue
  // asks nothing again.
  const targetKey = useMemo(() => [...new Set(targets)].sort().join("\n"), [targets]);
  // Targets asked (answered or in flight), and those answered.
  const asked = useRef(new Set<string>());
  const answered = useRef(new Set<string>());
  useEffect(() => {
    const targets = targetKey === "" ? [] : targetKey.split("\n");
    const controller = new AbortController();
    const timers: number[] = [];
    const ask = async (target: string) => {
      setProbes((map) => new Map(map).set(target, { state: "checking" }));
      try {
        const mission = /^mission:(\d+)$/.exec(target);
        const answer = mission
          ? await postResume(Number(mission[1]), { probe: true }, controller.signal)
          : await postApprovalAct(target, { probe: true }, controller.signal);
        const verdict = probeWritable(answer.status, answer.body);
        answered.current.add(target);
        setProbes((map) =>
          new Map(map).set(target, verdict.writable ? { state: "yes" } : { state: "no", reason: verdict.reason ?? "" }),
        );
        if (!verdict.writable) timers.push(window.setTimeout(() => void ask(target), 30_000));
      } catch {
        // Aborted: the queue is gone or lists other targets.
      }
    };
    for (const target of targets) {
      if (asked.current.has(target)) continue;
      asked.current.add(target);
      void ask(target);
    }
    return () => {
      controller.abort();
      for (const timer of timers) window.clearTimeout(timer);
      // A probe cut short (or a refusal's retry) is asked again next time.
      for (const target of targets) {
        if (!answered.current.has(target) || probesRef.current.get(target)?.state !== "yes") {
          asked.current.delete(target);
          answered.current.delete(target);
        }
      }
    };
  }, [targetKey]);
  return probes;
}

type Outcome = { state: "sending" } | { state: "done"; text: string } | { state: "failed"; error: string };

/** How long an answered item shows as one "sent" line (its answers and
 * reply box gone) while the queue still lists it (the server's next reading
 * may not have the pane's change yet); past it, it shows again, marked sent
 * but still showing. */
const HIDE_MS = 12_000;

function NeedDetail({ item }: { item: NeedItem }) {
  const { locale } = useLocale();
  const [open, setOpen] = useState(false);
  if (!item.detail) return null;
  return (
    <p className={cx("mt-0.5 text-caption text-muted-foreground", !open && "flex min-w-0 items-baseline")}>
      <span className={cx(!open && "min-w-0 truncate")}>{open && item.full ? item.full : item.detail}</span>
      {item.full && (
        <button
          type="button"
          onClick={() => setOpen((value) => !value)}
          aria-expanded={open}
          className={cx("ml-1.5 shrink-0 rounded-chip text-faint-foreground hover:text-foreground hover:underline", FOCUS_RING)}
        >
          {open ? tr(locale, "收起", "less") : tr(locale, "展开", "more")}
        </button>
      )}
    </p>
  );
}

function OpenAgent({
  session,
  onOpenAgent,
  reply = false,
}: {
  session: string;
  onOpenAgent: (session: string) => void;
  /** It opens the agent to reply: its reply box takes the focus. */
  reply?: boolean;
}) {
  const { locale } = useLocale();
  return (
    <Button
      variant="secondary"
      size="sm"
      onClick={() => {
        if (reply) requestReplyFocus(session);
        onOpenAgent(session);
      }}
      iconRight={<ArrowRight size={12} aria-hidden="true" />}
    >
      {reply ? tr(locale, "打开 Agent", "Open agent") : tr(locale, "查看", "Open")}
    </Button>
  );
}

/** A reply to a session that waits on its owner, typed here: a line and Send while this
 * page may type to the session (`probe`), the reason when it may not. The
 * reply is the act `text` (approvals.ts `textActBody`), with one key per
 * reply, so a retried send types it once. */
function QuickReply({
  to,
  probe,
  busy,
  onSend,
}: {
  /** Who the reply goes to, in words. */
  to: string | null;
  probe: Probe;
  busy: boolean;
  onSend: (text: string) => Promise<boolean>;
}) {
  const { locale } = useLocale();
  const [text, setText] = useState("");
  if (probe.state === "checking") {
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
          ? tr(locale, `这里不能回复它：${probe.reason}`, `It cannot be answered from here: ${probe.reason}`)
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
      onSubmit={(event) => {
        event.preventDefault();
        void send();
      }}
    >
      <input
        type="text"
        value={text}
        onChange={(event) => setText(event.target.value)}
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
          "inline-flex h-8 shrink-0 items-center gap-1 rounded-control bg-primary px-2.5 text-caption font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50 pointer-coarse:h-10",
          FOCUS_RING,
        )}
      >
        <SendHorizontal size={12} aria-hidden="true" />
        {tr(locale, "发送", "Send")}
      </button>
    </form>
  );
}

function NeedRow({
  item,
  onOpenAgent,
  reply,
}: {
  item: NeedItem;
  onOpenAgent: (session: string) => void;
  /** A need that asks the owner to act on a session: answered in place. */
  reply: { probe: Probe; busy: boolean; outcome: Outcome | undefined; onSend: (text: string) => Promise<boolean> } | null;
}) {
  const { locale } = useLocale();
  return (
    <li className="flex min-w-0 flex-wrap items-start gap-x-3 gap-y-2 py-2.5 first:pt-0 last:pb-0">
      {item.tone === "act" ? (
        <Flag size={13} className="mt-0.5 shrink-0 text-destructive" aria-label={tr(locale, "待处理", "To act on")} />
      ) : (
        <Info size={13} className="mt-0.5 shrink-0 text-faint-foreground" aria-label={tr(locale, "仅知悉", "To know")} />
      )}
      <div className="min-w-0 flex-1">
        <div className="flex min-w-0 items-baseline gap-2">
          <span className="min-w-0 truncate text-label font-medium text-foreground">{item.title}</span>
          {item.since_ms !== null && (
            <span className="tnum shrink-0 text-caption text-faint-foreground">{sinceText(item.since_ms, locale)}</span>
          )}
        </div>
        <NeedDetail item={item} />
      </div>
      <div className="flex min-w-0 max-w-full shrink-0 flex-wrap items-center gap-2 self-center">
        {/* A one-click web action replaces its CLI twin. */}
        {item.resume ? (
          <ResumeButton key={`${item.resume.mission}:${item.resume.halt}`} resume={item.resume} />
        ) : (
          item.command && <CopyCommand command={item.command} />
        )}
        {item.session && <OpenAgent session={item.session} onOpenAgent={onOpenAgent} reply={reply !== null} />}
      </div>
      {reply && (
        <div className="w-full min-w-0 pl-[25px]">
          <QuickReply to={item.title} probe={reply.probe} busy={reply.busy} onSend={reply.onSend} />
          <OutcomeLine outcome={reply.outcome} />
        </div>
      )}
    </li>
  );
}

/** What became of an answer or a reply sent from the card. */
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

/**
 * Home's one "Action Required" card: the owner's "Needs you" items and the
 * approvals queue (`GET /api/approvals`: prompts to answer on a live pane,
 * one button per answer), both read by App, folded so each thing shows once
 * (approvals.ts `mergeActions`); the sidebar badge counts the same fold.
 * An answer is `POST /api/approvals/<session_id>/act` with the item's
 * `approval_id` and an idempotency key, sent once more with the same key
 * when the server was not reached. An answered item is one line saying it
 * was sent for at most 12 s. Nothing renders while nothing waits.
 */
export function ActionRequired({
  needs,
  approvals,
  onOpenAgent,
}: {
  needs: NeedItem[];
  approvals: PollResult<Approvals>;
  onOpenAgent: (session: string) => void;
}) {
  const { locale } = useLocale();
  const { data, error } = approvals;
  // Each answered item and when its answer was taken.
  const [answered, setAnswered] = useState<Map<string, number>>(() => new Map());
  const [clock, setClock] = useState(() => Date.now());
  const [outcomes, setOutcomes] = useState<Map<string, Outcome>>(() => new Map());
  // One key per item and answer: a click again (after no answer) sends the
  // same key, so the server presses it once.
  const keys = useRef(new Map<string, string>());
  const queue = useMemo(
    () =>
      (data?.items ?? []).filter((item) => {
        const at = answered.get(item.id);
        return at === undefined || clock - at >= HIDE_MS;
      }),
    [data, answered, clock],
  );
  // Answered moments ago: no longer to act on, but the card keeps one line
  // for each, saying it was sent, so a reply never just vanishes.
  const sent = useMemo(
    () =>
      (data?.items ?? []).filter((item) => {
        const at = answered.get(item.id);
        return at !== undefined && clock - at < HIDE_MS;
      }),
    [data, answered, clock],
  );
  const merged = useMemo(() => mergeActions(needs, queue), [needs, queue]);
  // Show a hidden item again when its time is up.
  useEffect(() => {
    if (answered.size === 0) return;
    const next = Math.min(...[...answered.values()].map((at) => at + HIDE_MS));
    if (next <= clock) return;
    const timer = window.setTimeout(() => setClock(Date.now()), next - Date.now() + 50);
    return () => window.clearTimeout(timer);
  }, [answered, clock]);
  // Each target a button or a reply acts on: a session (its prompts and
  // replies) or a halted mission (its resume).
  const targets = useMemo(
    () => [
      ...merged.approvals.flatMap((item) =>
        item.resume ? [`mission:${item.resume.mission}`] : item.session_id ? [item.session_id] : [],
      ),
      ...merged.needs.flatMap((need) => (need.tone === "act" && need.session ? [need.session] : [])),
    ],
    [merged],
  );
  const probes = useProbes(targets);
  // A new reading of the queue is the truth: forget what it no longer lists.
  useEffect(() => {
    if (!data) return;
    const listed = new Set(data.items.map((item) => item.id));
    setAnswered((map) => new Map([...map].filter(([id]) => listed.has(id))));
  }, [data]);

  const total = merged.approvals.length + merged.needs.length;
  if (!error && total === 0 && sent.length === 0) return null;

  const setOutcome = (id: string, outcome: Outcome) => setOutcomes((map) => new Map(map).set(id, outcome));

  const answer = async (item: Approval, choice: ApprovalOption) => {
    if (choice.danger && !window.confirm(`${choice.label}?\n\n${item.summary ?? item.label}`)) return;
    const slot = `${item.id}\n${choice.id}`;
    const key = keys.current.get(slot) ?? newKey();
    keys.current.set(slot, key);
    setOutcome(item.id, { state: "sending" });
    const send = async () => {
      if (item.resume) {
        return postResume(item.resume.mission, { halt: item.resume.halt, key });
      }
      const body = actBody(item, choice, key);
      if (!body || item.session_id === null) {
        return { status: 400, body: { error: tr(locale, "此处无法发送这个回答", "This answer cannot be sent from here") } };
      }
      return postApprovalAct(item.session_id, body);
    };
    let reply = await send();
    if (reply.status === null) {
      await new Promise((resolve) => window.setTimeout(resolve, 1_000));
      reply = await send();
    }
    const verdict = item.resume ? resumeVerdict(reply.status, reply.body) : actVerdict(reply.status, reply.body);
    if (verdict.ok) {
      keys.current.delete(slot);
      setOutcome(item.id, { state: "done", text: tr(locale, `已发送：${choice.label}`, `Sent: ${choice.label}`) });
      const at = Date.now();
      setAnswered((map) => new Map(map).set(item.id, at));
      setClock(at);
    } else {
      // A key the server holds for another request is not used again.
      if (!verdict.retry) keys.current.delete(slot);
      setOutcome(item.id, {
        state: "failed",
        error: verdict.stale ? tr(locale, "提示已变化，列表会自动刷新", "The prompt changed; the list will refresh") : verdict.error,
      });
    }
  };

  // A typed reply to a session that waits on its owner (an item `id` of
  // the card): one key per item and text, so a retried send types once.
  const reply = async (id: string, session: string, text: string): Promise<boolean> => {
    const slot = `${id}\ntext\n${text}`;
    const key = keys.current.get(slot) ?? newKey();
    keys.current.set(slot, key);
    const body = textActBody(session, text, key);
    if (!body) return false;
    setOutcome(id, { state: "sending" });
    const send = () => postApprovalAct(session, body);
    let answer = await send();
    if (answer.status === null) {
      await new Promise((resolve) => window.setTimeout(resolve, 1_000));
      answer = await send();
    }
    const verdict = actVerdict(answer.status, answer.body);
    if (verdict.ok) {
      keys.current.delete(slot);
      setOutcome(id, { state: "done", text: tr(locale, "已发送，等待 Agent 读到", "Sent; waiting for the agent to read it") });
      const at = Date.now();
      setAnswered((map) => new Map(map).set(id, at));
      setClock(at);
      return true;
    }
    if (!verdict.retry) keys.current.delete(slot);
    setOutcome(id, { state: "failed", error: verdict.error });
    return false;
  };

  // The same count as the sidebar badge (approvals.ts actionCount).
  const act = actionCount(merged);
  const know = total - act;
  const summary = [
    act > 0 ? tr(locale, `${act} 项待处理`, `${act} to act on`) : null,
    know > 0 ? tr(locale, `${know} 项仅知悉`, `${know} to know`) : null,
  ]
    .filter(Boolean)
    .join(" · ");

  return (
    <HomeCard
      icon={<CircleAlert size={14} className={act ? "text-destructive" : undefined} />}
      title={tr(locale, "待你处理", "Action Required")}
      meta={<span className="tnum text-caption text-muted-foreground">{summary}</span>}
    >
      {error && (
        <p role="status" className="mb-2 text-caption text-destructive">
          {data
            ? tr(locale, `待回答列表未更新：${error}`, `Approvals not updated: ${error}`)
            : tr(locale, `无法读取待回答列表：${error}`, `Could not read approvals: ${error}`)}
        </p>
      )}
      {(total > 0 || sent.length > 0) && (
        <ul className="divide-y divide-surface-border">
          {merged.approvals.map((item) => {
            const target = item.resume ? `mission:${item.resume.mission}` : item.session_id;
            const probe: Probe = target ? (probes.get(target) ?? { state: "checking" }) : { state: "no", reason: "" };
            const answeredAt = answered.get(item.id);
            const lingering = answeredAt !== undefined && clock - answeredAt >= HIDE_MS;
            const outcome: Outcome | undefined = lingering
              ? { state: "done", text: tr(locale, "已发送，等待 Agent 响应", "Sent, waiting for the agent") }
              : outcomes.get(item.id);
            const busy = outcome?.state === "sending";
            return (
              <li key={item.id} className="flex min-w-0 items-start gap-3 py-2.5 first:pt-0 last:pb-0">
                <ShieldQuestion size={13} className="mt-0.5 shrink-0 text-warning" aria-hidden="true" />
                <div className="min-w-0 flex-1">
                  <div className="flex min-w-0 flex-wrap items-baseline gap-x-2">
                    <span className="min-w-0 truncate text-label font-medium text-foreground">
                      {item.agent_id ?? item.session_id ?? item.label}
                    </span>
                    <span className="shrink-0 rounded-chip bg-inset px-1.5 py-px text-micro font-medium text-muted-foreground">
                      {kindText(item.kind, locale)}
                    </span>
                    {item.detected_at_ms !== null && (
                      <span className="tnum ml-auto shrink-0 text-caption text-faint-foreground">
                        {relativeTime(item.detected_at_ms, locale)}
                      </span>
                    )}
                  </div>
                  {item.kind === "attention" ? (
                    <p className="mt-0.5 break-words text-caption text-foreground">{attentionText(item, locale)}</p>
                  ) : (
                    (item.agent_id ?? item.session_id) &&
                    item.label && <p className="mt-0.5 break-words text-caption text-muted-foreground">{item.label}</p>
                  )}
                  {item.kind !== "attention" && item.summary && item.summary !== item.label && (
                    <p className="mt-1 break-words text-caption text-foreground">{item.summary}</p>
                  )}
                  {item.excerpt && item.kind !== "mission_halted" && (
                    <pre className="mt-1.5 max-h-32 overflow-auto whitespace-pre-wrap break-words rounded-control bg-inset px-2.5 py-2 font-mono text-micro text-muted-foreground shadow-hairline">
                      {item.excerpt}
                    </pre>
                  )}
                  <div className="mt-2 flex flex-wrap items-center gap-1.5">
                    {item.options.map((choice) => (
                      <button
                        key={choice.id}
                        type="button"
                        disabled={probe.state !== "yes" || busy}
                        onClick={() => void answer(item, choice)}
                        className={cx(
                          "inline-flex h-7 items-center rounded-control px-2.5 text-caption font-medium transition-[color,background-color,box-shadow] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring disabled:cursor-not-allowed disabled:opacity-50",
                          choice.danger || choice.action === "deny"
                            ? "bg-fail-tint text-destructive shadow-hairline ring-1 ring-destructive/30 ring-inset hover:bg-surface-hover"
                            : "bg-surface text-foreground shadow-btn hover:bg-surface-hover",
                        )}
                      >
                        {choice.label}
                      </button>
                    ))}
                    {item.kind === "attention" && item.session_id && (
                      <QuickReply
                        to={item.agent_id ?? item.session_id}
                        probe={probe}
                        busy={busy}
                        onSend={(text) => reply(item.id, item.session_id as string, text)}
                      />
                    )}
                    {item.session_id && (
                      <OpenAgent session={item.session_id} onOpenAgent={onOpenAgent} reply={item.kind === "attention"} />
                    )}
                  </div>
                  {item.kind !== "attention" && probe.state === "no" && probe.reason && (
                    <p className="mt-1.5 text-caption text-muted-foreground">
                      {tr(locale, `此处只读：${probe.reason}`, `Read-only here: ${probe.reason}`)}
                    </p>
                  )}
                  {outcome && (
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
                  )}
                </div>
              </li>
            );
          })}
          {merged.needs.map((item) => {
            const session = item.tone === "act" ? item.session : null;
            const outcome = outcomes.get(item.key);
            return (
              <NeedRow
                key={item.key}
                item={item}
                onOpenAgent={onOpenAgent}
                reply={
                  session
                    ? {
                        probe: probes.get(session) ?? { state: "checking" },
                        busy: outcome?.state === "sending",
                        outcome,
                        onSend: (text) => reply(item.key, session, text),
                      }
                    : null
                }
              />
            );
          })}
          {sent.map((item) => (
            <li key={`sent:${item.id}`} data-action-sent="true" className="flex min-w-0 items-start gap-3 py-2.5 first:pt-0 last:pb-0">
              <CircleCheck size={13} className="mt-0.5 shrink-0 text-success" aria-hidden="true" />
              <div className="min-w-0 flex-1">
                <span className="block min-w-0 truncate text-label font-medium text-foreground">
                  {item.agent_id ?? item.session_id ?? item.label}
                </span>
                <OutcomeLine outcome={outcomes.get(item.id)} />
              </div>
            </li>
          ))}
        </ul>
      )}
    </HomeCard>
  );
}
