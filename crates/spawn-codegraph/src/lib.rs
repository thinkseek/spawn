//! Pure source extractors for the feature map's code dependency truth
//! ([`spawn_core::feature_deps`]): Rust, JS/TS, Python, Go, and their manifests.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::feature_deps::CodeGraph;

mod ecma;
mod manifest;
pub mod python;
pub mod resolve;
pub mod rust;
mod scaffold;

use scaffold::file_name;

/// Source files larger than this are skipped rather than read.
pub const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;

/// Known static-analysis blind spots and their error direction.
pub const LIMITS: [&str; 20] = [
    "value-flow-without-a-named-path: misses an edge",
    "rust-shadowing-is-approximated: explicit names, child modules, crates, local items, then declarations behind globs, then macro mentions",
    "cfg-not-evaluated: adds an edge",
    "macro-generated-items: a name only an item-level macro call mentions is a guess with precision macro, consulted after every real declaration; others miss an edge",
    "deep-or-oversized-code-degrades: a file nesting brackets past 256 levels is unparsed (no outgoing edges); a part that cannot be cut to the parser's token budget is read with a token walk (token_fallback: its a::b paths only)",
    "only-rust-js-ts-python-go-and-their-manifests-are-read: other files (vue, svelte, shell, ...) have no edges",
    "js-ts-resolution-has-no-node-modules: external packages are counted, never followed; a dist/ target not in scope falls back to src/index or the package.json at precision package",
    "js-ts-barrels-follow-named-imports-only: default and namespace imports stop at the barrel",
    "js-ts-dynamic-import-of-a-non-literal-is-counted-not-guessed",
    "jsx-text-is-lexed-as-code: an apostrophe or quote in JSX text hides at most the rest of its line; a backtick or a block comment that never closes makes the file unparsed (no outgoing edges)",
    "tsconfig-references-are-not-followed: each project resolves with its nearest tsconfig.json / jsconfig.json and its extends chain only",
    "import-meta-glob-is-not-expanded: import.meta.glob(...) patterns and new URL(..., import.meta.url) miss an edge",
    "python-sys-path-and-dynamic-imports-not-followed: runtime sys.path mutation and non-literal importlib.import_module(...) calls are counted, not guessed",
    "python-stdlib-and-external-packages-counted-not-followed: external distributions and Python stdlib imports increment external_imports without synthetic edges",
    "python-init-barrels-follow-static-reexports-only: __init__.py/__init__.pyi re-export chains follow named from-imports, stars, and static __all__ up to 8 hops",
    "go-build-tags-not-evaluated: build-constrained files are all indexed together and may add edges across OS/arch constraints",
    "go-imports-resolve-at-package-granularity: importing a Go package connects to all non-test .go files in that directory rather than individual symbols",
    "reachability-is-per-file-not-per-item",
    "references-resolve-only-to-in-scope-inventory-files",
    "globs-are-not-chased-across-globs: a glob whose leading segment comes only from another glob (use super::*; use sub::*;) is not resolved; names it brings miss an edge",
];

/// Pure-Rust Go source header extractor (`package` clause and static `import` declarations).
pub mod go {
    use spawn_core::feature_deps::Scope;

    use crate::scaffold::{CharCursor, decode_escape, strip_bom};

