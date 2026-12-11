/* The page anchor a Master Control message is about: a closed union, one
 * variant per page that can ask Master something (a feature in the map, a
 * mission, a friction bucket, an alert). The drawer shows it as one chip above
 * the composer and the server prepends one deterministic `[context: ...]`
 * line to the message (crates/spawn-cli/src/serve.rs `MasterContext`).
 *
 * Foundation level on purpose: no imports, so every view that offers "Ask
 * Master" depends on this module alone and never on the drawer, the composer
 * or another view. The trigger is a browser `CustomEvent` on `window`; App
 * owns the one listener and the drawer's open state.
 *
 * Tested in web/test/master.test.ts. */

export type MasterContext =
  | { kind: "feature"; id: string; title?: string }
  | { kind: "mission"; id: number; title?: string }
  | { kind: "friction"; bucket: string; remediation?: string }
  | { kind: "alert"; id: string; severity?: string };

/** The anchor in one short line for the drawer's chip, in the page's two
 * locales. A missing detail is simply absent. */
export function formatMasterContextChip(
  context: MasterContext,
  locale: "zh" | "en" = "en",
): string {
  const parts: string[] = [];
  switch (context.kind) {
    case "feature":
      parts.push(locale === "zh" ? "功能" : "Feature", context.id);
      if (context.title) parts.push(context.title);
      break;
    case "mission":
      parts.push(locale === "zh" ? `任务 #${context.id}` : `Mission #${context.id}`);
      if (context.title) parts.push(context.title);
      break;
    case "friction":
      parts.push(locale === "zh" ? "系统摩擦" : "Friction", context.bucket);
      if (context.remediation) parts.push(context.remediation);
      break;
    case "alert":
      parts.push(locale === "zh" ? "告警" : "Alert", context.id);
      if (context.severity) parts.push(context.severity);
      break;
  }
  return parts.join(" · ");
}

const MASTER_CONTEXT_EVENT = "spawn:master-context";

type MasterContextListener = (context: MasterContext | undefined) => void;

/** Open Master Control with `context` (or without one): App listens, stores
 * the anchor and opens the drawer. Safe where there is no window. */
export function openMasterWithContext(context?: MasterContext): void {
  if (typeof window === "undefined") return;
  window.dispatchEvent(
    new CustomEvent<MasterContext | undefined>(MASTER_CONTEXT_EVENT, { detail: context }),
  );
}

/** Listen for [`openMasterWithContext`]; returns the unsubscribe. */
export function subscribeMasterContext(listener: MasterContextListener): () => void {
  if (typeof window === "undefined") return () => {};
  const handle = (event: Event): void => {
    // A `CustomEvent` with no detail reads `null`; the listener's own type
    // says `undefined` for "no anchor".
    const detail = (event as CustomEvent<MasterContext | null | undefined>).detail;
    listener(detail ?? undefined);
  };
  window.addEventListener(MASTER_CONTEXT_EVENT, handle);
  return () => window.removeEventListener(MASTER_CONTEXT_EVENT, handle);
}
