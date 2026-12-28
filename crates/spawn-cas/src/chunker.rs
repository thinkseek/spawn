//! FastCDC v1 content-defined chunking and `spawn-chunks-v1` index storage.

use std::fs;
use std::io::{self, Read, Write};
use std::sync::OnceLock;

use sha2::{Digest as _, Sha256};

use crate::digest::Hasher;
use crate::merkle::read_fixed;
use crate::store::{remove_missing_ok, sync_parent_dir};
use crate::{CasError, Digest, OnDamage, Store, sha256_of};

/// Chunking algorithm identifier for FastCDC v1 (`spawn-chunks-v1`).
pub const CHUNKER_FASTCDC_V1: u8 = 1;
/// Minimum chunk size in bytes (256 KiB).
pub const CHUNK_MIN: usize = 262_144;
/// Target average chunk size in bytes (1 MiB).
pub const CHUNK_AVG: usize = 1_048_576;
/// Maximum chunk size and single-object write cap in bytes (4 MiB).
pub const CHUNK_MAX: usize = 4_194_304;
/// Maximum total logical file bytes that full chunk-closure verification walks (256 MiB).
pub const MAX_VERIFIED_CHUNKED_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum chunks a verified chunk index may list (256 MiB / 256 KiB minimum chunk).
pub const MAX_VERIFIED_CHUNKED_FILE_CHUNKS: usize = 1024;

pub(crate) const CHUNKS_MAGIC: &[u8] = b"spawn-chunks-v1\n";
const MASK_S: u64 = 0xFFFF_FC00_0000_0000;
const MASK_L: u64 = 0xFFFF_C000_0000_0000;
const CHUNK_HEADER_LEN: usize = 16 + 32 + 8 + 1 + 4;
const CHUNK_ENTRY_LEN: usize = 32 + 4;

/// Deterministic 256-entry Gear lookup table (`sha256("spawn-fastcdc-v1" || byte)`).
pub fn fastcdc_gear_table() -> &'static [u64; 256] {
    static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|byte| {
            let mut hasher = Sha256::new();
            hasher.update(b"spawn-fastcdc-v1");
            hasher.update([u8::try_from(byte).expect("0..256 fits in u8")]);
            u64::from_be_bytes(
                hasher.finalize()[..8]
                    .try_into()
                    .expect("sha256 is 32 bytes"),
            )
        })
    })
}

