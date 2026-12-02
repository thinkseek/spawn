//! TypeScript types, runtime validators, strict JSON parser, and pure
//! reducers generated from `FoldSpec`.
//!
//! Two runtime entry points are emitted per protocol:
//!
//! * `is<Proto>Event(raw)` is a structural type guard over an already-parsed
//!   JS value: every variant's fields are checked for presence and type
//!   (safe-integer `number`, `string`, `boolean`, `Array`, and declared enum
//!   variant sets). Arrays are rejected up front (`Array.isArray`), so an
//!   array spoofed with `Object.assign([], { kind: "…" })` never passes.
//! * `parse<Proto>EventJson(json)` parses a JSON **text** string with a
//!   fully function-local strict RFC 8259 recursive-descent parser. Every
//!   number's exact token is captured in a private `Symbol`-branded wrapper
//!   and never rounded through `Number`/`JSON.parse` before validation. The
//!   R7 boundary runs the exact PG17 `numeric` admission predicate first
//!   (BigInt exponent/scale/weight mirror of the Rust
//!   `dsl_r7_pg_number_ok`), then the same exact decimal algorithm as the
//!   Rust `dsl_r7_exact_int` and the SQL numeric checks accepts only
//!   integral tokens inside `[-9007199254740991, 9007199254740991]` (so
//!   `9007199254740991.0` and `100e-2` decode exactly while
//!   `1.00000000000000001` and `9007199254740992.0` throw); PG-limit tokens
//!   such as `0e-16384` and `1e131072` throw the shared
//!   `exceeds the PostgreSQL numeric limits` diagnostic. String parsing
//!   pairs UTF-16 surrogate escapes and rejects lone surrogates and NUL;
//!   the structural guard additionally runs module-level allocated
//!   `wireStringOk`/`wireDocOk` hygiene over already-parsed values.
//!   Container nesting is depth-capped at 128. `-0` spellings normalize to
//!   `+0` at parse time and the reducer applies type-directed canon wraps
//!   through `Option`/`List` shapes (R7 P2a).
//!
//! Every generated internal name is allocated through one unbounded
//! `TsNameAlloc` seeded with the spec's own identifiers and the exported
//! public names, so a spec declaring e.g. `enum DslNumToken` still emits a
//! compiling artifact with the parser token type renamed (`DslNumToken_0`).
//! The wire key `__proto__` is always emitted as a computed property key and
//! every field read uses bracket indexing, so computed-prototype keys cannot
//! hijack object prototypes (R7 P1 #6).
//!
//! The nullable distinction is three-way and identical on both entry
//! points:
//!
//! * `name: T optional`  → `name?: T | null` — the key may be absent
//!   (`undefined`), explicitly `null`, or a `T`;
//! * `name: Option<T>`   → `name: T | null` — the key MUST be present
//!   (`Object.prototype.hasOwnProperty`), with value `null` or `T`;
//! * `name: T`           → `name: T` — required and non-null.
//!
//! The reducer is a pure state transition with simultaneous object-literal
//! assignment semantics. Integer-family assignments through `Int`/
//! `TimestampMs` state fields — including inside `Option<…>` and `List<…>`
//! shapes — are wrapped by the allocated module-level canon helper so `-0`
//! never reaches state (R7 P2a). Comparisons involving `List<T>` operands use
//! the generated recursive allocated deep-equality helper so array values
//! compare structurally (matching Rust `Vec` `PartialEq` and SQL
//! `IS NOT DISTINCT FROM`).

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::fold::ast::{BinOp, EventDecl, Expr, FoldAssign, ProtocolSpec, TypeExpr};
use crate::fold::codegen_sql::to_snake;
use crate::fold::shape::effective_field_shape;

/// Unbounded collision-free allocator for every generated TypeScript name.
///
/// The taken set is seeded with every spec-declared module-scope identifier
/// (protocol/state/enum names, `{ENUM}_VALUES` consts, event and field
/// spellings) plus every exported public name the emitter writes
/// (`<Proto>Event`, `default<State>`, `is<Proto>Event`,
/// `parse<Proto>EventJson`, `apply<Proto>Event`). `alloc(base)` returns
/// `base` when free and otherwise `base_0`, `base_1`, … with no finite cap,
/// so a spec such as `enum DslNumToken { … }` forces the parser's local
/// token type to `DslNumToken_0` while the module enum keeps its name and
/// the `Named` decoder resolves it (R7 P1 #4).
struct TsNameAlloc {
    taken: BTreeSet<String>,
}

impl TsNameAlloc {
    fn new(spec: &ProtocolSpec) -> Self {
        let mut taken = BTreeSet::new();
        taken.insert(spec.name.clone());
        taken.insert(format!("{}Event", spec.name));
        taken.insert(spec.state.name.clone());
        taken.insert(format!("default{}", spec.state.name));
        taken.insert(format!("is{}Event", spec.name));
        taken.insert(format!("parse{}EventJson", spec.name));
        taken.insert(format!("apply{}Event", spec.name));
        for en in &spec.enums {
            taken.insert(en.name.clone());
            taken.insert(enum_values_const(&en.name));
            for v in &en.variants {
                taken.insert(v.clone());
                taken.insert(to_snake(v));
            }
        }
        for ev in &spec.events {
            taken.insert(ev.name.clone());
            for f in &ev.fields {
                taken.insert(f.name.clone());
            }
        }
        for sf in &spec.state.fields {
            taken.insert(sf.name.clone());
        }
        Self { taken }
    }

    /// Allocate `base` if it is free, else `base_0`, `base_1`, … .
    fn alloc(&mut self, base: &str) -> String {
        if self.taken.insert(base.to_string()) {
            return base.to_string();
        }
        let mut index = 0usize;
        loop {
            let candidate = format!("{base}_{index}");
            if self.taken.insert(candidate.clone()) {
                return candidate;
            }
            index += 1;
        }
    }
}

/// Allocated names for one emitted TypeScript artifact.
struct TsNames {
    /// Module-level `unknown`-value string hygiene guard.
    wire_string_ok: String,
    /// Module-level recursive document hygiene guard.
    wire_doc_ok: String,
    /// Parser `Symbol` brand name.
    num_sym: String,
    /// Parser number-token wrapper type name.
    num_token_ty: String,
    /// Parser cursor variable.
    pos: String,
    /// Parser source variable.
    src: String,
    /// Parser container-depth counter.
    depth: String,
    /// Parser fatal-error helper.
    fail: String,
    /// Parser whitespace skipper.
    skip_ws: String,
    /// Parser string literal decoder.
    parse_string: String,
    /// PG17 numeric admission predicate (BigInt mirror).
    pg_ok: String,
    /// Exact safe-integer proof, emitted only when an int family exists.
    exact_int: Option<String>,
    /// Parser number-token scanner.
    parse_number: String,
    /// Parser array scanner.
    parse_array: String,
    /// Parser object scanner.
    parse_object: String,
    /// Parser value dispatcher.
    parse_value: String,
    /// Per-shape decoder names indexed by [`TsShapes`] id.
    decoders: Vec<String>,
    /// Module-level `-0` canon normalizer, when an int-containing target exists.
    canon: Option<String>,
    /// Module-level structural equality helper, when list comparisons exist.
    deep_eq: Option<String>,
}

impl TsNames {
    /// Allocate every internal name against the shared allocator.
    fn allocate(names: &mut TsNameAlloc, shapes: &TsShapes, spec: &ProtocolSpec) -> Self {
        let wire_string_ok = names.alloc("wireStringOk");
        let wire_doc_ok = names.alloc("wireDocOk");
        let num_sym = names.alloc("dslNumSym");
        let num_token_ty = names.alloc("DslNumToken");
        let pos = names.alloc("dslPos");
        let src = names.alloc("dslSrc");
        let depth = names.alloc("dslDepth");
        let fail = names.alloc("dslFail");
        let skip_ws = names.alloc("dslSkipWs");
        let parse_string = names.alloc("dslParseString");
        let pg_ok = names.alloc("dslPgNumberOk");
        let exact_int = if shapes.contains_int_family() {
            Some(names.alloc("dslExactInt"))
        } else {
            None
        };
        let parse_number = names.alloc("dslParseNumber");
        let parse_array = names.alloc("dslParseArray");
        let parse_object = names.alloc("dslParseObject");
        let parse_value = names.alloc("dslParseValue");
        let decoders = (0..shapes.shapes().len())
            .map(|id| names.alloc(&format!("dslDecodeT{id}")))
            .collect::<Vec<_>>();
        let canon = if spec_needs_canon_int(spec) {
            Some(names.alloc("dslCanonInt"))
        } else {
            None
        };
        let deep_eq = if spec_needs_deep_eq(spec) {
            Some(names.alloc("dslDeepEq"))
        } else {
            None
        };
        Self {
            wire_string_ok,
            wire_doc_ok,
            num_sym,
            num_token_ty,
            pos,
            src,
            depth,
            fail,
            skip_ws,
            parse_string,
            pg_ok,
            exact_int,
            parse_number,
            parse_array,
            parse_object,
            parse_value,
            decoders,
            canon,
            deep_eq,
        }
    }
}

