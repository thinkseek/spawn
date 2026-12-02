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
//! emitted. Every event/state field carries a ShapeTable-driven
//! `dsl_deser_tN` wrapper for its effective shape. Integer/timestamp leaves
//! decode through one shared f64-aware safe-integer visitor
//! (`dsl_deser_safe_integer_i64`) so integral float spellings (`1.0`,
//! `1e2`) reachable via `Visitor::visit_f64` are accepted inside the
//! ±9007199254740991 domain while fractional/out-of-range/non-numeric
//! tokens are rejected; `Option`/`List` shape wrappers install recursive
//! `Visitor`/`DeserializeSeed` implementations that delegate each leaf to
//! the child shape's wrapper, so the same routing reaches every nesting
//! depth (`Vec<Vec<i64>>`, `Vec<Option<i64>>`, …) while the field keeps
//! its concrete Rust type and the derive `missing field \`<raw>\``
//! diagnostic for required explicit `Option<T>` fields is preserved. Every
//! decoded value then runs the recursive `dsl_check_tN` validator: strict
//! typed recursion through `List`/`Option`/enum shapes and the shared
//! safe-integer domain at every integer leaf — the Rust mirror of the SQL
//! `dsl_chk_tN` functions and the TypeScript recursive guards. Keyword
//! fields map to suffix idents (`self_`/`super_`/`crate_`) or raw idents
//! (`r#gen`/`r#union`, …) while always keeping `#[serde(rename = "<raw>")]`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::fold::ast::{BinOp, EnumDecl, EventDecl, Expr, ProtocolSpec, TypeExpr};
use crate::fold::codegen_sql::to_snake;
use crate::fold::shape::{ShapeTable, effective_field_shape};

/// Emit the recursive shape checkers and the per-shape serde boundary
/// wrappers driven by the shared [`ShapeTable`] (R4 F3/F4/F6/F7; R5 F4
/// integral-float parity).
///
/// For every interned [`TypeExpr`] shape the artifact gets a typed
/// `dsl_check_t<N>(...) -> Result<(), String>` that recurses through
/// `Option`/`Vec` and enforces the safe-integer domain at every integer
/// leaf, AND a concrete `dsl_deser_t<N>` `deserialize_with` wrapper whose
/// signature returns `rust_type(shape)` (the field's exact concrete Rust
/// type). Integer/timestamp wrappers route through the shared f64-aware
/// safe decoder; `Option`/`List` wrappers are recursive visitors that call
/// the child shape's wrapper, so float integral tokens are normalized at
/// every depth; scalar/enum leaves use the native serde path. Emitting a
/// wrapper for EVERY shape (not only field-attached roots) guarantees the
/// recursive child calls always resolve and no wrapper is dead code.
fn emit_shape_boundary(out: &mut String, table: &ShapeTable) {
    let _ = writeln!(
        out,
        "/// Generated recursive wire-shape validators and serde boundaries (R4\n/// F3/F4, R5 F4): one typed checker and one decoder wrapper per interned\n/// `TypeExpr` shape, mirroring the SQL `{{proto}}_dsl_chk_tN` PL/pgSQL\n/// functions and the TypeScript recursive guards. Every integer leaf is\n/// checked against the JavaScript safe-integer domain; integral float\n/// spellings (`1.0`, `1e2`) decode through the shared f64-aware visitor."
    );
    for (id, ty) in table.shapes().iter().enumerate() {
        emit_checker_fn(out, table, id, ty);
    }
    let _ = writeln!(out);
    if table.shapes().iter().any(is_integer_like_shape) {
        emit_safe_integer_decoder(out);
    }
    for (id, ty) in table.shapes().iter().enumerate() {
        emit_deser_wrapper(out, table, id, ty);
    }
    let _ = writeln!(out);
}

/// Whether a shape is an integer-family leaf (`Int` or `TimestampMs`; both
/// lower to `i64` and share the safe-integer wire domain).
fn is_integer_like_shape(ty: &TypeExpr) -> bool {
    matches!(ty, TypeExpr::Int | TypeExpr::TimestampMs)
}

