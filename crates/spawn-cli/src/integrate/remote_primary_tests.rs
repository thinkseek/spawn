//! The primary remote gate (spawn-node v1 PR S5, design §12.2 S5, §12.4
//! M3a/M3b, §6.1, §6.2): a task's candidate gate queued as a `gate` job,
//! waited for, and a node's verdict believed or judged again here, against
//! a real ledger (`SPAWN_TEST_DATABASE_URL`, a schema of each test's own)
//! with nodes simulated as the gateway would drive them.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::node_proto::result::{ResultMeta, Signal};
use spawn_postgres::{FaultNext, PostgresStore, RemoteJobKind, RemoteJobState};

use super::Integrator;
use super::remote::tests::{self as fixtures, Ledger, Scratch};
use super::remote::{
    self, GateJob, Look, Primary, PrimaryOutcome, PrimaryRequest, PrimarySettings,
};

/// The boot id the ledger fixture enrolls its nodes with.
const BOOT: &str = "00000000000000018796a5b4c3d2e1f0";

/// A node as the gateway drives it on the ledger: its beats (each with the
/// next sequence number) and its results.
struct NodeSim {
    store: Arc<PostgresStore>,
    node: String,
    seq: i64,
}

impl NodeSim {
    /// One beat, holding nothing: the grants it got.
    fn beat(&mut self) -> Vec<Value> {
        self.seq += 1;
        let body = json!({"v": 1, "cell_id": "c0", "state": "idle",
                          "spec_sha256": fixtures::SPEC_SHA,
                          "capacities": {"gate_sandbox": {"free": 4, "total": 4}},
                          "tmpfs_budget_mb": {"free": 262_144, "total": 262_144},
                          "leases": [], "lease_results_pending": [],
                          "warm_bases": [], "edge": "timer"});
        let answer = self
            .store
            .node_gw_beat(&self.node, BOOT, self.seq, &body, |_| true)
            .expect("a beat")
            .answer;
        answer["grants"].as_array().cloned().unwrap_or_default()
    }

    /// Beat until a grant comes, for up to `within`.
    fn lease(&mut self, within: Duration) -> Option<Value> {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Some(grant) = self.beat().into_iter().next() {
                return Some(grant);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// The node's result for `grant`: the gate's `exit` and verdict file,
    /// its stdout, judged on the grant's own inputs, changed by `tweak`;
    /// stored and completed as the gateway does it.
    fn finish(
        &self,
        results: &Path,
        grant: &Value,
        exit: Option<i64>,
        verdict: Option<&str>,
        stdout: &str,
        tweak: impl FnOnce(&mut ResultMeta),
    ) {
        let job = grant["job_id"].as_str().expect("a job id");
        let epoch = grant["lease_epoch"].as_i64().expect("an epoch");
        let given = granted_inputs(grant);
        let (mut meta, log) =
            fixtures::meta(job, epoch, exit, verdict, stdout, "warn\n", Some(&given));
        tweak(&mut meta);
        fixtures::store_result(results, &meta, &log);
        let line = meta.to_bytes();
        let mut result = serde_json::to_value(&meta).expect("the result");
        result["result_sha256"] = json!(spawn_core::node_proto::codec::sha256_hex(&line));
        result["log_bytes"] = json!(meta.log_bytes.to_string());
        let done = self
            .store
            .node_gw_result(&self.node, job, epoch, &result, |_| true)
            .expect("a result");
        assert!(done.answer, "{job} completes");
    }
}

/// The five inputs a grant carries (its `repo` left out).
fn granted_inputs(grant: &Value) -> Value {
    let mut given = grant["spec"]["inputs"].clone();
    if let Some(object) = given.as_object_mut() {
        object.remove("repo");
    }
    given
}

/// A verdict file on the grant's own commits.
fn verdict_for(word: &str, grant: &Value) -> String {
    let given = granted_inputs(grant);
    fixtures::verdict_on(
        word,
        given["base"].as_str().unwrap_or_default(),
        given["candidate"].as_str().unwrap_or_default(),
    )
}

/// A cargo home with a registry in it.
fn cargo_home(dir: &Path) -> PathBuf {
    let home = dir.join("cargo");
    std::fs::create_dir_all(home.join("registry/index/x")).expect("a registry");
    std::fs::write(home.join("registry/index/x/crate"), "crate\n").expect("a crate");
    home
}

/// A cargo-home-shaped tree that REALLY contains hardlinks, mirroring the
/// production registry pack whose first TypeHardLink refusal the deployed
/// Go node logged (`spawn-node 5a578ace`, n252, 2026-12-04 05:49 UTC):
/// `git/db/ghostty-03934180e5966fca/objects/pack/pack-d1a71f9f….idx:
/// entry type '1' refused`. Six hardlink groups — ghostty and herdr-core,
/// each with `idx`/`pack`/`rev` — alias the `git/db` names (which GNU tar
/// emits as type `'1'` because the `git/checkouts` aliases sort first) to
/// their checkout-side names. A fixture that merely writes distinct files
/// cannot exercise the bug; the hard links are created with `hard_link`.
fn hardlinked_registry_cargo_home(dir: &Path) -> PathBuf {
    let home = dir.join("cargo-hardlink");
    let ghost = "ghostty-03934180e5966fca";
    let ghost_pack = "pack-d1a71f9f3716c1792c9a4caafe32bf89cea79b3e";
    let herdr = "herdr-core-120e0152b949989d";
    let herdr_pack = "pack-8475c1cd077d591bd91f90155ef3a342687e6331";
    let rev = "329cb66";

    let write_file = |rel: &str, bytes: &[u8]| {
        let path = home.join(rel);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        std::fs::write(path, bytes).expect("write fixture file");
    };
    let hardlink = |src_rel: &str, dst_rel: &str| {
        let src = home.join(src_rel);
        let dst = home.join(dst_rel);
        std::fs::create_dir_all(dst.parent().expect("a parent")).expect("mkdir");
        std::fs::hard_link(&src, &dst).expect("create the deliberate hard link");
    };

    // Canonical db-side files with distinct, non-empty content.
    write_file(
        &format!("git/db/{ghost}/objects/pack/{ghost_pack}.idx"),
        b"ghostty pack idx fixture content\n",
    );
    write_file(
        &format!("git/db/{ghost}/objects/pack/{ghost_pack}.pack"),
        &vec![0xAB_u8; 200_000],
    );
    write_file(
        &format!("git/db/{ghost}/rev"),
        b"0123456789abcdef0123456789abcdefd1a71f9f\n",
    );
    write_file(
        &format!("git/db/{herdr}/objects/pack/{herdr_pack}.idx"),
        b"herdr-core pack idx fixture content\n",
    );
    write_file(
        &format!("git/db/{herdr}/objects/pack/{herdr_pack}.pack"),
        &vec![0xCD_u8; 120_000],
    );
    write_file(&format!("git/db/{herdr}/rev"), b"329cb66\n");
    write_file(
        &format!("git/db/{ghost}/config"),
        b"[core]\n\trepositoryformatversion = 0\n",
    );
    write_file(
        &format!("git/db/{herdr}/config"),
        b"[core]\n\trepositoryformatversion = 0\n",
    );

    // Checkout-side aliases are the SAME inodes (real hard links).
    hardlink(
        &format!("git/db/{ghost}/objects/pack/{ghost_pack}.idx"),
        &format!("git/checkouts/{herdr}/{rev}/vendor/ghostty/.git/objects/pack/{ghost_pack}.idx"),
    );
    hardlink(
        &format!("git/db/{ghost}/objects/pack/{ghost_pack}.pack"),
        &format!("git/checkouts/{herdr}/{rev}/vendor/ghostty/.git/objects/pack/{ghost_pack}.pack"),
    );
    hardlink(
        &format!("git/db/{ghost}/rev"),
        &format!("git/checkouts/{herdr}/{rev}/vendor/ghostty/rev"),
    );
    hardlink(
        &format!("git/db/{herdr}/objects/pack/{herdr_pack}.idx"),
        &format!("git/checkouts/{herdr}/{rev}/.git/objects/pack/{herdr_pack}.idx"),
    );
    hardlink(
        &format!("git/db/{herdr}/objects/pack/{herdr_pack}.pack"),
        &format!("git/checkouts/{herdr}/{rev}/.git/objects/pack/{herdr_pack}.pack"),
    );
    hardlink(
        &format!("git/db/{herdr}/rev"),
        &format!("git/checkouts/{herdr}/{rev}/rev"),
    );

    // Ordinary registry tree plus the lock files the pack excludes.
    write_file(
        "registry/index/crates.io-1949cf8c6b5b557f/foo",
        b"{\"name\":\"foo\",\"vers\":\"1.0.0\"}\n",
    );
    write_file(
        "registry/cache/index.crates.io-1949cf8c6b5b557f/foo-1.0.0.crate",
        &vec![0xEF_u8; 5_000],
    );
    write_file("registry/.package-cache", b"lock\n");
    write_file("registry/.package-cache-mutate", b"mutate\n");

    home
}

/// Number of tar headers with typeflag `'1'` (archive/tar TypeHardLink) in
/// `archive`. Walks 512-byte headers and skips each entry's data blocks by
/// its octal size, so PAX extended headers (`x`/`g`) are traversed safely.
fn tar_hardlink_entry_count(archive: &Path) -> usize {
    let bytes = std::fs::read(archive).expect("read the produced registry pack");
    let mut offset = 0usize;
    let mut hardlinks = 0usize;
    while offset + 512 <= bytes.len() {
        let header = &bytes[offset..offset + 512];
        if header.iter().all(|byte| *byte == 0) {
            break; // the two zero blocks at end of archive
        }
        let typeflag = header[156];
        let size_field = std::str::from_utf8(&header[124..136])
            .unwrap_or("")
            .trim_matches(|c: char| c == '\0' || c.is_whitespace());
        let size = usize::try_from(u64::from_str_radix(size_field, 8).unwrap_or(0)).unwrap_or(0);
        if typeflag == b'1' {
            hardlinks += 1;
        }
        offset += 512 + size.div_ceil(512) * 512;
    }
    hardlinks
}

/// The `tar -tvf` lines for hardlink entries (the first column is the type
/// indicator `h`, followed by the entry's permission bits, e.g. `hrw-r--r--`
/// for a 0644 file or `hr--r--r--` for a read-only git pack), for diagnostics.
fn tar_verbose_hardlink_lines(archive: &Path) -> Vec<String> {
    let output = std::process::Command::new("tar")
        .env("LC_ALL", "C")
        .args(["-tvf"])
        .arg(archive)
        .output()
        .expect("tar -tvf the produced pack");
    assert!(output.status.success(), "tar -tvf failed: {output:?}");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with('h'))
        .map(str::to_owned)
        .collect()
}

/// Regression for the remote-gate blockage: the registry pack contained tar
/// hardlink entries (type `'1'`) that the deployed Go extractor refuses at
/// `untar.go`'s default arm, so the node never installed the registry tree
/// and never reported the `registry:<sha>` hold; the SQL grant loop then
/// skipped every queued gate (`requires <@ effective_holds` fails) and the
/// 30 s lease took the job back. The packer must dereference hard links
/// (`tar --hard-dereference`) so every packed entry is a regular file.
#[test]
fn registry_pack_dereferences_hardlinks_so_every_entry_is_regular() {
    let scratch = Scratch::new("registry-hardlink-deref");
    let cargo = hardlinked_registry_cargo_home(&scratch.0);
    let artifacts = remote::Artifacts::new(scratch.0.join("artifacts"));

    let manifest = artifacts
        .registry_manifest(&cargo, &|| false)
        .expect("the registry pack is built and published");
    assert_eq!(
        manifest.registry,
        remote::registry_sha256(&cargo).expect("the fixture tree digest"),
        "the manifest digest must bind the whole git/ + registry/ tree"
    );
    let pack_path = artifacts.path_of(&manifest.pack.digest);

    let hardlink_lines = tar_verbose_hardlink_lines(&pack_path);
    let hardlink_count = tar_hardlink_entry_count(&pack_path);
    eprintln!(
        "REGISTRY_PACK={}\nTREE_SHA={}\nHARDLINK_ENTRIES={hardlink_count}\n{}",
        pack_path.display(),
        manifest.registry,
        hardlink_lines.join("\n")
    );
    assert_eq!(
        hardlink_count,
        0,
        "the registry pack must contain no tar hardlink (type '1') entries: \
         the Go node extractor refuses them and the registry hold is never \
         acquired, so every queued gate is taken back after the lease. \
         Offending entries:\n{}",
        hardlink_lines.join("\n")
    );
}

/// The primary path's settings for a test: artifacts, results and cargo
/// home under `dir`, a lease awaited `wait`, looked at every 20 ms.
fn settings(dir: &Path, believe_reject: bool, wait: Duration) -> PrimarySettings {
    PrimarySettings {
        fallback: remote::Fallback::FallbackLocal,
        believe_reject,
        spool: remote::Spool::Shared {
            artifacts: dir.join("artifacts"),
            results: dir.join("results"),
        },
        cargo_home: cargo_home(dir),
        queue_wait: wait,
        every: Duration::from_millis(20),
        limit: Duration::from_mins(2),
    }
}

/// The two directories of a shared [`remote::Spool`]: artifacts, results.
fn shared(settings: &PrimarySettings) -> (PathBuf, PathBuf) {
    match &settings.spool {
        remote::Spool::Shared { artifacts, results } => (artifacts.clone(), results.clone()),
        remote::Spool::Bridge(bridge) => panic!("not shared: {bridge:?}"),
    }
}

/// What a node must hold for a gate of `controller` with the registry of
/// `cargo`: what the primary path requires. The `os`/`arch` keys match the
/// synthetic header-valid `bin/spawn-gate` slot that
/// `fixtures::plant_synthetic_gate_slot` plants into every fixture controller
/// (PR #559 fails closed on a gate-less pack, and the slot aggregates to
/// linux/x86_64 exactly as a real N252 controller's legacy slot does).
fn holds(controller: &Path, cargo: &Path) -> Value {
    json!({
        "registry": remote::registry_sha256(cargo).expect("the registry's digest"),
        "pg": remote::PG_MAJOR,
        "web_lock": remote::web_lock(controller).expect("read").expect("a web lock"),
        "toolchain": remote::toolchain_channel(controller).expect("read").expect("a toolchain"),
        "os": "linux",
        "arch": "x86_64",
    })
}

/// A ledger, a repository with a base and a candidate, a controller and
/// the primary path.
struct Fixture {
    ledger: Ledger,
    dir: Scratch,
    repo: PathBuf,
    base: String,
    candidate: String,
    controller: PathBuf,
    scenarios: PathBuf,
    primary: Primary,
    seed: std::cell::Cell<u8>,
    /// The request's [`PrimaryRequest::test_database`] (false unless set).
    test_database: bool,
}

impl Fixture {
    fn new(case: &str, believe_reject: bool, wait: Duration) -> Self {
        let ledger = Ledger::new(&format!("primary_{case}"));
        let dir = Scratch::new(&format!("primary-{}", case.replace('_', "-")));
        let (repo, base, candidate) = fixtures::repository(&dir.0);
        let controller = fixtures::controller(&dir.0);
        // PR #559: the pack fails closed without a gate slot; plant the same
        // synthetic header-valid x86_64 slot the broad remote tests use.
        fixtures::plant_synthetic_gate_slot(&controller);
        let primary = Primary::new(settings(&dir.0, believe_reject, wait), dir.0.join("work"));
        let scenarios = controller.join("rsi/scenarios");
        Self {
            ledger,
            dir,
            repo,
            base,
            candidate,
            controller,
            scenarios,
            primary,
            seed: std::cell::Cell::new(10),
            test_database: false,
        }
    }

    fn request(&self) -> PrimaryRequest<'_> {
        PrimaryRequest {
            task: Some(7),
            whose: "task 7".to_string(),
            priority: None,
            prefix: "gate",
            judging_id: Some("0123456789ab0123456789abcdef".to_string()),
            repo: &self.repo,
            base: &self.base,
            candidate: &self.candidate,
            scenarios: &self.scenarios,
            scenario: None,
            gate_env: &[],
            test_database: self.test_database,
            d6_border: None,
            required_labels: &[],
        }
    }

    fn results(&self) -> PathBuf {
        shared(&self.primary.settings).1
    }

    /// A node enrolled holding what the gate requires.
    fn node(&self, name: &str) -> NodeSim {
        let seed = self.seed.get();
        self.seed.set(seed + 1);
        let node = self.ledger.enroll(
            name,
            seed,
            &holds(&self.controller, &self.primary.settings.cargo_home),
        );
        NodeSim {
            store: Arc::clone(&self.ledger.store),
            node,
            seq: 0,
        }
    }

    /// The one `gate` job of the ledger.
    fn job(&self) -> spawn_postgres::RemoteJob {
        let id: String = self
            .ledger
            .admin()
            .query_one(
                "select job_id from spawn_remote_jobs where kind = 'gate' order by job_id",
                &[],
            )
            .expect("a gate job")
            .get(0);
        self.ledger
            .store
            .remote_job(&id)
            .expect("read")
            .expect("the job")
    }

    /// No task record of any kind came of the remote runs.
    fn no_task_record(&self) {
        for kind in [
            "task.gated",
            "task.halted",
            "task.aborted",
            "task.shadow_gated",
            "mission.halted",
        ] {
            assert!(self.ledger.records(kind).is_empty(), "{kind}");
        }
    }
}

/// The node's verdict the primary path believed.
fn believed(outcome: PrimaryOutcome) -> remote::Believed {
    match outcome {
        PrimaryOutcome::Believed(believed) => *believed,
        other => panic!("not believed: {other:?}"),
    }
}

fn local_why(outcome: &PrimaryOutcome) -> &str {
    match outcome {
        PrimaryOutcome::Local { why } => why,
        other => panic!("not judged locally: {other:?}"),
    }
}

/// Inert by default: unset, empty and `local` are this host's gate; an
/// unknown value is refused (and the integrator judges locally); `node`
/// needs its directories; M3b is off unless set to 1.
#[test]
fn the_primary_path_is_off_unless_node_and_refuses_what_it_does_not_know() {
    let env = |pairs: &[(&str, &str)]| {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    };
    assert_eq!(remote::primary_settings(env(&[])), Ok(None));
    assert_eq!(
        remote::primary_settings(env(&[("SPAWN_GATE_REMOTE", "")])),
        Ok(None)
    );
    assert_eq!(
        remote::primary_settings(env(&[
            ("SPAWN_GATE_REMOTE", " local "),
            ("SPAWN_GATE_REMOTE_BELIEVE_REJECT", "1"),
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
        ])),
        Ok(None),
        "M3b alone switches nothing on"
    );
    for unknown in ["nodes", "remote", "1", "NODE"] {
        let refused = remote::primary_settings(env(&[
            ("SPAWN_GATE_REMOTE", unknown),
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
            ("CARGO_HOME", "/c"),
        ]))
        .expect_err(unknown);
        assert!(refused.contains("SPAWN_GATE_REMOTE"), "{refused}");
    }
}

/// `node` needs its directories; M3b is off unless set to 1, and refused
/// when it is anything but 1 or 0.
#[test]
fn the_primary_path_on_needs_its_directories_and_m3b_is_its_own_switch() {
    let env = |pairs: &[(&str, &str)]| {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    };
    // `node` without its directories, or with relative ones.
    assert!(remote::primary_settings(env(&[("SPAWN_GATE_REMOTE", "node")])).is_err());
    assert!(
        remote::primary_settings(env(&[
            ("SPAWN_GATE_REMOTE", "node"),
            ("SPAWN_NODE_ARTIFACTS", "a"),
            ("SPAWN_NODE_RESULTS", "/r"),
            ("CARGO_HOME", "/c"),
        ]))
        .is_err()
    );
    let on = remote::primary_settings(env(&[
        ("SPAWN_GATE_REMOTE", "node"),
        ("SPAWN_NODE_ARTIFACTS", "/a"),
        ("SPAWN_NODE_RESULTS", "/r"),
        ("HOME", "/h"),
    ]))
    .expect("settings")
    .expect("on");
    assert!(!on.believe_reject, "M3a by default");
    assert_eq!(on.queue_wait, Duration::from_secs(30));
    assert_eq!(on.cargo_home, PathBuf::from("/h/.cargo"));
    assert_eq!(shared(&on), (PathBuf::from("/a"), PathBuf::from("/r")));
    let m3b = remote::primary_settings(env(&[
        ("SPAWN_GATE_REMOTE", "node"),
        ("SPAWN_GATE_REMOTE_BELIEVE_REJECT", "1"),
        ("SPAWN_REMOTE_QUEUE_WAIT_SECS", "5"),
        ("SPAWN_NODE_ARTIFACTS", "/a"),
        ("SPAWN_NODE_RESULTS", "/r"),
        ("CARGO_HOME", "/c"),
    ]))
    .expect("settings")
    .expect("on");
    assert!(m3b.believe_reject);
    assert_eq!(m3b.queue_wait, Duration::from_secs(5));
    for off in ["0", ""] {
        assert!(
            !remote::primary_settings(env(&[
                ("SPAWN_GATE_REMOTE", "node"),
                ("SPAWN_GATE_REMOTE_BELIEVE_REJECT", off),
                ("SPAWN_NODE_ARTIFACTS", "/a"),
                ("SPAWN_NODE_RESULTS", "/r"),
                ("CARGO_HOME", "/c"),
            ]))
            .expect("settings")
            .expect("on")
            .believe_reject
        );
    }
    assert!(
        remote::primary_settings(env(&[
            ("SPAWN_GATE_REMOTE", "node"),
            ("SPAWN_GATE_REMOTE_BELIEVE_REJECT", "yes"),
            ("SPAWN_NODE_ARTIFACTS", "/a"),
            ("SPAWN_NODE_RESULTS", "/r"),
            ("CARGO_HOME", "/c"),
        ]))
        .is_err()
    );
    // An integrator is made with the primary path off.
    let dir = Scratch::new("primary-off");
    let integrator = Integrator::new(
        dir.0.join("host"),
        dir.0.join("gate.sh"),
        Vec::new(),
        room_to_spare(),
        super::DEFAULT_GATES,
    );
    assert!(matches!(integrator.judge.remote, remote::Route::Here));
}

