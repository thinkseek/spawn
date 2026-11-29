import assert from "node:assert/strict";
import { test } from "node:test";

import {
  bindDeviceWithFetch,
  buildDevicePairingUrl,
  fetchAuthSessionWithFetch,
  isDeviceTokenFormat,
  listDevicesWithFetch,
  logoutDeviceWithFetch,
  normalizeAuthSession,
  renameDeviceWithFetch,
  revokeDeviceWithFetch,
  sessionRoleFromAuthSession,
  suggestDefaultDeviceLabel,
  type AuthSessionInfo,
} from "../src/deviceAuth.ts";

test("isDeviceTokenFormat accepts valid sd1 tokens and rejects malformed ones", () => {
  assert.equal(isDeviceTokenFormat("sd1.dev_abc123.secretXYZ"), true);
  assert.equal(isDeviceTokenFormat("  sd1.d1.s1  "), true);
  assert.equal(isDeviceTokenFormat("spw_master_secret"), false);
  assert.equal(isDeviceTokenFormat("sd1..secret"), false);
  assert.equal(isDeviceTokenFormat("sd1.dev."), false);
  assert.equal(isDeviceTokenFormat("sd1.dev.sec.extra"), false);
  assert.equal(isDeviceTokenFormat("sd1.dev with space.secret"), false);
  assert.equal(isDeviceTokenFormat(null), false);
});

test("suggestDefaultDeviceLabel produces friendly device names", () => {
  assert.equal(suggestDefaultDeviceLabel("Mozilla/5.0 (iPad; CPU OS 18_0)"), "iPad Browser");
  assert.equal(suggestDefaultDeviceLabel("Mozilla/5.0 (Android 15; Mobile; rv:130)"), "Android Phone");
  assert.equal(suggestDefaultDeviceLabel("Mozilla/5.0 (Linux; Android 15; Tablet)"), "Android Tablet");
  assert.equal(suggestDefaultDeviceLabel("Mozilla/5.0 (Macintosh; Intel Mac OS X)"), "Mac Browser");
  assert.equal(suggestDefaultDeviceLabel(""), "Browser device");
});

test("buildDevicePairingUrl builds an encoded root link and strips fragments/old params", () => {
  assert.equal(
    buildDevicePairingUrl("https://spawn.example.com/#/fleet?foo=1", "sd1.dev_1.sec+2/3"),
    "https://spawn.example.com/?token=sd1.dev_1.sec%2B2%2F3",
  );
  assert.throws(() => buildDevicePairingUrl("https://spawn.example.com/", "bad\ntoken"));
});

test("sessionRoleFromAuthSession maps device_operator, device_viewer, and fallback tokens cleanly", () => {
  const opSession: AuthSessionInfo = {
    authenticated: true,
    principal: "device_operator",
    role: "operator",
    can_mutate: true,
    persistent: true,
    expires_at_ms: null,
    cookie_bound: true,
    device: { id: "dev_1", label: "iPad Pro", role: "operator" },
  };
  assert.deepEqual(sessionRoleFromAuthSession(opSession, null, 1_700_000_000_000), {
    kind: "operator",
  });

  const viewerSession: AuthSessionInfo = {
    authenticated: true,
    principal: "device_viewer",
    role: "viewer",
    can_mutate: false,
    persistent: true,
    expires_at_ms: null,
    cookie_bound: true,
    device: { id: "dev_2", label: "TV", role: "viewer" },
  };
  const viewerRole = sessionRoleFromAuthSession(viewerSession, null, 1_700_000_000_000);
  assert.equal(viewerRole.kind, "viewer");
  if (viewerRole.kind === "viewer") {
    assert.ok(viewerRole.expiresAtMs > 1_700_000_000_000);
    assert.ok(Number.isFinite(new Date(viewerRole.expiresAtMs).getTime()));
  }

  assert.equal(normalizeAuthSession({ authenticated: true, role: "operator" }), null);
  assert.deepEqual(sessionRoleFromAuthSession(null, "master-tok"), { kind: "operator" });
});

