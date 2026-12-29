use super::*;
use std::path::Path;

#[test]
fn curl_config_matches_signed_method_for_head_put_delete() {
    let creds = S3Credentials::from_parts("AK", "SK").unwrap();
    let s3 = S3Offload::new_for_loopback_test(
        "http://127.0.0.1:9999",
        "test-bucket",
        1,
        creds,
        std::env::temp_dir(),
    )
    .unwrap();
    let raw_path = "/test-bucket/raw-sessions/v1/n252/claude/ab/ab.srw1";
    let url = format!("http://127.0.0.1:9999{}", uri_encode(raw_path, false));
    let cfg = |method: &str, upload: Option<&Path>| {
        let headers =
            s3.signer()
                .sign_headers(method, raw_path, &[], &[], EMPTY_SHA256, 1_700_000_000);
        s3.build_curl_config(method, &url, upload, &headers)
            .unwrap()
    };
    let head = cfg("HEAD", None);
    assert!(head.contains("\nhead\n"), "{}", head.as_str());
    assert!(!head.contains("request = \"DELETE\""), "{}", head.as_str());
    let delete = cfg("DELETE", None);
    assert!(
        delete.contains("\nrequest = \"DELETE\"\n"),
        "{}",
        delete.as_str()
    );
    assert!(!delete.contains("\nhead\n"), "{}", delete.as_str());
    let put = cfg("PUT", Some(Path::new("/tmp/segment.srw1")));
    assert!(put.contains("\nrequest = \"PUT\"\n"), "{}", put.as_str());
    assert!(
        put.contains("upload-file = \"/tmp/segment.srw1\""),
        "{}",
        put.as_str()
    );
    assert!(s3.build_curl_config("PATCH", &url, None, &[]).is_err());
    assert!(
        s3.build_curl_config("DELETE", &url, Some(Path::new("/tmp/x")), &[])
            .is_err()
    );
}
