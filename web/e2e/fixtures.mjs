// The answers of the fixture server (fixture-server.mjs), one set per
// scenario, shaped as `spawn serve` answers them (crates/spawn-cli/src/
// serve*, the wire documented in each web/src read model):
//
// - `remote-operator`: the cloud control plane. The supervisor waits on its
//   owner (an `attention` approval whose label is the judge's raw
//   `WAITING_FOR_USER_INPUT`, no options); every pane is on another host
//   (`live: false`), the supervisor's with the screen its judgement kept,
//   the worker's with none; `n252` reports real memory, `n199` is warming
//   up with no CPU or memory sample yet; a deep feature map with
//   cross-cutting relations, and a mission blocker that can be cleared.
// - `remote-readonly`: the same plane read by a viewer token: every probe
//   is refused (403) with the server's reason.
// - `local-operator`: the owner's own host: panes are live, and a worker
//   shows a permission prompt with `Allow once` / `Deny`.
//
// `GET /api/home` and `/api/fleet`'s `nodes` are not written by hand: they
// are what crates/spawn-cli/src/serve/home.rs's `build()` and serve.rs's
// `merge_nodes_with_v1()` answered over this file's own reads (agents,
// attention, missions, alerts, approvals) with n252 and n199 enrolled
// (`home-answers.json`; `n199Lost` is the same plane with n199 silent for an
// hour), their times moved to now on every read.
//
// Nothing here is a secret: ids, hosts and texts are made up.

import { readFileSync } from "node:fs";

export const SCENARIOS = [
  "remote-operator",
  "remote-readonly",
  "local-operator",
  "observe-452",
  "observe-ext-403",
  "observe-switch-452",
];

/** J-UI-09 Track 2B addresses: the Spawn-managed observe terminal whose
 * scripted RFC6455 stream lives in fixture-server.mjs, and an external
 * terminal whose attach ticket is refused 403. */
export const OBSERVE_ADDRESS = "observe-452";
export const OBSERVE_EXT_ADDRESS = "observe-ext-403";
export const OBSERVE_UNDERLAY_MARKER = "SNAPSHOT-UNDERLAY-452";
/** J-UI-09c switch-scope scenario: the two-agent roster lists the 403
 * external A first and the live Spawn-managed B second. A carries its own
 * distinct underlay marker so a scope switch is provable from the DOM. */
export const OBSERVE_SWITCH_SCENARIO = "observe-switch-452";
export const OBSERVE_EXT_UNDERLAY_MARKER = "SNAPSHOT-EXT-403-UNDERLAY";

const MIN = 60_000;
const HOUR = 60 * MIN;
const GIB = 1024 ** 3;

export const SUPERVISOR = "session_supervisor";
export const WORKER = "session_worker_n252";
export const PROMPTED = "session_worker_local";

/** The server's 403 for a viewer token (serve/auth_token.rs). */
export const READONLY_ERROR = "read-only viewer token cannot mutate state";

/** The server's answers (see the header), read once. */
const HOME = JSON.parse(readFileSync(new URL("./home-answers.json", import.meta.url), "utf8"));

/** `value` with every time (a `*_ms` field holding an epoch) moved by
 * `now - HOME.generated_at_ms`; a duration (`stale_after_ms`) stays. */
function rebased(value, now) {
  const shift = now - HOME.generated_at_ms;
  const walk = (node, key) => {
    if (Array.isArray(node)) return node.map((entry) => walk(entry, null));
    if (node !== null && typeof node === "object") {
      return Object.fromEntries(Object.entries(node).map(([name, entry]) => [name, walk(entry, name)]));
    }
    return typeof node === "number" && key?.endsWith("_ms") && node > 1e12 ? node + shift : node;
  };
  return walk(value, null);
}

/** Which of the server's answers a scenario reads. */
function homeVariant(scenario, state) {
  return scenario !== "local-operator" && state?.n199Lost ? `${scenario}-n199-lost` : scenario;
}

/** `GET /api/home`, as the server built it over this scenario. */
function home(now, scenario, state) {
  return rebased(HOME.answers[homeVariant(scenario, state)], now);
}

function judgement(now, { state, reason, screen = null, needsHuman = null, attention = false, attentionReason = null }) {
  return {
    state,
    confidence: 0.86,
    judge: "jev",
    reason,
    based_on_seq: 412,
    ambiguity: "turn_stopped_idle",
    rules_state: state,
    probabilities: { WORKING: 0.04, WAITING: 0.86, BLOCKED: 0.06, COMPLETED: 0.02, UNKNOWN: 0.02 },
    needs_human: needsHuman,
    stuck: 0.08,
    latency_ms: 840,
    attention,
    attention_reason: attentionReason,
    evidence: { screen_tail: screen, task: "Land the web UI blueprint", turn_ended: true },
    fingerprint: "3f2c9a1e",
  };
}

const SUPERVISOR_SCREEN = [
  "● The blueprint and the journey suite are ready on feat/web-ui-blueprint.",
  "",
  "  PR #378 merged at 10:42; CI is green on the rebase.",
  "",
  "HUMAN: Open the PR against main now, or wait for the Singapore deploy?",
  "",
  "> ",
].join("\n");

