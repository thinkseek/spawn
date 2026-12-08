import assert from "node:assert/strict";
import { test } from "node:test";

import type { StreamTurn } from "../src/sessionStream.ts";
import {
  SIDE_CHAT_CLOSED,
  SIDE_CHAT_MAX_TURNS,
  composerQuote,
  seededQuestion,
  sideChatAnswer,
  sideChatContext,
  sideChatRequest,
  sideChatStep,
  stashComposerQuote,
  takeComposerQuote,
  type SideChatLifecycle,
} from "../src/sideChat.ts";

const turn = (q: string, a: string) => ({ question: q, answer: a });

test("open → close with no question is discarded with nothing kept", () => {
  const draft = sideChatStep(SIDE_CHAT_CLOSED, { kind: "open", quotedExcerpt: "error: E0382" });
  assert.deepEqual(draft, { kind: "draft_empty", quotedExcerpt: "error: E0382" });
  assert.deepEqual(sideChatStep(draft, { kind: "close" }), { kind: "discarded" });
});

test("answers accumulate read-only turns; reopening keeps them; close discards", () => {
  let state: SideChatLifecycle = sideChatStep(SIDE_CHAT_CLOSED, { kind: "open", quotedExcerpt: null });
  state = sideChatStep(state, { kind: "answered", turn: turn("q1", "a1") });
  state = sideChatStep(state, { kind: "answered", turn: turn("q2", "a2") });
  assert.deepEqual(state, { kind: "active_read_only", turns: [turn("q1", "a1"), turn("q2", "a2")] });
  assert.equal(sideChatStep(state, { kind: "open", quotedExcerpt: "x" }), state);
  assert.deepEqual(sideChatStep(state, { kind: "close" }), SIDE_CHAT_CLOSED);
  // A late answer after close does not resurrect the chat.
  assert.deepEqual(sideChatStep(SIDE_CHAT_CLOSED, { kind: "answered", turn: turn("q", "a") }), SIDE_CHAT_CLOSED);
});

function streamTurn(n: number, prompt: string): StreamTurn {
  return {
    id: `t${n}`,
    turnNumber: n,
    executionId: null,
    startMs: n,
    endMs: null,
    durationMs: null,
    status: "ok",
    prompt,
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    coarseOnly: false,
    steps: [
      {
        id: `s${n}`,
        index: 1,
        kind: "shell",
        title: "Bash",
        summary: "cargo test",
        body: null,
        startMs: n,
        endMs: n,
        durationMs: null,
        status: "failed",
        outcome: null,
        slow: false,
        repeatedCount: 1,
        repeatPattern: null,
        events: [],
      },
    ],
  };
}

test("context snapshot lists turns and steps, keeping the newest within budget", () => {
  const turns = [streamTurn(1, "first"), streamTurn(2, "second"), streamTurn(3, "third")];
  const full = sideChatContext(turns);
  assert.match(full, /^Turn 1 \(ok\): first\n  #1 shell failed: Bash — cargo test/);
  assert.ok(full.includes("Turn 3 (ok): third"));
  const tight = sideChatContext(turns, 90);
  assert.ok(tight.includes("Turn 3") && !tight.includes("Turn 1"), tight);
  assert.ok(new TextEncoder().encode(tight).length <= 90);
  assert.equal(sideChatContext([]), "");
});

test("request keeps only the newest turns and carries nothing else", () => {
  const turns = Array.from({ length: SIDE_CHAT_MAX_TURNS + 2 }, (_, i) => turn(`q${i}`, `a${i}`));
  const body = sideChatRequest("ctx", turns, "why?");
  assert.deepEqual(Object.keys(body).sort(), ["context", "question", "turns"]);
  assert.equal(body.turns.length, SIDE_CHAT_MAX_TURNS);
  assert.equal(body.turns.at(-1)?.question, `q${SIDE_CHAT_MAX_TURNS + 1}`);
});

test("answers, refusals and unreachable servers", () => {
  assert.deepEqual(sideChatAnswer(200, { answer: "ok" }), { ok: true, answer: "ok" });
  assert.deepEqual(sideChatAnswer(503, { error: "no model" }), { ok: false, error: "no model" });
  assert.deepEqual(sideChatAnswer(null, null), { ok: false, error: "The server was not reached." });
  assert.deepEqual(sideChatAnswer(500, "x"), { ok: false, error: "HTTP 500" });
});

test("selection seeds a quoted question; answers quote back into the reply box", () => {
  assert.equal(seededQuestion(null), "");
  assert.equal(seededQuestion("  "), "");
  assert.equal(seededQuestion(" line one\nline two "), "> line one line two\n\n");
  assert.equal(composerQuote("a\nb\n"), "> a\n> b\n\n");

  const memory = new Map<string, string>();
  const store = {
    getItem: (k: string) => memory.get(k) ?? null,
    setItem: (k: string, v: string) => void memory.set(k, v),
    removeItem: (k: string) => void memory.delete(k),
  };
  assert.equal(takeComposerQuote(store, "s1"), null);
  stashComposerQuote(store, "s1", "> one\n\n");
  stashComposerQuote(store, "s1", "> two\n\n");
  assert.equal(takeComposerQuote(store, "s2"), null);
  assert.equal(takeComposerQuote(store, "s1"), "> one\n\n> two\n\n");
  assert.equal(takeComposerQuote(store, "s1"), null);
  assert.equal(memory.size, 0);
});
