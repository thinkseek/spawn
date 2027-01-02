import { useMemo, useState } from "react";
import { Activity, ExternalLink, RefreshCw } from "lucide-react";
import {
  GRAFT_MONITOR_WINDOWS, fetchGraftMonitor, peekGraftMonitor,
  type GraftHostCard, type GraftMonitorResponse, type GraftMonitorWindow,
} from "../../graftMonitor";
import { useStorePoll } from "../../storePoll";
import { SegmentedControl } from "../aui/kit";
import {
  BTN_SUBTLE, Card, CardHeader, EmptyState, FOCUS_RING, NoticeBanner, PageShell, StatTile, cx, useLocale,
} from "../ui";

const COLORS = ["#0ea5e9", "#10b981", "#f59e0b", "#8b5cf6"];
const BADGE_CLS = {
  ok: "bg-ok-tint text-success ring-1 ring-success/25",
  info: "bg-info-tint text-info ring-1 ring-info/25",
  warn: "bg-wait-tint text-warning ring-1 ring-warning/25",
  bad: "bg-fail-tint text-destructive ring-1 ring-destructive/25",
} as const;
type BadgeTone = keyof typeof BADGE_CLS;
const statusTone = (s: string): BadgeTone => (s === "degraded" || s === "open" ? "bad" : s === "attention" ? "warn" : "ok");
const ENUM_ZH: Record<string, string> = {
  ready: "已就绪",
  active: "活跃",
  running: "运行中",
  live: "在线",
  standby: "待命",
  synced: "已同步",
  syncing: "同步中",
  pending_push: "待推送",
  stale: "滞后",
  degraded: "降级",
  errored: "异常",
  offline: "离线",
  unreachable: "不可达",
  unknown: "未知",
  idle: "空闲",
  stopped: "已停止",
  open: "告警中",
  cleared: "已恢复",
  resolved: "已恢复",
  equal: "一致",
  primary: "主节点",
  mirror: "镜像",
  ahead: "领先",
  local_ahead: "本地领先",
  behind: "落后",
  remote_ahead: "远端领先",
  diverged: "分叉",
};
const enumText = (raw: string, zh: boolean): string => (zh ? (ENUM_ZH[raw] ?? raw) : raw);
const peerBadgeTone = (state: string, failures: number): BadgeTone => {
  if (state === "synced" || state === "ready" || state === "active") return failures > 0 ? "warn" : "ok";
  if (state === "running" || state === "syncing") return "info";
  if (state === "pending_push" && failures === 0) return "warn";
  return "bad";
};
const guardianBadgeTone = (state: string): BadgeTone => {
  if (state === "live" || state === "active" || state === "ready" || state === "standby") return "ok";
  if (state === "running") return "info";
  if (state === "degraded" || state === "failed" || state === "error") return "bad";
  return "warn";
};
const Badge = ({ tone, children }: { tone: BadgeTone; children: string }) => (
  <span className={cx("inline-flex items-center rounded-chip px-1.5 py-px font-mono text-micro font-medium", BADGE_CLS[tone])}>
    {children}
  </span>
);
const fmtAge = (ms: number, zh: boolean) => {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return zh ? `${s} 秒前` : `${s}s ago`;
  const m = Math.round(s / 60);
  return m < 60 ? (zh ? `${m} 分钟前` : `${m}m ago`) : (zh ? `${(m / 60).toFixed(1)} 小时前` : `${(m / 60).toFixed(1)}h ago`);
};
const fmtClock = (ms: number) =>
  ms > 0 ? new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hour12: false }) : "—";

