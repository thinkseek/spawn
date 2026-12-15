//! ADR-013 production source hygiene scanner (`SPAWN_*_TEST*` env tokens).

use std::collections::VecDeque;

use super::path::RepoPath;

/// Scan `content` of `path` for any `SPAWN_*_TEST*` environment token in
pub fn find_test_env_in_production(path: &RepoPath, content: &str) -> Option<String> {
    if is_test_only_path(path) || is_documentation_path(path) {
        return None;
    }
    let ext = std::path::Path::new(path.as_str())
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::to_ascii_lowercase);
    if ext.as_deref() == Some("rs") {
        return find_test_env_in_rust(content);
    }
    // Every non-Rust comment stripper replaces comments with whitespace/newline, so stripping
    // comments can never synthesize a `SPAWN_` token that wasn't already present verbatim.
    if !content.contains("SPAWN_") {
        return None;
    }
    let stripper: fn(&str) -> String = match ext.as_deref() {
        Some("sh" | "bash") => strip_shell_comments,
        Some("ts" | "tsx" | "js" | "mjs") => strip_js_comments,
        Some("go") => strip_go_comments,
        Some("py") => strip_python_comments,
        _ => return first_test_env_token(content),
    };
    first_test_env_token(&stripper(content))
}

fn is_test_only_path(path: &RepoPath) -> bool {
    crate::path_role::classify_path(path.as_str()).is_exempt_from_adr013_scan()
}

/// Whether `path` is a non-executable documentation path exempt from production
pub fn is_documentation_path(path: &RepoPath) -> bool {
    crate::path_role::classify_path(path.as_str()).is_documentation()
}

