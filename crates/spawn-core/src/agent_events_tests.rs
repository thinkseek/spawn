use super::*;

fn fused(
    key: &str,
    timestamp_ms: Option<i64>,
    origin: EventOrigin,
    kind: FusedEventKind,
) -> FusedAgentEvent {
    FusedAgentEvent {
        canonical_key: key.to_string(),
        timestamp_ms,
        fidelity: if origin == EventOrigin::HerdrPty {
            EventFidelity::ScreenOnly
        } else {
            EventFidelity::SessionEnriched
        },
        origins: BTreeSet::from([origin]),
        kind,
        session_id: None,
        terminal_address: Some("t1".to_string()),
    }
}

fn transient(key: &str) -> FusedAgentEvent {
    fused(
        key,
        None,
        EventOrigin::HerdrPty,
        FusedEventKind::ProcessState {
            status: "working".to_string(),
            rule: None,
        },
    )
}

fn durable(key: &str, timestamp_ms: i64) -> FusedAgentEvent {
    fused(
        key,
        Some(timestamp_ms),
        EventOrigin::NativeSession,
        FusedEventKind::TurnStarted { turn_id: None },
    )
}

#[test]
fn slice_after_key_preserves_transient_events_after_cursor() {
    let events = fuse_all_agent_events(
        vec![transient("screen:1:state:working")],
        vec![durable("native:a", 100), durable("native:b", 200)],
        Vec::new(),
    );
    let (after_a, latest, truncated, reset) =
        slice_events_after_key(events.clone(), Some("native:a"), 10);
    assert_eq!(latest.as_deref(), Some("native:b"));
    assert!(!truncated);
    assert!(!reset);
    assert_eq!(
        after_a
            .iter()
            .map(|ev| ev.canonical_key.as_str())
            .collect::<Vec<_>>(),
        vec!["native:b", "screen:1:state:working"]
    );

    let (after_b, _, _, reset) = slice_events_after_key(events, Some("native:b"), 10);
    assert!(!reset);
    assert_eq!(
        after_b
            .iter()
            .map(|ev| ev.canonical_key.as_str())
            .collect::<Vec<_>>(),
        vec!["screen:1:state:working"]
    );
}

#[test]
fn slice_after_key_keeps_original_order_and_resets_unknown_cursor() {
    let events = vec![
        durable("native:a", 100),
        transient("screen:1:t"),
        durable("native:b", 200),
    ];
    let (out, _, _, reset) = slice_events_after_key(events.clone(), Some("native:a"), 10);
    assert!(!reset);
    assert_eq!(
        out.iter()
            .map(|ev| ev.canonical_key.as_str())
            .collect::<Vec<_>>(),
        vec!["screen:1:t", "native:b"]
    );
    let (all, _, _, reset) = slice_events_after_key(events, Some("missing"), 10);
    assert!(reset);
    assert_eq!(all.len(), 3);
}
