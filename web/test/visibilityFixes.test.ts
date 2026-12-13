import assert from "node:assert/strict";
import { test } from "node:test";

import type { AgentEventsViewData, DiscoveredTerminal, TuiSnapshot } from "../src/agentRuntime.ts";
import type { FleetAgent } from "../src/fleet.ts";
import {
  installMiniDom,
  miniFire as fire,
  miniSettle as settle,
} from "./harness/miniDom.ts";
import "./harness/tsxLoader.ts";

process.env.NODE_ENV = "production";
const window = installMiniDom();
const document = window.document;
const elemProto = Object.getPrototypeOf(document.createElement("div")) as Record<string, unknown>;
if (typeof elemProto.querySelectorAll !== "function") {
  elemProto.querySelectorAll = () => [];
}
if (typeof elemProto.querySelector !== "function") {
  elemProto.querySelector = () => null;
}
if (typeof elemProto.toggleAttribute !== "function") {
  elemProto.toggleAttribute = () => false;
}
if (typeof globalThis.requestAnimationFrame !== "function") {
  globalThis.requestAnimationFrame = (cb) => setTimeout(() => cb(Date.now()), 0) as unknown as number;
  globalThis.cancelAnimationFrame = (id) => clearTimeout(id as unknown as ReturnType<typeof setTimeout>);
}

const ReactNamespace = await import("react");
const React = (ReactNamespace as { default?: typeof ReactNamespace }).default ?? ReactNamespace;
const { createRoot } = await import("react-dom/client");
const { normalizePane } = await import("../src/rsi.ts");
const { setLocale } = await import("../src/i18n.ts");
const { AgentScreenPanel } = await import("../src/components/agents/AgentScreenPanel.tsx");
const { AgentDetail } = await import("../src/components/fleet/AgentDetail.tsx");
const { HardwareView } = await import("../src/components/hardware/HardwareView.tsx");
const { reads } = await import("../src/api.ts");
const { appStore } = await import("../src/appStore.ts");

setLocale("en");

function blankSnapshot(address: string, lines: string[] = ["", "   "]): TuiSnapshot {
  return {
    address,
    cols: 80,
    rows: 24,
    live_state: { state: "live", pid: 42 },
    title: "agy",
    fidelity: { fidelity: "plain_text_only" },
    plain_lines: lines,
    agent: "agy",
    agent_status: "working",
    rule: null,
    blocker_visible: false,
    choices: [],
    guard: "0x1",
  };
}

function sampleTerminal(address: string, jobId?: string): DiscoveredTerminal {
  const [machine, local] = address.split("/");
  return {
    address,
    machine: machine ?? null,
    name: local ?? address,
    origin: { kind: "spawn_managed", owner_session: "spawn", terminal_name: local ?? address, workspace: null },
    state: { state: "live", pid: 77 },
    cwd: "/ws/repo",
    title: "agy",
    argv: ["agy"],
    labels: jobId ? { spawn_job_id: jobId, spawn_terminal: local ?? address } : {},
    cols: 80,
    rows: 24,
    agent: "agy",
    agent_status: "working",
    turn: 2,
    keep: false,
    session: null,
    telemetry: {
      process_count: 2,
      child_count: 1,
      total_rss_kib: 131_072,
      active_command: "cargo test",
      discovery_status: { status: "remote_terminal_unscanned" },
      session_bytes: null,
      session_mtime_ms: null,
    },
  };
}

function sampleEvents(): AgentEventsViewData {
  return {
    address: "n252/t60",
    fidelity: "session_enriched",
    events: [
      {
        canonical_key: "k1",
        timestamp_ms: Date.now() - 10_000,
        origins: ["native_session"],
        kind: { kind: "tool_started", tool_name: "Bash", tool_call_id: "c1", summary: "cargo test" },
      },
      {
        canonical_key: "k2",
        timestamp_ms: Date.now() - 2_000,
        origins: ["native_session"],
        kind: { kind: "tool_completed", tool_name: "Bash", tool_call_id: "c1", ok: true, duration_ms: 1200, summary: "all passed" },
      },
    ],
    summary: {
      discovery_status: { status: "attached", method: "direct", confidence: "high" },
      sources_observed: ["native_session"],
      in_flight_tools: [],
      turn_count: 3,
      tool_call_count: 5,
      tool_error_count: 0,
      last_error: null,
      usage_totals: null,
    },
    process_tree: null,
    latest_key: "k2",
  };
}

