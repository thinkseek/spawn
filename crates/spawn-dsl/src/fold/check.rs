//! Static type and §14 causal-invariant checker for `FoldSpec`.

use std::collections::{BTreeMap, BTreeSet};

use crate::fold::ast::{
    BinOp, EnumDecl, EventDecl, EventKind, Expr, InvariantDecl, ProtocolSpec, TypeExpr,
};
use crate::fold::safe_int::{MAX_SAFE_INTEGER, MIN_SAFE_INTEGER, is_safe_integer};
use crate::span::{DslError, Span};

/// Validate types, references, and causal invariants in `spec`.
pub fn check_fold_spec(spec: &ProtocolSpec) -> Result<(), DslError> {
    validate_safe_integers(spec)?;
    check_no_nested_option_types(spec)?;
    check_postgres_identifier_limits(spec)?;
    check_rust_identifier_collisions(spec)?;
    let enums = collect_enums(spec)?;
    let events = collect_events(spec, &enums)?;
    let state_fields = collect_state_fields(spec, &enums)?;
    check_folds(spec, &events, &state_fields, &enums)?;
    check_invariants(spec, &events, &state_fields, &enums)
}

/// Reject `Option<Option<T>>` (and `Option` nested anywhere inside a
/// container, e.g. `List<Option<Option<T>>>`). The three wire targets only
/// model one nullable layer: the Rust presence-deserialization helpers, the
/// SQL `?`/`nullif` extraction, and the TS three-way presence check all assume
/// a single `Option`. A nested wrapper would generate unrepresentable or
/// silently mis-decoded shapes.
fn check_no_nested_option_types(spec: &ProtocolSpec) -> Result<(), DslError> {
    for sf in &spec.state.fields {
        reject_nested_option(&sf.ty, sf.span, &format!("state field `{}`", sf.name))?;
    }
    for ev in &spec.events {
        for f in &ev.fields {
            reject_nested_option(
                &f.ty,
                f.span,
                &format!("event `{}` field `{}`", ev.name, f.name),
            )?;
        }
    }
    Ok(())
}

fn reject_nested_option(ty: &TypeExpr, span: Span, context: &str) -> Result<(), DslError> {
    match ty {
        TypeExpr::Option(inner) => {
            if matches!(inner.as_ref(), TypeExpr::Option(_)) {
                return Err(DslError::new(
                    span,
                    format!(
                        "{context} declares a nested `Option<Option<T>>`; only one nullable \
                         layer is supported (use `Option<T>` with an explicit `null` wire value)"
                    ),
                ));
            }
            reject_nested_option(inner, span, context)
        }
        TypeExpr::List(inner) => reject_nested_option(inner, span, context),
        _ => Ok(()),
    }
}

