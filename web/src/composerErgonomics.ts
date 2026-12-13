// Composer ergonomics (#617): the pure half of the agent composer's
// shortcuts, large-paste folding and Prompt Stash. No React, no DOM: the
// panel feeds it key chords and pasted text, and acts on what it answers.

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

/** Where a send goes while the agent is busy. The default follows the
 * auto-route (`auto` live, `queue` exited); the opposite steers into the
 * running turn instead of waiting behind it. */
export type FollowUpRoute =
  | { readonly kind: "default_auto" }
  | { readonly kind: "opposite_steer" };

/** One piece of a draft: typed text, or a large paste folded into a chip. */
export type ComposerBlock =
  | { readonly kind: "inline_text"; readonly text: string }
  | FoldedPaste;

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

/** Pastes of at least this many UTF-8 bytes fold into a chip. */
export const PASTE_FOLD_BYTES = 32_768;
export const PROMPT_STASH_LIMIT = 50;
export const PROMPT_STASH_STORAGE_KEY = "spawn.composer.promptStash.v1";
const PREVIEW_HEAD_CHARS = 400;

/** The key event fields the resolver reads (a `KeyboardEvent` fits). */
export interface KeyChord {
  readonly key: string;
  readonly ctrlKey: boolean;
  readonly metaKey: boolean;
  readonly shiftKey: boolean;
  readonly altKey: boolean;
  readonly repeat: boolean;
  /** IME composition in flight: no shortcut fires. */
  readonly composing: boolean;
}

export interface ComposerKeyContext {
  /** The agent is running a turn (and the terminal has not exited). */
  readonly busy: boolean;
  /** Neither typed text nor folded pastes. */
  readonly draftEmpty: boolean;
}

/** What a keydown in the focused composer asks for. `none` leaves the key
 * to the browser (no preventDefault). */
export type ComposerKeyIntent =
  | { readonly kind: "none" }
  | { readonly kind: "send"; readonly route: FollowUpRoute }
  /** Ours, but nothing runs (a held Enter): swallow the newline only. */
  | { readonly kind: "swallow" }
  | { readonly kind: "force_inline_paste" }
  | { readonly kind: "recall_queued" }
  | { readonly kind: "stash_push" }
  | { readonly kind: "stash_restore" };

const NONE: ComposerKeyIntent = { kind: "none" };

export function resolveComposerKey(
  chord: KeyChord,
  ctx: ComposerKeyContext,
): ComposerKeyIntent {
  if (chord.composing) return NONE;
  const mod = chord.ctrlKey || chord.metaKey;
  const key = chord.key.length === 1 ? chord.key.toLowerCase() : chord.key;
  if (key === "Enter") {
    // Shift+Enter keeps the native newline.
    if (chord.shiftKey && !mod) return NONE;
    if (chord.repeat) return { kind: "swallow" };
    // Enter follows the default route; Cmd/Ctrl+Enter takes the opposite
    // while the agent is busy (and the default otherwise).
    const route: FollowUpRoute =
      mod && ctx.busy ? { kind: "opposite_steer" } : { kind: "default_auto" };
    return { kind: "send", route };
  }
  if (mod && chord.shiftKey && !chord.altKey && key === "v") {
    return { kind: "force_inline_paste" };
  }
  if (mod && !chord.shiftKey && !chord.altKey && key === "s") {
    return { kind: chord.repeat ? "swallow" : ctx.draftEmpty ? "stash_restore" : "stash_push" };
  }
  if (chord.altKey && !mod && !chord.shiftKey && key === "ArrowUp" && ctx.draftEmpty) {
    return { kind: "recall_queued" };
  }
  return NONE;
}

/** The queue mode a route leaves with. Steering an exited terminal is
 * refused server-side, so the opposite only holds while it is live. */
export function routeQueueMode(route: FollowUpRoute, terminalExited: boolean): AgentQueueMode {
  if (terminalExited) return "queue";
  return route.kind === "opposite_steer" ? "steer" : "auto";
}

export function utf8Bytes(text: string): number {
  return new TextEncoder().encode(text).length;
}

export function formatBytes(bytes: number): string {
  return bytes < 1024 ? `${bytes} B` : `${(bytes / 1024).toFixed(1)} KiB`;
}

export type PasteDecision =
  | { readonly kind: "inline" }
  | { readonly kind: "fold"; readonly block: FoldedPaste };

/** Inline a small paste (or any paste the operator forced inline); fold a
 * large one into a chip that keeps the full text. */
