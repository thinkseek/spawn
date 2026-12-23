import type { Locale } from "./i18n.ts";

export interface MessageActed {
  outcome: "done" | "declined" | string;
  why: string | null;
}

export interface CommandMessage {
  state: "recorded" | "typed" | "taken" | "answered" | "acted" | string;
  typed_at_ms: number | null;
  taken_at_ms: number | null;
  answered_at_ms: number | null;
  taken: number;
  not_taken: boolean;
  acted?: MessageActed | null;
  acted_at_ms?: number | null;
}

const WHY_CHARS = 80;

export function actedWords(acted: MessageActed | null | undefined, locale: Locale = "en"): string | null {
  if (!acted) return null;
  const zh = locale === "zh";
  if (acted.outcome !== "declined") {
    return zh && acted.outcome === "done" ? "已处理" : acted.outcome;
  }
  const why = (acted.why ?? "").trim();
  if (why === "") return zh ? "已拒绝" : "declined";
  const chars = Array.from(why);
  const shown = chars.length > WHY_CHARS ? `${chars.slice(0, WHY_CHARS - 1).join("")}…` : why;
  return zh ? `已拒绝：${shown}` : `declined: ${shown}`;
}

export interface MessageCommand {
  created_at_ms: number | null;
  message?: CommandMessage | null;
}

export function messageDuration(ms: number, locale: Locale = "en"): string {
  const span = Math.max(0, ms);
  const zh = locale === "zh";
  if (span < 1_000) return zh ? "<1 秒" : "<1 s";
  if (span < 60_000) return zh ? `${Math.floor(span / 1_000)} 秒` : `${Math.floor(span / 1_000)} s`;
  if (span < 3_600_000) return zh ? `${Math.floor(span / 60_000)} 分钟` : `${Math.floor(span / 60_000)} min`;
  return zh ? `${Math.floor(span / 3_600_000)} 小时` : `${Math.floor(span / 3_600_000)} h`;
}

export function messageLine(command: MessageCommand, locale: Locale = "en"): string | null {
  const message = command.message;
  if (!message) return null;
  const said = lifecycle(command, message, locale);
  const acted = actedWords(message.acted, locale);
  return acted ? `${said} · ${acted}` : said;
}

function lifecycle(command: MessageCommand, message: CommandMessage, locale: Locale): string {
  const zh = locale === "zh";
  if (message.taken_at_ms == null || message.taken < 1) {
    const typed = message.typed_at_ms != null;
    if (message.not_taken) {
      return zh
        ? typed ? "未接手（已键入）" : "未接手（未键入）"
        : typed ? "not taken (typed)" : "not taken (never typed)";
    }
    return zh
      ? typed ? "已键入，待接手" : "待键入"
      : typed ? "typed, not taken yet" : "not typed yet";
  }
  const takenDur = messageDuration(message.taken_at_ms - (command.created_at_ms ?? message.taken_at_ms), locale);
  const parts = [zh ? `${takenDur} 后接手` : `taken in ${takenDur}`];
  if (message.answered_at_ms != null) {
    const ansDur = messageDuration(message.answered_at_ms - message.taken_at_ms, locale);
    parts.push(zh ? `${ansDur} 后回复` : `answered in ${ansDur}`);
  }
  if (message.taken > 1) parts.push(zh ? `接手 ${message.taken} 次` : `taken ${message.taken}×`);
  return parts.join(" · ");
}
