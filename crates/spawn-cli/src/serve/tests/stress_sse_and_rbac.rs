fn percentile_ms(sorted_us: &[u128], num: usize, den: usize) -> f64 {
    if sorted_us.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_us.len() - 1) * num) / den;
    Duration::from_micros(u64::try_from(sorted_us[idx]).unwrap_or(u64::MAX)).as_secs_f64() * 1000.0
}

fn spawn_serve_activity_sampler(
    mut observer: postgres::Client,
    sampling: &Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<(usize, i64, i64)> {
    use std::sync::atomic::Ordering;
    let sampling_flag = Arc::clone(sampling);
    std::thread::spawn(move || {
        let (mut samples, mut peak_total, mut peak_role) = (0usize, 0_i64, 0_i64);
        loop {
            let row = observer
                .query_one(
                    "select count(*)::bigint,
                            count(*) filter (
                                where application_name = 'spawn_serve_stress_1000'
                                  and (usename like 'spawn_reader%' or usename like 'spawn_human%')
                            )::bigint
                       from pg_stat_activity
                      where datname = current_database()",
                    &[],
                )
                .expect("sample pg_stat_activity");
            samples += 1;
            peak_total = peak_total.max(row.get::<_, i64>(0));
            peak_role = peak_role.max(row.get::<_, i64>(1));
            if !sampling_flag.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        (samples, peak_total, peak_role)
    })
}

fn send_stress_http_request(port: u16, idx: usize) -> (u16, u128, String, bool) {
    use std::io::{Read, Write};
    let t0 = Instant::now();
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return (0, t0.elapsed().as_micros(), "connect failed".to_string(), false);
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let is_write = idx.is_multiple_of(7);
    let req_bytes = if is_write {
        let body = format!(r#"{{"text":"stress {idx}","key":"stress-in-{idx}"}}"#);
        format!(
            "POST /api/sessions/session_supervisor/input HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\nAuthorization: Bearer stress-secret\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    } else {
        format!(
            "GET /api/events?limit=5 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Authorization: Bearer stress-secret\r\nConnection: close\r\n\r\n"
        )
    };
    if let Err(e) = stream.write_all(req_bytes.as_bytes()) {
        return (0, t0.elapsed().as_micros(), e.to_string(), is_write);
    }
    let mut resp = String::new();
    if let Err(e) = stream.read_to_string(&mut resp) {
        return (0, t0.elapsed().as_micros(), e.to_string(), is_write);
    }
    let status = resp
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    (status, t0.elapsed().as_micros(), resp, is_write)
}

struct ServeBurstResult {
    latencies_us: Vec<u128>,
    ok_reads: usize,
    ok_writes: usize,
    failures: Vec<(u16, bool, String)>,
    too_many_clients: usize,
    elapsed: Duration,
}

fn run_serve_stress_burst(port: u16, concurrency: usize) -> ServeBurstResult {
    let barrier = Arc::new(std::sync::Barrier::new(concurrency));
    let begun = Instant::now();
    let handles: Vec<_> = (0..concurrency)
        .map(|idx| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                send_stress_http_request(port, idx)
            })
        })
        .collect();

    let (mut latencies_us, mut ok_reads, mut ok_writes, mut failures, mut too_many_clients) =
        (Vec::with_capacity(concurrency), 0, 0, Vec::new(), 0);
    for h in handles {
        let (status, lat_us, resp, is_write) = h.join().expect("client thread");
        latencies_us.push(lat_us);
        if resp.to_ascii_lowercase().contains("too many clients already") {
            too_many_clients += 1;
        }
        if is_write && status == 202 {
            ok_writes += 1;
        } else if !is_write && status == 200 {
            ok_reads += 1;
        } else if failures.len() < 10 {
            failures.push((status, is_write, resp.chars().take(200).collect::<String>()));
        }
    }
    ServeBurstResult {
        latencies_us,
        ok_reads,
        ok_writes,
        failures,
        too_many_clients,
        elapsed: begun.elapsed(),
    }
}

#[test]
fn thousand_concurrent_http_requests_stay_bounded_under_1c1g_pg() {
    use std::sync::atomic::{AtomicBool, Ordering};
    const CONCURRENCY: usize = 1000;

    in_own_database(|owner, store| {
        execution_starts(store);
        let observer = postgres::Client::connect(owner, postgres::NoTls).expect("observer pg");
        let config = super::ipc::PoolConfig::default();
        assert_eq!(
            (config.reads, config.writes, config.node, config.events),
            (6, 2, 6, 2)
        );
        let sep = if owner.contains('?') { '&' } else { '?' };
        let tagged_owner = format!("{owner}{sep}application_name=spawn_serve_stress_1000");
        let pools = super::ipc::ServePools::from_serve_env(Some(&tagged_owner), None, config)
            .expect("serve pools")
            .expect("configured pools");

        let live = LiveQueuedServer::start(|shared| {
            shared.token = Some("stress-secret".to_string());
            shared.pools = Ok(Some(pools));
        });

        let (warm_st, warm_body) = raw_status(
            live.port,
            "/api/events?limit=5",
            "Authorization: Bearer stress-secret\r\n",
        );
        assert_eq!(warm_st, 200, "{warm_body}");

        let sampling = Arc::new(AtomicBool::new(true));
        let monitor = spawn_serve_activity_sampler(observer, &sampling);
        let mut burst = run_serve_stress_burst(live.port, CONCURRENCY);
        sampling.store(false, Ordering::Release);
        let (sample_count, peak_total, peak_role) = monitor.join().expect("sampler thread");
        drop(live);

        burst.latencies_us.sort_unstable();
        let (p50, p95, p99) = (
            percentile_ms(&burst.latencies_us, 50, 100),
            percentile_ms(&burst.latencies_us, 95, 100),
            percentile_ms(&burst.latencies_us, 99, 100),
        );
        let rps = f64::from(u32::try_from(CONCURRENCY).unwrap_or(u32::MAX))
            / burst.elapsed.as_secs_f64();
        eprintln!(
            "[stress:spawn-serve-1000] reqs={CONCURRENCY} reads={} writes={} \
             failures={} too_many_clients={} samples={sample_count} peak_role_conns={peak_role}/8 \
             peak_pg_stat_activity={peak_total}/22 elapsed_ms={:.1} rps={rps:.1} \
             p50_ms={p50:.2} p95_ms={p95:.2} p99_ms={p99:.2}",
            burst.ok_reads,
            burst.ok_writes,
            CONCURRENCY - burst.ok_reads - burst.ok_writes,
            burst.too_many_clients,
            burst.elapsed.as_secs_f64() * 1000.0
        );

        assert_eq!(burst.too_many_clients, 0, "must never hit max_connections");
        assert!(sample_count > 0);
        assert_eq!(
            burst.ok_reads + burst.ok_writes,
            CONCURRENCY,
            "sample failures: {:?}",
            burst.failures
        );
        assert!(peak_role > 0 && peak_role <= 8, "got {peak_role}");
        assert!(peak_total > 0 && peak_total <= 22, "got {peak_total}");
    });
}

fn read_tcp_until(client: &mut std::net::TcpStream, needle: &str) -> String {
    use std::io::Read;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    let mut buf = [0u8; 4096];
    while !seen.contains(needle) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for {needle:?}: {seen}");
        client.set_read_timeout(Some(remaining)).expect("timeout");
        let n = client.read(&mut buf).expect("read stream");
        assert!(n > 0, "EOF before {needle:?}: {seen}");
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    seen
}

#[test]
fn tcp_sse_and_http_reads_succeed_concurrently_under_reads_pool_one() {
    in_test_schema(|owner, store| {
        execution_starts(store);
        let config = super::ipc::PoolConfig {
            reads: 1,
            writes: 1,
            node: 1,
            events: 2,
            wait_timeout: Duration::from_millis(400),
        };
        let pools = super::ipc::ServePools::from_serve_env(Some(owner), None, config)
            .expect("pools")
            .expect("configured");
        let live = LiveQueuedServer::start(|shared| {
            shared.token = Some("reads-one-secret".to_string());
            shared.pools = Ok(Some(Arc::clone(&pools)));
        });

        let auth = "Authorization: Bearer reads-one-secret\r\n";
        let mut sse1 = open_sse(live.port, "/api/stream", auth);
        let mut sse2 = open_sse(live.port, "/api/stream", auth);
        assert_eq!(pools.reader.stats().0, 0);

        for _ in 0..8 {
            for path in ["/api/events?limit=5", "/api/overview"] {
                let (st, body) = raw_status(live.port, path, auth);
                assert_eq!(st, 200, "{path}: {body}");
            }
        }

        let live_id = append_message_event(
            store,
            "agent_tcp_reads1",
            "session_tcp_reads1",
            spawn_core::event::Source::Bridge,
            "tcp-reads1-live",
        );
        for sse in [&mut sse1, &mut sse2] {
            let seen = read_tcp_until(sse, &format!("id: {live_id}\n"));
            assert!(seen.contains("\"session_tcp_reads1\""), "{seen}");
        }

        drop((sse1, sse2));
        assert!(wait_until(
            Duration::from_secs(5),
            Duration::from_millis(25),
            || pools.events.stats().0 == 0
        ));
        assert_eq!(pools.reader.stats().0, 0);
        assert_eq!(pools.events.stats().0, 0);
        drop(live);
    });
}

fn send_method(
    token: Option<&'static str>,
    open: &str,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> Answer {
    let len_hdr = if body.is_empty() {
        String::new()
    } else {
        format!("Content-Length: {}\r\n", body.len())
    };
    exchange(
        token,
        open,
        None,
        &format!("{method} {path} HTTP/1.1\r\n{headers}{len_hdr}Connection: close\r\n\r\n{body}"),
    )
}

pub(super) fn raw_method(
    port: u16,
    method: &str,
    path: &str,
    headers: &str,
    body: &str,
) -> Answer {
    let len_hdr = if body.is_empty() {
        String::new()
    } else {
        format!("Content-Length: {}\r\n", body.len())
    };
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}{len_hdr}Connection: close\r\n\r\n{body}"
    );
    parse_http_answer(&send_raw_http_text(port, &raw, Some(Duration::from_secs(10))))
}

