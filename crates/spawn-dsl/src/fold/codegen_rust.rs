//! Rust ADT and pure fold reducer generator for `FoldSpec`.
//!
//! The generated `apply` reducer matches the TypeScript object-literal and
//! PostgreSQL function semantics: when an assignment RHS reads `state.*`, a
//! per-arm snapshot binding (`_dsl_prev`, or `_dsl_prev_0` when an event
//! field normalizes to that name) is taken at the top of the event arm and
//! those reads reference the snapshot, so all assignments in one fold block
//! observe the pre-event state. Equality between an `Option<T>` operand and
//! a concrete `T` operand is rendered with pure borrows
//! (`opt.as_ref() == Some(&place)` / `opt.as_deref() == Some("lit")`), so no
//! non-Copy value is moved out of `&mut self` and no alignment clone is
//! emitted. Required explicit `Option<T>` event fields carry a
//! `deserialize_with` helper that makes a missing JSON key fail while an
//! explicit `null` decodes to `None`; numeric wire fields are range-checked
//! against the shared safe-integer domain at the serde boundary.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::fold::ast::{BinOp, EnumDecl, EventDecl, Expr, FieldDecl, ProtocolSpec, TypeExpr};
use crate::fold::codegen_sql::to_snake;

/// Which generated serde boundary helper a field needs.
///
/// Declaration order doubles as the emission order in
/// [`emit_serde_helpers`] (a `BTreeSet` iterates in `Ord` order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SerdeHelper {
    /// Generic required-`Option<T>` presence decoder (missing key errors).
    RequiredOption,
    /// `i64` scalar with safe-integer range check.
    SafeI64,
    /// `Option<i64>` with safe-integer range check (null passes through).
    SafeOptI64,
    /// `Vec<i64>` with per-element safe-integer check.
    SafeVecI64,
    /// `Option<Vec<i64>>` with per-element check (null passes through).
    SafeOptVecI64,
}

impl SerdeHelper {
    fn name(self) -> &'static str {
        match self {
            SerdeHelper::RequiredOption => "dsl_deser_required_option",
            SerdeHelper::SafeI64 => "dsl_deser_safe_i64",
            SerdeHelper::SafeOptI64 => "dsl_deser_safe_opt_i64",
            SerdeHelper::SafeVecI64 => "dsl_deser_safe_vec_i64",
            SerdeHelper::SafeOptVecI64 => "dsl_deser_safe_opt_vec_i64",
        }
    }
}

fn is_numeric_scalar(ty: &TypeExpr) -> bool {
    matches!(ty, TypeExpr::Int | TypeExpr::TimestampMs)
}

/// Helper needed for an EVENT field's emitted serde shape.
///
/// The `optional` keyword emits `Option<T>` plus `#[serde(default)]` (absent
/// key → `None`); a required explicit `Option<T>` keeps no default and needs
/// the presence-preserving `deserialize_with`. Numeric shapes additionally
/// enforce the safe-integer domain.
fn event_field_helper(f: &FieldDecl) -> Option<SerdeHelper> {
    if f.optional {
        return numeric_option_helper(&f.ty);
    }
    match &f.ty {
        TypeExpr::Option(inner) => match inner.as_ref() {
            ty if is_numeric_scalar(ty) => Some(SerdeHelper::SafeOptI64),
            TypeExpr::List(li) if is_numeric_scalar(li) => Some(SerdeHelper::SafeOptVecI64),
            _ => Some(SerdeHelper::RequiredOption),
        },
        ty if is_numeric_scalar(ty) => Some(SerdeHelper::SafeI64),
        TypeExpr::List(inner) if is_numeric_scalar(inner) => Some(SerdeHelper::SafeVecI64),
        _ => None,
    }
}

/// Helper for an `Option<Numeric>` / `Option<List<Numeric>>` shape produced
/// by the `optional` keyword wrapping a numeric declared type.
fn numeric_option_helper(ty: &TypeExpr) -> Option<SerdeHelper> {
    match ty {
        ty if is_numeric_scalar(ty) => Some(SerdeHelper::SafeOptI64),
        TypeExpr::List(inner) if is_numeric_scalar(inner) => Some(SerdeHelper::SafeOptVecI64),
        _ => None,
    }
}

/// Helper needed for a STATE field's serde shape (defense at the state
/// wire/round-trip boundary; state `Option<T>` presence is not required).
fn state_field_helper(ty: &TypeExpr) -> Option<SerdeHelper> {
    match ty {
        ty if is_numeric_scalar(ty) => Some(SerdeHelper::SafeI64),
        TypeExpr::Option(inner) => match inner.as_ref() {
            ty if is_numeric_scalar(ty) => Some(SerdeHelper::SafeOptI64),
            TypeExpr::List(li) if is_numeric_scalar(li) => Some(SerdeHelper::SafeOptVecI64),
            _ => None,
        },
        TypeExpr::List(inner) if is_numeric_scalar(inner) => Some(SerdeHelper::SafeVecI64),
        _ => None,
    }
}

