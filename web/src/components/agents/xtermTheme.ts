// Theme normalization for @xterm/xterm observe viewport (OKLCH -> #rrggbb / rgba).
import type { ITheme } from "@xterm/xterm";

export interface RgbaColor {
  r: number;
  g: number;
  b: number;
  a: number;
}

const OKLCH_RE =
  /^oklch\(\s*([0-9]*\.?[0-9]+)(%?)\s+([0-9]*\.?[0-9]+)\s+([0-9]*\.?[0-9]+)(?:\s*\/\s*([0-9]*\.?[0-9]+)(%?))?\s*\)$/i;
const HEX_RE = /^#([0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})$/i;
const RGB_RE =
  /^rgba?\(\s*([0-9.]+)(%?)\s*[,\s]\s*([0-9.]+)(%?)\s*[,\s]\s*([0-9.]+)(%?)(?:\s*[\/,]\s*([0-9.]+)(%?))?\s*\)$/i;

const clamp01 = (v: number): number => Math.min(1, Math.max(0, v));
const clampByte = (v: number): number =>
  Number.isFinite(v) ? Math.min(255, Math.max(0, Math.round(v))) : 0;
const channelToSrgb = (v: number): number => {
  const c = clamp01(v);
  return clampByte((c <= 0.0031308 ? 12.92 * c : 1.055 * c ** (1 / 2.4) - 0.055) * 255);
};