function agents(now, scenario) {
  const local = scenario === "local-operator";
  const supervisor = {
    session_id: SUPERVISOR,
    agent_id: "agent_supervisor",
    role: "supervisor",
    engine: "claude",
    live: true,
    watched: true,
    execution_id: "exec_supervisor_7",
    started_at_ms: now - 5 * HOUR,
    ended_at_ms: null,
    state: "WAITING",
    state_since_ms: now - 4 * MIN,
    judged_at_ms: now - 40_000,
    task: null,
    label: "Supervisor · mission #4 · waits for its owner's answer",
    task_title: null,
    mission_name: "Spawn self-iteration",
    activity: {
      current_tool: null,
      current_tool_summary: null,
      jobs: [],
      last_event_name: "turn.stopped",
      last_event_at_ms: now - 4 * MIN,
      turn_open: false,
      turn_at_ms: now - 4 * MIN,
      event_count: 1_284,
      tool_calls: 311,
      executions: 3,
    },
    judgement: judgement(now, {
      state: "WAITING",
      reason: "WAITING_FOR_USER_INPUT",
      screen: SUPERVISOR_SCREEN,
      needsHuman: 0.82,
      attention: true,
      attentionReason: "It asks its owner whether to open the PR now",
    }),
    status: { kind: "needs_owner", since_ms: now - 4 * MIN, ask: { what: "question", text: null } },
    delivered_task: null,
  };
  const worker = {
    session_id: WORKER,
    agent_id: "agent_worker_7",
    role: "worker",
    engine: "codex",
    live: true,
    watched: true,
    execution_id: "exec_worker_7_2",
    started_at_ms: now - 2 * HOUR,
    ended_at_ms: null,
    state: "WORKING",
    state_since_ms: now - 22 * MIN,
    judged_at_ms: now - 25_000,
    task: "task 812",
    label: "Worker on n252 · task #812 · Hardware sampler keeps memory exact",
    task_title: "Hardware sampler keeps memory exact",
    mission_name: "Spawn self-iteration",
    activity: {
      current_tool: "Bash",
      current_tool_summary: "cargo test -p spawn-cli hardware",
      jobs: [],
      last_event_name: "tool.started",
      last_event_at_ms: now - 30_000,
      turn_open: true,
      turn_at_ms: now - 22 * MIN,
      event_count: 402,
      tool_calls: 96,
      executions: 2,
    },
    judgement: judgement(now, { state: "WORKING", reason: "TOOL_RUNNING" }),
    status: { kind: "working", since_ms: now - 22 * MIN },
    delivered_task: { id: 812, may_reassign: true },
  };
  const list = [supervisor, worker];
  if (local) {
    list.push({
      ...worker,
      session_id: PROMPTED,
      agent_id: "agent_worker_9",
      execution_id: "exec_worker_9_1",
      label: "Worker on mac24 · task #815 · asks to run a command",
      task: "task 815",
      task_title: "Rebuild the web bundle",
      state: "WAITING",
      activity: { ...worker.activity, current_tool: "Bash", current_tool_summary: "pnpm --dir web run build" },
      judgement: judgement(now, { state: "WAITING", reason: "WAITING_FOR_USER_PERMISSION", needsHuman: 0.9 }),
      status: { kind: "needs_owner", since_ms: now - 2 * MIN, ask: { what: "permission" } },
      delivered_task: { id: 815, may_reassign: true },
    });
  }
  return list;
}

function fleet(now, scenario, state) {
  const list = agents(now, scenario);
  return {
    generated_at_ms: now,
    agents: list,
    health: {
      generated_at_ms: now,
      agents_total: list.length,
      live: list.length,
      by_state: {
        WORKING: list.filter((a) => a.state === "WORKING").length,
        WAITING: list.filter((a) => a.state === "WAITING").length,
        BLOCKED: 0,
        COMPLETED: 0,
        UNKNOWN: 0,
      },
      last_hour: {
        judgements: 128,
        by_judge: { rules: 92, jev: 36 },
        judge_unavailable: 0,
        model_latency_p50_ms: 840,
        disagreements: 2,
        tool_calls: 412,
        failures: 1,
      },
      ladder_24h: { rules: 1_820, model: 410, dispatcher: 22, supervisor: 6, human: 2, liveness: 0 },
      agent_hours_24h: 31.5,
      human_per_agent_hour: 0.06,
      disk: [
        { label: "workspace", path: "/data/spawn/ws", free_bytes: 412 * GIB, warn_bytes: 40 * GIB, floor_bytes: 10 * GIB },
        { label: "tmpdir", path: "/data/tmp", free_bytes: 96 * GIB, warn_bytes: 8 * GIB, floor_bytes: 2 * GIB },
      ],
      workspace_backend: "d6",
    },
    nodes: rebased(HOME.nodes[homeVariant(scenario, state)], now),
  };
}

function overview(now, scenario) {
  return {
    generated_at_ms: now,
    sessions: agents(now, scenario).map((agent, index) => ({
      session_id: agent.session_id,
      agent_id: agent.agent_id,
      state: agent.state.toLowerCase(),
      session_seq: 412 - index * 37,
      recorded_at_ms: agent.judged_at_ms,
      observation: { state: agent.state, reason: agent.judgement.reason, based_on_seq: 412 - index * 37, confidence: 0.86, judge: "jev" },
    })),
    rsi: null,
  };
}

function attention(now, scenario) {
  const [supervisor] = agents(now, scenario);
  return {
    generated_at_ms: now,
    pending: [],
    told: [],
    supervisor: {
      session_id: supervisor.session_id,
      agent_id: supervisor.agent_id,
      label: supervisor.label,
      task_title: null,
      mission_name: supervisor.mission_name,
      live: true,
      execution_id: supervisor.execution_id,
      end_cause: null,
      busy: false,
      turn_ended: true,
      judgement: {
        state: "WAITING",
        needs_human: 0.82,
        stuck: 0.08,
        ambiguity: "turn_stopped_idle",
        confidence: 0.86,
        judge: "jev",
        attention: true,
        attention_reason: "It asks its owner whether to open the PR now",
        judged_at_ms: now - 40_000,
        current: true,
      },
      question: null,
      for_owner: [],
    },
    on_own_jobs: [],
    holds: [],
    warnings: [],
  };
}

function approvals(now, scenario) {
  const items = [
    {
      // An older server's label: the judge's raw reason code. The page puts
      // it in words, never shows it raw.
      id: `${SUPERVISOR}:8c1d0e44a2b9f310`,
      kind: "attention",
      session_id: SUPERVISOR,
      agent_id: "agent_supervisor",
      backend: "herdr",
      label: "WAITING_FOR_USER_INPUT",
      summary: null,
      excerpt: "",
      options: [],
      judgement: { state: "WAITING", needs_human: 0.82, attention: true, reason: "WAITING_FOR_USER_INPUT" },
      detected_at_ms: now - 4 * MIN,
    },
  ];
  if (scenario === "local-operator") {
    items.push({
      id: `${PROMPTED}:51aa09c3e7d2b6f8`,
      kind: "permission",
      session_id: PROMPTED,
      agent_id: "agent_worker_9",
      backend: "herdr",
      label: "Allow Bash: pnpm --dir web run build",
      summary: "Do you want to allow this command?",
      excerpt: "Bash command\n  pnpm --dir web run build\n\n❯ Allow once\n  Always allow\n  Deny",
      options: [
        { id: "allow", label: "Allow once", keys: ["enter"], text: null, danger: false, action: "allow" },
        { id: "deny", label: "Deny", keys: ["escape"], text: null, danger: false, action: "deny" },
      ],
      judgement: { state: "WAITING", needs_human: 0.9, attention: true, reason: "WAITING_FOR_USER_PERMISSION" },
      detected_at_ms: now - 2 * MIN,
    });
  }
  return { generated_at_ms: now, items, warnings: [] };
}

