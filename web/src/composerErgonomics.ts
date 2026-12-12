// Composer ergonomics (#617): the pure half of the agent composer's
// shortcuts, large-paste folding and Prompt Stash. No React, no DOM: the
// panel feeds it key chords and pasted text, and acts on what it answers.

import type { AgentQueueItem, AgentQueueMode } from "./agent-runtime/types.ts";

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
