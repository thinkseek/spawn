import { animate, useMotionValue, useMotionValueEvent, type MotionValue } from "motion/react";
import { useCallback, useEffect, useRef, useState } from "react";

import { readApi } from "../../api";
import { useLatestRef } from "../../hooks/useCommon";
import { pageHidden } from "../../validated";
import { readList, readNumber, readObject, wList, wObj } from "../../wire";

const EVENT_PAGE_LIMIT = 1000;
const readLogEvent = wObj({
  id: "n",
  agent_id: "s",
  session_id: "s",
  execution_id: "s?",
  source: "s",
  event_name: "s",
  detail: (v: unknown) => v ?? null,
  recorded_at_ms: "n",
});
const normalizeEventPage = (value: unknown) => {
  const body = readObject(value);
  return {
    events: wList(readLogEvent)(readList(body.events)) as LogEvent[],
    next: readNumber(body.next),
    now_ms: readNumber(body.now_ms, Date.now()),
  };
};
const fetchEvents = (start: { after: number } | { sinceMs: number }, signal: AbortSignal) => {
  const from =
    "after" in start
      ? `after=${start.after}`
      : `since_ms=${Math.max(0, Math.floor(start.sinceMs))}`;
  return readApi(`/api/events?${from}&limit=${EVENT_PAGE_LIMIT}`, signal, normalizeEventPage);
};
async function fetchEventsSince(
  sinceMs: number,
  signal: AbortSignal,
  options: { before?: number; keep?: (event: LogEvent) => boolean } = {},
) {
  const { before = Number.POSITIVE_INFINITY, keep = () => true } = options;
  const take = (page: { events: LogEvent[] }) =>
    page.events.filter((e) => e.id < before && keep(e));
  let page = await fetchEvents({ sinceMs }, signal);
  const events = take(page);
  while (page.events.length >= EVENT_PAGE_LIMIT && page.next < before) {
    page = await fetchEvents({ after: page.next }, signal);
    events.push(...take(page));
  }
  return { events, next: page.next, now_ms: page.now_ms };
}
import {
  admitMarks,
  applyEvent,
  controlRecord,
  effectsOf,
  emptyStage,
  eventsPerMinute,
  gatePassRate,
  landedToday,
  landings,
  prune,
  runningCount,
  stageFromFleet,
  startOfDay,
  type LogEvent,
  type Mode,
  type Stage,
  type Tone,
} from "../../show";
import { pointOf, routePath, travelSeconds, type Point } from "./layout";

export type SceneMark =
  | { id: number; kind: "travel"; tone: Tone; d: string; seconds: number; end: Point }
  | { id: number; kind: "spark"; tone: Tone; at: Point; angle: number }
  | { id: number; kind: "verdict"; tone: Tone; at: Point; verdict: string; accepted: boolean };

export interface ShowNumbers {
  running: number;
  perMinute: number;
  landed: number;
  passRate: number | null;
  landings: Map<number, number>;
  at: number;
}

export type FeedStatus = "loading" | "running" | "error";

export interface ShowFeed {
  stage: Stage;
  marks: SceneMark[];
  numbers: ShowNumbers;
  clock: MotionValue<number>;
  span: { from: number; to: number } | null;
  status: FeedStatus;
  error: string | null;
  removeMark: (id: number) => void;
}

const LIVE_LAG_MS = 4_000;
const POLL_MS = 1_500;
const DAY_MS = 86_400_000;
const NUMBERS_EVERY_MS = 400;
const NO_NUMBERS: ShowNumbers = { running: 0, perMinute: 0, landed: 0, passRate: null, landings: new Map(), at: 0 };

let markIds = 0;
const isControl = (event: LogEvent) => controlRecord(event) !== null;
const errText = (caught: unknown) => (caught instanceof Error ? caught.message : String(caught));