function TrendChart({
  title, unit, hosts, warn, pick,
}: { title: string; unit: string; hosts: GraftHostCard[]; warn?: number; pick: (p: GraftHostCard["series"][number]) => number }) {
  const { pts, minT, maxT, maxY } = useMemo(() => {
    const all = hosts.flatMap((h) => h.series);
    const ts = all.map((p) => p.at_ms);
    const ys = all.map(pick);
    const top = Math.max(warn ? warn * 1.15 : 1, ...ys, 1);
    return {
      pts: hosts.map((h, i) => ({ host: h.host, color: COLORS[i % COLORS.length], list: h.series })),
      minT: ts.length ? Math.min(...ts) : 0,
      maxT: ts.length ? Math.max(...ts) : 1,
      maxY: top * 1.08,
    };
  }, [hosts, warn, pick]);
  const W = 520, H = 148, P = { l: 42, r: 12, t: 10, b: 22 };
  const xOf = (t: number) => P.l + ((maxT > minT ? (t - minT) / (maxT - minT) : 0.5) * (W - P.l - P.r));
  const yOf = (v: number) => H - P.b - (Math.min(v, maxY) / maxY) * (H - P.t - P.b);

  const latestText = pts
    .map((s) => {
      const last = s.list[s.list.length - 1];
      return last ? `${s.host} ${pick(last).toFixed(maxY >= 100 ? 1 : 2)}${unit}` : null;
    })
    .filter(Boolean)
    .join(" · ");

  return (
    <Card>
      <CardHeader
        title={title}
        meta={
          <span className="flex flex-wrap items-center gap-3 font-mono text-micro">
            {pts.map((s) => {
              const last = s.list[s.list.length - 1];
              return (
                <span key={s.host} className="inline-flex items-center gap-1.5">
                  <span className="inline-block size-2 rounded-full" style={{ background: s.color }} />
                  <span>{s.host}</span>
                  {last && (
                    <span className="text-foreground">
                      {pick(last).toFixed(maxY >= 100 ? 1 : 2)}{unit}
                    </span>
                  )}
                </span>
              );
            })}
          </span>
        }
      />
      <div className="px-3 pb-3 pt-2">
        <svg viewBox={`0 0 ${W} ${H}`} className="h-36 w-full select-none" role="img" aria-label={latestText ? `${title}: ${latestText}` : title}>
          {[0, 0.5, 1].map((f) => {
            const y = H - P.b - f * (H - P.t - P.b);
            return (
              <g key={f}>
                <line x1={P.l} y1={y} x2={W - P.r} y2={y} stroke="currentColor" strokeOpacity={0.1} />
                <text x={P.l - 6} y={y + 3} textAnchor="end" className="fill-muted-foreground text-[9px] font-mono">
                  {(maxY * f).toFixed(maxY >= 100 ? 0 : 1)}
                </text>
              </g>
            );
          })}
          {warn !== undefined && warn < maxY && (
            <g>
              <line x1={P.l} y1={yOf(warn)} x2={W - P.r} y2={yOf(warn)} stroke="#f59e0b" strokeDasharray="4 3" strokeOpacity={0.85} />
              <text x={W - P.r - 2} y={yOf(warn) - 3} textAnchor="end" className="fill-warning text-[9px] font-mono">
                warn {warn}{unit}
              </text>
            </g>
          )}
          {pts.map((s) => {
            if (!s.list.length) return null;
            const d = s.list.map((p, i) => `${i ? "L" : "M"}${xOf(p.at_ms).toFixed(1)},${yOf(pick(p)).toFixed(1)}`).join(" ");
            const last = s.list[s.list.length - 1];
            return (
              <g key={s.host}>
                {s.list.length > 1 && <path d={d} fill="none" stroke={s.color} strokeWidth={1.8} />}
                <circle cx={xOf(last.at_ms)} cy={yOf(pick(last))} r={3} fill={s.color} />
              </g>
            );
          })}
          {maxT > minT ? (
            <>
              <text x={P.l} y={H - 5} className="fill-muted-foreground text-[9px] font-mono">{fmtClock(minT)}</text>
              <text x={W - P.r} y={H - 5} textAnchor="end" className="fill-muted-foreground text-[9px] font-mono">{fmtClock(maxT)}</text>
            </>
          ) : (
            <text x={(P.l + W - P.r) / 2} y={H - 5} textAnchor="middle" className="fill-muted-foreground text-[9px] font-mono">{fmtClock(maxT)}</text>
          )}
        </svg>
      </div>
    </Card>
  );
}

export function warmGraftMonitor(): Promise<GraftMonitorResponse> {
  return fetchGraftMonitor("24h");
}