test("normalizePane preserves observed source and defaults to pty", () => {
  assert.equal(normalizePane({ live: true, text: "[01:02:03] Bash", source: "observed" }).source, "observed");
  assert.equal(normalizePane({ live: true, text: "$ ls", source: "pty" }).source, "pty");
  assert.equal(normalizePane({ live: true, text: "$ ls" }).source, "pty");
  assert.equal(normalizePane({ live: true, text: "$ ls", source: "bogus" }).source, "pty");
});

test("AgentScreenPanel renders blank-PTY structured activity surface and toggles to raw PTY", async () => {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  const modes: string[] = [];

  const renderPanel = (snapshot: TuiSnapshot) => {
    root.render(
      React.createElement(AgentScreenPanel, {
        selectedAddress: "n252/t60",
        selectedSummary: sampleTerminal("n252/t60", "agent-job42"),
        scopedSnapshotState: { kind: "ready", address: "n252/t60", snapshot, capturedAtMs: Date.now() },
        activeSnapshot: snapshot,
        parsedStyledLines: null,
        status: null,
        isReadOnly: false,
        capabilities: {
          terminalExited: false,
          textAndKeys: { allowed: true },
          guarded: { allowed: false, code: "unobservable_selection", message: "plain" },
          interrupt: { allowed: true },
        },
        actionSubmitting: false,
        onChoiceClick: () => undefined,
        observeVisible: true,
        onInputModeChange: (m) => modes.push(m.kind),
        eventsData: sampleEvents(),
        locale: "en",
      }),
    );
  };

  renderPanel(blankSnapshot("n252/t60"));
  await settle();

  assert.equal(host.findAll((el) => el.hasAttribute("data-activity-screen")).length, 1);
  assert.equal(host.findAll((el) => el.hasAttribute("data-activity-live-badge")).length, 1);
  assert.equal(host.findAll((el) => el.hasAttribute("data-observe-layer")).length, 0);
  assert.ok(host.textContent.includes("agent-job42"));
  assert.ok(host.textContent.includes("cargo test"));
  assert.equal(modes.at(-1), "fallback");

  // 1-click toggle switches to raw PTY (mounts observe layer, hides activity screen).
  const toggleBtn = host.findAll((el) => el.hasAttribute("data-toggle-raw-pty"))[0];
  assert.ok(toggleBtn);
  assert.ok(toggleBtn.textContent.includes("Raw PTY"));
  fire(toggleBtn, "click");
  await settle();

  assert.equal(host.findAll((el) => el.hasAttribute("data-activity-screen")).length, 0);
  assert.equal(host.findAll((el) => el.hasAttribute("data-observe-layer")).length, 1);
  assert.ok(host.findAll((el) => el.hasAttribute("data-toggle-raw-pty"))[0]?.textContent.includes("Activity"));

  // Toggle back to activity view.
  fire(host.findAll((el) => el.hasAttribute("data-toggle-raw-pty"))[0], "click");
  await settle();
  assert.equal(host.findAll((el) => el.hasAttribute("data-activity-screen")).length, 1);

  // Non-blank PTY automatically exits activity mode and mounts xterm.
  renderPanel(blankSnapshot("n252/t60", ["$ prompt ready"]));
  await settle();
  assert.equal(host.findAll((el) => el.hasAttribute("data-activity-screen")).length, 0);
  assert.equal(host.findAll((el) => el.hasAttribute("data-observe-layer")).length, 1);

  root.unmount();
  await settle(2);
  document.body.removeChild(host);
});