/// Render an object-literal property key.
///
/// R7 P1 #6: the wire key `__proto__` MUST use a computed key
/// (`["__proto__"]`). A literal `__proto__:` key in an object literal invokes
/// the `Object.prototype` setter and changes the new object's prototype
/// instead of creating an own data property. Every other DSL identifier is a
/// valid literal property key and is emitted raw. Field READS use bracket
/// indexing with uniform `{:?}` quoting (see [`ts_expr`]).
fn ts_literal_key(wire: &str) -> String {
    if wire == "__proto__" {
        format!("[{wire:?}]")
    } else {
        wire.to_string()
    }
}

/// Whether a type contains an integer-family leaf (`Int`/`TimestampMs`) at
/// any depth through `Option`/`List`; drives the type-directed `-0` canon
/// wrap (R7 P2a).
fn type_contains_int(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::Int | TypeExpr::TimestampMs => true,
        TypeExpr::Option(inner) | TypeExpr::List(inner) => type_contains_int(inner),
        _ => false,
    }
}

/// Emit TypeScript enums, discriminated union events, state interface, default
/// constructor, runtime validator, strict JSON parser, and pure `apply`
/// reducer. Every internal name is allocated through one [`TsNameAlloc`].
pub fn emit_typescript(spec: &ProtocolSpec) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Generated by spawn-dsl FoldSpec ({} v{})",
        spec.name, spec.version
    );

    for en in &spec.enums {
        let variants: Vec<String> = en
            .variants
            .iter()
            .map(|v| format!("{:?}", to_snake(v)))
            .collect();
        let _ = writeln!(out, "export type {} = {};", en.name, variants.join(" | "));
        let values_const = enum_values_const(&en.name);
        // Exported so enums used only by state fields (not by any event
        // field validator) still compile under `noUnusedLocals` and so web
        // UI code can enumerate the declared variants.
        let _ = writeln!(
            out,
            "export const {values_const}: readonly string[] = [{}];\n",
            variants.join(", ")
        );
    }

    let mut union_members = Vec::new();
    for ev in &spec.events {
        // The discriminator value and every field property use the RAW DSL
        // spelling, so camelCase DSL names (`workStarted`, `taskId`) are the
        // exact wire property names shared with the Rust `#[serde(rename)]`
        // attributes and the SQL JSON payload keys.
        let mut fields = vec![format!("kind: {:?}", ev.name)];
        for f in &ev.fields {
            let (marker, ty) = if f.optional {
                // `field?: T | null` — absence (undefined) is allowed.
                ("?", format!("{} | null", ts_type(&f.ty)))
            } else {
                // Plain `T` or explicit `Option<T>` → `T | null` with no `?`;
                // presence is enforced by the validator via hasOwnProperty.
                ("", ts_type(&f.ty))
            };
            fields.push(format!("{}{marker}: {ty}", f.name));
        }
        union_members.push(format!("  | {{ {} }}", fields.join("; ")));
    }
    let _ = writeln!(
        out,
        "export type {}Event =\n{};\n",
        spec.name,
        union_members.join("\n")
    );

    let _ = writeln!(out, "export interface {} {{", spec.state.name);
    for sf in &spec.state.fields {
        let _ = writeln!(out, "  {}: {};", sf.name, ts_type(&sf.ty));
    }
    let _ = writeln!(out, "}}\n");

    let mut alloc = TsNameAlloc::new(spec);
    let shapes = TsShapes::from_spec(spec);
    let tn = TsNames::allocate(&mut alloc, &shapes, spec);

    emit_ts_default_state(&mut out, spec, &tn);
    emit_ts_wire_guards(&mut out, &tn);
    emit_ts_validator(&mut out, spec, &tn);
    emit_ts_parse_json(&mut out, spec, &tn, &shapes);
    if let Some(canon) = &tn.canon {
        emit_ts_canon_int(&mut out, canon);
    }
    if let Some(deep_eq) = &tn.deep_eq {
        emit_ts_deep_eq(&mut out, deep_eq);
    }
    emit_ts_apply(&mut out, spec, &tn);
    out
}

fn enum_values_const(enum_name: &str) -> String {
    format!("{}_VALUES", to_snake(enum_name).to_ascii_uppercase())
}

/// Recursive structural equality for JSON-ish values (arrays, plain objects,
/// primitives). Used for `List<T>` comparisons where JavaScript `===` would
/// compare array references. The function is exported under its allocated
/// name so generated reducers and tests share one implementation and
/// `noUnusedLocals` stays satisfied; the self-recursive call uses the same
/// allocated name (R7 P1 #4).
fn emit_ts_deep_eq(out: &mut String, name: &str) {
    // `format!` with doubled braces so the TS braces are emitted verbatim;
    // the raw-string delimiter `"#` never occurs in body.
    let body = format!(
        r#"/// Structural equality for fold values, including arrays and nested
/// objects. Mirrors Rust `PartialEq` for `Vec<T>` and SQL
/// `IS NOT DISTINCT FROM` over JSONB-extracted lists.
export function {name}(a: unknown, b: unknown): boolean {{
  if (a === b) return true;
  if (a === null || b === null || typeof a !== "object" || typeof b !== "object") {{
    return false;
  }}
  if (globalThis.Array.isArray(a) || globalThis.Array.isArray(b)) {{
    return globalThis.Array.isArray(a) && globalThis.Array.isArray(b) && a.length === b.length &&
      a.every((item, i) => {name}(item, (b as unknown[])[i]));
  }}
  const ra = a as globalThis.Record<string, unknown>;
  const rb = b as globalThis.Record<string, unknown>;
  const keys = globalThis.Object.keys(ra);
  return keys.length === globalThis.Object.keys(rb).length &&
    keys.every((k) => globalThis.Object.prototype.hasOwnProperty.call(rb, k) && {name}(ra[k], rb[k]));
}}
"#
    );
    out.push_str(&body);
    let _ = writeln!(out);
}

