//! Bounded prose and non-empty collections: the two shapes every
//! coordination record is built from, each refused at construction and at
//! parse alike, so no record holds an unbounded string or an empty list
//! where one item is required.

use std::ops::Deref;

use serde::{Deserialize, Deserializer, Serialize};

use super::error::CoordError;

/// Prose of 1 to `N` bytes of UTF-8 with no control character but newline
/// and tab. The bound is in bytes because every cap of the wire is (a
/// record, a decision, a wake), and NUL is out because PostgreSQL `jsonb`,
/// where records are kept, cannot hold it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct Text<const N: usize>(String);

impl<const N: usize> Text<N> {
    /// `text`, refused when empty, over `N` bytes, or holding a control
    /// character other than `\n` and `\t`.
    pub fn new(text: impl Into<String>) -> Result<Self, CoordError> {
        let text = text.into();
        if text.is_empty() {
            return Err(CoordError::Invalid {
                what: "text",
                reason: "empty",
            });
        }
        if text.len() > N {
            return Err(CoordError::TooLarge {
                what: "text",
                len: text.len(),
                cap: N,
            });
        }
        if text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            return Err(CoordError::Invalid {
                what: "text",
                reason: "control character other than newline or tab",
            });
        }
        Ok(Self(text))
    }

    /// The text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de, const N: usize> Deserialize<'de> for Text<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// A collection with at least one item: `NonEmpty<Vec<T>>` for an ordered
/// list, `NonEmpty<BTreeSet<T>>` for a set (sorted and deduplicated on the
/// wire like every set). One wrapper for both keeps "at least one" a single
/// concept; it reads through to the collection and never hands out a
/// mutable one, which could empty it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct NonEmpty<C>(C);

impl<C> NonEmpty<C>
where
    for<'a> &'a C: IntoIterator,
{
    /// `items`, refused when empty.
    pub fn new(items: C) -> Result<Self, CoordError> {
        if (&items).into_iter().next().is_none() {
            return Err(CoordError::Invalid {
                what: "list",
                reason: "empty where at least one item is required",
            });
        }
        Ok(Self(items))
    }
}

impl<C> NonEmpty<C> {
    /// The collection, taken out.
    pub fn into_inner(self) -> C {
        self.0
    }
}

impl<C> Deref for NonEmpty<C> {
    type Target = C;

    fn deref(&self) -> &C {
        &self.0
    }
}

impl<'de, C> Deserialize<'de> for NonEmpty<C>
where
    C: Deserialize<'de>,
    for<'a> &'a C: IntoIterator,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(C::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}
