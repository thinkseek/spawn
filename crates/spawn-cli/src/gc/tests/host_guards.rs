#![cfg(test)]
//! The host sweep's fail-closed guards: live pids, owner records, held
//! flocks, live postmasters (and orphan clusters swept), worktree build
//! directories (stale ones swept, a main checkout's and a live build's
//! kept), transcripts, symlinks, another user's entries, open files and
//! bound sockets; and the flags' plan refusing what is not RAM or tmp.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::{
    GcDecision, HostFacts, HostFlags, HostSandbox, NO_SUCH_PID, RAM_OLD_SECS, RamAbsence, RamRoot,
    SkipReason, TARGET_OLD_SECS, TEST_TTLS, TMP_OLD_SECS, TempDir, aged_tree, decision_of, sweep,
    sweep_at, write_file,
};

/// Cargo's `CACHEDIR.TAG`, as cargo writes it into a build directory.
const CACHEDIR_TAG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55\n# cargo\n";

const KEPT_BY_PID: GcDecision = GcDecision::Skip(SkipReason::ActivePidLock);

/// An exclusive flock on `path`, held while the file stays open.
fn hold_flock(path: &Path) -> File {
    let file = OpenOptions::new().read(true).open(path).expect("open lock");
    file.lock().expect("hold flock");
    file
}

/// This process's owner record, as scripts/disk.sh writes one.
fn own_owner_record() -> String {
    let own = fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let start = spawn_host::process::start_time_of(&own).unwrap_or(0);
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    let boot = boot.trim();
    let boot = if boot.is_empty() { "no-boot-id" } else { boot };
    format!("{} {start} {boot} pid:[4026531836]\n", std::process::id())
}

#[test]
fn live_pids_owner_records_and_held_flocks_keep_scratch() {
    let sandbox = HostSandbox::new("live_pids");
    let tmp = &sandbox.tmp;
    let me = std::process::id().to_string();
    let dead = NO_SUCH_PID.to_string();
    let scratch = [
        ("spawn-pid-live", "run.pid", me.clone()),
        ("spawn-pid-garbage", "run.pid", "not a pid".to_string()),
        ("spawn-pid-dead", "run.pid", dead.clone()),
        ("spawn-gate.live", ".gate-owner", own_owner_record()),
        (
            "spawn-gate.dead",
            ".gate-owner",
            format!("{dead} 1 boot pid:[1]"),
        ),
        ("spawn-lock-held", "w.lock", String::new()),
        ("spawn-lock-free", "w.lock", String::new()),
    ];
    for (dir, file, body) in &scratch {
        write_file(&tmp.join(dir).join(file), body.as_bytes(), None);
        aged_tree(&tmp.join(dir), &[], 0, TMP_OLD_SECS);
    }
    let _held = hold_flock(&tmp.join("spawn-lock-held/w.lock"));
    let facts = HostFacts::read();
    let applied = sweep(&sandbox.plan(), &facts, true);
    let decided = |dir: &str| decision_of(&applied, &tmp.join(dir));
    for kept in [
        "spawn-pid-live",
        "spawn-pid-garbage",
        "spawn-gate.live",
        "spawn-lock-held",
    ] {
        assert_eq!(decided(kept), Some(KEPT_BY_PID), "{kept} is held");
        assert!(tmp.join(kept).exists());
    }
    for gone in ["spawn-pid-dead", "spawn-gate.dead", "spawn-lock-free"] {
        assert!(
            matches!(decided(gone), Some(GcDecision::Reclaim { .. })),
            "{gone}: nothing holds it"
        );
        assert!(!tmp.join(gone).exists());
    }
}

