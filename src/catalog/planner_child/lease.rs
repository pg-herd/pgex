use anyhow::Result;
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

    /// Release the source resources after the last source COPY transaction ends.
    pub async fn finish(self) -> Result<()> {
        process::release_source_locks(self.requests, self.child_exit).await
    }
}