/// Emit the module-level whole-wire string/document hygiene guards (R7 P1 #2).
///
/// `wireStringOk` rejects NUL bytes and unpaired UTF-16 surrogates in an
/// already-parsed JS string (the structural guard path; the strict parser
/// performs the same checks while decoding escapes). `wireDocOk` recurses
/// through arrays and plain objects and validates every object KEY with
/// `wireStringOk` as well as every string value. Both are allocated names so
/// a spec declaring e.g. `wireStringOk` as an identifier cannot collide.
fn emit_ts_wire_guards(out: &mut String, tn: &TsNames) {
    let ws = &tn.wire_string_ok;
    let wd = &tn.wire_doc_ok;
    let body = format!(
        r#"/// R7 wire hygiene: a decoded JSON string must contain no NUL and no
/// unpaired UTF-16 surrogate (lone high D800-DBFF or lone low DC00-DFFF).
function {ws}(dslV: unknown): dslV is string {{
  if (typeof dslV !== "string") return false;
  if (dslV.indexOf("\0") !== -1) return false;
  for (let dslK = 0; dslK < dslV.length; dslK += 1) {{
    const dslC = dslV.charCodeAt(dslK);
    if (dslC >= 0xd800 && dslC <= 0xdbff) {{
      if (dslK + 1 >= dslV.length) return false;
      const dslL = dslV.charCodeAt(dslK + 1);
      if (dslL < 0xdc00 || dslL > 0xdfff) return false;
      dslK += 1;
    }} else if (dslC >= 0xdc00 && dslC <= 0xdfff) {{
      return false;
    }}
  }}
  return true;
}}

/// R8 whole-document hygiene for an already-parsed wire value: every string
/// value and every object key passes `{ws}`; arrays/objects recurse. A depth
/// cap (128) and an ancestor Set reject cyclic in-memory documents without a
/// stack overflow; the Set entry is deleted on exit so shared non-cyclic DAG
/// references stay allowed.
///
/// R9 P1: every intrinsic `Set` reference is qualified through
/// `globalThis.Set` so a spec declaring `state Set` / `enum Set` (a
/// module-local type binding named `Set`) cannot shadow the generic intrinsic
/// and trigger TS2315 ("Type 'Set' is not generic") in strict tsc.
///
/// R10 P1 (once-and-for-all intrinsic sweep): EVERY JS/TS intrinsic reference
/// emitted anywhere in this artifact — in both type and value positions — is
/// reached through `globalThis.` (`Record`, `Array`, `Object`, `Set`,
/// `Number`, `String`, `BigInt`, `Symbol`, `SyntaxError`, `TypeError`,
/// `RangeError`, `parseInt`, …). A FoldSpec may name its `state` or `enum`
/// after ANY uppercase global (`Record`, `Array`, `Object`, `Error`,
/// `Number`, `String`, `JSON`, `Symbol`, `Set`, …); the spec declarations
/// bind module-scope type names (and `<ENUM>_VALUES` value consts), so an
/// unqualified generic/constructor reference could resolve to the spec binding
/// and fail strict tsc with TS2315/TS2304. Qualifying through `globalThis`
/// makes the emitted artifact immune to every such name.
/// R9 P2: `dslDepth` starts at 1 because the root event object itself counts
/// as container depth 1, aligned with the strict text parser which increments
/// depth on every opening brace or bracket entry and rejects at
/// `depth > 128`. Thus a root event plus 127 nested arrays (128 containers)
/// passes both paths, while root plus 128 nested arrays (129 containers, even
/// with an empty innermost array) is rejected by both `parse*EventJson` and
/// `is*Event`.
function {wd}(dslRaw: unknown, dslDepth: number = 1, dslSeen?: globalThis.Set<object>): boolean {{
  const dslAncestors: globalThis.Set<object> = dslSeen ?? new globalThis.Set<object>();
  // String leaves are hygiene-checked but never count toward container depth.
  if (typeof dslRaw === "string") return {ws}(dslRaw);
  if (globalThis.Array.isArray(dslRaw)) {{
    // R9 P2: dslDepth is the container depth along this path (the root event
    // object is depth 1); the gate sits at container entry exactly like the
    // strict parser's per-container increment + `depth > 128` rejection.
    if (dslDepth > 128) return false;
    if (dslAncestors.has(dslRaw)) return false;
    dslAncestors.add(dslRaw);
    try {{
      return dslRaw.every((dslItem) => {wd}(dslItem, dslDepth + 1, dslAncestors));
    }} finally {{
      dslAncestors.delete(dslRaw);
    }}
  }}
  if (dslRaw !== null && typeof dslRaw === "object") {{
    if (dslDepth > 128) return false;
    if (dslAncestors.has(dslRaw)) return false;
    dslAncestors.add(dslRaw);
    try {{
      const dslRec = dslRaw as globalThis.Record<string, unknown>;
      return globalThis.Object.keys(dslRec).every((dslKey) =>
        {ws}(dslKey) && {wd}(dslRec[dslKey], dslDepth + 1, dslAncestors));
    }} finally {{
      dslAncestors.delete(dslRaw);
    }}
  }}
  // Numbers, booleans, null and undefined are scalar leaves: accepted.
  return true;
}}
"#
    );
    out.push_str(&body);
    let _ = writeln!(out);
}

fn emit_ts_default_state(out: &mut String, spec: &ProtocolSpec, tn: &TsNames) {
    let state_name = &spec.state.name;
    let _ = writeln!(
        out,
        "export function default{state_name}(): {state_name} {{\n  return {{"
    );
    for sf in &spec.state.fields {
        let key = ts_literal_key(&sf.name);
        let value = ts_expr(&sf.default, spec, None, true, tn.deep_eq.as_deref());
        let _ = writeln!(out, "    {key}: {value},");
    }
    let _ = writeln!(out, "  }};\n}}\n");
}

fn emit_ts_validator(out: &mut String, spec: &ProtocolSpec, tn: &TsNames) {
    let upper_name = to_snake(&spec.name).to_ascii_uppercase();
    let kinds: Vec<String> = spec
        .events
        .iter()
        .map(|e| format!("{:?}", e.name))
        .collect();
    let _ = writeln!(
        out,
        // R9 P1: qualify the intrinsic through `globalThis` so a spec-declared
        // `Set` identifier cannot shadow the constructor in value position.
        "const KNOWN_{upper_name}_KINDS = new globalThis.Set<string>([{}]);\n",
        kinds.join(", ")
    );
    let _ = writeln!(
        out,
        "export function is{}Event(raw: unknown): raw is {}Event {{",
        spec.name, spec.name
    );
    let _ = writeln!(
        out,
        "  if (!{wire_doc_ok}(raw)) return false;\n  if (typeof raw !== \"object\" || raw === null || globalThis.Array.isArray(raw)) return false;\n  const rec = raw as globalThis.Record<string, unknown>;\n  if (typeof rec[\"kind\"] !== \"string\" || !KNOWN_{upper_name}_KINDS.has(rec[\"kind\"])) return false;\n  switch (rec[\"kind\"]) {{",
        wire_doc_ok = tn.wire_doc_ok
    );
    for ev in &spec.events {
        let _ = writeln!(out, "    case {:?}: {{", ev.name);
        if ev.fields.is_empty() {
            let _ = writeln!(out, "      return true;");
        } else {
            let checks: Vec<String> = ev
                .fields
                .iter()
                .map(|f| ts_field_check(f, &tn.wire_string_ok))
                .collect();
            let _ = writeln!(out, "      return (");
            for (idx, check) in checks.iter().enumerate() {
                let suffix = if idx + 1 == checks.len() { "" } else { " &&" };
                let _ = writeln!(out, "        {check}{suffix}");
            }
            let _ = writeln!(out, "      );");
        }
        let _ = writeln!(out, "    }}");
    }
    let _ = writeln!(out, "    default:\n      return false;\n  }}\n}}\n");
}

/// Runtime presence/type check for one event field against `rec.<name>`.
///
/// Three-way nullable semantics (see module docs): the `optional` keyword
/// permits an absent key; an explicit `Option<T>` type requires the key to
/// exist (own property) while allowing `null`.
/// Runtime presence/type check for one event field against `rec["wire"]`.
///
/// All reads use bracket indexing with the raw wire key quoted (R7 P1 #6),
/// and String/CommitId leaves additionally pass the allocated
/// surrogate/NUL guard (R7 P1 #2).
fn ts_field_check(f: &crate::fold::ast::FieldDecl, wire_string_ok: &str) -> String {
    let value = format!("rec[{:?}]", f.name);
    let inner = match &f.ty {
        TypeExpr::Option(inner) => inner.as_ref(),
        other => other,
    };
    let type_check = ts_type_check(inner, &value, wire_string_ok);
    if f.optional {
        // `name?: T | null`: undefined (key absent or explicit undefined),
        // null, or a valid inner value.
        format!("({value} === undefined || {value} === null || {type_check})")
    } else if matches!(f.ty, TypeExpr::Option(_)) {
        // Required `Option<T>`: the key must be an own property; its value
        // may be null or a valid inner value (undefined is rejected).
        format!(
            "(globalThis.Object.prototype.hasOwnProperty.call(rec, {:?}) && ({value} === null || {type_check}))",
            f.name
        )
    } else {
        type_check
    }
}

/// Runtime type predicate expression for a `TypeExpr` at the given value.
fn ts_type_check(ty: &TypeExpr, value: &str, wire_string_ok: &str) -> String {
    match ty {
        TypeExpr::String | TypeExpr::CommitId => {
            format!("{wire_string_ok}({value})")
        }
        TypeExpr::Int | TypeExpr::TimestampMs => {
            // Shared safe-integer domain ±(2^53-1): JSON numbers outside it
            // lose precision across Rust i64 / SQL bigint / JS number.
            // R5 F4 parity: integral float SPELLINGS (`1.0`, `1e2`) parse
            // via JSON.parse to the exact integer JS number (`1`, `100`),
            // so `Number.isInteger` + `Number.isSafeInteger` accept them —
            // the same normalization the Rust exact-token decoder and the
            // SQL numeric-first CASE perform. Fractional tokens (`1.5`) and
            // out-of-domain spellings (`9007199254740992.0` → 2^53) fail.
            format!(
                "typeof {value} === \"number\" && globalThis.Number.isInteger({value}) && globalThis.Number.isSafeInteger({value})"
            )
        }
        TypeExpr::Bool => format!("typeof {value} === \"boolean\""),
        TypeExpr::Named(name) => {
            let values = enum_values_const(name);
            format!("typeof {value} === \"string\" && {values}.includes({value})")
        }
        TypeExpr::List(inner) => {
            let item_check = ts_type_check(inner, "item", wire_string_ok);
            format!("globalThis.Array.isArray({value}) && {value}.every((item) => {item_check})")
        }
        TypeExpr::Option(inner) => {
            // Nested option: accept null/undefined or the inner type.
            let inner_check = ts_type_check(inner, value, wire_string_ok);
            format!("({value} === null || {value} === undefined || {inner_check})")
        }
    }
}

