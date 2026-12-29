import assert from "node:assert/strict";
import { test } from "node:test";

import {
  cacheControlFor, FRESH, formatBytes, markFresh, markRevalidate, isCut, pageHidden,
  readCacheModeOf, SHARED_FOR, utf8Bytes, Validated, type FetchLike, type ReadCacheMode,
} from "../src/validated.ts";

interface Seen {
  url: string;
  headers: Record<string, string>;
  cache: RequestCache | undefined;
}

function server(answers: Array<{ status?: number; body: unknown; etag?: string }>) {
  const seen: Seen[] = [];
  let index = 0;
  const fetcher: FetchLike = async (url, init) => {
    const headers = (init.headers ?? {}) as Record<string, string>;
    seen.push({ url, headers, cache: init.cache });
    const answer = answers[Math.min(index++, answers.length - 1)];
    const status = answer.status ?? 200;
    if (answer.etag && headers["If-None-Match"] === answer.etag && status === 200) {
      return new Response(null, { status: 304, headers: { ETag: answer.etag } });
    }
    return new Response(JSON.stringify(answer.body), {
      status,
      headers: answer.etag ? { ETag: answer.etag } : {},
    });
  };
  return { seen, fetcher };
}

const options = (fail = (status: number, detail: string) => new Error(`${status} ${detail}`)) => ({
  signal: new AbortController().signal,
  headers: { Authorization: "Bearer t" },
  fail,
});

const strictNormalize = (raw: unknown): number => {
  if (!raw || typeof raw !== "object" || typeof (raw as { n?: unknown }).n !== "number") {
    throw new Error("bad shape");
  }
  return (raw as { n: number }).n;
};

const jsonRes = (body: unknown, status = 200, etag?: string) =>
  new Response(JSON.stringify(body), { status, headers: etag ? { ETag: etag } : {} });

test("a read sends the tag it holds and a 304 gives the very same object", async () => {
  const { seen, fetcher } = server([
    { body: { n: 1 }, etag: 'W/"a"' },
    { body: { n: 1 }, etag: 'W/"a"' },
    { body: { n: 2 }, etag: 'W/"b"' },
  ]);
  const reads = new Validated(fetcher);
  let normalized = 0;
  const normalize = (raw: unknown) => {
    normalized += 1;
    return { ...(raw as { n: number }) };
  };
  const first = await reads.read("/api/fleet", normalize, options());
  assert.equal(await reads.read("/api/fleet", normalize, options()), first);
  assert.equal(normalized, 1);
  assert.deepEqual(await reads.read("/api/fleet", normalize, options()), { n: 2 });
  assert.equal(seen[0].headers["If-None-Match"], undefined);
  assert.equal(seen[1].headers["If-None-Match"], 'W/"a"');
  for (const r of seen) {
    assert.equal(r.headers.Authorization, "Bearer t");
    assert.equal(r.headers["Cache-Control"], SHARED_FOR);
    assert.equal(r.cache, "no-store");
  }
});

test("each URL keeps its own answer, and an untagged answer is not kept", async () => {
  const { seen, fetcher } = server([
    { body: { n: 1 }, etag: 'W/"x"' },
    { body: { n: 2 } },
    { body: { n: 2 } },
  ]);
  const reads = new Validated(fetcher);
  await reads.read("/api/a", (r) => r, options());
  await reads.read("/api/b", (r) => r, options());
  await reads.read("/api/b", (r) => r, options());
  assert.equal(seen[1].headers["If-None-Match"], undefined);
  assert.equal(seen[2].headers["If-None-Match"], undefined);
  assert.equal(reads.size, 1);
});

test("a second reader of one URL gets the answer in its own reading", async () => {
  const reads = new Validated(server([{ body: { n: 3 }, etag: 'W/"c"' }]).fetcher);
  await reads.read("/api/objectives", (r) => (r as { n: number }).n, options());
  assert.equal(await reads.read("/api/objectives", (r) => `n=${(r as { n: number }).n}`, options()), "n=3");
});