/// Collect the distinct serde helpers referenced by the spec's event and
/// state fields; only these are emitted so the `include!`d artifact stays
/// dead-code/clippy clean.
fn collect_helper_needs(spec: &ProtocolSpec) -> BTreeSet<SerdeHelper> {
    let mut need = BTreeSet::new();
    for ev in &spec.events {
        for f in &ev.fields {
            if let Some(h) = event_field_helper(f) {
                need.insert(h);
            }
        }
    }
    for sf in &spec.state.fields {
        if let Some(h) = state_field_helper(&sf.ty) {
            need.insert(h);
        }
    }
    need
}

/// Emit the serde boundary helpers contained in `need`, in the fixed
/// declaration order of [`SerdeHelper`].
#[allow(clippy::too_many_lines)] // one raw-string block per helper shape
fn emit_serde_helpers(out: &mut String, need: &BTreeSet<SerdeHelper>) {
    if need.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "/// Generated serde boundary helpers (safe-integer domain + Option presence)."
    );
    if need.contains(&SerdeHelper::RequiredOption) {
        out.push_str(
            r#"/// Decoder for a required explicit `Option<T>` event field.
///
/// Attached with `#[serde(deserialize_with = "dsl_deser_required_option")]`
/// to an `Option<T>` field that has NO `#[serde(default)]`. Serde derive's
/// implicit missing-key-to-`None` rule applies to plain `Option<T>` fields;
/// replacing the deserializer makes an absent key fail with `missing field`,
/// while an explicit JSON `null` still decodes to `None` (triple-parity with
/// the TypeScript `hasOwnProperty` check and the SQL `payload ? key` guard).
fn dsl_deser_required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}
"#,
        );
    }
    if need.contains(&SerdeHelper::SafeI64) {
        out.push_str(
            r#"/// Decode an `i64` wire scalar and reject values outside the shared
/// JavaScript safe-integer range `[-(2^53-1), 2^53-1]`.
fn dsl_deser_safe_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    if !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&value) {
        return Err(D::Error::custom(format!(
            "integer {value} is outside the safe-integer range [-9007199254740991, 9007199254740991]"
        )));
    }
    Ok(value)
}
"#,
        );
    }
    if need.contains(&SerdeHelper::SafeOptI64) {
        out.push_str(
            r#"/// Decode an `Option<i64>` wire scalar; explicit `null` stays `None` and
/// present integers must be inside the safe-integer range.
fn dsl_deser_safe_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<i64>::deserialize(deserializer)?;
    if let Some(n) = value
        && !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&n)
    {
        return Err(D::Error::custom(format!(
            "integer {n} is outside the safe-integer range [-9007199254740991, 9007199254740991]"
        )));
    }
    Ok(value)
}
"#,
        );
    }
    if need.contains(&SerdeHelper::SafeVecI64) {
        out.push_str(
            r#"/// Decode a `Vec<i64>` wire list and check every element against the
/// safe-integer range.
fn dsl_deser_safe_vec_i64<'de, D>(deserializer: D) -> Result<Vec<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Vec::<i64>::deserialize(deserializer)?;
    for n in &value {
        if !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(n) {
            return Err(D::Error::custom(format!(
                "integer {n} is outside the safe-integer range [-9007199254740991, 9007199254740991]"
            )));
        }
    }
    Ok(value)
}
"#,
        );
    }
    if need.contains(&SerdeHelper::SafeOptVecI64) {
        out.push_str(
            r#"/// Decode an `Option<Vec<i64>>` wire list; explicit `null` stays `None`
/// and every present element must be a safe integer.
fn dsl_deser_safe_opt_vec_i64<'de, D>(deserializer: D) -> Result<Option<Vec<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Vec<i64>>::deserialize(deserializer)?;
    if let Some(list) = &value {
        for n in list {
            if !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(n) {
                return Err(D::Error::custom(format!(
                    "integer {n} is outside the safe-integer range [-9007199254740991, 9007199254740991]"
                )));
            }
        }
    }
    Ok(value)
}
"#,
        );
    }
    let _ = writeln!(out);
}

/// Emit pure Rust `serde` types (`Event`, `State`, enums) and `apply()` reducer.
pub fn emit_rust(spec: &ProtocolSpec) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Generated by spawn-dsl FoldSpec ({} v{})",
        spec.name, spec.version
    );
    let need = collect_helper_needs(spec);
    let _ = writeln!(out, "use serde::{{Deserialize, Serialize}};");
    if !need.is_empty() {
        // Brings `serde::de::Error::custom` into scope for the helpers below.
        let _ = writeln!(out, "use serde::de::Error as _;");
    }
    let _ = writeln!(out);

    emit_serde_helpers(&mut out, &need);
    emit_rust_enums(&mut out, spec);
    emit_rust_events(&mut out, spec);
    emit_rust_state(&mut out, spec);
    emit_rust_apply(&mut out, spec);
    out
}

