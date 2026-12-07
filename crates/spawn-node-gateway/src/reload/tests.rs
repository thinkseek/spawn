//! The gateway's reload over a real configuration: swapped, refused or
//! failed, never a value in what it says, and on a thread of its own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use spawn_host::systemd::Notify;

use spawn_node_proto::SigningKey;
use spawn_postgres::PostgresStore;

use super::{Live, Outcome, read_file, watch};
use crate::config::Config;
use crate::gateway::{Connector, Gateway, Settings, system_clock};
use crate::limits::{ARTIFACT_PER_WINDOW, Rates};

const URL: &str = "postgres://spawn_node_gateway:old-secret@127.0.0.1/spawn";

/// The process's environment: what the unit set at start.
fn start(name: &str) -> Option<String> {
    match name {
        "SPAWN_NODE_GATEWAY_DATABASE_URL" => Some(URL.to_string()),
        "SPAWN_NODE_GATEWAY_KEY_FILE" => Some("/keys/node-gateway.pk8".to_string()),
        "SPAWN_NODE_ARTIFACTS" => Some("/data/artifacts".to_string()),
        "SPAWN_NODE_RESULTS" => Some("/data/results".to_string()),
        _ => None,
    }
}

/// The configuration a reload parses: `file`'s values over [`start`].
fn reloaded(file: &BTreeMap<String, String>) -> Result<Config, crate::config::ConfigError> {
    Config::from_env_with_credentials(|name| file.get(name).cloned().or_else(|| start(name)), &[])
}

/// Removes a gateway's private spool directory when the owning test ends,
/// including during panic unwinding. The `gateway()` helper creates one
/// spool per call under the process TMPDIR and `rsi/scenarios/check-tests.sh`
/// fails its maxdepth-1 TMPDIR scan on any entry a test leaves behind.
struct SpoolGuard(PathBuf);

impl Drop for SpoolGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn gateway() -> (Gateway, SpoolGuard) {
    // Each gateway its own spool: a spool is locked to one gateway.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let results = std::env::temp_dir().join(format!(
        "spawn-node-gateway-reload-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let spool = SpoolGuard(results.clone());
    let connector: Connector =
        Arc::new(|| -> Result<PostgresStore, String> { Err("no ledger here".to_string()) });
    let gateway = Gateway::new(Settings {
        primary: SigningKey::from_seed(&[7; 32]).expect("a key"),
        cells: vec!["c0".to_string()],
        public_prefix: String::new(),
        artifacts: "/data/artifacts".into(),
        results,
        cas_dir: None,
        staging_limits: crate::cas_sync::StagingLimits::default(),
        s3_offload: None,
        clock: system_clock(),
        connector,
        db_pool: crate::dbpool::DEFAULT_DB_POOL,
    })
    .expect("a spool of its own");
    (gateway, spool)
}

#[test]
fn a_reload_swaps_the_allowances_and_refuses_any_other_change() {
    let (gateway, _spool) = gateway();
    let mut live = Live::new(reloaded(&BTreeMap::new()).expect("the start's configuration"));
    gateway.set_rates(live.config.rates);
    assert_eq!(live.config.rates, Rates::default());

    let file = BTreeMap::from([(
        "SPAWN_NODE_GATEWAY_API_PER_WINDOW".to_string(),
        "40".to_string(),
    )]);
    let outcome = live.apply(reloaded(&file), &gateway);
    let raised = Rates {
        api: 40,
        artifact: ARTIFACT_PER_WINDOW,
    };
    assert_eq!(
        outcome,
        Outcome::Reloaded {
            generation: 1,
            keys: vec!["SPAWN_NODE_GATEWAY_API_PER_WINDOW"]
        }
    );
    assert_eq!(
        outcome.line(),
        "config.reloaded generation=1 keys=SPAWN_NODE_GATEWAY_API_PER_WINDOW",
        "key names only, never a value"
    );
    assert_eq!((gateway.rates(), live.config.rates), (raised, raised));

    let moved = BTreeMap::from([
        (
            "SPAWN_NODE_GATEWAY_DATABASE_URL".to_string(),
            "postgres://spawn_node_gateway:new-secret@127.0.0.1/spawn".to_string(),
        ),
        ("SPAWN_NODE_GATEWAY_WORKERS".to_string(), "9".to_string()),
        (
            "SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW".to_string(),
            "5".to_string(),
        ),
    ]);
    let outcome = live.apply(reloaded(&moved), &gateway);
    assert_eq!(
        outcome,
        Outcome::Refused {
            keys: vec![
                "SPAWN_NODE_GATEWAY_DATABASE_URL",
                "SPAWN_NODE_GATEWAY_WORKERS"
            ]
        }
    );
    let journal = outcome.line();
    assert!(
        !journal.contains("secret") && !journal.contains("postgres"),
        "names only, never a value: {journal}"
    );
    assert_eq!(
        (gateway.rates(), live.config.rates),
        (raised, raised),
        "a refused reload keeps the allowances in force"
    );
    let outcome = live.apply(reloaded(&file), &gateway);
    assert_eq!(
        outcome.line(),
        "config.reloaded generation=2 keys=none",
        "a refused reload swaps in no generation"
    );
}

