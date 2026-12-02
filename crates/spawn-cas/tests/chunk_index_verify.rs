//! P1 #1 (PR#399 R2): streaming `ChunkIndex` verification and self-healing
//! repair. `verify_chunk_index` must check every chunk hash/length and the
//! concatenated whole-file digest without writing; a corrupt read-only
//! on-disk index must be atomically replaceable by a validated
//! `put_chunk_index`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_cas::{CasError, ChunkIndex, NS_BLOB, Store};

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
