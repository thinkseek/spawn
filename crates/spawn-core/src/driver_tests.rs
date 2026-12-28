use super::*;

#[test]
fn reported_plain_session_handles_byte_expanding_unicode_lowercase() {
    let needles = &["session id:"];
    assert_eq!(reported_plain_session("İ session id:abc", needles), None);
    assert_eq!(
        reported_plain_session("İ session id:abc-12345", needles),
        Some("abc-12345".to_string())
    );
    assert_eq!(reported_plain_session("İ session id:中", needles), None);
}
