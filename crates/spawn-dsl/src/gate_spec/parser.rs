//! Recursive-descent parser for `GateSpec`.

use crate::gate_spec::ast::{EnvAssign, ScenarioAst, ScenarioFlags, StepAst, StepStmt};
use crate::gate_spec::lexer::{TokKind, Token, lex};
use crate::span::{DslError, Span};

/// Parse a `GateSpec` source string into a [`ScenarioAst`].
pub fn parse_gate_spec(src: &str) -> Result<ScenarioAst, DslError> {
    let tokens = lex(src)?;
    let mut parser = Parser { tokens, pos: 0 };
    parser.parse_scenario()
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
            Err(DslError::new(span, format!("expected `{kw}`, got `{got}`")))
        }
    }

    fn expect_str(&mut self) -> Result<(String, Span), DslError> {
        let tok = self.advance();
        match tok.kind {
            TokKind::Str(s) => Ok((s, tok.span)),
            other => Err(DslError::new(
                tok.span,
                format!("expected string literal, got `{other:?}`"),
            )),
        }
    }

    fn expect_int(&mut self) -> Result<(i64, Span), DslError> {
        let tok = self.advance();
        match tok.kind {
            TokKind::Int(n) => Ok((n, tok.span)),
            other => Err(DslError::new(
                tok.span,
                format!("expected integer literal, got `{other:?}`"),
            )),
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

    fn parse_scenario(&mut self) -> Result<ScenarioAst, DslError> {
        self.expect_keyword("scenario")?;
        let (name, span) = self.expect_str()?;
        let mut flags = ScenarioFlags::default();
        while let TokKind::Ident(flag) = &self.peek().kind {
            match flag.as_str() {
                "ratchet" => {
                    self.advance();
                    flags.ratchet = true;
                }
                "task_only" => {
                    self.advance();
                    flags.task_only = true;
                }
                _ => break,
            }
        }
        self.expect(&TokKind::LBrace)?;
        let mut env = Vec::new();
        let mut steps = Vec::new();
        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            if self.peek_ident("env") {
                env.push(self.parse_env()?);
            } else if self.peek_ident("step") {
                steps.push(self.parse_step()?);
            } else {
                return Err(DslError::new(
                    self.peek().span,
                    "expected `env` or `step` in scenario",
                ));
            }
        }
        self.expect(&TokKind::RBrace)?;
        self.expect(&TokKind::Eof)?;
        Ok(ScenarioAst {
            name,
            flags,
            env,
            steps,
            span,
        })
    }

    fn parse_env(&mut self) -> Result<EnvAssign, DslError> {
        self.expect_keyword("env")?;
        let (key, span) = self.expect_ident()?;
        self.expect(&TokKind::Eq)?;
        let (value, _) = self.expect_str()?;
        self.expect(&TokKind::Semi)?;
        Ok(EnvAssign { key, value, span })
    }

    fn parse_step(&mut self) -> Result<StepAst, DslError> {
        self.expect_keyword("step")?;
        let (label, span) = self.expect_str()?;
        self.expect(&TokKind::LBrace)?;
        let mut stmts = Vec::new();
        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&TokKind::RBrace)?;
        Ok(StepAst { label, stmts, span })
    }

    fn parse_stmt(&mut self) -> Result<StepStmt, DslError> {
        let (kw, span) = self.expect_ident()?;
        let stmt = match kw.as_str() {
            "run" => {
                let mut argv = Vec::new();
                while matches!(self.peek().kind, TokKind::Str(_)) {
                    argv.push(self.expect_str()?.0);
                }
                StepStmt::Run { argv, span }
            }
            "submit" => self.parse_submit(span)?,
            "tick_until" => self.parse_tick_until(span)?,
            "assert_exit" => {
                let (code, cspan) = self.expect_int()?;
                let code = i32::try_from(code)
                    .map_err(|_| DslError::new(cspan, "exit code out of i32 range"))?;
                StepStmt::AssertExit { code, span }
            }
            "assert_stdout_contains" => {
                let (needle, _) = self.expect_str()?;
                StepStmt::AssertStdoutContains { needle, span }
            }
            "assert_json_eq" => {
                let (json_path, _) = self.expect_str()?;
                let (expected, _) = self.expect_str()?;
                StepStmt::AssertJsonEq {
                    json_path,
                    expected,
                    span,
                }
            }
            "metric" => {
                let (name, _) = self.expect_str()?;
                self.expect_keyword("from_json")?;
                let (from_json, _) = self.expect_str()?;
                StepStmt::Metric {
                    name,
                    from_json,
                    span,
                }
            }
            other => {
                return Err(DslError::new(
                    span,
                    format!("unknown step statement `{other}`"),
                ));
            }
        };
        self.expect(&TokKind::Semi)?;
        Ok(stmt)
    }

    fn parse_submit(&mut self, span: Span) -> Result<StepStmt, DslError> {
        let mut agent = None;
        let mut session = None;
        let mut action = None;
        while matches!(self.peek().kind, TokKind::Ident(_)) {
            let (k, kspan) = self.expect_ident()?;
            self.expect(&TokKind::Eq)?;
            let (v, _) = self.expect_str()?;
            match k.as_str() {
                "agent" => agent = Some(v),
                "session" => session = Some(v),
                "action" => action = Some(v),
                other => {
                    return Err(DslError::new(
                        kspan,
                        format!("unknown submit attribute `{other}`"),
                    ));
                }
            }
        }
        Ok(StepStmt::Submit {
            agent: agent.ok_or_else(|| DslError::new(span, "submit requires `agent=...`"))?,
            session: session.ok_or_else(|| DslError::new(span, "submit requires `session=...`"))?,
            action: action.ok_or_else(|| DslError::new(span, "submit requires `action=...`"))?,
            span,
        })
    }

    fn parse_tick_until(&mut self, span: Span) -> Result<StepStmt, DslError> {
        let mut state = None;
        let mut timeout_s = None;
        let mut session = None;
        while matches!(self.peek().kind, TokKind::Ident(_)) {
            let (k, kspan) = self.expect_ident()?;
            self.expect(&TokKind::Eq)?;
            match k.as_str() {
                "state" => state = Some(self.expect_str()?.0),
                "timeout_s" => {
                    let (n, nspan) = self.expect_int()?;
                    let secs = u32::try_from(n)
                        .map_err(|_| DslError::new(nspan, "timeout_s must fit in u32"))?;
                    timeout_s = Some(secs);
                }
                "session" => session = Some(self.expect_str()?.0),
                other => {
                    return Err(DslError::new(
                        kspan,
                        format!("unknown tick_until attribute `{other}`"),
                    ));
                }
            }
        }
        Ok(StepStmt::TickUntil {
            state: state.ok_or_else(|| DslError::new(span, "tick_until requires `state=...`"))?,
            timeout_s: timeout_s
                .ok_or_else(|| DslError::new(span, "tick_until requires `timeout_s=...`"))?,
            session,
            span,
        })
    }
}