fn emit_rust_enums(out: &mut String, spec: &ProtocolSpec) {
    for en in &spec.enums {
        let _ = writeln!(
            out,
            "/// Protocol enum `{}`.\n#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]\npub enum {} {{",
            en.name, en.name
        );
        for v in &en.variants {
            let pascal = to_pascal(v);
            // The wire value is the snake_case rendering of the DSL variant
            // (identical to the TS union values and SQL enum labels); an
            // explicit per-variant rename keeps this true even when the DSL
            // spelling is already snake_case or contains digits.
            let wire = to_snake(v);
            let _ = writeln!(
                out,
                "    /// `{pascal}` variant.\n    #[serde(rename = \"{wire}\")]\n    {pascal},"
            );
        }
        let _ = writeln!(out, "}}\n");
    }
}

/// Render a DSL field/state name as a safe Rust identifier.
///
/// The Rust identifier is the snake_case rendering (so shipped snake_case
/// specs keep their exact struct field names and `spawn-core` construction
/// sites compile unchanged); names that collide with Rust keywords get a
/// raw-identifier `r#` prefix. The JSON wire name is carried separately by
/// `#[serde(rename = ...)]` using the RAW DSL spelling, giving one wire-name
/// mapping across Rust/TypeScript/SQL.
///
/// `pub(crate)` so the fold checker can run the same normalization when
/// auditing normalized-identifier collisions (`taskId` vs `task_id`).
pub(crate) fn rust_field_ident(name: &str) -> String {
    let snake = to_snake(name);
    if RUST_KEYWORDS.contains(&snake.as_str()) {
        format!("r#{snake}")
    } else {
        snake
    }
}

/// Rust 2021 keywords plus the common reserved words that cannot be used as
/// bare field identifiers.
const RUST_KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn", "for",
    "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
    "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where",
    "while", "async", "await", "dyn", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "typeof", "unsized", "virtual", "yield", "try",
];

fn emit_rust_events(out: &mut String, spec: &ProtocolSpec) {
    let _ = writeln!(
        out,
        "/// Wire events for the `{}` protocol.\n#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]\n#[serde(tag = \"kind\")]\npub enum {}Event {{",
        spec.name, spec.name
    );
    for ev in &spec.events {
        let variant = to_pascal(&ev.name);
        // The wire `kind` value is the RAW DSL event spelling (snake_case for
        // shipped specs, camelCase for new ones), matching the TypeScript
        // discriminated union and the SQL `ev.kind` literal exactly.
        let wire_kind = &ev.name;
        let _ = writeln!(out, "    /// `{wire_kind}` event payload.");
        let _ = writeln!(out, "    #[serde(rename = \"{wire_kind}\")]");
        if ev.fields.is_empty() {
            let _ = writeln!(out, "    {variant},");
        } else {
            let _ = writeln!(out, "    {variant} {{");
            for f in &ev.fields {
                let rty = if f.optional {
                    format!("Option<{}>", rust_type(&f.ty))
                } else {
                    rust_type(&f.ty)
                };
                let ident = rust_field_ident(&f.name);
                let wire_field = &f.name;
                // The `optional` keyword is the only wire shape that permits
                // an ABSENT key (alongside null and the inner type). A required
                // explicit `Option<T>` field keeps no `default`, so serde
                // still requires the key (matching the TS
                // `hasOwnProperty` check). `Option<T>::default()` is `None`.
                let default_attr = if f.optional {
                    "\n        #[serde(default)]"
                } else {
                    ""
                };
                // Boundary helpers enforce the safe-integer domain and, for
                // required explicit `Option<T>`, presence of the JSON key.
                let deser_attr = match event_field_helper(f) {
                    Some(helper) => format!(
                        "\n        #[serde(deserialize_with = \"{}\")]",
                        helper.name()
                    ),
                    None => String::new(),
                };
                let _ = writeln!(
                    out,
                    "        /// Event field `{wire_field}` (Rust identifier `{ident}`).\n        #[serde(rename = \"{wire_field}\")]{default_attr}{deser_attr}\n        {ident}: {rty},"
                );
            }
            let _ = writeln!(out, "    }},");
        }
    }
    let _ = writeln!(out, "}}\n");
}

fn emit_rust_state(out: &mut String, spec: &ProtocolSpec) {
    let state_name = &spec.state.name;
    let _ = writeln!(
        out,
        "/// Folded protocol view state `{state_name}`.\n#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]\npub struct {state_name} {{"
    );
    for sf in &spec.state.fields {
        let ident = rust_field_ident(&sf.name);
        let wire_field = &sf.name;
        let deser_attr = match state_field_helper(&sf.ty) {
            Some(helper) => format!("\n    #[serde(deserialize_with = \"{}\")]", helper.name()),
            None => String::new(),
        };
        let _ = writeln!(
            out,
            "    /// State field `{wire_field}` (Rust identifier `{ident}`).\n    #[serde(rename = \"{wire_field}\")]{deser_attr}\n    pub {ident}: {},",
            rust_type(&sf.ty)
        );
    }
    let _ = writeln!(out, "}}\n");

    let _ = writeln!(
        out,
        "impl Default for {state_name} {{\n    fn default() -> Self {{\n        Self {{"
    );
    for sf in &spec.state.fields {
        let ident = rust_field_ident(&sf.name);
        let _ = writeln!(out, "            {ident}: {},", rust_default_expr(sf, spec));
    }
    let _ = writeln!(out, "        }}\n    }}\n}}\n");
}

