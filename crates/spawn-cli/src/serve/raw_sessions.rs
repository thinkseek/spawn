//! Read-only zero-knowledge HTTP handlers for `/api/raw-sessions` and
//! `/api/raw-sessions/segments/<id>/ciphertext` (metadata + verbatim `SRW1` ciphertext only).

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spawn_node_proto::codec::EMPTY_SHA256;
use spawn_node_proto::raw_archive::{ArchiveSecretKey, SRW1_MAGIC, SRW1_SECKEY_PREFIX, open};
use spawn_node_proto::sigv4::{SigV4, uri_encode};
use spawn_postgres::{
    RawSessionFilter, RawSessionSegmentRow, RawSessionSummaryFilter, RawSessionTotals,
};
use tiny_http::{Request, Response};
use zeroize::Zeroizing;

use super::{
    BAD_REQUEST, Shared, answers, busy_answer, header, is_read_method, no_referrer,
    open_optional_store, percent_decode_strict, query_param, reader_pool, respond_answer,
    respond_error, respond_not_allowed, run_with_reader_pool_status, static_header,
    with_shared_reader,
};

const RAW_SESSIONS_PATH: &str = "/api/raw-sessions";
const SEG_PREFIX: &str = "/api/raw-sessions/segments/";
const SEG_CT_SUFFIX: &str = "/ciphertext";
const SEG_PT_SUFFIX: &str = "/plaintext";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SegmentView {
    Ciphertext,
    Plaintext,
}

pub(super) fn parse_segment_route(path: &str) -> Option<(i64, SegmentView)> {
    let rest = path.strip_prefix(SEG_PREFIX)?;
    let (mid, view) = if let Some(m) = rest.strip_suffix(SEG_CT_SUFFIX) {
        (m, SegmentView::Ciphertext)
    } else if let Some(m) = rest.strip_suffix(SEG_PT_SUFFIX) {
        (m, SegmentView::Plaintext)
    } else {
        return None;
    };
    let id = (!mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit()))
        .then(|| mid.parse::<i64>().ok())
        .flatten()
        .filter(|id| *id > 0)?;
    Some((id, view))
}

pub(super) fn is_raw_sessions_route(path: &str) -> bool {
    path == RAW_SESSIONS_PATH || parse_segment_route(path).is_some()
}

pub(super) fn respond(
    request: Request,
    path: &str,
    query: &str,
    shared: &Shared,
) -> Result<(), String> {
    if !is_read_method(&request) {
        return respond_not_allowed(request, "GET");
    }
    if let Some((seg_id, view)) = parse_segment_route(path) {
        return match view {
            SegmentView::Ciphertext => respond_ciphertext(request, seg_id, shared),
            SegmentView::Plaintext => respond_plaintext(request, seg_id, shared),
        };
    }
    let answer = with_shared_reader(
        shared,
        || raw_sessions_answer(query),
        |a| a.status == 500,
        busy_answer,
    );
    respond_answer(request, &answer)
}

fn opt_param(query: &str, key: &str) -> Result<Option<String>, String> {
    let Some(raw) = query_param(query, key) else {
        return Ok(None);
    };
    let decoded = percent_decode_strict(raw).ok_or_else(|| format!("{BAD_REQUEST}bad {key}"))?;
    let trimmed = decoded.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
}

fn opt_i64(query: &str, key: &str) -> Result<Option<i64>, String> {
    opt_param(query, key)?
        .map(|s| {
            s.parse::<i64>()
                .map_err(|_| format!("{BAD_REQUEST}bad {key} {s}"))
        })
        .transpose()
}

