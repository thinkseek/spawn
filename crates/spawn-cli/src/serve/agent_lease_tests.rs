//! Unit tests for multi-operator live presence, single control lease, 409 conflicts, and takeover.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use spawn_core::node_proto::codec::sha256_hex;

use super::agent_lease::{
    AgentLeaseStore, LEASE_TTL, LeaseAction, MAX_LEASE_EVENTS, MAX_TRACKED_AGENTS,
    MAX_VIEWERS_PER_AGENT, PRESENCE_TTL, actor_of,
};
use super::agent_lease_verified::{
    SpawnAgentControlLeaseControlAction as ControlAction,
    SpawnAgentControlLeaseHolderRelation as HolderRelation,
    SpawnAgentControlLeaseLeaseDecision as LeaseDecision,
    spawn_agent_control_lease_compute_expiry_ms, spawn_agent_control_lease_decide_control_lease,
};
use super::auth_token::{AuthPrincipal, READONLY_MUTATION_ERROR, mint_viewer_token};
use super::device_auth::TestDeviceStore;
use super::support_tests::Answer;
use super::transport::BoundServer;
use super::{AgentRoute, Shared, handle, parse_agent_route, server_hosts};

fn op_a() -> AuthPrincipal {
    AuthPrincipal::DeviceOperator {
        device_id: "dev_alice".into(),
        label: "Alice MacBook".into(),
        via_cookie: false,
    }
}

fn op_b() -> AuthPrincipal {
    AuthPrincipal::DeviceOperator {
        device_id: "dev_bob".into(),
        label: "Bob Linux".into(),
        via_cookie: false,
    }
}

fn viewer_c() -> AuthPrincipal {
    AuthPrincipal::DeviceViewer {
        device_id: "dev_carol".into(),
        label: "Carol iPad".into(),
        via_cookie: false,
    }
}

#[test]
fn actor_identity_maps_every_auth_principal() {
    assert_eq!(
        actor_of(&AuthPrincipal::LocalOwner),
        ("local_owner".into(), "Owner (local)".into(), "operator")
    );
    assert_eq!(
        actor_of(&AuthPrincipal::AdminToken),
        ("admin".into(), "Admin".into(), "operator")
    );
    let blank = AuthPrincipal::DeviceOperator {
        device_id: "dev_1".into(),
        label: "  ".into(),
        via_cookie: true,
    };
    assert_eq!(
        actor_of(&blank),
        ("device:dev_1".into(), "dev_1".into(), "operator")
    );
    assert_eq!(
        actor_of(&viewer_c()),
        ("device:dev_carol".into(), "Carol iPad".into(), "viewer")
    );
    assert_eq!(
        actor_of(&AuthPrincipal::ReadOnlyViewer {
            expires_at_ms: 99_999
        }),
        ("viewer".into(), "Viewer".into(), "viewer")
    );
}

#[test]
fn solo_auto_acquire_and_same_operator_renew_succeed() {
    let store = AgentLeaseStore::default();
    let (t0, alice) = (Instant::now(), op_a());
    let v1 = store
        .apply_at("n1/t1", &alice, LeaseAction::Acquire {}, (t0, 1_000))
        .unwrap();
    assert_eq!(v1["holder"]["actor_id"], "device:dev_alice");
    assert_eq!(v1["holder"]["label"], "Alice MacBook");
    assert_eq!(v1["holder"]["acquired_at_ms"], 1_000);
    assert_eq!(v1["holder"]["expires_at_ms"], 61_000);
    assert_eq!(v1["you"]["can_control"], true);
    assert_eq!(v1["you"]["is_holder"], true);
    assert_eq!(v1["viewers"].as_array().unwrap().len(), 1);

    let v2 = store
        .apply_at(
            "n1/t1",
            &alice,
            LeaseAction::Renew {},
            (t0 + Duration::from_secs(20), 21_000),
        )
        .unwrap();
    assert_eq!(v2["holder"]["acquired_at_ms"], 1_000);
    assert_eq!(v2["holder"]["expires_at_ms"], 81_000);
    assert_eq!(v2["you"]["is_holder"], true);
}

