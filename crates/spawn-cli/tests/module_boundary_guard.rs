//! Static architectural boundary and crate-DAG guards for `spawn-cli` and
//! `spawn-core`.
//!
//! Runs with zero database and zero external subprocesses, closing five
//! structural invariants:
//!
//! 1. **Acyclic `spawn-cli` subsystem layering**: Fail-closed discovery of
//!    `#[cfg(test)]` external modules and lexed/stripped production tokens
//!    prevent reverse or sideways imports across `coord_store`, `text_util`,
//!    `deliver`, `drift`, `dispatch`, `coord_view`, `coord_cli`, and
//!    `integrate` (including `super::super::...` relative climbs).
//! 2. **Pure, IO-free `verify_chain` kernel**: `crates/spawn-core/src/coord/chain.rs`
//!    never references `std::{fs, env, process, net, io, time}` or downstream
//!    crates (`spawn_postgres`, `spawn_host`, `spawn_cas`).
//! 3. **Workspace crate DAG**: Normal `[dependencies]` prevent `spawn-core`,
//!    `spawn-cas`, and `spawn-kdf` from depending on internal `spawn-*` crates
//!    and forbid `spawn-host <-> spawn-postgres` coupling.
//! 4. **Safety & doc hygiene**: Every workspace member inherits `[lints]`
//!    (`unsafe_code = "forbid"`), and core libraries keep
//!    `#![forbid(unsafe_code)]` and `#![warn(missing_docs)]`.
//! 5. **Self-tests**: Verifies the lexer, `#[cfg(test)]` stripper, and
//!    use/path scanner catch real evasions while ignoring comments, strings,
//!    and `#[cfg(test)]` blocks.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delim {
    Brace,
    Paren,
    Bracket,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Ident(String),
    RawIdent(String),
    StringLit(String),
    ColonColon,
    Semi,
    Comma,
    Star,
    Pound,
    Bang,
    Eq,
    Open(Delim),
    Close(Delim),
    Literal,
    Lifetime,
    Other(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    kind: TokenKind,
    line: usize,
}

impl Token {
    fn ident_name(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::Ident(name) | TokenKind::RawIdent(name) => Some(name.as_str()),
            _ => None,
        }
    }

    fn is_kw(&self, expected: &str) -> bool {
        matches!(&self.kind, TokenKind::Ident(name) if name == expected)
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("spawn-cli sits under <repo>/crates/spawn-cli")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|err| panic!("read {}: {err}", dir.display()));
    let mut paths: Vec<PathBuf> = entries
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

// ---------------------------------------------------------------------------
// Layer A: Rust Lexer
// ---------------------------------------------------------------------------

fn skip_block_comment(bytes: &[u8], mut i: usize, line: &mut usize) -> usize {
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
        } else {
            if bytes[i] == b'\n' {
                *line += 1;
            }
            i += 1;
        }
    }
    i
}

fn try_lex_raw_string(bytes: &[u8], start: usize, line: &mut usize) -> Option<(TokenKind, usize)> {
    let (prefix_len, is_plain) = if bytes[start..].starts_with(b"r") {
        (1, true)
    } else if bytes[start..].starts_with(b"br") || bytes[start..].starts_with(b"cr") {
        (2, false)
    } else {
        return None;
    };
    let idx = start + prefix_len;
    let mut hashes = 0usize;
    while bytes.get(idx + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if bytes.get(idx + hashes) != Some(&b'"') {
        return None;
    }
    let body_start = idx + hashes + 1;
    let mut i = body_start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            *line += 1;
        } else if bytes[i] == b'"'
            && i + 1 + hashes <= bytes.len()
            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
        {
            let kind = if is_plain {
                TokenKind::StringLit(String::from_utf8_lossy(&bytes[body_start..i]).into_owned())
            } else {
                TokenKind::Literal
            };
            return Some((kind, i + 1 + hashes));
        }
        i += 1;
    }
    Some((TokenKind::Literal, bytes.len()))
}

fn try_lex_quoted_string(
    bytes: &[u8],
    start: usize,
    line: &mut usize,
) -> Option<(TokenKind, usize)> {
    let (idx, is_plain) = if bytes[start] == b'"' {
        (start + 1, true)
    } else if matches!(bytes.get(start), Some(b'b' | b'c')) && bytes.get(start + 1) == Some(&b'"') {
        (start + 2, false)
    } else {
        return None;
    };
    let mut decoded = String::new();
    let mut i = idx;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    *line += 1;
                } else if is_plain && let Some(&esc) = bytes.get(i + 1) {
                    decoded.push(char::from(esc));
                }
                i = (i + 2).min(bytes.len());
            }
            b'"' => {
                let kind = if is_plain {
                    TokenKind::StringLit(decoded)
                } else {
                    TokenKind::Literal
                };
                return Some((kind, i + 1));
            }
            b'\n' => {
                *line += 1;
                decoded.push('\n');
                i += 1;
            }
            other => {
                if is_plain && other.is_ascii() {
                    decoded.push(char::from(other));
                }
                i += 1;
            }
        }
    }
    Some((TokenKind::Literal, bytes.len()))
}

