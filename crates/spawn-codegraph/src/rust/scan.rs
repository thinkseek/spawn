//! Pre-lex byte scans for Rust shebang stripping and iterative bracket-depth bounds.

use super::MAX_NESTING;
use crate::scaffold::{is_ident_byte, strip_bom};

pub(super) fn source_text(text: &str) -> &str {
    let text = strip_bom(text);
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
            return text.find('\n').map_or("", |nl| &text[nl..]);
        }
    }
    text
}

pub(super) fn bracket_depth(text: &str) -> usize {
    let text = strip_bom(text);
    let whole = bracket_depth_of(text);
    if text.starts_with("#!") {
        whole.max(bracket_depth_of(
            text.find('\n').map_or("", |nl| &text[nl..]),
        ))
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
            at = skip_char_or_lifetime(bytes, at);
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

fn starts_comment(bytes: &[u8], at: usize) -> bool {
    bytes[at] == b'/' && matches!(bytes.get(at + 1), Some(b'/' | b'*'))
}

fn skip_comment(bytes: &[u8], mut at: usize) -> usize {
    if bytes.get(at + 1) == Some(&b'*') {
        let mut level = 1;
        at += 2;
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
        return at;
    }
    while at < bytes.len() && bytes[at] != b'\n' {
        at += 1;
    }
    at
}

fn skip_quoted(bytes: &[u8], mut at: usize, quote: u8) -> usize {
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b if b == quote => return at + 1,
            _ => at += 1,
        }
    }
    at
}

fn skip_char_or_lifetime(bytes: &[u8], at: usize) -> usize {
    match bytes.get(at + 1) {
        Some(b'\\') => skip_quoted(bytes, at + 3, b'\''),
        Some(&lead) => {
            let width = match lead {
                0xF0..=0xFF => 4,
                0xE0..=0xEF => 3,
                0xC0..=0xDF => 2,
                _ => 1,
            };
            if bytes.get(at + 1 + width) == Some(&b'\'') {
                at + 2 + width
            } else {
                let mut end = at + 1;
                while end < bytes.len() && is_ident_byte(bytes[end]) {
                    end += 1;
                }
                end
            }
        }
        None => at + 1,
    }
}

fn skip_prefixed_string(bytes: &[u8], at: usize) -> Option<usize> {
    let mut next = at + usize::from(matches!(bytes[at], b'b' | b'c'));
    let raw = bytes.get(next) == Some(&b'r');
    next += usize::from(raw);
    let hashes = bytes[next..].iter().take_while(|&&b| b == b'#').count();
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
            && bytes[end + 1..].iter().take_while(|&&b| b == b'#').count() >= hashes
        {
            return Some(end + 1 + hashes);
        }
        end += 1;
    }
    Some(end)
}
