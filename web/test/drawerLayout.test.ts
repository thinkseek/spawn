import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

test("Drawer isolates header overflow, expands height dynamically, enforces Close shrink-0/44px touch target, and respects safe-area", () => {
  const ui = readFileSync(new URL("../src/components/ui.tsx", import.meta.url), "utf8");
  const drawerIdx = ui.indexOf("export function Drawer(");
  assert.ok(drawerIdx >= 0, "Drawer component exported from ui.tsx");
  const drawerSlice = ui.slice(drawerIdx, ui.indexOf("export function chip("));

  assert.ok(drawerSlice.includes("min-h-14 shrink-0"), "Drawer header uses min-h-14 instead of rigid h-14");
  assert.ok(drawerSlice.includes("env(safe-area-inset-top)"), "Drawer header pads for tablet/notch safe-area");
  assert.ok(drawerSlice.includes("cx(DRAWER_ROW, \"min-w-0 flex-1 gap-2 overflow-hidden"), "Drawer title container clips overflow");
  assert.ok(drawerSlice.includes("lg:inline pointer-coarse:hidden"), "Drawer hides esc kbd shortcut on touch/tablet devices");
  assert.ok(
    drawerSlice.includes('aria-label="Close"') && drawerSlice.includes("shrink-0") && drawerSlice.includes("pointer-coarse:size-11"),
    "Drawer Close button never shrinks and uses 44px touch target on coarse pointers",
  );
});

test("Drawer header bar never clips the Close button's focus ring", () => {
  const ui = readFileSync(new URL("../src/components/ui.tsx", import.meta.url), "utf8");
  const drawer = ui.slice(ui.indexOf("export function Drawer("), ui.indexOf("export function chip("));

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

  const headerSlice = ui.slice(ui.indexOf("export function CardHeader("), ui.indexOf("export function PageHeader("));
  assert.ok(headerSlice.includes("min-h-10"), "CardHeader uses min-h-10 instead of fixed h-10");
  assert.ok(!/"[^"]*\bflex h-10\b/.test(headerSlice), "CardHeader must not hardcode single-line flex h-10");
  assert.ok(headerSlice.includes("flex-wrap"), "CardHeader wraps title and meta onto secondary rows");
  assert.ok(!headerSlice.includes("ml-auto flex min-w-0 shrink-0"), "CardHeader meta must not set shrink-0 against wrapping title");
});

test("Drawer puts actions, esc and Close in one control row of the title row's height", () => {
  const ui = readFileSync(new URL("../src/components/ui.tsx", import.meta.url), "utf8");
  const drawer = ui.slice(ui.indexOf("export const DRAWER_ROW"), ui.indexOf("export function chip("));
  const row = /export const DRAWER_ROW = "([^"]*)"/.exec(drawer);
  assert.ok(row, "DRAWER_ROW exported");
  assert.ok(row[1].includes("min-h-8") && row[1].includes("items-center"), "the row is 32px and centres its items");
  assert.ok(row[1].includes("pointer-coarse:min-h-11"), "the row grows with the 44px touch Close button");
  const headerBar = /<header className="([^"]*)"/.exec(drawer);
  assert.ok(headerBar && headerBar[1].includes("items-start"), "a taller header keeps the controls on its first line");
  const controls = drawer.slice(drawer.indexOf('cx(DRAWER_ROW, "shrink-0'), drawer.indexOf("</header>"));
  assert.ok(controls.indexOf("{actions}") >= 0, "actions render in the control row");
  assert.ok(controls.indexOf("{actions}") < controls.indexOf("<kbd"), "actions come before esc");
  assert.ok(controls.indexOf("<kbd") < controls.indexOf('aria-label="Close"'), "esc comes before Close");
});

test("AgentDetail puts the timeline button in the drawer's actions and its title row at the control row's height", () => {
  const detail = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  const actions = detail.slice(detail.indexOf("actions={"), detail.indexOf("header={"));
  assert.ok(actions.includes("onOpenTimeline(sessionId)"), "the timeline button is an action");
  const header = detail.slice(detail.indexOf("header={"), detail.indexOf("<AgentSummary"));
  assert.ok(!header.includes("onOpenTimeline"), "the header no longer holds the button");
  assert.ok(header.includes("cx(DRAWER_ROW,"), "the title row uses the control row's height");
});

test("AgentDetail matches the loop terminal with the camelCase target, shares the attach controller ref, and mounts the mobile QuickKeyBar", () => {
  const detail = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");

  // The prescribed camelCase match target: the drawer's ledger session id is
  // not the loop owner label ("spawn"), so execution/workspace tiers match.
  assert.ok(
    /matchAgentTerminal\(terminals\.data,\s*\{[\s\S]*?sessionId:\s*sessionId,[\s\S]*?agentId:\s*agent\.agent_id \?\? null,[\s\S]*?executionId:\s*agent\.execution_id \?\? null,[\s\S]*?\}\)/.test(detail),
    "AgentDetail passes { sessionId, agentId, executionId } to matchAgentTerminal",
  );
  // Controllability reuses the shared predicate (operator role + not observe-only).
  assert.ok(
    detail.includes("shouldUseInteractiveAttach(operatorCanMutate, observeOnlyTerminal)"),
    "interactive mode reuses shouldUseInteractiveAttach with the observe-only flag",
  );
  // One stable controller ref is created and handed to the embedded viewport.
  assert.ok(
    detail.includes("useRef<AgentAttachController | null>(null)"),
    "AgentScreen creates an AgentAttachController ref",
  );
  assert.ok(
    /<AgentObserveViewport[\s\S]*?controllerRef=\{terminalControllerRef\}/.test(detail),
    "the embedded AgentObserveViewport receives terminalControllerRef",
  );
  // The shared six-chord bar mounts in the TerminalPanel footer only while
  // the stream is live and the attach is interactive; its buttons drive the
  // same controller the viewport uses.
  assert.ok(
    /footer=\{\s*streamLive && interactiveAttach \?\s*\(\s*<QuickKeyBar[\s\S]*?live=\{streamLive\}[\s\S]*?controllerRef=\{terminalControllerRef\}/.test(detail),
    "QuickKeyBar renders in the panel footer for live interactive streams",
  );
  assert.ok(
    detail.includes('import { QuickKeyBar } from "../agents/QuickKeyBar"'),
    "AgentDetail imports the shared QuickKeyBar (no duplicated bar logic)",
  );
  // The full-screen deep link stays a 32px+ touch target on coarse pointers.
  const fsStart = detail.indexOf('data-interactive-fullscreen=""');
  const fsEnd = detail.indexOf("</a>", fsStart);
  assert.ok(fsStart >= 0 && fsEnd > fsStart, "the fullscreen link exists");
  assert.ok(
    detail.slice(fsStart, fsEnd).includes("pointer-coarse:min-h-8"),
    "the #/terminal fullscreen link keeps min-h-8 on mobile",
  );
});
