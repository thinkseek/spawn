//! Static safety and semantic checks for the Pipeline DSL.
//!
//! The checker is deliberately fail-closed: every identifier reference is
//! resolved, every numeric bound is validated, every path-like string is
//! screened for traversal/control characters, and the trust floor is enforced
//! against every stage's effective sandbox and timeout. A deterministic Kahn
//! topological sort (lexicographic ready tie-break) produces
//! [`check_pipeline`]'s `topo_order`; when the graph is cyclic an exact cycle
//! is extracted and reported with the cycle stage ids and a source span.

use core::net::Ipv6Addr;
use std::collections::{BTreeMap, BTreeSet};

use crate::pipeline::ast::{
    ActionAst, CombinatorAst, PipelineAst, PluginAst, PluginKind, PolicyDefAst, Spanned, StageAst,
    StageKind, StagePolicyAst, TrustFloorAst,
};
use crate::span::{DslError, Span};

/// Combinator keywords reserved by the grammar; a top-level policy may not
/// take one of these as its identifier because `policy = <name>` would be
/// ambiguous with an inline combinator chain.
const RESERVED_POLICY_NAMES: &[&str] = &[
    "pass",
    "red_before_green",
    "retry_on_flake",
    "metric_guard",
    "quorum",
];

/// Maximum `n` (and therefore `k`) accepted by `pass(k of n)` — the DSL-side
/// mirror of the Track 4B kernel's deterministic vote bound.
pub const MAX_PASS_N: u32 = 16;

/// Maximum `max_retries` accepted by `retry_on_flake`; matches Track 4B's
/// `spawn_gate::framework::ir::MAX_RETRY_ATTEMPTS`.
pub const MAX_RETRY_ATTEMPTS: u32 = 16;

/// Maximum number of combinators in a single named policy chain or a single
/// inline stage chain.
pub const MAX_STAGE_COMBINATORS: usize = 32;

/// Maximum total combinator nodes after expansion: every named policy chain is
/// lowered into the `policies` map once and cloned into every stage that
/// references it, so this bounds the cloned policy vectors before lowering.
pub const MAX_TOTAL_EXPANDED_COMBINATORS: usize = 256;

/// Maximum byte length of any aligned identifier (pipeline name, stage id,
/// plugin name, policy name, metric name).
pub const MAX_IDENT_BYTES: usize = 64;

/// Compile-time allowlist of `builtin("...")` action names. This is the exact
/// set dispatched by the Track 4B kernel (`spawn-gate` `run_builtin`):
/// `pass`/`noop`/`ok` are synthetic successes, `fail` is a synthetic failure,
/// and `static_audit` runs the trust-floor protected-path audit.
pub const ALLOWED_BUILTINS: &[&str] = &["static_audit", "pass", "noop", "ok", "fail"];

/// The three attempt-driving combinators. A policy/stage chain may contain at
/// most one of them so the Track 4B runtime's first-driver semantics are
/// unambiguous (the IR validator enforces the same rule).
fn is_attempt_driver(c: &CombinatorAst) -> bool {
    matches!(
        c,
        CombinatorAst::PassKOfN { .. }
            | CombinatorAst::RedBeforeGreen { .. }
            | CombinatorAst::RetryOnFlake { .. }
    )
}

/// Validate a parsed pipeline and return its deterministic topological order
/// (stage ids).
///
/// # Errors
///
/// Returns the first [`DslError`] encountered (source span + actionable
/// message), covering duplicate ids, unresolved references, bound violations,
/// path/identifier hygiene failures, trust-floor weakening, and cycles.
pub fn check_pipeline(ast: &PipelineAst) -> Result<Vec<String>, DslError> {
    check_header(ast)?;
    check_trust_floor(&ast.trust_floor)?;

    let mut plugin_names: BTreeSet<String> = BTreeSet::new();
    for plugin in &ast.plugins {
        check_plugin(plugin, &mut plugin_names)?;
    }

    let mut policy_names: BTreeSet<String> = BTreeSet::new();
    for policy in &ast.policies {
        check_policy_def(policy, &mut policy_names)?;
    }

    if ast.stages.is_empty() {
        return Err(DslError::new(
            ast.span,
            "pipeline must contain at least one `stage` block",
        ));
    }
    let mut stage_ids: BTreeSet<String> = BTreeSet::new();
    for stage in &ast.stages {
        check_stage_id(stage, &mut stage_ids)?;
    }

    // Chain-level structural bounds (per-chain combinator cap and the
    // at-most-one attempt-driver rule) run before any lowering/cloning.
    for policy in &ast.policies {
        check_chain_bounds(
            &policy.combinators,
            policy.span,
            &format!("policy `{}`", policy.name.value),
        )?;
        check_attempt_driver_count(
            &policy.combinators,
            policy.span,
            &format!("policy `{}`", policy.name.value),
        )?;
    }
    for stage in &ast.stages {
        if let Some(StagePolicyAst::Inline(combinators)) = &stage.policy {
            check_chain_bounds(
                combinators,
                stage.span,
                &format!("stage `{}` inline policy", stage.id.value),
            )?;
            check_attempt_driver_count(
                combinators,
                stage.span,
                &format!("stage `{}` inline policy", stage.id.value),
            )?;
        }
    }
    check_expanded_combinator_total(ast)?;

    // Policy combinators reference stage ids (quorum), so validate them only
    // after the stage id set is complete.
    for policy in &ast.policies {
        for combinator in &policy.combinators {
            check_combinator(combinator, &stage_ids)?;
        }
    }

    for stage in &ast.stages {
        check_stage(
            stage,
            &ast.trust_floor,
            &plugin_names,
            &policy_names,
            &stage_ids,
        )?;
    }

    let topo_order = topo_sort(ast)?;

    // Quorum topology: every member must be a distinct, non-self prerequisite
    // of the stage that anchors the quorum (an inline stage, or every stage
    // referencing the named policy that carries the quorum).
    check_quorum_topology(ast)?;

    // Trust-floor structural requirements on the stage graph.
    check_floor_stage_requirements(ast)?;

    Ok(topo_order)
}

/// Enforce the per-chain combinator count cap.
fn check_chain_bounds(
    combinators: &[CombinatorAst],
    span: Span,
    context: &str,
) -> Result<(), DslError> {
    if combinators.len() > MAX_STAGE_COMBINATORS {
        return Err(DslError::new(
            span,
            format!(
                "{context} contains {} combinators, exceeding MAX_STAGE_COMBINATORS = {MAX_STAGE_COMBINATORS}; \
                 split the chain into smaller named policies",
                combinators.len()
            ),
        ));
    }
    Ok(())
}

/// Enforce at most one attempt-driving combinator in a chain.
fn check_attempt_driver_count(
    combinators: &[CombinatorAst],
    span: Span,
    context: &str,
) -> Result<(), DslError> {
    let drivers = combinators.iter().filter(|c| is_attempt_driver(c)).count();
    if drivers > 1 {
        return Err(DslError::new(
            span,
            format!(
                "{context} contains {drivers} attempt-driving combinators but a policy/stage chain \
                 may contain at most one of pass(k of n), red_before_green, retry_on_flake \
                 (the Track 4B IR v1 runtime resolves a single driver); split the chain into \
                 separate named policies or keep only one driver"
            ),
        ));
    }
    Ok(())
}