function pane(now, scenario, session) {
  if (scenario === "local-operator") {
    const text =
      session === PROMPTED
        ? "Bash command\n  pnpm --dir web run build\n\nDo you want to proceed?\n❯ Allow once\n  Always allow\n  Deny\n"
        : SUPERVISOR_SCREEN;
    return { live: true, terminal: `w1:p${session.length}`, session_id: session, captured_at_ms: now, text };
  }
  // On the control plane every agent runs on another host: no pane here.
  return { live: false, terminal: null, session_id: session, captured_at_ms: 0, text: "" };
}

function judgements(now, scenario, session) {
  const agent = agents(now, scenario).find((entry) => entry.session_id === session);
  if (!agent) return [];
  return [0, 1, 2].map((index) => ({
    session_seq: 412 - index * 9,
    recorded_at_ms: now - 40_000 - index * 3 * MIN,
    observation: { ...agent.judgement, based_on_seq: 412 - index * 9 },
  }));
}

function commands(now) {
  return [
    {
      command_id: 9_041,
      principal: "human",
      action: "input",
      text: "Rebase onto main once #378 lands.",
      state: "done",
      succeeded: true,
      error: null,
      created_at_ms: now - 50 * MIN,
      finished_at_ms: now - 50 * MIN + 1_200,
      waiting: false,
      message: { state: "answered", typed_at_ms: now - 50 * MIN + 900, taken_at_ms: now - 49 * MIN, answered_at_ms: now - 47 * MIN, taken: 1 },
    },
  ];
}

function session(now, scenario, id, after, limit) {
  const agent = agents(now, scenario).find((entry) => entry.session_id === id) ?? agents(now, scenario)[0];
  const latest = 412;
  const timeline = [];
  for (let seq = Math.max(after + 1, latest - 40); seq <= Math.min(latest, after + limit); seq += 1) {
    const kinds = ["tool.started", "tool.finished", "message.received", "turn.stopped"];
    const name = kinds[seq % kinds.length];
    timeline.push({
      session_seq: seq,
      event_id: 50_000 + seq,
      execution_id: agent.execution_id,
      source: "bridge",
      event_name: name,
      // A tool's start and its finish share one id: each call closes.
      detail: name.startsWith("tool") ? { tool_name: "Bash", tool_use_id: `toolu_${seq >> 2}`, input: { command: "cargo test" } } : {},
      recorded_at_ms: now - (latest - seq) * 20_000,
    });
  }
  return {
    session_id: agent.session_id,
    agent_id: agent.agent_id,
    state: { observation: { state: agent.state, reason: agent.judgement.reason, based_on_seq: latest, confidence: 0.86, judge: "jev" }, session_seq: latest },
    session_seq: latest,
    executions: [
      {
        execution_id: agent.execution_id,
        engine: agent.engine,
        started_at_ms: agent.started_at_ms,
        ended_at_ms: null,
        cause: null,
        exit_code: null,
        exit_reported: false,
        duration_ms: null,
        restart_of: null,
      },
    ],
    open_tools: [],
    freshness: { last_session_seq: latest, last_event_id: 50_000 + latest, last_event_at_ms: now - 20_000, event_count: latest },
    timeline,
  };
}

function missions(now, summary) {
  const mission = {
    id: 4,
    text: "Spawn self-iteration: every landing makes the next one cheaper",
    mission_name: "Spawn self-iteration",
    origin: "owner",
    sources: ["thinkseek/spawn"],
    state: "open",
    summary: "3 objectives open, 41 met",
    gate: "rsi/scenarios/check-on-landing.sh",
    accept: "gate",
    created_at_ms: now - 40 * 24 * HOUR,
    updated_at_ms: now - 30 * MIN,
    halted: null,
    tasks: summary
      ? []
      : [
          {
            id: 812,
            state: "in_progress",
            kind: "objective",
            agent_id: "agent_worker_7",
            session_id: WORKER,
            objective: 233,
            label: "task #812 · Hardware sampler keeps memory exact",
            created_at_ms: now - 2 * HOUR,
            updated_at_ms: now - 22 * MIN,
            revisions: 0,
          },
        ],
  };
  return { generated_at_ms: now, missions: [mission], residents: [], holds: [] };
}

// --- Feature map ------------------------------------------------------------

function feature(now, id, title, kind, parent, state, extra = {}) {
  const implemented = state !== "planned";
  const single_truth =
    extra.single_truth ??
    (state === "live"
      ? {
          kind: "live",
          commit: "e595b459".padEnd(40, "0"),
          proof_hash: "sha256:" + "a".repeat(64),
          deploy_event: 90_300,
        }
      : state === "verified"
        ? {
            kind: "verified",
            commit: "e595b459".padEnd(40, "0"),
            proof_hash: "sha256:" + "b".repeat(64),
          }
        : state === "implemented"
          ? {
              kind: "unproven",
              reason: "awaiting cryptographic chain proof",
            }
          : { kind: "undefined" });
  return {
    id,
    title,
    title_zh: extra.title_zh ?? null,
    summary: extra.summary ?? `${title}.`,
    summary_zh: extra.summary_zh ?? null,
    parent,
    kind,
    tags: extra.tags ?? [],
    files: extra.files ?? [],
    relations: extra.relations ?? [],
    state,
    implemented,
    verified: state === "verified" || state === "live",
    live: state === "live",
    complete: state === "live",
    single_truth,
    objectives: extra.objectives ?? [],
    objective_rows: (extra.objectives ?? []).map((objective) => ({ id: objective, title: `Objective ${objective}`, status: "met" })),
    sources: [],
    owner: extra.owner ?? null,
    last_owner: null,
    unowned: false,
    blocked: null,
    gaps: [],
    evidence: {
      tasks_total: implemented ? 1 : 0,
      tasks: [],
      landings: implemented
        ? [{ objective: null, task: 800, kind: "gate", at_ms: now - 3 * 24 * HOUR, event: 90_100, commit: "e595b459", base: "163aba18" }]
        : [],
      verifications: [],
      deploy: null,
      last_deploy: null,
      newest_landing_at_ms: implemented ? now - 3 * 24 * HOUR : null,
    },
  };
}

/** The ids of the map's deepest right-hand child and of the capability its
 * cross-cutting relations start from. */
export const DEEP_CHILD = "slice-mindmap-overlay-inspector";
export const DEEP_CHILD_TITLE = "Overlay inspector keeps the map's width";

