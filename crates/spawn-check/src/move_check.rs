//! Native Rust token-stream pure-move verifier superseding `scripts/move-check.py`.
//!
//! Verifies that a refactor splitting one Rust source file (`base_source` ->
//! `head_source` + `added_files`) moves items cleanly without altering tokens,
//! allowing only header `use`/`mod` declarations, `#[cfg(test)]` attributes,
//! optional `pub(super)` / `pub(crate)` visibility promotion on moved items,
//! and rustfmt trailing-comma normalization.

use std::collections::BTreeSet;

use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use serde::{Deserialize, Serialize};
use syn::Item;
use syn::spanned::Spanned;

/// Non-fatal review flag emitted by [`verify_pure_move`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveFlag {
    /// File or item context.
    pub location: String,
    /// Explanation of the flagged construct.
    pub message: String,
}

/// Hard failure proving a refactor changed code beyond a pure move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveViolation {
    /// File path or comparison phase.
    pub location: String,
    /// Explanation of the discrepancy.
    pub message: String,
}

/// Outcome of verifying a pure-move refactor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveCheckReport {
    /// True iff zero violations were found.
    pub ok: bool,
    /// Violations preventing pure-move acceptance.
    pub violations: Vec<MoveViolation>,
    /// Advisory review flags (e.g. `super::` depth shift, glob re-exports).
    pub flags: Vec<MoveFlag>,
    /// Number of items verified as moved verbatim.
    pub moved_items: usize,
}

#[derive(Debug, Clone)]
enum ItemKind {
    HeaderUse,
    HeaderModDecl(String),
    InlineMod {
        name: String,
        body_tokens: Vec<String>,
    },
    MovedBody {
        tokens: Vec<String>,
        visibility_stripped: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct ParsedItem {
    label: String,
    kind: ItemKind,
    raw_tokens: Vec<String>,
    is_glob_use: bool,
    non_test_attrs: Vec<String>,
}

/// Verify that `(head_source, added_files)` is a pure token-preserving split of `base_source`.
pub fn verify_pure_move(
    base_source: &str,
    head_source: &str,
    added_files: &[(&str, &str)],
) -> MoveCheckReport {
    let mut violations = Vec::new();
    let mut flags = Vec::new();

    let Ok(base_items) = extract_items("base", base_source).map_err(|v| violations.push(v)) else {
        return MoveCheckReport {
            ok: false,
            violations,
            flags,
            moved_items: 0,
        };
    };
    let Ok(head_items) = extract_items("head", head_source).map_err(|v| violations.push(v)) else {
        return MoveCheckReport {
            ok: false,
            violations,
            flags,
            moved_items: 0,
        };
    };

    let mut added_map = Vec::with_capacity(added_files.len());
    for (path, text) in added_files {
        match extract_items(path, text) {
            Ok(items) => added_map.push((*path, items)),
            Err(v) => violations.push(v),
        }
    }
    if !violations.is_empty() {
        return MoveCheckReport {
            ok: false,
            violations,
            flags,
            moved_items: 0,
        };
    }

    let (head_kept, head_mod_decls, head_use_tokens) =
        collect_head_items(&base_items, &head_items, &mut flags);
    let base_remaining = match_head_against_base(
        &base_items,
        &head_kept,
        &head_use_tokens,
        &mut flags,
        &mut violations,
    );
    let added_body_items = flatten_added_items(&added_map, &mut flags);
    let moved_items = match_removed_base_items(
        &base_remaining,
        &head_mod_decls,
        &added_map,
        &added_body_items,
        &mut flags,
        &mut violations,
    );

    MoveCheckReport {
        ok: violations.is_empty(),
        violations,
        flags,
        moved_items,
    }
}

fn collect_head_items(
    base_items: &[ParsedItem],
    head_items: &[ParsedItem],
    flags: &mut Vec<MoveFlag>,
) -> (Vec<Vec<String>>, BTreeSet<String>, BTreeSet<Vec<String>>) {
    let base_headers: BTreeSet<&Vec<String>> = base_items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::HeaderUse | ItemKind::HeaderModDecl(_)))
        .map(|item| &item.raw_tokens)
        .collect();
    let mut head_kept = Vec::new();
    let mut head_mod_decls = BTreeSet::new();
    let mut head_use_tokens = BTreeSet::new();
    for item in head_items {
        let is_new_header = !base_headers.contains(&item.raw_tokens);
        match &item.kind {
            ItemKind::HeaderUse => {
                head_use_tokens.insert(item.raw_tokens.clone());
                if is_new_header && item.is_glob_use {
                    flags.push(MoveFlag {
                        location: "head".to_string(),
                        message: format!("glob import added: `{}`", item.label),
                    });
                }
                if is_new_header {
                    for attr in &item.non_test_attrs {
                        flags.push(MoveFlag {
                            location: "head".to_string(),
                            message: format!("attribute other than #[cfg(test)] added: {attr}"),
                        });
                    }
                }
            }
            ItemKind::HeaderModDecl(name) => {
                head_mod_decls.insert(name.clone());
                if is_new_header {
                    for attr in &item.non_test_attrs {
                        flags.push(MoveFlag {
                            location: "head".to_string(),
                            message: format!("attribute other than #[cfg(test)] added: {attr}"),
                        });
                    }
                }
            }
            ItemKind::InlineMod { .. } | ItemKind::MovedBody { .. } => {
                head_kept.push(item.raw_tokens.clone());
            }
        }
    }
    (head_kept, head_mod_decls, head_use_tokens)
}

