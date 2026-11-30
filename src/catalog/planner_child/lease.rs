use anyhow::{Result, anyhow};
use tokio::{process::ChildStdin, task::JoinHandle};

use super::process;

/// Keeps the child's snapshot available for import and its table locks held for COPY.
///
/// Dropping the lease closes the request pipe. The child closes its source
/// session when it sees EOF.
pub struct CloneSourceLease {
    pub(super) requests: ChildStdin,
    pub(super) child_exit: JoinHandle<Result<()>>,
    pub(super) snapshot_id: String,
}
impl CloneSourceLease {
    /// Snapshot ID for readers that import it while this source is open.
    pub fn snapshot_id(&self) -> &str {
        &self.snapshot_id
    }

    /// Wait for the child holding the snapshot and table locks to exit.
    ///
    /// If this wait completes, the child has already been reaped. Drop the lease.
    /// If the wait is cancelled, `finish()` can still release and reap the child.
    pub async fn wait_for_source_loss(&mut self) -> anyhow::Error {
        let error = match (&mut self.child_exit).await {
            Ok(Ok(())) => anyhow!("Planner process exited before COPY finished"),
            Ok(Err(error)) => error,
            Err(error) => error.into(),
        };
        error.context("Source planner lost its table locks")
    }

    /// Release the source resources after the last source COPY transaction ends.
    pub async fn finish(self) -> Result<()> {
        process::release_source_locks(self.requests, self.child_exit).await
    }
}
