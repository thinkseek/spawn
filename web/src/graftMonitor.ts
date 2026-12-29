import { peekApi, readApi } from "./api.ts";
import { readNonNeg, readObjectOrNull as obj, readOptionalNumber as num, readTrimmedText as txt } from "./wire.ts";

export const GRAFT_MONITOR_WINDOWS = ["1h", "24h", "7d"] as const;
export type GraftMonitorWindow = (typeof GRAFT_MONITOR_WINDOWS)[number];

export interface GraftSeriesPoint {
  at_ms: number; ts: string; rss_mib: number; metrics_ms: number; cp_state_mib: number;
  alerts: string[]; l1_actions: string[];
}
export interface GraftHostCard {
  host: string; stale: boolean; age_ms: number;
  latest: {
    ts: string; at_ms: number; commit: string; active: boolean; nrestarts: number;
    rss_mib: number; rss_anon_mib: number; cp_state_mib: number; health_ok: boolean;
    metrics_ms: number; repos: number; unhealthy_peers: string[]; l1_actions: string[]; alerts: string[];
    shadow_ms: number | null; public_ok: boolean | null; public_ms: number | null; public_304: boolean | null;
    guardian_live: boolean | null; guardian_cwd_deleted: boolean | null;
    dp_repos_mib: number | null; obs_checked: number | null; obs_drift_count: number | null;
    pr_verify_ok: boolean | null; pr_verify_age_s: number | null; pr_verify_outbox: number | null;
  };
  stats: { samples: number; rss_min_mib: number; rss_avg_mib: number; rss_max_mib: number; metrics_avg_ms: number; metrics_max_ms: number; alert_ticks: number; l1_heal_ticks: number };
  series: GraftSeriesPoint[];
  recent_events: Array<{ at_ms: number; ts: string; alerts: string[]; l1_actions: string[]; rss_mib: number }>;
}
export interface GraftMonitorResponse {
  generated_at_ms: number; window: GraftMonitorWindow;
  summary: { status: "healthy" | "attention" | "degraded"; hosts_total: number; hosts_healthy: number; hosts_stale: number; total_rss_mib: number; unhealthy_peers: number; open_alerts: number; guardians_live: number; guardians_total: number; l1_heals_window: number; console_url: string };
  thresholds: { rss_warn_mib: number; rss_heal_mib: number; cp_state_warn_mib: number; metrics_ms_warn: number; shadow_ms_warn: number };
  live_primary: {
    configured: boolean; healthy: boolean; commit: string; version: string; uptime_secs: number; error: string | null; unhealthy_peers: string[];
    staged_peers: Array<{ repo: string; branch: string; staged_oid: string; staged_at: string; staged_age_secs: number }>;
    totals: { lands_ok: number; train_executes: number; changes_queued: number; quarantine_rejected: number };
    repos: Array<{ repo: string; mode: string; open_changes: number; peer_state: string; relation: string; failures: number; last_synced_oid: string; staged_oid: string; staged_at: string; last_error: string }>;
  };
  hosts: GraftHostCard[];
  guardians: Array<{ node: string; node_status: string; enabled: boolean; state: string; engine: string; model: string; terminal: string; restarts: number; activity: string; error: string }>;
  alerts: Array<{ key: string; kind: string; state: string; subject: string; text: string; fired_at_ms: number; cleared_at_ms: number | null }>;
}

const arr = <T,>(raw: unknown, map: (x: unknown) => T | null): T[] =>
  Array.isArray(raw) ? raw.map(map).filter((x): x is T => x !== null) : [];
const strArr = (raw: unknown): string[] => arr(raw, (x) => (typeof x === "string" ? x : null));
const optBool = (v: unknown): boolean | null => (typeof v === "boolean" ? v : null);

export const graftMonitorUrl = (w: GraftMonitorWindow = "24h"): string =>
  `/api/graft/monitor?window=${GRAFT_MONITOR_WINDOWS.includes(w) ? w : "24h"}`;

const CONTROL_OR_WS = /[\u0000-\u0020\u007f]/;

function pageOrigin(): string {
  if (typeof window !== "undefined" && typeof window.location?.origin === "string" && window.location.origin !== "null")
    return window.location.origin;
  return "http://localhost";
}