test("deviceAuth fetch helpers use expected endpoints, methods, credentials, and parse responses", async () => {
  const calls: Array<{ url: string; method?: string; credentials?: RequestCredentials; body?: string }> = [];
  const sampleDevice = {
    id: "dev_1",
    label: "MacBook Pro",
    role: "operator",
    user_agent: "Mozilla/5.0",
    created_at_ms: 1000,
    last_seen_at_ms: 2000,
    revoked_at_ms: null,
    is_current: true,
  };

  const mockFetch = async (url: string, init: RequestInit): Promise<Response> => {
    calls.push({
      url,
      method: init.method,
      credentials: init.credentials,
      body: typeof init.body === "string" ? init.body : undefined,
    });
    if (url === "/api/auth/session") {
      return new Response(
        JSON.stringify({
          authenticated: true,
          principal: "device_operator",
          role: "operator",
          can_mutate: true,
          persistent: true,
          expires_at_ms: null,
          cookie_bound: true,
          device: { id: "dev_1", label: "MacBook Pro", role: "operator" },
        }),
        { status: 200 },
      );
    }
    if (url === "/api/auth/device/bind") {
      return new Response(
        JSON.stringify({
          device: sampleDevice,
          token: "sd1.dev_1.secret",
          reused: false,
          cookie_bound: true,
        }),
        { status: 201 },
      );
    }
    if (url === "/api/auth/devices?all=true") {
      return new Response(JSON.stringify({ devices: [sampleDevice] }), { status: 200 });
    }
    if (url === "/api/auth/devices/dev_1" && init.method === "PATCH") {
      return new Response(
        JSON.stringify({ device: { ...sampleDevice, label: "iPad Pro" } }),
        { status: 200 },
      );
    }
    if (url === "/api/auth/devices/dev_1/revoke" && init.method === "POST") {
      return new Response(
        JSON.stringify({ device: { ...sampleDevice, revoked_at_ms: 3000 } }),
        { status: 200 },
      );
    }
    if (url === "/api/auth/logout" && init.method === "POST") {
      return new Response(JSON.stringify({ signed_out: true, revoked: true }), { status: 200 });
    }
    return new Response(JSON.stringify({ error: "unexpected route" }), { status: 404 });
  };

  const sess = await fetchAuthSessionWithFetch(mockFetch);
  assert.equal(sess.ok, true);
  if (sess.ok) {
    assert.equal(sess.data.can_mutate, true);
    assert.equal(sess.data.device?.id, "dev_1");
  }

  const bound = await bindDeviceWithFetch(mockFetch, { label: "MacBook Pro", set_cookie: true });
  assert.equal(bound.ok, true);
  if (bound.ok) {
    assert.equal(bound.data.token, "sd1.dev_1.secret");
    assert.equal(bound.data.cookie_bound, true);
  }

  const list = await listDevicesWithFetch(mockFetch, true);
  assert.equal(list.ok, true);
  if (list.ok) {
    assert.equal(list.data.length, 1);
    assert.equal(list.data[0].is_current, true);
  }

  const renamed = await renameDeviceWithFetch(mockFetch, "dev_1", "iPad Pro");
  assert.equal(renamed.ok, true);
  if (renamed.ok) {
    assert.equal(renamed.data.label, "iPad Pro");
  }

  const revoked = await revokeDeviceWithFetch(mockFetch, "dev_1");
  assert.equal(revoked.ok, true);
  if (revoked.ok) {
    assert.equal(revoked.data.revoked_at_ms, 3000);
  }

  const out = await logoutDeviceWithFetch(mockFetch, { revoke_current: true });
  assert.equal(out.ok, true);
  if (out.ok) {
    assert.equal(out.data.revoked, true);
  }

  assert.equal(calls.length, 6);
  for (const c of calls) {
    assert.equal(c.credentials, "same-origin");
  }
  assert.equal(calls[3].method, "PATCH");
  assert.equal(calls[4].method, "POST");
  assert.equal(calls[4].url, "/api/auth/devices/dev_1/revoke");
});

test("deviceAuth propagates server error messages cleanly", async () => {
  const errFetch = async () =>
    new Response(JSON.stringify({ error: "device token db unavailable" }), { status: 503 });
  const res = await bindDeviceWithFetch(errFetch, { label: "My Phone" });
  assert.deepEqual(res, {
    ok: false,
    status: 503,
    message: "device token db unavailable",
  });
});
