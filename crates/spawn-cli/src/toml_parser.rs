//! Zero-dependency safe-Rust TOML v1.0 subset parser returning `serde_json::Value`
//! with 1-based `line:col` diagnostics.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Map, Number, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.col, self.message)
    }
}

impl std::error::Error for ParseError {}

const MAX_DEPTH: usize = 64;

pub fn parse(input: &str) -> Result<Value, ParseError> {
    Parser::new(input).parse_document()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableOrigin {
    Root,
    Header,
    Implicit,
    Dotted,
    Inline,
    ArrayElement,
}

#[derive(Debug)]
enum TomlNode {
    Table {
        origin: TableOrigin,
        touched_by_dotted: bool,
        entries: BTreeMap<String, TomlNode>,
    },
    ArrayOfTables(Vec<TomlNode>),
    Value(Value),
}

impl TomlNode {
    fn new_table(origin: TableOrigin) -> Self {
        Self::Table {
            origin,
            touched_by_dotted: false,
            entries: BTreeMap::new(),
        }
    }

    fn into_json(self) -> Value {
        match self {
            Self::Table { entries, .. } => {
                let mut map = Map::new();
                for (k, v) in entries {
                    map.insert(k, v.into_json());
                }
                Value::Object(map)
            }
            Self::ArrayOfTables(items) => {
                Value::Array(items.into_iter().map(Self::into_json).collect())
            }
            Self::Value(v) => v,
        }
    }
}

#[derive(Debug, Clone)]
enum TableStep {
    Key(String),
    LastElement(String),
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    line: usize,
    col: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            pos: 0,
            line: 1,
            col: 1,
            depth: 0,
        }
    }

    fn err(&self, message: impl Into<String>) -> ParseError {
        err_at(self.line, self.col, message)
    }

    fn remaining(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.remaining().chars().next()
    }

    fn starts_with(&self, prefix: &str) -> bool {
        self.remaining().starts_with(prefix)
    }

    fn advance(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(ch)
    }

    fn advance_n(&mut self, n: usize) {
        for _ in 0..n {
            self.advance();
        }
    }

    fn skip_hws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.advance();
        }
    }

    fn skip_comment(&mut self) -> Result<(), ParseError> {
        if self.peek() == Some('#') {
            self.advance();
            while let Some(ch) = self.peek() {
                if matches!(ch, '\n' | '\r') {
                    break;
                }
                if is_disallowed_control(ch) {
                    return Err(self.err("control character is not allowed in comment"));
                }
                self.advance();
            }
        }
        Ok(())
    }

    fn consume_newline(&mut self) -> Result<bool, ParseError> {
        match self.peek() {
            Some('\n') => {
                self.advance();
                Ok(true)
            }
            Some('\r') if self.starts_with("\r\n") => {
                self.advance_n(2);
                Ok(true)
            }
            Some('\r') => Err(self.err("bare carriage return is not valid in TOML")),
            _ => Ok(false),
        }
    }

    fn skip_ws_newlines_and_comments(&mut self) -> Result<(), ParseError> {
        loop {
            self.skip_hws();
            self.skip_comment()?;
            if !self.consume_newline()? {
                return Ok(());
            }
        }
    }

    fn expect_line_end(&mut self) -> Result<(), ParseError> {
        self.skip_hws();
        self.skip_comment()?;
        if self.peek().is_none() || self.consume_newline()? {
            return Ok(());
        }
        let found = self.peek().map_or_else(
            || "end of input".to_string(),
            |c| format!("unexpected character '{c}'"),
        );
        Err(self.err(format!("expected newline or comment, found {found}")))
    }

    fn parse_document(&mut self) -> Result<Value, ParseError> {
        let mut root = TomlNode::new_table(TableOrigin::Root);
        let mut current_path = Vec::new();
        loop {
            self.skip_ws_newlines_and_comments()?;
            let Some(ch) = self.peek() else { break };
            if ch == '[' {
                current_path = self.parse_table_header(&mut root)?;
            } else {
                let (line, col) = (self.line, self.col);
                let key_path = self.parse_dotted_key()?;
                self.skip_hws();
                if self.peek() != Some('=') {
                    return Err(self.err("expected '=' after key"));
                }
                self.advance();
                self.skip_hws();
                let value = self.parse_value()?;
                self.expect_line_end()?;
                let target = resolve_table_mut(&mut root, &current_path)
                    .map_err(|m| err_at(line, col, m))?;
                insert_dotted_key(target, &key_path, value, line, col)?;
            }
        }
        Ok(root.into_json())
    }

    fn parse_table_header(&mut self, root: &mut TomlNode) -> Result<Vec<TableStep>, ParseError> {
        let (line, col) = (self.line, self.col);
        self.advance();
        let is_array = self.peek() == Some('[');
        if is_array {
            self.advance();
        }
        self.skip_hws();
        let path = self.parse_dotted_key()?;
        self.skip_hws();
        let closing = if is_array { "]]" } else { "]" };
        if !self.starts_with(closing) {
            let what = if is_array { "array-of-tables" } else { "table" };
            return Err(self.err(format!("expected '{closing}' to close {what} header")));
        }
        self.advance_n(closing.len());
        self.expect_line_end()?;
        open_header(root, &path, is_array, line, col)
    }

    fn parse_dotted_key(&mut self) -> Result<Vec<String>, ParseError> {
        let mut segments = Vec::new();
        loop {
            if self.depth + segments.len() >= MAX_DEPTH {
                return Err(self.err(format!("maximum nesting depth ({MAX_DEPTH}) exceeded")));
            }
            self.skip_hws();
            segments.push(self.parse_simple_key()?);
            self.skip_hws();
            if self.peek() == Some('.') {
                self.advance();
            } else {
                return Ok(segments);
            }
        }
    }

    fn parse_simple_key(&mut self) -> Result<String, ParseError> {
        match self.peek() {
            Some('"') if self.starts_with("\"\"\"") => {
                Err(self.err("multiline string cannot be used as a key"))
            }
            Some('"') => self.parse_single_line_string('"', true),
            Some('\'') if self.starts_with("'''") => {
                Err(self.err("multiline literal string cannot be used as a key"))
            }
            Some('\'') => self.parse_single_line_string('\'', false),
            Some(ch) if is_bare_key_char(ch) => {
                let mut key = String::new();
                while let Some(c) = self.peek().filter(|&c| is_bare_key_char(c)) {
                    key.push(c);
                    self.advance();
                }
                Ok(key)
            }
            Some(other) => Err(self.err(format!("expected key, found '{other}'"))),
            None => Err(self.err("expected key, found end of input")),
        }
    }

    fn parse_nested<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, ParseError>,
    ) -> Result<T, ParseError> {
        if self.depth >= MAX_DEPTH {
            return Err(self.err(format!("maximum nesting depth ({MAX_DEPTH}) exceeded")));
        }
        self.depth += 1;
        let res = f(self);
        self.depth -= 1;
        res
    }

    fn parse_value(&mut self) -> Result<TomlNode, ParseError> {
        match self.peek() {
            Some('"') => {
                let s = if self.starts_with("\"\"\"") {
                    self.parse_multiline_string('"', true)?
                } else {
                    self.parse_single_line_string('"', true)?
                };
                Ok(TomlNode::Value(Value::String(s)))
            }
            Some('\'') => {
                let s = if self.starts_with("'''") {
                    self.parse_multiline_string('\'', false)?
                } else {
                    self.parse_single_line_string('\'', false)?
                };
                Ok(TomlNode::Value(Value::String(s)))
            }
            Some('[') => self.parse_nested(Self::parse_array).map(TomlNode::Value),
            Some('{') => self.parse_nested(Self::parse_inline_table),
            Some('t' | 'f') => self.parse_boolean().map(TomlNode::Value),
            Some('+' | '-' | '0'..='9') => self.parse_number().map(TomlNode::Value),
            Some(other) => Err(self.err(format!("unexpected token '{other}' while parsing value"))),
            None => Err(self.err("expected value, found end of input")),
        }
    }

    fn parse_single_line_string(
        &mut self,
        quote: char,
        escapes: bool,
    ) -> Result<String, ParseError> {
        let (line, col) = (self.line, self.col);
        let kind = if escapes { "basic" } else { "literal" };
        self.advance();
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(err_at(line, col, format!("unterminated {kind} string"))),
                Some(ch) if ch == quote => {
                    self.advance();
                    return Ok(out);
                }
                Some('\n' | '\r') => {
                    return Err(self.err(format!(
                        "newline is not allowed in single-line {kind} string"
                    )));
                }
                Some('\\') if escapes => out.push(self.parse_escape()?),
                Some(ch) if is_disallowed_control(ch) => {
                    return Err(self.err(if escapes {
                        "control character is not allowed in string"
                    } else {
                        "control character is not allowed in literal string"
                    }));
                }
                Some(ch) => {
                    self.advance();
                    out.push(ch);
                }
            }
        }
    }

    fn parse_multiline_string(&mut self, quote: char, escapes: bool) -> Result<String, ParseError> {
        let (line, col) = (self.line, self.col);
        let delim = if escapes { "\"\"\"" } else { "'''" };
        let kind = if escapes { "basic" } else { "literal" };
        self.advance_n(3);
        let _ = self.consume_newline()?;
        let mut out = String::new();
        loop {
            if self.starts_with(delim) {
                self.advance_n(3);
                for _ in 0..2 {
                    if self.peek() == Some(quote) {
                        self.advance();
                        out.push(quote);
                    } else {
                        break;
                    }
                }
                if self.peek() == Some(quote) {
                    return Err(self.err(format!(
                        "too many consecutive quotes in multiline {kind} string"
                    )));
                }
                return Ok(out);
            }
            match self.peek() {
                None => {
                    return Err(err_at(
                        line,
                        col,
                        format!("unterminated multiline {kind} string"),
                    ));
                }
                Some('\r') => {
                    self.consume_newline()?;
                    out.push('\n');
                }
                Some('\\') if escapes => {
                    if self.is_line_ending_backslash() {
                        self.advance();
                        self.skip_hws();
                        self.consume_newline()?;
                        loop {
                            self.skip_hws();
                            if !self.consume_newline()? {
                                break;
                            }
                        }
                    } else {
                        out.push(self.parse_escape()?);
                    }
                }
                Some(ch) if ch != '\n' && is_disallowed_control(ch) => {
                    return Err(self.err(if escapes {
                        "control character is not allowed in multiline string"
                    } else {
                        "control character is not allowed in multiline literal string"
                    }));
                }
                Some(ch) => {
                    self.advance();
                    out.push(ch);
                }
            }
        }
    }

    fn is_line_ending_backslash(&self) -> bool {
        for ch in self.remaining()[1..].chars() {
            match ch {
                ' ' | '\t' => {}
                '\n' | '\r' => return true,
                _ => return false,
            }
        }
        false
    }

    fn parse_escape(&mut self) -> Result<char, ParseError> {
        let (line, col) = (self.line, self.col);
        self.advance();
        let Some(code) = self.advance() else {
            return Err(err_at(line, col, "unterminated escape sequence"));
        };
        match code {
            'b' => Ok('\u{0008}'),
            't' => Ok('\t'),
            'n' => Ok('\n'),
            'f' => Ok('\u{000C}'),
            'r' => Ok('\r'),
            '"' => Ok('"'),
            '\\' => Ok('\\'),
            'u' => self.parse_unicode_escape(4, line, col),
            'U' => self.parse_unicode_escape(8, line, col),
            other => Err(err_at(
                line,
                col,
                format!("invalid escape sequence '\\{other}'"),
            )),
        }
    }

    fn parse_unicode_escape(
        &mut self,
        digits: usize,
        line: usize,
        col: usize,
    ) -> Result<char, ParseError> {
        let mut hex = String::with_capacity(digits);
        for _ in 0..digits {
            let Some(ch) = self.peek() else {
                return Err(err_at(line, col, "incomplete unicode escape"));
            };
            if !ch.is_ascii_hexdigit() {
                return Err(err_at(
                    line,
                    col,
                    format!("invalid hex digit '{ch}' in unicode escape"),
                ));
            }
            hex.push(ch);
            self.advance();
        }
        let value = u32::from_str_radix(&hex, 16)
            .map_err(|_| err_at(line, col, "invalid unicode scalar"))?;
        char::from_u32(value).ok_or_else(|| {
            err_at(
                line,
                col,
                format!("unicode codepoint U+{hex} is not a valid scalar value"),
            )
        })
    }

    fn parse_array(&mut self) -> Result<Value, ParseError> {
        let (line, col) = (self.line, self.col);
        self.advance();
        let mut items = Vec::new();
        loop {
            self.skip_ws_newlines_and_comments()?;
            if self.peek() == Some(']') {
                self.advance();
                return Ok(Value::Array(items));
            }
            if self.peek().is_none() {
                return Err(err_at(line, col, "unterminated array"));
            }
            items.push(self.parse_value()?.into_json());
            self.skip_ws_newlines_and_comments()?;
            match self.peek() {
                Some(',') => {
                    self.advance();
                }
                Some(']') => {
                    self.advance();
                    return Ok(Value::Array(items));
                }
                Some(other) => {
                    return Err(self.err(format!("expected ',' or ']' in array, found '{other}'")));
                }
                None => return Err(err_at(line, col, "unterminated array")),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<TomlNode, ParseError> {
        let (line, col) = (self.line, self.col);
        self.advance();
        let mut table = TomlNode::new_table(TableOrigin::Inline);
        self.skip_hws();
        if self.peek() == Some('}') {
            self.advance();
            return Ok(table);
        }
        loop {
            self.skip_hws();
            if matches!(self.peek(), Some('\n' | '\r')) {
                return Err(self.err("newline is not allowed inside inline table in TOML 1.0"));
            }
            let (kl, kc) = (self.line, self.col);
            let key_path = self.parse_dotted_key()?;
            self.skip_hws();
            if self.peek() != Some('=') {
                return Err(self.err("expected '=' after key in inline table"));
            }
            self.advance();
            self.skip_hws();
            let value = self.parse_value()?;
            insert_dotted_key(&mut table, &key_path, value, kl, kc)?;
            self.skip_hws();
            match self.peek() {
                Some(',') => {
                    self.advance();
                    self.skip_hws();
                    if self.peek() == Some('}') {
                        return Err(
                            self.err("trailing comma is not allowed in inline table in TOML 1.0")
                        );
                    }
                }
                Some('}') => {
                    self.advance();
                    return Ok(table);
                }
                Some('\n' | '\r') => {
                    return Err(self.err("newline is not allowed inside inline table in TOML 1.0"));
                }
                Some(other) => {
                    return Err(self.err(format!(
                        "expected ',' or '}}' in inline table, found '{other}'"
                    )));
                }
                None => return Err(err_at(line, col, "unterminated inline table")),
            }
        }
    }

    fn parse_boolean(&mut self) -> Result<Value, ParseError> {
        for (word, val) in [("true", true), ("false", false)] {
            if self.starts_with(word)
                && self
                    .remaining()
                    .chars()
                    .nth(word.len())
                    .is_none_or(is_value_delimiter)
            {
                self.advance_n(word.len());
                return Ok(Value::Bool(val));
            }
        }
        Err(self.err("invalid boolean or bare value"))
    }

    fn parse_number(&mut self) -> Result<Value, ParseError> {
        let (line, col) = (self.line, self.col);
        let mut raw = String::new();
        while let Some(ch) = self.peek().filter(|&c| !is_value_delimiter(c)) {
            raw.push(ch);
            self.advance();
        }
        parse_number_token(&raw).map_err(|msg| err_at(line, col, msg))
    }
}

fn err_at(line: usize, col: usize, message: impl Into<String>) -> ParseError {
    ParseError {
        line,
        col,
        message: message.into(),
    }
}

fn is_bare_key_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

fn is_disallowed_control(ch: char) -> bool {
    let code = ch as u32;
    (code < 0x20 && ch != '\t') || code == 0x7F
}

fn is_value_delimiter(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '#' | ',' | ']' | '}')
}

fn split_sign(s: &str) -> (&'static str, &str) {
    if let Some(r) = s.strip_prefix('+') {
        ("+", r)
    } else if let Some(r) = s.strip_prefix('-') {
        ("-", r)
    } else {
        ("", s)
    }
}

fn parse_number_token(raw: &str) -> Result<Value, String> {
    if raw.is_empty() {
        return Err("empty number".to_string());
    }
    for (prefix, radix, kind) in [
        ("0x", 16, "hexadecimal"),
        ("0o", 8, "octal"),
        ("0b", 2, "binary"),
    ] {
        if let Some(digits) = raw.strip_prefix(prefix) {
            let clean = strip_and_validate_underscores(digits, |ch| ch.is_digit(radix))
                .ok_or_else(|| format!("invalid {kind} integer literal '{digits}'"))?;
            let val = i64::from_str_radix(&clean, radix)
                .map_err(|_| format!("{kind} integer out of i64 range: '{digits}'"))?;
            return Ok(Value::Number(Number::from(val)));
        }
    }
    let (_, unsigned) = split_sign(raw);
    if unsigned.starts_with("0x") || unsigned.starts_with("0o") || unsigned.starts_with("0b") {
        return Err(format!("prefixed integers cannot have a sign: {raw}"));
    }
    if raw.contains(['.', 'e', 'E']) {
        parse_float_token(raw)
    } else {
        parse_decimal_int_token(raw)
    }
}

fn parse_decimal_int_token(raw: &str) -> Result<Value, String> {
    let (sign, unsigned) = split_sign(raw);
    if unsigned.starts_with('0') && unsigned.len() > 1 {
        return Err(format!("leading zeros are not allowed in integer '{raw}'"));
    }
    let clean = strip_and_validate_underscores(unsigned, |c| c.is_ascii_digit())
        .ok_or_else(|| format!("invalid integer literal '{raw}'"))?;
    let val: i64 = format!("{}{clean}", if sign == "-" { "-" } else { "" })
        .parse()
        .map_err(|_| format!("integer out of i64 range: '{raw}'"))?;
    Ok(Value::Number(Number::from(val)))
}

fn parse_float_token(raw: &str) -> Result<Value, String> {
    let (sign, unsigned) = split_sign(raw);
    let (mantissa, exp_part) = unsigned.find(['e', 'E']).map_or((unsigned, None), |i| {
        (&unsigned[..i], Some(&unsigned[i + 1..]))
    });
    let (int_part, frac_part) = mantissa
        .split_once('.')
        .map_or((mantissa, None), |(a, b)| (a, Some(b)));
    if int_part.starts_with('0') && int_part.len() > 1 {
        return Err(format!("leading zeros are not allowed in float '{raw}'"));
    }
    let clean_int = strip_and_validate_underscores(int_part, |c| c.is_ascii_digit())
        .ok_or_else(|| format!("invalid float integer part in '{raw}'"))?;
    let mut clean = format!("{}{clean_int}", if sign == "-" { "-" } else { "" });
    if let Some(frac) = frac_part {
        let clean_frac = strip_and_validate_underscores(frac, |c| c.is_ascii_digit())
            .ok_or_else(|| format!("invalid float fractional part in '{raw}'"))?;
        clean.push('.');
        clean.push_str(&clean_frac);
    }
    if let Some(exp) = exp_part {
        let (exp_sign, exp_digits) = split_sign(exp);
        let clean_exp = strip_and_validate_underscores(exp_digits, |c| c.is_ascii_digit())
            .ok_or_else(|| format!("invalid float exponent in '{raw}'"))?;
        clean.push('e');
        clean.push_str(exp_sign);
        clean.push_str(&clean_exp);
    }
    let val: f64 = clean
        .parse()
        .map_err(|_| format!("invalid float literal '{raw}'"))?;
    if !val.is_finite() {
        return Err(format!("non-finite float '{raw}' is not supported"));
    }
    Number::from_f64(val)
        .map(Value::Number)
        .ok_or_else(|| format!("float '{raw}' cannot be represented in JSON"))
}

fn strip_and_validate_underscores(s: &str, is_digit: impl Fn(char) -> bool) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let (mut out, mut prev_digit, mut prev_us) = (String::with_capacity(s.len()), false, false);
    for ch in s.chars() {
        if ch == '_' {
            if !prev_digit || prev_us {
                return None;
            }
            (prev_us, prev_digit) = (true, false);
        } else if is_digit(ch) {
            out.push(ch);
            (prev_digit, prev_us) = (true, false);
        } else {
            return None;
        }
    }
    (!prev_us && !out.is_empty()).then_some(out)
}

