//! Pure-Rust AWS SigV4 for S3-compatible stores, shared by the gateway's
//! artifact offload and `spawn backup` (no `curl --aws-sigv4` anywhere).

use std::fmt::Write as _;

use ring::hmac;
use spawn_core::automation::tz::civil_from_epoch_secs;

use crate::codec::{hex, sha256_hex};

const ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// One signing identity; `host` is the canonical `Host` sent (`:port` included).
pub struct SigV4<'a> {
    /// Canonical `Host` header value.
    pub host: &'a str,
    /// Scope region (`auto` for R2).
    pub region: &'a str,
    /// Scope service (`s3`).
    pub service: &'a str,
    /// Access key id.
    pub access_key_id: &'a str,
    /// Secret access key (never leaves this process).
    pub secret_access_key: &'a str,
}

impl SigV4<'_> {
    /// `(amz_date, credential scope)` at `now` unix seconds.
    fn scope(&self, now: u64) -> (String, String) {
        let amz_date = format_utc(now);
        let scope = format!(
            "{}/{}/{}/aws4_request",
            &amz_date[..8],
            self.region,
            self.service
        );
        (amz_date, scope)
    }

    fn signature(&self, canonical_request: &str, amz_date: &str, scope: &str) -> String {
        let digest = sha256_hex(canonical_request.as_bytes());
        let mut key = hmac_sha256(
            format!("AWS4{}", self.secret_access_key).as_bytes(),
            &amz_date[..8],
        );
        for part in [self.region, self.service, "aws4_request"] {
            key = hmac_sha256(&key, part);
        }
        hex(&hmac_sha256(
            &key,
            &format!("{ALGORITHM}\n{amz_date}\n{scope}\n{digest}"),
        ))
    }

    /// Presigned `GET` URL for the raw (unencoded) `raw_path` under `endpoint`.
    pub fn presign_url(&self, endpoint: &str, raw_path: &str, now: u64, ttl_secs: u64) -> String {
        let (amz_date, scope) = self.scope(now);
        let (credential, ttl) = (
            format!("{}/{scope}", self.access_key_id),
            ttl_secs.to_string(),
        );
        let query = canonical_query_string(&[
            ("X-Amz-Algorithm", ALGORITHM),
            ("X-Amz-Credential", &credential),
            ("X-Amz-Date", &amz_date),
            ("X-Amz-Expires", &ttl),
            ("X-Amz-SignedHeaders", "host"),
        ]);
        let uri = uri_encode(raw_path, false);
        let request = format!(
            "GET\n{uri}\n{query}\nhost:{}\n\nhost\nUNSIGNED-PAYLOAD",
            self.host
        );
        let signature = self.signature(&request, &amz_date, &scope);
        format!("{endpoint}{uri}?{query}&X-Amz-Signature={signature}")
    }

    /// `x-amz-date`, `x-amz-content-sha256` and `Authorization` for `method` on
    /// the raw path and raw query pairs, signing `host`, both `x-amz-*` and all
    /// of `headers` (which the caller must send as given).
    pub fn sign_headers(
        &self,
        method: &str,
        raw_path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        payload_sha256: &str,
        now: u64,
    ) -> Vec<(String, String)> {
        let (amz_date, scope) = self.scope(now);
        let base = [
            ("host", self.host),
            ("x-amz-content-sha256", payload_sha256),
            ("x-amz-date", &amz_date),
        ];
        let mut signed: Vec<(String, String)> = base
            .iter()
            .chain(headers)
            .map(|(k, v)| {
                (
                    k.trim().to_ascii_lowercase(),
                    v.split_whitespace().collect::<Vec<_>>().join(" "),
                )
            })
            .collect();
        signed.sort();
        let names = signed
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let mut request = format!(
            "{method}\n{}\n{}\n",
            uri_encode(raw_path, false),
            canonical_query_string(query)
        );
        for (k, v) in &signed {
            let _ = writeln!(request, "{k}:{v}");
        }
        let _ = write!(request, "\n{names}\n{payload_sha256}");
        let signature = self.signature(&request, &amz_date, &scope);
        let credential = format!("{}/{scope}", self.access_key_id);
        vec![
            ("x-amz-date".into(), amz_date),
            ("x-amz-content-sha256".into(), payload_sha256.into()),
            (
                "Authorization".into(),
                format!(
                    "{ALGORITHM} Credential={credential}, SignedHeaders={names}, Signature={signature}"
                ),
            ),
        ]
    }
}

/// Raw pairs URI-encoded once and sorted: the canonical query and the one sent.
pub fn canonical_query_string(params: &[(&str, &str)]) -> String {
    let mut pairs: Vec<_> = params
        .iter()
        .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Strict RFC-3986 percent encoding (encodes `/` when `encode_slash` is true).
pub fn uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || (b == b'/' && !encode_slash) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn hmac_sha256(key: &[u8], data: &str) -> [u8; 32] {
    let mut out = [0_u8; 32];
    out.copy_from_slice(
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes()).as_ref(),
    );
    out
}

/// `YYYYMMDDTHHMMSSZ`; its first 8 bytes are the date stamp.
fn format_utc(unix_secs: u64) -> String {
    let t = civil_from_epoch_secs(i64::try_from(unix_secs).unwrap_or(0));
    let (y, m, d, hh, mm, ss) = (t.year, t.month, t.day, t.hour, t.minute, t.second);
    format!("{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::EMPTY_SHA256;

    #[test]
    fn aws_reference_vectors_and_single_encoding() {
        let (aws, ts) = (
            SigV4 {
                host: "examplebucket.s3.amazonaws.com",
                region: "us-east-1",
                service: "s3",
                access_key_id: "AKIAIOSFODNN7EXAMPLE",
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            },
            1_369_353_600,
        );
        assert_eq!(format_utc(ts), "20130524T000000Z");
        assert_eq!(uri_encode("/a/b$c d+e", false), "/a/b%24c%20d%2Be");
        let url = aws.presign_url(
            "https://examplebucket.s3.amazonaws.com",
            "/test.txt",
            ts,
            86_400,
        );
        assert!(url.ends_with(
            "Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        ));
        for (path, query, headers, signature) in [
            (
                "/test.txt",
                &[][..],
                &[("Range", "bytes=0-9")][..],
                "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
            ),
            (
                "/",
                &[("prefix", "J"), ("max-keys", "2")][..],
                &[][..],
                "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7",
            ),
        ] {
            let auth = &aws.sign_headers("GET", path, query, headers, EMPTY_SHA256, ts)[2].1;
            assert!(auth.ends_with(&format!("Signature={signature}")), "{auth}");
        }
        assert_eq!(
            canonical_query_string(&[
                ("prefix", "a/b/"),
                ("list-type", "2"),
                ("continuation-token", "1/x y+t=")
            ]),
            "continuation-token=1%2Fx%20y%2Bt%3D&list-type=2&prefix=a%2Fb%2F"
        );
    }
}
