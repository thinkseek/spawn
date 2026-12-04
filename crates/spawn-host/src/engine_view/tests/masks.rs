#![cfg(test)]

use super::{plan, view_in};

/// The re-bound engine home itself is planned (the baseline the next
/// tests break): agy's home below the masked `~/.gemini`.
#[test]
fn an_engine_home_below_another_engines_masked_home_is_re_bound() {
    let scratch = crate::Scratch::new("spawn-view-unit");
    let (view, workspace, engine_home) = view_in(&scratch);
    let planned = plan(&view, &workspace, &engine_home).expect("plan");
    let engine_home = std::fs::canonicalize(&engine_home).expect("home");
    assert!(
        planned.masks.iter().any(|mask| *mask
            == super::Mask::Directory(engine_home.parent().expect("gemini").to_path_buf()))
    );
}

/// A directory mask inside the re-bound engine home (the loop's TMPDIR
/// there) is not pruned away from the check: its writable bind would
/// show it, so the plan is refused.
#[test]
fn a_directory_mask_inside_a_re_bound_engine_home_is_refused() {
    let scratch = crate::Scratch::new("spawn-view-unit");
    let (mut view, workspace, engine_home) = view_in(&scratch);
    let nested = engine_home.join("shared-tmp");
    std::fs::create_dir_all(&nested).expect("nested");
    view.config.host_tmpdir = Some(nested);
    let refused = plan(&view, &workspace, &engine_home).expect_err("nested directory");
    assert!(refused.contains("overlaps"), "{refused}");
    assert!(refused.contains("shared-tmp"), "{refused}");
}

/// The same for a regular-file mask inside the re-bound engine home.
#[test]
fn a_file_mask_inside_a_re_bound_engine_home_is_refused() {
    let scratch = crate::Scratch::new("spawn-view-unit");
    let (mut view, workspace, engine_home) = view_in(&scratch);
    let nested = engine_home.join("loop.env");
    std::fs::write(&nested, "secret").expect("nested");
    view.config.extra_files = vec![nested];
    let refused = plan(&view, &workspace, &engine_home).expect_err("nested file");
    assert!(refused.contains("overlaps"), "{refused}");
    assert!(refused.contains("loop.env"), "{refused}");
}

/// An engine home refused for lying in a mask (`~/.ssh`) is never made
/// on disk: it is checked where it would resolve first.
#[test]
fn a_refused_engine_home_is_not_created() {
    let scratch = crate::Scratch::new("spawn-view-unit");
    let (view, workspace, _) = view_in(&scratch);
    let inside_ssh = scratch.join("home/.ssh/agy-home/deeper");
    let refused = plan(&view, &workspace, &inside_ssh).expect_err("in ~/.ssh");
    assert!(refused.contains("overlaps"), "{refused}");
    assert!(!scratch.join("home/.ssh/agy-home").exists(), "made on disk");
    // An accepted, missing one is made, 0700.
    let fresh = scratch.join("home/.codex/agy");
    std::fs::create_dir_all(scratch.join("home/.codex")).expect("codex");
    plan(&view, &workspace, &fresh).expect("below ~/.codex");
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(&fresh).expect("made").permissions(),
    );
    assert_eq!(mode & 0o777, 0o700);
}

/// `empty_file` always lands as an exact 0444, zero-byte regular file. The
/// open mode alone is masked by the process umask (under `umask 0077` a
/// 0444 open creates a 0400 file), so the permissions are set explicitly
/// before the atomic rename. A second call reuses the sound file as-is.
#[test]
fn empty_file_is_exact_0444_and_zero_bytes_regardless_of_umask() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = crate::Scratch::new("spawn-view-empty-file");
    let (view, _workspace, _engine_home) = view_in(&scratch);

    let empty = view.empty_file().expect("empty_file creates the mask");
    let meta = std::fs::symlink_metadata(&empty).expect("mask metadata");
    assert!(meta.is_file(), "the mask is a regular file");
    assert_eq!(meta.len(), 0, "the mask is empty");
    assert_eq!(
        meta.permissions().mode() & 0o7777,
        0o444,
        "the mask keeps exact 0444 bits even under a restrictive umask"
    );

    let again = view.empty_file().expect("empty_file is idempotent");
    assert_eq!(again, empty, "the sound mask is reused, never recreated");
    let reused = std::fs::symlink_metadata(&again).expect("reused metadata");
    assert!(reused.is_file() && reused.len() == 0);
    assert_eq!(reused.permissions().mode() & 0o7777, 0o444);
}
