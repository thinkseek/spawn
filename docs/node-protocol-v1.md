# spawn-node v1 protocol (sections 2–3)

This is the wire between a node daemon and the gateway (`crates/spawn-node-gateway`).
It covers sections 2 (transport and trust) and 3 (the verbs) of the spawn-node v1 design.
The bytes are defined by `crates/spawn-node-proto`. Its golden fixtures (`crates/spawn-node-proto/testdata/node-protocol-v1/`) are shared with the Go daemon, and both sides test against them.
Where this text and the fixtures disagree, the fixtures win.

No JSON is canonicalised anywhere. Every signature covers the bytes as sent. A receiver hashes the bytes it received, then parses those same bytes.

## 2. Transport and trust

### 2.1 Route

Only the gateway faces the nodes. It listens on `SPAWN_NODE_GATEWAY_LISTEN` (default `127.0.0.1:18096`), usually behind a reverse proxy that terminates TLS.
When the proxy keeps a path prefix, the gateway strips it first: `--public-prefix /p`, or `SPAWN_NODE_GATEWAY_PUBLIC_PREFIX`. Only a whole prefix is stripped. A target that does not start with it is `400 bad_request`. Signatures cover the target **without** the prefix.

| Method | Target | Signed body | Body cap |
| --- | --- | --- | --- |
| `POST` | `/node/v1/enroll` | whole body (seq must be 0) | 64 KiB + 1 KiB |
| `POST` | `/node/v1/heartbeat` | whole body | 4096 B |
| `POST` | `/node/v1/spec` | whole body | 64 KiB |
| `POST` | `/node/v1/agent-events` | whole body | 256 KiB |
| `POST` | `/node/v1/jobs/<job_id>/result` | the metadata line (without its `\n`) | 256 KiB + 1 + 32 MiB |
| `GET` | `/node/v1/artifacts/<algo>:<64 hex>` | empty | 0 |
| `GET` | `/node/v1/registry-manifest` | empty | 0 |

The gateway logs in to PostgreSQL as the restricted `spawn_node_gateway_<db>` login (`SPAWN_NODE_GATEWAY_DATABASE_URL`).
That login may call only `spawn_node_gw_enroll`, `spawn_node_gw_beat`, `spawn_node_gw_spec`, `spawn_node_gw_result`, `spawn_node_gw_result_preflight` (read only) and `spawn_node_gw_agent_events`, and it can read no table.
Its role defaults are `statement_timeout 5s`, `lock_timeout 2s` and `idle_in_transaction_session_timeout 5s`.

### 2.2 Request envelope

Every request carries five headers, each exactly once:

| Header | Value |
| --- | --- |
| `Spawn-Node-Id` | 64 lowercase hex: SHA-256 of the node's raw Ed25519 public key |
| `Spawn-Node-Boot` | 32 lowercase hex; the first 16 digits are the node's persistent boot counter |
| `Spawn-Node-Seq` | decimal, strictly increasing within a boot; `0` for enroll and only for enroll |
| `Spawn-Node-Ts` | decimal Unix ms: the node's clock plus its learned offset |
| `Spawn-Node-Sig` | strict unpadded base64url of the 64-byte Ed25519 signature |

The structural rules below come before any signature check, and any failure is `400 bad_request`:

1. A target that is neither `/node/v1/...` nor a known route, or a method that is not exactly `GET` or `POST` for its route.
2. The target, byte for byte as sent (never percent-decoded), must match `^/node/v1/[A-Za-z0-9._:/-]{1,220}(\?[A-Za-z0-9._=&-]{1,200})?$`. It may contain no `%`, no `//`, and no `.` or `..` segment.
3. Decimals have no sign, no leading zero (except `0` itself) and no spaces, and are below 2^53.
4. Base64url is strict: the alphabet `A-Z a-z 0-9 - _`, no `=`, the canonical spelling, and the exact length.
5. A POST carries exactly one `Content-Length`, a canonical decimal, and no `Transfer-Encoding`. A GET carries no body. A body over its verb's cap is refused **before any body byte is read**. A result over its cap is `413 too_large`; any other verb over its cap is `400`.
6. JSON is strict: UTF-8 without a BOM, no duplicate key at any depth, integers only, and every integer below 2^53 in magnitude.

The signing input is eight ASCII lines, each ended by `\n`:

