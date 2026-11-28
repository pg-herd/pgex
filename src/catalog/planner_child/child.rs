use crate::connection::Connector;

use anyhow::{Context, Result, ensure};
use pg_dump_planner::Profile;
use std::{
    ffi::CString,
    os::fd::{AsFd, FromRawFd, OwnedFd},
};
use tokio::net::unix::pipe::{Receiver, Sender};

use super::{
    protocol::{
        FinishedPlan, PLANNER_REPLY_FD, ReleaseSourceLocks, Startup, read_frame, write_message,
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
    let Startup {
        standby,
        profile,
        selected,
        conninfo,
        snapshot,
    } = read_frame(&mut requests)
        .await?
        .context("Missing planner startup frame")?;
    let profile = Profile::try_from(profile).context("Unknown planner profile")?;
    let startup_received = monotonic_ns();
    let connector = Connector::new(&conninfo, None, None).await?;
    let source = connector.connect().await?;
    let connected = monotonic_ns();
    let snapshot = CString::new(snapshot).context("Invalid source snapshot ID")?;
    let mut guard = source.client().connection().await?;
    let connection = guard.get().await?.as_raw();
    let transaction = unsafe { pq_sys::PQtransactionStatus(connection.as_ptr()) };
    ensure!(
        transaction == pq_sys::PGTransactionStatusType::PQTRANS_IDLE,
        "Schema planner requires an idle source connection outside a transaction"
    );
    // This is the one-shot planner process. The guard gives C exclusive
    // access to the live, idle connection until the call returns.
    let plan = unsafe {
        pg_dump_planner::discover_and_plan_schema(
            standby, profile, &selected, connection, &snapshot,
        )
    };

    let actions_ready = monotonic_ns();
    drop(guard);

    let finished_plan = FinishedPlan {
        actions: plan.actions,
        table_layouts: plan.table_layouts,
        startup_received,
        connected,
        discovery_start: plan.discovery_start,
        sort_start: plan.sort_start,
        actions_start: plan.actions_start,
        actions_ready,
    };
    write_message(&mut replies, &finished_plan).await?;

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
