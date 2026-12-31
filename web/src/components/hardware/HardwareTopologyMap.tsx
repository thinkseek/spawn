import { useState } from "react";
import { Globe } from "lucide-react";

import { formatMemBytes } from "../../hardware";
import { cx, tr, type Locale } from "../ui";
import { buildTopology, type GeoHub, type NodeProfile, type TopologyArc } from "./hardwareProfile";

const WORLD_LAND_PATHS = [
  "M50.0,83.3L50.0,72.0L67.5,70.1L62.5,62.6L77.5,57.0L92.5,51.3L97.5,43.8L85.0,38.2L107.5,25.0L142.5,19.4L177.5,25.0L217.5,21.3L252.5,17.5L327.5,13.8L410.0,17.5L502.5,28.8L497.5,40.1L472.5,47.6L427.5,51.3L422.5,66.4L400.0,73.9L395.0,87.0L387.5,81.4L377.5,77.6L370.0,81.4L377.5,94.5L372.5,105.8L357.5,111.5L342.5,113.3L345.0,130.2L330.0,150.9L322.5,141.5L315.0,122.7L297.5,111.5L272.5,126.5L265.0,137.8L252.5,115.2L237.5,105.8L212.5,103.9L220.0,111.5L182.5,128.4L170.0,113.3L157.5,96.4L162.5,85.2L140.0,83.3L130.0,81.4L117.5,77.6L105.0,70.1L90.0,70.1L80.0,73.9L60.0,85.2Z",
  "M57.5,58.8L60.0,49.5L67.5,43.8L77.5,53.2L75.0,57.0Z",
  "M30.0,124.6L40.0,100.2L57.5,87.0L97.5,83.3L102.5,90.8L135.0,94.5L152.5,94.5L180.0,130.2L200.0,132.1L175.0,156.5L172.5,181.0L155.0,201.6L122.5,216.7L110.0,203.5L102.5,175.3L95.0,145.3L77.5,141.5L52.5,143.4L32.5,132.1Z",
  "M182.5,199.8L195.0,177.2L197.5,182.8L187.5,199.8Z",
  "M397.5,92.7L410.0,88.9L422.5,85.2L425.0,75.8L435.0,70.1L427.5,68.2L420.0,81.4L412.5,87.0L400.0,88.9Z",
  "M373.0,110.5L376.5,105.4L377.0,107.7L374.5,111.5Z",
  "M372.5,119.0L380.0,126.5L387.5,139.6L382.5,139.6L375.0,128.4Z",
  "M310.0,143.4L322.5,150.9L335.0,164.1L330.0,164.1L317.5,149.0Z",
  "M337.5,165.0L357.5,168.2L355.0,169.3L337.5,166.3Z",
  "M345.0,150.9L365.0,141.5L370.0,150.9L362.5,158.4L350.0,158.4Z",
  "M402.5,156.5L425.0,158.4L447.5,171.6L440.0,171.6L412.5,162.2Z",
  "M357.5,194.1L377.5,186.6L397.5,175.3L412.5,175.3L427.5,173.5L437.5,188.5L455.0,205.4L447.5,222.3L422.5,224.2L400.0,212.9L360.0,216.7L355.0,201.6Z",
  "M505.0,218.5L517.5,224.2L500.0,235.5L490.0,239.2L497.5,231.7L507.5,226.1Z",
  "M842.5,40.1L862.5,40.1L907.5,19.4L882.5,13.8L837.5,25.0Z",
  "M557.5,40.1L562.5,25.0L622.5,21.3L685.0,23.2L742.5,25.0L777.5,36.3L812.5,40.1L835.0,55.1L807.5,70.1L797.5,73.9L785.0,87.0L770.0,105.8L765.0,96.4L747.5,98.3L730.0,103.9L732.5,117.1L755.0,113.3L765.0,134.0L777.5,137.8L762.5,135.9L742.5,124.6L710.0,115.2L697.5,107.7L680.0,92.7L667.5,81.4L662.5,62.6L632.5,43.8L592.5,40.1Z",
  "M762.5,111.5L785.0,115.2L782.5,113.3L765.0,109.6Z",
  "M777.5,135.9L795.0,130.2L820.0,134.0L847.5,150.9L885.0,164.1L877.5,181.0L867.5,196.0L840.0,216.7L810.0,231.7L800.0,254.2L787.5,243.0L795.0,209.2L795.0,186.6L770.0,162.2L775.0,149.0Z",
] as const;

