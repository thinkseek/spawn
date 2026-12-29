// Navigation entrypoint vocabulary; full navigation contract lives in ./shellUi.test.ts.
import assert from "node:assert/strict";
import { test } from "node:test";
import { ALL_NAV_VIEWS, FIVE_ENTRIES, hashFor, primaryEntryOf, retiredRoute, routeFromHash } from "../src/navigation.ts";
import { graftMonitorUrl, normalizeGraftMonitor, safeConsoleUrl } from "../src/graftMonitor.ts";

test("navigation entrypoint vocabulary", () => {
  assert.ok(ALL_NAV_VIEWS.length >= 5);
  assert.ok(FIVE_ENTRIES.length >= 1);
  assert.deepEqual(retiredRoute("#/alerts"), { view: "inbox", detail: null });
  assert.equal(retiredRoute("#/fleet"), null);
  assert.deepEqual(routeFromHash("#/graft"), { view: "graft", detail: null });
  assert.equal(hashFor({ view: "graft", detail: null }), "#/graft");
  assert.equal(primaryEntryOf("graft"), "home");
  assert.equal(graftMonitorUrl("7d"), "/api/graft/monitor?window=7d");
  const normalized = normalizeGraftMonitor({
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
