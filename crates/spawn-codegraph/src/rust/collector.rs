//! AST visitor collecting module declarations, uses, paths, includes, and macro items.

use std::collections::BTreeMap;

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use syn::visit::{self, Visit};
use syn::{Attribute, Item, UseTree};

use super::tokens::{SpanKey, rebuilt, span_key};
use super::{
    IncludeRef, ModDecl, ModuleFacts, PathRef, UseBinding, UseEntry, UseVisibility, line_of,
};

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
    stack: Vec<ModuleFacts>,
    blocks: Vec<usize>,
    pub(super) test_depth: usize,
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
        self.blocks.last().is_none_or(|&d| d == 0)
    }

    fn declare(&mut self, ident: &syn::Ident) {
        if self.at_module_level() {
            self.current().items.insert(ident.to_string());
        }
    }

    pub(super) fn enter_module(&mut self) {
        self.current();
        self.stack.push(ModuleFacts::default());
        self.blocks.push(0);
    }

    pub(super) fn leave_module(&mut self) -> ModuleFacts {
        self.blocks.pop();
        self.stack.pop().unwrap_or_default()
    }

    pub(super) fn enter_block(&mut self) {
        self.current();
        if let Some(d) = self.blocks.last_mut() {
            *d += 1;
        }
    }

    pub(super) fn leave_block(&mut self) {
        if let Some(d) = self.blocks.last_mut() {
            *d = d.saturating_sub(1);
        }
    }

    fn claim_stripped(&mut self, key: SpanKey, empty: bool) -> Option<TokenStream> {
        let (body, claimed) = self.stripped.get_mut(&key)?;
        empty.then(|| {
            *claimed = true;
            body.clone()
        })
    }

    fn macro_tokens(&mut self, mac: &syn::Macro) -> TokenStream {
        self.claim_stripped(span_key(mac.delimiter.span().join()), mac.tokens.is_empty())
            .unwrap_or_else(|| self.restore(mac.tokens.clone()))
    }

    fn restore(&mut self, tokens: TokenStream) -> TokenStream {
        if self.stripped.is_empty() {
            return tokens;
        }
        tokens
            .into_iter()
            .map(|token| match token {
                TokenTree::Group(inner) => {
                    let stream = self
                        .claim_stripped(span_key(inner.span()), inner.stream().is_empty())
                        .unwrap_or_else(|| self.restore(inner.stream()));
                    rebuilt(&inner, stream)
                }
                other => other,
            })
            .collect()
    }

    pub(super) fn declare_mod(
        &mut self,
        header: ModHeader,
        test: bool,
        inline: Option<ModuleFacts>,
    ) {
        if self.at_module_level() {
            let test = test || self.in_test();
            self.current().mods.push(ModDecl {
                name: header.name,
                line: header.line,
                test,
                path_attr: header.path_attr,
                inline,
            });
        }
    }

    fn use_item(&mut self, item: &syn::ItemUse) {
        let mut leaves = Vec::new();
        expand_use(
            &item.tree,
            &mut Vec::new(),
            line_of(item.use_token.span),
            &mut leaves,
        );
        let (test, leading_colon, visibility) = (
            self.in_test(),
            item.leading_colon.is_some(),
            visibility_of(&item.vis),
        );
        for (segments, binding, line) in leaves {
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
            .map_or_else(|| krate.clone(), |(_, r)| ident_text(r));
        let test = self.in_test();
        self.current().uses.push(UseEntry {
            segments: vec![krate],
            binding: if name == "_" {
                UseBinding::Discard
            } else {
                UseBinding::Named(name)
            },
            visibility: visibility_of(&item.vis),
            leading_colon: true,
            line: line_of(item.ident.span()),
            test,
        });
    }

    fn include(&mut self, mac: &syn::Macro) {
        let Some(last) = mac.path.segments.last() else {
            return;
        };
        if matches!(
            last.ident.to_string().as_str(),
            "include" | "include_str" | "include_bytes"
        ) && let Some((path, from_manifest_dir)) = include_target(self.macro_tokens(mac))
        {
            let test = self.in_test();
            self.current().includes.push(IncludeRef {
                path,
                from_manifest_dir,
                line: line_of(last.ident.span()),
                test,
            });
        }
    }
}

fn visibility_of(vis: &syn::Visibility) -> UseVisibility {
    if matches!(vis, syn::Visibility::Inherited) {
        UseVisibility::Private
    } else {
        UseVisibility::Public
    }
}

