import assert from "node:assert/strict";
import { test } from "node:test";

import {
  bindDeviceCookieWithFetch,
  cookieBindWarning,
  bindDeviceWithFetch,
  buildDevicePairingUrl,
  createSignOutCoordinator,
  fetchAuthSessionWithFetch,
  isDeviceTokenFormat,
  listDevicesWithFetch,
  logoutDeviceWithFetch,
  normalizeAuthSession,
  renameDeviceWithFetch,
  revokeDeviceWithFetch,
  sessionRoleForVerifiedSession,
  sessionRoleFromAuthSession,
  shouldClearAfterLogout,
  shouldClearBearerAfterAutoBind,
  shouldCompleteGateBind,
  shouldCompleteGateVerify,
  suggestDefaultDeviceLabel,
  type AuthSessionInfo,
} from "../src/deviceAuth.ts";
import {
  apiHeaders,
  bindCurrentDeviceCookie,
  bindDeviceCookieWithToken,
  clearServeTokenForSignOut,
  fetchAuthSession,
  getAuthCredentialSyncEpoch,
  getAuthEpoch,
  getAuthSyncEpoch,
  getServeToken,
  live,
  logoutCurrentDevice,
  probeAuth,
  reads,
  reportUnauthorizedStatus,
  setServeToken,
  subscribeAuthEpoch,
  subscribeAuthSync,
  verifyAndApplyToken,
} from "../src/api.ts";
import { SNAPSHOT_PREFIX, tokenScope } from "../src/snapshotCache.ts";
import { TOKEN_KEY, takeUrlToken } from "../src/token.ts";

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
  // S1: the token is in the fragment, which no request carries to the server.
  const link = buildDevicePairingUrl("https://spawn.example.com/#/fleet?foo=1", "sd1.dev_1.sec+2/3");
  assert.equal(link, "https://spawn.example.com/#token=sd1.dev_1.sec%2B2%2F3");
  assert.equal(new URL(link).search, "");
  assert.equal(
    buildDevicePairingUrl("https://spawn.example.com/deep/path?token=old&x=1#/agents/a", "sd1.dev_2.s"),
    "https://spawn.example.com/#token=sd1.dev_2.s",
  );
  assert.throws(() => buildDevicePairingUrl("https://spawn.example.com/", "bad\ntoken"));
});