#[test]
fn a_reload_that_cannot_be_read_or_parsed_keeps_the_allowances() {
    let (gateway, _spool) = gateway();
    let mut live = Live::new(reloaded(&BTreeMap::new()).expect("the start's configuration"));
    let file = BTreeMap::from([(
        "SPAWN_NODE_GATEWAY_API_PER_WINDOW".to_string(),
        "0".to_string(),
    )]);
    let outcome = live.apply(reloaded(&file), &gateway);
    let Outcome::Failed { reason } = &outcome else {
        panic!("an allowance of 0 fails the reload: {outcome:?}");
    };
    assert!(
        reason.contains("SPAWN_NODE_GATEWAY_API_PER_WINDOW"),
        "{reason}"
    );
    assert_eq!(gateway.rates(), Rates::default());
    assert!(read_file(None).is_err());
    assert!(read_file(Some(std::path::Path::new("/nonexistent/node-gateway.env"))).is_err());
}

#[test]
fn a_failed_reload_names_the_setting_never_its_malformed_value() {
    const SENTINEL: &str = "s3cr3t-sentinel-0f9a";
    let (gateway, _spool) = gateway();
    let mut live = Live::new(reloaded(&BTreeMap::new()).expect("the start's configuration"));
    for (key, value) in [
        (
            "SPAWN_NODE_GATEWAY_LISTEN",
            format!("{SENTINEL}:not-a-port"),
        ),
        ("SPAWN_NODE_GATEWAY_WORKERS", format!("{SENTINEL}-7")),
        (
            "SPAWN_NODE_GATEWAY_PUBLIC_PREFIX",
            format!("/{SENTINEL}/../x"),
        ),
    ] {
        let file = BTreeMap::from([(key.to_string(), value)]);
        let outcome = live.apply(reloaded(&file), &gateway);
        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "{key}: {outcome:?}"
        );
        let journal = outcome.line();
        assert!(journal.contains(key), "{key} is named: {journal}");
        assert!(
            !journal.contains(SENTINEL),
            "{key}'s value leaked: {journal}"
        );
    }
    assert_eq!(gateway.rates(), Rates::default());
}

/// A reload file that cannot be read is named by its key, never its path;
/// one with a line systemd could read otherwise (a quoted value over two
/// lines) fails as a whole, naming the line, never a value.
#[test]
fn a_reload_file_is_named_by_its_key_and_read_in_the_narrow_grammar() {
    let error = read_file(Some(Path::new("/nonexistent/s3cr3t-dir/node-gateway.env")))
        .expect_err("no such file");
    assert_eq!(error, "SPAWN_RELOAD_FILE cannot be read (NotFound)");
    let dir = scratch("narrow");
    let file = dir.join("node-gateway.env");
    std::fs::write(
        &file,
        "SPAWN_NODE_GATEWAY_CELLS=c0\nNOTE=\"first\nSPAWN_NODE_GATEWAY_API_PER_WINDOW=1\"\n",
    )
    .expect("the file");
    let error = read_file(Some(&file)).expect_err("a multi-line value");
    assert!(
        error.starts_with("SPAWN_RELOAD_FILE line 2: ") && !error.contains("PER_WINDOW"),
        "{error}"
    );
    std::fs::remove_dir_all(dir).ok();
}

/// SIGHUP is answered on `gateway-reload`, not by the caller: the
/// allowances are swapped there, and the thread ends at the stop.
#[test]
fn a_hangup_reloads_on_its_own_thread_until_the_stop() {
    let dir = scratch("watch");
    let file = dir.join("node-gateway.env");
    std::fs::write(&file, "SPAWN_NODE_GATEWAY_API_PER_WINDOW=40\n").expect("the file");
    let (gateway, _spool) = gateway();
    let gateway = Arc::new(gateway);
    let mut config = reloaded(&BTreeMap::new()).expect("the start's configuration");
    config.reload_file = Some(file);
    gateway.set_rates(config.rates);
    let (hangup, stop) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let reloading = watch(
        Live::new(config),
        Arc::clone(&gateway),
        Arc::clone(&hangup),
        Arc::clone(&stop),
        Notify::off(),
        reloaded,
    )
    .expect("the reload thread");
    hangup.store(true, Ordering::Release);
    let until = Instant::now() + Duration::from_secs(5);
    while gateway.rates().api != 40 {
        assert!(Instant::now() < until, "the hangup reloads");
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::Release);
    while !reloading.is_finished() {
        assert!(Instant::now() < until, "the thread ends at the stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    reloading.join().expect("no panic");
    std::fs::remove_dir_all(dir).ok();
}

/// A fresh directory of this test's own under the system's temporary one.
fn scratch(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "spawn-gw-reload-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}