fn assert_viewer_rbac_matrix(viewer: &str, expired: &str, tampered: &str, wrong_secret: &str) {
    let viewer_json = format!(
        "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\nContent-Type: application/json\r\n"
    );
    let mutations = [
        ("POST", INPUT, r#"{"text":"hi","key":"k1"}"#, false),
        ("POST", "/api/sessions/session_supervisor/key", r#"{"key":"enter","key_id":"k2"}"#, false),
        ("POST", "/api/missions/1/resume", r#"{"halt":1,"key":"k3"}"#, false),
        ("POST", "/api/sessions/session_supervisor/restart", r#"{"key":"k4"}"#, false),
        ("POST", "/api/sessions/session_supervisor/reassign", r#"{"key":"k5"}"#, false),
        ("POST", "/api/approvals/session_supervisor/act", r#"{"probe":true}"#, false),
        ("POST", "/api/master/message", r#"{"text":"hi","key":"k6"}"#, false),
        ("POST", "/api/features/scan", "{}", false),
        ("POST", "/api/features/associate", r#"{"path":"a","features":["b"]}"#, false),
        ("PUT", "/api/fleet", "{}", false),
        ("PATCH", "/api/missions", "{}", false),
        ("DELETE", INPUT, "", false),
        ("POST", "/", "{}", false),
        ("POST", INPUT, r#"{"text":"hi","key":"k7"}"#, true),
    ];
    for (method, path, body, use_query) in mutations {
        let (target, hdrs) = if use_query {
            (
                format!("{path}?token={viewer}"),
                "Host: 127.0.0.1:PORT\r\nContent-Type: application/json\r\n".to_string(),
            )
        } else {
            (path.to_string(), viewer_json.clone())
        };
        let ans = send_method(Some("secret"), "127.0.0.0/8", method, &target, &hdrs, body);
        assert_eq!(ans.status, 403, "{method} {path}: {ans:?}");
        assert_eq!(
            ans.body["error"].as_str(),
            Some(super::auth_token::READONLY_MUTATION_ERROR),
            "{method} {path}: {ans:?}"
        );
    }

    for bad in [expired, tampered, wrong_secret] {
        let hdrs = format!(
            "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {bad}\r\nContent-Type: application/json\r\n"
        );
        let bad_get = send_method(Some("secret"), "127.0.0.0/8", "GET", "/api/overview", &hdrs, "");
        assert_eq!(bad_get.status, 401, "{bad_get:?}");
        assert!(bad_get.head.contains("WWW-Authenticate: Bearer"), "{}", bad_get.head);
        assert_eq!(
            send_method(Some("secret"), "127.0.0.0/8", "POST", INPUT, &hdrs, BODY).status,
            401
        );
    }
}

#[test]
fn viewer_token_http_rbac_allows_static_and_blocks_all_mutations_with_403() {
    let now = super::auth_token::current_epoch_secs().expect("clock");
    let (viewer, expired) = mint_test_viewer_pair("secret");
    let mut tampered_bytes = viewer.clone().into_bytes();
    let last = tampered_bytes.len() - 1;
    tampered_bytes[last] = if tampered_bytes[last] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(tampered_bytes).expect("ascii");
    let (wrong_secret, _) =
        super::auth_token::mint_viewer_token("other-secret", now, 3_600).expect("mint wrong");

    let viewer_auth = format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\n");
    for method in ["GET", "HEAD"] {
        let ans = send_method(Some("secret"), "", method, "/manifest.webmanifest", &viewer_auth, "");
        assert_eq!(ans.status, 200, "{method}: {}", ans.head);
    }

    assert_viewer_rbac_matrix(&viewer, &expired, &tampered, &wrong_secret);

    let admin_post = post(Some("secret"), "", None, INPUT, SCRIPT, BODY);
    assert!(admin_post.status != 401 && admin_post.status != 403, "{admin_post:?}");
}

#[test]
fn viewer_token_precedence_and_tokenless_explicit_credentials_fail_closed_with_401() {
    let (viewer, expired) = mint_test_viewer_pair("secret");

    let bad_bearer_good_query = send_method(
        Some("secret"),
        "127.0.0.0/8",
        "GET",
        "/api/overview?token=secret",
        "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer wrong-secret\r\n",
        "",
    );
    assert_eq!(bad_bearer_good_query.status, 401);
    assert!(bad_bearer_good_query.head.contains("WWW-Authenticate: Bearer"));

    assert_eq!(
        send_method(
            Some("secret"),
            "127.0.0.0/8",
            "GET",
            &format!("/api/overview?token={viewer}"),
            &format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {expired}\r\n"),
            "",
        )
        .status,
        401
    );
    assert_eq!(
        send_method(
            Some("secret"),
            "",
            "POST",
            "/api/sessions/session_supervisor/input?token=secret",
            &format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\nContent-Type: application/json\r\n"),
            r#"{"text":"hi","key":"k-prec"}"#,
        )
        .status,
        403
    );
    let admin_bearer_bad_query = send_method(
        Some("secret"),
        "",
        "GET",
        "/api/overview?token=not-valid",
        "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n",
        "",
    );
    assert!(admin_bearer_bad_query.status != 401 && admin_bearer_bad_query.status != 403);

    for (method, path, hdrs) in [
        ("GET", "/api/overview", "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer arbitrary-token\r\n"),
        ("GET", "/api/overview", &format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer {viewer}\r\n")),
        ("GET", "/api/overview?token=arbitrary-query-token", "Host: 127.0.0.1:PORT\r\n"),
        ("POST", INPUT, "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer arbitrary-token\r\nContent-Type: application/json\r\n"),
    ] {
        let ans = send_method(None, "", method, path, hdrs, "");
        assert_eq!(ans.status, 401, "{method} {path}: {ans:?}");
        assert!(ans.head.contains("WWW-Authenticate: Bearer"), "{}", ans.head);
    }

    assert_eq!(
        send_method(None, "", "GET", "/api/overview", "Host: attacker.example:PORT\r\n", "").status,
        403
    );
}

fn with_live_viewer_server(
    owner: &str,
    master: &str,
    body: impl FnOnce(u16, &Arc<super::ipc::ServePools>),
) {
    with_live_viewer_server_with_agent_socket(owner, master, None, body);
}

pub(super) fn with_live_viewer_server_with_agent_socket(
    owner: &str,
    master: &str,
    agent_socket: Option<PathBuf>,
    body: impl FnOnce(u16, &Arc<super::ipc::ServePools>),
) {
    let config = super::ipc::PoolConfig {
        reads: 2,
        writes: 1,
        node: 1,
        events: 2,
        wait_timeout: Duration::from_millis(500),
    };
    let pools = super::ipc::ServePools::from_serve_env(Some(owner), None, config)
        .expect("pools")
        .expect("configured");
    let live = LiveQueuedServer::start(|shared| {
        shared.token = Some(master.to_string());
        shared.pools = Ok(Some(Arc::clone(&pools)));
        shared.agent_socket = agent_socket;
    });
    body(live.port, &pools);
}

fn verify_live_viewer_requests(
    port: u16,
    master: &str,
    viewer: &str,
    expired: &str,
    store: &spawn_postgres::PostgresStore,
) {
    let bearer_hdr = format!("Authorization: Bearer {viewer}\r\n");
    for (path, hdr) in [
        ("/api/overview", bearer_hdr.as_str()),
        ("/api/fleet", bearer_hdr.as_str()),
        (&format!("/api/overview?token={viewer}"), ""),
    ] {
        let (st, body) = raw_status(port, path, hdr);
        assert_eq!(st, 200, "GET {path}: {body}");
    }
    assert_eq!(raw_method(port, "HEAD", "/api/overview", &bearer_hdr, "").status, 200);

    let mut sse_bearer = open_sse(port, "/api/stream", &bearer_hdr);
    let mut sse_query = open_sse(port, &format!("/api/stream?token={viewer}"), "");
    assert_eq!(
        raw_status(port, "/api/stream", &format!("Authorization: Bearer {expired}\r\n")).0,
        401
    );

    let live_id = append_message_event(
        store,
        "agent_viewer_sse",
        "session_viewer_sse",
        spawn_core::event::Source::Bridge,
        "viewer-sse-live",
    );
    for sse in [&mut sse_bearer, &mut sse_query] {
        let seen = read_tcp_until(sse, &format!("id: {live_id}\n"));
        assert!(seen.contains("\"session_viewer_sse\""), "{seen}");
    }
    drop((sse_bearer, sse_query));

    let viewer_post = raw_method(
        port,
        "POST",
        "/api/sessions/session_viewer_sse/input",
        &format!("{bearer_hdr}Content-Type: application/json\r\n"),
        r#"{"probe":true}"#,
    );
    assert_eq!(viewer_post.status, 403, "{viewer_post:?}");
    assert_eq!(
        viewer_post.body["error"].as_str(),
        Some(super::auth_token::READONLY_MUTATION_ERROR)
    );

    let admin_post = raw_method(
        port,
        "POST",
        "/api/sessions/session_viewer_sse/input",
        &format!("Authorization: Bearer {master}\r\nContent-Type: application/json\r\n"),
        r#"{"probe":true}"#,
    );
    assert_eq!(admin_post.status, 200, "{admin_post:?}");
    assert_eq!(admin_post.body["writable"], true);
}

#[test]
fn viewer_token_live_http_reads_and_sse_stream_succeed_while_mutations_return_403() {
    in_test_schema(|owner, store| {
        execution_starts(store);
        let master = "viewer-live-master-secret";
        let (viewer, expired) = mint_test_viewer_pair(master);
        with_live_viewer_server(owner, master, |port, _pools| {
            verify_live_viewer_requests(port, master, &viewer, &expired, store);
        });
    });
}

fn assert_no_trailing_bytes(client: &mut std::net::TcpStream) {
    use std::io::Read as _;
    client
        .set_read_timeout(Some(Duration::from_millis(400)))
        .expect("short timeout");
    let mut buf = [0_u8; 256];
    match client.read(&mut buf) {
        Ok(0) => {}
        Ok(n) => panic!("unexpected bytes after chunked EOF: {:?}", String::from_utf8_lossy(&buf[..n])),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) => {}
        Err(err) => panic!("unexpected trailing read error: {err}"),
    }
}

#[test]
fn viewer_token_sse_stream_closes_at_expiry_without_post_expiry_events() {
    use std::io::Read as _;
    in_test_schema(|owner, store| {
        execution_starts(store);
        let master = "viewer-sse-expiry-master";
        with_live_viewer_server(owner, master, |port, pools| {
            let now = super::auth_token::current_epoch_secs().expect("clock");
            let (short_viewer, expires_at_ms) =
                super::auth_token::mint_viewer_token(master, now, 2).expect("mint 2s viewer");
            let bearer_hdr = format!("Authorization: Bearer {short_viewer}\r\n");
            let mut sse_keepalive = open_sse(port, "/api/stream", &bearer_hdr);
            let mut sse_close = open_sse(
                port,
                &format!("/api/stream?token={short_viewer}"),
                "Connection: close\r\n",
            );
            sse_close
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");

            while super::auth_token::current_epoch_ms().is_some_and(|ms| ms < expires_at_ms + 1_000)
            {
                std::thread::sleep(Duration::from_millis(50));
            }

            let after_id = append_message_event(
                store,
                "agent_viewer_expired_sse",
                "session_viewer_expired_sse",
                spawn_core::event::Source::Bridge,
                "viewer-sse-after-expiry",
            );
            std::thread::sleep(Duration::from_millis(350));

            let mut close_tail = String::new();
            sse_close
                .read_to_string(&mut close_tail)
                .expect("expired Connection: close SSE must end at TCP EOF");
            assert!(close_tail.ends_with("0\r\n\r\n"), "{close_tail:?}");

            let ka_tail = read_tcp_until(&mut sse_keepalive, "0\r\n\r\n");
            assert_no_trailing_bytes(&mut sse_keepalive);

            for tail in [&close_tail, &ka_tail] {
                assert!(!tail.contains("session_viewer_expired_sse"), "{tail}");
                assert!(!tail.contains(&format!("id: {after_id}\n")), "{tail}");
            }
            drop((sse_close, sse_keepalive));

            for (path, hdr) in [
                ("/api/overview", bearer_hdr.as_str()),
                ("/api/stream", bearer_hdr.as_str()),
                (&format!("/api/stream?token={short_viewer}"), ""),
            ] {
                let (st, body) = raw_status(port, path, hdr);
                assert_eq!(st, 401, "{path}: {body}");
            }
            assert!(wait_until(
                Duration::from_secs(5),
                Duration::from_millis(25),
                || pools.events.stats().0 == 0
            ));
        });
    });
}
