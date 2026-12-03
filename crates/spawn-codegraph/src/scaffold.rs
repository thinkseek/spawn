//! Small pieces every extractor needs: the file name and extension of a
//! repository path, which bytes continue an identifier in the hand-written
//! lexers, and the character cursor those lexers step through their source
//! with.

use spawn_core::feature_deps::Scope;

/// The last component of `path` (`a/b/c.rs` -> `c.rs`).
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The extension of `path`'s file name (`a/b/c.rs` -> `c.rs`'s `rs`), `None`
/// when the name has no dot or starts with one (`.gitignore`).
pub(crate) fn extension(path: &str) -> Option<&str> {
    let name = file_name(path);
    name.rfind('.')
        .filter(|at| *at > 0)
        .map(|at| &name[at + 1..])
}

/// An identifier's first byte in Rust, Python and Go: a letter, `_`, or a
/// non-ASCII byte (the first byte of a UTF-8 sequence).
pub(crate) const fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

/// A later identifier byte: as [`is_ident_start`], or an ASCII digit.
pub(crate) const fn is_ident_byte(byte: u8) -> bool {
    is_ident_start(byte) || byte.is_ascii_digit()
}

/// [`is_ident_start`] for ECMAScript, where `$` is a letter.
pub(crate) const fn is_js_ident_start(byte: u8) -> bool {
    is_ident_start(byte) || byte == b'$'
}

/// [`is_ident_byte`] for ECMAScript.
pub(crate) const fn is_js_ident_byte(byte: u8) -> bool {
    is_js_ident_start(byte) || byte.is_ascii_digit()
}

/// `text` without a leading byte-order mark.
pub(crate) fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// The scope of an edge from a file, given whether the path is a test path.
pub(crate) const fn scope(test: bool) -> Scope {
    if test { Scope::Test } else { Scope::Prod }
}

/// The character `chars` holds at `at`.
pub(crate) fn peek(chars: &[char], at: usize) -> Option<char> {
    chars.get(at).copied()
}

/// The character `offset` positions after `at`.
pub(crate) fn peek_at(chars: &[char], at: usize, offset: usize) -> Option<char> {
    chars.get(at + offset).copied()
}

/// Take one character, advancing `at` and `line` on a newline.
pub(crate) fn bump(chars: &[char], at: &mut usize, line: &mut u32) -> Option<char> {
    let c = peek(chars, *at)?;
    *at += 1;
    if c == '\n' {
        *line += 1;
    }
    Some(c)
}