/// Whether `path` is a known non-UTF-8 binary asset exempt from UTF-8
pub fn is_pure_binary_asset(path: &RepoPath) -> bool {
    crate::path_role::classify_path(path.as_str()).is_binary_asset()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RsDelim {
    Brace,
    Paren,
    Bracket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RsStrFlavor {
    allow_high_hex: bool,
    allow_unicode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RsTokenKind {
    Ident,
    RawIdent,
    QuotedString { flavor: RsStrFlavor, closed: bool },
    RawStringLit,
    CharLit,
    UnclosedComment,
    Pound,
    Bang,
    Comma,
    Semi,
    Open(RsDelim),
    Close(RsDelim),
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RsToken {
    kind: RsTokenKind,
    start: usize,
    end: usize,
}

impl RsToken {
    fn ident_name(self, src: &str) -> Option<&str> {
        match self.kind {
            RsTokenKind::Ident => Some(&src[self.start..self.end]),
            RsTokenKind::RawIdent => Some(&src[self.start + 2..self.end]),
            _ => None,
        }
    }

    fn is_kw(self, src: &str, expected: &str) -> bool {
        self.kind == RsTokenKind::Ident && &src[self.start..self.end] == expected
    }
}

fn hex_value(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some(u32::from(b - b'0')),
        b'a'..=b'f' => Some(u32::from(b - b'a' + 10)),
        b'A'..=b'F' => Some(u32::from(b - b'A' + 10)),
        _ => None,
    }
}

fn decode_rs_unicode_escape(
    bytes: &[u8],
    start: usize,
    flavor: RsStrFlavor,
) -> Result<(char, usize), ()> {
    if !flavor.allow_unicode || bytes.get(start) != Some(&b'{') {
        return Err(());
    }
    let mut idx = start + 1;
    let mut digits = 0usize;
    let mut value = 0u32;
    while let Some(&b) = bytes.get(idx) {
        if b == b'}' {
            if digits == 0 {
                return Err(());
            }
            let ch = char::from_u32(value).ok_or(())?;
            return Ok((ch, idx + 1));
        }
        if b == b'_' {
            idx += 1;
            continue;
        }
        let digit = hex_value(b).ok_or(())?;
        if digits >= 6 {
            return Err(());
        }
        value = (value << 4) | digit;
        digits += 1;
        idx += 1;
    }
    Err(())
}

fn decode_rs_escape(
    bytes: &[u8],
    after_slash: usize,
    flavor: RsStrFlavor,
) -> Result<(Option<char>, usize), ()> {
    let esc = *bytes.get(after_slash).ok_or(())?;
    match esc {
        b'\\' | b'"' | b'\'' => Ok((Some(char::from(esc)), after_slash + 1)),
        b'n' => Ok((Some('\n'), after_slash + 1)),
        b'r' => Ok((Some('\r'), after_slash + 1)),
        b't' => Ok((Some('\t'), after_slash + 1)),
        b'0' => Ok((Some('\0'), after_slash + 1)),
        b'\n' | b'\r' => {
            let mut idx = if esc == b'\r' {
                if bytes.get(after_slash + 1) != Some(&b'\n') {
                    return Err(());
                }
                after_slash + 2
            } else {
                after_slash + 1
            };
            while matches!(bytes.get(idx), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                idx += 1;
            }
            Ok((None, idx))
        }
        b'x' => {
            let hi = bytes
                .get(after_slash + 1)
                .copied()
                .and_then(hex_value)
                .ok_or(())?;
            let lo = bytes
                .get(after_slash + 2)
                .copied()
                .and_then(hex_value)
                .ok_or(())?;
            let val = u8::try_from((hi << 4) | lo).map_err(|_| ())?;
            if !flavor.allow_high_hex && val > 0x7f {
                return Err(());
            }
            Ok((
                Some(if val <= 0x7f {
                    char::from(val)
                } else {
                    '\u{FFFD}'
                }),
                after_slash + 3,
            ))
        }
        b'u' => {
            let (ch, next) = decode_rs_unicode_escape(bytes, after_slash + 1, flavor)?;
            Ok((Some(ch), next))
        }
        _ => Err(()),
    }
}

fn decode_rs_quoted_string(raw: &str, flavor: RsStrFlavor) -> Result<String, ()> {
    let body = raw
        .strip_prefix("b\"")
        .or_else(|| raw.strip_prefix("c\""))
        .or_else(|| raw.strip_prefix('"'))
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or(())?;
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let (decoded, next) = decode_rs_escape(bytes, i + 1, flavor)?;
            if let Some(ch) = decoded {
                out.push(ch);
            }
            i = next;
        } else {
            let ch = body[i..].chars().next().ok_or(())?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn find_test_env_in_rust(src: &str) -> Option<String> {
    let tokens = tokenize_rust(src);
    let prod = strip_rs_cfg_test_tokens(src, &tokens);
    for tok in prod {
        let slice = &src[tok.start..tok.end];
        if let RsTokenKind::QuotedString { flavor, closed } = tok.kind {
            if let Some(found) = first_test_env_token(slice) {
                return Some(found);
            }
            if !closed {
                return Some("<unclosed_rust_string>".to_string());
            }
            if !slice.contains('\\') {
                continue;
            }
            match decode_rs_quoted_string(slice, flavor) {
                Ok(decoded) => {
                    if let Some(found) = first_test_env_token(&decoded) {
                        return Some(found);
                    }
                }
                Err(()) => return Some("<malformed_rust_string_escape>".to_string()),
            }
        } else if let Some(found) = first_test_env_token(slice) {
            return Some(found);
        }
    }
    None
}

fn skip_rs_block_comment(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn try_lex_rs_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let idx = if bytes[start..].starts_with(b"br") || bytes[start..].starts_with(b"cr") {
        start + 2
    } else if bytes[start] == b'r' {
        start + 1
    } else {
        return None;
    };
    let mut hashes = 0usize;
    while bytes.get(idx + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if bytes.get(idx + hashes) != Some(&b'"') {
        return None;
    }
    let mut i = idx + hashes + 1;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && i + 1 + hashes <= bytes.len()
            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some(i + 1 + hashes);
        }
        i += 1;
    }
    Some(bytes.len())
}

fn try_lex_rs_quoted_string(
    src: &str,
    bytes: &[u8],
    start: usize,
) -> Option<(RsStrFlavor, bool, usize)> {
    let (flavor, mut i) = match (bytes[start], bytes.get(start + 1)) {
        (b'"', _) => (
            RsStrFlavor {
                allow_high_hex: false,
                allow_unicode: true,
            },
            start + 1,
        ),
        (b'b', Some(&b'"')) => (
            RsStrFlavor {
                allow_high_hex: true,
                allow_unicode: false,
            },
            start + 2,
        ),
        (b'c', Some(&b'"')) => (
            RsStrFlavor {
                allow_high_hex: true,
                allow_unicode: true,
            },
            start + 2,
        ),
        _ => return None,
    };
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i = src
                    .get(i + 1..)
                    .and_then(|rest| rest.chars().next())
                    .map_or(bytes.len(), |ch| i + 1 + ch.len_utf8());
            }
            b'"' => return Some((flavor, true, i + 1)),
            _ => i += 1,
        }
    }
    Some((flavor, false, bytes.len()))
}

