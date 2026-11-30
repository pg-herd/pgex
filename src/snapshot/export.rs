use anyhow::{Context, Result};

use crate::connection::{Connector, Row, Session};

use super::{
    error::SnapshotScopeError,
    lease::{SnapshotLease, SnapshotOptions, close_exporter},
    session::validate_reader_connection_limit,
    transaction::{SourceReadMode, begin_read_transaction},
};

/// Open the exporter transaction and return its lease for the COPY reader scope.
pub async fn start_source_snapshot<E>(
    source: &Connector,
    options: &SnapshotOptions,
    mode: SourceReadMode,
) -> Result<SnapshotLease, SnapshotScopeError<E>> {
    validate_reader_connection_limit(options.reader_connection_limit)
        .map_err(SnapshotScopeError::Setup)?;
    let exporter = source.connect().await.map_err(SnapshotScopeError::Setup)?;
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
    let snapshot_id = match mode {
        SourceReadMode::SharedSnapshot => match export_snapshot(&exporter).await {
            Ok(id) => Some(id),
            Err(error) => {
                return SnapshotScopeError::after_rollback(
                    Err(SnapshotScopeError::Setup(error)),
                    close_exporter(exporter).await,
                );
            }
        },
        SourceReadMode::ReadCommitted => None,
    };
    Ok(SnapshotLease::new(exporter, snapshot_id))
}

pub(crate) async fn export_snapshot(session: &Session) -> Result<String> {
    let row = session
        .client()
        .query_one("SELECT pg_catalog.pg_export_snapshot()", &[])
        .await
        .context("Export source snapshot")?;
    row.try_get(0).context("Read exported snapshot key")
}
