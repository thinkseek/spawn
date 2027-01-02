// Pure timeline derivation for missions: lanes, phase-segmented task bars, verdicts, and send-backs.
import { ageText } from "./home.ts";
import { isReviewable, type Mission, type MissionTask } from "./missions.ts";
import { compareMissions, missionName } from "./ordering.ts";

export { missionName };

export type Phase = "queued" | "working" | "review" | "gate" | "landing" | "revise";
export type Outcome = "landed" | "accepted" | "cancelled" | "aborted" | "open";
export type LaneState = "active" | "paused" | "halted" | "done" | "closed";
export type StateFilter = "all" | "open" | "review" | "landed" | "sent-back" | "cancelled";
export type VerdictReasons = ReadonlyMap<number, ReadonlyArray<string | null>>;

export interface Segment {
  phase: Phase;
  start: number;
  end: number | null;
  attempt: number;
}
export interface VerdictMark {
  at: number;
  by: "gated" | "reviewed";
  verdict: string;
  attempt: number;
  sentBack: boolean;
  reason: string | null;
}
export interface Return {
  from: number;
  to: number;
  attempt: number;
}
export interface TaskBar {
  key: string;
  task: MissionTask;
  label: string;
  start: number;
  end: number | null;
  segments: Segment[];
  verdicts: VerdictMark[];
  returns: Return[];
  outcome: Outcome;
  attempts: number;
  stalled: boolean;
}
export interface LaneCounts {
  total: number;
  landed: number;
  open: number;
  sentBack: number;
  cancelled: number;
}
export interface Lane {
  key: string;
  mission: Mission;
  name: string;
  state: LaneState;
  halted: string | null;
  counts: LaneCounts;
  bars: TaskBar[];
  lastActivity: number;
}
export interface MissionTimeline {
  lanes: Lane[];
  start: number;
  end: number;
  openCount: number;
}
export interface LaneToday {
  inFlight: number;
  landed: number;
  lastBack: (VerdictMark & { task: string }) | null;
}

export const PHASE_LABEL = {
  queued: { zh: "等待派发", en: "Awaiting dispatch" },
  working: { zh: "已派给 Agent", en: "Dispatched to agent" },
  review: { zh: "评审", en: "Review" },
  gate: { zh: "自动验证", en: "Gate" },
  landing: { zh: "合入中", en: "Landing" },
  revise: { zh: "退回待重派", en: "Awaiting rework" },
} satisfies Record<Phase, { zh: string; en: string }>;

export const STATE_FILTERS: ReadonlyArray<{ id: StateFilter; label: string }> = [
  { id: "all", label: "All" },
  { id: "open", label: "Open" },
  { id: "review", label: "To verify" },
  { id: "landed", label: "Landed" },
  { id: "sent-back", label: "Sent back" },
  { id: "cancelled", label: "Cancelled" },
];
export const LANE_DAY_MS = 24 * 3_600_000;
export const TITLE_REASON_CHARS = 2000;

export function taskAgent(task: Pick<MissionTask, "agent_id" | "kind">, locale: "zh" | "en") {
  const id = task.agent_id?.trim();
  if (!id) return locale === "zh" ? "执行者未知" : "Unknown agent";
  if (task.kind === "resident")
    return (locale === "zh" ? "常驻 " : "Resident ") + id.replace(/^agent_resident_/, "");
  if (task.kind === "ephemeral")
    return (locale === "zh" ? "临时 " : "Temporary ") + id.replace(/^agent_worker_/, "");
  return id;
}

export const isLive = (timeline: Pick<MissionTimeline, "lanes">): boolean =>
  timeline.lanes.some((lane) => lane.bars.some((bar) => bar.end === null && !bar.stalled));

export const hasBars = (timeline: Pick<MissionTimeline, "lanes">): boolean =>
  timeline.lanes.some((lane) => lane.bars.length > 0);

