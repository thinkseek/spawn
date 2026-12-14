#![cfg(test)]
use super::super::server_errors::{episode_key, parse_episode_key};
use super::super::{Event, Monitor};
use super::{commit, decided, fires, settings};
use spawn_core::server_error::{ServerErrorRecord, Service, Spool};

#[test]
fn server_error_episode_key_fire_update_and_quiet_clear_contract() {
    let fp = "0123456789abcdef";
    let key = episode_key(Service::SpawnServe, fp, 1_000);
    assert_eq!(key, "server_error:serve:0123456789abcdef:1000");
    assert!(parse_episode_key(&key).is_some());
    assert!(parse_episode_key("server_error:serve:0123456789abcdef").is_some());

    let path = std::env::temp_dir().join(format!("se-s36b-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let spool = Spool::new(path.clone());
    let mk = |at_ms: i64| ServerErrorRecord {
        service: Service::SpawnServe,
        route: "/api/home".into(),
        status: 500,
        fingerprint: fp.into(),
        summary: "boom".into(),
        at_ms,
        build_sha: None,
    };
    spool.append(&mk(1_000)).unwrap();

    let mut cfg = settings();
    cfg.server_error_log = Some(path.clone());
    let mut m = Monitor::with(cfg);
    let mut run = |now: i64| -> Vec<Event> {
        let (mut out, mut lines) = (Vec::new(), Vec::new());
        m.read_server_errors(now, &mut out, &mut lines);
        let evs = decided(&m, out);
        commit(&mut m, &evs);
        evs
    };
    assert_eq!(fires(&run(2_000)), [key.as_str()]);
    spool.append(&mk(3_000)).unwrap();
    assert!(run(4_000).iter().any(|e| matches!(e, Event::Update { .. })));
    assert!(
        run(3_000 + 1_800_000)
            .iter()
            .any(|e| matches!(e, Event::Clear { .. }))
    );
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}.lock", path.display()));
}
