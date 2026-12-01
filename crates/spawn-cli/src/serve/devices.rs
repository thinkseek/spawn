//! Phone remote control: the relay between a phone that offers its screen
//! (Spawn Android) and the operators who act on it
//! (docs/device-remote-control-protocol.md is the contract).
//!
//! The phone speaks first and only outbound: it registers with its own
//! `sd1.` operator device token and the id of the server profile it is
//! using (`X-Spawn-Profile-Id`), reports its state and screen tree by
//! heartbeat, long-polls for commands and reports each command's result.
//! An operator lists the phones, reads one's screen, queues a command for
//! it, or revokes its session. Eight out-of-table routes under
//! `/api/devices`, dispatched before [`super::ROUTES`]:
//!
//! - device side: `POST /api/devices/register`, `POST /api/devices/heartbeat`,
//!   `POST /api/devices/commands/poll`, `POST /api/devices/commands/<id>/result`;
//! - operator side: `GET /api/devices`, `GET /api/devices/<device_id>/screen`,
//!   `POST /api/devices/<device_id>/commands`, `POST /api/devices/<device_id>/revoke`
//!   (the phone may revoke its own session there too).
//!
//! Every request is authorized against the store itself
//! ([`device_auth::DeviceLookup::Authoritative`]): a revoked token is
//! refused at once, not after the cache's seconds, and revoking a device
//! token ends its relay session ([`token_revoked`]).
//!
//! The relay is memory only: nothing is written to the database, and a
//! restart forgets every session (the phone is told `404 not_registered`
//! and registers again). Everything is bounded ([`Limits`]): devices,
//! commands per device, screen bytes, the poll's wait and the number of
//! polls waiting at once, so the 1-CPU, 1 GiB control plane keeps its
//! request workers. A session ends (its queued and delivered commands
//! dropped, its screen tree wiped) when it is revoked, when its device
//! token is revoked, or when a device call names another profile; the
//! phone is then told `410 session_ended` (`409 profile_mismatch` on the
//! call that named the other profile) and must stop and clear what it
//! holds. Logs name events, device ids and action kinds only: never a
//! token, a profile id, a typed text or a screen.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use spawn_postgres::validate_device_id;
use tiny_http::{Header, Method, Request};

use super::auth_token::AuthPrincipal;
use super::{
    Shared, access, authorize_mutation_request, device_auth, header, is_json, json_response,
    not_allowed, now_ms, refuse,
};

/// The header naming the server profile the phone is using.
pub(super) const PROFILE_HEADER: &str = "X-Spawn-Profile-Id";

/// The most bytes a request body may hold: a screen tree and its envelope.
const MAX_BODY_BYTES: usize = Limits::DEFAULT.max_screen_bytes + 32 * 1024;

/// How long a poll refused a waiting place is told to wait before the next.
const RETRY_AFTER_MS: u64 = 2_000;

/// What the relay holds at most, and how long.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// Sessions, live and ended, at once.
    max_devices: usize,
    /// Commands queued or delivered, per device.
    max_pending: usize,
    /// Finished commands kept per device for the operator's view.
    max_finished: usize,
    /// Bytes of one screen tree, as JSON.
    max_screen_bytes: usize,
    /// Commands one poll takes at most.
    max_poll_batch: usize,
    /// The longest a poll waits for a command.
    max_wait: Duration,
    /// Polls waiting at once, every device together.
    max_waiters: usize,
    /// A command not finished this long after it was queued expires.
    command_ttl_ms: i64,
    /// A session not heard from this long is forgotten.
    session_ttl_ms: i64,
    /// An ended session is remembered this long, to tell the phone why.
    ended_ttl_ms: i64,
    /// A device heard from within this is online.
    online_ms: i64,
}

impl Limits {
    pub(super) const DEFAULT: Self = Self {
        max_devices: 16,
        max_pending: 8,
        max_finished: 16,
        max_screen_bytes: 256 * 1024,
        max_poll_batch: 4,
        max_wait: Duration::from_secs(20),
        max_waiters: 4,
        command_ttl_ms: 60_000,
        session_ttl_ms: 5 * 60_000,
        ended_ttl_ms: 10 * 60_000,
        online_ms: 45_000,
    };
}

/// The process's relay: one per `spawn serve`, as the sessions it holds
/// live in memory only.
static RELAY: LazyLock<Relay> = LazyLock::new(|| Relay::new(Limits::DEFAULT));

/// A device token was revoked (by its id, here or through logout): its
/// relay session, if any, ends.
pub(super) fn token_revoked(device_id: &str) {
    RELAY.token_revoked(device_id, now_ms());
}

// ---------------------------------------------------------------------------
// The android_gui v1 action set (spawn-android `AndroidGuiWireCodec`).
// ---------------------------------------------------------------------------

/// The seven action kinds of android_gui v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ActionKind {
    ScreenObserve,
    ClickNode,
    ClickXy,
    InputText,
    Scroll,
    GlobalAction,
    LaunchApp,
}

impl ActionKind {
    const ALL: [Self; 7] = [
        Self::ScreenObserve,
        Self::ClickNode,
        Self::ClickXy,
        Self::InputText,
        Self::Scroll,
        Self::GlobalAction,
        Self::LaunchApp,
    ];

