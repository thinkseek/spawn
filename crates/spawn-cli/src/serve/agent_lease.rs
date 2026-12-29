//! Multi-operator live presence and single-holder control lease store for `spawn serve`.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use super::agent_lease_verified::{
    SpawnAgentControlLeaseControlAction as ControlAction,
    SpawnAgentControlLeaseHolderRelation as HolderRelation,
    SpawnAgentControlLeaseLeaseDecision as LeaseDecision,
    spawn_agent_control_lease_compute_expiry_ms, spawn_agent_control_lease_decide_control_lease,
};
use super::auth_token::{self, AuthPrincipal, current_epoch_ms};
use super::lock::lock;

pub(super) const LEASE_TTL: Duration = Duration::from_mins(1);
pub(super) const PRESENCE_TTL: Duration = Duration::from_secs(45);
pub(super) const MAX_TRACKED_AGENTS: usize = 512;
pub(super) const MAX_VIEWERS_PER_AGENT: usize = 32;
pub(super) const MAX_LEASE_EVENTS: usize = 12;
pub(super) type LeaseResult = Result<Value, (u16, Value)>;
pub(super) type Actor = (String, String, &'static str);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum LeaseAction {
    Acquire {},
    Renew {},
    Release {},
    Takeover {
        #[serde(default)]
        reason: Option<String>,
    },
    Heartbeat {},
}

pub(super) fn actor_of(p: &AuthPrincipal) -> Actor {
    let (id, raw, fb, role) = match p {
        AuthPrincipal::LocalOwner => ("local_owner".into(), "Owner (local)", "", "operator"),
        AuthPrincipal::AdminToken => ("admin".into(), "Admin", "", "operator"),
        AuthPrincipal::DeviceOperator {
            device_id, label, ..
        } => (
            format!("device:{device_id}"),
            label.as_str(),
            device_id.as_str(),
            "operator",
        ),
        AuthPrincipal::DeviceViewer {
            device_id, label, ..
        } => (
            format!("device:{device_id}"),
            label.as_str(),
            device_id.as_str(),
            "viewer",
        ),
        AuthPrincipal::ReadOnlyViewer { .. } => ("viewer".into(), "Viewer", "", "viewer"),
    };
    let t = raw.trim();
    (id, if t.is_empty() { fb } else { t }.into(), role)
}

struct Holder(Actor, i64, i64, Instant, Option<String>);
type Viewer = (Actor, i64, Instant);
#[derive(Debug, Clone)]
struct LeaseEvent {
    kind: &'static str,
    actor_id: String,
    label: String,
    previous_actor_id: Option<String>,
    previous_label: Option<String>,
    reason: Option<String>,
    ts_ms: i64,
}
struct State(
    Option<Holder>,
    HashMap<String, Viewer>,
    Instant,
    VecDeque<LeaseEvent>,
);

fn record_event(
    events: &mut VecDeque<LeaseEvent>,
    kind: &'static str,
    actor: &Actor,
    prev: Option<&Holder>,
    reason: Option<String>,
    ts_ms: i64,
) {
    events.push_front(LeaseEvent {
        kind,
        actor_id: actor.0.clone(),
        label: actor.1.clone(),
        previous_actor_id: prev.map(|h| h.0.0.clone()),
        previous_label: prev.map(|h| h.0.1.clone()),
        reason,
        ts_ms,
    });
    events.truncate(MAX_LEASE_EVENTS);
}

fn event_json(ev: &LeaseEvent) -> Value {
    let mut v = json!({
        "kind": ev.kind,
        "actor_id": ev.actor_id,
        "label": ev.label,
        "ts_ms": ev.ts_ms,
    });
    if let Some(pid) = &ev.previous_actor_id {
        v["previous_actor_id"] = json!(pid);
    }
    if let Some(pl) = &ev.previous_label {
        v["previous_label"] = json!(pl);
    }
    if let Some(r) = &ev.reason {
        v["reason"] = json!(r);
    }
    v
}

fn holder_json(h: &Holder) -> Value {
    let mut v =
        json!({ "actor_id": h.0.0, "label": h.0.1, "acquired_at_ms": h.1, "expires_at_ms": h.2 });
    if let Some(r) = &h.4 {
        v["last_takeover_reason"] = json!(r);
    }
    v
}

