//! Hand-written lexer for the Dynamic Gate Pipeline DSL.
//!
//! Unlike the `FoldSpec`/`GateSpec` lexer, this tokenizer additionally
//! supports decimal/exponent float literals (metric ratios and thresholds),
//! array brackets, `+` (combinator chains), `*` (baseline ratio
//! multiplication), and the `<=` / `>=` comparison operators. Keywords are
//! matched as plain identifiers by the recursive-descent parser, matching the
//! style of the other `spawn-dsl` languages.

use crate::span::{DslError, Span};

/// Maximum accepted `.pipeline` source size in bytes (1 MiB).
///
/// The cap is a deterministic DoS bound shared with the checker's expansion
/// limits; a larger source is rejected at lex time with a compile error (rc1).
pub const MAX_SOURCE_BYTES: usize = 1_048_576;

/// Maximum number of lexed tokens (the synthetic trailing `Eof` token is not
/// counted). Enforced incrementally so a token-dense source cannot grow an
/// unbounded token vector before the checker runs.
pub const MAX_TOKENS: usize = 65_536;

/// Token kind for `.pipeline` source.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TokKind {
    /// Identifier / keyword (`pipeline`, `stage`, `pass`, ...).
    Ident(String),
    /// Double-quoted string literal with escapes decoded.
    Str(String),
    /// Integer literal (parsed as `i64`; callers narrow with range checks).
    Int(i64),
    /// Floating-point literal (decimal and/or exponent).
    Float(f64),
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `,`
    Comma,
    /// `;`
    Semi,
    /// `=`
    Eq,
    /// `+`
    Plus,
    /// `*`
    Star,
    /// `.`
    Dot,
    /// `<=`
    Le,
    /// `>=`
    Ge,
    /// `<`
    Lt,
    /// `>`
    Gt,
    /// End of input.
    Eof,
}

/// A token with its source span.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Token {
    /// Token kind.
    pub(crate) kind: TokKind,
    /// Source span.
    pub(crate) span: Span,
}

/// Lex `.pipeline` source into tokens.
pub(crate) fn lex(src: &str) -> Result<Vec<Token>, DslError> {
    if src.len() > MAX_SOURCE_BYTES {
        return Err(DslError::new(
            Span::default(),
            format!(
                "pipeline source is {} bytes, exceeding MAX_SOURCE_BYTES = {MAX_SOURCE_BYTES} (1 MiB); \
                 split the pipeline into smaller specs or reduce the source",
                src.len()
            ),
        ));
    }
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            col += 1;
            continue;
        }
        if b == b'\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
                col += 1;
            }
            continue;
        }

        let start = i;
        let start_col = col;
        let two = bytes.get(i + 1).copied();
        if let Some((kind, len)) = lex_punct(b, two) {
            i += len;
            col += len;
            push_token(&mut tokens, tok(kind, line, start_col, start, i))?;
            continue;
        }
        if b == b'"' {
            let (text, next_i, next_col) = lex_string(src, i, line, start_col)?;
            i = next_i;
            col = next_col;
            push_token(
                &mut tokens,
                tok(TokKind::Str(text), line, start_col, start, i),
            )?;
            continue;
        }
        if b.is_ascii_digit() {
            let (kind, next_i) = lex_number(src, i, line, start_col)?;
            col += next_i - i;
            i = next_i;
            push_token(&mut tokens, tok(kind, line, start_col, start, i))?;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let (ident, next_i) = lex_ident(src, i);
            col += next_i - i;
            i = next_i;
            push_token(
                &mut tokens,
                tok(TokKind::Ident(ident), line, start_col, start, i),
            )?;
            continue;
        }

        return Err(DslError::new(
            Span {
                line,
                col: start_col,
                start,
                end: i + 1,
            },
            format!("unexpected character `{}`", b as char),
        ));
    }

    tokens.push(tok(TokKind::Eof, line, col, i, i));
    Ok(tokens)
}

fn tok(kind: TokKind, line: usize, col: usize, start: usize, end: usize) -> Token {
    Token {
        kind,
        span: Span {
            line,
            col,
            start,
            end,
        },
    }
}

/// Push one lexed token while enforcing [`MAX_TOKENS`]. The synthetic EOF
/// token is appended directly by [`lex`] and is not counted.
fn push_token(tokens: &mut Vec<Token>, token: Token) -> Result<(), DslError> {
    if tokens.len() >= MAX_TOKENS {
        return Err(DslError::new(
            token.span,
            format!(
                "pipeline lexer exceeded MAX_TOKENS = {MAX_TOKENS} tokens; reduce the pipeline \
                 (the source byte cap is MAX_SOURCE_BYTES = {MAX_SOURCE_BYTES})"
            ),
        ));
    }
    tokens.push(token);
    Ok(())
}

