// Grading catalog API client (`GET /api/grading`). Isolated from grading.ts
// so node's test runner executes grading.ts without Vite/fetch globals.

import { peekApi, readApi } from "./api";
import { normalizeGrading, type GradingCatalog } from "./grading.ts";

/** GET /api/grading: the grading catalog and profile names. */
export async function fetchGrading(signal: AbortSignal): Promise<GradingCatalog> {
  return readApi("/api/grading", signal, normalizeGrading);
}

/** The catalog this page read last, at once (null before the first read). */
export function peekGrading(): GradingCatalog | null {
  return peekApi("/api/grading", normalizeGrading);
}
