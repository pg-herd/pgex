use anyhow::Result;

use pgex::{
    catalog::CatalogReader,
    connection::Connector,
    snapshot::{
        SnapshotOptions, SnapshotScopeError, SourceReadMode, start_source_snapshot,
        with_source_readers,
    },
    table::QualifiedTable,
};

use super::Job;

pub(crate) struct JobRunner {
    catalog: CatalogReader,
    source: Connector,
}

impl JobRunner {
    pub(crate) fn new(source: Connector) -> Self {
        Self {
            catalog: CatalogReader::new(source.clone()),
            source,
        }
    }

    pub(crate) async fn run(
        &self,
        job: &impl Job,
        selected: &[QualifiedTable],
        options: SnapshotOptions,
        read_mode: SourceReadMode,
    ) -> Result<()> {
        let tables = self.table_list(selected).await?;
        let source_lease =
            start_source_snapshot::<anyhow::Error>(&self.source, &options, read_mode).await?;
        let result = with_source_readers(
            &self.source,
            source_lease.snapshot_id().map(str::to_owned),
            &options,
            source_lease.wait_for_source_loss(),
            async |readers| {
                let source_layouts = readers
                    .with_reader(async |session| {
                        self.catalog.read_tables_on(session, &tables).await
                    })
                    .await?;
                job.run(&source_layouts, &readers).await
            },
        )
        .await;
        if matches!(&result, Err(SnapshotScopeError::SourceLost(_))) {
            return result.map_err(Into::into);
        }
        SnapshotScopeError::after_rollback(result, source_lease.finish().await)?;
        Ok(())
    }

    async fn table_list(&self, supplied: &[QualifiedTable]) -> Result<Vec<QualifiedTable>> {
        if supplied.is_empty() {
            return self.catalog.list_tables().await;
        }
        Ok(supplied.to_vec())
    }
}
