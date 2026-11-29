use anyhow::Result;
use pgex::{
    catalog::Catalog,
    config::compiled::{SourceFilterPolicy, TableFilter},
    plan::planner::plan_sync,
    snapshot::SnapshotReaders,
    targets::Target,
};

use super::Job;

pub(crate) struct SyncJob<T> {
    target: T,
    filters: SourceFilterPolicy,
    delete_filters: Vec<TableFilter>,
}

impl<T: Target> SyncJob<T> {
    pub(crate) fn new(
        target: T,
        filters: SourceFilterPolicy,
        delete_filters: Vec<TableFilter>,
    ) -> Self {
        Self {
            target,
            filters,
            delete_filters,
        }
    }
}

impl<T: Target> Job for SyncJob<T> {
    async fn run(&self, source_layouts: &Catalog, readers: &SnapshotReaders<'_>) -> Result<()> {
        let plan = plan_sync(source_layouts, &self.filters, &self.delete_filters)?;
        self.target.sync_rows(readers, &plan).await
    }
}
