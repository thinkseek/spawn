import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

// Black-box web scenarios stage only web/ into a scratch tree and link
// node_modules back to the controller checkout; load the controller's real
// ui-eval module there when the staged copy has no scripts/.
function controllerPath(rel: string): string {
  const local = fileURLToPath(new URL(`../../${rel}`, import.meta.url));
  if (fs.existsSync(local)) return local;
  try {
    const nm = fs.realpathSync(fileURLToPath(new URL("../node_modules", import.meta.url)));
    const staged = path.resolve(nm, "../..", rel);
    if (fs.existsSync(staged)) return staged;
  } catch {
    // Fall through to the local path so the import fails loudly.
  }
  return local;
}

const {
  aggregateProject,
  evaluateViewL1,
  loadEvalCookies,
  parseArgs,
  projectConfig,
  resolveCommit,
  resolveL15,
  safeSlug,
} = await import(pathToFileURL(controllerPath("scripts/ui-eval.mjs")).href);

const cleanMetrics = () => ({
  rootOverflow: false, clipped: [], escaped: [], occluded: [], codeOverflow: [], truncNoTitle: [],
  mobileNavDrop: false, autospaceDoc: "normal", autospaceBody: "normal", fontSynthWeight: "none",
  codeTaBad: [], h1Conflict: [], wideProse: 0, brokenImages: 0, cls: 0,
  contrastVeto: [], contrastWarn: [], touchVeto: [], touchWarn: [], leaks: [], textLen: 200,
});
const cleanView = (view: string, viewport: "desktop" | "mobile") =>
  evaluateViewL1(view, viewport, cleanMetrics(), [], []);

test("parseArgs parses X-Ray, screenshot, L2, linux, and rejects bad flags", () => {
  const opts = parseArgs(["--projects", "spawn,chenllm.com", "--screenshots", "/tmp/s", "--xray", "--l2", "--include-linux"]);
  assert.deepEqual(opts.projects, ["spawn", "chenllm.com"]);
  assert.equal(opts.screenshots, "/tmp/s");
  assert.equal(opts.xray, true);
  assert.equal(opts.l2, true);
  assert.equal(opts.includeLinux, true);
  assert.throws(() => parseArgs(["--projects", "nope"]));
  assert.throws(() => parseArgs(["--screenshots"]));
});

test("safeSlug prevents traversal dots and empty slugs", () => {
  assert.equal(safeSlug(".."), "_");
  assert.equal(safeSlug("."), "_");
  assert.equal(safeSlug(""), "_");
  assert.equal(safeSlug("fleet-dark:desktop"), "fleet-dark_desktop");
});

test("projectConfig scopes localStorage injection by origin and expands routes", () => {
  const sp = projectConfig("spawn");
  assert.equal(sp.routes.length, 14);
  assert.equal(sp.routes.filter((r) => r.dark).length, 4);
  assert.match(sp.initJs, /location\.origin===/);
  assert.equal(projectConfig("chenllm.com", { includeLinux: false }).routes.length, 1);
  assert.equal(projectConfig("chenllm.com", { includeLinux: true }).routes.length, 2);
});

