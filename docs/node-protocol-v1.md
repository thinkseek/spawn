# spawn-node v1 protocol (sections 2–3)

Wire between a node daemon and `crates/spawn-node-gateway` (§2 transport/trust, §3 verbs). Bytes are pinned by `crates/spawn-node-proto` and its shared Rust/Go golden fixtures
(`crates/spawn-node-proto/testdata/node-protocol-v1/`); fixtures win on disagreement. No JSON canonicalization: signatures cover exact bytes sent.

## 2. Transport and trust

### 2.1 Route

Listens on `SPAWN_NODE_GATEWAY_LISTEN` (`127.0.0.1:18096`). `--public-prefix` / `SPAWN_NODE_GATEWAY_PUBLIC_PREFIX` strips a whole path prefix first (mismatch → `400 bad_request`); signatures cover
the stripped target.

| Method | Target | Signed body | Body cap |
| --- | --- | --- | --- |
| `POST` | `/node/v1/enroll` | whole body (seq must be 0) | 64 KiB + 1 KiB |
| `POST` | `/node/v1/heartbeat` | whole body | 4096 B |
| `POST` | `/node/v1/spec` | whole body | 64 KiB |
| `POST` | `/node/v1/agent-events` | whole body | 256 KiB |
| `POST` | `/node/v1/jobs/<job_id>/result` | the metadata line (without its `\n`) | 256 KiB + 1 + 32 MiB |
| `GET` | `/node/v1/artifacts/<algo>:<64 hex>` | empty | 0 |
| `GET` | `/node/v1/registry-manifest` | empty | 0 |

Gateway uses restricted PG login `spawn_node_gateway_<db>` (`SPAWN_NODE_GATEWAY_DATABASE_URL`; callable only on `spawn_node_gw_{enroll,beat,spec,result,result_preflight,agent_events}`, zero table
access, `statement_timeout=5s`, `lock_timeout=4s`, `idle_in_transaction_session_timeout=5s`).

### 2.2 Request envelope

Five headers (each once):

| Header | Value |
| --- | --- |
| `Spawn-Node-Id` | 64 lowercase hex: SHA-256 of the node's raw Ed25519 public key |
| `Spawn-Node-Boot` | 32 lowercase hex; the first 16 digits are the node's persistent boot counter |
| `Spawn-Node-Seq` | decimal, strictly increasing within a boot; `0` for enroll and only for enroll |
| `Spawn-Node-Ts` | decimal Unix ms: the node's clock plus its learned offset |
| `Spawn-Node-Sig` | strict unpadded base64url of the 64-byte Ed25519 signature |

Structural rules checked before signature (`400 bad_request`, except result over cap → `413 too_large`): known route & exact `GET`/`POST`; raw target matches
`^/node/v1/[A-Za-z0-9._:/-]{1,220}(\?[A-Za-z0-9._=&-]{1,200})?$` (no `%`, `//`, `.`, `..`); unsigned canonical decimals `< 2^53`; strict unpadded base64url; POST requires one `Content-Length` and no
`Transfer-Encoding` (checked before reading body); strict UTF-8 JSON (no BOM, no duplicate keys, integers `< 2^53`).

Signing input (8 `\n`-terminated ASCII lines; GET body hash = empty SHA-256 `e3b0c442...b855`):
`spawn-node-req-v1\n<METHOD>\n<stripped_target>\n<node_id>\n<boot_id>\n<seq>\n<ts_ms>\n<sha256_hex(signed_body)>\n`

### 2.3 Response signature

Every gateway response is signed (`Spawn-Primary-Key`, `Spawn-Primary-Sig`, `Cache-Control: no-store, no-transform`) except artifact bodies (`GET /node/v1/artifacts/...` `200`/`206`/`416`, §3.6).
7 `\n`-terminated lines: `spawn-node-resp-v1\n<status>\n<node_id>\n<boot_id>\n<seq>\n<server_time_ms>\n<sha256_hex(body)>\n`. Body JSON carries matching `server_time_ms` (sole clock source);
malformed request headers bind `""` (or `0` for `seq`). Unsigned/bad-sig responses fail transport with no state change.

### 2.4 Refusals

The body is `{"v":1,"error":"<error>","server_time_ms":N}`, signed (`refusals.json` holds one golden row per line of this table).

| Status | `error` | When | Daemon |
| --- | --- | --- | --- |
| 400 | `bad_request` | malformed target, header, `Content-Length` or body; over a cap (not a result); a cell the gateway does not serve; a token pinning another primary; a log that does not match its metadata | log; never resend the same bytes |
| 401 | `bad_signature` | the signature does not verify | full-jitter backoff |
| 401 | `unknown_node` | not enrolled; at enroll: a token that is unknown, used or expired (`bad_token`), or a key another node holds (`key_in_use`) | backoff |
| 401 | `revoked` | the owner revoked the node | stop every job, exit 78, no restart loop |
| 409 | `clock_skew` | `\|ts_ms − server_time_ms\| > 120 000` | `offset = server_time_ms − local_now`; retry once at once |
| 409 | `replay` | heartbeat `seq ≤` the stored one | `seq = max(seq, local) + 1`; retry |
| 409 | `stale_boot` | a higher boot counter was seen for this key | exit non-zero (another process owns the identity) |
| 409 | `beat_first` | the gateway holds no key (or not this boot) for the node; the ledger has another boot | heartbeat now, then retry |
| 409 | `lease_fenced` | a result past grace, an epoch that moved, or another result already stored for that epoch | keep `results/<job>.<epoch>/` until GC and stop advertising it |
| 413 | `too_large` | result metadata over 256 KiB or log over 32 MiB | truncate per section 3.5 and resend |
| 429 | `busy` | pacing (section 2.6); a second upload of the same result at once | backoff |
| 503 | `busy` | PostgreSQL unreachable or failing; a `registry-manifest.json` that is not a manifest | backoff |

