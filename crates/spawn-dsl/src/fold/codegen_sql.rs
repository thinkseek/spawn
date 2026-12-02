//! PostgreSQL DDL and projection SQL code generator for `FoldSpec`.
//!
//! The generated SQL mirrors the Rust (`codegen_rust`) and TypeScript
//! (`codegen_ts`) reducers event-by-event: events replay in `seq` order,
//! guards are NULL-safe (`IS NOT DISTINCT FROM`, matching Rust `Option`
//! equality and TS `===`/`dslDeepEq`), and every assignment's RHS reads the
//! pre-event state through per-branch snapshot variables so multiple
//! assignments in one fold block take effect simultaneously.
//!
//! Naming and wire-contract guarantees (R3 findings):
//! * State column identifiers use the RAW DSL spelling (`"taskIdMirror"` for
//!   camelCase, bare `phase`/`task_id` for snake_case, `"order"` for the
//!   reserved word), so the SQL projection keys match the wire/JSON/Rust
//!   `serde(rename=...)` keys exactly.
//! * Internal replay/snapshot variables are short deterministic names
//!   (`_ev` loop record, `_p<column-index>` snapshots) disambiguated against
//!   every raw column name; they can never shadow an OUT parameter.
//! * Each dollar-quoted body is assembled fully FIRST and wrapped with the
//!   first `$dsl_i$` tag absent from THAT body; there is no global placeholder
//!   substitution, so user literals containing `@@SPAWN_DSL_DOLLAR_TAG@@` or
//!   `$dsl_n$` are preserved verbatim.
//! * Required explicit `Option<T>` event fields get a `payload ? '<raw>'`
//!   presence guard (missing key → `RAISE EXCEPTION`), matching the Rust
//!   presence-preserving `deserialize_with` and the TS `hasOwnProperty`
//!   check. Numeric scalars/lists pass through `{proto}_dsl_safe_i64` /
//!   `{proto}_dsl_safe_int_list` helpers enforcing the shared safe-integer
//!   domain.
//! * String literals are PostgreSQL E-strings with explicit escaping of
//!   `\`, `'`, and control characters.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::fold::ast::{BinOp, EnumDecl, EventDecl, Expr, FieldDecl, ProtocolSpec, TypeExpr};

/// PostgreSQL keywords that cannot be used as bare column identifiers
/// (the PostgreSQL "reserved" list plus common type/function-ish words that
/// require quoting in `returns table` OUT parameters).
const SQL_RESERVED: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "binary",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "group",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "natural",
    "not",
    "notnull",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "outer",
    "overlaps",
    "placing",
    "primary",
    "references",
    "returning",
    "right",
    "select",
    "session_user",
    "similar",
    "some",
    "symmetric",
    "table",
    "tablesample",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

/// Render a RAW DSL field spelling as a safe SQL identifier, quoting when it
/// is reserved or not a plain `[a-z_][a-z0-9_]*` identifier. CamelCase raw
/// spellings (e.g. `taskIdMirror`) are quoted and preserve their exact case,
/// so the SQL column name equals the wire key.
fn sql_ident(raw: &str) -> String {
    let plain = !raw.is_empty()
        && raw.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && raw
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain && !SQL_RESERVED.contains(&raw) {
        raw.to_string()
    } else {
        format!("\"{}\"", raw.replace('"', "\"\""))
    }
}

