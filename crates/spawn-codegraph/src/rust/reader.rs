//! The reader: walks a lexed file unit by unit, hands `syn` at most a
//! budget of tokens at a time, and reads with a token walk whatever `syn`
//! refuses.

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
    movable_attributes, predicates_holder, punct_is, segment_cut, split, stream_of,
    strip_macro_bodies, wrapped,
};
use super::{MAX_SYN_TOKENS, WRAPPER_TOKENS};

/// Reads a lexed file into a [`Collector`], handing `syn` at most
/// [`MAX_SYN_TOKENS`] tokens (plus the few of a wrapper) at a time.
#[derive(Default)]
pub(super) struct Reader {
    pub(super) collector: Collector,
    /// Some part was read with the token walk.
    pub(super) fallback: bool,
    /// The most tokens any `syn` call was handed (without its wrapper).
    #[cfg(test)]
    pub(super) largest: usize,
}

impl Reader {
    /// Read `tokens` as `body`, in chunks of whole units that fit the
    /// budget; a unit that does not fit is taken apart.
    pub(super) fn read(&mut self, tokens: &[TokenTree], body: Body) {
        let mut pending: Vec<&[TokenTree]> = Vec::new();
        let mut size = 0;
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

    /// Parse the pending units as one chunk; if `syn` refuses it, each unit
    /// alone, so one unit it refuses costs only itself.
    fn flush(&mut self, pending: &mut Vec<&[TokenTree]>, body: Body) {
        if pending.is_empty() {
            return;
        }
        if pending.len() == 1 {
            let unit = pending[0];
            if !self.parse_chunk_tokens(unit, body) {
                self.walk(unit, body);
            }
            pending.clear();
            return;
        }
        let chunk: TokenStream = pending
            .iter()
            .flat_map(|unit| unit.iter().cloned())
            .collect();
        if !self.parse_chunk(chunk, body) {
            for unit in pending.iter() {
                if !self.parse_chunk_tokens(unit, body) {
                    self.walk(unit, body);
                }
            }
        }
        pending.clear();
    }

    fn parse_chunk_tokens(&mut self, unit: &[TokenTree], body: Body) -> bool {
        if body == Body::Module {
            return self
                .parse_tokens_with(unit, |collector, file: &syn::File| {
                    for item in &file.items {
                        collector.visit_item(item);
                    }
                    Some(())
                })
                .is_some();
        }
        self.parse_chunk(stream_of(unit), body)
    }

    /// The one way tokens reach `syn`. `tokens` is handed over with every
    /// macro call's body emptied, so `syn` reads exactly the tokens counted
    /// here, and is refused (`None`, nothing visited) past
    /// `MAX_SYN_TOKENS + WRAPPER_TOKENS`; `None` too when `syn` refuses it
    /// or `visit` declines what it parsed. While `visit` runs, the
    /// collector reads each macro's body from the original tokens; a body
    /// no macro claimed (a group taken for a macro's that is none) is
    /// walked afterwards and marks the file `token_fallback`.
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
        let mut bodies = BTreeMap::new();
        let mut in_attributes = BTreeSet::new();
        let (stripped, count) = strip_macro_bodies(tokens, &mut bodies, false, &mut in_attributes);
        if count > MAX_SYN_TOKENS + WRAPPER_TOKENS {
            return None;
        }
        #[cfg(test)]
        {
            self.largest = self.largest.max(count);
        }
        let parsed = syn::parse2::<T>(stripped).ok()?;
        self.collector.stripped = bodies
            .into_iter()
            .map(|(key, body)| (key, (body, false)))
            .collect();
        let result = visit(&mut self.collector, &parsed);
        let unclaimed: Vec<TokenStream> = std::mem::take(&mut self.collector.stripped)
            .into_iter()
            // A macro call in an attribute the visitor does not read (a
            // list's tokens, a module's or file's attributes) is no group
            // mistaken for a macro's: it was never read.
            .filter_map(|(key, (body, claimed))| {
                (!claimed && !in_attributes.contains(&key)).then_some(body)
            })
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

    /// Parse `chunk` as `body` (wrapped as `syn` needs it) and visit what it
    /// holds; `false`, with nothing visited, when it is refused.
    fn parse_chunk(&mut self, chunk: TokenStream, body: Body) -> bool {
        match body {
            Body::Module => self.parse_with(chunk, |collector, file: &syn::File| {
                for item in &file.items {
                    collector.visit_item(item);
                }
                Some(())
            }),
            Body::Impl => self.parse_with(
                wrapped(&["impl", HOLDER], chunk),
                |collector, holder: &syn::ItemImpl| {
                    for item in &holder.items {
                        collector.visit_impl_item(item);
                    }
                    Some(())
                },
            ),
            Body::Trait => self.parse_with(
                wrapped(&["trait", HOLDER], chunk),
                |collector, holder: &syn::ItemTrait| {
                    for item in &holder.items {
                        collector.visit_trait_item(item);
                    }
                    Some(())
                },
            ),
            Body::Block => self.parse_with(wrapped(&[], chunk), |collector, block: &syn::Block| {
                collector.visit_block(block);
                Some(())
            }),
            Body::Arms => self.parse_with(
                wrapped(&["match", HOLDER], chunk),
                |collector, holder: &syn::ExprMatch| {
                    for arm in &holder.arms {
                        collector.visit_arm(arm);
                    }
                    Some(())
                },
            ),
            Body::Fields => self.parse_with(
                wrapped(&[HOLDER], chunk),
                |collector, holder: &syn::ExprStruct| {
                    for field in &holder.fields {
                        collector.visit_field_value(field);
                    }
                    if let Some(rest) = &holder.rest {
                        collector.visit_expr(rest);
                    }
                    Some(())
                },
            ),
            Body::FieldDefs => self.parse_with(
                wrapped(&["struct", HOLDER], chunk),
                |collector, holder: &syn::ItemStruct| {
                    for field in &holder.fields {
                        collector.visit_field(field);
                    }
                    Some(())
                },
            ),
            Body::Foreign => self.parse_with(
                wrapped(&["extern"], chunk),
                |collector, holder: &syn::ItemForeignMod| {
                    for item in &holder.items {
                        collector.visit_foreign_item(item);
                    }
                    Some(())
                },
            ),
            Body::Variants => self.parse_with(
                wrapped(&["enum", HOLDER], chunk),
                |collector, holder: &syn::ItemEnum| {
                    for variant in &holder.variants {
                        collector.visit_variant(variant);
                    }
                    Some(())
                },
            ),
            Body::Elements => self.parse_with(
                [group(Delimiter::Bracket, chunk)].into_iter().collect(),
                |collector, holder: &syn::ExprArray| {
                    for element in &holder.elems {
                        collector.visit_expr(element);
                    }
                    Some(())
                },
            ),
            Body::Predicates => self.parse_with(
                predicates_holder(chunk),
                |collector, holder: &syn::ItemFn| {
                    if let Some(clause) = &holder.sig.generics.where_clause {
                        collector.visit_where_clause(clause);
                    }
                    Some(())
                },
            ),
        }
        .is_some()
    }

    /// A unit over the budget: an item read as its header and its body,
    /// else the unit with its bodies and largest lists taken out, else
    /// its segments.
    fn large(&mut self, unit: &[TokenTree], body: Body) {
        if let Some((moved, kept)) = movable_attributes(unit) {
            self.attributes(&moved, &kept);
            if budget(&kept) > MAX_SYN_TOKENS {
                self.large(&kept, body);
            } else if !self.parse_chunk(stream_of(&kept), body) {
                self.walk(&kept, body);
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
        if body == Body::Arms && self.arm(unit) {
            return;
        }
        if matches!(body, Body::Module | Body::Block) && self.use_item(unit, body) {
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
            return;
        }
        self.holes(holes);
    }

    /// A match arm over the budget whose pattern is a long `a | b | …`:
    /// the alternatives in chunks, each as an arm with an empty body, then
    /// the arm's own body. `false`, with nothing read, for any other arm.
    fn arm(&mut self, unit: &[TokenTree]) -> bool {
        let Some(arrow) = (1..unit.len()).find(|&at| {
            punct_is(unit.get(at), '>')
                && matches!(&unit[at - 1], TokenTree::Punct(punct) if punct.as_char() == '=' && punct.spacing() == Spacing::Joint)
        }) else {
            return false;
        };
        let pattern = &unit[..arrow - 1];
        if pattern.iter().any(|token| ident_is(Some(token), "if")) {
            return false;
        }
        let attributes = pattern
            .iter()
            .position(|token| {
                !punct_is(Some(token), '#')
                    && !matches!(token, TokenTree::Group(inner) if inner.delimiter() == Delimiter::Bracket)
            })
            .unwrap_or(pattern.len());
        let (attributes, pattern) = pattern.split_at(attributes);
        let mut alternatives: Vec<&[TokenTree]> = Vec::new();
        let mut start = 0;
        for (at, token) in pattern.iter().enumerate() {
            let joined_before = matches!(at.checked_sub(1).map(|i| &pattern[i]), Some(TokenTree::Punct(before)) if before.spacing() == Spacing::Joint);
            if let TokenTree::Punct(punct) = token
                && punct.as_char() == '|'
                && punct.spacing() == Spacing::Alone
                && !joined_before
            {
                alternatives.push(&pattern[start..at]);
                start = at + 1;
            }
        }
        alternatives.push(&pattern[start..]);
        alternatives.retain(|alternative| !alternative.is_empty());
        let head = budget(attributes) + 4;
        if alternatives.len() < 2
            || alternatives
                .iter()
                .any(|alternative| head + budget(alternative) > MAX_SYN_TOKENS)
        {
            return false;
        }
        let bar = || TokenTree::Punct(proc_macro2::Punct::new('|', Spacing::Alone));
        let as_arm = |chunk: &[&[TokenTree]]| -> (TokenStream, Vec<TokenTree>) {
            let mut tokens: Vec<TokenTree> = attributes.to_vec();
            for (index, alternative) in chunk.iter().enumerate() {
                if index > 0 {
                    tokens.push(bar());
                }
                tokens.extend(alternative.iter().cloned());
            }
            tokens.extend(unit[arrow - 1..=arrow].iter().cloned());
            tokens.push(group(Delimiter::Brace, TokenStream::new()));
            (stream_of(&tokens), tokens)
        };
        let mut chunk: Vec<&[TokenTree]> = Vec::new();
        let mut size = head;
        for alternative in alternatives {
            let cost = budget(alternative) + 1;
            if size + cost > MAX_SYN_TOKENS && !chunk.is_empty() {
                let (stream, tokens) = as_arm(&chunk);
                if !self.parse_chunk(stream, Body::Arms) {
                    self.walk(&tokens, Body::Arms);
                }
                chunk.clear();
                size = head;
            }
            chunk.push(alternative);
            size += cost;
        }
        let (stream, tokens) = as_arm(&chunk);
        if !self.parse_chunk(stream, Body::Arms) {
            self.walk(&tokens, Body::Arms);
        }
        let mut rest = &unit[arrow + 1..];
        if punct_is(rest.last(), ',') {
            rest = &rest[..rest.len() - 1];
        }
        self.collector.enter_block();
        self.read(rest, Body::Block);
        self.collector.leave_block();
        true
    }

    /// Read what was taken out of a statement or item: code nested in it.
    fn holes(&mut self, holes: Vec<(TokenStream, Body)>) {
        self.collector.enter_block();
        for (stream, kind) in holes {
            let tokens: Vec<TokenTree> = stream.into_iter().collect();
            self.read(&tokens, kind);
        }
        self.collector.leave_block();
    }

    /// The last resort for a unit no other way fits: cut it where no path
    /// or type is cut apart and read each segment as a statement (or as a
    /// `let` pattern); a segment that still does not fit, or that `syn`
    /// refuses, is read with the token walk. Its `{…}` bodies are read on
    /// their own. Every segment is read in the unit's own test scope. In a
    /// body of items the cut loses what the unit is (a `const` cut at its
    /// `=` is no longer one): the item's name is declared as the walk
    /// declares it and the file is marked `token_fallback`. A statement or
    /// expression cut at `;`, `=`, `||`, `&&`, `=>` or a keyword keeps its
    /// paths and bindings.
    fn segments(&mut self, unit: &[TokenTree], body: Body) {
        if !matches!(
            body,
            Body::Block | Body::Arms | Body::Fields | Body::Elements
        ) {
            self.fallback = true;
            self.declare_walked(unit, body);
        }
        let test = self.attributes_test(leading_attributes(unit));
        self.collector.test_depth += usize::from(test);
        let mut holes = Vec::new();
        let skeleton = hollow_braces(unit, &mut holes);
        let mut pieces: Vec<&[TokenTree]> = Vec::new();
        let (mut start, mut at) = (0, 0);
        while at < skeleton.len() {
            match segment_cut(&skeleton, at) {
                Some(length) => {
                    pieces.push(&skeleton[start..at]);
                    start = at + length;
                    at = start.max(at + 1);
                }
                None => at += 1,
            }
        }
        pieces.push(&skeleton[start.min(skeleton.len())..]);
        for mut piece in pieces {
            while let Some(TokenTree::Ident(word)) = piece.first()
                && word != "let"
                && SEGMENT_KEYWORDS.iter().any(|keyword| word == keyword)
            {
                piece = &piece[1..];
            }
            if piece.is_empty() {
                continue;
            }
            let as_statement: TokenStream = stream_of(piece)
                .into_iter()
                .chain([TokenTree::Punct(proc_macro2::Punct::new(
                    ';',
                    Spacing::Alone,
                ))])
                .collect();
            let as_pattern: TokenStream = [ident("let")]
                .into_iter()
                .chain(as_statement.clone())
                .collect();
            let declares = piece[leading_attributes(piece).len()..]
                .iter()
                .take(3)
                .any(|token| ident_is(Some(token), "const") || ident_is(Some(token), "static"));
            if declares
                || budget(piece) > MAX_SYN_TOKENS
                || !(self.parse_chunk(as_statement, Body::Block)
                    || self.parse_chunk(as_pattern, Body::Block))
            {
                self.walk(piece, Body::Block);
            }
        }
        self.holes(holes);
        self.collector.test_depth -= usize::from(test);
    }

    /// A `use` item over the budget (`use a::{…};`, any attributes and
    /// visibility before it): its group read in chunks, each as
    /// `use a::{chunk};`. `false`, with nothing read, for any other unit.
    fn use_item(&mut self, unit: &[TokenTree], body: Body) -> bool {
        let Some(keyword) = unit.iter().position(|token| ident_is(Some(token), "use")) else {
            return false;
        };
        let before_is_head = unit[..keyword].iter().all(|token| match token {
            TokenTree::Punct(punct) => punct.as_char() == '#',
            TokenTree::Group(inner) => inner.delimiter() != Delimiter::Brace,
            TokenTree::Ident(word) => word == "pub",
            TokenTree::Literal(_) => false,
        });
        if !before_is_head {
            return false;
        }
        let mut tree = &unit[keyword + 1..];
        if punct_is(tree.last(), ';') {
            tree = &tree[..tree.len() - 1];
        }
        self.use_tree(&unit[..=keyword], tree, body);
        true
    }

    /// Read `use head tree;` where `head` ends in `use` or `::`: when it is
    /// over the budget and `tree` is `prefix::{…}`, the group's trees in
    /// chunks, a tree too large for one chunk taken one level down;
    /// otherwise as one item, walked when `syn` refuses it.
    fn use_tree(&mut self, head: &[TokenTree], tree: &[TokenTree], body: Body) {
        let semicolon = || TokenTree::Punct(proc_macro2::Punct::new(';', Spacing::Alone));
        let whole = |head: &[TokenTree], tree: &[TokenTree]| -> Vec<TokenTree> {
            head.iter()
                .chain(tree)
                .cloned()
                .chain([semicolon()])
                .collect()
        };
        let group_last = matches!(tree.last(), Some(TokenTree::Group(inner)) if inner.delimiter() == Delimiter::Brace);
        let prefix_is_path = tree[..tree.len().saturating_sub(1)]
            .iter()
            .all(|token| matches!(token, TokenTree::Ident(_)) || punct_is(Some(token), ':'));
        let item = whole(head, tree);
        if budget(&item) <= MAX_SYN_TOKENS || !group_last || !prefix_is_path {
            if budget(&item) > MAX_SYN_TOKENS || !self.parse_chunk(stream_of(&item), body) {
                self.walk(&item, body);
            }
            return;
        }
        let Some((TokenTree::Group(inner), prefix)) = tree.split_last() else {
            return;
        };
        let base: Vec<TokenTree> = head.iter().chain(prefix).cloned().collect();
        let content: Vec<TokenTree> = inner.stream().into_iter().collect();
        let leaves: Vec<&[TokenTree]> = content
            .split(|token| punct_is(Some(token), ','))
            .filter(|leaf| !leaf.is_empty())
            .collect();
        let comma = || TokenTree::Punct(proc_macro2::Punct::new(',', Spacing::Alone));
        let base_cost = budget(&base) + 2;
        let mut chunk: Vec<TokenTree> = Vec::new();
        let mut size = base_cost;
        let emit = |reader: &mut Self, chunk: &mut Vec<TokenTree>| {
            if chunk.is_empty() {
                return;
            }
            let mut braced = proc_macro2::Group::new(Delimiter::Brace, stream_of(chunk));
            braced.set_span(inner.span());
            let item: Vec<TokenTree> = base
                .iter()
                .cloned()
                .chain([TokenTree::Group(braced), semicolon()])
                .collect();
            if !reader.parse_chunk(stream_of(&item), body) {
                reader.walk(&item, body);
            }
            chunk.clear();
        };
        for leaf in leaves {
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
            chunk.push(comma());
            size += cost;
        }
        emit(self, &mut chunk);
    }

    /// An item over the budget whose last token is its `{…}` body: its
    /// header (with an empty body) parsed and visited, then its body read
    /// in the item's own context. `false` when it is no such item or `syn`
    /// refuses the header.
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
        let (head, predicates) = match header
            .iter()
            .position(|token| ident_is(Some(token), "where"))
        {
            Some(at) if budget(header) > MAX_SYN_TOKENS => (&header[..at], Some(&header[at + 1..])),
            _ => (header, None),
        };
        if budget(head) > MAX_SYN_TOKENS {
            return false;
        }
        let mut emptied = proc_macro2::Group::new(Delimiter::Brace, TokenStream::new());
        emptied.set_span(inner.span());
        let stream: TokenStream = head
            .iter()
            .cloned()
            .chain([TokenTree::Group(emptied)])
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
                (Kind::Mod, Item::Mod(module)) => {
                    return Some((Some(ModHeader::of(module)), test, Body::Module));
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
            Some(module) => {
                self.collector.test_depth += usize::from(test);
                self.collector.enter_module();
                self.read(content, Body::Module);
                let facts = self.collector.leave_module();
                self.collector.declare_mod(module, test, Some(facts));
                self.collector.test_depth -= usize::from(test);
            }
            None if inner == Body::Block => self.in_test(test, |reader| reader.block_body(content)),
            None => self.in_test(test, |reader| reader.read(content, inner)),
        }
        true
    }

    /// A method over the budget in an `impl` or trait body.
    fn method(&mut self, header: TokenStream, body: Body, content: &[TokenTree]) -> bool {
        let test = if body == Body::Impl {
            self.parse_with(
                wrapped(&["impl", HOLDER], header),
                |collector, holder: &syn::ItemImpl| {
                    let [item @ syn::ImplItem::Fn(method)] = holder.items.as_slice() else {
                        return None;
                    };
                    collector.visit_impl_item(item);
                    Some(is_test_item(&method.attrs))
                },
            )
        } else {
            self.parse_with(
                wrapped(&["trait", HOLDER], header),
                |collector, holder: &syn::ItemTrait| {
                    let [item @ syn::TraitItem::Fn(_)] = holder.items.as_slice() else {
                        return None;
                    };
                    collector.visit_trait_item(item);
                    Some(false)
                },
            )
        };
        let Some(test) = test else {
            return false;
        };
        self.in_test(test, |reader| reader.block_body(content));
        true
    }

    /// Whether outer attributes (`#[…]` pairs) make what they are on test
    /// code (`#[cfg(test)]`, `#[test]`); `false` when they cannot be read.
    fn attributes_test(&mut self, attributes: &[TokenTree]) -> bool {
        if attributes.is_empty() {
            return false;
        }
        self.parse_with(
            attribute_holder(attributes),
            |_, holder: &syn::ItemStruct| Some(is_test_item(&holder.attrs)),
        )
        .unwrap_or(false)
    }

    /// Outer attributes moved off an item over the budget, visited in
    /// chunks on a holder item, in the test scope of the item they belong
    /// to (whose deciding attributes stayed on it: `kept`).
    fn attributes(&mut self, moved: &[TokenTree], kept: &[TokenTree]) {
        let deciding = leading_attributes(kept);
        // As a whole file is read: a module's, `use`'s or `extern crate`'s
        // attributes are not visited.
        if attributes_unvisited(&kept[deciding.len()..]) {
            return;
        }
        let test = self.attributes_test(deciding);
        self.collector.test_depth += usize::from(test);
        let mut pending: Vec<TokenTree> = Vec::new();
        let mut size = 0;
        for pair in moved.chunks(2) {
            let cost = budget(pair);
            if size + cost > MAX_SYN_TOKENS && !pending.is_empty() {
                self.attribute_chunk(&pending);
                pending.clear();
                size = 0;
            }
            pending.extend(pair.iter().cloned());
            size += cost;
        }
        if !pending.is_empty() {
            self.attribute_chunk(&pending);
        }
        self.collector.test_depth -= usize::from(test);
    }

    /// Visit outer attributes on a holder item; walked when refused (one
    /// attribute over the budget alone, or one `syn` cannot read).
    fn attribute_chunk(&mut self, attributes: &[TokenTree]) {
        let read = self.parse_with(
            attribute_holder(attributes),
            |collector, holder: &syn::ItemStruct| {
                for attribute in &holder.attrs {
                    collector.visit_attribute(attribute);
                }
                Some(())
            },
        );
        if read.is_none() {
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

    /// The token walk for a piece `syn` cannot be handed: its `a::b`
    /// paths (in the test scope its own attributes give it, too), and at
    /// module level its `mod name;` and its item's name.
    fn walk(&mut self, tokens: &[TokenTree], body: Body) {
        self.fallback = true;
        let test = self.collector.in_test() || self.attributes_test(leading_attributes(tokens));
        let mut found = Vec::new();
        walk_tokens(stream_of(tokens), test, &mut found);
        self.collector.current().paths.extend(found);
        self.declare_walked(tokens, body);
    }

    /// At module level, what the walk can tell `tokens` declares: its
    /// `mod name;` and its item's name (after `fn`, `struct`, `const`, …).
    fn declare_walked(&mut self, tokens: &[TokenTree], body: Body) {
        if body != Body::Module || !self.collector.at_module_level() {
            return;
        }
        token_mods(stream_of(tokens), self.collector.current());
        let name = tokens.windows(2).find_map(|pair| match pair {
            [TokenTree::Ident(keyword), TokenTree::Ident(name)]
                if [
                    "fn", "struct", "enum", "union", "trait", "type", "const", "static",
                ]
                .iter()
                .any(|word| keyword == word) =>
            {
                Some(ident_text(name))
            }
            _ => None,
        });
        if let Some(name) = name {
            self.collector.current().items.insert(name);
        }
    }
}
