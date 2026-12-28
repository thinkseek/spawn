//! Zero-dependency readers for `Cargo.toml`, `pyproject.toml`, `package.json`,
//! `tsconfig*.json` / `jsconfig*.json`, and `go.mod`.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::scaffold::{ByteCursor, CharCursor, decode_escape, push_unique, push_utf8, strip_bom};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Value {
    Str(String),
    Bool(bool),
    Raw,
    Array(Vec<Value>),
    Table(Table),
}

impl Value {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    fn as_table(&self) -> Option<&Table> {
        match self {
            Self::Table(t) => Some(t),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }
}

pub(crate) type Table = BTreeMap<String, Value>;

fn table_path<'a>(mut table: &'a Table, keys: &[&str]) -> Option<&'a Value> {
    let (last, parents) = keys.split_last()?;
    for key in parents {
        table = table.get(*key)?.as_table()?;
    }
    table.get(*last)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TomlError {
    pub line: u32,
    pub message: String,
}

fn toml_err<T>(line: u32, message: impl Into<String>) -> Result<T, TomlError> {
    Err(TomlError {
        line,
        message: message.into(),
    })
}

const MAX_TOML_DEPTH: usize = 128;

fn parse_toml(text: &str) -> Result<Table, TomlError> {
    TomlParser(CharCursor::new(text)).document()
}

struct TomlParser(CharCursor);

impl TomlParser {
    fn err<T>(&self, message: impl Into<String>) -> Result<T, TomlError> {
        toml_err(self.0.line, message)
    }

    fn skip_blank(&mut self) {
        while matches!(self.0.peek(), Some(' ' | '\t')) {
            self.0.bump();
        }
    }

    fn skip_space(&mut self) {
        loop {
            self.skip_blank();
            if self.0.peek() == Some('#') {
                self.0.skip_until_newline();
            }
            if !self.0.eat_newline() {
                return;
            }
        }
    }

    fn end_of_line(&mut self) -> Result<(), TomlError> {
        self.skip_blank();
        if self.0.peek() == Some('#') {
            self.0.skip_until_newline();
        }
        if self.0.peek().is_none() || self.0.eat_newline() {
            Ok(())
        } else {
            self.err(format!(
                "unexpected {:?} after a value",
                self.0.peek().unwrap_or('\0')
            ))
        }
    }

    fn document(&mut self) -> Result<Table, TomlError> {
        let (mut root, mut current) = (Table::new(), Vec::new());
        loop {
            self.skip_space();
            let Some(c) = self.0.peek() else {
                return Ok(root);
            };
            let line = self.0.line;
            let at_line = |mut e: TomlError| {
                e.line = line;
                e
            };
            if c == '[' {
                self.0.bump();
                let array = self.0.peek() == Some('[');
                if array {
                    self.0.bump();
                }
                self.skip_blank();
                let keys = self.key_path()?;
                self.skip_blank();
                let close = if array { "]]" } else { "]" };
                if !self.0.starts_with(close) {
                    return self.err(format!("expected {close} to close a table header"));
                }
                self.0.bump_n(close.len());
                self.end_of_line()?;
                if array {
                    self.push_array_table(&mut root, &keys).map_err(at_line)?;
                } else {
                    self.table_at(&mut root, &keys).map_err(at_line)?;
                }
                current = keys;
            } else {
                let keys = self.key_path()?;
                if current.len() + keys.len() > MAX_TOML_DEPTH {
                    return self.err(format!("keys nest past {MAX_TOML_DEPTH} levels"));
                }
                self.skip_blank();
                if self.0.bump() != Some('=') {
                    return self.err("expected = after a key");
                }
                self.skip_blank();
                let value = self.value(0)?;
                self.end_of_line()?;
                let table = self.table_at(&mut root, &current).map_err(at_line)?;
                self.insert(table, &keys, value).map_err(at_line)?;
            }
        }
    }

    fn key_path(&mut self) -> Result<Vec<String>, TomlError> {
        let mut keys = vec![self.key()?];
        loop {
            self.skip_blank();
            if self.0.peek() != Some('.') {
                return Ok(keys);
            }
            if keys.len() >= MAX_TOML_DEPTH {
                return self.err(format!("keys nest past {MAX_TOML_DEPTH} levels"));
            }
            self.0.bump();
            self.skip_blank();
            keys.push(self.key()?);
        }
    }