test("a pairing link's token is read back from the address and leaves it", () => {
  const token = "sd1.dev_0123456789abcdef.AbC-_dEf+/=";
  const taken = takeUrlToken(buildDevicePairingUrl("https://spawn.example.com/#/fleet", token));
  assert.deepEqual(taken, { token, href: "https://spawn.example.com/" });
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

// S3: what a browser does with the cookie decides whether a saved token may
// be cleared. `cookies` is the browser's choice: "kept" sends the cookie the
// server set on the next request, "blocked" drops it.
function bindingServer(cookies: "kept" | "blocked", caller: { reused: boolean }) {
  const calls: Array<{ url: string; method: string; authorization: string | null; body: string | null }> = [];
  const device = {
    id: "dev_00000000000000a1",
    label: "iPad",
    role: "operator",
    user_agent: null,
    created_at_ms: 1000,
    last_seen_at_ms: 1000,
    revoked_at_ms: null as number | null,
  };
  let cookieSet = false;
  const fetcher = async (url: string, init: RequestInit): Promise<Response> => {
    const authorization = new Headers(init.headers).get("Authorization");
    calls.push({
      url,
      method: init.method ?? "GET",
      authorization,
      body: typeof init.body === "string" ? init.body : null,
    });
    if (url === "/api/auth/device/bind") {
      cookieSet = true;
      // S2: bound into the cookie, the answer carries no token.
      return new Response(JSON.stringify({ device, reused: caller.reused, cookie_bound: true }), {
        status: caller.reused ? 200 : 201,
      });
    }
    if (url === "/api/auth/session") {
      const byCookie = cookieSet && cookies === "kept" && device.revoked_at_ms === null;
      if (!byCookie && authorization === null) {
        return new Response(JSON.stringify({ error: "unauthorized" }), { status: 401 });
      }
      return new Response(
        JSON.stringify({
          authenticated: true,
          principal: byCookie ? "device_operator" : "admin_token",
          role: "operator",
          can_mutate: true,
          persistent: true,
          expires_at_ms: null,
          cookie_bound: byCookie,
          device: byCookie ? { id: device.id, label: device.label, role: "operator" } : null,
        }),
        { status: 200 },
      );
    }
    if (url === `/api/auth/devices/${device.id}/revoke`) {
      device.revoked_at_ms = 2000;
      return new Response(JSON.stringify({ device }), { status: 200 });
    }
    return new Response(JSON.stringify({ error: "unexpected route" }), { status: 404 });
  };
  return { calls, device, fetcher };
}

const BEARER = { Accept: "application/json", Authorization: "Bearer master-secret" };

test("a cookie the browser sends back is bound, checked with no Authorization header", async () => {
  const { calls, device, fetcher } = bindingServer("kept", { reused: false });
  const result = await bindDeviceCookieWithFetch(fetcher, { label: "iPad" }, BEARER);
  assert.equal(result.kind, "bound");
  assert.deepEqual(
    calls.map((call) => [call.method, call.url, call.authorization]),
    [
      ["POST", "/api/auth/device/bind", "Bearer master-secret"],
      // The check: the cookie alone, or it would pass on the bearer.
      ["GET", "/api/auth/session", null],
    ],
  );
  assert.deepEqual(JSON.parse(calls[0].body ?? ""), { label: "iPad", set_cookie: true });
  assert.equal(device.revoked_at_ms, null);
});

test("a cookie the browser drops is not bound, and the device minted for it is revoked", async () => {
  const { calls, device, fetcher } = bindingServer("blocked", { reused: false });
  const result = await bindDeviceCookieWithFetch(fetcher, { label: "iPad" }, BEARER);
  // Not `bound`: the caller keeps its saved token (TokenGate, App, the modal).
  assert.equal(result.kind, "cookie_not_kept");
  assert.deepEqual(
    calls.map((call) => [call.method, call.url, call.authorization]),
    [
      ["POST", "/api/auth/device/bind", "Bearer master-secret"],
      ["GET", "/api/auth/session", null],
      // No one holds the minted device's secret: revoked as the caller.
      ["POST", `/api/auth/devices/${device.id}/revoke`, "Bearer master-secret"],
    ],
  );
  assert.equal(device.revoked_at_ms, 2000);
  // Revoked again: nothing left behind, nothing to warn of.
  assert.equal(result.kind === "cookie_not_kept" && result.left_active, null);
  assert.equal(cookieBindWarning(result), null);
});

test("a revoke that fails after a dropped cookie is reported, and the saved token stays", async () => {
  const { calls, device, fetcher } = bindingServer("blocked", { reused: false });
  const SECRET = "master-secret";
  for (const failing of [
    {
      name: "the server refuses",
      revoke: async () => new Response(JSON.stringify({ error: "store busy" }), { status: 503 }),
      left: { status: 503, message: "store busy" },
      answer: "HTTP 503: store busy",
    },
    {
      name: "the request never arrives",
      revoke: async (): Promise<Response> => {
        throw new TypeError("Failed to fetch");
      },
      left: { status: 0, message: "Failed to fetch" },
      answer: "Failed to fetch",
    },
  ]) {
    calls.length = 0;
    const revokeFails = (url: string, init: RequestInit): Promise<Response> =>
      url.endsWith("/revoke") ? failing.revoke() : fetcher(url, init);
    const result = await bindDeviceCookieWithFetch(revokeFails, { label: "iPad" }, BEARER);
    // Still not `bound`: the caller keeps its saved token, exactly as when
    // the revoke works.
    assert.equal(result.kind, "cookie_not_kept", failing.name);
    assert.deepEqual(
      result,
      { kind: "cookie_not_kept", device, left_active: failing.left },
      failing.name,
    );
    assert.equal(device.revoked_at_ms, null, "the device is still active");
    const warning = cookieBindWarning(result);
    assert.equal(
      warning,
      `device ${device.id} (${device.label}) was made for a cookie this browser did not keep and could not be revoked (${failing.answer}); it is still active, revoke it in the device list`,
      failing.name,
    );
    assert.ok(!warning?.includes(SECRET), "the warning carries no credential");
  }
});

test("a dropped cookie never revokes the caller's own device token", async () => {
  const { calls, device, fetcher } = bindingServer("blocked", { reused: true });
  const own = { Accept: "application/json", Authorization: "Bearer sd1.dev_00000000000000a1.s" };
  const result = await bindDeviceCookieWithFetch(fetcher, { mint_new: false }, own);
  // The caller's own device: not revoked, and not reported as left behind.
  assert.deepEqual(result, { kind: "cookie_not_kept", device, left_active: null });
  assert.equal(calls.length, 2, "bind and the check, no revoke");
  assert.equal(device.revoked_at_ms, null);
});

test("another device's cookie does not count as this bind's", async () => {
  // The browser already holds a cookie of some other device, and drops the new one.
  const { device, fetcher } = bindingServer("blocked", { reused: false });
  const withOldCookie = async (url: string, init: RequestInit): Promise<Response> =>
    url === "/api/auth/session"
      ? new Response(
          JSON.stringify({
            authenticated: true,
            principal: "device_operator",
            role: "operator",
            can_mutate: true,
            persistent: true,
            expires_at_ms: null,
            cookie_bound: true,
            device: { id: "dev_00000000000000ff", label: "Old", role: "operator" },
          }),
          { status: 200 },
        )
      : fetcher(url, init);
  const result = await bindDeviceCookieWithFetch(withOldCookie, {}, BEARER);
  assert.equal(result.kind, "cookie_not_kept");
  assert.equal(device.revoked_at_ms, 2000);
});

test("a refused bind is reported as it was, with nothing checked or revoked", async () => {
  let calls = 0;
  const refusing = async () => {
    calls += 1;
    return new Response(JSON.stringify({ error: "unauthorized" }), { status: 401 });
  };
  assert.deepEqual(await bindDeviceCookieWithFetch(refusing, {}, BEARER), {
    kind: "refused",
    status: 401,
    message: "unauthorized",
  });
  assert.equal(calls, 1);
});

test("sessionRoleForVerifiedSession fails closed when session is null unless token itself is sv1 viewer", () => {
  const nowMs = 1_700_000_000_000;
  const opSession: AuthSessionInfo = {
    authenticated: true,
    principal: "device_operator",
    role: "operator",
    can_mutate: true,
    persistent: true,
    expires_at_ms: null,
    cookie_bound: true,
    device: { id: "dev_op", label: "Mac", role: "operator" },
  };
  const viewerSession: AuthSessionInfo = {
    authenticated: true,
    principal: "device_viewer",
    role: "viewer",
    can_mutate: false,
    persistent: true,
    expires_at_ms: null,
    cookie_bound: true,
    device: { id: "dev_vw", label: "Phone", role: "viewer" },
  };

  assert.deepEqual(sessionRoleForVerifiedSession(opSession, null, nowMs), { kind: "operator" });
  assert.equal(sessionRoleForVerifiedSession(viewerSession, null, nowMs).kind, "viewer");

  // Pending / failed session check must fail closed to viewer even for master/sd1/cookie-only sessions.
  for (const rawToken of [null, "master-tok", "sd1.dev_abc.secret123"]) {
    const fallback = sessionRoleForVerifiedSession(null, rawToken, nowMs);
    assert.equal(fallback.kind, "viewer");
    if (fallback.kind === "viewer") {
      assert.ok(fallback.expiresAtMs > nowMs);
    }
  }

  // Stateless sv1 viewer tokens retain their own expiry timestamp.
  const sv1Token = `sv1.1700003600.${"a".repeat(43)}`;
  assert.deepEqual(sessionRoleForVerifiedSession(null, sv1Token, nowMs), {
    kind: "viewer",
    expiresAtMs: 1_700_003_600_000,
  });
});

test("shouldClearBearerAfterAutoBind allows clearing bound bearer only when only bind advanced the epoch", async () => {
  const device = {
    id: "dev_1",
    label: "Mac",
    role: "operator" as const,
    user_agent: "Mozilla/5.0",
    created_at_ms: 1000,
    last_seen_at_ms: 2000,
    revoked_at_ms: null,
    is_current: true,
  };
  assert.equal(
    shouldClearBearerAfterAutoBind(
      { kind: "bound", device },
      "sd1.dev_1.secret",
      "sd1.dev_1.secret",
      4,
      5,
    ),
    true,
  );
  assert.equal(
    shouldClearBearerAfterAutoBind(null, "sd1.dev_1.secret", "sd1.dev_1.secret", 4, 4),
    false,
  );
  assert.equal(
    shouldClearBearerAfterAutoBind(
      { kind: "cookie_not_kept", device, left_active: null },
      "sd1.dev_1.secret",
      "sd1.dev_1.secret",
      4,
      5,
    ),
    false,
  );
  assert.equal(
    shouldClearBearerAfterAutoBind(
      { kind: "refused", status: 401, message: "denied" },
      "sd1.dev_1.secret",
      "sd1.dev_1.secret",
      4,
      5,
    ),
    false,
  );
  assert.equal(
    shouldClearBearerAfterAutoBind(
      { kind: "stale" },
      "sd1.dev_1.secret",
      "sd1.dev_1.secret",
      4,
      5,
    ),
    false,
  );
  assert.equal(
    shouldClearBearerAfterAutoBind(
      { kind: "bound", device },
      "sd1.dev_1.secret",
      "sd1.other.secret",
      4,
      5,
    ),
    false,
  );
  assert.equal(
    shouldClearBearerAfterAutoBind(
      { kind: "bound", device },
      "sd1.dev_1.secret",
      "sd1.dev_1.secret",
      4,
      6,
    ),
    false,
  );

  const prevFetch = globalThis.fetch;
  const prevStorageDesc = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const store = new Map<string, string>();
  const mockLocalStorage = {
    get length() {
      return store.size;
    },
    clear: () => store.clear(),
    getItem: (k: string) => store.get(k) ?? null,
    key: (i: number) => [...store.keys()][i] ?? null,
    removeItem: (k: string) => void store.delete(k),
    setItem: (k: string, v: string) => void store.set(k, v),
  };

  try {
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      writable: true,
      value: mockLocalStorage,
    });
    const sentAuth: Array<string | undefined> = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      const headers = (init?.headers ?? {}) as Record<string, string>;
      sentAuth.push(headers.Authorization);
      if (url === "/api/auth/device/bind") {
        return new Response(
          JSON.stringify({ device, reused: true, cookie_bound: true }),
          { status: 200 },
        );
      }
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
            device: { id: "dev_1", label: "Mac", role: "operator" },
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ error: "not found" }), { status: 404 });
    }) as typeof fetch;

    const bearer = "sd1.dev_1.secret";
    setServeToken(bearer);
    assert.equal(store.get(TOKEN_KEY), bearer);

    const epochBeforeBind = getAuthEpoch();
    const bind = await bindCurrentDeviceCookie({ mint_new: false });
    assert.equal(bind.kind, "bound");
    assert.equal(getAuthEpoch(), epochBeforeBind + 1);
    assert.equal(
      shouldClearBearerAfterAutoBind(
        bind,
        bearer,
        getServeToken(),
        epochBeforeBind,
        getAuthEpoch(),
      ),
      true,
    );

    setServeToken(null, { keepLive: true });
    assert.equal(getServeToken(), null);
    assert.equal(store.get(TOKEN_KEY), undefined);
    assert.equal(apiHeaders().Authorization, undefined);
    assert.equal(sentAuth[sentAuth.length - 1], undefined, "cookie-only verify omits bearer");

    // syncGen mismatch must block cleanup even if epoch +1 matched.
    assert.equal(
      shouldClearBearerAfterAutoBind(
        { kind: "bound", device },
        bearer,
        bearer,
        10,
        11,
        2,
        3,
      ),
      false,
    );

    // Deferred bind racing reportUnauthorizedStatus(401): epoch never advances and bearer stays intact.
    setServeToken(bearer);
    let syncGen = 0;
    const syncEvents: string[] = [];
    const unsub = subscribeAuthSync((ev) => {
      syncGen += 1;
      syncEvents.push(ev.kind);
    });
    try {
      let releaseBind!: () => void;
      globalThis.fetch = (async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url === "/api/auth/device/bind") {
          await new Promise<void>((r) => {
            releaseBind = r;
          });
          return new Response(
            JSON.stringify({ device, reused: true, cookie_bound: true }),
            { status: 200 },
          );
        }
        return new Response(
          JSON.stringify({
            authenticated: true,
            principal: "device_operator",
            role: "operator",
            can_mutate: true,
            persistent: true,
            expires_at_ms: null,
            cookie_bound: true,
            device: { id: "dev_1", label: "Mac", role: "operator" },
          }),
          { status: 200 },
        );
      }) as typeof fetch;

      const epochBeforeRace = getAuthEpoch();
      const syncGenBeforeRace = getAuthSyncEpoch();
      const localSyncBeforeRace = syncGen;
      const pendingBind = bindCurrentDeviceCookie({ mint_new: false });
      await new Promise((r) => setImmediate(r));
      reportUnauthorizedStatus(401);
      releaseBind();
      const racedBind = await pendingBind;
      assert.deepEqual(racedBind, { kind: "stale" });
      assert.equal(getAuthEpoch(), epochBeforeRace, "401-raced bind must not advance auth epoch");
      assert.equal(syncGen, localSyncBeforeRace + 1);
      assert.equal(getAuthSyncEpoch(), syncGenBeforeRace + 1);
      assert.equal(
        shouldClearBearerAfterAutoBind(
          racedBind,
          bearer,
          getServeToken(),
          epochBeforeRace,
          getAuthEpoch(),
          syncGenBeforeRace,
          getAuthSyncEpoch(),
        ),
        false,
      );
      assert.equal(getServeToken(), bearer);

      // Deferred bindCurrentDeviceCookie racing a token swap returns stale and preserves replacement bearer.
      setServeToken(bearer);
      const swapBind = bindCurrentDeviceCookie({ mint_new: false });
      await new Promise((r) => setImmediate(r));
      setServeToken("sd1.replacement.secret");
      const epochAfterSwap = getAuthEpoch();
      releaseBind();
      const swappedResult = await swapBind;
      assert.deepEqual(swappedResult, { kind: "stale" });
      assert.equal(getAuthEpoch(), epochAfterSwap, "swapped bind must not advance auth epoch");
      assert.equal(getServeToken(), "sd1.replacement.secret");
      assert.equal(store.get(TOKEN_KEY), "sd1.replacement.secret");

      // Deferred bindCurrentDeviceCookie racing controller.abort() returns stale and preserves bearer.
      const abortBindController = new AbortController();
      const epochBeforeAbortBind = getAuthEpoch();
      const abortBind = bindCurrentDeviceCookie({ mint_new: false }, abortBindController.signal);
      await new Promise((r) => setImmediate(r));
      abortBindController.abort();
      releaseBind();
      assert.deepEqual(await abortBind, { kind: "stale" });
      assert.equal(getAuthEpoch(), epochBeforeAbortBind);
      assert.equal(getServeToken(), "sd1.replacement.secret");
      assert.equal(store.get(TOKEN_KEY), "sd1.replacement.secret");

      // Deferred bindDeviceCookieWithToken racing a token swap returns stale without advancing auth epoch.
      const gateSwapBind = bindDeviceCookieWithToken("sd1.dev_1.secret", { mint_new: false });
      await new Promise((r) => setImmediate(r));
      setServeToken("sd1.replacement2.secret");
      const epochAfterSwap2 = getAuthEpoch();
      releaseBind();
      assert.deepEqual(await gateSwapBind, { kind: "stale" });
      assert.equal(getAuthEpoch(), epochAfterSwap2);
      assert.equal(getServeToken(), "sd1.replacement2.secret");

      // Fetch rejecting with AbortError on signal abort also resolves to stale without throwing.
      globalThis.fetch = ((_input: RequestInfo | URL, init?: RequestInit) =>
        new Promise<Response>((_resolve, reject) => {
          const sig = init?.signal;
          const failAbort = () =>
            reject(new DOMException("The operation was aborted.", "AbortError"));
          if (sig?.aborted) {
            failAbort();
            return;
          }
          sig?.addEventListener("abort", failAbort, { once: true });
        })) as typeof fetch;

      const epochBeforeAbortReject = getAuthEpoch();
      const acReject1 = new AbortController();
      const pRejectCurrent = bindCurrentDeviceCookie({ mint_new: false }, acReject1.signal);
      await new Promise((r) => setImmediate(r));
      acReject1.abort();
      assert.deepEqual(await pRejectCurrent, { kind: "stale" });

      const acReject2 = new AbortController();
      const pRejectToken = bindDeviceCookieWithToken(
        "sd1.dev_1.secret",
        { mint_new: false },
        acReject2.signal,
      );
      await new Promise((r) => setImmediate(r));
      acReject2.abort();
      assert.deepEqual(await pRejectToken, { kind: "stale" });
      assert.equal(getAuthEpoch(), epochBeforeAbortReject);
      assert.equal(getServeToken(), "sd1.replacement2.secret");
    } finally {
      unsub();
    }

    // Stale fetchAuthSession 401 after token swap or abort must emit zero unauthorized sync events.
    const staleEvents: string[] = [];
    const unsubStale = subscribeAuthSync((ev) => staleEvents.push(ev.kind));
    try {
      let releaseSession1!: () => void;
      let releaseSession2!: () => void;
      let callCount = 0;
      globalThis.fetch = (async () => {
        callCount += 1;
        await new Promise<void>((r) => {
          if (callCount === 1) releaseSession1 = r;
          else releaseSession2 = r;
        });
        return new Response(JSON.stringify({ error: "unauthorized" }), { status: 401 });
      }) as typeof fetch;

      setServeToken("token-alpha");
      const pSwap = fetchAuthSession();
      await new Promise((r) => setImmediate(r));
      setServeToken("token-beta");
      releaseSession1();
      const resSwap = await pSwap;
      assert.equal(resSwap.ok, false);
      assert.equal(staleEvents.length, 0, "stale 401 after token swap emits no unauthorized event");

      const ac = new AbortController();
      const pAbort = fetchAuthSession(ac.signal);
      await new Promise((r) => setImmediate(r));
      ac.abort();
      releaseSession2();
      const resAbort = await pAbort;
      assert.equal(resAbort.ok, false);
      assert.equal(staleEvents.length, 0, "stale 401 after abort emits no unauthorized event");
    } finally {
      unsubStale();
    }

    // verifyAndApplyToken applies fresh verification and refuses stale overwrite on token swap, 401, or abort.
    globalThis.fetch = (async () =>
      new Response(JSON.stringify({ sessions: [] }), { status: 200 })) as typeof fetch;
    const freshVerify = await verifyAndApplyToken("spw_fresh");
    assert.deepEqual(freshVerify, { kind: "applied" });
    assert.equal(getServeToken(), "spw_fresh");
    assert.equal(store.get(TOKEN_KEY), "spw_fresh");

    let releaseVerifySwap!: () => void;
    globalThis.fetch = (async () => {
      await new Promise<void>((r) => {
        releaseVerifySwap = r;
      });
      return new Response(JSON.stringify({ sessions: [] }), { status: 200 });
    }) as typeof fetch;
    const pVerifySwap = verifyAndApplyToken("spw_old");
    await new Promise((r) => setImmediate(r));
    setServeToken("spw_newer");
    releaseVerifySwap();
    assert.deepEqual(await pVerifySwap, { kind: "stale" });
    assert.equal(getServeToken(), "spw_newer");
    assert.equal(store.get(TOKEN_KEY), "spw_newer");

    let releaseVerify401!: () => void;
    globalThis.fetch = (async () => {
      await new Promise<void>((r) => {
        releaseVerify401 = r;
      });
      return new Response(JSON.stringify({ sessions: [] }), { status: 200 });
    }) as typeof fetch;
    const pVerify401 = verifyAndApplyToken("spw_old");
    await new Promise((r) => setImmediate(r));
    reportUnauthorizedStatus(401);
    releaseVerify401();
    assert.deepEqual(await pVerify401, { kind: "stale" });
    assert.equal(getServeToken(), "spw_newer");

    globalThis.fetch = ((_input: RequestInfo | URL, init?: RequestInit) =>
      new Promise<Response>((_resolve, reject) => {
        const sig = init?.signal;
        const failAbort = () =>
          reject(new DOMException("The operation was aborted.", "AbortError"));
        if (sig?.aborted) {
          failAbort();
          return;
        }
        sig?.addEventListener("abort", failAbort, { once: true });
      })) as typeof fetch;
    const verifyAc = new AbortController();
    const pVerifyAbort = verifyAndApplyToken("spw_abort", verifyAc.signal);
    await new Promise((r) => setImmediate(r));
    verifyAc.abort();
    assert.deepEqual(await pVerifyAbort, { kind: "stale" });
    assert.equal(getServeToken(), "spw_newer");

    // 200 response body read rejecting with AbortError while signal is live becomes stale without applying token.
    globalThis.fetch = (async () =>
      ({
        ok: true,
        status: 200,
        headers: new Headers({ ETag: 'W/"live-body-abort"' }),
        async json() {
          throw new DOMException("stream aborted", "AbortError");
        },
        async arrayBuffer() {
          return new ArrayBuffer(0);
        },
      }) as unknown as Response) as typeof fetch;
    const liveAc = new AbortController();
    assert.deepEqual(await verifyAndApplyToken("spw_body_abort", liveAc.signal), { kind: "stale" });
    assert.equal(liveAc.signal.aborted, false);
    assert.equal(getServeToken(), "spw_newer");

    // Listener-reentrant replacement during setServeToken stops verifyAndApplyToken from caching under replacement scope.
    const sessMap = new Map<string, string>();
    const prevWindowDesc = Object.getOwnPropertyDescriptor(globalThis, "window");
    const mockSessionStorage = {
      get length() {
        return sessMap.size;
      },
      key: (i: number) => [...sessMap.keys()][i] ?? null,
      getItem: (k: string) => sessMap.get(k) ?? null,
      setItem: (k: string, v: string) => void sessMap.set(k, v),
      removeItem: (k: string) => void sessMap.delete(k),
    };
    try {
      Object.defineProperty(globalThis, "window", {
        configurable: true,
        writable: true,
        value: { sessionStorage: mockSessionStorage },
      });
      reads.clear();
      let swappedInListener = false;
      const unsubReentrantVerify = subscribeAuthEpoch(() => {
        if (!swappedInListener && getServeToken() === "spw_orig") {
          swappedInListener = true;
          setServeToken("spw_listener_replacement");
        }
      });
      try {
        globalThis.fetch = (async () =>
          new Response(JSON.stringify({ sessions: [] }), {
            status: 200,
            headers: { ETag: 'W/"orig-etag"' },
          })) as typeof fetch;
        assert.deepEqual(await verifyAndApplyToken("spw_orig"), { kind: "stale" });
        assert.equal(getServeToken(), "spw_listener_replacement");
        assert.equal(reads.etagOf("/api/overview"), null);
        assert.equal(
          sessMap.has(`${SNAPSHOT_PREFIX}${tokenScope("spw_listener_replacement")}:/api/overview`),
          false,
        );
      } finally {
        unsubReentrantVerify();
      }
    } finally {
      if (prevWindowDesc) {
        Object.defineProperty(globalThis, "window", prevWindowDesc);
      } else {
        delete (globalThis as { window?: unknown }).window;
      }
    }

    // Listener-reentrant signal abort on bind advance returns stale instead of bound.
    for (const mode of ["current", "token"] as const) {
      setServeToken("sd1.dev_1.secret");
      const listenerAc = new AbortController();
      const unsubAbortBind = subscribeAuthEpoch(() => {
        listenerAc.abort();
      });
      try {
        globalThis.fetch = (async (input: RequestInfo | URL) => {
          const url = String(input);
          if (url === "/api/auth/device/bind") {
            return new Response(
              JSON.stringify({ device, reused: true, cookie_bound: true }),
              { status: 200 },
            );
          }
          return new Response(
            JSON.stringify({
              authenticated: true,
              principal: "device_operator",
              role: "operator",
              can_mutate: true,
              persistent: true,
              expires_at_ms: null,
              cookie_bound: true,
              device: { id: "dev_1", label: "Mac", role: "operator" },
            }),
            { status: 200 },
          );
        }) as typeof fetch;
        const listenerBind =
          mode === "current"
            ? await bindCurrentDeviceCookie({ mint_new: false }, listenerAc.signal)
            : await bindDeviceCookieWithToken("sd1.dev_1.secret", { mint_new: false }, listenerAc.signal);
        assert.deepEqual(listenerBind, { kind: "stale" });
      } finally {
        unsubAbortBind();
      }
    }

    // Bind response body-read rejections: AbortError -> stale, 401-raced stream failure -> stale, live stream failure -> refused.
    globalThis.fetch = (async () =>
      ({
        ok: true,
        status: 200,
        headers: new Headers(),
        async text() {
          throw new DOMException("body aborted", "AbortError");
        },
      }) as unknown as Response) as typeof fetch;
    const bindLiveAc = new AbortController();
    assert.deepEqual(await bindCurrentDeviceCookie({ mint_new: false }, bindLiveAc.signal), { kind: "stale" });
    assert.deepEqual(
      await bindDeviceCookieWithToken("sd1.dev_1.secret", { mint_new: false }, bindLiveAc.signal),
      { kind: "stale" },
    );

    let releaseBodyErr!: () => void;
    globalThis.fetch = (async () =>
      ({
        ok: true,
        status: 200,
        headers: new Headers(),
        async text() {
          await new Promise<void>((r) => {
            releaseBodyErr = r;
          });
          throw new Error("body stream broken");
        },
      }) as unknown as Response) as typeof fetch;

    const pRacedBindBody = bindCurrentDeviceCookie({ mint_new: false });
    await new Promise((r) => setImmediate(r));
    reportUnauthorizedStatus(401);
    releaseBodyErr();
    assert.deepEqual(await pRacedBindBody, { kind: "stale" });

    const pRacedTokenBindBody = bindDeviceCookieWithToken("sd1.dev_1.secret", { mint_new: false });
    await new Promise((r) => setImmediate(r));
    reportUnauthorizedStatus(401);
    releaseBodyErr();
    assert.deepEqual(await pRacedTokenBindBody, { kind: "stale" });

    const pLiveBindBodyErr = bindCurrentDeviceCookie({ mint_new: false });
    await new Promise((r) => setImmediate(r));
    releaseBodyErr();
    assert.deepEqual(await pLiveBindBodyErr, {
      kind: "refused",
      status: 0,
      message: "body stream broken",
      code: "network_error",
    });

    // logoutCurrentDevice racing a replacement token returns stale without wiping the new token.
    setServeToken("sd1.old.secret");
    let releaseLogout!: () => void;
    globalThis.fetch = (async () => {
      await new Promise<void>((r) => {
        releaseLogout = r;
      });
      return new Response(JSON.stringify({ signed_out: true, revoked: false }), { status: 200 });
    }) as typeof fetch;
    const epochBeforeLogoutRace = getAuthEpoch();
    const syncBeforeLogoutRace = getAuthSyncEpoch();
    const pLogoutRace = logoutCurrentDevice({ revoke_current: false });
    await new Promise((r) => setImmediate(r));
    setServeToken("spw_replacement");
    const epochAfterSwapBeforeLogout = getAuthEpoch();
    releaseLogout();
    const logoutRaceRes = await pLogoutRace;
    assert.deepEqual(logoutRaceRes, { ok: false, status: 0, message: "", code: "stale" });
    assert.equal(getAuthEpoch(), epochAfterSwapBeforeLogout);
    assert.equal(getServeToken(), "spw_replacement");
    assert.equal(
      shouldClearAfterLogout(
        logoutRaceRes,
        "sd1.old.secret",
        getServeToken(),
        epochBeforeLogoutRace,
        getAuthEpoch(),
        syncBeforeLogoutRace,
        getAuthSyncEpoch(),
      ),
      false,
    );

    // Pure UI continuation helpers match expected +1 epoch & unchanged sync invariants.
    assert.equal(shouldCompleteGateBind({ kind: "bound", device }, 4, 5, 2, 2), true);
    assert.equal(shouldCompleteGateBind({ kind: "bound", device }, 4, 6, 2, 2), false);
    assert.equal(shouldCompleteGateBind({ kind: "bound", device }, 4, 5, 2, 3), false);
    assert.equal(shouldCompleteGateBind({ kind: "stale" }, 4, 5, 2, 2), false);

    assert.equal(shouldCompleteGateVerify({ kind: "applied" }, 8, 9, 1, 1), true);
    assert.equal(shouldCompleteGateVerify({ kind: "applied" }, 8, 10, 1, 1), false);
    assert.equal(shouldCompleteGateVerify({ kind: "applied" }, 8, 9, 1, 2), false);
    assert.equal(shouldCompleteGateVerify({ kind: "stale" }, 8, 9, 1, 1), false);

    assert.equal(
      shouldClearAfterLogout(
        { ok: true, data: { signed_out: true, revoked: false } },
        "old",
        "old",
        3,
        4,
        1,
        1,
      ),
      true,
    );
    assert.equal(
      shouldClearAfterLogout(
        { ok: false, status: 500, message: "err" },
        "old",
        "old",
        3,
        3,
        1,
        1,
      ),
      true,
    );
    assert.equal(
      shouldClearAfterLogout(
        { ok: false, status: 500, message: "err" },
        "old",
        "new",
        3,
        4,
        1,
        2,
      ),
      false,
    );

    // live.stop() subscriber replacing token during logoutCurrentDevice returns stale and keeps new session caches.
    setServeToken("sd1.logout_orig.secret");
    reads.clear();
    let replacedDuringStop = false;
    const unsubLiveStop = live.subscribe((signal) => {
      if (!replacedDuringStop && signal.kind === "status" && signal.status.state === "idle") {
        replacedDuringStop = true;
        setServeToken("spw_replaced_in_stop");
        reads.seed("/api/overview", 'W/"new-session"', { sessions: [] });
      }
    });
    try {
      globalThis.fetch = (async () =>
        new Response(JSON.stringify({ signed_out: true, revoked: false }), { status: 200 })) as typeof fetch;
      const stopRaceRes = await logoutCurrentDevice({ revoke_current: false });
      assert.equal(replacedDuringStop, true);
      assert.deepEqual(stopRaceRes, { ok: false, status: 0, message: "", code: "stale" });
      assert.equal(getServeToken(), "spw_replaced_in_stop");
      assert.equal(reads.etagOf("/api/overview"), 'W/"new-session"');
    } finally {
      unsubLiveStop();
      reads.clear();
    }

    // 401 listener aborting bindCurrentDeviceCookie's signal returns stale; un-aborted 401 returns refused(401).
    setServeToken("sd1.dev_1.secret");
    globalThis.fetch = (async () =>
      new Response(JSON.stringify({ error: "unauthorized" }), { status: 401 })) as typeof fetch;

    const normal401Bind = await bindCurrentDeviceCookie({ mint_new: false });
    assert.equal(normal401Bind.kind, "refused");
    if (normal401Bind.kind === "refused") {
      assert.equal(normal401Bind.status, 401);
    }

    const abortIn401Ac = new AbortController();
    const unsub401Abort = subscribeAuthSync((ev) => {
      if (ev.kind === "unauthorized") abortIn401Ac.abort();
    });
    try {
      assert.deepEqual(
        await bindCurrentDeviceCookie({ mint_new: false }, abortIn401Ac.signal),
        { kind: "stale" },
      );
    } finally {
      unsub401Abort();
    }

    // probeAuth with 200 body stream rejecting AbortError while signal stays live rethrows AbortError cleanly.
    globalThis.fetch = (async () =>
      ({
        ok: true,
        status: 200,
        headers: new Headers(),
        async json() {
          throw new DOMException("body aborted", "AbortError");
        },
        async arrayBuffer() {
          return new ArrayBuffer(0);
        },
      }) as unknown as Response) as typeof fetch;
    const probeLiveAc = new AbortController();
    await assert.rejects(
      probeAuth(probeLiveAc.signal),
      (err: unknown) => err instanceof Error && err.name === "AbortError",
    );
    assert.equal(probeLiveAc.signal.aborted, false);
  } finally {
    setServeToken(null);
    globalThis.fetch = prevFetch;
    if (prevStorageDesc) {
      Object.defineProperty(globalThis, "localStorage", prevStorageDesc);
    } else {
      delete (globalThis as { localStorage?: unknown }).localStorage;
    }
  }
});

