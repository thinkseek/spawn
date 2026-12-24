// A/B experiment ledger read model, journey helpers, and implicit Feature Map linkage.
import { tr, type Locale } from "./i18n.ts";
import { readList, readNumber, readObject, readOptionalNumber, readText } from "./wire.ts";

export type AbCategory = "feature" | "performance" | "policy";
export type AbSourceKind = "paired_ab" | "metric_gate" | "direct_gate";
export type AbBenchVerdictKind = "improved" | "neutral_plateau" | "regressed";

export interface AbFeatureRef {
  id: string; title: string; kind?: string; objectives: readonly number[];
  evidence: { tasks: readonly { id: number | null }[]; landings: readonly { task: number | null }[] };
}
export interface AbFeatureMissionRef { id: number | null; features: readonly AbFeatureRef[]; }
export interface AbGainsSummary {
  samples: number; improved: number; neutral_plateau: number; regressed: number;
  chained_amdahl_e2e_speedup: number | null; latest_anchor_e2e_speedup: number | null; eta_conversion: number | null;
}
export interface AbExperiment {
  seq: number; at_ms: number; mission_id: number | null; task_id: number | null; objective: number | null;
  title: string; feature_id: string | null; category: AbCategory; source_kind: AbSourceKind;
  gate_verdict: string; candidate: string | null; stage_id: string | null;
  base_value: number | null; cand_value: number | null; speedup: number | null; e2e_weight: number | null;
  amdahl_e2e_speedup: number | null; chained_e2e_speedup: number | null;
  bench_verdict: AbBenchVerdictKind | null; anchor_ref: string | null;
}
export interface FeatureAbRollup {
  featureId: string; total: number; accepted: number; improved: number; rejected: number;
  chainedE2e: number | null; latestAtMs: number;
  byCategory: Record<AbCategory, number>; experiments: AbExperiment[];
}
export interface FeatureLookup {
  byId: Map<string, AbFeatureRef>; byTask: Map<number, string>; byMissionObjective: Map<string, string>;
}
export interface AbFilter {
  category: AbCategory | "all"; source: AbSourceKind | "all"; verdict: "all" | "accepted" | "rejected";
  featureId: string | null; query: string;
}

export function normalizeAbGains(value: unknown): AbGainsSummary {
  const r = readObject(value);
  return {
    samples: readNumber(r.samples), improved: readNumber(r.improved),
    neutral_plateau: readNumber(r.neutral_plateau), regressed: readNumber(r.regressed),
    chained_amdahl_e2e_speedup: readOptionalNumber(r.chained_amdahl_e2e_speedup),
    latest_anchor_e2e_speedup: readOptionalNumber(r.latest_anchor_e2e_speedup),
    eta_conversion: readOptionalNumber(r.eta_conversion),
  };
}

export function normalizeAbExperiments(value: unknown): AbExperiment[] {
  return readList(value).map((raw) => {
    const r = readObject(raw), cat = readText(r.category), src = readText(r.source_kind);
    const bv = readText(readObject(r.bench_verdict).verdict);
    return {
      seq: readNumber(r.seq), at_ms: readNumber(r.at_ms),
      mission_id: readOptionalNumber(r.mission_id), task_id: readOptionalNumber(r.task_id),
      objective: readOptionalNumber(r.objective), title: readText(r.title),
      feature_id: readText(r.feature_id) || null,
      category: cat === "performance" || cat === "policy" ? cat : "feature",
      source_kind: src === "paired_ab" || src === "metric_gate" ? src : "direct_gate",
      gate_verdict: readText(r.gate_verdict) || "accepted",
      candidate: readText(r.candidate) || null, stage_id: readText(r.stage_id) || null,
      base_value: readOptionalNumber(r.base_value), cand_value: readOptionalNumber(r.cand_value),
      speedup: readOptionalNumber(r.speedup), e2e_weight: readOptionalNumber(r.e2e_weight),
      amdahl_e2e_speedup: readOptionalNumber(r.amdahl_e2e_speedup),
      chained_e2e_speedup: readOptionalNumber(r.chained_e2e_speedup),
      bench_verdict: bv === "improved" || bv === "neutral_plateau" || bv === "regressed" ? bv : null,
      anchor_ref: readText(r.anchor_ref) || null,
    };
  });
}

export interface ScorecardAbScope {
  scope: "fleet" | "mission"; mission: number | null; abExperiments: AbExperiment[];
}
export function normalizeScorecardAbScopes(value: unknown): ScorecardAbScope[] {
  return readList(readObject(value).scopes).map((raw) => {
    const s = readObject(raw);
    return {
      scope: s.scope === "mission" ? "mission" : "fleet",
      mission: readOptionalNumber(s.mission),
      abExperiments: normalizeAbExperiments(s.ab_experiments),
    };
  });
}

export function normalizeFeatureRefs(value: unknown): AbFeatureMissionRef[] {
  return readList(readObject(value).missions).map((rawM) => {
    const m = readObject(rawM);
    return {
      id: readOptionalNumber(m.id),
      features: readList(m.features).map((rawF) => {
        const f = readObject(rawF), ev = readObject(f.evidence);
        return {
          id: readText(f.id), title: readText(f.title), kind: readText(f.kind) || undefined,
          objectives: readList(f.objectives).map((n) => readNumber(n)).filter((n) => n > 0),
          evidence: {
            tasks: readList(ev.tasks).map((tk) => ({ id: readNumber(readObject(tk).id) })),
            landings: readList(ev.landings).map((l) => ({ task: readOptionalNumber(readObject(l).task) })),
          },
        };
      }),
    };
  });
}

