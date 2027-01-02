// Scenario answers for fixture-server.mjs, shaped as `spawn serve` answers them.

import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";

export const SCENARIOS = ["remote-operator", "remote-readonly", "local-operator", "observe-452", "observe-ext-403", "observe-switch-452"];
export const OBSERVE_ADDRESS = "observe-452";
export const OBSERVE_EXT_ADDRESS = "observe-ext-403";
export const OBSERVE_UNDERLAY_MARKER = "SNAPSHOT-UNDERLAY-452";
export const OBSERVE_SWITCH_SCENARIO = "observe-switch-452";
export const OBSERVE_EXT_UNDERLAY_MARKER = "SNAPSHOT-EXT-403-UNDERLAY";
export const SUPERVISOR = "session_supervisor";
export const WORKER = "session_worker_n252";
export const PROMPTED = "session_worker_local";
export const READONLY_ERROR = "read-only viewer token cannot mutate state";
export const DEEP_CHILD = "slice-mindmap-overlay-inspector";
export const DEEP_CHILD_TITLE = "Overlay inspector keeps the map's width";
export const RAW_ARCHIVE_PROMPT = "Archive E2E prompt: verify zero-abort render";
export const RAW_ARCHIVE_REPLY = "Archive E2E reply: conversation turn rendered cleanly";
export const RAW_ARCHIVE_PLAINTEXT = Buffer.from(
  `${JSON.stringify({ type: "USER_INPUT", content: RAW_ARCHIVE_PROMPT, timestamp: "2026-12-22T15:00:00Z" })}\n` +
    `${JSON.stringify({ type: "PLANNER_RESPONSE", content: RAW_ARCHIVE_REPLY, model: "gemini-3-pro", timestamp: "2026-12-22T15:00:02Z" })}\n`,
  "utf8",
);
const RAW_KEY_ID = "db56cf9ddc3eda80";
const RAW_ARCHIVE_SHA256 = createHash("sha256").update(RAW_ARCHIVE_PLAINTEXT).digest("hex");

const [MIN, HOUR, GIB] = [60_000, 3_600_000, 1024 ** 3];
const WINDOW_MS = { "1h": HOUR, "6h": 6 * HOUR, "24h": 24 * HOUR, "7d": 7 * 24 * HOUR };
const HOME = JSON.parse(readFileSync(new URL("./home-answers.json", import.meta.url), "utf8"));
const SUPERVISOR_SCREEN = [
  "● The blueprint and the journey suite are ready on feat/web-ui-blueprint.", "",
  "  PR #378 merged at 10:42; CI is green on the rebase.", "",
  "HUMAN: Open the PR against main now, or wait for the Singapore deploy?", "", "> ",
].join("\n");

function rebased(value, now) {
  const shift = now - HOME.generated_at_ms;
  const walk = (node, key) => {
    if (Array.isArray(node)) return node.map((e) => walk(e, null));
    if (node !== null && typeof node === "object") return Object.fromEntries(Object.entries(node).map(([k, v]) => [k, walk(v, k)]));
    return typeof node === "number" && key?.endsWith("_ms") && node > 1e12 ? node + shift : node;
  };
  return walk(value, null);
}

const homeVariant = (scenario, state) => (scenario !== "local-operator" && state?.n199Lost ? `${scenario}-n199-lost` : scenario);
function home(now, scenario, state) {
  const data = rebased(HOME.answers[homeVariant(scenario, state)], now);
  if (state?.upgradeCommitted) {
    data.upgrade = {
      ...(data.upgrade ?? { nodes: [] }),
      last: {
        kind: "committed",
        update_id: "upd-e2e-align",
        version: "v0.1.1578-f3227bc2",
        at_ms: now - 60_000,
      },
    };
  }
  return data;
}

const judgement = ({ state, reason, screen = null, needsHuman = null, attention = false, attentionReason = null }) => ({
  state, confidence: 0.86, judge: "jev", reason, based_on_seq: 412, ambiguity: "turn_stopped_idle",
  rules_state: state, probabilities: { WORKING: 0.04, WAITING: 0.86, BLOCKED: 0.06, COMPLETED: 0.02, UNKNOWN: 0.02 },
  needs_human: needsHuman, stuck: 0.08, latency_ms: 840, attention, attention_reason: attentionReason,
  evidence: { screen_tail: screen, task: "Land the web UI blueprint", turn_ended: true }, fingerprint: "3f2c9a1e",
});

function agents(now, scenario) {
  const base = (f) => ({ live: true, watched: true, ended_at_ms: null, mission_name: "Spawn self-iteration", ...f });
  const supervisor = base({
    session_id: SUPERVISOR, agent_id: "agent_supervisor", role: "supervisor", engine: "claude", execution_id: "exec_supervisor_7",
    started_at_ms: now - 5 * HOUR, state: "WAITING", state_since_ms: now - 4 * MIN, judged_at_ms: now - 40_000, task: null, task_title: null,
    label: "Supervisor · mission #4 · waits for its owner's answer", delivered_task: null,
    activity: {
      current_tool: null, current_tool_summary: null, jobs: [], last_event_name: "turn.stopped",
      last_event_at_ms: now - 4 * MIN, turn_open: false, turn_at_ms: now - 4 * MIN, event_count: 1_284, tool_calls: 311, executions: 3,
    },
    judgement: judgement({ state: "WAITING", reason: "WAITING_FOR_USER_INPUT", screen: SUPERVISOR_SCREEN, needsHuman: 0.82, attention: true,
      attentionReason: "It asks its owner whether to open the PR now" }),
    status: { kind: "needs_owner", since_ms: now - 4 * MIN, ask: { what: "question", text: null } },
  });
  const worker = base({
    session_id: WORKER, agent_id: "agent_worker_7", role: "worker", engine: "codex", execution_id: "exec_worker_7_2",
    started_at_ms: now - 2 * HOUR, state: "WORKING", state_since_ms: now - 22 * MIN, judged_at_ms: now - 25_000, task: "task 812",
    label: "Worker on n252 · task #812 · Hardware sampler keeps memory exact", task_title: "Hardware sampler keeps memory exact",
    delivered_task: { id: 812, may_reassign: true },
    activity: {
      current_tool: "Bash", current_tool_summary: "cargo test -p spawn-cli hardware", jobs: [],
      last_event_name: "tool.started", last_event_at_ms: now - 30_000, turn_open: true, turn_at_ms: now - 22 * MIN, event_count: 402, tool_calls: 96, executions: 2,
    },
    judgement: judgement({ state: "WORKING", reason: "TOOL_RUNNING" }),
    status: { kind: "working", since_ms: now - 22 * MIN },
  });
  if (scenario !== "local-operator") return [supervisor, worker];
  return [supervisor, worker, {
    ...worker, session_id: PROMPTED, agent_id: "agent_worker_9", execution_id: "exec_worker_9_1",
    label: "Worker on mac24 · task #815 · asks to run a command", task: "task 815", task_title: "Rebuild the web bundle", state: "WAITING",
    activity: { ...worker.activity, current_tool: "Bash", current_tool_summary: "pnpm --dir web run build" },
    judgement: judgement({ state: "WAITING", reason: "WAITING_FOR_USER_PERMISSION", needsHuman: 0.9 }),
    status: { kind: "needs_owner", since_ms: now - 2 * MIN, ask: { what: "permission" } },
    delivered_task: { id: 815, may_reassign: true },
  }];
}

function fleet(now, scenario, state) {
  const list = agents(now, scenario);
  return {
    generated_at_ms: now, agents: list,
    health: {
      generated_at_ms: now, agents_total: list.length, live: list.length,
      by_state: { WORKING: list.filter((a) => a.state === "WORKING").length, WAITING: list.filter((a) => a.state === "WAITING").length, BLOCKED: 0, COMPLETED: 0, UNKNOWN: 0 },
      last_hour: { judgements: 128, by_judge: { rules: 92, jev: 36 }, judge_unavailable: 0, model_latency_p50_ms: 840, disagreements: 2, tool_calls: 412, failures: 1 },
      ladder_24h: { rules: 1_820, model: 410, dispatcher: 22, supervisor: 6, human: 2, liveness: 0 },
      agent_hours_24h: 31.5, human_per_agent_hour: 0.06, workspace_backend: "d6",
      disk: [
        { label: "workspace", path: "/data/spawn/ws", free_bytes: 412 * GIB, warn_bytes: 40 * GIB, floor_bytes: 10 * GIB },
        { label: "tmpdir", path: "/data/tmp", free_bytes: 96 * GIB, warn_bytes: 8 * GIB, floor_bytes: 2 * GIB },
      ],
    },
    nodes: rebased(HOME.nodes[homeVariant(scenario, state)], now),
  };
}

const overview = (now, scenario) => ({
  generated_at_ms: now, rsi: null,
  sessions: agents(now, scenario).map((a, i) => ({
    session_id: a.session_id, agent_id: a.agent_id, state: a.state.toLowerCase(), session_seq: 412 - i * 37, recorded_at_ms: a.judged_at_ms,
    observation: { state: a.state, reason: a.judgement.reason, based_on_seq: 412 - i * 37, confidence: 0.86, judge: "jev" },
  })),
});

