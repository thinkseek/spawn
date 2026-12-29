// S2C folded auth/identity contract: token grammar + URL extraction + probe
// state machine, device pairing/roles/fetch helpers, snapshot cache, skew.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  FORBIDDEN_HOST_OR_ORIGIN_MESSAGE, TOKEN_KEY, authStateFromProbe, authStateOnUnauthorized,
  chooseToken, classifyStorageTokenEvent, isAbortError, probeAuthWithFetch, resolveSessionRole,
  serveCredential, takeUrlToken, unauthorizedReason, validateSubmittedToken, verifyTokenWithFetch,
} from "../src/token.ts";
import {
  AUTH_SESSION_RETRY_MAX, AUTH_SESSION_SLOW_RETRY_MS, AUTH_SESSION_TIMEOUT_MS,
  authSessionRetryDelayMs, bindDeviceCookieWithFetch, cookieBindWarning,
  bindDeviceWithFetch, buildDevicePairingUrl, createSignOutCoordinator, fetchAuthSessionWithFetch,
  isDeviceTokenFormat, isTransientAuthSessionError, listDevicesWithFetch, logoutDeviceWithFetch,
  normalizeAuthSession, renameDeviceWithFetch, revokeDeviceWithFetch, sessionRoleForVerifiedSession,
  sessionRoleFromAuthSession, shouldClearAfterLogout, shouldClearBearerAfterAutoBind,
  shouldCompleteGateBind, shouldCompleteGateVerify, suggestDefaultDeviceLabel,
} from "../src/deviceAuth.ts";
import {
  apiHeaders, bindCurrentDeviceCookie, bindDeviceCookieWithToken, clearServeTokenForSignOut,
  fetchAuthSession, getAuthCredentialSyncEpoch, getAuthEpoch, getAuthSyncEpoch, getServeToken,
  live, logoutCurrentDevice, postMaster, probeAuth, reads, reportUnauthorizedStatus, setServeToken,
  subscribeAuthEpoch, subscribeAuthSync, verifyAndApplyToken,
} from "../src/api.ts";
import { fetchOptionalEpisodes } from "../src/episodes.ts";
import { postAutomationAct } from "../src/automations.ts";
import { runWildFileScan } from "../src/featureCoverage.ts";
import { fetchSegmentCiphertext, resolveSegmentCiphertextUrl } from "../src/rawArchive.ts";
import {
  clearSnapshots, isSnapshotAllowed, loadSnapshots, MAX_ENTRY_CHARS, MAX_SNAPSHOT_AGE_MS,
  removeSnapshot, saveSnapshot, SNAPSHOT_PATHS, SNAPSHOT_PREFIX, tokenScope, type SnapshotStorageLike,
} from "../src/snapshotCache.ts";
import { normalizeHome } from "../src/homeModel.ts";
import {
  COMMITTED_NOTICE_MS, DISMISSED_STORAGE_KEY, readDismissed, sameBuild, skewNoticeKey,
  upgradeImpact, upgradeNotice, upgradeNoticeKey, versionSkew, writeDismissed,
  type HomeUpgrade, type UpgradeLifecycle,
} from "../src/versionSkew.ts";

const SERVER = "f9bf03006b58a5f9b4297669fd3aceafd63043b3";
const OLD = "fedcba9876543210fedcba9876543210fedcba98";
const NODE_SHA = "6b698b0be8390123456789abcdef0123456789ab";
const NODE_OLD = "11223344556677889900aabbccddeeff00112233";
const NOW = 1_800_000_000_000;

// ---------------------------------------------------------------------------
// token grammar + URL extraction
// ---------------------------------------------------------------------------

test("serveCredential accepts visible ASCII <=512 and rejects the rest", () => {
  for (const good of ["abc", "bb-serve-token-1", "a".repeat(512), "!~#$%&'()*+,-./:;<=>?@[]^_`{|}"])
    assert.equal(serveCredential(good), good, good);
  for (const bad of ["", "a b", "a\nb", "a\rb", "a\u0000b", "a\tb", "令牌", "café", "a".repeat(513), null, undefined])
    assert.equal(serveCredential(bad), null, JSON.stringify(bad));
  for (const [fromUrl, saved] of [["good", null], ["a\nb", null], [null, "a\u0000b"], ["令牌", "good"], ["a\rb", "b\nc"]] as const) {
    const { token } = chooseToken(fromUrl, saved);
    assert.doesNotThrow(() => new Headers(token ? { Authorization: `Bearer ${token}` } : {}));
  }
});

test("takeUrlToken reads fragment/query, wins fragment, strips token, keeps route", () => {
  assert.deepEqual(takeUrlToken("https://spawn.example.com/#token=sd1.dev_1.sec%2B2%2F3"),
    { token: "sd1.dev_1.sec+2/3", href: "https://spawn.example.com/" });
  assert.deepEqual(takeUrlToken("http://127.0.0.1:8787/?present=1#token=abc"),
    { token: "abc", href: "http://127.0.0.1:8787/?present=1" });
  assert.deepEqual(takeUrlToken("https://spawn.example.com/?token=master-1&x=1#/fleet"),
    { token: "master-1", href: "https://spawn.example.com/?x=1#/fleet" });
  assert.deepEqual(takeUrlToken("https://spawn.example.com/?token=from-query#token=from-fragment"),
    { token: "from-fragment", href: "https://spawn.example.com/" });
  assert.deepEqual(takeUrlToken("https://spawn.example.com/#token="), { token: "", href: "https://spawn.example.com/" });
  assert.match(chooseToken("", null).problem ?? "", /not a token/);
  const unusable = takeUrlToken("https://spawn.example.com/#token=a%0Ab");
  assert.equal(unusable.href, "https://spawn.example.com/");
  assert.equal(chooseToken(unusable.token, "kept").token, "kept");
  for (const href of ["https://spawn.example.com/", "https://spawn.example.com/#/agents/n252%2Ft7",
    "https://spawn.example.com/?present=1#/show?replay", "https://spawn.example.com/#/show?token=x"])
    assert.deepEqual(takeUrlToken(href), { token: null, href });
});