function featureMap(now, state) {
  const rel = (kind, target, label = null) => ({ kind, target, label });
  const features = [
    feature(now, "domain-dashboard-web", "Observer HTTP API & Web Dashboard", "domain", null, "live", { title_zh: "观测 HTTP API 与 Web 控制台" }),
    feature(now, "cap-web-shell-design-system", "Web Shell, Routing & Design System", "capability", "domain-dashboard-web", "live", {
      title_zh: "Web 外壳、路由与设计系统",
    }),
    feature(now, "cap-web-fleet-board", "Fleet Board & Agent Detail", "capability", "domain-dashboard-web", "verified", {
      title_zh: "机群看板与 Agent 详情",
      relations: [rel("depends_on", "cap-mission-dispatch"), rel("depends_on", "cap-web-shell-design-system")],
    }),
    feature(now, "slice-quick-reply", "Reply in place to an agent that waits", "slice", "cap-web-fleet-board", "implemented", {
      relations: [rel("depends_on", "cap-event-log", "commands are records")],
    }),
    feature(now, "cap-feature-map-status", "Capability Status Feature Map", "capability", "domain-dashboard-web", "live", {
      title_zh: "能力状态地图",
    }),
    feature(now, "t559u-slice-a-mindmap", "Interactive Feature Mind Map", "slice", "cap-feature-map-status", "live", {
      relations: [rel("relates_to", "cap-web-shell-design-system")],
    }),
    feature(now, DEEP_CHILD, DEEP_CHILD_TITLE, "slice", "t559u-slice-a-mindmap", "implemented", {
      relations: [rel("depends_on", "cap-web-shell-design-system"), rel("verifies", "cap-web-fleet-board", "same drawer rules")],
      owner: { task: 818, agent_id: "agent_worker_7", session_id: WORKER, kind: "objective", state: "in_progress", since_ms: now - HOUR },
    }),
    feature(now, "domain-missions-fleet", "Missions, Fleet Dispatch & Gates", "domain", null, "live", { title_zh: "任务编排、调度与门禁" }),
    feature(now, "cap-mission-dispatch", "Mission Dispatch & Landing Gates", "capability", "domain-missions-fleet", "live"),
    feature(now, "cap-node-registry", "Node Registry & Hardware Telemetry", "capability", "domain-missions-fleet", "verified", {
      relations: [rel("relates_to", "cap-web-fleet-board")],
    }),
    feature(now, "slice-hardware-sampler", "One-minute hardware sampler", "slice", "cap-node-registry", "implemented", {
      relations: [rel("depends_on", "cap-event-log")],
    }),
    feature(now, "domain-storage-postgres", "PostgreSQL Event Store", "domain", null, "live"),
    feature(now, "cap-event-log", "Append-only Event Log", "capability", "domain-storage-postgres", "live"),
    feature(now, "cap-retention-planner", "Retention Planner", "capability", "domain-storage-postgres", "planned"),
  ];
  if (state.denseMap) {
    features.length = 0;
    for (let i = 0; i < 57; i++) {
      const parent = i < 10 ? null : `branch-${i % 10}`;
      features.push(feature(now, `branch-${i}`, `Branch ${i}`, parent ? "capability" : "domain", parent, "implemented"));
    }
    features[0].derives_from = ["intent-0"];
  }
  const count = (pick) => features.filter(pick).length;
  const mission = {
    id: 4,
    text: "Spawn self-iteration: every landing makes the next one cheaper",
    text_zh: "Spawn 自迭代：每次落地都让下一次更便宜",
    state: "open",
    halted: null,
    baseline: "e595b459",
    sources: ["thinkseek/spawn"],
    gate: "rsi/scenarios/check-on-landing.sh",
    accept: "gate",
    resident: { name: "integrator", session_id: SUPERVISOR, state: "running" },
    backlog: "rsi/backlog",
    backlog_mode: "local",
    backlog_configured_path: null,
    backlog_error: null,
    source: null,
    mapping: { kind: "file", path: "docs/feature-map/registry.json", error: null },
    blocker: state.blocker
      ? { kind: "main_red", reason: "check-web failed on main", event: 90_412, at_ms: now - 12 * MIN, task: null, agent_id: null, session_id: null, scenario: "check-web" }
      : null,
    counts: {
      features: features.length,
      planned: count((f) => f.state === "planned"),
      implemented: count((f) => f.state === "implemented"),
      verified: count((f) => f.state === "verified"),
      live: count((f) => f.state === "live"),
      blocked: 0,
      unowned: 0,
      complete: count((f) => f.complete),
    },
    graph: {
      relations_total: features.reduce((sum, f) => sum + f.relations.length, 0),
      files_indexed: 0,
      shared_files: {},
      hierarchy_roots: features.filter((f) => !f.parent).map((f) => f.id),
      single_truth_counts: {
        undefined: count((f) => f.single_truth.kind === "undefined"),
        unproven: count((f) => f.single_truth.kind === "unproven"),
        verified: count((f) => f.single_truth.kind === "verified"),
        live: count((f) => f.single_truth.kind === "live"),
        unverified_live_drift: count((f) => f.single_truth.kind === "unverified_live_drift"),
      },
      single_truth_root_proof_hash: null,
    },
    features,
    intent: state.denseMap ? Array.from({ length: 6 }, (_, i) => ({
      id: `intent-${i}`, statement: `Long product outcome statement for the capability map ${i}`,
    })) : [],
    unmapped: state.denseMap ? Array.from({ length: 187 }, (_, i) => ({ id: i + 1 })) : [],
  };
  return {
    generated_at_ms: now,
    deploy: { event: 90_300, at_ms: now - 2 * 24 * HOUR, ok: true, head: "e595b459", by: "deploy", reason: null },
    live_anchor: { event: 90_300, at_ms: now - 2 * 24 * HOUR, ok: true, head: "e595b459", by: "deploy", reason: null },
    missions: [mission],
    i18n: { zh_cached: 6, zh_total: features.length, zh_pending: 0, translator_configured: false },
  };
}

function featureTruth(now) {
  return {
    schema_version: 1,
    generated_at_ms: now,
    counts: { errors: 0, warnings: 0, info: 0, waived: 0 },
    findings: [],
    purity: { counts: { errors: 0, warnings: 0, info: 0 }, findings: [] },
  };
}

function featureCoverage() {
  return {
    root: "/srv/spawn",
    registry_path: "docs/feature-map/registry.json",
    registry_writable: false,
    read_only_reason: "the control plane serves a deployed tree; associate on a checkout",
    report: {
      counts: { total_seen: 1_204, in_scope: 1_180, covered: 1_180, unassociated_wild: 0, stale_references: 0, explicit_exclusions: 24 },
      boundary: { project_name: "Spawn", included_categories: ["tracked-source", "tests", "docs"], exclusions: [] },
      consistency: { orphans: [], invalid_relations: [] },
      bidirectional_index: { files_to_features: {}, features_to_files: {} },
      unassociated_files: [],
      stale_references: [],
      excluded_files: [],
    },
    features: [],
    update: null,
  };
}