fn match_head_against_base<'a>(
    base_items: &'a [ParsedItem],
    head_kept: &[Vec<String>],
    head_use_tokens: &BTreeSet<Vec<String>>,
    flags: &mut Vec<MoveFlag>,
    violations: &mut Vec<MoveViolation>,
) -> Vec<&'a ParsedItem> {
    let mut base_remaining = Vec::new();
    let mut used_head = vec![false; head_kept.len()];
    for b_item in base_items {
        if let Some(pos) = head_kept
            .iter()
            .enumerate()
            .position(|(i, tok)| !used_head[i] && tok == &b_item.raw_tokens)
        {
            used_head[pos] = true;
            continue;
        }
        match &b_item.kind {
            ItemKind::HeaderUse => {
                if !head_use_tokens.contains(&b_item.raw_tokens) {
                    flags.push(MoveFlag {
                        location: "head".to_string(),
                        message: format!("import removed: {}", b_item.label),
                    });
                }
            }
            ItemKind::HeaderModDecl(name) => {
                violations.push(MoveViolation {
                    location: "head".to_string(),
                    message: format!("existing `mod {name};` declaration disappeared from source"),
                });
            }
            ItemKind::InlineMod { .. } | ItemKind::MovedBody { .. } => {
                base_remaining.push(b_item);
            }
        }
    }
    for (i, used) in used_head.iter().enumerate() {
        if !used {
            let preview = head_kept[i]
                .iter()
                .take(6)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            violations.push(MoveViolation {
                location: "head".to_string(),
                message: format!("head added what is not mod/use: `{preview}`"),
            });
        }
    }
    base_remaining
}

fn flatten_added_items<'a>(
    added_map: &'a [(&'a str, Vec<ParsedItem>)],
    flags: &mut Vec<MoveFlag>,
) -> Vec<(&'a str, &'a ParsedItem)> {
    let mut added_body_items = Vec::new();
    for (path, items) in added_map {
        for item in items {
            match &item.kind {
                ItemKind::HeaderUse | ItemKind::HeaderModDecl(_) => {
                    if item.is_glob_use {
                        flags.push(MoveFlag {
                            location: (*path).to_string(),
                            message: format!("glob import added in moved file: `{}`", item.label),
                        });
                    }
                    for attr in &item.non_test_attrs {
                        flags.push(MoveFlag {
                            location: (*path).to_string(),
                            message: format!("attribute other than #[cfg(test)] added: {attr}"),
                        });
                    }
                }
                ItemKind::InlineMod { .. } | ItemKind::MovedBody { .. } => {
                    added_body_items.push((*path, item));
                }
            }
        }
    }
    added_body_items
}