test("chooseToken save/clear/problem transitions", () => {
  assert.deepEqual(chooseToken("good", "older"), { token: "good", save: "good", clear: false, problem: null });
  const bad = chooseToken("a\nb", "kept");
  assert.equal(bad.token, "kept"); assert.equal(bad.save, null); assert.equal(bad.clear, false);
  assert.match(bad.problem ?? "", /not a token/);
  const stale = chooseToken(null, "a\u0000b");
  assert.equal(stale.token, null); assert.equal(stale.clear, true);
  assert.match(stale.problem ?? "", /saved token .* removed/);
  assert.equal(chooseToken("good", "b\nad").save, "good");
  assert.deepEqual(validateSubmittedToken("  spw_test_123  "), { ok: true, token: "spw_test_123" });
  for (const e of ["", "   \n\t "]) assert.equal(validateSubmittedToken(e).ok, false);
  for (const b of ["two words", "令牌", `a${"b".repeat(512)}`]) assert.equal(validateSubmittedToken(b).ok, false);
  assert.equal(unauthorizedReason(true), "rejected_token");
  assert.equal(unauthorizedReason(true, "bad url"), "rejected_token");
  assert.equal(unauthorizedReason(false, "bad saved"), "invalid_token");
  assert.equal(unauthorizedReason(false, null), "missing_token");
});

test("probeAuthWithFetch maps statuses and propagates abort", async () => {
  const h = { Accept: "application/json" };
  assert.deepEqual(await probeAuthWithFetch(async () => new Response(JSON.stringify({ sessions: [] }), { status: 200 }), h), { kind: "authenticated" });
  assert.deepEqual(await probeAuthWithFetch(async () => new Response(null, { status: 304 }), h), { kind: "authenticated" });
  assert.deepEqual(await probeAuthWithFetch(async () => new Response(JSON.stringify({ error: "x" }), { status: 401 }), h), { kind: "needs_token" });
  const fb = await probeAuthWithFetch(async () => new Response(JSON.stringify({ error: "forbidden host" }), { status: 403 }), h);
  assert.deepEqual(fb, { kind: "forbidden", message: FORBIDDEN_HOST_OR_ORIGIN_MESSAGE });
  for (const res of [new Response(JSON.stringify({ e: 1 }), { status: 500 }), new Response("<html>captive</html>", { status: 200 }),
    new Response("{bad", { status: 200 }), new Response("[]", { status: 200 })])
    assert.equal((await probeAuthWithFetch(async () => res, h)).kind, "unreachable");
  assert.equal((await probeAuthWithFetch(async () => { throw new TypeError("x"); }, h)).kind, "unreachable");
  await assert.rejects(probeAuthWithFetch(async () => { throw new DOMException("aborted", "AbortError"); }, h), (e: unknown) => isAbortError(e));
  assert.equal(isAbortError(new DOMException("a", "AbortError")), true);
  assert.equal(isAbortError(new TypeError("x")), false);
});

test("auth state machine helpers are closed ADTs", () => {
  assert.equal(authStateFromProbe({ kind: "authenticated" }, false, null).kind, "authenticated");
  assert.equal(authStateFromProbe({ kind: "needs_token" }, false, "bad saved").reason, "invalid_token");
  assert.equal(authStateOnUnauthorized(false, null).reason, "missing_token");
  assert.equal(TOKEN_KEY, "spawn.serve.token");
  assert.equal(classifyStorageTokenEvent("other.key", "x", null), null);
  assert.deepEqual(classifyStorageTokenEvent(TOKEN_KEY, "tok-2", "tok-1"), { kind: "token_updated", token: "tok-2" });
  assert.deepEqual(classifyStorageTokenEvent(TOKEN_KEY, null, "tok-1"), { kind: "signed_out" });
});

// ---------------------------------------------------------------------------
// device auth pure + fetch helpers
// ---------------------------------------------------------------------------

test("device token format and friendly labels", () => {
  for (const [t, ok] of [["sd1.dev_abc123.secretXYZ", true], ["  sd1.d1.s1  ", true], ["spw_master_secret", false],
    ["sd1..secret", false], ["sd1.dev.", false], ["sd1.dev.sec.extra", false], ["sd1.dev with space.secret", false], [null, false]] as const)
    assert.equal(isDeviceTokenFormat(t), ok, String(t));
  assert.equal(suggestDefaultDeviceLabel("Mozilla/5.0 (iPad; CPU OS 18_0)"), "iPad Browser");
  assert.equal(suggestDefaultDeviceLabel("Mozilla/5.0 (Android 15; Mobile; rv:130)"), "Android Phone");
  assert.equal(suggestDefaultDeviceLabel("Mozilla/5.0 (Linux; Android 15; Tablet)"), "Android Tablet");
  assert.equal(suggestDefaultDeviceLabel("Mozilla/5.0 (Macintosh; Intel Mac OS X)"), "Mac Browser");
  assert.equal(suggestDefaultDeviceLabel(""), "Browser device");
});

