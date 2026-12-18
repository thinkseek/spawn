type InboxIntent =
  | { kind: "move"; index: number }
  | { kind: "select"; index: number }
  | { kind: "snooze" }
  | { kind: "blur" };

export function triageReducer(index: number, count: number, key: string): InboxIntent | null {
  if (key === "Escape") return { kind: "blur" };
  if (count === 0) return null;
  if (key === "j" || key === "ArrowDown") return { kind: "move", index: Math.min(count - 1, index + 1) };
  if (key === "k" || key === "ArrowUp") return { kind: "move", index: Math.max(0, index - 1) };
  if (/^[1-9]$/.test(key)) return { kind: "select", index: Number(key) - 1 };
  return key === "e" ? { kind: "snooze" } : null;
}