    /// One static Go `import` entry extracted from a `.go` file header.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct GoImport {
        /// Imported package path (e.g. `"github.com/acme/pkg"` or `"fmt"`).
        pub path: String,
        /// Optional explicit alias (`"alias"`, `"."`, or `"_"`).
        pub alias: Option<String>,
        /// 1-based line number of the import specification.
        pub line: u32,
    }

    /// Extracted header facts for a single `.go` source file.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct GoFileFacts {
        /// Package identifier from `package <name>`, if present.
        pub package_name: Option<String>,
        /// Static import declarations prior to the first non-`import` top-level declaration.
        pub imports: Vec<GoImport>,
        /// Parse failure reason when syntax prevents safe header extraction.
        pub unparsed: Option<String>,
    }

    /// Whether `path` is a Go source file (`.go`).
    pub fn is_go_source(path: &str) -> bool {
        crate::scaffold::extension(path) == Some("go")
    }

    /// Whether `path` follows Go's test source naming convention (`*_test.go`).
    pub fn is_test_path(path: &str) -> bool {
        super::file_name(path).ends_with("_test.go")
    }

    /// Build/runtime scope attributed to a Go file path.
    pub fn scope_of(path: &str) -> Scope {
        crate::scaffold::scope(is_test_path(path))
    }

    #[derive(PartialEq, Eq)]
    enum Tok {
        Ident(String),
        Str(String),
        Dot,
        LParen,
        RParen,
        Semi,
        Other,
    }

    struct GoLexer(CharCursor);

    impl GoLexer {
        fn skip_ws(&mut self) -> Result<(), String> {
            loop {
                match self.0.peek() {
                    Some(c) if c.is_whitespace() => {
                        self.0.bump();
                    }
                    Some('/') if self.0.peek_at(1) == Some('/') => {
                        self.0.bump_n(2);
                        self.0.skip_until_newline();
                    }
                    Some('/') if self.0.peek_at(1) == Some('*') => {
                        let start = self.0.line;
                        self.0.bump_n(2);
                        let mut closed = false;
                        while let Some(c) = self.0.bump() {
                            if c == '*' && self.0.peek() == Some('/') {
                                self.0.bump();
                                closed = true;
                                break;
                            }
                        }
                        if !closed {
                            return Err(format!("unterminated /* */ comment on line {start}"));
                        }
                    }
                    _ => return Ok(()),
                }
            }
        }

        fn read_escape(&mut self, line: u32) -> Result<char, String> {
            let esc = self
                .0
                .bump()
                .ok_or_else(|| format!("unterminated escape on line {line}"))?;
            if let Ok(b) = u8::try_from(esc)
                && let Some(dec) = decode_escape(b, true, false)
            {
                return Ok(char::from(dec));
            }
            let (radix, n, init) = match esc {
                'x' => (16, 2, 0),
                'u' => (16, 4, 0),
                'U' => (16, 8, 0),
                '0'..='7' => (8, 2, esc.to_digit(8).unwrap_or(0)),
                other => return Err(format!("unknown Go escape \\{other} on line {line}")),
            };
            let val = self
                .0
                .read_radix(radix, n, init)
                .map_err(|_| format!("invalid escape on line {line}"))?;
            if radix == 8 {
                u8::try_from(val)
                    .map(char::from)
                    .map_err(|_| format!("octal escape > 255 on line {line}"))
            } else {
                char::from_u32(val).ok_or_else(|| format!("invalid Unicode scalar on line {line}"))
            }
        }

        fn read_string(&mut self, raw: bool, line: u32) -> Result<String, String> {
            self.0.bump();
            let mut out = String::new();
            while let Some(c) = self.0.bump() {
                match (raw, c) {
                    (true, '`') | (false, '"') => return Ok(out),
                    (true, '\r') => {}
                    (false, '\n') => return Err(format!("newline in string on line {line}")),
                    (false, '\\') => out.push(self.read_escape(line)?),
                    (_, other) => out.push(other),
                }
            }
            Err(format!("unterminated string on line {line}"))
        }

        fn next_token(&mut self) -> Result<Option<(Tok, u32)>, String> {
            self.skip_ws()?;
            let line = self.0.line;
            let Some(ch) = self.0.peek() else {
                return Ok(None);
            };
            let tok = match ch {
                '"' | '`' => Tok::Str(self.read_string(ch == '`', line)?),
                c if c.is_alphabetic() || c == '_' => {
                    Tok::Ident(self.0.eat_while(|nc| nc.is_alphanumeric() || nc == '_'))
                }
                _ => {
                    self.0.bump();
                    match ch {
                        '(' => Tok::LParen,
                        ')' => Tok::RParen,
                        ';' => Tok::Semi,
                        '.' => Tok::Dot,
                        _ => Tok::Other,
                    }
                }
            };
            Ok(Some((tok, line)))
        }

        fn import_spec(&mut self, (first, line): (Tok, u32)) -> Result<GoImport, String> {
            let alias = match first {
                Tok::Str(path) => {
                    return Ok(GoImport {
                        path,
                        alias: None,
                        line,
                    });
                }
                Tok::Dot => ".".to_string(),
                Tok::Ident(alias) => alias,
                _ => return Err(format!("unexpected token in Go import on line {line}")),
            };
            match self.next_token()? {
                Some((Tok::Str(path), next_line)) => Ok(GoImport {
                    path,
                    alias: Some(alias),
                    line: next_line,
                }),
                _ => Err(format!("expected import path after alias on line {line}")),
            }
        }
    }

    fn parse_inner(source: &str) -> Result<GoFileFacts, String> {
        let mut lex = GoLexer(CharCursor::new(strip_bom(source)));
        let mut facts = GoFileFacts::default();
        let Some((first, line)) = lex.next_token()? else {
            return Ok(facts);
        };
        if first != Tok::Ident("package".to_string()) {
            return Err(format!("expected 'package' clause on line {line}"));
        }
        let Some((Tok::Ident(pkg), _)) = lex.next_token()? else {
            return Err(format!("expected package name on line {line}"));
        };
        facts.package_name = Some(pkg);
        while let Some((tok, ln)) = lex.next_token()? {
            match tok {
                Tok::Semi => {}
                Tok::Ident(ref kw) if kw == "import" => {
                    let next = lex
                        .next_token()?
                        .ok_or_else(|| format!("incomplete import on line {ln}"))?;
                    if next.0 == Tok::LParen {
                        loop {
                            let inner = lex
                                .next_token()?
                                .ok_or_else(|| format!("unterminated import block on line {ln}"))?;
                            match inner.0 {
                                Tok::Semi => {}
                                Tok::RParen => break,
                                _ => facts.imports.push(lex.import_spec(inner)?),
                            }
                        }
                    } else {
                        facts.imports.push(lex.import_spec(next)?);
                    }
                }
                _ => break,
            }
        }
        Ok(facts)
    }

    /// Parse the `package` name and static `import` declarations of a Go file.
    pub fn parse(source: &str) -> GoFileFacts {
        parse_inner(source).unwrap_or_else(|msg| GoFileFacts {
            unparsed: Some(msg),
            ..GoFileFacts::default()
        })
    }
}

