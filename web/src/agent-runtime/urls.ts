// Endpoint URL builders for the Agent Runtime HTTP API.
import { MAX_AGENT_EVENTS_LIMIT, MAX_QUEUE_LIST_LIMIT } from "./constants.ts";
import { validateAfterKey, validateQueueItemId, validateTerminalAddress } from "./validators.ts";

function agentBase(address: string, suffix: string): string {
  if (!validateTerminalAddress(address)) throw new Error(`invalid terminal address: ${address}`);
  return `/api/agents/${encodeURIComponent(address)}/${suffix}`;
}

function setLimit(params: URLSearchParams, limit: number | undefined, max: number): void {
  if (limit === undefined) return;
  if (!Number.isInteger(limit) || limit < 1 || limit > max) {
    throw new Error(`limit must be an integer between 1 and ${max}`);
  }
  params.set("limit", String(limit));
}

const withQuery = (base: string, params: URLSearchParams): string => {
  const q = params.toString();
  return q.length > 0 ? `${base}?${q}` : base;
};

export const agentsListUrl = (includeAll: boolean): string =>
  includeAll ? "/api/agents?all=true" : "/api/agents";

export const agentSnapshotUrl = (address: string): string => agentBase(address, "snapshot");
export const agentActionUrl = (address: string): string => agentBase(address, "action");
export const agentQueueDrainUrl = (address: string): string => agentBase(address, "queue/drain");
export const agentEventsSyncUrl = (address: string): string => agentBase(address, "events/sync");

export function agentEventsUrl(
  address: string,
  options: { limit?: number; afterKey?: string | null } = {},
): string {
  const base = agentBase(address, "events");
  const params = new URLSearchParams();
  setLimit(params, options.limit, MAX_AGENT_EVENTS_LIMIT);
  if (options.afterKey != null) {
    if (!validateAfterKey(options.afterKey)) {
      throw new Error(`invalid after_key cursor: ${options.afterKey}`);
    }
    params.set("after_key", options.afterKey);
  }
  return withQuery(base, params);
}

export function agentQueueListUrl(
  address: string,
  options: { all?: boolean; limit?: number } = {},
): string {
  const base = agentBase(address, "queue");
  const params = new URLSearchParams();
  if (options.all) params.set("all", "true");
  setLimit(params, options.limit, MAX_QUEUE_LIST_LIMIT);
  return withQuery(base, params);
}

export function agentQueueItemUrl(address: string, id: number): string {
  const base = agentBase(address, "queue");
  if (!validateQueueItemId(id)) throw new Error(`invalid queue item id: ${id}`);
  return `${base}/${id}`;
}

export const agentQueueReorderUrl = (address: string, id: number): string =>
  `${agentQueueItemUrl(address, id)}/reorder`;
export const agentQueuePromoteUrl = (address: string, id: number): string =>
  `${agentQueueItemUrl(address, id)}/promote`;
export const agentQueueRequeueUrl = (address: string, id: number): string =>
  `${agentQueueItemUrl(address, id)}/requeue`;