    const fn wire(self) -> &'static str {
        match self {
            Self::ScreenObserve => "screen_observe",
            Self::ClickNode => "click_node",
            Self::ClickXy => "click_xy",
            Self::InputText => "input_text",
            Self::Scroll => "scroll",
            Self::GlobalAction => "global_action",
            Self::LaunchApp => "launch_app",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.wire() == raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Up,
    Down,
    Left,
    Right,
}

impl Direction {
    const fn wire(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        [Self::Up, Self::Down, Self::Left, Self::Right]
            .into_iter()
            .find(|direction| direction.wire() == raw)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GlobalKind {
    Back,
    Home,
    Recents,
}

impl GlobalKind {
    const fn wire(self) -> &'static str {
        match self {
            Self::Back => "back",
            Self::Home => "home",
            Self::Recents => "recents",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        [Self::Back, Self::Home, Self::Recents]
            .into_iter()
            .find(|kind| kind.wire() == raw)
    }
}

/// The most a coordinate may be (android_gui v1 `MAX_COORD`).
const MAX_COORD: u64 = 65_535;
/// The most code points an `input_text` types (android_gui v1 `MAX_TEXT_RUNES`).
const MAX_TEXT_CHARS: usize = 2_000;
/// The most bytes of a package name (android_gui v1 `MAX_PACKAGE_BYTES`).
const MAX_PACKAGE_BYTES: usize = 255;
/// What an operator's view shows in place of a typed text.
const REDACTED: &str = "[REDACTED]";

/// One android_gui v1 action, as the phone's codec takes it: a flat JSON
/// object, `action` and exactly the keys that action has.
#[derive(Debug, Clone, PartialEq, Eq)]
// `GlobalAction` is the android_gui v1 action kind (`global_action`); the
// name mirrors the wire vocabulary and [`ActionKind::GlobalAction`].
#[allow(clippy::enum_variant_names)]
pub(super) enum Action {
    ScreenObserve,
    ClickNode {
        node_id: String,
    },
    ClickXy {
        x: u64,
        y: u64,
    },
    InputText {
        node_id: String,
        text: String,
    },
    Scroll {
        direction: Direction,
        node_id: Option<String>,
    },
    GlobalAction {
        kind: GlobalKind,
    },
    LaunchApp {
        package_name: String,
    },
}

impl Action {
    const fn kind(&self) -> ActionKind {
        match self {
            Self::ScreenObserve => ActionKind::ScreenObserve,
            Self::ClickNode { .. } => ActionKind::ClickNode,
            Self::ClickXy { .. } => ActionKind::ClickXy,
            Self::InputText { .. } => ActionKind::InputText,
            Self::Scroll { .. } => ActionKind::Scroll,
            Self::GlobalAction { .. } => ActionKind::GlobalAction,
            Self::LaunchApp { .. } => ActionKind::LaunchApp,
        }
    }

    /// The action `value` holds, or why it holds none. A refusal never
    /// repeats a value it was given.
    fn parse(value: &Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or("an action is a JSON object with an `action` name")?;
        let name = object
            .get("action")
            .and_then(Value::as_str)
            .ok_or("an action names its kind in `action`")?;
        let kind = ActionKind::parse(name).ok_or("unknown action kind")?;
        let action = match kind {
            ActionKind::ScreenObserve => {
                exact_keys(object, &["action"], &[])?;
                Self::ScreenObserve
            }
            ActionKind::ClickNode => {
                exact_keys(object, &["action", "node_id"], &[])?;
                Self::ClickNode {
                    node_id: node_id(object, "node_id")?,
                }
            }
            ActionKind::ClickXy => {
                exact_keys(object, &["action", "x", "y"], &[])?;
                Self::ClickXy {
                    x: coordinate(object, "x")?,
                    y: coordinate(object, "y")?,
                }
            }
            ActionKind::InputText => {
                exact_keys(object, &["action", "node_id", "text"], &[])?;
                let text = object
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("input_text: `text` is a string")?;
                if text.chars().count() > MAX_TEXT_CHARS {
                    return Err(format!(
                        "input_text: `text` is at most {MAX_TEXT_CHARS} code points"
                    ));
                }
                Self::InputText {
                    node_id: node_id(object, "node_id")?,
                    text: text.to_string(),
                }
            }
            ActionKind::Scroll => {
                exact_keys(object, &["action", "direction"], &["node_id"])?;
                let direction = object
                    .get("direction")
                    .and_then(Value::as_str)
                    .and_then(Direction::parse)
                    .ok_or("scroll: `direction` is up, down, left or right")?;
                let node_id = if object.contains_key("node_id") {
                    Some(node_id(object, "node_id")?)
                } else {
                    None
                };
                Self::Scroll { direction, node_id }
            }
            ActionKind::GlobalAction => {
                exact_keys(object, &["action", "kind"], &[])?;
                let kind = object
                    .get("kind")
                    .and_then(Value::as_str)
                    .and_then(GlobalKind::parse)
                    .ok_or("global_action: `kind` is back, home or recents")?;
                Self::GlobalAction { kind }
            }
            ActionKind::LaunchApp => {
                exact_keys(object, &["action", "package_name"], &[])?;
                let package_name = object
                    .get("package_name")
                    .and_then(Value::as_str)
                    .filter(|name| is_package_name(name))
                    .ok_or("launch_app: `package_name` is an Android package name")?;
                Self::LaunchApp {
                    package_name: package_name.to_string(),
                }
            }
        };
        Ok(action)
    }

    /// The action as the phone's codec reads it. `redact` replaces a typed
    /// text (an operator's view, never the phone's poll).
    fn wire(&self, redact: bool) -> Value {
        let mut out = Map::new();
        out.insert("action".into(), json!(self.kind().wire()));
        match self {
            Self::ScreenObserve => {}
            Self::ClickNode { node_id } => {
                out.insert("node_id".into(), json!(node_id));
            }
            Self::ClickXy { x, y } => {
                out.insert("x".into(), json!(x));
                out.insert("y".into(), json!(y));
            }
            Self::InputText { node_id, text } => {
                out.insert("node_id".into(), json!(node_id));
                let text = if redact { REDACTED } else { text.as_str() };
                out.insert("text".into(), json!(text));
            }
            Self::Scroll { direction, node_id } => {
                out.insert("direction".into(), json!(direction.wire()));
                if let Some(node_id) = node_id {
                    out.insert("node_id".into(), json!(node_id));
                }
            }
            Self::GlobalAction { kind } => {
                out.insert("kind".into(), json!(kind.wire()));
            }
            Self::LaunchApp { package_name } => {
                out.insert("package_name".into(), json!(package_name));
            }
        }
        Value::Object(out)
    }
}

/// `object` holds every key of `required`, any of `optional`, and no other.
fn exact_keys(
    object: &Map<String, Value>,
    required: &[&str],
    optional: &[&str],
) -> Result<(), String> {
    if let Some(missing) = required.iter().find(|key| !object.contains_key(**key)) {
        return Err(format!("`{missing}` is required"));
    }
    if object
        .keys()
        .any(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
    {
        return Err(format!(
            "unknown field: the keys are {}",
            required
                .iter()
                .chain(optional)
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(())
}

/// A node id: 1 to 128 of `[A-Za-z0-9._:/-]` (android_gui v1).
fn node_id(object: &Map<String, Value>, key: &str) -> Result<String, String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|id| {
            (1..=128).contains(&id.len())
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-')
                })
        })
        .map(str::to_string)
        .ok_or_else(|| format!("`{key}` is 1 to 128 of [A-Za-z0-9._:/-]"))
}

fn coordinate(object: &Map<String, Value>, key: &str) -> Result<u64, String> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .filter(|value| *value <= MAX_COORD)
        .ok_or_else(|| format!("`{key}` is an integer from 0 to {MAX_COORD}"))
}

/// An Android package name: dotted segments, at least two, each a letter
/// then letters, digits or `_`, at most [`MAX_PACKAGE_BYTES`] bytes.
fn is_package_name(name: &str) -> bool {
    let segments: Vec<&str> = name.split('.').collect();
    name.len() <= MAX_PACKAGE_BYTES
        && segments.len() >= 2
        && segments.iter().all(|segment| {
            let mut bytes = segment.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

// ---------------------------------------------------------------------------
// The relay's state.
// ---------------------------------------------------------------------------

/// What the phone says of itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeviceState {
    /// Control is on and the phone can act: commands are delivered.
    Ready,
    /// Control is paused on the phone: nothing is delivered or queued.
    Paused,
}

impl DeviceState {
    const fn wire(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Paused => "paused",
        }
    }
}

/// How the phone says a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Executed,
    Denied,
    NeedsConfirmation,
    Failed,
}

impl Outcome {
    const fn wire(self) -> &'static str {
        match self {
            Self::Executed => "executed",
            Self::Denied => "denied",
            Self::NeedsConfirmation => "needs_confirmation",
            Self::Failed => "failed",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        [
            Self::Executed,
            Self::Denied,
            Self::NeedsConfirmation,
            Self::Failed,
        ]
        .into_iter()
        .find(|outcome| outcome.wire() == raw)
    }
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EndReason {
    /// `POST /api/devices/<id>/revoke`, by an operator or the phone itself.
    Revoked,
    /// A device call named another profile than the one it registered.
    ProfileMismatch,
    /// The device token was revoked.
    TokenRevoked,
}

impl EndReason {
    const fn wire(self) -> &'static str {
        match self {
            Self::Revoked => "revoked",
            Self::ProfileMismatch => "profile_mismatch",
            Self::TokenRevoked => "token_revoked",
        }
    }
}

/// Where a command is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Queued,
    Delivered {
        at_ms: i64,
    },
    Finished {
        at_ms: i64,
        outcome: Outcome,
        message: Option<String>,
    },
    /// Not finished within [`Limits::command_ttl_ms`]: the relay's word,
    /// never the phone's. A delivered one may still be reported.
    Expired {
        at_ms: i64,
        delivered: bool,
    },
}

#[derive(Debug, Clone)]
struct Command {
    id: String,
    action: Action,
    created_at_ms: i64,
    phase: Phase,
}

impl Command {
    const fn pending(&self) -> bool {
        matches!(self.phase, Phase::Queued | Phase::Delivered { .. })
    }

