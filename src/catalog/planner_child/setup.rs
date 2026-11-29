use crate::{
    connection::{Row, Session},
    snapshot::{SnapshotTimeouts, configure_timeouts},
};
use anyhow::{Result, ensure};

pub(super) struct SourceState {
    pub(super) standby: bool,
    pub(super) snapshot: String,
    pub(super) backend_pid: i32,
}

pub(super) async fn setup(
    source: &Session,
    exporter_timeouts: SnapshotTimeouts,
) -> Result<SourceState> {
    let client = source.client();
    client
        .batch_execute("SELECT pg_catalog.set_config('search_path', '', false)")
        .await?;
    let settings = client
        .query_one(
            "SELECT current_setting('server_version_num')::int, pg_is_in_recovery()",
            &[],
        )
        .await?;
    let version: i32 = settings.try_get(0)?;
    ensure!(
        version >= 90200,
        "Unsupported source server version {version}"
    );
    let standby = settings.try_get(1)?;
    if version >= 90600 {
        configure_timeouts(source, exporter_timeouts).await?;
    } else {
        ensure!(
            exporter_timeouts.transaction_ms == 0 && exporter_timeouts.idle_in_transaction_ms == 0,
            "Nonzero exporter idle timeout requires PostgreSQL 9.6+, and a transaction timeout requires PostgreSQL 17+"
        );
    }
    client
        .batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let row = client
        .query_one("SELECT pg_export_snapshot(), pg_backend_pid()", &[])
        .await?;
    Ok(SourceState {
        standby,
        snapshot: row.try_get(0)?,
        backend_pid: row.try_get(1)?,
    })
}
