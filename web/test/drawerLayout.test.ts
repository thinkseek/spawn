import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

test("Drawer isolates header overflow, expands height dynamically, enforces Close shrink-0/44px touch target, and respects safe-area", () => {
  const ui = readFileSync(new URL("../src/components/ui.tsx", import.meta.url), "utf8");
  const drawerIdx = ui.indexOf("export function Drawer(");
  assert.ok(drawerIdx >= 0, "Drawer component exported from ui.tsx");
  const drawerSlice = ui.slice(drawerIdx, drawerIdx + 2000);

  assert.ok(drawerSlice.includes("min-h-14 shrink-0"), "Drawer header uses min-h-14 instead of rigid h-14");
  assert.ok(drawerSlice.includes("env(safe-area-inset-top)"), "Drawer header pads for tablet/notch safe-area");
  assert.ok(drawerSlice.includes("min-w-0 flex-1 items-center gap-2 overflow-hidden"), "Drawer title container clips overflow");
  assert.ok(drawerSlice.includes("lg:inline pointer-coarse:hidden"), "Drawer hides esc kbd shortcut on touch/tablet devices");
  assert.ok(
    drawerSlice.includes('aria-label="Close"') && drawerSlice.includes("shrink-0") && drawerSlice.includes("pointer-coarse:size-11"),
    "Drawer Close button never shrinks and uses 44px touch target on coarse pointers",
  );
});

test("Drawer header bar never clips the Close button's focus ring", () => {
  const ui = readFileSync(new URL("../src/components/ui.tsx", import.meta.url), "utf8");
  const drawer = ui.slice(ui.indexOf("export function Drawer("), ui.indexOf("export function Tabs<"));

  const headerBar = /<header className="([^"]*)"/.exec(drawer);
  assert.ok(headerBar, "Drawer header bar located");
  assert.ok(!/\boverflow-(hidden|clip|auto|scroll)\b/.test(headerBar[1]), "header bar itself does not clip");

  const aside = drawer.slice(drawer.indexOf("<aside"), drawer.indexOf("<header"));
  assert.ok(!/\boverflow-(hidden|clip)\b/.test(aside), "drawer panel does not clip its header");

  const closeButton = drawer.slice(drawer.indexOf("<button"), drawer.indexOf("</button>"));
  assert.ok(closeButton.includes('aria-label="Close"'), "Close button located");
  assert.ok(closeButton.includes("FOCUS_RING"), "Close button shows the shared keyboard focus ring");
  assert.ok(!closeButton.includes("outline-none"), "nothing beside the ring turns the outline off");
});

test("AgentDetail splits title row and wrapping badge bar without shrink-0 on heading so tablet Close never overlaps", () => {
  const detail = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  const headerStart = detail.indexOf("header={");
  const headerEnd = detail.indexOf("<AgentSummary", headerStart);
  assert.ok(headerStart > 0 && headerEnd > headerStart, "AgentDetail header block located");
  const headerBlock = detail.slice(headerStart, headerEnd);

  assert.ok(!headerBlock.includes("shrink-0 truncate"), "AgentDetail h2 must NOT forbid shrinking with shrink-0");
  assert.ok(headerBlock.includes("min-w-0 flex-1 truncate"), "AgentDetail h2 uses min-w-0 flex-1 truncate");
  assert.ok(headerBlock.includes("flex-wrap"), "AgentDetail header badges wrap cleanly onto secondary row");
  assert.ok(headerBlock.includes("useLocale") || detail.includes("tr(locale,"), "AgentDetail localizes header strings via tr()");
});

test("CardHeader expands height with flex-wrap instead of rigid h-10 so long titles and meta never overflow one line", () => {
  const ui = readFileSync(new URL("../src/components/ui.tsx", import.meta.url), "utf8");
  const card = ui.slice(ui.indexOf("export function Card("), ui.indexOf("export function CardHeader("));
  assert.ok(card.includes("min-w-0"), "Card keeps min-w-0 inside flex containers");

  const headerSlice = ui.slice(ui.indexOf("export function CardHeader("), ui.indexOf("export function Eyebrow("));
  assert.ok(headerSlice.includes("min-h-10"), "CardHeader uses min-h-10 instead of fixed h-10");
  assert.ok(!/"[^"]*\bflex h-10\b/.test(headerSlice), "CardHeader must not hardcode single-line flex h-10");
  assert.ok(headerSlice.includes("flex-wrap"), "CardHeader wraps title and meta onto secondary rows");
  assert.ok(!headerSlice.includes("ml-auto flex min-w-0 shrink-0"), "CardHeader meta must not set shrink-0 against wrapping title");
});
