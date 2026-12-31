import { trafficTone, type HardwareNode } from "../../hardware.ts";
import { tr, type Locale } from "../../i18n.ts";

export type NodeFormFactor = "rack" | "workstation" | "laptop" | "control" | "relay";
type NodeTier = "compute" | "workstation" | "edge";
type ScaleClass = "XL" | "L" | "M" | "S" | "XS";
type LabelAnchor = "left" | "bottom-left" | "top-right" | "bottom-right" | "right";

interface NodeGeo {
  hubId: string; city: string; shortCity: string; lon: number; lat: number; anchor: LabelAnchor;
}

export interface NodeProfile {
  node: HardwareNode;
  inactive: boolean;
  tier: NodeTier;
  formFactor: NodeFormFactor;
  scaleClass: ScaleClass;
  weightPct: number;
  coreSharePct: number | null;
  memSharePct: number | null;
  osArch: string;
  roleLabel: string;
  regionLabel: string;
  capabilities: string[];
  geo: NodeGeo;
}

export interface GeoHub {
  id: string; city: string; shortCity: string; x: number; y: number; anchor: LabelAnchor;
  profiles: NodeProfile[]; kind: "cluster" | "control" | "relay"; tone: "ok" | "warn" | "bad";
  txBytes: number; capBytes: number | null; tierTag: string | null;
}

export interface TopologyArc {
  id: string; from: GeoHub; to: GeoHub; dashed: boolean; tone: "ok" | "warn" | "bad";
  txBytes: number; curveBias: number;
}

const INACTIVE_STATES = new Set(["revoked", "standby", "lost"]);
const GIB = 1024 ** 3;
const TIER_ORDER: Record<NodeTier, number> = { compute: 0, workstation: 1, edge: 2 };
const CAP_LABELS: Record<string, [string, string]> = {
  "tier:tmpfs-bwrap": ["tmpfs 沙箱", "tmpfs sandbox"],
  "oge:games": ["OGE", "OGE"],
  lan: ["局域网", "LAN"],
  ipv6: ["IPv6", "IPv6"],
  "data:langlogic": ["语料库", "corpus"],
  "bridge-only": ["冷备桥接", "bridge standby"],
  "provider:tencent": ["腾讯云", "Tencent"],
  "provider:vultr": ["Vultr", "Vultr"],
  "tier:premium": ["PREMIUM", "PREMIUM"],
};

export const isInactiveNode = (node: Pick<HardwareNode, "state">): boolean =>
  INACTIVE_STATES.has(node.state);

export function projectGeo(lon: number, lat: number): [number, number] {
  const lw = lon < -25 ? lon + 360 : lon;
  return [
    Math.round((10 + ((lw + 25) / 360) * 900) * 10) / 10,
    Math.round((10 + ((76 - lat) / 132) * 248) * 10) / 10,
  ];
}

const labelVal = (labels: readonly string[], prefix: string): string =>
  (labels.find((l) => l.startsWith(prefix))?.slice(prefix.length).trim() ?? "").toLowerCase();

function formatOsArch(node: HardwareNode): string {
  const os = (node.os ?? "").trim().replace(/^darwin\b/i, "macOS").replace(/^macos\b/i, "macOS").replace(/^linux\b/i, "Linux");
  const arch = (node.arch ?? "").trim() === "aarch64" ? "arm64" : (node.arch ?? "").trim();
  return [os, arch].filter(Boolean).join(" · ");
}

