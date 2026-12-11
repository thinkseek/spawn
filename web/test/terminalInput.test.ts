// Unit tests for the chunked interactive terminal input writer
// (web/src/terminalInput.ts). Run: `node --test web/test/terminalInput.test.ts`.

import assert from "node:assert/strict";
import { test } from "node:test";

import { ATTACH_INPUT_MAX_UTF8_BYTES } from "../src/agentAttach.ts";
import { TERMINAL_INPUT_CHUNK_BYTES, TerminalInputWriter, chunkUtf8Input } from "../src/terminalInput.ts";

const utf8 = (text: string): number => new TextEncoder().encode(text).length;
const PASTE_START = "\x1b[200~";
const PASTE_END = "\x1b[201~";

/** Writer over a manual scheduler: `step()` runs one deferred drain. */
function harness(accept: (chunk: string) => boolean = () => true) {
  const sent: string[] = [];
  const tasks: Array<() => void> = [];
  const writer = new TerminalInputWriter(
    (chunk) => {
      const ok = accept(chunk);
      if (ok) sent.push(chunk);
      return ok;
    },
    (run) => tasks.push(run),
  );
  const step = (): boolean => {
    const task = tasks.shift();
    task?.();
    return task !== undefined;
  };
  const flush = (): void => {
    while (step());
  };
  return { writer, sent, tasks, step, flush };
}

test("chunkUtf8Input never splits multi-byte characters or surrogate pairs", () => {
  const text = "a中😀é".repeat(50) + "🏳️‍🌈";
  for (const max of [4, 5, 7, 16, 33]) {
    const chunks = chunkUtf8Input(text, max);
    assert.equal(chunks.join(""), text, `lossless at ${max}`);
    for (const chunk of chunks) {
      assert.ok(utf8(chunk) <= max, `chunk ${utf8(chunk)}B <= ${max}`);
      assert.ok(!/[\ud800-\udbff]$/.test(chunk), "no dangling high surrogate");
      assert.ok(!/^[\udc00-\udfff]/.test(chunk), "no orphan low surrogate");
    }
  }
});

test("chunkUtf8Input clamps the limit into the protocol cap and handles empty input", () => {
  assert.deepEqual(chunkUtf8Input(""), []);
  assert.deepEqual(chunkUtf8Input("😀😀", 1), ["😀", "😀"]);
  const big = "x".repeat(ATTACH_INPUT_MAX_UTF8_BYTES * 2);
  const chunks = chunkUtf8Input(big, Number.MAX_SAFE_INTEGER);
  assert.equal(chunks.length, 2);
  assert.ok(chunks.every((chunk) => utf8(chunk) <= ATTACH_INPUT_MAX_UTF8_BYTES));
});

test("a >64 KiB paste drains in order, one deferred chunk per tick, under the cap", () => {
  const { writer, sent, tasks, flush } = harness();
  const paste = PASTE_START + "中文😀".repeat(20_000) + PASTE_END;
  assert.ok(utf8(paste) > ATTACH_INPUT_MAX_UTF8_BYTES);
  writer.sendInput(paste);
  assert.equal(sent.length, 1, "first chunk goes out synchronously");
  assert.equal(tasks.length, 1, "the rest is deferred");
  flush();
  assert.equal(sent.join(""), paste);
  assert.ok(sent.length > 1);
  assert.ok(sent.every((chunk) => utf8(chunk) <= TERMINAL_INPUT_CHUNK_BYTES));
});

test("keystrokes typed while a paste drains keep their order", () => {
  const { writer, sent, flush } = harness();
  const paste = "p".repeat(TERMINAL_INPUT_CHUNK_BYTES * 2);
  writer.sendInput(paste);
  writer.sendInput("k");
  flush();
  assert.equal(sent.join(""), paste + "k");
});

test("Ctrl+C drops the queued paste tail, closes the bracketed paste, then interrupts", () => {
  const { writer, sent, flush } = harness();
  writer.sendInput(PASTE_START + "z".repeat(TERMINAL_INPUT_CHUNK_BYTES * 4) + PASTE_END);
  assert.equal(sent.length, 1);
  writer.sendInput("\x03");
  assert.deepEqual(sent.slice(1), [PASTE_END, "\x03"]);
  flush();
  assert.equal(sent.length, 3, "no stale chunk after the interrupt");
});

test("Ctrl+C without an open paste is sent alone; a Ctrl+C byte inside a paste is just data", () => {
  const { writer, sent } = harness();
  writer.sendInput("\x03");
  assert.deepEqual(sent, ["\x03"]);
  writer.sendInput(PASTE_START + "a\x03b" + PASTE_END);
  assert.deepEqual(sent, ["\x03", PASTE_START + "a\x03b" + PASTE_END]);
  writer.sendInput("\x03");
  assert.deepEqual(sent.slice(2), ["\x03"], "a closed paste needs no recovery");
});

test("a paste marker split across chunks is still tracked", () => {
  const { writer, sent, flush } = harness();
  const pad = "y".repeat(TERMINAL_INPUT_CHUNK_BYTES - 3);
  writer.sendInput(pad + PASTE_START + "z".repeat(TERMINAL_INPUT_CHUNK_BYTES * 3));
  assert.equal(sent.length, 1);
  flush();
  writer.sendInput("\x03");
  assert.deepEqual(sent.slice(-2), [PASTE_END, "\x03"]);
});

test("a send failure mid-paste recovers with ESC[201~ before the next input, never throwing", () => {
  let online = true;
  const { writer, sent, flush } = harness(() => online);
  writer.sendInput(PASTE_START + "z".repeat(TERMINAL_INPUT_CHUNK_BYTES * 3) + PASTE_END);
  online = false;
  flush();
  assert.equal(sent.length, 1, "queue dropped on failure");
  writer.sendInput("lost");
  assert.equal(sent.length, 1);
  online = true;
  writer.sendInput("a");
  assert.deepEqual(sent.slice(1), [PASTE_END, "a"]);
  writer.sendInput("b");
  assert.deepEqual(sent.slice(3), ["b"], "recovery sent once");
});

test("a throwing sender is treated as a failed send", () => {
  let mode: "throw" | "ok" = "ok";
  const sent: string[] = [];
  const writer = new TerminalInputWriter(
    (chunk) => {
      if (mode === "throw") throw new Error("socket gone");
      sent.push(chunk);
      return true;
    },
    (run) => run(),
  );
  writer.sendInput(PASTE_START + "x");
  mode = "throw";
  assert.doesNotThrow(() => writer.sendInput("y"));
  mode = "ok";
  writer.sendInput("z");
  assert.deepEqual(sent, [PASTE_START + "x", PASTE_END, "z"]);
});

test("abort on session teardown closes the open paste; dispose silences the writer", () => {
  const { writer, sent, flush } = harness();
  writer.sendInput(PASTE_START + "z".repeat(TERMINAL_INPUT_CHUNK_BYTES * 2));
  writer.abort();
  assert.deepEqual(sent.slice(1), [PASTE_END]);
  writer.sendInput(PASTE_START + "q");
  writer.dispose();
  assert.equal(sent.at(-1), PASTE_END, "dispose closes the paste best-effort");
  const count = sent.length;
  writer.sendInput("after");
  writer.sendInput("\x03");
  flush();
  assert.equal(sent.length, count);
});