fn try_lex_char_or_lifetime(src: &str, bytes: &[u8], start: usize) -> Option<(TokenKind, usize)> {
    let (is_byte, quote_idx) = if bytes[start] == b'b' && bytes.get(start + 1) == Some(&b'\'') {
        (true, start + 1)
    } else if bytes[start] == b'\'' {
        (false, start)
    } else {
        return None;
    };
    let after = quote_idx + 1;
    if after >= bytes.len() {
        return None;
    }
    if bytes[after] == b'\\' {
        let mut i = after.saturating_add(2).min(bytes.len());
        while i < bytes.len() && bytes[i] != b'\'' && bytes[i] != b'\n' {
            i += 1;
        }
        return (bytes.get(i) == Some(&b'\'')).then_some((TokenKind::Literal, i + 1));
    }
    if let Some(ch) = src[after..].chars().next()
        && ch != '\''
        && ch != '\n'
    {
        let next = after + ch.len_utf8();
        if bytes.get(next) == Some(&b'\'') {
            return Some((TokenKind::Literal, next + 1));
        }
    }
    if !is_byte {
        let ch = src[after..].chars().next()?;
        if ch.is_alphabetic() || ch == '_' {
            let mut end = after + ch.len_utf8();
            for c in src[end..].chars() {
                if c.is_alphanumeric() || c == '_' {
                    end += c.len_utf8();
                } else {
                    break;
                }
            }
            return Some((TokenKind::Lifetime, end));
        }
    }
    None
}

