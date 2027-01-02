//! Task assignment, catalog routing, acceptance, rejection, and rework rerouting.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::grading::{
    DifficultyClassification, RoutingDecision, RoutingError, TaskDifficulty, TaskUrgency,
    classify_difficulty, route_preset_at, route_preset_balanced_at, route_with_reprobe_balanced,
};
use spawn_core::port::StoreError;
use spawn_postgres::{Assignment, PostgresStore};

use crate::Flags;
use crate::grading::semantic_classifier::{AxisClassification, ClassifierSource};
use crate::sources::StrErr as _;

use super::configure::preset_holds;
use super::{
    USAGE, direct_engine, direct_model_label, id, model, resolve_text_or_file, revision, text,
};

pub(super) enum Placement {
    Model {
        fallback: Option<String>,
    },
    Routed(
        RoutingDecision,
        Option<DifficultyClassification>,
        Option<AxisClassification>,
        Option<Box<spawn_core::grading::resource_router::ResourceSelectionDecision>>,
    ),
}

pub(crate) fn assign(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    assign_with_reader(store, flags, &mut lock)
}

pub(crate) fn assign_placing(
    store: &PostgresStore,
    flags: &Flags,
    place: &mut dyn FnMut(&Assignment<'_>) -> Result<i64, StoreError>,
) -> Result<Value, String> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    assign_placed(
        store,
        flags,
        &mut lock,
        crate::grading::reprobe_interval_ms(),
        place,
    )
}

pub(crate) fn assign_with_reader(
    store: &PostgresStore,
    flags: &Flags,
    reader: &mut impl std::io::BufRead,
) -> Result<Value, String> {
    assign_with_options(store, flags, reader, crate::grading::reprobe_interval_ms())
}

pub(crate) fn assign_with_options(
    store: &PostgresStore,
    flags: &Flags,
    reader: &mut impl std::io::BufRead,
    reprobe_interval_ms: i64,
) -> Result<Value, String> {
    assign_placed(
        store,
        flags,
        reader,
        reprobe_interval_ms,
        &mut |assignment| store.task_assign_as(assignment),
    )
}