export function classifyPaste(text: string, forceInline: boolean, id: string): PasteDecision {
  const byteLength = utf8Bytes(text);
  if (forceInline || byteLength < PASTE_FOLD_BYTES) return { kind: "inline" };
  const lines = text.split("\n").length;
  return {
    kind: "fold",
    block: {
      kind: "folded_paste",
      id,
      label: `Pasted text · ${formatBytes(byteLength)} · ${lines} lines`,
      byteLength,
      previewHead: text.slice(0, PREVIEW_HEAD_CHARS),
      fullText: text,
    },
  };
}

/** The draft as blocks: typed text first, folded pastes after in order. */
export function draftBlocks(text: string, folds: readonly FoldedPaste[]): ComposerBlock[] {
  return [{ kind: "inline_text", text }, ...folds];
}

/** The text that leaves: every non-empty block, joined by a blank line. */
export function serializeBlocks(blocks: readonly ComposerBlock[]): string {
  return blocks
    .map((b) => (b.kind === "inline_text" ? b.text : b.fullText))
    .filter((t) => t.trim().length > 0)
    .join("\n\n");
}

/** Split stashed blocks back into the composer's typed text and chips. */
export function splitBlocks(blocks: readonly ComposerBlock[]): {
  text: string;
  folds: FoldedPaste[];
} {
  const texts: string[] = [];
  const folds: FoldedPaste[] = [];
  for (const b of blocks) {
    if (b.kind === "inline_text") texts.push(b.text);
    else folds.push(b);
  }
  return { text: texts.join("\n\n"), folds };
}

/** Push onto the stash (newest first), keeping the newest `limit`. */
export function pushStash(
  stash: readonly PromptStashEntry[],
  entry: PromptStashEntry,
  limit = PROMPT_STASH_LIMIT,
): PromptStashEntry[] {
  return [entry, ...stash].slice(0, limit);
}

export function removeStash(stash: readonly PromptStashEntry[], id: string): PromptStashEntry[] {
  return stash.filter((e) => e.id !== id);
}

function isBlock(raw: unknown): raw is ComposerBlock {
  if (typeof raw !== "object" || raw === null) return false;
  const b = raw as Record<string, unknown>;
  if (b.kind === "inline_text") return typeof b.text === "string";
  return (
    b.kind === "folded_paste" &&
    typeof b.id === "string" &&
    typeof b.label === "string" &&
    typeof b.byteLength === "number" &&
    typeof b.previewHead === "string" &&
    typeof b.fullText === "string"
  );
}

/** Read a persisted stash; anything malformed is dropped, never thrown. */
export function parseStash(raw: string | null): PromptStashEntry[] {
  if (raw === null) return [];
  let data: unknown;
  try {
    data = JSON.parse(raw);
  } catch {
    return [];
  }
  if (!Array.isArray(data)) return [];
  const out: PromptStashEntry[] = [];
  for (const e of data) {
    if (typeof e !== "object" || e === null) continue;
    const r = e as Record<string, unknown>;
    if (
      typeof r.id === "string" &&
      (r.sessionScope === null || typeof r.sessionScope === "string") &&
      typeof r.createdAtMs === "number" &&
      Array.isArray(r.blocks) &&
      r.blocks.every(isBlock)
    ) {
      out.push({
        id: r.id,
        ...(r.sentMode === "auto" || r.sentMode === "queue" || r.sentMode === "steer"
          ? { sentMode: r.sentMode } : {}),
        sessionScope: r.sessionScope,
        blocks: r.blocks,
        createdAtMs: r.createdAtMs,
      });
    }
  }
  return out.slice(0, PROMPT_STASH_LIMIT);
}

/** The queue item Alt+Up recalls: the newest still-waiting one. None while
 * another item is being edited, so its unsaved edit is never replaced. */
export function latestRecallableQueueItem(
  items: readonly AgentQueueItem[],
  editingItemId: number | null,
): AgentQueueItem | null {
  if (editingItemId !== null) return null;
  let best: AgentQueueItem | null = null;
  for (const item of items) {
    if (item.status !== "queued") continue;
    if (
      best === null ||
      item.created_at_ms > best.created_at_ms ||
      (item.created_at_ms === best.created_at_ms && item.id > best.id)
    ) {
      best = item;
    }
  }
  return best;
}

/** After Stop turns back into Send, Send ignores clicks this long, so a
 * double-tap on Stop cannot submit the draft. */