/// Reject generated PostgreSQL identifiers longer than 63 UTF-8 bytes
/// (`NAMEDATALEN - 1`; PostgreSQL truncates over-long identifiers even when
/// double-quoted, which would silently collide generated columns/functions).
///
/// The audit covers every SQL identifier the codegen derives from the spec:
/// the `{proto}_events` table, `{proto}_fold_state()` function,
/// `{proto}_state` view, `{proto}_{enum}` enum types, raw STATE column
/// spellings (quoted CamelCase names keep their raw byte length), and the
/// longest recursive validator name `{proto}_dsl_chk_t<max-id>`. Event field
/// spellings are JSON payload keys (string literals inside `payload -> E'…'`),
/// not SQL identifiers, so they are intentionally not length-audited here.
fn check_postgres_identifier_limits(spec: &ProtocolSpec) -> Result<(), DslError> {
    use crate::fold::codegen_sql::to_snake;
    use crate::fold::shape::ShapeTable;

    const MAX_IDENT_BYTES: usize = 63;

    let proto = to_snake(&spec.name);
    let table = ShapeTable::from_spec(spec);

    let check = |name: &str, span: Span, kind: &str| -> Result<(), DslError> {
        let len = name.len();
        if len > MAX_IDENT_BYTES {
            return Err(DslError::new(
                span,
                format!(
                    "{kind} identifier `{name}` is {len} UTF-8 bytes long; PostgreSQL \
                     identifiers are limited to {MAX_IDENT_BYTES} bytes (NAMEDATALEN-1) and \
                     over-long names are truncated, which can collide generated objects; \
                     shorten the declaration"
                ),
            ));
        }
        Ok(())
    };

    check(&format!("{proto}_events"), spec.span, "events table")?;
    check(&format!("{proto}_fold_state"), spec.span, "fold function")?;
    check(&format!("{proto}_state"), spec.span, "state view")?;

    for en in &spec.enums {
        check(
            &format!("{proto}_{}", to_snake(&en.name)),
            en.span,
            "enum type",
        )?;
    }

    for sf in &spec.state.fields {
        check(&sf.name, sf.span, "state column")?;
    }

    // Shape ids are contiguous 0..shapes.len()-1, so the highest id yields
    // the longest `dsl_chk_tN` name (digit count included).
    if let Some(max_id) = table.shapes().len().checked_sub(1) {
        check(
            &format!("{proto}_dsl_chk_t{max_id}"),
            spec.span,
            "shape validator function",
        )?;
    }
    Ok(())
}

/// Walk every expression in the spec and reject integer literals outside the
/// shared safe-integer domain. The parser performs the same check at the
/// literal span; this walk is the checker-side backstop for the whole AST.
fn validate_safe_integers(spec: &ProtocolSpec) -> Result<(), DslError> {
    for sf in &spec.state.fields {
        walk_safe_ints(&sf.default, sf.span)?;
    }
    for fold in &spec.folds {
        if let Some(guard) = &fold.guard {
            walk_safe_ints(guard, fold.span)?;
        }
        for assign in &fold.assignments {
            walk_safe_ints(&assign.value, assign.span)?;
        }
    }
    for inv in &spec.invariants {
        if let InvariantDecl::ForbidUnrecordedTransition { value, span, .. } = inv {
            walk_safe_ints(value, *span)?;
        }
    }
    Ok(())
}

fn walk_safe_ints(expr: &Expr, span: Span) -> Result<(), DslError> {
    match expr {
        Expr::IntLit(n) if !is_safe_integer(*n) => Err(DslError::new(
            span,
            format!(
                "integer literal `{n}` is outside the shared safe-integer range \
                 [{MIN_SAFE_INTEGER}..={MAX_SAFE_INTEGER}] (±(2^53-1))"
            ),
        )),
        Expr::Binary { left, right, .. } => {
            walk_safe_ints(left, span)?;
            walk_safe_ints(right, span)
        }
        _ => Ok(()),
    }
}

/// Reject expressions that read mutable `state.*`/`event.*` values where a
/// compile-time constant is required: state field defaults and the forbidden
/// value of `forbid_unrecorded_transition`. Accepted constants are literals,
/// `null`, `Enum.Variant`, and pure binary compositions of constants.
fn ensure_pure_constant(
    expr: &Expr,
    enums: &BTreeMap<&str, &EnumDecl>,
    span: Span,
    context: &str,
) -> Result<(), DslError> {
    match expr {
        Expr::StringLit(_) | Expr::IntLit(_) | Expr::BoolLit(_) | Expr::Null => Ok(()),
        Expr::Member(root, _) => {
            if root == "state" || root == "event" {
                Err(DslError::new(
                    span,
                    format!(
                        "{context} must be a compile-time constant; `{root}.*` reads a mutable \
                         value and cannot be used as a default or invariant forbidden value"
                    ),
                ))
            } else if enums.contains_key(root.as_str()) {
                Ok(())
            } else {
                // Unknown scopes are diagnosed precisely by `check_expr`.
                Ok(())
            }
        }
        Expr::Ident(id) => Err(DslError::new(
            span,
            format!(
                "{context} must be a compile-time constant; bare identifier `{id}` is not allowed"
            ),
        )),
        Expr::Binary { left, right, .. } => {
            ensure_pure_constant(left, enums, span, context)?;
            ensure_pure_constant(right, enums, span, context)
        }
    }
}

