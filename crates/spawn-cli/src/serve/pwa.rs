//! The dashboard's PWA shell (issue #91 P1b): the web app manifest, its
//! icon and the service worker, embedded in the binary (`include_str!` of
//! `web/src/pwa/`) and answered by `spawn serve` itself, before any file of
//! the built UI is looked up, so they need no build copy into `web/dist/` and are the
//! same in every deploy of this build.
//!
//! - `/manifest.webmanifest`: `application/manifest+json`.
//! - `/sw.js`: `application/javascript; charset=utf-8`. The worker never
//!   answers nor caches `/api/*`, a request with an `Authorization` header
//!   or a URL with a token (its own doc).
//! - `/icon.svg`: `image/svg+xml`.
//!
//! Each is sent `Cache-Control: no-cache` (a new build's is seen on the
//! next load) with a weak `ETag` of its bytes, and `If-None-Match` gets 304.
//! Only these three exact paths are answered here: any other path is what
//! it was (a built file, else 404; there is no `index.html` fallback, so
//! `/missing.webmanifest` or `/assets/sw.js` stay 404).

use std::borrow::Cow;
use std::path::Path;

use tiny_http::{Header, Request, Response};

use super::{answers, header};

/// One embedded file of the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Asset {
    pub(super) path: &'static str,
    pub(super) content_type: &'static str,
    pub(super) body: &'static str,
}

/// The shell's files, by request path.
pub(super) const ASSETS: [Asset; 3] = [
    Asset {
        path: "/sw.js",
        content_type: "application/javascript; charset=utf-8",
        body: include_str!("../../../../web/src/pwa/sw.js"),
    },
    Asset {
        path: "/manifest.webmanifest",
        content_type: "application/manifest+json",
        body: include_str!("../../../../web/src/pwa/manifest.webmanifest"),
    },
    Asset {
        path: "/icon.svg",
        content_type: "image/svg+xml",
        body: include_str!("../../../../web/src/pwa/icon.svg"),
    },
];

/// Every shell file's `Cache-Control`.
pub(super) const CACHE_CONTROL: &str = "no-cache";

/// The shell file at exactly `path`, if it is one.
pub(super) fn asset(path: &str) -> Option<&'static Asset> {
    ASSETS.iter().find(|asset| asset.path == path)
}

/// Return the asset body served for `web_dir`.
///
/// For `/sw.js`, append the content hash of `web_dir/index.html` to the
/// `spawn-shell-v4` cache name so every web bundle release automatically changes
/// the worker bytes/ETag and busts stale browser shell caches.
pub(super) fn body_for_web(asset: &Asset, web_dir: &Path) -> Cow<'static, str> {
    if asset.path == "/sw.js"
        && let Ok(index_bytes) = std::fs::read(web_dir.join("index.html"))
    {
        let raw_tag = answers::file_etag(&index_bytes);
        let hex_tag = raw_tag.trim_start_matches("W/\"").trim_end_matches('"');
        if !hex_tag.is_empty() && asset.body.contains("spawn-shell-v4") {
            return Cow::Owned(asset.body.replacen(
                "spawn-shell-v4",
                &format!("spawn-shell-v4-{hex_tag}"),
                1,
            ));
        }
    }
    Cow::Borrowed(asset.body)
}

/// Answer `request` with `asset` (module doc).
pub(super) fn respond(request: Request, asset: &Asset, web_dir: &Path) -> Result<(), String> {
    let accept_encoding = header(&request, "Accept-Encoding").map(str::to_string);
    let vary = Header::from_bytes("Vary", "Accept-Encoding").expect("static header is valid");
    let body = body_for_web(asset, web_dir);
    let body_bytes = body.as_bytes();
    let etag = answers::file_etag(body_bytes);
    let tag = Header::from_bytes("ETag", etag.as_str()).expect("a hex tag is a valid header");
    let cache = Header::from_bytes("Cache-Control", CACHE_CONTROL).expect("static header is valid");
    if answers::not_modified(header(&request, "If-None-Match"), &etag) {
        return request
            .respond(
                Response::empty(304)
                    .with_header(tag)
                    .with_header(cache)
                    .with_header(vary)
                    .with_header(super::no_referrer()),
            )
            .map_err(|error| error.to_string());
    }
    let kind =
        Header::from_bytes("Content-Type", asset.content_type).expect("static header is valid");
    let response = if super::gzip::accepts_gzip(accept_encoding.as_deref())
        && let Some(compressed) = super::gzip::compress_if_smaller(body_bytes)
    {
        Response::from_data(compressed)
            .with_header(kind)
            .with_header(tag)
            .with_header(cache)
            .with_header(
                Header::from_bytes("Content-Encoding", "gzip").expect("static header is valid"),
            )
            .with_header(vary)
    } else {
        Response::from_data(body_bytes)
            .with_header(kind)
            .with_header(tag)
            .with_header(cache)
            .with_header(vary)
    };
    request
        .respond(response.with_header(super::no_referrer()))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sw_version_tracks_index_html_etag_and_falls_back_when_missing() {
        let dir_path = std::env::temp_dir().join(format!("spawn-pwa-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_path);
        std::fs::create_dir_all(&dir_path).unwrap();
        let _guard = TempDir(dir_path.clone());

        let sw = super::asset("/sw.js").unwrap();
        let fallback = super::body_for_web(sw, &dir_path);
        assert!(fallback.contains("const VERSION = \"spawn-shell-v4\";"));

        std::fs::write(dir_path.join("index.html"), b"<html>bundle-a</html>").unwrap();
        let body_a = super::body_for_web(sw, &dir_path);
        let etag_a = super::answers::file_etag(body_a.as_bytes());
        assert!(body_a.contains("spawn-shell-v4-"));
        assert!(!body_a.contains("spawn-shell-v4\";"));

        std::fs::write(dir_path.join("index.html"), b"<html>bundle-b</html>").unwrap();
        let body_b = super::body_for_web(sw, &dir_path);
        let etag_b = super::answers::file_etag(body_b.as_bytes());
        assert_ne!(body_a, body_b);
        assert_ne!(etag_a, etag_b);
    }
}
