use super::*;
use crate::coord::RepoPath;

fn text<const N: usize>(value: &str) -> Text<N> {
    Text::new(value).expect("valid bounded text")
}

fn file(path: &str, mode: LeaseMode) -> FileLockLease {
    FileLockLease {
        path: LeasePath::File(RepoPath::new(path).expect("valid repo path")),
        mode,
    }
}

fn dir(path: &str, mode: LeaseMode) -> FileLockLease {
    FileLockLease {
        path: LeasePath::Dir(RepoPath::new(path).expect("valid repo path")),
        mode,
    }
}

fn root_lineage() -> Lineage {
    Lineage::Root {
        resident_id: text("resident-1"),
    }
}

fn subtask_lineage(depth: u8) -> Lineage {
    Lineage::SubTask {
        parent_task_id: 41,
        root_resident_id: text("resident-1"),
        depth,
        split_round: 3,
    }
}

fn child(title: &str, leases: Vec<FileLockLease>) -> SubTaskProposal {
    SubTaskProposal {
        title: text(title),
        brief: text(&format!("brief for {title}")),
        leases,
    }
}

fn file_child(path: &str, mode: LeaseMode) -> SubTaskProposal {
    child("child", vec![file(path, mode)])
}

fn proposal(children: Vec<SubTaskProposal>) -> SplitProposal {
    SplitProposal {
        estimated_cost_usd: 1.0,
        children,
    }
}

fn distinct_children(count: usize, mode: LeaseMode) -> Vec<SubTaskProposal> {
    (0..count)
        .map(|index| {
            child(
                &format!("child-{index}"),
                vec![file(&format!("src/f{index}.rs"), mode)],
            )
        })
        .collect()
}

fn context() -> FissionContext {
    FissionContext {
        lineage: root_lineage(),
        parent_commit_message: "implement the task\n\nbody".to_owned(),
        parent_leases: vec![dir("src", LeaseMode::Exclusive)],
        active_sibling_leases: Vec::new(),
        active_subtasks_for_resident: 0,
        daily_budget_usd: 100.0,
        daily_spend_usd: 10.0,
    }
}

fn admit_ok(ctx: &FissionContext, proposal: &SplitProposal) -> AdmittedSplit {
    admit_split(ctx, proposal)
        .unwrap_or_else(|rejection| panic!("expected admission: {rejection:?}"))
}

#[test]
fn lineage_reports_depth_and_the_shared_root_resident() {
    let root = root_lineage();
    assert_eq!(root.depth(), 0);
    assert_eq!(root.root_resident_id().as_str(), "resident-1");

    let subtask = subtask_lineage(2);
    assert_eq!(subtask.depth(), 2);
    assert_eq!(subtask.root_resident_id(), root.root_resident_id());
}

