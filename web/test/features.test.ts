import assert from "node:assert/strict";
import { test } from "node:test";

import {
  FEATURE_TRUTH_KINDS,
  TRUTH_INFO,
  backlogExplanation,
  backlogModeLabel,
  backlogModeNote,
  blockerText,
  countSingleTruth,
  deployNote,
  featureKindLabel,
  featureSummary,
  featureTitle,
  featureTruthBlurb,
  featureTruthDetail,
  featureTruthLabel,
  featuresForIntent,
  gapText,
  groupByIteration,
  intentClauseSummary,
  groupByState,
  groupByTruth,
  iterationLabel,
  landingLabel,
  missionText,
  normalizeAdtContract,
  normalizeFeatureMap,
  objectiveName,
  ownerText,
  relationLabel,
  sourceLabel,
  stateBlurb,
  stateLabel,
  verificationNote,
} from "../src/features.ts";
import type { FeatureBlocker, FeatureLanding } from "../src/features.ts";

const blocker = (value: Partial<FeatureBlocker>): FeatureBlocker => ({
  kind: "unknown",
  reason: null,
  event: null,
  at_ms: null,
  task: null,
  agent_id: null,
  session_id: null,
  scenario: null,
  since_ms: null,
  red_ms: null,
  probed_ms: null,
  main: null,
  current_main: null,
  stale: false,
  failure_count: 0,
  failures: [],
  ...value,
});

const feature = (value: Record<string, unknown>) => ({
  id: "x",
  title: "X",
  state: "planned",
  planned: true,
  implemented: false,
  verified: false,
  live: false,
  objectives: [],
  objective_rows: [],
  sources: [],
  unowned: true,
  gaps: [],
  evidence: { tasks: [], landings: [], verifications: [] },
  ...value,
});

test("planned is read as not implemented: the server's planned flag is not a second source", () => {
  const map = normalizeFeatureMap({
    generated_at_ms: 1000,
    missions: [
      {
        id: 4,
        text: "Spawn RSI",
        // The server writes `planned` as `!implemented` for older readers;
        // even a contradictory one is not read.
        features: [feature({ id: "i", state: "implemented", planned: true, implemented: true })],
      },
    ],
  });
  const read = map.missions[0].features[0];
  assert.equal(read.implemented, true);
  assert.equal("planned" in read, false);
});

test("the four states are normalized as they come, one column each", () => {
  const map = normalizeFeatureMap({
    generated_at_ms: 1000,
    missions: [
      {
        id: 4,
        text: "Spawn RSI",
        features: [
          feature({ id: "p", title: "Planned", state: "planned" }),
          feature({
            id: "i",
            title: "Implemented",
            state: "implemented",
            planned: false,
            implemented: true,
          }),
          feature({
            id: "v",
            title: "Verified",
            state: "verified",
            planned: false,
            implemented: true,
            verified: true,
          }),
          feature({
            id: "l",
            title: "Live",
            state: "live",
            planned: false,
            implemented: true,
            verified: true,
            live: true,
          }),
        ],
      },
    ],
  });
  const columns = groupByState(map.missions[0].features);
  assert.deepEqual(
    columns.map((column) => [column.state, column.features.map((entry) => entry.id)]),
    [
      ["planned", ["p"]],
      ["implemented", ["i"]],
      ["verified", ["v"]],
      ["live", ["l"]],
    ],
  );
});

test("a live capability is not silently verified", () => {
  const map = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        features: [
          feature({
            id: "live-unverified",
            state: "live",
            planned: false,
            implemented: true,
            verified: false,
            live: true,
            evidence: {
              tasks: [],
              landings: [],
              verifications: [
                { objective: 1, result: "none", by: null, how: null, at_ms: null },
              ],
            },
          }),
        ],
      },
    ],
  });
  const entry = map.missions[0].features[0];
  assert.equal(entry.state, "live");
  assert.equal(entry.verified, false, "the server's boolean, not the state's");
  assert.equal(verificationNote(entry), "never verified");
});

test("a verification after a landing is read; a failed one says so", () => {
  const base = {
    evidence: {
      tasks: [],
      landings: [],
      verifications: [
        { objective: 1, result: "pass", by: "lead", how: "read it", at_ms: 20 },
        { objective: 1, result: "fail", by: "rev", how: "saw it", at_ms: 30 },
      ],
    },
  };
  const failed = normalizeFeatureMap({ missions: [{ id: 4, features: [feature(base)] }] })
    .missions[0].features[0];
  assert.equal(verificationNote(failed), "verification fail by rev");
  const passed = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        features: [
          feature({
            state: "verified",
            planned: false,
            implemented: true,
            verified: true,
            evidence: {
              tasks: [],
              landings: [],
              verifications: [{ objective: 1, result: "pass", by: "lead", at_ms: 20 }],
            },
          }),
        ],
      },
    ],
  }).missions[0].features[0];
  assert.equal(verificationNote(passed), "verified by lead");
  // The newest pass is picked across objectives; when the server does not
  // call the capability verified (a landed sibling is unverified), an
  // Implemented card must not say "verified by".
  const partly = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        features: [
          feature({
            state: "implemented",
            planned: false,
            implemented: true,
            verified: false,
            evidence: {
              tasks: [],
              landings: [],
              verifications: [
                { objective: 1, result: "pass", by: "lead", at_ms: 30 },
                { objective: 2, result: "fail", by: "rev", at_ms: 20 },
              ],
            },
          }),
        ],
      },
    ],
  }).missions[0].features[0];
  assert.equal(partly.state, "implemented");
  assert.equal(
    verificationNote(partly),
    "latest pass by lead; another landed objective is not verified",
  );
});

test("gaps name the objective that is behind, not a percentage", () => {
  assert.equal(
    gapText({ kind: "unverified", objectives: [1, 2], detail: null }, 4),
    "landed, not verified: 4/001, 4/002",
  );
  assert.equal(
    gapText({ kind: "not_deployed", objectives: [3], detail: null }, 4),
    "landed after the newest successful deploy: 4/003",
  );
  assert.equal(
    gapText({ kind: "live_not_observable", objectives: [], detail: null }, 6),
    "no deploy ships this source: live is not observable",
  );
  assert.equal(
    gapText({ kind: "no_task", objectives: [], detail: null }, 4),
    "no task has ever been assigned",
  );
  assert.equal(objectiveName(4, 3), "4/003");
  assert.equal(objectiveName(4, null), "objective ?");
});