pub(super) fn raw_sessions_answer(query: &str) -> answers::Answer {
    let read = (|| -> Result<Value, String> {
        if query == "recent=1" {
            let sources = match open_optional_store()? {
                Some(store) => store
                    .recent_raw_sources(super::now_ms())
                    .map_err(|e| e.to_string())?,
                None => vec![],
            };
            return Ok(json!({ "sources": sources }));
        }
        let (node, source, engine, q, skey) = (
            opt_param(query, "node")?,
            opt_param(query, "source")?,
            opt_param(query, "engine")?,
            opt_param(query, "q")?,
            opt_param(query, "session_key")?,
        );
        let (generation, limit) = (opt_i64(query, "generation")?, opt_i64(query, "limit")?);
        let ct_ready = S3ReadConfig::from_env().is_ok_and(|c| c.is_some())
            || crate::env_value("SPAWN_NODE_ARTIFACTS").is_some();
        let server_key_ids: Vec<String> = if ct_ready {
            load_server_decrypt_keys()
                .into_iter()
                .map(|k| k.public_key().key_id())
                .collect()
        } else {
            Vec::new()
        };
        let Some(store) = open_optional_store()? else {
            return Ok(json!({
                "totals": RawSessionTotals::default(),
                "sessions": [],
                "segments": [],
                "ciphertext_available": ct_ready,
                "server_decrypt_key_ids": server_key_ids,
            }));
        };
        if let Some(session_key) = skey.as_deref() {
            let mut rows = store
                .list_raw_session_segments(&RawSessionFilter {
                    node_name: node.as_deref(),
                    source_kind: source.as_deref(),
                    session_key: Some(session_key),
                    limit: limit.unwrap_or(2_000).clamp(1, 5_000),
                    ..RawSessionFilter::default()
                })
                .map_err(|e| format!("raw sessions segments: {e}"))?;
            if let Some(g) = generation {
                rows.retain(|r| r.generation == g);
            }
            let segments: Vec<Value> = rows
                .into_iter()
                .map(|row| {
                    let ct_url = format!("{SEG_PREFIX}{}{SEG_CT_SUFFIX}", row.id);
                    let pt_url = format!("{SEG_PREFIX}{}{SEG_PT_SUFFIX}", row.id);
                    let mut v = serde_json::to_value(&row).unwrap_or_else(|_| json!({}));
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("ciphertext_url".into(), json!(ct_url));
                        obj.insert("plaintext_url".into(), json!(pt_url));
                    }
                    v
                })
                .collect();
            return Ok(json!({
                "segments": segments,
                "ciphertext_available": ct_ready,
                "server_decrypt_key_ids": server_key_ids,
            }));
        }
        let totals = store
            .raw_session_totals()
            .map_err(|e| format!("raw sessions totals: {e}"))?;
        let sessions = store
            .list_raw_session_summaries(&RawSessionSummaryFilter {
                node_name: node.as_deref(),
                source_kind: source.as_deref(),
                engine: engine.as_deref(),
                query: q.as_deref(),
                limit: limit.unwrap_or(150).clamp(1, 500),
            })
            .map_err(|e| format!("raw sessions summaries: {e}"))?;
        Ok(json!({
            "totals": totals,
            "sessions": sessions,
            "ciphertext_available": ct_ready,
            "server_decrypt_key_ids": server_key_ids,
        }))
    })();
    answers::answer(RAW_SESSIONS_PATH, read, BAD_REQUEST)
}

fn load_segment(
    seg_id: i64,
    shared: &Shared,
) -> Result<Option<RawSessionSegmentRow>, (u16, String)> {
    let fetch = || match open_optional_store().map_err(|e| (503, e))? {
        None => Ok(None),
        Some(store) => store
            .get_raw_session_segment(seg_id)
            .map_err(|e| (503, format!("raw segment: {e}"))),
    };
    match reader_pool(shared) {
        Some(pool) => run_with_reader_pool_status(
            pool,
            true,
            fetch,
            |res| matches!(res, Err((503, _))),
            |e| Err((503, format!("busy: {e}"))),
        ),
        None => fetch(),
    }
}

fn fetch_verified_ciphertext(row: &RawSessionSegmentRow) -> Result<Vec<u8>, (u16, String)> {
    let bytes = fetch_ciphertext_bytes(row)?;
    if !bytes.starts_with(&SRW1_MAGIC)
        || i64::try_from(bytes.len()).ok() != Some(row.ciphertext_bytes)
        || sha256_hex(&bytes) != row.ciphertext_sha256
    {
        return Err((502, "ciphertext integrity mismatch".into()));
    }
    Ok(bytes)
}

fn respond_ciphertext(request: Request, seg_id: i64, shared: &Shared) -> Result<(), String> {
    let row = match load_segment(seg_id, shared) {
        Ok(Some(r)) => r,
        Ok(None) => return respond_error(request, 404, "raw session segment not found"),
        Err((status, msg)) => return respond_error(request, status, &msg),
    };
    let etag = format!("\"{}\"", row.ciphertext_sha256);
    if header(&request, "If-None-Match").is_some_and(|v| v.trim() == etag) {
        let mut resp = Response::empty(304);
        for h in [
            static_header("ETag", &etag),
            static_header("Cache-Control", "private, max-age=86400, immutable"),
            no_referrer(),
        ] {
            resp.add_header(h);
        }
        return request.respond(resp).map_err(|e| e.to_string());
    }
    let bytes = match fetch_verified_ciphertext(&row) {
        Ok(b) => b,
        Err((status, msg)) => return respond_error(request, status, &msg),
    };
    let mut resp = Response::from_data(bytes);
    for h in [
        static_header("Content-Type", "application/octet-stream"),
        static_header("X-Content-Type-Options", "nosniff"),
        static_header("Content-Security-Policy", "default-src 'none'; sandbox"),
        static_header("Cache-Control", "private, max-age=86400, immutable"),
        static_header("ETag", &etag),
        no_referrer(),
    ] {
        resp.add_header(h);
    }
    request.respond(resp).map_err(|e| e.to_string())
}

