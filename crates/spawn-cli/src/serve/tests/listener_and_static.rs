/// A server running `serve`'s own loop ([`serve_requests`]) with at most
/// `limit` requests at once, over a web directory holding a 64 MiB
/// `big.bin`. Returns the port and the directory.
fn serving(tag: &str, limit: usize) -> (u16, std::path::PathBuf) {
    let web = std::env::temp_dir().join(format!("spawn-serve-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&web).expect("web");
    std::fs::write(web.join("big.bin"), vec![0u8; 64 << 20]).expect("big file");
    let server = BoundServer::bind("127.0.0.1:0").expect("listen");
    let port = server.address().port();
    let shared = Arc::new(static_shared(&web, &server));
    let (slots, streams) = (Slots::new(limit), Slots::new(stream::SSE_SLOTS));
    std::thread::spawn(move || serve_requests(&server, &shared, &slots, &streams));
    (port, web)
}

/// A listener that stops (one failed accept ends tiny_http's accept
/// thread) is listened on again, each stop said; when it cannot be,
/// every try, serve gives up with an error instead of `Ok(0)`.
#[test]
fn a_stopped_listener_is_listened_on_again_then_given_up_with_an_error() {
    let mut served = Vec::new();
    let mut listens = 0;
    let outcome = keep_listening(
        1u32,
        "127.0.0.1:9",
        |listener: &u32| {
            served.push(*listener);
            super::Stopped::Failed(std::io::Error::other("accept failed"))
        },
        |_address: &str| {
            listens += 1;
            if listens == 1 {
                Ok(Some(2u32))
            } else {
                Err("address in use".to_string())
            }
        },
        |_stops| false,
    );
    assert_eq!(
        served,
        vec![1, 2],
        "the first listener, then the one listened on again"
    );
    assert_eq!(listens, 1 + 5, "one listen that worked, then five tries");
    let error = outcome.expect_err("serve gives up with an error, never Ok(0)");
    assert!(
        error.contains("cannot listen again on 127.0.0.1:9")
            && error.contains("(5 tries)")
            && error.contains("address in use"),
        "{error}"
    );
}

/// A drain asked while serve pauses to listen again ends the pause and
/// serve at once (0), and no listener is opened after it: five tries of
/// up to 5 s each would hold the stop past `TimeoutStopSec=20`. A drain
/// asked as the listener would open (`listen` gives none) exits 0 too.
#[test]
fn a_drain_asked_while_pausing_to_listen_again_exits_at_once_and_opens_nothing() {
    let drain = Arc::new(super::drain::Drain::new());
    let asking = Arc::clone(&drain);
    let asker = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        asking.begin(None);
    });
    let mut listens = 0;
    let began = std::time::Instant::now();
    let outcome = keep_listening(
        1u32,
        "127.0.0.1:9",
        |_listener: &u32| super::Stopped::Failed(std::io::Error::other("accept failed")),
        |_address: &str| {
            listens += 1;
            Ok(Some(2u32))
        },
        |stops| drain.wait_asked(listen_again_pause(stops.max(6))),
    );
    asker.join().expect("no panic");
    assert_eq!(outcome, Ok(0));
    assert_eq!(listens, 0, "nothing listened on after the drain");
    assert!(
        began.elapsed() < std::time::Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    let outcome = keep_listening(
        1u32,
        "127.0.0.1:9",
        |_listener: &u32| super::Stopped::Failed(std::io::Error::other("accept failed")),
        |_address: &str| Ok(None),
        |_stops| false,
    );
    assert_eq!(outcome, Ok(0), "the drain asked as the listener would open");
}

#[test]
fn the_pause_before_listening_again_doubles_from_200_ms_to_at_most_5_s() {
    let millis = |stops| listen_again_pause(stops).as_millis();
    assert_eq!(
        [
            millis(1),
            millis(2),
            millis(3),
            millis(5),
            millis(6),
            millis(40)
        ],
        [200, 400, 800, 3200, 5000, 5000]
    );
}

/// The real listener: stopped, it is listened on again on the same
/// port, and a request there is answered.
#[test]
fn a_stopped_tiny_http_listener_answers_again_on_the_same_port() {
    let server = BoundServer::bind("127.0.0.1:0").expect("listen");
    let listen = super::transport::Listen::Bound(server.address().to_string());
    answers_again_on_the_same_port("again", server, listen);
}

/// The same on the socket systemd passed (`spawn-serve.socket`): it is
/// listened on again through a duplicate of it, never a bind (the port
/// stays systemd's, and a bind finds it in use), and a request is
/// answered.
#[test]
fn a_stopped_listener_on_the_socket_systemd_passed_answers_again_without_a_bind() {
    let systemd = std::net::TcpListener::bind("127.0.0.1:0").expect("systemd's socket");
    let address = systemd.local_addr().expect("its address").to_string();
    let listen = super::transport::Listen::choose(Some(systemd), &address)
        .expect("a socket on the told address is served");
    assert!(
        BoundServer::bind(&address).is_err(),
        "the port is the socket's: a bind finds it in use"
    );
    let server = listen.listen().expect("a door on the socket");
    answers_again_on_the_same_port("again-inherited", server, listen);
}

/// A socket systemd passed on another address than the one serve was
/// told is refused (serve exits 78), so the token rule is never judged
/// on an address serve does not listen on; with no socket, the told
/// address is bound as before.
#[test]
fn a_socket_systemd_passed_on_another_address_is_refused() {
    let systemd = std::net::TcpListener::bind("127.0.0.1:0").expect("systemd's socket");
    let local = systemd.local_addr().expect("its address");
    let told = format!("127.0.0.1:{}", local.port().wrapping_add(1).max(1));
    match super::transport::Listen::choose(Some(systemd), &told) {
        Err(super::transport::Refused::Elsewhere(at)) => assert_eq!(at, local),
        other => panic!("refused as elsewhere: {:?}", other.map(|_| ())),
    }
    let said = super::refused_socket(&super::transport::Refused::Elsewhere(local), &told);
    assert!(
        said.contains(&local.to_string()) && said.contains("SPAWN_SERVE_ADDRESS"),
        "{said}"
    );
    assert!(matches!(
        super::transport::Listen::choose(None, &told),
        Ok(super::transport::Listen::Bound(address)) if address == told
    ));
}

/// SIGTERM's drain on the socket systemd passed: the door stops taking
/// clients and its `recv` ends; a client that connects before the next
/// serve waits in the socket's queue, never refused, and the next door
/// on the same socket answers it (a restart under `spawn-serve.socket`).
#[test]
fn a_drained_door_leaves_new_clients_queued_for_the_next_serve() {
    use std::io::{Read, Write};
    let systemd = std::net::TcpListener::bind("127.0.0.1:0").expect("systemd's socket");
    let port = systemd.local_addr().expect("its address").port();
    let listen = super::transport::Listen::choose(Some(systemd), &format!("127.0.0.1:{port}"))
        .expect("a socket on the told address is served");
    let first = listen.listen().expect("the first serve's door");
    first.drainer().drain(std::time::Duration::from_secs(2));
    assert!(
        first.recv().is_err(),
        "a drained door takes no more requests"
    );
    drop(first);
    let mut client =
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("queued, not refused");
    write!(
        client,
        "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .expect("send");
    let web = std::env::temp_dir().join(format!("spawn-serve-drain-{}", std::process::id()));
    std::fs::create_dir_all(&web).expect("web");
    std::fs::write(web.join("index.html"), "<!doctype html>\n").expect("index");
    let second = listen
        .listen()
        .expect("the next serve's door, on the same socket");
    let shared = Arc::new(static_shared(&web, &second));
    let (slots, streams) = (Slots::new(4), Slots::new(stream::SSE_SLOTS));
    std::thread::spawn(move || serve_requests(&second, &shared, &slots, &streams));
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("timeout");
    let mut answer = String::new();
    client.read_to_string(&mut answer).expect("the answer");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    std::fs::remove_dir_all(&web).ok();
}

/// What a request's handler reads for a server of the built UI in `web`,
/// with no token and no store.
fn static_shared(web: &std::path::Path, server: &BoundServer) -> Shared {
    let mut shared = test_shared(server);
    shared.web = web.to_path_buf();
    shared
}

/// `server` stops once (as a failed accept ends tiny_http's accept
/// thread), is listened on again through `listen` on the same port, and
/// a request there is answered.
fn answers_again_on_the_same_port(
    tag: &str,
    server: BoundServer,
    listen: super::transport::Listen,
) {
    use std::io::{Read, Write};
    let web = std::env::temp_dir().join(format!("spawn-serve-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&web).expect("web");
    std::fs::write(web.join("index.html"), "<!doctype html>\n").expect("index");
    let port = server.address().port();
    let settings = static_shared(&web, &server);
    let address = format!("127.0.0.1:{port}");
    let slots = Slots::new(4);
    let streams = Slots::new(stream::SSE_SLOTS);
    let mut first = true;
    // Asked only once the new listener is bound: a request the stopped
    // one took before it was dropped is answered 500 by tiny_http.
    let (bound, listening) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        keep_listening(
            super::Listening::over(server, &settings),
            &address,
            |listening: &super::Listening| {
                if std::mem::take(&mut first) {
                    return super::Stopped::Failed(std::io::Error::other(
                        "test: the accept thread stopped",
                    ));
                }
                super::Stopped::Failed(serve_requests(
                    &listening.server,
                    &listening.shared,
                    &slots,
                    &streams,
                ))
            },
            |_address| {
                let server = listen.listen()?;
                bound.send(()).ok();
                Ok(Some(super::Listening::over(server, &settings)))
            },
            |_stops| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                false
            },
        )
    });
    listening
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the stopped listener is listened on again within 10 s");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let answer = loop {
        let attempt =
            std::net::TcpStream::connect(("127.0.0.1", port)).and_then(|mut stream| {
                write!(
                    stream,
                    "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                )?;
                let mut answer = String::new();
                stream.read_to_string(&mut answer)?;
                Ok(answer)
            });
        match attempt {
            Ok(answer) if !answer.is_empty() => break answer,
            _ if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => panic!("no answer on port {port} after the listener stopped: {other:?}"),
        }
    };
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    std::fs::remove_dir_all(&web).ok();
}

/// A client that asks for `big.bin` and never reads the answer.
fn stalled_client(port: u16) -> std::net::TcpStream {
    use std::io::Write;
    let mut stalled = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    write!(
        stalled,
        "GET /big.bin HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
    )
    .expect("send");
    std::thread::sleep(std::time::Duration::from_millis(500));
    stalled
}

/// The status of a request answered without the store (a malformed
/// session id is 400), or `None` when no answer came within 3 s.
fn quick_status(port: u16) -> Option<u16> {
    use std::io::{Read, Write};
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .expect("timeout");
    write!(
        client,
        "GET /api/session/not%20a%20session HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         Connection: close\r\n\r\n"
    )
    .expect("send");
    let mut answer = [0u8; 12];
    let read = client.read(&mut answer).ok()?;
    std::str::from_utf8(&answer[..read])
        .ok()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Audit M2: a client that asks for a large file and never reads it
/// holds one request's thread, not the server.
#[test]
fn a_client_that_stops_reading_does_not_stall_the_others() {
    let (port, web) = serving("stall", 2);
    let stalled = stalled_client(port);
    let status = quick_status(port);
    let _ = std::fs::remove_dir_all(&web);
    drop(stalled);
    assert_eq!(
        status,
        Some(400),
        "a second client is answered while the first does not read"
    );
}

/// With every slot held, the next request is told 503 at once, not
/// left waiting.
#[test]
fn a_request_past_the_limit_is_answered_busy() {
    let (port, web) = serving("busy", 1);
    let stalled = stalled_client(port);
    let status = quick_status(port);
    drop(stalled);
    // The slot comes back once the stalled request ends.
    let mut freed = None;
    for _ in 0..50 {
        freed = quick_status(port);
        if freed == Some(400) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = std::fs::remove_dir_all(&web);
    assert_eq!(status, Some(503));
    assert_eq!(freed, Some(400), "a freed slot serves again");
}

/// The whole answer to one GET of `path` with `headers` (CRLF-ended).
fn raw_get(port: u16, path: &str, headers: &str) -> String {
    send_raw_http_text(
        port,
        &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}Connection: close\r\n\r\n"),
        None,
    )
}

/// The value of header `name` in a raw answer.
fn raw_header<'a>(answer: &'a str, name: &str) -> Option<&'a str> {
    answer.split("\r\n\r\n").next()?.lines().find_map(|line| {
        let (field, value) = line.split_once(':')?;
        field.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// A file carries its tag; asked again with it, it is not sent again.
/// The build's assets are kept by the browser for good.
#[test]
fn a_file_is_tagged_and_an_unchanged_one_is_not_sent_again() {
    let (port, web) = serving("etag", 4);
    std::fs::write(web.join("index.html"), "<html>spawn</html>").expect("page");
    std::fs::create_dir_all(web.join("assets")).expect("assets");
    std::fs::write(web.join("assets/app-1a2b.js"), "1").expect("asset");
    let first = raw_get(port, "/index.html", "");
    let tag = raw_header(&first, "ETag").expect("a tag").to_string();
    let page_cache = raw_header(&first, "Cache-Control").map(str::to_string);
    let again = raw_get(port, "/index.html", &format!("If-None-Match: {tag}\r\n"));
    let other = raw_get(port, "/index.html", "If-None-Match: W/\"0\"\r\n");
    let asset = raw_get(port, "/assets/app-1a2b.js", "");
    let _ = std::fs::remove_dir_all(&web);
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");
    assert!(first.ends_with("<html>spawn</html>"));
    assert!(tag.starts_with("W/\""), "{tag}");
    assert_eq!(page_cache.as_deref(), Some("no-cache"));
    assert!(again.starts_with("HTTP/1.1 304"), "{again}");
    assert_eq!(raw_header(&again, "ETag"), Some(tag.as_str()));
    assert!(again.ends_with("\r\n\r\n"), "no body: {again}");
    assert!(other.starts_with("HTTP/1.1 200"), "another tag: {other}");
    assert_eq!(
        raw_header(&asset, "Cache-Control"),
        Some("public, max-age=31536000, immutable")
    );
}

/// The page, its files (sent or not sent again), the PWA shell and a JSON
/// answer all carry `Referrer-Policy: no-referrer`: the address a pairing
/// link opens holds a credential, and no `Referer` may carry it on.
#[test]
fn the_page_its_files_and_json_answers_send_no_referrer() {
    let (port, web) = serving("referrer", 4);
    std::fs::write(web.join("index.html"), "<html>spawn</html>").expect("page");
    std::fs::create_dir_all(web.join("assets")).expect("assets");
    std::fs::write(web.join("assets/app-1a2b.js"), "1").expect("asset");
    let page = raw_get(port, "/", "");
    let tag = raw_header(&page, "ETag").expect("a tag").to_string();
    let unchanged = raw_get(port, "/", &format!("If-None-Match: {tag}\r\n"));
    let asset = raw_get(port, "/assets/app-1a2b.js", "");
    let worker = raw_get(port, "/sw.js", "");
    let worker_tag = raw_header(&worker, "ETag").expect("a tag").to_string();
    let worker_unchanged = raw_get(port, "/sw.js", &format!("If-None-Match: {worker_tag}\r\n"));
    let session = raw_get(port, "/api/auth/session", "");
    let refused = raw_get(port, "/api/auth/session", "Authorization: Bearer nope\r\n");
    let _ = std::fs::remove_dir_all(&web);
    for (answer, status) in [
        (&page, "200"),
        (&unchanged, "304"),
        (&asset, "200"),
        (&worker, "200"),
        (&worker_unchanged, "304"),
        (&session, "200"),
        (&refused, "401"),
    ] {
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status}")),
            "{status}: {answer}"
        );
        assert_eq!(
            raw_header(answer, "Referrer-Policy"),
            Some("no-referrer"),
            "{answer}"
        );
    }
}

/// The PWA shell (issue #91 P1b) is the binary's own (serve/pwa.rs):
/// the manifest as `application/manifest+json`, the service worker as
/// JavaScript, the icon as SVG, each `no-cache` with a tag that gets
/// 304, served with no file of the built directory and before one of
/// the same name. Nothing else is answered by it, nor by the page
/// (there is no index.html fallback: a missing file is a 404).
#[test]
fn the_pwa_shell_is_served_with_its_types_and_never_as_the_page() {
    let (port, web) = serving("pwa", 4);
    std::fs::write(web.join("index.html"), "<html>spawn</html>").expect("page");
    std::fs::write(web.join("sw.js"), "a stale worker").expect("a built worker");
    let manifest = raw_get(port, "/manifest.webmanifest", "");
    let worker = raw_get(port, "/sw.js", "");
    let icon = raw_get(port, "/icon.svg", "");
    let missing = raw_get(port, "/missing.webmanifest", "");
    let nested = raw_get(port, "/assets/sw.js", "");
    let queried = raw_get(port, "/sw.js?v=2", "");
    let tag = raw_header(&worker, "ETag").expect("a tag").to_string();
    let again = raw_get(port, "/sw.js", &format!("If-None-Match: {tag}\r\n"));
    let _ = std::fs::remove_dir_all(&web);
    for (answer, kind, body) in [
        (
            &manifest,
            "application/manifest+json",
            "\"start_url\": \"/\"",
        ),
        (
            &worker,
            "application/javascript; charset=utf-8",
            "addEventListener(\"fetch\"",
        ),
        (&icon, "image/svg+xml", "<svg"),
    ] {
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert_eq!(raw_header(answer, "Content-Type"), Some(kind));
        assert_eq!(raw_header(answer, "Cache-Control"), Some("no-cache"));
        assert!(answer.contains(body), "{answer}");
        assert!(
            !answer.contains("<html>spawn</html>"),
            "not the page: {answer}"
        );
    }
    assert!(
        !worker.contains("a stale worker"),
        "the embedded worker wins"
    );
    assert!(queried.contains("addEventListener(\"fetch\""), "{queried}");
    assert!(again.starts_with("HTTP/1.1 304"), "{again}");
    assert_eq!(raw_header(&again, "Cache-Control"), Some("no-cache"));
    for answer in [&missing, &nested] {
        assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
        assert!(
            !answer.contains("<html>spawn</html>"),
            "not the page: {answer}"
        );
    }
}

/// The embedded shell: exactly three paths, the worker never caching
/// the API, the manifest naming the icon served beside it.
#[test]
fn the_embedded_pwa_shell_is_three_files_that_agree() {
    let paths: Vec<&str> = super::pwa::ASSETS.iter().map(|asset| asset.path).collect();
    assert_eq!(paths, ["/sw.js", "/manifest.webmanifest", "/icon.svg"]);
    assert!(super::pwa::asset("/sw.js").is_some());
    assert!(super::pwa::asset("/sw.js/").is_none());
    assert!(super::pwa::asset("/assets/sw.js").is_none());
    let worker = super::pwa::asset("/sw.js").expect("worker").body;
    assert!(worker.contains("url.pathname.startsWith(\"/api/\")"));
    assert!(worker.contains("request.headers.has(\"Authorization\")"));
    let manifest: serde_json::Value = serde_json::from_str(
        super::pwa::asset("/manifest.webmanifest")
            .expect("manifest")
            .body,
    )
    .expect("the manifest is JSON");
    for icon in manifest["icons"].as_array().expect("icons") {
        let src = icon["src"].as_str().expect("src");
        assert!(super::pwa::asset(src).is_some(), "{src} is served");
    }
}

/// Each built file's type: a manifest and icons among them.
#[test]
fn built_files_are_typed_by_their_names() {
    assert_eq!(
        content_type("manifest.webmanifest"),
        "application/manifest+json"
    );
    assert_eq!(
        content_type("assets/index-1a2b.js"),
        "text/javascript; charset=utf-8"
    );
    assert_eq!(content_type("icon.svg"), "image/svg+xml");
    assert_eq!(content_type("icon-192.png"), "image/png");
    assert_eq!(content_type("favicon.ico"), "image/x-icon");
    assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
    assert_eq!(content_type("unkernel.wasm"), "application/wasm");
    assert_eq!(content_type("unknown"), "application/octet-stream");
}

/// `/api/features` is a route of its own, behind the same read guard: a
/// tokenless request naming this server reaches its read (there is no
/// SPAWN_DATABASE_URL in the test, so 500 says so) rather than a 404. A
/// mistyped path is still 404.
#[test]
fn the_feature_map_route_reaches_its_read() {
    let named = "Host: 127.0.0.1:PORT\r\n";
    let answer = exchange(
        None,
        "",
        None,
        &format!("GET /api/features HTTP/1.1\r\n{named}Connection: close\r\n\r\n"),
    );
    assert_eq!(answer.status, 500, "{answer:?}");
    assert_eq!(answer.body["error"], "SPAWN_DATABASE_URL is not set");
    assert_eq!(tokenless_status("/api/feature", named), 404);
    assert_eq!(tokenless_status("/api/features/", named), 404);
    // The coverage page's project list is a read of its own too.
    assert_eq!(
        tokenless_status("/api/features/coverage/projects", named),
        500
    );
}

#[test]
fn the_feature_coverage_and_scan_routes_enforce_methods_and_guards() {
    let named = "Host: 127.0.0.1:PORT\r\n";
    // GET on POST-only endpoints answers 405.
    assert_eq!(tokenless_status("/api/features/scan", named), 405);
    assert_eq!(tokenless_status("/api/features/associate", named), 405);
    // POST on GET-only coverage endpoint answers 405.
    let post_cov = exchange(
        None,
        "",
        None,
        &format!(
            "POST /api/features/coverage HTTP/1.1\r\n{named}Content-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    );
    assert_eq!(post_cov.status, 405, "{post_cov:?}");
    // POST /api/features/scan without Origin and without token answers 403.
    let scan_no_origin = exchange(
        None,
        "",
        None,
        &format!(
            "POST /api/features/scan HTTP/1.1\r\n{named}Content-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    );
    assert_eq!(scan_no_origin.status, 403, "{scan_no_origin:?}");
    // POST /api/features/associate with invalid JSON body under token answers 400.
    let bad_assoc = exchange(
        Some("secret-token"),
        "",
        None,
        &format!(
            "POST /api/features/associate HTTP/1.1\r\n{named}Authorization: Bearer secret-token\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    );
    assert_eq!(bad_assoc.status, 400, "{bad_assoc:?}");
}

/// A deployed controller tree is read-only: an association is refused
/// with a structured 409 naming why, before anything is attempted, and
/// the registry is left exactly as it was.
#[cfg(unix)]
#[test]
fn a_feature_association_against_a_read_only_registry_is_refused_with_409() {
    use std::os::unix::fs::PermissionsExt;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = std::env::temp_dir().join(format!(
        "spawn-serve-assoc-read-only-{}-{nanos}",
        std::process::id()
    ));
    let dir = root.join("docs/feature-map");
    std::fs::create_dir_all(root.join("src")).expect("src");
    std::fs::create_dir_all(&dir).expect("registry dir");
    std::fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n").expect("lib.rs");
    std::fs::write(root.join("src/wild.rs"), "pub fn wild() {}\n").expect("wild.rs");
    let registry = dir.join("registry.json");
    let boundary = spawn_core::feature_coverage::BoundaryPolicy::default_spawn_boundary();
    let registry_json = json!({
        "schema_version": spawn_core::feature_coverage::SCHEMA_VERSION,
        "initiative_id": "t559u",
        "boundary": boundary,
        "features": [{
            "id": "domain-core",
            "title": "Core",
            "kind": "domain",
            "summary": "Core files",
            "files": ["src/lib.rs"],
        }],
    });
    let text = serde_json::to_string_pretty(&registry_json).expect("json");
    std::fs::write(&registry, &text).expect("registry");
    crate::feature_inventory::load_registry(&registry).expect("fixture registry parses");

    let body = br#"{"path": "src/wild.rs", "features": ["domain-core"]}"#;
    std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o444))
        .expect("chmod file");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("chmod dir");
    let refused = feature_associate_at(&root, &registry, body);
    let unchanged = std::fs::read_to_string(&registry).expect("read back");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("restore");
    std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o644))
        .expect("restore file");
    // A malformed body is still a 400, read-only or not.
    let bad = feature_associate_at(&root, &registry, b"{}");
    // Writable again: the same association saves.
    let saved = feature_associate_at(&root, &registry, body);
    let _ = std::fs::remove_dir_all(&root);

    assert!(
        matches!(bad, Err(FeatureAssociateRefusal::Plain((400, _)))),
        "{bad:?}"
    );
    let (status, payload) = saved.expect("a writable registry saves");
    assert_eq!(status, 200);
    assert_eq!(payload["registry_writable"], json!(true));
    assert_eq!(payload["report"]["counts"]["unassociated_wild"], json!(1));
    if refused.is_ok() {
        // Root ignores permission bits: nothing read-only to observe.
        eprintln!("skipping: permission bits are not enforced for this user");
        return;
    }
    let Err(FeatureAssociateRefusal::Structured((status, refusal))) = refused else {
        panic!("expected a structured refusal, got {refused:?}");
    };
    assert_eq!(status, 409);
    assert_eq!(refusal["code"], "registry_read_only");
    assert_eq!(refusal["registry_writable"], json!(false));
    let error = refusal["error"].as_str().expect("error");
    assert!(error.contains("read-only"), "{error}");
    assert!(!error.contains("os error"), "no raw OS error: {error}");
    assert!(
        refusal["read_only_reason"]
            .as_str()
            .is_some_and(|r| !r.is_empty())
    );
    assert_eq!(unchanged, text, "the registry is untouched");
}

/// An API answer that failed carries no tag, so it is never "not
/// modified": a malformed id answers 400 whatever the request names.
#[test]
fn an_api_error_is_never_answered_not_modified() {
    let (port, web) = serving("etag-error", 4);
    let answer = raw_get(
        port,
        "/api/session/not%20a%20session",
        "If-None-Match: *\r\n",
    );
    let _ = std::fs::remove_dir_all(&web);
    assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    assert_eq!(raw_header(&answer, "ETag"), None);
    assert_eq!(raw_header(&answer, "Cache-Control"), Some("no-cache"));
}

#[test]
fn a_rebound_or_cross_origin_api_read_is_refused_before_it_reaches_the_store() {
    // A malformed session id answers 400 without a store: the request
    // passed the guard.
    let path = "/api/session/not%20a%20session";
    assert_eq!(tokenless_status(path, "Host: 127.0.0.1:PORT\r\n"), 400);
    assert_eq!(
        tokenless_status(
            path,
            "Host: localhost:PORT\r\nOrigin: http://localhost:PORT\r\n"
        ),
        400
    );
    assert_eq!(
        tokenless_status(path, "Host: attacker.example:PORT\r\n"),
        403
    );
    assert_eq!(
        tokenless_status(path, "Host: 127.0.0.1\r\n"),
        403,
        "port missing"
    );
    assert_eq!(tokenless_status(path, ""), 403, "no Host");
    assert_eq!(
        tokenless_status(
            path,
            "Host: 127.0.0.1:PORT\r\nOrigin: http://attacker.example\r\n"
        ),
        403
    );
}

#[test]
fn the_log_reads_after_a_position_or_from_a_time_with_a_capped_page() {
    assert_eq!(log_window(""), Ok((LogStart::After(0), DEFAULT_LIMIT)));
    assert_eq!(
        log_window("after=42&limit=10"),
        Ok((LogStart::After(42), 10))
    );
    assert_eq!(
        log_window("since_ms=1700000000000"),
        Ok((LogStart::Since(1_700_000_000_000), DEFAULT_LIMIT))
    );
    assert_eq!(
        log_window("limit=999999999999"),
        Ok((LogStart::After(0), MAX_LIMIT))
    );
    for bad in ["after=-1", "after=x", "limit=ten", "since_ms=1&after=2"] {
        let error = log_window(bad).expect_err(bad);
        assert!(error.starts_with(BAD_REQUEST), "{bad}: {error}");
    }
}

#[test]
fn secrets_match_only_when_equal() {
    assert!(super::auth_token::constant_time_eq(b"abc", b"abc"));
    assert!(!super::auth_token::constant_time_eq(b"abd", b"abc"));
    assert!(!super::auth_token::constant_time_eq(b"ab", b"abc"));
    assert!(!super::auth_token::constant_time_eq(b"", b"abc"));
}

#[test]
fn the_summary_names_the_open_task() {
    let mission = json!({
        "id": 4, "halted": null, "baseline": "abc",
        "objectives": [{"status": "open"}, {"status": "met"}, {"status": "solved"}],
        "tasks": [
            {"id": 13, "state": "revise", "objective": 3, "revisions": 1,
             "session_id": "session_resident_rsi", "gates": [{"verdict": "rejected"}]},
            task(12, 2, "landed", 30, None),
        ],
    });
    let summary = rsi_summary(&mission);
    assert_eq!(summary["mission"], 4);
    assert_eq!(summary["open_task"]["id"], 13);
    assert_eq!(summary["open_task"]["session_id"], "session_resident_rsi");
    assert_eq!(summary["open_task"]["last_verdict"], "rejected");
    assert_eq!(
        summary["objectives"],
        json!({"open": 1, "solved": 1, "met": 1, "owner_judged": 0})
    );
}

#[test]
fn accepted_work_waiting_for_the_gate_is_the_open_task() {
    let mission = |gate: serde_json::Value, state: &str| {
        json!({
            "id": 4, "halted": null, "gate": gate, "objectives": [],
            "tasks": [task(14, 3, state, 50, None), task(12, 2, "landed", 30, None)],
        })
    };
    for state in ["accepted", "landing"] {
        let summary = rsi_summary(&mission(json!("/srv/rsi/scenarios"), state));
        assert_eq!(summary["open_task"]["id"], 14, "{state}");
        assert_eq!(summary["open_task"]["state"], state);
    }
    // Without a gate, acceptance is the end.
    let summary = rsi_summary(&mission(serde_json::Value::Null, "accepted"));
    assert!(summary["open_task"].is_null());
    let summary = rsi_summary(&mission(json!("/srv/rsi/scenarios"), "cancelled"));
    assert!(summary["open_task"].is_null());
}

/// `?mission=<id>` reads that open objective mission's `--features`
/// registry (relative beside its backlog) and the project root it
/// belongs to; no such mission is a structured 404, a mission without
/// a registry a structured 400.
#[test]
fn mission_feature_paths_find_any_projects_registry() {
    let missions = json!([
        {"id": 4, "objectives": {"backlog": "/srv/spawn/rsi/backlog",
                                 "features": "/srv/spawn/docs/feature-map/registry.json"}},
        {"id": 9, "objectives": {"backlog": "/srv/acme/backlog",
                                 "features": "../docs/feature-map/registry.json"}},
        {"id": 11, "objectives": {"backlog": "/srv/flake/backlog"}},
    ]);
    let (root, registry) = mission_feature_paths(&missions, 4).expect("spawn");
    assert_eq!(root, PathBuf::from("/srv/spawn"));
    assert_eq!(
        registry,
        PathBuf::from("/srv/spawn/docs/feature-map/registry.json")
    );
    let (root, registry) = mission_feature_paths(&missions, 9).expect("acme");
    // The registry is the path as configured; the root is where it is.
    assert_eq!(
        registry,
        PathBuf::from("/srv/acme/backlog/../docs/feature-map/registry.json")
    );
    assert_eq!(root, PathBuf::from("/srv/acme"));

    let (status, body) = mission_feature_paths(&missions, 11).expect_err("no registry");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "no_features_registry");
    assert_eq!(body["mission"], 11);
    assert!(
        body["error"].as_str().unwrap().starts_with(BAD_REQUEST),
        "{body}"
    );

    let (status, body) = mission_feature_paths(&missions, 12).expect_err("no mission");
    assert_eq!(status, 404);
    assert_eq!(body["code"], "mission_not_found");

    // Without `?mission` the server's own root stays the default.
    let (root, registry) = feature_paths("").expect("default");
    assert_eq!(root, crate::feature_inventory::default_root());
    assert_eq!(
        registry,
        crate::feature_inventory::default_registry_path(&root)
    );
    let (status, body) = feature_paths("mission=abc").expect_err("bad id");
    assert_eq!(status, 400);
    assert_eq!(body["code"], "bad_mission");
}

/// A bare `?mission` or an empty `?mission=` is a bad mission (400),
/// never the default project; a query without it is the default.
#[test]
fn a_bare_or_empty_mission_is_a_bad_mission() {
    assert_eq!(mission_query(""), None);
    assert_eq!(mission_query("limit=3&missions=4"), None);
    assert_eq!(mission_query("mission"), Some(""));
    assert_eq!(mission_query("token=x&mission="), Some(""));
    assert_eq!(mission_query("mission=4&limit=3"), Some("4"));
    for query in ["mission", "mission=", "token=x&mission"] {
        let (status, body) = feature_paths(query).expect_err(query);
        assert_eq!(status, 400, "{query}");
        assert_eq!(body["code"], "bad_mission", "{query}");
    }
}

/// A mission's `--features` file must be a coverage registry: a legacy
/// identity-only feature map or a missing file is a structured 400.
#[test]
fn a_legacy_feature_map_is_not_a_coverage_registry() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "spawn-serve-coverage-registry-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("dir");
    let legacy = dir.join("legacy.json");
    std::fs::write(
        &legacy,
        r#"{"features": [{"id": "a", "title": "A", "objectives": [1]}]}"#,
    )
    .expect("legacy");
    let registry = dir.join("registry.json");
    std::fs::write(
        &registry,
        r#"{"schema_version": 1, "initiative_id": "x", "features": [],
            "boundary": {"project_name": "Acme", "description": "d",
                         "included_categories": [], "exclusions": []}}"#,
    )
    .expect("registry");
    assert!(coverage_registry_checked(&registry, 9).is_ok());
    for refused in [legacy, dir.join("missing.json")] {
        let (status, body) = coverage_registry_checked(&refused, 9).expect_err("refused");
        assert_eq!(status, 400);
        assert_eq!(body["code"], "not_a_coverage_registry");
        assert_eq!(body["mission"], 9);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A relative registry that walks out of the backlog's repository
/// (`../../../acme/meta/features.json` from Spawn's backlog) keeps its
/// configured path (opened and saved as the OS resolves it), and its
/// root is Acme's directory, not a path through Spawn.
#[test]
fn a_relative_registry_is_normalized_out_of_the_backlog() {
    let missions = json!([
        {"id": 9, "objectives": {"backlog": "/srv/spawn/rsi/backlog",
                                 "features": "../../../acme/meta/features.json"}},
    ]);
    let (root, registry) = mission_feature_paths(&missions, 9).expect("acme");
    assert_eq!(
        registry,
        PathBuf::from("/srv/spawn/rsi/backlog/../../../acme/meta/features.json")
    );
    assert_eq!(root, PathBuf::from("/srv/acme/meta"));
}

/// The coverage page's projects are every open objective mission with a
/// coverage registry, however many missions there are: one past
/// `/api/features`' 50-mission cap is listed; a mission without a
/// registry, with a legacy map, or with a missing file is not.
#[test]
fn coverage_projects_list_every_eligible_mission_past_the_feature_map_cap() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "spawn-serve-coverage-projects-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("backlog")).expect("backlog");
    let registry = r#"{"schema_version": 1, "initiative_id": "x", "features": [],
        "boundary": {"project_name": "P", "description": "d",
                     "included_categories": [], "exclusions": []}}"#;
    std::fs::write(dir.join("backlog/registry.json"), registry).expect("registry");
    std::fs::write(
        dir.join("backlog/legacy.json"),
        r#"{"features": [{"id": "a", "title": "A", "objectives": [1]}]}"#,
    )
    .expect("legacy");
    let backlog = dir.join("backlog").display().to_string();
    let missions: Vec<serde_json::Value> = (1..=60)
        .map(|id| {
            let features = match id {
                3 | 57 => json!("registry.json"),
                58 => json!("legacy.json"),
                59 => json!("missing.json"),
                _ => serde_json::Value::Null,
            };
            json!({"id": id, "text": format!("Mission {id}"),
                   "objectives": {"backlog": backlog, "features": features}})
        })
        .collect();
    let answer = coverage_projects(&serde_json::Value::Array(missions));
    let projects = answer["projects"].as_array().expect("projects");
    let ids: Vec<i64> = projects
        .iter()
        .filter_map(|project| project["mission"].as_i64())
        .collect();
    assert_eq!(ids, [3, 57]);
    assert_eq!(projects[1]["text"], "Mission 57");
    assert_eq!(
        projects[1]["registry_path"],
        dir.join("backlog/registry.json").display().to_string()
    );
    assert!(
        coverage_projects(&json!([]))["projects"]
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `/api/nodes` says how each node is reached, never where.
#[test]
fn the_nodes_read_withholds_destinations_endpoints_and_notes() {
    let nodes = public_nodes(json!([
        {"name": "legacy", "ssh": "ckl@legacy", "note": "rack 4", "transport": "ssh",
         "endpoint": null, "via": [], "mode": "direct", "state": "live"},
        {"name": "edge", "ssh": null, "note": null, "transport": "udp",
         "endpoint": "udp://203.0.113.9:7001", "via": ["gw"], "mode": "hole_punch",
         "state": "lost"},
    ]));
    for node in nodes.as_array().expect("a list") {
        for key in ["ssh", "endpoint", "note"] {
            assert!(node.get(key).is_none(), "{key}: {node}");
        }
    }
    assert_eq!(
        json!([
            nodes[1]["transport"],
            nodes[1]["mode"],
            nodes[1]["via"],
            nodes[1]["state"]
        ]),
        json!(["udp", "hole_punch", ["gw"], "lost"])
    );
    assert_eq!(nodes[0]["transport"], "ssh");
}

/// Issue #87: a coord node's coordinator URL and public key stay out of
/// `/api/nodes`; its role, zone and node id stay in.
#[test]
fn the_nodes_read_withholds_a_coord_nodes_url_and_public_key() {
    let nodes = public_nodes(json!([
        {"name": "laptop", "ssh": null, "note": "home", "transport": "coord",
         "endpoint": "wss://coord.example/mesh", "via": [], "mode": "relay",
         "state": "live", "node_id": "ab".repeat(32),
         "pubkey": "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=",
         "role": "peer", "zone": "home"},
    ]));
    let node = &nodes[0];
    for key in ["ssh", "endpoint", "note", "pubkey"] {
        assert!(node.get(key).is_none(), "{key}: {node}");
    }
    assert_eq!(
        json!([
            node["transport"],
            node["mode"],
            node["via"],
            node["state"],
            node["role"],
            node["zone"]
        ]),
        json!(["coord", "relay", [], "live", "peer", "home"])
    );
    assert_eq!(node["node_id"], "ab".repeat(32));
}

/// A server running `serve`'s loop with `regular` request slots and
/// `streams` stream slots, `token` set. Returns its port.
fn serving_slots(token: Option<&'static str>, regular: usize, streams: usize) -> u16 {
    serving_on(token, Slots::new(regular), Slots::new(streams))
}

/// A server with the read guard of `token` on these slots: its port.
fn serving_on(token: Option<&'static str>, slots: Arc<Slots>, streams: Arc<Slots>) -> u16 {
    serving_past(token, slots, streams).0
}

/// As [`serving_on`], with tiny_http's own loopback address too: the
/// one a process that goes past the listener connects to.
fn serving_past(
    token: Option<&'static str>,
    slots: Arc<Slots>,
    streams: Arc<Slots>,
) -> (u16, std::net::SocketAddr) {
    let server = BoundServer::bind("127.0.0.1:0").expect("listen");
    let port = server.address().port();
    let past = server.past_the_door().expect("tiny_http's own address");
    let mut shared = test_shared(&server);
    shared.token = token.map(str::to_string);
    let shared = Arc::new(shared);
    std::thread::spawn(move || serve_requests(&server, &shared, &slots, &streams));
    (port, past)
}

/// One request sent to `to` as `head` (its request line and headers),
/// with no body: the connection, kept open, and the answer's status
/// and text as far as its head and `wanted` go.
fn sent_past(
    to: std::net::SocketAddr,
    head: &str,
    wanted: &str,
) -> (std::net::TcpStream, u16, String) {
    use std::io::{Read, Write};
    let mut client = std::net::TcpStream::connect(to).expect("connect");
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("timeout");
    client
        .write_all(format!("{head}\r\n\r\n").as_bytes())
        .expect("send");
    let mut answer = String::new();
    let mut buffer = [0u8; 1024];
    while !answer.contains(wanted) {
        let read = client.read(&mut buffer).expect("an answer");
        assert!(read > 0, "ended before {wanted:?}: {answer}");
        answer.push_str(&String::from_utf8_lossy(&buffer[..read]));
    }
    let status = answer
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (client, status, answer)
}

const NOT_THROUGH: &str = "forbidden: not through this server's listener";

/// Round 4: whose request it is comes before any admission. With no
/// worker and no stream slot to give, every request through the
/// listener is 503; one sent to tiny_http's own port is still 403,
/// never 503, a stream's as any other.
#[test]
fn a_request_past_the_listener_is_403_even_with_every_slot_taken() {
    let streams = Slots::new(0);
    let (port, past) = serving_past(Some("secret"), Slots::new(0), Arc::clone(&streams));
    let (status, body) = raw_status(port, "/api/overview", "");
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("too many requests"), "{body}");
    let (status, body) = raw_status(port, "/api/stream", "");
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("too many streams"), "{body}");
    for path in ["/api/overview", "/api/stream", "/"] {
        let head = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close");
        let (_kept, status, answer) = sent_past(past, &head, NOT_THROUGH);
        assert_eq!(status, 403, "{path}: {answer}");
        assert!(!answer.contains("busy"), "{path}: {answer}");
    }
    assert_eq!(streams.taken.load(std::sync::atomic::Ordering::Acquire), 0);
}

