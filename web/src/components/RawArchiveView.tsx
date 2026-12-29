import { ArrowLeft, Lock, RefreshCw, Search, ShieldCheck } from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";

import { relativeTime } from "../format";
import {
  fetchRawSessionsIndex,
  formatBytes,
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
  const filter = (key: string) => typeof window === "undefined" ? null :
    new URLSearchParams(window.location.hash.split("?")[1]).get(key);
  const [node, setNode] = useState(() => filter("node"));
  const [source, setSource] = useState(() => filter("source"));
  const [query, setQuery] = useState("");
  const [reloadTick, setReloadTick] = useState(0);
  const [index, setIndex] = useState<RawSessionsIndex | null>(null);
  const [indexError, setIndexError] = useState<string | null>(null);
  const [selected, setSelected] = useState<RawSessionSummary | null>(null);
  const [mobileDetailFocused, setMobileDetailFocused] = useState(false);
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
      { id: null as string | null, label: locale === "zh" ? "全部节点" : "All nodes" },
      ...(totals?.by_node.map((b) => ({ id: b.key, label: `${b.key} (${b.sessions})` })) ?? []),
    ],
    [totals, locale],
  );
  const sourceOptions = useMemo(
    () => [
      { id: null as string | null, label: locale === "zh" ? "全部来源" : "All sources" },
      ...(totals?.by_source.map((b) => ({ id: b.key, label: `${b.key} (${b.sessions})` })) ?? []),
    ],
    [totals, locale],
  );

  return (
    <div className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface px-4 py-2.5">
        <div className="flex items-center gap-2 text-caption text-muted-foreground tnum">
          <ToneChip tone="idle">{t(`${totals?.sessions ?? 0} 条原始会话`, `${totals?.sessions ?? 0} raw sessions`)}</ToneChip>
          <span>{t(`${totals?.segments ?? 0} 分片`, `${totals?.segments ?? 0} segments`)}</span>
          <span className="text-faint-foreground">·</span>
          <span>
            {totals && totals.ciphertext_bytes > 0 && totals.ciphertext_bytes < totals.plain_bytes
              ? t(
                  `${formatBytes(totals.ciphertext_bytes)} 密文 / ${formatBytes(totals.plain_bytes)} 原文`,
                  `${formatBytes(totals.ciphertext_bytes)} stored / ${formatBytes(totals.plain_bytes)} raw`,
                )
              : formatBytes(totals?.plain_bytes ?? 0)}
          </span>
        </div>
        <div className="relative min-w-[12rem] flex-1 max-w-xs">
          <Search size={13} aria-hidden="true" className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-faint-foreground" />
          <input
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            aria-label={t("按路径、会话或任务筛选原始归档", "Filter raw archive by path, session, or job")}
            placeholder={t("按路径 / 会话 / 任务筛选…", "Filter by path, session, or job…")}
            className={cx(FIELD_INPUT, "h-8 w-full pl-8 text-caption pointer-coarse:h-10")}
          />
        </div>
        <div className="ml-auto flex items-center gap-1.5">
          {index && index.server_decrypt_key_ids.length > 0 ? (
            <ToneChip tone="ok">
              <ShieldCheck size={12} aria-hidden="true" />
              <span>{t("已复用存储密钥直读", "Storage key ready")}</span>
            </ToneChip>
          ) : archiveKey ? (
            <>
              <ToneChip tone="ok">
                <ShieldCheck size={12} aria-hidden="true" />
                <span>{t(`已本地解锁 (${archiveKey.keyId.slice(0, 8)})`, `Unlocked (${archiveKey.keyId.slice(0, 8)})`)}</span>
              </ToneChip>
              <Button onClick={handleLock} title={t("清除浏览器本地密钥", "Lock & clear local key")}>
                <Lock size={13} aria-hidden="true" />
                <span>{t("锁定", "Lock")}</span>
              </Button>
            </>
          ) : (
            <ToneChip tone="warn">
              <Lock size={12} aria-hidden="true" />
              <span>{t("SRW1 端到端加密", "SRW1 E2EE")}</span>
            </ToneChip>
          )}
          <Button
            onClick={() => setReloadTick((n) => n + 1)}
            title={t("刷新归档索引", "Refresh archive index")}
            className="pointer-coarse:min-w-10 justify-center"
          >
            <RefreshCw size={13} aria-hidden="true" />
            <span className="sr-only">{t("刷新归档索引", "Refresh archive index")}</span>
          </Button>
        </div>
      </div>

      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-surface-border bg-surface/60 px-4 py-1.5">
        <FilterChips label={t("节点", "Nodes")} options={nodeOptions} value={node} onChange={setNode} />
        <FilterChips label={t("来源", "Sources")} options={sourceOptions} value={source} onChange={setSource} />
      </div>

      {indexError && <div className="p-3"><NoticeBanner tone="fail">{indexError}</NoticeBanner></div>}

      <div className="flex min-h-0 min-w-0 flex-1 flex-col md:flex-row">
        <aside
          className={cx(
            "shrink-0 flex-col overflow-y-auto border-b border-surface-border bg-surface md:flex md:max-h-none md:w-80 md:border-b-0 md:border-r lg:w-96",
            selected && mobileDetailFocused ? "hidden md:flex" : "flex max-h-36 md:max-h-none",
          )}
        >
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
                  onClick={() => {
                    setSelected(s);
                    setMobileDetailFocused(true);
                  }}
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
                    <span>
                      {s.ciphertext_bytes > 0 && s.ciphertext_bytes < s.plain_bytes
                        ? `${formatBytes(s.ciphertext_bytes)} / ${formatBytes(s.plain_bytes)}`
                        : formatBytes(s.plain_bytes)}
                    </span>
                    <span>·</span>
                    <span>{t(`${s.segment_count} 分片`, `${s.segment_count} segs`)}</span>
                    {s.job_id && <span className="truncate font-mono text-faint-foreground">{s.job_id}</span>}
                  </div>
                </button>
              );
            })
          )}
        </aside>

        <section className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
          {!selected ? (
            <div className="grid flex-1 place-items-center p-6">
              <EmptyState title={t("选择一个归档会话以本地解密查看", "Select an archived session to decrypt locally")} />
            </div>
          ) : (
            <>
              {mobileDetailFocused && (
                <div className="flex shrink-0 items-center border-b border-surface-border bg-inset/50 px-3 py-1.5 md:hidden">
                  <button
                    type="button"
                    onClick={() => setMobileDetailFocused(false)}
                    className={cx(
                      "inline-flex min-h-9 items-center gap-1 rounded-control px-2 text-caption font-medium text-foreground hover:bg-surface-hover pointer-coarse:min-h-10",
                      FOCUS_RING,
                    )}
                  >
                    <ArrowLeft size={13} aria-hidden="true" />
                    <span>{t(`显示会话列表 (${index?.sessions.length ?? 0})`, `Sessions (${index?.sessions.length ?? 0})`)}</span>
                  </button>
                </div>
              )}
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
