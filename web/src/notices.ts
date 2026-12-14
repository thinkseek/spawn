import type { Alert } from "./api.ts";
import { readObjectOrNull as asObject, type JsonObject } from "./wire.ts";

export interface CurrentNotice {
  alert: Alert;
  earlier: number;
}

export function currentNotices(alerts: readonly Alert[]): CurrentNotice[] {
  const notices = alerts.filter((a) => a.state === "notice");
  const byKey = new Map(notices.map((a) => [a.key, a]));
  const next = (a: Alert) =>
    typeof a.superseded_by === "string" ? byKey.get(a.superseded_by) : undefined;
  const earlier = new Map<string, number>();
  for (const alert of notices) {
    let at = alert;
    const seen = new Set([at.key]);
    for (let step = next(at); step && !seen.has(step.key); step = next(at)) {
      at = step;
      seen.add(at.key);
    }
    if (at !== alert) earlier.set(at.key, (earlier.get(at.key) ?? 0) + 1);
  }
  return notices
    .filter((a) => !next(a))
    .map((alert) => ({ alert, earlier: earlier.get(alert.key) ?? 0 }));
}

export const earlierWords = (earlier: number): string | null =>
  earlier > 0 ? `${earlier} earlier` : null;

export type MainUpdateKind = "fast_forward" | "rewound" | "non_fast_forward";

export interface SourceMainNotice {
  kind: "source_main_advanced" | "source_main_synced";
  title: string;
  source: string;
  ref: string;
  from: string | null;
  to: string | null;
  range: string | null;
  updateKind: MainUpdateKind | null;
  badge: string;
  oldReachable: boolean;
  ahead: number | null;
  behind: number | null;
  delta: string | null;
  summary: string;
  subjects: string[];
  moreSubjects: number;
  missions: number[];
  reason: string | null;
  landingEventId: number | null;
}

const MAX_SUBJECTS = 10;
const MAX_SUBJECT_CHARS = 160;
const URL_WITH_SCHEME = /^[a-z][a-z0-9+.-]*:\/\//i;
const BADGE_MAP: Record<MainUpdateKind, string> = {
  fast_forward: "fast-forward",
  rewound: "rewound",
  non_fast_forward: "non-fast-forward",
};

function cleanInline(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const cleaned = value.replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim();
  return cleaned || null;
}