// --- Hardware ---------------------------------------------------------------

const WINDOW_MS = { "1h": HOUR, "6h": 6 * HOUR, "24h": 24 * HOUR, "7d": 7 * 24 * HOUR };

function hardwareNodes(now) {
  return [
    {
      name: "mac24",
      kind: "control-plane",
      state: "live",
      schedulable: false,
      arch: "aarch64",
      os: "macos 26.2",
      labels: ["control-plane"],
      cores: 12,
      load1: 2.41,
      cpu_pct: 21.4,
      mem_total_bytes: 24 * GIB,
      mem_available_bytes: 9.5 * GIB,
      mem_used_bytes: 14.5 * GIB,
      mem_used_pct: 60.4,
      disk_total_bytes: 1_000 * GIB,
      disk_free_bytes: 412 * GIB,
      tmpfs_free_mb: null,
      tmpfs_total_mb: null,
      gpu: null,
      power: { on_ac: true, battery_pct: 100, charging: false, remaining_mins: null },
      build_sha: "e595b459a1c2",
      node_version: "0.0.9",
      last_seen_ms: now - 20_000,
      samples_count: 1_440,
    },
    {
      // A real reading: memory used of a 512 GiB host, never 0 %.
      name: "n252",
      kind: "node-v1",
      state: "live",
      schedulable: true,
      arch: "x86_64",
      os: "linux 6.8",
      labels: ["gpu", "build"],
      cores: 64,
      load1: 18.2,
      cpu_pct: 37.9,
      mem_total_bytes: 512 * GIB,
      mem_available_bytes: 301 * GIB,
      mem_used_bytes: 211 * GIB,
      mem_used_pct: 41.2,
      disk_total_bytes: 3_600 * GIB,
      disk_free_bytes: 1_900 * GIB,
      tmpfs_free_mb: 60_000,
      tmpfs_total_mb: 64_000,
      gpu: [{ name: "NVIDIA GeForce RTX 4090", memory_mb: 24_564 }],
      power: null,
      build_sha: "e595b459a1c2",
      node_version: "0.0.9",
      last_seen_ms: now - 30_000,
      samples_count: 1_438,
    },
    {
      // Warming up: registered, no CPU or memory sample yet.
      name: "n199",
      kind: "node-v1",
      state: "live",
      schedulable: true,
      arch: "x86_64",
      os: "linux 6.8",
      labels: ["build"],
      cores: 64,
      load1: null,
      cpu_pct: null,
      mem_total_bytes: null,
      mem_available_bytes: null,
      mem_used_bytes: null,
      mem_used_pct: null,
      disk_total_bytes: null,
      disk_free_bytes: null,
      tmpfs_free_mb: null,
      tmpfs_total_mb: null,
      gpu: null,
      power: null,
      build_sha: null,
      node_version: null,
      last_seen_ms: now - 50_000,
      samples_count: 0,
    },
  ];
}

function hardware(now, window, node) {
  const span = WINDOW_MS[window] ?? WINDOW_MS["24h"];
  const buckets = 60;
  const step = Math.round(span / buckets);
  const all = hardwareNodes(now);
  const chosen = node && node !== "all" ? all.filter((entry) => entry.name === node) : all;
  const sampled = chosen.filter((entry) => entry.cpu_pct !== null);
  const series = [];
  for (let index = 0; index < buckets; index += 1) {
    const at = now - span + index * step;
    const wave = Math.sin(index / 6);
    const cpu = sampled.length ? sampled.reduce((sum, entry) => sum + entry.cpu_pct, 0) / sampled.length + wave * 6 : null;
    const memTotal = sampled.reduce((sum, entry) => sum + (entry.mem_total_bytes ?? 0), 0);
    const memUsed = sampled.reduce((sum, entry) => sum + (entry.mem_used_bytes ?? 0), 0) * (1 + wave * 0.02);
    const tokens = 40_000 + Math.round((1 + wave) * 30_000);
    series.push({
      at_ms: at,
      cpu_pct: cpu === null ? null : Math.round(cpu * 10) / 10,
      load1: sampled.length ? 9 + wave * 2 : null,
      mem_used_pct: memTotal > 0 ? Math.round((memUsed / memTotal) * 1000) / 10 : null,
      mem_used_bytes: memTotal > 0 ? memUsed : null,
      mem_total_bytes: memTotal > 0 ? memTotal : null,
      tokens,
      input_tokens: Math.round(tokens * 0.7),
      output_tokens: Math.round(tokens * 0.1),
      cache_tokens: Math.round(tokens * 0.2),
      usd: tokens * 0.000004,
      samples: sampled.length,
    });
  }
  const memTotal = chosen.reduce((sum, entry) => sum + (entry.mem_total_bytes ?? 0), 0);
  const memUsed = chosen.reduce((sum, entry) => sum + (entry.mem_used_bytes ?? 0), 0);
  const cpus = series.map((point) => point.cpu_pct).filter((value) => value !== null);
  const mems = series.map((point) => point.mem_used_pct).filter((value) => value !== null);
  const tokens = series.reduce((sum, point) => sum + point.tokens, 0);
  return {
    generated_at_ms: now,
    window: WINDOW_MS[window] ? window : "24h",
    since_ms: now - span,
    until_ms: now,
    step_ms: step,
    selected_node: node && node !== "all" ? node : null,
    tokens_scope: "fleet",
    summary: {
      current_cpu_pct: cpus.at(-1) ?? null,
      avg_cpu_pct: cpus.length ? cpus.reduce((a, b) => a + b, 0) / cpus.length : null,
      peak_cpu_pct: cpus.length ? Math.max(...cpus) : null,
      current_mem_used_pct: memTotal > 0 ? Math.round((memUsed / memTotal) * 1000) / 10 : null,
      avg_mem_used_pct: mems.length ? mems.reduce((a, b) => a + b, 0) / mems.length : null,
      peak_mem_used_pct: mems.length ? Math.max(...mems) : null,
      total_tokens: tokens,
      input_tokens: Math.round(tokens * 0.7),
      output_tokens: Math.round(tokens * 0.1),
      cache_tokens: Math.round(tokens * 0.2),
      total_usd: tokens * 0.000004,
      live_nodes: chosen.filter((entry) => entry.state === "live").length,
      total_nodes: chosen.length,
      total_cores: chosen.reduce((sum, entry) => sum + (entry.cores ?? 0), 0),
      total_mem_bytes: memTotal,
      used_mem_bytes: memUsed,
    },
    nodes: all,
    series,
  };
}

