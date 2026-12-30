// Contract for the documentation capability: every file the registry
// promises exists, is non-empty, and the cross-cutting docs keep their
// reader-facing anchors; the e2e journey capability verifies it with a
// labeled edge and this test is recorded as real provenance.
import assert from "node:assert/strict";
import { existsSync, readFileSync, realpathSync, statSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

// Black-box web scenarios stage only web/ into a scratch tree and link
// node_modules back to the controller checkout. Read repository docs from
// the controller checkout when the staged copy has no docs/.
function repoPath(rel: string): string {
  const direct = resolve(fileURLToPath(new URL("../../", import.meta.url)), rel);
  if (existsSync(direct)) return direct;
  try {
    const nm = realpathSync(fileURLToPath(new URL("../node_modules", import.meta.url)));
    const staged = resolve(nm, "../..", rel);
    if (existsSync(staged)) return staged;
  } catch {
    // Fall through to the direct path so the caller's read fails loudly.
  }
  return direct;
}

const registry = JSON.parse(readFileSync(repoPath("docs/feature-map/registry.json"), "utf8"));

test("cap-project-documentation files exist and are non-empty", () => {
  const cap = registry.features.find((f: { id: string }) => f.id === "cap-project-documentation");
  assert.ok(cap, "cap-project-documentation must exist in registry.json");
  assert.ok(Array.isArray(cap.files) && cap.files.length >= 6);
  for (const rel of cap.files as string[]) {
    const full = repoPath(rel);
    assert.ok(existsSync(full), `${rel} must exist`);
    assert.ok(statSync(full).size > 0, `${rel} must be non-empty`);
  }
  const readme = readFileSync(repoPath("README.md"), "utf8");
  const readmeZh = readFileSync(repoPath("README.zh-CN.md"), "utf8");
  assert.match(readme, /Spawn/);
  assert.match(readmeZh, /Spawn/);
  assert.ok(readFileSync(repoPath("AGENTS.md"), "utf8").trim().length > 0);
  assert.match(readFileSync(repoPath("docs/api.md"), "utf8"), /\/api\//);
  assert.match(readFileSync(repoPath("docs/ops.md"), "utf8"), /\S/);
  assert.match(readFileSync(repoPath("docs/SPAWN-MANUAL.tree.md"), "utf8"), /\S/);
});

test("cap-web-e2e-journeys verifies cap-project-documentation with a labeled edge", () => {
  const e2e = registry.features.find((f: { id: string }) => f.id === "cap-web-e2e-journeys");
  const cap = registry.features.find((f: { id: string }) => f.id === "cap-project-documentation");
  assert.ok(e2e && cap);
  const edge = (e2e.relations ?? []).find(
    (r: { kind: string; target: string }) => r.kind === "verifies" && r.target === "cap-project-documentation",
  );
  assert.ok(edge, "cap-web-e2e-journeys must verify cap-project-documentation");
  assert.ok(typeof edge.label === "string" && edge.label.trim().length > 0, "verifies edge must have a label");
  assert.ok(
    Array.isArray(cap.provenance?.tests) && cap.provenance.tests.includes("web/test/docsContract.test.ts"),
    "cap-project-documentation provenance must list this real test",
  );
});