/// Emit the shared f64-aware safe-integer decoder used by every
/// `Int`/`TimestampMs` shape wrapper.
///
/// serde_json represents integral float spellings (`1.0`, `1e2`) as
/// `visit_f64` events, which the derived `i64` visitor rejects; this visitor
/// accepts exactly the tokens that are finite, integral, and inside
/// ±9007199254740991 (the same domain as the `dsl_check_tN` checkers, the
/// SQL numeric-first CASE/checks, and `Number.isSafeInteger`), and reports
/// every other token as an `invalid_value` serde error whose message names
/// the domain (the R5 parity tests pin that substring).
fn emit_safe_integer_decoder(out: &mut String) {
    out.push_str(
        r#"/// Shared safe-integer decoder (R5 F4 parity with SQL/TS). Accepts native
/// integer tokens in the safe range AND integral finite float tokens such as
/// `1.0`/`1e2` (which reach `visit_f64` through serde_json); rejects
/// fractional, out-of-range, and non-numeric tokens.
#[allow(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp
)]
fn dsl_deser_safe_integer_i64<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct DslSafeIntegerVisitor;

    impl serde::de::Visitor<'_> for DslSafeIntegerVisitor {
        type Value = i64;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(
                "an integer in the safe-integer range [-9007199254740991, 9007199254740991]",
            )
        }

        fn visit_i64<E>(self, value: i64) -> Result<i64, E>
        where
            E: serde::de::Error,
        {
            if !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&value) {
                return Err(E::invalid_value(
                    serde::de::Unexpected::Signed(value),
                    &"an integer within the safe-integer range [-9007199254740991, 9007199254740991]",
                ));
            }
            Ok(value)
        }

        fn visit_u64<E>(self, value: u64) -> Result<i64, E>
        where
            E: serde::de::Error,
        {
            if value > 9_007_199_254_740_991_u64 {
                return Err(E::invalid_value(
                    serde::de::Unexpected::Unsigned(value),
                    &"an integer within the safe-integer range [-9007199254740991, 9007199254740991]",
                ));
            }
            Ok(value as i64)
        }

        fn visit_f64<E>(self, value: f64) -> Result<i64, E>
        where
            E: serde::de::Error,
        {
            const MIN_SAFE: f64 = -9_007_199_254_740_991.0_f64;
            const MAX_SAFE: f64 = 9_007_199_254_740_991.0_f64;
            if value.is_finite() && value.fract() == 0.0 && (MIN_SAFE..=MAX_SAFE).contains(&value)
            {
                Ok(value as i64)
            } else {
                Err(E::invalid_value(
                    serde::de::Unexpected::Float(value),
                    &"an integral number within the safe-integer range [-9007199254740991, 9007199254740991]",
                ))
            }
        }
    }

    deserializer.deserialize_any(DslSafeIntegerVisitor)
}

"#,
    );
}

/// Whether the checker for `ty` takes its value by value. Scalar `Copy`
/// leaves and protocol enums (derived `Copy`) do; every other shape takes a
/// reference (`&T`, or `Option<&T>` for nullable shapes) so the generated
/// recursion never moves out of borrowed data and the signatures satisfy the
/// workspace pedantic `ref_option` and `trivially_copy_pass_by_ref` lints.
fn checker_takes_value(ty: &TypeExpr) -> bool {
    matches!(
        ty,
        TypeExpr::Int | TypeExpr::TimestampMs | TypeExpr::Bool | TypeExpr::Named(_)
    )
}

/// Signature argument of the generated `dsl_check_t<N>` checker for `ty`.
fn checker_sig_arg(ty: &TypeExpr) -> String {
    let rty = rust_type(ty);
    match ty {
        // `Option<&T>` rather than `&Option<T>`: the latter trips
        // `clippy::ref_option` (and `trivially_copy_pass_by_ref` for
        // `&Option<Copy>`).
        TypeExpr::Option(inner) => format!("value: Option<&{}>", rust_type(inner)),
        TypeExpr::List(_) | TypeExpr::String | TypeExpr::CommitId => format!("value: &{rty}"),
        TypeExpr::Int | TypeExpr::TimestampMs | TypeExpr::Bool | TypeExpr::Named(_) => {
            format!("value: {rty}")
        }
    }
}