test("AgentDetail renders observed pane lines without opaque xterm overlay and toggles raw PTY", async () => {
  reads.clear();
  appStore.resetData({ revalidate: true });
  const prevFetch = globalThis.fetch;
  const paneSource: "observed" | "pty" = "observed";
  globalThis.fetch = (async (input: RequestInfo | URL) => {
    const url = String(input);
    const jsonResp = (body: unknown) =>
      new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });
    if (url.includes("/pane")) {
      return jsonResp({
        live: true,
        terminal: "n252/t60",
        captured_at_ms: Date.now(),
        text: "[01:02:03] Bash: cargo test",
        source: paneSource,
      });
    }
    if (url.includes("/api/agents")) {
      return jsonResp({ agents: [sampleTerminal("n252/t60", "agent-job42")], count: 1 });
    }
    if (url.includes("/judgements") || url.includes("/commands")) return jsonResp([]);
    if (url.includes("/api/sessions/")) return jsonResp({ session_id: "session_rem1", timeline: [] });
    return jsonResp({});
  }) as typeof fetch;

  const agent: FleetAgent = {
    label: "Remote worker",
    mission_name: null,
    session_id: "session_rem1",
    agent_id: "agent_rem1",
    role: "worker",
    role_rank: 1,
    engine: "agy",
    live: true,
    execution_id: "exec_agent-job42",
    started_at_ms: Date.now() - 60_000,
    ended_at_ms: null,
    state: "WORKING",
    state_since_ms: Date.now() - 30_000,
    attention: false,
    judged_at_ms: null,
    task: "Fix visibility",
    activity: {
      current_tool: "Bash",
      current_tool_summary: "cargo test",
      jobs: [],
      last_event_name: "tool.started",
      last_event_at_ms: Date.now() - 1000,
      turn_open: true,
      turn_at_ms: Date.now() - 10_000,
      event_count: 5,
      tool_calls: 2,
      executions: 1,
    },
    judgement: null,
    status: { kind: "working", since_ms: Date.now() - 30_000 },
    delivered_task: null,
    watched: true,
    remote: {
      job_id: "agent-job42",
      state: "leased",
      node: "n252",
      node_id: "n252",
      engine: "agy",
      model: null,
      mission_id: 1,
      task_id: 2,
      mission_name: "spawn",
      task_title: "Fix visibility",
      task_state: "delivered",
      task_kind: "ephemeral",
      resident_name: null,
      leased_at_ms: Date.now() - 30_000,
      enqueued_at_ms: Date.now() - 35_000,
      lease_expires_ms: null,
      queue_deadline_ms: null,
      since_ms: Date.now() - 30_000,
    },
  };

  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  try {
    root.render(
      React.createElement(AgentDetail, {
        agent,
        onClose: () => undefined,
        onOpenTimeline: () => undefined,
      }),
    );
    await settle(6);

    assert.equal(host.findAll((el) => el.hasAttribute("data-observe-layer")).length, 0, "observed pane must not be covered by xterm");
    assert.ok(host.textContent.includes("[01:02:03] Bash: cargo test"));
    assert.ok(host.textContent.includes("Live activity"));
    const toggle = host.findAll((el) => el.hasAttribute("data-toggle-raw-pty"))[0];
    assert.ok(toggle, "1-click Raw PTY toggle should render");
    assert.ok(toggle.textContent.includes("Raw PTY"));

    fire(toggle, "click");
    await settle(4);
    assert.equal(host.findAll((el) => el.hasAttribute("data-observe-layer")).length, 1, "toggling to Raw PTY mounts xterm");
    assert.ok(host.findAll((el) => el.hasAttribute("data-toggle-raw-pty"))[0]?.textContent.includes("Live activity"));
  } finally {
    root.unmount();
    await settle(2);
    document.body.removeChild(host);
    globalThis.fetch = prevFetch;
    reads.clear();
    appStore.resetData({ revalidate: false });
  }
});