test("clearServeTokenForSignOut, createSignOutCoordinator, and aborted probeAuth protect replacement sessions", async () => {
  const prevFetch = globalThis.fetch;
  const prevStorageDesc = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const store = new Map<string, string>();
  const mockLocalStorage = {
    get length() {
      return store.size;
    },
    clear: () => store.clear(),
    getItem: (k: string) => store.get(k) ?? null,
    key: (i: number) => [...store.keys()][i] ?? null,
    removeItem: (k: string) => void store.delete(k),
    setItem: (k: string, v: string) => void store.set(k, v),
  };

  try {
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      writable: true,
      value: mockLocalStorage,
    });

    // 1. Replacement session + cache seeded during clearServeTokenForSignOut's live.stop() must survive.
    setServeToken("sd1.orig_signout.secret");
    reads.clear();
    let injectedTokenDuringStop = false;
    const unsubStopToken = live.subscribe((signal) => {
      if (!injectedTokenDuringStop && signal.kind === "status" && signal.status.state === "idle") {
        injectedTokenDuringStop = true;
        setServeToken("spw_replacement_after_stop");
        reads.seed("/api/overview", 'W/"kept-after-stop"', { sessions: [] });
      }
    });
    try {
      const completed = clearServeTokenForSignOut();
      assert.equal(injectedTokenDuringStop, true);
      assert.equal(completed, false);
      assert.equal(getServeToken(), "spw_replacement_after_stop");
      assert.equal(reads.etagOf("/api/overview"), 'W/"kept-after-stop"');
    } finally {
      unsubStopToken();
      reads.clear();
    }

    // 2. Cookie-only bind inside clearServeTokenForSignOut's live.stop() keeps newly seeded cache too.
    setServeToken("sd1.cookie_race.secret");
    reads.clear();
    let injectedCookieDuringStop = false;
    const unsubStopCookie = live.subscribe((signal) => {
      if (!injectedCookieDuringStop && signal.kind === "status" && signal.status.state === "idle") {
        injectedCookieDuringStop = true;
        setServeToken(null, { keepLive: true });
        reads.seed("/api/overview", 'W/"cookie-after-stop"', { sessions: [] });
      }
    });
    try {
      const completed = clearServeTokenForSignOut();
      assert.equal(injectedCookieDuringStop, true);
      assert.equal(completed, false);
      assert.equal(getServeToken(), null);
      assert.equal(reads.etagOf("/api/overview"), 'W/"cookie-after-stop"');
    } finally {
      unsubStopCookie();
      reads.clear();
    }

    // 3. Replacement installed during signed_out epoch listener makes clearServeTokenForSignOut return false.
    setServeToken("sd1.epoch_race.secret");
    let injectedDuringEpoch = false;
    const unsubEpochRace = subscribeAuthEpoch((_epoch, reason) => {
      if (!injectedDuringEpoch && reason === "signed_out") {
        injectedDuringEpoch = true;
        setServeToken("spw_replacement_in_epoch");
      }
    });
    try {
      const completed = clearServeTokenForSignOut();
      assert.equal(injectedDuringEpoch, true);
      assert.equal(completed, false);
      assert.equal(getServeToken(), "spw_replacement_in_epoch");
    } finally {
      unsubEpochRace();
    }
    assert.equal(clearServeTokenForSignOut(), true);

    // 4. App-lifetime sign-out coordinator deduplicates concurrent actions and ignores drawer unmount.
    let appMounted = true;
    let drawerMounted = true;
    let token: string | null = "sd1.dev_curr.secret";
    let epoch = 10;
    let sync = 4;
    let signedOutDetails: Array<{ problem: string | null }> = [];
    let invalidateCount = 0;
    let stopCount = 0;
    let resolveLogout!: (value: { ok: true; data: { signed_out: boolean; revoked: boolean } }) => void;
    let logoutCalls = 0;

    const coord = createSignOutCoordinator({
      isAppMounted: () => appMounted,
      getToken: () => token,
      getEpoch: () => epoch,
      getSync: () => sync,
      stopLive: () => {
        stopCount += 1;
      },
      invalidatePendingOps: () => {
        invalidateCount += 1;
      },
      logout: () => {
        logoutCalls += 1;
        return new Promise((resolve) => {
          resolveLogout = resolve;
        });
      },
      clearTokenForSignOut: () => {
        token = null;
        epoch += 1;
        return true;
      },
      onSignedOut: (detail) => {
        // Simulates App completion independent of drawerMounted.
        signedOutDetails.push(detail);
      },
    });

    const pDirect = coord.runSignOut({ revokeCurrent: false });
    // Even if user closes drawer and triggers revoke completion for current device while logout is pending,
    // no duplicate logout request is sent and closing drawer does not abort completion.
    drawerMounted = false;
    assert.equal(drawerMounted, false);
    const pRevokeSignOut = coord.runSignOut({ revokeCurrent: false });
    assert.equal(logoutCalls, 1);
    assert.equal(stopCount, 1);
    assert.equal(invalidateCount, 1);

    epoch += 1; // Server 200 inside logoutCurrentDevice advances epoch once.
    resolveLogout({ ok: true, data: { signed_out: true, revoked: false } });
    const [directRes, revokeRes] = await Promise.all([pDirect, pRevokeSignOut]);
    assert.deepEqual(directRes, { kind: "signed_out", revoked: false });
    assert.deepEqual(revokeRes, { kind: "signed_out", revoked: false });
    assert.equal(token, null);
    assert.deepEqual(signedOutDetails, [{ problem: null }]);

    // 5. Coordinator skips onSignedOut if final clear returns false (replacement installed during stop),
    // and allows signing out the replacement session without stale in-flight interference.
    token = "sd1.first.secret";
    let resolveFirst!: (v: { ok: true; data: { signed_out: boolean; revoked: boolean } }) => void;
    let resolveSecond!: (v: { ok: true; data: { signed_out: boolean; revoked: boolean } }) => void;
    let callIdx = 0;
    let secondSignedOut = 0;
    const coordSwap = createSignOutCoordinator({
      isAppMounted: () => true,
      getToken: () => token,
      getEpoch: () => epoch,
      getSync: () => sync,
      stopLive: () => {},
      invalidatePendingOps: () => {},
      logout: () => {
        callIdx += 1;
        return new Promise((resolve) => {
          if (callIdx === 1) resolveFirst = resolve;
          else resolveSecond = resolve;
        });
      },
      clearTokenForSignOut: () => false,
      onSignedOut: () => {
        secondSignedOut += 1;
      },
    });
    const pOld = coordSwap.runSignOut({ revokeCurrent: false });
    // Replacement session logs in while pOld is still in flight.
    token = "spw_newer_session";
    epoch += 1;
    const pNew = coordSwap.runSignOut({ revokeCurrent: false });
    assert.equal(callIdx, 2, "newer session is not blocked by stale logout");

    resolveFirst({ ok: true, data: { signed_out: true, revoked: false } });
    assert.deepEqual(await pOld, { kind: "stale" });
    assert.equal(secondSignedOut, 0);

    epoch += 1;
    resolveSecond({ ok: true, data: { signed_out: true, revoked: false } });
    assert.deepEqual(await pNew, { kind: "stale" });
    assert.equal(secondSignedOut, 0, "clearTokenForSignOut returning false skips onSignedOut");

    // 6. Late 401 response from an aborted earlier probe must not clear newer probe's cached overview.
    setServeToken(null);
    reads.clear();
    let resolveLate401!: (res: Response) => void;
    let fetchAttempt = 0;
    globalThis.fetch = (async () => {
      fetchAttempt += 1;
      if (fetchAttempt === 1) {
        return new Promise<Response>((resolve) => {
          resolveLate401 = resolve;
        });
      }
      return new Response(JSON.stringify({ sessions: [] }), {
        status: 200,
        headers: { ETag: 'W/"retry-fresh"' },
      });
    }) as typeof fetch;

    const olderAc = new AbortController();
    const newerAc = new AbortController();
    const olderProbe = probeAuth(olderAc.signal);
    olderAc.abort();
    const newerProbe = await probeAuth(newerAc.signal);
    assert.equal(newerProbe.kind, "authenticated");
    assert.equal(reads.etagOf("/api/overview"), 'W/"retry-fresh"');

    // Late 401 resolves even though fetch ignored AbortSignal: aborted signal blocks reads.clear().
    resolveLate401(new Response(JSON.stringify({ error: "unauthorized" }), { status: 401 }));
    await olderProbe;
    assert.equal(reads.etagOf("/api/overview"), 'W/"retry-fresh"');

    // 7. Pending plain sign-out upgrades cleanly when "Sign out & revoke" arrives
    // before the server clears the cookie, and resolves both callers as revoked.
    let upToken: string | null = "sd1.curr_revoke.secret";
    let upEpoch = 40;
    const upSync = 9;
    const upSignedOutDetails: Array<{ problem: string | null }> = [];
    const logoutCallsSpec: Array<{ revoke_current?: boolean; signal?: AbortSignal }> = [];
    const resolveCalls: Array<(v: { ok: true; data: { signed_out: boolean; revoked: boolean } }) => void> = [];
    const coordUpgrade = createSignOutCoordinator({
      isAppMounted: () => true,
      getToken: () => upToken,
      getEpoch: () => upEpoch,
      getSync: () => upSync,
      stopLive: () => {},
      invalidatePendingOps: () => {},
      logout: (body, signal) => {
        logoutCallsSpec.push({ revoke_current: body.revoke_current, signal });
        return new Promise((resolve) => {
          resolveCalls.push(resolve);
        });
      },
      clearTokenForSignOut: () => {
        upToken = null;
        upEpoch += 1;
        return true;
      },
      onSignedOut: (detail) => {
        upSignedOutDetails.push(detail);
      },
    });

    const pPlain = coordUpgrade.runSignOut({ revokeCurrent: false });
    assert.equal(logoutCallsSpec.length, 1);
    assert.equal(logoutCallsSpec[0].revoke_current, false);
    assert.equal(logoutCallsSpec[0].signal?.aborted, false);

    // Clicking "Sign out & revoke" while plain sign-out is held pending aborts the plain one
    // and issues the revoke_current: true request immediately.
    const pRevoke = coordUpgrade.runSignOut({ revokeCurrent: true });
    assert.equal(logoutCallsSpec[0].signal?.aborted, true);
    assert.equal(logoutCallsSpec.length, 2);
    assert.equal(logoutCallsSpec[1].revoke_current, true);
    assert.equal(logoutCallsSpec[1].signal?.aborted, false);

    // An equal-or-weaker plain sign-out while revoke is in flight shares the revoke promise.
    const pExtraPlain = coordUpgrade.runSignOut({ revokeCurrent: false });
    assert.equal(logoutCallsSpec.length, 2);
    assert.equal(pExtraPlain, pRevoke);

    // Even if the superseded plain response resolves before the revoke response, local sign-out waits.
    resolveCalls[0]({ ok: true, data: { signed_out: true, revoked: false } });
    await Promise.resolve();
    assert.equal(upToken, "sd1.curr_revoke.secret");
    assert.equal(upSignedOutDetails.length, 0);

    upEpoch += 1;
    resolveCalls[1]({ ok: true, data: { signed_out: true, revoked: true } });
    const [resPlain, resRevoke, resExtra] = await Promise.all([pPlain, pRevoke, pExtraPlain]);
    assert.deepEqual(resPlain, { kind: "signed_out", revoked: true });
    assert.deepEqual(resRevoke, { kind: "signed_out", revoked: true });
    assert.deepEqual(resExtra, { kind: "signed_out", revoked: true });
    assert.equal(upToken, null);
    assert.deepEqual(upSignedOutDetails, [{ problem: null }]);

    // 8. Real logoutCurrentDevice + mocked response.text() delay + concurrent poll 401:
    // if plain logout headers cleared cookie before abort and a concurrent 401 drops to gate
    // before upgrade text() resolves revoked:false, coordinator preserves the warning over problem:null.
    setServeToken(null);
    let cookieActive = true;
    let plainTextStarted = false;
    let upgradeTextStarted = false;
    let gateProblem: string | null | undefined = undefined;
    const realLogoutBodies: Array<boolean | undefined> = [];
    let resolvePlainBody!: () => void;
    const plainBodyGate = new Promise<void>((resolve) => {
      resolvePlainBody = resolve;
    });
    let resolveUpgradeBody!: () => void;
    const upgradeBodyGate = new Promise<void>((resolve) => {
      resolveUpgradeBody = resolve;
    });
    globalThis.fetch = (async (_input: RequestInfo | URL, init?: RequestInit) => {
      const parsed = JSON.parse(String(init?.body ?? "{}")) as { revoke_current?: boolean };
      realLogoutBodies.push(parsed.revoke_current);
      if (!parsed.revoke_current) {
        // Headers arrive and clear the browser cookie immediately while text() read stays pending.
        cookieActive = false;
        return {
          ok: true,
          status: 200,
          headers: new Headers({ "Content-Type": "application/json" }),
          async text() {
            plainTextStarted = true;
            await plainBodyGate;
            return JSON.stringify({ signed_out: true, revoked: false });
          },
        } as unknown as Response;
      }
      const hadCookie = cookieActive;
      cookieActive = false;
      return {
        ok: true,
        status: 200,
        headers: new Headers({ "Content-Type": "application/json" }),
        async text() {
          upgradeTextStarted = true;
          await upgradeBodyGate;
          return JSON.stringify({ signed_out: true, revoked: hadCookie });
        },
      } as unknown as Response;
    }) as typeof fetch;

    const pendingTransitions: boolean[] = [];
    const realSignedOutDetails: Array<{ problem: string | null }> = [];
    const unsubGate401 = subscribeAuthSync((ev) => {
      if (ev.kind === "unauthorized") {
        gateProblem = null;
      }
    });
    try {
      const realCoord = createSignOutCoordinator({
        isAppMounted: () => true,
        getToken: getServeToken,
        getEpoch: getAuthEpoch,
        getSync: getAuthCredentialSyncEpoch,
        getAuthSync: getAuthSyncEpoch,
        stopLive: () => live.stop(),
        invalidatePendingOps: () => {},
        logout: (body, signal) => logoutCurrentDevice(body, signal),
        clearTokenForSignOut: clearServeTokenForSignOut,
        onSignedOut: (detail) => {
          gateProblem = detail.problem;
          realSignedOutDetails.push(detail);
        },
        onPendingChange: (pending) => pendingTransitions.push(pending),
      });

      const pCookiePlain = realCoord.runSignOut({ revokeCurrent: false });
      await new Promise((r) => setImmediate(r));
      assert.equal(plainTextStarted, true, "plain logout must actually block inside response.text()");

      const pCookieRevoke = realCoord.runSignOut({ revokeCurrent: true });
      await new Promise((r) => setImmediate(r));
      assert.equal(upgradeTextStarted, true, "upgrade logout must actually block inside response.text()");

      // Concurrent dashboard poll 401 opens TokenGate with problem: null while text() is pending.
      reportUnauthorizedStatus(401);
      assert.equal(gateProblem, null);

      resolvePlainBody();
      resolveUpgradeBody();
      const [plainOutcome, revokeOutcome] = await Promise.all([pCookiePlain, pCookieRevoke]);
      assert.deepEqual(realLogoutBodies, [false, true]);
      assert.equal(plainOutcome.kind, "revoke_failed");
      assert.equal(revokeOutcome.kind, "revoke_failed");
      if (revokeOutcome.kind === "revoke_failed") {
        assert.equal(revokeOutcome.signedOut, true);
        assert.ok(revokeOutcome.message.length > 0);
        assert.equal(gateProblem, revokeOutcome.message);
        assert.deepEqual(realSignedOutDetails, [{ problem: revokeOutcome.message }]);
      }
      assert.deepEqual(pendingTransitions, [true, false]);

      // 8b. Direct revokeCurrent: true with concurrent poll 401 before text() returns revoked:false.
      let directTextStarted = false;
      let resolveDirectBody!: () => void;
      const directBodyGate = new Promise<void>((resolve) => {
        resolveDirectBody = resolve;
      });
      globalThis.fetch = (async () =>
        ({
          ok: true,
          status: 200,
          headers: new Headers({ "Content-Type": "application/json" }),
          async text() {
            directTextStarted = true;
            await directBodyGate;
            return JSON.stringify({ signed_out: true, revoked: false });
          },
        }) as unknown as Response) as typeof fetch;

      gateProblem = undefined;
      realSignedOutDetails.length = 0;
      const pDirect401 = realCoord.runSignOut({ revokeCurrent: true });
      await new Promise((r) => setImmediate(r));
      assert.equal(directTextStarted, true);
      reportUnauthorizedStatus(401);
      assert.equal(gateProblem, null);
      resolveDirectBody();
      const direct401Outcome = await pDirect401;
      assert.equal(direct401Outcome.kind, "revoke_failed");
      if (direct401Outcome.kind === "revoke_failed") {
        assert.equal(direct401Outcome.signedOut, true);
        assert.equal(gateProblem, direct401Outcome.message);
        assert.deepEqual(realSignedOutDetails, [{ problem: direct401Outcome.message }]);
      }

      // 8c. Concurrent 401 followed by a replacement credential before text() resolves must yield stale
      // and never overwrite the replacement session.
      let replacedTextStarted = false;
      let resolveReplacedBody!: () => void;
      const replacedBodyGate = new Promise<void>((resolve) => {
        resolveReplacedBody = resolve;
      });
      globalThis.fetch = (async () =>
        ({
          ok: true,
          status: 200,
          headers: new Headers({ "Content-Type": "application/json" }),
          async text() {
            replacedTextStarted = true;
            await replacedBodyGate;
            return JSON.stringify({ signed_out: true, revoked: false });
          },
        }) as unknown as Response) as typeof fetch;

      realSignedOutDetails.length = 0;
      const pReplacedRace = realCoord.runSignOut({ revokeCurrent: true });
      await new Promise((r) => setImmediate(r));
      assert.equal(replacedTextStarted, true);
      reportUnauthorizedStatus(401);
      setServeToken("spw_replaced_after_401");
      resolveReplacedBody();
      assert.deepEqual(await pReplacedRace, { kind: "stale" });
      assert.equal(getServeToken(), "spw_replaced_after_401");
      assert.deepEqual(realSignedOutDetails, []);

      // 8d. Exact R14 race: pending logout resolves after a new device sign-in sets its cookie
      // while GET /api/auth/session is still confirming it. Older logout must yield as stale.
      setServeToken(null);
      let logoutTextStarted = false;
      let newCookieSet = false;
      let sessionConfirmStarted = false;
      let resolveOldLogoutText!: () => void;
      const oldLogoutTextGate = new Promise<void>((resolve) => {
        resolveOldLogoutText = resolve;
      });
      let resolveSessionConfirm!: () => void;
      const sessionConfirmGate = new Promise<void>((resolve) => {
        resolveSessionConfirm = resolve;
      });
      const newBoundDevice = {
        id: "dev_new",
        label: "New Mac",
        role: "operator" as const,
        user_agent: null,
        created_at_ms: 1_700_000_000_000,
        last_seen_at_ms: 1_700_000_000_000,
        revoked_at_ms: null,
      };
      globalThis.fetch = (async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url === "/api/auth/logout") {
          return {
            ok: true,
            status: 200,
            headers: new Headers({ "Content-Type": "application/json" }),
            async text() {
              logoutTextStarted = true;
              await oldLogoutTextGate;
              return JSON.stringify({ signed_out: true, revoked: false });
            },
          } as unknown as Response;
        }
        if (url === "/api/auth/device/bind") {
          newCookieSet = true;
          return new Response(
            JSON.stringify({ device: newBoundDevice, reused: true, cookie_bound: true }),
            { status: 200 },
          );
        }
        if (url === "/api/auth/session") {
          return {
            ok: true,
            status: 200,
            headers: new Headers({ "Content-Type": "application/json" }),
            async text() {
              sessionConfirmStarted = true;
              await sessionConfirmGate;
              return JSON.stringify({
                authenticated: true,
                principal: "device_operator",
                role: "operator",
                can_mutate: true,
                persistent: true,
                expires_at_ms: null,
                cookie_bound: true,
                device: { id: "dev_new", label: "New Mac", role: "operator" },
              });
            },
          } as unknown as Response;
        }
        return new Response(JSON.stringify({ error: "not found" }), { status: 404 });
      }) as typeof fetch;

      realSignedOutDetails.length = 0;
      const epochBeforeBindRace = getAuthEpoch();
      const pStaleLogout = realCoord.runSignOut({ revokeCurrent: true });
      await new Promise((r) => setImmediate(r));
      assert.equal(logoutTextStarted, true);
      reportUnauthorizedStatus(401);

      const pNewBind = bindDeviceCookieWithToken("sd1.new_dev.secret", { label: "New Mac" });
      await new Promise((r) => setImmediate(r));
      assert.equal(newCookieSet, true);
      assert.equal(sessionConfirmStarted, true);

      // Older logout text() resolves while /api/auth/session is still pending confirmation.
      resolveOldLogoutText();
      assert.deepEqual(await pStaleLogout, { kind: "stale" });
      assert.equal(getAuthEpoch(), epochBeforeBindRace);
      assert.deepEqual(realSignedOutDetails, []);

      resolveSessionConfirm();
      const newBindOutcome = await pNewBind;
      assert.equal(newBindOutcome.kind, "bound");
      assert.equal(getAuthEpoch(), epochBeforeBindRace + 1);

      // 8e. Pending logout yields while verifyAndApplyToken is verifying a replacement bearer.
      let verifyLogoutTextStarted = false;
      let verifyOverviewStarted = false;
      let resolveVerifyLogoutText!: () => void;
      const verifyLogoutTextGate = new Promise<void>((resolve) => {
        resolveVerifyLogoutText = resolve;
      });
      let resolveVerifyOverview!: () => void;
      const verifyOverviewGate = new Promise<void>((resolve) => {
        resolveVerifyOverview = resolve;
      });
      globalThis.fetch = (async (input: RequestInfo | URL) => {
        const url = String(input);
        if (url === "/api/auth/logout") {
          return {
            ok: true,
            status: 200,
            headers: new Headers({ "Content-Type": "application/json" }),
            async text() {
              verifyLogoutTextStarted = true;
              await verifyLogoutTextGate;
              return JSON.stringify({ signed_out: true, revoked: false });
            },
          } as unknown as Response;
        }
        if (url === "/api/overview") {
          return {
            ok: true,
            status: 200,
            headers: new Headers({ "Content-Type": "application/json" }),
            async json() {
              verifyOverviewStarted = true;
              await verifyOverviewGate;
              return { sessions: [] };
            },
            async arrayBuffer() {
              return new ArrayBuffer(0);
            },
          } as unknown as Response;
        }
        return new Response(JSON.stringify({ error: "not found" }), { status: 404 });
      }) as typeof fetch;

      realSignedOutDetails.length = 0;
      const pStaleVerifyLogout = realCoord.runSignOut({ revokeCurrent: true });
      await new Promise((r) => setImmediate(r));
      assert.equal(verifyLogoutTextStarted, true);
      reportUnauthorizedStatus(401);

      const pReplacementVerify = verifyAndApplyToken("spw_new_replacement");
      await new Promise((r) => setImmediate(r));
      assert.equal(verifyOverviewStarted, true);

      resolveVerifyLogoutText();
      assert.deepEqual(await pStaleVerifyLogout, { kind: "stale" });
      assert.deepEqual(realSignedOutDetails, []);

      resolveVerifyOverview();
      assert.deepEqual(await pReplacementVerify, { kind: "applied" });
      assert.equal(getServeToken(), "spw_new_replacement");
    } finally {
      unsubGate401();
    }

    // 9. Direct revokeCurrent: true failure (HTTP 500) keeps session, SSE, and bearer intact.
    setServeToken("sd1.keep_on_500.secret");
    let stopLiveOn500 = 0;
    let signedOutOn500 = 0;
    globalThis.fetch = (async () =>
      new Response(JSON.stringify({ error: "db down" }), { status: 500 })) as typeof fetch;
    const coord500 = createSignOutCoordinator({
      isAppMounted: () => true,
      getToken: getServeToken,
      getEpoch: getAuthEpoch,
      getSync: getAuthCredentialSyncEpoch,
      getAuthSync: getAuthSyncEpoch,
      stopLive: () => {
        stopLiveOn500 += 1;
      },
      invalidatePendingOps: () => {},
      logout: (body, signal) => logoutCurrentDevice(body, signal),
      clearTokenForSignOut: clearServeTokenForSignOut,
      onSignedOut: () => {
        signedOutOn500 += 1;
      },
    });
    const res500 = await coord500.runSignOut({ revokeCurrent: true });
    assert.equal(res500.kind, "revoke_failed");
    if (res500.kind === "revoke_failed") {
      assert.equal(res500.signedOut, false);
      assert.match(res500.message, /db down/);
    }
    assert.equal(stopLiveOn500, 0);
    assert.equal(signedOutOn500, 0);
    assert.equal(getServeToken(), "sd1.keep_on_500.secret");
  } finally {
    setServeToken(null);
    reads.clear();
    globalThis.fetch = prevFetch;
    if (prevStorageDesc) {
      Object.defineProperty(globalThis, "localStorage", prevStorageDesc);
    } else {
      delete (globalThis as { localStorage?: unknown }).localStorage;
    }
  }
});

