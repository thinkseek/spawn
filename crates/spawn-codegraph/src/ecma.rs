//! Hand-written iterative lexer and static import/export extractor for JS/TS files.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::{EdgeKind, Language, Scope};

use crate::scaffold::{
    ByteCursor, extension, file_name, has_test_dir, is_js_ident_byte as is_ident_byte,
    is_js_ident_start as is_ident_start, strip_bom,
};

const MAX_TEMPLATE_DEPTH: usize = 32;
const MAX_REGEX_RETRIES: usize = 16;
const CALL_LOOKAHEAD: usize = 64;

const REGEX_AFTER_KEYWORDS: [&str; 15] = [
    "return",
    "typeof",
    "instanceof",
    "in",
    "of",
    "new",
    "delete",
    "void",
    "throw",
    "case",
    "do",
    "else",
    "yield",
    "await",
    "extends",
];

pub(crate) fn is_ecma_source(path: &str) -> bool {
    matches!(
        extension(path),
        Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
    )
}

pub(crate) fn is_unsupported_component(path: &str) -> bool {
    matches!(extension(path), Some("vue" | "svelte"))
}

pub(crate) fn language_of(path: &str) -> Language {
    match extension(path) {
        Some("ts" | "tsx" | "mts" | "cts") => Language::Typescript,
        _ => Language::Javascript,
    }
}

pub(crate) fn is_test_path(path: &str) -> bool {
    let name = file_name(path);
    has_test_dir(path) || name.contains(".test.") || name.contains(".spec.")
}

pub(crate) fn scope_of(path: &str) -> Scope {
    crate::scaffold::scope(is_test_path(path))
}

pub(crate) fn strip_query(specifier: &str) -> &str {
    let cut = specifier
        .char_indices()
        .skip(1)
        .find(|&(_, c)| c == '?' || c == '#')
        .map_or(specifier.len(), |(at, _)| at);
    &specifier[..cut]
}

pub(crate) fn is_code_file(path: &str) -> bool {
    is_ecma_source(path) || is_unsupported_component(path)
}

pub(crate) fn is_declaration_file(path: &str) -> bool {
    let name = file_name(path);
    [".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|s| name.ends_with(s))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Imported {
    Named(String),
    Default,
    Namespace,
}

#[derive(Debug, Clone)]
pub(crate) struct ModuleRef {
    pub specifier: String,
    pub kind: EdgeKind,
    pub line: u32,
    pub imported: Vec<Imported>,
}

#[derive(Debug, Clone)]
pub(crate) enum Reexport {
    Named {
        name: String,
        orig: String,
        specifier: String,
    },
    Star {
        specifier: String,
    },
}

#[derive(Debug, Clone, Default)]
pub(crate) struct EcmaFacts {
    pub refs: Vec<ModuleRef>,
    pub exports: BTreeSet<String>,
    pub reexports: Vec<Reexport>,
    pub dynamic_unresolved: Vec<u32>,
}

enum Tok {
    Ident(String),
    Str(String),
    Template(Option<String>),
    Punct(u8),
    Value,
}

struct Token {
    tok: Tok,
    line: u32,
}

struct Lexer<'a> {
    cur: ByteCursor<'a>,
    tokens: Vec<Token>,
    templates: Vec<usize>,
    regex_failures: (u32, usize),
}