fn resolve_table_mut<'a>(
    mut node: &'a mut TomlNode,
    steps: &[TableStep],
) -> Result<&'a mut TomlNode, String> {
    for step in steps {
        match step {
            TableStep::Key(key) => {
                let TomlNode::Table { entries, .. } = node else {
                    return Err(format!("'{key}' parent is not a table"));
                };
                node = entries
                    .get_mut(key)
                    .ok_or_else(|| format!("missing table '{key}'"))?;
            }
            TableStep::LastElement(key) => {
                let TomlNode::Table { entries, .. } = node else {
                    return Err(format!("'{key}' parent is not a table"));
                };
                let arr = entries
                    .get_mut(key)
                    .ok_or_else(|| format!("missing array of tables '{key}'"))?;
                let TomlNode::ArrayOfTables(items) = arr else {
                    return Err(format!("'{key}' is not an array of tables"));
                };
                node = items
                    .last_mut()
                    .ok_or_else(|| format!("array of tables '{key}' is empty"))?;
            }
        }
    }
    Ok(node)
}

fn descend_header_parent<'a>(
    mut current: &'a mut TomlNode,
    parents: &[String],
    full_path: &str,
    bracketed: &str,
    line: usize,
    col: usize,
) -> Result<(&'a mut TomlNode, Vec<TableStep>), ParseError> {
    let mut steps = Vec::with_capacity(parents.len() + 1);
    for seg in parents {
        let TomlNode::Table { entries, .. } = current else {
            return Err(err_at(
                line,
                col,
                format!("cannot open {bracketed} inside non-table at '{seg}'"),
            ));
        };
        entries
            .entry(seg.clone())
            .or_insert_with(|| TomlNode::new_table(TableOrigin::Implicit));
        match entries.get_mut(seg) {
            Some(next @ TomlNode::Table { .. }) => {
                if let TomlNode::Table {
                    origin: TableOrigin::Inline | TableOrigin::Dotted,
                    ..
                } = next
                {
                    return Err(err_at(
                        line,
                        col,
                        format!(
                            "cannot define '{bracketed}' ({full_path}) inside inline or dotted-key table '{seg}'"
                        ),
                    ));
                }
                steps.push(TableStep::Key(seg.clone()));
                current = next;
            }
            Some(TomlNode::ArrayOfTables(items)) => {
                let last = items.last_mut().ok_or_else(|| {
                    err_at(line, col, format!("array of tables '{seg}' is empty"))
                })?;
                steps.push(TableStep::LastElement(seg.clone()));
                current = last;
            }
            Some(TomlNode::Value(_)) => {
                return Err(err_at(
                    line,
                    col,
                    format!("'{seg}' is already defined as a value, not a table"),
                ));
            }
            None => unreachable!(),
        }
    }
    Ok((current, steps))
}

