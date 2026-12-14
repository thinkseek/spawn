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

const URL_PATTERN = /https?:\/\/[^\s<>"'`\u2018-\u201f\u2026\u3000-\u303f\uff00-\uffef]+/g;
const TRAILING_PUNCTUATION = /[.,;:!?]$/;
const CLOSER_TO_OPENER: Readonly<Record<string, string>> = { ")": "(", "]": "[", "}": "{" };

function trimUrl(raw: string): string {
  let url = raw;
  for (;;) {
    const last = url.slice(-1);
    const opener = CLOSER_TO_OPENER[last];
    const unbalanced = opener !== undefined && url.split(last).length > url.split(opener).length;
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

export function createTerminalLinkProvider(
  readRow: (y: number) => TerminalLinkRow | undefined,
  open: (url: string) => void = (url) => void window.open(url, "_blank", "noopener,noreferrer"),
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
