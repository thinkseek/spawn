use super::*;

#[test]
fn batch_get_response_enforces_entry_and_sum_payload_limits() {
    let digest = [0u8; 32];
    let mut one = BatchGetEncoder::new(1);
    one.push_found(&digest, &vec![0u8; CAS_MAX_OBJECT_BYTES + 1]);
    let error = decode_batch_get_response(&one.finish()).expect_err("oversized entry");
    assert!(matches!(
        error,
        Error::Body("cas_batch_get entry payload over 4 MiB")
    ));

    let payload = vec![0u8; CAS_MAX_OBJECT_BYTES];
    let mut many = BatchGetEncoder::new(5);
    for _ in 0..5 {
        many.push_found(&digest, &payload);
    }
    let error = decode_batch_get_response(&many.finish()).expect_err("oversized sum");
    assert!(matches!(
        error,
        Error::Body("cas_batch_get payload sum over 16 MiB")
    ));

    let mut small = BatchGetEncoder::new(2);
    small.push_found(&digest, b"ok");
    small.push_not_found(&digest);
    let records = decode_batch_get_response(&small.finish()).expect("small response");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].payload, b"ok");
    assert_eq!(records[1].status, CAS_BATCH_STATUS_NOT_FOUND);
}