/// Event/state-field shape interner for the emitted TS strict parser.
///
/// Mirrors the Rust `R7Shapes` post-order structural deduplication; each id
/// backs an allocated `dslDecodeT<id>` module-level function in the emitted
/// artifact (R7 parser decoders are module-level in the R7 template). The ids
/// are independent of the SQL `tN` numbering and of the
/// `is<Proto>Event` validator expressions.
struct TsShapes {
    /// Distinct field shapes in post-order; the index is the decoder id.
    shapes: Vec<TypeExpr>,
}

impl TsShapes {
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
    /// the stable id; structurally equal shapes share one id.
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

    /// Id of a shape previously interned by [`TsShapes::from_spec`].
    fn id_of(&self, ty: &TypeExpr) -> usize {
        self.shapes
            .iter()
            .position(|t| t == ty)
            .unwrap_or_else(|| panic!("TsShapes::id_of: shape {ty:?} was not interned"))
    }

    /// All distinct shapes in post-order; the vector index is the decoder id.
    fn shapes(&self) -> &[TypeExpr] {
        &self.shapes
    }

    /// Whether any interned shape contains an integer-family leaf at any
    /// depth; drives emission of the exact-int decoder (R7 P1 #5).
    fn contains_int_family(&self) -> bool {
        self.shapes.iter().any(type_contains_int)
    }
}

/// Emit the module-level PG17 `numeric` admission predicate as a BigInt
/// mirror of the Rust `dsl_r7_pg_number_ok` (R7 P1 #1). The grammar scan is
/// the same RFC 8259 number walk; exponent magnitude accumulates with a
/// saturating cap just above `1_073_741_823`; `dscale = max(0, fracLen - exp)`
/// must be ≤ 16383; all-zero significands pass after the scale gate; every
/// other token's most-significant-digit position
/// `p_msd = exp + intLen - 1 - leadZeros` has Euclidean weight `p_msd / 4`
/// inside `[-32768, 32767]`. Failures throw `SyntaxError` carrying the shared
/// substring `exceeds the PostgreSQL numeric limits` with the `(exponent)`,
/// `(scale)`, or `(weight)` suffix.
fn emit_ts_pg_check(out: &mut String, pg_name: &str) {
    let block = r#"/// R7 PG17 numeric admission predicate (BigInt mirror of the Rust
/// `dsl_r7_pg_number_ok`). Throws SyntaxError with the shared
/// `exceeds the PostgreSQL numeric limits` diagnostic.
function @@PG_OK@@(dslToken: string): void {
  let dslP = 0;
  if (dslToken.charCodeAt(dslP) === 45) dslP += 1; // '-'
  const dslIntBegin = dslP;
  const dslFirst = dslToken[dslP];
  if (dslFirst === "0") {
    dslP += 1;
  } else if (dslFirst >= "1" && dslFirst <= "9") {
    while (dslToken[dslP] >= "0" && dslToken[dslP] <= "9") dslP += 1;
  } else {
    throw new globalThis.SyntaxError("invalid JSON number token: " + dslToken);
  }
  const dslIntLen = dslP - dslIntBegin;
  if (dslIntLen > 1 && dslToken[dslIntBegin] === "0") {
    throw new globalThis.SyntaxError("invalid JSON number token: " + dslToken + " (leading zero)");
  }
  let dslFracLen = 0;
  if (dslToken[dslP] === ".") {
    dslP += 1;
    const dslFracBegin = dslP;
    while (dslToken[dslP] >= "0" && dslToken[dslP] <= "9") dslP += 1;
    dslFracLen = dslP - dslFracBegin;
    if (dslFracLen === 0) {
      throw new globalThis.SyntaxError("invalid JSON number token: " + dslToken + " (digits required after '.')");
    }
  }
  let dslExpMag = 0n;
  let dslExpNeg = false;
  if (dslToken[dslP] === "e" || dslToken[dslP] === "E") {
    dslP += 1;
    if (dslToken[dslP] === "+") {
      dslP += 1;
    } else if (dslToken[dslP] === "-") {
      dslExpNeg = true;
      dslP += 1;
    }
    const dslExpBegin = dslP;
    while (dslToken[dslP] >= "0" && dslToken[dslP] <= "9") {
      // Saturate just above the admitted exponent cap so a million-digit
      // exponent cannot drive quadratic BigInt growth; scanning still advances.
      if (dslExpMag <= 1_073_741_823n) {
        dslExpMag = dslExpMag * 10n + globalThis.BigInt(dslToken.charCodeAt(dslP) - 48);
        if (dslExpMag > 1_073_741_823n) dslExpMag = 1_073_741_824n;
      }
      dslP += 1;
    }
    if (dslP === dslExpBegin) {
      throw new globalThis.SyntaxError("invalid JSON number token: " + dslToken + " (exponent digits required)");
    }
  }
  if (dslP !== dslToken.length) {
    throw new globalThis.SyntaxError("invalid JSON number token: " + dslToken + " (trailing characters)");
  }
  if (dslExpMag > 1_073_741_823n) {
    throw new globalThis.SyntaxError("number token " + dslToken + " exceeds the PostgreSQL numeric limits (exponent)");
  }
  const dslExp = dslExpNeg ? -dslExpMag : dslExpMag;
  const dslFracBig = globalThis.BigInt(dslFracLen);
  const dslDscale = dslFracBig - dslExp > 0n ? dslFracBig - dslExp : 0n;
  if (dslDscale > 16_383n) {
    throw new globalThis.SyntaxError("number token " + dslToken + " exceeds the PostgreSQL numeric limits (scale)");
  }
  let dslAllZero = true;
  let dslLeadZeros = 0;
  let dslSeenNonzero = false;
  for (let dslIdx = dslIntBegin; dslIdx < dslIntBegin + dslIntLen; dslIdx += 1) {
    if (dslToken[dslIdx] !== "0") {
      dslAllZero = false;
      dslSeenNonzero = true;
    }
    if (!dslSeenNonzero) dslLeadZeros += 1;
  }
  if (dslFracLen > 0) {
    const dslDot = dslIntBegin + dslIntLen;
    for (let dslIdx = dslDot + 1; dslIdx < dslDot + 1 + dslFracLen; dslIdx += 1) {
      if (dslToken[dslIdx] !== "0") {
        dslAllZero = false;
        dslSeenNonzero = true;
      }
      if (!dslSeenNonzero) dslLeadZeros += 1;
    }
  }
  if (dslAllZero) return;
  const dslPMsd = dslExp + globalThis.BigInt(dslIntLen) - 1n - globalThis.BigInt(dslLeadZeros);
  // Euclidean floor division by 4 (matches Rust i128::div_euclid).
  const dslWeight = dslPMsd >= 0n ? dslPMsd / 4n : -((-dslPMsd + 3n) / 4n);
  if (dslWeight < -32_768n || dslWeight > 32_767n) {
    throw new globalThis.SyntaxError("number token " + dslToken + " exceeds the PostgreSQL numeric limits (weight)");
  }
}
"#;
    out.push_str(&block.replace("@@PG_OK@@", pg_name));
    let _ = writeln!(out);
}