function resolveGeo(node: HardwareNode, locale: Locale): NodeGeo {
  const region = labelVal(node.labels, "region:");
  const provider = labelVal(node.labels, "provider:");
  const name = node.name.toLowerCase();
  const t = (zh: string, en: string) => tr(locale, zh, en);
  if (region.includes("asia-east2") || name.includes("hk"))
    return { hubId: "hk", city: t("香港", "Hong Kong"), shortCity: "HK", lon: 114.2, lat: 22.3, anchor: "bottom-left" };
  if (region.includes("us-west2") || (node.kind === "control-plane" && node.traffic?.tier === "STANDARD"))
    return { hubId: "us-la", city: t("美西 · 洛杉矶", "US West · LA"), shortCity: "LA", lon: -118.2, lat: 34.0, anchor: "bottom-right" };
  if (region.includes("us-west") || provider === "vultr" || name.includes("vultr"))
    return { hubId: "us-wa", city: t("美西 · 西雅图", "US West · WA"), shortCity: "SEA", lon: -122.3, lat: 47.6, anchor: "top-right" };
  if (region.includes("us-east"))
    return { hubId: "us-east", city: t("美东", "US East"), shortCity: "US-E", lon: -74.0, lat: 40.7, anchor: "right" };
  if (region.startsWith("eu-"))
    return { hubId: "eu", city: t("欧洲", "Europe"), shortCity: "EU", lon: 8.7, lat: 50.1, anchor: "right" };
  if (region.includes("ap-northeast") || region.includes("tokyo"))
    return { hubId: "jp", city: t("东京", "Tokyo"), shortCity: "TYO", lon: 139.7, lat: 35.7, anchor: "right" };
  if (region.includes("ap-southeast") || region.includes("sg"))
    return { hubId: "sg", city: t("新加坡", "Singapore"), shortCity: "SG", lon: 103.8, lat: 1.3, anchor: "bottom-left" };
  if (region === "cn" || provider === "tencent" || name === "tx")
    return { hubId: "cn-edge", city: t("中国 · 边缘", "CN · Edge"), shortCity: "CN", lon: 121.5, lat: 31.2, anchor: "right" };
  return { hubId: "cn-bj", city: t("北京 · 算力/局域网", "Beijing · Compute/LAN"), shortCity: "BJ", lon: 116.4, lat: 39.9, anchor: "left" };
}

function formFactorOf(node: HardwareNode): NodeFormFactor {
  if (node.kind === "control-plane") return "control";
  if (node.kind === "relay") return "relay";
  const os = (node.os ?? "").toLowerCase();
  return os.includes("darwin") || os.includes("mac") || node.power !== null ? "laptop" : (node.cores ?? 0) >= 32 ? "rack" : "workstation";
}

function roleLabelOf(node: HardwareNode, ff: NodeFormFactor, hubId: string, locale: Locale): string {
  const t = (zh: string, en: string) => tr(locale, zh, en);
  if (ff === "control") return t("公网控制面", "Control Plane");
  if (ff === "relay") {
    if (hubId === "hk") return t("亚太高速中继", "APAC Premium");
    if (hubId === "us-wa") return t("美西大流量中继", "US Bulk Relay");
    if (hubId === "cn-edge") return t("国内边缘节点", "CN Web Edge");
    return t("边缘中继", "Edge Relay");
  }
  if (ff === "laptop") return t("总控笔记本", "Coordinator");
  if (node.labels.includes("bridge-only")) return t("冷备桥接", "Bridge Standby");
  return ff === "rack" ? ((node.cores ?? 0) >= 128 ? t("旗舰算力", "Flagship Compute") : t("算力节点", "Compute")) : t("裸机工作站", "Workstation");
}

const scaleClassOf = (c: number | null): ScaleClass =>
  (c ?? 0) >= 128 ? "XL" : (c ?? 0) >= 32 ? "L" : (c ?? 0) >= 12 ? "M" : (c ?? 0) >= 6 ? "S" : "XS";

function capabilitiesOf(node: HardwareNode, locale: Locale): string[] {
  const out: string[] = [];
  const push = (v: string) => { if (v && !out.includes(v) && out.length < 3) out.push(v); };
  for (const label of node.labels) {
    const pair = Object.hasOwn(CAP_LABELS, label) ? CAP_LABELS[label] : undefined;
    if (pair) push(tr(locale, pair[0], pair[1]));
  }
  if (node.gpu && !node.gpu.toLowerCase().includes("lavapipe")) push("GPU");
  if (node.traffic?.tier && node.kind === "control-plane") push(node.traffic.tier);
  return out;
}

const capacityScore = (n: HardwareNode): number =>
  (n.cores ?? 1) + (n.mem_total_bytes ? n.mem_total_bytes / GIB / 8 : 0);

