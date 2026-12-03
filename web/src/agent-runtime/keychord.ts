// VT key-chord grammar: named key tokens, single-key characters, and
// fail-closed normalization of `ctrl+alt+shift+key` chords.

/** Named key tokens and the chord each is sent as: the named arms of
 * `KeyCode::from_token` (crates/spawn-core/src/tui.rs). */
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

const SINGLE_KEY_CHARS = new Set([
  "`",
  "\\",
  "[",
  "]",
  ",",
  "=",
  "-",
  ".",
  "'",
  ";",
  "/",
]);

export function isSupportedSingleKeyChar(ch: string): boolean {
  if (ch.length !== 1) return false;
  return (
    (ch >= "a" && ch <= "z") ||
    (ch >= "0" && ch <= "9") ||
    SINGLE_KEY_CHARS.has(ch)
  );
}

/** `token` with `A`..`Z` in lower case and every other character as it is:
 * spawn-core's `to_ascii_lowercase`. `toLowerCase` is not that: it turns the
 * Kelvin sign (U+212A) into `k`, a key spawn-core does not read it as. */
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
  const digitMatch = /^digit([0-9])$/.exec(lower);
  if (digitMatch) return digitMatch[1];
  return null;
}

/** Normalize one VT key chord (`"ctrl+c"`, `"Control+Shift+Tab"`, `"down"`), or null fail-closed. */
export function normalizeKeyChord(raw: string): string | null {
  if (raw.length === 0 || /\s/.test(raw)) return null;
  const parts = raw.split("+");
  if (parts.some((p) => p.length === 0)) return null;
  const keyToken = parts[parts.length - 1];
  const modTokens = parts.slice(0, -1);
  let ctrl = false;
  let alt = false;
  let shift = false;
  for (const mod of modTokens) {
    const lower = asciiLowerCase(mod);
    if (lower === "ctrl" || lower === "control") {
      if (ctrl) return null;
      ctrl = true;
    } else if (lower === "alt" || lower === "meta" || lower === "opt") {
      if (alt) return null;
      alt = true;
    } else if (lower === "shift") {
      if (shift) return null;
      shift = true;
    } else {
      return null;
    }
  }
  const key = normalizePrimaryKey(keyToken);
  if (!key) return null;
  const prefix = `${ctrl ? "ctrl+" : ""}${alt ? "alt+" : ""}${shift ? "shift+" : ""}`;
  return `${prefix}${key}`;
}

/** Parse space/comma-separated VT key chords fail-closed. */
export function parseKeyChordList(
  raw: string,
): { ok: true; keys: string[] } | { ok: false; message: string } {
  const tokens = raw
    .split(/[\s,]+/)
    .map((part) => part.trim())
    .filter((part) => part.length > 0);
  if (tokens.length === 0) {
    return { ok: false, message: "请输入至少一个按键规范（例如 down、enter、ctrl+c）" };
  }
  const normalized: string[] = [];
  for (const token of tokens) {
    const chord = normalizeKeyChord(token);
    if (!chord) {
      return { ok: false, message: `不支持的按键规范：${token}` };
    }
    normalized.push(chord);
  }
  return { ok: true, keys: normalized };
}
