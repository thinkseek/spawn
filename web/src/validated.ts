// Reads the server may answer "not modified": the page keeps what it last
// read at each URL with its tag (`ETag`) and sends the tag back on the next
// read (`If-None-Match`); a 304 gives the same value again, the very same
// object, so React has nothing to render. Every read also says it accepts
// an answer up to a second old (`Cache-Control: max-age=1`): the server
// then computes a board once per second for every open page instead of
// once per page (crates/spawn-cli/src/serve/answers.rs). The page polls
// every two seconds or more, so it never reads an answer older than its
// poll. Pure apart from `fetch`, so node's test runner checks it.

/** What a page polls with: the request headers of every read. */
export const SHARED_FOR = "max-age=1";

/** What a read the live stream asked for sends instead (issue #91 P1b): an
 * event was just written, so an answer computed for another page up to a
 * second ago may not hold it; `no-cache` has the server compute it now
 * (answers.rs `accepted_age`). */
export const FRESH = "no-cache";

/** The signals of reads that must be fresh ([`markFresh`]). */
const freshSignals = new WeakSet<AbortSignal>();

/** Every read made with `signal` asks for a fresh answer ([`FRESH`]): a
 * poll marks the signal of a read the live stream asked for, so each read
 * of that tick, awaited ones included, is fresh. */
export function markFresh(signal: AbortSignal): AbortSignal {
  freshSignals.add(signal);
  return signal;
}

/** The `Cache-Control` a read made with `signal` sends. */
export function cacheControlFor(signal: AbortSignal | undefined): string {
  return signal !== undefined && freshSignals.has(signal) ? FRESH : SHARED_FOR;
}

/** URLs kept at most; past it the oldest read goes. */
const KEPT_URLS = 128;

interface Kept {
  etag: string | null;
  raw: unknown;
  normalized: unknown;
  normalize: ((raw: unknown) => unknown) | null;
  freshUntilMs: number;
}

export interface ValidatedHooks {
  onPersist?: (url: string, etag: string, raw: unknown) => void;
  onEvict?: (url: string) => void;
  onClear?: () => void;
}

export type FetchLike = (url: string, init: RequestInit) => Promise<Response>;

export interface ReadOptions {
  signal: AbortSignal;
  /** Headers of every API read (the token). */
  headers: Record<string, string>;
  /** The error of a failed read, from its status and the server's reason. */
  fail: (status: number, detail: string) => Error;
  /** Optional caller epoch check; when false, the read aborts cleanly as stale. */
  isCurrent?: () => boolean;
}

function staleReadAbort(): DOMException {
  return new DOMException("The operation was aborted.", "AbortError");
}

/** The last answer read at each URL, with its tag. */
export class Validated {
  private readonly kept = new Map<string, Kept>();
  private readonly fetcher: FetchLike;
  private readonly hooks: ValidatedHooks | undefined;
  private generation = 0;

  constructor(
    fetcher: FetchLike = (url, init) => fetch(url, init),
    hooks?: ValidatedHooks,
  ) {
    this.fetcher = fetcher;
    this.hooks = hooks;
  }

  /** Monotonic invalidation generation bumped on every `clear()`. */
  get epoch(): number {
    return this.generation;
  }

  /** Seed an entry in memory (e.g. from sessionStorage or an auth probe)
   * without firing `onPersist`. */
  seed(url: string, etag: string | null, raw: unknown, freshMs = 0): void {
    const freshUntilMs = freshMs > 0 ? Date.now() + freshMs : 0;
    if (!etag && freshUntilMs === 0) return;
    this.touch(url, {
      etag,
      raw,
      normalized: undefined,
      normalize: null,
      freshUntilMs,
    });
  }

  /** Extend the one-shot fresh bypass window of an already held URL (for
   * example when `probeAuth` revalidated `/api/overview` with 304). */
  markFreshFor(url: string, freshMs: number): void {
    if (freshMs <= 0) return;
    const kept = this.kept.get(url);
    if (kept) {
      kept.freshUntilMs = Date.now() + freshMs;
    }
  }

