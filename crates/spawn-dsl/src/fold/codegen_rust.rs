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
//! emitted.
//!
//! Wire decoding (R6 P1 #1/#3) uses a hand-written `Deserialize` impl for
//! every generated `<Proto>Event`. The visitor collects every field value as
//! a `serde_json::value::RawValue` token (so serde_json performs only RFC
//! 8259 grammar scanning and never rounds a number through `f64`), then
//! function-local decoders normalize each number token with an exact
//! decimal algorithm: the token is validated against the JSON number
//! grammar, its significand/exponent are reduced to an integer digit string,
//! and the result is accepted only when it is an integral value inside
//! `[-9007199254740991, 9007199254740991]` — the same boundary enforced by
//! the SQL numeric checks and the TypeScript strict parser. Integral float
//! spellings (`9007199254740991.0`, `100e-2`, `1.5e1`) decode exactly;
//! fractional tokens (`1.5`, `1.00000000000000001`), out-of-domain tokens
//! (`9007199254740992.0`, `1e10000`) and extreme exponents are rejected with
//! a message naming the safe-integer range. Recursive shape decoders route
//! the exact token through `Option`/`Vec` at every nesting depth
//! (`Vec<Vec<i64>>`, `Vec<Option<i64>>`, `Option<Vec<i64>>`).
//!
//! Every generated visitor, decoder and helper is a function-local item
//! inside the Event `Deserialize::deserialize` body; the artifact declares
//! no private top-level visitor/helper types or functions, so an
//! `include!`d generated artifact can never collide (E0428) with visitor
//! names declared by the consuming module. The public Event enum is
//! `Serialize`-only (its custom `Deserialize` is emitted separately); the
//! State struct keeps a plain derived `Serialize`/`Deserialize` because its
//! JSON only round-trips values produced by the reducer. Keyword fields map
//! to suffix idents (`self_`/`super_`/`crate_`) or raw idents
//! (`r#gen`/`r#union`, …) while always keeping
//! `#[serde(rename = "<raw>")]`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::fold::ast::{BinOp, EnumDecl, EventDecl, Expr, ProtocolSpec, TypeExpr};
use crate::fold::codegen_sql::to_snake;
use crate::fold::shape::effective_field_shape;

/// Event-only shape interner for the R6 raw-token decoder.
///
/// [`crate::fold::shape::ShapeTable`] numbers every event *and* state shape
/// for the SQL generators; this table interns only the effective shapes of
/// event fields (`Option<T>` when the field carries the `optional` keyword,
/// otherwise the declared type), children-first with structural
/// deduplication. Each id backs one function-local `dsl_r6_decode_t<id>`
/// decoder inside the generated Event `Deserialize` impl. The ids are
/// independent of the SQL `tN` numbering and of state shapes, which keep a
/// plain derived `Deserialize`.
struct R6EventShapes {
    /// Distinct event-field shapes in post-order; the index is the decoder id.
    shapes: Vec<TypeExpr>,
}

impl R6EventShapes {
    /// Build the table from every event field's effective shape.
    fn from_spec(spec: &ProtocolSpec) -> Self {
        let mut table = Self { shapes: Vec::new() };
        for ev in &spec.events {
            for f in &ev.fields {
                table.intern(&effective_field_shape(f));
            }
        }
        table
    }

    /// Intern a shape and its nested children (children first), returning
    /// the stable id of the shape; structurally equal shapes share one id.
    fn intern(&mut self, ty: &TypeExpr) -> usize {
        match ty {
            TypeExpr::Option(inner) | TypeExpr::List(inner) => {
                self.intern(inner);
            }
            TypeExpr::String
            | TypeExpr::Int
            | TypeExpr::Bool
            | TypeExpr::TimestampMs
            | TypeExpr::CommitId
            | TypeExpr::Named(_) => {}
        }
        if let Some(id) = self.shapes.iter().position(|t| t == ty) {
            return id;
        }
        let id = self.shapes.len();
        self.shapes.push(ty.clone());
        id
    }

    /// Id of a shape previously interned by [`R6EventShapes::from_spec`].
    fn id_of(&self, ty: &TypeExpr) -> usize {
        self.shapes
            .iter()
            .position(|t| t == ty)
            .unwrap_or_else(|| panic!("R6EventShapes::id_of: shape {ty:?} was not interned"))
    }