    /// The command as the phone receives it.
    fn delivery(&self, ttl_ms: i64) -> Value {
        json!({
            "command_id": self.id,
            "action": self.action.wire(false),
            "created_at_ms": self.created_at_ms,
            "expires_at_ms": self.created_at_ms.saturating_add(ttl_ms),
        })
    }

    /// The command as an operator sees it (a typed text redacted).
    fn view(&self) -> Value {
        let mut out = json!({
            "command_id": self.id,
            "action": self.action.wire(true),
            "created_at_ms": self.created_at_ms,
        });
        let fields = match &self.phase {
            Phase::Queued => json!({ "status": "queued" }),
            Phase::Delivered { at_ms } => {
                json!({ "status": "delivered", "delivered_at_ms": at_ms })
            }
            Phase::Finished {
                at_ms,
                outcome,
                message,
            } => json!({
                "status": "finished",
                "finished_at_ms": at_ms,
                "outcome": outcome.wire(),
                "message": message,
            }),
            Phase::Expired { at_ms, delivered } => json!({
                "status": "expired",
                "expired_at_ms": at_ms,
                "delivered": delivered,
            }),
        };
        if let (Some(out), Some(fields)) = (out.as_object_mut(), fields.as_object()) {
            out.extend(fields.clone());
        }
        out
    }
}

/// The phone's latest screen tree, kept as the JSON it sent.
#[derive(Debug, Clone)]
struct Screen {
    json: String,
    captured_at_ms: i64,
}

/// What a heartbeat or a result does to the cached screen tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ScreenUpdate {
    /// No `screen` key: the cached tree stays.
    Keep,
    /// `"screen": null`: the cached tree is wiped.
    Clear,
    /// A tree: it replaces the cached one.
    Replace(String),
}

#[derive(Debug)]
struct Session {
    /// Which registration this is: a new one replaces the old.
    serial: u64,
    profile_id: String,
    label: String,
    app_version: Option<String>,
    capabilities: BTreeSet<ActionKind>,
    registered_at_ms: i64,
    last_seen_ms: i64,
    state: DeviceState,
    active_package: Option<String>,
    screen: Option<Screen>,
    /// In the order queued: pending ones, then finished ones kept for view.
    commands: VecDeque<Command>,
    /// The newest poll: an older one still waiting returns empty.
    poller: u64,
}

impl Session {
    fn expire(&mut self, now: i64, ttl_ms: i64) {
        for command in &mut self.commands {
            if command.pending() && now.saturating_sub(command.created_at_ms) > ttl_ms {
                command.phase = Phase::Expired {
                    at_ms: now,
                    delivered: matches!(command.phase, Phase::Delivered { .. }),
                };
            }
        }
    }

    fn pending(&self) -> usize {
        self.commands.iter().filter(|c| c.pending()).count()
    }

    fn queued(&self) -> usize {
        self.commands
            .iter()
            .filter(|c| c.phase == Phase::Queued)
            .count()
    }

    /// Drop the oldest finished commands past `keep`.
    fn trim(&mut self, keep: usize) {
        let mut finished = self.commands.len() - self.pending();
        while finished > keep {
            if let Some(index) = self.commands.iter().position(|c| !c.pending()) {
                self.commands.remove(index);
            }
            finished -= 1;
        }
    }

    /// Deliver up to `max` queued commands.
    fn take(&mut self, max: usize, now: i64, ttl_ms: i64) -> Vec<Value> {
        if self.state == DeviceState::Paused {
            return Vec::new();
        }
        self.commands
            .iter_mut()
            .filter(|c| c.phase == Phase::Queued)
            .take(max)
            .map(|command| {
                command.phase = Phase::Delivered { at_ms: now };
                command.delivery(ttl_ms)
            })
            .collect()
    }

    /// Queue `action` as command `id`, unless the phone does not take its
    /// kind, has paused control, or has a full queue. The command's view.
    fn admit(
        &mut self,
        id: String,
        action: Action,
        now: i64,
        limits: &Limits,
    ) -> Result<(Value, ActionKind), RelayError> {
        self.expire(now, limits.command_ttl_ms);
        let kind = action.kind();
        if !self.capabilities.contains(&kind) {
            return Err(RelayError::Unsupported(kind));
        }
        if self.state == DeviceState::Paused {
            return Err(RelayError::DevicePaused);
        }
        if self.pending() >= limits.max_pending {
            return Err(RelayError::QueueFull);
        }
        let command = Command {
            id,
            action,
            created_at_ms: now,
            phase: Phase::Queued,
        };
        let view = command.view();
        self.commands.push_back(command);
        self.trim(limits.max_finished);
        Ok((view, kind))
    }

