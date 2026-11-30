mod configuration;
mod locking;
mod reader_limit;
mod session_cleanup;
mod visibility;

use anyhow::{Context, Result};
use pgex::{
    connection::{Client, Connector, Row, Session},
    snapshot::{
        SnapshotOptions, SnapshotReaders, SnapshotScopeError, SourceReadMode,
        wait_for_snapshot_disconnect, with_source_readers,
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
        if let Err(error) = begin_read_transaction(
            &exporter,
            options.client_connection_check_interval_ms,
            options.exporter_timeouts,
            mode,
        )
        .await
        {
            exporter.close().await;
            return Err(SnapshotScopeError::Setup(error));
        }

        let result = async {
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
                wait_for_snapshot_disconnect(&exporter),
                work,
            )
            .await
        }
        .await;

        let result = match result {
            Err(SnapshotScopeError::SourceLost(error)) => Err(SnapshotScopeError::SourceLost(
                error.context("Source coordinator session disconnected"),
            )),
            result => match exporter
                .client()
                .batch_execute("ROLLBACK")
                .await
                .context("Roll back source coordinator transaction")
            {
                Ok(()) => result,
                Err(error) => Err(SnapshotScopeError::Rollback {
                    error,
                    prior_failure: result.err().map(Box::new),
                }),
            },
        };
        exporter.close().await;
        result
    }
}

// The fixture owns this exporter. Production sync exports from pg_dump's transaction.
async fn begin_read_transaction(
    session: &Session,
    interval_ms: u32,
    timeouts: pgex::snapshot::SnapshotTimeouts,
    mode: SourceReadMode,
) -> Result<()> {
    let interval = i32::try_from(interval_ms)
        .context("client_connection_check_interval must fit in a PostgreSQL integer")?;
    let client = session.client();
    client
        .query_one(
            "SELECT CASE WHEN pg_catalog.current_setting('transaction_timeout', true) IS NOT NULL
                THEN pg_catalog.set_config('transaction_timeout', $1::text, false) END,
                pg_catalog.set_config('idle_in_transaction_session_timeout', $2::text, false)",
            &[
                &timeouts.transaction_ms.to_string(),
                &timeouts.idle_in_transaction_ms.to_string(),
            ],
        )
        .await?;
    let isolation = match mode {
        SourceReadMode::SharedSnapshot => "REPEATABLE READ",
        SourceReadMode::ReadCommitted => "READ COMMITTED",
    };
    client
        .batch_execute(&format!(
            "BEGIN ISOLATION LEVEL {isolation} READ ONLY;
         SET LOCAL client_connection_check_interval = {interval}"
        ))
        .await?;
    Ok(())
}