fn match_removed_base_items(
    base_remaining: &[&ParsedItem],
    head_mod_decls: &BTreeSet<String>,
    added_map: &[(&str, Vec<ParsedItem>)],
    added_body_items: &[(&str, &ParsedItem)],
    flags: &mut Vec<MoveFlag>,
    violations: &mut Vec<MoveViolation>,
) -> usize {
    let mut matched_added = vec![false; added_body_items.len()];
    let mut moved_items = 0usize;

    for base_item in base_remaining {
        match &base_item.kind {
            ItemKind::InlineMod { name, body_tokens } => {
                if match_inline_mod(
                    name,
                    body_tokens,
                    head_mod_decls,
                    added_map,
                    added_body_items,
                    &mut matched_added,
                    violations,
                ) {
                    moved_items += 1;
                }
            }
            ItemKind::MovedBody {
                tokens,
                visibility_stripped,
            } => {
                if match_moved_body(
                    &base_item.label,
                    tokens,
                    visibility_stripped,
                    added_body_items,
                    &mut matched_added,
                    flags,
                    violations,
                ) {
                    moved_items += 1;
                }
            }
            ItemKind::HeaderUse | ItemKind::HeaderModDecl(_) => {}
        }
    }

    for (idx, used) in matched_added.iter().enumerate() {
        if !used {
            let (path, item) = added_body_items[idx];
            violations.push(MoveViolation {
                location: path.to_string(),
                message: format!("added item `{}` not moved from source", item.label),
            });
        }
    }
    moved_items
}

fn match_inline_mod(
    name: &str,
    body_tokens: &[String],
    head_mod_decls: &BTreeSet<String>,
    added_map: &[(&str, Vec<ParsedItem>)],
    added_body_items: &[(&str, &ParsedItem)],
    matched_added: &mut [bool],
    violations: &mut Vec<MoveViolation>,
) -> bool {
    if !head_mod_decls.contains(name) {
        violations.push(MoveViolation {
            location: "head".to_string(),
            message: format!("inline `mod {name}` removed without adding `mod {name};` to source"),
        });
        return false;
    }
    let expected_file_suffix = format!("{name}.rs");
    let expected_mod_suffix = format!("{name}/mod.rs");
    let Some((target_path, target_items)) = added_map.iter().find(|(path, _)| {
        path.ends_with(&expected_file_suffix) || path.ends_with(&expected_mod_suffix)
    }) else {
        violations.push(MoveViolation {
            location: format!("{name}.rs"),
            message: format!("missing added module file for moved `mod {name}`"),
        });
        return false;
    };
    let mut combined_target_tokens = Vec::new();
    for t_item in target_items {
        if !matches!(
            t_item.kind,
            ItemKind::HeaderUse | ItemKind::HeaderModDecl(_)
        ) {
            combined_target_tokens.extend(t_item.raw_tokens.iter().cloned());
        }
    }
    if combined_target_tokens == body_tokens {
        for (idx, (path, _)) in added_body_items.iter().enumerate() {
            if path == target_path {
                matched_added[idx] = true;
            }
        }
        true
    } else {
        violations.push(MoveViolation {
            location: (*target_path).to_string(),
            message: format!("tokens of moved `mod {name}` do not match original inline module"),
        });
        false
    }
}

fn match_moved_body(
    label: &str,
    tokens: &[String],
    visibility_stripped: &[String],
    added_body_items: &[(&str, &ParsedItem)],
    matched_added: &mut [bool],
    flags: &mut Vec<MoveFlag>,
    violations: &mut Vec<MoveViolation>,
) -> bool {
    let found = added_body_items
        .iter()
        .enumerate()
        .position(|(idx, (_, cand))| {
            if matched_added[idx] {
                return false;
            }
            if cand.raw_tokens == tokens {
                return true;
            }
            matches!(
                &cand.kind,
                ItemKind::MovedBody {
                    visibility_stripped: cand_stripped,
                    ..
                } if cand_stripped == visibility_stripped
            )
        });
    if let Some(idx) = found {
        matched_added[idx] = true;
        if tokens.iter().any(|t| t == "super" || t == "self") {
            flags.push(MoveFlag {
                location: added_body_items[idx].0.to_string(),
                message: format!(
                    "moved item `{label}` contains `super::` or `self::`; verify module depth"
                ),
            });
        }
        true
    } else {
        violations.push(MoveViolation {
            location: "base".to_string(),
            message: format!("removed item `{label}` not found verbatim in any added file"),
        });
        false
    }
}