  /** Last ETag held for `url`, if any. */
  etagOf(url: string): string | null {
    return this.kept.get(url)?.etag ?? null;
  }

  /** Return the normalized value already held for `url`, lazily normalizing and
   * memoizing it once so subsequent reads or 304s return the same object.
   * Malformed entries are evicted fail-closed so callers fall back cleanly. */
  peek<T>(url: string, normalize: (raw: unknown) => T): T | null {
    const kept = this.kept.get(url);
    if (!kept) return null;
    if (kept.normalize === normalize) return kept.normalized as T;
    try {
      const normalized = normalize(kept.raw);
      kept.normalized = normalized;
      kept.normalize = normalize;
      this.touch(url, kept);
      return normalized;
    } catch {
      this.kept.delete(url);
      this.hooks?.onEvict?.(url);
      return null;
    }
  }

  /** GET `url` and normalize it, or, answered 304, the value read last
   * time (the same object). A failure throws `fail`'s error, with the
   * server's `error` when it sent one. */
  async read<T>(url: string, normalize: (raw: unknown) => T, options: ReadOptions): Promise<T> {
    const readGeneration = this.generation;
    // PR #506 R2 P1-3: the caller's AbortSignal is part of currentness.
    // A poll whose consumer unmounted / whose epoch moved while the error
    // body (`response.json()`) was streaming must fail as AbortError at the
    // post-body guard instead of invoking `options.fail` — which for the
    // app's readApi path would emit the 401 unauthorized sync.
    const stillCurrent = () =>
      !options.signal.aborted &&
      this.generation === readGeneration &&
      (options.isCurrent?.() ?? true);
    if (!stillCurrent()) throw staleReadAbort();
    let kept = this.kept.get(url);
    if (
      kept &&
      kept.freshUntilMs > Date.now() &&
      cacheControlFor(options.signal) !== FRESH
    ) {
      kept.freshUntilMs = 0;
      try {
        const value =
          kept.normalize === normalize
            ? (kept.normalized as T)
            : (() => {
                const normalized = normalize(kept!.raw);
                kept!.normalized = normalized;
                kept!.normalize = normalize;
                return normalized;
              })();
        if (kept.etag) {
          this.touch(url, kept);
        } else {
          this.kept.delete(url);
        }
        return value;
      } catch {
        if (this.kept.get(url) === kept) {
          this.kept.delete(url);
          this.hooks?.onEvict?.(url);
        }
        kept = undefined;
      }
    }
    const headers: Record<string, string> = {
      ...options.headers,
      "Cache-Control": cacheControlFor(options.signal),
    };
    if (kept?.etag) headers["If-None-Match"] = kept.etag;
    let response = await this.fetcher(url, {
      signal: options.signal,
      cache: "no-store",
      headers,
    });
    if (!stillCurrent()) {
      void response.body?.cancel?.().catch(() => undefined);
      throw staleReadAbort();
    }
    if (response.status === 304 && kept) {
      // Read the (empty) body: left unread, the browser ends the request as
      // aborted, and its developer tools list every 304 as a failure.
      await response.arrayBuffer().catch(() => undefined);
      if (!stillCurrent()) throw staleReadAbort();
      const isStillKept = () => this.kept.get(url) === kept;
      kept.freshUntilMs = 0;
      // Read again by another caller with another reading of the same
      // answer: normalize it its own way.
      if (kept.normalize === normalize) {
        if (isStillKept()) this.touch(url, kept);
        return kept.normalized as T;
      }
      try {
        const normalized = normalize(kept.raw);
        kept.normalized = normalized;
        kept.normalize = normalize;
        if (isStillKept()) this.touch(url, kept);
        return normalized;
      } catch {
        if (isStillKept()) {
          this.kept.delete(url);
          this.hooks?.onEvict?.(url);
        }
        const retryHeaders: Record<string, string> = {
          ...options.headers,
          "Cache-Control": cacheControlFor(options.signal),
        };
        response = await this.fetcher(url, {
          signal: options.signal,
          cache: "no-store",
          headers: retryHeaders,
        });
        if (!stillCurrent()) {
          void response.body?.cancel?.().catch(() => undefined);
          throw staleReadAbort();
        }
      }
    }
    if (!response.ok) {
      let detail = "";
      try {
        const body: unknown = await response.json();
        const error =
          body !== null && typeof body === "object" ? (body as Record<string, unknown>).error : null;
        if (typeof error === "string") detail = error;
      } catch {
        // Not JSON: the status says enough.
      }
      if (!stillCurrent()) throw staleReadAbort();
      throw options.fail(response.status, detail);
    }
    const raw: unknown = await response.json();
    if (!stillCurrent()) throw staleReadAbort();
    const normalized = normalize(raw);
    const etag = response.headers.get("ETag");
    if (etag) {
      this.touch(url, { etag, raw, normalized, normalize, freshUntilMs: 0 });
      this.hooks?.onPersist?.(url, etag, raw);
    } else if (kept !== undefined && this.kept.get(url) === kept) {
      this.kept.delete(url);
      this.hooks?.onEvict?.(url);
    }
    return normalized;
  }

