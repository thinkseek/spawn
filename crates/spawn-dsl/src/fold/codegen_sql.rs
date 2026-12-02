//! PostgreSQL DDL and projection SQL code generator for `FoldSpec`.
//!
//! The generated SQL mirrors the Rust (`codegen_rust`) and TypeScript
//! (`codegen_ts`) reducers event-by-event: events replay in `seq` order,
//! guards are NULL-safe (`IS NOT DISTINCT FROM`, matching Rust `Option`
//! equality and TS `===`/`dslDeepEq`), and every assignment's RHS reads the
//! pre-event state through per-branch snapshot variables so multiple
//! assignments in one fold block take effect simultaneously.
//!
//! Naming safety (R1 findings):
//! * Internal replay/snapshot variables use the `_dsl_` prefix and are
//!   disambiguated against EVERY state column name (and each other) by
//!   appending `_`, so a state field literally named `ev` or `_dsl_ev` can
//!   never collide with the loop record or a snapshot.
//! * State column identifiers are double-quoted when they are SQL reserved
//!   words or otherwise non-plain; references use the same rendered ident.
//! * String literals are PostgreSQL E-strings with explicit escaping of
//!   `\`, `'`, and control characters.
//! * Dollar-quoted function/DO bodies use a tag chosen at generation time
//!   (`$spawn_dsl_0$`, `$spawn_dsl_1$`, …) that does not occur anywhere in
//!   the body, so user data containing a dollar tag cannot break quoting.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::fold::ast::{BinOp, EventDecl, Expr, ProtocolSpec, TypeExpr};

/// Temporary placeholder for dollar-quote delimiters; replaced after the
/// whole body is assembled and a collision-free tag is chosen.
const DOLLAR_PLACEHOLDER: &str = "@@SPAWN_DSL_DOLLAR_TAG@@";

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

/// Render a snake_case DSL-derived name as a safe SQL identifier, quoting
/// when it is reserved or not a plain `[a-z_][a-z0-9_]*` identifier.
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

/// Choose a dollar-quote tag `$spawn_dsl_i$` that does not occur in `body`.
fn choose_dollar_tag(body: &str) -> String {
    (0..10_000)
        .map(|i| format!("$spawn_dsl_{i}$"))
        .find(|tag| !body.contains(tag))
        .unwrap_or_else(|| "$spawn_dsl_safe$".to_string())
}

/// One state column's naming/type information.
struct SqlCol {
    /// Raw DSL field spelling (used for lookup from AST member names).
    raw: String,
    /// snake_case form used as the SQL column base.
    snake: String,
    /// Rendered SQL identifier (quoted if necessary).
    ident: String,
    /// PostgreSQL type.
    ty: String,
}

/// Collision-free internal names for one generated fold function.
struct SqlNames {
    proto: String,
    cols: Vec<SqlCol>,
    /// Replay loop record variable (e.g. `_dsl_ev`).
    loop_var: String,
    /// Per-state-field pre-event snapshot variable, keyed by raw DSL name.
    prev_vars: BTreeSet<(String, String)>,
}