fn open_header(
    root: &mut TomlNode,
    path: &[String],
    is_array: bool,
    line: usize,
    col: usize,
) -> Result<Vec<TableStep>, ParseError> {
    if path.len() > MAX_DEPTH {
        return Err(err_at(
            line,
            col,
            format!("maximum nesting depth ({MAX_DEPTH}) exceeded"),
        ));
    }
    let (seg, parents) = path.split_last().expect("non-empty path");
    let full = path.join(".");
    let bracketed = if is_array {
        format!("[[{full}]]")
    } else {
        format!("[{full}]")
    };
    let (parent, mut steps) = descend_header_parent(root, parents, &full, &bracketed, line, col)?;
    let TomlNode::Table { entries, .. } = parent else {
        let what = if is_array { "array of tables" } else { "table" };
        return Err(err_at(
            line,
            col,
            format!("cannot open {what} inside non-table at '{seg}'"),
        ));
    };
    if is_array {
        match entries.get_mut(seg) {
            None => {
                entries.insert(
                    seg.clone(),
                    TomlNode::ArrayOfTables(vec![TomlNode::new_table(TableOrigin::ArrayElement)]),
                );
            }
            Some(TomlNode::ArrayOfTables(items)) => {
                items.push(TomlNode::new_table(TableOrigin::ArrayElement));
            }
            Some(_) => {
                return Err(err_at(
                    line,
                    col,
                    format!(
                        "cannot define '[[{full}]]': '{seg}' is already defined as a table or value"
                    ),
                ));
            }
        }
        steps.push(TableStep::LastElement(seg.clone()));
        return Ok(steps);
    }
    let conflict = match entries.get_mut(seg) {
        None => {
            entries.insert(seg.clone(), TomlNode::new_table(TableOrigin::Header));
            None
        }
        Some(TomlNode::Table {
            origin: origin @ TableOrigin::Implicit,
            touched_by_dotted,
            ..
        }) if !*touched_by_dotted => {
            *origin = TableOrigin::Header;
            None
        }
        Some(TomlNode::Table {
            origin: TableOrigin::Implicit,
            ..
        }) => Some(format!(
            "table '[{full}]' was already extended with dotted keys"
        )),
        Some(TomlNode::Table {
            origin: TableOrigin::Header,
            ..
        }) => Some(format!("duplicate table '[{full}]'")),
        Some(TomlNode::Table {
            origin: TableOrigin::Dotted,
            ..
        }) => Some(format!(
            "table '[{full}]' was already defined by dotted keys"
        )),
        Some(TomlNode::Table {
            origin: TableOrigin::Inline,
            ..
        }) => Some(format!("cannot reopen inline table '[{full}]'")),
        Some(
            TomlNode::Table {
                origin: TableOrigin::Root | TableOrigin::ArrayElement,
                ..
            }
            | TomlNode::ArrayOfTables(_),
        ) => Some(format!(
            "'[{full}]' conflicts with an array of tables of the same name"
        )),
        Some(TomlNode::Value(_)) => Some(format!(
            "duplicate key '{seg}': already defined as a value, cannot define table '[{full}]'"
        )),
    };
    if let Some(msg) = conflict {
        return Err(err_at(line, col, msg));
    }
    steps.push(TableStep::Key(seg.clone()));
    Ok(steps)
}

