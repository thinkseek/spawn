// Whether a scorecard's tokens reach back to its windows' starts, in words:
// the cost reads the transcript archive, and a window that starts before
// the archive's oldest model call has no tokens from before it. The server
// says so (`tokens_short`, `tokens_from_ms`) rather than count a short cost
// as the whole. Pure, and loadable with node alone (relative imports).

import { localDateTime } from "./format.ts";
import type { Locale } from "./i18n.ts";

/** What the note reads: a card's `tokens_short` and `tokens_from_ms`. */
export interface TokenReachCard {
  tokens_short: "window" | "previous" | null;
  tokens_from_ms: number | null;
}

/** A server card's fields as the note reads them: anything but `"window"`
 * or `"previous"` reads as whole, and a time that is not a finite number as
 * none. */
export function tokenReachOf(raw: Record<string, unknown>): TokenReachCard {
  const short = raw.tokens_short;
  const from = raw.tokens_from_ms;
  return {
    tokens_short: short === "window" || short === "previous" ? short : null,
    tokens_from_ms: typeof from === "number" && Number.isFinite(from) ? from : null,
  };
}

/** The note under a scorecard's window, or null when the archive reaches
 * back past both windows' starts. */
export function tokenReachNote(card: TokenReachCard, locale: Locale = "en"): string | null {
  const from = card.tokens_from_ms;
  const zh = locale === "zh";
  if (card.tokens_short === "window") {
    if (from === null) {
      return zh
        ? "未计入 token：会话归档中没有任何模型调用。"
        : "Tokens not counted: the transcript archive holds no model call.";
    }
    return zh
      ? `token 仅从 ${localDateTime(from)} 起计：会话归档从那时开始，晚于本窗口起点。`
      : `Tokens counted from ${localDateTime(from)} only: the transcript archive begins there, after this window's start.`;
  }
  if (card.tokens_short === "previous" && from !== null) {
    return zh
      ? `上一窗口的 token 仅从 ${localDateTime(from)} 起计：会话归档从那时开始，晚于该窗口起点。`
      : `Previous window's tokens counted from ${localDateTime(from)} only: the transcript archive begins there, after that window's start.`;
  }
  return null;
}
