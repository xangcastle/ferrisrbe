//! What this replica may serve right now.
//!
//! With leader election (see `server::leader`) only one replica runs
//! executions, holds the worker streams and ingests the build event streams;
//! the others follow the leader's BES journal. Without it the single replica
//! is the leader from the start.
//!
//! Shutdown has two steps: [`RoleControl::drain`] refuses new executions
//! while the running ones finish, then [`RoleControl::close`] ends every
//! long-lived stream so its client reconnects to the next leader instead of
//! holding the listener open until the drain timeout.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::watch;
use tonic::Status;

/// Read side, cloned into every service.
#[derive(Clone, Debug)]
pub struct Role {
    leader: watch::Receiver<bool>,
    draining: Arc<AtomicBool>,
    closing: watch::Receiver<bool>,
}

/// Write side, kept by the server and the elector.
#[derive(Debug)]
pub struct RoleControl {
    leader: watch::Sender<bool>,
    draining: Arc<AtomicBool>,
    closing: watch::Sender<bool>,
}

impl Role {
    /// A pair starting as leader (`true`) or as standby.
    pub fn new(leader: bool) -> (RoleControl, Role) {
        let (leader_tx, leader_rx) = watch::channel(leader);
        let (closing_tx, closing_rx) = watch::channel(false);
        let draining = Arc::new(AtomicBool::new(false));
        (
            RoleControl {
                leader: leader_tx,
                draining: draining.clone(),
                closing: closing_tx,
            },
            Role {
                leader: leader_rx,
                draining,
                closing: closing_rx,
            },
        )
    }

    /// The only replica: leader, never draining nor closing.
    pub fn standalone() -> Role {
        let (control, role) = Self::new(true);
        std::mem::forget(control);
        role
    }

    pub fn is_leader(&self) -> bool {
        *self.leader.borrow()
    }

    /// `UNAVAILABLE` unless this replica leads: the client retries and the
    /// leader Service sends the new connection to the leader.
    pub fn require_leader(&self) -> Result<(), Status> {
        if self.is_leader() {
            Ok(())
        } else {
            Err(Status::unavailable(
                "this FerrisRBE replica is not the leader",
            ))
        }
    }

    /// Like [`Self::require_leader`], and also refused while draining.
    pub fn require_executions(&self) -> Result<(), Status> {
        self.require_leader()?;
        if self.draining.load(Ordering::Acquire) {
            return Err(Status::unavailable("FerrisRBE is shutting down"));
        }
        Ok(())
    }

    /// Follows the leadership flag.
    pub fn watch_leader(&self) -> watch::Receiver<bool> {
        self.leader.clone()
    }

    /// Resolves once this replica leads.
    pub async fn led(&self) {
        let mut leader = self.leader.clone();
        let _ = leader.wait_for(|leads| *leads).await;
    }

    /// Resolves once long-lived streams must end.
    pub async fn closed(&self) {
        let mut closing = self.closing.clone();
        let _ = closing.wait_for(|closing| *closing).await;
    }

    /// The `UNAVAILABLE` a stream ends with when [`Self::closed`] fires.
    pub fn closed_status() -> Status {
        Status::unavailable("FerrisRBE is shutting down; retry against the leader")
    }
}

impl RoleControl {
    pub fn set_leader(&self, leader: bool) {
        self.leader.send_replace(leader);
    }

    pub fn drain(&self) {
        self.draining.store(true, Ordering::Release);
    }

    pub fn close(&self) {
        self.closing.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_standby_refuses_until_it_leads() {
        let (control, role) = Role::new(false);
        assert!(role.require_leader().is_err());
        control.set_leader(true);
        role.led().await;
        assert!(role.require_executions().is_ok());
    }

    #[tokio::test]
    async fn draining_refuses_executions_but_not_leadership() {
        let (control, role) = Role::new(true);
        control.drain();
        assert!(role.require_leader().is_ok());
        assert_eq!(
            role.require_executions().unwrap_err().code(),
            tonic::Code::Unavailable
        );
    }

    #[tokio::test]
    async fn close_wakes_every_clone() {
        let (control, role) = Role::new(true);
        let other = role.clone();
        let waiter = tokio::spawn(async move { other.closed().await });
        control.close();
        role.closed().await;
        waiter.await.unwrap();
    }

    #[test]
    fn standalone_leads() {
        assert!(Role::standalone().require_executions().is_ok());
    }
}