/// Emit the module-level exact safe-integer token proof. Its first action is
/// the R7 PG admission predicate; the remainder is the proven R6 exact
/// decimal normalization (integral tokens only inside ±(2^53-1), canonical
/// `+0` for every zero spelling).
fn emit_ts_exact_int(out: &mut String, exact_name: &str, pg_name: &str) {
    let block = r#"/// Exact RFC 8259 decimal proof for integer-family fields: PG17 admission
/// first, then integral normalization inside the safe-integer domain.
function @@EXACT_INT@@(dslToken: string): number {
  @@PG_OK@@(dslToken);
  let dslP = 0;
  let dslNegative = false;
  if (dslToken[dslP] === "-") {
    dslNegative = true;
    dslP += 1;
  }
  const dslIntBegin = dslP;
  if (dslToken[dslP] === "0") {
    dslP += 1;
  } else if (dslToken[dslP] >= "1" && dslToken[dslP] <= "9") {
    while (dslToken[dslP] >= "0" && dslToken[dslP] <= "9") dslP += 1;
  } else {
    throw new globalThis.TypeError("invalid JSON number token: " + dslToken);
  }
  const dslIntLen = dslP - dslIntBegin;
  let dslFracLen = 0;
  if (dslToken[dslP] === ".") {
    dslP += 1;
    const dslFracBegin = dslP;
    while (dslToken[dslP] >= "0" && dslToken[dslP] <= "9") dslP += 1;
    dslFracLen = dslP - dslFracBegin;
    if (dslFracLen === 0) throw new globalThis.TypeError("invalid JSON number token: " + dslToken);
  }
  let dslExp = 0;
  if (dslToken[dslP] === "e" || dslToken[dslP] === "E") {
    dslP += 1;
    let dslExpNegative = false;
    if (dslToken[dslP] === "+") {
      dslP += 1;
    } else if (dslToken[dslP] === "-") {
      dslExpNegative = true;
      dslP += 1;
    }
    const dslExpBegin = dslP;
    let dslE = 0;
    // R8 P1#1: no stale 1_000_000 clamp here. @@PG_OK@@ already admitted the
    // token under the PG17 numeric limits, whose exponent magnitude cap is
    // 1_073_741_823 -- itself an exact JS safe integer, so this accumulation
    // stays exact. The old clamp silently rewrote e.g.
    // 0.<999999 zeros>1e1000001 (scale 1 -> 10) into scale 0 -> 1.
    while (dslToken[dslP] >= "0" && dslToken[dslP] <= "9") {
      dslE = dslE * 10 + (dslToken.charCodeAt(dslP) - 48);
      dslP += 1;
    }
    if (dslP === dslExpBegin) throw new globalThis.TypeError("invalid JSON exponent: " + dslToken);
    dslExp = dslExpNegative ? -dslE : dslE;
  }
  if (dslP !== dslToken.length) {
    throw new globalThis.TypeError("trailing characters in number token: " + dslToken);
  }

  let dslSig = dslToken.slice(dslIntBegin, dslIntBegin + dslIntLen);
  if (dslFracLen > 0) {
    const dslDot = dslIntBegin + dslIntLen;
    dslSig += dslToken.slice(dslDot + 1, dslDot + 1 + dslFracLen);
  }
  let dslScale = dslExp - dslFracLen;
  const dslTrimmed = dslSig.replace(/^0+/, "");
  if (dslTrimmed === "") return 0;
  dslSig = dslTrimmed;
  const dslTrailing = dslSig.length - dslSig.replace(/0+$/, "").length;
  if (dslTrailing > 0) {
    dslSig = dslSig.slice(0, dslSig.length - dslTrailing);
    dslScale += dslTrailing;
  }
  const dslRange = "[-9007199254740991, 9007199254740991]";
  if (dslScale < 0) {
    throw new globalThis.RangeError(
      "number token " + dslToken + " is fractional; safe-integer range is " + dslRange,
    );
  }
  if (dslScale > 16 || dslSig.length + dslScale > 16) {
    throw new globalThis.RangeError(
      "number token " + dslToken + " exceeds the safe-integer range " + dslRange,
    );
  }
  let dslDigits = dslSig;
  for (let dslK = 0; dslK < dslScale; dslK += 1) dslDigits += "0";
  const dslValue = globalThis.Number(dslDigits);
  if (!globalThis.Number.isSafeInteger(dslValue) || dslValue > 9_007_199_254_740_991) {
    throw new globalThis.RangeError(
      "number token " + dslToken + " outside the safe-integer range " + dslRange,
    );
  }
  return dslNegative ? -dslValue : dslValue;
}
"#;
    out.push_str(
        &block
            .replace("@@EXACT_INT@@", exact_name)
            .replace("@@PG_OK@@", pg_name),
    );
    let _ = writeln!(out);
}

/// Emit one module-level decoder per interned event-field shape, under the
/// allocated `tn.decoders[id]` name. Integer shapes route the Symbol-branded
/// token through the allocated exact-int proof; `Named` shapes resolve the
/// spec enum's exported `{ENUM}_VALUES` const; `Option`/`List` recurse to
/// the child decoder id.
fn emit_ts_shape_decoders(out: &mut String, tn: &TsNames, shapes: &TsShapes) {
    for (id, ty) in shapes.shapes().iter().enumerate() {
        let dec = &tn.decoders[id];
        match ty {
            TypeExpr::Int | TypeExpr::TimestampMs => {
                let exact = tn
                    .exact_int
                    .as_deref()
                    .expect("int family implies exact-int emitter");
                let _ = writeln!(
                    out,
                    "function {dec}(dslNode: unknown): number {{\n  if (typeof dslNode !== \"object\" || dslNode === null) {{\n    throw new globalThis.TypeError(\"expected an exact JSON number token\");\n  }}\n  if (!({num_sym} in dslNode)) {{\n    throw new globalThis.TypeError(\"expected an exact JSON number token\");\n  }}\n  return {exact}((dslNode as {num_token_ty})[{num_sym}]);\n}}",
                    num_sym = tn.num_sym,
                    num_token_ty = tn.num_token_ty
                );
            }
            TypeExpr::String | TypeExpr::CommitId => {
                let _ = writeln!(
                    out,
                    "function {dec}(dslNode: unknown): string {{\n  if (typeof dslNode !== \"string\") throw new globalThis.TypeError(\"expected a JSON string\");\n  return dslNode;\n}}"
                );
            }
            TypeExpr::Bool => {
                let _ = writeln!(
                    out,
                    "function {dec}(dslNode: unknown): boolean {{\n  if (typeof dslNode !== \"boolean\") throw new globalThis.TypeError(\"expected a JSON boolean\");\n  return dslNode;\n}}"
                );
            }
            TypeExpr::Named(name) => {
                let values = enum_values_const(name);
                let _ = writeln!(
                    out,
                    "function {dec}(dslNode: unknown): {name} {{\n  if (typeof dslNode !== \"string\" || !{values}.includes(dslNode)) {{\n    throw new globalThis.RangeError(\"unknown {name} variant: \" + globalThis.String(dslNode));\n  }}\n  return dslNode as {name};\n}}"
                );
            }
            TypeExpr::Option(inner) => {
                let child = tn.decoders[shapes.id_of(inner)].clone();
                let inner_ts = ts_type(inner);
                let _ = writeln!(
                    out,
                    "function {dec}(dslNode: unknown): {inner_ts} | null {{\n  if (dslNode === null) return null;\n  return {child}(dslNode);\n}}"
                );
            }
            TypeExpr::List(inner) => {
                let child = tn.decoders[shapes.id_of(inner)].clone();
                let inner_ts = ts_type(inner);
                let _ = writeln!(
                    out,
                    "function {dec}(dslNode: unknown): globalThis.Array<{inner_ts}> {{\n  if (!globalThis.Array.isArray(dslNode)) throw new globalThis.TypeError(\"expected a JSON array\");\n  return dslNode.map((dslItem) => {child}(dslItem));\n}}"
                );
            }
        }
        let _ = writeln!(out);
    }
}

