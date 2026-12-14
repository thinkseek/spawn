// Offline outbox for Master Control (issue #91 P1b): IndexedDB with in-memory fallback.
// Pure (zero imports).

export interface OutboxBlockedState {
  readonly kind: "auth_changed" | "target_changed" | "refused";
  readonly reason: string;
}

export interface OutboxScope {
  readonly identity: string;
  readonly project: string;
}

export interface OutboxEntry {
  key: string;
  text: string;
  mode: string;
  created_at_ms: number;
  attempts: number;
  last_error: string | null;
  identity?: string;
  project?: string;
  expected_principal?: string | null;
  blocked?: OutboxBlockedState | null;
}

export interface OutboxStore {
  readonly durable: boolean;
  all(): Promise<OutboxEntry[]>;
  put(entry: OutboxEntry): Promise<void>;
  remove(key: string): Promise<void>;
}

export class MemoryOutboxStore implements OutboxStore {
  readonly durable = false;
  private readonly entries = new Map<string, OutboxEntry>();
  async all(): Promise<OutboxEntry[]> {
    return [...this.entries.values()].map((e) => ({ ...e }));
  }
  async put(entry: OutboxEntry): Promise<void> {
    this.entries.set(entry.key, { ...entry });
  }
  async remove(key: string): Promise<void> {
    this.entries.delete(key);
  }
}

export const OUTBOX_DB = "spawn.outbox";
export const OUTBOX_STORE = "messages";
export const IDB_OPEN_TIMEOUT_MS = 3_000;

export interface IdbFactoryLike {
  open(name: string, version?: number): IDBOpenDBRequest;
}

function committed<T>(tx: IDBTransaction, req: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    tx.oncomplete = () => resolve(req.result);
    tx.onerror = () => reject(tx.error ?? req.error ?? new Error("the IndexedDB transaction failed"));
    tx.onabort = () => reject(tx.error ?? new Error("the IndexedDB transaction was aborted"));
  });
}

export class IdbOutboxStore implements OutboxStore {
  readonly durable = true;
  private readonly db: IDBDatabase;
  private constructor(db: IDBDatabase) {
    this.db = db;
  }

  static async open(
    factory: IdbFactoryLike,
    timeoutMs = IDB_OPEN_TIMEOUT_MS,
  ): Promise<IdbOutboxStore> {
    const request = factory.open(OUTBOX_DB, 1);
    request.onupgradeneeded = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains(OUTBOX_STORE))
        db.createObjectStore(OUTBOX_STORE, { keyPath: "key" });
    };
    const db = await new Promise<IDBDatabase>((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error("IndexedDB did not open in time")),
        timeoutMs,
      );
      const settle = (fn: () => void) => {
        clearTimeout(timer);
        fn();
      };
      request.onsuccess = () => settle(() => resolve(request.result));
      request.onerror = () =>
        settle(() => reject(request.error ?? new Error("IndexedDB did not open")));
      request.onblocked = () =>
        settle(() => reject(new Error("IndexedDB is blocked by another tab")));
    });
    return new IdbOutboxStore(db);
  }

  private run<T>(
    mode: IDBTransactionMode,
    act: (store: IDBObjectStore) => IDBRequest<T>,
  ): Promise<T> {
    const tx = this.db.transaction(OUTBOX_STORE, mode);
    return committed(tx, act(tx.objectStore(OUTBOX_STORE)));
  }

  async all(): Promise<OutboxEntry[]> {
    const rows = await this.run("readonly", (s) => s.getAll());
    return (rows as OutboxEntry[]).filter((row) => row && typeof row.key === "string");
  }
  async put(entry: OutboxEntry): Promise<void> {
    await this.run("readwrite", (s) => s.put(entry));
  }
  async remove(key: string): Promise<void> {
    await this.run("readwrite", (s) => s.delete(key));
  }
}

export async function openOutboxStore(
  factory: IdbFactoryLike | null | undefined,
  timeoutMs = IDB_OPEN_TIMEOUT_MS,
): Promise<OutboxStore> {
  if (!factory) return new MemoryOutboxStore();
  try {
    return await IdbOutboxStore.open(factory, timeoutMs);
  } catch {
    return new MemoryOutboxStore();
  }
}

export type SendOutcome =
  | { state: "sent" }
  | { state: "retry"; error: string }
  | { state: "refused"; error: string }
  | { state: "blocked"; kind: OutboxBlockedState["kind"]; error: string };

export interface FlushResult {
  sent: OutboxEntry[];
  refused: { entry: OutboxEntry; error: string }[];
  blocked: OutboxEntry[];
  kept: OutboxEntry[];
  held: OutboxEntry[];
}

const isLegacyUnscoped = (e: OutboxEntry): boolean =>
  e.identity === undefined && e.project === undefined;
const matchesScope = (e: OutboxEntry, s?: OutboxScope): boolean =>
  !s || (e.identity === s.identity && e.project === s.project);
