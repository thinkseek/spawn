// Scoped composer drafts, including compatibility with previously folded pastes.
import {
  readStoredText,
  removeStoredText,
  writeStoredJson,
  type KeyValueStore,
} from "./browserStorage.ts";
import { scopeHash } from "./snapshotCache.ts";
import { isRecord } from "./wire.ts";

type DraftMode = "auto" | "steer" | "queue" | "interrupt";
export type ComposerBlock = { readonly kind: "inline_text"; readonly text: string } | FoldedPaste;
export interface FoldedPaste {
  readonly kind: "folded_paste";
  readonly id: string;
  readonly label: string;
  readonly byteLength: number;
  readonly previewHead: string;
  readonly fullText: string;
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
  readonly sentMode?: DraftMode;
  readonly blocks: readonly ComposerBlock[];
  readonly updatedAtMs: number;
}
interface DraftAuthPrincipal {
  readonly principal: string;
  readonly role: string;
  readonly device: { readonly id: string } | null;
}

const DRAFT_STORAGE_PREFIX = "spawn.draft.v2:";
const DRAFT_MODES = new Set<string>(["auto", "queue", "steer", "interrupt"]);
const isDraftMode = (v: unknown): v is DraftMode => typeof v === "string" && DRAFT_MODES.has(v);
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

export const draftBlocks = (text: string, folds: readonly FoldedPaste[]): ComposerBlock[] => [
  { kind: "inline_text", text },
  ...folds,
];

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
    ...(isDraftMode(r.sentMode) ? { sentMode: r.sentMode } : {}),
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