/// Round 4: a request past the listener takes no worker and no stream
/// slot, and does not hold the receive loop. Two such requests each
/// owe a body they never send (tiny_http reads a request's body out
/// when it is answered, so whoever answers waits for it): both are 403
/// at once, the one stream slot is never taken, and the one worker and
/// the one stream slot still serve the requests that come through the
/// listener.
#[test]
fn a_request_past_the_listener_takes_no_worker_and_no_stream_slot() {
    let streams = Slots::new(1);
    let (port, past) = serving_past(Some("secret"), Slots::new(1), Arc::clone(&streams));
    let owing = |path: &str| {
        let head = format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 65536");
        sent_past(past, &head, NOT_THROUGH)
    };
    let (regular, status, answer) = owing("/api/overview");
    assert_eq!(status, 403, "{answer}");
    let (stream, status, answer) = owing("/api/stream");
    assert_eq!(status, 403, "{answer}");
    // Both still owe their bodies, and hold nothing but their own
    // connections.
    assert_eq!(streams.taken.load(std::sync::atomic::Ordering::Acquire), 0);
    for _ in 0..3 {
        let (status, body) = raw_status(port, "/api/overview", "");
        assert_eq!(status, 401, "the one worker is free: {body}");
        let (status, body) = raw_status(port, "/api/stream", "");
        assert_eq!(status, 401, "the one stream slot is free: {body}");
    }
    drop((regular, stream));
}