#[test]
fn orphan_postgres_clusters_go_and_live_postmasters_stay() {
    let sandbox = HostSandbox::new("pg");
    let tmp = &sandbox.tmp;
    let me = std::process::id();
    write_file(&tmp.join("rv-pg-dead/data/PG_VERSION"), b"16\n", None);
    let dead = format!("{NO_SUCH_PID}\n/x/data\n");
    write_file(
        &tmp.join("rv-pg-dead/data/postmaster.pid"),
        dead.as_bytes(),
        None,
    );
    write_file(&tmp.join("rv-pg-live/PG_VERSION"), b"16\n", None);
    let live = format!("{me}\n/x\n");
    write_file(
        &tmp.join("rv-pg-live/postmaster.pid"),
        live.as_bytes(),
        None,
    );
    write_file(
        &tmp.join("sock-pg/.s.PGSQL.5432.lock"),
        live.as_bytes(),
        None,
    );
    write_file(&tmp.join("plain-pg/notes.txt"), b"no cluster", None);
    write_file(&tmp.join("other/PG_VERSION"), b"16\n", None);
    for dir in ["rv-pg-dead", "rv-pg-live", "sock-pg", "plain-pg", "other"] {
        aged_tree(&tmp.join(dir), &[], 0, TMP_OLD_SECS);
    }
    let applied = sweep(&sandbox.plan(), &HostFacts::read(), true);
    let decided = |dir: &str| decision_of(&applied, &tmp.join(dir));
    let freed = (3 + dead.len()) as u64;
    assert_eq!(
        decided("rv-pg-dead"),
        Some(GcDecision::Reclaim { bytes: freed })
    );
    let live_postmaster = Some(GcDecision::Skip(SkipReason::LivePostgresPostmaster));
    assert_eq!(decided("rv-pg-live"), live_postmaster);
    assert_eq!(decided("sock-pg"), live_postmaster);
    assert_eq!(
        decided("plain-pg"),
        None,
        "no cluster in it: not a candidate"
    );
    assert_eq!(decided("other"), None, "not named *-pg*: not a candidate");
    assert!(!tmp.join("rv-pg-dead").exists());
    for kept in ["rv-pg-live", "sock-pg", "plain-pg", "other"] {
        assert!(tmp.join(kept).exists(), "{kept}");
    }
    let kinds: Vec<_> = applied.items.iter().map(|item| item.kind).collect();
    assert_eq!(kinds, vec![super::GcKind::OrphanPostgresCluster; 3]);
}

#[test]
fn stale_worktree_targets_go_while_main_checkouts_live_builds_and_fresh_ones_stay() {
    let sandbox = HostSandbox::new("targets");
    let wt = &sandbox.wt;
    let outside = TempDir::new("host_targets_outside");
    for checkout in ["feature", "busy", "untagged", "fresh", "linked"] {
        write_file(
            &wt.join(checkout).join(".git"),
            b"gitdir: /x/.git/worktrees/w\n",
            None,
        );
    }
    fs::create_dir_all(wt.join("main/.git")).expect("main checkout");
    for target in [
        "feature/target",
        "feature/target-linux",
        "main/target",
        "busy/target",
    ] {
        write_file(&wt.join(target).join("CACHEDIR.TAG"), CACHEDIR_TAG, None);
    }
    write_file(&wt.join("busy/target/debug/.cargo-lock"), b"", None);
    write_file(&wt.join("fresh/target/CACHEDIR.TAG"), CACHEDIR_TAG, None);
    for tree in ["feature", "main", "busy", "untagged"] {
        aged_tree(
            &wt.join(tree),
            &["target/debug/app", "src/main.rs"],
            100,
            TARGET_OLD_SECS,
        );
    }
    symlink(&outside.0, wt.join("linked/target")).expect("symlinked target");
    let _building = hold_flock(&wt.join("busy/target/debug/.cargo-lock"));
    let applied = sweep(&sandbox.plan(), &HostFacts::read(), true);
    let decided = |path: &str| decision_of(&applied, &wt.join(path));
    let tag = CACHEDIR_TAG.len() as u64;
    let feature = Some(GcDecision::Reclaim { bytes: tag + 100 });
    assert_eq!(decided("feature/target"), feature);
    assert_eq!(
        decided("feature/target-linux"),
        Some(GcDecision::Reclaim { bytes: tag })
    );
    let main = Some(GcDecision::Skip(SkipReason::ProtectedMainCheckout));
    assert_eq!(decided("main/target"), main);
    let cargo = Some(GcDecision::Skip(SkipReason::ActiveCargoProcess));
    assert_eq!(decided("busy/target"), cargo);
    assert_eq!(
        decided("untagged/target"),
        None,
        "no CACHEDIR.TAG: not cargo's"
    );
    let fresh = Some(GcDecision::Skip(SkipReason::WithinTtl));
    assert_eq!(decided("fresh/target"), fresh);
    let link = Some(GcDecision::Skip(SkipReason::SymlinkRefused));
    assert_eq!(decided("linked/target"), link);
    assert!(!wt.join("feature/target").exists() && !wt.join("feature/target-linux").exists());
    assert!(
        wt.join("feature/src/main.rs").exists(),
        "only the build directory goes"
    );
    for kept in [
        "main/target",
        "busy/target",
        "untagged/target",
        "fresh/target",
    ] {
        assert!(wt.join(kept).exists(), "{kept}");
    }
    assert!(outside.0.exists(), "a symlink is never followed");
}

