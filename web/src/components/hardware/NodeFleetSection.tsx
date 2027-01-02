import { useState, type ReactNode } from "react";
import { ChevronDown, ChevronRight, Globe, Laptop, Monitor, Radio, Server } from "lucide-react";

import {
  diskSpace, formatMemBytes, physicalDisks, trafficTone, trafficUsedPct, usedOfTotalText, type DiskSpace,
} from "../../hardware";
import { absoluteTitle, formatPct, relativeTime } from "../../format";
import { nodeVersionText, powerText, rolloutText, rolloutTone, shortBuildSha, type RolloutTone } from "../../nodes";
import { CAPS_LABEL, EmptyState, ProgressBar, cx, tr, useNow, type Locale } from "../ui";
import type { NodeFormFactor, NodeProfile } from "./hardwareProfile";

const MIB = 1024 ** 2;
const METER_FILL = { cpu: "bg-hw-cpu", mem: "bg-hw-mem", ok: "bg-info", warn: "bg-wait-mark", bad: "bg-fail-mark" } as const;
const INSET_CHIP = "shrink-0 rounded-chip bg-inset px-1.5 py-px font-mono text-micro text-muted-foreground shadow-hairline";
const ROLLOUT_CHIP: Record<RolloutTone, [string, string, boolean]> = {
  ok: ["bg-ok-tint text-success ring-success/25", "bg-ok-mark", false],
  info: ["bg-info-tint text-info ring-info/25", "bg-info", true],
  bad: ["bg-fail-tint text-destructive ring-destructive/25", "bg-fail-mark", false],
  warn: ["bg-wait-tint text-warning ring-warning/25", "bg-wait-mark", false],
};
const STATE_LABELS: Record<string, [string, string]> = {
  live: ["在线", "live"], active: ["在线", "live"], degraded: ["降级", "degraded"],
  drained: ["已排空", "drained"], standby: ["冷备", "standby"], lost: ["失联", "lost"], revoked: ["已撤销", "revoked"],
};

export function stateTone(state: string): [string, string] {
  if (state === "live" || state === "active") return ["text-success", "bg-ok-mark"];
  if (state === "lost" || state === "revoked") return ["text-destructive", "bg-fail-mark"];
  if (state === "drained" || state === "degraded") return ["text-warning", "bg-wait-mark"];
  return ["text-muted-foreground", "bg-idle-mark"];
}

export function nodeStateLabel(state: string, locale: Locale): string {
  const pair = Object.hasOwn(STATE_LABELS, state) ? STATE_LABELS[state] : undefined;
  return pair ? tr(locale, pair[0], pair[1]) : state;
}

export function SeenAgo({ ms, locale }: { ms: number | null; locale: Locale }) {
  useNow(1_000);
  return ms === null || !Number.isFinite(ms) || ms <= 0 ? tr(locale, "从未上报", "never seen") : relativeTime(ms, locale);
}

export const Meter = (p: { pct: number | null; tone: keyof typeof METER_FILL; peak?: number | null }) => (
  <ProgressBar pct={p.pct} fillClass={METER_FILL[p.tone]} trackClass="h-1.5 bg-inset shadow-hairline" peak={p.peak} />
);

function FormIcon({ kind, size = 14 }: { kind: NodeFormFactor; size?: number }) {
  const cls = "shrink-0 text-muted-foreground";
  if (kind === "rack") return <Server size={size} className={cls} aria-hidden="true" />;
  if (kind === "workstation") return <Monitor size={size} className={cls} aria-hidden="true" />;
  if (kind === "laptop") return <Laptop size={size} className={cls} aria-hidden="true" />;
  return kind === "control" ? <Globe size={size} className={cls} aria-hidden="true" /> : <Radio size={size} className={cls} aria-hidden="true" />;
}

function spaceText(space: DiskSpace, locale: Locale): string {
  if (space === null) return "—";
  if (space.kind === "total") return tr(locale, `总计 ${formatMemBytes(space.total_bytes)}`, `total ${formatMemBytes(space.total_bytes)}`);
  const of = space.total_bytes !== null ? ` / ${formatMemBytes(space.total_bytes)}` : "";
  return tr(locale, `${formatMemBytes(space.free_bytes)} 可用${of}`, `${formatMemBytes(space.free_bytes)} free${of}`);
}