test("superseded signed_out epoch and unauthorized sync stop before reaching later subscribers or suspending appStore", async () => {
  const prevStorageDesc = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const store = new Map<string, string>();
  const mockLocalStorage = {
    get length() {
      return store.size;
    },
    clear: () => store.clear(),
    getItem: (k: string) => store.get(k) ?? null,
    key: (i: number) => [...store.keys()][i] ?? null,
    removeItem: (k: string) => void store.delete(k),
    setItem: (k: string, v: string) => void store.set(k, v),
  };

  let unsubEarlyEpoch: (() => void) | null = null;
  let unsubLateEpoch: (() => void) | null = null;
  let unsubEarlySync: (() => void) | null = null;
  let unsubLateSync: (() => void) | null = null;

  try {
    Object.defineProperty(globalThis, "localStorage", {
      configurable: true,
      writable: true,
      value: mockLocalStorage,
    });

    // Register earlier epoch listener BEFORE appStore loads so it precedes appStore in authEpochListeners.
    let replaceOnSignedOut = false;
    unsubEarlyEpoch = subscribeAuthEpoch((_epoch, reason) => {
      if (replaceOnSignedOut && reason === "signed_out") {
        replaceOnSignedOut = false;
        setServeToken("spw_replacement_keeps_store_live");
        reads.seed("/api/overview", 'W/"replacement-live"', { sessions: [] });
      }
    });

    const { appStore } = await import("../src/appStore.ts");
    const trailingEpochEvents: string[] = [];
    unsubLateEpoch = subscribeAuthEpoch((_epoch, reason) => {
      trailingEpochEvents.push(reason);
    });

    setServeToken("sd1.superseded.secret");
    appStore.resetData({ revalidate: true });
    assert.equal(appStore.isSuspended, false);
    trailingEpochEvents.length = 0;

    replaceOnSignedOut = true;
    const completed = clearServeTokenForSignOut();
    assert.equal(completed, false);
    assert.equal(getServeToken(), "spw_replacement_keeps_store_live");
    assert.equal(reads.etagOf("/api/overview"), 'W/"replacement-live"');
    assert.equal(
      appStore.isSuspended,
      false,
      "superseded signed_out epoch must never reach appStore after replacement activates",
    );
    assert.deepEqual(trailingEpochEvents, ["updated"]);

    // emitAuthSync stops delivering superseded "unauthorized" events once a listener updates token/epoch.
    let replaceOnUnauthorized = false;
    const lateSyncEvents: string[] = [];
    unsubEarlySync = subscribeAuthSync((ev) => {
      if (replaceOnUnauthorized && ev.kind === "unauthorized") {
        replaceOnUnauthorized = false;
        setServeToken("spw_after_401_swap");
      }
    });
    unsubLateSync = subscribeAuthSync((ev) => {
      lateSyncEvents.push(ev.kind);
    });

    replaceOnUnauthorized = true;
    const epochBefore401 = getAuthEpoch();
    const syncBefore401 = getAuthSyncEpoch();
    reportUnauthorizedStatus(401);
    const shouldMarkSseOffline =
      getAuthEpoch() === epochBefore401 &&
      getAuthSyncEpoch() === syncBefore401 + 1;
    assert.equal(shouldMarkSseOffline, false);
    assert.equal(getServeToken(), "spw_after_401_swap");
    assert.deepEqual(lateSyncEvents, []);
  } finally {
    unsubEarlyEpoch?.();
    unsubLateEpoch?.();
    unsubEarlySync?.();
    unsubLateSync?.();
    setServeToken(null);
    reads.clear();
    if (prevStorageDesc) {
      Object.defineProperty(globalThis, "localStorage", prevStorageDesc);
    } else {
      delete (globalThis as { localStorage?: unknown }).localStorage;
    }
  }
});
