// The typing guard: items that arrive while the owner is typing are
// held from single-key triage verdicts until 1.5 s idle or a submit.
//
// Run: `node --test web/test/composerTypingGuard.test.ts` (Node 22 type
// stripping).

import assert from "node:assert/strict";
import { test } from "node:test";

import {
  COMPOSER_TYPING_IDLE_MS,
  heldKeys,
  noteItems,
  noteKeystroke,
  releaseHeld,
  typingGuard,
} from "../src/composerTypingGuard.ts";

const held = (keys: ReadonlySet<string>) => [...keys].sort();

test("an arrival while typing is held until the typing goes idle", () => {
  assert.equal(COMPOSER_TYPING_IDLE_MS, 1500);
  let guard = noteKeystroke(typingGuard(["a"]), 1_000);
  guard = noteItems(guard, ["a", "b"], 1_200);
  assert.deepEqual(held(heldKeys(guard, 1_200)), ["b"]);
  // Another keystroke keeps it held; idle releases it.
  guard = noteKeystroke(guard, 2_000);
  assert.deepEqual(held(heldKeys(guard, 3_499)), ["b"]);
  assert.deepEqual(held(heldKeys(guard, 3_500)), []);
});

test("arrivals while idle are never held", () => {
  const guard = noteItems(typingGuard(["a"]), ["a", "b"], 10_000);
  assert.deepEqual(held(heldKeys(guard, 10_000)), []);
});

test("a submit releases the hold at once", () => {
  let guard = noteKeystroke(typingGuard([]), 0);
  guard = noteItems(guard, ["x"], 100);
  assert.deepEqual(held(heldKeys(guard, 100)), ["x"]);
  assert.deepEqual(held(heldKeys(releaseHeld(guard), 100)), []);
});

test("a spent hold does not revive when typing resumes, and gone keys drop out", () => {
  let guard = noteKeystroke(typingGuard([]), 0);
  guard = noteItems(guard, ["x", "y"], 100);
  guard = noteKeystroke(guard, 5_000);
  assert.deepEqual(held(heldKeys(guard, 5_000)), []);
  guard = noteKeystroke(typingGuard([]), 0);
  guard = noteItems(noteItems(guard, ["x", "y"], 100), ["y"], 200);
  assert.deepEqual(held(heldKeys(guard, 200)), ["y"]);
});
