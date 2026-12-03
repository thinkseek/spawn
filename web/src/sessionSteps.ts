// Bounded rendering window for one turn's step list (Wave 5 Track 5B,
// issue #472). SessionStreamView virtualizes at the turn-card granularity,
// but a single turn can still contain hundreds of captured steps and its
// `<ol>` used to map every one of them into DOM at once. `boundStepWindow`
// is the pure, testable cap: the first `limit` steps render by default and
// the reader may explicitly expand the whole turn (one turn at a time,
// state owned by the feed so virtual unmount/remount keeps the choice).

/** Default number of step rows rendered per turn before the explicit
 * "show all" opt-in. 40 rows is roughly two viewports of the compact row. */
export const STEP_WINDOW_DEFAULT = 40;

export interface StepWindow<T> {
  /** The steps that should be rendered, in chronological order. */
  readonly shown: readonly T[];
  /** Number of steps withheld by the cap (0 when nothing is hidden). */
  readonly hiddenCount: number;
  /** True when the cap is active and the caller should offer expansion. */
  readonly capped: boolean;
}

/**
 * Window `steps` for rendering.
 *
 * - `showAll === true` (the reader expanded this turn) returns every step.
 * - Lists at or below `limit` are returned unchanged.
 * - Otherwise the first `limit` steps are shown and `hiddenCount` is the
 *   remainder. The window is always a prefix: the turn reads chronologically
 *   and the expand action reveals the continuation in place.
 *
 * `limit` is clamped to a positive integer so a misconfigured cap can never
 * produce an empty window for a non-empty list.
 */
export function boundStepWindow<T>(
  steps: readonly T[],
  limit: number = STEP_WINDOW_DEFAULT,
  showAll: boolean = false,
): StepWindow<T> {
  const cap = Number.isFinite(limit) && limit >= 1 ? Math.floor(limit) : STEP_WINDOW_DEFAULT;
  if (showAll || steps.length <= cap) {
    return { shown: steps, hiddenCount: 0, capped: false };
  }
  return {
    shown: steps.slice(0, cap),
    hiddenCount: steps.length - cap,
    capped: true,
  };
}
