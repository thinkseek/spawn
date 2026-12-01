// A one-shot request that the next agent drawer opened for a session puts
// its reply box in focus: "Open agent" on a Home item that asks for a reply
// sets it, the drawer takes it when it opens. Pure, module state only.

let pending: { session: string; at: number } | null = null;

/** How long a request waits for its drawer to open. */
export const REPLY_FOCUS_MS = 10_000;

/** Ask that `session`'s drawer focus its reply box when it opens. */
export function requestReplyFocus(session: string, now = Date.now()): void {
  pending = { session, at: now };
}

/** Whether `session`'s drawer, opening now, should focus its reply box:
 * once per request, and only within [`REPLY_FOCUS_MS`]. */
export function takeReplyFocus(session: string, now = Date.now()): boolean {
  if (pending === null || pending.session !== session) return false;
  const fresh = now - pending.at <= REPLY_FOCUS_MS;
  pending = null;
  return fresh;
}
