// Which boards a live frame reads again (stream.ts `topicsOf`), checked
// against the code rather than against stream.ts's own tables:
// - the frame kinds are the server's: every name the log writes and every
//   control record type, as spawn-core lists them (crates/spawn-core), and
//   Spawn's own frames (`ready`, `resync`, `restart`, `cost`);
// - the live polls are found in the source: every `usePoll(..., { live:
//   [...] })`, the `/api/*` its loader reads (following fetchers, `*Url`
//   builders and ALL_CAPS URL constants such as homeApi.ts `HOME_URL`), and
//   what each endpoint reads is written here from its server reader
//   (crates/spawn-cli/src/serve.rs and serve/*.rs); the engine output a
//   delivered task's activity reads is the SQL's own list
//   (crates/spawn-postgres/src/activity.rs `TASK_ACTIVITY`);
// - every frame kind is specified here by the data it changes (`SPEC` /
//   `DOMAIN_BOARDS`), and its exact boards follow from the reads.
//
// Main's server-driven Home (#397) replaced the old separate `/api/approvals`
// and `/api/alerts` polls with one aggregate `GET /api/home` poll whose live
// list carries the `approvals` and `alerts` topics (plus fleet/attention/
// missions/nodes). The graph test pins that exact nine-poll graph; the
// coverage test then checks, per poll, that every domain its endpoint reads
// is routed by `topicsOf` to at least one topic that poll subscribes to.
// A board that shows a frame's data and is not read again fails here, a
// name or record type the server gains fails until it is specified and
// mapped, and so does a live poll the graph does not pin.

import assert from "node:assert/strict";
import { readFileSync, readdirSync, statSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import type { LiveDomain, LiveSignal, LiveTopic } from "../src/stream.ts";
import {
  ALL_TOPICS,
  CONTROL_RECORD_TYPES,
  EVENT_NAMES,
  frameSignal,
  topicsOf,
} from "../src/stream.ts";

const REPO = fileURLToPath(new URL("../../", import.meta.url)).replace(/\/$/, "");
const rust = (path: string) => readFileSync(join(REPO, path), "utf8");

/** The quoted strings of the source text between `from` and `to`. */
function quoted(text: string, from: string, to: string, pattern = /"([^"]+)"/g): string[] {
  const start = text.indexOf(from);
  assert.ok(start >= 0, `no ${from}`);
  const end = text.indexOf(to, start + from.length);
  assert.ok(end >= 0, `no ${to} after ${from}`);
  return [...text.slice(start, end).matchAll(pattern)].map((match) => match[1]);
}

/** spawn-core's `ACTIVE_EVENT_NAMES`: every name the log writes. */
const RUST_EVENT_NAMES = quoted(
  rust("crates/spawn-core/src/event.rs"),
  "pub const ACTIVE_EVENT_NAMES: &[&str] = &[",
  "];",
);

/** spawn-core's `ControlRecordKind::as_str`: every control record type. */
const RUST_CONTROL_TYPES = quoted(
  rust("crates/spawn-core/src/control/kind.rs"),
  "pub const fn as_str(self) -> &'static str {",
  "\n    }\n",
  /=> "([^"]+)"/g,
);

/** The engine output a delivered task's activity reads (`TASK_ACTIVITY`). */
const TASK_ACTIVITY_NAMES = quoted(
  rust("crates/spawn-postgres/src/activity.rs"),
  "unnest(array[",
  "])",
  /'([^']+)'/g,
);

/** What each LIVE poll's endpoint's server reader reads, by domain
 * (stream.ts `LiveDomain`), with the reads that make it so. These are the
 * nine endpoints the scanned live polls resolve to (see `LIVE_POLLS`). */
