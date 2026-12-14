import type { TriageSet } from "./attentionTriage.ts";
import { normalizeAttention, type Attention } from "./attention.ts";
import {
  approvePublishPayload,
  normalizeAutomationsBoard,
  type AutomationsBoard,
} from "./automations.ts";
import {
  coverageUrl,
  normalizeCoverageProjects,
  parseCoverageHttpResponse,
  parseFeatureCoverageResponse,
  parseFeatureTruthResponse,
  truthUrl,
  type CoverageProject,
  type FeatureCoverageResponse,
  type FeatureTruthResponse,
} from "./featureCoverage.ts";
import { normalizeGrading, type GradingCatalog } from "./grading.ts";
import { SUBSCRIPTIONS_URL, normalizeSubscriptions, type Subscriptions } from "./subscriptions.ts";
import type { CheckpointActionRequest } from "./taskCheckpoints.ts";
import {
  FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
  TOKEN_KEY,
  chooseToken,
  classifyStorageTokenEvent,
  isAbortError,
  probeAuthWithFetch,
  serveCredential,
  takeUrlToken,
  validateSubmittedToken,
  verifyTokenWithFetch,
  type ApplyTokenResult,
  type AuthProbeResult,
  type AuthSyncEvent,
  type TokenChoice,
  type TokenVerifyResult,
} from "./token.ts";
import {
  recordReadCancel,
  recordReadFailure,
  recordReadStart,
  recordReadSuccess,
} from "./linkHealth.ts";
import {
  bindDeviceCookieWithFetch,
  bindDeviceWithFetch,
  cookieBindWarning,
  fetchAuthSessionWithFetch,
  listDevicesWithFetch,
  logoutDeviceWithFetch,
  renameDeviceWithFetch,
  revokeDeviceWithFetch,
  type AuthSessionInfo,
  type BindDeviceRequest,
  type BindDeviceResponse,
  type CookieBindResult,
  type DeviceAuthResult,
  type DeviceCookieRequest,
  type DeviceRole,
  type DeviceTokenRecord,
  type LogoutDeviceRequest,
  type LogoutDeviceResponse,
} from "./deviceAuth.ts";
import {
  clearSnapshots,
  loadSnapshots,
  removeSnapshot,
  saveSnapshot,
  snapshotStorage,
  tokenScope,
} from "./snapshotCache.ts";
import { SHARED_FOR, Validated } from "./validated.ts";
import { readTail, type EventWindow, type PageReader } from "./sessionWindow.ts";
import { CHANNEL_NAME, LiveStream } from "./stream.ts";
import { actUrl } from "./approvals.ts";
import { MASTER_TIMEOUT_MS, MASTER_URL } from "./master.ts";
import {
  isRecord,
  readObject as obj,
  readList as list,
  readText as text,
  readNumber as num,
  readOptionalNumber as optNum,
  readOptionalTextAny as optText,
  wList,
  wObj,
  wOptObj,
  wStr,
} from "./wire.ts";

export type SessionState = "working" | "waiting" | "blocked" | "completed" | "unknown";

const SESSION_STATES = new Set<SessionState>(["working", "waiting", "blocked", "completed"]);
const toState = (v: unknown): SessionState => {
  if (typeof v !== "string") return "unknown";
  const k = v.toLowerCase() as SessionState;
  return SESSION_STATES.has(k) ? k : "unknown";
};

const readObservation = wOptObj({
  state: wStr("unknown"),
  reason: "s!?",
  based_on_seq: "n",
  confidence: "n",
  judge: wStr("unknown"),
});

const readOpenTask = wObj({
  id: "n",
  state: wStr("unknown"),
  objective: "n?",
  revisions: "n",
  session_id: "s!?",
  last_verdict: "s!?",
});

const readObjectives = wObj({ open: "n", solved: "n", met: "n", owner_judged: "n" });

function normalizeRsi(v: unknown) {
  if (!isRecord(v)) return null;
  const mission = optNum(v.mission);
  if (mission === null) return null;
  const t = obj(v.open_task);
  return {
    mission,
    halted: optText(v.halted),
    baseline: optText(v.baseline),
    resident_session: optText(obj(v.resident).session_id),
    next_objective: optNum(v.next_objective),
    open_task: typeof t.id === "number" ? readOpenTask(t) : null,
    objectives: readObjectives(v.objectives),
  };
}