fn view_json(
    h: Option<&Holder>,
    viewers: &HashMap<String, Viewer>,
    events: &VecDeque<LeaseEvent>,
    p: &AuthPrincipal,
    a: &Actor,
) -> Value {
    let mut vs: Vec<&Viewer> = viewers.values().collect();
    vs.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.0.cmp(&y.0.0)));
    let list: Vec<Value> = vs
        .into_iter()
        .map(|v| json!({ "actor_id": v.0.0, "label": v.0.1, "role": v.0.2, "last_seen_ms": v.1 }))
        .collect();
    let mut out = json!({
        "holder": h.map(holder_json), "viewers": list,
        "you": { "actor_id": a.0, "label": a.1, "role": a.2, "can_control": p.can_mutate(), "is_holder": h.is_some_and(|x| x.0.0 == a.0) }
    });
    if !events.is_empty() {
        out["recent_events"] = Value::Array(
            events
                .iter()
                .take(MAX_LEASE_EVENTS)
                .map(event_json)
                .collect(),
        );
    }
    out
}

fn prune(s: &mut State, now: Instant, wall: i64) -> bool {
    if s.0.as_ref().is_some_and(|h| h.3 <= now)
        && let Some(expired) = s.0.take()
    {
        record_event(&mut s.3, "expired", &expired.0, None, None, wall);
    }
    s.1.retain(|_, v| now.saturating_duration_since(v.2) < PRESENCE_TTL);
    s.0.is_some() || !s.1.is_empty()
}

fn evict_oldest<V>(m: &mut HashMap<String, V>, ts: impl Fn(&V) -> Instant) {
    if let Some(k) = m
        .iter()
        .min_by_key(|(k, v)| (ts(v), *k))
        .map(|(k, _)| k.clone())
    {
        m.remove(&k);
    }
}

