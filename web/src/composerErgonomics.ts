// Pure composer ergonomics: shortcuts, large-paste folding, Prompt Stash, scoped drafts, and pending agent outbox.
import type {
  AgentHttpError,
  AgentQueueItem,
  AgentQueueMode,
  TerminalOrigin,
} from "./agent-runtime/types.ts";
import {
  readStoredText,
  removeStoredText,
  writeStoredJson,
  type KeyValueStore,
} from "./browserStorage.ts";

export type FollowUpRoute = { readonly kind: "default_auto" } | { readonly kind: "opposite_steer" };
export type ComposerBlock = { readonly kind: "inline_text"; readonly text: string } | FoldedPaste;
export interface FoldedPaste {
  readonly kind: "folded_paste";
  readonly id: string;
  readonly label: string;
  readonly byteLength: number;
  readonly previewHead: string;
  readonly fullText: string;
}
export interface PromptStashEntry {
  readonly id: string;
  readonly sessionScope: string | null;
  readonly sentMode?: AgentQueueMode;
  readonly blocks: readonly ComposerBlock[];
  readonly createdAtMs: number;
}
export interface KeyChord {
  readonly key: string;
  readonly ctrlKey: boolean;
  readonly metaKey: boolean;
  readonly shiftKey: boolean;
  readonly altKey: boolean;
  readonly repeat: boolean;
  readonly composing: boolean;
}
export interface ComposerKeyContext {
  readonly busy: boolean;
  readonly draftEmpty: boolean;
}
export type ComposerKeyIntent =
  | { readonly kind: "none" }
  | { readonly kind: "send"; readonly route: FollowUpRoute }
  | { readonly kind: "swallow" }
  | { readonly kind: "force_inline_paste" }
  | { readonly kind: "recall_queued" }
  | { readonly kind: "stash_push" }
  | { readonly kind: "stash_restore" };
export type PasteDecision =
  | { readonly kind: "inline" }
  | { readonly kind: "fold"; readonly block: FoldedPaste };
export interface PrimaryActionTrack {
  readonly role: "stop" | "send";
  readonly sendAfterStopMs: number;
}
export interface DraftScope {
  readonly identity: string;
  readonly project: string;
  readonly session: string;
}
export interface ScopedDraftRecord {
  readonly version: 2;
  readonly id: string;
  readonly identity: string;
  readonly project: string;
  readonly session: string;
  readonly sentMode?: AgentQueueMode;
  readonly blocks: readonly ComposerBlock[];
  readonly updatedAtMs: number;
}
export type PendingAgentState =
  | { readonly kind: "pending" }
  | { readonly kind: "blocked_target"; readonly reason: string }
  | { readonly kind: "blocked_auth"; readonly reason: string }
  | { readonly kind: "refused"; readonly reason: string };
export interface PendingAgentEntry {
  readonly key: string;
  readonly identity: string;
  readonly project: string;
  readonly session: string;
  readonly ownerSession: string | null;
  readonly expectedPrincipal: string | null;
  readonly mode: AgentQueueMode;
  readonly blocks: readonly ComposerBlock[];
  readonly text: string;
  readonly createdAtMs: number;
  readonly attempts: number;
  readonly lastError: string | null;
  readonly state: PendingAgentState;
}
export interface DraftAuthPrincipal {
  readonly principal: string;
  readonly role: string;
  readonly device: { readonly id: string } | null;
}
export type TargetDeliveryCheck =
  | { readonly ok: true }
  | {
      readonly ok: false;
      readonly kind: "blocked_target" | "blocked_auth";
      readonly reason: string;
    };

export const PASTE_FOLD_BYTES = 32_768;
export const PROMPT_STASH_LIMIT = 50;
export const PROMPT_STASH_STORAGE_KEY = "spawn.composer.promptStash.v1";
export const STOP_SEND_GUARD_MS = 500;
export const INITIAL_PRIMARY_TRACK: PrimaryActionTrack = {
  role: "send",
  sendAfterStopMs: -Infinity,
};
export const DRAFT_STORAGE_PREFIX = "spawn.draft.v2:";
export const AGENT_OUTBOX_STORAGE_PREFIX = "spawn.agentOutbox.v1:";

const PREVIEW_HEAD_CHARS = 400;
const PROMPT_STASH_SCOPED_PREFIX = "spawn.composer.promptStash.v2:";
const MAX_PENDING_AGENT_ENTRIES = 20;
const NONE: ComposerKeyIntent = { kind: "none" };

