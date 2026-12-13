#[test]
fn an_objective_is_read_whole_from_its_missions_backlog() {
    let dir = std::env::temp_dir().join(format!("spawn-serve-backlog-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    // Longer than the first lines `/api/rsi` sends.
    let prompt = format!(
        "Make the gate faster.\n{}",
        "Every line counts.\n".repeat(200)
    );
    let objective = json!({"id": 4, "title": "Faster gate", "prompt": prompt});
    std::fs::write(dir.join("004.json"), objective.to_string()).expect("write");
    let missions = json!([
        {"id": 3, "objectives": {"backlog": "/nowhere"}},
        {"id": 7, "objectives": {"backlog": dir.to_str()}},
    ]);

    let answer = objective_prompt(&missions, &json!({}), 7, 4).expect("the objective");
    assert_eq!(answer["prompt"], json!(prompt), "the whole prompt");
    assert_eq!(answer["prompt_bytes"], json!(prompt.len()));
    assert_eq!(answer["title"], "Faster gate");
    assert_eq!(answer["mission"], 7);
    assert!(
        objective_prompt(&missions, &json!({}), 7, 5).is_err(),
        "not in the backlog"
    );
    assert!(
        objective_prompt(&missions, &json!({}), 8, 4).is_err(),
        "no such open mission"
    );
    // A malformed path is refused before the store is opened.
    for rest in ["", "7", "7/", "x/4", "7/x", "7/4/1"] {
        let error = rsi_objective(rest).expect_err("malformed");
        assert!(error.starts_with(BAD_REQUEST), "{rest}: {error}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(target_endian = "little")]
#[test]
fn proc_net_tcp_rows_parse_into_addresses_and_uids() {
    let sockets = proc_sockets(TCP);
    assert_eq!(
        sockets.len(),
        4,
        "the header and a garbage line are skipped"
    );
    assert_eq!(
        sockets[1],
        ProcSocket {
            local: address("127.0.0.1:54321"),
            remote: address("127.0.0.1:8787"),
            uid: 1001,
        }
    );
    let six = proc_sockets(TCP6);
    assert_eq!(six[0].local, address("[::1]:54323"));
    // An IPv4-mapped address reads as the IPv4 one.
    assert_eq!(six[1].local, address("127.0.0.1:54324"));
    assert_eq!(six[1].uid, 1000);
}

#[cfg(target_endian = "little")]
#[test]
fn a_peers_uid_is_the_uid_of_its_own_end_of_the_connection() {
    let tables = [TCP.to_string(), TCP6.to_string()];
    assert_eq!(
        peer_uid(address("127.0.0.1:54321"), 8787, &tables),
        Some(1001)
    );
    assert_eq!(
        peer_uid(address("127.0.0.1:54322"), 8787, &tables),
        Some(1000)
    );
    assert_eq!(peer_uid(address("[::1]:54323"), 8787, &tables), Some(1001));
    assert_eq!(
        peer_uid(address("[::ffff:127.0.0.1]:54324"), 8787, &tables),
        Some(1000),
        "a dual-stack listener's IPv4 peer"
    );
    assert_eq!(
        peer_uid(address("127.0.0.1:54321"), 9999, &tables),
        None,
        "a connection to another port"
    );
    assert_eq!(peer_uid(address("127.0.0.1:1"), 8787, &tables), None);
    assert_eq!(
        peer_uid(address("127.0.0.1:54322"), 8787, &[]),
        None,
        "no /proc"
    );
}

#[test]
fn open_networks_are_cidrs_and_a_malformed_one_stops_serve() {
    assert!(open_networks(None).expect("unset").is_empty());
    assert!(open_networks(Some(" , ")).expect("empty").is_empty());
    let open = open_networks(Some("192.168.31.0/24, 100.64.0.0/10,fd00::/8, 10.0.0.5"))
        .expect("four networks");
    let shown: Vec<String> = open.iter().map(ToString::to_string).collect();
    assert_eq!(
        shown,
        [
            "192.168.31.0/24",
            "100.64.0.0/10",
            "fd00::/8",
            "10.0.0.5/32"
        ]
    );
    for wrong in [
        "192.168.31.0/33",
        "intranet",
        "192.168.31.0/x",
        "fd00::/129",
    ] {
        assert!(open_networks(Some(wrong)).is_err(), "{wrong} is refused");
    }
    for everything in ["0.0.0.0/0", "::/0"] {
        assert!(
            open_networks(Some(everything)).is_err(),
            "{everything} would be no token at all"
        );
    }
    let ip = |text: &str| text.parse::<std::net::IpAddr>().expect("ip");
    let lan = open[0];
    assert!(lan.contains(ip("192.168.31.7")));
    assert!(!lan.contains(ip("192.168.32.7")));
    assert!(
        lan.contains(ip("::ffff:192.168.31.7")),
        "IPv4 mapped into IPv6"
    );
    assert!(!lan.contains(ip("fd00::1")));
    assert!(open[2].contains(ip("fd12:3456::1")));
    assert!(open[3].contains(ip("10.0.0.5")) && !open[3].contains(ip("10.0.0.6")));
}

/// The owner's intranet reads without the token (2026-11-06, "No token
/// needed for the intranet"): a client inside an open network that names
/// this server by its address inside it. Nothing else does.
#[test]
fn a_client_on_an_open_network_reads_without_the_token_and_nothing_else_does() {
    let open = open_networks(Some("192.168.31.0/24")).expect("network");
    let peer = Some(address("192.168.31.50:51234"));
    let host = Some("192.168.31.112:8787");
    let port = Some(8787);
    assert!(open_network_request(peer, host, None, port, &open));
    assert!(open_network_request(
        peer,
        host,
        Some("http://192.168.31.112:8787"),
        port,
        &open
    ));
    assert!(
        open_network_request(
            Some(address("[::ffff:192.168.31.50]:51234")),
            host,
            None,
            port,
            &open
        ),
        "an IPv4 client on an IPv6 socket"
    );
    let refused = [
        (
            Some(address("100.126.1.1:51234")),
            host,
            None,
            "a client outside the network",
        ),
        (
            peer,
            Some("evil.example:8787"),
            None,
            "a page that rebinds its own name",
        ),
        (
            peer,
            Some("192.168.31.112:9999"),
            None,
            "a Host naming another port",
        ),
        (
            peer,
            Some("192.168.31.112"),
            None,
            "a Host with no port (port 80)",
        ),
        (
            peer,
            Some("8.8.8.8:8787"),
            None,
            "a Host outside the network",
        ),
        (
            peer,
            host,
            Some("http://evil.example"),
            "a cross-origin page",
        ),
        (
            peer,
            host,
            Some("https://192.168.31.112:8787"),
            "another scheme",
        ),
        (None, host, None, "no peer address"),
        (peer, None, None, "no Host"),
    ];
    for (peer, host, origin, why) in refused {
        assert!(
            !open_network_request(peer, host, origin, port, &open),
            "{why}"
        );
    }
    assert!(
        !open_network_request(peer, host, None, port, &[]),
        "no open network set: the token, as before"
    );
}

/// The handler itself lets an open network's client through with a token
/// set, and only then: here the "intranet" is loopback, the one network
/// a test can be a client on. A read let through finds no database (no
/// SPAWN_DATABASE_URL in the test), which is anything but 401.
#[test]
fn the_handler_opens_the_api_to_an_open_network_only() {
    let named = "Host: 127.0.0.1:PORT\r\n";
    assert_eq!(
        status_with(Some("secret"), "", "/api/overview", named),
        401,
        "no open network: the token"
    );
    assert_ne!(
        status_with(Some("secret"), "127.0.0.0/8", "/api/overview", named),
        401,
        "a client inside the open network naming this server by its address"
    );
    assert_eq!(
        status_with(
            Some("secret"),
            "127.0.0.0/8",
            "/api/overview",
            "Host: localhost:PORT\r\n"
        ),
        401,
        "a name, not an address: the token"
    );
    assert_eq!(
        status_with(Some("secret"), "10.0.0.0/8", "/api/overview", named),
        401,
        "a client outside the open network: the token"
    );
}

/// The body of an input every guard but the one tested lets through.
const BODY: &str = r#"{"text":"stop objective_87","key":"k-1"}"#;

/// `answer` refuses with `status`, before the database: these tests set
/// no SPAWN_DATABASE_URL, so a request past every guard would answer 500
/// "SPAWN_DATABASE_URL is not set" instead.
fn refused(answer: &Answer, status: u16, why: &str) {
    assert_eq!(answer.status, status, "{why}: {answer:?}");
    assert!(
        !answer.body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("SPAWN_DATABASE_URL"),
        "{why}: refused before the database"
    );
}

/// The read guard refuses an input as it refuses a read: the clients
/// that may read may write, and no other.
#[test]
fn the_read_guard_refuses_an_input_as_it_refuses_a_read() {
    let json = "Content-Type: application/json\r\n";
    for (token, open, headers, status, why) in [
        (
            Some("secret"),
            "",
            "Host: 127.0.0.1:PORT\r\n",
            401,
            "a token set and none carried",
        ),
        (
            Some("secret"),
            "",
            "Host: attacker.example:PORT\r\nOrigin: http://attacker.example:PORT\r\n",
            401,
            "a rebound name",
        ),
        (
            None,
            "",
            "Host: attacker.example:PORT\r\n",
            403,
            "no token set, a Host that does not name this server",
        ),
        (
            None,
            "",
            "Host: 127.0.0.1:PORT\r\nOrigin: http://attacker.example\r\n",
            403,
            "a page on another site",
        ),
        (
            Some("secret"),
            "127.0.0.0/8",
            "Host: 127.0.0.1:PORT\r\nOrigin: http://evil.example\r\n",
            401,
            "an open network's client from another site's page",
        ),
    ] {
        let headers = format!("{headers}{json}");
        refused(&post(token, open, None, INPUT, &headers, BODY), status, why);
    }
}

/// Past the read guard, an input without the token needs its page's own
/// `Origin`, which a browser sends with every POST: a script with no
/// Origin needs the token.
#[test]
fn an_input_without_the_token_needs_its_pages_origin() {
    let named = "Host: 127.0.0.1:PORT\r\nContent-Type: application/json\r\n";
    for (token, open, why) in [
        (None, "", "no token set"),
        (Some("secret"), "127.0.0.0/8", "an open network's client"),
    ] {
        let answer = post(token, open, None, INPUT, named, BODY);
        refused(&answer, 403, why);
        assert!(
            answer.body["error"]
                .as_str()
                .is_some_and(|error| error.contains("Origin")),
            "{why}: {answer:?}"
        );
    }
}

#[test]
fn the_input_path_takes_post_only() {
    for method in ["GET", "PUT", "DELETE", "PATCH"] {
        let answer = exchange(
            Some("secret"),
            "",
            None,
            &format!(
                "{method} {INPUT} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Authorization: Bearer secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        );
        refused(&answer, 405, method);
        assert!(answer.head.contains("Allow: POST"), "{method}: {answer:?}");
    }
}

/// Only JSON (a form or a text post is one a page may send without
/// asking first), and at most 16 KiB of it, declared or chunked.
#[test]
fn an_input_is_a_json_body_of_at_most_16_kib() {
    for content in [
        "",
        "Content-Type: text/plain\r\n",
        "Content-Type: application/x-www-form-urlencoded\r\n",
        "Content-Type: multipart/form-data; boundary=x\r\n",
    ] {
        let headers =
            format!("Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n{content}");
        refused(
            &post(Some("secret"), "", None, INPUT, &headers, BODY),
            415,
            content,
        );
    }
    let big = format!(r#"{{"text":"{}","key":"k-1"}}"#, "a".repeat(MAX_INPUT_BODY));
    refused(
        &post(Some("secret"), "", None, INPUT, SCRIPT, &big),
        413,
        "a body over 16 KiB",
    );
    let chunked = exchange(
        Some("secret"),
        "",
        None,
        &format!(
            "POST {INPUT} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
             Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\
             Connection: close\r\n\r\n{:x}\r\n{big}\r\n0\r\n\r\n",
            big.len()
        ),
    );
    refused(&chunked, 413, "a chunked body over 16 KiB");
}

/// The body names a text and its key, nothing else: no action type, no
/// agent; the text is one a person types.
#[test]
fn an_inputs_body_is_a_text_and_a_key_and_nothing_else() {
    let long = format!(
        r#"{{"text":"{}","key":"k-1"}}"#,
        "a".repeat(MAX_INPUT_TEXT + 1)
    );
    for (body, why) in [
        ("not json", "not JSON"),
        (r#"{"text":"x","key":"k","type":"stop"}"#, "an action type"),
        (
            r#"{"text":"x","key":"k","agent":"agent_worker_a"}"#,
            "an agent",
        ),
        (r#"{"text":"x"}"#, "no key"),
        (r#"{"key":"k"}"#, "no text"),
        (r#"{"text":"  \n ","key":"k"}"#, "a blank text"),
        (long.as_str(), "a text over 8 KiB"),
        (r#"{"text":"a\u001b[201~b","key":"k"}"#, "an escape"),
        (r#"{"text":"x","key":""}"#, "an empty key"),
        (r#"{"probe":true,"text":"x"}"#, "a probe with a text"),
    ] {
        refused(
            &post(Some("secret"), "", None, INPUT, SCRIPT, body),
            400,
            why,
        );
    }
    let other_key = format!("{SCRIPT}Idempotency-Key: other\r\n");
    refused(
        &post(Some("secret"), "", None, INPUT, &other_key, BODY),
        400,
        "a key in the body and another in the header",
    );
    let malformed = "/api/session/not%20a%20session/input";
    refused(
        &post(Some("secret"), "", None, malformed, SCRIPT, BODY),
        400,
        "a malformed session id",
    );
}

const KEY: &str = "/api/session/session_supervisor/key";

/// Verify a POST-only JSON write route's standard guard order: GET -> 405,
/// tokenless missing/cross-origin -> 403, non-JSON Content-Type -> 415.
fn assert_post_route_guards(path: &str, valid_body: &str) {
    let get = exchange(
        Some("secret"),
        "",
        None,
        &format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
             Authorization: Bearer secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    refused(&get, 405, "GET");
    let named = "Host: 127.0.0.1:PORT\r\nContent-Type: application/json\r\n";
    refused(&post(None, "", None, path, named, valid_body), 403, "no token and no Origin");
    let elsewhere = format!("{named}Origin: http://elsewhere.example\r\n");
    refused(&post(None, "", None, path, &elsewhere, valid_body), 403, "another site's page");
    let plain = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\nContent-Type: text/plain\r\n";
    refused(&post(Some("secret"), "", None, path, plain, valid_body), 415, "not JSON");
}

fn assert_reaches_db(answer: &Answer, why: &str) {
    assert_eq!(answer.status, 500, "{why}: {answer:?}");
    assert_eq!(
        answer.body["error"], "SPAWN_DATABASE_URL is not set",
        "{why}: every guard passed"
    );
}

fn post_script(path: &str, body: &str) -> Answer {
    post(Some("secret"), "", None, path, SCRIPT, body)
}

/// The key path has the input's guards (POST only, the page's Origin
/// without the token, JSON), and its body is a name of the closed set
/// and an idempotency key, nothing else: no text, no action type.
/// Past every guard it reaches the database (here none: 500).
#[test]
fn a_keys_path_has_the_inputs_guards_and_a_name_of_the_set() {
    let body = r#"{"name":"escape","key":"k-1"}"#;
    assert_post_route_guards(KEY, body);
    for (bad, why) in [
        ("not json", "not JSON"),
        (r#"{"name":"escape"}"#, "no idempotency key"),
        (r#"{"key":"k"}"#, "no name"),
        (r#"{"name":"f1","key":"k"}"#, "a key outside the set"),
        (r#"{"name":"Escape","key":"k"}"#, "names are exact"),
        (r#"{"name":"escape","key":"k","text":"x"}"#, "a text"),
        (r#"{"name":"escape","key":"k","type":"stop"}"#, "an action type"),
        (r#"{"name":"escape","key":""}"#, "an empty key"),
    ] {
        refused(&post_script(KEY, bad), 400, why);
    }
    let f1 = post_script(KEY, r#"{"name":"f1","key":"k"}"#);
    assert!(
        f1.body["error"]
            .as_str()
            .is_some_and(|error| error.contains(r#"key "f1" is not one of escape, up"#)),
        "the refusal names the key: {f1:?}"
    );
    assert_reaches_db(&post_script(KEY, body), "valid key");
}

/// The restart and reassign paths have the input's guards, an idempotency key,
/// and an optional reason of at most 2000 bytes with no control character.
#[test]
fn the_restart_and_reassign_paths_have_the_inputs_guards_and_a_reason_alone() {
    for path in [
        "/api/session/session_worker_a_7/restart",
        "/api/session/session_worker_a_7/reassign",
    ] {
        let body = r#"{"reason":"stalled on a hung tool","key":"move-1"}"#;
        assert_post_route_guards(path, body);
        let long = format!(r#"{{"reason":"{}","key":"k"}}"#, "x".repeat(2001));
        let long_key = format!(r#"{{"reason":"x","key":"{}"}}"#, "k".repeat(257));
        for (bad, why) in [
            ("not json", "not JSON"),
            (r#"{"reason":"stalled on a hung tool"}"#, "missing key"),
            (r#"{"reason":"x","key":""}"#, "empty key"),
            (r#"{"reason":"x","key":"k\u0007"}"#, "control char in key"),
            (long_key.as_str(), "key too long"),
            (r#"{"reason":"x","key":"k","task":7}"#, "a task"),
            (r#"{"reason":"x","key":"k","type":"stop"}"#, "an action type"),
            (r#"{"reason":"a\u001bb","key":"k"}"#, "a control character"),
            (long.as_str(), "too long"),
        ] {
            refused(&post_script(path, bad), 400, why);
        }
        refused(
            &post(Some("secret"), "", None, path, &format!("{SCRIPT}Idempotency-Key: other-key\r\n"), body),
            400,
            "mismatched body key and Idempotency-Key header",
        );
        assert_reaches_db(&post_script(path, body), "body key");
        assert_eq!(
            post(Some("secret"), "", None, path, &format!("{SCRIPT}Idempotency-Key: move-1\r\n"), body).status,
            500
        );
        assert_eq!(
            post(
                Some("secret"),
                "",
                None,
                path,
                &format!("{SCRIPT}Idempotency-Key: header-move-1\r\n"),
                r#"{"reason":"stalled"}"#,
            )
            .status,
            500
        );
    }
}

const RESUME: &str = "/api/mission/6/resume";

/// The resume path has the input's guards, a body of a halt and a key alone
/// (or a probe), and a mission named by its number.
#[test]
fn a_resumes_path_has_the_inputs_guards_and_a_halt_and_a_key() {
    let body = r#"{"halt":61,"key":"k-1"}"#;
    assert_post_route_guards(RESUME, body);
    for (bad, why) in [
        ("not json", "not JSON"),
        (r#"{"halt":61}"#, "no idempotency key"),
        (r#"{"key":"k"}"#, "no halt"),
        (r#"{"halt":"61","key":"k"}"#, "a halt that is no event id"),
        (r#"{"halt":61,"key":"k","by":"owner"}"#, "who resumes"),
        (r#"{"halt":61,"key":""}"#, "an empty key"),
        (r#"{"probe":true,"halt":61}"#, "a probe with a halt"),
    ] {
        refused(&post_script(RESUME, bad), 400, why);
    }
    for path in ["/api/mission/six/resume", "/api/mission/-1/resume"] {
        refused(&post_script(path, body), 400, "a mission that is no number");
    }
    refused(
        &post(Some("secret"), "", None, RESUME, &format!("{SCRIPT}Idempotency-Key: other\r\n"), body),
        400,
        "a key in the body and another in the header",
    );
    for reaching in [body, r#"{"probe":true}"#] {
        assert_reaches_db(&post_script(RESUME, reaching), reaching);
    }
    assert_eq!(
        post(Some("secret"), "", None, RESUME, &format!("{SCRIPT}Idempotency-Key: k-1\r\n"), r#"{"halt":61}"#).status,
        500
    );
}

/// A person's resume reaches the test database as the `spawn_human`
/// login: the halt the mission is in, once per key, `by` human; any
/// other is 409 with the reason and records nothing; no mission is 404.
#[test]
fn a_persons_resume_reaches_the_test_database_once_for_the_halt_it_names() {
    in_test_schema(|owner, store| {
        let to = |path: &str, body: &str| {
            post(
                Some("secret"),
                "",
                Some(owner.to_string()),
                path,
                SCRIPT,
                body,
            )
        };
        let mission = store
            .mission_add("Resumed from the page", &json!([]), "human")
            .expect("a mission");
        let path = format!("/api/mission/{mission}/resume");
        let probe = to(&path, r#"{"probe":true}"#);
        assert_eq!(probe.status, 200, "{probe:?}");
        let idle = to(&path, r#"{"halt":1,"key":"r-0"}"#);
        assert_eq!(idle.status, 409, "{idle:?}");
        assert!(
            idle.body["error"]
                .as_str()
                .is_some_and(|error| error.contains("not halted")),
            "{idle:?}"
        );
        let halt = store
            .integrator_record(&json!({"type": "mission.halted", "id": mission,
                                       "reason": "the scenarios fell from 5 to 2",
                                       "gone": ["c.sh"]}))
            .expect("halted");
        let stale = to(&path, &format!(r#"{{"halt":{},"key":"r-1"}}"#, halt - 1));
        assert_eq!(stale.status, 409, "{stale:?}");
        let missing = to(
            "/api/mission/999999/resume",
            &format!(r#"{{"halt":{halt},"key":"r-1"}}"#),
        );
        assert_eq!(missing.status, 404, "{missing:?}");
        let body = format!(r#"{{"halt":{halt},"key":"r-2"}}"#);
        let first = to(&path, &body);
        assert_eq!(first.status, 202, "{first:?}");
        let event = first.body["event"].as_i64().expect("the record's event");
        let again = to(&path, &body);
        assert_eq!(again.status, 202, "{again:?}");
        assert_eq!(again.body["event"], event, "a retried POST resumes once");
        let board = store.mission_board(10).expect("the board");
        assert!(board["missions"][0]["halted"].is_null());
        assert!(board["missions"][0]["halt"].is_null());
        let mut client =
            postgres::Client::connect(owner, postgres::NoTls).expect("the owner connects");
        let records: Vec<serde_json::Value> = client
            .query(
                "select kind -> 'detail' -> 'record' from spawn_events
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'type' = 'mission.resumed'",
                &[],
            )
            .expect("the records")
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0]["by"], "human");
        assert_eq!(records[0]["halt"], halt);
        assert_eq!(records[0]["id"], mission);
    });
}

/// Who may write past the guards: the token's holder from anywhere, the
/// page itself on an open network, and, with no token set, the owner's
/// own client. Each reaches the database (here none: 500).
#[test]
fn the_clients_that_read_may_write_from_their_own_page() {
    let body = r#"{"text":"hello","key":"k-1"}"#;
    let reached = |answer: Answer, why: &str| {
        assert_eq!(answer.status, 500, "{why}: {answer:?}");
        assert_eq!(
            answer.body["error"], "SPAWN_DATABASE_URL is not set",
            "{why}: every guard passed"
        );
    };
    reached(
        post(Some("secret"), "", None, INPUT, SCRIPT, body),
        "the token, no Origin",
    );
    reached(
        post(
            Some("secret"),
            "",
            None,
            INPUT,
            &format!("{SCRIPT}Origin: http://elsewhere.example\r\n"),
            body,
        ),
        "the token from another page: it holds the token",
    );
    reached(
        post(Some("secret"), "127.0.0.0/8", None, INPUT, PAGE, body),
        "an open network's page, naming this server by its address",
    );
    reached(
        post(
            Some("secret"),
            "",
            None,
            &format!("{INPUT}?token=secret"),
            PAGE,
            body,
        ),
        "the token as a parameter",
    );
    reached(
        post(
            Some("secret"),
            "",
            None,
            INPUT,
            "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
             Content-Type: Application/JSON; charset=utf-8\r\n",
            body,
        ),
        "JSON with a charset",
    );
    let local = post(None, "", None, INPUT, PAGE, body);
    if owner_known() {
        reached(local, "no token set: the owner's own client (this test)");
    } else {
        assert_eq!(local.status, 403, "no /proc: no client is the owner's");
    }
    let probe = post(None, "", None, INPUT, PAGE, r#"{"probe":true}"#);
    if owner_known() {
        reached(probe, "a probe passes the same guards");
    }
}

#[test]
fn a_read_path_takes_get_and_head_only() {
    for method in ["POST", "PUT", "DELETE"] {
        let answer = exchange(
            None,
            "",
            None,
            &format!(
                "{method} /api/overview HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        );
        assert_eq!(answer.status, 405, "{method}");
        assert!(answer.head.contains("Allow: GET"), "{answer:?}");
    }
    // A GET still reads (no database here: anything but 405).
    assert_eq!(
        status_with(
            None,
            "",
            "/api/session/not%20a%20session",
            "Host: 127.0.0.1:PORT\r\n"
        ),
        400
    );
}

#[test]
fn a_persons_text_and_its_page_are_checked_as_typed() {
    assert_eq!(
        typed_text(Some("hi\tthere\r\nok".into())),
        Ok("hi\tthere\r\nok".into())
    );
    assert_eq!(
        typed_text(Some("字".repeat(MAX_INPUT_TEXT / 3))).map(|text| text.len()),
        Ok(MAX_INPUT_TEXT / 3 * 3)
    );
    for bad in [
        None,
        Some(String::new()),
        Some(" \n\t".to_string()),
        Some("a".repeat(MAX_INPUT_TEXT + 1)),
        Some("\u{1b}[A".to_string()),
        Some("\u{9b}A".to_string()),
        Some("a\u{0}b".to_string()),
    ] {
        assert!(typed_text(bad.clone()).is_err(), "{bad:?}");
    }
    assert!(is_json(Some("application/json")));
    assert!(is_json(Some(" application/JSON ; charset=utf-8")));
    assert!(!is_json(Some("text/plain")));
    assert!(!is_json(Some("application/json-seq")));
    assert!(!is_json(None));
    assert!(same_origin(
        Some("127.0.0.1:8787"),
        Some("http://127.0.0.1:8787")
    ));
    assert!(same_origin(
        Some("LOCALHOST:8787"),
        Some("http://localhost:8787")
    ));
    assert!(!same_origin(Some("127.0.0.1:8787"), None), "no Origin");
    assert!(!same_origin(None, Some("http://127.0.0.1:8787")));
    assert!(!same_origin(
        Some("127.0.0.1:8787"),
        Some("https://127.0.0.1:8787")
    ));
    assert!(!same_origin(
        Some("127.0.0.1:8787"),
        Some("http://127.0.0.1:9999")
    ));
    assert!(!same_origin(Some("127.0.0.1:8787"), Some("null")));
}


/// The accepted case, end to end through the handler into the test
/// database: the probe writes nothing; an input to a session that runs
/// no execution is refused 409 with the reason and records nothing
/// (objective 040); once it runs, an input is the command `spawn submit
/// --principal human` makes, and a retried POST types once.
#[test]
fn a_persons_input_reaches_the_test_database_once() {
    in_test_schema(|owner, store| {
        let commands = || {
            store
                .commands_json("session_supervisor", 50, 120_000)
                .expect("commands")
        };
        let to = |token, open, headers: &str, path: &str, body: &str| {
            post(token, open, Some(owner.to_string()), path, headers, body)
        };
        let probe = to(Some("secret"), "", SCRIPT, INPUT, r#"{"probe":true}"#);
        assert_eq!(probe.status, 200, "{probe:?}");
        assert_eq!(probe.body["writable"], true);
        assert_eq!(probe.body["max_text_bytes"], MAX_INPUT_TEXT);
        assert_eq!(commands(), json!([]), "a probe writes nothing");

        // Nothing runs yet: refused with the reason, nothing recorded.
        let stopped = to(
            Some("secret"),
            "",
            SCRIPT,
            INPUT,
            r#"{"text":"anyone there?","key":"page-0"}"#,
        );
        assert_eq!(stopped.status, 409, "{stopped:?}");
        assert_eq!(
            stopped.body["error"],
            "session_supervisor runs no execution: an input needs a running engine; \
             resume the session"
        );
        assert_eq!(commands(), json!([]), "a refused input records nothing");
        execution_starts(store);

        let body = r#"{"text":"Stop objective_87 and report.\nThanks","key":"page-1"}"#;
        let first = to(Some("secret"), "", SCRIPT, INPUT, body);
        assert_eq!(first.status, 202, "{first:?}");
        assert_eq!(first.body["principal"], "human");
        assert_eq!(first.body["session_id"], "session_supervisor");
        let id = first.body["command_id"].as_u64().expect("a command");
        let again = to(Some("secret"), "", SCRIPT, INPUT, body);
        assert_eq!(again.status, 202);
        assert_eq!(again.body["command_id"], id, "a retried POST types once");
        let listed = commands();
        assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
        assert_eq!(listed[0]["command_id"], id);
        assert_eq!(listed[0]["principal"], "human");
        assert_eq!(listed[0]["action"], "input");
        assert_eq!(listed[0]["text"], "Stop objective_87 and report.\nThanks");
        assert_eq!(listed[0]["state"], "pending");
        assert_eq!(listed[0]["waiting"], false);

        // The key is that message's: other text under it is refused,
        // not answered with the first command (GitHub #16 item 8).
        let other = to(
            Some("secret"),
            "",
            SCRIPT,
            INPUT,
            r#"{"text":"Something else","key":"page-1"}"#,
        );
        assert_eq!(other.status, 409, "{other:?}");
        assert_eq!(
            other.body["error"],
            "idempotency key 'page-1' was already used for another input or key: send \
             this one with a new key"
        );
        assert_eq!(commands().as_array().map(Vec::len), Some(1));

        // The key in a header, from the page of an open network.
        let page_with_key = format!("{PAGE}Idempotency-Key: page-2\r\n");
        let header = to(
            Some("secret"),
            "127.0.0.0/8",
            &page_with_key,
            INPUT,
            r#"{"text":"second"}"#,
        );
        assert_eq!(header.status, 202, "{header:?}");
        assert_ne!(header.body["command_id"], id);
        if owner_known() {
            let local = to(None, "", PAGE, INPUT, r#"{"text":"third","key":"page-3"}"#);
            assert_eq!(
                local.status, 202,
                "no token set, the owner's client: {local:?}"
            );
        }
        let unknown = to(
            Some("secret"),
            "",
            SCRIPT,
            "/api/session/session_never_seen/input",
            r#"{"text":"hello","key":"page-4"}"#,
        );
        assert_eq!(unknown.status, 404, "{unknown:?}");
        let listed = commands();
        let listed = listed.as_array().expect("a list");
        assert!(listed.iter().all(|command| command["principal"] == "human"));
        assert_eq!(listed.len(), if owner_known() { 3 } else { 2 });
    });
}

/// A person's key end to end through the handler into the test
/// database: refused 409 with the reason while the session runs no
/// execution (and nothing recorded), then the key command `spawn submit
/// --principal human` makes, once for a retried POST; 404 for a session
/// no agent has used.
#[test]
fn a_persons_key_reaches_the_test_database_once_and_only_into_a_running_engine() {
    in_test_schema(|owner, store| {
        let commands = || {
            store
                .commands_json("session_supervisor", 50, 120_000)
                .expect("commands")
        };
        let to = |path: &str, body: &str| {
            post(
                Some("secret"),
                "",
                Some(owner.to_string()),
                path,
                SCRIPT,
                body,
            )
        };
        let stopped = to(KEY, r#"{"name":"escape","key":"key-1"}"#);
        assert_eq!(stopped.status, 409, "{stopped:?}");
        assert_eq!(
            stopped.body["error"],
            "session_supervisor runs no execution: a key needs a running engine; resume \
             the session"
        );
        assert_eq!(commands(), json!([]), "a refused key records nothing");

        execution_starts(store);
        let body = r#"{"name":"down","key":"key-2"}"#;
        let first = to(KEY, body);
        assert_eq!(first.status, 202, "{first:?}");
        assert_eq!(first.body["principal"], "human");
        assert_eq!(first.body["key"], "down");
        let id = first.body["command_id"].as_u64().expect("a command");
        let again = to(KEY, body);
        assert_eq!(
            again.body["command_id"], id,
            "a retried POST makes one command"
        );
        let listed = commands();
        assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
        assert_eq!(listed[0]["action"], "key");
        assert_eq!(listed[0]["text"], "down");
        assert_eq!(listed[0]["principal"], "human");
        let unknown = to(
            "/api/session/session_never_seen/key",
            r#"{"name":"up","key":"key-3"}"#,
        );
        assert_eq!(unknown.status, 404, "{unknown:?}");
    });
}

#[test]
fn only_the_owners_loopback_client_reads_without_the_token() {
    let loopback = Some(address("127.0.0.1:54322"));
    assert!(local_exemption(true, loopback, Some(1000), Some(1000)));
    assert!(
        !local_exemption(true, loopback, Some(1001), Some(1000)),
        "another user on this machine"
    );
    assert!(
        !local_exemption(true, loopback, None, Some(1000)),
        "uid unknown"
    );
    assert!(
        !local_exemption(true, loopback, None, None),
        "no /proc at all"
    );
    assert!(
        !local_exemption(false, loopback, Some(1000), Some(1000)),
        "off"
    );
    assert!(
        !local_exemption(
            true,
            Some(address("192.168.1.10:5000")),
            Some(1000),
            Some(1000)
        ),
        "not loopback"
    );
    assert!(!local_exemption(true, None, Some(1000), Some(1000)));
}

#[test]
fn this_processs_own_connection_is_found_as_the_owners() {
    let Some(owner) = owner_uid() else {
        return; // No /proc: nothing is exempt, and nothing to find.
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("bound").port();
    let client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let (_server_end, peer) = listener.accept().expect("accept");
    assert_eq!(peer, client.local_addr().expect("client address"));
    let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect();
    assert_eq!(peer_uid(peer, port, &tables), Some(owner));
}


#[test]
fn only_a_loopback_address_serves_without_a_token() {
    assert!(is_loopback("127.0.0.1:8787"));
    assert!(is_loopback("[::1]:8787"));
    assert!(!is_loopback("0.0.0.0:8787"));
    assert!(!is_loopback("[::]:8787"));
    assert!(!is_loopback("192.168.1.10:8787"));
    assert!(!is_loopback("not an address"));
    assert_eq!(access_token("127.0.0.1:8787", None), Ok(None));
    assert!(access_token("0.0.0.0:8787", None).is_err());
    assert_eq!(
        access_token("0.0.0.0:8787", Some("t".to_string())),
        Ok(Some("t".to_string()))
    );
}

/// Audit L11: a token the browser could never send as a header is
/// refused at start, the same rule as the UI's (web/src/token.ts).
#[test]
fn serve_refuses_a_token_no_browser_can_send() {
    for good in [
        "t",
        "bb-serve-token-1",
        &"a".repeat(512),
        "!~#%&*+-./:=?@^_|",
    ] {
        assert!(
            access_token("0.0.0.0:8787", Some(good.to_string())).is_ok(),
            "{good}"
        );
    }
    for bad in [
        "",
        "a b",
        "a\nb",
        "a\rb",
        "a\u{0}b",
        "a\tb",
        "令牌",
        "café",
        &"a".repeat(513),
    ] {
        let refused =
            access_token("127.0.0.1:8787", Some(bad.to_string())).expect_err("not a token");
        assert!(refused.contains("visible ASCII"), "{bad:?}: {refused}");
    }
}

#[test]
fn serve_token_prefers_keep_credential_over_env_and_fails_closed() {
    use std::os::unix::fs::PermissionsExt;

    let dir = crate::storage::tests::scratch("serve-token-keep");
    assert_eq!(
        super::serve_token_with(None, Some("env-tok-1".to_string())).unwrap(),
        Some("env-tok-1".to_string())
    );
    assert_eq!(
        super::serve_token_with(Some(&dir), Some("env-tok-2".to_string())).unwrap(),
        Some("env-tok-2".to_string())
    );

    let keep_tok = "keep-tok-9941";
    let path = dir.join("spawn-serve.token");
    std::fs::write(&path, format!("{keep_tok}\n")).expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).expect("mode");
    assert_eq!(
        super::serve_token_with(Some(&dir), Some("env-tok-ignored".to_string())).unwrap(),
        Some(keep_tok.to_string())
    );

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("bad mode");
    let err = super::serve_token_with(Some(&dir), Some("env-tok-fallback-forbidden".into()))
        .expect_err("bad mode must fail closed");
    assert!(err.starts_with("credential spawn-serve.token"));
    assert!(!err.contains(keep_tok));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_server_is_named_by_loopback_and_its_bound_address() {
    let loopback = ["127.0.0.1:8787", "localhost:8787", "[::1]:8787"];
    assert_eq!(server_hosts("127.0.0.1:8787", 8787), loopback);
    assert_eq!(
        server_hosts("0.0.0.0:8787", 8787),
        loopback,
        "a wildcard names nothing"
    );
    assert_eq!(server_hosts("[::]:8787", 8787), loopback);
    assert_eq!(
        server_hosts("192.168.1.10:0", 41000)
            .last()
            .map(String::as_str),
        Some("192.168.1.10:41000"),
        "the bound port, not the requested 0"
    );
    assert_eq!(
        server_hosts("Spawn-Box:8787", 8787)
            .last()
            .map(String::as_str),
        Some("spawn-box:8787")
    );
}

#[test]
fn only_this_servers_host_and_origin_read_without_the_token() {
    let hosts = server_hosts("192.168.1.10:8787", 8787);
    for host in [
        "127.0.0.1:8787",
        "localhost:8787",
        "LOCALHOST:8787",
        "[::1]:8787",
        "192.168.1.10:8787",
    ] {
        assert!(tokenless_request(Some(host), None, &hosts), "{host}");
    }
    // DNS rebinding: the page's own name reaches 127.0.0.1.
    assert!(!tokenless_request(
        Some("attacker.example:8787"),
        None,
        &hosts
    ));
    assert!(!tokenless_request(Some("attacker.example"), None, &hosts));
    // Another port is another origin; no Host at all is refused.
    assert!(!tokenless_request(Some("127.0.0.1:9999"), None, &hosts));
    assert!(!tokenless_request(Some("localhost"), None, &hosts));
    assert!(!tokenless_request(None, None, &hosts));
    // Origin: the same host over http, or none; anything else is foreign.
    let same = Some("http://127.0.0.1:8787");
    assert!(tokenless_request(Some("127.0.0.1:8787"), same, &hosts));
    assert!(tokenless_request(
        Some("localhost:8787"),
        Some("http://localhost:8787"),
        &hosts
    ));
    for origin in [
        "http://attacker.example",
        "http://attacker.example:8787",
        "http://localhost:8787",
        "https://127.0.0.1:8787",
        "null",
    ] {
        assert!(
            !tokenless_request(Some("127.0.0.1:8787"), Some(origin), &hosts),
            "{origin}"
        );
    }
    // Port 80 is implied on both sides.
    let web = server_hosts("127.0.0.1:80", 80);
    assert!(tokenless_request(
        Some("localhost"),
        Some("http://localhost"),
        &web
    ));
}

/// Status of one GET of `path` from `serve`'s request handler with no
/// token set, sending `headers` (each line ending in CRLF, `PORT` replaced
/// by the server's port) and no other.
fn tokenless_status(path: &str, headers: &str) -> u16 {
    status_with(None, "", path, headers)
}

/// Status of one GET of `path` from `serve`'s request handler with
/// `token` set (or none) and `open` as `SPAWN_SERVE_OPEN_NETWORKS`,
/// sending `headers` as [`tokenless_status`] does.
fn status_with(token: Option<&'static str>, open: &str, path: &str, headers: &str) -> u16 {
    exchange(
        token,
        open,
        None,
        &format!("GET {path} HTTP/1.1\r\n{headers}Connection: close\r\n\r\n"),
    )
    .status
}

/// The headers of the page's own POST: its Host, its Origin, JSON.
const PAGE: &str = "Host: 127.0.0.1:PORT\r\nOrigin: http://127.0.0.1:PORT\r\n\
                    Content-Type: application/json\r\n";

/// The headers of a script with the token: no Origin.
const SCRIPT: &str = "Host: 127.0.0.1:PORT\r\nAuthorization: Bearer secret\r\n\
                      Content-Type: application/json\r\n";

const INPUT: &str = "/api/session/session_supervisor/input";

/// Whether this host can tell the owner's sockets (`/proc`): with no
/// token set, only the owner's client types.
fn owner_known() -> bool {
    owner_uid().is_some()
}


const MASTER: &str = "/api/master/message";

/// `POST /api/master/message` has the input's guards in its order, and
/// its body is a text, a mode and a key, or a probe, nothing else.
#[test]
fn the_master_messages_path_has_the_inputs_guards() {
    let body = r#"{"text":"hello","key":"m-1"}"#;
    assert_post_route_guards(MASTER, body);
    let huge = format!(r#"{{"text":"{}","key":"m"}}"#, "x".repeat(MAX_INPUT_BODY));
    assert_eq!(post_script(MASTER, &huge).status, 413);
    for (bad, why) in [
        (r#"{"text":"hi"}"#, "no key"),
        (r#"{"text":"   ","key":"k"}"#, "a blank text"),
        (r#"{"text":"a\u001b[2J","key":"k"}"#, "an escape"),
        (r#"{"text":"hi","key":"k","mode":"shout"}"#, "an unknown mode"),
        (r#"{"text":"hi","key":"k","session":"session_worker_a"}"#, "a session"),
        (r#"{"probe":true,"text":"hi"}"#, "a probe with a text"),
        (r#"{"probe":true,"context":{"kind":"feature","id":"cap-web-dashboard"}}"#, "a probe with a context"),
        (r#"{"text":"hi","key":"k","context":{"kind":"feature","id":"  "}}"#, "a blank feature id"),
        (r#"{"text":"hi","key":"k","context":{"kind":"friction","bucket":""}}"#, "a blank friction bucket"),
        (r#"{"text":"hi","key":"k","context":{"kind":"alert","id":" "}}"#, "a blank alert id"),
        (r#"{"text":"hi","key":"k","context":{"kind":"mission","id":0}}"#, "a mission id of zero"),
        (r#"{"text":"hi","key":"k","context":{"kind":"mission","id":-3}}"#, "a negative mission id"),
        (r#"{"text":"hi","key":"k","context":{"kind":"feature","id":"a","extra":1}}"#, "an unknown context field"),
        (r#"{"text":"hi","key":"k","context":{"kind":"nonsense","id":"a"}}"#, "an unknown context kind"),
    ] {
        let answer = post_script(MASTER, bad);
        assert_eq!(answer.status, 400, "{why}: {answer:?}");
    }
    let long = format!(r#"{{"text":"{}","key":"k"}}"#, "x".repeat(MAX_INPUT_TEXT + 1));
    assert_eq!(post_script(MASTER, &long).status, 400);
    assert_reaches_db(&post_script(MASTER, body), "master body");
    assert_reaches_db(
        &post_script(
            MASTER,
            r#"{"text":"why?","key":"m-context","context":{"kind":"feature","id":"cap-web-dashboard","title":"Dashboard"}}"#,
        ),
        "anchored master body",
    );
}

const PAUSE: &str = "/api/missions/6/pause";

/// `POST /api/missions/<id>/pause` has the input's guards, an empty body
/// is a pause without a reason, and anything but a reason is refused.
#[test]
fn the_missions_pause_path_takes_an_optional_reason_and_an_empty_body() {
    assert_post_route_guards(PAUSE, "{}");
    for body in [r#"{"reason":"x","key":"k"}"#, r#"{"reason":5}"#] {
        assert_eq!(post_script(PAUSE, body).status, 400, "{body}");
    }
    for body in ["", "{}", r#"{"reason":"  "}"#] {
        assert_reaches_db(&post_script(PAUSE, body), body);
    }
}

/// The page anchor is a closed ADT: every kind deserializes to its own
/// variant, an unknown kind or field is refused, and its one-line prefix
/// is the same bytes for the same anchor.
#[test]
fn a_master_context_is_a_closed_anchor_with_one_deterministic_prefix() {
    use super::MasterContext;
    let feature: MasterContext = serde_json::from_value(json!({
        "kind": "feature", "id": "cap-web-dashboard", "title": "Dashboard\n  panel"
    }))
    .expect("a feature anchor");
    assert_eq!(
        feature.prefix(),
        "[context: feature=cap-web-dashboard | Dashboard panel]\n"
    );
    let mission: MasterContext = serde_json::from_value(json!({
        "kind": "mission", "id": 7, "title": "Wave A1"
    }))
    .expect("a mission anchor");
    assert_eq!(mission.prefix(), "[context: mission=7 | Wave A1]\n");
    let friction: MasterContext = serde_json::from_value(json!({
        "kind": "friction", "bucket": "handoff_schema_reject"
    }))
    .expect("a friction anchor");
    assert_eq!(
        friction.prefix(),
        "[context: friction=handoff_schema_reject]\n"
    );
    let alert: MasterContext = serde_json::from_value(json!({
        "kind": "alert", "id": "source_main_red", "severity": "warning"
    }))
    .expect("an alert anchor");
    assert_eq!(
        alert.prefix(),
        "[context: alert=source_main_red | warning]\n"
    );
    assert_eq!(
        serde_json::to_value(&feature).expect("serialized"),
        json!({"kind": "feature", "id": "cap-web-dashboard", "title": "Dashboard\n  panel"})
    );
    for (body, why) in [
        (json!({"kind": "nonsense", "id": "a"}), "an unknown kind"),
        (json!({"kind": "feature"}), "no id"),
        (json!({"kind": "feature", "id": "a", "extra": 1}), "a field"),
    ] {
        assert!(
            serde_json::from_value::<MasterContext>(body).is_err(),
            "{why}"
        );
    }
    for (body, why) in [
        (json!({"kind": "feature", "id": "  "}), "a blank feature id"),
        (json!({"kind": "friction", "bucket": ""}), "a blank bucket"),
        (json!({"kind": "alert", "id": " "}), "a blank alert id"),
        (json!({"kind": "mission", "id": 0}), "a zero mission"),
        (json!({"kind": "mission", "id": -1}), "a negative mission"),
    ] {
        let context: MasterContext =
            serde_json::from_value(body).expect("deserializes before it is checked");
        assert!(context.validate().is_err(), "{why}");
    }
    // A long field stays one bounded line.
    let long: MasterContext = serde_json::from_value(json!({
        "kind": "feature", "id": "x".repeat(400)
    }))
    .expect("a long id");
    let prefix = long.prefix();
    assert_eq!(prefix, format!("[context: feature={}…]\n", "x".repeat(160)));
    assert_eq!(prefix.lines().count(), 1, "one line: {prefix}");
}

/// Issue #91, through the handler into the test database: a message to
/// a supervisor that runs no execution wakes it (never 409), a retried
/// POST makes nothing, every mode is taken, and another request under a
/// used key is 409.
#[test]
fn a_master_message_wakes_a_stopped_supervisor_and_is_typed_once() {
    in_test_schema(|owner, store| {
        let commands = || {
            store
                .commands_json("session_supervisor", 50, 120_000)
                .expect("commands")
        };
        let to = |body: &str| {
            post(
                Some("secret"),
                "",
                Some(owner.to_string()),
                MASTER,
                SCRIPT,
                body,
            )
        };
        let probe = to(r#"{"probe":true}"#);
        assert_eq!(probe.status, 200, "{probe:?}");
        assert_eq!(probe.body["session_id"], "session_supervisor");
        assert_eq!(
            probe.body["modes"],
            json!(["auto", "steer", "queue", "restart"])
        );
        assert_eq!(commands(), json!([]), "a probe writes nothing");

        let body = r#"{"text":"Are you there?","key":"mm-1"}"#;
        let woke = to(body);
        assert_eq!(woke.status, 202, "{woke:?}");
        assert_eq!(woke.body["session_id"], "session_supervisor");
        assert_eq!(woke.body["principal"], "human");
        assert_eq!(woke.body["mode"], "auto");
        assert!(woke.body["wake_command_id"].is_i64(), "{woke:?}");
        assert!(woke.body["command_id"].is_i64());
        let again = to(body);
        assert_eq!(again.status, 202);
        assert_eq!(again.body["command_id"], woke.body["command_id"]);
        assert_eq!(again.body["wake_command_id"], woke.body["wake_command_id"]);
        let listed = commands();
        assert_eq!(listed.as_array().map(Vec::len), Some(2), "{listed}");
        // Newest first: the input after its wake.
        assert_eq!(listed[0]["action"], "input");
        assert_eq!(listed[0]["text"], "Are you there?");
        assert_eq!(listed[1]["action"], "start");
        let other = to(r#"{"text":"Something else","key":"mm-1"}"#);
        assert_eq!(other.status, 409, "{other:?}");

        execution_starts(store);
        for (mode, key) in [("queue", "mm-2"), ("steer", "mm-3"), ("restart", "mm-4")] {
            let answer = to(&format!(
                r#"{{"text":"mode {mode}","key":"{key}","mode":"{mode}"}}"#
            ));
            assert_eq!(answer.status, 202, "{mode}: {answer:?}");
            assert_eq!(answer.body["mode"], mode);
        }
        let header = format!("{SCRIPT}Idempotency-Key: mm-5\r\n");
        let keyed = post(
            Some("secret"),
            "",
            Some(owner.to_string()),
            MASTER,
            &header,
            r#"{"text":"by header"}"#,
        );
        assert_eq!(keyed.status, 202, "{keyed:?}");
        let actions: Vec<String> = commands()
            .as_array()
            .expect("a list")
            .iter()
            .map(|command| command["action"].as_str().unwrap_or("?").to_string())
            .collect();
        // Newest first: by header (woken by restart's start, after its
        // pending stop: no wake of its own); restart's input, its own
        // start (the first start, still in flight, is older than the
        // stop that would end what it begins) and its stop; steer's
        // input and Esc; queue's input; the first input and its start.
        assert_eq!(
            actions,
            [
                "input", "input", "start", "stop", "input", "key", "input", "input", "start"
            ]
            .map(str::to_string),
            "the newest first"
        );
        let listed = commands();
        let (restart_wake, restart_stop) = (
            listed[2]["command_id"].as_i64().expect("an id"),
            listed[3]["command_id"].as_i64().expect("an id"),
        );
        assert!(
            restart_wake > restart_stop,
            "the wake is newer than the stop"
        );
        // A page anchor is one deterministic line before the person's
        // words, as the supervisor reads them.
        let anchored = to(r#"{"text":"Why is it red?","key":"mm-anchor",
                "context":{"kind":"alert","id":"source_main_red","severity":"warning"}}"#);
        assert_eq!(anchored.status, 202, "{anchored:?}");
        let listed = commands();
        assert_eq!(
            listed[0]["text"],
            "[context: alert=source_main_red | warning]\nWhy is it red?"
        );
    });
}

/// Issue #91: `POST /api/approvals/<session_id>/act` with `keys` and `text`,
/// through the handler into the test database: each key its own
/// command, a digit stored as `digit<n>`; refused 409 while nothing
/// runs, and nothing recorded.
#[test]
fn an_act_presses_keys_and_types_text_into_a_running_engine_once() {
    in_test_schema(|owner, store| {
        const ACT: &str = "/api/approvals/session_supervisor/act";
        let commands = || {
            store
                .commands_json("session_supervisor", 50, 120_000)
                .expect("commands")
        };
        let to = |body: &str| {
            post(
                Some("secret"),
                "",
                Some(owner.to_string()),
                ACT,
                SCRIPT,
                body,
            )
        };
        let probe = to(r#"{"probe":true}"#);
        assert_eq!(probe.status, 200, "{probe:?}");
        assert!(
            probe.body["keys"]
                .as_array()
                .is_some_and(|keys| keys.contains(&json!("digit1")))
        );
        let stopped = to(r#"{"action":"keys","keys":["2"],"key":"act-1"}"#);
        assert_eq!(stopped.status, 409, "{stopped:?}");
        assert_eq!(commands(), json!([]), "nothing recorded");
        execution_starts(store);
        let body = r#"{"action":"keys","keys":["2","enter"],"key":"act-2"}"#;
        let pressed = to(body);
        assert_eq!(pressed.status, 202, "{pressed:?}");
        assert_eq!(pressed.body["keys"], json!(["digit2", "enter"]));
        assert_eq!(pressed.body["principal"], "human");
        let ids = pressed.body["command_ids"].clone();
        assert_eq!(ids.as_array().map(Vec::len), Some(2));
        assert_eq!(
            to(body).body["command_ids"],
            ids,
            "a retried POST presses once"
        );
        let typed = to(r#"{"action":"text","text":"use main","key":"act-3"}"#);
        assert_eq!(typed.status, 202, "{typed:?}");
        assert_eq!(typed.body["text"], "use main");
        let listed = commands();
        let listed: Vec<(String, String)> = listed
            .as_array()
            .expect("a list")
            .iter()
            .map(|command| {
                (
                    command["action"].as_str().unwrap_or("?").to_string(),
                    command["text"].as_str().unwrap_or("?").to_string(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [("input", "use main"), ("key", "enter"), ("key", "digit2")]
                .map(|(a, b)| (a.to_string(), b.to_string()))
        );
        let unknown = post(
            Some("secret"),
            "",
            Some(owner.to_string()),
            "/api/approvals/session_never_seen/act",
            SCRIPT,
            r#"{"action":"keys","keys":["y"],"key":"act-4"}"#,
        );
        assert_eq!(unknown.status, 404, "{unknown:?}");
        for (bad, why) in [
            (
                r#"{"action":"keys","keys":["f1"],"key":"k"}"#,
                "a key outside the set",
            ),
            (r#"{"action":"approve","key":"k"}"#, "an unknown action"),
            (
                r#"{"action":"allow","key":"k"}"#,
                "an answer without its approval_id",
            ),
            (r#"{"keys":["y"],"key":"k"}"#, "no action"),
            (r#"{"action":"keys","keys":["y"]}"#, "no key"),
        ] {
            assert_eq!(to(bad).status, 400, "{why}");
        }
    });
}

/// The named-key path takes the digits of a numbered prompt (issue #91).
#[test]
fn a_persons_digit_key_reaches_the_test_database() {
    in_test_schema(|owner, store| {
        execution_starts(store);
        let answer = post(
            Some("secret"),
            "",
            Some(owner.to_string()),
            KEY,
            SCRIPT,
            r#"{"name":"3","key":"digit-1"}"#,
        );
        assert_eq!(answer.status, 202, "{answer:?}");
        assert_eq!(answer.body["key"], "digit3");
        let listed = store
            .commands_json("session_supervisor", 50, 120_000)
            .expect("commands");
        assert_eq!(listed[0]["text"], "digit3");
    });
}