impl<'ast> Visit<'ast> for Collector {
    fn visit_item(&mut self, item: &'ast Item) {
        let test = is_test_item(item_attrs(item));
        self.test_depth += usize::from(test);
        match item {
            Item::Mod(module) => {
                let inline = module.content.as_ref().map(|(_, items)| {
                    self.enter_module();
                    for inner in items {
                        self.visit_item(inner);
                    }
                    self.leave_module()
                });
                self.declare_mod(ModHeader::of(module), test, inline);
            }
            Item::Use(item_use) => self.use_item(item_use),
            Item::ExternCrate(item_extern) => self.extern_crate(item_extern),
            _ => {
                if let Some(ident) = declared_item_ident(item) {
                    self.declare(ident);
                } else if let Item::Macro(m) = item
                    && self.at_module_level()
                {
                    let names = flatten_idents(self.macro_tokens(&m.mac));
                    self.current().macro_items.extend(names);
                }
                visit::visit_item(self, item);
            }
        }
        self.test_depth -= usize::from(test);
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        let test = is_test_item(&item.attrs);
        self.test_depth += usize::from(test);
        visit::visit_impl_item_fn(self, item);
        self.test_depth -= usize::from(test);
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.enter_block();
        visit::visit_block(self, block);
        self.leave_block();
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let leading = path.leading_colon.is_some();
        if path.segments.len() == 1
            && !leading
            && let Some(seg) = path.segments.first()
        {
            let (line, test) = (line_of(seg.ident.span()), self.in_test());
            let entry = self
                .current()
                .local_refs
                .entry(ident_text(&seg.ident))
                .or_insert((line, test));
            if (entry.1 && !test) || (entry.1 == test && line < entry.0) {
                *entry = (line, test);
            }
        }
        if path.segments.len() >= 2 || leading {
            let line = path.segments.first().map_or(0, |s| line_of(s.ident.span()));
            let test = self.in_test();
            self.current().paths.push(PathRef {
                segments: path.segments.iter().map(|s| ident_text(&s.ident)).collect(),
                leading_colon: leading,
                line,
                test,
            });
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

fn declared_item_ident(item: &Item) -> Option<&syn::Ident> {
    macro_rules! match_ident {
        ($($v:ident),+ $(,)?) => {
            match item {
                Item::Fn(f) => Some(&f.sig.ident),
                Item::Macro(m) => m.ident.as_ref(),
                $(Item::$v(i) => Some(&i.ident),)+
                _ => None,
            }
        };
    }
    match_ident!(Struct, Enum, Union, Trait, TraitAlias, Const, Static, Type)
}

pub(super) fn ident_text(ident: &syn::Ident) -> String {
    let text = ident.to_string();
    text.strip_prefix("r#").map_or(text.clone(), str::to_string)
}

pub(super) fn item_attrs(item: &Item) -> &[Attribute] {
    macro_rules! match_attrs {
        ($($v:ident),+ $(,)?) => {
            match item {
                $(Item::$v(i) => &i.attrs,)+
                _ => &[],
            }
        };
    }
    match_attrs!(
        Const,
        Enum,
        ExternCrate,
        Fn,
        ForeignMod,
        Impl,
        Macro,
        Mod,
        Static,
        Struct,
        Trait,
        TraitAlias,
        Type,
        Union,
        Use
    )
}

pub(super) fn is_test_item(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path = attr.path();
        if path.is_ident("cfg") {
            let Ok(list) = attr.meta.require_list() else {
                return false;
            };
            let words = flatten_idents(list.tokens.clone());
            words.iter().any(|w| w == "test") && !words.iter().any(|w| w == "not")
        } else {
            path.segments.last().is_some_and(|s| s.ident == "test")
        }
    })
}

fn flatten_idents(tokens: TokenStream) -> Vec<String> {
    let (mut out, mut pending) = (Vec::new(), vec![tokens]);
    while let Some(stream) = pending.pop() {
        for token in stream {
            match token {
                TokenTree::Ident(i) => out.push(i.to_string()),
                TokenTree::Group(g) => pending.push(g.stream()),
                _ => {}
            }
        }
    }
    out
}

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

fn expand_use(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    line: u32,
    out: &mut Vec<(Vec<String>, UseBinding, u32)>,
) {
    match tree {
        UseTree::Path(path) => {
            prefix.push(ident_text(&path.ident));
            expand_use(&path.tree, prefix, line_of(path.ident.span()), out);
            prefix.pop();
        }
        UseTree::Name(name) => {
            let (ident, line) = (ident_text(&name.ident), line_of(name.ident.span()));
            let mut segs = prefix.clone();
            let binding = if ident == "self" {
                prefix
                    .last()
                    .cloned()
                    .map_or(UseBinding::Discard, UseBinding::Named)
            } else {
                segs.push(ident.clone());
                UseBinding::Named(ident)
            };
            out.push((segs, binding, line));
        }
        UseTree::Rename(rename) => {
            let (ident, alias) = (ident_text(&rename.ident), ident_text(&rename.rename));
            let mut segs = prefix.clone();
            if ident != "self" {
                segs.push(ident);
            }
            let binding = if alias == "_" {
                UseBinding::Discard
            } else {
                UseBinding::Named(alias)
            };
            out.push((segs, binding, line_of(rename.ident.span())));
        }
        UseTree::Glob(_) => out.push((prefix.clone(), UseBinding::Glob, line)),
        UseTree::Group(group) => group
            .items
            .iter()
            .for_each(|i| expand_use(i, prefix, line, out)),
    }
}

fn include_target(tokens: TokenStream) -> Option<(String, bool)> {
    let top: Vec<TokenTree> = tokens.into_iter().collect();
    if let [TokenTree::Literal(lit)] = top.as_slice() {
        return string_literal(lit).map(|p| (p, false));
    }
    let (mut literals, mut idents) = (Vec::new(), Vec::new());
    collect_literals(top.into_iter().collect(), &mut literals, &mut idents);
    if idents.iter().any(|i| i == "concat")
        && idents.iter().any(|i| i == "env")
        && literals.first().is_some_and(|f| f == "CARGO_MANIFEST_DIR")
    {
        let rest = literals[1..].concat();
        let rest = rest.trim_start_matches('/').to_string();
        return (!rest.is_empty()).then_some((rest, true));
    }
    None
}

fn collect_literals(tokens: TokenStream, literals: &mut Vec<String>, idents: &mut Vec<String>) {
    for token in tokens {
        match token {
            TokenTree::Literal(lit) => {
                if let Some(s) = string_literal(&lit) {
                    literals.push(s);
                }
            }
            TokenTree::Ident(i) => idents.push(i.to_string()),
            TokenTree::Group(g) => collect_literals(g.stream(), literals, idents),
            TokenTree::Punct(_) => {}
        }
    }
}

fn string_literal(literal: &proc_macro2::Literal) -> Option<String> {
    match syn::Lit::new(literal.clone()) {
        syn::Lit::Str(s) => Some(s.value()),
        _ => None,
    }
}

pub(super) fn token_mods(tokens: TokenStream, root: &mut ModuleFacts) {
    let top: Vec<TokenTree> = tokens.into_iter().collect();
    for window in top.windows(3) {
        if let [
            TokenTree::Ident(kw),
            TokenTree::Ident(name),
            TokenTree::Punct(semi),
        ] = window
            && kw == "mod"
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

pub(super) fn walk_tokens(tokens: TokenStream, test: bool, out: &mut Vec<PathRef>) {
    enum Tok {
        Ident(String, u32),
        PathSep,
        Other,
    }
    let mut pending = vec![tokens];
    while let Some(stream) = pending.pop() {
        let mut flat = Vec::new();
        let mut iter = stream.into_iter().peekable();
        while let Some(token) = iter.next() {
            match token {
                TokenTree::Ident(i) => flat.push(Tok::Ident(ident_text(&i), line_of(i.span()))),
                TokenTree::Punct(p)
                    if p.as_char() == ':'
                        && p.spacing() == Spacing::Joint
                        && matches!(iter.peek(), Some(TokenTree::Punct(n)) if n.as_char() == ':') =>
                {
                    iter.next();
                    flat.push(Tok::PathSep);
                }
                TokenTree::Group(g) => {
                    if g.delimiter() != Delimiter::None || !g.stream().is_empty() {
                        pending.push(g.stream());
                    }
                    flat.push(Tok::Other);
                }
                _ => flat.push(Tok::Other),
            }
        }
        let mut at = 0;
        while at < flat.len() {
            let leading = matches!(flat[at], Tok::PathSep)
                && matches!(flat.get(at + 1), Some(Tok::Ident(..)))
                && (at == 0 || !matches!(flat[at - 1], Tok::Ident(..)));
            let start = at + usize::from(leading);
            let Some(Tok::Ident(first, line)) = flat.get(start) else {
                at += 1;
                continue;
            };
            let (mut segments, mut next) = (vec![first.clone()], start + 1);
            while let (Some(Tok::PathSep), Some(Tok::Ident(seg, _))) =
                (flat.get(next), flat.get(next + 1))
            {
                segments.push(seg.clone());
                next += 2;
            }
            if segments.len() >= 2 || leading {
                out.push(PathRef {
                    segments,
                    leading_colon: leading,
                    line: *line,
                    test,
                });
            }
            at = next;
        }
    }
}
