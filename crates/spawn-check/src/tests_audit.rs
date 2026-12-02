//! AST-based test-quality checks for Rust test functions.
//!
//! Catches empty test bodies, tautological assertions (`assert!(true)`,
//! `assert_eq!(x, x)`, `assert!(a == a)`), tests without any assertion or
//! `#[should_panic]`, and silently discarded assertion/check `Result`s.

use proc_macro2::TokenStream;
use quote_free::normalized_tokens;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, BinOp, Expr, ExprLit, ExprMethodCall, ItemFn, Lit, Macro, Pat, Stmt};

use crate::{CheckKind, Diagnostic, Severity};

mod quote_free {
    use proc_macro2::{Delimiter, TokenStream, TokenTree};

    /// Render a `TokenStream` into a deterministic whitespace-free string for
    /// structural equality checks between LHS and RHS assertion operands.
    pub(super) fn normalized_tokens(stream: &TokenStream) -> String {
        let mut out = String::new();
        push_stream(stream, &mut out);
        out
    }

    fn push_stream(stream: &TokenStream, out: &mut String) {
        let trees: Vec<TokenTree> = stream.clone().into_iter().collect();
        for (idx, tt) in trees.iter().enumerate() {
            match tt {
                TokenTree::Group(group) => {
                    let (open, close) = match group.delimiter() {
                        Delimiter::Parenthesis => ('(', ')'),
                        Delimiter::Brace => ('{', '}'),
                        Delimiter::Bracket => ('[', ']'),
                        Delimiter::None => (' ', ' '),
                    };
                    if open != ' ' {
                        out.push(open);
                    }
                    push_stream(&group.stream(), out);
                    if close != ' ' {
                        out.push(close);
                    }
                }
                TokenTree::Punct(p) => {
                    // Ignore trailing comma before group close.
                    if p.as_char() == ',' && idx + 1 == trees.len() {
                        continue;
                    }
                    out.push(p.as_char());
                }
                TokenTree::Ident(ident) => {
                    if !out.is_empty() && !out.ends_with(['(', '{', '[', '.', ':', ',', ';']) {
                        out.push(' ');
                    }
                    out.push_str(&ident.to_string());
                }
                TokenTree::Literal(lit) => {
                    if !out.is_empty() && !out.ends_with(['(', '{', '[', '.', ':', ',', ';']) {
                        out.push(' ');
                    }
                    out.push_str(&lit.to_string());
                }
            }
        }
    }
}

/// Audit every `#[test]` (and `#[*::test]`) function in `source`.
pub fn audit_rust_tests(path: &str, source: &str) -> Vec<Diagnostic> {
    audit_rust_tests_filtered(path, source, None)
}

/// Audit only `#[test]` functions whose line spans intersect any `(start, end)` range.
pub fn audit_rust_tests_in_ranges(
    path: &str,
    source: &str,
    ranges: &[(usize, usize)],
) -> Vec<Diagnostic> {
    if ranges.is_empty() {
        return Vec::new();
    }
    audit_rust_tests_filtered(path, source, Some(ranges))
}

fn audit_rust_tests_filtered(
    path: &str,
    source: &str,
    touched_ranges: Option<&[(usize, usize)]>,
) -> Vec<Diagnostic> {
    let parsed = match syn::parse_file(source) {
        Ok(file) => file,
        Err(err) => {
            let start = err.span().start();
            return vec![Diagnostic::new(
                path,
                start.line,
                start.column + 1,
                Severity::Error,
                CheckKind::ParseError,
                format!("failed to parse Rust file: {err}"),
            )];
        }
    };

    let mut visitor = TestFileVisitor {
        path,
        source,
        touched_ranges,
        diagnostics: Vec::new(),
    };
    visitor.visit_file(&parsed);
    visitor.diagnostics
}

struct TestFileVisitor<'a> {
    path: &'a str,
    source: &'a str,
    touched_ranges: Option<&'a [(usize, usize)]>,
    diagnostics: Vec<Diagnostic>,
}

impl<'ast> Visit<'ast> for TestFileVisitor<'_> {
    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if has_test_attr(&node.attrs) {
            self.check_test_fn(node);
        }
        visit::visit_item_fn(self, node);
    }
}

