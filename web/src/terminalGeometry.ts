export const ATTACH_RESIZE_COLS_MIN = 2;
export const ATTACH_RESIZE_COLS_MAX = 500;
export const ATTACH_RESIZE_ROWS_MIN = 2;
export const ATTACH_RESIZE_ROWS_MAX = 200;

export const clampAttachGrid = (cols: number, rows: number): { cols: number; rows: number } => ({
  cols: Math.min(ATTACH_RESIZE_COLS_MAX, Math.max(ATTACH_RESIZE_COLS_MIN, Math.round(cols))),
  rows: Math.min(ATTACH_RESIZE_ROWS_MAX, Math.max(ATTACH_RESIZE_ROWS_MIN, Math.round(rows))),
});

export function terminalMachine(address: string): string | null {
  const trimmed = address.trim();
  if (!trimmed) return null;
  const slash = trimmed.indexOf("/");
  if (slash > 0) return trimmed.slice(0, slash);
  const colon = trimmed.indexOf(":");
  return colon > 0 ? trimmed.slice(0, colon) : null;
}