/// Escape a Rust/DSL string for a PostgreSQL E-string literal: backslashes
/// and quotes are escaped, common control chars use C-style escapes, and
/// other control characters use `\xHH`.
fn sql_escape_e(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Render a string value as a PostgreSQL E-string literal.
fn sql_lit(s: &str) -> String {
    format!("E'{}'", sql_escape_e(s))
}

/// Choose the first dollar-quote tag `$dsl_i$` that does not occur in the
/// already-assembled `body`. Tags are selected per body, so independent DO
/// blocks may reuse `$dsl_0$` and a body containing user literals
/// `$dsl_0$`/`$dsl_1$` is wrapped with `$dsl_2$`.
fn choose_dollar_tag(body: &str) -> String {
    (0..10_000)
        .map(|i| format!("$dsl_{i}$"))
        .find(|tag| !body.contains(tag))
        .unwrap_or_else(|| "$dsl_safe$".to_string())
}

/// Wrap an assembled PL/pgSQL body in dollar quotes with a collision-free
/// tag chosen against that body alone. `prefix` is emitted immediately
/// before the opening tag: `"do "` for enum `DO` blocks, or the full
/// function header ending in `"as "` for `create function` bodies. The body
/// includes its own trailing newline and terminating `end;`.
fn wrap_dollar(prefix: &str, body: &str) -> String {
    let tag = choose_dollar_tag(body);
    format!("{prefix}{tag}\n{body}{tag};\n")
}

/// One state column's naming/type information.
struct SqlCol {
    /// Raw DSL field spelling (wire key and SQL column name source).
    raw: String,
    /// Rendered SQL identifier (raw spelling, quoted if necessary).
    ident: String,
    /// PostgreSQL type.
    ty: String,
}

/// Collision-free internal names for one generated fold function.
struct SqlNames {
    proto: String,
    cols: Vec<SqlCol>,
    /// Replay loop record variable (deterministic `_ev`, disambiguated).
    loop_var: String,
    /// Per-state-field pre-event snapshot variable (`_p<index>`,
    /// disambiguated), keyed by raw DSL field name.
    prev_vars: BTreeMap<String, String>,
}

impl SqlNames {
    fn new(spec: &ProtocolSpec) -> Self {
        let proto = to_snake(&spec.name);
        let cols: Vec<SqlCol> = spec
            .state
            .fields
            .iter()
            .map(|sf| {
                // F8: the SQL column carries the RAW DSL spelling (quoted
                // when camelCase/reserved), never the snake_case normalization.
                let ident = sql_ident(&sf.name);
                let ty = pg_type(&proto, &sf.ty);
                SqlCol {
                    raw: sf.name.clone(),
                    ident,
                    ty,
                }
            })
            .collect();

        // The OUT column variables occupy the PL/pgSQL variable namespace
        // under their raw spellings (quoted columns keep exact case). Reserve
        // them so internal `_ev`/`_pN` names never shadow an OUT parameter.
        let mut taken: BTreeSet<String> = cols.iter().map(|c| c.raw.clone()).collect();
        let loop_var = disambiguate("_ev", &mut taken);

        let mut prev_vars: BTreeMap<String, String> = BTreeMap::new();
        for (idx, col) in cols.iter().enumerate() {
            // Short deterministic index-based names; `_p<idx>` is far below
            // the 63-byte PostgreSQL identifier limit for any real spec.
            let base = format!("_p{idx}");
            let var = disambiguate(&base, &mut taken);
            prev_vars.insert(col.raw.clone(), var);
        }

        Self {
            proto,
            cols,
            loop_var,
            prev_vars,
        }
    }

    fn col_ident(&self, raw_field: &str) -> String {
        self.cols
            .iter()
            .find(|c| c.raw == raw_field)
            .map_or_else(|| sql_ident(raw_field), |c| c.ident.clone())
    }

    fn prev_var(&self, raw_field: &str) -> String {
        self.prev_vars
            .get(raw_field)
            .cloned()
            .unwrap_or_else(|| format!("_p_unknown_{}", to_snake(raw_field)))
    }
}

/// Append `_` to `base` until it is not in `taken`, then reserve it.
fn disambiguate(base: &str, taken: &mut BTreeSet<String>) -> String {
    let mut candidate = base.to_string();
    while taken.contains(&candidate) {
        candidate.push('_');
    }
    taken.insert(candidate.clone());
    candidate
}

/// Render PostgreSQL enum DDL, event log table, safe-integer helpers, fold
/// function, and state view.
pub fn emit_sql(spec: &ProtocolSpec) -> String {
    let proto = to_snake(&spec.name);
    let names = SqlNames::new(spec);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "-- Generated by spawn-dsl FoldSpec ({} v{})",
        spec.name, spec.version
    );

    for en in &spec.enums {
        out.push_str(&emit_enum_do(&proto, en));
    }

    let _ = writeln!(
        out,
        "create table if not exists {proto}_events (\n    seq bigserial primary key,\n    kind text not null,\n    payload jsonb not null,\n    recorded_at_ms bigint not null\n);\n"
    );

    if spec
        .events
        .iter()
        .any(|ev| ev.fields.iter().any(|f| event_numeric_shape(f).is_some()))
    {
        out.push_str(&emit_safe_int_helpers(&proto));
    }

    out.push_str(&emit_fold_function(spec, &names));

    let _ = writeln!(
        out,
        "create or replace view {proto}_state as\nselect * from {proto}_fold_state();"
    );
    out
}

