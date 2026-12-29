//! Unit tests for multi-operator live presence, single control lease, 409 conflicts, and takeover.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::agent_lease::{
    AgentLeaseStore, LEASE_TTL, LeaseAction, MAX_TRACKED_AGENTS, MAX_VIEWERS_PER_AGENT,
    PRESENCE_TTL, actor_of,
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
