//! Black-box contract matrix for `spawn-cas` store primitives: digests, layout
//! safety, pins, LRU GC, `Manifest` snapshots, and `ChunkIndex` verification &
//! self-healing repair.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use spawn_cas::{
    CAS_MARKER, CHUNK_MAX, CHUNKER_FASTCDC_V1, CasError, ChunkIndex, ChunkRef, Digest,
    KEEP_SNAPSHOTS, MAX_VERIFIED_CHUNKED_FILE_BYTES, MAX_VERIFIED_CHUNKED_FILE_CHUNKS, Manifest,
    NS_ARTIFACTS, NS_BLOB, NS_CONTEXT, OnDamage, PROV_PIN_OWNER, Quotas, Store, TMP_MAX_AGE,
    WriteBarrier, default_quotas, is_valid_name, sha256_of,
};

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scas-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("mkdir");
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn put_bytes(store: &Store, ns: &str, data: &[u8]) -> Digest {
    let d = sha256_of(data);
    store.put(ns, &mut &*data, &d).expect("put");
    d
}

fn overwrite_ro(path: &Path, bytes: &[u8]) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
}

#[test]
fn digest_store_safety_put_repair_and_symlink_contract() {
    let d = sha256_of(b"hello");
    assert_eq!(Digest::parse(&d.to_string()).unwrap(), d);
    for bad in [
        "",
        "blake3:aa",
        "sha256:short",
        &format!("sha256:{}", "A".repeat(64)),
    ] {
        assert!(Digest::parse(bad).is_err(), "{bad}");
    }
    assert!(is_valid_name("owner_1.a:b-c") && !is_valid_name("../bad") && !is_valid_name(""));

    let s = Scratch::new("safety");
    let foreign = s.0.join("foreign");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("note.txt"), b"x").unwrap();
    assert!(matches!(Store::open(&foreign), Err(CasError::NotCas(_))));

    let store = Store::open(s.0.join("cas")).unwrap();
    assert!(store.root().join(CAS_MARKER).is_file());

    let data = b"verified-payload";
    let digest = put_bytes(&store, NS_ARTIFACTS, data);
    assert_eq!(store.read(&digest).unwrap(), data);
    let obj_path = store.object_path(&digest);
    assert_eq!(
        fs::metadata(&obj_path).unwrap().permissions().mode() & 0o777,
        0o444
    );

    overwrite_ro(&obj_path, b"corrupted-payload");
    assert!(matches!(
        store.read_with(&digest, OnDamage::Keep),
        Err(CasError::Mismatch { .. })
    ));
    assert!(obj_path.exists());
    assert_eq!(
        store.put_or_repair_bytes(NS_ARTIFACTS, data).unwrap().0,
        digest
    );
    assert_eq!(store.read(&digest).unwrap(), data);

    let tmp = store.tmp_dir().join("bad-tmp");
    fs::write(&tmp, b"wrong").unwrap();
    assert!(matches!(
        store.commit(NS_ARTIFACTS, &tmp, &digest),
        Err(CasError::Mismatch { .. })
    ));
    assert!(!tmp.exists());

    let sym_d = sha256_of(b"symlink-target");
    let sym_path = store.object_path(&sym_d);
    fs::create_dir_all(sym_path.parent().unwrap()).unwrap();
    let outside = s.0.join("outside");
    fs::write(&outside, b"symlink-target").unwrap();
    symlink(&outside, &sym_path).unwrap();
    assert!(store.read(&sym_d).is_err());
}