/// One idempotent `DO` block creating a protocol enum type. Each block gets
/// its own collision-free dollar tag chosen against its assembled body.
fn emit_enum_do(proto: &str, en: &EnumDecl) -> String {
    let enum_ident = enum_type_ident(proto, &en.name);
    let variants: Vec<String> = en.variants.iter().map(|v| sql_lit(&to_snake(v))).collect();
    // Idempotent: re-running the generated script against an existing
    // database must not fail on `duplicate_object` (SQLSTATE 42710).
    let body = format!(
        "begin\n    create type {enum_ident} as enum ({});\nexception\n    when duplicate_object then\n        null;\nend\n",
        variants.join(", ")
    );
    wrap_dollar("do ", &body)
}

/// PL/pgSQL helpers enforcing the shared safe-integer domain at the SQL wire
/// boundary. `dsl_safe_i64` is null-passthrough (so explicit JSON `null` on
/// an `Option<Int>` field maps to SQL NULL); `dsl_safe_int_list` validates
/// every jsonb array element is an integral number in range.
fn emit_safe_int_helpers(proto: &str) -> String {
    let i64_body = r"begin
    if v is null then
        return null;
    end if;
    if v < -9007199254740991 or v > 9007199254740991 then
        raise exception 'DSL safe-integer check failed for field %: value % is outside the safe-integer range [-9007199254740991, 9007199254740991]', field_name, v using errcode = '22023';
    end if;
    return v;
end;
";
    let i64_header = format!(
        "create or replace function {proto}_dsl_safe_i64(v bigint, field_name text)\n\
         returns bigint\nlanguage plpgsql\nimmutable\nas "
    );

    let list_body = r"declare
    elem jsonb;
    n numeric;
begin
    if v is null then
        return null;
    end if;
    for elem in select jsonb_array_elements(v) loop
        if jsonb_typeof(elem) <> 'number' then
            raise exception 'DSL safe-integer check failed for field %: list element is not a JSON number', field_name using errcode = '22023';
        end if;
        n := elem::numeric;
        if n <> trunc(n) or n < -9007199254740991 or n > 9007199254740991 then
            raise exception 'DSL safe-integer check failed for field %: list element % is not an integer within [-9007199254740991, 9007199254740991]', field_name, n using errcode = '22023';
        end if;
    end loop;
    return v;
end;
";
    let list_header = format!(
        "create or replace function {proto}_dsl_safe_int_list(v jsonb, field_name text)\n\
         returns jsonb\nlanguage plpgsql\nimmutable\nas "
    );

    format!(
        "{}{}",
        wrap_dollar(&i64_header, i64_body),
        wrap_dollar(&list_header, list_body)
    )
}