/// Render a state field's `Default` value, coercing a concrete default into
/// an `Option<T>` field with `Some(..)` (a `null` default stays `None`).
fn rust_default_expr(sf: &crate::fold::ast::StateFieldDecl, spec: &ProtocolSpec) -> String {
    // Defaults are pure constants (the checker rejects state/event reads), so
    // the snapshot name is never consulted in `Current` mode.
    let rendered = rust_expr(
        &sf.default,
        spec,
        None,
        StateReceiver::Current,
        true,
        "_dsl_prev",
    );
    if matches!(sf.ty, TypeExpr::Option(_)) && !matches!(sf.default, Expr::Null) {
        format!("Some({rendered})")
    } else {
        rendered
    }
}

fn emit_rust_apply(out: &mut String, spec: &ProtocolSpec) {
    let state_name = &spec.state.name;
    let _ = writeln!(
        out,
        "impl {state_name} {{\n    /// Apply one [`{}Event`] to mutate `{state_name}` deterministically.\n    #[allow(clippy::used_underscore_binding, clippy::too_many_lines)]\n    pub fn apply(&mut self, event: &{}Event) {{\n        match event {{",
        spec.name, spec.name
    );
    let mut handled_events = BTreeSet::new();
    for fold in &spec.folds {
        handled_events.insert(fold.event.as_str());
        let ev_decl = spec.events.iter().find(|e| e.name == fold.event);
        let variant = to_pascal(&fold.event);

        let mut referenced = BTreeSet::new();
        if let Some(guard) = &fold.guard {
            collect_event_refs(guard, &mut referenced);
        }
        for assign in &fold.assignments {
            collect_event_refs(&assign.value, &mut referenced);
        }

        let pat_str = format_event_pattern(ev_decl, &referenced);
        if pat_str.is_empty() {
            let _ = writeln!(out, "            {}Event::{variant} => {{", spec.name);
        } else {
            let _ = writeln!(
                out,
                "            {}Event::{variant} {pat_str} => {{",
                spec.name
            );
        }

        // Simultaneous-assignment snapshot: assignment RHS reads of state
        // must see the pre-event state, exactly like the TS object literal
        // and the SQL `_p<idx>` snapshots. The binding name is chosen per arm
        // so it never shadows a bound event field (a DSL field literally
        // named `prev` must keep binding as `prev`).
        let snap = alloc_snapshot_name(ev_decl);
        let needs_prev = fold
            .assignments
            .iter()
            .any(|assign| expr_reads_state(&assign.value));
        if needs_prev {
            let _ = writeln!(out, "                let {snap} = self.clone();");
        }

        let indent = if let Some(guard) = &fold.guard {
            let cond = rust_expr(guard, spec, ev_decl, StateReceiver::Current, true, &snap);
            let _ = writeln!(out, "                if {cond} {{");
            "                    "
        } else {
            "                "
        };
        for assign in &fold.assignments {
            let ftype = spec
                .state
                .fields
                .iter()
                .find(|f| f.name == assign.field)
                .map(|f| &f.ty);
            let assigned = rust_assign_expr(&assign.value, ev_decl, ftype, spec, &snap);
            let target = rust_field_ident(&assign.field);
            if let Some(source) = assigned.clone_from {
                let _ = writeln!(out, "{indent}self.{target}.clone_from({source});");
            } else {
                let _ = writeln!(out, "{indent}self.{target} = {};", assigned.value);
            }
        }
        if fold.guard.is_some() {
            let _ = writeln!(out, "                }}");
        }
        let _ = writeln!(out, "            }}");
    }
    if spec
        .events
        .iter()
        .any(|ev| !handled_events.contains(ev.name.as_str()))
    {
        let _ = writeln!(out, "            _ => {{}}");
    }
    let _ = writeln!(out, "        }}\n    }}\n}}");
}

