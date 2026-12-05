//! The token tree around `syn`: item kinds, the units a file splits into,
//! and the wrappers and holes that keep every `syn` call inside the token
//! budget.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Delimiter, Spacing, Span, TokenStream, TokenTree};

use super::{MAX_NESTING, MAX_SYN_TOKENS};

/// `inner` with its body replaced by `stream`, keeping its delimiter and span.
fn rebuilt(inner: &proc_macro2::Group, stream: TokenStream) -> TokenTree {
    let mut emptied = proc_macro2::Group::new(inner.delimiter(), stream);
    emptied.set_span(inner.span());
    TokenTree::Group(emptied)
}

/// The deepest group nesting of lexed tokens, iteratively.
pub(super) fn group_depth(tokens: &[TokenTree]) -> usize {
    let mut deepest = 0;
    let mut pending: Vec<(TokenStream, usize)> = tokens
        .iter()
        .filter_map(|token| match token {
            TokenTree::Group(group) => Some((group.stream(), 1)),
            _ => None,
        })
        .collect();
    while let Some((stream, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        if depth > MAX_NESTING {
            break;
        }
        for token in stream {
            if let TokenTree::Group(group) = token {
                pending.push((group.stream(), depth + 1));
            }
        }
    }
    deepest
}

/// Words that never name a macro: Rust's keywords, reserved and contextual
/// ones. `name!(…)` is a macro call only when `name` is none of them (in
/// `if !(…)` the group is parsed).
const NOT_MACRO_NAMES: [&str; 54] = [
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "typeof", "unsized", "virtual", "yield", "try", "gen", "union", "default",
];

pub(super) fn punct_is(token: Option<&TokenTree>, ch: char) -> bool {
    matches!(token, Some(TokenTree::Punct(punct)) if punct.as_char() == ch)
}

pub(super) fn ident_is(token: Option<&TokenTree>, word: &str) -> bool {
    matches!(token, Some(TokenTree::Ident(ident)) if ident == word)
}

fn is_macro_body_after(
    b1: Option<&TokenTree>,
    b2: Option<&TokenTree>,
    b3: Option<&TokenTree>,
    b4: Option<&TokenTree>,
) -> bool {
    let named = |token: Option<&TokenTree>| {
        matches!(token, Some(TokenTree::Ident(ident))
            if !NOT_MACRO_NAMES.iter().any(|kw| ident == kw))
    };
    // `'a !(…)`: a label or lifetime (`break 'a !(…)`, `&'a !`), no macro.
    (punct_is(b1, '!') && !punct_is(b3, '\'') && named(b2))
        || (punct_is(b2, '!') && ident_is(b3, "macro_rules") && !punct_is(b4, '\'') && named(b1))
}

/// Whether `tokens[at]`, a group, is a macro call's body: after `name !`
/// (`name` not a keyword) or `macro_rules ! name`.
fn macro_body_at(tokens: &[TokenTree], at: usize) -> bool {
    let before = |back: usize| at.checked_sub(back).and_then(|index| tokens.get(index));
    is_macro_body_after(before(1), before(2), before(3), before(4))
}

/// A group's place in its file: its span's start and end.
pub(super) type SpanKey = (usize, usize, usize, usize);

pub(super) fn span_key(span: Span) -> SpanKey {
    let (start, end) = (span.start(), span.end());
    (start.line, start.column, end.line, end.column)
}

/// `tokens` with every macro call's body emptied (its span kept), returning
/// the rebuilt stream alongside its exact total token count (leaves + groups)
/// so callers avoid a second pass over the emitted tree. One level of
/// recursion per bracket: at most [`MAX_NESTING`].
pub(super) fn strip_macro_bodies(
    tokens: &[TokenTree],
    bodies: &mut BTreeMap<SpanKey, TokenStream>,
    attribute: bool,
    in_attributes: &mut BTreeSet<SpanKey>,
) -> (TokenStream, usize) {
    let mut total = 0_usize;
    let stream = tokens
        .iter()
        .enumerate()
        .map(|(at, token)| {
            total += 1;
            match token {
                TokenTree::Group(inner) => {
                    let before =
                        |back: usize| at.checked_sub(back).and_then(|index| tokens.get(index));
                    let attribute = attribute
                        || (inner.delimiter() == Delimiter::Bracket
                            && (punct_is(before(1), '#')
                                || (punct_is(before(1), '!') && punct_is(before(2), '#'))));
                    let inner_stream = if macro_body_at(tokens, at) {
                        bodies.insert(span_key(inner.span()), inner.stream());
                        if attribute {
                            in_attributes.insert(span_key(inner.span()));
                        }
                        TokenStream::new()
                    } else {
                        let content: Vec<TokenTree> = inner.stream().into_iter().collect();
                        let (stripped, sub_count) =
                            strip_macro_bodies(&content, bodies, attribute, in_attributes);
                        total += sub_count;
                        stripped
                    };
                    rebuilt(inner, inner_stream)
                }
                other => other.clone(),
            }
        })
        .collect();
    (stream, total)
}

/// The tokens `syn` would read in `tokens`: each leaf and each group, a
/// macro call's body counting once. Iterative, streaming inner groups via a
/// 4-token lookbehind window without intermediate `Vec` allocations.
pub(super) fn budget(tokens: &[TokenTree]) -> usize {
    let mut count = 0;
    let mut pending: Vec<TokenStream> = Vec::new();
    for (at, token) in tokens.iter().enumerate() {
        count += 1;
        if let TokenTree::Group(group) = token
            && !macro_body_at(tokens, at)
        {
            pending.push(group.stream());
        }
    }
    while let Some(stream) = pending.pop() {
        let mut b1: Option<TokenTree> = None;
        let mut b2: Option<TokenTree> = None;
        let mut b3: Option<TokenTree> = None;
        let mut b4: Option<TokenTree> = None;
        for token in stream {
            count += 1;
            if let TokenTree::Group(ref group) = token
                && !is_macro_body_after(b1.as_ref(), b2.as_ref(), b3.as_ref(), b4.as_ref())
            {
                pending.push(group.stream());
            }
            b4 = b3;
            b3 = b2;
            b2 = b1;
            b1 = Some(token);
        }
    }
    count
}

/// What a run of tokens is read as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Body {
    /// A file's or inline module's items.
    Module,
    /// An `impl` block's items.
    Impl,
    /// A trait's items.
    Trait,
    /// A block's statements.
    Block,
    /// A `match`'s arms.
    Arms,
    /// A struct literal's fields.
    Fields,
    /// A struct or union definition's fields.
    FieldDefs,
    /// An enum's variants.
    Variants,
    /// Comma-separated expressions (call arguments, array elements).
    Elements,
    /// A `where` clause's predicates.
    Predicates,
    /// An `extern "…" {…}` block's foreign items.
    Foreign,
}

