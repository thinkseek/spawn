use super::*;

#[test]
fn decode_grant_bytes_rejects_decoded_size_over_limit() {
    let over = "A".repeat(Limit::Grant.bytes().div_ceil(3) * 4);
    let error = decode_grant_bytes(&over).expect_err("decoded grant over 32 KiB");
    assert!(matches!(
        error,
        Error::TooLarge {
            limit: Limit::Grant,
            ..
        }
    ));
    let at_limit = crate::codec::b64u(&vec![0u8; Limit::Grant.bytes()]);
    let decoded = decode_grant_bytes(&at_limit).expect("at the limit fits");
    assert_eq!(decoded.len(), Limit::Grant.bytes());
}