fn try_lex_ident(src: &str, bytes: &[u8], start: usize) -> Option<(TokenKind, usize)> {
    let (is_raw, ident_start) = if bytes[start..].starts_with(b"r#") {
        (true, start + 2)
    } else {
        (false, start)
    };
    let first = src[ident_start..].chars().next()?;
    if !first.is_alphabetic() && first != '_' {
        return None;
    }
    let mut end = ident_start + first.len_utf8();
    for ch in src[end..].chars() {
        if ch.is_alphanumeric() || ch == '_' {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    let name = src[ident_start..end].to_string();
    let kind = if is_raw {
        TokenKind::RawIdent(name)
    } else {
        TokenKind::Ident(name)
    };
    Some((kind, end))
}

fn lex_punct(bytes: &[u8], i: usize) -> (TokenKind, usize) {
    match bytes[i] {
        b':' if bytes.get(i + 1) == Some(&b':') => (TokenKind::ColonColon, i + 2),
        b';' => (TokenKind::Semi, i + 1),
        b',' => (TokenKind::Comma, i + 1),
        b'*' => (TokenKind::Star, i + 1),
        b'#' => (TokenKind::Pound, i + 1),
        b'!' => (TokenKind::Bang, i + 1),
        b'=' => (TokenKind::Eq, i + 1),
        b'{' => (TokenKind::Open(Delim::Brace), i + 1),
        b'}' => (TokenKind::Close(Delim::Brace), i + 1),
        b'(' => (TokenKind::Open(Delim::Paren), i + 1),
        b')' => (TokenKind::Close(Delim::Paren), i + 1),
        b'[' => (TokenKind::Open(Delim::Bracket), i + 1),
        b']' => (TokenKind::Close(Delim::Bracket), i + 1),
        other => (TokenKind::Other(char::from(other)), i + 1),
    }
}

fn tokenize(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
        } else if b.is_ascii_whitespace() {
            i += 1;
        } else if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"/*") {
            i = skip_block_comment(bytes, i + 2, &mut line);
        } else if let Some((kind, end)) = try_lex_raw_string(bytes, i, &mut line)
            .or_else(|| try_lex_quoted_string(bytes, i, &mut line))
        {
            out.push(Token { kind, line });
            i = end;
        } else if let Some((kind, end)) =
            try_lex_char_or_lifetime(src, bytes, i).or_else(|| try_lex_ident(src, bytes, i))
        {
            out.push(Token { kind, line });
            i = end;
        } else if !b.is_ascii() {
            let ch = src[i..].chars().next().expect("non-empty UTF-8 char");
            out.push(Token {
                kind: TokenKind::Other(ch),
                line,
            });
            i += ch.len_utf8();
        } else {
            let (kind, end) = lex_punct(bytes, i);
            out.push(Token { kind, line });
            i = end;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Layer B: Fail-Closed #[cfg(test)] Stripping & External Test Mod Discovery
// ---------------------------------------------------------------------------

fn matching_close(tokens: &[Token], open_idx: usize) -> Option<usize> {
    let TokenKind::Open(open) = tokens.get(open_idx)?.kind else {
        return None;
    };
    let mut stack = vec![open];
    let mut i = open_idx + 1;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::Open(d) => stack.push(d),
            TokenKind::Close(d) => {
                if stack.pop() != Some(d) {
                    return None;
                }
                if stack.is_empty() {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::Open(_) => depth += 1,
            TokenKind::Close(_) => depth = depth.saturating_sub(1),
            TokenKind::Comma if depth == 0 => {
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

fn is_cfg_test_pred(tokens: &[Token]) -> bool {
    if tokens.len() == 1 {
        return tokens[0].is_kw("test");
    }
    if tokens.len() >= 3
        && tokens[1].kind == TokenKind::Open(Delim::Paren)
        && matching_close(tokens, 1) == Some(tokens.len() - 1)
    {
        let args = split_top_level_commas(&tokens[2..tokens.len() - 1]);
        if tokens[0].is_kw("all") {
            return args.iter().any(|arg| is_cfg_test_pred(arg));
        }
        if tokens[0].is_kw("any") {
            return !args.is_empty() && args.iter().all(|arg| is_cfg_test_pred(arg));
        }
    }
    false
}

fn is_cfg_test_attr(inner: &[Token]) -> bool {
    inner.len() >= 3
        && inner[0].is_kw("cfg")
        && inner[1].kind == TokenKind::Open(Delim::Paren)
        && matching_close(inner, 1) == Some(inner.len() - 1)
        && is_cfg_test_pred(&inner[2..inner.len() - 1])
}

fn parse_path_attr(inner: &[Token]) -> Option<String> {
    if inner.len() == 3
        && inner[0].is_kw("path")
        && inner[1].kind == TokenKind::Eq
        && let TokenKind::StringLit(path) = &inner[2].kind
    {
        return Some(path.clone());
    }
    None
}

fn skip_visibility(tokens: &[Token], mut i: usize) -> usize {
    if tokens.get(i).is_some_and(|t| t.is_kw("pub")) {
        i += 1;
        if tokens
            .get(i)
            .is_some_and(|t| t.kind == TokenKind::Open(Delim::Paren))
            && let Some(close) = matching_close(tokens, i)
        {
            i = close + 1;
        }
    }
    i
}

struct CfgTestModHeader {
    custom_path: Option<String>,
    after_name: usize,
}

struct ExternalModHeader {
    has_cfg_test: bool,
    custom_path: Option<String>,
    after_name: usize,
}

fn external_mod_header(tokens: &[Token], mut i: usize) -> Option<ExternalModHeader> {
    let mut has_cfg_test = false;
    let mut custom_path = None;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Pound)
        && tokens
            .get(i + 1)
            .is_some_and(|t| t.kind == TokenKind::Open(Delim::Bracket))
        && let Some(end_bracket) = matching_close(tokens, i + 1)
    {
        let inner = &tokens[i + 2..end_bracket];
        if is_cfg_test_attr(inner) {
            has_cfg_test = true;
        }
        if let Some(rel) = parse_path_attr(inner) {
            custom_path = Some(rel);
        }
        i = end_bracket + 1;
    }
    i = skip_visibility(tokens, i);
    if !tokens.get(i).is_some_and(|t| t.is_kw("mod")) {
        return None;
    }
    tokens.get(i + 1).and_then(Token::ident_name)?;
    tokens
        .get(i + 2)
        .is_some_and(|t| t.kind == TokenKind::Semi)
        .then_some(ExternalModHeader {
            has_cfg_test,
            custom_path,
            after_name: i + 2,
        })
}

fn cfg_test_mod_header(tokens: &[Token], mut i: usize) -> Option<CfgTestModHeader> {
    let mut has_cfg_test = false;
    let mut custom_path = None;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Pound)
        && tokens
            .get(i + 1)
            .is_some_and(|t| t.kind == TokenKind::Open(Delim::Bracket))
        && let Some(end_bracket) = matching_close(tokens, i + 1)
    {
        let inner = &tokens[i + 2..end_bracket];
        if is_cfg_test_attr(inner) {
            has_cfg_test = true;
        }
        if let Some(rel) = parse_path_attr(inner) {
            custom_path = Some(rel);
        }
        i = end_bracket + 1;
    }
    if !has_cfg_test {
        return None;
    }
    i = skip_visibility(tokens, i);
    if !tokens.get(i).is_some_and(|t| t.is_kw("mod")) {
        return None;
    }
    let name_ok = tokens.get(i + 1).and_then(Token::ident_name).is_some();
    if !name_ok {
        return None;
    }
    Some(CfgTestModHeader {
        custom_path,
        after_name: i + 2,
    })
}

fn cfg_test_inline_mod_end(tokens: &[Token], i: usize) -> Option<usize> {
    let header = cfg_test_mod_header(tokens, i)?;
    if tokens
        .get(header.after_name)
        .is_some_and(|t| t.kind == TokenKind::Open(Delim::Brace))
    {
        return matching_close(tokens, header.after_name).map(|close| close + 1);
    }
    None
}

fn strip_cfg_test_tokens(tokens: &[Token]) -> Vec<Token> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut inner_skip_target: Option<usize> = None;

    while i < tokens.len() {
        if let Some(target_depth) = inner_skip_target {
            match tokens[i].kind {
                TokenKind::Open(Delim::Brace) => brace_depth += 1,
                TokenKind::Close(Delim::Brace) => {
                    if brace_depth <= target_depth {
                        inner_skip_target = None;
                        i += 1;
                        continue;
                    }
                    brace_depth -= 1;
                }
                _ => {}
            }
            i += 1;
            continue;
        }

        if tokens[i].kind == TokenKind::Pound
            && tokens.get(i + 1).is_some_and(|t| t.kind == TokenKind::Bang)
            && tokens
                .get(i + 2)
                .is_some_and(|t| t.kind == TokenKind::Open(Delim::Bracket))
            && let Some(end_bracket) = matching_close(tokens, i + 2)
            && is_cfg_test_attr(&tokens[i + 3..end_bracket])
        {
            inner_skip_target = Some(brace_depth);
            i = end_bracket + 1;
            continue;
        }

        if tokens[i].kind == TokenKind::Pound
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == TokenKind::Open(Delim::Bracket))
            && let Some(mod_end) = cfg_test_inline_mod_end(tokens, i)
        {
            i = mod_end;
            continue;
        }

        match tokens[i].kind {
            TokenKind::Open(Delim::Brace) => brace_depth += 1,
            TokenKind::Close(Delim::Brace) => brace_depth = brace_depth.saturating_sub(1),
            _ => {}
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

fn mark_test_target(
    declaring_file: &Path,
    ident: &str,
    custom_path: Option<&str>,
    test_files: &mut BTreeSet<PathBuf>,
) {
    let Some(parent_dir) = declaring_file.parent() else {
        return;
    };
    let is_dir_root = matches!(
        declaring_file.file_name().and_then(|s| s.to_str()),
        Some("mod.rs" | "lib.rs" | "main.rs")
    );
    let mod_subdir = if is_dir_root {
        parent_dir.to_path_buf()
    } else {
        declaring_file.with_extension("")
    };

    if let Some(rel) = custom_path {
        let candidate = [parent_dir.join(rel), mod_subdir.join(rel)]
            .into_iter()
            .find(|p| p.is_file());
        if let Some(file) = candidate {
            if file.file_name().and_then(|s| s.to_str()) == Some("mod.rs")
                && let Some(dir) = file.parent()
            {
                let mut sub = Vec::new();
                collect_rs_files(dir, &mut sub);
                test_files.extend(sub);
            } else {
                test_files.insert(file);
            }
        }
        return;
    }

    let direct = mod_subdir.join(format!("{ident}.rs"));
    if direct.is_file() {
        test_files.insert(direct);
    }
    let dir_mod = mod_subdir.join(ident).join("mod.rs");
    if dir_mod.is_file()
        && let Some(dir) = dir_mod.parent()
    {
        let mut sub = Vec::new();
        collect_rs_files(dir, &mut sub);
        test_files.extend(sub);
    }
}

fn collect_external_mod_roles(
    files: &[PathBuf],
) -> (BTreeSet<PathBuf>, BTreeSet<PathBuf>) {
    let mut cfg_test_files = BTreeSet::new();
    let mut prod_files = BTreeSet::new();
    for file in files {
        let Ok(src) = fs::read_to_string(file) else {
            continue;
        };
        let raw_tokens = tokenize(&src);
        let prod_tokens = strip_cfg_test_tokens(&raw_tokens);
        let mut i = 0usize;
        while i < prod_tokens.len() {
            let at_attr = prod_tokens[i].kind == TokenKind::Pound
                && prod_tokens
                    .get(i + 1)
                    .is_some_and(|t| t.kind == TokenKind::Open(Delim::Bracket));
            let at_vis_or_mod = prod_tokens[i].is_kw("pub") || prod_tokens[i].is_kw("mod");
            if (at_attr || at_vis_or_mod)
                && let Some(header) = external_mod_header(&prod_tokens, i)
                && let Some(ident) = prod_tokens[header.after_name - 1].ident_name()
            {
                let target = if header.has_cfg_test {
                    &mut cfg_test_files
                } else {
                    &mut prod_files
                };
                mark_test_target(file, ident, header.custom_path.as_deref(), target);
                i = header.after_name + 1;
                continue;
            }
            i += 1;
        }
    }
    (cfg_test_files, prod_files)
}

fn collect_external_test_files(all_files: &[PathBuf]) -> BTreeSet<PathBuf> {
    let (cfg_test_files, prod_files) = collect_external_mod_roles(all_files);
    cfg_test_files.difference(&prod_files).cloned().collect()
}

// ---------------------------------------------------------------------------
// Layer C: Use-Tree & Path Reference Scanner (with super:: resolution)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct RefMatch {
    line: usize,
    path: Vec<String>,
}

fn collect_use_slices(tokens: &[Token]) -> Vec<&[Token]> {
    let mut uses = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].is_kw("use") {
            let mut end = i + 1;
            let mut depth = 0usize;
            while end < tokens.len() {
                match tokens[end].kind {
                    TokenKind::Open(_) => depth += 1,
                    TokenKind::Close(_) => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                    }
                    TokenKind::Semi if depth == 0 => {
                        end += 1;
                        break;
                    }
                    _ => {}
                }
                end += 1;
            }
            let slice_end = if end > i + 1 && tokens[end - 1].kind == TokenKind::Semi {
                end - 1
            } else {
                end
            };
            uses.push(&tokens[i + 1..slice_end]);
            i = end;
        } else {
            i += 1;
        }
    }
    uses
}

fn expand_use_subtree(slice: &[Token], prefix: &[String], out: &mut Vec<RefMatch>) {
    let mut i = usize::from(
        slice
            .first()
            .is_some_and(|t| t.kind == TokenKind::ColonColon),
    );
    let mut cur = prefix.to_vec();
    let mut leaf_line = slice.first().map_or(1, |t| t.line);

    while i < slice.len() {
        let tok = &slice[i];
        if tok.kind == TokenKind::Star {
            if !cur.is_empty() {
                out.push(RefMatch {
                    line: tok.line,
                    path: cur,
                });
            }
            return;
        }
        if tok.kind == TokenKind::Open(Delim::Brace) {
            if let Some(close) = matching_close(slice, i) {
                for item in split_top_level_commas(&slice[i + 1..close]) {
                    expand_use_subtree(item, &cur, out);
                }
            }
            return;
        }
        if tok.is_kw("as") {
            if !cur.is_empty() {
                out.push(RefMatch {
                    line: leaf_line,
                    path: cur,
                });
            }
            return;
        }
        if let Some(seg) = tok.ident_name() {
            cur.push(seg.to_string());
            leaf_line = tok.line;
            i += 1;
            if slice
                .get(i)
                .is_some_and(|t| t.kind == TokenKind::ColonColon)
            {
                i += 1;
            }
            continue;
        }
        i += 1;
    }

    if cur.len() > prefix.len() {
        out.push(RefMatch {
            line: leaf_line,
            path: cur,
        });
    }
}

fn extract_direct_paths(tokens: &[Token], out: &mut Vec<RefMatch>) {
    let mut i = 0usize;
    while i < tokens.len() {
        let is_prev_cc = i > 0 && tokens[i - 1].kind == TokenKind::ColonColon;
        if !is_prev_cc && let Some(first) = tokens[i].ident_name() {
            let line = tokens[i].line;
            let mut path = vec![first.to_string()];
            let mut j = i + 1;
            while tokens
                .get(j)
                .is_some_and(|t| t.kind == TokenKind::ColonColon)
                && let Some(next) = tokens.get(j + 1).and_then(Token::ident_name)
            {
                path.push(next.to_string());
                j += 2;
            }
            if path.len() >= 2 {
                out.push(RefMatch { line, path });
            }
            i = j;
            continue;
        }
        i += 1;
    }
}

/// Normalize leading `super::` climbs using `module_parents` (ancestors below crate root).
fn normalize_crate_path(path: &[String], module_parents: &[String]) -> Option<Vec<String>> {
    if path.first().map(String::as_str) == Some("crate") {
        let rest: Vec<String> = path[1..]
            .iter()
            .filter(|s| s.as_str() != "self")
            .cloned()
            .collect();
        return Some(rest);
    }
    let supers = path.iter().take_while(|s| s.as_str() == "super").count();
    if supers > 0 && supers <= module_parents.len() {
        let kept = module_parents.len() - supers;
        let mut resolved = module_parents[..kept].to_vec();
        resolved.extend(
            path[supers..]
                .iter()
                .filter(|s| s.as_str() != "self")
                .cloned(),
        );
        return Some(resolved);
    }
    None
}

#[derive(Debug, Clone, Copy)]
enum ForbiddenCrateScope {
    Modules(&'static [&'static str]),
    AnyCrateRef,
}

