//! The collector: turns what `syn` visits into the facts of the module being
//! read, including the macro bodies the reader emptied out of it.

use std::collections::BTreeMap;

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::{Attribute, Item, UseTree};

use super::tokens::{SpanKey, span_key};
use super::{
    IncludeRef, ModDecl, ModuleFacts, PathRef, UseBinding, UseEntry, UseVisibility, line_of,
};

/// What a `mod name` item says besides its body.
pub(super) struct ModHeader {
    name: String,
    line: u32,
    path_attr: Option<String>,
}

impl ModHeader {
    pub(super) fn of(item: &syn::ItemMod) -> Self {
        Self {
            name: ident_text(&item.ident),
            line: line_of(item.ident.span()),
            path_attr: item.attrs.iter().find_map(path_attribute),
        }
    }
}

#[derive(Default)]
pub(super) struct Collector {
    /// The module being read and its enclosing inline modules.
    stack: Vec<ModuleFacts>,
    /// Nesting of blocks inside the current module: items in a block are
    /// local, not the module's.
    blocks: Vec<usize>,
    pub(super) test_depth: usize,
    /// The macro bodies emptied out of what `syn` is reading now, by span,
    /// each with whether a macro claimed it (see `Reader::parse_with`).
    pub(super) stripped: BTreeMap<SpanKey, (TokenStream, bool)>,
}

impl Collector {
    pub(super) fn current(&mut self) -> &mut ModuleFacts {
        if self.stack.is_empty() {
            self.stack.push(ModuleFacts::default());
            self.blocks.push(0);
        }
        self.stack.last_mut().expect("a module")
    }

    pub(super) fn finish(mut self) -> ModuleFacts {
        self.current();
        self.stack.pop().unwrap_or_default()
    }

    pub(super) fn in_test(&self) -> bool {
        self.test_depth > 0
    }

    pub(super) fn at_module_level(&self) -> bool {
        self.blocks.last().is_none_or(|depth| *depth == 0)
    }

    fn declare(&mut self, ident: &syn::Ident) {
        if self.at_module_level() {
            let name = ident.to_string();
            self.current().items.insert(name);
        }
    }

    fn module(&mut self, item: &syn::ItemMod, test: bool) {
        let inline = item.content.as_ref().map(|(_, items)| {
            self.enter_module();
            for inner in items {
                self.visit_item(inner);
            }
            self.leave_module()
        });
        self.declare_module(item, test, inline);
    }

    /// Start reading an inline module's body.
    pub(super) fn enter_module(&mut self) {
        self.current();
        self.stack.push(ModuleFacts::default());
        self.blocks.push(0);
    }

    /// Finish reading an inline module's body: its facts.
    pub(super) fn leave_module(&mut self) -> ModuleFacts {
        self.blocks.pop();
        self.stack.pop().unwrap_or_default()
    }

    /// Code nested in a block from here: its items are local.
    pub(super) fn enter_block(&mut self) {
        self.current();
        if let Some(depth) = self.blocks.last_mut() {
            *depth += 1;
        }
    }

    pub(super) fn leave_block(&mut self) {
        if let Some(depth) = self.blocks.last_mut() {
            *depth = depth.saturating_sub(1);
        }
    }

    /// A macro call's body: the original tokens when `syn` was handed it
    /// emptied.
    fn macro_tokens(&mut self, mac: &syn::Macro) -> TokenStream {
        let key = span_key(mac.delimiter.span().join());
        match self.stripped.get_mut(&key) {
            Some((body, claimed)) if mac.tokens.is_empty() => {
                *claimed = true;
                body.clone()
            }
            _ => self.restore(mac.tokens.clone()),
        }
    }

    /// `tokens` (a macro body `syn` was handed in full, as `try!(…)`'s)
    /// with each macro body emptied inside it put back, and claimed.
    fn restore(&mut self, tokens: TokenStream) -> TokenStream {
        if self.stripped.is_empty() {
            return tokens;
        }
        tokens
            .into_iter()
            .map(|token| match token {
                TokenTree::Group(inner) => {
                    let stream = match self.stripped.get_mut(&span_key(inner.span())) {
                        Some((body, claimed)) if inner.stream().is_empty() => {
                            *claimed = true;
                            body.clone()
                        }
                        _ => self.restore(inner.stream()),
                    };
                    let mut restored = proc_macro2::Group::new(inner.delimiter(), stream);
                    restored.set_span(inner.span());
                    TokenTree::Group(restored)
                }
                other => other,
            })
            .collect()
    }

