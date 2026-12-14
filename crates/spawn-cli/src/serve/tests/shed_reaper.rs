use super::transport::TransportAbort;
use super::{
    BusyRefusals, ConnectionInFlight, GuardedRequest, MAX_SHED_QUEUE, Request, ShedItem,
    ShedReaper, request_has_lazy_body,
};

fn lazy_request(
    server: &BoundServer,
    port: u16,
    path: &str,
) -> (std::net::TcpStream, Request, TransportAbort) {
    use std::io::Write as _;
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.set_nodelay(true).unwrap();
    write!(c, "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 4096\r\n\r\n").unwrap();
    let req = server.recv().unwrap();
    assert!(request_has_lazy_body(&req));
    let abort = server.peers().client(&req).unwrap().abort.clone();
    (c, req, abort)
}

#[test]
fn shed_reaper_cap_isolation_bridge_less_and_prompt_halt() {
    let server = BoundServer::bind("127.0.0.1:0").unwrap();
    let port = server.address().port();
    let tracker = Arc::new(ConnectionInFlight::new());

    let mut reaper = ShedReaper::new();
    reaper.fail_spawn = true;
    let mut clients = Vec::with_capacity(MAX_SHED_QUEUE);
    let mut real_aborts = Vec::with_capacity(MAX_SHED_QUEUE);
    for i in 0..MAX_SHED_QUEUE {
        let (c, req, abort) = lazy_request(&server, port, &format!("/api/shed-{i}"));
        clients.push(c);
        real_aborts.push(abort);
        let id = 10_000 + i as u64;
        let item = ShedItem {
            guarded: Some(GuardedRequest::test_wrap_tracked(req, &tracker, id)),
            abort: TransportAbort::test_unresponsive(id),
        };
        assert!(reaper.try_push_back(item).is_ok());
    }
    assert_eq!(reaper.queue_len(), MAX_SHED_QUEUE);

    let (c_over, req_over, _abort_over) = lazy_request(&server, port, "/api/shed-over");
    let over_abort = TransportAbort::test_unresponsive(99_999);
    over_abort.test_halt_door();
    let mut busy = BusyRefusals::default();
    let started = Instant::now();
    busy.shed(
        GuardedRequest::test_wrap_tracked(req_over, &tracker, 99_999),
        &over_abort,
        "halt-test",
    );
    assert!(started.elapsed() < Duration::from_secs(2));

    let bl = TransportAbort::test_severed_bridge_less(88_888);
    assert!(bl.severed());

    for a in &real_aborts {
        let _ = a.abort_within(Duration::from_secs(2));
    }
    reaper.close_by(Instant::now() + Duration::from_millis(200));
    drop((c_over, clients, busy));

    let barrier = super::attach::test_install_prefix_drain_barrier("shed-reaper-contract");
    assert!(!barrier.wait_entered(Duration::from_millis(1)));
    barrier.release();
}