test("pairing URL encodes token into fragment and strips old params", () => {
  assert.equal(buildDevicePairingUrl("https://spawn.example.com/#/fleet?foo=1", "sd1.dev_1.sec+2/3"),
    "https://spawn.example.com/#token=sd1.dev_1.sec%2B2%2F3");
  assert.equal(new URL(buildDevicePairingUrl("https://spawn.example.com/#/fleet?foo=1", "sd1.dev_1.sec+2/3")).search, "");
  assert.equal(buildDevicePairingUrl("https://spawn.example.com/deep/path?token=old&x=1#/agents/a", "sd1.dev_2.s"),
    "https://spawn.example.com/#token=sd1.dev_2.s");
  assert.throws(() => buildDevicePairingUrl("https://spawn.example.com/", "bad\ntoken"));
  const token = "sd1.dev_0123456789abcdef.AbC-_dEf+/=";
  assert.deepEqual(takeUrlToken(buildDevicePairingUrl("https://spawn.example.com/#/fleet", token)), { token, href: "https://spawn.example.com/" });
});

const opSession = {
  authenticated: true, principal: "device_operator", role: "operator", can_mutate: true,
  persistent: true, expires_at_ms: null, cookie_bound: true,
  device: { id: "dev_1", label: "iPad Pro", role: "operator" },
} as const;
test("session roles map operator/viewer/fallback closedly", () => {
  assert.deepEqual(sessionRoleFromAuthSession(opSession as never, null, 1_700_000_000_000), { kind: "operator" });
  const viewerSess = {
    ...opSession, principal: "device_viewer", role: "viewer", can_mutate: false,
    device: { id: "d2", label: "TV", role: "viewer" },
  };
  const viewer = sessionRoleFromAuthSession(viewerSess as never, null, 1_700_000_000_000);
  assert.equal(viewer.kind, "viewer");
  if (viewer.kind === "viewer") assert.ok(viewer.expiresAtMs > 1_700_000_000_000);
  assert.equal(normalizeAuthSession({ authenticated: true, role: "operator" }), null);
  assert.deepEqual(sessionRoleFromAuthSession(null, "master-tok"), { kind: "operator" });
  const verified = sessionRoleForVerifiedSession(null, "sv1.viewer");
  assert.equal(verified.kind, "viewer");
  assert.equal(shouldClearAfterLogout({ ok: true, data: { signed_out: true, revoked: true } }, "t", "t", 1, 2, 0, 0), true);
  assert.equal(shouldClearAfterLogout({ ok: true, data: { signed_out: true, revoked: true } }, "t", "t2", 1, 2, 0, 0), false);
  assert.equal(shouldClearBearerAfterAutoBind({ kind: "bound", device: opSession.device as never, token: "sd1.d.s", reused: false }, "b", "b", 1, 2), true);
  assert.equal(shouldClearBearerAfterAutoBind({ kind: "bound", device: opSession.device as never, token: "sd1.d.s", reused: false }, "b", "b", 1, 1), false);
  assert.equal(shouldCompleteGateBind({ kind: "bound", device: opSession.device as never, token: "sd1.d.s", reused: false }, 1, 2, 0, 0), true);
  assert.equal(shouldCompleteGateBind({ kind: "bound", device: opSession.device as never, token: "sd1.d.s", reused: false }, 1, 3, 0, 0), false);
  assert.equal(shouldCompleteGateVerify({ kind: "applied", role: { kind: "operator" } } as never, 1, 2, 0, 0), true);
  assert.equal(cookieBindWarning({ kind: "bound", device: opSession.device as never, token: "sd1.d.s", reused: false }), null);
});

test("resolveSessionRole treats unknown roles and sd1 device tokens as read-only viewers", () => {
  const now = 1_700_000_000_000, sd1Role = sessionRoleForVerifiedSession(null, "sd1.dev_1.secret");
  assert.equal(sd1Role.kind, "viewer");
  const unknown = resolveSessionRole(undefined, undefined, now);
  assert.equal(unknown.kind, "viewer");
  if (unknown.kind === "viewer") assert.equal(unknown.expiresAtMs, now + 10 * 365 * 24 * 60 * 60 * 1000);
  for (const [r, ro, kind] of [
    [{ kind: "operator" }, true, "viewer"], [sd1Role, false, "viewer"],
    [{ kind: "viewer", expiresAtMs: now }, false, "viewer"], [{ kind: "operator" }, false, "operator"],
    [{ kind: "operator" }, undefined, "operator"], [undefined, false, "operator"],
  ] as const) assert.equal(resolveSessionRole(r as never, ro, now).kind, kind);
});

