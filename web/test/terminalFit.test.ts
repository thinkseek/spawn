// Unit tests for the pinned-terminal fit (terminalFit.ts): recognising a
// window a multiplexer keeps smaller than the bridge client, and scaling it
// into the panel.
//
// Run: `node --test web/test/terminalFit.test.ts` (Node 22 type stripping).

import assert from "node:assert/strict";
import { test } from "node:test";

import {
  computeTerminalFitGrid,
  probePinnedTerminal,
  type TerminalFitWindow,
} from "../src/components/agents/terminalFit.ts";

/** A blank screen of `cols × rows`. */
function screen(cols: number, rows: number): string[][] {
  return Array.from({ length: rows }, () => Array.from({ length: cols }, () => " "));
}

function reader(grid: string[][]): (x: number, y: number) => string {
  return (x, y) => grid[y]?.[x] ?? "";
}

/**
 * What a terminal multiplexer draws for a client of `cols × rows` attached to a session
 * whose window stays at `paneCols × paneRows`: the window top-left, a border
 * right of it and below it, its fill character everywhere else, and the
 * status lines at the bottom of the client.
 */
function pinnedScreen(
  cols: number,
  rows: number,
  paneCols: number,
  paneRows: number,
  statusRows = 1,
): string[][] {
  const grid = screen(cols, rows);
  for (let y = 0; y < paneRows; y += 1) {
    for (let x = 0; x < paneCols; x += 1) grid[y][x] = "x";
  }
  if (paneCols < cols) {
    for (let y = 0; y < paneRows; y += 1) grid[y][paneCols] = "│";
    for (let y = 0; y < paneRows; y += 1) {
      for (let x = paneCols + 1; x < cols; x += 1) grid[y][x] = "·";
    }
  }
  if (paneRows < rows) {
    for (let x = 0; x < paneCols; x += 1) grid[paneRows][x] = "─";
    for (let y = paneRows + 1; y < rows - statusRows; y += 1) {
      for (let x = 0; x < cols; x += 1) grid[y][x] = "·";
    }
  }
  for (let y = rows - statusRows; y < rows; y += 1) grid[y][0] = "[";
  return grid;
}

test("a window pinned at the pane's size under a larger client is fitted: window columns, pane rows plus the status line", () => {
  const grid = pinnedScreen(133, 35, 80, 23);
  const fit = probePinnedTerminal({ cols: 133, rows: 35, paneCols: 80, paneRows: 23, readCell: reader(grid) });
  assert.deepEqual(fit, { cols: 80, rows: 24, paneRows: 23, statusRows: 1 } satisfies TerminalFitWindow);
});

test("a window that fills its client is not fitted", () => {
  const grid = pinnedScreen(133, 35, 133, 34);
  assert.equal(
    probePinnedTerminal({ cols: 133, rows: 35, paneCols: 133, paneRows: 34, readCell: reader(grid) }),
    null,
  );
});

test("a window narrower than the client but as tall as it, above its status line, is fitted with the pane's rows", () => {
  const grid = pinnedScreen(133, 25, 80, 24);
  const fit = probePinnedTerminal({ cols: 133, rows: 25, paneCols: 80, paneRows: 24, readCell: reader(grid) });
  assert.deepEqual(fit, { cols: 80, rows: 25, paneRows: 24, statusRows: 1 });
});

test("a margin with no status line under the window is not fitted: nothing tells it from a screen of one repeated character", () => {
  const grid = pinnedScreen(100, 30, 80, 23, 0);
  assert.equal(
    probePinnedTerminal({ cols: 100, rows: 30, paneCols: 80, paneRows: 23, readCell: reader(grid) }),
    null,
  );
  // The terminal follows its client and fills it with one character, while
  // a poll still reports the pane at its size before a resize.
  const wall = screen(115, 33).map((row) => row.map(() => "x"));
  assert.equal(
    probePinnedTerminal({ cols: 115, rows: 33, paneCols: 80, paneRows: 24, readCell: reader(wall) }),
    null,
  );
});

test("two status lines are kept below the window", () => {
  const grid = pinnedScreen(100, 30, 80, 23, 2);
  const fit = probePinnedTerminal({ cols: 100, rows: 30, paneCols: 80, paneRows: 23, readCell: reader(grid) });
  assert.deepEqual(fit, { cols: 80, rows: 25, paneRows: 23, statusRows: 2 });
});