fn lex_punct(b: u8, two: Option<u8>) -> Option<(TokKind, usize)> {
    match (b, two) {
        (b'<', Some(b'=')) => Some((TokKind::Le, 2)),
        (b'>', Some(b'=')) => Some((TokKind::Ge, 2)),
        (b'{', _) => Some((TokKind::LBrace, 1)),
        (b'}', _) => Some((TokKind::RBrace, 1)),
        (b'(', _) => Some((TokKind::LParen, 1)),
        (b')', _) => Some((TokKind::RParen, 1)),
        (b'[', _) => Some((TokKind::LBracket, 1)),
        (b']', _) => Some((TokKind::RBracket, 1)),
        (b',', _) => Some((TokKind::Comma, 1)),
        (b';', _) => Some((TokKind::Semi, 1)),
        (b'=', _) => Some((TokKind::Eq, 1)),
        (b'+', _) => Some((TokKind::Plus, 1)),
        (b'*', _) => Some((TokKind::Star, 1)),
        (b'.', _) => Some((TokKind::Dot, 1)),
        (b'<', _) => Some((TokKind::Lt, 1)),
        (b'>', _) => Some((TokKind::Gt, 1)),
        _ => None,
    }
}

/// Lex a numeric literal. An integer run is `Int`; a literal containing a
/// decimal fraction or exponent is parsed as `Float`.
fn lex_number(
    src: &str,
    start: usize,
    line: usize,
    col: usize,
) -> Result<(TokKind, usize), DslError> {
    let bytes = src.as_bytes();
    let mut j = start + 1;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    let mut is_float = false;
    // Decimal fraction: only when a digit follows the dot (otherwise the dot
    // is the standalone `Dot` punctuation token).
    if bytes.get(j) == Some(&b'.') && bytes.get(j + 1).is_some_and(u8::is_ascii_digit) {
        is_float = true;
        j += 1;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
    }
    // Exponent: `e`/`E`, optional sign, required digits.
    if matches!(bytes.get(j), Some(b'e' | b'E')) {
        let mut k = j + 1;
        if matches!(bytes.get(k), Some(b'+' | b'-')) {
            k += 1;
        }
        if bytes.get(k).is_some_and(u8::is_ascii_digit) {
            is_float = true;
            j = k;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
        }
    }
    let text = &src[start..j];
    if is_float {
        let value: f64 = text.parse().map_err(|_| {
            DslError::new(
                Span {
                    line,
                    col,
                    start,
                    end: j,
                },
                format!("invalid floating-point literal `{text}`"),
            )
        })?;
        Ok((TokKind::Float(value), j))
    } else {
        let value: i64 = text.parse().map_err(|_| {
            DslError::new(
                Span {
                    line,
                    col,
                    start,
                    end: j,
                },
                format!("invalid integer literal `{text}`"),
            )
        })?;
        Ok((TokKind::Int(value), j))
    }
}

fn lex_ident(src: &str, start: usize) -> (String, usize) {
    let bytes = src.as_bytes();
    let mut j = start + 1;
    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
        j += 1;
    }
    (src[start..j].to_string(), j)
}

fn lex_string(
    src: &str,
    start_quote: usize,
    line: usize,
    start_col: usize,
) -> Result<(String, usize, usize), DslError> {
    let bytes = src.as_bytes();
    let mut i = start_quote + 1;
    let mut col = start_col + 1;
    let mut out = String::new();
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch == '"' {
            return Ok((out, i + 1, col + 1));
        }
        if ch == '\n' {
            break;
        }
        if ch == '\\' {
            i += 1;
            col += 1;
            let Some(&esc) = bytes.get(i) else {
                break;
            };
            match esc {
                b'n' => out.push('\n'),
                b't' => out.push('\t'),
                b'r' => out.push('\r'),
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                other => {
                    return Err(DslError::new(
                        Span {
                            line,
                            col,
                            start: i - 1,
                            end: i + 1,
                        },
                        format!("unknown escape `\\{}`", other as char),
                    ));
                }
            }
            i += 1;
            col += 1;
        } else {
            let rest = &src[i..];
            let Some(c) = rest.chars().next() else {
                break;
            };
            out.push(c);
            i += c.len_utf8();
            col += 1;
        }
    }
    Err(DslError::new(
        Span {
            line,
            col: start_col,
            start: start_quote,
            end: i,
        },
        "unterminated string literal",
    ))
}
