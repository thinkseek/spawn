//! Budget-bounded `syn` unit reader with hierarchical hollowing and token-walk fallback.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use syn::Item;
use syn::visit::Visit;

use super::collector::{
    Collector, ModHeader, ident_text, is_test_item, item_attrs, token_mods, walk_tokens,
};
use super::tokens::{
    Body, HOLDER, Kind, SEGMENT_KEYWORDS, attribute_holder, attributes_unvisited, budget, group,
    hollow_braces, hollow_lists, ident, ident_is, item_kind, leading_attributes,
    movable_attributes, predicates_holder, punct_alone, punct_is, rebuilt, segment_cut, split,
    stream_of, strip_macro_bodies, wrapped,
};
use super::{MAX_SYN_TOKENS, WRAPPER_TOKENS};

#[derive(Default)]
pub(super) struct Reader {
    pub(super) collector: Collector,
    pub(super) fallback: bool,
}

impl Reader {
    pub(super) fn read(&mut self, tokens: &[TokenTree], body: Body) {
        let (mut pending, mut size) = (Vec::new(), 0);
        for unit in split(tokens, body) {
            let cost = budget(unit);
            if cost > MAX_SYN_TOKENS {
                self.flush(&mut pending, body);
                size = 0;
                self.large(unit, body);
                continue;
            }
            if size + cost > MAX_SYN_TOKENS {
                self.flush(&mut pending, body);
                size = 0;
            }
            pending.push(unit);
            size += cost;
        }
        self.flush(&mut pending, body);
    }

    fn parse_or_walk(&mut self, unit: &[TokenTree], body: Body) {
        if !self.parse_chunk_tokens(unit, body) {
            self.walk(unit, body);
        }
    }

    fn flush(&mut self, pending: &mut Vec<&[TokenTree]>, body: Body) {
        if pending.is_empty() {
            return;
        }
        if pending.len() == 1 {
            self.parse_or_walk(pending[0], body);
        } else {
            let chunk: TokenStream = pending.iter().flat_map(|u| u.iter().cloned()).collect();
            if !self.parse_chunk(chunk, body) {
                for &unit in pending.iter() {
                    self.parse_or_walk(unit, body);
                }
            }
        }
        pending.clear();
    }

    fn parse_chunk_tokens(&mut self, unit: &[TokenTree], body: Body) -> bool {
        if body == Body::Module {
            return self
                .parse_tokens_with(unit, |c, file: &syn::File| {
                    file.items.iter().for_each(|i| c.visit_item(i));
                    Some(())
                })
                .is_some();
        }
        self.parse_chunk(stream_of(unit), body)
    }

    fn parse_with<T: syn::parse::Parse, R>(
        &mut self,
        stream: TokenStream,
        visit: impl FnOnce(&mut Collector, &T) -> Option<R>,
    ) -> Option<R> {
        let tokens: Vec<TokenTree> = stream.into_iter().collect();
        self.parse_tokens_with(&tokens, visit)
    }

    fn parse_tokens_with<T: syn::parse::Parse, R>(
        &mut self,
        tokens: &[TokenTree],
        visit: impl FnOnce(&mut Collector, &T) -> Option<R>,
    ) -> Option<R> {
        let (mut bodies, mut in_attributes) = (BTreeMap::new(), BTreeSet::new());
        let (stripped, count) = strip_macro_bodies(tokens, &mut bodies, false, &mut in_attributes);
        if count > MAX_SYN_TOKENS + WRAPPER_TOKENS {
            return None;
        }
        let parsed = syn::parse2::<T>(stripped).ok()?;
        self.collector.stripped = bodies.into_iter().map(|(k, b)| (k, (b, false))).collect();
        let result = visit(&mut self.collector, &parsed);
        let unclaimed: Vec<TokenStream> = std::mem::take(&mut self.collector.stripped)
            .into_iter()
            .filter_map(|(k, (b, claimed))| (!claimed && !in_attributes.contains(&k)).then_some(b))
            .collect();
        if result.is_some() && !unclaimed.is_empty() {
            self.fallback = true;
            let test = self.collector.in_test();
            let mut found = Vec::new();
            for body in unclaimed {
                walk_tokens(body, test, &mut found);
            }
            self.collector.current().paths.extend(found);
        }
        result
    }