fn scan_crate_boundary_lines(
    src: &str,
    module_parents: &[String],
    scope: ForbiddenCrateScope,
) -> BTreeSet<usize> {
    let stripped = strip_cfg_test_tokens(&tokenize(src));
    let mut refs = Vec::new();
    for u in collect_use_slices(&stripped) {
        expand_use_subtree(u, &[], &mut refs);
    }
    extract_direct_paths(&stripped, &mut refs);

    let mut lines = BTreeSet::new();
    for item in refs {
        let Some(from_crate) = normalize_crate_path(&item.path, module_parents) else {
            continue;
        };
        match (scope, from_crate.first().map(String::as_str)) {
            (ForbiddenCrateScope::AnyCrateRef, _) => {
                lines.insert(item.line);
            }
            (ForbiddenCrateScope::Modules(mods), Some(top)) if mods.contains(&top) => {
                lines.insert(item.line);
            }
            (ForbiddenCrateScope::Modules(_), _) => {}
        }
    }
    lines
}

fn module_parents_from_cli_src(cli_src_root: &Path, file: &Path) -> Vec<String> {
    let rel = file.strip_prefix(cli_src_root).unwrap_or(file);
    let mut components: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if let Some(last) = components.last_mut() {
        if last == "mod.rs" || last == "lib.rs" || last == "main.rs" {
            components.pop();
        } else if let Some(stem) = last.strip_suffix(".rs") {
            *last = stem.to_string();
        }
    }
    // `super::` inside `<mod>.rs` or `<mod>/mod.rs` starts at the parent module
    // (`components` minus the file's own module segment); `components.len()` equals
    // `supers` needed to reach crate root for `super::super::...`.
    components
}