```
spawn-node-req-v1
<METHOD>
<target, without the public prefix>
<node_id>
<boot_id>
<seq>
<ts_ms>
<hex SHA-256 of the signed body>
```

A GET's signed body is empty (`e3b0c442...b855`).

### 2.3 Response signature

Every response the gateway itself produces is signed, success or refusal, including `GET /node/v1/registry-manifest`. The one exception is the body of an artifact GET, `GET /node/v1/artifacts/...` (`200`, `206`, and its `416`; section 3.6).
A signed response carries `Spawn-Primary-Key` (the primary's key id: hex SHA-256 of its raw public key) and `Spawn-Primary-Sig` (base64url). The signature covers seven lines:

```
spawn-node-resp-v1
<status>
<node_id>
<boot_id>
<seq>
<server_time_ms>
<hex SHA-256 of the response body>
```

Every signed body is JSON with `"server_time_ms"`, and that value equals line 6.
Every gateway answer, signed or not (artifacts included), carries `Cache-Control: no-store, no-transform`: no cache may keep a refusal or a grant, and no proxy may rewrite a signed body.
The daemon believes nothing unsigned. It checks the key id against the key it pinned at enroll and verifies the signature. Any failure is a transport failure, with no state change.
`server_time_ms` is the only clock a node adapts to.
A response to a request whose headers were malformed binds the headers that were well formed. A malformed one (or a repeated one) binds `""`, or `0` for the seq.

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
| 409 | `lease_fenced` | a result for an epoch that moved, or another result already stored for that epoch | keep `results/<job>.<epoch>/` until GC; stop advertising it |
| 413 | `too_large` | result metadata over 256 KiB or log over 32 MiB | truncate per section 3.5 and resend |
| 429 | `busy` | pacing (section 2.6); a second upload of the same result at once | backoff |
| 503 | `busy` | PostgreSQL unreachable or failing; a `registry-manifest.json` that is not a manifest | backoff |

Outside the table, a missing artifact or manifest is a signed `404 {"v":1,"error":"not_found",...}`. An artifact range that starts past the end is a `416` with `Content-Range: bytes */<len>` and an empty body. Like every artifact answer it is **unsigned**: it says nothing a node acts on beyond "fetch the whole file".

#### Order of checks

1. Strip the prefix. Check the target grammar and the route, the five headers (each once), seq 0 for enroll only, and `Content-Length`: `400` (or `413`), before any body byte is read.
2. Pacing: `429`.
3. Clock: `409 clock_skew`.
4. Read the signed body (a result's metadata line only) and check it as strict JSON: `400`.
5. Key cache (node id → public key and boot, 120 s TTL, at most 4096 entries). A hit verifies at once. A bad signature is `401 bad_signature` with **zero database calls**.
6. Run one `spawn_node_gw_*` call in a transaction of its own, **verify-then-commit**. The function's answer carries the node's key (standard base64). The gateway verifies the request against that key and commits only if the signature verifies and the answer could be built. Otherwise it rolls the whole call back and answers `401 bad_signature`. A verified call fills the cache. `revoked` and `unknown_node` evict.

### 2.5 Enrollment and key pinning

The owner makes a one-time token, `sne1.<b64u 32 random bytes>.<b64u first 16 bytes of SHA-256(primary public key)>`. The ledger keeps only the SHA-256 of the whole token string, for at most 10 minutes (`spawn_node_enroll_token`).

`POST /node/v1/enroll` (seq 0) carries `{"v":1,"token":"sne1...","pubkey":"<b64u raw key>","spec":{...}}`. The gateway then:

1. checks that the token pins this gateway's primary (`400` otherwise) and that the spec's cell is one it serves (`SPAWN_NODE_GATEWAY_CELLS`, default `c0`);
2. checks **proof of possession**: the request must be signed by `pubkey`, and `Spawn-Node-Id` must be its SHA-256 (`401 bad_signature`, no database call);
3. hashes the `spec` member's bytes exactly as received (`spec_sha256`, the same digest the node puts in its heartbeats);
4. calls `spawn_node_gw_enroll`, which consumes the token, pins the key and fences whatever an earlier key of the same name held;
5. answers `200 {"v":1,"server_time_ms":N,"primary_pubkey":"<b64u>"}`, signed.

The daemon accepts `primary_pubkey` only if its SHA-256 starts with the token's 16 pinned bytes. From then on it believes only responses signed by that key.

The primary key lives in `SPAWN_NODE_GATEWAY_KEY_FILE`, a PKCS#8 Ed25519 document of mode `0600`.
If the file is missing, the gateway makes it on first start (mode `0600`, written whole and synced). It refuses a file that others may read or write.

### 2.6 Heartbeat and pacing

Pacing uses token buckets **per source address and per `node_id`**: 20 requests per 10 s for the API verbs, and 200 per 10 s for artifact and manifest GETs. Over either bucket the answer is `429 busy`.
The source address is the TCP peer. When the peer is loopback (a reverse proxy on this host), it is the last `X-Forwarded-For` entry, the one that proxy appended.

The primary currently answers `next_beat_ms` = 5 000 whether the node is busy or idle, so work queued just after an idle beat is leased well inside the 30 s default queue wait (an idle 30 000, with ±20% node jitter, slept up to 36 s). The wire protocol still accepts any bounded `next_beat_ms`, and the frozen P6 wire vectors keep their example values.
A node coalesces edges closer than 500 ms into one beat. Leases follow the database failover policy (`spawn_node_failover_policy` row `id = 1`, owner-configurable within `lost_ms` 10–300 s, `lease_ttl_ms` 15–300 s, `grace_ms` 5–300 s; compressed defaults are `30 s` lost / `30 s` `lease_ttl_s` / `30 s` grace, giving ~60 s MTTR on a dead node). Live beats listing a job in `leases` renew its lease by `lease_ttl_s`; once a job finishes or expires into `result_pending`, live beats listing it in `lease_results_pending` monotonically extend its `grace_until_ms` by `grace_ms` up to `max(grace_ms, 180 000)` ms past `lease_expires_ms` so large (<= 32 MiB) log uploads survive slow links while wedged or dead nodes still fence on schedule. Trade-off: with the 30 s default lease TTL, a control-plane or database outage longer than `lease_ttl_s` causes nodes to trigger `self_fenced` on in-flight jobs.

## 3. The verbs

### 3.1 Heartbeat

The request (at most 4096 bytes) contains `v`, `cell_id`, `state` (`idle|active|draining`), `spec_sha256`, `capacities` (pool → `{free,total}`), `tmpfs_budget_mb`, `leases` (`{job_id, lease_epoch, phase?, elapsed_s?}`), `lease_results_pending`, `warm_bases` (at most 4), optionally `load1_milli`, `mem_available_mb`, `build_sha` (the daemon's embedded commit, 7–64 lowercase hex) and `node_version`, and `edge` (`boot|timer|slot_free|completed|grant|sync`). A beat may also carry the optional `upgrade` progress block described in [§3.1.1](#node-auto-upgrade-offer-and-progress-issue-350).
A beat over 4 KB drops the leases' `phase` and `elapsed_s` first; one that still does not fit is refused locally.

The answer (`200`, signed) contains `v`, `server_time_ms`, `next_beat_ms`, `lease_ttl_s`, `need_spec`, `need_sync`, `renewed`, `fenced` (`{job_id, lease_epoch, reason}`), `acked_results`, `grants` (at most 2) and `drain`. It may additionally carry the optional `release` offer object described in [§3.1.1](#node-auto-upgrade-offer-and-progress-issue-350); older nodes ignore the unknown key, and a missing key means no offer. It also carries an optional `features` map (`{name: version}`): the extensions this gateway accepts. A missing key means none. `features["usage-report"] = 1` advertises the usage-source report of [§3.7](#37-remote-agent-observations-post-nodev1agent-events); a node sends that extension only while its last signed answer advertises it, so the reader deploys first and a rolled-back gateway never receives it.

A new boot counter fences every lease of the old boot at once. A lease granted earlier but missing from a later beat was never received, so it is given back along with its attempt (`grant_lost`).

#### Grants

The gateway builds each grant from the ledger's lease. The grant contains `v`, `job_id`, `lease_epoch`, `node_id`, `kind` (`gate|build|de_batch|agent`; historical `gate_shadow` jobs run as `gate`), `expires_ms` (the ledger's time + `lease_ttl_s`) and `attempt`. It also carries `cost` and, from the job's spec, `timeout_s`, `inputs`, `env`, `requires` and `artifact_urls`.
It signs the grant's **exact JSON bytes**, apart from the response, so a node can store them and verify them again after a crash:

```
spawn-node-grant-v1
<hex SHA-256 of the grant bytes>
```

On the wire a grant is `{"grant":"<b64u bytes>","sig":"<b64u>"}`, at most 32 KiB of grant.
The node verifies the signature, then parses those same bytes. It refuses a grant for another node, an expired one, or one whose `env` names a variable the node sets itself (`PATH`, `HOME`, `TMPDIR`, `CARGO_HOME`, `RUSTUP_HOME`, `SPAWN_TEST_DATABASE_URL`, `SPAWN_GATE_PG_IMAGE`, `SPAWN_GATE_PG_BIN`).
The gateway drops a lease whose grant cannot be built, and logs it. The node never holds that lease, so its next beat gives it back.

#### Node auto-upgrade offer and progress (Issue #350)

The control plane owns a singleton fleet release row (`spawn_node_release`, written only by the owner-only `spawn node release <tag> [--dir <path>] [--build-sha <sha>]` / `spawn node release off`; the gateway role never holds the setter). A publish stages each canonical node binary as a content-addressed blob under `SPAWN_NODE_ARTIFACTS/sha256/<2-hex shard>/<64-hex>` (atomic temp-file + fsync + rename, exact SHA-256 verified) and records `seq` (monotonic, never reused even after `off`), `tag` (`^v?[A-Za-z0-9._-]{1,64}$` with the optional leading `v` outside the 1–64 body), `build_sha` (7–64 lowercase hex) and `assets` (`{"linux/amd64":"sha256:<64 hex>", "linux/arm64":"sha256:<64 hex>", "darwin/arm64":"sha256:<64 hex>"}`, at most 16 entries). GC keeps every release asset digest alongside active-job digests and `registry-manifest.json`.

The signed heartbeat answer carries an optional `release` object with exactly that shape (`seq`, `tag`, `build_sha`, `assets`), copied by the gateway from the ledger answer and strictly validated by `Release::validate`; the key is `skip_serializing_if`-omitted when no offer applies, so the frozen golden `heartbeat.resp.json` is byte-identical. The ledger's `spawn_node_gw_beat` adds `release` to the answer **only when all** hold:

1. an active release row exists and its `assets` has an entry for the node's platform, derived from `spec->'labels'` via `spawn_node_platform` (canonical `linux/amd64` / `linux/arm64` / `darwin/arm64`);
2. the node's latest beat reported `build_sha` differs from the release `build_sha` under `spawn_build_sha_same`: both are 7–64 lowercase hex and they are equal or a prefix of one another in either direction (so a daemon reporting a 12-char prefix still counts as the target build);
3. no node's latest beat reports `upgrade.state = "upgrading"` — the fleet upgrades strictly one node at a time;
4. no node's latest beat reports `upgrade.state = "rolled_back"` for this release's `seq` (a rollback of the active release pauses the offer until the owner republishes a new seq).

A beat may carry an optional `upgrade` block reporting the node's own progress:

```json
{ "seq": 7, "state": "upgrading", "build_sha": "0123456789abcdef0123456789abcdef01234567" }
{ "seq": 7, "state": "rolled_back", "build_sha": "0123456789abcdef0123456789abcdef01234567", "reason": "no_beat" }
```

`seq` is `1..=9007199254740991` (`2^53 - 1`); `state` is the closed vocabulary `upgrading|rolled_back` (snake_case on the wire); `build_sha` follows the same 7–64 lowercase-hex grammar; `reason` is one of the closed words `fetch_failed|verify_failed|crash_loop|no_beat` and is **required** for `rolled_back` (optional for `upgrading`). The gateway validates the block with `Upgrade::validate` and the ledger's `spawn_node_beat_valid` applies the same grammar; a malformed block is dropped from the projection rather than failing the beat. The control plane derives one closed rollout verdict per node for `spawn node list`, `/api/nodes`, `/api/hardware` and the Web UI, with the exact wording `current`, `upgrading to <tag>` (for a stale-seq upgrading block whose seq is not the active release's, the target's 12-hex prefix names it), `rolled back from <tag>: <reason>` where the reasons read `fetch failed`, `verify failed`, `crash loop` and `no beat within 120 s`, and `behind`. Stale blocks for older monotonic seqs do not dominate the active release: a stale `rolled_back` (or one missing its reason) falls through to the build-prefix comparison.

### 3.2 Backoff and timeouts

Every refusal whose reaction is "backoff" (section 2.4), and every transport failure (no answer, an unsigned answer, or one whose signature does not verify), is retried with **Full Jitter**: the n-th retry waits a uniformly random time in `[0, min(cap, base · 2^n))`. The daemon owns `base` and `cap` (design §3.2), and a signed success resets `n`.
`429` and `503` are always `busy`, so a node cannot tell pacing from an outage, and backs off from both the same way.

The gateway bounds every wait, so slow or idle peers cannot hold a worker for more than 15 s; enough of them can still fill the configured workers (`SPAWN_NODE_GATEWAY_WORKERS`, default `6`) and the 64-connection backlog:

| Wait | Bound |
| --- | --- |
| a kept-alive connection idle between requests (or before the first) | 5 s, then closed |
| a request head, from its first byte | 10 s in all (and at most 16 KiB, 64 headers), then closed |
| a request body | 10 s + its length at 256 KiB/s (a full 32 MiB result: about 138 s); no single read waits over 15 s |
| a refused body still arriving | after the signed refusal is written and the write side shut, at most 4 MiB or 2 s more is read and discarded, then the connection closes. A client still writing (Go's `net/http`) reads the refusal instead of `broken pipe` |
| a client not reading its answer | 60 s per write |
| one ledger call | the login's `statement_timeout` 5 s, `lock_timeout` 2 s; a connect gives up after 5 s (`503 busy`) |

### 3.3 Spec

`POST /node/v1/spec` (at most 64 KiB) carries `v`, `name`, `cell_id`, `labels`, `resources_total` (`cores`, `mem_mb`, `disk_mb`), `capacities_total`, `tmpfs_budget_mb`, `holds` and optionally `versions`.
The gateway hashes the body itself and never takes the node's word for `spec_sha256`.
The ledger takes it only from the node's current boot (`409 beat_first` otherwise). The answer is `200 {"v":1,"server_time_ms":N,"changed":bool}`.
A node that sleeps (a laptop, a workstation) puts `availability:intermittent` among its `labels` (issue #622): the control plane then reads it as `always_on: false`, and its loss leaves the cluster healthy while an always-on node is live. The label changes no scheduling; a node without it is always on.

### 3.4 Holds and scheduling

A node's `spec.holds` and a job's `requires` are maps over `registry` (`tree_sha256_v1` of the cargo registry), `web_lock` (SHA-256 of `web/package-lock.json` when present, else `web/pnpm-lock.yaml`), `toolchain` (the `rust-toolchain.toml` channel) and `pg` (the gate's PostgreSQL major version).
A job is leased to a node only when `requires <@ holds`, key by key. Otherwise the answer's `need_sync` names what to fetch.
Grants are given only when the node is not drained or degraded, needs no spec, and does not say `draining`. They go in priority order and then by age. Each grant must fit the `free` capacities and tmpfs the beat reports, after the grants before it in the same answer. Jobs are taken with `SKIP LOCKED`, so two beating nodes never share a job.

A gate's inputs are fetched **delta-first**: the grant always lists the delta bundle (the candidate against its base) and the controller pack. It lists the baseline bundle only when the node needs the base. The ledger answers `needs_baseline: false` when the job's base commit is among the beat's `warm_bases`, and the gateway then leaves every `baseline_bundle` entry out of `artifact_urls` before it signs the grant.

### 3.5 Result framing

`POST /node/v1/jobs/<job_id>/result` carries one line of metadata JSON, one `\n`, then the raw log bytes (stdout, then stderr).
The signature covers the metadata line without its newline. `log_sha256` inside the line binds the log.

The metadata line contains `v`, `job_id`, `lease_epoch`, `exit_code` (or null), `signal` (number, name, or null), `timed_out`, `self_fenced`, `seconds`, `verdict_raw` (at most 64 KiB, or null), `stdout_bytes`, `log_bytes` and `log_sha256`. It may also contain `truncated`, `inputs`, `env` and `wrapper_error`.

The gateway:

1. reads the metadata line only (at most 256 KiB; `413` past it, `400` without a newline);
2. requires the node's cached key for this boot (`409 beat_first` on a miss, zero database calls) and verifies the signature (`401`);
3. checks that `job_id` is the path's, that the log's length (`Content-Length − line − 1`) is `log_bytes`, and that it is at most 32 MiB (`413`);
3a. refuses (`400`) a line holding a NUL (`\u0000`) in any string or member name, which the ledger's `jsonb` cannot keep; then, holding the result's in-flight claim, asks `spawn_node_gw_result_preflight` what the result comes to, before any spool room is taken or a file written: `acked` (this node completed the job at that epoch, the one its stored result is stamped with, with this very line, its SHA-256, judged since or not) is answered `200` as in step 6 at once; `fenced` (the lease is not this node's at that epoch: moved, requeued by a W3 spill, the epoch a judging moved the row to, another node's, no such job, the node not active) is `409 lease_fenced` at once; `conflict` (this node completed that epoch with another line) reads the body against its line, never writing it (`400` on a mismatch), then `409 lease_fenced`; `accept` (the node holds that epoch's lease) goes on. So a retry whose answer was lost, or one for an epoch the ledger moved past, is never refused by a full spool and never writes back a result the integrator reclaimed;
4. streams the log to `SPAWN_NODE_RESULTS/<job>.<epoch>/log.part`, hashing and counting as it goes and reading at most 32 MiB + 1. The log is never held in memory. A mismatch is `400` and removes the partial file;
5. syncs `log.part` and renames it to `log`, then writes `meta.json` (the line as received; synced, renamed), **before** the ledger call. The same result sent again rewrites nothing. A different result already stored for that epoch is `409 lease_fenced`, and its files are left untouched;
6. calls `spawn_node_gw_result` with the metadata plus `result_sha256` (SHA-256 of the line). A `lease_epoch` in the metadata other than the call's is refused; the stored result always carries the call's. True means this call, or an identical earlier one, completed the job; the answer is `200 {"v":1,"server_time_ms":N,"job_id":"...","lease_epoch":E}`. False means the lease moved: the files this request wrote are removed, and the answer is `409 lease_fenced`.

A node never sends a log over 32 MiB. For each stream, stdout and stderr, it keeps its first 4 MiB and its last part (up to ~12 MiB per stream when both are large), so that the whole log fits in 32 MiB. A marker line between the two parts says how much was cut, and the node sets `truncated: true`. `log_bytes`, `log_sha256` and `stdout_bytes` describe the bytes actually sent. A `413 too_large` (section 2.4) means the node did not truncate, and it truncates and resends.

### 3.6 Artifacts and the registry manifest

`GET /node/v1/artifacts/sha256:<hex>` serves `SPAWN_NODE_ARTIFACTS/sha256/<first 2 hex>/<hex>`.
It requires the node's cached key for its current boot (`409 beat_first` on a miss, zero database calls) and a valid signature.
It answers with `Content-Length` and `Accept-Ranges: bytes`. One `bytes` range gets `206` with `Content-Range`. Several ranges, or a malformed range, get the whole file. A range starting past the end gets `416`.
The artifact bodies (and the `416`) are **not signed**: a node believes an artifact only if it hashes to its address.
`blake3:` addresses parse but have no file in v1 (`400`).

`GET /node/v1/registry-manifest` is not an artifact. It needs the same cached key and signature, and it answers **signed JSON**, as section 2.3 requires of every gateway answer.
The gateway reads `SPAWN_NODE_ARTIFACTS/registry-manifest.json` (at most 1 MiB). The file must be a strict JSON object with `registry` (64 lowercase hex: the `tree_sha256_v1` of the cargo registry) and `pack` (`{"digest":"sha256:<hex>","size":N}`: the packed registry, itself fetched as an artifact).
The answer keeps the file's members, sets `"v":1` and `"server_time_ms":N`, and is `200` with `Content-Type: application/json`, `Spawn-Primary-Key` and `Spawn-Primary-Sig`.
A missing file is a signed `404 not_found`. A file that is not a manifest is logged and answered with a signed `503 busy`.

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
- **Node identity stamping:** `spawn-node` sends only safe unprefixed `local` terminal identifiers (`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`, no `".."`). The gateway and `spawn-serve` authoritatively stamp `<node_name>/<local>` and drop stale inventories past `INVENTORY_TTL_SECS` (15 s) or upon node revocation/disconnection.
- **Control & binary multiplexing:** WebSocket text messages carry strict float-free JSON [`BridgeFrame`](../crates/spawn-node-proto/src/terminal_bridge.rs) messages (`inventory`, `snapshot_req`/`snapshot_resp`, `rpc_req`/`rpc_resp` over allowlisted `terminal.send` / `terminal.keys` / `terminal.interrupt` / `terminal.wait`, `attach_open` with optional `mode` `"observe"` | `"interactive"` defaulting to `"observe"`, `attach_ready`, `attach_credit`, `attach_close`, `ping`/`pong`). WebSocket binary frames carry compact `[ver=1][stream_id_len][stream_id][wire_type][payload]` packets so VT bytes, `WIRE_CREDIT`, `WIRE_CLOSE`, and — in `interactive` mode (`MAX_ATTACH_INPUT_PAYLOAD = 64 KiB`, `#558`) — client `WIRE_DATA` (`<= 64 KiB`) and `WIRE_RESIZE` (4-byte `u16le cols,rows`) cross with zero base64 overhead (observe relays reject `WIRE_DATA`/`WIRE_RESIZE` with a policy close and run `observe: true` with zero `SIGWINCH`).
- **Loopback admin bridge (`/internal/v1/terminals*`):** Authenticated with the same bearer token over loopback `SPAWN_NODE_GATEWAY_ADMIN_URL` + `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE` (and routed identically across `/api/agents*` HTTP, UDS IPC, and `spawn agent` CLI while keeping controllable external terminals interactive, `#549` / `#558`):
  - `GET /internal/v1/terminals?scope=spawn_managed_only|all`
  - `GET /internal/v1/terminals/<node>/<local>/snapshot?scope=...`
  - `POST /internal/v1/terminals/<node>/<local>/rpc` (`AdminRpcBody`: `scope` + allowlisted `BridgeRpcCommand`)
  - `GET /internal/v1/terminals/<node>/<local>/attach?scope=...&cols=...&rows=...&mode=observe|interactive` (`Upgrade: spawn-herdr-relay.v1`; `mode` defaults to `observe`, and `scope=spawn_managed_only` + `mode=interactive` fails closed with `403 forbidden_interactive_scope`), preparing `AttachReady` before `101` and relaying channel-1 `herdr-core` wire frames (`WIRE_DATA`, `WIRE_CREDIT`, `WIRE_CLOSE`, `WIRE_RESIZE`) to `spawn-serve`.

## The primary remote gate (design §6.1, §6.2, §12.2 S5, §12.4 M3a/M3b)

This section is not wire. It says what the integrator (`crates/spawn-cli/src/integrate/remote.rs`, `Primary`) does with a `gate` job whose verdict may decide a landing.

- **Off by default.** With `SPAWN_GATE_REMOTE` unset, empty or `local`, every candidate gate runs on the primary exactly as before, and nothing is queued. Any other value except `node` is refused with a message, and the gates stay local. `SPAWN_GATE_REMOTE=node` also needs `SPAWN_NODE_ARTIFACTS`, `SPAWN_NODE_RESULTS` (absolute) and `CARGO_HOME` (or `HOME`).
- **Enqueue.** For a task's candidate (never an adopted judging, an owner's judging or a head's re-judging), the integrator writes the `delta_bundle` (none when the candidate is the base: the baseline brings it), the `baseline_bundle`, the `controller_pack` (of a snapshot of the gate directory, so `scenarios_sha256` names what the node receives) and the registry pack with `registry-manifest.json`. It then queues kind `gate` with the five inputs (`base`, `candidate`, `controller`, `scenarios_sha256`, `scenario`) and `requires` (`registry`, `pg`, and `web_lock` and `toolchain` when the controller names them). The job names its judging `judging_id` (F11).
- **Wait.** The integrator waits up to `SPAWN_REMOTE_QUEUE_WAIT_SECS` (30 s) for a lease. When the wait is over it calls `spawn_remote_job_take_local(job_id, lease_epoch)`. Only a win of that fenced compare-and-set judges locally (fallback_local). A node granted the job meanwhile keeps it, and its result is waited for. A lease fenced back to the queue starts a whole new wait. The nodes' sweep stays the integrator pass's own: it is never run from the wait.
- **M3a (default).** A node's exit 0 `accepted`, with the verdict's base and candidate and all five inputs equal to the job's, is the task's `task.gated accepted`. Its `inputs` are what the node judged, and its `env.runner` is `node:<name>`. A node's exit 0 `rejected` on equal inputs is a valid run: no strike and no fault on the ledger, and the node's strikes go back to 0. The task is judged again by the local gate, and no rejection is recorded from the node's run.
- **M3b** (`SPAWN_GATE_REMOTE_BELIEVE_REJECT=1`, only beside `node`). A rejection on equal inputs is believed too, as `task.gated rejected`. There is one exception: when the rejection names no failure of the work's (only test-database connection or database errors), the task is judged locally. The primary's own test-server crash log says nothing about the node's, so such a rejection is never turned into a host fault of the task.
- **A red main is judged here.** While the source's main is red, the gate runs the red check on the base first (`SPAWN_GATE_BASE_CHECK`). A grant cannot carry that variable: it is not in `GATE_ENV`, and a node refuses it. So a gate given a base check is never queued: it runs locally, where it stops at `main_red` or records `source.main_green`.
- **Everything else** goes through `spawn_remote_job_fault` (strike, exclusion, degraded at three, poison-pill refund), with the `next` of the outcomes matrix. This covers unequal inputs, no verdict, exits 2–6, a signal, `timed_out`, `wrapper_error` and an unreadable result. A job re-queued to another node is waited for again. Any other `next` sends the task to the local gate. A `self_fenced` run is judged by nothing, and the task goes to the local gate. None of these records an abort, a `host_fault` or a `no_room` for the task or its mission, and a remote exit 5 is never measured against the primary's disk (NB9).
- **Stops.** An owner's urgent landing that stops a judging while it waits discards that judging (`task.gated stale`, found `discarded`) and takes its job back if it is still queued. A leased job's result is then never read. The first pass of an integrator with the primary path on takes back every `gate` job a predecessor left queued.
- **A valid run resets the strikes.** Any verdict on equal inputs (an M3a acceptance, an M3a rejection judged again locally, or an M3b believed acceptance or rejection) goes through `spawn_remote_job_valid(job_id, lease_epoch)` (owner only, never the gateway). It puts the node's `host_fault_strikes` back to 0, once per completion: the row stays `completed` and its `lease_epoch` moves, so a second call, or a `spawn_remote_job_fault` at the old epoch, answers `ok: false`. It leaves `degraded` untouched: only `spawn node undrain` clears that. A ledger error is logged and never drops a believed verdict. A `self_fenced` run (no verdict) resets nothing. Neither does a rejection on a test database that names only connection or database errors (the M3b exception above, under M3a and M3b alike): the node's own test server may have crashed, so its strikes and the job's epoch stay as they were, neither struck nor reset.

## Gateway configuration

| Variable | Default |
| --- | --- |
| `SPAWN_NODE_GATEWAY_DATABASE_URL` | required: the restricted gateway login |
| `SPAWN_NODE_GATEWAY_KEY_FILE` | required: PKCS#8 Ed25519, 0600, made when absent |
| `SPAWN_NODE_GATEWAY_LISTEN` | `127.0.0.1:18096` |
| `SPAWN_NODE_ARTIFACTS` | required |
| `SPAWN_NODE_RESULTS` | required (made when absent) |
| `SPAWN_NODE_GATEWAY_CELLS` | `c0` (comma separated) |
| `SPAWN_NODE_GATEWAY_PUBLIC_PREFIX` | empty (`--public-prefix` overrides it) |
| `SPAWN_NODE_GATEWAY_WORKERS` | `6` (synchronous worker threads, 1 PG connection each) |
| `SPAWN_NODE_GATEWAY_ADMIN_LISTEN` / `SPAWN_NODE_GATEWAY_ADMIN_URL` | unset (loopback admin bridge listen / client URL, set with token file) |
| `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE` | unset (`0400`/`0600` bearer-token file, `>= 16` bytes) |

The gateway is synchronous. It runs a std-only HTTP/1.1 server with `SPAWN_NODE_GATEWAY_WORKERS` worker threads (default `6`, each holding its own PostgreSQL connection; the separate loopback admin listener runs `16` worker threads). It links no async runtime and has no unsafe code.
It does not use `tiny_http`, for two reasons. When `tiny_http` answers a request without reading its body, dropping that body's reader allocates the whole declared `Content-Length` at once. It also silently treats a malformed `Content-Length` as no body.
