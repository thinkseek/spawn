import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import ts from "typescript";

import { buildArchitectureModel, entityRelationRole } from "../src/architectureModel.ts";
import { normalizeFeatureMap } from "../src/features.ts";
import { buildRelationIndex } from "../src/featuresGraph.ts";

const { features: registry } = JSON.parse(
  readFileSync(new URL("../../docs/feature-map/registry.json", import.meta.url), "utf8"),
) as {
  features: Array<{
    id: string;
    title: string;
    summary?: string;
    kind: string;
    parent?: string;
    files: string[];
    relations: Array<{ kind: string; target: string }>;
  }>;
};
const { entries } = JSON.parse(
  readFileSync(new URL("../../docs/feature-map/translations.zh.json", import.meta.url), "utf8"),
) as { entries: Record<string, { id: string; title_zh: string; summary_zh?: string }> };
const translations = new Map(Object.values(entries).map((entry) => [entry.id, entry]));
const realFeatures = registry.map((feature) => ({ ...feature, ...translations.get(feature.id) }));
const states = ["planned", "implemented", "verified", "live"] as const;

function modelFor(features: ReadonlyArray<Record<string, unknown>>, id = 4) {
  const [mission] = normalizeFeatureMap({
    missions: [{ id, text: id === 4 ? "Spawn" : "Library operations", features }],
  }).missions;
  return buildArchitectureModel(mission, buildRelationIndex(mission.features));
}

function assertSymmetric(model: ReturnType<typeof modelFor>) {
  const entities = Object.values(model.entityById);
  for (const entity of entities) {
    for (const direction of [entity.upstreamEntityIds, entity.downstreamEntityIds]) {
      assert.ok(!direction.includes(entity.id), `${entity.id} links to itself`);
      assert.equal(new Set(direction).size, direction.length, `${entity.id} has duplicate links`);
      for (const id of direction) assert.ok(model.entityById[id], `${entity.id} links to missing ${id}`);
    }
    for (const other of entities) {
      assert.equal(
        entity.upstreamEntityIds.includes(other.id),
        other.downstreamEntityIds.includes(entity.id),
        `${other.id} → ${entity.id}`,
      );
    }
  }
}

test("the Spawn registry maps into eight runtime entities across five layers and a foundation strip", () => {
  const model = modelFor(realFeatures);
  assert.equal(model.mode, "canonical");
  assert.equal(model.runtimeLayerCount, 5);
  assert.equal(model.runtimeEntityCount, 8);
  assert.equal(model.foundationEntityCount, 2);
  assert.deepEqual(model.layers.map(({ id, entities }) => [id, entities.length]), [
    ["interface", 2], ["control", 2], ["observation", 1], ["ledger", 1], ["execution", 2], ["foundation", 2],
  ]);
  const entities = model.layers.flatMap((layer) => layer.entities);
  assert.equal(new Set(entities.map(({ id }) => id)).size, entities.length);
  for (const entity of entities) {
    assert.equal(model.entityById[entity.id], entity);
    for (const text of [
      entity.titleZh, entity.titleEn, entity.carrierZh, entity.carrierEn,
      entity.responsibilityZh, entity.responsibilityEn, entity.boundaryZh, entity.boundaryEn,
    ]) {
      assert.ok(text.trim(), `${entity.id} has an empty architecture label`);
    }
  }
  const cli = model.entityById["entity-cli-api"].features.find((feature) => feature.id === "cap-cli-entrypoint");
  assert.ok(cli?.title_zh);
  assert.equal(cli.title_zh, translations.get(cli.id)?.title_zh);
  assert.ok(cli.summary_zh);
  assert.equal(cli.summary_zh, translations.get(cli.id)?.summary_zh);
});

test("every real capability is mapped once and the architecture counts unique registry paths", () => {
  const model = modelFor(realFeatures);
  const parentIds = new Set(registry.map(({ parent }) => parent));
  const expected = registry.filter(({ kind, id }) => kind !== "domain" || !parentIds.has(id));
  const entities = Object.values(model.entityById);
  const bound = entities.flatMap((entity) => entity.features);
  assert.deepEqual(bound.map(({ id }) => id).sort(), expected.map(({ id }) => id).sort());
  assert.equal(model.totalMappedFeatures, expected.length);
  assert.equal(model.totalFiles, new Set(registry.flatMap(({ files }) => files)).size);
  for (const entity of entities) {
    assert.equal(entity.totalFeatures, entity.features.length);
    assert.equal(entity.totalFiles, new Set(entity.features.flatMap(({ files }) => files)).size, entity.id);
  }
  assert.ok(entities.reduce((sum, entity) => sum + entity.totalFiles, 0) > model.totalFiles);
});