/// Compute the next FastCDC chunk length inside `buf` (`1..=CHUNK_MAX`).
pub fn next_chunk_len(buf: &[u8]) -> usize {
    if buf.len() <= CHUNK_MIN {
        return buf.len();
    }
    let (gear, limit, mut fp) = (fastcdc_gear_table(), buf.len().min(CHUNK_MAX), 0_u64);
    let split = (CHUNK_AVG - 1).min(limit);
    for (start, end, mask) in [(CHUNK_MIN, split, MASK_S), (split, limit, MASK_L)] {
        for (offset, &byte) in buf[start..end].iter().enumerate() {
            fp = (fp << 1).wrapping_add(gear[usize::from(byte)]);
            if (fp & mask) == 0 {
                return start + offset + 1;
            }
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

fn check_chunk_sum(chunks: &[ChunkRef], file_size: u64) -> Result<(), CasError> {
    let mut sum = 0_u64;
    for chunk in chunks {
        let len =
            usize::try_from(chunk.len).map_err(|_| CasError::BadFormat("chunk length overflow"))?;
        if len == 0 || len > CHUNK_MAX {
            return Err(CasError::BadFormat("chunk length out of bounds"));
        }
        sum = sum
            .checked_add(u64::from(chunk.len))
            .ok_or(CasError::BadFormat("chunk byte sum overflow"))?;
    }
    (sum == file_size)
        .then_some(())
        .ok_or(CasError::BadFormat("chunk lengths do not sum to file_size"))
}

impl ChunkIndex {
    /// Encode this chunk index into canonical `spawn-chunks-v1` bytes.
    pub fn encode(&self) -> Result<Vec<u8>, CasError> {
        if self.chunker != CHUNKER_FASTCDC_V1 {
            return Err(CasError::BadFormat("unsupported chunker version"));
        }
        if self.chunks.is_empty() {
            return Err(CasError::BadFormat(
                "chunk index must contain at least one chunk",
            ));
        }
        let count =
            u32::try_from(self.chunks.len()).map_err(|_| CasError::BadFormat("too many chunks"))?;
        check_chunk_sum(&self.chunks, self.file_size)?;
        let total = CHUNK_HEADER_LEN
            .checked_add(self.chunks.len().saturating_mul(CHUNK_ENTRY_LEN))
            .ok_or(CasError::BadFormat("chunk index size overflow"))?;
        let mut out = Vec::with_capacity(total);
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
        if bytes.len() < CHUNK_HEADER_LEN || !bytes.starts_with(CHUNKS_MAGIC) {
            return Err(CasError::BadFormat("missing spawn-chunks-v1 header"));
        }
        let mut pos = CHUNKS_MAGIC.len();
        let file_id_raw = read_fixed::<32>(bytes, &mut pos, "truncated file_id")?;
        let file_size =
            u64::from_be_bytes(read_fixed::<8>(bytes, &mut pos, "truncated file_size")?);
        let chunker = read_fixed::<1>(bytes, &mut pos, "truncated chunker")?[0];
        if chunker != CHUNKER_FASTCDC_V1 {
            return Err(CasError::BadFormat("unsupported chunker version"));
        }
        let count = usize::try_from(u32::from_be_bytes(read_fixed::<4>(
            bytes,
            &mut pos,
            "truncated chunk count",
        )?))
        .map_err(|_| CasError::BadFormat("chunk count overflow"))?;
        if count == 0 {
            return Err(CasError::BadFormat("empty chunk index"));
        }
        let expected_len = count
            .checked_mul(CHUNK_ENTRY_LEN)
            .and_then(|n| CHUNK_HEADER_LEN.checked_add(n))
            .ok_or(CasError::BadFormat("chunk index length overflow"))?;
        if bytes.len() != expected_len {
            return Err(CasError::BadFormat("chunk index byte length mismatch"));
        }
        let mut chunks = Vec::with_capacity(count);
        for _ in 0..count {
            let chunk_raw = read_fixed::<32>(bytes, &mut pos, "truncated chunk digest")?;
            let len =
                u32::from_be_bytes(read_fixed::<4>(bytes, &mut pos, "truncated chunk length")?);
            chunks.push(ChunkRef {
                id: Digest::from_raw_sha256(chunk_raw),
                len,
            });
        }
        check_chunk_sum(&chunks, file_size)?;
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
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok((filled, false))
}

impl Store {
    /// Fast-path single-object put for an already-hashed payload (`<= CHUNK_MAX`).
    pub fn put_small_hashed_bytes(
        &self,
        namespace: &str,
        hashed: &crate::digest::HashedBytes<'_>,
    ) -> Result<(Digest, u64), CasError> {
        self.put_small_hashed_bytes_with_barrier(namespace, hashed, crate::WriteBarrier::Immediate)
    }

    /// [`Self::put_small_hashed_bytes`] with caller-selected durability barrier.
    pub fn put_small_hashed_bytes_with_barrier(
        &self,
        namespace: &str,
        hashed: &crate::digest::HashedBytes<'_>,
        barrier: crate::WriteBarrier,
    ) -> Result<(Digest, u64), CasError> {
        let (bytes, digest) = (hashed.bytes(), hashed.digest());
        if bytes.len() > CHUNK_MAX {
            return Err(CasError::TooLarge {
                kind: "small hashed blob",
                size: bytes.len(),
                max: CHUNK_MAX,
            });
        }
        self.put_or_repair_hashed_bytes_with_barrier(namespace, bytes, digest, barrier)?;
        Ok((
            digest.clone(),
            u64::try_from(bytes.len()).map_err(|_| CasError::BadFormat("blob size overflow"))?,
        ))
    }

    /// Store any blob stream (`<= 4 MiB` whole object; `> 4 MiB` FastCDC v1 chunked + index).
    pub fn put_blob(
        &self,
        namespace: &str,
        reader: &mut impl Read,
    ) -> Result<StoredBlob, CasError> {
        self.put_blob_capped(namespace, reader, MAX_VERIFIED_CHUNKED_FILE_BYTES)
    }

    fn put_blob_capped(
        &self,
        namespace: &str,
        reader: &mut impl Read,
        max_bytes: u64,
    ) -> Result<StoredBlob, CasError> {
        let mut buf = vec![0_u8; 64 * 1024];
        let (mut available, mut eof) = read_up_to(reader, &mut buf)?;
        if !eof {
            buf.resize(CHUNK_MAX + 1, 0);
            let (more, hit_eof) = read_up_to(reader, &mut buf[available..])?;
            available += more;
            eof = hit_eof;
        }
        if available <= CHUNK_MAX && eof {
            let slice = &buf[..available];
            let digest = sha256_of(slice);
            self.put_or_repair_hashed_bytes(namespace, slice, &digest)?;
            return Ok(StoredBlob {
                digest,
                size: u64::try_from(available)
                    .map_err(|_| CasError::BadFormat("blob size overflow"))?,
                chunked: false,
                chunk_count: 1,
            });
        }

        let (mut whole_hasher, mut total_size, mut chunks) =
            (Hasher::from_sha256(), 0_u64, Vec::new());
        while available > 0 {
            if !eof && available < CHUNK_MAX {
                let (more, hit_eof) = read_up_to(reader, &mut buf[available..])?;
                available += more;
                eof = hit_eof;
            }
            let cut = next_chunk_len(&buf[..available.min(CHUNK_MAX)]);
            let cut_u64 =
                u64::try_from(cut).map_err(|_| CasError::BadFormat("chunk len overflow"))?;
            let next_size = total_size
                .checked_add(cut_u64)
                .ok_or(CasError::BadFormat("blob size overflow"))?;
            if next_size > max_bytes {
                return Err(CasError::TooLarge {
                    kind: "chunked blob",
                    size: usize::try_from(next_size).unwrap_or(usize::MAX),
                    max: usize::try_from(max_bytes).unwrap_or(usize::MAX),
                });
            }
            let chunk_bytes = &buf[..cut];
            let chunk_digest = sha256_of(chunk_bytes);
            self.put_or_repair_hashed_bytes(namespace, chunk_bytes, &chunk_digest)?;
            whole_hasher.update(chunk_bytes);
            total_size = next_size;
            chunks.push(ChunkRef {
                id: chunk_digest,
                len: u32::try_from(cut)
                    .map_err(|_| CasError::BadFormat("chunk len fits in u32"))?,
            });
            buf.copy_within(cut..available, 0);
            available -= cut;
            if !eof && available <= CHUNK_MAX {
                let (more, hit_eof) = read_up_to(reader, &mut buf[available..])?;
                available += more;
                eof = hit_eof;
            }
        }

        let file_id = whole_hasher.finish();
        let chunk_count = chunks.len();
        let index = ChunkIndex {
            file_id: file_id.clone(),
            file_size: total_size,
            chunker: CHUNKER_FASTCDC_V1,
            chunks,
        };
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
        let staged = self.stage_temp_file("cidx", encoded, 0o444, true, persistent)?;
        self.chunk_index_dir(file_id)?;
        let target = self.chunk_index_path(file_id);
        if let Err(e) = fs::rename(&staged, &target) {
            remove_missing_ok(&staged)?;
            return Err(e.into());
        }
        sync_parent_dir(&target)?;
        if persistent {
            self.refresh_file_mtime(&target)?;
        }
        Ok(())
    }

    fn read_checked_index_raw(
        &self,
        file_digest: &Digest,
    ) -> Result<(Vec<u8>, ChunkIndex), CasError> {
        let bytes =
            Self::read_plain_bytes_bounded(&self.chunk_index_path(file_digest), CHUNK_MAX as u64)?;
        let index = ChunkIndex::decode(&bytes)?;
        if &index.file_id != file_digest {
            return Err(CasError::CorruptIndex {
                want: file_digest.clone(),
                reason: "index file_id mismatches requested digest",
            });
        }
        Ok((bytes, index))
    }

    /// Read and validate the [`ChunkIndex`] for `file_digest`.
    pub fn read_chunk_index(&self, file_digest: &Digest) -> Result<ChunkIndex, CasError> {
        self.read_checked_index_raw(file_digest).map(|(_, idx)| idx)
    }

    /// Verify a caller-supplied [`ChunkIndex`] against stored chunks without writing.
    pub fn verify_chunk_index(&self, digest: &Digest, idx: &ChunkIndex) -> Result<u64, CasError> {
        let corrupt = |reason| CasError::CorruptIndex {
            want: digest.clone(),
            reason,
        };
        if &idx.file_id != digest {
            return Err(corrupt("index file_id mismatches requested digest"));
        }
        if idx.file_size > MAX_VERIFIED_CHUNKED_FILE_BYTES {
            return Err(corrupt(
                "chunked file exceeds the 256 MiB verified closure cap",
            ));
        }
        if idx.chunks.len() > MAX_VERIFIED_CHUNKED_FILE_CHUNKS {
            return Err(corrupt("chunk index exceeds the chunk count cap"));
        }
        let sum = idx
            .chunks
            .iter()
            .try_fold(0_u64, |acc, c| acc.checked_add(u64::from(c.len)))
            .ok_or_else(|| corrupt("chunk length sum overflow"))?;
        if sum != idx.file_size {
            return Err(corrupt("chunk lengths do not sum to file_size"));
        }
        self.verify_index_chunks(digest, idx, OnDamage::Keep, None)
    }

    /// Read and fully verify the stored [`ChunkIndex`] and all referenced chunks.
    pub fn verify_stored_chunk_index(&self, digest: &Digest) -> Result<u64, CasError> {
        self.verify_chunk_index(digest, &self.read_chunk_index(digest)?)
    }

    fn verify_index_chunks(
        &self,
        digest: &Digest,
        index: &ChunkIndex,
        on_damage: OnDamage,
        mut writer: Option<&mut dyn Write>,
    ) -> Result<u64, CasError> {
        let corrupt = |reason| CasError::CorruptIndex {
            want: digest.clone(),
            reason,
        };
        if index.file_size > MAX_VERIFIED_CHUNKED_FILE_BYTES {
            return Err(corrupt(
                "chunked file exceeds the 256 MiB verified closure cap",
            ));
        }
        if index.chunks.len() > MAX_VERIFIED_CHUNKED_FILE_CHUNKS {
            return Err(corrupt("chunk index exceeds the chunk count cap"));
        }
        let (mut whole_hasher, mut written) = (Hasher::from_sha256(), 0_u64);
        for chunk in &index.chunks {
            let bytes = match self.read_with_bounded(&chunk.id, on_damage, u64::from(chunk.len)) {
                Ok(b) => b,
                Err(CasError::TooLarge { .. }) => {
                    return Err(corrupt("chunk on-disk length mismatches index entry"));
                }
                Err(e) => return Err(e),
            };
            if u64::try_from(bytes.len()).ok() != Some(u64::from(chunk.len)) {
                return Err(corrupt("chunk length mismatches index entry"));
            }
            whole_hasher.update(&bytes);
            if let Some(w) = writer.as_mut() {
                w.write_all(&bytes)?;
            }
            written = written
                .checked_add(u64::from(chunk.len))
                .ok_or(CasError::BadFormat("index size overflow"))?;
        }
        let got_digest = whole_hasher.finish();
        if &got_digest != digest {
            return Err(CasError::Mismatch {
                want: digest.clone(),
                got: got_digest.to_string(),
            });
        }
        if written != index.file_size {
            return Err(corrupt("chunk total mismatches index file_size"));
        }
        Ok(written)
    }

    /// Verify and stream a blob (whole or chunked) to `writer`, returning bytes written.
    pub fn stream_blob(&self, digest: &Digest, writer: &mut impl Write) -> Result<u64, CasError> {
        self.stream_blob_with(digest, writer, OnDamage::Remove)
    }

    /// [`stream_blob`](Self::stream_blob) with caller-selected damage handling.
    pub fn stream_blob_with(
        &self,
        digest: &Digest,
        writer: &mut impl Write,
        on_damage: OnDamage,
    ) -> Result<u64, CasError> {
        match self.read_with_bounded(digest, on_damage, CHUNK_MAX as u64) {
            Ok(bytes) => {
                writer.write_all(&bytes)?;
                u64::try_from(bytes.len()).map_err(|_| CasError::BadFormat("size overflow"))
            }
            Err(CasError::TooLarge { .. }) => {
                let mut file = self.verify_and_open_with(digest, on_damage)?;
                Ok(io::copy(&mut file, writer)?)
            }
            Err(e) if e.is_not_found() => {
                let index = self.read_chunk_index(digest)?;
                self.verify_index_chunks(digest, &index, on_damage, Some(writer))
            }
            Err(e) => Err(e),
        }
    }

    /// Verify and read an entire blob (chunked or unchunked) into memory.
    pub fn read_blob(&self, digest: &Digest) -> Result<Vec<u8>, CasError> {
        self.read_blob_with(digest, OnDamage::Remove)
    }

    /// [`read_blob`](Self::read_blob) with caller-selected damage handling.
    pub fn read_blob_with(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
    ) -> Result<Vec<u8>, CasError> {
        let mut out = Vec::new();
        self.stream_blob_with(digest, &mut out, on_damage)?;
        Ok(out)
    }

    /// Verify and atomically persist a [`ChunkIndex`] under the refs-journal lock.
    pub fn put_chunk_index(&self, namespace: &str, index: &ChunkIndex) -> Result<(), CasError> {
        if index.file_id.algo() != crate::Algo::Sha256
            || index
                .chunks
                .iter()
                .any(|c| c.id.algo() != crate::Algo::Sha256)
        {
            return Err(CasError::BadFormat("chunk index requires sha256 digests"));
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
        let _gc_guard = self.lock_gc_shared()?;
        self.verify_chunk_index(&index.file_id, index)?;
        self.write_chunk_index(namespace, &index.file_id, &encoded)
    }

    /// Read and validate raw `spawn-chunks-v1` bytes for `file_digest`.
    pub fn read_chunk_index_bytes(&self, file_digest: &Digest) -> Result<Vec<u8>, CasError> {
        self.read_checked_index_raw(file_digest)
            .map(|(bytes, _)| bytes)
    }
}

impl Hasher {
    pub(crate) fn from_sha256() -> Self {
        crate::Algo::Sha256.hasher()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::{NS_ARTIFACTS, Store};

    struct Scratch(PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "scas-chunker-{tag}-{}-{}",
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

    #[test]
    fn put_blob_rejects_past_cap_before_writing_excess_chunk() {
        let scratch = Scratch::new("cap");
        let store = Store::open(scratch.0.join("cas")).unwrap();
        let cap = u64::try_from(2 * CHUNK_MAX).unwrap();
        let total = 3 * CHUNK_MAX;
        let mut data = Vec::with_capacity(total);
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        while data.len() < total {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            data.extend_from_slice(&state.to_le_bytes());
        }
        let mut reader = data.as_slice();
        assert!(matches!(
            store.put_blob_capped(NS_ARTIFACTS, &mut reader, cap),
            Err(CasError::TooLarge { .. })
        ));
        let stored_bytes: u64 = store
            .objects(crate::Algo::Sha256)
            .unwrap()
            .iter()
            .map(|entry| entry.meta.len())
            .sum();
        assert!(stored_bytes <= cap);
        assert!(
            fs::read_dir(store.root().join("chunk-index"))
                .unwrap()
                .next()
                .is_none()
        );
    }
}
