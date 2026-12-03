// Theme normalization for the @xterm/xterm observe viewport (Issue #452 PR 2B,
// Track 2B).
//
// The dashboard tokens are authored in OKLCH (web/src/styles/spawn.css).
// xterm's canvas renderer parses theme colors with its own small CSS-color
// parser and does not understand `oklch(...)`, so every theme color is
// normalized to `#rrggbb` / `rgba(r,g,b,a)` before `new Terminal({ theme })`.
//
// Resolution order per token:
//   1. sample the computed token string through a 1x1 canvas
//      (`fillStyle` + `getImageData`), letting the browser's own CSS Color 4
//      conversion do the work (Chrome 111+/the E2E Chromium support oklch);
//   2. fall back to the built-in OKLCH -> linear-sRGB -> sRGB math, which is
//      also the deterministic path exercised by web/test/xtermTheme.test.ts
//      under Node (no canvas).
//
// The terminal `<section data-theme="dark">` declares the dark token values
// directly, so the xterm palette stays dark and legible in BOTH page themes
// (light page theme only changes the chrome around the terminal).

import type { ITheme } from "@xterm/xterm";

export interface RgbaColor {
  r: number;
  g: number;
  b: number;
  /** 0..1 */
  a: number;
}

const OKLCH_RE =
  /^oklch\(\s*([0-9]*\.?[0-9]+)(%?)\s+([0-9]*\.?[0-9]+)\s+([0-9]*\.?[0-9]+)(?:\s*\/\s*([0-9]*\.?[0-9]+)(%?))?\s*\)$/i;
const HEX_RE = /^#([0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})$/i;
const RGB_RE =
  /^rgba?\(\s*([0-9.]+)(%?)\s*[,\s]\s*([0-9.]+)(%?)\s*[,\s]\s*([0-9.]+)(%?)(?:\s*[\/,]\s*([0-9.]+)(%?))?\s*\)$/i;

function clampByte(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.min(255, Math.max(0, Math.round(value)));
}

function channelToSrgb(value: number): number {
  const c = Math.min(1, Math.max(0, value));
  const encoded = c <= 0.0031308 ? 12.92 * c : 1.055 * c ** (1 / 2.4) - 0.055;
  return clampByte(encoded * 255);
}

/** Convert OKLCH (L 0..1, C >= 0, hue degrees) to an sRGB RGBA color.
 * Uses the standard OKLab -> LMS -> linear-sRGB matrices. Low-chroma theme
 * tokens are inside the sRGB gamut; per-channel clamping handles rounding. */
export function oklchToRgba(
  lightness: number,
  chroma: number,
  hueDegrees: number,
  alpha = 1,
): RgbaColor {
  const hue = (hueDegrees * Math.PI) / 180;
  const a = chroma * Math.cos(hue);
  const b = chroma * Math.sin(hue);

  // OKLab coordinates -> cone responses (LMS).
  const lPrime = lightness + 0.3963377774 * a + 0.2158037573 * b;
  const mPrime = lightness - 0.1055613458 * a - 0.0638541728 * b;
  const sPrime = lightness - 0.0894841775 * a - 1.291485548 * b;
  const l = lPrime ** 3;
  const m = mPrime ** 3;
  const s = sPrime ** 3;

  // LMS -> linear sRGB.
  const linearR = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
  const linearG = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
  const linearB = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;

  return {
    r: channelToSrgb(linearR),
    g: channelToSrgb(linearG),
    b: channelToSrgb(linearB),
    a: Math.min(1, Math.max(0, alpha)),
  };
}

/** Parse `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb()/rgba()`, and `oklch()`
 * strings into RGBA. Returns null for anything unrecognized. */