Outside the table, a missing artifact or manifest is a signed `404 {"v":1,"error":"not_found",...}`. An artifact range that starts past the end is a `416` with `Content-Range: bytes */<len>` and an empty body. Like every artifact answer it is **unsigned**: it says nothing a node acts on beyond "fetch the whole file".

Every signed `503 busy` protocol refusal additionally carries the diagnostic `X-Spawn-Unavailable-Reason` header with one of `pool_busy` (checked-out saturation after the busy retries), `connect_settle` (cold-connect settle cap), `connector_error` (connector establishment failure after its retries), `query_timeout` (heartbeat statement/lock timeout after retries), `query_error` (other ledger/query failure), `upgrade_admission_busy` (terminal-bridge upgrade replay table saturated), or `unavailable` (other gateway-local storage/spool failure). The signed JSON body stays `{"v":1,"error":"busy","server_time_ms":N}` for every code, so signature verification and the server-error fingerprint are unchanged; the header is diagnostic only and is not part of the signed body.

That header is scoped to the signed protocol refusals above. Other gateway `503` answers are unsigned and do not carry it: the HTTP worker-backlog overload in `crates/spawn-node-gateway/src/http.rs::write_overload_503` answers `{"error":"service unavailable"}` with `Connection: close` (the accept/overload implementation is shared: `http::spawn_cutting_early` runs the accept loop and `write_overload_503` for both the gateway (`http::spawn`) and loopback admin (`admin::spawn_with`) listeners, but each call creates its own bounded `sync_channel` — gateway capacity `max(1024, workers × 256)` = `16384` at the default 64 workers (`SPAWN_NODE_GATEWAY_WORKERS`), loopback admin capacity `max(1024, 16 × 256)` = `4096` at `admin::WORKERS = 16`); the loopback admin terminal routes (`/internal/v1/terminals*`) answer `{"error":"terminal_busy"}`, `{"error":"terminal_bridge_unavailable"}`, or `{"error":"io"}`; and terminal-bridge RPC errors relayed by those routes use `{"error":"<message>","kind":"<kind>"}`, with `kind` `busy` for `bridge request waiter capacity exceeded` and `max concurrent streams exceeded`, `unavailable` for `node {node_name} bridge session closed`, `node bridge is draining`, and `node {node_name} is not connected to terminal bridge`, and `runtime_unavailable` for `runtime ledger unavailable`. Those gateway-synthesized errors are HTTP-envelope-only: they are not serialized as structured `BridgeRpcError` frames on the node-facing `/node/v1/terminal-bridge` socket. The structured `error` object inside node→gateway `rpc_resp`/`snapshot_resp`/`attach_ready` WebSocket frames and the gateway's own `attach_close`/`mcp.response` error strings are documented in §3.8.

#### Order of checks

1. Prefix, target/route, 5 headers, seq 0 enroll-only, `Content-Length` (`400`/`413`, before body read) → 2. Pacing (`429`) → 3. Clock (`409 clock_skew`) → 4. Strict JSON (`400`) →
5. Key cache (120 s TTL, 4096 entries; bad sig → `401`, 0 DB calls) → 6. Single-tx `spawn_node_gw_*` **verify-then-commit** (rollback + `401` on bad sig; fill on ok; evict `revoked`/`unknown_node`).

### 2.5 Enrollment and key pinning

