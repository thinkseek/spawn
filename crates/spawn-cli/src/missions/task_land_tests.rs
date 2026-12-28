use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

use super::TempDirGuard;
use crate::test_scratch::TestScratch;

#[test]
fn temp_dir_guard_is_private_and_refuses_pre_created_symlinks() {
    let scratch = TestScratch::new("temp-dir-guard", "private");
    let victim = scratch.0.join("victim");
    std::fs::create_dir(&victim).expect("victim dir");
    symlink(&victim, scratch.0.join("spawn-case-aaaa")).expect("pre-created symlink");

    let mut names = ["spawn-case-aaaa", "spawn-case-bbbb"].into_iter();
    let guard = TempDirGuard::create_in(&scratch.0, "spawn-case", &mut |_| {
        Ok(names.next().expect("name").to_string())
    })
    .expect("fresh name after symlink collision");
    assert_eq!(
        guard.path.file_name().and_then(|n| n.to_str()),
        Some("spawn-case-bbbb")
    );
    let meta = std::fs::symlink_metadata(&guard.path).expect("metadata");
    assert!(meta.file_type().is_dir() && !meta.file_type().is_symlink());
    assert_eq!(meta.permissions().mode() & 0o777, 0o700);
    assert_eq!(meta.uid(), rustix::process::geteuid().as_raw());

    let mut colliding = |_attempt: usize| Ok("spawn-case-aaaa".to_string());
    let err = TempDirGuard::create_in(&scratch.0, "spawn-case", &mut colliding)
        .err()
        .expect("a pre-created symlink is refused, never followed");
    assert!(err.contains("spawn-case"), "{err}");
    let victim_meta = std::fs::symlink_metadata(&victim).expect("victim metadata");
    assert!(victim_meta.file_type().is_dir());
    drop(guard);
    assert!(std::fs::symlink_metadata(scratch.0.join("spawn-case-bbbb")).is_err());
}
