#![cfg(test)]
//! `spawn gc` contract matrix (`host_guards` kept intact): options, releases + `.gc-trash-*`,
//! node artifacts + `.release-gc.lock`, host tiers/pressure, and fail-closed walks/TOCTOU.

mod host_guards;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use spawn_postgres::{ActiveRemoteJobRefs, NodeRelease};

use super::artifacts::sweep_artifacts;
use super::blobs::{
    ArtifactSweepCtx, RELEASE_GC_LOCK_FILE, acquire_release_gc_lock,
    confirm_still_expired_before_delete, prune_artifact_blobs,
};
use super::host::{
    GcDecision, GcKind, HostFacts, HostFlags, HostGcOutcome, HostPlan, Judged, MemoryPressure,
    Mounts, Procs, Protected, RamAbsence, RamRoot, Removal, SkipReason, Ttls, parse_locks,
    parse_sockets, sweep_host, walk_footprint,
};
use super::options::{GcScope, parse_args};
use super::releases::sweep_releases;
use super::report::ArtifactGcOutcome;
use super::trash::{GC_TRASH_PREFIX, detach_verified_dir, sweep_stale_trash_roots};

const NO_SUCH_PID: u32 = 4_194_305;

#[test]
fn audit60_collect_digests_handles_non_ascii_at_64_byte_boundary() {
    let mut out = BTreeSet::new();
    let boundary = format!("sha256:{}é trailing", "a".repeat(63));
    super::releases::collect_digests_from_text(&boundary, &mut out);
    assert!(out.is_empty());
    let hex = "b".repeat(64);
    super::releases::collect_digests_from_text(&format!("x blake3:{hex} y"), &mut out);
    assert_eq!(out, BTreeSet::from([format!("blake3:{hex}")]));
}
const RAM_OLD_SECS: u64 = 7_200;
const TMP_OLD_SECS: u64 = 172_800;
const TARGET_OLD_SECS: u64 = 8 * 86_400;
const TEST_TTLS: Ttls = Ttls {
    ram: Duration::from_hours(1),
    tmp: Duration::from_hours(24),
    target: Duration::from_hours(168),
};

struct TempDir(crate::test_scratch::TestScratch);
impl TempDir {
    fn new(_label: &str) -> Self {
        Self(crate::test_scratch::TestScratch::short("sp-gc"))
    }
}
fn temp_dir(label: &str) -> TempDir {
    TempDir::new(label)
}

const LOCK_HOLDER_ENV: &str = "SPAWN_GC_LOCK_HOLDER";
const LOCK_HOLDER_READY: &str = "SPAWN_GC_LOCK_READY";
const LOCK_HOLDER_TEST: &str = "gc::tests::gc_self_upgrade_lock_holder";

/// Owns the `self-upgrade.lock` flock in a dedicated child test process so that
/// parallel test forks in this process cannot inherit the lock open file
/// description. See [`gc_options_and_release_fail_closed_contract`].
struct SelfUpgradeLockHolder {
    child: Option<std::process::Child>,
    stdin: Option<std::process::ChildStdin>,
}