/// Compute the total number of combinator nodes the compiler will lower and
/// clone: every named policy chain once (the `policies` map) plus the expanded
/// chain of every stage (inline chain or the referenced named policy).
fn check_expanded_combinator_total(ast: &PipelineAst) -> Result<(), DslError> {
    let policy_len: BTreeMap<&str, usize> = ast
        .policies
        .iter()
        .map(|p| (p.name.value.as_str(), p.combinators.len()))
        .collect();

    let mut total = ast
        .policies
        .iter()
        .map(|p| p.combinators.len())
        .sum::<usize>();

    for stage in &ast.stages {
        let expanded = match &stage.policy {
            None => 0,
            Some(StagePolicyAst::Inline(c)) => c.len(),
            Some(StagePolicyAst::Named(name)) => {
                policy_len.get(name.value.as_str()).copied().unwrap_or(0)
            } // unknown policy is diagnosed later by check_stage_policy
        };
        total += expanded;
    }

    if total > MAX_TOTAL_EXPANDED_COMBINATORS {
        return Err(DslError::new(
            ast.span,
            format!(
                "pipeline expands to {total} combinator nodes across policies and stage policies, \
                 exceeding MAX_TOTAL_EXPANDED_COMBINATORS = {MAX_TOTAL_EXPANDED_COMBINATORS}"
            ),
        ));
    }
    Ok(())
}

fn check_header(ast: &PipelineAst) -> Result<(), DslError> {
    // Pipeline names share the aligned identifier rule with stage ids, plugin
    // names, policy names, and metric names: start ASCII alphanumeric, at most
    // 64 bytes, only `[A-Za-z0-9_-]`.
    check_identifier_name(&ast.name, "pipeline name", ast.name_span)?;
    if ast.version != 1 {
        return Err(DslError::new(
            ast.version_span,
            format!(
                "unsupported pipeline version `{}`: the GatePipelineIr v1 contract requires `version 1`",
                ast.version
            ),
        ));
    }
    Ok(())
}

fn check_trust_floor(floor: &TrustFloorAst) -> Result<(), DslError> {
    for path in &floor.protected_paths {
        // The protected-path contract is a flat allow/protect list with no
        // negation syntax. Reject `!`-prefixed entries so a project path
        // cannot mimic a negation/exclusion rule the kernel would not honor.
        if path.value.starts_with('!') {
            return Err(DslError::new(
                path.span,
                format!(
                    "trust_floor.protected_paths entry `{}` must not start with `!`; negation \
                     (exception) rules are not supported — list the protected repo-relative path \
                     or glob directly",
                    path.value
                ),
            ));
        }
        check_path_like(&path.value, "trust_floor.protected_paths", path.span)?;
    }
    if floor.max_timeout_s == 0 {
        return Err(DslError::new(
            floor.max_timeout_span,
            "trust_floor.max_timeout_s must be > 0",
        ));
    }
    Ok(())
}

fn check_plugin(plugin: &PluginAst, plugin_names: &mut BTreeSet<String>) -> Result<(), DslError> {
    check_identifier_name(&plugin.name.value, "plugin name", plugin.name.span)?;
    if !plugin_names.insert(plugin.name.value.clone()) {
        return Err(DslError::new(
            plugin.name.span,
            format!("duplicate plugin name `{}`", plugin.name.value),
        ));
    }

    match plugin.kind {
        PluginKind::HttpJudge => {
            // An http_judge carries no content-addressed artifact: a sha256
            // pin is meaningless and the Track 4B contract serializes null.
            if let Some(sha) = &plugin.sha256 {
                return Err(DslError::new(
                    sha.span,
                    format!(
                        "http_judge plugin `{}` must not declare `sha256` (HTTP endpoints are \
                         addressed by URL only; remove the sha256 field)",
                        plugin.name.value
                    ),
                ));
            }
            check_http_judge_endpoint(
                &plugin.name.value,
                &plugin.entrypoint.value,
                plugin.entrypoint.span,
            )?;
        }
        PluginKind::Executable | PluginKind::GateSpec => {
            check_path_like(
                &plugin.entrypoint.value,
                &format!("plugin `{}` entrypoint", plugin.name.value),
                plugin.entrypoint.span,
            )?;
        }
    }

    if plugin.capabilities.is_empty() {
        return Err(DslError::new(
            plugin.span,
            format!(
                "plugin `{}` must declare at least one capability",
                plugin.name.value
            ),
        ));
    }
    for cap in &plugin.capabilities {
        check_capability(&cap.value, cap.span)?;
    }
    if let Some(sha) = &plugin.sha256 {
        check_sha256(&sha.value, sha.span)?;
    }
    Ok(())
}

fn check_policy_def(
    policy: &PolicyDefAst,
    policy_names: &mut BTreeSet<String>,
) -> Result<(), DslError> {
    let name = &policy.name.value;
    check_identifier_name(name, "policy name", policy.name.span)?;
    if RESERVED_POLICY_NAMES.contains(&name.as_str()) {
        return Err(DslError::new(
            policy.name.span,
            format!(
                "policy name `{name}` collides with a combinator keyword; choose a different identifier \
                 (the keyword is reserved for inline chains)"
            ),
        ));
    }
    if !policy_names.insert(name.clone()) {
        return Err(DslError::new(
            policy.name.span,
            format!("duplicate policy name `{name}`"),
        ));
    }
    if policy.combinators.is_empty() {
        return Err(DslError::new(
            policy.span,
            format!("policy `{name}` must contain at least one combinator"),
        ));
    }
    Ok(())
}

fn check_stage_id(stage: &StageAst, stage_ids: &mut BTreeSet<String>) -> Result<(), DslError> {
    check_identifier_name(&stage.id.value, "stage id", stage.id.span)?;
    if !stage_ids.insert(stage.id.value.clone()) {
        return Err(DslError::new(
            stage.id.span,
            format!("duplicate stage id `{}`", stage.id.value),
        ));
    }
    Ok(())
}