const GRATICULE_Y = [46, 100, 154, 208] as const;
const GRATICULE_X = [160, 310, 460, 610, 760] as const;
const HALO = { paintOrder: "stroke", stroke: "var(--surface)", strokeWidth: 3.5, strokeLinejoin: "round" as const };
const toneDotCls = (tone: "ok" | "warn" | "bad"): string =>
  tone === "bad" ? "bg-fail-mark" : tone === "warn" ? "bg-wait-mark" : "bg-ok-mark";
const toneStroke = (tone: "ok" | "warn" | "bad", active: boolean): string =>
  tone === "bad" ? "var(--fail-mark)" : tone === "warn" ? "var(--wait-mark)" : active ? "var(--accent)" : "var(--ink-2)";

function arcGeometry(arc: TopologyArc): { d: string; midX: number; midY: number } {
  const cx = (arc.from.x + arc.to.x) / 2;
  const cy = (arc.from.y + arc.to.y) / 2 + arc.curveBias;
  return {
    d: `M${arc.from.x},${arc.from.y} Q${cx.toFixed(1)},${cy.toFixed(1)} ${arc.to.x},${arc.to.y}`,
    midX: 0.25 * arc.from.x + 0.5 * cx + 0.25 * arc.to.x,
    midY: 0.25 * arc.from.y + 0.5 * cy + 0.25 * arc.to.y,
  };
}

function hubCallout(hub: GeoHub): { lx: number; ly: number; textAnchor: "start" | "end" } {
  if (hub.anchor === "left") return { lx: hub.x - 16, ly: hub.y - 14, textAnchor: "end" };
  if (hub.anchor === "bottom-left") return { lx: hub.x - 14, ly: hub.y + 20, textAnchor: "end" };
  if (hub.anchor === "top-right") return { lx: hub.x + 16, ly: hub.y - 14, textAnchor: "start" };
  if (hub.anchor === "bottom-right") return { lx: hub.x + 18, ly: hub.y + 20, textAnchor: "start" };
  return { lx: hub.x + 14, ly: hub.y + 3, textAnchor: "start" };
}

function hubMetricText(hub: GeoHub, locale: Locale): string {
  if (hub.txBytes > 0) {
    return hub.capBytes ? `↑ ${formatMemBytes(hub.txBytes)} / ${formatMemBytes(hub.capBytes)}` : `↑ ${formatMemBytes(hub.txBytes)}`;
  }
  const cores = hub.profiles.reduce((s, p) => s + (p.node.cores ?? 0), 0);
  return cores > 0
    ? tr(locale, `${hub.profiles.length} 节点 · ${cores}C`, `${hub.profiles.length} nodes · ${cores}C`)
    : tr(locale, `${hub.profiles.length} 节点`, `${hub.profiles.length} nodes`);
}

