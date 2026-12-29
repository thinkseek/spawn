//! Static CI guard for `sql/schema.sql` and `sql/admission.sql`: enforces the
//! 4-tier advisory lock hierarchy (`L1 -> L0 -> L2 -> L3`), zero occurrences of
//! the retired global lock `1399957335`, mandatory unconditional
//! `perform spawn_lock_migrate_shared();` before DML or inner locks in
//! non-trigger functions, forbidden dynamic DML / advisory lock strings in
//! `EXECUTE`, and unconditional transaction-scoped blocking `L3 + commit_xid`
//! protection on every `spawn_events` write across **all** declared functions.
//!
//! Scope boundaries and explicit assumptions:
//! - **Intra-procedural order**: monotonic lock-order verification (`L1 -> L0 -> L2 -> L3`)
//!   inspects sequential lock acquisitions within each individual function or `DO`
//!   block (it does not trace cross-function call graphs). Trigger functions
//!   (`RETURNS TRIGGER`) are exempt from self-acquiring `L0` (`spawn_lock_migrate_shared()`)
//!   because they fire inside an outer DML statement that already holds `L0`,
//!   **but trigger functions are still audited for monotonic lock ordering, zero
//!   retired `1399957335`, dynamic `EXECUTE`, and `spawn_events` write rules**.
//! - **Top-level statements & `DO` blocks**: writes to `spawn_events` outside
//!   declared functions (top-level `sql/schema.sql` statements and `DO` blocks)
//!   are exempt from `L3` under the explicit assumption that `schema.sql` bootstrap
//!   and migrations execute under the exclusive bootstrap `L0` lock (`1399957400`)
//!   acquired before the first `CREATE TABLE`, which blocks all concurrent
//!   writers (every writer function acquires shared `L0`). `spawn_events_writers`
//!   covers all declared SQL/PLpgSQL functions; `CREATE PROCEDURE` and unparseable
//!   or non-dollar-quoted routines fail closed with `UnparseableRoutine`.
//! - **Dynamic `EXECUTE`**: all PL/pgSQL `EXECUTE` forms (`EXECUTE`,
//!   `RETURN QUERY EXECUTE`, `FOR ... IN EXECUTE`, `OPEN ... FOR EXECUTE`) are
//!   audited, and non-literal or concatenated command expressions (`EXECUTE var`,
//!   `EXECUTE 'select ' || var`, `EXECUTE var USING ...`) are rejected fail-closed.
//!   Runtime values interpolated via `%s`/`%I`/`%L` into `EXECUTE format('<literal>', ...)`
//!   remain an explicit static boundary unless string literals in those arguments
//!   themselves contain forbidden DML/advisory-lock keywords.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

const SCHEMA_SQL: &str = spawn_postgres::SCHEMA;
const ADMISSION_SQL: &str = spawn_postgres::ADMISSION_SCHEMA;

const RETIRED_GLOBAL_LOCK: &str = "1399957335";
const LOCK_L1_LANDING_HOLD: &str = "1399957337";
const LOCK_L0_MIGRATE: &str = "1399957400";
const LOCK_L2_CONTROL: &str = "1399957402";
const LOCK_L3_SESSION: &str = "1399957401";
const LOCK_COST_FOLD: &str = "1399957341";
const LOCK_D6_REFS: &str = "1399957360";
/// A node's name in its schema (`(1399957403, hashtext(<schema>/<name>))`):
/// its enrollment, its drain, undrain or revoke, and an attended job queued
/// for it, one at a time (AR-5C). Taken after L0 and after the control
/// lock, before L3.
const LOCK_NODE_NAME: &str = "1399957403";
/// Bridge command shard topology (`(1399957405, hashtext(current_schema()))`):
/// insert paths take shared, topology init/retag takes exclusive.
const LOCK_TOPOLOGY_SHARD: &str = "1399957405";
/// A session's admission (`(1399957404, hashtext(<schema>/<session>))`):
/// a delivery to a node from the session, a local delivery's command into
/// it, and any other command into it, one at a time (AR-5C). Taken after
/// L0 and after the control lock, before the node-name lock and L3.
const LOCK_SESSION_ADMISSION: &str = "1399957404";

/// Explicitly audited write functions exempt from calling
/// `spawn_lock_migrate_shared()`. Must remain empty unless an exemption has a
/// verified proof; any name listed here that no longer exists or already calls
/// `spawn_lock_migrate_shared()` fails the audit.
const EXEMPT_DML_FUNCTIONS: &[&str] = &[];

/// Every admission function that writes or reconciles budget state must take
/// shared `L0` (`spawn_lock_migrate_shared()`) unconditionally before any DML
/// or inner lock. `spawn_budget_reconcile` has no direct DML (it delegates to
/// the settle/timeout mutators) so it is listed explicitly.
const ADMISSION_MUTATING_FUNCTIONS: &[&str] = &[
    "spawn_dispatch_policy_set",
    "spawn_dispatch_grant_issue",
    "spawn_dispatch_grant_revoke",
    "spawn_budget_account_upsert",
    "spawn_budget_reserve",
    "spawn_budget_mark_outbound",
    "spawn_budget_settle",
    "spawn_budget_timeout",
    "spawn_budget_late_debit",
    "spawn_budget_cancel_before_outbound",
    "spawn_dispatch_fence_claim",
    "spawn_dispatch_fence_mark_outbound",
    "spawn_dispatch_fence_cancel",
    "spawn_dispatch_audit_record",
    "spawn_budget_reconcile",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AdvisoryLockTier {
    L1LandingHold,
    L0SchemaMigrate,
    L2Control,
    L2CostFold,
    L2D6Ref,
    L2SessionAdmission,
    L2NodeName,
    L2TopologyShard,
    L3Session,
}

impl AdvisoryLockTier {
    const fn rank(self) -> u8 {
        match self {
            Self::L1LandingHold => 1,
            Self::L0SchemaMigrate => 2,
            Self::L2Control
            | Self::L2CostFold
            | Self::L2D6Ref
            | Self::L2SessionAdmission
            | Self::L2NodeName
            | Self::L2TopologyShard => 3,
            Self::L3Session => 4,
        }
    }

    const fn is_inner_under_l0(self) -> bool {
        matches!(
            self,
            Self::L2Control
                | Self::L2CostFold
                | Self::L2D6Ref
                | Self::L2SessionAdmission
                | Self::L2NodeName
                | Self::L2TopologyShard
                | Self::L3Session
        )
    }

    fn from_lock_key(key: &str) -> Option<Self> {
        match key {
            LOCK_L1_LANDING_HOLD => Some(Self::L1LandingHold),
            LOCK_L0_MIGRATE => Some(Self::L0SchemaMigrate),
            LOCK_L2_CONTROL => Some(Self::L2Control),
            LOCK_COST_FOLD => Some(Self::L2CostFold),
            LOCK_D6_REFS => Some(Self::L2D6Ref),
            LOCK_SESSION_ADMISSION => Some(Self::L2SessionAdmission),
            LOCK_NODE_NAME => Some(Self::L2NodeName),
            LOCK_TOPOLOGY_SHARD => Some(Self::L2TopologyShard),
            LOCK_L3_SESSION => Some(Self::L3Session),
            _ => None,
        }
    }

    fn compatible_next(self, next: Self) -> bool {
        // A node checkpoint pins D6 refs while already holding the control
        // session L3 lock (and never takes L3 after D6 refs).
        if self == Self::L3Session && next == Self::L2D6Ref {
            return true;
        }
        if next.rank() < self.rank() {
            return false;
        }
        match self {
            Self::L1LandingHold | Self::L0SchemaMigrate => true,
            Self::L2Control => matches!(
                next,
                Self::L2Control | Self::L2SessionAdmission | Self::L2NodeName | Self::L3Session
            ),
            Self::L2SessionAdmission => matches!(
                next,
                Self::L2SessionAdmission | Self::L2NodeName | Self::L3Session
            ),
            Self::L2CostFold => next == Self::L2CostFold,
            Self::L2D6Ref => next == Self::L2D6Ref,
            Self::L2NodeName => matches!(next, Self::L2NodeName | Self::L3Session),
            Self::L2TopologyShard => matches!(
                next,
                Self::L2TopologyShard
                    | Self::L2Control
                    | Self::L2SessionAdmission
                    | Self::L2NodeName
                    | Self::L3Session
            ),
            Self::L3Session => next == Self::L3Session,
        }
    }
}

impl fmt::Display for AdvisoryLockTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::L1LandingHold => write!(f, "L1({LOCK_L1_LANDING_HOLD})"),
            Self::L0SchemaMigrate => write!(f, "L0({LOCK_L0_MIGRATE})"),
            Self::L2Control => write!(f, "L2({LOCK_L2_CONTROL})"),
            Self::L2CostFold => write!(f, "CostLeaf({LOCK_COST_FOLD})"),
            Self::L2D6Ref => write!(f, "D6RefLeaf({LOCK_D6_REFS})"),
            Self::L2SessionAdmission => write!(f, "SessionAdmission({LOCK_SESSION_ADMISSION})"),
            Self::L2NodeName => write!(f, "NodeName({LOCK_NODE_NAME})"),
            Self::L2TopologyShard => write!(f, "TopologyShard({LOCK_TOPOLOGY_SHARD})"),
            Self::L3Session => write!(f, "L3({LOCK_L3_SESSION})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DmlKind {
    Insert,
    Update,
    Delete,
    Truncate,
    Merge,
}

impl fmt::Display for DmlKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Insert => f.write_str("INSERT"),
            Self::Update => f.write_str("UPDATE"),
            Self::Delete => f.write_str("DELETE"),
            Self::Truncate => f.write_str("TRUNCATE"),
            Self::Merge => f.write_str("MERGE"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Violation {
    RetiredGlobalLock {
        line: usize,
        snippet: String,
    },
    MissingExclusiveBootstrapLock,
    MissingMigrateSharedLock {
        function: String,
        line: usize,
        reason: String,
    },
    ConditionalMigrateSharedLock {
        function: String,
        line: usize,
    },
    MigrateSharedLockAfterDml {
        function: String,
        l0_line: usize,
        dml_line: usize,
        dml: String,
    },
    MigrateSharedLockAfterInnerLock {
        function: String,
        l0_line: usize,
        lock: AdvisoryLockTier,
        lock_line: usize,
    },
    InvalidLockOrder {
        scope: String,
        prev: AdvisoryLockTier,
        prev_line: usize,
        next: AdvisoryLockTier,
        next_line: usize,
    },
    UnknownAdvisoryLock {
        scope: String,
        line: usize,
        call: String,
    },
    UnbalancedControlFlow {
        scope: String,
        line: usize,
        detail: String,
    },
    ForbiddenDynamicSql {
        scope: String,
        line: usize,
        detail: String,
    },
    SpawnEventsInsertWithoutL3Lock {
        function: String,
        insert_line: usize,
    },
    SpawnEventsInsertWithoutCommitXid {
        function: String,
        insert_line: usize,
        detail: String,
    },
    UnparseableRoutine {
        kind: &'static str,
        name: String,
        line: usize,
        reason: String,
    },
    UnusedExemption {
        function: String,
    },
}

impl Violation {
    fn fmt_core_detail(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RetiredGlobalLock { line, snippet } => {
                write!(
                    f,
                    "line {line}: retired lock {RETIRED_GLOBAL_LOCK}: {snippet}"
                )
            }
            Self::MissingExclusiveBootstrapLock => write!(
                f,
                "missing L0 exclusive lock ({LOCK_L0_MIGRATE}) before first CREATE TABLE"
            ),
            Self::MissingMigrateSharedLock {
                function,
                line,
                reason,
            } => write!(
                f,
                "{function} (L{line}): missing spawn_lock_migrate_shared() ({reason})"
            ),
            Self::ConditionalMigrateSharedLock { function, line } => write!(
                f,
                "{function} (L{line}): spawn_lock_migrate_shared() called only inside conditional scope"
            ),
            Self::MigrateSharedLockAfterDml {
                function,
                l0_line,
                dml_line,
                dml,
            } => write!(
                f,
                "{function}: spawn_lock_migrate_shared() (L{l0_line}) appears after {dml} (L{dml_line})"
            ),
            Self::MigrateSharedLockAfterInnerLock {
                function,
                l0_line,
                lock,
                lock_line,
            } => write!(
                f,
                "{function}: spawn_lock_migrate_shared() (L{l0_line}) appears after {lock} (L{lock_line})"
            ),
            Self::InvalidLockOrder {
                scope,
                prev,
                prev_line,
                next,
                next_line,
            } => write!(
                f,
                "{scope}: invalid lock order {prev} (L{prev_line}) -> {next} (L{next_line})"
            ),
            _ => unreachable!("handled in Display::fmt"),
        }
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAdvisoryLock { scope, line, call } => {
                write!(
                    f,
                    "{scope} (L{line}): unrecognized advisory lock call `{call}`"
                )
            }
            Self::UnbalancedControlFlow {
                scope,
                line,
                detail,
            } => write!(f, "{scope} (L{line}): unbalanced control flow ({detail})"),
            Self::ForbiddenDynamicSql {
                scope,
                line,
                detail,
            } => write!(f, "{scope} (L{line}): forbidden dynamic EXECUTE ({detail})"),
            Self::SpawnEventsInsertWithoutL3Lock {
                function,
                insert_line,
            } => write!(
                f,
                "{function} (L{insert_line}): write to spawn_events lacks unconditional blocking L3 ({LOCK_L3_SESSION})"
            ),
            Self::SpawnEventsInsertWithoutCommitXid {
                function,
                insert_line,
                detail,
            } => write!(
                f,
                "{function} (L{insert_line}): INSERT INTO spawn_events bad commit_xid: {detail}"
            ),
            Self::UnparseableRoutine {
                kind,
                name,
                line,
                reason,
            } => write!(
                f,
                "{kind} `{name}` (L{line}): unparseable routine rejected fail-closed ({reason})"
            ),
            Self::UnusedExemption { function } => {
                write!(
                    f,
                    "exempt function `{function}` is missing or no longer exempt"
                )
            }
            _ => self.fmt_core_detail(f),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct AuditSummary {
    total_functions: usize,
    trigger_functions: usize,
    dml_functions: usize,
    do_blocks: usize,
    spawn_events_writers: Vec<String>,
    retired_lock_hits: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Word(String),
    Number(String),
    SingleQuoted(String),
    DollarQuoted {
        body: String,
        body_start_line: usize,
    },
    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    Other(char),
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    line: usize,
    offset: usize,
}

impl Token {
    fn is_word(&self, expected: &str) -> bool {
        matches!(&self.kind, TokenKind::Word(word) if word == expected)
    }

    fn as_word(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::Word(word) => Some(word.as_str()),
            _ => None,
        }
    }
}

fn lex_sql(input: &str, start_line: usize) -> Vec<Token> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = start_line;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
        } else if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            (i, line) = skip_block_comment(bytes, i + 2, line);
        } else if (matches!(b, b'e' | b'E') && bytes.get(i + 1) == Some(&b'\'')) || b == b'\'' {
            let offset = i;
            let start = line;
            let escape_backslash = b != b'\'';
            let quote_start = if escape_backslash { i + 2 } else { i + 1 };
            let text;
            (text, i, line) = skip_single_quoted(bytes, quote_start, line, escape_backslash);
            tokens.push(Token {
                kind: TokenKind::SingleQuoted(text),
                line: start,
                offset,
            });
        } else if b == b'"' {
            let offset = i;
            let start = line;
            let ident;
            (ident, i, line) = read_quoted_ident(input, i + 1, line);
            tokens.push(Token {
                kind: TokenKind::Word(ident),
                line: start,
                offset,
            });
        } else if b == b'$'
            && let Some((tag, content_start)) = parse_dollar_tag(input, i)
            && let Some(end_rel) = input[content_start..].find(tag)
        {
            let body = input[content_start..content_start + end_rel].to_string();
            let body_lines = body.bytes().filter(|&ch| ch == b'\n').count();
            tokens.push(Token {
                kind: TokenKind::DollarQuoted {
                    body,
                    body_start_line: line,
                },
                line,
                offset: i,
            });
            line += body_lines;
            i = content_start + end_rel + tag.len();
        } else if b.is_ascii_alphabetic() || b == b'_' {
            let offset = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Word(input[offset..i].to_ascii_lowercase()),
                line,
                offset,
            });
        } else if b.is_ascii_digit() {
            let offset = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
            let num: String = input[offset..i].chars().filter(|&ch| ch != '_').collect();
            tokens.push(Token {
                kind: TokenKind::Number(num),
                line,
                offset,
            });
        } else {
            tokens.push(Token {
                kind: match b {
                    b'(' => TokenKind::LParen,
                    b')' => TokenKind::RParen,
                    b',' => TokenKind::Comma,
                    b';' => TokenKind::Semicolon,
                    b'.' => TokenKind::Dot,
                    _ => TokenKind::Other(b as char),
                },
                line,
                offset: i,
            });
            i += 1;
        }
    }

    tokens
}

fn skip_block_comment(bytes: &[u8], mut i: usize, mut line: usize) -> (usize, usize) {
    let mut depth = 1_usize;
    while i < bytes.len() && depth > 0 {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
        } else {
            if bytes[i] == b'\n' {
                line += 1;
            }
            i += 1;
        }
    }
    (i, line)
}

