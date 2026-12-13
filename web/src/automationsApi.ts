// Automations API client (`GET /api/automations`, `POST /api/automations/act`).
// Isolated from automations.ts so node's test runner runs pure normalizers without DOM/fetch.

import { apiError, apiHeaders, peekApi, readApi } from "./api";
import { approvePublishPayload, normalizeAutomationsBoard, type AutomationsBoard } from "./automations.ts";

/** GET /api/automations: schedules, events, long-running goals, and overnight timeline. */
export async function fetchAutomations(signal: AbortSignal): Promise<AutomationsBoard> {
  return readApi("/api/automations", signal, normalizeAutomationsBoard);
}

/** Latest cached automations snapshot, or null before the first fetch. */
export function peekAutomations(): AutomationsBoard | null {
  return peekApi("/api/automations", normalizeAutomationsBoard);
}

/** POST /api/automations/act: operator lifecycle action with Idempotency-Key. */
export async function postAutomationAct(
  payload: Record<string, unknown>,
  idempotencyKey: string,
): Promise<unknown> {
  const response = await fetch("/api/automations/act", {
    method: "POST",
    credentials: "same-origin",
    headers: {
      ...apiHeaders(),
      "Content-Type": "application/json",
      "Idempotency-Key": idempotencyKey,
    },
    body: JSON.stringify(payload),
  });
  if (!response.ok) {
    throw apiError(response.status, await response.text(), "write");
  }
  return response.json();
}

/** POST /api/automations/act (`op: "approve_publish"`) for a `draft_awaiting_publish` run. */
export function approveAutomationPublish(
  runId: number,
  idempotencyKey = `ui-auto-approve-publish-${runId}-${Date.now()}`,
): Promise<unknown> {
  return postAutomationAct(approvePublishPayload(runId), idempotencyKey);
}