/// Choose the per-arm pre-event snapshot binding name.
///
/// The preferred `_dsl_prev` is used unless the event declares a field whose
/// Rust identifier collides with it (for example a DSL field named
/// `_dsl_prev`); in that case deterministic `_dsl_prev_0`, `_dsl_prev_1`, …
/// candidates are tried against every event field identifier. The snapshot
/// is a local binding in the arm body and the match pattern binds the event
/// fields, so avoiding those idents prevents shadowing and the resulting
/// clippy `shadow_unrelated`/`used_underscore_binding` noise.
fn alloc_snapshot_name(ev: Option<&EventDecl>) -> String {
    const BASE: &str = "_dsl_prev";
    let mut taken: BTreeSet<String> = BTreeSet::new();
    if let Some(ev) = ev {
        for f in &ev.fields {
            taken.insert(rust_field_ident(&f.name));
        }
    }
    if !taken.contains(BASE) {
        return BASE.to_string();
    }
    for i in 0..10_000u32 {
        let candidate = format!("{BASE}_{i}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    "_dsl_prev_snapshot".to_string()
}

/// Which receiver a `state.<field>` member resolves to in generated Rust.
#[derive(Clone, Copy)]
enum StateReceiver {
    /// `self.<field>` — pre-mutation guard evaluation.
    Current,
    /// `prev.<field>` — the per-arm pre-event clone in assignment RHS.
    Snapshot,
}

fn collect_event_refs(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::Member(root, member) if root == "event" => {
            out.insert(member.clone());
        }
        Expr::Binary { left, right, .. } => {
            collect_event_refs(left, out);
            collect_event_refs(right, out);
        }
        _ => {}
    }
}

/// Whether an expression reads any `state.<field>` member.
fn expr_reads_state(expr: &Expr) -> bool {
    match expr {
        Expr::Member(root, _) => root == "state",
        Expr::Binary { left, right, .. } => expr_reads_state(left) || expr_reads_state(right),
        _ => false,
    }
}

/// Declared DSL type of an expression operand (mirrors the checker's
/// resolution enough for comparison/assignment `Option` wrapping).
fn expr_decl_type(expr: &Expr, spec: &ProtocolSpec, ev: Option<&EventDecl>) -> Option<TypeExpr> {
    match expr {
        Expr::StringLit(_) => Some(TypeExpr::String),
        Expr::IntLit(_) => Some(TypeExpr::Int),
        Expr::BoolLit(_) | Expr::Binary { .. } => Some(TypeExpr::Bool),
        Expr::Null | Expr::Ident(_) => None,
        Expr::Member(root, member) => match root.as_str() {
            "event" => ev
                .and_then(|e| e.fields.iter().find(|f| &f.name == member))
                .map(|f| {
                    if f.optional {
                        TypeExpr::Option(Box::new(f.ty.clone()))
                    } else {
                        f.ty.clone()
                    }
                }),
            "state" => spec
                .state
                .fields
                .iter()
                .find(|f| &f.name == member)
                .map(|f| f.ty.clone()),
            enum_name => spec
                .enums
                .iter()
                .find(|e| e.name == enum_name)
                .map(|_| TypeExpr::Named(enum_name.to_string())),
        },
    }
}

fn format_event_pattern(ev_decl: Option<&EventDecl>, referenced: &BTreeSet<String>) -> String {
    let Some(ev) = ev_decl else {
        return String::new();
    };
    if ev.fields.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = ev
        .fields
        .iter()
        .filter(|f| referenced.contains(&f.name))
        .map(|f| rust_field_ident(&f.name))
        .collect();
    if parts.len() < ev.fields.len() {
        parts.push("..".to_string());
    }
    format!("{{ {} }}", parts.join(", "))
}

/// Whether a concrete (non-`Option`/non-`List`) DSL type is `Copy` in the
/// generated Rust. Protocol enums derive `Copy`; scalars are `Copy`.
fn is_copy_field(ty: &TypeExpr, enums: &[EnumDecl]) -> bool {
    match ty {
        TypeExpr::Int | TypeExpr::TimestampMs | TypeExpr::Bool => true,
        TypeExpr::Named(name) => enums.iter().any(|e| &e.name == name),
        _ => false,
    }
}

/// Whether the generated Rust type for a DSL type is `Copy`, recursing through
/// `Option<T>` (`Option<T>: Copy` iff `T: Copy`). `List<T>` is `Vec<T>` and
/// never `Copy`.
fn type_is_copy(ty: &TypeExpr, enums: &[EnumDecl]) -> bool {
    match ty {
        TypeExpr::Option(inner) => type_is_copy(inner, enums),
        TypeExpr::List(_) => false,
        other => is_copy_field(other, enums),
    }
}

fn rust_type(ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::String | TypeExpr::CommitId => "String".to_string(),
        TypeExpr::Int | TypeExpr::TimestampMs => "i64".to_string(),
        TypeExpr::Bool => "bool".to_string(),
        TypeExpr::Option(inner) => format!("Option<{}>", rust_type(inner)),
        TypeExpr::List(inner) => format!("Vec<{}>", rust_type(inner)),
        TypeExpr::Named(name) => name.clone(),
    }
}

/// Rendered assignment RHS. When `clone_from` is `Some(src)`, the emitter
/// writes `self.<target>.clone_from(<src>);` — the clippy-idiomatic form for
/// `self.<target> = <src>.clone()` on non-Copy values.
struct RustAssign {
    value: String,
    clone_from: Option<String>,
}

