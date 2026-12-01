use anyhow::Result;
use pgex::{
    config::compiled::{SourceFilterPolicy, TableFilter},
    plan::copy_selection::SyncCatalog,
    plan::planner::{RefreshMode, plan_sync},
    snapshot::SnapshotReaders,
    targets::Target,
};
use tokio::io::{self, AsyncWriteExt};

use super::Job;

pub(crate) struct SyncJob<T> {
    target: T,
    filters: SourceFilterPolicy,
    delete_filters: Vec<TableFilter>,
    refresh: RefreshMode,
}

impl<T: Target> SyncJob<T> {
    pub(crate) fn new(
        target: T,
        filters: SourceFilterPolicy,
        delete_filters: Vec<TableFilter>,
        refresh: RefreshMode,
    ) -> Self {
        Self {
            target,
            filters,
            delete_filters,
            refresh,
        }
    }
}

impl<T: Target> Job for SyncJob<T> {
    async fn run(&self, source_layouts: &SyncCatalog, readers: &SnapshotReaders<'_>) -> Result<()> {
        let plan = plan_sync(
            source_layouts,
            &self.filters,
            &self.delete_filters,
            self.refresh,
        )?;
        for table in &plan.skipped_extension_tables {
            let warning = format!(
                "Warning: skipping {table} because this refresh can delete rows outside pg_dump's extension configuration filter.\n"
            );
            let mut stderr = io::stderr();
            let _ = stderr.write_all(warning.as_bytes()).await;
            let _ = stderr.flush().await;
        }
        self.target.sync_rows(readers, &plan).await
    }
}
