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
    let path = std::env::temp_dir().join(format!("spawn-raw-seed-{}.key", std::process::id()));
    fs::write(&path, "existing-backup-passphrase-never-rotated\n").unwrap();
    let sk1 = load_secret_key(path.to_str().unwrap()).unwrap();
    let sk2 = load_secret_key(path.to_str().unwrap()).unwrap();
    assert_eq!(sk1.public_key(), sk2.public_key());
    let _ = fs::remove_file(&path);
}
