//! Black-box contract matrix for `spawn-cas` store primitives: digests, layout
//! safety, pins, LRU GC, `Manifest` snapshots, and `ChunkIndex` verification &
//! self-healing repair.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use spawn_cas::{
    CAS_MARKER, CHUNKER_FASTCDC_V1, CasError, ChunkIndex, ChunkRef, Digest, KEEP_SNAPSHOTS,
    MAX_VERIFIED_CHUNKED_FILE_BYTES, Manifest, NS_ARTIFACTS, NS_BLOB, OnDamage, PROV_PIN_OWNER,
    Quotas, Store, TMP_MAX_AGE, default_quotas, is_valid_name, sha256_of,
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
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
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
    let foreign = s.join("foreign");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("note.txt"), b"x").unwrap();
    assert!(matches!(Store::open(&foreign), Err(CasError::NotCas(_))));

    let store = Store::open(s.join("cas")).unwrap();
    assert!(store.root().join(CAS_MARKER).is_file());

    let data = b"verified-payload";
    let digest = put_bytes(&store, NS_ARTIFACTS, data);
    assert_eq!(store.read(&digest).unwrap(), data);
    let obj_path = store.object_path(&digest);
    assert_eq!(
        fs::metadata(&obj_path).unwrap().permissions().mode() & 0o777,
        0o444
    );

    fs::set_permissions(&obj_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&obj_path, b"corrupted-payload").unwrap();
    fs::set_permissions(&obj_path, fs::Permissions::from_mode(0o444)).unwrap();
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
    let outside = s.join("outside");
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
    let store = Store::open(s.join("cas")).unwrap().with_clock(clk);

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

    let quotas = Quotas::from([(NS_ARTIFACTS.into(), 0), (NS_BLOB.into(), 0)]);
    let rep = store.gc(&quotas).unwrap();
    assert!(rep.evicted.contains(&d2) && !rep.evicted.contains(&d1) && !rep.evicted.contains(&dp));
    assert!(rep.kept_pinned >= 1 && rep.stale_tmp >= 1 && !stale.exists());
    assert!(store.read(&d1).is_ok() && store.read(&dp).is_ok());
    store.unpin("own", "p1").unwrap();
    assert!(!default_quotas().is_empty());

    let tree_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../spawn-node-proto/testdata/node-protocol-v1/tree");
    let manifest = Manifest::build(&tree_dir).unwrap();
    assert_eq!(
        manifest.digest().to_string(),
        "sha256:191e8f57890fd35474a61e33b8876130b98c63388e00d05e7b4a36f4eb4e4707"
    );
    assert!(Manifest::parse(b"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  z\nsha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  a\n").is_err());
    let bad_dir = s.join("symtree");
    fs::create_dir_all(&bad_dir).unwrap();
    symlink(s.join("escape"), bad_dir.join("link")).unwrap();
    assert!(Manifest::build(&bad_dir).is_err());

    let mut snaps = Vec::new();
    for i in 0..=KEEP_SNAPSHOTS {
        let d = s.join(&format!("snap-{i}"));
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
    let store = Store::open(s.join("cas")).unwrap();
    let c1 = b"chunk-one-bytes".to_vec();
    let c2 = b"chunk-two-bytes".to_vec();
    let mut full = c1.clone();
    full.extend_from_slice(&c2);
    let file_id = sha256_of(&full);
    let d1 = put_bytes(&store, NS_BLOB, &c1);
    let d2 = put_bytes(&store, NS_BLOB, &c2);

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

    let idx_path = store.chunk_index_path(&file_id);
    fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::File::create(&idx_path)
        .unwrap()
        .write_all(b"garbage")
        .unwrap();
    fs::set_permissions(&idx_path, fs::Permissions::from_mode(0o444)).unwrap();
    store.put_chunk_index(NS_BLOB, &good).unwrap();
    assert_eq!(store.read_chunk_index(&file_id).unwrap(), good);

    let c2_path = store.object_path(&d2);
    fs::set_permissions(&c2_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&c2_path, b"tampered-chunk!").unwrap();
    fs::set_permissions(&c2_path, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(store.verify_chunk_index(&file_id, &good).is_err());
    assert!(c2_path.exists());
    let mut out = Vec::new();
    assert!(store.stream_blob(&file_id, &mut out).is_err());
}
