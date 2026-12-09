// The command palette's pure half (Cmd/Ctrl+K): items, ranking, shortcut and
// cursor. No DOM or React, so `node --test` drives it; CommandPalette.tsx draws it.

/** The closed set of things the palette can jump to or do. */
export type PaletteCategory = "view" | "agent" | "mission" | "node" | "action";

export interface PaletteItem {
  id: string;
  category: PaletteCategory;
  title: string;
  subtitle?: string;
  keywords: readonly string[];
  onSelect: () => void;
}

/** The key-event fields the shortcut reads (a DOM KeyboardEvent fits). */
export type ShortcutEvent = Pick<KeyboardEvent, "key" | "metaKey" | "ctrlKey" | "altKey" | "shiftKey" | "isComposing">;

/** 0: all tokens prefix the title, 1: all in the title, 2: some only in keywords/subtitle; null: missing. */
function rank(item: PaletteItem, tokens: readonly string[]): number | null {
  const title = item.title.toLowerCase();
  const rest = [item.subtitle ?? "", ...item.keywords].join(" ").toLowerCase();
  let worst = 0;
  for (const token of tokens) {
    if (title.startsWith(token)) continue;
    if (title.includes(token)) worst = Math.max(worst, 1);
    else if (rest.includes(token)) worst = 2;
    else return null;
  }
  return worst;
}

/** The items matching every whitespace-separated token of `query`
 * (case-insensitive), best rank first and otherwise in the given order. */
export function filterPaletteItems(items: readonly PaletteItem[], query: string, limit = 12): PaletteItem[] {
  const tokens = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (tokens.length === 0) return items.slice(0, limit);
  return items
    .map((item, index) => ({ item, index, score: rank(item, tokens) }))
    .filter((entry): entry is { item: PaletteItem; index: number; score: number } => entry.score !== null)
    .sort((a, b) => a.score - b.score || a.index - b.index)
    .slice(0, limit)
    .map((entry) => entry.item);
}

/** Meta+K on a Mac, Ctrl+K elsewhere; never while an IME composes, never
 * with Alt or Shift, and never Ctrl+K in a terminal, where the shell kills
 * to the end of the line with it. */
export function isPaletteShortcut(e: ShortcutEvent, inTerminal: boolean, mac: boolean): boolean {
  if (e.isComposing || e.altKey || e.shiftKey || e.key.toLowerCase() !== "k") return false;
  if (mac) return e.metaKey && !e.ctrlKey;
  return e.ctrlKey && !e.metaKey && !inTerminal;
}

/** The cursor moved by `delta`, wrapping in a list of `len` (0 when empty). */
export function nextActiveIndex(curr: number, delta: number, len: number): number {
  return len <= 0 ? 0 : (((curr + delta) % len) + len) % len;
}