fn respond_plaintext(request: Request, seg_id: i64, shared: &Shared) -> Result<(), String> {
    let row = match load_segment(seg_id, shared) {
        Ok(Some(r)) => r,
        Ok(None) => return respond_error(request, 404, "raw session segment not found"),
        Err((status, msg)) => return respond_error(request, status, &msg),
    };
    let Some(sk) = load_server_decrypt_keys()
        .into_iter()
        .find(|k| k.public_key().key_id() == row.recipient_key_id)
    else {
        return respond_error(
            request,
            403,
            "segment uses an offline key not held by spawn-serve",
        );
    };
    let ct = match fetch_verified_ciphertext(&row) {
        Ok(b) => b,
        Err((status, msg)) => return respond_error(request, status, &msg),
    };
    let Ok(plain) = open(&sk, &ct) else {
        return respond_error(request, 502, "segment decryption failed");
    };
    if i64::try_from(plain.len()).ok() != Some(row.plain_bytes)
        || sha256_hex(&plain) != row.plain_sha256
    {
        return respond_error(request, 502, "plaintext integrity mismatch");
    }
    let mut resp = Response::from_data(plain);
    for h in [
        static_header("Content-Type", "application/octet-stream"),
        static_header("X-Content-Type-Options", "nosniff"),
        static_header("Content-Security-Policy", "default-src 'none'; sandbox"),
        static_header("Cache-Control", "private, no-store"),
        no_referrer(),
    ] {
        resp.add_header(h);
    }
    request.respond(resp).map_err(|e| e.to_string())
}

pub(super) fn load_keys_from_paths(paths: &[PathBuf]) -> Vec<ArchiveSecretKey> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for path in paths {
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 8192 {
            continue;
        }
        let Ok(text) = fs::read_to_string(path).map(Zeroizing::new) else {
            continue;
        };
        let trimmed = text.trim();
        let key = if trimmed.starts_with(SRW1_SECKEY_PREFIX) {
            ArchiveSecretKey::parse(trimmed)
        } else {
            ArchiveSecretKey::derive_from_seed(trimmed.as_bytes())
        };
        if let Ok(sk) = key
            && seen.insert(sk.public_key().key_id())
        {
            out.push(sk);
        }
    }
    out
}

fn load_server_decrypt_keys() -> Vec<ArchiveSecretKey> {
    let mut paths = Vec::new();
    if let Some(raw) = crate::env_value("SPAWN_RAW_ARCHIVE_KEY_FILES") {
        for part in raw.split(':').map(str::trim).filter(|s| !s.is_empty()) {
            paths.push(PathBuf::from(part));
        }
    }
    if let Some(dir) = crate::env_value("CREDENTIALS_DIRECTORY") {
        for name in ["backup.key.k2", "backup.key.k1", "backup.encryption-key"] {
            paths.push(PathBuf::from(&dir).join(name));
        }
    }
    load_keys_from_paths(&paths)
}

pub(super) fn safe_local_storage_path(root: &Path, storage_key: &str) -> Result<PathBuf, String> {
    let mut path = root.to_path_buf();
    let mut parts = 0usize;
    for seg in storage_key.split('/') {
        if matches!(seg, "" | "." | "..") || seg.contains('\\') || seg.contains('\0') {
            return Err("unsafe storage_key".into());
        }
        path.push(seg);
        parts += 1;
    }
    (parts > 0)
        .then_some(path)
        .ok_or_else(|| "empty storage_key".into())
}

fn fetch_ciphertext_bytes(row: &RawSessionSegmentRow) -> Result<Vec<u8>, (u16, String)> {
    if row.storage_backend == "local" {
        let root = crate::env_value("SPAWN_NODE_ARTIFACTS")
            .map(PathBuf::from)
            .ok_or_else(|| (503, "local raw archive storage is not configured".into()))?;
        let path = safe_local_storage_path(&root, &row.storage_key).map_err(|e| (502, e))?;
        return fs::read(&path).map_err(|e| (404, format!("local ciphertext unavailable: {e}")));
    }
    if row.storage_backend != "s3" {
        return Err((502, "unsupported raw archive storage backend".into()));
    }
    let cfg = S3ReadConfig::from_env()
        .map_err(|e| (503, e))?
        .ok_or_else(|| {
            (
                503,
                "S3/R2 raw archive storage is not configured on spawn-serve".into(),
            )
        })?;
    cfg.get_object(&row.storage_key).map_err(|e| (502, e))
}

