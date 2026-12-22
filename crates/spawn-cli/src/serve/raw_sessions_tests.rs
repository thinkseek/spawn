use std::path::Path;

use spawn_node_proto::raw_archive::{open, seal};

use super::{
    SegmentView, is_raw_sessions_route, load_keys_from_paths, parse_s3_credentials,
    parse_segment_route, raw_sessions_answer, safe_local_storage_path,
};

#[test]
fn raw_sessions_route_matching_and_segment_ids() {
    assert!(is_raw_sessions_route("/api/raw-sessions"));
    assert_eq!(
        parse_segment_route("/api/raw-sessions/segments/42/ciphertext"),
        Some((42, SegmentView::Ciphertext))
    );
    assert_eq!(
        parse_segment_route("/api/raw-sessions/segments/42/plaintext"),
        Some((42, SegmentView::Plaintext))
    );
    assert!(!is_raw_sessions_route(
        "/api/raw-sessions/segments/0/ciphertext"
    ));
    assert!(!is_raw_sessions_route(
        "/api/raw-sessions/segments/-1/plaintext"
    ));
    assert!(!is_raw_sessions_route(
        "/api/raw-sessions/segments/abc/ciphertext"
    ));
    assert!(!is_raw_sessions_route("/api/raw-sessions/other"));
}

#[test]
fn load_keys_from_paths_derives_existing_backup_key_and_opens_srw1() {
    let dir = std::env::temp_dir().join(format!("spawn-raw-key-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let key_file = dir.join("backup.key.k2");
    std::fs::write(&key_file, "existing-owner-backup-key-material-32bytes!\n").unwrap();
    let keys = load_keys_from_paths(&[key_file.clone(), key_file.clone()]);
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].public_key().key_id(), "8c8f4e2166af8f3b");
    let ct = seal(&keys[0].public_key(), b"verbatim-turn\n").unwrap();
    assert_eq!(open(&keys[0], &ct).unwrap(), b"verbatim-turn\n");
    let _ = std::fs::remove_file(&key_file);
    let _ = std::fs::remove_dir(&dir);
}

#[test]
fn safe_local_storage_path_rejects_traversal() {
    let root = Path::new("/var/lib/spawn/artifacts");
    let ok =
        safe_local_storage_path(root, "raw-sessions/v1/mac24/claude_cli/aa/deadbeef.srw1").unwrap();
    assert_eq!(
        ok,
        root.join("raw-sessions/v1/mac24/claude_cli/aa/deadbeef.srw1")
    );
    for bad in [
        "",
        "/etc/passwd",
        "../secret",
        "raw-sessions/../secret",
        "a\\b",
        "a/./b",
    ] {
        assert!(safe_local_storage_path(root, bad).is_err(), "bad={bad:?}");
    }
}

#[test]
fn parse_s3_credentials_accepts_keep_and_r2_keys() {
    let (ak, sk) = parse_s3_credentials(
        "# keep credentials\nACCESS_KEY_ID='ak_test_123'\nSECRET_ACCESS_KEY=\"sk_test_456\"\n",
    )
    .unwrap();
    assert_eq!(ak.as_str(), "ak_test_123");
    assert_eq!(sk.as_str(), "sk_test_456");

    let (ak2, sk2) =
        parse_s3_credentials("R2_ACCESS_KEY_ID=r2ak\nR2_SECRET_ACCESS_KEY=r2sk\n").unwrap();
    assert_eq!(ak2.as_str(), "r2ak");
    assert_eq!(sk2.as_str(), "r2sk");

    assert!(parse_s3_credentials("ACCESS_KEY_ID=only_one\n").is_err());
}

#[test]
fn raw_sessions_answer_handles_unconfigured_db_and_bad_limit() {
    crate::serve::with_reader_url("", || {
        let ans = raw_sessions_answer("");
        assert_eq!(ans.status, 200);
        let body: serde_json::Value = serde_json::from_str(&ans.body).unwrap();
        assert_eq!(body["totals"]["sessions"], 0);
        assert_eq!(body["sessions"].as_array().unwrap().len(), 0);
        assert!(body["server_decrypt_key_ids"].is_array());

        let bad = raw_sessions_answer("limit=notanumber");
        assert_eq!(bad.status, 400);
    });
}