const ENDPOINT_READS: Record<string, { reader: string; reads: readonly LiveDomain[] }> = {
  "/api/overview": {
    reader:
      "overview(): store.states() (each session's judgement and newest event: any event of the " +
      "session, its engine's output and its commands too), objective_missions -> rsi_summary (work)",
    reads: ["session", "engine_output", "command", "work"],
  },
  "/api/home": {
    reader:
      "home::home() is main #397's one server-driven read model for Home and the sidebar badge: " +
      "compute() joins fleet_board/fleet_health (sessions, spawn_commands, tasks, tool and " +
      "judgement events), label_context (work), attention::attention (dispatch/stall facts, " +
      "alerts, host_disk escalations), missions(summary=1) (work plus each task tier's grading " +
      "presets), alerts(active=1), approvals::approvals (session panes/judgements, the mission " +
      "board tiers, resolver commands), nodes()/merged_nodes (node heartbeats) and disk/memory " +
      "(host)",
    reads: ["session", "engine_output", "command", "work", "grading", "alert", "host", "node"],
  },
  "/api/fleet": {
    reader:
      "fleet(): fleet_health (tool events, judgements, interventions, mission_missions), " +
      "fleet_board (sessions, spawn_commands, tasks), label_facts (work), host_disk + storage (host), " +
      "newest_backups (backup); no nodes",
    reads: ["session", "engine_output", "command", "work", "host", "backup"],
  },
  "/api/attention": {
    reader:
      "attention::attention(): dispatch_facts (sessions, executions, commands), stall_facts (tasks, " +
      "alerts, commands), record_items (gate/objective/hold records, alert_rows), host_disk " +
      "escalations, source_holds, labels",
    reads: ["session", "engine_output", "command", "work", "alert", "host"],
  },
  "/api/missions": {
    reader:
      "missions(): mission_board (tasks, residents, holds; each task's tier: grading_presets), " +
      "last_gates, task_activity (TASK_ACTIVITY: a delivered task's engine output); " +
      "?summary=1 is the same board without the heavy per-task detail",
    reads: ["engine_output", "work", "grading"],
  },
  "/api/objectives": { reader: "rsi_overview(): objective_missions", reads: ["work"] },
  "/api/features": {
    reader:
      "feature_map: docs/feature-map/registry.json landings with coverage snapshots and the " +
      "mission/objective/source/integrator/follow-up facts the map's states are derived from",
    reads: ["work"],
  },
  "/api/hardware": {
    reader:
      "hardware::hardware_answer(): nodes, nodes_v, node_heartbeat_history, token_trend " +
      "(spawn_cost_messages: the cost record)",
    reads: ["node", "cost"],
  },
  "/api/core-lines": {
    reader:
      "core_lines(): newest_backups and drills (drill_of_type: backup.verified, backup.drilled.*), " +
      "host_core_lines (trends) and the storage readings (host), first_deploy_finished_ms (deploy), " +
      "the needs' judgements (alerts); its performance, cost and intervention figures are kept a " +
      "minute (core_lines.rs), as its own poll is",
    reads: ["host", "backup", "deploy", "alert"],
  },
};

/** Independent spec: the topics that must refetch when a frame changes `D`.
 * Authored from the endpoint-reader evidence above (the same evidence the
 * poll-coverage test checks against the scanned polls), NOT copied from
 * stream.ts's BOARD_READS; the exhaustive frame tests pin `topicsOf` to
 * exactly this table. Order follows ALL_TOPICS so a direct deepEqual is
 * meaningful. */
const DOMAIN_BOARDS: Record<LiveDomain, readonly LiveTopic[]> = {
  session: ["fleet", "overview", "attention", "approvals"],
  engine_output: ["fleet", "overview", "attention", "missions", "approvals"],
  command: ["fleet", "overview", "attention", "approvals"],
  work: ["fleet", "overview", "attention", "missions", "approvals"],
  grading: ["missions", "approvals"],
  alert: ["attention", "alerts", "core_lines"],
  node: ["nodes"],
  host: ["fleet", "attention", "core_lines"],
  backup: ["fleet", "core_lines"],
  deploy: ["core_lines"],
  cost: ["nodes"],
};

/** What every frame kind changes, by the store data it writes: each event
 * name by its family (`tool` of `tool.started`), each control record type
 * by its family. A name or type of a family not here fails the
 * exhaustiveness tests below. */
const EVENT_FAMILIES: Record<string, LiveDomain | "by_record"> = {
  session: "session",
  message: "session",
  execution: "session",
  artifact: "session",
  merge: "session",
  archive: "session",
  screen: "session",
  observation: "session",
  agent: "session",
  tool: "engine_output",
  turn: "engine_output",
  model: "engine_output",
  job: "engine_output",
  command: "command",
  node: "node",
  grading: "grading",
  control: "by_record",
};

const RECORD_FAMILIES: Record<string, LiveDomain> = {
  mission: "work",
  task: "work",
  decision: "work",
  resident: "work",
  objective: "work",
  source: "work",
  integrator: "work",
  legacy: "work",
  follow_up: "work",
  execution: "session",
  host: "host",
  alert: "alert",
  deploy: "deploy",
  backup: "backup",
};

const family = (name: string) => name.slice(0, name.indexOf("."));

const SRC = fileURLToPath(new URL("../src/", import.meta.url));