test("a failed read throws with the server's reason and forgets nothing it held", async () => {
  const { seen, fetcher } = server([
    { body: { n: 1 }, etag: 'W/"a"' },
    { status: 500, body: { error: "the store is down" } },
    { body: { n: 1 }, etag: 'W/"a"' },
  ]);
  const reads = new Validated(fetcher);
  await reads.read("/api/x", (r) => r, options());
  await assert.rejects(reads.read("/api/x", (r) => r, options()), /500 the store is down/);
  await reads.read("/api/x", (r) => r, options());
  assert.equal(seen[2].headers["If-None-Match"], 'W/"a"');
});

test("lengths and cuts are counted in UTF-8 bytes, as the server counts them", () => {
  for (const [s, n] of [["abc", 3], ["é", 2], ["令", 3]] as const) assert.equal(utf8Bytes(s), n);
  for (const [s, len, exp] of [
    ["ab", 2, false], ["ab", 3, true], ["é", 2, false], [null, 0, false], [null, 5, true], ["x", null, false],
  ] as const) {
    assert.equal(isCut(s, len), exp);
  }
  for (const [n, exp] of [[812, "812 B"], [4200, "4.2 KB"], [48_000, "48 KB"], [1_300_000, "1.3 MB"]] as const) {
    assert.equal(formatBytes(n), exp);
  }
});

test("a hidden page is one whose visibility says hidden", () => {
  assert.equal(pageHidden({ visibilityState: "hidden" }), true);
  assert.equal(pageHidden({ visibilityState: "visible" }), false);
  assert.equal(pageHidden(undefined), false);
});

test("manual fresh reads send no-cache while SSE revalidate and periodic reads send max-age=1", async () => {
  const { seen, fetcher } = server([
    { body: { n: 1 }, etag: 'W/"1"' },
    { body: { n: 2 }, etag: 'W/"2"' },
    { body: { n: 3 }, etag: 'W/"3"' },
  ]);
  const reads = new Validated(fetcher);
  await reads.read("/api/fleet", (r) => r, options());

  // Revalidate bypasses a local boot-warm fresh window while still sending max-age=1 for server coalescing.
  reads.markFreshFor("/api/fleet", 5_000);
  const revalidateSignal = markRevalidate(new AbortController().signal);
  const revalidated = await reads.read("/api/fleet", (r) => r, { ...options(), signal: revalidateSignal });
  assert.deepEqual(revalidated, { n: 2 });

  // Manual force-refresh bypasses both local warm window and server cache via no-cache.
  reads.markFreshFor("/api/fleet", 5_000);
  const freshSignal = markFresh(new AbortController().signal);
  markRevalidate(freshSignal); // must not downgrade fresh
  const forced = await reads.read("/api/fleet", (r) => r, { ...options(), signal: freshSignal });
  assert.deepEqual(forced, { n: 3 });

  assert.deepEqual(seen.map((r) => r.headers["Cache-Control"]), [SHARED_FOR, SHARED_FOR, FRESH]);
  assert.equal(FRESH, "no-cache");
  assert.equal(SHARED_FOR, "max-age=1");
  const modes: ReadCacheMode[] = [
    readCacheModeOf(undefined),
    readCacheModeOf(new AbortController().signal),
    readCacheModeOf(revalidateSignal),
    readCacheModeOf(freshSignal),
  ];
  assert.deepEqual(modes, ["shared", "shared", "revalidate", "fresh"]);
  assert.equal(cacheControlFor(undefined), SHARED_FOR);
  assert.equal(cacheControlFor(new AbortController().signal), SHARED_FOR);
  assert.equal(cacheControlFor(revalidateSignal), SHARED_FOR);
  assert.equal(cacheControlFor(freshSignal), FRESH);
});

test("clear forgets kept ETags so the next read omits If-None-Match", async () => {
  const { seen, fetcher } = server([{ body: { n: 1 }, etag: 'W/"a"' }, { body: { n: 1 }, etag: 'W/"a"' }]);
  const reads = new Validated(fetcher);
  await reads.read("/api/overview", (r) => r, options());
  assert.equal(reads.size, 1);
  reads.clear();
  assert.equal(reads.size, 0);
  await reads.read("/api/overview", (r) => r, options());
  assert.equal(seen[1].headers["If-None-Match"], undefined);
});