// --- Devices ----------------------------------------------------------------

function authSession(scenario) {
  if (scenario === "remote-readonly") {
    return {
      authenticated: true,
      principal: "readonly_viewer",
      role: "viewer",
      can_mutate: false,
      persistent: false,
      expires_at_ms: null,
      cookie_bound: false,
      device: null,
    };
  }
  return {
    authenticated: true,
    principal: "local_owner",
    role: "operator",
    can_mutate: true,
    persistent: false,
    expires_at_ms: null,
    cookie_bound: false,
    device: null,
  };
}

function devices(now) {
  return {
    devices: [
      {
        id: "dev_7f3a",
        label: "MacBook · Chrome",
        role: "operator",
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0) Chrome/158.0",
        created_at_ms: now - 9 * 24 * HOUR,
        last_seen_at_ms: now - 3 * MIN,
        revoked_at_ms: null,
        is_current: false,
      },
      {
        id: "dev_91c2",
        label: "iPhone · Safari",
        role: "viewer",
        user_agent: "Mozilla/5.0 (iPhone; CPU iPhone OS 19_0 like Mac OS X) Safari/605.1",
        created_at_ms: now - 4 * 24 * HOUR,
        last_seen_at_ms: now - 2 * HOUR,
        revoked_at_ms: null,
        is_current: false,
      },
    ],
  };
}

/** Every read the scenario answers: `(url, state) => body`, or undefined
 * for a path it does not know (the server records it as unhandled). */
export function answer(scenario, url, state) {
  const now = Date.now();
  const path = url.pathname;
  const query = url.searchParams;
  // J-UI-09 scenarios own only the agent observe reads (observeAnswer below
  // and the attach simulator in fixture-server.mjs). Every shell/fleet/home
  // builder is keyed by the four classic scenarios, so serve the known-good
  // remote-operator shell for the surrounding chrome instead of indexing
  // HOME.answers/HOME.nodes by an unknown scenario (which would throw inside
  // the request listener).
  const shellScenario =
    scenario === OBSERVE_ADDRESS ||
    scenario === OBSERVE_EXT_ADDRESS ||
    scenario === OBSERVE_SWITCH_SCENARIO
      ? "remote-operator"
      : scenario;
  let match;
  switch (path) {
    case "/api/auth/session":
      return authSession(shellScenario);
    case "/api/auth/devices":
      return devices(now);
    case "/api/overview":
      return overview(now, shellScenario);
    case "/api/home":
      return home(now, shellScenario, state);
    case "/api/fleet":
      return fleet(now, shellScenario, state);
    case "/api/attention":
      return attention(now, shellScenario);
    case "/api/alerts":
      return [];
    case "/api/approvals":
      return approvals(now, shellScenario);
    case "/api/missions":
      return missions(now, query.get("summary") === "1");
    case "/api/hardware":
      return hardware(now, query.get("window") ?? "24h", query.get("node"));
    case "/api/features":
      return featureMap(now, state);
    case "/api/features/truth":
      return featureTruth(now);
    case "/api/features/coverage":
      return featureCoverage();
    case "/api/features/coverage/projects":
      return { projects: [{ mission: 4, registry_path: "docs/feature-map/registry.json", text: "Spawn self-iteration: every landing makes the next one cheaper" }] };
    default:
      break;
  }
  if ((match = /^\/api\/tasks\/(\d+)\/checkpoints$/.exec(path))) {
    const taskId = Number(match[1]);
    return {
      task_id: taskId,
      mission_id: 4,
      task_state: "delivered",
      active_job: null,
      sync: {
        last_sync_at_ms: now - 30_000,
        checkpoint_count: 1,
        unsynced_risk: { level: "low" },
        unsynced_reason: "Confirmed turn 1 protected.",
        sync_age_ms: 30_000,
        recoverable_scope: {
          kind: "confirmed_checkpoint",
          turn_seq: 1,
          snapshot_digest: `sha256:${"1".repeat(64)}`,
          tree_digest: `sha256:${"2".repeat(64)}`,
          has_context_bundle: true,
          has_transcript_tail: false,
          unconfirmed_edits_at_risk: false,
        },
        confirmed_only_guarantee: true,
      },
      checkpoints: [
        {
          job_id: "agent-e2e-001",
          lease_epoch: 1,
          turn_seq: 1,
          node_id: "node-n252",
          node_name: "n252",
          snapshot_digest: `sha256:${"1".repeat(64)}`,
          tree_digest: `sha256:${"2".repeat(64)}`,
          reason: "turn_end",
          summary: "Confirmed checkpoint",
          recorded_at_ms: now - 30_000,
          engine: "claude",
          model: "claude-opus-5-5",
          snapshot_live: true,
        },
      ],
    };
  }
  if ((match = /^\/api\/sessions\/([^/]+)\/pane$/.exec(path))) return pane(now, scenario, decodeURIComponent(match[1]));
  if ((match = /^\/api\/sessions\/([^/]+)\/judgements$/.exec(path))) return judgements(now, scenario, decodeURIComponent(match[1]));
  if (/^\/api\/sessions\/([^/]+)\/commands$/.test(path)) return commands(now);
  if ((match = /^\/api\/sessions\/([^/]+)$/.exec(path))) {
    const after = Math.min(Number(query.get("after") ?? 0), 1e9);
    return session(now, scenario, decodeURIComponent(match[1]), after, Number(query.get("limit") ?? 300));
  }
  const observe = observeAnswer(scenario, url, now);
  if (observe !== undefined) return observe;
  return extraAnswer(scenario, url, now);
}

/**
 * J-UI-09 Track 2B answers for the deep-linked Agents Console addresses.
 * The attach-ticket POST and the RFC6455 upgrade are handled directly by
 * fixture-server.mjs; here we answer the console's snapshot/events/queue
 * reads with shapes web/src/agentRuntime.ts strictly parses. The snapshot
 * carries the SNAPSHOT-UNDERLAY-452 marker so the Snapshot mode (and the
 * live underlay) is asserted from the DOM.
 *
 * The `observe-switch-452` scenario additionally serves a two-agent
 * discovery list (A = the 403 external, B = the live observe terminal) so
 * J-UI-09c can prove the scoped `{address,generation}` reset and J-UI-09d
 * can drive the mobile list/detail gate from a bare `#/agents` load.
 */
