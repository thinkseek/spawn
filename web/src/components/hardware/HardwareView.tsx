import { useEffect, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { Activity, Coins, Cpu, MemoryStick, Server, SquareTerminal } from "lucide-react";

import { compareTerminalListOrder } from "../../agentRoster";
import type { DiscoveredTerminal } from "../../agentRuntime";
import { fetchGlobalAgents, peekGlobalAgents } from "../../agentRuntimeApi";
import { peekApi, readApi } from "../../api";
import { fetchMissionsSummary, normalizeMissions, type Missions } from "../../missions";
import { peekHome } from "../../homeApi";
import type { HomeNodeSummary } from "../../homeModel";
import { deriveLinkTone, sanitizeLinkError } from "../../linkHealth";
import { useStorePoll } from "../../storePoll";
import {
  HARDWARE_WINDOWS,
  diskSpace,
  formatCompactTokens,
  formatMemBytes,
  formatPct,
  hardwareUrl,
  normalizeHardware,
  physicalDisks,
  trafficTone,
  trafficUsedPct,
  usedOfTotalText,
  type DiskSpace,
  type HardwareNode,
  type HardwareNodeTraffic,
  type HardwareResponse,
  type HardwareWindow,
} from "../../hardware";
import { absoluteTitle } from "../../format";
import {
  nodeVersionText,
  powerText,
  rolloutText,
  rolloutTone,
  shortBuildSha,
  type NodeRollout,
  type RolloutTone,
} from "../../nodes";
import { stripTerminalMachine, terminalCarrierLabel } from "../agents/agentConsoleHelpers";
import { SegmentedControl } from "../aui/kit";
import {
  Card,
  EmptyState,
  FOCUS_RING,
  LinkHealthBadge,
  LiveStatus,
  PageHeader,
  cx,
  tr,
  useLinkHealth,
  useLocale,
  useNow,
  type Locale,
} from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";
import { HostPressureBanner } from "./HostPressureBanner";
import { TelemetryChart } from "./TelemetryChart";

const POLL_MS = 15_000;
const METER_FILL = {
  cpu: "bg-hw-cpu",
  mem: "bg-hw-mem",
  ok: "bg-info",
  warn: "bg-wait-mark",
  bad: "bg-fail-mark",
} as const;
const DASH = <span className="text-faint-foreground">—</span>;
const ROLLOUT_CHIP_TONE: Record<RolloutTone, { badge: string; dot: string; pulse: boolean }> = {
  ok: { badge: "bg-ok-tint text-success ring-success/25", dot: "bg-ok-mark", pulse: false },
  info: { badge: "bg-info-tint text-info ring-info/25", dot: "bg-info", pulse: true },
  bad: {
    badge: "bg-fail-tint text-destructive ring-destructive/25",
    dot: "bg-fail-mark",
    pulse: false,
  },
  warn: { badge: "bg-wait-tint text-warning ring-warning/25", dot: "bg-wait-mark", pulse: false },
};
const ACTIVE_REMOTE_STATES = new Set(["queued", "leased", "result_pending"]);

interface ActiveRemoteJob {
  kind: "gate" | "agent";
  job: string;
  state: string;
  node: string | null;
  missionId: number | null;
  label: string;
}

function agoText(ms: number | null, locale: Locale, now = Date.now()): string {
  if (ms === null || !Number.isFinite(ms) || ms <= 0) return tr(locale, "从未上报", "never seen");
  const s = Math.max(0, Math.floor((now - ms) / 1000));
  const [n, zh, en] =
    s < 60
      ? [s, "秒前", "s ago"]
      : s < 3600
        ? [Math.floor(s / 60), "分钟前", "m ago"]
        : s < 86_400
          ? [Math.floor(s / 3600), "小时前", "h ago"]
          : [Math.floor(s / 86_400), "天前", "d ago"];
  return tr(locale, `${n} ${zh}`, `${n}${en}`);
}

function readNodeFromHash(): string | null {
  try {
    if (typeof window === "undefined") return null;
    const q = window.location.hash.indexOf("?");
    const node =
      q >= 0 ? new URLSearchParams(window.location.hash.slice(q + 1)).get("node")?.trim() : null;
    return node || null;
  } catch {
    return null;
  }
}

function stepWords(stepMs: number, locale: Locale): string {
  const m = Math.round(stepMs / 60_000);
  return m < 60
    ? tr(locale, `每 ${m} 分钟`, `${m}-min buckets`)
    : tr(locale, `每 ${Math.round(m / 6) / 10} 小时`, `${Math.round(m / 6) / 10}-h buckets`);
}

function stateTone(state: string): { text: string; dot: string } {
  if (state === "live" || state === "active") return { text: "text-success", dot: "bg-ok-mark" };
  if (state === "lost" || state === "revoked")
    return { text: "text-destructive", dot: "bg-fail-mark" };
  if (state === "drained" || state === "degraded")
    return { text: "text-warning", dot: "bg-wait-mark" };
  return { text: "text-muted-foreground", dot: "bg-idle-mark" };
}

function Meter({
  pct,
  tone,
  peak = null,
}: {
  pct: number | null;
  tone: keyof typeof METER_FILL;
  peak?: number | null;
}) {
  const width = pct === null ? 0 : Math.max(0, Math.min(100, pct));
  return (
    <div
      className="relative h-1.5 w-full overflow-hidden rounded-full bg-inset shadow-hairline"
      aria-hidden="true"
    >
      <div
        className={cx("h-full rounded-full transition-[width] duration-500", METER_FILL[tone])}
        style={{ width: `${width}%` }}
      />
      {peak !== null && (
        <div
          className="absolute inset-y-0 w-0.5 rounded-full bg-foreground/45"
          style={{ left: `calc(${Math.max(0, Math.min(100, peak))}% - 1px)` }}
        />
      )}
    </div>
  );
}

function Kpi({
  icon,
  label,
  value,
  unit,
  children,
}: {
  icon: ReactNode;
  label: string;
  value: string;
  unit?: string;
  children: ReactNode;
}) {
  return (
    <Card className="flex min-w-0 flex-col gap-2 px-4 py-3">
      <div className="flex min-w-0 items-center gap-1.5 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
        <span className="shrink-0">{icon}</span>
        <span className="truncate">{label}</span>
      </div>
      <div className="flex min-w-0 items-baseline gap-1.5">
        <span className="tnum truncate text-[1.5rem] font-semibold leading-tight text-foreground">
          {value}
        </span>
        {unit && <span className="tnum shrink-0 text-caption text-muted-foreground">{unit}</span>}
      </div>
      <div className="flex min-w-0 flex-col gap-1.5 text-caption text-muted-foreground">
        {children}
      </div>
    </Card>
  );
}

const Pair = ({ label, value }: { label: string; value: string }) => (
  <span className="inline-flex min-w-0 items-baseline gap-1">
    <span className="shrink-0 text-faint-foreground">{label}</span>
    <span className="tnum truncate text-foreground">{value}</span>
  </span>
);

function Summary({ data, locale }: { data: HardwareResponse; locale: Locale }) {
  const s = data.summary;
  const scoped = data.selected_node !== null;
  return (
    <div className="grid grid-cols-1 gap-3 min-[480px]:grid-cols-2 xl:grid-cols-4 [&>*]:min-w-0">
      <Kpi
        icon={<Cpu size={12} />}
        label={tr(locale, "CPU 使用率", "CPU Usage")}
        value={formatPct(s.current_cpu_pct)}
      >
        <Meter pct={s.current_cpu_pct} peak={s.peak_cpu_pct} tone="cpu" />
        <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5">
          <Pair label={tr(locale, "均值", "avg")} value={formatPct(s.avg_cpu_pct)} />
          <Pair label={tr(locale, "峰值", "peak")} value={formatPct(s.peak_cpu_pct)} />
        </div>
      </Kpi>
      <Kpi
        icon={<MemoryStick size={12} />}
        label={tr(locale, "内存占用", "Memory")}
        value={formatPct(s.current_mem_used_pct)}
      >
        <Meter pct={s.current_mem_used_pct} peak={s.peak_mem_used_pct} tone="mem" />
        <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5">
          <span className="tnum text-foreground">
            {usedOfTotalText(
              s.total_mem_bytes > 0 ? s.used_mem_bytes : null,
              s.total_mem_bytes > 0 ? s.total_mem_bytes : null,
            )}
          </span>
          <Pair label={tr(locale, "峰值", "peak")} value={formatPct(s.peak_mem_used_pct)} />
        </div>
      </Kpi>
      <Kpi
        icon={<Coins size={12} />}
        label={
          scoped
            ? tr(locale, "窗口 Token（全集群）", "Window Tokens (Fleet)")
            : tr(locale, "窗口 Token", "Window Tokens")
        }
        value={formatCompactTokens(s.total_tokens)}
        unit={`$${s.total_usd.toFixed(2)}`}
      >
        <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5">
          <Pair label={tr(locale, "输入", "in")} value={formatCompactTokens(s.input_tokens)} />
          <Pair label={tr(locale, "输出", "out")} value={formatCompactTokens(s.output_tokens)} />
          <Pair label={tr(locale, "缓存", "cache")} value={formatCompactTokens(s.cache_tokens)} />
        </div>
      </Kpi>
      <Kpi
        icon={<Server size={12} />}
        label={tr(locale, "在线节点 / 算力池", "Fleet Capacity")}
        value={`${s.live_nodes} / ${s.total_nodes}`}
        unit={tr(locale, "在线", "live")}
      >
        <div className="flex min-w-0 flex-wrap gap-x-3 gap-y-0.5">
          <Pair
            label={tr(locale, "核", "cores")}
            value={s.total_cores > 0 ? String(s.total_cores) : "—"}
          />
          <Pair
            label={tr(locale, "内存", "mem")}
            value={s.total_mem_bytes > 0 ? formatMemBytes(s.total_mem_bytes) : "—"}
          />
          {s.total_disk_bytes > 0 && (
            <Pair
              label={tr(locale, "磁盘", "disk")}
              value={
                s.free_disk_bytes > 0
                  ? `${formatMemBytes(s.free_disk_bytes)} / ${formatMemBytes(s.total_disk_bytes)}`
                  : formatMemBytes(s.total_disk_bytes)
              }
            />
          )}
        </div>
        <span className="truncate text-micro text-faint-foreground">
          {scoped
            ? tr(
                locale,
                `核与内存：仅 ${data.selected_node}`,
                `Cores & memory: ${data.selected_node} only`,
              )
            : tr(locale, "核与内存：全部节点合计", "Cores & memory: all nodes")}
        </span>
      </Kpi>
    </div>
  );
}

const SpecRow = ({
  label,
  children,
  title,
}: {
  label: string;
  children: ReactNode;
  title?: string;
}) => (
  <>
    <dt className="truncate text-faint-foreground" title={title}>
      {label}
    </dt>
    <dd className="tnum min-w-0 truncate text-foreground" title={title}>
      {children}
    </dd>
  </>
);

function RolloutChip({ rollout }: { rollout: NodeRollout }) {
  const tone = ROLLOUT_CHIP_TONE[rolloutTone(rollout)];
  const label = rolloutText(rollout);
  return (
    <span
      data-rollout-state={rollout.state}
      title={label}
      className={cx(
        "inline-flex max-w-full items-center gap-1.5 rounded-chip px-1.5 py-px font-mono text-micro font-medium ring-1 ring-inset",
        tone.badge,
      )}
    >
      <span
        aria-hidden="true"
        className={cx(
          "size-1.5 shrink-0 rounded-full",
          tone.dot,
          tone.pulse && "animate-spawn-pulse",
        )}
      />
      <span className="truncate">{label}</span>
    </span>
  );
}

function spaceText(space: DiskSpace, locale: Locale): ReactNode {
  if (space === null) return DASH;
  if (space.kind === "total")
    return tr(
      locale,
      `总计 ${formatMemBytes(space.total_bytes)}`,
      `total ${formatMemBytes(space.total_bytes)}`,
    );
  const of = space.total_bytes !== null ? ` / ${formatMemBytes(space.total_bytes)}` : "";
  return tr(
    locale,
    `${formatMemBytes(space.free_bytes)} 可用${of}`,
    `${formatMemBytes(space.free_bytes)} free${of}`,
  );
}

function TrafficBlock({ t, locale }: { t: HardwareNodeTraffic; locale: Locale }) {
  const pct = trafficUsedPct(t);
  const notes: ReactNode[] = [
    t.rx_bytes !== null ? `↓ ${formatMemBytes(t.rx_bytes)}` : null,
    t.tier || null,
    t.tripped ? (
      <span key="trip" className="font-medium text-destructive">
        {tr(locale, "已熔断", "tripped")}
      </span>
    ) : null,
    t.cap_kind === "hard"
      ? tr(locale, "硬上限", "hard cap")
      : t.cap_kind === "free"
        ? tr(locale, "免费额度", "free tier")
        : null,
  ].filter(Boolean);
  return (
    <>
      <div className="mt-1 flex min-w-0 items-baseline justify-between gap-2">
        <span className="text-faint-foreground">
          {tr(locale, `月流量 (${t.month})`, `Traffic (${t.month})`)}
        </span>
        <span className="tnum truncate text-muted-foreground">
          {`↑ ${formatMemBytes(t.tx_bytes)}`}
          {t.cap_bytes !== null && ` / ${formatMemBytes(t.cap_bytes)}`}
          {t.est_usd !== null &&
            (t.cap_kind === "hard" || t.est_usd > 0) &&
            ` · $${t.est_usd.toFixed(2)}`}
        </span>
      </div>
      {pct !== null && <Meter pct={pct} tone={trafficTone(t)} />}
      {notes.length > 0 && (
        <div className="flex min-w-0 flex-wrap gap-x-1.5 text-micro text-faint-foreground">
          {notes.map((n, i) => (
            <span key={i}>
              {i > 0 && "· "}
              {n}
            </span>
          ))}
        </div>
      )}
    </>
  );
}

function NodeCard({
  node,
  selected,
  locale,
  now,
  onPick,
  onWarm,
}: {
  node: HardwareNode;
  selected: boolean;
  locale: Locale;
  now: number;
  onPick: () => void;
  onWarm: () => void;
}) {
  const tone = stateTone(node.state);
  const disk = diskSpace(node.disk_free_bytes, node.disk_total_bytes);
  const physDisks = physicalDisks(node.disks);
  const MIB = 1024 ** 2;
  const tmpfs = diskSpace(
    node.tmpfs_free_mb === null ? null : node.tmpfs_free_mb * MIB,
    node.tmpfs_total_mb === null ? null : node.tmpfs_total_mb * MIB,
  );
  const version = nodeVersionText(node);
  const sha = shortBuildSha(node.build_sha);
  const power = powerText(node);
  const archOs = [node.arch, node.os].filter(Boolean).join(" · ");
  const relay = node.kind === "relay";

  return (
    <button
      type="button"
      aria-pressed={selected}
      onClick={onPick}
      onPointerEnter={onWarm}
      onFocus={onWarm}
      title={
        selected
          ? tr(locale, "再次点击回到全部节点", "Click again for all nodes")
          : tr(locale, `只看 ${node.name} 的 CPU / 内存曲线`, `Filter the chart to ${node.name}`)
      }
      className={cx(
        "group flex min-w-0 flex-col gap-3 rounded-card bg-surface p-4 text-left text-caption " +
          "shadow-card transition-[box-shadow,background-color] hover:bg-surface-hover " +
          "focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring",
        selected && "ring-2 ring-accent",
      )}
    >
      <div className="flex min-w-0 items-start gap-3">
        <div className="flex min-w-0 flex-1 flex-col gap-1">
          <span className="truncate text-label font-semibold text-foreground" title={node.name}>
            {node.name}
          </span>
          <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
            <span className="rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline">
              {node.kind}
            </span>
            <span className={cx("inline-flex items-center gap-1 font-medium", tone.text)}>
              <span aria-hidden="true" className={cx("size-1.5 rounded-full", tone.dot)} />
              {node.state}
            </span>
            {!node.always_on && (
              <span
                title={tr(
                  locale,
                  "间歇在线（会休眠）：离线不计入集群全局异常",
                  "Intermittent (sleeps): its loss is no cluster outage",
                )}
                className="rounded-chip bg-inset px-1.5 py-px text-micro text-muted-foreground shadow-hairline"
              >
                {tr(locale, "间歇", "intermittent")}
              </span>
            )}
          </div>
        </div>
        <div className="flex shrink-0 flex-col items-end">
          <span className="tnum text-title-sm font-semibold text-foreground">
            {formatPct(node.cpu_pct)}
          </span>
          <span className="text-micro text-faint-foreground">CPU</span>
        </div>
      </div>

      <div className="flex flex-col gap-1.5">
        <div className="flex min-w-0 items-baseline justify-between gap-2">
          <span className="text-faint-foreground">CPU</span>
          <span className="tnum truncate text-muted-foreground">
            {node.load1 !== null ? `load1 ${node.load1.toFixed(2)}` : "—"}
            {node.cores !== null && ` / ${node.cores} ${tr(locale, "核", "cores")}`}
          </span>
        </div>
        <Meter pct={node.cpu_pct} tone="cpu" />
        <div className="mt-1 flex min-w-0 items-baseline justify-between gap-2">
          <span className="text-faint-foreground">{tr(locale, "内存", "Memory")}</span>
          <span className="tnum truncate text-muted-foreground">
            {usedOfTotalText(node.mem_used_bytes, node.mem_total_bytes)}
            {node.mem_available_bytes !== null &&
              tr(
                locale,
                ` · 可用 ${formatMemBytes(node.mem_available_bytes)}`,
                ` · ${formatMemBytes(node.mem_available_bytes)} avail`,
              )}
            {node.mem_used_pct !== null && ` · ${formatPct(node.mem_used_pct)}`}
          </span>
        </div>
        <Meter pct={node.mem_used_pct} tone="mem" />
        {node.traffic !== null && <TrafficBlock t={node.traffic} locale={locale} />}
      </div>

      <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1 border-t border-surface-border pt-3">
        <SpecRow label={tr(locale, "架构", "Arch / OS")}>{archOs || DASH}</SpecRow>
        <SpecRow label={tr(locale, "核心", "Cores")}>{node.cores ?? DASH}</SpecRow>
        <dt className="truncate text-faint-foreground">{tr(locale, "磁盘", "Disk")}</dt>
        <dd className="tnum min-w-0 text-foreground">
          <div className="truncate">{spaceText(disk, locale)}</div>
          {physDisks.length > 0 && (
            <ul className="mt-1 flex flex-col gap-0.5 text-micro text-muted-foreground">
              {physDisks.map((d) => (
                <li
                  key={d.mount_point}
                  className="flex min-w-0 items-baseline justify-between gap-2"
                  title={`${d.mount_point} (${d.fs_type}, ${d.role}${d.read_only ? ", ro" : ""})`}
                >
                  <span className="truncate font-mono text-faint-foreground">{d.mount_point}</span>
                  <span className="tnum shrink-0">
                    {formatMemBytes(d.avail_bytes)} / {formatMemBytes(d.total_bytes)} · {d.used_pct}
                    %
                  </span>
                </li>
              ))}
            </ul>
          )}
        </dd>
        {!(relay && tmpfs === null) && (
          <SpecRow
            label={tr(locale, "沙箱内存盘", "Sandbox tmpfs")}
            title={tr(
              locale,
              "节点配置的 Tier-0 tmpfs 沙箱配额（用于 bwrap/命名空间工作区，非宿主机总内存或 Docker）",
              "Configured Tier-0 tmpfs sandbox quota (RAM-backed workspace budget, not host RAM or Docker)",
            )}
          >
            {spaceText(tmpfs, locale)}
          </SpecRow>
        )}
        {!(relay && node.gpu === null) && (
          <SpecRow label="GPU" title={node.gpu ?? undefined}>
            {node.gpu ?? DASH}
          </SpecRow>
        )}
        {!(relay && power === null) && (
          <SpecRow label={tr(locale, "电源", "Power")}>{power ?? DASH}</SpecRow>
        )}
        {!(relay && !version && !sha) && (
          <SpecRow
            label={tr(locale, "版本", "Build")}
            title={
              node.kind === "control-plane" && version && sha
                ? `${version}-${sha}${node.build_sha ? ` (${node.build_sha})` : ""}`
                : (node.build_sha ?? undefined)
            }
          >
            {version || sha ? (
              <span className="inline-flex min-w-0 items-baseline gap-1.5">
                {version && <span className="font-mono text-micro">{version}</span>}
                {sha && (
                  <span className="rounded-chip bg-inset px-1 font-mono text-micro text-muted-foreground shadow-hairline">
                    {sha}
                  </span>
                )}
              </span>
            ) : (
              DASH
            )}
          </SpecRow>
        )}
        {node.rollout && (
          <SpecRow label={tr(locale, "升级", "Rollout")}>
            <RolloutChip rollout={node.rollout} />
          </SpecRow>
        )}
      </dl>

      <div className="flex min-w-0 items-center justify-between gap-2 text-micro text-faint-foreground">
        <span className="truncate" title={absoluteTitle(node.last_seen_ms, locale)}>
          {tr(locale, "上报", "seen")} {agoText(node.last_seen_ms, locale, now)}
        </span>
        <span className="tnum shrink-0">
          {tr(
            locale,
            `${node.samples_count} 个采样`,
            `${node.samples_count} sample${node.samples_count === 1 ? "" : "s"}`,
          )}
        </span>
      </div>
    </button>
  );
}

function ScopePill({
  on,
  onClick,
  onWarm,
  children,
}: {
  on: boolean;
  onClick: () => void;
  onWarm: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      aria-pressed={on}
      onClick={onClick}
      onPointerEnter={onWarm}
      onFocus={onWarm}
      className={cx(
        "inline-flex h-7 min-w-0 max-w-[12rem] items-center rounded-full px-2.5 text-caption " +
          "font-medium transition-[color,background-color,box-shadow] focus-visible:outline-2 " +
          "focus-visible:outline-offset-1 focus-visible:outline-ring",
        on
          ? "bg-surface text-foreground shadow-btn"
          : "text-muted-foreground hover:bg-surface-hover hover:text-foreground",
      )}
    >
      <span className="truncate">{children}</span>
    </button>
  );
}

const terminalMachine = (t: DiscoveredTerminal): string | null =>
  t.machine ?? (t.address.indexOf("/") > 0 ? t.address.slice(0, t.address.indexOf("/")) : null);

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

function NodeWorkloadsCard({
  terminals,
  remoteJobs,
  selectedNode,
  locale,
}: {
  terminals: readonly DiscoveredTerminal[] | null;
  remoteJobs: readonly ActiveRemoteJob[];
  selectedNode: string | null;
  locale: Locale;
}) {
  const rows = useMemo(
    () =>
      terminals
        ? [
            ...(selectedNode
              ? terminals.filter((t) => terminalMachine(t) === selectedNode)
              : terminals),
          ].sort(compareTerminalListOrder)
        : null,
    [terminals, selectedNode],
  );
  const jobs = useMemo(
    () => (selectedNode === null ? remoteJobs : remoteJobs.filter((j) => j.node === selectedNode)),
    [remoteJobs, selectedNode],
  );
  const liveCount = (rows ? rows.filter((t) => t.state.state === "live").length : 0) + jobs.length;
  const totalCount = (rows?.length ?? 0) + jobs.length;
  const loading = rows === null && jobs.length === 0;
  return (
    <Card>
      <header className="flex min-h-10 flex-wrap items-center gap-x-3 gap-y-0.5 border-b border-surface-border px-4 py-2">
        <h2 className="flex shrink-0 items-center gap-2 text-label font-medium text-foreground">
          <SquareTerminal size={14} className="text-faint-foreground" />
          {tr(locale, "算力节点实时运行面", "Compute node live workloads")}
        </h2>
        <span className="tnum ml-auto text-caption text-muted-foreground">
          {selectedNode ?? tr(locale, "全部节点", "All nodes")}
          {!loading &&
            ` · ${tr(locale, `${liveCount}/${totalCount} 活跃`, `${liveCount}/${totalCount} live`)}`}
        </span>
      </header>
      {loading ? (
        <p className="px-4 py-3 text-caption text-faint-foreground">
          {tr(locale, "正在读取算力节点终端与进程…", "Loading node terminals & processes…")}
        </p>
      ) : totalCount === 0 ? (
        <p className="px-4 py-3 text-caption text-faint-foreground">
          {tr(
            locale,
            "当前节点暂无活跃终端或远端作业",
            "No live terminals or remote jobs reported",
          )}
        </p>
      ) : (
        <ul className="divide-y divide-surface-border">
          {(rows ?? []).map((t) => {
            const machine = terminalMachine(t);
            const live = t.state.state === "live";
            const jobId = t.labels?.["spawn_job_id"] ?? null;
            const localName = stripTerminalMachine(t.address, machine);
            return (
              <li key={t.address}>
                <a
                  href={`#/agents/${encodeURIComponent(t.address)}`}
                  title={t.cwd ? `${t.address} · ${t.cwd}` : t.address}
                  className={cx(
                    "flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 px-4 py-2 text-caption transition-colors hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  <span
                    aria-hidden="true"
                    className={cx(
                      "size-1.5 shrink-0 rounded-full",
                      live ? "bg-ok-mark" : "bg-idle-mark",
                    )}
                  />
                  {selectedNode === null && machine && (
                    <span className="shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline">
                      {machine}
                    </span>
                  )}
                  <span className="shrink-0 font-mono font-medium text-foreground">
                    {localName}
                  </span>
                  <span className="shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline">
                    {terminalCarrierLabel(t, locale) ??
                      (localName.startsWith("proc-") ? tr(locale, "进程", "process") : "PTY")}
                  </span>
                  {t.agent && (
                    <span className="shrink-0 font-mono text-micro text-foreground">{t.agent}</span>
                  )}
                  <span
                    className={cx(
                      "shrink-0 text-micro",
                      live ? "text-success" : "text-muted-foreground",
                    )}
                  >
                    {live ? tr(locale, "运行中", "live") : tr(locale, "已退出", "exited")}
                  </span>
                  {jobId && (
                    <span className="max-w-[14rem] truncate rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-faint-foreground shadow-hairline">
                      {jobId}
                    </span>
                  )}
                  {t.cwd && (
                    <span className="min-w-0 flex-1 truncate font-mono text-micro text-faint-foreground">
                      {t.cwd}
                    </span>
                  )}
                </a>
              </li>
            );
          })}
          {jobs.map((job) => (
            <li key={`remote:${job.job}`}>
              <a
                href={job.missionId !== null ? `#/missions?mission=${job.missionId}` : "#/missions"}
                data-remote-job-row={job.job}
                title={job.label ? `${job.job} · ${job.label}` : job.job}
                className={cx(
                  "flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 px-4 py-2 text-caption transition-colors hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <span
                  aria-hidden="true"
                  className={cx(
                    "size-1.5 shrink-0 rounded-full",
                    job.state === "queued" ? "bg-wait-mark" : "bg-ok-mark",
                  )}
                />
                {selectedNode === null && job.node && (
                  <span className="shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline">
                    {job.node}
                  </span>
                )}
                <span className="shrink-0 font-mono font-medium text-foreground">{job.job}</span>
                <span className="shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline">
                  {job.kind}
                </span>
                <span
                  className={cx(
                    "shrink-0 text-micro",
                    job.state === "queued" ? "text-warning" : "text-success",
                  )}
                >
                  {remoteJobStateText(job.state, locale)}
                </span>
                {job.label && (
                  <span className="min-w-0 flex-1 truncate text-micro text-faint-foreground">
                    {job.label}
                  </span>
                )}
              </a>
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}

export async function warmHardware(): Promise<void> {
  await readApi(hardwareUrl("24h", null), new AbortController().signal, normalizeHardware);
}

const warmedAt = new Map<string, number>();
function warmUrl(url: string): void {
  const now = Date.now();
  if (now - (warmedAt.get(url) ?? 0) < 10_000) return;
  warmedAt.set(url, now);
  readApi(url, new AbortController().signal, normalizeHardware).catch(() => warmedAt.delete(url));
}

function HardwareBootstrap({
  nodes,
  selectedNode,
  error,
  now,
  locale,
  onPick,
  onWarm,
}: {
  nodes: HomeNodeSummary[];
  selectedNode: string | null;
  error: string | null;
  now: number;
  locale: Locale;
  onPick: (name: string) => void;
  onWarm: (name: string) => void;
}) {
  const linkTone = deriveLinkTone(useLinkHealth());
  const safeError = sanitizeLinkError(error);
  return (
    <Loading
      label={tr(locale, "正在加载硬件遥测…", "Loading hardware telemetry…")}
      className="flex min-w-0 flex-col gap-4"
    >
      {safeError ? (
        <div
          role="alert"
          className="flex flex-wrap items-center justify-between gap-2 rounded-card border border-destructive/30 bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
        >
          <span>
            {tr(
              locale,
              `无法获取硬件遥测明细：${safeError}`,
              `Could not read hardware telemetry: ${safeError}`,
            )}
          </span>
          <LinkHealthBadge compact />
        </div>
      ) : (
        linkTone !== "live" && (
          <div
            role="status"
            className="flex flex-wrap items-center justify-between gap-2 rounded-card border border-warning/30 bg-wait-tint px-3.5 py-2 text-caption text-warning"
          >
            <span>
              {nodes.length > 0
                ? tr(
                    locale,
                    "网络同步较慢，已先基于控制面快照展示已知节点状态：",
                    "Network sync is slow; showing known cluster nodes from control-plane cache:",
                  )
                : tr(locale, "正在建立硬件遥测通道，请稍候…", "Connecting to hardware telemetry…")}
            </span>
            <LinkHealthBadge compact />
          </div>
        )
      )}
      <div className="grid grid-cols-1 gap-3 min-[480px]:grid-cols-2 xl:grid-cols-4">
        {Array.from({ length: 4 }).map((_, i) => (
          <Skeleton key={i} width="100%" height={106} radius={12} />
        ))}
      </div>
      <Skeleton width="100%" height={240} radius={12} />
      {nodes.length > 0 ? (
        <section
          aria-label={tr(locale, "已知节点（预载）", "Known nodes (bootstrap)")}
          className="flex min-w-0 flex-col gap-2"
        >
          <div className="px-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
            {tr(locale, "已发现节点（实时指标加载中…）", "Known nodes (loading full metrics…)")}
          </div>
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3 [&>*]:min-w-0">
            {nodes.map((node) => {
              const tone = stateTone(node.state);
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
                    <span className="truncate text-label font-semibold text-foreground">
                      {node.name}
                    </span>
                    <span className={cx("inline-flex items-center gap-1 font-medium", tone.text)}>
                      <span aria-hidden="true" className={cx("size-1.5 rounded-full", tone.dot)} />
                      {node.state}
                    </span>
                  </div>
                  <div className="space-y-1.5">
                    <Skeleton width="100%" height={8} radius={999} />
                    <Skeleton width="100%" height={8} radius={999} />
                  </div>
                  <div className="flex items-center justify-between text-micro text-faint-foreground">
                    <span>
                      {node.kind === "control_plane"
                        ? tr(locale, "控制面", "Control plane")
                        : tr(locale, "工作节点", "Worker")}
                    </span>
                    <span className="tnum">
                      {tr(locale, "心跳", "seen")} {agoText(node.last_seen_ms, locale, now)}
                    </span>
                  </div>
                </button>
              );
            })}
          </div>
        </section>
      ) : (
        <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3">
          {Array.from({ length: 3 }).map((_, i) => (
            <Skeleton key={i} width="100%" height={220} radius={12} />
          ))}
        </div>
      )}
    </Loading>
  );
}

export function HardwareView({
  initialNode,
  onSelectNode,
}: { initialNode?: string | null; onSelectNode?: (node: string | null) => void } = {}) {
  const { locale } = useLocale();
  const now = useNow(1_000);
  const [windowSpan, setWindowSpan] = useState<HardwareWindow>("24h");
  const [selectedNode, setSelectedNode] = useState<string | null>(
    () => initialNode ?? readNodeFromHash(),
  );
  const prevInitialNodeRef = useRef<string | null | undefined>(initialNode);
  useEffect(() => {
    if (initialNode !== undefined && initialNode !== prevInitialNodeRef.current) {
      prevInitialNodeRef.current = initialNode;
      setSelectedNode(initialNode);
    }
  }, [initialNode]);

  const poll = useStorePoll<HardwareResponse>(
    `hardware:${windowSpan}:${selectedNode ?? "all"}`,
    (signal) => readApi(hardwareUrl(windowSpan, selectedNode), signal, normalizeHardware),
    POLL_MS,
    {
      live: ["nodes"],
      initial: () => peekApi(hardwareUrl(windowSpan, selectedNode), normalizeHardware),
    },
  );
  const agentsPoll = useStorePoll<DiscoveredTerminal[]>(
    "hardware:agents",
    async (signal) => {
      const res = await fetchGlobalAgents(false, signal);
      if (res.ok) return res.data.agents;
      if (
        res.error.kind === "unauthorized" ||
        res.error.kind === "forbidden_readonly" ||
        res.error.kind === "forbidden_external" ||
        res.error.kind === "forbidden_origin"
      )
        return [];
      throw new Error(res.error.message);
    },
    10_000,
    { initial: () => peekGlobalAgents()?.agents ?? null },
  );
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
    if (poll.data) setShown(poll.data);
  }, [poll.data]);
  const data = poll.data ?? shown;
  const switching = poll.data === null && shown !== null;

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

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={
          <h1 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "硬件监控", "Hardware")}
          </h1>
        }
      >
        {data && data.nodes.length > 0 && (
          <div
            role="group"
            aria-label={tr(locale, "节点范围", "Node scope")}
            className="flex min-w-0 max-w-full flex-wrap items-center gap-0.5 rounded-[18px] bg-inset p-0.5 shadow-hairline"
          >
            <ScopePill
              on={selectedNode === null}
              onClick={() => pick(null)}
              onWarm={() => warmScope(null)}
            >
              {tr(locale, "全部节点", "All nodes")}
            </ScopePill>
            {data.nodes.map((node) => (
              <ScopePill
                key={node.name}
                on={selectedNode === node.name}
                onClick={() => pick(node.name)}
                onWarm={() => warmScope(node.name)}
              >
                {node.name}
              </ScopePill>
            ))}
          </div>
        )}
        <SegmentedControl
          size="sm"
          aria-label={tr(locale, "时间窗", "Time window")}
          value={windowSpan}
          onChange={setWindowSpan}
          options={HARDWARE_WINDOWS.map((w) => ({ value: w, label: w }))}
        />
        <LinkHealthBadge compact />
        <LiveStatus
          error={sanitizeLinkError(poll.error)}
          label={
            data
              ? tr(
                  locale,
                  `${data.summary.live_nodes}/${data.summary.total_nodes} 在线`,
                  `${data.summary.live_nodes}/${data.summary.total_nodes} live`,
                )
              : homeBootstrapNodes.length > 0
                ? tr(
                    locale,
                    `预载 ${homeBootstrapNodes.length} 节点`,
                    `${homeBootstrapNodes.length} known`,
                  )
                : tr(locale, "连接中", "Connecting")
          }
        />
      </PageHeader>
      <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-5">
        {data ? (
          <div aria-busy={switching} className="flex min-w-0 flex-col gap-4">
            <HostPressureBanner nodes={data.nodes} now={now} locale={locale} />
            <Summary data={data} locale={locale} />
            <Card>
              <header className="flex min-h-10 flex-wrap items-center gap-x-3 gap-y-0.5 border-b border-surface-border px-4 py-2">
                <h2 className="flex shrink-0 items-center gap-2 text-label font-medium text-foreground">
                  <Activity size={14} className="text-faint-foreground" />
                  {tr(locale, "CPU · 内存 · Token 趋势", "CPU · Memory · Tokens")}
                </h2>
                <span className="tnum ml-auto flex min-w-0 items-center gap-1.5 text-caption text-muted-foreground">
                  {switching && (
                    <span
                      aria-hidden="true"
                      className="inline-block size-1.5 shrink-0 animate-spawn-pulse rounded-full bg-info"
                    />
                  )}
                  <span className="min-w-0 truncate">
                    {data.selected_node ?? tr(locale, "全部节点", "All nodes")} ·{" "}
                    {tr(locale, `近 ${data.window}`, `last ${data.window}`)} ·{" "}
                    {stepWords(data.step_ms, locale)}
                  </span>
                </span>
              </header>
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
            <NodeWorkloadsCard
              terminals={agentsPoll.data}
              remoteJobs={remoteJobs}
              selectedNode={selectedNode}
              locale={locale}
            />
            <section
              aria-label={tr(locale, "节点硬件", "Node hardware")}
              className="flex min-w-0 flex-col gap-2"
            >
              <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 px-1 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
                {tr(locale, "节点硬件规格与实时负载", "Node specs & live load")}
                <span className="normal-case tracking-normal">
                  {tr(locale, "· 点击卡片筛选曲线", "· click a card to filter the chart")}
                </span>
              </div>
              {data.nodes.length === 0 ? (
                <EmptyState title={tr(locale, "尚无节点上报", "No node has reported yet")} />
              ) : (
                <div className="grid grid-cols-1 gap-3 md:grid-cols-2 xl:grid-cols-3 [&>*]:min-w-0">
                  {data.nodes.map((node) => (
                    <NodeCard
                      key={node.name}
                      node={node}
                      locale={locale}
                      now={now}
                      selected={selectedNode === node.name}
                      onPick={() => pick(node.name)}
                      onWarm={() => warmScope(node.name)}
                    />
                  ))}
                </div>
              )}
            </section>
          </div>
        ) : (
          <HardwareBootstrap
            nodes={homeBootstrapNodes}
            selectedNode={selectedNode}
            error={sanitizeLinkError(poll.error)}
            now={now}
            locale={locale}
            onPick={pick}
            onWarm={warmScope}
          />
        )}
      </div>
    </main>
  );
}
