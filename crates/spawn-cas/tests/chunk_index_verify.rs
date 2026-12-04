//! P1 #1 (PR#399 R2): streaming `ChunkIndex` verification and self-healing
//! repair. `verify_chunk_index` must check every chunk hash/length and the
//! concatenated whole-file digest without writing; a corrupt read-only
//! on-disk index must be atomically replaceable by a validated
//! `put_chunk_index`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_cas::{
    CHUNKER_FASTCDC_V1, CasError, ChunkIndex, ChunkRef, MAX_VERIFIED_CHUNKED_FILE_BYTES, NS_BLOB,
    Store, sha256_of,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "spawn-cas-verify-idx-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("scratch");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Deterministic 4.5 MiB payload that FastCDC splits into multiple chunks.
fn big_payload() -> Vec<u8> {
    (0..4_718_592_u64)
        .map(|i| u8::try_from((i.wrapping_mul(31).wrapping_add(7)) % 251).expect("byte"))
        .collect()
}

#[derive(Clone, Copy)]
enum ChunkDamage {
    Flipped,
    Oversized,
    Sparse256Mib,
}

fn plant_damaged_chunk(path: &Path, original: &[u8], damage: ChunkDamage) {
    if path.exists() {
        fs::remove_file(path).expect("remove read-only chunk before planting damage");
    }
    let mut damaged = original.to_vec();
    match damage {
        ChunkDamage::Flipped => damaged[0] ^= 0xff,
        ChunkDamage::Oversized => damaged.push(0xa5),
        ChunkDamage::Sparse256Mib => {}
    }
    fs::write(path, damaged).expect("plant damaged chunk");
    if matches!(damage, ChunkDamage::Sparse256Mib) {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open sparse chunk for growth");
        file.set_len(256 * 1024 * 1024)
            .expect("extend sparse chunk to 256 MiB");
    }
}

#[test]
fn verify_chunk_index_accepts_valid_supplied_and_stored_index() {
    let dir = Scratch::new("valid");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let payload = big_payload();
    let stored = store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("put_blob");
    assert!(stored.chunked);

    let index = store.read_chunk_index(&stored.digest).expect("index");

    // Supplied-index verification performs no writes and returns the size.
    let size = store
        .verify_chunk_index(&stored.digest, &index)
        .expect("verify supplied");
    assert_eq!(size, u64::try_from(payload.len()).unwrap());

    // Stored-index verification delegates to the same path.
    let stored_size = store
        .verify_stored_chunk_index(&stored.digest)
        .expect("verify stored");
    assert_eq!(stored_size, stored.size);

    // The blob still reconstructs byte-for-byte.
    assert_eq!(store.read_blob(&stored.digest).expect("read"), payload);
}

#[test]
fn verify_chunk_index_rejects_file_id_mismatch() {
    let dir = Scratch::new("file-id");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let payload = big_payload();
    let stored = store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("put_blob");
    let index = store.read_chunk_index(&stored.digest).expect("index");

    let other = spawn_cas::sha256_of(b"not-the-file");
    let err = store
        .verify_chunk_index(&other, &index)
        .expect_err("file-id mismatch must fail");
    assert!(matches!(err, CasError::CorruptIndex { .. }), "got {err:?}");
}

#[test]
fn verify_chunk_index_rejects_chunk_length_mismatch() {
    let dir = Scratch::new("len");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let payload = big_payload();
    let stored = store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("put_blob");
    let mut index = store.read_chunk_index(&stored.digest).expect("index");
    assert!(!index.chunks.is_empty());
    // Lie about the first chunk's declared length while the stored bytes are
    // the real chunk.
    index.chunks[0].len += 1;

    let err = store
        .verify_chunk_index(&stored.digest, &index)
        .expect_err("length lie must fail");
    assert!(matches!(err, CasError::CorruptIndex { .. }), "got {err:?}");
}

