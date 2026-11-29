#![cfg(test)]
//! Node artifact GC: fail-closed without the database, and a blob touched
//! after the scan stays.

use std::fs::{self, OpenOptions};
use std::time::{Duration, SystemTime};

use super::{
    ActiveRemoteJobRefs, TempDir, confirm_still_expired_before_delete, set_old_mtime,
    sweep_artifacts, write_file,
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
    let skipped = sweep_artifacts(&art, &res, 7, true, None, SystemTime::now(), &mut warnings)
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