    /// The session as an operator's list shows it.
    fn row(&self, device_id: &str, now: i64, limits: &Limits) -> Value {
        let delivered = self
            .commands
            .iter()
            .filter(|c| matches!(c.phase, Phase::Delivered { .. }))
            .count();
        let capabilities: Vec<&str> = self.capabilities.iter().map(|k| k.wire()).collect();
        let online = now.saturating_sub(self.last_seen_ms) <= limits.online_ms;
        let captured_at_ms = self.screen.as_ref().map(|s| s.captured_at_ms);
        let screen_bytes = self.screen.as_ref().map(|s| s.json.len());
        json!({
            "device_id": device_id,
            "session": "live",
            "label": self.label,
            "app_version": self.app_version,
            "capabilities": capabilities,
            "state": self.state.wire(),
            "online": online,
            "registered_at_ms": self.registered_at_ms,
            "last_seen_ms": self.last_seen_ms,
            "active_package": self.active_package,
            "queued": self.queued(),
            "delivered": delivered,
            "screen_captured_at_ms": captured_at_ms,
            "screen_bytes": screen_bytes,
        })
    }

    fn apply_screen(&mut self, update: ScreenUpdate, now: i64) {
        match update {
            ScreenUpdate::Keep => {}
            ScreenUpdate::Clear => self.screen = None,
            ScreenUpdate::Replace(json) => {
                self.screen = Some(Screen {
                    json,
                    captured_at_ms: now,
                });
            }
        }
    }
}

enum Slot {
    Live(Box<Session>),
    Ended { reason: EndReason, at_ms: i64 },
}

struct Devices {
    slots: BTreeMap<String, Slot>,
    /// The last session serial and command number given.
    serial: u64,
    commands: u64,
    /// Polls waiting now.
    waiters: usize,
}

impl Devices {
    fn prune(&mut self, now: i64, limits: &Limits) {
        self.slots.retain(|_, slot| match slot {
            Slot::Live(session) => {
                now.saturating_sub(session.last_seen_ms) <= limits.session_ttl_ms
            }
            Slot::Ended { at_ms, .. } => now.saturating_sub(*at_ms) <= limits.ended_ttl_ms,
        });
    }

    /// The live session `device_id` registered with `profile_id`. A call
    /// naming another profile ends the session.
    fn live(
        &mut self,
        device_id: &str,
        profile_id: &str,
        now: i64,
        limits: &Limits,
    ) -> Result<&mut Session, RelayError> {
        self.prune(now, limits);
        let mismatch = match self.slots.get(device_id) {
            None => return Err(RelayError::NotRegistered),
            Some(Slot::Ended { reason, .. }) => return Err(RelayError::Ended(*reason)),
            Some(Slot::Live(session)) => session.profile_id != profile_id,
        };
        if mismatch {
            self.end(device_id, EndReason::ProfileMismatch, now);
            return Err(RelayError::ProfileMismatch);
        }
        match self.slots.get_mut(device_id) {
            Some(Slot::Live(session)) => {
                session.last_seen_ms = now;
                session.expire(now, limits.command_ttl_ms);
                Ok(session.as_mut())
            }
            _ => Err(RelayError::NotRegistered),
        }
    }

    /// End `device_id`'s live session: its commands and screen go with
    /// it. The commands it still had pending, or `None` when none was live.
    fn end(&mut self, device_id: &str, reason: EndReason, now: i64) -> Option<usize> {
        let Some(Slot::Live(session)) = self.slots.get(device_id) else {
            return None;
        };
        let pending = session.pending();
        self.slots
            .insert(device_id.to_string(), Slot::Ended { reason, at_ms: now });
        audit(reason.wire(), device_id, &format!(" cancelled={pending}"));
        Some(pending)
    }
}

/// A relay call refused, each with its status and its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RelayError {
    /// 400: the request is malformed.
    Invalid(String),
    /// 404 (device side): no session; register again.
    NotRegistered,
    /// 404 (operator side): no such device.
    UnknownDevice,
    /// 404: no delivered command of that id in this session.
    UnknownCommand,
    /// 409 (device side only): the call named another profile; the
    /// session has ended.
    ProfileMismatch,
    /// 409 (operator side): the phone has paused control.
    DevicePaused,
    /// 409 (operator side): the phone did not register this action kind.
    Unsupported(ActionKind),
    /// 410: the session ended; the phone stops and clears what it holds.
    Ended(EndReason),
    /// 413: a screen tree past the limit.
    TooLarge(String),
    /// 429: the device's queue is full.
    QueueFull,
    /// 429: the relay holds as many devices as it may.
    RelayFull,
}

impl RelayError {
    pub(super) const fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) => 400,
            Self::NotRegistered | Self::UnknownDevice | Self::UnknownCommand => 404,
            Self::ProfileMismatch | Self::DevicePaused | Self::Unsupported(_) => 409,
            Self::Ended(_) => 410,
            Self::TooLarge(_) => 413,
            Self::QueueFull | Self::RelayFull => 429,
        }
    }

    pub(super) fn body(&self) -> Value {
        match self {
            Self::Invalid(message) => json!({ "error": "invalid_request", "message": message }),
            Self::NotRegistered => json!({
                "error": "not_registered",
                "message": "no relay session for this device: register again",
            }),
            Self::UnknownDevice => {
                json!({ "error": "unknown_device", "message": "no such device" })
            }
            Self::UnknownCommand => json!({
                "error": "unknown_command",
                "message": "no delivered command of that id in this session",
            }),
            Self::ProfileMismatch => json!({
                "error": "profile_mismatch",
                "message": "this session belongs to another server profile; it has ended: \
                            stop relaying and clear the cached screen and consent",
            }),
            Self::DevicePaused => json!({
                "error": "device_paused",
                "message": "the device has paused remote control",
            }),
            Self::Unsupported(kind) => json!({
                "error": "unsupported_action",
                "message": "the device did not register this action",
                "action": kind.wire(),
            }),
            Self::Ended(reason) => json!({
                "error": "session_ended",
                "reason": reason.wire(),
                "message": "the relay session has ended: stop relaying and clear the cached \
                            screen and consent",
            }),
            Self::TooLarge(message) => json!({ "error": "payload_too_large", "message": message }),
            Self::QueueFull => json!({
                "error": "queue_full",
                "message": "the device's command queue is full",
            }),
            Self::RelayFull => json!({
                "error": "relay_full",
                "message": "the relay holds as many devices as it may; try again later",
            }),
        }
    }
}

/// What a phone registers.
#[derive(Debug, Clone)]
pub(super) struct Registration {
    pub(super) label: String,
    pub(super) app_version: Option<String>,
    pub(super) capabilities: BTreeSet<ActionKind>,
}