fn check_stage(
    stage: &StageAst,
    floor: &TrustFloorAst,
    plugin_names: &BTreeSet<String>,
    policy_names: &BTreeSet<String>,
    stage_ids: &BTreeSet<String>,
) -> Result<(), DslError> {
    if stage.timeout_s == 0 {
        return Err(DslError::new(
            stage.timeout_span,
            format!("stage `{}` timeout_s must be > 0", stage.id.value),
        ));
    }
    if stage.timeout_s > floor.max_timeout_s {
        return Err(DslError::new(
            stage.timeout_span,
            format!(
                "stage `{}` timeout_s {} exceeds trust_floor.max_timeout_s {}",
                stage.id.value, stage.timeout_s, floor.max_timeout_s
            ),
        ));
    }

    let effective_sandbox = stage.sandbox.unwrap_or(floor.min_sandbox);
    if effective_sandbox.rank() < floor.min_sandbox.rank() {
        let span = stage.sandbox_span.unwrap_or(stage.span);
        return Err(DslError::new(
            span,
            format!(
                "stage `{}` sandbox `{}` is weaker than trust_floor.min_sandbox `{}`; \
                 raise the stage sandbox to at least `{}`",
                stage.id.value,
                effective_sandbox.as_str(),
                floor.min_sandbox.as_str(),
                floor.min_sandbox.as_str(),
            ),
        ));
    }

    check_ref_list(
        &stage.depends_on,
        stage_ids,
        &format!("stage `{}` depends_on", stage.id.value),
        true,
    )?;
    for glob in &stage.when_changed {
        check_path_like(
            &glob.value,
            &format!("stage `{}` when_changed glob", stage.id.value),
            glob.span,
        )?;
    }
    for input in &stage.cache_inputs {
        check_path_like(
            &input.value,
            &format!("stage `{}` cache_inputs", stage.id.value),
            input.span,
        )?;
    }

    check_stage_env(stage)?;
    check_action(&stage.action, stage, plugin_names)?;
    check_stage_policy(stage, policy_names, stage_ids)?;

    Ok(())
}

/// Validate a stage's `env` assignments: shell variable names, no duplicate
/// keys, and control-character-free values.
fn check_stage_env(stage: &StageAst) -> Result<(), DslError> {
    let mut env_keys = BTreeSet::new();
    for env in &stage.env {
        if !is_shell_var_name(&env.key) {
            return Err(DslError::new(
                env.key_span,
                format!("invalid env variable name `{}`", env.key),
            ));
        }
        if !env_keys.insert(env.key.as_str()) {
            return Err(DslError::new(
                env.key_span,
                format!(
                    "duplicate env variable `{}` in stage `{}`",
                    env.key, stage.id.value
                ),
            ));
        }
        if has_control_char(&env.value) {
            return Err(DslError::new(
                env.value_span,
                format!(
                    "env value for `{}` in stage `{}` must not contain NUL/CR/LF/tab or other control characters",
                    env.key, stage.id.value
                ),
            ));
        }
    }
    Ok(())
}

/// Resolve a stage's policy: named references must exist in the policy map;
/// inline chains must be non-empty and every combinator must pass bounds and
/// reference checks.
fn check_stage_policy(
    stage: &StageAst,
    policy_names: &BTreeSet<String>,
    stage_ids: &BTreeSet<String>,
) -> Result<(), DslError> {
    match &stage.policy {
        Some(StagePolicyAst::Named(name)) if !policy_names.contains(name.value.as_str()) => {
            Err(DslError::new(
                name.span,
                format!(
                    "stage `{}` references unknown policy `{}`",
                    stage.id.value, name.value
                ),
            ))
        }
        None | Some(StagePolicyAst::Named(_)) => Ok(()),
        Some(StagePolicyAst::Inline(combinators)) => {
            if combinators.is_empty() {
                return Err(DslError::new(
                    stage.span,
                    format!(
                        "stage `{}` inline policy must contain at least one combinator",
                        stage.id.value
                    ),
                ));
            }
            for combinator in combinators {
                check_combinator(combinator, stage_ids)?;
            }
            Ok(())
        }
    }
}

