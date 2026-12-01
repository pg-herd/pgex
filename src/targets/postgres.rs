mod commit_group;
mod predicate;
mod transfer;
mod worker;

use std::{
    num::{NonZeroU32, NonZeroUsize},
    sync::Arc,
};

use anyhow::{Context, Result};
use tokio::io::{self, AsyncWriteExt};

use crate::{
    connection::Connector,
    plan::planner::{SyncPlan, SyncTable},
    predicate::Predicate,
    snapshot::SnapshotReaders,
    table::{QualifiedTable, with_locked_tables},
    work_queue::WorkQueue,
};

use super::Target;

pub const DEFAULT_PARALLEL_TRANSFERS: NonZeroUsize = NonZeroUsize::new(8).unwrap();
pub const DEFAULT_COMMIT_GROUP_MIB: NonZeroU32 = NonZeroU32::new(32).unwrap();

pub struct PostgresTargetOptions {
    pub no_locks: bool,
    pub workers: NonZeroUsize,
    pub commit_group_mib: NonZeroU32,
    pub replica_role: bool,
    pub row_security_off: bool,
    pub skip_delete: bool,
    pub truncate: bool,
}

pub struct PostgresTable {
    pub name: QualifiedTable,
    pub columns: Vec<String>,
    pub copy_filter: Option<Predicate>,
    pub delete_filter: Option<Predicate>,
    pub dump_filter: Option<String>,
}

pub enum CopyJob {
    /// Read and refresh the named table including its descendants.
    TableAndDescendants(PostgresTable),
    /// Read and refresh only the named physical table.
    Table(PostgresTable),
    /// Read individual leaves and write their rows through one destination root.
    CopyThroughRoot {
        destination: QualifiedTable,
        sources: Vec<PostgresTable>,
        delete_filter: Option<Predicate>,
    },
}

impl CopyJob {
    fn sources(&self) -> &[PostgresTable] {
        match self {
            Self::TableAndDescendants(table) | Self::Table(table) => std::slice::from_ref(table),
            Self::CopyThroughRoot { sources, .. } => sources,
        }
    }

    fn destination(&self) -> &QualifiedTable {
        match self {
            Self::TableAndDescendants(table) | Self::Table(table) => &table.name,
            Self::CopyThroughRoot { destination, .. } => destination,
        }
    }

    fn delete_filter(&self) -> Option<&Predicate> {
        match self {
            Self::TableAndDescendants(table) | Self::Table(table) => table.delete_filter.as_ref(),
            Self::CopyThroughRoot { delete_filter, .. } => delete_filter.as_ref(),
        }
    }
}

impl From<&SyncTable<'_>> for PostgresTable {
    fn from(table: &SyncTable<'_>) -> Self {
        Self {
            name: table.layout.name.clone(),
            columns: table
                .layout
                .columns
                .iter()
                .filter(|column| !column.generated)
                .map(|column| column.name.clone())
                .collect(),
            copy_filter: table.copy_filter.cloned(),
            delete_filter: table.delete_filter.cloned(),
            dump_filter: table.dump_filter.map(str::to_owned),
        }
    }
}

pub struct PostgresTarget {
    connector: Connector,
    options: Arc<PostgresTargetOptions>,
}

impl PostgresTarget {
    pub fn new(connector: Connector, options: PostgresTargetOptions) -> Self {
        Self {
            connector,
            options: Arc::new(options),
        }
    }
}

impl Target for PostgresTarget {
    async fn sync_rows(&self, readers: &SnapshotReaders<'_>, plan: &SyncPlan<'_>) -> Result<()> {
        let mut jobs: Vec<_> = plan
            .tables
            .iter()
            .map(|table| {
                let copy = PostgresTable::from(table);
                if table.include_descendants {
                    CopyJob::TableAndDescendants(copy)
                } else {
                    CopyJob::Table(copy)
                }
            })
            .collect();
        for hash in &plan.hash_copies {
            jobs.push(CopyJob::CopyThroughRoot {
                destination: hash.destination.clone(),
                sources: hash.sources.iter().map(PostgresTable::from).collect(),
                delete_filter: hash.delete_filter.cloned(),
            });
        }
        self.copy_jobs(readers, jobs).await
    }
}

impl PostgresTarget {
    pub async fn copy_jobs(&self, readers: &SnapshotReaders<'_>, jobs: Vec<CopyJob>) -> Result<()> {
        if jobs.is_empty() {
            return Ok(());
        }
        let uses_filters = jobs.iter().any(|job| {
            job.delete_filter().is_some()
                || job
                    .sources()
                    .iter()
                    .any(|source| source.copy_filter.is_some() || source.dump_filter.is_some())
        });
        let parallel_transfers = self.options.workers;
        let reader_limit = readers.connection_limit();
        let transfer_limit = parallel_transfers.min(reader_limit);
        if parallel_transfers > reader_limit {
            let warning = format!(
                "Warning: PostgreSQL target parallel transfers ({parallel_transfers}) exceed the source reader connection limit ({reader_limit}). Capping the worker count at {transfer_limit}.\n"
            );
            let mut stderr = io::stderr();
            let _ = stderr.write_all(warning.as_bytes()).await;
            let _ = stderr.flush().await;
        }

        if self.options.truncate && !jobs.is_empty() {
            self.connector
                .with_connection(async |destination| {
                    destination
                        .with_transaction(async |destination| {
                            transfer::set_replica_role_if_enabled(
                                destination,
                                self.options.replica_role,
                            )
                            .await?;
                            transfer::truncate_tables(destination, &jobs).await
                        })
                        .await
                })
                .await?;
        }

        let names: Vec<_> = jobs.iter().map(|job| job.destination().clone()).collect();
        let transfer = async || {
            let worker_count = transfer_limit.get().min(jobs.len());
            let queue = Arc::new(WorkQueue::new(jobs));
            let source_sessions = readers.sessions();
            worker::run_workers(
                worker_count,
                readers.watch_source_disconnect(),
                |worker_id| {
                    let connector = self.connector.clone();
                    let source_sessions = Arc::clone(&source_sessions);
                    let queue = Arc::clone(&queue);
                    let options = Arc::clone(&self.options);
                    async move {
                        worker::run_worker(
                            &connector,
                            &source_sessions,
                            &queue,
                            uses_filters,
                            &options,
                        )
                        .await
                        .with_context(|| format!("Run PostgreSQL transfer worker {worker_id}"))
                    }
                },
            )
            .await
        };

        if self.options.no_locks || self.options.truncate {
            return transfer().await;
        }

        with_locked_tables(&self.connector, &names, async |_| transfer().await)
            .await
            .context("Run with destination tables locked")
    }
}