test("device fetch helpers hit canonical endpoints with same-origin credentials", async () => {
  const calls: Array<{ url: string; method?: string; credentials?: string }> = [];
  const dev = { id: "dev_1", label: "MacBook Pro", role: "operator", user_agent: "ua", created_at_ms: 1, last_seen_at_ms: 2, revoked_at_ms: null, is_current: true };
  const fetchMock = (async (url: string, init?: RequestInit) => {
    calls.push({ url, method: init?.method, credentials: init?.credentials as string });
    if (url === "/api/auth/session") return new Response(JSON.stringify(opSession), { status: 200 });
    if (url === "/api/auth/device/bind") return new Response(JSON.stringify({ device: dev, token: "sd1.dev_1.secret", reused: false, cookie_bound: true }), { status: 201 });
    if (url === "/api/auth/devices?all=true") return new Response(JSON.stringify({ devices: [dev] }), { status: 200 });
    if (url === "/api/auth/devices/dev_1" && init?.method === "PATCH") return new Response(JSON.stringify({ device: { ...dev, label: "iPad Pro" } }), { status: 200 });
    if (url === "/api/auth/devices/dev_1/revoke" && init?.method === "POST") return new Response(JSON.stringify({ device: { ...dev, revoked_at_ms: 3000 } }), { status: 200 });
    if (url === "/api/auth/logout" && init?.method === "POST") return new Response(JSON.stringify({ signed_out: true, revoked: true }), { status: 200 });
    return new Response(JSON.stringify({ error: "unexpected" }), { status: 404 });
  }) as unknown as typeof fetch;
  const sess = await fetchAuthSessionWithFetch(fetchMock); assert.equal(sess.ok, true);
  if (sess.ok) assert.equal(sess.data.device?.id, "dev_1");
  const bound = await bindDeviceWithFetch(fetchMock, { label: "MacBook Pro", set_cookie: true }); assert.equal(bound.ok, true);
  if (bound.ok) assert.equal(bound.data.token, "sd1.dev_1.secret");
  const list = await listDevicesWithFetch(fetchMock, true); assert.equal(list.ok && list.data.length, 1);
  const ren = await renameDeviceWithFetch(fetchMock, "dev_1", "iPad Pro"); assert.equal(ren.ok && ren.data.label, "iPad Pro");
  const rev = await revokeDeviceWithFetch(fetchMock, "dev_1"); assert.equal(rev.ok && rev.data.revoked_at_ms, 3000);
  const out = await logoutDeviceWithFetch(fetchMock, { revoke_current: true }); assert.equal(out.ok && out.data.revoked, true);
  assert.equal(calls.length, 6);
  assert.ok(calls.every((c) => c.credentials === "same-origin"));
  assert.equal(calls[3].method, "PATCH");
  assert.equal(calls[4].method, "POST");
  assert.equal(calls[4].url, "/api/auth/devices/dev_1/revoke");
  const err = await bindDeviceWithFetch(async () => new Response(JSON.stringify({ error: "db unavailable" }), { status: 503 }), { label: "x" });
  assert.equal(err.ok, false);
  const cookieRes = await bindDeviceCookieWithFetch(fetchMock, { label: "MacBook Pro" });
  assert.equal(cookieRes.kind, "bound");
  let cleared = 0;
  let epoch = 1;
  const coord = createSignOutCoordinator({
    logout: async () => { epoch += 1; return { ok: true, data: { signed_out: true, revoked: true } }; },
    getToken: () => "tok",
    getEpoch: () => epoch,
    getSync: () => 0,
    isAppMounted: () => true,
    invalidatePendingOps: () => {},
    stopLive: () => {},
    clearTokenForSignOut: () => { cleared += 1; return true; },
    onSignedOut: () => {},
  } as never);
  const res = await coord.runSignOut({ revokeCurrent: true });
  assert.equal(res.kind, "signed_out");
  assert.equal(cleared, 1);
});

test("api auth headers and epoch subscription track token updates", () => {
  const before = getAuthEpoch();
  let notified = 0;
  const unsub = subscribeAuthEpoch(() => { notified += 1; });
  setServeToken("spw_test_tok");
  assert.equal(getServeToken(), "spw_test_tok");
  assert.equal(apiHeaders().Authorization, "Bearer spw_test_tok");
  assert.equal(getAuthEpoch(), before + 1);
  assert.equal(notified, 1);
  setServeToken(null);
  assert.equal(apiHeaders().Authorization, undefined);
  unsub();
  assert.ok(getAuthSyncEpoch() >= 0);
  assert.ok(getAuthCredentialSyncEpoch() >= 0);
  const unsubLive = live.subscribe(() => {});
  unsubLive();
  assert.equal(reads.etagOf("/api/missing"), null);
});

// ---------------------------------------------------------------------------
// snapshot cache
// ---------------------------------------------------------------------------