    fn parse_chunk(&mut self, chunk: TokenStream, body: Body) -> bool {
        macro_rules! visit_each {
            ($stream:expr, $ty:ty, $field:ident, $method:ident) => {
                self.parse_with($stream, |c, h: &$ty| {
                    h.$field.iter().for_each(|x| c.$method(x));
                    Some(())
                })
            };
        }
        match body {
            Body::Module => visit_each!(chunk, syn::File, items, visit_item),
            Body::Impl => visit_each!(
                wrapped(&["impl", HOLDER], chunk),
                syn::ItemImpl,
                items,
                visit_impl_item
            ),
            Body::Trait => visit_each!(
                wrapped(&["trait", HOLDER], chunk),
                syn::ItemTrait,
                items,
                visit_trait_item
            ),
            Body::Block => self.parse_with(wrapped(&[], chunk), |c, b: &syn::Block| {
                c.visit_block(b);
                Some(())
            }),
            Body::Arms => visit_each!(
                wrapped(&["match", HOLDER], chunk),
                syn::ExprMatch,
                arms,
                visit_arm
            ),
            Body::Fields => self.parse_with(wrapped(&[HOLDER], chunk), |c, h: &syn::ExprStruct| {
                h.fields.iter().for_each(|f| c.visit_field_value(f));
                if let Some(rest) = &h.rest {
                    c.visit_expr(rest);
                }
                Some(())
            }),
            Body::FieldDefs => visit_each!(
                wrapped(&["struct", HOLDER], chunk),
                syn::ItemStruct,
                fields,
                visit_field
            ),
            Body::Foreign => visit_each!(
                wrapped(&["extern"], chunk),
                syn::ItemForeignMod,
                items,
                visit_foreign_item
            ),
            Body::Variants => visit_each!(
                wrapped(&["enum", HOLDER], chunk),
                syn::ItemEnum,
                variants,
                visit_variant
            ),
            Body::Elements => visit_each!(
                [group(Delimiter::Bracket, chunk)].into_iter().collect(),
                syn::ExprArray,
                elems,
                visit_expr
            ),
            Body::Predicates => self.parse_with(predicates_holder(chunk), |c, h: &syn::ItemFn| {
                if let Some(clause) = &h.sig.generics.where_clause {
                    c.visit_where_clause(clause);
                }
                Some(())
            }),
        }
        .is_some()
    }

    fn large(&mut self, unit: &[TokenTree], body: Body) {
        if let Some((moved, kept)) = movable_attributes(unit) {
            self.attributes(&moved, &kept);
            if budget(&kept) > MAX_SYN_TOKENS {
                self.large(&kept, body);
            } else {
                self.parse_or_walk(&kept, body);
            }
            return;
        }
        if matches!(body, Body::Module | Body::Impl | Body::Trait | Body::Block)
            && let Some((TokenTree::Group(inner), header)) = unit.split_last()
            && inner.delimiter() == Delimiter::Brace
            && self.item_with_body(header, inner, body)
        {
            return;
        }
        if (body == Body::Arms && self.arm(unit))
            || (matches!(body, Body::Module | Body::Block) && self.use_item(unit, body))
        {
            return;
        }
        let mut holes = Vec::new();
        let mut skeleton = hollow_braces(unit, &mut holes);
        if budget(&skeleton) > MAX_SYN_TOKENS {
            skeleton = hollow_lists(&skeleton, &mut holes);
        }
        if holes.is_empty()
            || budget(&skeleton) > MAX_SYN_TOKENS
            || !self.parse_chunk(stream_of(&skeleton), body)
        {
            self.segments(unit, body);
        } else {
            self.holes(holes);
        }
    }