function attention(now, scenario) {
  const [sup] = agents(now, scenario);
  return {
    generated_at_ms: now, pending: [], told: [], on_own_jobs: [], holds: [], warnings: [],
    supervisor: {
      session_id: sup.session_id, agent_id: sup.agent_id, label: sup.label, task_title: null, mission_name: sup.mission_name,
      live: true, execution_id: sup.execution_id, end_cause: null, busy: false, turn_ended: true, question: null, for_owner: [],
      judgement: {
        state: "WAITING", needs_human: 0.82, stuck: 0.08, ambiguity: "turn_stopped_idle", confidence: 0.86, judge: "jev",
        attention: true, attention_reason: "It asks its owner whether to open the PR now", judged_at_ms: now - 40_000, current: true,
      },
    },
  };
}

function approvals(now, scenario) {
  const items = [{
    id: `${SUPERVISOR}:8c1d0e44a2b9f310`, kind: "attention", session_id: SUPERVISOR, agent_id: "agent_supervisor", backend: "herdr",
    label: "WAITING_FOR_USER_INPUT", summary: null, excerpt: "", options: [],
    judgement: { state: "WAITING", needs_human: 0.82, attention: true, reason: "WAITING_FOR_USER_INPUT" }, detected_at_ms: now - 4 * MIN,
  }];
  if (scenario === "local-operator") {
    items.push({
      id: `${PROMPTED}:51aa09c3e7d2b6f8`, kind: "permission", session_id: PROMPTED, agent_id: "agent_worker_9", backend: "herdr",
      label: "Allow Bash: pnpm --dir web run build", summary: "Do you want to allow this command?",
      excerpt: "Bash command\n  pnpm --dir web run build\n\n❯ Allow once\n  Always allow\n  Deny",
      options: [
        { id: "allow", label: "Allow once", keys: ["enter"], text: null, danger: false, action: "allow" },
        { id: "deny", label: "Deny", keys: ["escape"], text: null, danger: false, action: "deny" },
      ],
      judgement: { state: "WAITING", needs_human: 0.9, attention: true, reason: "WAITING_FOR_USER_PERMISSION" }, detected_at_ms: now - 2 * MIN,
    });
  }
  return { generated_at_ms: now, items, warnings: [] };
}

function pane(now, scenario, session) {
  if (scenario !== "local-operator") return { live: false, terminal: null, session_id: session, captured_at_ms: 0, text: "" };
  const text = session === PROMPTED
    ? "Bash command\n  pnpm --dir web run build\n\nDo you want to proceed?\n❯ Allow once\n  Always allow\n  Deny\n"
    : SUPERVISOR_SCREEN;
  return { live: true, terminal: `w1:p${session.length}`, session_id: session, captured_at_ms: now, text };
}

function judgements(now, scenario, session) {
  const agent = agents(now, scenario).find((e) => e.session_id === session);
  return agent ? [0, 1, 2].map((i) => ({ session_seq: 412 - i * 9, recorded_at_ms: now - 40_000 - i * 3 * MIN, observation: { ...agent.judgement, based_on_seq: 412 - i * 9 } })) : [];
}

const commands = (now) => [{
  command_id: 9_041, principal: "human", action: "input", text: "Rebase onto main once #378 lands.", state: "done", succeeded: true, error: null,
  created_at_ms: now - 50 * MIN, finished_at_ms: now - 50 * MIN + 1_200, waiting: false,
  message: { state: "answered", typed_at_ms: now - 50 * MIN + 900, taken_at_ms: now - 49 * MIN, answered_at_ms: now - 47 * MIN, taken: 1 },
}];

function session(now, scenario, id, after, limit) {
  const agent = agents(now, scenario).find((e) => e.session_id === id) ?? agents(now, scenario)[0];
  const latest = 412;
  const kinds = ["tool.started", "tool.finished", "message.received", "turn.stopped"];
  const timeline = [];
  for (let seq = Math.max(after + 1, latest - 40); seq <= Math.min(latest, after + limit); seq += 1) {
    const name = kinds[seq % kinds.length];
    timeline.push({
      session_seq: seq, event_id: 50_000 + seq, execution_id: agent.execution_id, source: "bridge", event_name: name,
      detail: name.startsWith("tool") ? { tool_name: "Bash", tool_use_id: `toolu_${seq >> 2}`, input: { command: "cargo test" } } : {},
      recorded_at_ms: now - (latest - seq) * 20_000,
    });
  }
  return {
    session_id: agent.session_id, agent_id: agent.agent_id, session_seq: latest, open_tools: [], timeline,
    state: { observation: { state: agent.state, reason: agent.judgement.reason, based_on_seq: latest, confidence: 0.86, judge: "jev" }, session_seq: latest },
    executions: [{ execution_id: agent.execution_id, engine: agent.engine, started_at_ms: agent.started_at_ms, ended_at_ms: null, cause: null, exit_code: null, exit_reported: false,
      duration_ms: null, restart_of: null }],
    freshness: { last_session_seq: latest, last_event_id: 50_000 + latest, last_event_at_ms: now - 20_000, event_count: latest },
  };
}

const missions = (now, summary) => ({
  generated_at_ms: now, residents: [], holds: [],
  missions: [{
    id: 4, text: "Spawn self-iteration: every landing makes the next one cheaper", mission_name: "Spawn self-iteration", origin: "owner",
    sources: ["thinkseek/spawn"], state: "open", summary: "3 objectives open, 41 met", gate: "rsi/scenarios/check-on-landing.sh", accept: "gate",
    created_at_ms: now - 40 * 24 * HOUR, updated_at_ms: now - 30 * MIN, halted: null,
    tasks: summary ? [] : [{ id: 812, state: "in_progress", kind: "objective", agent_id: "agent_worker_7", session_id: WORKER, objective: 233,
      label: "task #812 · Hardware sampler keeps memory exact", created_at_ms: now - 2 * HOUR, updated_at_ms: now - 22 * MIN, revisions: 0 }],
  }],
});

function feature(now, id, title, kind, parent, state, extra = {}) {
  const implemented = state !== "planned";
  const commit = "e595b459".padEnd(40, "0");
  const single_truth = extra.single_truth ?? (
    state === "live" ? { kind: "live", commit, proof_hash: `sha256:${"a".repeat(64)}`, deploy_event: 90_300 }
      : state === "verified" ? { kind: "verified", commit, proof_hash: `sha256:${"b".repeat(64)}` }
        : state === "implemented" ? { kind: "unproven", reason: "awaiting cryptographic chain proof" } : { kind: "undefined" }
  );
  return {
    id, title, title_zh: extra.title_zh ?? null, summary: extra.summary ?? `${title}.`, summary_zh: extra.summary_zh ?? null,
    parent, kind, tags: extra.tags ?? [], files: extra.files ?? [], relations: extra.relations ?? [],
    state, implemented, verified: state === "verified" || state === "live", live: state === "live", complete: state === "live",
    single_truth, objectives: extra.objectives ?? [],
    objective_rows: (extra.objectives ?? []).map((o) => ({ id: o, title: `Objective ${o}`, status: "met" })),
    sources: [], owner: extra.owner ?? null, last_owner: null, unowned: false, blocked: null, gaps: [],
    evidence: {
      tasks_total: implemented ? 1 : 0, tasks: [], verifications: [], deploy: null, last_deploy: null,
      landings: implemented ? [{ objective: null, task: 800, kind: "gate", at_ms: now - 3 * 24 * HOUR, event: 90_100, commit: "e595b459", base: "163aba18" }] : [],
      newest_landing_at_ms: implemented ? now - 3 * 24 * HOUR : null,
    },
  };
}