export function safeConsoleUrl(raw: string | null | undefined): string {
  const value = (raw ?? "").trim();
  if (CONTROL_OR_WS.test(value) || value.includes("\\")) return "/graft/";
  if (value.startsWith("/") && !value.startsWith("//")) {
    try {
      const origin = pageOrigin();
      const parsed = new URL(value, origin);
      if (parsed.origin === origin) return value;
    } catch {
      /* malformed URL */
    }
  }
  if (/^https?:\/\//i.test(value)) {
    try {
      const parsed = new URL(value);
      if (parsed.protocol === "http:" || parsed.protocol === "https:") return value;
    } catch {
      /* malformed URL */
    }
  }
  return "/graft/";
}

export function normalizeGraftMonitor(raw: unknown): GraftMonitorResponse {
  const root = obj(raw), sum = obj(root?.summary), lp = obj(root?.live_primary), thr = obj(root?.thresholds);
  if (!root || !sum) throw new Error("invalid graft monitor payload");
  const w = txt(root.window), st = txt(sum.status);
  return {
    generated_at_ms: readNonNeg(root.generated_at_ms),
    window: w === "1h" || w === "7d" ? w : "24h",
    summary: {
      status: st === "degraded" || st === "attention" ? st : "healthy",
      hosts_total: readNonNeg(sum.hosts_total), hosts_healthy: readNonNeg(sum.hosts_healthy),
      hosts_stale: readNonNeg(sum.hosts_stale), total_rss_mib: readNonNeg(sum.total_rss_mib),
      unhealthy_peers: readNonNeg(sum.unhealthy_peers), open_alerts: readNonNeg(sum.open_alerts),
      guardians_live: readNonNeg(sum.guardians_live), guardians_total: readNonNeg(sum.guardians_total),
      l1_heals_window: readNonNeg(sum.l1_heals_window), console_url: safeConsoleUrl(txt(sum.console_url)),
    },
    thresholds: {
      rss_warn_mib: readNonNeg(thr?.rss_warn_mib) || 256, rss_heal_mib: readNonNeg(thr?.rss_heal_mib) || 512,
      cp_state_warn_mib: readNonNeg(thr?.cp_state_warn_mib) || 64, metrics_ms_warn: readNonNeg(thr?.metrics_ms_warn) || 150,
      shadow_ms_warn: readNonNeg(thr?.shadow_ms_warn) || 30000,
    },
    live_primary: {
      configured: lp?.configured === true, healthy: lp?.healthy === true,
      commit: txt(lp?.commit) ?? "", version: txt(lp?.version) ?? "", uptime_secs: readNonNeg(lp?.uptime_secs),
      error: txt(lp?.error), unhealthy_peers: strArr(lp?.unhealthy_peers),
      staged_peers: arr(lp?.staged_peers, (it) => {
        const s = obj(it), repo = txt(s?.repo);
        return s && repo ? { repo, branch: txt(s.branch) ?? "", staged_oid: txt(s.staged_oid) ?? "", staged_at: txt(s.staged_at) ?? "", staged_age_secs: readNonNeg(s.staged_age_secs) } : null;
      }),
      totals: (() => {
        const tot = obj(lp?.totals);
        return { lands_ok: readNonNeg(tot?.lands_ok), train_executes: readNonNeg(tot?.train_executes), changes_queued: readNonNeg(tot?.changes_queued), quarantine_rejected: readNonNeg(tot?.quarantine_rejected) };
      })(),
      repos: arr(lp?.repos, (it) => {
        const r = obj(it), repo = txt(r?.repo);
        return r && repo ? { repo, mode: txt(r.mode) ?? "", open_changes: readNonNeg(r.open_changes), peer_state: txt(r.peer_state) ?? "", relation: txt(r.relation) ?? "", failures: readNonNeg(r.failures), last_synced_oid: txt(r.last_synced_oid) ?? "", staged_oid: txt(r.staged_oid) ?? "", staged_at: txt(r.staged_at) ?? "", last_error: txt(r.last_error) ?? "" } : null;
      }),
    },
    hosts: arr(root.hosts, (it) => {
      const c = obj(it), lat = obj(c?.latest), stc = obj(c?.stats), host = txt(c?.host);
      if (!c || !lat || !stc || !host) return null;
      return {
        host, stale: c.stale === true, age_ms: readNonNeg(c.age_ms),
        latest: {
          ts: txt(lat.ts) ?? "", at_ms: readNonNeg(lat.at_ms), commit: txt(lat.commit) ?? "",
          active: lat.active === true, nrestarts: readNonNeg(lat.nrestarts), rss_mib: readNonNeg(lat.rss_mib),
          rss_anon_mib: readNonNeg(lat.rss_anon_mib), cp_state_mib: readNonNeg(lat.cp_state_mib),
          health_ok: lat.health_ok === true, metrics_ms: readNonNeg(lat.metrics_ms), repos: readNonNeg(lat.repos),
          unhealthy_peers: strArr(lat.unhealthy_peers), l1_actions: strArr(lat.l1_actions), alerts: strArr(lat.alerts),
          shadow_ms: num(lat.shadow_ms), public_ok: optBool(lat.public_ok), public_ms: num(lat.public_ms),
          public_304: optBool(lat.public_304), guardian_live: optBool(lat.guardian_live), guardian_cwd_deleted: optBool(lat.guardian_cwd_deleted),
          dp_repos_mib: num(lat.dp_repos_mib), obs_checked: num(lat.obs_checked), obs_drift_count: num(lat.obs_drift_count),
          pr_verify_ok: optBool(lat.pr_verify_ok), pr_verify_age_s: num(lat.pr_verify_age_s), pr_verify_outbox: num(lat.pr_verify_outbox),
        },
        stats: { samples: readNonNeg(stc.samples), rss_min_mib: readNonNeg(stc.rss_min_mib), rss_avg_mib: readNonNeg(stc.rss_avg_mib), rss_max_mib: readNonNeg(stc.rss_max_mib), metrics_avg_ms: readNonNeg(stc.metrics_avg_ms), metrics_max_ms: readNonNeg(stc.metrics_max_ms), alert_ticks: readNonNeg(stc.alert_ticks), l1_heal_ticks: readNonNeg(stc.l1_heal_ticks) },
        series: arr(c.series, (pt) => { const p = obj(pt); return p ? { at_ms: readNonNeg(p.at_ms), ts: txt(p.ts) ?? "", rss_mib: readNonNeg(p.rss_mib), metrics_ms: readNonNeg(p.metrics_ms), cp_state_mib: readNonNeg(p.cp_state_mib), alerts: strArr(p.alerts), l1_actions: strArr(p.l1_actions) } : null; }),
        recent_events: arr(c.recent_events, (ev) => { const e = obj(ev); return e ? { at_ms: readNonNeg(e.at_ms), ts: txt(e.ts) ?? "", alerts: strArr(e.alerts), l1_actions: strArr(e.l1_actions), rss_mib: readNonNeg(e.rss_mib) } : null; }),
      };
    }),
    guardians: arr(root.guardians, (it) => {
      const g = obj(it), node = txt(g?.node);
      return g && node ? { node, node_status: txt(g.node_status) ?? "", enabled: g.enabled === true, state: txt(g.state) ?? "unknown", engine: txt(g.engine) ?? "", model: txt(g.model) ?? "", terminal: txt(g.terminal) ?? "", restarts: readNonNeg(g.restarts), activity: txt(g.activity) ?? "", error: txt(g.error) ?? "" } : null;
    }),
    alerts: arr(root.alerts, (it) => {
      const a = obj(it), key = txt(a?.key);
      return a && key ? { key, kind: txt(a.kind) ?? "", state: txt(a.state) ?? "", subject: txt(a.subject) ?? "", text: txt(a.text) ?? "", fired_at_ms: readNonNeg(a.fired_at_ms), cleared_at_ms: num(a.cleared_at_ms) } : null;
    }),
  };
}

export const peekGraftMonitor = (w: GraftMonitorWindow = "24h"): GraftMonitorResponse | null =>
  peekApi(graftMonitorUrl(w), normalizeGraftMonitor);
export const fetchGraftMonitor = (w: GraftMonitorWindow = "24h", signal?: AbortSignal): Promise<GraftMonitorResponse> =>
  readApi(graftMonitorUrl(w), signal ?? new AbortController().signal, normalizeGraftMonitor);