struct S3ReadConfig {
    endpoint: String,
    host: String,
    bucket: String,
    region: String,
    credentials_file: PathBuf,
}

impl S3ReadConfig {
    fn from_env() -> Result<Option<Self>, String> {
        let env = |k: &str| crate::env_value(k);
        let ep = env("SPAWN_NODE_ARTIFACTS_S3_ENDPOINT").or_else(|| env("R2_ENDPOINT"));
        let bucket = env("SPAWN_NODE_ARTIFACTS_S3_BUCKET")
            .or_else(|| env("SPAWN_STORE_BUCKET"))
            .or_else(|| env("R2_BUCKET"));
        let creds = env("SPAWN_NODE_ARTIFACTS_S3_CREDENTIALS_FILE")
            .map(PathBuf::from)
            .or_else(|| {
                env("CREDENTIALS_DIRECTORY")
                    .map(|d| PathBuf::from(d).join("artifacts-s3.credentials"))
                    .filter(|p| p.exists())
            });
        if ep.is_none() && bucket.is_none() && creds.is_none() {
            return Ok(None);
        }
        let endpoint = ep
            .ok_or("missing SPAWN_NODE_ARTIFACTS_S3_ENDPOINT")?
            .trim_end_matches('/')
            .to_string();
        let host = endpoint
            .split_once("://")
            .map_or(endpoint.as_str(), |(_, r)| r)
            .split('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if host.is_empty() {
            return Err("invalid SPAWN_NODE_ARTIFACTS_S3_ENDPOINT host".into());
        }
        let bucket = bucket.ok_or("missing SPAWN_NODE_ARTIFACTS_S3_BUCKET")?;
        let region = env("SPAWN_NODE_ARTIFACTS_S3_REGION")
            .or_else(|| env("R2_REGION"))
            .unwrap_or_else(|| "auto".into());
        let credentials_file = creds.ok_or("missing SPAWN_NODE_ARTIFACTS_S3_CREDENTIALS_FILE")?;
        Ok(Some(Self {
            endpoint,
            host,
            bucket,
            region,
            credentials_file,
        }))
    }

    fn get_object(&self, key: &str) -> Result<Vec<u8>, String> {
        let meta =
            fs::metadata(&self.credentials_file).map_err(|_| "S3 credentials file unavailable")?;
        if meta.len() > 8192 {
            return Err("S3 credentials file exceeds size limit".into());
        }
        let text = Zeroizing::new(
            fs::read_to_string(&self.credentials_file)
                .map_err(|_| "failed to read S3 credentials")?,
        );
        let (ak, sk) = parse_s3_credentials(&text)?;
        let raw_path = format!("/{}/{}", self.bucket, key);
        let url = format!("{}{}", self.endpoint, uri_encode(&raw_path, false));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let headers = SigV4 {
            host: &self.host,
            region: &self.region,
            service: "s3",
            access_key_id: &ak,
            secret_access_key: &sk,
        }
        .sign_headers("GET", &raw_path, &[], &[], EMPTY_SHA256, now);
        let mut cfg = Zeroizing::new(format!(
            "silent\nshow-error\nfail\nconnect-timeout = 10\nmax-time = 120\nurl = \"{}\"\nheader = \"Host: {}\"\n",
            url.replace('"', "\\\""),
            self.host
        ));
        for (k, v) in headers {
            let _ = writeln!(cfg, "header = \"{k}: {v}\"");
        }
        let mut child = Command::new("curl")
            .args(["--config", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn curl: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(cfg.as_bytes())
                .map_err(|e| format!("curl stdin: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("wait curl: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "object storage fetch failed (exit {:?})",
                out.status.code()
            ));
        }
        Ok(out.stdout)
    }
}

pub(super) fn parse_s3_credentials(
    text: &str,
) -> Result<(Zeroizing<String>, Zeroizing<String>), String> {
    let (mut ak, mut sk) = (None, None);
    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let val = v.trim().trim_matches(['"', '\'']);
        match k.trim() {
            "ACCESS_KEY_ID" | "R2_ACCESS_KEY_ID" if !val.is_empty() => {
                ak = Some(Zeroizing::new(val.to_string()));
            }
            "SECRET_ACCESS_KEY" | "R2_SECRET_ACCESS_KEY" if !val.is_empty() => {
                sk = Some(Zeroizing::new(val.to_string()));
            }
            _ => {}
        }
    }
    match (ak, sk) {
        (Some(a), Some(s)) => Ok((a, s)),
        _ => Err("S3 credentials file missing ACCESS_KEY_ID or SECRET_ACCESS_KEY".into()),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
#[path = "raw_sessions_tests.rs"]
mod tests;