export function resolveComposerKey(chord: KeyChord, ctx: ComposerKeyContext): ComposerKeyIntent {
  if (chord.composing) return NONE;
  const mod = chord.ctrlKey || chord.metaKey;
  const key = chord.key.length === 1 ? chord.key.toLowerCase() : chord.key;
  if (key === "Enter") {
    if (chord.shiftKey && !mod) return NONE;
    if (chord.repeat) return { kind: "swallow" };
    return {
      kind: "send",
      route: mod && ctx.busy ? { kind: "opposite_steer" } : { kind: "default_auto" },
    };
  }
  if (mod && chord.shiftKey && !chord.altKey && key === "v") return { kind: "force_inline_paste" };
  if (mod && !chord.shiftKey && !chord.altKey && key === "s") {
    return { kind: chord.repeat ? "swallow" : ctx.draftEmpty ? "stash_restore" : "stash_push" };
  }
  if (chord.altKey && !mod && !chord.shiftKey && key === "ArrowUp" && ctx.draftEmpty)
    return { kind: "recall_queued" };
  return NONE;
}

export const routeQueueMode = (route: FollowUpRoute, terminalExited: boolean): AgentQueueMode =>
  terminalExited ? "queue" : route.kind === "opposite_steer" ? "steer" : "auto";

export const utf8Bytes = (text: string): number => new TextEncoder().encode(text).length;
export const formatBytes = (bytes: number): string =>
  bytes < 1024 ? `${bytes} B` : `${(bytes / 1024).toFixed(1)} KiB`;

export function classifyPaste(text: string, forceInline: boolean, id: string): PasteDecision {
  const byteLength = utf8Bytes(text);
  if (forceInline || byteLength < PASTE_FOLD_BYTES) return { kind: "inline" };
  return {
    kind: "fold",
    block: {
      kind: "folded_paste",
      id,
      label: `Pasted text · ${formatBytes(byteLength)} · ${text.split("\n").length} lines`,
      byteLength,
      previewHead: text.slice(0, PREVIEW_HEAD_CHARS),
      fullText: text,
    },
  };
}

export const draftBlocks = (text: string, folds: readonly FoldedPaste[]): ComposerBlock[] => [
  { kind: "inline_text", text },
  ...folds,
];

export const serializeBlocks = (blocks: readonly ComposerBlock[]): string =>
  blocks
    .map((b) => (b.kind === "inline_text" ? b.text : b.fullText))
    .filter((t) => t.trim().length > 0)
    .join("\n\n");

export function splitBlocks(blocks: readonly ComposerBlock[]): {
  text: string;
  folds: FoldedPaste[];
} {
  const texts: string[] = [];
  const folds: FoldedPaste[] = [];
  for (const b of blocks)
    if (b.kind === "inline_text") texts.push(b.text);
    else folds.push(b);
  return { text: texts.join("\n\n"), folds };
}

export const pushStash = (
  stash: readonly PromptStashEntry[],
  entry: PromptStashEntry,
  limit = PROMPT_STASH_LIMIT,
): PromptStashEntry[] => [entry, ...stash].slice(0, limit);

export const removeStash = (stash: readonly PromptStashEntry[], id: string): PromptStashEntry[] =>
  stash.filter((e) => e.id !== id);

const isObj = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);
const isQueueMode = (v: unknown): v is AgentQueueMode =>
  v === "auto" || v === "queue" || v === "steer" || v === "interrupt";

function isBlock(raw: unknown): raw is ComposerBlock {
  if (!isObj(raw)) return false;
  if (raw.kind === "inline_text") return typeof raw.text === "string";
  return (
    raw.kind === "folded_paste" &&
    typeof raw.id === "string" &&
    typeof raw.label === "string" &&
    typeof raw.byteLength === "number" &&
    typeof raw.previewHead === "string" &&
    typeof raw.fullText === "string"
  );
}