fn skip_single_quoted(
    bytes: &[u8],
    mut i: usize,
    mut line: usize,
    escape_backslash: bool,
) -> (String, usize, usize) {
    let mut text = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            text.push(b);
            line += 1;
            i += 1;
        } else if escape_backslash && b == b'\\' {
            if let Some(&next) = bytes.get(i + 1) {
                if next == b'\n' {
                    line += 1;
                }
                text.push(next);
            }
            i = (i + 2).min(bytes.len());
        } else if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                text.push(b'\'');
                i += 2;
            } else {
                i += 1;
                break;
            }
        } else {
            text.push(b);
            i += 1;
        }
    }
    (String::from_utf8_lossy(&text).into_owned(), i, line)
}

fn read_quoted_ident(input: &str, mut i: usize, mut line: usize) -> (String, usize, usize) {
    let bytes = input.as_bytes();
    let mut ident = String::new();
    while i < bytes.len() {
        let ch = input[i..].chars().next().map_or('\0', |c| c);
        i += ch.len_utf8();
        if ch == '\n' {
            line += 1;
        }
        if ch == '"' {
            if bytes.get(i) == Some(&b'"') {
                ident.push('"');
                i += 1;
            } else {
                break;
            }
        } else {
            ident.push(ch.to_ascii_lowercase());
        }
    }
    (ident, i, line)
}

fn parse_dollar_tag(input: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let next = *bytes.get(start + 1)?;
    if next == b'$' {
        return Some((&input[start..start + 2], start + 2));
    }
    // Positional parameters like $1 are not dollar-quoted strings.
    if !(next.is_ascii_alphabetic() || next == b'_') {
        return None;
    }
    let mut end = start + 2;
    while end < bytes.len() {
        let b = bytes[end];
        if b == b'$' {
            return Some((&input[start..=end], end + 1));
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        end += 1;
    }
    None
}

#[derive(Debug)]
struct ParsedFunction {
    name: String,
    line: usize,
    is_trigger: bool,
    body_tokens: Vec<Token>,
}

#[derive(Debug)]
struct ParsedDoBlock {
    line: usize,
    offset: usize,
    body_tokens: Vec<Token>,
}

#[derive(Debug, Clone)]
struct ParsedTrigger {
    table: String,
    events: Vec<DmlKind>,
    function: String,
}

#[derive(Debug, Default)]
struct ExtractedSchema {
    functions: Vec<ParsedFunction>,
    do_blocks: Vec<ParsedDoBlock>,
    triggers: Vec<ParsedTrigger>,
    first_create_table_offset: Option<usize>,
    spawn_events_has_xid_default: bool,
    saw_alter_default: bool,
}

fn split_statements(tokens: &[Token]) -> Vec<&[Token]> {
    tokens
        .split(|tok| matches!(tok.kind, TokenKind::Semicolon))
        .filter(|stmt| !stmt.is_empty())
        .collect()
}

fn extract_schema(sql: &str, violations: &mut Vec<Violation>) -> ExtractedSchema {
    let tokens = lex_sql(sql, 1);
    let mut extracted = ExtractedSchema::default();
    process_statement_stream(&tokens, true, &mut extracted, violations);
    extracted
}

fn process_statement_stream(
    tokens: &[Token],
    top_level: bool,
    extracted: &mut ExtractedSchema,
    violations: &mut Vec<Violation>,
) {
    for stmt in split_statements(tokens) {
        match parse_routine(stmt) {
            RoutineParse::Parsed(func) => {
                extracted.functions.push(func);
                continue;
            }
            RoutineParse::Unparseable {
                kind,
                name,
                line,
                reason,
            } => {
                violations.push(Violation::UnparseableRoutine {
                    kind,
                    name,
                    line,
                    reason,
                });
                continue;
            }
            RoutineParse::NotARoutine => {}
        }
        if top_level {
            match parse_do_block(stmt) {
                DoBlockParse::Parsed(do_block) => {
                    inspect_table_defaults_in_tokens(&do_block.body_tokens, extracted);
                    collect_triggers_in_tokens(&do_block.body_tokens, extracted);
                    collect_nested_dollar_functions(&do_block.body_tokens, extracted, violations);
                    extracted.do_blocks.push(do_block);
                    continue;
                }
                DoBlockParse::Unparseable { line, reason } => {
                    violations.push(Violation::UnparseableRoutine {
                        kind: "do",
                        name: format!("DO@L{line}"),
                        line,
                        reason,
                    });
                    continue;
                }
                DoBlockParse::NotADo => {}
            }
        }
        if let Some(trigger) = parse_trigger(stmt) {
            extracted.triggers.push(trigger);
            continue;
        }
        inspect_table_default_stmt(stmt, extracted);
        if top_level
            && extracted.first_create_table_offset.is_none()
            && stmt.len() >= 2
            && stmt[0].is_word("create")
            && (stmt[1].is_word("table")
                || (stmt.get(2).is_some_and(|t| t.is_word("table")) && stmt[1].is_word("unlogged")))
        {
            extracted.first_create_table_offset = Some(stmt[0].offset);
        }
    }
}

fn collect_nested_dollar_functions(
    tokens: &[Token],
    extracted: &mut ExtractedSchema,
    violations: &mut Vec<Violation>,
) {
    for tok in tokens {
        if let TokenKind::DollarQuoted {
            body,
            body_start_line,
        } = &tok.kind
        {
            let nested = lex_sql(body, *body_start_line);
            process_statement_stream(&nested, false, extracted, violations);
        }
    }
}

fn inspect_table_defaults_in_tokens(tokens: &[Token], extracted: &mut ExtractedSchema) {
    for stmt in split_statements(tokens) {
        inspect_table_default_stmt(stmt, extracted);
    }
}

fn collect_triggers_in_tokens(tokens: &[Token], extracted: &mut ExtractedSchema) {
    for stmt in split_statements(tokens) {
        if let Some(pos) = stmt.windows(2).position(|w| {
            w[0].is_word("create")
                && (w[1].is_word("trigger") || w[1].is_word("or") || w[1].is_word("constraint"))
        }) && let Some(trigger) = parse_trigger(&stmt[pos..])
        {
            extracted.triggers.push(trigger);
        }
    }
}

fn parse_trigger(stmt: &[Token]) -> Option<ParsedTrigger> {
    let mut idx = 0;
    if !stmt.get(idx)?.is_word("create") {
        return None;
    }
    idx += 1;
    if stmt.get(idx).is_some_and(|t| t.is_word("or"))
        && stmt.get(idx + 1).is_some_and(|t| t.is_word("replace"))
    {
        idx += 2;
    }
    if stmt.get(idx).is_some_and(|t| t.is_word("constraint")) {
        idx += 1;
    }
    if !stmt.get(idx)?.is_word("trigger") {
        return None;
    }
    let on_pos = stmt[idx..].iter().position(|t| t.is_word("on"))? + idx;
    let mut events = Vec::new();
    for tok in &stmt[idx + 2..on_pos] {
        let kind = if tok.is_word("insert") {
            Some(DmlKind::Insert)
        } else if tok.is_word("update") {
            Some(DmlKind::Update)
        } else if tok.is_word("delete") {
            Some(DmlKind::Delete)
        } else if tok.is_word("truncate") {
            Some(DmlKind::Truncate)
        } else {
            None
        };
        if let Some(k) = kind
            && !events.contains(&k)
        {
            events.push(k);
        }
    }
    if events.is_empty() {
        return None;
    }
    let table_idx = skip_schema_prefix(stmt, on_pos + 1);
    let table = stmt.get(table_idx)?.as_word()?.to_string();
    let exec_pos = stmt[table_idx..]
        .iter()
        .position(|t| t.is_word("execute"))?
        + table_idx;
    if !stmt
        .get(exec_pos + 1)
        .is_some_and(|t| t.is_word("function") || t.is_word("procedure"))
    {
        return None;
    }
    let fn_idx = skip_schema_prefix(stmt, exec_pos + 2);
    let function = stmt.get(fn_idx)?.as_word()?.to_string();
    Some(ParsedTrigger {
        table,
        events,
        function,
    })
}

fn skip_schema_prefix(stmt: &[Token], mut idx: usize) -> usize {
    if stmt
        .get(idx + 1)
        .is_some_and(|t| matches!(t.kind, TokenKind::Dot))
    {
        idx += 2;
    }
    idx
}

fn inspect_table_default_stmt(stmt: &[Token], extracted: &mut ExtractedSchema) {
    if stmt.len() < 4 || !stmt[0].is_word("create") && !stmt[0].is_word("alter") {
        return;
    }
    if stmt[0].is_word("create") && stmt[1].is_word("table") {
        let mut idx = 2;
        if stmt
            .get(idx..idx + 3)
            .is_some_and(|s| s[0].is_word("if") && s[1].is_word("not") && s[2].is_word("exists"))
        {
            idx += 3;
        }
        idx = skip_schema_prefix(stmt, idx);
        if stmt.get(idx).is_some_and(|t| t.is_word("spawn_events"))
            && let Some(lparen) = stmt[idx..]
                .iter()
                .position(|t| matches!(t.kind, TokenKind::LParen))
        {
            let body = &stmt[idx + lparen..];
            if has_commit_xid_current_xact_default(body) {
                extracted.spawn_events_has_xid_default = true;
            }
        }
        return;
    }
    if stmt[0].is_word("alter") && stmt[1].is_word("table") {
        let mut idx = 2;
        if stmt
            .get(idx..idx + 2)
            .is_some_and(|s| s[0].is_word("if") && s[1].is_word("exists"))
        {
            idx += 2;
        }
        idx = skip_schema_prefix(stmt, idx);
        if !stmt.get(idx).is_some_and(|t| t.is_word("spawn_events")) {
            return;
        }
        let rest = &stmt[idx + 1..];
        for i in 0..rest.len() {
            if !rest[i].is_word("commit_xid") {
                continue;
            }
            if let Some(pos) = find_set_default_window(rest, i) {
                extracted.saw_alter_default = true;
                extracted.spawn_events_has_xid_default = is_pg_current_xact_id_call(&rest[pos..]);
            }
        }
    }
}

fn find_set_default_window(tokens: &[Token], start: usize) -> Option<usize> {
    // Handles both `ALTER [COLUMN] commit_xid SET DEFAULT ...` and
    // `ADD COLUMN [IF NOT EXISTS] commit_xid ... DEFAULT ...`.
    let is_alter =
        start > 0 && (tokens[start - 1].is_word("alter") || tokens[start - 1].is_word("column"));
    if !is_alter {
        return None;
    }
    if tokens.get(start + 1).is_some_and(|t| t.is_word("set"))
        && tokens.get(start + 2).is_some_and(|t| t.is_word("default"))
    {
        return Some(start + 3);
    }
    None
}

fn has_commit_xid_current_xact_default(body: &[Token]) -> bool {
    let mut depth = 0_usize;
    for i in 0..body.len() {
        match body[i].kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth = depth.saturating_sub(1),
            _ if depth == 1 && body[i].is_word("commit_xid") => {
                let mut j = i + 1;
                let mut inner_depth = depth;
                while j < body.len() {
                    match body[j].kind {
                        TokenKind::LParen => inner_depth += 1,
                        TokenKind::RParen => {
                            if inner_depth == 1 {
                                break;
                            }
                            inner_depth -= 1;
                        }
                        TokenKind::Comma if inner_depth == 1 => break,
                        _ if body[j].is_word("default") => {
                            return is_pg_current_xact_id_call(&body[j + 1..]);
                        }
                        _ => {}
                    }
                    j += 1;
                }
            }
            _ => {}
        }
    }
    false
}

fn is_pg_current_xact_id_call(tokens: &[Token]) -> bool {
    tokens.len() >= 3
        && tokens[0].is_word("pg_current_xact_id")
        && matches!(tokens[1].kind, TokenKind::LParen)
        && matches!(tokens[2].kind, TokenKind::RParen)
}

enum RoutineParse {
    NotARoutine,
    Parsed(ParsedFunction),
    Unparseable {
        kind: &'static str,
        name: String,
        line: usize,
        reason: String,
    },
}

enum DoBlockParse {
    NotADo,
    Parsed(ParsedDoBlock),
    Unparseable { line: usize, reason: String },
}

fn parse_routine(stmt: &[Token]) -> RoutineParse {
    let mut idx = 0;
    if !stmt.get(idx).is_some_and(|t| t.is_word("create")) {
        return RoutineParse::NotARoutine;
    }
    idx += 1;
    if stmt.get(idx).is_some_and(|t| t.is_word("or"))
        && stmt.get(idx + 1).is_some_and(|t| t.is_word("replace"))
    {
        idx += 2;
    }
    let Some(kind_word) = stmt.get(idx).and_then(Token::as_word) else {
        return RoutineParse::NotARoutine;
    };
    let line = stmt[0].line;
    if kind_word == "procedure" {
        let name_idx = skip_schema_prefix(stmt, idx + 1);
        let name = stmt
            .get(name_idx)
            .and_then(Token::as_word)
            .unwrap_or("<anonymous>")
            .to_string();
        return RoutineParse::Unparseable {
            kind: "procedure",
            name,
            line,
            reason: "CREATE PROCEDURE is rejected fail-closed (procedures may COMMIT/ROLLBACK mid-body and release xact locks)".to_string(),
        };
    }
    if kind_word != "function" {
        return RoutineParse::NotARoutine;
    }
    parse_function_body(stmt, idx + 1, line)
}

fn parse_function_body(stmt: &[Token], idx: usize, line: usize) -> RoutineParse {
    let name_idx = skip_schema_prefix(stmt, idx);
    let Some(name) = stmt
        .get(name_idx)
        .and_then(Token::as_word)
        .map(str::to_string)
    else {
        return RoutineParse::Unparseable {
            kind: "function",
            name: "<anonymous>".to_string(),
            line,
            reason: "missing function name".to_string(),
        };
    };
    let Some(lparen_rel) = stmt[name_idx..]
        .iter()
        .position(|t| matches!(t.kind, TokenKind::LParen))
    else {
        return RoutineParse::Unparseable {
            kind: "function",
            name,
            line,
            reason: "missing function parameter list".to_string(),
        };
    };
    let lparen = name_idx + lparen_rel;
    let Some(rparen) = find_matching_paren(stmt, lparen) else {
        return RoutineParse::Unparseable {
            kind: "function",
            name,
            line,
            reason: "unbalanced parameter list parentheses".to_string(),
        };
    };
    let Some(as_rel) = stmt[rparen + 1..].windows(2).position(|pair| {
        pair[0].is_word("as") && matches!(pair[1].kind, TokenKind::DollarQuoted { .. })
    }) else {
        return RoutineParse::Unparseable {
            kind: "function",
            name,
            line,
            reason: "function body must use dollar-quoted AS $tag$...$tag$ (single-quoted or SQL-standard bodies fail closed)".to_string(),
        };
    };
    let as_pos = rparen + 1 + as_rel;
    let header_tail = &stmt[rparen + 1..as_pos];
    let is_trigger = header_tail
        .windows(2)
        .any(|pair| pair[0].is_word("returns") && pair[1].is_word("trigger"));

    let TokenKind::DollarQuoted {
        body,
        body_start_line,
    } = &stmt[as_pos + 1].kind
    else {
        unreachable!();
    };

    RoutineParse::Parsed(ParsedFunction {
        name,
        line,
        is_trigger,
        body_tokens: lex_sql(body, *body_start_line),
    })
}

fn parse_do_block(stmt: &[Token]) -> DoBlockParse {
    let Some(first) = stmt.first() else {
        return DoBlockParse::NotADo;
    };
    if !first.is_word("do") {
        return DoBlockParse::NotADo;
    }
    let mut idx = 1;
    if stmt.get(idx).is_some_and(|t| t.is_word("language")) {
        idx += 2;
    }
    let Some(tok) = stmt.get(idx) else {
        return DoBlockParse::Unparseable {
            line: first.line,
            reason: "DO block is missing body".to_string(),
        };
    };
    let TokenKind::DollarQuoted {
        body,
        body_start_line,
    } = &tok.kind
    else {
        return DoBlockParse::Unparseable {
            line: first.line,
            reason: "DO block body must be dollar-quoted".to_string(),
        };
    };
    DoBlockParse::Parsed(ParsedDoBlock {
        line: first.line,
        offset: first.offset,
        body_tokens: lex_sql(body, *body_start_line),
    })
}

fn find_matching_paren(tokens: &[Token], open_idx: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (offset, tok) in tokens[open_idx..].iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open_idx + offset);
                }
            }
            _ => {}
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockStrength {
    ExclusiveBlocking,
    SharedBlocking,
    TryExclusive,
    TryShared,
}

