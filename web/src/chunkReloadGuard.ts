/** Silent once-per-build recovery from a stale lazy chunk after a rollout.
 *
 * A deploy replaces the hashed assets; a tab still running the old shell
 * then fails to fetch a chunk (`vite:preloadError`, or a rejected dynamic
 * import) and would stop on the error card. Reloading on every failure
 * would loop (a chunk truly gone, the network down), so a tab reloads at
 * most once per build key, kept in `sessionStorage`. A prefetch's failure
 * is a failed warm-up, never a reason to take the page away: see
 * [`runSpeculativePreload`].
 */

import { CLIENT_BUILD_HEAD } from "./buildHead.ts";

/** The `sessionStorage` key naming the build this tab last reloaded for. */
export const CHUNK_RELOAD_KEY = "spawn.chunkReloadedHead";

/** `sessionStorage`'s two methods, so tests inject a fake. */
export type ReloadStorage = Pick<Storage, "getItem" | "setItem">;

/** Reload once for `buildHead`: true when `reload` ran. A build this tab
 * already reloaded for, or a store that is missing or throws, returns false
 * so the page falls through to its error card instead of looping. */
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
    const entry = document.querySelector<HTMLScriptElement>('script[type="module"][src]');
    return entry?.getAttribute("src")?.trim() ?? "";
  } catch {
    return ""; // No DOM (Node tests) or a throwing document.
  }
}

/** The build this page runs: `CLIENT_BUILD_HEAD`, or, when the release
 * bundle was built without `.git` (head ""), the hashed entry script `src`,
 * which changes on every frontend rebuild. "" when neither is known. */
export function resolveBuildReloadKey(
  buildHead: string = CLIENT_BUILD_HEAD,
  entrySrc: string = readEntryScriptSrc(),
): string {
  return buildHead.trim() || entrySrc.trim();
}

let speculative = 0;

/** Run `fn` as a background warm-up (idle or hover prefetch): while it is
 * pending, a preload error is the warm-up's, not the page's. */
export async function runSpeculativePreload<T>(fn: () => Promise<T>): Promise<T> {
  speculative += 1;
  try {
    return await fn();
  } finally {
    speculative -= 1;
  }
}

/** The page's own stale chunk: reload onto the new build, once. */
export function reloadForStaleChunk(): boolean {
  let storage: ReloadStorage | null = null;
  try {
    storage = window.sessionStorage;
  } catch {
    // Denied (private mode, sandboxed frame): never reload, never loop.
  }
  return reloadOnceForChunkLoadError(resolveBuildReloadKey(), storage, () => window.location.reload());
}

/** Handle `vite:preloadError` (main.tsx): the page's reloads once. Only a
 * reload suppresses Vite's rethrow; otherwise the error reaches the importer,
 * where a warm-up swallows it and a route lands on its chunk card. */
export function installChunkReloadGuard(): void {
  window.addEventListener("vite:preloadError", (event) => {
    if (speculative === 0 && reloadForStaleChunk()) event.preventDefault();
  });
}