impl SelfUpgradeLockHolder {
    fn spawn(lock_path: &Path) -> Self {
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command
            .args(["--exact", LOCK_HOLDER_TEST, "--nocapture"])
            .env(LOCK_HOLDER_ENV, lock_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("spawn self-upgrade lock holder");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let status = match child.wait() {
                        Ok(status) => status.to_string(),
                        Err(error) => error.to_string(),
                    };
                    panic!("lock holder exited before reporting ready: {status}");
                }
                Ok(_) if line.trim() == LOCK_HOLDER_READY => break,
                Ok(_) => {}
                Err(error) => panic!("read lock holder readiness: {error}"),
            }
        }
        Self {
            child: Some(child),
            stdin: Some(stdin),
        }
    }

    /// Releases the lock and waits for the helper to exit.
    fn release(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

impl Drop for SelfUpgradeLockHolder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn gc_self_upgrade_lock_holder() {
    let Ok(lock_path) = std::env::var(LOCK_HOLDER_ENV) else {
        return;
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open self-upgrade.lock");
    file.lock().expect("hold self-upgrade.lock");
    println!("{LOCK_HOLDER_READY}");
    let _ = std::io::stdout().flush();
    // Hold the lock until the parent closes our stdin.
    let mut byte = [0u8; 1];
    let _ = std::io::stdin().read_exact(&mut byte);
    drop(file);
}

fn age(p: &Path, secs: u64) {
    let t = SystemTime::now() - Duration::from_secs(secs);
    OpenOptions::new()
        .read(true)
        .open(p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}
fn write_file(p: &Path, body: &[u8], secs: Option<u64>) {
    if let Some(d) = p.parent() {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(p, body).unwrap();
    if let Some(s) = secs {
        age(p, s);
    }
}
fn mk_rel(rsi: &Path, tag: &str, web: bool, days: u64) {
    let s = days * 86_400;
    let rel = rsi.join("releases").join(tag);
    write_file(&rel.join("spawn"), b"bin", Some(s));
    if web {
        let w = rsi.join("web-extracted").join(tag);
        write_file(&w.join("index.html"), b"<html/>", Some(s));
        age(&w, s);
    }
    age(&rel, s);
}
fn age_rec(p: &Path, s: u64) {
    let m = fs::symlink_metadata(p).unwrap();
    if m.file_type().is_symlink() {
        return;
    }
    if m.is_dir() {
        for e in fs::read_dir(p).unwrap().flatten() {
            age_rec(&e.path(), s);
        }
    }
    age(p, s);
}
fn aged_tree(root: &Path, files: &[&str], bytes: usize, secs: u64) {
    fs::create_dir_all(root).unwrap();
    for file in files {
        write_file(&root.join(file), &vec![b'x'; bytes], None);
    }
    age_rec(root, secs);
}

struct HostSandbox {
    _d: TempDir,
    ram: PathBuf,
    tmp: PathBuf,
    wt: PathBuf,
}
impl HostSandbox {
    fn new(label: &str) -> Self {
        let d = temp_dir(label);
        let mk = |n| {
            let p = d.0.join(n);
            fs::create_dir_all(&p).unwrap();
            fs::canonicalize(&p).unwrap()
        };
        let (ram, tmp, wt) = (mk("ram"), mk("tmp"), mk("wt"));
        Self {
            _d: d,
            ram,
            tmp,
            wt,
        }
    }
    fn plan(&self) -> HostPlan {
        HostPlan {
            ram: RamRoot::Swept(self.ram.clone()),
            tmp_roots: vec![self.tmp.clone()],
            worktree_root: Some(self.wt.clone()),
            ttl: TEST_TTLS,
            protected: Protected::default(),
        }
    }
}
fn sweep_at(p: &HostPlan, f: &HostFacts, apply: bool, now: SystemTime) -> HostGcOutcome {
    let mut w = Vec::new();
    let o = sweep_host(p, f, apply, now, &mut w);
    assert!(w.is_empty(), "{w:?}");
    o
}
fn sweep(p: &HostPlan, f: &HostFacts, apply: bool) -> HostGcOutcome {
    sweep_at(p, f, apply, SystemTime::now())
}
fn decision_of(o: &HostGcOutcome, p: &Path) -> Option<GcDecision> {
    let s = p.display().to_string();
    o.items.iter().find(|i| i.path == s).map(|i| i.decision)
}
fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

#[test]
fn gc_options_and_release_fail_closed_contract() {
    let ok = parse_args(&words("--apply --json --rsi-dir /tmp/r --keep-releases 2")).unwrap();
    assert!(ok.apply && ok.json && ok.keep_releases == 2);
    assert_eq!(ok.telemetry_events_retention_days, 14);
    assert_eq!(
        parse_args(&words(
            "--telemetry-events-retention-days 0 --rsi-dir /tmp/r"
        ))
        .unwrap()
        .telemetry_events_retention_days,
        0
    );
    let host_opt = parse_args(&words("--host --rsi-dir /tmp/r")).unwrap();
    assert!(matches!(host_opt.scope, GcScope::Host(f) if f.ttl == TEST_TTLS && !host_opt.apply));
    let all_opt = parse_args(&words(
        "--all --apply --rsi-dir /tmp/r --ram-root /dev/shm --ram-ttl-minutes 5 \
         --tmp-root /tmp --tmp-ttl-hours 2 --worktree-root /w --target-ttl-days 3",
    ))
    .unwrap();
    assert!(
        matches!(all_opt.scope, GcScope::All(f) if f.ttl.ram == Duration::from_mins(5)
        && f.ttl.tmp == Duration::from_hours(2) && f.ttl.target == Duration::from_hours(72))
    );
    assert_eq!(
        parse_args(&words("--dry-run --rsi-dir /tmp/r"))
            .unwrap()
            .scope,
        GcScope::Standard
    );
    for bad in [
        "--db-only --disk-only",
        "--keep-releases 1 --rsi-dir /tmp/x",
        "--stale-exec-secs 300 --rsi-dir /tmp/x",
        "--artifact-retention-days 0 --rsi-dir /tmp/x",
        "--rsi-dir rel/p",
        "--host --all --rsi-dir /tmp/x",
        "--host --db-only --rsi-dir /tmp/x",
        "--dry-run --apply --rsi-dir /tmp/x",
        "--ram-root /dev/shm --rsi-dir /tmp/x",
        "--host --ram-ttl-minutes 0 --rsi-dir /tmp/x",
        "--host --tmp-ttl-hours 8761 --rsi-dir /tmp/x",
        "--host --ram-root rel/d --rsi-dir /tmp/x",
    ] {
        assert!(parse_args(&words(bad)).is_err(), "{bad}");
    }

    let (mut warns, now, tmp) = (Vec::new(), SystemTime::now(), temp_dir("opts"));
    for tag in ["v1", "v2", "v3"] {
        mk_rel(&tmp.0, tag, true, 40);
    }
    // Hold the upgrade lock in a separate process. A lock fd owned by this test
    // process is inherited by every fork made by parallel tests while it is
    // open; the inherited open file description keeps the advisory lock alive
    // briefly after this thread drops its fd, which would make the next sweep
    // report `upgrade_in_progress`. The helper owns the lock, and reaping it is
    // a deterministic release barrier with no fd in this process to inherit.
    let lock_path = tmp.0.join("self-upgrade.lock");
    let mut upgrade_lock = SelfUpgradeLockHolder::spawn(&lock_path);
    let res = sweep_releases(&tmp.0, 2, true, now, &mut warns).unwrap();
    assert_eq!(res.skipped_reason.as_deref(), Some("upgrade_in_progress"));
    upgrade_lock.release();

    write_file(&tmp.0.join("upgrade-state.json"), b"{bad", None);
    let res = sweep_releases(&tmp.0, 2, true, now, &mut warns).unwrap();
    assert_eq!(res.skipped_reason.as_deref(), Some("corrupt_upgrade_state"));
    write_file(
        &tmp.0.join("upgrade-state.json"),
        br#"{"current_version":"v3","previous_version":"v2"}"#,
        None,
    );
    symlink("web-extracted/missing", tmp.0.join("web")).unwrap();
    write_file(&tmp.0.join("web.prev/app.js"), b"k", Some(30 * 86_400));
    age(&tmp.0.join("web.prev"), 30 * 86_400);
    assert!(
        sweep_releases(&tmp.0, 2, true, now, &mut warns)
            .unwrap()
            .pruned_legacy_web
            .is_empty()
    );
}

#[test]
fn gc_releases_retention_symlink_and_trash_grace_contract() {
    let (mut w, now, t, out) = (
        Vec::new(),
        SystemTime::now(),
        temp_dir("rel"),
        temp_dir("out"),
    );
    write_file(&out.0.join("keep.txt"), b"keep", None);
    for (tag, web, d) in [
        ("v1-old", true, 40),
        ("v2-prev", true, 35),
        ("v3-target", true, 30),
        ("v4-recent", true, 2),
        ("v5-curr", true, 1),
        ("pre-upgrade-recent", false, 3),
        ("pre-upgrade-stale", false, 20),
    ] {
        mk_rel(&t.0, tag, web, d);
    }
    symlink("releases/v5-curr", t.0.join("current")).unwrap();
    symlink("releases/v2-prev", t.0.join("previous")).unwrap();
    symlink("web-extracted/v5-curr", t.0.join("web")).unwrap();
    symlink(&out.0, t.0.join("releases/escape-link")).unwrap();
    let state = br#"{"current_version":"v5-curr","previous_version":"v2-prev","target_version":"v3-target"}"#;
    write_file(&t.0.join("upgrade-state.json"), state, None);
    for (rel, secs) in [
        ("web.prev", 8 * 86_400),
        ("web.pre-symlink", 3 * 86_400),
        ("releases/.gc-trash-999-1-old", 7_200),
        ("releases/.gc-trash-999-2-live", 30),
    ] {
        write_file(&t.0.join(rel).join("f"), b"x", Some(secs));
        age(&t.0.join(rel), secs);
    }

    let dry = sweep_releases(&t.0, 2, false, now, &mut w).unwrap();
    assert_eq!(dry.pruned_releases, ["pre-upgrade-stale", "v1-old"]);
    assert_eq!(dry.pruned_web_extracted, ["v1-old"]);
    assert_eq!(dry.pruned_legacy_web, ["web.prev"]);
    assert!(t.0.join("releases/v1-old").exists());

    let app = sweep_releases(&t.0, 2, true, now, &mut w).unwrap();
    assert_eq!(app.pruned_releases, ["pre-upgrade-stale", "v1-old"]);
    assert!(!t.0.join("releases/v1-old").exists());
    assert!(!t.0.join("releases/.gc-trash-999-1-old").exists());
    assert!(t.0.join("releases/.gc-trash-999-2-live").exists());
    assert!(t.0.join("web.pre-symlink").exists() && out.0.join("keep.txt").exists());

    let tr = temp_dir("trash");
    mk_rel(&tr.0, "old-rel", false, 40);
    let child = tr.0.join("releases/old-rel");
    let meta = fs::symlink_metadata(&child).unwrap();
    let (mut dp, mut st, mut freed) = (vec![], vec![], 0u64);
    let rels = fs::canonicalize(tr.0.join("releases")).unwrap();
    detach_verified_dir(&rels, &child, &meta, "old-rel", true, &mut dp, &mut st).unwrap();
    let name = st[0].trash_path.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with(GC_TRASH_PREFIX));
    let root = fs::canonicalize(&tr.0).unwrap();
    sweep_stale_trash_roots(&root, &tr.0, now, true, &mut freed, &mut w).unwrap();
    assert!(st[0].trash_path.exists());
}

#[test]
fn gc_artifacts_release_protection_and_lock_contract() {
    let (tmp, now, mut w) = (temp_dir("art"), SystemTime::now(), Vec::new());
    let (art, res) = (tmp.0.join("node-artifacts"), tmp.0.join("node-results"));
    let (act, man, orp, rel_h, race_h) = (
        "01".repeat(32),
        "aa".repeat(32),
        "bb".repeat(32),
        "d1".repeat(32),
        "d5".repeat(32),
    );
    let old = Some(30 * 86_400);
    let mj = format!("{{\"registry\":\"sha256:{man}\"}}");
    write_file(&art.join("registry-manifest.json"), mj.as_bytes(), old);
    for (s, h) in [
        ("01", &act),
        ("aa", &man),
        ("bb", &orp),
        ("d1", &rel_h),
        ("d5", &race_h),
    ] {
        write_file(&art.join("sha256").join(s).join(h), b"blob", old);
    }
    write_file(&art.join(".tmp/stale"), b"t", old);
    for dir in [
        art.join("job-orphan-88"),
        art.join("job-active-01"),
        res.join("job-active-01.2"),
        res.join("job-orphan-99.1"),
    ] {
        write_file(&dir.join("m"), b"x", old);
        age(&dir, 30 * 86_400);
    }
    let mut active_refs = ActiveRemoteJobRefs::default();
    active_refs.job_ids.insert("job-active-01".into());
    active_refs.artifact_digests.insert(format!("sha256:{act}"));
    let mk_nr = |h: &str| NodeRelease {
        seq: 7,
        tag: "v0.8.0".into(),
        build_sha: "01234567".into(),
        assets: BTreeMap::from([("linux/amd64".into(), format!("sha256:{h}"))]),
        updated_at_ms: 1,
    };
    let race_tmp = temp_dir("race");
    let race_art = race_tmp.0.join("node-artifacts");
    write_file(&race_art.join("sha256/d5").join(&race_h), b"blob", old);
    let mut direct = ArtifactGcOutcome::default();
    let ctx = ArtifactSweepCtx {
        retention: Duration::from_hours(168),
        apply: true,
        refs: &active_refs,
        now,
    };
    let acan = fs::canonicalize(&race_art).unwrap();
    prune_artifact_blobs(
        &ctx,
        &acan,
        &race_art,
        &BTreeSet::new(),
        Some(&mk_nr(&race_h)),
        &mut direct,
        &mut w,
    )
    .unwrap();
    let race_p = race_art.join("sha256/d5").join(&race_h);
    let sc_d5 = fs::canonicalize(race_art.join("sha256/d5")).unwrap();
    let ttl = Duration::from_hours(168);
    assert!(
        race_p.exists()
            && confirm_still_expired_before_delete(&sc_d5, &race_p, ttl, false)
                .unwrap()
                .is_some()
    );
    OpenOptions::new()
        .write(true)
        .open(&race_p)
        .unwrap()
        .set_modified(now)
        .unwrap();
    assert!(
        confirm_still_expired_before_delete(&sc_d5, &race_p, ttl, false)
            .unwrap()
            .is_none()
    );

    let guard = acquire_release_gc_lock(&art).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let a2 = art.clone();
    let th = std::thread::spawn(move || {
        let _g = acquire_release_gc_lock(&a2).unwrap();
        tx.send(()).unwrap();
    });
    assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());
    drop(guard);
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    th.join().unwrap();

    verify_artifact_release_pruning(&art, &res, &active_refs, [&act, &man, &orp, &rel_h], now);
}

fn verify_artifact_release_pruning(
    art: &Path,
    res: &Path,
    active_refs: &ActiveRemoteJobRefs,
    [act, man, orp, rel_h]: [&str; 4],
    now: SystemTime,
) {
    let mut w = Vec::new();
    let rel = NodeRelease {
        seq: 7,
        tag: "v0.8.0".into(),
        build_sha: "01234567".into(),
        assets: BTreeMap::from([("linux/amd64".into(), format!("sha256:{rel_h}"))]),
        updated_at_ms: 1,
    };
    let ctx = ArtifactSweepCtx {
        retention: Duration::from_hours(168),
        apply: true,
        refs: active_refs,
        now,
    };
    let sw = sweep_artifacts(art, res, &ctx, Some(&rel), &mut w).unwrap();
    assert_eq!(sw.pruned_results, ["job-orphan-99.1"]);
    assert_eq!(sw.pruned_tmp_entries, 1);
    assert!(art.join("sha256/01").join(act).exists() && art.join("sha256/aa").join(man).exists());
    assert!(art.join("sha256/d1").join(rel_h).exists() && art.join(RELEASE_GC_LOCK_FILE).is_file());
    assert!(!art.join("sha256/bb").join(orp).exists());
    let sw2 = sweep_artifacts(art, res, &ctx, None, &mut w).unwrap();
    assert!(sw2.pruned_artifacts.contains(&format!("sha256/d1/{rel_h}")));
    assert!(!art.join("sha256/d1").join(rel_h).exists());
}

#[test]
fn gc_host_tiers_d6_protection_and_pressure_contract() {
    let (sb, now) = (HostSandbox::new("tiers"), SystemTime::now());
    for (name, f, sz, s) in [
        ("spawn-old", "a", 4_096, RAM_OLD_SECS),
        (".spawn-hidden", "x", 10, RAM_OLD_SECS),
        ("spawn-fresh", "x", 10, 0),
        ("spawn-d6-l1", "main/f", 10, RAM_OLD_SECS),
        ("spawn-custom", "l1/f", 10, RAM_OLD_SECS),
        ("spawn-nested", "in/.d6/s", 10, RAM_OLD_SECS),
        ("other-old", "x", 10, RAM_OLD_SECS),
    ] {
        aged_tree(&sb.ram.join(name), &[f], sz, s);
    }
    write_file(&sb.ram.join("spawn-shm-file"), b"s", Some(RAM_OLD_SECS));

    let gate = sb.tmp.join("spawn-gate.old");
    write_file(
        &gate.join(".gate-owner"),
        format!("{NO_SUCH_PID} 1 0000 pid:[1]\n").as_bytes(),
        None,
    );
    write_file(&gate.join("c/.git/objects/ab/cd"), b"blob", None);
    aged_tree(&gate, &["c/R"], 100, TMP_OLD_SECS);
    fs::set_permissions(
        gate.join("c/.git/objects/ab"),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    write_file(
        &sb.tmp.join("spawn-runner.log"),
        b"log\n",
        Some(TMP_OLD_SECS),
    );
    write_file(
        &sb.tmp.join("spawn-runner.txt"),
        b"keep\n",
        Some(TMP_OLD_SECS),
    );
    aged_tree(&sb.tmp.join("spawn-mnt"), &["m/f"], 10, TMP_OLD_SECS);

    let mut plan = sb.plan();
    plan.protected = Protected(vec![sb.ram.join("spawn-custom/l1")]);
    let mut facts = HostFacts::read();
    facts.mounts = Mounts(Some(vec![(sb.tmp.join("spawn-mnt/m"), "tmpfs".into())]));
    facts.pressure = MemoryPressure::High;

    let dry = sweep_at(&plan, &facts, false, now);
    assert_eq!(
        decision_of(&dry, &sb.ram.join("spawn-old")),
        Some(GcDecision::Skip(SkipReason::DryRun))
    );
    assert_eq!(
        decision_of(&dry, &gate),
        Some(GcDecision::Skip(SkipReason::DryRun))
    );
    let first = dry
        .items
        .iter()
        .find(|i| i.kind == GcKind::ExpiredRamScratch)
        .map(|i| i.bytes);
    assert!(first == Some(4_096) && sb.ram.join("spawn-old/a").exists());

    let app = sweep_at(&plan, &facts, true, now);
    assert_eq!(
        decision_of(&app, &sb.ram.join("spawn-old")),
        Some(GcDecision::Reclaim { bytes: 4_096 })
    );
    assert_eq!(
        decision_of(&app, &sb.ram.join("spawn-fresh")),
        Some(GcDecision::Skip(SkipReason::WithinTtl))
    );
    for p in ["spawn-d6-l1", "spawn-custom", "spawn-nested"] {
        assert_eq!(
            decision_of(&app, &sb.ram.join(p)),
            Some(GcDecision::Skip(SkipReason::OutsideAllowedRoot))
        );
    }
    assert_eq!(
        decision_of(&app, &sb.tmp.join("spawn-mnt")),
        Some(GcDecision::Skip(SkipReason::OutsideAllowedRoot))
    );
    assert!(!gate.exists() && !sb.tmp.join("spawn-runner.log").exists());
    assert!(sb.tmp.join("spawn-runner.txt").exists() && sb.ram.join("other-old/x").exists());
}

#[test]
fn gc_host_proc_parsers_walk_lock_and_toctou_contract() {
    let mtab = "22 1 8:1 / / rw - ext4 /dev/sda1 rw\n23 22 0:21 / /dev/shm rw - tmpfs tmpfs rw\n";
    let ms = Mounts(Some(Mounts::parse(mtab)));
    assert_eq!(ms.ram_backed(Path::new("/dev/shm/x")), Some(true));
    assert_eq!(ms.ram_backed(Path::new("/dev/shmx")), Some(false));
    assert_eq!(Mounts(None).ram_backed(Path::new("/dev/shm")), None);
    let hi = "MemTotal: 1000 kB\nMemAvailable: 50 kB\n";
    let ok = "MemTotal: 1000 kB\nMemAvailable: 100 kB\n";
    assert_eq!(MemoryPressure::of_meminfo(hi), MemoryPressure::High);
    assert_eq!(MemoryPressure::of_meminfo(ok), MemoryPressure::Normal);
    assert_eq!(MemoryPressure::of_meminfo(""), MemoryPressure::Unknown);
    let lks = "1: POSIX ADVISORY WRITE 1234 08:01:131074 0 EOF\n2: OFDLCK ADVISORY READ -1 103:02:42 0 EOF\n";
    assert_eq!(
        parse_locks(lks),
        HashSet::from([((0x08 << 8) | 0x01, 131_074), ((0x103 << 8) | 0x02, 42)])
    );
    let sks = "Num RefCount Protocol Flags Type St Inode Path\n0: 2 0 1 1 1 1 /run/a b.sock\n0: 2 0 1 1 1 2 @abs\n";
    assert_eq!(parse_sockets(sks), [PathBuf::from("/run/a b.sock")]);

    let (sb, pd) = (HostSandbox::new("walk"), temp_dir("proc"));
    let mixed = sb.tmp.join("spawn-mixed");
    aged_tree(&mixed, &["a/f"], 10, TMP_OLD_SECS);
    let m = fs::symlink_metadata(&mixed).unwrap();
    assert_eq!(walk_footprint(&mixed, &m, m.uid()).refused, None);
    assert_eq!(
        walk_footprint(&mixed, &m, m.uid().wrapping_add(1)).refused,
        Some(SkipReason::NotOwned)
    );

    fs::create_dir_all(pd.0.join("self")).unwrap();
    symlink("/", pd.0.join("self/cwd")).unwrap();
    assert!(matches!(Procs::from_proc(&pd.0), Procs::Blind));
    write_file(
        &pd.0.join("net/unix"),
        b"Num RefCount Protocol Flags Type St Inode Path\n",
        None,
    );
    let fm = fs::metadata(mixed.join("a/f")).unwrap();
    let maj = ((fm.dev() >> 8) & 0xfff) | ((fm.dev() >> 32) & 0xffff_f000);
    let min = (fm.dev() & 0xff) | ((fm.dev() >> 12) & 0xffff_ff00);
    let row = format!(
        "1: POSIX ADVISORY WRITE 1 {maj:02x}:{min:02x}:{} 0 EOF\n",
        fm.ino()
    );
    write_file(&pd.0.join("locks"), row.as_bytes(), None);
    let mut lf = HostFacts::read();
    lf.procs = Procs::from_proc(&pd.0);
    let d_lk = sweep_at(
        &sb.plan(),
        &lf,
        false,
        SystemTime::now() + Duration::from_secs(TMP_OLD_SECS),
    );
    let want = if cfg!(target_os = "linux") {
        SkipReason::ActivePidLock
    } else {
        SkipReason::DryRun
    };
    assert_eq!(decision_of(&d_lk, &mixed), Some(GcDecision::Skip(want)));

    let uid = m.uid();
    let (f1, sw) = (sb.tmp.join("spawn-r.log"), sb.tmp.join("sw"));
    write_file(&f1, b"old", None);
    let j1 = Judged::now(&f1);
    write_file(&sw, b"new", None);
    fs::rename(&sw, &f1).unwrap();
    assert!(matches!(j1.remove(uid), Err(Removal::Moved)) && fs::read(&f1).unwrap() == b"new");
    let d1 = sb.tmp.join("spawn-w");
    aged_tree(&d1, &["f"], 10, TMP_OLD_SECS);
    let j2 = Judged::now(&d1);
    fs::rename(&d1, sb.tmp.join("held1")).unwrap();
    write_file(&d1.join("f"), b"new", None);
    assert!(matches!(j2.remove(uid), Err(Removal::Moved)) && sb.tmp.join("held1/f").exists());
    let (pr, ch) = (sb.tmp.join("par"), sb.tmp.join("par/spawn-w"));
    aged_tree(&ch, &["f"], 10, TMP_OLD_SECS);
    let j3 = Judged::now(&ch);
    fs::rename(&pr, sb.tmp.join("held2")).unwrap();
    write_file(&ch.join("f"), b"new", None);
    assert!(
        matches!(j3.remove(uid), Err(Removal::Moved)) && sb.tmp.join("held2/spawn-w/f").exists()
    );
}