    /// Record `mod name` (with its inline body's facts, if any) in the
    /// current module.
    fn declare_module(&mut self, item: &syn::ItemMod, test: bool, inline: Option<ModuleFacts>) {
        self.declare_mod(ModHeader::of(item), test, inline);
    }

    pub(super) fn declare_mod(
        &mut self,
        header: ModHeader,
        test: bool,
        inline: Option<ModuleFacts>,
    ) {
        let ModHeader {
            name,
            line,
            path_attr,
        } = header;
        if self.at_module_level() {
            let test = test || self.in_test();
            self.current().mods.push(ModDecl {
                name,
                line,
                test,
                path_attr,
                inline,
            });
        }
    }

    fn use_item(&mut self, item: &syn::ItemUse) {
        let public = !matches!(item.vis, syn::Visibility::Inherited);
        let mut leaves = Vec::new();
        expand_use(
            &item.tree,
            &mut Vec::new(),
            line_of(item.use_token.span),
            &mut leaves,
        );
        let test = self.in_test();
        let leading_colon = item.leading_colon.is_some();
        let visibility = if public {
            UseVisibility::Public
        } else {
            UseVisibility::Private
        };
        for (segments, name, glob, line) in leaves {
            let binding = if glob {
                UseBinding::Glob
            } else if let Some(name) = name {
                UseBinding::Named(name)
            } else {
                UseBinding::Discard
            };
            self.current().uses.push(UseEntry {
                segments,
                binding,
                visibility,
                leading_colon,
                line,
                test,
            });
        }
    }

    fn extern_crate(&mut self, item: &syn::ItemExternCrate) {
        let krate = ident_text(&item.ident);
        if krate == "self" {
            return;
        }
        let name = item
            .rename
            .as_ref()
            .map_or_else(|| krate.clone(), |(_, rename)| ident_text(rename));
        let entry = UseEntry {
            segments: vec![krate],
            binding: if name == "_" {
                UseBinding::Discard
            } else {
                UseBinding::Named(name)
            },
            visibility: if matches!(item.vis, syn::Visibility::Inherited) {
                UseVisibility::Private
            } else {
                UseVisibility::Public
            },
            leading_colon: true,
            line: line_of(item.ident.span()),
            test: self.in_test(),
        };
        self.current().uses.push(entry);
    }

    fn include(&mut self, mac: &syn::Macro) {
        let Some(last) = mac.path.segments.last() else {
            return;
        };
        let name = last.ident.to_string();
        if !matches!(name.as_str(), "include" | "include_str" | "include_bytes") {
            return;
        }
        let line = line_of(last.ident.span());
        if let Some((path, from_manifest_dir)) = include_target(self.macro_tokens(mac)) {
            let test = self.in_test();
            self.current().includes.push(IncludeRef {
                path,
                from_manifest_dir,
                line,
                test,
            });
        }
    }
}