test("an owner-landed capability's gaps say what they are about in their detail", () => {
  const detail =
    "last changed by gated owner landing 453cc14134a1 (request 230398); no objective verification is recorded for it";
  assert.equal(gapText({ kind: "unverified", objectives: [], detail }, 4), detail);
  const waiting = "gated owner landing 453cc14134a1 landed after the newest successful deploy";
  assert.equal(gapText({ kind: "not_deployed", objectives: [], detail: waiting }, 4), waiting);
  const behind =
    "the domain names no objective; 1 of its 2 direct capabilities are not yet live and verified";
  assert.equal(gapText({ kind: "children_behind", objectives: [], detail: behind }, 4), behind);
});

test("a landing reads as what landed it: a task, a solve on the base, or a gated owner landing", () => {
  const landing = (value: Partial<FeatureLanding>): FeatureLanding => ({
    objective: 3,
    task: 12,
    kind: "landed",
    at_ms: 1_000,
    event: 40,
    commit: "453cc14134a1bd51459f0358bbc131eaf225a3bb",
    base: null,
    pr: null,
    ...value,
  });
  assert.equal(landingLabel(landing({}), "2h ago"), "landed task #12 · 453cc14134 · 2h ago");
  assert.equal(
    landingLabel(landing({ task: null, commit: null, at_ms: null }), ""),
    "landed a task",
  );
  assert.equal(
    landingLabel(landing({ kind: "solved_on_base", task: 7 }), "5m ago"),
    "solved on the base task #7 · 453cc14134 · 5m ago",
  );
  assert.equal(
    landingLabel(landing({ kind: "solved_on_base", task: null, commit: null }), ""),
    "solved on the base a task",
  );
  const owner = landingLabel(
    landing({ kind: "owner_landing", objective: null, task: null }),
    "2h ago",
  );
  assert.equal(owner, "gated owner landing · 453cc14134 · 2h ago");
  assert.ok(!owner.includes("landed a task"));
  assert.equal(
    landingLabel(landing({ kind: "owner_landing", task: null, commit: null, at_ms: null }), ""),
    "gated owner landing",
  );
});

test("a commit on main reads as a merge with its pull request, never as a task", () => {
  const map = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        features: [
          feature({
            evidence: {
              landings: [
                {
                  kind: "main_commit",
                  objective: null,
                  task: null,
                  event: null,
                  at_ms: 1_795_954_742_000,
                  commit: "9e2d4d28121a6dd8a2fa56adce3d8ddaa71de16e",
                  base: null,
                  pr: 304,
                  commits: 148,
                },
              ],
            },
          }),
        ],
      },
    ],
  });
  const landing = map.missions[0].features[0].evidence.landings[0];
  assert.equal(landing.pr, 304);
  assert.equal(landingLabel(landing, "1d ago"), "merged on main (PR #304) · 9e2d4d2812 · 1d ago");
  assert.equal(landingLabel(landing, "", "zh"), "已合并进主干 (PR #304) · 9e2d4d2812");
  assert.equal(
    landingLabel({ ...landing, pr: null, commit: null }, ""),
    "merged on main",
  );
  assert.ok(!landingLabel(landing, "").includes("task"));
});

test("sources keep their kind and stable reference, native or external", () => {
  const map = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        features: [
          feature({
            sources: [
              { kind: "objective", ref: "objective:4/003", native: true, linked: true },
              {
                kind: "issue",
                ref: "issue:63",
                url: "https://github.com/thinkseek/spawn/issues/63",
                native: false,
                linked: false,
              },
              { kind: "request", ref: "request:owner-1", title: "the owner asked" },
            ],
          }),
        ],
      },
    ],
  });
  const sources = map.missions[0].features[0].sources;
  assert.equal(sources.length, 3);
  assert.equal(sourceLabel(sources[0]), "Objective 4/003");
  assert.equal(sourceLabel(sources[1]), "Issue #63");
  assert.equal(sourceLabel(sources[2]), "Owner request");
  assert.equal(sources[1].native, false);
  assert.equal(sources[1].url, "https://github.com/thinkseek/spawn/issues/63");
});

test("a deploy note distinguishes a failure from a live ship", () => {
  const featureWith = (deploy: Record<string, unknown>) =>
    normalizeFeatureMap({
      missions: [
        {
          id: 4,
          features: [
            feature({
              state: "live",
              planned: false,
              implemented: true,
              verified: true,
              live: true,
              evidence: { tasks: [], landings: [], verifications: [], deploy },
            }),
          ],
        },
      ],
    }).missions[0].features[0];
  assert.equal(
    deployNote(featureWith({ ok: true, head: "a".repeat(40), event: 9, at_ms: 10 })),
    `deployed ${"a".repeat(12)}`,
  );
  assert.equal(
    deployNote(featureWith({ ok: false, head: "b".repeat(40), reason: "the build failed" })),
    `deploy ${"b".repeat(12)} failed: the build failed`,
  );
  // No anchor in the evidence: the note is not a deploy claim.
  assert.equal(deployNote(featureWith(null)), "not deployed yet");
});

test("an unshipped mission and a Planned card never say deployed", () => {
  const read = (value: Record<string, unknown>) =>
    normalizeFeatureMap({ missions: [{ id: 4, features: [feature(value)] }] })
      .missions[0].features[0];
  // The newest Spawn deploy is another source's: it is not this card's.
  const last = { ok: true, head: "d".repeat(40), event: 205313, at_ms: 10 };
  const unshipped = read({
    state: "verified",
    planned: false,
    implemented: true,
    verified: true,
    live: false,
    gaps: [{ kind: "live_not_observable", objectives: [], detail: null }],
    evidence: { tasks: [], landings: [], verifications: [], deploy: null, last_deploy: last },
  });
  assert.equal(
    deployNote(unshipped),
    "no deploy ships this source: live is not observable",
  );
  const planned = read({
    state: "planned",
    gaps: [{ kind: "not_landed", objectives: [2], detail: null }],
    evidence: { tasks: [], landings: [], verifications: [], deploy: null, last_deploy: last },
  });
  assert.equal(deployNote(planned), "not deployed: nothing has landed");
  const waiting = read({
    state: "implemented",
    planned: false,
    implemented: true,
    gaps: [{ kind: "not_deployed", objectives: [2], detail: null }],
    evidence: { tasks: [], landings: [], verifications: [], deploy: null, last_deploy: last },
  });
  assert.equal(deployNote(waiting), "not deployed: landed after the newest successful deploy");
});

