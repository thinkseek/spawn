// Master Control (issue #91 P1b): a person's message to the supervisor,
// `POST /api/master/message` with `{text, mode, key}` (crates/spawn-cli/src/
// serve.rs `master_message`). A stopped supervisor is woken first, never
// refused; `steer` presses Esc into a running turn first, `queue` waits for
// the turn, `restart` stops a running supervisor first, `auto` lets the
// server choose. The key is the message's for good (kept in the outbox,
// outbox.ts): sent again, the same request answers the first call's ids,
// so a message replayed after a network drop is typed once. An optional
// `context` names the page anchor the message is about (masterContext.ts):
// the server prepends its one `[context: ...]` line to the text.
//
// Pure (one type-only import), tested in web/test/master.test.ts.

import type { MasterContext } from "./masterContext";

export type MasterMode = "auto" | "steer" | "queue" | "restart";

export const MASTER_MODES: readonly MasterMode[] = ["auto", "steer", "queue", "restart"];
export const MASTER_URL = "/api/master/message";

/** What each mode does, in a line. */
/** Each mode's button label and one-line hint, in the page's two locales:
 * short enough to read on a phone without hovering. */
export const MODE_TEXT: Record<MasterMode, Record<"zh" | "en", { label: string; hint: string }>> = {
  auto: {
    zh: { label: "智能", hint: "主控忙时排到本回合后，停机时先唤醒再送达" },
    en: { label: "Auto", hint: "Sent after the current turn; wakes Master if stopped" },
  },
  steer: {
    zh: { label: "插话", hint: "立刻打断主控当前回合并送达" },
    en: { label: "Interrupt", hint: "Interrupts Master's current turn right away" },
  },
  queue: {
    zh: { label: "排队", hint: "等主控当前回合结束后再送达" },
    en: { label: "Queue", hint: "Waits for the current turn to finish" },
  },
  restart: {
    zh: { label: "重启", hint: "重启主控会话，并把这条作为新指令" },
    en: { label: "Restart", hint: "Restarts Master, then sends this as its first message" },
  },
};

export function modeText(mode: MasterMode, locale: "zh" | "en"): { label: string; hint: string } {
  return MODE_TEXT[mode][locale];
}

export function isMode(value: unknown): value is MasterMode {
  return typeof value === "string" && (MASTER_MODES as readonly string[]).includes(value);
}

/** The body of a message, with the page anchor when the drawer holds one. */
export function masterBody(
  text: string,
  mode: MasterMode,
  key: string,
  context?: MasterContext,
): { text: string; mode: MasterMode; key: string; context?: MasterContext } {
  return context ? { text, mode, key, context } : { text, mode, key };
}

export type MasterVerdict =
  | { state: "sent"; command_id: number | null; woke: boolean; replayed: boolean }
  /** Not reached, or the server failed: kept, sent again with its key. */
  | { state: "retry"; error: string }
  /** Refused for good (a bad message, a key used by another, no right to
   * write): dropped from the outbox, the reason shown. */
  | { state: "refused"; error: string; status: number };

type JsonObject = Record<string, unknown>;

const object = (value: unknown): JsonObject | null =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? (value as JsonObject) : null;

/** What the server's answer to a message says. Sent only as the server
 * says it: 202 with a numeric `command_id`. Any other success (a bare 200,
 * a 202 naming no command: a proxy's or a portal's page, not the
 * server's) is not taken as sent: the message stays and is sent again with
 * its key, which the server types once. */
export function masterVerdict(status: number | null, body: unknown): MasterVerdict {
  if (status === null) return { state: "retry", error: "Cannot reach the server: kept, sent when it is back." };
  const value = object(body);
  if (status >= 200 && status < 300) {
    if (status === 202 && typeof value?.command_id === "number" && Number.isFinite(value.command_id)) {
      return {
        state: "sent",
        command_id: value.command_id,
        woke: value.woke === true,
        replayed: value.replayed === true,
      };
    }
    return { state: "retry", error: `HTTP ${status} without a command id: not the server's answer; kept` };
  }
  const error = typeof value?.error === "string" ? value.error : `HTTP ${status}`;
  // 408, 429 and 5xx are the server's moment, not the message's.
  if (status >= 500 || status === 408 || status === 429) return { state: "retry", error };
  return { state: "refused", error, status };
}

/** How long a queued `steer` or `restart` may wait in the outbox and still
 * be sent by itself: past it, an interrupt or a restart of minutes ago is
 * not what the person means now, so it waits for them to send it anyway
 * or discard it. `auto` and `queue` messages never expire. */
export const INTERRUPT_EXPIRY_MS = 5 * 60_000;

/** Whether a queued message of `mode`, written at `createdAtMs`, is too
 * old to send by itself at `nowMs`. */
export function expired(mode: string, createdAtMs: number, nowMs: number): boolean {
  return (mode === "steer" || mode === "restart") && nowMs - createdAtMs > INTERRUPT_EXPIRY_MS;
}

/** How long one send of a message waits for the server. */
export const MASTER_TIMEOUT_MS = 15_000;
