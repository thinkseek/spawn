import {
  Camera, CheckCircle2, Code2, FileCheck2, FileText, Gauge, Image as ImageIcon, Layers, ShieldCheck, Smartphone, X,
} from "lucide-react";
import { useEffect, useRef, useState, type ComponentType } from "react";

import { getAuthEpoch, readApi, subscribeAuthEpoch } from "../../api";
import { relativeTime } from "../../format";
import type { Mission, MissionTask } from "../../missions";
import { handleHashLinkClick, withRouteContext } from "../../navigation";
import { missionName, taskTitle } from "../../ordering";
import { formatBytes } from "../../validated";
import { FOCUS_RING, cx, useLocale } from "../ui";

interface DeliverableMediaItem {
  sha256: string;
  mission_id: number;
  task_id: number | null;
  kind: string;
  title: string;
  caption: string;
  rel_path: string;
  mime: string;
  size_bytes: number;
  created_at_ms: number;
  url: string;
}

const CONTROL_OR_WS = /[\u0000-\u0020\u007f]/;

function pageOrigin(): string {
  if (typeof window !== "undefined" && typeof window.location?.origin === "string" && window.location.origin !== "null")
    return window.location.origin;
  return "http://localhost";
}

export function safeDeliverableMediaUrl(raw: string): string | null {
  const url = raw.trim();
  if (CONTROL_OR_WS.test(url) || url.includes("\\")) return null;
  if (url.startsWith("/api/deliverables/")) {
    try {
      const origin = pageOrigin();
      const parsed = new URL(url, origin);
      if (parsed.origin !== origin || !parsed.pathname.startsWith("/api/deliverables/")) return null;
      let decoded: string;
      try {
        decoded = decodeURIComponent(parsed.pathname);
      } catch {
        return null;
      }
      if (decoded.includes("\\") || decoded.split("/").some((seg) => seg === "." || seg === "..")) return null;
      return url;
    } catch {
      return null;
    }
  }
  if (/^https?:\/\//i.test(url)) {
    try {
      const parsed = new URL(url);
      if (parsed.protocol === "http:" || parsed.protocol === "https:") return url;
    } catch {
      /* malformed URL */
    }
  }
  return null;
}

function normalizeMediaList(raw: unknown): DeliverableMediaItem[] {
  const items = raw && typeof raw === "object" && "items" in raw ? (raw as { items?: unknown }).items : null;
  if (!Array.isArray(items)) return [];
  return items.flatMap((row) => {
    if (!row || typeof row !== "object") return [];
    const r = row as Record<string, unknown>;
    if (typeof r.sha256 !== "string" || typeof r.url !== "string" || typeof r.mission_id !== "number") return [];
    const url = safeDeliverableMediaUrl(r.url);
    if (url === null) return [];
    return [{
      sha256: r.sha256,
      mission_id: r.mission_id,
      task_id: typeof r.task_id === "number" ? r.task_id : null,
      kind: typeof r.kind === "string" ? r.kind : "screenshot",
      title: typeof r.title === "string" ? r.title : r.sha256.slice(0, 8),
      caption: typeof r.caption === "string" ? r.caption : "",
      rel_path: typeof r.rel_path === "string" ? r.rel_path : "",
      mime: typeof r.mime === "string" ? r.mime : "image/png",
      size_bytes: typeof r.size_bytes === "number" ? r.size_bytes : 0,
      created_at_ms: typeof r.created_at_ms === "number" ? r.created_at_ms : 0,
      url,
    }];
  });
}