fn collect_enums(spec: &ProtocolSpec) -> Result<BTreeMap<&str, &EnumDecl>, DslError> {
    let mut enums: BTreeMap<&str, &EnumDecl> = BTreeMap::new();
    for en in &spec.enums {
        if en.variants.is_empty() {
            return Err(DslError::new(
                en.span,
                format!("enum `{}` must declare at least one variant", en.name),
            ));
        }
        if enums.insert(en.name.as_str(), en).is_some() {
            return Err(DslError::new(
                en.span,
                format!("duplicate enum `{}`", en.name),
            ));
        }
    }
    Ok(enums)
}

fn collect_events<'a>(
    spec: &'a ProtocolSpec,
    enums: &BTreeMap<&str, &EnumDecl>,
) -> Result<BTreeMap<&'a str, &'a EventDecl>, DslError> {
    let mut events: BTreeMap<&str, &EventDecl> = BTreeMap::new();
    for ev in &spec.events {
        if events.insert(ev.name.as_str(), ev).is_some() {
            return Err(DslError::new(
                ev.span,
                format!("duplicate event `{}`", ev.name),
            ));
        }
        let mut fnames = BTreeSet::new();
        for f in &ev.fields {
            if !fnames.insert(f.name.as_str()) {
                return Err(DslError::new(
                    f.span,
                    format!("duplicate field `{}` in event `{}`", f.name, ev.name),
                ));
            }
            // `name: Option<T> optional` would lower to `Option<Option<T>>`
            // in Rust (the `optional` keyword adds the outer wrapper plus
            // `#[serde(default)]`), which the wire contract does not model.
            // The explicit `Option<T>` type already means "key required,
            // value may be null"; use the `optional` keyword alone (with a
            // concrete inner type) for "key may be absent".
            if f.optional && matches!(f.ty, TypeExpr::Option(_)) {
                return Err(DslError::new(
                    f.span,
                    format!(
                        "event `{}` field `{}` combines `optional` with an explicit `Option<T>` \
                         type; choose either `{}: T optional` (absent key allowed) or \
                         `{}: Option<T>` (key required, null allowed)",
                        ev.name, f.name, f.name, f.name
                    ),
                ));
            }
            check_type(&f.ty, enums, f.span)?;
        }
    }

    for ev in &spec.events {
        if let EventKind::OutcomeOf(effect) = &ev.kind {
            match events.get(effect.as_str()) {
                None => {
                    return Err(DslError::new(
                        ev.span,
                        format!("event `{}` references unknown effect `{effect}`", ev.name),
                    ));
                }
                Some(target) if target.kind != EventKind::Effect => {
                    return Err(DslError::new(
                        ev.span,
                        format!("outcome_of({effect}) must reference an `effect` event"),
                    ));
                }
                Some(_) => {}
            }
        }
    }
    Ok(events)
}

fn collect_state_fields<'a>(
    spec: &'a ProtocolSpec,
    enums: &BTreeMap<&str, &EnumDecl>,
) -> Result<BTreeMap<&'a str, &'a TypeExpr>, DslError> {
    let mut state_fields: BTreeMap<&str, &TypeExpr> = BTreeMap::new();
    for sf in &spec.state.fields {
        if state_fields.insert(sf.name.as_str(), &sf.ty).is_some() {
            return Err(DslError::new(
                sf.span,
                format!("duplicate state field `{}`", sf.name),
            ));
        }
        check_type(&sf.ty, enums, sf.span)?;
        // State defaults are baked into the generated `Default`/SQL init and
        // must be compile-time constants; a `state.*` default would be
        // self-referential and target-dependent.
        ensure_pure_constant(
            &sf.default,
            enums,
            sf.span,
            &format!("state field `{}` default", sf.name),
        )?;
        let default_ty = check_expr(&sf.default, None, &state_fields, enums, sf.span)?;
        if !types_compatible(&sf.ty, &default_ty) {
            return Err(DslError::new(
                sf.span,
                format!("default value type mismatch for state field `{}`", sf.name),
            ));
        }
    }
    Ok(state_fields)
}

