//! Static pure-value isolation guard for the coordination DAG kernel.
//!
//! Scans production `.rs` files directly inside
//! `crates/spawn-core/src/coord/dag/` (never `dag/tests/`) and asserts they
//! never name IO, OS, time, async, database, HTTP, or downstream spawn crates.
//! Comments, string literals, raw strings, and `#[cfg(test)]` items are
//! stripped by a Rust lexer so they cannot raise false positives. Zero
//! database and zero subprocesses.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const MIN_DAG_RS_FILES: usize = 5;

const FORBIDDEN_STD_MODULES: &[&str] = &["fs", "env", "process", "net", "io", "time"];

const FORBIDDEN_CRATES: &[&str] = &[
    "tokio",
    "sqlx",
    "reqwest",
    "postgres",
    "spawn_postgres",
    "spawn_host",
    "spawn_cas",
    "spawn_cli",
    "spawn_jev",
];

const ENV_MACROS: &[&str] = &["env", "option_env"];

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
    StringLit,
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

fn dag_dir(root: &Path) -> PathBuf {
    root.join("crates/spawn-core/src/coord/dag")
}

// ---------------------------------------------------------------------------
// Lexer: comments and string literals never become path tokens.
// ---------------------------------------------------------------------------

fn skip_block_comment(bytes: &[u8], mut index: usize, line: &mut usize) -> usize {
    let mut depth = 1usize;
    while index < bytes.len() && depth > 0 {
        if bytes[index..].starts_with(b"/*") {
            depth += 1;
            index += 2;
        } else if bytes[index..].starts_with(b"*/") {
            depth -= 1;
            index += 2;
        } else {
            if bytes[index] == b'\n' {
                *line += 1;
            }
            index += 1;
        }
    }
    index
}

fn raw_string_prefix(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    if bytes[start..].starts_with(b"r") {
        Some((1, true))
    } else if bytes[start..].starts_with(b"br") || bytes[start..].starts_with(b"cr") {
        Some((2, false))
    } else {
        None
    }
}

fn try_lex_raw_string(bytes: &[u8], start: usize, line: &mut usize) -> Option<(TokenKind, usize)> {
    let (prefix_len, is_plain) = raw_string_prefix(bytes, start)?;
    let hash_at = start + prefix_len;
    let mut hashes = 0usize;
    while bytes.get(hash_at + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if bytes.get(hash_at + hashes) != Some(&b'"') {
        return None;
    }
    let mut index = hash_at + hashes + 1;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            *line += 1;
        } else if bytes[index] == b'"'
            && index + 1 + hashes <= bytes.len()
            && bytes[index + 1..index + 1 + hashes]
                .iter()
                .all(|&b| b == b'#')
        {
            let kind = if is_plain {
                TokenKind::StringLit
            } else {
                TokenKind::Literal
            };
            return Some((kind, index + 1 + hashes));
        }
        index += 1;
    }
    Some((TokenKind::Literal, bytes.len()))
}

fn quoted_string_start(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    if bytes[start] == b'"' {
        Some((start + 1, true))
    } else if matches!(bytes.get(start), Some(b'b' | b'c')) && bytes.get(start + 1) == Some(&b'"') {
        Some((start + 2, false))
    } else {
        None
    }
}

fn try_lex_quoted_string(
    bytes: &[u8],
    start: usize,
    line: &mut usize,
) -> Option<(TokenKind, usize)> {
    let (mut index, is_plain) = quoted_string_start(bytes, start)?;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => {
                if bytes.get(index + 1) == Some(&b'\n') {
                    *line += 1;
                }
                index = (index + 2).min(bytes.len());
            }
            b'"' => {
                let kind = if is_plain {
                    TokenKind::StringLit
                } else {
                    TokenKind::Literal
                };
                return Some((kind, index + 1));
            }
            b'\n' => {
                *line += 1;
                index += 1;
            }
            _ => index += 1,
        }
    }
    Some((TokenKind::Literal, bytes.len()))
}

