// The page-wide [`ResourceStore`](./framework/store.ts) singleton adopted by
// Wave 5 Track 5B / issue #472 and unified further in Wave 6 Slice 2: the
// aggregate Home read (`/api/home`) and the per-task gate detail
// (`/api/tasks/<n>/gate`) are URL-backed entries, and every board poll
// registers a custom-loader spec through `storePoll.ts`'s `useStorePoll`,
// so all 21 polls share this one kernel, bridge and lifecycle.
//
// The store's reader is api.ts's one `Validated` instance (`reads`), so the
// adopted resources keep the exact ETag / 304 / sessionStorage snapshot
// persistence and auth-epoch clearing the old `readApi` polls used. The
// store is bridged once to the global `live` SSE singleton: non-status
// signals invalidate the tagged resources through `topicsOf`, and status
// transitions drive the fast/live cadence. Document visibility drives the
// hidden slow cadence and an immediate revalidation on return.

import {
  apiError,
  apiHeaders,
  live,
  reads,
  reportUnauthorizedStatus,
  subscribeAuthEpoch,
  subscribeAuthSync,
} from "./api.ts";
import { markFresh } from "./validated.ts";
import { topicsOf, transportHealth, transportUp, type LiveSignal, type LiveTopic } from "./stream.ts";
import { ResourceStore } from "./framework/store.ts";
import { HOME_URL, peekHome } from "./homeApi.ts";
import { normalizeHome, type Home } from "./homeModel.ts";

/** Registry cap for the page-wide singleton (issue #484 item 1). The Home
 * entry is pinned; every per-task gate entry is refcount-managed and the
 * oldest unretained, unpinned URL is evicted once the registry exceeds 64
 * (a long session opening many task gates never grows the map unbounded). */
export const APP_STORE_MAX_ENTRIES = 64;

/** Minimum gap between two invalidation-driven reads for one entry on the
 * page-wide singleton (Wave 6 Slice 2 R2 P1-4). This is the exact 750 ms
 * SSE invalidation throttle the legacy ad-hoc `api.ts` poll hook enforced:
 * a burst of live frames at one instant collapses to one immediate fresh
 * read plus one coalesced trailing read at the gap boundary, and a hidden
 * tab issues zero invalidation reads until it becomes visible again. The
 * kernel implements the per-entry timer; `storePoll.ts` re-exports this
 * constant as the documented cadence contract. */
export const LIVE_MIN_GAP_MS = 750;

export const appStore = new ResourceStore<LiveSignal, LiveTopic>({
  reader: reads,
  // The framework kernel is decoupled from the app shell: inject the exact
  // ETag fresh-signal marker and SSE topic resolver it used to import.
  markFresh,
  resolveTopics: topicsOf,
  maxEntries: APP_STORE_MAX_ENTRIES,
  // Enforce the legacy 750 ms invalidation gap + hidden-tab silence for
  // every entry on the singleton (Home URL resource and all poll: keys).
  minInvalidationGapMs: LIVE_MIN_GAP_MS,
  headers: apiHeaders,
  // Mirror readApi's HTTP failure fold: a 401 raises the page's
  // unauthorized sync (App shows the token gate); every non-OK answer
  // becomes the same bilingual-prefixed Error the polls surfaced.
  fail: (status, detail) => {
    reportUnauthorizedStatus(status);
    return apiError(status, detail, "read");
  },
});

// Home's one read model for the Overview and the sidebar badge. The
// sessionStorage seed (`peekHome`) paints the last answer at once; the
// store's first retained read revalidates with the ETag. Cadence is
// refined per view by `useHomePoll` (5s on Overview, 15s elsewhere); the
// defaults here are the fast tab values with the same 4x live stretch
// `resolveSseIntervalMs` applies to the unified polls
// (`storePoll.ts` `LIVE_STRETCH`). `pinned` keeps the aggregate Home entry
// out of the LRU even when no view holds it between route switches.
appStore.register<Home>({
  url: HOME_URL,
  normalize: normalizeHome,
  topics: ["fleet", "attention", "missions", "nodes", "approvals", "alerts"],
  pinned: true,
  initial: peekHome() ?? undefined,
  intervalMs: 5_000,
  liveIntervalMs: 20_000,
});

let bridgeInstalled = false;

