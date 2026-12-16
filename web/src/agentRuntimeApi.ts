import {
  apiHeaders,
  getAuthEpoch,
  reportUnauthorizedStatus,
  subscribeAuthEpoch,
  subscribeAuthSync,
} from "./api.ts";
import {
  fetchAgentSnapshotWithFetch,
  postAgentActionWithFetch,
} from "./agent-runtime/http.ts";
import { validateTerminalAddress } from "./agent-runtime/validators.ts";
import type {
  AgentEtagEntry,
  AgentFetch,
  AgentResult,
  TuiAction,
  TuiActionOutcome,
  TuiSnapshot,
} from "./agent-runtime/types.ts";
import {
  AttachTicketHttpError,
  attachTicketPath,
  parseAttachTicketResponse,
  type AttachMode,
  type AttachTicketResponse,
} from "./agentAttach.ts";

export {
  fetchGlobalAgents,
  peekGlobalAgents,
  postNodeGuardianEnsure,
  sanitizeAgentsListForCache,
  warmGlobalAgents,
} from "./globalAgents.ts";
export type { NodeGuardianEnsureResponse } from "./globalAgents.ts";

const snapshotEtagCache = new Map<string, AgentEtagEntry<TuiSnapshot>>();
let cacheGeneration = 0;
const clearSnapshotCache = () => {
  cacheGeneration += 1;
  snapshotEtagCache.clear();
};
subscribeAuthEpoch(clearSnapshotCache);
subscribeAuthSync(clearSnapshotCache);

const browserFetch: AgentFetch = (url, init) => fetch(url, { credentials: "same-origin", ...init });
const abortError = () => new DOMException("The operation was aborted.", "AbortError");

function epochGuards(requestEpoch: number, signal?: AbortSignal) {
  const requestGeneration = cacheGeneration;
  const isCurrent = () =>
    !signal?.aborted && getAuthEpoch() === requestEpoch && cacheGeneration === requestGeneration;
  return {
    isCurrent,
    onUnauthorized: () => {
      if (isCurrent()) reportUnauthorizedStatus(401);
    },
  };
}

export function fetchGlobalAgentSnapshot(
  address: string,
  signal: AbortSignal,
  bypassEtag = false,
): Promise<AgentResult<TuiSnapshot>> {
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  return fetchAgentSnapshotWithFetch(browserFetch, apiHeaders(), address, {
    signal,
    etagCache: snapshotEtagCache,
    bypassEtag,
    onUnauthorized,
    isCurrent,
  });
}

export const postGlobalAgentAction = (
  address: string,
  action: TuiAction,
  signal?: AbortSignal,
): Promise<AgentResult<TuiActionOutcome>> => {
  const { onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  return postAgentActionWithFetch(browserFetch, apiHeaders(), address, action, { signal, onUnauthorized });
};

export async function postGlobalAgentAttachTicket(
  address: string,
  signal?: AbortSignal,
  mode: AttachMode = "observe",
): Promise<AttachTicketResponse> {
  if (!validateTerminalAddress(address)) {
    throw new AttachTicketHttpError(400, `invalid terminal address: ${address}`);
  }
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  const check = () => {
    if (!isCurrent()) throw abortError();
  };
  check();
  const headers = apiHeaders();
  const init: RequestInit = { method: "POST", headers, signal };
  if (mode === "interactive") {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify({ mode });
  }
  const res = await browserFetch(attachTicketPath(address), init);
  check();
  if (!res.ok) {
    let detail = "";
    try {
      const b = (await res.json()) as { error?: unknown; message?: unknown };
      if (typeof b?.error === "string") detail = b.error;
      else if (typeof b?.message === "string") detail = b.message;
    } catch {
      /* status-only fallback */
    }
    check();
    if (res.status === 401) onUnauthorized();
    throw new AttachTicketHttpError(
      res.status,
      detail ? `attach-ticket ${res.status}: ${detail}` : `attach-ticket request failed with status ${res.status}`,
    );
  }
  const body: unknown = await res.json();
  check();
  const parsed = parseAttachTicketResponse(body);
  if (!parsed) throw new AttachTicketHttpError(502, "attach-ticket response failed strict validation");
  return parsed;
}