/// M3a: exit 0 `accepted` on the job's own five inputs is believed: its
/// verdict, what the node judged and where. The job published its
/// artifacts (delta, baseline, controller pack) and the registry's
/// manifest, and requires what the node holds; no strike, and nothing of
/// it is recorded for the task by this path.
#[test]
fn m3a_an_acceptance_on_the_jobs_own_inputs_is_believed() {
    let world = Fixture::new("m3a_accepts", false, Duration::from_secs(30));
    let mut node = world.node("n1");
    let results = world.results();
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_secs(30)).expect("a grant");
        let verdict = verdict_for("accepted", &grant);
        node.finish(
            &results,
            &grant,
            Some(0),
            Some(&verdict),
            "| base cache: toolchain rustc 1.95.0\n",
            |_| {},
        );
        grant
    });
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    let grant = ran.join().expect("the node");
    let remote::Believed {
        verdict,
        given,
        env,
        belief,
        job_id,
        ..
    } = believed(outcome);
    assert!(verdict.accepted);
    assert_eq!(belief, "M3a");
    assert_eq!(job_id, grant["job_id"]);
    assert_eq!(given, granted_inputs(&grant));
    assert_eq!(given["base"], world.base.as_str());
    assert_eq!(given["candidate"], world.candidate.as_str());
    assert_eq!(given["controller"], "3".repeat(40));
    assert_eq!(
        given["scenarios_sha256"].as_str(),
        super::inputs::scenarios_sha256(&world.scenarios).as_deref()
    );
    assert_eq!(env["runner"], "node:n1");
    assert_eq!(env["host"], "n252-host");
    assert_eq!(world.ledger.strikes("n1"), (0, false));
    let row = world.job();
    assert_eq!(row.kind, RemoteJobKind::Gate);
    assert_eq!(row.state(), RemoteJobState::Completed);
    assert_eq!(row.task_id, Some(7));
    assert_eq!(
        row.judging_id.as_deref(),
        Some("0123456789ab0123456789abcdef")
    );
    assert_eq!(
        row.requires,
        holds(&world.controller, &world.primary.settings.cargo_home)
    );
    // Every artifact the grant names is published, whole.
    let roles: Vec<&str> = grant["spec"]["artifact_urls"]
        .as_array()
        .expect("artifacts")
        .iter()
        .map(|url| url["role"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        roles,
        ["delta_bundle", "baseline_bundle", "controller_pack"]
    );
    let artifacts = remote::Artifacts::new(shared(&world.primary.settings).0);
    for url in grant["spec"]["artifact_urls"].as_array().expect("urls") {
        let digest = spawn_cas::Digest::parse(url["digest"].as_str().unwrap()).expect("a digest");
        let bytes = std::fs::read(artifacts.path_of(&digest)).expect("published");
        spawn_cas::verify_reader(&mut bytes.as_slice(), &digest).expect("whole");
    }
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(
            shared(&world.primary.settings)
                .0
                .join(remote::REGISTRY_MANIFEST),
        )
        .expect("the registry's manifest"),
    )
    .expect("json");
    assert_eq!(manifest["registry"], row.requires["registry"]);
    // The grant's environment names no database.
    assert!(!grant["spec"]["env"].to_string().contains("postgres"));
    world.no_task_record();
    assert!(world.ledger.records("remote_job.host_fault").is_empty());
}

/// A node's run gets the whole run budget from its lease: a job that
/// waited most of its queue wait is not cut off sooner for it (the time
/// in the queue is the queue wait's, never the run's).
#[test]
fn the_queue_wait_never_eats_a_nodes_run_budget() {
    let mut world = Fixture::new("budget_from_lease", false, Duration::from_secs(30));
    let tight = PrimarySettings {
        queue_wait: Duration::from_secs(3),
        limit: Duration::from_secs(2),
        ..world.primary.settings.clone()
    };
    world.primary = Primary::new(tight, world.dir.0.join("work-tight"));
    let mut node = world.node("n1");
    let results = world.results();
    let ran = std::thread::spawn(move || {
        // Leased after 1.5 s in the queue, done 1.2 s later: 2.7 s after
        // the job was queued, past the 2 s budget counted from then.
        std::thread::sleep(Duration::from_millis(1500));
        let grant = node.lease(Duration::from_secs(10)).expect("a grant");
        std::thread::sleep(Duration::from_millis(1200));
        let verdict = verdict_for("accepted", &grant);
        node.finish(&results, &grant, Some(0), Some(&verdict), "| ok\n", |_| {});
    });
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    ran.join().expect("the node");
    let remote::Believed { verdict, .. } = believed(outcome);
    assert!(verdict.accepted);
}

/// M3a: exit 0 `rejected` on the job's own inputs is a valid run (no
/// strike, no fault on the ledger), judged again here; nothing recorded.
/// M3b (`SPAWN_GATE_REMOTE_BELIEVE_REJECT=1`): the same rejection is
/// believed.
#[test]
fn m3a_judges_a_rejection_again_here_and_m3b_believes_it() {
    for believe_reject in [false, true] {
        let case = if believe_reject {
            "m3b_rejects"
        } else {
            "m3a_rejects"
        };
        let world = Fixture::new(case, believe_reject, Duration::from_secs(30));
        let mut node = world.node("n1");
        let results = world.results();
        let ran = std::thread::spawn(move || {
            let grant = node.lease(Duration::from_secs(30)).expect("a grant");
            let verdict = verdict_for("rejected", &grant);
            node.finish(&results, &grant, Some(0), Some(&verdict), "| no\n", |_| {});
        });
        let outcome = world
            .primary
            .judge(&world.ledger.store, &world.request(), &|| false);
        ran.join().expect("the node");
        if believe_reject {
            let remote::Believed {
                verdict, belief, ..
            } = believed(outcome);
            assert!(!verdict.accepted);
            assert_eq!(belief, "M3b");
        } else {
            let why = local_why(&outcome);
            assert!(why.contains("M3a"), "{why}");
            assert!(why.contains("valid run"), "{why}");
        }
        assert_eq!(world.ledger.strikes("n1"), (0, false), "{case}");
        assert_eq!(world.job().state(), RemoteJobState::Completed, "{case}");
        assert!(world.job().excluded_nodes.is_empty(), "{case}");
        assert!(world.ledger.records("remote_job.host_fault").is_empty());
        world.no_task_record();
    }
}

/// A node's valid-looking run for [`valid_run_on_two_strikes`]: exit 0,
/// a verdict `stated` with `reason`, its `stdout`, self-fenced or not, on a
/// node whose `(strikes, degraded)` are `start` once it holds its lease,
/// judged with `test_database` as given.
struct ValidRun {
    case: &'static str,
    believe_reject: bool,
    stated: &'static str,
    reason: &'static str,
    stdout: &'static str,
    self_fenced: bool,
    start: (i32, bool),
    test_database: bool,
}

impl ValidRun {
    fn new(case: &'static str, believe_reject: bool, stated: &'static str) -> Self {
        Self {
            case,
            believe_reject,
            stated,
            reason: "r",
            stdout: "| no\n",
            self_fenced: false,
            start: (2, false),
            test_database: false,
        }
    }
}

/// What gate.sh prints when check-tests.sh fails on the candidate with
/// only test-database connection errors (no failure of the work's).
const DB_ONLY_STDOUT: &str = "| == regression: check-tests.sh must still pass\n\
     | FAILED api::tests::one: error connecting to server: Connection refused (os error 111)\n\
     | stage gate rejected 1200ms regression: check-tests.sh must still pass\n";

/// The same failure, with a failure of the work's beside it.
const WORK_STDOUT: &str = "| == regression: check-tests.sh must still pass\n\
     | FAILED api::tests::one: error connecting to server: Connection refused (os error 111)\n\
     | FAILED api::tests::two: assertion `left == right` failed: the landing moved main\n\
     | stage gate rejected 1200ms regression: check-tests.sh must still pass\n";

/// A node (2 strikes, `degraded` as `run.start` says, set once it holds
/// its lease) finishes the primary path's job as `run` says: the outcome, the
/// node's strikes and `degraded` after it, and the job's row.
fn valid_run_on_two_strikes(
    run: &ValidRun,
) -> (PrimaryOutcome, (i32, bool), spawn_postgres::RemoteJob) {
    let mut world = Fixture::new(run.case, run.believe_reject, Duration::from_secs(30));
    world.test_database = run.test_database;
    let mut node = world.node("n1");
    let results = world.results();
    let mut admin = world.ledger.admin();
    let (stated, reason, stdout, self_fenced, (strikes, degraded)) = (
        run.stated,
        run.reason,
        run.stdout,
        run.self_fenced,
        run.start,
    );
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_secs(30)).expect("a grant");
        admin
            .execute(
                "update spawn_node_state set host_fault_strikes = $1, degraded = $2
                  where name = 'n1'",
                &[&strikes, &degraded],
            )
            .expect("two strikes");
        let given = granted_inputs(&grant);
        let verdict = json!({"v": 1, "verdict": stated, "reason": reason,
                             "base": given["base"], "candidate": given["candidate"]})
        .to_string();
        node.finish(&results, &grant, Some(0), Some(&verdict), stdout, |meta| {
            meta.self_fenced = self_fenced;
        });
    });
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    ran.join().expect("the node");
    (outcome, world.ledger.strikes("n1"), world.job())
}

/// Any valid run puts a node's strikes back to 0 (`spawn_remote_job_valid`):
/// an M3a acceptance, an M3a rejection judged again here, an M3b believed
/// rejection; a degraded node stays degraded (only an undrain clears it).
/// A self-fenced run (no verdict) leaves the strikes as they were.
#[test]
fn a_valid_run_resets_the_nodes_strikes_and_a_self_fenced_one_does_not() {
    // (a) M3a: an acceptance, believed.
    let (outcome, strikes, row) =
        valid_run_on_two_strikes(&ValidRun::new("valid_m3a_accepts", false, "accepted"));
    assert_eq!(believed(outcome).belief, "M3a");
    assert_eq!(strikes, (0, false), "an M3a acceptance resets the strikes");
    assert_eq!(row.state(), RemoteJobState::Completed);
    assert_eq!(
        row.lease_epoch, 2,
        "the completion is judged: its epoch moved"
    );
    // (b) M3a: a rejection, a valid run judged again here.
    let (outcome, strikes, _) =
        valid_run_on_two_strikes(&ValidRun::new("valid_m3a_rejects", false, "rejected"));
    assert!(local_why(&outcome).contains("valid run"));
    assert_eq!(
        strikes,
        (0, false),
        "an M3a valid rejection resets the strikes"
    );
    // (c) M3b: a rejection, believed.
    let (outcome, strikes, _) =
        valid_run_on_two_strikes(&ValidRun::new("valid_m3b_rejects", true, "rejected"));
    let believed_rejection = believed(outcome);
    assert_eq!(believed_rejection.belief, "M3b");
    assert!(!believed_rejection.verdict.accepted);
    assert_eq!(
        strikes,
        (0, false),
        "an M3b believed rejection resets the strikes"
    );
    // A degraded node: its strikes go, `degraded` stays.
    let (outcome, strikes, _) = valid_run_on_two_strikes(&ValidRun {
        start: (2, true),
        ..ValidRun::new("valid_degraded", true, "accepted")
    });
    assert!(believed(outcome).verdict.accepted);
    assert_eq!(strikes, (0, true), "only an undrain clears degraded");
    // Self-fenced: no verdict, nothing reset.
    let (outcome, strikes, row) = valid_run_on_two_strikes(&ValidRun {
        self_fenced: true,
        ..ValidRun::new("valid_self_fenced", false, "accepted")
    });
    local_why(&outcome);
    assert_eq!(strikes, (2, false), "a self-fenced run resets nothing");
    assert_eq!(row.lease_epoch, 1, "nothing judged it");
}

/// A rejection on a test database naming only its connection errors may
/// be the node's own test server crashing: no valid run, so under M3a and
/// M3b alike the node keeps its 2 strikes and the job its epoch (neither
/// struck nor reset). The same rejection with a failure of the work's, or
/// on a gate without a test database, is a valid run: strikes back to 0.
#[test]
fn a_rejection_naming_only_test_database_errors_resets_no_strikes() {
    for believe_reject in [false, true] {
        let db_only = |case, stdout, test_database| ValidRun {
            reason: crate::integrate::host::CHECK_TESTS_REGRESSION,
            stdout,
            test_database,
            ..ValidRun::new(case, believe_reject, "rejected")
        };
        let (cases, rule) = if believe_reject {
            (["db_only_m3b", "work_m3b", "no_db_m3b"], "M3b")
        } else {
            (["db_only_m3a", "work_m3a", "no_db_m3a"], "M3a")
        };
        let (_, strikes, row) = valid_run_on_two_strikes(&db_only(cases[0], DB_ONLY_STDOUT, true));
        assert_eq!(strikes, (2, false), "{rule}: a DB-error-only rejection");
        assert_eq!(row.lease_epoch, 1, "{rule}: the completion is not judged");
        assert_eq!(row.state(), RemoteJobState::Completed);
        let (_, strikes, row) = valid_run_on_two_strikes(&db_only(cases[1], WORK_STDOUT, true));
        assert_eq!(strikes, (0, false), "{rule}: a failure of the work's");
        assert_eq!(row.lease_epoch, 2);
        let (_, strikes, _) = valid_run_on_two_strikes(&db_only(cases[2], DB_ONLY_STDOUT, false));
        assert_eq!(strikes, (0, false), "{rule}: no test database, a valid run");
    }
}

/// A verdict on other commits or inputs is the node's fault: struck,
/// excluded, and the job goes to another node, whose verdict on the
/// job's own inputs is believed.
#[test]
fn unequal_inputs_strike_and_the_job_goes_to_another_node() {
    let world = Fixture::new("unequal", false, Duration::from_secs(30));
    let mut first = world.node("na");
    let mut second = world.node("nb");
    let results = world.results();
    let ran = std::thread::spawn(move || {
        let grant = first.lease(Duration::from_secs(30)).expect("a grant");
        let given = granted_inputs(&grant);
        let other =
            fixtures::verdict_on("accepted", given["base"].as_str().unwrap(), &"9".repeat(40));
        first.finish(&results, &grant, Some(0), Some(&other), "", |_| {});
        let again = second
            .lease(Duration::from_secs(30))
            .expect("granted again");
        assert_eq!(again["job_id"], grant["job_id"]);
        let verdict = verdict_for("accepted", &again);
        second.finish(&results, &again, Some(0), Some(&verdict), "", |_| {});
        // The first node is never granted it again.
        assert!(first.beat().is_empty());
    });
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    ran.join().expect("the nodes");
    let env = believed(outcome).env;
    assert_eq!(env["runner"], "node:nb");
    assert_eq!(world.ledger.strikes("na"), (1, false));
    assert_eq!(world.ledger.strikes("nb"), (0, false));
    let row = world.job();
    assert_eq!(row.fault_nodes.len(), 1);
    assert_eq!(row.excluded_nodes, row.fault_nodes);
    let faults = world.ledger.records("remote_job.host_fault");
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0]["evidence"], "unequal_inputs");
    assert_eq!(faults[0]["next"], "queued");
    world.no_task_record();
}

