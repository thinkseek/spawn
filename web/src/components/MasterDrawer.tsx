import { MessageSquareText, Radio } from "lucide-react";
import { useEffect, useMemo, useRef } from "react";

import { fetchSessionTail, type AuthSessionInfo, type SessionDetail, type TimelineEvent } from "../api";
import { fetchCommands, type CommandRecord } from "../fleet";
import { relativeTime } from "../format";
import { formatMasterContextChip, type MasterContext } from "../masterContext";
import { messageLine } from "../messages";
import { useStorePoll } from "../storePoll";
import { readObject, readOptionalText } from "../wire";
import type { SessionRole } from "../token";
import { MasterComposer } from "./fleet/MasterComposer";
import { CloseBtn, Drawer, cx, tr, useLocale, type Locale } from "./ui";

const SUPERVISOR_SESSION = "session_supervisor";
const FEED_ITEMS = 14;
const FEED_POLL_MS = 4_000;

export interface MasterDrawerProps {
  onClose: () => void;
  context?: MasterContext;
  onClearContext?: () => void;
  authSession?: AuthSessionInfo | null;
  readOnly?: boolean;
  role?: SessionRole;
}

interface FeedItem {
  key: string;
  at: number;
  kind: "message" | "reply" | "activity";
  text: string;
  detail: string | null;
  failed: boolean;
}

const EVENT_TEXT: Record<string, [string, string, boolean?]> = {
  "turn.stopped": ["回合结束", "Turn ended"],
  "turn.failed": ["回合失败", "Turn failed", true],
  "execution.started": ["执行开始", "Execution started"],
  "execution.ended": ["执行结束", "Execution ended"],
  "session.native_started": ["原生会话已启动", "Native session started"],
  "session.compacted": ["上下文已压缩", "Context compacted"],
};

function eventItem(event: TimelineEvent, locale: Locale): FeedItem | null {
  const key = `event:${event.event_id}`;
  const at = event.recorded_at_ms;
  const fixed = EVENT_TEXT[event.event_name];
  if (fixed) {
    return { key, at, kind: "activity", text: tr(locale, fixed[0], fixed[1]), detail: null, failed: Boolean(fixed[2]) };
  }
  if (event.event_name !== "tool.started") return null;
  const summary = readOptionalText(readObject(event.detail).summary);
  return {
    key,
    at,
    kind: "activity",
    text: summary ? tr(locale, `工具：${summary}`, `Tool: ${summary}`) : tr(locale, "运行了一个工具", "Ran a tool"),
    detail: null,
    failed: false,
  };
}

function commandItem(record: CommandRecord, locale: Locale): FeedItem | null {
  if (record.action !== "input" && record.action !== "side_chat") return null;
  const text = record.text?.trim();
  if (!text) return null;
  return {
    key: `command:${record.command_id ?? record.created_at_ms ?? text}`,
    at: record.created_at_ms ?? 0,
    kind: "message",
    text,
    detail: messageLine(record, locale) ?? record.error,
    failed: record.succeeded === false || record.error !== null,
  };
}

function supervisorReplyItem(text: string | null, at: number): FeedItem | null {
  const reply = text?.trim();
  if (!reply) return null;
  return { key: "reply:latest", at, kind: "reply", text: reply, detail: null, failed: false };
}