struct CliBoundaryRule {
    name: &'static str,
    roots: &'static [&'static str],
    forbid: ForbiddenCrateScope,
}

const CLI_BOUNDARY_RULES: &[CliBoundaryRule] = &[
    CliBoundaryRule {
        name: "deliver must not depend on coord_cli",
        roots: &["deliver"],
        forbid: ForbiddenCrateScope::Modules(&["coord_cli"]),
    },
    CliBoundaryRule {
        name: "coord_store must not depend on coord_cli, deliver, or integrate",
        roots: &["coord_store"],
        forbid: ForbiddenCrateScope::Modules(&["coord_cli", "deliver", "integrate"]),
    },
    CliBoundaryRule {
        name: "drift must not depend on coord_cli",
        roots: &["drift"],
        forbid: ForbiddenCrateScope::Modules(&["coord_cli"]),
    },
    CliBoundaryRule {
        name: "dispatch must not depend on coord_cli",
        roots: &["dispatch.rs", "dispatch"],
        forbid: ForbiddenCrateScope::Modules(&["coord_cli"]),
    },
    CliBoundaryRule {
        name: "coord_view must not depend on coord_cli or deliver",
        roots: &["coord_view"],
        forbid: ForbiddenCrateScope::Modules(&["coord_cli", "deliver"]),
    },
    CliBoundaryRule {
        name: "coord_cli must not depend on integrate or deliver",
        roots: &["coord_cli"],
        forbid: ForbiddenCrateScope::Modules(&["integrate", "deliver"]),
    },
    CliBoundaryRule {
        name: "integrate must not depend on deliver",
        roots: &["integrate.rs", "integrate"],
        forbid: ForbiddenCrateScope::Modules(&["deliver"]),
    },
    CliBoundaryRule {
        name: "text_util is a pure leaf with zero crate:: imports",
        roots: &["text_util.rs"],
        forbid: ForbiddenCrateScope::AnyCrateRef,
    },
];