function featureMap(now, state) {
  const rel = (kind, target, label = null) => ({ kind, target, label });
  const F = (...a) => feature(now, ...a);
  const features = state.denseMap
    ? Array.from({ length: 57 }, (_, i) => {
      const parent = i < 10 ? null : `branch-${i % 10}`;
      const f = F(`branch-${i}`, `Branch ${i}`, parent ? "capability" : "domain", parent, "implemented");
      if (i === 0) f.derives_from = ["intent-0"];
      return f;
    })
    : [
      F("domain-dashboard-web", "Observer HTTP API & Web Dashboard", "domain", null, "live", { title_zh: "观测 HTTP API 与 Web 控制台" }),
      F("cap-web-shell-design-system", "Web Shell, Routing & Design System", "capability", "domain-dashboard-web", "live", { title_zh: "Web 外壳、路由与设计系统" }),
      F("cap-web-fleet-board", "Fleet Board & Agent Detail", "capability", "domain-dashboard-web", "verified", { title_zh: "机群看板与 Agent 详情", relations: [rel("depends_on", "cap-mission-dispatch"),
        rel("depends_on", "cap-web-shell-design-system")] }),
      F("slice-quick-reply", "Reply in place to an agent that waits", "slice", "cap-web-fleet-board", "implemented", { relations: [rel("depends_on", "cap-event-log", "commands are records")] }),
      F("cap-feature-map-status", "Capability Status Feature Map", "capability", "domain-dashboard-web", "live", { title_zh: "能力状态地图" }),
      F("t559u-slice-a-mindmap", "Interactive Feature Mind Map", "slice", "cap-feature-map-status", "live", { relations: [rel("relates_to", "cap-web-shell-design-system")] }),
      F(DEEP_CHILD, DEEP_CHILD_TITLE, "slice", "t559u-slice-a-mindmap", "implemented", {
        relations: [rel("depends_on", "cap-web-shell-design-system"), rel("verifies", "cap-web-fleet-board", "same drawer rules")],
        owner: { task: 818, agent_id: "agent_worker_7", session_id: WORKER, kind: "objective", state: "in_progress", since_ms: now - HOUR },
      }),
      F("domain-missions-fleet", "Missions, Fleet Dispatch & Gates", "domain", null, "live", { title_zh: "任务编排、调度与门禁" }),
      F("cap-mission-dispatch", "Mission Dispatch & Landing Gates", "capability", "domain-missions-fleet", "live"),
      F("cap-node-registry", "Node Registry & Hardware Telemetry", "capability", "domain-missions-fleet", "verified", { relations: [rel("relates_to", "cap-web-fleet-board")] }),
      F("slice-hardware-sampler", "One-minute hardware sampler", "slice", "cap-node-registry", "implemented", { relations: [rel("depends_on", "cap-event-log")] }),
      F("domain-storage-postgres", "PostgreSQL Event Store", "domain", null, "live"),
      F("cap-event-log", "Append-only Event Log", "capability", "domain-storage-postgres", "live"),
      F("cap-retention-planner", "Retention Planner", "capability", "domain-storage-postgres", "planned"),
    ];
  const count = (fn) => features.filter(fn).length;
  const deploy = { event: 90_300, at_ms: now - 2 * 24 * HOUR, ok: true, head: "e595b459", by: "deploy", reason: null };
  return {
    generated_at_ms: now, deploy, live_anchor: deploy,
    cairn_proof: {
      verified_ok: true, units: 21, ops_count: 140, unit_names: ["l0_budget", "lease_fence"],
      kernels_ok: 21, kernels_total: 21, kernels: [],
    },
    i18n: { zh_cached: 6, zh_total: features.length, zh_pending: 0, translator_configured: false },
    missions: [{
      id: 4, text: "Spawn self-iteration: every landing makes the next one cheaper", text_zh: "Spawn 自迭代：每次落地都让下一次更便宜",
      state: "open", halted: null, baseline: "e595b459", sources: ["thinkseek/spawn"], gate: "rsi/scenarios/check-on-landing.sh", accept: "gate",
      resident: { name: "integrator", session_id: SUPERVISOR, state: "running" },
      backlog: "rsi/backlog", backlog_mode: "local", backlog_configured_path: null, backlog_error: null, source: null,
      mapping: { kind: "file", path: "docs/feature-map/registry.json", error: null },
      blocker: state.blocker ? { kind: "main_red", reason: "check-web failed on main", event: 90_412, at_ms: now - 12 * MIN, task: null, agent_id: null, session_id: null,
        scenario: "check-web" } : null,
      counts: {
        features: features.length, planned: count((f) => f.state === "planned"), implemented: count((f) => f.state === "implemented"),
        verified: count((f) => f.state === "verified"), live: count((f) => f.state === "live"), blocked: 0, unowned: 0, complete: count((f) => f.complete),
      },
      graph: {
        relations_total: features.reduce((s, f) => s + f.relations.length, 0), files_indexed: 0, shared_files: {},
        hierarchy_roots: features.filter((f) => !f.parent).map((f) => f.id), single_truth_root_proof_hash: null,
        single_truth_counts: {
          undefined: count((f) => f.single_truth.kind === "undefined"), unproven: count((f) => f.single_truth.kind === "unproven"),
          verified: count((f) => f.single_truth.kind === "verified"), live: count((f) => f.single_truth.kind === "live"),
          unverified_live_drift: count((f) => f.single_truth.kind === "unverified_live_drift"),
        },
      },
      features,
      intent: state.denseMap ? Array.from({ length: 6 }, (_, i) => ({ id: `intent-${i}`, statement: `Long product outcome statement for the capability map ${i}` })) : [],
      unmapped: state.denseMap ? Array.from({ length: 187 }, (_, i) => ({ id: i + 1 })) : [],
    }, {
      id: 7, text: "Oge Ashen Bell: gothic action-RPG showcase factory", text_zh: "Oge Ashen Bell · 灰烬钟楼",
      state: "open", halted: null, baseline: "e595b459", sources: ["thinkseek/oge-games"], gate: "scripts/check.sh", accept: "gate",
      resident: null, backlog: null, backlog_mode: "local", backlog_configured_path: null, backlog_error: null, source: null,
      mapping: { kind: "none", path: null, error: null }, blocker: null,
      counts: { features: 0, planned: 0, implemented: 0, verified: 0, live: 0, blocked: 0, unowned: 0, complete: 0 },
      graph: {
        relations_total: 0, files_indexed: 0, shared_files: {}, hierarchy_roots: [], single_truth_root_proof_hash: null,
        single_truth_counts: { undefined: 0, unproven: 0, verified: 0, live: 0, unverified_live_drift: 0 },
      },
      features: [], intent: [], unmapped: [],
    }],
  };
}

function hardwareNodes(now) {
  const base = {
    state: "live", load1: null, cpu_pct: null, mem_total_bytes: null, mem_available_bytes: null, mem_used_bytes: null, mem_used_pct: null,
    disk_total_bytes: null, disk_free_bytes: null, tmpfs_free_mb: null, tmpfs_total_mb: null, gpu: null, power: null, build_sha: null, node_version: null,
  };
  return [
    { ...base, name: "mac24", kind: "control-plane", schedulable: false, arch: "aarch64", os: "macos 26.2", labels: ["control-plane"], cores: 12, load1: 2.41, cpu_pct: 21.4,
      mem_total_bytes: 24 * GIB, mem_available_bytes: 9.5 * GIB, mem_used_bytes: 14.5 * GIB, mem_used_pct: 60.4, disk_total_bytes: 1_000 * GIB, disk_free_bytes: 412 * GIB, power: { on_ac: true,
      battery_pct: 100, charging: false, remaining_mins: null }, build_sha: "e595b459a1c2", node_version: "0.0.9", last_seen_ms: now - 20_000, samples_count: 1_440 },
    { ...base, name: "n252", kind: "node-v1", schedulable: true, arch: "x86_64", os: "linux 6.8", labels: ["gpu", "build"], cores: 64, load1: 18.2, cpu_pct: 37.9, mem_total_bytes: 512 * GIB,
      mem_available_bytes: 301 * GIB, mem_used_bytes: 211 * GIB, mem_used_pct: 41.2, disk_total_bytes: 3_600 * GIB, disk_free_bytes: 1_900 * GIB, tmpfs_free_mb: 60_000, tmpfs_total_mb: 64_000,
      gpu: [{ name: "NVIDIA GeForce RTX 4090", memory_mb: 24_564 }], build_sha: "e595b459a1c2", node_version: "0.0.9", last_seen_ms: now - 30_000, samples_count: 1_438 },
    { ...base, name: "n199", kind: "node-v1", schedulable: true, arch: "x86_64", os: "linux 6.8", labels: ["build"], cores: 64, last_seen_ms: now - 50_000, samples_count: 0 },
  ];
}

