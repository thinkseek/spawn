// Typing guard for single-key shortcuts: a `needs_owner` item that arrives
// while the owner is typing in a field must not take the next stray key as
// a verdict. Arrivals are held until the typing goes idle or the form is
// submitted. The state machine is pure; the hook only feeds it events.
import { useEffect, useRef } from "react";

export const COMPOSER_TYPING_IDLE_MS = 1500;

export interface TypingGuard {
  readonly lastKeyMs: number;
  /** The item keys present at the last reading. */
  readonly seen: ReadonlySet<string>;
  /** Keys that arrived mid-typing and are not yet released. */
  readonly held: ReadonlySet<string>;
}

const NONE: ReadonlySet<string> = new Set();

export function typingGuard(keys: readonly string[]): TypingGuard {
  return { lastKeyMs: -Infinity, seen: new Set(keys), held: NONE };
}

export function isTyping(guard: TypingGuard, nowMs: number): boolean {
  return nowMs - guard.lastKeyMs < COMPOSER_TYPING_IDLE_MS;
}

/** Typing in a text field. After an idle gap the old hold is spent. */
export function noteKeystroke(guard: TypingGuard, nowMs: number): TypingGuard {
  return { ...guard, lastKeyMs: nowMs, held: isTyping(guard, nowMs) ? guard.held : NONE };
}

/** A new reading of the items: keys first seen while typing are held. */
export function noteItems(guard: TypingGuard, keys: readonly string[], nowMs: number): TypingGuard {
  const typing = isTyping(guard, nowMs);
  const held = keys.filter((k) => typing && (guard.held.has(k) || !guard.seen.has(k)));
  return { ...guard, seen: new Set(keys), held: held.length === 0 ? NONE : new Set(held) };
}

/** Submitting ends the typing: everything held is released. */
export function releaseHeld(guard: TypingGuard): TypingGuard {
  return { ...guard, held: NONE };
}

/** The keys held from shortcuts right now (none once typing is idle). */
export function heldKeys(guard: TypingGuard, nowMs: number): ReadonlySet<string> {
  return isTyping(guard, nowMs) ? guard.held : NONE;
}

/** Feeds the guard from window `input` (typing, IME included) and `submit`;
 * returns a reader of the keys held right now, for a keyboard handler. No
 * keydown listener: the page keeps its native keys when nothing is queued. */
export function useTypingHold(keys: readonly string[]): () => ReadonlySet<string> {
  const guard = useRef(typingGuard(keys));
  const signature = keys.join("\u0000");
  useEffect(() => {
    const current = signature === "" ? [] : signature.split("\u0000");
    guard.current = noteItems(guard.current, current, performance.now());
  }, [signature]);
  useEffect(() => {
    const onInput = () => {
      guard.current = noteKeystroke(guard.current, performance.now());
    };
    const onSubmit = () => {
      guard.current = releaseHeld(guard.current);
    };
    window.addEventListener("input", onInput, true);
    window.addEventListener("submit", onSubmit, true);
    return () => {
      window.removeEventListener("input", onInput, true);
      window.removeEventListener("submit", onSubmit, true);
    };
  }, []);
  const read = useRef(() => heldKeys(guard.current, performance.now()));
  return read.current;
}
