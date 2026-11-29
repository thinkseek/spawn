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
