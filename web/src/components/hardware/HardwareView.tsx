import { useEffect, useMemo, useRef, useState } from "react";
import { Activity, Coins, Cpu, HardDrive, MemoryStick, Server, SquareTerminal } from "lucide-react";

import { terminalMachine as parseTerminalMachine } from "../../terminalGeometry";
import { compareTerminalListOrder } from "../../agentRoster";
import type { DiscoveredTerminal } from "../../agentRuntime";
import { peekApi, readApi } from "../../api";
import { fetchMissionsSummary, normalizeMissions, type Missions } from "../../missions";
import { peekHome } from "../../homeApi";
import type { HomeNodeSummary } from "../../homeModel";
import { deriveLinkTone, sanitizeLinkError } from "../../linkHealth";
import { hashFor } from "../../navigation";
import { useStorePoll } from "../../storePoll";
import {
  HARDWARE_WINDOWS,
  fetchHardware,
  peekHardware,
  formatCompactTokens,
  formatMemBytes,
  hardwareScopeMatches,
  hardwareUrl,
  normalizeHardware,
  usedOfTotalText,
  type HardwareNode,
  type HardwareResponse,
  type HardwareWindow,
} from "../../hardware";
import { fetchFleet, peekFleet, type Fleet, type FleetHealth } from "../../fleet";
import { storageBreakdown } from "../../resources";
import { formatPct, relativeTime } from "../../format";
import { stripTerminalMachine, terminalCarrierLabel } from "../agents/agentConsoleHelpers";
import { useGlobalAgentsPoll } from "../agents/terminalPrimitives";
import { SegmentedControl } from "../aui/kit";
import {
  CAPS_LABEL,
  Card,
  CardHeader,
  FOCUS_RING,
  LinkHealthBadge,
  LiveStatus,
  NoticeBanner,
  PageShell,
  StatTile,
  cx,
  tr,
  useLinkHealth,
  useLocale,
  useNow,
  type Locale,
} from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";
import { HardwareTopologyMap } from "./HardwareTopologyMap";
import { HostPressureAgentsContext, HostPressureBanner } from "./HostPressureBanner";
import { Meter, NodeFleetSection, SeenAgo, nodeStateLabel, stateTone } from "./NodeFleetSection";
import { TelemetryChart } from "./TelemetryChart";
import { isInactiveNode, profileNodes } from "./hardwareProfile";

const POLL_MS = 15_000;
const INSET_CHIP =
  "shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline";
const ACTIVE_REMOTE_STATES = new Set(["queued", "leased", "result_pending"]);

interface ActiveRemoteJob {
  kind: "gate" | "agent";
  job: string;
  state: string;
  node: string | null;
  missionId: number | null;
  label: string;
}

function LiveHostPressureBanner(p: {
  nodes: readonly HardwareNode[];
  locale: Locale;
  canMutate: boolean;
}) {
  const now = useNow(1_000);
  return <HostPressureBanner nodes={p.nodes} now={now} locale={p.locale} canMutate={p.canMutate} />;
}

function readNodeFromHash(): string | null {
  try {
    if (typeof window === "undefined") return null;
    const q = window.location.hash.indexOf("?");
    return (
      (q >= 0 ? new URLSearchParams(window.location.hash.slice(q + 1)).get("node")?.trim() : null) ||
      null
    );
  } catch {
    return null;
  }
}

const stepWords = (stepMs: number, locale: Locale): string => {
  const m = Math.round(stepMs / 60_000);
  return m < 60
    ? tr(locale, `每 ${m} 分钟`, `${m}-min buckets`)
    : tr(locale, `每 ${Math.round(m / 6) / 10} 小时`, `${Math.round(m / 6) / 10}-h buckets`);
};

const Pair = ({ label, value }: { label: string; value: string }) => (
  <span className="inline-flex min-w-0 items-baseline gap-1">
    <span className="shrink-0 text-faint-foreground">{label}</span>
    <span className="tnum truncate text-foreground" title={value}>{value}</span>
  </span>
);

const terminalMachine = (t: DiscoveredTerminal): string | null =>
  t.machine ?? parseTerminalMachine(t.address);