fn check_folds(
    spec: &ProtocolSpec,
    events: &BTreeMap<&str, &EventDecl>,
    state_fields: &BTreeMap<&str, &TypeExpr>,
    enums: &BTreeMap<&str, &EnumDecl>,
) -> Result<(), DslError> {
    let mut fold_events = BTreeSet::new();
    for fold in &spec.folds {
        if !fold_events.insert(fold.event.as_str()) {
            return Err(DslError::new(
                fold.span,
                format!(
                    "duplicate `fold on {}` rule: each event may have at most one fold block",
                    fold.event
                ),
            ));
        }
        let Some(ev) = events.get(fold.event.as_str()) else {
            return Err(DslError::new(
                fold.span,
                format!("fold references unknown event `{}`", fold.event),
            ));
        };
        if let Some(guard) = &fold.guard {
            let gty = check_expr(guard, Some(ev), state_fields, enums, fold.span)?;
            if gty != ResolvedType::Concrete(TypeExpr::Bool) {
                return Err(DslError::new(
                    fold.span,
                    "`when` guard expression must evaluate to Bool",
                ));
            }
        }
        for assign in &fold.assignments {
            let Some(target_ty) = state_fields.get(assign.field.as_str()) else {
                return Err(DslError::new(
                    assign.span,
                    format!("unknown state field `{}` in fold assignment", assign.field),
                ));
            };
            let val_ty = check_expr(&assign.value, Some(ev), state_fields, enums, assign.span)?;
            if !types_compatible(target_ty, &val_ty) {
                return Err(DslError::new(
                    assign.span,
                    format!("type mismatch assigning to state field `{}`", assign.field),
                ));
            }
        }
    }
    Ok(())
}

fn check_invariants(
    spec: &ProtocolSpec,
    events: &BTreeMap<&str, &EventDecl>,
    state_fields: &BTreeMap<&str, &TypeExpr>,
    enums: &BTreeMap<&str, &EnumDecl>,
) -> Result<(), DslError> {
    let mut inv_names = BTreeSet::new();
    for inv in &spec.invariants {
        match inv {
            InvariantDecl::RequireOutcome {
                name,
                effect,
                outcome,
                span,
            } => {
                if !inv_names.insert(name.as_str()) {
                    return Err(DslError::new(
                        *span,
                        format!("duplicate invariant `{name}`"),
                    ));
                }
                let Some(eff_decl) = events.get(effect.as_str()) else {
                    return Err(DslError::new(*span, format!("unknown effect `{effect}`")));
                };
                if eff_decl.kind != EventKind::Effect {
                    return Err(DslError::new(
                        *span,
                        format!("`{effect}` must be declared as `event {effect} effect`"),
                    ));
                }
                let Some(out_decl) = events.get(outcome.as_str()) else {
                    return Err(DslError::new(*span, format!("unknown outcome `{outcome}`")));
                };
                if out_decl.kind != EventKind::OutcomeOf(effect.clone()) {
                    return Err(DslError::new(
                        *span,
                        format!("`{outcome}` must declare `outcome_of({effect})`"),
                    ));
                }
            }
            InvariantDecl::ForbidUnrecordedTransition { .. } => {
                check_forbid_unrecorded_transition(
                    spec,
                    &mut inv_names,
                    inv,
                    events,
                    state_fields,
                    enums,
                )?;
            }
        }
    }
    Ok(())
}