/// A connection to `to` that sends a request owing a body of 64 KiB,
/// and never sends it.
fn owing_past(to: std::net::SocketAddr) -> std::net::TcpStream {
    use std::io::Write;
    let mut sender = std::net::TcpStream::connect(to).expect("connect");
    sender
        .write_all(b"POST /api/overview HTTP/1.1\r\nHost: x\r\nContent-Length: 65536\r\n\r\n")
        .expect("send");
    sender
}

/// Whether `sender` has been answered 403 by now (its read timeout).
fn refused_by_now(sender: &mut std::net::TcpStream) -> bool {
    use std::io::Read;
    let mut answer = [0u8; 256];
    match sender.read(&mut answer) {
        Ok(0) => panic!("closed without an answer"),
        Ok(read) => {
            let answer = String::from_utf8_lossy(&answer[..read]);
            assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
            true
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            false
        }
        Err(error) => panic!("no answer: {error}"),
    }
}

/// Round 6: requests past the listener take at most `REFUSERS`
/// threads, and handing one over never waits. Four times as many as
/// there are threads each owe a body they never send: each is handed
/// over at once, only `REFUSERS` of them are answered (a thread that
/// answered one then waits for its body), and the rest are answered in
/// turn, `REFUSERS` at a time, as the senders answered before close.
#[test]
fn requests_past_the_listener_take_a_bounded_number_of_threads() {
    use std::time::{Duration, Instant};
    let server = tiny_http::Server::http("127.0.0.1:0").expect("listen");
    let address = server.server_addr().to_ip().expect("an IP address");
    let mut refusals = super::Refusals::default();
    let mut waiting: Vec<std::net::TcpStream> = Vec::new();
    for _ in 0..super::REFUSERS * 4 {
        // One sender at a time: tiny_http gives each connection a task
        // of its pool, and connections that come all at once can leave
        // a task queued behind threads every one of which is held by a
        // body never sent, so its request would never be received.
        waiting.push(owing_past(address));
        let request = server.recv().expect("a request");
        let handed = Instant::now();
        refusals.refuse(request);
        assert!(
            handed.elapsed() < Duration::from_millis(500),
            "handing a request over waited {:?}",
            handed.elapsed()
        );
    }
    assert_eq!(refusals.started, super::REFUSERS);
    for sender in &waiting {
        sender
            .set_read_timeout(Some(Duration::from_millis(20)))
            .expect("timeout");
    }
    while !waiting.is_empty() {
        let due = super::REFUSERS.min(waiting.len());
        let mut answered = vec![false; waiting.len()];
        let until = Instant::now() + Duration::from_secs(5);
        while answered.iter().filter(|seen| **seen).count() < due {
            assert!(Instant::now() < until, "not {due} answered within 5 s");
            for (sender, seen) in waiting.iter_mut().zip(answered.iter_mut()) {
                *seen = *seen || refused_by_now(sender);
            }
        }
        // A while longer: none more is answered while every thread
        // waits for a body.
        std::thread::sleep(Duration::from_millis(300));
        for (sender, seen) in waiting.iter_mut().zip(answered.iter_mut()) {
            *seen = *seen || refused_by_now(sender);
        }
        assert_eq!(
            answered.iter().filter(|seen| **seen).count(),
            due,
            "more answered at once than there are threads to answer"
        );
        // Those answered close, and their threads go on to the next.
        let mut answered = answered.into_iter();
        waiting.retain(|_| !answered.next().unwrap_or(false));
    }
    assert_eq!(refusals.started, super::REFUSERS);
}

