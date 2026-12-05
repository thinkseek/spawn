//! Shared coordination-plane storage infrastructure (`ContextCas`,
//! `ProtectedList`, and context-bundle folding) consumed by delivery,
//! drift, dispatch, views, and CLI commands alike.

pub(crate) mod bundle;
pub(crate) mod cas;
pub(crate) mod dag;
pub(crate) mod keys;
pub(crate) mod protected;