#[test]
fn pins_lru_gc_quotas_and_manifest_snapshots_contract() {
    let s = Scratch::new("gc");
    let now = Arc::new(Mutex::new(SystemTime::now()));
    let clk = {
        let now = Arc::clone(&now);
        Arc::new(move || *now.lock().unwrap())
    };
    let store = Store::open(s.0.join("cas")).unwrap().with_clock(clk);

    let d1 = put_bytes(&store, NS_ARTIFACTS, &[1u8; 64]);
    *now.lock().unwrap() += Duration::from_secs(10);
    let d2 = put_bytes(&store, NS_ARTIFACTS, &[2u8; 64]);
    let dp = put_bytes(&store, NS_BLOB, &[3u8; 64]);
    store
        .pin_add("own", "p1", std::slice::from_ref(&d1))
        .unwrap();
    assert!(
        store
            .pin("bad/owner", "p1", std::slice::from_ref(&d1))
            .is_err()
    );

    let stale = store.tmp_dir().join("stale.part");
    fs::write(&stale, b"x").unwrap();
    *now.lock().unwrap() += TMP_MAX_AGE + Duration::from_mins(1);

    let rep = store
        .gc(&Quotas::from([
            (NS_ARTIFACTS.into(), 0),
            (NS_BLOB.into(), 0),
        ]))
        .unwrap();
    assert!(rep.evicted.contains(&d2) && !rep.evicted.contains(&d1) && !rep.evicted.contains(&dp));
    assert!(rep.kept_pinned >= 1 && rep.stale_tmp >= 1 && !stale.exists());
    assert!(store.read(&d1).is_ok() && store.read(&dp).is_ok());
    store.unpin("own", "p1").unwrap();
    assert!(!default_quotas().is_empty());

    let tree_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../spawn-node-proto/testdata/node-protocol-v1/tree");
    assert_eq!(
        Manifest::build(&tree_dir).unwrap().digest().to_string(),
        "sha256:191e8f57890fd35474a61e33b8876130b98c63388e00d05e7b4a36f4eb4e4707"
    );
    assert!(Manifest::parse(b"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  z\nsha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  a\n").is_err());
    let bad_dir = s.0.join("symtree");
    fs::create_dir_all(&bad_dir).unwrap();
    symlink(s.0.join("escape"), bad_dir.join("link")).unwrap();
    assert!(Manifest::build(&bad_dir).is_err());

    let mut snaps = Vec::new();
    for i in 0..=KEEP_SNAPSHOTS {
        let d = s.0.join(format!("snap-{i}"));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("f.txt"), format!("v{i}")).unwrap();
        let m = Manifest::build(&d).unwrap();
        store.put_snapshot(&d, &m, false).unwrap();
        snaps.push(m.digest());
    }
    let kept = store.keep_snapshots("ref1", &snaps).unwrap();
    assert_eq!(kept.kept.len(), KEEP_SNAPSHOTS);
    assert!(
        store
            .root()
            .join("pins")
            .join(PROV_PIN_OWNER)
            .join("ref1")
            .is_file()
    );
}

#[test]
fn chunk_index_verify_and_self_healing_repair_contract() {
    let s = Scratch::new("cidx");
    let store = Store::open(s.0.join("cas")).unwrap();
    let (c1, c2) = (b"chunk-one-bytes".to_vec(), b"chunk-two-bytes".to_vec());
    let mut full = c1.clone();
    full.extend_from_slice(&c2);
    let file_id = sha256_of(&full);
    let (d1, d2) = (
        put_bytes(&store, NS_BLOB, &c1),
        put_bytes(&store, NS_BLOB, &c2),
    );

    let good = ChunkIndex {
        file_id: file_id.clone(),
        file_size: u64::try_from(full.len()).unwrap(),
        chunker: CHUNKER_FASTCDC_V1,
        chunks: vec![
            ChunkRef {
                id: d1,
                len: u32::try_from(c1.len()).unwrap(),
            },
            ChunkRef {
                id: d2.clone(),
                len: u32::try_from(c2.len()).unwrap(),
            },
        ],
    };
    assert_eq!(
        store.verify_chunk_index(&file_id, &good).unwrap(),
        good.file_size
    );
    store.put_chunk_index(NS_BLOB, &good).unwrap();
    assert!(
        store
            .verify_chunk_index(&sha256_of(b"other"), &good)
            .is_err()
    );

    let mut bad_len = good.clone();
    bad_len.chunks[0].len += 1;
    assert!(store.verify_chunk_index(&file_id, &bad_len).is_err());
    let mut huge = good.clone();
    huge.file_size = MAX_VERIFIED_CHUNKED_FILE_BYTES + 1;
    assert!(store.verify_chunk_index(&file_id, &huge).is_err());

    overwrite_ro(&store.chunk_index_path(&file_id), b"garbage");
    store.put_chunk_index(NS_BLOB, &good).unwrap();
    assert_eq!(store.read_chunk_index(&file_id).unwrap(), good);

    let c2_path = store.object_path(&d2);
    overwrite_ro(&c2_path, b"tampered-chunk!");
    assert!(store.verify_chunk_index(&file_id, &good).is_err() && c2_path.exists());
    assert!(store.stream_blob(&file_id, &mut Vec::new()).is_err());
}