/// The kind of item a run of tokens declares, from its first keyword after
/// attributes, visibility and qualifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Mod,
    Impl,
    Trait,
    Fn,
    Struct,
    Enum,
    Union,
    /// An `extern "…" {…}` block.
    Foreign,
    Other,
}

pub(super) fn item_kind(tokens: &[TokenTree]) -> Kind {
    let mut external = false;
    for token in tokens {
        match token {
            TokenTree::Punct(punct) if matches!(punct.as_char(), '#' | '!') => {}
            TokenTree::Group(group) if group.delimiter() != Delimiter::Brace => {}
            TokenTree::Literal(_) => {}
            TokenTree::Ident(ident) => match ident.to_string().as_str() {
                "pub" | "unsafe" | "async" | "const" | "default" | "safe" => {}
                "extern" => external = true,
                "mod" => return Kind::Mod,
                "impl" => return Kind::Impl,
                "trait" => return Kind::Trait,
                "fn" => return Kind::Fn,
                "struct" => return Kind::Struct,
                "enum" => return Kind::Enum,
                "union" => return Kind::Union,
                _ => return Kind::Other,
            },
            _ => break,
        }
    }
    if external
        && tokens.iter().all(|token| match token {
            TokenTree::Group(group) => group.delimiter() != Delimiter::Brace,
            _ => true,
        })
    {
        Kind::Foreign
    } else {
        Kind::Other
    }
}

/// Whether a `{…}` group followed by `next` is still inside its statement
/// or item: `else`, `as`, or an operator (`.`, `?`, `=`, `+`, …) follows.
fn continues_after_brace(next: &TokenTree) -> bool {
    match next {
        TokenTree::Ident(ident) => ident == "else" || ident == "as",
        TokenTree::Punct(punct) => ".?+-*/%^&|=<>!:".contains(punct.as_char()),
        _ => false,
    }
}