function hardware(now, window, node) {
  const span = WINDOW_MS[window] ?? WINDOW_MS["24h"];
  const step = Math.round(span / 60);
  const all = hardwareNodes(now);
  const chosen = node && node !== "all" ? all.filter((e) => e.name === node) : all;
  const sampled = chosen.filter((e) => e.cpu_pct !== null);
  const sum = (xs, fn) => xs.reduce((s, e) => s + fn(e), 0);
  const series = Array.from({ length: 60 }, (_, i) => {
    const wave = Math.sin(i / 6);
    const cpu = sampled.length ? sum(sampled, (e) => e.cpu_pct) / sampled.length + wave * 6 : null;
    const memTotal = sum(sampled, (e) => e.mem_total_bytes ?? 0);
    const memUsed = sum(sampled, (e) => e.mem_used_bytes ?? 0) * (1 + wave * 0.02);
    const tokens = 40_000 + Math.round((1 + wave) * 30_000);
    return {
      at_ms: now - span + i * step, cpu_pct: cpu === null ? null : Math.round(cpu * 10) / 10, load1: sampled.length ? 9 + wave * 2 : null,
      mem_used_pct: memTotal > 0 ? Math.round((memUsed / memTotal) * 1000) / 10 : null,
      mem_used_bytes: memTotal > 0 ? memUsed : null, mem_total_bytes: memTotal > 0 ? memTotal : null,
      tokens, input_tokens: Math.round(tokens * 0.7), output_tokens: Math.round(tokens * 0.1), cache_tokens: Math.round(tokens * 0.2), usd: tokens * 0.000004, samples: sampled.length,
    };
  });
  const [memTotal, memUsed, tokens] = [sum(chosen, (e) => e.mem_total_bytes ?? 0), sum(chosen, (e) => e.mem_used_bytes ?? 0), sum(series, (p) => p.tokens)];
  const [cpus, mems] = [series.map((p) => p.cpu_pct).filter((v) => v !== null), series.map((p) => p.mem_used_pct).filter((v) => v !== null)];
  const avg = (xs) => (xs.length ? sum(xs, (x) => x) / xs.length : null);
  return {
    generated_at_ms: now, window: WINDOW_MS[window] ? window : "24h", since_ms: now - span, until_ms: now, step_ms: step,
    selected_node: node && node !== "all" ? node : null, tokens_scope: "fleet", nodes: all, series,
    summary: {
      current_cpu_pct: cpus.at(-1) ?? null, avg_cpu_pct: avg(cpus), peak_cpu_pct: cpus.length ? Math.max(...cpus) : null,
      current_mem_used_pct: memTotal > 0 ? Math.round((memUsed / memTotal) * 1000) / 10 : null,
      avg_mem_used_pct: avg(mems), peak_mem_used_pct: mems.length ? Math.max(...mems) : null,
      total_tokens: tokens, input_tokens: Math.round(tokens * 0.7), output_tokens: Math.round(tokens * 0.1), cache_tokens: Math.round(tokens * 0.2),
      total_usd: tokens * 0.000004, live_nodes: chosen.filter((e) => e.state === "live").length, total_nodes: chosen.length,
      total_cores: sum(chosen, (e) => e.cores ?? 0), total_mem_bytes: memTotal, used_mem_bytes: memUsed,
    },
  };
}

const authSession = (scenario) => {
  const ro = scenario === "remote-readonly";
  return { authenticated: true, principal: ro ? "readonly_viewer" : "local_owner", role: ro ? "viewer" : "operator", can_mutate: !ro, persistent: false, expires_at_ms: null, cookie_bound: false,
    device: null };
};

const devices = (now) => ({
  devices: [
    { id: "dev_7f3a", label: "MacBook · Chrome", role: "operator", user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0) Chrome/158.0", created_at_ms: now - 9 * 24 * HOUR,
      last_seen_at_ms: now - 3 * MIN, revoked_at_ms: null, is_current: false },
    { id: "dev_91c2", label: "iPhone · Safari", role: "viewer", user_agent: "Mozilla/5.0 (iPhone; CPU iPhone OS 19_0 like Mac OS X) Safari/605.1", created_at_ms: now - 4 * 24 * HOUR,
      last_seen_at_ms: now - 2 * HOUR, revoked_at_ms: null, is_current: false },
  ],
});

function observeSnapshot(address, marker = OBSERVE_UNDERLAY_MARKER) {
  const isExt = address === OBSERVE_EXT_ADDRESS;
  const rows = isExt ? 24 : 32;
  const padded = [`spawn observe fixture (Track 2B / #452) ${address}`, `${marker} 快照底图 · snapshot underlay`, "ready: the Live xterm layer overlays this snapshot"];
  while (padded.length < rows) padded.push("");
  return {
    address, cols: isExt ? 80 : 160, rows, live_state: { state: "live", pid: isExt ? 4031 : 4614 },
    title: isExt ? "observe-ext-shell-403" : "observe-shell-452",
    fidelity: { fidelity: "styled_vt", cursor: { row: 2, col: 0 }, alt_screen: false, styled_lines: padded },
    plain_lines: padded, agent: isExt ? null : "claude", agent_status: "idle", rule: null, blocker_visible: false, choices: [],
    guard: isExt ? "0x4030000000000001" : "0x4520000000000001",
  };
}

const observeEventsReport = (address, now) => ({
  address, engine: null, session: null, fidelity: "screen_only", process_tree: null, latest_key: null, cursor_reset: false, count: 0, truncated: false, events: [],
  summary: {
    health: { health: "healthy" }, discovery_status: { status: "no_live_pid" }, sources_observed: [], in_flight_tools: [],
    turn_count: 0, tool_call_count: 0, tool_error_count: 0, error_count: 0, blocked_count: 0,
    usage_totals: { last_model: null, input_tokens: 0, output_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0 },
    first_event_at_ms: now - 60_000, last_event_at_ms: now, last_tool_name: null, last_error: null,
  },
});

function observeAnswer(scenario, url, now) {
  const path = url.pathname;
  const isSwitch = scenario === OBSERVE_SWITCH_SCENARIO;
  if (!isSwitch && scenario !== OBSERVE_ADDRESS && scenario !== OBSERVE_EXT_ADDRESS) return undefined;
  if (path === "/api/agents") {
    if (!isSwitch) return { agents: [], count: 0 };
    return {
      count: 3,
      agents: [
        { address: "n252/proc-712", machine: "n252", name: "proc-712", origin: { kind: "external" }, state: { state: "live", pid: 712 },
          cwd: "/work", title: "Review build", argv: [], labels: { "spawn.control": "observe_only", "spawn.source": "t3_code" },
          cols: 80, rows: 24, agent: "codex", agent_status: "working", current_activity: "cargo test", turn: 1, keep: false },
        { address: OBSERVE_EXT_ADDRESS, machine: null, name: "external-ext-403", origin: { kind: "external" }, state: { state: "live", pid: 4031 }, cwd: "/data01/external-ext",
          title: "external-menu", argv: ["python3", "external_menu.py"], labels: {}, cols: 80, rows: 24, agent: null, agent_status: "blocked", turn: 0, keep: true },
        { address: OBSERVE_ADDRESS, machine: null, name: "observe-shell-452", origin: { kind: "spawn_managed", owner_session: "sess-observe-switch-452", terminal_name: "observe-452",
          workspace: "/data01/observe-452" }, state: { state: "live", pid: 4614 }, cwd: "/data01/observe-452", title: "observe-shell-452", argv: ["bash"],
          labels: { spawn_owner: "sess-observe-switch-452", spawn_terminal: "observe-452" }, cols: 160, rows: 32, agent: "claude", agent_status: "idle", turn: 12, keep: false },
      ],
    };
  }
  const addresses = isSwitch ? [OBSERVE_EXT_ADDRESS, OBSERVE_ADDRESS, "n252/proc-712"] : [scenario === OBSERVE_ADDRESS ? OBSERVE_ADDRESS : OBSERVE_EXT_ADDRESS];
  for (const addr of addresses) {
    const enc = encodeURIComponent(addr);
    if (path === `/api/agents/${enc}/snapshot`) return observeSnapshot(addr, isSwitch && addr === OBSERVE_EXT_ADDRESS ? OBSERVE_EXT_UNDERLAY_MARKER : OBSERVE_UNDERLAY_MARKER);
    if (path === `/api/agents/${enc}/events`) return observeEventsReport(addr, now);
    if (path === `/api/agents/${enc}/queue`) return { address: addr, count: 0, queued_count: 0, items: [] };
  }
  return undefined;
}

const costEntry = (usd, input) => ({ usd, tokens: { input, output: Math.round(input / 9), cache_write: Math.round(input / 4), cache_read: input * 3 }, unpriced_tokens: 0 });

