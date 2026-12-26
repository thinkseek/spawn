import { ChevronDown, ChevronRight, Code2, MessageSquareText, Search } from "lucide-react";
import { useMemo, useState } from "react";

import { parseRawTranscript, type TranscriptItem, type TranscriptRole } from "../rawTranscript";
import { Markdown } from "./missions/Markdown";
import { FIELD_INPUT, FOCUS_RING, ToneChip, cx, useLocale, type Tone } from "./ui";

const ROLE_TONE: Record<TranscriptRole, Tone> = {
  user: "info",
  assistant: "ok",
  thinking: "idle",
  tool: "warn",
  system: "idle",
};

const ROLE_LABEL: Record<TranscriptRole, readonly [string, string]> = {
  user: ["用户", "User"],
  assistant: ["助手", "Assistant"],
  thinking: ["思考", "Thinking"],
  tool: ["工具", "Tool"],
  system: ["系统", "System"],
};

function TurnCard({ item }: { item: TranscriptItem }) {
  const { t } = useLocale();
  const collapsible = item.role === "thinking" || item.role === "tool" || item.text.length > 1800;
  const [open, setOpen] = useState(!collapsible);
  return (
    <article className="rounded-control border border-surface-border bg-surface p-3 shadow-hairline">
      <div className="flex items-center gap-2">
        <ToneChip tone={ROLE_TONE[item.role]}>{item.title}</ToneChip>
        {item.timestamp && <span className="tnum font-mono text-micro text-faint-foreground">{item.timestamp}</span>}
        {collapsible && (
          <button
            type="button"
            aria-expanded={open}
            onClick={() => setOpen((v) => !v)}
            className={cx("ml-auto inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:min-h-10", FOCUS_RING)}
          >
            {open ? <ChevronDown size={12} aria-hidden="true" /> : <ChevronRight size={12} aria-hidden="true" />}
            <span>{open ? t("收起", "Collapse") : t(`展开 (${item.text.length} 字符)`, `Expand (${item.text.length} chars)`)}</span>
          </button>
        )}
      </div>
      {item.imageDataUrl && (
        <img
          src={item.imageDataUrl}
          alt={item.title}
          className="mt-2 max-h-96 rounded-control border border-surface-border object-contain"
        />
      )}
      {open && item.text && (
        item.role === "assistant" || item.role === "user" ? (
          <Markdown source={item.text} wide className="mt-2" />
        ) : (
          <pre className="mt-2 whitespace-pre-wrap break-words font-mono text-micro leading-relaxed text-foreground">
            {item.text}
          </pre>
        )
      )}
    </article>
  );
}

export function RawTranscriptPane(p: { text: string; truncated: boolean }) {
  const { t } = useLocale();
  const parsed = useMemo(() => parseRawTranscript(p.text), [p.text]);
  const [mode, setMode] = useState<"turns" | "raw">(parsed.items.length > 0 ? "turns" : "raw");
  const [needle, setNeedle] = useState("");
  const [roleFilter, setRoleFilter] = useState<TranscriptRole | "all">("all");
  const [visible, setVisible] = useState(120);

  const effectiveMode = parsed.items.length === 0 ? "raw" : mode;
  const filtered = useMemo(() => {
    const q = needle.trim().toLowerCase();
    return parsed.items.filter((it) => {
      if (roleFilter !== "all" && it.role !== roleFilter) return false;
      return !q || it.text.toLowerCase().includes(q) || it.title.toLowerCase().includes(q);
    });
  }, [parsed.items, needle, roleFilter]);

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center gap-2">
        <div className="inline-flex rounded-control border border-surface-border bg-inset p-0.5 text-micro">
          <button
            type="button"
            disabled={parsed.items.length === 0}
            aria-pressed={effectiveMode === "turns"}
            onClick={() => setMode("turns")}
            className={cx(
              "inline-flex items-center gap-1 rounded-chip px-2 py-1 font-medium pointer-coarse:min-h-10",
              effectiveMode === "turns" ? "bg-surface text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <MessageSquareText size={12} aria-hidden="true" />
            <span>{t(`对话视图 (${parsed.items.length})`, `Conversation (${parsed.items.length})`)}</span>
          </button>
          <button
            type="button"
            aria-pressed={effectiveMode === "raw"}
            onClick={() => setMode("raw")}
            className={cx(
              "inline-flex items-center gap-1 rounded-chip px-2 py-1 font-medium pointer-coarse:min-h-10",
              effectiveMode === "raw" ? "bg-surface text-foreground shadow-hairline" : "text-muted-foreground hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <Code2 size={12} aria-hidden="true" />
            <span>{t(`原始 JSONL (${parsed.totalLines} 行)`, `Raw JSONL (${parsed.totalLines} lines)`)}</span>
          </button>
        </div>

        {effectiveMode === "turns" && (
          <>
            <div className="relative min-w-[10rem] flex-1 max-w-xs">
              <Search size={12} aria-hidden="true" className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-faint-foreground" />
              <input
                value={needle}
                onChange={(e) => setNeedle(e.target.value)}
                aria-label={t("会话内全文搜索", "Search within session")}
                placeholder={t("会话内全文搜索…", "Search within session…")}
                className={cx(FIELD_INPUT, "h-7 w-full pl-7 text-micro pointer-coarse:h-10")}
              />
            </div>
            <div className="flex flex-wrap items-center gap-1 text-micro" role="group" aria-label={t("按角色筛选", "Filter by role")}>
              {(["all", "user", "assistant", "thinking", "tool"] as const).map((r) => (
                <button
                  key={r}
                  type="button"
                  aria-pressed={roleFilter === r}
                  onClick={() => setRoleFilter(r)}
                  className={cx(
                    "inline-flex items-center rounded-chip px-2 py-0.5 pointer-coarse:min-h-10 pointer-coarse:px-2.5",
                    roleFilter === r ? "bg-surface-selected font-medium text-foreground" : "text-muted-foreground hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  {r === "all" ? t("全部", "All") : t(ROLE_LABEL[r][0], ROLE_LABEL[r][1])}
                </button>
              ))}
            </div>
          </>
        )}
      </div>

      {effectiveMode === "raw" ? (
        <pre className="whitespace-pre-wrap break-words rounded-control border border-surface-border bg-surface p-3 font-mono text-micro leading-relaxed text-foreground">
          {p.text}
        </pre>
      ) : (
        <div className="space-y-2">
          {filtered.slice(0, visible).map((it) => (
            <TurnCard key={it.id} item={it} />
          ))}
          {filtered.length > visible && (
            <button
              type="button"
              onClick={() => setVisible((n) => n + 200)}
              className={cx("w-full rounded-control border border-surface-border bg-surface py-2 text-caption text-muted-foreground hover:bg-surface-hover hover:text-foreground", FOCUS_RING)}
            >
              {t(`继续加载更多（剩余 ${filtered.length - visible} 条）`, `Load more (${filtered.length - visible} remaining)`)}
            </button>
          )}
        </div>
      )}
    </div>
  );
}