test("status, blocker, and ownership rollups follow refreshed feature-map data", () => {
  const features = realFeatures.map((feature, index) => ({
    ...feature,
    state: states[index % states.length],
    blocked: index % 3 === 0 ? { kind: "main_red", reason: "check-web" } : null,
    unowned: index % 5 === 0,
  }));
  const model = modelFor(features);
  const dataById = new Map(features.map((feature) => [feature.id, feature]));
  for (const entity of Object.values(model.entityById)) {
    const assigned = entity.features.map(({ id }) => dataById.get(id)!);
    assert.deepEqual(entity.counts, Object.fromEntries(
      states.map((state) => [state, assigned.filter((feature) => feature.state === state).length]),
    ));
    assert.equal(entity.blockedCount, assigned.filter(({ blocked }) => blocked).length);
    assert.equal(entity.unownedCount, assigned.filter(({ unowned }) => unowned).length);
  }

  const cli = features.find((feature) => feature.id === "cap-cli-entrypoint")!;
  const state = cli.state === "live" ? "implemented" : "live";
  const refreshed = modelFor(features.map((feature) => feature === cli ? { ...cli, state } : feature));
  const before = model.entityById["entity-cli-api"].counts;
  const after = refreshed.entityById["entity-cli-api"].counts;
  assert.equal(after[state], before[state] + 1);
  assert.equal(after[cli.state], before[cli.state] - 1);
});

test("real upstream and downstream links are symmetric and define the focused relation roles", () => {
  const model = modelFor(realFeatures);
  const entities = model.entityById;
  assertSymmetric(model);
  // Spawn's real runtime topology: Web Console -> Control Plane API & CLI -> Event Ledger,
  // and foundation entities have zero runtime dependency edges.
  assert.deepEqual(entities["entity-edge-web"].upstreamEntityIds, ["entity-cli-api"]);
  assert.deepEqual(entities["entity-edge-web"].downstreamEntityIds, []);
  assert.deepEqual(entities["entity-cli-api"].upstreamEntityIds, ["entity-event-ledger"]);
  assert.deepEqual(entities["entity-cli-api"].downstreamEntityIds, ["entity-edge-web"]);
  assert.deepEqual(entities["entity-foundation-base"].upstreamEntityIds, []);
  assert.deepEqual(entities["entity-foundation-base"].downstreamEntityIds, []);
  assert.deepEqual(entities["entity-evolution-initiatives"].upstreamEntityIds, []);
  assert.deepEqual(entities["entity-evolution-initiatives"].downstreamEntityIds, []);

  assert.equal(entityRelationRole("entity-orchestrator", "entity-orchestrator", entities), "focused");
  assert.equal(entityRelationRole("entity-orchestrator", "entity-event-ledger", entities), "upstream");
  assert.equal(entityRelationRole("entity-orchestrator", "entity-ops-governance", entities), "downstream");
  assert.equal(entityRelationRole("entity-orchestrator", "entity-edge-web", entities), "neutral");
  assert.equal(entityRelationRole("entity-cli-api", "entity-edge-web", entities), "downstream");
  assert.equal(entityRelationRole("entity-edge-web", "entity-cli-api", entities), "upstream");
  assert.equal(entityRelationRole("entity-orchestrator", "entity-foundation-base", entities), "neutral");
  assert.equal(entityRelationRole(null, "entity-orchestrator", entities), "neutral");
});

test("a refreshed cross-entity blocks relation adds one upstream prerequisite and same-entity blocks add none", () => {
  const before = modelFor(realFeatures);
  assert.ok(!before.entityById["entity-edge-web"].upstreamEntityIds.includes("entity-event-ledger"));
  const source = realFeatures.find((feature) => feature.id === "cap-postgres-event-log")!;
  const refreshed = modelFor(realFeatures.map((feature) => feature === source ? {
    ...source,
    relations: [
      ...source.relations,
      { kind: "blocks", target: "cap-web-dashboard" },
      { kind: "blocks", target: "cap-web-shell-design-system" },
      { kind: "blocks", target: "cap-storage-lifecycle" },
    ],
  } : feature));
  assertSymmetric(refreshed);
  assert.deepEqual(
    refreshed.entityById["entity-edge-web"].upstreamEntityIds.filter(
      (id) => !before.entityById["entity-edge-web"].upstreamEntityIds.includes(id),
    ),
    ["entity-event-ledger"],
  );
  assert.ok(refreshed.entityById["entity-event-ledger"].downstreamEntityIds.includes("entity-edge-web"));
});