/// Section 6.2, row by row, through the primary path on the ledger: where
/// the job goes, the node's strikes, and that the task is judged here and
/// never charged an abort, a host fault or a `no_room` (no task record at
/// all). A job sent to another node with none to take it is taken back
/// once its wait is over (the only node is excluded from it).
#[test]
#[allow(clippy::type_complexity, clippy::too_many_lines)]
fn every_fault_row_is_settled_on_the_ledger_and_judged_here() {
    let world = Fixture::new("fault_rows", false, Duration::from_millis(400));
    let red = r#"{"v":1,"host_fault":true,"on":"main","scenario":"check-tests.sh","runs":"1, 1","failures":[{"test":"a::b","message":"m"}]}"#;
    let cannot = r#"{"v":1,"cannot_judge":true,"scenario":"t029.sh","reason":"no user scopes"}"#;
    let disk =
        r#"{"v":1,"no_room":true,"free_kb":10,"min_gb":8,"tmpdir":"/data01/spawn-node/w/0/t"}"#;
    let base =
        r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"base","runs":"2","reason":"r"}"#;
    let pair = "| check-x.sh exited 1, then 0 on the base: a harness error, not a verdict; \
                the gate aborts\n| stage gate aborted 12ms base: check-x.sh again \
                (unsolved needs two runs that agree)\n";
    // (row, exit, verdict file, stdout, tweak, strikes after, the job's
    // last fault's `next`, its state at the end)
    let rows: Vec<(
        &str,
        Option<i64>,
        Option<&str>,
        &str,
        Box<dyn FnOnce(&mut ResultMeta) + Send>,
        i32,
        Option<&str>,
        RemoteJobState,
    )> = vec![
        (
            "cannot_judge",
            Some(6),
            Some(cannot),
            "",
            Box::new(|_| {}),
            0,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "main_red",
            Some(6),
            Some(red),
            "",
            Box::new(|_| {}),
            0,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "host_fault",
            Some(6),
            Some(base),
            "",
            Box::new(|_| {}),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "aborted",
            Some(2),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "aborted",
            Some(3),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "base_disagrees",
            Some(4),
            None,
            pair,
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "aborted",
            Some(4),
            None,
            "| nothing\n",
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "no_room",
            Some(5),
            Some(disk),
            "",
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        // NB9: exit 5 without its fact, nothing measured here.
        (
            "aborted",
            Some(5),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "aborted",
            Some(6),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "wrapper_error",
            None,
            None,
            "",
            Box::new(|meta| meta.wrapper_error = Some("digest_mismatch".into())),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "signal",
            None,
            None,
            "",
            Box::new(|meta| meta.signal = Some(Signal::Number(9))),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "signal",
            Some(137),
            None,
            "",
            Box::new(|_| {}),
            1,
            Some("queued"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "timed_out",
            None,
            None,
            "",
            Box::new(|meta| meta.timed_out = true),
            1,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        (
            "unread_version",
            Some(0),
            Some(r#"{"v":2,"verdict":"accepted"}"#),
            "",
            Box::new(|_| {}),
            0,
            Some("fallback_local"),
            RemoteJobState::FallbackLocal,
        ),
        // A self-fenced run is judged by nothing: the row stays, no strike.
        (
            "self_fenced",
            Some(0),
            Some("ACCEPTED"),
            "",
            Box::new(|meta| meta.self_fenced = true),
            0,
            None,
            RemoteJobState::Completed,
        ),
    ];
    for (index, (evidence, exit, fact, stdout, tweak, strikes, next, state)) in
        rows.into_iter().enumerate()
    {
        let name = format!("row{index}");
        let mut node = world.node(&name);
        let results = world.results();
        let fact = fact.map(str::to_string);
        let stdout = stdout.to_string();
        let ran = std::thread::spawn(move || {
            let grant = node.lease(Duration::from_secs(30)).expect("a grant");
            let verdict = fact.map(|fact| {
                if fact == "ACCEPTED" {
                    verdict_for("accepted", &grant)
                } else {
                    fact
                }
            });
            node.finish(&results, &grant, exit, verdict.as_deref(), &stdout, tweak);
            grant["job_id"].as_str().unwrap().to_string()
        });
        let outcome = world
            .primary
            .judge(&world.ledger.store, &world.request(), &|| false);
        let job = ran.join().expect("the node");
        let why = local_why(&outcome).to_string();
        let row = world
            .ledger
            .store
            .remote_job(&job)
            .expect("read")
            .expect("the job");
        assert_eq!(row.state(), state, "{name} {evidence}: {why}");
        assert_eq!(
            world.ledger.strikes(&name),
            (strikes, false),
            "{name} {evidence}"
        );
        let faults: Vec<Value> = world
            .ledger
            .records("remote_job.host_fault")
            .into_iter()
            .filter(|fault| fault["job_id"] == job.as_str())
            .collect();
        match next {
            Some(next) => {
                assert_eq!(faults.len(), 1, "{name} {evidence}: {faults:?}");
                assert_eq!(faults[0]["evidence"], evidence, "{name}");
                assert_eq!(faults[0]["next"], next, "{name}");
                assert_eq!(faults[0]["strike"], strikes == 1, "{name}");
                assert!(faults[0].get("judging").is_none(), "F11: {name}");
            }
            None => assert!(faults.is_empty(), "{name} {evidence}: {faults:?}"),
        }
        if evidence == "aborted" && exit == Some(5) {
            assert!(!why.contains("measured"), "NB9: {why}");
        }
    }
    world.no_task_record();
}

/// Poison pill: a job that faults on two nodes is the cause; the first
/// node's strike is given back and the task is judged here.
#[test]
fn a_poison_pill_gives_the_first_node_its_strike_back_and_is_judged_here() {
    let world = Fixture::new("poison", false, Duration::from_secs(30));
    let mut first = world.node("na");
    let mut second = world.node("nb");
    let results = world.results();
    let ran = std::thread::spawn(move || {
        let grant = first.lease(Duration::from_secs(30)).expect("a grant");
        first.finish(&results, &grant, Some(2), None, "", |_| {});
        let again = second
            .lease(Duration::from_secs(30))
            .expect("granted again");
        second.finish(&results, &again, Some(137), None, "", |_| {});
    });
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    ran.join().expect("the nodes");
    local_why(&outcome);
    assert_eq!(world.ledger.strikes("na"), (0, false));
    assert_eq!(world.ledger.strikes("nb"), (0, false));
    let row = world.job();
    assert_eq!(row.state(), RemoteJobState::FallbackLocal);
    assert_eq!(row.fault_nodes.len(), 2);
    let faults = world.ledger.records("remote_job.host_fault");
    assert_eq!(faults.last().unwrap()["poison"], true);
    world.no_task_record();
}

/// No node leases the job within its wait: the primary takes it back (the
/// fenced compare-and-set wins) and the task is judged here, after the
/// whole wait and not before.
#[test]
fn a_job_no_node_leases_in_its_wait_is_taken_back_and_judged_here() {
    let world = Fixture::new("no_lease", false, Duration::from_millis(800));
    let started = Instant::now();
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    assert!(started.elapsed() >= Duration::from_millis(800));
    let why = local_why(&outcome);
    assert!(why.contains("taken back"), "{why}");
    let row = world.job();
    assert_eq!(row.state(), RemoteJobState::FallbackLocal);
    // A node beating afterwards is granted nothing.
    let mut late = world.node("late");
    assert!(late.beat().is_empty());
    world.no_task_record();
    // The default wait is 30 s.
    assert_eq!(remote::queue_wait(None), Duration::from_secs(30));
}

/// A candidate that is its base (an owner's judging of a commit already
/// on main) is published without a delta bundle: the baseline brings the
/// node the candidate, and the job queues.
#[test]
fn a_candidate_that_is_its_base_publishes_without_a_delta() {
    use spawn_core::node_proto::grant::ArtifactRole;
    let mut world = Fixture::new("no_delta", false, Duration::ZERO);
    world.candidate.clone_from(&world.base);
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    let roles: Vec<ArtifactRole> = job.artifacts.iter().map(|url| url.role).collect();
    assert_eq!(
        roles,
        [ArtifactRole::BaselineBundle, ArtifactRole::ControllerPack]
    );
    assert_eq!(job.inputs["candidate"], world.base.as_str());
    let job_id = remote::enqueue(&world.ledger.store, &job).expect("queued");
    let row = world
        .ledger
        .store
        .remote_job(&job_id)
        .expect("read")
        .expect("the job");
    assert_eq!(row.state(), RemoteJobState::Queued);
}

/// The take-back races a node's grant: the node wins, so the take-back
/// fails ([`Look::Raced`], never a local judging) and the primary waits
/// for the node's result, which it believes.
#[test]
fn a_take_back_that_loses_to_a_lease_waits_for_the_nodes_result() {
    let world = Fixture::new("race", false, Duration::ZERO);
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    let job_id = remote::enqueue(&world.ledger.store, &job).expect("queued");
    // The integrator read it queued, past its wait ...
    let stale = world
        .ledger
        .store
        .remote_job(&job_id)
        .expect("read")
        .expect("the job");
    assert_eq!(stale.state(), RemoteJobState::Queued);
    // ... and a node was granted it before the take-back.
    let mut node = world.node("n1");
    let grant = node.beat().into_iter().next().expect("a grant");
    assert_eq!(
        remote::look(&world.ledger.store, &stale, Instant::now(), Duration::ZERO),
        Ok(Look::Raced)
    );
    let row = world.job();
    assert_eq!(row.state(), RemoteJobState::Leased);
    // Its result is waited for, whatever the queue wait.
    let results = world.results();
    let ran = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        let verdict = verdict_for("accepted", &grant);
        node.finish(&results, &grant, Some(0), Some(&verdict), "", |_| {});
    });
    let outcome = follow(&world, &job);
    ran.join().expect("the node");
    assert!(
        matches!(&outcome, PrimaryOutcome::Believed(believed) if believed.verdict.accepted),
        "{outcome:?}"
    );
}

fn follow(world: &Fixture, job: &GateJob) -> PrimaryOutcome {
    world.primary.follow(
        &world.ledger.store,
        "task 7",
        &job.job_id,
        &job.inputs,
        false,
        &|| false,
    )
}

/// An owner's urgent landing stops the judging while it waits: a queued
/// job is taken back (no node runs it for nothing), a leased one is left
/// to its node and its result never read.
#[test]
fn a_judging_stopped_while_it_waits_takes_its_queued_job_back() {
    let world = Fixture::new("stopped", false, Duration::from_secs(30));
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    remote::enqueue(&world.ledger.store, &job).expect("queued");
    let since = Instant::now();
    let stop = || since.elapsed() > Duration::from_millis(200);
    let outcome = world.primary.follow(
        &world.ledger.store,
        "task 7",
        &job.job_id,
        &job.inputs,
        false,
        &stop,
    );
    assert!(matches!(outcome, PrimaryOutcome::Stopped), "{outcome:?}");
    assert!(
        since.elapsed() < Duration::from_secs(10),
        "not the whole wait"
    );
    assert_eq!(world.job().state(), RemoteJobState::FallbackLocal);

    let leased = Fixture::new("stopped_leased", false, Duration::from_secs(30));
    let job = leased
        .primary
        .publish(&leased.request(), &|| false)
        .expect("published");
    remote::enqueue(&leased.ledger.store, &job).expect("queued");
    let mut node = leased.node("n1");
    assert_eq!(node.beat().len(), 1);
    let since = Instant::now();
    let stop = || since.elapsed() > Duration::from_millis(200);
    let outcome = leased.primary.follow(
        &leased.ledger.store,
        "task 7",
        &job.job_id,
        &job.inputs,
        false,
        &stop,
    );
    assert!(matches!(outcome, PrimaryOutcome::Stopped), "{outcome:?}");
    assert_eq!(leased.job().state(), RemoteJobState::Leased);
    leased.no_task_record();
}

/// A lease the sweep fences back to the queue gets a whole wait again,
/// and goes to another node.
#[test]
fn a_lease_fenced_back_to_the_queue_is_waited_for_again() {
    let world = Fixture::new("fenced", false, Duration::from_millis(1500));
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    remote::enqueue(&world.ledger.store, &job).expect("queued");
    let mut first = world.node("na");
    assert_eq!(first.beat().len(), 1);
    let mut second = world.node("nb");
    let results = world.results();
    let admin = world.ledger.admin();
    let id = job.job_id.clone();
    let ran = std::thread::spawn(move || {
        let mut admin = admin;
        std::thread::sleep(Duration::from_millis(400));
        // Fenced back to the queue (as the sweep does a silent lease).
        admin
            .execute(
                "update spawn_remote_jobs set state = 'queued', lease_epoch = lease_epoch + 1,
                        node_id = null, boot_id = null, lease_expires_ms = null,
                        grace_until_ms = null, grant_seq = null
                  where job_id = $1",
                &[&id],
            )
            .expect("fenced");
        std::thread::sleep(Duration::from_millis(700));
        let grant = second.lease(Duration::from_secs(30)).expect("a grant");
        let verdict = verdict_for("accepted", &grant);
        second.finish(&results, &grant, Some(0), Some(&verdict), "", |_| {});
    });
    let outcome = follow(&world, &job);
    ran.join().expect("the node");
    let env = believed(outcome).env;
    assert_eq!(env["runner"], "node:nb");
}

/// A queued `gate` job a predecessor left is taken back at the first pass
/// of an integrator with the primary path on; never by one with it off.
#[test]
fn a_predecessors_queued_gate_job_is_taken_back_at_the_first_pass() {
    let world = Fixture::new("orphans", false, Duration::from_secs(30));
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    let id = remote::enqueue(&world.ledger.store, &job).expect("queued");
    let off = Integrator::new(
        world.dir.0.join("host-off"),
        world.dir.0.join("gate.sh"),
        Vec::new(),
        room_to_spare(),
        super::DEFAULT_GATES,
    );
    off.pass_on(&world.ledger.store).expect("a pass");
    assert_eq!(world.job().state(), RemoteJobState::Queued);
    let on = Integrator::new(
        world.dir.0.join("host"),
        world.dir.0.join("gate.sh"),
        Vec::new(),
        room_to_spare(),
        super::DEFAULT_GATES,
    )
    .with_remote_primary(
        settings(&world.dir.0, false, Duration::from_secs(30)),
        world.dir.0.join("work-on"),
    );
    on.pass_on(&world.ledger.store).expect("a pass");
    let row = world
        .ledger
        .store
        .remote_job(&id)
        .expect("read")
        .expect("the job");
    assert_eq!(row.state(), RemoteJobState::FallbackLocal);
    // Once: a job queued later is this integrator's own business.
    let later = remote::enqueue(
        &world.ledger.store,
        &world
            .primary
            .publish(&world.request(), &|| false)
            .expect("published"),
    )
    .expect("queued");
    on.pass_on(&world.ledger.store).expect("the next pass");
    assert_eq!(
        world
            .ledger
            .store
            .remote_job(&later)
            .expect("read")
            .expect("the job")
            .state(),
        RemoteJobState::Queued
    );
    assert_eq!(
        remote::next_for(RemoteJobKind::Gate, FaultNext::FallbackLocal),
        FaultNext::FallbackLocal
    );
}

// ---------------------------------------------------------------------
// End to end: the integrator's pass, a mission, a task and its work.
// ---------------------------------------------------------------------

/// The checks before a gate with their defaults, on a host with room to
/// spare.
fn room_to_spare() -> crate::gate::Room {
    crate::gate::Room::from_env(|_| None).measured_by(
        |_| Some(u64::MAX),
        || Some(u64::MAX),
        |_| Ok(()),
    )
}

/// A local stub gate that notes each run in `runs` beside it and gives
/// `verdict`.
fn noting_gate(verdict: &str) -> String {
    format!(
        "echo ran >>\"$(dirname \"$0\")/runs\"\n\
         printf '{{\"verdict\":\"{verdict}\",\"reason\":\"stub\"}}\\n' >\"$SPAWN_GATE_VERDICT\"\n"
    )
}

/// A source with one commit on main, a controller whose scenarios are the
/// mission's gate directory, a reported task with its work pushed, and an
/// integrator judging with `gate` here and, when `remote` is given, on a
/// node first.
struct World {
    ledger: Ledger,
    dir: Scratch,
    source: String,
    controller: PathBuf,
    cargo: PathBuf,
    results: PathBuf,
    integrator: Integrator,
    mission: i64,
    task: i64,
    seed: std::cell::Cell<u8>,
}

impl World {
    fn new(case: &str, gate: &str, remote: Option<(bool, Duration)>) -> Self {
        Self::build(case, gate, |integrator, settings, work| match remote {
            Some((believe_reject, wait)) => integrator.with_remote_primary(
                PrimarySettings {
                    believe_reject,
                    queue_wait: wait,
                    ..settings
                },
                work,
            ),
            None => integrator,
        })
    }

    /// A world whose integrator `configure` sets up from the one `new`
    /// makes, the test's primary settings and the primary path's work
    /// directory.
    fn build(
        case: &str,
        gate: &str,
        configure: impl FnOnce(Integrator, PrimarySettings, PathBuf) -> Integrator,
    ) -> Self {
        let git = crate::sources::test_git;
        let ledger = Ledger::new(&format!("primary_e2e_{case}"));
        let dir = Scratch::new(&format!("primary-e2e-{}", case.replace('_', "-")));
        let seed = dir.0.join("seed");
        std::fs::create_dir_all(&seed).expect("seed");
        let seed_path = seed.to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
        std::fs::write(seed.join("README.md"), "base\n").expect("write");
        super::tests::commit_in(&seed_path, "base");
        let source = dir.0.join("source.git").to_string_lossy().to_string();
        git(&["clone", "-q", "--bare", &seed_path, &source]).expect("bare source");
        let controller = fixtures::controller(&dir.0);
        // PR #559 fail-closed gate verification: the e2e controller needs the
        // synthetic x86_64 slot so its publish packs and the simulated nodes
        // (whose `holds()` include linux/x86_64) are eligible.
        fixtures::plant_synthetic_gate_slot(&controller);
        let scenarios = controller.join("rsi/scenarios");
        let gate_path = dir.0.join("gate.sh");
        std::fs::write(&gate_path, gate).expect("gate");
        let path_env = std::env::var("PATH")
            .map(|path| vec![("PATH".to_string(), path)])
            .unwrap_or_default();
        let settings = settings(&dir.0, false, Duration::from_secs(30));
        let (cargo, results) = (settings.cargo_home.clone(), shared(&settings).1);
        let integrator = configure(
            Integrator::new(
                dir.0.join("host"),
                gate_path,
                path_env,
                room_to_spare(),
                super::DEFAULT_GATES,
            ),
            settings,
            dir.0.join("host/.remote-node"),
        );
        let store = &ledger.store;
        let mission = store
            .mission_add("gated", &json!([source]), "human")
            .expect("add");
        store
            .mission_configure(
                mission,
                Some(&scenarios.to_string_lossy()),
                "gate",
                None,
                None,
                &[],
            )
            .expect("configure");
        let task = store
            .task_assign(mission, "ephemeral", "w", "brief", "default")
            .expect("assign");
        store.task_delivered(task, 1).expect("delivered");
        assert!(store.task_reported(task, "done").expect("reported"));
        let world = Self {
            ledger,
            dir,
            source,
            controller,
            cargo,
            results,
            integrator,
            mission,
            task,
            seed: std::cell::Cell::new(40),
        };
        world.push_work();
        world
    }

    fn agent(&self) -> String {
        let board = self.ledger.store.mission_board(50).expect("board");
        board["missions"]
            .as_array()
            .expect("missions")
            .iter()
            .find(|mission| mission["id"] == self.mission)
            .and_then(|mission| mission["tasks"].as_array())
            .and_then(|tasks| tasks.iter().find(|task| task["id"] == self.task))
            .and_then(|task| task["agent_id"].as_str())
            .expect("the task's agent")
            .to_string()
    }

    fn push_work(&self) {
        let git = crate::sources::test_git;
        let clone = self.dir.0.join("agent");
        let clone_path = clone.to_string_lossy().to_string();
        git(&["clone", "-q", &self.source, &clone_path]).expect("clone");
        std::fs::write(clone.join("work.txt"), "work\n").expect("write");
        super::tests::commit_in(&clone_path, "work");
        git(&[
            "-C",
            &clone_path,
            "push",
            "-q",
            "origin",
            &format!("HEAD:refs/heads/spawn/{}", self.agent()),
        ])
        .expect("push the agent's branch");
    }

    fn node(&self, name: &str) -> NodeSim {
        let seed = self.seed.get();
        self.seed.set(seed + 1);
        let node = self
            .ledger
            .enroll(name, seed, &holds(&self.controller, &self.cargo));
        NodeSim {
            store: Arc::clone(&self.ledger.store),
            node,
            seq: 0,
        }
    }

    /// One pass and the judgings it started, to their records.
    fn pass(&self) {
        self.integrator.pass_on(&self.ledger.store).expect("a pass");
        self.integrator.settle();
    }

    fn local_runs(&self) -> usize {
        std::fs::read_to_string(self.dir.0.join("runs")).map_or(0, |runs| runs.lines().count())
    }

    fn gated(&self) -> Vec<Value> {
        self.ledger.records("task.gated")
    }

    /// The mission's counts toward its halts: aborts, rejections and host
    /// faults in a row.
    fn counts(&self) -> (i32, i32, i32) {
        let row = self
            .ledger
            .admin()
            .query_one(
                "select gate_aborts, gate_rejections, gate_host_faults
                   from mission_missions where id = $1",
                &[&self.mission],
            )
            .expect("the mission");
        (row.get(0), row.get(1), row.get(2))
    }

    fn gate_jobs(&self) -> Vec<(String, String)> {
        self.ledger
            .admin()
            .query(
                "select job_id, state from spawn_remote_jobs where kind = 'gate' order by job_id",
                &[],
            )
            .expect("jobs")
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    }
}

/// A node that accepts the job it is granted, on its own inputs.
fn accepting(
    mut node: NodeSim,
    results: PathBuf,
    word: &'static str,
) -> std::thread::JoinHandle<Value> {
    std::thread::spawn(move || {
        let grant = node.lease(Duration::from_mins(1)).expect("a grant");
        let verdict = verdict_for(word, &grant);
        node.finish(
            &results,
            &grant,
            Some(0),
            Some(&verdict),
            "| node gate\n",
            |_| {},
        );
        grant
    })
}

/// Off (the default): the pass judges on this host exactly as before and
/// queues nothing for a node.
#[test]
fn off_the_pass_judges_here_and_queues_nothing() {
    let world = World::new("off", &noting_gate("accepted"), None);
    world.pass();
    assert_eq!(world.local_runs(), 1);
    let gated = world.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "accepted");
    assert_eq!(gated[0]["env"]["runner"], Value::Null);
    assert!(world.gate_jobs().is_empty());
    assert_eq!(world.ledger.records("task.landed").len(), 1);
}

/// M3a end to end: the node's acceptance is the task's verdict (no local
/// gate runs), recorded with what the node judged and where, and the task
/// lands.
#[test]
fn m3a_the_nodes_acceptance_is_the_tasks_verdict_and_it_lands() {
    let world = World::new(
        "m3a_lands",
        &noting_gate("rejected"),
        Some((false, Duration::from_secs(30))),
    );
    let node = accepting(world.node("n1"), world.results.clone(), "accepted");
    world.pass();
    let grant = node.join().expect("the node");
    assert_eq!(world.local_runs(), 0, "no local gate");
    let gated = world.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "accepted");
    assert_eq!(gated[0]["env"]["runner"], "node:n1");
    assert_eq!(gated[0]["inputs"], granted_inputs(&grant));
    assert_eq!(gated[0]["candidate"], granted_inputs(&grant)["candidate"]);
    assert_eq!(world.ledger.records("task.landed").len(), 1);
    assert_eq!(world.ledger.strikes("n1"), (0, false));
    assert_eq!(world.counts(), (0, 0, 0));
    // The job names its judging `judging_id` (F11) and the task.
    let row = world
        .ledger
        .store
        .remote_job(grant["job_id"].as_str().unwrap())
        .expect("read")
        .expect("the job");
    assert_eq!(row.task_id, Some(world.task));
    assert_eq!(row.judging_id.as_deref(), gated[0]["judging"].as_str());
}

/// M3a end to end: the node's rejection is judged again here (the local
/// gate accepts: the task's only verdict is that one); M3b believes it
/// (no local gate, the task rejected).
#[test]
fn a_nodes_rejection_is_judged_again_under_m3a_and_believed_under_m3b() {
    let m3a = World::new(
        "m3a_rejudges",
        &noting_gate("accepted"),
        Some((false, Duration::from_secs(30))),
    );
    let node = accepting(m3a.node("n1"), m3a.results.clone(), "rejected");
    m3a.pass();
    node.join().expect("the node");
    assert_eq!(m3a.local_runs(), 1);
    let gated = m3a.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "accepted");
    assert_eq!(gated[0]["env"]["runner"], Value::Null, "judged here");
    assert_eq!(m3a.ledger.strikes("n1"), (0, false));
    assert_eq!(m3a.counts(), (0, 0, 0));

    let m3b = World::new(
        "m3b_believes",
        &noting_gate("accepted"),
        Some((true, Duration::from_secs(30))),
    );
    let node = accepting(m3b.node("n1"), m3b.results.clone(), "rejected");
    m3b.pass();
    node.join().expect("the node");
    assert_eq!(m3b.local_runs(), 0, "no local gate");
    let gated = m3b.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "rejected");
    assert_eq!(gated[0]["env"]["runner"], "node:n1");
    assert_eq!(m3b.counts().1, 1, "a believed rejection counts as one");
}

/// No node within the wait: taken back, judged here; the node's faults
/// (an exit 5 without its fact, then a signal on a requeue) are settled on
/// the ledger and the task's only record is the local verdict: no abort,
/// host fault or `no_room`, nothing toward a halt.
#[test]
fn a_nodes_trouble_spends_nothing_of_the_missions_budget() {
    let idle = World::new(
        "no_node",
        &noting_gate("accepted"),
        Some((false, Duration::from_millis(500))),
    );
    idle.pass();
    assert_eq!(idle.local_runs(), 1);
    let jobs = idle.gate_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].1, "fallback_local");
    assert_eq!(idle.gated().len(), 1);
    assert_eq!(idle.gated()[0]["verdict"], "accepted");

    for (case, exit) in [("exit_5", 5), ("exit_2", 2), ("exit_6", 6)] {
        let world = World::new(
            case,
            &noting_gate("accepted"),
            Some((false, Duration::from_millis(500))),
        );
        let mut node = world.node("n1");
        let results = world.results.clone();
        let ran = std::thread::spawn(move || {
            let grant = node.lease(Duration::from_mins(1)).expect("a grant");
            node.finish(&results, &grant, Some(exit), None, "| boom\n", |_| {});
        });
        world.pass();
        ran.join().expect("the node");
        assert_eq!(world.local_runs(), 1, "{case}");
        let gated = world.gated();
        assert_eq!(gated.len(), 1, "{case}: {gated:?}");
        assert_eq!(gated[0]["verdict"], "accepted", "{case}");
        assert_eq!(world.counts(), (0, 0, 0), "{case}");
        assert_eq!(world.ledger.strikes("n1"), (1, false), "{case}");
        assert_eq!(world.gate_jobs()[0].1, "fallback_local", "{case}");
        for kind in ["task.halted", "mission.halted", "task.aborted"] {
            assert!(world.ledger.records(kind).is_empty(), "{case} {kind}");
        }
    }
}

/// An owner's urgent landing while the judging waits for a node: the
/// judging is discarded (`stale`, found `discarded`), counted nowhere, its
/// queued job taken back and no gate run here.
#[test]
fn an_urgent_landing_discards_a_judging_waiting_for_a_node() {
    let world = World::new(
        "urgent",
        &noting_gate("accepted"),
        Some((false, Duration::from_mins(1))),
    );
    world
        .integrator
        .pass_on(&world.ledger.store)
        .expect("a pass");
    let deadline = Instant::now() + Duration::from_secs(30);
    while world.gate_jobs().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(world.gate_jobs().len(), 1, "queued for a node");
    for running in world.integrator.running.borrow().iter() {
        assert!(running.stop.stop(4242, Some("hotfix".to_string())));
    }
    world.integrator.settle();
    assert_eq!(world.local_runs(), 0);
    let gated = world.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "stale");
    assert_eq!(gated[0]["found"], "discarded");
    assert_eq!(world.counts(), (0, 0, 0));
    assert_eq!(world.gate_jobs()[0].1, "fallback_local");
}

/// A red main: a probe of a candidate on that same still-red main is judged
/// under RED_UNSOLVED diff semantics (`SPAWN_GATE_RED_UNSOLVED=1` and no
/// `SPAWN_GATE_BASE_CHECK` — the base pre-check would stop at the red before
/// building the candidate, the issue #373 dead end). On a route that judges
/// here the gate runs on this host with that flag; its verdict naming
/// `base_check` records `source.main_green` and clears the row. The same flag
/// on the node-required path is covered by
/// `node_required_sends_a_red_mains_red_unsolved_probe_to_a_node_and_finds_it_green`.
#[test]
fn a_gate_on_a_red_main_is_judged_here_and_finds_it_green() {
    let gate = "echo \"base_check=${SPAWN_GATE_BASE_CHECK-} red_unsolved=${SPAWN_GATE_RED_UNSOLVED-}\" >>\"$(dirname \"$0\")/runs\"\n\
                printf '{\"verdict\":\"accepted\",\"base_check\":\"check-tests.sh\"}\\n' \
                >\"$SPAWN_GATE_VERDICT\"\n";
    let mut world = World::new("red_main", gate, None);
    ensure_check_tests_present(&world);
    let main =
        crate::sources::test_git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"])
            .expect("main")
            .trim()
            .to_string();
    world
        .ledger
        .store
        .integrator_record(&json!({
            "type": "source.main_red", "source": world.source, "main": main,
            "scenario": "check-tests.sh", "runs": "1, 1",
            "failures": [{"test": "api::tests::adds", "message": "m", "class": "work"}],
            "task": world.task, "mission": world.mission,
        }))
        .expect("main is red");
    // The probe is due at once.
    world.integrator.red_probe_ms = 1;
    std::thread::sleep(Duration::from_millis(5));
    world.pass();
    assert!(
        world.gate_jobs().is_empty(),
        "a here route queues no gate job"
    );
    let runs = std::fs::read_to_string(world.dir.0.join("runs")).unwrap_or_default();
    assert_eq!(
        runs.lines().collect::<Vec<_>>(),
        ["base_check= red_unsolved=1"],
        "the local gate is given the red-unsolved flag and no base check"
    );
    let greens = world.ledger.records("source.main_green");
    assert_eq!(greens.len(), 1, "{greens:?}");
    assert_eq!(greens[0]["scenario"], "check-tests.sh");
    let gated = world.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "accepted");
    assert_eq!(gated[0]["probe"], true);
    assert_eq!(gated[0]["env"]["runner"], Value::Null, "judged here");
}

/// Editing `scripts/rsi/gate.sh` without touching `.controller` or
/// `rsi/scenarios` invalidates the `controller_pack` cache on `Primary::publish`.
#[test]
fn primary_publish_repacks_when_gate_script_changes_with_same_controller_commit() {
    let world = Fixture::new("repack_gate_script", false, Duration::from_secs(30));
    let first = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("first publish");
    let pack_digest = |job: &remote::GateJob| -> String {
        job.artifacts
            .iter()
            .find(|url| url.role == spawn_core::node_proto::grant::ArtifactRole::ControllerPack)
            .expect("controller_pack")
            .digest
            .clone()
    };
    let first_pack = pack_digest(&first);

    let gate = world.controller.join("scripts/rsi/gate.sh");
    let updated_gate = "#!/bin/sh\necho wavef-v2\nexit 0\n";
    std::fs::write(&gate, updated_gate).expect("update gate.sh");

    let second = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("second publish");
    let second_pack = pack_digest(&second);
    assert_eq!(first.inputs["controller"], second.inputs["controller"]);
    assert_eq!(
        first.inputs["scenarios_sha256"],
        second.inputs["scenarios_sha256"]
    );
    assert_ne!(
        first_pack, second_pack,
        "editing scripts/rsi/gate.sh must invalidate controller_pack cache"
    );

    let parsed = spawn_cas::Digest::parse(&second_pack).expect("digest");
    let pack_path = remote::Artifacts::new(shared(&world.primary.settings).0).path_of(&parsed);
    let extracted = std::process::Command::new("tar")
        .args(["-xOf"])
        .arg(&pack_path)
        .arg("scripts/rsi/gate.sh")
        .output()
        .expect("tar");
    assert!(extracted.status.success(), "{extracted:?}");
    assert_eq!(String::from_utf8_lossy(&extracted.stdout), updated_gate);
}

// ---------------------------------------------------------------------
// node-required (owner decision 3A): a thin control plane judges no gate.
// ---------------------------------------------------------------------

/// An environment of `pairs` only.
fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect();
    move |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }
}