    fn key(&mut self) -> Result<String, TomlError> {
        match self.0.peek() {
            Some('"') if !self.0.starts_with("\"\"\"") => self.read_string('"', false, true),
            Some('\'') if !self.0.starts_with("'''") => self.read_string('\'', false, false),
            _ => {
                let key = self
                    .0
                    .eat_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
                if key.is_empty() {
                    self.err("expected a key")
                } else {
                    Ok(key)
                }
            }
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, TomlError> {
        if depth > MAX_TOML_DEPTH {
            return self.err(format!("values nest past {MAX_TOML_DEPTH} levels"));
        }
        match self.0.peek() {
            Some('"') => self
                .read_string('"', self.0.starts_with("\"\"\""), true)
                .map(Value::Str),
            Some('\'') => self
                .read_string('\'', self.0.starts_with("'''"), false)
                .map(Value::Str),
            Some('[') => self
                .delimited(']', |this, items: &mut Vec<Value>| {
                    items.push(this.value(depth + 1)?);
                    Ok(())
                })
                .map(Value::Array),
            Some('{') => self
                .delimited('}', |this, table: &mut Table| {
                    let keys = this.key_path()?;
                    if depth + keys.len() > MAX_TOML_DEPTH {
                        return this
                            .err(format!("inline tables nest past {MAX_TOML_DEPTH} levels"));
                    }
                    this.skip_blank();
                    if this.0.bump() != Some('=') {
                        return this.err("expected = in an inline table");
                    }
                    this.skip_blank();
                    let val = this.value(depth + keys.len())?;
                    this.insert(table, &keys, val)
                })
                .map(Value::Table),
            Some(_) => match self
                .0
                .eat_while(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '.' | ':')
                })
                .as_str()
            {
                "" => self.err("expected a value"),
                "true" => Ok(Value::Bool(true)),
                "false" => Ok(Value::Bool(false)),
                _ => Ok(Value::Raw),
            },
            None => self.err("expected a value, found the end of the file"),
        }
    }

    fn delimited<T: Default>(
        &mut self,
        close: char,
        mut item: impl FnMut(&mut Self, &mut T) -> Result<(), TomlError>,
    ) -> Result<T, TomlError> {
        self.0.bump();
        let mut out = T::default();
        loop {
            self.skip_space();
            if self.0.peek() == Some(close) {
                self.0.bump();
                return Ok(out);
            }
            item(self, &mut out)?;
            self.skip_space();
            match self.0.peek() {
                Some(',') => {
                    self.0.bump();
                }
                Some(c) if c == close => {
                    self.0.bump();
                    return Ok(out);
                }
                _ => return self.err(format!("expected , or {close}")),
            }
        }
    }

    fn escape(&mut self, out: &mut String) -> Result<(), TomlError> {
        let Some(c) = self.0.bump() else {
            return self.err("unterminated escape");
        };
        if let Ok(b) = u8::try_from(c)
            && let Some(dec) = decode_escape(b, false, false)
        {
            out.push(char::from(dec));
            return Ok(());
        }
        match c {
            'u' | 'U' => {
                let decoded = self
                    .0
                    .read_radix(16, if c == 'u' { 4 } else { 8 }, 0)
                    .ok()
                    .and_then(char::from_u32);
                let Some(ch) = decoded else {
                    return self.err("bad unicode escape");
                };
                out.push(ch);
                Ok(())
            }
            other => self.err(format!("unsupported escape \\{other}")),
        }
    }

    fn read_string(
        &mut self,
        quote: char,
        multiline: bool,
        escaped: bool,
    ) -> Result<String, TomlError> {
        let delim = if quote == '"' { "\"\"\"" } else { "'''" };
        self.0.bump_n(if multiline { 3 } else { 1 });
        if multiline && self.0.peek() == Some('\n') {
            self.0.bump();
        }
        let mut out = String::new();
        loop {
            if multiline && self.0.starts_with(delim) {
                self.0.bump_n(3);
                return Ok(out);
            }
            if !multiline && matches!(self.0.peek(), None | Some('\n')) {
                return self.err("unterminated string");
            }
            match self.0.bump() {
                None => return self.err("unterminated multi-line string"),
                Some(c) if !multiline && c == quote => return Ok(out),
                Some('\\')
                    if escaped
                        && multiline
                        && matches!(self.0.peek(), Some('\n' | ' ' | '\t' | '\r')) =>
                {
                    while matches!(self.0.peek(), Some('\n' | ' ' | '\t' | '\r')) {
                        self.0.bump();
                    }
                }
                Some('\\') if escaped => self.escape(&mut out)?,
                Some(c) => out.push(c),
            }
        }
    }