test("canonical fallbacks inherit the nearest registered capability or domain and keep orphans", () => {
  const featureEdits = [
    { id: "extra-api", parent: "cap-serve-http-api", files: ["new/shared.ts"] },
    { id: "extra-api-leaf", parent: "extra-api", files: ["new/shared.ts"] },
    { id: "extra-core", parent: "domain-core-runtime" },
    { id: "extra-root", files: ["new/shared.ts"] },
  ];
  const before = modelFor(realFeatures);
  const model = modelFor([...realFeatures, ...featureEdits]);
  const owners = (id: string) => Object.values(model.entityById).filter(
    (entity) => entity.features.some((feature) => feature.id === id),
  ).map((entity) => entity.id);
  assert.equal(model.mode, "canonical");
  assert.deepEqual(owners("extra-api"), ["entity-cli-api"]);
  assert.deepEqual(owners("extra-api-leaf"), ["entity-cli-api"]);
  assert.deepEqual(owners("extra-core"), ["entity-orchestrator"]);
  assert.deepEqual(owners("extra-root"), ["entity-foundation-base"]);
  assert.equal(model.totalMappedFeatures, before.totalMappedFeatures + featureEdits.length);
  assert.equal(model.totalFiles, before.totalFiles + 1);
});

test("a registered childless domain is retained as a canonical fallback", () => {
  const model = modelFor([
    { id: "domain-core-runtime", kind: "domain", files: ["fallback.md"] },
    { id: "cap-postgres-event-log", kind: "capability" },
    { id: "cap-serve-http-api", kind: "capability" },
  ]);
  assert.equal(model.mode, "canonical");
  assert.deepEqual(model.entityById["entity-orchestrator"].features.map(({ id }) => id), ["domain-core-runtime"]);
  assert.equal(model.totalMappedFeatures, 3);
  assert.equal(model.totalFiles, 1);
  assertSymmetric(model);
});

test("a registered domain with an uncatalogued child remains a container", () => {
  const model = modelFor([
    { id: "domain-core-runtime", kind: "domain" },
    { id: "new-core-capability", parent: "domain-core-runtime" },
    { id: "cap-postgres-event-log", kind: "capability" },
    { id: "cap-serve-http-api", kind: "capability" },
  ]);
  assert.equal(model.mode, "canonical");
  assert.deepEqual(model.entityById["entity-orchestrator"].features.map(({ id }) => id), ["new-core-capability"]);
});

test("a non-Spawn mission maps explicit domains and cross-domain dependencies", () => {
  const model = modelFor([
    { id: "catalog", title: "Catalog", kind: "domain" },
    { id: "catalog-search", parent: "catalog", files: ["shared.ts"], relations: [{ kind: "depends_on", target: "loans" }] },
    { id: "circulation", title: "Circulation", kind: "domain" },
    { id: "loans", parent: "circulation", files: ["shared.ts", "loans.ts"] },
    { id: "archives", title: "Archives", kind: "domain" },
  ], 42);
  assert.equal(model.mode, "generic");
  assert.deepEqual(Object.values(model.entityById).map((entity) => [entity.titleEn, entity.features.map(({ id }) => id)]).sort(), [
    ["Archives", ["archives"]], ["Catalog", ["catalog-search"]], ["Circulation", ["loans"]],
  ]);
  assert.equal(model.totalMappedFeatures, 3);
  assert.equal(model.totalFiles, 2);
  assert.deepEqual(model.entityById["entity:catalog"].upstreamEntityIds, ["entity:circulation"]);
  assertSymmetric(model);
});

test("a dense, flat non-Spawn mission clusters every capability exactly once", () => {
  const topics = ["Catalog", "Loans", "Archives"];
  const features = Array.from({ length: 75 }, (_, i) => ({
    id: `library-${i}`,
    title: `${topics[i % topics.length]}: record ${i}`,
    objectives: [i + 1],
  }));
  const model = modelFor(features, 42);
  assert.equal(model.mode, "generic");
  const entities = Object.values(model.entityById);
  assert.equal(entities.length, topics.length);
  assert.deepEqual(entities.map((entity) => entity.totalFeatures), [25, 25, 25]);
  assert.deepEqual(
    entities.flatMap((entity) => entity.features.map(({ id }) => id)).sort(),
    features.map(({ id }) => id).sort(),
  );
});