    fn arm(&mut self, unit: &[TokenTree]) -> bool {
        let Some(arrow) = (1..unit.len()).find(|&at| {
            punct_is(unit.get(at), '>')
                && matches!(&unit[at - 1], TokenTree::Punct(p) if p.as_char() == '=' && p.spacing() == Spacing::Joint)
        }) else {
            return false;
        };
        let pattern = &unit[..arrow - 1];
        if pattern.iter().any(|t| ident_is(Some(t), "if")) {
            return false;
        }
        let (attributes, pattern) = pattern.split_at(leading_attributes(pattern).len());
        let (mut alternatives, mut start) = (Vec::new(), 0);
        for (at, token) in pattern.iter().enumerate() {
            let joined_before = matches!(at.checked_sub(1).map(|i| &pattern[i]), Some(TokenTree::Punct(p)) if p.spacing() == Spacing::Joint);
            if let TokenTree::Punct(p) = token
                && p.as_char() == '|'
                && p.spacing() == Spacing::Alone
                && !joined_before
            {
                alternatives.push(&pattern[start..at]);
                start = at + 1;
            }
        }
        alternatives.push(&pattern[start..]);
        alternatives.retain(|a| !a.is_empty());
        let head = budget(attributes) + 4;
        if alternatives.len() < 2
            || alternatives
                .iter()
                .any(|a| head + budget(a) > MAX_SYN_TOKENS)
        {
            return false;
        }
        let emit = |reader: &mut Self, chunk: &[&[TokenTree]]| {
            let mut tokens = attributes.to_vec();
            for (i, alt) in chunk.iter().enumerate() {
                if i > 0 {
                    tokens.push(punct_alone('|'));
                }
                tokens.extend(alt.iter().cloned());
            }
            tokens.extend(unit[arrow - 1..=arrow].iter().cloned());
            tokens.push(group(Delimiter::Brace, TokenStream::new()));
            reader.parse_or_walk(&tokens, Body::Arms);
        };
        let (mut chunk, mut size) = (Vec::new(), head);
        for alt in alternatives {
            let cost = budget(alt) + 1;
            if size + cost > MAX_SYN_TOKENS && !chunk.is_empty() {
                emit(self, &chunk);
                chunk.clear();
                size = head;
            }
            chunk.push(alt);
            size += cost;
        }
        emit(self, &chunk);
        let mut rest = &unit[arrow + 1..];
        if punct_is(rest.last(), ',') {
            rest = &rest[..rest.len() - 1];
        }
        self.block_body(rest);
        true
    }

    fn holes(&mut self, holes: Vec<(TokenStream, Body)>) {
        self.collector.enter_block();
        for (stream, kind) in holes {
            let tokens: Vec<TokenTree> = stream.into_iter().collect();
            self.read(&tokens, kind);
        }
        self.collector.leave_block();
    }

    fn segments(&mut self, unit: &[TokenTree], body: Body) {
        if !matches!(
            body,
            Body::Block | Body::Arms | Body::Fields | Body::Elements
        ) {
            self.fallback = true;
            self.declare_walked(unit, body);
        }
        let test = self.attributes_test(leading_attributes(unit));
        self.in_test(test, |this| {
            let mut holes = Vec::new();
            let skeleton = hollow_braces(unit, &mut holes);
            let (mut pieces, mut start, mut at) = (Vec::new(), 0, 0);
            while at < skeleton.len() {
                match segment_cut(&skeleton, at) {
                    Some(len) => {
                        pieces.push(&skeleton[start..at]);
                        start = at + len;
                        at = start.max(at + 1);
                    }
                    None => at += 1,
                }
            }
            pieces.push(&skeleton[start.min(skeleton.len())..]);
            for mut piece in pieces {
                while let Some(TokenTree::Ident(w)) = piece.first()
                    && w != "let"
                    && SEGMENT_KEYWORDS.iter().any(|kw| w == kw)
                {
                    piece = &piece[1..];
                }
                if piece.is_empty() {
                    continue;
                }
                let as_stmt: TokenStream = stream_of(piece)
                    .into_iter()
                    .chain([punct_alone(';')])
                    .collect();
                let as_pat: TokenStream =
                    [ident("let")].into_iter().chain(as_stmt.clone()).collect();
                let declares = piece[leading_attributes(piece).len()..]
                    .iter()
                    .take(3)
                    .any(|t| ident_is(Some(t), "const") || ident_is(Some(t), "static"));
                if declares
                    || budget(piece) > MAX_SYN_TOKENS
                    || !(this.parse_chunk(as_stmt, Body::Block)
                        || this.parse_chunk(as_pat, Body::Block))
                {
                    this.walk(piece, Body::Block);
                }
            }
            this.holes(holes);
        });
    }

    fn use_item(&mut self, unit: &[TokenTree], body: Body) -> bool {
        let Some(kw) = unit.iter().position(|t| ident_is(Some(t), "use")) else {
            return false;
        };
        let valid_head = unit[..kw].iter().all(|t| match t {
            TokenTree::Punct(p) => p.as_char() == '#',
            TokenTree::Group(g) => g.delimiter() != Delimiter::Brace,
            TokenTree::Ident(w) => w == "pub",
            TokenTree::Literal(_) => false,
        });
        if !valid_head {
            return false;
        }
        let mut tree = &unit[kw + 1..];
        if punct_is(tree.last(), ';') {
            tree = &tree[..tree.len() - 1];
        }
        self.use_tree(&unit[..=kw], tree, body);
        true
    }