/// Validate one `forbid_unrecorded_transition` invariant: the forbidden value
/// must be a pure compile-time constant, its type must match the state field,
/// and no fold other than the recording event may write that field into the
/// forbidden value.
fn check_forbid_unrecorded_transition<'a>(
    spec: &ProtocolSpec,
    inv_names: &mut BTreeSet<&'a str>,
    inv: &'a InvariantDecl,
    events: &BTreeMap<&str, &EventDecl>,
    state_fields: &BTreeMap<&str, &TypeExpr>,
    enums: &BTreeMap<&str, &EnumDecl>,
) -> Result<(), DslError> {
    let InvariantDecl::ForbidUnrecordedTransition {
        name,
        field,
        value,
        required_event,
        span,
    } = inv
    else {
        unreachable!("check_forbid_unrecorded_transition dispatches only this variant");
    };
    let span = *span;
    if !inv_names.insert(name.as_str()) {
        return Err(DslError::new(span, format!("duplicate invariant `{name}`")));
    }
    let Some(field_ty) = state_fields.get(field.as_str()) else {
        return Err(DslError::new(
            span,
            format!("unknown state field `{field}` in invariant `{name}`"),
        ));
    };
    if !events.contains_key(required_event.as_str()) {
        return Err(DslError::new(
            span,
            format!("unknown required event `{required_event}` in invariant `{name}`"),
        ));
    }
    // The forbidden value must be a sound compile-time constant; a
    // `state.*`/`event.*` operand (e.g. `phase == state.other`) would make the
    // invariant's target itself mutable.
    ensure_pure_constant(
        value,
        enums,
        span,
        &format!("`forbid_unrecorded_transition` invariant `{name}` forbidden value"),
    )?;
    let val_ty = check_expr(value, None, state_fields, enums, span)?;
    if !types_compatible(field_ty, &val_ty) {
        return Err(DslError::new(
            span,
            format!("type mismatch in invariant `{name}` for field `{field}`"),
        ));
    }
    // Static §14 proof: no other event handler may transition `field` into
    // the forbidden `value` without recording `required_event`. A write is
    // accepted only when its RHS is a constant provably disjoint from the
    // forbidden value (e.g. `phase = Working` while the forbidden value is
    // `Stopped`); an equal constant is a direct violation, and any dynamic or
    // unprovable RHS is rejected conservatively.
    for fold in &spec.folds {
        if &fold.event == required_event {
            continue;
        }
        for assign in fold.assignments.iter().filter(|a| &a.field == field) {
            match classify_forbidden_write(&assign.value, value) {
                ForbiddenWrite::Matches => {
                    return Err(DslError::new(
                        fold.span,
                        format!(
                            "causal invariant `{name}` violated: `fold on {}` transitions `{field}` without recording `{required_event}`",
                            fold.event
                        ),
                    ));
                }
                ForbiddenWrite::Unproven => {
                    return Err(DslError::new(
                        assign.span,
                        format!(
                            "causal invariant `{name}` violated: `fold on {}` writes `{field}` with a dynamic or non-disjoint value that may equal `{}`; only `fold on {required_event}` may enter that state",
                            fold.event,
                            expr_display(value)
                        ),
                    ));
                }
                ForbiddenWrite::ProvablyDisjoint => {}
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedType {
    Concrete(TypeExpr),
    Null,
}

/// Result of proving whether an assignment RHS can produce an invariant's
/// forbidden value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForbiddenWrite {
    /// The RHS is a constant equal to the forbidden value.
    Matches,
    /// The RHS is a constant provably different from the forbidden value.
    ProvablyDisjoint,
    /// The RHS is dynamic or the forbidden value is not a constant.
    Unproven,
}

/// A compile-time constant scalar/enum value used by the causal invariant
/// proof.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConstantValue {
    /// String literal.
    String(String),
    /// Integer literal.
    Int(i64),
    /// Boolean literal.
    Bool(bool),
    /// `null`.
    Null,
    /// `EnumName.Variant`.
    Enum {
        /// Declared enum identifier.
        enum_name: String,
        /// Declared variant identifier.
        variant: String,
    },
}

/// Classify an assignment RHS against the invariant's forbidden value.
fn classify_forbidden_write(rhs: &Expr, forbidden: &Expr) -> ForbiddenWrite {
    let Some(rhs_const) = constant_value(rhs) else {
        return ForbiddenWrite::Unproven;
    };
    let Some(forbidden_const) = constant_value(forbidden) else {
        return ForbiddenWrite::Unproven;
    };
    if rhs_const == forbidden_const {
        ForbiddenWrite::Matches
    } else {
        ForbiddenWrite::ProvablyDisjoint
    }
}

/// Extract a constant value from an expression, returning `None` for dynamic
/// expressions (event/state reads, identifiers, or compound expressions).
fn constant_value(expr: &Expr) -> Option<ConstantValue> {
    match expr {
        Expr::StringLit(s) => Some(ConstantValue::String(s.clone())),
        Expr::IntLit(n) => Some(ConstantValue::Int(*n)),
        Expr::BoolLit(b) => Some(ConstantValue::Bool(*b)),
        Expr::Null => Some(ConstantValue::Null),
        Expr::Member(root, member) => {
            // Only `Enum.Variant` member references are constants;
            // `event.field` / `state.field` are dynamic.
            if root == "event" || root == "state" {
                None
            } else {
                Some(ConstantValue::Enum {
                    enum_name: root.clone(),
                    variant: member.clone(),
                })
            }
        }
        Expr::Ident(_) | Expr::Binary { .. } => None,
    }
}

/// Render a small human-readable form of an expression for diagnostics.
fn expr_display(expr: &Expr) -> String {
    match expr {
        Expr::StringLit(s) => format!("\"{s}\""),
        Expr::IntLit(n) => n.to_string(),
        Expr::BoolLit(b) => b.to_string(),
        Expr::Null => "null".to_string(),
        Expr::Member(root, member) => format!("{root}.{member}"),
        Expr::Ident(id) => id.clone(),
        Expr::Binary { op, left, right } => {
            let sym = match op {
                BinOp::Eq => "==",
                BinOp::Ne => "!=",
                BinOp::And => "and",
                BinOp::Or => "or",
            };
            format!("({} {sym} {})", expr_display(left), expr_display(right))
        }
    }
}

fn check_type(
    ty: &TypeExpr,
    enums: &BTreeMap<&str, &EnumDecl>,
    span: Span,
) -> Result<(), DslError> {
    match ty {
        TypeExpr::Option(inner) => {
            if matches!(inner.as_ref(), TypeExpr::Option(_)) {
                return Err(DslError::new(
                    span,
                    "nested `Option<Option<T>>` types are not supported; use a single \
                     `Option<T>` layer (explicit JSON `null` expresses absence)",
                ));
            }
            check_type(inner, enums, span)
        }
        TypeExpr::List(inner) => check_type(inner, enums, span),
        TypeExpr::Named(name) if !enums.contains_key(name.as_str()) => {
            Err(DslError::new(span, format!("unknown type `{name}`")))
        }
        _ => Ok(()),
    }
}

/// Audit the normalized Rust identifier namespace of the generated artifact.
///
/// The Rust codegen renders every DSL field through `rust_field_ident`
/// (raw spelling → snake_case, keyword escaping) and every event/enum variant
/// through `to_pascal`. Two distinct DSL spellings that normalize to the same
/// Rust identifier (e.g. state fields `taskId` and `task_id`, or event names
/// `taskUpdated` and `task_updated`) would produce a duplicate struct field or
/// enum variant and fail the generated crate's compile. The SQL and TS
/// targets keep the RAW spelling as the wire/column name, so this audit is
/// the only place that catches the Rust-side collision.
fn check_rust_identifier_collisions(spec: &ProtocolSpec) -> Result<(), DslError> {
    use crate::fold::codegen_rust::{rust_field_ident, to_pascal};

    // Top-level generated type names: the state struct uses `state.name`
    // verbatim, the event enum uses `{protocol.name}Event`, and each enum
    // declaration uses its raw name as `pub enum <name>`.
    let mut type_names: BTreeMap<String, Span> = BTreeMap::new();
    let mut note_type = |name: &str, span: Span, kind: &str| -> Result<(), DslError> {
        if let Some(prev_span) = type_names.get(name) {
            return Err(DslError::new(
                span,
                format!(
                    "{kind} type name `{name}` collides with an earlier generated Rust type \
                     (span {prev_span:?}); rename the declaration so the generated Rust types \
                     are unique"
                ),
            ));
        }
        type_names.insert(name.to_string(), span);
        Ok(())
    };
    note_type(&spec.state.name, spec.state.span, "state")?;
    note_type(
        &format!("{}Event", spec.name),
        spec.span,
        "protocol event enum",
    )?;
    for en in &spec.enums {
        note_type(&en.name, en.span, "enum")?;
    }

    // State struct fields share one namespace.
    let mut state_idents: BTreeMap<String, Span> = BTreeMap::new();
    for sf in &spec.state.fields {
        let ident = rust_field_ident(&sf.name);
        if let Some(prev) = state_idents.get(&ident) {
            return Err(DslError::new(
                sf.span,
                format!(
                    "state field `{}` normalizes to Rust identifier `{ident}`, which collides \
                     with an earlier state field (span {prev:?}); use distinct spellings such as \
                     `taskId` and `task_id` only when their normalized idents differ",
                    sf.name
                ),
            ));
        }
        state_idents.insert(ident, sf.span);
    }

    // Each event is a struct variant; its fields share that variant's
    // namespace. Across events the variant NAMES share the `{Proto}Event`
    // enum namespace.
    let mut event_variants: BTreeMap<String, Span> = BTreeMap::new();
    for ev in &spec.events {
        let variant = to_pascal(&ev.name);
        if let Some(prev) = event_variants.get(&variant) {
            return Err(DslError::new(
                ev.span,
                format!(
                    "event `{}` normalizes to Rust enum variant `{variant}`, which collides \
                     with an earlier event (span {prev:?}); distinct wire names must map to \
                     distinct PascalCase variant names",
                    ev.name
                ),
            ));
        }
        event_variants.insert(variant, ev.span);

        let mut field_idents: BTreeMap<String, Span> = BTreeMap::new();
        for f in &ev.fields {
            let ident = rust_field_ident(&f.name);
            if let Some(prev) = field_idents.get(&ident) {
                return Err(DslError::new(
                    f.span,
                    format!(
                        "event `{}` field `{}` normalizes to Rust identifier `{ident}`, which \
                         collides with an earlier field in the same event (span {prev:?})",
                        ev.name, f.name
                    ),
                ));
            }
            field_idents.insert(ident, f.span);
        }
    }

    // Variants within one enum share that enum's namespace.
    for en in &spec.enums {
        let mut variant_idents: BTreeSet<String> = BTreeSet::new();
        for v in &en.variants {
            let pascal = to_pascal(v);
            if !variant_idents.insert(pascal.clone()) {
                return Err(DslError::new(
                    en.span,
                    format!(
                        "enum `{}` variants `{v}` and another spelling normalize to the same Rust \
                         variant `{pascal}`; rename one so generated variants are unique",
                        en.name
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn check_expr(
    expr: &Expr,
    event: Option<&EventDecl>,
    state_fields: &BTreeMap<&str, &TypeExpr>,
    enums: &BTreeMap<&str, &EnumDecl>,
    span: Span,
) -> Result<ResolvedType, DslError> {
    match expr {
        Expr::StringLit(_) => Ok(ResolvedType::Concrete(TypeExpr::String)),
        Expr::IntLit(_) => Ok(ResolvedType::Concrete(TypeExpr::Int)),
        Expr::BoolLit(_) => Ok(ResolvedType::Concrete(TypeExpr::Bool)),
        Expr::Null => Ok(ResolvedType::Null),
        Expr::Member(root, member) => match root.as_str() {
            "event" => {
                let Some(ev) = event else {
                    return Err(DslError::new(
                        span,
                        "`event.*` cannot be used outside a `fold` rule",
                    ));
                };
                let Some(f) = ev.fields.iter().find(|f| &f.name == member) else {
                    return Err(DslError::new(
                        span,
                        format!("event `{}` has no field `{member}`", ev.name),
                    ));
                };
                if f.optional {
                    Ok(ResolvedType::Concrete(TypeExpr::Option(Box::new(
                        f.ty.clone(),
                    ))))
                } else {
                    Ok(ResolvedType::Concrete(f.ty.clone()))
                }
            }
            "state" => {
                let Some(ty) = state_fields.get(member.as_str()) else {
                    return Err(DslError::new(
                        span,
                        format!("state has no field `{member}`"),
                    ));
                };
                Ok(ResolvedType::Concrete((*ty).clone()))
            }
            enum_name => {
                let Some(en) = enums.get(enum_name) else {
                    return Err(DslError::new(
                        span,
                        format!("unknown scope or enum `{enum_name}`"),
                    ));
                };
                if !en.variants.iter().any(|v| v == member) {
                    return Err(DslError::new(
                        span,
                        format!("enum `{enum_name}` has no variant `{member}`"),
                    ));
                }
                Ok(ResolvedType::Concrete(TypeExpr::Named(
                    enum_name.to_string(),
                )))
            }
        },
        Expr::Ident(name) => Err(DslError::new(
            span,
            format!(
                "unscoped identifier `{name}`; use `event.{name}`, `state.{name}`, or `Enum.Variant`"
            ),
        )),
        Expr::Binary { op, left, right } => {
            let lt = check_expr(left, event, state_fields, enums, span)?;
            let rt = check_expr(right, event, state_fields, enums, span)?;
            match op {
                BinOp::Eq | BinOp::Ne => {
                    if !resolved_compatible(&lt, &rt) {
                        return Err(DslError::new(span, "incompatible types in comparison"));
                    }
                    Ok(ResolvedType::Concrete(TypeExpr::Bool))
                }
                BinOp::And | BinOp::Or => {
                    if lt != ResolvedType::Concrete(TypeExpr::Bool)
                        || rt != ResolvedType::Concrete(TypeExpr::Bool)
                    {
                        return Err(DslError::new(
                            span,
                            "logical operator requires Bool operands",
                        ));
                    }
                    Ok(ResolvedType::Concrete(TypeExpr::Bool))
                }
            }
        }
    }
}

fn types_compatible(expected: &TypeExpr, actual: &ResolvedType) -> bool {
    match actual {
        ResolvedType::Null => matches!(expected, TypeExpr::Option(_)),
        ResolvedType::Concrete(act) => match expected {
            TypeExpr::Option(inner) => inner.as_ref() == act || expected == act,
            TypeExpr::CommitId => matches!(act, TypeExpr::CommitId | TypeExpr::String),
            TypeExpr::TimestampMs => matches!(act, TypeExpr::TimestampMs | TypeExpr::Int),
            _ => expected == act,
        },
    }
}

fn resolved_compatible(a: &ResolvedType, b: &ResolvedType) -> bool {
    match (a, b) {
        (ResolvedType::Null, ResolvedType::Concrete(t))
        | (ResolvedType::Concrete(t), ResolvedType::Null) => matches!(t, TypeExpr::Option(_)),
        (ResolvedType::Null, ResolvedType::Null) => true,
        (ResolvedType::Concrete(x), ResolvedType::Concrete(y)) => {
            types_compatible(x, &ResolvedType::Concrete(y.clone()))
                || types_compatible(y, &ResolvedType::Concrete(x.clone()))
        }
    }
}
