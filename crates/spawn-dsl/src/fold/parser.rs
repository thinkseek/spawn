//! Recursive-descent parser for `FoldSpec`.

use std::collections::BTreeSet;

use crate::fold::ast::{
    BinOp, EnumDecl, EventDecl, EventKind, Expr, FieldDecl, FoldAssign, FoldRule, InvariantDecl,
    ProtocolSpec, StateDecl, StateFieldDecl, TypeExpr,
};
use crate::fold::lexer::{TokKind, Token, lex};
use crate::fold::safe_int::{MAX_SAFE_INTEGER, MIN_SAFE_INTEGER, is_safe_integer};
use crate::span::{DslError, Span};

/// Parse a `FoldSpec` source string into a [`ProtocolSpec`].
pub fn parse_fold_spec(src: &str) -> Result<ProtocolSpec, DslError> {
    let tokens = lex(src)?;
    let mut parser = Parser { tokens, pos: 0 };
    parser.parse_protocol()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("eof"))
    }

    fn advance(&mut self) -> Token {
        let tok = self.peek().clone();
        if !matches!(tok.kind, TokKind::Eof) {
            self.pos += 1;
        }
        tok
    }

    fn expect_ident(&mut self) -> Result<(String, Span), DslError> {
        let tok = self.advance();
        match tok.kind {
            TokKind::Ident(s) => Ok((s, tok.span)),
            other => Err(DslError::new(
                tok.span,
                format!("expected identifier, got `{other:?}`"),
            )),
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> Result<Span, DslError> {
        let (got, span) = self.expect_ident()?;
        if got == kw {
            Ok(span)
        } else {
            Err(DslError::new(
                span,
                format!("expected keyword `{kw}`, got `{got}`"),
            ))
        }
    }

    fn expect(&mut self, expected: &TokKind) -> Result<Span, DslError> {
        let tok = self.advance();
        if &tok.kind == expected {
            Ok(tok.span)
        } else {
            Err(DslError::new(
                tok.span,
                format!("expected `{expected:?}`, got `{:?}`", tok.kind),
            ))
        }
    }

    fn peek_ident(&self, kw: &str) -> bool {
        matches!(&self.peek().kind, TokKind::Ident(s) if s == kw)
    }

    fn parse_protocol(&mut self) -> Result<ProtocolSpec, DslError> {
        self.expect_keyword("protocol")?;
        let (name, span) = self.expect_ident()?;
        self.expect_keyword("version")?;
        let ver_tok = self.advance();
        let version = match ver_tok.kind {
            TokKind::Int(v) if v >= 0 => u32::try_from(v)
                .map_err(|_| DslError::new(ver_tok.span, "version exceeds u32 range"))?,
            _ => {
                return Err(DslError::new(
                    ver_tok.span,
                    "expected non-negative integer version",
                ));
            }
        };
        self.expect(&TokKind::LBrace)?;

        let mut enums = Vec::new();
        let mut events = Vec::new();
        let mut state: Option<StateDecl> = None;
        let mut folds = Vec::new();
        let mut invariants = Vec::new();

        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            if self.peek_ident("enum") {
                enums.push(self.parse_enum()?);
            } else if self.peek_ident("event") {
                events.push(self.parse_event()?);
            } else if self.peek_ident("state") {
                if state.is_some() {
                    return Err(DslError::new(
                        self.peek().span,
                        "duplicate `state` declaration in protocol",
                    ));
                }
                state = Some(self.parse_state()?);
            } else if self.peek_ident("fold") {
                folds.push(self.parse_fold()?);
            } else if self.peek_ident("invariant") {
                invariants.push(self.parse_invariant()?);
            } else {
                return Err(DslError::new(
                    self.peek().span,
                    format!(
                        "unexpected token in protocol body: `{:?}`",
                        self.peek().kind
                    ),
                ));
            }
        }
        self.expect(&TokKind::RBrace)?;
        self.expect(&TokKind::Eof)?;

        let Some(state) = state else {
            return Err(DslError::new(span, "protocol requires a `state` block"));
        };

        Ok(ProtocolSpec {
            name,
            version,
            span,
            enums,
            events,
            state,
            folds,
            invariants,
        })
    }

    fn parse_enum(&mut self) -> Result<EnumDecl, DslError> {
        self.expect_keyword("enum")?;
        let (name, span) = self.expect_ident()?;
        self.expect(&TokKind::LBrace)?;
        let mut variants = Vec::new();
        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            let (var, _) = self.expect_ident()?;
            variants.push(var);
            if matches!(self.peek().kind, TokKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&TokKind::RBrace)?;
        Ok(EnumDecl {
            name,
            variants,
            span,
        })
    }

    fn parse_event(&mut self) -> Result<EventDecl, DslError> {
        self.expect_keyword("event")?;
        let (name, span) = self.expect_ident()?;
        let kind = if self.peek_ident("effect") {
            self.advance();
            EventKind::Effect
        } else if self.peek_ident("outcome_of") {
            self.advance();
            self.expect(&TokKind::LParen)?;
            let (target, _) = self.expect_ident()?;
            self.expect(&TokKind::RParen)?;
            EventKind::OutcomeOf(target)
        } else {
            EventKind::Normal
        };

        self.expect(&TokKind::LBrace)?;
        let mut fields = Vec::new();
        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            let (fname, fspan) = self.expect_ident()?;
            self.expect(&TokKind::Colon)?;
            let ty = self.parse_type()?;
            let optional = if self.peek_ident("optional") {
                self.advance();
                true
            } else {
                false
            };
            self.expect(&TokKind::Semi)?;
            fields.push(FieldDecl {
                name: fname,
                ty,
                optional,
                span: fspan,
            });
        }
        self.expect(&TokKind::RBrace)?;
        Ok(EventDecl {
            name,
            kind,
            fields,
            span,
        })
    }

    fn parse_type(&mut self) -> Result<TypeExpr, DslError> {
        let (ident, _) = self.expect_ident()?;
        match ident.as_str() {
            "String" => Ok(TypeExpr::String),
            "Int" => Ok(TypeExpr::Int),
            "Bool" => Ok(TypeExpr::Bool),
            "TimestampMs" => Ok(TypeExpr::TimestampMs),
            "CommitId" => Ok(TypeExpr::CommitId),
            "Option" => {
                self.expect(&TokKind::LAngle)?;
                let inner = self.parse_type()?;
                self.expect(&TokKind::RAngle)?;
                Ok(TypeExpr::Option(Box::new(inner)))
            }
            "List" => {
                self.expect(&TokKind::LAngle)?;
                let inner = self.parse_type()?;
                self.expect(&TokKind::RAngle)?;
                Ok(TypeExpr::List(Box::new(inner)))
            }
            _ => Ok(TypeExpr::Named(ident)),
        }
    }

    fn parse_state(&mut self) -> Result<StateDecl, DslError> {
        self.expect_keyword("state")?;
        let (name, span) = self.expect_ident()?;
        self.expect(&TokKind::LBrace)?;
        let mut fields = Vec::new();
        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            let (fname, fspan) = self.expect_ident()?;
            self.expect(&TokKind::Colon)?;
            let ty = self.parse_type()?;
            self.expect(&TokKind::Eq)?;
            let default = self.parse_expr()?;
            self.expect(&TokKind::Semi)?;
            fields.push(StateFieldDecl {
                name: fname,
                ty,
                default,
                span: fspan,
            });
        }
        self.expect(&TokKind::RBrace)?;
        Ok(StateDecl { name, fields, span })
    }

    fn parse_fold(&mut self) -> Result<FoldRule, DslError> {
        self.expect_keyword("fold")?;
        self.expect_keyword("on")?;
        let (event, span) = self.expect_ident()?;
        self.expect(&TokKind::LBrace)?;
        let mut guard = None;
        let mut assignments = Vec::new();
        // One guard and one assignment per target field per fold block:
        // duplicates are ambiguous for all three codegen targets and are
        // rejected at the exact duplicate token span.
        let mut seen_set_fields = BTreeSet::new();
        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            if self.peek_ident("when") {
                let when_tok = self.advance();
                if guard.is_some() {
                    return Err(DslError::new(
                        when_tok.span,
                        "duplicate `when` clause in fold block: each fold may have at most one guard",
                    ));
                }
                guard = Some(self.parse_expr()?);
                self.expect(&TokKind::Semi)?;
            } else if self.peek_ident("set") {
                self.advance();
                let (field, fspan) = self.expect_ident()?;
                if !seen_set_fields.insert(field.clone()) {
                    return Err(DslError::new(
                        fspan,
                        format!(
                            "duplicate `set {field}` target in fold block: each state field may be assigned at most once per fold"
                        ),
                    ));
                }
                self.expect(&TokKind::Eq)?;
                let value = self.parse_expr()?;
                self.expect(&TokKind::Semi)?;
                assignments.push(FoldAssign {
                    field,
                    value,
                    span: fspan,
                });
            } else {
                return Err(DslError::new(
                    self.peek().span,
                    "expected `when` or `set` inside `fold` block",
                ));
            }
        }
        self.expect(&TokKind::RBrace)?;
        Ok(FoldRule {
            event,
            guard,
            assignments,
            span,
        })
    }

    fn parse_invariant(&mut self) -> Result<InvariantDecl, DslError> {
        self.expect_keyword("invariant")?;
        let (name, span) = self.expect_ident()?;
        self.expect(&TokKind::LBrace)?;
        let inv = if self.peek_ident("require_outcome") {
            self.advance();
            let (effect, _) = self.expect_ident()?;
            self.expect(&TokKind::Arrow)?;
            let (outcome, _) = self.expect_ident()?;
            self.expect(&TokKind::Semi)?;
            InvariantDecl::RequireOutcome {
                name,
                effect,
                outcome,
                span,
            }
        } else if self.peek_ident("forbid_unrecorded_transition") {
            self.advance();
            let (field, _) = self.expect_ident()?;
            self.expect(&TokKind::EqEq)?;
            let value = self.parse_expr()?;
            self.expect_keyword("without")?;
            let (required_event, _) = self.expect_ident()?;
            self.expect(&TokKind::Semi)?;
            InvariantDecl::ForbidUnrecordedTransition {
                name,
                field,
                value,
                required_event,
                span,
            }
        } else {
            return Err(DslError::new(
                self.peek().span,
                "expected `require_outcome` or `forbid_unrecorded_transition`",
            ));
        };
        self.expect(&TokKind::RBrace)?;
        Ok(inv)
    }

    fn parse_expr(&mut self) -> Result<Expr, DslError> {
        let mut lhs = self.parse_cmp()?;
        while self.peek_ident("and") || self.peek_ident("or") {
            let op = if self.peek_ident("and") {
                BinOp::And
            } else {
                BinOp::Or
            };
            self.advance();
            let rhs = self.parse_cmp()?;
            lhs = Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_cmp(&mut self) -> Result<Expr, DslError> {
        let lhs = self.parse_primary()?;
        if matches!(self.peek().kind, TokKind::EqEq | TokKind::BangEq) {
            let op = if matches!(self.advance().kind, TokKind::EqEq) {
                BinOp::Eq
            } else {
                BinOp::Ne
            };
            let rhs = self.parse_primary()?;
            return Ok(Expr::Binary {
                op,
                left: Box::new(lhs),
                right: Box::new(rhs),
            });
        }
        Ok(lhs)
    }

    fn parse_primary(&mut self) -> Result<Expr, DslError> {
        let tok = self.advance();
        match tok.kind {
            TokKind::Str(s) => Ok(Expr::StringLit(s)),
            TokKind::Int(n) => {
                if !is_safe_integer(n) {
                    return Err(DslError::new(
                        tok.span,
                        format!(
                            "integer literal `{n}` is outside the shared safe-integer range \
                             [{MIN_SAFE_INTEGER}..={MAX_SAFE_INTEGER}] (±(2^53-1)); values \
                             outside this range lose precision across Rust/SQL/TypeScript wire \
                             boundaries"
                        ),
                    ));
                }
                Ok(Expr::IntLit(n))
            }
            TokKind::Ident(id) => match id.as_str() {
                "true" => Ok(Expr::BoolLit(true)),
                "false" => Ok(Expr::BoolLit(false)),
                "null" => Ok(Expr::Null),
                _ => {
                    if matches!(self.peek().kind, TokKind::Dot) {
                        self.advance();
                        let (member, _) = self.expect_ident()?;
                        Ok(Expr::Member(id, member))
                    } else {
                        Ok(Expr::Ident(id))
                    }
                }
            },
            other => Err(DslError::new(
                tok.span,
                format!("expected expression, got `{other:?}`"),
            )),
        }
    }
}