impl TestFileVisitor<'_> {
    fn check_test_fn(&mut self, func: &ItemFn) {
        if let Some(ranges) = self.touched_ranges {
            let first_attr_line = func
                .attrs
                .iter()
                .map(|attr| attr.span().start().line)
                .min()
                .unwrap_or_else(|| func.sig.fn_token.span().start().line);
            let first_line = first_attr_line.min(func.sig.fn_token.span().start().line);
            let last_line = func.block.brace_token.span.close().end().line;
            if !ranges
                .iter()
                .any(|&(start, end)| start <= last_line && end >= first_line)
            {
                return;
            }
        }
        let name = func.sig.ident.to_string();
        let span_start = func.sig.ident.span().start();
        let line = span_start.line;
        let col = span_start.column + 1;
        let test_attr_pos = func
            .attrs
            .iter()
            .find(|attr| is_test_attr(attr))
            .map_or(span_start, |attr| attr.span().start());

        let non_empty_stmts: Vec<&Stmt> = func
            .block
            .stmts
            .iter()
            .filter(|stmt| !is_noop_stmt(stmt))
            .collect();

        if non_empty_stmts.is_empty() {
            self.diagnostics.push(Diagnostic::new(
                self.path,
                test_attr_pos.line,
                test_attr_pos.column + 1,
                Severity::Error,
                CheckKind::EmptyTestBody,
                format!("test `{name}` has an empty body"),
            ));
            return;
        }

        let should_panic = has_should_panic_attr(&func.attrs);
        let mut inspector = BodyInspector {
            path: self.path,
            source: self.source,
            test_name: &name,
            meaningful_checks: 0,
            swallowed_calls: Vec::new(),
            diagnostics: Vec::new(),
        };
        inspector.visit_block(&func.block);
        self.diagnostics.extend(inspector.diagnostics);

        if inspector.meaningful_checks == 0 && !should_panic {
            if let Some((sw_line, sw_col, detail)) = inspector.swallowed_calls.first() {
                self.diagnostics.push(Diagnostic::new(
                    self.path,
                    *sw_line,
                    *sw_col,
                    Severity::Error,
                    CheckKind::SwallowedResult,
                    format!(
                        "test `{name}` discards `{detail}` via `let _ = ...` without asserting"
                    ),
                ));
            } else {
                self.diagnostics.push(Diagnostic::new(
                    self.path,
                    line,
                    col,
                    Severity::Error,
                    CheckKind::NoAssertions,
                    format!(
                        "test `{name}` performs no assertions, unwrap/expect, or #[should_panic] check"
                    ),
                ));
            }
        }
    }
}

fn is_test_attr(attr: &Attribute) -> bool {
    let path = attr.path();
    path.is_ident("test")
        || path
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "test" && path.segments.len() > 1)
}

fn has_test_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_test_attr)
}

fn has_should_panic_attr(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .any(|attr| attr.path().is_ident("should_panic"))
}

fn is_noop_stmt(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Expr(Expr::Tuple(tuple), _) if tuple.elems.is_empty() => true,
        // syn 3 has no `Stmt::Empty`: a bare `;` parses as an expression
        // statement whose verbatim token stream is empty.
        Stmt::Expr(Expr::Verbatim(tokens), Some(_)) if tokens.is_empty() => true,
        Stmt::Expr(Expr::Block(block), _) => block.block.stmts.iter().all(is_noop_stmt),
        _ => false,
    }
}

struct BodyInspector<'a> {
    path: &'a str,
    source: &'a str,
    test_name: &'a str,
    meaningful_checks: usize,
    swallowed_calls: Vec<(usize, usize, String)>,
    diagnostics: Vec<Diagnostic>,
}