impl<'ast> Visit<'ast> for Collector {
    fn visit_item(&mut self, item: &'ast Item) {
        let test = is_test_item(item_attrs(item));
        if test {
            self.test_depth += 1;
        }
        match item {
            Item::Mod(module) => self.module(module, test),
            Item::Use(item_use) => self.use_item(item_use),
            Item::ExternCrate(item_extern) => self.extern_crate(item_extern),
            _ => {
                match item {
                    Item::Fn(f) => self.declare(&f.sig.ident),
                    Item::Struct(s) => self.declare(&s.ident),
                    Item::Enum(e) => self.declare(&e.ident),
                    Item::Union(u) => self.declare(&u.ident),
                    Item::Trait(t) => self.declare(&t.ident),
                    Item::TraitAlias(t) => self.declare(&t.ident),
                    Item::Const(c) => self.declare(&c.ident),
                    Item::Static(s) => self.declare(&s.ident),
                    Item::Type(t) => self.declare(&t.ident),
                    Item::Macro(m) => {
                        if let Some(ident) = &m.ident {
                            self.declare(ident);
                        } else if self.at_module_level() {
                            let names = flatten_idents(self.macro_tokens(&m.mac));
                            self.current().macro_items.extend(names);
                        }
                    }
                    _ => {}
                }
                visit::visit_item(self, item);
            }
        }
        if test {
            self.test_depth -= 1;
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        let test = is_test_item(&item.attrs);
        if test {
            self.test_depth += 1;
        }
        visit::visit_impl_item_fn(self, item);
        if test {
            self.test_depth -= 1;
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        // The module first: a block read before anything else in a file
        // must not find the depth pushed under it during the visit.
        self.current();
        if let Some(depth) = self.blocks.last_mut() {
            *depth += 1;
        }
        visit::visit_block(self, block);
        if let Some(depth) = self.blocks.last_mut() {
            *depth = depth.saturating_sub(1);
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if let (1, false, Some(segment)) = (
            path.segments.len(),
            path.leading_colon.is_some(),
            path.segments.first(),
        ) {
            let line = line_of(segment.ident.span());
            let test = self.in_test();
            // The first line, a production use preferred: independent of
            // the order the reader visits the file's parts in.
            let entry = self
                .current()
                .local_refs
                .entry(ident_text(&segment.ident))
                .or_insert((line, test));
            if (entry.1 && !test) || (entry.1 == test && line < entry.0) {
                *entry = (line, test);
            }
        }
        if path.segments.len() >= 2 || path.leading_colon.is_some() {
            let line = path
                .segments
                .first()
                .map_or(0, |segment| line_of(segment.ident.span()));
            let entry = PathRef {
                segments: path
                    .segments
                    .iter()
                    .map(|segment| ident_text(&segment.ident))
                    .collect(),
                leading_colon: path.leading_colon.is_some(),
                line,
                test: self.in_test(),
            };
            self.current().paths.push(entry);
        }
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        visit::visit_macro(self, mac);
        self.include(mac);
        let test = self.in_test();
        let mut found = Vec::new();
        walk_tokens(self.macro_tokens(mac), test, &mut found);
        self.current().paths.extend(found);
    }
}

/// An identifier without its raw `r#` prefix.
pub(super) fn ident_text(ident: &syn::Ident) -> String {
    let text = ident.to_string();
    text.strip_prefix("r#").map_or(text.clone(), str::to_string)
}

pub(super) fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

/// `#[cfg(test)]` (not under `not(...)`), or a test function attribute
/// (`#[test]`, `#[tokio::test]`).
pub(super) fn is_test_item(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path = attr.path();
        if path.is_ident("cfg") {
            let Ok(list) = attr.meta.require_list() else {
                return false;
            };
            let words: Vec<String> = flatten_idents(list.tokens.clone());
            words.iter().any(|word| word == "test") && !words.iter().any(|word| word == "not")
        } else {
            path.segments
                .last()
                .is_some_and(|segment| segment.ident == "test")
        }
    })
}

/// Every identifier in a token stream, groups included. Iterative.
fn flatten_idents(tokens: TokenStream) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = vec![tokens];
    while let Some(stream) = pending.pop() {
        for token in stream {
            match token {
                TokenTree::Ident(ident) => out.push(ident.to_string()),
                TokenTree::Group(group) => pending.push(group.stream()),
                _ => {}
            }
        }
    }
    out
}

/// `#[path = "..."]`.
fn path_attribute(attr: &Attribute) -> Option<String> {
    if !attr.path().is_ident("path") {
        return None;
    }
    let syn::Meta::NameValue(pair) = &attr.meta else {
        return None;
    };
    match &pair.value {
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(text),
            ..
        }) => Some(text.value()),
        _ => None,
    }
}

/// Expand a `use` tree into `(segments, name, glob, line)` leaves.
fn expand_use(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    line: u32,
    out: &mut Vec<(Vec<String>, Option<String>, bool, u32)>,
) {
    match tree {
        UseTree::Path(path) => {
            prefix.push(ident_text(&path.ident));
            expand_use(&path.tree, prefix, line_of(path.ident.span()), out);
            prefix.pop();
        }
        UseTree::Name(name) => {
            let ident = ident_text(&name.ident);
            let line = line_of(name.ident.span());
            if ident == "self" {
                out.push((prefix.clone(), prefix.last().cloned(), false, line));
            } else {
                let mut segments = prefix.clone();
                segments.push(ident.clone());
                out.push((segments, Some(ident), false, line));
            }
        }
        UseTree::Rename(rename) => {
            let ident = ident_text(&rename.ident);
            let alias = ident_text(&rename.rename);
            let mut segments = prefix.clone();
            if ident != "self" {
                segments.push(ident);
            }
            let name = (alias != "_").then_some(alias);
            out.push((segments, name, false, line_of(rename.ident.span())));
        }
        UseTree::Glob(_) => out.push((prefix.clone(), None, true, line)),
        UseTree::Group(group) => {
            for item in &group.items {
                expand_use(item, prefix, line, out);
            }
        }
    }
}