export function useShowFeed({
  mode,
  speed,
  hours,
  fleetAgents,
}: {
  mode: Mode;
  speed: number;
  hours: number;
  fleetAgents: { agent_id: string; live: boolean; execution_id: string | null }[] | null;
}): ShowFeed {
  const clock = useMotionValue(0);
  const [stage, setStage] = useState<Stage>(emptyStage);
  const [marks, setMarks] = useState<SceneMark[]>([]);
  const [numbers, setNumbers] = useState<ShowNumbers>(NO_NUMBERS);
  const [status, setStatus] = useState<FeedStatus>("loading");
  const [error, setError] = useState<string | null>(null);
  const [span, setSpan] = useState<{ from: number; to: number } | null>(null);
  const [replay, setReplay] = useState<{
    events: LogEvent[];
    ledger: LogEvent[];
    from: number;
    to: number;
    round: number;
  } | null>(null);

  const stageRef = useRef<Stage>(stage);
  const queue = useRef<LogEvent[]>([]);
  const cursor = useRef(0);
  const seen = useRef<LogEvent[]>([]);
  const numbersAt = useRef(0);
  const fleetRef = useLatestRef(fleetAgents);

  const putStage = useCallback((next: Stage) => {
    if (next === stageRef.current) return;
    stageRef.current = next;
    setStage(next);
  }, []);

  const reset = useCallback(
    (next: Stage, ledger: LogEvent[], events: LogEvent[]) => {
      queue.current = events;
      cursor.current = 0;
      seen.current = ledger;
      numbersAt.current = 0;
      putStage(next);
      setMarks([]);
    },
    [putStage],
  );

  const refreshNumbers = useCallback((now: number, force = false) => {
    const wall = performance.now();
    if (!force && wall - numbersAt.current < NUMBERS_EVERY_MS) return;
    numbersAt.current = wall;
    seen.current = seen.current.filter((e) => isControl(e) || e.recorded_at_ms > now - 60_000);
    setNumbers({
      running: runningCount(stageRef.current),
      perMinute: eventsPerMinute(seen.current, now),
      landed: landedToday(seen.current, now),
      passRate: gatePassRate(seen.current, now),
      landings: landings(seen.current, now),
      at: now,
    });
  }, []);

  useMotionValueEvent(clock, "change", (now) => {
    const due: LogEvent[] = [];
    const events = queue.current;
    while (cursor.current < events.length && events[cursor.current].recorded_at_ms <= now) {
      due.push(events[cursor.current]);
      cursor.current += 1;
    }
    if (mode === "live" && cursor.current > 5_000) {
      queue.current = events.slice(cursor.current);
      cursor.current = 0;
    }
    let next = stageRef.current;
    const added: SceneMark[] = [];
    for (const event of due) {
      next = applyEvent(next, event);
      for (const effect of effectsOf(event)) {
        if (effect.kind === "travel") {
          const d = routePath(effect.route, next);
          const end = pointOf(effect.route[effect.route.length - 1], next);
          if (d === null || end === null) continue;
          added.push({
            id: (markIds += 1),
            kind: "travel",
            tone: effect.tone,
            d,
            seconds: travelSeconds(effect.route.length * 320),
            end,
          });
        } else {
          const at = pointOf(effect.node, next);
          if (!at) continue;
          added.push(
            effect.kind === "spark"
              ? { id: (markIds += 1), kind: "spark", tone: "trace", at, angle: (event.id * 137.5) % 360 }
              : {
                  id: (markIds += 1),
                  kind: "verdict",
                  tone: "task",
                  at,
                  verdict: effect.verdict,
                  accepted: effect.accepted,
                },
          );
        }
      }
    }
    seen.current.push(...due);
    putStage(prune(next, now));
    if (added.length > 0) setMarks((current) => admitMarks(current, added));
    refreshNumbers(now, due.length > 0 && numbersAt.current === 0);
  });

  useEffect(() => {
    if (mode !== "live") return;
    const controller = new AbortController();
    const { signal } = controller;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let running: { stop: () => void } | undefined;
    let pollNow: (() => void) | undefined;
    const onVisibility = () => {
      if (!pageHidden(document)) pollNow?.();
    };
    document.addEventListener("visibilitychange", onVisibility);
    setStatus("loading");
    setError(null);
    setSpan(null);
    (async () => {
      try {
        const recent = await fetchEventsSince(Date.now() - 60_000, signal);
        const start = recent.now_ms - LIVE_LAG_MS;
        let initial = fleetRef.current ? stageFromFleet(fleetRef.current) : emptyStage();
        for (const e of recent.events) {
          if (e.recorded_at_ms <= start) initial = applyEvent(initial, e);
        }
        reset(
          initial,
          recent.events.filter((e) => e.recorded_at_ms <= start),
          recent.events.filter((e) => e.recorded_at_ms > start),
        );
        clock.jump(start);
        running = animate(clock, start + DAY_MS, { duration: DAY_MS / 1000, ease: "linear" });
        setStatus("running");
        let after = recent.next;
        const firstId = recent.events[0]?.id ?? after + 1;
        void fetchEventsSince(startOfDay(recent.now_ms), signal, { before: firstId, keep: isControl })
          .then((day) => {
            seen.current = [...day.events, ...seen.current];
          })
          .catch(() => undefined);
        let polling = false;
        const poll = async () => {
          if (polling) return;
          if (timer !== undefined) clearTimeout(timer);
          if (pageHidden(document)) return;
          polling = true;
          try {
            const page = await fetchEvents({ after }, signal);
            after = page.next;
            queue.current.push(...page.events);
            setError(null);
          } catch (caught) {
            if (signal.aborted) return;
            setError(errText(caught));
          } finally {
            polling = false;
          }
          if (!signal.aborted) timer = setTimeout(poll, POLL_MS);
        };
        pollNow = () => void poll();
        timer = setTimeout(poll, POLL_MS);
      } catch (caught) {
        if (signal.aborted) return;
        setStatus("error");
        setError(errText(caught));
      }
    })();
    return () => {
      controller.abort();
      if (timer !== undefined) clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisibility);
      running?.stop();
    };
  }, [mode, clock, reset, fleetRef]);

  useEffect(() => {
    if (mode !== "replay") return;
    const controller = new AbortController();
    const { signal } = controller;
    setStatus("loading");
    setError(null);
    setReplay(null);
    (async () => {
      try {
        const from = Date.now() - hours * 3_600_000;
        const page = await fetchEventsSince(from, signal);
        const firstId = page.events[0]?.id ?? page.next + 1;
        const ledger = await fetchEventsSince(startOfDay(from), signal, { before: firstId, keep: isControl });
        setReplay({ events: page.events, ledger: ledger.events, from, to: page.now_ms, round: 0 });
      } catch (caught) {
        if (signal.aborted) return;
        setStatus("error");
        setError(errText(caught));
      }
    })();
    return () => controller.abort();
  }, [mode, hours]);

  const replayKey = replay ? `${replay.from}:${replay.round}` : null;
  const startedKey = useRef<string | null>(null);
  useEffect(() => {
    if (mode !== "replay" || !replay) return;
    if (startedKey.current !== replayKey) {
      startedKey.current = replayKey;
      reset(emptyStage(), [...replay.ledger], replay.events);
      clock.jump(replay.from);
      setSpan({ from: replay.from, to: replay.to });
      setStatus("running");
    }
    const left = Math.max(0, replay.to - clock.get());
    const running = animate(clock, replay.to, {
      duration: left / speed / 1000,
      ease: "linear",
      onComplete: () => setReplay((current) => current && { ...current, round: current.round + 1 }),
    });
    return () => running.stop();
  }, [mode, replay, replayKey, speed, clock, reset]);

  const removeMark = useCallback((id: number) => {
    setMarks((current) => current.filter((mark) => mark.id !== id));
  }, []);

  return { stage, marks, numbers, clock, span, status, error, removeMark };
}
