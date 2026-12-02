//! PostgreSQL DDL and projection SQL code generator for `FoldSpec`.
//!
//! The generated SQL mirrors the Rust (`codegen_rust`) and TypeScript
//! (`codegen_ts`) reducers event-by-event: events replay in `seq` order,
//! guards are NULL-safe (`IS NOT DISTINCT FROM`, matching Rust `Option`
//! equality and TS `===`/`dslDeepEq`), and every assignment's RHS reads the
//! pre-event state through per-branch snapshot variables so multiple
//! assignments in one fold block take effect simultaneously.
//!
//! Naming and wire-contract guarantees (R3/R4 findings):
//! * State column identifiers use the RAW DSL spelling (`"taskIdMirror"` for
//!   camelCase, bare `phase`/`task_id` for snake_case, `"order"` for the
//!   reserved word), so the SQL projection keys match the wire/JSON/Rust
//!   `serde(rename=...)` keys exactly. The checker rejects raw identifiers
//!   longer than the 63-byte PostgreSQL limit before codegen.
//! * Internal replay/snapshot variables come from an unbounded indexed
//!   allocator: the loop record is `_e0` (then `_e1`, …) and per-state-field
//!   snapshots are `_p0`, `_p1`, … in declaration order. Candidates are
//!   reserved against every raw column name (and each other), so internal
//!   names can never shadow an OUT parameter; no underscore-appending
//!   disambiguation is used.
//! * Each dollar-quoted body is assembled fully FIRST and wrapped with the
//!   first `$dsl_i$` tag absent from THAT body; tag selection is an unbounded
//!   scan over the finite set of tags occurring in the body, so a body
//!   containing `$dsl_0$`…`$dsl_10$` still gets a collision-free tag. There
//!   is no global placeholder substitution, so user literals containing
//!   `@@SPAWN_DSL_DOLLAR_TAG@@` or `$dsl_n$` are preserved verbatim.
//! * Every declared event — including events with no fold rule and fields
//!   the fold never reads — is validated unconditionally at the top of its
//!   replay branch by recursive `{proto}_dsl_chk_tN(jsonb, text)` functions
//!   driven by the shared [`crate::fold::shape::ShapeTable`]. Validators
//!   enforce strict `jsonb_typeof`, recursive `List`/`Option`/enum shapes,
//!   and the safe-integer domain ±9007199254740991 (integral + range checked
//!   via `numeric` BEFORE any `::bigint` cast); every failure raises
//!   SQLSTATE `22023`. Before kind dispatch, every replay row is also gated
//!   by `jsonb_typeof(payload) is distinct from 'object'` → `22023`, so
//!   zero-field/optional-only events cannot accept array/null/scalar
//!   payloads. Integer/timestamp fold projections use a NULL-preserving
//!   numeric-first CASE (`(payload -> key)::numeric::bigint`) so integral
//!   float spellings (`1.0`, `1e2`) decode exactly instead of raising
//!   `22P02` on the text `->> ... ::bigint` path. Required explicit
//!   `Option<T>` fields additionally get a
//!   `payload ? '<raw>'` presence guard (missing key → `RAISE EXCEPTION`),
//!   matching the Rust presence-preserving `deserialize_with` and the TS
//!   `hasOwnProperty` check. The replay chain is fail-closed: an event kind
//!   not declared in the protocol raises `unknown event kind` (22023),
//!   aligned with the Rust serde tagged-enum rejection and the TS
//!   `is<Proto>Event` default-false branch.
//! * String literals are PostgreSQL E-strings with explicit escaping of
//!   `\`, `'`, and control characters.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::fold::ast::{BinOp, EnumDecl, EventDecl, Expr, ProtocolSpec, TypeExpr};
use crate::fold::shape::{ShapeTable, effective_field_shape};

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
///
/// The scan is unbounded: a body can contain finitely many tags (each is at
/// least 8 bytes), so some `i` always exists; the previous fixed cap of
/// 10 000 candidates plus a `$dsl_safe$` fallback could in principle collide
/// with a user literal containing that fallback tag.
fn choose_dollar_tag(body: &str) -> String {
    // A plain counting loop with an explicit return: the scan is unbounded
    // in principle but the return is guaranteed because a finite body cannot
    // contain every `$dsl_i$` tag (each tag is at least 8 bytes).
    let mut index = 0usize;
    loop {
        let tag = format!("$dsl_{index}$");
        if !body.contains(tag.as_str()) {
            return tag;
        }
        index += 1;
    }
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
    /// Replay loop record variable (indexed allocator: `_e0`, `_e1`, …).
    loop_var: String,
    /// Per-state-field pre-event snapshot variables (`_p0`, `_p1`, … in
    /// declaration order, skipping any index whose name is already taken),
    /// keyed by raw DSL field name.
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
        // them so internal `_eN`/`_pN` names never shadow an OUT parameter.
        let taken: BTreeSet<String> = cols.iter().map(|c| c.raw.clone()).collect();
        let mut alloc = IndexAllocator::new(taken);
        let loop_var = alloc.alloc("_e");

        let mut prev_vars: BTreeMap<String, String> = BTreeMap::new();
        for col in &cols {
            // Indexed names `_p0..` are far below the 63-byte PostgreSQL
            // identifier limit for any real spec; the allocator skips an
            // index when a raw column already owns that spelling.
            let var = alloc.alloc("_p");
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

/// Unbounded collision-free indexed name allocator.
///
/// `alloc(prefix)` returns `format!("{prefix}0")`, then `{prefix}1`, …,
/// skipping every candidate already in the shared `taken` set (pre-seeded
/// with raw OUT column names and extended with every allocated name). The
/// candidate space is infinite and each call reserves its result, so two
/// allocations with the same prefix never collide and a raw field named
/// `_p3` simply shifts that snapshot to `_p4`.
struct IndexAllocator {
    taken: BTreeSet<String>,
}

impl IndexAllocator {
    fn new(taken: BTreeSet<String>) -> Self {
        Self { taken }
    }

    fn alloc(&mut self, prefix: &str) -> String {
        let mut index = 0usize;
        loop {
            let candidate = format!("{prefix}{index}");
            if self.taken.insert(candidate.clone()) {
                return candidate;
            }
            index += 1;
        }
    }
}

/// Render PostgreSQL enum DDL, event log table, recursive shape validators,
/// fold function, and state view.
pub fn emit_sql(spec: &ProtocolSpec) -> String {
    let proto = to_snake(&spec.name);
    let names = SqlNames::new(spec);
    let table = ShapeTable::from_spec(spec);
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

    out.push_str(&emit_chk_functions(&proto, &table));

    out.push_str(&emit_fold_function(spec, &names, &table));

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

/// Emit one recursive validator `{proto}_dsl_chk_t<id>(v jsonb, field_name text)`
/// per interned shape. Functions are emitted in post-order (children first),
/// so every `perform {child}` target already exists. Each validator raises
/// `22023` (data exception) on the first violated shape; the `field_name`
/// argument carries the raw wire key and `[]` suffixes through list nesting.
fn emit_chk_functions(proto: &str, table: &ShapeTable) -> String {
    let mut out = String::new();
    for (id, ty) in table.shapes().iter().enumerate() {
        out.push_str(&emit_chk_function(proto, id, ty, table));
    }
    out
}

/// Name of the validator for shape id `id`.
fn chk_fn_name(proto: &str, id: usize) -> String {
    format!("{proto}_dsl_chk_t{id}")
}

/// Emit the PL/pgSQL body for one shape.
#[allow(clippy::too_many_lines)] // one match arm per TypeExpr variant
fn emit_chk_function(proto: &str, id: usize, ty: &TypeExpr, table: &ShapeTable) -> String {
    let name = chk_fn_name(proto, id);
    let header = format!(
        "create or replace function {name}(v jsonb, field_name text)\n\
         returns void\nlanguage plpgsql\nimmutable\nas "
    );
    let body = match ty {
        TypeExpr::String | TypeExpr::CommitId => r"begin
    if v is null or jsonb_typeof(v) <> 'string' then
        raise exception 'DSL shape check failed for field %: expected a JSON string', field_name using errcode = '22023';
    end if;
end;
"
        .to_string(),
        TypeExpr::Int | TypeExpr::TimestampMs => r"declare
    n numeric;
begin
    if v is null or jsonb_typeof(v) <> 'number' then
        raise exception 'DSL shape check failed for field %: expected a JSON integer', field_name using errcode = '22023';
    end if;
    -- Cast through numeric (not bigint) first: the safe-domain range check
    -- below must reject 2^53+1 cleanly instead of overflowing the cast.
    n := (v #>> '{}')::numeric;
    if n <> trunc(n) or n < -9007199254740991 or n > 9007199254740991 then
        raise exception 'DSL shape check failed for field %: value % is not an integer within the safe range [-9007199254740991, 9007199254740991]', field_name, n using errcode = '22023';
    end if;
end;
"
        .to_string(),
        TypeExpr::Bool => r"begin
    if v is null or jsonb_typeof(v) <> 'boolean' then
        raise exception 'DSL shape check failed for field %: expected a JSON boolean', field_name using errcode = '22023';
    end if;
end;
"
        .to_string(),
        TypeExpr::Named(enum_name) => {
            let labels = table.enum_wire_variants(enum_name);
            let in_list = labels.iter().map(|l| sql_lit(l)).collect::<Vec<_>>().join(", ");
            let label_list = labels.join(", ");
            format!(
                "begin\n    if v is null or jsonb_typeof(v) <> 'string' or (v #>> '{{}}') not in ({in_list}) then\n        raise exception 'DSL shape check failed for field %: expected one of ({label_list})', field_name using errcode = '22023';\n    end if;\nend;\n"
            )
        }
        TypeExpr::Option(inner) => {
            let child_id = table.id_of(inner);
            let child = chk_fn_name(proto, child_id);
            format!(
                "begin\n    -- SQL NULL is a missing key (presence guards handle required\n    -- keys separately); jsonb `null` is the explicit Option None.\n    if v is null or jsonb_typeof(v) = 'null' then\n        return;\n    end if;\n    perform {child}(v, field_name);\nend;\n"
            )
        }
        TypeExpr::List(inner) => {
            let child_id = table.id_of(inner);
            let child = chk_fn_name(proto, child_id);
            format!(
                "declare\n    elem jsonb;\nbegin\n    if v is null or jsonb_typeof(v) <> 'array' then\n        raise exception 'DSL shape check failed for field %: expected a JSON array', field_name using errcode = '22023';\n    end if;\n    for elem in select jsonb_array_elements(v) loop\n        perform {child}(elem, field_name || '[]');\n    end loop;\nend;\n"
            )
        }
    };
    wrap_dollar(&header, &body)
}

/// Emit the `{proto}_fold_state()` table function. The complete PL/pgSQL
/// body is assembled first and wrapped with a tag absent from that body.
///
/// The replay chain has one branch per DECLARED event (not only per fold):
/// each branch runs the required-Option presence guards and the recursive
/// shape validators for every field FIRST, then — only for events that have
/// a fold rule — snapshots the pre-event state and renders the guard and
/// assignments. A kind matching no declared event raises `22023`.
fn emit_fold_function(spec: &ProtocolSpec, names: &SqlNames, table: &ShapeTable) -> String {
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

    // R5 F3: the payload must be a JSON object for EVERY replay row, before
    // kind dispatch. Events with no fields (`clearLabel`) or only optional
    // fields (`noteSeen`) have no per-field shape check that could reject a
    // non-object payload, so a row whose payload is `[]`, jsonb `null`, a
    // number or a string would otherwise route into its branch and fold as if
    // valid. `IS DISTINCT FROM 'object'` also covers a SQL NULL payload
    // (defensive; the column is NOT NULL).
    let _ = writeln!(
        body,
        "        if jsonb_typeof({loop}.payload) is distinct from 'object' then",
        loop = names.loop_var
    );
    let _ = writeln!(
        body,
        "            raise exception 'DSL event payload for kind % must be a JSON object', {loop}.kind using errcode = '22023';",
        loop = names.loop_var
    );
    let _ = writeln!(body, "        end if;");

    for (idx, ev) in spec.events.iter().enumerate() {
        emit_fold_event_branch(&mut body, spec, names, table, idx, ev);
    }

    if spec.events.is_empty() {
        // No declared kinds: the replay loop has nothing to route. The
        // events table is still created by `emit_sql`; any rows would be
        // unrouted, but a FoldSpec with events is required by the parser's
        // protocol shape in practice.
    } else {
        let _ = writeln!(body, "        else");
        let _ = writeln!(
            body,
            "            raise exception 'DSL event kind % is not declared in protocol {proto}' , {loop}.kind using errcode = '22023';",
            loop = names.loop_var
        );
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

/// Emit the routing branch for one declared event inside the replay loop:
/// the `if`/`elsif` kind test, the required-Option presence guards, the
/// unconditional recursive shape validators, and — only when the event has
/// a fold rule — the whole-state snapshot plus the guarded assignments.
///
/// Extracted from [`emit_fold_function`] to keep each codegen function under
/// the workspace `too_many_lines` threshold; the emitted SQL is unchanged.
fn emit_fold_event_branch(
    body: &mut String,
    spec: &ProtocolSpec,
    names: &SqlNames,
    table: &ShapeTable,
    idx: usize,
    ev: &EventDecl,
) {
    let keyword = if idx == 0 { "if" } else { "elsif" };
    let event_lit = sql_lit(&ev.name);
    let _ = writeln!(
        body,
        "        {keyword} {loop}.kind = {event_lit} then",
        loop = names.loop_var
    );

    emit_event_presence_guards(body, ev, &names.loop_var);
    emit_event_shape_checks(body, ev, names, table);

    // Fold behavior exists only for events with a declared rule.
    let Some(fold) = spec.folds.iter().find(|fl| fl.event == ev.name) else {
        return;
    };

    // Snapshot the whole pre-event state so assignment RHS expressions
    // observe the same values as the Rust `_dsl_prev` clone and the TS
    // object literal spread.
    for col in &names.cols {
        let prev = names.prev_var(&col.raw);
        let _ = writeln!(body, "            {prev} := {};", col.ident);
    }

    let body_indent = if let Some(guard) = &fold.guard {
        let cond = render_sql_expr(guard, Some(ev), StateRef::Current, names);
        let _ = writeln!(body, "            if {cond} then");
        "                "
    } else {
        "            "
    };

    for assign in &fold.assignments {
        let target = names.col_ident(&assign.field);
        let rhs = render_sql_expr(&assign.value, Some(ev), StateRef::Snapshot, names);
        let _ = writeln!(body, "{body_indent}{target} := {rhs};");
    }

    if fold.guard.is_some() {
        let _ = writeln!(body, "            end if;");
    }
}

/// Emit the key-presence guards for required explicit `Option<T>` fields.
///
/// A required explicit `Option<T>` event field must have its JSON key
/// present. An explicit JSON `null` is allowed and extracts to SQL NULL
/// (the `None` representation); a missing key is a wire-contract violation
/// and raises cleanly. The shape validator accepts both SQL NULL and jsonb
/// null for the nullable layer, so this guard is the only key-presence gate.
fn emit_event_presence_guards(body: &mut String, ev: &EventDecl, loop_var: &str) {
    for f in &ev.fields {
        if matches!(f.ty, TypeExpr::Option(_)) && !f.optional {
            let key = sql_lit(&f.name);
            let _ = writeln!(body, "            if not ({loop_var}.payload ? {key}) then");
            let _ = writeln!(
                body,
                "                raise exception 'DSL event {event} requires payload key \"{field}\" (an explicit null is allowed)' using errcode = '22023';",
                event = ev.name,
                field = f.name
            );
            let _ = writeln!(body, "            end if;");
        }
    }
}

/// Emit one recursive `{proto}_dsl_chk_tN` perform per event field.
///
/// Validation is unconditional: it runs for EVERY field of EVERY declared
/// event, including fields no fold reads and events without a fold rule.
/// The validator id is the effective shape (`Option(T)` for `T optional`),
/// matching the Rust serde wrappers and the TS recursive validator.
fn emit_event_shape_checks(
    body: &mut String,
    ev: &EventDecl,
    names: &SqlNames,
    table: &ShapeTable,
) {
    let proto = &names.proto;
    for f in &ev.fields {
        let shape = effective_field_shape(f);
        let tid = table.id_of(&shape);
        let key = sql_lit(&f.name);
        let _ = writeln!(
            body,
            "            perform {chk}(({loop}.payload -> {key}), {key});",
            chk = chk_fn_name(proto, tid),
            loop = names.loop_var
        );
    }
}

/// How a `state.<field>` reference is rendered inside a fold branch.
#[derive(Clone, Copy)]
enum StateRef {
    /// The live OUT variable (pre-assignment at guard evaluation time).
    Current,
    /// The per-branch `_dsl_prev_<field>` snapshot (assignment RHS).
    Snapshot,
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

/// Extract an event payload field with the declared type for use inside a
/// fold guard/assignment.
///
/// All wire validation (strict typeof, recursive shapes, safe-integer range)
/// has already run unconditionally in the event branch's `dsl_chk_tN` calls,
/// so extraction here is a plain projection. String/enum/bool scalars use
/// `->>` (text) followed by the column cast; a JSON null yields SQL `NULL`,
/// which the cast preserves. Integer/timestamp scalars use a numeric-first
/// CASE over the jsonb value (`->`, not `->>`): integral JSON spellings such
/// as `1.0` and `1e2` are stored by jsonb as numeric and render through `->>`
/// as the original text (`'1.0'`), and `'1.0'::bigint` raises `22P02`; the
/// `(jsonb)::numeric::bigint` path decodes them to the exact integer. SQL
/// NULL (missing key) and jsonb `null` (explicit `Option` None) both project
/// to SQL `NULL`. List fields stay JSONB and use `->` wrapped in
/// `nullif(..., E'null'::jsonb)` so an explicit JSON `null` (or a missing
/// key on a nullable shape) becomes SQL `NULL` and compares equal to a
/// nullable state list under `IS NOT DISTINCT FROM`.
fn render_event_member(member: &str, ev: Option<&EventDecl>, names: &SqlNames) -> String {
    let loop_var = &names.loop_var;
    let key = sql_lit(member);
    let jv = format!("({loop_var}.payload -> {key})");
    let Some(ev_decl) = ev else {
        return format!("({loop_var}.payload ->> {key})");
    };
    let Some(field) = ev_decl.fields.iter().find(|f| f.name == member) else {
        return format!("({loop_var}.payload ->> {key})");
    };

    let inner = match &field.ty {
        TypeExpr::Option(inner) => inner.as_ref(),
        other => other,
    };
    if matches!(inner, TypeExpr::List(_)) {
        format!("nullif({jv}, {JSON_NULL_LIT}::jsonb)")
    } else if matches!(inner, TypeExpr::Int | TypeExpr::TimestampMs) {
        format!(
            "(case when {jv} is null or jsonb_typeof({jv}) = 'null' then null::bigint else ({jv}::numeric)::bigint end)"
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_dollar_tag_picks_first_absent_candidate() {
        assert_eq!(choose_dollar_tag("plain body"), "$dsl_0$");
        assert_eq!(choose_dollar_tag("contains $dsl_0$ here"), "$dsl_1$");
        assert_eq!(choose_dollar_tag("$dsl_0$ $dsl_1$ $dsl_2$"), "$dsl_3$");
    }

    #[test]
    fn choose_dollar_tag_scans_unbounded_past_ten_taken_tags() {
        // F6 exhaustion regression: a body containing every candidate from
        // `$dsl_0$` through `$dsl_10$` must still receive `$dsl_11$`
        // (the old 10_000 cap + `$dsl_safe$` fallback scheme is gone).
        let mut body = String::new();
        for i in 0..=10u32 {
            let _ = write!(body, "$dsl_{i}$ ");
        }
        let tag = choose_dollar_tag(&body);
        assert_eq!(tag, "$dsl_11$");
        assert!(!body.contains(&tag));

        // The chosen tag is always absent from the body for a long run.
        for taken_up_to in 0..=40u32 {
            let mut b = String::new();
            for i in 0..=taken_up_to {
                let _ = write!(b, "$dsl_{i}$");
            }
            let t = choose_dollar_tag(&b);
            assert_eq!(t, format!("$dsl_{}$", taken_up_to + 1));
        }
    }

    #[test]
    fn index_allocator_starts_at_zero_and_skips_taken() {
        let mut alloc = IndexAllocator::new(BTreeSet::new());
        assert_eq!(alloc.alloc("_e"), "_e0");
        assert_eq!(alloc.alloc("_p"), "_p0");
        assert_eq!(alloc.alloc("_p"), "_p1");
        assert_eq!(alloc.alloc("_p"), "_p2");
        assert_eq!(alloc.alloc("_e"), "_e1");
    }

    #[test]
    fn index_allocator_reserves_raw_names_and_skips_colliding_indices() {
        // A raw state column literally named `_p3` and `_e0` must shift the
        // indexed internal names instead of shadowing the OUT parameters.
        let taken = BTreeSet::from([
            "_p3".to_string(),
            "_e0".to_string(),
            "phase".to_string(),
            "taskIdMirror".to_string(),
        ]);
        let mut alloc = IndexAllocator::new(taken);
        assert_eq!(alloc.alloc("_e"), "_e1"); // `_e0` is a raw column
        let p0 = alloc.alloc("_p");
        let p1 = alloc.alloc("_p");
        let p2 = alloc.alloc("_p");
        let p3 = alloc.alloc("_p");
        assert_eq!(
            (p0.as_str(), p1.as_str(), p2.as_str(), p3.as_str()),
            ("_p0", "_p1", "_p2", "_p4")
        ); // `_p3` taken
        // Every allocated name is now reserved.
        assert!(alloc.taken.contains("_e1"));
        assert!(alloc.taken.contains("_p4"));
    }

    #[test]
    fn sql_ident_quotes_reserved_and_camelcase() {
        assert_eq!(sql_ident("phase"), "phase");
        assert_eq!(sql_ident("task_id"), "task_id");
        assert_eq!(sql_ident("order"), "\"order\"");
        assert_eq!(sql_ident("taskIdMirror"), "\"taskIdMirror\"");
        assert_eq!(sql_ident("a\"b"), "\"a\"\"b\"");
    }
}