impl World {
    /// Main of the source moves past the work's base: the landing merge is
    /// a real one, and a rejection of it re-judges the head alone.
    fn advance_main(&self) {
        let git = crate::sources::test_git;
        let clone = self.dir.0.join("main-mover");
        let clone_path = clone.to_string_lossy().to_string();
        git(&["clone", "-q", &self.source, &clone_path]).expect("clone");
        std::fs::write(clone.join("main.txt"), "main moved\n").expect("write");
        super::tests::commit_in(&clone_path, "main moves");
        git(&[
            "-C",
            &clone_path,
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/main",
        ])
        .expect("push main");
    }
}

/// `SPAWN_GATE_REMOTE=node-required` with a setting refused (no
/// directories, a relative one, M3b neither 1 nor 0) refuses every judging
/// rather than fall back to this host: the pass runs no gate here, queues
/// nothing, and records an abort naming remote_required. The same settings
/// under `node` keep judging here.
#[test]
fn node_required_with_a_setting_refused_judges_nothing_here() {
    let dirs = [
        ("SPAWN_NODE_ARTIFACTS", "/a"),
        ("SPAWN_NODE_RESULTS", "/r"),
        ("CARGO_HOME", "/c"),
    ];
    let refused: [Vec<(&str, &str)>; 4] = [
        vec![],
        vec![
            ("SPAWN_NODE_ARTIFACTS", "a"),
            ("SPAWN_NODE_RESULTS", "/r"),
            ("CARGO_HOME", "/c"),
        ],
        vec![("SPAWN_NODE_ARTIFACTS", "/a"), ("CARGO_HOME", "/c")],
        [
            dirs.as_slice(),
            &[("SPAWN_GATE_REMOTE_BELIEVE_REJECT", "yes")],
        ]
        .concat(),
    ];
    let scratch = Scratch::new("required-refused");
    for settings in &refused {
        for (mode, here) in [("node-required", false), ("node", true)] {
            let mut pairs = settings.clone();
            pairs.push(("SPAWN_GATE_REMOTE", mode));
            let integrator = Integrator::new(
                scratch.0.join("host"),
                scratch.0.join("gate.sh"),
                Vec::new(),
                room_to_spare(),
                super::DEFAULT_GATES,
            )
            .with_remote_primary_from(lookup(&pairs));
            match (&integrator.judge.remote, here) {
                (remote::Route::Here, true) => {}
                (remote::Route::Refused(why), false) => {
                    assert!(why.contains("SPAWN_"), "{mode} {pairs:?}: {why}");
                }
                _ => panic!("{mode} {pairs:?}: not where it is judged"),
            }
        }
    }

    let required = World::build("required_refused", &noting_gate("accepted"), |i, _, _| {
        i.with_remote_primary_from(lookup(&[("SPAWN_GATE_REMOTE", "node-required")]))
    });
    required.pass();
    assert_eq!(required.local_runs(), 0, "no gate on this host");
    assert!(required.gate_jobs().is_empty(), "nothing queued");
    let gated = required.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "aborted");
    let reason = gated[0]["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("remote_required"), "{reason}");
    assert!(reason.contains(remote::ARTIFACTS_ENV), "{reason}");
    assert!(required.ledger.records("task.landed").is_empty());

    let fallback = World::build("node_refused", &noting_gate("accepted"), |i, _, _| {
        i.with_remote_primary_from(lookup(&[("SPAWN_GATE_REMOTE", "node")]))
    });
    fallback.pass();
    assert_eq!(fallback.local_runs(), 1, "`node` judges here");
    assert_eq!(fallback.gated()[0]["verdict"], "accepted");
}

/// `node-required` with M3b: a node's believed rejection of a real merge
/// re-judges the head alone on a node too (AR-5C §3.3 item 12); with no
/// node to take it, that re-judging is refused (an abort naming
/// remote_required and the head), never a gate on this host. Under `node`
/// the same rejection re-judges the head here and finds the work
/// `incompatible`, so the merge is a real one.
#[test]
fn node_required_refuses_the_heads_rejudging_after_a_believed_rejection() {
    let world = |case: &str, fallback: remote::Fallback| {
        let world = World::build(case, &noting_gate("accepted"), |i, settings, work| {
            i.with_remote_primary(
                PrimarySettings {
                    fallback,
                    believe_reject: true,
                    // The head's job waits this long for a node no one runs.
                    queue_wait: Duration::from_secs(2),
                    ..settings
                },
                work,
            )
        });
        world.advance_main();
        world
    };

    let local = world("m3b_head_here", remote::Fallback::FallbackLocal);
    let node = accepting(local.node("n1"), local.results.clone(), "rejected");
    local.pass();
    node.join().expect("the node");
    assert_eq!(local.local_runs(), 1, "the head alone, judged here");
    let gated = local.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "incompatible", "{gated:?}");

    let required = world("m3b_head_required", remote::Fallback::RemoteRequired);
    let node = accepting(required.node("n1"), required.results.clone(), "rejected");
    required.pass();
    node.join().expect("the node");
    assert_eq!(required.local_runs(), 0, "no gate on this host");
    let gated = required.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "aborted", "{gated:?}");
    let reason = gated[0]["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("remote_required"), "{reason}");
    assert!(reason.contains("judging the head"), "{reason}");
    assert!(gated[0]["head_base"].is_string(), "{gated:?}");
    assert!(required.ledger.records("task.landed").is_empty());
}

/// `node-required` with M3b: when the head's re-judging on a node finds
/// the head's own base red, or a check failing on the head and on that
/// base, on the job's own inputs, the merge's rejection stands
/// (`rejected`, the head `unjudged`), as a re-judging here leaves it.
#[test]
fn node_required_keeps_the_rejection_when_the_heads_base_fails_on_a_node() {
    let both = r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"candidate and base","runs":"1, 1","reason":"r"}"#;
    for (case, fact) in [
        ("required_head_red", NODE_RED),
        ("required_head_both", both),
    ] {
        let world = World::build(case, &noting_gate("accepted"), |i, settings, work| {
            i.with_remote_primary(
                PrimarySettings {
                    fallback: remote::Fallback::RemoteRequired,
                    believe_reject: true,
                    queue_wait: Duration::from_secs(30),
                    ..settings
                },
                work,
            )
        });
        world.advance_main();
        let mut node = world.node("n1");
        let results = world.results.clone();
        let ran = std::thread::spawn(move || {
            let grant = node.lease(Duration::from_mins(1)).expect("a grant");
            let verdict = verdict_for("rejected", &grant);
            node.finish(
                &results,
                &grant,
                Some(0),
                Some(&verdict),
                "| node gate\n",
                |_| {},
            );
            let head = node
                .lease(Duration::from_mins(1))
                .expect("the head's grant");
            node.finish(
                &results,
                &head,
                Some(6),
                Some(&on_grant(fact, &head)),
                "| node gate\n",
                |_| {},
            );
        });
        world.pass();
        ran.join().expect("the node");
        assert_eq!(world.local_runs(), 0, "{case}: no gate on this host");
        let gated = world.gated();
        assert_eq!(gated.len(), 1, "{case}: {gated:?}");
        assert_eq!(gated[0]["verdict"], "rejected", "{case}: {gated:?}");
        assert_eq!(gated[0]["head_verdict"], "unjudged", "{case}: {gated:?}");
        assert!(world.ledger.records("task.landed").is_empty(), "{case}");
    }
}

// ---- node-required: nothing of a gate on this host (AR-5C §3.1–§3.3). ----

impl World {
    /// The tripwires' runs: each `cargo` or `rustc` a gate of this host
    /// started ([`with_tripwire`]).
    fn tripped(&self) -> usize {
        std::fs::read_to_string(self.dir.0.join("tripwire")).map_or(0, |runs| runs.lines().count())
    }
}

/// `integrator` with a tripwire `cargo` and `rustc` first on its gates'
/// `PATH`, beside the world whose primary work directory is `work`: any
/// build this host starts for a gate notes itself in `tripwire`.
fn with_tripwire(mut integrator: Integrator, work: &Path) -> Integrator {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = work
        .parent()
        .and_then(Path::parent)
        .expect("the world's directory");
    let bin = dir.join("tripwire-bin");
    std::fs::create_dir_all(&bin).expect("the tripwire's directory");
    for tool in ["cargo", "rustc"] {
        let path = bin.join(tool);
        let marker = dir.join("tripwire");
        let script = format!(
            "#!/bin/sh\necho {tool} >>\"{}\"\nexit 1\n",
            marker.display()
        );
        std::fs::write(&path, script).expect("a tripwire");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("0755");
    }
    let path = std::env::var("PATH").unwrap_or_default();
    integrator.judge.gate_env.retain(|(name, _)| name != "PATH");
    integrator
        .judge
        .gate_env
        .push(("PATH".to_string(), format!("{}:{path}", bin.display())));
    integrator
}

/// A world judging under `node-required`, M3b, a lease awaited `wait`, its
/// gates' builds tripwired.
fn required_world(case: &str, wait: Duration) -> World {
    World::build(case, &noting_gate("accepted"), |i, settings, work| {
        with_tripwire(i, &work).with_remote_primary(
            PrimarySettings {
                fallback: remote::Fallback::RemoteRequired,
                believe_reject: true,
                queue_wait: wait,
                ..settings
            },
            work,
        )
    })
}

/// Materialize the `check-tests.sh` scenario in a `World`'s pinned scenarios
/// directory for the tests that exercise an ACTIVE `check-tests.sh` red
/// episode (the stub here/node verdict names that `base_check` and the real
/// red-unsolved judging finds it green). The shared `fixtures::controller`
/// tree deliberately ships only `check-ok.sh` and `sub/001.sh` (the
/// controller-pack list test pins that exact tree), so without this file the
/// #523 retired-check scan — which runs at the top of the mission pass before
/// judging — sees `check-tests.sh` absent from the non-empty dir and retires
/// the episode, short-circuiting the judging these tests exist to cover. A
/// real controller checkout judging `check-tests.sh` contains the file.
fn ensure_check_tests_present(world: &World) {
    let check = world.controller.join("rsi/scenarios/check-tests.sh");
    std::fs::write(&check, "#!/bin/sh\nexit 0\n")
        .expect("create the active check-tests.sh fixture");
}

/// Its only verdict: an abort naming remote_required, and nothing judged,
/// built or landed here.
fn judged_nothing_here(world: &World, case: &str) {
    assert_eq!(world.local_runs(), 0, "{case}: no gate on this host");
    assert_eq!(world.tripped(), 0, "{case}: no build on this host");
    let gated = world.gated();
    assert_eq!(gated.len(), 1, "{case}: {gated:?}");
    assert_eq!(gated[0]["verdict"], "aborted", "{case}: {gated:?}");
    let reason = gated[0]["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("remote_required"), "{case}: {reason}");
    assert!(world.ledger.records("task.landed").is_empty(), "{case}");
}

/// AR-5C §3.1 item 4 and §3.3 item 9: a `SPAWN_GATE_REMOTE` that is no
/// mode, and `node-required` with M3a asked for, are settings refused:
/// every judging is, and nothing is queued, judged or built here.
#[test]
fn node_required_with_an_unknown_mode_or_m3a_judges_nothing_here() {
    let unknown = [("SPAWN_GATE_REMOTE", "node-requird")];
    let m3a = [
        ("SPAWN_GATE_REMOTE", "node-required"),
        ("SPAWN_GATE_REMOTE_BELIEVE_REJECT", "0"),
    ];
    for (case, pairs) in [
        ("required_unknown", &unknown[..]),
        ("required_m3a", &m3a[..]),
    ] {
        let world = World::build(case, &noting_gate("accepted"), |i, _, work| {
            with_tripwire(i, &work).with_remote_primary_from(lookup(pairs))
        });
        assert!(
            matches!(world.integrator.judge.remote, remote::Route::Refused(_)),
            "{case}: refused"
        );
        world.pass();
        assert!(world.gate_jobs().is_empty(), "{case}: nothing queued");
        judged_nothing_here(&world, case);
    }
}

/// AR-5C §3.1 item 1 and issue #373: under `node-required` a red main's
/// matching-main probe is queued for a node with `SPAWN_GATE_RED_UNSOLVED=1`
/// in the grant and no `SPAWN_GATE_BASE_CHECK`; the node's verdict naming the
/// base check finds main green again, and nothing runs here.
#[test]
fn node_required_sends_a_red_mains_red_unsolved_probe_to_a_node_and_finds_it_green() {
    let mut world = required_world("required_red", Duration::from_secs(30));
    ensure_check_tests_present(&world);
    let main =
        crate::sources::test_git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"])
            .expect("main")
            .trim()
            .to_string();
    world
        .ledger
        .store
        .integrator_record(&json!({
            "type": "source.main_red", "source": world.source, "main": main,
            "scenario": "check-tests.sh", "runs": "1, 1",
            "failures": [{"test": "api::tests::adds", "message": "m", "class": "work"}],
            "task": world.task, "mission": world.mission,
        }))
        .expect("main is red");
    world.integrator.red_probe_ms = 1;
    std::thread::sleep(Duration::from_millis(5));
    let mut node = world.node("n1");
    let results = world.results.clone();
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_mins(1)).expect("a grant");
        let mut verdict: Value =
            serde_json::from_str(&verdict_for("accepted", &grant)).expect("a verdict");
        verdict["base_check"] = json!("check-tests.sh");
        let verdict = verdict.to_string();
        node.finish(
            &results,
            &grant,
            Some(0),
            Some(&verdict),
            "| node gate\n",
            |_| {},
        );
        grant
    });
    world.pass();
    let grant = ran.join().expect("the node");
    assert_eq!(
        grant["spec"]["env"]["SPAWN_GATE_RED_UNSOLVED"], "1",
        "a matching-main probe is judged under red-unsolved semantics"
    );
    assert!(
        grant["spec"]["env"].get("SPAWN_GATE_BASE_CHECK").is_none(),
        "the matching-main probe carries no base check: {:?}",
        grant["spec"]["env"]
    );
    assert_eq!(world.local_runs(), 0, "no gate on this host");
    assert_eq!(world.tripped(), 0, "no build on this host");
    let greens = world.ledger.records("source.main_green");
    assert_eq!(greens.len(), 1, "{greens:?}");
    assert_eq!(greens[0]["scenario"], "check-tests.sh");
    let gated = world.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "accepted");
    assert_eq!(gated[0]["env"]["runner"], "node:n1");
}

/// Under `node-required`, when `main` and `mission_missions.baseline` have
/// advanced past an old red episode whose `check-tests.sh` still exists,
/// `mission.red` is `None`. Judging on the new main must still fall back to
/// `source_reds_for_source`, pass `SPAWN_GATE_BASE_CHECK=check-tests.sh`
/// without `SPAWN_GATE_RED_UNSOLVED`, record `source.main_green`, and clear
/// `mission_source_reds`.
#[test]
fn node_required_passes_base_check_for_old_main_red_episode_and_clears_it() {
    let world = required_world("required_old_red", Duration::from_secs(30));
    ensure_check_tests_present(&world);
    let main_old =
        crate::sources::test_git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"])
            .expect("main_old")
            .trim()
            .to_string();
    world
        .ledger
        .store
        .integrator_record(&json!({
            "type": "source.main_red", "source": world.source, "main": main_old,
            "scenario": "check-tests.sh", "runs": "1, 1",
            "failures": [{"test": "api::tests::adds", "message": "m", "class": "work"}],
            "task": world.task, "mission": world.mission,
        }))
        .expect("main_old is red");

    let git = crate::sources::test_git;
    let clone = world.dir.0.join("advance");
    let clone_path = clone.to_string_lossy().to_string();
    git(&["clone", "-q", &world.source, &clone_path]).expect("clone");
    std::fs::write(clone.join("advance.txt"), "moved\n").expect("write advance");
    super::tests::commit_in(&clone_path, "advance main");
    git(&["-C", &clone_path, "push", "-q", "origin", "main"]).expect("push main");
    let main_new = git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"])
        .expect("main_new")
        .trim()
        .to_string();
    assert_ne!(main_old, main_new);

    let mut admin = world.ledger.admin();
    admin
        .execute(
            "update mission_missions set baseline = $1 where id = $2",
            &[&main_new, &world.mission],
        )
        .expect("update mission baseline");
    let missions: Vec<super::Mission> =
        serde_json::from_value(world.ledger.store.gated_missions().expect("gated missions"))
            .expect("deserialize missions");
    let mission = missions
        .into_iter()
        .find(|found| found.id == world.mission)
        .expect("the mission");
    assert!(
        mission.red.is_none(),
        "old-main episode is absent from GATED mission.red"
    );

    let mut node = world.node("n1");
    let results = world.results.clone();
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_mins(1)).expect("a grant");
        let mut verdict: Value =
            serde_json::from_str(&verdict_for("accepted", &grant)).expect("a verdict");
        verdict["base_check"] = json!("check-tests.sh");
        let verdict = verdict.to_string();
        node.finish(
            &results,
            &grant,
            Some(0),
            Some(&verdict),
            "| node gate\n",
            |_| {},
        );
        grant
    });
    world.pass();
    let grant = ran.join().expect("the node");
    assert_eq!(
        grant["spec"]["env"]["SPAWN_GATE_BASE_CHECK"], "check-tests.sh",
        "stale old-main episode sends SPAWN_GATE_BASE_CHECK in grant"
    );
    assert!(
        grant["spec"]["env"]
            .get("SPAWN_GATE_RED_UNSOLVED")
            .is_none(),
        "new-main base check does not carry SPAWN_GATE_RED_UNSOLVED: {:?}",
        grant["spec"]["env"]
    );
    assert_eq!(world.local_runs(), 0, "no gate on this host");
    assert_eq!(world.tripped(), 0, "no build on this host");
    let greens = world.ledger.records("source.main_green");
    assert_eq!(greens.len(), 1, "{greens:?}");
    assert_eq!(greens[0]["scenario"], "check-tests.sh");
    assert_eq!(greens[0]["main"], main_new);
    assert_eq!(greens[0]["red_main"], main_old);
    let reds_remaining: i64 = admin
        .query_one("select count(*) from mission_source_reds", &[])
        .expect("red count")
        .get(0);
    assert_eq!(reds_remaining, 0, "mission_source_reds must be cleared");
    let gated = world.gated();
    assert_eq!(gated.len(), 1, "{gated:?}");
    assert_eq!(gated[0]["verdict"], "accepted");
    assert_eq!(gated[0]["env"]["runner"], "node:n1");
}

/// A node gate's fact that main is red on `check-tests.sh` (exit 6, `on`
/// `main`), failing on the work's own test.
const NODE_RED: &str = r#"{"v":1,"host_fault":true,"on":"main","scenario":"check-tests.sh","runs":"1, 1","failures":[{"test":"api::tests::adds","message":"assertion failed"}]}"#;

/// The gate's `fact` as gate.sh leaves it for `grant`: naming the grant's
/// base and candidate, as every fact in its verdict file does.
fn on_grant(fact: &str, grant: &Value) -> String {
    let given = granted_inputs(grant);
    let mut fact: Value = serde_json::from_str(fact).expect("a fact");
    fact["base"] = given["base"].clone();
    fact["candidate"] = given["candidate"].clone();
    fact.to_string()
}

/// Under `node-required` a red main a node's gate found on the job's own
/// inputs is the source's, recorded as a local gate's is
/// (`source.main_red`, the task's `host_fault` with evidence `main_red`),
/// with nothing run here; stated on other inputs (in its result, or in
/// its verdict file) it is no fact of this main, and the judging is
/// refused.
#[test]
fn node_required_records_a_red_main_a_node_found_on_the_jobs_own_inputs() {
    for (case, own) in [
        ("req_node_red", "own"),
        ("req_node_red_other", "inputs"),
        ("req_node_red_fact", "fact"),
    ] {
        let world = required_world(case, Duration::from_secs(30));
        let mut node = world.node("n1");
        let results = world.results.clone();
        let ran = std::thread::spawn(move || {
            let grant = node.lease(Duration::from_mins(1)).expect("a grant");
            let mut fact: Value =
                serde_json::from_str(&on_grant(NODE_RED, &grant)).expect("a fact");
            if own == "fact" {
                fact["candidate"] = json!("9".repeat(40));
            }
            node.finish(
                &results,
                &grant,
                Some(6),
                Some(&fact.to_string()),
                "| node gate\n",
                |meta| {
                    if own == "inputs"
                        && let Some(inputs) = meta.inputs.as_mut()
                    {
                        inputs.candidate = Some("9".repeat(40));
                    }
                },
            );
        });
        world.pass();
        ran.join().expect("the node");
        assert_eq!(world.local_runs(), 0, "{case}: no gate on this host");
        assert_eq!(world.tripped(), 0, "{case}: no build on this host");
        let reds = world.ledger.records("source.main_red");
        if own == "own" {
            assert_eq!(reds.len(), 1, "{case}: {reds:?}");
            assert_eq!(reds[0]["scenario"], "check-tests.sh");
            let gated = world.gated();
            assert_eq!(gated.len(), 1, "{case}: {gated:?}");
            assert_eq!(gated[0]["verdict"], "host_fault", "{case}: {gated:?}");
            assert_eq!(gated[0]["evidence"], "main_red", "{case}: {gated:?}");
        } else {
            assert!(reds.is_empty(), "{case}: {reds:?}");
            judged_nothing_here(&world, case);
        }
    }
}

/// Under `node-required` a red check a node's gate passed on the base
/// before the candidate finds main green again even when the candidate
/// then ends without a verdict (a host fault on the base): the source's
/// `source.main_green`, and the judging refused.
#[test]
fn node_required_keeps_a_base_check_passed_before_a_run_without_a_verdict() {
    let mut world = required_world("req_green_unjudged", Duration::from_secs(30));
    ensure_check_tests_present(&world);
    let main =
        crate::sources::test_git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"])
            .expect("main")
            .trim()
            .to_string();
    world
        .ledger
        .store
        .integrator_record(&json!({
            "type": "source.main_red", "source": world.source, "main": main,
            "scenario": "check-tests.sh", "runs": "1, 1",
            "failures": [{"test": "api::tests::adds", "message": "m", "class": "work"}],
            "task": world.task, "mission": world.mission,
        }))
        .expect("main is red");
    world.integrator.red_probe_ms = 1;
    std::thread::sleep(Duration::from_millis(5));
    let mut node = world.node("n1");
    let results = world.results.clone();
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_mins(1)).expect("a grant");
        let fault = r#"{"v":1,"host_fault":true,"scenario":"check-a.sh","on":"base","runs":"2","reason":"r","base_check":"check-tests.sh"}"#;
        node.finish(
            &results,
            &grant,
            Some(6),
            Some(&on_grant(fault, &grant)),
            "| node gate\n",
            |_| {},
        );
        grant
    });
    world.pass();
    let grant = ran.join().expect("the node");
    assert_eq!(
        grant["spec"]["env"]["SPAWN_GATE_RED_UNSOLVED"], "1",
        "a matching-main probe is judged under red-unsolved semantics"
    );
    assert!(
        grant["spec"]["env"].get("SPAWN_GATE_BASE_CHECK").is_none(),
        "the matching-main probe carries no base check: {:?}",
        grant["spec"]["env"]
    );
    let greens = world.ledger.records("source.main_green");
    assert_eq!(greens.len(), 1, "{greens:?}");
    assert_eq!(greens[0]["scenario"], "check-tests.sh");
    judged_nothing_here(&world, "green_unjudged");
}