class MemStore implements SnapshotStorageLike {
  map = new Map<string, string>(); quotaLimit = Infinity;
  get length() { return this.map.size; }
  key(i: number) { return [...this.map.keys()][i] ?? null; }
  getItem(k: string) { return this.map.get(k) ?? null; }
  setItem(k: string, v: string) { if (v.length > this.quotaLimit) throw new DOMException("q", "QuotaExceededError"); this.map.set(k, v); }
  removeItem(k: string) { this.map.delete(k); }
}
test("tokenScope fingerprints and snapshot allowlist/TTL/size/isolation", () => {
  const open = tokenScope(null), a = tokenScope("tok-a"), b = tokenScope("tok-b");
  for (const h of [open, a, b]) assert.match(h, /^[0-9a-f]{16}$/);
  assert.notEqual(open, a); assert.notEqual(a, b); assert.equal(a.includes("secret"), false);
  for (const ok of ["/api/fleet", "/api/home", "/api/objectives", "/api/cost?window=7d", "/api/hardware?window=24h", "/api/agents", "/api/nodes", "/api/missions?summary=1", "/api/alerts?active=1"])
    assert.equal(isSnapshotAllowed(ok), true, ok);
  for (const no of ["/api/objectives/pane", "/api/sessions/session_1"]) assert.equal(isSnapshotAllowed(no), false, no);
  assert.equal(MAX_SNAPSHOT_AGE_MS, 24 * 3600_000);
  assert.ok(SNAPSHOT_PATHS.includes("/api/agents"));
  const s = new MemStore(); const sa = tokenScope("tok-a"), sb = tokenScope("tok-b");
  assert.equal(saveSnapshot(s, sa, "/api/sessions/session_1", 'W/"x"', {}, NOW), false);
  assert.equal(saveSnapshot(s, sa, "/api/missions", 'W/"big"', { huge: "x".repeat(MAX_ENTRY_CHARS + 10) }, NOW), false);
  assert.equal(saveSnapshot(s, sa, "/api/fleet", 'W/"f1"', { agents: [] }, NOW), true);
  assert.equal(saveSnapshot(s, sa, "/api/overview", 'W/"o1"', { sessions: [] }, NOW - MAX_SNAPSHOT_AGE_MS - 1), true);
  s.setItem(`${SNAPSHOT_PREFIX}${sa}:/api/alerts`, "{bad");
  s.setItem("unrelated.key", "keep");
  assert.deepEqual(loadSnapshots(s, sb, NOW), []);
  assert.equal(s.getItem("unrelated.key"), "keep");
  assert.equal([...s.map.keys()].filter((k) => k.startsWith(SNAPSHOT_PREFIX)).length, 0);
  saveSnapshot(s, sa, "/api/fleet", 'W/"f2"', { agents: [1] }, NOW);
  saveSnapshot(s, sa, "/api/missions", 'W/"old"', { missions: [] }, NOW - MAX_SNAPSHOT_AGE_MS - 5);
  const loaded = loadSnapshots(s, sa, NOW);
  assert.equal(loaded.length, 1);
  assert.equal(loaded[0].url, "/api/fleet");
  assert.equal(loaded[0].etag, 'W/"f2"');
  assert.deepEqual(loaded[0].raw, { agents: [1] });
  s.quotaLimit = 10;
  assert.equal(saveSnapshot(s, sa, "/api/attention", 'W/"a"', { pending: [] }, NOW), false);
  clearSnapshots(s);
  assert.deepEqual([...s.map.keys()], ["unrelated.key"]);
  s.quotaLimit = Infinity;
  saveSnapshot(s, sa, "/api/nodes", 'W/"n1"', { ok: true }, NOW);
  saveSnapshot(s, sa, "/api/agents", 'W/"a1"', { agents: [] }, NOW);
  removeSnapshot(s, sa, "/api/agents");
  assert.equal(loadSnapshots(s, sa, NOW).map((e) => e.url).join(","), "/api/nodes");
});

// ---------------------------------------------------------------------------
// version skew + upgrade notices
// ---------------------------------------------------------------------------

const upgrade = (over: Partial<HomeUpgrade> = {}): HomeUpgrade => ({ server_build_sha: SERVER, nodes: [], last: null, ...over });
test("sameBuild compares short/full hex and rejects non-SHA", () => {
  assert.equal(sameBuild(SERVER, SERVER.slice(0, 12)), true);
  assert.equal(sameBuild(SERVER.slice(0, 12), OLD), false);
  assert.equal(sameBuild("", SERVER), null);
  assert.equal(sameBuild("dev-build", SERVER), null);
});

const node = (name: string, build_sha: string, extra: Record<string, unknown> = {}) => ({ name, build_sha, ...extra });
test("versionSkew alignment and behind/rolled_back/diverged classification", () => {
  const cur = { state: "current" as const, tag: "v0.1.21" };
  const alignedNodes = ["desktop", "laptop", "nas"].map((n) => node(n, NODE_SHA, { node_version: "0.1.21", rollout: cur }));
  assert.deepEqual(versionSkew(SERVER.slice(0, 12), upgrade({ server_build_sha: SERVER.slice(0, 12), nodes: alignedNodes })), { kind: "aligned" });
  assert.deepEqual(versionSkew(SERVER, upgrade({ nodes: [node("d", NODE_SHA, { node_version: "0.1.21", rollout: null })] })), { kind: "aligned" });
  assert.deepEqual(versionSkew(SERVER, upgrade({ nodes: [node("d", NODE_SHA)] })), { kind: "aligned" });
  // current + upgrading stay aligned; behind + rolled_back skew.
  const status = versionSkew(SERVER, upgrade({ nodes: [
    node("desktop", NODE_SHA, { node_version: "0.1.22", rollout: { state: "current", tag: "v0.1.22" } }),
    node("edge", NODE_OLD, { node_version: "0.1.21", rollout: { state: "behind", tag: "v0.1.22" } }),
    node("orb", NODE_OLD.slice(0, 12), { node_version: "0.1.20", rollout: { state: "rolled_back", tag: "v0.1.22" } }),
  ] }));
  assert.equal(status.kind, "skewed");
  if (status.kind === "skewed") {
    assert.equal(status.behindNodes.length, 2);
    assert.deepEqual(status.behindNodes.map((n) => n.name), ["edge", "orb"]);
    assert.equal(status.behindNodes[0].rolloutState, "behind");
  }
  // prefix SHAs fold; dev builds ignored; distinct full builds diverge.
  const diverged = versionSkew(SERVER, upgrade({ nodes: [
    node("desktop", NODE_SHA, { node_version: "0.1.21" }),
    node("orb", NODE_OLD.slice(0, 12), { node_version: "0.1.20" }),
    node("legacy", "dev-build"),
  ] }));
  assert.equal(diverged.kind, "skewed");
  if (diverged.kind === "skewed") assert.deepEqual(diverged.divergedNodes.map((n) => n.name), ["desktop", "orb"]);
  assert.deepEqual(versionSkew(OLD, null), { kind: "aligned" });
  assert.deepEqual(versionSkew("", upgrade({ nodes: [node("d", NODE_SHA)] })), { kind: "aligned" });
});