#[test]
fn publish_signal_wakes_waiter_when_object_lands() {
    let scratch = Scratch::new("publish-signal");
    let store = Arc::new(Store::open(&scratch.0).expect("open"));

    let start = store.publish_version();
    let waiter_store = Arc::clone(&store);
    let waiter = std::thread::spawn(move || {
        // Block until a publish advances the counter or 2 s elapse.
        waiter_store.wait_for_publish(start, Duration::from_secs(2))
    });

    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        store.publish_version(),
        start,
        "no publish before the writer"
    );
    put_bytes(&store, NS_BLOB, b"signal-me");

    let observed = waiter.join().unwrap();
    assert!(
        observed > start,
        "waiter must observe the publication version"
    );
    assert_eq!(store.publish_version(), observed);

    // A timed-out wait with no publish returns the same version and does not hang.
    let v = store.publish_version();
    let t0 = std::time::Instant::now();
    let got = store.wait_for_publish(v, Duration::from_millis(60));
    assert_eq!(got, v);
    assert!(t0.elapsed() >= Duration::from_millis(50));
}

#[test]
fn lru_gc_keeps_objects_referenced_by_another_namespace() {
    let s = Scratch::new("gc-cross-ns");
    let now = Arc::new(Mutex::new(SystemTime::now()));
    let clk = {
        let now = Arc::clone(&now);
        Arc::new(move || *now.lock().unwrap())
    };
    let store = Store::open(s.0.join("cas")).unwrap().with_clock(clk);
    let data = b"shared-between-namespaces";
    let d = put_bytes(&store, NS_ARTIFACTS, data);
    store.touch(NS_CONTEXT, &d).unwrap();
    *now.lock().unwrap() += Duration::from_secs(10);

    let rep = store
        .gc(&Quotas::from([(NS_ARTIFACTS.to_string(), 0)]))
        .unwrap();
    assert!(store.has(&d));
    assert_eq!(store.read(&d).unwrap(), data);
    assert!(rep.evicted.is_empty());
    assert_eq!(rep.freed_bytes, 0);
    assert_eq!(
        store.namespaces_of(&d).unwrap(),
        vec![NS_CONTEXT.to_string()]
    );

    let rep = store
        .gc(&Quotas::from([
            (NS_ARTIFACTS.to_string(), 0),
            (NS_CONTEXT.to_string(), 0),
        ]))
        .unwrap();
    assert!(!store.has(&d));
    assert!(rep.evicted.contains(&d));
    assert_eq!(rep.freed_bytes, u64::try_from(data.len()).unwrap());
}

#[test]
fn non_persistent_writers_hold_shared_gc_lock() {
    let s = Scratch::new("lock-shared");
    let store = Arc::new(Store::open(s.0.join("cas")).unwrap());
    let chunk = b"index-chunk".to_vec();
    let chunk_digest = sha256_of(&chunk);
    store
        .put(NS_ARTIFACTS, &mut &chunk[..], &chunk_digest)
        .unwrap();
    let index = ChunkIndex {
        file_id: sha256_of(&chunk),
        file_size: u64::try_from(chunk.len()).unwrap(),
        chunker: CHUNKER_FASTCDC_V1,
        chunks: vec![ChunkRef {
            id: chunk_digest,
            len: u32::try_from(chunk.len()).unwrap(),
        }],
    };

    let held = store.lock_gc().unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker_store = Arc::clone(&store);
    let worker = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let payload = b"blocked-put";
        let digest = sha256_of(payload);
        let ok = worker_store
            .put(NS_ARTIFACTS, &mut &payload[..], &digest)
            .is_ok();
        done_tx.send(ok).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(done_rx.recv_timeout(Duration::from_millis(400)).is_err());
    drop(held);
    assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    worker.join().unwrap();

    let held = store.lock_gc().unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker_store = Arc::clone(&store);
    let worker = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let ok = worker_store.put_chunk_index(NS_ARTIFACTS, &index).is_ok();
        done_tx.send(ok).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(done_rx.recv_timeout(Duration::from_millis(400)).is_err());
    drop(held);
    assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    worker.join().unwrap();
}

