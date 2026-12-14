export const STEP_WINDOW_DEFAULT = 40;

export interface StepWindow<T> {
  readonly shown: readonly T[];
  readonly hiddenCount: number;
  readonly capped: boolean;
}

export function boundStepWindow<T>(
  steps: readonly T[],
  limit: number = STEP_WINDOW_DEFAULT,
  showAll: boolean = false,
): StepWindow<T> {
  const cap = Number.isFinite(limit) && limit >= 1 ? Math.floor(limit) : STEP_WINDOW_DEFAULT;
  if (showAll || steps.length <= cap) return { shown: steps, hiddenCount: 0, capped: false };
  return { shown: steps.slice(0, cap), hiddenCount: steps.length - cap, capped: true };
}