function observeAnswer(scenario, url, now) {
  const path = url.pathname;
  if (scenario === OBSERVE_SWITCH_SCENARIO) {
    if (path === "/api/agents") return { agents: observeSwitchAgents(), count: 2 };
    for (const address of [OBSERVE_EXT_ADDRESS, OBSERVE_ADDRESS]) {
      if (new RegExp(`^/api/agents/${encodeURIComponent(address)}/snapshot$`).exec(path)) {
        return observeSnapshot(address, address === OBSERVE_EXT_ADDRESS ? OBSERVE_EXT_UNDERLAY_MARKER : OBSERVE_UNDERLAY_MARKER);
      }
      if (new RegExp(`^/api/agents/${encodeURIComponent(address)}/events$`).exec(path)) {
        return observeEventsReport(address, now);
      }
      if (new RegExp(`^/api/agents/${encodeURIComponent(address)}/queue$`).exec(path)) {
        return { address, count: 0, queued_count: 0, items: [] };
      }
    }
    return undefined;
  }
  if (scenario !== "observe-452" && scenario !== "observe-ext-403") return undefined;
  const address = scenario === "observe-452" ? OBSERVE_ADDRESS : OBSERVE_EXT_ADDRESS;

  if (path === "/api/agents") {
    // The deep-linked address is selected from the hash; the discovery list
    // stays empty so the roster never auto-selects another terminal.
    return { agents: [], count: 0 };
  }
  let match;
  if ((match = new RegExp(`^/api/agents/${encodeURIComponent(address)}/snapshot$`).exec(path))) {
    return observeSnapshot(address);
  }
  if ((match = new RegExp(`^/api/agents/${encodeURIComponent(address)}/events$`).exec(path))) {
    return observeEventsReport(address, now);
  }
  if ((match = new RegExp(`^/api/agents/${encodeURIComponent(address)}/queue$`).exec(path))) {
    return { address, count: 0, queued_count: 0, items: [] };
  }
  return undefined;
}

/** The two strictly-shaped DiscoveredTerminal rows for J-UI-09c/09d.
 * A is the external 403 terminal (first row, so bare `#/agents`
 * auto-selects it); B is the Spawn-managed live 160×32 observe terminal.
 * Neither owner_session matches a fleet session id, so agentRoster keeps
 * both in "This host's terminals" with unique data-agent-row-address. */
function observeSwitchAgents() {
  return [
    {
      address: OBSERVE_EXT_ADDRESS,
      machine: null,
      name: "external-ext-403",
      origin: { kind: "external" },
      state: { state: "live", pid: 4031 },
      cwd: "/data01/external-ext",
      title: "external-menu",
      argv: ["python3", "external_menu.py"],
      labels: {},
      cols: 80,
      rows: 24,
      agent: null,
      agent_status: "blocked",
      turn: 0,
      keep: true,
    },
    {
      address: OBSERVE_ADDRESS,
      machine: null,
      name: "observe-shell-452",
      origin: {
        kind: "spawn_managed",
        owner_session: "sess-observe-switch-452",
        terminal_name: "observe-452",
        workspace: "/data01/observe-452",
      },
      state: { state: "live", pid: 4614 },
      cwd: "/data01/observe-452",
      title: "observe-shell-452",
      argv: ["bash"],
      labels: { spawn_owner: "sess-observe-switch-452", spawn_terminal: "observe-452" },
      cols: 160,
      rows: 32,
      agent: "claude",
      agent_status: "idle",
      turn: 12,
      keep: false,
    },
  ];
}

/** A styled_vt snapshot whose lines name the Track 2B underlay marker. */
function observeSnapshot(address, marker = OBSERVE_UNDERLAY_MARKER) {
  const underlayLine = `${marker} 快照底图 · snapshot underlay`;
  const isExt = address === OBSERVE_EXT_ADDRESS;
  const rows = isExt ? 24 : 32;
  // R3 P1 hit-test tooth: a real VT snapshot fills its declared grid with
  // line boxes, so the centre of the observe host (which mirrors the
  // snapshot content box) elementFromPoint lands on a <pre> line rather than
  // the sparse container. Pad the three scripted lines with blank rows; the
  // snapshot group scrolls internally, so page-level overflow is unaffected.
  const scriptedLines = [
    `spawn observe fixture (Track 2B / #452) ${address}`,
    underlayLine,
    "ready: the Live xterm layer overlays this snapshot",
  ];
  const paddedLines = [...scriptedLines];
  while (paddedLines.length < rows) paddedLines.push("");
  return {
    address,
    cols: isExt ? 80 : 160,
    rows,
    live_state: { state: "live", pid: isExt ? 4031 : 4614 },
    title: isExt ? "observe-ext-shell-403" : "observe-shell-452",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 2, col: 0 },
      alt_screen: false,
      styled_lines: paddedLines,
    },
    plain_lines: paddedLines,
    agent: isExt ? null : "claude",
    agent_status: "idle",
    rule: null,
    blocker_visible: false,
    choices: [],
    guard: isExt ? "0x4030000000000001" : "0x4520000000000001",
  };
}

/** An empty but fully-valid FusedEventsReport (every required summary
 * sub-field present, as parseFusedEventsReport demands). */
function observeEventsReport(address, now) {
  return {
    address,
    engine: null,
    session: null,
    fidelity: "screen_only",
    summary: {
      health: { health: "healthy" },
      discovery_status: { status: "no_live_pid" },
      sources_observed: [],
      in_flight_tools: [],
      turn_count: 0,
      tool_call_count: 0,
      tool_error_count: 0,
      error_count: 0,
      blocked_count: 0,
      usage_totals: {
        last_model: null,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
      },
      first_event_at_ms: now - 60_000,
      last_event_at_ms: now,
      last_tool_name: null,
      last_error: null,
    },
    process_tree: null,
    latest_key: null,
    cursor_reset: false,
    count: 0,
    truncated: false,
    events: [],
  };
}

function costEntry(usd, input) {
  return {
    usd,
    tokens: { input, output: Math.round(input / 9), cache_write: Math.round(input / 4), cache_read: input * 3 },
    unpriced_tokens: 0,
  };
}