impl Lexer<'_> {
    fn push(&mut self, tok: Tok, line: u32) {
        self.tokens.push(Token { tok, line });
    }

    fn push_escaped(&mut self, value: &mut Vec<u8>) {
        self.cur.at += 1;
        if let Some(next) = self.cur.bump() {
            value.push(next);
        }
    }

    fn token_ends_expr(tok: Option<&Tok>) -> bool {
        match tok {
            Some(Tok::Ident(word)) => !REGEX_AFTER_KEYWORDS.contains(&word.as_str()),
            Some(Tok::Str(_) | Tok::Template(_) | Tok::Value) => true,
            Some(Tok::Punct(p)) => matches!(p, b')' | b']'),
            None => false,
        }
    }

    fn regex_allowed(&self) -> bool {
        let prev = self.tokens.last().map(|t| &t.tok);
        let before_last = self
            .tokens
            .len()
            .checked_sub(2)
            .and_then(|i| self.tokens.get(i))
            .map(|t| &t.tok);
        match prev {
            None => true,
            Some(Tok::Ident(word)) => REGEX_AFTER_KEYWORDS.contains(&word.as_str()),
            Some(Tok::Str(_) | Tok::Template(_) | Tok::Value) => false,
            Some(Tok::Punct(b'+' | b'-')) => {
                let doubled = prev.is_some_and(|tok| match (tok, before_last) {
                    (Tok::Punct(a), Some(Tok::Punct(b))) => a == b,
                    _ => false,
                });
                if doubled {
                    let before_op = self
                        .tokens
                        .len()
                        .checked_sub(3)
                        .and_then(|i| self.tokens.get(i))
                        .map(|t| &t.tok);
                    !Self::token_ends_expr(before_op)
                } else {
                    true
                }
            }
            Some(Tok::Punct(b'!')) => {
                let mut at = self.tokens.len() - 1;
                while at > 0 && matches!(self.tokens[at - 1].tok, Tok::Punct(b'!')) {
                    at -= 1;
                }
                let before_op = at
                    .checked_sub(1)
                    .and_then(|i| self.tokens.get(i))
                    .map(|t| &t.tok);
                !Self::token_ends_expr(before_op)
            }
            Some(Tok::Punct(p)) => !matches!(p, b')' | b']'),
        }
    }

    fn string(&mut self, quote: u8) -> String {
        let mut value = Vec::new();
        while let Some(byte) = self.cur.peek() {
            if byte == quote {
                self.cur.at += 1;
                break;
            }
            if byte == b'\n' {
                break;
            }
            if byte == b'\\' {
                self.push_escaped(&mut value);
            } else {
                value.push(byte);
                self.cur.at += 1;
            }
        }
        String::from_utf8_lossy(&value).into_owned()
    }

    fn template(&mut self, opening: bool, line: u32) -> Result<(), String> {
        let opened = self.cur.line;
        let mut value = Vec::new();
        while let Some(byte) = self.cur.peek() {
            match byte {
                b'`' => {
                    self.cur.at += 1;
                    if opening {
                        self.push(
                            Tok::Template(Some(String::from_utf8_lossy(&value).into_owned())),
                            line,
                        );
                    }
                    return Ok(());
                }
                b'\\' => self.push_escaped(&mut value),
                b'$' if self.cur.peek_at(1) == Some(b'{') => {
                    self.cur.at += 2;
                    if opening {
                        self.push(Tok::Template(None), line);
                    }
                    if self.templates.len() >= MAX_TEMPLATE_DEPTH {
                        return Err(format!(
                            "template literals nest past {MAX_TEMPLATE_DEPTH} levels at line {}",
                            self.cur.line
                        ));
                    }
                    self.templates.push(0);
                    return Ok(());
                }
                _ => {
                    value.push(byte);
                    self.cur.bump();
                }
            }
        }
        Err(format!(
            "a template literal open at line {opened} never closes: the rest of the file would be lost"
        ))
    }

    fn regex(&mut self) -> bool {
        let (mut at, mut class) = (self.cur.at, false);
        while let Some(&byte) = self.cur.bytes.get(at) {
            match byte {
                b'\n' | b'\r' => return false,
                b'\\' => at += 1,
                b'[' => class = true,
                b']' => class = false,
                b'/' if !class => {
                    at += 1;
                    while self.cur.bytes.get(at).is_some_and(|&b| is_ident_byte(b)) {
                        at += 1;
                    }
                    self.cur.at = at;
                    return true;
                }
                _ => {}
            }
            at += 1;
        }
        false
    }

    fn step_punct(&mut self, byte: u8, line: u32) -> Result<(), String> {
        self.cur.at += 1;
        match byte {
            b'{' => {
                if let Some(open) = self.templates.last_mut() {
                    *open += 1;
                }
            }
            b'}' => match self.templates.last_mut() {
                Some(0) => {
                    self.templates.pop();
                    return self.template(false, line);
                }
                Some(open) => *open -= 1,
                None => {}
            },
            _ => {}
        }
        self.push(Tok::Punct(byte), line);
        Ok(())
    }

    fn run(mut self) -> Result<Vec<Token>, String> {
        if self.cur.starts_with(b"#!") {
            self.cur.skip_until_newline();
        }
        while let Some(byte) = self.cur.peek() {
            let line = self.cur.line;
            if self.cur.starts_with(b"//") {
                self.cur.skip_until_newline();
            } else if self.cur.starts_with(b"/*") {
                self.cur.at += 2;
                while self.cur.peek().is_some() && !self.cur.starts_with(b"*/") {
                    self.cur.bump();
                }
                if self.cur.peek().is_none() {
                    return Err(format!(
                        "a block comment opened at line {line} never closes: the rest of the file would be lost"
                    ));
                }
                self.cur.at += 2;
            } else if byte.is_ascii_whitespace() {
                self.cur.bump();
            } else if matches!(byte, b'\'' | b'"') {
                self.cur.at += 1;
                let value = self.string(byte);
                self.push(Tok::Str(value), line);
            } else if byte == b'`' {
                self.cur.at += 1;
                self.template(true, line)?;
            } else if byte == b'/'
                && self.regex_allowed()
                && (self.regex_failures.0 != line || self.regex_failures.1 < MAX_REGEX_RETRIES)
            {
                self.cur.at += 1;
                if self.regex() {
                    self.push(Tok::Value, line);
                } else {
                    self.regex_failures = (
                        line,
                        if self.regex_failures.0 == line {
                            self.regex_failures.1 + 1
                        } else {
                            1
                        },
                    );
                    self.push(Tok::Punct(b'/'), line);
                }
            } else if is_ident_start(byte) {
                let word = String::from_utf8_lossy(self.cur.eat_while(is_ident_byte)).into_owned();
                self.push(Tok::Ident(word), line);
            } else if byte.is_ascii_digit()
                || (byte == b'.' && self.cur.peek_at(1).is_some_and(|b| b.is_ascii_digit()))
            {
                self.cur.eat_while(|b| is_ident_byte(b) || b == b'.');
                self.push(Tok::Value, line);
            } else {
                self.step_punct(byte, line)?;
            }
        }
        if !self.templates.is_empty() {
            return Err(
                "a template substitution `${` never closes: the rest of the file would be lost"
                    .to_string(),
            );
        }
        Ok(self.tokens)
    }
}