/// AR-5C §3.2 item 5: a judging an earlier integrator left with its gate
/// is never adopted under `node-required`: it is abandoned, and its task
/// judged afresh on a node (here none takes it: refused).
#[test]
fn node_required_stops_a_left_gate_instead_of_adopting_it() {
    let world = required_world("required_left", Duration::from_millis(300));
    let root = world.dir.0.join("host");
    std::fs::create_dir_all(&root).expect("the integrator's root");
    let main =
        crate::sources::test_git(&["--git-dir", &world.source, "rev-parse", "refs/heads/main"])
            .expect("main")
            .trim()
            .to_string();
    let judging = super::judging::Judging::create(
        &root,
        &json!({"kind": "task", "mission": world.mission, "task": world.task, "revision": 0,
                "source": world.source, "base": main, "count": 0,
                "shares_server": false, "jobs": null, "gate": "/nonexistent/gate.sh",
                "scenarios": world.controller.join("rsi/scenarios"), "probe": false,
                "candidate": main, "branch": main}),
        true,
    )
    .expect("a judging");
    let directory = judging.directory().to_path_buf();
    let private = directory.join(format!("spawn-gate-{}-left-1", std::process::id()));
    std::fs::create_dir(&private).expect("its gate's directory");
    let mut child = std::process::Command::new("true").spawn().expect("true");
    let gone = spawn_host::process::ProcessId::of(child.id());
    child.wait().expect("gone");
    std::fs::write(
        private.join("runner.json"),
        json!({"unit": format!("spawn-gate-{}-left-1.service", std::process::id()),
               "runner": gone.record(), "started_ms": super::now_ms(), "limit_s": 7200})
        .to_string(),
    )
    .expect("runner.json");
    world.pass();
    assert!(!directory.exists(), "the left judging is abandoned");
    judged_nothing_here(&world, "left");
}

/// AR-5C §3.1 item 3: a control plane that judges no gate warms no base
/// after a landing; a host that judges does.
#[test]
fn node_required_warms_no_base_after_a_landing() {
    let dir = Scratch::new("required-warm");
    let integrator = |tag: &str| {
        Integrator::new(
            dir.0.join(format!("host-{tag}")),
            dir.0.join("gate.sh"),
            Vec::new(),
            room_to_spare(),
            super::DEFAULT_GATES,
        )
    };
    let required = integrator("required")
        .with_remote_primary_from(lookup(&[("SPAWN_GATE_REMOTE", "node-required")]))
        .with_warm(dir.0.join("warm-required"));
    assert!(
        required.warms.borrow().is_none(),
        "no warm under node-required"
    );
    let here = integrator("here").with_warm(dir.0.join("warm-here"));
    assert!(here.warms.borrow().is_some(), "a host that judges warms");
}

/// AR-5C §3.1 item 3: a control plane that judges no gate writes no gate
/// environment for a deploy (whose base-only gate would run here); a host
/// that judges does.
#[test]
fn node_required_gives_a_deploy_no_gate_environment() {
    let dir = Scratch::new("required-gate-env");
    let integrator = |tag: &str| {
        Integrator::new(
            dir.0.join(format!("host-{tag}")),
            dir.0.join("gate.sh"),
            vec![("LANG".to_string(), "C.UTF-8".to_string())],
            room_to_spare(),
            super::DEFAULT_GATES,
        )
    };
    let required = integrator("required")
        .with_remote_primary_from(lookup(&[("SPAWN_GATE_REMOTE", "node-required")]));
    let file = dir.0.join("gate-env-required");
    let path = file.to_string_lossy().to_string();
    assert!(!super::give_deploy_gate_env(&required, Some(&path), 4242));
    assert!(!file.exists(), "no gate environment under node-required");
    let here = integrator("here");
    let file = dir.0.join("gate-env-here");
    let path = file.to_string_lossy().to_string();
    assert!(super::give_deploy_gate_env(&here, Some(&path), 4242));
    let written = std::fs::read(&file).expect("written");
    assert!(
        written.starts_with(b"SPAWN_INTEGRATE_PID=4242\0"),
        "{written:?}"
    );
    assert!(
        !super::give_deploy_gate_env(&here, None, 4242),
        "no file named"
    );
}

/// AR-5C §3.1: a control plane that judges no gate here spends neither its
/// cores nor its test server on its gates (their nodes' are spent), so
/// `--gates 2` on a one-core control plane starts two at once; a host that
/// judges counts both.
#[test]
fn node_required_admits_gates_without_this_hosts_cores_or_test_server() {
    let dir = Scratch::new("required-admission");
    std::fs::create_dir_all(dir.0.join("scenarios")).expect("scenarios");
    let cpu = crate::gate::Cpu::from_env(|_| None, 1).expect("one core");
    let test_url = ["postgres", "://", "gate@127.0.0.1:1/t"].concat();
    let integrator = |pairs: &[(&str, &str)]| {
        Integrator::new(
            dir.0.join("host"),
            dir.0.join("gate.sh"),
            vec![("SPAWN_TEST_DATABASE_URL".to_string(), test_url.clone())],
            room_to_spare(),
            2,
        )
        .with_cpu(cpu.clone())
        .with_remote_primary_from(lookup(pairs))
    };
    let required = integrator(&[("SPAWN_GATE_REMOTE", "node-required")]);
    assert!(required.cpu_here().is_none(), "no local CPU budget");
    assert!(!required.shares_server_here(&dir.0.join("scenarios")));
    assert_eq!(required.room_for_owner(false, 1, 2), Ok(None));
    let here = integrator(&[]);
    assert_eq!(here.cpu_here(), Some(&cpu));
    assert!(here.shares_server_here(&dir.0.join("scenarios")));
}

/// AR-5C §3.1 item 3: a control plane that judges no gate still stops the
/// base warm a predecessor (one that judged here) left running, and starts
/// none of its own.
#[test]
fn node_required_stops_a_predecessors_warm() {
    use std::os::unix::process::CommandExt as _;
    let dir = Scratch::new("required-warm-stop");
    let gate = dir.0.join("gate.sh");
    std::fs::write(&gate, "sleep 30\n").expect("gate");
    let commit = "abc777";
    let mut left = std::process::Command::new("sh")
        .arg(&gate)
        .args(["--base-only", "/mirror.git", commit, "/live/rsi/scenarios"])
        .process_group(0)
        .spawn()
        .expect("a predecessor's warm");
    let pid = left.id();
    let start = super::warm::start_ticks(pid).expect("its start");
    let warm_dir = dir.0.join("warm");
    std::fs::create_dir_all(&warm_dir).expect("warm dir");
    let record = format!(
        "pid {pid}\nstart {start}\ncommit {commit}\nsource /src\nscenarios /live/rsi/scenarios\n"
    );
    std::fs::write(warm_dir.join(super::warm::PID_FILE), record).expect("pid file");
    let required = Integrator::new(
        dir.0.join("host"),
        gate,
        Vec::new(),
        room_to_spare(),
        super::DEFAULT_GATES,
    )
    .with_remote_primary_from(lookup(&[("SPAWN_GATE_REMOTE", "node-required")]))
    .with_warm(warm_dir.clone());
    let deadline = Instant::now() + Duration::from_secs(20);
    let ended = loop {
        if let Some(status) = left.try_wait().expect("its status") {
            break Some(status);
        }
        if Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if ended.is_none() {
        let _ = left.kill();
        let _ = left.wait();
    }
    assert!(ended.is_some(), "the predecessor's warm is stopped");
    assert!(!warm_dir.join(super::warm::PID_FILE).exists());
    assert!(required.warms.borrow().is_none(), "and none of its own");
}

/// AR-5C §3.2 item 8: under `node-required` a node's rejection naming only
/// test-database errors (no failure of the work's) is refused, never
/// judged again here.
#[test]
fn node_required_refuses_a_rejection_naming_no_failure_of_the_work() {
    let world = required_world("required_no_work", Duration::from_secs(30));
    let mut node = world.node("n1");
    let results = world.results.clone();
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_mins(1)).expect("a grant");
        let given = granted_inputs(&grant);
        let verdict = json!({"v": 1, "verdict": "rejected",
                             "reason": crate::integrate::host::CHECK_TESTS_REGRESSION,
                             "base": given["base"], "candidate": given["candidate"]})
        .to_string();
        node.finish(
            &results,
            &grant,
            Some(0),
            Some(&verdict),
            DB_ONLY_STDOUT,
            |_| {},
        );
    });
    world.pass();
    ran.join().expect("the node");
    judged_nothing_here(&world, "no work failure");
    let reason = world.gated()[0]["reason"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        reason.contains("names no failure of the work's"),
        "{reason}"
    );
}

/// AR-5C §3.1 item 2: an owner's landing gate under `node-required` is
/// queued for a node first, ahead of the tasks' gates (`owner-…`, priority
/// 10, no task), and with no node's verdict it ends refused; nothing of it
/// (its web dependencies, the room check, the gate) runs here. A setting
/// refused refuses it at once.
#[test]
fn node_required_queues_an_owners_landing_gate_on_a_node_and_never_here() {
    let world = Fixture::new("owner_required", true, Duration::from_millis(300));
    let marker = world.dir.0.join("owner-gate-ran");
    let gate_script = world.dir.0.join("owner-gate.sh");
    std::fs::write(
        &gate_script,
        format!("#!/bin/sh\necho ran >>\"{}\"\n", marker.display()),
    )
    .expect("a tripwire gate");
    let request: super::owner::Request = serde_json::from_value(json!({
        "request": 4242, "source": "/nowhere/source.git", "commit": world.candidate,
    }))
    .expect("a request");
    let gate = super::owner::OwnerGate {
        mirror: &world.repo,
        main: &world.base,
        candidate: &world.candidate,
        scenarios: &world.scenarios,
        own: true,
        gate_env: &[],
        test_database: false,
        required_labels: &[],
    };
    let integrator = |tag: &str| {
        Integrator::new(
            world.dir.0.join(format!("host-{tag}")),
            gate_script.clone(),
            Vec::new(),
            room_to_spare(),
            super::DEFAULT_GATES,
        )
    };
    let store = &world.ledger.store;
    let mode = [("SPAWN_GATE_REMOTE", "node-required")];
    let refused = integrator("refused").with_remote_primary_from(lookup(&mode));
    match refused.judge.owner_on_node(store, &request, &gate) {
        Some(Err(why)) => assert!(why.contains("SPAWN_"), "{why}"),
        other => panic!("not refused: {other:?}"),
    }
    let work = world.dir.0.join("owner-work");
    match refused
        .judge
        .owner_gate_here(store, &request, &world.controller, &work, &gate)
    {
        Err(Ok(super::owner::Judged::NoVerdict(why))) => {
            assert!(why.contains("remote_required"), "{why}");
        }
        other => panic!("judged here: {other:?}"),
    }
    let required = integrator("required").with_remote_primary(
        PrimarySettings {
            fallback: remote::Fallback::RemoteRequired,
            ..world.primary.settings.clone()
        },
        world.dir.0.join("owner-node"),
    );
    match required.judge.owner_on_node(store, &request, &gate) {
        Some(Err(why)) => assert!(why.contains("no node leased"), "{why}"),
        other => panic!("not refused: {other:?}"),
    }
    let jobs = world
        .ledger
        .admin()
        .query(
            "select job_id, priority, task_id, state from spawn_remote_jobs where kind = 'gate'",
            &[],
        )
        .expect("jobs");
    assert_eq!(jobs.len(), 1, "one owner's gate queued");
    let job_id: String = jobs[0].get(0);
    assert!(job_id.starts_with("owner-"), "{job_id}");
    assert_eq!(jobs[0].get::<_, i32>(1), remote::OWNER_PRIORITY);
    assert_eq!(jobs[0].get::<_, Option<i64>>(2), None);
    assert_eq!(jobs[0].get::<_, String>(3), "fallback_local");
    assert!(!marker.exists(), "no gate on this host");
}

// ---- The gateway on another host: its loopback admin bridge. ----

/// The bridge token the tests use.
const ADMIN_TOKEN: &str = "admin-bridge-test-token-0123456789";

/// A token file (0600) holding `token`.
fn token_file(dir: &Path, token: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = dir.join(format!("admin-{}.token", token.len()));
    std::fs::write(&path, format!("{token}\n")).expect("a token file");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("0600");
    path
}

/// `SPAWN_GATE_REMOTE=node(-required)` reaches a gateway on another host
/// through its admin bridge (`SPAWN_NODE_GATEWAY_ADMIN_URL` and its token
/// file) instead of shared directories: loopback only, both or neither,
/// never beside the directories, the token never shown.
#[test]
#[allow(clippy::too_many_lines)]
fn the_primary_path_reaches_a_remote_gateway_through_its_admin_bridge_only_whole() {
    let dir = Scratch::new("admin-settings");
    // Paths as the environment holds them (kept for the test's life).
    let text = |path: PathBuf| -> &'static str {
        Box::leak(path.to_string_lossy().to_string().into_boxed_str())
    };
    let token = text(token_file(&dir.0, ADMIN_TOKEN));
    let bridge = |url: &'static str| -> Vec<(&'static str, &'static str)> {
        vec![
            ("SPAWN_GATE_REMOTE", "node-required"),
            (remote::ADMIN_URL_ENV, url),
            (remote::ADMIN_TOKEN_FILE_ENV, token),
            ("CARGO_HOME", "/c"),
        ]
    };
    for url in [
        "http://127.0.0.1:18097",
        "http://127.0.0.1:18097/",
        " http://127.0.0.2:9 ",
        "http://[::1]:18097",
    ] {
        let on = remote::primary_settings(lookup(&bridge(url)))
            .unwrap_or_else(|error| panic!("{url}: {error}"))
            .expect("on");
        assert!(matches!(on.spool, remote::Spool::Bridge(_)), "{url}");
        assert_eq!(on.fallback, remote::Fallback::RemoteRequired);
        assert!(
            !format!("{on:?}").contains(ADMIN_TOKEN),
            "the token is never shown"
        );
    }

    let short = text(token_file(&dir.0, "short-token"));
    let open = dir.0.join("open.token");
    std::fs::write(&open, format!("{ADMIN_TOKEN}\n")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    let open = text(open);
    let missing = text(dir.0.join("missing.token"));
    // Owner-executable, a link to a good token, one byte over the most.
    let exec = dir.0.join("exec.token");
    std::fs::write(&exec, format!("{ADMIN_TOKEN}\n")).unwrap();
    let link = dir.0.join("link.token");
    std::os::unix::fs::symlink(token, &link).unwrap();
    let huge = dir.0.join("huge.token");
    std::fs::write(&huge, "x".repeat(4097)).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&huge, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let (exec, link, huge) = (text(exec), text(link), text(huge));
    let mut refused: Vec<Vec<(&'static str, &'static str)>> = Vec::new();
    for url in [
        "http://0.0.0.0:18097",
        "http://10.0.0.5:18097",
        "http://35.215.71.93:18097",
        "https://127.0.0.1:18097",
        "http://localhost:18097",
        "http://127.0.0.1:18097/internal",
        "http://127.0.0.1",
        "http://127.0.0.1:0",
        "127.0.0.1:18097",
    ] {
        refused.push(bridge(url));
    }
    let url = "http://127.0.0.1:18097";
    // Half the bridge.
    refused.push(vec![
        ("SPAWN_GATE_REMOTE", "node"),
        (remote::ADMIN_URL_ENV, url),
        ("CARGO_HOME", "/c"),
    ]);
    refused.push(vec![
        ("SPAWN_GATE_REMOTE", "node"),
        (remote::ADMIN_TOKEN_FILE_ENV, token),
        ("CARGO_HOME", "/c"),
    ]);
    // Both ways at once, whole or half.
    refused.push(
        [
            bridge(url),
            vec![(remote::ARTIFACTS_ENV, "/a"), (remote::RESULTS_ENV, "/r")],
        ]
        .concat(),
    );
    refused.push([bridge(url), vec![(remote::RESULTS_ENV, "/r")]].concat());
    // A token file that is not one.
    for file in ["relative.token", short, open, missing, exec, link, huge] {
        refused.push(vec![
            ("SPAWN_GATE_REMOTE", "node"),
            (remote::ADMIN_URL_ENV, url),
            (remote::ADMIN_TOKEN_FILE_ENV, file),
            ("CARGO_HOME", "/c"),
        ]);
    }
    for pairs in &refused {
        let error = remote::primary_settings(lookup(pairs))
            .err()
            .unwrap_or_else(|| panic!("{pairs:?} is taken"));
        assert!(error.contains("SPAWN_"), "{pairs:?}: {error}");
        assert!(
            !error.contains(ADMIN_TOKEN),
            "{pairs:?}: the token is never shown"
        );
    }

    // The shared directories alone are as before.
    let shared = remote::primary_settings(lookup(&[
        ("SPAWN_GATE_REMOTE", "node"),
        (remote::ARTIFACTS_ENV, "/a"),
        (remote::RESULTS_ENV, "/r"),
        ("CARGO_HOME", "/c"),
    ]))
    .unwrap()
    .expect("on");
    assert_eq!(
        shared.spool,
        remote::Spool::Shared {
            artifacts: PathBuf::from("/a"),
            results: PathBuf::from("/r"),
        }
    );
}

/// What a fake admin bridge holds and was asked.
#[derive(Default)]
struct BridgeState {
    /// `(method, target, authorized)`, in order.
    calls: Vec<(String, String, bool)>,
    artifacts: std::collections::HashMap<String, Vec<u8>>,
    manifest: Option<Vec<u8>>,
    /// The next this many result reads are answered `503` (the gateway
    /// busy, a tunnel's blip).
    busy_reads: usize,
    /// The next this many artifact `PUT`s are answered `400 short_body`
    /// exactly as the real gateway does when the body ends short of
    /// Content-Length (a tunnel truncation/reset or the body deadline):
    /// the gateway stores nothing for them.
    short_body_puts: usize,
    /// Every `DELETE` answered `503`, nothing removed.
    refuse_deletes: bool,
    /// The most names one page of the listing holds (the gateway's 1000
    /// when `None`).
    page_limit: Option<usize>,
    /// Every page of the listing but the first answered `503`.
    refuse_later_pages: bool,
    /// The `next_after` every page of the listing names instead of its
    /// own (a gateway gone wrong).
    forged_next: Option<String>,
}

/// The fake gateway's listing (`GET /internal/v1/results[?<query>]`): the
/// results' directories under `spool`, sorted, a page at a time (those
/// after `after`, `page_limit` at most), as `state` has it answer.
fn listing(
    spool: &Path,
    state: &BridgeState,
    query: &str,
) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let after = query
        .trim_start_matches('?')
        .split('&')
        .find_map(|pair| pair.strip_prefix("after="));
    if after.is_some() && state.refuse_later_pages {
        return tiny_http::Response::from_data(b"{\"error\":\"io\"}".to_vec())
            .with_status_code(503);
    }
    let mut names: Vec<String> = std::fs::read_dir(spool)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names.retain(|name| after.is_none_or(|after| name.as_str() > after));
    let limit = state.page_limit.unwrap_or(1000);
    let mut next = None;
    if names.len() > limit {
        names.truncate(limit);
        next = names.last().cloned();
    }
    if let Some(forged) = &state.forged_next {
        next = Some(forged.clone());
    }
    tiny_http::Response::from_data(
        json!({ "results": names, "next_after": next })
            .to_string()
            .into_bytes(),
    )
    .with_status_code(200)
}

/// A loopback admin bridge answering as the gateway's does (a real HTTP
/// listener on 127.0.0.1, `100 Continue` included), its results a real
/// directory as the gateway's spool is, recording every request.
struct FakeBridge {
    url: String,
    results: PathBuf,
    state: Arc<std::sync::Mutex<BridgeState>>,
    server: Arc<tiny_http::Server>,
    serving: Option<std::thread::JoinHandle<()>>,
}

impl FakeBridge {
    fn start(results: PathBuf) -> Self {
        std::fs::create_dir_all(&results).expect("the results directory");
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").expect("listen"));
        let addr = server.server_addr().to_ip().expect("an IP address");
        let state = Arc::new(std::sync::Mutex::new(BridgeState::default()));
        let (listening, shared, spool) = (Arc::clone(&server), Arc::clone(&state), results.clone());
        let serving = std::thread::spawn(move || {
            for request in listening.incoming_requests() {
                Self::answer(&shared, &spool, request);
            }
        });
        Self {
            url: format!("http://{addr}"),
            results,
            state,
            server,
            serving: Some(serving),
        }
    }

    fn answer(
        state: &std::sync::Mutex<BridgeState>,
        spool: &Path,
        mut request: tiny_http::Request,
    ) {
        use tiny_http::{Header, Response};
        let method = request.method().as_str().to_string();
        let target = request.url().to_string();
        let authorized = request
            .headers()
            .iter()
            .filter(|header| header.field.equiv("Authorization"))
            .map(|header| header.value.as_str().to_string())
            .collect::<Vec<_>>()
            == [format!("Bearer {ADMIN_TOKEN}")];
        let mut body = Vec::new();
        // Says `100 Continue` to a client that expects it.
        let _ = request.as_reader().read_to_end(&mut body);
        let mut state = state.lock().unwrap();
        state
            .calls
            .push((method.clone(), target.clone(), authorized));
        let status = |code: u16| Response::from_data(Vec::new()).with_status_code(code);
        let response = if !authorized {
            status(401)
        } else if let Some(digest) = target.strip_prefix("/internal/v1/artifacts/") {
            match method.as_str() {
                "HEAD" => match state.artifacts.get(digest) {
                    Some(bytes) => status(200).with_header(
                        Header::from_bytes("Spawn-Artifact-Size", bytes.len().to_string()).unwrap(),
                    ),
                    None => status(404),
                },
                "PUT" => {
                    // Scripted short-body verdicts come first: the real
                    // gateway answers this after its body reader ends short
                    // and before any store write, so the digest need not
                    // match the (whole) body this fake read.
                    if state.short_body_puts > 0 {
                        state.short_body_puts -= 1;
                        Response::from_data(b"{\"error\":\"short_body\"}".to_vec())
                            .with_status_code(400)
                    } else if format!("sha256:{}", core_sha256(&body)) == digest {
                        state.artifacts.insert(digest.to_string(), body);
                        Response::from_data(b"{\"ok\":true}".to_vec()).with_status_code(200)
                    } else {
                        status(400)
                    }
                }
                _ => status(400),
            }
        } else if let Some(query) = target
            .strip_prefix("/internal/v1/results")
            .filter(|rest| method == "GET" && (rest.is_empty() || rest.starts_with('?')))
        {
            listing(spool, &state, query)
        } else if target == "/internal/v1/registry-manifest" && method == "PUT" {
            state.manifest = Some(body);
            status(200)
        } else if let Some(rest) = target.strip_prefix("/internal/v1/results/") {
            match (method.as_str(), rest.split_once('/')) {
                ("GET", Some(_)) if state.busy_reads > 0 => {
                    state.busy_reads -= 1;
                    Response::from_data(b"{\"error\":\"io\"}".to_vec()).with_status_code(503)
                }
                ("GET", Some((name, file))) => match std::fs::read(spool.join(name).join(file)) {
                    // Content-Length framed, as the gateway answers.
                    Ok(bytes) => Response::from_data(bytes)
                        .with_status_code(200)
                        .with_chunked_threshold(usize::MAX),
                    Err(_) => status(404),
                },
                ("DELETE", None) if state.refuse_deletes => status(503),
                ("DELETE", None) => match std::fs::remove_dir_all(spool.join(rest)) {
                    Ok(()) => status(200),
                    Err(_) => status(404),
                },
                _ => status(400),
            }
        } else {
            status(404)
        };
        drop(state);
        let _ = request.respond(response);
    }