const TERMINAL: Record<string, Outcome> = {
  landed: "landed",
  aborted: "aborted",
  cancelled: "cancelled",
};
const isLanded = (o: Outcome): boolean => o === "landed" || o === "accepted";
const LEGACY_PHASE: Record<string, Phase> = {
  assigned: "queued",
  in_progress: "working",
  delivered: "working",
  revise: "revise",
  landing: "landing",
};

export function laneState(
  mission: Pick<Mission, "state" | "halted"> & { paused?: Mission["paused"] },
): LaneState {
  const open = mission.state === null || mission.state === "active" || mission.state === "open";
  if (mission.paused && open) return "paused";
  if (mission.halted) return "halted";
  if (mission.state === "done") return "done";
  return open ? "active" : "closed";
}

export function taskBar(
  task: MissionTask,
  mission: Pick<Mission, "gate" | "accept" | "halted">,
  reasons?: ReadonlyArray<string | null>,
): TaskBar | null {
  const gated = mission.gate !== null;
  const records = task.stages.filter((s): s is typeof s & { at_ms: number } => s.at_ms !== null);
  const label = `T${task.id ?? "?"}`;
  const key = `task:${task.id ?? label}`;
  if (records.length === 0) return legacyBar(task, mission, key, label);

  const segments: Segment[] = [];
  const verdicts: VerdictMark[] = [];
  const returns: Return[] = [];
  let attempt = 1;
  let attemptStart: number | null = null;
  let sentBack = false;
  let phase: Phase | null = null;
  let since = records[0].at_ms;
  let outcome: Outcome = "open";
  let end: number | null = null;
  let gateCount = 0;

  const markSentBack = (at: number) => {
    sentBack = true;
    returns.push({ from: at, to: attemptStart ?? records[0].at_ms, attempt });
    return "revise" as const;
  };

  for (const record of records) {
    const at = Math.max(record.at_ms, since);
    if (phase) segments.push({ phase, start: since, end: at, attempt });
    let next: Phase | null = phase;
    switch (record.stage) {
      case "assigned":
        next = "queued";
        break;
      case "delivered":
        if (sentBack) {
          attempt += 1;
          sentBack = false;
        }
        attemptStart = at;
        next = "working";
        break;
      case "reported":
        next = gated && mission.accept === "gate" ? "gate" : "review";
        break;
      case "reviewed": {
        const accepted = record.verdict === "accepted";
        verdicts.push({
          at,
          by: "reviewed",
          verdict: accepted ? "accepted" : "rejected",
          attempt,
          sentBack: !accepted,
          reason: null,
        });
        if (accepted) {
          if (!gated) {
            outcome = "accepted";
            end = at;
          }
          next = "gate";
        } else next = markSentBack(at);
        break;
      }
      case "gated": {
        const verdict = record.verdict ?? "unknown";
        const back = verdict === "rejected" || verdict === "conflict" || verdict === "incompatible";
        const reason =
          reasons?.[gateCount] ??
          (task.last_gate?.at_ms === record.at_ms ? task.last_gate.reason : null);
        gateCount += 1;
        verdicts.push({ at, by: "gated", verdict, attempt, sentBack: back, reason });
        next = verdict === "accepted" ? "landing" : back ? markSentBack(at) : "gate";
        break;
      }
      default:
        if (Object.hasOwn(TERMINAL, record.stage)) {
          outcome = TERMINAL[record.stage];
          end = at;
        }
    }
    since = at;
    phase = next;
    if (end !== null) break;
  }

  if (end === null) {
    if (task.state === "landed") {
      outcome = "landed";
      end = Math.max(task.updated_at_ms ?? since, since);
    }
    if (phase) segments.push({ phase, start: since, end, attempt });
  }

  const lastRecord = records.at(-1)?.stage;
  if (task.review_note !== null && lastRecord !== "cancelled" && lastRecord !== "aborted") {
    let lastBack = -1;
    for (let i = 0; i < verdicts.length; i += 1) if (verdicts[i].sentBack) lastBack = i;
    if (lastBack >= 0 && verdicts[lastBack].reason === null)
      verdicts[lastBack] = { ...verdicts[lastBack], reason: task.review_note };
  }

  return {
    key,
    task,
    label,
    start: records[0].at_ms,
    end,
    segments,
    verdicts,
    returns,
    outcome,
    attempts: attempt,
    stalled: end === null && Boolean(mission.halted),
  };
}