function cost(now, window, missionRaw = null) {
  const span = window === "7d" ? 7 * 24 * HOUR : 24 * HOUR;
  const step = Math.round(span / 24);
  const mid = missionRaw && /^\d+$/.test(missionRaw) && Number(missionRaw) > 0 ? Number(missionRaw) : null;
  const keep = (rows, key) => (mid !== null ? rows.filter((r) => r[key] === mid) : rows);
  const missions = keep([{ mission: 4, name: "Spawn self-iteration", ...costEntry(41.27, 3_200_000), landed: 3, usd_per_landing: 13.76 }], "mission");
  const tasks = keep([
    { task: 812, mission: 4, label: "task #812 · Hardware sampler keeps memory exact", ...costEntry(12.1, 900_000) },
    { task: 815, mission: 4, label: "task #815 · Rebuild the web bundle", ...costEntry(4.02, 300_000) },
  ], "mission");
  const budgets = keep([{ mission: 4, budget_usd: 120, spent_usd: 41.27 }], "mission");
  const empty = mid !== null && missions.length === 0;
  return {
    window: window === "7d" ? "7d" : "24h", ...(mid !== null ? { mission: mid } : {}),
    since_ms: now - span, until_ms: now, total: empty ? costEntry(0, 0) : costEntry(41.27, 3_200_000),
    models: empty ? [] : [{ model: "claude-opus-5-5", ...costEntry(33.9, 2_400_000) }, { model: "gpt-6.2-sol", ...costEntry(7.37, 800_000) }],
    missions, tasks, budgets,
    agents: empty ? [] : [{ agent: "agent_supervisor", ...costEntry(25.15, 2_000_000) }, { agent: "agent_worker_7", ...costEntry(16.12, 1_200_000) }],
    executions: empty ? [] : [{ execution: "exec_worker_7_2", agent: "agent_worker_7", task: 812, ...costEntry(12.1, 900_000), models: [{ model: "gpt-6.2-sol", ...costEntry(12.1, 900_000) }] }],
    counted_since_ms: now - 40 * 24 * HOUR, landed: empty ? 0 : 3, usd_per_landing: empty ? null : 13.76,
    previous: { total: empty ? costEntry(0, 0) : costEntry(37.8, 2_900_000), since_ms: now - 2 * span, until_ms: now - span, landed: empty ? 0 : 2, usd_per_landing: empty ? null : 18.9 },
    trend: Array.from({ length: 24 }, (_, i) => ({ since_ms: now - span + i * step, usd: empty ? 0 : Math.round((1.2 + Math.sin(i / 3)) * 100) / 100 + 0.6, unpriced_tokens: 0 })),
    trend_step_ms: step,
    node_usage: {
      total: { usd: 38.65, messages: 84, tokens: { input: 129_000, output: 17_700, cache_write: 0, cache_read: 415_300 }, unpriced_tokens: 12_500, deduped_tokens: 180_000 },
      by_node: [
        { node: "mac24", status: "reported", last_recorded_at_ms: now - 60_000, messages: 18, tokens: { input: 16_000, output: 2_400, cache_write: 0, cache_read: 64_000 }, usd: 3.65, deduped_tokens: 0, sources: ["agy", "claude"] },
        { node: "n252", status: "stale", last_recorded_at_ms: now - 2 * HOUR, messages: 8, tokens: { input: 8_000, output: 1_200, cache_write: 0, cache_read: 34_000 }, usd: 1.2, deduped_tokens: 0, sources: ["t3"] },
        { node: "n199", status: "no_collector", last_recorded_at_ms: null, messages: 0, tokens: { input: 0, output: 0, cache_write: 0, cache_read: 0 }, usd: 0, deduped_tokens: 0, sources: [] },
        { node: "desktop", status: "unreachable", last_recorded_at_ms: null, messages: 0, tokens: { input: 0, output: 0, cache_write: 0, cache_read: 0 }, usd: 0, deduped_tokens: 0, sources: [] },
        { node: "vultr-astergate", status: "reported", last_recorded_at_ms: now - 60_000, messages: 0, tokens: { input: 0, output: 0, cache_write: 0, cache_read: 0 }, usd: 0, deduped_tokens: 180_000, sources: ["astergate", "astergate_ext"] },
      ],
      by_model: [
        { source: "agy", model: "gemini-4-neon-high", tier: "fixed_subscription", messages: 10, tokens: { input: 20_000, output: 3_000, cache_write: 0, cache_read: 80_000 }, usd: 14.2, unpriced_tokens: 0 },
        { source: "agy", model: "gemini-pro-orchestrator-neon", tier: "fixed_subscription", messages: 6, tokens: { input: 12_000, output: 2_000, cache_write: 0, cache_read: 40_000 }, usd: 9.1, unpriced_tokens: 0 },
        { source: "codex", model: "gpt-6.3-astra", tier: "fixed_subscription", messages: 5, tokens: { input: 8_000, output: 1_200, cache_write: 0, cache_read: 16_000 }, usd: 6.4, unpriced_tokens: 0 },
        { source: "claude", model: "deepseek-v4p1-flash-1214-ultrafast", tier: "payg_api", messages: 18, tokens: { input: 16_000, output: 2_400, cache_write: 0, cache_read: 64_000 }, usd: 4.85, unpriced_tokens: 0 },
        { source: "t3", model: "deepseek-v4-1-flash-261214", tier: "payg_api", messages: 9, tokens: { input: 10_000, output: 1_500, cache_write: 0, cache_read: 30_000 }, usd: 2.3, unpriced_tokens: 0 },
        { source: "t3", model: "qwen4-max", tier: "payg_api", messages: 4, tokens: { input: 6_000, output: 800, cache_write: 0, cache_read: 12_000 }, usd: 1.1, unpriced_tokens: 0 },
        { source: "claude", model: "glm-5-4-261123", tier: "payg_api", messages: 3, tokens: { input: 5_000, output: 600, cache_write: 0, cache_read: 10_000 }, usd: 0.7, unpriced_tokens: 0 },
        { source: "t3", model: "model_api/seed-serving-dev-test-20261128", tier: "internal_free", messages: 14, tokens: { input: 30_000, output: 4_000, cache_write: 0, cache_read: 120_000 }, usd: 0, unpriced_tokens: 0 },
        { source: "t3", model: "ark/kuka-t", tier: "internal_free", messages: 7, tokens: { input: 14_000, output: 1_000, cache_write: 0, cache_read: 40_000 }, usd: 0, unpriced_tokens: 0 },
        { source: "claude", model: "coze-2-2-turbo-261215", tier: "payg_api", messages: 8, tokens: { input: 8_000, output: 1_200, cache_write: 0, cache_read: 3_300 }, usd: null, unpriced_tokens: 12_500 },
        { source: "astergate_ext", model: "gpt-6.3-astra", tier: "external_key", messages: 4, tokens: { input: 40_000, output: 5_000, cache_write: 0, cache_read: 100_000 }, usd: 6.2, unpriced_tokens: 0 },
      ],
    },
    billing_tiers: {
      fixed_subscription: { tokens: { input: empty ? 0 : 2_400_000, output: empty ? 0 : 260_000, cache_write: 0, cache_read: 0 }, messages: 0, retail_equiv_usd: empty ? 0 : 33.9 },
      internal_free: { tokens: { input: mid === null ? 50_000 : 0, output: mid === null ? 4_000 : 0, cache_write: 0, cache_read: 0 }, messages: mid === null ? 8 : 0, usd: 0 },
      payg_api: { tokens: { input: mid === null ? 16_000 : 0, output: mid === null ? 2_400 : 0, cache_write: 0, cache_read: mid === null ? 64_000 : 0 }, messages: mid === null ? 18 : 0, estimated_usd: mid === null ? 4.85 : 0 },
      external_key: { tokens: { input: mid === null ? 40_000 : 0, output: mid === null ? 5_000 : 0, cache_write: 0, cache_read: mid === null ? 100_000 : 0 }, messages: mid === null ? 4 : 0, retail_equiv_usd: mid === null ? 6.2 : 0 },
      owner_cash_estimated_usd: mid === null ? 4.85 : 0,
    },
    ...(mid === null ? {
      roi_analysis: (() => {
        const rep = {
          health: { kind: "Watch", alerts: 1 },
          summary: "近 24h 研发线程消耗 320M token，产出 18 次 PR/提交，免费/低倍算力占 76%；可优化热点 1 项",
          matched_tokens: 320_000_000,
          threads_analyzed: 14,
          match_rate_pct: 96,
          total_merged_prs: 18,
          free_cheap_tokens: 243_200_000,
          scarce_tokens: 76_800_000,
          ark_weighted_tokens: 96_000_000,
          models: [
            { model: "Ark DS Flash (0.6×)", channel: "Ark Agent Plan", tier: { kind: "CheapPlan" }, multiplier_x10: 6, threads: 9, calls: 240, total_tokens: 220_000_000, ark_weighted_tokens: 80_000_000, share_pct: 69, ark_share_pct: 83, top_directions: "Spawn 平台主线 74% · Graft 26%", top_cases: [{ title: "feat(cost): Cost ROI panel", model: "Ark DS Flash", tokens: 32_000_000, calls: 42, role_tag: "编码", detail: "PR #1370" }] },
            { model: "Gemini Neon (5h)", channel: "AGY", tier: { kind: "ScarceQuota" }, multiplier_x10: 10, threads: 4, calls: 98, total_tokens: 76_800_000, ark_weighted_tokens: 0, share_pct: 24, ark_share_pct: 0, top_directions: "全站 UI 精修 100%", top_cases: [] },
            { model: "Kimi K3.2 Flash", channel: "Ark 直连", tier: { kind: "Free" }, multiplier_x10: 0, threads: 1, calls: 24, total_tokens: 23_200_000, ark_weighted_tokens: 0, share_pct: 7, ark_share_pct: 0, top_directions: "运维巡检 100%", top_cases: [] },
          ],
          directions: [
            { id: "spawn", label: "Spawn 平台主线", threads: 9, total_tokens: 220_000_000, free_cheap_tokens: 180_000_000, scarce_tokens: 40_000_000, ark_weighted_tokens: 80_000_000, merged_prs: 14, tokens_per_pr: 15_714_000, roi_tier: { kind: "High" }, model_mix: "Ark DS Flash 82% · Gemini Neon 18%", top_cases: [{ title: "fix(web): Cost ROI mobile", model: "Ark DS Flash", tokens: 24_000_000, calls: 30, role_tag: "编码", detail: "PR" }] },
            { id: "ui", label: "全站 UI 与视觉精修", threads: 5, total_tokens: 100_000_000, free_cheap_tokens: 63_200_000, scarce_tokens: 36_800_000, ark_weighted_tokens: 16_000_000, merged_prs: 4, tokens_per_pr: 25_000_000, roi_tier: { kind: "Medium" }, model_mix: "Gemini Neon 60% · Kimi K3.2 40%", top_cases: [] },
          ],
          archetypes: [
            { code: "code", label: "功能实现与修复", threads: 10, free_cheap_tokens: 190_000_000, scarce_tokens: 50_000_000, ark_weighted_tokens: 72_000_000, top_case: "Cost ROI" },
          ],
          marathons: [
            { title: "全站 UI 一致性与体验验收守护", direction: "全站 UI 与视觉精修", model: "Gemini Neon (5h)", total_tokens: 68_000_000, calls: 112, avg_ctx_k: 148, pct_over_200k: 24, human_msgs: 2, wake_msgs: 8, node: "n252" },
          ],
          gpt62: { total_threads: 0, total_raw_tokens: 0, total_ark_weighted: 0, micro_review_pct: 0, hard_p0_pct: 0, routine_misuse_pct: 0, cases: [] },
          model_bench: [],
          tool_bloat: [],
          actions: ["超长会话按里程碑切新会话，控制单轮上下文在 120k 以内"],
        };
        return {
          generated_at_ms: now - 5 * 60_000,
          analyzer_version: "cost-roi-v23",
          sources: ["n252"],
          health: rep.health,
          summary: rep.summary,
          daily_trend: [
            { day: "2027-01-01", matched_tokens: 280_000_000, free_pct: 72, gpt62_raw_tokens: 0, gpt62_misuse_pct: 0, marathons: 1, tool_bloat: 0, merged_prs: 15 },
            { day: "2027-01-02", matched_tokens: 320_000_000, free_pct: 76, gpt62_raw_tokens: 0, gpt62_misuse_pct: 0, marathons: 1, tool_bloat: 0, merged_prs: 18 },
          ],
          window_24h: rep,
          window_7d: rep,
        };
      })(),
    } : {}),
  };
}