    /// The requests since the last look, as `METHOD target`; every one
    /// carried the token.
    fn take_calls(&self) -> Vec<String> {
        let calls = std::mem::take(&mut self.state.lock().unwrap().calls);
        calls
            .into_iter()
            .map(|(method, target, authorized)| {
                assert!(authorized, "{method} {target} without the token");
                format!("{method} {target}")
            })
            .collect()
    }

    fn bridge(&self, dir: &Path) -> remote::AdminBridge {
        remote::AdminBridge::new(&self.url, &token_file(dir, ADMIN_TOKEN)).expect("the bridge")
    }
}

impl Drop for FakeBridge {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(serving) = self.serving.take() {
            let _ = serving.join();
        }
    }
}

fn core_sha256(bytes: &[u8]) -> String {
    spawn_core::node_proto::codec::sha256_hex(bytes)
}

/// A long deadline for a test's read.
fn soon() -> Instant {
    Instant::now() + Duration::from_mins(1)
}

/// A node's stored result for `job` at `epoch` in the spool `results`.
fn store_one(results: &Path, job: &str, epoch: i64) -> (ResultMeta, Vec<u8>) {
    let (meta, log) = fixtures::meta(
        job,
        epoch,
        Some(0),
        Some(fixtures::verdict_on("accepted", fixtures::BASE, fixtures::CANDIDATE).as_str()),
        "| out\n",
        "warn\n",
        Some(&fixtures::job_inputs()),
    );
    fixtures::store_result(results, &meta, &log);
    (meta, log)
}

/// The integrator's side of the bridge against a real loopback listener:
/// an artifact is uploaded once (a second publication is one `HEAD`, the
/// cache hit), nothing stays staged here, the registry manifest is put, a
/// node's result is read back and its spool reclaimed; a wrong token is
/// refused.
#[test]
#[allow(clippy::too_many_lines)]
fn artifacts_and_results_go_through_a_loopback_admin_bridge() {
    let dir = Scratch::new("admin-bridge");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let bridge = fake.bridge(&dir.0);
    let staging = dir.0.join("staging");
    let artifacts = remote::Artifacts::bridged(staging.clone(), bridge.clone());

    // An artifact: a miss, so uploaded (after 100 Continue).
    let source = dir.0.join("package-lock.json");
    let content: Vec<u8> = (0..200_000_u32).map(|n| (n % 247) as u8).collect();
    std::fs::write(&source, &content).unwrap();
    let first = artifacts.put_copy(&source, &|| false).expect("published");
    let target = format!("/internal/v1/artifacts/{}", first.digest);
    assert_eq!(first.size, content.len() as u64);
    assert_eq!(
        fake.take_calls(),
        [format!("HEAD {target}"), format!("PUT {target}")]
    );
    assert_eq!(
        fake.state
            .lock()
            .unwrap()
            .artifacts
            .get(&first.digest.to_string()),
        Some(&content),
        "the exact bytes"
    );
    // Again: the gateway holds it, so a HEAD and no upload.
    let second = artifacts
        .put_copy(&source, &|| false)
        .expect("published again");
    assert_eq!(first, second);
    assert_eq!(fake.take_calls(), [format!("HEAD {target}")]);
    // Nothing kept here but the scratch directory.
    assert!(!staging.join("sha256").exists());
    let left: Vec<_> = std::fs::read_dir(staging.join(".tmp")).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");

    // The registry: its pack uploaded, the manifest put.
    let cargo = cargo_home(&dir.0);
    let manifest = artifacts
        .registry_manifest(&cargo, &|| false)
        .expect("the manifest");
    let pack = format!("/internal/v1/artifacts/{}", manifest.pack.digest);
    assert_eq!(
        fake.take_calls(),
        [
            format!("HEAD {pack}"),
            format!("PUT {pack}"),
            "PUT /internal/v1/registry-manifest".to_string(),
        ]
    );
    assert_eq!(
        fake.state.lock().unwrap().manifest.as_deref(),
        Some(format!("{}\n", manifest.to_json()).as_bytes())
    );
    assert!(!staging.join(remote::REGISTRY_MANIFEST).exists());
    // Again: the cached pack is still on the gateway (a HEAD), the
    // manifest put again.
    assert_eq!(
        artifacts.registry_manifest(&cargo, &|| false).unwrap(),
        manifest
    );
    assert_eq!(
        fake.take_calls(),
        [
            format!("HEAD {pack}"),
            "PUT /internal/v1/registry-manifest".to_string(),
        ]
    );

    // A node's result, read back over the bridge and reclaimed.
    let job = "gate-0123456789ab-k3x9q2ma";
    let (meta, log) = store_one(&fake.results, job, 3);
    let spool = remote::Spool::Bridge(bridge);
    let stored = spool
        .read_stored(job, 3, soon(), &|| false)
        .expect("read back");
    assert_eq!(stored.meta, meta);
    assert_eq!(stored.log, log);
    assert!(
        matches!(
            spool.read_stored(job, 2, soon(), &|| false),
            Err(remote::Unread::Unreadable(_))
        ),
        "another epoch: missing, the node's"
    );
    spool.reclaim(job, 3, &|| false);
    assert_eq!(
        fake.take_calls(),
        [
            format!("GET /internal/v1/results/{job}.3/meta.json"),
            format!("GET /internal/v1/results/{job}.3/log"),
            format!("GET /internal/v1/results/{job}.2/meta.json"),
            format!("DELETE /internal/v1/results/{job}.3"),
        ]
    );
    assert!(!fake.results.join(format!("{job}.3")).exists(), "reclaimed");
    assert!(
        spool.read_stored(job, 3, soon(), &|| false).is_err(),
        "gone"
    );
    spool.reclaim(job, 3, &|| false);
    let _ = fake.take_calls();

    // Another token: refused, and said without the token.
    let other = "another-token-of-enough-length";
    let wrong = remote::AdminBridge::new(&fake.url, &token_file(&dir.0, other)).unwrap();
    let refused = wrong.head_artifact(&first.digest, soon()).expect_err("401");
    assert!(matches!(refused, remote::BridgeFault::Permanent(_)));
    let refused = refused.to_string();
    assert!(refused.contains("401"), "{refused}");
    assert!(!refused.contains(other) && !refused.contains(ADMIN_TOKEN));
    let calls = std::mem::take(&mut fake.state.lock().unwrap().calls);
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].2, "sent without the bridge's token");
}

/// A `400 short_body` on the first artifact PUT is the gateway's verdict
/// when the body arrives short of Content-Length (a tunnel truncation, a
/// reset, or the body deadline): it stores nothing. The publication is
/// content-addressed and idempotent, so the client retries on a fresh
/// connection (a fresh HEAD first) and the retry lands the exact bytes.
/// This is the production `integrate: task N: ... 400 short_body` failure
/// that used to fall back to the local control-plane judge.
#[test]
fn a_short_body_put_is_retried_on_a_fresh_connection_and_then_lands() {
    let dir = Scratch::new("admin-short-body-retry-ok");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let bridge = fake.bridge(&dir.0);
    let staging = dir.0.join("staging");
    let artifacts = remote::Artifacts::bridged(staging, bridge);

    let source = dir.0.join("controller-pack.tar");
    let content: Vec<u8> = (0..500_000_u32)
        .map(|n| (n.wrapping_mul(31) % 251) as u8)
        .collect();
    std::fs::write(&source, &content).unwrap();

    // The first PUT is cut short exactly as the faulting tunnel does;
    // every later PUT is the real content-addressed success.
    fake.state.lock().unwrap().short_body_puts = 1;

    let published = artifacts
        .put_copy(&source, &|| false)
        .expect("the retried publish lands after one short_body");
    let target = format!("/internal/v1/artifacts/{}", published.digest);
    assert_eq!(published.size, content.len() as u64);
    assert_eq!(
        fake.take_calls(),
        [
            format!("HEAD {target}"),
            format!("PUT {target}"),  // first try: 400 short_body
            format!("HEAD {target}"), // retry: fresh connection, HEAD again
            format!("PUT {target}"),  // retry: whole body, 200
        ]
    );
    let state = fake.state.lock().unwrap();
    assert_eq!(state.short_body_puts, 0, "the scripted fault was consumed");
    assert_eq!(
        state.artifacts.get(&published.digest.to_string()),
        Some(&content),
        "the retry uploaded the exact bytes under the content name"
    );
}

/// When every publication try is answered `400 short_body`, the bounded
/// loop stops after the configured number of HEAD+PUT pairs and the
/// returned error keeps the bridge's exact production diagnostic (so the
/// journal line and any alerting stay grep-stable); nothing is stored.
#[test]
fn publish_stops_after_the_bounded_short_body_tries_and_keeps_the_diagnostic() {
    let tries = remote::ADMIN_PUBLISH_TRIES as usize;
    let dir = Scratch::new("admin-short-body-retry-exhaust");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let bridge = fake.bridge(&dir.0);
    let staging = dir.0.join("staging");
    let artifacts = remote::Artifacts::bridged(staging, bridge);

    let source = dir.0.join("controller-pack.tar");
    let content: Vec<u8> = (0..123_456_u32).map(|n| (n % 251) as u8).collect();
    std::fs::write(&source, &content).unwrap();
    let digest = format!("sha256:{}", core_sha256(&content));
    let target = format!("/internal/v1/artifacts/{digest}");

    fake.state.lock().unwrap().short_body_puts = tries;

    let error = artifacts
        .put_copy(&source, &|| false)
        .expect_err("every try short: the publish must fail");
    assert!(
        error.contains(&format!("the admin bridge PUT {target}: 400 short_body")),
        "the exhausted error must stay the exact production string: {error}"
    );
    let expected_calls: Vec<String> = (0..tries)
        .flat_map(|_| [format!("HEAD {target}"), format!("PUT {target}")])
        .collect();
    assert_eq!(fake.take_calls(), expected_calls);
    assert!(
        !fake.state.lock().unwrap().artifacts.contains_key(&digest),
        "the gateway stores nothing when every PUT is short"
    );
}

/// A gateway busy (`503`) or a tunnel's blip while a result is read is
/// tried again within the judging's deadline, never the node's fault; past
/// the deadline it is [`remote::Unread::Unreached`], and nothing is
/// removed.
#[test]
fn transient_bridge_trouble_is_tried_again_and_never_the_nodes_fault() {
    let dir = Scratch::new("admin-retry");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let spool = remote::Spool::Bridge(fake.bridge(&dir.0));
    let job = "gate-0123456789ab-k3x9q2ma";
    let (meta, _) = store_one(&fake.results, job, 1);
    fake.state.lock().unwrap().busy_reads = 2;
    let stored = spool
        .read_stored(job, 1, soon(), &|| false)
        .expect("read on the third try");
    assert_eq!(stored.meta, meta);
    let calls = fake.take_calls();
    let meta_reads = format!("GET /internal/v1/results/{job}.1/meta.json");
    assert_eq!(
        calls.iter().filter(|call| **call == meta_reads).count(),
        3,
        "{calls:?}"
    );

    fake.state.lock().unwrap().busy_reads = usize::MAX;
    let started = Instant::now();
    let unread = spool.read_stored(
        job,
        1,
        Instant::now() + Duration::from_millis(1200),
        &|| false,
    );
    assert!(
        matches!(unread, Err(remote::Unread::Unreached(_))),
        "{unread:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "within its deadline"
    );
    assert!(
        fake.take_calls()
            .iter()
            .all(|call| call.starts_with("GET ")),
        "nothing removed"
    );
    assert!(fake.results.join(format!("{job}.1")).exists());

    // Nobody listening at all: transient too.
    let gone = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        remote::Spool::Bridge(
            remote::AdminBridge::new(&format!("http://{addr}"), &token_file(&dir.0, ADMIN_TOKEN))
                .unwrap(),
        )
    };
    let unread = gone.read_stored(job, 1, Instant::now() + Duration::from_millis(700), &|| {
        false
    });
    assert!(
        matches!(unread, Err(remote::Unread::Unreached(_))),
        "{unread:?}"
    );
}

/// A remote agent's result through the admin bridge (AR-5C §3.5): one the
/// gateway does not hold is unreadable (a completed job's result is
/// stored before its completion, so it was lost); a stored one is listed,
/// its metadata, log and bundle staged here whole, the bundle streamed to
/// a file; once settled, it is removed from the gateway's spool (`DELETE`)
/// and no longer listed. A bundle the gateway no longer has is none
/// staged, which the bundle's check refuses.
#[test]
fn an_agent_result_is_read_through_the_bridge_and_removed_once_settled() {
    let dir = Scratch::new("admin-agent");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let spool = remote::Spool::Bridge(fake.bridge(&dir.0));
    let job = "agent-0123456789ab-k3x9q2ma";
    let staging = dir.0.join("staging");
    let lost = spool.agent_result(job, 1, &staging);
    assert!(
        matches!(lost, Err(remote::Unread::Unreadable(_))),
        "{lost:?}"
    );
    let bundle = b"# v2 git bundle\nthe agent's work\n".to_vec();
    let (mut meta, log) = fixtures::meta(job, 1, Some(0), None, "| session\n", "", None);
    meta.agent_return = Some(spawn_core::node_proto::result::AgentReturn {
        base: fixtures::BASE.to_string(),
        head: fixtures::CANDIDATE.to_string(),
        bundle_bytes: bundle.len() as u64,
        bundle_sha256: core_sha256(&bundle),
        report: "done".to_string(),
    });
    fixtures::store_result(&fake.results, &meta, &log);
    let stored = fake.results.join(format!("{job}.1"));
    std::fs::write(stored.join("bundle"), &bundle).expect("the bundle");
    let listed = spool.agent_results_left().expect("listed");
    assert_eq!(listed, [(job.to_string(), 1)]);
    fake.take_calls();
    let read = spool.agent_result(job, 1, &staging).expect("read");
    assert_eq!(read, staging);
    assert_eq!(
        std::fs::read(staging.join("bundle")).expect("staged"),
        bundle
    );
    assert_eq!(std::fs::read(staging.join("log")).expect("staged"), log);
    let mut line = meta.to_bytes();
    line.push(b'\n');
    assert_eq!(
        std::fs::read(staging.join("meta.json")).expect("staged"),
        line
    );
    let results = format!("/internal/v1/results/{job}.1");
    assert_eq!(
        fake.take_calls(),
        [
            format!("GET {results}/meta.json"),
            format!("GET {results}/log"),
            format!("GET {results}/bundle"),
        ]
    );
    assert!(spool.remove_agent_result(job, 1), "removed");
    assert!(!stored.exists(), "removed from the gateway's spool");
    assert_eq!(fake.take_calls(), [format!("DELETE {results}")]);
    assert!(spool.agent_results_left().expect("listed").is_empty());

    fixtures::store_result(&fake.results, &meta, &log);
    std::fs::remove_dir_all(&staging).expect("a fresh staging");
    let read = spool.agent_result(job, 1, &staging).expect("read");
    assert_eq!(read, staging);
    assert!(!staging.join("bundle").exists(), "no bundle staged");
}