function legacyBar(
  task: MissionTask,
  mission: Pick<Mission, "gate" | "accept" | "halted">,
  key: string,
  label: string,
): TaskBar | null {
  const start = task.created_at_ms;
  if (start === null) return null;
  const outcome: Outcome =
    task.state === "landed" || task.state === "cancelled"
      ? task.state
      : task.state === "accepted" && mission.gate === null
        ? "accepted"
        : "open";
  const end = outcome === "open" ? null : Math.max(task.updated_at_ms ?? start, start);
  const phase: Phase =
    (Object.hasOwn(LEGACY_PHASE, task.state ?? "") ? LEGACY_PHASE[task.state ?? ""] : undefined) ??
    (task.state === "reported"
      ? mission.gate !== null && mission.accept === "gate"
        ? "gate"
        : "review"
      : task.state === "accepted"
        ? mission.gate !== null
          ? "gate"
          : "review"
        : "working");
  return {
    key,
    task,
    label,
    start,
    end,
    segments: [{ phase, start, end, attempt: 1 }],
    verdicts: [],
    returns: [],
    outcome,
    attempts: 1 + task.revisions,
    stalled: end === null && Boolean(mission.halted),
  };
}

export function deriveMissionTimeline(
  missions: readonly Mission[],
  now: number,
  reasons?: VerdictReasons,
): MissionTimeline {
  const lanes: Lane[] = [];
  let start = Infinity;
  let end = -Infinity;
  let openCount = 0;
  for (const mission of missions) {
    const bars: TaskBar[] = [];
    for (const task of mission.tasks) {
      const bar = taskBar(task, mission, task.id !== null ? reasons?.get(task.id) : undefined);
      if (bar) bars.push(bar);
    }
    bars.sort((a, b) => a.start - b.start || (a.task.id ?? 0) - (b.task.id ?? 0));
    const counts: LaneCounts = {
      total: bars.length,
      landed: 0,
      open: 0,
      sentBack: 0,
      cancelled: 0,
    };
    let lastActivity = mission.updated_at_ms ?? mission.created_at_ms ?? 0;
    for (const bar of bars) {
      if (isLanded(bar.outcome)) counts.landed += 1;
      else if (bar.outcome === "open") counts.open += 1;
      else counts.cancelled += 1;
      if (bar.returns.length > 0) counts.sentBack += 1;
      const barEnd = bar.end ?? now;
      lastActivity = Math.max(lastActivity, barEnd);
      start = Math.min(start, bar.start);
      end = Math.max(end, barEnd);
      if (bar.end === null) openCount += 1;
    }
    lanes.push({
      key: `mission:${mission.id ?? lanes.length}`,
      mission,
      name: missionName(mission),
      state: laneState(mission),
      halted: mission.halted,
      counts,
      bars,
      lastActivity,
    });
  }
  lanes.sort((a, b) => compareMissions(a.mission, b.mission));
  if (!Number.isFinite(start)) {
    start = now;
    end = now;
  }
  return { lanes, start, end, openCount };
}

export function matchesState(bar: TaskBar, filter: StateFilter): boolean {
  if (filter === "all") return true;
  if (filter === "open") return bar.outcome === "open";
  if (filter === "review") return isReviewable(bar.task);
  if (filter === "landed") return isLanded(bar.outcome);
  if (filter === "sent-back") return bar.returns.length > 0;
  return bar.outcome === "cancelled" || bar.outcome === "aborted";
}

