use crate::connection::{Connector, Row, Session};

use anyhow::{Context, Result, ensure};
use pg_dump_planner::{Profile, TransactionOptions};
use std::{
    collections::HashSet,
    ffi::CString,
    os::fd::{AsFd, FromRawFd, OwnedFd},
};
use tokio::net::unix::pipe::{Receiver, Sender};

use super::{
    hash_partitions::prepare_hash_partition_copies,
    protocol::{
        FinishedPlan, PLANNER_REPLY_FD, PlanOutcome, PlannerReply, ReleaseSourceLocks, Startup,
        read_frame, write_message,
    },
    timing::monotonic_ns,
};

pub async fn run() -> Result<()> {
    let flags = unsafe { libc::fcntl(PLANNER_REPLY_FD, libc::F_GETFD) };
    ensure!(flags >= 0, "Missing planner response pipe");
    // A direct invocation may have another descriptor at this number.
    // Check that it is a write end of a pipe before taking ownership.
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(PLANNER_REPLY_FD, stat.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error()).context("Inspect planner response pipe");
    }
    let stat = unsafe { stat.assume_init() };
    let mode = unsafe { libc::fcntl(PLANNER_REPLY_FD, libc::F_GETFL) };
    ensure!(
        stat.st_mode & libc::S_IFMT == libc::S_IFIFO
            && mode >= 0
            && mode & libc::O_ACCMODE == libc::O_WRONLY,
        "Expected a writable planner response pipe"
    );
    if unsafe { libc::fcntl(PLANNER_REPLY_FD, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error())
            .context("Set close-on-exec on planner response pipe");
    }
    let mut replies = Sender::from_owned_fd(unsafe { OwnedFd::from_raw_fd(PLANNER_REPLY_FD) })?;
    let mut requests = Receiver::from_owned_fd(std::io::stdin().as_fd().try_clone_to_owned()?)?;
    let (source, finished_plan) = match prepare_plan(&mut requests).await {
        Ok(prepared) => prepared,
        Err(error) => return send_error_reply(&mut replies, &error).await,
    };
    send_plan_reply(&mut replies, finished_plan).await?;

    // Keep pg_dump's transaction open so its locks survive the plan handoff.
    tokio::select! {
        error = source.client().wait_for_disconnect() => {
            return Err(error.context("Planner source connection lost while holding table locks"));
        }
        // EOF also releases the locks when the parent drops the lease or exits.
        release = read_frame::<ReleaseSourceLocks>(&mut requests) => { release?; }
    }
    source.close().await;
    Ok(())
}

async fn send_plan_reply(replies: &mut Sender, plan: FinishedPlan) -> Result<()> {
    let reply = PlannerReply {
        outcome: Some(PlanOutcome::Plan(Box::new(plan))),
    };
    write_message(replies, &reply).await
}

async fn send_error_reply(replies: &mut Sender, error: &anyhow::Error) -> Result<()> {
    let reply = PlannerReply {
        outcome: Some(PlanOutcome::Failure(format!("{error:#}"))),
    };
    write_message(replies, &reply).await
}

async fn prepare_plan(requests: &mut Receiver) -> Result<(Session, FinishedPlan)> {
    let Startup {
        profile,
        selected,
        conninfo,
        transaction_timeout_ms,
        idle_in_transaction_timeout_ms,
        lock_wait_timeout_ms,
        client_connection_check_interval_ms,
    } = read_frame(requests)
        .await?
        .context("Missing planner startup frame")?;
    let profile = Profile::try_from(profile).context("Unknown planner profile")?;
    let startup_received = monotonic_ns();
    let connector = Connector::new(&conninfo, None, None).await?;
    let source = connector.connect().await?;
    let connected = monotonic_ns();
    let standby: bool = source
        .client()
        .query_one("SELECT pg_catalog.pg_is_in_recovery()", &[])
        .await?
        .try_get(0)?;
    let selected = selected
        .into_iter()
        .map(|table| Ok((CString::new(table.schema)?, CString::new(table.name)?)))
        .collect::<Result<Vec<_>>>()
        .context("Invalid selected table name")?;
    let mut guard = source.client().connection().await?;
    let connection = guard.get().await?.as_raw();
    let server_version = unsafe { pq_sys::PQserverVersion(connection.as_ptr()) };
    ensure!(
        server_version >= 90200,
        "Unsupported source server version {server_version}"
    );
    let backend_pid = unsafe { pq_sys::PQbackendPID(connection.as_ptr()) };
    let transaction = unsafe { pq_sys::PQtransactionStatus(connection.as_ptr()) };
    ensure!(
        transaction == pq_sys::PGTransactionStatusType::PQTRANS_IDLE,
        "Schema planner requires an idle source connection outside a transaction"
    );
    // This is the one-shot planner process. The guard gives C exclusive
    // access to the live, idle connection until the call returns.
    let mut plan = unsafe {
        pg_dump_planner::discover_and_plan_schema(
            standby,
            profile,
            &selected,
            connection,
            TransactionOptions {
                transaction_ms: transaction_timeout_ms,
                idle_in_transaction_ms: idle_in_transaction_timeout_ms,
                client_connection_check_interval_ms,
            },
            lock_wait_timeout_ms,
        )
    };

    drop(guard);
    if server_version >= 110000 {
        prepare_hash_partition_copies(&source, &mut plan).await?;
    }
    let snapshot_id = export_snapshot(&source).await?;
    let selected_names: HashSet<_> = selected
        .iter()
        .map(|(schema, name)| (schema.as_bytes(), name.as_bytes()))
        .collect();
    let matched_relations = plan
        .relations
        .into_iter()
        .filter(|relation| {
            selected_names.contains(&(relation.schema.as_slice(), relation.name.as_slice()))
        })
        .collect();
    let actions_ready = monotonic_ns();

    let finished_plan = FinishedPlan {
        actions: plan.actions,
        table_layouts: plan.table_layouts,
        copy_tables: plan.copy_tables,
        matched_relations,
        snapshot_id,
        backend_pid,
        standby,
        startup_received,
        connected,
        discovery_start: plan.discovery_start,
        sort_start: plan.sort_start,
        actions_start: plan.actions_start,
        actions_ready,
    };
    Ok((source, finished_plan))
}

async fn export_snapshot(source: &Session) -> Result<String> {
    let row = source
        .client()
        .query_one("SELECT pg_catalog.pg_export_snapshot()", &[])
        .await
        .context("Export source snapshot")?;
    row.try_get(0).context("Read exported snapshot key")
}