function ProfileCard(p: {
  profile: NodeProfile; selected: boolean; compact: boolean; muted?: boolean; spanClass?: string;
  locale: Locale; onPick: () => void; onWarm: () => void;
}) {
  const { profile, selected, compact, muted = false, spanClass, locale, onPick, onWarm } = p;
  const { node } = profile;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const [toneText, toneDot] = stateTone(node.state);
  const disk = diskSpace(node.disk_free_bytes, node.disk_total_bytes);
  const physDisks = physicalDisks(node.disks);
  const hasTmpfs = node.tmpfs_total_mb !== null && node.tmpfs_total_mb > 0;
  const tmpfs = hasTmpfs ? diskSpace(node.tmpfs_free_mb === null ? null : node.tmpfs_free_mb * MIB, node.tmpfs_total_mb! * MIB) : null;
  const version = nodeVersionText(node);
  const sha = shortBuildSha(node.build_sha);
  const power = powerText(node);
  const trf = node.traffic;
  const trfPct = trf ? trafficUsedPct(trf) : null;
  const scaleSpec = [node.cores !== null ? `${node.cores}C` : null, node.mem_total_bytes !== null ? formatMemBytes(node.mem_total_bytes) : null].filter(Boolean).join(" · ");

  return (
    <button
      type="button" aria-pressed={selected} onClick={onPick} onPointerEnter={onWarm} onFocus={onWarm}
      title={selected ? t("再次点击回到全部节点", "Click again for all nodes") : t(`只看 ${node.name} 的 CPU / 内存曲线`, `Filter the chart to ${node.name}`)}
      className={cx(
        "group flex min-w-0 flex-col rounded-card bg-surface text-left text-caption shadow-card transition-[box-shadow,background-color,opacity] hover:bg-surface-hover",
        "focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring",
        compact ? "gap-2.5 p-3.5" : "gap-3 p-4",
        muted && "opacity-70 grayscale-[0.65] hover:opacity-95",
        selected && "ring-2 ring-accent",
        spanClass,
      )}
    >
      {/* Keep node.name as the very first <span> inside <button aria-pressed> for J-UI-04 contract. */}
      <div className="flex min-w-0 items-start gap-2.5">
        <div className="flex min-w-0 flex-1 flex-col gap-1">
          <div className="flex min-w-0 items-center gap-1.5">
            <FormIcon kind={profile.formFactor} size={compact ? 14 : 15} />
            <span className="truncate text-label font-semibold text-foreground" title={node.name}>{node.name}</span>
            <span className={cx("inline-flex shrink-0 items-center gap-1 text-micro font-medium", toneText)}>
              <span aria-hidden="true" className={cx("size-1.5 rounded-full", toneDot)} />
              {nodeStateLabel(node.state, locale)}
            </span>
          </div>
          <div className="flex min-w-0 flex-wrap items-center gap-1">
            <span className={INSET_CHIP}>{profile.roleLabel}</span>
            {profile.osArch && <span className={INSET_CHIP}>{profile.osArch}</span>}
            {!compact && profile.capabilities.map((cap) => <span key={cap} className={INSET_CHIP}>{cap}</span>)}
            {compact && <span className="truncate text-micro text-faint-foreground">{profile.regionLabel}</span>}
            {!node.always_on && <span className={INSET_CHIP}>{t("间歇", "intermittent")}</span>}
          </div>
        </div>
        <div className="flex shrink-0 flex-col items-end">
          <span className="tnum text-title-sm font-semibold text-foreground">{formatPct(node.cpu_pct)}</span>
          <span className="tnum font-mono text-micro text-faint-foreground">{scaleSpec || `${profile.scaleClass} · CPU`}</span>
        </div>
      </div>

      {!muted && (
        <div className="flex items-center gap-2 text-micro">
          <span
            className="tnum shrink-0 rounded bg-inset px-1.5 py-px font-mono text-[10px] font-medium text-muted-foreground"
            title={t(`算力规格档位 ${profile.scaleClass}`, `Capacity tier ${profile.scaleClass}`)}
          >
            {t(`${profile.scaleClass} 级`, `Tier ${profile.scaleClass}`)}
          </span>
          <div className="h-1 flex-1 overflow-hidden rounded-full bg-inset">
            <div className="h-full rounded-full bg-ink-2/65" style={{ width: `${profile.weightPct}%` }} />
          </div>
          {profile.tier === "compute" && profile.coreSharePct !== null && (
            <span className="tnum shrink-0 text-faint-foreground">
              {t(`占全网 ${profile.coreSharePct}% 核`, `${profile.coreSharePct}% cores`)}
              {profile.memSharePct !== null && t(` · ${profile.memSharePct}% 内存`, ` · ${profile.memSharePct}% RAM`)}
            </span>
          )}
        </div>
      )}

      {trf !== null && (
        <div className="flex flex-col gap-1 rounded-control bg-inset/65 px-2.5 py-2 shadow-hairline">
          <div className="flex min-w-0 items-baseline justify-between gap-2">
            <span className="shrink-0 text-micro font-medium text-muted-foreground" title={trf.month}>{t("月出站", "Egress")}</span>
            <span className="tnum truncate font-mono text-micro text-foreground" title={`↑ ${formatMemBytes(trf.tx_bytes)}${trf.cap_bytes !== null ? ` / ${formatMemBytes(trf.cap_bytes)}` : ""}`}>
              {`↑ ${formatMemBytes(trf.tx_bytes)}`}{trf.cap_bytes !== null && ` / ${formatMemBytes(trf.cap_bytes)}`}
            </span>
          </div>
          {trfPct !== null && <Meter pct={trfPct} tone={trafficTone(trf)} />}
          <div className="flex min-w-0 flex-wrap items-center gap-x-1.5 text-micro text-faint-foreground">
            {trf.rx_bytes !== null && <span className="tnum font-mono">{`↓ ${formatMemBytes(trf.rx_bytes)}`}</span>}
            {trf.est_usd !== null && (trf.cap_kind === "hard" || trf.est_usd > 0) && <span className="tnum font-mono text-muted-foreground">{`· $${trf.est_usd.toFixed(2)}`}</span>}
            {trf.tier && <span>· {trf.tier}</span>}
            {trf.cap_kind && <span>· {trf.cap_kind === "hard" ? t("硬上限", "hard cap") : t("免费额度", "free tier")}</span>}
            {trf.tripped && <span className="font-medium text-destructive">· {t("已熔断", "tripped")}</span>}
          </div>
        </div>
      )}

      <div className="flex flex-col gap-1.5">
        <div className="flex min-w-0 items-baseline justify-between gap-2">
          <span className="text-faint-foreground">CPU</span>
          <span className="tnum truncate text-muted-foreground">
            {node.load1 !== null ? `load1 ${node.load1.toFixed(2)}` : "—"}{node.cores !== null && ` / ${node.cores} ${t("核", "cores")}`}
          </span>
        </div>
        <Meter pct={node.cpu_pct} tone="cpu" />
        <div className="mt-0.5 flex min-w-0 items-baseline justify-between gap-2">
          <span className="text-faint-foreground">{t("内存", "Memory")}</span>
          <span className="tnum truncate text-muted-foreground">
            {node.mem_used_bytes === null && node.mem_total_bytes === null ? t("未上报", "unreported") : usedOfTotalText(node.mem_used_bytes, node.mem_total_bytes)}
            {node.mem_available_bytes !== null && t(` · 可用 ${formatMemBytes(node.mem_available_bytes)}`, ` · ${formatMemBytes(node.mem_available_bytes)} avail`)}
            {node.mem_used_pct !== null && ` · ${formatPct(node.mem_used_pct)}`}
          </span>
        </div>
        <Meter pct={node.mem_used_pct} tone="mem" />
      </div>

      <dl className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 border-t border-surface-border pt-2.5 text-micro">
        <dt className="truncate text-faint-foreground">{t("磁盘", "Disk")}</dt>
        <dd className="tnum min-w-0 text-foreground">
          <div className="truncate">{spaceText(disk, locale)}</div>
          {!compact && physDisks.length > 0 && (
            <ul className="mt-1 flex flex-col gap-0.5 text-muted-foreground">
              {physDisks.slice(0, 4).map((d) => (
                <li key={d.mount_point} className="flex min-w-0 items-baseline justify-between gap-2" title={`${d.mount_point} (${d.fs_type}, ${d.role}${d.read_only ? ", ro" : ""})`}>
                  <span className="truncate font-mono text-faint-foreground">{d.mount_point}</span>
                  <span className="tnum shrink-0">{formatMemBytes(d.avail_bytes)} / {formatMemBytes(d.total_bytes)} · {d.used_pct}%</span>
                </li>
              ))}
            </ul>
          )}
        </dd>
        {!compact && tmpfs !== null && (<><dt className="truncate text-faint-foreground">{t("沙箱内存盘", "Sandbox tmpfs")}</dt><dd className="tnum min-w-0 truncate text-foreground">{spaceText(tmpfs, locale)}</dd></>)}
        {!compact && node.gpu && (<><dt className="truncate text-faint-foreground">GPU</dt><dd className="min-w-0 truncate text-foreground" title={node.gpu}>{node.gpu}</dd></>)}
        {power && (<><dt className="truncate text-faint-foreground">{t("电源", "Power")}</dt><dd className="tnum min-w-0 truncate text-foreground">{power}</dd></>)}
        {(version || sha) && (
          <>
            <dt className="truncate text-faint-foreground">{t("版本", "Build")}</dt>
            <dd className="tnum min-w-0 truncate text-foreground">
              <span className="inline-flex min-w-0 items-baseline gap-1.5">
                {version && <span className="font-mono">{version}</span>}
                {sha && <span className={cx(INSET_CHIP, "px-1")}>{sha}</span>}
              </span>
            </dd>
          </>
        )}
        {node.rollout && (
          <>
            <dt className="truncate text-faint-foreground">{t("升级", "Rollout")}</dt>
            <dd className="tnum min-w-0 truncate text-foreground">
              {(() => {
                const [badge, dot, pulse] = ROLLOUT_CHIP[rolloutTone(node.rollout)];
                const label = rolloutText(node.rollout);
                return (
                  <span data-rollout-state={node.rollout.state} title={label} className={cx("inline-flex max-w-full items-center gap-1.5 rounded-chip px-1.5 py-px font-mono font-medium ring-1 ring-inset", badge)}>
                    <span aria-hidden="true" className={cx("size-1.5 shrink-0 rounded-full", dot, pulse && "animate-spawn-pulse")} />
                    <span className="truncate">{label}</span>
                  </span>
                );
              })()}
            </dd>
          </>
        )}
      </dl>

      <div className="mt-auto flex min-w-0 items-center justify-between gap-2 text-micro text-faint-foreground">
        <span className="truncate" title={absoluteTitle(node.last_seen_ms, locale)}>{t("上报", "seen")} <SeenAgo ms={node.last_seen_ms} locale={locale} /></span>
        <span className="tnum shrink-0">{t(`${node.samples_count} 采样`, `${node.samples_count} sample${node.samples_count === 1 ? "" : "s"}`)}</span>
      </div>
    </button>
  );
}