type BracedSpec = (String, String, bool);
type ClauseParsed = (Vec<(Imported, String)>, bool, usize);

struct Reader {
    tokens: Vec<Token>,
    declaration: bool,
    facts: EcmaFacts,
    bindings: BTreeMap<String, (String, String)>,
    local_exports: Vec<(String, String)>,
}

impl Reader {
    fn ident(&self, at: usize) -> Option<&str> {
        match self.tokens.get(at).map(|t| &t.tok) {
            Some(Tok::Ident(w)) => Some(w),
            _ => None,
        }
    }

    fn is_ident(&self, at: usize, word: &str) -> bool {
        self.ident(at) == Some(word)
    }

    fn is_punct(&self, at: usize, punct: u8) -> bool {
        matches!(self.tokens.get(at).map(|t| &t.tok), Some(Tok::Punct(p)) if *p == punct)
    }

    fn string(&self, at: usize) -> Option<&str> {
        match self.tokens.get(at).map(|t| &t.tok) {
            Some(Tok::Str(v) | Tok::Template(Some(v))) => Some(v),
            _ => None,
        }
    }

    fn ident_or_string(&self, at: usize) -> Option<&str> {
        self.ident(at).or_else(|| self.string(at))
    }

    fn line(&self, at: usize) -> u32 {
        self.tokens.get(at).map_or(0, |t| t.line)
    }

    fn keyword(&self, at: usize, word: &str) -> bool {
        let member = at > 0
            && self.is_punct(at - 1, b'.')
            && !(at >= 3 && self.is_punct(at - 2, b'.') && self.is_punct(at - 3, b'.'));
        self.is_ident(at, word) && !member
    }

    fn add_ref(&mut self, specifier: &str, kind: EdgeKind, line: u32, imported: Vec<Imported>) {
        if !specifier.is_empty() {
            self.facts.refs.push(ModuleRef {
                specifier: specifier.to_string(),
                kind,
                line,
                imported,
            });
        }
    }

    fn parse_braced_specifiers(
        &self,
        open: usize,
        allow_string_alias: bool,
    ) -> Result<(Vec<BracedSpec>, usize), usize> {
        let (mut out, mut at) = (Vec::new(), open + 1);
        while at < self.tokens.len() && !self.is_punct(at, b'}') {
            let is_type = self.is_ident(at, "type")
                && self.ident_or_string(at + 1).is_some()
                && !self.is_ident(at + 1, "as");
            at += usize::from(is_type);
            let Some(orig) = self.ident_or_string(at).map(str::to_string) else {
                return Err(at);
            };
            at += 1;
            let alias = if self.is_ident(at, "as") {
                at += 2;
                let target = if allow_string_alias {
                    self.ident_or_string(at - 1)
                } else {
                    self.ident(at - 1)
                };
                match target {
                    Some(a) => a.to_string(),
                    None if allow_string_alias => orig.clone(),
                    None => return Err(at),
                }
            } else {
                orig.clone()
            };
            out.push((orig, alias, is_type));
            if self.is_punct(at, b',') {
                at += 1;
            } else if !self.is_punct(at, b'}') {
                return Err(at);
            }
        }
        Ok((out, at + 1))
    }

