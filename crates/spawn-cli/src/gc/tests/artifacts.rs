#![cfg(test)]
//! Node artifact GC: fail-closed without the database, and a blob touched
//! after the scan stays.

use std::fs::{self, OpenOptions};
use std::time::{Duration, SystemTime};

use spawn_postgres::NodeRelease;

use super::{
    ActiveRemoteJobRefs, ArtifactGcOutcome, ArtifactSweepCtx, RELEASE_GC_LOCK_FILE, TempDir,
    acquire_release_gc_lock, confirm_still_expired_before_delete, prune_artifact_blobs,
    set_old_mtime, sweep_artifacts, write_file,
};

#[test]
fn artifact_gc_fails_closed_without_db_and_preserves_active_jobs_and_digests() {
    let tmp = TempDir::new("artifacts");
    let art = tmp.0.join("node-artifacts");
    let res = tmp.0.join("node-results");

    let active_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let manifest_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let orphan_hex = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    write_file(
        &art.join("registry-manifest.json"),
        format!("{{\"registry\":\"sha256:{manifest_hex}\"}}").as_bytes(),
        Some(30 * 86_400),
    );
    write_file(
        &art.join("sha256/01").join(active_hex),
        b"active",
        Some(30 * 86_400),
    );
    write_file(
        &art.join("sha256/aa").join(manifest_hex),
        b"manifest",
        Some(30 * 86_400),
    );
    write_file(
        &art.join("sha256/bb").join(orphan_hex),
        b"orphan-blob",
        Some(30 * 86_400),
    );
    write_file(&art.join(".tmp/stale-part"), b"tmp", Some(30 * 86_400));
    write_file(
        &art.join("job-orphan-88/payload.bin"),
        b"old-job-art",
        Some(30 * 86_400),
    );
    set_old_mtime(&art.join("job-orphan-88"), 30 * 86_400);
    write_file(
        &art.join("job-active-01/payload.bin"),
        b"active-job-art",
        Some(30 * 86_400),
    );
    set_old_mtime(&art.join("job-active-01"), 30 * 86_400);
    write_file(
        &res.join("job-active-01.2/meta.json"),
        b"{}",
        Some(30 * 86_400),
    );
    set_old_mtime(&res.join("job-active-01.2"), 30 * 86_400);
    write_file(
        &res.join("job-orphan-99.1/meta.json"),
        b"{}",
        Some(30 * 86_400),
    );
    set_old_mtime(&res.join("job-orphan-99.1"), 30 * 86_400);

    // Fail-closed when active_refs is None (--disk-only / DB down).
    let mut warnings = Vec::new();
    let skipped = sweep_artifacts(
        &art,
        &res,
        7,
        true,
        None,
        None,
        SystemTime::now(),
        &mut warnings,
    )
    .expect("fail-closed");
    assert_eq!(skipped.skipped_reason.as_deref(), Some("db_unavailable"));
    assert!(art.join("sha256/bb").join(orphan_hex).exists());
    assert!(res.join("job-orphan-99.1").exists());
    assert!(art.join("job-orphan-88").exists());

    // With active DB refs: only unreferenced >7d orphan blob/result/job/tmp removed.
    let mut active_refs = ActiveRemoteJobRefs::default();
    active_refs.job_ids.insert("job-active-01".to_string());
    active_refs
        .artifact_digests
        .insert(format!("sha256:{active_hex}"));

    let cleaned = sweep_artifacts(
        &art,
        &res,
        7,
        true,
        Some(&active_refs),
        None,
        SystemTime::now(),
        &mut warnings,
    )
    .expect("apply artifact gc");
    assert_eq!(cleaned.pruned_results, vec!["job-orphan-99.1"]);
    assert_eq!(
        cleaned.pruned_artifacts,
        vec![
            "job-orphan-88".to_string(),
            format!("sha256/bb/{orphan_hex}"),
        ]
    );
    assert_eq!(cleaned.pruned_tmp_entries, 1);

    assert!(art.join("sha256/01").join(active_hex).exists());
    assert!(art.join("sha256/aa").join(manifest_hex).exists());
    assert!(art.join("job-active-01").exists());
    assert!(!art.join("job-orphan-88").exists());
    assert!(!art.join("sha256/bb").join(orphan_hex).exists());
    assert!(res.join("job-active-01.2").exists());
    assert!(!res.join("job-orphan-99.1").exists());
}

