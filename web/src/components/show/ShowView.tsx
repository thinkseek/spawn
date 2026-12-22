import { MotionConfig, motion, useMotionValueEvent, useReducedMotion, useTransform } from "motion/react";
import { useState } from "react";

import { useStorePoll, type PollResult } from "../../storePoll";
import type { Fleet } from "../../fleet";
import { clockTime } from "../../format";
import { focusObjective, fetchDashboard, peekDashboard, type RsiMission } from "../../rsi";
import { REPLAY_HOURS, REPLAY_SPEEDS, missionLastLanding, type Mode, type Tone } from "../../show";
import { FilterChips, cx } from "../ui";
import { TONE_COLOR, TONE_LABEL } from "./layout";
import { Scene } from "./Scene";
import { useShowFeed, type ShowFeed, type ShowNumbers } from "./useShowFeed";

export function ShowView({ fleet, present }: { fleet: PollResult<Fleet>; present: boolean }) {
  const [mode, setMode] = useState<Mode>(() =>
    new URLSearchParams(window.location.hash.split("?")[1] ?? "").has("replay") ? "replay" : "live",
  );
  const [speed, setSpeed] = useState<number>(30);
  const [hours, setHours] = useState<number>(3);
  const reduced = useReducedMotion() ?? false;
  const feed = useShowFeed({ mode, speed, hours, fleetAgents: fleet.data?.agents ?? null });
  const missions = useStorePoll("show-missions", fetchDashboard, 15_000, { initial: peekDashboard });

  return (
    <MotionConfig reducedMotion="user">
      <main className="relative min-h-0 min-w-0 flex-1 overflow-hidden bg-page-canvas">
        <Scene stage={feed.stage} marks={feed.marks} reduced={reduced} onMarkDone={feed.removeMark} />
        <Numbers numbers={feed.numbers} />
        <div
          className={cx(
            "pointer-events-none absolute inset-x-4 bottom-4 flex flex-col gap-3 sm:inset-x-6 sm:bottom-5 lg:flex-row lg:items-end lg:justify-between",
            present && "opacity-60 hover:opacity-100",
          )}
        >
          <Missions missions={missions.data?.missions ?? []} numbers={feed.numbers} />
          <div className="pointer-events-auto flex min-w-0 flex-col items-end gap-2 lg:ml-auto">
            <Key />
            <TimeControl
              feed={feed}
              mode={mode}
              speed={speed}
              hours={hours}
              onMode={setMode}
              onSpeed={setSpeed}
              onHours={setHours}
            />
          </div>
        </div>
      </main>
    </MotionConfig>
  );
}

