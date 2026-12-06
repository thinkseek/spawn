#![cfg(test)]
//! Release GC: the upgrade lock, the retained set, fail-closed state and
//! the `.gc-trash-*` staging.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::symlink;
use std::time::{Duration, SystemTime};

use super::{GC_TRASH_PREFIX, TempDir, create_release, set_old_mtime, sweep_releases, write_file};

#[test]
fn release_gc_skips_when_upgrade_lock_is_held() {
    let tmp = TempDir::new("lock_busy");
    create_release(&tmp.0, "v1", true, Some(40 * 86_400));
    create_release(&tmp.0, "v2", true, Some(30 * 86_400));
    create_release(&tmp.0, "v3", true, Some(20 * 86_400));

    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(tmp.0.join("self-upgrade.lock"))
        .expect("open lock");
    lock_file.lock().expect("hold exclusive lock");

    let mut warnings = Vec::new();
    let res =
        sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings).expect("sweep releases");
    assert_eq!(res.skipped_reason.as_deref(), Some("upgrade_in_progress"));
    assert!(tmp.0.join("releases/v1").exists());
}

#[test]
fn release_gc_protects_retained_set_legacy_web_and_symlinks() {
    let tmp = TempDir::new("retention_matrix");
    let outside = TempDir::new("outside_target");
    write_file(&outside.0.join("precious.txt"), b"keep", None);

    create_release(&tmp.0, "v1-old", true, Some(40 * 86_400));
    create_release(&tmp.0, "v2-prev", true, Some(35 * 86_400));
    create_release(&tmp.0, "v3-target", true, Some(30 * 86_400));
    create_release(&tmp.0, "v4-recent", true, Some(2 * 86_400));
    create_release(&tmp.0, "v5-curr", true, Some(86_400));
    create_release(&tmp.0, "pre-upgrade-recent", false, Some(3 * 86_400));
    create_release(&tmp.0, "pre-upgrade-stale", false, Some(20 * 86_400));

    symlink("releases/v5-curr", tmp.0.join("current")).expect("current link");
    symlink("releases/v2-prev", tmp.0.join("previous")).expect("previous link");
    symlink("web-extracted/v5-curr", tmp.0.join("web")).expect("web link");
    write_file(
        &tmp.0.join("upgrade-state.json"),
        br#"{"current_version":"v5-curr","previous_version":"v2-prev","target_version":"v3-target"}"#,
        None,
    );

    // Symlink escape trap inside releases/: must never touch outside target.
    symlink(&outside.0, tmp.0.join("releases/escape-link")).expect("escape symlink");

    // Legacy web.prev (8 days old) and web.pre-symlink (3 days old).
    write_file(&tmp.0.join("web.prev/app.js"), b"old", Some(8 * 86_400));
    set_old_mtime(&tmp.0.join("web.prev"), 8 * 86_400);
    write_file(
        &tmp.0.join("web.pre-symlink/app.js"),
        b"recent",
        Some(3 * 86_400),
    );
    set_old_mtime(&tmp.0.join("web.pre-symlink"), 3 * 86_400);

    let mut warnings = Vec::new();
    let dry = sweep_releases(&tmp.0, 2, false, SystemTime::now(), &mut warnings)
        .expect("dry-run releases");
    assert_eq!(dry.pruned_releases, vec!["pre-upgrade-stale", "v1-old"]);
    assert_eq!(dry.pruned_web_extracted, vec!["v1-old"]);
    assert_eq!(dry.pruned_legacy_web, vec!["web.prev"]);
    assert!(tmp.0.join("releases/v1-old").exists());
    assert!(tmp.0.join("web.prev").exists());

    let applied =
        sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings).expect("apply releases");
    assert_eq!(applied.pruned_releases, vec!["pre-upgrade-stale", "v1-old"]);
    assert!(!tmp.0.join("releases/v1-old").exists());
    assert!(!tmp.0.join("releases/pre-upgrade-stale").exists());
    assert!(!tmp.0.join("web-extracted/v1-old").exists());
    assert!(!tmp.0.join("web.prev").exists());
    assert!(tmp.0.join("web.pre-symlink").exists());

    // Mandatory retained tags remain intact.
    for kept in [
        "v2-prev",
        "v3-target",
        "v4-recent",
        "v5-curr",
        "pre-upgrade-recent",
    ] {
        assert!(tmp.0.join("releases").join(kept).is_dir(), "missing {kept}");
    }
    assert!(outside.0.join("precious.txt").exists());
}

#[test]
fn release_gc_fails_closed_on_corrupt_upgrade_state_and_broken_web_link() {
    let tmp = TempDir::new("fail_closed");
    create_release(&tmp.0, "v1", true, Some(40 * 86_400));
    create_release(&tmp.0, "v2", true, Some(30 * 86_400));
    create_release(&tmp.0, "v3", true, Some(20 * 86_400));
    write_file(&tmp.0.join("upgrade-state.json"), b"{bad json", None);

    let mut warnings = Vec::new();
    let res =
        sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings).expect("corrupt state");
    assert_eq!(res.skipped_reason.as_deref(), Some("corrupt_upgrade_state"));
    assert!(tmp.0.join("releases/v1").exists());

    // Fix upgrade-state.json, leave `web` symlink dangling -> legacy web.prev must stay!
    write_file(
        &tmp.0.join("upgrade-state.json"),
        br#"{"current_version":"v3","previous_version":"v2"}"#,
        None,
    );
    symlink("releases/v2", tmp.0.join("previous")).expect("previous link");
    symlink("web-extracted/missing", tmp.0.join("web")).expect("dangling web link");
    write_file(&tmp.0.join("web.prev/app.js"), b"keep", Some(30 * 86_400));
    set_old_mtime(&tmp.0.join("web.prev"), 30 * 86_400);

    let applied = sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings)
        .expect("apply with dangling web link");
    assert!(applied.pruned_legacy_web.is_empty());
    assert!(tmp.0.join("web.prev").exists());
}

