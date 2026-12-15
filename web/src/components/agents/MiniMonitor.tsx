import type { Locale } from "../../i18n.ts";
import { cx, tr } from "../ui";

export type MiniMonitorStatus = "working" | "needs_owner" | "idle" | "offline";
export type PreviewLineTone = "prompt" | "tool" | "diff_add" | "diff_del" | "error" | "default";

const TOOL_PREFIXES = ["Running", "Bash", "Read", "Edit", "Write", "▸", "●", "运行:"];

export function classifyPreviewLine(line: string): PreviewLineTone {
  const trimmed = line.trimStart();
  if (!trimmed) return "default";
  const first = trimmed[0];
  if (first === "❯" || first === ">" || first === "$") return "prompt";
  if (first === "+" && !trimmed.startsWith("+++")) return "diff_add";
  if (first === "-" && !trimmed.startsWith("---")) return "diff_del";
  const lower = trimmed.toLowerCase();
  if (
    lower.includes("error:") ||
    lower.includes("failed") ||
    lower.includes("panic") ||
    lower.includes("fatal") ||
    trimmed.includes("✗")
  ) {
    return "error";
  }
  for (const prefix of TOOL_PREFIXES) {
    if (trimmed.startsWith(prefix)) return "tool";
  }
  return "default";
}

function lineToneClass(line: string, tone: PreviewLineTone): string {
  switch (tone) {
    case "prompt":
      return line.trimStart().startsWith(">") ? "text-sky-300" : "text-emerald-300";
    case "tool": {
      const t = line.trimStart();
      return t.startsWith("Read") || t.startsWith("Edit") || t.startsWith("Write") || t.startsWith("●")
        ? "text-cyan-300"
        : "text-amber-300";
    }
    case "diff_add":
      return "text-emerald-400";
    case "diff_del":
      return "text-rose-400";
    case "error":
      return "text-rose-300";
    case "default":
      return "text-[#d6dde8]/90";
  }
}

const STATUS_LED_CLASS: Record<MiniMonitorStatus, string> = {
  working: "bg-emerald-400 animate-pulse shadow-[0_0_6px_rgba(52,211,153,0.75)]",
  needs_owner: "bg-amber-400 animate-pulse shadow-[0_0_6px_rgba(251,191,36,0.75)]",
  idle: "bg-slate-400/80",
  offline: "bg-rose-400",
};

const STATUS_BADGE_CLASS: Record<MiniMonitorStatus, string> = {
  working: "bg-emerald-500/15 text-emerald-300 ring-1 ring-inset ring-emerald-400/25",
  needs_owner: "bg-amber-500/15 text-amber-300 ring-1 ring-inset ring-amber-400/30",
  idle: "bg-slate-500/15 text-slate-300 ring-1 ring-inset ring-white/10",
  offline: "bg-rose-500/15 text-rose-300 ring-1 ring-inset ring-rose-400/25",
};

const HOVER_GLOW_CLASS: Record<MiniMonitorStatus, string> = {
  working: "group-hover:border-emerald-400/40",
  needs_owner: "group-hover:border-amber-400/45",
  idle: "group-hover:border-sky-400/35",
  offline: "group-hover:border-rose-400/35",
};

function defaultStatusLabel(status: MiniMonitorStatus, locale: Locale): string {
  switch (status) {
    case "working":
      return tr(locale, "执行中", "Working");
    case "needs_owner":
      return tr(locale, "需关注", "Needs focus");
    case "idle":
      return tr(locale, "待命", "Standby");
    case "offline":
      return tr(locale, "离线", "Offline");
  }
}

export interface MiniMonitorProps {
  node: string;
  engine?: string | null;
  status: MiniMonitorStatus;
  statusLabel?: string;
  lines?: readonly string[] | null;
  fallbackActivity?: string | null;
  compact?: boolean;
  hoverLabel?: string;
  locale: Locale;
}

