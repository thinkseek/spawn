// Endpoint URL builders for the Agent Runtime HTTP API.
import { validateTerminalAddress } from "./validators.ts";

function agentBase(address: string, suffix: string): string {
  if (!validateTerminalAddress(address)) throw new Error(`invalid terminal address: ${address}`);
  return `/api/agents/${encodeURIComponent(address)}/${suffix}`;
}

export const agentsListUrl = (includeAll: boolean): string =>
  includeAll ? "/api/agents?all=true" : "/api/agents";

export const agentSnapshotUrl = (address: string): string => agentBase(address, "snapshot");
export const agentActionUrl = (address: string): string => agentBase(address, "action");
