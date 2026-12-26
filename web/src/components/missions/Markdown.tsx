import { useEffect, useRef, useState, type ReactNode } from "react";

import { CloseBtn, FOCUS_RING, cx, useLocale } from "../ui";

// A markdown renderer for task briefs and reports: headings, GFM tables,
// safe images (with click-to-zoom lightbox), lists, fenced code, blockquotes,
// horizontal rules, paragraphs, inline `code`, **bold**, *italic* and safe links.
// Everything becomes React elements; no raw HTML is ever injected.

type Block =
  | { kind: "heading"; level: number; text: string }
  | { kind: "code"; lang: string; text: string }
  | { kind: "table"; headers: string[]; rows: string[][] }
  | { kind: "image"; alt: string; src: string }
  | { kind: "list"; ordered: boolean; items: string[] }
  | { kind: "quote"; text: string }
  | { kind: "rule" }
  | { kind: "paragraph"; text: string };

const HEADING = /^(#{1,6})\s+(.*)$/;
const FENCE = /^\s*(```|~~~)\s*([\w+-]*)\s*$/;
const IMAGE_LINE = /^\s*!\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)\s*$/;
const TABLE_SEP = /^\s*\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)+\|?\s*$/;
const BULLET = /^\s*[-*+]\s+(.*)$/;
const NUMBERED = /^\s*\d+[.)]\s+(.*)$/;
const QUOTE = /^\s*>\s?(.*)$/;
const RULE = /^\s*([-*_])(\s*\1){2,}\s*$/;

function isSafeMediaUrl(url: string): boolean {
  const u = url.trim();
  return (
    u.startsWith("/api/deliverables/media/") ||
    u.startsWith("https://") ||
    u.startsWith("http://localhost") ||
    u.startsWith("http://127.0.0.1")
  );
}

function isSafeLinkUrl(url: string): boolean {
  const u = url.trim();
  return u.startsWith("https://") || u.startsWith("http://") || u.startsWith("#/");
}

function splitTableRow(line: string): string[] {
  const trimmed = line.trim().replace(/^\|/, "").replace(/\|$/, "");
  return trimmed.split("|").map((cell) => cell.trim());
}

function parse(source: string): Block[] {
  const lines = source.replace(/\r\n?/g, "\n").split("\n");
  const blocks: Block[] = [];
  let index = 0;

  while (index < lines.length) {
    const line = lines[index];

    if (line.trim() === "") {
      index += 1;
      continue;
    }

    const fence = FENCE.exec(line);
    if (fence) {
      const marker = fence[1];
      const body: string[] = [];
      index += 1;
      while (index < lines.length && !lines[index].trim().startsWith(marker)) {
        body.push(lines[index]);
        index += 1;
      }
      index += 1;
      blocks.push({ kind: "code", lang: fence[2], text: body.join("\n") });
      continue;
    }

    const img = IMAGE_LINE.exec(line);
    if (img && isSafeMediaUrl(img[2])) {
      blocks.push({ kind: "image", alt: img[1].trim(), src: img[2].trim() });
      index += 1;
      continue;
    }

    if (line.includes("|") && index + 1 < lines.length && TABLE_SEP.test(lines[index + 1])) {
      const headers = splitTableRow(line);
      const rows: string[][] = [];
      index += 2;
      while (index < lines.length && lines[index].includes("|") && lines[index].trim() !== "") {
        rows.push(splitTableRow(lines[index]));
        index += 1;
      }
      blocks.push({ kind: "table", headers, rows });
      continue;
    }

    const heading = HEADING.exec(line);
    if (heading) {
      blocks.push({
        kind: "heading",
        level: heading[1].length,
        text: heading[2].replace(/\s+#+\s*$/, ""),
      });
      index += 1;
      continue;
    }

    if (RULE.test(line)) {
      blocks.push({ kind: "rule" });
      index += 1;
      continue;
    }

    if (BULLET.test(line) || NUMBERED.test(line)) {
      const ordered = !BULLET.test(line);
      const pattern = ordered ? NUMBERED : BULLET;
      const items: string[] = [];
      while (index < lines.length) {
        const current = lines[index];
        const item = pattern.exec(current);
        if (item) {
          items.push(item[1]);
        } else if (current.trim() !== "" && /^\s{2,}/.test(current) && items.length > 0) {
          items[items.length - 1] += ` ${current.trim()}`;
        } else {
          break;
        }
        index += 1;
      }
      blocks.push({ kind: "list", ordered, items });
      continue;
    }

    if (QUOTE.test(line)) {
      const body: string[] = [];
      while (index < lines.length) {
        const quoted = QUOTE.exec(lines[index]);
        if (!quoted) break;
        body.push(quoted[1]);
        index += 1;
      }
      blocks.push({ kind: "quote", text: body.join(" ") });
      continue;
    }

    const body: string[] = [];
    while (index < lines.length) {
      const current = lines[index];
      if (
        current.trim() === "" ||
        FENCE.test(current) ||
        IMAGE_LINE.test(current) ||
        HEADING.test(current) ||
        BULLET.test(current) ||
        NUMBERED.test(current) ||
        QUOTE.test(current) ||
        (current.includes("|") && index + 1 < lines.length && TABLE_SEP.test(lines[index + 1]))
      ) {
        break;
      }
      body.push(current);
      index += 1;
    }
    blocks.push({ kind: "paragraph", text: body.join("\n") });
  }

  return blocks;
}

const INLINE = /(`[^`\n]+`)|(\*\*[^*\n]+\*\*)|(__[^_\n]+__)|(\*[^*\n]+\*)|(\[([^\]\n]+)\]\(([^)\s]+)\))/g;