test("clear bumps epoch and prevents late in-flight responses from repopulating kept cache", async () => {
  let resolveSlow!: (res: Response) => void;
  let call = 0;
  const seenHeaders: Array<Record<string, string>> = [];
  const reads = new Validated(async (_url, init) => {
    seenHeaders.push((init.headers ?? {}) as Record<string, string>);
    if (++call === 1) return await new Promise<Response>((r) => { resolveSlow = r; });
    return jsonRes({ n: 2 }, 200, 'W/"fresh-2"');
  });

  const epochBefore = reads.epoch;
  const pendingSlow = reads.read("/api/fleet", (r) => r, options());
  reads.clear();
  assert.ok(reads.epoch > epochBefore);
  resolveSlow(jsonRes({ n: 1 }, 200, 'W/"stale-1"'));
  await assert.rejects(pendingSlow, { name: "AbortError" });
  assert.equal(reads.size, 0);
  await reads.read("/api/fleet", (r) => r, options());
  assert.equal(seenHeaders[1]["If-None-Match"], undefined);
});

test("stale in-flight 401 after clear() or isCurrent() transition aborts without invoking fail", async () => {
  const resolvers: Array<(res: Response) => void> = [];
  const reads = new Validated(() => new Promise<Response>((r) => { resolvers.push(r); }));

  let clearFails = 0;
  const p1 = reads.read("/api/overview", (r) => r, options(() => { clearFails++; return new Error("nope"); }));
  reads.clear();
  resolvers[0](jsonRes({ error: "expired" }, 401));
  await assert.rejects(p1, { name: "AbortError" });
  assert.equal(clearFails, 0);

  let current = true;
  let epochFails = 0;
  const p2 = reads.read("/api/overview", (r) => r, {
    ...options(() => { epochFails++; return new Error("nope"); }),
    isCurrent: () => current,
  });
  current = false;
  resolvers[1](jsonRes({ error: "expired" }, 401));
  await assert.rejects(p2, { name: "AbortError" });
  assert.equal(epochFails, 0);
});

test("seed, peek, fresh window, and persist/clear hooks preserve object identity and epoch safety", async () => {
  const persisted: Array<{ url: string; etag: string }> = [];
  let clears = 0;
  const { seen, fetcher } = server([
    { body: { n: 10 }, etag: 'W/"ten"' },
    { body: { n: 20 }, etag: 'W/"twenty"' },
  ]);
  const reads = new Validated(fetcher, {
    onPersist: (url, etag) => persisted.push({ url, etag }),
    onClear: () => { clears += 1; },
  });
  let normalizedCalls = 0;
  const normalize = (raw: unknown) => {
    normalizedCalls += 1;
    return { val: (raw as { n: number }).n };
  };

  reads.seed("/api/fleet", 'W/"ten"', { n: 10 });
  assert.equal(reads.etagOf("/api/fleet"), 'W/"ten"');
  const peeked1 = reads.peek("/api/fleet", normalize);
  assert.deepEqual(peeked1, { val: 10 });
  assert.equal(reads.peek("/api/fleet", normalize), peeked1);
  assert.equal(normalizedCalls, 1);

  assert.equal(await reads.read("/api/fleet", normalize, options()), peeked1);
  assert.equal(seen[0].headers["If-None-Match"], 'W/"ten"');

  reads.seed("/api/overview", 'W/"seed"', { n: 42 }, 5_000);
  assert.deepEqual(await reads.read("/api/overview", normalize, options()), { val: 42 });
  assert.equal(seen.length, 1);
  assert.equal(persisted.length, 0);

  const revalidated = await reads.read("/api/overview", normalize, options());
  assert.deepEqual(revalidated, { val: 20 });
  assert.equal(seen[1].headers["If-None-Match"], 'W/"seed"');
  assert.deepEqual(persisted, [{ url: "/api/overview", etag: 'W/"twenty"' }]);

  reads.markFreshFor("/api/overview", 5_000);
  assert.equal(await reads.read("/api/overview", normalize, options()), revalidated);
  assert.equal(seen.length, 2);

  reads.clear();
  assert.equal(clears, 1);
  assert.equal(reads.etagOf("/api/overview"), null);
  assert.equal(reads.peek("/api/overview", normalize), null);
});

