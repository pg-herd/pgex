use anyhow::{Context, Result};

use crate::{connection::Session, work_queue::WorkQueue};

use super::{
    CopyJob, PostgresTargetOptions,
    transfer::{
        copy_job, delete_rows, lock_copy_source, set_replica_role_if_enabled, truncate_table,
    },
};

enum GroupEnd {
    LimitReached,
    QueueDrained,
}

pub(super) async fn transfer_groups(
    source: &Session,
    destination: &mut Session,
    queue: &WorkQueue<CopyJob>,
    options: &PostgresTargetOptions,
) -> Result<()> {
    while let Some(first_job) = queue.pop_front().await {
        let end = destination
            .with_transaction(async |destination| {
                set_replica_role_if_enabled(destination, options.replica_role).await?;
                transfer_group(source, destination, queue, first_job, options).await
            })
            .await?;
        if let GroupEnd::QueueDrained = end {
            break;
        }
    }
    Ok(())
}

async fn transfer_group(
    source: &Session,
    destination: &Session,
    queue: &WorkQueue<CopyJob>,
    first_job: CopyJob,
    options: &PostgresTargetOptions,
) -> Result<GroupEnd> {
    let limit_bytes = u64::from(options.commit_group_mib.get()) * 1024 * 1024;
    let mut accumulated_bytes = 0u64;
    let mut job = first_job;
    loop {
        let write = async {
            lock_copy_source(source, &job).await?;
            if options.truncate {
                truncate_table(destination, &job).await?;
            } else if !options.skip_delete {
                delete_rows(destination, &job).await?;
            }
            copy_job(source, destination, &job).await
        }
        .await
        .with_context(|| format!("Transfer table {}", job.table().name))?;
        accumulated_bytes = accumulated_bytes.saturating_add(write.payload_bytes);
        if accumulated_bytes >= limit_bytes {
            return Ok(GroupEnd::LimitReached);
        }

        let Some(next_job) = queue.pop_front().await else {
            return Ok(GroupEnd::QueueDrained);
        };
        job = next_job;
    }
}