impl LockStrength {
    const fn is_blocking(self) -> bool {
        matches!(self, Self::ExclusiveBlocking | Self::SharedBlocking)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockScope {
    Transaction,
    Session,
}

#[derive(Debug, Clone, Copy)]
struct LockAcquisition {
    token_idx: usize,
    line: usize,
    tier: AdvisoryLockTier,
    cond_depth: usize,
    strength: LockStrength,
    scope: LockScope,
}

#[derive(Debug, Clone)]
struct DmlSite {
    token_idx: usize,
    line: usize,
    kind: DmlKind,
    table: String,
}

#[derive(Debug, Clone)]
enum BodyEvent {
    Lock(LockAcquisition),
    Call { name: String, line: usize },
    Dml(DmlSite),
    BranchStart,
    BranchAlt,
    BranchEnd,
}

#[derive(Debug, Default)]
struct BodyScan {
    locks: Vec<LockAcquisition>,
    dmls: Vec<DmlSite>,
    events: Vec<BodyEvent>,
    unconditional_l3_ready_at: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TryLockFallbackState {
    Pending,
    Acquired,
    Voided,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScopeFrame {
    BlockBody {
        lock_start: usize,
        l3_ready_start: usize,
    },
    BlockException,
    If,
    TryLockL3Fallback {
        key_tokens: Vec<TokenKind>,
        state: TryLockFallbackState,
    },
    CaseStmt,
    CaseExpr,
    Loop,
}

struct ScanState {
    stack: Vec<ScopeFrame>,
    scan: BodyScan,
    at_stmt_start: bool,
}

impl ScanState {
    fn new() -> Self {
        Self {
            stack: Vec::new(),
            scan: BodyScan::default(),
            at_stmt_start: true,
        }
    }
}

fn cond_depth(stack: &[ScopeFrame]) -> usize {
    stack
        .iter()
        .filter(|frame| !matches!(frame, ScopeFrame::BlockBody { .. }))
        .count()
}

fn skip_label(tokens: &[Token], i: usize) -> Option<usize> {
    if matches!(tokens.get(i).map(|t| &t.kind), Some(TokenKind::Other('<')))
        && matches!(
            tokens.get(i + 1).map(|t| &t.kind),
            Some(TokenKind::Other('<'))
        )
        && tokens.get(i + 2).and_then(Token::as_word).is_some()
        && matches!(
            tokens.get(i + 3).map(|t| &t.kind),
            Some(TokenKind::Other('>'))
        )
        && matches!(
            tokens.get(i + 4).map(|t| &t.kind),
            Some(TokenKind::Other('>'))
        )
    {
        return Some(i + 5);
    }
    None
}

fn find_matching_then(tokens: &[Token], start: usize) -> Option<usize> {
    let mut paren_depth = 0_usize;
    let mut case_depth = 0_usize;
    for (offset, tok) in tokens[start..].iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::Semicolon if paren_depth == 0 && case_depth == 0 => return None,
            _ if tok.is_word("case") => case_depth += 1,
            _ if tok.is_word("end") => case_depth = case_depth.saturating_sub(1),
            _ if paren_depth == 0 && case_depth == 0 && tok.is_word("then") => {
                return Some(start + offset);
            }
            _ => {}
        }
    }
    None
}

fn try_match_l3_trylock_condition(tokens: &[Token], if_idx: usize) -> Option<ScopeFrame> {
    let then_idx = find_matching_then(tokens, if_idx + 1)?;
    let cond = &tokens[if_idx + 1..then_idx];
    if !cond.first()?.is_word("not") {
        return None;
    }
    if cond.get(1)?.as_word()? != "pg_try_advisory_xact_lock" {
        return None;
    }
    if !matches!(cond.get(2).map(|t| &t.kind), Some(TokenKind::LParen)) {
        return None;
    }
    let close = find_matching_paren(cond, 2)?;
    if close + 1 != cond.len() {
        return None;
    }
    let args = split_top_level_commas(&cond[3..close]);
    if args.len() != 2 {
        return None;
    }
    let key_is_l3 = args[0].len() == 1
        && matches!(&args[0][0].kind, TokenKind::Number(n) if n == LOCK_L3_SESSION);
    if !key_is_l3 || args[1].is_empty() {
        return None;
    }
    Some(ScopeFrame::TryLockL3Fallback {
        key_tokens: args[1].iter().map(|t| t.kind.clone()).collect(),
        state: TryLockFallbackState::Pending,
    })
}

fn is_dynamic_execute(tokens: &[Token], i: usize, after_dot: bool) -> bool {
    if after_dot || !tokens[i].is_word("execute") {
        return false;
    }
    let prev = i.checked_sub(1).and_then(|idx| tokens.get(idx));
    if prev.is_some_and(|t| t.is_word("grant") || t.is_word("revoke")) {
        return false;
    }
    let is_trigger_exec = tokens
        .get(i + 1)
        .is_some_and(|t| t.is_word("function") || t.is_word("procedure"))
        && tokens
            .get(skip_schema_prefix(tokens, i + 2) + 1)
            .is_some_and(|t| matches!(t.kind, TokenKind::LParen));
    !is_trigger_exec
}

fn scan_dynamic_sql_text(scope: &str, text: &str, line: usize, violations: &mut Vec<Violation>) {
    for sub in lex_sql(text, line) {
        if let Some(word) = sub.as_word()
            && (matches!(
                word,
                "insert" | "update" | "delete" | "truncate" | "merge" | "spawn_events"
            ) || word.starts_with("pg_advisory"))
        {
            violations.push(Violation::ForbiddenDynamicSql {
                scope: scope.to_string(),
                line: sub.line,
                detail: format!("dynamic EXECUTE contains forbidden keyword `{word}`"),
            });
        }
    }
}

fn concat_string_literals(tokens: &[Token]) -> Option<(String, usize)> {
    if tokens.is_empty() {
        return None;
    }
    let mut combined = String::new();
    for tok in tokens {
        match &tok.kind {
            TokenKind::SingleQuoted(s) => combined.push_str(s),
            TokenKind::DollarQuoted { body, .. } => combined.push_str(body),
            _ => return None,
        }
    }
    Some((combined, tokens[0].line))
}

fn check_dynamic_execute(scope: &str, tokens: &[Token], i: usize, violations: &mut Vec<Violation>) {
    let exec_line = tokens[i].line;
    let mut paren_depth = 0_usize;
    let mut expr_end = tokens.len();
    for (offset, tok) in tokens[i + 1..].iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren_depth += 1,
            TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            TokenKind::Semicolon if paren_depth == 0 => {
                expr_end = i + 1 + offset;
                break;
            }
            _ if paren_depth == 0
                && (tok.is_word("loop") || tok.is_word("into") || tok.is_word("using")) =>
            {
                expr_end = i + 1 + offset;
                break;
            }
            _ => {}
        }
    }
    let expr = &tokens[i + 1..expr_end];
    if let Some((text, line)) = concat_string_literals(expr) {
        scan_dynamic_sql_text(scope, &text, line, violations);
        return;
    }
    if expr.len() >= 3
        && expr[0].is_word("format")
        && matches!(expr[1].kind, TokenKind::LParen)
        && find_matching_paren(expr, 1) == Some(expr.len() - 1)
    {
        let args = split_top_level_commas(&expr[2..expr.len() - 1]);
        if let Some((fmt_text, fmt_line)) = args.first().and_then(|a| concat_string_literals(a)) {
            scan_dynamic_sql_text(scope, &fmt_text, fmt_line, violations);
            for arg in &args[1..] {
                for tok in *arg {
                    match &tok.kind {
                        TokenKind::SingleQuoted(s) => {
                            scan_dynamic_sql_text(scope, s, tok.line, violations);
                        }
                        TokenKind::DollarQuoted {
                            body,
                            body_start_line,
                        } => {
                            scan_dynamic_sql_text(scope, body, *body_start_line, violations);
                        }
                        _ => {}
                    }
                }
            }
        } else {
            violations.push(Violation::ForbiddenDynamicSql {
                scope: scope.to_string(),
                line: exec_line,
                detail: "dynamic EXECUTE format(...) requires a literal SQL template".to_string(),
            });
        }
        return;
    }
    violations.push(Violation::ForbiddenDynamicSql {
        scope: scope.to_string(),
        line: exec_line,
        detail: "dynamic EXECUTE expression must be a string literal or format('<literal>', ...)"
            .to_string(),
    });
}

fn handle_end_keyword(
    scope: &str,
    tokens: &[Token],
    i: usize,
    state: &mut ScanState,
    violations: &mut Vec<Violation>,
) -> usize {
    let line = tokens[i].line;
    let next = tokens.get(i + 1);
    if next.is_some_and(|t| t.is_word("if")) {
        state.scan.events.push(BodyEvent::BranchEnd);
        match state.stack.pop() {
            Some(ScopeFrame::TryLockL3Fallback {
                state: TryLockFallbackState::Acquired,
                ..
            }) => state.scan.unconditional_l3_ready_at.push(i + 1),
            Some(ScopeFrame::If | ScopeFrame::TryLockL3Fallback { .. }) => {}
            other => violations.push(Violation::UnbalancedControlFlow {
                scope: scope.to_string(),
                line,
                detail: format!("END IF without matching IF (top={other:?})"),
            }),
        }
        return i + 2;
    }
    if next.is_some_and(|t| t.is_word("case")) {
        state.scan.events.push(BodyEvent::BranchEnd);
        match state.stack.pop() {
            Some(ScopeFrame::CaseStmt) => {}
            other => violations.push(Violation::UnbalancedControlFlow {
                scope: scope.to_string(),
                line,
                detail: format!("END CASE without matching CASE (top={other:?})"),
            }),
        }
        return i + 2;
    }
    if next.is_some_and(|t| t.is_word("loop")) {
        match state.stack.pop() {
            Some(ScopeFrame::Loop) => {}
            other => violations.push(Violation::UnbalancedControlFlow {
                scope: scope.to_string(),
                line,
                detail: format!("END LOOP without matching LOOP (top={other:?})"),
            }),
        }
        return i + 2;
    }
    match state.stack.pop() {
        Some(ScopeFrame::CaseExpr | ScopeFrame::BlockBody { .. } | ScopeFrame::BlockException) => {}
        other => violations.push(Violation::UnbalancedControlFlow {
            scope: scope.to_string(),
            line,
            detail: format!("END without matching BEGIN or CASE expression (top={other:?})"),
        }),
    }
    i + 1
}

fn handle_exception_keyword(
    scope: &str,
    line: usize,
    state: &mut ScanState,
    violations: &mut Vec<Violation>,
) {
    if let Some(frame) = state.stack.last_mut()
        && let ScopeFrame::BlockBody {
            lock_start,
            l3_ready_start,
        } = *frame
    {
        // PostgreSQL runs a BEGIN ... EXCEPTION ... END block in a subtransaction:
        // taking the EXCEPTION handler rolls back and releases every xact lock
        // acquired inside the block body, so downgrade those locks retroactively.
        for lock in &mut state.scan.locks[lock_start..] {
            lock.cond_depth += 1;
        }
        state
            .scan
            .unconditional_l3_ready_at
            .truncate(l3_ready_start);
        *frame = ScopeFrame::BlockException;
    } else {
        violations.push(Violation::UnbalancedControlFlow {
            scope: scope.to_string(),
            line,
            detail: "EXCEPTION without enclosing BEGIN block".to_string(),
        });
    }
    state.at_stmt_start = false;
}

fn handle_control_word(
    scope: &str,
    tokens: &[Token],
    i: usize,
    state: &mut ScanState,
    violations: &mut Vec<Violation>,
) {
    let Some(word) = tokens[i].as_word() else {
        state.at_stmt_start = false;
        return;
    };
    let prev = i.checked_sub(1).and_then(|idx| tokens.get(idx));
    let stmt_start = state.at_stmt_start;
    match word {
        "declare" if stmt_start => {
            state.at_stmt_start = true;
        }
        "begin" if stmt_start => {
            state.stack.push(ScopeFrame::BlockBody {
                lock_start: state.scan.locks.len(),
                l3_ready_start: state.scan.unconditional_l3_ready_at.len(),
            });
            state.at_stmt_start = true;
        }
        "exception" if stmt_start && !prev.is_some_and(|t| t.is_word("raise")) => {
            handle_exception_keyword(scope, tokens[i].line, state, violations);
        }
        "if" if stmt_start => {
            let frame = if cond_depth(&state.stack) == 0 {
                try_match_l3_trylock_condition(tokens, i).unwrap_or(ScopeFrame::If)
            } else {
                ScopeFrame::If
            };
            state.stack.push(frame);
            state.scan.events.push(BodyEvent::BranchStart);
            state.at_stmt_start = false;
        }
        "elsif" | "elseif" if stmt_start => {
            state.scan.events.push(BodyEvent::BranchAlt);
            if let Some(ScopeFrame::TryLockL3Fallback {
                state: fallback, ..
            }) = state.stack.last_mut()
            {
                *fallback = TryLockFallbackState::Voided;
            }
            state.at_stmt_start = false;
        }
        "case" => {
            if stmt_start {
                state.stack.push(ScopeFrame::CaseStmt);
                state.scan.events.push(BodyEvent::BranchStart);
            } else {
                state.stack.push(ScopeFrame::CaseExpr);
            }
            state.at_stmt_start = false;
        }
        "when" if matches!(state.stack.last(), Some(ScopeFrame::CaseStmt)) => {
            state.scan.events.push(BodyEvent::BranchAlt);
            state.at_stmt_start = false;
        }
        "loop" => {
            state.stack.push(ScopeFrame::Loop);
            state.at_stmt_start = true;
        }
        "then" => {
            state.at_stmt_start = matches!(
                state.stack.last(),
                Some(
                    ScopeFrame::If
                        | ScopeFrame::TryLockL3Fallback { .. }
                        | ScopeFrame::CaseStmt
                        | ScopeFrame::BlockException
                )
            );
        }
        "else" => {
            if matches!(
                state.stack.last(),
                Some(ScopeFrame::If | ScopeFrame::TryLockL3Fallback { .. } | ScopeFrame::CaseStmt)
            ) {
                state.scan.events.push(BodyEvent::BranchAlt);
            }
            if let Some(ScopeFrame::TryLockL3Fallback {
                state: fallback, ..
            }) = state.stack.last_mut()
            {
                *fallback = TryLockFallbackState::Voided;
            }
            state.at_stmt_start = matches!(
                state.stack.last(),
                Some(ScopeFrame::If | ScopeFrame::TryLockL3Fallback { .. } | ScopeFrame::CaseStmt)
            );
        }
        _ => state.at_stmt_start = false,
    }
}

fn scan_body_events(scope: &str, tokens: &[Token], violations: &mut Vec<Violation>) -> BodyScan {
    let mut state = ScanState::new();
    let mut i = 0;

    while i < tokens.len() {
        if let Some(next_i) = skip_label(tokens, i) {
            i = next_i;
            continue;
        }
        if matches!(tokens[i].kind, TokenKind::Semicolon) {
            state.at_stmt_start = true;
            i += 1;
            continue;
        }
        let after_dot = i
            .checked_sub(1)
            .and_then(|idx| tokens.get(idx))
            .is_some_and(|t| matches!(t.kind, TokenKind::Dot));
        if !after_dot && tokens[i].is_word("end") {
            i = handle_end_keyword(scope, tokens, i, &mut state, violations);
            state.at_stmt_start = false;
            continue;
        }
        if is_dynamic_execute(tokens, i, after_dot) {
            check_dynamic_execute(scope, tokens, i, violations);
            state.at_stmt_start = false;
            i += 1;
            continue;
        }
        if let Some((acq, second_arg, next_i)) =
            try_parse_lock_call(scope, tokens, i, cond_depth(&state.stack), violations)
        {
            if cond_depth(&state.stack) == 1 {
                record_trylock_fallback_hit(&mut state.stack, acq, &second_arg);
            }
            state.scan.locks.push(acq);
            state.scan.events.push(BodyEvent::Lock(acq));
            state.at_stmt_start = false;
            i = next_i;
            continue;
        }
        if let Some(dml) = try_parse_dml(tokens, i) {
            state.scan.events.push(BodyEvent::Dml(dml.clone()));
            state.scan.dmls.push(dml);
        } else if let Some(word) = tokens[i].as_word()
            && matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::LParen))
        {
            state.scan.events.push(BodyEvent::Call {
                name: word.to_string(),
                line: tokens[i].line,
            });
        }
        if after_dot {
            state.at_stmt_start = false;
        } else {
            handle_control_word(scope, tokens, i, &mut state, violations);
        }
        i += 1;
    }

    if !state.stack.is_empty() {
        violations.push(Violation::UnbalancedControlFlow {
            scope: scope.to_string(),
            line: tokens.last().map_or(1, |t| t.line),
            detail: format!(
                "unclosed control-flow scopes at end of body: {:?}",
                state.stack
            ),
        });
    }
    state.scan
}

fn record_trylock_fallback_hit(
    stack: &mut [ScopeFrame],
    acq: LockAcquisition,
    second_arg: &[TokenKind],
) {
    if acq.tier != AdvisoryLockTier::L3Session
        || acq.strength != LockStrength::ExclusiveBlocking
        || acq.scope != LockScope::Transaction
    {
        return;
    }
    if let Some(ScopeFrame::TryLockL3Fallback { key_tokens, state }) = stack.last_mut()
        && *state == TryLockFallbackState::Pending
        && second_arg == key_tokens.as_slice()
    {
        *state = TryLockFallbackState::Acquired;
    }
}

fn classify_advisory_lock_call(name: &str) -> Option<(LockStrength, LockScope)> {
    match name {
        "pg_advisory_xact_lock" => Some((LockStrength::ExclusiveBlocking, LockScope::Transaction)),
        "pg_advisory_xact_lock_shared" => {
            Some((LockStrength::SharedBlocking, LockScope::Transaction))
        }
        "pg_try_advisory_xact_lock" => Some((LockStrength::TryExclusive, LockScope::Transaction)),
        "pg_try_advisory_xact_lock_shared" => {
            Some((LockStrength::TryShared, LockScope::Transaction))
        }
        "pg_advisory_lock" => Some((LockStrength::ExclusiveBlocking, LockScope::Session)),
        "pg_advisory_lock_shared" => Some((LockStrength::SharedBlocking, LockScope::Session)),
        "pg_try_advisory_lock" => Some((LockStrength::TryExclusive, LockScope::Session)),
        "pg_try_advisory_lock_shared" => Some((LockStrength::TryShared, LockScope::Session)),
        _ => None,
    }
}