/// The path of `include*!(...)`: a single string literal (relative to the
/// file), or `concat!(env!("CARGO_MANIFEST_DIR"), "...")` (relative to the
/// package root).
fn include_target(tokens: TokenStream) -> Option<(String, bool)> {
    let top: Vec<TokenTree> = tokens.into_iter().collect();
    if let [TokenTree::Literal(literal)] = top.as_slice() {
        return string_literal(literal).map(|path| (path, false));
    }
    let mut literals = Vec::new();
    let mut idents = Vec::new();
    collect_literals(top.into_iter().collect(), &mut literals, &mut idents);
    if idents.iter().any(|ident| ident == "concat")
        && idents.iter().any(|ident| ident == "env")
        && literals
            .first()
            .is_some_and(|first| first == "CARGO_MANIFEST_DIR")
    {
        let rest: String = literals[1..].concat();
        let rest = rest.trim_start_matches('/').to_string();
        return (!rest.is_empty()).then_some((rest, true));
    }
    None
}

fn collect_literals(tokens: TokenStream, literals: &mut Vec<String>, idents: &mut Vec<String>) {
    for token in tokens {
        match token {
            TokenTree::Literal(literal) => {
                if let Some(text) = string_literal(&literal) {
                    literals.push(text);
                }
            }
            TokenTree::Ident(ident) => idents.push(ident.to_string()),
            TokenTree::Group(group) => collect_literals(group.stream(), literals, idents),
            TokenTree::Punct(_) => {}
        }
    }
}

fn string_literal(literal: &proc_macro2::Literal) -> Option<String> {
    match syn::Lit::new(literal.clone()) {
        syn::Lit::Str(text) => Some(text.value()),
        _ => None,
    }
}

/// The `mod name;` items of a token stream (the fallback for a file `syn`
/// refuses), at the top level only.
pub(super) fn token_mods(tokens: TokenStream, root: &mut ModuleFacts) {
    let top: Vec<TokenTree> = tokens.into_iter().collect();
    for window in top.windows(3) {
        if let [
            TokenTree::Ident(keyword),
            TokenTree::Ident(name),
            TokenTree::Punct(semi),
        ] = window
            && keyword == "mod"
            && semi.as_char() == ';'
        {
            root.mods.push(ModDecl {
                name: name.to_string(),
                line: line_of(name.span()),
                test: false,
                path_attr: None,
                inline: None,
            });
        }
    }
}

/// Every `ident (:: ident)+` sequence (and `:: ident ...`) in a token
/// stream and in each of its groups (iteratively, with a stack of groups).
/// A walk over lexed tokens: text inside string literals and comments is
/// never seen.
pub(super) fn walk_tokens(tokens: TokenStream, test: bool, out: &mut Vec<PathRef>) {
    let mut pending = vec![tokens];
    while let Some(stream) = pending.pop() {
        walk_level(stream, test, out, &mut pending);
    }
}

/// The paths of one level of a token stream; its groups go to `pending`.
fn walk_level(
    tokens: TokenStream,
    test: bool,
    out: &mut Vec<PathRef>,
    pending: &mut Vec<TokenStream>,
) {
    enum Tok {
        Ident(String, u32),
        PathSep,
        Other,
    }
    let mut flat: Vec<Tok> = Vec::new();
    let mut iter = tokens.into_iter().peekable();
    while let Some(token) = iter.next() {
        match token {
            TokenTree::Ident(ident) => {
                flat.push(Tok::Ident(ident_text(&ident), line_of(ident.span())));
            }
            TokenTree::Punct(punct)
                if punct.as_char() == ':' && punct.spacing() == Spacing::Joint =>
            {
                if matches!(iter.peek(), Some(TokenTree::Punct(next)) if next.as_char() == ':') {
                    iter.next();
                    flat.push(Tok::PathSep);
                } else {
                    flat.push(Tok::Other);
                }
            }
            TokenTree::Group(group) => {
                if group.delimiter() != Delimiter::None || !group.stream().is_empty() {
                    pending.push(group.stream());
                }
                flat.push(Tok::Other);
            }
            _ => flat.push(Tok::Other),
        }
    }
    let mut at = 0;
    while at < flat.len() {
        let leading_colon = matches!(flat[at], Tok::PathSep)
            && matches!(flat.get(at + 1), Some(Tok::Ident(..)))
            && (at == 0 || !matches!(flat[at - 1], Tok::Ident(..)));
        let start = if leading_colon { at + 1 } else { at };
        let Some(Tok::Ident(first, line)) = flat.get(start) else {
            at += 1;
            continue;
        };
        let mut segments = vec![first.clone()];
        let mut next = start + 1;
        while let (Some(Tok::PathSep), Some(Tok::Ident(segment, _))) =
            (flat.get(next), flat.get(next + 1))
        {
            segments.push(segment.clone());
            next += 2;
        }
        if segments.len() >= 2 || leading_colon {
            out.push(PathRef {
                segments,
                leading_colon,
                line: *line,
                test,
            });
        }
        at = next;
    }
}
