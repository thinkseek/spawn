// Conditional-GET (ETag / 304) and shared max-age=1 read cache (pure apart from fetch).

export const SHARED_FOR = "max-age=1";
export const FRESH = "no-cache";

export type ReadCacheMode = "shared" | "revalidate" | "fresh";

const signalCacheModes = new WeakMap<AbortSignal, Exclude<ReadCacheMode, "shared">>();

export function markFresh(signal: AbortSignal): AbortSignal {
  signalCacheModes.set(signal, "fresh");
  return signal;
}

export function markRevalidate(signal: AbortSignal): AbortSignal {
  if (signalCacheModes.get(signal) !== "fresh") signalCacheModes.set(signal, "revalidate");
  return signal;
}

export const readCacheModeOf = (signal: AbortSignal | undefined): ReadCacheMode =>
  signal === undefined ? "shared" : (signalCacheModes.get(signal) ?? "shared");

export const cacheControlFor = (signal: AbortSignal | undefined): string =>
  readCacheModeOf(signal) === "fresh" ? FRESH : SHARED_FOR;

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
  headers: Record<string, string>;
  fail: (status: number, detail: string) => Error;
  isCurrent?: () => boolean;
}

const staleReadAbort = (): DOMException =>
  new DOMException("The operation was aborted.", "AbortError");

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

  get epoch(): number {
    return this.generation;
  }

  seed(url: string, etag: string | null, raw: unknown, freshMs = 0): void {
    const freshUntilMs = freshMs > 0 ? Date.now() + freshMs : 0;
    if (!etag && freshUntilMs === 0) return;
    this.touch(url, { etag, raw, normalized: undefined, normalize: null, freshUntilMs });
  }

  markFreshFor(url: string, freshMs: number): void {
    if (freshMs <= 0) return;
    const kept = this.kept.get(url);
    if (kept) kept.freshUntilMs = Date.now() + freshMs;
  }

  etagOf(url: string): string | null {
    return this.kept.get(url)?.etag ?? null;
  }

  private evictIfSame(url: string, kept: Kept): void {
    if (this.kept.get(url) !== kept) return;
    this.kept.delete(url);
    this.hooks?.onEvict?.(url);
  }

  private normalizeKept<T>(kept: Kept, normalize: (raw: unknown) => T): T {
    if (kept.normalize === normalize) return kept.normalized as T;
    const normalized = normalize(kept.raw);
    kept.normalized = normalized;
    kept.normalize = normalize;
    return normalized;
  }

  peek<T>(url: string, normalize: (raw: unknown) => T): T | null {
    const kept = this.kept.get(url);
    if (!kept) return null;
    try {
      const value = this.normalizeKept(kept, normalize);
      this.touch(url, kept);
      return value;
    } catch {
      this.evictIfSame(url, kept);
      return null;
    }
  }

  async read<T>(url: string, normalize: (raw: unknown) => T, options: ReadOptions): Promise<T> {
    const readGeneration = this.generation;
    const stillCurrent = () =>
      !options.signal.aborted &&
      this.generation === readGeneration &&
      (options.isCurrent?.() ?? true);
    if (!stillCurrent()) throw staleReadAbort();

    const mode = readCacheModeOf(options.signal);
    let kept = this.kept.get(url);
    if (kept && kept.freshUntilMs > Date.now() && mode === "shared") {
      kept.freshUntilMs = 0;
      try {
        const value = this.normalizeKept(kept, normalize);
        if (kept.etag) this.touch(url, kept);
        else this.kept.delete(url);
        return value;
      } catch {
        this.evictIfSame(url, kept);
        kept = undefined;
      }
    }

    const fetchOnce = async (etag?: string | null): Promise<Response> => {
      const headers: Record<string, string> = {
        ...options.headers,
        "Cache-Control": cacheControlFor(options.signal),
      };
      if (etag) headers["If-None-Match"] = etag;
      const res = await this.fetcher(url, { signal: options.signal, cache: "no-store", headers });
      if (!stillCurrent()) {
        void res.body?.cancel?.().catch(() => undefined);
        throw staleReadAbort();
      }
      return res;
    };

    let response = await fetchOnce(kept?.etag);
    if (response.status === 304 && kept) {
      await response.arrayBuffer().catch(() => undefined);
      if (!stillCurrent()) throw staleReadAbort();
      kept.freshUntilMs = 0;
      try {
        const value = this.normalizeKept(kept, normalize);
        if (this.kept.get(url) === kept) this.touch(url, kept);
        return value;
      } catch {
        this.evictIfSame(url, kept);
        response = await fetchOnce();
      }
    }

    if (!response.ok) {
      let detail = "";
      try {
        const body: unknown = await response.json();
        const err =
          body !== null && typeof body === "object"
            ? (body as Record<string, unknown>).error
            : null;
        if (typeof err === "string") detail = err;
      } catch {
        /* non-JSON body */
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
    } else if (kept !== undefined) {
      this.evictIfSame(url, kept);
    }
    return normalized;
  }

  get size(): number {
    return this.kept.size;
  }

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

const UTF8_ENCODER = new TextEncoder();
export const utf8Bytes = (text: string): number => UTF8_ENCODER.encode(text).length;

export const isCut = (excerpt: string | null, bytes: number | null): boolean =>
  bytes !== null && utf8Bytes(excerpt ?? "") < bytes;

export function formatBytes(bytes: number, base: 1000 | 1024 = 1000): string {
  if (bytes < base) return `${bytes} B`;
  const binary = base === 1024;
  if (bytes < base * base) {
    const digits = binary || bytes < 10 * base ? 1 : 0;
    return `${(bytes / base).toFixed(digits)} ${binary ? "KiB" : "KB"}`;
  }
  return `${(bytes / (base * base)).toFixed(1)} ${binary ? "MiB" : "MB"}`;
}

export const pageHidden = (doc: { visibilityState?: string } | undefined): boolean =>
  doc?.visibilityState === "hidden";

export const freshAt = (serverMs: number, checkedAt: number | null | undefined): number =>
  Math.max(serverMs, checkedAt ?? 0);
