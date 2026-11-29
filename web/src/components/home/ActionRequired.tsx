import { useEffect, useMemo, useRef, useState } from "react";
import { ArrowRight, CircleAlert, CircleCheck, Copy, Flag, Info, Play, ShieldQuestion } from "lucide-react";

import { postApprovalAct, postResume } from "../../api";
import type { PollResult } from "../../api";
import type { Approval, ApprovalOption, Approvals } from "../../approvals";
import {
  actBody,
  actVerdict,
  actionCount,
  kindText,
  mergeActions,
  probeWritable,
  resumeVerdict,
} from "../../approvals";
import { relativeTime } from "../../format";
import type { NeedItem } from "../../home";
import { newKey } from "../../input";
import { HomeCard } from "../aui/HomeCard";
import { Button } from "../aui/kit";
import { PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { FOCUS_RING, cx, sinceText, tr, useLocale } from "../ui";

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

/** What a resume from the page came to. */
type Resumed = { state: "idle" } | { state: "sending" } | { state: "done" } | { state: "refused"; why: string };

/** A halted mission's Resume button with idempotency key per halt. */
function ResumeButton({ resume }: { resume: { mission: number; halt: number } }) {
  const { locale } = useLocale();
  const [key] = useState(() => newKey());
  const [resumed, setResumed] = useState<Resumed>({ state: "idle" });
  const unreachable = tr(locale, "无法连接服务端", "Server not reachable");
  const send = () => {
    setResumed({ state: "sending" });
    void postResume(resume.mission, { halt: resume.halt, key }).then(
      ({ status, body }) => {
        if (status === 202) {
          setResumed({ state: "done" });
          return;
        }
        const error = (body as { error?: unknown } | null)?.error;
        setResumed({
          state: "refused",
          why: typeof error === "string" ? error : status === null ? unreachable : `HTTP ${status}`,
        });
      },
      () => setResumed({ state: "refused", why: unreachable }),
    );
  };
  return (
    <span className="inline-flex min-w-0 items-center gap-1.5">
      {resumed.state === "refused" && (
        <span className="max-w-64 truncate text-micro text-destructive" title={resumed.why}>
          {resumed.why}
        </span>
      )}
      <Button
        variant="secondary"
        size="sm"
        onClick={send}
        disabled={resumed.state === "sending" || resumed.state === "done"}
        loading={resumed.state === "sending"}
        title={tr(locale, `恢复任务 #${resume.mission}`, `Resume mission #${resume.mission}`)}
        icon={<Play size={12} aria-hidden="true" />}
      >
        {resumed.state === "sending"
          ? tr(locale, "恢复中…", "Resuming")
          : resumed.state === "done"
            ? tr(locale, "已恢复", "Resumed")
            : tr(locale, "恢复运行", "Resume")}
      </Button>
    </span>
  );
}

/** A CLI command to copy, for an item the page cannot act on itself. */
function CopyCommand({ command }: { command: string }) {
  const { locale } = useLocale();
  const [copied, setCopied] = useState(false);
  return (
    <span className="inline-flex min-w-0 max-w-full items-center gap-1.5">
      <code className="min-w-0 truncate rounded-chip bg-inset px-1.5 py-0.5 font-mono text-micro text-foreground select-all">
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
        title={tr(locale, "复制命令", "Copy command")}
        icon={<Copy size={11} aria-hidden="true" />}
      >
        {copied ? tr(locale, "已复制", "Copied") : tr(locale, "复制", "Copy")}
      </Button>
    </span>
  );
}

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

function OpenAgent({ session, onOpenAgent }: { session: string; onOpenAgent: (session: string) => void }) {
  const { locale } = useLocale();
  return (
    <Button
      variant="secondary"
      size="sm"
      onClick={() => onOpenAgent(session)}
      iconRight={<ArrowRight size={12} aria-hidden="true" />}
    >
      {tr(locale, "查看", "Open")}
    </Button>
  );
}

function NeedRow({ item, onOpenAgent }: { item: NeedItem; onOpenAgent: (session: string) => void }) {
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
            <span className="tnum shrink-0 text-caption text-faint-foreground">{sinceText(item.since_ms)}</span>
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
        {item.session && <OpenAgent session={item.session} onOpenAgent={onOpenAgent} />}
      </div>
    </li>
  );
}

/**
 * Home's one "Action Required" card: the owner's "Needs you" items and the
 * approvals queue (`GET /api/approvals`: prompts to answer on a live pane,
 * one button per answer), both read by App, folded so each thing shows once
 * (approvals.ts `mergeActions`); the sidebar badge counts the same fold.
 * An answer is `POST /api/approvals/<session_id>/act` with the item's
 * `approval_id` and an idempotency key, sent once more with the same key
 * when the server was not reached. An answered item hides for at most 12 s.
 * Nothing renders while nothing waits.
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
  const merged = useMemo(() => mergeActions(needs, queue), [needs, queue]);
  // Show a hidden item again when its time is up.
  useEffect(() => {
    if (answered.size === 0) return;
    const next = Math.min(...[...answered.values()].map((at) => at + HIDE_MS));
    if (next <= clock) return;
    const timer = window.setTimeout(() => setClock(Date.now()), next - Date.now() + 50);
    return () => window.clearTimeout(timer);
  }, [answered, clock]);
  const probes = useProbes(merged.approvals);
  // A new reading of the queue is the truth: forget what it no longer lists.
  useEffect(() => {
    if (!data) return;
    const listed = new Set(data.items.map((item) => item.id));
    setAnswered((map) => new Map([...map].filter(([id]) => listed.has(id))));
  }, [data]);

  const total = merged.approvals.length + merged.needs.length;
  if (!error && total === 0) return null;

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
      {total > 0 && (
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
                        {relativeTime(item.detected_at_ms)}
                      </span>
                    )}
                  </div>
                  {(item.agent_id ?? item.session_id) && item.label && (
                    <p className="mt-0.5 break-words text-caption text-muted-foreground">{item.label}</p>
                  )}
                  {item.summary && item.summary !== item.label && (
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
                    {item.options.length === 0 && item.session_id && (
                      <span className="text-caption text-faint-foreground">
                        {tr(locale, "这里没有可直接回答的选项，请打开 Agent 回复。", "Nothing to answer here: open the agent to reply.")}
                      </span>
                    )}
                    {item.session_id && <OpenAgent session={item.session_id} onOpenAgent={onOpenAgent} />}
                  </div>
                  {probe.state === "no" && probe.reason && (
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
          {merged.needs.map((item) => (
            <NeedRow key={item.key} item={item} onOpenAgent={onOpenAgent} />
          ))}
        </ul>
      )}
    </HomeCard>
  );
}