export const STOP_SEND_GUARD_MS = 500;

/** What the primary button is, and since when it has been Send after Stop. */
export interface PrimaryActionTrack {
  readonly role: "stop" | "send";
  readonly sendAfterStopMs: number;
}

export const INITIAL_PRIMARY_TRACK: PrimaryActionTrack = { role: "send", sendAfterStopMs: -Infinity };

/** Only an interrupt landing (the agent no longer `working`) arms the
 * guard; Stop giving way to Send because a draft was typed does not. */
export function trackPrimaryAction(
  prev: PrimaryActionTrack,
  role: "stop" | "send",
  working: boolean,
  nowMs: number,
): PrimaryActionTrack {
  if (prev.role === role) return prev;
  const interrupted = role === "send" && !working;
  return { role, sendAfterStopMs: interrupted ? nowMs : prev.sendAfterStopMs };
}

/** Editing the draft is deliberate: it ends the guard early. */
export function releaseSendGuard(track: PrimaryActionTrack): PrimaryActionTrack {
  return { ...track, sendAfterStopMs: -Infinity };
}

/** Whether a Send click at `nowMs` lands inside the Stop → Send guard. */
export function sendClickGuarded(track: PrimaryActionTrack, nowMs: number): boolean {
  return track.role === "send" && nowMs - track.sendAfterStopMs < STOP_SEND_GUARD_MS;
}

// ---------------------------------------------------------------------------
// Scoped draft persistence & explicitly submitted pending agent outbox (#739)
// ---------------------------------------------------------------------------

/** Isolation boundary for unsent drafts and pending submissions:
 * identity (account/credential) × project (origin/workspace) × target session. */
export interface DraftScope {
  readonly identity: string;
  readonly project: string;
  readonly session: string;
}

/** One unsent composer draft persisted under a specific {@link DraftScope}. */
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

/** Closed delivery state for an explicitly submitted agent message. */
export type PendingAgentState =
  | { readonly kind: "pending" }
  | { readonly kind: "blocked_target"; readonly reason: string }
  | { readonly kind: "blocked_auth"; readonly reason: string }
  | { readonly kind: "refused"; readonly reason: string };

/** Explicitly submitted agent message waiting for reconnect/retry or recovery. */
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

export const DRAFT_STORAGE_PREFIX = "spawn.draft.v2:";
export const AGENT_OUTBOX_STORAGE_PREFIX = "spawn.agentOutbox.v1:";
const PROMPT_STASH_SCOPED_PREFIX = "spawn.composer.promptStash.v2:";
const MAX_PENDING_AGENT_ENTRIES = 20;

/** Non-reversible 64-bit hex fingerprint so raw tokens/paths never appear in storage keys. */
export function scopeHash(input: string): string {
  let h1 = 0x811c9dc5;
  let h2 = 0x050c5d1f;
  for (let i = 0; i < input.length; i += 1) {
    const code = input.charCodeAt(i);
    h1 ^= code;
    h1 = Math.imul(h1, 0x01000193);
    h2 ^= (code + i) & 0xffff;
    h2 = Math.imul(h2, 0x01000193);
  }
  return `${(h1 >>> 0).toString(16).padStart(8, "0")}${(h2 >>> 0).toString(16).padStart(8, "0")}`;
}

/** Minimal auth-session shape needed to derive a non-secret identity scope. */
export interface DraftAuthPrincipal {
  readonly principal: string;
  readonly role: string;
  readonly device: { readonly id: string } | null;
}

/** Stable non-secret identity scope separating accounts, rotated tokens,
 * cookie-bound devices, and read-only viewers. */
export function draftIdentityScope(
  token: string | null,
  roleKind: "operator" | "viewer",
  authSession?: DraftAuthPrincipal | null,
): string {
  if (token !== null) {
    return `tok:${scopeHash(`tok:${token}`)}:${roleKind}`;
  }
  if (authSession) {
    return `${authSession.principal}:${authSession.device?.id ?? "none"}:${authSession.role}`;
  }
  return `open:${roleKind}`;
}

/** Server `X-Spawn-Expected-Principal` header value for a verified session, or null. */
export function expectedPrincipalTag(
  authSession?: DraftAuthPrincipal | null,
): string | null {
  if (!authSession) return null;
  if (authSession.device?.id) {
    return `${authSession.principal}:${authSession.device.id}`;
  }
  return authSession.principal;
}

/** Project scope for a terminal: combines origin with workspace/project/cwd.
 * Returns null when terminal metadata is not loaded yet. */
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