#[test]
fn verify_stored_chunk_index_rejects_tampered_chunk_and_keeps_it() {
    let dir = Scratch::new("tamper-chunk");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let payload = big_payload();
    let stored = store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("put_blob");
    let index = store.read_chunk_index(&stored.digest).expect("index");
    let first_chunk = &index.chunks[0].id;
    let chunk_path = store.object_path(first_chunk);

    // Corrupt the chunk bytes in place (object is mode 0444; owner can
    // chmod +w, rewrite, and restore the read-only mode).
    let mut perms = fs::metadata(&chunk_path).expect("meta").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&chunk_path, perms).expect("chmod");
    fs::write(&chunk_path, b"corrupt-chunk-bytes").expect("overwrite chunk");
    let mut perms = fs::metadata(&chunk_path).expect("meta").permissions();
    perms.set_mode(0o444);
    fs::set_permissions(&chunk_path, perms).expect("restore 0444");

    // Keep semantics: verification fails with a hash mismatch and the damaged
    // chunk is NOT removed.
    let err = store
        .verify_stored_chunk_index(&stored.digest)
        .expect_err("tampered chunk must fail verification");
    assert!(
        matches!(
            err,
            CasError::Mismatch { .. } | CasError::CorruptIndex { .. }
        ),
        "got {err:?}"
    );
    assert!(chunk_path.is_file(), "OnDamage::Keep must retain the chunk");
}

#[test]
fn corrupt_readonly_index_is_repaired_by_valid_put_chunk_index() {
    let dir = Scratch::new("repair");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let payload = big_payload();
    let stored = store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("put_blob");
    let good_index = store.read_chunk_index(&stored.digest).expect("index");
    let index_path = store.chunk_index_path(&stored.digest);

    // Replace the stored index with garbage and restore mode 0444, exactly
    // like a crashed/torn or externally corrupted index.
    let mut perms = fs::metadata(&index_path).expect("meta").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&index_path, perms).expect("chmod index");
    fs::write(&index_path, b"not a spawn-chunks-v1 index").expect("corrupt index");
    let mut perms = fs::metadata(&index_path).expect("meta").permissions();
    perms.set_mode(0o444);
    fs::set_permissions(&index_path, perms).expect("restore 0444");

    let err = store
        .verify_stored_chunk_index(&stored.digest)
        .expect_err("corrupt index must not verify");
    assert!(
        matches!(
            err,
            CasError::CorruptIndex { .. } | CasError::BadFormat(_) | CasError::Io(_)
        ),
        "got {err:?}"
    );

    // A validated PUT must atomically overwrite the read-only corrupt index.
    store
        .put_chunk_index(NS_BLOB, &good_index)
        .expect("repair put_chunk_index");

    let repaired = store
        .verify_stored_chunk_index(&stored.digest)
        .expect("repaired index verifies");
    assert_eq!(repaired, u64::try_from(payload.len()).unwrap());
    assert_eq!(
        store.read_blob(&stored.digest).expect("reconstruct"),
        payload
    );

    // The repaired index is again a strict decode of the canonical encoding.
    let raw = store
        .read_chunk_index_bytes(&stored.digest)
        .expect("raw repaired index");
    assert_eq!(ChunkIndex::decode(&raw).expect("decode"), good_index);
}

#[test]
fn verify_chunk_index_fails_when_a_chunk_is_missing() {
    let dir = Scratch::new("missing-chunk");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let payload = big_payload();
    let stored = store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("put_blob");
    let index = store.read_chunk_index(&stored.digest).expect("index");
    let chunk_path = store.object_path(&index.chunks[0].id);
    fs::remove_file(&chunk_path).expect("remove chunk");

    let err = store
        .verify_chunk_index(&stored.digest, &index)
        .expect_err("missing chunk must fail");
    assert!(
        matches!(err, CasError::Io(_) | CasError::CorruptIndex { .. }),
        "got {err:?}"
    );
}

// --- PR#399 R3 F1a/F1c: bounded reads, the 256 MiB logical cap, the
// sum-before-I/O ordering, and install-time candidate verification. ---

#[test]
fn verify_chunk_index_rejects_logical_size_over_256_mib_cap() {
    let dir = Scratch::new("r3-cap");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let file_id = sha256_of(b"r3-over-cap-file");

    // One byte over the mandated 256 MiB verified-closure cap: rejected at
    // the cap guard with an empty chunk list (no chunk I/O is possible).
    let over_cap = ChunkIndex {
        file_id: file_id.clone(),
        file_size: MAX_VERIFIED_CHUNKED_FILE_BYTES + 1,
        chunker: CHUNKER_FASTCDC_V1,
        chunks: vec![],
    };
    let err = store
        .verify_chunk_index(&file_id, &over_cap)
        .expect_err("over-cap logical file must fail");
    match err {
        CasError::CorruptIndex { reason, .. } => {
            assert!(reason.contains("256 MiB"), "unexpected reason: {reason}");
        }
        other => panic!("expected CorruptIndex, got {other:?}"),
    }

    // Boundary: exactly 256 MiB is NOT rejected by the cap (`>` only); the
    // checked sum then fails because the empty chunk list sums to zero.
    let at_cap = ChunkIndex {
        file_id: file_id.clone(),
        file_size: MAX_VERIFIED_CHUNKED_FILE_BYTES,
        chunker: CHUNKER_FASTCDC_V1,
        chunks: vec![],
    };
    let err = store
        .verify_chunk_index(&file_id, &at_cap)
        .expect_err("sum mismatch at the cap boundary must fail");
    match err {
        CasError::CorruptIndex { reason, .. } => {
            assert!(reason.contains("do not sum"), "unexpected reason: {reason}");
        }
        other => panic!("expected CorruptIndex sum error, got {other:?}"),
    }
}