/// Round 6: a flood of requests past the listener, more than there are
/// threads to refuse them and each owing a body it never sends, never
/// holds the receive loop: the requests that come through the
/// listener are served all along.
#[test]
fn a_flood_past_the_listener_never_holds_the_receive_loop() {
    use std::time::{Duration, Instant};
    let (port, past) = serving_past(Some("secret"), Slots::new(1), Slots::new(1));
    let flood: Vec<_> = (0..super::REFUSERS * 4).map(|_| owing_past(past)).collect();
    // The receive loop has taken them all by now.
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..3 {
        let asked = Instant::now();
        let (status, body) = raw_status(port, "/api/overview", "");
        assert_eq!(status, 401, "served through the listener: {body}");
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "the receive loop was held for {:?}",
            asked.elapsed()
        );
    }
    drop(flood);
}


/// Rev 1: over HTTP, a stream from an address that holds its share of
/// the stream slots is 503 `too many streams from this address` (not
/// the all-taken 503), and once one is given back the next reaches its
/// handler (here the read guard, 401 without the token).
#[test]
fn a_stream_past_its_addresss_share_is_503_over_http() {
    use std::net::{IpAddr, Ipv4Addr};
    let streams = Slots::counting_loopback(stream::SSE_SLOTS, 1);
    let port = serving_on(Some("secret"), Slots::new(1), Arc::clone(&streams));
    let held = Slots::take_from(&streams, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)))
        .expect("this address's one stream");
    let (status, body) = raw_status(port, "/api/stream", "Authorization: Bearer secret\r\n");
    assert_eq!(status, 503, "{body}");
    assert!(
        body.contains("too many streams from this address"),
        "{body}"
    );
    assert!(!body.contains("at once"), "{body}");
    drop(held);
    let (status, body) = raw_status(port, "/api/stream", "");
    assert_eq!(status, 401, "the stream reached the read guard: {body}");
}