fn check_action(
    action: &ActionAst,
    stage: &StageAst,
    plugin_names: &BTreeSet<String>,
) -> Result<(), DslError> {
    match action {
        ActionAst::Builtin { name, .. } => {
            if !ALLOWED_BUILTINS.contains(&name.value.as_str()) {
                return Err(DslError::new(
                    name.span,
                    format!(
                        "unknown builtin action `{}`: the compile-time allowlist is [{}] \
                         (the Track 4B kernel dispatches exactly these names); use a `command(...)` \
                         or `scenario(...)` action for anything else",
                        name.value,
                        ALLOWED_BUILTINS
                            .iter()
                            .map(|s| format!("\"{s}\""))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
            }
        }
        ActionAst::Command { argv, .. } => {
            if argv.is_empty() {
                return Err(DslError::new(
                    stage.span,
                    format!(
                        "stage `{}` command action requires at least one argv element",
                        stage.id.value
                    ),
                ));
            }
            for (idx, arg) in argv.iter().enumerate() {
                if arg.value.is_empty() {
                    return Err(DslError::new(
                        arg.span,
                        format!(
                            "stage `{}` command argv[{}] must not be empty",
                            stage.id.value, idx
                        ),
                    ));
                }
                if has_control_char(&arg.value) {
                    return Err(DslError::new(
                        arg.span,
                        format!(
                            "stage `{}` command argv[{}] must not contain control characters",
                            stage.id.value, idx
                        ),
                    ));
                }
            }
        }
        ActionAst::Scenario { path, .. } => {
            check_path_like(
                &path.value,
                &format!("stage `{}` scenario path", stage.id.value),
                path.span,
            )?;
        }
        ActionAst::Plugin { plugin, args, .. } => {
            if !plugin_names.contains(plugin.value.as_str()) {
                return Err(DslError::new(
                    plugin.span,
                    format!(
                        "stage `{}` action references unknown plugin `{}`",
                        stage.id.value, plugin.value
                    ),
                ));
            }
            for arg in args {
                if arg.value.is_empty() || has_control_char(&arg.value) {
                    return Err(DslError::new(
                        arg.span,
                        format!(
                            "stage `{}` plugin `{}` arguments must be non-empty and control-character-free",
                            stage.id.value, plugin.value
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Validate a list of stage-id references: identifier hygiene, existence,
/// and (for dependency lists) no duplicates.
fn check_ref_list(
    refs: &[Spanned<String>],
    stage_ids: &BTreeSet<String>,
    field: &str,
    reject_duplicates: bool,
) -> Result<(), DslError> {
    let mut seen = BTreeSet::new();
    for reference in refs {
        check_identifier_name(&reference.value, field, reference.span)?;
        if !stage_ids.contains(reference.value.as_str()) {
            return Err(DslError::new(
                reference.span,
                format!("{field} references unknown stage `{}`", reference.value),
            ));
        }
        if reject_duplicates && !seen.insert(reference.value.as_str()) {
            return Err(DslError::new(
                reference.span,
                format!("{field} lists stage `{}` more than once", reference.value),
            ));
        }
    }
    Ok(())
}

fn check_combinator(
    combinator: &CombinatorAst,
    stage_ids: &BTreeSet<String>,
) -> Result<(), DslError> {
    match combinator {
        CombinatorAst::PassKOfN { k, n, span } => check_pass_k_of_n(*k, *n, *span),
        CombinatorAst::RetryOnFlake { max_retries, span } => {
            check_retry_on_flake(*max_retries, *span)
        }
        CombinatorAst::RedBeforeGreen { .. } => Ok(()),
        CombinatorAst::MetricGuard {
            metric,
            value,
            span,
            ..
        } => {
            check_metric_name(metric, *span)?;
            if !value.is_finite() || *value <= 0.0 {
                return Err(DslError::new(
                    *span,
                    format!(
                        "metric_guard `{metric}` value/ratio must be finite and strictly positive (got `{value}`)"
                    ),
                ));
            }
            Ok(())
        }
        CombinatorAst::Quorum {
            required,
            stages,
            span,
        } => check_quorum_shape(*required, stages, *span, stage_ids),
    }
}

/// Validate `pass(k of n)` vote bounds, including the DSL/kernel `n <= 16` cap.
fn check_pass_k_of_n(k: u32, n: u32, span: Span) -> Result<(), DslError> {
    if k == 0 {
        return Err(DslError::new(span, "pass(k of n) requires k >= 1"));
    }
    if n == 0 {
        return Err(DslError::new(span, "pass(k of n) requires n >= 1"));
    }
    if k > n {
        return Err(DslError::new(
            span,
            format!("pass(k of n) requires k <= n (got k={k}, n={n})"),
        ));
    }
    if n > MAX_PASS_N {
        return Err(DslError::new(
            span,
            format!(
                "pass(k of n) requires n <= MAX_PASS_N = {MAX_PASS_N} (got n={n}); \
                 vote counts are bounded to keep the deterministic kernel topology small"
            ),
        ));
    }
    Ok(())
}

/// Validate `retry_on_flake(max_retries)` against the 1..=16 kernel cap.
fn check_retry_on_flake(max_retries: u32, span: Span) -> Result<(), DslError> {
    if max_retries < 1 {
        return Err(DslError::new(
            span,
            "retry_on_flake(max_retries) requires max_retries >= 1 (use no retry \
             combinator when flaky reruns are not wanted)",
        ));
    }
    if max_retries > MAX_RETRY_ATTEMPTS {
        return Err(DslError::new(
            span,
            format!(
                "retry_on_flake(max_retries) requires max_retries <= MAX_RETRY_ATTEMPTS = \
                 {MAX_RETRY_ATTEMPTS} (got {max_retries}); this matches the Track 4B kernel cap"
            ),
        ));
    }
    Ok(())
}

/// Validate a `quorum(required of [...])` shape: non-empty distinct member
/// list, `1 <= required <= len`, and every member resolves to a stage id.
/// Topological prerequisite constraints are checked separately by
/// [`check_quorum_topology`].
fn check_quorum_shape(
    required: u32,
    stages: &[Spanned<String>],
    span: Span,
    stage_ids: &BTreeSet<String>,
) -> Result<(), DslError> {
    if required == 0 {
        return Err(DslError::new(
            span,
            "quorum(required of [...]) requires required >= 1",
        ));
    }
    if stages.is_empty() {
        return Err(DslError::new(
            span,
            "quorum(...) requires at least one referenced stage",
        ));
    }
    let stage_count = u32::try_from(stages.len()).unwrap_or(u32::MAX);
    if required > stage_count {
        return Err(DslError::new(
            span,
            format!(
                "quorum required={required} exceeds the number of referenced stages ({})",
                stages.len()
            ),
        ));
    }
    let mut seen = BTreeSet::new();
    for stage in stages {
        check_identifier_name(&stage.value, "quorum stage reference", stage.span)?;
        if !stage_ids.contains(stage.value.as_str()) {
            return Err(DslError::new(
                stage.span,
                format!("quorum references unknown stage `{}`", stage.value),
            ));
        }
        if !seen.insert(stage.value.as_str()) {
            return Err(DslError::new(
                stage.span,
                format!("quorum lists stage `{}` more than once", stage.value),
            ));
        }
    }
    Ok(())
}

/// Deterministic Kahn topological sort.
///
/// Ready nodes are kept in a lexicographically ordered `BTreeSet`, so the
/// emitted order is identical across runs and machines for a given AST.
fn topo_sort(ast: &PipelineAst) -> Result<Vec<String>, DslError> {
    let mut indegree: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for stage in &ast.stages {
        indegree.entry(stage.id.value.clone()).or_insert(0);
        for dep in &stage.depends_on {
            *indegree.entry(stage.id.value.clone()).or_insert(0) += 1;
            dependents
                .entry(dep.value.clone())
                .or_default()
                .push(stage.id.value.clone());
        }
    }

    let mut ready: BTreeSet<String> = indegree
        .iter()
        .filter_map(|(id, deg)| (*deg == 0).then_some(id.clone()))
        .collect();
    let mut order = Vec::with_capacity(ast.stages.len());
    while let Some(next) = ready.pop_first() {
        order.push(next.clone());
        if let Some(children) = dependents.get(&next) {
            for child in children {
                if let Some(deg) = indegree.get_mut(child) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }

    if order.len() == ast.stages.len() {
        return Ok(order);
    }

    let ordered: BTreeSet<&str> = order.iter().map(String::as_str).collect();
    let remaining: BTreeSet<String> = ast
        .stages
        .iter()
        .map(|s| s.id.value.clone())
        .filter(|id| !ordered.contains(id.as_str()))
        .collect();
    let cycle = extract_cycle(ast, &remaining);
    let cycle_span = ast
        .stages
        .iter()
        .find(|s| s.id.value == cycle.first().map_or("", String::as_str))
        .map_or(ast.span, |s| s.span);
    let mut chain = cycle.join(" -> ");
    if let Some(first) = cycle.first() {
        chain.push_str(" -> ");
        chain.push_str(first);
    }
    Err(DslError::new(
        cycle_span,
        format!("dependency cycle detected among stages: {chain}"),
    ))
}

/// Extract one exact cycle from the subgraph induced by the Kahn-remaining
/// nodes. Each remaining node has at least one dependency edge into the
/// remaining set; walking those edges therefore revisits a path node.
fn extract_cycle(ast: &PipelineAst, remaining: &BTreeSet<String>) -> Vec<String> {
    let start = remaining
        .iter()
        .next()
        .cloned()
        .expect("topo_sort only calls extract_cycle when nodes remain");
    let mut path: Vec<String> = Vec::new();
    let mut position: BTreeMap<String, usize> = BTreeMap::new();
    let mut current = start;
    loop {
        if let Some(&pos) = position.get(&current) {
            return path[pos..].to_vec();
        }
        position.insert(current.clone(), path.len());
        path.push(current.clone());
        let next = ast
            .stages
            .iter()
            .find(|s| s.id.value == current)
            .and_then(|s| {
                s.depends_on
                    .iter()
                    .map(|d| d.value.clone())
                    .find(|d| remaining.contains(d))
            });
        match next {
            Some(dep) => current = dep,
            None => {
                // Defensive: a remaining node always has a remaining
                // dependency after Kahn's algorithm. Fall back to the whole
                // path rather than panicking.
                return path;
            }
        }
    }
}

/// Reject empty values, ASCII control bytes (NUL/CR/LF/TAB/DEL), absolute
/// (leading `/`) paths, and `..` path components in path/glob-like strings.
///
/// Every path in the DSL is interpreted relative to the repository/IR root by
/// the Track 4B runtime (`validate_relative_safe_path` enforces the same
/// rule), so an absolute path is rejected at compile time.
fn check_path_like(value: &str, field: &str, span: Span) -> Result<(), DslError> {
    if value.is_empty() {
        return Err(DslError::new(span, format!("{field} must not be empty")));
    }
    if has_control_char(value) {
        return Err(DslError::new(
            span,
            format!(
                "{field} `{value}` must not contain NUL, CR/LF, tab, or other control characters"
            ),
        ));
    }
    if value.starts_with('/') {
        return Err(DslError::new(
            span,
            format!(
                "{field} `{value}` must be a repository-relative path; absolute paths (leading `/`) \
                 are not allowed"
            ),
        ));
    }
    if value.split('/').any(|component| component == "..") {
        return Err(DslError::new(
            span,
            format!("{field} `{value}` must not contain `..` path traversal components"),
        ));
    }
    Ok(())
}

/// Stage/plugin/policy/metric/pipeline identifier hygiene: 1–64 bytes, starts
/// with an ASCII letter or digit, remaining chars are ASCII letters, digits,
/// `_`, or `-`. This is the single aligned identifier rule for every named
/// entity in the pipeline contract.
fn check_identifier_name(value: &str, what: &str, span: Span) -> Result<(), DslError> {
    if value.is_empty() {
        return Err(DslError::new(span, format!("{what} must not be empty")));
    }
    if value.len() > MAX_IDENT_BYTES {
        return Err(DslError::new(
            span,
            format!(
                "{what} `{value}` exceeds the {MAX_IDENT_BYTES}-byte identifier limit (got {} bytes)",
                value.len()
            ),
        ));
    }
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return Err(DslError::new(span, format!("{what} must not be empty")));
    };
    if !(first.is_ascii_alphanumeric()) {
        return Err(DslError::new(
            span,
            format!(
                "{what} `{value}` must start with an ASCII letter or digit (leading `_` is not allowed)"
            ),
        ));
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err(DslError::new(
            span,
            format!("{what} `{value}` may only contain ASCII letters, digits, `_`, and `-`"),
        ));
    }
    Ok(())
}

/// Capability / builtin token hygiene: 1–128 bytes of ASCII letters, digits,
/// `_`, `.`, `:`, or `-`.
fn check_token_name(value: &str, what: &str, span: Span) -> Result<(), DslError> {
    if value.is_empty() || value.len() > 128 {
        return Err(DslError::new(
            span,
            format!("{what} must be 1–128 bytes (got `{value}`)"),
        ));
    }
    if has_control_char(value)
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return Err(DslError::new(
            span,
            format!(
                "{what} `{value}` may only contain ASCII letters, digits, `_`, `.`, `:`, and `-`"
            ),
        ));
    }
    Ok(())
}

fn check_capability(value: &str, span: Span) -> Result<(), DslError> {
    check_token_name(value, "plugin capability", span)
}

fn check_metric_name(name: &str, span: Span) -> Result<(), DslError> {
    // Metric names use the same aligned identifier rule as every other named
    // entity (start ASCII alphanumeric, <= 64 bytes, `[A-Za-z0-9_-]`).
    check_identifier_name(name, "metric name", span)
}

fn check_sha256(hash: &str, span: Span) -> Result<(), DslError> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DslError::new(
            span,
            format!("plugin sha256 must be exactly 64 hexadecimal characters (got `{hash}`)"),
        ));
    }
    Ok(())
}

fn is_shell_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// True when `s` contains an ASCII control character (including NUL, newline,
/// carriage return, tab, and DEL).
fn has_control_char(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

// ---------------------------------------------------------------------------
// Quorum topology
// ---------------------------------------------------------------------------

/// Enforce that every `quorum(...)` member is a distinct, non-self stage and
/// a direct or transitive `depends_on` prerequisite of the stage that anchors
/// the combinator.
///
/// An inline quorum is anchored by its own stage. A quorum inside a named
/// policy is anchored by every stage that references that policy; an
/// unreferenced named policy has no anchor stage (its references are still
/// resolved by [`check_combinator`]).
fn check_quorum_topology(ast: &PipelineAst) -> Result<(), DslError> {
    // Inline quorums: anchor is the containing stage.
    for stage in &ast.stages {
        if let Some(StagePolicyAst::Inline(combinators)) = &stage.policy {
            for c in combinators {
                if let CombinatorAst::Quorum { stages, .. } = c {
                    check_quorum_members(stages, &stage.id.value, ast)?;
                }
            }
        }
    }

    // Named-policy quorums: anchor is each stage referencing the policy.
    let policy_by_name: BTreeMap<&str, &PolicyDefAst> = ast
        .policies
        .iter()
        .map(|p| (p.name.value.as_str(), p))
        .collect();
    for stage in &ast.stages {
        let Some(StagePolicyAst::Named(name)) = &stage.policy else {
            continue;
        };
        let Some(policy) = policy_by_name.get(name.value.as_str()) else {
            continue;
        };
        for c in &policy.combinators {
            if let CombinatorAst::Quorum { stages, .. } = c {
                check_quorum_members(stages, &stage.id.value, ast)?;
            }
        }
    }
    Ok(())
}

/// Validate one quorum's member list against its anchor stage.
fn check_quorum_members(
    members: &[Spanned<String>],
    anchor_id: &str,
    ast: &PipelineAst,
) -> Result<(), DslError> {
    let prereqs = transitive_prerequisite_ids(anchor_id, ast);
    for member in members {
        if member.value == anchor_id {
            return Err(DslError::new(
                member.span,
                format!(
                    "quorum in stage `{anchor_id}` lists itself (`{}`); quorum members must be \
                     distinct prerequisite stages that strictly precede the quorum stage",
                    member.value
                ),
            ));
        }
        if !prereqs.contains(member.value.as_str()) {
            return Err(DslError::new(
                member.span,
                format!(
                    "quorum member `{}` must be a direct or transitive `depends_on` prerequisite \
                     of stage `{anchor_id}` (so it strictly precedes the quorum stage in \
                     topo_order); add `\"{}\"` to `{anchor_id}`'s dependency chain",
                    member.value, member.value
                ),
            ));
        }
    }
    Ok(())
}

/// Collect the transitive `depends_on` closure of `stage_id` (excluding the
/// stage itself). The graph is a DAG by the time this runs (topo_sort passed),
/// but the walk is cycle-guarded anyway.
fn transitive_prerequisite_ids<'a>(stage_id: &str, ast: &'a PipelineAst) -> BTreeSet<&'a str> {
    let mut out: BTreeSet<&'a str> = BTreeSet::new();
    let mut stack: Vec<&'a str> = Vec::new();
    if let Some(stage) = ast.stages.iter().find(|s| s.id.value == stage_id) {
        for dep in &stage.depends_on {
            stack.push(dep.value.as_str());
        }
    }
    while let Some(id) = stack.pop() {
        if !out.insert(id) {
            continue;
        }
        if let Some(stage) = ast.stages.iter().find(|s| s.id.value == id) {
            for dep in &stage.depends_on {
                stack.push(dep.value.as_str());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Trust-floor structural requirements
// ---------------------------------------------------------------------------

/// Enforce the structural teeth behind `require_static_audit` and
/// `forbid_empty_tests`. The two floor requirements are independent and both
/// must run when both flags are set: a conforming static audit must never
/// short-circuit the empty-tests check (Round 3 Codex R2 P1).
fn check_floor_stage_requirements(ast: &PipelineAst) -> Result<(), DslError> {
    let floor = &ast.trust_floor;

    if floor.require_static_audit {
        let audits: Vec<&StageAst> = ast
            .stages
            .iter()
            .filter(|s| s.kind == StageKind::StaticAudit)
            .collect();
        if audits.is_empty() {
            return Err(DslError::new(
                floor.span,
                "trust_floor.require_static_audit = true requires a stage with \
                 `kind = \"static_audit\"` whose action is `builtin(\"static_audit\")`, with an \
                 empty `when_changed` (unconditional) and empty `when_changed` on every transitive \
                 prerequisite",
            ));
        }
        // Find one fully conforming audit stage; report the first defect if none.
        // Round 4 Codex P2: stop scanning as soon as one conforming audit is
        // found — the floor only requires AT LEAST ONE, and the subsequent
        // `forbid_empty_tests` check must still run independently below.
        let mut first_defect: Option<DslError> = None;
        let mut has_conforming_audit = false;
        for audit in &audits {
            match check_static_audit_stage(audit, ast) {
                Ok(()) => {
                    has_conforming_audit = true;
                    break;
                }
                Err(err) => {
                    if first_defect.is_none() {
                        first_defect = Some(err);
                    }
                }
            }
        }
        if !has_conforming_audit {
            return Err(
                first_defect.expect("audits non-empty and each produced a defect or success")
            );
        }
    }

    if floor.forbid_empty_tests
        && !ast.stages.iter().any(|s| {
            matches!(
                s.kind,
                StageKind::Scenario | StageKind::Benchmark | StageKind::Judge
            )
        })
    {
        return Err(DslError::new(
            floor.span,
            "trust_floor.forbid_empty_tests = true requires at least one verification stage with \
             `kind` in [\"scenario\", \"benchmark\", \"judge\"] (a static_audit/build stage alone \
             does not satisfy the non-empty-test requirement)",
        ));
    }
    Ok(())
}

/// Source span of a stage action's leading keyword.
fn action_span(action: &ActionAst) -> Span {
    match action {
        ActionAst::Builtin { span, .. }
        | ActionAst::Command { span, .. }
        | ActionAst::Scenario { span, .. }
        | ActionAst::Plugin { span, .. } => *span,
    }
}

/// Validate one candidate `static_audit` stage against the unconditional-audit
/// contract: builtin action, empty trigger list, and unconditional transitive
/// prerequisites.
fn check_static_audit_stage(audit: &StageAst, ast: &PipelineAst) -> Result<(), DslError> {
    let is_builtin_audit = matches!(
        &audit.action,
        ActionAst::Builtin { name, .. } if name.value == "static_audit"
    );
    if !is_builtin_audit {
        return Err(DslError::new(
            action_span(&audit.action),
            format!(
                "the required `static_audit` stage `{}` must use `action = builtin(\"static_audit\")` \
                 (the Track 4B audit dispatcher); a plugin/command action is not the floor audit",
                audit.id.value
            ),
        ));
    }
    if let Some(trigger) = audit.when_changed.first() {
        return Err(DslError::new(
            trigger.span,
            format!(
                "the `static_audit` stage `{}` must have an empty `when_changed` list so it runs \
                 unconditionally on every pipeline invocation (got {} trigger pattern(s))",
                audit.id.value,
                audit.when_changed.len()
            ),
        ));
    }
    for prereq_id in transitive_prerequisite_ids(&audit.id.value, ast) {
        let Some(prereq) = ast.stages.iter().find(|s| s.id.value == prereq_id) else {
            continue; // unresolved refs are reported elsewhere
        };
        if let Some(trigger) = prereq.when_changed.first() {
            return Err(DslError::new(
                trigger.span,
                format!(
                    "the unconditional `static_audit` stage `{}` depends (directly or transitively) \
                     on stage `{}` which declares `when_changed` patterns; every prerequisite of the \
                     audit must also be unconditional (empty `when_changed`)",
                    audit.id.value, prereq.id.value
                ),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// HTTP judge endpoint / SSRF contract (compile-time, std-only)
// ---------------------------------------------------------------------------

/// Validate an `http_judge` entrypoint at compile time.
///
/// Mirrors and tightens the Track 4B endpoint guard: only `http`/`https`,
/// no userinfo, a valid host/port, and fail-closed rejection of loopback,
/// unspecified, link-local, multicast, broadcast, IPv6 special ranges,
/// IPv4-mapped/compatible IPv6, and obfuscated IPv4 literals (decimal integer,
/// octal, hex, and mixed inet_aton forms). RFC1918 LAN literals and ordinary
/// DNS names (including `*.internal`) remain allowed.
fn check_http_judge_endpoint(name: &str, endpoint: &str, span: Span) -> Result<(), DslError> {
    if has_control_char(endpoint) || endpoint.contains(' ') {
        return Err(DslError::new(
            span,
            format!(
                "http_judge plugin `{name}` entrypoint `{endpoint}` must be an http(s) URL without \
                 whitespace or control characters"
            ),
        ));
    }
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return Err(DslError::new(
            span,
            format!(
                "http_judge plugin `{name}` entrypoint `{endpoint}` must start with `http://` or \
                 `https://`"
            ),
        ));
    };
    if scheme != "http" && scheme != "https" {
        return Err(DslError::new(
            span,
            format!(
                "http_judge plugin `{name}` entrypoint `{endpoint}` uses scheme `{scheme}`; only \
                 `http` and `https` are allowed"
            ),
        ));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(DslError::new(
            span,
            format!("http_judge plugin `{name}` entrypoint `{endpoint}` is missing a host"),
        ));
    }
    if authority.contains('@') {
        return Err(DslError::new(
            span,
            format!(
                "http_judge plugin `{name}` entrypoint `{endpoint}` must not contain userinfo \
                 (`user:pass@host`); credentials belong in the runtime configuration, not the IR"
            ),
        ));
    }

    // Split host and optional port, honoring bracketed IPv6 literals.
    let (host_raw, port_raw): (&str, Option<&str>) = if let Some(inner) =
        authority.strip_prefix('[')
    {
        let Some((ipv6, tail)) = inner.split_once(']') else {
            return Err(DslError::new(
                span,
                format!(
                    "http_judge plugin `{name}` entrypoint `{endpoint}` has a malformed bracketed IPv6 host"
                ),
            ));
        };
        let port = tail.strip_prefix(':');
        if !tail.is_empty() && port.is_none() {
            return Err(DslError::new(
                span,
                format!(
                    "http_judge plugin `{name}` entrypoint `{endpoint}` has garbage after the IPv6 bracket"
                ),
            ));
        }
        (ipv6, port)
    } else {
        match authority.matches(':').count() {
            1 => {
                let (host, port) = authority.split_once(':').expect("exactly one colon");
                (host, Some(port))
            }
            _ => (authority, None), // no port, or a bare (unbracketed) IPv6 literal
        }
    };

    if let Some(port) = port_raw {
        match port.parse::<u16>() {
            Ok(p) if p >= 1 => {}
            _ => {
                return Err(DslError::new(
                    span,
                    format!(
                        "http_judge plugin `{name}` entrypoint `{endpoint}` has an invalid port \
                         `{port}` (expected 1–65535)"
                    ),
                ));
            }
        }
    }

    classify_judge_host(name, endpoint, host_raw, span)?;
    Ok(())
}

/// Lowercase a judge host and validate its dot structure. Returns the
/// root-dot-stripped spelling and `true` when the original host carried
/// exactly one terminal `.` (the DNS root label). Exactly one trailing dot
/// is legal only as the root label of an FQDN (`judge.spawn.internal.`);
/// two or more terminal dots (`192.0.2.10..`), a bare root (`.`), a leading
/// dot (`.internal`), or any empty interior label (`foo..bar`) are rejected.
fn normalize_judge_host_dot(
    name: &str,
    endpoint: &str,
    host: &str,
    span: Span,
) -> Result<(String, bool), DslError> {
    let lower = host.to_ascii_lowercase();
    if lower.is_empty() {
        return Err(DslError::new(
            span,
            format!("http_judge plugin `{name}` entrypoint `{endpoint}` has an empty host"),
        ));
    }
    if let Some(trimmed) = lower.strip_suffix('.') {
        if trimmed.is_empty() || trimmed.ends_with('.') || trimmed.split('.').any(str::is_empty) {
            return Err(invalid_dns_host_err(name, endpoint, host, span));
        }
        return Ok((trimmed.to_string(), true));
    }
    if lower.split('.').any(str::is_empty) {
        return Err(invalid_dns_host_err(name, endpoint, host, span));
    }
    Ok((lower, false))
}

/// Classify a parsed URL host; return a diagnostic when it is an SSRF target
/// or otherwise invalid.
fn classify_judge_host(name: &str, endpoint: &str, host: &str, span: Span) -> Result<(), DslError> {
    // Round 4 Codex R4 P1: validate the trailing-dot/label structure and get
    // the root-dot-stripped lowercase spelling plus the root-dot flag. The
    // trailing dot must NOT be unconditionally stripped before IP-literal
    // classification (that normalization turned `192.0.2.10.` into the
    // accepted canonical `192.0.2.10`).
    let (dns, had_root_dot) = normalize_judge_host_dot(name, endpoint, host, span)?;

    // DNS localhost names (including `*.localhost`), with or without the
    // root trailing dot (`localhost.`).
    if dns == "localhost" || dns.ends_with(".localhost") {
        return Err(ssrf_err(
            name,
            endpoint,
            span,
            &format!("host `{host}` is a loopback `localhost` name"),
        ));
    }

    // IPv6 literals (bracketed content or bare).
    if dns.contains(':') {
        match dns.parse::<Ipv6Addr>() {
            Ok(addr) => {
                let o = addr.octets();
                // IPv4-mapped (`::ffff:a.b.c.d` / `::ffff:c000:020a`,
                // `::ffff:7f00:1`) occupies `::ffff:0:0/96`; IPv4-compatible
                // (`::a.b.c.d`) occupies `::0.0.0.0/96`. Round 3 Codex R2 P1:
                // BOTH spellings are rejected unconditionally — the compiler
                // must not normalize dual-stack embeddings whose interpretation
                // depends on the resolver/runtime, even when the embedded IPv4
                // is public or documentation-only. `::` (unspecified) and `::1`
                // (loopback) are the all-zero/loopback members of the
                // compatible range and are blocked by the checks below.
                let is_mapped_v4 = o[0..10] == [0u8; 10] && o[10] == 0xff && o[11] == 0xff;
                let is_compat_v4 = o[0..12] == [0u8; 12];
                if is_mapped_v4 || (is_compat_v4 && !addr.is_unspecified() && !addr.is_loopback()) {
                    return Err(non_canonical_ipv6_embedded_err(name, endpoint, host, span));
                }
                if addr.is_loopback() {
                    return Err(ssrf_err(name, endpoint, span, "IPv6 loopback `::1`"));
                }
                if addr.is_unspecified() {
                    return Err(ssrf_err(
                        name,
                        endpoint,
                        span,
                        "IPv6 unspecified address `::`",
                    ));
                }
                // fe80::/10 link-local: first byte 0xfe, top two bits of second
                // byte are `10` (0x80 mask).
                if o[0] == 0xfe && (o[1] & 0xc0) == 0x80 {
                    return Err(ssrf_err(
                        name,
                        endpoint,
                        span,
                        "IPv6 link-local range `fe80::/10`",
                    ));
                }
                // fc00::/7 unique-local (ULA).
                if o[0] == 0xfc || o[0] == 0xfd {
                    return Err(ssrf_err(
                        name,
                        endpoint,
                        span,
                        "IPv6 unique-local range `fc00::/7`",
                    ));
                }
                // ff00::/8 multicast.
                if o[0] == 0xff {
                    return Err(ssrf_err(
                        name,
                        endpoint,
                        span,
                        "IPv6 multicast range `ff00::/8`",
                    ));
                }
                return Ok(());
            }
            Err(_) => {
                return Err(DslError::new(
                    span,
                    format!(
                        "http_judge plugin `{name}` entrypoint `{endpoint}` has an invalid IPv6 host `{host}`"
                    ),
                ));
            }
        }
    }

    // Round 4 Codex R4 P1: a single root trailing dot on a numeric IPv4
    // spelling (`192.0.2.10.`, `127.0.0.1.`, `0300.0000.0002.0012.`) is a
    // non-canonical IP literal, never an FQDN. Reject it with the
    // non-canonical diagnostic before canonical normalization so the root dot
    // cannot turn an obfuscated/blocked literal into an accepted DNS name.
    if had_root_dot && (parse_canonical_ipv4(&dns).is_some() || looks_numeric_ip_literal(&dns)) {
        return Err(non_canonical_ipv4_err(name, endpoint, host, span));
    }

    // IPv4 literals: ONLY the strict canonical dotted-quad decimal spelling
    // (four decimal octets, no leading zeros) is normalized and range-checked.
    // Round 3 Codex R2 P1: every other inet_aton spelling — a single decimal
    // integer (`3221225994`), leading-zero octal octets (`0300.0000.0002.0012`),
    // `0x` hex octets (`0xc000020a`), or shortened 2/3-part forms
    // (`192.0.522`) — is rejected unconditionally regardless of the embedded
    // address, because non-canonical spellings are interpreted differently by
    // resolvers and runtimes and must not be silently normalized here.
    if let Some(octets) = parse_canonical_ipv4(&dns) {
        return classify_ipv4_octets(name, endpoint, span, octets);
    }
    // Any other numeric-looking host is an obfuscated/malformed IPv4 literal.
    if looks_numeric_ip_literal(&dns) {
        return Err(non_canonical_ipv4_err(name, endpoint, host, span));
    }

    // Ordinary DNS name: conservative charset (letters, digits, `.`, `-`, `_`).
    // The single permitted root trailing dot was stripped into `dns` above.
    if !dns
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(invalid_dns_host_err(name, endpoint, host, span));
    }
    Ok(())
}

/// Diagnostic for a host that fails the DNS dot-structure/charset contract.
fn invalid_dns_host_err(name: &str, endpoint: &str, host: &str, span: Span) -> DslError {
    DslError::new(
        span,
        format!(
            "http_judge plugin `{name}` entrypoint `{endpoint}` has an invalid DNS host `{host}` \
             (empty dot-label, multiple/leading trailing dots, or a character outside \
             [A-Za-z0-9._-])"
        ),
    )
}

fn ssrf_err(name: &str, endpoint: &str, span: Span, reason: &str) -> DslError {
    DslError::new(
        span,
        format!(
            "http_judge plugin `{name}` entrypoint `{endpoint}` is blocked by the SSRF contract: \
             {reason}; use a public or RFC1918 LAN judge host (e.g. `https://judge.spawn.internal/...`)"
        ),
    )
}

/// Diagnostic for a non-canonical/obfuscated IPv4 host spelling. These forms
/// are rejected before any range classification so the compiler never
/// normalizes an inet_aton spelling that a downstream resolver might decode
/// differently.
fn non_canonical_ipv4_err(name: &str, endpoint: &str, host: &str, span: Span) -> DslError {
    DslError::new(
        span,
        format!(
            "http_judge plugin `{name}` entrypoint `{endpoint}` uses a non-canonical/obfuscated \
             IPv4 literal host `{host}`; only the strict dotted-quad decimal form (four decimal \
             octets without leading zeros, e.g. `192.0.2.10`) is accepted — single-integer, \
             leading-zero octal, `0x` hex, and shortened 2/3-part spellings are rejected \
             unconditionally"
        ),
    )
}

/// Diagnostic for an IPv4-mapped (`::ffff:0:0/96`) or IPv4-compatible
/// (`::0.0.0.0/96`) IPv6 host literal, which embeds an IPv4 address in a
/// dual-stack spelling.
fn non_canonical_ipv6_embedded_err(name: &str, endpoint: &str, host: &str, span: Span) -> DslError {
    DslError::new(
        span,
        format!(
            "http_judge plugin `{name}` entrypoint `{endpoint}` uses an IPv4-mapped or \
             IPv4-compatible IPv6 literal host `{host}`; write the embedded IPv4 address as a \
             canonical dotted-quad decimal literal instead (e.g. `192.0.2.10`); such dual-stack \
             spellings are rejected unconditionally"
        ),
    )
}

/// Classify a parsed IPv4 address against the blocked ranges.
fn classify_ipv4_octets(
    name: &str,
    endpoint: &str,
    span: Span,
    o: [u8; 4],
) -> Result<(), DslError> {
    let [a, b, _, _] = o;
    if a == 127 {
        return Err(ssrf_err(
            name,
            endpoint,
            span,
            &format!(
                "IPv4 loopback range `127.0.0.0/8` (literal `{}.{}.{}.{}`)",
                o[0], o[1], o[2], o[3]
            ),
        ));
    }
    if a == 0 {
        return Err(ssrf_err(
            name,
            endpoint,
            span,
            &format!(
                "IPv4 unspecified/this-network range `0.0.0.0/8` (literal `{}.{}.{}.{}`)",
                o[0], o[1], o[2], o[3]
            ),
        ));
    }
    if a == 169 && b == 254 {
        return Err(ssrf_err(
            name,
            endpoint,
            span,
            &format!(
                "IPv4 link-local range `169.254.0.0/16` (literal `{}.{}.{}.{}`)",
                o[0], o[1], o[2], o[3]
            ),
        ));
    }
    if (224..=239).contains(&a) {
        return Err(ssrf_err(
            name,
            endpoint,
            span,
            &format!(
                "IPv4 multicast range `224.0.0.0/4` (literal `{}.{}.{}.{}`)",
                o[0], o[1], o[2], o[3]
            ),
        ));
    }
    if o == [255, 255, 255, 255] {
        return Err(ssrf_err(
            name,
            endpoint,
            span,
            "limited broadcast address `255.255.255.255`",
        ));
    }
    Ok(())
}

/// Whether a single dot-separated label is an `inet_aton` numeric component:
/// a non-empty run of ASCII decimal digits (the decimal/leading-zero octal
/// spelling), or a `0x`/`0X`-prefixed component (the hex spelling; any
/// suffix is itself an invalid IPv4 hex syntax and therefore still marks an
/// attempted numeric IP literal that must be rejected).
fn is_numeric_ip_component(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    if label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    label.starts_with("0x") || label.starts_with("0X")
}

/// Exact `inet_aton` / WHATWG numeric-label classification for a host. The
/// host is an attempted numeric IPv4 literal ONLY when EVERY dot-separated
/// label is a numeric component (a single decimal/hex integer
/// (`3221225994`, `0xc000020a`), dotted decimal/octal/hex forms
/// (`0300.0000.0002.0012`, `0xc0.0x00.0x02.0x0a`), or shortened 2/3-part
/// forms (`192.0.522`, `127.1`)), OR when the LAST non-empty label (the
/// TLD position) is a numeric component — the final component carries the
/// high-order bits in shortened forms such as `foo.123` / `foo.0x1`.
///
/// Round 4 Codex R4 P1: the previous whole-string hex-charset heuristic
/// (`[0-9a-fA-F.xX]+` plus a dot) false-positived on ordinary DNS names
/// whose labels merely contain hex letters without a `0x` prefix —
/// `abc1.cafe` and `dead1.beef` were rejected as obfuscated IP literals.
/// Those names have no numeric component in the TLD position and stay on the
/// DNS validation path.
fn looks_numeric_ip_literal(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let labels: Vec<&str> = s.split('.').collect();
    if labels.iter().copied().all(is_numeric_ip_component) {
        return true;
    }
    // The final non-empty label (TLD position) carrying a numeric component
    // makes the host a shortened inet_aton form (`foo.123`, `foo.0x1`).
    let last_non_empty = labels.iter().copied().rev().find(|label| !label.is_empty());
    last_non_empty.is_some_and(is_numeric_ip_component)
}

/// Parse a STRICT canonical IPv4 dotted-quad: exactly four dot-separated
/// decimal octets (`0`–`255`) with no leading zeros (a lone `0` is canonical).
/// Returns `None` for every other numeric spelling (single integer, octal/hex
/// components, leading-zero octets, or shortened 2/3-part forms); callers
/// reject those as obfuscated literals. The strict decimal parse mirrors
/// `Ipv4Addr::from_str` plus the explicit leading-zero rejection the canonical
/// contract requires.
fn parse_canonical_ipv4(s: &str) -> Option<[u8; 4]> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut octets = [0u8; 4];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // `01`/`00` are non-canonical (inet_aton would read them as octal);
        // a single `0` is the canonical zero octet.
        if part.len() > 1 && part.starts_with('0') {
            return None;
        }
        octets[i] = part.parse::<u8>().ok()?;
    }
    Some(octets)
}