fn scan_rs_ident_end(src: &str, start: usize) -> Option<usize> {
    let first = src.get(start..)?.chars().next()?;
    if !first.is_alphabetic() && first != '_' {
        return None;
    }
    let mut end = start + first.len_utf8();
    for c in src[end..].chars() {
        if c.is_alphanumeric() || c == '_' {
            end += c.len_utf8();
        } else {
            break;
        }
    }
    Some(end)
}

fn try_lex_rs_char_or_lifetime(
    src: &str,
    bytes: &[u8],
    start: usize,
) -> Option<(RsTokenKind, usize)> {
    let (is_byte, q) = match (bytes[start], bytes.get(start + 1)) {
        (b'b', Some(&b'\'')) => (true, start + 1),
        (b'\'', _) => (false, start),
        _ => return None,
    };
    let after = q + 1;
    if after >= bytes.len() {
        return None;
    }
    if bytes[after] == b'\\' {
        if after + 1 >= bytes.len() {
            return None;
        }
        let mut i = after + 2;
        while i < bytes.len() && bytes[i] != b'\'' && bytes[i] != b'\n' {
            i += 1;
        }
        return (bytes.get(i) == Some(&b'\'')).then_some((RsTokenKind::CharLit, i + 1));
    }
    if let Some(ch) = src[after..].chars().next()
        && ch != '\''
        && ch != '\n'
    {
        let next = after + ch.len_utf8();
        if bytes.get(next) == Some(&b'\'') {
            return Some((RsTokenKind::CharLit, next + 1));
        }
    }
    (!is_byte)
        .then(|| scan_rs_ident_end(src, after).map(|end| (RsTokenKind::Other, end)))
        .flatten()
}

fn try_lex_rs_ident(src: &str, bytes: &[u8], start: usize) -> Option<(RsTokenKind, usize)> {
    let (kind, ident_start) = if bytes[start..].starts_with(b"r#") {
        (RsTokenKind::RawIdent, start + 2)
    } else {
        (RsTokenKind::Ident, start)
    };
    scan_rs_ident_end(src, ident_start).map(|end| (kind, end))
}

fn lex_rs_punct(b: u8, start: usize) -> (RsTokenKind, usize) {
    let kind = match b {
        b'#' => RsTokenKind::Pound,
        b'!' => RsTokenKind::Bang,
        b',' => RsTokenKind::Comma,
        b';' => RsTokenKind::Semi,
        b'{' => RsTokenKind::Open(RsDelim::Brace),
        b'}' => RsTokenKind::Close(RsDelim::Brace),
        b'(' => RsTokenKind::Open(RsDelim::Paren),
        b')' => RsTokenKind::Close(RsDelim::Paren),
        b'[' => RsTokenKind::Open(RsDelim::Bracket),
        b']' => RsTokenKind::Close(RsDelim::Bracket),
        _ => RsTokenKind::Other,
    };
    (kind, start + 1)
}