/// One raw GET to `port`: the status and the body.
fn raw_status(port: u16, path: &str, headers: &str) -> (u16, String) {
    let answer = send_raw_http_text(
        port,
        &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{headers}Connection: close\r\n\r\n"),
        Some(Duration::from_secs(10)),
    );
    let status = answer
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, answer)
}

/// Issue #91: a stream takes one of the stream slots, never one of the
/// requests' (`MAX_IN_FLIGHT`): with every request slot taken a stream
/// still reaches its handler (here the read guard, which refuses it
/// without the token), and with every stream slot taken a stream is
/// 503 while the other requests are served.
#[test]
fn streams_take_their_own_slots_never_the_requests() {
    assert_eq!(stream::SSE_SLOTS, 64);
    assert_eq!(MAX_IN_FLIGHT, 16);
    // Two stream slots: a slot is freed only after its answer is read,
    // so a second stream sent at once may find the first still held.
    let no_requests = serving_slots(Some("secret"), 0, 2);
    let (status, body) = raw_status(no_requests, "/api/overview", "");
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("too many requests"), "{body}");
    let (status, body) = raw_status(no_requests, "/api/stream", "");
    assert_eq!(status, 401, "the stream reached the read guard: {body}");
    let (status, _) = raw_status(no_requests, "/api/stream?after_event_id=3", "");
    assert_eq!(status, 401);
    let no_streams = serving_slots(Some("secret"), 1, 0);
    let (status, body) = raw_status(
        no_streams,
        "/api/stream",
        "Authorization: Bearer secret\r\n",
    );
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("too many streams"), "{body}");
    // Review S1: a bad or doubled cursor is the caller's mistake, said
    // before the stream subscribes.
    // A slot each: one is freed only after its answer is read.
    let one_stream = serving_slots(Some("secret"), 0, 3);
    for path in [
        "/api/stream?after=x",
        "/api/stream?after=-1",
        "/api/stream?after=3&after_event_id=3",
    ] {
        let (status, body) = raw_status(one_stream, path, "Authorization: Bearer secret\r\n");
        assert_eq!(status, 400, "{path}: {body}");
    }
    let (status, body) = raw_status(no_streams, "/api/overview", "");
    assert_eq!(status, 401, "a request is still served: {body}");
}

