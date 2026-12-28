import {
  AlertCircle,
  AlertTriangle,
  Check,
  Copy,
  Info,
  Lightbulb,
  OctagonAlert,
  WrapText,
} from "lucide-react";
import { useEffect, useRef, useState, type ReactNode } from "react";

import { copyText } from "../../clipboard.ts";
import { CloseBtn, FOCUS_RING, cx, useLocale } from "../ui";

// Zero-dep, zero-XSS markdown renderer for briefs, reports, and rich T3 chat:
// headings, GFM tables (pipe-safe), safe images (zoom lightbox), nested & task
// lists, fenced code (header toolbar + diff coloring), GitHub Alerts & recursive
// blockquotes, horizontal rules, paragraphs, inline code (single/double backtick
// + file path chips), **bold**, *italic*, ~~strike~~, and safe links.

type AlertKind = "NOTE" | "TIP" | "IMPORTANT" | "WARNING" | "CAUTION";

interface ListItem {
  text: string;
  checked?: boolean;
  children?: Block[];
}

type Block =
  | { kind: "heading"; level: number; text: string }
  | { kind: "code"; lang: string; text: string }
  | { kind: "table"; headers: string[]; rows: string[][] }
  | { kind: "image"; alt: string; src: string }
  | { kind: "list"; ordered: boolean; items: ListItem[] }
  | { kind: "quote"; blocks: Block[] }
  | { kind: "alert"; alert: AlertKind; blocks: Block[] }
  | { kind: "rule" }
  | { kind: "paragraph"; text: string };

const HEADING = /^(#{1,6})\s+(.*)$/;
const FENCE = /^\s*(```|~~~)\s*([\w.+-]*)\s*$/;
const IMAGE_LINE = /^\s*!\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)\s*$/;
const TABLE_SEP = /^\s*\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)+\|?\s*$/;
const BULLET = /^(\s*)[-*+]\s+(.*)$/;
const NUMBERED = /^(\s*)\d+[.)]\s+(.*)$/;
const TASK_PREFIX = /^\[([ xX])\]\s+(.*)$/;
const QUOTE = /^\s*>\s?(.*)$/;
const ALERT_TAG = /^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]\s*(.*)$/i;
const RULE = /^\s*([-*_])(\s*\1){2,}\s*$/;
const FILE_PATH_CHIP =
  /^(?:[\w.@/-]+\/[\w.-]+|[\w.-]+\.(?:ts|tsx|js|jsx|mjs|cjs|rs|py|sh|md|json|yaml|yml|toml|css|html|sql|go|txt):\d+)(?::\d+)?(?::\d+)?$/;

export function isSafeMediaUrl(url: string): boolean {
  const u = url.trim();
  if (u.startsWith("/api/deliverables/media/")) return true;
  try {
    const parsed = new URL(u);
    if (parsed.protocol === "https:") return true;
    if (parsed.protocol === "http:")
      return parsed.hostname === "localhost" || parsed.hostname === "127.0.0.1";
  } catch {
    /* relative or malformed */
  }
  return false;
}

function isSafeLinkUrl(url: string): boolean {
  const u = url.trim();
  return u.startsWith("https://") || u.startsWith("http://") || u.startsWith("#/");
}

function splitTableRow(line: string): string[] {
  const trimmed = line.trim().replace(/^\|/, "").replace(/(?<!\\)\|$/, "");
  const cells: string[] = [];
  let cur = "";
  let inBacktick = false;
  for (let i = 0; i < trimmed.length; i += 1) {
    const ch = trimmed[i];
    if (ch === "\\" && !inBacktick && trimmed[i + 1] === "|") {
      cur += "|";
      i += 1;
      continue;
    }
    if (ch === "`") {
      inBacktick = !inBacktick;
      cur += ch;
      continue;
    }
    if (ch === "|" && !inBacktick) {
      cells.push(cur.trim());
      cur = "";
      continue;
    }
    cur += ch;
  }
  cells.push(cur.trim());
  return cells;
}

const indentOf = (line: string): number => line.length - line.trimStart().length;

function parseListItemText(raw: string): { text: string; checked?: boolean } {
  const task = TASK_PREFIX.exec(raw);
  if (!task) return { text: raw };
  return { text: task[2], checked: task[1].toLowerCase() === "x" };
}