function scorecardFixture(now) {
  const dayMs = 24 * HOUR;
  const isoDay = (offset) => new Date(now - offset * dayMs).toISOString().slice(0, 10);
  const dims = {
    throughput: { value: 1.4, n: 14, enough: true, better: "higher", previous: 1.1, trend: "better", landed: 14, open_hours: 240 },
    lead_time: { value: 1_920_000, n: 14, enough: true, better: "lower", previous: 2_400_000, trend: "better", p90: 4_800_000 },
    report_to_live: { value: 420_000, n: 12, enough: true, better: "lower", previous: 540_000, trend: "better", p90: 960_000, not_live: 2 },
    first_pass: { value: 0.78, n: 14, enough: true, better: "higher", previous: 0.71, trend: "better", first_pass: 11 },
    rework: { value: 0.21, n: 14, enough: true, better: "lower", previous: 0.28, trend: "better", send_backs: 3, by_verdict: { rejected: 2, conflict: 1 } },
    autonomy: { value: 0.06, n: 14, enough: true, better: "lower", previous: 0.09, trend: "better", interventions: 2, by_kind: { command: 2 } },
    reliability: { value: 0.03, n: 14, enough: true, better: "lower", previous: 0.05, trend: "better", events: 1, by_kind: { host_fault: 1 } },
    cost: { value: 12.4, n: 14, enough: true, better: "lower", previous: 14.1, trend: "better", tokens: 3_200_000, gate_ms: 840_000, gate_ms_per_landed: 60_000,
      by_model: { "claude-opus-5-5": { tokens: 2_400_000, per_landed: 171_428 } } },
    gate_time: { value: 60_000, n: 18, enough: true, better: "lower", previous: 72_000, trend: "better", runs: 18, task_runs: 16, owner_runs: 2, total_ms: 1_080_000,
      undecided_ms: 45_000, undecided_runs: 1 },
  };
  const abExperiments = [
    { seq: 101, at_ms: now - 3 * HOUR, mission_id: 4, task_id: 812, objective: 1, title: "Add Cairn-verified A/B gate policy kernel and surface live verification evidence",
      feature_id: "scorecard", category: "feature", source_kind: "direct_gate", gate_verdict: "accepted", candidate: "79c84021", stage_id: "gate-feature",
      base_value: null, cand_value: null, speedup: null, e2e_weight: null, amdahl_e2e_speedup: null, chained_e2e_speedup: null, bench_verdict: null, anchor_ref: null },
    { seq: 102, at_ms: now - 2 * HOUR, mission_id: 4, task_id: 815, objective: 2, title: "Keep web bundle verification checks fast across all routes and viewports",
      feature_id: "web-console", category: "policy", source_kind: "direct_gate", gate_verdict: "rejected", candidate: "91c4e08a", stage_id: "gate-policy",
      base_value: null, cand_value: null, speedup: null, e2e_weight: null, amdahl_e2e_speedup: null, chained_e2e_speedup: null, bench_verdict: null, anchor_ref: null },
  ];
  return {
    since_ms: now - 7 * dayMs, until_ms: now, previous_since_ms: now - 14 * dayMs, min_n: 5, settling: false,
    scopes: [
      { scope: "fleet", mission: null, dimensions: dims, ab_gains: { samples: 0, improved: 0, neutral_plateau: 0, regressed: 0, chained_amdahl_e2e_speedup: null, latest_anchor_e2e_speedup: null, eta_conversion: null }, ab_experiments: abExperiments, days: [{ day: isoDay(1), dimensions: dims }, { day: isoDay(0), dimensions: dims }] },
      { scope: "mission", mission: 4, dimensions: dims, ab_gains: { samples: 0, improved: 0, neutral_plateau: 0, regressed: 0, chained_amdahl_e2e_speedup: null, latest_anchor_e2e_speedup: null, eta_conversion: null }, ab_experiments: abExperiments, days: [{ day: isoDay(0), dimensions: dims }] },
    ],
  };
}

