import { useEffect, useRef } from "react";

export const COMPOSER_TYPING_IDLE_MS = 1500;

export interface TypingGuard {
  readonly lastKeyMs: number;
  readonly seen: ReadonlySet<string>;
  readonly held: ReadonlySet<string>;
}

const NONE: ReadonlySet<string> = new Set();

export function typingGuard(keys: readonly string[]): TypingGuard {
  return { lastKeyMs: -Infinity, seen: new Set(keys), held: NONE };
}

export function isTyping(guard: TypingGuard, nowMs: number): boolean {
  return nowMs - guard.lastKeyMs < COMPOSER_TYPING_IDLE_MS;
}

export function noteKeystroke(guard: TypingGuard, nowMs: number): TypingGuard {
  return { ...guard, lastKeyMs: nowMs, held: isTyping(guard, nowMs) ? guard.held : NONE };
}

export function noteItems(guard: TypingGuard, keys: readonly string[], nowMs: number): TypingGuard {
  const typing = isTyping(guard, nowMs);
  const held = keys.filter((k) => typing && (guard.held.has(k) || !guard.seen.has(k)));
  return { ...guard, seen: new Set(keys), held: held.length === 0 ? NONE : new Set(held) };
}

export function releaseHeld(guard: TypingGuard): TypingGuard {
  return { ...guard, held: NONE };
}

export function heldKeys(guard: TypingGuard, nowMs: number): ReadonlySet<string> {
  return isTyping(guard, nowMs) ? guard.held : NONE;
}

export function useTypingHold(keys: readonly string[]): () => ReadonlySet<string> {
  const guard = useRef(typingGuard(keys));
  const signature = keys.join("\u0000");
  useEffect(() => {
    guard.current = noteItems(guard.current, signature ? signature.split("\u0000") : [], performance.now());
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
