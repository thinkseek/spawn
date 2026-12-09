// The tab's unread badge (`act_count`) and opt-in desktop alerts: once per newly
// arrived active item, only while nobody looks, only after the owner opted in
// by hand. The first reading seeds the seen set, so a load never floods.
import { useEffect, useRef } from "react";

import { browserStorage, readStoredText, writeStoredText } from "./browserStorage.ts";
import { useStableCallback } from "./hooks/useStableCallback.ts";

export const DESKTOP_ALERTS_KEY = "spawn.desktopAlerts";

/** `(N) base` while N items wait on the owner, else `base`. */
export function formatTabTitle(baseTitle: string, actCount: number): string {
  return actCount > 0 ? `(${actCount}) ${baseTitle}` : baseTitle;
}

/** Someone is looking: the tab is shown and its window has focus. */
export function isWindowAttended(doc: Pick<Document, "visibilityState" | "hasFocus">): boolean {
  return doc.visibilityState === "visible" && doc.hasFocus();
}

/** The items neither seen (nor already alerted) nor snoozed or settled. */
export function diffUnseenAlerts<T extends { key: string }>(
  items: readonly T[],
  seenKeys: ReadonlySet<string>,
  mutedKeys: ReadonlySet<string>,
): T[] {
  return items.filter((item) => !seenKeys.has(item.key) && !mutedKeys.has(item.key));
}

// The opt-in, kept in localStorage; a refused write keeps it for this page.
let optedIn = readStoredText(browserStorage(), DESKTOP_ALERTS_KEY) === "on";
export const desktopAlertsOptedIn = () => optedIn;

/** Flip the opt-in; only on a gesture, as turning it on asks permission. */
export async function toggleDesktopAlerts(): Promise<void> {
  const next = !desktopAlertsOptedIn();
  if (next && typeof Notification !== "undefined" && Notification.permission === "default") {
    await Notification.requestPermission().catch(() => "denied");
  }
  optedIn = next;
  writeStoredText(browserStorage(), DESKTOP_ALERTS_KEY, next ? "on" : "off");
}

/** Keep the tab title on `actCount` and alert on newly arrived act items;
 * `describe` names an item and the hash its alert opens. */
export function useAttentionAlerts<T extends { key: string; tone: string; attention: { kind: string } }>(
  actCount: number,
  items: readonly T[] | null,
  describe: (item: T) => { title: string; href: string },
): void {
  const baseTitle = useRef<string | null>(null);
  const seen = useRef<Set<string> | null>(null);
  const alerted = useRef(new Set<string>());

  useEffect(() => {
    baseTitle.current ??= document.title;
    document.title = formatTabTitle(baseTitle.current, actCount);
  }, [actCount]);

  // The visit watermark moves only while someone is looking.
  const markSeen = useStableCallback(() => {
    if (items === null || seen.current === null || !isWindowAttended(document)) return;
    for (const item of items) seen.current.add(item.key);
  });
  useEffect(() => {
    window.addEventListener("focus", markSeen);
    document.addEventListener("visibilitychange", markSeen);
    return () => {
      window.removeEventListener("focus", markSeen);
      document.removeEventListener("visibilitychange", markSeen);
      if (baseTitle.current !== null) document.title = baseTitle.current;
    };
  }, [markSeen]);

  useEffect(() => {
    if (items === null) return;
    const acts = items.filter((item) => item.tone === "act");
    if (seen.current === null) {
      seen.current = new Set(acts.map((item) => item.key));
      return;
    }
    if (isWindowAttended(document)) return markSeen();
    const muted = new Set(acts.filter((item) => item.attention.kind !== "active").map((item) => item.key));
    const fresh = diffUnseenAlerts(acts, new Set([...seen.current, ...alerted.current]), muted);
    fresh.forEach((item) => alerted.current.add(item.key));
    if (!desktopAlertsOptedIn() || typeof Notification === "undefined" || Notification.permission !== "granted") return;
    for (const item of fresh) {
      const { title, href } = describe(item);
      const notice = new Notification(title, { tag: item.key, body: "Spawn" });
      notice.onclick = () => {
        window.focus();
        window.location.hash = href;
        notice.close();
      };
    }
  }, [items]); // eslint-disable-line react-hooks/exhaustive-deps -- `describe` is read at arrival
}