fn extract_items(location: &str, source: &str) -> Result<Vec<ParsedItem>, MoveViolation> {
    let file = syn::parse_file(source).map_err(|err| MoveViolation {
        location: location.to_string(),
        message: format!("parse error: {err}"),
    })?;
    let mut items = Vec::with_capacity(file.items.len());
    for item in file.items {
        items.push(classify_item(source, item));
    }
    Ok(items)
}

fn classify_item(source: &str, item: Item) -> ParsedItem {
    let raw_tokens = normalize_item_tokens(source, &item);
    match item {
        Item::Use(item_use) => {
            let is_glob = item_use_has_glob(&item_use.tree);
            let non_test_attrs = collect_non_test_attrs(source, &item_use.attrs);
            let label = item_use_summary(source, &item_use);
            ParsedItem {
                label,
                kind: ItemKind::HeaderUse,
                raw_tokens,
                is_glob_use: is_glob,
                non_test_attrs,
            }
        }
        Item::Mod(item_mod) => {
            let name = item_mod.ident.to_string();
            let non_test_attrs = collect_non_test_attrs(source, &item_mod.attrs);
            if let Some((_, content)) = item_mod.content {
                let mut body_tokens = Vec::new();
                for sub in content {
                    if !matches!(sub, Item::Use(_) | Item::Mod(_)) {
                        body_tokens.extend(normalize_item_tokens(source, &sub));
                    } else if let Item::Mod(ref sub_mod) = sub
                        && sub_mod.content.is_some()
                    {
                        body_tokens.extend(normalize_item_tokens(source, &sub));
                    }
                }
                ParsedItem {
                    label: format!("mod {name}"),
                    kind: ItemKind::InlineMod { name, body_tokens },
                    raw_tokens,
                    is_glob_use: false,
                    non_test_attrs,
                }
            } else {
                ParsedItem {
                    label: format!("mod {name};"),
                    kind: ItemKind::HeaderModDecl(name),
                    raw_tokens,
                    is_glob_use: false,
                    non_test_attrs,
                }
            }
        }
        other => {
            let label = item_label(&other);
            let stripped = strip_promoted_visibility_tokens(&raw_tokens);
            ParsedItem {
                label,
                kind: ItemKind::MovedBody {
                    tokens: raw_tokens.clone(),
                    visibility_stripped: stripped,
                },
                raw_tokens,
                is_glob_use: false,
                non_test_attrs: Vec::new(),
            }
        }
    }
}

fn strip_promoted_visibility_tokens(tokens: &[String]) -> Vec<String> {
    // Skip any leading outer attributes `# [ ... ]` before checking for `pub(super)` / `pub(crate)`.
    let mut idx = 0usize;
    while idx + 1 < tokens.len() && tokens[idx] == "#" && tokens[idx + 1] == "[" {
        idx += 2;
        let mut depth = 1usize;
        while idx < tokens.len() && depth > 0 {
            if tokens[idx] == "[" {
                depth += 1;
            } else if tokens[idx] == "]" {
                depth -= 1;
            }
            idx += 1;
        }
    }
    if idx + 3 < tokens.len()
        && tokens[idx] == "pub"
        && tokens[idx + 1] == "("
        && (tokens[idx + 2] == "super" || tokens[idx + 2] == "crate")
        && tokens[idx + 3] == ")"
    {
        let mut out = Vec::with_capacity(tokens.len() - 4);
        out.extend_from_slice(&tokens[..idx]);
        out.extend_from_slice(&tokens[idx + 4..]);
        return out;
    }
    tokens.to_vec()
}

fn item_use_has_glob(tree: &syn::UseTree) -> bool {
    match tree {
        syn::UseTree::Glob(_) => true,
        syn::UseTree::Path(p) => item_use_has_glob(&p.tree),
        syn::UseTree::Group(g) => g.items.iter().any(item_use_has_glob),
        _ => false,
    }
}