fn try_parse_lock_call(
    scope: &str,
    tokens: &[Token],
    i: usize,
    cond_depth: usize,
    violations: &mut Vec<Violation>,
) -> Option<(LockAcquisition, Vec<TokenKind>, usize)> {
    let name = tokens[i].as_word()?;
    if !matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::LParen)) {
        return None;
    }
    let close = find_matching_paren(tokens, i + 1)?;
    let line = tokens[i].line;

    if name == "spawn_lock_migrate_shared" && close == i + 2 {
        return Some((
            LockAcquisition {
                token_idx: i,
                line,
                tier: AdvisoryLockTier::L0SchemaMigrate,
                cond_depth,
                strength: LockStrength::SharedBlocking,
                scope: LockScope::Transaction,
            },
            Vec::new(),
            close + 1,
        ));
    }

    let is_unlock = matches!(name, "pg_advisory_unlock" | "pg_advisory_unlock_shared");
    let lock_kind = classify_advisory_lock_call(name);
    if !is_unlock && lock_kind.is_none() {
        return None;
    }

    let args = &tokens[i + 2..close];
    let mut split_args = args.split(|tok| matches!(tok.kind, TokenKind::Comma));
    let first_arg = split_args.next().unwrap_or(&[]);
    let second_arg_kinds: Vec<TokenKind> = split_args
        .next()
        .unwrap_or(&[])
        .iter()
        .map(|tok| tok.kind.clone())
        .collect();
    let numeric_key = match first_arg {
        [
            Token {
                kind: TokenKind::Number(num),
                ..
            },
        ] => Some(num.as_str()),
        _ => None,
    };

    match numeric_key {
        Some(RETIRED_GLOBAL_LOCK) => {
            violations.push(Violation::RetiredGlobalLock {
                line,
                snippet: format!("{name}({RETIRED_GLOBAL_LOCK}) in {scope}"),
            });
            None
        }
        Some(key) if is_unlock => {
            if AdvisoryLockTier::from_lock_key(key).is_none() {
                violations.push(Violation::UnknownAdvisoryLock {
                    scope: scope.to_string(),
                    line,
                    call: format!("{name}({key})"),
                });
            }
            None
        }
        Some(key) => {
            if let Some(tier) = AdvisoryLockTier::from_lock_key(key) {
                let (strength, lock_scope) = lock_kind.expect("checked non-unlock lock_kind");
                Some((
                    LockAcquisition {
                        token_idx: i,
                        line,
                        tier,
                        cond_depth,
                        strength,
                        scope: lock_scope,
                    },
                    second_arg_kinds,
                    close + 1,
                ))
            } else {
                violations.push(Violation::UnknownAdvisoryLock {
                    scope: scope.to_string(),
                    line,
                    call: format!("{name}({key})"),
                });
                None
            }
        }
        None => {
            violations.push(Violation::UnknownAdvisoryLock {
                scope: scope.to_string(),
                line,
                call: name.to_string(),
            });
            None
        }
    }
}

fn try_parse_dml(tokens: &[Token], i: usize) -> Option<DmlSite> {
    let prev = i.checked_sub(1).and_then(|idx| tokens.get(idx));
    let prev2 = i.checked_sub(2).and_then(|idx| tokens.get(idx));
    let line = tokens[i].line;

    if tokens[i].is_word("insert") && tokens.get(i + 1).is_some_and(|t| t.is_word("into")) {
        let table_idx = skip_schema_prefix(tokens, i + 2);
        let table = tokens.get(table_idx)?.as_word()?.to_string();
        return Some(DmlSite {
            token_idx: i,
            line,
            kind: DmlKind::Insert,
            table,
        });
    }

    if tokens[i].is_word("delete") && tokens.get(i + 1).is_some_and(|t| t.is_word("from")) {
        let mut table_idx = i + 2;
        if tokens.get(table_idx).is_some_and(|t| t.is_word("only")) {
            table_idx += 1;
        }
        table_idx = skip_schema_prefix(tokens, table_idx);
        let table = tokens.get(table_idx)?.as_word()?.to_string();
        return Some(DmlSite {
            token_idx: i,
            line,
            kind: DmlKind::Delete,
            table,
        });
    }

    if tokens[i].is_word("truncate") {
        let is_trigger_event =
            prev.is_some_and(|t| t.is_word("before") || t.is_word("after") || t.is_word("or"));
        if is_trigger_event {
            return None;
        }
        let mut table_idx = i + 1;
        if tokens.get(table_idx).is_some_and(|t| t.is_word("table")) {
            table_idx += 1;
        }
        if tokens.get(table_idx).is_some_and(|t| t.is_word("only")) {
            table_idx += 1;
        }
        table_idx = skip_schema_prefix(tokens, table_idx);
        let table = tokens.get(table_idx)?.as_word()?.to_string();
        return Some(DmlSite {
            token_idx: i,
            line,
            kind: DmlKind::Truncate,
            table,
        });
    }

    if tokens[i].is_word("merge") && tokens.get(i + 1).is_some_and(|t| t.is_word("into")) {
        let mut table_idx = i + 2;
        if tokens.get(table_idx).is_some_and(|t| t.is_word("only")) {
            table_idx += 1;
        }
        table_idx = skip_schema_prefix(tokens, table_idx);
        let table = tokens.get(table_idx)?.as_word()?.to_string();
        return Some(DmlSite {
            token_idx: i,
            line,
            kind: DmlKind::Merge,
            table,
        });
    }

    if tokens[i].is_word("update") {
        let is_conflict_update = prev.is_some_and(|t| t.is_word("do"))
            || tokens.get(i + 1).is_some_and(|t| t.is_word("set"));
        let is_row_lock = prev.is_some_and(|t| t.is_word("for"))
            || (prev2.is_some_and(|t| t.is_word("no")) && prev.is_some_and(|t| t.is_word("key")));
        let is_trigger_event = prev.is_some_and(|t| {
            t.is_word("before") || t.is_word("after") || t.is_word("of") || t.is_word("or")
        });
        if is_conflict_update || is_row_lock || is_trigger_event {
            return None;
        }
        let mut table_idx = i + 1;
        if tokens.get(table_idx).is_some_and(|t| t.is_word("only")) {
            table_idx += 1;
        }
        table_idx = skip_schema_prefix(tokens, table_idx);
        let table = tokens.get(table_idx)?.as_word()?;
        if matches!(
            table,
            "set" | "then" | "end" | "when" | "else" | "from" | "where" | "on"
        ) {
            return None;
        }
        return Some(DmlSite {
            token_idx: i,
            line,
            kind: DmlKind::Update,
            table: table.to_string(),
        });
    }

    None
}

fn check_monotonic_locks(scope: &str, locks: &[LockAcquisition], violations: &mut Vec<Violation>) {
    for pair in locks.windows(2) {
        let prev = pair[0];
        let next = pair[1];
        if !prev.tier.compatible_next(next.tier) {
            violations.push(Violation::InvalidLockOrder {
                scope: scope.to_string(),
                prev: prev.tier,
                prev_line: prev.line,
                next: next.tier,
                next_line: next.line,
            });
        }
    }
}

fn audit_function(
    func: &ParsedFunction,
    spawn_events_has_xid_default: bool,
    summary: &mut AuditSummary,
    violations: &mut Vec<Violation>,
) -> BodyScan {
    let scan = scan_body_events(&func.name, &func.body_tokens, violations);
    check_monotonic_locks(&func.name, &scan.locks, violations);

    if !scan.dmls.is_empty() {
        summary.dml_functions += 1;
    }

    let is_exempt = EXEMPT_DML_FUNCTIONS.contains(&func.name.as_str());
    if !func.is_trigger && !is_exempt {
        check_function_l0_rules(func, &scan, violations);
    }

    for dml in &scan.dmls {
        if dml.table == "spawn_events" && matches!(dml.kind, DmlKind::Insert | DmlKind::Merge) {
            summary.spawn_events_writers.push(func.name.clone());
            check_spawn_events_write(func, dml, &scan, spawn_events_has_xid_default, violations);
        }
    }
    scan
}

fn is_exclusive_strength(strength: LockStrength) -> bool {
    matches!(
        strength,
        LockStrength::ExclusiveBlocking | LockStrength::TryExclusive
    )
}

type TransitiveLockMap = BTreeMap<String, BTreeMap<AdvisoryLockTier, (bool, String)>>;

