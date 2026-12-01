mod configuration;
mod locking;
mod reader_limit;
mod session_cleanup;
mod visibility;

use anyhow::{Context, Result};
use pgex::{
    connection::{Client, Connector, Row},
    snapshot::{
        SnapshotOptions, SnapshotReaders, SnapshotScopeError, SourceReadMode,
        with_read_transaction, with_source_readers,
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
        let exporter = self.0.connect().await.map_err(SnapshotScopeError::Setup)?;
        with_read_transaction(
            exporter,
            options.client_connection_check_interval_ms,
            options.exporter_timeouts,
            mode,
            async |exporter| {
                let snapshot_id = match mode {
                    SourceReadMode::SharedSnapshot => {
                        let row = exporter
                            .client()
                            .query_one("SELECT pg_catalog.pg_export_snapshot()", &[])
                            .await
                            .context("Export source snapshot")
                            .map_err(SnapshotScopeError::Setup)?;
                        let snapshot_id = row
                            .try_get(0)
                            .context("Read exported snapshot key")
                            .map_err(SnapshotScopeError::Setup)?;
                        Some(snapshot_id)
                    }
                    SourceReadMode::ReadCommitted => None,
                };
                with_source_readers(
                    &self.0,
                    snapshot_id,
                    &options,
                    exporter.client().wait_for_disconnect(),
                    work,
                )
                .await
                .map_err(|error| match error {
                    SnapshotScopeError::SourceLost(error) => SnapshotScopeError::SourceLost(
                        error.context("Source coordinator session disconnected"),
                    ),
                    error => error,
                })
            },
        )
        .await
    }
}
