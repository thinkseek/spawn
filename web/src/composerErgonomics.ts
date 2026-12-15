// Pure composer ergonomics: shortcuts, large-paste folding, Prompt Stash, and scoped drafts.
import type { AgentQueueMode } from "./agent-runtime/types.ts";
import {
  readStoredText,
  removeStoredText,
  writeStoredJson,
  type KeyValueStore,
} from "./browserStorage.ts";
import { scopeHash } from "./snapshotCache.ts";
import { utf8Bytes } from "./validated.ts";
import { isRecord } from "./wire.ts";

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
export interface DraftAuthPrincipal {
  readonly principal: string;
  readonly role: string;
  readonly device: { readonly id: string } | null;
}

export const PASTE_FOLD_BYTES = 32_768;
export const PROMPT_STASH_LIMIT = 50;
export const DRAFT_STORAGE_PREFIX = "spawn.draft.v2:";

const PREVIEW_HEAD_CHARS = 400;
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

export { utf8Bytes };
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

const QUEUE_MODES = new Set<string>(["auto", "queue", "steer", "interrupt"]);
const isQueueMode = (v: unknown): v is AgentQueueMode =>
  typeof v === "string" && QUEUE_MODES.has(v);
const isFiniteNum = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v);
const matchesScope = (r: Record<string, unknown>, s: DraftScope): boolean =>
  r.identity === s.identity && r.project === s.project && r.session === s.session;

function isBlock(raw: unknown): raw is ComposerBlock {
  if (!isRecord(raw)) return false;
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

export { scopeHash };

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

export const draftStorageKey = (scope: DraftScope): string =>
  `${DRAFT_STORAGE_PREFIX}${scope.identity}:${scopeHash(scope.project)}:${scopeHash(scope.session)}`;

export function parseScopedDraft(
  raw: string | null,
  expected: DraftScope,
): ScopedDraftRecord | null {
  const r = parseJsonSafe(raw);
  if (
    !isRecord(r) ||
    r.version !== 2 ||
    typeof r.id !== "string" ||
    !r.id ||
    !matchesScope(r, expected) ||
    !isFiniteNum(r.updatedAtMs) ||
    !Array.isArray(r.blocks) ||
    !r.blocks.every(isBlock)
  )
    return null;
  return {
    version: 2,
    id: r.id,
    ...expected,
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
