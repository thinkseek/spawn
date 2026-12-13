import { MessageSquareText, Radio, X } from "lucide-react";
import { useEffect, useMemo, useRef } from "react";

import { fetchSessionTail, type AuthSessionInfo, type SessionDetail, type TimelineEvent } from "../api";
import { fetchCommands, type CommandRecord } from "../fleet";
import { relativeTime } from "../format";
import { formatMasterContextChip, type MasterContext } from "../masterContext";
import { messageLine } from "../messages";
import { useStorePoll } from "../storePoll";
import { MasterComposer } from "./fleet/MasterComposer";
import { Drawer, cx, tr, useLocale, type Locale } from "./ui";

/** The one supervisor session (crates/spawn-cli/src/supervise.rs). */
const SUPERVISOR_SESSION = "session_supervisor";

/** How many feed entries the transcript shows. */
const FEED_ITEMS = 14;

/** How often the drawer re-reads while it is open. */
const FEED_POLL_MS = 4_000;

export interface MasterDrawerProps {
  onClose: () => void;
  /** The page anchor the next message is about (masterContext.ts). */
  context?: MasterContext;
  /** Clear the anchor without closing the drawer. */
  onClearContext?: () => void;
  /** Active verified auth session for draft/outbox scoping. */
  authSession?: AuthSessionInfo | null;
}

/** One line of the transcript: a person's message to Master, or something
 * Master's session did. */
interface FeedItem {
  key: string;
  at: number;
  kind: "message" | "activity";
  text: string;
  detail: string | null;
  failed: boolean;
}

/** A field of an event's `detail` object, as text. */
function detailText(detail: unknown, field: string): string | null {
  if (detail === null || typeof detail !== "object" || Array.isArray(detail)) return null;
  const value = (detail as Record<string, unknown>)[field];
  return typeof value === "string" && value !== "" ? value : null;
}

/** An event of the supervisor's session as one readable line, or null for
 * the kinds the transcript does not draw (the drawer is a conversation, not
 * a raw log). */
function eventItem(event: TimelineEvent, locale: Locale): FeedItem | null {
  const at = event.recorded_at_ms;
  const key = `event:${event.event_id}`;
  switch (event.event_name) {
    case "turn.stopped":
      return { key, at, kind: "activity", text: tr(locale, "回合结束", "Turn ended"), detail: null, failed: false };
    case "turn.failed":
      return { key, at, kind: "activity", text: tr(locale, "回合失败", "Turn failed"), detail: null, failed: true };
    case "execution.started":
      return { key, at, kind: "activity", text: tr(locale, "执行开始", "Execution started"), detail: null, failed: false };
    case "execution.ended":
      return { key, at, kind: "activity", text: tr(locale, "执行结束", "Execution ended"), detail: null, failed: false };
    case "session.native_started":
      return { key, at, kind: "activity", text: tr(locale, "原生会话已启动", "Native session started"), detail: null, failed: false };
    case "session.compacted":
      return { key, at, kind: "activity", text: tr(locale, "上下文已压缩", "Context compacted"), detail: null, failed: false };
    case "tool.started": {
      const summary = detailText(event.detail, "summary");
      return {
        key,
        at,
        kind: "activity",
        text: summary
          ? tr(locale, `工具：${summary}`, `Tool: ${summary}`)
          : tr(locale, "运行了一个工具", "Ran a tool"),
        detail: null,
        failed: false,
      };
    }
    default:
      return null;
  }
}

/** A command as one message of the transcript: what was sent to Master and
 * what became of it (messages.ts), never its raw JSON. */
function commandItem(record: CommandRecord): FeedItem | null {
  // Only what a person types is part of the conversation: a start's text is
  // the whole charter, and a resume's is a rebuilt handoff, not a message.
  if (record.action !== "input" && record.action !== "side_chat") return null;
  const text = record.text?.trim();
  if (!text) return null;
  const status = messageLine(record) ?? record.error;
  return {
    key: `command:${record.command_id ?? record.created_at_ms ?? text}`,
    at: record.created_at_ms ?? 0,
    kind: "message",
    text,
    detail: status,
    failed: record.succeeded === false || record.error !== null,
  };
}

/**
 * The one place to talk to Master (`POST /api/master/message`), opened from
 * the sidebar, the mobile top bar, or a contextual "Ask Master" trigger on a
 * feature, a mission, a friction bucket or an alert. It shows the live
 * conversation of the supervisor's session (`GET /api/sessions/<id>` and its
 * `/commands`), the active page anchor, and the composer.
 */