    /// All distinct shapes in post-order; the vector index is the decoder id.
    fn shapes(&self) -> &[TypeExpr] {
        &self.shapes
    }
}

/// Emit the function-local exact decimal token parser shared by every
/// integer-family shape decoder.
///
/// The emitted algorithm is a line-for-line Rust mirror of the TypeScript
/// `dslExactInt` and the SQL numeric boundary: it scans the RFC 8259 number
/// grammar itself (defense in depth — `RawValue` capture already had
/// serde_json validate the grammar), reduces `significand × 10^scale` to a
/// digit string, and rejects fractional results, digit counts above 16 and
/// values above `9007199254740991`. Zero spellings (including
/// `-0`, `-0.0`, `0e999999999`) normalize to `Ok(0)`.
/// Emit the function-local exact-decimal proof used by every integer shape
/// decoder. The emitted helper carries its own targeted lint allows because it
/// is compiled as part of downstream crates' `include!`d generated artifacts.
#[allow(clippy::too_many_lines)] // the token grammar proof is one contiguous emitted block
fn emit_r6_exact_int(out: &mut String) {
    out.push_str(
        r#"                #[allow(
                    clippy::as_conversions,
                    clippy::cast_possible_truncation,
                    clippy::cast_possible_wrap,
                    clippy::cast_sign_loss,
                    clippy::indexing_slicing,
                    clippy::too_many_lines
                )]
                fn dsl_r6_exact_int(dsl_token: &str) -> Result<i64, String> {
                    let dsl_bytes = dsl_token.as_bytes();
                    let mut dsl_pos = 0usize;
                    let dsl_negative = match dsl_bytes.get(dsl_pos) {
                        Some(&b'-') => {
                            dsl_pos += 1;
                            true
                        }
                        _ => false,
                    };
                    let dsl_int_begin = dsl_pos;
                    match dsl_bytes.get(dsl_pos) {
                        Some(&b'0') => {
                            dsl_pos += 1;
                        }
                        Some(dsl_c) if dsl_c.is_ascii_digit() && *dsl_c != b'0' => {
                            while matches!(dsl_bytes.get(dsl_pos), Some(d) if d.is_ascii_digit()) {
                                dsl_pos += 1;
                            }
                        }
                        _ => {
                            // A non-number JSON value (`null`, bool, string,
                            // …) routed to an integer shape: use the serde
                            // `invalid type` vocabulary so downstream error
                            // pins and operators see a familiar diagnostic.
                            return Err(format!(
                                "invalid type: JSON value `{dsl_token}` is not a number; expected a safe integer in [-9007199254740991, 9007199254740991]"
                            ));
                        }
                    }
                    let dsl_int_len = dsl_pos - dsl_int_begin;
                    let mut dsl_frac_len = 0usize;
                    if matches!(dsl_bytes.get(dsl_pos), Some(&b'.')) {
                        dsl_pos += 1;
                        let dsl_frac_begin = dsl_pos;
                        while matches!(dsl_bytes.get(dsl_pos), Some(d) if d.is_ascii_digit()) {
                            dsl_pos += 1;
                        }
                        dsl_frac_len = dsl_pos - dsl_frac_begin;
                        if dsl_frac_len == 0 {
                            return Err(format!(
                                "invalid type: malformed JSON number token `{dsl_token}` (digits required after `.`); expected a safe integer in [-9007199254740991, 9007199254740991]"
                            ));
                        }
                    }
                    let mut dsl_exp: i64 = 0;
                    if matches!(dsl_bytes.get(dsl_pos), Some(&b'e' | &b'E')) {
                        dsl_pos += 1;
                        let dsl_exp_negative = match dsl_bytes.get(dsl_pos) {
                            Some(&b'+') => {
                                dsl_pos += 1;
                                false
                            }
                            Some(&b'-') => {
                                dsl_pos += 1;
                                true
                            }
                            _ => false,
                        };
                        let dsl_exp_begin = dsl_pos;
                        let mut dsl_e: i64 = 0;
                        while matches!(dsl_bytes.get(dsl_pos), Some(d) if d.is_ascii_digit()) {
                            dsl_e = dsl_e
                                .saturating_mul(10)
                                .saturating_add(i64::from(dsl_bytes[dsl_pos] - b'0'));
                            dsl_pos += 1;
                        }
                        if dsl_pos == dsl_exp_begin {
                            return Err(format!(
                                "invalid type: malformed JSON number token `{dsl_token}` (exponent digits required); expected a safe integer in [-9007199254740991, 9007199254740991]"
                            ));
                        }
                        dsl_exp = if dsl_exp_negative {
                            dsl_e.checked_neg().unwrap_or(i64::MIN)
                        } else {
                            dsl_e
                        };
                    }
                    if dsl_pos != dsl_bytes.len() {
                        return Err(format!(
                            "invalid type: trailing characters in JSON number token `{dsl_token}`; expected a safe integer in [-9007199254740991, 9007199254740991]"
                        ));
                    }

                    let mut dsl_sig = String::with_capacity(dsl_int_len + dsl_frac_len);
                    dsl_sig.push_str(&dsl_token[dsl_int_begin..dsl_int_begin + dsl_int_len]);
                    if dsl_frac_len > 0 {
                        let dsl_dot = dsl_int_begin + dsl_int_len;
                        dsl_sig.push_str(&dsl_token[dsl_dot + 1..dsl_dot + 1 + dsl_frac_len]);
                    }
                    let mut dsl_scale = dsl_exp.saturating_sub(dsl_frac_len as i64);

                    let dsl_trimmed = dsl_sig.trim_start_matches('0');
                    if dsl_trimmed.is_empty() {
                        return Ok(0);
                    }
                    let mut dsl_sig = dsl_trimmed.to_string();
                    let dsl_trailing = dsl_sig.len() - dsl_sig.trim_end_matches('0').len();
                    if dsl_trailing > 0 {
                        dsl_sig.truncate(dsl_sig.len() - dsl_trailing);
                        dsl_scale = dsl_scale.saturating_add(dsl_trailing as i64);
                    }
                    if dsl_scale < 0 {
                        return Err(format!(
                            "number token `{dsl_token}` is fractional; safe-integer range is [-9007199254740991, 9007199254740991]"
                        ));
                    }
                    if dsl_scale > 16 || dsl_sig.len() as i64 + dsl_scale > 16 {
                        return Err(format!(
                            "number token `{dsl_token}` exceeds the safe-integer range [-9007199254740991, 9007199254740991]"
                        ));
                    }
                    let mut dsl_digits = dsl_sig;
                    for _ in 0..dsl_scale {
                        dsl_digits.push('0');
                    }
                    let dsl_value = dsl_digits
                        .parse::<u64>()
                        .map_err(|_| {
                            format!(
                                "number token `{dsl_token}` outside the safe-integer range [-9007199254740991, 9007199254740991]"
                            )
                        })?;
                    if dsl_value > 9_007_199_254_740_991_u64 {
                        return Err(format!(
                            "number token `{dsl_token}` outside the safe-integer range [-9007199254740991, 9007199254740991]"
                        ));
                    }
                    Ok(if dsl_negative {
                        -(dsl_value as i64)
                    } else {
                        dsl_value as i64
                    })
                }
