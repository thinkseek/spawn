// Approvals queue request/response helpers (`POST /api/approvals/<session_id>/act`).
import { tr, type Locale } from "./i18n.ts";
import { readObjectOrNull as object, readOptionalTextAny as text } from "./wire.ts";

export type ApprovalKind =
  | "choice"
  | "permission"
  | "yes_no"
  | "confirm"
  | "attention"
  | "mission_halted";

export const textActBody = (
  session: string | null,
  bodyText: string,
  key: string,
): Record<string, unknown> | null =>
  session === null || bodyText.trim() === "" ? null : { action: "text", text: bodyText, key };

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

export function labelWords(label: string, locale: Locale): string {
  const trimmed = label.trim();
  if (/^[A-Z][A-Z0-9_]+$/.test(trimmed))
    return REASON_WORDS[trimmed]?.[locale] ?? tr(locale, "它在等你处理", "It waits for you");
  return trimmed;
}

export const actUrl = (sessionId: string): string =>
  `/api/approvals/${encodeURIComponent(sessionId)}/act`;

export type ActVerdict =
  | { ok: true; command_ids: number[] }
  | { ok: false; error: string; retry: boolean; stale: boolean; refused: boolean };

const errorOf = (body: unknown): string | null => text(object(body)?.error);

const failVerdict = (
  error: string,
  flags: { retry?: boolean; stale?: boolean; refused?: boolean } = {},
): ActVerdict => ({
  ok: false,
  error,
  retry: flags.retry ?? false,
  stale: flags.stale ?? false,
  refused: flags.refused ?? false,
});

export function actVerdict(status: number | null, body: unknown): ActVerdict {
  if (status === 202) {
    const ids = object(body)?.command_ids;
    if (
      Array.isArray(ids) &&
      ids.length > 0 &&
      ids.every((id) => typeof id === "number" && Number.isFinite(id))
    )
      return { ok: true, command_ids: ids as number[] };
    return failVerdict("The server took it but named no command.");
  }
  if (status !== null && status >= 200 && status < 300)
    return failVerdict(`HTTP ${status}: not taken as an answer`);
  if (status === null) return failVerdict("Cannot reach the server.", { retry: true });
  return failVerdict(errorOf(body) ?? `HTTP ${status}`, {
    retry: status >= 500,
    stale: status === 409,
    refused: status === 401 || status === 403,
  });
}

export function probeWritable(
  status: number | null,
  body: unknown,
): { writable: boolean; reason: string | null } {
  if (status === 200 && object(body)?.writable === true) return { writable: true, reason: null };
  return {
    writable: false,
    reason: status === null ? "Cannot reach the server." : (errorOf(body) ?? `HTTP ${status}`),
  };
}

const KIND_TEXT: Record<ApprovalKind, { zh: string; en: string }> = {
  choice: { zh: "选择", en: "choice" },
  permission: { zh: "权限", en: "permission" },
  yes_no: { zh: "是 / 否", en: "yes / no" },
  confirm: { zh: "确认", en: "confirm" },
  attention: { zh: "等你回复", en: "needs your reply" },
  mission_halted: { zh: "任务已阻断", en: "mission halted" },
};

export const kindText = (kind: ApprovalKind, locale: "zh" | "en" = "en"): string =>
  KIND_TEXT[kind][locale];