test("malformed seeded snapshot fails closed in peek and evicts stale ETag on read and 304", async () => {
  const evicted: string[] = [];
  const { seen, fetcher } = server([
    { body: { n: 41 }, etag: 'W/"bad"' },
    { body: { n: 42 }, etag: 'W/"good"' },
  ]);
  const reads = new Validated(fetcher, { onEvict: (u) => evicted.push(u) });
  const url = "/api/hardware?window=24h";

  reads.seed(url, 'W/"bad"', { corrupt: true }, 5_000);
  assert.equal(reads.peek(url, strictNormalize), null);
  assert.equal(reads.etagOf(url), null);
  assert.deepEqual(evicted, [url]);

  reads.seed(url, 'W/"bad"', { corrupt: true }, 0);
  assert.equal(await reads.read(url, strictNormalize, options()), 42);
  assert.equal(seen.length, 2);
  assert.equal(seen[0].headers["If-None-Match"], 'W/"bad"');
  assert.equal(seen[1].headers["If-None-Match"], undefined);
  assert.equal(reads.etagOf(url), 'W/"good"');
});

async function runLate304Race(thirdResponse: () => Response, expectReadA: (p: Promise<number>) => Promise<void>) {
  const url = "/api/hardware?window=24h";
  const evicted: string[] = [];
  const seenIfNoneMatch: Array<string | undefined> = [];
  let releaseSlow304!: (res: Response) => void;
  let call = 0;
  const reads = new Validated(
    async (_url, init) => {
      seenIfNoneMatch.push(((init.headers ?? {}) as Record<string, string>)["If-None-Match"]);
      call += 1;
      if (call === 1) return await new Promise<Response>((r) => { releaseSlow304 = r; });
      if (call === 2) return jsonRes({ n: 99 }, 200, 'W/"good"');
      if (call === 3) return thirdResponse();
      return new Response(null, { status: 304, headers: { ETag: 'W/"good"' } });
    },
    { onEvict: (u) => evicted.push(u) },
  );

  reads.seed(url, 'W/"corrupt"', { corrupt: true }, 0);
  const readA = reads.read(url, strictNormalize, options());
  await new Promise((r) => setImmediate(r));
  assert.equal(await reads.read(url, strictNormalize, options()), 99);
  assert.equal(reads.etagOf(url), 'W/"good"');

  releaseSlow304(new Response(null, { status: 304, headers: { ETag: 'W/"corrupt"' } }));
  await expectReadA(readA);

  assert.deepEqual(evicted, []);
  assert.equal(reads.etagOf(url), 'W/"good"');
  assert.equal(reads.peek(url, strictNormalize), 99);
  assert.equal(await reads.read(url, strictNormalize, options()), 99);
  assert.equal(seenIfNoneMatch[3], 'W/"good"');
}

test("late 304 for an evicted corrupt entry never deletes a newer valid replacement", () =>
  runLate304Race(
    () => jsonRes({ error: "transient error" }, 500),
    (p) => assert.rejects(p, /500 transient error/),
  ));

test("late 304 whose retry returns 200 without ETag never deletes a newer valid replacement", () =>
  runLate304Race(
    () => jsonRes({ n: 100 }, 200),
    async (p) => assert.equal(await p, 100),
  ));

test("sequential untagged 200 evicts prior persisted snapshot via onEvict without spurious first-read evictions", async () => {
  const evicted: string[] = [];
  const { seen, fetcher } = server([
    { body: { n: 1 } },
    { body: { n: 10 }, etag: 'W/"old"' },
    { body: { n: 20 } },
    { body: { n: 30 } },
  ]);
  const reads = new Validated(fetcher, { onEvict: (u) => evicted.push(u) });
  const url = "/api/hardware?window=24h";

  assert.equal(await reads.read("/api/fresh", strictNormalize, options()), 1);
  assert.deepEqual(evicted, []);
  assert.equal(await reads.read(url, strictNormalize, options()), 10);
  assert.equal(reads.etagOf(url), 'W/"old"');
  assert.equal(await reads.read(url, strictNormalize, options()), 20);
  assert.deepEqual(evicted, [url]);
  assert.equal(reads.etagOf(url), null);
  assert.equal(reads.peek(url, strictNormalize), null);
  assert.equal(await reads.read(url, strictNormalize, options()), 30);
  assert.equal(seen[3].headers["If-None-Match"], undefined);
});