/// The units of a body: inner attributes, statements or items (each to
/// its `;` or to a `{…}` that ends it), arms, fields, variants, elements or
/// predicates (each to its `,`; in field definitions, variants and `where`
/// predicates, past the `,` inside `<…>`).
pub(super) fn split(tokens: &[TokenTree], body: Body) -> Vec<&[TokenTree]> {
    let by_comma = matches!(
        body,
        Body::Arms
            | Body::Fields
            | Body::FieldDefs
            | Body::Variants
            | Body::Elements
            | Body::Predicates
    );
    // Types: a `,` inside `<…>` separates nothing.
    let typed = matches!(body, Body::FieldDefs | Body::Variants | Body::Predicates);
    let mut units = Vec::new();
    let (mut start, mut at, mut angles) = (0, 0, 0usize);
    // The kind of item the unit from `start` declares, read once: a later
    // `{…}` in the unit cannot change it.
    let mut kind: Option<Kind> = None;
    while at < tokens.len() {
        let mut end = None;
        // An inner attribute (`#![doc = "…"]`, a `//!` line) is a unit of
        // its own: a file's may run to thousands of tokens.
        if at == start
            && punct_is(tokens.get(at), '#')
            && punct_is(tokens.get(at + 1), '!')
            && matches!(tokens.get(at + 2), Some(TokenTree::Group(inner)) if inner.delimiter() == Delimiter::Bracket)
        {
            units.push(&tokens[at..at + 3]);
            at += 3;
            start = at;
            continue;
        }
        match &tokens[at] {
            TokenTree::Punct(punct) if punct.as_char() == ';' && !by_comma => end = Some(at),
            TokenTree::Punct(punct) if punct.as_char() == ',' && by_comma && angles == 0 => {
                end = Some(at);
            }
            TokenTree::Punct(punct) if typed && punct.as_char() == '<' => {
                angles += 1;
            }
            TokenTree::Punct(punct)
                if typed
                    && punct.as_char() == '>'
                    && !punct_is(at.checked_sub(1).and_then(|i| tokens.get(i)), '-') =>
            {
                angles = angles.saturating_sub(1);
            }
            TokenTree::Group(group)
                if group.delimiter() == Delimiter::Brace
                    && matches!(
                        body,
                        Body::Module
                            | Body::Impl
                            | Body::Trait
                            | Body::Block
                            | Body::Arms
                            | Body::Foreign
                    ) =>
            {
                match tokens.get(at + 1) {
                    Some(next)
                        if punct_is(Some(next), ';')
                            || (body == Body::Arms && punct_is(Some(next), ',')) =>
                    {
                        at += 1;
                        end = Some(at);
                    }
                    // An item's body ends it, whatever follows: in a
                    // block, `mod m {…} ::a::b(…)` is two statements.
                    Some(next)
                        if continues_after_brace(next)
                            && (body == Body::Arms
                                || *kind.get_or_insert_with(|| item_kind(&tokens[start..at]))
                                    == Kind::Other) => {}
                    _ => end = Some(at),
                }
            }
            _ => {}
        }
        if let Some(end) = end {
            units.push(&tokens[start..=end]);
            start = end + 1;
            kind = None;
        }
        at += 1;
    }
    if start < tokens.len() {
        units.push(&tokens[start..]);
    }
    units
}

/// Whether reading `item` whole leaves its outer attributes unvisited, as
/// `Collector::visit_item` does for a module, a `use` and an `extern crate`.
pub(super) fn attributes_unvisited(item: &[TokenTree]) -> bool {
    let words: Vec<String> = item
        .iter()
        .map_while(|token| match token {
            TokenTree::Ident(word) => Some(word.to_string()),
            TokenTree::Group(inner) if inner.delimiter() == Delimiter::Parenthesis => {
                Some(String::new())
            }
            _ => None,
        })
        .filter(|word| !word.is_empty() && word != "pub" && word != "unsafe")
        .take(2)
        .collect();
    match words.first().map(String::as_str) {
        Some("mod" | "use") => true,
        Some("extern") => words.get(1).is_some_and(|word| word == "crate"),
        _ => false,
    }
}