function sanitizeSource(value: unknown): string {
  const cleaned = cleanInline(value);
  if (!cleaned) return "";
  return cleaned
    .split(" ")
    .map((p) =>
      URL_WITH_SCHEME.test(p)
        ? p.replace(/^([a-z][a-z0-9+.-]*:\/\/)[^/@?#\s]+@/i, "$1").replace(/[?#].*$/, "")
        : p,
    )
    .join(" ");
}

function cleanRefSha(value: unknown): string | null {
  const cleaned = cleanInline(value);
  return cleaned ? cleaned.replace(/[^0-9a-zA-Z._-]/g, "") || null : null;
}

const shortSha = (sha: string | null): string | null => (sha ? sha.slice(0, 12) : null);
const nonNegInt = (v: unknown): number | null =>
  typeof v === "number" && Number.isInteger(v) && v >= 0 ? v : null;
const parseUpdateKind = (v: unknown): MainUpdateKind | null =>
  v === "fast_forward" || v === "rewound" || v === "non_fast_forward" ? v : null;

function parseMissions(value: unknown): number[] {
  if (!Array.isArray(value)) return [];
  const unique = new Set<number>();
  for (const e of value) if (typeof e === "number" && Number.isInteger(e) && e > 0) unique.add(e);
  return [...unique].sort((a, b) => a - b);
}

function parseSubjects(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (const e of value) {
    if (out.length >= MAX_SUBJECTS) break;
    const cleaned = cleanInline(e);
    if (!cleaned) continue;
    const s = sanitizeSource(cleaned);
    out.push(s.length > MAX_SUBJECT_CHARS ? `${s.slice(0, MAX_SUBJECT_CHARS - 1)}…` : s);
  }
  return out;
}

function advanceDelta(
  kind: MainUpdateKind | null,
  oldReachable: boolean,
  ahead: number | null,
  behind: number | null,
): string | null {
  if (kind === "fast_forward" && ahead !== null) return `+${ahead} commit${ahead === 1 ? "" : "s"}`;
  if (kind === "rewound" && behind !== null) return `-${behind} commit${behind === 1 ? "" : "s"}`;
  if (kind === "non_fast_forward" && !oldReachable) return "previous commit unreachable";
  return ahead !== null || behind !== null ? `+${ahead ?? 0} / -${behind ?? 0}` : null;
}

export const missionListText = (missions: readonly number[]): string | null =>
  missions.length === 0
    ? null
    : `${missions.length === 1 ? "mission" : "missions"} ${missions.map((id) => `#${id}`).join(", ")}`;

export function sourceMainNotice(
  alert: Pick<Alert, "kind" | "subject" | "text" | "evidence">,
): SourceMainNotice | null {
  if (alert.kind !== "source_main_advanced" && alert.kind !== "source_main_synced") return null;
  const ev = asObject(alert.evidence);
  const source = sanitizeSource(ev?.source ?? alert.subject);
  const ref = cleanInline(ev?.ref) ?? "refs/heads/main";
  const from = shortSha(cleanRefSha(ev?.from));
  const to = shortSha(cleanRefSha(ev?.to ?? ev?.head));
  const range = from && to ? `${from}..${to}` : to;
  const missions = parseMissions(ev?.missions);
  const missionLabel = missionListText(missions);
  const withMission = (s: string) => (missionLabel ? `${s} (${missionLabel})` : s);
  const shared = { source, ref, from, to, range, missions };

  if (alert.kind === "source_main_synced") {
    const reason = cleanInline(ev?.reason);
    const landingEventId = nonNegInt(ev?.landing_event_id);
    const title = "Main tracking synced";
    const summary =
      reason === "baseline" && to
        ? `Tracking ${source || "source"} ${ref} at ${to}`
        : range
          ? `Synced ${source || "source"} ${ref} (${range}${reason ? `, ${reason}` : ""})`
          : sanitizeSource(alert.text) || `${title} on ${source || "source"}`;
    return {
      ...shared,
      kind: "source_main_synced",
      title,
      updateKind: null,
      badge: reason ?? "synced",
      oldReachable: true,
      ahead: null,
      behind: null,
      delta: null,
      summary: withMission(summary),
      subjects: [],
      moreSubjects: 0,
      reason,
      landingEventId: landingEventId !== null && landingEventId > 0 ? landingEventId : null,
    };
  }

  const updateKind = parseUpdateKind(ev?.update_kind);
  const badge = updateKind ? BADGE_MAP[updateKind] : "updated";
  const oldReachable = ev?.old_reachable !== false;
  const ahead = nonNegInt(ev?.ahead);
  const behind = nonNegInt(ev?.behind);
  const delta = advanceDelta(updateKind, oldReachable, ahead, behind);
  const subjects = parseSubjects(ev?.subjects);
  const moreSubjects =
    oldReachable && ahead !== null && ahead > subjects.length ? ahead - subjects.length : 0;
  const title = "External main advance";
  const details = [badge, delta].filter((p): p is string => p !== null);
  const baseSummary =
    ev || range || source
      ? `${source || "source"} ${ref} moved externally${range ? ` ${range}` : ""}${details.length ? ` (${details.join(", ")})` : ""}`
      : sanitizeSource(alert.text) || title;
  return {
    ...shared,
    kind: "source_main_advanced",
    title,
    updateKind,
    badge,
    oldReachable,
    ahead,
    behind,
    delta,
    summary: withMission(baseSummary),
    subjects,
    moreSubjects,
    reason: null,
    landingEventId: null,
  };
}

export function noticeTitle(
  alert: Pick<Alert, "kind" | "subject" | "text" | "evidence">,
): string | null {
  const parsed = sourceMainNotice(alert);
  return parsed ? (parsed.source ? `${parsed.title} · ${parsed.source}` : parsed.title) : null;
}

export function safeNoticeEvidence(
  alert: Pick<Alert, "kind" | "subject" | "text" | "evidence">,
): unknown {
  if (alert.kind !== "source_main_advanced" && alert.kind !== "source_main_synced")
    return alert.evidence;
  const ev = asObject(alert.evidence);
  const parsed = ev ? sourceMainNotice(alert) : null;
  if (!ev || !parsed) return null;

  const out: JsonObject = {};
  if (parsed.source) out.source = parsed.source;
  if (parsed.ref) out.ref = parsed.ref;
  const fromFull = cleanRefSha(ev.from);
  if (fromFull) out.from = fromFull;
  if (parsed.kind === "source_main_advanced") {
    const toFull = cleanRefSha(ev.to);
    if (toFull) out.to = toFull;
    if (parsed.updateKind) out.update_kind = parsed.updateKind;
    if (typeof ev.old_reachable === "boolean") out.old_reachable = ev.old_reachable;
    if (parsed.ahead !== null) out.ahead = parsed.ahead;
    if (parsed.behind !== null) out.behind = parsed.behind;
    if (parsed.subjects.length > 0) out.subjects = parsed.subjects;
  } else {
    const headFull = cleanRefSha(ev.head);
    if (headFull) out.head = headFull;
    if (parsed.reason) out.reason = parsed.reason;
    if (parsed.landingEventId !== null) out.landing_event_id = parsed.landingEventId;
  }
  if (parsed.missions.length > 0) out.missions = parsed.missions;
  return out;
}

export const externalMainAdvanceCount = (notices: readonly CurrentNotice[]): number =>
  notices.filter(({ alert }) => alert.kind === "source_main_advanced").length;
