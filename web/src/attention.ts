import { labels, type Labels } from "./label.ts";
import {
  readList as list,
  readObjectOrNull as object,
  readOptionalNumber as optionalNumber,
  readOptionalText as optionalText,
  readText as text,
} from "./wire.ts";

export interface AttentionItem extends Labels {
  session_id: string;
  agent_id: string | null;
  why: string;
  line: string;
  tag: string;
  since_ms: number | null;
  told: boolean;
  told_at_ms: number | null;
}

export interface SupervisorJudgement {
  state: string;
  needs_human: number | null;
  stuck: number | null;
  ambiguity: string | null;
  confidence: number | null;
  judge: string;
  attention: boolean;
  attention_reason: string | null;
  judged_at_ms: number | null;
  current: boolean;
}

export interface SupervisorQuestion {
  text: string | null;
  source: "transcript" | "screen" | null;
  asked_at_ms: number | null;
  human: { text: string; at_ms: number | null } | null;
}

export interface NoteTask {
  id: number;
  state: string;
}

export interface OwnerNote {
  text: string;
  at_ms: number | null;
  tasks: NoteTask[];
  settled: boolean;
  current: boolean;
}

export interface SupervisorView extends Labels {
  session_id: string;
  agent_id: string;
  live: boolean;
  execution_id: string | null;
  end_cause: string | null;
  busy: boolean;
  turn_ended: boolean;
  judgement: SupervisorJudgement | null;
  question: SupervisorQuestion | null;
  for_owner: OwnerNote[];
}

export interface OwnJob {
  id: string;
  kind: string;
  started_at_ms: number | null;
  age_ms: number | null;
}
export interface OnOwnJob extends Labels {
  session_id: string;
  agent_id: string;
  judged_at_ms: number | null;
  jobs: OwnJob[];
}

export interface SourceHold {
  source: string;
  hold: number;
  main: string | null;
  by: string | null;
  reason: string | null;
  held_at_ms: number | null;
  expires_ms: number | null;
  waiting: number[];
}

export interface Attention {
  generated_at_ms: number;
  pending: AttentionItem[];
  told: AttentionItem[];
  supervisor: SupervisorView | null;
  on_own_jobs: OnOwnJob[];
  holds: SourceHold[];
  warnings: string[];
}

export interface FleetWatch {
  session_id: string;
  execution_id: string | null;
  watched: boolean;
}
export interface NeedsHuman {
  count: number;
  ids: ReadonlySet<string>;
}

function normalizeItem(value: unknown, told: boolean): AttentionItem | null {
  const raw = object(value);
  if (!raw) return null;
  const session_id = text(raw.session_id),
    tag = text(raw.tag);
  if (!session_id && !tag) return null;
  return {
    ...labels(raw),
    session_id,
    agent_id: optionalText(raw.agent_id),
    why: text(raw.why, "escalation"),
    line: text(raw.line),
    tag,
    since_ms: optionalNumber(raw.since_ms),
    told,
    told_at_ms: told ? optionalNumber(raw.told_at_ms) : null,
  };
}

function normalizeSupervisor(value: unknown): SupervisorView | null {
  const raw = object(value);
  if (!raw) return null;
  const j = object(raw.judgement);
  const q = object(raw.question);
  const h = q ? object(q.human) : null;
  const hText = h ? optionalText(h.text) : null;
  return {
    ...labels(raw),
    session_id: text(raw.session_id, "session_supervisor"),
    agent_id: text(raw.agent_id, "agent_supervisor"),
    live: raw.live === true,
    execution_id: optionalText(raw.execution_id),
    end_cause: optionalText(raw.end_cause),
    busy: raw.busy === true,
    turn_ended: raw.turn_ended === true,
    judgement: j
      ? {
          state: text(j.state, "UNKNOWN").toUpperCase(),
          needs_human: optionalNumber(j.needs_human),
          stuck: optionalNumber(j.stuck),
          ambiguity: optionalText(j.ambiguity),
          confidence: optionalNumber(j.confidence),
          judge: text(j.judge, "unknown"),
          attention: j.attention === true,
          attention_reason: optionalText(j.attention_reason),
          judged_at_ms: optionalNumber(j.judged_at_ms),
          current: j.current === true,
        }
      : null,
    question: q
      ? {
          text: optionalText(q.text),
          source: q.source === "transcript" || q.source === "screen" ? q.source : null,
          asked_at_ms: optionalNumber(q.asked_at_ms),
          human: h && hText ? { text: hText, at_ms: optionalNumber(h.at_ms) } : null,
        }
      : null,
    for_owner: list(raw.for_owner).flatMap((entry) => {
      const r = object(entry);
      const note = r ? optionalText(r.text) : null;
      if (!r || !note) return [];
      const tasks = list(r.tasks).flatMap((t) => {
        const o = object(t),
          id = o ? optionalNumber(o.id) : null;
        return o && id !== null ? [{ id, state: optionalText(o.state) ?? "unknown" }] : [];
      });
      return [
        {
          text: note,
          at_ms: optionalNumber(r.at_ms),
          tasks,
          settled: r.settled === true,
          current: r.current !== false,
        },
      ];
    }),
  };
}