#[test]
fn verify_chunk_index_sum_check_precedes_chunk_reads() {
    let dir = Scratch::new("r3-sum-order");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let file_id = sha256_of(b"r3-sum-file");
    let ghost_chunk = sha256_of(b"r3-ghost-chunk");

    // file_size (100) disagrees with the single entry's len (99). The named
    // chunk object does not exist on disk; reaching chunk I/O would yield an
    // Io error instead of the deterministic sum CorruptIndex.
    let idx = ChunkIndex {
        file_id: file_id.clone(),
        file_size: 100,
        chunker: CHUNKER_FASTCDC_V1,
        chunks: vec![ChunkRef {
            id: ghost_chunk.clone(),
            len: 99,
        }],
    };
    let err = store
        .verify_chunk_index(&file_id, &idx)
        .expect_err("sum lie must fail before chunk I/O");
    assert!(matches!(err, CasError::CorruptIndex { .. }), "got {err:?}");
    assert!(
        !store.object_path(&ghost_chunk).exists(),
        "the ghost chunk must never be opened when the sum check fails"
    );
}

#[test]
fn verify_chunk_index_rejects_oversized_on_disk_chunk_before_alloc() {
    let dir = Scratch::new("r3-big-chunk");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let file_id = sha256_of(b"r3-big-chunk-file");
    let chunk_id = sha256_of(b"r3-oversized-chunk");
    let chunk_path = store.object_path(&chunk_id);
    fs::create_dir_all(chunk_path.parent().expect("shard parent")).expect("shard dir");

    // The index declares a 100-byte chunk but the physical object is 5 MiB.
    // The fstat length guard must reject this before any buffer allocation or
    // hash read of the oversized file.
    fs::write(&chunk_path, vec![0xAB_u8; 5 * 1024 * 1024]).expect("write oversized chunk");
    let idx = ChunkIndex {
        file_id: file_id.clone(),
        file_size: 100,
        chunker: CHUNKER_FASTCDC_V1,
        chunks: vec![ChunkRef {
            id: chunk_id,
            len: 100,
        }],
    };
    let err = store
        .verify_chunk_index(&file_id, &idx)
        .expect_err("on-disk length lie must fail");
    match err {
        CasError::CorruptIndex { reason, .. } => {
            assert!(
                reason.contains("on-disk length"),
                "unexpected reason: {reason}"
            );
        }
        other => panic!("expected CorruptIndex length error, got {other:?}"),
    }
}

#[test]
fn read_chunk_index_bytes_rejects_oversized_index_via_bounded_read() {
    let dir = Scratch::new("r3-big-index");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let file_id = sha256_of(b"r3-oversized-index-file");
    let index_path = store.chunk_index_path(&file_id);
    fs::create_dir_all(index_path.parent().expect("index shard parent")).expect("index shard dir");

    // 5 MiB of raw bytes exceeds the 4 MiB MAX_CHUNK_INDEX_READ_BYTES cap;
    // the bounded reader rejects on fstat length before decoding/allocating.
    fs::write(&index_path, vec![0_u8; 5 * 1024 * 1024 + 1]).expect("write oversized index");

    let err = store
        .read_chunk_index_bytes(&file_id)
        .expect_err("oversized raw index must be rejected");
    assert!(matches!(err, CasError::TooLarge { .. }), "got {err:?}");

    let err = store
        .read_chunk_index(&file_id)
        .expect_err("typed index read uses the same bounded cap");
    assert!(matches!(err, CasError::TooLarge { .. }), "got {err:?}");
}

