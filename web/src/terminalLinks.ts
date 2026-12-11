// Cmd/Ctrl+click http(s) links in the xterm scrollback. A logical line is
// stitched back together across `isWrapped` rows, strict `http(s)://` URLs
// are matched (prose punctuation and unbalanced closers trimmed), and each
// match maps back to a 1-based inclusive xterm buffer range. Plain clicks
// never open anything, so drag-selection and focus clicks stay intact.
// Pure module (no DOM, no xterm import): runs under `node --test`.

/** One buffer row: `cells[i]` is the text of column i+1 ("" for the trailing
 * half of a wide character, " " for an empty cell). */
export interface TerminalLinkRow {
  readonly cells: readonly string[];
  readonly isWrapped: boolean;
}

interface BufferPoint {
  readonly x: number;
  readonly y: number;
}

interface TerminalLinkSpan {
  readonly text: string;
  readonly range: { readonly start: BufferPoint; readonly end: BufferPoint };
}

interface TerminalLink extends TerminalLinkSpan {
  activate(event: { readonly metaKey: boolean; readonly ctrlKey: boolean }): void;
}

// Stops at whitespace, ASCII quotes/angle brackets, curly quotes, ellipsis,
// CJK punctuation and fullwidth forms (，。：「」（）…).
const URL_PATTERN = /https?:\/\/[^\s<>"'`\u2018-\u201f\u2026\u3000-\u303f\uff00-\uffef]+/g;
const TRAILING_PUNCTUATION = /[.,;:!?]$/;
const CLOSER_TO_OPENER: Readonly<Record<string, string>> = { ")": "(", "]": "[", "}": "{" };

function count(text: string, char: string): number {
  return text.split(char).length - 1;
}

function trimUrl(raw: string): string {
  let url = raw;
  for (;;) {
    const last = url.slice(-1);
    const opener = CLOSER_TO_OPENER[last];
    const unbalanced = opener !== undefined && count(url, last) > count(url, opener);
    if (!unbalanced && !TRAILING_PUNCTUATION.test(last)) return url;
    url = url.slice(0, -1);
  }
}

function isHttpUrl(text: string): boolean {
  try {
    const url = new URL(text);
    return (url.protocol === "http:" || url.protocol === "https:") && url.hostname !== "";
  } catch {
    return false;
  }
}

/** URLs in one logical line whose first row sits at 0-based buffer row `firstY`. */
export function findTerminalLinks(rows: readonly TerminalLinkRow[], firstY: number): TerminalLinkSpan[] {
  let text = "";
  const points: BufferPoint[] = [];
  rows.forEach((row, dy) =>
    row.cells.forEach((chars, x) => {
      text += chars;
      for (let i = 0; i < chars.length; i += 1) points.push({ x: x + 1, y: firstY + dy + 1 });
    }),
  );
  const links: TerminalLinkSpan[] = [];
  for (const match of text.matchAll(URL_PATTERN)) {
    const url = trimUrl(match[0]);
    if (!isHttpUrl(url)) continue;
    const start = points[match.index];
    const end = points[match.index + url.length - 1];
    if (start && end) links.push({ text: url, range: { start, end } });
  }
  return links;
}

function openInNewTab(url: string): void {
  window.open(url, "_blank", "noopener,noreferrer");
}

/** xterm `ILinkProvider` over a row reader (0-based `y`, undefined past the end). */
export function createTerminalLinkProvider(
  readRow: (y: number) => TerminalLinkRow | undefined,
  open: (url: string) => void = openInNewTab,
): { provideLinks(line: number, callback: (links: TerminalLink[] | undefined) => void): void } {
  return {
    provideLinks(line, callback) {
      let first = line - 1;
      while (first > 0 && readRow(first)?.isWrapped) first -= 1;
      const rows: TerminalLinkRow[] = [];
      for (let y = first; ; y += 1) {
        const row = readRow(y);
        if (!row || (y > first && !row.isWrapped)) break;
        rows.push(row);
      }
      const links = findTerminalLinks(rows, first).map((span) => ({
        ...span,
        activate: (event: { readonly metaKey: boolean; readonly ctrlKey: boolean }) => {
          if (event.metaKey || event.ctrlKey) open(span.text);
        },
      }));
      callback(links.length > 0 ? links : undefined);
    },
  };
}
