//! FastCDC v1 content-defined chunking and `spawn-chunks-v1` index storage
//! (`D6 Phase 0` CAS format freeze).
//!
//! Logical identity is always the full-file SHA-256 digest; chunking only
//! lives on the physical layer under `chunk-index/sha256/<2 hex>/<file hex>` for
//! files larger than [`CHUNK_MAX`] (4 MiB).

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::OnceLock;

use sha2::{Digest as _, Sha256};

use crate::digest::Hasher;
use crate::store::remove_missing_ok;
use crate::{CasError, Digest, OnDamage, Store, sha256_of};

/// Chunking algorithm identifier for FastCDC v1 (`spawn-chunks-v1`).
pub const CHUNKER_FASTCDC_V1: u8 = 1;

/// Minimum chunk size in bytes (256 KiB).
pub const CHUNK_MIN: usize = 262_144;

/// Target average chunk size in bytes (1 MiB).
pub const CHUNK_AVG: usize = 1_048_576;

/// Maximum chunk size and single-object write cap in bytes (4 MiB).
pub const CHUNK_MAX: usize = 4_194_304;

/// Maximum total logical file bytes that full chunk-closure verification
/// will walk (256 MiB, PR#399 R3 F1a). A `ChunkIndex::file_size` above this
/// is rejected before any chunk object is opened or read.
pub const MAX_VERIFIED_CHUNKED_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Read cap for a stored `spawn-chunks-v1` index: the same 4 MiB
/// single-object cap the producer enforces on encoded indexes.
const MAX_CHUNK_INDEX_READ_BYTES: u64 = CHUNK_MAX as u64;

/// Magic header for `spawn-chunks-v1` index objects.
pub(crate) const CHUNKS_MAGIC: &[u8] = b"spawn-chunks-v1\n";

const MASK_S: u64 = 0xFFFF_FC00_0000_0000;
const MASK_L: u64 = 0xFFFF_C000_0000_0000;
const CHUNK_HEADER_LEN: usize = 16 + 32 + 8 + 1 + 4;
const CHUNK_ENTRY_LEN: usize = 32 + 4;

/// Deterministic 256-entry Gear lookup table (`sha256("spawn-fastcdc-v1" || byte)`
/// first 8 bytes, big-endian `u64`).
pub fn fastcdc_gear_table() -> &'static [u64; 256] {
    static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut gear = [0_u64; 256];
        for (byte, slot) in gear.iter_mut().enumerate() {
            let mut hasher = Sha256::new();
            hasher.update(b"spawn-fastcdc-v1");
            let b = u8::try_from(byte).expect("0..256 fits in u8");
            hasher.update([b]);
            let digest = hasher.finalize();
            let first8: [u8; 8] = digest[..8].try_into().expect("sha256 is 32 bytes");
            *slot = u64::from_be_bytes(first8);
        }
        gear
    })
}

/// Compute the next FastCDC chunk length inside `buf` (`1..=CHUNK_MAX`).
///
/// The caller must pass either the full remaining stream (if `<= CHUNK_MAX`)
/// or at least `CHUNK_MAX` bytes so cut-point evaluation matches full-buffer
/// chunking bit-for-bit.
pub fn next_chunk_len(buf: &[u8]) -> usize {
    if buf.len() <= CHUNK_MIN {
        return buf.len();
    }
    let gear = fastcdc_gear_table();
    let limit = buf.len().min(CHUNK_MAX);
    let mut fp: u64 = 0;
    let split = (CHUNK_AVG - 1).min(limit);
    for (offset, &byte) in buf[CHUNK_MIN..split].iter().enumerate() {
        fp = (fp << 1).wrapping_add(gear[usize::from(byte)]);
        if (fp & MASK_S) == 0 {
            return CHUNK_MIN + offset + 1;
        }
    }
    for (offset, &byte) in buf[split..limit].iter().enumerate() {
        fp = (fp << 1).wrapping_add(gear[usize::from(byte)]);
        if (fp & MASK_L) == 0 {
            return split + offset + 1;
        }
    }
    limit
}

/// One physical chunk inside a [`ChunkIndex`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkRef {
    /// Whole-chunk SHA-256 CAS object address.
    pub id: Digest,
    /// Byte length of this chunk (`1..=CHUNK_MAX`).
    pub len: u32,
}