export function normalizeOverview(value: unknown) {
  const r = obj(value);
  return {
    generated_at_ms: num(r.generated_at_ms, Date.now()),
    sessions: list(r.sessions).flatMap((entry) => {
      const s = obj(entry);
      const id = text(s.session_id);
      if (!id) return [];
      const obs = readObservation(s.observation);
      return [
        {
          session_id: id,
          agent_id: text(s.agent_id),
          state: toState(s.state ?? obs?.state),
          session_seq: num(s.session_seq ?? obs?.based_on_seq),
          recorded_at_ms: num(s.recorded_at_ms),
          observation: obs,
        },
      ];
    }),
    rsi: normalizeRsi(r.rsi),
  };
}

const taskLink = (v: unknown) => {
  const l = obj(v);
  const task = optNum(l.task);
  const session_id = optText(l.session_id);
  return task !== null && session_id ? { task, session_id } : null;
};

const readExecution = wObj({
  execution_id: "s",
  engine: "s",
  started_at_ms: "n",
  ended_at_ms: "n?",
  cause: "s!?",
  exit_code: "n?",
  exit_reported: "b",
  duration_ms: "n?",
  restart_of: "s!?",
});

const readOpenTool = wObj({
  execution_id: "s!?",
  tool_use_id: "s",
  tool_name: wStr("tool"),
  session_seq: "n",
});

const readFreshness = wOptObj({
  last_session_seq: "n",
  last_event_id: "n",
  last_event_at_ms: "n",
  event_count: "n",
});

const readTimelineEvent = wObj({
  session_seq: "n",
  event_id: "n",
  execution_id: "s!?",
  source: wStr("unknown"),
  event_name: wStr("unknown"),
  detail: (v: unknown) => v,
  recorded_at_ms: "n",
});

export type Observation = NonNullable<ReturnType<typeof readObservation>>;
export type RsiSummary = NonNullable<ReturnType<typeof normalizeRsi>>;
export type Overview = ReturnType<typeof normalizeOverview>;
export type OverviewSession = Overview["sessions"][number];
export type TaskLink = NonNullable<ReturnType<typeof taskLink>>;
export type Execution = Omit<ReturnType<typeof readExecution>, "restart_of"> & {
  restart_of?: string | null;
};
export type OpenTool = ReturnType<typeof readOpenTool>;
export type Freshness = NonNullable<ReturnType<typeof readFreshness>>;
export type TimelineEvent = ReturnType<typeof readTimelineEvent>;

export interface Alert {
  key: string;
  kind: string;
  subject: string;
  state: "open" | "notice" | "cleared";
  fired_event_id: number;
  fired_at_ms: number;
  evidence: unknown;
  cleared_event_id: number | null;
  cleared_at_ms: number | null;
  cleared_evidence: unknown;
  text: string;
  scored_at_ms?: number | null;
  outcome?: string | null;
  superseded_by?: string | null;
  verdict?: string | null;
}

export interface SessionDetail {
  session_id: string;
  agent_id: string;
  state: SessionState;
  session_seq: number;
  executions: Execution[];
  reassigned_to?: TaskLink | null;
  reassigned_from?: TaskLink | null;
  open_tools: OpenTool[];
  freshness: Freshness | null;
  timeline: TimelineEvent[];
}

export function normalizeSession(value: unknown): SessionDetail {
  const r = obj(value);
  const stObj = isRecord(r.state) ? r.state : {};
  const obs = readObservation(stObj.observation);
  return {
    session_id: text(r.session_id),
    agent_id: text(r.agent_id, text(stObj.agent_id)),
    state: toState(typeof r.state === "string" ? r.state : obs?.state),
    session_seq: num(r.session_seq ?? stObj.session_seq),
    executions: wList(readExecution)(r.executions),
    reassigned_to: taskLink(r.reassigned_to),
    reassigned_from: taskLink(r.reassigned_from),
    open_tools: wList(readOpenTool)(r.open_tools),
    freshness: readFreshness(r.freshness),
    timeline: wList(readTimelineEvent)(r.timeline).sort(
      (a, b) => a.session_seq - b.session_seq || a.event_id - b.event_id,
    ),
  };
}

function takeAddressToken(): string | null {
  if (typeof window === "undefined") return null;
  const taken = takeUrlToken(window.location.href);
  if (taken.token !== null) {
    try {
      window.history.replaceState(null, "", taken.href);
    } catch {
      /* no history API */
    }
  }
  return taken.token;
}