export function buildFeatureLookup(missions: readonly AbFeatureMissionRef[]): FeatureLookup {
  const byId = new Map<string, AbFeatureRef>(), byTask = new Map<number, string>(), byMissionObjective = new Map<string, string>();
  const setPreferred = <K,>(map: Map<K, string>, key: K, f: AbFeatureRef) => {
    const prev = map.get(key);
    if (!prev || (byId.get(prev)?.kind === "domain" && f.kind !== "domain")) map.set(key, f.id);
  };
  for (const m of missions) {
    for (const f of m.features) {
      if (!f.id) continue;
      byId.set(f.id, f);
      for (const tk of f.evidence.tasks) if (tk.id !== null && tk.id > 0) setPreferred(byTask, tk.id, f);
      for (const l of f.evidence.landings) if (l.task !== null) setPreferred(byTask, l.task, f);
      if (m.id !== null) for (const obj of f.objectives) setPreferred(byMissionObjective, `${m.id}:${obj}`, f);
    }
  }
  return { byId, byTask, byMissionObjective };
}

export function resolveExperimentFeature(exp: AbExperiment, lookup: FeatureLookup): string | null {
  if (exp.feature_id) return exp.feature_id;
  if (exp.task_id !== null && lookup.byTask.has(exp.task_id)) return lookup.byTask.get(exp.task_id)!;
  return exp.mission_id !== null && exp.objective !== null
    ? lookup.byMissionObjective.get(`${exp.mission_id}:${exp.objective}`) ?? null
    : null;
}

export function rollupAbByFeature(exps: readonly AbExperiment[], lookup: FeatureLookup): Map<string, FeatureAbRollup> {
  const out = new Map<string, FeatureAbRollup>(), chains = new Map<string, number>();
  for (const exp of exps) {
    const fid = resolveExperimentFeature(exp, lookup);
    if (!fid) continue;
    let slot = out.get(fid);
    if (!slot) {
      slot = { featureId: fid, total: 0, accepted: 0, improved: 0, rejected: 0, chainedE2e: null, latestAtMs: exp.at_ms, byCategory: { feature: 0, performance: 0, policy: 0 }, experiments: [] };
      out.set(fid, slot);
    }
    slot.total += 1;
    slot.latestAtMs = Math.max(slot.latestAtMs, exp.at_ms);
    slot.byCategory[exp.category] += 1;
    slot.experiments.push(exp);
    if (exp.gate_verdict === "accepted") {
      slot.accepted += 1;
      if (exp.bench_verdict === "improved" || (exp.speedup !== null && exp.speedup > 1.0001)) slot.improved += 1;
      if (exp.amdahl_e2e_speedup && exp.amdahl_e2e_speedup > 0) {
        const next = (chains.get(fid) ?? 1) * exp.amdahl_e2e_speedup;
        chains.set(fid, next);
        slot.chainedE2e = Math.round(next * 10_000) / 10_000;
      }
    } else if (exp.gate_verdict === "rejected") slot.rejected += 1;
  }
  return out;
}

export function filterAbExperiments(exps: readonly AbExperiment[], f: AbFilter, lookup: FeatureLookup): AbExperiment[] {
  const needle = f.query.trim().toLowerCase();
  return exps.filter((e) => {
    if ((f.category !== "all" && e.category !== f.category) || (f.source !== "all" && e.source_kind !== f.source) || (f.verdict !== "all" && e.gate_verdict !== f.verdict)) return false;
    const fid = resolveExperimentFeature(e, lookup);
    if (f.featureId && fid !== f.featureId) return false;
    return !needle || [e.title, e.stage_id, e.candidate, fid, e.task_id !== null ? `#${e.task_id}` : null]
      .some((v) => v !== null && v.toLowerCase().includes(needle));
  });
}

export function etaConversionOf(e: AbExperiment): number | null {
  if (!e.anchor_ref || !e.speedup || !e.amdahl_e2e_speedup || e.speedup <= 0 || e.amdahl_e2e_speedup <= 0) return null;
  return Math.round((e.speedup / e.amdahl_e2e_speedup) * 10_000) / 10_000;
}
export const formatSpeedup = (v: number | null): string => (v === null || !Number.isFinite(v) ? "—" : `×${v.toFixed(2)}`);
export function formatMetricPair(e: AbExperiment): string {
  if (e.base_value === null || e.cand_value === null) return "—";
  const u = e.source_kind === "paired_ab" ? "ms" : "", fmt = (n: number) => (Math.abs(n) >= 100 ? n.toFixed(0) : n.toFixed(2));
  return `${fmt(e.base_value)}${u} → ${fmt(e.cand_value)}${u}`;
}
export const categoryLabel = (c: AbCategory, locale: Locale): string =>
  c === "performance" ? tr(locale, "性能", "Perf") : c === "policy" ? tr(locale, "策略", "Policy") : tr(locale, "功能", "Feature");
export const sourceLabel = (s: AbSourceKind, locale: Locale): string =>
  s === "paired_ab" ? tr(locale, "配对 A/B", "Paired A/B") : s === "metric_gate" ? tr(locale, "指标门禁", "Metric") : tr(locale, "功能门禁", "Direct Gate");
export const verdictLabel = (v: string, locale: Locale): string => {
  switch (v) {
    case "accepted": return tr(locale, "通过", "Accepted");
    case "rejected": return tr(locale, "拒绝", "Rejected");
    case "improved": return tr(locale, "提升", "Improved");
    case "neutral_plateau": return tr(locale, "持平", "Neutral");
    case "regressed": return tr(locale, "回退", "Regressed");
    default: return v;
  }
};
export const hasMeasuredSpeedup = (e: AbExperiment): boolean =>
  e.speedup !== null || e.chained_e2e_speedup !== null || e.anchor_ref !== null;
