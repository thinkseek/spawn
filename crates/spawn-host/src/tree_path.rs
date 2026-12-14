//! Raw byte paths in a git/CAS tree.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

/// A `/`-separated tree-relative byte path.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TreePath(Vec<u8>);

impl TreePath {
    /// Construct from raw path bytes.
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    /// Underlying path bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// View as a relative filesystem [`Path`].
    pub fn as_path(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.0))
    }

    /// Lossy UTF-8 string for display.
    pub fn shown(&self) -> String {
        String::from_utf8_lossy(&self.0).into_owned()
    }

    /// UTF-8 view when valid.
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    /// Build a `:(<magic>)<bytes>` git pathspec.
    pub fn pathspec(&self, magic: &str) -> OsString {
        let mut spec = format!(":({magic})").into_bytes();
        spec.extend_from_slice(&self.0);
        OsString::from_vec(spec)
    }

    /// Path components split on `/`.
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        self.0.split(|&b| b == b'/')
    }

    /// Final path component.
    pub fn file_name(&self) -> &[u8] {
        self.components().next_back().unwrap_or_default()
    }

    /// Every path prefix up to and including `self`.
    pub fn prefixes(&self) -> impl Iterator<Item = TreePath> + '_ {
        self.0
            .iter()
            .enumerate()
            .filter_map(|(at, &b)| (b == b'/').then_some(at))
            .chain([self.0.len()])
            .map(|end| Self(self.0[..end].to_vec()))
    }

    pub(crate) fn is_safe(&self) -> bool {
        !self.0.is_empty()
            && !self.0.contains(&0)
            && self
                .components()
                .all(|name| !matches!(name, b"" | b"." | b".." | b".git"))
    }
}

impl From<&str> for TreePath {
    fn from(path: &str) -> Self {
        Self(path.as_bytes().to_vec())
    }
}

impl fmt::Debug for TreePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.shown(), f)
    }
}

impl fmt::Display for TreePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown())
    }
}

pub(crate) fn nul_fields(listing: &[u8]) -> impl Iterator<Item = &[u8]> {
    listing.split(|&b| b == 0).filter(|f| !f.is_empty())
}
