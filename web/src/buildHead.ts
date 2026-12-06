// The build commit baked into the PWA bundle by `web/vite.config.ts` from
// `SPAWN_BUILD_HEAD` or `git rev-parse HEAD`. It is empty when neither is
// available (for example a source-tarball build without .git). The backend
// reports the commit its feature data is bound to as `server_build_head` on
// `GET /api/features`; a mismatch between two non-empty heads means the API is
// running a newer build than the cached shell, so the service worker must
// update and the user gets a clear notice instead of a mixed old/new UI.
// `__SPAWN_BUILD_HEAD__` is declared globally in build-head.d.ts and replaced
// by Vite's `define`; under Node's type-stripping test runner the `typeof`
// guard below sees the undeclared identifier as "undefined".

/** The commit this browser bundle was built from ("" when the build did not
 *  record one). */
export const CLIENT_BUILD_HEAD: string =
  typeof __SPAWN_BUILD_HEAD__ === "string" ? __SPAWN_BUILD_HEAD__ : "";

/** True only when both heads are non-empty and differ. An empty client head
 *  (dev/tarball build) or a null/empty server head (older backend) is never
 *  treated as a stale bundle. */
export function buildHeadMismatch(
  serverHead: string | null | undefined,
  clientHead: string = CLIENT_BUILD_HEAD,
): boolean {
  const server = (serverHead ?? "").trim();
  const client = clientHead.trim();
  return server.length > 0 && client.length > 0 && server !== client;
}

export type BuildUpdateDecision =
  | { kind: "up-to-date" }
  | { kind: "update-available"; serverHead: string; clientHead: string };

/** Pure decision for the update notice / SW refresh gate. */
export function buildUpdateDecision(
  serverHead: string | null | undefined,
  clientHead: string = CLIENT_BUILD_HEAD,
): BuildUpdateDecision {
  if (!buildHeadMismatch(serverHead, clientHead)) return { kind: "up-to-date" };
  return {
    kind: "update-available",
    serverHead: (serverHead ?? "").trim(),
    clientHead: clientHead.trim(),
  };
}

/** Ask the registered service worker to check for a new `/sw.js`/shell.
 *  Safe in non-browser or unsupported environments; never throws. */
export function requestServiceWorkerUpdate(): void {
  try {
    if (typeof navigator === "undefined" || !navigator.serviceWorker) return;
    void navigator.serviceWorker
      .getRegistration()
      .then((registration) => registration?.update().catch(() => undefined))
      .catch(() => undefined);
  } catch {
    // No SW (dev server, insecure context, tests): the page keeps working.
  }
}
