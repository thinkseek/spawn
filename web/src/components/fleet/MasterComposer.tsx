import { CircleAlert, CircleCheck, Clock, CloudOff, LoaderCircle, SendHorizontal, Trash2 } from "lucide-react";
import { useCallback, useEffect, useId, useRef, useState } from "react";

import { live, postMaster, subscribeAuthEpoch } from "../../api";
import { newKey, textProblem } from "../../input";
import type { MasterMode } from "../../master";
import { MASTER_MODES, MODE_HELP, expired, isMode, masterBody, masterVerdict } from "../../master";
import type { OutboxEntry, SendOutcome } from "../../outbox";
import { Outbox, openOutboxStore } from "../../outbox";
import { KeyCap, PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { cx, tr, useLocale, type Locale } from "../ui";

export interface MasterComposerProps {
  compact?: boolean;
  autoFocus?: boolean;
}

/** The page's one outbox (outbox.ts): IndexedDB when it opens, else memory. */
let outboxOpening: Promise<Outbox> | null = null;
function outbox(): Promise<Outbox> {
  outboxOpening ??= openOutboxStore(typeof indexedDB === "undefined" ? null : indexedDB).then(
    (store) => new Outbox(store),
  );
  return outboxOpening;
}

function localizedModeHelp(locale: Locale, mode: MasterMode): string {
  switch (mode) {
    case "auto":
      return tr(
        locale,
        "运行中立即引导，空闲排队，主控停止时自动唤醒后送达",
        MODE_HELP.auto,
      );
    case "steer":
      return tr(locale, "立即插话引导正在运行的主控", MODE_HELP.steer);
    case "queue":
      return tr(locale, "排队等待主控当前回合结束后读取", MODE_HELP.queue);
    case "restart":
      return tr(locale, "重启主控会话并将本条消息作为新指令", MODE_HELP.restart);
  }
}

/** One send of an outbox entry: its own key, as body and header. */
async function sendEntry(
  entry: OutboxEntry,
  locale: Locale,
): Promise<SendOutcome & { detail?: string }> {
  const mode: MasterMode = isMode(entry.mode) ? entry.mode : "auto";
  const reply = await postMaster(masterBody(entry.text, mode, entry.key));
  const verdict = masterVerdict(reply.status, reply.body);
  if (verdict.state === "sent") {
    const how = verdict.replayed
      ? tr(locale, "幂等去重已接收", "already taken")
      : verdict.woke
        ? tr(locale, "已唤醒主控并送达", "the supervisor was woken")
        : tr(locale, "已送达主控", "taken");
    return { state: "sent", detail: `${how}, #${verdict.command_id}` };
  }
  return verdict.state === "retry"
    ? { state: "retry", error: verdict.error }
    : { state: "refused", error: verdict.error };
}

const failure = (cause: unknown, locale: Locale) =>
  cause instanceof Error ? cause.message : tr(locale, "发生未知错误", "something failed");

type Shown = { key: string; text: string; state: "sent" | "refused"; detail: string };
type Writable = { state: "checking" | "yes" } | { state: "no"; reason: string };

/** How often a waiting outbox is tried again while the page is open. */
const RETRY_MS = 15_000;

/**
 * Master Control (`POST /api/master/message`): a message to the supervisor in
 * one of four modes (auto, steer, queue, restart). A stopped supervisor is
 * woken first, never refused. Each message is written to the durable outbox
 * with an idempotency key before delivery and automatically re-probed on network,
 * visibility, stream reconnect, and auth-epoch changes.
 */
export function MasterComposer({ compact = false, autoFocus = false }: MasterComposerProps = {}) {
  const { locale } = useLocale();
  const [text, setText] = useState("");
  const [mode, setMode] = useState<MasterMode>("auto");
  const [writable, setWritable] = useState<Writable>({ state: "checking" });
  const [waiting, setWaiting] = useState<OutboxEntry[]>([]);
  const [shown, setShown] = useState<Shown[]>([]);
  const [durable, setDurable] = useState(true);
  const [problem, setProblem] = useState<string | null>(null);
  const [trouble, setTrouble] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const id = useId();
  const mounted = useRef(true);

  /** Refresh what the outbox holds and how it keeps it. */
  const showBox = useCallback(async (box: Outbox) => {
    const pending = await box.pending();
    if (!mounted.current) return;
    setWaiting(pending);
    setDurable(box.store.durable);
    if (box.degraded) setTrouble(box.degraded);
  }, []);

  const flush = useCallback(async () => {
    try {
      const box = await outbox();
      const details = new Map<string, string>();
      const result = await box.flush(
        async (entry) => {
          const outcome = await sendEntry(entry, locale);
          if (outcome.detail) details.set(entry.key, outcome.detail);
          return outcome;
        },
        (entry) => expired(entry.mode, entry.created_at_ms, Date.now()),
      );
      if (!mounted.current) return;
      const done: Shown[] = [
        ...result.sent.map((entry) => ({
          key: entry.key,
          text: entry.text,
          state: "sent" as const,
          detail: details.get(entry.key) ?? tr(locale, "已送达", "taken"),
        })),
        ...result.refused.map(({ entry, error }) => ({
          key: entry.key,
          text: entry.text,
          state: "refused" as const,
          detail: error,
        })),
      ];
      if (done.length) {
        setShown((list) => [...done, ...list.filter((row) => !done.some((d) => d.key === row.key))].slice(0, 5));
      }
      await showBox(box);
    } catch (cause) {
      if (mounted.current) {
        setTrouble(tr(locale, `发件箱读取失败：${failure(cause, locale)}`, `The outbox failed: ${failure(cause, locale)}`));
      }
    }
  }, [locale, showBox]);

  const probe = useCallback(async (signal: AbortSignal) => {
    try {
      const reply = await postMaster({ probe: true }, signal);
      const body = reply.body as { writable?: unknown; error?: unknown } | null;
      if (!mounted.current) return;
      if (reply.status === 200 && body?.writable === true) setWritable({ state: "yes" });
      else
        setWritable({
          state: "no",
          reason:
            typeof body?.error === "string"
              ? body.error
              : reply.status === null
                ? tr(
                    locale,
                    "暂时无法联系服务端，网络恢复后将自动重探。",
                    "Cannot reach the server; asked again when the network is back.",
                  )
                : `HTTP ${reply.status}`,
        });
    } catch {
      // Aborted: the composer is gone.
    }
  }, [locale]);

  useEffect(() => {
    mounted.current = true;
    const controller = new AbortController();
    void probe(controller.signal);
    void outbox()
      .then(async (box) => {
        await showBox(box);
        await flush();
      })
      .catch((cause: unknown) => {
        if (mounted.current) {
          setTrouble(
            tr(
              locale,
              `未能打开离线发件箱：${failure(cause, locale)}`,
              `The outbox could not be opened: ${failure(cause, locale)}`,
            ),
          );
        }
      });
    // Back online, shown again, reconnected, or auth-epoch updated: re-probe & flush.
    const again = () => {
      void probe(controller.signal);
      void flush();
    };
    const onVisible = () => {
      if (document.visibilityState === "visible") again();
    };
    window.addEventListener("online", again);
    document.addEventListener("visibilitychange", onVisible);
    const unsubscribeLive = live.subscribe((signal) => {
      if (signal.kind === "ready") again();
    });
    const unsubscribeAuth = subscribeAuthEpoch(() => again());
    const timer = window.setInterval(() => void flush(), RETRY_MS);
    return () => {
      mounted.current = false;
      controller.abort();
      window.removeEventListener("online", again);
      document.removeEventListener("visibilitychange", onVisible);
      unsubscribeLive();
      unsubscribeAuth();
      window.clearInterval(timer);
    };
  }, [flush, locale, probe, showBox]);

  const send = async () => {
    if (busy || writable.state !== "yes") return;
    const wrong = textProblem(text);
    setProblem(wrong);
    if (wrong) return;
    setBusy(true);
    try {
      const box = await outbox();
      // Kept first: if this fails, the text stays in the box, unsent.
      await box.add(newKey(), text, mode);
      setText("");
      setTrouble(box.degraded);
      await showBox(box);
      await flush();
    } catch (cause) {
      setTrouble(
        tr(
          locale,
          `发送与暂存均失败：${failure(cause, locale)}，原文仍保留在输入框中。`,
          `Not sent, and not kept: ${failure(cause, locale)}. The text is still in the box.`,
        ),
      );
    } finally {
      if (mounted.current) setBusy(false);
    }
  };

  const discard = async (key: string) => {
    try {
      const box = await outbox();
      await box.discard(key);
      await showBox(box);
    } catch (cause) {
      setTrouble(
        tr(locale, `丢弃失败：${failure(cause, locale)}`, `Could not discard it: ${failure(cause, locale)}`),
      );
    }
  };

  const sendAnyway = async (key: string) => {
    try {
      const box = await outbox();
      await box.renew(key);
      await flush();
    } catch (cause) {
      setTrouble(
        tr(locale, `重发失败：${failure(cause, locale)}`, `Could not send it: ${failure(cause, locale)}`),
      );
    }
  };

  const ready = writable.state === "yes";
  const now = Date.now();
  return (
    <section
      aria-label={tr(locale, "主控指令台", "Master Control")}
      className={cx("rounded-card bg-surface shadow-card", compact ? "px-3 py-2.5" : "px-4 py-3")}
    >
      <div className="mb-2 flex flex-wrap items-center gap-2 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
        <label htmlFor={id}>{tr(locale, "发消息给主控 (Master)", "To the supervisor")}</label>
        {writable.state === "checking" && (
          <span className="inline-flex items-center gap-1.5 normal-case tracking-normal text-muted-foreground">
            <PixelGridLoader tone="accent" size="xs" />
            <ShimmerLabel>{tr(locale, "正在检测写入权限…", "Probing access…")}</ShimmerLabel>
          </span>
        )}
        {ready && (
          <span className="ml-auto rounded-chip bg-inset px-1.5 py-0.5 text-micro font-medium normal-case tracking-normal text-muted-foreground shadow-hairline">
            {tr(locale, "可直达主控", "Master prompt")}
          </span>
        )}
      </div>

      {/* Unified inset composer + integrated mode & send toolbar */}
      <div
        className={cx(
          "rounded-control bg-inset shadow-inset-field ring-1 ring-inset ring-line transition-[background-color,box-shadow] focus-within:bg-surface focus-within:shadow-raised focus-within:ring-ring",
          !ready && "opacity-75",
        )}
      >
        <textarea
          id={id}
          rows={compact ? 2 : 3}
          autoFocus={autoFocus}
          value={text}
          disabled={!ready}
          placeholder={
            writable.state === "checking"
              ? tr(locale, "正在确认当前会话是否有权限给主控发消息…", "Checking whether this page may write…")
              : ready
                ? tr(
                    locale,
                    `输入发给主控的消息（${mode}）：${localizedModeHelp(locale, mode)}`,
                    `Message the supervisor (${mode}): ${localizedModeHelp(locale, mode)}`,
                  )
                : tr(locale, "当前为只读权限或无法连接主控", "Read-only here")
          }
          onChange={(event) => {
            setText(event.target.value);
            if (problem) setProblem(null);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter" && (event.ctrlKey || event.metaKey) && !event.nativeEvent.isComposing) {
              event.preventDefault();
              void send();
            }
          }}
          className="block min-h-12 w-full resize-y bg-transparent px-3 pt-2.5 pb-1.5 text-label leading-5 text-foreground placeholder:text-faint-foreground focus:outline-none disabled:cursor-not-allowed"
        />

        <div className="flex flex-wrap items-center gap-2 border-t border-surface-border px-2.5 py-1.5">
          <div role="radiogroup" aria-label={tr(locale, "投递模式", "Mode")} className="flex flex-wrap items-center gap-1">
            {MASTER_MODES.map((option) => (
              <button
                key={option}
                type="button"
                role="radio"
                aria-checked={mode === option}
                title={localizedModeHelp(locale, option)}
                onClick={() => setMode(option)}
                className={cx(
                  "rounded-chip px-2 py-0.5 text-caption font-medium transition-[color,background-color,box-shadow] focus-visible:outline-2 focus-visible:outline-ring",
                  mode === option
                    ? option === "restart"
                      ? "bg-surface text-destructive shadow-btn"
                      : "bg-surface text-foreground shadow-btn"
                    : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                )}
              >
                {option}
              </button>
            ))}
          </div>

          <div className="ml-auto flex items-center gap-2">
            <KeyCap className="hidden sm:inline-flex">Ctrl↵</KeyCap>
            <button
              type="button"
              onClick={() => void send()}
              disabled={!ready || busy || text.trim() === ""}
              className={cx(
                "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-chip px-2.5 text-caption font-medium transition-[color,background-color,box-shadow,opacity] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring disabled:cursor-not-allowed disabled:opacity-45",
                ready && text.trim() !== ""
                  ? "bg-primary text-primary-foreground shadow-btn hover:opacity-90"
                  : "bg-surface text-muted-foreground shadow-hairline",
              )}
            >
              {busy ? <LoaderCircle size={13} className="animate-spin" /> : <SendHorizontal size={13} />}
              {tr(locale, "发送", "Send")}
            </button>
          </div>
        </div>
      </div>
      {writable.state === "no" && <p className="mt-1.5 text-caption text-muted-foreground">{writable.reason}</p>}
      {problem && <p className="mt-1.5 text-caption text-destructive">{problem}</p>}
      {trouble && (
        <p role="alert" className="mt-1.5 text-caption text-destructive">
          {trouble}
        </p>
      )}
      {(waiting.length > 0 || shown.length > 0) && (
        <ul className="mt-2 space-y-1.5 text-caption" aria-label={tr(locale, "发往主控的消息状态", "Messages to the supervisor")}>
          {waiting.map((entry) => {
            const held = expired(entry.mode, entry.created_at_ms, now);
            return (
              <li
                key={entry.key}
                className={cx(
                  "flex min-w-0 items-center gap-2 rounded-control bg-inset px-2.5 py-1.5 shadow-hairline",
                  held ? "text-destructive" : "text-warning",
                )}
              >
                {held ? <Clock size={12} className="shrink-0" /> : <CloudOff size={12} className="shrink-0" />}
                <span className="shrink-0 font-medium">
                  {held
                    ? tr(locale, `${entry.mode} 已过期（已暂停自动重发）`, `Expired ${entry.mode}: not sent by itself`)
                    : tr(locale, "等待重发", "Waiting to send")}
                </span>
                <span className="min-w-0 truncate text-muted-foreground" title={entry.text}>
                  {entry.text.replace(/\s+/g, " ")}
                </span>
                {entry.last_error && !held && (
                  <span className="shrink-0 truncate text-faint-foreground" title={entry.last_error}>
                    {tr(
                      locale,
                      `已重试 ${entry.attempts} 次${durable ? "" : "（仅保留在当前标签页）"}`,
                      `tried ${entry.attempts}×${durable ? "" : " (kept in this tab only)"}`,
                    )}
                  </span>
                )}
                <span className="ml-auto flex shrink-0 gap-1">
                  {held && (
                    <button
                      type="button"
                      disabled={!ready}
                      onClick={() => void sendAnyway(entry.key)}
                      title={tr(locale, `按现在的时间立刻重发此 ${entry.mode} 消息`, `Send this ${entry.mode} now, as if written now`)}
                      className="rounded-chip bg-surface px-1.5 py-0.5 text-micro font-medium text-foreground shadow-btn hover:bg-surface-hover disabled:opacity-50"
                    >
                      {tr(locale, "仍然发送", "Send anyway")}
                    </button>
                  )}
                  <button
                    type="button"
                    onClick={() => void discard(entry.key)}
                    title={tr(locale, "丢弃此待发送消息", "Discard: never send this message")}
                    aria-label={tr(locale, "丢弃", "Discard")}
                    className="inline-flex items-center gap-0.5 rounded-chip px-1.5 py-0.5 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground"
                  >
                    <Trash2 size={11} aria-hidden="true" />
                    {tr(locale, "丢弃", "Discard")}
                  </button>
                </span>
              </li>
            );
          })}
          {shown.map((row) => (
            <li
              key={row.key}
              className={cx(
                "flex min-w-0 items-baseline gap-2 rounded-control bg-inset px-2.5 py-1.5 shadow-hairline",
                row.state === "sent" ? "text-success" : "text-destructive",
              )}
            >
              {row.state === "sent" ? (
                <CircleCheck size={12} className="shrink-0 self-center" />
              ) : (
                <CircleAlert size={12} className="shrink-0 self-center" />
              )}
              <span className="shrink-0 font-medium">
                {row.state === "sent" ? tr(locale, "已发送", "Sent") : tr(locale, "未送达", "Not sent")}
              </span>
              <span className="min-w-0 truncate text-muted-foreground" title={row.text}>
                {row.text.replace(/\s+/g, " ")}
              </span>
              <span className="ml-auto shrink-0 truncate text-faint-foreground" title={row.detail}>
                {row.detail}
              </span>
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