test("loadEvalCookies scopes cookies strictly to spawn and matching hosts", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ui-eval-cookie-test-"));
  try {
    const hdr = path.join(dir, "hdr.txt");
    fs.writeFileSync(hdr, "spawn_session=secret1234; Path=/; SameSite=Lax; HttpOnly");
    assert.deepEqual(loadEvalCookies("graft", "https://graft.chenllm.com", hdr), []);
    const c = loadEvalCookies("spawn", "https://spawn.chenllm.com", hdr);
    assert.equal(c.length, 1);
    assert.equal(c[0].name, "spawn_session");
    assert.equal(c[0].domain, "spawn.chenllm.com");

    const jsonFile = path.join(dir, "cookies.json");
    fs.writeFileSync(jsonFile, JSON.stringify([
      { name: "ok", value: "tok1234", domain: ".chenllm.com" },
      { name: "other", value: "tok5678", domain: "evil.example" },
    ]));
    const filtered = loadEvalCookies("spawn", "https://spawn.chenllm.com", jsonFile);
    assert.deepEqual(filtered.map((x) => [x.name, x.domain]), [["ok", "spawn.chenllm.com"]]);

    const bad = path.join(dir, "bad.json");
    fs.writeFileSync(bad, "[leaked_secret_999]");
    assert.throws(() => loadEvalCookies("spawn", "https://spawn.chenllm.com", bad), {
      name: "Error",
      message: "invalid JSON in SPAWN_EVAL_COOKIE_FILE",
    });
    assert.throws(() => loadEvalCookies("spawn", "https://spawn.chenllm.com", path.join(dir, "missing")));
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("resolveCommit and resolveL15 enforce strict commit pinning including live expiry", () => {
  const prev = process.env.UI_EVAL_COMMIT_MAP;
  process.env.UI_EVAL_COMMIT_MAP = JSON.stringify({ spawn: "abcdef0123456789" });
  try {
    assert.equal(resolveCommit("https://spawn.chenllm.com", "spawn"), "abcdef012345");
  } finally {
    if (prev === undefined) delete process.env.UI_EVAL_COMMIT_MAP;
    else process.env.UI_EVAL_COMMIT_MAP = prev;
  }
  const l15 = { pinned_commit: "aaaabbbbcccc", l15_ab_win_or_tie: true, axes: { benchmark_fit: 4 } };
  assert.equal(resolveL15(l15, "aaaabbbbcccc").expired, false);
  assert.equal(resolveL15(l15, "ddddeeeeffff").reason, "l15_commit_drift");
  assert.equal(resolveL15(l15, "live").reason, "l15_unverified_live_commit");
});

test("aggregateProject enforces ratchet caps, strict overlay types, and Rust schema keys", () => {
  const views = [cleanView("fleet:desktop", "desktop"), cleanView("fleet:mobile", "mobile")];
  const fullL15 = {
    pinned_commit: "1234567890ab", l15_ab_win_or_tie: true, l2_chaos_pass: true, l3_telemetry_pass: true,
    axes: { hierarchy_signal: 5, rhythm_optical: 5, feel_ergonomics: 5, type_surface: 5, mobile_resilience: 5, benchmark_fit: 5 },
  };
  const l4 = aggregateProject("spawn", "https://spawn.chenllm.com", views, fullL15, { commit: "1234567890ab", l2: { l2_chaos_pass: true, drills: [] } });
  assert.equal(l4.ceiling_cap, 94);
  assert.equal(l4.score, 94);
  assert.deepEqual(l4.grade, { kind: "L4_Signature" });

  // String "false" must never unlock caps; numeric bottleneck ignored.
  const bogus = aggregateProject("spawn", "https://spawn.chenllm.com", views, {
    pinned_commit: "1234567890ab", l15_ab_win_or_tie: "false", l2_chaos_pass: "false", l3_telemetry_pass: "false", top_bottleneck: 42,
  }, { commit: "1234567890ab" });
  assert.equal(bogus.ceiling_cap, 74);
  assert.equal(typeof bogus.top_bottleneck, "string");

  // Veto (49) & Warn (69) caps cannot be bypassed by L1.5.
  const vetoView = evaluateViewL1("fleet:mobile", "mobile", { ...cleanMetrics(), rootOverflow: true }, [], []);
  const vetoed = aggregateProject("spawn", "https://spawn.chenllm.com", [views[0], vetoView], fullL15, { commit: "1234567890ab" });
  assert.equal(vetoed.ceiling_cap, 49);
  assert.equal(vetoed.l1_verdict.kind, "Veto");
  const warnView = evaluateViewL1("fleet:mobile", "mobile", { ...cleanMetrics(), cls: 0.2 }, [], []);
  const warned = aggregateProject("spawn", "https://spawn.chenllm.com", [views[0], warnView], fullL15, { commit: "1234567890ab" });
  assert.equal(warned.ceiling_cap, 69);
  assert.deepEqual(warned.l1_verdict, { kind: "Warn", count: 1 });

  // Visual consistency standards: bloated touch control, row height skew, competing primary CTA.
  const bloatedView = evaluateViewL1("fleet:foldable", "foldable", { ...cleanMetrics(), bloatedControl: ["+ 下需求(44px/11px)"] }, [], []);
  assert.ok(bloatedView.warns.some((w) => w.code === "bloated_control_box"));
  const bloatedAgg = aggregateProject("spawn", "https://spawn.chenllm.com", [views[0], bloatedView], null, { commit: "1234567890ab" });
  assert.equal(bloatedAgg.axes.rhythm_optical, 2);
  assert.equal(bloatedAgg.ceiling_cap, 69);

  const skewView = evaluateViewL1("fleet:foldable", "foldable", { ...cleanMetrics(), rowHeightSkew: ["系统总览(44px)<>在线(24px)"], competingPrimary: ["主控(44px)", "统一查看与处置(44px)"] }, [], []);
  assert.ok(skewView.warns.some((w) => w.code === "row_control_height_skew"));
  assert.ok(skewView.warns.some((w) => w.code === "competing_primary_cta"));
  const skewAgg = aggregateProject("spawn", "https://spawn.chenllm.com", [views[0], skewView], null, { commit: "1234567890ab" });
  assert.equal(skewAgg.axes.hierarchy_signal, 2);

  // Crushed tabbar / view switcher must hard-veto (ceiling_cap 49) so narrow flex siblings cannot hide primary tabs.
  const crushedView = evaluateViewL1("features:foldable", "foldable", { ...cleanMetrics(), crushedTabbar: ["能力地图视图模式(56/276px,4/4cut)"] }, [], []);
  assert.ok(crushedView.vetos.some((v) => v.code === "crushed_nav_or_tabbar"));
  const crushedAgg = aggregateProject("spawn", "https://spawn.chenllm.com", [views[0], crushedView], fullL15, { commit: "1234567890ab" });
  assert.equal(crushedAgg.ceiling_cap, 49);
  assert.equal(crushedAgg.l1_verdict.kind, "Veto");
  assert.equal(crushedAgg.l1_verdict.redline, "crushed_nav_or_tabbar");
  const crushedL1 = aggregateProject("spawn", "https://spawn.chenllm.com", [views[0], crushedView], null, { commit: "1234567890ab" });
  assert.equal(crushedL1.axes.mobile_resilience, 2);
  assert.equal(crushedL1.axes.rhythm_optical, 2);

  // Exact UiEvalSnapshot nested keys for ui_eval.rs #[serde(deny_unknown_fields)].
  assert.deepEqual(Object.keys(l4).sort(), ["axes", "ceiling_cap", "ceiling_reason", "evaluated_commit", "grade", "l1_counts", "l1_verdict", "next_upgrade", "project", "score", "target_url", "top_bottleneck", "views_checked"]);
  assert.deepEqual(Object.keys(l4.l1_counts).sort(), ["pass", "veto", "warn"]);
  assert.deepEqual(Object.keys(l4.axes).sort(), ["benchmark_fit", "feel_ergonomics", "hierarchy_signal", "mobile_resilience", "rhythm_optical", "type_surface"]);
});