/// Expression passed to a child checker from a binding of type `&<child>`:
/// an `item` from `for item in &Vec<T>` or a `Some(inner)` binding of
/// `Option<&T>`. Copy leaves are dereferenced; a nullable child (only
/// reachable through a `List<Option<T>>` element) is re-borrowed with
/// `as_ref`; reference-shaped children take the binding directly.
fn checker_ref_binding_arg(binding: &str, child: &TypeExpr) -> String {
    match child {
        TypeExpr::Option(_) => format!("{binding}.as_ref()"),
        ty if checker_takes_value(ty) => format!("*{binding}"),
        _ => binding.to_string(),
    }
}

/// Emit one `dsl_check_t<N>` recursive checker for `ty`.
#[allow(clippy::too_many_lines)] // one match arm per TypeExpr variant
fn emit_checker_fn(out: &mut String, table: &ShapeTable, id: usize, ty: &TypeExpr) {
    let rty = rust_type(ty);
    let sig_arg = checker_sig_arg(ty);
    // The serde path already enforced the concrete scalar/enum type for these
    // leaves, so their bodies cannot fail; they still share the uniform
    // `Result<(), String>` family so recursive call sites use `?`.
    let infallible_leaf = matches!(
        ty,
        TypeExpr::Bool | TypeExpr::String | TypeExpr::CommitId | TypeExpr::Named(_)
    );
    let _ = writeln!(
        out,
        "/// Recursive wire-shape check for shape `t{id}` (`{rty}`)."
    );
    if infallible_leaf {
        let _ = writeln!(out, "#[allow(clippy::unnecessary_wraps)]");
    }
    let _ = writeln!(
        out,
        "fn dsl_check_t{id}({sig_arg}) -> Result<(), String> {{"
    );
    match ty {
        TypeExpr::Int | TypeExpr::TimestampMs => {
            let _ = writeln!(
                out,
                "    if !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(&value) {{\n        return Err(format!(\n            \"integer {{value}} is outside the safe-integer range [-9007199254740991, 9007199254740991]\"\n        ));\n    }}\n    Ok(())\n}}"
            );
        }
        TypeExpr::Bool | TypeExpr::String | TypeExpr::CommitId | TypeExpr::Named(_) => {
            // Native serde decoding already enforced the concrete scalar/enum
            // type; the enum's `#[serde(rename)]` labels make unknown wire
            // variants fail during deserialization before this checker runs.
            // The parameter is part of the uniform checker signature but the
            // leaf check is entirely delegated to serde, so mark it used.
            let _ = writeln!(out, "    let _ = value;\n    Ok(())\n}}");
        }
        TypeExpr::Option(inner) => {
            let child = table.id_of(inner);
            let pass = checker_ref_binding_arg("inner", inner);
            let _ = writeln!(
                out,
                "    match value {{\n        None => Ok(()),\n        Some(inner) => dsl_check_t{child}({pass}),\n    }}\n}}"
            );
        }
        TypeExpr::List(inner) => {
            let child = table.id_of(inner);
            let pass = checker_ref_binding_arg("item", inner);
            let _ = writeln!(
                out,
                "    for item in value {{\n        dsl_check_t{child}({pass})?;\n    }}\n    Ok(())\n}}"
            );
        }
    }
}