function cost(now, window, missionRaw = null) {
  const span = window === "7d" ? 7 * 24 * HOUR : 24 * HOUR;
  const steps = 24;
  const step = Math.round(span / steps);
  const missionId = missionRaw && /^\d+$/.test(missionRaw) && Number(missionRaw) > 0 ? Number(missionRaw) : null;
  const allMissions = [{ mission: 4, name: "Spawn self-iteration", ...costEntry(41.27, 3_200_000), landed: 3, usd_per_landing: 13.76 }];
  const allTasks = [
    { task: 812, mission: 4, label: "task #812 · Hardware sampler keeps memory exact", ...costEntry(12.1, 900_000) },
    { task: 815, mission: 4, label: "task #815 · Rebuild the web bundle", ...costEntry(4.02, 300_000) },
  ];
  const allBudgets = [{ mission: 4, budget_usd: 120, spent_usd: 41.27 }];
  const missions = missionId !== null ? allMissions.filter((m) => m.mission === missionId) : allMissions;
  const tasks = missionId !== null ? allTasks.filter((t) => t.mission === missionId) : allTasks;
  const budgets = missionId !== null ? allBudgets.filter((b) => b.mission === missionId) : allBudgets;
  const empty = missionId !== null && missions.length === 0;
  return {
    window: window === "7d" ? "7d" : "24h",
    ...(missionId !== null ? { mission: missionId } : {}),
    since_ms: now - span,
    until_ms: now,
    total: empty ? costEntry(0, 0) : costEntry(41.27, 3_200_000),
    models: empty
      ? []
      : [
          { model: "claude-opus-5-5", usd: 33.9, tokens: costEntry(0, 2_400_000).tokens, unpriced_tokens: 0 },
          { model: "gpt-6.2-sol", usd: 7.37, tokens: costEntry(0, 800_000).tokens, unpriced_tokens: 0 },
        ],
    missions,
    tasks,
    agents: empty
      ? []
      : [
          { agent: "agent_supervisor", ...costEntry(25.15, 2_000_000) },
          { agent: "agent_worker_7", ...costEntry(16.12, 1_200_000) },
        ],
    executions: empty
      ? []
      : [
          {
            execution: "exec_worker_7_2",
            agent: "agent_worker_7",
            task: 812,
            ...costEntry(12.1, 900_000),
            models: [{ model: "gpt-6.2-sol", usd: 12.1, tokens: costEntry(0, 900_000).tokens, unpriced_tokens: 0 }],
          },
        ],
    counted_since_ms: now - 40 * 24 * HOUR,
    landed: empty ? 0 : 3,
    usd_per_landing: empty ? null : 13.76,
    previous: { total: empty ? costEntry(0, 0) : costEntry(37.8, 2_900_000), since_ms: now - 2 * span, until_ms: now - span, landed: empty ? 0 : 2, usd_per_landing: empty ? null : 18.9 },
    trend: Array.from({ length: steps }, (_, index) => ({
      since_ms: now - span + index * step,
      usd: empty ? 0 : Math.round((1.2 + Math.sin(index / 3)) * 100) / 100 + 0.6,
      unpriced_tokens: 0,
    })),
    trend_step_ms: step,
    budgets,
  };
}

/** The views off the journeys' main paths: answered with small, real-shaped
 * reads so every route renders without an error. */
function extraAnswer(_scenario, url, now) {
  switch (url.pathname) {
    case "/api/cost":
      return cost(now, url.searchParams.get("window"), url.searchParams.get("mission"));
    case "/api/scorecard":
      return {
        since_ms: now - 7 * 24 * HOUR,
        until_ms: now,
        previous_since_ms: now - 14 * 24 * HOUR,
        min_n: 5,
        settling: false,
        scopes: [{ scope: "fleet", mission: null, dimensions: {}, days: [] }],
      };
    case "/api/scorecard/fleet":
      return {
        window: url.searchParams.get("window") ?? "7d",
        ladder: { rules: 12_400, model: 2_910, dispatcher: 140, supervisor: 31, human: 9, liveness: 0 },
        ladder_extra: [],
        judgements: { total: 15_310, by_judge: { rules: 12_400, jev: 2_910 } },
        interventions: { by_kind: { input: 7, key: 2 } },
        missions: [],
      };
    case "/api/grading":
      return { presets: [], profiles: [] };
    case "/api/episodes":
      return {
        mission: url.searchParams.has("mission") ? Number(url.searchParams.get("mission")) : null,
        episodes: [],
        summary: {
          total: 0,
          landed: 0,
          accepted: 0,
          rejected: 0,
          cancelled: 0,
          aborted: 0,
          over_budget: 0,
          in_flight: 0,
          total_rework: 0,
          total_reroutes: 0,
          review_sync_points: 0,
          gate_verdicts: 0,
          warnings: 0,
        },
        parity_ok: true,
        warnings: 0,
        drift_count: 0,
      };
    case "/api/objectives":
      return { generated_at_ms: now, halt_after: 3, missions: [] };
    case "/api/subscriptions":
      return {
        generated_at_ms: now,
        read_only: true,
        keep: {
          available: true,
          reason: null,
          node: "n252",
          mode: "connected",
          last_contact_ms: now - 5_000,
          clock_skew_ms: 0,
          stale: false,
          leases: [
            {
              lease_id: "kl_e2e_1",
              entry_id: "claude-main",
              provider: "anthropic",
              node: "n252",
              session: "session_worker_7",
              route: "claude",
              issued_at_ms: now - 60_000,
              expires_at_ms: now + 600_000,
            },
          ],
        },
        accounts: [
          {
            account_id: "claude-sub-primary",
            provider: "anthropic",
            billing_kind: "subscription",
            status: "active",
            status_reason: null,
            pool_id: "anthropic:keep:claude-main",
            budget_micro_usd: null,
            budget_verified: false,
            spent_micro_usd: 0,
            committed_micro_usd: 0,
            in_flight_reserved_micro_usd: 0,
            available_micro_usd: null,
            updated_at_ms: now,
          },
        ],
        pools: [
          {
            id: "anthropic:keep:claude-main",
            provider: "anthropic",
            source: "keep+budget",
            available: true,
            availability: "available",
            unavailable_reason: null,
            counted_once: true,
            nodes: ["n252"],
            accounts: ["claude-sub-primary"],
            billing_kinds: ["subscription"],
            leases_in_use: 1,
          },
        ],
        presets: [
          {
            preset_id: "claude-main",
            engine_label: "claude",
            model_label: "claude-opus-5-5",
            profile: "default",
            driver: "claude",
            state: "active",
            routing_grade: "l2",
            cost_rank: 1,
            routable: true,
            cooling_until_ms: null,
          },
        ],
        counts: {
          accounts: 1,
          pools: 1,
          available_pools: 1,
          leases_in_use: 1,
          presets: 1,
          routable_presets: 1,
        },
      };
    case "/api/automations":
      return {
        automations: [],
        timeline: [],
        summary: {
          total_runs: 0,
          completed_runs: 0,
          blocked_runs: 0,
          cancelled_runs: 0,
          total_cost_usd_micros: 0,
          paid_cost_usd_micros: 0,
          deliverables: [],
          decisions_needed: [],
        },
      };
    case "/api/agents":
      return { agents: [], count: 0 };
    default:
      return undefined;
  }
}