#[test]
fn release_gc_releases_upgrade_lock_immediately_and_cleans_stale_trash() {
    let tmp = TempDir::new("lock_scope");
    create_release(&tmp.0, "v1-old", true, Some(40 * 86_400));
    create_release(&tmp.0, "v2-mid", true, Some(30 * 86_400));
    create_release(&tmp.0, "v3-curr", true, Some(20 * 86_400));

    // Seed stale (>1h) and fresh (<1h) leftover `.gc-trash-*` directories.
    write_file(
        &tmp.0.join("releases/.gc-trash-999-1-old/spawn"),
        b"stale-trash",
        Some(7_200),
    );
    set_old_mtime(&tmp.0.join("releases/.gc-trash-999-1-old"), 7_200);
    write_file(
        &tmp.0.join("releases/.gc-trash-999-2-live/spawn"),
        b"live-trash",
        Some(30),
    );
    set_old_mtime(&tmp.0.join("releases/.gc-trash-999-2-live"), 30);

    let mut warnings = Vec::new();
    let applied =
        sweep_releases(&tmp.0, 2, true, SystemTime::now(), &mut warnings).expect("apply releases");
    assert_eq!(applied.pruned_releases, vec!["v1-old"]);
    assert!(!tmp.0.join("releases/v1-old").exists());
    assert!(!tmp.0.join("releases/.gc-trash-999-1-old").exists());
    assert!(tmp.0.join("releases/.gc-trash-999-2-live").exists());

    // No `.gc-trash-*` created by this pid remains.
    let own_prefix = format!("{GC_TRASH_PREFIX}{}-", std::process::id());
    for dir in [
        tmp.0.join("releases"),
        tmp.0.join("web-extracted"),
        tmp.0.clone(),
    ] {
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                assert!(!name.starts_with(&own_prefix), "leftover trash {name}");
            }
        }
    }

    // `self-upgrade.lock` is released immediately after `sweep_releases` returns.
    let lock_check = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(tmp.0.join("self-upgrade.lock"))
        .expect("open lock after sweep_releases");
    lock_check
        .try_lock()
        .expect("self-upgrade.lock must be unlocked immediately after release phase");
}

/// #342: staging an OLD-mtime release into `.gc-trash-*` must reset the
/// trash directory's mtime to the staging instant, so the 1h stale-trash
/// grace protects the freshly staged tree instead of sweeping it immediately
/// because the rename preserved the release's days-old mtime.
#[test]
fn staged_old_release_gets_fresh_mtime_and_full_stale_grace() {
    use super::super::trash::{detach_verified_dir, sweep_stale_trash_roots};

    let tmp = TempDir::new("trash_mtime_grace");
    let releases = tmp.0.join("releases");
    create_release(&tmp.0, "old-release", false, Some(40 * 86_400));
    let child = releases.join("old-release");

    // The fixture release directory really is far past the 1h grace.
    let old_meta = fs::symlink_metadata(&child).expect("stat old release");
    let old_age = SystemTime::now()
        .duration_since(old_meta.modified().expect("mtime"))
        .expect("old mtime in the past");
    assert!(
        old_age > Duration::from_hours(1),
        "fixture release must be older than the stale grace, got {old_age:?}"
    );

    let parent_canon = fs::canonicalize(&releases).expect("canonical releases dir");
    let mut dry_paths = Vec::new();
    let mut staged = Vec::new();
    detach_verified_dir(
        &parent_canon,
        &child,
        &old_meta,
        "old-release",
        true,
        &mut dry_paths,
        &mut staged,
    )
    .expect("stage the old release into .gc-trash");
    assert!(dry_paths.is_empty(), "apply mode must not record dry paths");
    assert_eq!(staged.len(), 1);
    let trash_path = staged[0].trash_path.clone();
    let trash_name = trash_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .expect("trash dir name");
    assert!(
        trash_name.starts_with(GC_TRASH_PREFIX) && trash_name.ends_with("-old-release"),
        "unexpected trash name {trash_name}"
    );
    assert!(!child.exists(), "the release was renamed away");
    assert!(trash_path.exists(), "the staged trash directory exists");

    // The staging reset the directory mtime to now (not the preserved old one).
    let trash_meta = fs::symlink_metadata(&trash_path).expect("stat staged trash");
    let trash_age = SystemTime::now()
        .duration_since(trash_meta.modified().expect("trash mtime"))
        .unwrap_or(Duration::MAX);
    assert!(
        trash_age < Duration::from_mins(1),
        "staged trash mtime must be reset to staging time, age {trash_age:?}"
    );

    // A stale sweep at the same instant must leave the freshly staged trash
    // in place: it now owns a full 1h grace. Without the mtime reset the
    // sweep would read the 40-day-old mtime and remove it.
    let canonical_rsi = fs::canonicalize(&tmp.0).expect("canonical rsi root");
    let mut freed_bytes = 0u64;
    let mut warnings = Vec::new();
    sweep_stale_trash_roots(
        &canonical_rsi,
        &tmp.0,
        SystemTime::now(),
        true,
        &mut freed_bytes,
        &mut warnings,
    )
    .expect("sweep stale trash");
    assert!(warnings.is_empty(), "stale sweep warned: {warnings:?}");
    assert!(
        trash_path.exists(),
        "freshly staged old-mtime release must keep its full 1h grace"
    );
}
