use super::{forwarded_is_plain_http, is_https_request, origin_names_host};
use tiny_http::{Header, TestRequest};

fn req(headers: &[(&str, &str)]) -> tiny_http::Request {
    let mut r =
        TestRequest::new().with_header(Header::from_bytes("Host", "spawn.example").unwrap());
    for (name, value) in headers {
        r = r.with_header(Header::from_bytes(*name, *value).unwrap());
    }
    r.into()
}

#[test]
fn audit60_https_detection_and_origin_scheme_fail_closed() {
    assert!(!is_https_request(&req(&[])));
    assert!(is_https_request(&req(&[("X-Forwarded-Proto", "https")])));
    assert!(!is_https_request(&req(&[("X-Forwarded-Proto", "http")])));
    for bad in ["ftp", "", "https, ftp", "unknown"] {
        assert!(
            !is_https_request(&req(&[("X-Forwarded-Proto", bad)])),
            "invalid proto must fail closed: {bad:?}"
        );
    }
    assert!(!is_https_request(&req(&[("Forwarded", "proto=ftp")])));
    assert!(!is_https_request(&req(&[("Forwarded", "bad syntax")])));
    assert!(!is_https_request(&req(&[(
        "Forwarded",
        "for=\"unterminated"
    )])));
    assert!(is_https_request(&req(&[(
        "Forwarded",
        "for=1.2.3.4;proto=https"
    )])));
    assert!(!is_https_request(&req(&[("Forwarded", "proto=http")])));
    assert!(!is_https_request(&req(&[
        ("X-Forwarded-Proto", "https"),
        ("Forwarded", "proto=ftp")
    ])));

    assert!(!forwarded_is_plain_http("proto=ftp"));
    assert!(!forwarded_is_plain_http("bad syntax"));
    assert!(forwarded_is_plain_http("proto=http"));
    assert!(!forwarded_is_plain_http("for=1.2.3.4;proto=\"https\""));

    assert!(!origin_names_host(
        Some("spawn.example"),
        Some("https://spawn.example"),
        false
    ));
    assert!(origin_names_host(
        Some("spawn.example"),
        Some("http://spawn.example"),
        false
    ));
    assert!(origin_names_host(
        Some("spawn.example"),
        Some("https://spawn.example"),
        true
    ));
    assert!(!origin_names_host(
        Some("spawn.example"),
        Some("http://spawn.example"),
        true
    ));
}
