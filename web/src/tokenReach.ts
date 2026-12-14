import { localDateTime } from "./format.ts";
import type { Locale } from "./i18n.ts";

export interface TokenReachCard {
  tokens_short: "window" | "previous" | null;
  tokens_from_ms: number | null;
}

export function tokenReachOf(raw: Record<string, unknown>): TokenReachCard {
  const short = raw.tokens_short;
  const from = raw.tokens_from_ms;
  return {
    tokens_short: short === "window" || short === "previous" ? short : null,
    tokens_from_ms: typeof from === "number" && Number.isFinite(from) ? from : null,
  };
}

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