/** Wire `appStore` to the page's live stream and visibility once. Safe to
 * call repeatedly; the module-scope install already runs for every importer
 * (including Node render smoke, where `document` is absent). */
export function ensureAppStoreBridge(): void {
  if (bridgeInstalled) return;
  bridgeInstalled = true;
  // Issue #484 item 5: seed the store's visibility state from the real
  // document BEFORE any consumer retains an entry. The module-scope call
  // below runs at import with zero retained entries (the Home registration
  // above is refcount 0), so setVisibility records the state and its
  // `changed` loop over active entries is empty — no read or timer is
  // started. A page loaded while hidden therefore starts on the slow
  // hidden cadence instead of the visible fast poll until the first
  // visibilitychange.
  if (typeof document !== "undefined" && typeof document.visibilityState === "string") {
    appStore.setVisibility(document.visibilityState === "visible");
  }
  live.subscribe((signal) => {
    if (signal.kind === "status") {
      // "live" uses the stretched live cadence; connecting/retrying fall back
      // to the normal backstop and the transition kicks an immediate fresh
      // read in setSseConnected. R3 P1-1: terminal/stop-like states
      // (paused/unauthorized/idle — notably the synchronous "idle" emitted by
      // live.stop() during sign-out) must NOT kick a read and must NOT cancel
      // resetData()'s armed 0ms wipe timer. The sign-out ordering in api.ts
      // stops live BEFORE advancing the auth epoch, so this status lands
      // while the old Home consumer is still retained; a kick here produced a
      // cookie-authenticated 200 Home read that repopulated the wiped cache
      // before React released Home. R5 ADT closure: even if a status (or a
      // visibilitychange back to visible) races the wipe, the store's explicit
      // `suspended` state gates every kick/poll entry point until a fresh
      // session mounts or a credential-update epoch arrives.
      const stopLike =
        signal.status.state === "paused" ||
        signal.status.state === "unauthorized" ||
        signal.status.state === "idle";
      // A probe (issue #622) checks a stream that is still open: signals
      // still flow, so the stretched cadence stays and no read is kicked.
      appStore.setSseConnected(transportUp(transportHealth(signal.status)), {
        kick: !stopLike,
      });
    } else {
      appStore.invalidateSignal(signal);
    }
  });
  if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
    document.addEventListener("visibilitychange", () => {
      appStore.setVisibility(document.visibilityState === "visible");
    });
  }
  // Sign-out / token epoch change: api.ts advances the epoch and clears the
  // shared Validated's ETag/kept map BEFORE notifying listeners. Drop every
  // store snapshot, ETag and optimistic overlay here too (P1-1: the old
  // cached Home/task-gate data and mutation overlays survived sign-out and
  // could be painted for the next session). The epoch reason decides the
  // trailing revalidation AND the store lifecycle:
  //  - credential updates ("updated": token swaps, cookie binds incl.
  //    setServeToken(null, { keepLive: true }), cross-tab token_updated) are
  //    the ONLY epochs that arm resetData()'s deferred 0ms revalidation
  //    timer for mounted views, so they reload through the new credential /
  //    cookie without a page reload;
  //  - a real sign-out ("signed_out": same-tab clear, cross-tab storage
  //    event, logoutCurrentDevice) wipes with revalidate:false and puts the
  //    ResourceStore into its explicit `suspended` ADT state: no deferred
  //    timer, and every kick/poll/visibility/SSE/refresh entry point is
  //    gated — including settlements of the reads the wipe aborted and a
  //    hidden-tab visibilitychange returning to visible. Suspension ends
  //    only when a brand-new session mounts (retain with the registry-wide
  //    refcount at 0 — incl. loopback no-token re-login), via resume(), or
  //    via a later credential-update epoch (revalidate:true). This is the
  //    permanent closure of the R4 late-cleanup race (the 0ms tick firing
  //    before React releases Home and a cookie-200 repopulating the wipe).
  subscribeAuthEpoch((_epoch, reason) => {
    appStore.resetData({ revalidate: reason !== "signed_out" });
  });
  subscribeAuthSync((event) => {
    if (event.kind === "unauthorized") {
      reads.clear();
      appStore.resetData({ revalidate: false });
    }
  });
}

ensureAppStoreBridge();