/// Emit one concrete `dsl_deser_t<N>` serde boundary wrapper for shape `ty`
/// (whose Rust type is exactly [`rust_type`]). The signature line is shared
/// by every arm so the generated `deserialize_with` markers stay uniform.
fn emit_deser_wrapper(out: &mut String, table: &ShapeTable, id: usize, ty: &TypeExpr) {
    let rty = rust_type(ty);
    let _ = writeln!(
        out,
        "/// Serde boundary decoder for shape `t{id}` (`{rty}`). Integer leaves\n/// use the f64-aware safe decoder; `Option`/`List` recurse through child\n/// wrappers; scalar/enum leaves use the native serde path. The decoded\n/// value then runs the recursive `dsl_check_t{id}` validator.\nfn dsl_deser_t{id}<'de, D>(deserializer: D) -> Result<{rty}, D::Error>\nwhere\n    D: serde::Deserializer<'de>,\n{{"
    );
    match ty {
        TypeExpr::Int | TypeExpr::TimestampMs => emit_wrapper_integer_body(out, id),
        TypeExpr::Option(inner) => emit_wrapper_option_body(out, table, id, inner),
        TypeExpr::List(inner) => emit_wrapper_list_body(out, table, id, inner),
        // String / CommitId / Bool / protocol enum: native derive decoding
        // already enforces the concrete scalar/enum type and its diagnostics.
        leaf => emit_wrapper_native_body(out, id, leaf),
    }
}

/// Body for an `Int`/`TimestampMs` wrapper: the shared safe-integer visitor
/// (accepts integral float tokens), then the uniform range checker.
fn emit_wrapper_integer_body(out: &mut String, id: usize) {
    let _ = writeln!(
        out,
        "    let value = dsl_deser_safe_integer_i64(deserializer)?;\n    dsl_check_t{id}(value).map_err(D::Error::custom)?;\n    Ok(value)\n}}\n"
    );
}

/// Body + recursive visitor for an `Option<inner>` wrapper. `visit_none`
/// yields `None`; `visit_some` delegates to the child shape wrapper so the
/// inner leaf (possibly an integer or a nested list) gets the same routing.
fn emit_wrapper_option_body(out: &mut String, table: &ShapeTable, id: usize, inner: &TypeExpr) {
    let child = table.id_of(inner);
    let rty = rust_type(&TypeExpr::Option(Box::new(inner.clone())));
    let inner_rty = rust_type(inner);
    let _ = writeln!(
        out,
        "    let value = deserializer.deserialize_option(DslOptionVisitorT{id})?;\n    dsl_check_t{id}(value.as_ref()).map_err(D::Error::custom)?;\n    Ok(value)\n}}\n\n/// Recursive `Option` visitor for shape `t{id}` (`{rty}`); `Some` delegates\n/// to the child wrapper `dsl_deser_t{child}` (`{inner_rty}`).\nstruct DslOptionVisitorT{id};\n\nimpl<'de> serde::de::Visitor<'de> for DslOptionVisitorT{id} {{\n    type Value = {rty};\n\n    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        formatter.write_str(\"an optional value\")\n    }}\n\n    fn visit_none<E>(self) -> Result<{rty}, E>\n    where\n        E: serde::de::Error,\n    {{\n        Ok(None)\n    }}\n\n    fn visit_unit<E>(self) -> Result<{rty}, E>\n    where\n        E: serde::de::Error,\n    {{\n        Ok(None)\n    }}\n\n    fn visit_some<D2>(self, deserializer: D2) -> Result<{rty}, D2::Error>\n    where\n        D2: serde::Deserializer<'de>,\n    {{\n        dsl_deser_t{child}(deserializer).map(Some)\n    }}\n}}\n"
    );
}