export function normalizeHolds(value: unknown): SourceHold[] {
  return list(value).flatMap((entry) => {
    const r = object(entry);
    const source = r ? optionalText(r.source) : null;
    const hold = r ? optionalNumber(r.hold) : null;
    if (!r || source === null || hold === null) return [];
    return [
      {
        source,
        hold,
        main: optionalText(r.main),
        by: optionalText(r.by),
        reason: optionalText(r.reason),
        held_at_ms: optionalNumber(r.held_at_ms),
        expires_ms: optionalNumber(r.expires_ms),
        waiting: list(r.waiting).flatMap((t) => {
          const id = optionalNumber(t);
          return id === null ? [] : [id];
        }),
      },
    ];
  });
}

export function normalizeAttention(value: unknown): Attention {
  const raw = object(value);
  if (!raw || !Array.isArray(raw.pending))
    throw new Error("not a dispatcher view: no pending list");
  const items = (entries: unknown, told: boolean) =>
    list(entries).flatMap((e) => {
      const item = normalizeItem(e, told);
      return item ? [item] : [];
    });
  return {
    generated_at_ms: optionalNumber(raw.generated_at_ms) ?? Date.now(),
    pending: items(raw.pending, false),
    told: items(raw.told, true),
    supervisor: normalizeSupervisor(raw.supervisor),
    on_own_jobs: list(raw.on_own_jobs).flatMap((entry) => {
      const r = object(entry),
        session = r ? optionalText(r.session_id) : null;
      if (!r || !session) return [];
      const jobs = list(r.jobs).flatMap((j) => {
        const f = object(j),
          id = f ? optionalText(f.id) : null;
        return f && id
          ? [
              {
                id,
                kind: text(f.kind, "job"),
                started_at_ms: optionalNumber(f.started_at_ms),
                age_ms: optionalNumber(f.age_ms),
              },
            ]
          : [];
      });
      return [
        {
          ...labels(r),
          session_id: session,
          agent_id: text(r.agent_id),
          judged_at_ms: optionalNumber(r.judged_at_ms),
          jobs,
        },
      ];
    }),
    holds: normalizeHolds(raw.holds),
    warnings: list(raw.warnings).filter((w): w is string => typeof w === "string"),
  };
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

function agentNeedsHuman(
  needs: NeedsHuman | null,
  agent: { session_id: string; agent_id: string },
): boolean {
  return (
    needs !== null &&
    (needs.ids.has(agent.session_id) || (agent.agent_id !== "" && needs.ids.has(agent.agent_id)))
  );
}

export function markNeedsHuman<
  T extends { session_id: string; agent_id: string; attention: boolean },
>(agents: readonly T[], needs: NeedsHuman | null): T[] {
  return agents.map((a) => {
    const attention = agentNeedsHuman(needs, a);
    return a.attention === attention ? a : { ...a, attention };
  });
}

export function lastParagraph(text: string): string | null {
  return (
    text
      .split(/\n[ \t]*\n/)
      .map((p) => p.trim())
      .filter(Boolean)
      .at(-1) ?? null
  );
}