    fn table_at<'t>(
        &self,
        root: &'t mut Table,
        keys: &[String],
    ) -> Result<&'t mut Table, TomlError> {
        let mut table = root;
        for key in keys {
            table = match table
                .entry(key.clone())
                .or_insert_with(|| Value::Table(Table::new()))
            {
                Value::Table(next) => next,
                Value::Array(items) => match items.last_mut() {
                    Some(Value::Table(next)) => next,
                    _ => return self.err(format!("{key} is not a table")),
                },
                _ => return self.err(format!("{key} is not a table")),
            };
        }
        Ok(table)
    }

    fn push_array_table(&self, root: &mut Table, keys: &[String]) -> Result<(), TomlError> {
        let Some((last, parents)) = keys.split_last() else {
            return self.err("empty table header");
        };
        match self
            .table_at(root, parents)?
            .entry(last.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
        {
            Value::Array(items) => {
                items.push(Value::Table(Table::new()));
                Ok(())
            }
            _ => self.err(format!("{last} is not an array of tables")),
        }
    }

    fn insert(&self, table: &mut Table, keys: &[String], value: Value) -> Result<(), TomlError> {
        let Some((last, parents)) = keys.split_last() else {
            return self.err("empty key");
        };
        let target = self.table_at(table, parents)?;
        if target.contains_key(last) {
            return self.err(format!("duplicate key {last}"));
        }
        target.insert(last.clone(), value);
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct TargetDecl {
    pub name: Option<String>,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DepKind {
    Normal,
    Dev,
    Build,
}

#[derive(Debug, Clone)]
pub(crate) struct DepDecl {
    pub alias: String,
    pub package: String,
    pub from_workspace: bool,
    pub kind: DepKind,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CargoManifest {
    pub package: Option<String>,
    pub lib: Option<TargetDecl>,
    pub bins: Vec<TargetDecl>,
    pub tests: Vec<TargetDecl>,
    pub examples: Vec<TargetDecl>,
    pub benches: Vec<TargetDecl>,
    #[allow(clippy::option_option)]
    pub build: Option<Option<String>>,
    pub dependencies: Vec<DepDecl>,
    pub workspace_dependencies: Vec<DepDecl>,
}

fn optional_string(table: &Table, key: &str, ctx: &str) -> Result<Option<String>, TomlError> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::Str(s)) => Ok(Some(s.clone())),
        Some(_) => toml_err(0, format!("{ctx}.{key} is not a string")),
    }
}

fn target(value: &Value, ctx: &str) -> Result<TargetDecl, TomlError> {
    let Some(t) = value.as_table() else {
        return toml_err(0, format!("{ctx} is not a table"));
    };
    Ok(TargetDecl {
        name: optional_string(t, "name", ctx)?,
        path: optional_string(t, "path", ctx)?,
    })
}

fn targets(root: &Table, key: &str) -> Result<Vec<TargetDecl>, TomlError> {
    match root.get(key) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items.iter().map(|i| target(i, key)).collect(),
        Some(_) => toml_err(0, format!("{key} is not an array of tables")),
    }
}

fn dependencies(table: &Table, kind: DepKind, out: &mut Vec<DepDecl>) -> Result<(), TomlError> {
    for (alias, spec) in table {
        let (package, from_workspace) = match spec {
            Value::Str(_) => (alias.clone(), false),
            Value::Table(fields) => (
                optional_string(fields, "package", alias)?.unwrap_or_else(|| alias.clone()),
                fields.get("workspace") == Some(&Value::Bool(true)),
            ),
            _ => return toml_err(0, format!("invalid dependency {alias}")),
        };
        out.push(DepDecl {
            alias: alias.clone(),
            package,
            from_workspace,
            kind,
        });
    }
    Ok(())
}

fn dependency_tables(table: &Table, out: &mut Vec<DepDecl>) -> Result<(), TomlError> {
    for (key, kind) in [
        ("dependencies", DepKind::Normal),
        ("dev-dependencies", DepKind::Dev),
        ("dev_dependencies", DepKind::Dev),
        ("build-dependencies", DepKind::Build),
        ("build_dependencies", DepKind::Build),
    ] {
        match table.get(key) {
            None => {}
            Some(Value::Table(deps)) => dependencies(deps, kind, out)?,
            Some(_) => return toml_err(0, format!("{key} is not a table")),
        }
    }
    Ok(())
}

pub(crate) fn read_cargo(text: &str) -> Result<CargoManifest, TomlError> {
    let root = parse_toml(text)?;
    let mut m = CargoManifest::default();
    if let Some(pkg_val) = root.get("package") {
        let Some(pkg) = pkg_val.as_table() else {
            return toml_err(0, "package is not a table");
        };
        let Some(name) = pkg
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return toml_err(0, "[package] has no name string");
        };
        m.package = Some(name.to_string());
        m.build = match pkg.get("build") {
            None => None,
            Some(Value::Str(p)) => Some(Some(p.clone())),
            Some(Value::Bool(false)) => Some(None),
            Some(Value::Bool(true)) => Some(Some("build.rs".to_string())),
            Some(_) => return toml_err(0, "package.build is neither a path nor a boolean"),
        };
    }
    m.lib = root.get("lib").map(|l| target(l, "lib")).transpose()?;
    m.bins = targets(&root, "bin")?;
    m.tests = targets(&root, "test")?;
    m.examples = targets(&root, "example")?;
    m.benches = targets(&root, "bench")?;
    dependency_tables(&root, &mut m.dependencies)?;
    if let Some(target_val) = root.get("target") {
        let Some(platforms) = target_val.as_table() else {
            return toml_err(0, "target is not a table");
        };
        for spec in platforms.values() {
            let Some(t) = spec.as_table() else {
                return toml_err(0, "a target.<cfg> entry is not a table");
            };
            dependency_tables(t, &mut m.dependencies)?;
        }
    }
    if let Some(deps) = table_path(&root, &["workspace", "dependencies"]).and_then(Value::as_table)
    {
        dependencies(deps, DepKind::Normal, &mut m.workspace_dependencies)?;
    }
    Ok(m)
}