export function filterLanes(
  lanes: readonly Lane[],
  mission: number | null,
  state: StateFilter,
): Lane[] {
  const out: Lane[] = [];
  for (const lane of lanes) {
    if (mission !== null && lane.mission.id !== mission) continue;
    const bars = lane.bars.filter((bar) => matchesState(bar, state));
    if (state !== "all" && bars.length === 0) continue;
    out.push(bars.length === lane.bars.length ? lane : { ...lane, bars });
  }
  return out;
}

export function phaseAt(bar: TaskBar, at: number, now: number): Segment | null {
  for (const s of bar.segments) if (at >= s.start && at <= (s.end ?? now)) return s;
  return null;
}

interface BarGroup {
  item: TaskBar;
  earlier: ReadonlyArray<{ item: TaskBar }>;
}

export function groupEnd(group: BarGroup): number | null {
  let end = group.item.end;
  if (end === null) return null;
  for (const a of group.earlier) {
    if (a.item.end === null) return null;
    end = Math.max(end, a.item.end);
  }
  return end;
}

export function splitEarlier<G extends BarGroup>(
  groups: readonly G[],
  cut: number | null,
  keep: (group: G) => boolean,
): { current: G[]; earlier: G[]; last: number | null } {
  const current: G[] = [];
  const earlier: G[] = [];
  let last: number | null = null;
  for (const group of groups) {
    const end = groupEnd(group);
    if (cut !== null && end !== null && end < cut && !keep(group)) {
      earlier.push(group);
      last = last === null ? end : Math.max(last, end);
    } else current.push(group);
  }
  return { current, earlier, last };
}

export function earlierLabel(
  count: number,
  cut: number,
  now: number,
  locale: "zh" | "en" = "en",
): string {
  const edge = new Date(cut);
  const pad = (v: number) => String(v).padStart(2, "0");
  const clock = `${pad(edge.getHours())}:${pad(edge.getMinutes())}`;
  const day =
    edge.toDateString() === new Date(now).toDateString()
      ? ""
      : `${edge.toLocaleDateString(locale === "zh" ? "zh-CN" : "en", { weekday: "short" })} `;
  return locale === "zh"
    ? `${count} 个任务在 ${day}${clock} 前结束`
    : `${count} task${count === 1 ? "" : "s"} ended before ${day}${clock}`;
}

export function laneToday(lane: Pick<Lane, "bars">, now: number, day = LANE_DAY_MS): LaneToday {
  const since = now - day;
  let inFlight = 0;
  let landed = 0;
  let lastBack: LaneToday["lastBack"] = null;
  for (const bar of lane.bars) {
    if (bar.outcome === "open") inFlight += 1;
    if (isLanded(bar.outcome) && bar.end !== null && bar.end >= since) landed += 1;
    for (const v of bar.verdicts) {
      if (v.sentBack && v.at >= since && (!lastBack || v.at > lastBack.at))
        lastBack = { ...v, task: bar.label };
    }
  }
  return { inFlight, landed, lastBack };
}

const REASON_CHARS = 100;

export function laneTodayText(today: LaneToday, now: number, locale: "zh" | "en" = "en"): string {
  const zh = locale === "zh";
  const parts: string[] = [];
  if (today.inFlight > 0)
    parts.push(zh ? `${today.inFlight} 个在途` : `${today.inFlight} in flight`);
  if (today.landed > 0)
    parts.push(zh ? `24 小时内合入 ${today.landed}` : `${today.landed} landed in 24 h`);
  if (today.lastBack) {
    const back = today.lastBack;
    const first = back.reason?.split("\n")[0].trim() ?? "";
    const why = first
      ? `: ${first.length > REASON_CHARS ? `${first.slice(0, REASON_CHARS - 1).trimEnd()}…` : first}`
      : "";
    const age = ageText(now - back.at, locale);
    parts.push(
      zh
        ? `${age}前 ${back.verdict}（${back.task}）${why}`
        : `last ${back.verdict} ${age} ago (${back.task})${why}`,
    );
  }
  return parts.join(" · ");
}