const committed: UpgradeLifecycle = { kind: "committed", update_id: "upd-1", version: "v2", at_ms: NOW - 60_000 };
const rolledBack: UpgradeLifecycle = { kind: "rolled_back", update_id: "upd-1", restored_version: "v1", failed_version: "v2", reason: "health failed", at_ms: NOW - 60_000 };
test("upgrade notices lifecycle/dismissal/keys/impact/store", () => {
  assert.equal(upgradeNotice(committed, NOW, new Set())?.kind, "committed");
  assert.equal(upgradeNotice(rolledBack, NOW, new Set())?.kind, "rolled_back");
  assert.notEqual(upgradeNoticeKey(committed), upgradeNoticeKey(rolledBack));
  const old = NOW + COMMITTED_NOTICE_MS + 1;
  assert.equal(upgradeNotice(committed, old, new Set()), null);
  assert.equal(upgradeNotice(rolledBack, old, new Set())?.kind, "rolled_back");
  assert.equal(upgradeNotice(rolledBack, NOW, new Set([upgradeNoticeKey(rolledBack)])), null);
  assert.equal(upgradeNotice(null, NOW, new Set()), null);
  const pending: UpgradeLifecycle = { kind: "pending", update_id: "upd-1", from_version: "v1", to_version: "v2" };
  const dismissed = new Set([upgradeNoticeKey(pending)]);
  assert.equal(upgradeNotice(pending, NOW, dismissed), null);
  assert.equal(upgradeNotice(rolledBack, NOW, dismissed)?.kind, "rolled_back");
  const events = [versionSkew(OLD, upgrade()), versionSkew(OLD, upgrade({ nodes: [node("o", NODE_OLD, { rollout: { state: "behind", tag: "v0.1.21" } })] })),
    versionSkew(OLD, upgrade({ nodes: [node("o", NODE_OLD, { rollout: { state: "rolled_back", tag: "v0.1.21" } })] })),
    versionSkew(OLD, upgrade({ nodes: [node("o", NODE_OLD, { rollout: { state: "behind", tag: "v0.1.22" } })] })),
    versionSkew(OLD, upgrade({ nodes: [node("d", NODE_SHA), node("o", NODE_OLD)] }))];
  assert.equal(new Set(events.filter((e) => e.kind === "skewed").map((e) => skewNoticeKey(e as Extract<typeof e, { kind: "skewed" }>))).size, events.length);
  const map = new Map<string, string>();
  const store = { getItem: (k: string) => map.get(k) ?? null, setItem: (k: string, v: string) => void map.set(k, v) };
  for (let i = 0; i < 40; i += 1) writeDismissed(store, `k${i}`);
  const kept = readDismissed(store);
  assert.equal(kept.size, 32); assert.ok(kept.has("k39") && !kept.has("k0"));
  map.set(DISMISSED_STORAGE_KEY, "{bad");
  assert.equal(readDismissed(store).size, 0);
  assert.equal(readDismissed(null).size, 0);
  assert.deepEqual(upgradeImpact({ agents: { running: 3, idle: 0, waiting_human: 0, unreachable: 0, total: 3, items: [] },
    missions: { tasks: { total: 9, completed: 2, in_flight: 4, blocked: 0, landed_today: 0, completion_pct: null } },
    cluster: { topology: { kind: "single_host" }, nodes: [{ name: "control-plane", kind: "control_plane", state: "live", last_seen_ms: NOW }] } } as never),
    { runningAgents: 3, inFlightTasks: 4, nodes: ["control-plane"] });
});