  /** How many URLs are kept (for tests). */
  get size(): number {
    return this.kept.size;
  }

  /** Forget every kept response and ETag (for example on sign-out or token change). */
  clear(): void {
    this.generation += 1;
    this.kept.clear();
    this.hooks?.onClear?.();
  }

  private touch(url: string, kept: Kept) {
    this.kept.delete(url);
    this.kept.set(url, kept);
    while (this.kept.size > KEPT_URLS) {
      const oldest = this.kept.keys().next().value;
      if (oldest === undefined) break;
      this.kept.delete(oldest);
    }
  }
}

/** Values read on demand, once per key (an objective's whole prompt when
 * it is pointed at): a second want of a key shares the first read, a
 * failed read is forgotten so the next want tries again, and past `limit`
 * keys the oldest goes. */
export class OnDemand<V> {
  private readonly values = new Map<string, Promise<V>>();
  private readonly limit: number;

  constructor(limit = KEPT_URLS) {
    this.limit = limit;
  }

  get(key: string, read: () => Promise<V>): Promise<V> {
    const kept = this.values.get(key);
    if (kept) return kept;
    const value = read();
    this.values.set(key, value);
    value.catch(() => {
      if (this.values.get(key) === value) this.values.delete(key);
    });
    while (this.values.size > this.limit) {
      const oldest = this.values.keys().next().value;
      if (oldest === undefined) break;
      this.values.delete(oldest);
    }
    return value;
  }

  /** How many keys are kept (for tests). */
  get size(): number {
    return this.values.size;
  }
}

/** Bytes of `text` in UTF-8, as the server counts a text's length. */
export function utf8Bytes(text: string): number {
  return new TextEncoder().encode(text).length;
}

/** Whether a text the server cut to its first lines (`excerpt`) is shorter
 * than the whole (`bytes`, its `<field>_bytes`). */
export function isCut(excerpt: string | null, bytes: number | null): boolean {
  if (bytes === null) return false;
  return utf8Bytes(excerpt ?? "") < bytes;
}

/** A length in bytes as a person reads it: `812 B`, `4.2 KB`, `1.3 MB`. */
export function formatBytes(bytes: number): string {
  if (bytes < 1000) return `${bytes} B`;
  if (bytes < 1_000_000) return `${(bytes / 1000).toFixed(bytes < 10_000 ? 1 : 0)} KB`;
  return `${(bytes / 1_000_000).toFixed(1)} MB`;
}

/** Whether the page is hidden (another tab, a locked phone): its polls
 * wait until it shows again. */
export function pageHidden(doc: { visibilityState?: string } | undefined): boolean {
  return doc?.visibilityState === "hidden";
}

/** When data was last known current: the server's own time for it, or
 * the moment a later answer said it had not changed, whichever is later. */
export function freshAt(serverMs: number, checkedAt: number | null | undefined): number {
  return Math.max(serverMs, checkedAt ?? 0);
}
