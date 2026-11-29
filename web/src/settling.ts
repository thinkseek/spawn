// Whether a scorecard's window may still change, in words: the cost reads
// the transcript archive, which a running turn's model calls reach within a
// pass of the Bridge; until every call made before the window's end is
// there, the server says the window is `settling`. Pure, and loadable with
// node alone (relative imports, `import type` only).

import type { Locale } from "./i18n.ts";

/** What the note reads: a card's `settling`. */
export interface SettlingCard {
  settling: boolean;
}

/** The note under a scorecard's window, or null when it has settled. */
export function settlingNote(card: SettlingCard, locale: Locale = "en"): string | null {
  if (card.settling !== true) return null;
  return locale === "zh"
    ? "仍在结算：窗口结束时仍在运行的回合可能还会增加费用。"
    : "Still settling: a turn that was running at the window's end may add to its cost.";
}