fn sanitize_text(raw: &str, max_chars: usize) -> String {
    raw.trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

fn clean_reason(raw: Option<&str>) -> Option<String> {
    let t = sanitize_text(raw?, 120);
    (!t.is_empty()).then_some(t)
}

#[derive(Default)]
pub(super) struct AgentLeaseStore {
    agents: Mutex<HashMap<String, State>>,
}

impl AgentLeaseStore {
    pub(super) fn view(&self, addr: &str, p: &AuthPrincipal) -> Value {
        self.view_at_wall(addr, p, Instant::now(), current_epoch_ms().unwrap_or(0))
    }

    pub(super) fn view_at_wall(
        &self,
        addr: &str,
        p: &AuthPrincipal,
        now: Instant,
        wall: i64,
    ) -> Value {
        let (a, mut map, empty) = (actor_of(p), lock(&self.agents), VecDeque::new());
        if let Some(s) = map.get_mut(addr) {
            if prune(s, now, wall) {
                return view_json(s.0.as_ref(), &s.1, &s.3, p, &a);
            }
            map.remove(addr);
        }
        view_json(None, &HashMap::new(), &empty, p, &a)
    }

    pub(super) fn attach_to_agent_list(&self, agents: &mut Value, p: &AuthPrincipal) {
        let (Some(items), mut map) = (agents.as_array_mut(), lock(&self.agents)) else {
            return;
        };
        if map.is_empty() {
            return;
        }
        let (now, wall, a) = (Instant::now(), current_epoch_ms().unwrap_or(0), actor_of(p));
        for item in items {
            let Some(addr) = item.get("address").and_then(Value::as_str) else {
                continue;
            };
            let Some(s) = map.get_mut(addr) else { continue };
            if !prune(s, now, wall) {
                map.remove(addr);
            } else if let Some(o) = item.as_object_mut() {
                o.insert(
                    "control_lease".into(),
                    view_json(s.0.as_ref(), &s.1, &s.3, p, &a),
                );
            }
        }
    }

    pub(super) fn guard(&self, addr: &str, p: &AuthPrincipal) -> LeaseResult {
        self.apply(addr, p, LeaseAction::Acquire {})
    }

    pub(super) fn heartbeat(&self, addr: &str, p: &AuthPrincipal) {
        let _ = self.apply(addr, p, LeaseAction::Heartbeat {});
    }

    pub(super) fn apply(&self, addr: &str, p: &AuthPrincipal, act: LeaseAction) -> LeaseResult {
        self.apply_at(
            addr,
            p,
            act,
            (Instant::now(), current_epoch_ms().unwrap_or(0)),
        )
    }

    pub(super) fn apply_at(
        &self,
        addr: &str,
        p: &AuthPrincipal,
        act: LeaseAction,
        (now, wall): (Instant, i64),
    ) -> LeaseResult {
        let (action, reason) = match act {
            LeaseAction::Acquire {} => (ControlAction::Acquire, None),
            LeaseAction::Renew {} => (ControlAction::Renew, None),
            LeaseAction::Release {} => (ControlAction::Release, None),
            LeaseAction::Takeover { reason } => (ControlAction::Takeover, reason),
            LeaseAction::Heartbeat {} => (ControlAction::Heartbeat, None),
        };
        // Read-only denial is independent of holder state and must precede presence tracking.
        if matches!(
            spawn_agent_control_lease_decide_control_lease(
                action,
                p.can_mutate(),
                HolderRelation::NoHolder
            ),
            LeaseDecision::DenyReadOnly403
        ) {
            return Err((403, json!({ "error": auth_token::READONLY_MUTATION_ERROR })));
        }
        let (a, mut map) = (actor_of(p), lock(&self.agents));
        if !map.contains_key(addr) && map.len() >= MAX_TRACKED_AGENTS {
            map.retain(|_, s| prune(s, now, wall));
            if map.len() >= MAX_TRACKED_AGENTS {
                evict_oldest(&mut map, |s| s.2);
            }
        }
        let s = map
            .entry(addr.into())
            .or_insert_with(|| State(None, HashMap::new(), now, VecDeque::new()));
        prune(s, now, wall);
        s.2 = now;
        if !s.1.contains_key(&a.0) && s.1.len() >= MAX_VIEWERS_PER_AGENT {
            evict_oldest(&mut s.1, |v| v.2);
        }
        s.1.insert(a.0.clone(), (a.clone(), wall, now));
        let (exp, exp_ms) = (
            now.checked_add(LEASE_TTL).unwrap_or(now),
            spawn_agent_control_lease_compute_expiry_ms(wall, 60_000),
        );
        let holder = match s.0.as_ref() {
            None => HolderRelation::NoHolder,
            Some(h) if h.0.0 == a.0 => HolderRelation::SameActor,
            Some(_) => HolderRelation::OtherActor,
        };
        match spawn_agent_control_lease_decide_control_lease(action, p.can_mutate(), holder) {
            LeaseDecision::AllowHeartbeat => {}
            LeaseDecision::AllowRelease => {
                if s.0.take().is_some() {
                    record_event(&mut s.3, "released", &a, None, None, wall);
                }
            }
            LeaseDecision::AllowAcquire => {
                record_event(&mut s.3, "acquired", &a, None, None, wall);
                s.0 = Some(Holder(a.clone(), wall, exp_ms, exp, None));
            }
            LeaseDecision::AllowRenew => {
                if let Some(h) = s.0.as_mut() {
                    h.0.1.clone_from(&a.1);
                    (h.2, h.3) = (exp_ms, exp);
                }
            }
            LeaseDecision::AllowTakeover => {
                let prev = s.0.take();
                let clean = clean_reason(reason.as_deref());
                eprintln!(
                    "serve: agent_lease takeover addr={} actor={} prev={} reason={}",
                    sanitize_text(addr, 120),
                    sanitize_text(&a.0, 120),
                    sanitize_text(prev.as_ref().map_or("none", |h| h.0.0.as_str()), 120),
                    clean.as_deref().unwrap_or("-"),
                );
                record_event(
                    &mut s.3,
                    "taken_over",
                    &a,
                    prev.as_ref(),
                    clean.clone(),
                    wall,
                );
                s.0 = Some(Holder(a.clone(), wall, exp_ms, exp, clean));
            }
            LeaseDecision::DenyReadOnly403 => {
                return Err((403, json!({ "error": auth_token::READONLY_MUTATION_ERROR })));
            }
            LeaseDecision::DenyConflict409 => {
                if let Some(h) = s.0.as_ref().filter(|h| h.0.0 != a.0) {
                    return Err((
                        409,
                        json!({
                            "error": format!("control lease is held by {}; take over control before sending actions", h.0.1),
                            "code": "lease_held", "holder": holder_json(h), "control_lease": view_json(s.0.as_ref(), &s.1, &s.3, p, &a),
                        }),
                    ));
                }
            }
        }
        Ok(view_json(s.0.as_ref(), &s.1, &s.3, p, &a))
    }
}

#[cfg(test)]
impl AgentLeaseStore {
    pub(super) fn view_at(&self, addr: &str, p: &AuthPrincipal, now: Instant) -> Value {
        self.view_at_wall(addr, p, now, current_epoch_ms().unwrap_or(0))
    }
}