#[test]
fn lineage_serde_round_trips_and_rejects_unknown_fields() {
    for lineage in [root_lineage(), subtask_lineage(2)] {
        let encoded = serde_json::to_string(&lineage).expect("serialize lineage");
        let decoded: Lineage = serde_json::from_str(&encoded).expect("deserialize lineage");
        assert_eq!(decoded, lineage);
    }

    let mut root = serde_json::to_value(root_lineage()).expect("root value");
    assert_eq!(root["kind"], "root");
    root["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<Lineage>(root).is_err());

    let mut subtask = serde_json::to_value(subtask_lineage(1)).expect("subtask value");
    assert_eq!(subtask["kind"], "sub_task");
    subtask["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<Lineage>(subtask).is_err());
}

#[test]
fn trailer_matching_requires_column_zero_and_never_matches_folded_or_prose() {
    for message in [
        "Spawn-Remote-Merge: conflicted because more work is needed",
        "prefix Spawn-Remote-Merge: conflicted",
        "see the marker (Spawn-Remote-Merge: conflicted) in prose",
        "not-a-trailer:Spawn-Remote-Merge: conflicted",
        &format!("subject\n  {CONFLICT_TRAILER}  \n"),
        &format!("Details: example\n {CONFLICT_TRAILER}\n"),
        &format!("subject\n\t{CONFLICT_TRAILER}\n"),
    ] {
        assert!(
            !has_conflict_trailer(message),
            "must not treat folded/prose lines as a trailer: {message:?}"
        );
    }

    for message in [
        CONFLICT_TRAILER,
        &format!("subject\n\n{CONFLICT_TRAILER}\n"),
        &format!("subject\n{CONFLICT_TRAILER}  \n"),
        &format!("subject\r\n{CONFLICT_TRAILER}\r\n"),
    ] {
        assert!(
            has_conflict_trailer(message),
            "must recognize exact column-zero trailer line: {message:?}"
        );
    }

    let proposal = proposal(distinct_children(1, LeaseMode::Shared));
    let mut ctx = context();
    ctx.parent_commit_message = format!("subject\nprose: {CONFLICT_TRAILER}\n");
    assert_eq!(admit_ok(&ctx, &proposal).next_depth, 1);

    ctx.parent_commit_message = format!("Details: example\n {CONFLICT_TRAILER}\n");
    assert_eq!(admit_ok(&ctx, &proposal).next_depth, 1);

    ctx.parent_commit_message = format!("subject\n\n{CONFLICT_TRAILER}\n");
    assert!(matches!(
        admit_split(&ctx, &proposal),
        Err(SplitRejection::ParentMergeConflicted)
    ));
}

#[test]
fn depth_limit_checked_add_handles_the_boundary_and_overflow() {
    let proposal = proposal(distinct_children(1, LeaseMode::Shared));

    let mut ctx = context();
    assert_eq!(admit_ok(&ctx, &proposal).next_depth, 1);

    ctx.lineage = subtask_lineage(1);
    assert_eq!(admit_ok(&ctx, &proposal).next_depth, 2);

    ctx.lineage = subtask_lineage(MAX_FISSION_DEPTH);
    assert!(matches!(
        admit_split(&ctx, &proposal),
        Err(SplitRejection::DepthLimitExceeded {
            current_depth: 2,
            max_depth: 2
        })
    ));

    ctx.lineage = subtask_lineage(u8::MAX);
    assert!(matches!(
        admit_split(&ctx, &proposal),
        Err(SplitRejection::DepthLimitExceeded {
            current_depth: 255,
            max_depth: 2
        })
    ));
}

#[test]
fn child_count_enforces_both_endpoints() {
    let mut ctx = context();

    let empty = proposal(Vec::new());
    assert!(matches!(
        admit_split(&ctx, &empty),
        Err(SplitRejection::ChildCountOutOfRange {
            count: 0,
            min: 1,
            max: 4
        })
    ));

    let five = proposal(distinct_children(5, LeaseMode::Shared));
    assert!(matches!(
        admit_split(&ctx, &five),
        Err(SplitRejection::ChildCountOutOfRange {
            count: 5,
            min: 1,
            max: 4
        })
    ));

    for count in 1..=MAX_CHILDREN_PER_SPLIT {
        let proposal = proposal(distinct_children(count, LeaseMode::Shared));
        assert_eq!(admit_ok(&ctx, &proposal).children.len(), count);
    }

    ctx.active_subtasks_for_resident = 8;
    let one = proposal(distinct_children(1, LeaseMode::Shared));
    assert!(matches!(
        admit_split(&ctx, &one),
        Err(SplitRejection::ResidentSubtaskCapExceeded {
            active: 8,
            requested: 1,
            max: 8
        })
    ));
}

#[test]
fn resident_active_subtask_cap_is_checked_without_overflow() {
    let mut ctx = context();

    ctx.active_subtasks_for_resident = 7;
    let one = proposal(distinct_children(1, LeaseMode::Shared));
    admit_ok(&ctx, &one);

    ctx.active_subtasks_for_resident = 6;
    let two = proposal(distinct_children(2, LeaseMode::Shared));
    admit_ok(&ctx, &two);

    ctx.active_subtasks_for_resident = 7;
    assert!(matches!(
        admit_split(&ctx, &two),
        Err(SplitRejection::ResidentSubtaskCapExceeded {
            active: 7,
            requested: 2,
            max: 8
        })
    ));

    ctx.active_subtasks_for_resident = usize::MAX;
    assert!(matches!(
        admit_split(&ctx, &one),
        Err(SplitRejection::ResidentSubtaskCapExceeded {
            active: usize::MAX,
            requested: 1,
            max: 8
        })
    ));
}

#[test]
fn lease_subset_mode_matrix() {
    for (child_mode, parent_mode, expected) in [
        (LeaseMode::Shared, LeaseMode::Shared, true),
        (LeaseMode::Shared, LeaseMode::Exclusive, true),
        (LeaseMode::Exclusive, LeaseMode::Shared, false),
        (LeaseMode::Exclusive, LeaseMode::Exclusive, true),
    ] {
        let child = file("src/a.rs", child_mode);
        let parent = file("src/a.rs", parent_mode);
        assert_eq!(
            lease_subset_of(&child, &parent),
            expected,
            "child {child_mode:?} under parent {parent_mode:?}"
        );
    }
}

#[test]
fn lease_subset_path_matrix_distinguishes_files_and_directories() {
    let exclusive_dir = dir("src", LeaseMode::Exclusive);
    assert!(lease_subset_of(
        &file("src/a.rs", LeaseMode::Exclusive),
        &exclusive_dir
    ));
    assert!(lease_subset_of(
        &dir("src/sub", LeaseMode::Exclusive),
        &exclusive_dir
    ));
    assert!(lease_subset_of(
        &dir("src", LeaseMode::Shared),
        &exclusive_dir
    ));
    assert!(!lease_subset_of(
        &file("src-other/a.rs", LeaseMode::Shared),
        &exclusive_dir
    ));
    assert!(!lease_subset_of(
        &file("src2/a.rs", LeaseMode::Shared),
        &exclusive_dir
    ));

    let exclusive_file = file("src/a.rs", LeaseMode::Exclusive);
    assert!(lease_subset_of(
        &file("src/a.rs", LeaseMode::Shared),
        &exclusive_file
    ));
    assert!(!lease_subset_of(
        &dir("src/a.rs", LeaseMode::Shared),
        &exclusive_file
    ));
    assert!(!lease_subset_of(
        &dir("src/a.rs/sub", LeaseMode::Shared),
        &exclusive_file
    ));

    let shared_dir = dir("src", LeaseMode::Shared);
    assert!(lease_subset_of(
        &file("src/a.rs", LeaseMode::Shared),
        &shared_dir
    ));
    assert!(!lease_subset_of(
        &file("src/a.rs", LeaseMode::Exclusive),
        &shared_dir
    ));

    let shared_file = file("src/a.rs", LeaseMode::Shared);
    assert!(lease_subset_of(
        &file("src/a.rs", LeaseMode::Shared),
        &shared_file
    ));
    assert!(!lease_subset_of(
        &file("src/a.rs", LeaseMode::Exclusive),
        &shared_file
    ));
}

#[test]
fn containment_rejects_empty_outside_and_too_strong_child_leases() {
    let mut ctx = context();

    let empty = proposal(vec![child("empty", Vec::new())]);
    assert!(matches!(
        admit_split(&ctx, &empty),
        Err(SplitRejection::EmptyChildLeases { child: 0 })
    ));

    let outside = proposal(vec![
        file_child("src/a.rs", LeaseMode::Shared),
        file_child("docs/guide.md", LeaseMode::Shared),
    ]);
    assert!(matches!(
        admit_split(&ctx, &outside),
        Err(SplitRejection::UncoveredChildLease { child: 1, .. })
    ));

    let exclusive_under_shared = proposal(vec![file_child("src/a.rs", LeaseMode::Exclusive)]);
    ctx.parent_leases = vec![dir("src", LeaseMode::Shared)];
    assert!(matches!(
        admit_split(&ctx, &exclusive_under_shared),
        Err(SplitRejection::UncoveredChildLease { child: 0, .. })
    ));

    let dir_under_file = proposal(vec![child(
        "directory",
        vec![dir("src/a.rs", LeaseMode::Shared)],
    )]);
    ctx.parent_leases = vec![file("src/a.rs", LeaseMode::Exclusive)];
    assert!(matches!(
        admit_split(&ctx, &dir_under_file),
        Err(SplitRejection::UncoveredChildLease { child: 0, .. })
    ));

    ctx.parent_leases.clear();
    let inside = proposal(vec![file_child("src/a.rs", LeaseMode::Shared)]);
    assert!(matches!(
        admit_split(&ctx, &inside),
        Err(SplitRejection::UncoveredChildLease { child: 0, .. })
    ));
}

#[test]
fn containment_can_use_any_compatible_parent_lease() {
    let mut ctx = context();
    ctx.parent_leases = vec![
        dir("docs", LeaseMode::Shared),
        dir("src", LeaseMode::Exclusive),
    ];
    let proposal = proposal(vec![
        file_child("docs/a.md", LeaseMode::Shared),
        file_child("src/a.rs", LeaseMode::Exclusive),
    ]);
    admit_ok(&ctx, &proposal);
}

#[test]
fn cross_child_disjointness_matches_lease_conflict() {
    let ctx = context();

    let exclusive_same_file = proposal(vec![
        file_child("src/a.rs", LeaseMode::Exclusive),
        file_child("src/a.rs", LeaseMode::Exclusive),
    ]);
    assert!(matches!(
        admit_split(&ctx, &exclusive_same_file),
        Err(SplitRejection::CrossChildLeaseConflict {
            left_child: 0,
            right_child: 1,
            ..
        })
    ));

    let shared_same_file = proposal(vec![
        file_child("src/a.rs", LeaseMode::Shared),
        file_child("src/a.rs", LeaseMode::Shared),
    ]);
    admit_ok(&ctx, &shared_same_file);

    let shared_then_exclusive = proposal(vec![
        file_child("src/a.rs", LeaseMode::Shared),
        file_child("src/a.rs", LeaseMode::Exclusive),
    ]);
    assert!(matches!(
        admit_split(&ctx, &shared_then_exclusive),
        Err(SplitRejection::CrossChildLeaseConflict { .. })
    ));

    let distinct = proposal(distinct_children(4, LeaseMode::Exclusive));
    let admitted = admit_ok(&ctx, &distinct);
    assert_eq!(admitted.children.len(), 4);
}

#[test]
fn nested_cross_child_directory_and_file_conflict() {
    let ctx = context();
    let nested = proposal(vec![
        child("dir", vec![dir("src", LeaseMode::Exclusive)]),
        file_child("src/a.rs", LeaseMode::Exclusive),
    ]);
    assert!(matches!(
        admit_split(&ctx, &nested),
        Err(SplitRejection::CrossChildLeaseConflict {
            left_child: 0,
            right_child: 1,
            ..
        })
    ));
}

#[test]
fn leases_within_one_child_are_not_cross_child_conflicts() {
    let ctx = context();
    let proposal = proposal(vec![child(
        "same child",
        vec![
            file("src/a.rs", LeaseMode::Exclusive),
            file("src/a.rs", LeaseMode::Exclusive),
        ],
    )]);
    admit_ok(&ctx, &proposal);
}

#[test]
fn active_sibling_disjointness_allows_shared_shared_only() {
    let mut ctx = context();
    let shared_proposal = proposal(vec![
        file_child("src/a.rs", LeaseMode::Shared),
        file_child("src/b.rs", LeaseMode::Shared),
    ]);

    ctx.active_sibling_leases = vec![file("src/b.rs", LeaseMode::Shared)];
    admit_ok(&ctx, &shared_proposal);

    ctx.active_sibling_leases = vec![file("src/b.rs", LeaseMode::Exclusive)];
    assert!(matches!(
        admit_split(&ctx, &shared_proposal),
        Err(SplitRejection::ActiveSiblingLeaseConflict { child: 1, .. })
    ));

    let exclusive_child = proposal(vec![file_child("src/a.rs", LeaseMode::Exclusive)]);
    ctx.active_sibling_leases = vec![file("src/a.rs", LeaseMode::Shared)];
    assert!(matches!(
        admit_split(&ctx, &exclusive_child),
        Err(SplitRejection::ActiveSiblingLeaseConflict { child: 0, .. })
    ));

    ctx.active_sibling_leases = vec![dir("src", LeaseMode::Exclusive)];
    assert!(matches!(
        admit_split(&ctx, &exclusive_child),
        Err(SplitRejection::ActiveSiblingLeaseConflict { .. })
    ));
}

#[test]
fn budget_accepts_exact_equality_and_rejects_over_budget() {
    let mut ctx = context();
    ctx.daily_budget_usd = 11.0;
    ctx.daily_spend_usd = 10.0;
    let proposal = proposal(distinct_children(1, LeaseMode::Shared));
    let admitted = admit_ok(&ctx, &proposal);
    assert_eq!(admitted.next_depth, 1);
    assert_eq!(
        admitted.estimated_cost_usd.to_bits(),
        proposal.estimated_cost_usd.to_bits()
    );
    assert_eq!(
        admitted.projected_daily_spend_usd.to_bits(),
        11.0_f64.to_bits()
    );
    assert_eq!(admitted.children, proposal.children);

    ctx.daily_budget_usd = 10.0;
    assert!(matches!(
        admit_split(&ctx, &proposal),
        Err(SplitRejection::BudgetExceeded { .. })
    ));
}

#[test]
fn budget_rejects_zero_and_negative_amounts() {
    let mut ctx = context();
    let proposal = proposal(distinct_children(1, LeaseMode::Shared));

    ctx.daily_budget_usd = 0.0;
    assert!(matches!(
        admit_split(&ctx, &proposal),
        Err(SplitRejection::DailyBudgetNotPositive { .. })
    ));

    for budget in [-0.0, -1.0] {
        ctx.daily_budget_usd = budget;
        assert!(matches!(
            admit_split(&ctx, &proposal),
            Err(SplitRejection::NegativeBudget {
                field: BudgetField::DailyBudget
            })
        ));
    }

    let mut ctx = context();
    ctx.daily_spend_usd = -0.01;
    assert!(matches!(
        admit_split(&ctx, &proposal),
        Err(SplitRejection::NegativeBudget {
            field: BudgetField::DailySpend
        })
    ));

    let negative_cost = SplitProposal {
        estimated_cost_usd: -0.01,
        ..proposal.clone()
    };
    assert!(matches!(
        admit_split(&context(), &negative_cost),
        Err(SplitRejection::NegativeBudget {
            field: BudgetField::EstimatedCost
        })
    ));
}

/// #489: the `DailyBudgetNotPositive` doc must match the actual classification
/// at the IEEE-754 boundaries. Negative zero is sign-negative and is rejected
/// by the earlier sign pass as `NegativeBudget`; positive zero is the
/// `DailyBudgetNotPositive` arm. The largest finite budget and the smallest
/// positive subnormal (`f64::from_bits(1)`) are both strictly positive and
/// must be admitted (with zero spend/estimate for the subnormal so the
/// budget-exceeded fold does not dominate).
#[test]
fn budget_extreme_boundaries_and_negative_zero_classification() {
    let proposal = proposal(distinct_children(1, LeaseMode::Shared));

    // Positive zero reaches DailyBudgetNotPositive and carries the value.
    let mut zero_ctx = context();
    zero_ctx.daily_budget_usd = 0.0;
    assert!(matches!(
        admit_split(&zero_ctx, &proposal),
        Err(SplitRejection::DailyBudgetNotPositive { budget_usd })
            if budget_usd.to_bits() == 0.0_f64.to_bits()
    ));

    // Negative zero is caught by the sign pass FIRST as NegativeBudget, not
    // as DailyBudgetNotPositive (the doc used to claim `-0.0` belonged here).
    let mut neg_zero_ctx = context();
    neg_zero_ctx.daily_budget_usd = -0.0;
    assert!(matches!(
        admit_split(&neg_zero_ctx, &proposal),
        Err(SplitRejection::NegativeBudget {
            field: BudgetField::DailyBudget
        })
    ));

    // f64::MAX is a finite, strictly positive budget: a normal small spend
    // and estimate fit, so admission succeeds (the overflow-exceeded path is
    // covered separately by budget_addition_overflow_is_an_exceeded_budget).
    let mut max_ctx = context();
    max_ctx.daily_budget_usd = f64::MAX;
    let admitted = admit_ok(&max_ctx, &proposal);
    assert_eq!(admitted.next_depth, 1);

    // The smallest positive subnormal is > +0.0 and not sign-negative, so it
    // is a valid (tiny) budget when spend and estimate are both zero.
    let subnormal = f64::from_bits(1);
    assert!(subnormal > 0.0 && subnormal.is_sign_positive() && subnormal.is_finite());
    let mut tiny_ctx = context();
    tiny_ctx.daily_budget_usd = subnormal;
    tiny_ctx.daily_spend_usd = 0.0;
    let zero_cost = SplitProposal {
        estimated_cost_usd: 0.0,
        ..proposal
    };
    let admitted = admit_ok(&tiny_ctx, &zero_cost);
    assert_eq!(
        admitted.projected_daily_spend_usd.to_bits(),
        0.0_f64.to_bits()
    );

    // The same subnormal budget with any normal positive spend exceeds it
    // via the exact comparison (1.0 is far larger than the smallest subnormal).
    let mut tiny_spend_ctx = context();
    tiny_spend_ctx.daily_budget_usd = subnormal;
    tiny_spend_ctx.daily_spend_usd = 1.0;
    assert!(matches!(
        admit_split(&tiny_spend_ctx, &zero_cost),
        Err(SplitRejection::BudgetExceeded { .. })
    ));
}

/// #489 R2 (Grok verification): the exact extreme triple — budget and spend
/// both `f64::MAX`, estimated cost the smallest positive subnormal
/// (`f64::from_bits(1)`) — must still be rejected as `BudgetExceeded`.
/// The rounded sum `f64::MAX + subnormal` rounds back to `f64::MAX`, so a
/// plain `sum > budget` comparison would miss the overage; Knuth's TwoSum
/// error transformation in `exact_sum_exceeds` recovers the positive
/// rounding error and flags it. This pins the subnormal-at-MAX boundary the
/// R1 `f64::MAX`/`from_bits(1)` cases did not combine.
#[test]
fn budget_max_spend_plus_smallest_subnormal_estimate_is_exceeded_exactly() {
    let subnormal = f64::from_bits(1);
    // The IEEE-754 rounding the contract relies on: MAX + 2^-1074 == MAX.
    assert_eq!((f64::MAX + subnormal).to_bits(), f64::MAX.to_bits());
    assert!(subnormal > 0.0 && subnormal.is_sign_positive() && subnormal.is_finite());

    let mut ctx = context();
    ctx.daily_budget_usd = f64::MAX;
    ctx.daily_spend_usd = f64::MAX;
    let proposal = SplitProposal {
        estimated_cost_usd: subnormal,
        ..proposal(distinct_children(1, LeaseMode::Shared))
    };
    assert!(matches!(
        admit_split(&ctx, &proposal),
        Err(SplitRejection::BudgetExceeded { .. })
    ));
}

#[test]
fn every_non_finite_budget_value_fails_closed() {
    let proposal = proposal(distinct_children(1, LeaseMode::Shared));

    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut ctx = context();
        ctx.daily_budget_usd = invalid;
        assert!(matches!(
            admit_split(&ctx, &proposal),
            Err(SplitRejection::NonFiniteBudget {
                field: BudgetField::DailyBudget
            })
        ));

        let mut ctx = context();
        ctx.daily_spend_usd = invalid;
        assert!(matches!(
            admit_split(&ctx, &proposal),
            Err(SplitRejection::NonFiniteBudget {
                field: BudgetField::DailySpend
            })
        ));

        let invalid_cost = SplitProposal {
            estimated_cost_usd: invalid,
            ..proposal.clone()
        };
        assert!(matches!(
            admit_split(&context(), &invalid_cost),
            Err(SplitRejection::NonFiniteBudget {
                field: BudgetField::EstimatedCost
            })
        ));
    }
}

#[test]
fn budget_exact_sum_rejects_rounding_overage_and_negative_zero() {
    let mut ctx = context();
    ctx.daily_budget_usd = 1.0;
    ctx.daily_spend_usd = 0.5;

    let rounding_overage = SplitProposal {
        estimated_cost_usd: 0.500_000_000_000_000_1,
        ..proposal(distinct_children(1, LeaseMode::Shared))
    };
    assert_eq!(
        (ctx.daily_spend_usd + rounding_overage.estimated_cost_usd).to_bits(),
        ctx.daily_budget_usd.to_bits()
    );
    assert!(matches!(
        admit_split(&ctx, &rounding_overage),
        Err(SplitRejection::BudgetExceeded { .. })
    ));

    let exact_fit = SplitProposal {
        estimated_cost_usd: 0.5,
        ..rounding_overage
    };
    admit_ok(&ctx, &exact_fit);

    let subnormal_overage = SplitProposal {
        estimated_cost_usd: f64::from_bits(1),
        ..exact_fit
    };
    ctx.daily_spend_usd = 1.0;
    assert!(matches!(
        admit_split(&ctx, &subnormal_overage),
        Err(SplitRejection::BudgetExceeded { .. })
    ));

    for (budget, spend, est, field) in [
        (-0.0_f64, 0.0_f64, 0.0_f64, BudgetField::DailyBudget),
        (1.0_f64, -0.0_f64, 0.0_f64, BudgetField::DailySpend),
        (1.0_f64, 0.0_f64, -0.0_f64, BudgetField::EstimatedCost),
    ] {
        let mut neg_ctx = context();
        neg_ctx.daily_budget_usd = budget;
        neg_ctx.daily_spend_usd = spend;
        let p = SplitProposal {
            estimated_cost_usd: est,
            ..subnormal_overage.clone()
        };
        assert_eq!(
            admit_split(&neg_ctx, &p),
            Err(SplitRejection::NegativeBudget { field })
        );
    }

    for neg_zero_raw in [
        r#"{"estimated_cost_usd":-0.0,"children":[{"title":"a","brief":"b","leases":[{"path":{"file":"src/a.rs"},"mode":"shared"}]}]}"#,
        r#"{"estimated_cost_usd":-1e-400,"children":[{"title":"a","brief":"b","leases":[{"path":{"file":"src/a.rs"},"mode":"shared"}]}]}"#,
    ] {
        assert_eq!(
            parse_split_json(neg_zero_raw),
            Err(SplitError::InvalidEstimatedCost),
            "must reject negative zero wire payload {neg_zero_raw}"
        );
    }
}

#[test]
fn budget_addition_overflow_is_an_exceeded_budget_not_a_panic() {
    let mut ctx = context();
    ctx.daily_budget_usd = f64::MAX;
    ctx.daily_spend_usd = f64::MAX;
    let expensive = SplitProposal {
        estimated_cost_usd: f64::MAX,
        ..proposal(distinct_children(1, LeaseMode::Shared))
    };
    assert!(matches!(
        admit_split(&ctx, &expensive),
        Err(SplitRejection::BudgetExceeded { .. })
    ));
}

#[test]
fn parser_accepts_a_strict_valid_proposal_and_round_trips_it() {
    let original = proposal(vec![
        file_child("src/a.rs", LeaseMode::Shared),
        child("second", vec![dir("src/docs", LeaseMode::Exclusive)]),
    ]);
    let raw = serde_json::to_string(&original).expect("serialize proposal");
    let parsed = parse_split_json(&raw).expect("parse proposal");
    assert_eq!(parsed.children, original.children);
    assert_eq!(
        parsed.estimated_cost_usd.to_bits(),
        original.estimated_cost_usd.to_bits()
    );

    let zero_cost = SplitProposal {
        estimated_cost_usd: 0.0,
        ..original
    };
    let raw = serde_json::to_string(&zero_cost).expect("serialize zero cost");
    assert!(parse_split_json(&raw).is_ok());
}

#[test]
fn parser_rejects_empty_children_empty_leases_and_negative_cost() {
    let empty_children = r#"{"estimated_cost_usd":1.0,"children":[]}"#;
    assert_eq!(
        parse_split_json(empty_children),
        Err(SplitError::EmptyChildren)
    );

    let empty_leases = proposal(vec![child("empty", Vec::new())]);
    let raw = serde_json::to_string(&empty_leases).expect("serialize");
    assert_eq!(
        parse_split_json(&raw),
        Err(SplitError::EmptyLeases { child: 0 })
    );

    let negative_cost = SplitProposal {
        estimated_cost_usd: -0.01,
        ..proposal(distinct_children(1, LeaseMode::Shared))
    };
    let raw = serde_json::to_string(&negative_cost).expect("serialize");
    assert_eq!(
        parse_split_json(&raw),
        Err(SplitError::InvalidEstimatedCost)
    );
}

#[test]
fn parser_rejects_malformed_non_finite_and_unknown_fields() {
    for raw in [
        "",
        "{",
        r#"{"estimated_cost_usd":1.0}"#,
        r#"{"estimated_cost_usd":NaN,"children":[]}"#,
        r#"{"estimated_cost_usd":1e400,"children":[]}"#,
        r#"{"estimated_cost_usd":1.0,"children":[],"unknown":true}"#,
    ] {
        assert!(
            matches!(parse_split_json(raw), Err(SplitError::Parse(_))),
            "expected parse refusal for {raw:?}"
        );
    }

    let base = serde_json::to_value(proposal(distinct_children(1, LeaseMode::Shared)))
        .expect("proposal value");

    let mut unknown_child = base.clone();
    unknown_child["children"][0]["unknown"] = serde_json::json!(true);
    let raw = serde_json::to_string(&unknown_child).expect("serialize");
    assert!(matches!(parse_split_json(&raw), Err(SplitError::Parse(_))));

    let mut unknown_lease = base;
    unknown_lease["children"][0]["leases"][0]["unknown"] = serde_json::json!(true);
    let raw = serde_json::to_string(&unknown_lease).expect("serialize");
    assert!(matches!(parse_split_json(&raw), Err(SplitError::Parse(_))));

    let invalid_path = r#"{
        "estimated_cost_usd": 1.0,
        "children": [{
            "title": "valid",
            "brief": "valid",
            "leases": [{"path": {"file": "../escape"}, "mode": "shared"}]
        }]
    }"#;
    assert!(matches!(
        parse_split_json(invalid_path),
        Err(SplitError::Parse(_))
    ));
}