/// A reload swaps both stream limits in one store, and an admission
/// reads them once: from (64, 1) to (4, 4) with four slots held, one
/// of them by the asking address, the old 64 never pairs with the new
/// per-address 4, so the request is refused (every slot taken).
#[test]
fn an_admission_reads_both_reloaded_limits_from_one_snapshot() {
    use super::Busy;
    use super::reload::StreamLimits;
    use std::net::{IpAddr, Ipv4Addr};
    let streams = Slots::with_per_peer(64, Some(1));
    let far = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 7));
    let other = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 8));
    let mut held = vec![Slots::take_from(&streams, Some(far)).expect("its one")];
    held.extend(
        (0..3).map(|n| {
            Slots::take_from(&streams, None).unwrap_or_else(|_| panic!("loopback {n}"))
        }),
    );
    assert_eq!(
        Slots::take_from(&streams, Some(far)).err(),
        Some(Busy::Peer),
        "(64, 1): the address holds its one"
    );
    streams.set_limits(StreamLimits {
        slots: 4,
        per_peer: 4,
    });
    assert_eq!(streams.limits(), (4, Some(4)));
    assert_eq!(
        Slots::take_from(&streams, Some(far)).err(),
        Some(Busy::All),
        "(4, 4): every slot is taken"
    );
    assert_eq!(
        Slots::take_from(&streams, Some(other)).err(),
        Some(Busy::All)
    );
    held.pop();
    assert!(
        Slots::take_from(&streams, Some(far)).is_ok(),
        "one given back"
    );
    // Slots with no per-address limit keep none through a reload.
    let requests = Slots::new(8);
    requests.set_limits(StreamLimits {
        slots: 2,
        per_peer: 1,
    });
    assert_eq!(requests.limits(), (2, None));
}