/// The integrator's sweep of the remote agents' results through the admin
/// bridge (AR-5C): it lists what the gateway's spool holds and removes each
/// agent result whose job has moved past its epoch (here with no copy of
/// the result left in the ledger, as after a spill to L1), leaving the
/// current epoch's and every gate's; a removal the gateway refused is
/// tried again on the next pass.
#[test]
fn the_bridge_sweep_removes_settled_agent_results_and_retries_a_refused_delete() {
    let ledger = Ledger::new("agent_sweep_bridge");
    let dir = Scratch::new("agent-sweep-bridge");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let token = token_file(&dir.0, ADMIN_TOKEN)
        .to_string_lossy()
        .to_string();
    let url = fake.url.clone();
    let lookup = move |name: &str| match name {
        remote::ADMIN_URL_ENV => Some(url.clone()),
        remote::ADMIN_TOKEN_FILE_ENV => Some(token.clone()),
        _ => None,
    };
    let root = dir.0.join("host");
    let results = super::AgentResults::configured(&root, &lookup)
        .expect("the settings")
        .expect("a spool");
    let job = "agent-0123456789ab-k3x9q2ma";
    let spec = spawn_postgres::RemoteJobSpec {
        job_id: job.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(42),
        spec: json!({"timeout_s": 14_400,
                     "inputs": {"engine": "claude", "terminal": job,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": "interactive"}}),
        requires: std::collections::BTreeMap::new(),
        cost: std::collections::BTreeMap::from([("agent_claude".to_string(), 1)]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: Some("mac24".to_string()),
        required_labels: Vec::new(),
    };
    ledger.store.remote_job_enqueue(&spec).expect("queued");
    // Its result at epoch 1 was judged and the job moved on to epoch 2,
    // with no copy of that result left in the ledger.
    ledger
        .admin()
        .execute(
            "update spawn_remote_jobs set lease_epoch = 2, result = null where job_id = $1",
            &[&job],
        )
        .expect("moved on");
    let gate = "gate-0123456789ab-k3x9q2ma.1";
    for name in [format!("{job}.1"), format!("{job}.2"), gate.to_string()] {
        std::fs::create_dir_all(fake.results.join(&name)).expect("a stored result");
    }
    fake.state.lock().unwrap().refuse_deletes = true;
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    assert!(
        fake.results.join(format!("{job}.1")).exists(),
        "refused: kept"
    );
    let calls = fake.take_calls();
    assert!(
        calls.contains(&"GET /internal/v1/results".to_string()),
        "{calls:?}"
    );
    let delete = format!("DELETE /internal/v1/results/{job}.1");
    assert!(calls.contains(&delete), "{calls:?}");
    fake.state.lock().unwrap().refuse_deletes = false;
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    assert!(!fake.results.join(format!("{job}.1")).exists(), "swept");
    assert!(
        fake.results.join(format!("{job}.2")).exists(),
        "its current epoch"
    );
    assert!(
        fake.results.join(gate).exists(),
        "a gate's is the gate path's"
    );
    assert!(fake.take_calls().contains(&delete));
}

/// The admin bridge's listing read a page at a time (AR-5C §3.5): the
/// client follows `next_after` until the gateway names none, so a spool
/// holding more results than one page lists every one of them once, in
/// order; a page of one ends the walk on its own.
#[test]
fn the_bridge_lists_every_stored_result_a_page_at_a_time() {
    let dir = Scratch::new("admin-pages");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let stored = [
        "agent-a.1",
        "agent-b.1",
        "agent-b.2",
        "agent-c.4",
        "gate-1.3",
    ];
    for name in stored {
        std::fs::create_dir_all(fake.results.join(name)).expect("a stored result");
    }
    fake.state.lock().unwrap().page_limit = Some(2);
    let bridge = fake.bridge(&dir.0);
    let listed = bridge
        .list_results(Instant::now() + Duration::from_secs(10), &|| false)
        .expect("listed");
    assert_eq!(listed, stored, "every result once, in order");
    assert_eq!(
        fake.take_calls(),
        [
            "GET /internal/v1/results",
            "GET /internal/v1/results?after=agent-b.1",
            "GET /internal/v1/results?after=agent-c.4",
        ]
    );
    fake.state.lock().unwrap().page_limit = Some(stored.len());
    let whole = bridge
        .list_results(Instant::now() + Duration::from_secs(10), &|| false)
        .expect("listed");
    assert_eq!(whole, stored);
    assert_eq!(fake.take_calls(), ["GET /internal/v1/results"], "one page");
}

/// The integrator's sweep over a listing longer than one page: the stale
/// epochs of an agent job named on the later pages are removed as those
/// on the first are, its current epoch and a gate's result kept.
#[test]
fn the_bridge_sweep_removes_settled_results_named_past_the_first_page() {
    let ledger = Ledger::new("agent_sweep_pages");
    let dir = Scratch::new("agent-sweep-pages");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let token = token_file(&dir.0, ADMIN_TOKEN)
        .to_string_lossy()
        .to_string();
    let url = fake.url.clone();
    let lookup = move |name: &str| match name {
        remote::ADMIN_URL_ENV => Some(url.clone()),
        remote::ADMIN_TOKEN_FILE_ENV => Some(token.clone()),
        _ => None,
    };
    let root = dir.0.join("host");
    let results = super::AgentResults::configured(&root, &lookup)
        .expect("the settings")
        .expect("a spool");
    let job = "agent-0123456789ab-p4g3s5wk";
    let spec = spawn_postgres::RemoteJobSpec {
        job_id: job.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(42),
        spec: json!({"timeout_s": 14_400,
                     "inputs": {"engine": "claude", "terminal": job,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": "interactive"}}),
        requires: std::collections::BTreeMap::new(),
        cost: std::collections::BTreeMap::from([("agent_claude".to_string(), 1)]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: Some("mac24".to_string()),
        required_labels: Vec::new(),
    };
    ledger.store.remote_job_enqueue(&spec).expect("queued");
    ledger
        .admin()
        .execute(
            "update spawn_remote_jobs set lease_epoch = 4, result = null where job_id = $1",
            &[&job],
        )
        .expect("moved on");
    let gate = "gate-0123456789ab-k3x9q2ma.1";
    let mut stored: Vec<String> = (1..=4).map(|epoch| format!("{job}.{epoch}")).collect();
    stored.push(gate.to_string());
    for name in &stored {
        std::fs::create_dir_all(fake.results.join(name)).expect("a stored result");
    }
    fake.state.lock().unwrap().page_limit = Some(1);
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    let calls = fake.take_calls();
    for epoch in 1..=3 {
        assert!(
            !fake.results.join(format!("{job}.{epoch}")).exists(),
            "epoch {epoch}: swept"
        );
        let delete = format!("DELETE /internal/v1/results/{job}.{epoch}");
        assert!(calls.contains(&delete), "{calls:?}");
    }
    assert!(
        fake.results.join(format!("{job}.4")).exists(),
        "its current epoch"
    );
    assert!(
        fake.results.join(gate).exists(),
        "a gate's is the gate path's"
    );
    for after in &stored[..stored.len() - 1] {
        let page = format!("GET /internal/v1/results?after={after}");
        assert!(calls.contains(&page), "{page}: {calls:?}");
    }
}

/// An agent job of task 42 attended on Mac24, as a delivery queues it.
fn attended_agent_job(job: &str) -> spawn_postgres::RemoteJobSpec {
    spawn_postgres::RemoteJobSpec {
        job_id: job.to_string(),
        kind: RemoteJobKind::Agent,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: Some(42),
        spec: json!({"timeout_s": 14_400,
                     "inputs": {"engine": "claude", "terminal": job,
                                "workspace": {"repo": "spawn", "base": "c".repeat(40)},
                                "prompt_mode": "interactive"}}),
        requires: std::collections::BTreeMap::new(),
        cost: std::collections::BTreeMap::from([("agent_claude".to_string(), 1)]),
        base_commit: Some("c".repeat(40)),
        max_attempts: None,
        queue_wait_ms: None,
        attended_on: Some("mac24".to_string()),
        required_labels: Vec::new(),
    }
}

/// The gateway's spool lock and listing page as this crate names them
/// (it does not depend on the gateway's crate): the very names the gateway
/// declares.
#[test]
fn the_spool_lock_and_page_are_the_gateways() {
    let results = include_str!("../../../spawn-node-gateway/src/results.rs");
    let admin = include_str!("../../../spawn-node-gateway/src/admin.rs");
    assert!(results.contains(&format!(
        "pub const SPOOL_LOCK: &str = \"{}\";",
        remote::SPOOL_LOCK
    )));
    assert!(admin.contains(&format!(
        "pub const RESULTS_PAGE: usize = {};",
        remote::RESULTS_PAGE
    )));
}

/// A listing page whose next name is no result's name, or does not move
/// past the page it follows, or is not the page's last name (an empty
/// page naming one included), is the gateway's fault (permanent): never
/// followed, so a sweep never loops, skips or asks for a forged target.
#[test]
fn a_listing_page_naming_no_result_or_no_progress_is_never_followed() {
    let dir = Scratch::new("admin-forged");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    for name in ["agent-a.1", "agent-b.1", "agent-c.1"] {
        std::fs::create_dir_all(fake.results.join(name)).expect("a stored result");
    }
    let bridge = fake.bridge(&dir.0);
    let deadline = || Instant::now() + Duration::from_secs(10);
    for (after, forged) in [
        (None, "agent-a"),
        (None, "../agent-a.1"),
        (None, "agent-a.01"),
        (None, "agent a.1"),
        (Some("agent-b.1"), "agent-a.1"),
        (Some("agent-b.1"), "agent-b.1"),
        (None, "agent-b.1"),
        (Some("agent-c.1"), "agent-d.1"),
    ] {
        fake.state.lock().unwrap().forged_next = Some(forged.to_string());
        let page = bridge.list_results_page(after, deadline(), &|| false);
        assert!(
            matches!(page, Err(remote::BridgeFault::Permanent(_))),
            "{after:?} then {forged:?}: {page:?}"
        );
    }
    fake.state.lock().unwrap().forged_next = Some("agent-c.1".to_string());
    let page = bridge
        .list_results_page(Some("agent-b.1"), deadline(), &|| false)
        .expect("a page");
    assert_eq!(page.next_after.as_deref(), Some("agent-c.1"));
}

/// A sweep that stops at its page cap resumes on the next pass where it
/// stopped (its cursor kept under the integrator's root), so settled
/// results behind ones that cannot be removed yet are reached; once a pass
/// reaches the end of the listing the cursor is removed and the next pass
/// starts from the first name again.
#[test]
fn a_sweep_capped_by_its_pages_resumes_where_it_stopped() {
    let ledger = Ledger::new("agent_sweep_cursor");
    let dir = Scratch::new("agent-sweep-cursor");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let token = token_file(&dir.0, ADMIN_TOKEN)
        .to_string_lossy()
        .to_string();
    let url = fake.url.clone();
    let lookup = move |name: &str| match name {
        remote::ADMIN_URL_ENV => Some(url.clone()),
        remote::ADMIN_TOKEN_FILE_ENV => Some(token.clone()),
        _ => None,
    };
    let root = dir.0.join("host");
    let results = super::AgentResults::configured(&root, &lookup)
        .expect("the settings")
        .expect("a spool");
    // First in the listing, a job still at its epoch: never removed.
    let running = "agent-0123456789ab-aaaaaaaa";
    let settled = "agent-0123456789ab-zzzzzzzz";
    for (job, epoch) in [(running, 1_i64), (settled, 5)] {
        ledger
            .store
            .remote_job_enqueue(&attended_agent_job(job))
            .expect("queued");
        ledger
            .admin()
            .execute(
                "update spawn_remote_jobs set lease_epoch = $2 where job_id = $1",
                &[&job, &epoch],
            )
            .expect("its epoch");
    }
    let names: Vec<String> = std::iter::once(format!("{running}.1"))
        .chain((1..=3).map(|epoch| format!("{settled}.{epoch}")))
        .collect();
    for name in &names {
        std::fs::create_dir_all(fake.results.join(name)).expect("a stored result");
    }
    fake.state.lock().unwrap().page_limit = Some(1);
    let cursor = root.join(".remote-agent").join("sweep.cursor");
    let read_cursor = || {
        std::fs::read_to_string(&cursor)
            .ok()
            .map(|text| text.trim().to_string())
    };
    // One page a pass: the running job's result, then one settled each.
    crate::agent_jobs::sweep_up_to(&ledger.store, &root, &results, 1);
    assert_eq!(read_cursor().as_deref(), Some(names[0].as_str()));
    for (pass, name) in names[1..].iter().enumerate() {
        crate::agent_jobs::sweep_up_to(&ledger.store, &root, &results, 1);
        assert!(
            !fake.results.join(name).exists(),
            "pass {pass}: {name} swept"
        );
    }
    assert!(
        fake.results.join(&names[0]).exists(),
        "the running job's kept"
    );
    assert_eq!(read_cursor(), None, "the end reached: the cursor removed");
    // From the first name again.
    fake.take_calls();
    crate::agent_jobs::sweep_up_to(&ledger.store, &root, &results, 1);
    assert_eq!(fake.take_calls(), ["GET /internal/v1/results"]);
}

/// A cursor the listing fails from, no page read, is kept with its count
/// of failed passes; at the third in a row it is dropped, and the next
/// pass lists from the first name, reaching the settled results before it.
/// A pass that read a page before its listing failed counts none.
#[test]
fn a_cursor_the_listing_keeps_failing_from_is_dropped_after_three_passes() {
    let ledger = Ledger::new("agent_sweep_failures");
    let dir = Scratch::new("agent-sweep-failures");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let token = token_file(&dir.0, ADMIN_TOKEN)
        .to_string_lossy()
        .to_string();
    let url = fake.url.clone();
    let lookup = move |name: &str| match name {
        remote::ADMIN_URL_ENV => Some(url.clone()),
        remote::ADMIN_TOKEN_FILE_ENV => Some(token.clone()),
        _ => None,
    };
    let root = dir.0.join("host");
    let results = super::AgentResults::configured(&root, &lookup)
        .expect("the settings")
        .expect("a spool");
    let settled = "agent-0123456789ab-aaaaaaaa";
    ledger
        .store
        .remote_job_enqueue(&attended_agent_job(settled))
        .expect("queued");
    ledger
        .admin()
        .execute(
            "update spawn_remote_jobs set lease_epoch = 5 where job_id = $1",
            &[&settled],
        )
        .expect("its epoch");
    let early = fake.results.join(format!("{settled}.1"));
    std::fs::create_dir_all(&early).expect("a stored result");
    fake.state.lock().unwrap().refuse_later_pages = true;
    let cursor = root.join(".remote-agent").join("sweep.cursor");
    std::fs::create_dir_all(cursor.parent().expect("its directory")).expect("the directory");
    let past = "agent-0123456789ab-mmmmmmmm.1";
    std::fs::write(&cursor, format!("{past}\n")).expect("a cursor of one line");
    for failures in 1..=2 {
        crate::agent_jobs::sweep_up_to(&ledger.store, &root, &results, 4);
        assert_eq!(
            std::fs::read_to_string(&cursor).ok(),
            Some(format!("{past}\n{failures}\n")),
            "kept, counted"
        );
        assert!(early.exists(), "never reached from the cursor");
    }
    crate::agent_jobs::sweep_up_to(&ledger.store, &root, &results, 4);
    assert!(!cursor.exists(), "dropped at the third failed pass");
    assert!(early.exists());
    crate::agent_jobs::sweep_up_to(&ledger.store, &root, &results, 4);
    assert!(!early.exists(), "swept from the first name");
    assert!(!cursor.exists(), "the end reached");

    // A page read, then the listing failed: the cursor kept, no failure.
    let names = [
        "agent-0123456789ab-bbbbbbbb.1",
        "agent-0123456789ab-cccccccc.1",
    ];
    for name in names {
        std::fs::create_dir_all(fake.results.join(name)).expect("a stored result");
    }
    fake.state.lock().unwrap().page_limit = Some(1);
    crate::agent_jobs::sweep_up_to(&ledger.store, &root, &results, 4);
    assert_eq!(
        std::fs::read_to_string(&cursor).ok(),
        Some(format!("{}\n", names[0]))
    );
}

/// A listing page is believed only whole: result names, strictly
/// ascending, past the cursor, and a next name that is exactly its last
/// (none on an empty page, none past a name it did not list).
#[test]
fn a_listing_page_is_believed_only_ascending_past_its_cursor_to_its_last_name() {
    let names = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
    let ok = [
        (None, names(&[]), None),
        (None, names(&["agent-a.1", "agent-b.1"]), Some("agent-b.1")),
        (Some("agent-a.1"), names(&["agent-b.1", "gate-1.2"]), None),
    ];
    for (after, page, next) in ok {
        assert_eq!(
            remote::page_problem(after, &page, next),
            None,
            "{after:?} {page:?} {next:?}"
        );
    }
    let refused = [
        (
            None,
            names(&[]),
            Some("agent-a.1"),
            "an empty page naming a next",
        ),
        (
            None,
            names(&["agent-a.1", "agent-b.1"]),
            Some("agent-c.1"),
            "a next past its last name",
        ),
        (
            None,
            names(&["agent-a.1", "agent-b.1"]),
            Some("agent-a.1"),
            "a next before its last name",
        ),
        (None, names(&["agent-b.1", "agent-a.1"]), None, "unsorted"),
        (None, names(&["agent-a.1", "agent-a.1"]), None, "repeated"),
        (
            Some("agent-b.1"),
            names(&["agent-a.1"]),
            None,
            "behind its cursor",
        ),
        (
            Some("agent-b.1"),
            names(&["agent-b.1"]),
            None,
            "at its cursor",
        ),
        (None, names(&["agent-a"]), None, "no result's name"),
        (None, names(&["../agent-a.1"]), None, "no result's name"),
    ];
    for (after, page, next, case) in refused {
        assert!(
            remote::page_problem(after, &page, next).is_some(),
            "{case}: {after:?} {page:?} {next:?}"
        );
    }
}

/// The sweep removes each page's settled results before it asks for the
/// next: a later page the gateway fails leaves the first page's removed
/// and the rest for the next pass, which removes them.
#[test]
fn the_bridge_sweep_removes_each_pages_settled_results_before_a_later_page_fails() {
    let ledger = Ledger::new("agent_sweep_fail");
    let dir = Scratch::new("agent-sweep-fail");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let token = token_file(&dir.0, ADMIN_TOKEN)
        .to_string_lossy()
        .to_string();
    let url = fake.url.clone();
    let lookup = move |name: &str| match name {
        remote::ADMIN_URL_ENV => Some(url.clone()),
        remote::ADMIN_TOKEN_FILE_ENV => Some(token.clone()),
        _ => None,
    };
    let root = dir.0.join("host");
    let results = super::AgentResults::configured(&root, &lookup)
        .expect("the settings")
        .expect("a spool");
    let job = "agent-0123456789ab-f7r2n4qe";
    ledger
        .store
        .remote_job_enqueue(&attended_agent_job(job))
        .expect("queued");
    ledger
        .admin()
        .execute(
            "update spawn_remote_jobs set lease_epoch = 4, result = null where job_id = $1",
            &[&job],
        )
        .expect("moved on");
    for epoch in 1..=4 {
        std::fs::create_dir_all(fake.results.join(format!("{job}.{epoch}")))
            .expect("a stored result");
    }
    {
        let mut state = fake.state.lock().unwrap();
        state.page_limit = Some(1);
        state.refuse_later_pages = true;
    }
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    let calls = fake.take_calls();
    assert!(
        !fake.results.join(format!("{job}.1")).exists(),
        "the first page's: removed"
    );
    assert!(calls.contains(&format!("DELETE /internal/v1/results/{job}.1")));
    assert!(calls.contains(&format!("GET /internal/v1/results?after={job}.1")));
    for epoch in 2..=3 {
        assert!(
            fake.results.join(format!("{job}.{epoch}")).exists(),
            "epoch {epoch}: past the failed page, kept for the next pass"
        );
    }
    fake.state.lock().unwrap().refuse_later_pages = false;
    assert!(crate::agent_jobs::collect(&ledger.store, &root, &results, &|_| None).is_empty());
    for epoch in 2..=3 {
        assert!(
            !fake.results.join(format!("{job}.{epoch}")).exists(),
            "epoch {epoch}: swept on the next pass"
        );
    }
    assert!(
        fake.results.join(format!("{job}.4")).exists(),
        "its current epoch"
    );
}

/// A loopback server answering each connection in turn with the next of
/// its scripted answers as soon as the request's head is in, then keeping
/// what else the client sent (a body sent after a refusal would show).
struct Scripted {
    url: String,
    seen: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    /// Each answered connection's request line (`METHOD target HTTP/1.1`),
    /// in acceptance order.
    lines: Arc<std::sync::Mutex<Vec<String>>>,
    serving: Option<std::thread::JoinHandle<()>>,
}

impl Scripted {
    fn start(answers: Vec<String>) -> Self {
        Self::lingering(answers, Duration::from_millis(500))
    }

    /// As [`Self::start`], keeping each connection open up to `linger`
    /// after its answer (until the client closes it).
    fn lingering(answers: Vec<String>, linger: Duration) -> Self {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept_lines = Arc::clone(&lines);
        let serving = std::thread::spawn(move || {
            for answer in answers {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let request_line = head
                    .split(|b| *b == b'\r')
                    .next()
                    .map(|line| String::from_utf8_lossy(line).into_owned())
                    .unwrap_or_default();
                kept_lines.lock().unwrap().push(request_line);
                let _ = stream.write_all(answer.as_bytes());
                stream.set_read_timeout(Some(linger)).unwrap();
                let mut rest = Vec::new();
                let _ = stream.read_to_end(&mut rest);
                kept.lock().unwrap().push(rest);
            }
        });
        Self {
            url,
            seen,
            lines,
            serving: Some(serving),
        }
    }

    /// What came after each request's head, once every answer is given.
    fn finish(mut self) -> Vec<Vec<u8>> {
        if let Some(serving) = self.serving.take() {
            serving.join().unwrap();
        }
        std::mem::take(&mut *self.seen.lock().unwrap())
    }

    /// Like [`Self::finish`], additionally returning each connection's
    /// request line (`METHOD target HTTP/1.1`) in acceptance order.
    fn finish_trace(mut self) -> (Vec<Vec<u8>>, Vec<String>) {
        if let Some(serving) = self.serving.take() {
            serving.join().unwrap();
        }
        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        let lines = std::mem::take(&mut *self.lines.lock().unwrap());
        (seen, lines)
    }
}

/// An answer of `status` with a JSON body.
fn scripted_answer(status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Whatever\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// What the client believes of the bridge's answers: a refusal sent
/// before a `PUT`'s body ends it with no body sent; an answer framed two
/// ways, or by a repeated length, is malformed; only an allowlisted error
/// code of an answer is ever shown. Reading a result, only a `404` is
/// evidence against it (the node's, [`remote::Unread::Unreadable`]): a
/// refusal, an unexpected status or a malformed answer is the bridge's
/// ([`remote::Unread::Unreached`]), and nothing is settled on it.
#[test]
#[allow(clippy::too_many_lines)]
fn the_bridges_answers_are_framed_strictly_and_said_without_their_bodies() {
    let dir = Scratch::new("admin-answers");
    let staged = dir.0.join("staged");
    std::fs::write(&staged, vec![1_u8; 4 * 1024 * 1024]).unwrap();
    let digest = spawn_cas::Digest::parse(&format!(
        "sha256:{}",
        core_sha256(&std::fs::read(&staged).unwrap())
    ))
    .unwrap();
    let published = remote::Published {
        digest,
        size: 4 * 1024 * 1024,
    };

    // HEAD misses; the PUT is refused as soon as its head is in.
    let script = Scripted::start(vec![
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        scripted_answer(413, r#"{"error":"too_large"}"#),
    ]);
    let bridge = remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
    let started = Instant::now();
    let refused = bridge
        .publish(&staged, &published, &|| false)
        .expect_err("413");
    assert!(refused.contains("413 too_large"), "{refused}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "no wait for a body"
    );
    let seen = script.finish();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].is_empty(), "no body byte after the refusal");

    let job = "gate-0123456789ab-k3x9q2ma";
    let secret = "do-not-show-0123456789";
    for (answer, unreadable, shown) in [
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n".to_string(),
            false,
            None,
        ),
        ("garbage\r\n\r\n".to_string(), false, None),
        (
            scripted_answer(400, &format!(r#"{{"error":"{secret}"}}"#)),
            false,
            Some("400"),
        ),
        (
            scripted_answer(400, r#"{"error":"bad_result"}"#),
            false,
            Some("400 bad_result"),
        ),
        (
            scripted_answer(401, r#"{"error":"unauthorized"}"#),
            false,
            Some("401"),
        ),
        (
            scripted_answer(403, r#"{"error":"forbidden"}"#),
            false,
            Some("403"),
        ),
        (
            scripted_answer(404, r#"{"error":"not_found"}"#),
            true,
            Some("404"),
        ),
        // A status of four digits, or one run into its reason: no status.
        (
            "HTTP/1.1 4040 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404x Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // A header's name with a space before its colon, or around it: no
        // token, so no length (never a 404 read as one).
        (
            "HTTP/1.1 404 Not Found\r\nContent-Length : 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not Found\r\n Content-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not Found\r\n: 0\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // A control byte in the reason: NUL, DEL, another CTL.
        (
            "HTTP/1.1 404 Not\0Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not\x7fFound\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not\x1bFound\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // A control byte in a header's value.
        (
            "HTTP/1.1 404 Not Found\r\nX-Note: a\0b\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // Not the protocol spoken.
        (
            "HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            false,
            None,
        ),
        // A status line cut off at a lone CR, then the end of the stream;
        // a head that never ends in a blank line; a bare LF.
        ("HTTP/1.1 404 Not Found\r".to_string(), false, None),
        (
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r".to_string(),
            false,
            None,
        ),
        (
            "HTTP/1.1 404 Not Found\nContent-Length: 0\n\n".to_string(),
            false,
            None,
        ),
    ] {
        let script = Scripted::start(vec![answer.clone()]);
        let bridge =
            remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
        let started = Instant::now();
        let unread = bridge.read_stored(job, 1, soon(), &|| false);
        let why = match (&unread, unreadable) {
            (Err(remote::Unread::Unreadable(why)), true)
            | (Err(remote::Unread::Unreached(why)), false) => why.clone(),
            other => panic!("{answer:?}: {other:?}"),
        };
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{answer:?}: not tried again"
        );
        assert!(!why.contains(secret), "{why}");
        if let Some(shown) = shown {
            assert!(why.contains(shown), "{why}");
        }
        script.finish();
    }
}

/// The discrimination the retry safety argument rests on: a `400` carrying
/// any error code other than `short_body` is a permanent verdict of a
/// different fault (here `digest_mismatch`). The publish loop must return
/// the bridge's exact diagnostic on the first PUT, wait no backoff, and
/// issue exactly one HEAD-miss plus one PUT — never a second HEAD+PUT
/// retry pair. A mutant that retried on every `400` would instead sleep
/// the 500 ms/1 s/2 s backoffs and drive extra connections.
#[test]
fn a_non_short_body_400_is_not_retried_and_keeps_its_diagnostic() {
    let dir = Scratch::new("admin-400-digest-no-retry");
    let staged = dir.0.join("staged");
    std::fs::write(&staged, vec![1_u8; 4 * 1024 * 1024]).unwrap();
    let digest = spawn_cas::Digest::parse(&format!(
        "sha256:{}",
        core_sha256(&std::fs::read(&staged).unwrap())
    ))
    .unwrap();
    let published = remote::Published {
        digest,
        size: 4 * 1024 * 1024,
    };
    let target = format!("/internal/v1/artifacts/{}", published.digest);

    // HEAD misses; the PUT is refused as soon as its head is in with a
    // permanent, non-short `400 digest_mismatch`.
    let script = Scripted::start(vec![
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        scripted_answer(400, r#"{"error":"digest_mismatch"}"#),
    ]);
    let bridge = remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
    let started = Instant::now();
    let refused = bridge
        .publish(&staged, &published, &|| false)
        .expect_err("a 400 digest_mismatch is permanent, not retried");
    assert!(refused.contains("400 digest_mismatch"), "{refused}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "a non-short 400 must not enter the retry/backoff loop"
    );
    let (seen, lines) = script.finish_trace();
    assert_eq!(seen.len(), 2, "exactly one HEAD and one PUT connection");
    assert!(seen[1].is_empty(), "no body byte after the early refusal");
    assert_eq!(
        lines,
        vec![
            format!("HEAD {target} HTTP/1.1"),
            format!("PUT {target} HTTP/1.1"),
        ],
        "the script saw the HEAD-miss + one PUT once, not a retry pair"
    );
}

/// Through the bridge, a node's verdict is judged and settled on the ledger
/// first; only then is its result removed from the gateway (the last
/// request), the artifacts having gone up through the bridge too.
#[test]
fn a_result_through_the_bridge_is_removed_only_once_its_run_is_settled() {
    let mut world = Fixture::new("bridge_settle", false, Duration::from_secs(30));
    let fake = FakeBridge::start(world.dir.0.join("gateway-results"));
    let mut bridged = settings(&world.dir.0, false, Duration::from_secs(30));
    bridged.spool = remote::Spool::Bridge(fake.bridge(&world.dir.0));
    world.primary = Primary::new(bridged, world.dir.0.join("work-bridge"));
    let mut node = world.node("n1");
    let results = fake.results.clone();
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_secs(30)).expect("a grant");
        let verdict = verdict_for("accepted", &grant);
        node.finish(&results, &grant, Some(0), Some(&verdict), "| ok\n", |_| {});
        grant
    });
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| false);
    let grant = ran.join().expect("the node");
    assert!(believed(outcome).verdict.accepted);
    let name = format!(
        "{}.{}",
        grant["job_id"].as_str().unwrap(),
        grant["lease_epoch"].as_i64().unwrap()
    );
    let calls = fake.take_calls();
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("PUT /internal/v1/artifacts/")),
        "{calls:?}"
    );
    assert!(calls.contains(&"PUT /internal/v1/registry-manifest".to_string()));
    assert_eq!(
        calls[calls.len() - 3..],
        [
            format!("GET /internal/v1/results/{name}/meta.json"),
            format!("GET /internal/v1/results/{name}/log"),
            format!("DELETE /internal/v1/results/{name}"),
        ]
    );
    assert!(!fake.results.join(&name).exists(), "reclaimed once settled");
    assert_eq!(
        world.ledger.strikes("n1"),
        (0, false),
        "its valid run settled"
    );
    assert!(
        !world.dir.0.join("work-bridge/.artifacts/sha256").exists(),
        "nothing staged is kept"
    );
}

/// A stop while a result's read waits out the bridge's trouble ends the
/// read at once ([`remote::Unread::Stopped`]), not at its deadline.
#[test]
fn a_stop_while_the_bridge_is_retried_ends_the_read_at_once() {
    let dir = Scratch::new("admin-stop");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let spool = remote::Spool::Bridge(fake.bridge(&dir.0));
    let job = "gate-0123456789ab-k3x9q2ma";
    store_one(&fake.results, job, 1);
    fake.state.lock().unwrap().busy_reads = usize::MAX;
    let started = Instant::now();
    let stop = || started.elapsed() > Duration::from_millis(300);
    let unread = spool.read_stored(job, 1, soon(), &stop);
    assert!(matches!(unread, Err(remote::Unread::Stopped)), "{unread:?}");
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "within a slice of the stop: {:?}",
        started.elapsed()
    );
    // Already stopped: not even one request.
    let _ = fake.take_calls();
    let unread = spool.read_stored(job, 1, soon(), &|| true);
    assert!(matches!(unread, Err(remote::Unread::Stopped)), "{unread:?}");
    assert!(fake.take_calls().is_empty());
    assert!(fake.results.join(format!("{job}.1")).exists(), "kept");
}

/// An artifact `PUT` and its interim answer: bytes that begin an answer
/// but do not finish its head within the `100 Continue` wait end the
/// upload (no body byte sent); a `100 Continue` framing a body of its own
/// (a `Transfer-Encoding`, a repeated or non-zero `Content-Length`) is
/// malformed, and no body byte follows it either. The payload is exactly
/// the 1 MiB Track 2B `Expect: 100-continue` threshold so this exercises
/// the interim handshake; smaller uploads deliberately send head and body
/// together (covered by `remote::keepalive_pool_tests`).
#[test]
fn an_interim_answer_is_bounded_and_frames_no_body() {
    let dir = Scratch::new("admin-interim");
    let staged = dir.0.join("staged");
    std::fs::write(&staged, vec![7_u8; 1024 * 1024]).unwrap();
    let digest = spawn_cas::Digest::parse(&format!(
        "sha256:{}",
        core_sha256(&std::fs::read(&staged).unwrap())
    ))
    .unwrap();
    let published = remote::Published {
        digest,
        size: 1024 * 1024,
    };
    let miss = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    // A status line begun, then nothing: aborted at the interim wait.
    let script = Scripted::lingering(
        vec![miss.to_string(), "HTTP/1.1 100".to_string()],
        Duration::from_secs(20),
    );
    let bridge = remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
    let started = Instant::now();
    let failed = bridge
        .publish(&staged, &published, &|| false)
        .expect_err("stalled");
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(2500) && took < Duration::from_secs(8),
        "about the interim wait: {took:?} ({failed})"
    );
    let seen = script.finish();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].is_empty(), "no body byte after a half interim");

    for interim in [
        "HTTP/1.1 100 Continue\r\nTransfer-Encoding: chunked\r\n\r\n",
        "HTTP/1.1 100 Continue\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 100 Continue\r\nContent-Length: 5\r\n\r\nhello",
        // A control byte in the reason: malformed, no Continue.
        "HTTP/1.1 100 Cont\0inue\r\n\r\n",
        "HTTP/1.1 100 Cont\x7finue\r\n\r\n",
        "HTTP/1.1 100 Cont\x01inue\r\n\r\n",
        // A control byte in a header's value: malformed, no Continue.
        "HTTP/1.1 100 Continue\r\nX-Note: a\0b\r\n\r\n",
        // A header's name that is no token: malformed, no Continue.
        "HTTP/1.1 100 Continue\r\nContent-Length : 0\r\n\r\n",
        // Cut off at a lone CR, then the end of the stream: no Continue.
        "HTTP/1.1 100 Continue\r",
        "HTTP/1.1 100 Continue\r\n",
        "HTTP/1.1 1000 Continue\r\n\r\n",
    ] {
        let script = Scripted::start(vec![miss.to_string(), interim.to_string()]);
        let bridge =
            remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
        let failed = bridge.publish(&staged, &published, &|| false);
        assert!(failed.is_err(), "{interim:?}");
        let seen = script.finish();
        assert_eq!(seen.len(), 2, "{interim:?}");
        assert!(seen[1].is_empty(), "{interim:?}: no body byte");
    }
}

/// The bridge's token file: a mode with any bit beyond the owner's read
/// (and write) is refused, the sticky bit included.
#[test]
fn a_bridge_token_with_a_special_mode_bit_is_refused() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = Scratch::new("admin-token-mode");
    let path = token_file(&dir.0, ADMIN_TOKEN);
    assert!(remote::AdminBridge::new("http://127.0.0.1:18097", &path).is_ok());
    for mode in [0o1600, 0o2600, 0o4600] {
        let set = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .map(|()| std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777);
        if set.ok() != Some(mode) {
            // This filesystem or user cannot set the bit: nothing to see.
            continue;
        }
        assert!(
            remote::AdminBridge::new("http://127.0.0.1:18097", &path).is_err(),
            "{mode:o}"
        );
    }
}

/// Which settlements close a run's epoch (and so reclaim its result).
#[test]
fn only_a_settlement_that_closes_the_epoch_reclaims() {
    use remote::Settlement;
    use spawn_postgres::FaultOutcome;
    let applied = |next| {
        Settlement::Fault(FaultOutcome::Applied {
            next,
            poison: false,
            strike: None,
        })
    };
    for (settlement, closes) in [
        (Settlement::Nothing, false),
        (Settlement::Valid { applied: false }, false),
        (Settlement::Valid { applied: true }, true),
        (Settlement::Fault(FaultOutcome::NotApplied), false),
        (applied(FaultNext::Keep), false),
        (applied(FaultNext::Queued), true),
        (applied(FaultNext::FallbackLocal), true),
        (applied(FaultNext::DeadLetter), true),
    ] {
        assert_eq!(settlement.closes_epoch(), closes, "{settlement:?}");
    }
}

/// Through the bridge, a result stays on the gateway unless the ledger
/// closed its epoch: a valid run judged again at an epoch the ledger has
/// moved past (`spawn_remote_job_valid` says not applied), a kept job
/// (`Keep`), a fault not applied and a ledger error send no `DELETE`;
/// a settlement that closed the epoch does.
#[test]
fn a_result_is_kept_on_the_gateway_unless_its_settlement_closed_the_epoch() {
    use remote::Settlement;
    use spawn_postgres::FaultOutcome;
    let mut world = Fixture::new("bridge_keep", false, Duration::from_secs(30));
    let fake = FakeBridge::start(world.dir.0.join("gateway-results"));
    let mut bridged = settings(&world.dir.0, false, Duration::from_secs(30));
    bridged.spool = remote::Spool::Bridge(fake.bridge(&world.dir.0));
    world.primary = Primary::new(bridged, world.dir.0.join("work-bridge"));
    // The first judging's reclaim refused: the result stays.
    fake.state.lock().unwrap().refuse_deletes = true;
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    remote::enqueue(&world.ledger.store, &job).expect("queued");
    let mut node = world.node("n1");
    let results = fake.results.clone();
    let ran = std::thread::spawn(move || {
        let grant = node.lease(Duration::from_secs(30)).expect("a grant");
        let verdict = verdict_for("accepted", &grant);
        node.finish(&results, &grant, Some(0), Some(&verdict), "| ok\n", |_| {});
        grant
    });
    let outcome = follow(&world, &job);
    let grant = ran.join().expect("the node");
    assert!(believed(outcome).verdict.accepted);
    let epoch = grant["lease_epoch"].as_i64().unwrap();
    let name = format!("{}.{epoch}", job.job_id);
    assert!(fake.results.join(&name).exists(), "its DELETE refused");
    fake.state.lock().unwrap().refuse_deletes = false;
    let _ = fake.take_calls();

    // Judged again at the old epoch: the ledger moved past it, so the valid
    // run is not applied again, and nothing is removed.
    let mut old = world.job();
    assert_ne!(old.lease_epoch, epoch, "the valid run closed the epoch");
    old.lease_epoch = epoch;
    let settled = world.primary.completed(
        &world.ledger.store,
        "task 7",
        &old,
        &job.inputs,
        false,
        soon(),
        &|| false,
    );
    assert!(
        matches!(settled, remote::Settled::Believed(_)),
        "{settled:?}"
    );
    assert_eq!(
        fake.take_calls(),
        [
            format!("GET /internal/v1/results/{name}/meta.json"),
            format!("GET /internal/v1/results/{name}/log"),
        ],
        "no DELETE for a valid run not applied"
    );
    assert!(fake.results.join(&name).exists());

    let applied = |next| {
        Ok(Settlement::Fault(FaultOutcome::Applied {
            next,
            poison: false,
            strike: None,
        }))
    };
    for kept in [
        applied(FaultNext::Keep),
        Ok(Settlement::Fault(FaultOutcome::NotApplied)),
        Ok(Settlement::Valid { applied: false }),
        Ok(Settlement::Nothing),
        Err("the ledger is down".to_string()),
    ] {
        world.primary.reclaim_if_settled(&old, &kept, &|| false);
        assert!(fake.take_calls().is_empty(), "{kept:?}");
        assert!(fake.results.join(&name).exists(), "{kept:?}");
    }
    world
        .primary
        .reclaim_if_settled(&old, &applied(FaultNext::Queued), &|| false);
    assert_eq!(
        fake.take_calls(),
        [format!("DELETE /internal/v1/results/{name}")]
    );
    assert!(!fake.results.join(&name).exists(), "reclaimed");
}

/// A stop that comes as a result's read through the bridge ends returns
/// [`remote::Unread::Stopped`], never the result.
#[test]
fn a_stop_as_the_read_ends_returns_no_result() {
    let dir = Scratch::new("admin-stop-late");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let spool = remote::Spool::Bridge(fake.bridge(&dir.0));
    let job = "gate-0123456789ab-k3x9q2ma";
    store_one(&fake.results, job, 1);
    let state = Arc::clone(&fake.state);
    // Stopped once the log (the last file read) was asked for.
    let stop = move || {
        state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|(_, target, _)| target.ends_with("/log"))
    };
    let unread = spool.read_stored(job, 1, soon(), &stop);
    assert!(matches!(unread, Err(remote::Unread::Stopped)), "{unread:?}");
    assert!(fake.results.join(format!("{job}.1")).exists(), "kept");
}

/// A stop that comes once a node's result is read (here, a shared spool
/// read whole) settles nothing on the ledger and returns no verdict: the
/// job stays completed at its epoch, the node's strikes as they were.
#[test]
fn a_stop_after_the_read_settles_nothing() {
    let world = Fixture::new("stopped_late", false, Duration::from_secs(30));
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    remote::enqueue(&world.ledger.store, &job).expect("queued");
    let mut node = world.node("n1");
    let grant = node.lease(Duration::from_secs(30)).expect("a grant");
    let verdict = verdict_for("accepted", &grant);
    node.finish(
        &world.results(),
        &grant,
        Some(0),
        Some(&verdict),
        "| ok\n",
        |_| {},
    );
    let row = world.job();
    assert_eq!(row.state(), RemoteJobState::Completed);
    let strikes = world.ledger.strikes("n1");
    let settled = world.primary.completed(
        &world.ledger.store,
        "task 7",
        &row,
        &job.inputs,
        false,
        soon(),
        &|| true,
    );
    assert!(matches!(settled, remote::Settled::Stopped), "{settled:?}");
    let after = world.job();
    assert_eq!(after.state(), RemoteJobState::Completed);
    assert_eq!(after.lease_epoch, row.lease_epoch, "nothing settled");
    assert_eq!(world.ledger.strikes("n1"), strikes);
    world.no_task_record();
}

/// Removing a settled result is bounded: a stop ends it before a request
/// is sent, or between tries of a gateway that refuses it.
#[test]
fn a_stop_ends_a_results_reclaim_at_once() {
    let dir = Scratch::new("admin-reclaim-stop");
    let fake = FakeBridge::start(dir.0.join("gateway-results"));
    let spool = remote::Spool::Bridge(fake.bridge(&dir.0));
    let job = "gate-0123456789ab-k3x9q2ma";
    store_one(&fake.results, job, 1);
    spool.reclaim(job, 1, &|| true);
    assert!(fake.take_calls().is_empty(), "nothing sent once stopped");

    fake.state.lock().unwrap().refuse_deletes = true;
    let started = Instant::now();
    let stop = || started.elapsed() > Duration::from_millis(300);
    spool.reclaim(job, 1, &stop);
    assert!(
        started.elapsed() < Duration::from_millis(1200),
        "within a slice of the stop: {:?}",
        started.elapsed()
    );
    assert_eq!(
        fake.take_calls(),
        [format!("DELETE /internal/v1/results/{job}.1")],
        "one try, then stopped in its pause"
    );
    assert!(fake.results.join(format!("{job}.1")).exists());
}

/// A stop seen while a settled result is removed from the gateway returns
/// no verdict: the run is settled on the ledger, but the judging ends
/// [`remote::Settled::Stopped`].
#[test]
fn a_stop_during_the_reclaim_returns_no_verdict() {
    let mut world = Fixture::new("bridge_stop_reclaim", false, Duration::from_secs(30));
    let fake = FakeBridge::start(world.dir.0.join("gateway-results"));
    let mut bridged = settings(&world.dir.0, false, Duration::from_secs(30));
    bridged.spool = remote::Spool::Bridge(fake.bridge(&world.dir.0));
    world.primary = Primary::new(bridged, world.dir.0.join("work-bridge"));
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    remote::enqueue(&world.ledger.store, &job).expect("queued");
    let mut node = world.node("n1");
    let grant = node.lease(Duration::from_secs(30)).expect("a grant");
    let verdict = verdict_for("accepted", &grant);
    node.finish(
        &fake.results,
        &grant,
        Some(0),
        Some(&verdict),
        "| ok\n",
        |_| {},
    );
    let row = world.job();
    assert_eq!(row.state(), RemoteJobState::Completed);
    let _ = fake.take_calls();
    let state = Arc::clone(&fake.state);
    // Stopped once the result's DELETE was asked for.
    let stop = move || {
        state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|(method, _, _)| method == "DELETE")
    };
    let settled = world.primary.completed(
        &world.ledger.store,
        "task 7",
        &row,
        &job.inputs,
        false,
        soon(),
        &stop,
    );
    assert!(matches!(settled, remote::Settled::Stopped), "{settled:?}");
    let calls = fake.take_calls();
    assert_eq!(
        calls.last(),
        Some(&format!(
            "DELETE /internal/v1/results/{}.{}",
            row.job_id, row.lease_epoch
        )),
        "{calls:?}"
    );
    assert_ne!(
        world.job().lease_epoch,
        row.lease_epoch,
        "its valid run settled before the stop was seen"
    );
    world.no_task_record();
}

/// A `HEAD` answer's `Content-Length` is checked as any answer's, though
/// no body follows: one that is no number is malformed, never a size.
#[test]
fn a_head_answers_length_is_checked_too() {
    let dir = Scratch::new("admin-head-length");
    let digest = spawn_cas::Digest::parse(&format!("sha256:{}", core_sha256(b"x"))).unwrap();
    for answer in [
        "HTTP/1.1 200 OK\r\nSpawn-Artifact-Size: 1\r\nContent-Length: nope\r\n\r\n",
        "HTTP/1.1 404 Not Found\r\nContent-Length: nope\r\n\r\n",
        "HTTP/1.1 404 Not Found\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\n",
    ] {
        let script = Scripted::start(vec![answer.to_string()]);
        let bridge =
            remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
        let fault = bridge.head_artifact(&digest, soon());
        assert!(
            matches!(fault, Err(remote::BridgeFault::Permanent(_))),
            "{answer:?}: {fault:?}"
        );
        script.finish();
    }
}

/// A stop seen while an unreadable result is settled on the ledger ends
/// the judging ([`remote::Settled::Stopped`]): it is neither judged here
/// nor refused.
#[test]
fn a_stop_while_an_unreadable_result_is_settled_ends_the_judging() {
    let world = Fixture::new("stopped_unreadable", false, Duration::from_secs(30));
    let job = world
        .primary
        .publish(&world.request(), &|| false)
        .expect("published");
    remote::enqueue(&world.ledger.store, &job).expect("queued");
    let mut node = world.node("n1");
    let grant = node.lease(Duration::from_secs(30)).expect("a grant");
    let verdict = verdict_for("accepted", &grant);
    // Its result stored where the primary path never reads: missing.
    let elsewhere = world.dir.0.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    node.finish(
        &elsewhere,
        &grant,
        Some(0),
        Some(&verdict),
        "| ok\n",
        |_| {},
    );
    let row = world.job();
    assert_eq!(row.state(), RemoteJobState::Completed);
    // Stopped once the ledger holds the settlement (the row changed).
    let stop = || {
        world
            .ledger
            .store
            .remote_job(&row.job_id)
            .ok()
            .flatten()
            .is_some_and(|now| now != row)
    };
    let settled = world.primary.completed(
        &world.ledger.store,
        "task 7",
        &row,
        &job.inputs,
        false,
        soon(),
        &stop,
    );
    assert!(matches!(settled, remote::Settled::Stopped), "{settled:?}");
    assert_ne!(world.job(), row, "its unreadable result was settled first");
    world.no_task_record();
}

/// A judging stopped before or while its artifacts go up through the
/// bridge ends [`PrimaryOutcome::Stopped`]: the upload is cut short and no
/// job is queued, so no node runs it for nothing.
#[test]
fn a_judging_stopped_while_it_publishes_queues_nothing() {
    let mut world = Fixture::new("bridge_stop_publish", false, Duration::from_secs(30));
    let fake = FakeBridge::start(world.dir.0.join("gateway-results"));
    let mut bridged = settings(&world.dir.0, false, Duration::from_secs(30));
    bridged.spool = remote::Spool::Bridge(fake.bridge(&world.dir.0));
    world.primary = Primary::new(bridged, world.dir.0.join("work-bridge"));
    let jobs = || -> i64 {
        world
            .ledger
            .admin()
            .query_one("select count(*) from spawn_remote_jobs", &[])
            .expect("count")
            .get(0)
    };

    // Stopped before anything: nothing sent, nothing queued.
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &|| true);
    assert!(matches!(outcome, PrimaryOutcome::Stopped), "{outcome:?}");
    assert!(fake.take_calls().is_empty(), "nothing uploaded");
    assert_eq!(jobs(), 0);

    // Stopped once the first upload was asked for: cut short, the rest
    // never sent, nothing queued.
    let state = Arc::clone(&fake.state);
    let stop = move || {
        state
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|(method, _, _)| method == "PUT")
    };
    let outcome = world
        .primary
        .judge(&world.ledger.store, &world.request(), &stop);
    assert!(matches!(outcome, PrimaryOutcome::Stopped), "{outcome:?}");
    let calls = fake.take_calls();
    assert_eq!(
        calls.iter().filter(|call| call.starts_with("PUT ")).count(),
        1,
        "no upload after the stop: {calls:?}"
    );
    assert!(
        !calls.contains(&"PUT /internal/v1/registry-manifest".to_string()),
        "{calls:?}"
    );
    assert_eq!(jobs(), 0, "nothing queued");
    assert!(
        !world.dir.0.join("work-bridge/.artifacts/sha256").exists(),
        "nothing staged is kept"
    );
    let staged = staged_files(&world.dir.0.join("work-bridge/.artifacts/.tmp"));
    assert!(staged.is_empty(), "no staged file left: {staged:?}");
    world.no_task_record();
}

/// The names in `dir`, a staging scratch directory: none when it was
/// never made; any other failure to read it fails the test.
fn staged_files(dir: &Path) -> Vec<std::ffi::OsString> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.expect("an entry").file_name())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("{}: {error}", dir.display()),
    }
}

