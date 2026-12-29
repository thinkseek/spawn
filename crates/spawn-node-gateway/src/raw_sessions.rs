//! Immutable ingress for `POST /node/v1/raw-sessions/segments`:
//! streams `SRW1` source-encrypted verbatim session segments to S3/R2 or local immutable storage
//! and records metadata-only index rows in `spawn_raw_session_segments`.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use rustix::fs::OFlags;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use spawn_node_proto::json;
use spawn_node_proto::raw_archive::{
    MAX_RAW_SESSION_CIPHERTEXT_BYTES, RawSessionSegmentAnswer, RawSessionSegmentMeta,
    SRW1_HEADER_LEN, inspect_srw1_header,
};
use spawn_node_proto::{Refusal, VERSION};

use crate::gateway::{Answer, BAD, Call, Flow, Gateway};
use crate::http::Request;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static SEGMENT_WRITE_LOCKS: LazyLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct SegmentLockRelease {
    key: String,
    lock: Arc<Mutex<()>>,
}

impl Drop for SegmentLockRelease {
    fn drop(&mut self) {
        let mut map = SEGMENT_WRITE_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map
            .get(&self.key)
            .is_some_and(|weak| weak.ptr_eq(&Arc::downgrade(&self.lock)))
            && Arc::strong_count(&self.lock) <= 2
        {
            map.remove(&self.key);
        }
    }
}

/// Serializes storage+ledger+cleanup per object key without unrelated keys contending.
fn with_segment_write_lock<T>(object_key: &str, run: impl FnOnce() -> T) -> T {
    let lock = {
        let mut map = SEGMENT_WRITE_LOCKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = map.get(object_key).and_then(Weak::upgrade) {
            existing
        } else {
            let created = Arc::new(Mutex::new(()));
            map.insert(object_key.to_owned(), Arc::downgrade(&created));
            created
        }
    };
    let _release = SegmentLockRelease {
        key: object_key.to_owned(),
        lock: Arc::clone(&lock),
    };
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    run()
}

/// Only verified definitive refusals remove a segment; transient/ambiguous keep it.
fn refused_cleanup_allowed(verified: bool, error: &Answer) -> bool {
    verified
        && matches!(
            error,
            Answer::Refuse(r) if !matches!(
                r,
                Refusal::BadSignature | Refusal::Unavailable | Refusal::RateLimited | Refusal::ClockSkew
            )
        )
}

impl Gateway {
    pub(crate) fn handle_raw_session_segment(
        &self,
        request: &mut Request<'_>,
        call: &Call<'_, '_>,
        len: u64,
    ) -> Flow {
        let Call { checked, now, rid } = *call;
        let cached_node_name = self.require_cached(checked)?;
        let Some(expected_key_id) = self.raw_archive_key_id() else {
            return Err(BAD);
        };
        if self.raw_sessions_s3().is_none() && self.raw_sessions_dir().is_none() {
            return Err(BAD);
        }
        let meta_line = checked.signed_body;
        let meta =
            RawSessionSegmentMeta::parse(meta_line).map_err(|e| Answer::Refuse(e.refusal()))?;
        if !self.serves(&meta.cell_id) {
            return Err(BAD);
        }
        let header_and_nl = (meta_line.len() as u64).saturating_add(1);
        if len < header_and_nl {
            return Err(BAD);
        }
        if meta.ciphertext_bytes > MAX_RAW_SESSION_CIPHERTEXT_BYTES as u64 {
            return Err(Refusal::TooLarge.into());
        }
        if len - header_and_nl != meta.ciphertext_bytes {
            return Err(BAD);
        }
        if meta.recipient_key_id != expected_key_id {
            return Err(BAD);
        }
        let object_key = raw_segment_object_key(
            cached_node_name
                .as_deref()
                .unwrap_or(&checked.envelope.node_id[..16]),
            &meta,
        );

        let root = self.raw_sessions_tmp_root();
        let tmp_dir = root.join(".tmp");
        fs::create_dir_all(&tmp_dir).map_err(|err| {
            eprintln!("spawn-node-gateway: raw-sessions tmp dir: {err}");
            Answer::Refuse(Refusal::Unavailable)
        })?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = tmp_dir.join(format!("seg-{}-{seq}.part", std::process::id()));
        let cleanup = TempGuard(&tmp_path);

        let (hdr, actual_sha256) =
            stream_verify_ciphertext(request.body(), meta.ciphertext_bytes, &tmp_path).map_err(
                |err| {
                    eprintln!("spawn-node-gateway: raw-sessions stream: {err}");
                    BAD
                },
            )?;
        let header_key_id = inspect_srw1_header(&hdr).map_err(|_| BAD)?;
        if header_key_id != meta.recipient_key_id || actual_sha256 != meta.ciphertext_sha256 {
            return Err(BAD);
        }

        let flow = with_segment_write_lock(&object_key, || {
            let (storage_backend, newly_written) =
                self.store_raw_segment(&object_key, &meta, &tmp_path)?;

            let mut db_meta: Value = serde_json::to_value(&meta).map_err(|_| BAD)?;
            db_meta["storage_backend"] = Value::String(storage_backend.to_string());
            db_meta["storage_key"] = Value::String(object_key.clone());

            let cached_key = self.cached_key(&checked.envelope.node_id);
            let env = &checked.envelope;
            let (called, _) = match self.verified_ledger_call(checked, cached_key, false, |l, c| {
                l.node_gw_raw_session_segment(&env.node_id, &env.boot_id, &db_meta, c)
            }) {
                Ok(called) => called,
                Err((verified, err)) => {
                    if refused_cleanup_allowed(verified, &err) {
                        self.cleanup_refused_segment(storage_backend, &object_key, newly_written);
                    }
                    return Err(err);
                }
            };
            let a = &called.answer;
            let deduplicated = a["dedup"] == true;
            let returned_backend = a["storage_backend"]
                .as_str()
                .unwrap_or(storage_backend)
                .to_string();
            let returned_key = a["storage_key"].as_str().unwrap_or(&object_key).to_string();
            if deduplicated
                && newly_written
                && (returned_backend != storage_backend || returned_key != object_key)
            {
                self.cleanup_refused_segment(storage_backend, &object_key, newly_written);
            }
            let answer = RawSessionSegmentAnswer {
                v: VERSION,
                server_time_ms: now,
                segment_id: a["segment_id"].as_i64().unwrap_or(0),
                deduplicated,
                storage_backend: returned_backend,
                storage_key: returned_key,
            };
            Ok(self.signed(200, rid, now, json::to_vec(&answer)))
        });
        drop(cleanup);
        flow
    }

