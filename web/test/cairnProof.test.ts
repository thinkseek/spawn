import assert from "node:assert/strict";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

process.env.NODE_ENV = "production";

const ReactNs = await import("react");
const React = (ReactNs as { default?: typeof ReactNs }).default ?? ReactNs;
const { renderToStaticMarkup } = await import("react-dom/server");
const i18n = await import("../src/i18n.ts");
const { normalizeCairnProof, normalizeFeatureMap } = await import("../src/features.ts");
const { CairnProofCard, cairnProofSummary } = await import("../src/components/features/CairnProofCard.tsx");

const H1 = "a".repeat(64);
const H2 = "b".repeat(64);

function makeProof(failing: string[] = []) {
  const names = [
    "gate_policy",
    "node_upgrade",
    "quota_routing",
    "task_lifecycle",
    "agent_control_lease",
    "cas_gc_fence",
    "l0_budget",
    "lease_fence",
    "result_outcome",
    "task_recovery_aimd",
    "tier_watermarks",
  ];
  const kernels = names.map((kernel, idx) => {
    const ok = !failing.includes(kernel);
    return {
      kernel,
      proof: idx < 4 ? "spec/intent/cairn.proof.json" : `spec/cairn/${kernel}.proof.json`,
      verified_ok: ok,
      reason: ok ? null : "artifact_mismatch",
      sources_ok: ok ? 1 : 0,
      sources_total: 1,
      artifacts_ok: ok ? (idx < 4 ? 3 : 1) : 0,
      artifacts_total: idx < 4 ? 3 : 1,
      verified_cases: idx < 4 ? null : 100 + idx,
      canonical_ir_sha256: H1,
      release_llvm_ir_sha256: H2,
      rust_sha256: H2,
      go_sha256: kernel === "lease_fence" ? H1 : null,
    };
  });
  return {
    verified_ok: failing.length === 0,
    units: 4,
    ops_count: 4,
    ir_sha256: H1,
    unit_names: ["spawn.gate_policy"],
    verified_cases: 1588,
    sources_verified: 4,
    kernels_ok: names.length - failing.length,
    kernels_total: names.length,
    kernels,
  };
}

test("normalizeCairnProof handles absent payload, legacy payload, and full 11-kernel payload", () => {
  assert.equal(normalizeCairnProof(null), null);
  assert.equal(normalizeCairnProof(undefined), null);
  assert.equal(normalizeFeatureMap({ generated_at_ms: 1, missions: [] }).cairn_proof, null);

  const legacy = normalizeCairnProof({ verified_ok: true, units: 4, ops_count: 4, ir_sha256: H1, verified_cases: 1588 });
  assert.ok(legacy);
  assert.equal(legacy.kernels.length, 0);
  assert.deepEqual(cairnProofSummary(legacy), { ok: 0, total: 0, tone: "success", failing: [] });

  const full = normalizeCairnProof(makeProof());
  assert.ok(full);
  assert.equal(full.kernels.length, 11);
  assert.deepEqual(cairnProofSummary(full), { ok: 11, total: 11, tone: "success", failing: [] });
});

test("cairnProofSummary reports warning on partial failure and danger when all fail", () => {
  const partial = normalizeCairnProof(makeProof(["lease_fence"]));
  assert.ok(partial);
  assert.deepEqual(cairnProofSummary(partial), {
    ok: 10,
    total: 11,
    tone: "warning",
    failing: ["lease_fence"],
  });

  const allBad = normalizeCairnProof({ ...makeProof(["lease_fence"]), verified_ok: false, kernels_ok: 0 });
  assert.ok(allBad);
  assert.equal(cairnProofSummary(allBad).tone, "danger");
});

test("CairnProofCard renders bilingual status, kernel rows, hashes, and failure reasons", () => {
  const okProof = normalizeCairnProof(makeProof())!;
  i18n.setLocale("en");
  const en = renderToStaticMarkup(React.createElement(CairnProofCard, { proof: okProof }));
  assert.ok(en.includes("11/11 kernels verified"), en);
  assert.ok(en.includes("lease_fence"), en);
  assert.ok(en.includes(H2.slice(0, 8)), en);
  assert.ok(en.includes(`title="${H2}"`), en);
  assert.ok(en.includes('data-cairn-ok="true"'), en);

  const badProof = normalizeCairnProof(makeProof(["cas_gc_fence"]))!;
  i18n.setLocale("zh");
  const zh = renderToStaticMarkup(React.createElement(CairnProofCard, { proof: badProof }));
  assert.ok(zh.includes("10/11 内核已验证"), zh);
  assert.ok(zh.includes("失败内核：cas_gc_fence"), zh);
  assert.ok(zh.includes("artifact_mismatch"), zh);
  assert.ok(zh.includes('data-cairn-ok="false"'), zh);
  i18n.setLocale("en");
});
