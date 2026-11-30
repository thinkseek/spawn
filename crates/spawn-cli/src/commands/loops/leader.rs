//! Which loop acts: `spawn loop`'s store session and the leader lock on it
//! ([`PostgresStore::loop_leader_try_lock`]).
//!
//! One loop leads a schema. A second loop started beside it (a restart's
//! successor while its predecessor finishes its pass, a stray `spawn loop`,
//! another host) finds the lock held and stands by: its pass does nothing
//! (no Bridge, no step, no resolver, no append) and asks again after one
//! interval, until the leader's session closes and with it the lock. The
//! lock lives on the store's own session, so it goes with every statement
//! the loop makes: a session that died took the lock with it, and the loop
//! asks again on the session it opens next, standing by when another loop
//! took it meanwhile.

use std::sync::Arc;

use spawn_postgres::PostgresStore;

/// The loop's store session, and whether it holds the leader lock.
pub(super) enum Session {
    /// No store: the next pass opens one.
    Closed,
    /// A store whose session does not hold the lock: another loop leads.
    Standby(Arc<PostgresStore>),
    /// A store whose session holds the lock: this loop acts.
    Leader(Arc<PostgresStore>),
}

/// [`Session`]'s role alone, for what the loop says when it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Closed,
    Standby,
    Leader,
}

impl Session {
    /// The store while this loop leads.
    pub(super) fn leading(&self) -> Option<&Arc<PostgresStore>> {
        match self {
            Self::Leader(store) => Some(store),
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

    /// This session after one claim: a closed one opened with `open`, a
    /// standby's asked again on the same session, a leader's kept as it is
    /// (it asks nothing: the lock nests, and a dead session fails the
    /// pass's first statement instead). An error leaves no store: the
    /// caller's session is closed.
    pub(super) fn claim(
        self,
        open: impl FnOnce() -> Result<PostgresStore, String>,
    ) -> Result<Self, String> {
        let store = match self {
            Self::Leader(store) => return Ok(Self::Leader(store)),
            Self::Standby(store) => store,
            Self::Closed => Arc::new(open()?),
        };
        match store.loop_leader_try_lock() {
            Ok(true) => Ok(Self::Leader(store)),
            Ok(false) => Ok(Self::Standby(store)),
            Err(error) => Err(format!("leader lock: {error}")),
        }
    }
}

impl Role {
    /// What the journal and `STATUS=` say when the loop takes this role.
    pub(super) fn said(self) -> &'static str {
        match self {
            Self::Closed => "no store session; opening one at the next pass",
            Self::Standby => {
                "standing by: another loop holds the leader lock; this one acts once that \
                 loop's session closes"
            }
            Self::Leader => "leading: this loop holds the leader lock",
        }
    }
}

#[cfg(test)]
mod tests;
