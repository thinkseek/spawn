// Home reads no field its server does not send (issue #339). Home's node
// status read `nodes` from `/api/fleet`, which never sent it, so it always
// showed no node. Each check here takes the fields a Home reader reads from
// its own source and the fields the server writes from the Rust source
// that answers it, and fails when the reader reads one the server does not
// write.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const read = (path: string) => readFileSync(new URL(`../../${path}`, import.meta.url), "utf8");

/** The text of the function `signature` opens in `source`, to its closing
 * brace at the start of a line. */
function body(source: string, signature: string): string {
  const start = source.indexOf(signature);
  assert.notEqual(start, -1, `no ${signature}`);
  const end = source.indexOf("\n}\n", start);
  assert.notEqual(end, -1, `no end of ${signature}`);
  return source.slice(start, end);
}

/** The keys a `json!({ ... })` literal writes, the last one in `code`. */
function jsonKeys(code: string): Set<string> {
  const start = code.lastIndexOf("json!({");
  assert.notEqual(start, -1, "no json! literal");
  return new Set([...code.slice(start).matchAll(/"(\w+)":/g)].map((match) => match[1]));
}

/** The fields `code` reads of `name` (`name.field`, `name?.field`). */
function reads(code: string, name: string): Set<string> {
  return new Set([...code.matchAll(new RegExp(`\\b${name}\\??\\.(\\w+)`, "g"))].map((match) => match[1]));
}

function assertSent(readFields: Set<string>, sent: Set<string>, what: string): void {
  const unsent = [...readFields].filter((field) => !sent.has(field));
  assert.deepEqual(unsent, [], `${what} reads ${unsent.join(", ")}, which the server does not send`);
}

const SERVE = read("crates/spawn-cli/src/serve.rs");

test("Home reads of /api/fleet only what serve.rs fleet() sends, and no nodes", () => {
  const sent = jsonKeys(body(SERVE, "fn fleet() -> Result<Value, String> {"));
  assert.deepEqual([...sent].sort(), ["agents", "generated_at_ms", "health"]);
  const normalize = body(read("web/src/fleet.ts"), "export function normalizeFleet(value: unknown): Fleet {");
  assertSent(reads(normalize, "raw"), sent, "normalizeFleet");
  assert.doesNotMatch(normalize, /\.nodes\b/, "the fleet board is read for no nodes");
  assert.doesNotMatch(body(read("web/src/fleet.ts"), "export interface Fleet {"), /\bnodes\b/, "a fleet has no nodes");
  // The Overview takes its nodes from `/api/nodes`, not from the fleet board.
  const view = read("web/src/components/fleet/FleetView.tsx");
  assert.match(view, /usePoll\("nodes", fetchNodes, /);
  assert.doesNotMatch(view, /data\??\.nodes/);
});

test("Home reads of /api/nodes only what serve.rs nodes() sends", () => {
  const sent = jsonKeys(body(SERVE, "fn nodes() -> Result<Value, String> {"));
  assert.deepEqual([...sent], ["nodes"]);
  const nodes = read("web/src/nodes.ts");
  assert.match(nodes, /readApi\("\/api\/nodes", signal, normalizeNodes\)/);
  assertSent(reads(body(nodes, "export function normalizeNodes(raw: unknown): NodeRow[] {"), "object\\(raw\\)"), sent, "normalizeNodes");
});

test("Home reads of /api/actions only what serve/actions sends", () => {
  const fold = read("crates/spawn-cli/src/serve/actions/fold.rs");
  const root = read("crates/spawn-cli/src/serve/actions.rs");
  const needSent = jsonKeys(body(fold, "pub(super) fn need_json(need: &Need) -> Value {"));
  needSent.add("behind"); // added to each need by `answer`
  assert.match(fold, /value\["behind"\] = json!\(behind\)/);
  const answer = body(fold, "pub(super) fn answer(all: &[Need], approvals: &[Approval]) -> Value {");
  const answerSent = jsonKeys(answer);
  for (const [, key] of root.matchAll(/answer\["(\w+)"\] = /g)) answerSent.add(key);
  const actions = read("web/src/actions.ts");
  assertSent(reads(body(actions, "function need(raw: unknown): ActionNeed | null {"), "value"), needSent, "actions.ts need");
  const normalize = body(actions, "export function normalizeActions(raw: unknown): Actions {");
  assertSent(reads(normalize, "value"), answerSent, "normalizeActions");
  assertSent(reads(normalize, "counts"), answerSent, "normalizeActions' counts");
});