function parse(source: string, depth = 0): Block[] {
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
      const baseIndent = indentOf(line);
      const items: ListItem[] = [];

      while (index < lines.length) {
        const current = lines[index];
        if (current.trim() === "") break;
        const curIndent = indentOf(current);
        const sameLevelMatch = curIndent <= baseIndent ? pattern.exec(current) : null;
        if (sameLevelMatch && curIndent === baseIndent) {
          items.push(parseListItemText(sameLevelMatch[2]));
          index += 1;
          continue;
        }
        if (curIndent > baseIndent && items.length > 0) {
          if (depth < 6 && (BULLET.test(current) || NUMBERED.test(current))) {
            const subLines: string[] = [];
            const childIndent = curIndent;
            while (index < lines.length) {
              const sub = lines[index];
              if (sub.trim() === "") break;
              if (indentOf(sub) <= baseIndent) break;
              subLines.push(sub.slice(Math.min(childIndent, indentOf(sub))));
              index += 1;
            }
            const parsedChildren = parse(subLines.join("\n"), depth + 1);
            const lastItem = items[items.length - 1];
            lastItem.children = [...(lastItem.children ?? []), ...parsedChildren];
            continue;
          }
          items[items.length - 1].text += ` ${current.trim()}`;
          index += 1;
          continue;
        }
        break;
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
      const alertMatch = body.length > 0 ? ALERT_TAG.exec(body[0].trim()) : null;
      if (alertMatch && depth < 6) {
        const alert = alertMatch[1].toUpperCase() as AlertKind;
        const rest = [alertMatch[2], ...body.slice(1)].filter((l, i) => i > 0 || l.length > 0);
        blocks.push({ kind: "alert", alert, blocks: parse(rest.join("\n"), depth + 1) });
      } else {
        const inner = depth < 6 ? parse(body.join("\n"), depth + 1) : [{ kind: "paragraph" as const, text: body.join("\n") }];
        blocks.push({ kind: "quote", blocks: inner });
      }
      continue;
    }

    const body: string[] = [];
    while (index < lines.length) {
      const current = lines[index];
      const currentImg = IMAGE_LINE.exec(current);
      if (
        current.trim() === "" ||
        FENCE.test(current) ||
        (currentImg !== null && isSafeMediaUrl(currentImg[2])) ||
        HEADING.test(current) ||
        RULE.test(current) ||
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

const INLINE =
  /(``(?:[^`\n]|`(?!`))+``)|(`[^`\n]+`)|(\*\*[^*\n]+\*\*)|(__[^_\n]+__)|(~~[^~\n]+~~)|(\*[^*\n]+\*)|(\[([^\]\n]+)\]\(([^)\s]+)\))/g;

function inline(text: string): ReactNode[] {
  const out: ReactNode[] = [];
  let last = 0;
  let key = 0;
  for (const match of text.matchAll(INLINE)) {
    const start = match.index ?? 0;
    if (start > last) out.push(text.slice(last, start));
    const token = match[0];
    if (match[1] || match[2]) {
      const codeText = match[1] ? token.slice(2, -2).trim() : token.slice(1, -1);
      const isFileChip = FILE_PATH_CHIP.test(codeText);
      out.push(
        <code
          key={key++}
          className={cx(
            "rounded font-mono text-[0.875em]",
            isFileChip
              ? "border border-surface-border bg-inset px-1.5 py-px text-info"
              : "bg-muted px-1 py-px text-foreground",
          )}
        >
          {codeText}
        </code>,
      );
    } else if (match[3] || match[4]) {
      out.push(
        <strong key={key++} className="font-semibold text-foreground">
          {token.slice(2, -2)}
        </strong>,
      );
    } else if (match[5]) {
      out.push(
        <del key={key++} className="text-muted-foreground line-through">
          {token.slice(2, -2)}
        </del>,
      );
    } else if (match[6]) {
      out.push(<em key={key++}>{token.slice(1, -1)}</em>);
    } else if (match[7] && match[8] && match[9] && isSafeLinkUrl(match[9])) {
      const external = match[9].startsWith("http");
      out.push(
        <a
          key={key++}
          href={match[9]}
          target={external ? "_blank" : undefined}
          rel={external ? "noopener noreferrer" : undefined}
          className="text-info underline decoration-info/40 underline-offset-2 hover:decoration-info"
        >
          {match[8]}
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

const ALERT_STYLES: Record<
  AlertKind,
  { border: string; title: string; Icon: typeof Info; labelZh: string; labelEn: string }
> = {
  NOTE: { border: "border-l-info", title: "text-info", Icon: Info, labelZh: "说明", labelEn: "Note" },
  TIP: { border: "border-l-success", title: "text-success", Icon: Lightbulb, labelZh: "提示", labelEn: "Tip" },
  IMPORTANT: { border: "border-l-jev", title: "text-jev", Icon: AlertCircle, labelZh: "重要", labelEn: "Important" },
  WARNING: { border: "border-l-warning", title: "text-warning", Icon: AlertTriangle, labelZh: "注意", labelEn: "Warning" },
  CAUTION: { border: "border-l-destructive", title: "text-destructive", Icon: OctagonAlert, labelZh: "警示", labelEn: "Caution" },
};

function CodeBlock({ lang, text }: { lang: string; text: string }) {
  const { t } = useLocale();
  const [wrapped, setWrapped] = useState(false);
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => () => { if (timerRef.current) clearTimeout(timerRef.current); }, []);

  const normLang = lang.trim().toLowerCase();
  const isDiff = normLang === "diff" || normLang === "patch";
  const onCopy = () => {
    void copyText(text).then((ok) => {
      if (!ok) return;
      setCopied(true);
      if (timerRef.current) clearTimeout(timerRef.current);
      timerRef.current = setTimeout(() => setCopied(false), 1200);
    });
  };

  return (
    <div className="min-w-0 overflow-hidden rounded-md border border-surface-border bg-muted/60">
      <div className="flex items-center justify-between gap-2 border-b border-surface-border bg-inset/80 px-2.5 py-1 text-micro text-muted-foreground">
        <span className="truncate font-mono text-[11px]">{lang.trim() || "text"}</span>
        <div className="flex shrink-0 items-center gap-1">
          <button
            type="button"
            aria-pressed={wrapped}
            onClick={() => setWrapped((v) => !v)}
            title={wrapped ? t("取消自动换行", "Disable line wrap") : t("切换自动换行", "Toggle line wrap")}
            className={cx(
              "inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-micro transition-colors hover:bg-surface-hover hover:text-foreground",
              wrapped && "bg-surface text-foreground shadow-hairline",
              FOCUS_RING,
            )}
          >
            <WrapText size={11} aria-hidden="true" />
            <span className="hidden sm:inline">{t("换行", "Wrap")}</span>
          </button>
          <button
            type="button"
            onClick={onCopy}
            title={t("复制代码", "Copy code")}
            className={cx(
              "inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-micro transition-colors hover:bg-surface-hover hover:text-foreground",
              copied && "text-success",
              FOCUS_RING,
            )}
          >
            {copied ? <Check size={11} aria-hidden="true" /> : <Copy size={11} aria-hidden="true" />}
            <span>{copied ? t("已复制", "Copied") : t("复制", "Copy")}</span>
          </button>
        </div>
      </div>
      <pre
        className={cx(
          "overflow-x-auto px-3 py-2 font-mono text-micro leading-relaxed text-foreground",
          wrapped ? "whitespace-pre-wrap break-words" : "whitespace-pre",
        )}
      >
        {isDiff ? (
          <code>
            {text.split("\n").map((line, i) => {
              const cls = line.startsWith("@@")
                ? "text-info"
                : line.startsWith("+++") || line.startsWith("---") || line.startsWith("diff --git")
                  ? "font-medium text-muted-foreground"
                  : line.startsWith("+")
                    ? "bg-ok-tint/30 text-success"
                    : line.startsWith("-")
                      ? "bg-fail-tint/30 text-destructive"
                      : undefined;
              return (
                <span key={i} className={cx("block px-1", cls)}>
                  {line || " "}
                </span>
              );
            })}
          </code>
        ) : (
          <code>{text}</code>
        )}
      </pre>
    </div>
  );
}

function MarkdownBlocks({
  blocks,
  wide,
  onZoom,
}: {
  blocks: Block[];
  wide: boolean;
  onZoom: (img: { src: string; alt: string }) => void;
}) {
  const { t } = useLocale();
  const proseMax = wide ? undefined : "max-w-[65ch]";
  return (
    <>
      {blocks.map((block, index) => {
        switch (block.kind) {
          case "heading":
            return (
              <div
                key={index}
                role="heading"
                aria-level={block.level}
                className={cx(
                  proseMax,
                  "text-balance text-foreground",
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
                    proseMax,
                    "prose-poetry rounded-md border border-surface-border/70 bg-inset/60 px-4 py-3 text-body-lg text-foreground",
                    vertical && "prose-poetry-vertical max-h-72 overflow-x-auto",
                  )}
                >
                  {renderPoetryLines(block.text)}
                </div>
              );
            }
            return <CodeBlock key={index} lang={block.lang} text={block.text} />;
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
                  onClick={() => onZoom({ src: block.src, alt: block.alt })}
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
            const hasTasks = block.items.some((it) => it.checked !== undefined);
            const ListTag = block.ordered ? "ol" : "ul";
            return (
              <ListTag
                key={index}
                className={cx(
                  proseMax,
                  "space-y-1",
                  hasTasks
                    ? "list-none pl-1"
                    : cx("pl-5 marker:text-faint-foreground", block.ordered ? "list-decimal" : "list-disc"),
                )}
              >
                {block.items.map((item, itemIndex) => (
                  <li key={itemIndex} className="space-y-1">
                    {item.checked !== undefined ? (
                      <div className="flex items-start gap-2">
                        <span
                          aria-label={item.checked ? t("已完成", "Completed") : t("未完成", "Incomplete")}
                          className={cx(
                            "mt-0.5 inline-flex size-4 shrink-0 items-center justify-center rounded-[4px] border text-[10px]",
                            item.checked
                              ? "border-success/60 bg-ok-tint text-success"
                              : "border-border-strong bg-surface text-transparent",
                          )}
                        >
                          <Check size={10} strokeWidth={2.5} aria-hidden="true" />
                        </span>
                        <span className={cx("min-w-0 flex-1", item.checked && "text-muted-foreground line-through")}>
                          {inline(item.text)}
                        </span>
                      </div>
                    ) : (
                      <span>{inline(item.text)}</span>
                    )}
                    {item.children && item.children.length > 0 && (
                      <div className="mt-1 space-y-1">
                        <MarkdownBlocks blocks={item.children} wide={wide} onZoom={onZoom} />
                      </div>
                    )}
                  </li>
                ))}
              </ListTag>
            );
          }
          case "alert": {
            const spec = ALERT_STYLES[block.alert];
            const Icon = spec.Icon;
            return (
              <aside
                key={index}
                data-md-alert={block.alert}
                className={cx(
                  proseMax,
                  "space-y-1.5 rounded-md border border-surface-border border-l-4 bg-inset/60 px-3 py-2",
                  spec.border,
                )}
              >
                <div className={cx("flex items-center gap-1.5 text-caption font-semibold", spec.title)}>
                  <Icon size={13} aria-hidden="true" />
                  <span>{t(spec.labelZh, spec.labelEn)}</span>
                </div>
                {block.blocks.length > 0 && (
                  <div className="space-y-1.5 text-foreground">
                    <MarkdownBlocks blocks={block.blocks} wide={wide} onZoom={onZoom} />
                  </div>
                )}
              </aside>
            );
          }
          case "quote":
            return (
              <blockquote
                key={index}
                className={cx(
                  proseMax,
                  "space-y-1.5 border-l-2 border-border-strong pl-3 font-serif leading-[1.72] cjk:leading-[1.85] text-muted-foreground",
                )}
              >
                <MarkdownBlocks blocks={block.blocks} wide={wide} onZoom={onZoom} />
              </blockquote>
            );
          case "rule":
            return <hr key={index} className="border-surface-border" />;
          case "paragraph":
            return (
              <p key={index} className={cx(proseMax, "whitespace-pre-wrap")}>
                {inline(block.text)}
              </p>
            );
        }
      })}
    </>
  );
}

export function Markdown({
  source,
  className,
  wide = false,
}: {
  source: string | null | undefined;
  className?: string;
  wide?: boolean;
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
      <MarkdownBlocks blocks={blocks} wide={wide} onZoom={setZoom} />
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