fn compute_transitive_locks(
    fn_scans: &[(String, BodyScan)],
    triggers: &[ParsedTrigger],
) -> TransitiveLockMap {
    let declared: BTreeSet<&str> = fn_scans.iter().map(|(n, _)| n.as_str()).collect();
    let mut trigger_map: BTreeMap<(&str, DmlKind), Vec<&str>> = BTreeMap::new();
    for trig in triggers {
        if declared.contains(trig.function.as_str()) {
            for &ev in &trig.events {
                trigger_map
                    .entry((trig.table.as_str(), ev))
                    .or_default()
                    .push(trig.function.as_str());
            }
        }
    }

    let mut trans: TransitiveLockMap = BTreeMap::new();
    for (name, scan) in fn_scans {
        let entry = trans.entry(name.clone()).or_default();
        for lock in &scan.locks {
            if lock.tier == AdvisoryLockTier::L0SchemaMigrate {
                continue;
            }
            let excl = is_exclusive_strength(lock.strength);
            entry
                .entry(lock.tier)
                .and_modify(|(prev_excl, _)| *prev_excl |= excl)
                .or_insert_with(|| (excl, name.clone()));
        }
    }

    for _ in 0..=fn_scans.len() {
        let mut changed = false;
        for (name, scan) in fn_scans {
            let mut updates: Vec<(AdvisoryLockTier, bool, String)> = Vec::new();
            for event in &scan.events {
                match event {
                    BodyEvent::Call { name: callee, .. } if declared.contains(callee.as_str()) => {
                        if let Some(callee_locks) = trans.get(callee) {
                            for (&tier, (excl, chain)) in callee_locks {
                                updates.push((tier, *excl, format!("{name} -> {chain}")));
                            }
                        }
                    }
                    BodyEvent::Dml(dml) => {
                        if let Some(tfns) = trigger_map.get(&(dml.table.as_str(), dml.kind)) {
                            for &tfn in tfns {
                                if let Some(t_locks) = trans.get(tfn) {
                                    for (&tier, (excl, chain)) in t_locks {
                                        updates.push((
                                            tier,
                                            *excl,
                                            format!("{name} [trigger {}] -> {chain}", dml.table),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            let entry = trans.entry(name.clone()).or_default();
            for (tier, excl, chain) in updates {
                if let Some((prev_excl, _)) = entry.get_mut(&tier) {
                    if excl && !*prev_excl {
                        *prev_excl = true;
                        changed = true;
                    }
                } else {
                    entry.insert(tier, (excl, chain));
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    trans
}

type HeldMap = BTreeMap<AdvisoryLockTier, (bool, usize)>;

fn merge_held(dst: &mut HeldMap, src: &HeldMap) {
    for (&tier, &(excl, line)) in src {
        dst.entry(tier)
            .and_modify(|(prev_excl, prev_line)| {
                *prev_excl |= excl;
                *prev_line = (*prev_line).min(line);
            })
            .or_insert((excl, line));
    }
}

fn intersect_held(a: &HeldMap, b: &HeldMap) -> HeldMap {
    let mut out = HeldMap::new();
    for (&tier, &(excl_a, line_a)) in a {
        if let Some(&(excl_b, line_b)) = b.get(&tier) {
            out.insert(tier, (excl_a && excl_b, line_a.min(line_b)));
        }
    }
    out
}

fn unconditional_callee_locks(fn_scans: &[(String, BodyScan)]) -> BTreeMap<String, HeldMap> {
    let mut out: BTreeMap<String, HeldMap> = BTreeMap::new();
    for (name, scan) in fn_scans {
        let mut held = HeldMap::new();
        for lock in &scan.locks {
            if lock.tier != AdvisoryLockTier::L0SchemaMigrate
                && lock.cond_depth == 0
                && lock.strength.is_blocking()
                && lock.scope == LockScope::Transaction
            {
                let excl = is_exclusive_strength(lock.strength);
                held.entry(lock.tier)
                    .and_modify(|(prev_excl, _)| *prev_excl |= excl)
                    .or_insert((excl, lock.line));
            }
        }
        out.entry(name.clone())
            .and_modify(|existing| *existing = intersect_held(existing, &held))
            .or_insert(held);
    }
    out
}

struct CrossFunctionContext<'a> {
    declared: BTreeSet<&'a str>,
    trigger_map: BTreeMap<(&'a str, DmlKind), Vec<&'a str>>,
    trans: TransitiveLockMap,
    uncond_callee: BTreeMap<String, HeldMap>,
}

#[derive(Default)]
struct CrossFunctionState {
    must_held: HeldMap,
    may_held: HeldMap,
    branches: Vec<(HeldMap, Vec<HeldMap>, HeldMap, Vec<HeldMap>)>,
    reported: BTreeSet<(AdvisoryLockTier, AdvisoryLockTier, usize)>,
}

fn record_held(dst: &mut HeldMap, tier: AdvisoryLockTier, excl: bool, line: usize) {
    if tier != AdvisoryLockTier::L0SchemaMigrate {
        dst.entry(tier)
            .and_modify(|(prev_excl, _)| *prev_excl |= excl)
            .or_insert((excl, line));
    }
}

impl CrossFunctionState {
    fn check_acquire(
        &mut self,
        target_chain: &str,
        tier: AdvisoryLockTier,
        req_excl: bool,
        line: usize,
        violations: &mut Vec<Violation>,
    ) {
        if tier == AdvisoryLockTier::L0SchemaMigrate
            || matches!(self.must_held.get(&tier), Some(&(held_excl, _)) if held_excl || !req_excl)
        {
            return;
        }
        for (&prev_tier, &(prev_excl, prev_line)) in &self.may_held {
            let upgrade = prev_tier == tier && !prev_excl && req_excl;
            if (upgrade || !prev_tier.compatible_next(tier))
                && self.reported.insert((prev_tier, tier, line))
            {
                violations.push(Violation::InvalidLockOrder {
                    scope: target_chain.to_string(),
                    prev: prev_tier,
                    prev_line,
                    next: tier,
                    next_line: line,
                });
            }
        }
    }

    fn apply_callee(
        &mut self,
        prefix: &str,
        callee: &str,
        line: usize,
        ctx: &CrossFunctionContext<'_>,
        propagate_must: bool,
        violations: &mut Vec<Violation>,
    ) {
        if let Some(callee_locks) = ctx.trans.get(callee) {
            for (&tier, (excl, chain)) in callee_locks {
                self.check_acquire(
                    &format!("{prefix} -> {chain}"),
                    tier,
                    *excl,
                    line,
                    violations,
                );
            }
            for (&tier, &(excl, _)) in callee_locks {
                record_held(&mut self.may_held, tier, excl, line);
            }
        }
        if propagate_must && let Some(guaranteed) = ctx.uncond_callee.get(callee) {
            for (&tier, &(excl, _)) in guaranteed {
                record_held(&mut self.must_held, tier, excl, line);
            }
        }
    }
}

fn check_scope_cross_function(
    scope: &str,
    scan: &BodyScan,
    ctx: &CrossFunctionContext<'_>,
    violations: &mut Vec<Violation>,
) {
    let mut st = CrossFunctionState::default();
    for event in &scan.events {
        match event {
            BodyEvent::BranchStart => st.branches.push((
                st.must_held.clone(),
                Vec::new(),
                st.may_held.clone(),
                Vec::new(),
            )),
            BodyEvent::BranchAlt => {
                if let Some((base_must, comp_must, base_may, comp_may)) = st.branches.last_mut() {
                    comp_must.push(std::mem::replace(&mut st.must_held, base_must.clone()));
                    comp_may.push(std::mem::replace(&mut st.may_held, base_may.clone()));
                }
            }
            BodyEvent::BranchEnd => {
                if let Some((base_must, _, base_may, mut comp_may)) = st.branches.pop() {
                    st.must_held = base_must;
                    comp_may.push(st.may_held);
                    st.may_held = base_may;
                    for branch in comp_may {
                        merge_held(&mut st.may_held, &branch);
                    }
                }
            }
            BodyEvent::Lock(acq) => {
                let excl = is_exclusive_strength(acq.strength);
                st.check_acquire(scope, acq.tier, excl, acq.line, violations);
                record_held(&mut st.may_held, acq.tier, excl, acq.line);
                if acq.strength.is_blocking() && acq.scope == LockScope::Transaction {
                    record_held(&mut st.must_held, acq.tier, excl, acq.line);
                }
            }
            BodyEvent::Call { name, line } if ctx.declared.contains(name.as_str()) => {
                st.apply_callee(scope, name, *line, ctx, true, violations);
            }
            BodyEvent::Dml(dml) => {
                if let Some(tfns) = ctx.trigger_map.get(&(dml.table.as_str(), dml.kind)) {
                    let prefix = format!("{scope} [trigger {}]", dml.table);
                    for &tfn in tfns {
                        st.apply_callee(&prefix, tfn, dml.line, ctx, false, violations);
                    }
                }
            }
            BodyEvent::Call { .. } => {}
        }
    }
}

fn check_cross_function_locks(
    fn_scans: &[(String, BodyScan)],
    do_scans: &[(String, BodyScan)],
    triggers: &[ParsedTrigger],
    violations: &mut Vec<Violation>,
) {
    let declared: BTreeSet<&str> = fn_scans.iter().map(|(n, _)| n.as_str()).collect();
    let mut trigger_map: BTreeMap<(&str, DmlKind), Vec<&str>> = BTreeMap::new();
    for trig in triggers {
        if declared.contains(trig.function.as_str()) {
            for &ev in &trig.events {
                trigger_map
                    .entry((trig.table.as_str(), ev))
                    .or_default()
                    .push(trig.function.as_str());
            }
        }
    }
    let ctx = CrossFunctionContext {
        declared,
        trigger_map,
        trans: compute_transitive_locks(fn_scans, triggers),
        uncond_callee: unconditional_callee_locks(fn_scans),
    };
    for (scope, scan) in do_scans {
        check_scope_cross_function(scope, scan, &ctx, violations);
    }
    for (scope, scan) in fn_scans {
        check_scope_cross_function(scope, scan, &ctx, violations);
    }
}

fn check_function_l0_rules(
    func: &ParsedFunction,
    scan: &BodyScan,
    violations: &mut Vec<Violation>,
) {
    let first_inner = scan
        .locks
        .iter()
        .find(|lock| lock.tier.is_inner_under_l0())
        .copied();
    let first_dml = scan.dmls.first();
    if first_dml.is_none() && first_inner.is_none() {
        return;
    }

    let first_unconditional_l0 = scan
        .locks
        .iter()
        .find(|lock| {
            lock.tier == AdvisoryLockTier::L0SchemaMigrate
                && lock.strength.is_blocking()
                && lock.scope == LockScope::Transaction
                && lock.cond_depth == 0
        })
        .copied();

    let Some(l0) = first_unconditional_l0 else {
        if let Some(cond_l0) = scan
            .locks
            .iter()
            .find(|lock| lock.tier == AdvisoryLockTier::L0SchemaMigrate)
        {
            violations.push(Violation::ConditionalMigrateSharedLock {
                function: func.name.clone(),
                line: cond_l0.line,
            });
        } else {
            let reason = match (first_dml, first_inner) {
                (Some(dml), _) => format!("performs {} {}", dml.kind, dml.table),
                (None, Some(lock)) => format!("acquires {}", lock.tier),
                (None, None) => unreachable!(),
            };
            violations.push(Violation::MissingMigrateSharedLock {
                function: func.name.clone(),
                line: func.line,
                reason,
            });
        }
        return;
    };

    if let Some(dml) = first_dml
        && l0.token_idx > dml.token_idx
    {
        violations.push(Violation::MigrateSharedLockAfterDml {
            function: func.name.clone(),
            l0_line: l0.line,
            dml_line: dml.line,
            dml: format!("{} {}", dml.kind, dml.table),
        });
    }

    if let Some(inner) = first_inner
        && l0.token_idx > inner.token_idx
    {
        violations.push(Violation::MigrateSharedLockAfterInnerLock {
            function: func.name.clone(),
            l0_line: l0.line,
            lock: inner.tier,
            lock_line: inner.line,
        });
    }
}

fn check_spawn_events_write(
    func: &ParsedFunction,
    dml: &DmlSite,
    scan: &BodyScan,
    spawn_events_has_xid_default: bool,
    violations: &mut Vec<Violation>,
) {
    let has_unconditional_l3 = scan.locks.iter().any(|lock| {
        lock.tier == AdvisoryLockTier::L3Session
            && lock.strength == LockStrength::ExclusiveBlocking
            && lock.scope == LockScope::Transaction
            && lock.cond_depth == 0
            && lock.token_idx < dml.token_idx
    }) || scan
        .unconditional_l3_ready_at
        .iter()
        .any(|&ready_idx| ready_idx < dml.token_idx);
    if !has_unconditional_l3 {
        violations.push(Violation::SpawnEventsInsertWithoutL3Lock {
            function: func.name.clone(),
            insert_line: dml.line,
        });
    }

    if dml.kind == DmlKind::Merge {
        violations.push(Violation::SpawnEventsInsertWithoutCommitXid {
            function: func.name.clone(),
            insert_line: dml.line,
            detail: "MERGE INTO spawn_events is forbidden".to_string(),
        });
        return;
    }

    let tokens = &func.body_tokens;
    let table_idx = skip_schema_prefix(tokens, dml.token_idx + 2);
    let mut cursor = table_idx + 1;
    if tokens.get(cursor).is_some_and(|t| t.is_word("as")) {
        cursor += 2;
    }

    let Some(stmt_end_rel) = tokens[cursor..]
        .iter()
        .position(|t| matches!(t.kind, TokenKind::Semicolon))
    else {
        violations.push(Violation::SpawnEventsInsertWithoutCommitXid {
            function: func.name.clone(),
            insert_line: dml.line,
            detail: "unterminated INSERT statement".to_string(),
        });
        return;
    };

    if let Err(detail) = verify_spawn_events_commit_xid(
        &tokens[cursor..cursor + stmt_end_rel],
        spawn_events_has_xid_default,
    ) {
        violations.push(Violation::SpawnEventsInsertWithoutCommitXid {
            function: func.name.clone(),
            insert_line: dml.line,
            detail,
        });
    }
}

fn verify_spawn_events_commit_xid(
    insert_stmt: &[Token],
    spawn_events_has_xid_default: bool,
) -> Result<(), String> {
    let first_tok = insert_stmt
        .first()
        .ok_or_else(|| "empty INSERT target clause".to_string())?;
    if !matches!(first_tok.kind, TokenKind::LParen) {
        return Err("positional INSERT without explicit column list".to_string());
    }
    let cols_close =
        find_matching_paren(insert_stmt, 0).ok_or_else(|| "malformed column list".to_string())?;

    let cols = split_top_level_commas(&insert_stmt[1..cols_close]);
    let Some(xid_col) = cols
        .iter()
        .position(|col| col.len() == 1 && col[0].is_word("commit_xid"))
    else {
        return if spawn_events_has_xid_default {
            Ok(())
        } else {
            Err("commit_xid omitted without pg_current_xact_id() table default".to_string())
        };
    };

    let after_cols = &insert_stmt[cols_close + 1..];
    if after_cols.first().is_some_and(|t| t.is_word("values")) {
        let mut tuple_pos = 1;
        let mut checked = 0_usize;
        while tuple_pos < after_cols.len()
            && matches!(after_cols[tuple_pos].kind, TokenKind::LParen)
        {
            let vals_close = find_matching_paren(after_cols, tuple_pos)
                .ok_or_else(|| "malformed VALUES tuple".to_string())?;
            let values = split_top_level_commas(&after_cols[tuple_pos + 1..vals_close]);
            let Some(expr) = values.get(xid_col) else {
                return Err("explicit commit_xid value missing from VALUES tuple".to_string());
            };
            if !is_pg_current_xact_id_call(expr) {
                return Err("explicit commit_xid value must be pg_current_xact_id()".to_string());
            }
            checked += 1;
            tuple_pos = vals_close + 1;
            if after_cols
                .get(tuple_pos)
                .is_some_and(|t| matches!(t.kind, TokenKind::Comma))
            {
                tuple_pos += 1;
            } else {
                break;
            }
        }
        return if checked > 0 {
            Ok(())
        } else {
            Err("explicit commit_xid value must be pg_current_xact_id()".to_string())
        };
    }

    if after_cols.first().is_some_and(|t| t.is_word("select")) {
        let select_end = after_cols[1..]
            .iter()
            .position(|t| t.is_word("from") || t.is_word("on") || t.is_word("returning"))
            .map_or(after_cols.len(), |pos| pos + 1);
        let projections = split_top_level_commas(&after_cols[1..select_end]);
        if projections
            .get(xid_col)
            .is_some_and(|expr| is_pg_current_xact_id_call(expr))
        {
            return Ok(());
        }
    }

    Err("explicit commit_xid must evaluate to pg_current_xact_id()".to_string())
}

fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0_usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth = depth.saturating_sub(1),
            TokenKind::Comma if depth == 0 => {
                parts.push(&tokens[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

fn retired_lock_scan(sql: &str, violations: &mut Vec<Violation>) -> usize {
    let mut hits = 0_usize;
    for (idx, raw_line) in sql.lines().enumerate() {
        if raw_line.contains(RETIRED_GLOBAL_LOCK) {
            hits += 1;
            violations.push(Violation::RetiredGlobalLock {
                line: idx + 1,
                snippet: raw_line.trim().to_string(),
            });
        }
    }
    hits
}

fn audit_extracted(
    extracted: &ExtractedSchema,
    mut violations: Vec<Violation>,
    retired_lock_hits: usize,
    require_bootstrap_l0: bool,
) -> Result<AuditSummary, Vec<Violation>> {
    let all_functions: Vec<&ParsedFunction> = extracted.functions.iter().collect();

    let mut summary = AuditSummary {
        total_functions: all_functions.len(),
        trigger_functions: all_functions.iter().filter(|f| f.is_trigger).count(),
        do_blocks: extracted.do_blocks.len(),
        retired_lock_hits,
        ..AuditSummary::default()
    };

    if require_bootstrap_l0 {
        check_bootstrap_l0(extracted, &mut violations);
    }

    let mut do_scans = Vec::with_capacity(extracted.do_blocks.len());
    for do_block in &extracted.do_blocks {
        let scope = format!("DO@L{}", do_block.line);
        let scan = scan_body_events(&scope, &do_block.body_tokens, &mut violations);
        check_monotonic_locks(&scope, &scan.locks, &mut violations);
        do_scans.push((scope, scan));
    }

    let mut fn_scans = Vec::with_capacity(all_functions.len());
    for func in &all_functions {
        let scan = audit_function(
            func,
            extracted.spawn_events_has_xid_default,
            &mut summary,
            &mut violations,
        );
        fn_scans.push((func.name.clone(), scan));
    }

    check_cross_function_locks(&fn_scans, &do_scans, &extracted.triggers, &mut violations);

    for exempt in EXEMPT_DML_FUNCTIONS {
        if !all_functions.iter().any(|f| f.name == *exempt) {
            violations.push(Violation::UnusedExemption {
                function: (*exempt).to_string(),
            });
        }
    }

    if violations.is_empty() {
        Ok(summary)
    } else {
        Err(violations)
    }
}

fn audit_schema_sql(sql: &str) -> Result<AuditSummary, Vec<Violation>> {
    let mut violations = Vec::new();
    let retired_lock_hits = retired_lock_scan(sql, &mut violations);
    let extracted = extract_schema(sql, &mut violations);
    audit_extracted(&extracted, violations, retired_lock_hits, true)
}

fn extract_admission_schema(sql: &str, violations: &mut Vec<Violation>) -> ExtractedSchema {
    let tokens = lex_sql(sql, 1);
    let mut extracted = ExtractedSchema::default();
    let mut skipped_grant_blocks = 0_usize;
    for stmt in split_statements(&tokens) {
        if let DoBlockParse::Parsed(block) = parse_do_block(stmt) {
            let body = &block.body_tokens;
            let is_migration_grant_block = body.iter().any(|t| t.is_word("foreach"))
                && body.iter().any(|t| t.is_word("execute"))
                && body.iter().any(|t| t.is_word("spawn_login_role"));
            if is_migration_grant_block {
                skipped_grant_blocks += 1;
                continue;
            }
        }
        process_statement_stream(stmt, true, &mut extracted, violations);
    }
    if skipped_grant_blocks != 1 {
        violations.push(Violation::UnparseableRoutine {
            kind: "do",
            name: "ADMISSION-GRANT-BLOCK".to_string(),
            line: 1,
            reason: format!(
                "expected exactly one migration-time grant DO block to skip, found {skipped_grant_blocks}"
            ),
        });
    }
    extracted
}

fn check_admission_mutators(extracted: &ExtractedSchema, violations: &mut Vec<Violation>) {
    for name in ADMISSION_MUTATING_FUNCTIONS {
        let Some(func) = extracted.functions.iter().find(|f| f.name == *name) else {
            violations.push(Violation::UnparseableRoutine {
                kind: "admission function",
                name: (*name).to_string(),
                line: 0,
                reason: "required mutating admission function is missing".to_string(),
            });
            continue;
        };
        let mut sink = Vec::new();
        let scan = scan_body_events(&func.name, &func.body_tokens, &mut sink);
        let l0 = scan.locks.first().copied().filter(|lock| {
            lock.tier == AdvisoryLockTier::L0SchemaMigrate
                && lock.strength == LockStrength::SharedBlocking
                && lock.scope == LockScope::Transaction
                && lock.cond_depth == 0
        });
        let Some(l0) = l0 else {
            violations.push(Violation::MissingMigrateSharedLock {
                function: func.name.clone(),
                line: func.line,
                reason: "mutating admission function must start with unconditional spawn_lock_migrate_shared()".to_string(),
            });
            continue;
        };
        if let Some(dml) = scan.dmls.first().filter(|dml| dml.token_idx < l0.token_idx) {
            violations.push(Violation::MigrateSharedLockAfterDml {
                function: func.name.clone(),
                l0_line: l0.line,
                dml_line: dml.line,
                dml: format!("{} {}", dml.kind, dml.table),
            });
        }
    }
}

fn audit_admission_sql(sql: &str) -> Result<AuditSummary, Vec<Violation>> {
    let mut violations = Vec::new();
    let retired_lock_hits = retired_lock_scan(sql, &mut violations);
    let extracted = extract_admission_schema(sql, &mut violations);
    check_admission_mutators(&extracted, &mut violations);
    audit_extracted(&extracted, violations, retired_lock_hits, false)
}

fn check_bootstrap_l0(extracted: &ExtractedSchema, violations: &mut Vec<Violation>) {
    let Some(first_table_off) = extracted.first_create_table_offset else {
        return;
    };
    let mut sink = Vec::new();
    let has_bootstrap_l0 = extracted
        .do_blocks
        .iter()
        .filter(|block| block.offset < first_table_off)
        .any(|block| {
            let scope = format!("DO@L{}", block.line);
            let scan = scan_body_events(&scope, &block.body_tokens, &mut sink);
            scan.locks.iter().any(|lock| {
                lock.tier == AdvisoryLockTier::L0SchemaMigrate
                    && lock.strength == LockStrength::ExclusiveBlocking
                    && lock.scope == LockScope::Transaction
                    && lock.cond_depth == 0
            })
        });
    if !has_bootstrap_l0 {
        violations.push(Violation::MissingExclusiveBootstrapLock);
    }
}

fn wrap_with_valid_bootstrap(fn_sql: &str, events_default: bool) -> String {
    let default_clause = if events_default {
        "default pg_current_xact_id()"
    } else {
        ""
    };
    format!(
        "do $$ begin perform pg_advisory_xact_lock(1399957400, 1); end $$;\n\
         create table if not exists spawn_events (id bigint, commit_xid xid8 not null {default_clause});\n\
         {fn_sql}"
    )
}

#[test]
fn schema_sql_satisfies_four_tier_lock_order_and_xid8_watermark_invariants() {
    let summary = match audit_schema_sql(SCHEMA_SQL) {
        Ok(summary) => summary,
        Err(violations) => {
            let report = violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n  ");
            panic!(
                "schema.sql violated {} lock-order / xid8 invariant(s):\n  {report}",
                violations.len()
            );
        }
    };

    assert!(
        summary.total_functions >= 120,
        "expected >= 120 spawn_* functions in schema.sql, parsed {}",
        summary.total_functions
    );
    assert!(
        summary.trigger_functions >= 5,
        "expected >= 5 trigger functions, parsed {}",
        summary.trigger_functions
    );
    assert!(
        summary.dml_functions >= 35,
        "expected >= 35 DML functions in schema.sql, parsed {}",
        summary.dml_functions
    );
    assert_eq!(summary.retired_lock_hits, 0);
    assert_eq!(summary.spawn_events_writers, vec!["spawn_append_trusted"]);
}

#[test]
fn admission_sql_audits_mutating_functions_lock_order_and_grant_block() {
    let summary = match audit_admission_sql(ADMISSION_SQL) {
        Ok(summary) => summary,
        Err(violations) => {
            let report = violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n  ");
            panic!(
                "admission.sql violated {} lock-order invariant(s):\n  {report}",
                violations.len()
            );
        }
    };
    assert!(
        summary.total_functions > ADMISSION_MUTATING_FUNCTIONS.len(),
        "expected every mutating admission function plus read-only summary, parsed {}",
        summary.total_functions
    );
    assert!(
        summary.dml_functions >= 14,
        "expected >= 14 DML admission functions, parsed {}",
        summary.dml_functions
    );
    assert_eq!(summary.retired_lock_hits, 0);
    assert_eq!(
        summary.do_blocks, 0,
        "only the migration-time grant DO block may be skipped"
    );
}

#[test]
fn mutation_rejects_missing_l0_for_insert_update_and_delete() {
    for (stmt, expected_reason) in [
        (
            "insert into mission_tasks (id) values (1);",
            "performs INSERT mission_tasks",
        ),
        (
            "update mission_tasks set state = 'done' where id = $1;",
            "performs UPDATE mission_tasks",
        ),
        (
            "delete from mission_tasks where id = $1;",
            "performs DELETE mission_tasks",
        ),
    ] {
        let sql = wrap_with_valid_bootstrap(
            &format!(
                "create or replace function spawn_bad_writer() returns void language plpgsql as $$\n\
                 begin\n\
                     {stmt}\n\
                 end $$;"
            ),
            true,
        );
        let errors = audit_schema_sql(&sql).expect_err("missing L0 before DML must fail");
        assert!(
            errors.iter().any(|err| matches!(
                err,
                Violation::MissingMigrateSharedLock { function, reason, .. }
                if function == "spawn_bad_writer" && reason == expected_reason
            )),
            "expected MissingMigrateSharedLock({expected_reason}), got {errors:?}"
        );
    }
}

#[test]
fn mutation_rejects_missing_l0_before_l2_and_l3_locks() {
    for lock_call in [
        "perform pg_advisory_xact_lock(1399957402, 0);",
        "perform pg_advisory_xact_lock(1399957401, hashtext('s'));",
    ] {
        let sql = wrap_with_valid_bootstrap(
            &format!(
                "create or replace function spawn_bad_lock_only() returns void language plpgsql as $$\n\
                 begin\n\
                     {lock_call}\n\
                 end $$;"
            ),
            true,
        );
        let errors = audit_schema_sql(&sql).expect_err("L2/L3 without L0 must fail");
        assert!(
            errors.iter().any(|err| matches!(
                err,
                Violation::MissingMigrateSharedLock { function, .. }
                if function == "spawn_bad_lock_only"
            )),
            "expected MissingMigrateSharedLock for `{lock_call}`, got {errors:?}"
        );
    }
}

#[test]
fn mutation_rejects_l0_after_dml_and_l0_after_inner_lock() {
    let dml_first = wrap_with_valid_bootstrap(
        "create or replace function spawn_l0_after_dml() returns void language plpgsql as $$\n\
         begin\n\
             update mission_tasks set state = 'done';\n\
             perform spawn_lock_migrate_shared();\n\
         end $$;",
        true,
    );
    let err_dml = audit_schema_sql(&dml_first).expect_err("L0 after DML must fail");
    assert!(
        err_dml.iter().any(|err| matches!(
            err,
            Violation::MigrateSharedLockAfterDml { function, dml, .. }
            if function == "spawn_l0_after_dml" && dml == "UPDATE mission_tasks"
        )),
        "expected MigrateSharedLockAfterDml, got {err_dml:?}"
    );

    let l2_first = wrap_with_valid_bootstrap(
        "create or replace function spawn_l0_after_l2() returns void language plpgsql as $$\n\
         begin\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
             perform spawn_lock_migrate_shared();\n\
         end $$;",
        true,
    );
    let err_l2 = audit_schema_sql(&l2_first).expect_err("L0 after L2 must fail");
    assert!(
        err_l2.iter().any(|err| matches!(
            err,
            Violation::MigrateSharedLockAfterInnerLock {
                function,
                lock: AdvisoryLockTier::L2Control,
                ..
            } if function == "spawn_l0_after_l2"
        )),
        "expected MigrateSharedLockAfterInnerLock, got {err_l2:?}"
    );
}

#[test]
fn mutation_rejects_l3_before_l2_and_l1_after_l0_inversions() {
    let l3_before_l2 = wrap_with_valid_bootstrap(
        "create or replace function spawn_l3_before_l2() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957401, hashtext('s'));\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&l3_before_l2).expect_err("L3 -> L2 inversion must fail");
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::InvalidLockOrder {
                scope,
                prev: AdvisoryLockTier::L3Session,
                next: AdvisoryLockTier::L2Control,
                ..
            } if scope == "spawn_l3_before_l2"
        )),
        "expected L3 -> L2 InvalidLockOrder, got {errs:?}"
    );

    let l1_after_l0 = wrap_with_valid_bootstrap(
        "create or replace function spawn_l1_after_l0() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957337);\n\
         end $$;",
        true,
    );
    let errs_l1 = audit_schema_sql(&l1_after_l0).expect_err("L0 -> L1 inversion must fail");
    assert!(
        errs_l1.iter().any(|err| matches!(
            err,
            Violation::InvalidLockOrder {
                scope,
                prev: AdvisoryLockTier::L0SchemaMigrate,
                next: AdvisoryLockTier::L1LandingHold,
                ..
            } if scope == "spawn_l1_after_l0"
        )),
        "expected L0 -> L1 InvalidLockOrder, got {errs_l1:?}"
    );
}

/// The node-name lock (AR-5C) sits in L2: after L0 and the control lock,
/// before L3; taken before the control lock, or with no L0 before it, is
/// refused. In `schema.sql` exactly the three functions that change what
/// a name may hold take it: an enrollment, a drain/undrain/revoke, and an
/// attended job's enqueue.
#[test]
fn mutation_orders_the_node_name_lock_after_control_and_before_l3() {
    let ordered = wrap_with_valid_bootstrap(
        "create or replace function spawn_name_ordered() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
             perform pg_advisory_xact_lock(1399957403, hashtext('mac24'));\n\
             perform pg_advisory_xact_lock(1399957401, hashtext('s'));\n\
         end $$;",
        true,
    );
    assert!(
        audit_schema_sql(&ordered).is_ok(),
        "L0 -> L2 -> name -> L3: {:?}",
        audit_schema_sql(&ordered).err()
    );

    let inverted = wrap_with_valid_bootstrap(
        "create or replace function spawn_name_before_control() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957403, hashtext('mac24'));\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&inverted).expect_err("name -> L2 control must fail");
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::InvalidLockOrder {
                scope,
                prev: AdvisoryLockTier::L2NodeName,
                next: AdvisoryLockTier::L2Control,
                ..
            } if scope == "spawn_name_before_control"
        )),
        "expected name -> L2 InvalidLockOrder, got {errs:?}"
    );

    let without_l0 = wrap_with_valid_bootstrap(
        "create or replace function spawn_name_without_l0() returns void language plpgsql as $$\n\
         begin\n\
             perform pg_advisory_xact_lock(1399957403, hashtext('mac24'));\n\
         end $$;",
        true,
    );
    assert!(
        audit_schema_sql(&without_l0).is_err(),
        "the name lock with no L0 before it must fail"
    );

    let mut takers: Vec<&str> = SCHEMA_SQL
        .split("create or replace function ")
        .skip(1)
        .filter(|function| {
            function
                .split("$$;")
                .next()
                .is_some_and(|body| body.contains("pg_advisory_xact_lock(1399957403,"))
        })
        .filter_map(|function| function.split('(').next())
        .collect();
    takers.sort_unstable();
    assert_eq!(
        takers,
        [
            "spawn_node_admin",
            "spawn_node_enroll_token",
            "spawn_remote_job_enqueue"
        ]
    );
}

/// The session admission lock (AR-5C) sits in L2: after L0 and the control
/// lock, before the node-name lock and L3; taken before the control lock,
/// after the name lock or L3, or with no L0 before it, is refused.
#[test]
fn mutation_orders_the_session_admission_lock_after_control_and_before_l3() {
    let ordered = wrap_with_valid_bootstrap(
        "create or replace function spawn_admission_ordered() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
             perform pg_advisory_xact_lock(1399957404, hashtext('s'));\n\
             perform pg_advisory_xact_lock(1399957403, hashtext('mac24'));\n\
             perform pg_advisory_xact_lock(1399957401, hashtext('s'));\n\
         end $$;",
        true,
    );
    assert!(
        audit_schema_sql(&ordered).is_ok(),
        "L0 -> L2 -> admission -> name -> L3: {:?}",
        audit_schema_sql(&ordered).err()
    );

    let before_control = wrap_with_valid_bootstrap(
        "create or replace function spawn_admission_before_control() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957404, hashtext('s'));\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&before_control).expect_err("admission -> L2 control must fail");
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::InvalidLockOrder {
                scope,
                prev: AdvisoryLockTier::L2SessionAdmission,
                next: AdvisoryLockTier::L2Control,
                ..
            } if scope == "spawn_admission_before_control"
        )),
        "expected admission -> L2 InvalidLockOrder, got {errs:?}"
    );

    let after_l3 = wrap_with_valid_bootstrap(
        "create or replace function spawn_admission_after_l3() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957401, hashtext('s'));\n\
             perform pg_advisory_xact_lock(1399957404, hashtext('s'));\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&after_l3).expect_err("L3 -> admission must fail");
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::InvalidLockOrder {
                scope,
                prev: AdvisoryLockTier::L3Session,
                next: AdvisoryLockTier::L2SessionAdmission,
                ..
            } if scope == "spawn_admission_after_l3"
        )),
        "expected L3 -> admission InvalidLockOrder, got {errs:?}"
    );

    let after_name = wrap_with_valid_bootstrap(
        "create or replace function spawn_admission_after_name() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957403, hashtext('mac24'));\n\
             perform pg_advisory_xact_lock(1399957404, hashtext('s'));\n\
         end $$;",
        true,
    );
    assert!(
        audit_schema_sql(&after_name).is_err(),
        "the name lock -> admission must fail"
    );

    let without_l0 = wrap_with_valid_bootstrap(
        "create or replace function spawn_admission_without_l0() returns void language plpgsql as $$\n\
         begin\n\
             perform pg_advisory_xact_lock(1399957404, hashtext('s'));\n\
         end $$;",
        true,
    );
    assert!(
        audit_schema_sql(&without_l0).is_err(),
        "the admission lock with no L0 before it must fail"
    );
}

/// In `schema.sql` exactly the functions that admit work into a session,
/// or record work admitted into it, take its admission lock (AR-5C): a
/// delivery to a node, a local delivery's command and its record, any
/// other command into it, and the commit of a node's returned work (whose
/// checkpoint a local delivery to the agent's session must follow).
#[test]
fn only_what_admits_work_into_a_session_takes_its_admission_lock() {
    let mut takers: Vec<&str> = SCHEMA_SQL
        .split("create or replace function ")
        .skip(1)
        .filter(|function| {
            function
                .split("$$;")
                .next()
                .is_some_and(|body| body.contains("pg_advisory_xact_lock(1399957404,"))
        })
        .filter_map(|function| function.split('(').next())
        .collect();
    takers.sort_unstable();
    assert_eq!(
        takers,
        [
            "spawn_session_local_submit",
            "spawn_task_delivered",
            "spawn_task_delivered_remote",
            "spawn_task_delivery_submit",
            "spawn_task_remote_return_held"
        ]
    );
}

#[test]
fn mutation_rejects_retired_global_lock_1399957335() {
    let retired = wrap_with_valid_bootstrap(
        "create or replace function spawn_uses_retired() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957335);\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&retired).expect_err("retired lock 1399957335 must fail");
    assert!(
        errs.iter()
            .any(|err| matches!(err, Violation::RetiredGlobalLock { .. })),
        "expected RetiredGlobalLock, got {errs:?}"
    );
}

#[test]
fn mutation_rejects_spawn_events_insert_without_blocking_l3_lock() {
    let no_l3 = wrap_with_valid_bootstrap(
        "create or replace function spawn_unprotected_append() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&no_l3).expect_err("spawn_events insert without L3 must fail");
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::SpawnEventsInsertWithoutL3Lock { function, .. }
            if function == "spawn_unprotected_append"
        )),
        "expected SpawnEventsInsertWithoutL3Lock, got {errs:?}"
    );

    let try_only_l3 = wrap_with_valid_bootstrap(
        "create or replace function spawn_try_only_append() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_try_advisory_xact_lock(1399957401, hashtext('s'));\n\
             insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
         end $$;",
        true,
    );
    let try_errs = audit_schema_sql(&try_only_l3)
        .expect_err("try-only L3 before spawn_events insert must fail");
    assert!(
        try_errs.iter().any(|err| matches!(
            err,
            Violation::SpawnEventsInsertWithoutL3Lock { function, .. }
            if function == "spawn_try_only_append"
        )),
        "expected SpawnEventsInsertWithoutL3Lock for try-only L3, got {try_errs:?}"
    );
}

#[test]
fn mutation_rejects_spawn_events_insert_without_valid_commit_xid() {
    let forged_xid = wrap_with_valid_bootstrap(
        "create or replace function spawn_bad_xid_writer() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957401, hashtext('s'));\n\
             insert into spawn_events (id, commit_xid) values (1, '3'::xid8);\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&forged_xid).expect_err("forged commit_xid must fail");
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::SpawnEventsInsertWithoutCommitXid { function, .. }
            if function == "spawn_bad_xid_writer"
        )),
        "expected SpawnEventsInsertWithoutCommitXid for forged xid, got {errs:?}"
    );

    let omitted_no_default = wrap_with_valid_bootstrap(
        "create or replace function spawn_omitted_xid_writer() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957401, hashtext('s'));\n\
             insert into spawn_events (id) values (1);\n\
         end $$;",
        false,
    );
    let omitted_errs = audit_schema_sql(&omitted_no_default)
        .expect_err("omitted commit_xid without default must fail");
    assert!(
        omitted_errs.iter().any(|err| matches!(
            err,
            Violation::SpawnEventsInsertWithoutCommitXid { function, .. }
            if function == "spawn_omitted_xid_writer"
        )),
        "expected SpawnEventsInsertWithoutCommitXid for missing default, got {omitted_errs:?}"
    );

    let omitted_with_default = wrap_with_valid_bootstrap(
        "create or replace function spawn_default_xid_writer() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957401, hashtext('s'));\n\
             insert into spawn_events (id) values (1);\n\
         end $$;",
        true,
    );
    audit_schema_sql(&omitted_with_default)
        .expect("omitted commit_xid allowed when table defines default pg_current_xact_id()");
}

#[test]
fn mutation_rejects_conditional_l0_and_unknown_advisory_locks() {
    let conditional_l0 = wrap_with_valid_bootstrap(
        "create or replace function spawn_cond_l0(p_flag boolean) returns void language plpgsql as $$\n\
         begin\n\
             if p_flag then\n\
                 perform spawn_lock_migrate_shared();\n\
             end if;\n\
             delete from mission_tasks where id = 1;\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&conditional_l0).expect_err("conditional L0 must fail");
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::ConditionalMigrateSharedLock { function, .. }
            if function == "spawn_cond_l0"
        )),
        "expected ConditionalMigrateSharedLock, got {errs:?}"
    );

    let unknown_lock = wrap_with_valid_bootstrap(
        "create or replace function spawn_unknown_lock() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(999999999);\n\
         end $$;",
        true,
    );
    let unknown_errs = audit_schema_sql(&unknown_lock).expect_err("unknown lock must fail");
    assert!(
        unknown_errs.iter().any(|err| matches!(
            err,
            Violation::UnknownAdvisoryLock { scope, .. }
            if scope == "spawn_unknown_lock"
        )),
        "expected UnknownAdvisoryLock, got {unknown_errs:?}"
    );
}

#[test]
fn mutation_accepts_valid_hierarchy_and_ignores_comments_strings_for_update_and_do_update() {
    let valid_sql = wrap_with_valid_bootstrap(
        "create or replace function spawn_valid_full(p_id bigint, p_s text) returns void language plpgsql as $$\n\
         declare\n\
             v_note text := 'insert into spawn_events values (1); update mission_tasks set state = ''x'';';\n\
         begin\n\
             -- insert into mission_tasks values (1); pg_advisory_xact_lock(999999999);\n\
             if exists (select 1 from mission_tasks where case when id = $1 then true else false end) then\n\
                 raise notice 'checked %', v_note;\n\
             end if;\n\
             perform pg_advisory_lock(1399957337);\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
             perform pg_advisory_xact_lock(1399957401, hashtext(p_s));\n\
             select id from mission_tasks where id = $1 for update;\n\
             insert into mission_tasks (id) values ($1) on conflict (id) do update set id = excluded.id;\n\
             perform pg_advisory_unlock(1399957337);\n\
         end $$;",
        true,
    );
    let summary = audit_schema_sql(&valid_sql).expect("valid L1->L0->L2->L3 SQL should pass");
    assert_eq!(summary.total_functions, 1);
    assert_eq!(summary.dml_functions, 1);
}

#[test]
fn mutation_rejects_subdomain_leaf_mixing_and_missing_bootstrap_l0() {
    let mixed_leaf = wrap_with_valid_bootstrap(
        "create or replace function spawn_mixed_leaf() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957341);\n\
             perform pg_advisory_xact_lock(1399957401, hashtext('s'));\n\
         end $$;",
        true,
    );
    let mix_errs = audit_schema_sql(&mixed_leaf).expect_err("CostLeaf -> L3 must fail");
    assert!(
        mix_errs.iter().any(|err| matches!(
            err,
            Violation::InvalidLockOrder {
                scope,
                prev: AdvisoryLockTier::L2CostFold,
                next: AdvisoryLockTier::L3Session,
                ..
            } if scope == "spawn_mixed_leaf"
        )),
        "expected CostLeaf -> L3 InvalidLockOrder, got {mix_errs:?}"
    );

    let no_bootstrap = "create table if not exists spawn_events (id bigint, commit_xid xid8 not null default pg_current_xact_id());\n\
         create or replace function spawn_ok_fn() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             delete from mission_tasks where id = 1;\n\
         end $$;";
    let boot_errs = audit_schema_sql(no_bootstrap).expect_err("missing bootstrap L0 must fail");
    assert!(
        boot_errs
            .iter()
            .any(|err| matches!(err, Violation::MissingExclusiveBootstrapLock)),
        "expected MissingExclusiveBootstrapLock, got {boot_errs:?}"
    );
}

#[test]
fn mutation_rejects_if_exists_if_not_exists_conditional_l0_and_underflow() {
    let cases = [
        (
            "if_exists_l0",
            "create or replace function spawn_b1_if_exists() returns void language plpgsql as $$\n\
             begin\n\
                 if exists (select 1 from mission_tasks) then\n\
                     perform spawn_lock_migrate_shared();\n\
                 end if;\n\
                 delete from mission_tasks where id = 1;\n\
             end $$;",
        ),
        (
            "if_not_exists_l0",
            "create or replace function spawn_b1_if_not_exists() returns void language plpgsql as $$\n\
             begin\n\
                 if not exists (select 1 from mission_tasks) then\n\
                     perform spawn_lock_migrate_shared();\n\
                 end if;\n\
                 delete from mission_tasks where id = 1;\n\
             end $$;",
        ),
        (
            "nested_if_exists_underflow_evasion",
            "create or replace function spawn_b1_nested(p_flag boolean) returns void language plpgsql as $$\n\
             begin\n\
                 if p_flag then\n\
                     if exists (select 1 from mission_tasks) then\n\
                         null;\n\
                     end if;\n\
                     perform spawn_lock_migrate_shared();\n\
                 end if;\n\
                 delete from mission_tasks where id = 1;\n\
             end $$;",
        ),
    ];

    for (name, fn_sql) in cases {
        let sql = wrap_with_valid_bootstrap(fn_sql, true);
        let errs = audit_schema_sql(&sql).expect_err(&format!("{name} must fail"));
        assert!(
            errs.iter()
                .any(|err| matches!(err, Violation::ConditionalMigrateSharedLock { .. })),
            "{name}: expected ConditionalMigrateSharedLock, got {errs:?}"
        );
    }

    let underflow = wrap_with_valid_bootstrap(
        "create or replace function spawn_b1_underflow() returns void language plpgsql as $$\n\
         begin\n\
             end if;\n\
             perform spawn_lock_migrate_shared();\n\
             delete from mission_tasks where id = 1;\n\
         end $$;",
        true,
    );
    let underflow_errs =
        audit_schema_sql(&underflow).expect_err("control-flow underflow must fail");
    assert!(
        underflow_errs
            .iter()
            .any(|err| matches!(err, Violation::UnbalancedControlFlow { .. })),
        "expected UnbalancedControlFlow, got {underflow_errs:?}"
    );
}

#[test]
fn mutation_rejects_case_loop_while_and_exception_conditional_l0() {
    let cases = [
        (
            "case_stmt_l0",
            "create or replace function spawn_b2_case(p_x integer) returns void language plpgsql as $$\n\
             begin\n\
                 case p_x\n\
                 when 1 then\n\
                     perform spawn_lock_migrate_shared();\n\
                 else\n\
                     null;\n\
                 end case;\n\
                 delete from mission_tasks where id = 1;\n\
             end $$;",
        ),
        (
            "while_loop_l0",
            "create or replace function spawn_b2_while(p_flag boolean) returns void language plpgsql as $$\n\
             begin\n\
                 while p_flag loop\n\
                     perform spawn_lock_migrate_shared();\n\
                     exit;\n\
                 end loop;\n\
                 update mission_tasks set state = 'done';\n\
             end $$;",
        ),
        (
            "for_loop_l0",
            "create or replace function spawn_b2_for() returns void language plpgsql as $$\n\
             declare v_i integer;\n\
             begin\n\
                 for v_i in 1..1 loop\n\
                     perform spawn_lock_migrate_shared();\n\
                 end loop;\n\
                 insert into mission_tasks (id) values (1);\n\
             end $$;",
        ),
        (
            "exception_handler_l0",
            "create or replace function spawn_b2_exception() returns void language plpgsql as $$\n\
             begin\n\
                 select 1;\n\
             exception when others then\n\
                 perform spawn_lock_migrate_shared();\n\
                 delete from mission_tasks where id = 1;\n\
             end $$;",
        ),
    ];

    for (name, fn_sql) in cases {
        let sql = wrap_with_valid_bootstrap(fn_sql, true);
        let errs = audit_schema_sql(&sql).expect_err(&format!("{name} must fail"));
        assert!(
            errs.iter()
                .any(|err| matches!(err, Violation::ConditionalMigrateSharedLock { .. })),
            "{name}: expected ConditionalMigrateSharedLock, got {errs:?}"
        );
    }
}

#[test]
fn mutation_rejects_conditional_l3_before_spawn_events_insert_and_accepts_trylock_fallback() {
    let conditional_l3 = wrap_with_valid_bootstrap(
        "create or replace function spawn_b3_cond_l3(p_flag boolean) returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             if p_flag then\n\
                 perform pg_advisory_xact_lock(1399957401, 1);\n\
             end if;\n\
             insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
         end $$;",
        true,
    );
    let cond_errs = audit_schema_sql(&conditional_l3).expect_err("conditional L3 must fail");
    assert!(
        cond_errs.iter().any(|err| matches!(
            err,
            Violation::SpawnEventsInsertWithoutL3Lock { function, .. }
            if function == "spawn_b3_cond_l3"
        )),
        "expected SpawnEventsInsertWithoutL3Lock, got {cond_errs:?}"
    );

    let extra_clause = wrap_with_valid_bootstrap(
        "create or replace function spawn_b3_extra_cond(p_session text, p_ok boolean) returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             if not pg_try_advisory_xact_lock(1399957401, hashtext(p_session)) and p_ok then\n\
                 perform pg_advisory_xact_lock(1399957401, hashtext(p_session));\n\
             end if;\n\
             insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
         end $$;",
        true,
    );
    let extra_errs =
        audit_schema_sql(&extra_clause).expect_err("compound try-lock guard must fail");
    assert!(
        extra_errs
            .iter()
            .any(|err| matches!(err, Violation::SpawnEventsInsertWithoutL3Lock { .. })),
        "expected SpawnEventsInsertWithoutL3Lock for compound guard, got {extra_errs:?}"
    );

    let key_mismatch = wrap_with_valid_bootstrap(
        "create or replace function spawn_b3_mismatch(p_session text) returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             if not pg_try_advisory_xact_lock(1399957401, hashtext(p_session)) then\n\
                 perform pg_advisory_xact_lock(1399957401, 42);\n\
             end if;\n\
             insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
         end $$;",
        true,
    );
    let mismatch_errs = audit_schema_sql(&key_mismatch).expect_err("mismatched L3 keys must fail");
    assert!(
        mismatch_errs
            .iter()
            .any(|err| matches!(err, Violation::SpawnEventsInsertWithoutL3Lock { .. })),
        "expected SpawnEventsInsertWithoutL3Lock for key mismatch, got {mismatch_errs:?}"
    );

    let valid_fallback = wrap_with_valid_bootstrap(
        "create or replace function spawn_b3_valid_fallback(p_session text, p_dup boolean) returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             if not pg_try_advisory_xact_lock(1399957401, hashtext(p_session)) then\n\
                 if p_dup then\n\
                     return;\n\
                 end if;\n\
                 perform pg_advisory_xact_lock(1399957401, hashtext(p_session));\n\
             end if;\n\
             insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
         end $$;",
        true,
    );
    let ok = audit_schema_sql(&valid_fallback).expect("exact L3 try-lock fallback should pass");
    assert_eq!(ok.spawn_events_writers, vec!["spawn_b3_valid_fallback"]);
}

#[test]
fn mutation_audits_non_spawn_prefixed_functions_and_tracks_writers() {
    let bypass_attempt = wrap_with_valid_bootstrap(
        "create or replace function helper_writer() returns void language plpgsql as $$\n\
         begin\n\
             insert into spawn_events (id, commit_xid) values (1, '3'::xid8);\n\
         end $$;",
        true,
    );
    let errs = audit_schema_sql(&bypass_attempt).expect_err("non-spawn_ writer must be audited");
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::MissingMigrateSharedLock { function, .. } if function == "helper_writer"
        )),
        "expected MissingMigrateSharedLock for helper_writer, got {errs:?}"
    );
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::SpawnEventsInsertWithoutL3Lock { function, .. } if function == "helper_writer"
        )),
        "expected SpawnEventsInsertWithoutL3Lock for helper_writer, got {errs:?}"
    );
    assert!(
        errs.iter().any(|err| matches!(
            err,
            Violation::SpawnEventsInsertWithoutCommitXid { function, .. } if function == "helper_writer"
        )),
        "expected SpawnEventsInsertWithoutCommitXid for helper_writer, got {errs:?}"
    );

    let tracked_ok = wrap_with_valid_bootstrap(
        "create or replace function helper_writer_ok() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform pg_advisory_xact_lock(1399957401, 7);\n\
             insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
         end $$;",
        true,
    );
    let ok = audit_schema_sql(&tracked_ok).expect("compliant non-spawn function should pass");
    assert_eq!(ok.spawn_events_writers, vec!["helper_writer_ok"]);
}