function inline(text: string): ReactNode[] {
  const out: ReactNode[] = [];
  let last = 0;
  let key = 0;
  for (const match of text.matchAll(INLINE)) {
    const start = match.index ?? 0;
    if (start > last) out.push(text.slice(last, start));
    const token = match[0];
    if (match[1]) {
      out.push(
        <code
          key={key++}
          className="rounded bg-muted px-1 py-px font-mono text-[0.875em] text-foreground"
        >
          {token.slice(1, -1)}
        </code>,
      );
    } else if (match[2] || match[3]) {
      out.push(
        <strong key={key++} className="font-semibold text-foreground">
          {token.slice(2, -2)}
        </strong>,
      );
    } else if (match[4]) {
      out.push(<em key={key++}>{token.slice(1, -1)}</em>);
    } else if (match[5] && match[6] && match[7] && isSafeLinkUrl(match[7])) {
      const external = match[7].startsWith("http");
      out.push(
        <a
          key={key++}
          href={match[7]}
          target={external ? "_blank" : undefined}
          rel={external ? "noopener noreferrer" : undefined}
          className="text-info underline decoration-info/40 underline-offset-2 hover:decoration-info"
        >
          {match[6]}
        </a>,
      );
    } else {
      out.push(token);
    }
    last = start + token.length;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}

const POETRY_LANGS = new Set(["poetry", "poem", "verse", "poetry-vertical"]);

function renderPoetryLines(text: string): ReactNode[] {
  const lines = text.split("\n").filter((l) => l.trim().length > 0);
  return lines.map((line, lineIdx) => {
    const parts = line.split(/([，。！？；、])/);
    return (
      <span key={lineIdx} className="block">
        {parts.map((part, i) =>
          /^[，。！？；、]$/.test(part) ? (
            <span key={i} className="opacity-45">
              {part}
            </span>
          ) : (
            part
          ),
        )}
      </span>
    );
  });
}

const HEADING_CLASS: Record<number, string> = {
  1: "mt-5 mb-1.5 first:mt-0 text-title-sm font-semibold",
  2: "mt-4 mb-1 first:mt-0 text-body font-semibold",
  3: "mt-3 mb-1 first:mt-0 text-label font-semibold",
};

export function Markdown({
  source,
  className,
}: {
  source: string | null | undefined;
  className?: string;
}) {
  const { t } = useLocale();
  const [zoom, setZoom] = useState<{ src: string; alt: string } | null>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!zoom) return;
    const prev = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    dialogRef.current?.focus({ preventScroll: true });
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setZoom(null);
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      prev?.focus?.({ preventScroll: true });
    };
  }, [zoom]);
  if (!source) return null;
  const blocks = parse(source);
  return (
    <div
      className={cx(
        "min-w-0 space-y-2.5 break-words text-label leading-[1.6] cjk:leading-[1.72] text-foreground",
        className,
      )}
    >
      {blocks.map((block, index) => {
        switch (block.kind) {
          case "heading":
            return (
              <div
                key={index}
                role="heading"
                aria-level={block.level}
                className={cx(
                  "max-w-[65ch] text-balance text-foreground",
                  HEADING_CLASS[block.level] ?? "mt-2.5 mb-1 first:mt-0 text-caption font-semibold",
                )}
              >
                {inline(block.text)}
              </div>
            );
          case "code": {
            const lang = block.lang.trim().toLowerCase();
            if (POETRY_LANGS.has(lang)) {
              const vertical = lang === "poetry-vertical";
              return (
                <div
                  key={index}
                  className={cx(
                    "prose-poetry max-w-[65ch] rounded-md border border-surface-border/70 bg-inset/60 px-4 py-3 text-body-lg text-foreground",
                    vertical && "prose-poetry-vertical max-h-72 overflow-x-auto",
                  )}
                >
                  {renderPoetryLines(block.text)}
                </div>
              );
            }
            return (
              <pre
                key={index}
                className="overflow-x-auto rounded-md border border-surface-border bg-muted/60 px-3 py-2 font-mono text-micro leading-relaxed text-foreground"
              >
                <code>{block.text}</code>
              </pre>
            );
          }
          case "table":
            return (
              <div key={index} className="overflow-x-auto rounded-md border border-surface-border">
                <table className="w-full border-collapse text-left text-micro">
                  <thead>
                    <tr className="border-b border-surface-border bg-inset text-muted-foreground">
                      {block.headers.map((h, i) => (
                        <th key={i} className="px-2.5 py-1.5 font-semibold">
                          {inline(h)}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-surface-border">
                    {block.rows.map((row, ri) => (
                      <tr key={ri} className="hover:bg-surface-hover/50">
                        {row.map((cell, ci) => (
                          <td key={ci} className="tnum px-2.5 py-1.5 text-foreground">
                            {inline(cell)}
                          </td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            );
          case "image":
            return (
              <figure
                key={index}
                className="overflow-hidden rounded-card border border-surface-border bg-inset"
              >
                <button
                  type="button"
                  onClick={() => setZoom({ src: block.src, alt: block.alt })}
                  className={cx("block w-full cursor-zoom-in rounded-card text-left", FOCUS_RING)}
                >
                  <img
                    src={block.src}
                    alt={block.alt || "deliverable"}
                    loading="lazy"
                    className="max-h-72 w-full bg-surface object-contain"
                  />
                </button>
                {block.alt && (
                  <figcaption className="border-t border-surface-border px-2.5 py-1 text-micro text-muted-foreground">
                    {block.alt}
                  </figcaption>
                )}
              </figure>
            );
          case "list": {
            const ListTag = block.ordered ? "ol" : "ul";
            return (
              <ListTag
                key={index}
                className={cx(
                  "max-w-[65ch] space-y-1 pl-5",
                  block.ordered ? "list-decimal" : "list-disc",
                  "marker:text-faint-foreground",
                )}
              >
                {block.items.map((item, itemIndex) => (
                  <li key={itemIndex}>{inline(item)}</li>
                ))}
              </ListTag>
            );
          }
          case "quote":
            return (
              <blockquote
                key={index}
                className="max-w-[65ch] border-l-2 border-border-strong pl-3 font-serif leading-[1.72] cjk:leading-[1.85] text-muted-foreground"
              >
                {inline(block.text)}
              </blockquote>
            );
          case "rule":
            return <hr key={index} className="border-surface-border" />;
          case "paragraph":
            return (
              <p key={index} className="max-w-[65ch] whitespace-pre-wrap">
                {inline(block.text)}
              </p>
            );
        }
      })}
      {zoom && (
        <div
          ref={dialogRef}
          tabIndex={-1}
          role="dialog"
          aria-modal="true"
          aria-label={zoom.alt || t("图片预览", "Image preview")}
          onClick={() => setZoom(null)}
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-6 backdrop-blur-sm focus:outline-none"
        >
          <div onClick={(e) => e.stopPropagation()} className="relative max-h-[90vh] max-w-[92vw]">
            <CloseBtn
              onClick={() => setZoom(null)}
              label={t("关闭预览", "Close preview")}
              className="absolute right-2 top-2 z-10 bg-surface/90 shadow-hairline"
            />
            <img
              src={zoom.src}
              alt={zoom.alt || "deliverable"}
              className="max-h-[88vh] max-w-[92vw] rounded-card border border-surface-border bg-surface object-contain shadow-card"
            />
          </div>
        </div>
      )}
    </div>
  );
}
