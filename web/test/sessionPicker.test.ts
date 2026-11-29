import assert from "node:assert/strict";
import { test } from "node:test";

import type { OverviewSession } from "../src/api.ts";
import { filterSessions, pickerEntries, sessionMatches } from "../src/sessionPicker.ts";

function session(session_id: string, agent_id: string, recorded_at_ms: number): OverviewSession {
  return { session_id, agent_id, state: "working", session_seq: 1, recorded_at_ms, observation: null };
}

const SESSIONS = [
  session("sess_a1", "agent_supervisor", 1_000),
  session("sess_b2", "agent_worker_7", 3_000),
  session("sess_c3", "", 2_000),
];
const NAMES = new Map([["sess_a1", "Supervisor"], ["sess_b2", "Worker T247"]]);

test("the picker names every session as the page does, newest first", () => {
  const entries = pickerEntries(SESSIONS, (id) => NAMES.get(id));
  assert.deepEqual(
    entries.map((entry) => [entry.session.session_id, entry.name]),
    [
      ["sess_b2", "Worker T247"],
      ["sess_c3", "sess_c3"],
      ["sess_a1", "Supervisor"],
    ],
  );
});

test("the search matches name, agent id and session id, every word, case folded", () => {
  const entries = pickerEntries(SESSIONS, (id) => NAMES.get(id));
  const ids = (query: string) => filterSessions(entries, query).shown.map((entry) => entry.session.session_id);
  assert.deepEqual(ids(""), ["sess_b2", "sess_c3", "sess_a1"]);
  assert.deepEqual(ids("worker"), ["sess_b2"]);
  assert.deepEqual(ids("SUPERVISOR"), ["sess_a1"]);
  assert.deepEqual(ids("c3"), ["sess_c3"]);
  assert.deepEqual(ids("agent 7"), ["sess_b2"]);
  assert.deepEqual(ids("t247 sess_b"), ["sess_b2"]);
  assert.deepEqual(ids("nobody"), []);
  assert.equal(sessionMatches(entries[0], "   "), true);
});

test("a long list is cut at the limit and says how many matched", () => {
  const many = Array.from({ length: 120 }, (_, index) => session(`s${index}`, `agent_${index}`, index));
  const entries = pickerEntries(many, () => null);
  const { shown, total } = filterSessions(entries, "agent", 80);
  assert.equal(shown.length, 80);
  assert.equal(total, 120);
  assert.equal(shown[0].session.session_id, "s119");
});
