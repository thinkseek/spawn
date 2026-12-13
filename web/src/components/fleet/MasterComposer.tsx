import {
  AlertTriangle,
  CircleAlert,
  CircleCheck,
  Clock,
  CloudOff,
  LoaderCircle,
  RotateCcw,
  SendHorizontal,
  ShieldAlert,
  Trash2,
} from "lucide-react";
import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";

import {
  getServeToken,
  live,
  postMaster,
  subscribeAuthEpoch,
  subscribeAuthSync,
  type AuthSessionInfo,
} from "../../api";
import { preferredDraftStorage } from "../../browserStorage";
import {
  draftBlocks,
  draftIdentityScope,
  draftStorageKey,
  expectedPrincipalTag,
  parseScopedDraft,
  readScopedDraft,
  splitBlocks,
  writeScopedDraft,
  type DraftScope,
} from "../../composerErgonomics";
import { useStableCallback } from "../../hooks/useStableCallback";
import { newKey, textProblem } from "../../input";
import type { MasterMode } from "../../master";
import type { MasterContext } from "../../masterContext";
import { expired, isMode, masterBody, masterVerdict, modeText } from "../../master";
import type { OutboxEntry, OutboxScope, SendOutcome } from "../../outbox";
import { Outbox, openOutboxStore } from "../../outbox";
import { classifyTokenRole } from "../../token";
import { KeyCap, PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { CopyTextButton, blockedDeliveryLabel, cx, tr, useLocale, type Locale } from "../ui";

export interface MasterComposerProps {
  autoFocus?: boolean;
  /** The page anchor the message is about, when the drawer holds one. It
   * goes with every send made while it is shown; an entry kept in the
   * outbox and retried after a reload is sent without it (the anchor is the
   * open page's, not the message's). */
  context?: MasterContext;
  /** Verified auth session (isolates drafts & outbox across accounts/rotations). */
  authSession?: AuthSessionInfo | null;
}

/** The page's one outbox (outbox.ts): IndexedDB when it opens, else memory. */
let outboxOpening: Promise<Outbox> | null = null;
function outbox(): Promise<Outbox> {
  outboxOpening ??= openOutboxStore(typeof indexedDB === "undefined" ? null : indexedDB).then(
    (store) => new Outbox(store),
  );
  return outboxOpening;
}

/** One send of an outbox entry: its own key, as body and header, and the
 * drawer's active anchor when it has one. Auth/target refusals block
 * auto-delivery while keeping the entry so the operator can recover text. */
async function sendEntry(
  entry: OutboxEntry,
  locale: Locale,
  context?: MasterContext,
): Promise<SendOutcome & { detail?: string }> {
  const mode: MasterMode = isMode(entry.mode) ? entry.mode : "auto";
  const extraHeaders = entry.expected_principal
    ? { "X-Spawn-Expected-Principal": entry.expected_principal }
    : undefined;
  const reply = await postMaster(
    masterBody(entry.text, mode, entry.key, context),
    undefined,
    undefined,
    extraHeaders,
  );
  const verdict = masterVerdict(reply.status, reply.body);
  if (verdict.state === "sent") {
    const receipt = verdict.replayed
      ? tr(locale, "重复提交已合并", "duplicate merged")
      : verdict.woke
        ? tr(locale, "已唤醒主控", "Master was woken")
        : undefined;
    return receipt ? { state: "sent", detail: receipt } : { state: "sent" };
  }
  if (verdict.state === "retry") {
    return { state: "retry", error: verdict.error };
  }
  if (verdict.status === 401 || verdict.status === 403) {
    return { state: "blocked", kind: "auth_changed", error: verdict.error };
  }
  if (verdict.status === 404) {
    return { state: "blocked", kind: "target_changed", error: verdict.error };
  }
  return { state: "blocked", kind: "refused", error: verdict.error };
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
 * visibility, stream reconnect, and auth-epoch changes. The page shows none of
 * that machinery: only "Delivered" or "Offline, will send".
 */
export function MasterComposer({
  autoFocus = false,
  context,
  authSession = null,
}: MasterComposerProps = {}) {
  const { locale } = useLocale();
  const [authVersion, setAuthVersion] = useState(0);
  useEffect(() => {
    const bump = () => setAuthVersion((n) => n + 1);
    const unsubEpoch = subscribeAuthEpoch(bump);
    const unsubSync = subscribeAuthSync(bump);
    return () => {
      unsubEpoch();
      unsubSync();
    };
  }, []);
  const activeToken = getServeToken();
  const roleKind =
    authSession !== null
      ? authSession.can_mutate || authSession.role === "operator"
        ? "operator"
        : "viewer"
      : classifyTokenRole(activeToken).kind;
  const identityScope = useMemo(
    () => draftIdentityScope(activeToken, roleKind, authSession),
    [activeToken, roleKind, authSession, authVersion],
  );
  const expectedPrincipal = useMemo(() => expectedPrincipalTag(authSession), [authSession]);
  const masterProject =
    typeof window !== "undefined" && window.location?.origin
      ? window.location.origin
      : "local";
  const draftScope: DraftScope = useMemo(
    () => ({ identity: identityScope, project: masterProject, session: "master" }),
    [identityScope, masterProject],
  );
  const outboxScope: OutboxScope = useMemo(
    () => ({ identity: identityScope, project: masterProject }),
    [identityScope, masterProject],
  );
  // Every send reads the anchor the drawer holds now, not the one of the
  // render that created the flush loop.
  const sendWithContext = useStableCallback((entry: OutboxEntry) =>
    sendEntry(entry, locale, context),
  );
  const [text, setText] = useState("");
  const [draftStorageUnavailable, setDraftStorageUnavailable] = useState(
    () => preferredDraftStorage() === null,
  );
  const lastLocalEditAtRef = useRef(0);
  const [writable, setWritable] = useState<Writable>({ state: "checking" });
  const [waiting, setWaiting] = useState<OutboxEntry[]>([]);
  const [shown, setShown] = useState<Shown[]>([]);
  const [durable, setDurable] = useState(true);
  const [problem, setProblem] = useState<string | null>(null);
  const [trouble, setTrouble] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const id = useId();
  const mounted = useRef(true);

  const persistDraft = useCallback(
    (nextText: string) => {
      const store = preferredDraftStorage();
      if (!store) {
        setDraftStorageUnavailable(true);
        return;
      }
      if (!nextText) {
        const ok = writeScopedDraft(store, draftScope, null);
        if (!ok) setDraftStorageUnavailable(true);
        return;
      }
      const ok = writeScopedDraft(store, draftScope, {
        version: 2,
        id: "master-draft",
        identity: draftScope.identity,
        project: draftScope.project,
        session: draftScope.session,
        blocks: draftBlocks(nextText, []),
        updatedAtMs: Date.now(),
      });
      setDraftStorageUnavailable(!ok);
    },
    [draftScope],
  );

  // Hydrate scoped Master draft when identity/project changes; never auto-send.
  useEffect(() => {
    if (roleKind === "viewer") {
      setText("");
      return;
    }
    const store = preferredDraftStorage();
    setDraftStorageUnavailable(store === null);
    const saved = readScopedDraft(store, draftScope);
    setText(saved ? splitBlocks(saved.blocks).text : "");
  }, [draftScope, roleKind]);

  // Cross-tab draft sync for Master composer.
  useEffect(() => {
    if (roleKind === "viewer" || typeof window === "undefined") return;
    const key = draftStorageKey(draftScope);
    const onStorage = (event: StorageEvent) => {
      if (event.key !== key) return;
      const incoming = parseScopedDraft(event.newValue, draftScope);
      if (!incoming) {
        setText("");
        return;
      }
      if (incoming.updatedAtMs <= lastLocalEditAtRef.current) return;
      setText(splitBlocks(incoming.blocks).text);
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, [draftScope, roleKind]);

  /** Refresh what the outbox holds for this identity/project and how it keeps it. */
  const showBox = useCallback(
    async (box: Outbox) => {
      const pending = await box.pending(outboxScope);
      if (!mounted.current) return;
      setWaiting(pending);
      setDurable(box.store.durable);
      if (box.degraded) setTrouble(box.degraded);
    },
    [outboxScope],
  );

  const flush = useCallback(async () => {
    if (roleKind === "viewer") return;
    try {
      const box = await outbox();
      const details = new Map<string, string>();
      const result = await box.flush(
        async (entry) => {
          const outcome = await sendWithContext(entry);
          if (outcome.detail) details.set(entry.key, outcome.detail);
          return outcome;
        },
        (entry) => expired(entry.mode, entry.created_at_ms, Date.now()),
        outboxScope,
      );
      if (!mounted.current) return;
      const done: Shown[] = [
        ...result.sent.map((entry) => ({
          key: entry.key,
          text: entry.text,
          state: "sent" as const,
          detail: details.get(entry.key) ?? "",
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
  }, [locale, outboxScope, roleKind, sendWithContext, showBox]);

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
      await box.add(newKey(), text, "auto", {
        identity: identityScope,
        project: masterProject,
        expected_principal: expectedPrincipal,
      });
      setText("");
      persistDraft("");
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
      await box.renew(key, outboxScope);
      await flush();
    } catch (cause) {
      setTrouble(
        tr(locale, `重发失败：${failure(cause, locale)}`, `Could not send it: ${failure(cause, locale)}`),
      );
    }
  };

  const recoverText = async (entry: OutboxEntry) => {
    lastLocalEditAtRef.current = Date.now();
    setText(entry.text);
    persistDraft(entry.text);
    await discard(entry.key);
  };

  const ready = writable.state === "yes";
  const now = Date.now();
  const entryLabel = (raw: string) => modeText(isMode(raw) ? raw : "auto", locale).label;
  return (
    <section aria-label={tr(locale, "发消息给主控", "Message Master")} className="rounded-card bg-surface px-4 py-3 shadow-card">
      <label htmlFor={id} className="sr-only">
        {tr(locale, "发给主控的消息", "Message to Master")}
      </label>
      {writable.state === "checking" && (
        <p className="mb-2 inline-flex items-center gap-1.5 text-caption text-muted-foreground">
          <PixelGridLoader tone="accent" size="xs" />
          <ShimmerLabel>{tr(locale, "正在连接主控…", "Connecting to Master…")}</ShimmerLabel>
        </p>
      )}

      {/* Unified inset composer + integrated mode & send toolbar */}
      <div
        className={cx(
          "rounded-control bg-inset shadow-inset-field ring-1 ring-inset ring-line transition-[background-color,box-shadow] focus-within:bg-surface focus-within:shadow-raised focus-within:ring-ring",
          !ready && "opacity-75",
        )}
      >
        <textarea
          id={id}
          rows={3}
          autoFocus={autoFocus}
          value={text}
          disabled={!ready}
          placeholder={
            writable.state === "checking"
              ? tr(locale, "正在确认当前会话是否有权限给主控发消息…", "Checking whether this page may write…")
              : ready
                ? tr(locale, "输入发给主控的消息…", "Message Master…")
                : tr(locale, "当前为只读，无法给主控发消息", "Read-only: cannot message Master")
          }
          onChange={(event) => {
            lastLocalEditAtRef.current = Date.now();
            setText(event.target.value);
            persistDraft(event.target.value);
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

        <div className="flex flex-wrap items-center justify-end gap-2 border-t border-surface-border px-2.5 py-1.5">
          <div className="flex items-center gap-2">
            <span className="hidden sm:inline-flex">
              <KeyCap>Ctrl↵</KeyCap>
            </span>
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
      {(draftStorageUnavailable || !durable) && (
        <div
          role="alert"
          data-master-storage-warning=""
          className="mt-1.5 flex flex-wrap items-center gap-2 rounded-control bg-wait-tint px-2.5 py-1.5 text-caption text-warning"
        >
          <AlertTriangle size={13} className="shrink-0" aria-hidden="true" />
          <span className="min-w-0 flex-1">
            {tr(
              locale,
              "浏览器不允许本地存储或存储空间不足，草稿与待发消息仅保存在本页内存中。",
              "Browser storage is blocked or full: drafts and pending messages stay in this tab only.",
            )}
          </span>
          {text.trim() !== "" && (
            <CopyTextButton
              locale={locale}
              text={text}
              label={tr(locale, "复制草稿", "Copy draft")}
            />
          )}
        </div>
      )}
      {trouble && (
        <p role="alert" className="mt-1.5 text-caption text-destructive">
          {trouble}
        </p>
      )}
      {(waiting.length > 0 || shown.length > 0) && (
        <ul className="mt-2 space-y-1.5 text-caption" aria-label={tr(locale, "发往主控的消息状态", "Messages to the supervisor")}>
          {waiting.map((entry) => {
            const blocked = entry.blocked ?? null;
            const held = !blocked && expired(entry.mode, entry.created_at_ms, now);
            return (
              <li
                key={entry.key}
                className={cx(
                  "flex min-w-0 flex-wrap items-center gap-2 rounded-control bg-inset px-2.5 py-1.5 shadow-hairline",
                  blocked || held ? "text-destructive" : "text-warning",
                )}
              >
                {blocked ? (
                  <ShieldAlert size={12} className="shrink-0" />
                ) : held ? (
                  <Clock size={12} className="shrink-0" />
                ) : (
                  <CloudOff size={12} className="shrink-0" />
                )}
                <span className="shrink-0 font-medium">
                  {blocked
                    ? blockedDeliveryLabel(locale, blocked.kind)
                    : held
                      ? tr(locale, `${entryLabel(entry.mode)}已过期，未自动发送`, `${entryLabel(entry.mode)} expired, not sent`)
                      : tr(locale, "离线待发送", "Offline, will send")}
                </span>
                <span className="min-w-0 truncate text-muted-foreground" title={entry.text}>
                  {entry.text.replace(/\s+/g, " ")}
                </span>
                {blocked ? (
                  <span className="shrink-0 truncate text-faint-foreground" title={blocked.reason}>
                    {blocked.reason}
                  </span>
                ) : (
                  entry.last_error &&
                  !held && (
                    <span className="shrink-0 truncate text-faint-foreground" title={entry.last_error}>
                      {tr(
                        locale,
                        `已重试 ${entry.attempts} 次${durable ? "" : "（仅保留在当前标签页）"}`,
                        `tried ${entry.attempts}×${durable ? "" : " (kept in this tab only)"}`,
                      )}
                    </span>
                  )
                )}
                <span className="ml-auto flex shrink-0 gap-1">
                  {held && (
                    <button
                      type="button"
                      disabled={!ready}
                      onClick={() => void sendAnyway(entry.key)}
                      title={tr(locale, "立刻按现在的时间重新发送", "Send it now, as if written now")}
                      className="rounded-chip bg-surface px-1.5 py-0.5 text-micro font-medium text-foreground shadow-btn hover:bg-surface-hover disabled:opacity-50"
                    >
                      {tr(locale, "仍然发送", "Send anyway")}
                    </button>
                  )}
                  {ready && (
                    <button
                      type="button"
                      onClick={() => void recoverText(entry)}
                      className="inline-flex items-center gap-0.5 rounded-chip bg-surface px-1.5 py-0.5 text-micro font-medium text-foreground shadow-hairline hover:bg-surface-hover"
                    >
                      <RotateCcw size={11} aria-hidden="true" />
                      {tr(locale, "找回原文", "Recover")}
                    </button>
                  )}
                  <CopyTextButton
                    locale={locale}
                    text={entry.text}
                    label={tr(locale, "复制", "Copy")}
                  />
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
                {row.state === "sent" ? tr(locale, "已送达", "Delivered") : tr(locale, "未送达", "Not sent")}
              </span>
              <span className="min-w-0 truncate text-muted-foreground" title={row.text}>
                {row.text.replace(/\s+/g, " ")}
              </span>
              {row.detail && (
                <span className="ml-auto shrink-0 truncate text-faint-foreground" title={row.detail}>
                  {row.detail}
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
