import { CircleAlert, CircleCheck, LoaderCircle, SendHorizontal } from "lucide-react";
import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { postMaster, type AuthSessionInfo } from "../../api";
import { preferredDraftStorage } from "../../browserStorage";
import {
  draftBlocks,
  readScopedDraft,
  splitBlocks,
  writeScopedDraft,
  type DraftScope,
} from "../../composerErgonomics";
import { useAuthReset, useMountedRef } from "../../hooks/useCommon";
import { useStableCallback } from "../../hooks/useStableCallback";
import { newKey, textProblem } from "../../input";
import { expired, isMode, masterBody, masterVerdict, modeText, type MasterMode } from "../../master";
import type { MasterContext } from "../../masterContext";
import { Outbox, openOutboxStore, type OutboxEntry, type OutboxScope, type SendOutcome } from "../../outbox";
import { resolveSessionRole, type SessionRole } from "../../token";
import {
  OutboxItemRow,
  StorageUnavailableWarning,
  useAuthIdentityScope,
  useLiveReconnect,
  useScopedDraftStorage,
} from "../agents/terminalPrimitives";
import { KeyCap, PixelGridLoader, ShimmerLabel } from "../BeautifulPrimitives";
import { FOCUS_RING, blockedDeliveryLabel, cx, tr, useLocale, type Locale } from "../ui";

export interface MasterComposerProps {
  autoFocus?: boolean;
  context?: MasterContext;
  authSession?: AuthSessionInfo | null;
  readOnly?: boolean;
  role?: SessionRole;
}

let outboxOpening: Promise<Outbox> | null = null;
const outbox = () =>
  (outboxOpening ??= openOutboxStore(typeof indexedDB === "undefined" ? null : indexedDB).then(
    (s) => new Outbox(s),
  ));

async function sendEntry(
  entry: OutboxEntry,
  locale: Locale,
  context?: MasterContext,
): Promise<SendOutcome & { detail?: string }> {
  const mode: MasterMode = isMode(entry.mode) ? entry.mode : "auto";
  const reply = await postMaster(
    masterBody(entry.text, mode, entry.key, context),
    undefined,
    undefined,
    entry.expected_principal ? { "X-Spawn-Expected-Principal": entry.expected_principal } : undefined,
  );
  const verdict = masterVerdict(reply.status, reply.body);
  if (verdict.state === "sent") {
    const detail = verdict.replayed
      ? tr(locale, "重复提交已合并", "duplicate merged")
      : verdict.woke
        ? tr(locale, "已唤醒主控", "Master was woken")
        : undefined;
    return detail ? { state: "sent", detail } : { state: "sent" };
  }
  if (verdict.state === "retry") return { state: "retry", error: verdict.error };
  const kind =
    verdict.status === 401 || verdict.status === 403
      ? "auth_changed"
      : verdict.status === 404
        ? "target_changed"
        : "refused";
  return { state: "blocked", kind, error: verdict.error };
}

const failure = (cause: unknown, locale: Locale) =>
  cause instanceof Error ? cause.message : tr(locale, "发生未知错误", "something failed");
type Shown = { key: string; text: string; state: "sent" | "refused"; detail: string };
type Writable = { state: "checking" | "yes" } | { state: "no"; reason: string };
const RETRY_MS = 15_000;

