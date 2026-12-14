# Spawn Web UI Blueprint

The web console's information architecture, the four layers every UI change is checked against, and the nine browser journeys (`J-UI-01` to `J-UI-09`) that hold those layers in a real headless Chromium. This is the front-end companion to [view-architecture.md](./view-architecture.md): that document fixes what the server's read models mean, and this one fixes what a person sees and can do with them.

Scope: `web/src` (the React/Vite console that `spawn serve` serves) and the browser suite in `web/e2e/`. The wire contracts are the server's (`crates/spawn-cli/src/serve*`), as each read model in `web/src` documents them. This document does not restate them.

## 1. Context

| Object | Where | What it fixes |
| --- | --- | --- |
| Route taxonomy | [navigation.ts](../web/src/navigation.ts) | Views, groups, sub-paths, retired routes |
| Shell and overlays | [App.tsx](../web/src/App.tsx) | Which polls run in which view, the three overlays, chunk splitting |
| Side and mobile navigation | [Sidebar.tsx](../web/src/components/Sidebar.tsx) | Sections, Diagnostics fold, mobile menu, Devices and Master entries |
| Drawer frame | [ui.tsx](../web/src/components/ui.tsx) `Drawer`, `DrawerFrame`, `DRAWER_ROW` | One header row: actions, `esc`, Close |
| Polling | [storePoll.ts](../web/src/storePoll.ts) `useStorePoll` over the [appStore.ts](../web/src/appStore.ts) singleton; [stream.ts](../web/src/stream.ts) | One kernel owns intervals, the 4× live stretch (`resolveSseIntervalMs` / `LIVE_STRETCH`), cached and thunk first paint, refcount retention and abort lifecycle |
| Writes | [approvals.ts](../web/src/approvals.ts), [input.ts](../web/src/input.ts) | Probe first, one idempotency key per act |
| Browser suite | [web/e2e/](../web/e2e) and [scripts/web-e2e.sh](../scripts/web-e2e.sh) | The journeys of section 4 |
| Pure tests | [web/test/](../web/test) (`node --test`, run by `rsi/scenarios/check-web.sh`) | Read models, the geometry predicates (`e2eGeometry.test.ts`), the framework boundary ratchet, the cadence/topic scanners and the MiniDom behavior suites (including [storePoll.test.ts](../web/test/storePoll.test.ts) for the unified hook) |
| Framework kernel | [framework/store.ts](../web/src/framework/store.ts) | Zero-import `ResourceStore<TSignal, TTopic>`: the reader, fresh-signal marker, topic resolver and every clock/timer/visibility/SSE/headers/fail/cadence knob are constructor-injected |
| Boundary ratchet | [frameworkBoundary.test.ts](../web/test/frameworkBoundary.test.ts) | Comment-aware TypeScript-AST gate that recurses into nested `framework/`, inspects static, dynamic, template-literal and `import type` refs, bans upward `../` specifiers and any `api.ts` edge into `framework/` / `appStore` / `storePoll` or the bare legacy polling identifier, pins the acyclic seven-module app-shell graph with its exact induced edges, asserts `store.ts` is import-free, and pins the barrel's `useKeyScrollAnchor` export |
| App-shell wiring | [appStore.ts](../web/src/appStore.ts), [storePoll.ts](../web/src/storePoll.ts), [homeResource.ts](../web/src/homeResource.ts), [taskGateResource.ts](../web/src/taskGateResource.ts) | The shared `ResourceStore` singleton: `APP_STORE_MAX_ENTRIES = 64` LRU with the protected new-key sweep and pinned Home; `markFresh` from [validated.ts](../web/src/validated.ts) and `topicsOf` from [stream.ts](../web/src/stream.ts) injected; explicit `LiveSignal`/`LiveTopic` generics; every board poll reaches the kernel through the one `useStorePoll` projection |
| Triage and anchor behavior | [triage.ts](../web/src/triage.ts), [TriagePanel.tsx](../web/src/components/home/TriagePanel.tsx), [useKeyScrollAnchor.ts](../web/src/framework/useKeyScrollAnchor.ts) | Enabled-gated keyboard triage with the exact `spawn alert judge …` clipboard command; the scroll anchor survives consecutive zero-adjustment restores |
| DOM-behavior teeth | [triage.test.ts](../web/test/triage.test.ts), [frameworkW5Hardening.test.ts](../web/test/frameworkW5Hardening.test.ts), [frameworkStore.test.ts](../web/test/frameworkStore.test.ts), [storePoll.test.ts](../web/test/storePoll.test.ts) | Zero-dependency fake window/document/clipboard/scroll harnesses mounting the real React 19 production tree: keydown attach/detach, clipboard parity, gate-log jump timestamp, anchor retention, LRU eviction with the protected new-key sweep, poll re-arm and sign-out AbortError, and the unified hook's render/commit split — the commit `useEffect` owns kernel registration plus synchronous retain/release of the namespaced key (and prunes the per-key Maps on commit), while the `useSyncExternalStore` `getSnapshot` reads the appStore snapshot and memoizes the per-key `PollProjection` and the synthetic first-paint seed in component-local ref Maps keyed by store key and reset epoch; the render body stays pure (it never registers with or mutates the kernel). The projection fast path reuses its cached result only when the cached `resetCount` and the projected data/error/`updatedAt` references all match, so a reset epoch that returns to revision 0 cannot repaint the pre-reset seed. Also covered: epoch-scoped projection and synthetic-seed maps, reset-count invalidation, thunk first paint, identity-stable projections, 30 s checked-at throttle, key switch and refcount release. MiniDom proves listener lifecycle and DOM-visible state only; real-browser focus, layout and geometry stay in the `web/e2e/` Chromium journeys |