#[test]
fn bounded_read_accepts_max_cap_and_hashed_put_verifies_missing_hash() {
    let s = Scratch::new("bounded-hash");
    let store = Store::open(s.0.join("cas")).unwrap();
    let data = b"bounded-payload";
    let d = put_bytes(&store, NS_ARTIFACTS, data);
    assert_eq!(
        store
            .read_with_bounded(&d, OnDamage::Keep, u64::MAX)
            .unwrap(),
        data
    );

    let payload = b"good payload";
    let wrong = sha256_of(b"different payload");
    assert!(matches!(
        store.put_or_repair_hashed_bytes_with_barrier(
            NS_ARTIFACTS,
            payload,
            &wrong,
            WriteBarrier::Immediate,
        ),
        Err(CasError::Mismatch { .. })
    ));
    assert!(!store.has(&wrong));
    let right = sha256_of(payload);
    let (_, stored) = store
        .put_or_repair_hashed_bytes_with_barrier(
            NS_ARTIFACTS,
            payload,
            &right,
            WriteBarrier::Immediate,
        )
        .unwrap();
    assert!(stored);
    assert_eq!(store.read(&right).unwrap(), payload);
}

#[test]
fn chunk_index_verification_caps_file_size_and_chunk_count() {
    let s = Scratch::new("cidx-caps");
    let store = Store::open(s.0.join("cas")).unwrap();
    let fake_chunk = sha256_of(b"missing-chunk");
    let max_chunk_len = u32::try_from(CHUNK_MAX).unwrap();

    let big_chunks: Vec<ChunkRef> = (0..65)
        .map(|_| ChunkRef {
            id: fake_chunk.clone(),
            len: max_chunk_len,
        })
        .collect();
    let big_id = sha256_of(b"big-file-id");
    let big_index = ChunkIndex {
        file_id: big_id.clone(),
        file_size: 65 * u64::from(max_chunk_len),
        chunker: CHUNKER_FASTCDC_V1,
        chunks: big_chunks,
    };
    let path = store.chunk_index_path(&big_id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, big_index.encode().unwrap()).unwrap();
    assert!(matches!(
        store.stream_blob(&big_id, &mut Vec::new()),
        Err(CasError::CorruptIndex { .. })
    ));

    let many_chunks: Vec<ChunkRef> = (0..=MAX_VERIFIED_CHUNKED_FILE_CHUNKS)
        .map(|_| ChunkRef {
            id: fake_chunk.clone(),
            len: 1,
        })
        .collect();
    let count = many_chunks.len();
    let many_id = sha256_of(b"many-chunks-id");
    let many_index = ChunkIndex {
        file_id: many_id.clone(),
        file_size: u64::try_from(count).unwrap(),
        chunker: CHUNKER_FASTCDC_V1,
        chunks: many_chunks,
    };
    let path = store.chunk_index_path(&many_id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, many_index.encode().unwrap()).unwrap();
    assert!(matches!(
        store.stream_blob(&many_id, &mut Vec::new()),
        Err(CasError::CorruptIndex { .. })
    ));
}

#[test]
fn manifest_rejects_dangling_chained_symlink_escape() {
    let s = Scratch::new("symlink-chain");
    let root = s.0.join("root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("file.txt"), b"ok").unwrap();
    symlink("b/c", root.join("a")).unwrap();
    symlink("../../missing", root.join("b")).unwrap();
    assert!(matches!(
        Manifest::build(&root),
        Err(CasError::SymlinkEscape { .. })
    ));
}

#[test]
fn journal_reader_handles_sparse_oversized_file_without_preallocating() {
    let s = Scratch::new("sparse-journal");
    let store = Store::open(s.0.join("cas")).unwrap();
    let file = fs::File::create(store.refs_journal_path()).unwrap();
    file.set_len(1 << 40).unwrap();
    assert!(matches!(store.latest_seq(), Err(CasError::BadFormat(_))));
    assert!(store.read_ref_journal().is_err());
}

#[test]
fn pin_write_is_synced_and_persists_across_reopen() {
    let s = Scratch::new("pin-durable");
    let root = s.0.join("cas");
    let data = b"pin-durable";
    let d = sha256_of(data);
    {
        let store = Store::open(&root).unwrap();
        put_bytes(&store, NS_ARTIFACTS, data);
        store.pin("own", "ref", std::slice::from_ref(&d)).unwrap();
        let dir = root.join("pins").join("own");
        assert!(fs::read_dir(&dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".pin-")
        }));
    }
    let reopened = Store::open(&root).unwrap();
    assert!(reopened.pinned().unwrap().contains(&d));
    assert_eq!(
        fs::read_to_string(root.join("pins").join("own").join("ref")).unwrap(),
        format!("{d}\n")
    );
}