fn rust_assign_expr(
    expr: &Expr,
    ev: Option<&EventDecl>,
    target_ty: Option<&TypeExpr>,
    spec: &ProtocolSpec,
    snap: &str,
) -> RustAssign {
    if let Expr::Member(root, member) = expr
        && root == "event"
        && let Some(ev_decl) = ev
        && let Some(f) = ev_decl.fields.iter().find(|f| &f.name == member)
    {
        let ident = rust_field_ident(member);
        let emitted_ty = if f.optional {
            TypeExpr::Option(Box::new(f.ty.clone()))
        } else {
            f.ty.clone()
        };
        let already_optional = f.optional || matches!(f.ty, TypeExpr::Option(_));
        let target_is_option = matches!(target_ty, Some(TypeExpr::Option(_)));
        if type_is_copy(&emitted_ty, &spec.enums) {
            let value = format!("*{ident}");
            let value = if target_is_option && !already_optional {
                format!("Some({value})")
            } else {
                value
            };
            return RustAssign {
                value,
                clone_from: None,
            };
        }
        // A concrete event field flowing into an `Option<T>` state target is
        // wrapped in `Some(..)`; the clone stays inside the wrapper.
        if target_is_option && !already_optional {
            return RustAssign {
                value: format!("Some({ident}.clone())"),
                clone_from: None,
            };
        }
        // The match is on `&Event`, so the pattern binding `ident` is itself
        // a `&T`/`&Option<T>` — the exact `&Self` source for `clone_from`.
        return RustAssign {
            value: format!("{ident}.clone()"),
            clone_from: Some(ident),
        };
    }

    let base = rust_expr(expr, spec, ev, StateReceiver::Snapshot, true, snap);
    // Wrap a concrete RHS in `Some(..)` when the target state field is
    // `Option<T>` and the RHS already has the concrete inner type. An RHS
    // that is itself optional (or `null` → `None`) is left untouched.
    if let Some(TypeExpr::Option(inner)) = target_ty
        && let Some(actual) = expr_decl_type(expr, spec, ev)
        && !matches!(actual, TypeExpr::Option(_))
        && &actual == inner.as_ref()
    {
        return RustAssign {
            value: format!("Some({base})"),
            clone_from: None,
        };
    }
    // A bare snapshot read of a non-Copy state field renders as
    // `<snap>.<field>.clone()`; emit `self.<target>.clone_from(&<snap>.<field>)`
    // instead (the target may have a different name than the source member).
    if let Expr::Member(root, member) = expr
        && root == "state"
        && let Some(field) = spec.state.fields.iter().find(|f| &f.name == member)
        && !type_is_copy(&field.ty, &spec.enums)
    {
        let ident = rust_field_ident(member);
        return RustAssign {
            value: format!("{snap}.{ident}.clone()"),
            clone_from: Some(format!("&{snap}.{ident}")),
        };
    }
    RustAssign {
        value: base,
        clone_from: None,
    }
}

fn rust_expr(
    expr: &Expr,
    spec: &ProtocolSpec,
    ev: Option<&EventDecl>,
    state_receiver: StateReceiver,
    top_level: bool,
    snap: &str,
) -> String {
    match expr {
        // Emit `String::new()` for the empty literal so generated code is
        // clippy-clean under `manual_string_new` (the artifacts are `include!`d
        // by integration tests and linted with `-D warnings`).
        Expr::StringLit(s) => {
            if s.is_empty() {
                "String::new()".to_string()
            } else {
                format!("{s:?}.to_string()")
            }
        }
        Expr::IntLit(n) => n.to_string(),
        Expr::BoolLit(b) => b.to_string(),
        Expr::Null => "None".to_string(),
        Expr::Member(root, member) => match root.as_str() {
            "event" => {
                // The match is on `&Event`, so every pattern binding is a
                // reference. Copy scalars/enums are dereferenced (`*x`);
                // non-Copy values (String/Vec/non-Copy Options) are cloned so
                // comparison operands and `Some(..)` wrappers own values with
                // the declared type instead of `&String`/`&Vec<..>`.
                let ident = rust_field_ident(member);
                let copy = ev
                    .and_then(|decl| decl.fields.iter().find(|f| &f.name == member))
                    .is_some_and(|f| {
                        let emitted = if f.optional {
                            TypeExpr::Option(Box::new(f.ty.clone()))
                        } else {
                            f.ty.clone()
                        };
                        type_is_copy(&emitted, &spec.enums)
                    });
                if copy {
                    format!("*{ident}")
                } else {
                    format!("{ident}.clone()")
                }
            }
            "state" => {
                let ident = rust_field_ident(member);
                let copy = spec
                    .state
                    .fields
                    .iter()
                    .find(|f| &f.name == member)
                    .is_some_and(|f| type_is_copy(&f.ty, &spec.enums));
                match state_receiver {
                    StateReceiver::Current => format!("self.{ident}"),
                    // Snapshot reads of non-Copy state must clone out of the
                    // per-arm snapshot; Copy fields can be read directly.
                    StateReceiver::Snapshot if copy => format!("{snap}.{ident}"),
                    StateReceiver::Snapshot => format!("{snap}.{ident}.clone()"),
                }
            }
            enum_name => format!("{enum_name}::{}", to_pascal(member)),
        },
        Expr::Ident(id) => id.clone(),
        Expr::Binary { op, left, right } => {
            if matches!(op, BinOp::Eq | BinOp::Ne) {
                return rust_eq_ne(*op, left, right, spec, ev, state_receiver, top_level, snap);
            }
            let sym = match op {
                BinOp::And => "&&",
                BinOp::Or => "||",
                BinOp::Eq | BinOp::Ne => unreachable!("handled above"),
            };
            let rendered = format!(
                "{} {sym} {}",
                rust_expr(left, spec, ev, state_receiver, false, snap),
                rust_expr(right, spec, ev, state_receiver, false, snap)
            );
            if top_level {
                rendered
            } else {
                format!("({rendered})")
            }
        }
    }
}

