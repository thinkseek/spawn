//! Embedded PWA shell assets (`/sw.js`, `/manifest.webmanifest`, `/icon.svg`).

use std::borrow::Cow;
use std::path::Path;

use tiny_http::{Request, Response};

use super::{answers, header, static_header};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Asset {
    pub(super) path: &'static str,
    pub(super) content_type: &'static str,
    pub(super) body: &'static str,
}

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

pub(super) const CACHE_CONTROL: &str = "no-cache";

pub(super) fn asset(path: &str) -> Option<&'static Asset> {
    ASSETS.iter().find(|asset| asset.path == path)
}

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

pub(super) fn respond(request: Request, asset: &Asset, web_dir: &Path) -> Result<(), String> {
    let accept_encoding = header(&request, "Accept-Encoding").map(str::to_string);
    let body = body_for_web(asset, web_dir);
    let body_bytes = body.as_bytes();
    let etag = answers::file_etag(body_bytes);
    let mut response = if answers::not_modified(header(&request, "If-None-Match"), &etag) {
        Response::empty(304).boxed()
    } else {
        let mut resp = if super::gzip::accepts_gzip(accept_encoding.as_deref())
            && let Some(compressed) = super::gzip::compress_if_smaller(body_bytes)
        {
            Response::from_data(compressed).with_header(static_header("Content-Encoding", "gzip"))
        } else {
            Response::from_data(body_bytes.to_vec())
        };
        resp.add_header(static_header("Content-Type", asset.content_type));
        resp.boxed()
    };
    for hdr in [
        static_header("ETag", &etag),
        static_header("Cache-Control", CACHE_CONTROL),
        static_header("Vary", "Accept-Encoding"),
        super::no_referrer(),
    ] {
        response.add_header(hdr);
    }
    request.respond(response).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn sw_version_tracks_index_html_etag_and_falls_back_when_missing() {
        let dir = crate::serve::tests::short_uds_sock_dir("pwa");

        let sw = super::asset("/sw.js").unwrap();
        let fallback = super::body_for_web(sw, &dir);
        assert!(fallback.contains("const VERSION = \"spawn-shell-v4\";"));

        std::fs::write(dir.join("index.html"), b"<html>bundle-a</html>").unwrap();
        let body_a = super::body_for_web(sw, &dir);
        let etag_a = super::answers::file_etag(body_a.as_bytes());
        assert!(body_a.contains("spawn-shell-v4-"));
        assert!(!body_a.contains("spawn-shell-v4\";"));

        std::fs::write(dir.join("index.html"), b"<html>bundle-b</html>").unwrap();
        let body_b = super::body_for_web(sw, &dir);
        let etag_b = super::answers::file_etag(body_b.as_bytes());
        assert_ne!(body_a, body_b);
        assert_ne!(etag_a, etag_b);
    }
}