export function MasterComposer({
  autoFocus = false,
  context,
  authSession = null,
  readOnly,
  role,
}: MasterComposerProps = {}) {
  const { locale, t } = useLocale();
  const verifiedRole: SessionRole | undefined =
    role ??
    (authSession
      ? authSession.can_mutate || authSession.role === "operator"
        ? { kind: "operator" }
        : { kind: "viewer", expiresAtMs: Number.MAX_SAFE_INTEGER }
      : undefined);
  const roleKind = resolveSessionRole(verifiedRole, readOnly).kind;
  const { identityScope, expectedPrincipal, pageOrigin: masterProject } = useAuthIdentityScope(
    roleKind,
    authSession,
  );
  const draftScope: DraftScope = useMemo(
    () => ({ identity: identityScope, project: masterProject, session: "master" }),
    [identityScope, masterProject],
  );
  const outboxScope: OutboxScope = useMemo(
    () => ({ identity: identityScope, project: masterProject }),
    [identityScope, masterProject],
  );
  const sendWithContext = useStableCallback((entry: OutboxEntry) => sendEntry(entry, locale, context));

  const [text, setText] = useState("");
  const [draftStorageUnavailable, setDraftStorageUnavailable] = useState(
    () => preferredDraftStorage() === null,
  );
  const lastLocalEditAtRef = useRef(0);
  const probeCtrlRef = useRef<AbortController | null>(null);
  const [writable, setWritable] = useState<Writable>({ state: "checking" });
  const [waiting, setWaiting] = useState<OutboxEntry[]>([]);
  const [shown, setShown] = useState<Shown[]>([]);
  const [durable, setDurable] = useState(true);
  const [problem, setProblem] = useState<string | null>(null);
  const [trouble, setTrouble] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const id = useId();
  const mounted = useMountedRef();

  const persistDraft = useCallback(
    (nextText: string) => {
      const store = preferredDraftStorage();
      if (!store) return setDraftStorageUnavailable(true);
      const ok = writeScopedDraft(
        store,
        draftScope,
        nextText
          ? {
              version: 2,
              id: "master-draft",
              ...draftScope,
              blocks: draftBlocks(nextText, []),
              updatedAtMs: Date.now(),
            }
          : null,
      );
      if (!ok || nextText) setDraftStorageUnavailable(!ok);
    },
    [draftScope],
  );

  useEffect(() => {
    if (roleKind === "viewer") return setText("");
    const store = preferredDraftStorage();
    setDraftStorageUnavailable(store === null);
    const saved = readScopedDraft(store, draftScope);
    setText(saved ? splitBlocks(saved.blocks).text : "");
  }, [draftScope, roleKind]);

  useScopedDraftStorage(draftScope, roleKind !== "viewer", lastLocalEditAtRef, (incoming) =>
    setText(incoming ? splitBlocks(incoming.blocks).text : ""),
  );

  const showBox = useCallback(
    async (box: Outbox) => {
      const pending = await box.pending(outboxScope);
      if (!mounted.current) return;
      setWaiting(pending);
      setDurable(box.store.durable);
      if (box.degraded) setTrouble(box.degraded);
    },
    [mounted, outboxScope],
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
        ...result.sent.map((e) => ({
          key: e.key,
          text: e.text,
          state: "sent" as const,
          detail: details.get(e.key) ?? "",
        })),
        ...result.refused.map(({ entry, error }) => ({
          key: entry.key,
          text: entry.text,
          state: "refused" as const,
          detail: error,
        })),
      ];
      if (done.length) {
        setShown((list) =>
          [...done, ...list.filter((r) => !done.some((d) => d.key === r.key))].slice(0, 5),
        );
      }
      await showBox(box);
    } catch (cause) {
      if (mounted.current) {
        setTrouble(t(`发件箱读取失败：${failure(cause, locale)}`, `The outbox failed: ${failure(cause, locale)}`));
      }
    }
  }, [locale, mounted, outboxScope, roleKind, sendWithContext, showBox, t]);

  const probe = useCallback(async () => {
    probeCtrlRef.current?.abort();
    if (roleKind === "viewer") {
      setWritable({
        state: "no",
        reason: t("当前为只读，无法给主控发消息", "Read-only: cannot message Master"),
      });
      return;
    }
    const ctrl = new AbortController();
    probeCtrlRef.current = ctrl;
    try {
      const reply = await postMaster({ probe: true }, ctrl.signal);
      const body = reply.body as { writable?: unknown; error?: unknown } | null;
      if (!mounted.current) return;
      if (reply.status === 200 && body?.writable === true) return setWritable({ state: "yes" });
      setWritable({
        state: "no",
        reason:
          typeof body?.error === "string"
            ? body.error
            : reply.status === null
              ? t(
                  "暂时无法联系服务端，网络恢复后将自动重探。",
                  "Cannot reach the server; asked again when the network is back.",
                )
              : `HTTP ${reply.status}`,
      });
    } catch {
      /* aborted */
    }
  }, [mounted, roleKind, t]);

  const retrySync = useStableCallback(() => {
    void probe();
    void flush();
  });
  useLiveReconnect(retrySync);
  useAuthReset(retrySync);

  useEffect(() => {
    void probe();
    void outbox()
      .then(async (box) => {
        await showBox(box);
        await flush();
      })
      .catch((cause: unknown) => {
        if (mounted.current) {
          setTrouble(
            t(`未能打开离线发件箱：${failure(cause, locale)}`, `The outbox could not be opened: ${failure(cause, locale)}`),
          );
        }
      });
    const timer = window.setInterval(() => void flush(), RETRY_MS);
    return () => {
      probeCtrlRef.current?.abort();
      window.clearInterval(timer);
    };
  }, [flush, locale, mounted, probe, showBox, t]);

  const runOutbox = async (fn: (box: Outbox) => Promise<void>, zhErr: string, enErr: string) => {
    try {
      await fn(await outbox());
    } catch (cause) {
      setTrouble(t(`${zhErr}：${failure(cause, locale)}`, `${enErr}: ${failure(cause, locale)}`));
    }
  };

  const send = async () => {
    if (busy || writable.state !== "yes" || roleKind === "viewer") return;
    const wrong = textProblem(text);
    setProblem(wrong);
    if (wrong) return;
    setBusy(true);
    try {
      const box = await outbox();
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
        t(
          `发送与暂存均失败：${failure(cause, locale)}，原文仍保留在输入框中。`,
          `Not sent, and not kept: ${failure(cause, locale)}. The text is still in the box.`,
        ),
      );
    } finally {
      if (mounted.current) setBusy(false);
    }
  };

  const discard = (key: string) =>
    runOutbox(async (box) => {
      await box.discard(key);
      await showBox(box);
    }, "丢弃失败", "Could not discard it");
  const sendAnyway = (key: string) =>
    runOutbox(async (box) => {
      await box.renew(key, outboxScope);
      await flush();
    }, "重发失败", "Could not send it");
  const recoverText = async (entry: OutboxEntry) => {
    lastLocalEditAtRef.current = Date.now();
    setText(entry.text);
    persistDraft(entry.text);
    await discard(entry.key);
  };

  const effectiveWritable: Writable =
    roleKind === "viewer"
      ? { state: "no", reason: t("当前为只读，无法给主控发消息", "Read-only: cannot message Master") }
      : writable;
  const ready = effectiveWritable.state === "yes";
  const now = Date.now();
  const entryLabel = (raw: string) => modeText(isMode(raw) ? raw : "auto", locale).label;

  return (
    <section
      aria-label={t("发消息给主控", "Message Master")}
      className="rounded-card bg-surface px-4 py-3 shadow-card"
    >
      <label htmlFor={id} className="sr-only">
        {t("发给主控的消息", "Message to Master")}
      </label>
      {effectiveWritable.state === "checking" && (
        <p className="mb-2 inline-flex items-center gap-1.5 text-caption text-muted-foreground">
          <PixelGridLoader tone="accent" size="xs" />
          <ShimmerLabel>{t("正在连接主控…", "Connecting to Master…")}</ShimmerLabel>
        </p>
      )}
      <div
        className={cx(
          "rounded-control bg-inset shadow-inset-field ring-1 ring-inset ring-line",
          "transition-[background-color,box-shadow] focus-within:bg-surface",
          "focus-within:shadow-raised focus-within:ring-ring",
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
            effectiveWritable.state === "checking"
              ? t("正在确认当前会话是否有权限给主控发消息…", "Checking whether this page may write…")
              : ready
                ? t("输入发给主控的消息…", "Message Master…")
                : t("当前为只读，无法给主控发消息", "Read-only: cannot message Master")
          }
          onChange={(e) => {
            lastLocalEditAtRef.current = Date.now();
            setText(e.target.value);
            persistDraft(e.target.value);
            if (problem) setProblem(null);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter" && (e.ctrlKey || e.metaKey) && !e.nativeEvent.isComposing) {
              e.preventDefault();
              void send();
            }
          }}
          className={cx(
            "block min-h-12 w-full resize-y bg-transparent px-3 pt-2.5 pb-1.5 text-label leading-5",
            "text-foreground placeholder:text-faint-foreground focus:outline-none disabled:cursor-not-allowed",
          )}
        />
        <div className="flex flex-wrap items-center justify-end gap-2 border-t border-surface-border px-2.5 py-1.5">
          <span className="hidden sm:inline-flex">
            <KeyCap>Ctrl↵</KeyCap>
          </span>
          <button
            type="button"
            onClick={() => void send()}
            disabled={!ready || busy || text.trim() === ""}
            className={cx(
              "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-chip px-2.5 text-caption font-medium",
              "transition-[color,background-color,box-shadow,opacity] disabled:cursor-not-allowed disabled:opacity-45",
              FOCUS_RING,
              ready && text.trim() !== ""
                ? "bg-primary text-primary-foreground shadow-btn hover:opacity-90"
                : "bg-surface text-muted-foreground shadow-hairline",
            )}
          >
            {busy ? <LoaderCircle size={13} className="animate-spin" /> : <SendHorizontal size={13} />}
            {t("发送", "Send")}
          </button>
        </div>
      </div>
      {effectiveWritable.state === "no" && <p className="mt-1.5 text-caption text-muted-foreground">{effectiveWritable.reason}</p>}
      {problem && <p className="mt-1.5 text-caption text-destructive">{problem}</p>}
      {(draftStorageUnavailable || !durable) && (
        <StorageUnavailableWarning
          locale={locale}
          dataAttr="data-master-storage-warning"
          className="mt-1.5"
          copyText={text}
          message={t(
            "浏览器不允许本地存储或存储空间不足，草稿与待发消息仅保存在本页内存中。",
            "Browser storage is blocked or full: drafts and pending messages stay in this tab only.",
          )}
        />
      )}
      {trouble && (
        <p role="alert" className="mt-1.5 text-caption text-destructive">
          {trouble}
        </p>
      )}
      {(waiting.length > 0 || shown.length > 0) && (
        <ul
          className="mt-2 space-y-1.5 text-caption"
          aria-label={t("发往主控的消息状态", "Messages to the supervisor")}
        >
          {waiting.map((entry) => {
            const blocked = entry.blocked ?? null;
            const held = !blocked && expired(entry.mode, entry.created_at_ms, now);
            const detail = blocked
              ? blocked.reason
              : entry.last_error && !held
                ? t(
                    `已重试 ${entry.attempts} 次${durable ? "" : "（仅保留在当前标签页）"}`,
                    `tried ${entry.attempts}×${durable ? "" : " (kept in this tab only)"}`,
                  )
                : null;
            return (
              <OutboxItemRow
                key={entry.key}
                locale={locale}
                kind={blocked ? "blocked" : held ? "held" : "pending"}
                statusLabel={
                  blocked
                    ? blockedDeliveryLabel(locale, blocked.kind)
                    : held
                      ? t(`${entryLabel(entry.mode)}已过期，未自动发送`, `${entryLabel(entry.mode)} expired, not sent`)
                      : t("离线待发送", "Offline, will send")
                }
                text={entry.text}
                textTone="text-muted-foreground"
                rowClassName={cx("bg-inset", blocked || held ? "text-destructive" : "text-warning")}
                detail={detail}
                detailTitle={blocked ? blocked.reason : (entry.last_error ?? undefined)}
                primaryAction={
                  held
                    ? {
                        label: t("仍然发送", "Send anyway"),
                        disabled: !ready,
                        title: t("立刻按现在的时间重新发送", "Send it now, as if written now"),
                        onClick: () => void sendAnyway(entry.key),
                      }
                    : undefined
                }
                onRecover={ready ? () => void recoverText(entry) : undefined}
                onDiscard={() => void discard(entry.key)}
                discardTitle={t("丢弃此待发送消息", "Discard: never send this message")}
              />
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
                {row.state === "sent" ? t("已送达", "Delivered") : t("未送达", "Not sent")}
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