fn tokenize_rust(src: &str) -> Vec<RsToken> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"//") {
            i = skip_to_newline(bytes, i);
            continue;
        }
        let (kind, end) = if bytes[i..].starts_with(b"/*") {
            if let Some(end) = skip_rs_block_comment(bytes, i + 2) {
                i = end;
                continue;
            }
            (RsTokenKind::UnclosedComment, bytes.len())
        } else if let Some(end) = try_lex_rs_raw_string(bytes, i) {
            (RsTokenKind::RawStringLit, end)
        } else if let Some((flavor, closed, end)) = try_lex_rs_quoted_string(src, bytes, i) {
            (RsTokenKind::QuotedString { flavor, closed }, end)
        } else if let Some(tok) =
            try_lex_rs_char_or_lifetime(src, bytes, i).or_else(|| try_lex_rs_ident(src, bytes, i))
        {
            tok
        } else if !b.is_ascii() {
            (
                RsTokenKind::Other,
                i + src[i..].chars().next().map_or(1, char::len_utf8),
            )
        } else {
            lex_rs_punct(b, i)
        };
        out.push(RsToken {
            kind,
            start: i,
            end,
        });
        i = end;
    }
    out
}

fn skip_to_newline(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && bytes[idx] != b'\n' {
        idx += 1;
    }
    idx
}

fn strip_slash_comment(
    content: &str,
    bytes: &[u8],
    idx: usize,
    out: &mut String,
    last_kept: &mut usize,
) -> Option<usize> {
    if bytes[idx..].starts_with(b"//") {
        out.push_str(&content[*last_kept..idx]);
        let next = skip_to_newline(bytes, idx);
        *last_kept = next;
        Some(next)
    } else if bytes[idx..].starts_with(b"/*")
        && let Some(rel_end) = content[idx + 2..].find("*/")
    {
        out.push_str(&content[*last_kept..idx]);
        out.push(' ');
        let next = idx + 4 + rel_end;
        *last_kept = next;
        Some(next)
    } else {
        None
    }
}