/// Whether the extractors read `path` (repository-relative).
pub fn wants(path: &str) -> bool {
    is_rust_source(path)
        || is_cargo_manifest(path)
        || ecma::is_ecma_source(path)
        || is_package_json(path)
        || is_tsconfig(path)
        || python::is_python_source(path)
        || is_pyproject_toml(path)
        || go::is_go_source(path)
        || is_go_mod(path)
}

pub(crate) fn is_go_mod(path: &str) -> bool {
    file_name(path) == "go.mod"
}

pub(crate) fn is_pyproject_toml(path: &str) -> bool {
    file_name(path) == "pyproject.toml"
}

pub(crate) fn is_package_json(path: &str) -> bool {
    file_name(path) == "package.json"
}

pub(crate) fn is_tsconfig(path: &str) -> bool {
    let name = file_name(path);
    (name.starts_with("tsconfig") || name.starts_with("jsconfig"))
        && scaffold::extension(name).is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

pub(crate) fn is_rust_source(path: &str) -> bool {
    scaffold::extension(path) == Some("rs")
}

pub(crate) fn is_cargo_manifest(path: &str) -> bool {
    file_name(path) == "Cargo.toml"
}

/// Build the code graph from an in-scope `inventory` and `sources` text map.
pub fn build(inventory: &BTreeSet<String>, sources: &BTreeMap<String, String>) -> CodeGraph {
    resolve::build(inventory, sources)
}

/// Build the code graph from an in-memory `(path, text)` table.
pub fn build_from_table(table: &[(&str, &str)]) -> CodeGraph {
    let inventory = table.iter().map(|(path, _)| (*path).to_string()).collect();
    let sources = table
        .iter()
        .filter(|(path, _)| wants(path))
        .map(|(path, text)| ((*path).to_string(), (*text).to_string()))
        .collect();
    build(&inventory, &sources)
}
