//! #381 contract: a failed turn is recorded as the structured
//! `turn.failed` fact parsed from the engine's transcript line
//! (`isApiErrorMessage`), which is the authoritative failure the recovery
//! and Observer read. The screen-tail `API Error` keyword classifier
//! ([`crate::screen::read_claude_screen`]) remains only a secondary screen
//! witness (for a relay outage that leaves no transcript fact); it is not
//! what declares the turn failed.

use super::rig::World;
use crate::event::{EventKind, GlobalPosition, Source};
use crate::port::EventLog;
use crate::screen::{ScreenState, read_claude_screen};

/// A Claude Code assistant line carrying the structured failed-turn record
/// (the same shape `crates/spawn-core/src/ingest/claude.rs` maps to
/// [`EventKind::TurnFailed`]).
fn api_error_line(uuid: &str, status: i64, kind: &str, text: &str) -> String {
    serde_json::json!({
        "type": "assistant",
        "uuid": uuid,
        "timestamp": "2099-01-01T00:00:00.000Z",
        "isApiErrorMessage": true,
        "apiErrorStatus": status,
        "error": kind,
        "message": {"content": [{"type": "text", "text": text}]}
    })
    .to_string()
        + "\n"
}

#[test]
fn a_structured_turn_failed_line_is_recorded_as_a_turn_failed_fact() {
    let mut world = World::new();
    world.engine_writes(&api_error_line(
        "tf-contract-1",
        529,
        "overloaded",
        "API Error: 529 Overloaded",
    ));
    world
        .bridge
        .poll()
        .expect("the pass that reads the failed-turn line succeeds");

    let records = world
        .store
        .read_global(GlobalPosition(0), 2_000)
        .expect("read the log");
    let failed = records
        .iter()
        .find_map(|record| match &record.event.kind {
            EventKind::TurnFailed {
                error,
                status,
                error_kind,
            } if record.event.source == Source::Claude => {
                Some((error.clone(), *status, error_kind.clone()))
            }
            _ => None,
        })
        .expect("the structured turn.failed event was appended from the transcript");
    assert_eq!(failed.1, Some(529));
    assert_eq!(failed.2.as_deref(), Some("overloaded"));
    assert!(
        failed.0.contains("529"),
        "the redacted? no: raw engine text kept: {failed:?}"
    );

    // The same failure rendered on the pane is still read as an Error screen
    // observation — the keyword heuristic is retained as a witness, but the
    // authoritative fact above is the structured event.
    let reading = read_claude_screen("API Error: 529 Overloaded\n\n❯ ");
    assert_eq!(reading.state, ScreenState::Error);
}

#[test]
fn the_screen_keyword_alone_is_not_a_turn_failed_event() {
    // A pane whose tail shows the API Error wording produces a ScreenObserved
    // Error state through the parser, but no `turn.failed` event exists unless
    // the transcript carried the structured line. This pins the migration
    // boundary: callers that need the failed-turn fact read the log event,
    // not the screen keyword.
    let reading = read_claude_screen(
        "✻ Working… (esc to interrupt)\nAPI Error: 401 OAuth token has expired\n\n❯ ",
    );
    assert_eq!(reading.state, ScreenState::Error);
    assert!(
        reading.evidence.contains("API Error"),
        "{}",
        reading.evidence
    );

    let world = World::new();
    let turn_failed = world
        .store
        .read_global(GlobalPosition(0), 2_000)
        .expect("read")
        .iter()
        .any(|record| matches!(record.event.kind, EventKind::TurnFailed { .. }));
    assert!(
        !turn_failed,
        "a screen-only error writes no structured turn.failed"
    );
}
