use super::*;
use spawn_node_proto::raw_archive::seal;

#[test]
fn reassembles_multi_segment_encrypted_transcript_verbatim() {
    let base = std::env::temp_dir().join(format!("spawn-raw-export-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let local_store = base.join("store");
    let out_dir = base.join("out");
    fs::create_dir_all(&local_store).unwrap();

    let sk = ArchiveSecretKey::generate().unwrap();
    let pk = sk.public_key();
    let seg1 = b"{\"role\":\"user\",\"content\":\"sk-ant-raw-verbatim-1\"}\n";
    let seg2 = b"{\"role\":\"assistant\",\"content\":\"full verbatim reply\"}\n";
    let ct1 = seal(&pk, seg1).unwrap();
    let ct2 = seal(&pk, seg2).unwrap();
    let key1 = format!("raw-sessions/v1/n252/t3_code/aa/{}.srw1", sha256_hex(&ct1));
    let key2 = format!("raw-sessions/v1/n252/t3_code/bb/{}.srw1", sha256_hex(&ct2));
    for (key, ct) in [(&key1, &ct1), (&key2, &ct2)] {
        let path = local_store.join(key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, ct).unwrap();
    }
    let make_row = |id, offset, plain: &[u8], ct: &[u8], key: String| RawSessionSegmentRow {
        id,
        node_id: "a".repeat(64),
        node_name: "n252".into(),
        cell_id: "c0".into(),
        source_kind: "t3_code".into(),
        engine: "claude".into(),
        artifact_kind: "native_transcript".into(),
        session_key: "t3:proj:s1".into(),
        logical_path: "t3/proj/s1.jsonl".into(),
        job_id: None,
        lease_epoch: None,
        spawn_session_id: None,
        native_session_id: Some("s1".into()),
        generation: 0,
        byte_offset: offset,
        plain_bytes: i64::try_from(plain.len()).unwrap(),
        plain_sha256: sha256_hex(plain),
        ciphertext_bytes: i64::try_from(ct.len()).unwrap(),
        ciphertext_sha256: sha256_hex(ct),
        recipient_key_id: pk.key_id(),
        storage_backend: "local".into(),
        storage_key: key,
        captured_at_ms: 1_796_000_000_000,
        ingested_at_ms: 1_796_000_000_100,
    };
    let rows = vec![
        make_row(1, 0, seg1, &ct1, key1),
        make_row(2, i64::try_from(seg1.len()).unwrap(), seg2, &ct2, key2),
    ];
    let stats = reassemble_rows(&sk, &rows, &out_dir, Some(&local_store), None).unwrap();
    assert_eq!(
        stats,
        ExportStats {
            files: 1,
            segments: 2,
            plain_bytes: (seg1.len() + seg2.len()) as u64,
        }
    );
    let restored = fs::read(out_dir.join("n252/gen-0/t3/proj/s1.jsonl")).unwrap();
    let mut expected = Vec::new();
    expected.extend_from_slice(seg1);
    expected.extend_from_slice(seg2);
    assert_eq!(restored, expected);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn load_secret_key_derives_deterministically_from_existing_backup_key_file() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let path = std::env::temp_dir().join(format!("spawn-raw-seed-{}.key", std::process::id()));
    let _ = fs::remove_file(&path);
    fs::write(&path, "existing-backup-passphrase-never-rotated\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_secret_key(path.to_str().unwrap()).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let sk1 = load_secret_key(path.to_str().unwrap()).unwrap();
    let sk2 = load_secret_key(path.to_str().unwrap()).unwrap();
    assert_eq!(sk1.public_key(), sk2.public_key());
    let link = std::env::temp_dir().join(format!("spawn-raw-seed-{}.link", std::process::id()));
    let _ = fs::remove_file(&link);
    symlink(&path, &link).unwrap();
    assert!(load_secret_key(link.to_str().unwrap()).is_err());
    let _ = fs::remove_file(&link);
    let _ = fs::remove_file(&path);
}

#[test]
fn audit60_load_secret_key_rejects_oversized_input() {
    use std::os::unix::fs::PermissionsExt as _;
    let path = std::env::temp_dir().join(format!("spawn-raw-big-{}.key", std::process::id()));
    let _ = fs::remove_file(&path);
    fs::write(
        &path,
        "x".repeat(usize::try_from(MAX_KEY_BYTES).unwrap() + 1),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(load_secret_key(path.to_str().unwrap()).is_err());
    let _ = fs::remove_file(&path);
}

#[test]
fn audit60_safe_local_storage_path_rejects_traversal() {
    let root = Path::new("/tmp/raw-root");
    for bad in [
        "",
        "/etc/passwd",
        "../secret",
        "a/../../secret",
        "a//b",
        "a/./b",
        "a\\b",
        "a\0b",
        "a/",
    ] {
        assert!(
            safe_local_storage_path(root, bad).is_err(),
            "expected rejection: {bad:?}"
        );
    }
    assert_eq!(
        safe_local_storage_path(root, "raw-sessions/v1/a.srw1").unwrap(),
        root.join("raw-sessions/v1/a.srw1")
    );
}

#[test]
fn audit60_export_and_decrypt_are_private_and_reject_symlinks() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let base = std::env::temp_dir().join(format!("spawn-raw-private-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let local_store = base.join("store");
    let out_dir = base.join("out");
    fs::create_dir_all(&local_store).unwrap();
    let sk = ArchiveSecretKey::generate().unwrap();
    let pk = sk.public_key();
    let seg = b"private segment\n";
    let ct = seal(&pk, seg).unwrap();
    let key = format!("raw-sessions/v1/n1/t3_code/aa/{}.srw1", sha256_hex(&ct));
    let src = local_store.join(&key);
    fs::create_dir_all(src.parent().unwrap()).unwrap();
    fs::write(&src, &ct).unwrap();
    let row = RawSessionSegmentRow {
        id: 1,
        node_id: "a".repeat(64),
        node_name: "n1".into(),
        cell_id: "c0".into(),
        source_kind: "t3_code".into(),
        engine: "claude".into(),
        artifact_kind: "native_transcript".into(),
        session_key: "t3:proj:s1".into(),
        logical_path: "t3/proj/s1.jsonl".into(),
        job_id: None,
        lease_epoch: None,
        spawn_session_id: None,
        native_session_id: Some("s1".into()),
        generation: 0,
        byte_offset: 0,
        plain_bytes: i64::try_from(seg.len()).unwrap(),
        plain_sha256: sha256_hex(seg),
        ciphertext_bytes: i64::try_from(ct.len()).unwrap(),
        ciphertext_sha256: sha256_hex(&ct),
        recipient_key_id: pk.key_id(),
        storage_backend: "local".into(),
        storage_key: key,
        captured_at_ms: 1,
        ingested_at_ms: 2,
    };
    // Pre-existing longer file must be truncated to the exact reassembled bytes.
    let dest = out_dir.join("n1/gen-0/t3/proj/s1.jsonl");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, b"stale tail that must disappear").unwrap();
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).unwrap();
    reassemble_rows(
        &sk,
        std::slice::from_ref(&row),
        &out_dir,
        Some(&local_store),
        None,
    )
    .unwrap();
    assert_eq!(fs::read(&dest).unwrap(), seg);
    assert_eq!(
        fs::symlink_metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let fresh_out = base.join("fresh-out");
    reassemble_rows(
        &sk,
        std::slice::from_ref(&row),
        &fresh_out,
        Some(&local_store),
        None,
    )
    .unwrap();
    let fresh_dest = fresh_out.join("n1/gen-0/t3/proj/s1.jsonl");
    assert_eq!(fs::read(&fresh_dest).unwrap(), seg);
    assert_eq!(
        fs::symlink_metadata(fresh_dest.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    // Symlinked export destination is refused without touching the victim.
    let victim = base.join("victim");
    fs::write(&victim, b"keep").unwrap();
    let bad_out = base.join("bad-out");
    let bad_dest = bad_out.join("n1/gen-0/t3/proj/s1.jsonl");
    fs::create_dir_all(bad_dest.parent().unwrap()).unwrap();
    symlink(&victim, &bad_dest).unwrap();
    assert!(reassemble_rows(&sk, &[row], &bad_out, Some(&local_store), None).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"keep");

    // Atomic private write replaces a symlink instead of following it.
    let plain = base.join("plain.out");
    symlink(&victim, &plain).unwrap();
    write_private_file(&plain, b"decrypted").unwrap();
    assert_eq!(fs::read(&victim).unwrap(), b"keep");
    assert!(
        !fs::symlink_metadata(&plain)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&plain).unwrap(), b"decrypted");
    assert_eq!(
        fs::symlink_metadata(&plain).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let _ = fs::remove_dir_all(&base);
}