/// Emit `parse<Proto>EventJson(json)`: a strict RFC 8259 recursive-descent
/// parser (nested cursor/helper closures with allocated names) plus the
/// protocol presence/type dispatch to the module-level allocated decoders.
///
/// The parser never calls `JSON.parse` and never coerces a number before the
/// exact decimal proof: number leaves are `Symbol`-branded token wrappers.
/// The R7 skeleton pairs UTF-16 surrogate escapes, rejects NUL, runs the
/// BigInt PG predicate on every token, and caps container nesting at 128.
#[allow(clippy::too_many_lines)] // the strict parser skeleton is one contiguous emitted block
fn emit_ts_parse_json(out: &mut String, spec: &ProtocolSpec, tn: &TsNames, shapes: &TsShapes) {
    let proto = &spec.name;
    // Module-level number-token brand and wrapper type (allocated names so a
    // spec declaring `DslNumToken` cannot collide with the parser token type).
    // R10: the brand constructor is reached through `globalThis.Symbol` so a
    // spec declaring `enum Symbol` cannot shadow it in value space; the
    // `const` without an explicit annotation infers `unique symbol` from the
    // Symbol call, which is required for the computed key in the wrapper type.
    let _ = writeln!(
        out,
        "const {num_sym} = globalThis.Symbol(\"dslExactNumber\");\ntype {num_token_ty} = {{ readonly [{num_sym}]: string }};\n",
        num_sym = tn.num_sym,
        num_token_ty = tn.num_token_ty
    );
    emit_ts_pg_check(out, &tn.pg_ok);
    if let Some(exact) = &tn.exact_int {
        emit_ts_exact_int(out, exact, &tn.pg_ok);
    }
    emit_ts_shape_decoders(out, tn, shapes);
    let _ = writeln!(
        out,
        "/// Strict JSON-text parser and exact safe-integer decoder for `{proto}Event`.\n///\n/// Hand-written RFC 8259 recursive-descent parser: number tokens are\n/// captured verbatim in a `Symbol` wrapper and validated by the allocated\n/// exact-int proof (PG17 admission first, then the safe-integer decimal\n/// proof mirroring the Rust emitter). Throws `SyntaxError` for malformed JSON\n/// / non-object roots / missing fields / PG-limit or nesting violations and\n/// `RangeError` for numbers outside the safe-integer domain.\nexport function parse{proto}EventJson(json: string): {proto}Event {{"
    );
    let skeleton = r#"  let @@POS@@ = 0;
  const @@SRC@@: string = json;
  let @@DEPTH@@ = 0;

  function @@FAIL@@(dslMessage: string): never {
    throw new globalThis.SyntaxError(
      "FoldSpec JSON parse: " + dslMessage + " (position " + @@POS@@ + ")",
    );
  }

  function @@SKIP_WS@@(): void {
    while (@@POS@@ < @@SRC@@.length) {
      const dslCode = @@SRC@@.charCodeAt(@@POS@@);
      if (dslCode === 0x20 || dslCode === 0x09 || dslCode === 0x0a || dslCode === 0x0d) {
        @@POS@@ += 1;
      } else {
        break;
      }
    }
  }

  function @@PARSE_STRING@@(): string {
    @@POS@@ += 1; // opening quote
    let dslOut = "";
    while (@@POS@@ < @@SRC@@.length) {
      const dslCh = @@SRC@@[@@POS@@];
      if (dslCh === '"') {
        @@POS@@ += 1;
        // R8 P1 #2: gate the DECODED string at this single chokepoint so
        // literal lone surrogates (raw UTF-16 code units in the source text,
        // which the escape-only checks above cannot see) are rejected for
        // values, object keys and every nested/ignored string alike.
        if (!@@WIRE_OK@@(dslOut)) {
          @@FAIL@@("decoded JSON string contains a lone surrogate or NUL");
        }
        return dslOut;
      }
      if (dslCh === "\\") {
        @@POS@@ += 1;
        if (@@POS@@ >= @@SRC@@.length) @@FAIL@@("unterminated escape");
        const dslEsc = @@SRC@@[@@POS@@];
        if (dslEsc === '"') {
          dslOut += '"';
          @@POS@@ += 1;
        } else if (dslEsc === "\\") {
          dslOut += "\\";
          @@POS@@ += 1;
        } else if (dslEsc === "/") {
          dslOut += "/";
          @@POS@@ += 1;
        } else if (dslEsc === "b") {
          dslOut += "\b";
          @@POS@@ += 1;
        } else if (dslEsc === "f") {
          dslOut += "\f";
          @@POS@@ += 1;
        } else if (dslEsc === "n") {
          dslOut += "\n";
          @@POS@@ += 1;
        } else if (dslEsc === "r") {
          dslOut += "\r";
          @@POS@@ += 1;
        } else if (dslEsc === "t") {
          dslOut += "\t";
          @@POS@@ += 1;
        } else if (dslEsc === "u") {
          const dslHex = @@SRC@@.slice(@@POS@@ + 1, @@POS@@ + 5);
          if (!/^[0-9a-fA-F]{4}$/.test(dslHex)) @@FAIL@@("bad unicode escape");
          const dslCode = globalThis.parseInt(dslHex, 16);
          if (dslCode >= 0xd800 && dslCode <= 0xdbff) {
            // R7 P1 #2: a high surrogate escape must be immediately
            // followed by a paired low surrogate escape \uDC00-\uDFFF.
            if (@@POS@@ + 11 > @@SRC@@.length) {
              @@FAIL@@("unpaired high surrogate escape");
            }
            if (@@SRC@@[@@POS@@ + 5] !== "\\" || @@SRC@@[@@POS@@ + 6] !== "u") {
              @@FAIL@@("unpaired high surrogate escape");
            }
            const dslLowHex = @@SRC@@.slice(@@POS@@ + 7, @@POS@@ + 11);
            if (!/^[0-9a-fA-F]{4}$/.test(dslLowHex)) @@FAIL@@("bad unicode escape");
            const dslLow = globalThis.parseInt(dslLowHex, 16);
            if (dslLow < 0xdc00 || dslLow > 0xdfff) {
              @@FAIL@@("unpaired high surrogate escape");
            }
            dslOut += globalThis.String.fromCharCode(dslCode, dslLow);
            @@POS@@ += 11;
          } else if (dslCode >= 0xdc00 && dslCode <= 0xdfff) {
            @@FAIL@@("unpaired low surrogate escape");
          } else if (dslCode === 0x0000) {
            @@FAIL@@("NUL character in JSON string literal");
          } else {
            dslOut += globalThis.String.fromCharCode(dslCode);
            @@POS@@ += 5;
          }
        } else {
          @@FAIL@@("invalid escape");
        }
      } else {
        if (dslCh.charCodeAt(0) < 0x20) @@FAIL@@("unescaped control character");
        dslOut += dslCh;
        @@POS@@ += 1;
      }
    }
    @@FAIL@@("unterminated string");
  }

  function @@PARSE_NUMBER@@(): @@NUM_TY@@ {
    const dslStart = @@POS@@;
    if (@@SRC@@[@@POS@@] === "-") @@POS@@ += 1;
    if (@@SRC@@[@@POS@@] === "0") {
      @@POS@@ += 1;
    } else if (@@SRC@@[@@POS@@] >= "1" && @@SRC@@[@@POS@@] <= "9") {
      while (@@SRC@@[@@POS@@] >= "0" && @@SRC@@[@@POS@@] <= "9") @@POS@@ += 1;
    } else {
      @@FAIL@@("invalid number start");
    }
    if (@@SRC@@[@@POS@@] === ".") {
      @@POS@@ += 1;
      const dslFracStart = @@POS@@;
      while (@@SRC@@[@@POS@@] >= "0" && @@SRC@@[@@POS@@] <= "9") @@POS@@ += 1;
      if (@@POS@@ === dslFracStart) @@FAIL@@("invalid fraction");
    }
    if (@@SRC@@[@@POS@@] === "e" || @@SRC@@[@@POS@@] === "E") {
      @@POS@@ += 1;
      if (@@SRC@@[@@POS@@] === "+" || @@SRC@@[@@POS@@] === "-") @@POS@@ += 1;
      const dslExpStart = @@POS@@;
      while (@@SRC@@[@@POS@@] >= "0" && @@SRC@@[@@POS@@] <= "9") @@POS@@ += 1;
      if (@@POS@@ === dslExpStart) @@FAIL@@("invalid exponent");
    }
    const dslToken = @@SRC@@.slice(dslStart, @@POS@@);
    // R7 P1 #1: the exact PG17 numeric admission predicate runs on EVERY
    // number token before any safe-integer proof or JS number production.
    @@PG_OK@@(dslToken);
    return { [@@NUM_SYM@@]: dslToken };
  }

  function @@PARSE_ARRAY@@(): unknown[] {
    @@POS@@ += 1;
    @@DEPTH@@ += 1;
    if (@@DEPTH@@ > 128) {
      throw new globalThis.SyntaxError("JSON nesting depth exceeded (max 128) at position " + @@POS@@);
    }
    const dslArr: unknown[] = [];
    @@SKIP_WS@@();
    if (@@SRC@@[@@POS@@] === "]") {
      @@POS@@ += 1;
      @@DEPTH@@ -= 1;
      return dslArr;
    }
    for (;;) {
      dslArr.push(@@PARSE_VALUE@@());
      @@SKIP_WS@@();
      if (@@SRC@@[@@POS@@] === ",") {
        @@POS@@ += 1;
      } else if (@@SRC@@[@@POS@@] === "]") {
        @@POS@@ += 1;
        @@DEPTH@@ -= 1;
        return dslArr;
      } else {
        @@FAIL@@("expected ',' or ']'");
      }
    }
  }

  function @@PARSE_OBJECT@@(): globalThis.Record<string, unknown> {
    @@POS@@ += 1;
    @@DEPTH@@ += 1;
    if (@@DEPTH@@ > 128) {
      throw new globalThis.SyntaxError("JSON nesting depth exceeded (max 128) at position " + @@POS@@);
    }
    const dslObj = globalThis.Object.create(null) as globalThis.Record<string, unknown>;
    @@SKIP_WS@@();
    if (@@SRC@@[@@POS@@] === "}") {
      @@POS@@ += 1;
      @@DEPTH@@ -= 1;
      return dslObj;
    }
    for (;;) {
      @@SKIP_WS@@();
      if (@@SRC@@[@@POS@@] !== '"') @@FAIL@@("object key must be a string");
      const dslKey = @@PARSE_STRING@@();
      @@SKIP_WS@@();
      if (@@SRC@@[@@POS@@] !== ":") @@FAIL@@("expected ':' after object key");
      @@POS@@ += 1;
      dslObj[dslKey] = @@PARSE_VALUE@@();
      @@SKIP_WS@@();
      if (@@SRC@@[@@POS@@] === ",") {
        @@POS@@ += 1;
      } else if (@@SRC@@[@@POS@@] === "}") {
        @@POS@@ += 1;
        @@DEPTH@@ -= 1;
        return dslObj;
      } else {
        @@FAIL@@("expected ',' or '}' in object");
      }
    }
  }

  function @@PARSE_VALUE@@(): unknown {
    @@SKIP_WS@@();
    const dslCh = @@SRC@@[@@POS@@];
    if (dslCh === '"') return @@PARSE_STRING@@();
    if (dslCh === "{") return @@PARSE_OBJECT@@();
    if (dslCh === "[") return @@PARSE_ARRAY@@();
    if (dslCh === "-" || (dslCh >= "0" && dslCh <= "9")) return @@PARSE_NUMBER@@();
    if (@@SRC@@.startsWith("true", @@POS@@)) {
      @@POS@@ += 4;
      return true;
    }
    if (@@SRC@@.startsWith("false", @@POS@@)) {
      @@POS@@ += 5;
      return false;
    }
    if (@@SRC@@.startsWith("null", @@POS@@)) {
      @@POS@@ += 4;
      return null;
    }
    @@FAIL@@("unexpected JSON character");
  }

  @@SKIP_WS@@();
  const dslRoot = @@PARSE_VALUE@@();
  @@SKIP_WS@@();
  if (@@POS@@ !== @@SRC@@.length) @@FAIL@@("trailing characters after JSON value");
  if (typeof dslRoot !== "object" || dslRoot === null || globalThis.Array.isArray(dslRoot)) {
    throw new globalThis.SyntaxError("FoldSpec event JSON root must be a plain object");
  }
  const dslRec = dslRoot as globalThis.Record<string, unknown>;
"#
    .replace("@@POS@@", &tn.pos)
    .replace("@@SRC@@", &tn.src)
    .replace("@@DEPTH@@", &tn.depth)
    .replace("@@FAIL@@", &tn.fail)
    .replace("@@SKIP_WS@@", &tn.skip_ws)
    .replace("@@PARSE_STRING@@", &tn.parse_string)
    .replace("@@PARSE_NUMBER@@", &tn.parse_number)
    .replace("@@PARSE_ARRAY@@", &tn.parse_array)
    .replace("@@PARSE_OBJECT@@", &tn.parse_object)
    .replace("@@PARSE_VALUE@@", &tn.parse_value)
    .replace("@@NUM_SYM@@", &tn.num_sym)
    .replace("@@NUM_TY@@", &tn.num_token_ty)
    .replace("@@PG_OK@@", &tn.pg_ok)
    .replace("@@WIRE_OK@@", &tn.wire_string_ok);
    out.push_str(&skeleton);

    let _ = writeln!(
        out,
        "  if (!globalThis.Object.prototype.hasOwnProperty.call(dslRec, \"kind\") || typeof dslRec[\"kind\"] !== \"string\") {{\n    throw new globalThis.SyntaxError(\"missing string `kind` field\");\n  }}\n  const dslKind: string = dslRec[\"kind\"];\n  switch (dslKind) {{"
    );
    for ev in &spec.events {
        let _ = writeln!(out, "    case {:?}: {{", ev.name);
        for (fi, f) in ev.fields.iter().enumerate() {
            let shape = effective_field_shape(f);
            let sid = shapes.id_of(&shape);
            let dec = &tn.decoders[sid];
            let wire = &f.name;
            let wire_q = format!("{wire:?}");
            if f.optional {
                let field_ts = ts_type(&shape);
                let _ = writeln!(
                    out,
                    "      const dslF{fi}: {field_ts} | undefined = globalThis.Object.prototype.hasOwnProperty.call(dslRec, {wire_q})\n        ? {dec}(dslRec[{wire_q}])\n        : undefined;"
                );
            } else {
                let _ = writeln!(
                    out,
                    "      if (!globalThis.Object.prototype.hasOwnProperty.call(dslRec, {wire_q})) {{\n        throw new globalThis.SyntaxError(\"missing field `{wire}`\");\n      }}\n      const dslF{fi} = {dec}(dslRec[{wire_q}]);"
                );
            }
        }
        let _ = writeln!(out, "      return {{");
        let _ = writeln!(out, "        kind: {:?},", ev.name);
        for (fi, f) in ev.fields.iter().enumerate() {
            let key = ts_literal_key(&f.name);
            let _ = writeln!(out, "        {key}: dslF{fi},");
        }
        let _ = writeln!(out, "      }};");
        let _ = writeln!(out, "    }}");
    }
    let _ = writeln!(
        out,
        "    default: {{\n      throw new globalThis.SyntaxError(\"unknown event kind: \" + dslKind);\n    }}\n  }}\n}}"
    );
}

