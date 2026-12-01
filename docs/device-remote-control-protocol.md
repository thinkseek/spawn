# Phone remote control: the device relay protocol

`spawn serve` relays remote UI actions between a phone that offers its screen
(Spawn Android, the `android_gui` v1 action set) and the operators who act on
it. The phone connects outbound only: it never accepts a connection. The
server code is `crates/spawn-cli/src/serve/devices.rs`; this document is the
contract the phone and the operator UI build against.

## Model

- **Device**: a phone, identified by the id of its `sd1.<device_id>.<secret>`
  device token (`dev_<16 hex>`). The id always comes from the token, never
  from a request body.
- **Profile**: the phone's saved server profile it is using, an opaque id
  of 1 to 128 of `[A-Za-z0-9._:-]` that the phone chooses. It is sent on every
  device call in the `X-Spawn-Profile-Id` header and bound to the session
  when the phone registers. The relay never shows it or sends it back.
- **Session**: what a registration starts, held in the server's memory only.
  It is either **live** or **ended** (with a reason: `revoked`,
  `profile_mismatch` or `token_revoked`). A new registration always starts a
  clean live session, whatever the device had before.
- **Command**: one `android_gui` v1 action an operator queued. Its status is
  one of `queued`, `delivered`, `finished` (with the phone's `outcome`) or
  `expired` (not finished within `command_ttl_ms`).

When a session ends, its queued and delivered commands are dropped and its
cached screen tree is wiped at once, and any poll waiting on it returns. A
session ends when:

- an operator, or the phone itself, calls `POST /api/devices/<id>/revoke`;
- the device token is revoked (`POST /api/auth/devices/<id>/revoke`, or
  logout with `revoke_current`);
- a device call names a profile other than the one it registered with.

Because every request is checked against the token store itself (never the
5 s verification cache), a revoked token is refused on its very next call.
A token revoked from another process (the CLI, a second server) is refused
the same way; that server's relay session is not ended at once, but is
forgotten once it has been silent for `session_ttl_ms`.

The relay writes nothing to the database. After a server restart every
session is gone: the phone gets `404 not_registered` and, with its local
consent still on, registers again.

## Authentication

| Side | Credential | Otherwise |
|---|---|---|
| Device calls (`register`, `heartbeat`, `commands/poll`, `commands/<id>/result`) | The device's own **operator** `sd1.` token as `Authorization: Bearer`, plus `X-Spawn-Profile-Id` | `401` with no, an invalid or a revoked token; `403 device_token_required` for any other principal (admin token, viewer token, device cookie); `400` with no valid profile header |
| Operator calls (`GET /api/devices`, `GET /api/devices/<id>/screen`, `POST /api/devices/<id>/commands`, `POST /api/devices/<id>/revoke`) | Any principal that may write: the owner, the admin token, or an operator device (by bearer token or by cookie, a cookie needing this page's own `Origin` on writes) | `401` with no, an invalid or a revoked token; `403 operator_required` for viewers, reads included, because screen trees are sensitive |

The phone may revoke its own session through the operator route
(`POST /api/devices/<its own id>/revoke`) with its own bearer token. That
call needs no profile header: a revocation is always allowed.

## Status codes

Every answer is JSON with `Cache-Control: no-store`. An error is
`{"error": "<code>", "message": "..."}`, plus `reason` or `action` where
noted. No error repeats a token, a profile id, a typed text or a screen.

| Status | `error` | Side | What the phone or UI does |
|---|---|---|---|
| 400 | `invalid_request` | both | Fix the request (a client bug) |
| 401 | `unauthorized` | both | The token is missing, invalid or revoked: stop relaying, wipe the cached screen, turn local consent off, and re-pair |
| 403 | `device_token_required` / `operator_required` / `forbidden` | both | Wrong kind of credential |
| 404 | `not_registered` | device | No session (server restarted, or silent past `session_ttl_ms`): register again if local consent is still on |
| 404 | `unknown_device` / `unknown_command` | operator / device | No such device; or no delivered command with that id in this session |
| 405 | (with `Allow`) | both | Wrong method |
| 409 | `profile_mismatch` | device | **Only device-side 409.** The call named another profile; the session has ended. Stop relaying, wipe the screen and consent |
| 409 | `device_paused` / `unsupported_action` (+ `action`) | operator | The phone has paused control / did not register that action |
| 410 | `session_ended` (+ `reason`) | both | The session has ended. The phone stops relaying and wipes its screen and consent; it registers again only after the person consents again |
| 413 | `payload_too_large` | both | Body over `max_body_bytes`, or a screen tree over `max_screen_bytes`: crop the tree and resend |
| 415 | `unsupported_media_type` | both | Send `Content-Type: application/json` with a body |
| 429 | `queue_full` / `relay_full` | operator / device | The device has `max_pending_commands` pending / the relay holds its maximum number of devices: retry later |

## Limits

These limits fit the 1-CPU, 961 MiB control plane, and every poll ends
within proxy timeouts (≤ 25 s). The phone receives them in the
registration answer (`limits`).

| Name | Value | Meaning |
|---|---|---|
| `max_body_bytes` | 294 912 (288 KiB) | Largest request body |
| `max_screen_bytes` | 262 144 (256 KiB) | Largest screen tree, as JSON |
| `max_pending_commands` | 8 | Queued plus delivered commands per device |
| `max_poll_batch` | 4 | Most commands one poll returns |
| `max_wait_ms` | 20 000 | Longest a poll waits |
| (waiting polls) | 4 | Polls waiting at once, every device together; past that a poll returns at once with `retry_after_ms: 2000` |
| `command_ttl_ms` | 60 000 | A command not finished by then expires and is never delivered |
| `session_ttl_ms` | 300 000 | A session not heard from for this long is forgotten |
| `heartbeat_interval_ms` | 15 000 | Suggested heartbeat interval. A device counts as `online` if heard from within 45 s |
| (devices) | 16 | Sessions, live and ended, at once |
| (finished kept) | 16 | Finished or expired commands kept per device for the operator's view |

## Actions (`android_gui` v1)

An action is a flat JSON object, exactly as Spawn Android's
`AndroidGuiWireCodec.parseAction` reads it: `action` plus exactly that
action's keys, with no other key.

| `action` | Keys |
|---|---|
| `screen_observe` | none |
| `click_node` | `node_id`: 1 to 128 of `[A-Za-z0-9._:/-]` |
| `click_xy` | `x`, `y`: integers from 0 to 65 535 |
| `input_text` | `node_id`, `text`: at most 2 000 code points |
| `scroll` | `direction`: `up`, `down`, `left` or `right`; optional `node_id` |
| `global_action` | `kind`: `back`, `home` or `recents` |
| `launch_app` | `package_name`: an Android package name, at most 255 bytes |

In every operator view, an `input_text`'s `text` is shown as `[REDACTED]`.
Only the phone's poll carries the text. Risky-action checks (passwords,
payments, approving itself) stay on the phone (`DeviceActionGuard`). The
relay never relaxes them.

## Device calls

### `POST /api/devices/register` → `201`

```json
{ "app_version": "0.8.0",
  "capabilities": ["screen_observe", "click_node", "click_xy", "input_text",
                   "scroll", "global_action", "launch_app"] }
```

`capabilities` (required, non-empty) lists the action kinds the phone
accepts. The device's label is its token's label. The answer is
`{device_id, state: "paused", limits}`. A new session is `paused` until the
first heartbeat says `ready`.

### `POST /api/devices/heartbeat` → `200`

```json
{ "state": "ready", "active_package": "com.example.mail", "screen": { ...ui tree... } }
```

`state` is `ready` or `paused` and is required. Each heartbeat states the
phone's whole status:

- `active_package` absent or `null` means unknown.
- With no `screen` key, the cached tree stays.
- `"screen": null` wipes the cached tree; the phone sends it when it pauses.
- A JSON object of at most `max_screen_bytes` replaces the cached tree. It
  is the redacted `UiNode` tree from `AndroidGuiWireCodec.encodeUiTree`.
  The relay stores it as sent, in memory only.

While `paused`, the relay neither delivers nor queues commands.

The answer is `{device_id, state, queued}`.

### `POST /api/devices/commands/poll` → `200`

```json
{ "max": 4, "wait_ms": 20000 }
```

Both keys are optional. `max` defaults to 1 and is clamped to `1..=4`.
`wait_ms` defaults to 0 and is clamped to `max_wait_ms`. An empty body
means `{}`.

The poll returns as soon as at least one command can be delivered, or when
the wait ends:

```json
{ "commands": [ { "command_id": "cmd_17",
                  "action": { "action": "click_node", "node_id": "send" },
                  "created_at_ms": 1764590000000,
                  "expires_at_ms": 1764590060000 } ] }
```

Each command is delivered once. A newer poll by the same device, or a new
registration, makes an older waiting poll return `{"commands": []}`. When
the session ends, a waiting poll returns `410`, or `409` when the ending
call was a profile mismatch. When the waiting places are full, a poll that
would wait returns at once with
`{"commands": [], "retry_after_ms": 2000}`.

### `POST /api/devices/commands/<command_id>/result` → `200`

```json
{ "outcome": "executed", "message": "optional, ≤ 512 bytes", "screen": { ... } }
```

- `outcome` is one of `executed`, `denied`, `needs_confirmation` or
  `failed`. Only the relay sets `expired`.
- `screen` works as in a heartbeat.
- The answer is `{command, replayed}`.
- A retried report changes nothing and answers `replayed: true`.
- A delivered command that expired before its report is still recorded with
  the phone's outcome.
- A command never delivered to the phone (queued, or expired while queued)
  is `404 unknown_command`.

## Operator calls

### `GET /api/devices` → `200`

`{devices: [...]}`, newest first. A live row has these fields:

```
device_id, session: "live", label, app_version, capabilities, state,
online, registered_at_ms, last_seen_ms, active_package, queued,
delivered, screen_captured_at_ms, screen_bytes
```

An ended row has only `device_id`, `session: "ended"`, `reason` and
`ended_at_ms`.

### `GET /api/devices/<device_id>/screen` → `200`

The answer is
`{device_id, state, active_package, captured_at_ms, screen, commands}`.

- `screen` is the cached tree, or `null`.
- `commands` lists recent commands, newest first, each with
  `command_id`, `action` (redacted), `created_at_ms` and `status`, plus
  `delivered_at_ms`, `finished_at_ms`/`outcome`/`message`, or
  `expired_at_ms`/`delivered`, by status.
- An ended session answers `410`; an unknown device answers `404`.

### `POST /api/devices/<device_id>/commands` → `202`

```json
{ "action": { "action": "input_text", "node_id": "n1", "text": "hello" } }
```

The answer is `{command}` (redacted view, `status: "queued"`). The call is
refused with:

- `409 device_paused` while the phone is paused;
- `409 unsupported_action` for a kind the phone did not register;
- `429 queue_full` when the device already has `max_pending_commands`;
- `410` when the session has ended;
- `404` for an unknown device.

### `POST /api/devices/<device_id>/revoke` → `200`

The body is empty or `{}`. The call ends the session at once: pending
commands are dropped, the screen is wiped, and waiting polls return. The
answer is `{device_id, session: "ended", reason: "revoked", cancelled}`.
Revoking an ended session again answers `cancelled: 0`; an unknown device
answers `404`.

## Audit

Each event writes one line to the server log:

```
serve: devices: <event> <device_id> [details]
```

The events are `registered`, `queued`, `result`, `revoked`,
`profile_mismatch` and `token_revoked`. Details are fixed words only:
`action=<kind>`, `outcome=<outcome>`, `cancelled=<n>`, `replaced=true`. No
log line holds a token, a profile id, a typed text or a screen.

## What changed from the first Android relay draft (spawn-android #12)

- The device id comes from the token, not the body. Every route is fixed
  (`/api/devices/heartbeat`, `/api/devices/commands/poll`,
  `/api/devices/commands/<id>/result`), so a device can only act as itself.
- Every device call names its profile, and a mismatch ends the session
  (`409`, then `410`). An enabled relay can no longer follow a profile
  switch silently.
- A command's `action` is the flat `android_gui` v1 object the phone's
  codec already parses. It replaces the `action` + `params` pair.
- Readiness is one state, `ready` or `paused`, in place of the old boolean
  flags. The emergency stop is the phone revoking its own session
  (`POST /api/devices/<id>/revoke`). It replaces the
  `emergency_stopped` flag, and the server drops every pending command
  at once.
- Polls are bounded long polls (`wait_ms` ≤ 20 s, at most 4 waiting).
  They replace fixed-interval short polls.