test("a Planned card does not claim another landed objective is unverified", () => {
  const planned = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        features: [
          feature({
            state: "planned",
            implemented: false,
            verified: false,
            gaps: [{ kind: "not_landed", objectives: [2], detail: null }],
            evidence: {
              tasks: [],
              landings: [{ objective: 1, kind: "landed", at_ms: 100 }],
              verifications: [{ objective: 1, result: "pass", by: "lead", at_ms: 150 }],
            },
          }),
        ],
      },
    ],
  }).missions[0].features[0];
  assert.equal(
    verificationNote(planned),
    "latest pass by lead; another objective has not landed",
  );
});

test("the backlog banner names unknown objectives and a mapping that still supplies capabilities", () => {
  const read = (mapping: Record<string, unknown>, features: unknown[]) =>
    normalizeFeatureMap({
      missions: [
        {
          id: 4,
          backlog: "/m/backlog",
          backlog_error: "read /m/backlog: No such file or directory",
          mapping,
          features,
        },
      ],
    }).missions[0];
  const withMapping = read({ kind: "file", path: "/m/map.json", error: null }, [
    feature({ id: "from-mapping" }),
  ]);
  assert.match(backlogExplanation(withMapping), /\/m\/backlog/);
  assert.match(backlogExplanation(withMapping), /come from its mapping/);
  assert.doesNotMatch(backlogExplanation(withMapping), /no capabilities to show/);
  const fallback = read({ kind: "objectives", path: null, error: null }, []);
  assert.match(backlogExplanation(fallback), /no capabilities to show/);
});

test("blockers and owners read as words", () => {
  assert.equal(
    blockerText(blocker({ kind: "mission_paused", reason: "owner hold" })),
    "mission paused: owner hold",
  );
  assert.equal(
    blockerText(blocker({ kind: "sent_back", task: 7, reason: "add a test" })),
    "task #7 sent back: add a test",
  );
  assert.equal(
    ownerText({
      task: 2,
      agent_id: "agent_w2",
      session_id: "session_w2",
      kind: "ephemeral",
      state: "delivered",
      since_ms: 1,
    }),
    "agent_w2 · task #2 (delivered)",
  );
  assert.equal(ownerText(null), null);
});

test("a partial answer normalizes to empty values instead of crashing", () => {
  const map = normalizeFeatureMap({ missions: [{}, { id: 6, features: [{}] }] });
  assert.equal(map.missions.length, 2);
  assert.equal(map.missions[0].backlog_error, null);
  assert.equal(map.missions[1].features[0].state, "planned");
  assert.deepEqual(map.missions[1].features[0].sources, []);
  assert.equal(map.missions[1].features[0].evidence.deploy, null);
  assert.equal(normalizeFeatureMap(null).missions.length, 0);
  // A backlog that could not be read is carried to the page, not hidden by
  // an empty answer.
  const unreadable = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        backlog: "/m/backlog",
        backlog_error: "read /m/backlog: No such file or directory",
        features: [],
      },
    ],
  }).missions[0];
  assert.equal(unreadable.backlog_error, "read /m/backlog: No such file or directory");
  assert.equal(unreadable.features.length, 0);
});

test("hierarchy, kind, tags, files, relations, and mission graph normalize cleanly", () => {
  const map = normalizeFeatureMap({
    generated_at_ms: 2000,
    missions: [
      {
        id: 4,
        text: "Spawn RSI",
        graph: {
          relations_total: 2,
          files_indexed: 3,
          shared_files: {
            "web/src/features.ts": ["feature-api", "feature-mindmap"],
          },
          hierarchy_roots: ["ui-domain", "feature-api"],
        },
        features: [
          feature({
            id: "ui-domain",
            title: "UI Domain",
            kind: "domain",
            tags: ["web", "ui"],
            files: ["web/src/App.tsx"],
          }),
          feature({
            id: "feature-mindmap",
            title: "Feature Mind Map",
            parent: "ui-domain",
            kind: "initiative",
            tags: ["web", "graph"],
            files: ["web/src/features.ts", "web/src/featuresGraph.ts"],
            relations: [
              { kind: "depends_on", target: "feature-api", label: "reads API" },
              { kind: "invalid_kind", target: "feature-api" },
              { kind: "blocks", target: "" },
            ],
          }),
          feature({
            id: "feature-api",
            title: "Feature API",
            kind: "unknown-kind",
            files: ["web/src/features.ts"],
          }),
        ],
      },
    ],
  });

  const m = map.missions[0];
  assert.equal(m.graph.relations_total, 2);
  assert.equal(m.graph.files_indexed, 3);
  assert.deepEqual(m.graph.shared_files, {
    "web/src/features.ts": ["feature-api", "feature-mindmap"],
  });
  assert.deepEqual(m.graph.hierarchy_roots, ["ui-domain", "feature-api"]);

  const mindmap = m.features[1];
  assert.equal(mindmap.parent, "ui-domain");
  assert.equal(mindmap.kind, "initiative");
  assert.deepEqual(mindmap.tags, ["web", "graph"]);
  assert.deepEqual(mindmap.files, ["web/src/features.ts", "web/src/featuresGraph.ts"]);
  assert.deepEqual(mindmap.relations, [
    { kind: "depends_on", target: "feature-api", label: "reads API" },
  ]);

  // Unknown kind falls back to "capability"; omitted fields normalize safely.
  const api = m.features[2];
  assert.equal(api.parent, null);
  assert.equal(api.kind, "capability");
  assert.deepEqual(api.tags, []);
  assert.deepEqual(api.relations, []);
});