export function oklchToRgba(
  lightness: number,
  chroma: number,
  hueDegrees: number,
  alpha = 1,
): RgbaColor {
  const hue = (hueDegrees * Math.PI) / 180;
  const a = chroma * Math.cos(hue);
  const b = chroma * Math.sin(hue);
  const l = (lightness + 0.3963377774 * a + 0.2158037573 * b) ** 3;
  const m = (lightness - 0.1055613458 * a - 0.0638541728 * b) ** 3;
  const s = (lightness - 0.0894841775 * a - 1.291485548 * b) ** 3;
  return {
    r: channelToSrgb(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
    g: channelToSrgb(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
    b: channelToSrgb(-0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s),
    a: clamp01(alpha),
  };
}

export function parseColorToRgba(input: string): RgbaColor | null {
  const raw = input.trim();
  if (!raw) return null;

  const hex = HEX_RE.exec(raw);
  if (hex) {
    let d = hex[1];
    if (d.length === 3 || d.length === 4) d = [...d].map((c) => c + c).join("");
    return {
      r: parseInt(d.slice(0, 2), 16),
      g: parseInt(d.slice(2, 4), 16),
      b: parseInt(d.slice(4, 6), 16),
      a: d.length === 8 ? parseInt(d.slice(6, 8), 16) / 255 : 1,
    };
  }

  const rgb = RGB_RE.exec(raw);
  if (rgb) {
    const ch = (n: string, pct?: string) =>
      clampByte(pct === "%" ? (Number(n) / 100) * 255 : Number(n));
    const a = rgb[7] === undefined ? 1 : Number(rgb[7]) * (rgb[8] === "%" ? 0.01 : 1);
    return {
      r: ch(rgb[1], rgb[2]),
      g: ch(rgb[3], rgb[4]),
      b: ch(rgb[5], rgb[6]),
      a: Number.isFinite(a) ? clamp01(a) : 1,
    };
  }

  const oklch = OKLCH_RE.exec(raw);
  if (oklch) {
    const l = Number(oklch[1]) * (oklch[2] === "%" ? 0.01 : 1);
    const c = Number(oklch[3]);
    const h = Number(oklch[4]);
    const a = oklch[5] === undefined ? 1 : Number(oklch[5]) * (oklch[6] === "%" ? 0.01 : 1);
    return [l, c, h, a].every(Number.isFinite) ? oklchToRgba(l, c, h, a) : null;
  }
  return null;
}

export function rgbaToCss(color: RgbaColor): string {
  const [r, g, b] = [clampByte(color.r), clampByte(color.g), clampByte(color.b)];
  const a = clamp01(color.a);
  return a >= 0.999
    ? `#${[r, g, b].map((v) => v.toString(16).padStart(2, "0")).join("")}`
    : `rgba(${r}, ${g}, ${b}, ${Number(a.toFixed(3))})`;
}

export type ColorSampler = (input: string) => RgbaColor | null;

export function createCanvasColorSampler(): ColorSampler {
  let canvas: HTMLCanvasElement | null = null;
  let ctx: CanvasRenderingContext2D | null = null;
  return (input) => {
    try {
      if (typeof document === "undefined") return null;
      if (!canvas) {
        canvas = document.createElement("canvas");
        canvas.width = 1;
        canvas.height = 1;
        ctx = canvas.getContext("2d", { willReadFrequently: true });
      }
      if (!ctx) return null;
      ctx.fillStyle = "#010203";
      ctx.fillStyle = input;
      if (ctx.fillStyle === "#010203") return null;
      ctx.clearRect(0, 0, 1, 1);
      ctx.fillRect(0, 0, 1, 1);
      const d = ctx.getImageData(0, 0, 1, 1).data;
      return { r: d[0], g: d[1], b: d[2], a: d[3] / 255 };
    } catch {
      return null;
    }
  };
}

export function normalizeThemeColor(
  input: string | null | undefined,
  sample: ColorSampler = createCanvasColorSampler(),
): string {
  const raw = (input ?? "").trim();
  if (!raw) return "#000000";
  const resolved = sample(raw) ?? parseColorToRgba(raw);
  return resolved ? rgbaToCss(resolved) : "#000000";
}

const THEME_ENTRIES: ReadonlyArray<
  readonly [key: keyof ITheme, fallback: string, token?: string, alpha?: number]
> = [
  ["background", "oklch(0.19 0.006 250)", "terminal"],
  ["foreground", "oklch(0.88 0.006 250)", "terminal-foreground"],
  ["cursor", "oklch(0.88 0.006 250)", "terminal-foreground"],
  ["cursorAccent", "oklch(0.19 0.006 250)", "terminal"],
  ["selectionBackground", "oklch(0.72 0.055 245)", "accent", 0.32],
  ["selectionInactiveBackground", "oklch(0.72 0.055 245)", "accent", 0.18],
  ["black", "oklch(0.38 0.01 250)"],
  ["red", "oklch(0.82 0.05 15)", "fail-ink"],
  ["green", "oklch(0.82 0.05 150)", "ok-ink"],
  ["yellow", "oklch(0.84 0.06 80)", "wait-ink"],
  ["blue", "oklch(0.82 0.045 235)", "info-ink"],
  ["magenta", "oklch(0.82 0.045 300)", "judge-ink"],
  ["cyan", "oklch(0.82 0.05 195)"],
  ["white", "oklch(0.93 0.004 250)", "ink"],
  ["brightBlack", "oklch(0.72 0.01 250)", "ink-3"],
  ["brightRed", "oklch(0.88 0.058 15)"],
  ["brightGreen", "oklch(0.88 0.058 150)"],
  ["brightYellow", "oklch(0.9 0.065 80)"],
  ["brightBlue", "oklch(0.88 0.05 235)"],
  ["brightMagenta", "oklch(0.88 0.05 300)"],
  ["brightCyan", "oklch(0.88 0.055 195)"],
  ["brightWhite", "oklch(0.98 0.002 250)"],
];

export function buildXtermTheme(
  readToken: (name: string) => string | null | undefined,
  sample: ColorSampler = createCanvasColorSampler(),
): ITheme {
  const theme: Record<string, string> = {};
  for (const [key, fallback, token, alpha] of THEME_ENTRIES) {
    const tokenVal = token ? readToken(token) : null;
    let css = normalizeThemeColor(tokenVal?.trim() ? tokenVal : fallback, sample);
    if (alpha !== undefined) {
      const rgba = parseColorToRgba(css) ?? parseColorToRgba(fallback);
      if (rgba) css = rgbaToCss({ ...rgba, a: alpha });
    }
    theme[key as string] = css;
  }
  return theme as ITheme;
}

export function resolveXtermTheme(hostEl?: Element | null): ITheme {
  const scope =
    (hostEl?.closest?.("[data-theme='dark']") as Element | null | undefined) ?? hostEl ?? null;
  const styles = scope && typeof window !== "undefined" ? window.getComputedStyle(scope) : null;
  return buildXtermTheme((name) => styles?.getPropertyValue(`--${name}`) ?? null);
}