pub(super) fn assign_placed(
    store: &PostgresStore,
    flags: &Flags,
    reader: &mut impl std::io::BufRead,
    reprobe_interval_ms: i64,
    place: &mut dyn FnMut(&Assignment<'_>) -> Result<i64, StoreError>,
) -> Result<Value, String> {
    let placement = flags.get("placement");
    let mut answer = assign_routed(
        store,
        flags,
        reader,
        reprobe_interval_ms,
        &mut |assignment| {
            place(&Assignment {
                placement: placement.as_deref(),
                ..*assignment
            })
        },
    )?;
    if let Some(placement) = placement {
        answer["placement"] = json!(placement);
    }
    Ok(answer)
}

pub(super) fn assign_routed(
    store: &PostgresStore,
    flags: &Flags,
    reader: &mut impl std::io::BufRead,
    reprobe_interval_ms: i64,
    place: &mut dyn FnMut(&Assignment<'_>) -> Result<i64, StoreError>,
) -> Result<Value, String> {
    let brief = resolve_text_or_file(flags, "brief", "brief-file", reader)?;
    let target = || -> Result<(i64, String, String), String> {
        Ok((
            id(flags, "mission")?,
            text(flags, "kind")?,
            flags.get("worker").unwrap_or_default(),
        ))
    };
    let direct_engine = direct_engine(flags)?;
    let direct_label = direct_model_label(flags, direct_engine.as_deref())?;
    if direct_engine.is_some() || direct_label.is_some() {
        if ["difficulty", "preset", "policy", "urgency"]
            .into_iter()
            .any(|k| flags.get(k).is_some())
        {
            return Err(
                "--engine / --model-label bypasses the grading catalog: do not combine with \
                 --difficulty, --preset, --policy or --urgency"
                    .to_string(),
            );
        }
        let model = model(flags)?;
        crate::grading::active_model_policy()
            .check(
                direct_engine
                    .as_deref()
                    .unwrap_or(spawn_core::driver::DEFAULT),
                direct_label.as_deref().or(Some(model.as_str())),
            )
            .into_result()?;
        let (mission, kind, worker) = target()?;
        let task = place(&Assignment {
            again: flags.switch("again"),
            pin: flags.switch("pin"),
            engine: direct_engine.as_deref(),
            model_label: direct_label.as_deref(),
            ..Assignment::new(mission, &kind, &worker, &brief, model.as_str())
        })
        .se()?;
        let mut answer = json!({ "task": task, "model": model.as_str() });
        if let Some(engine) = direct_engine {
            answer["engine"] = json!(engine);
        }
        if let Some(label) = direct_label {
            answer["model_label"] = json!(label);
        }
        return Ok(answer);
    }
    let (decision, classified, axis, explanation) =
        match placement(store, flags, &brief, reprobe_interval_ms)? {
            Placement::Routed(d, c, a, e) => (d, c, a, e),
            Placement::Model { fallback } => {
                let model = model(flags)?;
                let (mission, kind, worker) = target()?;
                let task = place(&Assignment {
                    again: flags.switch("again"),
                    pin: flags.switch("pin"),
                    ..Assignment::new(mission, &kind, &worker, &brief, model.as_str())
                })
                .se()?;
                let mut answer = json!({ "task": task, "model": model.as_str() });
                if let Some(why) = fallback {
                    eprintln!("spawn: agent grading: task {task}: {why}");
                    answer["routing_fallback"] = json!(why);
                }
                return Ok(answer);
            }
        };
    let classification = classification_json(classified.as_ref(), axis.as_ref(), &decision);
    let (mission, kind, worker) = target()?;
    let task = place(&Assignment {
        again: flags.switch("again"),
        pin: flags.switch("pin"),
        difficulty: i32::from(decision.difficulty.rank()),
        preset: Some(&decision.preset_id),
        classification: classification.as_ref(),
        ..Assignment::new(
            mission,
            &kind,
            &worker,
            &brief,
            decision.model_profile.as_str(),
        )
    })
    .se()?;
    let answer = routed_assign_answer(
        task,
        &decision,
        classified.as_ref(),
        classification,
        explanation,
    );
    for note in route_notes(&format!("task {task}"), &decision, classified.as_ref()) {
        eprintln!("spawn: agent grading: {note}");
    }
    Ok(answer)
}

fn classification_json(
    classified: Option<&DifficultyClassification>,
    axis: Option<&AxisClassification>,
    decision: &RoutingDecision,
) -> Option<Value> {
    match (classified, axis) {
        (Some(c), a) => Some(crate::grading::classification_record_with_axis(
            c, decision, a,
        )),
        (None, Some(a)) => Some(json!({
            "difficulty": decision.difficulty,
            "signals": [],
            "urgency": a.urgency,
            "classifier": a.source,
            "rules": if matches!(a.source, ClassifierSource::LlmTwoAxis { .. }) {
                "llm-two-axis"
            } else {
                spawn_core::grading::CLASSIFIER_RULES
            },
        })),
        (None, None) => None,
    }
}

fn route_with_policy(
    store: &PostgresStore,
    brief: &str,
    difficulty: Option<TaskDifficulty>,
    preset: Option<&str>,
    explicit_urgency: Option<TaskUrgency>,
    policy: spawn_core::grading::resource_router::RoutingPolicy,
    reprobe_interval_ms: i64,
) -> Result<Placement, String> {
    let mut axis = (difficulty.is_none() || explicit_urgency.is_none())
        .then(|| crate::grading::semantic_classifier::classify_for_dispatch(brief));
    let urgency = explicit_urgency
        .or_else(|| axis.as_ref().map(|a| a.urgency))
        .unwrap_or_default();
    if let Some(a) = &mut axis {
        a.urgency = urgency;
    }
    let (target_difficulty, classified) = if let Some(d) = difficulty {
        (d, None)
    } else {
        let mut c = classify_difficulty(brief);
        if let Some(a) = &axis {
            c.difficulty = a.difficulty;
        }
        (c.difficulty, Some(c))
    };
    if preset.is_none()
        && let Some(decision) = crate::grading::resource_routing::async_canary_for_assignment(
            store,
            target_difficulty,
            urgency,
            None,
            (crate::grading::now_ms(), reprobe_interval_ms),
        )
    {
        return Ok(Placement::Routed(decision, classified, axis, None));
    }
    let (decision, explanation) = crate::grading::resource_routing::route_for_assignment(
        store,
        target_difficulty,
        urgency,
        policy,
        preset,
        crate::grading::now_ms(),
    )?;
    Ok(Placement::Routed(
        decision,
        classified,
        axis,
        Some(Box::new(explanation)),
    ))
}

fn route_explicit(
    store: &PostgresStore,
    brief: &str,
    difficulty: Option<TaskDifficulty>,
    preset: Option<&str>,
    explicit_urgency: Option<TaskUrgency>,
    reprobe_interval_ms: i64,
) -> Result<Placement, String> {
    let now_ms = crate::grading::now_ms();
    if let Some(d) = difficulty
        && preset.is_none()
    {
        let (urgency, axis) = if let Some(u) = explicit_urgency {
            (u, None)
        } else {
            let a = crate::grading::semantic_classifier::classify_for_dispatch(brief);
            (a.urgency, Some(a))
        };
        if let Ok((decision, explanation)) =
            crate::grading::resource_routing::route_auto_with_canary(
                store,
                d,
                urgency,
                None,
                (now_ms, reprobe_interval_ms),
            )
        {
            return Ok(Placement::Routed(
                decision,
                None,
                axis,
                explanation.map(Box::new),
            ));
        }
    }
    let raw_catalog = store.grading_catalog().se()?;
    let policy = crate::grading::active_model_policy();
    if let Some(p) = preset.and_then(|id| raw_catalog.iter().find(|p| p.preset_id == id)) {
        crate::grading::enforce_preset(p, &policy)?;
    }
    let catalog = if preset.is_none() {
        let nodes = store.nodes_v1().unwrap_or_default();
        crate::grading::resource_routing::filter_catalog_by_live_nodes(raw_catalog, &nodes, now_ms)
    } else {
        policy.filter_presets(raw_catalog)
    };
    let in_flight = store.grading_in_flight().unwrap_or_default();
    route_preset_balanced_at(
        difficulty.unwrap_or_default(),
        0,
        preset,
        &catalog,
        (&in_flight, crate::grading::preset_soft_cap()),
        now_ms,
    )
    .map(|decision| Placement::Routed(decision, None, None, None))
    .map_err(|e| format!("agent grading: {e}"))
}

pub(super) fn routed_assign_answer(
    task: i64,
    decision: &RoutingDecision,
    classified: Option<&DifficultyClassification>,
    classification: Option<Value>,
    explanation: Option<Box<spawn_core::grading::resource_router::ResourceSelectionDecision>>,
) -> Value {
    let mut answer = json!({
        "task": task,
        "model": decision.model_profile.as_str(),
        "difficulty": decision.difficulty,
        "preset_id": decision.preset_id,
        "preset_grade": decision.preset_grade
    });
    if let Some(val) = &decision.engine_label {
        answer["engine_label"] = json!(val);
    }
    if let Some(val) = &decision.model_label {
        answer["model_label"] = json!(val);
    }
    if let Some(val) = &decision.execution_profile {
        answer["execution_profile"] = json!(val);
    }
    if let Some(record) = classification
        && (classified.is_some_and(DifficultyClassification::has_signal)
            || record["rules"] == "llm-two-axis")
    {
        answer["classification"] = record;
    }
    if decision.reprobe {
        answer["reprobe"] = json!(true);
    }
    if let Some(explanation) = explanation {
        answer["routing_policy"] = json!(explanation.policy);
        answer["routing_explanation"] = json!(explanation);
    }
    answer
}

pub(super) fn placement(
    store: &PostgresStore,
    flags: &Flags,
    brief: &str,
    reprobe_interval_ms: i64,
) -> Result<Placement, String> {
    let difficulty = flags
        .get("difficulty")
        .map(|text| {
            TaskDifficulty::parse(&text)
                .ok_or_else(|| format!("--difficulty is l1, l2 or l3, not {text}\n{USAGE}"))
        })
        .transpose()?;
    let preset = flags.get("preset");
    let policy = flags
        .get("policy")
        .map(|text| {
            spawn_core::grading::resource_router::RoutingPolicy::parse(&text).ok_or_else(|| {
                format!(
                    "--policy is auto, subscription-first, quality-first or speed-first, not {text}\n{USAGE}"
                )
            })
        })
        .transpose()?;
    let explicit_urgency = flags
        .get("urgency")
        .map(|u| {
            TaskUrgency::parse(&u)
                .ok_or_else(|| format!("--urgency is interactive or async, not {u}\n{USAGE}"))
        })
        .transpose()?;
    if flags.get("model").is_some() {
        if difficulty.is_some()
            || preset.is_some()
            || policy.is_some()
            || explicit_urgency.is_some()
        {
            return Err(
                "--model keeps the grading catalog out: give it, or --difficulty/--preset/--policy/--urgency, \
                 not both"
                    .to_string(),
            );
        }
        return Ok(Placement::Model { fallback: None });
    }
    if let Some(policy) = policy {
        return route_with_policy(
            store,
            brief,
            difficulty,
            preset.as_deref(),
            explicit_urgency,
            policy,
            reprobe_interval_ms,
        );
    }
    let explicit = difficulty.is_some() || preset.is_some();
    if !explicit && flags.get("kind").as_deref() == Some("resident") {
        return Ok(Placement::Model { fallback: None });
    }
    if explicit {
        return route_explicit(
            store,
            brief,
            difficulty,
            preset.as_deref(),
            explicit_urgency,
            reprobe_interval_ms,
        );
    }
    Ok(
        match route_unflagged_with_reprobe(
            store,
            brief,
            "--model default",
            reprobe_interval_ms,
            explicit_urgency,
        )? {
            CatalogRoute::Routed(d, c, a) => Placement::Routed(d, Some(c), Some(a), None),
            CatalogRoute::Unrouted { fallback } => Placement::Model { fallback },
        },
    )
}

pub(crate) enum CatalogRoute {
    Routed(
        RoutingDecision,
        DifficultyClassification,
        AxisClassification,
    ),
    Unrouted {
        fallback: Option<String>,
    },
}

pub(crate) fn route_unflagged(
    store: &PostgresStore,
    text: &str,
    unrouted_as: &str,
) -> Result<CatalogRoute, String> {
    route_unflagged_with_reprobe(
        store,
        text,
        unrouted_as,
        crate::grading::reprobe_interval_ms(),
        None,
    )
}

pub(super) fn route_unflagged_with_reprobe(
    store: &PostgresStore,
    text: &str,
    unrouted_as: &str,
    reprobe_interval_ms: i64,
    explicit_urgency: Option<TaskUrgency>,
) -> Result<CatalogRoute, String> {
    let now_ms = crate::grading::now_ms();
    let raw_catalog = store.grading_catalog().se()?;
    if raw_catalog.is_empty() {
        return Ok(CatalogRoute::Unrouted { fallback: None });
    }
    let nodes = store.nodes_v1().unwrap_or_default();
    let catalog =
        crate::grading::resource_routing::filter_catalog_by_live_nodes(raw_catalog, &nodes, now_ms);
    let mut axis = crate::grading::semantic_classifier::classify_for_dispatch(text);
    if let Some(u) = explicit_urgency {
        axis.urgency = u;
    }
    let mut classified = classify_difficulty(text);
    classified.difficulty = axis.difficulty;
    let Some(target) =
        spawn_core::grading::resolve_routing_difficulty(&catalog, classified.difficulty)
    else {
        let reason = if classified.difficulty == TaskDifficulty::L3 {
            format!(
                "no routable preset in the grading catalog is graded l3 (refusing to downgrade l3 to l2): \
                 assigned on {unrouted_as}, as without the catalog"
            )
        } else {
            format!(
                "no routable preset in the grading catalog is graded {} or above: \
                 assigned on {unrouted_as}, as without the catalog",
                classified
                    .difficulty
                    .max(TaskDifficulty::default())
                    .required_grade()
            )
        };
        return Ok(CatalogRoute::Unrouted {
            fallback: Some(reason),
        });
    };
    let activity = store.grading_activity().se()?;
    if let Ok((decision, _)) = crate::grading::resource_routing::route_auto_with_canary(
        store,
        target,
        axis.urgency,
        Some(&activity),
        (now_ms, reprobe_interval_ms),
    ) {
        return Ok(CatalogRoute::Routed(decision, classified, axis));
    }
    let in_flight = store.grading_in_flight().unwrap_or_default();
    route_with_reprobe_balanced(
        target,
        &catalog,
        &activity,
        (&in_flight, crate::grading::preset_soft_cap()),
        now_ms,
        i64::MAX,
    )
    .map(|decision| CatalogRoute::Routed(decision, classified, axis))
    .map_err(|e| format!("agent grading: {e}"))
}

pub(crate) fn route_notes(
    subject: &str,
    decision: &RoutingDecision,
    classified: Option<&DifficultyClassification>,
) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(classified) = classified.filter(|c| c.has_signal()) {
        notes.push(format!("{subject}: classified {}", classified.rationale()));
    }
    if decision.reprobe {
        notes.push(format!(
            "{subject}: a re-probe of preset {}, which had no {} task for the re-probe interval",
            decision.preset_id, decision.difficulty
        ));
    }
    notes
}

pub(super) fn accept(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let task = id(flags, "id")?;
    let rev = revision(flags)?;
    let opt_env = |flag: &str, env: &str| {
        flags
            .get(flag)
            .or_else(|| crate::config::env_value(env))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let by = opt_env("by", "USER");
    if let Some(key_path) = opt_env("signing-key", "SPAWN_REVIEW_SIGNING_KEY_FILE") {
        let reviewer = by.ok_or("--by NAME is required when USER is unset")?;
        return accept_signed(
            store,
            task,
            rev,
            &reviewer,
            Path::new(&key_path),
            flags.get("cas-dir").as_deref(),
        );
    }
    if store.task_contract_held(task).se()?.is_some() {
        return Err(format!(
            "contracted task {task} requires --signing-key or SPAWN_REVIEW_SIGNING_KEY_FILE"
        ));
    }
    match by {
        Some(reviewer) => {
            let handoff_digest = store
                .task_signing_context(task)
                .ok()
                .flatten()
                .map(|ctx| ctx.handoff_digest.to_string());
            store
                .task_review_attributed(
                    task,
                    true,
                    "",
                    rev,
                    spawn_postgres::ReviewAttribution {
                        by: &reviewer,
                        handoff_digest: handoff_digest.as_deref(),
                        attestation_signature: None,
                    },
                )
                .se()?;
        }
        None => store.task_review(task, true, "", rev).se()?,
    }
    Ok(json!({ "task": task, "accepted": true }))
}

#[rustfmt::skip]
fn parseable_review_identity(raw: &str) -> bool {
    !raw.is_empty()
        && raw == raw.trim()
        && raw.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
        && raw.bytes().any(|b| !matches!(b, b' ' | b'-' | b'_' | b'.' | b':' | b'/'))
}

#[rustfmt::skip]
fn verify_review_intent(ctx: &spawn_postgres::TaskSigningContext, task: i64, reviewer: &str) -> Result<(), String> {
    let Some(spec) = &ctx.held.contract.intent else { return Ok(()); };
    if !parseable_review_identity(reviewer) {
        return Err(format!("self-review refused: reviewer {reviewer:?} model family is missing or unparseable for task {task}"));
    }
    let producer_label = ctx.producer_model.as_deref().ok_or_else(|| {
        format!("self-review refused: task {task} intent review requires a signed producer_model to check model family")
    })?;
    if !parseable_review_identity(producer_label) {
        return Err(format!("self-review refused: task {task} producer_model {producer_label:?} model family is unparseable"));
    }
    if spawn_core::coord::same_model_family(reviewer, producer_label) {
        return Err(format!("self-review refused: reviewer {reviewer:?} shares model family with task {task} producer {producer_label:?}"));
    }
    for tc in &spec.tightness_checks {
        if spawn_core::coord::same_model_family(reviewer, tc.author_id.as_str()) {
            return Err(format!("self-review refused: reviewer {reviewer:?} shares model family with intent author {:?} on task {task}", tc.author_id.as_str()));
        }
    }
    let ivs = spawn_core::coord::contract_intent_violations(spec, &ctx.held.contract.acceptance, Some(producer_label));
    if ivs.is_empty() { return Ok(()); }
    let detail: Vec<_> = ivs.iter().map(|v| serde_json::to_string(v).unwrap_or_else(|_| format!("{v:?}"))).collect();
    Err(format!("task {task} intent verification failed before review attestation: {}", detail.join("; ")))
}

pub(super) fn sign_review_attestation(
    ctx: &spawn_postgres::TaskSigningContext,
    task: i64,
    reviewer: &str,
    key: &spawn_node_proto::SigningKey,
    cas_dir: Option<&str>,
) -> Result<(String, String), String> {
    use spawn_core::coord::{
        Acceptance, AttestationKind, AttestationStatement, BaseRef, ResultMerge,
        ReviewAttestationStatement, Text, attestation_statement_bytes, merkle_changes_digest,
        review_attestation_statement_bytes,
    };

    if reviewer.trim().eq_ignore_ascii_case(ctx.producer.trim()) {
        return Err(format!(
            "self-review refused: reviewer {reviewer:?} matches task {task} producer {:?}",
            ctx.producer
        ));
    }
    verify_review_intent(ctx, task, reviewer)?;
    let acceptance = &ctx.held.contract.acceptance;
    if !acceptance
        .iter()
        .any(|i| matches!(i, Acceptance::Review {}))
    {
        return Err(format!(
            "task {task} contract has no Review acceptance criterion"
        ));
    }
    let use_dual = ctx.has_mission_gate
        || acceptance
            .iter()
            .any(|i| !matches!(i, Acceptance::Review {}));
    let cas_root = crate::coord_store::cas::ContextCas::locate(cas_dir)?;
    let cas = crate::coord_store::keys::open_existing_d6_cas(&cas_root)?;
    let merkle_changes = crate::coord_store::keys::compute_d6_merkle_changes(
        &cas,
        &ctx.handoff_base_tree,
        &ctx.handoff_tree,
    )?;
    let merkle_paths: BTreeSet<_> = merkle_changes.iter().map(|c| c.path().clone()).collect();
    if merkle_paths != ctx.handoff.touched {
        return Err(format!(
            "task {task} D6 Merkle diff paths do not match sealed handoff.touched"
        ));
    }
    let handoff_str = ctx.handoff_digest.to_string();
    let pre_sig = json!({
        "type": "task.reviewed", "id": task, "accepted": true, "note": "",
        "revision": ctx.revisions, "by": reviewer, "handoff_digest": handoff_str,
    });
    let evidence_digest = spawn_postgres::evidence_record_digest("task.reviewed", &pre_sig).se()?;
    let producer = Text::new(&ctx.producer)
        .map_err(|e| format!("producer identity {:?}: {e}", ctx.producer))?;
    let producer_model = ctx
        .producer_model
        .as_deref()
        .map(|raw| Text::new(raw).map_err(|e| format!("producer model {raw:?}: {e}")))
        .transpose()?;
    let reviewer_text =
        Text::new(reviewer).map_err(|e| format!("reviewer identity {reviewer:?}: {e}"))?;
    let handoff_ref = BaseRef {
        commit: ctx.handoff.commit.clone(),
        snapshot: ctx.handoff_snapshot,
    };
    let msg = if use_dual {
        review_attestation_statement_bytes(&ReviewAttestationStatement {
            contract: ctx.held.digest,
            handoff: ctx.handoff_digest,
            producer,
            producer_model,
            handoff_ref,
            acceptance: acceptance.clone(),
            reviewer: reviewer_text,
            evidence_digest,
        })
    } else {
        let result_merge = if ctx.handoff_base == ctx.held.contract.base {
            ResultMerge::Direct {}
        } else {
            ResultMerge::Rebased {
                judged_base: ctx.handoff_base.clone(),
            }
        };
        attestation_statement_bytes(&AttestationStatement {
            contract: ctx.held.digest,
            handoff: ctx.handoff_digest,
            producer,
            producer_model,
            result: handoff_ref,
            result_merge,
            acceptance: acceptance.clone(),
            merkle_changes_digest: merkle_changes_digest(&merkle_changes),
            signer: reviewer_text,
            kind: AttestationKind::Review { evidence_digest },
        })
    }
    .se()?;
    Ok((handoff_str, key.sign_b64u(&msg)))
}

pub(super) fn accept_signed(
    store: &PostgresStore,
    task: i64,
    rev: Option<i32>,
    reviewer: &str,
    key_path: &Path,
    cas_dir: Option<&str>,
) -> Result<Value, String> {
    if reviewer.trim().is_empty() {
        return Err("reviewer identity cannot be empty".to_string());
    }
    let key = crate::coord_store::keys::load_signing_key(key_path)?;
    let ctx = store
        .task_signing_context(task)
        .se()?
        .ok_or_else(|| format!("task {task} has no contract or sealed handoff to sign"))?;
    if rev.is_some_and(|given| given != ctx.revisions) {
        return Err(format!(
            "task {task} is at revision {}, not {}: read its report again",
            ctx.revisions,
            rev.unwrap_or_default()
        ));
    }
    let (handoff_str, sig) = sign_review_attestation(&ctx, task, reviewer, &key, cas_dir)?;
    store
        .task_review_attributed(
            task,
            true,
            "",
            Some(ctx.revisions),
            spawn_postgres::ReviewAttribution {
                by: reviewer,
                handoff_digest: Some(&handoff_str),
                attestation_signature: Some(&sig),
            },
        )
        .se()?;
    Ok(json!({ "task": task, "accepted": true, "by": reviewer }))
}

pub(crate) fn reject(store: &PostgresStore, flags: &Flags) -> Result<Value, String> {
    let task = id(flags, "id")?;
    let note = text(flags, "note")?;
    let rev = revision(flags)?;
    let reroute = quality_reroute(store, task, &["reported"])?;
    if let Some(ReworkReroute {
        route: Ok(decision),
        revision: next,
        model,
    }) = &reroute
    {
        let rerouted = store
            .task_reject_rerouted(
                task,
                &note,
                rev,
                &decision.preset_id,
                *next,
                decision.routed_difficulty,
            )
            .se()?;
        let mut answer = json!({ "task": task, "sent_back": true, "rerouted": rerouted });
        if decision.model_profile.as_str() == model {
            eprintln!(
                "spawn: agent grading: task {task} rerouted to preset {} on the same model \
                 profile ({model}): its worker runs as before",
                decision.preset_id
            );
            answer["same_model_profile"] = json!(true);
        }
        return Ok(answer);
    }
    store.task_review(task, false, &note, rev).se()?;
    let mut answer = json!({ "task": task, "sent_back": true });
    if let Some(ReworkReroute {
        route: Err(error), ..
    }) = reroute
    {
        answer["reroute_error"] = json!(error.to_string());
    }
    Ok(answer)
}

pub(crate) struct ReworkReroute {
    pub(crate) route: Result<RoutingDecision, RoutingError>,
    pub(crate) revision: i32,
    pub(crate) model: String,
}

pub(crate) fn quality_reroute(
    store: &PostgresStore,
    task: i64,
    states: &[&str],
) -> Result<Option<ReworkReroute>, String> {
    let Some(routed) = store.routed_task(task).se()? else {
        return Ok(None);
    };
    let Some(current) = routed.preset_id.as_deref() else {
        return Ok(None);
    };
    if !states.contains(&routed.state.as_str()) {
        return Ok(None);
    }
    let rejections = u32::try_from(routed.quality_rejections.saturating_add(1)).unwrap_or(1);
    let catalog =
        crate::grading::active_model_policy().filter_presets(store.grading_catalog().se()?);
    let now_ms = crate::grading::now_ms();
    if preset_holds(current, routed.difficulty, rejections, &catalog, now_ms) {
        return Ok(None);
    }
    Ok(Some(ReworkReroute {
        route: route_preset_at(routed.difficulty, rejections, None, &catalog, now_ms),
        revision: routed.revisions.saturating_add(1),
        model: routed.model,
    }))
}

pub(crate) fn continuation_route(
    store: &PostgresStore,
    task: i64,
) -> Result<Option<Result<RoutingDecision, RoutingError>>, String> {
    let Some(routed) = store.routed_task(task).se()? else {
        return Ok(None);
    };
    let Some(current) = routed.preset_id.as_deref() else {
        return Ok(None);
    };
    let rejections = u32::try_from(routed.quality_rejections).unwrap_or(0);
    let catalog =
        crate::grading::active_model_policy().filter_presets(store.grading_catalog().se()?);
    let now_ms = crate::grading::now_ms();
    Ok(Some(
        route_preset_at(
            routed.difficulty,
            rejections,
            Some(current),
            &catalog,
            now_ms,
        )
        .or_else(|_| route_preset_at(routed.difficulty, rejections, None, &catalog, now_ms)),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use spawn_core::coord::{
        Acceptance, BaseRef, ContextRef, HandoffPacket, IntentSpec, NonEmpty, Outcome, Sha256,
        TaskContract, Text, TightnessCheck, TightnessCheckKind, Witness, WitnessOracle,
    };
    use spawn_core::id::CommitId;
    use spawn_postgres::{HeldContract, TaskSigningContext};

    use super::verify_review_intent;

    fn sample_intent(tightness_checks: Vec<TightnessCheck>) -> IntentSpec {
        IntentSpec {
            id: Text::new("intent-review-1").expect("id"),
            must_hold: NonEmpty::new(vec![Text::new("preserve invariants").expect("mh")])
                .expect("ne"),
            must_not: NonEmpty::new(vec![Text::new("allow self review").expect("mn")]).expect("ne"),
            witnesses: NonEmpty::new(vec![
                Witness::Positive {
                    id: Text::new("p1").expect("id"),
                    claim: Text::new("clippy passes").expect("c"),
                    oracle: Some(WitnessOracle::Check {
                        name: Text::new("clippy").expect("n"),
                    }),
                },
                Witness::Counterexample {
                    id: Text::new("c1").expect("id"),
                    claim: Text::new("zero wall gap").expect("c"),
                    oracle: Some(WitnessOracle::Conservation {
                        metric: Text::new("wall_gap_ms").expect("m"),
                        max_violation: 0,
                    }),
                },
            ])
            .expect("ne"),
            tightness_checks,
        }
    }

    fn signing_ctx(
        producer: &str,
        producer_model: Option<&str>,
        intent: Option<IntentSpec>,
    ) -> TaskSigningContext {
        let base_commit = CommitId::new("a".repeat(40)).expect("commit");
        let snap = Sha256::of(b"snap");
        let digest = Sha256::of(b"contract");
        let base = BaseRef {
            commit: base_commit.clone(),
            snapshot: snap,
        };
        let contract = TaskContract {
            task: 7,
            revision: 1,
            mission: 1,
            source: Text::new("default").expect("src"),
            base: base.clone(),
            goal: Text::new("verify review intent").expect("goal"),
            non_goals: Vec::new(),
            leases: BTreeSet::new(),
            invariants: BTreeSet::new(),
            acceptance: NonEmpty::new(vec![
                Acceptance::Review {},
                Acceptance::Check {
                    name: Text::new("clippy").expect("chk"),
                },
            ])
            .expect("acc"),
            context: ContextRef {
                bundle: Sha256::of(b"bundle"),
                through_event: 1,
            },
            split_from: None,
            intent,
        };
        let handoff = HandoffPacket {
            task: 7,
            contract: digest,
            commit: base_commit,
            outcome: Outcome::Done {},
            summary: Text::new("done").expect("summary"),
            facts: Vec::new(),
            artifacts: Vec::new(),
            touched: BTreeSet::new(),
            open: Vec::new(),
        };
        TaskSigningContext {
            revisions: 1,
            held: HeldContract {
                revision: 1,
                digest,
                contract,
                prior_bundle: None,
            },
            base_tree: "t0".into(),
            producer: producer.into(),
            producer_model: producer_model.map(str::to_string),
            handoff_base: base,
            handoff_base_tree: "t0".into(),
            handoff_digest: Sha256::of(b"handoff"),
            handoff,
            handoff_snapshot: snap,
            handoff_tree: "t1".into(),
            has_mission_gate: false,
        }
    }

    #[test]
    fn verify_review_intent_blocks_same_family_reviewer_and_bad_tightness() {
        let clean = signing_ctx(
            "agent_worker_objective_7",
            Some("claude-sonnet-4-5"),
            Some(sample_intent(vec![TightnessCheck {
                kind: TightnessCheckKind::AdversarialSpecGaming {},
                author_id: Text::new("claude-sonnet-4").expect("a"),
                reviewer_id: Text::new("google/gemini-4-neon").expect("r"),
                surviving_exploits: Vec::new(),
            }])),
        );
        verify_review_intent(&clean, 7, "google/gemini-4-neon")
            .expect("cross-family reviewer passes");

        for same in [
            "claude-opus-4-5",
            "anthropic/claude-opus-4-5",
            "Claude Opus 5.5",
        ] {
            let err = verify_review_intent(&clean, 7, same).expect_err("same-family rejected");
            assert!(
                err.contains("self-review refused") && err.contains("model family"),
                "{same}: {err}"
            );
        }

        let bad_author_reviewer = signing_ctx(
            "agent_worker_objective_7",
            Some("claude-sonnet-4-5"),
            Some(sample_intent(vec![TightnessCheck {
                kind: TightnessCheckKind::BlindRoundTrip {},
                author_id: Text::new("gpt-5").expect("a"),
                reviewer_id: Text::new("gpt-4o").expect("r"),
                surviving_exploits: Vec::new(),
            }])),
        );
        let err = verify_review_intent(&bad_author_reviewer, 7, "google/gemini-4-neon")
            .expect_err("same-family tightness check rejected");
        assert!(err.contains("self_reviewed_tightness"), "{err}");

        let bad_producer_tightness = signing_ctx(
            "agent_worker_objective_7",
            Some("claude-sonnet-4-5"),
            Some(sample_intent(vec![TightnessCheck {
                kind: TightnessCheckKind::AdversarialSpecGaming {},
                author_id: Text::new("deepseek-v3").expect("a"),
                reviewer_id: Text::new("claude-haiku-4").expect("r"),
                surviving_exploits: Vec::new(),
            }])),
        );
        let err = verify_review_intent(&bad_producer_tightness, 7, "google/gemini-4-neon")
            .expect_err("producer-family tightness reviewer rejected");
        assert!(err.contains("self_reviewed_tightness"), "{err}");

        let no_intent = signing_ctx("agent_worker_objective_7", Some("claude-sonnet-4-5"), None);
        verify_review_intent(&no_intent, 7, "claude-opus-4")
            .expect("non-intent contracts leave exact-name check to sign_review_attestation");
    }

    #[test]
    fn verify_review_intent_binds_signed_reviewer_to_producer_and_author_families() {
        let intent = sample_intent(vec![TightnessCheck {
            kind: TightnessCheckKind::BlindRoundTrip {},
            author_id: Text::new("deepseek-v3").expect("a"),
            reviewer_id: Text::new("google/gemini-4-neon").expect("r"),
            surviving_exploits: Vec::new(),
        }]);
        let clean = signing_ctx(
            "agent_worker_objective_7",
            Some("claude-sonnet-4-5"),
            Some(intent.clone()),
        );
        verify_review_intent(&clean, 7, "google/gemini-4-neon")
            .expect("cross-family reviewer passes");

        for same_author in ["deepseek-r1", "DeepSeek V4.1", "deepseek/deepseek-chat"] {
            let err = verify_review_intent(&clean, 7, same_author)
                .expect_err("author-family reviewer rejected");
            assert!(
                err.contains("self-review refused") && err.contains("model family"),
                "{same_author}: {err}"
            );
        }
        for bad_reviewer in ["", "   ", "---", "claude-sonnet-4-5 "] {
            let err = verify_review_intent(&clean, 7, bad_reviewer)
                .expect_err("unparseable reviewer rejected");
            assert!(
                err.contains("self-review refused") && err.contains("model family"),
                "{bad_reviewer:?}: {err}"
            );
        }
        for bad_model in [None, Some("   "), Some("---")] {
            let ctx = signing_ctx("agent_worker_objective_7", bad_model, Some(intent.clone()));
            let err = verify_review_intent(&ctx, 7, "google/gemini-4-neon")
                .expect_err("missing or unparseable producer_model rejected");
            assert!(
                err.contains("self-review refused") && err.contains("producer_model"),
                "{bad_model:?}: {err}"
            );
        }
    }
}
