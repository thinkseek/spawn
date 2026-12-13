# Local IPC Protocol Contract (`spawn-ipc-v1`, Option B2)

> **Status**: Frozen Wire Contract, Live Split Deployment (Master Issue [#113](https://github.com/thinkseek/spawn/issues/113) Decision D3, Option B2 — deployed via `spawn-core.service`, `spawn-node-edge.service`, `spawn-node-gw.service`, and `spawn-node-out.service`).
> **Golden Fixtures**: [`crates/spawn-core/testdata/spawn-ipc-v1/`](../crates/spawn-core/testdata/spawn-ipc-v1/).
> **API Byte Contract**: Every `/api/*` route's response schema and status semantics remain solely owned by [`docs/api.md`](./api.md) and Rust `serve`.

---

## 1. Transport, Socket Lifecycle & Authentication

Option B2 uses **HTTP/1.1 over a UNIX domain stream socket (`AF_UNIX`, `SOCK_STREAM`)** between Go edge/gateway units (`spawn-node front`, `spawn-node-edge`, `spawn-node-gw`) and the local Rust core (`spawn-core`).

- **Never TCP**: `spawn-core` must **never** bind a TCP listener for IPC or internal RPC. All local IPC travels over UNIX domain sockets.
- **Canonical Socket Path**: `$XDG_RUNTIME_DIR/spawn/core.sock` (parent directory mode `0700` owned by the service UID).
- **Atomic Bind Sequence (Rust `spawn-core`)**:
  1. Acquire an exclusive `flock` on a sibling `.lock` file in the socket directory so two restarts never race on the socket path.
  2. Bind a temporary sibling socket path.
  3. Set socket permissions to **`0600`** (`fchmod`/`chmod` before publishing).
  4. Publish the temporary socket as `core.sock` with a hard link (`link(2)` / `fs::hard_link` in `serve/ipc/mod.rs::bind_uds`; the temp name is `.core.sock.tmp.<pid>.<seq>`), then unlink the temporary name (`let _ = fs::remove_file(&tmp_path)`). The final path appears atomically with mode `0600`; a pre-existing `core.sock` makes the hard link fail with `EEXIST`, which startup maps to the fail-closed error "a socket was bound at {} during this start: not replaced" instead of replacing the live socket. `rename(2)` is not used for the publish (both names live in the same socket directory, so no cross-filesystem issue arises).
- **Mutual UID Verification (No Bearer Token over UDS)**:
  - **Dialer (Go)**: Calls `Lstat` on `core.sock` before dialing; refuses symlinks, non-sockets, wrong UID, or any group/world permission bits (`mode & 0o077 != 0`).
  - **Listener (Rust Linux)**: Checks `SO_PEERCRED` (`rustix::net::sockopt::socket_peercred`) on accepted connections and verifies `peer_uid == geteuid()`, closing mismatched connections immediately.
- **No `ActorContext` Over IPC**: IPC requests carry no database role header or `ActorContext`. PostgreSQL `by` / principal attribution is enforced strictly by the database connection's login role selected via the static Route → PG Role table (§4).
- **Least-Privilege Startup & Split Systemd Discipline**:
  - `deploy/systemd/spawn-core.service` runs `spawn serve --ipc --ipc-sock %t/spawn/core.sock --cas ...`, deriving scoped URLs for `spawn_reader`, `spawn_human`, and `spawn_node_gateway` once at startup (via `role_url`), then **dropping the owner `SPAWN_DATABASE_URL`** from the IPC server state.
  - `deploy/systemd/spawn-node-edge.service` runs `spawn-node front --serve edge --core-sock %t/spawn/core.sock --listen ${SPAWN_SERVE_ADDRESS} --web ${SPAWN_WEB_DIR}` (serving the edge HTTP/SSE front and externalized PWA assets), and `deploy/systemd/spawn-node-gw.service` runs `spawn-node front --serve node --core-sock %t/spawn/core.sock ...` (the signed node gateway).
  - `deploy/systemd/spawn-node-out.service` runs `spawn-node front --serve outbound --out-sock %t/spawn/out.sock`, holding the Jev upstream key only via `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key` (`RestartPreventExitStatus=243 78`, `SPAWN_OUT_ALLOWLIST=https://api.typesafe.ai/v1/systemone`) and exposing local unary `POST /out/v1/jev/call` on `$XDG_RUNTIME_DIR/spawn/out.sock` (`0600`). `spawn-jev`'s `validate_out_sock` checks UID/socket mode (`0600`, rejecting symlinks, foreign UIDs, and `mode & 0o077 != 0`) before dialing `SPAWN_OUT_SOCK`.
  - All Go systemd units (`spawn-node-edge.service`, `spawn-node-gw.service`, `spawn-node-out.service`) **must not** load `spawn.env` and **must have zero `*DATABASE_URL*` variables** in `os.Environ()`. `scripts/keep/credential-health.sh` permanently checks this via `go_unit_pg_isolation` and supports `unix://<socket>|<http-path>` UDS health probes (expanding `%t/` and `~/`).

---

## 2. Framing, Connection Pools & Hard Size Caps

| Rule | Value | Refusal Status |
| --- | --- | --- |
| Protocol | HTTP/1.1 over UDS | `400 bad_request` |
| Transfer encoding on requests | **Forbidden** (`Content-Length` mandatory on all non-empty bodies and all non-GET requests) | `411 length_required` |
| Max request body size | **`4 MiB` (`4_194_304` bytes)** (`MAX_IPC_BODY_BYTES`) | `413 payload_too_large` |
| Max NDJSON line size (`/ipc/v1/events`) | **`4 MiB` (`4_194_304` bytes)** — the NDJSON line reader reuses `MAX_IPC_BODY_BYTES = 4 * 1024 * 1024` defined in `serve/ipc/http.rs` and applied in `serve/ipc/events.rs` (there is no `MAX_NDJSON_LINE_BYTES` Rust symbol); the golden fixture wire key `max_ndjson_line_bytes: 4194304` and its test lock stay unchanged | Close stream with `resync` / `slow_consumer` |
| `Idempotency-Key` header | **Mandatory on every non-GET request** (`1..=256` bytes, no control characters; must equal JSON `key` when both are sent) | `400 bad_request` |
| Go UDS `IdleConnTimeout` | **`30s`** (strictly less than Rust server idle timeout **`60s`** to avoid half-closed keep-alive races) | — |
| Rust UDS stream write timeout | **`10s`** (`WRITE_TIMEOUT`) + bounded `SyncSender` channel | Drop slow consumer (`slow_consumer`) |

### 2.1 Admission Pool Sizes (Semaphores & DB Connection Pools)

To guarantee dashboard read storms or SSE catch-ups never starve node heartbeats or human writes, the compiled defaults in `crates/spawn-cli/src/serve/ipc/mod.rs` are `READS_POOL_SIZE = 6`, `WRITES_POOL_SIZE = 2`, `NODE_POOL_SIZE = 6`, `EVENTS_POOL_SIZE = 2`:

| Pool | Default Max Concurrency / Slots | Used By |
| --- | --- | --- |
| `reads` | **`6`** | All 37 canonical `GET /api/*` routes (including the Home aggregate `/api/home`, `/api/automations`, and `/api/tasks/<n>/checkpoints`) plus the out-of-table read-only `GET\|HEAD` routes `/api/features/truth`, `/api/episodes` and `/api/hardware`, the agent queue list (`GET /api/agents/<addr>/queue`), and `GET /ipc/v1/hello` (`spawn_reader`) |
| `writes` | **`2`** | All 19 canonical `POST /api/*` routes plus the agent queue mutations (`/api/agents/<addr>/queue...`, which require the human write pool) and `POST /api/agents/<addr>/events/sync`; `spawn_human` backs the eleven SQL writes (the session/mission/message/approval/attention-triage/automation/checkpoint-action writes and agent queue storage), while PG role `none` backs the five `/api/subscriptions/*` routes alongside the two feature-map routes and the read-only session side-chat route |
| `node` | **`6`** | All 7 `POST /ipc/v1/node/*` routes (`spawn_node_gateway` for the six ledger bridge endpoints; `/ipc/v1/node/cas` runs with PG role `none`) |
| `events` | **`2`** | `GET /ipc/v1/events` long-lived NDJSON upstream subscription (`spawn_reader`) |

Each default is overridden at startup by `SPAWN_SERVE_READS_POOL`, `SPAWN_SERVE_WRITES_POOL`, `SPAWN_SERVE_NODE_POOL` and `SPAWN_SERVE_EVENTS_POOL` (env-name constants `ENV_*_POOL` in the same module). Values are parsed by `parse_pool_size` as integers `>= 1`; an unset variable keeps the default, while an empty string, `0`, a negative number or a non-integer fails closed at startup before any socket binds. The startup banner prints the effective values (`serve ipc: unix://… pools reads={} writes={} node={} events={}`). The four serve-side pools total `16` slots (`6 + 2 + 6 + 2`); together with the six `SPAWN_NODE_GATEWAY_WORKERS` synchronous gateway threads (one warm DB connection each) the combined control plane stays at **<= 22 PostgreSQL connections**, safely below a 1C/1G instance configured with `max_connections = 30` — the same budget documented in [config.md](./config.md) §3.

---

## 3. Canonical Endpoints

### 3.1 `GET /ipc/v1/hello`

Liveness, schema/protocol version, and event-stream baseline probe:

```json
{
  "proto": "spawn-ipc-v1",
  "build": "<binary version or git rev>",
  "schema": 1,
  "epoch": "<boot epoch identifier>",
  "latest_id": 12345
}
```

### 3.2 `GET|POST /api/*` (56 Canonical Patterns: 37 GET + 19 POST)

Exact HTTP byte passthrough (`docs/api.md` contract preserved 1-to-1; Go `front` forwards via `httputil.ReverseProxy` over `net/http.Transport` UDS dialer):

- **37 Canonical `GET` routes** (same status, `ETag`, `Cache-Control`, JSON bytes): the `ROUTES` table in `crates/spawn-cli/src/serve.rs` defines 37 GET patterns and 19 POST patterns; the Home aggregate **`/api/home`** (added by #397), the subscription center's `/api/subscriptions` (issue #732), the authorized automations board `/api/automations` (issue #740), and `/api/tasks/<n>/checkpoints` (#736) are among them. The contract test `serve::tests::routes_match_docs_api_md` parses `docs/api.md` and asserts `(gets, posts) == (37, 19)`.
- **3 Out-of-Table Read-Only `GET|HEAD` routes**: `/api/features/truth` and `/api/episodes` (intentionally outside `routes.json` / the `docs/api.md` main tables, contract-locked in `crates/spawn-core/tests/spawn_ipc_v1.rs`) and **`/api/hardware`** (the hardware telemetry aggregate documented in `docs/api.md` and consumed by the live `#/hardware` view; dispatched directly in `serve/ipc/routes.rs::dispatch_buffered`). All three execute on the `reads` pool as `spawn_reader` via `handle_api_get`, rejecting any non-`GET`/`HEAD` method with `405 Method Not Allowed` (`Allow: GET`). The `spawn_ipc_v1.rs` out-of-table lock currently names only truth + episodes, so hardware is covered by the `docs/api.md` route contract and the IPC dispatch/405 tests.
- **19 Canonical `POST` routes** (`/api/sessions/<id>/{input,key,restart,reassign,side-chat}`, `/api/missions/<id>/{resume,pause}`, `/api/master/message`, `/api/approvals/<session_id>/act`, `/api/attention/triage`, `/api/subscriptions/{connect,discover}`, `/api/subscriptions/<id>/{verify,reauth,revoke}`, `/api/tasks/<n>/checkpoints/action`, `/api/features/{scan,associate}`, `/api/automations/act`), dispatched through `handle_api_post` on the `writes` pool with the framing-level mandatory `Idempotency-Key`; the five `/api/subscriptions/*` writes run with PG role `none` (they persist to the subscription store, not SQL) per the §2.1 `writes` row.
- **Agent runtime & queue family (out-of-table, served over UDS)**: `serve::parse_agent_route` classifies `/api/agents` (list), `/api/agents/<addr>/snapshot`, `/api/agents/<addr>/events`, `/api/agents/<addr>/events/sync` (`EventsSync`, POST), `POST /api/agents/<addr>/action`, and the queue family `/api/agents/<addr>/queue` (collection GET/POST and `…/queue/drain`) plus `/api/agents/<addr>/queue/<item>` (GET/PATCH/DELETE and POST actions `reorder`, `promote`, `requeue`); `handle_agent_ipc_route` / `handle_agent_ipc_queue_route` in `serve/ipc/routes.rs` call the same `serve` handlers as the TCP engine (including `gateway_bridge` pass-through for remote `<node>/<local>` terminals, keeping controllable external terminals interactive, `#487`/`#549`). Queue listing uses the `reader` pool; queue storage mutations and `events/sync` require the human write pool (`ipc_agent_queue_pools`, which errors "agent queue storage requires human write role pool" when it is absent). The global agent list/snapshot/events handlers are served from the Herdr discovery/screen path (`HerdrGlobalClient` or `gateway_bridge`) and take no PG-pool slot; the action handler likewise drives the Herdr global client or `gateway_bridge` directly. The agent handler caps action/sync and non-GET queue bodies at 16 KiB. Principal handling is `ipc_agent_principal`: an `x-spawn-role` value other than `owner`/`admin`, a truthy `x-spawn-viewer`, or an `sv1.` bearer yields `ReadOnlyViewer` (mutation rejected `403`), otherwise the principal is `LocalOwner` — the same authorization semantics documented for the agent endpoints in `docs/api.md`.
- **Legacy aliases (14 patterns in `ALIASES`)** are reachable over UDS through the shared `route()` fallback in `serve/ipc/routes.rs`, which uses the same `fit`/rewrite matching as the TCP `serve` engine: a legacy path is answered exactly as its canonical successor, with `Link: <canonical>; rel="successor-version"`; the first use of each spelling is logged. Aliases never alter canonical behavior.

### 3.3 `POST /ipc/v1/node/*` (Typed Node Ledger Bridge)

Typed JSON bridges backing Go `spawn-node-gw` (`:18096`) verify-then-commit steps (matching `crates/spawn-postgres/src/remote_jobs.rs`):

| Endpoint | Request Body | Purpose / PG Procedure |
| --- | --- | --- |
| `POST /ipc/v1/node/key` | `{"node_id": "<64 hex>"}` | Cached/ledger node public-key lookup (`spawn_reader` / `spawn_node_gateway` key lookup for verify-then-commit step 1) |
| `POST /ipc/v1/node/enroll` | `{"token_sha256_hex", "pubkey_b64", "boot_id", "spec_sha256", "spec"}` | `spawn_node_gw_enroll` |
| `POST /ipc/v1/node/beat` | `{"node_id", "boot_id", "seq", "beat"}` | `spawn_node_gw_beat` (heartbeat, lease fencing, up to 2 grants; note Rust generates canonical `Grant` bytes, Go signs) |
| `POST /ipc/v1/node/spec` | `{"node_id", "boot_id", "spec_sha256", "spec"}` | `spawn_node_gw_spec` |
| `POST /ipc/v1/node/result` | `{"node_id", "job_id", "lease_epoch", "result"}` | `spawn_node_gw_result` |
| `POST /ipc/v1/node/agent-events` | `{"node_id", "boot_id", "terminal", "events"}` | `spawn_node_gw_agent_events` (node-local fused `agent.observed` ingest prefixed authoritatively with `<node_name>/<terminal>`) |
| `POST /ipc/v1/node/cas` | `{"action": "register" \| "pin" \| "stat", "digest": "sha256:<64 hex>", "namespace": "artifacts", ...}` | Host-side CAS metadata/pin registration under `spawn-cas` `pins/.lock`; returns `{"status": "ok" \| "missing", ...}` |

All 7 endpoints require `Idempotency-Key` and `Content-Length <= 4 MiB` (`POST /ipc/v1/node/agent-events` enforces the stricter `256 KiB` `Limit::AgentEvents` cap and returns `413 payload_too_large`). Large artifact streaming (`GET /node/v1/artifacts/<digest>`) and raw result log files are served locally on filesystem from shared host CAS/results directories without crossing `core.sock`.

### 3.4 `GET /ipc/v1/events?after=<id>|tail=<n>` (NDJSON Event Stream)

Long-lived newline-delimited JSON upstream stream (one JSON object per `\n`-terminated line, each `<= 4 MiB`), consumed by Go `front` edge units (`>= 4096`-entry ring buffer + single-mutex client snapshot) to serve fan-out SSE `/api/stream`:

- **`ready`** (emitted first): `{"type":"ready","latest_id":<u64>,"recorded_at_ms":<i64>,"replayed":<usize>}`
- **`event`** (shape identical to `/api/events` & SSE `data:` frame):
  `{"type":"event","id":<u64>,"agent_id":<str>,"session_id":<str>,"execution_id":<str|null>,"source":<str>,"event_name":<str>,"detail":<json>,"recorded_at_ms":<i64>}`
- **`resync`** (cursor behind / ahead / reset / overflow):
  `{"type":"resync","reason":"behind"|"cursor_ahead"|"stream_reset"|"slow_consumer","after_id":<u64|null>,"latest_id":<u64|null>,"recorded_at_ms":<i64|null>}`
- **`hb`** (heartbeat every `5s` during quiet periods):
  `{"type":"hb","latest_id":<u64>,"recorded_at_ms":<i64>}`

#### Cursor & Gap Semantics

- Every cursor carries **`(id, recorded_at_ms)`**.
- **Rollback sequence skips are NOT gaps**: Aborted PostgreSQL transactions consume `spawn_events.id` sequence values without committing visible rows (`schema.sql` advisory lock serializes visible commit order). Consumers **must never** treat `next_id > prev_id + 1` as a missed event; `resync` triggers only on backward/mismatched `recorded_at_ms`, R2 backup restore reset, `after` outside retention, or `slow_consumer`.

---

## 4. Static Route → PostgreSQL Role → Pool Matrix

This table is locked by compile/unit tests (`crates/spawn-cli/src/serve.rs::ipc_route_table_covers_every_canonical_route` and `crates/spawn-core/tests/spawn_ipc_v1.rs`). Neither `owner` nor `spawn_supervisor` is ever valid in `routes.json`.

| Route Pattern(s) | Method | Pool (`Concurrency`) | PG Role | `Idempotency-Key` |
| --- | --- | --- | --- | --- |
| `/ipc/v1/hello` | `GET` | `reads` (`6`) | `spawn_reader` | Not required |
| All 37 canonical `GET /api/*` routes (`docs/api.md` `ROUTES`, incl. `/api/home`, `/api/subscriptions`, `/api/automations`, and `/api/tasks/<n>/checkpoints`) | `GET` | `reads` (`6`) | `spawn_reader` | Not required |
| `/api/features/truth`, `/api/episodes`, `/api/hardware` (out-of-table contract) | `GET` \| `HEAD` | `reads` (`6`) | `spawn_reader` | Not required (`405 Allow: GET` otherwise) |
| `/api/agents`, `/api/agents/<addr>/snapshot`, `/api/agents/<addr>/events` (global agent read family, local & bridged `<node>/<local>`) | `GET` \| `HEAD` | handler path (`HerdrGlobalClient` / `gateway_bridge`; no PG-pool slot) | – (no PG login) | Not required |
| `/ipc/v1/events` | `GET` | `events` (`2`) | `spawn_reader` | Not required |
| `/api/sessions/<id>/input` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/sessions/<id>/key` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/sessions/<id>/restart` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/sessions/<id>/reassign` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/sessions/<id>/side-chat` | `POST` | `writes` (`2`) | `none` | **Mandatory** |
| `/api/missions/<id>/resume` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/missions/<id>/pause` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/master/message` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/approvals/<session_id>/act` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/attention/triage` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/tasks/<n>/checkpoints/action` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/features/scan` | `POST` | `writes` (`2`) | `none` | **Mandatory** |
| `/api/features/associate` | `POST` | `writes` (`2`) | `none` | **Mandatory** |
| `/api/agents/<addr>/action` | `POST` | handler path (`HerdrGlobalClient` / `gateway_bridge`; no PG pool) | handler principal (`ipc_agent_principal`) | **Mandatory** (framing rule) |
| `/api/agents/<addr>/events/sync` | `POST` | `writes` (`2`, human pool) | `spawn_human` (agent event/queue storage) | **Mandatory** (framing rule) |
| `/api/agents/<addr>/queue` (collection POST, `…/queue/drain`) and `/api/agents/<addr>/queue/<item>` (GET/PATCH/DELETE; item POST `reorder`/`promote`/`requeue`) | `GET` \| `HEAD` \| `POST` \| `PATCH` \| `DELETE` | `reads` (`6`) for GET list; `writes` (`2`, human pool) for mutations | `spawn_reader` for list; `spawn_human` for queue storage | **Mandatory** on every non-GET/HEAD (framing rule) |
| `/ipc/v1/node/key` | `POST` | `node` (`6`) | `spawn_node_gateway` | **Mandatory** |
| `/ipc/v1/node/enroll` | `POST` | `node` (`6`) | `spawn_node_gateway` | **Mandatory** |
| `/ipc/v1/node/beat` | `POST` | `node` (`6`) | `spawn_node_gateway` | **Mandatory** |
| `/ipc/v1/node/spec` | `POST` | `node` (`6`) | `spawn_node_gateway` | **Mandatory** |
| `/ipc/v1/node/result` | `POST` | `node` (`6`) | `spawn_node_gateway` | **Mandatory** |
| `/ipc/v1/node/agent-events` | `POST` | `node` (`6`) | `spawn_node_gateway` | **Mandatory** |
| `/ipc/v1/node/cas` | `POST` | `node` (`6`) | `none` | **Mandatory** |

Pool numbers are the compiled defaults from `serve/ipc/mod.rs` (§2.1); the four `SPAWN_SERVE_*_POOL` overrides resize the same pools at startup. The canonical `/api/*` and `/ipc/v1/node/*` rows' identities, pool names, PG roles and idempotency flags match the code tables locked by `serve.rs::ipc_route_table_covers_every_canonical_route` and `crates/spawn-core/tests/spawn_ipc_v1.rs` against `crates/spawn-core/testdata/spawn-ipc-v1/routes.json`. The `/api/hardware` read and the agent/queue family are shared `serve` handlers whose response contracts are owned by [`docs/api.md`](./api.md); the IPC dispatcher reaches them through the direct branches and `parse_agent_route` before the `ROUTES`/`ALIASES` fallback.