"#,
    );
}

/// Emit one function-local `dsl_r6_decode_t<id>` raw-token decoder per
/// interned event shape. Children-first ids guarantee every recursive call
/// targets an already-emitted decoder.
fn emit_r6_shape_decoders(out: &mut String, shapes: &R6EventShapes) {
    for (id, ty) in shapes.shapes().iter().enumerate() {
        let rty = rust_type(ty);
        let _ = writeln!(
            out,
            "                /// Function-local exact-token decoder for event shape `t{id}` (`{rty}`)."
        );
        let _ = writeln!(
            out,
            "                fn dsl_r6_decode_t{id}(dsl_raw: &serde_json::value::RawValue) -> Result<{rty}, String> {{"
        );
        match ty {
            TypeExpr::Int | TypeExpr::TimestampMs => {
                let _ = writeln!(out, "                    dsl_r6_exact_int(dsl_raw.get())");
            }
            TypeExpr::String | TypeExpr::CommitId => {
                let _ = writeln!(
                    out,
                    "                    serde_json::from_str::<String>(dsl_raw.get())\n                        .map_err(|dsl_err| dsl_err.to_string())"
                );
            }
            TypeExpr::Bool => {
                let _ = writeln!(
                    out,
                    "                    serde_json::from_str::<bool>(dsl_raw.get())\n                        .map_err(|dsl_err| dsl_err.to_string())"
                );
            }
            TypeExpr::Named(name) => {
                let _ = writeln!(
                    out,
                    "                    serde_json::from_str::<{name}>(dsl_raw.get())\n                        .map_err(|dsl_err| dsl_err.to_string())"
                );
            }
            TypeExpr::Option(inner) => {
                let child = shapes.id_of(inner);
                let _ = writeln!(
                    out,
                    "                    if dsl_raw.get() == \"null\" {{\n                        Ok(None)\n                    }} else {{\n                        dsl_r6_decode_t{child}(dsl_raw).map(Some)\n                    }}"
                );
            }
            TypeExpr::List(inner) => {
                let child = shapes.id_of(inner);
                let _ = writeln!(
                    out,
                    "                    let dsl_elems: Vec<Box<serde_json::value::RawValue>> =\n                        serde_json::from_str(dsl_raw.get()).map_err(|dsl_err| dsl_err.to_string())?;\n                    let mut dsl_out = Vec::with_capacity(dsl_elems.len());\n                    for dsl_elem in &dsl_elems {{\n                        dsl_out.push(dsl_r6_decode_t{child}(dsl_elem)?);\n                    }}\n                    Ok(dsl_out)"
                );
            }
        }
        let _ = writeln!(out, "                }}\n");
    }
}