fn gather_rule_files(cli_src_root: &Path, roots: &[&str]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for rel in roots {
        let p = cli_src_root.join(rel);
        if p.is_file() {
            files.push(p);
        } else if p.is_dir() {
            collect_rs_files(&p, &mut files);
        } else {
            panic!("missing guarded path {}", p.display());
        }
    }
    files.sort();
    files.dedup();
    files
}

#[test]
fn spawn_cli_module_boundaries_stay_acyclic_and_isolated() {
    let root = repo_root();
    let cli_src_root = root.join("crates/spawn-cli/src");
    let mut all_cli_files = Vec::new();
    collect_rs_files(&cli_src_root, &mut all_cli_files);
    let (_, all_prod_included) = collect_external_mod_roles(&all_cli_files);
    let mut findings = Vec::new();

    for rule in CLI_BOUNDARY_RULES {
        let all_files = gather_rule_files(&cli_src_root, rule.roots);
        let test_files = collect_external_test_files(&all_files);
        let mut audited_count = 0usize;

        for file in &all_files {
            if test_files.contains(file) && !all_prod_included.contains(file) {
                continue;
            }
            audited_count += 1;
            let src =
                fs::read_to_string(file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
            let parents = module_parents_from_cli_src(&cli_src_root, file);
            let bad_lines = scan_crate_boundary_lines(&src, &parents, rule.forbid);
            for line in bad_lines {
                let rel = file.strip_prefix(&root).unwrap_or(file).display();
                findings.push(format!("{rel}:{line} violates [{}]", rule.name));
            }
        }
        assert!(
            audited_count > 0,
            "rule [{}] audited 0 production files",
            rule.name
        );
    }

    assert!(
        findings.is_empty(),
        "spawn-cli module boundary violation(s):\n{}",
        findings.join("\n")
    );
}

// ---------------------------------------------------------------------------
// Guard 2: Pure, IO-free verify_chain kernel
// ---------------------------------------------------------------------------

const FORBIDDEN_KERNEL_PREFIXES: &[&[&str]] = &[
    &["std", "fs"],
    &["std", "env"],
    &["std", "process"],
    &["std", "net"],
    &["std", "io"],
    &["std", "time"],
    &["spawn_postgres"],
    &["spawn_host"],
    &["spawn_cas"],
];

fn scan_forbidden_prefixes(src: &str, prefixes: &[&[&str]]) -> BTreeSet<usize> {
    let stripped = strip_cfg_test_tokens(&tokenize(src));
    let mut refs = Vec::new();
    for u in collect_use_slices(&stripped) {
        expand_use_subtree(u, &[], &mut refs);
    }
    extract_direct_paths(&stripped, &mut refs);

    let mut lines = BTreeSet::new();
    for item in refs {
        if prefixes.iter().any(|prefix| {
            item.path.len() >= prefix.len()
                && item
                    .path
                    .iter()
                    .take(prefix.len())
                    .map(String::as_str)
                    .eq(prefix.iter().copied())
        }) {
            lines.insert(item.line);
        }
    }
    lines
}

#[test]
fn verify_chain_kernel_stays_pure_and_io_free() {
    let root = repo_root();
    let kernel_path = root.join("crates/spawn-core/src/coord/chain.rs");
    let src = fs::read_to_string(&kernel_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", kernel_path.display()));
    assert!(
        !strip_cfg_test_tokens(&tokenize(&src)).is_empty(),
        "chain.rs must contain production tokens"
    );
    let violations = scan_forbidden_prefixes(&src, FORBIDDEN_KERNEL_PREFIXES);
    assert!(
        violations.is_empty(),
        "crates/spawn-core/src/coord/chain.rs must remain pure & IO-free, found forbidden import/path on line(s): {violations:?}"
    );
}

// ---------------------------------------------------------------------------
// Guard 3 & Guard 4: Workspace Crate DAG, [lints], Safety & Docs Hygiene
// ---------------------------------------------------------------------------

fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == '#' && !in_quotes {
            return &line[..idx];
        }
    }
    line
}

