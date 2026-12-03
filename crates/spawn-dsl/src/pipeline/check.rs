//! Static safety and semantic checks for the Pipeline DSL.
//!
//! The checker is deliberately fail-closed: every identifier reference is
//! resolved, every numeric bound is validated, every path-like string is
//! screened for traversal/control characters, and the trust floor is enforced
//! against every stage's effective sandbox and timeout. A deterministic Kahn
//! topological sort (lexicographic ready tie-break) produces
//! [`check_pipeline`]'s `topo_order`; when the graph is cyclic an exact cycle
//! is extracted and reported with the cycle stage ids and a source span.

use std::collections::{BTreeMap, BTreeSet};

use crate::pipeline::ast::{
    ActionAst, CombinatorAst, PipelineAst, PluginAst, PluginKind, PolicyDefAst, Spanned, StageAst,
    StagePolicyAst, TrustFloorAst,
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

    if ast.trust_floor.require_static_audit
        && !ast
            .stages
            .iter()
            .any(|s| matches!(s.kind, crate::pipeline::ast::StageKind::StaticAudit))
    {
        return Err(DslError::new(
            ast.trust_floor.span,
            "trust_floor.require_static_audit = true requires at least one stage with \
             `kind = \"static_audit\"`",
        ));
    }

    Ok(topo_order)
}

fn check_header(ast: &PipelineAst) -> Result<(), DslError> {
    if ast.name.trim().is_empty() {
        return Err(DslError::new(
            ast.name_span,
            "pipeline name must not be empty",
        ));
    }
    if has_control_char(&ast.name) {
        return Err(DslError::new(
            ast.name_span,
            "pipeline name must not contain NUL, CR/LF, or other control characters",
        ));
    }
    if ast.name.len() > 256 {
        return Err(DslError::new(
            ast.name_span,
            format!(
                "pipeline name exceeds the 256-byte limit (got {} bytes)",
                ast.name.len()
            ),
        ));
    }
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
            let ep = &plugin.entrypoint.value;
            if has_control_char(ep) || ep.contains(' ') {
                return Err(DslError::new(
                    plugin.entrypoint.span,
                    "http_judge plugin entrypoint must be an http(s) URL without whitespace or control characters",
                ));
            }
            if !ep.starts_with("http://") && !ep.starts_with("https://") {
                return Err(DslError::new(
                    plugin.entrypoint.span,
                    format!(
                        "http_judge plugin `{}` entrypoint `{ep}` must start with `http://` or `https://`",
                        plugin.name.value
                    ),
                ));
            }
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
    if !is_ident_token(name) {
        return Err(DslError::new(
            policy.name.span,
            format!("invalid policy identifier `{name}` (must match [A-Za-z_][A-Za-z0-9_]*)"),
        ));
    }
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
            check_token_name(&name.value, "builtin action name", name.span)?;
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
        CombinatorAst::PassKOfN { k, n, span } => {
            if *k == 0 {
                return Err(DslError::new(*span, "pass(k of n) requires k >= 1"));
            }
            if *n == 0 {
                return Err(DslError::new(*span, "pass(k of n) requires n >= 1"));
            }
            if *k > *n {
                return Err(DslError::new(
                    *span,
                    format!("pass(k of n) requires k <= n (got k={k}, n={n})"),
                ));
            }
        }
        // `red_before_green` carries no parameters. `retry_on_flake(0)` means
        // "no retries", which is semantically valid for the v1 contract.
        CombinatorAst::RedBeforeGreen { .. } | CombinatorAst::RetryOnFlake { .. } => {}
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
        }
        CombinatorAst::Quorum {
            required,
            stages,
            span,
        } => {
            if *required == 0 {
                return Err(DslError::new(
                    *span,
                    "quorum(required of [...]) requires required >= 1",
                ));
            }
            if stages.is_empty() {
                return Err(DslError::new(
                    *span,
                    "quorum(...) requires at least one referenced stage",
                ));
            }
            let stage_count = u32::try_from(stages.len()).unwrap_or(u32::MAX);
            if *required > stage_count {
                return Err(DslError::new(
                    *span,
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

/// Reject empty values, ASCII control bytes (NUL/CR/LF/TAB/DEL), and `..`
/// path components in path/glob-like strings.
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
    if value.split('/').any(|component| component == "..") {
        return Err(DslError::new(
            span,
            format!("{field} `{value}` must not contain `..` path traversal components"),
        ));
    }
    Ok(())
}

/// Stage/plugin identifier hygiene: 1–64 bytes, starts with an ASCII letter
/// or digit, remaining chars are ASCII letters, digits, `_`, or `-`.
fn check_identifier_name(value: &str, what: &str, span: Span) -> Result<(), DslError> {
    if value.is_empty() {
        return Err(DslError::new(span, format!("{what} must not be empty")));
    }
    if value.len() > 64 {
        return Err(DslError::new(
            span,
            format!("{what} `{value}` exceeds the 64-byte identifier limit"),
        ));
    }
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return Err(DslError::new(span, format!("{what} must not be empty")));
    };
    if !(first.is_ascii_alphanumeric()) {
        return Err(DslError::new(
            span,
            format!("{what} `{value}` must start with an ASCII letter or digit"),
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
    if name.is_empty() || name.len() > 128 {
        return Err(DslError::new(
            span,
            format!("metric name must be 1–128 bytes (got `{name}`)"),
        ));
    }
    if has_control_char(name)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(DslError::new(
            span,
            format!(
                "metric name `{name}` may only contain ASCII letters, digits, `_`, `.`, and `-`"
            ),
        ));
    }
    Ok(())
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

fn is_ident_token(name: &str) -> bool {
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