#[test]
fn cross_operator_conflict_returns_409_and_takeover_transfers_atomically() {
    let store = AgentLeaseStore::default();
    let (t0, alice, bob) = (Instant::now(), op_a(), op_b());
    store
        .apply_at("n1/t1", &alice, LeaseAction::Acquire {}, (t0, 10_000))
        .unwrap();

    let (status, conflict) = store
        .apply_at(
            "n1/t1",
            &bob,
            LeaseAction::Acquire {},
            (t0 + Duration::from_secs(5), 15_000),
        )
        .unwrap_err();
    assert_eq!(status, 409);
    assert_eq!(conflict["code"], "lease_held");
    assert_eq!(conflict["holder"]["actor_id"], "device:dev_alice");
    assert_eq!(conflict["control_lease"]["you"]["is_holder"], false);
    assert_eq!(
        conflict["control_lease"]["viewers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    assert_eq!(
        store
            .apply_at(
                "n1/t1",
                &bob,
                LeaseAction::Release {},
                (t0 + Duration::from_secs(6), 16_000)
            )
            .unwrap_err()
            .0,
        409
    );

    let dirty = format!("  urgent\nfix\t{}  ", "x".repeat(200));
    let taken = store
        .apply_at(
            "n1/t1",
            &bob,
            LeaseAction::Takeover {
                reason: Some(dirty),
            },
            (t0 + Duration::from_secs(10), 20_000),
        )
        .unwrap();
    assert_eq!(taken["holder"]["actor_id"], "device:dev_bob");
    assert_eq!(taken["you"]["is_holder"], true);
    let reason = taken["holder"]["last_takeover_reason"].as_str().unwrap();
    assert!(reason.chars().count() <= 120);
    assert!(!reason.chars().any(char::is_control));
    assert!(reason.starts_with("urgent fix "));

    assert_eq!(
        store
            .apply_at(
                "n1/t1",
                &alice,
                LeaseAction::Acquire {},
                (t0 + Duration::from_secs(12), 22_000)
            )
            .unwrap_err()
            .0,
        409
    );

    let rel = store
        .apply_at(
            "n1/t1",
            &bob,
            LeaseAction::Release {},
            (t0 + Duration::from_secs(15), 25_000),
        )
        .unwrap();
    assert!(rel["holder"].is_null());
    assert_eq!(rel["you"]["is_holder"], false);
    store
        .apply_at(
            "n1/t1",
            &alice,
            LeaseAction::Acquire {},
            (t0 + Duration::from_secs(16), 26_000),
        )
        .unwrap();
}

#[test]
fn ttl_expiry_clears_lease_and_presence() {
    let store = AgentLeaseStore::default();
    let (t0, alice, bob) = (Instant::now(), op_a(), op_b());
    store
        .apply_at("n1/t2", &alice, LeaseAction::Acquire {}, (t0, 1_000))
        .unwrap();
    store
        .apply_at("n1/t2", &viewer_c(), LeaseAction::Heartbeat {}, (t0, 1_000))
        .unwrap();

    let mid = store.view_at("n1/t2", &bob, t0 + PRESENCE_TTL);
    assert!(!mid["holder"].is_null());
    assert!(mid["viewers"].as_array().unwrap().is_empty());

    let after = store.view_at("n1/t2", &bob, t0 + LEASE_TTL);
    assert!(after["holder"].is_null());
    let acq = store
        .apply_at(
            "n1/t2",
            &bob,
            LeaseAction::Acquire {},
            (t0 + LEASE_TTL, 61_000),
        )
        .unwrap();
    assert_eq!(acq["holder"]["actor_id"], "device:dev_bob");
}

#[test]
fn viewer_can_heartbeat_and_observe_but_is_refused_control_mutations() {
    let store = AgentLeaseStore::default();
    let (t0, carol) = (Instant::now(), viewer_c());
    let hb = store
        .apply_at("n1/t3", &carol, LeaseAction::Heartbeat {}, (t0, 5_000))
        .unwrap();
    assert!(hb["holder"].is_null());
    assert_eq!(hb["you"]["can_control"], false);
    assert_eq!(hb["viewers"].as_array().unwrap().len(), 1);
    assert_eq!(hb["viewers"][0]["role"], "viewer");

    for action in [
        LeaseAction::Acquire {},
        LeaseAction::Renew {},
        LeaseAction::Release {},
        LeaseAction::Takeover {
            reason: Some("nope".into()),
        },
    ] {
        let (status, body) = store
            .apply_at("n1/t3", &carol, action, (t0, 5_000))
            .unwrap_err();
        assert_eq!(status, 403);
        assert_eq!(body["error"], READONLY_MUTATION_ERROR);
    }
}

#[test]
fn capacity_bounds_prune_oldest_agents_and_viewers() {
    let store = AgentLeaseStore::default();
    let t0 = Instant::now();
    for i in 0..(MAX_VIEWERS_PER_AGENT + 8) {
        let p = AuthPrincipal::DeviceViewer {
            device_id: format!("v{i:03}"),
            label: format!("Viewer {i}"),
            via_cookie: false,
        };
        store
            .apply_at(
                "n1/crowded",
                &p,
                LeaseAction::Heartbeat {},
                (
                    t0 + Duration::from_millis(u64::try_from(i).unwrap()),
                    1_000 + i64::try_from(i).unwrap(),
                ),
            )
            .unwrap();
    }
    let view = store.view_at(
        "n1/crowded",
        &AuthPrincipal::AdminToken,
        t0 + Duration::from_secs(1),
    );
    assert_eq!(
        view["viewers"].as_array().unwrap().len(),
        MAX_VIEWERS_PER_AGENT
    );

    for i in 0..(MAX_TRACKED_AGENTS + 16) {
        let addr = format!("n1/t{i}");
        store
            .apply_at(
                &addr,
                &AuthPrincipal::LocalOwner,
                LeaseAction::Heartbeat {},
                (
                    t0 + Duration::from_millis(u64::try_from(i).unwrap()),
                    2_000 + i64::try_from(i).unwrap(),
                ),
            )
            .unwrap();
    }
    let newest = format!("n1/t{}", MAX_TRACKED_AGENTS + 15);
    assert_eq!(
        store.view_at(
            &newest,
            &AuthPrincipal::LocalOwner,
            t0 + Duration::from_secs(1)
        )["viewers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        store.view_at(
            "n1/t0",
            &AuthPrincipal::LocalOwner,
            t0 + Duration::from_secs(1)
        )["viewers"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn attach_to_agent_list_only_enriches_active_agents() {
    let store = AgentLeaseStore::default();
    let mut agents = json!([{ "address": "n1/active" }, { "address": "n1/idle" }]);
    let _ = store.apply("n1/active", &op_a(), LeaseAction::Heartbeat {});
    store.attach_to_agent_list(&mut agents, &op_b());
    assert!(agents[0].get("control_lease").is_some());
    assert!(agents[1].get("control_lease").is_none());
}

fn send_http(server: &Arc<BoundServer>, shared: &Arc<Shared>, port: u16, raw: &str) -> Answer {
    use std::io::{Read, Write};
    let (srv_shared, srv) = (Arc::clone(shared), Arc::clone(server));
    let worker = std::thread::spawn(move || handle(srv.recv().unwrap(), &srv_shared).unwrap());
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client.write_all(raw.as_bytes()).unwrap();
    let mut buf = Vec::new();
    client.read_to_end(&mut buf).unwrap();
    worker.join().unwrap();
    let sep = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&buf[..sep]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Answer {
        status,
        head,
        body: serde_json::from_slice(&buf[sep + 4..]).unwrap_or_default(),
    }
}

#[test]
fn parse_agent_lease_route_and_http_roundtrip() {
    assert!(matches!(
        parse_agent_route("/api/agents/n1%2Ft1/lease"),
        Some(AgentRoute::Lease { .. })
    ));

    let devices = Arc::new(TestDeviceStore::new());
    let (viewer_tok, _) = mint_viewer_token("master-secret", 4_000_000_000, 3600).unwrap();
    let server = Arc::new(BoundServer::bind("127.0.0.1:0").expect("listen"));
    let port = server.address().port();
    let shared = Arc::new(Shared {
        web: std::env::temp_dir(),
        token: Some("master-secret".into()),
        port: Some(port),
        hosts: server_hosts("127.0.0.1:0", port),
        open: Vec::new(),
        pools: Ok(None),
        agent_socket: None,
        local_open: false,
        herdr_discovery: spawn_host::HerdrDiscoveryEnv::default(),
        device_cache: Arc::new(super::device_auth::DeviceAuthCache::new()),
        agent_leases: Arc::new(AgentLeaseStore::default()),
        gateway_bridge: None,
        cookie_domain: None,
        test_devices: Some(devices),
        peers: server.peers(),
    });
    let send = |raw: String| send_http(&server, &shared, port, &raw);
    let post_req = |path: &str, tok: &str, body: &str| {
        format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };

    let bind_body = r#"{"label":"Bob"}"#;
    let bind = send(format!(
        "POST /api/auth/device/bind HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://127.0.0.1:{port}\r\nX-Forwarded-Proto: https\r\nAuthorization: Bearer master-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{bind_body}",
        bind_body.len()
    ));
    assert_eq!(bind.status, 201, "{bind:?}");
    let bob_tok = bind
        .head
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.eq_ignore_ascii_case("set-cookie").then(|| {
                val.trim()
                    .strip_prefix("spawn_device_token=")?
                    .split(';')
                    .next()
            })?
        })
        .unwrap()
        .to_string();

    let ans = send(post_req(
        "/api/agents/n1%2Ft1/lease",
        &viewer_tok,
        r#"{"action":"heartbeat"}"#,
    ));
    assert_eq!(ans.status, 200, "{ans:?}");
    assert_eq!(ans.body["you"]["can_control"], false);
    assert_eq!(ans.body["viewers"].as_array().unwrap().len(), 1);

    let ans = send(post_req(
        "/api/agents/n1%2Ft1/lease",
        &viewer_tok,
        r#"{"action":"acquire"}"#,
    ));
    assert_eq!(ans.status, 403, "{ans:?}");

    let ans = send(post_req(
        "/api/agents/n1%2Ft1/lease",
        "master-secret",
        r#"{"action":"acquire"}"#,
    ));
    assert_eq!(ans.status, 200, "{ans:?}");
    assert_eq!(ans.body["holder"]["actor_id"], "admin");
    assert_eq!(ans.body["you"]["is_holder"], true);

    let ans = send(post_req(
        "/api/agents/n1%2Ft1/action",
        &bob_tok,
        r#"{"action":"interrupt"}"#,
    ));
    assert_eq!(ans.status, 409, "{ans:?}");
    assert_eq!(ans.body["code"], "lease_held");
    assert_eq!(ans.body["holder"]["actor_id"], "admin");

    let ans = send(post_req(
        "/api/agents/n1%2Ft1/lease",
        &bob_tok,
        r#"{"action":"takeover","reason":"handoff"}"#,
    ));
    assert_eq!(ans.status, 200, "{ans:?}");
    assert_eq!(ans.body["holder"]["label"], "Bob");
    assert_eq!(ans.body["holder"]["last_takeover_reason"], "handoff");

    let ans = send(format!(
        "GET /api/agents/n1%2Ft1/lease HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer master-secret\r\nConnection: close\r\n\r\n"
    ));
    assert_eq!(ans.status, 200, "{ans:?}");
    assert_eq!(ans.body["holder"]["label"], "Bob");
    assert_eq!(ans.body["you"]["is_holder"], false);
}

#[test]
fn cairn_agent_control_lease_proof_sha256_matches_source_and_rust_artifact() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    let proof_raw = std::fs::read_to_string(root.join("spec/cairn/agent_control_lease.proof.json"))
        .expect("proof");
    let proof: serde_json::Value = serde_json::from_str(&proof_raw).expect("parse proof json");
    assert_eq!(proof["schema"], "cairn.proof.v1");
    assert_eq!(proof["extern_policy"], "require_real");
    assert_eq!(proof["sources"][0]["path"], "agent_control_lease.ca");
    assert!(proof["verified_cases"].as_u64().unwrap_or(0) >= 100);

    let ca_bytes = std::fs::read(root.join("spec/cairn/agent_control_lease.ca")).expect("read .ca");
    let want_ca = proof["sources"][0]["sha256"]
        .as_str()
        .expect("source sha256");
    assert_eq!(
        sha256_hex(&ca_bytes),
        want_ca,
        "spec/cairn/agent_control_lease.ca drifted from agent_control_lease.proof.json"
    );

    let rs_bytes = std::fs::read(root.join("crates/spawn-cli/src/serve/agent_lease_verified.rs"))
        .expect("read generated rust");
    let want_rs = proof["rust_sha256"].as_str().expect("rust_sha256");
    assert_eq!(
        sha256_hex(&rs_bytes),
        want_rs,
        "agent_lease_verified.rs drifted from agent_control_lease.proof.json"
    );
}

fn expected_decision(
    action: ControlAction,
    can_mutate: bool,
    holder: HolderRelation,
) -> LeaseDecision {
    match action {
        ControlAction::Heartbeat => LeaseDecision::AllowHeartbeat,
        _ if !can_mutate => LeaseDecision::DenyReadOnly403,
        ControlAction::Takeover => LeaseDecision::AllowTakeover,
        _ if holder == HolderRelation::OtherActor => LeaseDecision::DenyConflict409,
        ControlAction::Release => LeaseDecision::AllowRelease,
        ControlAction::Acquire | ControlAction::Renew if holder == HolderRelation::SameActor => {
            LeaseDecision::AllowRenew
        }
        ControlAction::Acquire | ControlAction::Renew => LeaseDecision::AllowAcquire,
    }
}

fn lease_action_for(control: ControlAction, reason: &str) -> LeaseAction {
    match control {
        ControlAction::Acquire => LeaseAction::Acquire {},
        ControlAction::Renew => LeaseAction::Renew {},
        ControlAction::Release => LeaseAction::Release {},
        ControlAction::Takeover => LeaseAction::Takeover {
            reason: Some(reason.into()),
        },
        ControlAction::Heartbeat => LeaseAction::Heartbeat {},
    }
}

#[test]
fn cairn_agent_control_lease_decision_matrix_matches_store_and_contract() {
    let (t0, wall, reason) = (Instant::now(), 10_000_i64, "matrix");
    assert!(ControlAction::from_i32(5).is_none());
    assert!(HolderRelation::from_i32(3).is_none());
    assert!(LeaseDecision::from_i32(7).is_none());

    for action_code in 0..=4 {
        let control = ControlAction::from_i32(action_code).expect("control action");
        for can_mutate in [false, true] {
            let actor = if can_mutate { op_a() } else { viewer_c() };
            for holder_code in 0..=2 {
                let holder = HolderRelation::from_i32(holder_code).expect("holder relation");
                let decision =
                    spawn_agent_control_lease_decide_control_lease(control, can_mutate, holder);
                assert_eq!(
                    decision,
                    expected_decision(control, can_mutate, holder),
                    "control={control:?} can_mutate={can_mutate} holder={holder:?}"
                );

                let store = AgentLeaseStore::default();
                let addr = format!("n1/m{action_code}_{can_mutate}_{holder_code}");
                match holder {
                    HolderRelation::OtherActor => {
                        store
                            .apply_at(&addr, &op_b(), LeaseAction::Acquire {}, (t0, 1_000))
                            .unwrap();
                    }
                    // Only operators can ever hold a lease; viewers are always denied first.
                    HolderRelation::SameActor if can_mutate => {
                        store
                            .apply_at(&addr, &op_a(), LeaseAction::Acquire {}, (t0, 1_000))
                            .unwrap();
                    }
                    HolderRelation::NoHolder | HolderRelation::SameActor => {}
                }
                let result =
                    store.apply_at(&addr, &actor, lease_action_for(control, reason), (t0, wall));

                match decision {
                    LeaseDecision::DenyReadOnly403 => {
                        let (status, body) = result.expect_err("read-only denied");
                        assert_eq!(status, 403);
                        assert_eq!(body["error"], READONLY_MUTATION_ERROR);
                    }
                    LeaseDecision::DenyConflict409 => {
                        let (status, body) = result.expect_err("conflict denied");
                        assert_eq!(status, 409);
                        assert_eq!(body["code"], "lease_held");
                    }
                    LeaseDecision::AllowHeartbeat => {
                        let view = result.expect("heartbeat allowed");
                        let expected = match holder {
                            HolderRelation::OtherActor => Some("device:dev_bob"),
                            HolderRelation::SameActor if can_mutate => Some("device:dev_alice"),
                            HolderRelation::NoHolder | HolderRelation::SameActor => None,
                        };
                        assert_eq!(view["holder"]["actor_id"].as_str(), expected);
                    }
                    LeaseDecision::AllowRelease => {
                        let view = result.expect("release allowed");
                        assert!(view["holder"].is_null());
                    }
                    LeaseDecision::AllowAcquire
                    | LeaseDecision::AllowRenew
                    | LeaseDecision::AllowTakeover => {
                        let view = result.expect("mutation allowed");
                        assert_eq!(view["holder"]["actor_id"], "device:dev_alice");
                        assert_eq!(
                            view["holder"]["expires_at_ms"],
                            spawn_agent_control_lease_compute_expiry_ms(wall, 60_000)
                        );
                        let acquired_at = if decision == LeaseDecision::AllowRenew {
                            1_000
                        } else {
                            wall
                        };
                        assert_eq!(view["holder"]["acquired_at_ms"], acquired_at);
                        let want_reason =
                            (decision == LeaseDecision::AllowTakeover).then_some(reason);
                        assert_eq!(
                            view["holder"]
                                .get("last_takeover_reason")
                                .and_then(|v| v.as_str()),
                            want_reason
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn cairn_agent_control_lease_expiry_saturates_without_overflow() {
    let f = spawn_agent_control_lease_compute_expiry_ms;
    assert_eq!(f(1_000, 60_000), 61_000);
    assert_eq!(f(21_000, 60_000), 81_000);
    assert_eq!(f(i64::MAX - 60_000, 60_000), i64::MAX);
    assert_eq!(f(i64::MAX, 60_000), i64::MAX);
    assert_eq!(f(i64::MIN, -60_000), i64::MIN);
    for (wall, ttl) in [
        (0, 0),
        (1_000, 60_000),
        (i64::MAX - 1, 1),
        (i64::MAX, 1),
        (i64::MAX - 60_000, 60_000),
        (i64::MIN, -1),
        (i64::MIN + 5, -60_000),
        (-5, 5),
    ] {
        assert_eq!(
            f(wall, ttl),
            wall.saturating_add(ttl),
            "wall={wall} ttl={ttl}"
        );
    }
}

#[test]
fn audit_trail_records_acquire_takeover_release_and_omits_when_empty() {
    let store = AgentLeaseStore::default();
    let (t0, alice, bob) = (Instant::now(), op_a(), op_b());
    let empty = store.view_at("n1/audit", &alice, t0);
    assert!(empty.get("recent_events").is_none());

    let hb = store
        .apply_at("n1/audit", &alice, LeaseAction::Heartbeat {}, (t0, 1_000))
        .unwrap();
    assert!(hb.get("recent_events").is_none());

    let no_op_rel = store
        .apply_at("n1/audit", &alice, LeaseAction::Release {}, (t0, 1_100))
        .unwrap();
    assert!(no_op_rel.get("recent_events").is_none());

    let acq = store
        .apply_at("n1/audit", &alice, LeaseAction::Acquire {}, (t0, 2_000))
        .unwrap();
    let evs = acq["recent_events"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["kind"], "acquired");
    assert_eq!(evs[0]["actor_id"], "device:dev_alice");
    assert_eq!(evs[0]["label"], "Alice MacBook");
    assert_eq!(evs[0]["ts_ms"], 2_000);

    let taken = store
        .apply_at(
            "n1/audit",
            &bob,
            LeaseAction::Takeover {
                reason: Some("  handoff\nnow\tplease  ".into()),
            },
            (t0 + Duration::from_secs(5), 7_000),
        )
        .unwrap();
    let evs = taken["recent_events"].as_array().unwrap();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0]["kind"], "taken_over");
    assert_eq!(evs[0]["actor_id"], "device:dev_bob");
    assert_eq!(evs[0]["previous_actor_id"], "device:dev_alice");
    assert_eq!(evs[0]["previous_label"], "Alice MacBook");
    assert_eq!(evs[0]["reason"], "handoff now please");
    assert_eq!(evs[0]["ts_ms"], 7_000);
    assert_eq!(evs[1]["kind"], "acquired");

    // Renew must not append spurious audit events.
    let ren = store
        .apply_at(
            "n1/audit",
            &bob,
            LeaseAction::Renew {},
            (t0 + Duration::from_secs(10), 12_000),
        )
        .unwrap();
    assert_eq!(ren["recent_events"].as_array().unwrap().len(), 2);

    let rel = store
        .apply_at(
            "n1/audit",
            &bob,
            LeaseAction::Release {},
            (t0 + Duration::from_secs(15), 17_000),
        )
        .unwrap();
    let evs = rel["recent_events"].as_array().unwrap();
    assert_eq!(evs.len(), 3);
    assert_eq!(evs[0]["kind"], "released");
    assert_eq!(evs[0]["actor_id"], "device:dev_bob");
    assert_eq!(evs[0]["ts_ms"], 17_000);
    assert_eq!(evs[1]["kind"], "taken_over");
    assert_eq!(evs[2]["kind"], "acquired");
}

#[test]
fn audit_trail_records_ttl_expiry_and_evicts_fully_idle_entries() {
    let store = AgentLeaseStore::default();
    let (t0, alice, carol) = (Instant::now(), op_a(), viewer_c());
    store
        .apply_at("n1/exp", &alice, LeaseAction::Acquire {}, (t0, 1_000))
        .unwrap();
    // Viewer heartbeats shortly before lease expires so the entry remains live after expiry.
    store
        .apply_at(
            "n1/exp",
            &carol,
            LeaseAction::Heartbeat {},
            (t0 + Duration::from_secs(30), 31_000),
        )
        .unwrap();
    let after = store.view_at_wall("n1/exp", &carol, t0 + LEASE_TTL, 61_000);
    assert!(after["holder"].is_null());
    let evs = after["recent_events"].as_array().unwrap();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0]["kind"], "expired");
    assert_eq!(evs[0]["actor_id"], "device:dev_alice");
    assert_eq!(evs[0]["label"], "Alice MacBook");
    assert_eq!(evs[0]["ts_ms"], 61_000);
    assert_eq!(evs[1]["kind"], "acquired");

    // Once both holder and viewers expire, the idle entry is removed cleanly.
    let gone = store.view_at_wall(
        "n1/exp",
        &carol,
        t0 + Duration::from_secs(30) + PRESENCE_TTL,
        76_000,
    );
    assert!(gone["holder"].is_null());
    assert!(gone["viewers"].as_array().unwrap().is_empty());
    assert!(gone.get("recent_events").is_none());
}

#[test]
fn audit_trail_ring_is_bounded_newest_first() {
    let store = AgentLeaseStore::default();
    let (t0, alice, bob) = (Instant::now(), op_a(), op_b());
    let mut last = json!(null);
    for i in 0..(MAX_LEASE_EVENTS + 5) {
        let who = if i % 2 == 0 { &alice } else { &bob };
        let ts = 1_000 + i64::try_from(i).unwrap() * 100;
        last = store
            .apply_at(
                "n1/ring",
                who,
                LeaseAction::Takeover {
                    reason: Some(format!("turn {i}")),
                },
                (t0 + Duration::from_millis(u64::try_from(i).unwrap()), ts),
            )
            .unwrap();
    }
    let evs = last["recent_events"].as_array().unwrap();
    assert_eq!(evs.len(), MAX_LEASE_EVENTS);
    let newest = MAX_LEASE_EVENTS + 4;
    assert_eq!(evs[0]["reason"], format!("turn {newest}"));
    assert_eq!(
        evs[MAX_LEASE_EVENTS - 1]["reason"],
        format!("turn {}", newest - (MAX_LEASE_EVENTS - 1))
    );
}