function Numbers({ numbers }: { numbers: ShowNumbers }) {
  const rate = numbers.passRate === null ? "—" : `${Math.round(numbers.passRate * 100)}%`;
  const items: [string, string][] = [
    [String(numbers.running), "agents running"],
    [String(numbers.perMinute), "events / min"],
    [String(numbers.landed), "landed today"],
    [rate, "gate pass rate"],
  ];
  return (
    <dl className="pointer-events-none absolute top-6 left-8 flex flex-wrap gap-x-14 gap-y-4">
      {items.map(([value, label]) => (
        <div key={label} className="flex flex-col-reverse">
          <dt className="mt-1 text-caption text-muted-foreground">{label}</dt>
          <dd className="text-display font-light tracking-tight text-foreground">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

function missionName(mission: RsiMission): string {
  const resident = mission.resident?.name;
  if (resident === "rsi") return "Spawn";
  if (resident === "supply") return "Supply PA";
  return mission.text?.split("\n")[0]?.slice(0, 40) || `mission ${mission.id}`;
}

function openObjective(mission: RsiMission) {
  const focus = focusObjective(mission);
  return focus?.status === "open"
    ? focus
    : (mission.objectives.find((o) => o.id === mission.next_objective) ?? null);
}

function landedText(at: number | null, now: number): string {
  if (at === null) return "no landing yet";
  const minutes = Math.max(0, Math.round((now - at) / 60_000));
  const clock = clockTime(at).slice(0, 5);
  if (minutes < 1) return `landed just now · ${clock}`;
  return `landed ${minutes < 120 ? `${minutes}m` : `${Math.round(minutes / 60)}h`} ago · ${clock}`;
}

function Missions({ missions, numbers }: { missions: RsiMission[]; numbers: ShowNumbers }) {
  if (missions.length === 0) return null;
  return (
    <div className="pointer-events-none flex min-w-0 flex-wrap gap-x-8 gap-y-2 lg:max-w-[55%]">
      {missions.slice(0, 3).map((mission) => {
        const open = openObjective(mission)?.title ?? null;
        return (
          <div key={mission.id} className="min-w-0 max-w-80">
            <div className="text-body font-medium text-foreground">{missionName(mission)}</div>
            <div className="truncate text-caption text-muted-foreground">
              {open ? `open: ${open}` : mission.halted ? "halted" : "no open objective"}
            </div>
            <div className="tnum text-caption text-faint-foreground">
              {landedText(missionLastLanding(mission, numbers.landings, numbers.at), numbers.at)}
            </div>
          </div>
        );
      })}
    </div>
  );
}

const KEY_TONES: Tone[] = ["commit", "command", "task", "landing", "trace"];
const MODE_OPTS: ReadonlyArray<{ id: Mode; label: string }> = [
  { id: "live", label: "live" },
  { id: "replay", label: "replay" },
];
const HOUR_OPTS = REPLAY_HOURS.map((h) => ({ id: h, label: `${h}h` }));
const SPEED_OPTS = REPLAY_SPEEDS.map((s) => ({ id: s, label: `${s}×` }));

function Key() {
  return (
    <ul className="flex flex-wrap justify-end gap-x-4 gap-y-1 text-micro text-faint-foreground">
      {KEY_TONES.map((tone) => (
        <li key={tone} className="flex items-center gap-1.5">
          <span className="size-2 rounded-full" style={{ background: TONE_COLOR[tone] }} />
          {TONE_LABEL[tone]}
        </li>
      ))}
    </ul>
  );
}

function TimeControl(p: {
  feed: ShowFeed;
  mode: Mode;
  speed: number;
  hours: number;
  onMode: (mode: Mode) => void;
  onSpeed: (speed: number) => void;
  onHours: (hours: number) => void;
}) {
  const { feed, mode, speed, hours } = p;
  const [now, setNow] = useState<number | null>(null);
  useMotionValueEvent(feed.clock, "change", (value) => {
    const second = Math.floor(value / 1000) * 1000;
    if (second !== now) setNow(second);
  });
  const span = feed.span;
  const progress = useTransform(feed.clock, (value) =>
    span && span.to > span.from
      ? Math.min(1, Math.max(0, (value - span.from) / (span.to - span.from)))
      : 0,
  );
  const status =
    feed.status === "loading"
      ? mode === "replay"
        ? `loading the last ${hours}h…`
        : "connecting…"
      : feed.status === "error" || feed.error
        ? "event log unreachable"
        : null;
  return (
    <div className="flex max-w-full flex-col items-end gap-1.5">
      <div className="flex flex-wrap items-center justify-end gap-2 sm:gap-3">
        <span className="tnum text-micro text-faint-foreground">
          {status ?? `${mode} · ${clockTime(now)}`}
        </span>
        <FilterChips label="Mode" options={MODE_OPTS} value={mode} onChange={p.onMode} />
        {mode === "replay" && (
          <>
            <FilterChips
              label="Window"
              options={HOUR_OPTS}
              value={hours as (typeof REPLAY_HOURS)[number]}
              onChange={p.onHours}
            />
            <FilterChips
              label="Speed"
              options={SPEED_OPTS}
              value={speed as (typeof REPLAY_SPEEDS)[number]}
              onChange={p.onSpeed}
            />
          </>
        )}
      </div>
      {mode === "replay" && (
        <div className="h-px w-56 bg-foreground/[0.06]">
          <motion.div
            className="h-px origin-left bg-muted-foreground/60"
            style={{ scaleX: progress }}
          />
        </div>
      )}
    </div>
  );
}