/// Emit the `{proto}_fold_state()` table function. The complete PL/pgSQL
/// body is assembled first and wrapped with a tag absent from that body.
fn emit_fold_function(spec: &ProtocolSpec, names: &SqlNames) -> String {
    let proto = &names.proto;
    let mut body = String::new();

    let _ = writeln!(body, "declare");
    // Per-field pre-event snapshots (distinct from the OUT column variables).
    for col in &names.cols {
        let prev = names.prev_var(&col.raw);
        let _ = writeln!(body, "    {prev} {};", col.ty);
    }
    // The replay loop binds its row to this collision-free record variable;
    // PL/pgSQL does not implicitly declare the `FOR <var> IN query` target.
    let _ = writeln!(body, "    {} record;", names.loop_var);
    let _ = writeln!(body, "begin");

    // Initialize every OUT column from the declared state default.
    for sf in &spec.state.fields {
        let col = names.col_ident(&sf.name);
        let ty = pg_type(proto, &sf.ty);
        let default = render_sql_expr(&sf.default, None, StateRef::Current, names);
        let _ = writeln!(body, "    {col} := ({default})::{ty};");
    }

    let _ = writeln!(
        body,
        "    for {} in select e.kind as kind, e.payload as payload from {proto}_events as e order by e.seq asc loop",
        names.loop_var
    );

    for (idx, fold) in spec.folds.iter().enumerate() {
        let keyword = if idx == 0 { "if" } else { "elsif" };
        let event_lit = sql_lit(&fold.event);
        let _ = writeln!(
            body,
            "        {keyword} {loop}.kind = {event_lit} then",
            loop = names.loop_var
        );

        let ev_decl = fold_event(spec, &fold.event);

        // F10 presence contract: a required explicit `Option<T>` event
        // field must have its JSON key present. An explicit JSON `null` is
        // allowed and extracts to SQL NULL (the `None` representation); a
        // missing key is a wire-contract violation and raises cleanly.
        if let Some(ev) = ev_decl {
            for f in &ev.fields {
                if matches!(f.ty, TypeExpr::Option(_)) && !f.optional {
                    let key = sql_lit(&f.name);
                    let _ = writeln!(
                        body,
                        "            if not ({loop}.payload ? {key}) then",
                        loop = names.loop_var
                    );
                    let _ = writeln!(
                        body,
                        "                raise exception 'DSL event {event} requires payload key \"{field}\" (an explicit null is allowed)' using errcode = '22023';",
                        event = fold.event,
                        field = f.name
                    );
                    let _ = writeln!(body, "            end if;");
                }
            }
        }

        // Snapshot the whole pre-event state so assignment RHS expressions
        // observe the same values as the Rust `_dsl_prev` clone and the TS
        // object literal spread.
        for col in &names.cols {
            let prev = names.prev_var(&col.raw);
            let _ = writeln!(body, "            {prev} := {};", col.ident);
        }

        let body_indent = if let Some(guard) = &fold.guard {
            let cond = render_sql_expr(guard, ev_decl, StateRef::Current, names);
            let _ = writeln!(body, "            if {cond} then");
            "                "
        } else {
            "            "
        };

        for assign in &fold.assignments {
            let target = names.col_ident(&assign.field);
            let rhs = render_sql_expr(&assign.value, ev_decl, StateRef::Snapshot, names);
            let _ = writeln!(body, "{body_indent}{target} := {rhs};");
        }

        if fold.guard.is_some() {
            let _ = writeln!(body, "            end if;");
        }
    }
    if !spec.folds.is_empty() {
        let _ = writeln!(body, "        end if;");
    }

    let _ = writeln!(body, "    end loop;");
    let _ = writeln!(body, "    return next;");
    let _ = writeln!(body, "end;");

    let mut header = String::new();
    let _ = writeln!(header, "create or replace function {proto}_fold_state()");
    let _ = writeln!(header, "returns table (");
    for (idx, col) in names.cols.iter().enumerate() {
        let comma = if idx + 1 == names.cols.len() { "" } else { "," };
        let _ = writeln!(header, "    {} {}{comma}", col.ident, col.ty);
    }
    let _ = writeln!(header, ")");
    let _ = writeln!(header, "language plpgsql");
    let _ = writeln!(header, "stable");
    header.push_str("as ");

    wrap_dollar(&header, &body)
}

/// How a `state.<field>` reference is rendered inside a fold branch.
#[derive(Clone, Copy)]
enum StateRef {
    /// The live OUT variable (pre-assignment at guard evaluation time).
    Current,
    /// The per-branch `_dsl_prev_<field>` snapshot (assignment RHS).
    Snapshot,
}

fn fold_event<'a>(spec: &'a ProtocolSpec, event: &str) -> Option<&'a EventDecl> {
    spec.events.iter().find(|e| e.name == event)
}

/// PostgreSQL type for a `TypeExpr` in the generated schema.
fn pg_type(proto: &str, ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::String | TypeExpr::CommitId => "text".to_string(),
        TypeExpr::Int | TypeExpr::TimestampMs => "bigint".to_string(),
        TypeExpr::Bool => "boolean".to_string(),
        TypeExpr::Option(inner) => pg_type(proto, inner),
        TypeExpr::List(_) => "jsonb".to_string(),
        TypeExpr::Named(name) => enum_type_ident(proto, name),
    }
}

fn enum_type_ident(proto: &str, enum_name: &str) -> String {
    format!("{proto}_{}", to_snake(enum_name))
}

/// Render an expression as a PostgreSQL value expression.
///
/// Equality/inequality use NULL-safe operators so that `null == null` and
/// `null != <value>` behave like Rust's `Option` `PartialEq` and TypeScript's
/// `===`/`dslDeepEq`.
fn render_sql_expr(
    expr: &Expr,
    ev: Option<&EventDecl>,
    state_ref: StateRef,
    names: &SqlNames,
) -> String {
    match expr {
        Expr::StringLit(s) => sql_lit(s),
        Expr::IntLit(n) => n.to_string(),
        Expr::BoolLit(b) => b.to_string(),
        Expr::Null => "null".to_string(),
        Expr::Member(root, member) => match root.as_str() {
            "event" => render_event_member(member, ev, names),
            "state" => match state_ref {
                StateRef::Current => names.col_ident(member),
                StateRef::Snapshot => names.prev_var(member),
            },
            enum_name => {
                let enum_ident = enum_type_ident(&names.proto, enum_name);
                format!("{}::{enum_ident}", sql_lit(&to_snake(member)))
            }
        },
        Expr::Ident(id) => id.clone(),
        Expr::Binary { op, left, right } => {
            let l = render_sql_expr(left, ev, state_ref, names);
            let r = render_sql_expr(right, ev, state_ref, names);
            match op {
                BinOp::Eq => format!("({l} is not distinct from {r})"),
                BinOp::Ne => format!("({l} is distinct from {r})"),
                BinOp::And => format!("({l} and {r})"),
                BinOp::Or => format!("({l} or {r})"),
            }
        }
    }
}