export function MiniMonitor(p: MiniMonitorProps) {
  const { node, engine, status, compact = false, locale } = p;
  const maxLines = compact ? 2 : 6;
  const cleanPreview = (p.lines ?? []).filter((line) => line.trim().length > 0);
  const hasPreview = cleanPreview.length > 0;
  const visibleLines = hasPreview ? cleanPreview.slice(-maxLines) : [];
  const fallbackText = p.fallbackActivity?.trim() || tr(locale, "待命", "Standby");
  const badgeText = p.statusLabel ?? defaultStatusLabel(status, locale);
  const headerLabel = engine ? `${node} · ${engine}` : node;
  const showWorkingCursor = status === "working";

  return (
    <div
      data-mini-monitor=""
      data-mini-monitor-mode={compact ? "compact" : "card"}
      data-mini-monitor-status={status}
      data-mini-monitor-source={hasPreview ? "preview" : "fallback"}
      data-mini-monitor-lines={String(hasPreview ? visibleLines.length : 1)}
      className={cx(
        "relative flex w-full min-w-0 flex-col overflow-hidden rounded-lg border border-white/10 bg-[#0c1017] text-[#d6dde8] shadow-inner transition-colors duration-150",
        HOVER_GLOW_CLASS[status],
      )}
    >
      {/* Slim workstation titlebar */}
      <div className="flex h-[22px] shrink-0 items-center justify-between gap-1.5 border-b border-white/[0.07] bg-[#111621] px-2">
        <span className="flex shrink-0 items-center gap-1" aria-hidden="true">
          <span className={cx("size-1.5 rounded-full", STATUS_LED_CLASS[status])} />
          <span className="size-1.5 rounded-full bg-white/15" />
          <span className="size-1.5 rounded-full bg-white/10" />
        </span>

        <span
          className="min-w-0 flex-1 truncate text-center font-mono text-[10px] leading-none text-slate-400"
          title={headerLabel}
        >
          {headerLabel}
        </span>

        <span
          className={cx(
            "shrink-0 rounded px-1 py-[1px] font-mono text-[9px] font-medium leading-none tracking-tight",
            STATUS_BADGE_CLASS[status],
          )}
        >
          {badgeText}
        </span>
      </div>

      {/* Miniature OLED terminal viewport */}
      <div
        className={cx(
          "relative w-full min-w-0 overflow-hidden font-mono text-[10px] tabular-nums",
          compact ? "h-[34px] px-2 py-[3px] leading-[1.32]" : "h-[96px] px-2 py-1 leading-[1.42]",
        )}
      >
        {hasPreview ? (
          visibleLines.map((line, idx) => {
            const isLast = idx === visibleLines.length - 1;
            const tone = classifyPreviewLine(line);
            return (
              <div
                key={idx}
                data-preview-tone={tone}
                className={cx("truncate whitespace-pre", lineToneClass(line, tone))}
              >
                {line}
                {isLast && showWorkingCursor && (
                  <span
                    data-mini-monitor-cursor=""
                    aria-hidden="true"
                    className="ml-0.5 inline-block animate-pulse text-emerald-400"
                  >
                    ▋
                  </span>
                )}
              </div>
            );
          })
        ) : (
          <div className="truncate whitespace-pre text-emerald-300/85">
            <span className="text-slate-500">$ </span>
            <span className={status === "offline" ? "text-rose-300/85" : "text-[#d6dde8]/85"}>
              {fallbackText}
            </span>
            <span
              data-mini-monitor-cursor=""
              aria-hidden="true"
              className={cx(
                "ml-0.5 inline-block",
                showWorkingCursor ? "animate-pulse text-emerald-400" : "text-slate-500/80",
              )}
            >
              ▋
            </span>
          </div>
        )}

        {p.hoverLabel && (
          <span
            aria-hidden="true"
            className={cx(
              "pointer-events-none absolute right-1.5 bottom-1.5 inline-flex items-center rounded-md",
              "border border-white/15 bg-[#111827]/95 px-1.5 py-0.5 font-sans text-[10px] font-medium text-sky-200 shadow-sm",
              "translate-y-0.5 opacity-0 transition-[opacity,transform] duration-150",
              "group-hover:translate-y-0 group-hover:opacity-100 group-focus-visible:translate-y-0 group-focus-visible:opacity-100",
            )}
          >
            {p.hoverLabel}
          </span>
        )}
      </div>
    </div>
  );
}