fn emit_ts_apply(out: &mut String, spec: &ProtocolSpec, tn: &TsNames) {
    let state_name = &spec.state.name;
    let proto = &spec.name;
    let _ = writeln!(
        out,
        "export function apply{proto}Event(\n  state: {state_name},\n  event: {proto}Event,\n): {state_name} {{\n  switch (event[{:?}]) {{",
        "kind"
    );

    let mut handled = BTreeSet::new();
    for fold in &spec.folds {
        handled.insert(fold.event.as_str());
        let ev_decl = spec.events.iter().find(|e| e.name == fold.event);
        let _ = writeln!(out, "    case {:?}: {{", fold.event);
        if let Some(guard) = &fold.guard {
            let cond = ts_expr(guard, spec, ev_decl, true, tn.deep_eq.as_deref());
            let _ = writeln!(out, "      if (!({cond})) return state;");
        }
        let _ = writeln!(out, "      return {{\n        ...state,");
        for assign in &fold.assignments {
            let rhs = ts_assign_expr(
                assign,
                ev_decl,
                spec,
                tn.canon.as_deref(),
                tn.deep_eq.as_deref(),
            );
            let key = ts_literal_key(&assign.field);
            let _ = writeln!(out, "        {key}: {rhs},");
        }
        let _ = writeln!(out, "      }};\n    }}");
    }

    if spec
        .events
        .iter()
        .any(|ev| !handled.contains(ev.name.as_str()))
    {
        let _ = writeln!(out, "    default:\n      return state;");
    }

    let _ = writeln!(out, "  }}\n}}");
}

/// Type-directed `-0` canon wrap for one assignment RHS against the target
/// state field type (R7 P2a). Bare integer-family leaves become
/// `canon(expr)`; `Option<Int…>` becomes a null-safe IIFE; `List<Int…>`
/// becomes a typed `.map`; wrapping recurses through nested `Option`/`List`.
/// Non-integer types return `expr` unchanged.
fn ts_canon_wrap(expr: &str, ty: &TypeExpr, canon: &str) -> String {
    match ty {
        TypeExpr::Int | TypeExpr::TimestampMs => format!("{canon}({expr})"),
        TypeExpr::Option(inner) => {
            let wrapped = ts_canon_wrap("dslV", inner, canon);
            let param_ty = format!("{} | null", ts_type(inner));
            format!("((dslV: {param_ty}) => dslV === null ? null : {wrapped})({expr})")
        }
        TypeExpr::List(inner) => {
            let wrapped = ts_canon_wrap("dslItem", inner, canon);
            let item_ty = ts_type(inner);
            format!("({expr}).map((dslItem: {item_ty}) => {wrapped})")
        }
        _ => expr.to_string(),
    }
}