/// The JSONB literal `null` used to normalize JSON null list values to SQL
/// NULL via `nullif`.
const JSON_NULL_LIT: &str = "E'null'";

/// Numeric validation shape of an event field after unwrapping one
/// `Option<T>` layer.
enum EventNumericShape {
    /// Scalar `Int`/`TimestampMs` (including `Option<Int>`/
    /// `Option<TimestampMs>`): text extraction + bigint cast + range helper.
    Scalar,
    /// `List<Int>`/`List<TimestampMs>` (including `Option<List<...>>`):
    /// jsonb extraction + per-element range helper.
    IntList,
}

/// Classify an event field's numeric wire shape for safe-integer wrapping.
fn event_numeric_shape(f: &FieldDecl) -> Option<EventNumericShape> {
    let inner = match &f.ty {
        TypeExpr::Option(inner) => inner.as_ref(),
        other => other,
    };
    match inner {
        TypeExpr::Int | TypeExpr::TimestampMs => Some(EventNumericShape::Scalar),
        TypeExpr::List(elem) if matches!(elem.as_ref(), TypeExpr::Int | TypeExpr::TimestampMs) => {
            Some(EventNumericShape::IntList)
        }
        _ => None,
    }
}

/// Extract an event payload field with the declared type.
///
/// Scalar/enum fields use `->>` (text) followed by a cast; a missing or JSON
/// null field yields SQL `NULL`, which the cast preserves. List fields stay
/// JSONB and use `->` wrapped in `nullif(..., E'null'::jsonb)` so an explicit
/// JSON `null` (or a missing key) becomes SQL `NULL` and compares equal to a
/// nullable state list under `IS NOT DISTINCT FROM`. Numeric shapes are
/// routed through the generated safe-integer helpers so out-of-domain values
/// raise a clean `22023` instead of silently truncating.
fn render_event_member(member: &str, ev: Option<&EventDecl>, names: &SqlNames) -> String {
    let loop_var = &names.loop_var;
    let key = sql_lit(member);
    let Some(ev_decl) = ev else {
        return format!("({loop_var}.payload ->> {key})");
    };
    let Some(field) = ev_decl.fields.iter().find(|f| f.name == member) else {
        return format!("({loop_var}.payload ->> {key})");
    };

    match event_numeric_shape(field) {
        Some(EventNumericShape::IntList) => {
            let extracted =
                format!("nullif(({loop_var}.payload -> {key}), {JSON_NULL_LIT}::jsonb)");
            format!(
                "{proto}_dsl_safe_int_list({extracted}, {key})",
                proto = names.proto
            )
        }
        Some(EventNumericShape::Scalar) => {
            let ty = pg_type(&names.proto, &field.ty);
            let extracted = format!("({loop_var}.payload ->> {key})::{ty}");
            format!(
                "{proto}_dsl_safe_i64({extracted}, {key})",
                proto = names.proto
            )
        }
        None => {
            // Non-numeric: List<T> (including Option<List<T>>) stays jsonb via
            // `->` + nullif; everything else is a text extraction + cast.
            let inner = match &field.ty {
                TypeExpr::Option(inner) => inner.as_ref(),
                other => other,
            };
            if matches!(inner, TypeExpr::List(_)) {
                format!("nullif(({loop_var}.payload -> {key}), {JSON_NULL_LIT}::jsonb)")
            } else {
                let ty = pg_type(&names.proto, &field.ty);
                format!("({loop_var}.payload ->> {key})::{ty}")
            }
        }
    }
}

/// Convert a PascalCase or snake_case identifier to snake_case.
pub(crate) fn to_snake(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().enumerate() {
        if ch.is_uppercase() {
            if i > 0 && !out.ends_with('_') {
                out.push('_');
            }
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        } else {
            out.push(ch);
        }
    }
    out
}
