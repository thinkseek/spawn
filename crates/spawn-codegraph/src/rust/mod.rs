//! Rust source extractor backed by bounded `syn` parsing with token-walk fallback.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use proc_macro2::{Span, TokenStream, TokenTree};

mod collector;
mod reader;
mod scan;
mod tokens;

use self::reader::Reader;
use self::scan::{bracket_depth, source_text};
use self::tokens::{Body, group_depth};

#[derive(Debug, Clone, Default)]
pub(crate) struct FileFacts {
    pub root: ModuleFacts,
    pub token_fallback: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ModuleFacts {
    pub items: BTreeSet<String>,
    pub mods: Vec<ModDecl>,
    pub uses: Vec<UseEntry>,
    pub paths: Vec<PathRef>,
    pub includes: Vec<IncludeRef>,
    pub local_refs: BTreeMap<String, (u32, bool)>,
    pub macro_items: BTreeSet<String>,
}

impl ModuleFacts {
    pub(crate) fn nested(&self, inline: &[String]) -> Option<&Self> {
        let Some((first, rest)) = inline.split_first() else {
            return Some(self);
        };
        self.mods
            .iter()
            .find(|d| &d.name == first && d.inline.is_some())
            .and_then(|d| d.inline.as_ref())
            .and_then(|inner| inner.nested(rest))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ModDecl {
    pub name: String,
    pub line: u32,
    pub test: bool,
    pub path_attr: Option<String>,
    pub inline: Option<ModuleFacts>,
}

#[derive(Debug, Clone)]
pub(crate) enum UseBinding {
    Named(String),
    Glob,
    Discard,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum UseVisibility {
    Private,
    Public,
}

#[derive(Debug, Clone)]
pub(crate) struct UseEntry {
    pub segments: Vec<String>,
    pub binding: UseBinding,
    pub visibility: UseVisibility,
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

#[derive(Debug, Clone)]
pub(crate) struct PathRef {
    pub segments: Vec<String>,
    pub leading_colon: bool,
    pub line: u32,
    pub test: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct IncludeRef {
    pub path: String,
    pub from_manifest_dir: bool,
    pub line: u32,
    pub test: bool,
}

fn line_of(span: Span) -> u32 {
    u32::try_from(span.start().line).unwrap_or(u32::MAX)
}

/// Deepest bracket nesting (`(`, `[`, `{`) accepted before marking a Rust file unparsed.
pub const MAX_NESTING: usize = 256;
pub(crate) const MAX_SYN_TOKENS: usize = 1_000;
const WRAPPER_TOKENS: usize = 8;

pub(crate) fn parse(text: &str) -> Result<FileFacts, String> {
    let deepest = bracket_depth(text);
    if deepest > MAX_NESTING {
        return Err(format!(
            "brackets nest {deepest} deep, over the limit of {MAX_NESTING}: not lexed or parsed"
        ));
    }
    let tokens: Vec<TokenTree> = TokenStream::from_str(source_text(text))
        .map_err(|e| format!("does not lex: {e}"))?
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
