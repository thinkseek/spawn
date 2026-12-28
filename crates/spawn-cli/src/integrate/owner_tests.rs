#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use crate::sources::test_git as git;

fn commit(work: &str, name: &str, body: &str, message: &str) -> String {
    std::fs::write(std::path::Path::new(work).join(name), body).unwrap();
    git(&["-C", work, "add", "."]).unwrap();
    git(&[
        "-C",
        work,
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@localhost",
        "commit",
        "-q",
        "-m",
        message,
    ])
    .unwrap();
    git(&["-C", work, "rev-parse", "HEAD"]).unwrap()
}

#[test]
fn owner_graft_push_rolls_back_with_expected_new_lease() {
    let root = crate::test_scratch::TestScratch::new("owner", "graft-rb");
    let remote = root.join("remote.git");
    let source = root.join("source.git");
    let work = root.join("work");
    let (remote_s, source_s, work_s) = (
        remote.to_string_lossy().to_string(),
        source.to_string_lossy().to_string(),
        work.to_string_lossy().to_string(),
    );
    for dir in [&remote_s, &source_s] {
        git(&["init", "-q", "--bare", "--initial-branch=main", dir]).unwrap();
    }
    git(&["init", "-q", "--initial-branch=main", &work_s]).unwrap();
    let c0 = commit(&work_s, "a.txt", "one\n", "base");
    let url = format!("file://{remote_s}");
    for target in [&remote_s, &url] {
        git(&["-C", &work_s, "push", "-q", target, "main:refs/heads/main"]).unwrap();
    }
    let c1 = commit(&work_s, "a.txt", "two\n", "advance");
    git(&[
        "-C",
        &work_s,
        "push",
        "-q",
        &source_s,
        &format!("{c1}:refs/heads/candidate"),
    ])
    .unwrap();
    let head = |dir: &str| git(&["--git-dir", dir, "rev-parse", "refs/heads/main"]).unwrap();

    // Owner landing reaches Graft (remote main -> c1) with lease pinned to c0.
    super::super::upstream::push_lease_to(&source_s, &url, "main", &c0, &c1, None).unwrap();
    assert_eq!(head(&remote_s), c1);
    // Local CAS failure compensation pushes c0 back with lease pinned to the new c1.
    super::super::upstream::push_lease_to(&source_s, &url, "main", &c1, &c0, None).unwrap();
    assert_eq!(head(&remote_s), c0);
    // Compensation with a stale expected value is refused, never clobbering a concurrent move.
    assert!(
        super::super::upstream::push_lease_to(&source_s, &url, "main", &c1, &c1, None).is_err()
    );
    assert_eq!(head(&remote_s), c0);
}