test("zh translation cache fields, backlog_mode, i18n stats, and localized helpers normalize cleanly", () => {
  const map = normalizeFeatureMap({
    generated_at_ms: 3000,
    i18n: {
      zh_cached: 49,
      zh_total: 50,
      zh_pending: 1,
      translator_configured: true,
    },
    missions: [
      {
        id: 4,
        text: "Spawn RSI",
        text_zh: "Spawn 自主演进",
        backlog: "/home/ckl/.local/share/spawn-rsi/controllers/spawn/rsi/backlog",
        backlog_mode: "control_plane_registry",
        backlog_configured_path: "/home/ckl/.local/share/spawn-rsi/controllers/spawn/rsi/backlog",
        backlog_error: null,
        features: [
          feature({
            id: "cap-zh",
            title: "Feature Map",
            title_zh: "能力地图",
            summary: "Shows capabilities.",
            summary_zh: "展示全部能力状态。",
          }),
          feature({
            id: "cap-en-only",
            title: "Raw English Feature",
          }),
        ],
      },
    ],
  });

  assert.deepEqual(map.i18n, {
    zh_cached: 49,
    zh_total: 50,
    zh_pending: 1,
    translator_configured: true,
  });
  const mission = map.missions[0];
  assert.equal(mission.backlog_mode, "control_plane_registry");
  assert.equal(mission.backlog_error, null);
  assert.equal(missionText(mission, "zh"), "Spawn 自主演进");
  assert.equal(missionText(mission, "en"), "Spawn RSI");

  const [zhFeat, enOnly] = mission.features;
  assert.equal(featureTitle(zhFeat, "zh"), "能力地图");
  assert.equal(featureTitle(zhFeat, "en"), "Feature Map");
  assert.equal(featureSummary(zhFeat, "zh"), "展示全部能力状态。");
  assert.equal(featureSummary(zhFeat, "en"), "Shows capabilities.");
  assert.equal(featureTitle(enOnly, "zh"), "Raw English Feature");
  assert.equal(stateLabel("live", "zh"), "已上线");
  assert.equal(stateLabel("live", "en"), "Live");
  assert.match(stateBlurb("planned", "zh"), /尚未落地/);
  assert.equal(relationLabel("depends_on", "zh"), "依赖");
  assert.equal(relationLabel("depends_on", "zh", true), "被依赖");
});

test("the iteration layer is read apart from the evidence state", () => {
  const map = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        text: "Spawn RSI",
        features: [
          feature({ id: "now", iteration: "iterating" }),
          feature({ id: "done", state: "verified", iteration: "stable" }),
          feature({ id: "old" }),
          feature({ id: "odd", iteration: "shipped" }),
        ],
      },
    ],
  });
  const [now, done, old, odd] = map.missions[0].features;
  assert.equal(now.iteration, "iterating");
  assert.equal(done.iteration, "stable");
  // A row from a server that predates the field, and one with a value this
  // reader does not know, are both pending: never shown as stable unasked.
  assert.equal(old.iteration, "pending");
  assert.equal(odd.iteration, "pending");
  const layers = groupByIteration(map.missions[0].features);
  assert.deepEqual(
    layers.map((layer) => [layer.iteration, layer.features.map((item) => item.id)]),
    [
      ["iterating", ["now"]],
      ["stable", ["done"]],
      ["pending", ["old", "odd"]],
    ],
  );
  assert.equal(iterationLabel("iterating", "zh"), "迭代中");
  assert.equal(iterationLabel("stable", "zh"), "已稳定");
  assert.equal(iterationLabel("pending", "zh"), "待验证");
  assert.equal(iterationLabel("pending", "en"), "Unverified");
});

test("a control-plane registry snapshot raises no alert and reads as a quiet read-only fact", () => {
  const map = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        text: "Spawn RSI",
        backlog_mode: "control_plane_registry",
        backlog_configured_path: "/srv/spawn/backlog",
        backlog_error: null,
        mapping: { kind: "file", path: "docs/feature-map/registry.json", error: null },
        features: [feature({ id: "cap-a" })],
      },
      {
        id: 5,
        text: "Broken",
        backlog_mode: "error",
        backlog_error: "ENOENT",
        mapping: { kind: "file", path: "x.json", error: "bad json" },
        blocker: { kind: "main_red" },
        features: [],
      },
    ],
  });
  const [snapshot, broken] = map.missions;
  assert.equal(snapshot.backlog_error, null, "a snapshot is no error");
  assert.equal(broken.backlog_error, "ENOENT");

  assert.equal(backlogModeLabel("control_plane_registry", "zh"), "控制面只读快照");
  assert.equal(backlogModeLabel("control_plane_registry", "en"), "Control-plane snapshot");
  assert.match(backlogModeNote("control_plane_registry", "zh") ?? "", /只读快照/);
  assert.doesNotMatch(backlogModeNote("control_plane_registry", "zh") ?? "", /错误|失败/);
  assert.equal(backlogModeLabel(null, "zh"), null);
  assert.equal(backlogModeLabel("error", "zh"), "backlog 读取失败");
  for (const mode of ["local", "local_fallback", "control_plane_registry", "error"] as const) {
    assert.ok(backlogModeLabel(mode, "en"));
    assert.ok(backlogModeNote(mode, "zh"));
  }
});

test("evidence lines, gaps and kinds read in Chinese while English stays the default", () => {
  const live = normalizeFeatureMap({
    missions: [
      {
        id: 4,
        features: [
          feature({
            id: "a",
            state: "live",
            implemented: true,
            live: true,
            evidence: {
              tasks: [],
              landings: [{ kind: "landed", task: 12, commit: "abcdef1234567" }],
              verifications: [],
              deploy: { ok: true, head: "a47f33d2abcdef" },
            },
          }),
        ],
      },
    ],
  }).missions[0].features[0];
  assert.equal(verificationNote(live, "zh"), "从未验证");
  assert.equal(verificationNote(live), "never verified");
  assert.equal(deployNote(live, "zh"), "已部署 a47f33d2abcd");
  assert.equal(deployNote(live), "deployed a47f33d2abcd");
  const landing = live.evidence.landings[0];
  assert.equal(landingLabel(landing, "1h ago", "zh"), "已落地 任务 #12 · abcdef1234 · 1h ago");
  assert.equal(landingLabel(landing, ""), "landed task #12 · abcdef1234");
  assert.equal(
    gapText({ kind: "not_landed", objectives: [3], detail: null }, 4, "zh"),
    "尚未落地：4/003",
  );
  assert.equal(gapText({ kind: "not_landed", objectives: [3], detail: null }, 4), "not landed: 4/003");
  assert.equal(featureKindLabel("domain", "zh"), "领域");
  assert.equal(featureKindLabel("research-initiative", "zh"), "研究计划");
  assert.equal(featureKindLabel("domain", "en"), "domain");
});

