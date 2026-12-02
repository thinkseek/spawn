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
| Polling | [api.ts](../web/src/api.ts) `usePoll`, [stream.ts](../web/src/stream.ts) | Intervals, live-stream stretch, cached first paint |
| Writes | [approvals.ts](../web/src/approvals.ts), [input.ts](../web/src/input.ts) | Probe first, one idempotency key per act |
| Browser suite | [web/e2e/](../web/e2e) and [scripts/web-e2e.sh](../scripts/web-e2e.sh) | The journeys of section 4 |
| Pure tests | [web/test/](../web/test) (`node --test`, run by `rsi/scenarios/check-web.sh`) | Read models, plus the suite's geometry predicates (`e2eGeometry.test.ts`) |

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

While the live stream (`/api/stream`) is live, a poll that names live topics reads four times less often (`LIVE_STRETCH`), and an event of its topic reads it at once. A hidden tab polls nothing.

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
| 0 ms secondary paint | A view or filter the page has read paints from its last answer (`usePoll` `initial`, `peekApi`), and then reads again | J-UI-04 (cached scope and window switches) |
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