/// The outer attributes a unit over the budget can shed: all but those
/// the reader decides on (`cfg`, `cfg_attr`, `path`, and any ending in
/// `test`), as `(moved, the unit without them)`; `None` when there is none
/// to move.
pub(super) fn movable_attributes(unit: &[TokenTree]) -> Option<(Vec<TokenTree>, Vec<TokenTree>)> {
    let mut moved = Vec::new();
    let mut kept = Vec::new();
    let mut at = 0;
    while punct_is(unit.get(at), '#')
        && matches!(unit.get(at + 1), Some(TokenTree::Group(inner)) if inner.delimiter() == Delimiter::Bracket)
    {
        let Some(TokenTree::Group(inner)) = unit.get(at + 1) else {
            break;
        };
        let words: Vec<String> = inner
            .stream()
            .into_iter()
            .take_while(|token| matches!(token, TokenTree::Ident(_) | TokenTree::Punct(_)))
            .filter_map(|token| match token {
                TokenTree::Ident(word) => Some(word.to_string()),
                _ => None,
            })
            .collect();
        let deciding = matches!(
            words.first().map(String::as_str),
            Some("cfg" | "cfg_attr" | "path")
        ) || words.last().is_some_and(|word| word == "test");
        let target = if deciding { &mut kept } else { &mut moved };
        target.extend(unit[at..at + 2].iter().cloned());
        at += 2;
    }
    if moved.is_empty() {
        return None;
    }
    kept.extend(unit[at..].iter().cloned());
    Some((moved, kept))
}

/// `fn __CodegraphHolder() where predicates {}`.
pub(super) fn predicates_holder(predicates: TokenStream) -> TokenStream {
    [ident("fn"), ident(HOLDER)]
        .into_iter()
        .chain([
            group(Delimiter::Parenthesis, TokenStream::new()),
            ident("where"),
        ])
        .chain(predicates)
        .chain([group(Delimiter::Brace, TokenStream::new())])
        .collect()
}

/// The outer attributes (`#[…]` pairs) `tokens` starts with.
pub(super) fn leading_attributes(tokens: &[TokenTree]) -> &[TokenTree] {
    let mut at = 0;
    while punct_is(tokens.get(at), '#')
        && matches!(tokens.get(at + 1), Some(TokenTree::Group(inner)) if inner.delimiter() == Delimiter::Bracket)
    {
        at += 2;
    }
    &tokens[..at]
}

/// `attributes struct __CodegraphHolder;`: outer attributes on an item
/// `syn` can read them on.
pub(super) fn attribute_holder(attributes: &[TokenTree]) -> TokenStream {
    attributes
        .iter()
        .cloned()
        .chain([ident("struct"), ident(HOLDER)])
        .chain([TokenTree::Punct(proc_macro2::Punct::new(
            ';',
            Spacing::Alone,
        ))])
        .collect()
}

/// The name a wrapper gives what it wraps; never visited.
pub(super) const HOLDER: &str = "__CodegraphHolder";

pub(super) fn ident(word: &str) -> TokenTree {
    TokenTree::Ident(proc_macro2::Ident::new(word, Span::call_site()))
}

pub(super) fn group(delimiter: Delimiter, stream: TokenStream) -> TokenTree {
    TokenTree::Group(proc_macro2::Group::new(delimiter, stream))
}

/// `words { inner }`.
pub(super) fn wrapped(words: &[&str], inner: TokenStream) -> TokenStream {
    words
        .iter()
        .map(|word| ident(word))
        .chain([group(Delimiter::Brace, inner)])
        .collect()
}

pub(super) fn stream_of(tokens: &[TokenTree]) -> TokenStream {
    tokens.iter().cloned().collect()
}

/// `tokens` with each outermost `{…}` that is no macro call's body emptied,
/// looking through `(…)` and `[…]`; the bodies taken out are pushed to
/// `holes` in order.
pub(super) fn hollow_braces(
    tokens: &[TokenTree],
    holes: &mut Vec<(TokenStream, Body)>,
) -> Vec<TokenTree> {
    tokens
        .iter()
        .enumerate()
        .map(|(at, token)| match token {
            TokenTree::Group(inner) if !macro_body_at(tokens, at) => {
                let stream = if inner.delimiter() == Delimiter::Brace {
                    let content: Vec<TokenTree> = inner.stream().into_iter().collect();
                    let kind = hole_kind(&content);
                    holes.push((inner.stream(), kind));
                    TokenStream::new()
                } else {
                    let content: Vec<TokenTree> = inner.stream().into_iter().collect();
                    hollow_braces(&content, holes).into_iter().collect()
                };
                rebuilt(inner, stream)
            }
            other => other.clone(),
        })
        .collect()
}

