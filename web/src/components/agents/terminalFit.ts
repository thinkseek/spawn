// Pure helpers for fitting a pinned terminal into its viewport.
//
// The interactive viewport sizes the bridge client (and through it the PTY)
// to the panel, and a terminal that follows its client simply reflows. A
// terminal multiplexer may keep its window smaller than this client: it
// sizes a session's window from its attached clients (keeping it at the
// smallest one) or holds it at a fixed size. The client is then larger than
// the window, and the multiplexer paints the surplus with its fill
// character, around a border.
//
// The polled snapshot reports the pane's size. When everything around that
// pane rectangle in the live buffer is one uniform fill, the terminal is
// pinned at the pane's size: the bridge client is resized to exactly the
// window plus its status lines, so nothing is left over, and the font is
// scaled so that grid fills the panel.
//
// This module imports neither React nor the DOM nor @xterm/xterm, so it runs
// under `node --test`.

import { ATTACH_RESIZE_COLS_MIN, ATTACH_RESIZE_ROWS_MIN, clampAttachGrid } from "../../terminalGeometry.ts";

/** A cell's text as the terminal buffer reports it; blank cells are `""`. */
export type TerminalCellReader = (x: number, y: number) => string;

export interface TerminalFitProbe {
  /** Grid of the live terminal whose buffer `readCell` reads. */
  cols: number;
  rows: number;
  /** The polled snapshot's pane size for the same terminal. */
  paneCols: number;
  paneRows: number;
  readCell: TerminalCellReader;
}

/** A terminal pinned at a smaller window. */
export interface TerminalFitWindow {
  /** Columns of the window (and of the bridge client). */
  cols: number;
  /** Rows of the bridge client: the window's rows plus its status lines. */
  rows: number;
  /** Rows of the pane the fit was derived from. */
  paneRows: number;
  /** Status lines the multiplexer keeps below the window. */
  statusRows: number;
}

/** Most status lines a multiplexer is allowed to keep below a window. */
const MAX_STATUS_ROWS = 5;

function isGrid(value: number, min: number): boolean {
  return Number.isInteger(value) && value >= min;
}

/** Whether every cell of one row is the given character. */
function rowIsFill(row: number, cols: number, fill: string, readCell: TerminalCellReader): boolean {
  for (let x = 0; x < cols; x += 1) {
    if (readCell(x, row) !== fill) return false;
  }
  return true;
}

/**
 * Decide whether the live terminal shows a window of exactly the snapshot
 * pane's size, pinned smaller than the client.
 *
 * The window is the rectangle `[0, paneCols) × [0, paneRows)`. The
 * multiplexer draws a border on the column and the row right outside it, and
 * its fill character everywhere else; a neighbouring pane would put its own
 * text there. So the
 * pane is the whole window when the border column and row are each uniform,
 * and the remaining cells outside them are one uniform non-blank character.
 * The status lines are the rows at the bottom that are not fill.
 *
 * Returns `null` when the pane already fills the client, when anything
 * outside the pane rectangle is not that pattern, or when the status lines
 * cannot be separated from the fill, or when the window has no status line
 * under it. A client one row taller than the window keeps that row as its
 * status line.
 */
export function probePinnedTerminal(probe: TerminalFitProbe): TerminalFitWindow | null {
  const { cols, rows, paneCols, paneRows, readCell } = probe;
  if (
    !isGrid(cols, ATTACH_RESIZE_COLS_MIN) ||
    !isGrid(rows, ATTACH_RESIZE_ROWS_MIN) ||
    !isGrid(paneCols, ATTACH_RESIZE_COLS_MIN) ||
    !isGrid(paneRows, ATTACH_RESIZE_ROWS_MIN)
  ) {
    return null;
  }
  const wider = cols - paneCols;
  const taller = rows - paneRows;
  // The client must leave room for the border and at least one fill cell.
  if (wider < 2 && taller < 2) return null;
  if (paneRows > rows || paneCols > cols) return null;

  // The border column right of the window, over the window's rows.
  if (wider >= 1) {
    const edge = readCell(paneCols, 0);
    if (edge === "" || edge === " ") return null;
    for (let y = 1; y < paneRows; y += 1) {
      if (readCell(paneCols, y) !== edge) return null;
    }
  }
  // The border row below the window, under the window's columns.
  const hasBorderRow = taller >= 2;
  if (hasBorderRow) {
    const edge = readCell(0, paneRows);
    if (edge === "" || edge === " ") return null;
    for (let x = 1; x < paneCols; x += 1) {
      if (readCell(x, paneRows) !== edge) return null;
    }
  }

  // The fill: right of the border column and below the border row.
  const fill = wider >= 2 ? readCell(paneCols + 1, 0) : readCell(0, paneRows + 1);
  if (fill === "" || fill === " ") return null;
  if (wider >= 2) {
    for (let y = 0; y < paneRows; y += 1) {
      for (let x = paneCols + 1; x < cols; x += 1) {
        if (readCell(x, y) !== fill) return null;
      }
    }
  }
  const below = paneRows + (hasBorderRow ? 1 : 0);
  if (below > rows) return null;
  // A client only one row taller than the window has that row as its status.
  let statusRows = taller === 1 ? 1 : 0;
  while (statusRows < MAX_STATUS_ROWS && rows - statusRows - 1 >= below) {
    if (rowIsFill(rows - statusRows - 1, cols, fill, readCell)) break;
    statusRows += 1;
  }
  for (let y = below; y < rows - statusRows; y += 1) {
    if (!rowIsFill(y, cols, fill, readCell)) return null;
  }
  // Without a status line below the window there is nothing to tell this
  // margin from a screen of one repeated character, and a status line made
  // of the fill character would be counted as fill, leaving the client
  // shorter than the window needs.
  if (statusRows === 0) return null;
  if (statusRows >= MAX_STATUS_ROWS && rows - statusRows - 1 >= below) {
    if (!rowIsFill(rows - statusRows - 1, cols, fill, readCell)) return null;
  }

  return {
    cols: paneCols,
    rows: paneRows + statusRows,
    paneRows,
    statusRows,
  };
}

