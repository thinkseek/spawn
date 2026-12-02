//! Hand-written lexer for `FoldSpec`.

use crate::span::{DslError, Span};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TokKind {
    Ident(String),
    Str(String),
    Int(i64),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LAngle,
    RAngle,
    Comma,
    Colon,
    Semi,
    Dot,
    Eq,
    EqEq,
    BangEq,
    Arrow,
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Token {
    pub(crate) kind: TokKind,
    pub(crate) span: Span,
}

pub(crate) fn lex(src: &str) -> Result<Vec<Token>, DslError> {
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
            tokens.push(tok(kind, line, start_col, start, i));
            continue;
        }
        if b == b'"' {
            let (text, next_i, next_col) = lex_string(src, i, line, start_col)?;
            i = next_i;
            col = next_col;
            tokens.push(tok(TokKind::Str(text), line, start_col, start, i));
            continue;
        }
        if b.is_ascii_digit() || (b == b'-' && two.is_some_and(|d| d.is_ascii_digit())) {
            let (num, next_i) = lex_int(src, i, line, start_col)?;
            col += next_i - i;
            i = next_i;
            tokens.push(tok(TokKind::Int(num), line, start_col, start, i));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let (ident, next_i) = lex_ident(src, i);
            col += next_i - i;
            i = next_i;
            tokens.push(tok(TokKind::Ident(ident), line, start_col, start, i));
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

fn lex_punct(b: u8, two: Option<u8>) -> Option<(TokKind, usize)> {
    match (b, two) {
        (b'=', Some(b'=')) => Some((TokKind::EqEq, 2)),
        (b'!', Some(b'=')) => Some((TokKind::BangEq, 2)),
        (b'-', Some(b'>')) => Some((TokKind::Arrow, 2)),
        (b'{', _) => Some((TokKind::LBrace, 1)),
        (b'}', _) => Some((TokKind::RBrace, 1)),
        (b'(', _) => Some((TokKind::LParen, 1)),
        (b')', _) => Some((TokKind::RParen, 1)),
        (b'<', _) => Some((TokKind::LAngle, 1)),
        (b'>', _) => Some((TokKind::RAngle, 1)),
        (b',', _) => Some((TokKind::Comma, 1)),
        (b':', _) => Some((TokKind::Colon, 1)),
        (b';', _) => Some((TokKind::Semi, 1)),
        (b'.', _) => Some((TokKind::Dot, 1)),
        (b'=', _) => Some((TokKind::Eq, 1)),
        _ => None,
    }
}

fn lex_int(src: &str, start: usize, line: usize, col: usize) -> Result<(i64, usize), DslError> {
    let bytes = src.as_bytes();
    let mut j = start + 1;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    let num: i64 = src[start..j].parse().map_err(|_| {
        DslError::new(
            Span {
                line,
                col,
                start,
                end: j,
            },
            format!("invalid integer literal `{}`", &src[start..j]),
        )
    })?;
    Ok((num, j))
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
