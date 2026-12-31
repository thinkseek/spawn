// Navigation entrypoint vocabulary; full navigation contract lives in ./shellUi.test.ts.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  ALL_NAV_VIEWS,
  FIVE_ENTRIES,
  GRADING_TABS,
  gradingHashForTab,
  gradingTabFromHash,
  hashFor,
  primaryEntryOf,
  retiredRoute,
  routeFromHash,
} from "../src/navigation.ts";
import { graftMonitorUrl, normalizeGraftMonitor, safeConsoleUrl } from "../src/graftMonitor.ts";

test("navigation entrypoint vocabulary", () => {
  assert.ok(ALL_NAV_VIEWS.length >= 5);
  assert.ok(FIVE_ENTRIES.length >= 1);
  assert.deepEqual(retiredRoute("#/alerts"), { view: "inbox", detail: null });
  assert.equal(retiredRoute("#/fleet"), null);
  assert.deepEqual(routeFromHash("#/graft"), { view: "graft", detail: null });
  assert.equal(hashFor({ view: "graft", detail: null }), "#/graft");
  assert.equal(primaryEntryOf("graft"), "home");
  assert.equal(graftMonitorUrl("7d"), "/api/graft/monitor?window=7d");  const normalized = normalizeGraftMonitor({
    generated_at_ms: 1000, window: "24h",
    summary: { status: "healthy", hosts_total: 1, hosts_healthy: 1 },
    live_primary: { configured: true, healthy: true, repos: [] },
    hosts: [], guardians: [], alerts: [],
  });
  assert.equal(normalized.summary.status, "healthy");
  assert.equal(normalized.summary.console_url, "/graft/");
});

test("graft console_url allows only same-origin paths or http(s) URLs", () => {
  for (const ok of ["/graft/", "https://console.example/graft", "http://127.0.0.1:8787/graft"]) assert.equal(safeConsoleUrl(ok), ok);
  for (const bad of ["javascript:alert(1)", "//evil.example/graft", "/\\evil.example", "data:text/html,x", "", "/\t/evil.com", "/\n/evil.com", "/\r/evil.com", "/\t\\evil.com"]) assert.equal(safeConsoleUrl(bad), "/graft/", bad);
  const normalized = normalizeGraftMonitor({ generated_at_ms: 1, window: "24h", summary: { status: "healthy", hosts_total: 1, hosts_healthy: 1, console_url: "javascript:alert(1)" }, live_primary: { configured: true, healthy: true, repos: [] }, hosts: [], guardians: [], alerts: [] });
  assert.equal(normalized.summary.console_url, "/graft/");
});

test("primary navigation is Home / Projects / Agents / Observe / Settings and keeps legacy hashes", () => {
  assert.deepEqual(FIVE_ENTRIES.map((e) => e.id), ["home", "projects", "agents", "observe", "settings"]);
  const byId = new Map(FIVE_ENTRIES.map((e) => [e.id, e]));
  assert.equal(byId.get("agents")?.defaultView, "agents");
  assert.deepEqual(byId.get("agents")?.views, ["agents", "sessions", "terminal"]);
  assert.deepEqual(byId.get("observe")?.views, ["hardware", "scorecard", "grading", "cost", "automation"]);
  assert.deepEqual(byId.get("settings")?.views, ["settings"]);

  for (const v of ["agents", "sessions", "terminal"] as const) assert.equal(primaryEntryOf(v), "agents");
  for (const v of ["hardware", "scorecard", "grading", "cost", "automation"] as const) assert.equal(primaryEntryOf(v), "observe");
  assert.equal(primaryEntryOf("settings"), "settings");

  for (const [hash, view, entry] of [
    ["#/chat", "agents", "agents"],
    ["#/chat/sessions", "sessions", "agents"],
    ["#/automation", "automation", "observe"],
    ["#/hardware?node=n1", "hardware", "observe"],
    ["#/cost", "cost", "observe"],
    ["#/cost?tab=roi", "cost", "observe"],
    ["#/grading", "grading", "observe"],
    ["#/scorecard", "scorecard", "observe"],
    ["#/settings/hardware?node=n1", "hardware", "observe"],
    ["#/settings/cost", "cost", "observe"],
  ] as const) {
    assert.equal(routeFromHash(hash).view, view, hash);
    assert.equal(primaryEntryOf(view), entry, hash);
  }
});

test("grading tab hash parsing and canonicalization preserve tab and route context", () => {
  assert.deepEqual([...GRADING_TABS], ["rsi", "models", "replay"]);
  assert.equal(gradingTabFromHash("#/grading"), "rsi");
  assert.equal(gradingTabFromHash("#/grading?tab=rsi"), "rsi");
  assert.equal(gradingTabFromHash("#/grading?tab=models"), "models");
  assert.equal(gradingTabFromHash("#/grading?tab=replay"), "replay");
  assert.equal(gradingTabFromHash("#/grading?tab=bogus"), "rsi");
  assert.equal(gradingTabFromHash("#/grading?task=42"), "replay");
  assert.equal(gradingTabFromHash("#/grading?task=42&tab=models"), "models");

  assert.equal(gradingHashForTab("rsi"), "#/grading");
  assert.equal(gradingHashForTab("models"), "#/grading?tab=models");
  assert.equal(gradingHashForTab("replay", "#/grading?mission=7&task=12&from=%23%2Fmissions"), "#/grading?tab=replay&mission=7&task=12&from=%23%2Fmissions");

  for (const h of ["#/grading", "#/grading?tab=rsi", "#/grading?tab=models", "#/grading?tab=replay", "#/grading?tab=models&mission=7&task=12"]) {
    const canonical = hashFor({ view: "grading", detail: null }, h);
    assert.equal(hashFor({ view: "grading", detail: null }, canonical), canonical, `idempotent ${h}`);
    assert.equal(gradingTabFromHash(canonical), gradingTabFromHash(h), `tab preserved ${h}`);
  }
  assert.equal(hashFor({ view: "grading", detail: null }, "#/missions"), "#/grading");
  assert.equal(routeFromHash("#/grading?tab=replay").view, "grading");
});