    fn use_tree(&mut self, head: &[TokenTree], tree: &[TokenTree], body: Body) {
        let item: Vec<TokenTree> = head
            .iter()
            .chain(tree)
            .cloned()
            .chain([punct_alone(';')])
            .collect();
        let group_last =
            matches!(tree.last(), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace);
        let prefix_is_path = tree[..tree.len().saturating_sub(1)]
            .iter()
            .all(|t| matches!(t, TokenTree::Ident(_)) || punct_is(Some(t), ':'));
        if budget(&item) <= MAX_SYN_TOKENS || !group_last || !prefix_is_path {
            if budget(&item) > MAX_SYN_TOKENS {
                self.walk(&item, body);
            } else {
                self.parse_or_walk(&item, body);
            }
            return;
        }
        let Some((TokenTree::Group(inner), prefix)) = tree.split_last() else {
            return;
        };
        let base: Vec<TokenTree> = head.iter().chain(prefix).cloned().collect();
        let content: Vec<TokenTree> = inner.stream().into_iter().collect();
        let base_cost = budget(&base) + 2;
        let (mut chunk, mut size) = (Vec::new(), base_cost);
        let emit = |reader: &mut Self, chunk: &mut Vec<TokenTree>| {
            if !chunk.is_empty() {
                let item: Vec<TokenTree> = base
                    .iter()
                    .cloned()
                    .chain([rebuilt(inner, stream_of(chunk)), punct_alone(';')])
                    .collect();
                reader.parse_or_walk(&item, body);
                chunk.clear();
            }
        };
        for leaf in content
            .split(|t| punct_is(Some(t), ','))
            .filter(|l| !l.is_empty())
        {
            let cost = budget(leaf) + 1;
            if base_cost + cost > MAX_SYN_TOKENS {
                emit(self, &mut chunk);
                size = base_cost;
                self.use_tree(&base, leaf, body);
                continue;
            }
            if size + cost > MAX_SYN_TOKENS {
                emit(self, &mut chunk);
                size = base_cost;
            }
            chunk.extend(leaf.iter().cloned());
            chunk.push(punct_alone(','));
            size += cost;
        }
        emit(self, &mut chunk);
    }

    fn item_with_body(
        &mut self,
        header: &[TokenTree],
        inner: &proc_macro2::Group,
        body: Body,
    ) -> bool {
        let kind = item_kind(header);
        if kind == Kind::Other {
            return false;
        }
        let content: Vec<TokenTree> = inner.stream().into_iter().collect();
        let (head, predicates) = match header.iter().position(|t| ident_is(Some(t), "where")) {
            Some(at) if budget(header) > MAX_SYN_TOKENS => (&header[..at], Some(&header[at + 1..])),
            _ => (header, None),
        };
        if budget(head) > MAX_SYN_TOKENS {
            return false;
        }
        let stream: TokenStream = head
            .iter()
            .cloned()
            .chain([rebuilt(inner, TokenStream::new())])
            .collect();
        let read = match body {
            Body::Module | Body::Block => self.module_item(stream, kind, &content),
            Body::Impl | Body::Trait if kind == Kind::Fn => self.method(stream, body, &content),
            _ => false,
        };
        if read && let Some(predicates) = predicates {
            self.read(predicates, Body::Predicates);
        }
        read
    }

    fn module_item(&mut self, header: TokenStream, kind: Kind, content: &[TokenTree]) -> bool {
        let read = self.parse_with(header, |collector, file: &syn::File| {
            let [item] = file.items.as_slice() else {
                return None;
            };
            let test = is_test_item(item_attrs(item));
            let inner = match (kind, item) {
                (Kind::Mod, Item::Mod(m)) => {
                    return Some((Some(ModHeader::of(m)), test, Body::Module));
                }
                (Kind::Impl, Item::Impl(_)) => Body::Impl,
                (Kind::Trait, Item::Trait(_)) => Body::Trait,
                (Kind::Fn, Item::Fn(_)) => Body::Block,
                (Kind::Struct, Item::Struct(_)) | (Kind::Union, Item::Union(_)) => Body::FieldDefs,
                (Kind::Enum, Item::Enum(_)) => Body::Variants,
                (Kind::Foreign, Item::ForeignMod(_)) => Body::Foreign,
                _ => return None,
            };
            collector.visit_item(item);
            Some((None, test, inner))
        });
        let Some((module, test, inner)) = read else {
            return false;
        };
        match module {
            Some(module) => self.in_test(test, |this| {
                this.collector.enter_module();
                this.read(content, Body::Module);
                let facts = this.collector.leave_module();
                this.collector.declare_mod(module, test, Some(facts));
            }),
            None if inner == Body::Block => self.in_test(test, |this| this.block_body(content)),
            None => self.in_test(test, |this| this.read(content, inner)),
        }
        true
    }