test("unmapped objectives normalize canonical id or legacy objective field", () => {
  const map = normalizeFeatureMap({
    missions: [
      {
        id: 1,
        unmapped: [
          { objective: 12, title: "Legacy field", status: "open" },
          { id: 13, objective: 13, title: "Dual field", status: "open" },
          { id: 14, title: "Canonical id only", status: "open" },
        ],
      },
    ],
  });
  const unmapped = map.missions[0].unmapped;
  assert.deepEqual(
    unmapped.map((item) => item.id),
    [12, 13, 14],
  );
  assert.deepEqual(
    unmapped.map((item) => objectiveName(1, item.id)),
    ["1/012", "1/013", "1/014"],
  );
});

test("blockers format active and stale main_red contexts in Chinese and English", () => {
  const activeRed = blocker({
    kind: "main_red",
    scenario: "check-tests.sh",
    main: "163aba1800000000000000000000000000000000",
    current_main: "163aba1800000000000000000000000000000000",
    stale: false,
    failure_count: 2,
    failures: ["t1", "t2"],
  });
  assert.equal(
    blockerText(activeRed, "zh"),
    "主干 163aba18 检查 check-tests.sh 失败（2 项失败）",
  );
  assert.equal(
    blockerText(activeRed, "en"),
    "main is red on check-tests.sh (163aba18) · 2 failed",
  );

  const staleRed = blocker({
    kind: "main_red",
    scenario: "check-tests.sh",
    main: "163aba1800000000000000000000000000000000",
    current_main: "efcd63cb00000000000000000000000000000000",
    stale: true,
    failure_count: 1,
    failures: ["t1"],
  });
  assert.equal(
    blockerText(staleRed, "zh"),
    "旧基线 163aba18 的 check-tests.sh 检查曾失败（当前已推进至 efcd63cb，等待复测）",
  );
  assert.equal(
    blockerText(staleRed, "en"),
    "main was red on check-tests.sh at 163aba18 (now at efcd63cb, awaiting re-check)",
  );

  assert.equal(
    blockerText(blocker({ kind: "main_red", scenario: "check-web" }), "zh"),
    "主干检查 check-web 失败",
  );
  assert.equal(
    blockerText(blocker({ kind: "mission_paused", reason: "人工暂停" }), "zh"),
    "任务已暂停：人工暂停",
  );
  assert.equal(
    blockerText(blocker({ kind: "mission_halted", reason: "gate failed" }), "zh"),
    "任务已中止：gate failed",
  );
  assert.equal(
    blockerText(blocker({ kind: "sent_back", task: 7, reason: "补测试" }), "zh"),
    "任务 #7 已退回修改：补测试",
  );
});

test("removed legacy chain and deploy fields are stripped from normalized map", () => {
  const proofA = "sha256:" + "a".repeat(64);
  const rootProof = "sha256:" + "f".repeat(64);
  const map = normalizeFeatureMap({
    main_landings: { head: "0".repeat(40), pr: 99 },
    missions: [
      {
        id: 7,
        shipped_by_deploy: true,
        main_landings: { head: "0".repeat(40) },
        graph: {
          relations_total: 2,
          files_indexed: 3,
          shared_files: {},
          hierarchy_roots: ["dom"],
          production_edges: 1,
          excluded_test_edges: 2,
          chain_verified_count: 1,
          chain_pending_count: 1,
          root_proof_hash: "sha256:" + "b".repeat(64),
          single_truth_counts: {
            undefined: 1,
            unproven: 0,
            verified: 1,
            live: 0,
            unverified_live_drift: 0,
          },
          single_truth_root_proof_hash: rootProof,
        },
        features: [
          feature({
            id: "leaf-a",
            chain_verified: true,
            chain_proof: { kind: "verified", proof_hash: "sha256:" + "c".repeat(64) },
            single_truth: { kind: "verified", commit: "2".repeat(40), proof_hash: proofA },
          }),
          feature({
            id: "dom",
            kind: "domain",
            chain_verified: false,
            chain_proof: { kind: "pending", reason: "legacy" },
            single_truth: { kind: "undefined" },
          }),
        ],
      },
    ],
  });
  const m = map.missions[0];
  assert.equal("main_landings" in map, false);
  assert.equal("main_landings" in m, false);
  assert.equal("shipped_by_deploy" in m, false);
  assert.equal("production_edges" in m.graph, false);
  assert.equal("excluded_test_edges" in m.graph, false);
  assert.equal("chain_verified_count" in m.graph, false);
  assert.equal("chain_pending_count" in m.graph, false);
  assert.equal("root_proof_hash" in m.graph, false);
  assert.equal("chain_verified" in m.features[0], false);
  assert.equal("chain_proof" in m.features[0], false);
  assert.equal("chain_verified" in m.features[1], false);
  assert.equal("chain_proof" in m.features[1], false);
  assert.deepEqual(m.graph.single_truth_counts, {
    undefined: 1,
    unproven: 0,
    verified: 1,
    live: 0,
    unverified_live_drift: 0,
  });
  assert.equal(m.graph.single_truth_root_proof_hash, rootProof);
  assert.deepEqual(m.features[0].single_truth, {
    kind: "verified",
    commit: "2".repeat(40),
    proof_hash: proofA,
  });
  assert.deepEqual(m.features[1].single_truth, { kind: "undefined" });
});

