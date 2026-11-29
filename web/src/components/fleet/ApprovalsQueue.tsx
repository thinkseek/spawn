import { CircleAlert, CircleCheck, ShieldQuestion } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import { fetchApprovals, postApprovalAct, postResume, usePoll } from "../../api";
import type { Approval, ApprovalOption, Approvals } from "../../approvals";
import { actBody, actVerdict, kindText, probeWritable, resumeVerdict } from "../../approvals";
import { relativeTime } from "../../format";
import { newKey } from "../../input";
import { KeyCap, PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { cx, tr, useLocale } from "../ui";

type Probe = { state: "checking" } | { state: "yes" } | { state: "no"; reason: string };

/** Whether this page may answer each session's prompts (and each halted
 * mission's resume): `{"probe": true}` once per target, as the input box
 * asks, before any button is enabled. A target that says no is asked
 * again after 30 s. */
function useProbes(items: readonly Approval[]): Map<string, Probe> {
  const [probes, setProbes] = useState<Map<string, Probe>>(() => new Map());
  const probesRef = useRef(probes);
  probesRef.current = probes;
  // The set of targets as one string: a new reading of the same queue
  // asks nothing again.
  const targetKey = useMemo(
    () =>
      [...new Set(items.map((item) => (item.resume ? `mission:${item.resume.mission}` : item.session_id)))]
        .filter((target): target is string => target !== null)
        .sort()
        .join("\n"),
    [items],
  );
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

/** How long an answered item stays hidden while the queue still lists it
 * (the server's next reading may not have the pane's change yet); past
 * it, it shows again, marked sent but still showing. */
const HIDE_MS = 12_000;

export interface ApprovalsQueueProps {
  onOpenAgent?: (sessionId: string) => void;
  variant?: "card" | "embedded";
  externalApprovals?: { data: Approvals | null; error: string | null };
  filterItem?: (item: Approval) => boolean;
  itemBadge?: (item: Approval) => ReactNode;
}

/**
 * The approvals queue (`GET /api/approvals`): interactive prompts on live panes
 * and halted missions with one-click actions + idempotency keys.
 * Supports either self-polled standalone card mode or external zero-duplicate-poll
 * embedded mode inside the Triage Inbox Drawer.
 */
export function ApprovalsQueue({
  externalApprovals,
  ...rest
}: ApprovalsQueueProps) {
  if (externalApprovals) {
    return (
      <ApprovalsQueueBody
        {...rest}
        data={externalApprovals.data}
        error={externalApprovals.error}
      />
    );
  }
  return <PolledApprovalsQueue {...rest} />;
}

function PolledApprovalsQueue(
  props: Omit<ApprovalsQueueProps, "externalApprovals">,
) {
  const { data, error } = usePoll("approvals", fetchApprovals, 10_000, {
    live: ["approvals"],
  });
  return <ApprovalsQueueBody {...props} data={data} error={error} />;
}

function ApprovalsQueueBody({
  onOpenAgent,
  variant = "card",
  filterItem,
  itemBadge,
  data,
  error,
}: Omit<ApprovalsQueueProps, "externalApprovals"> & {
  data: Approvals | null;
  error: string | null;
}) {
  const { locale } = useLocale();
  // Each answered item and when its answer was taken.
  const [answered, setAnswered] = useState<Map<string, number>>(() => new Map());
  const [clock, setClock] = useState(() => Date.now());
  const [outcomes, setOutcomes] = useState<Map<string, Outcome>>(() => new Map());
  // One key per item and answer: a click again (after no answer) sends the
  // same key, so the server presses it once.
  const keys = useRef(new Map<string, string>());
  const items = useMemo(
    () =>
      (data?.items ?? []).filter((item) => {
        if (filterItem && !filterItem(item)) return false;
        const at = answered.get(item.id);
        return at === undefined || clock - at >= HIDE_MS;
      }),
    [data, answered, clock, filterItem],
  );
  // Show a hidden item again when its time is up.
  useEffect(() => {
    if (answered.size === 0) return;
    const next = Math.min(...[...answered.values()].map((at) => at + HIDE_MS));
    if (next <= clock) return;
    const timer = window.setTimeout(() => setClock(Date.now()), next - Date.now() + 50);
    return () => window.clearTimeout(timer);
  }, [answered, clock]);
  const probes = useProbes(items);
  // A new reading of the queue is the truth: forget what it no longer lists.
  useEffect(() => {
    if (!data) return;
    const listed = new Set(data.items.map((item) => item.id));
    setAnswered((map) => new Map([...map].filter(([id]) => listed.has(id))));
  }, [data]);

  if (!error && items.length === 0) return null;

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
        return {
          status: 400,
          body: { error: tr(locale, "无法从控制台发送此响应。", "This answer cannot be sent from here.") },
        };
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
      setOutcome(item.id, { state: "done", text: `${choice.label}: ${tr(locale, "已发送", "sent")}` });
      const at = Date.now();
      setAnswered((map) => new Map(map).set(item.id, at));
      setClock(at);
    } else {
      // A key the server holds for another request is not used again.
      if (!verdict.retry) keys.current.delete(slot);
      setOutcome(item.id, {
        state: "failed",
        error: verdict.stale
          ? tr(
              locale,
              `${verdict.error}（界面将在下次事件到达时自动刷新）`,
              `${verdict.error} (the queue is read again on the next event)`,
            )
          : verdict.error,
      });
    }
  };

  return (
    <section
      aria-label={tr(locale, "交互审批", "Approvals")}
      className={variant === "embedded" ? "space-y-2" : "rounded-card bg-surface px-4 py-3 shadow-card"}
    >
      <div className="mb-2 flex flex-wrap items-baseline gap-x-2 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
        <ShieldQuestion size={12} aria-hidden="true" className="self-center" />
        <span>{tr(locale, "实时交互待批", "Interactive prompts")}</span>
        <span className="tnum normal-case tracking-normal">{items.length}</span>
        {error && (
          <span role="status" className="normal-case tracking-normal text-destructive">
            {data
              ? tr(locale, `未更新：${error}`, `not updated: ${error}`)
              : tr(locale, `读取失败：${error}`, `could not be read: ${error}`)}
          </span>
        )}
      </div>
      <ul className="flex flex-col gap-2">
        {items.map((item) => {
          const target = item.resume ? `mission:${item.resume.mission}` : item.session_id;
          const probe: Probe = target ? (probes.get(target) ?? { state: "checking" }) : { state: "no", reason: "" };
          const answeredAt = answered.get(item.id);
          const lingering = answeredAt !== undefined && clock - answeredAt >= HIDE_MS;
          const outcome: Outcome | undefined = lingering
            ? {
                state: "done",
                text: tr(
                  locale,
                  "已发送但界面仍保留该提示：终端状态可能尚未变化，或按键未生效",
                  "Sent, still showing: the pane may not have changed yet, or the answer did not take",
                ),
              }
            : outcomes.get(item.id);
          const busy = outcome?.state === "sending";
          return (
            <li
              key={item.id}
              className="min-w-0 rounded-control bg-inset px-3.5 py-2.5 shadow-hairline transition-shadow hover:shadow-raised"
            >
              <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-1 text-caption">
                {itemBadge?.(item)}
                <span className="rounded-chip bg-surface px-1.5 py-0.5 text-micro font-medium uppercase tracking-[0.04em] text-muted-foreground shadow-hairline">
                  {kindText(item.kind)}
                </span>
                {item.session_id && (
                  <button
                    type="button"
                    className="truncate font-medium text-foreground hover:underline"
                    onClick={() => item.session_id && onOpenAgent?.(item.session_id)}
                    title={item.session_id}
                  >
                    {item.agent_id ?? item.session_id}
                  </button>
                )}
                <span className="min-w-0 truncate text-muted-foreground">{item.label}</span>
                {item.detected_at_ms !== null && (
                  <span className="tnum ml-auto shrink-0 text-micro text-faint-foreground">
                    {relativeTime(item.detected_at_ms)}
                  </span>
                )}
              </div>
              {item.summary && item.summary !== item.label && (
                <p className="mt-1.5 break-words text-caption text-foreground">{item.summary}</p>
              )}
              {item.excerpt && item.kind !== "mission_halted" && (
                <pre className="mt-1.5 max-h-32 overflow-auto whitespace-pre-wrap break-words rounded-control bg-surface px-2.5 py-2 font-mono text-micro text-muted-foreground shadow-hairline">
                  {item.excerpt}
                </pre>
              )}
              {item.options.length > 0 ? (
                <div className="mt-2.5 flex flex-wrap gap-1.5">
                  {item.options.map((choice, idx) => (
                    <button
                      key={choice.id}
                      type="button"
                      disabled={probe.state !== "yes" || busy}
                      onClick={() => void answer(item, choice)}
                      title={choice.keys.length ? `presses ${choice.keys.join(", ")}` : undefined}
                      className={cx(
                        "inline-flex h-7 items-center gap-1.5 rounded-control px-2.5 text-caption font-medium transition-[color,background-color,box-shadow] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring disabled:cursor-not-allowed disabled:opacity-50",
                        choice.danger || choice.action === "deny"
                          ? "bg-fail-tint text-destructive shadow-hairline ring-1 ring-destructive/30 ring-inset hover:bg-surface-hover"
                          : "bg-surface text-foreground shadow-btn hover:bg-surface-hover",
                      )}
                    >
                      <KeyCap className="bg-page-canvas text-[10px]">{idx + 1}</KeyCap>
                      <span>{choice.label}</span>
                    </button>
                  ))}
                </div>
              ) : (
                item.session_id && (
                  <p className="mt-1.5 text-caption text-faint-foreground">
                    {tr(
                      locale,
                      "当前屏幕无可点击选项，可打开该 Agent 页面直接输入回复。",
                      "No prompt on its pane: open the agent and type to it.",
                    )}
                  </p>
                )
              )}
              {probe.state === "no" && probe.reason && (
                <p className="mt-1.5 text-caption text-muted-foreground">
                  {tr(locale, `当前只读：${probe.reason}`, `Read-only here: ${probe.reason}`)}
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
                    <ShimmerLabel>{tr(locale, "正在发送…", "Sending…")}</ShimmerLabel>
                  ) : outcome.state === "done" ? (
                    outcome.text
                  ) : (
                    outcome.error
                  )}
                </p>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}
