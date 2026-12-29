use std::sync::atomic::AtomicBool;
use std::time::Instant;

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

#[test]
fn segment_write_locks_are_keyed_and_clean_up_after_release() {
    assert!(
        !SEGMENT_WRITE_LOCKS
            .lock()
            .unwrap()
            .contains_key("lock-test-a")
    );
    with_segment_write_lock("lock-test-a", || {
        assert!(
            SEGMENT_WRITE_LOCKS
                .lock()
                .unwrap()
                .contains_key("lock-test-a")
        );
    });
    assert!(
        !SEGMENT_WRITE_LOCKS
            .lock()
            .unwrap()
            .contains_key("lock-test-a")
    );

    let release = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let holder = {
        let release = Arc::clone(&release);
        std::thread::spawn(move || {
            with_segment_write_lock("lock-test-a", || {
                let _ = entered_tx.send(());
                while !release.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            });
        })
    };
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("holder entered");
    let started = Instant::now();
    with_segment_write_lock("lock-test-b", || {});
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "unrelated keys must not contend"
    );
    let second_started = Instant::now();
    let waiter = std::thread::spawn(move || with_segment_write_lock("lock-test-a", Instant::now));
    std::thread::sleep(std::time::Duration::from_millis(30));
    release.store(true, Ordering::Release);
    holder.join().unwrap();
    let acquired = waiter.join().unwrap();
    assert!(
        acquired.duration_since(second_started) >= std::time::Duration::from_millis(20),
        "same-key writes must serialize"
    );
    assert!(
        !SEGMENT_WRITE_LOCKS
            .lock()
            .unwrap()
            .contains_key("lock-test-a")
    );
    assert!(
        !SEGMENT_WRITE_LOCKS
            .lock()
            .unwrap()
            .contains_key("lock-test-b")
    );
}