/// Emit the hand-written `Deserialize` impl for `<Proto>Event`.
///
/// The visitor buffers the whole object into a
/// `BTreeMap<String, Box<RawValue>>` (duplicate keys keep the last value,
/// matching jsonb and `JSON.parse`), dispatches on the exact `kind` string,
/// and decodes each field through its function-local shape decoder. Missing
/// required keys produce the derive-compatible
/// ``missing field `<wire>` `` error; the `optional` keyword fields treat an
/// absent key as `None` while an explicit JSON `null` is routed through the
/// `Option` shape decoder.
fn emit_rust_event_deserialize(out: &mut String, spec: &ProtocolSpec, shapes: &R6EventShapes) {
    let proto = &spec.name;
    let _ = writeln!(
        out,
        "impl<'de> serde::Deserialize<'de> for {proto}Event {{\n    #[allow(clippy::too_many_lines)] // function-local visitor + map dispatch live inside this fn\n    fn deserialize<D>(dsl_deserializer: D) -> Result<Self, D::Error>\n    where\n        D: serde::Deserializer<'de>,\n    {{\n        struct {proto}EventVisitor;\n\n        impl<'de> serde::de::Visitor<'de> for {proto}EventVisitor {{\n            type Value = {proto}Event;\n\n            fn expecting(&self, dsl_formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{\n                dsl_formatter.write_str(\"expected a JSON object\")\n            }}\n\n            #[allow(clippy::too_many_lines)]\n            fn visit_map<M>(self, mut dsl_map: M) -> Result<{proto}Event, M::Error>\n            where\n                M: serde::de::MapAccess<'de>,\n            {{"
    );
    emit_r6_exact_int(out);
    emit_r6_shape_decoders(out, shapes);
    let _ = writeln!(
        out,
        "                let mut dsl_fields: BTreeMap<String, Box<serde_json::value::RawValue>> =\n                    BTreeMap::new();\n                while let Some(dsl_key) = dsl_map.next_key::<String>()? {{\n                    let dsl_value: Box<serde_json::value::RawValue> = dsl_map.next_value()?;\n                    dsl_fields.insert(dsl_key, dsl_value);\n                }}\n                let dsl_kind_raw = dsl_fields\n                    .get(\"kind\")\n                    .ok_or_else(|| M::Error::missing_field(\"kind\"))?;\n                let dsl_kind =\n                    serde_json::from_str::<String>(dsl_kind_raw.get()).map_err(M::Error::custom)?;\n                match dsl_kind.as_str() {{"
    );
    for ev in &spec.events {
        let variant = to_pascal(&ev.name);
        let wire_kind = &ev.name;
        let _ = writeln!(out, "                    \"{wire_kind}\" => {{");
        for (fi, f) in ev.fields.iter().enumerate() {
            let shape = effective_field_shape(f);
            let sid = shapes.id_of(&shape);
            let wire_field = &f.name;
            if f.optional {
                let _ = writeln!(
                    out,
                    "                        let dsl_f{fi} = match dsl_fields.get(\"{wire_field}\") {{\n                            Some(dsl_raw) => dsl_r6_decode_t{sid}(dsl_raw).map_err(M::Error::custom)?,\n                            None => None,\n                        }};"
                );
            } else {
                let _ = writeln!(
                    out,
                    "                        let dsl_f{fi} = if let Some(dsl_raw) = dsl_fields.get(\"{wire_field}\") {{\n                            dsl_r6_decode_t{sid}(dsl_raw).map_err(M::Error::custom)?\n                        }} else {{\n                            return Err(M::Error::missing_field(\"{wire_field}\"));\n                        }};"
                );
            }
        }
        if ev.fields.is_empty() {
            let _ = writeln!(out, "                        Ok({proto}Event::{variant})");
        } else {
            let _ = writeln!(out, "                        Ok({proto}Event::{variant} {{");
            for (fi, f) in ev.fields.iter().enumerate() {
                let ident = rust_field_ident(&f.name);
                let _ = writeln!(out, "                            {ident}: dsl_f{fi},");
            }
            let _ = writeln!(out, "                        }})");
        }
        let _ = writeln!(out, "                    }}");
    }
    let _ = writeln!(
        out,
        "                    dsl_other => Err(M::Error::custom(format!(\n                        \"unknown event kind `{{dsl_other}}`\"\n                    ))),\n                }}\n            }}\n        }}\n\n        dsl_deserializer.deserialize_any({proto}EventVisitor)\n    }}\n}}\n"
    );
}