export function draftStorageKey(scope: DraftScope): string {
  return `${DRAFT_STORAGE_PREFIX}${scope.identity}:${scopeHash(scope.project)}:${scopeHash(scope.session)}`;
}

export function agentOutboxStorageKey(scope: DraftScope): string {
  return `${AGENT_OUTBOX_STORAGE_PREFIX}${scope.identity}:${scopeHash(scope.project)}:${scopeHash(scope.session)}`;
}

export function promptStashStorageKey(identity: string, project: string): string {
  return `${PROMPT_STASH_SCOPED_PREFIX}${identity}:${scopeHash(project)}`;
}

function isQueueMode(raw: unknown): raw is AgentQueueMode {
  return raw === "auto" || raw === "queue" || raw === "steer" || raw === "interrupt";
}

/** Parse one scoped draft; rejects malformed payloads or any scope mismatch (fail-closed). */
export function parseScopedDraft(
  raw: string | null,
  expected: DraftScope,
): ScopedDraftRecord | null {
  if (!raw) return null;
  let data: unknown;
  try {
    data = JSON.parse(raw);
  } catch {
    return null;
  }
  if (typeof data !== "object" || data === null || Array.isArray(data)) return null;
  const r = data as Record<string, unknown>;
  if (
    r.version !== 2 ||
    typeof r.id !== "string" ||
    r.id.length === 0 ||
    r.identity !== expected.identity ||
    r.project !== expected.project ||
    r.session !== expected.session ||
    typeof r.updatedAtMs !== "number" ||
    !Number.isFinite(r.updatedAtMs) ||
    !Array.isArray(r.blocks) ||
    !r.blocks.every(isBlock)
  ) {
    return null;
  }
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

export function readScopedDraft(
  store: KeyValueStore | null,
  scope: DraftScope,
): ScopedDraftRecord | null {
  return parseScopedDraft(readStoredText(store, draftStorageKey(scope)), scope);
}

export function writeScopedDraft(
  store: KeyValueStore | null,
  scope: DraftScope,
  record: ScopedDraftRecord | null,
): boolean {
  const key = draftStorageKey(scope);
  if (record === null) return removeStoredText(store, key);
  return writeStoredJson(store, key, record);
}

function parsePendingAgentState(raw: unknown): PendingAgentState | null {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return null;
  const s = raw as Record<string, unknown>;
  if (s.kind === "pending") return { kind: "pending" };
  if (
    (s.kind === "blocked_target" || s.kind === "blocked_auth" || s.kind === "refused") &&
    typeof s.reason === "string"
  ) {
    return { kind: s.kind, reason: s.reason };
  }
  return null;
}

/** Parse pending agent submissions strictly filtered to `expected` scope. */
export function parsePendingAgentEntries(
  raw: string | null,
  expected: DraftScope,
): PendingAgentEntry[] {
  if (!raw) return [];
  let data: unknown;
  try {
    data = JSON.parse(raw);
  } catch {
    return [];
  }
  if (!Array.isArray(data)) return [];
  const out: PendingAgentEntry[] = [];
  for (const item of data) {
    if (typeof item !== "object" || item === null || Array.isArray(item)) continue;
    const r = item as Record<string, unknown>;
    const state = parsePendingAgentState(r.state);
    if (
      state === null ||
      typeof r.key !== "string" ||
      r.key.length === 0 ||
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
    ) {
      continue;
    }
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

export function readPendingAgentEntries(
  store: KeyValueStore | null,
  scope: DraftScope,
): PendingAgentEntry[] {
  return parsePendingAgentEntries(readStoredText(store, agentOutboxStorageKey(scope)), scope);
}

export function writePendingAgentEntries(
  store: KeyValueStore | null,
  scope: DraftScope,
  entries: readonly PendingAgentEntry[],
): boolean {
  const key = agentOutboxStorageKey(scope);
  if (entries.length === 0) return removeStoredText(store, key);
  return writeStoredJson(store, key, entries.slice(0, MAX_PENDING_AGENT_ENTRIES));
}

export type TargetDeliveryCheck =
  | { readonly ok: true }
  | {
      readonly ok: false;
      readonly kind: "blocked_target" | "blocked_auth";
      readonly reason: string;
    };

/** Verify before retrying a pending submission that neither authorization nor target
 * session/project has changed; returns a closed block reason otherwise. */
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

/** Classify a failed agent queue dispatch into retryable vs blocked/refused recovery. */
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