function extraAnswer(url, now) {
  const routes = {
    "/api/cost": () => cost(now, url.searchParams.get("window"), url.searchParams.get("mission")),
    "/api/scorecard": () => scorecardFixture(now),
    "/api/scorecard/delivery": () => {
      const scope = { window_tasks: 12, classified_tasks: 12, closed_tasks: 10, accepted_tasks: 9, failed_tasks: 1, in_flight_tasks: 2, unknown_tasks: 0, success_rate: 0.9, delivery_p50_ms: 420_000, delivery_p95_ms: 960_000, human_intervention_rate: 0.1, ambiguous_intervention_rate: 0, failure_reasons: { infra_friction: 1 }, wall_clock_ms: { total_ms: 600_000, dispatch_setup_ms: 40_000, agent_active_and_queue_ms: 340_000, reported_to_gated_ms: 90_000, gate_fault_backoff_ms: 20_000, post_accept_regate_ms: 10_000, drift_and_recovery_ms: 15_000, post_reject_rework_ms: 45_000, reported_to_cancel_ms: 0, accept_to_land_ms: 30_000, other_stage_ms: 10_000, unaccounted_ms: 0 }, wall_gap_ms: 0, compute_ms: { agent_completed_exec_ms: 300_000, agent_dead_letter_exec_ms: 0, agent_cancelled_lease_dangle_ms: 0, gate_completed_exec_ms: 80_000, gate_fallback_local_exec_ms: 0 }, queue_ms: { agent_queue_ms: 40_000, gate_queue_ms: 10_000 }, job_counts: { agent_jobs: 14, agent_dead_letter_jobs: 0, agent_cancelled_jobs: 0, gate_jobs: 12, gate_fallback_local_jobs: 0 }, cost: { covered_tasks: 10, total_usd: 2.4, landed_usd: 2.1, cancelled_sunk_usd: 0, in_flight_usd: 0.15, rework_tasks_usd: 0.15, total_tokens: 96_000 }, events: { agent_quality: { gate_rejected_quality: 1 }, landing_and_verify_infra: {}, controller_and_node_infra: {}, drift_and_stall: {}, unclassified: {}, total: 1 }, unclassified_events: 0, actors: { human: 1, system: 9, ambiguous: 0 } };
      return { since_ms: now - 7 * 24 * HOUR, until_ms: now, mission_id: null, window_mode: "cohort_created", coverage: { window_tasks: 12, classified_tasks: 12, in_flight_tasks: 2, unknown_tasks: 0, coverage_rate: 1, target_coverage_rate: 0.95, meets_target: true, gaps: {} }, overall: scope, by_task_type: [{ task_type: "gated_objective", ...scope }], by_mission: [{ mission_id: 4, title: "Spawn self-iteration", accept_mode: "gated", ...scope }], activity_window: { window_mode: "activity_events", events: scope.events, unclassified_events: 0, actors: scope.actors } };
    },
    "/api/scorecard/fleet": () => ({ window: url.searchParams.get("window") ?? "7d", ladder: { rules: 12_400, model: 2_910, dispatcher: 140, supervisor: 31, human: 9, liveness: 0 },
      ladder_extra: [], judgements: { total: 15_310, by_judge: { rules: 12_400, jev: 2_910 } }, interventions: { by_kind: { input: 7, key: 2 } }, missions: [] }),
    "/api/core-lines": () => ({
      lines: [{ line: "performance", north_star: { key: "performance.report_to_live", name: "Report to live median", unit: "ms", value: 420_000, range: { max: 900_000 }, state: "in",
        trend: [{ day: "2026-12-21", value: 480_000 }, { day: "2026-12-22", value: 420_000 }] }, guardrails: [{ key: "performance.gate_ms", name: "Gate duration", unit: "ms", value: 60_000, range: { max: 180_000 }, state: "in" }] }],
      ranges_file: "docs/core-lines.toml", ranges_error: null, ignored_ranges: [], drills: [],
    }),
    "/api/grading": () => ({
      presets: [
        { preset_id: "claude-main", engine_label: "claude", model_label: "claude-opus-5-5", profile: "default", driver: "claude", state: "active", routing_grade: "l3",
          calibrated_grade: "l3", onboarded_grade: "l3", locked_grade: null, cost_rank: 2, label_only: false, reprobe_due: false },
        { preset_id: "codex-fast", engine_label: "codex", model_label: "gpt-6.2-sol", profile: "default", driver: "codex", state: "active", routing_grade: "l2",
          calibrated_grade: "l2", onboarded_grade: "l2", locked_grade: null, cost_rank: 1, label_only: false, reprobe_due: false },
      ],
      profiles: ["default"],
    }),
    "/api/episodes": () => ({
      mission: url.searchParams.has("mission") ? Number(url.searchParams.get("mission")) : null,
      episodes: [{
        task_id: 812, mission_id: 4, kind: "feature", agent_id: "agent_worker_7", session_id: WORKER, brief: "Hardware sampler keeps memory exact",
        created_by: "supervisor", objective: 1, scenario: null, model: "gpt-6.2-sol", preset_id: "codex-fast", first_preset_id: "codex-fast",
        engine: "codex", model_label: "gpt-6.2-sol", reissue_of: null, continues: null, reassign_of: null, state: "landed", rework: 1,
        quality_rejections: 0, reroutes: 0, restarts: 0, steals: 0, deliveries: 2, reports: 2, last_command_id: 7001, last_report: "Verified",
        last_report_commit: "79c84021", review_note: null, base: "470039c5", candidate: "79c84021", metric: null, last_gate_verdict: "accepted",
        terminal_by: "integrator", terminal_reason: "landed", assigned_seq: 100, assigned_at_ms: now - 2 * HOUR, delivered_at_ms: now - HOUR,
        closed_seq: 140, closed_at_ms: now - 30 * MIN, updated_at_ms: now - 30 * MIN, difficulty: "l2", pinned: false, outcome: "landed",
        review_sync_points: [{ event_seq: 120, at_ms: now - 45 * MIN, revision: 1, accepted: true, note: "LGTM" }],
        gate_verdicts: [{ event_seq: 135, at_ms: now - 35 * MIN, revision: 1, verdict: "accepted", class: "feature", base: "470039c5", candidate: "79c84021", note: null }],
        stages: [{ event_seq: 100, at_ms: now - 2 * HOUR, kind: "assigned" }],
      }],
      parity_ok: true, warnings: 0, drift_count: 0,
      summary: { total: 1, landed: 1, accepted: 1, rejected: 0, cancelled: 0, aborted: 0, over_budget: 0, in_flight: 0, total_rework: 1, total_reroutes: 0, review_sync_points: 1,
        gate_verdicts: 1, warnings: 0 },
    }),
    "/api/objectives": () => ({ generated_at_ms: now, halt_after: 3, missions: [] }),
    "/api/push/config": () => ({ enabled: false, vapid_public_key: null }),
    "/api/subscriptions": () => ({
      generated_at_ms: now, read_only: true,
      keep: {
        available: true, reason: null, node: "n252", mode: "connected", last_contact_ms: now - 5_000, clock_skew_ms: 0, stale: false,
        leases: [{ lease_id: "kl_e2e_1", entry_id: "claude-main", provider: "anthropic", node: "n252", session: "session_worker_7", route: "claude", issued_at_ms: now - 60_000,
          expires_at_ms: now + 600_000 }],
      },
      accounts: [{ account_id: "claude-sub-primary", provider: "anthropic", billing_kind: "subscription", status: "active", status_reason: null, pool_id: "anthropic:keep:claude-main",
        budget_micro_usd: null, budget_verified: false, spent_micro_usd: 4_200, committed_micro_usd: 0, in_flight_reserved_micro_usd: 0, available_micro_usd: null, updated_at_ms: now }],
      pools: [{ id: "anthropic:keep:claude-main", provider: "anthropic", source: "keep+budget", available: true, availability: "available", unavailable_reason: null, counted_once: true,
        nodes: ["n252", "mac24-studio-prod-worker-01"], accounts: ["claude-sub-primary"], billing_kinds: ["subscription"], leases_in_use: 1 }],
      local_quotas: [{
        node: "mac24", engine: "agy", profile: "default", family: "gemini",
        remaining_pct: 72, five_hour_pct: 85, weekly_pct: 72, disabled: false, available: true,
        reset_at_ms: now + 3 * HOUR, five_hour_reset_at_ms: now + 3 * HOUR, weekly_reset_at_ms: now + 5 * 24 * HOUR,
        account_fp: "0123456789abcdef", account_label: "q1***", probed_at_ms: now - 10_000,
      }],
      channels: [
        {
          id: "google:gemini:acct:0123456789abcdef", group: "frontier_core", billing_tier: "fixed_subscription", state: "active",
          provider: "google", family: "gemini", label: "Google Gemini · q1***", account_fp: "0123456789abcdef",
          shared_nodes: ["mac24", "n252"], counted_once: true, active_schedulable: true,
          weekly_pct: 72, five_hour_pct: 85, weekly_reset_at_ms: now + 5 * 24 * HOUR, five_hour_reset_at_ms: now + 3 * HOUR,
          last_probed_ms: now - 10_000,
        },
        {
          id: "fireworks:api:preset", group: "other", billing_tier: "payg_api", state: "active",
          provider: "fireworks", family: "api", label: "Fireworks", account_fp: null,
          shared_nodes: [], counted_once: true, active_schedulable: true,
          weekly_pct: null, five_hour_pct: null, weekly_reset_at_ms: null, five_hour_reset_at_ms: null,
          last_probed_ms: now - 10_000, note: "deepseek-v4p1-flash-1214-ultrafast",
        },
      ],
      quota_summary: {
        active_weekly_pct: 72, all_weekly_pct: 72, frontier_active_weekly_pct: 72, frontier_all_weekly_pct: 72,
        other_standby_weekly_pct: null, other_active_non_pct_count: 1,
        bottleneck: { id: "google:gemini:acct:0123456789abcdef", label: "Google Gemini · q1***", remaining_pct: 72, reset_at_ms: now + 5 * 24 * HOUR },
        stale_sources: [],
      },
      presets: [{ preset_id: "claude-main", engine_label: "claude", model_label: "claude-opus-5-5", profile: "default", driver: "claude", state: "active", routing_grade: "l2", cost_rank: 1,
        routable: true, cooling_until_ms: null }],
      counts: { accounts: 1, pools: 1, available_pools: 1, leases_in_use: 1, presets: 1, routable_presets: 1, channels: 2 },
    }),
    "/api/subscriptions/traffic": () => cost(now, "24h"),
    "/api/automations": () => ({
      automations: [{
        id: 11, name: "Nightly UI & regression patrol", mission_id: 4, trigger_spec: { kind: "schedule", cron: "0 2 * * *", timezone: "Asia/Shanghai", misfire: { kind: "skip" } },
        paid_auth: { kind: "subscription_only" }, outbound_auth: { kind: "draft_only" }, state: { kind: "active" }, generation: 1, auth_epoch: 1, rounds_completed: 4,
        spent_usd_micros: 12_500, next_due_ms: now + 6 * HOUR,
      }],
      timeline: [{
        run_id: 301, automation_id: 11, automation_name: "Nightly UI & regression patrol", mission_id: 4, task_id: 812, trigger_kind: "schedule", dedup_key: "slot-2026-12-22",
        slot_label: "2026-12-22 02:00", status: "completed", cost_usd_micros: 3_200, billing: "subscription", deliverable_ref: "pr#955",
        outbound_state: { kind: "draft_ready" }, decision_needed: null, started_at_ms: now - 4 * HOUR, finished_at_ms: now - 3 * HOUR,
      }],
      summary: { total_runs: 1, completed_runs: 1, blocked_runs: 0, cancelled_runs: 0, total_cost_usd_micros: 3_200, paid_cost_usd_micros: 0,
        deliverables: [], decisions_needed: [{ automation_id: 11, run_id: 301, category: "draft_awaiting_publish", summary: "Draft report ready for review", at_ms: now - 3 * HOUR }] },
    }),
    "/api/deliverables": () => ({ items: [] }),
    "/api/raw-sessions": () => {
      if (url.searchParams.has("recent")) return { sources: [{ node: "mac24", source: "t3_code", streams: 2, latest_ms: now - MIN }] };
      const bytes = RAW_ARCHIVE_PLAINTEXT.length;
      if (url.searchParams.has("session_key")) {
        return { ciphertext_available: true, segments: [{ id: 901, byte_offset: 0, plain_bytes: bytes, plain_sha256: RAW_ARCHIVE_SHA256,
          ciphertext_bytes: bytes + 64, ciphertext_sha256: RAW_ARCHIVE_SHA256, recipient_key_id: RAW_KEY_ID,
          ciphertext_url: "/api/raw-sessions/segments/901/ciphertext", plaintext_url: "/api/raw-sessions/segments/901/plaintext" }] };
      }
      return {
        totals: { sessions: 1, segments: 1, plain_bytes: bytes, ciphertext_bytes: bytes + 64, recipient_key_ids: [RAW_KEY_ID],
          by_node: [{ key: "mac24", sessions: 1, segments: 1, plain_bytes: bytes }],
          by_source: [{ key: "t3_code", sessions: 1, segments: 1, plain_bytes: bytes }] },
        sessions: [{ node_name: "mac24", source_kind: "t3_code", engine: "agy", artifact_kind: "transcript", session_key: "e2e-raw-session-1",
          logical_path: "t3/e2e-raw-session-1/transcript.jsonl", generation: 0, job_id: null, spawn_session_id: null,
          native_session_id: "e2e-raw-session-1", recipient_key_id: RAW_KEY_ID, segment_count: 1, plain_bytes: bytes,
          ciphertext_bytes: bytes + 64, first_captured_at_ms: now - 5 * MIN, last_captured_at_ms: now - MIN }],
        ciphertext_available: true, server_decrypt_key_ids: [RAW_KEY_ID],
      };
    },
    "/api/graft/monitor": () => ({
      generated_at_ms: now, window: url.searchParams.get("window") ?? "24h",
      summary: {
        status: "healthy", hosts_total: 2, hosts_healthy: 2, hosts_stale: 0, total_rss_mib: 96, unhealthy_peers: 0,
        open_alerts: 0, guardians_live: 1, guardians_total: 1, l1_heals_window: 0, console_url: "/graft/",
      },
      thresholds: { rss_warn_mib: 256, rss_heal_mib: 512, cp_state_warn_mib: 64, metrics_ms_warn: 150, shadow_ms_warn: 30_000 },
      live_primary: {
        configured: true, healthy: true, commit: "79c84021", version: "0.4.2", uptime_secs: 7200, error: null, unhealthy_peers: [],
        repos: [{ repo: "spawn", mode: "mirror", open_changes: 1, peer_state: "ready", relation: "primary", failures: 0, last_synced_oid: "79c84021", last_error: "" }],
      },
      hosts: [{
        host: "n252", stale: false, age_ms: 15_000,
        latest: {
          ts: new Date(now).toISOString(), at_ms: now - 15_000, commit: "79c84021", active: true, nrestarts: 0,
          rss_mib: 48, rss_anon_mib: 32, cp_state_mib: 8, health_ok: true, metrics_ms: 12, repos: 4,
          unhealthy_peers: [], l1_actions: [], alerts: [], shadow_ms: 420, public_ok: true, public_ms: 28,
          public_304: true, guardian_live: true, guardian_cwd_deleted: false,
        },
        stats: { samples: 12, rss_min_mib: 44, rss_avg_mib: 48, rss_max_mib: 52, metrics_avg_ms: 11, metrics_max_ms: 16, alert_ticks: 0, l1_heal_ticks: 0 },
        series: [{ at_ms: now - 15_000, ts: new Date(now).toISOString(), rss_mib: 48, metrics_ms: 12, cp_state_mib: 8, alerts: [], l1_actions: [] }],
        recent_events: [],
      }],
      guardians: [{ node: "n252", node_status: "online", enabled: true, state: "running", engine: "claude", model: "claude-opus-5-5", terminal: "term-1", restarts: 0, activity: "watching", error: "" }],
      alerts: [],
    }),
    "/api/events": () => ({
      events: [{ id: 90_499, agent_id: "agent_worker_7", session_id: WORKER, execution_id: "exec_worker_7_2", source: "agent", event_name: "tool.started", detail: { tool: "Bash" }, recorded_at_ms: now - 5_000 }],
      next: 90_500, now_ms: now,
    }),
    "/api/agents": () => ({ agents: [], count: 0 }),
  };
  return routes[url.pathname]?.();
}

