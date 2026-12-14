import type { TimelineEvent } from "./api";

export const PAGE_EVENTS = 300;
export const MAX_PAGES = 8;

export interface EventWindow {
  events: TimelineEvent[];
  after: number;
  through: number;
}

export type PageReader = (after: number, limit: number) => Promise<TimelineEvent[]>;

export function mergeEvents(kept: readonly TimelineEvent[], fresh: readonly TimelineEvent[]): TimelineEvent[] {
  const bySeq = new Map<number, TimelineEvent>();
  for (const event of kept) bySeq.set(event.session_seq, event);
  for (const event of fresh) bySeq.set(event.session_seq, event);
  return [...bySeq.values()].sort((a, b) => a.session_seq - b.session_seq || a.event_id - b.event_id);
}

export async function readBack(
  window: EventWindow,
  read: PageReader,
  want = PAGE_EVENTS,
  size = PAGE_EVENTS,
): Promise<EventWindow> {
  let { events, after } = window;
  let found = 0;
  for (let page = 0; page < MAX_PAGES && after > 0 && found < want; page += 1) {
    const from = Math.max(0, after - size);
    const older = await read(from, after - from);
    events = mergeEvents(older, events);
    found += older.filter((event) => event.session_seq <= after).length;
    after = from;
  }
  return { events, after, through: window.through };
}

export async function readTail(
  latest: number,
  read: PageReader,
  want = PAGE_EVENTS,
  size = PAGE_EVENTS,
): Promise<EventWindow> {
  const after = Math.max(0, latest - size);
  const events = await read(after, latest - after);
  const window = { events, after, through: latest };
  return events.length >= want ? window : readBack(window, read, want - events.length, size);
}

export function joinTail(held: EventWindow | null, tail: EventWindow): EventWindow {
  if (!held || held.through < tail.after) return tail;
  return {
    events: mergeEvents(held.events, tail.events),
    after: Math.min(held.after, tail.after),
    through: Math.max(held.through, tail.through),
  };
}

export function hasEarlier(window: EventWindow): boolean {
  return window.after > 0;
}