function collectActiveRemoteJobs(
  missions: Missions | null,
  terminals: readonly DiscoveredTerminal[] | null,
): ActiveRemoteJob[] {
  if (!missions) return [];
  const covered = new Set((terminals ?? []).map((t) => t.labels?.["spawn_job_id"]).filter(Boolean));
  const out: ActiveRemoteJob[] = [];
  for (const m of missions.missions) {
    const mName = m.mission_name ?? m.text ?? (m.id !== null ? `M${m.id}` : "");
    for (const task of m.tasks) {
      const label = [
        m.id !== null ? `M${m.id}` : null,
        task.id !== null ? `T${task.id}` : null,
        task.label ?? mName,
      ]
        .filter(Boolean)
        .join(" · ");
      for (const [kind, ref] of [
        ["gate", task.remote?.gate],
        ["agent", task.remote?.agent],
      ] as const) {
        if (!ref || !ACTIVE_REMOTE_STATES.has(ref.state) || covered.has(ref.job)) continue;
        covered.add(ref.job);
        out.push({ kind, job: ref.job, state: ref.state, node: ref.node, missionId: m.id, label });
      }
    }
  }
  return out;
}

const remoteJobStateText = (state: string, locale: Locale): string =>
  state === "queued"
    ? tr(locale, "排队中", "queued")
    : state === "leased"
      ? tr(locale, "运行中", "leased")
      : state === "result_pending"
        ? tr(locale, "上报中", "finishing")
        : state;

export async function warmHardware(): Promise<void> {
  await fetchHardware(new AbortController().signal);
}

const warmedAt = new Map<string, number>();
function warmUrl(url: string): void {
  const now = Date.now();
  if (now - (warmedAt.get(url) ?? 0) < 10_000) return;
  warmedAt.set(url, now);
  readApi(url, new AbortController().signal, normalizeHardware).catch(() => warmedAt.delete(url));
}

