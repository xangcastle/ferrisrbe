//! Keeps files being written apart from processes being started.
//!
//! The kernel refuses to execute a file that any process holds open for
//! writing (`ETXTBSY`). A child forked while an input is being placed inherits
//! that descriptor and keeps it until its own `exec`: closed or not by the
//! worker in the meantime, the action whose program it is cannot start.
//! Close-on-exec does not cover that window. Inputs are therefore written
//! under [`writing`] and processes started under [`starting`].

use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

static FORK: RwLock<()> = RwLock::new(());

/// Held while a file an action may execute is open for writing.
pub fn writing() -> RwLockReadGuard<'static, ()> {
    FORK.read().unwrap_or_else(PoisonError::into_inner)
}

/// Held while a process is started, until its `exec`.
pub fn starting() -> RwLockWriteGuard<'static, ()> {
    FORK.write().unwrap_or_else(PoisonError::into_inner)
}