fn matching_rs_close(tokens: &[RsToken], open_idx: usize) -> Option<usize> {
    let RsTokenKind::Open(open) = tokens.get(open_idx)?.kind else {
        return None;
    };
    let mut stack = vec![open];
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx + 1) {
        match tok.kind {
            RsTokenKind::Open(d) => stack.push(d),
            RsTokenKind::Close(d) => {
                if stack.pop() != Some(d) {
                    return None;
                }
                if stack.is_empty() {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_rs_top_level_commas(tokens: &[RsToken]) -> Vec<&[RsToken]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            RsTokenKind::Open(_) => depth += 1,
            RsTokenKind::Close(_) => depth = depth.saturating_sub(1),
            RsTokenKind::Comma if depth == 0 => {
                if start < idx {
                    parts.push(&tokens[start..idx]);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

fn is_cfg_test_pred(src: &str, tokens: &[RsToken]) -> bool {
    if tokens.len() == 1 {
        return tokens[0].ident_name(src) == Some("test");
    }
    if tokens.len() >= 3
        && tokens[1].kind == RsTokenKind::Open(RsDelim::Paren)
        && matching_rs_close(tokens, 1) == Some(tokens.len() - 1)
    {
        let args = split_rs_top_level_commas(&tokens[2..tokens.len() - 1]);
        if tokens[0].is_kw(src, "all") {
            return args.iter().any(|arg| is_cfg_test_pred(src, arg));
        }
        if tokens[0].is_kw(src, "any") {
            return !args.is_empty() && args.iter().all(|arg| is_cfg_test_pred(src, arg));
        }
    }
    false
}

fn is_cfg_test_attr(src: &str, inner: &[RsToken]) -> bool {
    inner.len() >= 3
        && inner[0].is_kw(src, "cfg")
        && inner[1].kind == RsTokenKind::Open(RsDelim::Paren)
        && matching_rs_close(inner, 1) == Some(inner.len() - 1)
        && is_cfg_test_pred(src, &inner[2..inner.len() - 1])
}

fn skip_rs_cfg_test_item(src: &str, tokens: &[RsToken], start: usize) -> Option<usize> {
    let mut has_cfg_test = false;
    let mut cursor = start;
    while tokens
        .get(cursor)
        .is_some_and(|t| t.kind == RsTokenKind::Pound)
        && tokens
            .get(cursor + 1)
            .is_some_and(|t| t.kind == RsTokenKind::Open(RsDelim::Bracket))
    {
        let end_bracket = matching_rs_close(tokens, cursor + 1)?;
        if is_cfg_test_attr(src, &tokens[cursor + 2..end_bracket]) {
            has_cfg_test = true;
        }
        cursor = end_bracket + 1;
    }
    if !has_cfg_test {
        return None;
    }
    let mut j = cursor;
    while j < tokens.len() {
        match tokens[j].kind {
            RsTokenKind::Open(RsDelim::Paren | RsDelim::Bracket) => {
                j = matching_rs_close(tokens, j)? + 1;
            }
            RsTokenKind::Open(RsDelim::Brace) => {
                let close = matching_rs_close(tokens, j)?;
                if tokens
                    .get(close + 1)
                    .is_some_and(|t| t.kind == RsTokenKind::Semi)
                {
                    return Some(close + 2);
                }
                return Some(close + 1);
            }
            RsTokenKind::Semi => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

fn has_closing_brace(tokens: &[RsToken], start: usize, start_depth: usize) -> bool {
    let mut depth = start_depth;
    for tok in &tokens[start..] {
        match tok.kind {
            RsTokenKind::Open(RsDelim::Brace) => depth += 1,
            RsTokenKind::Close(RsDelim::Brace) => {
                if depth <= start_depth {
                    return true;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    false
}

fn strip_rs_cfg_test_tokens(src: &str, tokens: &[RsToken]) -> Vec<RsToken> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut inner_skip_target: Option<usize> = None;

    while i < tokens.len() {
        if let Some(target_depth) = inner_skip_target {
            match tokens[i].kind {
                RsTokenKind::Open(RsDelim::Brace) => brace_depth += 1,
                RsTokenKind::Close(RsDelim::Brace) => {
                    if brace_depth <= target_depth {
                        inner_skip_target = None;
                        continue;
                    }
                    brace_depth -= 1;
                }
                _ => {}
            }
            i += 1;
            continue;
        }

        if tokens[i].kind == RsTokenKind::Pound
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == RsTokenKind::Bang)
            && tokens
                .get(i + 2)
                .is_some_and(|t| t.kind == RsTokenKind::Open(RsDelim::Bracket))
            && let Some(end_bracket) = matching_rs_close(tokens, i + 2)
            && is_cfg_test_attr(src, &tokens[i + 3..end_bracket])
        {
            if brace_depth == 0 {
                break;
            }
            if has_closing_brace(tokens, end_bracket + 1, brace_depth) {
                inner_skip_target = Some(brace_depth);
                i = end_bracket + 1;
                continue;
            }
        }

        if tokens[i].kind == RsTokenKind::Pound
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == RsTokenKind::Open(RsDelim::Bracket))
            && let Some(item_end) = skip_rs_cfg_test_item(src, tokens, i)
        {
            i = item_end;
            continue;
        }

        match tokens[i].kind {
            RsTokenKind::Open(RsDelim::Brace) => brace_depth += 1,
            RsTokenKind::Close(RsDelim::Brace) => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        out.push(tokens[i]);
        i += 1;
    }
    out
}

fn shell_comment_boundary(bytes: &[u8], idx: usize) -> bool {
    idx == 0
        || matches!(
            bytes[idx - 1],
            b'\n' | b' ' | b'\t' | b';' | b'&' | b'|' | b'('
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ShellQuote {
    #[default]
    None,
    Single {
        ansi_c: bool,
    },
    Double,
    Backtick,
}

#[derive(Default)]
struct ShellState {
    quote: ShellQuote,
    escaped: bool,
    param_brace_depth: usize,
    arith_depth: usize,
}

impl ShellState {
    fn consume_quoted_byte(&mut self, b: u8) -> bool {
        if self.escaped {
            self.escaped = false;
            return true;
        }
        let (close, esc) = match self.quote {
            ShellQuote::Single { ansi_c } => (b'\'', ansi_c),
            ShellQuote::Double => (b'"', true),
            ShellQuote::Backtick => (b'`', true),
            ShellQuote::None => {
                self.escaped = b == b'\\';
                return self.escaped;
            }
        };
        if esc && b == b'\\' {
            self.escaped = true;
        } else if b == close {
            self.quote = ShellQuote::None;
        }
        true
    }
}

fn parse_shell_heredoc(bytes: &[u8], mut i: usize) -> Option<(String, bool, usize)> {
    let mut strip_tabs = false;
    if bytes.get(i) == Some(&b'-') {
        strip_tabs = true;
        i += 1;
    }
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    let mut delim = Vec::new();
    let start = i;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(
            b,
            b'\n' | b'\r' | b' ' | b'\t' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
        ) {
            break;
        }
        match b {
            b'\'' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' && bytes[i] != b'\n' {
                    delim.push(bytes[i]);
                    i += 1;
                }
                if bytes.get(i) == Some(&b'\'') {
                    i += 1;
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' && bytes[i] != b'\n' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                    }
                    delim.push(bytes[i]);
                    i += 1;
                }
                if bytes.get(i) == Some(&b'"') {
                    i += 1;
                }
            }
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                delim.push(bytes[i]);
                i += 1;
            }
            _ => {
                delim.push(b);
                i += 1;
            }
        }
    }
    if i == start && delim.is_empty() {
        return None;
    }
    String::from_utf8(delim)
        .ok()
        .map(|word| (word, strip_tabs, i))
}

fn consume_shell_heredocs(
    bytes: &[u8],
    mut idx: usize,
    pending: &mut VecDeque<(String, bool)>,
) -> usize {
    while let Some((delim, strip_tabs)) = pending.pop_front() {
        while idx < bytes.len() {
            let line_start = idx;
            while idx < bytes.len() && bytes[idx] != b'\n' {
                idx += 1;
            }
            let line_end = idx;
            if idx < bytes.len() && bytes[idx] == b'\n' {
                idx += 1;
            }
            let mut trimmed = &bytes[line_start..line_end];
            trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
            if strip_tabs {
                while let Some(rest) = trimmed.strip_prefix(b"\t") {
                    trimmed = rest;
                }
            }
            if trimmed == delim.as_bytes() {
                break;
            }
        }
    }
    idx
}

fn strip_shell_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut state = ShellState::default();
    let mut pending_heredocs: VecDeque<(String, bool)> = VecDeque::new();
    let mut last_kept = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        let b = bytes[idx];
        if state.consume_quoted_byte(b) {
            idx += 1;
            continue;
        }
        match b {
            b'\n' if !pending_heredocs.is_empty() => {
                idx = consume_shell_heredocs(bytes, idx + 1, &mut pending_heredocs);
                continue;
            }
            b'$' if bytes.get(idx + 1) == Some(&b'\'') => {
                state.quote = ShellQuote::Single { ansi_c: true };
                idx += 2;
                continue;
            }
            b'$' if bytes[idx..].starts_with(b"$((") => {
                state.arith_depth += 1;
                idx += 3;
                continue;
            }
            b'$' if bytes.get(idx + 1) == Some(&b'{') => {
                state.param_brace_depth += 1;
                idx += 2;
                continue;
            }
            b')' if state.arith_depth > 0 && bytes[idx..].starts_with(b"))") => {
                state.arith_depth -= 1;
                idx += 2;
                continue;
            }
            b'\'' => state.quote = ShellQuote::Single { ansi_c: false },
            b'"' => state.quote = ShellQuote::Double,
            b'`' => state.quote = ShellQuote::Backtick,
            b'}' => state.param_brace_depth = state.param_brace_depth.saturating_sub(1),
            b'<' if state.arith_depth == 0
                && bytes[idx..].starts_with(b"<<")
                && bytes.get(idx + 2) != Some(&b'<') =>
            {
                if let Some((delim, strip_tabs, next_idx)) = parse_shell_heredoc(bytes, idx + 2) {
                    pending_heredocs.push_back((delim, strip_tabs));
                    idx = next_idx;
                    continue;
                }
            }
            b'#' if state.param_brace_depth == 0 && shell_comment_boundary(bytes, idx) => {
                out.push_str(&content[last_kept..idx]);
                while idx < bytes.len() && bytes[idx] != b'\n' {
                    idx += 1;
                }
                last_kept = idx;
                continue;
            }
            _ => {}
        }
        idx += 1;
    }
    out.push_str(&content[last_kept..]);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsCtx {
    Template,
    TemplateExpr,
    Brace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsParen {
    Control,
    Expr,
}

struct JsLexerState {
    js_stack: Vec<JsCtx>,
    paren_stack: Vec<JsParen>,
    regex_allowed: bool,
    last_ident_is_control: bool,
}

impl JsLexerState {
    fn new() -> Self {
        Self {
            js_stack: Vec::new(),
            paren_stack: Vec::new(),
            regex_allowed: true,
            last_ident_is_control: false,
        }
    }

    fn step_template(&mut self, bytes: &[u8], idx: usize) -> usize {
        match bytes[idx] {
            b'\\' => (idx + 2).min(bytes.len()),
            b'$' if bytes.get(idx + 1) == Some(&b'{') => {
                self.js_stack.push(JsCtx::TemplateExpr);
                self.regex_allowed = true;
                self.last_ident_is_control = false;
                idx + 2
            }
            b'`' => {
                self.js_stack.pop();
                self.regex_allowed = false;
                self.last_ident_is_control = false;
                idx + 1
            }
            _ => idx + 1,
        }
    }

    fn set_state(&mut self, regex: bool, next: usize) -> usize {
        self.regex_allowed = regex;
        self.last_ident_is_control = false;
        next
    }

    fn step_code_token(&mut self, content: &str, bytes: &[u8], idx: usize) -> usize {
        match bytes[idx] {
            b'+' | b'-' if bytes[idx..].starts_with(b"++") || bytes[idx..].starts_with(b"--") => {
                self.set_state(false, idx + 2)
            }
            b'{' => {
                if !self.js_stack.is_empty() {
                    self.js_stack.push(JsCtx::Brace);
                }
                self.set_state(true, idx + 1)
            }
            b'}' => {
                if matches!(
                    self.js_stack.last(),
                    Some(JsCtx::Brace | JsCtx::TemplateExpr)
                ) {
                    self.js_stack.pop();
                }
                self.set_state(true, idx + 1)
            }
            b'(' => {
                let kind = if self.last_ident_is_control {
                    JsParen::Control
                } else {
                    JsParen::Expr
                };
                self.paren_stack.push(kind);
                self.set_state(true, idx + 1)
            }
            b')' => {
                let ctrl = self.paren_stack.pop() == Some(JsParen::Control);
                self.set_state(ctrl, idx + 1)
            }
            b'\n' => self.set_state(true, idx + 1),
            b' ' | b'\t' | b'\r' => idx + 1,
            b']' | b'0'..=b'9' => self.set_state(false, idx + 1),
            b if b.is_ascii_alphabetic() || matches!(b, b'_' | b'$') => {
                let end = lex_js_ident(bytes, idx);
                let ident = &content[idx..end];
                self.last_ident_is_control = matches!(ident, "if" | "while" | "for" | "with");
                self.regex_allowed = js_ident_allows_regex(ident);
                end
            }
            b if b.is_ascii() => self.set_state(true, idx + 1),
            _ => idx + 1,
        }
    }
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8, escape: bool, stop_nl: bool) -> usize {
    let mut i = start + 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if escape && b == b'\\' {
            escaped = true;
        } else if b == quote || (stop_nl && b == b'\n') {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn try_lex_js_regex(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'/') {
        return None;
    }
    if matches!(bytes.get(start + 1), Some(b'/' | b'*' | b'\n') | None) {
        return None;
    }
    let mut i = start + 1;
    let mut in_class = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            return None;
        }
        if b == b'\\' {
            if i + 1 >= bytes.len() || bytes[i + 1] == b'\n' {
                return None;
            }
            i += 2;
            continue;
        }
        if b == b'[' {
            in_class = true;
        } else if b == b']' {
            in_class = false;
        } else if b == b'/' && !in_class {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

fn js_ident_allows_regex(ident: &str) -> bool {
    const KW: &[&str] = &[
        "return",
        "case",
        "throw",
        "in",
        "of",
        "instanceof",
        "typeof",
        "void",
        "delete",
        "yield",
        "await",
        "new",
        "else",
        "do",
        "export",
        "default",
    ];
    KW.contains(&ident)
}

fn lex_js_ident(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'$')) {
        i += 1;
    }
    i
}

fn strip_js_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let mut state = JsLexerState::new();
    let mut last_kept = 0usize;
    let mut idx = 0usize;

    while idx < bytes.len() {
        if state.js_stack.last() == Some(&JsCtx::Template) {
            idx = state.step_template(bytes, idx);
            continue;
        }
        match bytes[idx] {
            b'"' | b'\'' => {
                idx = skip_quoted(bytes, idx, bytes[idx], true, false);
                state.regex_allowed = false;
                state.last_ident_is_control = false;
            }
            b'`' => {
                state.js_stack.push(JsCtx::Template);
                state.last_ident_is_control = false;
                idx += 1;
            }
            b'/' if let Some(next) =
                strip_slash_comment(content, bytes, idx, &mut out, &mut last_kept) =>
            {
                idx = next;
            }
            b'/' if state.regex_allowed => {
                if let Some(end) = try_lex_js_regex(bytes, idx) {
                    idx = end;
                    state.regex_allowed = false;
                    state.last_ident_is_control = false;
                } else {
                    state.regex_allowed = true;
                    state.last_ident_is_control = false;
                    idx += 1;
                }
            }
            _ => idx = state.step_code_token(content, bytes, idx),
        }
    }
    out.push_str(&content[last_kept..]);
    out
}

fn strip_go_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let (mut last_kept, mut idx) = (0usize, 0usize);
    while idx < bytes.len() {
        let b = bytes[idx];
        if matches!(b, b'"' | b'\'' | b'`') {
            idx = skip_quoted(bytes, idx, b, b != b'`', false);
        } else if let Some(next) =
            strip_slash_comment(content, bytes, idx, &mut out, &mut last_kept)
        {
            idx = next;
        } else {
            idx += 1;
        }
    }
    out.push_str(&content[last_kept..]);
    out
}

fn strip_python_comments(content: &str) -> String {
    let bytes = content.as_bytes();
    let mut out = String::with_capacity(content.len());
    let (mut last_kept, mut idx) = (0usize, 0usize);
    while idx < bytes.len() {
        if bytes[idx..].starts_with(b"\"\"\"") || bytes[idx..].starts_with(b"'''") {
            let delim = &bytes[idx..idx + 3];
            idx += 3;
            while idx < bytes.len() {
                if bytes[idx] == b'\\' {
                    idx = (idx + 2).min(bytes.len());
                } else if bytes[idx..].starts_with(delim) {
                    idx += 3;
                    break;
                } else {
                    idx += 1;
                }
            }
        } else if matches!(bytes[idx], b'"' | b'\'') {
            idx = skip_quoted(bytes, idx, bytes[idx], true, true);
        } else if bytes[idx] == b'#' {
            out.push_str(&content[last_kept..idx]);
            idx = skip_to_newline(bytes, idx);
            last_kept = idx;
        } else {
            idx += 1;
        }
    }
    out.push_str(&content[last_kept..]);
    out
}

fn first_test_env_token(text: &str) -> Option<String> {
    if !text.contains("SPAWN_") {
        return None;
    }
    text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .find(|token| is_test_env_token(token))
        .map(str::to_string)
}

fn is_test_env_token(token: &str) -> bool {
    token.starts_with("SPAWN_")
        && (token.contains("_TEST_") || token.ends_with("_TEST"))
        && token
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}
