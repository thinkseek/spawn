//! Byte scans over the text of a Rust file: where its tokens start and how
//! deeply its brackets nest, looking through comments and literals so
//! neither hides a bracket.

use super::MAX_NESTING;

/// The text a file's tokens start at: after a byte-order mark and, as
/// `syn::parse_file` does, after a shebang line (`#!` not followed by `[`,
/// past spaces and comments, which would make it an inner attribute).
pub(super) fn source_text(text: &str) -> &str {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Some(rest) = text.strip_prefix("#!") {
        let bytes = rest.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at].is_ascii_whitespace() {
                at += 1;
            } else if starts_comment(bytes, at) {
                at = skip_comment(bytes, at);
            } else {
                break;
            }
        }
        if bytes.get(at) != Some(&b'[') {
            return text.find('\n').map_or("", |newline| &text[newline..]);
        }
    }
    text
}

/// The deepest bracket nesting of `text` outside comments, string and
/// char literals, in one iterative pass that stops past [`MAX_NESTING`].
/// A file that starts with `#!` is measured with and without its first
/// line, so no reading of that line can hide brackets after it.
pub(super) fn bracket_depth(text: &str) -> usize {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let whole = bracket_depth_of(text);
    if text.starts_with("#!") {
        let rest = text.find('\n').map_or("", |newline| &text[newline..]);
        whole.max(bracket_depth_of(rest))
    } else {
        whole
    }
}

fn bracket_depth_of(text: &str) -> usize {
    let bytes = text.as_bytes();
    let (mut depth, mut deepest, mut at) = (0usize, 0usize, 0);
    while at < bytes.len() && deepest <= MAX_NESTING {
        let byte = bytes[at];
        if starts_comment(bytes, at) {
            at = skip_comment(bytes, at);
        } else if byte == b'"' {
            at = skip_quoted(bytes, at + 1, b'"');
        } else if byte == b'\'' {
            at = skip_char_or_lifetime(bytes, at).0;
        } else if is_ident_byte(byte) && (at == 0 || !is_ident_byte(bytes[at - 1])) {
            at = skip_prefixed_string(bytes, at).unwrap_or(at + 1);
        } else {
            match byte {
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    deepest = deepest.max(depth);
                }
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
            at += 1;
        }
    }
    deepest
}

fn is_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

fn starts_comment(bytes: &[u8], at: usize) -> bool {
    bytes[at] == b'/' && matches!(bytes.get(at + 1), Some(b'/' | b'*'))
}

/// Past the comment that starts at `at`.
fn skip_comment(bytes: &[u8], mut at: usize) -> usize {
    if bytes.get(at + 1) == Some(&b'*') {
        return skip_block_comment(bytes, at + 2);
    }
    while at < bytes.len() && bytes[at] != b'\n' {
        at += 1;
    }
    at
}

/// Past a (nested) block comment whose `/*` ends before `at`.
fn skip_block_comment(bytes: &[u8], mut at: usize) -> usize {
    let mut level = 1;
    while at < bytes.len() && level > 0 {
        if bytes[at] == b'/' && bytes.get(at + 1) == Some(&b'*') {
            level += 1;
            at += 2;
        } else if bytes[at] == b'*' && bytes.get(at + 1) == Some(&b'/') {
            level -= 1;
            at += 2;
        } else {
            at += 1;
        }
    }
    at
}

/// Past an escaped literal whose opening quote ends before `at`.
fn skip_quoted(bytes: &[u8], mut at: usize, quote: u8) -> usize {
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            byte if byte == quote => return at + 1,
            _ => at += 1,
        }
    }
    at
}

/// Past a char literal (`'x'`, `'\\n'`, `'\\u{1F600}'`, `'é'`) at `at`, with
/// `true`; or past a lifetime or label (`'a`, `'static`), with `false`.
fn skip_char_or_lifetime(bytes: &[u8], at: usize) -> (usize, bool) {
    match bytes.get(at + 1) {
        Some(b'\\') => (skip_quoted(bytes, at + 3, b'\''), true),
        Some(&lead) => {
            let width = match lead {
                0xF0..=0xFF => 4,
                0xE0..=0xEF => 3,
                0xC0..=0xDF => 2,
                _ => 1,
            };
            if bytes.get(at + 1 + width) == Some(&b'\'') {
                (at + 2 + width, true)
            } else {
                let mut end = at + 1;
                while end < bytes.len() && is_ident_byte(bytes[end]) {
                    end += 1;
                }
                (end, false)
            }
        }
        None => (at + 1, false),
    }
}

/// Past a `r"…"`, `r#"…"#`, `b"…"`, `br#"…"#`, `c"…"` or `cr"…"` literal at
/// `at`; `None` when the letters start an identifier instead.
fn skip_prefixed_string(bytes: &[u8], at: usize) -> Option<usize> {
    let mut next = at;
    if matches!(bytes[next], b'b' | b'c') {
        next += 1;
    }
    let raw = bytes.get(next) == Some(&b'r');
    if raw {
        next += 1;
    }
    let hashes = bytes[next..]
        .iter()
        .take_while(|byte| **byte == b'#')
        .count();
    next += hashes;
    if bytes.get(next) != Some(&b'"') || (!raw && (hashes > 0 || next == at)) {
        return None;
    }
    if !raw {
        return Some(skip_quoted(bytes, next + 1, b'"'));
    }
    let mut end = next + 1;
    while end < bytes.len() {
        if bytes[end] == b'"'
            && bytes[end + 1..].iter().take_while(|b| **b == b'#').count() >= hashes
        {
            return Some(end + 1 + hashes);
        }
        end += 1;
    }
    Some(end)
}