#[test]
fn mutation_rejects_dynamic_execute_dml_or_locks_and_truncate_or_merge_without_l0() {
    let dynamic_cases = [
        (
            "exec_delete",
            "create or replace function spawn_exec_del() returns void language plpgsql as $$\n\
             begin\n\
                 execute 'delete from mission_tasks where id = 1';\n\
             end $$;",
        ),
        (
            "exec_lock",
            "create or replace function spawn_exec_lock() returns void language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 execute 'select pg_advisory_xact_lock(999999999)';\n\
             end $$;",
        ),
        (
            "exec_spawn_events",
            "create or replace function spawn_exec_events() returns void language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 execute 'insert into spawn_events (id) values (1)';\n\
             end $$;",
        ),
        (
            "exec_opaque_var",
            "create or replace function spawn_exec_var(p_sql text) returns void language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 execute p_sql;\n\
             end $$;",
        ),
    ];

    for (name, fn_sql) in dynamic_cases {
        let sql = wrap_with_valid_bootstrap(fn_sql, true);
        let errs = audit_schema_sql(&sql).expect_err(&format!("{name} must fail"));
        assert!(
            errs.iter()
                .any(|err| matches!(err, Violation::ForbiddenDynamicSql { .. })),
            "{name}: expected ForbiddenDynamicSql, got {errs:?}"
        );
    }

    let truncate_no_l0 = wrap_with_valid_bootstrap(
        "create or replace function spawn_trunc_no_l0() returns void language plpgsql as $$\n\
         begin\n\
             truncate table mission_tasks;\n\
         end $$;",
        true,
    );
    let trunc_errs = audit_schema_sql(&truncate_no_l0).expect_err("TRUNCATE without L0 must fail");
    assert!(
        trunc_errs.iter().any(|err| matches!(
            err,
            Violation::MissingMigrateSharedLock { function, .. } if function == "spawn_trunc_no_l0"
        )),
        "expected MissingMigrateSharedLock for TRUNCATE, got {trunc_errs:?}"
    );

    let merge_no_l0 = wrap_with_valid_bootstrap(
        "create or replace function spawn_merge_no_l0() returns void language plpgsql as $$\n\
         begin\n\
             merge into mission_tasks t using mission_tasks s on t.id = s.id when not matched then insert (id) values (s.id);\n\
         end $$;",
        true,
    );
    let merge_errs = audit_schema_sql(&merge_no_l0).expect_err("MERGE without L0 must fail");
    assert!(
        merge_errs.iter().any(|err| matches!(
            err,
            Violation::MissingMigrateSharedLock { function, .. } if function == "spawn_merge_no_l0"
        )),
        "expected MissingMigrateSharedLock for MERGE, got {merge_errs:?}"
    );
}