    fn store_raw_segment(
        &self,
        object_key: &str,
        meta: &RawSessionSegmentMeta,
        tmp_path: &Path,
    ) -> Result<(&'static str, bool), Answer> {
        if let Some(s3) = self.raw_sessions_s3() {
            let created = s3
                .put_raw_object(object_key, tmp_path, &meta.ciphertext_sha256)
                .map_err(|err| {
                    eprintln!("spawn-node-gateway: raw-sessions s3 put {object_key}: {err}");
                    Answer::Refuse(Refusal::Unavailable)
                })?;
            Ok(("s3", created))
        } else {
            let root = self.raw_sessions_dir().ok_or(BAD)?;
            let created = persist_local_immutable(root, object_key, tmp_path).map_err(|err| {
                eprintln!("spawn-node-gateway: raw-sessions local store {object_key}: {err}");
                Answer::Refuse(Refusal::Unavailable)
            })?;
            Ok(("local", created))
        }
    }

    fn cleanup_refused_segment(&self, backend: &str, object_key: &str, newly_written: bool) {
        if !newly_written {
            return;
        }
        if backend == "s3" {
            if let Some(s3) = self.raw_sessions_s3() {
                let _ = s3.delete_raw_object(object_key);
            }
        } else if let Some(root) = self.raw_sessions_dir() {
            let _ = fs::remove_file(root.join(object_key));
        }
    }
}

fn raw_segment_object_key(node_segment: &str, meta: &RawSessionSegmentMeta) -> String {
    let node_segment = sanitize_key_component(node_segment);
    format!(
        "raw-sessions/v1/{node_segment}/{}/{}/{}.srw1",
        meta.source_kind.as_str(),
        &meta.ciphertext_sha256[..2],
        meta.ciphertext_sha256,
    )
}

struct TempGuard<'a>(&'a Path);

impl Drop for TempGuard<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

fn stream_verify_ciphertext(
    reader: &mut impl std::io::Read,
    expected_bytes: u64,
    tmp_path: &Path,
) -> Result<([u8; SRW1_HEADER_LEN], String), String> {
    let flags =
        (OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC)
            .bits()
            .cast_signed();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(flags)
        .open(tmp_path)
        .map_err(|e| format!("open temp: {e}"))?;
    let mut hasher = Sha256::new();
    let mut header = [0u8; SRW1_HEADER_LEN];
    let mut header_filled = 0usize;
    let mut remaining = expected_bytes;
    let mut buf = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        let n = reader
            .read(&mut buf[..want])
            .map_err(|e| format!("read ciphertext: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF in ciphertext stream".to_string());
        }
        let chunk = &buf[..n];
        if header_filled < SRW1_HEADER_LEN {
            let take = (SRW1_HEADER_LEN - header_filled).min(n);
            header[header_filled..header_filled + take].copy_from_slice(&chunk[..take]);
            header_filled += take;
        }
        hasher.update(chunk);
        file.write_all(chunk)
            .map_err(|e| format!("write temp: {e}"))?;
        remaining -= n as u64;
    }
    file.sync_all().map_err(|e| format!("sync temp: {e}"))?;
    if header_filled < SRW1_HEADER_LEN {
        return Err("ciphertext shorter than SRW1 header".to_string());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok((header, hex))
}

fn persist_local_immutable(root: &Path, object_key: &str, tmp_path: &Path) -> Result<bool, String> {
    let dest: PathBuf = root.join(object_key);
    let parent = dest
        .parent()
        .ok_or_else(|| "missing destination parent".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    if dest.exists() {
        let _ = fs::remove_file(tmp_path);
        return Ok(false);
    }
    match fs::hard_link(tmp_path, &dest) {
        Ok(()) => {
            let _ = fs::remove_file(tmp_path);
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(tmp_path);
            Ok(false)
        }
        Err(_) => {
            fs::rename(tmp_path, &dest).map_err(|e| format!("rename {}: {e}", dest.display()))?;
            Ok(true)
        }
    }
}

fn sanitize_key_component(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        "node".to_string()
    } else {
        clean
    }
}

#[cfg(test)]
#[path = "raw_sessions_tests.rs"]
mod raw_sessions_tests;