/// Physical chunk index for a blob larger than [`CHUNK_MAX`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkIndex {
    /// Full-file SHA-256 identity.
    pub file_id: Digest,
    /// Total file size in bytes.
    pub file_size: u64,
    /// Chunker identifier ([`CHUNKER_FASTCDC_V1`]).
    pub chunker: u8,
    /// Ordered chunks concatenating to `file_id`.
    pub chunks: Vec<ChunkRef>,
}

/// Summary returned by [`Store::put_blob`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBlob {
    /// Full-file SHA-256 identity.
    pub digest: Digest,
    /// Byte length stored.
    pub size: u64,
    /// Whether the blob exceeded [`CHUNK_MAX`] and produced a `spawn-chunks-v1` index.
    pub chunked: bool,
    /// Number of physical chunks (`1` when unchunked).
    pub chunk_count: usize,
}

fn bad_format(reason: &'static str) -> CasError {
    CasError::BadFormat(reason)
}

impl ChunkIndex {
    /// Encode this chunk index into canonical `spawn-chunks-v1` bytes.
    pub fn encode(&self) -> Result<Vec<u8>, CasError> {
        if self.chunker != CHUNKER_FASTCDC_V1 {
            return Err(bad_format("unsupported chunker version"));
        }
        if self.chunks.is_empty() {
            return Err(bad_format("chunk index must contain at least one chunk"));
        }
        let count = u32::try_from(self.chunks.len()).map_err(|_| bad_format("too many chunks"))?;
        let mut sum: u64 = 0;
        for chunk in &self.chunks {
            let len =
                usize::try_from(chunk.len).map_err(|_| bad_format("chunk length overflow"))?;
            if len == 0 || len > CHUNK_MAX {
                return Err(bad_format("chunk length out of bounds"));
            }
            sum = sum
                .checked_add(u64::from(chunk.len))
                .ok_or_else(|| bad_format("chunk byte sum overflow"))?;
        }
        if sum != self.file_size {
            return Err(bad_format("chunk lengths do not sum to file_size"));
        }

        let total_bytes = CHUNK_HEADER_LEN
            .checked_add(self.chunks.len().saturating_mul(CHUNK_ENTRY_LEN))
            .ok_or_else(|| bad_format("chunk index size overflow"))?;
        let mut out = Vec::with_capacity(total_bytes);
        out.extend_from_slice(CHUNKS_MAGIC);
        out.extend_from_slice(&self.file_id.as_bytes());
        out.extend_from_slice(&self.file_size.to_be_bytes());
        out.push(self.chunker);
        out.extend_from_slice(&count.to_be_bytes());
        for chunk in &self.chunks {
            out.extend_from_slice(&chunk.id.as_bytes());
            out.extend_from_slice(&chunk.len.to_be_bytes());
        }
        Ok(out)
    }

    /// Decode and strictly validate `spawn-chunks-v1` bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, CasError> {
        if bytes.len() < CHUNK_HEADER_LEN || &bytes[..CHUNKS_MAGIC.len()] != CHUNKS_MAGIC {
            return Err(bad_format("missing spawn-chunks-v1 header"));
        }
        let mut pos = CHUNKS_MAGIC.len();
        let file_id_raw: [u8; 32] = bytes[pos..pos + 32]
            .try_into()
            .map_err(|_| bad_format("truncated file_id"))?;
        pos += 32;
        let file_size = u64::from_be_bytes(
            bytes[pos..pos + 8]
                .try_into()
                .map_err(|_| bad_format("truncated file_size"))?,
        );
        pos += 8;
        let chunker = bytes[pos];
        pos += 1;
        if chunker != CHUNKER_FASTCDC_V1 {
            return Err(bad_format("unsupported chunker version"));
        }
        let count = usize::try_from(u32::from_be_bytes(
            bytes[pos..pos + 4]
                .try_into()
                .map_err(|_| bad_format("truncated chunk count"))?,
        ))
        .map_err(|_| bad_format("chunk count overflow"))?;
        pos += 4;
        if count == 0 {
            return Err(bad_format("empty chunk index"));
        }
        let expected_len = count
            .checked_mul(CHUNK_ENTRY_LEN)
            .and_then(|n| CHUNK_HEADER_LEN.checked_add(n))
            .ok_or_else(|| bad_format("chunk index length overflow"))?;
        if bytes.len() != expected_len {
            return Err(bad_format("chunk index byte length mismatch"));
        }