const tokenChoice: TokenChoice = (() => {
  const fromUrl = takeAddressToken();
  let saved: string | null = null;
  try {
    saved = localStorage.getItem(TOKEN_KEY);
  } catch {
    /* storage disabled */
  }
  const choice = chooseToken(fromUrl, saved);
  try {
    if (choice.save !== null) localStorage.setItem(TOKEN_KEY, choice.save);
    else if (choice.clear) localStorage.removeItem(TOKEN_KEY);
  } catch {
    /* storage disabled */
  }
  if (choice.problem) console.warn(`spawn: ${choice.problem}`);
  return choice;
})();

let serveToken: string | null = tokenChoice.token;
let initialTokenProblem: string | null = tokenChoice.problem;

type AuthSyncListener = (event: AuthSyncEvent) => void;
const authSyncListeners = new Set<AuthSyncListener>();
let authEpoch = 0;
export type AuthEpochReason = "updated" | "signed_out";
type AuthEpochListener = (epoch: number, reason: AuthEpochReason) => void;
const authEpochListeners = new Set<AuthEpochListener>();

export const getAuthEpoch = (): number => authEpoch;
export function subscribeAuthEpoch(listener: AuthEpochListener): () => void {
  authEpochListeners.add(listener);
  return () => authEpochListeners.delete(listener);
}

function advanceAuthEpoch(reason: AuthEpochReason = "updated"): void {
  const next = ++authEpoch;
  reads.clear();
  for (const l of [...authEpochListeners]) {
    if (authEpoch !== next) return;
    if (authEpochListeners.has(l)) l(next, reason);
  }
}

const sameOriginFetch = (url: string, init: RequestInit): Promise<Response> =>
  fetch(url, { credentials: "same-origin", ...init });

export function subscribeAuthSync(listener: AuthSyncListener): () => void {
  authSyncListeners.add(listener);
  return () => authSyncListeners.delete(listener);
}

let authSyncEpoch = 0;
let authCredentialSyncEpoch = 0;
export const getAuthSyncEpoch = (): number => authSyncEpoch;
export const getAuthCredentialSyncEpoch = (): number => authCredentialSyncEpoch;

function emitAuthSync(event: AuthSyncEvent): void {
  const startEpoch = authEpoch;
  const nextSync = ++authSyncEpoch;
  if (event.kind !== "unauthorized") authCredentialSyncEpoch += 1;
  const nextCredSync = authCredentialSyncEpoch;
  for (const l of [...authSyncListeners]) {
    if (
      authSyncEpoch !== nextSync ||
      authCredentialSyncEpoch !== nextCredSync ||
      authEpoch !== startEpoch
    )
      return;
    if (authSyncListeners.has(l)) l(event);
  }
}

export function reportUnauthorizedStatus(status: number | null): void {
  if (status === 401) emitAuthSync({ kind: "unauthorized" });
}

export const getServeToken = (): string | null => serveToken;
export const getInitialTokenProblem = (): string | null => initialTokenProblem;

function applyServeToken(next: string | null, options?: { keepLive?: boolean }): boolean {
  const normalized = next === null ? null : serveCredential(next);
  serveToken = normalized;
  initialTokenProblem = null;
  try {
    if (normalized !== null) localStorage.setItem(TOKEN_KEY, normalized);
    else localStorage.removeItem(TOKEN_KEY);
  } catch {
    /* storage disabled */
  }
  if (normalized === null && !options?.keepLive) {
    const ep = authEpoch;
    const cred = authCredentialSyncEpoch;
    live.stop();
    if (serveToken !== null || authEpoch !== ep || authCredentialSyncEpoch !== cred) return false;
    advanceAuthEpoch("signed_out");
    return serveToken === null && authEpoch === ep + 1 && authCredentialSyncEpoch === cred;
  }
  const ep = authEpoch;
  const sync = authSyncEpoch;
  advanceAuthEpoch("updated");
  return serveToken === normalized && authEpoch === ep + 1 && authSyncEpoch === sync;
}

export function setServeToken(next: string | null, options?: { keepLive?: boolean }): void {
  applyServeToken(next, options);
}

export function clearServeTokenForSignOut(): boolean {
  return applyServeToken(null);
}