/// Task #574: one client address that is not loopback holds at most
/// `STREAMS_PER_PEER` stream slots, so it cannot take all 64; its
/// refusal is its own (`Busy::Peer`), other addresses are served, a
/// slot given back is its address's again, and loopback (the owner's
/// own machine: the 64-stream tests) counts only toward the 64.
#[test]
fn one_far_address_holds_at_most_its_share_of_the_stream_slots() {
    use super::Busy;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    assert_eq!(stream::STREAMS_PER_PEER, 16);
    let streams = Slots::with_per_peer(stream::SSE_SLOTS, Some(stream::STREAMS_PER_PEER));
    let far = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 7));
    let other = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 8));
    let mut held: Vec<_> = (0..stream::STREAMS_PER_PEER)
        .map(|n| Slots::take_from(&streams, Some(far)).unwrap_or_else(|_| panic!("{n}")))
        .collect();
    assert_eq!(
        Slots::take_from(&streams, Some(far)).err(),
        Some(Busy::Peer),
        "the 17th from one address"
    );
    // The same address as an IPv4-mapped IPv6 one is the same address.
    let mapped = IpAddr::V6(Ipv4Addr::new(192, 168, 31, 7).to_ipv6_mapped());
    assert_eq!(
        Slots::take_from(&streams, Some(mapped)).err(),
        Some(Busy::Peer)
    );
    assert_eq!(
        streams.taken.load(std::sync::atomic::Ordering::Acquire),
        stream::STREAMS_PER_PEER,
        "a refusal holds no shared slot"
    );
    let beside = Slots::take_from(&streams, Some(other)).expect("another address");
    held.pop();
    let again = Slots::take_from(&streams, Some(far)).expect("a slot given back");
    // Loopback fills every slot left, uncapped by address.
    let loopback: Vec<_> = (0..stream::SSE_SLOTS - stream::STREAMS_PER_PEER - 1)
        .map(|n| {
            let peer = if n % 2 == 0 {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            };
            Slots::take_from(&streams, Some(peer)).unwrap_or_else(|_| panic!("{n}"))
        })
        .collect();
    assert_eq!(
        Slots::take_from(&streams, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).err(),
        Some(Busy::All),
        "the 65th stream"
    );
    assert_eq!(
        Slots::take_from(&streams, Some(other)).err(),
        Some(Busy::All)
    );
    drop((held, beside, again, loopback));
    assert_eq!(streams.taken.load(std::sync::atomic::Ordering::Acquire), 0);
    assert!(
        streams
            .peers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "every address's count is given back"
    );
    // The requests' slots count no address.
    let requests = Slots::new(2);
    let _a = Slots::take_from(&requests, Some(far)).expect("one");
    let _b = Slots::take_from(&requests, Some(far)).expect("two");
    assert!(Slots::take(&requests).is_none());
}


