//! AST-based test-quality checks for Rust test functions.
//!
//! Catches empty test bodies, provably tautological assertions on
//! deterministic literals (`assert!(true)`, `assert!(!false)`,
//! `assert_eq!(1, 1)`, `assert_eq!((42, "a"), (42, "a"))`), tests without any
//! assertion or `#[should_panic]`, and silently discarded assertion/`Result`
//! calls. Comparisons of variables, arithmetic, fields, calls, or floats are
//! never classified as tautological (Codex High R3 P2-8).

use proc_macro2::TokenStream;
use quote_free::normalized_tokens;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprLit, ExprMethodCall, ItemFn, ItemMod, Lit, Macro, Meta, Pat, Stmt, UnOp,
};

use crate::lints::parse_meta_entries;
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
        touched_ranges,
        diagnostics: Vec::new(),
    };
    visitor.visit_file(&parsed);
    visitor.diagnostics
}

struct TestFileVisitor<'a> {
    path: &'a str,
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

/// True when a path names the test attribute in any spelling: bare `test`,
/// or a qualified path whose final segment is `test`
/// (`core::prelude::v1::test`, `std::test`).
fn path_is_test_attr(path: &syn::Path) -> bool {
    path.is_ident("test")
        || (path.segments.len() > 1 && path.segments.last().is_some_and(|seg| seg.ident == "test"))
}

/// Inspect one payload meta of a `#[cfg_attr(cond, ...)]` attribute. A
/// `Meta::Path` is the applied attribute itself; a nested `cfg_attr(...)`
/// list is recursed into with its condition argument skipped (Codex High R3
/// P2-7).
fn meta_payload_is_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path_is_test_attr(path),
        Meta::List(list) => {
            if !list.path.is_ident("cfg_attr") {
                return false;
            }
            let Ok(entries) = parse_meta_entries(&list.tokens) else {
                return false;
            };
            // entries[0] is the cfg condition; only the remaining entries are
            // the attributes applied when the condition holds.
            entries.iter().skip(1).any(meta_payload_is_test)
        }
        Meta::NameValue(_) => false,
    }
}

fn is_test_attr(attr: &Attribute) -> bool {
    if path_is_test_attr(attr.path()) {
        return true;
    }
    // `#[cfg_attr(<cond>, test)]` and
    // `#[cfg_attr(all(unix, not(miri)), core::prelude::v1::test)]` discover
    // the test attribute inside the conditional payload. The cfg condition
    // itself (e.g. `cfg_attr(test, ...)`) is never mistaken for the test
    // attribute because only payload arguments after the condition are read.
    if attr.path().is_ident("cfg_attr")
        && let Meta::List(list) = &attr.meta
    {
        let Ok(entries) = parse_meta_entries(&list.tokens) else {
            return false;
        };
        return entries.iter().skip(1).any(meta_payload_is_test);
    }
    false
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
    test_name: &'a str,
    meaningful_checks: usize,
    swallowed_calls: Vec<(usize, usize, String)>,
    diagnostics: Vec<Diagnostic>,
}