fn parse_normal_dependencies(toml: &str) -> Vec<String> {
    let mut section = String::new();
    let mut deps = Vec::new();
    for raw_line in toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && !line.starts_with("[[") && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        if section == "dependencies" {
            let key_end = line
                .find(|c: char| c.is_whitespace() || c == '=' || c == '.')
                .unwrap_or(line.len());
            let key = &line[..key_end];
            if !key.is_empty() {
                deps.push(key.to_string());
            }
        }
    }
    deps
}

fn parse_workspace_members(root_toml: &str) -> Vec<String> {
    let mut in_members = false;
    let mut collected = String::new();
    for raw_line in root_toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if in_members {
            collected.push(' ');
            collected.push_str(line);
            if line.contains(']') {
                break;
            }
        } else if let Some(after) = line.strip_prefix("members")
            && let Some(eq_after) = after.trim_start().strip_prefix('=')
        {
            in_members = true;
            collected.push_str(eq_after);
            if eq_after.contains(']') {
                break;
            }
        }
    }
    let mut members = Vec::new();
    let mut rest = collected.as_str();
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            break;
        };
        members.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    members
}

#[derive(Clone, Copy)]
enum CrateDepPolicy {
    LeafZeroInternal,
    Forbid(&'static [&'static str]),
}

#[test]
fn workspace_crate_dag_forbids_forbidden_normal_edges() {
    let root = repo_root();
    let rules: &[(&str, CrateDepPolicy)] = &[
        (
            "crates/spawn-core/Cargo.toml",
            CrateDepPolicy::LeafZeroInternal,
        ),
        (
            "crates/spawn-cas/Cargo.toml",
            CrateDepPolicy::LeafZeroInternal,
        ),
        (
            "crates/spawn-kdf/Cargo.toml",
            CrateDepPolicy::LeafZeroInternal,
        ),
        (
            "crates/spawn-host/Cargo.toml",
            CrateDepPolicy::Forbid(&["spawn-postgres", "spawn-cli", "spawn-node-gateway"]),
        ),
        (
            "crates/spawn-postgres/Cargo.toml",
            CrateDepPolicy::Forbid(&["spawn-host", "spawn-cli", "spawn-node-gateway"]),
        ),
        (
            "crates/spawn-node-proto/Cargo.toml",
            CrateDepPolicy::Forbid(&[
                "spawn-postgres",
                "spawn-host",
                "spawn-cli",
                "spawn-node-gateway",
            ]),
        ),
    ];

    for &(manifest_rel, policy) in rules {
        let text = fs::read_to_string(root.join(manifest_rel))
            .unwrap_or_else(|e| panic!("read {manifest_rel}: {e}"));
        for dep in parse_normal_dependencies(&text) {
            match policy {
                CrateDepPolicy::LeafZeroInternal => {
                    let is_internal = dep.starts_with("spawn-") || dep == "ghostty-vt";
                    assert!(
                        !is_internal,
                        "{manifest_rel} must remain a leaf crate with 0 internal normal deps, found {dep}"
                    );
                }
                CrateDepPolicy::Forbid(forbidden) => {
                    assert!(
                        !forbidden.contains(&dep.as_str()),
                        "{manifest_rel} has forbidden normal dependency on {dep}"
                    );
                }
            }
        }
    }
}

fn has_workspace_lints_section(cargo_toml: &str) -> bool {
    let mut in_lints = false;
    for raw_line in cargo_toml.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && !line.starts_with("[[") && line.ends_with(']') {
            in_lints = line[1..line.len() - 1].trim() == "lints";
            continue;
        }
        if in_lints && line.split_whitespace().collect::<String>() == "workspace=true" {
            return true;
        }
    }
    false
}

#[test]
fn workspace_crates_preserve_forbid_unsafe_and_missing_docs_hygiene() {
    let root = repo_root();
    let root_toml = fs::read_to_string(root.join("Cargo.toml")).expect("read workspace Cargo.toml");
    assert!(
        root_toml.contains("unsafe_code = \"forbid\""),
        "root Cargo.toml must keep workspace unsafe_code = \"forbid\""
    );

    let members = parse_workspace_members(&root_toml);
    assert!(
        !members.is_empty(),
        "parsed 0 workspace members from Cargo.toml"
    );
    for member in &members {
        let cargo = fs::read_to_string(root.join(member).join("Cargo.toml"))
            .unwrap_or_else(|e| panic!("read {member}/Cargo.toml: {e}"));
        assert!(
            has_workspace_lints_section(&cargo),
            "{member}/Cargo.toml must inherit [lints] workspace = true"
        );
    }

    let doc_enforced_crates = [
        "crates/spawn-cas/src/lib.rs",
        "crates/spawn-codegraph/src/lib.rs",
        "crates/spawn-core/src/lib.rs",
        "crates/spawn-host/src/lib.rs",
        "crates/spawn-jev/src/lib.rs",
        "crates/spawn-kdf/src/lib.rs",
        "crates/spawn-node-gateway/src/lib.rs",
        "crates/spawn-node-proto/src/lib.rs",
        "crates/spawn-postgres/src/lib.rs",
        "crates/spawn-hc/src/main.rs",
    ];
    for entry in doc_enforced_crates {
        let text =
            fs::read_to_string(root.join(entry)).unwrap_or_else(|e| panic!("read {entry}: {e}"));
        assert!(
            text.contains("#![forbid(unsafe_code)]"),
            "{entry} must keep #![forbid(unsafe_code)]"
        );
        assert!(
            text.contains("#![warn(missing_docs)]"),
            "{entry} must keep #![warn(missing_docs)]"
        );
    }
    let cli_main =
        fs::read_to_string(root.join("crates/spawn-cli/src/main.rs")).expect("read cli main.rs");
    assert!(
        cli_main.contains("#![forbid(unsafe_code)]"),
        "crates/spawn-cli/src/main.rs must keep #![forbid(unsafe_code)]"
    );
}