function parseJsonSafe(raw: string | null): unknown {
  if (!raw) return null;
  try {
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

export function parseStash(raw: string | null): PromptStashEntry[] {
  const data = parseJsonSafe(raw);
  if (!Array.isArray(data)) return [];
  const out: PromptStashEntry[] = [];
  for (const e of data) {
    if (!isObj(e)) continue;
    if (
      typeof e.id === "string" &&
      (e.sessionScope === null || typeof e.sessionScope === "string") &&
      typeof e.createdAtMs === "number" &&
      Array.isArray(e.blocks) &&
      e.blocks.every(isBlock)
    ) {
      out.push({
        id: e.id,
        ...(e.sentMode === "auto" || e.sentMode === "queue" || e.sentMode === "steer"
          ? { sentMode: e.sentMode }
          : {}),
        sessionScope: e.sessionScope,
        blocks: e.blocks,
        createdAtMs: e.createdAtMs,
      });
    }
  }
  return out.slice(0, PROMPT_STASH_LIMIT);
}

export function latestRecallableQueueItem(
  items: readonly AgentQueueItem[],
  editingItemId: number | null,
): AgentQueueItem | null {
  if (editingItemId !== null) return null;
  let best: AgentQueueItem | null = null;
  for (const item of items) {
    if (item.status !== "queued") continue;
    if (
      !best ||
      item.created_at_ms > best.created_at_ms ||
      (item.created_at_ms === best.created_at_ms && item.id > best.id)
    )
      best = item;
  }
  return best;
}

export function trackPrimaryAction(
  prev: PrimaryActionTrack,
  role: "stop" | "send",
  working: boolean,
  nowMs: number,
): PrimaryActionTrack {
  if (prev.role === role) return prev;
  return { role, sendAfterStopMs: role === "send" && !working ? nowMs : prev.sendAfterStopMs };
}

export const releaseSendGuard = (track: PrimaryActionTrack): PrimaryActionTrack => ({
  ...track,
  sendAfterStopMs: -Infinity,
});
export const sendClickGuarded = (track: PrimaryActionTrack, nowMs: number): boolean =>
  track.role === "send" && nowMs - track.sendAfterStopMs < STOP_SEND_GUARD_MS;

export function scopeHash(input: string): string {
  let h1 = 0x811c9dc5;
  let h2 = 0x050c5d1f;
  for (let i = 0; i < input.length; i += 1) {
    const code = input.charCodeAt(i);
    h1 = Math.imul(h1 ^ code, 0x01000193);
    h2 = Math.imul(h2 ^ ((code + i) & 0xffff), 0x01000193);
  }
  return `${(h1 >>> 0).toString(16).padStart(8, "0")}${(h2 >>> 0).toString(16).padStart(8, "0")}`;
}

export function draftIdentityScope(
  token: string | null,
  roleKind: "operator" | "viewer",
  authSession?: DraftAuthPrincipal | null,
): string {
  if (token !== null) return `tok:${scopeHash(`tok:${token}`)}:${roleKind}`;
  if (authSession)
    return `${authSession.principal}:${authSession.device?.id ?? "none"}:${authSession.role}`;
  return `open:${roleKind}`;
}

export const expectedPrincipalTag = (authSession?: DraftAuthPrincipal | null): string | null =>
  !authSession
    ? null
    : authSession.device?.id
      ? `${authSession.principal}:${authSession.device.id}`
      : authSession.principal;

export function terminalProjectScope(
  terminal:
    | {
        readonly origin: TerminalOrigin;
        readonly labels?: Record<string, string>;
        readonly cwd?: string;
      }
    | null
    | undefined,
  origin: string,
): string | null {
  if (!terminal) return null;
  const host = origin.trim() || "local";
  const fromTerminal =
    (terminal.origin.kind === "spawn_managed" ? terminal.origin.workspace?.trim() : "") ||
    terminal.labels?.spawn_project?.trim() ||
    terminal.labels?.project?.trim() ||
    terminal.labels?.spawn_workspace?.trim() ||
    terminal.labels?.repo?.trim() ||
    terminal.cwd?.trim() ||
    "";
  return fromTerminal ? `${host}|${fromTerminal}` : host;
}

export const draftStorageKey = (scope: DraftScope): string =>
  `${DRAFT_STORAGE_PREFIX}${scope.identity}:${scopeHash(scope.project)}:${scopeHash(scope.session)}`;
export const agentOutboxStorageKey = (scope: DraftScope): string =>
  `${AGENT_OUTBOX_STORAGE_PREFIX}${scope.identity}:${scopeHash(scope.project)}:${scopeHash(scope.session)}`;
export const promptStashStorageKey = (identity: string, project: string): string =>
  `${PROMPT_STASH_SCOPED_PREFIX}${identity}:${scopeHash(project)}`;

export function parseScopedDraft(
  raw: string | null,
  expected: DraftScope,
): ScopedDraftRecord | null {
  const r = parseJsonSafe(raw);
  if (!isObj(r)) return null;
  if (
    r.version !== 2 ||
    typeof r.id !== "string" ||
    !r.id ||
    r.identity !== expected.identity ||
    r.project !== expected.project ||
    r.session !== expected.session ||
    typeof r.updatedAtMs !== "number" ||
    !Number.isFinite(r.updatedAtMs) ||
    !Array.isArray(r.blocks) ||
    !r.blocks.every(isBlock)
  )
    return null;
  return {
    version: 2,
    id: r.id,
    identity: r.identity,
    project: r.project,
    session: r.session,
    ...(isQueueMode(r.sentMode) ? { sentMode: r.sentMode } : {}),
    blocks: r.blocks,
    updatedAtMs: r.updatedAtMs,
  };
}

export const readScopedDraft = (
  store: KeyValueStore | null,
  scope: DraftScope,
): ScopedDraftRecord | null =>
  parseScopedDraft(readStoredText(store, draftStorageKey(scope)), scope);

export const writeScopedDraft = (
  store: KeyValueStore | null,
  scope: DraftScope,
  record: ScopedDraftRecord | null,
): boolean => {
  const key = draftStorageKey(scope);
  return record === null ? removeStoredText(store, key) : writeStoredJson(store, key, record);
};

function parsePendingAgentState(raw: unknown): PendingAgentState | null {
  if (!isObj(raw)) return null;
  if (raw.kind === "pending") return { kind: "pending" };
  if (
    (raw.kind === "blocked_target" || raw.kind === "blocked_auth" || raw.kind === "refused") &&
    typeof raw.reason === "string"
  ) {
    return { kind: raw.kind, reason: raw.reason };
  }
  return null;
}

export function parsePendingAgentEntries(
  raw: string | null,
  expected: DraftScope,
): PendingAgentEntry[] {
  const data = parseJsonSafe(raw);
  if (!Array.isArray(data)) return [];
  const out: PendingAgentEntry[] = [];
  for (const r of data) {
    if (!isObj(r)) continue;
    const state = parsePendingAgentState(r.state);
    if (
      !state ||
      typeof r.key !== "string" ||
      !r.key ||
      r.identity !== expected.identity ||
      r.project !== expected.project ||
      r.session !== expected.session ||
      (r.ownerSession !== null && typeof r.ownerSession !== "string") ||
      (r.expectedPrincipal !== null && typeof r.expectedPrincipal !== "string") ||
      !isQueueMode(r.mode) ||
      typeof r.text !== "string" ||
      typeof r.createdAtMs !== "number" ||
      !Number.isFinite(r.createdAtMs) ||
      typeof r.attempts !== "number" ||
      !Number.isFinite(r.attempts) ||
      (r.lastError !== null && typeof r.lastError !== "string") ||
      !Array.isArray(r.blocks) ||
      !r.blocks.every(isBlock)
    )
      continue;
    out.push({
      key: r.key,
      identity: r.identity,
      project: r.project,
      session: r.session,
      ownerSession: r.ownerSession,
      expectedPrincipal: r.expectedPrincipal,
      mode: r.mode,
      blocks: r.blocks,
      text: r.text,
      createdAtMs: r.createdAtMs,
      attempts: r.attempts,
      lastError: r.lastError,
      state,
    });
  }
  return out.slice(0, MAX_PENDING_AGENT_ENTRIES);
}

export const readPendingAgentEntries = (
  store: KeyValueStore | null,
  scope: DraftScope,
): PendingAgentEntry[] =>
  parsePendingAgentEntries(readStoredText(store, agentOutboxStorageKey(scope)), scope);

export const writePendingAgentEntries = (
  store: KeyValueStore | null,
  scope: DraftScope,
  entries: readonly PendingAgentEntry[],
): boolean => {
  const key = agentOutboxStorageKey(scope);
  return entries.length === 0
    ? removeStoredText(store, key)
    : writeStoredJson(store, key, entries.slice(0, MAX_PENDING_AGENT_ENTRIES));
};

export function checkAgentDeliveryTarget(
  entry: PendingAgentEntry,
  currentScope: DraftScope,
  currentOwnerSession: string | null,
  terminalPresent: boolean,
): TargetDeliveryCheck {
  if (entry.identity !== currentScope.identity) {
    return {
      ok: false,
      kind: "blocked_auth",
      reason: "当前登录身份或权限已变化，已阻止自动发送；可找回或复制原文。",
    };
  }
  if (entry.project !== currentScope.project || entry.session !== currentScope.session) {
    return {
      ok: false,
      kind: "blocked_target",
      reason: "目标项目或会话已切换，已阻止自动发送；可找回或复制原文。",
    };
  }
  if (!terminalPresent) {
    return {
      ok: false,
      kind: "blocked_target",
      reason: "目标终端已不存在，已阻止自动发送；可找回或复制原文。",
    };
  }
  if (entry.ownerSession !== null && currentOwnerSession !== entry.ownerSession) {
    return {
      ok: false,
      kind: "blocked_target",
      reason: "目标终端所属会话已变化，已阻止自动发送；可找回或复制原文。",
    };
  }
  return { ok: true };
}

export function classifyPendingAgentError(
  error: AgentHttpError,
): "retry" | "blocked_auth" | "blocked_target" | "refused" {
  switch (error.kind) {
    case "network":
    case "unavailable":
      return "retry";
    case "unauthorized":
    case "forbidden_readonly":
    case "forbidden_external":
    case "forbidden_origin":
      return "blocked_auth";
    case "not_found":
      return "blocked_target";
    case "state_conflict":
      return /target_changed/i.test(error.message) ? "blocked_target" : "refused";
    case "idempotency_conflict":
    case "guard_mismatch":
    case "unobservable_selection":
    case "bad_request":
      return "refused";
  }
}