export type {
  ApplyTokenResult,
  AuthProbeResult,
  AuthSessionInfo,
  BindDeviceRequest,
  BindDeviceResponse,
  CookieBindResult,
  DeviceAuthResult,
  DeviceCookieRequest,
  DeviceRole,
  DeviceTokenRecord,
  LogoutDeviceRequest,
  LogoutDeviceResponse,
  TokenVerifyResult,
};

export async function probeAuth(signal?: AbortSignal): Promise<AuthProbeResult> {
  const ep = getAuthEpoch();
  const sync = authSyncEpoch;
  const stale = () => Boolean(signal?.aborted) || getAuthEpoch() !== ep || authSyncEpoch !== sync;
  const headers: Record<string, string> = { ...apiHeaders(), "Cache-Control": SHARED_FOR };
  const cachedTag = reads.etagOf("/api/overview");
  if (cachedTag) headers["If-None-Match"] = cachedTag;
  const result = await probeAuthWithFetch(sameOriginFetch, headers, signal, (payload, etag) => {
    if (stale()) return;
    reads.seed("/api/overview", etag, payload, 1_500);
    if (etag)
      saveSnapshot(snapshotStorage(), tokenScope(serveToken), "/api/overview", etag, payload);
  });
  if (stale()) return result;
  if (result.kind === "needs_token") reads.clear();
  else if (
    result.kind === "authenticated" &&
    cachedTag &&
    reads.etagOf("/api/overview") === cachedTag
  ) {
    reads.markFreshFor("/api/overview", 1_500);
  }
  return result;
}

export async function verifyAndApplyToken(
  raw: string,
  signal?: AbortSignal,
): Promise<ApplyTokenResult> {
  const ep = getAuthEpoch();
  const sync = authSyncEpoch;
  const isStillCurrent = () => !signal?.aborted && getAuthEpoch() === ep && authSyncEpoch === sync;
  if (!isStillCurrent()) return { kind: "stale" };
  const checked = validateSubmittedToken(raw);
  if (!checked.ok) return { kind: "error", message: checked.message };
  authCredentialSyncEpoch += 1;
  let appliedToken: string | null = null;
  const isAppliedCurrent = () =>
    appliedToken !== null &&
    !signal?.aborted &&
    serveToken === appliedToken &&
    getAuthEpoch() === ep + 1 &&
    authSyncEpoch === sync;
  let result: TokenVerifyResult;
  try {
    result = await verifyTokenWithFetch(
      raw,
      sameOriginFetch,
      (token) => {
        if (!isStillCurrent()) return;
        setServeToken(token);
        appliedToken = token;
      },
      signal,
      (payload, etag) => {
        if (!isAppliedCurrent()) return;
        reads.seed("/api/overview", etag, payload, 1_500);
        if (etag)
          saveSnapshot(snapshotStorage(), tokenScope(serveToken), "/api/overview", etag, payload);
      },
    );
  } catch (cause) {
    if (isAbortError(cause) || !isStillCurrent()) return { kind: "stale" };
    throw cause;
  }
  if (!result.ok)
    return isStillCurrent() ? { kind: "error", message: result.message } : { kind: "stale" };
  return isAppliedCurrent() ? { kind: "applied" } : { kind: "stale" };
}

if (typeof window !== "undefined") {
  window.addEventListener("storage", (event) => {
    const change = classifyStorageTokenEvent(event.key, event.newValue, serveToken);
    if (!change) return;
    initialTokenProblem = null;
    if (change.kind === "signed_out") {
      serveToken = null;
      const ep = authEpoch;
      const sync = authSyncEpoch;
      live.stop();
      if (serveToken !== null || authEpoch !== ep || authSyncEpoch !== sync) return;
      advanceAuthEpoch("signed_out");
      if (serveToken !== null || authEpoch !== ep + 1 || authSyncEpoch !== sync) return;
      emitAuthSync(change);
      return;
    }
    if (change.kind === "token_updated") {
      serveToken = change.token;
      advanceAuthEpoch("updated");
      emitAuthSync(change);
    }
  });
  window.addEventListener("hashchange", () => {
    const token = serveCredential(takeAddressToken());
    if (token === null || token === serveToken || !applyServeToken(token)) return;
    emitAuthSync({ kind: "token_updated", token });
  });
}

export type ApiRequestAccess = "read" | "write";