const MAX_JSON_DEPTH: usize = 128;

#[derive(Debug, Clone)]
pub(crate) enum Json {
    Scalar,
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Obj(entries) => entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(v) => Some(v),
            _ => None,
        }
    }

    fn str_or_array(&self) -> Vec<String> {
        match self {
            Self::Str(s) => vec![s.clone()],
            Self::Arr(items) => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    }
}

struct JsonParser<'a>(ByteCursor<'a>);

impl JsonParser<'_> {
    fn error<T>(&self, message: &str) -> Result<T, String> {
        Err(format!("line {}: {message}", self.0.line))
    }

    fn skip_space(&mut self) {
        while self.0.peek().is_some_and(|b| b.is_ascii_whitespace()) {
            self.0.bump();
        }
    }

    fn delimited<T>(
        &mut self,
        close: u8,
        mut item: impl FnMut(&mut Self, &mut Vec<T>) -> Result<(), String>,
    ) -> Result<Vec<T>, String> {
        self.0.at += 1;
        let mut out = Vec::new();
        self.skip_space();
        if self.0.peek() == Some(close) {
            self.0.at += 1;
            return Ok(out);
        }
        loop {
            item(self, &mut out)?;
            self.skip_space();
            match self.0.peek() {
                Some(b',') => self.0.at += 1,
                Some(b) if b == close => {
                    self.0.at += 1;
                    return Ok(out);
                }
                _ => return self.error("expected `,` or closing delimiter"),
            }
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > MAX_JSON_DEPTH {
            return self.error(&format!("nested past {MAX_JSON_DEPTH} levels"));
        }
        self.skip_space();
        match self.0.peek() {
            Some(b'{') => self
                .delimited(b'}', |this, entries| {
                    this.skip_space();
                    if this.0.peek() != Some(b'"') {
                        return this.error("expected a string key");
                    }
                    let key = this.string()?;
                    this.skip_space();
                    if this.0.peek() != Some(b':') {
                        return this.error("expected `:`");
                    }
                    this.0.at += 1;
                    entries.push((key, this.value(depth + 1)?));
                    Ok(())
                })
                .map(Json::Obj),
            Some(b'[') => self
                .delimited(b']', |this, items| {
                    items.push(this.value(depth + 1)?);
                    Ok(())
                })
                .map(Json::Arr),
            Some(b'"') => self.string().map(Json::Str),
            Some(_) => {
                let start = self.0.at;
                let word =
                    std::str::from_utf8(self.0.eat_while(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.')
                    }))
                    .unwrap_or_default();
                match word {
                    "null" | "true" | "false" => Ok(Json::Scalar),
                    _ if is_json_number(word) => Ok(Json::Scalar),
                    _ => {
                        self.0.at = start;
                        self.error("unexpected value")
                    }
                }
            }
            None => self.error("unexpected end"),
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let slice = self
            .0
            .bytes
            .get(self.0.at..self.0.at + 4)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|s| u32::from_str_radix(s, 16).ok())
            .ok_or_else(|| format!("line {}: invalid \\u escape", self.0.line))?;
        self.0.at += 4;
        Ok(slice)
    }

    fn unicode_escape(&mut self) -> Result<char, String> {
        let high = self.hex4()?;
        if (0xD800..0xDC00).contains(&high) && self.0.starts_with(b"\\u") {
            let back = self.0.at;
            self.0.at += 2;
            let low = self.hex4()?;
            if (0xDC00..0xE000).contains(&low) {
                let code = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
                return Ok(char::from_u32(code).unwrap_or('\u{fffd}'));
            }
            self.0.at = back;
        }
        Ok(char::from_u32(high).unwrap_or('\u{fffd}'))
    }

    fn string(&mut self) -> Result<String, String> {
        self.0.at += 1;
        let mut out = Vec::new();
        while let Some(byte) = self.0.bump() {
            match byte {
                b'"' => return Ok(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
                    let Some(esc) = self.0.bump() else {
                        return self.error("unterminated string");
                    };
                    if let Some(dec) = decode_escape(esc, false, true) {
                        out.push(dec);
                    } else if esc == b'u' {
                        let ch = self.unicode_escape()?;
                        push_utf8(&mut out, ch);
                    } else {
                        return self.error("invalid escape in string");
                    }
                }
                b if b < 0x20 => return self.error("control character in string"),
                other => out.push(other),
            }
        }
        self.error("unterminated string")
    }
}

