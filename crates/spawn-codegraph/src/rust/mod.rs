//! What one Rust file says, read with `syn` (`full`, `visit`): its module
//! declarations, items, `use` trees, paths (in code, types, patterns,
//! attributes and macro bodies) and `include*!` files, per module.
//!
//! Nothing here resolves a name: [`crate::resolve`] does that against the
//! module tree and the in-scope inventory.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use proc_macro2::{Span, TokenStream, TokenTree};

mod collector;
mod reader;
mod scan;
mod tokens;

#[cfg(test)]
mod tests;

use self::reader::Reader;
use self::scan::{bracket_depth, source_text};
use self::tokens::{Body, group_depth};

/// The facts of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FileFacts {
    pub root: ModuleFacts,
    /// Some part `syn` refused, or that could not be cut to
    /// [`MAX_SYN_TOKENS`]: its facts come from a token walk.
    pub token_fallback: bool,
}

/// The facts of one module (a file, or an inline `mod name { ... }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ModuleFacts {
    /// Names of items declared directly in the module (fn, struct, enum,
    /// union, trait, const, static, type, `macro_rules!`).
    pub items: BTreeSet<String>,
    pub mods: Vec<ModDecl>,
    pub uses: Vec<UseEntry>,
    pub paths: Vec<PathRef>,
    pub includes: Vec<IncludeRef>,
    /// Single-segment names used in the module's code and types, each with
    /// its first line (a production use preferred) and whether that use is
    /// test-only: how a `pub use` name the module also uses itself keeps a
    /// real dependency edge besides its structural re-export.
    pub local_refs: BTreeMap<String, (u32, bool)>,
    /// Identifiers in the module's item-level macro invocations
    /// (`label!(SessionId, "session");`): the items such a macro may
    /// generate, which `syn` cannot see.
    pub macro_items: BTreeSet<String>,
}

impl ModuleFacts {
    /// The facts of the inline module at `inline` below this one.
    pub(crate) fn nested(&self, inline: &[String]) -> Option<&Self> {
        let Some((first, rest)) = inline.split_first() else {
            return Some(self);
        };
        self.mods
            .iter()
            .find(|decl| &decl.name == first && decl.inline.is_some())
            .and_then(|decl| decl.inline.as_ref())
            .and_then(|inner| inner.nested(rest))
    }
}

/// `mod name;` or `mod name { ... }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModDecl {
    pub name: String,
    pub line: u32,
    /// Under `#[cfg(test)]`.
    pub test: bool,
    /// `#[path = "..."]`.
    pub path_attr: Option<String>,
    /// The body of an inline module.
    pub inline: Option<ModuleFacts>,
}

/// Binding introduced by a `use` leaf or `extern crate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UseBinding {
    /// Named import (`as` alias, else the last segment).
    Named(String),
    /// Glob import (`use foo::*`).
    Glob,
    /// Anonymous import (`use foo as _`).
    Discard,
}

/// Visibility of a `use` / `extern crate` item for re-export tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UseVisibility {
    Private,
    /// Any visibility other than private: others may name it through this module.
    Public,
}

/// One leaf of an expanded `use` tree, or an `extern crate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UseEntry {
    pub segments: Vec<String>,
    pub binding: UseBinding,
    pub visibility: UseVisibility,
    /// `use ::name` or `extern crate`: the first segment is a crate.
    pub leading_colon: bool,
    pub line: u32,
    pub test: bool,
}

impl UseEntry {
    pub(crate) fn named(&self) -> Option<&str> {
        match &self.binding {
            UseBinding::Named(name) => Some(name.as_str()),
            UseBinding::Glob | UseBinding::Discard => None,
        }
    }

    pub(crate) const fn is_glob(&self) -> bool {
        matches!(self.binding, UseBinding::Glob)
    }

    pub(crate) const fn is_public(&self) -> bool {
        matches!(self.visibility, UseVisibility::Public)
    }
}

/// A path of two or more segments (or with a leading `::`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathRef {
    pub segments: Vec<String>,
    pub leading_colon: bool,
    pub line: u32,
    pub test: bool,
}

/// `include!`, `include_str!` or `include_bytes!` with a literal path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IncludeRef {
    pub path: String,
    /// `concat!(env!("CARGO_MANIFEST_DIR"), "...")`: relative to the
    /// package root rather than the file.
    pub from_manifest_dir: bool,
    pub line: u32,
    pub test: bool,
}

fn line_of(span: Span) -> u32 {
    u32::try_from(span.start().line).unwrap_or(u32::MAX)
}

/// Deepest bracket nesting (`(`, `[`, `{`) a file may have. A deeper file is
/// listed as unparsed, never lexed into a tree: every walk of the tree
/// (the reader below, `syn`'s token buffer, the walks over macro tokens)
/// goes at most one level deeper per bracket.
pub const MAX_NESTING: usize = 256;

/// The most tokens one `syn` call reads: every leaf and every group of the
/// tokens it is handed, a macro call's delimited body (`name!(…)`,
/// `macro_rules! name {…}`) counting as one, since `syn` keeps that body
/// unparsed. A recursive-descent parser nests at most a bounded number of
/// frames per token it consumes, and the visitor and the drop of what it
/// builds nest no deeper than that, so this bounds the stack every `syn`
/// call can take, whatever the input's shape. The costliest shapes measured
/// in a debug build take about 31 KiB of stack per token (`&&&T`, `[[T]]`,
/// `((T,),)`): about 31 MiB at this budget, half the parser thread's 64 MiB.
/// The reader below splits larger items, bodies and expressions so that no
/// call gets more; a piece it cannot split is read with a token walk.
pub(crate) const MAX_SYN_TOKENS: usize = 1_000;

/// The most tokens a wrapper adds around what the reader counted
/// (`impl H {…}`, `match H {…}`, `fn H() where … {}`, `let …;`): every
/// `syn` call reads at most `MAX_SYN_TOKENS + WRAPPER_TOKENS`.
const WRAPPER_TOKENS: usize = 8;

/// Read `text`: lexed with `proc_macro2` once, then read item by item and
/// statement by statement, `syn` never handed more than
/// [`MAX_SYN_TOKENS`] tokens at a time (see [`Reader`]). A part `syn`
/// refuses (syntax newer than it knows) or that cannot be cut to the budget
/// is read with a token walk that still finds its paths, and marks the
/// file's facts `token_fallback`. `Err` (listed as `unparsed`) when the
/// brackets nest past [`MAX_NESTING`] or the text does not lex.
pub(crate) fn parse(text: &str) -> Result<FileFacts, String> {
    let deepest = bracket_depth(text);
    if deepest > MAX_NESTING {
        return Err(format!(
            "brackets nest {deepest} deep, over the limit of {MAX_NESTING}: not lexed or parsed"
        ));
    }
    let tokens: Vec<TokenTree> = TokenStream::from_str(source_text(text))
        .map_err(|error| format!("does not lex: {error}"))?
        .into_iter()
        .collect();
    let deepest = group_depth(&tokens);
    if deepest > MAX_NESTING {
        return Err(format!(
            "brackets nest {deepest} deep, over the limit of {MAX_NESTING}: not parsed"
        ));
    }
    let mut reader = Reader::default();
    reader.read(&tokens, Body::Module);
    Ok(FileFacts {
        root: reader.collector.finish(),
        token_fallback: reader.fallback,
    })
}