export function apiError(status: number, detail = "", access: ApiRequestAccess = "read"): Error {
  if (status === 401) {
    const problem = initialTokenProblem ? `${initialTokenProblem} ` : "";
    return new Error(
      problem +
        (serveToken
          ? "HTTP 401: the saved token is wrong; open this page once as /?token=<SPAWN_SERVE_TOKEN from spawn.env>"
          : "HTTP 401: no token; open this page once as /?token=<SPAWN_SERVE_TOKEN from spawn.env>, or from this machine at http://127.0.0.1:8787"),
    );
  }
  if (status === 403) {
    if (access === "write")
      return new Error(
        detail
          ? `只读权限受限（HTTP 403）：${detail}`
          : "只读权限受限（HTTP 403）：当前访问仅限只读操作",
      );
    return new Error(
      detail ? `访问被服务端拒绝（HTTP 403）：${detail}` : FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
    );
  }
  return new Error(detail ? `HTTP ${status}: ${detail}` : `HTTP ${status}`);
}

export function apiHeaders(): Record<string, string> {
  const headers: Record<string, string> = { Accept: "application/json" };
  if (serveToken) headers.Authorization = `Bearer ${serveToken}`;
  return headers;
}

export const reads = new Validated(sameOriginFetch, {
  onPersist: (url, etag, raw) =>
    saveSnapshot(snapshotStorage(), tokenScope(serveToken), url, etag, raw),
  onEvict: (url) => removeSnapshot(snapshotStorage(), tokenScope(serveToken), url),
  onClear: () => clearSnapshots(snapshotStorage()),
});

{
  const storage = snapshotStorage();
  if (storage) {
    for (const entry of loadSnapshots(storage, tokenScope(serveToken)))
      reads.seed(entry.url, entry.etag, entry.raw);
  }
}

export const peekApi = <T>(url: string, normalize: (raw: unknown) => T): T | null =>
  reads.peek(url, normalize);
export const peekOverview = (): Overview | null => peekApi("/api/overview", normalizeOverview);
export const peekAttention = (): Attention | null => peekApi("/api/attention", normalizeAttention);

export function readApi<T>(
  url: string,
  signal: AbortSignal,
  normalize: (raw: unknown) => T,
): Promise<T> {
  const ep = getAuthEpoch();
  const isCurrent = () => !signal.aborted && getAuthEpoch() === ep;
  const startedAt = typeof performance !== "undefined" ? performance.now() : Date.now();
  recordReadStart();
  return reads
    .read(url, normalize, {
      signal,
      headers: apiHeaders(),
      isCurrent,
      fail: (status, detail) => {
        if (!isCurrent()) throw new DOMException("The operation was aborted.", "AbortError");
        reportUnauthorizedStatus(status);
        return apiError(status, detail, "read");
      },
    })
    .then(
      (value) => {
        recordReadSuccess(
          (typeof performance !== "undefined" ? performance.now() : Date.now()) - startedAt,
        );
        return value;
      },
      (cause: unknown) => {
        if (isAbortError(cause) || !isCurrent()) recordReadCancel();
        else recordReadFailure(cause instanceof Error ? cause.message : String(cause));
        throw cause;
      },
    );
}

export const fetchOverview = (signal: AbortSignal): Promise<Overview> =>
  readApi("/api/overview", signal, normalizeOverview);
export const fetchAttention = (signal: AbortSignal): Promise<Attention> =>
  readApi("/api/attention", signal, normalizeAttention);

const keyHeader = (body: Record<string, unknown>): Record<string, string> =>
  typeof body.key === "string" ? { "Idempotency-Key": body.key } : {};

async function postJson(
  url: string,
  body: Record<string, unknown>,
  signal?: AbortSignal,
  extra: Record<string, string> = {},
): Promise<{ status: number | null; body: unknown }> {
  const ep = getAuthEpoch();
  let response: Response;
  try {
    response = await fetch(url, {
      method: "POST",
      credentials: "same-origin",
      signal,
      cache: "no-store",
      headers: { ...apiHeaders(), "Content-Type": "application/json", ...extra },
      body: JSON.stringify(body),
    });
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") throw cause;
    return { status: null, body: null };
  }
  if (!signal?.aborted && getAuthEpoch() === ep) reportUnauthorizedStatus(response.status);
  let answer: unknown = null;
  try {
    answer = await response.json();
  } catch {
    /* non-JSON */
  }
  return { status: response.status, body: answer };
}

const postWrite = (
  sessionId: string,
  path: "input" | "key" | "restart" | "reassign",
  body: Record<string, unknown>,
  signal?: AbortSignal,
) =>
  postJson(`/api/sessions/${encodeURIComponent(sessionId)}/${path}`, body, signal, keyHeader(body));

