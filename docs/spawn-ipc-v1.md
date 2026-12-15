# Local IPC Protocol Contract (`spawn-ipc-v1`, Option B2)

> **Status**: Frozen Wire Contract, Live Split Deployment (Master Issue [#113](https://github.com/thinkseek/spawn/issues/113) Decision D3, Option B2 — deployed via `spawn-core.service`, `spawn-node-edge.service`, `spawn-node-gw.service`, and `spawn-node-out.service`).
> **Golden Fixtures**: [`crates/spawn-core/testdata/spawn-ipc-v1/`](../crates/spawn-core/testdata/spawn-ipc-v1/).
> **API Byte Contract**: Every `/api/*` route's response schema and status semantics remain solely owned by [`docs/api.md`](./api.md) and Rust `serve`.

## 1. Transport, Socket Lifecycle & Authentication

HTTP/1.1 over UNIX domain stream socket (`AF_UNIX`, `SOCK_STREAM`) at `$XDG_RUNTIME_DIR/spawn/core.sock` (dir `0700`; **never TCP**):

- **Atomic Bind (`serve/ipc/mod.rs::bind_uds`)**: acquire exclusive `.lock` `flock`, bind temp socket, chmod `0600`, publish via `link(2)` (`EEXIST` fails closed), unlink temp name.
- **Mutual UID Auth (No Bearer Token)**: Go dialer `Lstat`s `core.sock` (rejects symlink, non-socket, foreign UID, `mode & 0o077 != 0`); Rust checks `SO_PEERCRED` (`peer_uid == geteuid()`).
- **No `ActorContext`**: DB principal comes strictly from the static Route → PG Role matrix (§4).
- **Split Systemd Discipline**: `spawn-core.service` derives `spawn_reader`/`spawn_human`/`spawn_node_gateway` URLs and drops owner `SPAWN_DATABASE_URL`; `spawn-node-edge.service` and
  `spawn-node-gw.service` front HTTP/SSE/node gateway; `spawn-node-out.service` serves `POST /out/v1/jev/call` over `out.sock` (`0600`, `LoadCredential=typesafe.api-key`, validated by
  `spawn-jev::validate_out_sock`). Go units never load `spawn.env` or `*DATABASE_URL*` (enforced by `scripts/keep/credential-health.sh::go_unit_pg_isolation`).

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
| `writes` | **`2`** | All 15 canonical `POST /api/*` routes plus the agent queue mutations (`/api/agents/<addr>/queue...`, which require the human write pool) and `POST /api/agents/<addr>/events/sync`; `spawn_human` backs the eleven SQL writes (the session/mission/message/approval/attention-triage/automation/checkpoint-action writes and agent queue storage), while PG role `none` backs the two feature-map routes, the read-only session side-chat route, and the node guardian ensure bridge route |
| `node` | **`6`** | All 7 `POST /ipc/v1/node/*` routes (`spawn_node_gateway` for the six ledger bridge endpoints; `/ipc/v1/node/cas` runs with PG role `none`) |
| `events` | **`2`** | `GET /ipc/v1/events` long-lived NDJSON upstream subscription (`spawn_reader`) |

`SPAWN_SERVE_{READS,WRITES,NODE,EVENTS}_POOL` override defaults (`>= 1`, fail closed). With 6 `SPAWN_NODE_GATEWAY_WORKERS`, total PG connections stay `<= 22` ([config.md](./config.md) §3).

## 3. Canonical Endpoints

### 3.1 `GET /ipc/v1/hello`

```json
{"proto":"spawn-ipc-v1","build":"<ver|rev>","schema":1,"epoch":"<boot>","latest_id":12345}
```

### 3.2 `GET|POST /api/*` (52 Canonical Patterns: 37 GET + 15 POST)

Exact byte passthrough of `docs/api.md` via Go `httputil.ReverseProxy` over UDS:

- **37 GET + 15 POST** canonical routes in `serve.rs::ROUTES` (locked by `routes_match_docs_api_md`), plus **3 out-of-table `GET|HEAD`** routes (`/api/features/truth`, `/api/episodes`, `/api/hardware`
  on `reads` pool; non-GET/HEAD → `405 Allow: GET`), **14 legacy aliases** (`Link: <canonical>; rel="successor-version"`), and the **agent/queue family** (`/api/agents*`, `/api/agents/<addr>/queue*`;
  16 KiB body cap; `ipc_agent_principal` maps non-owner/viewer/`sv1.` to `ReadOnlyViewer` `403`, queue mutations require `spawn_human`).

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

Cursors carry `(id, recorded_at_ms)`. Aborted PG txns skip `id` values without creating gaps; `resync` triggers only on backward/mismatched `recorded_at_ms`, backup-restore reset, out-of-retention
`after`, or `slow_consumer`.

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
| `/api/automations/act` | `POST` | `writes` (`2`) | `spawn_human` | **Mandatory** |
| `/api/nodes/<name>/guardian/ensure` | `POST` | `writes` (`2`) | `none` | **Mandatory** |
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