#[test]
fn mutation_enforces_lock_order_and_retired_lock_on_trigger_functions() {
    let valid_trigger = wrap_with_valid_bootstrap(
        "create or replace function spawn_trig_ok() returns trigger language plpgsql as $$\n\
         begin\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
             perform pg_advisory_xact_lock(1399957401, 1);\n\
             insert into mission_tasks (id) values (1);\n\
             return new;\n\
         end $$;",
        true,
    );
    let ok = audit_schema_sql(&valid_trigger).expect("valid trigger exempt from L0 should pass");
    assert_eq!(ok.trigger_functions, 1);

    let bad_order_trigger = wrap_with_valid_bootstrap(
        "create or replace function spawn_trig_bad_order() returns trigger language plpgsql as $$\n\
         begin\n\
             perform pg_advisory_xact_lock(1399957401, 1);\n\
             perform pg_advisory_xact_lock(1399957402, 0);\n\
             return new;\n\
         end $$;",
        true,
    );
    let order_errs =
        audit_schema_sql(&bad_order_trigger).expect_err("trigger L3->L2 inversion must fail");
    assert!(
        order_errs.iter().any(|err| matches!(
            err,
            Violation::InvalidLockOrder {
                scope,
                prev: AdvisoryLockTier::L3Session,
                next: AdvisoryLockTier::L2Control,
                ..
            } if scope == "spawn_trig_bad_order"
        )),
        "expected InvalidLockOrder on trigger, got {order_errs:?}"
    );

    let retired_trigger = wrap_with_valid_bootstrap(
        "create or replace function spawn_trig_retired() returns trigger language plpgsql as $$\n\
         begin\n\
             perform pg_advisory_xact_lock(1399957335);\n\
             return new;\n\
         end $$;",
        true,
    );
    let ret_errs = audit_schema_sql(&retired_trigger).expect_err("trigger retired lock must fail");
    assert!(
        ret_errs
            .iter()
            .any(|err| matches!(err, Violation::RetiredGlobalLock { .. })),
        "expected RetiredGlobalLock on trigger, got {ret_errs:?}"
    );
}

#[test]
fn mutation_rejects_non_statement_start_and_concatenated_dynamic_execute() {
    let cases = [
        (
            "return_query_execute",
            "create or replace function spawn_r3_ret_exec() returns setof bigint language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 return query execute 'delete from mission_tasks returning id';\n\
             end $$;",
        ),
        (
            "for_in_execute",
            "create or replace function spawn_r3_for_exec() returns void language plpgsql as $$\n\
             declare v_r record;\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 for v_r in execute 'select pg_advisory_xact_lock(42)' loop null; end loop;\n\
             end $$;",
        ),
        (
            "open_for_execute",
            "create or replace function spawn_r3_open_exec() returns void language plpgsql as $$\n\
             declare v_c refcursor;\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 open v_c for execute 'insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id())';\n\
             end $$;",
        ),
        (
            "concat_execute",
            "create or replace function spawn_r3_concat_exec(p_tbl text) returns void language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 execute 'select count(*) from ' || p_tbl;\n\
             end $$;",
        ),
        (
            "var_using_execute",
            "create or replace function spawn_r3_using_exec(p_sql text) returns void language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 execute p_sql using 'harmless';\n\
             end $$;",
        ),
    ];

    for (name, fn_sql) in cases {
        let sql = wrap_with_valid_bootstrap(fn_sql, true);
        let errs = audit_schema_sql(&sql).expect_err(&format!("{name} must fail"));
        assert!(
            errs.iter()
                .any(|err| matches!(err, Violation::ForbiddenDynamicSql { .. })),
            "{name}: expected ForbiddenDynamicSql, got {errs:?}"
        );
    }

    let safe_loop = wrap_with_valid_bootstrap(
        "create or replace function spawn_r3_safe_for_exec() returns void language plpgsql as $$\n\
         declare v_r record;\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             for v_r in execute 'select 1 as x' loop null; end loop;\n\
         end $$;",
        true,
    );
    audit_schema_sql(&safe_loop).expect("safe FOR ... IN EXECUTE ... LOOP should stay balanced");
}

#[test]
fn mutation_rejects_locks_rolled_back_by_exception_subtransactions() {
    let l0_before_after_end = wrap_with_valid_bootstrap(
        "create or replace function spawn_r3_exc_l0_after() returns void language plpgsql as $$\n\
         begin\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 perform helper_might_fail();\n\
             exception when others then null;\n\
             end;\n\
             delete from mission_tasks where id = 1;\n\
         end $$;",
        true,
    );
    let after_end_errs =
        audit_schema_sql(&l0_before_after_end).expect_err("subtxn-rolled-back L0 must fail");
    assert!(
        after_end_errs
            .iter()
            .any(|e| matches!(e, Violation::ConditionalMigrateSharedLock { .. })),
        "expected ConditionalMigrateSharedLock, got {after_end_errs:?}"
    );

    let l0_same_block_exc_dml = wrap_with_valid_bootstrap(
        "create or replace function spawn_r3_exc_l0_handler() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             perform helper_might_fail();\n\
         exception when others then\n\
             delete from mission_tasks where id = 1;\n\
         end $$;",
        true,
    );
    let handler_errs = audit_schema_sql(&l0_same_block_exc_dml)
        .expect_err("L0 rolled back before EXCEPTION DML handler must fail");
    assert!(
        handler_errs
            .iter()
            .any(|e| matches!(e, Violation::ConditionalMigrateSharedLock { .. })),
        "expected ConditionalMigrateSharedLock, got {handler_errs:?}"
    );

    for (name, l3_stmt) in [
        (
            "blocking_l3_in_exc_subtxn",
            "perform pg_advisory_xact_lock(1399957401, 1);",
        ),
        (
            "trylock_fallback_in_exc_subtxn",
            "if not pg_try_advisory_xact_lock(1399957401, 1) then perform pg_advisory_xact_lock(1399957401, 1); end if;",
        ),
    ] {
        let l3_subtxn = wrap_with_valid_bootstrap(
            &format!(
                "create or replace function spawn_r3_{name}() returns void language plpgsql as $$\n\
                 begin\n\
                     perform spawn_lock_migrate_shared();\n\
                     begin\n\
                         {l3_stmt}\n\
                         perform helper_might_fail();\n\
                     exception when others then null;\n\
                     end;\n\
                     insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
                 end $$;"
            ),
            true,
        );
        let subtxn_errs = audit_schema_sql(&l3_subtxn).expect_err(&format!("{name} must fail"));
        assert!(
            subtxn_errs
                .iter()
                .any(|e| matches!(e, Violation::SpawnEventsInsertWithoutL3Lock { .. })),
            "{name}: expected SpawnEventsInsertWithoutL3Lock, got {subtxn_errs:?}"
        );
    }

    let outer_l0_safe = wrap_with_valid_bootstrap(
        "create or replace function spawn_r3_outer_l0_safe() returns void language plpgsql as $$\n\
         begin\n\
             perform spawn_lock_migrate_shared();\n\
             begin perform helper_might_fail(); exception when others then null; end;\n\
             delete from mission_tasks where id = 1;\n\
         end $$;",
        true,
    );
    audit_schema_sql(&outer_l0_safe).expect("outer L0 before inner subtxn block should pass");
}

