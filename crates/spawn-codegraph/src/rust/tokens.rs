//! Token-tree splitting, macro-body stripping, token-budget counting, and syn wrapper helpers.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Delimiter, Spacing, Span, TokenStream, TokenTree};

use super::{MAX_NESTING, MAX_SYN_TOKENS};

pub(super) const HOLDER: &str = "__CodegraphHolder";
pub(super) const SEGMENT_KEYWORDS: [&str; 9] = [
    "let", "if", "else", "while", "match", "return", "in", "for", "loop",
];
const NOT_MACRO_NAMES: [&str; 54] = [
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "abstract", "become", "box", "do", "final", "macro",
    "override", "priv", "typeof", "unsized", "virtual", "yield", "try", "gen", "union", "default",
];

pub(super) fn rebuilt(inner: &proc_macro2::Group, stream: TokenStream) -> TokenTree {
    let mut g = proc_macro2::Group::new(inner.delimiter(), stream);
    g.set_span(inner.span());
    TokenTree::Group(g)
}

pub(super) fn punct_alone(ch: char) -> TokenTree {
    TokenTree::Punct(proc_macro2::Punct::new(ch, Spacing::Alone))
}

pub(super) fn punct_is(token: Option<&TokenTree>, ch: char) -> bool {
    matches!(token, Some(TokenTree::Punct(p)) if p.as_char() == ch)
}

pub(super) fn ident_is(token: Option<&TokenTree>, word: &str) -> bool {
    matches!(token, Some(TokenTree::Ident(i)) if i == word)
}

pub(super) fn ident(word: &str) -> TokenTree {
    TokenTree::Ident(proc_macro2::Ident::new(word, Span::call_site()))
}

pub(super) fn group(delimiter: Delimiter, stream: TokenStream) -> TokenTree {
    TokenTree::Group(proc_macro2::Group::new(delimiter, stream))
}

pub(super) fn wrapped(words: &[&str], inner: TokenStream) -> TokenStream {
    words
        .iter()
        .map(|w| ident(w))
        .chain([group(Delimiter::Brace, inner)])
        .collect()
}

pub(super) fn stream_of(tokens: &[TokenTree]) -> TokenStream {
    tokens.iter().cloned().collect()
}

pub(super) fn group_depth(tokens: &[TokenTree]) -> usize {
    let (mut deepest, mut pending) = (0, Vec::new());
    for t in tokens {
        if let TokenTree::Group(g) = t {
            pending.push((g.stream(), 1));
        }
    }
    while let Some((stream, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        if depth > MAX_NESTING {
            break;
        }
        for token in stream {
            if let TokenTree::Group(g) = token {
                pending.push((g.stream(), depth + 1));
            }
        }
    }
    deepest
}

fn is_macro_body_after(
    b1: Option<&TokenTree>,
    b2: Option<&TokenTree>,
    b3: Option<&TokenTree>,
    b4: Option<&TokenTree>,
) -> bool {
    let named = |t: Option<&TokenTree>| matches!(t, Some(TokenTree::Ident(i)) if !NOT_MACRO_NAMES.iter().any(|kw| i == kw));
    (punct_is(b1, '!') && !punct_is(b3, '\'') && named(b2))
        || (punct_is(b2, '!') && ident_is(b3, "macro_rules") && !punct_is(b4, '\'') && named(b1))
}

fn macro_body_at(tokens: &[TokenTree], at: usize) -> bool {
    let before = |back: usize| at.checked_sub(back).and_then(|i| tokens.get(i));
    is_macro_body_after(before(1), before(2), before(3), before(4))
}

pub(super) type SpanKey = (usize, usize, usize, usize);

pub(super) fn span_key(span: Span) -> SpanKey {
    let (s, e) = (span.start(), span.end());
    (s.line, s.column, e.line, e.column)
}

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
            let TokenTree::Group(inner) = token else {
                return token.clone();
            };
            let before = |back: usize| at.checked_sub(back).and_then(|i| tokens.get(i));
            let attr = attribute
                || (inner.delimiter() == Delimiter::Bracket
                    && (punct_is(before(1), '#')
                        || (punct_is(before(1), '!') && punct_is(before(2), '#'))));
            let inner_stream = if macro_body_at(tokens, at) {
                let key = span_key(inner.span());
                bodies.insert(key, inner.stream());
                if attr {
                    in_attributes.insert(key);
                }
                TokenStream::new()
            } else {
                let content: Vec<TokenTree> = inner.stream().into_iter().collect();
                let (stripped, sub) = strip_macro_bodies(&content, bodies, attr, in_attributes);
                total += sub;
                stripped
            };
            rebuilt(inner, inner_stream)
        })
        .collect();
    (stream, total)
}

