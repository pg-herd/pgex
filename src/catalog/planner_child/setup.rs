use crate::{
    connection::{Row, Session},
    snapshot::{SnapshotTimeouts, configure_timeouts},
    table::QualifiedTable,
};
use anyhow::{Context, Result, ensure};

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

/// Resolve only explicit pgex table names on the exported snapshot. Querying
/// the catalogs by name does not open or lock the selected relations.
pub(super) async fn selected_table_oids(
    source: &Session,
    tables: &[QualifiedTable],
) -> Result<Vec<u32>> {
    if tables.is_empty() {
        return Ok(Vec::new());
    }
    let (schemas, names): (Vec<_>, Vec<_>) = tables
        .iter()
        .map(|table| (table.schema().to_owned(), table.table().to_owned()))
        .unzip();
    let rows = source
        .client()
        .query(
            "SELECT c.oid FROM generate_subscripts($1::text[], 1) AS s(i)
         LEFT JOIN pg_namespace n ON n.nspname = ($1::text[])[i]
         LEFT JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = ($2::text[])[i]
                             AND c.relkind IN ('r', 'p')
         ORDER BY i",
            &[&schemas, &names],
        )
        .await?;
    rows.into_iter()
        .zip(tables)
        .map(|(row, table)| {
            let oid: Option<u32> = row.try_get(0)?;
            oid.with_context(|| format!("Selected source table {table} is missing or is not a plain or partitioned table"))
        })
        .collect()
}