export function useDeliverableMedia(missionId?: number | null, taskId?: number | null): DeliverableMediaItem[] {
  const [items, setItems] = useState<DeliverableMediaItem[]>([]);
  const [authEpoch, setAuthEpoch] = useState(getAuthEpoch);
  useEffect(() => subscribeAuthEpoch(() => setAuthEpoch(getAuthEpoch())), []);
  useEffect(() => {
    setItems([]);
    const params = new URLSearchParams({ limit: taskId ? "16" : "24" });
    if (typeof missionId === "number") params.set("mission", String(missionId));
    if (typeof taskId === "number") params.set("task", String(taskId));
    const ctrl = new AbortController();
    const epoch = getAuthEpoch();
    let active = true;
    readApi(`/api/deliverables?${params}`, ctrl.signal, normalizeMediaList)
      .then((next) => {
        if (active && !ctrl.signal.aborted && getAuthEpoch() === epoch) setItems(next);
      })
      .catch(() => {});
    return () => {
      active = false;
      ctrl.abort();
    };
  }, [missionId, taskId, authEpoch]);
  return items;
}

const KIND_LABELS: Record<string, [string, string]> = {
  screenshot: ["截图", "Screenshot"],
  image: ["视觉图", "Visual"],
  diagram: ["架构图", "Diagram"],
  video_poster: ["视频封面", "Poster"],
  report_card: ["成果卡", "Report"],
};

function classifyOutcome(task: MissionTask): {
  zh: string; en: string; Icon: ComponentType<{ size?: number; className?: string }>; tone: string;
} {
  const text = `${task.label ?? ""} ${task.brief ?? ""} ${task.report ?? ""}`.toLowerCase();
  if (/(screenshot|ui|web|banner|logo|icon|visual|页面|界面|视觉)/.test(text))
    return { zh: "视觉 / UI", en: "UI & Visual", Icon: ImageIcon, tone: "bg-info-tint text-info" };
  if (/(android|ios|swift|kotlin|apk|mobile|端侧)/.test(text))
    return { zh: "移动端", en: "Mobile", Icon: Smartphone, tone: "bg-info-tint text-info" };
  if (/(bench|perf|latency|speed|加速|性能|吞吐)/.test(text) || task.metric)
    return { zh: "性能 / 指标", en: "Benchmark", Icon: Gauge, tone: "bg-ok-tint text-success" };
  if (/(gate|verify|test|check|门禁|验证|测试)/.test(text))
    return { zh: "验证 / 门禁", en: "Verified", Icon: ShieldCheck, tone: "bg-ok-tint text-success" };
  if (/(doc|readme|manual|plan|spec|文档|规划)/.test(text))
    return { zh: "文档 / 方案", en: "Spec & Docs", Icon: FileText, tone: "bg-inset text-muted-foreground" };
  return { zh: "工程交付", en: "Engineering", Icon: Code2, tone: "bg-inset text-foreground" };
}