/// Body + seed/visitor pair for a `List<inner>` wrapper. The sequence
/// visitor accumulates `Vec<inner_rty>` and each element is decoded through
/// a `DeserializeSeed` that calls the child shape wrapper, which is what
/// routes `[[1.0]]` / `[1.0, null, 2e0]` through the integer-aware decoder
/// at arbitrary depth.
fn emit_wrapper_list_body(out: &mut String, table: &ShapeTable, id: usize, inner: &TypeExpr) {
    let child = table.id_of(inner);
    let rty = rust_type(&TypeExpr::List(Box::new(inner.clone())));
    let inner_rty = rust_type(inner);
    let _ = writeln!(
        out,
        "    let value = deserializer.deserialize_seq(DslListVisitorT{id})?;\n    dsl_check_t{id}(&value).map_err(D::Error::custom)?;\n    Ok(value)\n}}\n\n/// Element seed for shape `t{id}` (`{rty}`); each element delegates to\n/// child wrapper `dsl_deser_t{child}` (`{inner_rty}`).\nstruct DslListSeedT{id};\n\nimpl<'de> serde::de::DeserializeSeed<'de> for DslListSeedT{id} {{\n    type Value = {inner_rty};\n\n    fn deserialize<D2>(self, deserializer: D2) -> Result<{inner_rty}, D2::Error>\n    where\n        D2: serde::Deserializer<'de>,\n    {{\n        dsl_deser_t{child}(deserializer)\n    }}\n}}\n\n/// Sequence visitor for shape `t{id}` (`{rty}`), accumulating elements via\n/// `DslListSeedT{id}`.\nstruct DslListVisitorT{id};\n\nimpl<'de> serde::de::Visitor<'de> for DslListVisitorT{id} {{\n    type Value = {rty};\n\n    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n        formatter.write_str(\"a sequence\")\n    }}\n\n    fn visit_seq<A>(self, mut seq: A) -> Result<{rty}, A::Error>\n    where\n        A: serde::de::SeqAccess<'de>,\n    {{\n        let mut items = Vec::new();\n        while let Some(item) = seq.next_element_seed(DslListSeedT{id})? {{\n            items.push(item);\n        }}\n        Ok(items)\n    }}\n}}\n"
    );
}

/// Body for a scalar/enum leaf wrapper: native serde decode with the
/// turbofish target form (in expression position a generic target needs
/// `T::<...>::deserialize`; leaf targets are non-generic but the conversion
/// stays general), then the checker with the argument form matching its
/// signature (Copy leaves by value, reference-shaped leaves by `&value`).
fn emit_wrapper_native_body(out: &mut String, id: usize, ty: &TypeExpr) {
    let rty = rust_type(ty);
    let deser_target = match rty.find('<') {
        Some(idx) => format!("{}::<{}", &rty[..idx], &rty[idx + 1..]),
        None => rty.clone(),
    };
    let check_arg = if checker_takes_value(ty) {
        "value"
    } else {
        "&value"
    };
    let _ = writeln!(
        out,
        "    let value = {deser_target}::deserialize(deserializer)?;\n    dsl_check_t{id}({check_arg}).map_err(D::Error::custom)?;\n    Ok(value)\n}}\n"
    );
}

/// Emit pure Rust `serde` types (`Event`, `State`, enums) and `apply()` reducer.
pub fn emit_rust(spec: &ProtocolSpec) -> String {
    let table = ShapeTable::from_spec(spec);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Generated by spawn-dsl FoldSpec ({} v{})",
        spec.name, spec.version
    );
    let _ = writeln!(out, "use serde::{{Deserialize, Serialize}};");
    // Brings `serde::de::Error::custom` into scope for the shape wrappers.
    let _ = writeln!(out, "use serde::de::Error as _;");
    let _ = writeln!(out);

    emit_shape_boundary(&mut out, &table);
    emit_rust_enums(&mut out, spec);
    emit_rust_events(&mut out, spec, &table);
    emit_rust_state(&mut out, spec, &table);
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
/// sites compile unchanged). Most Rust keywords get a raw-identifier `r#`
/// prefix; however `r#self`, `r#super`, and `r#crate` are rejected by
/// rustc even on edition 2024 (these are special path keywords, not ordinary
/// identifiers), so DSL fields with those raw spellings map to a trailing
/// underscore (`self_`, `super_`, `crate_`). The JSON wire name is carried
/// separately by `#[serde(rename = ...)]` using the RAW DSL spelling, giving
/// one wire-name mapping across Rust/TypeScript/SQL. The fold checker's
/// post-mapping collision audit rejects a spec that declares both `self`
/// and an explicit `self_` (they would map to the same struct field).
///
/// `pub(crate)` so the fold checker can run the same normalization when
/// auditing normalized-identifier collisions (`taskId` vs `task_id`).
pub(crate) fn rust_field_ident(name: &str) -> String {
    let snake = to_snake(name);
    if RUST_SUFFIX_KEYWORDS.contains(&snake.as_str()) {
        format!("{snake}_")
    } else if RUST_KEYWORDS.contains(&snake.as_str()) {
        format!("r#{snake}")
    } else {
        snake
    }
}