/// The next connection to `listener`, within `within` (a test's server
/// never waits forever for a client that gave up).
fn accept_within(
    listener: &std::net::TcpListener,
    within: Duration,
) -> (std::net::TcpStream, std::net::SocketAddr) {
    listener.set_nonblocking(true).unwrap();
    let until = Instant::now() + within;
    loop {
        match listener.accept() {
            Ok((stream, peer)) => {
                stream.set_nonblocking(false).unwrap();
                return (stream, peer);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < until, "no connection within {within:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accept: {error}"),
        }
    }
}

/// A loopback bridge that answers a `HEAD` `404`, then takes a `PUT`'s
/// head, says `100 Continue`, reads `taken` bytes of its body and reads no
/// more (the upload stalls, as on a choked tunnel); how many body bytes it
/// saw in all, once the client let go.
fn stalling_bridge(taken: usize) -> (String, std::thread::JoinHandle<usize>) {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = std::thread::spawn(move || {
        let head_of = |stream: &mut std::net::TcpStream| {
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                head.push(byte[0]);
            }
        };
        let (mut miss, _) = accept_within(&listener, Duration::from_secs(10));
        head_of(&mut miss);
        let _ = miss.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        drop(miss);
        let (mut put, _) = accept_within(&listener, Duration::from_secs(10));
        put.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        head_of(&mut put);
        let _ = put.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let mut body = vec![0_u8; taken];
        put.read_exact(&mut body)
            .expect("the first bytes of the body");
        // Then nothing is read for a while (the client's stop comes
        // meanwhile); what it had sent by then is counted.
        std::thread::sleep(Duration::from_secs(2));
        let mut rest = Vec::new();
        put.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let _ = put.read_to_end(&mut rest);
        taken + rest.len()
    });
    (url, serving)
}

/// A stop while an upload's body is going out ends it at once, with the
/// body unfinished: the bridge never gets the whole artifact.
#[test]
fn a_stop_mid_body_ends_the_upload_at_once() {
    let dir = Scratch::new("admin-stop-mid-body");
    let size: u64 = 64 * 1024 * 1024;
    let staged = dir.0.join("staged");
    std::fs::File::create(&staged)
        .unwrap()
        .set_len(size)
        .unwrap();
    let published = remote::Published {
        digest: spawn_cas::Digest::parse(&format!("sha256:{}", "a".repeat(64))).unwrap(),
        size,
    };
    let (url, serving) = stalling_bridge(64 * 1024);
    let bridge = remote::AdminBridge::new(&url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
    let started = Instant::now();
    let stop = || started.elapsed() > Duration::from_millis(500);
    let failed = bridge.publish(&staged, &published, &stop);
    let took = started.elapsed();
    assert!(failed.is_err(), "stopped");
    assert!(
        took < Duration::from_millis(1500),
        "within a slice of the stop: {took:?}"
    );
    let seen = u64::try_from(serving.join().unwrap()).unwrap();
    assert!(seen < size, "the body was never finished: {seen} of {size}");
}

/// A stop while a cached artifact's `HEAD` waits on a bridge that does not
/// answer ends it at once with an error, never a miss: nothing is rebuilt
/// or uploaded for a judging that was stopped.
#[test]
fn a_stop_during_a_cache_head_rebuilds_nothing() {
    let dir = Scratch::new("admin-stop-cache-head");
    // Answers nothing, holding the connection until the client lets go.
    let script = Scripted::lingering(vec![String::new()], Duration::from_secs(20));
    let bridge = remote::AdminBridge::new(&script.url, &token_file(&dir.0, ADMIN_TOKEN)).unwrap();
    let staging = dir.0.join("staging");
    let artifacts = remote::Artifacts::bridged(staging.clone(), bridge);
    // A cache entry for the base's baseline bundle.
    let base = "0123456789abcdef0123456789abcdef01234567";
    std::fs::create_dir_all(staging.join(".cache")).unwrap();
    std::fs::write(
        staging.join(".cache").join(format!("baseline-{base}")),
        format!("sha256:{} 5\n", "b".repeat(64)),
    )
    .unwrap();
    let started = Instant::now();
    let stop = || started.elapsed() > Duration::from_millis(300);
    // The repository is never reached: no bundle is made.
    let refused = artifacts.baseline_bundle(&dir.0.join("no-repo"), base, &stop);
    let took = started.elapsed();
    let refused = refused.expect_err("stopped");
    assert!(
        refused.contains("stopped"),
        "the stop, not the missing repository: {refused}"
    );
    assert!(
        took < Duration::from_millis(1500),
        "within a slice of the stop: {took:?}"
    );
    assert_eq!(script.finish().len(), 1, "the HEAD alone");
    let staged = staged_files(&staging.join(".tmp"));
    assert!(staged.is_empty(), "nothing built: {staged:?}");
}