/// `tokens` with its largest `(…)` and `[…]` groups (no macro call's
/// body) emptied, largest first, until it fits [`MAX_SYN_TOKENS`]; their
/// contents, read as elements, are pushed to `holes`.
pub(super) fn hollow_lists(
    tokens: &[TokenTree],
    holes: &mut Vec<(TokenStream, Body)>,
) -> Vec<TokenTree> {
    let mut tokens = tokens.to_vec();
    let mut sizes: Vec<(usize, usize)> = tokens
        .iter()
        .enumerate()
        .filter_map(|(at, token)| match token {
            TokenTree::Group(inner)
                if inner.delimiter() != Delimiter::Brace && !macro_body_at(&tokens, at) =>
            {
                let content: Vec<TokenTree> = inner.stream().into_iter().collect();
                Some((budget(&content), at))
            }
            _ => None,
        })
        .collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let mut total = budget(&tokens);
    for (size, at) in sizes {
        if total <= MAX_SYN_TOKENS {
            break;
        }
        if let TokenTree::Group(inner) = &tokens[at] {
            holes.push((inner.stream(), Body::Elements));
            tokens[at] = rebuilt(inner, TokenStream::new());
            total -= size;
        }
    }
    tokens
}

/// How to read a `{…}` taken out of a statement: arms if it has a
/// top-level `=>`; struct-literal fields if it has a top-level `,` and no
/// `;`, or starts `name:`; else statements.
fn hole_kind(tokens: &[TokenTree]) -> Body {
    let top = |ch: char| tokens.iter().any(|token| punct_is(Some(token), ch));
    let arrow = tokens
        .windows(2)
        .any(|pair| punct_is(Some(&pair[0]), '=') && punct_is(Some(&pair[1]), '>'));
    let named_field = matches!(tokens.first(), Some(TokenTree::Ident(_)))
        && matches!(tokens.get(1), Some(TokenTree::Punct(punct))
            if punct.as_char() == ':' && punct.spacing() == Spacing::Alone);
    if arrow {
        Body::Arms
    } else if (top(',') && !top(';')) || named_field {
        Body::Fields
    } else {
        Body::Block
    }
}

/// Where a long flat run of tokens may be cut without cutting a path or a
/// type apart, and the length of the separator there: at `;`, at a `||` or
/// `&&` after a value, at an assignment's `=`, at `=>`, at a `{}` (a body
/// taken out), and before the keywords that start an expression's part.
pub(super) fn segment_cut(tokens: &[TokenTree], at: usize) -> Option<usize> {
    let before = at.checked_sub(1).and_then(|index| tokens.get(index));
    let value_before = matches!(before, Some(TokenTree::Ident(_) | TokenTree::Literal(_)))
        || matches!(before, Some(TokenTree::Group(group)) if group.delimiter() != Delimiter::Brace)
        || punct_is(before, '?');
    match &tokens[at] {
        TokenTree::Punct(punct) => {
            let joint_with =
                |ch: char| punct.spacing() == Spacing::Joint && punct_is(tokens.get(at + 1), ch);
            let after_joint =
                matches!(before, Some(TokenTree::Punct(p)) if p.spacing() == Spacing::Joint);
            match punct.as_char() {
                ';' => Some(1),
                '|' if value_before && joint_with('|') => Some(2),
                '&' if value_before && joint_with('&') => Some(2),
                '=' if joint_with('>') => Some(2),
                '=' if punct.spacing() == Spacing::Alone && !after_joint => Some(1),
                _ => None,
            }
        }
        TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => Some(1),
        TokenTree::Ident(word) => SEGMENT_KEYWORDS
            .iter()
            .any(|keyword| word == keyword)
            .then_some(0),
        _ => None,
    }
}

/// Keywords a segment starts at; all but `let` are dropped from it.
pub(super) const SEGMENT_KEYWORDS: [&str; 9] = [
    "let", "if", "else", "while", "match", "return", "in", "for", "loop",
];
