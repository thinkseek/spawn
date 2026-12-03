// Endpoint URL builders for the Agent Runtime HTTP API.

import { MAX_AGENT_EVENTS_LIMIT, MAX_QUEUE_LIST_LIMIT } from "./constants.ts";
import { validateAfterKey, validateQueueItemId, validateTerminalAddress } from "./validators.ts";

export function agentsListUrl(includeAll: boolean): string {
  return includeAll ? "/api/agents?all=true" : "/api/agents";
}

export function agentSnapshotUrl(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/snapshot`;
}

export function agentEventsUrl(
  address: string,
  options: { limit?: number; afterKey?: string | null } = {},
): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  const params = new URLSearchParams();
  if (options.limit !== undefined) {
    if (
      !Number.isInteger(options.limit) ||
      options.limit < 1 ||
      options.limit > MAX_AGENT_EVENTS_LIMIT
    ) {
      throw new Error(
        `limit must be an integer between 1 and ${MAX_AGENT_EVENTS_LIMIT}`,
      );
    }
    params.set("limit", String(options.limit));
  }
  if (options.afterKey !== undefined && options.afterKey !== null) {
    if (!validateAfterKey(options.afterKey)) {
      throw new Error(`invalid after_key cursor: ${options.afterKey}`);
    }
    params.set("after_key", options.afterKey);
  }
  const query = params.toString();
  const base = `/api/agents/${encodeURIComponent(address)}/events`;
  return query.length > 0 ? `${base}?${query}` : base;
}

export function agentActionUrl(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/action`;
}
export function agentQueueListUrl(
  address: string,
  options: { all?: boolean; limit?: number } = {},
): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  const params = new URLSearchParams();
  if (options.all) {
    params.set("all", "true");
  }
  if (options.limit !== undefined) {
    if (
      !Number.isInteger(options.limit) ||
      options.limit < 1 ||
      options.limit > MAX_QUEUE_LIST_LIMIT
    ) {
      throw new Error(
        `limit must be an integer between 1 and ${MAX_QUEUE_LIST_LIMIT}`,
      );
    }
    params.set("limit", String(options.limit));
  }
  const base = `/api/agents/${encodeURIComponent(address)}/queue`;
  const query = params.toString();
  return query.length > 0 ? `${base}?${query}` : base;
}

export function agentQueueItemUrl(address: string, id: number): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  if (!validateQueueItemId(id)) {
    throw new Error(`invalid queue item id: ${id}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/queue/${id}`;
}

export function agentQueueReorderUrl(address: string, id: number): string {
  return `${agentQueueItemUrl(address, id)}/reorder`;
}

export function agentQueuePromoteUrl(address: string, id: number): string {
  return `${agentQueueItemUrl(address, id)}/promote`;
}

export function agentQueueRequeueUrl(address: string, id: number): string {
  return `${agentQueueItemUrl(address, id)}/requeue`;
}

export function agentQueueDrainUrl(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/queue/drain`;
}

export function agentEventsSyncUrl(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address: ${address}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/events/sync`;
}
