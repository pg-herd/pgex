mod configuration;
mod locking;
mod reader_limit;
mod session_cleanup;
mod visibility;

use anyhow::Result;
use pgex::{
    connection::{Client, Connector},
    snapshot::{
        SnapshotOptions, SnapshotReaders, SnapshotScopeError, SourceReadMode,
        start_source_snapshot, with_source_readers,
    },
};

use super::postgres::PostgresTestDatabase;

async fn with_snapshot_database(
    test: impl AsyncFnOnce(&SnapshotTestSource, &Client) -> Result<()>,
) -> Result<()> {
    let database = PostgresTestDatabase::start().await?;
    let connector = database.connector().await?;
    let observer = connector.connect().await?;
    let snapshots = SnapshotTestSource(connector);
    let result = test(&snapshots, observer.client()).await;
    observer.close().await;
    result
}

struct SnapshotTestSource(Connector);

impl SnapshotTestSource {
    async fn with_snapshot<T, E>(
        &self,
        options: SnapshotOptions,
        mode: SourceReadMode,
        work: impl for<'scope> AsyncFnOnce(SnapshotReaders<'scope>) -> Result<T, E>,
    ) -> Result<T, SnapshotScopeError<E>> {
        let source_lease = start_source_snapshot(&self.0, &options, mode).await?;
        let result = with_source_readers(
            &self.0,
            source_lease.snapshot_id().map(str::to_owned),
            &options,
            source_lease.wait_for_source_loss(),
            work,
        )
        .await;
        if matches!(&result, Err(SnapshotScopeError::SourceLost(_))) {
            return result;
        }
        SnapshotScopeError::after_rollback(result, source_lease.finish().await)
    }
}