fn insert_dotted_key(
    mut table: &mut TomlNode,
    path: &[String],
    value: TomlNode,
    line: usize,
    col: usize,
) -> Result<(), ParseError> {
    let last_idx = path.len().saturating_sub(1);
    for (idx, seg) in path.iter().enumerate() {
        let TomlNode::Table { entries, .. } = table else {
            return Err(err_at(line, col, format!("'{seg}' parent is not a table")));
        };
        if idx == last_idx {
            if entries.contains_key(seg) {
                return Err(err_at(
                    line,
                    col,
                    format!("duplicate key '{}'", path.join(".")),
                ));
            }
            entries.insert(seg.clone(), value);
            return Ok(());
        }
        entries
            .entry(seg.clone())
            .or_insert_with(|| TomlNode::new_table(TableOrigin::Dotted));
        match entries.get_mut(seg) {
            Some(next @ TomlNode::Table { .. }) => {
                if let TomlNode::Table {
                    origin,
                    touched_by_dotted,
                    ..
                } = next
                {
                    match origin {
                        TableOrigin::Header | TableOrigin::Inline | TableOrigin::ArrayElement => {
                            return Err(err_at(
                                line,
                                col,
                                format!(
                                    "cannot add dotted key '{}' to already defined table '{seg}'",
                                    path.join(".")
                                ),
                            ));
                        }
                        TableOrigin::Implicit => *touched_by_dotted = true,
                        TableOrigin::Dotted | TableOrigin::Root => {}
                    }
                }
                table = next;
            }
            Some(_) => return Err(err_at(line, col, format!("'{seg}' is not a table"))),
            None => unreachable!(),
        }
    }
    Ok(())
}