export const postInput = (sessionId: string, body: Record<string, unknown>, signal?: AbortSignal) =>
  postWrite(sessionId, "input", body, signal);
export const postKey = (
  sessionId: string,
  body: { name: string; key: string },
  signal?: AbortSignal,
) => postWrite(sessionId, "key", body, signal);
export const postTaskMove = (
  sessionId: string,
  action: "restart" | "reassign",
  body: { reason: string; key: string },
  signal?: AbortSignal,
) => postWrite(sessionId, action, body, signal);
export const postResume = (
  mission: number,
  body: { halt: number; key: string } | { probe: true },
  signal?: AbortSignal,
) => postJson(`/api/missions/${encodeURIComponent(String(mission))}/resume`, body, signal);
export const postPause = (mission: number, key: string, reason?: string, signal?: AbortSignal) =>
  postJson(
    `/api/missions/${encodeURIComponent(String(mission))}/pause`,
    reason === undefined ? {} : { reason },
    signal,
    keyHeader({ key }),
  );
export const postTaskCheckpointAction = (
  taskId: number,
  body: CheckpointActionRequest,
  key: string,
  signal?: AbortSignal,
) =>
  postJson(
    `/api/tasks/${encodeURIComponent(String(taskId))}/checkpoints/action`,
    { ...body },
    signal,
    keyHeader({ key }),
  );
export const postSideChat = (
  sessionId: string,
  body: { question: string; context: string; turns: { question: string; answer: string }[] },
  signal?: AbortSignal,
) => postJson(`/api/sessions/${encodeURIComponent(sessionId)}/side-chat`, body, signal);
export const postApprovalAct = (
  sessionId: string,
  body: Record<string, unknown>,
  signal?: AbortSignal,
) => postJson(actUrl(sessionId), body, signal, keyHeader(body));
export const postAttentionTriage = (set: readonly TriageSet[], signal?: AbortSignal) =>
  postJson("/api/attention/triage", { set }, signal);

export async function postMaster(
  body: Record<string, unknown>,
  signal?: AbortSignal,
  timeoutMs = MASTER_TIMEOUT_MS,
  extraHeaders?: Record<string, string>,
): Promise<{ status: number | null; body: unknown }> {
  const controller = new AbortController();
  let timedOut = false;
  const timer = window.setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
  const onAbort = () => controller.abort();
  signal?.addEventListener("abort", onAbort);
  try {
    return await postJson(MASTER_URL, body, controller.signal, {
      ...keyHeader(body),
      ...extraHeaders,
    });
  } catch (cause) {
    if (timedOut && !signal?.aborted)
      return { status: null, body: { error: `No answer in ${Math.round(timeoutMs / 1000)} s.` } };
    throw cause;
  } finally {
    window.clearTimeout(timer);
    signal?.removeEventListener("abort", onAbort);
  }
}

export const live = new LiveStream({
  fetch: sameOriginFetch,
  headers: apiHeaders,
  channel: () =>
    typeof BroadcastChannel === "function" ? new BroadcastChannel(CHANNEL_NAME) : null,
  locks:
    typeof navigator !== "undefined" && "locks" in navigator && navigator.locks
      ? {
          request: (name: string, callback: () => Promise<void>) =>
            navigator.locks.request(name, callback),
        }
      : null,
  document: typeof document !== "undefined" ? document : null,
  online: typeof window !== "undefined" ? window : null,
});

export interface SessionTail extends SessionDetail {
  window: EventWindow;
}

export async function fetchSessionTail(
  id: string,
  count: number,
  signal: AbortSignal,
): Promise<SessionTail> {
  const head = await readApi(
    `/api/sessions/${encodeURIComponent(id)}?after=${Number.MAX_SAFE_INTEGER}&limit=1`,
    signal,
    normalizeSession,
  );
  const latest = Math.max(head.session_seq, head.freshness?.last_session_seq ?? 0);
  const window = await readTail(latest, sessionReader(id, signal), count, count);
  return { ...head, timeline: window.events, window };
}

export function sessionReader(id: string, signal: AbortSignal): PageReader {
  return async (after, limit) =>
    (
      await readApi(
        `/api/sessions/${encodeURIComponent(id)}?after=${after}&limit=${limit}`,
        signal,
        normalizeSession,
      )
    ).timeline;
}

