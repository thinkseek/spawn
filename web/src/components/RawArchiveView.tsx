import { Lock, RefreshCw, Search } from "lucide-react";
import { useEffect, useMemo, useState } from "react";

import { relativeTime } from "../format";
import {
  fetchRawSessionsIndex,
  formatBytes,
  type RawSessionSummary,
  type RawSessionsIndex,
} from "../rawArchive";
import {
  Button,
  EmptyState,
  FIELD_INPUT,
  FOCUS_RING,
  Field,
  FilterChips,
  NoticeBanner,
  ToneChip,
  cx,
  useLocale,
} from "./ui";

const streamId = (s: RawSessionSummary) => `${s.node_name}|${s.session_key}|${s.generation}`;
const shortPath = (p: string) => p.split("/").slice(-2).join("/") || p;

export function RawArchiveView() {
  const { locale, t } = useLocale();
  const [node, setNode] = useState<string | null>(null);
  const [source, setSource] = useState<string | null>(null);
  const [query, setQuery] = useState("");
  const [reloadTick, setReloadTick] = useState(0);
  const [index, setIndex] = useState<RawSessionsIndex | null>(null);
  const [indexError, setIndexError] = useState<string | null>(null);
  const [selected, setSelected] = useState<RawSessionSummary | null>(null);

  useEffect(() => {
    const ac = new AbortController();
    setIndexError(null);
    void fetchRawSessionsIndex({ node, source, query, limit: 200 }, ac.signal)
      .then((data) => {
        setIndex(data);
        setSelected((cur) => {
          if (cur && data.sessions.some((s) => streamId(s) === streamId(cur))) return cur;
          return data.sessions[0] ?? null;
        });
      })
      .catch((err: unknown) => {
        if (!ac.signal.aborted) setIndexError(err instanceof Error ? err.message : String(err));
      });
    return () => ac.abort();
  }, [node, source, query, reloadTick]);

  const totals = index?.totals;
  const nodeOptions = useMemo(
    () => [
      { id: null as string | null, label: t("全部节点", "All nodes") },
      ...(totals?.by_node.map((b) => ({ id: b.key, label: `${b.key} (${b.sessions})` })) ?? []),
    ],
    [totals, t],
  );
  const sourceOptions = useMemo(
    () => [
      { id: null as string | null, label: t("全部来源", "All sources") },
      ...(totals?.by_source.map((b) => ({ id: b.key, label: `${b.key} (${b.sessions})` })) ?? []),
    ],
    [totals, t],
  );

  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-4 py-2.5">
        <div className="flex items-center gap-2 text-caption text-muted-foreground tnum">
          <ToneChip tone="ok">{t(`${totals?.sessions ?? 0} 条原始会话`, `${totals?.sessions ?? 0} raw sessions`)}</ToneChip>
          <span>{t(`${totals?.segments ?? 0} 分片`, `${totals?.segments ?? 0} segments`)}</span>
          <span className="text-faint-foreground">·</span>
          <span>{formatBytes(totals?.plain_bytes ?? 0)}</span>
        </div>
        <div className="relative min-w-[12rem] flex-1 max-w-xs">
          <Search size={13} className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-faint-foreground" />
          <input
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={t("按路径 / 会话 / 任务筛选…", "Filter by path, session, or job…")}
            className={cx(FIELD_INPUT, "h-8 w-full pl-8 text-caption")}
          />
        </div>
        <div className="ml-auto flex items-center gap-1.5">
          <ToneChip tone="warn">
            <Lock size={12} />
            <span>{t("SRW1 端到端加密", "SRW1 E2EE")}</span>
          </ToneChip>
          <Button onClick={() => setReloadTick((n) => n + 1)} title={t("刷新归档索引", "Refresh archive index")}>
            <RefreshCw size={13} />
          </Button>
        </div>
      </div>

      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface/60 px-4 py-1.5">
        <FilterChips label={t("节点", "Nodes")} options={nodeOptions} value={node} onChange={setNode} />
        <FilterChips label={t("来源", "Sources")} options={sourceOptions} value={source} onChange={setSource} />
      </div>

      {indexError && <div className="p-3"><NoticeBanner tone="fail">{indexError}</NoticeBanner></div>}

      <div className="flex min-h-0 min-w-0 flex-1 flex-col md:flex-row">
        <aside className="flex max-h-64 shrink-0 flex-col overflow-y-auto border-b border-surface-border bg-surface md:max-h-none md:w-80 md:border-b-0 md:border-r lg:w-96">
          {!index ? (
            <p className="p-4 text-caption text-faint-foreground">{t("正在加载原始归档索引…", "Loading raw archive index…")}</p>
          ) : index.sessions.length === 0 ? (
            <div className="p-4"><EmptyState title={t("暂无匹配的原始会话", "No archived sessions match")} /></div>
          ) : (
            index.sessions.map((s) => {
              const active = selected && streamId(selected) === streamId(s);
              return (
                <button
                  key={streamId(s)}
                  type="button"
                  onClick={() => setSelected(s)}
                  className={cx(
                    "flex w-full flex-col gap-1 border-b border-surface-border px-3.5 py-2.5 text-left transition-colors",
                    active ? "bg-surface-selected text-foreground" : "hover:bg-surface-hover text-foreground",
                    FOCUS_RING,
                  )}
                >
                  <div className="flex items-center gap-1.5 text-micro">
                    <span className="rounded bg-muted px-1.5 py-px font-medium text-foreground">{s.node_name}</span>
                    <span className="rounded bg-muted px-1.5 py-px text-muted-foreground">{s.source_kind}</span>
                    <span className="text-faint-foreground">{s.engine}</span>
                    <span className="ml-auto tnum text-faint-foreground">{relativeTime(s.last_captured_at_ms, locale)}</span>
                  </div>
                  <div className="truncate font-mono text-caption text-foreground" title={s.logical_path}>
                    {shortPath(s.logical_path)}
                  </div>
                  <div className="flex items-center gap-2 text-micro text-muted-foreground tnum">
                    <span>{formatBytes(s.plain_bytes)}</span>
                    <span>·</span>
                    <span>{t(`${s.segment_count} 分片`, `${s.segment_count} segs`)}</span>
                    {s.job_id && <span className="truncate font-mono text-faint-foreground">{s.job_id}</span>}
                  </div>
                </button>
              );
            })
          )}
        </aside>

        <section className="flex min-h-0 min-w-0 flex-1 flex-col overflow-y-auto p-5">
          {!selected ? (
            <div className="grid flex-1 place-items-center">
              <EmptyState title={t("选择左侧会话查看归档详情", "Select a session to inspect archive metadata")} />
            </div>
          ) : (
            <div className="max-w-2xl space-y-3 rounded-card border border-surface-border bg-surface p-4 shadow-surface">
              <div className="font-mono text-caption font-semibold text-foreground break-all">{selected.logical_path}</div>
              <div className="grid grid-cols-2 gap-3 sm:grid-cols-3">
                <Field label={t("节点", "Node")} value={selected.node_name} mono />
                <Field label={t("来源 / 引擎", "Source / Engine")} value={`${selected.source_kind} · ${selected.engine}`} mono />
                <Field label={t("大小 / 分片", "Size / Segments")} value={`${formatBytes(selected.plain_bytes)} · ${selected.segment_count}`} mono />
                <Field label={t("接收密钥指纹", "Recipient Key ID")} value={selected.recipient_key_id} mono />
                <Field label={t("最近采集", "Last Captured")} value={relativeTime(selected.last_captured_at_ms, locale)} />
                {selected.job_id && <Field label={t("关联任务", "Job ID")} value={selected.job_id} mono />}
              </div>
            </div>
          )}
        </section>
      </div>
    </div>
  );
}