fn collect_non_test_attrs(source: &str, attrs: &[syn::Attribute]) -> Vec<String> {
    let mut out = Vec::new();
    for attr in attrs {
        if attr.path().is_ident("doc") {
            continue;
        }
        let is_cfg_test = attr.path().is_ident("cfg")
            && matches!(&attr.meta, syn::Meta::List(list) if list.tokens.to_string().trim() == "test");
        if !is_cfg_test {
            let rendered = crate::slice_span(source, attr.span()).map_or_else(
                || "#[...]".to_string(),
                |s| s.split_whitespace().collect::<Vec<_>>().join(" "),
            );
            out.push(rendered);
        }
    }
    out
}

fn item_use_summary(source: &str, item: &syn::ItemUse) -> String {
    crate::slice_span(source, item.span()).map_or_else(
        || "use ...".to_string(),
        |s| s.split_whitespace().collect::<Vec<_>>().join(" "),
    )
}

fn item_label(item: &Item) -> String {
    match item {
        Item::Const(i) => format!("const {}", i.ident),
        Item::Enum(i) => format!("enum {}", i.ident),
        Item::Fn(i) => format!("fn {}", i.sig.ident),
        Item::Impl(_) => "impl".to_string(),
        Item::Macro(i) => i
            .ident
            .as_ref()
            .map_or_else(|| "macro!".to_string(), |id| format!("macro {id}")),
        Item::Static(i) => format!("static {}", i.ident),
        Item::Struct(i) => format!("struct {}", i.ident),
        Item::Trait(i) => format!("trait {}", i.ident),
        Item::Type(i) => format!("type {}", i.ident),
        _ => "item".to_string(),
    }
}

fn normalize_item_tokens(source: &str, item: &Item) -> Vec<String> {
    let Some(ts) = crate::tokenize_span(source, item.span()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    flatten_normalized(&ts, false, false, &mut out);
    if let Some(slice) = crate::slice_span(source, item.span()) {
        out.extend(extract_non_doc_comments(slice));
    }
    out
}

fn is_single_expr_closure_block(inner: &[TokenTree]) -> bool {
    !inner.iter().any(|tt| {
        matches!(tt, TokenTree::Punct(p) if p.as_char() == ';')
            || matches!(tt, TokenTree::Ident(id) if id == "let")
    })
}

fn flatten_normalized(
    stream: &TokenStream,
    preceding_is_call_head: bool,
    preceding_is_pipe: bool,
    out: &mut Vec<String>,
) {
    let trees: Vec<TokenTree> = stream.clone().into_iter().collect();
    let mut prev_call_head = preceding_is_call_head;
    let mut prev_pipe = preceding_is_pipe;
    for tt in &trees {
        match tt {
            TokenTree::Group(group) => {
                let inner: Vec<TokenTree> = group.stream().into_iter().collect();
                let strip_closure_braces = group.delimiter() == Delimiter::Brace
                    && prev_pipe
                    && is_single_expr_closure_block(&inner);
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ("(", ")"),
                    Delimiter::Brace if !strip_closure_braces => ("{", "}"),
                    Delimiter::Bracket => ("[", "]"),
                    Delimiter::Brace | Delimiter::None => ("", ""),
                };
                if !open.is_empty() {
                    out.push(open.to_string());
                }
                let drop_trailing_comma = match group.delimiter() {
                    Delimiter::Brace | Delimiter::Bracket => true,
                    Delimiter::Parenthesis => prev_call_head || top_level_commas(&inner) >= 2,
                    Delimiter::None => false,
                };
                let mut inner_out = Vec::new();
                flatten_normalized(&group.stream(), false, false, &mut inner_out);
                if drop_trailing_comma && inner_out.last().is_some_and(|tok| tok == ",") {
                    inner_out.pop();
                }
                out.extend(inner_out);
                if !close.is_empty() {
                    out.push(close.to_string());
                }
                prev_call_head = false;
                prev_pipe = false;
            }
            TokenTree::Punct(p) => {
                let ch = p.as_char();
                out.push(ch.to_string());
                prev_call_head = ch == '!';
                prev_pipe = ch == '|';
            }
            TokenTree::Ident(id) => {
                out.push(id.to_string());
                prev_call_head = true;
                prev_pipe = false;
            }
            TokenTree::Literal(lit) => {
                let _: Span = lit.span();
                out.push(lit.to_string());
                prev_call_head = false;
                prev_pipe = false;
            }
        }
    }
}