async function reportIfUnauthorized<T>(
  signal: AbortSignal | undefined,
  fn: () => Promise<DeviceAuthResult<T>>,
): Promise<DeviceAuthResult<T>> {
  const ep = getAuthEpoch();
  const res = await fn();
  if (!res.ok && !signal?.aborted && getAuthEpoch() === ep) reportUnauthorizedStatus(res.status);
  return res;
}

export const fetchAuthSession = (signal?: AbortSignal) =>
  reportIfUnauthorized(signal, () =>
    fetchAuthSessionWithFetch(sameOriginFetch, apiHeaders(), signal),
  );

const warnOfDeviceLeftActive = (r: CookieBindResult) => {
  const w = cookieBindWarning(r);
  if (w) console.warn(`spawn: ${w}`);
};

async function bindDeviceCookie(
  body: DeviceCookieRequest,
  headers: Record<string, string>,
  signal: AbortSignal | undefined,
  opts: { report401?: boolean; checkBearer?: string | null },
): Promise<CookieBindResult> {
  const ep = getAuthEpoch();
  const sync = authSyncEpoch;
  const stale = (expectedEp = ep, expectedSync = sync) =>
    Boolean(signal?.aborted) || getAuthEpoch() !== expectedEp || authSyncEpoch !== expectedSync;
  const bearerChanged = () => opts.checkBearer !== undefined && serveToken !== opts.checkBearer;
  let res: CookieBindResult;
  try {
    res = await bindDeviceCookieWithFetch(sameOriginFetch, body, headers, signal);
  } catch (cause) {
    if (isAbortError(cause) || stale()) return { kind: "stale" };
    throw cause;
  }
  warnOfDeviceLeftActive(res);
  if (stale()) return { kind: "stale" };
  if (opts.report401 && res.kind === "refused") {
    const expSync = res.status === 401 ? sync + 1 : sync;
    reportUnauthorizedStatus(res.status);
    if (stale(ep, expSync) || bearerChanged()) return { kind: "stale" };
  }
  if (res.kind === "bound") {
    advanceAuthEpoch("updated");
    if (stale(ep + 1) || bearerChanged()) return { kind: "stale" };
  }
  return res;
}

export function bindDeviceCookieWithToken(
  rawToken: string,
  body: DeviceCookieRequest,
  signal?: AbortSignal,
): Promise<CookieBindResult> {
  if (signal?.aborted) return Promise.resolve({ kind: "stale" });
  const checked = validateSubmittedToken(rawToken);
  if (!checked.ok) {
    return Promise.resolve({
      kind: "refused",
      status: 400,
      message: checked.message,
      code: "invalid_token_format",
    });
  }
  authCredentialSyncEpoch += 1;
  return bindDeviceCookie(
    body,
    { Accept: "application/json", Authorization: `Bearer ${checked.token}` },
    signal,
    {},
  );
}

export const bindCurrentDeviceCookie = (
  body: DeviceCookieRequest = {},
  signal?: AbortSignal,
): Promise<CookieBindResult> =>
  signal?.aborted
    ? Promise.resolve({ kind: "stale" })
    : bindDeviceCookie(body, apiHeaders(), signal, { report401: true, checkBearer: serveToken });

export const mintPairingDevice = (
  body: Pick<BindDeviceRequest, "label" | "role">,
  signal?: AbortSignal,
) =>
  reportIfUnauthorized(signal, () =>
    bindDeviceWithFetch(
      sameOriginFetch,
      { ...body, set_cookie: false, mint_new: true },
      apiHeaders(),
      signal,
    ),
  );

export async function logoutCurrentDevice(
  body: LogoutDeviceRequest = {},
  signal?: AbortSignal,
): Promise<DeviceAuthResult<LogoutDeviceResponse>> {
  const staleRes: DeviceAuthResult<LogoutDeviceResponse> = {
    ok: false,
    status: 0,
    message: "",
    code: "stale",
  };
  if (signal?.aborted) return staleRes;
  const ep = getAuthEpoch();
  const credSync = authCredentialSyncEpoch;
  const stale = (expectedEp = ep) =>
    Boolean(signal?.aborted) ||
    getAuthEpoch() !== expectedEp ||
    authCredentialSyncEpoch !== credSync;
  let res: DeviceAuthResult<LogoutDeviceResponse>;
  try {
    res = await logoutDeviceWithFetch(sameOriginFetch, body, apiHeaders(), signal);
  } catch (cause) {
    if (isAbortError(cause) || stale()) return staleRes;
    throw cause;
  }
  if (stale()) return staleRes;
  if (res.ok) {
    const bearer = serveToken;
    live.stop();
    if (stale() || serveToken !== bearer) return staleRes;
    advanceAuthEpoch("signed_out");
    if (stale(ep + 1) || serveToken !== bearer) return staleRes;
  }
  return res;
}