#[test]
fn put_chunk_index_rejects_unverifiable_candidate_and_keeps_good_index() {
    let dir = Scratch::new("r3-put-bad-candidate");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let payload = big_payload();
    let stored = store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("put_blob");
    let good_index = store.read_chunk_index(&stored.digest).expect("good index");

    // A candidate that lies about the total file size (while every chunk
    // stays encodable) passes encoding but fails install-time verification
    // (the checked sum under the refs.journal lock) and must NOT replace the
    // installed good index.
    let mut bad_candidate = good_index.clone();
    bad_candidate.file_size += 1;
    let err = store
        .put_chunk_index(NS_BLOB, &bad_candidate)
        .expect_err("unverifiable candidate must be rejected");
    assert!(
        matches!(err, CasError::CorruptIndex { .. } | CasError::BadFormat(_)),
        "got {err:?}"
    );

    let verified = store
        .verify_stored_chunk_index(&stored.digest)
        .expect("the previously installed good index still verifies");
    assert_eq!(verified, stored.size);
    assert_eq!(
        store.read_blob(&stored.digest).expect("reconstruct"),
        payload
    );
    let raw = store
        .read_chunk_index_bytes(&stored.digest)
        .expect("raw good index");
    assert_eq!(ChunkIndex::decode(&raw).expect("decode"), good_index);
}

#[test]
fn put_blob_repairs_missing_index_and_damaged_later_chunk_on_first_retry() {
    let payload = big_payload();
    for damage in [
        ChunkDamage::Flipped,
        ChunkDamage::Oversized,
        ChunkDamage::Sparse256Mib,
    ] {
        let label = match damage {
            ChunkDamage::Flipped => "flipped",
            ChunkDamage::Oversized => "oversized",
            ChunkDamage::Sparse256Mib => "sparse-256m",
        };
        let dir = Scratch::new(&format!("r8-missing-index-{label}"));
        let store = Store::open(dir.0.join("cas")).expect("open");
        let stored = store
            .put_blob(NS_BLOB, &mut payload.as_slice())
            .expect("initial put_blob");
        let index = store.read_chunk_index(&stored.digest).expect("index");
        assert!(index.chunks.len() >= 2, "payload must span chunks");
        let later = index.chunks.len() - 1;
        let chunk = &index.chunks[later];
        let chunk_path = store.object_path(&chunk.id);
        let original = fs::read(&chunk_path).expect("original later chunk");

        plant_damaged_chunk(&chunk_path, &original, damage);
        fs::remove_file(store.chunk_index_path(&stored.digest))
            .expect("remove the chunk index before reimport");

        let repaired = store
            .put_blob(NS_BLOB, &mut payload.as_slice())
            .unwrap_or_else(|error| panic!("{label}: first reimport must repair: {error}"));
        assert_eq!(repaired.digest, stored.digest, "{label}: same blob");
        assert_eq!(
            store.read_blob(&stored.digest).expect("repaired blob"),
            payload,
            "{label}: bytes must reconstruct exactly"
        );
        assert_eq!(
            fs::metadata(&chunk_path)
                .expect("repaired chunk metadata")
                .len(),
            u64::from(chunk.len),
            "{label}: repair must replace the damaged inode with the exact chunk"
        );
    }
}

#[test]
fn put_blob_repairs_missing_first_and_corrupt_later_chunk_with_intact_index() {
    let dir = Scratch::new("r8-missing-first-corrupt-later");
    let store = Store::open(dir.0.join("cas")).expect("open");
    let payload = big_payload();
    let stored = store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("initial put_blob");
    let index = store.read_chunk_index(&stored.digest).expect("index");
    assert!(index.chunks.len() >= 2, "payload must span chunks");

    let first_path = store.object_path(&index.chunks[0].id);
    fs::remove_file(first_path).expect("remove first chunk");
    let later = (1..index.chunks.len())
        .rfind(|&position| index.chunks[position].id != index.chunks[0].id)
        .expect("a distinct later chunk");
    let later_chunk = &index.chunks[later];
    let later_path = store.object_path(&later_chunk.id);
    let original = fs::read(&later_path).expect("original later chunk");
    plant_damaged_chunk(&later_path, &original, ChunkDamage::Flipped);
    store
        .read_chunk_index(&stored.digest)
        .expect("the index itself remains intact");

    store
        .put_blob(NS_BLOB, &mut payload.as_slice())
        .expect("first reimport must repair both missing and corrupt chunks");
    assert_eq!(
        store.read_blob(&stored.digest).expect("repaired blob"),
        payload
    );
    assert_eq!(
        fs::metadata(later_path)
            .expect("repaired later chunk")
            .len(),
        u64::from(later_chunk.len)
    );
}