#[test]
fn confirm_still_expired_skips_blob_touched_after_scan() {
    let tmp = TempDir::new("restat_fresh");
    let art = tmp.0.join("node-artifacts");
    let hex = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let shard = art.join("sha256/cc");
    let blob = shard.join(hex);
    write_file(&blob, b"blob-bytes", Some(10 * 86_400));
    let shard_canon = fs::canonicalize(&shard).expect("canon shard");
    let retention = Duration::from_hours(168);

    assert!(
        confirm_still_expired_before_delete(&shard_canon, &blob, retention, false)
            .expect("still expired check")
            .is_some()
    );

    // Concurrent integrator touch refreshes mtime before actual unlink.
    OpenOptions::new()
        .write(true)
        .open(&blob)
        .expect("open blob")
        .set_modified(SystemTime::now())
        .expect("touch mtime");

    assert!(
        confirm_still_expired_before_delete(&shard_canon, &blob, retention, false)
            .expect("fresh check after touch")
            .is_none(),
        "refreshed blob must not be unlinked"
    );
}

#[test]
fn node_release_asset_blobs_are_protected_from_blob_gc() {
    let tmp = TempDir::new("node_release_gc");
    let art = tmp.0.join("node-artifacts");
    let res = tmp.0.join("node-results");

    let release_hex = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
    let orphan_hex = "e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2e2";

    // Both blobs are far past the 7-day retention, so age alone would delete
    // either one.
    write_file(
        &art.join("sha256/d1").join(release_hex),
        b"spawn-node-linux-amd64-release-binary",
        Some(30 * 86_400),
    );
    write_file(
        &art.join("sha256/e2").join(orphan_hex),
        b"orphan-blob",
        Some(30 * 86_400),
    );

    let mut assets = std::collections::BTreeMap::new();
    assets.insert("linux/amd64".to_string(), format!("sha256:{release_hex}"));
    let release = NodeRelease {
        seq: 7,
        tag: "v0.8.0".to_string(),
        build_sha: "0123456789abcdef".to_string(),
        assets,
        updated_at_ms: 1_764_000_000_000,
    };
    let job_refs = ActiveRemoteJobRefs::default();
    let mut warnings = Vec::new();

    let protected_sweep = sweep_artifacts(
        &art,
        &res,
        7,
        true,
        Some(&job_refs),
        Some(&release),
        SystemTime::now(),
        &mut warnings,
    )
    .expect("gc with release protection");
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert_eq!(
        protected_sweep.pruned_artifacts,
        vec![format!("sha256/e2/{orphan_hex}")]
    );
    assert!(
        art.join("sha256/d1").join(release_hex).exists(),
        "active release asset must survive GC"
    );
    assert!(!art.join("sha256/e2").join(orphan_hex).exists());

    // Without the release row the same old blob is ordinary orphan content
    // and is pruned — proving the survival above came from the ledger.
    let unprotected_sweep = sweep_artifacts(
        &art,
        &res,
        7,
        true,
        Some(&job_refs),
        None,
        SystemTime::now(),
        &mut warnings,
    )
    .expect("gc without release protection");
    assert_eq!(
        unprotected_sweep.pruned_artifacts,
        vec![format!("sha256/d1/{release_hex}")]
    );
    assert!(!art.join("sha256/d1").join(release_hex).exists());
}

fn node_release_ledger(seq: i64, tag: &str, hex: &str, updated_at_ms: i64) -> NodeRelease {
    let mut assets = std::collections::BTreeMap::new();
    assets.insert("linux/amd64".to_string(), format!("sha256:{hex}"));
    NodeRelease {
        seq,
        tag: tag.to_string(),
        build_sha: "0123456789abcdef".to_string(),
        assets,
        updated_at_ms,
    }
}

#[test]
fn reused_touched_release_blob_survives_sweep_artifacts() {
    let tmp = TempDir::new("reuse_touch_sweep");
    let art = tmp.0.join("node-artifacts");
    let res = tmp.0.join("node-results");

    let release_hex = "d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3";
    let orphan_hex = "e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4";

    // The release blob is 30 days old (past the 7-day retention) but the
    // publish-reuse path refreshed its mtime to now (mirrors
    // `stage_blob`'s reuse touch via the O_NOFOLLOW fd).
    let release_blob = art.join("sha256/d3").join(release_hex);
    write_file(
        &release_blob,
        b"spawn-node-linux-amd64-release-binary",
        Some(30 * 86_400),
    );
    OpenOptions::new()
        .write(true)
        .open(&release_blob)
        .expect("open reused blob for touch")
        .set_modified(SystemTime::now())
        .expect("touch reused blob");
    write_file(
        &art.join("sha256/e4").join(orphan_hex),
        b"orphan-blob",
        Some(30 * 86_400),
    );

    let release = node_release_ledger(8, "v0.8.1", release_hex, 1_764_000_000_000);
    let job_refs = ActiveRemoteJobRefs::default();
    let mut warnings = Vec::new();

    let swept = sweep_artifacts(
        &art,
        &res,
        7,
        true,
        Some(&job_refs),
        Some(&release),
        SystemTime::now(),
        &mut warnings,
    )
    .expect("sweep after reuse touch");
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert!(
        release_blob.exists(),
        "reused blob whose mtime was refreshed must survive the sweep"
    );
    assert_eq!(
        swept.pruned_artifacts,
        vec![format!("sha256/e4/{orphan_hex}")]
    );
    assert!(!art.join("sha256/e4").join(orphan_hex).exists());
}