// ---------------------------------------------------------------------------
// Guard 5: Scanner Self-Tests (positive detections & false-positive ignores)
// ---------------------------------------------------------------------------

#[test]
fn scanner_self_tests_catch_evasions_and_ignore_comments_strings_and_cfg_test() {
    let parents = vec!["deliver".to_string(), "seal".to_string()];

    // Positive detections that MUST be caught:
    for sample in [
        "use crate::coord_cli::foo;\n",
        "use crate::{sources::x, coord_cli::{a, b}};\n",
        "pub(crate) use crate::coord_cli as cli;\n",
        "fn f() { let _ = crate::coord_cli::bar(); }\n",
        "use super::super::coord_cli::sneaky;\n",
    ] {
        let hits = scan_crate_boundary_lines(
            sample,
            &parents,
            ForbiddenCrateScope::Modules(&["coord_cli"]),
        );
        assert!(!hits.is_empty(), "expected violation on sample:\n{sample}");
    }

    assert!(
        !scan_forbidden_prefixes("use std::fs::read;\n", FORBIDDEN_KERNEL_PREFIXES).is_empty(),
        "expected std::fs violation"
    );
    assert!(
        !scan_forbidden_prefixes(
            "fn x() { let _ = std::env::var(\"A\"); }\n",
            FORBIDDEN_KERNEL_PREFIXES
        )
        .is_empty(),
        "expected std::env violation"
    );

    // Negative cases (comments, strings, raw strings, #[cfg(test)] blocks) MUST be ignored:
    let clean_sample = r##"
        // use crate::coord_cli::in_comment;
        /* nested /* crate::coord_cli::in_block_comment */ still comment */
        const TEXT: &str = "crate::coord_cli::in_string std::fs::read";
        const RAW: &str = r#"crate::coord_cli::in_raw_string"#;
        use crate::coord_store::cas::ContextCas;

        #[cfg(test)]
        mod tests {
            use crate::coord_cli::allowed_in_tests;
            fn helper() { let _ = crate::coord_cli::only_in_test(); }
        }

        #[allow(dead_code)]
        #[cfg(all(unix, test))]
        mod gated_tests {
            use super::super::coord_cli::allowed_in_cfg_all;
        }
    "##;
    let hits = scan_crate_boundary_lines(
        clean_sample,
        &parents,
        ForbiddenCrateScope::Modules(&["coord_cli"]),
    );
    assert!(
        hits.is_empty(),
        "unexpected false positive line(s) {hits:?} in clean sample"
    );
    let kernel_hits = scan_forbidden_prefixes(clean_sample, FORBIDDEN_KERNEL_PREFIXES);
    assert!(
        kernel_hits.is_empty(),
        "unexpected kernel false positive line(s) {kernel_hits:?}"
    );
}

#[test]
fn dual_included_external_module_is_never_skipped_as_test_only() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-mod-guard-dual-{}",
        std::process::id()
    ));
    let mod_rs = dir.join("mod.rs");
    let shared_rs = dir.join("shared.rs");
    let only_test_rs = dir.join("only_test.rs");
    for f in [&mod_rs, &shared_rs, &only_test_rs] {
        let _ = fs::remove_file(f);
    }
    let _ = fs::remove_dir(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::write(
        &mod_rs,
        "pub(crate) mod shared;\n#[cfg(test)]\n#[path = \"shared.rs\"]\nmod shared_test;\n#[cfg(test)]\nmod only_test;\n",
    )
    .expect("write mod.rs");
    fs::write(&shared_rs, "pub fn prod_and_test() {}\n").expect("write shared.rs");
    fs::write(&only_test_rs, "pub fn test_helper() {}\n").expect("write only_test.rs");

    let all = vec![mod_rs.clone(), shared_rs.clone(), only_test_rs.clone()];
    let test_only = collect_external_test_files(&all);
    for f in [&mod_rs, &shared_rs, &only_test_rs] {
        let _ = fs::remove_file(f);
    }
    let _ = fs::remove_dir(&dir);
    assert!(test_only.contains(&only_test_rs), "{test_only:?}");
    assert!(
        !test_only.contains(&shared_rs),
        "dual-included file must not be exempted: {test_only:?}"
    );
}