export function parseColorToRgba(input: string): RgbaColor | null {
  const raw = input.trim();
  if (raw.length === 0) return null;

  const hex = HEX_RE.exec(raw);
  if (hex) {
    let digits = hex[1];
    if (digits.length === 3 || digits.length === 4) {
      digits = digits
        .split("")
        .map((ch) => ch + ch)
        .join("");
    }
    const r = parseInt(digits.slice(0, 2), 16);
    const g = parseInt(digits.slice(2, 4), 16);
    const b = parseInt(digits.slice(4, 6), 16);
    const a = digits.length === 8 ? parseInt(digits.slice(6, 8), 16) / 255 : 1;
    return { r, g, b, a };
  }

  const rgb = RGB_RE.exec(raw);
  if (rgb) {
    const channel = (num: string, percent: string | undefined): number =>
      percent === "%" ? clampByte((Number(num) / 100) * 255) : clampByte(Number(num));
    const alphaNum = rgb[7];
    const alphaPercent = rgb[8];
    const alpha = alphaNum === undefined ? 1 : alphaPercent === "%" ? Number(alphaNum) / 100 : Number(alphaNum);
    return {
      r: channel(rgb[1], rgb[2]),
      g: channel(rgb[3], rgb[4]),
      b: channel(rgb[5], rgb[6]),
      a: Number.isFinite(alpha) ? Math.min(1, Math.max(0, alpha)) : 1,
    };
  }

  const oklch = OKLCH_RE.exec(raw);
  if (oklch) {
    const l = Number(oklch[1]) * (oklch[2] === "%" ? 0.01 : 1);
    const c = Number(oklch[3]);
    const h = Number(oklch[4]);
    const alphaRaw = oklch[5];
    const alpha =
      alphaRaw === undefined ? 1 : Number(alphaRaw) * (oklch[6] === "%" ? 0.01 : 1);
    if (![l, c, h, alpha].every(Number.isFinite)) return null;
    return oklchToRgba(l, c, h, alpha);
  }

  return null;
}

/** Serialize an RGBA color as `#rrggbb` when opaque (xterm's parser is
 * happiest with hex) or `rgba(r, g, b, a)` when translucent. */
export function rgbaToCss(color: RgbaColor): string {
  const r = clampByte(color.r);
  const g = clampByte(color.g);
  const b = clampByte(color.b);
  const a = Math.min(1, Math.max(0, color.a));
  if (a >= 0.999) {
    return `#${[r, g, b].map((v) => v.toString(16).padStart(2, "0")).join("")}`;
  }
  return `rgba(${r}, ${g}, ${b}, ${Number(a.toFixed(3))})`;
}

export type ColorSampler = (input: string) => RgbaColor | null;

/** 1x1 canvas sampler: assign the raw CSS color to fillStyle, paint one pixel,
 * and read it back. Returns null when canvas/2d is unavailable or the color
 * string is rejected by the browser's parser. */
export function createCanvasColorSampler(): ColorSampler {
  let canvas: HTMLCanvasElement | null = null;
  let ctx: CanvasRenderingContext2D | null = null;
  return (input: string): RgbaColor | null => {
    try {
      if (typeof document === "undefined") return null;
      if (canvas === null) {
        canvas = document.createElement("canvas");
        canvas.width = 1;
        canvas.height = 1;
        ctx = canvas.getContext("2d", { willReadFrequently: true });
      }
      if (ctx === null) return null;
      // Unique sentinel: an invalid assignment leaves fillStyle unchanged.
      ctx.fillStyle = "#010203";
      ctx.fillStyle = input;
      if (ctx.fillStyle === "#010203") return null;
      ctx.clearRect(0, 0, 1, 1);
      ctx.fillRect(0, 0, 1, 1);
      const data = ctx.getImageData(0, 0, 1, 1).data;
      return { r: data[0], g: data[1], b: data[2], a: data[3] / 255 };
    } catch {
      return null;
    }
  };
}

/** Normalize one CSS color token to an xterm-safe CSS string. */
export function normalizeThemeColor(
  input: string | null | undefined,
  sample: ColorSampler = createCanvasColorSampler(),
): string {
  const raw = (input ?? "").trim();
  if (raw.length === 0) return "#000000";
  const sampled = sample(raw);
  if (sampled !== null) return rgbaToCss(sampled);
  const parsed = parseColorToRgba(raw);
  if (parsed !== null) return rgbaToCss(parsed);
  return "#000000";
}