function summaryLine(report: string | null | undefined): string | null {
  if (!report) return null;
  for (const raw of report.split(/\r?\n/)) {
    const line = raw.replace(/^#+\s*/, "").replace(/^[-*+]\s+/, "").replace(/[*`]/g, "").trim();
    if (line.length >= 12 && !line.startsWith("http") && !line.startsWith("|"))
      return line.length > 110 ? `${line.slice(0, 108)}…` : line;
  }
  return null;
}

export function DeliverableShowcase({
  mission, deliverables, media, onNavigateHash,
}: {
  mission: Mission;
  deliverables: Array<{ task: MissionTask; verify: boolean }>;
  media: DeliverableMediaItem[];
  onNavigateHash?: (hash: string) => void;
}) {
  const { locale, t } = useLocale();
  const [active, setActive] = useState<DeliverableMediaItem | null>(null);
  const [showAllMedia, setShowAllMedia] = useState(false);
  const dialogRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!active) return;
    const prev = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    dialogRef.current?.focus({ preventScroll: true });
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setActive(null);
    };
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("keydown", onKey);
      prev?.focus?.({ preventScroll: true });
    };
  }, [active]);
  useEffect(() => {
    if (active && !media.some((item) => item.sha256 === active.sha256)) setActive(null);
  }, [active, media]);
  const safeMedia = media.flatMap((m) => {
    const url = safeDeliverableMediaUrl(m.url);
    return url === null ? [] : [{ ...m, url }];
  });
  if (safeMedia.length === 0 && deliverables.length === 0) return null;
  const mediaByTask = new Map<number, DeliverableMediaItem>();
  for (const m of safeMedia) if (m.task_id !== null && !mediaByTask.has(m.task_id)) mediaByTask.set(m.task_id, m);
  return (
    <div data-testid="mission-delivery-strip" className="space-y-2.5 border-t border-surface-border px-3 py-2.5 text-caption">
      {safeMedia.length > 0 && (
        <div className="space-y-1.5">
          <div className="flex items-center gap-1.5 text-micro font-medium text-muted-foreground">
            <Camera size={12} aria-hidden="true" />
            <span>{t("视觉成果与截图", "Visual deliverables & screenshots")}</span>
            <span className="tnum rounded-chip bg-inset px-1.5 py-px text-faint-foreground">{safeMedia.length}</span>
            {safeMedia.length > 4 && (
              <button
                type="button"
                onClick={() => setShowAllMedia((v) => !v)}
                className={cx("ml-auto rounded-chip px-1.5 py-0.5 text-micro text-accent-ink hover:underline pointer-coarse:min-h-9", FOCUS_RING)}
              >
                {showAllMedia ? t("收起", "Less") : t(`展开全部 (${safeMedia.length})`, `Show all (${safeMedia.length})`)}
              </button>
            )}
          </div>
          <div className="grid grid-cols-2 gap-2 sm:grid-cols-3 lg:grid-cols-4">
            {(showAllMedia ? safeMedia : safeMedia.slice(0, 4)).map((item) => {
              const [zh, en] = KIND_LABELS[item.kind] ?? [item.kind, item.kind];
              return (
                <button
                  key={item.sha256}
                  type="button"
                  onClick={() => setActive(item)}
                  className={cx("group flex flex-col overflow-hidden rounded-control border border-surface-border bg-inset text-left transition-colors hover:border-border-strong", FOCUS_RING)}
                >
                  <div className="relative aspect-[16/10] w-full overflow-hidden bg-surface">
                    <img src={item.url} alt={item.title} loading="lazy" className="h-full w-full object-cover transition-transform duration-200 group-hover:scale-[1.03]" />
                    <span className="absolute left-1.5 top-1.5 rounded-chip border border-surface-border/70 bg-surface/90 px-1.5 py-0.5 text-micro font-medium text-foreground shadow-hairline backdrop-blur-xs">{t(zh, en)}</span>
                    {item.task_id !== null && (
                      <span className="tnum absolute bottom-1.5 right-1.5 rounded-chip border border-surface-border/70 bg-surface/90 px-1.5 py-0.5 font-mono text-micro text-foreground shadow-hairline backdrop-blur-xs">T{item.task_id}</span>
                    )}
                  </div>
                  <div className="flex min-w-0 flex-col gap-0.5 px-2 py-1.5">
                    <span className="truncate text-micro font-medium text-foreground">{item.title}</span>
                    {item.caption && <span className="truncate text-[11px] text-muted-foreground">{item.caption}</span>}
                  </div>
                </button>
              );
            })}
          </div>
        </div>
      )}
      {deliverables.length > 0 && (
        <div className="space-y-1.5">
          <div className="flex items-center gap-1.5 text-micro font-medium text-muted-foreground">
            <Layers size={12} aria-hidden="true" />
            <span>{deliverables.some((d) => d.verify) ? t("待验收与最近交付成果", "Ready to verify & recent outcomes") : t("最近交付成果", "Recent deliverable outcomes")}</span>
          </div>
          <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
            {deliverables.map(({ task, verify }) => {
              const label = task.label ?? taskTitle(task, { missionName: missionName(mission) }) ?? `T${task.id ?? "?"}`;
              const taskHash = withRouteContext("#/missions", { missionId: mission.id, taskId: task.id });
              const cat = classifyOutcome(task);
              const CatIcon = cat.Icon;
              const summary = summaryLine(task.report);
              const thumb = task.id !== null ? mediaByTask.get(task.id) : undefined;
              return (
                <a
                  key={task.id ?? label}
                  href={taskHash}
                  onClick={(e) => handleHashLinkClick(e, taskHash, onNavigateHash)}
                  className={cx("flex min-w-0 items-start gap-2.5 rounded-control border border-surface-border bg-inset/60 p-2 transition-colors hover:border-border-strong hover:bg-surface-hover/60", verify && "border-success/35 bg-ok-tint/30", FOCUS_RING)}
                >
                  {thumb ? (
                    <img src={thumb.url} alt={thumb.title} loading="lazy" className="h-12 w-16 shrink-0 rounded border border-surface-border bg-surface object-cover" />
                  ) : (
                    <span className={cx("mt-0.5 flex size-8 shrink-0 items-center justify-center rounded-control", cat.tone)}><CatIcon size={15} /></span>
                  )}
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className={cx("inline-flex items-center gap-1 rounded-chip px-1.5 py-px text-[10px] font-medium", cat.tone)}>{t(cat.zh, cat.en)}</span>
                      {verify ? (
                        <span className="inline-flex items-center gap-0.5 rounded-chip bg-ok-tint px-1.5 py-px text-[10px] font-semibold text-success"><CheckCircle2 size={10} aria-hidden="true" />{t("待验收", "Verify")}</span>
                      ) : (
                        <span className="inline-flex items-center gap-0.5 rounded-chip bg-surface px-1.5 py-px text-[10px] text-muted-foreground"><FileCheck2 size={10} aria-hidden="true" />{t("已交付", "Landed")}</span>
                      )}
                      {task.id !== null && <span className="tnum font-mono text-[10px] text-faint-foreground">T{task.id}</span>}
                      {task.candidate && <span className="tnum font-mono text-[10px] text-faint-foreground">{task.candidate.slice(0, 7)}</span>}
                      {task.metric && <span className="tnum rounded-chip bg-ok-tint px-1.5 py-px font-mono text-[10px] text-success">{task.metric}</span>}
                    </div>
                    <div className="truncate text-caption font-medium text-foreground">{label}</div>
                    {summary && <p className="line-clamp-2 text-micro text-muted-foreground">{summary}</p>}
                  </div>
                </a>
              );
            })}
          </div>
        </div>
      )}
      {active && (
        <div
          ref={dialogRef}
          tabIndex={-1}
          role="dialog"
          aria-modal="true"
          aria-label={active.title}
          onClick={() => setActive(null)}
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/55 p-6 backdrop-blur-sm focus:outline-none"
        >
          <div onClick={(e) => e.stopPropagation()} className="flex max-h-[90vh] max-w-[92vw] flex-col overflow-hidden rounded-card border border-surface-border bg-surface shadow-card">
            <div className="flex items-center justify-between gap-4 border-b border-surface-border px-3 py-2">
              <div className="min-w-0">
                <div className="truncate text-label font-semibold text-foreground">{active.title}</div>
                <div className="flex flex-wrap items-center gap-2 text-micro text-muted-foreground">
                  {active.task_id !== null && <span className="font-mono">T{active.task_id}</span>}
                  {active.rel_path && <span className="font-mono">{active.rel_path}</span>}
                  <span>{formatBytes(active.size_bytes)}</span>
                  {active.created_at_ms > 0 && <span>{relativeTime(active.created_at_ms, locale)}</span>}
                </div>
              </div>
              <button type="button" aria-label={t("关闭预览", "Close preview")} onClick={() => setActive(null)} className={cx("grid size-8 shrink-0 place-items-center rounded-control text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:size-11", FOCUS_RING)}><X size={16} /></button>
            </div>
            <img src={active.url} alt={active.title} className="max-h-[75vh] max-w-[88vw] bg-inset object-contain" />
            {active.caption && <p className="border-t border-surface-border px-3 py-2 text-caption text-muted-foreground">{active.caption}</p>}
          </div>
        </div>
      )}
    </div>
  );
}
