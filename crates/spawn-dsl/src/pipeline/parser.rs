//! Recursive-descent parser for the Dynamic Gate Pipeline DSL.
//!
//! The grammar is line-oriented in spirit but token-stream driven: every
//! declaration ends with `;` (blocks use `{ ... }`), string arrays use
//! `[ ... ]`, and policy combinators are chained with `+`. Parse errors carry
//! the offending token's [`crate::span::Span`] so the CLI renders
//! `line:col: message` diagnostics.

use crate::pipeline::ast::{
    ActionAst, CombinatorAst, Concurrency, EnvAssign, MetricOp, PipelineAst, PluginAst, PluginKind,
    PolicyDefAst, SandboxLevel, Spanned, StageAst, StageKind, StagePolicyAst, TrustFloorAst,
};
use crate::pipeline::lexer::{TokKind, Token, lex};
use crate::span::{DslError, Span};

/// Combinator leading keywords; a stage `policy = <ident>` whose identifier
/// is one of these is parsed as an inline combinator chain instead of a
/// named policy reference.
const COMBINATOR_KEYWORDS: &[&str] = &[
    "pass",
    "red_before_green",
    "retry_on_flake",
    "metric_guard",
    "quorum",
];

/// Parse a `.pipeline` source string into a [`PipelineAst`].
pub fn parse_pipeline(src: &str) -> Result<PipelineAst, DslError> {
    let tokens = lex(src)?;
    let mut parser = Parser { tokens, pos: 0 };
    parser.parse_pipeline()
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("lexer always emits Eof"))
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

    fn expect_spanned_str(&mut self) -> Result<Spanned<String>, DslError> {
        let (value, span) = self.expect_str()?;
        Ok(Spanned::new(value, span))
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

    /// Accept either an integer or float literal as an `f64` metric value.
    ///
    /// Metric thresholds/ratios in pipeline specs are small human-written
    /// numbers (timeouts stay `u32` via [`Parser::expect_u32`]); the i64→f64
    /// widening is exact for every realistic literal and the checker rejects
    /// non-finite/non-positive results.
    #[allow(clippy::cast_precision_loss)]
    fn expect_number(&mut self) -> Result<(f64, Span), DslError> {
        let tok = self.advance();
        match tok.kind {
            TokKind::Int(n) => Ok((n as f64, tok.span)),
            TokKind::Float(f) => Ok((f, tok.span)),
            other => Err(DslError::new(
                tok.span,
                format!("expected numeric literal, got `{other:?}`"),
            )),
        }
    }

    fn expect_u32(&mut self, what: &str) -> Result<(u32, Span), DslError> {
        let (n, span) = self.expect_int()?;
        let value = u32::try_from(n).map_err(|_| {
            DslError::new(
                span,
                format!("{what} must be a non-negative 32-bit integer"),
            )
        })?;
        Ok((value, span))
    }

    fn expect(&mut self, expected: &TokKind) -> Result<Span, DslError> {
        let tok = self.advance();
        if std::mem::discriminant(&tok.kind) == std::mem::discriminant(expected) {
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

    fn parse_bool(&mut self) -> Result<bool, DslError> {
        let (raw, span) = self.expect_ident()?;
        match raw.as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(DslError::new(
                span,
                format!("expected boolean `true` or `false`, got `{raw}`"),
            )),
        }
    }

    /// Parse `["a", "b", ...]` with optional trailing comma.
    fn parse_string_array(&mut self) -> Result<Vec<Spanned<String>>, DslError> {
        self.expect(&TokKind::LBracket)?;
        let mut out = Vec::new();
        loop {
            if matches!(self.peek().kind, TokKind::RBracket | TokKind::Eof) {
                self.advance();
                break;
            }
            out.push(self.expect_spanned_str()?);
            match self.peek().kind {
                TokKind::Comma => {
                    self.advance();
                }
                TokKind::RBracket => {
                    self.advance();
                    break;
                }
                _ => {
                    let tok = self.peek().clone();
                    return Err(DslError::new(
                        tok.span,
                        format!("expected `,` or `]` in string array, got `{:?}`", tok.kind),
                    ));
                }
            }
        }
        Ok(out)
    }

    fn parse_pipeline(&mut self) -> Result<PipelineAst, DslError> {
        let span = self.expect_keyword("pipeline")?;
        let (name, name_span) = self.expect_str()?;
        self.expect_keyword("version")?;
        let (version, version_span) = self.expect_u32("pipeline version")?;
        self.expect(&TokKind::LBrace)?;

        let mut trust_floor: Option<TrustFloorAst> = None;
        let mut plugins = Vec::new();
        let mut policies = Vec::new();
        let mut stages = Vec::new();

        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            let (kw, kw_span) = match &self.peek().kind {
                TokKind::Ident(s) => (s.clone(), self.peek().span),
                other => {
                    return Err(DslError::new(
                        self.peek().span,
                        format!(
                            "expected top-level `trust_floor`, `plugin`, `policy`, or `stage`, got `{other:?}`"
                        ),
                    ));
                }
            };
            self.advance();
            match kw.as_str() {
                "trust_floor" => {
                    if trust_floor.is_some() {
                        return Err(DslError::new(
                            kw_span,
                            "duplicate `trust_floor` block (exactly one is required)",
                        ));
                    }
                    trust_floor = Some(self.parse_trust_floor(kw_span)?);
                }
                "plugin" => plugins.push(self.parse_plugin(kw_span)?),
                "policy" => policies.push(self.parse_policy_def(kw_span)?),
                "stage" => stages.push(self.parse_stage(kw_span)?),
                other => {
                    return Err(DslError::new(
                        kw_span,
                        format!(
                            "unknown top-level declaration `{other}` (expected `trust_floor`, `plugin`, `policy`, or `stage`)"
                        ),
                    ));
                }
            }
        }
        self.expect(&TokKind::RBrace)?;
        self.expect(&TokKind::Eof)?;

        let trust_floor = trust_floor.ok_or_else(|| {
            DslError::new(span, "pipeline must declare a `trust_floor { ... }` block")
        })?;

        Ok(PipelineAst {
            name,
            name_span,
            version,
            version_span,
            span,
            trust_floor,
            plugins,
            policies,
            stages,
        })
    }

    fn parse_trust_floor(&mut self, kw_span: Span) -> Result<TrustFloorAst, DslError> {
        self.expect(&TokKind::LBrace)?;
        let mut protected_paths: Option<Vec<Spanned<String>>> = None;
        let mut min_sandbox: Option<SandboxLevel> = None;
        let mut require_static_audit: Option<bool> = None;
        let mut forbid_empty_tests: Option<bool> = None;
        let mut max_timeout_s: Option<(u32, Span)> = None;

        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            let (key, key_span) = self.expect_ident()?;
            self.expect(&TokKind::Eq)?;
            match key.as_str() {
                "protected_paths" => {
                    if protected_paths.is_some() {
                        return Err(DslError::new(key_span, "duplicate `protected_paths` field"));
                    }
                    protected_paths = Some(self.parse_string_array()?);
                }
                "min_sandbox" => {
                    if min_sandbox.is_some() {
                        return Err(DslError::new(key_span, "duplicate `min_sandbox` field"));
                    }
                    let (raw, span) = self.expect_str()?;
                    let level = SandboxLevel::parse(&raw).ok_or_else(|| {
                        DslError::new(
                            span,
                            format!("unknown sandbox level `{raw}` (expected `strict`, `build`, or `none`)"),
                        )
                    })?;
                    min_sandbox = Some(level);
                }
                "require_static_audit" => {
                    if require_static_audit.is_some() {
                        return Err(DslError::new(
                            key_span,
                            "duplicate `require_static_audit` field",
                        ));
                    }
                    require_static_audit = Some(self.parse_bool()?);
                }
                "forbid_empty_tests" => {
                    if forbid_empty_tests.is_some() {
                        return Err(DslError::new(
                            key_span,
                            "duplicate `forbid_empty_tests` field",
                        ));
                    }
                    forbid_empty_tests = Some(self.parse_bool()?);
                }
                "max_timeout_s" => {
                    if max_timeout_s.is_some() {
                        return Err(DslError::new(key_span, "duplicate `max_timeout_s` field"));
                    }
                    max_timeout_s = Some(self.expect_u32("trust_floor.max_timeout_s")?);
                }
                other => {
                    return Err(DslError::new(
                        key_span,
                        format!(
                            "unknown `trust_floor` field `{other}` (expected `protected_paths`, `min_sandbox`, \
                             `require_static_audit`, `forbid_empty_tests`, or `max_timeout_s`)"
                        ),
                    ));
                }
            }
            self.expect(&TokKind::Semi)?;
        }
        self.expect(&TokKind::RBrace)?;

        let protected_paths = protected_paths.ok_or_else(|| {
            DslError::new(kw_span, "`trust_floor` requires `protected_paths = [...]`")
        })?;
        let min_sandbox = min_sandbox.ok_or_else(|| {
            DslError::new(kw_span, "`trust_floor` requires `min_sandbox = \"...\"`")
        })?;
        let require_static_audit = require_static_audit.ok_or_else(|| {
            DslError::new(
                kw_span,
                "`trust_floor` requires `require_static_audit = true|false`",
            )
        })?;
        let forbid_empty_tests = forbid_empty_tests.ok_or_else(|| {
            DslError::new(
                kw_span,
                "`trust_floor` requires `forbid_empty_tests = true|false`",
            )
        })?;
        let (max_timeout_s, max_timeout_span) = max_timeout_s
            .ok_or_else(|| DslError::new(kw_span, "`trust_floor` requires `max_timeout_s = N`"))?;

        Ok(TrustFloorAst {
            span: kw_span,
            protected_paths,
            min_sandbox,
            require_static_audit,
            forbid_empty_tests,
            max_timeout_s,
            max_timeout_span,
        })
    }

    fn parse_plugin(&mut self, kw_span: Span) -> Result<PluginAst, DslError> {
        let name = self.expect_spanned_str()?;
        self.expect(&TokKind::LBrace)?;
        let mut kind: Option<(PluginKind, Span)> = None;
        let mut entrypoint: Option<Spanned<String>> = None;
        let mut capabilities: Option<Vec<Spanned<String>>> = None;
        let mut sha256: Option<Spanned<String>> = None;

        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            let (key, key_span) = self.expect_ident()?;
            self.expect(&TokKind::Eq)?;
            match key.as_str() {
                "kind" => {
                    if kind.is_some() {
                        return Err(DslError::new(key_span, "duplicate plugin `kind` field"));
                    }
                    let (raw, span) = self.expect_str()?;
                    let parsed = PluginKind::parse(&raw).ok_or_else(|| {
                        DslError::new(
                            span,
                            format!("unknown plugin kind `{raw}` (expected `executable`, `gate_spec`, or `http_judge`)"),
                        )
                    })?;
                    kind = Some((parsed, span));
                }
                "entrypoint" => {
                    if entrypoint.is_some() {
                        return Err(DslError::new(
                            key_span,
                            "duplicate plugin `entrypoint` field",
                        ));
                    }
                    entrypoint = Some(self.expect_spanned_str()?);
                }
                "capabilities" => {
                    if capabilities.is_some() {
                        return Err(DslError::new(
                            key_span,
                            "duplicate plugin `capabilities` field",
                        ));
                    }
                    capabilities = Some(self.parse_string_array()?);
                }
                "sha256" => {
                    if sha256.is_some() {
                        return Err(DslError::new(key_span, "duplicate plugin `sha256` field"));
                    }
                    sha256 = Some(self.expect_spanned_str()?);
                }
                other => {
                    return Err(DslError::new(
                        key_span,
                        format!(
                            "unknown plugin field `{other}` (expected `kind`, `entrypoint`, `capabilities`, or `sha256`)"
                        ),
                    ));
                }
            }
            self.expect(&TokKind::Semi)?;
        }
        self.expect(&TokKind::RBrace)?;

        let (kind, kind_span) =
            kind.ok_or_else(|| DslError::new(kw_span, "plugin requires `kind = \"...\"`"))?;
        let entrypoint = entrypoint
            .ok_or_else(|| DslError::new(kw_span, "plugin requires `entrypoint = \"...\"`"))?;
        let capabilities = capabilities
            .ok_or_else(|| DslError::new(kw_span, "plugin requires `capabilities = [...]`"))?;

        Ok(PluginAst {
            name,
            kind,
            kind_span,
            entrypoint,
            capabilities,
            sha256,
            span: kw_span,
        })
    }

    fn parse_policy_def(&mut self, kw_span: Span) -> Result<PolicyDefAst, DslError> {
        let name = self.expect_spanned_ident()?;
        self.expect(&TokKind::Eq)?;
        let combinators = self.parse_combinator_chain()?;
        self.expect(&TokKind::Semi)?;
        Ok(PolicyDefAst {
            name,
            combinators,
            span: kw_span,
        })
    }

    /// Parse one `stage "<id>" { ... }` block. The field dispatch is one
    /// exhaustive arm per grammar field; keeping it in a single function makes
    /// the duplicate-field tracking and the common trailing `;` obvious.
    #[allow(clippy::too_many_lines)]
    fn parse_stage(&mut self, kw_span: Span) -> Result<StageAst, DslError> {
        let id = self.expect_spanned_str()?;
        self.expect(&TokKind::LBrace)?;

        let mut kind: Option<(StageKind, Span)> = None;
        let mut depends_on: Vec<Spanned<String>> = Vec::new();
        let mut when_changed: Vec<Spanned<String>> = Vec::new();
        let mut sandbox: Option<(SandboxLevel, Span)> = None;
        let mut timeout_s: Option<(u32, Span)> = None;
        let mut concurrency: Option<(Concurrency, Span)> = None;
        let mut cache_inputs: Vec<Spanned<String>> = Vec::new();
        let mut env: Vec<EnvAssign> = Vec::new();
        let mut action: Option<ActionAst> = None;
        let mut policy: Option<StagePolicyAst> = None;
        let mut seen_fields = std::collections::BTreeSet::new();

        while !matches!(self.peek().kind, TokKind::RBrace | TokKind::Eof) {
            let (key, key_span) = self.expect_ident()?;
            if key == "env" {
                env.push(self.parse_env_assign()?);
                continue;
            }
            if !seen_fields.insert(key.clone()) {
                return Err(DslError::new(
                    key_span,
                    format!("duplicate stage field `{key}`"),
                ));
            }
            self.expect(&TokKind::Eq)?;
            match key.as_str() {
                "kind" => {
                    let (raw, span) = self.expect_str()?;
                    let parsed = StageKind::parse(&raw).ok_or_else(|| {
                        DslError::new(
                            span,
                            format!(
                                "unknown stage kind `{raw}` (expected `static_audit`, `build`, `scenario`, \
                                 `benchmark`, or `judge`)"
                            ),
                        )
                    })?;
                    kind = Some((parsed, span));
                }
                "depends_on" => depends_on = self.parse_string_array()?,
                "when_changed" => when_changed = self.parse_string_array()?,
                "sandbox" => {
                    let (raw, span) = self.expect_str()?;
                    let level = SandboxLevel::parse(&raw).ok_or_else(|| {
                        DslError::new(
                            span,
                            format!("unknown sandbox level `{raw}` (expected `strict`, `build`, or `none`)"),
                        )
                    })?;
                    sandbox = Some((level, span));
                }
                "timeout_s" => timeout_s = Some(self.expect_u32("stage timeout_s")?),
                "concurrency" => {
                    let (raw, span) = self.expect_str()?;
                    let parsed = Concurrency::parse(&raw).ok_or_else(|| {
                        DslError::new(
                            span,
                            format!(
                                "unknown concurrency `{raw}` (expected `parallel` or `serial`)"
                            ),
                        )
                    })?;
                    concurrency = Some((parsed, span));
                }
                "cache_inputs" => cache_inputs = self.parse_string_array()?,
                "action" => action = Some(self.parse_action()?),
                "policy" => policy = Some(self.parse_stage_policy()?),
                other => {
                    return Err(DslError::new(
                        key_span,
                        format!(
                            "unknown stage field `{other}` (expected `kind`, `depends_on`, `when_changed`, \
                             `sandbox`, `timeout_s`, `concurrency`, `cache_inputs`, `env`, `action`, or `policy`)"
                        ),
                    ));
                }
            }
            self.expect(&TokKind::Semi)?;
        }
        self.expect(&TokKind::RBrace)?;

        let (kind, kind_span) =
            kind.ok_or_else(|| DslError::new(kw_span, "stage requires `kind = \"...\"`"))?;
        let (timeout_s, timeout_span) =
            timeout_s.ok_or_else(|| DslError::new(kw_span, "stage requires `timeout_s = N`"))?;
        let action =
            action.ok_or_else(|| DslError::new(kw_span, "stage requires `action = ...`"))?;

        Ok(StageAst {
            id,
            span: kw_span,
            kind,
            kind_span,
            depends_on,
            when_changed,
            sandbox: sandbox.map(|(level, _)| level),
            sandbox_span: sandbox.map(|(_, span)| span),
            timeout_s,
            timeout_span,
            concurrency: concurrency.map(|(c, _)| c),
            concurrency_span: concurrency.map(|(_, span)| span),
            cache_inputs,
            env,
            action,
            policy,
        })
    }

    fn parse_env_assign(&mut self) -> Result<EnvAssign, DslError> {
        let (key, key_span) = self.expect_ident()?;
        self.expect(&TokKind::Eq)?;
        let (value, value_span) = self.expect_str()?;
        self.expect(&TokKind::Semi)?;
        Ok(EnvAssign {
            key,
            key_span,
            value,
            value_span,
        })
    }

    fn parse_action(&mut self) -> Result<ActionAst, DslError> {
        let (name, span) = self.expect_ident()?;
        self.expect(&TokKind::LParen)?;
        let action = match name.as_str() {
            "builtin" => {
                let name = self.expect_spanned_str()?;
                self.expect(&TokKind::RParen)?;
                ActionAst::Builtin { name, span }
            }
            "command" => {
                let argv = self.parse_call_strings()?;
                self.expect(&TokKind::RParen)?;
                if argv.is_empty() {
                    return Err(DslError::new(
                        span,
                        "`command(...)` requires at least the program string, e.g. command(\"cargo\", \"test\")",
                    ));
                }
                ActionAst::Command { argv, span }
            }
            "scenario" => {
                let path = self.expect_spanned_str()?;
                self.expect(&TokKind::RParen)?;
                ActionAst::Scenario { path, span }
            }
            "plugin" => {
                let mut call_args = self.parse_call_strings()?;
                self.expect(&TokKind::RParen)?;
                if call_args.is_empty() {
                    return Err(DslError::new(
                        span,
                        "`plugin(...)` requires the plugin name string first, e.g. plugin(\"rust-runner\", \"--all\")",
                    ));
                }
                let plugin = call_args.remove(0);
                ActionAst::Plugin {
                    plugin,
                    args: call_args,
                    span,
                }
            }
            other => {
                return Err(DslError::new(
                    span,
                    format!(
                        "unknown action `{other}` (expected `builtin`, `command`, `scenario`, or `plugin`)"
                    ),
                ));
            }
        };
        Ok(action)
    }

    /// Parse the string arguments inside a parenthesized action call.
    ///
    /// Conventional comma separation is accepted (`f("a", "b",)` with an
    /// optional trailing comma); adjacent string literals without commas are
    /// also accepted, matching the GateSpec `run "prog" "arg"` house style.
    /// The caller consumes the closing `)` and validates required arity.
    fn parse_call_strings(&mut self) -> Result<Vec<Spanned<String>>, DslError> {
        let mut args = Vec::new();
        while matches!(self.peek().kind, TokKind::Str(_)) {
            args.push(self.expect_spanned_str()?);
            if matches!(self.peek().kind, TokKind::Comma) {
                self.advance();
                // A trailing comma is tolerated; the caller consumes `)`.
            }
        }
        Ok(args)
    }

    fn parse_stage_policy(&mut self) -> Result<StagePolicyAst, DslError> {
        let first = match &self.peek().kind {
            TokKind::Ident(s) => s.clone(),
            other => {
                return Err(DslError::new(
                    self.peek().span,
                    format!("expected policy identifier or combinator, got `{other:?}`"),
                ));
            }
        };
        if COMBINATOR_KEYWORDS.contains(&first.as_str()) {
            Ok(StagePolicyAst::Inline(self.parse_combinator_chain()?))
        } else {
            let name = self.expect_spanned_ident()?;
            Ok(StagePolicyAst::Named(name))
        }
    }

    fn expect_spanned_ident(&mut self) -> Result<Spanned<String>, DslError> {
        let (value, span) = self.expect_ident()?;
        Ok(Spanned::new(value, span))
    }

    fn parse_combinator_chain(&mut self) -> Result<Vec<CombinatorAst>, DslError> {
        let mut chain = vec![self.parse_combinator()?];
        while matches!(self.peek().kind, TokKind::Plus) {
            self.advance();
            chain.push(self.parse_combinator()?);
        }
        Ok(chain)
    }

    fn parse_combinator(&mut self) -> Result<CombinatorAst, DslError> {
        let (kw, span) = self.expect_ident()?;
        match kw.as_str() {
            "pass" => {
                self.expect(&TokKind::LParen)?;
                let (k, _) = self.expect_u32("pass k")?;
                self.expect_keyword("of")?;
                let (n, _) = self.expect_u32("pass n")?;
                self.expect(&TokKind::RParen)?;
                Ok(CombinatorAst::PassKOfN { k, n, span })
            }
            "red_before_green" => Ok(CombinatorAst::RedBeforeGreen { span }),
            "retry_on_flake" => {
                self.expect(&TokKind::LParen)?;
                let (max_retries, _) = self.expect_u32("retry_on_flake max_retries")?;
                self.expect(&TokKind::RParen)?;
                Ok(CombinatorAst::RetryOnFlake { max_retries, span })
            }
            "metric_guard" => self.parse_metric_guard(span),
            "quorum" => {
                self.expect(&TokKind::LParen)?;
                let (required, _) = self.expect_u32("quorum required")?;
                self.expect_keyword("of")?;
                let stages = self.parse_string_array()?;
                self.expect(&TokKind::RParen)?;
                Ok(CombinatorAst::Quorum {
                    required,
                    stages,
                    span,
                })
            }
            other => Err(DslError::new(
                span,
                format!(
                    "unknown policy combinator `{other}` (expected `pass`, `red_before_green`, \
                     `retry_on_flake`, `metric_guard`, or `quorum`)"
                ),
            )),
        }
    }

    fn parse_metric_guard(&mut self, kw_span: Span) -> Result<CombinatorAst, DslError> {
        let metric = self.expect_spanned_str()?;
        let op_tok = self.advance();
        let is_le = match op_tok.kind {
            TokKind::Le => true,
            TokKind::Ge => false,
            other => {
                return Err(DslError::new(
                    op_tok.span,
                    format!("metric_guard requires `<=` or `>=`, got `{other:?}`"),
                ));
            }
        };
        // Baseline-ratio form: `baseline * <ratio>`.
        if self.peek_ident("baseline") {
            self.advance();
            self.expect(&TokKind::Star)?;
            let (ratio, _) = self.expect_number()?;
            let op = if is_le {
                MetricOp::LeBaselineRatio
            } else {
                MetricOp::GeBaselineRatio
            };
            return Ok(CombinatorAst::MetricGuard {
                metric: metric.value,
                op,
                value: ratio,
                span: kw_span,
            });
        }
        // Absolute form: `<value>`.
        let (value, _) = self.expect_number()?;
        let op = if is_le { MetricOp::Le } else { MetricOp::Ge };
        Ok(CombinatorAst::MetricGuard {
            metric: metric.value,
            op,
            value,
            span: kw_span,
        })
    }
}
