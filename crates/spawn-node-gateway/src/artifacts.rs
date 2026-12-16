//! Content-addressed artifact streaming (with single-range `206` support)
//! and `registry-manifest.json` response assembly.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use spawn_cas::{Algo, Digest};

use crate::http::{Body, Response};
use crate::s3_offload::S3Offload;

/// Registry manifest filename under `SPAWN_NODE_ARTIFACTS`.
pub const REGISTRY_MANIFEST: &str = "registry-manifest.json";
/// Maximum manifest size served (1 MiB).
pub const MAX_MANIFEST: u64 = 1024 * 1024;

/// Why no registry manifest could be served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// Missing or non-regular file (`404`).
    Missing,
    /// Invalid manifest payload (`503`).
    Invalid(String),
}

/// Reads and validates `path`, optionally injecting a presigned S3 URL for its pack.
pub fn manifest_body(
    path: &Path,
    now: u64,
    s3_offload: Option<&S3Offload>,
) -> Result<Vec<u8>, ManifestError> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| ManifestError::Missing)?;
    if !meta.file_type().is_file() {
        return Err(ManifestError::Missing);
    }
    if meta.len() > MAX_MANIFEST {
        return Err(ManifestError::Invalid("over 1 MiB".to_string()));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|f| f.take(MAX_MANIFEST + 1).read_to_end(&mut bytes))
        .map_err(|e| ManifestError::Invalid(e.to_string()))?;
    let manifest = parse_manifest(&bytes)?;
    let presign_url = s3_offload.and_then(|s3| {
        let digest = Digest::parse(manifest.get("pack")?.get("digest")?.as_str()?).ok()?;
        s3.has_mirrored(&digest)
            .then(|| s3.presign_get(&digest, now / 1000, s3.config().presign_ttl_secs))
    });
    finish_manifest(manifest, now, presign_url.as_deref())
}

/// Validates manifest `bytes` and stamps `v`, `server_time_ms`, and optional `pack.url`.
pub fn manifest_of(
    bytes: &[u8],
    now: u64,
    presign_url: Option<&str>,
) -> Result<Vec<u8>, ManifestError> {
    finish_manifest(parse_manifest(bytes)?, now, presign_url)
}

fn parse_manifest(
    bytes: &[u8],
) -> Result<serde_json::Map<String, serde_json::Value>, ManifestError> {
    if bytes.len() as u64 > MAX_MANIFEST {
        return Err(ManifestError::Invalid("over 1 MiB".to_string()));
    }
    spawn_node_proto::json::parse(bytes).map_err(|e| ManifestError::Invalid(e.to_string()))
}

fn finish_manifest(
    mut manifest: serde_json::Map<String, serde_json::Value>,
    now: u64,
    presign_url: Option<&str>,
) -> Result<Vec<u8>, ManifestError> {
    let invalid = |why: &str| ManifestError::Invalid(why.to_string());
    if !manifest
        .get("registry")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|hex| spawn_node_proto::codec::is_lower_hex(hex, 64))
    {
        return Err(invalid("registry is not 64 lowercase hex"));
    }
    let pack = manifest.get("pack").ok_or_else(|| invalid("no pack"))?;
    let ok = pack
        .get("digest")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|d| Digest::parse(d).is_ok())
        && pack
            .get("size")
            .and_then(serde_json::Value::as_u64)
            .is_some();
    if !ok {
        return Err(invalid("pack is not {digest, size}"));
    }
    if let Some(url) = presign_url
        && let Some(pack_obj) = manifest
            .get_mut("pack")
            .and_then(serde_json::Value::as_object_mut)
    {
        pack_obj.insert(
            "url".to_string(),
            serde_json::Value::String(url.to_string()),
        );
    }
    manifest.insert("v".to_string(), spawn_node_proto::VERSION.into());
    manifest.insert("server_time_ms".to_string(), now.into());
    Ok(spawn_node_proto::json::to_vec(&manifest))
}

/// Artifact lookup miss (`404`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Miss {
    /// No regular file at this address.
    NotFound,
}

/// Content-addressed artifact path `<root>/<algo>/<shard>/<hex>`.
pub fn artifact_path(root: &Path, digest: &Digest) -> PathBuf {
    match digest.algo() {
        Algo::Sha256 => root
            .join(digest.algo().name())
            .join(digest.shard())
            .join(digest.hex()),
    }
}

/// Parsed single byte-range request over a file of length `len`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Range {
    /// Serve the entire file (`200`).
    Whole,
    /// Serve inclusive range `[start, end]` (`206`).
    Part {
        /// Inclusive start byte offset.
        start: u64,
        /// Inclusive end byte offset.
        end: u64,
    },
    /// Range falls outside the file (`416`).
    Unsatisfiable,
}

/// Parses an RFC 9110 single `bytes=` `Range` header against file length `len`.
pub fn parse_range(header: Option<&str>, len: u64) -> Range {
    let Some(spec) = header
        .and_then(|v| v.trim().strip_prefix("bytes="))
        .filter(|s| !s.contains(','))
    else {
        return Range::Whole;
    };
    let Some((first, last)) = spec.trim().split_once('-') else {
        return Range::Whole;
    };
    let number = |text: &str| {
        (!text.is_empty() && text.len() <= 19 && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u64>().ok())
            .flatten()
    };
    match (first.is_empty(), number(first), number(last)) {
        (true, _, Some(suffix)) => {
            if suffix == 0 || len == 0 {
                Range::Unsatisfiable
            } else {
                Range::Part {
                    start: len.saturating_sub(suffix),
                    end: len - 1,
                }
            }
        }
        (false, Some(start), last) if last.is_some() || spec.trim().ends_with('-') => {
            if start >= len {
                return Range::Unsatisfiable;
            }
            let end = last.map_or(len - 1, |l| l.min(len - 1));
            if end < start {
                Range::Whole
            } else {
                Range::Part { start, end }
            }
        }
        _ => Range::Whole,
    }
}

/// Streams `path` answering `200`, `206`, or `416`.
pub fn serve(path: &Path, range: Option<&str>) -> Result<Response, Miss> {
    if !std::fs::symlink_metadata(path)
        .map_err(|_| Miss::NotFound)?
        .file_type()
        .is_file()
    {
        return Err(Miss::NotFound);
    }
    let file = File::open(path).map_err(|_| Miss::NotFound)?;
    let len = file.metadata().map_err(|_| Miss::NotFound)?.len();
    let response = match parse_range(range, len) {
        Range::Whole => Response {
            status: 200,
            headers: Vec::new(),
            body: Body::File {
                file,
                offset: 0,
                len,
            },
        },
        Range::Part { start, end } => Response {
            status: 206,
            headers: Vec::new(),
            body: Body::File {
                file,
                offset: start,
                len: end - start + 1,
            },
        }
        .header("Content-Range", format!("bytes {start}-{end}/{len}")),
        Range::Unsatisfiable => {
            Response::bytes(416, Vec::new()).header("Content-Range", format!("bytes */{len}"))
        }
    };
    Ok(response
        .header("Accept-Ranges", "bytes")
        .header("Content-Type", "application/octet-stream"))
}
