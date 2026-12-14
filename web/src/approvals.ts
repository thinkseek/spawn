// The approvals queue (issue #91 P1b): `GET /api/approvals`, the prompts a
// person must answer read from the live panes (numbered choices,
// permission buttons, yes/no, confirm), sessions whose status waits on their
// owner (an `attention` item: a person types the reply), and halted missions; and the one click that answers one, `POST
// /api/approvals/<session_id>/act` (crates/spawn-cli/src/serve/approvals.rs).
//
// An answer of a prompt carries the item's `id` as `approval_id`: the server
// presses its keys only while the pane still shows that prompt (409
// otherwise, nothing pressed). Each click has an idempotency key, sent as
// `key` and as the `Idempotency-Key` header: a retried POST presses nothing
// twice. A halted mission's one option is its resume
// (`POST /api/missions/<id>/resume` with `{halt, key}`).
//
// Pure (it imports only pure modules), tested in web/test/approvals.test.ts.

import { tr, type Locale } from "./i18n.ts";

export type ApprovalKind =
  | "choice"
  | "permission"
  | "yes_no"
  | "confirm"
  | "attention"
  | "mission_halted";

type JsonObject = Record<string, unknown>;

const object = (value: unknown): JsonObject | null =>
  value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as JsonObject)
    : null;
const text = (value: unknown): string | null => (typeof value === "string" ? value : null);

/** The body of the act typing `text` to a session as a reply, under
 * idempotency key `key` (a bare `text` act reads no pane); null for no
 * session or an empty reply. */
export function textActBody(
  session: string | null,
  text: string,
  key: string,
): Record<string, unknown> | null {
  if (session === null || text.trim() === "") return null;
  return { action: "text", text, key };
}

/** The judge's reason codes an older server put in an item's label. */
const REASON_WORDS: Record<string, { zh: string; en: string }> = {
  WAITING_FOR_USER_INPUT: { zh: "等待你回复", en: "Waiting for your reply" },
  WAITING_FOR_USER_PERMISSION: {
    zh: "等待你批准一个权限确认",
    en: "Waiting for you to approve a permission prompt",
  },
  WAITING_FOR_BACKGROUND_JOB: {
    zh: "在等自己启动的后台任务",
    en: "Waiting on its own background job",
  },
};

/** An approval's label in the reader's words: a reason code an older
 * server put there (`WAITING_FOR_USER_INPUT`) in words, never raw; any
 * other label as it is. */
export function labelWords(label: string, locale: Locale): string {
  const trimmed = label.trim();
  if (/^[A-Z][A-Z0-9_]+$/.test(trimmed)) {
    const words = REASON_WORDS[trimmed];
    return words ? words[locale] : tr(locale, "它在等你处理", "It waits for you");
  }
  return trimmed;
}

/** The act's URL for a session. */
export function actUrl(sessionId: string): string {
  return `/api/approvals/${encodeURIComponent(sessionId)}/act`;
}

export type ActVerdict =
  | { ok: true; command_ids: number[] }
  /** `retry`: worth sending again with the same key (not reached, 5xx);
   * `stale`: the prompt changed, read the queue again. */
  | { ok: false; error: string; retry: boolean; stale: boolean; refused: boolean };

const errorOf = (body: unknown): string | null => text(object(body)?.error);

function failed(status: number | null, body: unknown): ActVerdict & { ok: false } {
  if (status === null) {
    return {
      ok: false,
      error: "Cannot reach the server.",
      retry: true,
      stale: false,
      refused: false,
    };
  }
  const error = errorOf(body) ?? `HTTP ${status}`;
  return {
    ok: false,
    error,
    retry: status >= 500,
    stale: status === 409,
    refused: status === 401 || status === 403,
  };
}

/** What an act's answer says: taken only as the server says it, 202 with
 * its command ids (numbers, at least one); 409 the prompt is not that one
 * any more (or the key was used); 401 or 403 this page may not answer; no
 * answer at all, or a 5xx, is worth a retry with the same key. Any other
 * answer, a bare 200 included, is not taken. */
export function actVerdict(status: number | null, body: unknown): ActVerdict {
  if (status === 202) {
    const ids = object(body)?.command_ids;
    if (
      Array.isArray(ids) &&
      ids.length > 0 &&
      ids.every((id) => typeof id === "number" && Number.isFinite(id))
    ) {
      return { ok: true, command_ids: ids as number[] };
    }
    return {
      ok: false,
      error: "The server took it but named no command.",
      retry: false,
      stale: false,
      refused: false,
    };
  }
  if (status !== null && status >= 200 && status < 300) {
    return {
      ok: false,
      error: `HTTP ${status}: not taken as an answer`,
      retry: false,
      stale: false,
      refused: false,
    };
  }
  return failed(status, body);
}

/** The probe's answer: may this page answer (`{"probe": true}` first, as
 * the input box asks)? */
export function probeWritable(
  status: number | null,
  body: unknown,
): { writable: boolean; reason: string | null } {
  if (status === 200 && object(body)?.writable === true) return { writable: true, reason: null };
  if (status === null) return { writable: false, reason: "Cannot reach the server." };
  return { writable: false, reason: errorOf(body) ?? `HTTP ${status}` };
}

const KIND_TEXT: Record<ApprovalKind, { zh: string; en: string }> = {
  choice: { zh: "选择", en: "choice" },
  permission: { zh: "权限", en: "permission" },
  yes_no: { zh: "是 / 否", en: "yes / no" },
  confirm: { zh: "确认", en: "confirm" },
  attention: { zh: "等你回复", en: "needs your reply" },
  mission_halted: { zh: "任务已阻断", en: "mission halted" },
};

/** How an item reads in a word or two. */
export function kindText(kind: ApprovalKind, locale: "zh" | "en" = "en"): string {
  return KIND_TEXT[kind][locale];
}
