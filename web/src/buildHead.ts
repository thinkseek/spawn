export const CLIENT_BUILD_HEAD: string =
  typeof __SPAWN_BUILD_HEAD__ === "string" ? __SPAWN_BUILD_HEAD__ : "";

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

export function requestServiceWorkerUpdate(): void {
  try {
    if (typeof navigator === "undefined" || !navigator.serviceWorker) return;
    void navigator.serviceWorker
      .getRegistration()
      .then((reg) => reg?.update().catch(() => undefined))
      .catch(() => undefined);
  } catch {
    // No service worker available.
  }
}
