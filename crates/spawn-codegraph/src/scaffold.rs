//! Shared path, identifier, and cursor helpers for all extractors.

use spawn_core::feature_deps::Scope;

pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub(crate) fn extension(path: &str) -> Option<&str> {
    let name = file_name(path);
    name.rfind('.')
        .filter(|&at| at > 0)
        .map(|at| &name[at + 1..])
}

pub(crate) const fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

pub(crate) const fn is_ident_byte(byte: u8) -> bool {
    is_ident_start(byte) || byte.is_ascii_digit()
}

pub(crate) const fn is_js_ident_start(byte: u8) -> bool {
    is_ident_start(byte) || byte == b'$'
}

pub(crate) const fn is_js_ident_byte(byte: u8) -> bool {
    is_js_ident_start(byte) || byte.is_ascii_digit()
}

pub(crate) fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

pub(crate) const fn scope(test: bool) -> Scope {
    if test { Scope::Test } else { Scope::Prod }
}

pub(crate) fn has_test_dir(path: &str) -> bool {
    path.rsplit_once('/').is_some_and(|(dir, _)| {
        dir.split('/')
            .any(|seg| matches!(seg, "test" | "tests" | "__tests__"))
    })
}

pub(crate) fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.contains(&item) {
        list.push(item);
    }
}

pub(crate) const fn decode_escape(b: u8, allow_av_sq: bool, allow_slash: bool) -> Option<u8> {
    match b {
        b'"' | b'\\' => Some(b),
        b'\'' if allow_av_sq => Some(b'\''),
        b'/' if allow_slash => Some(b'/'),
        b'n' => Some(b'\n'),
        b'r' => Some(b'\r'),
        b't' => Some(b'\t'),
        b'b' => Some(0x08),
        b'f' => Some(0x0c),
        b'a' if allow_av_sq => Some(0x07),
        b'v' if allow_av_sq => Some(0x0b),
        _ => None,
    }
}

pub(crate) fn push_utf8(out: &mut Vec<u8>, ch: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
}

pub(crate) struct CharCursor {
    chars: Vec<char>,
    at: usize,
    pub(crate) line: u32,
}

impl CharCursor {
    pub(crate) fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            at: 0,
            line: 1,
        }
    }

    pub(crate) fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    pub(crate) fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.at + offset).copied()
    }

    pub(crate) fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }

    pub(crate) fn bump_n(&mut self, n: usize) {
        for _ in 0..n {
            self.bump();
        }
    }

    pub(crate) fn starts_with(&self, text: &str) -> bool {
        text.chars()
            .enumerate()
            .all(|(offset, c)| self.peek_at(offset) == Some(c))
    }

    pub(crate) fn eat_while(&mut self, mut pred: impl FnMut(char) -> bool) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek().filter(|&c| pred(c)) {
            out.push(c);
            self.bump();
        }
        out
    }

    pub(crate) fn skip_until_newline(&mut self) {
        while self.peek().is_some_and(|c| c != '\n') {
            self.bump();
        }
    }

    pub(crate) fn eat_newline(&mut self) -> bool {
        match self.peek() {
            Some('\n') => {
                self.bump();
                true
            }
            Some('\r') if self.peek_at(1) == Some('\n') => {
                self.bump_n(2);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn read_radix(
        &mut self,
        radix: u32,
        digits: usize,
        mut value: u32,
    ) -> Result<u32, Option<char>> {
        for _ in 0..digits {
            let ch = self.bump().ok_or(None)?;
            let d = ch.to_digit(radix).ok_or(Some(ch))?;
            value = value * radix + d;
        }
        Ok(value)
    }
}

pub(crate) struct ByteCursor<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) at: usize,
    pub(crate) line: u32,
}

impl<'a> ByteCursor<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            at: 0,
            line: 1,
        }
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    pub(crate) fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.at + offset).copied()
    }

    pub(crate) fn starts_with(&self, needle: &[u8]) -> bool {
        self.bytes.get(self.at..self.at + needle.len()) == Some(needle)
    }

    pub(crate) fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.at += 1;
        if b == b'\n' {
            self.line += 1;
        }
        Some(b)
    }

    pub(crate) fn consume_newline(&mut self) -> bool {
        match self.peek() {
            Some(b'\n') => {
                self.at += 1;
                self.line += 1;
                true
            }
            Some(b'\r') => {
                self.at += 1 + usize::from(self.peek_at(1) == Some(b'\n'));
                self.line += 1;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn skip_until_newline(&mut self) {
        while self.peek().is_some_and(|b| b != b'\n' && b != b'\r') {
            self.at += 1;
        }
    }

    pub(crate) fn eat_while(&mut self, mut pred: impl FnMut(u8) -> bool) -> &'a [u8] {
        let start = self.at;
        while self.peek().is_some_and(&mut pred) {
            self.at += 1;
        }
        &self.bytes[start..self.at]
    }
}
