/* The Sessions view's picker, as data: every session the overview lists,
 * named as the rest of the page names it, newest first, and the ones a
 * search keeps. Pure, tested in web/test/sessionPicker.test.ts. */

import type { OverviewSession } from "./api.ts";

export interface PickerEntry {
  session: OverviewSession;
  /** The page's one name for it (`agentNames`), else its agent id, else
   * its session id. */
  name: string;
}

/** The overview's sessions, named, newest event first. */
export function pickerEntries(
  sessions: readonly OverviewSession[],
  nameOf: (sessionId: string) => string | null | undefined,
): PickerEntry[] {
  return sessions
    .map((session) => ({
      session,
      name: nameOf(session.session_id) || session.agent_id || session.session_id,
    }))
    .sort((left, right) => right.session.recorded_at_ms - left.session.recorded_at_ms);
}

/** Whether every word of `query` is in the entry's name, agent id or
 * session id (case folded); an empty query keeps everything. */
export function sessionMatches(entry: PickerEntry, query: string): boolean {
  const words = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return true;
  const haystack = [entry.name, entry.session.agent_id, entry.session.session_id].join("\n").toLowerCase();
  return words.every((word) => haystack.includes(word));
}

/** The entries a search keeps, at most `limit` of them, and how many
 * matched in all (so the list can say how many it left out). */
export function filterSessions(
  entries: readonly PickerEntry[],
  query: string,
  limit = 80,
): { shown: PickerEntry[]; total: number } {
  const kept = entries.filter((entry) => sessionMatches(entry, query));
  return { shown: kept.slice(0, limit), total: kept.length };
}
