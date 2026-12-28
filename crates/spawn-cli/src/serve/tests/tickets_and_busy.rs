fn recv_relayed_cl0(
    server: &BoundServer,
    port: u16,
    path: &str,
) -> (std::net::TcpStream, super::Request, super::transport::TransportAbort) {
    use std::io::Write as _;
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_nodelay(true).unwrap();
    write!(c, "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n").unwrap();
    let req = server.recv().unwrap();
    let abort = server.peers().client(&req).unwrap().abort.clone();
    (c, req, abort)
}

#[test]
fn ticket_wire_framing_guards_and_busy_refusal_contract() {
    let live = LiveQueuedServer::start(|_| {});
    for (req_wire, want_status) in [
        (
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
             Origin: http://127.0.0.1:PORT\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            404,
        ),
        (
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
             Origin: http://127.0.0.1:PORT\r\nTransfer-Encoding: gzip\r\n\r\n",
            400,
        ),
        (
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
             Origin: http://127.0.0.1:PORT\r\nConnection: Upgrade\r\nContent-Length: 0\r\n\r\n",
            400,
        ),
        (
            "POST /api/agents/t1/attach-ticket HTTP/1.1\r\nHost: 127.0.0.1:PORT\r\n\
             Origin: http://127.0.0.1:PORT\r\nContent-Length: 99999\r\n\r\n",
            413,
        ),
    ] {
        let resp = parse_http_answer(&send_raw_http_text(
            live.port,
            req_wire,
            Some(Duration::from_secs(3)),
        ));
        assert_eq!(resp.status, want_status, "{resp:?}");
    }
    drop(live);

    // BusyRefusals::refuse + GuardedRequest::handle release order on ok & panic.
    let server = BoundServer::bind("127.0.0.1:0").unwrap();
    let port = server.address().port();
    let mut busy = super::BusyRefusals::default();
    let (mut cli, req, abort) = recv_relayed_cl0(&server, port, "/api/busy-test");
    assert!(!super::request_has_lazy_body(&req));
    cli.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    busy.refuse(super::BusyRequest {
        request: req,
        reply: super::BusyReply::Queue,
        abort,
    });
    let mut text = String::new();
    let _ = std::io::Read::read_to_string(&mut cli, &mut text);
    assert!(text.starts_with("HTTP/1.1 503"), "{text:?}");

    let tracker = Arc::new(super::ConnectionInFlight::new());
    let (c_ok, r_ok, _) = recv_relayed_cl0(&server, port, "/api/guard-ok");
    let g_ok = super::GuardedRequest {
        request: r_ok,
        in_flight: tracker.enter(101),
    };
    g_ok.handle(|r| {
        assert_eq!(tracker.count(101), 1);
        drop(r.into_writer());
    });
    assert_eq!(tracker.count(101), 0);

    let (c_p, r_p, _) = recv_relayed_cl0(&server, port, "/api/guard-panic");
    let g_p = super::GuardedRequest {
        request: r_p,
        in_flight: tracker.enter(102),
    };
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        g_p.handle(|_| panic!("drop-order"));
    }));
    assert!(caught.is_err() && tracker.count(102) == 0);

    let (c_wrap, r_wrap, _) = recv_relayed_cl0(&server, port, "/api/guard-wrap");
    let wrapped = super::GuardedRequest::test_wrap(r_wrap);
    wrapped.handle(|r| drop(r.into_writer()));
    drop((c_ok, c_p, c_wrap, busy));
}