function HardwareBootstrap(p: {
  nodes: HomeNodeSummary[];
  selectedNode: string | null;
  error: string | null;
  onPick: (name: string) => void;
  onWarm: (name: string) => void;
}) {
  const { nodes, selectedNode, error, onPick, onWarm } = p;
  const { locale, t } = useLocale();
  const linkTone = deriveLinkTone(useLinkHealth());
  const safeError = sanitizeLinkError(error);
  return (
    <Loading
      label={t("正在加载硬件遥测…", "Loading hardware telemetry…")}
      className="flex min-w-0 flex-col gap-4"
    >
      {(safeError || linkTone !== "live") && (
        <NoticeBanner
          tone={safeError ? "fail" : "warn"}
          role={safeError ? "alert" : "status"}
          className="rounded-card px-3.5 py-2.5"
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span>
              {safeError
                ? t(`无法获取硬件遥测明细：${safeError}`, `Could not read hardware telemetry: ${safeError}`)
                : nodes.length > 0
                  ? t(
                      "网络同步较慢，已先基于控制面快照展示已知节点状态：",
                      "Network sync is slow; showing known cluster nodes from control-plane cache:",
                    )
                  : t("正在建立硬件遥测通道，请稍候…", "Connecting to hardware telemetry…")}
            </span>
            <LinkHealthBadge compact />
          </div>
        </NoticeBanner>
      )}
      <div className="grid grid-cols-1 gap-3 min-[480px]:grid-cols-2 xl:grid-cols-4">
        {[0, 1, 2, 3].map((i) => (
          <Skeleton key={i} width="100%" height={106} radius={12} />
        ))}
      </div>
      <Skeleton width="100%" height={240} radius={12} />
      {nodes.length > 0 ? (
        <section aria-label={t("已知节点（预载）", "Known nodes (bootstrap)")} className="flex min-w-0 flex-col gap-2">
          <div className={cx("px-1", CAPS_LABEL)}>
            {t("已发现节点（实时指标加载中…）", "Known nodes (loading full metrics…)")}
          </div>
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3 [&>*]:min-w-0">
            {nodes.map((node) => {
              const [toneText, toneDot] = stateTone(node.state);
              const selected = selectedNode === node.name;
              return (
                <button
                  key={node.name}
                  type="button"
                  aria-pressed={selected}
                  onClick={() => onPick(node.name)}
                  onPointerEnter={() => onWarm(node.name)}
                  className={cx(
                    "flex min-w-0 flex-col gap-3 rounded-card bg-surface p-4 text-left text-caption shadow-card transition-colors hover:bg-surface-hover",
                    selected && "ring-2 ring-accent",
                  )}
                >
                  <div className="flex min-w-0 items-center justify-between gap-2">
                    <span className="truncate text-label font-semibold text-foreground" title={node.name}>{node.name}</span>
                    <span className={cx("inline-flex items-center gap-1 font-medium", toneText)}>
                      <span aria-hidden="true" className={cx("size-1.5 rounded-full", toneDot)} />
                      {nodeStateLabel(node.state, locale)}
                    </span>
                  </div>
                  <div className="space-y-1.5">
                    <Skeleton width="100%" height={8} radius={999} />
                    <Skeleton width="100%" height={8} radius={999} />
                  </div>
                  <div className="flex items-center justify-between text-micro text-faint-foreground">
                    <span>{node.kind === "control_plane" ? t("控制面", "Control plane") : t("工作节点", "Worker")}</span>
                    <span className="tnum">
                      {t("心跳", "seen")} <SeenAgo ms={node.last_seen_ms} locale={locale} />
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        </section>
      ) : (
        <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
          {[0, 1, 2].map((i) => (
            <Skeleton key={i} width="100%" height={220} radius={12} />
          ))}
        </div>
      )}
    </Loading>
  );
}

export function StorageBreakdownCard({ health }: { health: FleetHealth | null }) {
  const { locale, t } = useLocale();
  const now = useNow(60_000);
  const s = health?.storage ? storageBreakdown(health.storage, health.backups) : null;
  const ws = s?.workspaces ?? null;
  const ago = (ms: number | null) => (ms !== null ? relativeTime(ms, locale, now) : t("无记录", "never"));
  const row = (label: string, value: string, warn = false) => (
    <div key={label} className="flex items-baseline justify-between gap-2">
      <span className="min-w-0 truncate text-muted-foreground">{label}</span>
      <span className={cx("tnum shrink-0", warn ? "text-warning" : "text-foreground")}>{value}</span>
    </div>
  );
  const topList = (items: Array<{ name: string; bytes: number }>, testId: string) =>
    items.length > 0 && (
      <ul className="space-y-1" data-testid={testId}>
        {items.map((it) => (
          <li key={it.name} className="flex items-baseline justify-between gap-2 text-micro">
            <span className="min-w-0 truncate font-mono text-foreground" title={it.name}>{it.name}</span>
            <span className="tnum shrink-0 text-muted-foreground">{formatMemBytes(it.bytes)}</span>
          </li>
        ))}
      </ul>
    );
  return (
    <Card data-testid="storage-breakdown-card">
      <CardHeader icon={<HardDrive size={14} />} title={t("存储明细", "Storage breakdown")}
        meta={s && <span className="tnum">{t("磁盘可用", "Free")} {formatMemBytes(s.freeBytes)}</span>} />
      {!s ? (
        <p className="px-4 py-3 text-caption text-muted-foreground">{t("存储统计尚未上报", "Storage metrics have not been reported yet.")}</p>
      ) : (
        <div className="grid grid-cols-1 gap-4 px-4 py-3 text-caption md:grid-cols-3 [&>section]:min-w-0">
          <section aria-label={t("PostgreSQL 大表排行", "PostgreSQL largest tables")}>
            <p className="mb-2 flex justify-between font-medium text-muted-foreground">PostgreSQL Top 5 <span className="tnum text-foreground">{formatMemBytes(s.pgBytes)}</span></p>
            {topList(s.topTables, "storage-pg-tables") || <p className="text-micro text-faint-foreground">{t("暂无表大小统计", "No table sizes reported")}</p>}
          </section>
          <section aria-label={t("工作区磁盘分解", "Workspace breakdown")}>
            <p className="mb-2 flex justify-between font-medium text-muted-foreground">
              {t("工作区", "Workspaces")}{ws?.count != null && ` · ${ws.count}`} <span className="tnum text-foreground">{formatMemBytes(ws?.totalBytes)}</span>
            </p>
            {ws?.repoBytes != null && (
              <p className="tnum mb-2 text-micro text-muted-foreground">
                {t("代码", "repo")} {formatMemBytes(ws.repoBytes)} · git {formatMemBytes(ws.gitBytes)} · {t("缓存", "cache")} {formatMemBytes(ws.buildCacheBytes)}
              </p>
            )}
            {(ws && topList(ws.top, "storage-workspace-top")) ||
              <p className="text-micro text-faint-foreground">{ws ? t("仅目录总量", "Directory total only") : t("未配置工作区目录", "No workspace root configured")}</p>}
          </section>
          <section aria-label={t("存储续航与备份", "Storage runway and backups")} className="space-y-1.5">
            {row(t("磁盘续航", "Disk runway"), s.daysLeft !== null ? t(`约 ${Math.round(s.daysLeft)} 天`, `~${Math.round(s.daysLeft)} days`) : "—", s.daysLeft !== null && s.daysLeft < 14)}
            {s.growthBytesPerDay !== null && row(t("持续增长", "Persistent growth"), `${formatMemBytes(s.growthBytesPerDay)}/d`)}
            <div className="border-t border-surface-border pt-1.5 text-micro" data-testid="storage-backups">
              {row(t("Dump 备份", "Dump backup"), ago(s.dumpAtMs))}
              {row("Bundle", ago(s.bundleAtMs))}
            </div>
          </section>
        </div>
      )}
    </Card>
  );
}

export function HardwareView({
  initialNode,
  onSelectNode,
  readOnly = false,
}: { initialNode?: string | null; onSelectNode?: (node: string | null) => void; readOnly?: boolean } = {}) {
  const { locale, t } = useLocale();
  const [windowSpan, setWindowSpan] = useState<HardwareWindow>("24h");
  const [selectedNode, setSelectedNode] = useState<string | null>(() => initialNode ?? readNodeFromHash());
  const prevInitialNodeRef = useRef<string | null | undefined>(initialNode);
  useEffect(() => {
    if (initialNode !== undefined && initialNode !== prevInitialNodeRef.current) {
      prevInitialNodeRef.current = initialNode;
      setSelectedNode(initialNode);
    }
  }, [initialNode]);

  const poll = useStorePoll<HardwareResponse>(
    `hardware:${windowSpan}:${selectedNode ?? "all"}`,
    (signal) => fetchHardware(signal, windowSpan, selectedNode),
    POLL_MS,
    {
      live: ["nodes"],
      initial: () => peekHardware(windowSpan, selectedNode),
    },
  );
  const agentsPoll = useGlobalAgentsPoll("hardware:agents", true);
  const fleetPoll = useStorePoll<Fleet>("fleet", fetchFleet, 60_000, { initial: peekFleet });
  const missionsPoll = useStorePoll<Missions>("hardware:missions", fetchMissionsSummary, POLL_MS, {
    initial: () => peekApi("/api/missions?summary=1", normalizeMissions),
  });
  const remoteJobs = useMemo(
    () => collectActiveRemoteJobs(missionsPoll.data, agentsPoll.data),
    [missionsPoll.data, agentsPoll.data],
  );
  const homeBootstrapNodes = useMemo(
    () => (poll.data ? [] : (peekHome()?.cluster.nodes ?? [])),
    [poll.data, poll.error],
  );
  const [shown, setShown] = useState<HardwareResponse | null>(null);
  useEffect(() => {
    if (poll.data && hardwareScopeMatches(poll.data, windowSpan, selectedNode)) setShown(poll.data);
  }, [poll.data, windowSpan, selectedNode]);
  const shownMatchesScope =
    shown !== null && hardwareScopeMatches(shown, windowSpan, selectedNode);
  const data = poll.data ?? (shownMatchesScope ? shown : null);
  const switching = poll.data === null && shownMatchesScope;

  const pick = (name: string | null) => {
    const next = name === null || selectedNode === name ? null : name;
    setSelectedNode(next);
    if (onSelectNode) onSelectNode(next);
    else if (typeof window !== "undefined") {
      const nextHash = next ? `#/hardware?node=${encodeURIComponent(next)}` : "#/hardware";
      if (window.location.hash !== nextHash) window.history.replaceState(null, "", nextHash);
    }
  };
  const warmScope = (name: string | null) =>
    warmUrl(hardwareUrl(windowSpan, name === null || selectedNode === name ? null : name));
  const scopeLoaded = poll.data !== null;
  useEffect(() => {
    if (!scopeLoaded) return;
    const timer = window.setTimeout(() => {
      for (const w of HARDWARE_WINDOWS) if (w !== windowSpan) warmUrl(hardwareUrl(w, selectedNode));
    }, 400);
    return () => window.clearTimeout(timer);
  }, [scopeLoaded, windowSpan, selectedNode]);

  const workloadRows = useMemo(
    () =>
      agentsPoll.data
        ? [
            ...(selectedNode
              ? agentsPoll.data.filter((item) => terminalMachine(item) === selectedNode)
              : agentsPoll.data),
          ].sort(compareTerminalListOrder)
        : null,
    [agentsPoll.data, selectedNode],
  );
  const scopedJobs = useMemo(
    () => (selectedNode === null ? remoteJobs : remoteJobs.filter((j) => j.node === selectedNode)),
    [remoteJobs, selectedNode],
  );
  const liveCount = (workloadRows ? workloadRows.filter((item) => item.state.state === "live").length : 0) + scopedJobs.length;
  const totalCount = (workloadRows?.length ?? 0) + scopedJobs.length;
  const workloadLoading = workloadRows === null && scopedJobs.length === 0;
  const rowLinkCls = cx(
    "flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 px-4 py-2 text-caption transition-colors hover:bg-surface-hover",
    FOCUS_RING,
  );
  const nodeProfiles = useMemo(() => (data ? profileNodes(data.nodes, locale) : []), [data, locale]);
  const scopeNodes = data
    ? nodeProfiles.filter((p) => !p.inactive || p.node.name === selectedNode).map((p) => p.node)
    : homeBootstrapNodes.filter((n) => !isInactiveNode(n) || n.name === selectedNode);
  const scopeOptions: Array<{ name: string | null; label: string }> =
    scopeNodes.length > 0
      ? [{ name: null, label: t("全部节点", "All nodes") }, ...scopeNodes.map((n) => ({ name: n.name, label: n.name }))]
      : [];
  const scopedNodes = data
    ? data.selected_node !== null
      ? data.nodes.filter((n) => n.name === data.selected_node)
      : data.nodes.filter((n) => n.state !== "standby" && n.state !== "revoked")
    : [];
  const memReported = scopedNodes.filter((n) => n.mem_total_bytes !== null && n.mem_total_bytes > 0).length;
  const partialMem = Boolean(
    data && data.selected_node === null && scopedNodes.length > 0 && memReported < scopedNodes.length,
  );
  const selectedMemMissing = Boolean(
    data &&
      data.selected_node !== null &&
      scopedNodes.length > 0 &&
      scopedNodes.every((n) => n.mem_total_bytes === null),
  );
  const coverageNote = data
    ? data.selected_node !== null
      ? selectedMemMissing
        ? t(`${data.selected_node} · 内存未上报`, `${data.selected_node} · memory unreported`)
        : t(`核与内存：仅 ${data.selected_node}`, `Cores & memory: ${data.selected_node} only`)
      : partialMem
        ? memReported === 0
          ? t("内存：未上报", "Memory: unreported")
          : data.summary.standby_nodes > 0
            ? t(
                `内存已上报 ${memReported}/${scopedNodes.length}（含 ${data.summary.standby_nodes} 台冷备）`,
                `Memory reported ${memReported}/${scopedNodes.length} (${data.summary.standby_nodes} standby)`,
              )
            : t(
                `内存已上报 ${memReported}/${scopedNodes.length}（部分节点未上报）`,
                `Memory reported ${memReported}/${scopedNodes.length} (partial)`,
              )
        : data.summary.standby_nodes > 0
          ? t(
              `核与内存：活跃节点合计（含 ${data.summary.standby_nodes} 台冷备）`,
              `Active nodes total (${data.summary.standby_nodes} cold standby)`,
            )
          : t("核与内存：全部节点合计", "Cores & memory: all nodes")
    : "";
  const trendMeta = data
    ? `${data.selected_node ?? t("全部节点", "All nodes")} · ${t(`近 ${data.window}`, `last ${data.window}`)} · ${stepWords(data.step_ms, locale)}`
    : "";

  return (
    <PageShell
      title={t("硬件监控", "Hardware")}
      bodyClassName="p-4 sm:p-5"
      actions={
        <>
          {scopeOptions.length > 1 && (
            <div
              role="group"
              aria-label={t("节点范围", "Node scope")}
              className="flex min-w-0 max-w-full flex-wrap items-center gap-0.5 rounded-[18px] bg-inset p-0.5 shadow-hairline"
            >
              {scopeOptions.map((opt) => {
                const on = selectedNode === opt.name;
                return (
                  <button
                    key={opt.name ?? "__all__"}
                    type="button"
                    aria-pressed={on}
                    onClick={() => pick(opt.name)}
                    onPointerEnter={() => warmScope(opt.name)}
                    onFocus={() => warmScope(opt.name)}
                    className={cx(
                      "inline-flex h-7 min-w-0 max-w-[12rem] items-center rounded-full px-2.5 text-caption font-medium pointer-coarse:h-11",
                      "transition-[color,background-color,box-shadow] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring",
                      on
                        ? "bg-surface text-foreground shadow-btn"
                        : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                    )}
                  >
                    <span className="truncate" title={opt.label}>{opt.label}</span>
                  </button>
                );
              })}
            </div>
          )}
          <div className="inline-flex shrink-0 pointer-coarse:[&_[role=radio]]:min-w-11! pointer-coarse:[&_[role=radio]]:min-h-11! [&_[role=radio]_[aria-hidden='true']]:invisible! [&_[role=radio][data-active]_span]:opacity-100! [&_[role=radio][data-active]_span]:font-semibold!">
            <SegmentedControl
              size="sm"
              aria-label={t("时间窗", "Time window")}
              value={windowSpan}
              onChange={setWindowSpan}
              options={HARDWARE_WINDOWS.map((w) => ({ value: w, label: w, ariaLabel: w }))}
            />
          </div>
          <LinkHealthBadge compact />
          <LiveStatus
            error={sanitizeLinkError(poll.error)}
            label={
              data
                ? data.summary.standby_nodes > 0
                  ? t(
                      `${data.summary.live_nodes}/${data.summary.total_nodes} 在线 · ${data.summary.standby_nodes} 冷备`,
                      `${data.summary.live_nodes}/${data.summary.total_nodes} live · ${data.summary.standby_nodes} standby`,
                    )
                  : t(`${data.summary.live_nodes}/${data.summary.total_nodes} 在线`, `${data.summary.live_nodes}/${data.summary.total_nodes} live`)
                : homeBootstrapNodes.length > 0
                  ? t(`预载 ${homeBootstrapNodes.length} 节点`, `${homeBootstrapNodes.length} known`)
                  : t("连接中", "Connecting")
            }
          />
        </>
      }
    >
      {data ? (
        <div aria-busy={switching} className="mx-auto flex max-w-[1440px] min-w-0 flex-col gap-4">
          <HostPressureAgentsContext.Provider value={agentsPoll.data ?? []}>
            <LiveHostPressureBanner nodes={data.nodes} locale={locale} canMutate={!readOnly} />
          </HostPressureAgentsContext.Provider>
          <div className="grid grid-cols-2 gap-3 xl:grid-cols-4 [&>*]:min-w-0">
            <StatTile
              icon={<Cpu size={12} />}
              label={t("CPU 使用率", "CPU Usage")}
              value={formatPct(data.summary.current_cpu_pct)}
              sub={
                <>
                  <Meter pct={data.summary.current_cpu_pct} peak={data.summary.peak_cpu_pct} tone="cpu" />
                  <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5">
                    <Pair label={t("均值", "avg")} value={formatPct(data.summary.avg_cpu_pct)} />
                    <Pair label={t("峰值", "peak")} value={formatPct(data.summary.peak_cpu_pct)} />
                  </div>
                </>
              }
            />
            <StatTile
              icon={<MemoryStick size={12} />}
              label={t("内存占用", "Memory")}
              value={formatPct(data.summary.current_mem_used_pct)}
              sub={
                <>
                  <Meter pct={data.summary.current_mem_used_pct} peak={data.summary.peak_mem_used_pct} tone="mem" />
                  <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5">
                    <span className="tnum text-foreground">
                      {selectedMemMissing || (partialMem && memReported === 0)
                        ? t("未上报", "unreported")
                        : usedOfTotalText(
                            data.summary.total_mem_bytes > 0 ? data.summary.used_mem_bytes : null,
                            data.summary.total_mem_bytes > 0 ? data.summary.total_mem_bytes : null,
                          )}
                    </span>
                    <Pair label={t("峰值", "peak")} value={formatPct(data.summary.peak_mem_used_pct)} />
                    {partialMem && memReported > 0 && (
                      <span className="tnum text-micro text-warning">
                        {t(`已上报 ${memReported}/${scopedNodes.length}`, `${memReported}/${scopedNodes.length} reported`)}
                      </span>
                    )}
                  </div>
                </>
              }
            />
            <StatTile
              icon={<Coins size={12} />}
              label={
                data.selected_node !== null
                  ? t("窗口 Token（全集群）", "Window Tokens (Fleet)")
                  : t("窗口 Token", "Window Tokens")
              }
              value={formatCompactTokens(data.summary.total_tokens)}
              unit={`$${data.summary.total_usd.toFixed(2)}`}
              sub={
                <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5">
                  <Pair label={t("输入", "in")} value={formatCompactTokens(data.summary.input_tokens)} />
                  <Pair label={t("输出", "out")} value={formatCompactTokens(data.summary.output_tokens)} />
                  <Pair label={t("缓存", "cache")} value={formatCompactTokens(data.summary.cache_tokens)} />
                </div>
              }
            />
            <StatTile
              icon={<Server size={12} />}
              label={t("在线节点 / 算力池", "Fleet Capacity")}
              value={`${data.summary.live_nodes} / ${data.summary.total_nodes}`}
              unit={t("在线", "live")}
              sub={
                <>
                  <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5">
                    <Pair label={t("核", "cores")} value={data.summary.total_cores > 0 ? String(data.summary.total_cores) : "—"} />
                    <Pair
                      label={t("内存", "mem")}
                      value={
                        selectedMemMissing
                          ? t("未上报", "unreported")
                          : data.summary.total_mem_bytes > 0
                            ? formatMemBytes(data.summary.total_mem_bytes)
                            : "—"
                      }
                    />
                    {data.summary.total_disk_bytes > 0 && (
                      <Pair
                        label={t("磁盘", "disk")}
                        value={
                          data.summary.free_disk_bytes > 0
                            ? `${formatMemBytes(data.summary.free_disk_bytes)} / ${formatMemBytes(data.summary.total_disk_bytes)}`
                            : formatMemBytes(data.summary.total_disk_bytes)
                        }
                      />
                    )}
                  </div>
                  <span className="truncate text-micro text-faint-foreground" title={coverageNote}>
                    {coverageNote}
                  </span>
                </>
              }
            />
          </div>

          <HardwareTopologyMap
            profiles={nodeProfiles}
            selectedNode={selectedNode}
            locale={locale}
            onPick={pick}
            onWarm={warmScope}
          />

          <NodeFleetSection
            profiles={nodeProfiles}
            selectedNode={selectedNode}
            locale={locale}
            onPick={pick}
            onWarm={warmScope}
          />

          <Card>
            <CardHeader
              icon={<Activity size={14} />}
              title={t("CPU · 内存 · Token 趋势", "CPU · Memory · Tokens")}
              meta={
                <span className="tnum flex min-w-0 items-center gap-1.5">
                  {switching && (
                    <span aria-hidden="true" className="inline-block size-1.5 shrink-0 animate-spawn-pulse rounded-full bg-info" />
                  )}
                  <span className="min-w-0 truncate" title={trendMeta}>
                    {trendMeta}
                  </span>
                </span>
              }
            />
            <div className="px-3 pb-3 pt-3 sm:px-4">
              <TelemetryChart
                series={data.series}
                window={data.window}
                stepMs={data.step_ms}
                locale={locale}
                tokensScope={data.tokens_scope}
                selectedNode={data.selected_node}
              />
            </div>
          </Card>

          <StorageBreakdownCard health={fleetPoll.data?.health ?? null} />

          {!workloadLoading && totalCount === 0 ? (
            <Card className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-caption text-muted-foreground">
              <span className="flex items-center gap-2">
                <SquareTerminal size={14} className="shrink-0 text-faint-foreground" aria-hidden="true" />
                <span>{t("算力节点实时运行面：当前节点暂无活跃终端或远端作业", "Compute live workloads: no live terminals or remote jobs")}</span>
              </span>
              <span className="tnum text-micro text-faint-foreground">
                {selectedNode ?? t("全部节点", "All nodes")} · 0/0
              </span>
            </Card>
          ) : (
            <Card>
              <CardHeader
                icon={<SquareTerminal size={14} />}
                title={t("算力节点实时运行面", "Compute node live workloads")}
                meta={
                  <span className="tnum">
                    {selectedNode ?? t("全部节点", "All nodes")}
                    {!workloadLoading && ` · ${t(`${liveCount}/${totalCount} 活跃`, `${liveCount}/${totalCount} live`)}`}
                  </span>
                }
              />
              {workloadLoading ? (
                <p className="px-4 py-3 text-caption text-faint-foreground">
                  {t("正在读取算力节点终端与进程…", "Loading node terminals & processes…")}
                </p>
              ) : (
              <ul className="divide-y divide-surface-border">
                {(workloadRows ?? []).map((item) => {
                  const machine = terminalMachine(item);
                  const live = item.state.state === "live";
                  const jobId = item.labels?.["spawn_job_id"] ?? null;
                  const localName = stripTerminalMachine(item.address, machine);
                  return (
                    <li key={item.address}>
                      <a
                        href={hashFor({ view: "agents", detail: item.address })}
                        title={item.cwd ? `${item.address} · ${item.cwd}` : item.address}
                        className={rowLinkCls}
                      >
                        <span aria-hidden="true" className={cx("size-1.5 shrink-0 rounded-full", live ? "bg-ok-mark" : "bg-idle-mark")} />
                        {selectedNode === null && machine && <span className={INSET_CHIP}>{machine}</span>}
                        <span className="shrink-0 font-mono font-medium text-foreground">{localName}</span>
                        <span className={INSET_CHIP}>
                          {terminalCarrierLabel(item, locale) ?? (localName.startsWith("proc-") ? t("进程", "process") : "PTY")}
                        </span>
                        {item.agent && <span className="shrink-0 font-mono text-micro text-foreground">{item.agent}</span>}
                        <span className={cx("shrink-0 text-micro", live ? "text-success" : "text-muted-foreground")}>
                          {live ? t("运行中", "live") : t("已退出", "exited")}
                        </span>
                        {jobId && <span className={cx(INSET_CHIP, "max-w-[14rem] truncate text-faint-foreground")}>{jobId}</span>}
                        {item.cwd && <span className="min-w-0 flex-1 truncate font-mono text-micro text-faint-foreground">{item.cwd}</span>}
                      </a>
                    </li>
                  );
                })}
                {scopedJobs.map((job) => (
                  <li key={`remote:${job.job}`}>
                    <a
                      href={job.missionId !== null ? `#/missions?mission=${job.missionId}` : "#/missions"}
                      data-remote-job-row={job.job}
                      title={job.label ? `${job.job} · ${job.label}` : job.job}
                      className={rowLinkCls}
                    >
                      <span
                        aria-hidden="true"
                        className={cx("size-1.5 shrink-0 rounded-full", job.state === "queued" ? "bg-wait-mark" : "bg-ok-mark")}
                      />
                      {selectedNode === null && job.node && <span className={INSET_CHIP}>{job.node}</span>}
                      <span className="shrink-0 font-mono font-medium text-foreground">{job.job}</span>
                      <span className={INSET_CHIP}>{job.kind}</span>
                      <span className={cx("shrink-0 text-micro", job.state === "queued" ? "text-warning" : "text-success")}>
                        {remoteJobStateText(job.state, locale)}
                      </span>
                      {job.label && <span className="min-w-0 flex-1 truncate text-micro text-faint-foreground">{job.label}</span>}
                    </a>
                  </li>
                ))}
              </ul>
            )}
          </Card>
          )}
        </div>
      ) : (
        <HardwareBootstrap
          nodes={homeBootstrapNodes}
          selectedNode={selectedNode}
          error={sanitizeLinkError(poll.error)}
          onPick={pick}
          onWarm={warmScope}
        />
      )}
    </PageShell>
  );
}
