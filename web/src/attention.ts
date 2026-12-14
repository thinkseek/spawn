import { labels } from "./label.ts";
import {
  readList as list,
  readMapped,
  readObjectOrNull as object,
  readOptionalNumber as optionalNumber,
  readOptionalText as optionalText,
  readText as text,
  wBool,
  wMapList,
  wObj,
  wOptEnum,
  wOptObj,
  wStr,
} from "./wire.ts";

const readItemFields = wObj({
  session_id: "s",
  agent_id: "s?",
  why: wStr("escalation"),
  line: "s",
  tag: "s",
  since_ms: "n?",
});

function normalizeItem(value: unknown, told: boolean) {
  const raw = object(value);
  if (!raw) return null;
  const f = readItemFields(raw);
  if (!f.session_id && !f.tag) return null;
  return { ...labels(raw), ...f, told, told_at_ms: told ? optionalNumber(raw.told_at_ms) : null };
}

const readSupervisorJudgement = wOptObj({
  state: (v) => text(v, "UNKNOWN").toUpperCase(),
  needs_human: "n?",
  stuck: "n?",
  ambiguity: "s?",
  confidence: "n?",
  judge: wStr("unknown"),
  attention: "b",
  attention_reason: "s?",
  judged_at_ms: "n?",
  current: "b",
});

const readSupervisorQuestion = wOptObj({
  text: "s?",
  source: wOptEnum(["transcript", "screen"] as const),
  asked_at_ms: "n?",
  human: (v) => {
    const h = object(v);
    const hText = h ? optionalText(h.text) : null;
    return h && hText ? { text: hText, at_ms: optionalNumber(h.at_ms) } : null;
  },
});
export type SupervisorQuestion = NonNullable<ReturnType<typeof readSupervisorQuestion>>;

const normalizeNoteTask = (t: unknown) => {
  const o = object(t);
  const id = o ? optionalNumber(o.id) : null;
  return o && id !== null ? { id, state: optionalText(o.state) ?? "unknown" } : null;
};

const readOwnerNoteFields = wObj({
  text: "s",
  at_ms: "n?",
  tasks: wMapList(normalizeNoteTask),
  settled: "b",
  current: wBool(true),
});
const normalizeOwnerNote = (v: unknown) => {
  const r = object(v);
  return r && optionalText(r.text) ? readOwnerNoteFields(r) : null;
};

const readSupervisorFields = wObj({
  session_id: wStr("session_supervisor"),
  agent_id: wStr("agent_supervisor"),
  live: "b",
  execution_id: "s?",
  end_cause: "s?",
  busy: "b",
  turn_ended: "b",
  judgement: readSupervisorJudgement,
  question: readSupervisorQuestion,
  for_owner: wMapList(normalizeOwnerNote),
});
const normalizeSupervisor = (v: unknown) => {
  const raw = object(v);
  return raw ? { ...labels(raw), ...readSupervisorFields(raw) } : null;
};

const readOwnJob = wObj({ id: "s", kind: wStr("job"), started_at_ms: "n?", age_ms: "n?" });
const normalizeOwnJob = (v: unknown) => {
  const f = object(v);
  return f && optionalText(f.id) ? readOwnJob(f) : null;
};

const normalizeOnOwnJob = (entry: unknown) => {
  const r = object(entry);
  const session_id = r ? optionalText(r.session_id) : null;
  if (!r || !session_id) return null;
  return {
    ...labels(r),
    session_id,
    agent_id: text(r.agent_id),
    judged_at_ms: optionalNumber(r.judged_at_ms),
    jobs: readMapped(r.jobs, normalizeOwnJob),
  };
};

const readHoldFields = wObj({
  source: "s",
  hold: "n",
  main: "s?",
  by: "s?",
  reason: "s?",
  held_at_ms: "n?",
  expires_ms: "n?",
  waiting: "n[]",
});
export const normalizeHolds = (value: unknown) =>
  readMapped(value, (entry) => {
    const r = object(entry);
    return r && optionalText(r.source) !== null && optionalNumber(r.hold) !== null
      ? readHoldFields(r)
      : null;
  });
export type SourceHold = ReturnType<typeof normalizeHolds>[number];

export function normalizeAttention(value: unknown) {
  const raw = object(value);
  if (!raw || !Array.isArray(raw.pending)) {
    throw new Error("not a dispatcher view: no pending list");
  }
  return {
    generated_at_ms: optionalNumber(raw.generated_at_ms) ?? Date.now(),
    pending: readMapped(raw.pending, (e) => normalizeItem(e, false)),
    told: readMapped(raw.told, (e) => normalizeItem(e, true)),
    supervisor: normalizeSupervisor(raw.supervisor),
    on_own_jobs: readMapped(raw.on_own_jobs, normalizeOnOwnJob),
    holds: normalizeHolds(raw.holds),
    warnings: list(raw.warnings).filter((w): w is string => typeof w === "string"),
  };
}
export type Attention = ReturnType<typeof normalizeAttention>;

export interface FleetWatch {
  session_id: string;
  execution_id: string | null;
  watched: boolean;
}
export interface NeedsHuman {
  count: number;
  ids: ReadonlySet<string>;
}

function supervisorAsks(
  attention: Attention | null,
  agents: readonly FleetWatch[] | null,
): SupervisorQuestion | null {
  const sup = attention?.supervisor ?? null;
  if (!sup?.question || !agents) return null;
  return agents.some(
    (a) =>
      a.session_id === sup.session_id &&
      a.watched &&
      a.execution_id !== null &&
      a.execution_id === sup.execution_id,
  )
    ? sup.question
    : null;
}

export function needsHuman(attention: Attention, agents: readonly FleetWatch[] | null): NeedsHuman {
  const ids = new Set<string>();
  for (const item of [...attention.pending, ...attention.told]) {
    if (item.session_id) ids.add(item.session_id);
    if (item.agent_id) ids.add(item.agent_id);
  }
  const sup = attention.supervisor;
  const question = supervisorAsks(attention, agents);
  if (sup && question) {
    ids.add(sup.session_id);
    ids.add(sup.agent_id);
  }
  return { count: attention.pending.length + attention.told.length + (question ? 1 : 0), ids };
}

export function markNeedsHuman<
  T extends { session_id: string; agent_id: string; attention: boolean },
>(agents: readonly T[], needs: NeedsHuman | null): T[] {
  return agents.map((a) => {
    const attention =
      needs !== null &&
      (needs.ids.has(a.session_id) || (a.agent_id !== "" && needs.ids.has(a.agent_id)));
    return a.attention === attention ? a : { ...a, attention };
  });
}

export const lastParagraph = (src: string): string | null =>
  src
    .split(/\n[ \t]*\n/)
    .map((p) => p.trim())
    .filter(Boolean)
    .at(-1) ?? null;