        let mut chunks = Vec::with_capacity(count);
        let mut sum: u64 = 0;
        for _ in 0..count {
            let chunk_raw: [u8; 32] = bytes[pos..pos + 32]
                .try_into()
                .map_err(|_| bad_format("truncated chunk digest"))?;
            pos += 32;
            let len = u32::from_be_bytes(
                bytes[pos..pos + 4]
                    .try_into()
                    .map_err(|_| bad_format("truncated chunk length"))?,
            );
            pos += 4;
            let len_usize =
                usize::try_from(len).map_err(|_| bad_format("chunk length overflow"))?;
            if len_usize == 0 || len_usize > CHUNK_MAX {
                return Err(bad_format("chunk length out of bounds"));
            }
            sum = sum
                .checked_add(u64::from(len))
                .ok_or_else(|| bad_format("chunk sum overflow"))?;
            chunks.push(ChunkRef {
                id: Digest::from_raw_sha256(chunk_raw),
                len,
            });
        }
        if sum != file_size {
            return Err(bad_format("chunk lengths do not match file_size"));
        }
        Ok(Self {
            file_id: Digest::from_raw_sha256(file_id_raw),
            file_size,
            chunker,
            chunks,
        })
    }
}

fn read_up_to(reader: &mut impl Read, dst: &mut [u8]) -> io::Result<(usize, bool)> {
    let mut filled = 0;
    while filled < dst.len() {
        match reader.read(&mut dst[filled..]) {
            Ok(0) => return Ok((filled, true)),
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok((filled, false))
}

impl Store {
    /// Fast-path single-object put for an already-hashed in-memory payload of
    /// at most [`CHUNK_MAX`] bytes (zero 64 KiB scratch buffer and zero duplicate hash).
    pub fn put_small_hashed_bytes(
        &self,
        namespace: &str,
        hashed: &crate::digest::HashedBytes<'_>,
    ) -> Result<(Digest, u64), CasError> {
        self.put_small_hashed_bytes_with_barrier(namespace, hashed, crate::WriteBarrier::Immediate)
    }

    /// [`Self::put_small_hashed_bytes`] with caller-selected crash-durability barrier.
    pub fn put_small_hashed_bytes_with_barrier(
        &self,
        namespace: &str,
        hashed: &crate::digest::HashedBytes<'_>,
        barrier: crate::WriteBarrier,
    ) -> Result<(Digest, u64), CasError> {
        let bytes = hashed.bytes();
        let digest = hashed.digest();
        if bytes.len() > CHUNK_MAX {
            return Err(CasError::TooLarge {
                kind: "small hashed blob",
                size: bytes.len(),
                max: CHUNK_MAX,
            });
        }
        self.put_or_repair_hashed_bytes_with_barrier(namespace, bytes, digest, barrier)?;
        let size = u64::try_from(bytes.len()).map_err(|_| bad_format("blob size overflow"))?;
        Ok((digest.clone(), size))
    }

    /// Store any blob stream in `namespace` under D6 Phase 0 rules:
    /// `<= 4 MiB` stored whole under `objects/sha256/`;
    /// `> 4 MiB` split deterministically with FastCDC v1 into `<= 4 MiB` chunk
    /// blobs plus a `spawn-chunks-v1` index at `chunk-index/sha256/`.
    pub fn put_blob(
        &self,
        namespace: &str,
        reader: &mut impl Read,
    ) -> Result<StoredBlob, CasError> {
        let mut buf = vec![0_u8; 64 * 1024];
        let (mut available, mut eof) = read_up_to(reader, &mut buf)?;
        if eof {
            let slice = &buf[..available];
            let digest = sha256_of(slice);
            self.put_or_repair_hashed_bytes(namespace, slice, &digest)?;
            return Ok(StoredBlob {
                digest,
                size: u64::try_from(available).map_err(|_| bad_format("blob size overflow"))?,
                chunked: false,
                chunk_count: 1,
            });
        }
        buf.resize(CHUNK_MAX + 1, 0);
        let (read_more, hit_eof) = read_up_to(reader, &mut buf[available..])?;
        available += read_more;
        eof = hit_eof;
        if available <= CHUNK_MAX && eof {
            let slice = &buf[..available];
            let digest = sha256_of(slice);
            self.put_or_repair_hashed_bytes(namespace, slice, &digest)?;
            return Ok(StoredBlob {
                digest,
                size: u64::try_from(available).map_err(|_| bad_format("blob size overflow"))?,
                chunked: false,
                chunk_count: 1,
            });
        }

        let mut whole_hasher = Hasher::from_sha256();
        let mut total_size: u64 = 0;
        let mut chunks = Vec::new();
        while available > 0 {
            if !eof && available < CHUNK_MAX {
                let (read_more, hit_eof) = read_up_to(reader, &mut buf[available..])?;
                available += read_more;
                eof = hit_eof;
            }
            let view = if available > CHUNK_MAX {
                &buf[..CHUNK_MAX]
            } else {
                &buf[..available]
            };
            let cut = next_chunk_len(view);
            let chunk_bytes = &buf[..cut];
            let chunk_digest = sha256_of(chunk_bytes);
            self.put_or_repair_hashed_bytes(namespace, chunk_bytes, &chunk_digest)?;
            whole_hasher.update(chunk_bytes);
            total_size = total_size
                .checked_add(u64::try_from(cut).map_err(|_| bad_format("chunk len overflow"))?)
                .ok_or_else(|| bad_format("blob size overflow"))?;
            chunks.push(ChunkRef {
                id: chunk_digest,
                len: u32::try_from(cut).map_err(|_| bad_format("chunk len fits in u32"))?,
            });
            buf.copy_within(cut..available, 0);
            available -= cut;
            if !eof && available <= CHUNK_MAX {
                let (read_more, hit_eof) = read_up_to(reader, &mut buf[available..])?;
                available += read_more;
                eof = hit_eof;
            }
        }

        let file_id = whole_hasher.finish();
        let index = ChunkIndex {
            file_id: file_id.clone(),
            file_size: total_size,
            chunker: CHUNKER_FASTCDC_V1,
            chunks,
        };
        let chunk_count = index.chunks.len();
        // Install through the locked, fully-verifying path (PR#399 R3 F1c):
        // the chunks were just written and hashed by this producer, and the
        // candidate verification under the refs-journal lock makes the
        // rename install a single validated critical section.
        self.put_chunk_index(namespace, &index)?;
        Ok(StoredBlob {
            digest: file_id,
            size: total_size,
            chunked: true,
            chunk_count,
        })
    }

    fn write_chunk_index(
        &self,
        namespace: &str,
        file_id: &Digest,
        encoded: &[u8],
    ) -> Result<(), CasError> {
        let persistent = crate::gc::is_persistent_namespace(namespace);
        let _gc_guard = persistent.then(|| self.lock_gc_shared()).transpose()?;
        let (mut temp, staged) = self.temp_file("cidx")?;
        let now = self.now();
        let write_result = temp
            .write_all(encoded)
            .and_then(|()| temp.flush())
            .and_then(|()| temp.sync_all())
            .and_then(|()| {
                if persistent {
                    temp.set_times(fs::FileTimes::new().set_accessed(now).set_modified(now))?;
                }
                Ok(())
            })
            .and_then(|()| temp.set_permissions(fs::Permissions::from_mode(0o444)));
        drop(temp);
        if let Err(error) = write_result {
            remove_missing_ok(&staged)?;
            return Err(error.into());
        }
        self.chunk_index_dir(file_id)?;
        let target = self.chunk_index_path(file_id);
        // Atomic replace (rename(2)): a validated PUT must repair a corrupt or
        // stale index even when the existing target is mode 0444. The shard
        // directory is mode 0700 and owned by this process, so rename
        // replaces the read-only inode. There is deliberately NO hard-link
        // fallback (PR#399 R3 F1c): `hard_link` onto an existing target fails
        // `AlreadyExists` and the old broken index would survive while the
        // caller believed the install succeeded. A rename failure removes
        // the staged file and propagates.
        if let Err(rename_error) = fs::rename(&staged, &target) {
            remove_missing_ok(&staged)?;
            return Err(rename_error.into());
        }
        // Persist the new directory entry itself.
        if let Some(parent) = target.parent() {
            let dir = crate::store::open_nofollow(parent)?;
            dir.sync_all()?;
        }
        if persistent {
            self.refresh_file_mtime(&target)?;
        }
        Ok(())
    }

    /// Read and validate the [`ChunkIndex`] for a chunked blob `file_digest`.
    pub fn read_chunk_index(&self, file_digest: &Digest) -> Result<ChunkIndex, CasError> {
        let bytes = Self::read_plain_bytes_bounded(
            &self.chunk_index_path(file_digest),
            MAX_CHUNK_INDEX_READ_BYTES,
        )?;
        let index = ChunkIndex::decode(&bytes)?;
        if &index.file_id != file_digest {
            return Err(CasError::CorruptIndex {
                want: file_digest.clone(),
                reason: "index file_id mismatches requested digest",
            });
        }
        Ok(index)
    }

    /// Verify a caller-supplied [`ChunkIndex`] against the chunks currently
    /// stored in this CAS — without writing anything.
    ///
    /// Every chunk is read through the hash-verifying reader with damage
    /// kept (no removal), each chunk's byte length must equal the index
    /// entry, the SHA-256 of the concatenated chunk bytes must equal
    /// `digest`, and the accumulated total must equal `idx.file_size`.
    /// Returns the verified logical file size.
    pub fn verify_chunk_index(&self, digest: &Digest, idx: &ChunkIndex) -> Result<u64, CasError> {
        if &idx.file_id != digest {
            return Err(CasError::CorruptIndex {
                want: digest.clone(),
                reason: "index file_id mismatches requested digest",
            });
        }
        // PR#399 R3 F1a: bound the verified closure BEFORE opening any
        // chunk. A caller-supplied index claiming a >256 MiB logical file is
        // rejected outright; the checked sum also proves the declared
        // `file_size` is exactly the sum of entry lengths.
        if idx.file_size > MAX_VERIFIED_CHUNKED_FILE_BYTES {
            return Err(CasError::CorruptIndex {
                want: digest.clone(),
                reason: "chunked file exceeds the 256 MiB verified closure cap",
            });
        }
        let declared_sum = idx
            .chunks
            .iter()
            .try_fold(0_u64, |sum, chunk| sum.checked_add(u64::from(chunk.len)));
        let Some(declared_sum) = declared_sum else {
            return Err(CasError::CorruptIndex {
                want: digest.clone(),
                reason: "chunk length sum overflow",
            });
        };
        if declared_sum != idx.file_size {
            return Err(CasError::CorruptIndex {
                want: digest.clone(),
                reason: "chunk lengths do not sum to file_size",
            });
        }
        self.verify_index_chunks(digest, idx, OnDamage::Keep, None)
    }

    /// Read the stored [`ChunkIndex`] for `digest` and fully verify it:
    /// index decode/file-id, every chunk hash and length, the concatenated
    /// whole-file digest, and `file_size`. No disk writes; damaged chunks are
    /// kept rather than removed. Returns the verified logical file size.
    pub fn verify_stored_chunk_index(&self, digest: &Digest) -> Result<u64, CasError> {
        let index = self.read_chunk_index(digest)?;
        self.verify_chunk_index(digest, &index)
    }

    /// Walk `index.chunks` in order, verifying each chunk's content hash via
    /// [`Store::read_with`] and its declared length, folding the bytes into a
    /// whole-file SHA-256, and optionally copying the verified bytes to
    /// `writer`. Returns the total verified byte count.
    fn verify_index_chunks(
        &self,
        digest: &Digest,
        index: &ChunkIndex,
        on_damage: OnDamage,
        mut writer: Option<&mut dyn Write>,
    ) -> Result<u64, CasError> {
        let mut whole_hasher = Hasher::from_sha256();
        let mut written: u64 = 0;
        for chunk in &index.chunks {
            // PR#399 R5 P2: one bounded, hash-verified read replaces the
            // previous double-open (`open_object` + `metadata().len()` +
            // drop + `read_with`). The read is capped at the index-declared
            // chunk length, so a lying index or an oversized/corrupt chunk
            // cannot drive an unbounded allocation; `TooLarge` (on-disk
            // length above the declared entry) is reported as a corrupt
            // index rather than a store-size error. Objects are
            // content-addressed files replaced only by rename, and the
            // hash check below is the authoritative content verification.
            let bytes = match self.read_with_bounded(&chunk.id, on_damage, u64::from(chunk.len)) {
                Ok(bytes) => bytes,
                Err(CasError::TooLarge { .. }) => {
                    // The bounded reader's fstat/cap guard trips when the
                    // physical object is longer than the index entry, before
                    // any buffer allocation or hash read. Keep the exact R3
                    // reason substring pinned by
                    // `verify_chunk_index_rejects_oversized_on_disk_chunk_before_alloc`.
                    return Err(CasError::CorruptIndex {
                        want: digest.clone(),
                        reason: "chunk on-disk length mismatches index entry",
                    });
                }
                Err(error) => return Err(error),
            };
            if u64::try_from(bytes.len()).ok() != Some(u64::from(chunk.len)) {
                return Err(CasError::CorruptIndex {
                    want: digest.clone(),
                    reason: "chunk length mismatches index entry",
                });
            }
            whole_hasher.update(&bytes);
            if let Some(writer) = writer.as_mut() {
                writer.write_all(&bytes)?;
            }
            written = written
                .checked_add(u64::from(chunk.len))
                .ok_or_else(|| bad_format("index size overflow"))?;
        }
        let got_digest = whole_hasher.finish();
        if &got_digest != digest {
            return Err(CasError::Mismatch {
                want: digest.clone(),
                got: got_digest.to_string(),
            });
        }
        if written != index.file_size {
            return Err(CasError::CorruptIndex {
                want: digest.clone(),
                reason: "chunk total mismatches index file_size",
            });
        }
        Ok(written)
    }

    /// Verify and stream a blob (`<= 4 MiB` whole object, `> 4 MiB` chunked blob,
    /// or legacy pre-D6 oversized whole object) to `writer`, returning bytes written.
    pub fn stream_blob(&self, digest: &Digest, writer: &mut impl Write) -> Result<u64, CasError> {
        self.stream_blob_with(digest, writer, OnDamage::Remove)
    }

    /// [`stream_blob`](Self::stream_blob), with a damaged object or chunk
    /// removed or kept as `on_damage` says. A reader that must remove
    /// nothing (sealing) streams through here with [`OnDamage::Keep`],
    /// as [`read_blob_with`](Self::read_blob_with) reads whole.
    pub fn stream_blob_with(
        &self,
        digest: &Digest,
        writer: &mut impl Write,
        on_damage: OnDamage,
    ) -> Result<u64, CasError> {
        match self.read_with_bounded(
            digest,
            on_damage,
            u64::try_from(CHUNK_MAX).unwrap_or(u64::MAX),
        ) {
            Ok(bytes) => {
                writer.write_all(&bytes)?;
                u64::try_from(bytes.len()).map_err(|_| bad_format("size overflow"))
            }
            Err(CasError::TooLarge { .. }) => {
                let mut file = self.verify_and_open_with(digest, on_damage)?;
                let copied = io::copy(&mut file, writer)?;
                Ok(copied)
            }
            Err(error) if error.is_not_found() => {
                let index = self.read_chunk_index(digest)?;
                self.verify_index_chunks(digest, &index, on_damage, Some(writer))
            }
            Err(error) => Err(error),
        }
    }

    /// Verify and read an entire blob (chunked or unchunked) into memory.
    pub fn read_blob(&self, digest: &Digest) -> Result<Vec<u8>, CasError> {
        self.read_blob_with(digest, OnDamage::Remove)
    }

    /// [`read_blob`](Self::read_blob), with a damaged object or chunk removed
    /// or kept as `on_damage` says.
    pub fn read_blob_with(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
    ) -> Result<Vec<u8>, CasError> {
        let mut out = Vec::new();
        self.stream_blob_with(digest, &mut out, on_damage)?;
        Ok(out)
    }

    /// Persist a validated [`ChunkIndex`] into `chunk-index/` and record its
    /// logical `file_id` access in `namespace`.
    ///
    /// PR#399 R3 F1c: the refs-journal outer lock is held across the full
    /// candidate chunk verification and the atomic rename install, so a
    /// concurrent checkpoint/GC/journal critical section never observes a
    /// half-installed index. The candidate is verified here even when the
    /// caller already verified it (the gateway reserves budget first and
    /// verifies before calling; this is the install-time single truth).
    pub fn put_chunk_index(&self, namespace: &str, index: &ChunkIndex) -> Result<(), CasError> {
        if index.file_id.algo() != crate::Algo::Sha256
            || index
                .chunks
                .iter()
                .any(|c| c.id.algo() != crate::Algo::Sha256)
        {
            return Err(bad_format("chunk index requires sha256 digests"));
        }
        let encoded = index.encode()?;
        if encoded.len() > CHUNK_MAX {
            return Err(CasError::TooLarge {
                kind: "chunk index",
                size: encoded.len(),
                max: CHUNK_MAX,
            });
        }
        let _journal_lock = self.lock_refs_journal()?;
        self.verify_chunk_index(&index.file_id, index)?;
        self.write_chunk_index(namespace, &index.file_id, &encoded)
    }

    /// Read and validate the raw `spawn-chunks-v1` bytes for `file_digest`.
    pub fn read_chunk_index_bytes(&self, file_digest: &Digest) -> Result<Vec<u8>, CasError> {
        let bytes = Self::read_plain_bytes_bounded(
            &self.chunk_index_path(file_digest),
            MAX_CHUNK_INDEX_READ_BYTES,
        )?;
        let index = ChunkIndex::decode(&bytes)?;
        if &index.file_id != file_digest {
            return Err(CasError::CorruptIndex {
                want: file_digest.clone(),
                reason: "file_id mismatches requested digest",
            });
        }
        Ok(bytes)
    }
}

impl Hasher {
    pub(crate) fn from_sha256() -> Self {
        crate::Algo::Sha256.hasher()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_next_chunk_len(buf: &[u8]) -> usize {
        if buf.len() <= CHUNK_MIN {
            return buf.len();
        }
        let gear = fastcdc_gear_table();
        let limit = buf.len().min(CHUNK_MAX);
        let mut fp: u64 = 0;
        for (offset, &byte) in buf[CHUNK_MIN..limit].iter().enumerate() {
            fp = (fp << 1).wrapping_add(gear[usize::from(byte)]);
            let len = CHUNK_MIN + offset + 1;
            if len == CHUNK_MAX {
                return CHUNK_MAX;
            }
            if len < CHUNK_AVG && (fp & MASK_S) == 0 {
                return len;
            }
            if len >= CHUNK_AVG && (fp & MASK_L) == 0 {
                return len;
            }
        }
        limit
    }

    #[test]
    fn next_chunk_len_two_loop_matches_reference_across_boundaries() {
        let mut data = vec![0_u8; CHUNK_MAX + 4096];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        for byte in &mut data {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = u8::try_from(state & 0xFF).unwrap_or(0);
        }
        for len in [
            0,
            1,
            CHUNK_MIN - 1,
            CHUNK_MIN,
            CHUNK_MIN + 1,
            CHUNK_AVG - 2,
            CHUNK_AVG - 1,
            CHUNK_AVG,
            CHUNK_AVG + 1,
            CHUNK_MAX - 1,
            CHUNK_MAX,
            CHUNK_MAX + 123,
        ] {
            let slice = &data[..len];
            assert_eq!(
                next_chunk_len(slice),
                reference_next_chunk_len(slice),
                "len={len}"
            );
        }
        // Exhaustive check on a high-entropy slice and zero slice across split boundaries.
        let zeros = vec![0_u8; CHUNK_MAX + 64];
        assert_eq!(next_chunk_len(&zeros), reference_next_chunk_len(&zeros));
        assert_eq!(
            next_chunk_len(&zeros[..CHUNK_AVG - 1]),
            reference_next_chunk_len(&zeros[..CHUNK_AVG - 1])
        );
    }
}