const TierBlock = ({ title, meta, children }: { title: string; meta: string; children: ReactNode }) => (
  <div className="flex min-w-0 flex-col gap-2">
    <div className={cx("flex min-w-0 flex-wrap items-baseline justify-between gap-x-2 px-1", CAPS_LABEL)}>
      <span>{title}</span>
      <span className="tnum normal-case tracking-normal text-faint-foreground">{meta}</span>
    </div>
    {children}
  </div>
);

export function NodeFleetSection(p: {
  profiles: readonly NodeProfile[]; selectedNode: string | null; locale: Locale;
  onPick: (name: string) => void; onWarm: (name: string) => void;
}) {
  const { profiles, selectedNode, locale, onPick, onWarm } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const [offlineOpen, setOfflineOpen] = useState(false);

  const compute = profiles.filter((x) => !x.inactive && x.tier === "compute");
  const workstation = profiles.filter((x) => !x.inactive && x.tier === "workstation");
  const edge = profiles.filter((x) => !x.inactive && x.tier === "edge");
  const inactive = profiles.filter((x) => x.inactive);
  const showOffline = offlineOpen || inactive.some((x) => x.node.name === selectedNode);

  const computeSpan = (idx: number): string =>
    compute.length === 1
      ? "lg:col-span-12"
      : compute.length === 2
        ? (compute[0]!.node.cores ?? 0) >= (compute[1]!.node.cores ?? 0) * 1.8
          ? idx === 0 ? "lg:col-span-7" : "lg:col-span-5"
          : "lg:col-span-6"
        : idx === 0 && (compute[0]!.node.cores ?? 0) >= 128 ? "lg:col-span-6" : "lg:col-span-4";

  const tierMeta = (list: readonly NodeProfile[]): string => {
    const cores = list.reduce((s, x) => s + (x.node.cores ?? 0), 0);
    const mem = list.reduce((s, x) => s + (x.node.mem_total_bytes ?? 0), 0);
    const tx = list.reduce((s, x) => s + (x.node.traffic?.tx_bytes ?? 0), 0);
    return [t(`${list.length} 台`, `${list.length} hosts`), cores > 0 ? `${cores}C` : null, mem > 0 ? formatMemBytes(mem) : null, tx > 0 ? `↑ ${formatMemBytes(tx)}` : null].filter(Boolean).join(" · ");
  };

  return (
    <section aria-label={t("节点硬件", "Node hardware")} className="flex min-w-0 flex-col gap-4">
      {profiles.length === 0 ? (
        <EmptyState title={t("尚无节点上报", "No node has reported yet")} />
      ) : (
        <>
          {compute.length > 0 && (
            <TierBlock title={t("算力集群", "Compute Cluster")} meta={tierMeta(compute)}>
              <div className="grid grid-cols-1 gap-3 lg:grid-cols-12 [&>*]:min-w-0">
                {compute.map((profile, idx) => (
                  <ProfileCard key={profile.node.name} profile={profile} selected={selectedNode === profile.node.name} compact={false} spanClass={computeSpan(idx)} locale={locale} onPick={() => onPick(profile.node.name)} onWarm={() => onWarm(profile.node.name)} />
                ))}
              </div>
            </TierBlock>
          )}
          {workstation.length > 0 && (
            <TierBlock title={t("工作站与总控", "Workstations & Coordinators")} meta={tierMeta(workstation)}>
              <div className="grid grid-cols-1 gap-3 md:grid-cols-2 [&>*]:min-w-0">
                {workstation.map((profile) => (
                  <ProfileCard key={profile.node.name} profile={profile} selected={selectedNode === profile.node.name} compact={false} locale={locale} onPick={() => onPick(profile.node.name)} onWarm={() => onWarm(profile.node.name)} />
                ))}
              </div>
            </TierBlock>
          )}
          {edge.length > 0 && (
            <TierBlock title={t("控面与跨境中继", "Control Plane & Relays")} meta={tierMeta(edge)}>
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 xl:grid-cols-4 [&>*]:min-w-0">
                {edge.map((profile) => (
                  <ProfileCard key={profile.node.name} profile={profile} selected={selectedNode === profile.node.name} compact locale={locale} onPick={() => onPick(profile.node.name)} onWarm={() => onWarm(profile.node.name)} />
                ))}
              </div>
            </TierBlock>
          )}
          {inactive.length > 0 && (
            <div className="flex min-w-0 flex-col gap-2 rounded-card border border-dashed border-surface-border bg-inset/45 p-2.5">
              <button
                type="button" aria-expanded={showOffline} onClick={() => setOfflineOpen((v) => !v)}
                className="sp-touch-hit flex min-h-8 w-full items-center gap-2 rounded-control px-2 py-1 text-left text-caption text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:min-h-9"
              >
                {showOffline ? <ChevronDown size={14} aria-hidden="true" /> : <ChevronRight size={14} aria-hidden="true" />}
                <span className="font-medium">{t(`已离线 / 冷备 (${inactive.length})`, `Offline / Standby (${inactive.length})`)}</span>
                <span className="min-w-0 flex-1 truncate font-mono text-micro text-faint-foreground">
                  {inactive.map((x) => `${x.node.name} (${nodeStateLabel(x.node.state, locale)})`).join(" · ")}
                </span>
              </button>
              {showOffline && (
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 xl:grid-cols-4 [&>*]:min-w-0">
                  {inactive.map((profile) => (
                    <ProfileCard key={profile.node.name} profile={profile} selected={selectedNode === profile.node.name} compact muted locale={locale} onPick={() => onPick(profile.node.name)} onWarm={() => onWarm(profile.node.name)} />
                  ))}
                </div>
              )}
            </div>
          )}
        </>
      )}
    </section>
  );
}