/// Special keywords that rustc refuses even as raw identifiers (`r#self`
/// etc. are a parse error); the generator appends `_` instead.
const RUST_SUFFIX_KEYWORDS: &[&str] = &["self", "Self", "super", "crate"];

/// Rust keywords plus the common reserved words that cannot be used as bare
/// field identifiers. `gen` became a strict keyword in edition 2024 and
/// `union` has always been one (union items); both use `r#`.
const RUST_KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn", "for",
    "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
    "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where",
    "while", "async", "await", "dyn", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "typeof", "unsized", "virtual", "yield", "try", "gen", "union",
];

fn emit_rust_events(out: &mut String, spec: &ProtocolSpec, table: &ShapeTable) {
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
                // Every field gets the ShapeTable wrapper for its effective
                // shape: native serde decoding preserves missing-field/type
                // diagnostics (including the required explicit-Option key
                // presence), and the recursive checker enforces strict types
                // and the safe-integer domain for ALL events, fold or not.
                let shape_id = table.id_of(&effective_field_shape(f));
                let deser_attr =
                    format!("\n        #[serde(deserialize_with = \"dsl_deser_t{shape_id}\")]");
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

fn emit_rust_state(out: &mut String, spec: &ProtocolSpec, table: &ShapeTable) {
    let state_name = &spec.state.name;
    let _ = writeln!(
        out,
        "/// Folded protocol view state `{state_name}`.\n#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]\npub struct {state_name} {{"
    );
    for sf in &spec.state.fields {
        let ident = rust_field_ident(&sf.name);
        let wire_field = &sf.name;
        let shape_id = table.id_of(&sf.ty);
        let deser_attr = format!("\n    #[serde(deserialize_with = \"dsl_deser_t{shape_id}\")]");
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
        "impl {state_name} {{\n    /// Apply one [`{}Event`] to mutate `{state_name}` deterministically.\n    // The nested `if` guard is the uniform arm shape (snapshot-prefixed arms\n    // and bare guarded arms alike); collapsing the bare ones into match\n    // guards would split the emitter's guard rendering.\n    #[allow(clippy::used_underscore_binding, clippy::too_many_lines, clippy::collapsible_match)]\n    pub fn apply(&mut self, event: &{}Event) {{\n        match event {{",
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

/// Choose the per-arm pre-event snapshot binding name from the set of
/// identifiers already bound by the event pattern.
///
/// The preferred `_dsl_prev` is used unless it is taken; then deterministic
/// `_dsl_prev_0`, `_dsl_prev_1`, … candidates are tried. The scan is
/// unbounded: a finite `taken` set can never contain every candidate of the
/// infinite sequence, so the allocator always returns a collision-free name
/// (R4 F6 — the old `0..10_000` cap with a `"_dsl_prev_snapshot"` fallback
/// could itself collide with an event field of that name).
pub(crate) fn alloc_snapshot_name_from(taken: &BTreeSet<String>) -> String {
    const BASE: &str = "_dsl_prev";
    if !taken.contains(BASE) {
        return BASE.to_string();
    }
    let mut index = 0usize;
    loop {
        let candidate = format!("{BASE}_{index}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        index += 1;
    }
}

/// Choose the per-arm snapshot name for a fold arm's event pattern, collecting
/// the Rust identifiers bound by that event's fields.
fn alloc_snapshot_name(ev: Option<&EventDecl>) -> String {
    let mut taken: BTreeSet<String> = BTreeSet::new();
    if let Some(ev) = ev {
        for f in &ev.fields {
            taken.insert(rust_field_ident(&f.name));
        }
    }
    alloc_snapshot_name_from(&taken)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_fields_map_to_suffix_or_raw_idents() {
        // F7: the special path keywords cannot be spelled as raw identifiers
        // even on edition 2024 (`r#self` is a parse error), so they get a
        // trailing underscore. The wire rename keeps the raw DSL spelling.
        assert_eq!(rust_field_ident("self"), "self_");
        assert_eq!(rust_field_ident("Self"), "self_");
        assert_eq!(rust_field_ident("super"), "super_");
        assert_eq!(rust_field_ident("crate"), "crate_");

        // Other keywords — including edition-2024 `gen` and the long-standing
        // `union` — use a raw identifier, which rustc accepts.
        assert_eq!(rust_field_ident("gen"), "r#gen");
        assert_eq!(rust_field_ident("union"), "r#union");
        assert_eq!(rust_field_ident("async"), "r#async");
        assert_eq!(rust_field_ident("try"), "r#try");

        // Ordinary spellings normalize to snake_case unchanged.
        assert_eq!(rust_field_ident("taskIdMirror"), "task_id_mirror");
        assert_eq!(rust_field_ident("phase"), "phase");
        assert_eq!(rust_field_ident("required_str"), "required_str");

        // An explicit DSL field `self_` maps to the same struct identifier as
        // `self`; check_rust_identifier_collisions rejects that pair.
        assert_eq!(rust_field_ident("self_"), "self_");
        assert_eq!(rust_field_ident("gen_kw"), "gen_kw");
    }

    #[test]
    fn snapshot_allocator_prefers_base_and_skips_taken() {
        let taken = BTreeSet::new();
        assert_eq!(alloc_snapshot_name_from(&taken), "_dsl_prev");

        let taken = BTreeSet::from(["_dsl_prev".to_string()]);
        assert_eq!(alloc_snapshot_name_from(&taken), "_dsl_prev_0");

        // F6 exhaustion-style: base and `_0` taken → `_1` (the old 10k cap
        // plus `_dsl_prev_snapshot` fallback is gone).
        let taken = BTreeSet::from(["_dsl_prev".to_string(), "_dsl_prev_0".to_string()]);
        assert_eq!(alloc_snapshot_name_from(&taken), "_dsl_prev_1");

        // A large finite taken set still yields the next free index.
        let mut taken = BTreeSet::new();
        taken.insert("_dsl_prev".to_string());
        for i in 0..=100u32 {
            taken.insert(format!("_dsl_prev_{i}"));
        }
        assert_eq!(alloc_snapshot_name_from(&taken), "_dsl_prev_101");

        // A colliding fallback-style name in the taken set does not matter:
        // the allocator only emits `_dsl_prev` / `_dsl_prev_<n>`.
        let mut taken = BTreeSet::new();
        taken.insert("_dsl_prev_snapshot".to_string());
        assert_eq!(alloc_snapshot_name_from(&taken), "_dsl_prev");
    }

    #[test]
    fn emit_rust_attaches_shape_wrappers_to_every_field() {
        let src = r"
protocol RustBoundaryProbe version 1 {
    enum WirePhase { Idle, Working, Done }
    event keywordProbe {
        self: Int;
        gen: String;
        phases: List<WirePhase>;
        grid: List<List<Int>>;
        maybe: Option<Int>;
        note: String optional;
    }
    state Board {
        n: Int = 0;
        grid: Option<List<List<Int>>> = null;
    }
}
";
        let spec = crate::fold::parser::parse_fold_spec(src).expect("probe parses");
        let rust = emit_rust(&spec);

        // Unconditional Error import and checker/wrapper scheme.
        assert!(rust.contains("use serde::de::Error as _;"));
        assert!(rust.contains("fn dsl_check_t0("));
        assert!(rust.contains("fn dsl_deser_t0<"));
        // Every field gets a deserialize_with wrapper.
        assert!(rust.contains("#[serde(deserialize_with = \"dsl_deser_t"));
        // F7 mapped identifiers and raw wire renames.
        assert!(rust.contains("self_: i64,"));
        assert!(rust.contains("#[serde(rename = \"self\")]"));
        assert!(rust.contains("r#gen: String,"));
        assert!(rust.contains("#[serde(rename = \"gen\")]"));
        // Recursive nested shapes produce child checker calls.
        assert!(rust.contains("dsl_check_t"));
        // No old helper tokens survive.
        assert!(!rust.contains("dsl_deser_required_option"));
        assert!(!rust.contains("dsl_deser_safe_i64"));
        assert!(!rust.contains("SerdeHelper"));
    }
}
