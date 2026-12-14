import { CLIENT_BUILD_HEAD } from "./buildHead.ts";

export const CHUNK_RELOAD_KEY = "spawn.chunkReloadedHead";
export type ReloadStorage = Pick<Storage, "getItem" | "setItem">;

export function reloadOnceForChunkLoadError(
  buildHead: string,
  storage: ReloadStorage | null,
  reload: () => void,
): boolean {
  try {
    if (!storage || storage.getItem(CHUNK_RELOAD_KEY) === buildHead) return false;
    storage.setItem(CHUNK_RELOAD_KEY, buildHead);
  } catch {
    return false;
  }
  reload();
  return true;
}

function readEntryScriptSrc(): string {
  try {
    return document.querySelector<HTMLScriptElement>('script[type="module"][src]')?.getAttribute("src")?.trim() ?? "";
  } catch {
    return "";
  }
}

export function resolveBuildReloadKey(
  buildHead: string = CLIENT_BUILD_HEAD,
  entrySrc: string = readEntryScriptSrc(),
): string {
  return buildHead.trim() || entrySrc.trim();
}

let speculative = 0;

export async function runSpeculativePreload<T>(fn: () => Promise<T>): Promise<T> {
  speculative += 1;
  try {
    return await fn();
  } finally {
    speculative -= 1;
  }
}

export function reloadForStaleChunk(): boolean {
  let storage: ReloadStorage | null = null;
  try {
    storage = window.sessionStorage;
  } catch {
    // Denied in private/sandboxed mode.
  }
  return reloadOnceForChunkLoadError(resolveBuildReloadKey(), storage, () => window.location.reload());
}

export function installChunkReloadGuard(): void {
  window.addEventListener("vite:preloadError", (event) => {
    if (speculative === 0 && reloadForStaleChunk()) event.preventDefault();
  });
}