    fn run(mut self) -> EcmaFacts {
        let mut at = 0;
        while at < self.tokens.len() {
            at = if self.keyword(at, "import") {
                self.import(at)
            } else if self.keyword(at, "export") {
                self.export(at)
            } else if self.keyword(at, "require")
                && self.is_punct(at + 1, b'(')
                && (self.is_punct(at + 3, b')') || self.is_punct(at + 3, b','))
                && let Some(specifier) = self.string(at + 2).map(str::to_string)
            {
                self.add_ref(&specifier, EdgeKind::Require, self.line(at), Vec::new());
                at + 4
            } else {
                at + 1
            };
        }
        for (name, local) in std::mem::take(&mut self.local_exports) {
            if let Some((specifier, orig)) = self.bindings.get(&local) {
                self.facts.reexports.push(Reexport::Named {
                    name,
                    orig: orig.clone(),
                    specifier: specifier.clone(),
                });
            } else {
                self.facts.exports.insert(name);
            }
        }
        self.facts
    }

    fn import(&mut self, at: usize) -> usize {
        let line = self.line(at);
        if self.is_punct(at + 1, b'(') {
            if let Some(specifier) = self.string(at + 2).map(str::to_string)
                && (self.is_punct(at + 3, b')') || self.is_punct(at + 3, b','))
            {
                let after = self.close_of(at + 3);
                let promise_member = matches!(
                    after.and_then(|i| self.ident(i + 1)),
                    Some("then" | "catch" | "finally")
                );
                let member = after.is_some_and(|i| self.is_punct(i, b'.'));
                let kind = if self.declaration
                    || (at > 0 && self.is_ident(at - 1, "typeof"))
                    || (member && !promise_member)
                {
                    EdgeKind::ImportType
                } else {
                    EdgeKind::DynamicImport
                };
                self.add_ref(&specifier, kind, line, Vec::new());
                return at + 4;
            }
            self.facts.dynamic_unresolved.push(line);
            return at + 2;
        }
        if self.is_punct(at + 1, b'.') {
            return at + 2;
        }
        if let Some(specifier) = self.string(at + 1).map(str::to_string) {
            self.add_ref(&specifier, EdgeKind::Import, line, Vec::new());
            return at + 2;
        }
        let mut cursor = at + 1;
        let type_only = self.is_ident(cursor, "type")
            && !self.is_ident(cursor + 1, "from")
            && !self.is_punct(cursor + 1, b',')
            && !self.is_punct(cursor + 1, b'=');
        cursor += usize::from(type_only);
        if self.ident(cursor).is_some()
            && self.is_punct(cursor + 1, b'=')
            && self.is_ident(cursor + 2, "require")
            && self.is_punct(cursor + 3, b'(')
        {
            if let Some(specifier) = self.string(cursor + 4).map(str::to_string) {
                self.add_ref(&specifier, EdgeKind::Require, line, Vec::new());
            }
            return cursor + 5;
        }
        let Some((imported, clause_type_only, next)) = self.clause(cursor) else {
            return at + 1;
        };
        if !self.is_ident(next, "from") {
            return next;
        }
        let Some(specifier) = self.string(next + 1).map(str::to_string) else {
            return next + 1;
        };
        let kind = if type_only || clause_type_only {
            EdgeKind::ImportType
        } else {
            EdgeKind::Import
        };
        for (imp, local) in &imported {
            if let Imported::Named(name) = imp {
                self.bindings
                    .insert(local.clone(), (specifier.clone(), name.clone()));
            }
        }
        self.add_ref(
            &specifier,
            kind,
            line,
            imported.into_iter().map(|(i, _)| i).collect(),
        );
        next + 2
    }