One-time token (`<= 10m`, stored as SHA-256 via `spawn_node_enroll_token`): `sne1.<b64u 32B rand>.<b64u 16B SHA-256(primary_pub)>`. `POST /node/v1/enroll` (`seq=0`) checks primary pin & served cell
(`SPAWN_NODE_GATEWAY_CELLS`, default `c0`), verifies proof-of-possession vs `pubkey`/`Spawn-Node-Id` (0 DB calls), hashes `spec` (`spec_sha256`), calls `spawn_node_gw_enroll` (fences old key),
and returns signed `200 {"v":1,"server_time_ms":N,"primary_pubkey":"<b64u>"}`. Primary key lives at `SPAWN_NODE_GATEWAY_KEY_FILE` (PKCS#8 Ed25519 `0600`, auto-created if absent).

### 2.6 Heartbeat and pacing

Token buckets per source IP (last `X-Forwarded-For` behind loopback proxy) and `node_id`: 20 req/10s API, 200 req/10s artifacts/manifest (`429 busy`). `next_beat_ms = 5000` (coalesce < 500ms).
Failover policy (`spawn_node_failover_policy` row 1; defaults `30s` lost / `30s` `lease_ttl_s` / `30s` grace → ~60s MTTR) renews active `leases` and extends `lease_results_pending` `grace_until_ms`
up to `max(grace_ms, 180_000)` ms past `lease_expires_ms`. Outages `> lease_ttl_s` cause `self_fenced`.

对 `result_pending`，PG 时钟超过 `grace_until_ms` 后，即使清扫尚未推进 epoch，待传心跳也返回 `fenced`，不能再延长宽限期。结果预检、最终提交、CAS 授权和 checkpoint 同时失效。此前已提交的相同结果仍可幂等重试。

## 3. The verbs

### 3.1 Heartbeat

Request (`<= 4096 B`; drops `phase`/`elapsed_s`, then `guardian.screen_preview`, then `guardian.candidates`, then `disks`/`root_disk_misuse`/`local_quotas`, then `guardian.activity`/`guardian.last_error` to fit): `v`, `cell_id`, `state` (`idle|active|draining`), `spec_sha256`, `capacities`, `tmpfs_budget_mb`, optional `scratch_budget_mb`, `leases`, `lease_results_pending`,
`warm_bases` (`<= 4`), optional `load1_milli`, optional `cpu_pct_tenths` (`0..=1000`, true host CPU busy utilization in tenths of a percent), `power`, `build_sha` (7–64 hex), `node_version`, `unready_reasons` (sorted distinct, `draining` only), `mem_total_bytes`/`mem_avail_bytes`/`ephemeral_ram_budget_bytes` (all or none), `disks` (`<= 8`), `root_disk_misuse`, `edge`, optional `upgrade` ([§3.1.1](#node-auto-upgrade-offer-and-progress-issue-350)), optional `guardian` (`GuardianBeat`, `v0.1.30+` / failover `v0.1.73+` / preview `v0.1.79+`: `{enabled, state, mode?, agent_id?, session_id?, terminal_local?, engine?, model?, primary_engine?, primary_model?, fallback?, fallback_reason?, switches?, pool_size? <= 16, healthy_candidates? <= pool_size, candidates? <= 8, pid?, restarts, last_error? <= 256 B, activity? <= 120 chars, screen_preview? <= 8 lines × <= 96 chars, updated_at_ms?}`; `state` ∈ `live|starting|restarting|degraded|disabled|standby` [legacy `running|idle|recovering|stopped|error` accepted]; `fallback_reason` ∈ `api_error|rate_limited|quota_exhausted|auth_error|launch_failed|process_crashed`, allowed only when `fallback=true` or `state=degraded`), optional `gate_toolchain` ([§3.1.2](#gate-toolchain-auto-push-and-failure-recovery)), and optional `local_quotas` (`<= 8` zero-secret per-profile local CLI quota summaries: `{engine, profile, family, remaining_pct?, five_hour_pct?, weekly_pct?, disabled?, reset_at_ms?, five_hour_reset_at_ms?, weekly_reset_at_ms?, account_fp?, account_label?, probed_at_ms}`).

Signed `200`: `v`, `server_time_ms`, `next_beat_ms`, `lease_ttl_s`, `need_spec`, `need_sync`, `renewed`, `fenced`, `acked_results`, `grants` (`<= 2`), `drain`, optional `release`
([§3.1.1](#node-auto-upgrade-offer-and-progress-issue-350)), optional `features` (e.g. `features["usage-report"] = 1`, [§3.7](#37-remote-agent-observations-post-nodev1agent-events)), and optional `gate_toolchain` ([§3.1.2](#gate-toolchain-auto-push-and-failure-recovery)).
New boot fences old boot leases; unconfirmed missing granted leases return as `grant_lost` (refunded), while previously confirmed missing leases fence as `lease_dropped` (not refunded); held leases whose grace already expired or whose job is already `completed` are returned in `fenced`.

#### Grants

Wire: `{"grant":"<b64u bytes>","sig":"<b64u>"}` (`<= 32 KiB`), signed over `spawn-node-grant-v1\n<sha256_hex(grant_bytes)>\n`. Contains `v`, `job_id`, `lease_epoch`, `node_id`, `kind`
(`gate|build|de_batch|agent`; `gate_shadow` → `gate`), `expires_ms`, `attempt`, `cost`, `timeout_s`, `inputs`, `env`, `requires`, `artifact_urls`. Node rejects wrong node, expired grants, or
node-owned env (`PATH`, `HOME`, `TMPDIR`, `CARGO_HOME`, `RUSTUP_HOME`, `SPAWN_TEST_DATABASE_URL`, `SPAWN_GATE_PG_IMAGE`, `SPAWN_GATE_PG_BIN`). Unbuildable grants drop locally and return on next beat.

#### Node auto-upgrade offer and progress (Issue #350)

Owner-only `spawn node release <tag>|off` writes singleton `spawn_node_release` (`seq` monotonic, `tag` `^v?[A-Za-z0-9._-]{1,64}$`, `build_sha`, `assets` `<= 16` platform digests staged in
`SPAWN_NODE_ARTIFACTS` and GC-protected). `spawn_node_gw_beat` emits optional `release` (omitted when none) only if: (1) active release has node's `spawn_node_platform` (`linux/amd64`, `linux/arm64`,
`darwin/arm64`), (2) `build_sha` differs under `spawn_build_sha_same` prefix match, (3) zero nodes report `upgrade.state = "upgrading"`, (4) `rolled_back = false` on `spawn_node_release` (persisted on any matching `rolled_back` beat so a node restart cannot clear the halt) and zero nodes report `rolled_back` for this `seq`.

Optional beat `upgrade`: `{"seq": 1..2^53-1, "state": "upgrading"|"rolled_back", "build_sha": "<7-64 hex>", "reason"?: "fetch_failed"|"verify_failed"|"crash_loop"|"no_beat"}` (`reason` required on
`rolled_back`; malformed blocks dropped). Rollout verdict wording: `current`, `upgrading to <tag>`, `rolled back from <tag>: <reason>`, `behind` (stale seqs do not override active release).

#### Gate toolchain auto-push and failure recovery

Owner-only `spawn node toolchain set --manifest <path>` / `off` arms or disarms singleton `spawn_node_gate_toolchain` (`seq` monotonic, `version`, `assets` mapping canonical `spawn_node_platform` to `{url, sha256, size}`, per-node `backoff` map reset on every arm).

- **Optional beat `gate_toolchain` (`GateToolchainBeat`, omitted by `<= v0.1.35` nodes)**: `{"version"?, "sha256"?, "state": "ready"|"syncing"|"failed", "seq"?: 1..2^53-1, "probe_sha256"?, "reason"?: "download_failed"|"hash_mismatch"|"extract_failed"|"probe_failed"|"drift_detected", "attempts": 0..10000}` (`reason` required when `state = "failed"`).
- **Optional ack `gate_toolchain` (`GateToolchainOffer`, omitted when none)**: `{"seq": 1..2^53-1, "version", "url" (http/https <= 512 B), "sha256" (64 hex), "size": 1..4 GiB}`.
- **Auto-push & failure recovery (`spawn_node_gw_beat`)**: Evaluated only for gate-capable nodes (`capacities_total.gate_sandbox > 0`) whose `spawn_node_platform` matches an armed asset. A node is **healthy-current** when `state = "ready"`, `version` and `sha256` match the armed target, and `unready_reasons` excludes `gate_toolchain_unhealthy` and `executor_missing`; healthy-current beats clear `backoff[node_id]`, emit `node.gate_toolchain_ready` on transition, and omit the offer. Active `syncing` beats with matching `seq` suppress re-offers for a 10-minute TTL (re-offering if stuck). Only `failed` beats with a matching `seq` count toward the armed target. For each distinct failure, the gateway increments per-node `attempts`, emits `node.gate_toolchain_failed`, and applies capped exponential backoff (`30s -> 60s -> 2m -> 4m -> 8m -> 16m -> 30m`). The gateway re-offers the target once `next_offer_ms` elapses. Failures with a stale `seq` or no `seq` before the first offer do not delay a newly armed target. Active gate nodes failing with `attempts >= 3` fire alert `gate_toolchain_unhealthy` (auto-clearing when `state = "ready"`).

### 3.2 Backoff and timeouts

Backoff refusals (§2.4) and transport/sig failures use **Full Jitter** `[0, min(cap, base * 2^n))` (`429`/`503` both keep the signed body `error:"busy"`; the signed `503 busy` protocol refusals carry `X-Spawn-Unavailable-Reason`, see §2.4 — unsigned gateway `503` surfaces do not, see the note there). Gateway worker timeouts (`SPAWN_NODE_GATEWAY_WORKERS`, default 64); the accept-channel capacity is `max(1024, workers × 256)` (`16384` at 64 workers), and a full channel is answered by the unsigned `503` worker-backlog overload described in §2.4:

| Wait | Bound |
| --- | --- |
| a kept-alive connection idle between requests (or before the first) | 65 s, then closed |
| a request head, from its first byte | 10 s in all (and at most 16 KiB, 64 headers), then closed |
| a request body | 10 s + its length at 256 KiB/s (a full 32 MiB result: about 138 s); no single read waits over 15 s |
| a refused body still arriving | after the signed refusal is written and the write side shut, at most 4 MiB or 2 s more is read and discarded, then the connection closes. A client still writing (Go's `net/http`) reads the refusal instead of `broken pipe` |
| a client not reading its answer | 60 s per write |
| one ledger call | the login's `statement_timeout` 5 s, `lock_timeout` 4 s; after taking/binding its listener and before serving, the gateway concurrently warms up to `SPAWN_NODE_GATEWAY_DB_POOL` (default 6) connections under a fixed 20 s budget — zero established exits 1 (systemd `Restart=always` retries), partial warm-up logs `<established>/<capacity> connection(s) ready before serving` and continues with the remaining slots connected lazily; a request that finds the pool full while slots are still connecting waits for the connectors to settle for at most 15 s (above libpq's 5 s `connect_timeout`) without spending the acquire budget, and settle expiry is the non-busy `connect: database pool connector did not settle…` error (`connect_settle`, not retried); genuine checked-out saturation consumes the per-attempt `SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS` (default 5000 ms) wait and, after up to two busy retries with jittered backoff, returns the retryable `busy: database pool acquire timed out…` error (`pool_busy`); connector establishment failures (refused, connect timeout, startup failure) receive up to two further attempts with jittered backoff (`connector_error` if exhausted); busy and connector retries share a fixed 15 s recovery budget — the budget bounds retry scheduling and caps each saturation wait to the remaining time, but does not interrupt an in-flight connector (libpq's 5 s `connect_timeout`) or cold-connect settle wait (up to 15 s), either of which can overrun the budget by its own cap; the heartbeat ledger call additionally retries only timeout-class cancellations (SQLSTATE `57014` `statement_timeout` / `55P03` `lock_timeout`) up to twice on the same checked-out connection within the same 15 s deadline, holding the per-node auth stripe across the retry without re-acquiring the pool, and ends as `query_timeout`; any other ledger/query error ends as `query_error`; every failure still answers the signed `503 busy` refusal at the HTTP boundary, tagged `X-Spawn-Unavailable-Reason` with the code in §2.4 |

### 3.3 Spec

`POST /node/v1/spec` (`<= 64 KiB`) sends `v`, `name`, `cell_id`, `labels`, `resources_total`, `capacities_total`, `tmpfs_budget_mb`, optional `gate_cap_mb` (effective per-gate L0 mount ceiling in MiB), optional `l0_headroom_mb` (per-gate host headroom slice in MiB, default `4096`), `holds`, optional `versions`. Gateway computes `spec_sha256`;
requires current boot (`409 beat_first`). Label `availability:intermittent` (#622) marks `always_on: false` without changing scheduling.

### 3.4 Holds and scheduling

`spec.holds` / `job.requires` cover `registry` (`tree_sha256_v1`), `web_lock`, `toolchain`, `pg`. Grants require `requires <@ holds` (else `need_sync`), healthy non-draining node, priority/age
order, capacity/tmpfs fit (L0 gate placement also enforces mounted usable `tmpfs_mb` `<= spec.gate_cap_mb` when advertised, preventing silent truncation), and `SKIP LOCKED`. Gate inputs are **delta-first**: `baseline_bundle` is omitted when `warm_bases` holds the base (`needs_baseline: false`).

### 3.5 Result framing

`POST /node/v1/jobs/<job_id>/result`: metadata JSON line (`<= 256 KiB`, signed without `\n`; includes optional `tmpfs_peak_mb` measured by the L0 watchdog or L1 slot scan before cleanup) + `\n` + raw log (`<= 32 MiB`, bound by `log_sha256`, truncated to first 4 MiB + tail per stream with
`truncated: true`).

1. Read line (`413`/`400`), verify cached boot key (`409 beat_first`, `401`), check `job_id`, `log_bytes <= 32 MiB`, and reject `\u0000` (`400`).
2. Under in-flight claim, `spawn_node_gw_result_preflight` returns `acked` (`200`) or `fenced` (`409`) using zero spool, verifies body on `conflict` (`400`/`409`), or continues on `accept`.
3. Stream log to `SPAWN_NODE_RESULTS/<job>.<epoch>/log.part` (hash+count; `400` on mismatch), sync & rename `log` then `meta.json` before ledger call.
4. `spawn_node_gw_result` rechecks the deadline and commits `result_sha256` at exact `lease_epoch` (`200` on match/idempotent replay, `409 lease_fenced` + cleanup if moved or past grace).

### 3.6 Artifacts and the registry manifest

`GET /node/v1/artifacts/sha256:<hex>` serves `SPAWN_NODE_ARTIFACTS/sha256/<2 hex>/<hex>` (cached boot key + sig, 0 DB calls; single `bytes` range → `206`, past-end → `416`, unsigned body verified
by hash; `blake3:` → `400`). `GET /node/v1/registry-manifest` returns **signed JSON** (`v: 1`, `server_time_ms`) from `registry-manifest.json` (`<= 1 MiB`, `registry` + `pack`; missing → `404`,
corrupt → `503 busy`).

### 3.7 Remote agent observations (`POST /node/v1/agent-events`)

`POST /node/v1/agent-events` (at most 256 KiB; strictly bounded to 200 events per request) pushes locally fused `agent.observed` events from a `spawn-node` host into `spawn_events`:

- Request body (`NodeAgentEventsPush`): `{"v":1,"cell_id":"...","terminal":"<local>","fidelity?":"...","latest_key?":"...","events":[{"source_event_id":"...","kind":{"name":"agent.observed","detail":{...}}}]}`.
- `terminal` must match `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$` (`'/'`, `'\\'`, `'..'`, Unicode whitespace/controls, and bidi overrides are rejected with `400 bad_request`).
- Both the gateway and the local UDS bridge (`/ipc/v1/node/agent-events`, also capped at 256 KiB) run `redact_event` before passing payloads to `spawn_node_gw_agent_events`.
- The ledger verifies the active boot, authoritatively prepends `<node_name>/<terminal>`, strips any client-supplied `managed_session_id`, and deduplicates per `(session_id, 'observer', source_event_id)`. Drained nodes remain allowed to flush trailing terminal observations while new job grants are paused.
- **Usage-source report (`event_kind: "usage_report"`, spawn#731).** An optional extension beside the six-member `model_usage` event, never a change to it: the cost message keeps exactly `message_id`, `model` and the four counts, so a parser that knows only it never sees an extra member, and a parser that does not know `usage_report` stores the entry (it is an ordinary `agent.observed` event) while `model_usage`'s reader skips it. A node advertises `versions["usage-report"] = "1"` in its spec when it can emit one, and emits it only while the heartbeat answer's `features` map advertises `usage-report`. Its `metadata` is `{attempt, source, reason?, requested_model?, reported_model?, account?, fault?, quota_reset_at_ms?, sampled_at_ms}`: `source` is `native_session` (the engine's own session was read and its usage entries sent) or `unavailable` with a closed `reason` (`no_native_usage` for an engine with no native usage this node reads, `transcript_unreadable`, `transcript_empty`, `not_delivered`, `no_engine`); `attempt` is the grant's attempt; `requested_model` is the grant's model and `reported_model` the one the engine named; `account` is **only** the redacted pool identity `keep:<16 hex>` (a digest of the Keep entry id, never the id, a credential or an account's plaintext); `fault` is one of `rate_limited`, `quota_exhausted`, `auth_failure`, `unknown_exit`; `quota_reset_at_ms` appears only for `quota_exhausted`, only when its source named the wait explicitly (never a default) and only after `sampled_at_ms`. The gateway normalizes the report to those closed members and drops anything else: a malformed report never refuses the batch beside it. The report's key is stable per attempt (`n:<boot8>:<terminal>:usage-report:<attempt>`), so duplicate delivery and a re-send deduplicate.

### 3.8 Persistent terminal bridge (`GET /node/v1/terminal-bridge`) and loopback admin relay (`/internal/v1/terminals*`)

`GET /node/v1/terminal-bridge` upgrades an already-beaten node's connection to an RFC 6455 WebSocket (`Sec-WebSocket-Protocol: spawn-node-bridge.v1`):

- **Auth & key cache (zero DB calls):** Requires the five `Spawn-Node-*` request headers signed over `EMPTY_SHA256`, matching the active `(node_id, boot_id)` cached from `beat` with an authenticated `node_name` (`409 beat_first` on miss, `401` on bad signature, `400` on missing WebSocket headers). Upgrade `seq` must strictly increase within `(node_id, boot_id)` (`409 replay` otherwise). The `101 Switching Protocols` response headers carry `Spawn-Server-Time-Ms`, `Spawn-Primary-Key`, and `Spawn-Primary-Sig` signed over `EMPTY_SHA256`.
- **Node identity stamping & activity:** `spawn-node` sends only safe unprefixed `local` terminal identifiers (`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`, no `".."`) plus optional `NodeTerminalSummary.current_activity` (`<= 120` chars, NUL-free) and optional `NodeTerminalSummary.screen_preview` (`v0.1.31+`, `<= 8` plain-text tail lines, each `<= 120` chars and NUL-free; omitted by older nodes and deserialized as `None` for silent semantic presence inference). Background `terminal.read` polls on both `spawn-node` (`v0.1.43+`) and `spawn-host` MUST pass `"lines": 0` (visible screen only) so full-screen alt-screen TUIs never trigger `herdr-core::stitch()` input lockups or full-screen repaints. The gateway and `spawn-serve` authoritatively stamp `<node_name>/<local>` and drop stale inventories past `INVENTORY_TTL_SECS` (30 s) or upon node revocation/disconnection.
- **Control & binary multiplexing:** WebSocket text messages carry strict float-free JSON [`BridgeFrame`](../crates/spawn-node-proto/src/terminal_bridge.rs) messages (`inventory`, `snapshot_req`/`snapshot_resp`, `rpc_req`/`rpc_resp` over allowlisted `BridgeRpcCommand` methods `terminal.send` / `terminal.keys` / `terminal.interrupt` / `terminal.wait` / `terminal.respond` / `guardian.ensure`, `attach_open` with optional `mode` `"observe"` | `"interactive"` defaulting to `"observe"`, `attach_ready`, `attach_credit`, `attach_close`, `ping`/`pong`). `guardian.ensure` (`BridgeRpcCommand::EnsureGuardian {}`) targets reserved node-local `_guardian` (`GUARDIAN_RPC_LOCAL`) and returns `BridgeRpcResult::EnsureGuardian { terminal, status, engine?, model?, fallback?, fallback_reason? }`, wired end-to-end from `POST /api/nodes/<name>/guardian/ensure`. WebSocket binary frames carry compact `[ver=1][stream_id_len][stream_id][wire_type][payload]` packets so VT bytes, `WIRE_CREDIT`, `WIRE_CLOSE`, and — in `interactive` mode (`MAX_ATTACH_INPUT_PAYLOAD = 64 KiB`, `#558`) — client `WIRE_DATA` (`<= 64 KiB`) and `WIRE_RESIZE` (4-byte `u16le cols,rows`) cross with zero base64 overhead (observe relays reject `WIRE_DATA`/`WIRE_RESIZE` with a policy close and run `observe: true` with zero `SIGWINCH`).
- **Loopback admin bridge (`/internal/v1/terminals*`):** Authenticated with the same bearer token over loopback `SPAWN_NODE_GATEWAY_ADMIN_URL` + `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE` (and routed identically across `/api/agents*` HTTP, UDS IPC, and `spawn agent` CLI while keeping controllable external terminals interactive, `#549` / `#558`):
  - `GET /internal/v1/terminals?scope=spawn_managed_only|all`
  - `GET /internal/v1/terminals/<node>/<local>/snapshot?scope=...`
  - `POST /internal/v1/terminals/<node>/<local>/rpc` (`AdminRpcBody`: `scope` + allowlisted `BridgeRpcCommand`)
  - `GET /internal/v1/terminals/<node>/<local>/attach?scope=...&cols=...&rows=...&mode=observe|interactive` (`Upgrade: spawn-herdr-relay.v1`; `mode` defaults to `observe`, and `scope=spawn_managed_only` + `mode=interactive` fails closed with `403 forbidden_interactive_scope`), preparing `AttachReady` before `101` and relaying channel-1 `herdr-core` wire frames (`WIRE_DATA`, `WIRE_CREDIT`, `WIRE_CLOSE`, `WIRE_RESIZE`) to `spawn-serve`.
- **Error payloads on the node bridge socket:** error detail travels in unsigned UTF-8 JSON text frames (no `Spawn-*` signature and no `X-Spawn-Unavailable-Reason` header; that header belongs only to the signed HTTP refusals in §2.4). The structured error type is [`BridgeRpcError`](../crates/spawn-node-proto/src/terminal_bridge.rs), `{"status":400..=599,"kind":"<non-empty machine kind>","message":"<NUL-free diagnostic>"}`, where `status` is the suggested HTTP status for the loopback admin relay. The node sends it inside node→gateway response frames; success and error are mutually exclusive and unknown fields are rejected:
  - `{"kind":"rpc_resp","id":"<id>","error":{...}}` — `result` is omitted on error;
  - `{"kind":"snapshot_resp","id":"<id>","error":{...}}` — `snapshot` is omitted on error;
  - `{"kind":"attach_ready","stream_id":"<id>","resize_notifications":false,"error":{...}}` — `error` is omitted on success, and `resize_notifications` is always serialized.

  `BridgeRpcError::validate` checks only the `status` range, non-empty `kind`, and NUL-free `kind`/`message`; the whole frame is capped at `MAX_BRIDGE_WS_PAYLOAD` (256 KiB), so node-emitted `kind` values are not a closed gateway enum. The gateway relays a valid error to the admin HTTP routes as `{"error":"<message>","kind":"<kind>"}` with its embedded `status` (the HTTP mapper falls back to `502` outside `400..=599`). A frame that fails strict parsing/validation closes the session (RFC 6455 `1001` close when still open and authorized) without an error JSON frame. The gateway-synthesized `busy`/`unavailable`/`runtime_unavailable` errors listed in §2.4 (session closed, draining, disconnected, waiter capacity, runtime ledger) are returned on the admin HTTP routes only and are not sent as structured `BridgeRpcError` frames here; some of the same conditions additionally surface as the plain `attach_close` reason strings and `mcp.response` error strings listed below, but never with the `{"status","kind","message"}` object.

  The gateway itself emits error detail on this socket in two shapes, neither with a `kind` object:
  - `attach_close`: `{"kind":"attach_close","stream_id":"<id>","reason":"<text>"}` (`reason` optional, ≤256 bytes; text relayed from the admin relay is truncated to 200 characters). Stable gateway-emitted `reason` strings: `admin handshake aborted before upgrade`, `prepare_attach timed out`, `attach_open failed`, `mismatched attach_ready response`, `failed to set admin relay non-blocking`, `node bridge session unavailable`, `caller timed out`, `pending relay buffer exceeded`, `relay backpressure exceeded`, `max concurrent streams exceeded`, `pending relay buffer overflow`, `invalid admin relay frame`, `invalid admin credit frame`, `interactive input frame exceeds 64 KiB`, `invalid admin resize frame`, `invalid upstream binary bridge frame`, `upstream input/resize rejected on observe-only attach`, `unsupported upstream frame from admin relay`, `admin relay closed`, `admin relay write failed`, `admin rx cap exceeded`, `admin relay read error`, `admin observer closed`. A reason may also be arbitrary UTF-8 text passed through from the admin relay's `WIRE_CLOSE` payload.
  - Runtime MCP failure: `RuntimeFrame` variants use `"type"` and serialize without the outer `kind` tag, e.g. `{"type":"mcp.response","session_id":"<id>","call_id":"<id>","ok":false,"result":null,"error":"<message>"}`. Here `error` is a plain string, so the `runtime_unavailable`/`runtime_refused` `kind` values are not carried. Stable gateway-emitted strings: `runtime ledger unavailable`, `invalid runtime operation or stale lease`, `runtime worker queue busy`.

### 3.8.1 结构化回合与 MCP

节点通过 `spec.versions["structured-driver"]="1"` 宣告支持。签发带任务、工作区和初始提示的 Agent grant 时，按实际持有者添加 `inputs.structured_driver=true`、`inputs.session_id` 和 `inputs.driver_kind`（Claude 用 `claude_stream`，Codex 用 `codex_appserver`，agy 用 `acp`）。旧节点的 grant 不变。在线 inventory 的终端条目可带 `structured_driver` 和 `driver_kind`，缺省为 false 与无值。网关核对标签中的 spawn_job_id、spawn_job_epoch 后接管指令。

旧 PTY JSON 使用 `kind`。新增帧使用 `type`，以下各帧都含 `session_id`，同一 WebSocket 的单帧上限仍为 256 KiB。

| 方向 | type | 其余字段 |
| --- | --- | --- |
| 控制面 → 节点 | `turn.steer` | `turn_id, msg_id, text` |
| 控制面 → 节点 | `turn.followup` | `msg_id, text` |
| 控制面 → 节点 | `turn.interrupt` | `turn_id, reason`，回执的 `msg_id` 等于 `turn_id` |
| 控制面 → 节点 | `mcp.response` | `call_id, ok, result, error`，成功时 error 为 null，失败时 result 为 null |
| 节点 → 控制面 | `turn.ack` | `msg_id, disposition, reason`，disposition 限 `steered / queued / interrupted / rejected` |
| 节点 → 控制面 | `turn.item` | `turn_id, seq, ts_ms, item`，seq 从 1 开始，item 含 kind，可带 text、tool_name、call_id、payload |
| 节点 → 控制面 | `mcp.request` | `call_id, tool, arguments`，工具参数见 [控制面契约](api.md) |

`item.kind` 仅接受 `assistant_delta / assistant_message / tool_call / tool_result / reasoning / blocked / completed / failed`。网关按连接、会话和消息关联 ACK，拒收或超时不会重投 PTY。人工 attach 的二进制帧保持原样。

### 3.9 Remote `JobKind::Agent` contract (AR-5B / AR-5C)

- **Capability gate (`spawn_core::node_proto::agent::eligible` & SQL `spawn_node_place`)**: requires `versions["spawn-hc"]` (`94e5bc16+`), `versions["agent-runtime"] = "2"`, `capacities_total["agent_<engine>"] > 0`, and either `sandbox:namespace` + `versions["agent-jail"]` (unattended Linux) or explicit `attended_on = <node>` (sandboxless host). Nodes remain strictly DB-blind (`AGENT_GRANT_ENV` forbids DB/API secrets; each node uses its own engine OAuth).
- **Thin control plane (`SPAWN_GATE_REMOTE=node-required`)**: `Fallback::RemoteRequired` refuses local gate fallback (`remote_required` abort) so thin control planes never build or run gates locally.
- **Inputs, return bundle & resilience**: `GrantInputs::Agent` carries `workspace: {repo, base}`, `terminal = job_id`, `session_id` (continuous logical session, always bound for per-mission Project Residents), optional `execution_profile` (`^[a-z0-9][a-z0-9_-]{0,63}$`, selecting a node-local isolated subscription `HOME` such as auto-discovered T3 Code / `agy` homes without cross-host secret copying), `prompt_mode ∈ {interactive, oneshot, resume}`, and single-tier cost (`tmpfs_mb` L0 or `scratch_mb` L1; briefs `> 6144` B or cross-node resident continuity preambles externalize into ContextPack `.spawn/context/brief.md`). Result body appends an optional `git bundle` (`<= 64 MiB`, `ResultMeta.agent_return`) under the 4 GiB `results::Spool` cap; graceful `agent_drained` refunds attempts (cap 6/job); `spawn_node_auto_undegrade` clears degraded nodes on build/spec change or after `SPAWN_NODE_DEGRADED_COOLDOWN_SECS` (900 s).

## 4. End-to-End Encrypted Browser/Node Channel (`spawn-e2e-v2`) & PKCS#8 Ed25519 Matrix

Frozen cross-language contract verified by `web/src/e2e.ts`, `crates/spawn-node-proto/testdata/{spawn-e2e-v2,pkcs8-ed25519-v2}/`, and `crates/spawn-node-proto/tests/node_protocol_v1.rs`:

- **Primitives (WebCrypto / `ring` / Go parity)**: ephemeral `X25519` (rejecting all-zero/low-order outputs), `Ed25519` (`key_id = sha256_hex(pub32)`), `HKDF-SHA256` (32 B random `salt`, domain-separated `info`), `AES-256-GCM` (12 B nonce, transcript `aad`, 16 B tag), strict unpadded `base64url`.
- **Envelopes & anti-replay**: `spawn-e2e-v2` request signs `\n`-joined `spawn-e2e-req-v2` header before ECDH/AEAD, checks `|now_ms - at_ms| <= 120_000` and `(from, req_nonce)` replay cache, derives `key = HKDF-SHA256(ikm, salt, "spawn-e2e-v2:request\n" || req_header, 32)`. `spawn-e2e-reply-v2` derives `reply_key` with `"spawn-e2e-v2:reply\n..."` and binds `spawn-e2e-reply-v2` AAD. Browser keys arrive strictly via URL fragment `#e2e=` (immediately scrubbed) and live non-extractable in `IndexedDB`.
- **PKCS#8 Ed25519 key matrix (`pkcs8-ed25519-v2`)**: readers (`spawn-node-gateway/src/primary.rs::from_pkcs8`) must accept all three DER `PrivateKeyInfo` layouts for `OID 1.3.101.112`: `v1` (`48` B, Go/WebCrypto), `v2_ring` (`83` B, Rust `ring`), and `v2_rfc8410` (`85` B, OpenSSL/RFC 8410), rejecting truncated lengths and foreign OIDs.

## The primary remote gate (SPAWN-MANUAL §2)

Integrator (`crates/spawn-cli/src/integrate/remote.rs`, `Primary`):
- **Off by default**: `SPAWN_GATE_REMOTE=node` requires absolute `SPAWN_NODE_ARTIFACTS`, `SPAWN_NODE_RESULTS`, and `CARGO_HOME`/`HOME`.
- **Enqueue & Wait**: stages `delta_bundle`, `baseline_bundle`, `controller_pack`, and registry pack; queues `gate` with 5 inputs + `requires` + `judging_id`; waits `SPAWN_REMOTE_QUEUE_WAIT_SECS`
  (30 s) before fenced CAS `spawn_remote_job_take_local` fallback. Red-main `SPAWN_GATE_BASE_CHECK` always runs locally.
- **M3a (default) vs M3b (`SPAWN_GATE_REMOTE_BELIEVE_REJECT=1`)**: matching-input exit-0 `accepted` records `task.gated accepted` (`runner=node:<name>`); M3a re-judges `rejected` locally, M3b
  believes it except test-DB-only failures. Both valid outcomes reset `host_fault_strikes` via `spawn_remote_job_valid` (leaving `degraded` intact).
- **Faults & Stops**: unequal inputs, exits 2–6, signals, timeouts, `wrapper_error`, or unreadable results route through `spawn_remote_job_fault`; `self_fenced` falls back locally without strike;
  urgent owner landings discard waiting judgings (`task.gated stale`, `found=discarded`) and reclaim queued jobs.

## Gateway configuration

| Variable | Default |
| --- | --- |
| `SPAWN_NODE_GATEWAY_DATABASE_URL` | required: the restricted gateway login |
| `SPAWN_NODE_GATEWAY_KEY_FILE` | required: PKCS#8 Ed25519, 0600, made when absent |
| `SPAWN_NODE_GATEWAY_LISTEN` | `127.0.0.1:18096` |
| `SPAWN_NODE_ARTIFACTS` | required |
| `SPAWN_NODE_RESULTS` | required (made when absent) |
| `SPAWN_NODE_GATEWAY_CELLS` | `c0` (comma separated) |
| `SPAWN_NODE_RAW_ARCHIVE_PUBKEY` | optional: non-secret `SRW1` X25519 public key (`srw1pub_...`) advertised on `Ack.raw_archive_pubkey` and enforced on `POST /node/v1/raw-sessions/segments` |
| `SPAWN_NODE_RAW_SESSIONS_DIR` | optional: local immutable segment fallback directory (`<artifacts>/raw-sessions`) when S3 offload is unset |

### Source-encrypted verbatim raw session archival (`POST /node/v1/raw-sessions/segments`, `SRW1`)

- **Container (`SRW1`)**: 52-byte header (`"SRW1" || flags(0) || reserved[3] || recipient_key_id[8] || ephemeral_x25519_pub[32] || nonce_prefix[4]`) + chunked 64 KiB AES-256-GCM frames with `HKDF-SHA256(shared, eph_pub || recipient_pub, "spawn-raw-session-v1")` and per-chunk final-flag AAD. Nodes hold only the non-secret public key (`srw1pub_...`); only the offline Owner holding `srw1sec_...` can decrypt.
- **Framing & fail-closed ingress**: `meta_line\n<SRW1 ciphertext>` (signature covers `meta_line`, max 16 KiB meta + 16 MiB ciphertext). Gateway verifies node signature, streams ciphertext while checking `SRW1` magic, `recipient_key_id`, and `ciphertext_sha256`, stores immutably under `raw-sessions/v1/<node>/<source_kind>/<2-hex>/<sha256>.srw1` in S3/R2 or local fallback, and indexes metadata-only rows via `spawn_node_gw_raw_session_segment` into `spawn_raw_session_segments` (zero plaintext in PG/logs, never GC-deleted).
| `SPAWN_NODE_GATEWAY_PUBLIC_PREFIX` | empty (`--public-prefix` overrides it) |
| `SPAWN_NODE_GATEWAY_WORKERS` | `64` (synchronous HTTP worker threads sharing the bounded `SPAWN_NODE_GATEWAY_DB_POOL` connection pool, default 6) |
| `SPAWN_NODE_GATEWAY_ADMIN_LISTEN` / `SPAWN_NODE_GATEWAY_ADMIN_URL` | unset (loopback admin bridge listen / client URL, set with token file) |
| `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE` | unset (`0400`/`0600` bearer-token file, `>= 16` bytes) |

The gateway is synchronous. It runs a std-only HTTP/1.1 server with `SPAWN_NODE_GATEWAY_WORKERS` worker threads (default `64`) that share one bounded PostgreSQL pool (`SPAWN_NODE_GATEWAY_DB_POOL`, default `6`; each ledger call checks out a connection with bounded busy retries); the separate loopback admin listener runs `16` worker threads against the same pool. It links no async runtime and has no unsafe code.
It does not use `tiny_http`, for two reasons. When `tiny_http` answers a request without reading its body, dropping that body's reader allocates the whole declared `Content-Length` at once. It also silently treats a malformed `Content-Length` as no body.
