use super::*;

#[test]
fn refused_cleanup_only_for_verified_definitive_refusals() {
    assert!(refused_cleanup_allowed(
        true,
        &Answer::Refuse(Refusal::BadRequest)
    ));
    assert!(refused_cleanup_allowed(
        true,
        &Answer::Refuse(Refusal::TooLarge)
    ));
    assert!(!refused_cleanup_allowed(
        false,
        &Answer::Refuse(Refusal::BadRequest)
    ));
    for ambiguous in [
        Refusal::Unavailable,
        Refusal::BadSignature,
        Refusal::RateLimited,
        Refusal::ClockSkew,
    ] {
        assert!(!refused_cleanup_allowed(true, &Answer::Refuse(ambiguous)));
    }
    assert!(!refused_cleanup_allowed(true, &Answer::Busy("pool_busy")));
    assert!(!refused_cleanup_allowed(true, &Answer::NotFound));
}
