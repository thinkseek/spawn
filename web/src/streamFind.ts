// In-stream find (Cmd/Ctrl+F) and the right-edge minimap for the virtualized
// SessionStreamView. Pure: the view owns the DOM, scroll and focus; this
// module decides what matches, where each match lives, and the minimap marks.

import { filterStreamSteps, type StreamFilter, type StreamTurn } from "./sessionStream.ts";
import { STEP_WINDOW_DEFAULT } from "./sessionSteps.ts";

/** One find hit: a turn's prompt (`stepId` null) or one of its steps. */
export interface StreamMatch {
  readonly turnIndex: number;
  readonly turnId: string;
  readonly stepId: string | null;
  /** `data-find-key` of the matched element in the rendered turn card. */
  readonly key: string;
  /** The step sits past the turn's bounded step window (#472). */
  readonly needsShowAll: boolean;
}

export const promptFindKey = (turnId: string) => `prompt:${turnId}`;

/** Every case-insensitive match of `query` across ALL turns, mounted by the
 * virtual list or not, in reading order. Steps the filter hides never match. */
export function findInStream(turns: readonly StreamTurn[], query: string, filter: StreamFilter): StreamMatch[] {
  const needle = query.trim().toLowerCase();
  if (needle === "") return [];
  const hit = (text: string | null) => text !== null && text.toLowerCase().includes(needle);
  const matches: StreamMatch[] = [];
  turns.forEach((turn, turnIndex) => {
    if (hit(turn.prompt)) {
      matches.push({ turnIndex, turnId: turn.id, stepId: null, key: promptFindKey(turn.id), needsShowAll: false });
    }
    filterStreamSteps(turn.steps, filter).forEach((step, ordinal) => {
      if (!hit(step.title) && !hit(step.summary) && !hit(step.body)) return;
      const needsShowAll = ordinal >= STEP_WINDOW_DEFAULT; // past the bounded step window
      matches.push({ turnIndex, turnId: turn.id, stepId: step.id, key: step.id, needsShowAll });
    });
  });
  return matches;
}

/** The next active match index, wrapping both ways; -1 when there is none. */
export function stepMatch(current: number, count: number, direction: 1 | -1): number {
  if (count === 0) return -1;
  if (current < 0) return direction === 1 ? 0 : count - 1;
  return (current + direction + count) % count;
}

/** The scrollTop that centres an element (top relative to the scroll
 * content) in the viewport, clamped to the scrollable range. */
export function centeredScrollTop(top: number, height: number, viewport: number, scrollHeight: number): number {
  const target = top - Math.max(0, (viewport - height) / 2);
  return Math.round(Math.min(Math.max(0, target), Math.max(0, scrollHeight - viewport)));
}

/** One minimap mark per turn: its slice of the laid-out stream in percent,
 * and whether it failed or holds a failed step. */
export function minimapMarks(turns: readonly StreamTurn[], offsets: ArrayLike<number>, total: number) {
  if (total <= 0) return [];
  return turns.map((turn, index) => {
    const top = offsets[index] ?? 0;
    const bottom = offsets[index + 1] ?? total;
    const failedSteps = turn.steps.filter((step) => step.status === "failed").length;
    return {
      topPct: (top / total) * 100,
      heightPct: (Math.max(0, bottom - top) / total) * 100,
      failedSteps,
      failed: turn.status === "failed" || failedSteps > 0,
    };
  });
}