impl SqlNames {
    fn new(spec: &ProtocolSpec) -> Self {
        let proto = to_snake(&spec.name);
        let cols: Vec<SqlCol> = spec
            .state
            .fields
            .iter()
            .map(|sf| {
                let snake = to_snake(&sf.name);
                let ident = sql_ident(&snake);
                let ty = pg_type(&proto, &sf.ty);
                SqlCol {
                    raw: sf.name.clone(),
                    snake,
                    ident,
                    ty,
                }
            })
            .collect();

        // The OUT column names occupy the PL/pgSQL variable namespace.
        let mut taken: BTreeSet<String> = cols.iter().map(|c| c.snake.clone()).collect();
        let loop_var = disambiguate("_dsl_ev", &mut taken);

        let mut prev_vars: BTreeSet<(String, String)> = BTreeSet::new();
        for c in &cols {
            let base = format!("_dsl_prev_{}", c.snake);
            let var = disambiguate(&base, &mut taken);
            prev_vars.insert((c.raw.clone(), var));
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
            .map_or_else(|| sql_ident(&to_snake(raw_field)), |c| c.ident.clone())
    }

    fn prev_var(&self, raw_field: &str) -> String {
        self.prev_vars
            .iter()
            .find(|(raw, _)| raw == raw_field)
            .map_or_else(
                || format!("_dsl_prev_{}", to_snake(raw_field)),
                |(_, var)| var.clone(),
            )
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

/// Render PostgreSQL enum DDL, event log table, fold function, and state view.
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
        let enum_ident = enum_type_ident(&proto, &en.name);
        let variants: Vec<String> = en.variants.iter().map(|v| sql_lit(&to_snake(v))).collect();
        // Idempotent: re-running the generated script against an existing
        // database must not fail on `duplicate_object` (SQLSTATE 42710).
        let _ = writeln!(
            out,
            "do {ph}\nbegin\n    create type {enum_ident} as enum ({});\nexception\n    when duplicate_object then\n        null;\nend\n{ph};\n",
            variants.join(", "),
            ph = DOLLAR_PLACEHOLDER
        );
    }

    let _ = writeln!(
        out,
        "create table if not exists {proto}_events (\n    seq bigserial primary key,\n    kind text not null,\n    payload jsonb not null,\n    recorded_at_ms bigint not null\n);\n"
    );

    emit_fold_function(&mut out, spec, &names);

    let _ = writeln!(
        out,
        "create or replace view {proto}_state as\nselect * from {proto}_fold_state();"
    );

    // Choose a dollar tag absent from the assembled body and substitute the
    // placeholder delimiters.
    let tag = choose_dollar_tag(&out);
    out.replace(DOLLAR_PLACEHOLDER, &tag)
}

fn emit_fold_function(out: &mut String, spec: &ProtocolSpec, names: &SqlNames) {
    let proto = &names.proto;
    let ph = DOLLAR_PLACEHOLDER;
    let _ = writeln!(out, "create or replace function {proto}_fold_state()");
    let _ = writeln!(out, "returns table (");
    for (idx, col) in names.cols.iter().enumerate() {
        let comma = if idx + 1 == names.cols.len() { "" } else { "," };
        let _ = writeln!(out, "    {} {}{comma}", col.ident, col.ty);
    }
    let _ = writeln!(out, ")");
    let _ = writeln!(out, "language plpgsql");
    let _ = writeln!(out, "stable");
    let _ = writeln!(out, "as {ph}");
    let _ = writeln!(out, "declare");
    // Per-field pre-event snapshots (distinct from the OUT column variables).
    for col in &names.cols {
        let prev = names.prev_var(&col.raw);
        let _ = writeln!(out, "    {prev} {};", col.ty);
    }
    // The replay loop binds its row to this collision-free record variable;
    // PL/pgSQL does not implicitly declare the `FOR <var> IN query` target.
    let _ = writeln!(out, "    {} record;", names.loop_var);
    let _ = writeln!(out, "begin");

    // Initialize every OUT column from the declared state default.
    for sf in &spec.state.fields {
        let col = names.col_ident(&sf.name);
        let ty = pg_type(proto, &sf.ty);
        let default = render_sql_expr(&sf.default, None, StateRef::Current, names);
        let _ = writeln!(out, "    {col} := ({default})::{ty};");
    }

    let _ = writeln!(
        out,
        "    for {} in select e.kind as kind, e.payload as payload from {proto}_events as e order by e.seq asc loop",
        names.loop_var
    );

    for (idx, fold) in spec.folds.iter().enumerate() {
        let keyword = if idx == 0 { "if" } else { "elsif" };
        let event_lit = sql_lit(&fold.event);
        let _ = writeln!(
            out,
            "        {keyword} {loop}.kind = {event_lit} then",
            loop = names.loop_var
        );

        // Snapshot the whole pre-event state so assignment RHS expressions
        // observe the same values as the Rust `prev` clone and the TS object
        // literal spread.
        for col in &names.cols {
            let prev = names.prev_var(&col.raw);
            let _ = writeln!(out, "            {prev} := {};", col.ident);
        }

        let ev_decl = fold_event(spec, &fold.event);
        let body_indent = if let Some(guard) = &fold.guard {
            let cond = render_sql_expr(guard, ev_decl, StateRef::Current, names);
            let _ = writeln!(out, "            if {cond} then");
            "                "
        } else {
            "            "
        };

        for assign in &fold.assignments {
            let target = names.col_ident(&assign.field);
            let rhs = render_sql_expr(&assign.value, ev_decl, StateRef::Snapshot, names);
            let _ = writeln!(out, "{body_indent}{target} := {rhs};");
        }

        if fold.guard.is_some() {
            let _ = writeln!(out, "            end if;");
        }
    }
    if !spec.folds.is_empty() {
        let _ = writeln!(out, "        end if;");
    }

    let _ = writeln!(out, "    end loop;");
    let _ = writeln!(out, "    return next;");
    let _ = writeln!(out, "end;");
    let _ = writeln!(out, "{ph};");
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

/// Extract an event payload field with the declared type.
///
/// Scalar/enum fields use `->>` (text) followed by a cast; a missing or JSON
/// null field yields SQL `NULL`, which the cast preserves. List fields stay
/// JSONB and use `->` wrapped in `nullif(..., E'null'::jsonb)` so an explicit
/// JSON `null` (or a missing key) becomes SQL `NULL` and compares equal to a
/// nullable state list under `IS NOT DISTINCT FROM`.
fn render_event_member(member: &str, ev: Option<&EventDecl>, names: &SqlNames) -> String {
    let loop_var = &names.loop_var;
    let key = sql_lit(member);
    let Some(ev_decl) = ev else {
        return format!("({loop_var}.payload ->> {key})");
    };
    let Some(field) = ev_decl.fields.iter().find(|f| f.name == member) else {
        return format!("({loop_var}.payload ->> {key})");
    };
    if matches!(field.ty, TypeExpr::List(_)) {
        format!("nullif(({loop_var}.payload -> {key}), {JSON_NULL_LIT}::jsonb)")
    } else {
        let ty = pg_type(&names.proto, &field.ty);
        format!("({loop_var}.payload ->> {key})::{ty}")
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