test("HardwareView NodeWorkloadsCard displays active gate and non-duplicate agent remote jobs", async () => {
  reads.clear();
  appStore.resetData({ revalidate: true });
  const prevFetch = globalThis.fetch;
  const prevRO = globalThis.ResizeObserver;
  globalThis.ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  } as unknown as typeof ResizeObserver;
  globalThis.fetch = (async (input: RequestInfo | URL) => {
    const url = String(input);
    const jsonResp = (body: unknown) =>
      new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });
    if (url.includes("/api/hardware")) {
      return jsonResp({
        generated_at_ms: Date.now(),
        window: "24h",
        since_ms: Date.now() - 86_400_000,
        until_ms: Date.now(),
        step_ms: 300_000,
        selected_node: null,
        tokens_scope: "fleet",
        summary: {
          current_cpu_pct: 10, avg_cpu_pct: 10, peak_cpu_pct: 20,
          current_mem_used_pct: 25, avg_mem_used_pct: 25, peak_mem_used_pct: 30,
          total_tokens: 0, input_tokens: 0, output_tokens: 0, cache_tokens: 0, total_usd: 0,
          live_nodes: 1, total_nodes: 1, total_cores: 64, total_mem_bytes: 64 * 1024 ** 3, used_mem_bytes: 16 * 1024 ** 3,
        },
        nodes: [
          {
            name: "n252", kind: "node-v1", state: "live", schedulable: true,
            arch: "x86_64", os: "linux", labels: [], cores: 64, load1: 1.0,
            cpu_pct: 10, mem_total_bytes: 64 * 1024 ** 3, mem_used_bytes: 16 * 1024 ** 3,
            mem_used_pct: 25, last_seen_ms: Date.now(), samples_count: 1,
          },
        ],
        series: [],
      });
    }
    if (url.includes("/api/agents")) {
      return jsonResp({ agents: [sampleTerminal("n252/t60", "agent-covered")], count: 1 });
    }
    if (url.includes("/api/missions")) {
      return jsonResp({
        generated_at_ms: Date.now(),
        missions: [
          {
            id: 42,
            mission_name: "langlogic",
            state: "open",
            tasks: [
              {
                id: 7,
                label: "Verify PR",
                state: "reported",
                remote: {
                  gate: { job: "gate-99", state: "leased", attempts: 1, node: "n252" },
                  agent: { job: "agent-covered", state: "leased", attempts: 1, node: "n252" },
                },
              },
              {
                id: 8,
                label: "Queued work",
                state: "delivered",
                remote: {
                  gate: null,
                  agent: { job: "agent-queued-1", state: "queued", attempts: 0, node: null },
                },
              },
              {
                id: 9,
                label: "Done work",
                state: "landed",
                remote: {
                  gate: { job: "gate-old", state: "completed", attempts: 1, node: "n252" },
                  agent: null,
                },
              },
            ],
          },
        ],
        residents: [],
        holds: [],
      });
    }
    return jsonResp({});
  }) as typeof fetch;

  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  try {
    root.render(React.createElement(HardwareView));
    await settle(6);

    const rows = host.findAll((el) => el.hasAttribute("data-remote-job-row"));
    const ids = rows.map((el) => el.getAttribute("data-remote-job-row"));
    assert.deepEqual(ids, ["gate-99", "agent-queued-1"], "shows active gate + non-covered agent job, omits completed & terminal-covered");
    assert.equal(rows[0].getAttribute("href"), "#/missions?mission=42");
    assert.ok(host.textContent.includes("3/3 live"), "counts 1 live terminal + 2 active remote jobs");

    // Scoping to n252 keeps gate-99 (node=n252) and drops queued job (node=null).
    root.render(React.createElement(HardwareView, { initialNode: "n252" }));
    await settle(6);
    const scopedIds = host.findAll((el) => el.hasAttribute("data-remote-job-row")).map((el) => el.getAttribute("data-remote-job-row"));
    assert.deepEqual(scopedIds, ["gate-99"]);
  } finally {
    root.unmount();
    await settle(2);
    document.body.removeChild(host);
    globalThis.fetch = prevFetch;
    globalThis.ResizeObserver = prevRO;
    reads.clear();
    appStore.resetData({ revalidate: false });
  }
});