#[test]
fn old_release_referenced_blob_spared_at_unlink_site() {
    let tmp = TempDir::new("release_digest_unlink");
    let art = tmp.0.join("node-artifacts");
    let job_refs = ActiveRemoteJobRefs::default();

    // An OLD release-referenced blob with an EMPTY protected snapshot (the GC
    // scanned the ledger before the publish reused it) is still spared by the
    // in-loop release digest re-check at the unlink site.
    let race_hex = "d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5";
    let race_blob = art.join("sha256/d5").join(race_hex);
    write_file(
        &race_blob,
        b"armed-blob-missed-by-snapshot",
        Some(30 * 86_400),
    );

    let race_release = node_release_ledger(9, "v0.8.2", race_hex, 1_764_000_000_001);
    let art_canon = fs::canonicalize(&art).expect("canonicalize artifacts root");
    let ctx = ArtifactSweepCtx {
        retention: Duration::from_hours(168),
        apply: true,
        refs: &job_refs,
        now: SystemTime::now(),
    };
    let empty_protected = std::collections::BTreeSet::new();
    let mut out = ArtifactGcOutcome::default();
    let mut direct_warnings = Vec::new();
    prune_artifact_blobs(
        &ctx,
        &art_canon,
        &art,
        &empty_protected,
        Some(&race_release),
        &mut out,
        &mut direct_warnings,
    )
    .expect("direct blob prune with release re-check");
    assert!(
        race_blob.exists(),
        "unlink-site release digest re-check must spare the armed blob"
    );
    assert!(
        out.pruned_artifacts.is_empty(),
        "no blob may be pruned while the release ledger references it: {:?}",
        out.pruned_artifacts
    );
    assert!(
        direct_warnings.is_empty(),
        "unexpected warnings: {direct_warnings:?}"
    );
}

/// R3 P1#2: the dedicated `.release-gc.lock` flock is an exclusive
/// serialization point between publish (`nodes::release`) and GC blob
/// pruning. A second acquire on an independent open file description (the
/// way a concurrent thread/process opens the lock) must block while the
/// first guard is held, then succeed after release; and the lock file at
/// the CAS root must never be swept as a blob or top-level artifact.
#[test]
fn release_gc_lock_serializes_holders_and_survives_a_sweep() {
    use std::sync::mpsc;
    use std::thread;

    let tmp = TempDir::new("release_gc_lock");
    let art = tmp.0.join("node-artifacts");
    let res = tmp.0.join("node-results");
    fs::create_dir_all(&art).expect("create artifacts root");

    // The helper creates the lock file and takes an exclusive flock.
    let guard = acquire_release_gc_lock(&art).expect("first release-gc lock");
    let lock_path = art.join(RELEASE_GC_LOCK_FILE);
    assert!(
        lock_path.is_file(),
        "the lock file is created at the CAS root"
    );

    // A second blocking acquire on another open description must wait while
    // `guard` lives (flock locks are tied to the open file description, so
    // two opens in one process/thread group still conflict).
    let (tx, rx) = mpsc::channel::<()>();
    let art_for_thread = art.clone();
    let waiter = thread::spawn(move || {
        let _second =
            acquire_release_gc_lock(&art_for_thread).expect("second lock after the first drops");
        tx.send(()).expect("report acquisition");
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "the second flock must block while the first guard is held"
    );

    // Releasing the first guard hands the lock to the waiter.
    drop(guard);
    rx.recv_timeout(Duration::from_secs(5))
        .expect("the waiter acquires the lock after release");
    waiter.join().expect("lock waiter thread");

    // A real apply-sweep over the root with an aged orphan blob removes only
    // that blob; the dot-prefixed lock file is skipped at every walk level.
    let orphan_hex = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0";
    write_file(
        &art.join("sha256/f0").join(orphan_hex),
        b"orphan-under-release-gc-lock-test",
        Some(30 * 86_400),
    );
    let job_refs = ActiveRemoteJobRefs::default();
    let mut warnings = Vec::new();
    let outcome = sweep_artifacts(
        &art,
        &res,
        7,
        true,
        Some(&job_refs),
        None,
        SystemTime::now(),
        &mut warnings,
    )
    .expect("sweep with the release-gc lock present");
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    assert!(
        lock_path.is_file(),
        ".release-gc.lock must survive the artifact sweep"
    );
    assert_eq!(
        outcome.pruned_artifacts,
        vec![format!("sha256/f0/{orphan_hex}")],
        "only the aged orphan blob is pruned"
    );
    assert!(!art.join("sha256/f0").join(orphan_hex).exists());
}