/// Emit pure Rust `serde` types (`Event`, `State`, enums) and `apply()` reducer.
pub fn emit_rust(spec: &ProtocolSpec) -> String {
    let shapes = R6EventShapes::from_spec(spec);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Generated by spawn-dsl FoldSpec ({} v{})",
        spec.name, spec.version
    );
    let _ = writeln!(out, "use serde::{{Deserialize, Serialize}};");
    // Brings `serde::de::Error::custom`/`missing_field` into scope for the
    // hand-written Event visitor.
    let _ = writeln!(out, "use serde::de::Error as _;");
    // The Event visitor buffers raw field tokens in a BTreeMap.
    let _ = writeln!(out, "use std::collections::BTreeMap;");
    let _ = writeln!(out);

    emit_rust_enums(&mut out, spec);
    emit_rust_events(&mut out, spec);
    emit_rust_event_deserialize(&mut out, spec, &shapes);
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

/// Emit the wire event enum.
///
/// The enum is `Serialize`-only: wire *decoding* is the hand-written
/// exact-token `Deserialize` impl emitted by [`emit_rust_event_deserialize`]
/// (R6 P1 #1), which captures every number's raw JSON token and enforces the
/// safe-integer boundary at every nesting depth. Field types are exactly the
/// effective event shapes decoded by the local `dsl_r6_decode_t<id>` family
/// (`Option<T>` for the `optional` keyword, otherwise the declared type).
fn emit_rust_events(out: &mut String, spec: &ProtocolSpec) {
    let _ = writeln!(
        out,
        "/// Wire events for the `{}` protocol.\n///\n/// Serialization uses the tagged enum representation; deserialization is\n/// the hand-written exact-token decoder emitted below (see the module docs).\n#[derive(Debug, Clone, PartialEq, Eq, Serialize)]\n#[serde(tag = \"kind\")]\npub enum {}Event {{",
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
                // Identical to `rust_type(&effective_field_shape(f))`: the
                // `optional` keyword wraps the declared type in `Option`.
                let rty = rust_type(&effective_field_shape(f));
                let ident = rust_field_ident(&f.name);
                let wire_field = &f.name;
                // Presence rules live in the hand-written visitor: an
                // `optional` field absent from the object binds `None`; a
                // required explicit `Option<T>` key must be present (an
                // explicit JSON `null` then decodes to `None` via the
                // Option shape decoder), preserving the derive diagnostics.
                let _ = writeln!(
                    out,
                    "        /// Event field `{wire_field}` (Rust identifier `{ident}`).\n        #[serde(rename = \"{wire_field}\")]\n        {ident}: {rty},"
                );
            }
            let _ = writeln!(out, "    }},");
        }
    }
    let _ = writeln!(out, "}}\n");
}