interface ThemeColorEntry {
  key: keyof ITheme;
  /** CSS custom property name (without the leading `--`) read from the
   * dark terminal scope. */
  token?: string;
  /** Authoritative fallback color (the spawn.css dark value as authored). */
  fallback: string;
  /** Force translucency on the resolved RGB (selection layers). */
  alpha?: number;
}

/**
 * Palette mapping. Core roles reuse the dashboard's dark terminal tokens;
 * the ANSI slots map to the semantic ink tokens the TUI uses for status
 * colors, with derived bright/black variants so basic SGR output stays
 * legible on the dark terminal surface.
 */
const THEME_ENTRIES: readonly ThemeColorEntry[] = [
  { key: "background", token: "terminal", fallback: "oklch(0.19 0.006 250)" },
  { key: "foreground", token: "terminal-foreground", fallback: "oklch(0.88 0.006 250)" },
  { key: "cursor", token: "terminal-foreground", fallback: "oklch(0.88 0.006 250)" },
  { key: "cursorAccent", token: "terminal", fallback: "oklch(0.19 0.006 250)" },
  { key: "selectionBackground", token: "accent", fallback: "oklch(0.72 0.055 245)", alpha: 0.32 },
  { key: "selectionInactiveBackground", token: "accent", fallback: "oklch(0.72 0.055 245)", alpha: 0.18 },
  // ANSI black is a visible dark gray (not the background itself).
  { key: "black", fallback: "oklch(0.38 0.01 250)" },
  { key: "red", token: "fail-ink", fallback: "oklch(0.82 0.05 15)" },
  { key: "green", token: "ok-ink", fallback: "oklch(0.82 0.05 150)" },
  { key: "yellow", token: "wait-ink", fallback: "oklch(0.84 0.06 80)" },
  { key: "blue", token: "info-ink", fallback: "oklch(0.82 0.045 235)" },
  { key: "magenta", token: "judge-ink", fallback: "oklch(0.82 0.045 300)" },
  { key: "cyan", fallback: "oklch(0.82 0.05 195)" },
  { key: "white", token: "ink", fallback: "oklch(0.93 0.004 250)" },
  { key: "brightBlack", token: "ink-3", fallback: "oklch(0.72 0.01 250)" },
  { key: "brightRed", fallback: "oklch(0.88 0.058 15)" },
  { key: "brightGreen", fallback: "oklch(0.88 0.058 150)" },
  { key: "brightYellow", fallback: "oklch(0.9 0.065 80)" },
  { key: "brightBlue", fallback: "oklch(0.88 0.05 235)" },
  { key: "brightMagenta", fallback: "oklch(0.88 0.05 300)" },
  { key: "brightCyan", fallback: "oklch(0.88 0.055 195)" },
  { key: "brightWhite", fallback: "oklch(0.98 0.002 250)" },
];

/** Build the xterm theme from a token reader (pure/injectable for tests). */
export function buildXtermTheme(
  readToken: (name: string) => string | null | undefined,
  sample: ColorSampler = createCanvasColorSampler(),
): ITheme {
  const theme: Record<string, string> = {};
  for (const entry of THEME_ENTRIES) {
    const tokenValue = entry.token ? readToken(entry.token) : null;
    const source = tokenValue != null && tokenValue.trim().length > 0 ? tokenValue : entry.fallback;
    let css = normalizeThemeColor(source, sample);
    if (entry.alpha !== undefined) {
      const rgba = parseColorToRgba(css) ?? parseColorToRgba(entry.fallback);
      if (rgba !== null) {
        css = rgbaToCss({ ...rgba, a: entry.alpha });
      }
    }
    theme[entry.key as string] = css;
  }
  return theme as ITheme;
}

/** Resolve the xterm theme from the dark terminal scope surrounding `hostEl`.
 * Safe to call in the browser only; the viewport gates capability first. */
export function resolveXtermTheme(hostEl?: Element | null): ITheme {
  const scope =
    (hostEl?.closest?.("[data-theme='dark']") as Element | null | undefined) ?? hostEl ?? null;
  const styles =
    scope !== null && typeof window !== "undefined" ? window.getComputedStyle(scope) : null;
  return buildXtermTheme((name) => styles?.getPropertyValue(`--${name}`) ?? null);
}