export const fetchBoundDevices = (includeRevoked = false, signal?: AbortSignal) =>
  reportIfUnauthorized(signal, () =>
    listDevicesWithFetch(sameOriginFetch, includeRevoked, apiHeaders(), signal),
  );
export const renameBoundDevice = (deviceId: string, label: string, signal?: AbortSignal) =>
  reportIfUnauthorized(signal, () =>
    renameDeviceWithFetch(sameOriginFetch, deviceId, label, apiHeaders(), signal),
  );
export const revokeBoundDevice = (deviceId: string, signal?: AbortSignal) =>
  reportIfUnauthorized(signal, () =>
    revokeDeviceWithFetch(sameOriginFetch, deviceId, apiHeaders(), signal),
  );

export const fetchGrading = (signal: AbortSignal): Promise<GradingCatalog> =>
  readApi("/api/grading", signal, normalizeGrading);
export const peekGrading = (): GradingCatalog | null => peekApi("/api/grading", normalizeGrading);

export const fetchSubscriptions = (signal: AbortSignal): Promise<Subscriptions> =>
  readApi(SUBSCRIPTIONS_URL, signal, normalizeSubscriptions);
export const peekSubscriptions = (): Subscriptions | null =>
  peekApi(SUBSCRIPTIONS_URL, normalizeSubscriptions);

export const fetchAutomations = (signal: AbortSignal): Promise<AutomationsBoard> =>
  readApi("/api/automations", signal, normalizeAutomationsBoard);
export const peekAutomations = (): AutomationsBoard | null =>
  peekApi("/api/automations", normalizeAutomationsBoard);

export async function postAutomationAct(
  payload: Record<string, unknown>,
  idempotencyKey: string,
): Promise<unknown> {
  const response = await sameOriginFetch("/api/automations/act", {
    method: "POST",
    headers: { ...apiHeaders(), "Content-Type": "application/json", "Idempotency-Key": idempotencyKey },
    body: JSON.stringify(payload),
  });
  if (!response.ok) throw apiError(response.status, await response.text(), "write");
  return response.json();
}

export const approveAutomationPublish = (
  runId: number,
  idempotencyKey = `ui-auto-approve-publish-${runId}-${Date.now()}`,
): Promise<unknown> => postAutomationAct(approvePublishPayload(runId), idempotencyKey);

export const fetchCoverageProjects = (signal: AbortSignal): Promise<CoverageProject[]> =>
  readApi("/api/features/coverage/projects", signal, normalizeCoverageProjects);
export const fetchFeatureCoverage = (
  signal: AbortSignal,
  mission: number | null = null,
): Promise<FeatureCoverageResponse> =>
  readApi(coverageUrl("/api/features/coverage", mission), signal, parseFeatureCoverageResponse);
export const fetchFeatureTruth = (
  signal: AbortSignal,
  mission: number | null = null,
  project: string | null = null,
): Promise<FeatureTruthResponse> =>
  readApi(truthUrl({ mission, project }), signal, parseFeatureTruthResponse);

async function postCoverage(
  path: string,
  body: unknown,
  signal?: AbortSignal,
  mission: number | null = null,
): Promise<FeatureCoverageResponse> {
  const response = await sameOriginFetch(coverageUrl(path, mission), {
    method: "POST",
    signal,
    cache: "no-store",
    headers: { ...apiHeaders(), "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  reportUnauthorizedStatus(response.status);
  return parseCoverageHttpResponse(response, (status, detail) => apiError(status, detail, "write"));
}

export const runWildFileScan = (
  signal?: AbortSignal,
  mission: number | null = null,
): Promise<FeatureCoverageResponse> => postCoverage("/api/features/scan", {}, signal, mission);
export const associateWildFile = (
  path: string,
  features: string[],
  signal?: AbortSignal,
  mission: number | null = null,
): Promise<FeatureCoverageResponse> =>
  postCoverage("/api/features/associate", { path, features }, signal, mission);