const LEGACY_BLOCKED: OutboxBlockedState = {
  kind: "auth_changed",
  reason: "Legacy pre-isolation message — recover or copy text before resending",
};
const errMsg = (cause: unknown, fallback: string) =>
  cause instanceof Error ? cause.message : fallback;

export class Outbox {
  private current: OutboxStore;
  private flushing: Promise<FlushResult> | null = null;
  private again = false;
  private readonly now: () => number;
  degraded: string | null = null;

  constructor(store: OutboxStore, now: () => number = () => Date.now()) {
    this.current = store;
    this.now = now;
  }

  get store(): OutboxStore {
    return this.current;
  }

  private async fallBack(cause: unknown): Promise<void> {
    if (!this.current.durable) throw cause;
    const memory = new MemoryOutboxStore();
    for (const entry of await this.current.all().catch(() => [] as OutboxEntry[]))
      await memory.put(entry);
    this.degraded = `IndexedDB failed (${errMsg(cause, "a write failed")}): the outbox is kept in this tab only`;
    this.current = memory;
  }

  private async withStore<T>(act: (store: OutboxStore) => Promise<T>): Promise<T> {
    try {
      return await act(this.current);
    } catch (cause) {
      await this.fallBack(cause);
      return act(this.current);
    }
  }

  async add(
    key: string,
    text: string,
    mode: string,
    meta?: { identity?: string; project?: string; expected_principal?: string | null },
  ): Promise<OutboxEntry> {
    const entry: OutboxEntry = {
      key,
      text,
      mode,
      created_at_ms: this.now(),
      attempts: 0,
      last_error: null,
      ...(meta?.identity !== undefined ? { identity: meta.identity } : {}),
      ...(meta?.project !== undefined ? { project: meta.project } : {}),
      ...(meta?.expected_principal !== undefined
        ? { expected_principal: meta.expected_principal }
        : {}),
      blocked: null,
    };
    await this.withStore((s) => s.put(entry));
    return entry;
  }

  async pending(scope?: OutboxScope): Promise<OutboxEntry[]> {
    const entries = await this.withStore((s) => s.all());
    return entries
      .filter((e) => matchesScope(e, scope) || (scope !== undefined && isLegacyUnscoped(e)))
      .map((e) =>
        scope !== undefined && isLegacyUnscoped(e) && !e.blocked
          ? { ...e, blocked: LEGACY_BLOCKED }
          : e,
      )
      .sort((a, b) => a.created_at_ms - b.created_at_ms);
  }

  async discard(key: string): Promise<void> {
    await this.withStore((s) => s.remove(key));
  }

  async renew(key: string, scope?: OutboxScope): Promise<void> {
    const entry = (await this.pending(scope)).find((c) => c.key === key);
    if (!entry || entry.blocked) return;
    await this.withStore((s) => s.put({ ...entry, created_at_ms: this.now() }));
  }

  flush(
    send: (entry: OutboxEntry) => Promise<SendOutcome>,
    hold: (entry: OutboxEntry) => boolean = () => false,
    scope?: OutboxScope,
  ): Promise<FlushResult> {
    if (this.flushing) {
      this.again = true;
      return this.flushing;
    }
    const run = async (): Promise<FlushResult> => {
      const result: FlushResult = { sent: [], refused: [], blocked: [], kept: [], held: [] };
      do {
        this.again = false;
        result.kept = [];
        result.held = [];
        const entries = await this.pending(scope);
        for (let at = 0; at < entries.length; at += 1) {
          const entry = entries[at];
          if (entry.blocked) continue;
          if (hold(entry)) {
            result.held.push(entry);
            continue;
          }
          let outcome: SendOutcome;
          try {
            outcome = await send(entry);
          } catch (cause) {
            outcome = { state: "retry", error: errMsg(cause, "send failed") };
          }
          if (outcome.state === "sent" || outcome.state === "refused") {
            await this.withStore((s) => s.remove(entry.key));
            if (outcome.state === "sent") result.sent.push(entry);
            else result.refused.push({ entry, error: outcome.error });
          } else if (outcome.state === "blocked") {
            const blockedEntry: OutboxEntry = {
              ...entry,
              attempts: entry.attempts + 1,
              last_error: outcome.error,
              blocked: { kind: outcome.kind, reason: outcome.error },
            };
            await this.withStore((s) => s.put(blockedEntry));
            result.blocked.push(blockedEntry);
          } else {
            const kept = { ...entry, attempts: entry.attempts + 1, last_error: outcome.error };
            await this.withStore((s) => s.put(kept));
            const rest = entries.slice(at + 1).filter((o) => !o.blocked);
            result.kept = [kept, ...rest.filter((o) => !hold(o))];
            result.held.push(...rest.filter(hold));
            this.again = false;
            break;
          }
        }
      } while (this.again);
      return result;
    };
    this.flushing = run().finally(() => {
      this.flushing = null;
    });
    return this.flushing;
  }
}