export function answer(scenario, url, state) {
  const now = Date.now();
  const path = url.pathname;
  const query = url.searchParams;
  const shell = [OBSERVE_ADDRESS, OBSERVE_EXT_ADDRESS, OBSERVE_SWITCH_SCENARIO].includes(scenario) ? "remote-operator" : scenario;
  const fixed = {
    "/api/auth/session": () => authSession(shell),
    "/api/auth/devices": () => devices(now),
    "/api/overview": () => overview(now, shell),
    "/api/home": () => home(now, shell, state),
    "/api/fleet": () => fleet(now, shell, state),
    "/api/attention": () => attention(now, shell),
    "/api/alerts": () => [],
    "/api/approvals": () => approvals(now, shell),
    "/api/missions": () => missions(now, query.get("summary") === "1"),
    "/api/hardware": () => hardware(now, query.get("window") ?? "24h", query.get("node")),
    "/api/features": () => featureMap(now, state),
    "/api/features/truth": () => ({
      schema_version: 1, generated_at_ms: now, counts: { error: 0, warn: 1, info: 0, waived: 0, enforced_violations: 0, by_code: { undeclared_dependency: 1 } },
      findings: [{
        severity: "warn", code: "undeclared_dependency", enforced: false, waived: false, from_any_of: ["web-console"], to_any_of: ["scorecard"], features: [],
        fix: "Declare dependency in docs/feature-map/registry.json",
        evidence_total: 1,
        evidence: [{ from: "crates/spawn-cli/src/serve/handlers/very_long_scorecard_handler_module_path.rs", line: 142, to: "web/src/components/scorecard/AbAutomationWorkbench.tsx", kind: "api", scope: "prod", via: null }],
      }],
      purity: { counts: { error: 0, warn: 0, info: 0 }, findings: [] },
    }),
    "/api/features/coverage": () => ({
      root: "/srv/spawn", registry_path: "docs/feature-map/registry.json", registry_writable: false,
      read_only_reason: "the control plane serves a deployed tree; associate on a checkout", features: [], update: null,
      report: {
        counts: { total_seen: 1_204, in_scope: 1_180, covered: 1_180, unassociated_wild: 0, stale_references: 0, explicit_exclusions: 24 },
        boundary: { project_name: "Spawn", included_categories: ["tracked-source", "tests", "docs"], exclusions: [] },
        consistency: { orphans: [], invalid_relations: [] }, bidirectional_index: { files_to_features: {}, features_to_files: {} },
        unassociated_files: [], stale_references: [], excluded_files: [],
      },
    }),
    "/api/features/coverage/projects": () => ({ projects: [{ mission: 4, registry_path: "docs/feature-map/registry.json",
      text: "Spawn self-iteration: every landing makes the next one cheaper" }] }),
  };
  if (fixed[path]) return fixed[path]();
  let match;
  if ((match = /^\/api\/tasks\/(\d+)\/checkpoints$/.exec(path))) {
    const [snap, tree] = [`sha256:${"1".repeat(64)}`, `sha256:${"2".repeat(64)}`];
    return {
      task_id: Number(match[1]), mission_id: 4, task_state: "delivered", active_job: null,
      sync: {
        last_sync_at_ms: now - 30_000, checkpoint_count: 1, unsynced_risk: { level: "low" },
        unsynced_reason: "Confirmed turn 1 protected.", sync_age_ms: 30_000, confirmed_only_guarantee: true,
        recoverable_scope: { kind: "confirmed_checkpoint", turn_seq: 1, snapshot_digest: snap, tree_digest: tree, has_context_bundle: true, has_transcript_tail: false,
          unconfirmed_edits_at_risk: false },
      },
      checkpoints: [{ job_id: "agent-e2e-001", lease_epoch: 1, turn_seq: 1, node_id: "node-n252", node_name: "n252", snapshot_digest: snap, tree_digest: tree, reason: "turn_end",
        summary: "Confirmed checkpoint", recorded_at_ms: now - 30_000, engine: "claude", model: "claude-opus-5-5", snapshot_live: true }],
    };
  }
  if ((match = /^\/api\/sessions\/([^/]+)\/pane$/.exec(path))) return pane(now, scenario, decodeURIComponent(match[1]));
  if ((match = /^\/api\/sessions\/([^/]+)\/judgements$/.exec(path))) return judgements(now, scenario, decodeURIComponent(match[1]));
  if (/^\/api\/sessions\/([^/]+)\/commands$/.test(path)) return commands(now);
  if ((match = /^\/api\/sessions\/([^/]+)$/.exec(path))) return session(now, scenario, decodeURIComponent(match[1]), Math.min(Number(query.get("after") ?? 0), 1e9),
    Number(query.get("limit") ?? 300));
  const obs = observeAnswer(scenario, url, now);
  return obs !== undefined ? obs : extraAnswer(url, now);
}
