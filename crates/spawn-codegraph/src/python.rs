//! Iterative hand-written lexer and static import/export extractor for Python (`.py`, `.pyi`).

use std::collections::BTreeSet;

use spawn_core::feature_deps::{EdgeKind, Language, Scope};

use crate::scaffold::{
    ByteCursor, decode_escape, extension, file_name, has_test_dir, is_ident_byte, is_ident_start,
    push_utf8, strip_bom,
};

const MAX_BRACKET_DEPTH: usize = 256;
const MAX_FSTRING_DEPTH: usize = 32;

pub(crate) fn is_python_source(path: &str) -> bool {
    matches!(extension(path), Some("py" | "pyi"))
}

pub(crate) fn is_package_init(path: &str) -> bool {
    matches!(file_name(path), "__init__.py" | "__init__.pyi")
}

pub(crate) fn is_test_path(path: &str) -> bool {
    if has_test_dir(path) {
        return true;
    }
    let name = file_name(path);
    let Some(stem) = name
        .strip_suffix(".py")
        .or_else(|| name.strip_suffix(".pyi"))
    else {
        return false;
    };
    stem == "conftest"
        || stem.starts_with("test_")
        || stem.starts_with("test-")
        || stem.ends_with("_test")
        || stem.ends_with("-test")
}

pub(crate) fn scope_of(path: &str) -> Scope {
    crate::scaffold::scope(is_test_path(path))
}

pub(crate) const fn language() -> Language {
    Language::Python
}

/// One imported name inside a `from ... import ...` statement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PyImported {
    /// `orig` or `orig as alias`.
    Named {
        /// Original symbol name exported by the target module.
        orig: String,
        /// Local binding name (`orig` when unaliased).
        alias: String,
        /// Whether an explicit `as` clause was written in source.
        explicit_alias: bool,
    },
    /// `from pkg import *`.
    Star,
}

/// One Python import or constant `importlib.import_module(...)` statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PyImport {
    /// Relative level (`0` for absolute, `1` for `.`, `2` for `..`, ...).
    pub level: usize,
    /// Dotted module path without leading dots (`""` for `from . import x`).
    pub module: String,
    /// Bound names for `from ... import ...`.
    pub names: Vec<PyImported>,
    /// Edge kind before `__init__.py` barrel re-export promotion.
    pub kind: EdgeKind,
    /// 1-based line number of the statement or call.
    pub line: u32,
    /// Whether the import sits inside an `if TYPE_CHECKING:` block.
    pub type_checking: bool,
    /// Whether the import sits outside `def` / `class` scopes.
    pub top_level: bool,
    /// Literal `package="..."` argument passed to a relative `importlib.import_module` call.
    pub package_arg: Option<String>,
}

/// Static facts extracted from one `.py` or `.pyi` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PyFacts {
    /// Parsed `import` and `from ... import ...` statements in source order.
    pub imports: Vec<PyImport>,
    /// Top-level symbols defined, assigned, or imported in the module.
    pub exports: BTreeSet<String>,
    /// String literal entries statically listed in top-level `__all__`.
    pub explicit_all: BTreeSet<String>,
    /// 1-based lines of non-literal or unanchored `import_module(...)` calls.
    pub dynamic_unresolved: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    LineStart { indent: usize },
    Newline,
    Ident(String),
    Str(String),
    FString,
    Dot,
    ColonEq,
    Punct(u8),
    Value,
}

struct Token {
    tok: Tok,
    line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FStringMode {
    Text,
    Expr {
        bracket_depth: usize,
        in_format_spec: bool,
    },
    FormatSpec,
}

#[derive(Debug, Clone)]
struct FStringFrame {
    quote: u8,
    triple: bool,
    raw: bool,
    line: u32,
    mode: FStringMode,
}

fn string_prefix_kind(prefix: &[u8]) -> Option<(bool, bool)> {
    match prefix {
        [a] => match a.to_ascii_lowercase() {
            b'r' => Some((true, false)),
            b'f' => Some((false, true)),
            b'u' | b'b' => Some((false, false)),
            _ => None,
        },
        [a, b] => match (a.to_ascii_lowercase(), b.to_ascii_lowercase()) {
            (b'r', b'f') | (b'f', b'r') => Some((true, true)),
            (b'r', b'b') | (b'b', b'r') => Some((true, false)),
            _ => None,
        },
        _ => None,
    }
}

struct Lexer<'a> {
    cur: ByteCursor<'a>,
    tokens: Vec<Token>,
    bracket_depth: usize,
    at_logical_start: bool,
    line_indent: usize,
    line_start_num: u32,
    fstrings: Vec<FStringFrame>,
}

