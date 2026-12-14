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

export function actedWords(acted: MessageActed | null | undefined): string | null {
  if (!acted) return null;
  if (acted.outcome !== "declined") return acted.outcome;
  const why = (acted.why ?? "").trim();
  if (why === "") return "declined";
  const chars = Array.from(why);
  const shown = chars.length > WHY_CHARS ? `${chars.slice(0, WHY_CHARS - 1).join("")}…` : why;
  return `declined: ${shown}`;
}

export interface MessageCommand {
  created_at_ms: number | null;
  message?: CommandMessage | null;
}

export function messageDuration(ms: number): string {
  const span = Math.max(0, ms);
  if (span < 1_000) return "<1 s";
  if (span < 60_000) return `${Math.floor(span / 1_000)} s`;
  if (span < 3_600_000) return `${Math.floor(span / 60_000)} min`;
  return `${Math.floor(span / 3_600_000)} h`;
}

export function messageLine(command: MessageCommand): string | null {
  const message = command.message;
  if (!message) return null;
  const said = lifecycle(command, message);
  const acted = actedWords(message.acted);
  return acted ? `${said} · ${acted}` : said;
}

function lifecycle(command: MessageCommand, message: CommandMessage): string {
  if (message.taken_at_ms == null || message.taken < 1) {
    const typed = message.typed_at_ms != null;
    if (message.not_taken) return typed ? "not taken (typed)" : "not taken (never typed)";
    return typed ? "typed, not taken yet" : "not typed yet";
  }
  const parts = [`taken in ${messageDuration(message.taken_at_ms - (command.created_at_ms ?? message.taken_at_ms))}`];
  if (message.answered_at_ms != null) {
    parts.push(`answered in ${messageDuration(message.answered_at_ms - message.taken_at_ms)}`);
  }
  if (message.taken > 1) parts.push(`taken ${message.taken}×`);
  return parts.join(" · ");
}