test("strict home reader parses upgrade variants and refuses unknown states", () => {
  const fixture = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));
  const { upgrade: _u, ...base } = fixture;
  assert.equal(normalizeHome(base).upgrade, null);
  const nodesInput = [
    { name: "n1", build_sha: NODE_SHA, node_version: "0.1.21", rollout: { state: "current", tag: "v0.1.21" } },
    { name: "n2", build_sha: NODE_OLD, rollout: { state: "upgrading", tag: "v0.1.22" } },
    { name: "n4", build_sha: NODE_OLD, node_version: "0.1.20", rollout: { state: "rolled_back", tag: "v0.1.22" } },
    { name: "n5", build_sha: NODE_OLD, rollout: { state: "behind", tag: "v0.1.22" } },
    { name: "n6", build_sha: NODE_SHA },
  ];
  const parsed = normalizeHome({ ...base, upgrade: { server_build_sha: SERVER, nodes: nodesInput, last: rolledBack } });
  assert.deepEqual(parsed.upgrade?.last, rolledBack);
  assert.equal(parsed.upgrade?.nodes[1].node_version, null);
  assert.deepEqual(parsed.upgrade?.nodes[0].rollout, { state: "current", tag: "v0.1.21" });
  const badUpgrade = (u: unknown) => () => normalizeHome({ ...base, upgrade: u });
  assert.throws(badUpgrade({ server_build_sha: null, nodes: [], last: { kind: "exploded", update_id: "x" } }), /upgrade\.last\.kind/);
  assert.throws(badUpgrade({ server_build_sha: SERVER, nodes: [{ name: "n", build_sha: NODE_SHA, rollout: { state: "stalled", tag: "t" } }], last: null }), /rollout\.state/);
  assert.throws(badUpgrade({ server_build_sha: SERVER, nodes: [{ name: "n", build_sha: NODE_SHA, rollout: { state: "behind" } }], last: null }), /rollout\.tag/);
});

test("postMaster honors an already-aborted signal before creating a timer or fetching", async () => {
  const originalFetch = globalThis.fetch, originalSetTimeout = globalThis.setTimeout;
  let fetchCalls = 0, timerCalls = 0;
  globalThis.fetch = (async () => { fetchCalls += 1; return new Response("{}", { status: 200 }); }) as typeof fetch;
  globalThis.setTimeout = ((...args: unknown[]) => {
    timerCalls += 1;
    return (originalSetTimeout as (...a: unknown[]) => unknown)(...args);
  }) as typeof setTimeout;
  try {
    const controller = new AbortController();
    controller.abort();
    await assert.rejects(postMaster({ probe: true }, controller.signal), (cause: unknown) =>
      cause instanceof DOMException && cause.name === "AbortError");
    assert.equal(fetchCalls, 0);
    assert.equal(timerCalls, 0);
  } finally {
    globalThis.fetch = originalFetch;
    globalThis.setTimeout = originalSetTimeout;
  }
});

test("episodes 401 and archive segment fetches report unauthorized status", async () => {
  const events: string[] = [], unsub = subscribeAuthSync((event) => events.push(event.kind));
  const originalFetch = globalThis.fetch;
  let fetchCalls = 0;
  globalThis.fetch = (async (url: unknown) => {
    fetchCalls += 1;
    assert.equal(String(url), "/api/raw-sessions/segments/1/ciphertext");
    return new Response("no", { status: 401 });
  }) as typeof fetch;
  try {
    const ep = await fetchOptionalEpisodes({
      fetchImpl: (async () => new Response(JSON.stringify({ error: "nope" }), { status: 401 })) as typeof fetch,
    });
    assert.equal(ep.ok, false);
    if (!ep.ok) assert.deepEqual([ep.status, ep.error], [401, "nope"]);
    const signal = () => new AbortController().signal;
    await assert.rejects(
      fetchSegmentCiphertext("https://evil.example/api/raw-sessions/segments/1/ciphertext", signal()),
      /archive segment URL/,
    );
    assert.equal(fetchCalls, 0);
    await assert.rejects(fetchSegmentCiphertext("/api/raw-sessions/segments/1/ciphertext", signal()), /HTTP 401/);
    assert.equal(fetchCalls, 1);
    assert.deepEqual(events, ["unauthorized", "unauthorized"]);
  } finally {
    globalThis.fetch = originalFetch;
    unsub();
  }
});

test("resolveSegmentCiphertextUrl stays same-origin under /api/raw-sessions/segments/", () => {
  for (const ok of ["/api/raw-sessions/segments/7/ciphertext", "/api/raw-sessions/segments/7/plaintext?x=1"])
    assert.equal(resolveSegmentCiphertextUrl(ok), ok);
  for (const bad of [
    "https://evil.example/api/raw-sessions/segments/7/ciphertext",
    "//evil.example/api/raw-sessions/segments/7/ciphertext",
    "/api/raw-sessions/segments/../secret", "/api/raw-sessions/other",
    "javascript:alert(1)", "data:text/plain,x", "http://[",
  ]) assert.throws(() => resolveSegmentCiphertextUrl(bad), /archive segment URL/);
});