export function MasterDrawer(p: MasterDrawerProps) {
  const { onClose, context, onClearContext, authSession = null, readOnly, role } = p;
  const { locale, t } = useLocale();
  const commands = useStorePoll<CommandRecord[]>(
    "master:commands",
    (signal) => fetchCommands(SUPERVISOR_SESSION, signal, 20),
    FEED_POLL_MS,
  );
  const tail = useStorePoll<SessionDetail>(
    "master:tail",
    (signal) => fetchSessionTail(SUPERVISOR_SESSION, 40, signal),
    FEED_POLL_MS,
  );

  const items = useMemo(() => {
    const messages = (commands.data ?? [])
      .map((record) => commandItem(record, locale))
      .filter((item): item is FeedItem => item !== null);
    const activities = (tail.data?.timeline ?? [])
      .map((event) => eventItem(event, locale))
      .filter((item): item is FeedItem => item !== null);
    const reply = supervisorReplyItem(
      tail.data?.supervisor_reply ?? null,
      tail.data?.freshness?.last_event_at_ms ?? 0,
    );
    return [...messages, ...activities, ...(reply ? [reply] : [])]
      .sort((a, b) => a.at - b.at || a.key.localeCompare(b.key))
      .slice(-FEED_ITEMS);
  }, [commands.data, tail.data, locale]);

  const listRef = useRef<HTMLDivElement | null>(null);
  const newest = items.length > 0 ? items[items.length - 1].key : "";
  useEffect(() => {
    if (listRef.current) listRef.current.scrollTop = listRef.current.scrollHeight;
  }, [newest]);

  const loading = commands.data === null && tail.data === null;
  const error = commands.error ?? tail.error;
  const latest = items.length > 0 ? items[items.length - 1].at : null;
  const busy = tail.data?.state === "working";

  return (
    <Drawer
      onClose={onClose}
      width="max-w-xl"
      header={
        <div className="flex min-w-0 flex-1 items-center gap-2.5">
          <span className="grid size-7 shrink-0 place-items-center rounded-control bg-inset text-foreground shadow-hairline">
            <MessageSquareText size={15} />
          </span>
          <div className="min-w-0">
            <h2 className="truncate text-body font-semibold text-foreground">
              {t("主控", "Master Control")}
            </h2>
            <p className="flex items-center gap-1.5 truncate text-micro text-muted-foreground">
              <Radio
                size={10}
                aria-hidden="true"
                className={cx(busy ? "text-success animate-pulse" : "text-faint-foreground")}
              />
              {loading
                ? t("正在读取对话…", "Reading the conversation…")
                : busy
                  ? t("主控正在工作", "Master is working")
                  : latest !== null
                    ? t(`最近活动 ${relativeTime(latest, locale)}`, `Last activity ${relativeTime(latest, locale)}`)
                    : t("暂时空闲", "Idle")}
            </p>
          </div>
        </div>
      }
    >
      <div
        ref={listRef}
        className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-4 py-3 sm:px-5"
        aria-live="polite"
        aria-label={t("与主控的对话", "Conversation with Master")}
      >
        {loading ? (
          <p className="py-6 text-center text-caption text-faint-foreground">
            {t("正在加载与主控的对话…", "Loading the conversation with Master…")}
          </p>
        ) : items.length === 0 ? (
          <div className="py-6 text-center">
            <p className="text-caption text-muted-foreground">{t("还没有消息。", "No messages yet.")}</p>
            <p className="mt-1 text-micro text-faint-foreground">
              {t(
                "写下你的想法，主控会在当前回合结束后读到。",
                "Write a message; Master reads it after its current turn.",
              )}
            </p>
          </div>
        ) : (
          <ol className="flex flex-col gap-2.5">
            {items.map((item) =>
              item.kind === "message" ? (
                <li key={item.key} className="ml-auto flex max-w-[88%] flex-col items-end gap-1">
                  <div
                    className={cx(
                      "w-full rounded-card bg-surface px-3 py-2 text-label leading-5 text-foreground shadow-card ring-1 ring-inset",
                      item.failed ? "ring-destructive/40" : "ring-line",
                    )}
                  >
                    <p className="whitespace-pre-wrap break-words">{item.text}</p>
                  </div>
                  <p className="flex flex-wrap items-center justify-end gap-1.5 text-micro text-faint-foreground">
                    <span>{t("你", "You")}</span>
                    <span aria-hidden="true">·</span>
                    <span title={new Date(item.at).toISOString()}>{relativeTime(item.at, locale)}</span>
                    {item.detail && (
                      <>
                        <span aria-hidden="true">·</span>
                        <span className={item.failed ? "text-destructive" : "text-muted-foreground"}>
                          {item.detail}
                        </span>
                      </>
                    )}
                  </p>
                </li>
              ) : item.kind === "reply" ? (
                <li key={item.key} className="flex max-w-[88%] flex-col items-start gap-1">
                  <div className="w-full rounded-card bg-surface-selected px-3 py-2 text-label leading-5 text-foreground shadow-card ring-1 ring-inset ring-line">
                    <p className="whitespace-pre-wrap break-words">{item.text}</p>
                  </div>
                  <p className="flex flex-wrap items-center gap-1.5 text-micro text-faint-foreground">
                    <span>{t("主控回复", "Master reply")}</span>
                    {item.at > 0 && (
                      <>
                        <span aria-hidden="true">·</span>
                        <span title={new Date(item.at).toISOString()}>{relativeTime(item.at, locale)}</span>
                      </>
                    )}
                  </p>
                </li>
              ) : (
                <li
                  key={item.key}
                  className={cx(
                    "flex min-w-0 items-baseline gap-1.5 text-micro",
                    item.failed ? "text-destructive" : "text-faint-foreground",
                  )}
                >
                  <span
                    aria-hidden="true"
                    className={cx(
                      "size-1 shrink-0 self-center rounded-full",
                      item.failed ? "bg-destructive" : "bg-faint-foreground",
                    )}
                  />
                  <span className="min-w-0 break-words">{item.text}</span>
                  <span className="shrink-0" title={new Date(item.at).toISOString()}>
                    {relativeTime(item.at, locale)}
                  </span>
                </li>
              ),
            )}
          </ol>
        )}
        {error && (
          <p role="alert" className="mt-3 text-caption text-destructive">
            {t(`读取对话失败：${error}`, `Could not read the conversation: ${error}`)}
          </p>
        )}
      </div>

      <div className="shrink-0 border-t border-surface-border bg-page-canvas px-4 pt-3 pb-[max(0.75rem,env(safe-area-inset-bottom))] sm:px-5">
        {context && (
          <div className="mb-2 flex min-w-0 items-center gap-1.5">
            <span className="shrink-0 text-micro font-medium text-faint-foreground">
              {t("上下文", "Context")}
            </span>
            <span
              className="min-w-0 flex-1 truncate rounded-chip bg-surface-selected px-2 py-0.5 text-micro text-foreground shadow-hairline"
              title={formatMasterContextChip(context, locale)}
            >
              {formatMasterContextChip(context, locale)}
            </span>
            {onClearContext && (
              <CloseBtn
                onClick={onClearContext}
                label={t("清除上下文", "Clear context")}
                title={t("清除上下文（不影响已发送的消息）", "Clear the context (messages already sent keep it)")}
                size={11}
                className="size-5 rounded-chip"
              />
            )}
          </div>
        )}
        <MasterComposer autoFocus context={context} authSession={authSession} readOnly={readOnly} role={role} />
      </div>
    </Drawer>
  );
}