test("single_truth closed ADT normalizes all 5 variants, counts, root proof, and fail-closed checks", () => {
  const commitA = "a".repeat(40);
  const commitB = "b".repeat(40);
  const proofA = "sha256:" + "1".repeat(64);
  const proofB = "sha256:" + "2".repeat(64);
  const rootProof = "sha256:" + "f".repeat(64);
  const map = normalizeFeatureMap({
    missions: [
      {
        id: 11,
        graph: {
          single_truth_counts: {
            undefined: 1,
            unproven: 1,
            verified: 1,
            live: 1,
            unverified_live_drift: 1,
          },
          single_truth_root_proof_hash: rootProof,
        },
        features: [
          feature({ id: "u", single_truth: { kind: "undefined" } }),
          feature({
            id: "p",
            single_truth: {
              kind: "unproven",
              reason: "unverified dependencies: u",
              missing_children: ["c1"],
              unverified_dependencies: ["u"],
            },
          }),
          feature({
            id: "v",
            single_truth: { kind: "verified", commit: commitA, proof_hash: proofA },
          }),
          feature({
            id: "l",
            single_truth: { kind: "live", commit: commitB, proof_hash: proofB, deploy_event: 42 },
          }),
          feature({
            id: "d",
            single_truth: {
              kind: "unverified_live_drift",
              deploy_event: 41,
              reason: "landed task #41 on deploy anchor lacks cryptographic chain proof",
            },
          }),
        ],
      },
      {
        id: 12,
        features: [
          feature({
            id: "bad-verified",
            single_truth: { kind: "verified", commit: "", proof_hash: proofA },
          }),
          feature({
            id: "bad-live",
            single_truth: { kind: "live", commit: commitB, proof_hash: "", deploy_event: 7 },
          }),
          feature({
            id: "bad-live-no-event",
            single_truth: { kind: "live", commit: commitB, proof_hash: proofB },
          }),
          feature({
            id: "bad-drift-no-event",
            single_truth: { kind: "unverified_live_drift", reason: "missing event" },
          }),
          feature({
            id: "bad-kind",
            single_truth: { kind: "shipped" },
          }),
        ],
      },
    ],
  });

  const m11 = map.missions[0];
  assert.deepEqual(m11.graph.single_truth_counts, {
    undefined: 1,
    unproven: 1,
    verified: 1,
    live: 1,
    unverified_live_drift: 1,
  });
  assert.equal(m11.graph.single_truth_root_proof_hash, rootProof);
  assert.deepEqual(m11.features[0].single_truth, { kind: "undefined" });
  assert.deepEqual(m11.features[1].single_truth, {
    kind: "unproven",
    reason: "unverified dependencies: u",
    missing_children: ["c1"],
    unverified_dependencies: ["u"],
  });
  assert.deepEqual(m11.features[2].single_truth, {
    kind: "verified",
    commit: commitA,
    proof_hash: proofA,
  });
  assert.deepEqual(m11.features[3].single_truth, {
    kind: "live",
    commit: commitB,
    proof_hash: proofB,
    deploy_event: 42,
  });
  assert.deepEqual(m11.features[4].single_truth, {
    kind: "unverified_live_drift",
    deploy_event: 41,
    reason: "landed task #41 on deploy anchor lacks cryptographic chain proof",
  });

  const grouped = groupByTruth(m11.features);
  assert.deepEqual(
    grouped.map((col) => [col.kind, col.features.map((f) => f.id)]),
    [
      ["undefined", ["u"]],
      ["unproven", ["p"]],
      ["verified", ["v"]],
      ["live", ["l"]],
      ["unverified_live_drift", ["d"]],
    ],
  );
  assert.deepEqual(countSingleTruth(m11.features), m11.graph.single_truth_counts);

  // Malformed verified / live / drift / unknown variants fail closed to unproven.
  const m12 = map.missions[1];
  for (const entry of m12.features) {
    assert.equal(entry.single_truth.kind, "unproven", `${entry.id} must fail closed`);
  }
  assert.deepEqual(m12.graph.single_truth_counts, {
    undefined: 0,
    unproven: 5,
    verified: 0,
    live: 0,
    unverified_live_drift: 0,
  });

  for (const kind of FEATURE_TRUTH_KINDS) {
    assert.ok(TRUTH_INFO[kind]);
    assert.ok(featureTruthLabel(kind, "en").length > 0);
    assert.ok(featureTruthLabel(kind, "zh").length > 0);
    assert.ok(featureTruthBlurb(kind, "en").length > 0);
    assert.ok(featureTruthBlurb(kind, "zh").length > 0);
  }
  assert.match(featureTruthDetail(m11.features[3].single_truth, "en"), /deploy #42/);
  assert.match(featureTruthDetail(m11.features[4].single_truth, "zh"), /未验线上漂移/);
});

test("missing or malformed single_truth fails closed to unproven regardless of legacy flags", () => {
  const map = normalizeFeatureMap({
    live_anchor: { event: 88, ok: true, head: "c".repeat(40) },
    main_landings: { head: "c".repeat(40), pr: 12 },
    missions: [
      {
        id: 5,
        shipped_by_deploy: true,
        graph: {},
        features: [
          feature({ id: "missing-planned", state: "planned" }),
          feature({
            id: "missing-impl",
            state: "implemented",
            implemented: true,
            chain_verified: true,
            chain_proof: {
              kind: "verified",
              proof_hash: "sha256:" + "1".repeat(64),
            },
          }),
          feature({
            id: "null-verified",
            state: "verified",
            implemented: true,
            verified: true,
            single_truth: null,
          }),
          feature({
            id: "array-live",
            state: "live",
            implemented: true,
            verified: true,
            live: true,
            single_truth: ["live"],
            evidence: {
              tasks: [],
              landings: [],
              verifications: [],
              deploy: { event: 91, ok: true, head: "d".repeat(40) },
            },
          }),
          feature({
            id: "string-live",
            state: "live",
            implemented: true,
            live: true,
            single_truth: "live",
          }),
        ],
      },
    ],
  });

  const mission = map.missions[0];
  for (const entry of mission.features) {
    assert.deepEqual(entry.single_truth, {
      kind: "unproven",
      reason: "missing or malformed single_truth payload",
    });
  }
  assert.deepEqual(mission.graph.single_truth_counts, {
    undefined: 0,
    unproven: mission.features.length,
    verified: 0,
    live: 0,
    unverified_live_drift: 0,
  });
  assert.equal(mission.graph.single_truth_root_proof_hash, null);
});

test("a review mission's live main mapping and backlog_mode none normalize", () => {
  const map = normalizeFeatureMap({
    missions: [
      {
        id: 8,
        text: "Project",
        backlog_mode: "none",
        backlog_error: null,
        mapping: { kind: "file", path: "main:docs/feature-map/registry.json", error: null, live: true, head: "e".repeat(40) },
        features: [feature({ id: "domain-core" })],
      },
      { id: 9, text: "Old", mapping: { kind: "file", path: "/m/registry.json", error: null } },
    ],
  });
  const [live, old] = map.missions;
  assert.equal(live.backlog_mode, "none");
  assert.equal(live.mapping.live, true);
  assert.equal(live.mapping.head, "e".repeat(40));
  assert.equal(backlogModeLabel("none", "en"), "No backlog");
  assert.equal(backlogModeLabel("none", "zh"), "无 backlog");
  assert.equal(old.mapping.live, false);
  assert.equal(old.mapping.head, null);
});

test("root intent clauses and derives_from normalize, and malformed clauses are dropped", () => {
  const map = normalizeFeatureMap({
    generated_at_ms: 1,
    missions: [
      {
        id: 4,
        intent: [
          { id: "intent-a", statement: "Ship it.", examples: ["e1"], counterexamples: ["c1"] },
          { id: "intent-b", statement: "Trace it." },
          { id: "", statement: "no id" },
          { id: "intent-c", statement: "" },
          "not a clause",
        ],
        features: [
          { id: "cap-a", title: "A", derives_from: ["intent-a", 7, ""] },
          { id: "cap-b", title: "B" },
        ],
      },
    ],
  });
  const mission = map.missions[0];
  assert.deepEqual(mission.intent.map((clause) => clause.id), ["intent-a", "intent-b"]);
  assert.deepEqual(mission.intent[0], {
    id: "intent-a",
    statement: "Ship it.",
    examples: ["e1"],
    counterexamples: ["c1"],
  });
  assert.deepEqual(mission.intent[1].examples, []);
  assert.deepEqual(mission.intent[1].counterexamples, []);
  assert.deepEqual(mission.features[0].derives_from, ["intent-a"]);
  assert.deepEqual(mission.features[1].derives_from, []);

  // Legacy payloads omit both fields: a mission has no clauses, a feature no link.
  const legacy = normalizeFeatureMap({
    generated_at_ms: 1,
    missions: [{ id: 7, features: [{ id: "cap-old", title: "Old" }] }],
  }).missions[0];
  assert.deepEqual(legacy.intent, []);
  assert.deepEqual(legacy.features[0].derives_from, []);
});

test("featuresForIntent and intentClauseSummary select clauses and count verdicts", () => {
  const mission = normalizeFeatureMap({
    generated_at_ms: 1,
    missions: [
      {
        id: 4,
        features: [
          {
            id: "cap-a",
            title: "A",
            derives_from: ["intent-a"],
            single_truth: { kind: "verified", commit: "a".repeat(7), proof_hash: "sha256:a" },
          },
          {
            id: "cap-b",
            title: "B",
            derives_from: ["intent-b"],
            single_truth: { kind: "undefined" },
          },
          {
            id: "cap-c",
            title: "C",
            derives_from: ["intent-a"],
            single_truth: {
              kind: "live",
              commit: "b".repeat(7),
              proof_hash: "sha256:b",
              deploy_event: 5,
            },
          },
        ],
      },
    ],
  }).missions[0];

  assert.deepEqual(
    featuresForIntent(mission.features, { kind: "all" }).map((feature) => feature.id),
    ["cap-a", "cap-b", "cap-c"],
  );
  assert.deepEqual(
    featuresForIntent(mission.features, { kind: "clause", clause_id: "intent-a" }).map(
      (feature) => feature.id,
    ),
    ["cap-a", "cap-c"],
  );
  assert.deepEqual(intentClauseSummary(mission.features, "intent-a"), {
    total: 2,
    verified: 1,
    live: 1,
  });
  assert.deepEqual(intentClauseSummary(mission.features, "intent-b"), {
    total: 1,
    verified: 0,
    live: 0,
  });
  assert.deepEqual(intentClauseSummary(mission.features, "intent-missing"), {
    total: 0,
    verified: 0,
    live: 0,
  });
});

test("an objective's adt_contract normalizes fail-closed and defaults to null", () => {
  const map = normalizeFeatureMap({
    generated_at_ms: 1,
    missions: [
      {
        id: 1,
        text: "M",
        features: [
          feature({
            id: "cap",
            objective_rows: [
              {
                id: 1,
                title: "Rich",
                status: "open",
                adt_contract: {
                  summary: "  one closed enum  ",
                  types: [" enum Kind ", "", "struct Row"],
                  invariants: [" no duplicate rows "],
                },
              },
              { id: 2, title: "Legacy", status: "open" },
              { id: 3, title: "Blank", status: "open", adt_contract: { summary: "   " } },
              { id: 4, title: "Wrong", status: "open", adt_contract: { summary: 7 } },
            ],
          }),
        ],
        unmapped: [],
      },
    ],
  });
  const rows = map.missions[0].features[0].objective_rows;
  assert.deepEqual(rows[0].adt_contract, {
    summary: "one closed enum",
    types: ["enum Kind", "struct Row"],
    invariants: ["no duplicate rows"],
  });
  assert.equal(rows[1].adt_contract, null, "a legacy row without the field is null");
  assert.equal(rows[2].adt_contract, null, "a blank summary fails closed");
  assert.equal(rows[3].adt_contract, null, "a non-string summary fails closed");
  assert.equal(normalizeAdtContract(null), null);
  assert.equal(normalizeAdtContract("adt"), null);
  assert.equal(normalizeAdtContract({ summary: "" }), null);
  assert.deepEqual(normalizeAdtContract({ summary: "s" }), {
    summary: "s",
    types: [],
    invariants: [],
  });
});

test("release evidence keeps deploy, baseline, verification and runtime apart", () => {
  const head = "a".repeat(40);
  const base = "b".repeat(40);
  const map = normalizeFeatureMap({
    generated_at_ms: 1_000,
    live_anchor: { event: 9, ok: true, head, at_ms: 900 },
    missions: [
      {
        id: 4,
        text: "Mission",
        release_evidence: {
          deploy: { event: 9, head, at_ms: 900 },
          baseline: { commit: base, signed: true, at_ms: 800 },
          verification: {
            state: "unproven",
            counts: { live: 0, verified: 1, unproven: 2 },
            root_proof_hash: null,
            source: "single_truth",
          },
          runtime: {
            state: "red",
            source: "main_red",
            scenario: "check-tests.sh",
            failures: ["spawn_core::fold::refold_matches"],
          },
        },
        features: [
          {
            id: "cap",
            title: "Cap",
            single_truth: {
              kind: "unproven",
              reason: "no cryptographically verified task for feature",
              cause: "missing_signature",
              next_step: "Run the trusted gate verifier on the deployed commit.",
            },
            release_evidence: {
              deploy: { event: 9, head, at_ms: 900 },
              baseline: { commit: base, signed: false, at_ms: null },
              verification: { state: "missing", commit: null, proof_hash: null, source: "none" },
              runtime: { state: "unknown", source: "none" },
            },
          },
          { id: "legacy", title: "Legacy" },
        ],
      },
    ],
  });
  const mission = map.missions[0];
  assert.deepEqual(mission.release_evidence.deploy, { event: 9, head, at_ms: 900 });
  assert.equal(mission.release_evidence.baseline?.signed, true);
  assert.equal(mission.release_evidence.verification.counts.unproven, 2);
  assert.equal(mission.release_evidence.runtime.state, "red");
  assert.deepEqual(mission.release_evidence.runtime.failures, [
    "spawn_core::fold::refold_matches",
  ]);

  const cap = mission.features[0];
  assert.equal(cap.release_evidence.runtime.state, "unknown");
  assert.equal(cap.release_evidence.verification.source, "none");
  assert.equal(cap.release_evidence.baseline?.signed, false);
  assert.equal(cap.single_truth.kind, "unproven");
  if (cap.single_truth.kind === "unproven") {
    assert.equal(cap.single_truth.cause, "missing_signature");
    assert.match(cap.single_truth.next_step ?? "", /trusted gate verifier/);
  }

  // A server without the field still renders: unknown, never a failure.
  assert.equal(mission.features[1].release_evidence.runtime.state, "unknown");
  assert.equal(mission.features[1].release_evidence.verification.source, "none");
  assert.equal(
    TRUTH_INFO.unverified_live_drift.badge.includes("destructive"),
    false,
    "missing proof is not styled as a runtime failure",
  );
});

test("issue #754 normalizes baseline TTL states and per-feature online runtime probes", () => {
  const head = "c".repeat(40);
  const map = normalizeFeatureMap({
    generated_at_ms: 2_000,
    missions: [
      {
        id: 4,
        text: "Spawn",
        release_evidence: {
          deploy: { event: 12, head, at_ms: 1_500 },
          baseline: {
            commit: head,
            signed: true,
            issued_at_ms: 1_000,
            expires_at_ms: 1_900,
            at_ms: 1_005,
            ttl_state: "rollback_grace",
            rollback_grace_until_ms: 2_500,
          },
          verification: { state: "live", counts: { live: 2 }, root_proof_hash: "sha256:aa", source: "single_truth" },
          runtime: {
            state: "unknown",
            source: "partial_probes",
            observed_features: 1,
            healthy_features: 1,
            red_features: 0,
            unobserved_features: 1,
          },
        },
        features: [
          {
            id: "cap-observed",
            title: "Observed",
            single_truth: { kind: "live", commit: head, proof_hash: "sha256:11", deploy_event: 12 },
            release_evidence: {
              deploy: { event: 12, head, at_ms: 1_500 },
              baseline: {
                commit: head,
                signed: true,
                issued_at_ms: 1_000,
                expires_at_ms: 1_900,
                at_ms: 1_005,
                ttl_state: "rollback_grace",
                rollback_grace_until_ms: 2_500,
              },
              verification: { state: "live", commit: head, proof_hash: "sha256:11", source: "signed_baseline" },
              runtime: {
                state: "healthy",
                source: "http_probe",
                target_kind: "route",
                target: "/api/features",
                commit: head,
                at_ms: 1_800,
                expires_at_ms: 2_400,
                detail: "200 OK",
              },
            },
          },
          {
            id: "cap-expired-probe",
            title: "Expired Probe",
            single_truth: {
              kind: "unproven",
              reason: "signed baseline expired",
              cause: "stale_signature",
              next_step: "Re-run the trusted gate verifier on the deployed commit to issue a fresh signed baseline.",
            },
            release_evidence: {
              deploy: { event: 12, head, at_ms: 1_500 },
              baseline: {
                commit: head,
                signed: true,
                issued_at_ms: 100,
                expires_at_ms: 500,
                at_ms: 105,
                ttl_state: "expired",
                stale_reason: "signed baseline expired",
              },
              verification: { state: "stale", commit: null, proof_hash: null, source: "none" },
              runtime: {
                state: "unknown",
                source: "expired",
                stale: true,
                target_kind: "file",
                target: "crates/a/lib.rs",
                at_ms: 1_100,
                expires_at_ms: 1_400,
              },
            },
          },
        ],
      },
    ],
  });
  const mission = map.missions[0];
  assert.equal(mission.release_evidence.baseline?.ttl_state, "rollback_grace");
  assert.equal(mission.release_evidence.baseline?.rollback_grace_until_ms, 2_500);
  assert.equal(mission.release_evidence.runtime.state, "unknown");
  assert.equal(mission.release_evidence.runtime.healthy_features, 1);
  assert.equal(mission.release_evidence.runtime.unobserved_features, 1);

  const obs = mission.features[0];
  assert.equal(obs.release_evidence.runtime.state, "healthy");
  assert.equal(obs.release_evidence.runtime.target_kind, "route");
  assert.equal(obs.release_evidence.runtime.target, "/api/features");
  assert.equal(obs.release_evidence.runtime.detail, "200 OK");

  const exp = mission.features[1];
  assert.equal(exp.release_evidence.baseline?.ttl_state, "expired");
  assert.equal(exp.release_evidence.runtime.state, "unknown");
  assert.equal(exp.release_evidence.runtime.stale, true);
});