pub(super) fn budget(tokens: &[TokenTree]) -> usize {
    let (mut count, mut pending) = (0, Vec::new());
    for (at, token) in tokens.iter().enumerate() {
        count += 1;
        if let TokenTree::Group(g) = token
            && !macro_body_at(tokens, at)
        {
            pending.push(g.stream());
        }
    }
    while let Some(stream) = pending.pop() {
        let mut b: [Option<TokenTree>; 4] = [None, None, None, None];
        for token in stream {
            count += 1;
            if let TokenTree::Group(ref g) = token
                && !is_macro_body_after(b[0].as_ref(), b[1].as_ref(), b[2].as_ref(), b[3].as_ref())
            {
                pending.push(g.stream());
            }
            b.rotate_right(1);
            b[0] = Some(token);
        }
    }
    count
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Body {
    Module,
    Impl,
    Trait,
    Block,
    Arms,
    Fields,
    FieldDefs,
    Variants,
    Elements,
    Predicates,
    Foreign,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Mod,
    Impl,
    Trait,
    Fn,
    Struct,
    Enum,
    Union,
    Foreign,
    Other,
}

pub(super) fn item_kind(tokens: &[TokenTree]) -> Kind {
    let mut external = false;
    for token in tokens {
        match token {
            TokenTree::Punct(p) if matches!(p.as_char(), '#' | '!') => {}
            TokenTree::Group(g) if g.delimiter() != Delimiter::Brace => {}
            TokenTree::Literal(_) => {}
            TokenTree::Ident(i) => match i.to_string().as_str() {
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
        && tokens
            .iter()
            .all(|t| !matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Brace))
    {
        Kind::Foreign
    } else {
        Kind::Other
    }
}

fn continues_after_brace(next: &TokenTree) -> bool {
    match next {
        TokenTree::Ident(i) => i == "else" || i == "as",
        TokenTree::Punct(p) => ".?+-*/%^&|=<>!:".contains(p.as_char()),
        _ => false,
    }
}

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
    let typed = matches!(body, Body::FieldDefs | Body::Variants | Body::Predicates);
    let brace_ends = matches!(
        body,
        Body::Module | Body::Impl | Body::Trait | Body::Block | Body::Arms | Body::Foreign
    );
    let (mut units, mut start, mut at, mut angles, mut kind) = (Vec::new(), 0, 0, 0usize, None);
    while at < tokens.len() {
        if at == start
            && punct_is(tokens.get(at), '#')
            && punct_is(tokens.get(at + 1), '!')
            && matches!(tokens.get(at + 2), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Bracket)
        {
            units.push(&tokens[at..at + 3]);
            at += 3;
            start = at;
            continue;
        }
        let mut end = None;
        match &tokens[at] {
            TokenTree::Punct(p) if p.as_char() == ';' && !by_comma => end = Some(at),
            TokenTree::Punct(p) if p.as_char() == ',' && by_comma && angles == 0 => end = Some(at),
            TokenTree::Punct(p) if typed && p.as_char() == '<' => angles += 1,
            TokenTree::Punct(p)
                if typed
                    && p.as_char() == '>'
                    && !punct_is(at.checked_sub(1).and_then(|i| tokens.get(i)), '-') =>
            {
                angles = angles.saturating_sub(1);
            }
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace && brace_ends => {
                match tokens.get(at + 1) {
                    Some(next)
                        if punct_is(Some(next), ';')
                            || (body == Body::Arms && punct_is(Some(next), ',')) =>
                    {
                        at += 1;
                        end = Some(at);
                    }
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

pub(super) fn attributes_unvisited(item: &[TokenTree]) -> bool {
    let words: Vec<String> = item
        .iter()
        .map_while(|t| match t {
            TokenTree::Ident(w) => Some(w.to_string()),
            TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis => Some(String::new()),
            _ => None,
        })
        .filter(|w| !w.is_empty() && w != "pub" && w != "unsafe")
        .take(2)
        .collect();
    matches!(words.first().map(String::as_str), Some("mod" | "use"))
        || (words.first().map(String::as_str) == Some("extern")
            && words.get(1).is_some_and(|w| w == "crate"))
}

pub(super) fn leading_attributes(tokens: &[TokenTree]) -> &[TokenTree] {
    let mut at = 0;
    while punct_is(tokens.get(at), '#')
        && matches!(tokens.get(at + 1), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Bracket)
    {
        at += 2;
    }
    &tokens[..at]
}

pub(super) fn movable_attributes(unit: &[TokenTree]) -> Option<(Vec<TokenTree>, Vec<TokenTree>)> {
    let (mut moved, mut kept) = (Vec::new(), Vec::new());
    let lead = leading_attributes(unit);
    for pair in lead.chunks_exact(2) {
        let TokenTree::Group(inner) = &pair[1] else {
            break;
        };
        let words: Vec<String> = inner
            .stream()
            .into_iter()
            .take_while(|t| matches!(t, TokenTree::Ident(_) | TokenTree::Punct(_)))
            .filter_map(|t| match t {
                TokenTree::Ident(w) => Some(w.to_string()),
                _ => None,
            })
            .collect();
        let deciding = matches!(
            words.first().map(String::as_str),
            Some("cfg" | "cfg_attr" | "path")
        ) || words.last().is_some_and(|w| w == "test");
        if deciding { &mut kept } else { &mut moved }.extend(pair.iter().cloned());
    }
    if moved.is_empty() {
        return None;
    }
    kept.extend(unit[lead.len()..].iter().cloned());
    Some((moved, kept))
}

pub(super) fn predicates_holder(predicates: TokenStream) -> TokenStream {
    [
        ident("fn"),
        ident(HOLDER),
        group(Delimiter::Parenthesis, TokenStream::new()),
        ident("where"),
    ]
    .into_iter()
    .chain(predicates)
    .chain([group(Delimiter::Brace, TokenStream::new())])
    .collect()
}

pub(super) fn attribute_holder(attributes: &[TokenTree]) -> TokenStream {
    attributes
        .iter()
        .cloned()
        .chain([ident("struct"), ident(HOLDER), punct_alone(';')])
        .collect()
}

pub(super) fn hollow_braces(
    tokens: &[TokenTree],
    holes: &mut Vec<(TokenStream, Body)>,
) -> Vec<TokenTree> {
    tokens
        .iter()
        .enumerate()
        .map(|(at, token)| match token {
            TokenTree::Group(inner) if !macro_body_at(tokens, at) => {
                let content: Vec<TokenTree> = inner.stream().into_iter().collect();
                let stream = if inner.delimiter() == Delimiter::Brace {
                    holes.push((inner.stream(), hole_kind(&content)));
                    TokenStream::new()
                } else {
                    hollow_braces(&content, holes).into_iter().collect()
                };
                rebuilt(inner, stream)
            }
            other => other.clone(),
        })
        .collect()
}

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

fn hole_kind(tokens: &[TokenTree]) -> Body {
    let top = |ch: char| tokens.iter().any(|t| punct_is(Some(t), ch));
    let arrow = tokens
        .windows(2)
        .any(|p| punct_is(Some(&p[0]), '=') && punct_is(Some(&p[1]), '>'));
    let named_field = matches!(tokens.first(), Some(TokenTree::Ident(_)))
        && matches!(tokens.get(1), Some(TokenTree::Punct(p)) if p.as_char() == ':' && p.spacing() == Spacing::Alone);
    if arrow {
        Body::Arms
    } else if (top(',') && !top(';')) || named_field {
        Body::Fields
    } else {
        Body::Block
    }
}

pub(super) fn segment_cut(tokens: &[TokenTree], at: usize) -> Option<usize> {
    let before = at.checked_sub(1).and_then(|i| tokens.get(i));
    let value_before = matches!(before, Some(TokenTree::Ident(_) | TokenTree::Literal(_)))
        || matches!(before, Some(TokenTree::Group(g)) if g.delimiter() != Delimiter::Brace)
        || punct_is(before, '?');
    match &tokens[at] {
        TokenTree::Punct(p) => {
            let joint_with =
                |ch: char| p.spacing() == Spacing::Joint && punct_is(tokens.get(at + 1), ch);
            let after_joint =
                matches!(before, Some(TokenTree::Punct(prev)) if prev.spacing() == Spacing::Joint);
            match p.as_char() {
                ';' => Some(1),
                '|' if value_before && joint_with('|') => Some(2),
                '&' if value_before && joint_with('&') => Some(2),
                '=' if joint_with('>') => Some(2),
                '=' if p.spacing() == Spacing::Alone && !after_joint => Some(1),
                _ => None,
            }
        }
        TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => Some(1),
        TokenTree::Ident(w) => SEGMENT_KEYWORDS.iter().any(|kw| w == kw).then_some(0),
        _ => None,
    }
}