/// What a phone reports by heartbeat: its whole state each time.
#[derive(Debug, Clone)]
pub(super) struct Heartbeat {
    pub(super) state: DeviceState,
    pub(super) active_package: Option<String>,
    pub(super) screen: ScreenUpdate,
}

/// What a phone reports of one command.
#[derive(Debug, Clone)]
pub(super) struct Report {
    pub(super) outcome: Outcome,
    pub(super) message: Option<String>,
    pub(super) screen: ScreenUpdate,
}

/// The relay: every session, under one lock, and the condition a waiting
/// poll waits on (any change wakes it).
pub(super) struct Relay {
    limits: Limits,
    devices: Mutex<Devices>,
    changed: Condvar,
}

impl Relay {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            devices: Mutex::new(Devices {
                slots: BTreeMap::new(),
                serial: 0,
                commands: 0,
                waiters: 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Devices> {
        self.devices.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The limits the phone is told at registration.
    fn advertised(&self) -> Value {
        let limits = &self.limits;
        json!({
            "max_screen_bytes": limits.max_screen_bytes,
            "max_body_bytes": MAX_BODY_BYTES,
            "max_pending_commands": limits.max_pending,
            "max_poll_batch": limits.max_poll_batch,
            "max_wait_ms": duration_ms(limits.max_wait),
            "command_ttl_ms": limits.command_ttl_ms,
            "session_ttl_ms": limits.session_ttl_ms,
            "heartbeat_interval_ms": limits.online_ms / 3,
        })
    }

    /// Start a session for `device_id` on `profile_id`. A session it had
    /// (live or ended) is replaced: its commands and screen go.
    pub(super) fn register(
        &self,
        device_id: &str,
        profile_id: &str,
        registration: Registration,
        now: i64,
    ) -> Result<Value, RelayError> {
        let mut devices = self.lock();
        devices.prune(now, &self.limits);
        if !devices.slots.contains_key(device_id) && devices.slots.len() >= self.limits.max_devices
        {
            let oldest_ended = devices
                .slots
                .iter()
                .filter_map(|(id, slot)| match slot {
                    Slot::Ended { at_ms, .. } => Some((*at_ms, id.clone())),
                    Slot::Live(_) => None,
                })
                .min();
            match oldest_ended {
                Some((_, id)) => {
                    devices.slots.remove(&id);
                }
                None => return Err(RelayError::RelayFull),
            }
        }
        devices.serial += 1;
        let serial = devices.serial;
        let replaced = matches!(devices.slots.get(device_id), Some(Slot::Live(_)));
        devices.slots.insert(
            device_id.to_string(),
            Slot::Live(Box::new(Session {
                serial,
                profile_id: profile_id.to_string(),
                label: registration.label,
                app_version: registration.app_version,
                capabilities: registration.capabilities,
                registered_at_ms: now,
                last_seen_ms: now,
                state: DeviceState::Paused,
                active_package: None,
                screen: None,
                commands: VecDeque::new(),
                poller: 0,
            })),
        );
        drop(devices);
        self.changed.notify_all();
        audit(
            "registered",
            device_id,
            if replaced { " replaced=true" } else { "" },
        );
        Ok(json!({
            "device_id": device_id,
            "state": DeviceState::Paused.wire(),
            "limits": self.advertised(),
        }))
    }

    pub(super) fn heartbeat(
        &self,
        device_id: &str,
        profile_id: &str,
        beat: Heartbeat,
        now: i64,
    ) -> Result<Value, RelayError> {
        let mut devices = self.lock();
        let answer = devices
            .live(device_id, profile_id, now, &self.limits)
            .map(|session| {
                session.state = beat.state;
                session.active_package = beat.active_package;
                session.apply_screen(beat.screen, now);
                json!({
                    "device_id": device_id,
                    "state": session.state.wire(),
                    "queued": session.queued(),
                })
            });
        drop(devices);
        self.changed.notify_all();
        answer
    }

    /// Deliver up to `max` queued commands, waiting at most `wait` (and
    /// [`Limits::max_wait`]) for one when none is queued. A poll past the
    /// [`Limits::max_waiters`] waiting already returns at once with
    /// `retry_after_ms`; a newer poll of the same device, a new
    /// registration or the session's end ends the wait.
    pub(super) fn poll(
        &self,
        device_id: &str,
        profile_id: &str,
        max: usize,
        wait: Duration,
        now: i64,
    ) -> Result<Value, RelayError> {
        let started = Instant::now();
        let deadline = started + wait.min(self.limits.max_wait);
        let max = max.clamp(1, self.limits.max_poll_batch);
        let ttl = self.limits.command_ttl_ms;
        let empty = |retry: Option<u64>| match retry {
            Some(ms) => json!({ "commands": [], "retry_after_ms": ms }),
            None => json!({ "commands": [] }),
        };
        let mut devices = self.lock();
        let first = devices
            .live(device_id, profile_id, now, &self.limits)
            .map(|session| {
                session.poller += 1;
                (session.serial, session.poller, session.take(max, now, ttl))
            });
        let (serial, ticket, taken) = match first {
            Ok(first) => first,
            Err(error) => {
                // A profile mismatch ended the session: a poll waiting on
                // it is told now.
                drop(devices);
                self.changed.notify_all();
                return Err(error);
            }
        };
        // An older poll of this device still waiting is superseded: it
        // returns empty now.
        self.changed.notify_all();
        if !taken.is_empty() || wait.is_zero() {
            return Ok(json!({ "commands": taken }));
        }
        if devices.waiters >= self.limits.max_waiters {
            return Ok(empty(Some(RETRY_AFTER_MS)));
        }
        devices.waiters += 1;
        let answer = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break Ok(empty(None));
            }
            devices = self
                .changed
                .wait_timeout(devices, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            let now = now.saturating_add(duration_ms(started.elapsed()));
            match devices.slots.get_mut(device_id) {
                Some(Slot::Live(session)) if session.serial == serial => {
                    if session.poller != ticket {
                        break Ok(empty(None));
                    }
                    session.expire(now, ttl);
                    let taken = session.take(max, now, ttl);
                    if !taken.is_empty() {
                        session.last_seen_ms = now;
                        break Ok(json!({ "commands": taken }));
                    }
                }
                Some(Slot::Ended { reason, .. }) => break Err(RelayError::Ended(*reason)),
                // Registered again (this poll's session replaced), or forgotten.
                _ => break Ok(empty(None)),
            }
        };
        devices.waiters -= 1;
        answer
    }

    pub(super) fn report(
        &self,
        device_id: &str,
        profile_id: &str,
        command_id: &str,
        report: Report,
        now: i64,
    ) -> Result<Value, RelayError> {
        let mut devices = self.lock();
        let keep = self.limits.max_finished;
        let answer = devices
            .live(device_id, profile_id, now, &self.limits)
            .and_then(|session| {
                let command = session
                    .commands
                    .iter_mut()
                    .find(|c| c.id == command_id)
                    .ok_or(RelayError::UnknownCommand)?;
                let replayed = match command.phase {
                    // Never delivered: not the phone's to report.
                    Phase::Queued
                    | Phase::Expired {
                        delivered: false, ..
                    } => return Err(RelayError::UnknownCommand),
                    // A late report of a delivered command still says what
                    // the phone did.
                    Phase::Delivered { .. }
                    | Phase::Expired {
                        delivered: true, ..
                    } => {
                        command.phase = Phase::Finished {
                            at_ms: now,
                            outcome: report.outcome,
                            message: report.message,
                        };
                        false
                    }
                    Phase::Finished { .. } => true,
                };
                let view = command.view();
                let kind = command.action.kind().wire();
                session.apply_screen(report.screen, now);
                session.trim(keep);
                if !replayed {
                    audit(
                        "result",
                        device_id,
                        &format!(" action={kind} outcome={}", report.outcome.wire()),
                    );
                }
                Ok(json!({ "command": view, "replayed": replayed }))
            });
        drop(devices);
        self.changed.notify_all();
        answer
    }

    /// An operator queues `action` for `device_id`.
    pub(super) fn enqueue(
        &self,
        device_id: &str,
        action: Action,
        now: i64,
    ) -> Result<Value, RelayError> {
        let mut devices = self.lock();
        devices.prune(now, &self.limits);
        devices.commands += 1;
        let id = format!("cmd_{}", devices.commands);
        let answer = match devices.slots.get_mut(device_id) {
            None => Err(RelayError::UnknownDevice),
            Some(Slot::Ended { reason, .. }) => Err(RelayError::Ended(*reason)),
            Some(Slot::Live(session)) => session.admit(id, action, now, &self.limits).map(|view| {
                audit("queued", device_id, &format!(" action={}", view.1.wire()));
                json!({ "command": view.0 })
            }),
        };
        drop(devices);
        self.changed.notify_all();
        answer
    }

    /// End `device_id`'s session (revocation of consent, by an operator or
    /// the phone): pending commands are dropped, the screen wiped. Ending
    /// an ended session again changes nothing.
    pub(super) fn revoke(&self, device_id: &str, now: i64) -> Result<Value, RelayError> {
        let mut devices = self.lock();
        devices.prune(now, &self.limits);
        let answer = match devices.slots.get(device_id) {
            None => Err(RelayError::UnknownDevice),
            Some(Slot::Ended { reason, .. }) => Ok(json!({
                "device_id": device_id,
                "session": "ended",
                "reason": reason.wire(),
                "cancelled": 0,
            })),
            Some(Slot::Live(_)) => {
                let cancelled = devices
                    .end(device_id, EndReason::Revoked, now)
                    .unwrap_or_default();
                Ok(json!({
                    "device_id": device_id,
                    "session": "ended",
                    "reason": EndReason::Revoked.wire(),
                    "cancelled": cancelled,
                }))
            }
        };
        drop(devices);
        self.changed.notify_all();
        answer
    }

    pub(super) fn token_revoked(&self, device_id: &str, now: i64) {
        let mut devices = self.lock();
        devices.end(device_id, EndReason::TokenRevoked, now);
        drop(devices);
        self.changed.notify_all();
    }

    /// Every device the relay holds, newest first.
    pub(super) fn list(&self, now: i64) -> Value {
        let mut devices = self.lock();
        devices.prune(now, &self.limits);
        let mut rows: Vec<(i64, Value)> = devices
            .slots
            .iter_mut()
            .map(|(device_id, slot)| match slot {
                Slot::Live(session) => {
                    session.expire(now, self.limits.command_ttl_ms);
                    (
                        session.last_seen_ms,
                        session.row(device_id, now, &self.limits),
                    )
                }
                Slot::Ended { reason, at_ms } => (
                    *at_ms,
                    json!({
                        "device_id": device_id,
                        "session": "ended",
                        "reason": reason.wire(),
                        "ended_at_ms": at_ms,
                    }),
                ),
            })
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.0));
        let rows: Vec<Value> = rows.into_iter().map(|(_, row)| row).collect();
        json!({ "devices": rows })
    }

