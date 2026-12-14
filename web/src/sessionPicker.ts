import type { OverviewSession } from "./api.ts";

export interface PickerEntry {
  session: OverviewSession;
  name: string;
}

export function pickerEntries(
  sessions: readonly OverviewSession[],
  nameOf: (sessionId: string) => string | null | undefined,
): PickerEntry[] {
  return sessions
    .map((session) => ({
      session,
      name: nameOf(session.session_id) || session.agent_id || session.session_id,
    }))
    .sort((a, b) => b.session.recorded_at_ms - a.session.recorded_at_ms);
}

export function sessionMatches(entry: PickerEntry, query: string): boolean {
  const words = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return true;
  const haystack = [entry.name, entry.session.agent_id, entry.session.session_id].join("\n").toLowerCase();
  return words.every((word) => haystack.includes(word));
}

export function filterSessions(
  entries: readonly PickerEntry[],
  query: string,
  limit = 80,
): { shown: PickerEntry[]; total: number } {
  const kept = entries.filter((entry) => sessionMatches(entry, query));
  return { shown: kept.slice(0, limit), total: kept.length };
}
