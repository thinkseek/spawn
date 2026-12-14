import type { MasterContext } from "./masterContext";

export type MasterMode = "auto" | "steer" | "queue" | "restart";

export const MASTER_MODES: readonly MasterMode[] = ["auto", "steer", "queue", "restart"];
export const MASTER_URL = "/api/master/message";
export const INTERRUPT_EXPIRY_MS = 5 * 60_000;
export const MASTER_TIMEOUT_MS = 15_000;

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
  | { state: "retry"; error: string }
  | { state: "refused"; error: string; status: number };

const asObj = (v: unknown): Record<string, unknown> | null =>
  v !== null && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : null;

export function masterVerdict(status: number | null, body: unknown): MasterVerdict {
  if (status === null) return { state: "retry", error: "Cannot reach the server: kept, sent when it is back." };
  const value = asObj(body);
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
  if (status >= 500 || status === 408 || status === 429) return { state: "retry", error };
  return { state: "refused", error, status };
}

export function expired(mode: string, createdAtMs: number, nowMs: number): boolean {
  return (mode === "steer" || mode === "restart") && nowMs - createdAtMs > INTERRUPT_EXPIRY_MS;
}
