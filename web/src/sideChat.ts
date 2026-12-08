/**
 * Read-only Side Chat (#618): a side question about a session that never
 * reaches it. The page asks `POST /api/sessions/<id>/side-chat` with a
 * condensed context snapshot; nothing is written to the session's events,
 * and a side chat closed before any question leaves nothing behind.
 *
 * Pure module (no React/DOM imports) so `node --test` tests it directly.
 */

import type { StreamTurn } from "./sessionStream.ts";
import { readObject as object } from "./wire.ts";

export interface SideChatTurn {
  readonly question: string;
  readonly answer: string;
}

/** A side chat's life: drafted, asked, or thrown away. */
export type SideChatLifecycle =
  | { readonly kind: "draft_empty"; readonly quotedExcerpt: string | null }
  | { readonly kind: "active_read_only"; readonly turns: readonly SideChatTurn[] }
  | { readonly kind: "discarded" };

export type SideChatAction =
  | { readonly kind: "open"; readonly quotedExcerpt: string | null }
  | { readonly kind: "answered"; readonly turn: SideChatTurn }
  | { readonly kind: "close" };

export const SIDE_CHAT_CLOSED: SideChatLifecycle = { kind: "discarded" };

export function sideChatStep(state: SideChatLifecycle, action: SideChatAction): SideChatLifecycle {
  switch (action.kind) {
    case "open":
      // An open chat keeps its turns; the excerpt then seeds the next question.
      return state.kind === "active_read_only" ? state : { kind: "draft_empty", quotedExcerpt: action.quotedExcerpt };
    case "answered":
      if (state.kind === "discarded") return state;
      return {
        kind: "active_read_only",
        turns: [...(state.kind === "active_read_only" ? state.turns : []), action.turn],
      };
    case "close":
      return SIDE_CHAT_CLOSED;
  }
}

/** Server limits (crates/spawn-cli/src/serve/side_chat.rs). */
export const SIDE_CHAT_MAX_CONTEXT = 8_000;
export const SIDE_CHAT_MAX_TURNS = 4;
export const SIDE_CHAT_MAX_QUESTION = 2_000;

const utf8 = new TextEncoder();
const bytes = (text: string) => utf8.encode(text).length;

function clip(text: string | null, max = 160): string {
  const line = (text ?? "").replace(/\s+/g, " ").trim();
  return line.length > max ? `${line.slice(0, max - 1)}…` : line;
}

/** The session as a short read-only snapshot, newest turns kept when it
 * would pass `maxBytes`. */
export function sideChatContext(turns: readonly StreamTurn[], maxBytes = SIDE_CHAT_MAX_CONTEXT): string {
  const blocks = turns.map((turn) => {
    const lines = [`Turn ${turn.turnNumber} (${turn.status})${turn.prompt ? `: ${clip(turn.prompt)}` : ""}`];
    for (const step of turn.steps) {
      const what = [step.title, clip(step.summary ?? step.body, 120)].filter(Boolean).join(" — ");
      lines.push(`  #${step.index} ${step.kind} ${step.status}: ${what}`);
    }
    return lines.join("\n");
  });
  const kept: string[] = [];
  let size = 0;
  for (let at = blocks.length - 1; at >= 0; at -= 1) {
    const block = blocks[at] as string;
    const cost = bytes(block) + 1;
    if (size + cost > maxBytes) break;
    kept.unshift(block);
    size += cost;
  }
  return kept.join("\n");
}

/** The request body for a question after `turns` (the newest kept). */
export function sideChatRequest(
  context: string,
  turns: readonly SideChatTurn[],
  question: string,
): { question: string; context: string; turns: SideChatTurn[] } {
  return { question, context, turns: turns.slice(-SIDE_CHAT_MAX_TURNS) };
}

/** The question a selection seeds: the excerpt quoted, then the cursor. */
export function seededQuestion(excerpt: string | null): string {
  const text = excerpt?.trim();
  return text ? `> ${clip(text, 600)}\n\n` : "";
}

/** The server's answer, or why there is none. */
export function sideChatAnswer(
  status: number | null,
  body: unknown,
): { readonly ok: true; readonly answer: string } | { readonly ok: false; readonly error: string } {
  const fields = object(body);
  if (status === 200 && typeof fields.answer === "string") return { ok: true, answer: fields.answer };
  if (typeof fields.error === "string" && fields.error !== "") return { ok: false, error: fields.error };
  return { ok: false, error: status === null ? "The server was not reached." : `HTTP ${status}` };
}

/** An answer as a quote for the session's reply box. */
export function composerQuote(answer: string): string {
  return `${answer
    .trim()
    .split(/\r?\n/)
    .map((line) => `> ${line}`)
    .join("\n")}\n\n`;
}

/** Where a quote waits for the session's reply box (InputBox), which may
 * be on another page: per session, in this tab's sessionStorage. */
export const composerQuoteKey = (sessionId: string) => `spawn.composer.quote:${sessionId}`;
export const COMPOSER_QUOTE_EVENT = "spawn:composer-quote";

type QuoteStore = Pick<Storage, "getItem" | "setItem" | "removeItem">;

/** Appends `quote` to what waits for `sessionId`'s reply box. */
export function stashComposerQuote(store: QuoteStore, sessionId: string, quote: string): void {
  const key = composerQuoteKey(sessionId);
  store.setItem(key, `${store.getItem(key) ?? ""}${quote}`);
}

/** What waits for `sessionId`'s reply box, removed; null when nothing. */
export function takeComposerQuote(store: QuoteStore, sessionId: string): string | null {
  const key = composerQuoteKey(sessionId);
  const quote = store.getItem(key);
  store.removeItem(key);
  return quote === null || quote === "" ? null : quote;
}