fn escaped_char_end(bytes: &[u8], after: usize) -> Option<usize> {
    let mut index = after.saturating_add(2).min(bytes.len());
    while index < bytes.len() && bytes[index] != b'\'' && bytes[index] != b'\n' {
        index += 1;
    }
    (bytes.get(index) == Some(&b'\'')).then_some(index + 1)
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
        return escaped_char_end(bytes, after).map(|end| (TokenKind::Literal, end));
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
    if is_byte {
        return None;
    }
    let ch = src[after..].chars().next()?;
    if !ch.is_alphabetic() && ch != '_' {
        return None;
    }
    let mut end = after + ch.len_utf8();
    for c in src[end..].chars() {
        if c.is_alphanumeric() || c == '_' {
            end += c.len_utf8();
        } else {
            break;
        }
    }
    Some((TokenKind::Lifetime, end))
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

fn lex_punct(bytes: &[u8], index: usize) -> (TokenKind, usize) {
    match bytes[index] {
        b':' if bytes.get(index + 1) == Some(&b':') => (TokenKind::ColonColon, index + 2),
        b';' => (TokenKind::Semi, index + 1),
        b',' => (TokenKind::Comma, index + 1),
        b'*' => (TokenKind::Star, index + 1),
        b'#' => (TokenKind::Pound, index + 1),
        b'!' => (TokenKind::Bang, index + 1),
        b'=' => (TokenKind::Eq, index + 1),
        b'{' => (TokenKind::Open(Delim::Brace), index + 1),
        b'}' => (TokenKind::Close(Delim::Brace), index + 1),
        b'(' => (TokenKind::Open(Delim::Paren), index + 1),
        b')' => (TokenKind::Close(Delim::Paren), index + 1),
        b'[' => (TokenKind::Open(Delim::Bracket), index + 1),
        b']' => (TokenKind::Close(Delim::Bracket), index + 1),
        other => (TokenKind::Other(char::from(other)), index + 1),
    }
}

fn push_token(out: &mut Vec<Token>, kind: TokenKind, line: usize) {
    out.push(Token { kind, line });
}

fn lex_one(src: &str, bytes: &[u8], index: usize, line: &mut usize) -> (Option<TokenKind>, usize) {
    if bytes[index..].starts_with(b"//") {
        let mut end = index;
        while end < bytes.len() && bytes[end] != b'\n' {
            end += 1;
        }
        return (None, end);
    }
    if bytes[index..].starts_with(b"/*") {
        return (None, skip_block_comment(bytes, index + 2, line));
    }
    if let Some((kind, end)) =
        try_lex_raw_string(bytes, index, line).or_else(|| try_lex_quoted_string(bytes, index, line))
    {
        return (Some(kind), end);
    }
    if let Some((kind, end)) =
        try_lex_char_or_lifetime(src, bytes, index).or_else(|| try_lex_ident(src, bytes, index))
    {
        return (Some(kind), end);
    }
    if !bytes[index].is_ascii() {
        let ch = src[index..].chars().next().expect("non-empty UTF-8 char");
        return (Some(TokenKind::Other(ch)), index + ch.len_utf8());
    }
    let (kind, end) = lex_punct(bytes, index);
    (Some(kind), end)
}

fn tokenize(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut index = 0usize;
    let mut line = 1usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\n' {
            line += 1;
            index += 1;
        } else if byte.is_ascii_whitespace() {
            index += 1;
        } else {
            let (kind, end) = lex_one(src, bytes, index, &mut line);
            if let Some(kind) = kind {
                push_token(&mut out, kind, line);
                index = end;
            } else {
                index = end;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// #[cfg(test)] stripping. A whole-module attribute drops every following item.
// ---------------------------------------------------------------------------

fn matching_close(tokens: &[Token], open_idx: usize) -> Option<usize> {
    let TokenKind::Open(open) = tokens.get(open_idx)?.kind else {
        return None;
    };
    let mut stack = vec![open];
    let mut index = open_idx + 1;
    while index < tokens.len() {
        match tokens[index].kind {
            TokenKind::Open(delim) => stack.push(delim),
            TokenKind::Close(delim) => {
                if stack.pop() != Some(delim) {
                    return None;
                }
                if stack.is_empty() {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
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

fn skip_visibility(tokens: &[Token], mut index: usize) -> usize {
    if tokens.get(index).is_some_and(|tok| tok.is_kw("pub")) {
        index += 1;
        if tokens
            .get(index)
            .is_some_and(|tok| tok.kind == TokenKind::Open(Delim::Paren))
            && let Some(close) = matching_close(tokens, index)
        {
            index = close + 1;
        }
    }
    index
}

fn is_item_kw(name: &str) -> bool {
    matches!(
        name,
        "fn" | "mod"
            | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "type"
            | "const"
            | "static"
            | "use"
            | "union"
            | "extern"
    )
}

fn skip_outer_attrs(tokens: &[Token], mut index: usize) -> usize {
    while tokens
        .get(index)
        .is_some_and(|tok| tok.kind == TokenKind::Pound)
        && tokens
            .get(index + 1)
            .is_some_and(|tok| tok.kind == TokenKind::Open(Delim::Bracket))
        && let Some(end_bracket) = matching_close(tokens, index + 1)
    {
        index = end_bracket + 1;
    }
    index
}

fn cfg_test_item_end(tokens: &[Token], start: usize) -> Option<usize> {
    if tokens
        .get(start)
        .is_some_and(|tok| tok.kind != TokenKind::Pound)
    {
        return None;
    }
    let bracket = tokens
        .get(start + 1)
        .is_some_and(|tok| tok.kind == TokenKind::Open(Delim::Bracket))
        .then_some(start + 1)?;
    let end_bracket = matching_close(tokens, bracket)?;
    if !is_cfg_test_attr(&tokens[start + 2..end_bracket]) {
        return None;
    }
    let mut index = skip_visibility(tokens, skip_outer_attrs(tokens, end_bracket + 1));
    if !tokens
        .get(index)
        .and_then(Token::ident_name)
        .is_some_and(is_item_kw)
    {
        return None;
    }
    while index < tokens.len() {
        match tokens[index].kind {
            TokenKind::Open(Delim::Brace) => {
                return matching_close(tokens, index).map(|close| close + 1);
            }
            TokenKind::Semi => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

struct StripState {
    out: Vec<Token>,
    index: usize,
    brace_depth: usize,
    inner_skip_until: Option<usize>,
}

fn note_brace(state: &mut StripState, kind: &TokenKind) {
    match kind {
        TokenKind::Open(Delim::Brace) => state.brace_depth += 1,
        TokenKind::Close(Delim::Brace) => state.brace_depth = state.brace_depth.saturating_sub(1),
        _ => {}
    }
}

fn skip_inner_cfg_test(tokens: &[Token], state: &mut StripState) -> bool {
    let Some(target_depth) = state.inner_skip_until else {
        return false;
    };
    match tokens[state.index].kind {
        TokenKind::Open(Delim::Brace) => state.brace_depth += 1,
        TokenKind::Close(Delim::Brace) if state.brace_depth <= target_depth => {
            state.inner_skip_until = None;
        }
        TokenKind::Close(Delim::Brace) => state.brace_depth -= 1,
        _ => {}
    }
    state.index += 1;
    true
}

fn begin_inner_cfg_test(tokens: &[Token], state: &mut StripState) -> bool {
    if tokens[state.index].kind != TokenKind::Pound
        || !tokens
            .get(state.index + 1)
            .is_some_and(|tok| tok.kind == TokenKind::Bang)
        || !tokens
            .get(state.index + 2)
            .is_some_and(|tok| tok.kind == TokenKind::Open(Delim::Bracket))
    {
        return false;
    }
    let Some(end_bracket) = matching_close(tokens, state.index + 2) else {
        return false;
    };
    if !is_cfg_test_attr(&tokens[state.index + 3..end_bracket]) {
        return false;
    }
    state.inner_skip_until = Some(state.brace_depth);
    state.index = end_bracket + 1;
    true
}

fn strip_cfg_test_tokens(tokens: &[Token]) -> Vec<Token> {
    let mut state = StripState {
        out: Vec::with_capacity(tokens.len()),
        index: 0,
        brace_depth: 0,
        inner_skip_until: None,
    };
    while state.index < tokens.len() {
        if skip_inner_cfg_test(tokens, &mut state) || begin_inner_cfg_test(tokens, &mut state) {
            continue;
        }
        if let Some(item_end) = cfg_test_item_end(tokens, state.index) {
            state.index = item_end;
            continue;
        }
        let kind = tokens[state.index].kind.clone();
        note_brace(&mut state, &kind);
        state.out.push(tokens[state.index].clone());
        state.index += 1;
    }
    state.out
}

// ---------------------------------------------------------------------------
// Path references: use-trees (grouped braces included) and `a::b` paths.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct RefMatch {
    line: usize,
    path: Vec<String>,
}

fn collect_use_slices(tokens: &[Token]) -> Vec<&[Token]> {
    let mut uses = Vec::new();
    let mut index = 0usize;
    while index < tokens.len() {
        if tokens[index].is_kw("use") {
            let mut end = index + 1;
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
            let slice_end = if end > index + 1 && tokens[end - 1].kind == TokenKind::Semi {
                end - 1
            } else {
                end
            };
            uses.push(&tokens[index + 1..slice_end]);
            index = end;
        } else {
            index += 1;
        }
    }
    uses
}

fn push_use_leaf(out: &mut Vec<RefMatch>, path: &[String], line: usize, prefix_len: usize) {
    if path.len() > prefix_len {
        out.push(RefMatch {
            line,
            path: path.to_vec(),
        });
    }
}

fn expand_use_subtree(slice: &[Token], prefix: &[String], out: &mut Vec<RefMatch>) {
    let mut index = usize::from(
        slice
            .first()
            .is_some_and(|tok| tok.kind == TokenKind::ColonColon),
    );
    let mut cur = prefix.to_vec();
    let mut leaf_line = slice.first().map_or_else(|| 1, |tok| tok.line);
    while index < slice.len() {
        let tok = &slice[index];
        if tok.kind == TokenKind::Star || tok.is_kw("as") {
            push_use_leaf(out, &cur, leaf_line, prefix.len());
            return;
        }
        if tok.kind == TokenKind::Open(Delim::Brace) {
            if let Some(close) = matching_close(slice, index) {
                for item in split_top_level_commas(&slice[index + 1..close]) {
                    expand_use_subtree(item, &cur, out);
                }
            }
            return;
        }
        if let Some(seg) = tok.ident_name() {
            cur.push(seg.to_string());
            leaf_line = tok.line;
            index += 1;
            if slice
                .get(index)
                .is_some_and(|next| next.kind == TokenKind::ColonColon)
            {
                index += 1;
            }
            continue;
        }
        index += 1;
    }
    push_use_leaf(out, &cur, leaf_line, prefix.len());
}

fn extract_direct_paths(tokens: &[Token], out: &mut Vec<RefMatch>) {
    let mut index = 0usize;
    while index < tokens.len() {
        let continues_path = index > 0 && tokens[index - 1].kind == TokenKind::ColonColon;
        if continues_path || tokens[index].ident_name().is_none() {
            index += 1;
            continue;
        }
        let line = tokens[index].line;
        let first = tokens[index].ident_name().expect("ident checked above");
        let mut path = vec![first.to_string()];
        let mut next = index + 1;
        while tokens
            .get(next)
            .is_some_and(|tok| tok.kind == TokenKind::ColonColon)
            && let Some(name) = tokens.get(next + 1).and_then(Token::ident_name)
        {
            path.push(name.to_string());
            next += 2;
        }
        if path.len() >= 2 {
            out.push(RefMatch { line, path });
        }
        index = next;
    }
}

fn path_refs(tokens: &[Token]) -> Vec<RefMatch> {
    let mut refs = Vec::new();
    for use_tree in collect_use_slices(tokens) {
        expand_use_subtree(use_tree, &[], &mut refs);
    }
    extract_direct_paths(tokens, &mut refs);
    refs
}

fn path_has_prefix(path: &[String], prefix: &[&str]) -> bool {
    path.len() >= prefix.len()
        && path
            .iter()
            .zip(prefix)
            .all(|(seg, expected)| seg == expected)
}

fn forbidden_std_hit(path: &[String]) -> bool {
    if path_has_prefix(path, &["std"]) {
        return path
            .get(1)
            .is_some_and(|module| FORBIDDEN_STD_MODULES.contains(&module.as_str()));
    }
    path.first()
        .is_some_and(|head| FORBIDDEN_STD_MODULES.contains(&head.as_str()))
}

fn forbidden_crate_hit(path: &[String]) -> bool {
    path.first()
        .is_some_and(|head| FORBIDDEN_CRATES.contains(&head.as_str()))
}

fn record_path_hits(refs: &[RefMatch], lines: &mut BTreeSet<usize>) {
    for item in refs {
        if forbidden_std_hit(&item.path) || forbidden_crate_hit(&item.path) {
            lines.insert(item.line);
        }
    }
}

fn macro_invocation_lines(tokens: &[Token]) -> BTreeSet<usize> {
    let mut lines = BTreeSet::new();
    for window in tokens.windows(2) {
        let TokenKind::Ident(name) = &window[0].kind else {
            continue;
        };
        if window[1].kind == TokenKind::Bang && ENV_MACROS.contains(&name.as_str()) {
            lines.insert(window[0].line);
        }
    }
    lines
}

fn scan_dag_violations(src: &str) -> BTreeSet<usize> {
    let stripped = strip_cfg_test_tokens(&tokenize(src));
    let mut lines = macro_invocation_lines(&stripped);
    record_path_hits(&path_refs(&stripped), &mut lines);
    lines
}

fn list_direct_rs_files(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap_or_else(|err| panic!("read {}: {err}", dir.display()));
    let mut files: Vec<PathBuf> = entries
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("rs"))
        .collect();
    files.sort();
    files
}

fn assert_anchor_nonempty(dir: &Path, name: &str) {
    let path = dir.join(name);
    let text =
        fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    assert!(
        !text.trim().is_empty(),
        "{} must be non-empty",
        path.display()
    );
    assert!(
        !strip_cfg_test_tokens(&tokenize(&text)).is_empty(),
        "{name} must contain production tokens"
    );
}

#[test]
fn coord_dag_kernel_stays_pure_value_isolated() {
    let root = repo_root();
    let dir = dag_dir(&root);
    assert!(dir.is_dir(), "missing DAG kernel dir {}", dir.display());
    let files = list_direct_rs_files(&dir);
    assert!(
        files.len() >= MIN_DAG_RS_FILES,
        "expected at least {MIN_DAG_RS_FILES} production .rs files in {}, found {}",
        dir.display(),
        files.len()
    );
    assert_anchor_nonempty(&dir, "types.rs");
    assert_anchor_nonempty(&dir, "mod.rs");

    let mut findings = Vec::new();
    for file in &files {
        let src =
            fs::read_to_string(file).unwrap_or_else(|err| panic!("read {}: {err}", file.display()));
        for line in scan_dag_violations(&src) {
            let rel = file.strip_prefix(&root).unwrap_or(file);
            findings.push(format!("{}:{line}", rel.display()));
        }
    }
    assert!(
        findings.is_empty(),
        "coord::dag production code must stay free of IO, time, async, DB, HTTP, \
         and downstream spawn crates:\n{}",
        findings.join("\n")
    );
}

fn assert_hits(sample: &str) {
    assert!(
        !scan_dag_violations(sample).is_empty(),
        "expected a violation in:\n{sample}"
    );
}

fn assert_clean(sample: &str) {
    let hits = scan_dag_violations(sample);
    assert!(hits.is_empty(), "unexpected hit(s) {hits:?} in:\n{sample}");
}

#[test]
fn scanner_catches_synthetic_io_and_crate_violations() {
    for sample in [
        "use std::fs;\n",
        "use std::fs::read;\n",
        "use std::{env, io};\n",
        "use std::{collections::BTreeMap, process};\n",
        "fn f() { let _ = std::net::TcpListener::bind(\"0\"); }\n",
        "fn f() { let _ = std::time::Instant::now(); }\n",
        "fn f() { tokio::spawn(async {}); }\n",
        "use tokio::runtime::Runtime;\n",
        "use spawn_postgres::Store;\n",
        "fn f() { let _ = spawn_postgres::connect(); }\n",
        "use sqlx::PgPool;\n",
        "use reqwest::Client;\n",
        "use postgres::Client;\n",
        "use spawn_host::run;\n",
        "use spawn_cas::blob;\n",
        "use spawn_cli::main;\n",
        "use spawn_jev::relay;\n",
        "const X: &str = env!(\"PATH\");\n",
        "const Y: Option<&str> = option_env!(\"PATH\");\n",
    ] {
        assert_hits(sample);
    }
}

#[test]
fn scanner_ignores_comments_strings_and_cfg_test_items() {
    let clean = r###"
        // use std::fs;
        // tokio::spawn
        /* std::env and spawn_postgres::connect inside a block */
        /* nested /* std::io::stdin */ still a comment */
        const TEXT: &str = "std::env tokio::spawn spawn_postgres::x";
        const RAW: &str = r#"std::fs::read option_env!("PATH")"#;
        const RAW_HASH: &str = r##"std::process::Command"##;
        fn allowed() {
            let _ = std::collections::BTreeMap::<u8, u8>::new();
            let _ = std::fmt::Debug::fmt;
        }
        use std::{collections::BTreeMap, fmt::Write};

        #[cfg(test)]
        mod tests {
            use std::fs;
            use std::{env, io};
            fn helper() {
                tokio::spawn(async {});
                let _ = spawn_postgres::connect();
                let _ = env!("HOME");
            }
        }

        #[cfg(test)]
        fn test_only() {
            let _ = std::process::Command::new("true");
        }

        #[cfg(test)]
        use std::time::Instant;

        #[cfg(all(unix, test))]
        mod gated {
            use std::net::TcpListener;
        }
    "###;
    assert_clean(clean);
    assert!(
        strip_cfg_test_tokens(&tokenize(clean))
            .iter()
            .any(|tok| tok.is_kw("allowed")),
        "production fn must survive test cfg removal"
    );
}
