export type PaletteCategory = "view" | "agent" | "mission" | "node" | "action";

export interface PaletteItem {
  id: string;
  category: PaletteCategory;
  title: string;
  subtitle?: string;
  keywords: readonly string[];
  onSelect: () => void;
}

export type ShortcutEvent = Pick<KeyboardEvent, "key" | "metaKey" | "ctrlKey" | "altKey" | "shiftKey" | "isComposing">;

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

export function isPaletteShortcut(e: ShortcutEvent, inTerminal: boolean, mac: boolean): boolean {
  if (e.isComposing || e.altKey || e.shiftKey || e.key.toLowerCase() !== "k") return false;
  return mac ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey && !inTerminal;
}

export function nextActiveIndex(curr: number, delta: number, len: number): number {
  return len <= 0 ? 0 : (((curr + delta) % len) + len) % len;
}