/// Render an assignment RHS, collapsing a nullable event field to `null`
/// (`event["field"] ?? null`) when it flows into a nullable state field so
/// the generated reducer keeps the `T | null` state type exact. Then, for any
/// integer-family target (including inside `Option`/`List`), the RHS is
/// wrapped by the allocated canon helper so `-0` is normalized to `+0` in
/// reducer output (R7 P2a; parity with the Rust `i64` decoder and the SQL
/// bigint path).
fn ts_assign_expr(
    assign: &FoldAssign,
    ev: Option<&EventDecl>,
    spec: &ProtocolSpec,
    canon_name: Option<&str>,
    deep_name: Option<&str>,
) -> String {
    let rendered = ts_expr(&assign.value, spec, ev, true, deep_name);
    let mut expr = rendered;
    if let Expr::Member(root, member) = &assign.value
        && root == "event"
        && let Some(ev_decl) = ev
        && let Some(field) = ev_decl.fields.iter().find(|f| &f.name == member)
    {
        let target_nullable = spec
            .state
            .fields
            .iter()
            .find(|sf| sf.name == assign.field)
            .is_some_and(|sf| matches!(sf.ty, TypeExpr::Option(_)));
        let source_nullable = field.optional || matches!(field.ty, TypeExpr::Option(_));
        if target_nullable && source_nullable {
            expr = format!("{expr} ?? null");
        }
    }
    if let Some(target_sf) = spec.state.fields.iter().find(|sf| sf.name == assign.field)
        && type_contains_int(&target_sf.ty)
        && let Some(canon) = canon_name
    {
        expr = ts_canon_wrap(&expr, &target_sf.ty, canon);
    }
    expr
}

/// Whether any fold assignment writes an integer-family state field at any
/// depth through `Option`/`List`; the module-level canon helper is emitted
/// only in that case so `noUnusedLocals` stays satisfied (R7 P1 #5/P2a).
fn spec_needs_canon_int(spec: &ProtocolSpec) -> bool {
    spec.folds.iter().any(|fold| {
        fold.assignments.iter().any(|assign| {
            spec.state
                .fields
                .iter()
                .any(|sf| sf.name == assign.field && type_contains_int(&sf.ty))
        })
    })
}

/// Emit the module-level `-0` → `+0` normalizer under its allocated name,
/// used by the type-directed integer assignment wraps.
fn emit_ts_canon_int(out: &mut String, name: &str) {
    let body = format!(
        r"/// Normalize integer reducer outputs: `n === 0` catches both `+0` and `-0`
/// and returns the canonical positive zero, so state never carries negative
/// zero across the Rust/SQL/TypeScript boundary (R7 P2a).
function {name}(n: number): number {{
  return n === 0 ? 0 : n;
}}
"
    );
    out.push_str(&body);
    let _ = writeln!(out);
}

fn ts_type(ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::String | TypeExpr::CommitId => "string".to_string(),
        TypeExpr::Int | TypeExpr::TimestampMs => "number".to_string(),
        TypeExpr::Bool => "boolean".to_string(),
        TypeExpr::Option(inner) => format!("{} | null", ts_type(inner)),
        // R10: qualify the generic through `globalThis` so a spec declaring
        // `state Array` / `enum Array` (a module-local non-generic type binding
        // named `Array`) cannot shadow the intrinsic and trip TS2315.
        TypeExpr::List(inner) => format!("globalThis.Array<{}>", ts_type(inner)),
        TypeExpr::Named(name) => name.clone(),
    }
}

/// Declared TS-side type of an expression operand, enough to detect
/// `List<T>` operands that need structural equality.
fn ts_expr_decl_type(expr: &Expr, spec: &ProtocolSpec, ev: Option<&EventDecl>) -> Option<TypeExpr> {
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

fn type_contains_list(ty: &TypeExpr) -> bool {
    match ty {
        TypeExpr::List(_) => true,
        TypeExpr::Option(inner) => type_contains_list(inner),
        _ => false,
    }
}

/// Whether an equality/inequality expression (including under `and`/`or`)
/// compares a `List<T>`-typed operand.
fn comparison_uses_list(expr: &Expr, spec: &ProtocolSpec, ev: Option<&EventDecl>) -> bool {
    match expr {
        Expr::Binary { op, left, right } => match op {
            BinOp::Eq | BinOp::Ne => {
                ts_expr_decl_type(left, spec, ev).is_some_and(|t| type_contains_list(&t))
                    || ts_expr_decl_type(right, spec, ev).is_some_and(|t| type_contains_list(&t))
            }
            BinOp::And | BinOp::Or => {
                comparison_uses_list(left, spec, ev) || comparison_uses_list(right, spec, ev)
            }
        },
        _ => false,
    }
}

/// Whether any fold guard or assignment value in the spec compares lists;
/// only then is the recursive `dslDeepEq` helper emitted.
fn spec_needs_deep_eq(spec: &ProtocolSpec) -> bool {
    spec.folds.iter().any(|fold| {
        let ev = spec.events.iter().find(|e| e.name == fold.event);
        fold.guard
            .as_ref()
            .is_some_and(|g| comparison_uses_list(g, spec, ev))
            || fold
                .assignments
                .iter()
                .any(|a| comparison_uses_list(&a.value, spec, ev))
    })
}

/// Render one comparison operand, normalizing nullable event reads with
/// `?? null` so an absent optional field (`undefined`) compares equal to
/// state `null` — matching the Rust `Option` rendering and SQL NULL-safe
/// `IS NOT DISTINCT FROM`.
/// Render one comparison operand, normalizing nullable event reads with
/// `?? null` so an absent optional field (`undefined`) compares equal to
/// state `null` — matching the Rust `Option` rendering and SQL NULL-safe
/// `IS NOT DISTINCT FROM`. Member reads use bracket indexing (R7 P1 #6).
fn ts_cmp_operand(
    expr: &Expr,
    spec: &ProtocolSpec,
    ev: Option<&EventDecl>,
    deep_name: Option<&str>,
) -> String {
    let rendered = ts_expr(expr, spec, ev, false, deep_name);
    if let Expr::Member(root, member) = expr
        && root == "event"
        && let Some(decl) = ev
        && let Some(f) = decl.fields.iter().find(|f| &f.name == member)
        && (f.optional || matches!(f.ty, TypeExpr::Option(_)))
    {
        format!("({rendered} ?? null)")
    } else {
        rendered
    }
}

fn ts_eq_ne(
    op: BinOp,
    left: &Expr,
    right: &Expr,
    spec: &ProtocolSpec,
    ev: Option<&EventDecl>,
    top_level: bool,
    deep_name: Option<&str>,
) -> String {
    let is_eq = matches!(op, BinOp::Eq);
    let deep = comparison_uses_list(
        &Expr::Binary {
            op,
            left: Box::new(left.clone()),
            right: Box::new(right.clone()),
        },
        spec,
        ev,
    );
    let l = ts_cmp_operand(left, spec, ev, deep_name);
    let r = ts_cmp_operand(right, spec, ev, deep_name);
    let rendered = if deep {
        // A list comparison implies `spec_needs_deep_eq`, so the allocated
        // deep-equality helper name is always present.
        let deep_fn = deep_name.expect("list comparison requires the allocated deep-eq helper");
        if is_eq {
            format!("{deep_fn}({l}, {r})")
        } else {
            format!("!{deep_fn}({l}, {r})")
        }
    } else {
        let sym = if is_eq { "===" } else { "!==" };
        format!("{l} {sym} {r}")
    };
    if top_level {
        rendered
    } else {
        format!("({rendered})")
    }
}

/// Render a Fold expression as TypeScript. `deep_name` is the allocated
/// module-level structural-equality helper used for `List` comparisons.
///
/// Every `event.<wire>` / `state.<wire>` member read is emitted as a bracket
/// access with Rust-`Debug`-quoted wire key (`event["taskId"]`,
/// `state["__proto__"]`), so computed-prototype wire keys cannot be confused
/// with prototype access (R7 P1 #6). Enum member references render the
/// snake_case wire variant string literal.
fn ts_expr(
    expr: &Expr,
    spec: &ProtocolSpec,
    ev: Option<&EventDecl>,
    top_level: bool,
    deep_name: Option<&str>,
) -> String {
    match expr {
        Expr::StringLit(s) => format!("{s:?}"),
        Expr::IntLit(n) => n.to_string(),
        Expr::BoolLit(b) => b.to_string(),
        Expr::Null => "null".to_string(),
        Expr::Member(root, member) => match root.as_str() {
            "event" => format!("event[{member:?}]"),
            "state" => format!("state[{member:?}]"),
            _enum_name => format!("{:?}", to_snake(member)),
        },
        Expr::Ident(id) => id.clone(),
        Expr::Binary { op, left, right } => {
            if matches!(op, BinOp::Eq | BinOp::Ne) {
                return ts_eq_ne(*op, left, right, spec, ev, top_level, deep_name);
            }
            let sym = match op {
                BinOp::And => "&&",
                BinOp::Or => "||",
                BinOp::Eq | BinOp::Ne => unreachable!("handled above"),
            };
            let rendered = format!(
                "{} {sym} {}",
                ts_expr(left, spec, ev, false, deep_name),
                ts_expr(right, spec, ev, false, deep_name)
            );
            if top_level {
                rendered
            } else {
                format!("({rendered})")
            }
        }
    }
}