impl<'ast> Visit<'ast> for BodyInspector<'_> {
    fn visit_item_fn(&mut self, _node: &'ast ItemFn) {
        // Codex High R3 P2-7: a nested `fn` item is a separate definition
        // that is not executed by the enclosing test; assertions inside it
        // must not count toward the enclosing test's check count.
    }

    fn visit_item_mod(&mut self, _node: &'ast ItemMod) {
        // Nested modules (and the test functions they contain) are separate
        // items, not checks performed by the enclosing test body.
    }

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
                if let Some(reason) = check_single_assert(&mac.tokens) {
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

    fn visit_expr_closure(&mut self, _node: &'ast syn::ExprClosure) {
        // Codex High R3 P2-7: an uncalled closure (`let _c = || assert!(..);`
        // or `let _f = || { assert!(..); };`) never executes its body as part
        // of the enclosing test, so assertions inside it contribute zero
        // meaningful checks. The immediately-invoked closure case is handled
        // explicitly in `visit_expr_call`, which walks the closure body via
        // the recursion free function (bypassing this no-op override).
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

        // Codex High R3 P2-7: recognize an immediately-invoked closure,
        // including a parenthesized callee (`(|| { assert!(..); })()` and
        // `((|| assert!(..)))()`). Its body DOES execute, so walk the closure
        // body and the call arguments explicitly; the generic call walk would
        // re-enter the `visit_expr_closure` no-op override.
        let mut callee = node.func.as_ref();
        while let Expr::Paren(paren) = callee {
            callee = &paren.expr;
        }
        if let Expr::Closure(closure) = callee {
            visit::visit_expr_closure(self, closure);
            for arg in &node.args {
                self.visit_expr(arg);
            }
            return;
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

/// Audit a single-argument `assert!` / `debug_assert!` condition for a
/// provably tautological literal (Codex High R3 P2-8). Only bool literals and
/// boolean-`not` of bool literals are flagged: `assert!(true)`,
/// `assert!(false)`, `assert!(!true)`, `assert!(!false)`. Comparisons such as
/// `assert!(x == x)` are NOT provably tautological here (overloaded `PartialEq`
/// or side-effecting operands) and are left to the ordinary check count.
fn check_single_assert(tokens: &TokenStream) -> Option<String> {
    let args = split_top_level_args(tokens);
    let cond_tokens = args.first()?;
    let expr: Expr = syn::parse2(cond_tokens.clone()).ok()?;
    match &expr {
        Expr::Lit(ExprLit {
            lit: Lit::Bool(b), ..
        }) => Some(b.value.to_string()),
        Expr::Unary(unary) => match unary.op {
            UnOp::Not(_) => match unary.expr.as_ref() {
                Expr::Lit(ExprLit {
                    lit: Lit::Bool(b), ..
                }) => Some(format!("!{}", b.value)),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn check_binary_assert(macro_name: &str, tokens: &TokenStream) -> Option<String> {
    let args = split_top_level_args(tokens);
    if args.len() < 2 {
        return None;
    }
    // Codex High R3 P2-8: tautology requires BOTH sides to be syntactically
    // identical AND provably deterministic / reflexive literals. Variables
    // (`x`), arithmetic (`a + b`), negated variables (`-x`), field accesses,
    // calls, and float literals (NaN != NaN, overloaded operators) never
    // qualify, even when the raw token streams are identical.
    let lhs_expr: Expr = syn::parse2(args[0].clone()).ok()?;
    let rhs_expr: Expr = syn::parse2(args[1].clone()).ok()?;
    if !is_deterministic_literal_expr(&lhs_expr) || !is_deterministic_literal_expr(&rhs_expr) {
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

/// Strict syntactic determinism / reflexivity gate for tautological assertion
/// operands (Codex High R3 P2-8).
///
/// Accepted shapes are literal values that cannot invoke overloaded operators
/// or evaluate to a non-reflexive value: every [`Lit`] except float literals
/// (`1.0` may be `NaN`), negation of an integer literal (`-1`), boolean `!`
/// of a bool literal (`!true`), and transparent compositions — parentheses,
/// references, tuples and arrays whose elements recursively satisfy the same
/// predicate.
///
/// Variables (`x`), unary ops on non-literals (`-x`), binary expressions
/// (`a + b`), field accesses (`s.x`), calls (`foo()`), indexing and float
/// literals are NOT provably deterministic/reflexive and therefore never
/// qualify as tautological.
fn is_deterministic_literal_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(ExprLit { lit, .. }) => !matches!(lit, Lit::Float(_)),
        Expr::Unary(unary) => match unary.op {
            UnOp::Neg(_) => matches!(
                unary.expr.as_ref(),
                Expr::Lit(ExprLit {
                    lit: Lit::Int(_),
                    ..
                })
            ),
            UnOp::Not(_) => matches!(
                unary.expr.as_ref(),
                Expr::Lit(ExprLit {
                    lit: Lit::Bool(_),
                    ..
                })
            ),
            _ => false,
        },
        Expr::Paren(paren) => is_deterministic_literal_expr(&paren.expr),
        Expr::Reference(reference) => is_deterministic_literal_expr(&reference.expr),
        Expr::Tuple(tuple) => tuple.elems.iter().all(is_deterministic_literal_expr),
        Expr::Array(array) => array.elems.iter().all(is_deterministic_literal_expr),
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