fn top_level_commas(trees: &[TokenTree]) -> usize {
    trees
        .iter()
        .filter(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ','))
        .count()
}

fn extract_non_doc_comments(source: &str) -> Vec<String> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if let Some(next_idx) = skip_string_or_char(source, bytes, idx) {
            idx = next_idx;
            continue;
        }
        if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
            let end = bytes[idx + 2..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |off| idx + 2 + off);
            let comment = source[idx..end].trim_end();
            if !comment.starts_with("///") && !comment.starts_with("//!") {
                out.push(format!("COMMENT:{comment}"));
            }
            idx = end;
        } else if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'*' {
            let end = find_block_comment_end(bytes, idx + 2);
            let inner = source[idx..end]
                .lines()
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            if !inner.starts_with("/**") && !inner.starts_with("/*!") {
                out.push(format!("COMMENT:{inner}"));
            }
            idx = end;
        } else {
            idx += 1;
        }
    }
    out
}

fn skip_string_or_char(source: &str, bytes: &[u8], idx: usize) -> Option<usize> {
    if (bytes[idx] == b'r' || (bytes[idx] == b'b' && bytes.get(idx + 1) == Some(&b'r')))
        && let Some(end) = skip_raw_string(bytes, idx)
    {
        return Some(end);
    }
    if bytes[idx] == b'"' {
        return Some(skip_quoted(bytes, idx + 1, b'"'));
    }
    if bytes[idx] == b'\'' {
        // Distinguish char literal from lifetime (`'a` / `'static`).
        let mut cursor = idx + 1;
        if cursor < bytes.len() && bytes[cursor] == b'\\' {
            cursor += 2;
            while cursor < bytes.len() && bytes[cursor] != b'\'' && bytes[cursor] != b'\n' {
                cursor += 1;
            }
            if bytes.get(cursor) == Some(&b'\'') {
                return Some(cursor + 1);
            }
        } else if let Some(ch) = source[cursor..].chars().next()
            && ch != '\n'
        {
            let after_ch = cursor + ch.len_utf8();
            if bytes.get(after_ch) == Some(&b'\'') {
                return Some(after_ch + 1);
            }
        }
    }
    None
}

fn skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut cursor = if bytes[start] == b'b' {
        start + 1
    } else {
        start
    };
    if bytes.get(cursor) != Some(&b'r') {
        return None;
    }
    cursor += 1;
    let mut hashes = 0usize;
    while bytes.get(cursor) == Some(&b'#') {
        hashes += 1;
        cursor += 1;
    }
    if bytes.get(cursor) != Some(&b'"') {
        return None;
    }
    cursor += 1;
    while cursor < bytes.len() {
        if bytes[cursor] == b'"' {
            let rest = &bytes[cursor + 1..];
            if rest.len() >= hashes && rest[..hashes].iter().all(|&b| b == b'#') {
                return Some(cursor + 1 + hashes);
            }
        }
        cursor += 1;
    }
    Some(bytes.len())
}

fn skip_quoted(bytes: &[u8], mut cursor: usize, quote: u8) -> usize {
    while cursor < bytes.len() {
        if bytes[cursor] == b'\\' {
            cursor = (cursor + 2).min(bytes.len());
        } else if bytes[cursor] == quote {
            return cursor + 1;
        } else {
            cursor += 1;
        }
    }
    bytes.len()
}

fn find_block_comment_end(bytes: &[u8], mut cursor: usize) -> usize {
    let mut depth = 1usize;
    while cursor + 1 < bytes.len() && depth > 0 {
        if bytes[cursor] == b'/' && bytes[cursor + 1] == b'*' {
            depth += 1;
            cursor += 2;
        } else if bytes[cursor] == b'*' && bytes[cursor + 1] == b'/' {
            depth -= 1;
            cursor += 2;
        } else {
            cursor += 1;
        }
    }
    if depth > 0 { bytes.len() } else { cursor }
}
