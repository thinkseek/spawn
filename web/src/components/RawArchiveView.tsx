import { ArrowLeft, ChevronRight, Lock, RefreshCw, Search, ShieldCheck, X } from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";

import { relativeTime } from "../format";
import {
  fetchRawSessionsIndex,
  formatArchiveSessionDisplay,
  formatBytes,
  formatSourceLabel,
  loadRememberedArchiveKey,
  saveRememberedArchiveKey,
  type RawSessionSummary,
  type RawSessionsIndex,
} from "../rawArchive";
import { parseArchiveKey, type ArchiveKey } from "../srw1";
import { RawArchiveDecryptPane } from "./RawArchiveDecryptPane";
import {
  Button,
  EmptyState,
  FIELD_INPUT,
  FOCUS_RING,
  NoticeBanner,
  ToneChip,
  cx,
  useLocale,
} from "./ui";

const streamId = (s: RawSessionSummary) => `${s.node_name}|${s.session_key}|${s.generation}`;
const OPEN_DRAWER_KEY = "spawn.raw_archive_open_v1";

function readOpenStream(): string | null {
  try {
    return typeof sessionStorage !== "undefined" ? sessionStorage.getItem(OPEN_DRAWER_KEY) : null;
  } catch {
    return null;
  }
}

function writeOpenStream(id: string | null): void {
  try {
    if (typeof sessionStorage === "undefined") return;
    if (id) sessionStorage.setItem(OPEN_DRAWER_KEY, id);
    else sessionStorage.removeItem(OPEN_DRAWER_KEY);
  } catch {
    /* ignore */
  }
}