#[test]
fn mutation_fails_closed_on_procedures_and_non_dollar_quoted_routines() {
    let cases = [
        (
            "procedure",
            "evil_proc",
            "create or replace procedure evil_proc() language plpgsql as $$ begin delete from mission_tasks; end $$;",
        ),
        (
            "procedure",
            "guarded_proc",
            "create procedure guarded_proc() language plpgsql as $$ begin perform spawn_lock_migrate_shared(); delete from mission_tasks; end $$;",
        ),
        (
            "function",
            "evil_sq",
            "create function evil_sq() returns void language plpgsql as 'begin delete from mission_tasks; end';",
        ),
        (
            "do",
            "DO@L3",
            "do 'begin perform pg_advisory_xact_lock(999999999, 1); end';",
        ),
    ];

    for (expected_kind, expected_name, stmt_sql) in cases {
        let sql = wrap_with_valid_bootstrap(stmt_sql, true);
        let errs = audit_schema_sql(&sql).expect_err(&format!("{expected_name} must fail closed"));
        assert!(
            errs.iter().any(|err| matches!(
                err,
                Violation::UnparseableRoutine { kind, name, .. }
                if *kind == expected_kind && name == expected_name
            )),
            "expected UnparseableRoutine({expected_kind}, {expected_name}), got {errs:?}"
        );
    }
}

#[test]
fn mutation_rejects_session_level_and_shared_l3_locks_for_spawn_events() {
    let cases = [
        (
            "session_lock_unlock",
            "create or replace function spawn_r3_sess_l3() returns void language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 perform pg_advisory_lock(1399957401, 1);\n\
                 perform pg_advisory_unlock(1399957401, 1);\n\
                 insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
             end $$;",
        ),
        (
            "session_trylock_fallback_unlock",
            "create or replace function spawn_r3_sess_try_l3() returns void language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 if not pg_try_advisory_lock(1399957401, 1) then\n\
                     perform pg_advisory_lock(1399957401, 1);\n\
                 end if;\n\
                 perform pg_advisory_unlock(1399957401, 1);\n\
                 insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
             end $$;",
        ),
        (
            "xact_shared_l3",
            "create or replace function spawn_r3_shared_l3() returns void language plpgsql as $$\n\
             begin\n\
                 perform spawn_lock_migrate_shared();\n\
                 perform pg_advisory_xact_lock_shared(1399957401, 1);\n\
                 insert into spawn_events (id, commit_xid) values (1, pg_current_xact_id());\n\
             end $$;",
        ),
    ];

    for (name, fn_sql) in cases {
        let sql = wrap_with_valid_bootstrap(fn_sql, true);
        let errs = audit_schema_sql(&sql).expect_err(&format!("{name} must fail"));
        assert!(
            errs.iter()
                .any(|err| matches!(err, Violation::SpawnEventsInsertWithoutL3Lock { .. })),
            "{name}: expected SpawnEventsInsertWithoutL3Lock, got {errs:?}"
        );
    }
}

fn body_of(name: &str) -> &'static str {
    SCHEMA_SQL
        .split("create or replace function ")
        .skip(1)
        .find_map(|function| {
            function
                .split('(')
                .next()
                .filter(|candidate| *candidate == name)
                .map(|_| function.split("$$;").next().unwrap_or(""))
        })
        .unwrap_or_else(|| panic!("function {name} must exist in schema.sql"))
}

/// The shard topology gate uses one schema-scoped advisory lock: insert paths
/// (submit and the tagging trigger) take it shared; topology initialization and
/// retagging take it exclusive.
#[test]
fn bridge_shard_topology_lock_is_shared_on_insert_and_exclusive_on_retag() {
    for name in ["spawn_submit", "spawn_commands_tag_shard_fn"] {
        assert!(
            body_of(name)
                .contains("pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()))"),
            "{name} must take the shared shard topology lock"
        );
    }
    for name in ["spawn_claim_core", "spawn_register_bridge_shard"] {
        assert!(
            body_of(name).contains("pg_advisory_xact_lock(1399957405, hashtext(current_schema()))"),
            "{name} must take the exclusive shard topology lock"
        );
    }
}

/// Node gateway, recovery, and source-move writers acquire `session_control`
/// L3 before touching remote-job/node rows, D6 refs, or mission baseline lists.
#[test]
fn session_control_l3_precedes_node_rows_d6_refs_and_source_move_lists() {
    let l3 = "perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));";
    for name in [
        "spawn_node_gw_enroll",
        "spawn_node_gw_beat",
        "spawn_node_gw_result",
        "spawn_node_gw_checkpoint",
        "spawn_node_gw_spec",
        "spawn_node_admin",
        "spawn_node_sweep",
        "spawn_node_auto_undegrade",
        "spawn_remote_job_recover",
        "spawn_remote_job_fault",
        "spawn_node_gw_runtime",
        "spawn_source_moved",
        "spawn_integrator_record",
        "spawn_human_task_checkpoint_action",
    ] {
        let body = body_of(name);
        let at = body
            .find(l3)
            .unwrap_or_else(|| panic!("{name} must acquire session_control L3"));
        for marker in [
            "for update",
            "for share",
            "pg_advisory_xact_lock(1399957360)",
            "from mission_missions",
        ] {
            if let Some(pos) = body.find(marker) {
                assert!(
                    at < pos,
                    "{name}: L3 (offset {at}) must precede `{marker}` (offset {pos})"
                );
            }
        }
    }
    let runtime = body_of("spawn_node_gw_runtime");
    let mission_l2 = runtime
        .find("pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_mission))")
        .expect("runtime locks the mission L2");
    let runtime_l3 = runtime.find(l3).expect("runtime locks session_control L3");
    assert!(mission_l2 < runtime_l3, "runtime must order L2 before L3");
    let fault = body_of("spawn_remote_job_fault");
    let fault_l2 = fault
        .find("pg_advisory_xact_lock(1399957402, spawn_mission_lock_key(v_lock_mission))")
        .expect("fault locks the mission L2");
    let fault_l3 = fault.find(l3).expect("fault locks session_control L3");
    assert!(fault_l2 < fault_l3, "fault must order L2 before L3");
    let checkpoint = body_of("spawn_human_task_checkpoint_action");
    let checkpoint_l3 = checkpoint
        .find(l3)
        .expect("checkpoint locks session_control L3");
    let d6_pos = checkpoint
        .find("pg_advisory_xact_lock(1399957360)")
        .expect("checkpoint locks D6 refs");
    assert!(
        checkpoint_l3 < d6_pos,
        "checkpoint must order L3 before D6 refs"
    );
}

#[test]
fn human_master_message_takes_topology_shard_shared_before_session_l3() {
    let body = body_of("spawn_human_master_message");
    let l0 = body
        .find("perform spawn_lock_migrate_shared();")
        .expect("l0");
    let shard = body
        .find("perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));")
        .expect("shard");
    let l3 = body
        .find("perform pg_advisory_xact_lock(1399957401, hashtext(v_session));")
        .expect("l3");
    assert!(l0 < shard && shard < l3, "L0 {l0}, shard {shard}, L3 {l3}");
}

#[test]
fn mutation_rejects_cross_function_and_trigger_topology_shard_inversions() {
    let base_submit = r"
create or replace function spawn_submit() returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957401, hashtext('s'));
end $$;
create or replace function spawn_notify_child() returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    perform spawn_submit();
end $$;
create or replace function spawn_child_finished() returns trigger language plpgsql as $$
begin
    perform spawn_notify_child();
    return new;
end $$;
create trigger spawn_child_finished after update of state on mission_tasks
    for each row execute function spawn_child_finished();
";

    // Direct call inversion: SADM -> spawn_submit (TOPO) without hoisted TOPO must fail.
    let bad_direct = wrap_with_valid_bootstrap(
        &format!(
            "{base_submit}\
create or replace function bad_local_submit() returns void language plpgsql as $$\n\
begin\n\
    perform spawn_lock_migrate_shared();\n\
    perform pg_advisory_xact_lock(1399957404, 1);\n\
    perform spawn_submit();\n\
end $$;"
        ),
        true,
    );
    let err = audit_schema_sql(&bad_direct).expect_err("SADM -> TOPO call must fail");
    assert!(
        err.iter().any(|v| matches!(
            v,
            Violation::InvalidLockOrder {
                prev: AdvisoryLockTier::L2SessionAdmission,
                next: AdvisoryLockTier::L2TopologyShard,
                ..
            }
        )),
        "expected SADM -> TOPO violation, got {err:?}"
    );

    // Trigger inversion: L2 -> UPDATE mission_tasks -> spawn_child_finished -> spawn_notify_child -> spawn_submit (TOPO).
    let bad_trigger = wrap_with_valid_bootstrap(
        &format!(
            "{base_submit}\
create or replace function bad_control_apply() returns void language plpgsql as $$\n\
begin\n\
    perform spawn_lock_migrate_shared();\n\
    perform pg_advisory_xact_lock(1399957402, 1);\n\
    update mission_tasks set state = 'reported' where id = 1;\n\
end $$;"
        ),
        true,
    );
    let err = audit_schema_sql(&bad_trigger).expect_err("L2 -> trigger -> TOPO must fail");
    assert!(
        err.iter().any(|v| matches!(
            v,
            Violation::InvalidLockOrder {
                prev: AdvisoryLockTier::L2Control,
                next: AdvisoryLockTier::L2TopologyShard,
                ..
            }
        )),
        "expected L2 -> TOPO trigger violation, got {err:?}"
    );

    // Hoisting TOPO shared right after L0 makes both direct and trigger paths pass.
    let ok = wrap_with_valid_bootstrap(
        &format!(
            "{base_submit}\
create or replace function ok_local_submit() returns void language plpgsql as $$\n\
begin\n\
    perform spawn_lock_migrate_shared();\n\
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));\n\
    perform pg_advisory_xact_lock(1399957404, 1);\n\
    perform spawn_submit();\n\
end $$;\n\
create or replace function ok_control_apply() returns void language plpgsql as $$\n\
begin\n\
    perform spawn_lock_migrate_shared();\n\
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));\n\
    perform pg_advisory_xact_lock(1399957402, 1);\n\
    update mission_tasks set state = 'reported' where id = 1;\n\
end $$;"
        ),
        true,
    );
    audit_schema_sql(&ok).expect("hoisted TOPO shared must pass cross-function + trigger guard");
}

#[test]
fn mutation_closes_cross_fn_direct_lock_schema_call_and_expr_arg_bypasses() {
    let helper = r"
create or replace function helper_l3() returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock(1399957401, hashtext('session_control'));
end $$;
create or replace function spawn_submit() returns void language plpgsql as $$
begin
    perform spawn_lock_migrate_shared();
    perform pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()));
    perform pg_advisory_xact_lock(1399957401, hashtext('s'));
end $$;";

    // 1. Direct lock taken after a callee's L3 lock must be checked (L3 -> L2 inversion).
    let after_callee = wrap_with_valid_bootstrap(
        &format!(
            "{helper}\n\
create or replace function bad_direct_after_callee() returns void language plpgsql as $$\n\
begin\n\
    perform spawn_lock_migrate_shared();\n\
    perform helper_l3();\n\
    perform pg_advisory_xact_lock(1399957402, 1);\n\
end $$;"
        ),
        true,
    );
    let err = audit_schema_sql(&after_callee).expect_err("direct L2 after callee L3 must fail");
    assert!(
        err.iter().any(|v| matches!(
            v,
            Violation::InvalidLockOrder {
                prev: AdvisoryLockTier::L3Session,
                next: AdvisoryLockTier::L2Control,
                ..
            }
        )),
        "expected L3 -> L2 violation, got {err:?}"
    );

    // 2. Schema-qualified callee (`public.spawn_submit()`) must not bypass cross-function checks.
    let qualified = wrap_with_valid_bootstrap(
        &format!(
            "{helper}\n\
create or replace function bad_qualified_call() returns void language plpgsql as $$\n\
begin\n\
    perform spawn_lock_migrate_shared();\n\
    perform pg_advisory_xact_lock(1399957404, 1);\n\
    perform public.spawn_submit();\n\
end $$;"
        ),
        true,
    );
    let err = audit_schema_sql(&qualified).expect_err("schema-qualified SADM -> TOPO must fail");
    assert!(
        err.iter().any(|v| matches!(
            v,
            Violation::InvalidLockOrder {
                prev: AdvisoryLockTier::L2SessionAdmission,
                next: AdvisoryLockTier::L2TopologyShard,
                ..
            }
        )),
        "expected SADM -> TOPO violation on qualified call, got {err:?}"
    );

    // 3. Expression arg 1 (`1399957400 + 1`) must fail as UnknownAdvisoryLock, never L0.
    let expr_arg = wrap_with_valid_bootstrap(
        "create or replace function bad_expr_lock() returns void language plpgsql as $$\n\
begin\n\
    perform spawn_lock_migrate_shared();\n\
    perform pg_advisory_xact_lock(1399957400 + 1, 0);\n\
end $$;",
        true,
    );
    let err = audit_schema_sql(&expr_arg).expect_err("expression lock arg must fail");
    assert!(
        err.iter()
            .any(|v| matches!(v, Violation::UnknownAdvisoryLock { .. })),
        "expected UnknownAdvisoryLock for expression arg, got {err:?}"
    );
}

#[test]
fn rust_multi_statement_tx_lock_orders_match_sql_hierarchy() {
    let auto_src = include_str!("../src/automations.rs");
    let topo = "pg_advisory_xact_lock_shared(1399957405, hashtext(current_schema()))";
    assert!(
        auto_src.contains(topo),
        "automations must hoist TOPO shared"
    );
    for fn_name in ["fn admit_automation_run(", "fn stop_automation_guardrail("] {
        let body = auto_src
            .split(fn_name)
            .nth(1)
            .unwrap_or_else(|| panic!("missing {fn_name}"));
        let l0_topo = body.find("LOCK_AUTO_TX").expect("LOCK_AUTO_TX");
        let l2 = body.find("lock_auto_mission").expect("lock_auto_mission");
        assert!(
            l0_topo < l2,
            "{fn_name}: L0+TOPO must precede L2 mission lock"
        );
    }

    let assign_src = include_str!("../src/coord_assign.rs");
    let assign_body = assign_src
        .split("fn assign_and_contract(")
        .nth(1)
        .expect("assign_and_contract");
    let p_lock = assign_body
        .find("LOCK_ASSIGN_AND_CONTRACT")
        .expect("L0/TOPO/L2m");
    let p_src = assign_body
        .find("LOCK_CONTRACT_SOURCES")
        .expect("L2(source)");
    let p_assign = assign_body
        .find("tx.query_one(sql, params)")
        .expect("assign");
    let p_contract = assign_body
        .find("select spawn_task_contract($1)")
        .expect("contract");
    assert!(
        p_lock < p_src && p_src < p_assign && p_assign < p_contract,
        "assign_and_contract must lock L0/TOPO/L2(mission)/L2(source) before assign -> contract"
    );

    let rj_src = include_str!("../src/remote_jobs.rs");
    let commit_body = rj_src
        .split("pub fn remote_return_commit(")
        .nth(1)
        .expect("remote_return_commit");
    let p_held = commit_body
        .find("spawn_task_remote_return_held")
        .expect("held");
    let p_rep = commit_body
        .find("spawn_task_reported_remote")
        .expect("reported");
    let p_app = commit_body
        .find("crate::event_log::APPEND")
        .expect("append");
    assert!(
        p_held < p_rep && p_rep < p_app,
        "remote_return_commit must take L3(session_control) before L3(agent)"
    );

    let mp = include_str!("../src/model_prices.rs");
    let cost = mp.split("pub fn cost_price(").nth(1).unwrap();
    let fold = cost.find("1399957341").unwrap();
    let grade = cost.find("spawn_grading_record").unwrap();
    let end = cost[fold..].find("})?;").map(|o| fold + o).unwrap();
    assert!(end < grade, "cost_price must grade outside CostFold tx");
    let ms = include_str!("../src/missions.rs");
    let release = ms
        .split("pub fn task_release(")
        .nth(1)
        .unwrap()
        .split("\n    pub fn ")
        .next()
        .unwrap();
    let topo = release.find("1399957405").unwrap();
    let l2 = release.find("1399957402").unwrap();
    let l3 = release.find("1399957401").unwrap();
    let row = release.find("for update").unwrap();
    assert!(topo < l2 && l2 < l3 && l3 < row, "task_release lock order");
    assert!(
        release.contains(
            "pg_advisory_xact_lock(1399957402, spawn_mission_lock_key((select mission_id from mission_tasks where id = $1)))"
        ),
        "task_release must take L2 unconditionally via a scalar subquery"
    );
}
