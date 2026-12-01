use std::num::NonZeroU32;

use anyhow::Result;

use pgex::{
    catalog::planner_child::{PlannerChild, Profile},
    connection::Connector,
    plan::copy_selection::select_tables_for_sync,
    snapshot::{SnapshotOptions, SnapshotScopeError, SourceReadMode, with_source_readers},
    table::QualifiedTable,
};

use super::Job;

pub(crate) struct JobRunner {
    source: Connector,
}

impl JobRunner {
    pub(crate) fn new(source: Connector) -> Self {
        Self { source }
    }

    pub(crate) async fn run(
        &self,
        job: &impl Job,
        selected: &[QualifiedTable],
        options: SnapshotOptions,
        read_mode: SourceReadMode,
        lock_wait_timeout_ms: Option<NonZeroU32>,
    ) -> Result<()> {
        let (mut source_lease, planned) = PlannerChild::start(
            &self.source,
            Profile::TablesOnly,
            selected,
            &options,
            lock_wait_timeout_ms,
        )
        .await?;
        let catalog = match planned
            .validate_selected_tables(selected)
            .and_then(|()| select_tables_for_sync(&planned, selected))
        {
            Ok(catalog) => catalog,
            Err(error) => {
                return Err(attach_release_error(error, source_lease.finish().await));
            }
        };
        let snapshot = matches!(read_mode, SourceReadMode::SharedSnapshot)
            .then(|| source_lease.snapshot_id().to_owned());
        let result = with_source_readers(
            &self.source,
            snapshot,
            &options,
            source_lease.wait_for_source_loss(),
            async |readers| job.run(&catalog, &readers).await,
        )
        .await;
        if matches!(&result, Err(SnapshotScopeError::SourceLost(_))) {
            // The source-loss wait already reaped the child.
            return result.map_err(Into::into);
        }
        let released = source_lease.finish().await;
        match result {
            Ok(()) => released,
            Err(error) => Err(attach_release_error(error.into(), released)),
        }
    }
}

fn attach_release_error(error: anyhow::Error, released: Result<()>) -> anyhow::Error {
    match released {
        Ok(()) => error,
        Err(release_error) => error.context(format!(
            "Releasing planner child also failed: {release_error:#}"
        )),
    }
}