    fn method(&mut self, header: TokenStream, body: Body, content: &[TokenTree]) -> bool {
        let test = if body == Body::Impl {
            self.parse_with(
                wrapped(&["impl", HOLDER], header),
                |c, h: &syn::ItemImpl| {
                    let [item @ syn::ImplItem::Fn(m)] = h.items.as_slice() else {
                        return None;
                    };
                    c.visit_impl_item(item);
                    Some(is_test_item(&m.attrs))
                },
            )
        } else {
            self.parse_with(
                wrapped(&["trait", HOLDER], header),
                |c, h: &syn::ItemTrait| {
                    let [item @ syn::TraitItem::Fn(_)] = h.items.as_slice() else {
                        return None;
                    };
                    c.visit_trait_item(item);
                    Some(false)
                },
            )
        };
        let Some(test) = test else {
            return false;
        };
        self.in_test(test, |this| this.block_body(content));
        true
    }

    fn attributes_test(&mut self, attributes: &[TokenTree]) -> bool {
        !attributes.is_empty()
            && self
                .parse_with(attribute_holder(attributes), |_, h: &syn::ItemStruct| {
                    Some(is_test_item(&h.attrs))
                })
                .unwrap_or(false)
    }

    fn attributes(&mut self, moved: &[TokenTree], kept: &[TokenTree]) {
        let deciding = leading_attributes(kept);
        if attributes_unvisited(&kept[deciding.len()..]) {
            return;
        }
        let test = self.attributes_test(deciding);
        self.in_test(test, |this| {
            let (mut pending, mut size) = (Vec::new(), 0);
            for pair in moved.chunks(2) {
                let cost = budget(pair);
                if size + cost > MAX_SYN_TOKENS && !pending.is_empty() {
                    this.attribute_chunk(&pending);
                    pending.clear();
                    size = 0;
                }
                pending.extend(pair.iter().cloned());
                size += cost;
            }
            if !pending.is_empty() {
                this.attribute_chunk(&pending);
            }
        });
    }

    fn attribute_chunk(&mut self, attributes: &[TokenTree]) {
        if self
            .parse_with(attribute_holder(attributes), |c, h: &syn::ItemStruct| {
                h.attrs.iter().for_each(|a| c.visit_attribute(a));
                Some(())
            })
            .is_none()
        {
            self.walk(attributes, Body::Block);
        }
    }

    fn block_body(&mut self, content: &[TokenTree]) {
        self.collector.enter_block();
        self.read(content, Body::Block);
        self.collector.leave_block();
    }

    fn in_test(&mut self, test: bool, read: impl FnOnce(&mut Self)) {
        self.collector.test_depth += usize::from(test);
        read(self);
        self.collector.test_depth -= usize::from(test);
    }

    fn walk(&mut self, tokens: &[TokenTree], body: Body) {
        self.fallback = true;
        let test = self.collector.in_test() || self.attributes_test(leading_attributes(tokens));
        let mut found = Vec::new();
        walk_tokens(stream_of(tokens), test, &mut found);
        self.collector.current().paths.extend(found);
        self.declare_walked(tokens, body);
    }

    fn declare_walked(&mut self, tokens: &[TokenTree], body: Body) {
        if body != Body::Module || !self.collector.at_module_level() {
            return;
        }
        token_mods(stream_of(tokens), self.collector.current());
        if let Some(name) = tokens.windows(2).find_map(|pair| match pair {
            [TokenTree::Ident(kw), TokenTree::Ident(name)]
                if [
                    "fn", "struct", "enum", "union", "trait", "type", "const", "static",
                ]
                .iter()
                .any(|w| kw == w) =>
            {
                Some(ident_text(name))
            }
            _ => None,
        }) {
            self.collector.current().items.insert(name);
        }
    }
}
