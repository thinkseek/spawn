//! `RepoPath`: a path inside a source's tree, the unit leases, handoffs
//! and drift records speak in.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use super::error::CoordError;

/// Most bytes of a repository path (Linux `PATH_MAX`).
pub const REPO_PATH_CAP: usize = 4096;

/// A path relative to the root of a source's tree: `/`-separated UTF-8
/// names, each one a name a D6 tree can hold. Refused: an empty path, a
/// leading, trailing or doubled `/`, a `.` or `..` component (so it can
/// never climb out of the tree), a `.git` component (any case, trailing
/// dots and spaces ignored, as D6 refuses it), and any control character
/// (NUL, newline), which no record line or log may carry. Paths compare and
/// sort bytewise.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RepoPath(String);

impl RepoPath {
    /// `path`, refused unless it is a relative path of real names.
    pub fn new(path: impl Into<String>) -> Result<Self, CoordError> {
        let path = path.into();
        if path.len() > REPO_PATH_CAP {
            return Err(CoordError::TooLarge {
                what: "repository path",
                len: path.len(),
                cap: REPO_PATH_CAP,
            });
        }
        let invalid = |reason| CoordError::Invalid {
            what: "repository path",
            reason,
        };
        if path.chars().any(char::is_control) {
            return Err(invalid("control character (NUL, newline, ...)"));
        }
        for name in path.split('/') {
            if name.is_empty() {
                return Err(invalid(
                    "empty component (a leading, trailing or doubled `/`)",
                ));
            }
            if name == "." || name == ".." {
                return Err(invalid("`.` or `..` component"));
            }
            if name
                .trim_end_matches(['.', ' '])
                .eq_ignore_ascii_case(".git")
            {
                return Err(invalid("`.git` component"));
            }
        }
        Ok(Self(path))
    }

    /// The path.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this path is `dir` itself or lies below it. Component-wise,
    /// never a string prefix: `a/bc` is not within `a/b`.
    pub fn is_within(&self, dir: &Self) -> bool {
        self.0
            .strip_prefix(dir.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }

    /// Whether one of the two paths lies within the other (equal included),
    /// component-wise. Two leaves of one tree never nest; a leaf of one tree
    /// nests with a leaf of another exactly when one side holds a file where
    /// the other holds a directory.
    pub fn nests_with(&self, other: &Self) -> bool {
        self.is_within(other) || other.is_within(self)
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RepoPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}
