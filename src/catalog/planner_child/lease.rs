use crate::connection::Session;

use anyhow::Result;
use tokio::{process::ChildStdin, task::JoinHandle};

use super::process;

/// Keeps the parent's snapshot available for import and the child's table locks
/// held for COPY.
///
/// Dropping the lease closes the exporting session and the child's request pipe.
/// The child releases its locks when it sees EOF.
pub struct CloneSourceLease {
    pub(super) requests: ChildStdin,
    pub(super) child_exit: JoinHandle<Result<()>>,
    pub(super) exporter: Session,
    pub(super) snapshot_id: String,
}
impl CloneSourceLease {
    /// Snapshot ID for readers that import it while this source is open.
    pub fn snapshot_id(&self) -> &str {
        &self.snapshot_id
    }

    /// Release the source resources after the last source COPY transaction ends.
    ///
    /// Ask the child to close its transaction, wait for the child to exit, then
    /// commit the parent's exporting transaction.
    pub async fn finish(self) -> Result<()> {
        process::release_source_locks(self.requests, self.child_exit).await?;
        Ok(self.exporter.client().batch_execute("COMMIT").await?)
    }
}