test("ArchitectureView uses semantic tokens and keeps interactive controls unnested", () => {
  const code = readFileSync(new URL("../src/components/features/ArchitectureView.tsx", import.meta.url), "utf8");
  const source = ts.createSourceFile("ArchitectureView.tsx", code, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const interactiveTags = new Set(["a", "button", "input", "label", "select", "summary", "textarea"]);
  const violations: string[] = [];

  function visit(node: ts.Node, interactiveAncestor?: string) {
    const element = ts.isJsxElement(node) ? node.openingElement : ts.isJsxSelfClosingElement(node) ? node : null;
    const tag = element?.tagName.getText(source);
    const role = element?.attributes.properties.find(
      (attribute): attribute is ts.JsxAttribute => ts.isJsxAttribute(attribute) && attribute.name.getText(source) === "role",
    )?.initializer;
    const interactive = tag && interactiveTags.has(tag);
    const line = source.getLineAndCharacterOfPosition(node.getStart(source)).line + 1;
    if (role && ts.isStringLiteral(role) && role.text === "button") violations.push(`role="button" on line ${line}`);
    if (interactive && interactiveAncestor) violations.push(`<${tag}> inside <${interactiveAncestor}> on line ${line}`);
    ts.forEachChild(node, (child) => visit(child, interactive ? tag : interactiveAncestor));
  }

  visit(source);
  assert.deepEqual(violations, []);
  for (const token of ["bg-surface", "text-foreground", "text-muted-foreground", "border-surface-border", "FOCUS_RING"]) {
    assert.ok(code.includes(token), `missing semantic token ${token}`);
  }
  for (const chipExpr of [
    "model.runtimeLayerCount",
    "model.runtimeEntityCount",
    "model.foundationEntityCount",
    "model.totalMappedFeatures",
    "model.totalFiles",
  ]) {
    assert.ok(code.includes(chipExpr), `ArchitectureView missing summary chip expression ${chipExpr}`);
  }
  assert.match(code, /model\.mode === "canonical"/);
  assert.doesNotMatch(code, /#[0-9a-f]{3,8}\b|\b(?:text|bg|border|ring)-(?:white|black|(?:slate|gray|red|blue|green|emerald|amber)-\d+)/i);
});

test("all SHA-256 content-hash entries in translations.zh.json match registry.json without stale jargon", () => {
  assert.ok(registry.length >= 51, `expected >= 51 registry features, got ${registry.length}`);
  assert.ok(
    Object.keys(entries).length >= registry.length,
    `expected >= ${registry.length} translation entries, got ${Object.keys(entries).length}`,
  );
  for (const feature of registry) {
    const hasher = createHash("sha256");
    hasher.update(feature.title, "utf8");
    hasher.update(Buffer.from([0]));
    const summary = feature.summary?.trim();
    if (summary) hasher.update(summary, "utf8");
    const key = hasher.digest().subarray(0, 8).toString("hex");
    const entry = entries[key];
    assert.ok(entry, `missing translations.zh.json SHA-256 entry ${key} for ${feature.id}`);
    assert.equal(entry.id, feature.id);
    assert.ok(entry.title_zh.trim().length > 0, `empty title_zh for ${feature.id}`);
    assert.ok(entry.summary_zh && entry.summary_zh.trim().length > 0, `empty summary_zh for ${feature.id}`);
    const combined = `${entry.title_zh}\n${entry.summary_zh}`;
    assert.doesNotMatch(combined, /t559u|t565u|t567u|t568u|Slice\s*[A-C]|野文件|Issue\s*#/i, `stale jargon in ${feature.id}`);
  }
});

test("ArchitectureEntityCard truthCounts separates unverified_live_drift from cryptographic live", () => {
  const proofHash = "sha256:" + "e".repeat(64);
  const features = realFeatures.map((feature) => {
    if (feature.id === "cap-cli-entrypoint") {
      return {
        ...feature,
        single_truth: {
          kind: "live",
          commit: "1".repeat(40),
          proof_hash: proofHash,
          deploy_event: 12,
        },
      };
    }
    if (feature.id === "cap-serve-http-api") {
      return {
        ...feature,
        single_truth: {
          kind: "unverified_live_drift",
          deploy_event: 11,
          reason: "landed task #11 on deploy anchor lacks cryptographic chain proof",
        },
      };
    }
    return feature;
  });
  const model = modelFor(features);
  const cliCard = model.entityById["entity-cli-api"];
  assert.ok(cliCard);
  assert.equal(cliCard.truthCounts.live, 1);
  assert.equal(cliCard.truthCounts.unverified_live_drift, 1);
  assert.equal(cliCard.truthCounts.unproven, cliCard.totalFeatures - 2);
  assert.equal(cliCard.truthCounts.undefined, 0);
});