    /// One device's cached screen tree and its recent commands, newest first.
    pub(super) fn screen(&self, device_id: &str, now: i64) -> Result<Value, RelayError> {
        let mut devices = self.lock();
        devices.prune(now, &self.limits);
        match devices.slots.get_mut(device_id) {
            None => Err(RelayError::UnknownDevice),
            Some(Slot::Ended { reason, .. }) => Err(RelayError::Ended(*reason)),
            Some(Slot::Live(session)) => {
                session.expire(now, self.limits.command_ttl_ms);
                let screen: Option<Value> = session
                    .screen
                    .as_ref()
                    .and_then(|s| serde_json::from_str(&s.json).ok());
                let captured_at_ms = session.screen.as_ref().map(|s| s.captured_at_ms);
                let commands: Vec<Value> =
                    session.commands.iter().rev().map(Command::view).collect();
                Ok(json!({
                    "device_id": device_id,
                    "state": session.state.wire(),
                    "active_package": session.active_package,
                    "captured_at_ms": captured_at_ms,
                    "screen": screen,
                    "commands": commands,
                }))
            }
        }
    }
}

fn duration_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// One audit line: an event, a device id (`dev_<16 hex>`, checked before
/// any call) and fixed-vocabulary details. Never a token, a profile id, a
/// text or a screen.
fn audit(event: &str, device_id: &str, detail: &str) {
    eprintln!("serve: devices: {event} {device_id}{detail}");
}

// ---------------------------------------------------------------------------
// Request bodies.
// ---------------------------------------------------------------------------

fn invalid(message: impl Into<String>) -> RelayError {
    RelayError::Invalid(message.into())
}

/// A printable, non-blank string of at most `max` bytes, or why not.
fn short_text(value: &Value, key: &str, max: usize) -> Result<String, RelayError> {
    value
        .as_str()
        .filter(|text| {
            !text.trim().is_empty()
                && text.len() <= max
                && !text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        })
        .map(str::to_string)
        .ok_or_else(|| {
            invalid(format!(
                "`{key}` is a non-blank string of at most {max} bytes with no control character"
            ))
        })
}

fn body_keys(body: &Map<String, Value>, allowed: &[&str]) -> Result<(), RelayError> {
    exact_keys(body, &[], allowed).map_err(invalid)
}