/// Render an equality/inequality with NULL/`Option`-safe operand wrapping and
/// the historical `x == false` → `!x` collapse for plain bool operands.
#[allow(clippy::too_many_arguments)] // expression renderer carries the full codegen context
fn rust_eq_ne(
    op: BinOp,
    left: &Expr,
    right: &Expr,
    spec: &ProtocolSpec,
    ev: Option<&EventDecl>,
    state_receiver: StateReceiver,
    top_level: bool,
    snap: &str,
) -> String {
    let is_eq = matches!(op, BinOp::Eq);

    // `null == null` has no type to infer `Option<_>` from; fold it to the
    // constant boolean so the generated code always type-checks.
    if matches!(left, Expr::Null) && matches!(right, Expr::Null) {
        let folded = if is_eq { "true" } else { "false" };
        return if top_level {
            folded.to_string()
        } else {
            format!("({folded})")
        };
    }

    // `x == null` / `x != null` on an Option-typed operand: emit the idiomatic
    // `x.is_none()` / `x.is_some()` test. This avoids both the turbofish
    // `None::<T>` comparison and clippy's `partialeq_to_none` lint in the
    // generated (and `include!`-compiled) artifacts.
    let non_null_side = if matches!(left, Expr::Null) {
        Some(right)
    } else if matches!(right, Expr::Null) {
        Some(left)
    } else {
        None
    };
    if let Some(other) = non_null_side
        && matches!(expr_decl_type(other, spec, ev), Some(TypeExpr::Option(_)))
    {
        let place = rust_option_place(other, spec, ev, state_receiver, snap);
        let method = if is_eq { "is_none" } else { "is_some" };
        let rendered = format!("{place}.{method}()");
        return if top_level {
            rendered
        } else {
            format!("({rendered})")
        };
    }

    // Collapse comparisons against a boolean literal only when the other
    // operand is a plain `bool`; `Option<bool>` must stay `== Some(..)`.
    let collapse_bool_lit = |lit: bool, other: &Expr| -> Option<String> {
        if expr_decl_type(other, spec, ev) == Some(TypeExpr::Bool) {
            let inner = rust_expr(other, spec, ev, state_receiver, false, snap);
            Some(if is_eq == lit {
                inner
            } else {
                format!("!{inner}")
            })
        } else {
            None
        }
    };
    if let Expr::BoolLit(lit) = right
        && let Some(rendered) = collapse_bool_lit(*lit, left)
    {
        return rendered;
    }
    if let Expr::BoolLit(lit) = left
        && let Some(rendered) = collapse_bool_lit(*lit, right)
    {
        return rendered;
    }

    let (l, r) = rust_cmp_pair(left, right, spec, ev, state_receiver, snap);
    let sym = if is_eq { "==" } else { "!=" };
    let rendered = format!("{l} {sym} {r}");
    if top_level {
        rendered
    } else {
        format!("({rendered})")
    }
}

/// Render a state member place in the current (`self.<id>`) or snapshot
/// (`<snap>.<id>`) receiver.
fn rust_state_place(member: &str, state_receiver: StateReceiver, snap: &str) -> String {
    let ident = rust_field_ident(member);
    match state_receiver {
        StateReceiver::Current => format!("self.{ident}"),
        StateReceiver::Snapshot => format!("{snap}.{ident}"),
    }
}

/// Render the non-null side of a `== null` comparison as a borrow-friendly
/// place (`note`, `self.label`, `<snap>.ev`) so `.is_none()`/`.is_some()` can
/// be called without cloning a non-Copy `Option<T>`.
fn rust_option_place(
    expr: &Expr,
    spec: &ProtocolSpec,
    ev: Option<&EventDecl>,
    state_receiver: StateReceiver,
    snap: &str,
) -> String {
    if let Expr::Member(root, member) = expr {
        let ident = rust_field_ident(member);
        match root.as_str() {
            // Pattern bindings are already references (`&Option<T>`); method
            // resolution auto-derefs to `Option::is_none`.
            "event" => return ident,
            "state" => return rust_state_place(member, state_receiver, snap),
            _ => {}
        }
    }
    rust_expr(expr, spec, ev, state_receiver, false, snap)
}

/// Whether a concrete comparison type `this` is the inner type of an
/// `Option<inner>` operand. `Int`/`TimestampMs` are wire-compatible.
fn cmp_inner_matches(this: &TypeExpr, inner: &TypeExpr) -> bool {
    this == inner
        || matches!(
            (this, inner),
            (TypeExpr::Int, TypeExpr::TimestampMs) | (TypeExpr::TimestampMs, TypeExpr::Int)
        )
}