export function MasterDrawer({ onClose, context, onClearContext, authSession = null }: MasterDrawerProps) {
  const { locale } = useLocale();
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
      .map((record) => commandItem(record))
      .filter((item): item is FeedItem => item !== null);
    const activities = (tail.data?.timeline ?? [])
      .map((event) => eventItem(event, locale))
      .filter((item): item is FeedItem => item !== null);
    return [...messages, ...activities]
      .sort((left, right) => left.at - right.at || left.key.localeCompare(right.key))
      .slice(-FEED_ITEMS);
  }, [commands.data, tail.data, locale]);

  // The newest line stays in view as the conversation grows.
  const listRef = useRef<HTMLDivElement | null>(null);
  const newest = items.length > 0 ? items[items.length - 1].key : "";
  useEffect(() => {
    const list = listRef.current;
    if (list) list.scrollTop = list.scrollHeight;
  }, [newest]);

  const loading = commands.data === null && tail.data === null;
  const error = commands.error ?? tail.error;
  const state = tail.data?.state ?? null;
  const latest = items.length > 0 ? items[items.length - 1].at : null;
  const busy = state === "working";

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
              {tr(locale, "主控", "Master Control")}
            </h2>
            <p className="flex items-center gap-1.5 truncate text-micro text-muted-foreground">
              <Radio
                size={10}
                aria-hidden="true"
                className={cx(busy ? "text-success" : "text-faint-foreground", busy && "animate-pulse")}
              />
              {loading
                ? tr(locale, "正在读取对话…", "Reading the conversation…")
                : busy
                  ? tr(locale, "主控正在工作", "Master is working")
                  : latest !== null
                    ? tr(locale, `最近活动 ${relativeTime(latest, locale)}`, `Last activity ${relativeTime(latest, locale)}`)
                    : tr(locale, "暂时空闲", "Idle")}
            </p>
          </div>
        </div>
      }
    >
      <div
        ref={listRef}
        className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-4 py-3 sm:px-5"
        aria-live="polite"
        aria-label={tr(locale, "与主控的对话", "Conversation with Master")}
      >
        {loading ? (
          <p className="py-6 text-center text-caption text-faint-foreground">
            {tr(locale, "正在加载与主控的对话…", "Loading the conversation with Master…")}
          </p>
        ) : items.length === 0 ? (
          <div className="py-6 text-center">
            <p className="text-caption text-muted-foreground">
              {tr(locale, "还没有消息。", "No messages yet.")}
            </p>
            <p className="mt-1 text-micro text-faint-foreground">
              {tr(
                locale,
                "写下你的想法，主控会在当前回合结束后读到。",
                "Write a message; Master reads it after its current turn.",
              )}
            </p>
          </div>
        ) : (
          <ol className="flex flex-col gap-2.5">
            {items.map((item) =>
              item.kind === "message" ? (
                <li
                  key={item.key}
                  className="ml-auto flex max-w-[88%] flex-col items-end gap-1"
                >
                  <div
                    className={cx(
                      "w-full rounded-card bg-surface px-3 py-2 text-label leading-5 text-foreground shadow-card ring-1 ring-inset",
                      item.failed ? "ring-destructive/40" : "ring-line",
                    )}
                  >
                    <p className="whitespace-pre-wrap break-words">{item.text}</p>
                  </div>
                  <p className="flex flex-wrap items-center justify-end gap-1.5 text-micro text-faint-foreground">
                    <span>{tr(locale, "你", "You")}</span>
                    <span aria-hidden="true">·</span>
                    <span title={new Date(item.at).toISOString()}>
                      {relativeTime(item.at, locale)}
                    </span>
                    {item.detail && (
                      <>
                        <span aria-hidden="true">·</span>
                        <span className={cx(item.failed ? "text-destructive" : "text-muted-foreground")}>
                          {item.detail}
                        </span>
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
            {tr(locale, `读取对话失败：${error}`, `Could not read the conversation: ${error}`)}
          </p>
        )}
      </div>

      <div className="shrink-0 border-t border-surface-border bg-page-canvas px-4 pt-3 pb-[max(0.75rem,env(safe-area-inset-bottom))] sm:px-5">
        {context && (
          <div className="mb-2 flex min-w-0 items-center gap-1.5">
            <span className="shrink-0 text-micro font-medium text-faint-foreground">
              {tr(locale, "上下文", "Context")}
            </span>
            <span
              className="min-w-0 flex-1 truncate rounded-chip bg-surface-selected px-2 py-0.5 text-micro text-foreground shadow-hairline"
              title={formatMasterContextChip(context, locale)}
            >
              {formatMasterContextChip(context, locale)}
            </span>
            {onClearContext && (
              <button
                type="button"
                onClick={onClearContext}
                aria-label={tr(locale, "清除上下文", "Clear context")}
                title={tr(locale, "清除上下文（不影响已发送的消息）", "Clear the context (messages already sent keep it)")}
                className="grid size-5 shrink-0 place-items-center rounded-chip text-muted-foreground hover:bg-surface-hover hover:text-foreground"
              >
                <X size={11} />
              </button>
            )}
          </div>
        )}
        <MasterComposer autoFocus context={context} authSession={authSession} />
      </div>
    </Drawer>
  );
}