## 2. Information architecture

### 2.1 Views

| Group | Route | View | Notes |
| --- | --- | --- | --- |
| Primary | `#/fleet` | Overview (`FleetView`: cockpit status, link telemetry, instant cache, Action Required, missions, agents now) | The only view in the entry chunk; honest supervisor attention and shortest semantic agent names; `#/fleet/<session_id>` opens `AgentDetail` over it |
| Primary | `#/missions` | Missions (timeline, objectives, gates) | Retired `#/rsi` lands here |
| Primary | `#/agents` | Agents console (discovered terminals, queue, live `@xterm` viewport) | Native ttyd-style interactive attach (direct click/type/paste/IME/`ResizeObserver` + compact quick-key bar `Ctrl+C`/`Esc`/`Tab`/`Enter`) for operators on controllable local & remote terminals; explicit `observe` read-only badge + footer for viewers and `observe_only` carriers (Snapshot fallback one click away); mobile Fit/1:1 scaling; `#/agents/<terminal address>` selects one |
| Primary | `#/features` | Feature Map: Mind Map, Dependencies, Architecture, States (with `iterating`/`stable`/`pending` chips) | `#/features/coverage` is its Coverage tab; retired `#/coverage` lands there |
| Secondary | `#/cost` | Cost (24 h / 7 d) | |
| Secondary | `#/hardware` | Hardware (node specs, CPU / memory / tokens over 1h, 6h, 24h, 7d) | Retired `#/storage` lands here |
| Diagnostics | `#/scorecard` | Scorecard (with the Core lines card folded at its bottom) | Folded by default; opens on its own route |
| Diagnostics | `#/grading` | Grading (difficulty tiers, presets) | Folded by default; opens on its own route |
| Utility | `#/sessions` | Sessions (timeline, trace) | `#/sessions/<session_id>` |
| Utility | `#/terminal/<addr>` | Standalone terminal viewport (`StandaloneTerminalView`) | Unlisted direct route to one terminal with the same interactive `@xterm` / quick-key bar (operator, controllable) or read-only `observe` footer behavior |
| Utility | `#/show?present` | Wall screen | Unlisted; with `present`, no chrome at all |

Retired routes are redirects, not views (`RETIRED_ROUTES`): `#/rsi` goes to `#/missions`, `#/coverage` to `#/features/coverage`, `#/alerts` to `#/fleet`, and `#/storage` to `#/hardware`. An unknown hash lands on Overview.

### 2.2 Global overlays

| Overlay | Opened by | Width | Polls while open |
| --- | --- | --- | --- |
| `AgentDetail` | A row, a card, or Action Required's Open (`#/fleet/<session_id>`) | `max-w-6xl` | Judgements 4 s, commands 5 s, tail 5 s, pane 3 s while readable here, 30 s once the server says it is not |
| `MasterDrawer` | "Message Master" (sidebar, mobile top bar) | `max-w-xl` | Its composer's probe and outbox |
| `DeviceAuthModal` | "Devices & access" (sidebar footer, mobile menu) | `max-w-2xl` | The device list, warmed on hover for a session that may list it |

Each overlay is a lazy chunk. While its chunk loads, `DrawerFrame` paints the backdrop, the panel, its title and Close on the click's own frame, so no click is dead.

### 2.3 What every view polls

| Read | On Overview, Agents, Show | Elsewhere | Live topics |
| --- | --- | --- | --- |
| `/api/home` | 5 s on Overview | 15 s | `fleet`, `attention`, `missions`, `nodes`, `approvals`, `alerts` |
| `/api/fleet` | 3 s on Agents, Show and an open agent; 15 s on Overview | 15 s | `fleet` |
| `/api/attention` | 3 s on Agents, Show and an open agent; 15 s on Overview | 15 s | `attention` |
| `/api/overview` | 15 s (3 s on Sessions) | 15 s | `overview` |
| `/api/missions` (`?summary=1` off Missions) | 15 s (5 s on Missions) | 15 s | `missions` |
| `/api/features` | 15 s, on the Feature Map only | — | `missions` |
| `/api/hardware` | 15 s, on Hardware only | — | `nodes` |

