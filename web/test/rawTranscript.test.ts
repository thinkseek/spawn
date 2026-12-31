import assert from "node:assert/strict";
import { test } from "node:test";

import { formatArchiveSessionDisplay, formatSourceLabel, formatTranscriptTime } from "../src/rawArchive.ts";
import { parseRawTranscript } from "../src/rawTranscript.ts";

test("parseRawTranscript extracts Claude, Codex, and PA turns cleanly", () => {
  const sample = [
    JSON.stringify({
      type: "user",
      timestamp: "2026-12-22T14:00:00Z",
      message: { role: "user", content: "Inspect raw session archive" },
    }),
    JSON.stringify({
      type: "assistant",
      message: {
        role: "assistant",
        content: [
          { type: "thinking", thinking: "Let me check schema.sql first" },
          { type: "tool_use", name: "read_file", input: { path: "schema.sql" } },
          { type: "text", text: "All 2,002 sessions are encrypted in R2." },
        ],
      },
    }),
    JSON.stringify({
      type: "response_item",
      payload: {
        type: "message",
        role: "assistant",
        content: [{ type: "output_text", text: "Codex reply verbatim" }],
      },
    }),
    JSON.stringify({
      type: "response_item",
      payload: { type: "function_call", name: "shell", arguments: '{"cmd":"ls"}' },
    }),
    JSON.stringify({ role: "user", text: "PA prompt verbatim" }),
    JSON.stringify({ type: "USER_INPUT", created_at: "2026-12-23T02:00:00Z", content: "AGY user turn" }),
    JSON.stringify({ type: "PLANNER_RESPONSE", model: "gemini-4-neon", thinking: "Checking logs", content: "Root cause found", tool_calls: [{ name: "run_command", args: { cmd: "ls" } }] }),
    JSON.stringify({ type: "GENERIC", source: "run_command", exit_code: 0, content: "ok" }),
  ].join("\n");

  const parsed = parseRawTranscript(sample);
  assert.equal(parsed.totalLines, 8);
  assert.equal(parsed.parsedJsonLines, 8);
  assert.equal(parsed.items.length, 12);
  assert.deepEqual(
    parsed.items.map((i) => i.role),
    ["user", "thinking", "tool", "assistant", "assistant", "tool", "user", "user", "thinking", "assistant", "tool", "tool"],
  );
  assert.equal(parsed.items[0]!.text, "Inspect raw session archive");
  assert.equal(parsed.items[3]!.text, "All 2,002 sessions are encrypted in R2.");
  assert.equal(parsed.items[4]!.text, "Codex reply verbatim");
  assert.equal(parsed.items[6]!.text, "PA prompt verbatim");
  assert.equal(parsed.items[7]!.text, "AGY user turn");
  assert.equal(parsed.items[9]!.text, "Root cause found");
});

test("rawArchive formatting helpers humanize sources, UUID session paths, and timestamps", () => {
  assert.equal(formatSourceLabel("claude_cli", "zh"), "Claude Code");
  assert.equal(formatSourceLabel("t3_code", "zh"), "T3 Code");
  assert.equal(formatSourceLabel("spawn_remote_job", "zh"), "远端任务");
  assert.deepEqual(
    formatArchiveSessionDisplay({
      logical_path: "claude-cli/-home-tiger/3039c4d2-743c-47a0-a0db-a2c7718655bc.jsonl",
      job_id: null,
      session_key: "k1",
    }),
    { title: "tiger", subtitle: "#3039c4d2" },
  );
  assert.deepEqual(
    formatArchiveSessionDisplay({
      logical_path: "claude-cli/-tmp-mmdata-todo-25cc75bb8b7e0533/9a8dfb2-f85f-4a41-8d1c-22cee70a4541.jsonl",
      job_id: null,
      session_key: "k2",
    }),
    { title: "mmdata-todo", subtitle: "#9a8dfb2" },
  );
  assert.deepEqual(
    formatArchiveSessionDisplay({
      logical_path: "t3-code/mac24/transcript.jsonl",
      job_id: null,
      session_key: "k3",
    }),
    { title: "transcript.jsonl", subtitle: "mac24" },
  );
  assert.match(formatTranscriptTime("2026-12-30T07:25:10.542Z"), /^\d{2}-\d{2} \d{2}:\d{2}:\d{2}$/);
  assert.equal(formatTranscriptTime(""), "");
});
