//! `FoldSpec` abstract syntax tree (`#387`).

use serde::{Deserialize, Serialize};

use crate::span::Span;

/// Top-level `protocol <Name> version <u32> { ... }` specification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolSpec {
    /// Protocol name in PascalCase or snake_case.
    pub name: String,
    /// Integer schema version.
    pub version: u32,
    /// Protocol name span.
    pub span: Span,
    /// Declared enums.
    pub enums: Vec<EnumDecl>,
    /// Declared events.
    pub events: Vec<EventDecl>,
    /// Single folded state schema.
    pub state: StateDecl,
    /// Fold transition rules.
    pub folds: Vec<FoldRule>,
    /// Static causal invariants (`docs/design.md` §14).
    pub invariants: Vec<InvariantDecl>,
}

/// `enum <Name> { VariantA, VariantB, ... }`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumDecl {
    /// Enum identifier.
    pub name: String,
    /// Enum variants.
    pub variants: Vec<String>,
    /// Source span.
    pub span: Span,
}

/// Causal role of an event in `FoldSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    /// Ordinary fact or observation event.
    Normal,
    /// Side-effect intent event requiring a separate recorded outcome (`docs/design.md` §14).
    Effect,
    /// Recorded outcome closing a prior [`EventKind::Effect`].
    OutcomeOf(String),
}

/// `event <name> [effect | outcome_of(<effect>)] { ... }`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventDecl {
    /// Event wire name.
    pub name: String,
    /// Causal classification.
    pub kind: EventKind,
    /// Payload fields.
    pub fields: Vec<FieldDecl>,
    /// Source span.
    pub span: Span,
}

/// Field inside an event declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDecl {
    /// Field name.
    pub name: String,
    /// Declared type.
    pub ty: TypeExpr,
    /// Optional flag.
    pub optional: bool,
    /// Source span.
    pub span: Span,
}

/// Type expression supported across SQL, Rust, and TypeScript codegen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TypeExpr {
    /// UTF-8 string (`TEXT` / `String` / `string`).
    String,
    /// 64-bit signed integer (`BIGINT` / `i64` / `number`).
    Int,
    /// Boolean (`BOOLEAN` / `bool` / `boolean`).
    Bool,
    /// Database epoch milliseconds (`BIGINT` / `i64` / `number`).
    TimestampMs,
    /// Git commit SHA-1/SHA-256 string (`TEXT` / `String` / `string`).
    CommitId,
    /// Nullable/optional wrapper (`T` / `Option<T>` / `T | null`).
    Option(Box<TypeExpr>),
    /// Sequence wrapper (`JSONB` / `Vec<T>` / `T[]`).
    List(Box<TypeExpr>),
    /// User-declared enum identifier.
    Named(String),
}

/// `state <Name> { field: Type = default; ... }`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateDecl {
    /// State struct/view name.
    pub name: String,
    /// State fields.
    pub fields: Vec<StateFieldDecl>,
    /// Source span.
    pub span: Span,
}

/// State field with explicit default literal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFieldDecl {
    /// Field name.
    pub name: String,
    /// Field type.
    pub ty: TypeExpr,
    /// Default value expression.
    pub default: Expr,
    /// Source span.
    pub span: Span,
}

/// Binary operator in `when` / `set` expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinOp {
    /// `==`
    Eq,
    /// `!=`
    Ne,
    /// `and`
    And,
    /// `or`
    Or,
}

/// Expression in `when`, `set`, or `state` default clauses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expr {
    /// String literal.
    StringLit(String),
    /// Integer literal.
    IntLit(i64),
    /// Boolean literal.
    BoolLit(bool),
    /// `null` (`None` / `null`).
    Null,
    /// Scoped member reference (`event.field`, `state.field`, `Enum.Variant`).
    Member(String, String),
    /// Bare identifier.
    Ident(String),
    /// Binary expression.
    Binary {
        /// Operator.
        op: BinOp,
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
    },
}

/// `fold on <event_name> { when ...; set ...; }`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldRule {
    /// Event matched by this handler.
    pub event: String,
    /// Optional guard predicate (`when <expr>;`).
    pub guard: Option<Expr>,
    /// State field assignments.
    pub assignments: Vec<FoldAssign>,
    /// Source span.
    pub span: Span,
}

/// `set <field> = <expr>;`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldAssign {
    /// Target state field.
    pub field: String,
    /// Value expression.
    pub value: Expr,
    /// Source span.
    pub span: Span,
}

/// `invariant <name> { ... }`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InvariantDecl {
    /// `require_outcome <effect> -> <outcome>;`
    RequireOutcome {
        /// Invariant name.
        name: String,
        /// Effect event name.
        effect: String,
        /// Outcome event name.
        outcome: String,
        /// Source span.
        span: Span,
    },
    /// `forbid_unrecorded_transition <field> == <value> without <event>;`
    ForbidUnrecordedTransition {
        /// Invariant name.
        name: String,
        /// Guarded state field.
        field: String,
        /// Guarded target value.
        value: Expr,
        /// Recorded event required to enter that state.
        required_event: String,
        /// Source span.
        span: Span,
    },
}