export const laneLifetimeText = (counts: LaneCounts): string =>
  [
    `${counts.total} task${counts.total === 1 ? "" : "s"} in all`,
    counts.landed > 0 ? `${counts.landed} landed` : null,
    counts.open > 0 ? `${counts.open} open` : null,
    counts.sentBack > 0 ? `${counts.sentBack} sent back` : null,
    counts.cancelled > 0 ? `${counts.cancelled} cancelled` : null,
  ]
    .filter(Boolean)
    .join(" · ");

export function holdText(
  hold: { expires_ms: number | null; waiting: readonly number[] },
  now: number,
  locale: "zh" | "en" = "en",
): string {
  const zh = locale === "zh";
  const parts = [zh ? "代码源已锁定" : "source held"];
  if (hold.expires_ms !== null) {
    const left = ageText(hold.expires_ms - now, locale);
    parts.push(
      hold.expires_ms <= now
        ? zh
          ? "已过期"
          : "expired"
        : zh
          ? `${left}后到期`
          : `expires in ${left}`,
    );
  }
  const w = hold.waiting.length;
  if (w > 0) parts.push(zh ? `${w} 个任务等待` : `${w} task${w === 1 ? "" : "s"} waiting`);
  return parts.join(" · ");
}

export function holdTitle(
  hold: {
    expires_ms: number | null;
    waiting: readonly number[];
    reason: string | null;
    by: string | null;
    held_at_ms: number | null;
    main: string | null;
  },
  now: number,
): string {
  const lines = [holdText(hold, now)];
  if (hold.reason) lines.push(hold.reason);
  if (hold.by || hold.held_at_ms !== null || hold.main) {
    lines.push(
      [
        hold.by ? `taken by ${hold.by}` : "taken",
        hold.held_at_ms !== null ? `${ageText(Math.max(0, now - hold.held_at_ms))} ago` : null,
        hold.main ? `at main ${hold.main.slice(0, 12)}` : null,
      ]
        .filter(Boolean)
        .join(" "),
    );
  }
  if (hold.waiting.length > 0)
    lines.push(`waiting: ${hold.waiting.map((t) => `T${t}`).join(", ")}`);
  return lines.join("\n");
}

export const headerLane = (all: readonly Lane[], shown: Lane): Lane =>
  all.find((l) => l.key === shown.key) ?? shown;
export const titleReason = (reason: string): string =>
  reason.length > TITLE_REASON_CHARS ? `${reason.slice(0, TITLE_REASON_CHARS - 1)}…` : reason;

export const PHASE_COLOR: Record<Phase, string> = {
  queued: "var(--trace-command)",
  working: "var(--trace-execution)",
  review: "var(--trace-turn)",
  gate: "var(--trace-turn)",
  landing: "var(--trace-tool)",
  revise: "var(--warning)",
};

export const PHASE_LEGEND: ReadonlyArray<{ label: string; zh: string; color: string; hatch?: boolean }> = [
  { label: "assigned", zh: "已分配", color: PHASE_COLOR.queued },
  { label: "Dispatched to agent", zh: "已派给 Agent", color: PHASE_COLOR.working },
  { label: "review · gated", zh: "评审 · 门禁", color: PHASE_COLOR.gate },
  { label: "landing", zh: "合入中", color: PHASE_COLOR.landing },
  { label: "sent back", zh: "退回", color: PHASE_COLOR.revise, hatch: true },
];

const VERDICT_COLORS: Record<string, string> = {
  accepted: "var(--success)",
  rejected: "var(--destructive)",
  aborted: "var(--destructive)",
  conflict: "var(--warning)",
  incompatible: "var(--warning)",
  host_fault: "var(--info)",
};
export const verdictColor = (verdict: string): string =>
  verdict && Object.hasOwn(VERDICT_COLORS, verdict) ? VERDICT_COLORS[verdict] : "var(--muted-foreground)";