    fn close_of(&self, start: usize) -> Option<usize> {
        let mut depth = 1usize;
        for at in start..(start + CALL_LOOKAHEAD).min(self.tokens.len()) {
            if self.is_punct(at, b'(') {
                depth += 1;
            } else if self.is_punct(at, b')') {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
        }
        None
    }

    fn clause(&self, mut at: usize) -> Option<ClauseParsed> {
        let (mut imported, mut named, mut named_types) = (Vec::new(), 0usize, 0usize);
        loop {
            if self.is_punct(at, b'*') && self.is_ident(at + 1, "as") {
                imported.push((Imported::Namespace, self.ident(at + 2)?.to_string()));
                at += 3;
            } else if self.is_punct(at, b'{') {
                let (specs, next) = self.parse_braced_specifiers(at, false).ok()?;
                for (name, local, is_type) in specs {
                    named += 1;
                    named_types += usize::from(is_type);
                    let entry = if name == "default" {
                        Imported::Default
                    } else {
                        Imported::Named(name)
                    };
                    imported.push((entry, local));
                }
                at = next;
            } else if let Some(local) = self.ident(at) {
                if local == "from" && !imported.is_empty() {
                    break;
                }
                imported.push((Imported::Default, local.to_string()));
                at += 1;
            } else {
                return None;
            }
            if self.is_punct(at, b',') {
                at += 1;
            } else {
                break;
            }
        }
        let type_only = named > 0 && named == named_types && imported.len() == named;
        Some((imported, type_only, at))
    }

    fn export(&mut self, at: usize) -> usize {
        let line = self.line(at);
        let mut cursor = at + 1;
        let type_only = self.is_ident(cursor, "type")
            && (self.is_punct(cursor + 1, b'{') || self.is_punct(cursor + 1, b'*'));
        cursor += usize::from(type_only);
        let kind = if type_only {
            EdgeKind::ImportType
        } else {
            EdgeKind::Reexport
        };
        if self.is_punct(cursor, b'*') {
            let mut next = cursor + 1;
            let namespace = if self.is_ident(next, "as") {
                next += 2;
                self.ident_or_string(next - 1).map(str::to_string)
            } else {
                None
            };
            if self.is_ident(next, "from")
                && let Some(specifier) = self.string(next + 1).map(str::to_string)
            {
                match namespace {
                    Some(name) => {
                        self.facts.exports.insert(name);
                    }
                    None => self.facts.reexports.push(Reexport::Star {
                        specifier: specifier.clone(),
                    }),
                }
                self.add_ref(&specifier, kind, line, Vec::new());
                return next + 2;
            }
            return next;
        }
        if self.is_punct(cursor, b'{') {
            let (specs, next) = match self.parse_braced_specifiers(cursor, true) {
                Ok(v) => v,
                Err(err_at) => return err_at,
            };
            let entries: Vec<(String, String)> = specs
                .into_iter()
                .map(|(orig, alias, _)| (alias, orig))
                .collect();
            if self.is_ident(next, "from")
                && let Some(specifier) = self.string(next + 1).map(str::to_string)
            {
                for (name, orig) in entries {
                    self.facts.reexports.push(Reexport::Named {
                        name,
                        orig,
                        specifier: specifier.clone(),
                    });
                }
                self.add_ref(&specifier, kind, line, Vec::new());
                return next + 2;
            }
            self.local_exports.extend(entries);
            return next;
        }
        if self.is_ident(cursor, "import") {
            return cursor;
        }
        if self.is_ident(cursor, "default") {
            self.facts.exports.insert("default".to_string());
            return cursor + 1;
        }
        while (matches!(self.ident(cursor), Some("declare" | "async" | "abstract"))
            && self.ident(cursor + 1).is_some())
            || (self.is_ident(cursor, "const") && self.is_ident(cursor + 1, "enum"))
        {
            cursor += 1;
        }
        if matches!(
            self.ident(cursor),
            Some(
                "function"
                    | "class"
                    | "interface"
                    | "type"
                    | "enum"
                    | "namespace"
                    | "module"
                    | "let"
                    | "var"
                    | "const"
            )
        ) {
            cursor += 1 + usize::from(self.is_punct(cursor + 1, b'*'));
            if let Some(name) = self.ident(cursor).map(str::to_string) {
                self.facts.exports.insert(name);
                return cursor + 1;
            }
        }
        cursor
    }
}

pub(crate) fn parse_at(path: &str, text: &str) -> Result<EcmaFacts, String> {
    let tokens = Lexer {
        cur: ByteCursor::new(strip_bom(text).as_bytes()),
        tokens: Vec::new(),
        templates: Vec::new(),
        regex_failures: (0, 0),
    }
    .run()?;
    Ok(Reader {
        tokens,
        declaration: is_declaration_file(path),
        facts: EcmaFacts::default(),
        bindings: BTreeMap::new(),
        local_exports: Vec::new(),
    }
    .run())
}
