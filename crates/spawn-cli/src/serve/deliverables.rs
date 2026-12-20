//! HTTP handlers and media helpers for `/api/deliverables` and `/api/deliverables/media/<sha256>`.

use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::{DeliverableMediaBlob, DeliverableMediaInput, MAX_DELIVERABLE_MEDIA_BYTES};
use tiny_http::{Request, Response};

use super::{
    Shared, header, no_referrer, open_store, query_param, reader_pool, respond_error,
    run_with_reader_pool_status, static_header,
};

pub(crate) fn mime_for_path(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

fn opt_i64(query: &str, key: &str) -> Result<Option<i64>, String> {
    match query_param(query, key) {
        Some(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| format!("invalid {key}: {raw}")),
        _ => Ok(None),
    }
}

pub(super) fn list(query: &str) -> Result<Value, String> {
    let (mission, task) = (opt_i64(query, "mission")?, opt_i64(query, "task")?);
    let limit = opt_i64(query, "limit")?.unwrap_or(48).clamp(1, 200);
    let rows = open_store()?
        .list_deliverable_media(mission, task, limit)
        .map_err(|e| format!("deliverables: {e}"))?;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|m| {
            let mut v = serde_json::to_value(&m).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert(
                    "url".into(),
                    json!(format!("/api/deliverables/media/{}", m.sha256)),
                );
            }
            v
        })
        .collect();
    Ok(json!({ "items": items }))
}

fn load_blob(sha256: &str, shared: &Shared) -> Result<Option<DeliverableMediaBlob>, (u16, String)> {
    let fetch = || {
        open_store()
            .map_err(|e| (503, e))?
            .deliverable_media_blob(sha256)
            .map_err(|e| (503, format!("deliverable blob: {e}")))
    };
    if let Some(pool) = reader_pool(shared) {
        run_with_reader_pool_status(
            pool,
            true,
            fetch,
            |res| matches!(res, Err((503, _))),
            |e| Err((503, format!("busy: {e}"))),
        )
    } else {
        fetch()
    }
}

pub(super) fn respond_media(request: Request, sha256: &str, shared: &Shared) -> Result<(), String> {
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return respond_error(request, 400, "invalid deliverable media digest");
    }
    let etag = format!("\"{sha256}\"");
    if header(&request, "If-None-Match").is_some_and(|v| v.trim() == etag) {
        let mut resp = Response::empty(304);
        for hdr in [
            static_header("ETag", &etag),
            static_header("Cache-Control", "private, max-age=86400, immutable"),
            no_referrer(),
        ] {
            resp.add_header(hdr);
        }
        return request.respond(resp).map_err(|e| e.to_string());
    }
    let blob = match load_blob(sha256, shared) {
        Ok(Some(b)) => b,
        Ok(None) => return respond_error(request, 404, "deliverable media not found"),
        Err((status, msg)) => return respond_error(request, status, &msg),
    };
    let mut resp = Response::from_data(blob.bytes);
    for hdr in [
        static_header("Content-Type", &blob.mime),
        static_header("X-Content-Type-Options", "nosniff"),
        static_header("Content-Security-Policy", "default-src 'none'; sandbox"),
        static_header("Cache-Control", "private, max-age=86400, immutable"),
        static_header("ETag", &etag),
        no_referrer(),
    ] {
        resp.add_header(hdr);
    }
    request.respond(resp).map_err(|e| e.to_string())
}

pub(crate) struct AttachMedia<'a> {
    pub mission_id: i64,
    pub task_id: Option<i64>,
    pub file: &'a Path,
    pub kind: &'a str,
    pub title: Option<&'a str>,
    pub caption: &'a str,
    pub rel_path: Option<&'a str>,
}

pub(crate) fn attach_media_file(
    store: &spawn_postgres::PostgresStore,
    req: &AttachMedia<'_>,
) -> Result<Value, String> {
    if !matches!(
        req.kind,
        "screenshot" | "image" | "diagram" | "video_poster" | "report_card"
    ) {
        return Err(format!("invalid --kind {:?}", req.kind));
    }
    let mime = mime_for_path(req.file)
        .ok_or_else(|| format!("unsupported image extension: {}", req.file.display()))?;
    let bytes = std::fs::read(req.file).map_err(|e| format!("read {}: {e}", req.file.display()))?;
    if bytes.is_empty() || bytes.len() > MAX_DELIVERABLE_MEDIA_BYTES {
        return Err(format!(
            "image size {} out of range 1..={MAX_DELIVERABLE_MEDIA_BYTES}",
            bytes.len()
        ));
    }
    let name = req
        .file
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("deliverable");
    let title = req
        .title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(name);
    let meta = store
        .put_deliverable_media(&DeliverableMediaInput {
            mission_id: req.mission_id,
            task_id: req.task_id,
            kind: req.kind,
            title,
            caption: req.caption.trim(),
            rel_path: req.rel_path.unwrap_or(name).trim(),
            mime,
            bytes: &bytes,
        })
        .map_err(|e| format!("store deliverable media: {e}"))?;
    let mut out = serde_json::to_value(&meta).unwrap_or_else(|_| json!({}));
    if let Some(obj) = out.as_object_mut() {
        obj.insert(
            "url".into(),
            json!(format!("/api/deliverables/media/{}", meta.sha256)),
        );
    }
    Ok(out)
}