Overview is one read: `/api/home` carries everything Home shows (system status and its reasons, the cluster, the supervisor, always-on, agents, missions and the folded Action Required queue), computed by the server (`crates/spawn-cli/src/serve/home.rs`). The page counts nothing; the sidebar's badge is the answer's `action_required.act_count`. `/api/alerts` and `/api/approvals` are no longer polled by the page.

While the live stream (`/api/stream`) is live, a poll that names live topics reads four times less often: `resolveSseIntervalMs(base, hasLiveTopics, keepInterval)` applies `LIVE_STRETCH = 4` unless `keepInterval` opts out, and an event of its topic kicks the kernel read at once through `invalidateTopics`. Two independent R2 cadence teeth guard the invalidation path on the page singleton (`LIVE_MIN_GAP_MS = 750`, wired as the kernel's `minInvalidationGapMs`): frames inside the gap since the last invalidation-driven read arm one deferred timer for the remainder (a burst at one instant becomes one immediate read plus one gap-boundary trailing read, with the in-flight fresh-read coalescing flag collapsing any frames that arrive while a fresh read is active), and a hidden tab returns from `invalidateEntry` before any read or gap timer — the shared visibility bridge's return-to-visible kick is the single recovery read. A hidden tab with the stream down polls on the slow `hiddenIntervalMs` (60 s default); with the stream healthy the poll loop pauses entirely.

## 3. The four-layer audit standard

A change to the UI is judged against all four layers. A breakpoint in any one is a defect, whatever the others say.

### Layer 1: journey contract (the 4-tuple)

Every critical flow is **Trigger, then readable semantics, then a reachable action, then explicit confirmation**:

| Step | Rule | Dead end it forbids |
| --- | --- | --- |
| Trigger | Something the owner can see raised it (a card, a badge, a banner) | A state only visible in the CLI |
| Readable semantics | Words, never raw enums: `WAITING_FOR_USER_INPUT` reads "Waiting for your reply" (`approvals.ts` `attentionText`) | A bare code, or an "open X to see why" |
| Reachable action | At most one step away: the answer buttons, an inline reply, or Open with the reply box focused | "Open the agent to reply" with no box behind it, or a box that cannot type |
| Explicit confirmation | The server's own answer, in words: "Sent; waiting for the agent to read it" or the refusal's reason | A spinner that never resolves, or a silent no-op |

Where the page may not act (a viewer token, a pane on another host), it says why, in the server's words, in place of the action.

### Layer 2: state × host matrix

Every flow is checked across these three axes. The fixtures (`web/e2e/fixtures.mjs`) name one scenario per row that matters:

| Axis | Values | Scenario |
| --- | --- | --- |
| Control plane | Local host (panes live) vs remote control plane (agents on other hosts; `/pane` answers `live: false`) | `local-operator` vs `remote-operator` |
| Principal | Operator (writes pass the probe) vs read-only viewer (403, `read-only viewer token cannot mutate state`) | `remote-operator` vs `remote-readonly` |
| Data | Cold (first paint), empty, stale (a node warming up with no sample: `n199`), slow (cross-region RTT: `latencyMs`) | All three, by journey |

### Layer 3: latency and read-path budget

| Budget | Rule | Enforced by |
| --- | --- | --- |
| Click feedback < 16 ms | A click paints its result or its frame in the same frame; no `Suspense fallback={null}` on a click target | `DrawerFrame`, `PageFrame`; J-UI-05 |
| 0 ms secondary paint | A view or filter the page has read paints from its last answer: URL resources seed from the shared kept copy (`peekApi` for the API cache, `peekHome` for the Home session copy), and custom-loader polls may pass an `initial` thunk evaluated only at first registration while the entry is idle and not suspended; the paint seed is replaced by the first server fold and the kernel reads again | J-UI-04 (cached scope and window switches) |
| Non-blocking GET | No GET handler does synchronous disk syncs (`fs::sync_all`) or samples `/proc/stat` itself; hardware GETs read the sampler's snapshot, cached 5 s | Server side (#378) |
| Capped off-screen polling | Views not showing the board poll it 5× slower; nothing is polled every few seconds off its own view | J-UI-06 |
| Remote pane | A pane this host cannot read is asked every 30 s, not every 3 s | J-UI-02 |

The budget exists for the 1-core, 1 GB control plane: every needless read is CPU on a box that also runs the ledger.

### Layer 4: real-browser geometry gate

In headless Chromium at **desktop 1440×900** and **mobile 390×844** (touch, coarse pointer), the predicates in [geometry.mjs](../web/e2e/geometry.mjs) must hold:

| Invariant | Predicate |
| --- | --- |
| A drawer's header controls (actions, `esc`, Close) share one row | `alignedRow`: centres within 3 px; `noneOverlap`; each `inside` the drawer |
| An overlay never squeezes or hides what was clicked | The mind map canvas keeps its width and height; the clicked card stays `inside` `unobstructed(canvas, overlay)` |
| A reply box opened to reply is on the first screen | `aboveFold(box, viewport)` |
| No view scrolls sideways | `noHorizontalOverflow`: `scrollWidth <= innerWidth` |

The geometry predicates have unit tests of their own (`web/test/e2eGeometry.test.ts`), so the gate's `node --test` checks them on hosts without a browser.

## 4. Journeys

Each journey runs once at each viewport. Each run gets a fresh tab (locale `zh`) on the fixture server. After every journey, the page must have raised **zero uncaught errors and zero console errors**, and made **zero reads the fixtures do not answer**.

| ID | Preconditions | Steps | Assertions | Capabilities |
| --- | --- | --- | --- | --- |
| **J-UI-01** Action Required: human in the loop | `remote-operator`: the supervisor waits on its owner; `/api/approvals` carries an `attention` item labelled `WAITING_FOR_USER_INPUT` with `options: []`. `remote-readonly`: the same, read by a viewer. `local-operator`: a worker shows a permission prompt | (1) Open `#/fleet` (viewer: with n199 silent for an hour). (2) Wait for the probe to enable the inline reply. (3) Click **Open agent**, check the drawer, press Esc. (4) Type a reply and press Enter twice. (5) Viewer: read the card. (6) Local: click **Allow once** | Home is `/api/home`'s answer as the page reads it, nothing recounted: the tone pill, one pill per `system_status.reasons` entry in its words, the Nodes tile (control plane + workers online, never "单机控制面" with workers enrolled), the supervisor card's `data-state`, always-on, the agents, the act items in the answer's order and the sidebar badge equal to `act_count`; the viewer's plane with n199 lost reads "系统降级" with n199's `node_offline`. The ask reads "等待你回复", and the raw code and "请打开 Agent 回复" never show. A probe POST precedes the enabled box. Open routes to `#/fleet/session_supervisor`, the reply textarea has the focus, and its box is above the fold. Exactly one text act is sent, with `Idempotency-Key` equal to the body's `key`, then "已发送，等待 Agent 读到" shows. The answered item stays on the card as one sent line (`[data-action-sent]`) and does not vanish. The viewer sees "这里不能回复它：read-only viewer token cannot mutate state", gets no reply box, and sends no write. Local: one `allow` act with `approval_id` and `choice_id`, then "已发送：Allow once". No horizontal overflow | `cap-web-home-core-lines`, `cap-web-fleet-board` |
| **J-UI-02** Agent drawer header and remote screen | `remote-operator`: every pane `live: false`; the supervisor's judgement kept a screen; the worker's kept none. Against the pre-#378 build this journey fails with the reported defect (timeline button centred at 24 px, `esc` and × at 39 px) | (1) Open `#/fleet/session_supervisor`. (2) Open `#/fleet/session_worker_n252` and stay 7 s | The timeline button (`会话时间线` on desktop, `时间线` on mobile), `esc` (desktop only) and `×`, measured wherever they sit in the header, have centres within 3 px, do not overlap, and sit inside the drawer. The supervisor's screen shows "判断时截取" with the kept text, and no read error. The worker's screen is a short note ("它在另一台主机上运行，这里读不到它的屏幕", panel ≤ 160 px, not a 26 rem box). At most 2 `/pane` reads in 7 s | `cap-web-fleet-board`, `cap-web-shell-design-system` |
| **J-UI-03** Mind map: deep child click and progressive links | `remote-operator`: a 14-capability tree, 4 levels deep, with cross-cutting `depends_on` / `relates_to` / `verifies` relations | (1) `#/features`, then **导图**. (2) Desktop: hover a card with links, then move away. (3) Toggle **显示全部依赖** on and off. (4) Pan by drag if the deep child is off-canvas (mobile). (5) Click the deep child "Overlay inspector keeps the map's width" | No relation arc draws before focus; hover draws its arcs and leaving clears them; all links on draws at least 8 and off draws 0. After the click, the canvas width and height are unchanged (overlay inspector), the window and shell scroll are unchanged, the child is inside the canvas part the inspector leaves in view, its arcs draw, and the inspector names it | `cap-feature-map-status` |
| **J-UI-04** Hardware: instant switching, honest telemetry | `remote-operator`: `mac24` (control plane), `n252` (211 GiB of 512 GiB, 41.2 %), `n199` (registered, no CPU or memory sample yet) | (1) `#/hardware`. (2) Click each scope pill (`n252`, `mac24`, `n199`, all) once. (3) Click each again. (4) Click each window `1h`, `6h`, `24h`, `7d` | The n252 card reads `211G / 512G · 可用 301G · 41.2%`, never 0 %. The n199 card and the page show no `NaN` or `Infinity`. On the second pass, each switch paints in the click's frames: `aria-busy="false"`, no "正在加载…", and the chart header names the new scope or window. When scoped to n252, the memory KPI reads 41.2 %. No horizontal overflow | `cap-web-shell-design-system`, `cap-node-registry` |
| **J-UI-05** Devices first-click paint and full route sweep | `local-operator`; the server answers with 900 ms of latency during the click | (1) Click **设备与访问** (mobile: through the menu). (2) Press Esc. (3) Visit the 9 routes, then the 4 retired routes | The drawer titled "设备与访问" is up two frames after the click, before any answer. Both bound devices render; the header row holds. Each retired hash lands on its successor (`#/rsi` → `#/missions`, `#/coverage` → `#/features/coverage`, `#/alerts` → `#/fleet`, `#/storage` → `#/hardware`). Every route has no error copy, no `NaN`, no horizontal overflow, and no page error | `cap-web-shell-design-system`, `cap-web-dashboard` |
| **J-UI-06** Background polling and the 1c1g budget | `remote-operator`; the stream never says `ready`, so every poll runs on its own interval | (1) Stay on `#/fleet` 11 s. (2) Go to `#/features`, wait 8 s. (3) Go to `#/hardware`, wait 8 s | On Overview, `/api/home` is read at least twice in 11 s, while `/api/fleet` and `/api/attention` are read at most once and `/api/approvals` and `/api/alerts` never. Off it, in each 8 s window: `/api/home`, `/api/fleet`, `/api/attention`, `/api/approvals` and `/api/features` at most once each, and `/api/hardware` at most 4 times (the view's own read and its warmed windows) | `cap-web-fleet-board`, `cap-web-shell-design-system` |
| **J-UI-07** Feature Map blocker, view modes, Coverage tab | `remote-operator`: mission 4 has a `main_red` blocker on `check-web` | (1) `#/features`. (2) Click **导图**, **状态**, **覆盖**, then **依赖**. (3) Clear the blocker on the server, leave for `#/fleet`, and come back | The banner "main is red on check-web" shows. Dependencies is the default (`aria-pressed`). Each mode renders its own surface (`[data-mindmap-root]`, the `已上线` column, the coverage panel with 文件覆盖 and 依赖真值校验 at `#/features/coverage`, `[data-spine-scroll-shell]` back at `#/features`). The next read drops the banner. No horizontal overflow in any mode | `cap-feature-map-status` |
| **J-UI-08** Master drawer and navigation | `remote-operator` | (1) Click **发消息给主控** (sidebar, or the mobile top bar's 主控). (2) Close it. (3) Go through Missions, Agents, Feature Map, Cost, Hardware, Sessions and Overview: the sidebar on desktop, the menu on mobile | The drawer is titled "向主控发消息", its header row holds, and its composer is inside it. Desktop: the clicked item becomes `aria-current="page"`. Mobile: the menu closes and the top bar names the view. The hash follows each view, with no horizontal overflow | `cap-web-shell-design-system`, `cap-web-home-core-lines` |

## 5. Running the suite

```sh
scripts/web-e2e.sh                         # build web/ if needed, run every journey
scripts/web-e2e.sh --skip-build            # use the web/dist already built
scripts/web-e2e.sh --screenshots /tmp/ui   # also save each journey's last screen
```

| Exit | Meaning |
| --- | --- |
| 0 | Every journey passed at both viewports |
| 1 | A journey failed, or the build failed |
| 2 | No Chrome or Chromium on this host (the suite did not run) |

The browser is `$CHROME_BIN`, else Google Chrome or Chromium where macOS installs them, else `chromium` / `chromium-browser` / `google-chrome` on `PATH`, else a Chromium the Playwright cache holds. The suite adds no package: it uses Node 22+ built-ins only (`node:test`, `node:http`, `child_process`, and the global `WebSocket` as its DevTools Protocol client). `web/package.json` and `web/pnpm-lock.yaml` stay the set the owner reviewed.

The suite is standalone on purpose. Its files are not named `*.test.*` and do not live under `web/test/`, so the gate's `node --test` (`check-web.sh`) never discovers them. A host with no browser (N199) never fails a gate on it.

To look at a scenario by hand: `node web/e2e/fixture-server.mjs --scenario remote-readonly --port 8788`, then open `http://127.0.0.1:8788/`.

## 6. Adding a journey

1. Name the flow's 4-tuple (Layer 1), and pick or add the scenario row that exercises it (Layer 2).
2. Add the reads it needs to `fixtures.mjs` in the server's own shape. A read no fixture answers fails every journey that triggers it.
   `/api/home` (and `/api/fleet`'s `nodes`) are not hand-written: `web/e2e/home-answers.json` holds what `serve/home.rs`'s `build()` answered over the fixtures' own reads. Change those reads and build that answer again from them, so Home is never shown a figure the server would not send.
3. Assert what the page asked for (`server.find`) as well as what it shows, and use `geometry.mjs` predicates for layout claims. Add a pure test for any new predicate.
4. Add it to the table in section 4, and its files to `cap-web-e2e-journeys` in `docs/feature-map/registry.json`.

## 7. Wave 6 Slice 1 — decoupled framework kernel and issue #484

Turns `web/src/framework/` into a zero-import, acyclic kernel and closes the seven #484 defects with MiniDom + React 19 `node --test` coverage (zero new packages).

### 7.1 The kernel boundary

[framework/store.ts](../web/src/framework/store.ts) has **zero** module imports; `ResourceStore<TSignal, TTopic>` injects `ResourceReader<T>`, `FreshSignalMarker` (`markFresh` from
[validated.ts](../web/src/validated.ts)), `TopicResolver` (`topicsOf` from [stream.ts](../web/src/stream.ts)), `maxEntries: 64`, and clock/timer/visibility/SSE/headers/fail knobs.
[framework/react.ts](../web/src/framework/react.ts) threads both generics; [framework/index.ts](../web/src/framework/index.ts) exports `useKeyScrollAnchor` without upward re-exports.
[appStore.ts](../web/src/appStore.ts) constructs the singleton; [homeResource.ts](../web/src/homeResource.ts) and [taskGateResource.ts](../web/src/taskGateResource.ts) bind explicit generics.
[frameworkBoundary.test.ts](../web/test/frameworkBoundary.test.ts) enforces zero upward `../`, acyclicity, zero imports in `store.ts`, and the pinned 7-module induced graph (§8.1).

### 7.2 The seven #484 fixes

| #484 | Fix | Enforcement |
| --- | --- | --- |
| 1 — bounded LRU | `maxEntries = 64` evicts unpinned `refcount === 0`; `release()` aborts at 0; Home `pinned: true` | `frameworkStore.test.ts` |
| 2 — 304 & anchor race | 304 advances `updatedAt` with stable refs; `useKeyScrollAnchor` retains pending anchor on 0-px restores | `useKeyScrollAnchor.ts`, W5 test 35 |
| 3 — triage effect gate | `useTriage` attaches `keydown` only when `enabled` | [triage.ts](../web/src/triage.ts), [TriagePanel.tsx](../web/src/components/home/TriagePanel.tsx) |
| 4 — verdict parity | `normalizeAlerts` in [api.ts](../web/src/api.ts) preserves `verdict` so judged alerts suppress judge gesture | `api.ts`, `triage.test.ts` |
| 5 — visibility seed | `ensureAppStoreBridge` seeds `document.visibilityState === "visible"` before retain | `appStore.ts` |
| 6 — poll re-arm & sign-out | `refresh()`/`commitMutation()` re-arm idempotently; sign-out wipe rejects `AbortError` | `frameworkStore.test.ts`, W5 tests 24–34 |
| 7 — DOM behavior teeth | MiniDom + React 19 harnesses verify keydown, clipboard command, `onJumpGate`, and anchor retention | `triage.test.ts`, `frameworkW5Hardening.test.ts` |

### 7.3 Dead code and feature-map registry

Removed dead `fetchHome` ([homeApi.ts](../web/src/homeApi.ts)), `triageIntentForEvent` ([triage.ts](../web/src/triage.ts)), and `homeLegacy.ts` (ported to `GET /api/home`). All framework/dashboard
paths are associated in [registry.json](../docs/feature-map/registry.json) with zero wild or stale refs.

### 7.4 Verification inventory

Verified via `node --test test/*.test.ts` (`frameworkBoundary`, `frameworkStore`, `frameworkW5Hardening`, `triage`), `tsc --noEmit`, `vite build`, `node scripts/contrast.mjs`,
`python3 -I scripts/check-docs.py`, and Rust `feature_coverage` + `spawn-cli` help contract tests.

## 8. Wave 6 Slice 2 — delete-first polling unification

Deletes the legacy ad-hoc polling hook in [api.ts](../web/src/api.ts) and routes all 21 board polls through [storePoll.ts](../web/src/storePoll.ts) (`useStorePoll`) over the single
[appStore.ts](../web/src/appStore.ts) kernel; registry entries synced in [registry.json](./feature-map/registry.json).

### 8.1 One hook over one kernel

`useStorePoll<T>(key, load, intervalMs = 2000, options?)` returns `PollResult<T>` (`data`, `error`, `checkedAt`) with `StorePollOptions<T>` (`checked`, `live`, `keepInterval`, `initial`):

- **Render-pure first paint, commit-phase registration**: pre-commit getter projects a memoized synthetic snapshot (epoch-gated `initial` thunk, `null` while suspended); Effect 1 registers + retains
  `poll:<key>` synchronously (discarded Suspense renders leave zero ghost keys); Effect 2 refreshes the mutable `LoadHolder` and cadence without restarting reads.
- **Kernel lifecycle & cadence**: sequence epochs, abort controllers, dedupe, 64-entry LRU, `LIVE_STRETCH = 4` (opt-out `keepInterval`), `LIVE_MIN_GAP_MS = 750`, and `CHECKED_AT_INTERVAL_MS = 30_000`
  live in [framework/store.ts](../web/src/framework/store.ts) and `storePoll.ts`. `ResourceReader.read` wraps app `fail` (`reportUnauthorizedStatus` + `apiError`) in a currentness check.

Pinned seven-module induced graph ([frameworkBoundary.test.ts](../web/test/frameworkBoundary.test.ts)):

| Module | Edges inside the seven-module set |
| --- | --- |
| `appStore.ts` | `api.ts` |
| `storePoll.ts` | `appStore.ts` |
| `homeResource.ts` | `appStore.ts`, `storePoll.ts` |
| `taskGateResource.ts` | `appStore.ts`, `storePoll.ts` |
| `causalTrace.ts` | none |
| `triage.ts` | none |
| `api.ts` | none (zero-React HTTP transport leaf) |

### 8.2 `serverData` stability and the two kinds of seed

`data` (with optimistic overlays) stays distinct from `serverData`. 304 confirmations advance `updatedAt`/revision with unchanged references so `useSyncExternalStore` bails out. URL `initial`
(`peekHome()` in [homeApi.ts](../web/src/homeApi.ts)) sets `hasServer = true`; load `initial` thunk paints once (`hasServer = false`) until server fold or `resetData({ revalidate: false })`.

### 8.3 Strict union, protected sweep and terminal release

- **Strict discriminated `ResourceSpec<T, TTopic>` union**: separates URL and custom-load specs at compile time; re-register refreshes loader/topics/cadence in place.
- **Protected new-key sweep**: capacity eviction excludes the just-registered key and protected (`refcount > 0` or `pinned`) entries.
- **Terminal final release**: reads started while retained (`startedRetained`) terminate at `refcount === 0` (late failures/401s → `AbortError`), while unretained `refresh()` stays valid;
  `commitMutation()` applies `releasedOrReplaced()` across catch, ok-fold, and replacement-join branches.

### 8.4 Migration census and retained surface

21 `useStorePoll` call sites across 12 files (doc-comment mention in [stream.ts](../web/src/stream.ts)):

| File | Calls | Keys / purpose |
| --- | --- | --- |
| [App.tsx](../web/src/App.tsx) | 5 | `overview`, `fleet`, `attention`, `Missions`, dynamic `session:<id>` |
| [AgentDetail.tsx](../web/src/components/fleet/AgentDetail.tsx) | 5 | judgements, commands, session tail, remote pane, terminals |
| [ScorecardView.tsx](../web/src/components/scorecard/ScorecardView.tsx) | 2 | scorecard load, fleet-window fold |
| [Timeline.tsx](../web/src/components/Timeline.tsx), [CostView.tsx](../web/src/components/cost/CostView.tsx) | 1 each | commands, `cost-<picked>` |
| [ShowView.tsx](../web/src/components/show/ShowView.tsx) | 1 | `show-missions` |
| [FeatureMapView.tsx](../web/src/components/features/FeatureMapView.tsx), [GradingView.tsx](../web/src/components/grading/GradingView.tsx) | 1 each | `features`, `grading` (`peekGrading`) |
| [HardwareView.tsx](../web/src/components/hardware/HardwareView.tsx), [CoreLines.tsx](../web/src/components/scorecard/CoreLines.tsx) | 1 each | hardware, `core-lines` (`keepInterval`) |
| [MissionsView.tsx](../web/src/components/missions/MissionsView.tsx), [Objectives.tsx](../web/src/components/missions/Objectives.tsx) | 1 each | `objectives` (`live: ["missions"]`), objectives fold |

[FleetView.tsx](../web/src/components/fleet/FleetView.tsx) imports `PollResult` from `storePoll.ts`; [homeResource.ts](../web/src/homeResource.ts) exposes `useHomePoll`. [api.ts](../web/src/api.ts)
drops the legacy polling hook and React imports, keeping [wire.ts](../web/src/wire.ts) decoders, fetchers, `readApi`/`peekApi`, auth-epoch gates, and `Validated` builders (verified by
[liveTopics.test.ts](../web/test/liveTopics.test.ts)).

### 8.5 Tests, registry sync and the MiniDom scope

Suite coverage under `web/test/` (`node --test test/*.test.ts`): [storePoll.test.ts](../web/test/storePoll.test.ts), [frameworkBoundary.test.ts](../web/test/frameworkBoundary.test.ts),
[pollCadence.test.ts](../web/test/pollCadence.test.ts), [navigation.test.ts](../web/test/navigation.test.ts), [liveTopics.test.ts](../web/test/liveTopics.test.ts),
[frameworkStore.test.ts](../web/test/frameworkStore.test.ts), and [agentRuntime.test.ts](../web/test/agentRuntime.test.ts) (over [http.ts](../web/src/agent-runtime/http.ts)). MiniDom proves React
lifecycle/listeners/state; Chromium layout/focus stays in [web/e2e/](../web/e2e) + [geometry.mjs](../web/e2e/geometry.mjs). All web modules are tracked in [registry.json](./feature-map/registry.json).

### 8.6 Verification inventory

Gates: `cd web && node --test test/*.test.ts`, `./node_modules/.bin/tsc --noEmit` (strict over `src` per [web/tsconfig.json](../web/tsconfig.json)), `./node_modules/.bin/vite build`,
`node scripts/contrast.mjs`, `python3 -I scripts/check-docs.py`, zero legacy-hook identifier scan, and 0 wild / 0 stale web registry audit.

### 8.7 Round 2 surgical closure — Codex R1 P1 blockers and the P2 TODO

Closed six R1 P1 findings + P2-1 with regression tests in [storePoll.test.ts](../web/test/storePoll.test.ts), [frameworkStore.test.ts](../web/test/frameworkStore.test.ts), and
[navigation.test.ts](../web/test/navigation.test.ts):

| Finding | Production closure |
| --- | --- |
| **P1-1** namespace collision | `pollStoreKey` (`poll:<key>`), [App.tsx](../web/src/App.tsx) `session:<id>`, [navigation.ts](../web/src/navigation.ts) URI round-trip, source-kind throw |
| **P1-2** render purity & cap | [storePoll.ts](../web/src/storePoll.ts) commit-effect register+retain; render getter pure; Suspense discard leaves no ghost key |
| **P1-3** release / post-abort 401 | [store.ts](../web/src/framework/store.ts) `refcount === 0` guard; [validated.ts](../web/src/validated.ts) & [api.ts](../web/src/api.ts) check `aborted` |
| **P1-4** SSE throttle & hidden silence | `minInvalidationGapMs` (`LIVE_MIN_GAP_MS = 750` in [appStore.ts](../web/src/appStore.ts)); hidden tabs skip reads/timers until visibility recovery |
| **P1-5** `checkedAt` revisions | Advances only on new non-null `snapshot.updatedAt`; loading/seed/failed ticks retain prior stamp |
| **P1-6** scorecard module cache | Deleted module-level `LAST_LOADED` Map from [ScorecardView.tsx](../web/src/components/scorecard/ScorecardView.tsx) |
| **P2-1** unretained vs retained reads | `startedRetained` isolates terminal release suppression from direct unretained `refresh()` |

### 8.8 Round 3 surgical closure — Codex R2 High-CR edge cases and the blueprint P2

Closed six R2 P1 edge cases + Doc P2 with mutation-verified tests:

| Finding | Production closure |
| --- | --- |
| **R2-1** cross-key / epoch leak | [store.ts](../web/src/framework/store.ts) `resetCount`; [storePoll.ts](../web/src/storePoll.ts) per-key epoch Maps + `useStoreResetCount()` |
| **R2-2** `commitMutation` release race | `Entry.claimEpoch` checked by `releasedOrReplaced()` across all three settlement paths |
| **R2-3** aborted 401 callback | [http.ts](../web/src/agent-runtime/http.ts) checks `signal?.aborted` after body read before `onUnauthorized` |
| **R2-4** stale gap timer duplicate | Gap-timer callback re-enters `invalidateEntry`; `fireInvalidation` clears prior gap timer |
| **R2-5** scorecard reset leak | [ScorecardView.tsx](../web/src/components/scorecard/ScorecardView.tsx) epoch-tags `lastLoadedState` and seen-mission set via `useStoreResetCount()` |
| **R2-6** sync-throwing loader | `readEntryOutcome` publishes `entry.activeRead` before starting the loader IIFE |

### 8.9 Round 4 surgical closure — Codex R3 CR micro-gaps and the blueprint P2

Closed three R3 micro-gaps + Doc P2 with mutation-verified tests:

| Finding | Production closure |
| --- | --- |
| **R3-1** projection fast-path reuse | [storePoll.ts](../web/src/storePoll.ts) keys `PollProjection` fast path on `resetCount` + referential equality |
| **R3-2** replacement join raw rejection | [framework/store.ts](../web/src/framework/store.ts) wraps replacement `await active.promise` in `try/catch` applying `releasedOrReplaced()` |
| **R3-3** scorecard passive reset | [ScorecardView.tsx](../web/src/components/scorecard/ScorecardView.tsx) replaces passive reset effect with epoch-tagged `missionState = { epoch, id }` |