test("a split window is not fitted: the polled pane is not the whole window, so shrinking the client would squeeze the other pane", () => {
  const grid = pinnedScreen(133, 35, 47, 23);
  // The pane right of the polled one: its prompt on the first row.
  for (let x = 48; x < 80; x += 1) grid[0][x] = "p";
  assert.equal(
    probePinnedTerminal({ cols: 133, rows: 35, paneCols: 47, paneRows: 23, readCell: reader(grid) }),
    null,
  );
  // The same with an idle neighbour (blank cells where the fill would be).
  const idle = pinnedScreen(133, 35, 47, 23);
  for (let y = 0; y < 23; y += 1) {
    for (let x = 48; x < 80; x += 1) idle[y][x] = " ";
  }
  assert.equal(
    probePinnedTerminal({ cols: 133, rows: 35, paneCols: 47, paneRows: 23, readCell: reader(idle) }),
    null,
  );
});

test("a screen whose margin is not one uniform fill is not fitted", () => {
  const stray = pinnedScreen(133, 35, 80, 23);
  stray[5][100] = "a";
  assert.equal(
    probePinnedTerminal({ cols: 133, rows: 35, paneCols: 80, paneRows: 23, readCell: reader(stray) }),
    null,
  );
  const blankMargin = screen(133, 35);
  for (let y = 0; y < 23; y += 1) {
    for (let x = 0; x < 80; x += 1) blankMargin[y][x] = "x";
  }
  assert.equal(
    probePinnedTerminal({ cols: 133, rows: 35, paneCols: 80, paneRows: 23, readCell: reader(blankMargin) }),
    null,
  );
});

test("more status lines than a multiplexer keeps, or a pane larger than the client, is not fitted", () => {
  const grid = pinnedScreen(100, 30, 80, 20, 6);
  assert.equal(
    probePinnedTerminal({ cols: 100, rows: 30, paneCols: 80, paneRows: 20, readCell: reader(grid) }),
    null,
  );
  assert.equal(
    probePinnedTerminal({ cols: 80, rows: 24, paneCols: 100, paneRows: 24, readCell: reader(screen(80, 24)) }),
    null,
  );
  assert.equal(
    probePinnedTerminal({ cols: 80, rows: 24, paneCols: 80, paneRows: 23, readCell: reader(screen(80, 24)) }),
    null,
    "one spare row holds the status line: nothing is left over",
  );
});

test("the fitted grid is scaled to the panel's width and never overflows its height", () => {
  // 80 columns across 720px: 15px cells of 9px; 24 rows of 18.75px need 450px.
  const wide = computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 720, heightPx: 800, minFontSize: 13 });
  assert.equal(wide.fontSize, 15);
  assert.equal(wide.cols, 80);
  assert.equal(wide.rows, 24);

  // The same terminal with 800px of width but only 500px of height: 500px
  // over 24 rows of 1.25 line height allows 16.5px, and the columns leave room.
  const limited = computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 800, heightPx: 500, minFontSize: 13 });
  assert.equal(limited.fontSize, 16.5);
  assert.ok(limited.cellHeightPx * 24 <= 500 && limited.cellWidthPx * 80 <= 800);

  // A wide panel and a short one: whichever dimension is tighter wins.
  const both = computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 720, heightPx: 500, minFontSize: 13 });
  assert.equal(both.fontSize, 15, "720px over 80 columns is 15px");

  // The same terminal in a panel only 360px tall does not go below the
  // smallest interactive font: the host scrolls.
  const short = computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 720, heightPx: 360, minFontSize: 13 });
  assert.equal(short.fontSize, 13);
  assert.ok(short.cellHeightPx * 24 > 360);

  const tall = computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 1400, heightPx: 500, minFontSize: 13 });
  assert.equal(tall.fontSize, 16.5, "500px over 24 rows of 1.25 line height, in half-pixel steps");
  assert.ok(tall.cellHeightPx * 24 <= 500);
});

test("the fitted grid stays inside the interactive font band's floor, the fit ceiling and the protocol bounds", () => {
  assert.equal(computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 4000, heightPx: 4000, minFontSize: 13 }).fontSize, 32);
  assert.equal(
    computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 4000, heightPx: 4000, minFontSize: 13, maxFontSize: 20 }).fontSize,
    20,
  );
  assert.equal(
    computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 300, heightPx: 100, minFontSize: 13 }).fontSize,
    13,
  );
  const bounded = computeTerminalFitGrid({ cols: 80, rows: 240, widthPx: 4000, heightPx: 4000, minFontSize: 13 });
  assert.equal(bounded.rows, 200);
  assert.ok(bounded.cellHeightPx * bounded.rows <= 4000);
});

test("an exact fit is not rounded a hair past the panel", () => {
  // 80 columns of a 13px font are 624px wide; 24 rows are 390px tall.
  const exact = computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 624, heightPx: 390, minFontSize: 13 });
  assert.equal(exact.fontSize, 13);
  assert.ok(exact.cellWidthPx * 80 <= 624 && exact.cellHeightPx * 24 <= 390);
  const roomy = computeTerminalFitGrid({ cols: 80, rows: 24, widthPx: 1248, heightPx: 780, minFontSize: 13 });
  assert.equal(roomy.fontSize, 26);
});