#[test]
fn transcripts_symlinks_and_other_users_entries_are_refused() {
    let sandbox = HostSandbox::new("refused");
    let outside = TempDir::new("host_refused_outside");
    write_file(&outside.0.join("precious"), b"keep", Some(RAM_OLD_SECS));
    aged_tree(
        &sandbox.tmp.join("spawn-sessions"),
        &["a/session.JSONL"],
        10,
        TMP_OLD_SECS,
    );
    aged_tree(&sandbox.ram.join("spawn-theirs"), &["x"], 10, RAM_OLD_SECS);
    symlink(&outside.0, sandbox.ram.join("spawn-link")).expect("symlink");
    let plan = sandbox.plan();
    let theirs = sandbox.ram.join("spawn-theirs");

    // As another user, nothing here is this sweep's.
    let mut stranger = HostFacts::read();
    stranger.uid = stranger.uid.wrapping_add(1);
    let as_stranger = sweep(&plan, &stranger, true);
    let not_owned = Some(GcDecision::Skip(SkipReason::NotOwned));
    assert_eq!(decision_of(&as_stranger, &theirs), not_owned);
    assert!(theirs.join("x").exists());

    let applied = sweep(&plan, &HostFacts::read(), true);
    let transcript = Some(GcDecision::Skip(SkipReason::HoldsTranscript));
    assert_eq!(
        decision_of(&applied, &sandbox.tmp.join("spawn-sessions")),
        transcript
    );
    let link = Some(GcDecision::Skip(SkipReason::SymlinkRefused));
    assert_eq!(decision_of(&applied, &sandbox.ram.join("spawn-link")), link);
    assert_eq!(
        decision_of(&applied, &theirs),
        Some(GcDecision::Reclaim { bytes: 10 })
    );
    assert!(sandbox.tmp.join("spawn-sessions/a/session.JSONL").exists());
    assert!(outside.0.join("precious").exists());
}

#[test]
fn an_open_file_or_a_bound_socket_keeps_scratch_where_proc_shows_it() {
    let sandbox = HostSandbox::new("in_use");
    let open = sandbox.tmp.join("spawn-open");
    aged_tree(&open, &["data.txt"], 10, TMP_OLD_SECS);
    let _reading = File::open(open.join("data.txt")).expect("hold the file open");
    let bound = sandbox.tmp.join("spawn-sock");
    fs::create_dir_all(&bound).expect("socket dir");
    let sock_path = bound.join("s");
    assert!(
        sock_path.as_os_str().len() < 100,
        "gc unix socket path must stay under SUN_LEN: {}",
        sock_path.display()
    );
    let _listener = std::os::unix::net::UnixListener::bind(&sock_path)
        .unwrap_or_else(|error| panic!("bind gc unix socket {}: {error}", sock_path.display()));
    let facts = HostFacts::read();
    // Two days on, the TTL keeps neither: only what /proc shows can.
    let later = SystemTime::now() + Duration::from_secs(TMP_OLD_SECS);
    let dry = sweep_at(&sandbox.plan(), &facts, false, later);
    let expected = if cfg!(target_os = "linux") {
        KEPT_BY_PID
    } else {
        GcDecision::Skip(SkipReason::DryRun)
    };
    assert_eq!(decision_of(&dry, &open), Some(expected), "an open file");
    assert_eq!(decision_of(&dry, &bound), Some(expected), "a bound socket");
}

#[test]
fn the_plan_refuses_a_ram_root_not_in_memory_and_a_tmp_root_outside_temp() {
    let sandbox = HostSandbox::new("plan");
    let facts = HostFacts::read();
    let flags = |ram_root: Option<&Path>, tmp_root: &Path| HostFlags {
        ram_root: ram_root.map(Path::to_path_buf),
        tmp_root: Some(tmp_root.to_path_buf()),
        worktree_root: None,
        ttl: TEST_TTLS,
    };
    let rsi = Path::new("/nonexistent/spawn-rsi");
    let ram = flags(Some(&sandbox.ram), &sandbox.tmp).resolve(rsi, &facts.mounts);
    match facts.mounts.ram_backed(&sandbox.ram) {
        Some(true) => assert!(ram.is_ok(), "{ram:?}"),
        _ => assert!(
            ram.is_err_and(|err| err.contains("--ram-root")),
            "not in memory"
        ),
    }
    let outside = flags(None, Path::new("/")).resolve(rsi, &facts.mounts);
    assert!(outside.is_err_and(|err| err.contains("no temporary directory")));
    let plan = flags(None, &sandbox.tmp)
        .resolve(rsi, &facts.mounts)
        .expect("a plan");
    assert_eq!(plan.tmp_roots, vec![sandbox.tmp.clone()]);
    assert!(
        plan.protected
            .0
            .iter()
            .any(|kept| kept.ends_with("spawn-rsi"))
    );
    if !Path::new("/dev/shm").exists() {
        assert_eq!(plan.ram, RamRoot::Unavailable(RamAbsence::Missing));
    }
}