impl<'a> Lexer<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            cur: ByteCursor::new(bytes),
            tokens: Vec::new(),
            bracket_depth: 0,
            at_logical_start: true,
            line_indent: 0,
            line_start_num: 1,
            fstrings: Vec::new(),
        }
    }

    fn starts_triple(&self, quote: u8) -> bool {
        self.cur.starts_with(&[quote, quote, quote])
    }

    fn emit_line_start_if_needed(&mut self) {
        if self.at_logical_start && self.bracket_depth == 0 && self.fstrings.is_empty() {
            self.tokens.push(Token {
                tok: Tok::LineStart {
                    indent: self.line_indent,
                },
                line: self.line_start_num,
            });
            self.at_logical_start = false;
        }
    }

    fn push(&mut self, tok: Tok, line: u32) {
        self.emit_line_start_if_needed();
        self.tokens.push(Token { tok, line });
    }

    fn push_open_bracket(&mut self, byte: u8, line: u32) -> Result<(), String> {
        if self.bracket_depth >= MAX_BRACKET_DEPTH {
            return Err(format!(
                "brackets nest past {MAX_BRACKET_DEPTH} levels at line {line}"
            ));
        }
        self.bracket_depth += 1;
        self.cur.at += 1;
        self.push(Tok::Punct(byte), line);
        Ok(())
    }

    fn finish_fstring(&mut self) {
        if let Some(popped) = self.fstrings.pop()
            && self.fstrings.is_empty()
        {
            self.push(Tok::FString, popped.line);
        }
    }

    fn scan_unicode_hex(&mut self, count: usize, out: &mut Vec<u8>) {
        let end = (self.cur.at + count).min(self.cur.bytes.len());
        let slice = &self.cur.bytes[self.cur.at..end];
        self.cur.at = end;
        if slice.len() == count
            && let Some(ch) = std::str::from_utf8(slice)
                .ok()
                .and_then(|s| u32::from_str_radix(s, 16).ok())
                .and_then(char::from_u32)
        {
            push_utf8(out, ch);
        } else {
            out.extend_from_slice(slice);
        }
    }

    fn scan_string(
        &mut self,
        quote: u8,
        triple: bool,
        raw: bool,
        opened: u32,
    ) -> Result<String, String> {
        let mut out = Vec::new();
        while let Some(byte) = self.cur.peek() {
            if triple && self.starts_triple(quote) {
                self.cur.at += 3;
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            if !triple && byte == quote {
                self.cur.at += 1;
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            if !triple && matches!(byte, b'\n' | b'\r') {
                self.cur.consume_newline();
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            if byte == b'\\' {
                self.cur.at += 1;
                if self.cur.consume_newline() {
                    if raw {
                        out.extend_from_slice(b"\\\n");
                    }
                    continue;
                }
                let Some(next) = self.cur.peek() else {
                    break;
                };
                self.cur.at += 1;
                if raw {
                    out.extend_from_slice(&[b'\\', next]);
                } else if let Some(dec) = decode_escape(next, true, false) {
                    out.push(dec);
                } else {
                    match next {
                        b'x' => self.scan_unicode_hex(2, &mut out),
                        b'u' => self.scan_unicode_hex(4, &mut out),
                        b'U' => self.scan_unicode_hex(8, &mut out),
                        other => out.extend_from_slice(&[b'\\', other]),
                    }
                }
                continue;
            }
            if self.cur.consume_newline() {
                out.push(b'\n');
            } else {
                out.push(byte);
                self.cur.at += 1;
            }
        }
        if triple {
            Err(format!(
                "triple-quoted string opened at line {opened} never closes"
            ))
        } else {
            Ok(String::from_utf8_lossy(&out).into_owned())
        }
    }

    fn advance_fstring_text(&mut self) -> Result<(), String> {
        let Some(frame) = self.fstrings.last().cloned() else {
            return Ok(());
        };
        while let Some(byte) = self.cur.peek() {
            if (frame.triple && self.starts_triple(frame.quote))
                || (!frame.triple && (byte == frame.quote || matches!(byte, b'\n' | b'\r')))
            {
                if frame.triple {
                    self.cur.at += 3;
                } else if !self.cur.consume_newline() {
                    self.cur.at += 1;
                }
                self.finish_fstring();
                return Ok(());
            }
            if byte == b'\\' {
                self.cur.at += 1;
                if !self.cur.consume_newline()
                    && let Some(next) = self.cur.peek()
                {
                    self.cur.at += 1;
                    if !frame.raw && next == b'N' && self.cur.peek() == Some(b'{') {
                        self.cur.at += 1;
                        while let Some(b) = self.cur.peek() {
                            if matches!(b, b'\n' | b'\r') {
                                break;
                            }
                            self.cur.at += 1;
                            if b == b'}' {
                                break;
                            }
                        }
                    }
                }
            } else if byte == b'{' {
                if self.cur.peek_at(1) == Some(b'{') {
                    self.cur.at += 2;
                } else {
                    self.cur.at += 1;
                    if let Some(top) = self.fstrings.last_mut() {
                        top.mode = FStringMode::Expr {
                            bracket_depth: 0,
                            in_format_spec: false,
                        };
                    }
                    return Ok(());
                }
            } else if byte == b'}' && self.cur.peek_at(1) == Some(b'}') {
                self.cur.at += 2;
            } else if !self.cur.consume_newline() {
                self.cur.at += 1;
            }
        }
        Err(format!(
            "f-string opened at line {} never closes",
            frame.line
        ))
    }

    fn advance_fstring_format_spec(&mut self) -> Result<(), String> {
        let Some((frame_line, triple)) = self
            .fstrings
            .last()
            .filter(|f| f.mode == FStringMode::FormatSpec)
            .map(|f| (f.line, f.triple))
        else {
            return Ok(());
        };
        while let Some(byte) = self.cur.peek() {
            if !triple && matches!(byte, b'\n' | b'\r') {
                return Err(format!(
                    "unclosed f-string format spec on line {frame_line}"
                ));
            }
            if byte == b'\\' {
                self.cur.at += 1;
                if !self.cur.consume_newline() && self.cur.peek().is_some() {
                    self.cur.at += 1;
                }
                continue;
            }
            match byte {
                b'{' => {
                    self.cur.at += 1;
                    if let Some(top) = self.fstrings.last_mut() {
                        top.mode = FStringMode::Expr {
                            bracket_depth: 0,
                            in_format_spec: true,
                        };
                    }
                    return Ok(());
                }
                b'}' => {
                    self.cur.at += 1;
                    if let Some(top) = self.fstrings.last_mut() {
                        top.mode = FStringMode::Text;
                    }
                    return self.advance_fstring_text();
                }
                _ if self.cur.consume_newline() => {}
                _ => self.cur.at += 1,
            }
        }
        Err(format!("f-string opened at line {frame_line} never closes"))
    }

    fn open_string(
        &mut self,
        quote: u8,
        raw: bool,
        fstring: bool,
        line: u32,
    ) -> Result<(), String> {
        let triple = self.starts_triple(quote);
        self.cur.at += if triple { 3 } else { 1 };
        if !fstring {
            let text = self.scan_string(quote, triple, raw, line)?;
            self.push(Tok::Str(text), line);
            return Ok(());
        }
        self.emit_line_start_if_needed();
        if self.fstrings.len() >= MAX_FSTRING_DEPTH {
            return Err(format!(
                "f-strings nest past {MAX_FSTRING_DEPTH} levels at line {line}"
            ));
        }
        self.fstrings.push(FStringFrame {
            quote,
            triple,
            raw,
            line,
            mode: FStringMode::Text,
        });
        self.advance_fstring_text()
    }

    fn advance_fstring_expr_punct(&mut self, byte: u8, line: u32) -> Result<bool, String> {
        let next_is_eq = self.cur.peek_at(1) == Some(b'=');
        let Some(FStringMode::Expr {
            bracket_depth,
            in_format_spec,
        }) = self.fstrings.last_mut().map(|f| &mut f.mode)
        else {
            return Ok(false);
        };
        let in_fmt = *in_format_spec;
        match byte {
            b'(' | b'[' | b'{' => {
                *bracket_depth += 1;
                self.push_open_bracket(byte, line)?;
            }
            b')' | b']' => {
                *bracket_depth = bracket_depth.saturating_sub(1);
                self.bracket_depth = self.bracket_depth.saturating_sub(1);
                self.cur.at += 1;
                self.push(Tok::Punct(byte), line);
            }
            b'}' if *bracket_depth > 0 => {
                *bracket_depth -= 1;
                self.bracket_depth = self.bracket_depth.saturating_sub(1);
                self.cur.at += 1;
                self.push(Tok::Punct(byte), line);
            }
            b'}' => {
                self.cur.at += 1;
                if let Some(top) = self.fstrings.last_mut() {
                    top.mode = if in_fmt {
                        FStringMode::FormatSpec
                    } else {
                        FStringMode::Text
                    };
                }
                if in_fmt {
                    self.advance_fstring_format_spec()?;
                } else {
                    self.advance_fstring_text()?;
                }
            }
            b':' if !in_fmt && *bracket_depth == 0 && !next_is_eq => {
                self.cur.at += 1;
                if let Some(top) = self.fstrings.last_mut() {
                    top.mode = FStringMode::FormatSpec;
                }
                self.advance_fstring_format_spec()?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn step_logical_start(&mut self, byte: u8) -> bool {
        if !(self.at_logical_start && self.bracket_depth == 0 && self.fstrings.is_empty()) {
            return false;
        }
        match byte {
            b' ' => {
                self.line_indent += 1;
                self.cur.at += 1;
            }
            b'\t' => {
                self.line_indent = (self.line_indent / 8 + 1) * 8;
                self.cur.at += 1;
            }
            b'#' | b'\n' | b'\r' => {
                if byte == b'#' {
                    self.cur.skip_until_newline();
                }
                self.cur.consume_newline();
                self.line_indent = 0;
                self.line_start_num = self.cur.line;
            }
            b'\\' if matches!(self.cur.peek_at(1), Some(b'\n' | b'\r')) => {
                self.cur.at += 1;
                self.cur.consume_newline();
            }
            _ => return false,
        }
        true
    }

    fn step_token(&mut self, byte: u8, line: u32) -> Result<(), String> {
        if byte == b'\\' && matches!(self.cur.peek_at(1), Some(b'\n' | b'\r')) {
            self.cur.at += 1;
            self.cur.consume_newline();
        } else if byte == b'#' {
            self.cur.skip_until_newline();
        } else if matches!(byte, b' ' | b'\t' | b'\x0c') {
            self.cur.at += 1;
        } else if matches!(byte, b'\n' | b'\r') {
            self.cur.consume_newline();
            if self.bracket_depth == 0 && self.fstrings.is_empty() {
                if !self.at_logical_start {
                    self.tokens.push(Token {
                        tok: Tok::Newline,
                        line,
                    });
                }
                self.at_logical_start = true;
                self.line_indent = 0;
                self.line_start_num = self.cur.line;
            }
        } else if matches!(byte, b'\'' | b'"') {
            self.open_string(byte, false, false, line)?;
        } else if is_ident_start(byte) {
            let word = self.cur.eat_while(is_ident_byte);
            if let Some(q @ (b'\'' | b'"')) = self.cur.peek()
                && let Some((raw, fstring)) = string_prefix_kind(word)
            {
                self.open_string(q, raw, fstring, line)?;
            } else {
                self.push(Tok::Ident(String::from_utf8_lossy(word).into_owned()), line);
            }
        } else if byte.is_ascii_digit()
            || (byte == b'.' && self.cur.peek_at(1).is_some_and(|b| b.is_ascii_digit()))
        {
            self.cur.at += 1;
            while let Some(b) = self.cur.peek() {
                if is_ident_byte(b) || b == b'.' {
                    self.cur.at += 1;
                } else if matches!(b, b'e' | b'E')
                    && matches!(self.cur.peek_at(1), Some(b'+' | b'-'))
                {
                    self.cur.at += 2;
                } else {
                    break;
                }
            }
            self.push(Tok::Value, line);
        } else if byte == b'.' {
            self.cur.at += 1;
            self.push(Tok::Dot, line);
        } else if self.advance_fstring_expr_punct(byte, line)? {
        } else if byte == b':' && self.cur.peek_at(1) == Some(b'=') {
            self.cur.at += 2;
            self.push(Tok::ColonEq, line);
        } else if matches!(byte, b'(' | b'[' | b'{') {
            self.push_open_bracket(byte, line)?;
        } else {
            if matches!(byte, b')' | b']' | b'}') {
                self.bracket_depth = self.bracket_depth.saturating_sub(1);
            }
            self.cur.at += 1;
            self.push(Tok::Punct(byte), line);
        }
        Ok(())
    }

    fn run(mut self) -> Result<Vec<Token>, String> {
        while let Some(byte) = self.cur.peek() {
            match self.fstrings.last().map(|f| f.mode) {
                Some(FStringMode::Text) => {
                    self.advance_fstring_text()?;
                    continue;
                }
                Some(FStringMode::FormatSpec) => {
                    self.advance_fstring_format_spec()?;
                    continue;
                }
                _ => {}
            }
            let line = self.cur.line;
            if !self.step_logical_start(byte) {
                self.step_token(byte, line)?;
            }
        }
        if let Some(frame) = self.fstrings.last() {
            return Err(format!(
                "f-string opened at line {} never closes",
                frame.line
            ));
        }
        if !self.at_logical_start
            || !matches!(
                self.tokens.last().map(|t| &t.tok),
                Some(Tok::Newline) | None
            )
        {
            self.tokens.push(Token {
                tok: Tok::Newline,
                line: self.cur.line,
            });
        }
        Ok(self.tokens)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    TypeChecking,
    DefOrClass,
    Other,
}

fn step_depth(depth: &mut usize, tok: &Tok) -> bool {
    match tok {
        Tok::Punct(b'(' | b'[' | b'{') => *depth += 1,
        Tok::Punct(b')' | b']' | b'}') => *depth = depth.saturating_sub(1),
        _ => return false,
    }
    true
}

fn split_depth0(
    tokens: &[Token],
    keep_empty: bool,
    mut sep: impl FnMut(&Tok) -> bool,
) -> Vec<&[Token]> {
    let (mut out, mut start, mut depth) = (Vec::new(), 0, 0);
    for (idx, token) in tokens.iter().enumerate() {
        if !step_depth(&mut depth, &token.tok) && depth == 0 && sep(&token.tok) {
            if keep_empty || start < idx {
                out.push(&tokens[start..idx]);
            }
            start = idx + 1;
        }
    }
    if keep_empty || start < tokens.len() {
        out.push(&tokens[start..]);
    }
    out
}

fn ident_of(token: Option<&Token>) -> Option<&str> {
    match token.map(|t| &t.tok) {
        Some(Tok::Ident(w)) => Some(w),
        _ => None,
    }
}

fn parse_dotted(
    tokens: &[Token],
    at: &mut usize,
    stop_at_import: bool,
    allow_empty: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    while let Some(tok) = tokens.get(*at) {
        match &tok.tok {
            Tok::Ident(w)
                if stop_at_import && w == "import" && (allow_empty || !parts.is_empty()) =>
            {
                break;
            }
            Tok::Ident(seg) if !(parts.is_empty() && seg == "as") => {
                parts.push(seg.as_str());
                *at += 1;
                if tokens.get(*at).is_some_and(|t| t.tok == Tok::Dot) {
                    *at += 1;
                } else {
                    break;
                }
            }
            _ => return None,
        }
    }
    (allow_empty || !parts.is_empty()).then(|| parts.join("."))
}

struct Parser {
    importlib_aliases: BTreeSet<String>,
    import_module_fns: BTreeSet<String>,
    blocks: Vec<(usize, BlockKind)>,
    facts: PyFacts,
}

impl Parser {
    fn new() -> Self {
        Self {
            importlib_aliases: BTreeSet::from(["importlib".to_string()]),
            import_module_fns: BTreeSet::new(),
            blocks: Vec::new(),
            facts: PyFacts::default(),
        }
    }

    fn has_block(&self, kind: BlockKind) -> bool {
        self.blocks.iter().any(|&(_, k)| k == kind)
    }

    fn run(mut self, tokens: &[Token]) -> PyFacts {
        let mut at = 0;
        while at < tokens.len() {
            let Tok::LineStart { indent } = tokens[at].tok else {
                at += 1;
                continue;
            };
            at += 1;
            let end = tokens[at..]
                .iter()
                .position(|t| t.tok == Tok::Newline)
                .map_or(tokens.len(), |off| at + off);
            let line_tokens = &tokens[at..end];
            at = end + 1;
            if !line_tokens.is_empty() {
                while self.blocks.last().is_some_and(|&(ind, _)| ind >= indent) {
                    self.blocks.pop();
                }
                self.logical_line(indent, line_tokens);
            }
        }
        self.facts
    }

    fn logical_line(&mut self, indent: usize, line_tokens: &[Token]) {
        let tc = self.has_block(BlockKind::TypeChecking);
        let top = !self.has_block(BlockKind::DefOrClass);
        if line_tokens[0].tok == Tok::Punct(b'@') {
            self.scan_importlib_calls(line_tokens, tc, top);
            return;
        }
        if let Some(colon) = find_compound_colon(line_tokens) {
            let (header, suite) = (&line_tokens[..colon], &line_tokens[colon + 1..]);
            let kind = classify_header(header);
            self.scan_importlib_calls(header, tc, top);
            if kind == BlockKind::DefOrClass
                && top
                && let Some(name) = declared_def_or_class_name(header)
            {
                self.facts.exports.insert(name);
            }
            if suite.is_empty() {
                self.blocks.push((indent, kind));
            } else {
                self.simple_statements(
                    suite,
                    tc || kind == BlockKind::TypeChecking,
                    top && kind != BlockKind::DefOrClass,
                );
            }
            return;
        }
        self.simple_statements(line_tokens, tc, top);
    }

    fn simple_statements(&mut self, tokens: &[Token], tc: bool, top: bool) {
        for stmt in split_depth0(tokens, false, |t| *t == Tok::Punct(b';')) {
            let line = stmt[0].line;
            match ident_of(stmt.first()) {
                Some("import") if self.parse_import(&stmt[1..], line, tc, top) => continue,
                Some("from") if self.parse_from(&stmt[1..], line, tc, top) => continue,
                _ => {}
            }
            if top {
                self.record_top_level_assignment(stmt);
            }
            self.scan_importlib_calls(stmt, tc, top);
        }
    }

    fn parse_from(&mut self, tokens: &[Token], line: u32, tc: bool, top: bool) -> bool {
        let mut at = tokens.iter().take_while(|t| t.tok == Tok::Dot).count();
        let level = at;
        let Some(module) = parse_dotted(tokens, &mut at, true, level > 0) else {
            return false;
        };
        if ident_of(tokens.get(at)) != Some("import") {
            return false;
        }
        let mut list = &tokens[at + 1..];
        if list.first().is_some_and(|t| t.tok == Tok::Punct(b'('))
            && list.last().is_some_and(|t| t.tok == Tok::Punct(b')'))
        {
            list = &list[1..list.len() - 1];
        }
        let mut names = Vec::new();
        if list.len() == 1 && list[0].tok == Tok::Punct(b'*') {
            names.push(PyImported::Star);
        } else {
            let mut cur = 0;
            while cur < list.len() {
                if list[cur].tok == Tok::Punct(b',') {
                    cur += 1;
                    continue;
                }
                let Some(orig) = ident_of(list.get(cur)).map(str::to_string) else {
                    return false;
                };
                cur += 1;
                let (alias, explicit_alias) = if ident_of(list.get(cur)) == Some("as") {
                    let Some(a) = ident_of(list.get(cur + 1)).map(str::to_string) else {
                        return false;
                    };
                    cur += 2;
                    (a, true)
                } else {
                    (orig.clone(), false)
                };
                names.push(PyImported::Named {
                    orig,
                    alias,
                    explicit_alias,
                });
                match list.get(cur).map(|t| &t.tok) {
                    Some(Tok::Punct(b',')) => cur += 1,
                    None => break,
                    _ => return false,
                }
            }
        }
        if names.is_empty() {
            return false;
        }
        if level == 0 && module == "importlib" {
            for item in &names {
                if let PyImported::Named { orig, alias, .. } = item
                    && orig == "import_module"
                {
                    self.import_module_fns.insert(alias.clone());
                }
            }
        }
        self.facts.imports.push(PyImport {
            level,
            module,
            names,
            kind: if tc {
                EdgeKind::ImportType
            } else {
                EdgeKind::PyFrom
            },
            line,
            type_checking: tc,
            top_level: top,
            package_arg: None,
        });
        true
    }

    fn parse_import(&mut self, tokens: &[Token], line: u32, tc: bool, top: bool) -> bool {
        let (mut at, mut parsed_any) = (0, false);
        while at < tokens.len() {
            let Some(module) = parse_dotted(tokens, &mut at, false, false) else {
                return false;
            };
            if ident_of(tokens.get(at)) == Some("as") {
                let Some(alias) = ident_of(tokens.get(at + 1)) else {
                    return false;
                };
                at += 2;
                if module == "importlib" {
                    self.importlib_aliases.insert(alias.to_string());
                }
            }
            self.facts.imports.push(PyImport {
                level: 0,
                module,
                names: Vec::new(),
                kind: if tc {
                    EdgeKind::ImportType
                } else {
                    EdgeKind::PyImport
                },
                line,
                type_checking: tc,
                top_level: top,
                package_arg: None,
            });
            parsed_any = true;
            match tokens.get(at).map(|t| &t.tok) {
                Some(Tok::Punct(b',')) => at += 1,
                None => break,
                _ => return false,
            }
        }
        parsed_any
    }

    fn record_top_level_assignment(&mut self, tokens: &[Token]) {
        let Some(name) = ident_of(tokens.first()) else {
            return;
        };
        if matches!(
            name,
            "return" | "yield" | "raise" | "del" | "assert" | "global" | "nonlocal" | "pass"
        ) {
            return;
        }
        let (mut depth, mut eq_idx, mut is_aug_all) = (0usize, None, false);
        let annotated = tokens.get(1).is_some_and(|t| t.tok == Tok::Punct(b':'));
        for (idx, token) in tokens.iter().enumerate().skip(1) {
            if step_depth(&mut depth, &token.tok) || depth > 0 {
                continue;
            }
            match token.tok {
                Tok::Punct(b'=') => {
                    let prev = match tokens[idx - 1].tok {
                        Tok::Punct(p) => Some(p),
                        _ => None,
                    };
                    let eq_eq = tokens
                        .get(idx + 1)
                        .is_some_and(|t| t.tok == Tok::Punct(b'='));
                    if matches!(prev, Some(b'=' | b'!' | b'<' | b'>')) || eq_eq {
                        return;
                    }
                    is_aug_all = name == "__all__" && prev == Some(b'+');
                    if idx == 1 || annotated || is_aug_all {
                        eq_idx = Some(idx);
                    }
                    break;
                }
                Tok::ColonEq => {
                    eq_idx = Some(idx);
                    break;
                }
                Tok::Punct(b'.') if idx == 1 => return,
                _ => {}
            }
        }
        let Some(eq_at) = eq_idx else {
            if annotated {
                self.facts.exports.insert(name.to_string());
            }
            return;
        };
        self.facts.exports.insert(name.to_string());
        let rhs = &tokens[eq_at + 1..];
        if name == "__all__"
            && (eq_at == 1 || is_aug_all || annotated)
            && rhs.len() >= 2
            && matches!(rhs[0].tok, Tok::Punct(b'[' | b'('))
            && matches!(rhs[rhs.len() - 1].tok, Tok::Punct(b']' | b')'))
        {
            for item in split_depth0(&rhs[1..rhs.len() - 1], false, |t| *t == Tok::Punct(b',')) {
                if let Some(s) = folded_str_literal(item).filter(|s| !s.is_empty()) {
                    self.facts.explicit_all.insert(s);
                }
            }
        }
    }

    fn scan_importlib_calls(&mut self, tokens: &[Token], tc: bool, top: bool) {
        let mut idx = 0;
        while idx < tokens.len() {
            let not_attr = idx == 0 || tokens[idx - 1].tok != Tok::Dot;
            let open = if not_attr
                && ident_of(tokens.get(idx)).is_some_and(|o| self.importlib_aliases.contains(o))
                && tokens.get(idx + 1).is_some_and(|t| t.tok == Tok::Dot)
                && ident_of(tokens.get(idx + 2)) == Some("import_module")
                && tokens
                    .get(idx + 3)
                    .is_some_and(|t| t.tok == Tok::Punct(b'('))
            {
                Some(idx + 3)
            } else if not_attr
                && ident_of(tokens.get(idx)).is_some_and(|f| self.import_module_fns.contains(f))
                && tokens
                    .get(idx + 1)
                    .is_some_and(|t| t.tok == Tok::Punct(b'('))
            {
                Some(idx + 1)
            } else {
                None
            };
            let Some(paren_open) = open else {
                idx += 1;
                continue;
            };
            let line = tokens[idx].line;
            let Some(paren_close) = find_matching_paren(tokens, paren_open) else {
                self.facts.dynamic_unresolved.push(line);
                return;
            };
            let args = split_depth0(&tokens[paren_open + 1..paren_close], false, |t| {
                *t == Tok::Punct(b',')
            });
            match parse_importlib_args(&args, line, tc, top) {
                Some(imp) => self.facts.imports.push(imp),
                None => self.facts.dynamic_unresolved.push(line),
            }
            idx = paren_open + 1;
        }
    }
}

fn parse_importlib_args(args: &[&[Token]], line: u32, tc: bool, top: bool) -> Option<PyImport> {
    let (mut pos_name, mut pos_pkg, mut kw_name, mut kw_pkg, mut pos_idx) =
        (None, None, None, None, 0usize);
    for &arg in args {
        if arg.first().is_some_and(|t| t.tok == Tok::Punct(b'*')) {
            if pos_idx == 0 && kw_name.is_none() {
                return None;
            }
            pos_idx += 1;
        } else if let Some(k) = ident_of(arg.first())
            && arg.get(1).is_some_and(|t| t.tok == Tok::Punct(b'='))
        {
            match k {
                "name" => kw_name = Some(&arg[2..]),
                "package" => kw_pkg = Some(&arg[2..]),
                _ => {}
            }
        } else {
            match pos_idx {
                0 => pos_name = Some(arg),
                1 => pos_pkg = Some(arg),
                _ => {}
            }
            pos_idx += 1;
        }
    }
    let spec = kw_name
        .or(pos_name)
        .and_then(folded_str_literal)
        .filter(|s| !s.is_empty())?;
    let dots = spec.bytes().take_while(|&b| b == b'.').count();
    let package_arg = if dots > 0 {
        let pkg_expr = kw_pkg.or(pos_pkg)?;
        if let Some(pkg) = folded_str_literal(pkg_expr) {
            Some((!pkg.is_empty()).then_some(pkg)?)
        } else if matches!(
            pkg_expr,
            [Token { tok: Tok::Ident(w), .. }] if w == "__package__" || w == "__name__"
        ) {
            None
        } else {
            return None;
        }
    } else {
        None
    };
    Some(PyImport {
        level: dots,
        module: spec[dots..].to_string(),
        names: Vec::new(),
        kind: if tc {
            EdgeKind::ImportType
        } else {
            EdgeKind::DynamicImport
        },
        line,
        type_checking: tc,
        top_level: top,
        package_arg,
    })
}

fn find_compound_colon(tokens: &[Token]) -> Option<usize> {
    let first = ident_of(tokens.first())?;
    if !matches!(
        first,
        "if" | "elif"
            | "else"
            | "for"
            | "async"
            | "while"
            | "with"
            | "try"
            | "except"
            | "finally"
            | "def"
            | "class"
            | "match"
            | "case"
    ) {
        return None;
    }
    let mut depth = 0;
    for (idx, token) in tokens.iter().enumerate() {
        if !step_depth(&mut depth, &token.tok) && depth == 0 && token.tok == Tok::Punct(b':') {
            return (idx != 1 || matches!(first, "else" | "try" | "finally" | "except"))
                .then_some(idx);
        }
    }
    None
}

fn strip_outer_parens(mut slice: &[Token]) -> &[Token] {
    while slice.len() >= 2
        && slice[0].tok == Tok::Punct(b'(')
        && find_matching_paren(slice, 0) == Some(slice.len() - 1)
    {
        slice = &slice[1..slice.len() - 1];
    }
    slice
}

fn is_type_checking_expr(expr: &[Token]) -> bool {
    let expr = strip_outer_parens(expr);
    !expr.is_empty()
        && split_depth0(expr, true, |t| matches!(t, Tok::Ident(w) if w == "and"))
            .into_iter()
            .any(|raw| {
                matches!(
                    strip_outer_parens(raw),
                    [Token { tok: Tok::Ident(w), .. }]
                        | [Token { tok: Tok::Ident(_), .. }, Token { tok: Tok::Dot, .. }, Token { tok: Tok::Ident(w), .. }]
                        if w == "TYPE_CHECKING"
                )
            })
}

fn classify_header(header: &[Token]) -> BlockKind {
    match ident_of(header.first()) {
        Some("if" | "elif") if is_type_checking_expr(&header[1..]) => BlockKind::TypeChecking,
        Some("def" | "class") => BlockKind::DefOrClass,
        Some("async") if ident_of(header.get(1)) == Some("def") => BlockKind::DefOrClass,
        _ => BlockKind::Other,
    }
}

fn declared_def_or_class_name(header: &[Token]) -> Option<String> {
    match (
        ident_of(header.first()),
        ident_of(header.get(1)),
        ident_of(header.get(2)),
    ) {
        (Some("def" | "class"), Some(name), _) | (Some("async"), Some("def"), Some(name)) => {
            Some(name.to_string())
        }
        _ => None,
    }
}

fn folded_str_literal(tokens: &[Token]) -> Option<String> {
    let slice = strip_outer_parens(tokens);
    if slice.is_empty() {
        return None;
    }
    let mut out = String::new();
    for token in slice {
        let Tok::Str(s) = &token.tok else {
            return None;
        };
        out.push_str(s);
    }
    Some(out)
}

fn find_matching_paren(tokens: &[Token], open_at: usize) -> Option<usize> {
    let mut depth = 0;
    for (idx, token) in tokens.iter().enumerate().skip(open_at) {
        if step_depth(&mut depth, &token.tok) && depth == 0 {
            return (token.tok == Tok::Punct(b')')).then_some(idx);
        }
    }
    None
}

/// Extract static module imports, exports, and dynamic unresolved lines from a Python file.
pub fn parse(text: &str) -> Result<PyFacts, String> {
    if text.len() as u64 > crate::MAX_SOURCE_BYTES {
        return Err(format!(
            "source exceeds MAX_SOURCE_BYTES ({} bytes)",
            crate::MAX_SOURCE_BYTES
        ));
    }
    let tokens = Lexer::new(strip_bom(text).as_bytes()).run()?;
    Ok(Parser::new().run(&tokens))
}