/// `screen` in a heartbeat or result: absent, `null`, or a tree (a JSON
/// object) of at most `max` bytes.
fn screen_update(body: &Map<String, Value>, max: usize) -> Result<ScreenUpdate, RelayError> {
    match body.get("screen") {
        None => Ok(ScreenUpdate::Keep),
        Some(Value::Null) => Ok(ScreenUpdate::Clear),
        Some(tree @ Value::Object(_)) => {
            let json = tree.to_string();
            if json.len() > max {
                return Err(RelayError::TooLarge(format!(
                    "the screen tree is over {max} bytes"
                )));
            }
            Ok(ScreenUpdate::Replace(json))
        }
        Some(_) => Err(invalid("`screen` is a screen tree (a JSON object) or null")),
    }
}

fn active_package(body: &Map<String, Value>) -> Result<Option<String>, RelayError> {
    match body.get("active_package") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(name)) if is_package_name(name) => Ok(Some(name.clone())),
        Some(_) => Err(invalid(
            "`active_package` is an Android package name or null",
        )),
    }
}

pub(super) fn parse_registration(
    body: &Map<String, Value>,
    label: &str,
) -> Result<Registration, RelayError> {
    body_keys(body, &["app_version", "capabilities"])?;
    let app_version = body
        .get("app_version")
        .map(|value| short_text(value, "app_version", 32))
        .transpose()?;
    let capabilities = body
        .get("capabilities")
        .and_then(Value::as_array)
        .filter(|list| !list.is_empty())
        .ok_or_else(|| invalid("`capabilities` lists the action kinds the device takes"))?
        .iter()
        .map(|kind| {
            kind.as_str()
                .and_then(ActionKind::parse)
                .ok_or_else(|| invalid("`capabilities` holds an unknown action kind"))
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(Registration {
        label: label.to_string(),
        app_version,
        capabilities,
    })
}

pub(super) fn parse_heartbeat(
    body: &Map<String, Value>,
    max_screen: usize,
) -> Result<Heartbeat, RelayError> {
    body_keys(body, &["state", "active_package", "screen"])?;
    let state = match body.get("state").and_then(Value::as_str) {
        Some("ready") => DeviceState::Ready,
        Some("paused") => DeviceState::Paused,
        _ => return Err(invalid("`state` is ready or paused")),
    };
    Ok(Heartbeat {
        state,
        active_package: active_package(body)?,
        screen: screen_update(body, max_screen)?,
    })
}

/// A poll's `max` (default 1) and `wait_ms` (default 0, clamped to the
/// relay's longest wait).
pub(super) fn parse_poll(body: &Map<String, Value>) -> Result<(usize, Duration), RelayError> {
    body_keys(body, &["max", "wait_ms"])?;
    let max = match body.get("max") {
        None => 1,
        Some(value) => value
            .as_u64()
            .filter(|max| *max >= 1)
            .and_then(|max| usize::try_from(max).ok())
            .ok_or_else(|| invalid("`max` is a positive integer"))?,
    };
    let wait = match body.get("wait_ms") {
        None => Duration::ZERO,
        Some(value) => Duration::from_millis(
            value
                .as_u64()
                .ok_or_else(|| invalid("`wait_ms` is a non-negative integer"))?,
        ),
    };
    Ok((max, wait))
}

pub(super) fn parse_report(
    body: &Map<String, Value>,
    max_screen: usize,
) -> Result<Report, RelayError> {
    body_keys(body, &["outcome", "message", "screen"])?;
    let outcome = body
        .get("outcome")
        .and_then(Value::as_str)
        .and_then(Outcome::parse)
        .ok_or_else(|| invalid("`outcome` is executed, denied, needs_confirmation or failed"))?;
    let message = match body.get("message") {
        None | Some(Value::Null) => None,
        Some(value) => Some(short_text(value, "message", 512)?),
    };
    Ok(Report {
        outcome,
        message,
        screen: screen_update(body, max_screen)?,
    })
}

pub(super) fn parse_enqueue(body: &Map<String, Value>) -> Result<Action, RelayError> {
    body_keys(body, &["action"])?;
    let action = body
        .get("action")
        .ok_or_else(|| invalid("`action` is required"))?;
    Action::parse(action).map_err(invalid)
}

/// A profile id: 1 to 128 of `[A-Za-z0-9._:-]`.
fn valid_profile_id(raw: &str) -> bool {
    (1..=128).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

// ---------------------------------------------------------------------------
// HTTP.
// ---------------------------------------------------------------------------

/// The `/api/devices` routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route<'a> {
    List,
    Register,
    Heartbeat,
    Poll,
    Result { command_id: &'a str },
    Enqueue { device_id: &'a str },
    Revoke { device_id: &'a str },
    Screen { device_id: &'a str },
}

impl Route<'_> {
    const fn is_read(self) -> bool {
        matches!(self, Self::List | Self::Screen { .. })
    }
}

/// The relay route `path` names, if any. A path under `/api/devices` that
/// names none falls through to the router's 404.
pub(super) fn parse_route(path: &str) -> Option<Route<'_>> {
    if path == "/api/devices" {
        return Some(Route::List);
    }
    let rest = path.strip_prefix("/api/devices/")?;
    match rest {
        "register" => return Some(Route::Register),
        "heartbeat" => return Some(Route::Heartbeat),
        "commands/poll" => return Some(Route::Poll),
        _ => {}
    }
    if let Some(tail) = rest.strip_prefix("commands/") {
        let (command_id, leaf) = tail.split_once('/')?;
        return (leaf == "result" && !command_id.is_empty())
            .then_some(Route::Result { command_id });
    }
    let (device_id, leaf) = rest.split_once('/')?;
    if device_id.is_empty() {
        return None;
    }
    match leaf {
        "commands" => Some(Route::Enqueue { device_id }),
        "revoke" => Some(Route::Revoke { device_id }),
        "screen" => Some(Route::Screen { device_id }),
        _ => None,
    }
}

/// One refusal or answer: a status and a JSON body.
type Answer = (u16, Value);

fn refusal(error: &RelayError) -> Answer {
    (error.status(), error.body())
}

/// Answer one relay request (module doc).
pub(super) fn respond(
    request: Request,
    route: Route<'_>,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    respond_with(&RELAY, request, route, query, shared)
}

fn respond_with(
    relay: &Relay,
    mut request: Request,
    route: Route<'_>,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    let principal = match access(
        &request,
        query,
        shared,
        device_auth::DeviceLookup::Authoritative,
    ) {
        Ok(principal) => principal,
        Err(reason) => return refuse(request, reason),
    };
    let method_ok = if route.is_read() {
        matches!(request.method(), Method::Get | Method::Head)
    } else {
        *request.method() == Method::Post
    };
    if !method_ok {
        let allow = if route.is_read() { "GET" } else { "POST" };
        return request
            .respond(not_allowed(allow))
            .map_err(|error| error.to_string());
    }
    let now = now_ms();
    let (status, body) = match answer(relay, &mut request, route, &principal, shared, now) {
        Ok(reply) | Err(reply) => reply,
    };
    let no_store = Header::from_bytes("Cache-Control", "no-store").expect("static header is valid");
    request
        .respond(json_response(status, &body).with_header(no_store))
        .map_err(|error| error.to_string())
}

fn answer(
    relay: &Relay,
    request: &mut Request,
    route: Route<'_>,
    principal: &AuthPrincipal,
    shared: &Shared,
    now: i64,
) -> Result<Answer, Answer> {
    match route {
        Route::Register => device_call(request, principal, |device, body| {
            parse_registration(body, device.label)
                .and_then(|r| relay.register(device.id, device.profile, r, now))
                .map(|reply| (201, reply))
        }),
        Route::Heartbeat => device_call(request, principal, |device, body| {
            parse_heartbeat(body, relay.limits.max_screen_bytes)
                .and_then(|beat| relay.heartbeat(device.id, device.profile, beat, now))
                .map(|reply| (200, reply))
        }),
        Route::Poll => device_call(request, principal, |device, body| {
            parse_poll(body)
                .and_then(|(max, wait)| relay.poll(device.id, device.profile, max, wait, now))
                .map(|reply| (200, reply))
        }),
        Route::Result { command_id } => device_call(request, principal, |device, body| {
            parse_report(body, relay.limits.max_screen_bytes)
                .and_then(|report| relay.report(device.id, device.profile, command_id, report, now))
                .map(|reply| (200, reply))
        }),
        Route::List => {
            operator(request, route, principal, shared)?;
            Ok((200, relay.list(now)))
        }
        Route::Screen { device_id } => {
            operator(request, route, principal, shared)?;
            relay
                .screen(&known_device(device_id)?, now)
                .map(|reply| (200, reply))
                .map_err(|error| refusal(&error))
        }
        Route::Enqueue { device_id } => {
            operator(request, route, principal, shared)?;
            let device_id = known_device(device_id)?;
            let body = read_json(request)?;
            parse_enqueue(&body)
                .and_then(|action| relay.enqueue(&device_id, action, now))
                .map(|reply| (202, reply))
                .map_err(|error| refusal(&error))
        }
        Route::Revoke { device_id } => {
            operator(request, route, principal, shared)?;
            let device_id = known_device(device_id)?;
            let body = read_json(request)?;
            body_keys(&body, &[])
                .and_then(|()| relay.revoke(&device_id, now))
                .map(|reply| (200, reply))
                .map_err(|error| refusal(&error))
        }
    }
}

/// Who makes a device-side call: the device its token names, with that
/// token's label, on the profile the call names.
struct Caller<'a> {
    id: &'a str,
    label: &'a str,
    profile: &'a str,
}

/// A device-side call: the caller ([`device_caller`]), its profile
/// ([`named_profile`]) and its body, in that order, then `call`.
fn device_call(
    request: &mut Request,
    principal: &AuthPrincipal,
    call: impl FnOnce(&Caller<'_>, &Map<String, Value>) -> Result<Answer, RelayError>,
) -> Result<Answer, Answer> {
    let (id, label) = device_caller(principal)?;
    let profile = named_profile(request)?;
    let body = read_json(request)?;
    let caller = Caller {
        id,
        label,
        profile: &profile,
    };
    call(&caller, &body).map_err(|error| refusal(&error))
}

/// An operator's call: a principal that may act (owner, admin token or an
/// operator device), and for a write the guards every person's write
/// passes (a device cookie needs this page's own Origin).
fn operator(
    request: &Request,
    route: Route<'_>,
    principal: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), Answer> {
    if !principal.can_mutate() {
        return Err((
            403,
            json!({
                "error": "operator_required",
                "message": "the device relay is for operators only",
            }),
        ));
    }
    if route.is_read() {
        return Ok(());
    }
    authorize_mutation_request(request, principal, shared, "a device relay write")
        .map_err(|(status, message)| (status, json!({ "error": "forbidden", "message": message })))
}

/// A device id as the path gives it: `dev_<16 hex>`, else no such device.
fn known_device(raw: &str) -> Result<String, Answer> {
    validate_device_id(raw)
        .map(|()| raw.to_string())
        .map_err(|_| refusal(&RelayError::UnknownDevice))
}

/// The device a device-side call comes from: an operator device token,
/// presented as a bearer (never a browser cookie).
fn device_caller(principal: &AuthPrincipal) -> Result<(&str, &str), Answer> {
    match principal {
        AuthPrincipal::DeviceOperator {
            device_id,
            label,
            via_cookie: false,
        } => Ok((device_id.as_str(), label.as_str())),
        _ => Err((
            403,
            json!({
                "error": "device_token_required",
                "message": "a device call is made with the device's own operator `sd1.` token \
                            as a bearer",
            }),
        )),
    }
}

/// The profile the call names ([`PROFILE_HEADER`]). Never repeated back.
fn named_profile(request: &Request) -> Result<String, Answer> {
    header(request, PROFILE_HEADER)
        .map(str::trim)
        .filter(|raw| valid_profile_id(raw))
        .map(str::to_string)
        .ok_or_else(|| {
            refusal(&invalid(format!(
                "a device call names its server profile in {PROFILE_HEADER}: 1 to 128 of \
                 [A-Za-z0-9._:-]"
            )))
        })
}

/// The request's JSON object body, at most [`MAX_BODY_BYTES`]; an empty
/// body is `{}`. A body needs `Content-Type: application/json`.
fn read_json(request: &mut Request) -> Result<Map<String, Value>, Answer> {
    use std::io::Read;
    let too_big = || {
        refusal(&RelayError::TooLarge(format!(
            "the body is over {MAX_BODY_BYTES} bytes"
        )))
    };
    if request
        .body_length()
        .is_some_and(|length| length > MAX_BODY_BYTES)
    {
        return Err(too_big());
    }
    let json_type = is_json(header(request, "Content-Type"));
    let mut body = Vec::new();
    let limit = u64::try_from(MAX_BODY_BYTES).unwrap_or(u64::MAX) + 1;
    Read::take(request.as_reader(), limit)
        .read_to_end(&mut body)
        .map_err(|_| refusal(&invalid("the body could not be read")))?;
    if body.len() > MAX_BODY_BYTES {
        return Err(too_big());
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    if !json_type {
        return Err((
            415,
            json!({
                "error": "unsupported_media_type",
                "message": "a body is JSON (Content-Type: application/json)",
            }),
        ));
    }
    match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(refusal(&invalid("the body is a JSON object"))),
        Err(_) => Err(refusal(&invalid("the body is not JSON"))),
    }
}

#[cfg(test)]
mod tests;