/// Emit the folded view state struct with a plain derived `Serialize`/
/// `Deserialize` and the explicit `Default` built from the DSL defaults.
///
/// State JSON is only ever produced by this artifact's own `Serialize` path
/// from already-decoded `i64`/`String`/… values, so the derived decoder is
/// sufficient; the exact raw-token boundary is enforced on the wire Event
/// input instead.
fn emit_rust_state(out: &mut String, spec: &ProtocolSpec) {
    let state_name = &spec.state.name;
    let _ = writeln!(
        out,
        "/// Folded protocol view state `{state_name}`.\n#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]\npub struct {state_name} {{"
    );
    for sf in &spec.state.fields {
        let ident = rust_field_ident(&sf.name);
        let wire_field = &sf.name;
        let _ = writeln!(
            out,
            "    /// State field `{wire_field}` (Rust identifier `{ident}`).\n    #[serde(rename = \"{wire_field}\")]\n    pub {ident}: {},",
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
    fn emit_rust_uses_function_local_raw_token_decoder() {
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

        // R6 scheme: RawValue capture, BTreeMap field buffer, hand-written
        // map visitor and the exact decimal token parser.
        assert!(rust.contains("use serde::de::Error as _;"));
        assert!(rust.contains("use std::collections::BTreeMap;"));
        assert!(rust.contains("serde_json::value::RawValue"));
        assert!(rust.contains("fn dsl_r6_exact_int(dsl_token: &str) -> Result<i64, String>"));
        assert!(rust.contains(
            "fn dsl_r6_decode_t0(dsl_raw: &serde_json::value::RawValue) -> Result<i64, String>"
        ));
        assert!(rust.contains("impl<'de> serde::Deserialize<'de> for RustBoundaryProbeEvent"));
        assert!(rust.contains("struct RustBoundaryProbeEventVisitor;"));
        assert!(rust.contains("deserializer.deserialize_any(RustBoundaryProbeEventVisitor)"));
        // The safe-domain message is embedded in the exact-int decoder.
        assert!(rust.contains("safe-integer range [-9007199254740991, 9007199254740991]"));
        // F7 mapped identifiers and raw wire renames survive on the
        // Serialize-only event enum with plain field types.
        assert!(rust.contains("self_: i64,"));
        assert!(rust.contains("#[serde(rename = \"self\")]"));
        assert!(rust.contains("r#gen: String,"));
        assert!(rust.contains("#[serde(rename = \"gen\")]"));
        // Presence rules: required explicit Option keeps the missing-field
        // diagnostic; the `optional` keyword binds absence to None.
        assert!(rust.contains("M::Error::missing_field(\"maybe\")"));
        assert!(rust.contains("None => None,"));
        // Recursive shapes route through child decoders.
        assert!(rust.contains("dsl_r6_decode_t"));
        // R6 P1 #3: ZERO column-0 helper items — every dsl_/Dsl helper is
        // nested inside the visitor method. A top-level `fn dsl_`/`struct Dsl`
        // would collide with user items when the artifact is `include!`d.
        for line in rust.lines() {
            let top_level_helper = line.starts_with("fn dsl_")
                || line.starts_with("struct Dsl")
                || line.starts_with("enum Dsl")
                || line.starts_with("trait Dsl");
            assert!(!top_level_helper, "top-level helper item leaked: {line}");
        }
        // The old f64-aware wrapper/checker scheme is gone entirely.
        assert!(!rust.contains("dsl_check_t"));
        assert!(!rust.contains("dsl_deser_t"));
        assert!(!rust.contains("DslListVisitor"));
        assert!(!rust.contains("DslSafeIntegerVisitor"));
        assert!(!rust.contains("visit_f64"));
        assert!(!rust.contains("deserialize_with"));
        assert!(!rust.contains("SerdeHelper"));
    }
}
