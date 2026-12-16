import { isRecord, readOptionalText as optText, readStrings as strings } from "./wire.ts";

export interface ObjectiveAdtContract {
  summary: string;
  types: string[];
  invariants: string[];
}

export function normalizeAdtContract(value: unknown): ObjectiveAdtContract | null {
  if (!isRecord(value)) return null;
  const summary = optText(value.summary)?.trim();
  return summary
    ? { summary, types: strings(value.types), invariants: strings(value.invariants) }
    : null;
}