impl<'ast> Visit<'ast> for BodyInspector<'_> {
    fn visit_local(&mut self, node: &'ast syn::Local) {
        if pat_is_wild(&node.pat)
            && let Some(init) = &node.init
        {
            // Codex High R2 P2-5: a wildcard binding whose initializer
            // contains an assertion macro (`let _ = assert!(... )`,
            // `let _: () = assert_eq!(..)`) still performs a real check.
            // Visit the initializer so the macro is counted and
            // tautology-audited instead of being reported as a swallowed
            // result.
            if expr_contains_assert_macro(&init.expr) {
                visit::visit_local(self, node);
                return;
            }
            if let Some(desc) = suspicious_swallowed_expr(&init.expr) {
                let start = node.pat.span().start();
                self.swallowed_calls
                    .push((start.line, start.column + 1, desc));
            }
            // Do not count calls inside `let _ = ...` as meaningful checks unless
            // they are explicit inner assertions (which themselves are still suspect).
            return;
        }
        visit::visit_local(self, node);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        let ident = mac
            .path
            .segments
            .last()
            .map(|seg| seg.ident.to_string())
            .unwrap_or_default();
        let start = mac.path.span().start();
        let line = start.line;
        let col = start.column + 1;

        match ident.as_str() {
            "assert" | "debug_assert" => {
                if let Some(reason) = check_single_assert(self.source, &mac.tokens) {
                    self.diagnostics.push(Diagnostic::new(
                        self.path,
                        line,
                        col,
                        Severity::Error,
                        CheckKind::TautologicalAssertion,
                        format!(
                            "test `{}` contains tautological {ident}!({reason})",
                            self.test_name
                        ),
                    ));
                } else {
                    self.meaningful_checks += 1;
                }
            }
            "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" => {
                if let Some(reason) = check_binary_assert(&ident, &mac.tokens) {
                    self.diagnostics.push(Diagnostic::new(
                        self.path,
                        line,
                        col,
                        Severity::Error,
                        CheckKind::TautologicalAssertion,
                        format!(
                            "test `{}` contains tautological {ident}!({reason})",
                            self.test_name
                        ),
                    ));
                } else {
                    self.meaningful_checks += 1;
                }
            }
            "assert_matches" | "panic" | "unreachable" | "todo" => {
                self.meaningful_checks += 1;
            }
            other if other.starts_with("assert_") => {
                self.meaningful_checks += 1;
            }
            _ => {}
        }

        visit::visit_macro(self, mac);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method = node.method.to_string();
        if matches!(
            method.as_str(),
            "unwrap" | "expect" | "unwrap_err" | "expect_err"
        ) {
            self.meaningful_checks += 1;
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Expr::Path(path) = node.func.as_ref()
            && let Some(last) = path.path.segments.last()
        {
            let name = last.ident.to_string();
            if name.starts_with("assert_")
                || name.starts_with("check_")
                || name.starts_with("verify_")
                || name.starts_with("expect_")
                || name.starts_with("ensure_")
            {
                self.meaningful_checks += 1;
            }
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_try(&mut self, node: &'ast syn::ExprTry) {
        self.meaningful_checks += 1;
        visit::visit_expr_try(self, node);
    }
}

fn suspicious_swallowed_expr(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Call(call) => {
            if let Expr::Path(path) = call.func.as_ref()
                && let Some(last) = path.path.segments.last()
            {
                let name = last.ident.to_string();
                if name.starts_with("assert_")
                    || name.starts_with("check_")
                    || name.starts_with("verify_")
                    || name.starts_with("expect_")
                    || name.starts_with("ensure_")
                    || name == "verify"
                    || name.starts_with("parse")
                {
                    return Some(name);
                }
            }
            None
        }
        Expr::MethodCall(mc) => {
            let method = mc.method.to_string();
            if matches!(
                method.as_str(),
                "parse" | "check" | "verify" | "validate" | "run"
            ) || method.starts_with("assert_")
                || method.starts_with("check_")
            {
                return Some(format!(".{method}()"));
            }
            None
        }
        Expr::Macro(mac) => mac
            .mac
            .path
            .segments
            .last()
            .map(|seg| format!("{}!", seg.ident)),
        _ => None,
    }
}

fn split_top_level_args(tokens: &TokenStream) -> Vec<TokenStream> {
    let mut args = Vec::new();
    let mut current = Vec::new();
    for tt in tokens.clone() {
        match &tt {
            proc_macro2::TokenTree::Punct(p) if p.as_char() == ',' => {
                args.push(current.into_iter().collect());
                current = Vec::new();
            }
            _ => current.push(tt),
        }
    }
    if !current.is_empty() {
        args.push(current.into_iter().collect());
    }
    args
}

fn check_single_assert(source: &str, tokens: &TokenStream) -> Option<String> {
    let args = split_top_level_args(tokens);
    let cond_tokens = args.first()?;
    let expr: Expr = syn::parse2(cond_tokens.clone()).ok()?;
    match &expr {
        Expr::Lit(ExprLit {
            lit: Lit::Bool(b), ..
        }) if b.value => Some("true".to_string()),
        Expr::Binary(bin) if matches!(bin.op, BinOp::Eq(_) | BinOp::Le(_) | BinOp::Ge(_)) => {
            // Only a syntactically identical pair of PURE operands is a
            // tautology. Side-effecting operands (`counter() == counter()`,
            // `iter.next() == iter.next()`) may evaluate differently and must
            // not be flagged.
            if !expr_is_pure(&bin.left) || !expr_is_pure(&bin.right) {
                return None;
            }
            let lhs_stream = crate::tokenize_span(source, bin.left.span())?;
            let rhs_stream = crate::tokenize_span(source, bin.right.span())?;
            let lhs = normalized_tokens(&lhs_stream);
            let rhs = normalized_tokens(&rhs_stream);
            (!lhs.is_empty() && lhs == rhs).then(|| format!("{lhs} == {rhs}"))
        }
        _ => None,
    }
}

fn check_binary_assert(macro_name: &str, tokens: &TokenStream) -> Option<String> {
    let args = split_top_level_args(tokens);
    if args.len() < 2 {
        return None;
    }
    // Purity gate: raw token equality alone is insufficient —
    // `assert_ne!(iter.next(), iter.next())` compares two distinct side
    // effects and is a meaningful assertion, not a tautology.
    let lhs_expr: Expr = syn::parse2(args[0].clone()).ok()?;
    let rhs_expr: Expr = syn::parse2(args[1].clone()).ok()?;
    if !expr_is_pure(&lhs_expr) || !expr_is_pure(&rhs_expr) {
        return None;
    }
    let lhs = normalized_tokens(&args[0]);
    let rhs = normalized_tokens(&args[1]);
    if !lhs.is_empty() && lhs == rhs {
        let op = if macro_name.ends_with("_eq") {
            "=="
        } else {
            "!="
        };
        return Some(format!("{lhs} {op} {rhs}"));
    }
    None
}

/// Match a wildcard binding `_` through type ascriptions and parentheses /
/// references, e.g. `let _: Result<(), Error> = verify();`.
fn pat_is_wild(pat: &Pat) -> bool {
    match pat {
        Pat::Wild(_) => true,
        Pat::Type(typed) => pat_is_wild(&typed.pat),
        Pat::Paren(paren) => pat_is_wild(&paren.pat),
        Pat::Reference(reference) => pat_is_wild(&reference.pat),
        _ => false,
    }
}

/// Heuristic purity for assertion operands: only leaf paths, literals and
/// compositions of pure expressions are considered deterministic. Calls,
/// method calls, macros, blocks, assignments, struct literals and indexing
/// are impure: `a[index]` desugars to an `Index::index` method call whose
/// implementation (or panic) may have side effects (Codex High R2 P2-5).
fn expr_is_pure(expr: &Expr) -> bool {
    match expr {
        Expr::Path(_) | Expr::Lit(_) => true,
        Expr::Field(field) => expr_is_pure(&field.base),
        Expr::Unary(unary) => expr_is_pure(&unary.expr),
        Expr::Binary(binary) => expr_is_pure(&binary.left) && expr_is_pure(&binary.right),
        Expr::Paren(paren) => expr_is_pure(&paren.expr),
        Expr::Reference(reference) => expr_is_pure(&reference.expr),
        Expr::Array(array) => array.elems.iter().all(expr_is_pure),
        Expr::Tuple(tuple) => tuple.elems.iter().all(expr_is_pure),
        _ => false,
    }
}

/// Visitor that detects any assertion-family macro anywhere inside an
/// expression (including nested in blocks, calls, or other macros' arguments
/// parsed as expressions).
struct AssertMacroFinder {
    found: bool,
}

impl<'ast> Visit<'ast> for AssertMacroFinder {
    fn visit_macro(&mut self, mac: &'ast Macro) {
        let name = mac
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string())
            .unwrap_or_default();
        if is_assert_macro_name(&name) {
            self.found = true;
            return;
        }
        visit::visit_macro(self, mac);
    }
}

/// True for the standard assertion macro families (`assert!`, `assert_eq!`,
/// `assert_ne!`, `debug_assert!`, `debug_assert_eq!`, `debug_assert_ne!`) and
/// custom `assert_*` / `debug_assert_*` macros.
fn is_assert_macro_name(name: &str) -> bool {
    matches!(name, "assert" | "debug_assert")
        || name.starts_with("assert_")
        || name.starts_with("debug_assert_")
}

/// Whether `expr` contains an assertion-family macro invocation.
fn expr_contains_assert_macro(expr: &Expr) -> bool {
    let mut finder = AssertMacroFinder { found: false };
    finder.visit_expr(expr);
    finder.found
}