export function HardwareTopologyMap(p: {
  profiles: readonly NodeProfile[];
  selectedNode: string | null;
  locale: Locale;
  onPick: (name: string | null) => void;
  onWarm: (name: string | null) => void;
}) {
  const { profiles, selectedNode, locale, onPick, onWarm } = p;
  const t = (zh: string, en: string) => tr(locale, zh, en);
  const [hoveredHub, setHoveredHub] = useState<string | null>(null);
  const { hubs, arcs, totalTxBytes, inactiveCount } = buildTopology(profiles);
  if (hubs.length === 0) return null;

  const isHubSelected = (hub: GeoHub): boolean =>
    selectedNode !== null && hub.profiles.some((item) => item.node.name === selectedNode);
  const pickHub = (hub: GeoHub) => {
    if (hub.profiles.length === 1) return onPick(hub.profiles[0]!.node.name);
    const idx = hub.profiles.findIndex((item) => item.node.name === selectedNode);
    onPick(idx < 0 ? hub.profiles[0]!.node.name : hub.profiles[idx + 1]?.node.name ?? null);
  };

  return (
    <div role="region" aria-label={t("全球节点拓扑与流量路线", "Global topology and traffic routes")} data-testid="hardware-topology-map" className="min-w-0 overflow-hidden rounded-card bg-surface shadow-card">
      <div className="flex min-h-10 flex-wrap items-center gap-x-3 gap-y-1 border-b border-surface-border px-4 py-2">
        <span className="inline-flex items-center gap-2 text-label font-semibold text-foreground">
          <Globe size={14} className="shrink-0 text-muted-foreground" aria-hidden="true" />
          {t("全球节点与流量拓扑", "Global Topology & Traffic Routes")}
        </span>
        <span className="tnum ml-auto flex flex-wrap items-center gap-x-2.5 gap-y-0.5 text-caption text-muted-foreground">
          <span>{t(`${profiles.length - inactiveCount} 在线 · ${hubs.length} 区域`, `${profiles.length - inactiveCount} live · ${hubs.length} regions`)}</span>
          {totalTxBytes > 0 && <span>{t(`月出站 ↑ ${formatMemBytes(totalTxBytes)}`, `Monthly ↑ ${formatMemBytes(totalTxBytes)}`)}</span>}
          {inactiveCount > 0 && <span className="text-faint-foreground">{t(`${inactiveCount} 离线已折叠`, `${inactiveCount} offline folded`)}</span>}
        </span>
      </div>

      <div className="relative bg-page/70 px-2 pt-1.5 sm:px-3">
        <svg viewBox="24 14 878 232" role="img" aria-label={t("太平洋视角黑白世界拓扑图", "Pacific-centered monochrome world topology map")} className="mx-auto block h-auto max-h-[250px] w-full select-none">
          <g stroke="var(--line)" strokeWidth="0.6" strokeDasharray="2 4" opacity="0.55">
            {GRATICULE_Y.map((y) => <line key={`lat-${y}`} x1="24" y1={y} x2="902" y2={y} />)}
            {GRATICULE_X.map((x) => <line key={`lon-${x}`} x1={x} y1="14" x2={x} y2="246" />)}
          </g>
          <g fill="color-mix(in oklch, var(--ink) 8%, var(--inset))" stroke="var(--line-strong)" strokeWidth="0.75" strokeLinejoin="round">
            {WORLD_LAND_PATHS.map((d, i) => <path key={i} d={d} />)}
          </g>
          <g fill="none">
            {arcs.map((arc) => {
              const { d, midX, midY } = arcGeometry(arc);
              const lit = hoveredHub === arc.from.id || hoveredHub === arc.to.id || isHubSelected(arc.from) || isHubSelected(arc.to);
              const showBadge = arc.txBytes > 0 && !arc.dashed && Math.abs(arc.to.x - arc.from.x) > 120;
              return (
                <g key={arc.id}>
                  <path
                    d={d} stroke={toneStroke(arc.tone, lit)} strokeWidth={lit ? 2 : arc.dashed ? 1.1 : 1.45}
                    strokeDasharray={arc.dashed ? "3 4" : undefined} opacity={arc.dashed ? 0.55 : lit ? 0.95 : 0.72}
                    className={!arc.dashed ? "presence-anim-relay" : undefined}
                  />
                  {showBadge && (
                    <g transform={`translate(${midX.toFixed(1)},${(midY - 2).toFixed(1)})`}>
                      <rect x="-38" y="-9" width="76" height="16" rx="8" fill="var(--surface)" stroke="var(--line-strong)" strokeWidth="0.8" />
                      <text x="0" y="2.5" textAnchor="middle" fill={arc.tone === "warn" ? "var(--wait-ink)" : arc.tone === "bad" ? "var(--fail-ink)" : "var(--ink-2)"} style={{ fontSize: "9.5px", fontFamily: "var(--font-mono)", fontVariantNumeric: "tabular-nums" }}>
                        {`↑ ${formatMemBytes(arc.txBytes)}`}
                      </text>
                    </g>
                  )}
                </g>
              );
            })}
          </g>
          {hubs.map((hub) => {
            const selected = isHubSelected(hub);
            const hovered = hoveredHub === hub.id;
            const { lx, ly, textAnchor } = hubCallout(hub);
            const r = hub.kind === "cluster" ? 5.5 : hub.kind === "control" ? 4.8 : 4;
            const fill = hub.tone === "bad" ? "var(--fail-mark)" : hub.tone === "warn" ? "var(--wait-mark)" : selected ? "var(--accent)" : "var(--ink)";
            const titleText = hub.profiles.length === 1 ? hub.profiles[0]!.node.name : hub.city;
            return (
              <g
                key={hub.id} role="button" tabIndex={0} aria-label={`${titleText} (${hubMetricText(hub, locale)})`}
                onClick={() => pickHub(hub)}
                onKeyDown={(e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); pickHub(hub); } }}
                onMouseEnter={() => { setHoveredHub(hub.id); if (hub.profiles.length === 1) onWarm(hub.profiles[0]!.node.name); }}
                onMouseLeave={() => setHoveredHub(null)}
                className="cursor-pointer outline-none"
              >
                {(hub.kind === "cluster" || selected || hovered) && (
                  <circle cx={hub.x} cy={hub.y} r={r + 5.5} fill="none" stroke={selected ? "var(--accent)" : fill} strokeWidth={selected ? 1.6 : 1} opacity={selected ? 0.9 : 0.35} />
                )}
                <circle cx={hub.x} cy={hub.y} r={r} fill={fill} stroke="var(--surface)" strokeWidth="1.8" />
                <line x1={hub.x} y1={hub.y} x2={lx + (textAnchor === "end" ? 3 : -3)} y2={ly} stroke="var(--line-strong)" strokeWidth="0.75" opacity="0.75" />
                <text x={lx} y={ly - 1} textAnchor={textAnchor} fill="var(--ink)" style={{ ...HALO, fontSize: "10.5px", fontWeight: 600 }}>{titleText}</text>
                <text x={lx} y={ly + 11} textAnchor={textAnchor} fill={hub.tone === "warn" ? "var(--wait-ink)" : hub.tone === "bad" ? "var(--fail-ink)" : "var(--ink-2)"} style={{ ...HALO, fontSize: "9.5px", fontFamily: "var(--font-mono)", fontVariantNumeric: "tabular-nums" }}>
                  {hubMetricText(hub, locale)}
                </text>
              </g>
            );
          })}
        </svg>
      </div>

      <div className="flex flex-wrap items-center gap-1.5 border-t border-surface-border px-3 py-2 sm:px-4">
        {hubs.map((hub) => {
          const selected = isHubSelected(hub);
          const single = hub.profiles.length === 1 ? hub.profiles[0]! : null;
          return (
            <button
              key={hub.id} type="button" aria-current={selected ? "true" : undefined} onClick={() => pickHub(hub)}
              onPointerEnter={() => { setHoveredHub(hub.id); if (single) onWarm(single.node.name); }}
              onPointerLeave={() => setHoveredHub(null)}
              className={cx(
                "inline-flex min-h-7 max-w-full items-center gap-1.5 rounded-chip px-2 py-1 text-micro transition-colors pointer-coarse:min-h-11",
                "focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring",
                selected ? "bg-selected text-foreground ring-1 ring-accent" : "bg-inset text-muted-foreground shadow-hairline hover:bg-surface-hover hover:text-foreground",
              )}
            >
              <span aria-hidden="true" className={cx("size-1.5 shrink-0 rounded-full", toneDotCls(hub.tone))} />
              <span className="truncate font-medium text-foreground">{single ? `${single.node.name} · ${hub.shortCity}` : hub.city}</span>
              <span className="tnum shrink-0 font-mono text-faint-foreground">{hubMetricText(hub, locale)}</span>
              {hub.tierTag && <span className="shrink-0 font-mono text-faint-foreground">{hub.tierTag}</span>}
            </button>
          );
        })}
      </div>
    </div>
  );
}