export function profileNodes(nodes: readonly HardwareNode[], locale: Locale): NodeProfile[] {
  const active = nodes.filter((n) => !isInactiveNode(n));
  const maxScore = Math.max(1, ...active.map(capacityScore));
  const totalCores = active.reduce((s, n) => s + (n.cores ?? 0), 0);
  const totalMem = active.reduce((s, n) => s + (n.mem_total_bytes ?? 0), 0);
  return nodes
    .map((node): NodeProfile => {
      const inactive = isInactiveNode(node);
      const tier: NodeTier = node.kind === "control-plane" || node.kind === "relay" ? "edge" : (node.cores ?? 0) >= 32 ? "compute" : "workstation";
      const formFactor = formFactorOf(node);
      const geo = resolveGeo(node, locale);
      return {
        node, inactive, tier, formFactor,
        scaleClass: scaleClassOf(node.cores),
        weightPct: Math.round(Math.max(12, Math.min(100, Math.sqrt(capacityScore(node) / maxScore) * 100))),
        coreSharePct: !inactive && totalCores > 0 && node.cores ? Math.round((node.cores / totalCores) * 100) : null,
        memSharePct: !inactive && totalMem > 0 && node.mem_total_bytes ? Math.round((node.mem_total_bytes / totalMem) * 100) : null,
        osArch: formatOsArch(node),
        roleLabel: roleLabelOf(node, formFactor, geo.hubId, locale),
        regionLabel: geo.city,
        capabilities: capabilitiesOf(node, locale),
        geo,
      };
    })
    .sort((a, b) => {
      if (a.inactive !== b.inactive) return a.inactive ? 1 : -1;
      if (TIER_ORDER[a.tier] !== TIER_ORDER[b.tier]) return TIER_ORDER[a.tier] - TIER_ORDER[b.tier];
      if (a.tier === "edge") {
        if ((a.node.kind === "control-plane") !== (b.node.kind === "control-plane")) return a.node.kind === "control-plane" ? -1 : 1;
        const txDiff = (b.node.traffic?.tx_bytes ?? 0) - (a.node.traffic?.tx_bytes ?? 0);
        if (txDiff !== 0) return txDiff;
      }
      return capacityScore(b.node) - capacityScore(a.node) || a.node.name.localeCompare(b.node.name);
    });
}

function hubTone(list: readonly NodeProfile[]): "ok" | "warn" | "bad" {
  let tone: "ok" | "warn" | "bad" = "ok";
  for (const p of list) {
    if (p.node.state === "lost" || p.node.state === "revoked" || p.node.traffic?.tripped) return "bad";
    if (p.node.state === "degraded" || p.node.state === "drained") tone = "warn";
    const tt = p.node.traffic ? trafficTone(p.node.traffic) : "ok";
    if (tt === "bad") return "bad";
    if (tt === "warn") tone = "warn";
  }
  return tone;
}

export function buildTopology(profiles: readonly NodeProfile[]): {
  hubs: GeoHub[]; arcs: TopologyArc[]; totalTxBytes: number; inactiveCount: number;
} {
  const active = profiles.filter((p) => !p.inactive);
  const byHub = new Map<string, NodeProfile[]>();
  for (const p of active) {
    const list = byHub.get(p.geo.hubId) ?? [];
    list.push(p);
    byHub.set(p.geo.hubId, list);
  }
  const hubs: GeoHub[] = [...byHub.entries()].map(([id, list]) => {
    const lead = list[0]!;
    const [x, y] = projectGeo(lead.geo.lon, lead.geo.lat);
    return {
      id, city: lead.geo.city, shortCity: lead.geo.shortCity, x, y, anchor: lead.geo.anchor, profiles: list,
      kind: list.length === 1 && lead.node.kind === "control-plane" ? "control" : list.every((p) => p.node.kind === "relay") ? "relay" : "cluster",
      tone: hubTone(list),
      txBytes: list.reduce((s, p) => s + (p.node.traffic?.tx_bytes ?? 0), 0),
      capBytes: list.length === 1 ? (lead.node.traffic?.cap_bytes ?? null) : null,
      tierTag: list.length === 1 ? (lead.node.traffic?.tier ?? null) : null,
    };
  });
  const hubOf = (id: string) => hubs.find((h) => h.id === id) ?? null;
  const origin = hubOf("cn-bj") ?? hubs.find((h) => h.kind === "cluster") ?? hubs[0] ?? null;
  const arcs: TopologyArc[] = [];
  if (origin) {
    for (const target of hubs) {
      if (target.id === origin.id) continue;
      arcs.push({
        id: `${origin.id}->${target.id}`, from: origin, to: target, dashed: target.id === "cn-edge",
        tone: target.tone, txBytes: target.txBytes,
        curveBias: target.id === "us-wa" ? -38 : target.kind === "control" ? -10 : target.id === "hk" ? 14 : 6,
      });
    }
    const hk = hubOf("hk");
    const ctrl = hubs.find((h) => h.kind === "control" && h.id !== origin.id);
    if (hk && ctrl) arcs.push({ id: `${hk.id}->${ctrl.id}`, from: hk, to: ctrl, dashed: true, tone: "ok", txBytes: 0, curveBias: 42 });
  }
  return {
    hubs, arcs,
    totalTxBytes: active.reduce((s, p) => s + (p.node.traffic?.tx_bytes ?? 0), 0),
    inactiveCount: profiles.length - active.length,
  };
}