/// Pair-aware rendering for `==`/`!=` operands.
///
/// When one resolved type is `Option<T>` and the other is the concrete `T`,
/// the pair is rendered with pure borrows so generated code never moves a
/// non-Copy value out of `&mut self` and never clones merely to align types:
///
/// * `state.optional_str == state.required_str` →
///   `self.optional_str.as_ref() == Some(&self.required_str)`
/// * `state.label == "ready"` (`Option<String>` vs string literal) →
///   `self.label.as_deref() == Some("ready")`
/// * `event.tags == state.tag_list` (`&Vec<String>` vs `Option<Vec<String>>`)
///   → `tags == self.tag_list.as_ref()` (orientation normalized below).
///
/// Copy scalar mismatches (e.g. `Option<i64>` vs `i64` member/literal) keep
/// the historical `opt == Some(value)` shape, which copies the scalar.
fn rust_cmp_pair(
    left: &Expr,
    right: &Expr,
    spec: &ProtocolSpec,
    ev: Option<&EventDecl>,
    state_receiver: StateReceiver,
    snap: &str,
) -> (String, String) {
    let lt = expr_decl_type(left, spec, ev);
    let rt = expr_decl_type(right, spec, ev);
    // `(option_expr, concrete_expr, option_is_left)`.
    let mismatch: Option<(&Expr, &Expr, bool)> = match (lt, rt) {
        (Some(TypeExpr::Option(inner)), Some(this))
            if !matches!(this, TypeExpr::Option(_)) && cmp_inner_matches(&this, &inner) =>
        {
            Some((left, right, true))
        }
        (Some(this), Some(TypeExpr::Option(inner)))
            if !matches!(this, TypeExpr::Option(_)) && cmp_inner_matches(&this, &inner) =>
        {
            Some((right, left, false))
        }
        _ => None,
    };

    if let Some((opt_expr, con_expr, opt_on_left)) = mismatch {
        let con_ty = expr_decl_type(con_expr, spec, ev);
        let con_noncopy_state = matches!(con_expr, Expr::Member(root, _) if root == "state")
            && con_ty
                .as_ref()
                .is_some_and(|t| !type_is_copy(t, &spec.enums));
        let con_event_member = matches!(con_expr, Expr::Member(root, _) if root == "event");
        let con_string_lit = matches!(con_expr, Expr::StringLit(_));

        if con_string_lit {
            // `Option<String>` vs a string literal: `as_deref` yields
            // `Option<&str>` and `Some("...")` is `Option<&str>`.
            let lit = match con_expr {
                Expr::StringLit(s) => format!("Some({s:?})"),
                _ => unreachable!("con_string_lit established"),
            };
            let opt_place = rust_option_place(opt_expr, spec, ev, state_receiver, snap);
            let opt_render = format!("{opt_place}.as_deref()");
            return if opt_on_left {
                (opt_render, lit)
            } else {
                (lit, opt_render)
            };
        }

        if con_event_member || con_noncopy_state {
            // Both sides become `Option<&T>`: the Option place borrows via
            // `as_ref()`, and the concrete place is wrapped in `Some(&..)`
            // (state) or `Some(<pattern binding>)` where the `&Event` match
            // already binds a reference.
            let opt_place = rust_option_place(opt_expr, spec, ev, state_receiver, snap);
            let opt_render = format!("{opt_place}.as_ref()");
            let con_render = if con_event_member {
                let Expr::Member(_, member) = con_expr else {
                    unreachable!("con_event_member established")
                };
                format!("Some({})", rust_field_ident(member))
            } else {
                let Expr::Member(_, member) = con_expr else {
                    unreachable!("con_noncopy_state established")
                };
                let place = rust_state_place(member, state_receiver, snap);
                format!("Some(&{place})")
            };
            return if opt_on_left {
                (opt_render, con_render)
            } else {
                (con_render, opt_render)
            };
        }
    }

    let l = rust_cmp_operand(left, right, spec, ev, state_receiver, snap);
    let r = rust_cmp_operand(right, left, spec, ev, state_receiver, snap);
    (l, r)
}

/// Render one comparison operand, wrapping a concrete value in `Some(..)`
/// when the opposite operand's type is `Option<T>` and this side is `T`.
fn rust_cmp_operand(
    expr: &Expr,
    opposite: &Expr,
    spec: &ProtocolSpec,
    ev: Option<&EventDecl>,
    state_receiver: StateReceiver,
    snap: &str,
) -> String {
    // A bare `null` against an `Option<T>` side needs an explicit turbofish
    // so `None`'s type is known even when the comparison is the only constraint.
    if matches!(expr, Expr::Null)
        && let Some(TypeExpr::Option(inner)) = expr_decl_type(opposite, spec, ev)
    {
        return format!("None::<{}>", rust_type(&inner));
    }
    let rendered = rust_expr(expr, spec, ev, state_receiver, false, snap);
    let this_ty = expr_decl_type(expr, spec, ev);
    let opp_ty = expr_decl_type(opposite, spec, ev);
    if let (Some(TypeExpr::Option(inner)), Some(this)) = (opp_ty, this_ty)
        && !matches!(this, TypeExpr::Option(_))
        && cmp_inner_matches(&this, &inner)
    {
        return format!("Some({rendered})");
    }
    rendered
}

pub(crate) fn to_pascal(s: &str) -> String {
    s.split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect()
}