fn is_json_number(word: &str) -> bool {
    let bytes = word.strip_prefix('-').unwrap_or(word).as_bytes();
    let digits = |at: usize| {
        bytes[at..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let int = digits(0);
    if int == 0 || (int > 1 && bytes[0] == b'0') {
        return false;
    }
    let mut at = int;
    if bytes.get(at) == Some(&b'.') {
        let frac = digits(at + 1);
        if frac == 0 {
            return false;
        }
        at += 1 + frac;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        at += 1 + usize::from(matches!(bytes.get(at + 1), Some(b'+' | b'-')));
        let exp = digits(at);
        if exp == 0 {
            return false;
        }
        at += exp;
    }
    at == bytes.len()
}

fn parse_json(text: &str) -> Result<Json, String> {
    let mut parser = JsonParser(ByteCursor::new(strip_bom(text).as_bytes()));
    let value = parser.value(0)?;
    parser.skip_space();
    if parser.0.peek().is_some() {
        return parser.error("text after the value");
    }
    Ok(value)
}

fn strip_jsonc(text: &str) -> String {
    let mut cur = ByteCursor::new(text.as_bytes());
    let mut out = Vec::with_capacity(text.len());
    while let Some(byte) = cur.peek() {
        if byte == b'"' {
            out.push(byte);
            cur.at += 1;
            while let Some(inner) = cur.bump() {
                out.push(inner);
                if inner == b'\\' {
                    if let Some(next) = cur.bump() {
                        out.push(next);
                    }
                } else if inner == b'"' || inner == b'\n' {
                    break;
                }
            }
        } else if cur.starts_with(b"//") {
            while cur.peek().is_some_and(|b| b != b'\n') {
                out.push(b' ');
                cur.at += 1;
            }
        } else if cur.starts_with(b"/*") {
            out.extend_from_slice(b"  ");
            cur.at += 2;
            while cur.peek().is_some() && !cur.starts_with(b"*/") {
                out.push(if cur.bump() == Some(b'\n') {
                    b'\n'
                } else {
                    b' '
                });
            }
            if cur.starts_with(b"*/") {
                out.extend_from_slice(b"  ");
                cur.at += 2;
            }
        } else {
            if matches!(byte, b'}' | b']')
                && let Some(i) = out
                    .iter()
                    .rposition(|b| !b.is_ascii_whitespace())
                    .filter(|&i| out[i] == b',')
            {
                out[i] = b' ';
            }
            out.push(byte);
            cur.at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PackageJson {
    pub name: Option<String>,
    pub exports: Option<Json>,
    pub imports: Option<Json>,
    pub main: Option<String>,
    pub module: Option<String>,
    pub types: Option<String>,
    pub bin: Vec<String>,
    pub prod_dependencies: Vec<String>,
}

fn json_string(value: &Json, key: &str) -> Option<String> {
    value.get(key).and_then(Json::as_str).map(str::to_string)
}

pub(crate) fn read_package_json(text: &str) -> Result<PackageJson, String> {
    let value = parse_json(text)?;
    if !matches!(value, Json::Obj(_)) {
        return Err("not a JSON object".to_string());
    }
    let bin = match value.get("bin") {
        Some(Json::Str(p)) => vec![p.clone()],
        Some(Json::Obj(entries)) => entries
            .iter()
            .filter_map(|(_, p)| p.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    let mut prod_dependencies = Vec::new();
    for table in ["dependencies", "peerDependencies", "optionalDependencies"] {
        if let Some(Json::Obj(entries)) = value.get(table) {
            prod_dependencies.extend(entries.iter().map(|(name, _)| name.clone()));
        }
    }
    prod_dependencies.sort();
    prod_dependencies.dedup();
    Ok(PackageJson {
        name: json_string(&value, "name").filter(|n| !n.is_empty()),
        exports: value.get("exports").cloned(),
        imports: value.get("imports").cloned(),
        main: json_string(&value, "main"),
        module: json_string(&value, "module"),
        types: json_string(&value, "types").or_else(|| json_string(&value, "typings")),
        bin,
        prod_dependencies,
    })
}

pub(crate) fn pattern_match<'t>(pattern: &str, text: &'t str) -> Option<&'t str> {
    let (prefix, suffix) = pattern.split_once('*')?;
    if suffix.contains('*') || text.len() < prefix.len() + suffix.len() {
        return None;
    }
    text.strip_prefix(prefix)?.strip_suffix(suffix)
}

#[derive(Debug, Clone, Default)]
pub(crate) struct TsPathMap {
    entries: Vec<(String, Vec<String>)>,
    exact: BTreeMap<String, usize>,
    wildcards: Vec<(usize, usize)>,
}

impl TsPathMap {
    fn from_entries(entries: Vec<(String, Vec<String>)>) -> Self {
        let (mut exact, mut wildcards) = (BTreeMap::new(), Vec::new());
        for (idx, (pattern, _)) in entries.iter().enumerate() {
            exact.entry(pattern.clone()).or_insert(idx);
            if let Some((prefix, suffix)) = pattern.split_once('*')
                && !suffix.contains('*')
            {
                // `+ 1` keeps a catch-all `"*"` pattern distinguishable from no match.
                wildcards.push((prefix.len() + 1, idx));
            }
        }
        Self {
            entries,
            exact,
            wildcards,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn match_specifier<'a>(
        &'a self,
        spec: &'a str,
    ) -> Option<(usize, &'a [String], &'a str)> {
        if let Some(&idx) = self.exact.get(spec) {
            return Some((usize::MAX, &self.entries[idx].1, ""));
        }
        self.wildcards
            .iter()
            .filter_map(|&(rank, idx)| {
                let (pattern, targets) = &self.entries[idx];
                pattern_match(pattern, spec).map(|star| (rank, targets.as_slice(), star))
            })
            .max_by_key(|&(rank, _, _)| rank)
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct TsConfig {
    pub extends: Vec<String>,
    pub base_url: Option<String>,
    pub paths: Option<Arc<TsPathMap>>,
}

pub(crate) fn read_tsconfig(text: &str) -> Result<TsConfig, String> {
    let value = parse_json(&strip_jsonc(text))?;
    if !matches!(value, Json::Obj(_)) {
        return Err("not a JSON object".to_string());
    }
    let options = value.get("compilerOptions");
    let paths = match options.and_then(|o| o.get("paths")) {
        Some(Json::Obj(entries)) => Some(Arc::new(TsPathMap::from_entries(
            entries
                .iter()
                .map(|(p, t)| (p.clone(), t.str_or_array()))
                .collect(),
        ))),
        _ => None,
    };
    Ok(TsConfig {
        extends: value
            .get("extends")
            .map_or_else(Vec::new, Json::str_or_array),
        base_url: options.and_then(|o| json_string(o, "baseUrl")),
        paths,
    })
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PyProjectManifest {
    pub name: Option<String>,
    pub source_roots: Vec<String>,
    pub package_dirs: Vec<(String, String)>,
    pub script_modules: Vec<String>,
    pub prod_dependencies: Vec<String>,
}

fn normalize_py_name(raw: &str) -> String {
    let (mut out, mut prev_dash) = (String::with_capacity(raw.len()), false);
    for ch in raw.trim().chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        }
    }
    if out.ends_with('-') {
        out.pop();
    }
    out
}

fn clean_rel_dir(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('/');
    if trimmed == "." {
        String::new()
    } else {
        trimmed.to_string()
    }
}

fn push_clean_root(roots: &mut Vec<String>, raw: &str) {
    let cleaned = clean_rel_dir(raw);
    if !cleaned.is_empty() {
        push_unique(roots, cleaned);
    }
}

fn push_script_targets(table: &Table, out: &mut Vec<String>) {
    for val in table.values() {
        let target = val
            .as_str()
            .or_else(|| val.as_table()?.get("callable")?.as_str());
        if let Some(module) = target
            .map(|t| t.split(':').next().unwrap_or(t).trim())
            .filter(|m| !m.is_empty())
        {
            push_unique(out, module.to_string());
        }
    }
}

fn read_hatch_sources(table: &Table, m: &mut PyProjectManifest) {
    match table.get("sources") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .for_each(|s| push_clean_root(&mut m.source_roots, s)),
        Some(Value::Table(map)) => {
            for (src_dir, dst_pkg) in map {
                let src = clean_rel_dir(src_dir);
                if let Some(dst) = dst_pkg.as_str().map(clean_rel_dir)
                    && !src.is_empty()
                {
                    if dst.is_empty() {
                        push_unique(&mut m.source_roots, src);
                    } else {
                        m.package_dirs.push((dst.replace('/', "."), src));
                    }
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn read_pyproject(text: &str) -> Result<PyProjectManifest, TomlError> {
    let root = parse_toml(text)?;
    let mut m = PyProjectManifest::default();
    if let Some(project) = root.get("project").and_then(Value::as_table) {
        m.name = project
            .get("name")
            .and_then(Value::as_str)
            .map(normalize_py_name)
            .filter(|n| !n.is_empty());
        if let Some(deps) = project.get("dependencies").and_then(Value::as_array) {
            for spec in deps.iter().filter_map(Value::as_str) {
                let t = spec.trim();
                let end = t
                    .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
                    .unwrap_or(t.len());
                let name = normalize_py_name(&t[..end]);
                if !name.is_empty() {
                    push_unique(&mut m.prod_dependencies, name);
                }
            }
        }
        for key in ["scripts", "gui-scripts"] {
            if let Some(scripts) = project.get(key).and_then(Value::as_table) {
                push_script_targets(scripts, &mut m.script_modules);
            }
        }
    }
    if let Some(tool) = root.get("tool").and_then(Value::as_table) {
        read_pyproject_tool(tool, &mut m);
    }
    m.prod_dependencies.sort();
    m.prod_dependencies.dedup();
    Ok(m)
}

fn read_pyproject_tool(tool: &Table, m: &mut PyProjectManifest) {
    if let Some(pkg_dir) =
        table_path(tool, &["setuptools", "package-dir"]).and_then(Value::as_table)
    {
        for (pkg, val) in pkg_dir {
            if let Some(cleaned) = val.as_str().map(clean_rel_dir).filter(|s| !s.is_empty()) {
                if pkg.is_empty() || pkg == "." {
                    push_unique(&mut m.source_roots, cleaned);
                } else {
                    m.package_dirs.push((pkg.clone(), cleaned));
                }
            }
        }
    }
    match table_path(tool, &["setuptools", "packages", "find", "where"]) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .for_each(|s| push_clean_root(&mut m.source_roots, s)),
        Some(Value::Str(s)) => push_clean_root(&mut m.source_roots, s),
        _ => {}
    }
    if let Some(poetry) = tool.get("poetry").and_then(Value::as_table) {
        read_pyproject_poetry(poetry, m);
    }
    if let Some(build) = table_path(tool, &["hatch", "build"]).and_then(Value::as_table) {
        read_hatch_sources(build, m);
        if let Some(wheel) = table_path(build, &["targets", "wheel"]).and_then(Value::as_table) {
            read_hatch_sources(wheel, m);
            if let Some(pkgs) = wheel.get("packages").and_then(Value::as_array) {
                for cleaned in pkgs
                    .iter()
                    .filter_map(Value::as_str)
                    .map(clean_rel_dir)
                    .filter(|s| !s.is_empty())
                {
                    if let Some((parent, pkg)) = cleaned.rsplit_once('/') {
                        if !parent.is_empty() {
                            push_unique(&mut m.source_roots, parent.to_string());
                        }
                        m.package_dirs.push((pkg.to_string(), cleaned));
                    }
                }
            }
        }
    }
}

fn read_pyproject_poetry(poetry: &Table, m: &mut PyProjectManifest) {
    if m.name.is_none() {
        m.name = poetry
            .get("name")
            .and_then(Value::as_str)
            .map(normalize_py_name)
            .filter(|n| !n.is_empty());
    }
    if let Some(packages) = poetry.get("packages").and_then(Value::as_array) {
        for entry in packages.iter().filter_map(Value::as_table) {
            let from_dir = entry
                .get("from")
                .and_then(Value::as_str)
                .map(clean_rel_dir)
                .filter(|s| !s.is_empty());
            if let Some(ref f) = from_dir {
                push_unique(&mut m.source_roots, f.clone());
            }
            if let Some(cleaned) = entry
                .get("include")
                .and_then(Value::as_str)
                .filter(|s| !s.contains(['*', '?']))
                .map(clean_rel_dir)
                .filter(|s| !s.is_empty())
            {
                let rel = from_dir.map_or_else(|| cleaned.clone(), |f| format!("{f}/{cleaned}"));
                m.package_dirs.push((cleaned.replace('/', "."), rel));
            }
        }
    }
    if let Some(deps) = poetry.get("dependencies").and_then(Value::as_table) {
        for norm in deps
            .keys()
            .map(|k| normalize_py_name(k))
            .filter(|n| !n.is_empty() && n != "python")
        {
            push_unique(&mut m.prod_dependencies, norm);
        }
    }
    if let Some(scripts) = poetry.get("scripts").and_then(Value::as_table) {
        push_script_targets(scripts, &mut m.script_modules);
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct GoModManifest {
    pub module_path: Option<String>,
    pub requires: Vec<String>,
    pub local_replaces: Vec<(String, String)>,
}

enum GoModTok {
    Word(String, u32),
    LParen(u32),
    RParen(u32),
    Newline,
}

fn lex_go_mod(text: &str) -> Result<Vec<GoModTok>, TomlError> {
    let mut cur = CharCursor::new(text);
    let mut tokens = Vec::new();
    while let Some(ch) = cur.peek() {
        let line = cur.line;
        match ch {
            ' ' | '\t' | '\r' => {
                cur.bump();
            }
            '\n' => {
                tokens.push(GoModTok::Newline);
                cur.bump();
            }
            '/' if cur.peek_at(1) == Some('/') => cur.skip_until_newline(),
            '(' | ')' => {
                cur.bump();
                tokens.push(if ch == '(' {
                    GoModTok::LParen(line)
                } else {
                    GoModTok::RParen(line)
                });
            }
            '"' | '`' => {
                let raw = ch == '`';
                cur.bump();
                let mut out = String::new();
                loop {
                    match (raw, cur.bump()) {
                        (_, None) | (false, Some('\n')) => {
                            return toml_err(line, "unterminated string in go.mod");
                        }
                        (true, Some('`')) | (false, Some('"')) => break,
                        (true, Some('\r')) => {}
                        (false, Some('\\')) => {
                            let esc = cur.bump().ok_or_else(|| TomlError {
                                line,
                                message: "unterminated escape in go.mod".to_string(),
                            })?;
                            match esc {
                                '"' | '\\' => out.push(esc),
                                'n' => out.push('\n'),
                                'r' => out.push('\r'),
                                't' => out.push('\t'),
                                other => {
                                    out.push('\\');
                                    out.push(other);
                                }
                            }
                        }
                        (_, Some(other)) => out.push(other),
                    }
                }
                tokens.push(GoModTok::Word(out, line));
            }
            '=' if cur.peek_at(1) == Some('>') => {
                tokens.push(GoModTok::Word("=>".to_string(), line));
                cur.bump_n(2);
            }
            _ => {
                let mut word = String::new();
                while let Some(c) = cur.peek() {
                    if matches!(c, ' ' | '\t' | '\r' | '\n' | '(' | ')' | '"' | '`')
                        || (c == '/' && cur.peek_at(1) == Some('/'))
                        || (c == '=' && cur.peek_at(1) == Some('>'))
                    {
                        break;
                    }
                    word.push(c);
                    cur.bump();
                }
                tokens.push(GoModTok::Word(word, line));
            }
        }
    }
    Ok(tokens)
}

fn read_go_mod_entries(
    tokens: &[GoModTok],
    idx: &mut usize,
    start_line: u32,
) -> Result<Vec<(u32, Vec<String>)>, TomlError> {
    if let Some(&GoModTok::LParen(open_line)) = tokens.get(*idx) {
        *idx += 1;
        let (mut entries, mut cur, mut cur_line) = (Vec::new(), Vec::new(), open_line);
        while let Some(t) = tokens.get(*idx) {
            *idx += 1;
            match t {
                GoModTok::Word(w, ln) => {
                    if cur.is_empty() {
                        cur_line = *ln;
                    }
                    cur.push(w.clone());
                }
                GoModTok::Newline if !cur.is_empty() => {
                    entries.push((cur_line, std::mem::take(&mut cur)));
                }
                GoModTok::Newline => {}
                GoModTok::RParen(_) => {
                    if !cur.is_empty() {
                        entries.push((cur_line, cur));
                    }
                    return Ok(entries);
                }
                GoModTok::LParen(ln) => return toml_err(*ln, "unexpected '(' inside go.mod block"),
            }
        }
        return toml_err(open_line, "unterminated '(' block in go.mod");
    }
    let mut args = Vec::new();
    while let Some(t) = tokens.get(*idx) {
        *idx += 1;
        match t {
            GoModTok::Newline => break,
            GoModTok::Word(w, _) => args.push(w.clone()),
            GoModTok::LParen(ln) | GoModTok::RParen(ln) => {
                return toml_err(*ln, "unexpected parenthesis in go.mod directive");
            }
        }
    }
    Ok(if args.is_empty() {
        Vec::new()
    } else {
        vec![(start_line, args)]
    })
}

pub(crate) fn read_go_mod(text: &str) -> Result<GoModManifest, TomlError> {
    let tokens = lex_go_mod(text)?;
    let (mut manifest, mut replaces, mut idx) = (GoModManifest::default(), BTreeMap::new(), 0);
    while let Some(tok) = tokens.get(idx) {
        let (verb, start_line) = match tok {
            GoModTok::Newline => {
                idx += 1;
                continue;
            }
            GoModTok::Word(v, ln) => {
                idx += 1;
                (v.as_str(), *ln)
            }
            GoModTok::LParen(ln) | GoModTok::RParen(ln) => {
                return toml_err(*ln, "unexpected parenthesis in go.mod");
            }
        };
        let entries = read_go_mod_entries(&tokens, &mut idx, start_line)?;
        match verb {
            "module" => {
                if entries.is_empty() {
                    return toml_err(start_line, "go.mod module directive requires a module path");
                }
                for (line, args) in entries {
                    if args.len() != 1 || args[0].is_empty() {
                        return toml_err(line, "invalid go.mod module directive");
                    }
                    if manifest.module_path.replace(args[0].clone()).is_some() {
                        return toml_err(line, "duplicate module directive in go.mod");
                    }
                }
            }
            "require" => {
                for (line, args) in entries {
                    if !matches!(args.len(), 1 | 2) || args[0].is_empty() {
                        return toml_err(line, "invalid go.mod require entry");
                    }
                    manifest.requires.push(args[0].clone());
                }
            }
            "replace" => {
                for (line, args) in entries {
                    let Some(arrow) = args.iter().position(|t| t == "=>") else {
                        return toml_err(line, "go.mod replace directive missing '=>'");
                    };
                    let (lhs, rhs) = (&args[..arrow], &args[arrow + 1..]);
                    if !matches!(lhs.len(), 1 | 2)
                        || !matches!(rhs.len(), 1 | 2)
                        || lhs[0].is_empty()
                        || rhs[0].is_empty()
                    {
                        return toml_err(line, "invalid go.mod replace syntax");
                    }
                    if rhs.len() == 1 && !rhs[0].starts_with('/') && !rhs[0].contains(':') {
                        replaces.insert(lhs[0].clone(), rhs[0].clone());
                    }
                }
            }
            "go" | "toolchain" | "exclude" | "retract" | "tool" | "ignore" | "godebug" => {}
            _ => {
                return toml_err(
                    entries.first().map_or(0, |(ln, _)| *ln),
                    format!("unsupported go.mod directive {verb:?}"),
                );
            }
        }
    }
    if manifest.module_path.is_none() {
        return toml_err(0, "go.mod missing module directive");
    }
    manifest.requires.sort();
    manifest.requires.dedup();
    manifest.local_replaces = replaces.into_iter().collect();
    Ok(manifest)
}
