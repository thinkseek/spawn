export const SUPPORTED_NAMED_KEYS: ReadonlyMap<string, string> = new Map([
  ["esc", "esc"],
  ["escape", "esc"],
  ["enter", "enter"],
  ["return", "enter"],
  ["tab", "tab"],
  ["backspace", "backspace"],
  ["space", "space"],
  ["delete", "delete"],
  ["del", "delete"],
  ["insert", "insert"],
  ["home", "home"],
  ["end", "end"],
  ["pageup", "pageup"],
  ["pgup", "pageup"],
  ["pagedown", "pagedown"],
  ["pgdn", "pagedown"],
  ["up", "up"],
  ["down", "down"],
  ["left", "left"],
  ["right", "right"],
  ["backslash", "\\"],
]);

const SINGLE_KEY_CHARS = new Set(["`", "\\", "[", "]", ",", "=", "-", ".", "'", ";", "/"]);
const MOD_ALIASES: Record<string, "ctrl" | "alt" | "shift"> = {
  ctrl: "ctrl",
  control: "ctrl",
  alt: "alt",
  meta: "alt",
  opt: "alt",
  shift: "shift",
};

export function isSupportedSingleKeyChar(ch: string): boolean {
  return (
    ch.length === 1 &&
    ((ch >= "a" && ch <= "z") || (ch >= "0" && ch <= "9") || SINGLE_KEY_CHARS.has(ch))
  );
}

export function asciiLowerCase(token: string): string {
  return token.replace(/[A-Z]/g, (letter) => letter.toLowerCase());
}

function normalizePrimaryKey(token: string): string | null {
  const lower = asciiLowerCase(token);
  if (isSupportedSingleKeyChar(lower)) return lower;
  const fMatch = /^f([1-9]|1[0-2])$/.exec(lower);
  if (fMatch) return `f${fMatch[1]}`;
  const named = SUPPORTED_NAMED_KEYS.get(lower);
  if (named) return named;
  return /^digit([0-9])$/.exec(lower)?.[1] ?? null;
}

export function normalizeKeyChord(raw: string): string | null {
  if (raw.length === 0 || /\s/.test(raw)) return null;
  const parts = raw.split("+");
  if (parts.some((p) => p.length === 0)) return null;
  const seen = new Set<"ctrl" | "alt" | "shift">();
  for (const mod of parts.slice(0, -1)) {
    const canonical = MOD_ALIASES[asciiLowerCase(mod)];
    if (!canonical || seen.has(canonical)) return null;
    seen.add(canonical);
  }
  const key = normalizePrimaryKey(parts[parts.length - 1]);
  if (!key) return null;
  return `${seen.has("ctrl") ? "ctrl+" : ""}${seen.has("alt") ? "alt+" : ""}${seen.has("shift") ? "shift+" : ""}${key}`;
}

export function parseKeyChordList(
  raw: string,
): { ok: true; keys: string[] } | { ok: false; message: string } {
  const tokens = raw.split(/[\s,]+/).map((p) => p.trim()).filter(Boolean);
  if (tokens.length === 0) {
    return { ok: false, message: "请输入至少一个按键规范（例如 down、enter、ctrl+c）" };
  }
  const keys: string[] = [];
  for (const token of tokens) {
    const chord = normalizeKeyChord(token);
    if (!chord) return { ok: false, message: `不支持的按键规范：${token}` };
    keys.push(chord);
  }
  return { ok: true, keys };
}