test("transient auth session failures retry with bounded backoff; 401 stays unauthorized-gated", () => {
  for (const [status, code] of [[0, "network_error"], [408, undefined], [425, undefined], [429, undefined], [500, undefined], [502, undefined], [503, undefined], [200, "invalid_payload"]] as const)
    assert.equal(isTransientAuthSessionError(status, code), true, `${status}/${code}`);
  for (const [status, code] of [[401, undefined], [403, "forbidden"], [400, undefined], [404, undefined]] as const)
    assert.equal(isTransientAuthSessionError(status, code), false, `${status}/${code}`);
  assert.deepEqual(
    Array.from({ length: AUTH_SESSION_RETRY_MAX + 2 }, (_, i) => authSessionRetryDelayMs(i)),
    [500, 1000, 2000, 4000, 8000, null, null],
  );
  for (const bad of [-1, 1.5, NaN, Infinity]) assert.equal(authSessionRetryDelayMs(bad), null);
  const appSrc = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  for (const re of [
    /isTransientAuthSessionError/,
    /authSessionRetryDelayMs/,
    /window\.setTimeout/,
    /window\.clearTimeout/,
    /addEventListener\("online"/,
    /addEventListener\("visibilitychange"/,
    /authSessionPending/,
    /data-terminal-auth-pending/,
  ]) assert.match(appSrc, re);
});

test("stale 401 from a superseded token does not emit unauthorized for the new token", async () => {
  const events: string[] = [], unsub = subscribeAuthSync((e) => events.push(e.kind)), originalFetch = globalThis.fetch;
  const pending: Array<(r: Response) => void> = [], deferred = () => new Promise<Response>((resolve) => pending.push(resolve));
  globalThis.fetch = (async () => deferred()) as typeof fetch;
  try {
    setServeToken("spw_token_a");
    const calls = [postAutomationAct({ op: "pause", id: 1 }, "k1").catch((e) => e), runWildFileScan(new AbortController().signal).catch((e) => e), fetchOptionalEpisodes({ fetchImpl: (() => deferred()) as typeof fetch })];
    setServeToken("spw_token_b");
    assert.equal(pending.length, 3);
    for (const resolve of pending) resolve(new Response(JSON.stringify({ error: "nope" }), { status: 401 }));
    await Promise.all(calls);
    assert.deepEqual(events, []);
  } finally {
    globalThis.fetch = originalFetch;
    setServeToken(null, { keepLive: true, advanceEpoch: false });
    unsub();
  }
});

test("auth refresh isolates background updates and auto-bind uses a single epoch", () => {
  assert.ok(AUTH_SESSION_TIMEOUT_MS > 0 && AUTH_SESSION_SLOW_RETRY_MS > 0);
  setServeToken("spw_tok_a");
  const ep = getAuthEpoch();
  setServeToken(null, { keepLive: true, advanceEpoch: false });
  assert.deepEqual([getServeToken(), getAuthEpoch()], [null, ep]);
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  for (const re of [/AUTH_SESSION_TIMEOUT_MS/, /AUTH_SESSION_SLOW_RETRY_MS/, /advanceEpoch: false/, /authSessionError/, /key=\{route\.detail/, /auth_epoch: sseAuthEpoch/]) assert.match(app, re);
  const grading = readFileSync(new URL("../src/components/grading/GradingView.tsx", import.meta.url), "utf8");
  for (const re of [/useAuthReset/, /etagRef\.current = null/, /setEpData\(null\)/, /getAuthEpoch\(\) !== ep/]) assert.match(grading, re);
  setServeToken(null);
});

test("degraded auth session forces read-only role and write gates", () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(app, /const isReadOnly = authSessionError !== null \|\| baseRole\.kind === "viewer"/);
  assert.match(app, /resolveSessionRole\(baseRole, isReadOnly\)/);
  for (const gate of [
    "newChatOpen && !isReadOnly",
    "masterOpen && !isReadOnly",
    "onOpenMaster: isReadOnly ? undefined : openMaster",
    "onOpenNewTask={isReadOnly ? undefined : openNewChat}",
    "readOnly={isReadOnly}",
  ]) assert.ok(app.includes(gate), gate);
  assert.match(app, /<DeviceAuthModal[\s\S]*?readOnly=\{isReadOnly\}/);
});

test("DeviceAuthModal rename is aborted and epoch-guarded on stale auth", () => {
  const modal = readFileSync(
    new URL("../src/components/DeviceAuthModal.tsx", import.meta.url),
    "utf8",
  );
  const start = modal.indexOf("const handleSaveRename = async");
  const end = modal.indexOf("const handleRevoke = async", start);
  assert.ok(start >= 0 && end > start, "handleSaveRename block");
  const body = modal.slice(start, end);
  for (const re of [
    /getAuthEpoch\(\)/,
    /getAuthSyncEpoch\(\)/,
    /mountedRef\.current/,
    /new AbortController\(\)/,
    /renameBoundDevice\(deviceId, trimmed, controller\.signal\)/,
    /authSame\(epochBefore, syncBefore\)/,
    /finally \{/,
  ]) assert.match(body, re);
  assert.match(modal, /renameAbortRef\.current\?\.abort\(\)/);
  assert.match(modal, /renameAbortRef\.current = null/);
  assert.match(modal, /const canMutate = Boolean\(session\?\.can_mutate\) && !readOnly;/);
});

test("DeviceAuthModal bind panel and handlers enforce canMutate and abort stale binds", () => {
  const modal = readFileSync(new URL("../src/components/DeviceAuthModal.tsx", import.meta.url), "utf8");
  assert.ok(modal.includes("{canMutate && session && !session.cookie_bound && session.principal !== \"local_owner\" && ("), "bind panel gated by canMutate");
  assert.ok(!modal.includes("session && session.can_mutate"), "no bare session.can_mutate gate");
  for (const re of [/if \(bindingBrowser \|\| !canMutate\) return;/, /if \(revokingId \|\| signOutBusy \|\| !canMutate\) return;/, /new AbortController\(\)/, /bindCurrentDeviceCookie\([\s\S]*?controller\.signal/, /mountedRef\.current && !controller\.signal\.aborted/, /authSame\(epochBefore, syncBefore\)/]) assert.match(modal, re);
});