export function RawArchiveView() {
  const { locale, t } = useLocale();
  const filter = (key: string) =>
    typeof window === "undefined" ? null : new URLSearchParams(window.location.hash.split("?")[1]).get(key);
  const [node, setNode] = useState(() => filter("node"));
  const [source, setSource] = useState(() => filter("source"));
  const [query, setQuery] = useState("");
  const [reloadTick, setReloadTick] = useState(0);
  const [index, setIndex] = useState<RawSessionsIndex | null>(null);
  const [indexError, setIndexError] = useState<string | null>(null);
  const [selected, setSelected] = useState<RawSessionSummary | null>(null);
  const [drawerOpen, setDrawerOpen] = useState(() => Boolean(readOpenStream()));
  const [archiveKey, setArchiveKey] = useState<ArchiveKey | null>(null);

  useEffect(() => {
    const saved = loadRememberedArchiveKey();
    if (!saved) return;
    void parseArchiveKey(saved).then(setArchiveKey).catch(() => saveRememberedArchiveKey(null));
  }, []);

  const handleLock = useCallback(() => {
    setArchiveKey(null);
    saveRememberedArchiveKey(null);
  }, []);

  const closeDrawer = useCallback(() => {
    setDrawerOpen(false);
    writeOpenStream(null);
  }, []);

  useEffect(() => {
    if (!drawerOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") closeDrawer();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [drawerOpen, closeDrawer]);

  useEffect(() => {
    const ac = new AbortController();
    setIndexError(null);
    void fetchRawSessionsIndex({ node, source, query, limit: 200 }, ac.signal)
      .then((data) => {
        setIndex(data);
        const savedOpen = readOpenStream();
        setSelected((cur) => {
          if (cur && data.sessions.some((s) => streamId(s) === streamId(cur))) return cur;
          if (savedOpen) {
            const match = data.sessions.find((s) => streamId(s) === savedOpen);
            if (match) return match;
          }
          return data.sessions[0] ?? null;
        });
        if (savedOpen && !data.sessions.some((s) => streamId(s) === savedOpen)) {
          setDrawerOpen(false);
          writeOpenStream(null);
        }
      })
      .catch((err: unknown) => {
        if (!ac.signal.aborted) setIndexError(err instanceof Error ? err.message : String(err));
      });
    return () => ac.abort();
  }, [node, source, query, reloadTick]);

  const totals = index?.totals;
  const hasFilters = Boolean(node || source || query.trim());
  const totalBytesLabel = useMemo(() => {
    if (!totals) return "";
    if (totals.ciphertext_bytes > 0 && totals.ciphertext_bytes < totals.plain_bytes) {
      return `${formatBytes(totals.ciphertext_bytes)} / ${formatBytes(totals.plain_bytes)}`;
    }
    return formatBytes(totals.plain_bytes);
  }, [totals]);

  const selectClass = cx(
    FIELD_INPUT,
    "h-8 max-w-[11rem] cursor-pointer pr-6 text-caption pointer-coarse:h-11",
  );

  const openSession = (s: RawSessionSummary) => {
    setSelected(s);
    setDrawerOpen(true);
    writeOpenStream(streamId(s));
  };

  return (
    <div className="relative flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      {/* Single calm, high-density filter & status bar (no multi-row pill walls) */}
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-4 py-2">
        <div className="relative min-w-[11rem] flex-1 max-w-sm">
          <Search
            size={13}
            aria-hidden="true"
            className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-faint-foreground"
          />
          <input
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            aria-label={t("按路径、会话或任务筛选原始归档", "Filter raw archive by path, session, or job")}
            placeholder={t("搜索会话、目录或任务…", "Search sessions, paths, or jobs…")}
            className={cx(FIELD_INPUT, "h-8 w-full pl-8 text-caption pointer-coarse:h-11 pointer-coarse:text-base")}
          />
        </div>

        <select
          aria-label={t("按节点筛选", "Filter by node")}
          value={node ?? ""}
          onChange={(e) => setNode(e.target.value || null)}
          className={selectClass}
        >
          <option value="">
            {t(`全部节点 (${totals?.sessions ?? 0})`, `All nodes (${totals?.sessions ?? 0})`)}
          </option>
          {totals?.by_node.map((b) => (
            <option key={b.key} value={b.key}>
              {`${b.key} (${b.sessions})`}
            </option>
          ))}
        </select>

        <select
          aria-label={t("按来源筛选", "Filter by source")}
          value={source ?? ""}
          onChange={(e) => setSource(e.target.value || null)}
          className={selectClass}
        >
          <option value="">{t("全部来源", "All sources")}</option>
          {totals?.by_source.map((b) => (
            <option key={b.key} value={b.key}>
              {`${formatSourceLabel(b.key, locale)} (${b.sessions})`}
            </option>
          ))}
        </select>

        {hasFilters && (
          <button
            type="button"
            onClick={() => {
              setNode(null);
              setSource(null);
              setQuery("");
            }}
            className={cx(
              "inline-flex h-8 items-center gap-1 rounded-control px-2 text-caption text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11",
              FOCUS_RING,
            )}
          >
            <X size={13} aria-hidden="true" />
            <span>{t("重置", "Reset")}</span>
          </button>
        )}

        <div className="flex w-full items-center justify-between gap-2 xl:ml-auto xl:w-auto xl:justify-end">
          <span
            className="text-micro text-muted-foreground tnum"
            title={totals ? t(`${totals.segments} 分片`, `${totals.segments} segments`) : undefined}
          >
            {totals
              ? `${t(`${totals.sessions} 会话`, `${totals.sessions} sessions`)}${totalBytesLabel ? ` · ${totalBytesLabel}` : ""}`
              : ""}
          </span>
          <div className="flex items-center gap-1.5">
            {index && index.server_decrypt_key_ids.length > 0 ? (
              <ToneChip tone="ok" className="shrink-0">
                <ShieldCheck size={12} aria-hidden="true" />
                <span>{t("已复用存储密钥直读", "Storage key ready")}</span>
              </ToneChip>
            ) : archiveKey ? (
              <>
                <ToneChip tone="ok" className="shrink-0">
                  <ShieldCheck size={12} aria-hidden="true" />
                  <span>{t(`已解锁 (${archiveKey.keyId.slice(0, 8)})`, `Unlocked (${archiveKey.keyId.slice(0, 8)})`)}</span>
                </ToneChip>
                <Button onClick={handleLock} title={t("清除浏览器本地密钥", "Lock & clear local key")}>
                  <Lock size={13} aria-hidden="true" />
                  <span>{t("锁定", "Lock")}</span>
                </Button>
              </>
            ) : (
              <ToneChip tone="warn" className="shrink-0">
                <Lock size={12} aria-hidden="true" />
                <span>{t("端到端加密", "E2EE locked")}</span>
              </ToneChip>
            )}
            <Button
              onClick={() => setReloadTick((n) => n + 1)}
              title={t("刷新归档索引", "Refresh archive index")}
              className="justify-center pointer-coarse:min-w-11"
            >
              <RefreshCw size={13} aria-hidden="true" />
              <span className="sr-only">{t("刷新归档索引", "Refresh archive index")}</span>
            </Button>
          </div>
        </div>
      </div>

      {indexError && (
        <div className="shrink-0 p-3">
          <NoticeBanner tone="fail">{indexError}</NoticeBanner>
        </div>
      )}

      {/* Clean spatial split: full-height list + slide-over drawer on <lg; calm 2-column inbox on >=lg */}
      <div className="relative flex min-h-0 min-w-0 flex-1 overflow-hidden">
        <aside className="flex min-h-0 w-full shrink-0 flex-col overflow-y-auto bg-surface lg:w-[22rem] lg:border-r lg:border-surface-border xl:w-[24rem]">
          {!index ? (
            <p className="p-5 text-caption text-faint-foreground">
              {t("正在加载原始归档索引…", "Loading raw archive index…")}
            </p>
          ) : index.sessions.length === 0 ? (
            <div className="p-6">
              <EmptyState
                title={t("暂无匹配的归档会话", "No archived sessions match")}
                hint={hasFilters ? t("尝试清空筛选条件或更换关键词", "Try clearing filters or another search term") : undefined}
              />
            </div>
          ) : (
            <div className="divide-y divide-surface-border">
              {index.sessions.map((s) => {
                const id = streamId(s);
                const active = Boolean(selected && streamId(selected) === id);
                const display = formatArchiveSessionDisplay(s);
                const sourceText = formatSourceLabel(s.source_kind, locale);
                return (
                  <button
                    key={id}
                    type="button"
                    aria-current={active ? "true" : undefined}
                    onClick={() => openSession(s)}
                    className={cx(
                      "group flex w-full items-center gap-3 border-l-2 px-4 py-3 text-left transition-colors [content-visibility:auto] [contain-intrinsic-size:auto_68px]",
                      active
                        ? drawerOpen
                          ? "border-l-accent bg-surface-selected text-foreground"
                          : "border-l-transparent bg-surface text-foreground hover:bg-surface-hover lg:border-l-accent lg:bg-surface-selected"
                        : "border-l-transparent bg-surface text-foreground hover:bg-surface-hover",
                      FOCUS_RING,
                    )}
                  >
                    <div className="min-w-0 flex-1 space-y-1">
                      <div className="flex items-baseline gap-2">
                        <span className="min-w-0 truncate text-label font-medium text-foreground" title={s.logical_path}>
                          {display.title}
                        </span>
                        {display.subtitle && (
                          <span className="shrink-0 font-mono text-micro text-muted-foreground">
                            {display.subtitle}
                          </span>
                        )}
                        <span className="ml-auto shrink-0 tnum text-micro text-faint-foreground">
                          {relativeTime(s.last_captured_at_ms, locale)}
                        </span>
                      </div>
                      <div className="flex items-center gap-1.5 text-micro text-muted-foreground tnum">
                        <span className="rounded bg-inset px-1.5 py-px font-medium text-foreground">
                          {s.node_name}
                        </span>
                        <span>{sourceText}</span>
                        <span className="text-faint-foreground">·</span>
                        <span>{formatBytes(s.plain_bytes)}</span>
                        {s.segment_count > 1 && (
                          <>
                            <span className="text-faint-foreground">·</span>
                            <span>{t(`${s.segment_count} 分片`, `${s.segment_count} segs`)}</span>
                          </>
                        )}
                      </div>
                    </div>
                    <ChevronRight
                      size={15}
                      aria-hidden="true"
                      className="shrink-0 text-faint-foreground transition-transform group-hover:translate-x-0.5 group-hover:text-muted-foreground lg:hidden"
                    />
                  </button>
                );
              })}
            </div>
          )}
        </aside>

        {/* Backdrop for <lg slide-over reader drawer */}
        {drawerOpen && selected && (
          <div
            aria-hidden="true"
            onClick={closeDrawer}
            className="fixed inset-0 z-30 bg-black/35 backdrop-blur-[1px] lg:hidden"
          />
        )}

        {/* Reader surface: slide-over modal drawer on <lg, persistent right reading pane on >=lg */}
        <section
          aria-label={t("归档会话阅读器", "Archived session reader")}
          className={cx(
            "min-h-0 min-w-0 flex-1 flex-col overflow-hidden bg-page-canvas",
            drawerOpen && selected
              ? "fixed inset-y-0 right-0 z-40 flex w-full max-w-2xl border-l border-surface-border shadow-2xl [animation:spawn-drawer-in_180ms_cubic-bezier(0.22,1,0.36,1)] lg:static lg:z-auto lg:max-w-none lg:border-l-0 lg:shadow-none lg:animate-none"
              : "hidden lg:flex",
          )}
        >
          {!selected ? (
            <div className="grid flex-1 place-items-center p-6">
              <EmptyState
                title={t("选择左侧归档会话查看完整对话", "Select an archived session to inspect")}
                hint={t("支持按节点、来源和关键词快速筛选", "Filter by node, source, or keyword above")}
              />
            </div>
          ) : (
            <>
              <div className="flex shrink-0 items-center justify-between gap-2 border-b border-surface-border bg-inset/60 px-3 py-1.5 lg:hidden">
                <button
                  type="button"
                  onClick={closeDrawer}
                  className={cx(
                    "inline-flex min-h-10 items-center gap-1.5 rounded-control px-2.5 text-caption font-medium text-foreground hover:bg-surface-hover pointer-coarse:min-h-11",
                    FOCUS_RING,
                  )}
                >
                  <ArrowLeft size={14} aria-hidden="true" />
                  <span>{t("返回归档列表", "Back to archive")}</span>
                </button>
                <button
                  type="button"
                  onClick={closeDrawer}
                  aria-label={t("关闭阅读器", "Close reader")}
                  className={cx(
                    "grid size-9 place-items-center rounded-control text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:size-11",
                    FOCUS_RING,
                  )}
                >
                  <X size={16} aria-hidden="true" />
                </button>
              </div>
              <RawArchiveDecryptPane
                session={selected}
                archiveKey={archiveKey}
                serverDecryptKeyIds={index?.server_decrypt_key_ids ?? []}
                expectedKeyIds={totals?.recipient_key_ids ?? []}
                onUnlocked={setArchiveKey}
              />
            </>
          )}
        </section>
      </div>
    </div>
  );
}
