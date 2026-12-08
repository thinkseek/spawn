//! PostgreSQL contract tests for the owner's attention triage (#620,
//! `spawn_attention_triage`): the human login settles, snoozes and wakes in
//! one batch whose answer undoes it, the reader reads the same rows (every
//! page and refresh one truth), and no other login writes.

use spawn_core::port::StoreError;
use spawn_postgres::{
    ConnectOptions, PostgresStore, TriageMark, TriageSet, TriageTo, role_url_with_passfile,
};

mod common;
use common::{schema_url, store};

fn login_store(schema: &str, base: &str) -> PostgresStore {
    let url = role_url_with_passfile(&schema_url(schema), base, None).expect("role url");
    PostgresStore::connect_with_options(&url, &ConnectOptions::default()).expect("connect role")
}

fn set(target: &str, to: TriageTo) -> TriageSet {
    TriageSet {
        target: target.to_string(),
        to,
    }
}

#[test]
fn settle_snooze_wake_and_undo_are_one_truth_for_every_reader() {
    let (_owner, schema) = store("attention_triage_truth");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");

    let applied = human
        .human_attention_triage(&[
            set("a", TriageTo::Settled {}),
            set("b", TriageTo::Settled {}),
            set("c", TriageTo::Snoozed { for_ms: 3_600_000 }),
        ])
        .expect("triage");
    // Each target was active: the undo wakes each, in the batch's order.
    assert_eq!(
        applied.undo,
        vec![
            set("a", TriageTo::Active {}),
            set("b", TriageTo::Active {}),
            set("c", TriageTo::Active {}),
        ]
    );
    let read = reader.attention_triage().expect("reader reads");
    assert!(read.now_ms >= applied.now_ms);
    assert_eq!(read.marks.len(), 3);
    assert!(matches!(read.marks["a"], TriageMark::Settled { at_ms } if at_ms == applied.now_ms));
    assert!(matches!(
        read.marks["c"],
        TriageMark::Snoozed { at_ms, until_ms } if until_ms == at_ms + 3_600_000
    ));
    // A second reader (another page, a refresh) reads the very same rows.
    let other = login_store(&schema, "spawn_reader");
    assert_eq!(other.attention_triage().expect("reads").marks, read.marks);

    // Waking a settled one answers the undo that settles it again.
    let woken = human
        .human_attention_triage(&[set("a", TriageTo::Active {}), set("c", TriageTo::Active {})])
        .expect("wake");
    assert_eq!(woken.undo[0], set("a", TriageTo::Settled {}));
    assert!(
        matches!(woken.undo[1].to, TriageTo::Snoozed { for_ms } if for_ms > 0 && for_ms <= 3_600_000)
    );
    let marks = reader.attention_triage().expect("read").marks;
    assert_eq!(marks.keys().collect::<Vec<_>>(), vec!["b"]);

    // The undo is the same call again, idempotent: applied twice, one state.
    human.human_attention_triage(&woken.undo).expect("undo");
    human
        .human_attention_triage(&woken.undo)
        .expect("undo again");
    let marks = reader.attention_triage().expect("read").marks;
    assert_eq!(marks.keys().collect::<Vec<_>>(), vec!["a", "b", "c"]);
    assert!(matches!(marks["a"], TriageMark::Settled { .. }));
    assert!(matches!(marks["c"], TriageMark::Snoozed { .. }));
}

#[test]
fn only_the_human_login_triages_and_bad_entries_write_nothing() {
    let (_owner, schema) = store("attention_triage_guard");
    let human = login_store(&schema, "spawn_human");
    let reader = login_store(&schema, "spawn_reader");
    let supervisor = login_store(&schema, "spawn_supervisor");
    let batch = [set("a", TriageTo::Settled {})];
    for other in [&reader, &supervisor] {
        assert!(
            other.human_attention_triage(&batch).is_err(),
            "only the human login writes"
        );
    }
    assert!(
        supervisor.attention_triage().is_err(),
        "the supervisor reads no triage"
    );

    // A snooze out of bounds refuses the whole batch: the settle before it
    // in the same batch is rolled back too.
    let refused = human.human_attention_triage(&[
        set("a", TriageTo::Settled {}),
        set("b", TriageTo::Snoozed { for_ms: 0 }),
    ]);
    match refused {
        Err(StoreError::Backend(message)) => {
            assert!(message.contains("snooze"), "{message}");
        }
        other => panic!("refused, not {other:?}"),
    }
    assert!(reader.attention_triage().expect("read").marks.is_empty());
}