#[test]
fn active_alerts_filter_keeps_open_and_current_notices_only() {
    let mut rows = json!([
        {"key": "open-1", "state": "open", "superseded_by": null},
        {"key": "cleared-1", "state": "cleared", "superseded_by": null},
        {"key": "notice-old", "state": "notice", "superseded_by": "notice-new"},
        {"key": "notice-new", "state": "notice", "superseded_by": null}
    ]);
    super::retain_active_alerts(&mut rows);
    let keys: Vec<&str> = rows
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|row| row["key"].as_str())
        .collect();
    assert_eq!(keys, vec!["open-1", "notice-new"]);
}

#[test]
fn static_asset_cache_hits_and_invalidates_when_file_changes() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir =
        std::env::temp_dir().join(format!("spawn-static-cache-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("app.js");
    let payload_a = "console.log('a');".repeat(40);
    std::fs::write(&file, &payload_a).expect("write a");

    let cache = std::sync::Mutex::new(super::StaticAssetCache::new(
        4,
        super::STATIC_CACHE_MAX_ENTRY_BYTES,
        super::STATIC_CACHE_MAX_TOTAL_BYTES,
    ));
    let first = super::load_static_asset(file.clone(), true, &cache).expect("first load");
    assert_eq!(first.raw.as_ref(), payload_a.as_bytes());
    assert!(first.gzip.is_some());

    // Second load hits the same cached entry.
    let second = super::load_static_asset(file.clone(), true, &cache).expect("cached load");
    assert_eq!(first.etag, second.etag);
    assert!(Arc::ptr_eq(&first.raw, &second.raw));

    // Rewrite with different length invalidates the cached entry.
    let payload_b = format!("{payload_a}\nconsole.log('b');");
    std::fs::write(&file, &payload_b).expect("write b");
    let third = super::load_static_asset(file, true, &cache).expect("reloaded");
    assert_eq!(third.raw.as_ref(), payload_b.as_bytes());
    assert_ne!(first.etag, third.etag);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn static_asset_cache_enforces_entry_and_total_byte_budgets() {
    let mut cache = super::StaticAssetCache::new(4, 100, 150);
    let asset = |raw_len: usize, tag: &str| super::CachedStaticAsset {
        len: raw_len as u64,
        modified: None,
        ino: 0,
        etag: tag.to_string(),
        raw: Arc::from(vec![b'x'; raw_len]),
        gzip: None,
    };

    // Entry over max_entry_bytes is skipped.
    cache.insert(PathBuf::from("/oversize.js"), asset(101, "over"));
    assert_eq!(cache.total_bytes, 0);
    assert!(
        cache
            .get_matching(std::path::Path::new("/oversize.js"), 101, None, 0)
            .is_none()
    );

    cache.insert(PathBuf::from("/a.js"), asset(80, "a"));
    cache.insert(PathBuf::from("/b.js"), asset(80, "b"));
    // 80 + 80 > 150, so /a.js is FIFO-evicted.
    assert!(
        cache
            .get_matching(std::path::Path::new("/a.js"), 80, None, 0)
            .is_none()
    );
    assert!(
        cache
            .get_matching(std::path::Path::new("/b.js"), 80, None, 0)
            .is_some()
    );
    assert_eq!(cache.total_bytes, 80);
}
