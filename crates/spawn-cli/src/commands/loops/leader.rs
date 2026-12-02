//! Which loop acts: `spawn loop`'s store session, the leader lock of its
//! scope on it, and what the loop acts with while it holds that lock
//! (`spawn_postgres`'s `loop_fence.rs`).
//!
//! A scope is the schema the event log resolves in and the loop's Bridge
//! shard (`SPAWN_BRIDGE_SHARD`; unsharded is `0/1`): one loop leads each.
//! A second loop of the same scope (a restart's successor while its
//! predecessor finishes its pass, a stray `spawn loop`, another host) finds
//! the lock held and stands by: its pass builds nothing and writes nothing,
//! and asks again one interval later, until the leader's session closes.
//! Loops of different shards lead side by side.
//!
//! The role is a closed sum ([`Session`]): a closed session, a standby's
//! session, or a leader's [`Term`] — its runtime, its fence and its lock
//! session together. Taking the lock moves the scope's epoch, and the
//! runtime is built only then, its connections carrying that epoch; giving
//! the term up drops the runtime first (the Bridge's pushes made, its
//! worker lock released, the collectors stopped) while the lock is still
//! held, then the session and the lock with it. A write that slips past
//! after a successor led is refused by the database ([`LoopFence`]).

use std::sync::Arc;

use spawn_core::port::BridgeShard;
use spawn_postgres::{Lead, LoopFence, PostgresStore};

/// The loop's store session and its role, over the runtime `R` a leader
/// acts with.
pub(super) enum Session<R> {
    /// No store: the next pass opens one.
    Closed,
    /// A store whose session does not hold the lock: another loop leads.
    Standby(Arc<PostgresStore>),
    /// This loop leads.
    Leader(Term<R>),
}

/// A leader's term. The fields drop in their order: the runtime goes
/// while the lock session still holds the lock, then the session.
pub(super) struct Term<R> {
    /// What the leader acts with, built when it took the lock.
    pub(super) runtime: R,
    /// The epoch its lock moved the scope to; every connection the runtime
    /// opened carries it. `None` only for test-built terms that drive the
    /// pass methods directly without a real claim.
    fence: Option<LoopFence>,
    /// The session holding the lock.
    store: Arc<PostgresStore>,
}

/// Why a claim failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ClaimError {
    /// The event log resolves in no schema of the session's search path:
    /// there is no scope to lead, and no retry finds one. The loop stops.
    Unscoped,
    /// The store could not be opened or asked; the session is closed.
    Store(String),
    /// The lock was taken but the runtime could not be built; the session,
    /// and the lock with it, is closed.
    Build(String),
}

impl ClaimError {
    /// Whether the loop stops on this error: only a session with no scope
    /// to lead, which no retry mends. Every other claim error, at the start
    /// or later, a standby's too, is paced like a failed pass.
    pub(super) fn ends_loop(&self) -> bool {
        matches!(self, Self::Unscoped)
    }
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unscoped => formatter.write_str(
                "spawn_events resolves in no schema of the database URL's search_path: there is \
                 no fleet to lead (name the fleet's schema in the URL's search_path)",
            ),
            Self::Store(why) => write!(formatter, "leader lock: {why}"),
            Self::Build(why) => write!(formatter, "runtime: {why}"),
        }
    }
}

/// [`Session`]'s role alone, for what the loop says when it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Closed,
    Standby,
    Leader,
}

impl<R> Session<R> {
    /// The lock session while this loop leads.
    pub(super) fn leading(&self) -> Option<&Arc<PostgresStore>> {
        match self {
            Self::Leader(term) => Some(&term.store),
            Self::Closed | Self::Standby(_) => None,
        }
    }

    /// The runtime while this loop leads.
    pub(super) fn runtime_mut(&mut self) -> Option<&mut R> {
        match self {
            Self::Leader(term) => Some(&mut term.runtime),
            Self::Closed | Self::Standby(_) => None,
        }
    }

    /// The runtime while this loop leads.
    pub(super) fn runtime(&self) -> Option<&R> {
        match self {
            Self::Leader(term) => Some(&term.runtime),
            Self::Closed | Self::Standby(_) => None,
        }
    }

    /// The term's fence while this loop leads (`None` for a test-built
    /// term).
    pub(super) fn fence(&self) -> Option<&LoopFence> {
        match self {
            Self::Leader(term) => term.fence.as_ref(),
            Self::Closed | Self::Standby(_) => None,
        }
    }

    pub(super) fn role(&self) -> Role {
        match self {
            Self::Closed => Role::Closed,
            Self::Standby(_) => Role::Standby,
            Self::Leader(_) => Role::Leader,
        }
    }

    /// This session after one claim as `shard`: a leader's kept as it is
    /// (it asks nothing: a dead session fails the pass instead); a
    /// standby's asked again on the same session; a closed one opened with
    /// `open` and asked. Taking the lock builds the runtime with `build`,
    /// given the new term's fence, while the lock is held; a build that
    /// fails gives the lock up. An error leaves no store: the caller's
    /// session is closed.
    pub(super) fn claim(
        self,
        shard: BridgeShard,
        open: impl FnOnce() -> Result<PostgresStore, String>,
        build: impl FnOnce(&LoopFence) -> Result<R, String>,
    ) -> Result<Self, ClaimError> {
        let store = match self {
            Self::Leader(term) => return Ok(Self::Leader(term)),
            Self::Standby(store) => store,
            Self::Closed => Arc::new(open().map_err(ClaimError::Store)?),
        };
        let scope = match store.loop_scope(shard) {
            Ok(Some(scope)) => scope,
            Ok(None) => return Err(ClaimError::Unscoped),
            Err(error) => return Err(ClaimError::Store(error.to_string())),
        };
        match store.loop_lead(&scope) {
            Ok(Lead::Standby) => Ok(Self::Standby(store)),
            Ok(Lead::Leader(fence)) => match build(&fence) {
                Ok(runtime) => Ok(Self::Leader(Term {
                    runtime,
                    fence: Some(fence),
                    store,
                })),
                Err(why) => Err(ClaimError::Build(why)),
            },
            Err(error) => Err(ClaimError::Store(error.to_string())),
        }
    }
}

impl Role {
    /// What the journal and `STATUS=` say when the loop takes this role.
    pub(super) fn said(self) -> &'static str {
        match self {
            Self::Closed => {
                "no store session: opening one and asking for the lead at the next pass"
            }
            Self::Standby => {
                "standing by: another loop leads this scope; this one acts once that loop's \
                 session closes"
            }
            Self::Leader => "leading: this loop holds its scope's leader lock",
        }
    }
}

/// Build a leader session over an already-built runtime and store, without a
/// claim or fence. For the loop module's Fleet tests that drive
/// `bridge_work`/`wait` against a real schema; production claims always
/// carry the term's [`LoopFence`].
#[cfg(test)]
pub(super) fn leader_for_test<R>(runtime: R, store: Arc<PostgresStore>) -> Session<R> {
    Session::Leader(Term {
        runtime,
        fence: None,
        store,
    })
}

#[cfg(test)]
mod tests;