export function GraftMonitorView() {
  const { locale, t } = useLocale();
  const zh = locale === "zh";
  const [win, setWin] = useState<GraftMonitorWindow>("24h");
  const [refreshSeq, setRefreshSeq] = useState(0);
  const poll = useStorePoll<GraftMonitorResponse>(
    `graft-monitor:${win}:${refreshSeq}`,
    (signal) => fetchGraftMonitor(win, signal),
    15_000,
    { initial: () => peekGraftMonitor(win) },
  );
  const data = poll.data;
  const sum = data?.summary;
  const lp = data?.live_primary;
  const hosts = data?.hosts ?? [];
  const l1Events = useMemo(
    () => hosts.flatMap((h) => h.recent_events.map((e) => ({ host: h.host, ...e }))).sort((a, b) => b.at_ms - a.at_ms).slice(0, 16),
    [hosts],
  );
  const syncedRepos = lp?.repos.filter((r) => r.peer_state === "synced" && r.relation === "equal").length ?? 0;
  const readyRepos =
    lp?.repos.filter((r) => (r.peer_state === "ready" || r.peer_state === "synced") && r.failures === 0).length ?? 0;
  const primaryReconciling = Boolean(lp?.configured && lp.repos.length > 0 && syncedRepos < lp.repos.length);

  return (
    <PageShell
      title={t("Graft 长效监控", "Graft Monitor")}
      bodyClassName="p-4 sm:p-5"
      actions={
        <div className="flex w-full flex-col gap-2 sm:w-auto sm:flex-row sm:flex-wrap sm:items-center">
          <div className="flex w-full items-center gap-1.5 sm:contents">
            {sum && (
              <>
                <Badge tone={statusTone(sum.status)}>
                  {sum.status === "healthy"
                    ? primaryReconciling
                      ? t("采集正常", "Collector healthy")
                      : t("全链健康", "Healthy")
                    : sum.status === "attention"
                      ? t("需关注", "Attention")
                      : t("告警降级", "Degraded")}
                </Badge>
                {sum.status === "healthy" && primaryReconciling && (
                  <Badge tone="info">
                    {t(`对账 ${syncedRepos}/${lp!.repos.length}`, `Reconcile ${syncedRepos}/${lp!.repos.length}`)}
                  </Badge>
                )}
              </>
            )}
            <a href={sum?.console_url ?? "/graft/"} target="_blank" rel="noreferrer" className={cx(BTN_SUBTLE, "ml-auto h-8 gap-1.5 no-underline pointer-coarse:h-11 sm:order-last sm:ml-0", FOCUS_RING)}>
              <span>Graft Console</span>
              <ExternalLink size={12} aria-hidden="true" />
            </a>
          </div>
          <div className="flex w-full items-center justify-between gap-2 sm:contents">
            <div className="inline-flex shrink-0 pointer-coarse:[&_[role=radio]]:min-w-11! pointer-coarse:[&_[role=radio]]:min-h-11! [&_[role=radio]_[aria-hidden='true']]:invisible! [&_[role=radio][data-active]_span]:opacity-100! [&_[role=radio][data-active]_span]:font-semibold!">
              <SegmentedControl
                size="sm"
                aria-label={t("时间窗口", "Window")}
                value={win}
                onChange={setWin}
                options={GRAFT_MONITOR_WINDOWS.map((w) => ({ value: w, label: w, ariaLabel: w }))}
              />
            </div>
            <button type="button" onClick={() => setRefreshSeq((n) => n + 1)} className={cx(BTN_SUBTLE, "h-8 gap-1.5 pointer-coarse:h-11", FOCUS_RING)}>
              <RefreshCw size={13} aria-hidden="true" />
              {t("刷新", "Refresh")}
            </button>
          </div>
        </div>
      }
    >
      <div className="mx-auto flex w-full max-w-[1440px] min-w-0 flex-col gap-4">
      {poll.error && <NoticeBanner tone="fail">{poll.error}</NoticeBanner>}
      {!data && !poll.error && <Card className="p-6 text-center text-muted-foreground">{t("加载 Graft 监控数据…", "Loading Graft monitor…")}</Card>}

      {data && sum && (
        <>
          <div className="grid grid-cols-2 gap-3 sm:grid-cols-3 lg:grid-cols-5 [&>*]:min-w-0">
            <StatTile label={t("采集节点", "Collector Nodes")} value={`${sum.hosts_healthy}/${sum.hosts_total}`} sub={sum.hosts_stale ? t(`${sum.hosts_stale} 滞后`, `${sum.hosts_stale} stale`) : t("5m 采集正常", "5m watchdog live")} />
            <StatTile label={t("总 VmRSS", "Total VmRSS")} value={sum.total_rss_mib.toFixed(1)} unit="MiB" sub={`warn ${data.thresholds.rss_warn_mib} / heal ${data.thresholds.rss_heal_mib}`} />
            <StatTile
              label={t("Primary 同步", "Primary Sync")}
              value={lp?.configured ? `${syncedRepos}/${lp.repos.length}` : "—"}
              sub={
                sum.unhealthy_peers
                  ? t(`${sum.unhealthy_peers} 异常`, `${sum.unhealthy_peers} unhealthy`)
                  : primaryReconciling
                    ? readyRepos > syncedRepos
                      ? t(`已就绪 ${readyRepos}/${lp!.repos.length} · 待对账一致`, `${readyRepos}/${lp!.repos.length} ready · reconciling`)
                      : t("对账进行中", "reconciling")
                    : lp?.commit
                      ? lp.commit.slice(0, 12)
                      : "—"
              }
            />
            <StatTile label={t("节点守护", "Node Guardians")} value={`${sum.guardians_live}/${sum.guardians_total}`} sub={t("本地守护就绪", "Guardians ready")} />
            <StatTile className="col-span-2 sm:col-span-1" label={t("自愈 / 告警", "Heals / Alerts")} value={`${sum.l1_heals_window} / ${sum.open_alerts}`} sub={`${t("窗口", "Window")} ${win} · ${fmtClock(data.generated_at_ms)}`} />
          </div>

          <Card>
            <CardHeader icon={<Activity size={14} />} title={t("节点 Watchdog 状态", "Node Watchdog Health")} meta={t("每 5 分钟采样 · 7 天滚动留存", "5m cadence · 7d rolling")} />
            {hosts.length === 0 ? (
              <div className="p-4"><EmptyState title={t("暂无节点上报", "No watchdog samples yet")} hint={t("等待 n252 / desktop 5 分钟定时上报至 /api/graft/monitor。", "Waiting for 5m watchdog reports to /api/graft/monitor.")} /></div>
            ) : (
              <div className={cx("grid gap-3 p-3.5", hosts.length > 1 && "md:grid-cols-2")}>
                {hosts.map((h) => {
                  const l = h.latest;
                  const tone: BadgeTone = l.alerts.length || !l.active || !l.health_ok ? "bad" : h.stale ? "warn" : "ok";
                  return (
                    <div key={h.host} className="space-y-2.5 rounded-card bg-inset/50 p-3.5 ring-1 ring-border/50">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div className="flex items-center gap-2">
                          <span className="font-mono text-body font-semibold text-foreground">{h.host}</span>
                          <Badge tone={tone}>{enumText(tone === "ok" ? "active" : h.stale ? "stale" : "degraded", zh)}</Badge>
                          {l.obs_checked !== null && l.obs_checked > 0 && (
                            <Badge tone={(l.obs_drift_count ?? 0) > 0 ? "bad" : "ok"}>
                              {(l.obs_drift_count ?? 0) > 0 ? `obs drift ${l.obs_drift_count}` : `obs ${l.obs_checked}/${l.obs_checked}`}
                            </Badge>
                          )}
                          {l.pr_verify_ok !== null && (
                            <Badge tone={l.pr_verify_ok ? "ok" : "bad"}>
                              {l.pr_verify_ok ? "pr-verify ok" : "pr-verify err"}
                            </Badge>
                          )}
                          {l.commit && <span className="font-mono text-micro text-muted-foreground">{l.commit.slice(0, 12)}</span>}
                        </div>
                        <span className="text-micro text-muted-foreground">{fmtAge(h.age_ms, zh)} · {h.stats.samples} pts</span>
                      </div>
                      <div className="grid grid-cols-2 gap-x-4 gap-y-1.5 text-micro sm:grid-cols-4">
                        <div><div className="text-muted-foreground">VmRSS</div><div className="font-mono font-medium">{l.rss_mib.toFixed(1)} MiB</div><div className="font-mono text-muted-foreground">{h.stats.rss_min_mib.toFixed(0)}–{h.stats.rss_max_mib.toFixed(0)}</div></div>
                        <div><div className="text-muted-foreground">/metrics</div><div className="font-mono font-medium">{l.metrics_ms.toFixed(2)} ms</div><div className="font-mono text-muted-foreground">max {h.stats.metrics_max_ms.toFixed(1)}</div></div>
                        <div><div className="text-muted-foreground">cp-state</div><div className="font-mono font-medium">{l.cp_state_mib.toFixed(2)} MiB</div><div className="font-mono text-muted-foreground">restarts {l.nrestarts}</div></div>
                        <div><div className="text-muted-foreground">{l.shadow_ms !== null ? "Shadow" : "Public HTTPS"}</div><div className="font-mono font-medium">{l.shadow_ms !== null ? `${(l.shadow_ms / 1000).toFixed(2)}s` : l.public_ok ? `${(l.public_ms ?? 0).toFixed(0)}ms` : "—"}</div><div className="font-mono text-muted-foreground">{l.public_304 ? "ETag 304" : l.guardian_live ? "guardian live" : `${l.repos} repos`}</div></div>
                      </div>
                      {(l.alerts.length > 0 || l.l1_actions.length > 0) && (
                        <div className="flex flex-wrap gap-1.5 pt-1">
                          {l.alerts.map((a) => <Badge key={a} tone="bad">{a}</Badge>)}
                          {l.l1_actions.map((a) => <Badge key={a} tone="warn">{`L1: ${a}`}</Badge>)}
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </Card>

          {hosts.some((h) => h.series.length > 0) && (
            <div className="grid gap-3 lg:grid-cols-2 [&>*]:min-w-0">
              <TrendChart title={t("VmRSS 趋势 (MiB)", "VmRSS Trend (MiB)")} unit=" MiB" hosts={hosts} warn={data.thresholds.rss_warn_mib} pick={(p) => p.rss_mib} />
              <TrendChart title={t("/api/v1/metrics 延迟 (ms)", "/api/v1/metrics Latency (ms)")} unit=" ms" hosts={hosts} warn={data.thresholds.metrics_ms_warn} pick={(p) => p.metrics_ms} />
            </div>
          )}

          {lp?.configured && (
            <Card className="min-w-0">
              <CardHeader
                title={t("Live Primary 仓库对账", "Live Primary Peer Sync")}
                meta={`${syncedRepos}/${lp.repos.length} ${t("已对账一致", "reconciled")}${readyRepos > syncedRepos ? ` · ${readyRepos}/${lp.repos.length} ${t("已就绪", "ready")}` : ""} · lands ${lp.totals.lands_ok} · train ${lp.totals.train_executes} · queued ${lp.totals.changes_queued}`}
              />
              {lp.error && <div className="p-3"><NoticeBanner tone="fail">{lp.error}</NoticeBanner></div>}
              <div data-allow-x-scroll="true" className="overflow-x-auto">
                <table className="w-full text-left text-micro">
                  <thead className="border-b border-border/60 text-muted-foreground">
                    <tr>
                      <th className="px-3 py-2">{t("仓库", "Repo")}</th>
                      <th className="px-3 py-2">{t("模式", "Mode")}</th>
                      <th className="px-3 py-2">{t("对端状态", "Peer")}</th>
                      <th className="px-3 py-2">{t("关系", "Relation")}</th>
                      <th className="px-3 py-2">{t("变更", "Changes")}</th>
                      <th className="px-3 py-2">{t("失败", "Fails")}</th>
                      <th className="px-3 py-2">{t("同步提交", "Synced OID")}</th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-border/40 font-mono">
                    {lp.repos.map((r) => {
                      const peerTone = peerBadgeTone(r.peer_state, r.failures);
                      return (
                      <tr key={r.repo}>
                        <td className="px-3 py-1.5 text-foreground">{r.repo}</td>
                        <td className="px-3 py-1.5 text-muted-foreground">{r.mode ? enumText(r.mode, zh) : "—"}</td>
                        <td className="px-3 py-1.5"><Badge tone={peerTone}>{r.peer_state ? enumText(r.peer_state, zh) : "—"}</Badge></td>
                        <td className="px-3 py-1.5 text-muted-foreground">{r.relation ? enumText(r.relation, zh) : "—"}</td>
                        <td className="px-3 py-1.5">{r.open_changes}</td>
                        <td className={cx("px-3 py-1.5", r.failures > 0 && "text-destructive")}>{r.failures}</td>
                        <td className="px-3 py-1.5 text-muted-foreground" title={r.last_error || undefined}>
                          {r.last_synced_oid ? r.last_synced_oid.slice(0, 10) : "—"}
                          {r.staged_oid ? ` · staged ${r.staged_oid.slice(0, 10)}` : ""}
                          {r.last_error ? ` · ${r.last_error.slice(0, 160)}` : ""}
                        </td>
                      </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            </Card>
          )}

          <div className="grid gap-3 lg:grid-cols-2 [&>*]:min-w-0">
            <Card>
              <CardHeader title={t("节点守护", "Node Guardians")} meta={t(`${sum.guardians_live}/${sum.guardians_total} 在线`, `${sum.guardians_live}/${sum.guardians_total} live`)} />
              <div className="divide-y divide-border/40">
                {data.guardians.length === 0 ? (
                  <div className="p-4 text-micro text-muted-foreground">{t("无守护心跳记录", "No guardian heartbeats")}</div>
                ) : data.guardians.map((g) => (
                  <div key={g.node} className="flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-micro">
                    <div className="flex items-center gap-2">
                      <span className="font-mono font-medium text-foreground">{g.node}</span>
                      <Badge tone={guardianBadgeTone(g.state)}>{enumText(g.state, zh)}</Badge>
                      {g.terminal && <span className="font-mono text-muted-foreground">{g.terminal}</span>}
                    </div>
                    <div className="font-mono text-muted-foreground">{g.engine}{g.model ? `/${g.model.slice(0, 26)}` : ""} · restarts {g.restarts}{g.error ? ` · ${g.error.slice(0, 40)}` : ""}</div>
                  </div>
                ))}
              </div>
            </Card>

            <Card>
              <CardHeader title={t("告警与 L1 自愈时间线", "Alerts & L1 Self-Heal Timeline")} meta={`${data.alerts.length} PG · ${l1Events.length} L1`} />
              <div className="divide-y divide-border/40">
                {data.alerts.length === 0 && l1Events.length === 0 ? (
                  <div className="p-4 text-micro text-muted-foreground">{t("窗口内零告警、零 L1 干预。", "Zero alerts and zero L1 interventions in window.")}</div>
                ) : (
                  <>
                    {data.alerts.map((a) => (
                      <div key={a.key} className="flex items-start justify-between gap-2 px-3 py-2 text-micro">
                        <div className="space-y-0.5"><div className="flex items-center gap-1.5"><Badge tone={statusTone(a.state)}>{enumText(a.state, zh)}</Badge><span className="font-mono font-medium">{a.kind}</span></div><div className="text-muted-foreground">{a.text || a.subject}</div></div>
                        <span className="shrink-0 font-mono text-muted-foreground">{fmtClock(a.fired_at_ms)}</span>
                      </div>
                    ))}
                    {l1Events.map((e, i) => (
                      <div key={`${e.host}-${e.at_ms}-${i}`} className="flex items-start justify-between gap-2 px-3 py-2 text-micro">
                        <div className="flex flex-wrap items-center gap-1.5"><span className="font-mono font-medium">{e.host}</span>{e.alerts.map((x) => <Badge key={x} tone="bad">{x}</Badge>)}{e.l1_actions.map((x) => <Badge key={x} tone="warn">{`L1: ${x}`}</Badge>)}</div>
                        <span className="shrink-0 font-mono text-muted-foreground">{fmtClock(e.at_ms)}</span>
                      </div>
                    ))}
                  </>
                )}
              </div>
            </Card>
          </div>
        </>
      )}
      </div>
    </PageShell>
  );
}
