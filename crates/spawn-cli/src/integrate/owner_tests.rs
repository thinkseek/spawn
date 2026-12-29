#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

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

#[test]
fn moved_under_landing_names_the_lease_error_only_when_the_lease_failed() {
    assert_eq!(
        super::moved_under_landing("/s", "c1", None),
        "main of /s moved to c1 under the owner's landing"
    );
    assert_eq!(
        super::moved_under_landing("/s", "c1", Some("stale lease".into())),
        "main of /s moved to c1 under the owner's landing: stale lease"
    );
}

#[test]
fn land_abort_never_rolls_back_graft_after_local_source_main_moved() {
    let schema = spawn_postgres::testing::TestSchema::new("owner_land_abort_moved");
    let store = schema.store();
    let request: super::Request = serde_json::from_value(json!({
        "request": 7,
        "source": "/s",
        "commit": "a".repeat(40),
        "gated": true,
    }))
    .unwrap();
    let mission: super::super::Mission = serde_json::from_value(json!({
        "id": 1,
        "gate": "/tmp/gate",
        "accept": "gate",
        "source": "/s",
    }))
    .unwrap();
    let (main, candidate) = ("b".repeat(40), "c".repeat(40));
    let ctx = super::OwnerCandidate {
        mirror: std::path::Path::new("/m"),
        mission: &mission,
        request: &request,
        branch: "refs/heads/main",
        main: &main,
        candidate: &candidate,
    };
    let judged = super::land_abort(
        &store,
        &ctx,
        true,
        true,
        "update the mirror's main failed".into(),
        true,
    );
    assert!(
        matches!(judged, super::Judged::Again(ref why) if why == "update the mirror's main failed"),
        "{judged:?}"
    );
    assert!(store.source_push_outcome(7).unwrap().is_none());
}

#[test]
fn candidate_scenarios_refuses_a_symlinked_protected_file() {
    let root = crate::test_scratch::TestScratch::new("owner", "cand-symlink");
    let work = root.join("work");
    let work_s = work.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &work_s]).unwrap();
    let outside = root.join("victim");
    std::fs::write(&outside, "keep\n").unwrap();
    std::fs::create_dir_all(work.join("site")).unwrap();
    std::os::unix::fs::symlink(&outside, work.join("site/protected")).unwrap();
    std::fs::write(work.join("site/other"), "ok\n").unwrap();
    git(&["-C", &work_s, "add", "."]).unwrap();
    git(&[
        "-C",
        &work_s,
        "-c",
        "user.name=test",
        "-c",
        "user.email=test@localhost",
        "commit",
        "-q",
        "-m",
        "symlink",
    ])
    .unwrap();
    let commit = git(&["-C", &work_s, "rev-parse", "HEAD"]).unwrap();
    let mirror = work.join(".git").to_string_lossy().to_string();
    let err =
        super::candidate_scenarios(&mirror, &commit, "site", &root.join("extract")).unwrap_err();
    assert!(err.contains("not a regular file"), "{err}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep\n");
}

#[test]
fn lockfile_tab_separators_do_not_bypass_the_registry_check() {
    for (text, found) in [
        (
            "        version:\tfile:../x\n",
            "has a value that is not the registry's (version)",
        ),
        (
            "        version:\tlink:/etc\n",
            "has a value that is not the registry's (version)",
        ),
        ("    <<:\t*base\n", "has a merge key"),
        ("    version:\t*alias\n", "has an alias"),
    ] {
        assert_eq!(super::lock_refusal(text).as_deref(), Some(found), "{text}");
    }
}

#[test]
fn land_owner_does_not_ignore_a_mirror_update_ref_failure() {
    let root = crate::test_scratch::TestScratch::new("owner", "land-mirror-ref");
    let work = root.join("work");
    let source = root.join("source.git");
    let mirror = root.join("mirror.git");
    let (work_s, source_s, mirror_s) = (
        work.to_string_lossy().to_string(),
        source.to_string_lossy().to_string(),
        mirror.to_string_lossy().to_string(),
    );
    for dir in [&source_s, &mirror_s] {
        git(&["init", "-q", "--bare", "--initial-branch=main", dir]).unwrap();
    }
    git(&["init", "-q", "--initial-branch=main", &work_s]).unwrap();
    let c0 = commit(&work_s, "a.txt", "one\n", "base");
    git(&[
        "-C",
        &work_s,
        "push",
        "-q",
        &source_s,
        "main:refs/heads/main",
    ])
    .unwrap();
    git(&[
        "-C",
        &work_s,
        "push",
        "-q",
        &mirror_s,
        "main:refs/heads/main",
    ])
    .unwrap();
    let c1 = commit(&work_s, "a.txt", "two\n", "candidate");
    git(&[
        "-C",
        &work_s,
        "push",
        "-q",
        &source_s,
        "main:refs/heads/main",
    ])
    .unwrap();
    std::fs::create_dir_all(mirror.join("refs/heads")).unwrap();
    std::fs::write(mirror.join("refs/heads/main.lock"), "held\n").unwrap();

    let schema = spawn_postgres::testing::TestSchema::new("owner_land_mirror_ref");
    let store = schema.store();
    let request: super::Request = serde_json::from_value(json!({
        "request": 1,
        "source": source_s,
        "commit": c1,
        "gated": true,
    }))
    .unwrap();
    let mission: super::super::Mission = serde_json::from_value(json!({
        "id": 1,
        "gate": "/tmp/gate",
        "accept": "gate",
        "source": source_s,
    }))
    .unwrap();
    let judge = super::super::Judge {
        root: root.join("root"),
        gate: root.join("gate"),
        gate_env: Vec::new(),
        host: super::super::HostSettings {
            server_log: None,
            backoff: Duration::from_secs(1),
            cap: 2,
        },
        room: crate::gate::Room::from_env(|_| None),
        landed: Arc::new(Mutex::new(Vec::new())),
        stop: None,
        units: false,
        adopted: None,
        remote: super::super::remote::Route::Here,
        owner_database_url: None,
        pg_passfile: None,
        host_load_env: crate::config::GateLoadEnv::default(),
        active_envelope: crate::envelope::ActiveEnvelope::Off,
    };
    let ctx = super::OwnerCandidate {
        mirror: &mirror,
        mission: &mission,
        request: &request,
        branch: "refs/heads/main",
        main: &c0,
        candidate: &c1,
    };
    let judged = judge.land_owner(&store, &ctx, &json!({}));
    match judged {
        super::Judged::NoVerdict(why) | super::Judged::Again(why) => {
            assert!(why.contains("update the mirror's main"), "{why}");
        }
        other => panic!("expected a failed landing, got {other:?}"),
    }
    assert_eq!(
        git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).unwrap(),
        c0
    );
}
