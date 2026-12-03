# Spawn Web UI Blueprint

The web console's information architecture, the four layers every UI change is checked against, and the eight browser journeys (`J-UI-01` to `J-UI-08`) that hold those layers in a real headless Chromium. This is the front-end companion to [view-architecture.md](./view-architecture.md): that document fixes what the server's read models mean, and this one fixes what a person sees and can do with them.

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
| DOM-behavior teeth | [triage.test.ts](../web/test/triage.test.ts), [frameworkW5Hardening.test.ts](../web/test/frameworkW5Hardening.test.ts), [frameworkStore.test.ts](../web/test/frameworkStore.test.ts), [storePoll.test.ts](../web/test/storePoll.test.ts) | Zero-dependency fake window/document/clipboard/scroll harnesses mounting the real React 19 production tree: keydown attach/detach, clipboard parity, gate-log jump timestamp, anchor retention, LRU eviction with the protected new-key sweep, poll re-arm and sign-out AbortError, and the unified hook's render-phase register, thunk first paint, identity-stable projections, 30 s checked-at throttle, key switch and refcount release. MiniDom proves listener lifecycle and DOM-visible state only; real-browser focus, layout and geometry stay in the `web/e2e/` Chromium journeys |

## 2. Information architecture

### 2.1 Views

| Group | Route | View | Notes |
| --- | --- | --- | --- |
| Primary | `#/fleet` | Overview (`FleetView`: system status, Action Required, missions, agents now) | The only view in the entry chunk; `#/fleet/<session_id>` opens `AgentDetail` over it |
| Primary | `#/missions` | Missions (timeline, objectives, gates) | Retired `#/rsi` lands here |
| Primary | `#/agents` | Agents console (discovered terminals, queue, live screen) | `#/agents/<terminal address>` selects one |
| Primary | `#/features` | Feature Map: Dependencies (default), Mind map, States | `#/features/coverage` is its Coverage tab; retired `#/coverage` lands there |
| Secondary | `#/cost` | Cost (24 h / 7 d) | |
| Secondary | `#/hardware` | Hardware (node specs, CPU / memory / tokens over 1h, 6h, 24h, 7d) | Retired `#/storage` lands here |
| Diagnostics | `#/scorecard` | Scorecard (with the Core lines card folded at its bottom) | Folded by default; opens on its own route |
| Diagnostics | `#/grading` | Grading (difficulty tiers, presets) | Folded by default; opens on its own route |
| Utility | `#/sessions` | Sessions (timeline, trace) | `#/sessions/<session_id>` |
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
| **J-UI-03** Mind map: deep child click and progressive links | `remote-operator`: a 14-capability tree, 4 levels deep, with cross-cutting `depends_on` / `relates_to` / `verifies` relations | (1) `#/features`, then **导图**. (2) Desktop: hover a card with links, then move away. (3) Toggle **显示全部依赖** on and off. (4) Pan by drag if the deep child is off-canvas (mobile). (5) Click the deep child "Overlay inspector keeps the map's width" | No relation arc draws before focus; hover draws its arcs and leaving clears them; all links on draws at least 8 and off draws 0. After the click, the canvas width and height are unchanged (overlay inspector), the window and shell scroll are unchanged, the child is inside the canvas part the inspector leaves in view, its arcs draw, and the inspector names it | `t559u-slice-a-mindmap`, `cap-feature-map-status` |
| **J-UI-04** Hardware: instant switching, honest telemetry | `remote-operator`: `mac24` (control plane), `n252` (211 GiB of 512 GiB, 41.2 %), `n199` (registered, no CPU or memory sample yet) | (1) `#/hardware`. (2) Click each scope pill (`n252`, `mac24`, `n199`, all) once. (3) Click each again. (4) Click each window `1h`, `6h`, `24h`, `7d` | The n252 card reads `211G / 512G · 可用 301G · 41.2%`, never 0 %. The n199 card and the page show no `NaN` or `Infinity`. On the second pass, each switch paints in the click's frames: `aria-busy="false"`, no "正在加载…", and the chart header names the new scope or window. When scoped to n252, the memory KPI reads 41.2 %. No horizontal overflow | `cap-web-shell-design-system`, `cap-node-registry` |
| **J-UI-05** Devices first-click paint and full route sweep | `local-operator`; the server answers with 900 ms of latency during the click | (1) Click **设备与访问** (mobile: through the menu). (2) Press Esc. (3) Visit the 9 routes, then the 4 retired routes | The drawer titled "设备与访问" is up two frames after the click, before any answer. Both bound devices render; the header row holds. Each retired hash lands on its successor (`#/rsi` → `#/missions`, `#/coverage` → `#/features/coverage`, `#/alerts` → `#/fleet`, `#/storage` → `#/hardware`). Every route has no error copy, no `NaN`, no horizontal overflow, and no page error | `cap-web-shell-design-system`, `cap-web-dashboard` |
| **J-UI-06** Background polling and the 1c1g budget | `remote-operator`; the stream never says `ready`, so every poll runs on its own interval | (1) Stay on `#/fleet` 11 s. (2) Go to `#/features`, wait 8 s. (3) Go to `#/hardware`, wait 8 s | On Overview, `/api/home` is read at least twice in 11 s, while `/api/fleet` and `/api/attention` are read at most once and `/api/approvals` and `/api/alerts` never. Off it, in each 8 s window: `/api/home`, `/api/fleet`, `/api/attention`, `/api/approvals` and `/api/features` at most once each, and `/api/hardware` at most 4 times (the view's own read and its warmed windows) | `cap-web-fleet-board`, `cap-web-shell-design-system` |
| **J-UI-07** Feature Map blocker, view modes, Coverage tab | `remote-operator`: mission 4 has a `main_red` blocker on `check-web` | (1) `#/features`. (2) Click **导图**, **状态**, **覆盖**, then **依赖**. (3) Clear the blocker on the server, leave for `#/fleet`, and come back | The banner "main is red on check-web" shows. Dependencies is the default (`aria-pressed`). Each mode renders its own surface (`[data-mindmap-root]`, the `已上线` column, the coverage panel with 文件覆盖 and 依赖真值校验 at `#/features/coverage`, `[data-spine-scroll-shell]` back at `#/features`). The next read drops the banner. No horizontal overflow in any mode | `cap-feature-map-status`, `t559u-slice-a-mindmap` |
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

The Wave 6 web decouple turns `web/src/framework/` into a self-contained, acyclic kernel and closes the seven defects tracked in issue #484 (cache eviction, 304/anchor races, triage keyboard lifecycle, verdict parity, visibility seeding, poll re-arm across sign-out, and DOM-level behavior coverage). The slice adds no package and no browser dependency: behavior teeth run under `node --test` with a small MiniDom harness against the real React 19 production tree.

### 7.1 The kernel boundary

[framework/store.ts](../web/src/framework/store.ts) now contains **zero** module imports. `ResourceStore<TSignal = unknown, TTopic extends string = string>` takes every collaborator as a structural type or constructor option:

- `ResourceReader<T>`: `read<T>(url, normalize, opts): Promise<T>` plus `etagOf(url): string | null`; `ResourceReadOptions` carries `signal`, `headers`, `fail?` and `isCurrent?`.
- `FreshSignalMarker = (signal: AbortSignal) => AbortSignal` (default identity) — the app wires `markFresh` from [validated.ts](../web/src/validated.ts).
- `TopicResolver<TSignal, TTopic>`: `(signal: TSignal) => readonly TTopic[]` (default `() => []`) — the app wires `topicsOf` from [stream.ts](../web/src/stream.ts).
- `reader?`, `maxEntries?` and injectable clock, timer, visibility, SSE, headers, fail-builder and cadence knobs make every side effect deterministically testable.

[framework/react.ts](../web/src/framework/react.ts) threads the two generics through `useResource` / `useResourceData`. [framework/index.ts](../web/src/framework/index.ts) exports `useKeyScrollAnchor` directly and no longer re-exports the app-shell `../keys.ts` / `../theme.ts` modules; consumers import those from their own modules. [appStore.ts](../web/src/appStore.ts) constructs the singleton with the real `Validated` reader, `markFresh`, `resolveTopics: topicsOf`, `maxEntries: APP_STORE_MAX_ENTRIES` (64) and the shared headers/fail builders. [homeResource.ts](../web/src/homeResource.ts) and [taskGateResource.ts](../web/src/taskGateResource.ts) name the app signal/topic generics explicitly (`<Home, LiveSignal, LiveTopic>` and `<RsiTaskDetail, LiveSignal, LiveTopic>`).

[frameworkBoundary.test.ts](../web/test/frameworkBoundary.test.ts) ratchets the boundary with the TypeScript compiler API. The AST is comment-aware, so header prose that names `../validated.ts` is not a violation. It asserts: every `framework/*.ts(x)` relative specifier has no `../` and resolves to a file inside `framework/` (the walk is recursive into nested directories); the internal import graph is acyclic; `store.ts` has no module refs at all; the induced app-shell graph is acyclic with the exact decoupled edges; and the barrel carries the value export `useKeyScrollAnchor` with no keys/theme upward re-export. Slice 2 rewrote this ratchet to see dynamic/template/import-type specifiers and expanded the pinned induced graph from six to seven modules with `storePoll` at its centre; the exact edge map is in §8.1 and the ratchet's new teeth in §8.5.

### 7.2 The seven #484 fixes

| #484 | Fix | Enforcement |
| --- | --- | --- |
| 1 — bounded LRU | `maxEntries` evicts during register/release only entries with `refcount === 0` that are not `pinned`; `release()` aborts the entry controller when its refcount reaches 0. Home registers `pinned: true`; the app cap is `APP_STORE_MAX_ENTRIES = 64` | `frameworkStore.test.ts` LRU/abort cases |
| 2 — 304 confirmation and anchor race | A 304 confirmation still publishes (`updatedAt` advances) while data references stay stable. `useKeyScrollAnchor` retains the pending anchor across consecutive commits whose scroll adjustment is zero; it consumes the anchor only on a real move or when the captured key vanishes | `useKeyScrollAnchor.ts`; W5 hardening test 35 (fixed and variable layouts, vanished key) |
| 3 — triage effect gate | `useTriage` early-returns when `!enabled` (`acts.length > 0 || state.armed !== null`); the `keydown` listener is attached only for an active queue/armed session and removed when the queue empties | [triage.ts](../web/src/triage.ts), [TriagePanel.tsx](../web/src/components/home/TriagePanel.tsx) (guard at line 184); `triage.test.ts` test 18 spies add/remove |
| 4 — verdict parity | `normalizeAlerts` in [api.ts](../web/src/api.ts) maps `verdict: optionalText(alert.verdict)`, carrying the owner verdict through wire normalization so already-judged alerts suppress the judge gesture and the Rust/TS parity fixtures stay deep-equal | `api.ts`; `triage.test.ts` judgeable/parity cases |
| 5 — visibility seed | `ensureAppStoreBridge` seeds `appStore.setVisibility(document.visibilityState === "visible")` before any retain, guarded by `typeof document !== "undefined" && typeof document.visibilityState === "string"` | `appStore.ts` |
| 6 — poll re-arm and sign-out | `refresh()` / `commitMutation()` re-arm the poll idempotently when a superseding read settles; a commit suspended across a sign-out wipe rejects with `AbortError` and starts no hand-off read; cancelled poll ticks settling after a resume re-arm no competing timer | `frameworkStore.test.ts` rearm/AbortError cases; W5 hardening tests 24–34 |
| 7 — DOM behavior teeth | MiniDom harnesses with fake window/document/clipboard/scroll mount the real components: conditional keydown attach/detach with `preventDefault`, the exact clipboard payload `spawn alert judge command_failed:123 right` plus `copiedKey`, the gate-log button firing `onJumpGate(424242)` from the real `CausalChain` fixture, and the consecutive no-op anchor restore | `triage.test.ts` tests 18–19; `frameworkW5Hardening.test.ts` tests 35–36 |

The Wave 5 hardening properties in `frameworkW5Hardening.test.ts` (reset epoch and abort-all, burst coalescing, the suspended ADT with total-refcount resume, re-entrant signed_out, late-cleanup timer drains) remain green alongside the new teeth.

### 7.3 Dead code and feature-map registry

The dead `fetchHome` wrapper was removed from [homeApi.ts](../web/src/homeApi.ts); the conservative unused-export audit removed only `triageIntentForEvent` from [triage.ts](../web/src/triage.ts). The `homeLegacy.ts` exports consumed by `rsi/scenarios/nightly/*.sh` (the raw `web/src/home.ts` JSON imports in `071.sh` / `051.sh`) are untouched.

Exactly 15 paths were associated in [registry.json](../docs/feature-map/registry.json): five to `cap-web-shell-design-system` (`framework/useKeyScrollAnchor.ts`, `appStore.ts`, `test/frameworkBoundary.test.ts`, `test/frameworkW5Hardening.test.ts`, `test/webRenderSmoke.test.ts`); seven to `cap-web-dashboard` (`homeResource.ts`, `causalTrace.ts`, `triage.ts`, `components/causal/CausalChain.tsx`, `components/home/TriagePanel.tsx`, `test/causalTrace.test.ts`, `test/triage.test.ts`); one to `cap-web-missions-view` (`taskGateResource.ts`); two to `cap-web-session-trace-views` (`sessionSteps.ts`, `test/sessionSteps.test.ts`). `spawn features check` then reports `unassociated_wild: 0` / `stale_references: 0` (2074 in-scope files covered), and the `spawn-cli` help contract that runs the features check is green again. The PR #486 buckets — `crates/spawn-dsl/**`, `crates/spawn-gate/**`, `crates/spawn-eval/**`, `crates/spawn-sim/**`, `specs/**`, `web/src/generated/folds/**`, `web/test/fold*.test.ts`, `web/src/framework/decoders.ts`, `web/src/resources.ts`, `docs/architecture.md` — are untouched, as are `Cargo.toml`, `Cargo.lock`, `web/package.json` and `web/pnpm-lock.yaml`.

### 7.4 Verification inventory

- `node --test test/*.test.ts` in `web/`: **1067 tests, 1067 pass, 0 fail** (the pre-slice baseline was 1050/1050; the +17 net is 5 boundary tests, +8 `frameworkStore` #484 cases, +2 W5 MiniDom tests and +2 triage MiniDom tests). Standalone: `frameworkBoundary` 5/5, `frameworkStore` 26/26, `frameworkW5Hardening` 36/36, `triage` 19/19.
- `./node_modules/.bin/tsc --noEmit` clean; `./node_modules/.bin/vite build` succeeds; `node scripts/contrast.mjs` reports every color pair within its minimum.
- Repository root: `python3 -I scripts/check-docs.py` OK (33 markdown files, 281 links / 22 anchors, checksum sections, 51 registry features / 2598 file refs).
- Rust: `cargo test --offline --locked -p spawn-core --test feature_coverage` → 16/16, including `real_project_registry_covers_every_in_scope_file_with_zero_drift`; `cargo test --offline --locked -p spawn-cli --test help offline_json_commands_return_stable_contract_schemas` → pass.

## 8. Wave 6 Slice 2 — delete-first polling unification

Slice 2 deletes the page's second polling implementation and routes every board read through the one kernel Slice 1 decoupled. It is delete-first: the legacy ad-hoc hook in [api.ts](../web/src/api.ts) — its interval timers, SSE stretch, checked-at bookkeeping, option/result types and the `backstopTickSkipped` rule — is removed only after every call expression moves to [storePoll.ts](../web/src/storePoll.ts)'s `useStorePoll` with identical arguments. The slice touches only `web/**`, this blueprint and [registry.json](./feature-map/registry.json): no `Cargo.toml` / `Cargo.lock`, `crates/**`, `web/package.json`, `web/pnpm-lock.yaml`, `specs/**` or [homeLegacy.ts](../web/src/homeLegacy.ts) change.

### 8.1 One hook over one kernel

`useStorePoll<T>(key, load, intervalMs = 2000, options?)` returns the same `PollResult<T>` shape (`data`, `error`, `checkedAt`) the migrated callers already consume; `StorePollOptions<T>` carries `checked`, `live`, `keepInterval` and `initial`. The hook is a thin React projection over the page-wide [appStore.ts](../web/src/appStore.ts) singleton:

- **Render-pure first paint, commit-phase registration (R2 P1-2).** Rendering never mutates the registry: before the commit effect has registered `poll:<key>`, the getter projects a memoized synthetic idle snapshot carrying the one-time `initial` seed (and `null` while `appStore.isSuspended`), with the seed thunk memoized per key so the render getter and the register thunk evaluate it at most once. Effect 1 (`[storeKey]`) allocates a loader holder, publishes it in a ref, and then — synchronously, back-to-back — calls `appStore.register(...)` with a delegate over the holder and `appStore.retain(storeKey)`, so the new entry is claimed before React proceeds and before any LRU sweep; its cleanup releases the claim and clears the holder only when it still owns it. Because registration is a commit effect, a render that React/Suspense discards (for example a sibling suspended behind a fallback) never registers or retains a ghost key; the R2 MiniDom case mounts a suspending sibling and asserts the discarded key is absent from the registry while invalidation reaches only the committed probe.
- **Stable loader delegate via holder + propagation effect.** Callers may pass an inline arrow closing over changing props (for example `(signal) => fetchCost(picked, signal)`); the registered delegate calls through a mutable `LoadHolder` whose `load` field Effect 2 (`[storeKey, load, intervalMs, sseIntervalMs, liveTopicsKey]`) refreshes on every loader/cadence change via a same-key re-register. The kernel stores one stable delegate and always invokes the newest loader; loader identity never restarts a read, and no ref is written during render.
- **The kernel owns the lifecycle.** Per-entry sequence epochs, abort controllers, active-read arbitration, dedupe, snapshot structural sharing, refcount retention, the 64-entry LRU, visibility/SSE-aware scheduling, the suspended sign-out ADT and the fail-callback epoch guard all live in [framework/store.ts](../web/src/framework/store.ts). Custom loaders bypass the URL reader but traverse the identical fold/catch/finally path.
- **Pure cadence decisions.** `resolveSseIntervalMs(intervalMs, hasLiveTopics, keepInterval)` applies `LIVE_STRETCH = 4` (with the documented `LIVE_MIN_GAP_MS = 750` contract) unless `keepInterval` opts out — Core Lines' own 60 s fold must not stretch to four minutes while the stream is healthy. `nextCheckedAt` with `CHECKED_AT_INTERVAL_MS = 30_000` decides `checkedAt` emissions: a checked poll emits on data change, first settled answer, or the 30 s throttle; otherwise the previous timestamp is retained. The projection cache keyed by `(key, checked, revision)` returns the exact same `PollResult` reference when projected fields are equal, so `useSyncExternalStore` bails out on 304-only ticks.

The pinned seven-module induced graph (asserted by [frameworkBoundary.test.ts](../web/test/frameworkBoundary.test.ts)) is the exact edge map after the unification:

| Module | Edges inside the seven-module set |
| --- | --- |
| `appStore.ts` | `api.ts` |
| `storePoll.ts` | `appStore.ts` |
| `homeResource.ts` | `appStore.ts`, `storePoll.ts` |
| `taskGateResource.ts` | `appStore.ts`, `storePoll.ts` |
| `causalTrace.ts` | none |
| `triage.ts` | none |
| `api.ts` | none (low-level reader leaf) |

Edges to `framework/store.ts`, `framework/react.ts`, `stream.ts`, `validated.ts`, `homeApi.ts` and `homeModel.ts` leave the induced set and are checked by the recursive framework boundary and the normal TypeScript build. The ratchet additionally bans every `api.ts` relative edge into `./framework/*`, `./appStore` or `./storePoll`, and walks `api.ts`'s AST for any identifier node carrying the deleted legacy hook's exact name — declaration, binding, import or call — so the old family cannot return under a different export. The same leaf test collects every static import module specifier and asserts the bare `"react"` specifier is absent: after the post-`#501` rebase deleted the last live-status `useSyncExternalStore` consumer and Slice 2 deleted the legacy polling family's `useEffect`/`useRef`/`useState` consumers, `api.ts` is a zero-React-import HTTP transport leaf and the ratchet keeps it that way.

The URL reader contract from §7.1 is unchanged and now carries the required failure contract: `ResourceReader.read<T>(url, normalize, opts)` with `ResourceReadOptions` containing `signal`, `headers?`, `fail?` and `isCurrent?`, plus `etagOf(url)`. The app singleton injects `fail: (status, detail) => Error`, which calls `reportUnauthorizedStatus(status)` (a 401 still raises the page's token gate) and returns `apiError(status, detail, "read")` — the same bilingual-prefixed error the old polls surfaced. The kernel wraps that builder with its currentness predicate; a failure invoked after supersession, an auth-epoch reset, suspension or the final release throws `AbortError` and never runs the app's side effects.

### 8.2 `serverData` stability and the two kinds of seed

The snapshot keeps `data` (server data plus pending optimistic overlays) distinct from `serverData` (the last reconciled server reference). A 304 confirmation returns the same normalized object through the injected `Validated` structural sharing: `dataChanged` is false and both references stay identical, but `confirmedUnchanged` still advances `updatedAt` and bumps the monotonic revision so "last updated" affordances refresh. The hook's memoized projection then keeps the same `PollResult` and React skips the render — the 304 path updates freshness metadata without replacing `serverData` with an optimistic overlay or a new object.

The two registration forms seed differently by design:

- A URL spec's `initial` (the pinned Home singleton passes `peekHome()` from [homeApi.ts](../web/src/homeApi.ts), the sessionStorage kept copy) is reconciled server truth: `hasServer = true`, status `ready`, `updatedAt` set.
- A load spec's `initial` is a synchronous thunk `() => T | null`, evaluated only at first registration, only while the store is not suspended and the entry is idle. Its result paints immediately but is held as a paint seed with `hasServer = false`; the first real fold becomes server truth and counts as the first settled answer. `resetData({ revalidate: false })` (a real sign-out) wipes every entry including paint seeds; the thunk is not re-invoked for the same key.

### 8.3 Strict union, protected sweep and terminal release

- **Strict discriminated `ResourceSpec<T, TTopic>` union (B1).** The URL form is `{ url, normalize, load?: undefined, initial?: T, …cadence }`; the load form is `{ key, load: (signal: AbortSignal) => Promise<T>, url?: undefined, normalize?: undefined, initial?: () => T | null, …cadence }`. The forms can never mix; `typeof spec.load === "function"` is the runtime branch and the union makes a mixed spec a compile error. Re-registering an existing key on every hook render runs `applySpecUpdate`: the loader, normalizer, topic reverse-index membership and cadence are refreshed, and a changed cadence re-arms the idle timer promptly — with no snapshot bump, no reset and no forced fetch. There is no `keepInterval` in the kernel: it is a hook-only input to the pure stretch decision.
- **Protected new-key sweep (A1).** Capacity enforcement runs after the new entry is inserted at size `cap + 1`; the sweep excludes the just-registered key for that sweep, because the hook's immediate retain has not run yet and the brand-new refcount-0 entry would otherwise be the sole eligible victim and evict itself before its consumer claims it. Other entries are reclaimed oldest-first among `refcount === 0` and non-`pinned`; when every older entry is pinned or retained the cap is exceeded rather than evicting a protected entry (the soft-exceed rule). A `frameworkStore` regression registers at the cap and immediately calls the returned retain, asserting the new key survives and the cap accounting is exact.
- **Terminal final release (A2 + R2 P2-1/P1-3).** `release()` at refcount 0 clears the poll and gap timers and aborts every controller. The read currentness predicate captures `startedRetained` at launch: a read that began while the entry had a consumer is terminal when the final release drops refcount to 0 (a final release does not bump `readSeq`, so without the refcount clause an abort-ignoring loader settling after release would still pass the sequence check and run the injected `fail` builder — including the app's 401 unauthorized sync); a read launched by a direct `refresh()` on an unretained registered entry (`refcount === 0` throughout) stays current on seq/aliveness alone, so reader-less custom-load stores and explicit refreshes with no mounted consumer keep working. The `fail` wrapper converts the non-current case to `AbortError`, which the fold records as a superseded/aborted outcome. `commitMutation()` fast-fails with `AbortError` when the entry has no live consumer before launching its quiet reconciliation read; its settlement loop treats `refcount <= 0` as terminal on the superseded/disposed path, and the R2 P1-3 extension adds the same `entry.refcount === 0` (plus disposed/suspended/identity) guard to the **`ok` branch** — the window where a joined replacement fold publishes and a subscriber releases the last claim inside the notification. In that window the commit rejects `AbortError`, never removes its captured record and never publishes the reconciled composition; the overlay survives and recomposes over the fresh server answer, and a same-id retry then hits the refcount gate with no new read. Dedicated cases in [frameworkStore.test.ts](../web/test/frameworkStore.test.ts) (the R2 P2-1 pair and the P1-3 subscriber-release race) and [storePoll.test.ts](../web/test/storePoll.test.ts) pin the suppressed released-read failure, the unmount abort and the post-abort 401 body guard.

### 8.4 Migration census and retained surface

The authoritative census is a regex over `web/src` counting `useStorePoll` call expressions with optional generic arguments; it yields **21 real call sites in 12 files** (the hook's own definition in `storePoll.ts` and a doc-example mention in [stream.ts](../web/src/stream.ts) are not calls):

| File | Calls | Keys / purpose |
| --- | --- | --- |
| [App.tsx](../web/src/App.tsx) | 5 | `overview`, `fleet`, `attention`, the `Missions` aggregate, and the dynamic `sessionKey` session-tail poll |
| [AgentDetail.tsx](../web/src/components/fleet/AgentDetail.tsx) | 5 | judgements, command records, session tail, remote pane, discovered terminals |
| [ScorecardView.tsx](../web/src/components/scorecard/ScorecardView.tsx) | 2 | scorecard load and the fleet-window fold |
| [Timeline.tsx](../web/src/components/Timeline.tsx) | 1 | command records |
| [CostView.tsx](../web/src/components/cost/CostView.tsx) | 1 | dynamic `` `cost-${picked}` `` key |
| [FeatureMapView.tsx](../web/src/components/features/FeatureMapView.tsx) | 1 | `features` |
| [GradingView.tsx](../web/src/components/grading/GradingView.tsx) | 1 | `grading` with the `peekGrading` thunk seed |
| [HardwareView.tsx](../web/src/components/hardware/HardwareView.tsx) | 1 | hardware response |
| [MissionsView.tsx](../web/src/components/missions/MissionsView.tsx) | 1 | `objectives` with `live: ["missions"]` |
| [Objectives.tsx](../web/src/components/missions/Objectives.tsx) | 1 | whole objectives fold |
| [CoreLines.tsx](../web/src/components/scorecard/CoreLines.tsx) | 1 | `core-lines` with `keepInterval` |
| [ShowView.tsx](../web/src/components/show/ShowView.tsx) | 1 | `show-missions` dashboard |

Every call keeps its original interval and options (`checked`, `live`, `keepInterval`, `initial`); the `PollResult` type imports move to `storePoll.ts` (for example [FleetView.tsx](../web/src/components/fleet/FleetView.tsx) and the view props in `ShowView`/`MissionsView`), and [homeResource.ts](../web/src/homeResource.ts)'s `useHomePoll` returns the same `PollResult<Home>` over the pinned URL registration, so `App.tsx` and the sidebar badge consume it unchanged.

[api.ts](../web/src/api.ts) loses the legacy polling hook family, its `PollOptions`/`PollResult` types, the `LIVE_STRETCH` / `LIVE_MIN_GAP_MS` constants, `backstopTickSkipped`, the synchronous active-alerts peek and the React live-status subscription (the last two were deleted by the `#501` wire-reader/split rebase that this slice is rebased onto), plus the pruned `markFresh` / `pageHidden` / `LiveTopic` / `topicsOf` import bindings. On the rebased head the six JSON decoders are the aliased shared readers from [wire.ts](../web/src/wire.ts) — `readObject as object`, `readList as list`, `readText as text`, `readNumber as number`, `readOptionalNumber as optionalNumber`, `readOptionalTextAny as optionalText` — and the module has **zero React imports** (its former `react` import supplied only the two deleted hook families). It keeps the fetchers and session machinery the unified polls call — `fetchActiveAlerts`, `fetchSession` / `SessionTail` / `fetchSessionTail`, `sessionReader`, `readApi`, `peekApi`, the auth-epoch and token gates, and the shared `reads` (`Validated`) / `apiHeaders` / `apiError` builders. [homeLegacy.ts](../web/src/homeLegacy.ts) is untouched, so the `rsi/scenarios/nightly/*.sh` raw JSON imports keep working. A raw-source scanner test in [liveTopics.test.ts](../web/test/liveTopics.test.ts) asserts the legacy bare identifier has zero occurrences anywhere under `web/src` — comments and string literals included — matching the `git grep` hygiene check; the AST ratchet in §8.1 (including the new zero-`"react"`-specifier assertion) is the structural backstop.

### 8.5 Tests, registry sync and the MiniDom scope

The slice adds and rewrites behavior teeth under `web/test/` (all run by the same `node --test test/*.test.ts` glob the web gate uses):

- [storePoll.test.ts](../web/test/storePoll.test.ts) — **16/16**: the pure cadence and checked-at tables; a mounted probe's first read, pending abort signal and resolved fold; error fold with data retention and recovery; the `initial` thunk seed painted once and cleared by `resetData({ revalidate: false })`; result-reference identity across a confirmed-unchanged revision (the `useSyncExternalStore` bail); the 30 s checked-at clock with a stubbed `Date.now`; dynamic key switch with no stale flash and the old key's late settlement rejected by the terminal guard; unmount abort; the signed-out suspension ADT gating invalidation until `resume()`; and the six R2 surgical teeth — P1-5 the `checkedAt` revision chain (null on seed/loading/failed revisions, stamp only on a new non-null `updatedAt`, failure retains the last stamp), P1-3 the 401 body settling after abort rejecting `AbortError` with no unauthorized sync while the live control still calls it, P1-1 the `poll:` namespace disjointness from `overview` and `/api/home` raw keys, P1-2 the Suspense-discarded sibling leaving no registration and the double-mount capacity case (two probes in one commit both register+retain under a full retained cap), and P1-6 the Scorecard source-level no-module-cache/wipe tooth.
- [frameworkBoundary.test.ts](../web/test/frameworkBoundary.test.ts) — **7/7** (rewritten as described in §8.1; the `api.ts` leaf test additionally walks every static import specifier and asserts the bare `"react"` specifier is absent, the post-`#501` zero-React transport-leaf ratchet; R2 adds the `poll:`/`session:` namespace pin to the identifier ratchet).
- [pollCadence.test.ts](../web/test/pollCadence.test.ts) — **5/5** for the pure stretch/checked decisions and the scanner cadence pins.
- [navigation.test.ts](../web/test/navigation.test.ts) — **5/5** with the generic-aware call pin for the dynamic session key and the R2 P1-1 collision teeth: `#/sessions/overview` stays the bare board detail and `#/sessions/%2Fapi%2Fhome` decodes to `/api/home` and re-encodes exactly, alongside the full URI round-trip table (`sess/42`, `host:w1`, CJK, `a?b=c&d`, `100%`) and the App source pins for the `session:` prefix and the five `useStorePoll` call sites.
- [liveTopics.test.ts](../web/test/liveTopics.test.ts) — **14/14**, including the exact eight live-poll graph re-scanned against `useStorePoll`, the two URL resource registrations, endpoint/topic parity and the zero-legacy-token source scan.
- [frameworkStore.test.ts](../web/test/frameworkStore.test.ts) — **39/39**, including the A1 cap/immediate-retain regression and the A2 terminal-release/commit cases, plus the five R2 kernel blocks: P1-4 five-frame gap burst (one immediate read + one 750 ms-gap trailing read, exact timer accounting), P1-4 hidden-tab invalidation silence with visibility-return recovery, P2-1 unretained reader-less `refresh` working with zero poll timers, P2-1 retained-release late fold suppressed followed by a working unretained refresh, and P1-3 the commit/ok-fold/subscriber-release race rejecting `AbortError` with the overlay recomposed to `{n:102}` and the surviving record's same-id retry gated with no new read.

The MiniDom harness (the same hand-rolled fake window/document/clipboard/storage plus the real React 19 production tree used by the W5 hardening suite) proves listener attach/detach lifecycle, clipboard payload parity, gate-callback invocation, anchor restoration and the hook's render/projection/release lifecycle against the real `useSyncExternalStore`. It does **not** prove real-browser focus, hit-testing, layout or geometry; those remain the standalone Chromium journeys `J-UI-01`–`J-UI-08` in [web/e2e/](../web/e2e) with the [geometry.mjs](../web/e2e/geometry.mjs) predicates (section 4 and section 5).

[registry.json](./feature-map/registry.json) associates the two new paths — `web/src/storePoll.ts` and `web/test/storePoll.test.ts` — with `cap-web-shell-design-system`, alongside the Slice 1 kernel paths and (after the rebase onto post-`#501` `origin/main`) `#501`'s `web/src/wire.ts`, `web/src/components/ui/hugeicon.tsx`, the eleven `web/src/agent-runtime/*` modules and the seven `web/src/features-graph/*` modules. A disk-vs-registry audit over every `.ts/.tsx/.css/.js/.mjs` file under `web/src` and `web/test` reports **286 disk files, 300 registered web refs (unique `web/src`+`web/test` paths, including the 14 non-extension fixture/manifest assets), 0 wild and 0 stale**; the pre-rebase Slice 2 census was 266 disk / 280 refs, and the +20/+20 delta is exactly `#501`'s twenty new covered web modules.

### 8.6 Verification inventory

- `cd web && node --test test/*.test.ts` → **1037 tests, 1037 pass, 0 fail, rc 0** on the Round 2 head (the Slice 2 Round 1 head was 1026/1026; the +11 net is the six R2 `storePoll` cases and five R2 `frameworkStore` kernel cases). The six Slice 2-touched files together are **86/86** (`storePoll` 16, `frameworkBoundary` 7, `pollCadence` 5, `navigation` 5, `liveTopics` 14, `frameworkStore` 39).
- `./node_modules/.bin/tsc --noEmit` → rc 0; `./node_modules/.bin/vite build` → rc 0; `node scripts/contrast.mjs` → rc 0.
- Repository root: `python3 -I scripts/check-docs.py` → OK, rc 0 on the Round 2 tree: **33 markdown files, 361 links / 22 anchors, 27 checksum entries, 51 registry features / 2539 file refs** (the Round 1 head measured 350 links / 2529 refs; the +11 links are the Round 2 closure section's file references. The Round 2 branch was rebased onto post-Round-1 `origin/main` `759ee60a4`, absorbing `#496`/`#505`/`#507`; the registry's all-repo ref total rises 2529 → 2539 from upstream codegraph/QA entries, while the Round 2 pass itself adds no files, never edits `registry.json`, and the web-scoped census stays 286/300/0/0).
- Hygiene: the word-boundary source scan for the deleted legacy hook's exact identifier over `web/src/` returns no matches (grep exit 1), and the plain-substring scan for that same identifier across `docs/` returns no matches; the registry coverage audit exits 0 with **286 disk files / 300 web refs / 0 wild / 0 stale**.
- Scope check: the PR diff against the rebased base `origin/main` (`8e7f9edbf`, post-`#501`) touches exactly `web/**` (including the two new files), `docs/ui-blueprint.md` and `docs/feature-map/registry.json`; the rebase resolved the sole overlap in `web/src/api.ts` by composing `#501`'s shared `wire.ts` decoders and its deletion of the live-status subscription / active-alerts peek with Slice 2's deletion of the legacy polling family, leaving `api.ts` with zero React imports (pinned by the new boundary assertion). No `Cargo.toml` / `Cargo.lock`, `crates/**`, `web/package.json`, `web/pnpm-lock.yaml`, `specs/**` or `homeLegacy.ts` change; the Slice 1 Rust gate baseline and the `#488` `coord/fission.rs` registry entries are untouched.

### 8.7 Round 2 surgical closure — Codex R1 P1 blockers and the P2 TODO

The Round 2 pass against the Round 1 head `c3a681875` closes all six Codex R1 P1 findings and the single P2 TODO in one surgical pass. Every production edit stays under `web/src/**`; the regression teeth append to the existing [storePoll.test.ts](../web/test/storePoll.test.ts) and [frameworkStore.test.ts](../web/test/frameworkStore.test.ts) (plus assertion-only additions to [navigation.test.ts](../web/test/navigation.test.ts)); **no file is added or removed**, so the disk-vs-registry census is unchanged at 286 disk files / 300 registered web refs / 0 wild / 0 stale and `registry.json` needs no edit.

| Finding | Production closure | New/strengthened teeth |
| --- | --- | --- |
| **P1-1** poll-key / deep-link namespace collision | The hook namespaces every raw key through `pollStoreKey` (`poll:<key>`) before register/retain/snapshot; [App.tsx](../web/src/App.tsx) namespaces the session-tail key as `session:<selectedId>` (with `session:none` / `session:hidden` sentinels) instead of the raw id; the kernel `register` throws on a same-key source-kind switch (custom-load vs URL) as a defense-in-depth tooth. [navigation.ts](../web/src/navigation.ts)'s `encodeURIComponent`/`decodeURIComponent` pair already makes `#/sessions/overview` and `#/sessions/%2Fapi%2Fhome` round-trip exactly. | `navigation.test.ts` collision table (bare `overview` detail; decoded `/api/home` re-encoded; full CJK/punctuation round-trips; App source pins for the `session:` prefix, the five call sites and the absent raw-`selectedId` call); `storePoll.test.ts` P1-1 namespace disjointness probe; the boundary ratchet's identifier pin. |
| **P1-2** render-phase registry mutation / Suspense ghost / double-mount cap | [storePoll.ts](../web/src/storePoll.ts) is render-pure: the pre-commit getter projects a memoized synthetic idle snapshot (seed thunk memoized per key, `null` while suspended); Effect 1 allocates the loader holder and performs `register` + `retain` synchronously back-to-back; Effect 2 propagates the newest loader/cadence via the holder and a same-key re-register. Cleanup releases only when the holder still owns the key. | MiniDom Suspense case: a discarded sibling never registers and invalidation reaches only the committed probe; capacity case: two probes mounting in one commit both register+retain under a full retained cap (the A1 protected-sweep path). |
| **P1-3** commit ok-settlement vs final release / post-abort 401 side effects | [framework/store.ts](../web/src/framework/store.ts) extends the `commitMutation` `ok`-branch terminal guard with `entry.refcount === 0` alongside disposed/suspended/identity (the superseded path already treated `refcount <= 0` as terminal); [validated.ts](../web/src/validated.ts) `stillCurrent` now includes `!options.signal.aborted` at every guard (pre-fetch, post-fetch, post-304-body, post-error-body and post-success-body); [api.ts](../web/src/api.ts)'s `readApi` currentness closure includes `signal.aborted` and its `fail` builder throws `AbortError` when aborted, so a 401 body streaming after unmount/epoch move never calls `reportUnauthorizedStatus`. | `frameworkStore.test.ts` R2 P1-3 race (commit joined to a replacement ok fold; a subscriber releases the last claim inside the fold publication; commit rejects `AbortError`, overlay survives and recomposes `{n:102}` over server `{n:2}`, same-id retry gated with zero new reads); `storePoll.test.ts` P1-3 401-after-abort test with the live control still invoking the unauthorized sync. |
| **P1-4** SSE burst throttle and hidden-tab silence | The kernel gains the per-entry `minInvalidationGapMs` throttle in `invalidateEntry` (app-store singleton wires `LIVE_MIN_GAP_MS = 750` from [appStore.ts](../web/src/appStore.ts)): an idle frame inside the gap arms exactly one deferred timer for the remainder; frames while a fresh read is in flight keep using the `pendingInvalidation` coalescing flag whose trailing read re-enters the throttle; a hidden entry returns before any read or timer; `setVisibility(true)` issues the immediate recovery kick and clears pending gap timers. | Two `frameworkStore.test.ts` clock-deterministic blocks: five frames at one instant → calls 1 (retain) + 1 immediate + 1 gap-boundary trailing with exact `pendingTimers` accounting (1 poll → 2 poll+gap → 1); hidden burst + 750 ms advance → zero reads; visibility return → one recovery read. |
| **P1-5** `checkedAt` advanced by loading/seed/failed revisions | The projection's `nextCheckedAt` advances only to a **new** non-null `snapshot.updatedAt` not equal to the previously observed confirmation timestamp; loading bumps and paint seeds carry `updatedAt === null`, failed reads leave the prior `updatedAt` untouched, and the 30 s throttle/data-change rules are unchanged. The projection cache carries `lastUpdatedAt` separately so a 304-only `updatedAt` advance still reuses the same `PollResult` reference. | `storePoll.test.ts` R2 P1-5 revision chain (synthetic rev0 → loading reuse → error new result → confirmed stamp at T2 → second failure retains T2) plus the existing checked-table and identity-stability suites. |
| **P1-6** module-scope scorecard cache surviving auth epoch | [ScorecardView.tsx](../web/src/components/scorecard/ScorecardView.tsx) deletes the module-level `LAST_LOADED` Map (a delete-first query-keyed cache that never keyed on auth epoch and could paint the previous user's card after sign-out). Cross-query instant paint is now the kernel's per-key snapshot plus a component-local `lastLoaded` ref fed through the existing `keptAnswer` rule (a failed new selection shows its failure, never the previous selection's card). No module-scope data cache remains in the component. | `storePoll.test.ts` R2 P1-6 source/wipe tooth asserting no `LAST_LOADED` module cache and that `resetData` wipes the scorecard poll's store data. |
| **P2-1** unretained refresh vs retained-terminal semantics | The read currentness predicate captures `startedRetained` at launch: reads launched with `refcount > 0` go terminal at the final release (suppressing late folds and the `fail` builder), while a direct `refresh()` on an unretained registered custom-load entry stays current with a reader-less `new ResourceStore()` and arms no poll timer; after a retained entry's late fold is suppressed, a later unretained refresh reconciles normally. | Two `frameworkStore.test.ts` blocks: reader-less unretained double refresh (`{n:1}` then `{n:2}`, revision 1/2, zero timers); retained release aborts the loader signal, the abort-ignoring `{v:1}` settlement is suppressed (`data === null`), then an unretained refresh resolves `{v:2}` and reaches `ready`. |

The first targeted React run of the new hook suites caught a real integration defect in the rewrite: the synthetic-snapshot gate called `appStore.isSuspended()` as a method while the kernel exposes `isSuspended` as a boolean getter, which threw on every first render. The call site now reads `appStore.isSuspended`; the full hook file is 16/16 green and `tsc --noEmit` is clean (the test glob runs Node's type stripping; the production type gate covers `src/**`).

Round 2 final gate inventory (fresh sweep on the committed R2 tree; verbatim summaries in the PR body):

1. `cd web && node --test test/*.test.ts` → **1037 tests / 1037 pass / 0 fail / 0 cancelled / 0 skipped, rc 0** (R1 head was 1026; +11 = six `storePoll` + five `frameworkStore`).
2. `./node_modules/.bin/tsc --noEmit` → rc 0, no diagnostics.
3. `./node_modules/.bin/vite build` → rc 0 on the post-rebase final tree (`✓ 2673 modules transformed`, `✓ built in 891 ms`; 36 files under `dist/assets` with content hashes identical to the pre-rebase run, proving the web tree is unchanged by the rebase; the build's contrast plugin runs `scripts/contrast.mjs` at `buildStart` and gate 4 runs it standalone).
4. `node scripts/contrast.mjs` → rc 0, `every pair meets its minimum` (light + dark token pairs and terminal surfaces).
5. `python3 -I scripts/check-docs.py` from the repository root → rc 0 on the post-rebase tree: **33 markdown files, 361 links (22 anchors), 27 checksum entries, 51 registry features / 2539 file refs** (the 2529 → 2539 all-repo ref delta is the absorbed upstream `#496`/`#505`/`#507` registry churn; every web-scoped number is unchanged).
6. Legacy-identifier hygiene: the word-boundary scan for the deleted legacy polling hook's exact identifier over `web/src` returns no matches (the distinct unified hook identifiers `useStorePoll` and `useHomePoll` are different tokens and are not matched by the legacy exact-name scan); the plain-substring scan for the deleted hook family's two exact identifiers — the legacy polling hook and the deleted live-status subscription hook — across `docs/` returns no matches, so this inventory deliberately spells neither legacy token.
7. Disk-vs-registry audit over every `.ts/.tsx/.css/.js/.mjs` file under `web/src` and `web/test` against `docs/feature-map/registry.json` → **286 disk files / 300 registered web refs / 0 wild / 0 stale**.
8. Scope: the R2 increment against the Round 1 head `c3a681875` is exactly eleven modified files — ten under `web/**` (seven `src` files: `App.tsx`, `api.ts`, `appStore.ts`, `components/scorecard/ScorecardView.tsx`, `framework/store.ts`, `storePoll.ts`, `validated.ts`; three `test` files: `frameworkStore.test.ts`, `navigation.test.ts`, `storePoll.test.ts`) plus `docs/ui-blueprint.md` — totaling **+1255 / −165**; no `Cargo.toml`/`Cargo.lock`, `crates/**`, `web/package.json`, `web/pnpm-lock.yaml`, `specs/**` or `homeLegacy.ts` change, and no file is added or removed. Before push the three branch commits were rebased cleanly onto the then-current `origin/main` `759ee60a4` (upstream `#496`/`#505`/`#507`); the only merged overlap was `docs/feature-map/registry.json` (upstream Rust/scripts refactor entries, zero web paths), and `git diff` of `web/**` plus this blueprint against the pre-rebase R2 commit is empty — the post-rebase gate sweep above ran on that exact tree.
