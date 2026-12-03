// Pure tests for the xterm theme normalization (Issue #452 PR 2B).
// The canvas sampler is unavailable under Node, so these exercise the
// deterministic OKLCH -> sRGB math and the token -> ITheme mapping with a
// null sampler (the same math path used as the browser fallback).

import assert from "node:assert/strict";
import { test } from "node:test";

import {
  buildXtermTheme,
  normalizeThemeColor,
  oklchToRgba,
  parseColorToRgba,
  rgbaToCss,
} from "../src/components/agents/xtermTheme.ts";

const NULL_SAMPLER = () => null;

test("parseColorToRgba handles hex, rgb/rgba and oklch", () => {
  assert.deepEqual(parseColorToRgba("#fff"), { r: 255, g: 255, b: 255, a: 1 });
  assert.deepEqual(parseColorToRgba("#121416"), { r: 18, g: 20, b: 22, a: 1 });
  assert.deepEqual(parseColorToRgba("#12141680"), {
    r: 18,
    g: 20,
    b: 22,
    a: 0x80 / 255,
  });
  assert.deepEqual(parseColorToRgba("rgb(18, 20, 22)"), { r: 18, g: 20, b: 22, a: 1 });
  const rgba = parseColorToRgba("rgba(136, 169, 197, 0.32)");
  assert.equal(rgba?.r, 136);
  assert.equal(rgba?.g, 169);
  assert.equal(rgba?.b, 197);
  assert.ok(Math.abs((rgba?.a ?? 0) - 0.32) < 1e-9);

  const oklch = parseColorToRgba("oklch(0.19 0.006 250)");
  assert.ok(oklch, "oklch parses");
  assert.equal(rgbaToCss(oklch!), "#121416");

  assert.equal(parseColorToRgba("not-a-color"), null);
  assert.equal(parseColorToRgba(""), null);
});

test("oklch conversion keeps the dark terminal palette legible", () => {
  const bg = oklchToRgba(0.19, 0.006, 250);
  const fg = oklchToRgba(0.88, 0.006, 250);
  assert.equal(rgbaToCss(bg), "#121416");
  assert.equal(rgbaToCss(fg), "#d5d8db");

  function luminance(c: { r: number; g: number; b: number }): number {
    const channels = [c.r, c.g, c.b].map((v) => {
      const s = v / 255;
      return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2];
  }
  const contrast =
    (Math.max(luminance(fg), luminance(bg)) + 0.05) /
    (Math.min(luminance(fg), luminance(bg)) + 0.05);
  assert.ok(contrast >= 7, `terminal foreground contrast ${contrast.toFixed(2)} must stay AA`);
});

test("normalizeThemeColor falls back through math and finally black", () => {
  assert.equal(normalizeThemeColor("oklch(0.88 0.006 250)", NULL_SAMPLER), "#d5d8db");
  assert.equal(normalizeThemeColor("#abcdef", NULL_SAMPLER), "#abcdef");
  assert.equal(normalizeThemeColor("  ", NULL_SAMPLER), "#000000");
  assert.equal(normalizeThemeColor("garbage", NULL_SAMPLER), "#000000");
  // A sampler result wins over math (browser canvas path).
  assert.equal(
    normalizeThemeColor("oklch(0.19 0.006 250)", () => ({ r: 1, g: 2, b: 3, a: 1 })),
    "#010203",
  );
});

test("buildXtermTheme maps every ANSI slot from dark tokens and normalizes colors", () => {
  const tokens: Record<string, string> = {
    terminal: "oklch(0.19 0.006 250)",
    "terminal-foreground": "oklch(0.88 0.006 250)",
    accent: "oklch(0.72 0.055 245)",
    ink: "oklch(0.93 0.004 250)",
    "ink-3": "oklch(0.72 0.01 250)",
    "ok-ink": "oklch(0.82 0.05 150)",
    "wait-ink": "oklch(0.84 0.06 80)",
    "fail-ink": "oklch(0.82 0.05 15)",
    "info-ink": "oklch(0.82 0.045 235)",
    "judge-ink": "oklch(0.82 0.045 300)",
  };
  const theme = buildXtermTheme((name) => tokens[name] ?? null, NULL_SAMPLER) as Record<string, string>;

  // Core roles.
  assert.equal(theme.background, "#121416");
  assert.equal(theme.foreground, "#d5d8db");
  assert.equal(theme.cursor, "#d5d8db");
  assert.equal(theme.cursorAccent, "#121416");
  assert.match(theme.selectionBackground, /^rgba\(136, 169, 197, 0\.32\)$/);
  assert.match(theme.selectionInactiveBackground, /^rgba\(136, 169, 197, 0\.18\)$/);

  // All 16 ANSI slots are present and xterm-safe (hex or rgba only).
  const ansiKeys = [
    "black", "red", "green", "yellow", "blue", "magenta", "cyan", "white",
    "brightBlack", "brightRed", "brightGreen", "brightYellow", "brightBlue",
    "brightMagenta", "brightCyan", "brightWhite",
  ];
  for (const key of ansiKeys) {
    assert.ok(theme[key], `missing ANSI theme slot ${key}`);
    assert.match(theme[key], /^#([0-9a-f]{6})$|^rgba\(/i, `${key} must be normalized: ${theme[key]}`);
  }

  // Token-derived semantic colors match the math conversion.
  assert.equal(theme.red, "#e3b8ba");
  assert.equal(theme.green, "#aeceb3");
  assert.equal(theme.yellow, "#dfc79f");
  assert.equal(theme.blue, "#a9c9de");
  assert.equal(theme.magenta, "#c8bede");
  assert.equal(theme.white, "#e6e8ea");
  assert.equal(theme.brightBlack, "#a0a5ab");
});

test("buildXtermTheme uses authored fallbacks when tokens are missing", () => {
  const theme = buildXtermTheme(() => null, NULL_SAMPLER) as Record<string, string>;
  assert.equal(theme.background, "#121416");
  assert.equal(theme.foreground, "#d5d8db");
  assert.equal(theme.green, "#aeceb3");
  // Every value must still be a normalized CSS color, never raw oklch.
  for (const [key, value] of Object.entries(theme)) {
    assert.ok(!value.includes("oklch"), `${key} leaked unnormalized oklch: ${value}`);
  }
});