function sources(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) return sources(path);
    return /\.tsx?$/.test(name) ? [path] : [];
  });
}

const stripComments = (text: string) => text.replace(/\/\*[\s\S]*?\*\//g, "").replace(/(^|[^:])\/\/.*$/gm, "$1");
const FILES = sources(SRC).map((path) => ({ path, text: stripComments(readFileSync(path, "utf8")) }));

/** The text from `open` (an opening bracket) to its matching close. */
function balanced(text: string, open: number): string {
  const pairs: Record<string, string> = { "(": ")", "{": "}", "[": "]" };
  const stack: string[] = [];
  for (let i = open; i < text.length; i += 1) {
    const ch = text[i];
    if (ch in pairs) stack.push(pairs[ch]);
    else if (ch === stack[stack.length - 1]) {
      stack.pop();
      if (stack.length === 0) return text.slice(open, i + 1);
    }
  }
  throw new Error(`unbalanced from ${open}`);
}

/** Every definition of `name` in the sources: a function's body, or a
 * `const`'s initializer. */
function definitions(name: string): string[] {
  const found: string[] = [];
  for (const { text } of FILES) {
    for (const match of text.matchAll(new RegExp(`function\\s+${name}\\b[^{]*`, "g"))) {
      found.push(balanced(text, match.index + match[0].length));
    }
    for (const match of text.matchAll(new RegExp(`const\\s+${name}\\s*=([^;]*);`, "g"))) found.push(match[1]);
  }
  return found;
}

/** The endpoints a loader expression reads: its `/api/*` literals, and
 * those of the fetchers, URL builders and ALL_CAPS URL constants it names
 * (e.g. `fetchHome` -> `HOME_URL = "/api/home"`). */
function endpoints(expression: string, depth = 0): Set<string> {
  const found = new Set<string>();
  for (const match of expression.matchAll(/["'`](\/api\/[a-z-]+(?:\/[a-z-]+)*)/g)) found.add(match[1]);
  if (depth >= 3) return found;
  for (const [name] of expression.matchAll(
    /\b(?:fetch[A-Za-z]*|[a-z][A-Za-z]*Url|[A-Z][A-Z0-9_]{2,})\b/g,
  )) {
    for (const body of definitions(name)) for (const endpoint of endpoints(body, depth + 1)) found.add(endpoint);
  }
  return found;
}

/** The top-level arguments of a call's text (including its outer parens),
 * split on depth-zero commas while honoring string/template literals. */
function callArgs(call: string): string[] {
  const inner = call.slice(1, -1);
  const args: string[] = [];
  let depth = 0;
  let quote: string | null = null;
  let start = 0;
  for (let i = 0; i < inner.length; i += 1) {
    const ch = inner[i];
    if (quote !== null) {
      if (ch === "\\") {
        i += 1;
        continue;
      }
      if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === "`") {
      quote = ch;
    } else if ("([{".includes(ch)) {
      depth += 1;
    } else if (")]}".includes(ch)) {
      depth -= 1;
    } else if (ch === "," && depth === 0) {
      args.push(inner.slice(start, i));
      start = i + 1;
    }
  }
  args.push(inner.slice(start));
  return args.map((arg) => arg.trim());
}

const normalizeSource = (text: string) => text.replace(/\s+/g, " ").trim();

interface LivePoll {
  file: string;
  key: string;
  loader: string;
  topics: LiveTopic[];
  endpoints: string[];
}

/** Every `usePoll(..., { live: [...] })` call in src, with the endpoints
 * its loader reads. This is the scanner half of the contract. */
function scanLivePolls(): LivePoll[] {
  const polls: LivePoll[] = [];
  for (const { path, text } of FILES) {
    for (const match of text.matchAll(/\busePoll\s*(?:<[^>(]*>)?\s*\(/g)) {
      const call = balanced(text, match.index + match[0].length - 1);
      const live = /\blive:\s*\[([^\]]*)\]/.exec(call);
      if (!live) continue;
      const args = callArgs(call);
      const read = endpoints(args[1] ?? "");
      assert.ok(read.size > 0, `a live poll whose endpoint is not found: ${call.slice(0, 160)}`);
      const topics = [...live[1].matchAll(/"([a-z_]+)"/g)].map((m) => m[1] as LiveTopic);
      assert.ok(topics.length > 0, `a live poll with no topics: ${call.slice(0, 160)}`);
      polls.push({
        file: path.slice(REPO.length + 1),
        key: normalizeSource(args[0] ?? ""),
        loader: normalizeSource(args[1] ?? ""),
        topics,
        endpoints: [...read].sort(),
      });
    }
  }
  return polls.sort((a, b) =>
    a.file === b.file ? a.key.localeCompare(b.key) : a.file.localeCompare(b.file),
  );
}

const LIVE_POLLS = scanLivePolls();

/** The exact nine-poll graph the current main tree ships (ADR-003 Finding 3
 * alignment + main #397 Home aggregate + #451/#453 non-live polls are
 * deliberately NOT here: `/api/agents` and `/api/scorecard*` polls carry
 * no `live` array and are pinned by their own view tests). */
const EXPECTED_LIVE_POLLS: readonly LivePoll[] = [
  {
    file: "web/src/App.tsx",
    key: '"attention"',
    loader: "fetchAttention",
    topics: ["attention"],
    endpoints: ["/api/attention"],
  },
  {
    file: "web/src/App.tsx",
    key: '"fleet"',
    loader: "fetchFleet",
    topics: ["fleet"],
    endpoints: ["/api/fleet"],
  },
  {
    file: "web/src/App.tsx",
    key: '"home"',
    loader: "fetchHome",
    topics: ["fleet", "attention", "missions", "nodes", "approvals", "alerts"],
    endpoints: ["/api/home"],
  },
  {
    file: "web/src/App.tsx",
    key: '"overview"',
    loader: "fetchOverview",
    topics: ["overview"],
    endpoints: ["/api/overview"],
  },
  {
    file: "web/src/App.tsx",
    key: "missionsKey",
    loader: "fetchMissionsForView",
    topics: ["missions"],
    endpoints: ["/api/missions"],
  },
  {
    file: "web/src/components/features/FeatureMapView.tsx",
    key: '"features"',
    loader: "fetchFeatureMap",
    topics: ["missions"],
    endpoints: ["/api/features"],
  },
  {
    file: "web/src/components/hardware/HardwareView.tsx",
    key: '`hardware:${windowSpan}:${selectedNode ?? "all"}`',
    loader:
      "(signal) => readApi(hardwareUrl(windowSpan, selectedNode), signal, normalizeHardware)",
    topics: ["nodes"],
    endpoints: ["/api/hardware"],
  },
  {
    file: "web/src/components/missions/MissionsView.tsx",
    key: '"objectives"',
    loader: "fetchDashboard",
    topics: ["missions"],
    endpoints: ["/api/objectives"],
  },
  {
    file: "web/src/components/scorecard/CoreLines.tsx",
    key: '"core-lines"',
    loader: "fetchCoreLines",
    topics: ["core_lines"],
    endpoints: ["/api/core-lines"],
  },
];

/** An event frame as `/api/stream` sends it: the `/api/events` row. */
function framed(name: string, detail: unknown, id = 91): LiveSignal {
  const { signal } = frameSignal(
    {
      event: name,
      id: String(id),
      retry: null,
      data: JSON.stringify({
        id,
        agent_id: "agent_worker_w1_7",
        session_id: "session_worker_w1_7",
        execution_id: "exec_cmd_12",
        source: "claude",
        event_name: name,
        detail,
        recorded_at_ms: 1_700_000_000_000,
      }),
    },
    id - 1,
  );
  assert.ok(signal && signal.kind === "event", name);
  return signal;
}

/** A `control.recorded` frame: its `detail.record` the control record. */
const recorded = (type: string | null, fields: Record<string, unknown> = {}) =>
  framed("control.recorded", type === null ? {} : { record: { type, ...fields } });

/** A concrete frame that changes `domain`, for the per-poll coverage check. */
function signalForDomain(domain: LiveDomain): LiveSignal {
  switch (domain) {
    case "session":
      return framed("session.native_started", {});
    case "engine_output":
      return framed("tool.started", { tool_name: "Bash" });
    case "command":
      return framed("command.accepted", { command_id: 3 });
    case "work":
      return recorded("mission.added");
    case "grading":
      return framed("grading.recorded", { record: { type: "preset.regraded" } });
    case "alert":
      return recorded("alert.fired");
    case "node":
      return framed("node.recorded", { record: { type: "node.heartbeat" } });
    case "host":
      return recorded("host.disk");
    case "backup":
      return recorded("backup.verified");
    case "deploy":
      return recorded("deploy.finished");
    case "cost": {
      const { signal } = frameSignal({ event: "cost", id: "91", retry: null, data: "{}" }, 91);
      assert.ok(signal && signal.kind === "cost");
      return signal;
    }
  }
}

const sorted = (topics: readonly LiveTopic[]) => [...topics].sort();

test("the scanner pins the exact nine live-poll graph of the current tree", () => {
  assert.equal(LIVE_POLLS.length, EXPECTED_LIVE_POLLS.length, "every live poll is pinned");
  assert.deepEqual(LIVE_POLLS, EXPECTED_LIVE_POLLS);
});

test("the live polls' endpoints are exactly the described readers and every topic is subscribed", () => {
  const endpoints = new Set(LIVE_POLLS.flatMap((poll) => poll.endpoints));
  assert.deepEqual([...endpoints].sort(), Object.keys(ENDPOINT_READS).sort());
  for (const endpoint of endpoints) assert.ok(ENDPOINT_READS[endpoint], `${endpoint} has a reader spec`);
  const subscribedTopics = new Set(LIVE_POLLS.flatMap((poll) => poll.topics));
  assert.deepEqual([...subscribedTopics].sort(), [...ALL_TOPICS].sort());
});

test("per poll: every domain its endpoint reads is routed to a topic that poll subscribes to", () => {
  for (const poll of LIVE_POLLS) {
    for (const endpoint of poll.endpoints) {
      for (const domain of ENDPOINT_READS[endpoint].reads) {
        const routed = topicsOf(signalForDomain(domain));
        const covered = routed.some((topic) => poll.topics.includes(topic));
        assert.ok(
          covered,
          `${poll.file} poll "${poll.key}" reads ${endpoint} (domain ${domain}), but a ${domain} ` +
            `frame routes to [${routed.join(", ")}] and the poll subscribes only to ` +
            `[${poll.topics.join(", ")}]`,
        );
      }
    }
  }
});

test("the page knows every name the log writes and every control record type, as spawn-core lists them", () => {
  assert.ok(RUST_EVENT_NAMES.length >= 35 && RUST_CONTROL_TYPES.length >= 74, "read from the Rust source");
  assert.deepEqual([...EVENT_NAMES].sort(), [...RUST_EVENT_NAMES].sort());
  assert.deepEqual([...CONTROL_RECORD_TYPES].sort(), [...RUST_CONTROL_TYPES].sort());
});

test("every event name reads again exactly the boards that show what it changes", () => {
  for (const name of EVENT_NAMES) {
    const spec = EVENT_FAMILIES[family(name)];
    assert.ok(spec !== undefined, `${name}: say what its family changes (EVENT_FAMILIES)`);
    if (spec === "by_record") continue;
    assert.deepEqual(sorted(topicsOf(framed(name, {}))), sorted(DOMAIN_BOARDS[spec]), name);
  }
});

test("every control record type reads again exactly the boards that show what it changes", () => {
  for (const type of CONTROL_RECORD_TYPES) {
    const spec = RECORD_FAMILIES[family(type)];
    assert.ok(spec !== undefined, `${type}: say what its family changes (RECORD_FAMILIES)`);
    assert.deepEqual(sorted(topicsOf(recorded(type))), sorted(DOMAIN_BOARDS[spec]), type);
  }
});

test("a delivered task's activity: every engine output its SQL reads reads the missions board again", () => {
  assert.deepEqual(
    [...TASK_ACTIVITY_NAMES].sort(),
    ["job.ended", "job.started", "model.usage", "tool.completed", "tool.failed", "tool.started", "turn.failed", "turn.stopped"],
  );
  for (const name of TASK_ACTIVITY_NAMES) {
    const topics = topicsOf(framed(name, {}));
    assert.ok(topics.includes("missions"), `${name} leaves a delivered task's activity stale`);
  }
  // As the review's probe saw it: a worker's `tool.started` moves its task's
  // tool count from 0 to 1.
  const toolCall = framed("tool.started", { tool_name: "Bash", tool_use_id: "toolu_1", summary: "cargo test" });
  assert.deepEqual(sorted(topicsOf(toolCall)), sorted(["fleet", "overview", "attention", "approvals", "missions"]));
  // The engine's input is no activity (TASK_ACTIVITY leaves it out).
  assert.ok(!topicsOf(framed("message.received", null)).includes("missions"));
});

test("a grading record reads again the boards that show a task's tier", () => {
  // `preset.regraded` moved a task's tier from top-decision to mainline in
  // the review's probe: the missions board and the approvals' mission board.
  for (const type of ["preset.regraded", "preset.state_changed", "preset.registered"]) {
    const regraded = framed("grading.recorded", { record: { type, preset_id: "neon" } });
    assert.deepEqual(sorted(topicsOf(regraded)), sorted(["missions", "approvals"]), type);
  }
});

test("the cost frame after a fold reads Hardware again, and moves no cursor", () => {
  // The server's frame has no `id:` line; the parser hands on the last id.
  const { signal, cursor } = frameSignal({ event: "cost", id: "91", retry: null, data: "{}" }, 91);
  assert.deepEqual(signal, { kind: "cost" });
  assert.equal(cursor, 91);
  assert.ok(signal);
  assert.deepEqual(topicsOf(signal), ["nodes"]);
  assert.deepEqual(DOMAIN_BOARDS.cost, ["nodes"]);
  // The Hardware poll is the one whose `/api/hardware` reader reads the cost
  // record (ENDPOINT_READS), and it subscribes to `nodes`.
  const hardwarePoll = LIVE_POLLS.find((poll) => poll.endpoints.includes("/api/hardware"));
  assert.ok(hardwarePoll?.topics.includes("nodes"));
  // The `model.usage` frame itself may arrive before the fold: the missions
  // board's activity reads it, Hardware's tokens do not (the record does).
  assert.ok(!topicsOf(framed("model.usage", { message_id: "msg_1" })).includes("nodes"));
});

test("a restore drill's verdict and a backup read Core Lines again, and the fleet's backups too", () => {
  for (const type of [
    "backup.verified",
    "backup.drilled.missions",
    "backup.drilled.transcripts",
    "backup.drilled.controllers",
    "backup.drilled.sync",
  ]) {
    const drill = recorded(type, { ok: false, reason: "pg_restore exited 1" });
    assert.deepEqual(sorted(topicsOf(drill)), sorted(["core_lines", "fleet"]), type);
  }
  assert.ok(topicsOf(recorded("backup.dumped")).includes("core_lines"));
  assert.ok(topicsOf(recorded("host.core_lines")).includes("core_lines"));
  assert.ok(topicsOf(recorded("alert.fired", { kind: "drill_failed" })).includes("alerts"));
});

test("node, alert, command and host frames read again exactly their boards", () => {
  assert.deepEqual(topicsOf(framed("node.recorded", { record: { type: "node.heartbeat" } })), ["nodes"]);
  assert.deepEqual(
    sorted(topicsOf(recorded("alert.fired"))),
    sorted(["attention", "alerts", "core_lines"]),
  );
  assert.deepEqual(
    sorted(topicsOf(framed("command.accepted", { command_id: 3 }))),
    sorted(["fleet", "overview", "attention", "approvals"]),
  );
  assert.deepEqual(sorted(topicsOf(recorded("host.disk"))), sorted(["fleet", "attention", "core_lines"]));
  assert.deepEqual(sorted(topicsOf(recorded("deploy.finished"))), ["core_lines"]);
});

test("Spawn's own frames: a catch-up or a resync reads every board; a ready with no replay reads nodes only; a restart none", () => {
  const own = (event: string, data: unknown, cursor: number | null = 90) =>
    frameSignal({ event, id: cursor === null ? null : String(cursor), retry: null, data: JSON.stringify(data) }, cursor);
  // A returning browser with replayed === 0 missed no log events, but cost
  // folds are non-log `cost` frames outside the replay window: force the
  // Hardware board once (ADR-003 Finding 3).
  const readyEmpty = own("ready", { latest_event_id: 90, replayed: 0 }).signal;
  assert.ok(readyEmpty);
  assert.deepEqual(topicsOf(readyEmpty), ["nodes"]);
  const caughtUp = own("ready", { latest_event_id: 95, replayed: 5 }).signal;
  assert.ok(caughtUp);
  assert.deepEqual(topicsOf(caughtUp), ALL_TOPICS);
  const resync = own("resync", { reason: "behind", latest_event_id: 900, after_event_id: 90 }).signal;
  assert.ok(resync);
  assert.deepEqual(topicsOf(resync), ALL_TOPICS);
  // A restart ends the stream; the reconnect's catch-up reads what changed.
  assert.equal(own("restart", { after_event_id: 90 }).signal, null);
});

test("a name, or a record type, the page does not know reads every board again", () => {
  assert.deepEqual(topicsOf(framed("something.new", {})), ALL_TOPICS);
  for (const type of ["something.new", "backup.pruned", null]) {
    assert.deepEqual(topicsOf(recorded(type)), ALL_TOPICS, String(type));
  }
});