export interface TerminalFitGridInput {
  /** Columns of the pinned terminal (window plus status lines' width). */
  cols: number;
  /** Rows of the pinned terminal (window plus status lines). */
  rows: number;
  /** Host content box width in CSS pixels. */
  widthPx: number;
  /** Host content box height in CSS pixels. */
  heightPx: number;
  /** Measured monospace cell advance as a fraction of font size. */
  charAdvanceRatio?: number;
  /** xterm line-height multiplier (must match the Terminal option). */
  lineHeight?: number;
  /** Smallest font size the interactive surface uses (px). */
  minFontSize: number;
  /** Largest font size the pinned terminal is scaled to (px). */
  maxFontSize?: number;
}

export interface TerminalFitGrid {
  cols: number;
  rows: number;
  fontSize: number;
  cellWidthPx: number;
  cellHeightPx: number;
}

/** Largest font a pinned terminal is scaled to. */
export const FIT_FONT_MAX_PX = 32;
const FIT_FONT_STEP_PX = 0.5;

/**
 * Scale a pinned terminal so it fills as much of the host as it can without
 * overflowing: the largest font, in half-pixel steps from `minFontSize` up
 * to `maxFontSize`, at which every column fits the width and every row fits
 * the height. Below `minFontSize` the grid is kept at that size and the
 * host scrolls instead.
 */
export function computeTerminalFitGrid(input: TerminalFitGridInput): TerminalFitGrid {
  const ratio =
    typeof input.charAdvanceRatio === "number" &&
    Number.isFinite(input.charAdvanceRatio) &&
    input.charAdvanceRatio > 0
      ? input.charAdvanceRatio
      : 0.6;
  const lineHeight =
    typeof input.lineHeight === "number" && Number.isFinite(input.lineHeight) && input.lineHeight > 0
      ? input.lineHeight
      : 1.25;
  const maxFontSize =
    typeof input.maxFontSize === "number" &&
    Number.isFinite(input.maxFontSize) &&
    input.maxFontSize >= input.minFontSize
      ? input.maxFontSize
      : FIT_FONT_MAX_PX;
  const width = Math.max(0, Number.isFinite(input.widthPx) ? input.widthPx : 0);
  const height = Math.max(0, Number.isFinite(input.heightPx) ? input.heightPx : 0);
  const clamped = clampAttachGrid(input.cols, input.rows);
  const fits = (size: number): boolean =>
    clamped.cols * size * ratio <= width && clamped.rows * size * lineHeight <= height;

  let fontSize = input.minFontSize;
  if (fits(fontSize)) {
    const largest = Math.min(maxFontSize, width / (clamped.cols * ratio), height / (clamped.rows * lineHeight));
    let candidate = Math.floor(largest / FIT_FONT_STEP_PX) * FIT_FONT_STEP_PX;
    // Round-off at an exact fit can leave the last step a hair too large.
    while (candidate > fontSize && !fits(candidate)) candidate -= FIT_FONT_STEP_PX;
    fontSize = Math.max(fontSize, candidate);
  }
  return {
    cols: clamped.cols,
    rows: clamped.rows,
    fontSize,
    cellWidthPx: fontSize * ratio,
    cellHeightPx: fontSize * lineHeight,
  };
}
